use std::collections::HashMap;

use eframe::egui;

use crate::{
    config::LocalConfig,
    direct::{self, DirectInvite},
    file_transfer::{self, FileTransferManager, TransferDirection, TransferState},
    kernel::{self, ChannelKind, KernelCmd, KernelEvent, KernelHandle, LinkMode, NatKind, TransferSnapshot},
    remote::{self, ControlMsg, RemoteConfig, ResolutionPreset, PKT_CONTROL_JSON, PKT_FRAME_CHUNK},
    remote_ui::{self, RemoteViewer, ShareSender},
    signal::{self, BootstrapPeer, PeerIdentity, RoomSummary, SignalCmd, SignalEvent, SignalHandle, StartAction},
    updater::{self, RemoteVersionInfo, UpdateEvent, UpdateHandle},
};

const ROW_H: f32 = 28.0;
const BTN_LEFT_W: f32 = 82.0;
const BTN_JOIN_W: f32 = 54.0;
const LABEL_W: f32 = 46.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Page {
    Home,
    Settings,
    Lobby,
    OnlineRoom { is_host: bool },
    InRoom,
}

struct PeerLinkStatus {
    mode: LinkMode,
    rtt_ms: Option<u32>,
    endpoint: Option<String>,
    stats: TransferSnapshot,
}

struct ActiveRoom {
    is_direct: bool,
    summary: RoomSummary,
    self_peer: BootstrapPeer,
    peers: Vec<BootstrapPeer>,
    relay_manual: bool,
    my_direct_link: String,
    local_nat: NatKind,
    peer_status: HashMap<String, PeerLinkStatus>,
}

pub struct OneTableApp {
    config: LocalConfig,
    page: Page,

    nickname: String,
    server_url: String,

    // Online room form
    room_name: String,
    room_password: String,
    join_room_id: String,

    // Direct mode (no server)
    direct_link_input: String,

    // Live signaling & smart transport kernel state
    signal: Option<SignalHandle>,
    p2p: Option<KernelHandle>,
    active_room: Option<ActiveRoom>,
    connecting: bool,

    // Remote screen share & control
    remote_cfg: RemoteConfig,
    allow_remote_control: bool,
    share_sender: Option<ShareSender>,
    remote_viewer: Option<RemoteViewer>,
    /// Peers currently sharing their desktop (peer_id -> last activity timestamp).
    peer_sharing: HashMap<String, std::time::Instant>,
    /// Optional direct TCP video stream offers (peer_id -> (port, codec, capture, width, height)).
    peer_stream_offers: HashMap<String, (u16, String, String, u32, u32)>,

    // Self-updater state
    updater: Option<UpdateHandle>,
    update_checking: bool,
    update_downloading: bool,
    available_update: Option<RemoteVersionInfo>,

    // Direct TCP file transfer
    file_transfers: FileTransferManager,

    // Online server room lobby
    lobby_rooms: Vec<RoomSummary>,
    lobby_loading: bool,
    lobby_rx: Option<std::sync::mpsc::Receiver<Result<Vec<RoomSummary>, String>>>,

    status_text: String,
    status_is_error: bool,
}

impl OneTableApp {
    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        install_chinese_font(&cc.egui_ctx);
        apply_compact_style(&cc.egui_ctx);

        let config = LocalConfig::load();
        Self {
            nickname: config.nickname.clone(),
            server_url: config.server_url.clone(),
            config,
            page: Page::Home,
            room_name: String::new(),
            room_password: String::new(),
            join_room_id: String::new(),
            direct_link_input: String::new(),
            signal: None,
            p2p: None,
            active_room: None,
            connecting: false,
            remote_cfg: RemoteConfig::default(),
            allow_remote_control: false,
            share_sender: None,
            remote_viewer: None,
            peer_sharing: HashMap::new(),
            peer_stream_offers: HashMap::new(),
            updater: None,
            update_checking: false,
            update_downloading: false,
            available_update: None,
            file_transfers: FileTransferManager::new(),
            lobby_rooms: Vec::new(),
            lobby_loading: false,
            lobby_rx: None,
            status_text: "就绪".to_string(),
            status_is_error: false,
        }
    }

    fn save_nickname(&mut self) -> Option<String> {
        let nick = self.nickname.trim().to_string();
        if nick.is_empty() {
            self.status_is_error = true;
            self.status_text = "请先填写昵称".to_string();
            return None;
        }
        self.nickname = nick.clone();
        self.config.nickname = nick.clone();
        self.config.save();
        self.status_is_error = false;
        Some(nick)
    }

    fn start_online_action(&mut self, ctx: &egui::Context, is_host: bool) {
        if self.connecting {
            return;
        }
        let Some(nick) = self.save_nickname() else {
            return;
        };
        let pw = {
            let trimmed = self.room_password.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_string())
            }
        };

        let action = if is_host {
            let name = self.room_name.trim();
            let final_name = if name.is_empty() {
                format!("{nick}的房间")
            } else {
                name.to_string()
            };
            StartAction::CreateRoom {
                name: final_name,
                password: pw,
            }
        } else {
            let rid = self.join_room_id.trim();
            if rid.is_empty() {
                self.status_is_error = true;
                self.status_text = "请输入房间号".to_string();
                return;
            }
            StartAction::JoinRoom {
                room_id: rid.to_string(),
                password: pw,
            }
        };

        // Tear down any previous handle.
        if let Some(prev) = self.signal.take() {
            let _ = prev.cmd_tx.send(SignalCmd::LeaveAndClose);
        }

        self.connecting = true;
        self.status_is_error = false;
        self.status_text = "正在连接信令服务器…".to_string();
        self.signal = Some(signal::connect_and_enter(
            self.config.server_url.clone(),
            nick,
            action,
            ctx.clone(),
        ));
    }

    fn start_direct_room(&mut self, ctx: &egui::Context, initial_link: Option<String>) {
        let Some(nick) = self.save_nickname() else {
            return;
        };

        let remote_invite = if let Some(raw) = initial_link {
            match direct::decode_link(&raw) {
                Ok(inv) => Some(inv),
                Err(e) => {
                    self.status_is_error = true;
                    self.status_text = e;
                    return;
                }
            }
        } else {
            None
        };

        // Tear down any previous room/engine.
        if let Some(p2p) = self.p2p.take() {
            let _ = p2p.cmd_tx.send(KernelCmd::Stop);
        }
        if let Some(sig) = self.signal.take() {
            let _ = sig.cmd_tx.send(SignalCmd::LeaveAndClose);
        }

        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let my_id = format!("d-{:x}", nanos & 0xffff_ffff_ffff);
        let p2p_handle = kernel::start_kernel(my_id.clone(), ctx.clone());

        let mut peers = Vec::new();
        if let Some(inv) = remote_invite {
            let _ = p2p_handle.cmd_tx.send(KernelCmd::UpdatePeer {
                peer_id: inv.peer_id.clone(),
                candidates: inv.candidates.clone(),
                allow_relay: true,
            });
            peers.push(BootstrapPeer {
                identity: PeerIdentity {
                    peer_id: inv.peer_id,
                    display_name: inv.display_name,
                    public_key: String::new(),
                    virtual_ip: Some("10.88.0.2".to_string()),
                },
                candidates: inv.candidates,
                network: Default::default(),
            });
        }

        let my_vip = if peers.is_empty() {
            "10.88.0.2"
        } else {
            "10.88.0.3"
        };
        let self_peer = BootstrapPeer {
            identity: PeerIdentity {
                peer_id: my_id.clone(),
                display_name: nick.clone(),
                public_key: String::new(),
                virtual_ip: Some(my_vip.to_string()),
            },
            candidates: Vec::new(),
            network: Default::default(),
        };

        let summary = RoomSummary {
            id: "直连".to_string(),
            name: "无服务器直连".to_string(),
            has_password: false,
            host_id: if peers.is_empty() {
                my_id
            } else {
                peers[0].identity.peer_id.clone()
            },
            host_name: nick,
            member_count: peers.len() + 1,
            relay_peer_id: None,
        };

        self.p2p = Some(p2p_handle);
        self.active_room = Some(ActiveRoom {
            is_direct: true,
            summary,
            self_peer,
            peers,
            relay_manual: false,
            my_direct_link: String::new(),
            local_nat: NatKind::Unknown,
            peer_status: HashMap::new(),
        });
        self.direct_link_input.clear();
        self.page = Page::InRoom;
        self.status_is_error = false;
        self.status_text = "正在探测本机直连地址…".to_string();
        ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(egui::vec2(420.0, 480.0)));
    }

    fn add_direct_peer_from_input(&mut self) {
        let raw = self.direct_link_input.trim().to_string();
        if raw.is_empty() {
            self.status_is_error = true;
            self.status_text = "请粘贴对方直连链接".to_string();
            return;
        }
        let inv = match direct::decode_link(&raw) {
            Ok(i) => i,
            Err(e) => {
                self.status_is_error = true;
                self.status_text = e;
                return;
            }
        };
        if let Some(p2p) = &self.p2p {
            let _ = p2p.cmd_tx.send(KernelCmd::UpdatePeer {
                peer_id: inv.peer_id.clone(),
                candidates: inv.candidates.clone(),
                allow_relay: true,
            });
        }
        if let Some(room) = &mut self.active_room {
            if inv.peer_id == room.self_peer.identity.peer_id {
                self.status_is_error = true;
                self.status_text = "不能添加自己的链接".to_string();
                return;
            }
            room.peers.retain(|p| p.identity.peer_id != inv.peer_id);
            let next_ip = format!("10.88.0.{}", room.peers.len() + 3);
            let name = inv.display_name.clone();
            room.peers.push(BootstrapPeer {
                identity: PeerIdentity {
                    peer_id: inv.peer_id,
                    display_name: inv.display_name,
                    public_key: String::new(),
                    virtual_ip: Some(next_ip),
                },
                candidates: inv.candidates,
                network: Default::default(),
            });
            room.summary.member_count = room.peers.len() + 1;
            self.direct_link_input.clear();
            self.status_is_error = false;
            self.status_text = format!("已添加 {name}，正在尝试直连…");
        }
    }

    fn start_send_file_to(&mut self, ctx: &egui::Context, target_peer_id: String) {
        let Some(path) = file_transfer::pick_file_dialog() else {
            return;
        };
        let peer_name = self
            .active_room
            .as_ref()
            .and_then(|r| {
                r.peers
                    .iter()
                    .find(|p| p.identity.peer_id == target_peer_id)
                    .map(|p| p.identity.display_name.clone())
            })
            .unwrap_or_else(|| "对方".to_string());
        let id = self.file_transfers.alloc_id();
        match self
            .file_transfers
            .start_send(id, peer_name.clone(), path, ctx.clone())
        {
            Ok((port, name, size)) => {
                if let Some(p2p) = &self.p2p {
                    remote_ui::send_control(
                        &p2p.cmd_tx,
                        &target_peer_id,
                        &ControlMsg::FileOffer {
                            id,
                            name: name.clone(),
                            size,
                            port,
                        },
                    );
                }
                self.status_is_error = false;
                self.status_text = format!(
                    "准备发送 {name} ({}) 给 {peer_name}",
                    file_transfer::format_size(size)
                );
            }
            Err(e) => {
                self.status_is_error = true;
                self.status_text = e;
            }
        }
    }

    fn leave_room(&mut self, ctx: &egui::Context) {
        self.stop_sharing();
        self.remote_viewer = None;
        self.peer_sharing.clear();
        self.peer_stream_offers.clear();
        if let Some(p2p) = self.p2p.take() {
            let _ = p2p.cmd_tx.send(KernelCmd::Stop);
        }
        if let Some(handle) = self.signal.take() {
            let _ = handle.cmd_tx.send(SignalCmd::LeaveAndClose);
        }
        self.active_room = None;
        self.connecting = false;
        self.page = Page::Home;
        self.status_is_error = false;
        self.status_text = "已离开房间".to_string();
        ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(egui::vec2(380.0, 320.0)));
    }

    fn stop_sharing(&mut self) {
        if let Some(sender) = self.share_sender.take() {
            if let Some(p2p) = &self.p2p {
                remote_ui::send_control(&p2p.cmd_tx, &sender.target_peer_id, &ControlMsg::StopShare);
            }
            sender.stop();
        }
    }

    fn start_sharing_to(&mut self, target_peer_id: String) {
        self.stop_sharing();
        let Some(p2p) = &self.p2p else {
            return;
        };
        let sender = ShareSender::start(target_peer_id, self.remote_cfg, p2p.cmd_tx.clone());
        self.share_sender = Some(sender);
        self.status_is_error = false;
        self.status_text = format!(
            "共享中 · {} {}fps {}Mbps",
            self.remote_cfg.resolution.label(),
            self.remote_cfg.fps,
            self.remote_cfg.bitrate_mbps
        );
    }

    fn open_remote_viewer(&mut self, ctx: &egui::Context, peer_id: String) {
        let peer_name = self
            .active_room
            .as_ref()
            .and_then(|r| {
                r.peers
                    .iter()
                    .find(|p| p.identity.peer_id == peer_id)
                    .map(|p| p.identity.display_name.clone())
            })
            .unwrap_or_else(|| "对方".to_string());
        let stream_offer = self.peer_stream_offers.get(&peer_id).and_then(|(port, codec, capture, w, h)| {
            let ip = self
                .active_room
                .as_ref()
                .and_then(|r| r.peer_status.get(&peer_id))
                .and_then(|s| s.endpoint.as_deref())
                .and_then(|ep| ep.parse::<std::net::SocketAddr>().ok())
                .map(|sa| sa.ip())?;
            Some((ip, *port, codec.clone(), capture.clone(), *w, *h))
        });
        self.remote_viewer = Some(RemoteViewer::new(
            peer_id,
            peer_name,
            self.remote_cfg,
            ctx.clone(),
            stream_offer,
        ));
    }

    fn render_remote_viewer(&mut self, ctx: &egui::Context) {
        let Some(viewer) = self.remote_viewer.as_mut() else {
            return;
        };
        let title = format!("远程画面 · {}", viewer.peer_name);
        let peer_id = viewer.from_peer_id.clone();
        let mut close_viewer = false;
        let mut cfg_changed = false;
        let mut toggle_fullscreen = false;
        let mut pending_move: Option<(f32, f32)> = None;
        let mut pending_inputs: Vec<ControlMsg> = Vec::new();
        let mut cfg_copy = viewer.cfg;
        let mut ctrl_enabled = viewer.control_enabled;
        let is_fullscreen = viewer.fullscreen;
        let mut live_fps = viewer.live_fps;
        let mut live_kbps = viewer.live_kbps;
        let mut live_decode_ms = viewer.live_decode_ms;
        let transport_label = viewer.transport_label.clone();

        ctx.show_viewport_immediate(
            egui::ViewportId::from_hash_of("onetable_remote_viewer"),
            egui::ViewportBuilder::default()
                .with_title(title)
                .with_inner_size([1120.0, 670.0])
                .with_min_inner_size([480.0, 320.0]),
            |vctx, _class| {
                if vctx.input(|i| i.viewport().close_requested()) {
                    close_viewer = true;
                }
                // F11 toggles fullscreen cleanly
                if vctx.input(|i| i.key_pressed(egui::Key::F11)) {
                    toggle_fullscreen = true;
                }

                // Upload newest background-decoded frame (zero UI blocking)
                viewer.poll_decoded_frame(vctx);
                live_fps = viewer.live_fps;
                live_kbps = viewer.live_kbps;
                live_decode_ms = viewer.live_decode_ms;
                let tex_id = viewer.texture.as_ref().map(|t| (t.id(), t.size()));

                let hover_top = is_fullscreen
                    && vctx
                        .input(|i| i.pointer.hover_pos())
                        .map(|p| p.y < 46.0)
                        .unwrap_or(false);
                let mut bar_rect: Option<egui::Rect> = None;

                let render_controls = |ui: &mut egui::Ui,
                                       cfg_copy: &mut RemoteConfig,
                                       cfg_changed: &mut bool,
                                       ctrl_enabled: &mut bool,
                                       toggle_fullscreen: &mut bool,
                                       close_viewer: &mut bool,
                                       dark: bool| {
                    let fg = if dark {
                        egui::Color32::from_rgb(230, 232, 236)
                    } else {
                        egui::Color32::from_rgb(82, 82, 91)
                    };
                    egui::ComboBox::from_id_salt("rv_res")
                        .width(62.0)
                        .selected_text(cfg_copy.resolution.label())
                        .show_ui(ui, |ui| {
                            for r in ResolutionPreset::ALL {
                                if ui
                                    .selectable_value(&mut cfg_copy.resolution, r, r.label())
                                    .changed()
                                {
                                    *cfg_changed = true;
                                }
                            }
                        });

                    egui::ComboBox::from_id_salt("rv_fps")
                        .width(68.0)
                        .selected_text(format!("{} fps", cfg_copy.fps))
                        .show_ui(ui, |ui| {
                            for f in RemoteConfig::FPS_OPTIONS {
                                if ui
                                    .selectable_value(&mut cfg_copy.fps, f, format!("{f} fps"))
                                    .changed()
                                {
                                    *cfg_changed = true;
                                }
                            }
                        });

                    egui::ComboBox::from_id_salt("rv_br")
                        .width(74.0)
                        .selected_text(format!("{} Mbps", cfg_copy.bitrate_mbps))
                        .show_ui(ui, |ui| {
                            for b in RemoteConfig::BITRATE_OPTIONS {
                                if ui
                                    .selectable_value(
                                        &mut cfg_copy.bitrate_mbps,
                                        b,
                                        format!("{b} Mbps"),
                                    )
                                    .changed()
                                {
                                    *cfg_changed = true;
                                }
                            }
                        });

                    ui.checkbox(ctrl_enabled, egui::RichText::new("控制").color(fg));

                    ui.label(
                        egui::RichText::new(format!(
                            "{transport_label} · {live_fps} fps · {:.1} Mbps · {live_decode_ms}ms",
                            live_kbps as f32 / 1000.0
                        ))
                        .size(11.5)
                        .monospace()
                        .color(fg),
                    );

                    if ui
                        .small_button(if is_fullscreen { "退出全屏" } else { "全屏" })
                        .on_hover_text("F11")
                        .clicked()
                    {
                        *toggle_fullscreen = true;
                    }
                    if ui.small_button("断开").clicked() {
                        *close_viewer = true;
                    }
                };

                if !is_fullscreen {
                    let resp = egui::TopBottomPanel::top("rv_bar")
                        .exact_height(34.0)
                        .show_separator_line(false)
                        .frame(
                            egui::Frame::NONE
                                .fill(egui::Color32::from_rgb(245, 245, 245))
                                .inner_margin(egui::Margin::symmetric(10, 4)),
                        )
                        .show(vctx, |ui| {
                            ui.horizontal_centered(|ui| {
                                render_controls(
                                    ui,
                                    &mut cfg_copy,
                                    &mut cfg_changed,
                                    &mut ctrl_enabled,
                                    &mut toggle_fullscreen,
                                    &mut close_viewer,
                                    false,
                                );
                            });
                        });
                    bar_rect = Some(resp.response.rect);
                }

                egui::CentralPanel::default()
                    .frame(egui::Frame::NONE.fill(egui::Color32::BLACK))
                    .show(vctx, |ui| {
                        let Some((tid, tsize)) = tex_id else {
                            ui.centered_and_justified(|ui| {
                                ui.label(
                                    egui::RichText::new("等待画面传输…")
                                        .color(egui::Color32::from_rgb(180, 180, 190)),
                                );
                            });
                            return;
                        };

                        let avail = ui.available_size();
                        let aspect = tsize[0].max(1) as f32 / tsize[1].max(1) as f32;
                        let draw_size = if avail.x / avail.y > aspect {
                            egui::vec2(avail.y * aspect, avail.y)
                        } else {
                            egui::vec2(avail.x, avail.x / aspect)
                        };

                        let (rect, _resp) =
                            ui.allocate_exact_size(avail, egui::Sense::click_and_drag());
                        let img_rect = egui::Rect::from_center_size(rect.center(), draw_size);
                        ui.painter().image(
                            tid,
                            img_rect,
                            egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
                            egui::Color32::WHITE,
                        );

                        // Edge-reveal translucent HUD bar when in fullscreen
                        if hover_top {
                            let area_resp = egui::Area::new(egui::Id::new("rv_fs_hud"))
                                .anchor(egui::Align2::CENTER_TOP, egui::vec2(0.0, 8.0))
                                .order(egui::Order::Foreground)
                                .show(vctx, |ui| {
                                    egui::Frame::NONE
                                        .fill(egui::Color32::from_rgba_unmultiplied(18, 18, 22, 215))
                                        .corner_radius(egui::CornerRadius::same(6))
                                        .inner_margin(egui::Margin::symmetric(12, 6))
                                        .show(ui, |ui| {
                                            ui.horizontal(|ui| {
                                                render_controls(
                                                    ui,
                                                    &mut cfg_copy,
                                                    &mut cfg_changed,
                                                    &mut ctrl_enabled,
                                                    &mut toggle_fullscreen,
                                                    &mut close_viewer,
                                                    true,
                                                );
                                            });
                                        });
                                });
                            bar_rect = Some(area_resp.response.rect);
                        }

                        if ctrl_enabled {
                            let pointer_pos = vctx.input(|i| i.pointer.hover_pos());
                            let over_bar = match (pointer_pos, bar_rect) {
                                (Some(p), Some(br)) => br.contains(p),
                                _ => false,
                            };

                            if !over_bar {
                                if let Some(pos) = pointer_pos {
                                    if img_rect.contains(pos) {
                                        let nx = ((pos.x - img_rect.left()) / img_rect.width())
                                            .clamp(0.0, 1.0);
                                        let ny = ((pos.y - img_rect.top()) / img_rect.height())
                                            .clamp(0.0, 1.0);
                                        if vctx.input(|i| i.pointer.delta().length_sq() > 0.01) {
                                            pending_move = Some((nx, ny));
                                        }
                                    }
                                }

                                let events = vctx.input(|i| i.events.clone());
                                for ev in events {
                                    match ev {
                                        egui::Event::PointerButton {
                                            pos,
                                            button,
                                            pressed,
                                            ..
                                        } => {
                                            if img_rect.contains(pos) {
                                                let btn = match button {
                                                    egui::PointerButton::Primary => 0,
                                                    egui::PointerButton::Secondary => 1,
                                                    egui::PointerButton::Middle => 2,
                                                    _ => continue,
                                                };
                                                pending_inputs.push(ControlMsg::MouseButton {
                                                    button: btn,
                                                    down: pressed,
                                                });
                                            }
                                        }
                                        egui::Event::MouseWheel { unit, delta, .. } => {
                                            if delta.y.abs() > 0.0 {
                                                let wheel = match unit {
                                                    egui::MouseWheelUnit::Line => delta.y * 120.0,
                                                    egui::MouseWheelUnit::Point => delta.y * 2.5,
                                                    egui::MouseWheelUnit::Page => delta.y * 360.0,
                                                };
                                                pending_inputs
                                                    .push(ControlMsg::MouseWheel { delta_y: wheel });
                                            }
                                        }
                                        egui::Event::Key { key, pressed, .. } => {
                                            if key == egui::Key::F11 {
                                                continue;
                                            }
                                            if let Some(vk) = remote_ui::egui_key_to_vk(key) {
                                                pending_inputs.push(ControlMsg::Key {
                                                    vk,
                                                    down: pressed,
                                                });
                                            }
                                        }
                                        _ => {}
                                    }
                                }
                            }
                        }
                    });

                if toggle_fullscreen {
                    let next_fs = !is_fullscreen;
                    viewer.fullscreen = next_fs;
                    vctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(next_fs));
                }
            },
        );

        viewer.cfg = cfg_copy;
        viewer.control_enabled = ctrl_enabled;
        if let Some(p2p) = &self.p2p {
            if cfg_changed {
                remote_ui::send_control(&p2p.cmd_tx, &peer_id, &ControlMsg::SetConfig(cfg_copy));
            }
            if let Some((nx, ny)) = pending_move {
                remote_ui::send_control(&p2p.cmd_tx, &peer_id, &ControlMsg::MouseMove { nx, ny });
            }
            for msg in pending_inputs {
                remote_ui::send_control(&p2p.cmd_tx, &peer_id, &msg);
            }
        }
        if close_viewer {
            self.remote_viewer = None;
        }
    }

    fn poll_signal(&mut self, ctx: &egui::Context) {
        let mut events = Vec::new();
        if let Some(handle) = &self.signal {
            while let Ok(ev) = handle.evt_rx.try_recv() {
                events.push(ev);
            }
        }

        for ev in events {
            match ev {
                SignalEvent::Connecting => {
                    self.connecting = true;
                    self.status_is_error = false;
                    self.status_text = "正在连接信令服务器…".to_string();
                }
                SignalEvent::RoomJoined {
                    room,
                    self_peer,
                    peers,
                } => {
                    self.connecting = false;
                    self.status_is_error = false;
                    self.status_text = format!("心跳保持中 · 房间 {}（{} 人）", room.id, peers.len() + 1);

                    // Start lightweight UDP P2P heartbeat engine ONLY (all features remain OFF).
                    if let Some(old_p2p) = self.p2p.take() {
                        let _ = old_p2p.cmd_tx.send(KernelCmd::Stop);
                    }
                    let p2p_handle = kernel::start_kernel(
                        self_peer.identity.peer_id.clone(),
                        ctx.clone(),
                    );
                    for p in &peers {
                        if !p.candidates.is_empty() {
                            let _ = p2p_handle.cmd_tx.send(KernelCmd::UpdatePeer {
                                peer_id: p.identity.peer_id.clone(),
                                candidates: p.candidates.clone(),
                                allow_relay: p.network.allow_relay,
                            });
                        }
                    }
                    self.p2p = Some(p2p_handle);

                    self.active_room = Some(ActiveRoom {
                        is_direct: false,
                        summary: room,
                        self_peer,
                        peers,
                        relay_manual: false,
                        my_direct_link: String::new(),
                        local_nat: NatKind::Unknown,
                        peer_status: HashMap::new(),
                    });
                    self.page = Page::InRoom;
                    ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(egui::vec2(420.0, 460.0)));
                }
                SignalEvent::PeerJoined(peer) => {
                    if let Some(p2p) = &self.p2p {
                        if !peer.candidates.is_empty() {
                            let _ = p2p.cmd_tx.send(KernelCmd::UpdatePeer {
                                peer_id: peer.identity.peer_id.clone(),
                                candidates: peer.candidates.clone(),
                                allow_relay: peer.network.allow_relay,
                            });
                        }
                    }
                    if let Some(room) = &mut self.active_room {
                        room.peers.retain(|p| p.identity.peer_id != peer.identity.peer_id);
                        let name = peer.identity.display_name.clone();
                        room.peers.push(peer);
                        room.summary.member_count = room.peers.len() + 1;
                        self.status_is_error = false;
                        self.status_text = format!("{name} 加入房间");
                    }
                }
                SignalEvent::PeerLeft(peer_id) => {
                    self.peer_sharing.remove(&peer_id);
                    self.peer_stream_offers.remove(&peer_id);
                    if let Some(p2p) = &self.p2p {
                        let _ = p2p.cmd_tx.send(KernelCmd::RemovePeer(peer_id.clone()));
                    }
                    if let Some(room) = &mut self.active_room {
                        room.peers.retain(|p| p.identity.peer_id != peer_id);
                        room.peer_status.remove(&peer_id);
                        room.summary.member_count = room.peers.len() + 1;
                        self.status_is_error = false;
                        self.status_text = "有成员离开房间".to_string();
                    }
                }
                SignalEvent::PeerCandidatesUpdated {
                    peer_id,
                    candidates,
                } => {
                    if let Some(p2p) = &self.p2p {
                        let _ = p2p.cmd_tx.send(KernelCmd::UpdatePeer {
                            peer_id: peer_id.clone(),
                            candidates: candidates.clone(),
                            allow_relay: true,
                        });
                    }
                    if let Some(room) = &mut self.active_room {
                        if let Some(p) = room.peers.iter_mut().find(|p| p.identity.peer_id == peer_id) {
                            p.candidates = candidates;
                        }
                    }
                }
                SignalEvent::RelayChanged {
                    relay_peer_id,
                    manual,
                } => {
                    if let Some(room) = &mut self.active_room {
                        room.summary.relay_peer_id = relay_peer_id;
                        room.relay_manual = manual;
                    }
                }
                SignalEvent::Kicked(reason) => {
                    if let Some(p2p) = self.p2p.take() {
                        let _ = p2p.cmd_tx.send(KernelCmd::Stop);
                    }
                    self.signal = None;
                    self.active_room = None;
                    self.connecting = false;
                    self.page = Page::Home;
                    self.status_is_error = true;
                    self.status_text = reason;
                    ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(egui::vec2(380.0, 320.0)));
                }
                SignalEvent::Error(msg) => {
                    self.connecting = false;
                    self.status_is_error = true;
                    self.status_text = msg;
                }
                SignalEvent::Disconnected(reason) => {
                    if let Some(p2p) = self.p2p.take() {
                        let _ = p2p.cmd_tx.send(KernelCmd::Stop);
                    }
                    self.signal = None;
                    self.connecting = false;
                    if self.active_room.is_some() {
                        self.active_room = None;
                        self.page = Page::Home;
                        ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(egui::vec2(380.0, 320.0)));
                    }
                    if !self.status_is_error {
                        self.status_text = reason;
                    }
                }
            }
        }

        // Poll local P2P UDP heartbeat events
        let mut p2p_events = Vec::new();
        if let Some(p2p) = &self.p2p {
            while let Ok(ev) = p2p.evt_rx.try_recv() {
                p2p_events.push(ev);
            }
        }
        for ev in p2p_events {
            match ev {
                KernelEvent::LocalCandidates {
                    candidates: cands,
                    nat_kind,
                } => {
                    if let Some(sig) = &self.signal {
                        let _ = sig.cmd_tx.send(SignalCmd::UpdateCandidates {
                            candidates: cands.clone(),
                            nat_type: nat_kind.as_signal_str().to_string(),
                        });
                    }
                    if let Some(room) = &mut self.active_room {
                        room.self_peer.candidates = cands.clone();
                        room.local_nat = nat_kind;
                        if room.is_direct {
                            let inv = DirectInvite {
                                peer_id: room.self_peer.identity.peer_id.clone(),
                                display_name: room.self_peer.identity.display_name.clone(),
                                candidates: cands,
                            };
                            room.my_direct_link = direct::encode_link(&inv);
                            self.status_is_error = false;
                            self.status_text = format!(
                                "直连链接已生成 · 本机 {}",
                                nat_kind.label_zh()
                            );
                        }
                    }
                }
                KernelEvent::PeerUpdate {
                    peer_id,
                    mode,
                    rtt_ms,
                    endpoint,
                    stats,
                } => {
                    if let Some(room) = &mut self.active_room {
                        let was_alive = room
                            .peer_status
                            .get(&peer_id)
                            .map(|s| s.mode != LinkMode::Probing)
                            .unwrap_or(false);
                        let alive = mode != LinkMode::Probing;
                        let mode_copy = mode.clone();
                        room.peer_status.insert(
                            peer_id.clone(),
                            PeerLinkStatus {
                                mode,
                                rtt_ms,
                                endpoint,
                                stats,
                            },
                        );
                        if alive && !was_alive {
                            let name = room
                                .peers
                                .iter()
                                .find(|p| p.identity.peer_id == peer_id)
                                .map(|p| p.identity.display_name.as_str())
                                .unwrap_or("成员");
                            self.status_is_error = false;
                            let kind = match mode_copy {
                                LinkMode::Direct { channel: ChannelKind::Lan } => "已连接（局域网）",
                                LinkMode::Direct { channel: ChannelKind::Ipv6 } => "已连接（IPv6）",
                                LinkMode::Direct { channel: ChannelKind::P2p } => "已连接（P2P）",
                                LinkMode::Relay { .. } => "已中继连接",
                                LinkMode::Probing => "连接中",
                            };
                            self.status_text = match rtt_ms {
                                Some(ms) => format!("{kind} {name}（{ms} ms）"),
                                None => format!("{kind} {name}"),
                            };
                        } else if !alive && was_alive {
                            self.status_is_error = false;
                            self.status_text = "连接中断，重连中…".to_string();
                        }
                    }
                }
                KernelEvent::NeedReconnectRefresh => {
                    if let Some(p2p) = &self.p2p {
                        let _ = p2p.cmd_tx.send(KernelCmd::RefreshCandidates);
                    }
                    self.status_is_error = false;
                    self.status_text = "检测到通道中断，正在刷新地址重连…".to_string();
                }
                KernelEvent::DataReceived {
                    from_peer_id,
                    payload,
                    ..
                } => {
                    if payload.first().copied() == Some(PKT_FRAME_CHUNK) {
                        // Mark peer as actively sharing; NEVER auto-popup the viewer window!
                        let first_seen = !self.peer_sharing.contains_key(&from_peer_id);
                        self.peer_sharing
                            .insert(from_peer_id.clone(), std::time::Instant::now());
                        if first_seen {
                            ctx.request_repaint();
                        }
                        if let Some(viewer) = &mut self.remote_viewer {
                            if viewer.from_peer_id == from_peer_id {
                                viewer.push_chunk(&payload);
                            }
                        }
                    } else if payload.first().copied() == Some(PKT_CONTROL_JSON) {
                        if let Some(msg) = remote::decode_control(&payload) {
                            match msg {
                                ControlMsg::SetConfig(next_cfg) => {
                                    self.remote_cfg = next_cfg;
                                    if let Some(sender) = &self.share_sender {
                                        sender.update_config(next_cfg);
                                    }
                                    self.status_is_error = false;
                                    self.status_text = format!(
                                        "远端已调整：{} {}fps {}Mbps",
                                        next_cfg.resolution.label(),
                                        next_cfg.fps,
                                        next_cfg.bitrate_mbps
                                    );
                                }
                                ControlMsg::StartShare => {
                                    self.peer_sharing
                                        .insert(from_peer_id.clone(), std::time::Instant::now());
                                    let name = self
                                        .active_room
                                        .as_ref()
                                        .and_then(|r| {
                                            r.peers
                                                .iter()
                                                .find(|p| p.identity.peer_id == from_peer_id)
                                                .map(|p| p.identity.display_name.as_str())
                                        })
                                        .unwrap_or("对方");
                                    self.status_is_error = false;
                                    self.status_text = format!("{name} 正在共享桌面，点击图标观看");
                                }
                                ControlMsg::StopShare => {
                                    self.peer_sharing.remove(&from_peer_id);
                                    self.peer_stream_offers.remove(&from_peer_id);
                                    if self.remote_viewer.as_ref().map(|v| v.from_peer_id.as_str())
                                        == Some(from_peer_id.as_str())
                                    {
                                        self.remote_viewer = None;
                                        self.status_is_error = false;
                                        self.status_text = "对方已停止共享".to_string();
                                    }
                                }
                                ControlMsg::StreamOffer {
                                    port,
                                    codec,
                                    capture,
                                    width,
                                    height,
                                } => {
                                    self.peer_sharing
                                        .insert(from_peer_id.clone(), std::time::Instant::now());
                                    self.peer_stream_offers.insert(
                                        from_peer_id.clone(),
                                        (port, codec, capture, width, height),
                                    );
                                }
                                ControlMsg::FileOffer {
                                    id,
                                    name,
                                    size,
                                    port,
                                } => {
                                    let endpoint_ip = self
                                        .active_room
                                        .as_ref()
                                        .and_then(|r| r.peer_status.get(&from_peer_id))
                                        .and_then(|s| s.endpoint.as_deref())
                                        .and_then(|ep| ep.parse::<std::net::SocketAddr>().ok())
                                        .map(|sa| sa.ip());
                                    let peer_name = self
                                        .active_room
                                        .as_ref()
                                        .and_then(|r| {
                                            r.peers
                                                .iter()
                                                .find(|p| p.identity.peer_id == from_peer_id)
                                                .map(|p| p.identity.display_name.clone())
                                        })
                                        .unwrap_or_else(|| "对方".to_string());
                                    if let Some(ip) = endpoint_ip {
                                        self.file_transfers.pending_offers.push(
                                            file_transfer::PendingOffer {
                                                id,
                                                from_peer_id: from_peer_id.clone(),
                                                peer_name: peer_name.clone(),
                                                peer_ip: ip,
                                                port,
                                                file_name: name.clone(),
                                                total: size,
                                            },
                                        );
                                        self.status_is_error = false;
                                        self.status_text = format!(
                                            "{peer_name} 发来文件：{name} ({})，请选择保存位置",
                                            file_transfer::format_size(size)
                                        );
                                    } else {
                                        if let Some(p2p) = &self.p2p {
                                            remote_ui::send_control(
                                                &p2p.cmd_tx,
                                                &from_peer_id,
                                                &ControlMsg::FileReject { id },
                                            );
                                        }
                                        self.status_is_error = true;
                                        self.status_text = "未获取对方直连地址，无法接收文件".to_string();
                                    }
                                }
                                ControlMsg::FileReject { id } => {
                                    if let Some(item) =
                                        self.file_transfers.items.iter_mut().find(|i| i.id == id)
                                    {
                                        item.state = TransferState::Failed("对方无法直连".to_string());
                                    }
                                }
                                other => {
                                    if self.allow_remote_control && self.share_sender.is_some() {
                                        remote::input::apply_input(&other);
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    fn fixed_input(ui: &mut egui::Ui, value: &mut String, width: f32, hint: &str, password: bool) -> egui::Response {
        ui.add_sized(
            [width, ROW_H],
            egui::TextEdit::singleline(value)
                .password(password)
                .hint_text(hint)
                .vertical_align(egui::Align::Center),
        )
    }

    fn fixed_label(ui: &mut egui::Ui, text: &str, width: f32) {
        ui.add_sized([width, ROW_H], egui::Label::new(text).selectable(false));
    }

    fn poll_updater(&mut self, ctx: &egui::Context) {
        let mut events = Vec::new();
        if let Some(handle) = &self.updater {
            while let Ok(ev) = handle.rx.try_recv() {
                events.push(ev);
            }
        }
        for ev in events {
            match ev {
                UpdateEvent::UpToDate => {
                    self.update_checking = false;
                    self.available_update = None;
                    self.updater = None;
                    self.status_is_error = false;
                    self.status_text = format!("已是最新版本 v{}", updater::LOCAL_VERSION);
                }
                UpdateEvent::Available(info) => {
                    self.update_checking = false;
                    self.updater = None;
                    self.status_is_error = false;
                    self.status_text = if info.notes.is_empty() {
                        format!("发现新版本 v{}，点击「更新」安装", info.version)
                    } else {
                        format!("发现新版本：{}", info.notes)
                    };
                    self.available_update = Some(info);
                }
                UpdateEvent::Downloading => {
                    self.update_downloading = true;
                    self.status_is_error = false;
                    self.status_text = "正在下载更新…".to_string();
                }
                UpdateEvent::ReadyToRestart => {
                    self.update_downloading = false;
                    self.updater = None;
                    self.status_is_error = false;
                    self.status_text = "更新已就绪，正在重启…".to_string();
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
                UpdateEvent::Error(msg) => {
                    self.update_checking = false;
                    self.update_downloading = false;
                    self.updater = None;
                    self.status_is_error = true;
                    self.status_text = msg;
                }
            }
        }
    }

    fn trigger_check_update(&mut self, ctx: &egui::Context) {
        if self.update_checking || self.update_downloading {
            return;
        }
        self.update_checking = true;
        self.status_is_error = false;
        self.status_text = "正在检查更新…".to_string();
        self.updater = Some(updater::check_update(ctx.clone()));
    }

    fn trigger_install_update(&mut self, ctx: &egui::Context) {
        if self.update_downloading {
            return;
        }
        let url = self
            .available_update
            .as_ref()
            .map(|u| u.download_url.clone())
            .unwrap_or_default();
        self.update_downloading = true;
        self.status_is_error = false;
        self.status_text = "正在下载更新…".to_string();
        self.updater = Some(updater::download_and_install(url, ctx.clone()));
    }

    fn render_top_bar(
        &mut self,
        ctx: &egui::Context,
        title: &str,
        show_back: bool,
        show_settings: bool,
    ) {
        let do_check_update = false;
        let mut do_install_update = false;
        let has_update = self.available_update.is_some();
        let checking = self.update_checking;
        let downloading = self.update_downloading;

        egui::TopBottomPanel::top("top_bar")
            .exact_height(34.0).show_separator_line(false)
            .frame(
                egui::Frame::NONE
                    .fill(egui::Color32::from_rgb(245, 245, 245))
                    .inner_margin(egui::Margin::symmetric(12, 4)),
            )
            .show(ctx, |ui| {
                ui.horizontal_centered(|ui| {
                    ui.label(egui::RichText::new(title).strong().size(13.5));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if show_back && ui.add_sized([46.0, 22.0], egui::Button::new("返回")).clicked() {
                            if self.page == Page::Settings {
                                self.server_url = self.config.server_url.clone();
                            }
                            self.connecting = false;
                            self.page = Page::Home;
                            self.status_is_error = false;
                            self.status_text = "就绪".to_string();
                        }
                        if show_settings && ui.add_sized([46.0, 22.0], egui::Button::new("设置")).clicked() {
                            self.server_url = self.config.server_url.clone();
                            self.page = Page::Settings;
                        }
                        if show_settings {
                            if has_update {
                                let btn = egui::Button::new(
                                    egui::RichText::new(if downloading { "更新中" } else { "有更新" })
                                        .color(egui::Color32::WHITE),
                                )
                                .fill(egui::Color32::from_rgb(22, 163, 74));
                                if ui.add_enabled(!downloading, btn).clicked() {
                                    do_install_update = true;
                                }
                            } else if checking {
                                ui.label(
                                    egui::RichText::new("检查中…")
                                        .size(11.0)
                                        .color(egui::Color32::GRAY),
                                );
                            }
                        }
                    });
                });
            });

        if do_check_update {
            self.trigger_check_update(ctx);
        } else if do_install_update {
            self.trigger_install_update(ctx);
        }
    }

    fn render_status_bar(&self, ctx: &egui::Context) {
        egui::TopBottomPanel::bottom("status_bar")
            .exact_height(24.0).show_separator_line(false)
            .frame(
                egui::Frame::NONE
                    .fill(egui::Color32::from_rgb(240, 240, 240))
                    .inner_margin(egui::Margin::symmetric(12, 2)),
            )
            .show(ctx, |ui| {
                ui.horizontal_centered(|ui| {
                    let color = if self.status_is_error {
                        egui::Color32::from_rgb(200, 30, 30)
                    } else {
                        egui::Color32::from_rgb(82, 82, 91)
                    };
                    ui.label(egui::RichText::new(&self.status_text).size(11.5).color(color));
                });
            });
    }

    fn render_section_header(ui: &mut egui::Ui, label: &str) {
        ui.allocate_ui_with_layout(
            egui::vec2(ui.available_width(), 18.0),
            egui::Layout::left_to_right(egui::Align::Center),
            |ui| {
                ui.label(
                    egui::RichText::new(label)
                        .size(11.5)
                        .strong()
                        .color(egui::Color32::from_rgb(82, 82, 91)),
                );

            },
        );
    }

    fn open_lobby(&mut self, ctx: &egui::Context) {
        if self.save_nickname().is_none() {
            return;
        }
        self.page = Page::Lobby;
        ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(egui::vec2(440.0, 460.0)));
        self.refresh_lobby(ctx);
    }

    fn refresh_lobby(&mut self, ctx: &egui::Context) {
        self.lobby_loading = true;
        self.status_is_error = false;
        self.status_text = "正在刷新房间大厅…".to_string();
        self.lobby_rx = Some(signal::fetch_rooms(
            self.config.server_url.clone(),
            ctx.clone(),
        ));
    }

    fn poll_lobby(&mut self) {
        let Some(rx) = &self.lobby_rx else {
            return;
        };
        if let Ok(res) = rx.try_recv() {
            self.lobby_loading = false;
            self.lobby_rx = None;
            match res {
                Ok(rooms) => {
                    self.status_is_error = false;
                    self.status_text = format!("大厅共 {} 个房间", rooms.len());
                    self.lobby_rooms = rooms;
                }
                Err(e) => {
                    self.status_is_error = true;
                    self.status_text = e;
                }
            }
        }
    }

    fn render_lobby(&mut self, ctx: &egui::Context) {
        let mut go_back = false;
        let mut do_refresh = false;
        let mut go_create = false;
        let mut join_direct: Option<String> = None;
        let mut join_with_pw: Option<String> = None;

        egui::TopBottomPanel::top("lobby_top_bar")
            .exact_height(34.0)
            .show_separator_line(false)
            .frame(
                egui::Frame::NONE
                    .fill(egui::Color32::from_rgb(245, 245, 245))
                    .inner_margin(egui::Margin::symmetric(12, 4)),
            )
            .show(ctx, |ui| {
                ui.horizontal_centered(|ui| {
                    ui.label(egui::RichText::new("房间大厅").strong().size(13.5));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.add_sized([46.0, 22.0], egui::Button::new("返回")).clicked() {
                            go_back = true;
                        }
                        if ui
                            .add_enabled(
                                !self.lobby_loading,
                                egui::Button::new(if self.lobby_loading { "刷新中" } else { "刷新" })
                                    .min_size(egui::vec2(52.0, 22.0)),
                            )
                            .clicked()
                        {
                            do_refresh = true;
                        }
                    });
                });
            });

        self.render_status_bar(ctx);

        egui::CentralPanel::default()
            .frame(
                egui::Frame::NONE
                    .fill(egui::Color32::WHITE)
                    .inner_margin(egui::Margin::symmetric(12, 12)),
            )
            .show(ctx, |ui| {
                let gap = ui.spacing().item_spacing.x;
                let total_w = ui.available_width();

                ui.allocate_ui_with_layout(
                    egui::vec2(total_w, ROW_H),
                    egui::Layout::left_to_right(egui::Align::Center),
                    |ui| {
                        if ui
                            .add_sized([BTN_LEFT_W, ROW_H], egui::Button::new("创建房间"))
                            .clicked()
                        {
                            go_create = true;
                        }
                        let input_w = (total_w - BTN_LEFT_W - BTN_JOIN_W - gap * 2.0).max(80.0);
                        let resp = Self::fixed_input(
                            ui,
                            &mut self.join_room_id,
                            input_w,
                            "输入房间号",
                            false,
                        );
                        let enter_join =
                            resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                        if enter_join
                            || ui
                                .add_sized([BTN_JOIN_W, ROW_H], egui::Button::new("加入"))
                                .clicked()
                        {
                            let rid = self.join_room_id.trim().to_string();
                            if !rid.is_empty() {
                                join_with_pw = Some(rid);
                            }
                        }
                    },
                );

                ui.add_space(12.0);
                Self::render_section_header(
                    ui,
                    &format!("当前房间（{}）", self.lobby_rooms.len()),
                );
                ui.add_space(6.0);

                if self.lobby_rooms.is_empty() {
                    ui.add_space(24.0);
                    ui.centered_and_justified(|ui| {
                        ui.label(
                            egui::RichText::new(if self.lobby_loading {
                                "加载中…"
                            } else {
                                "大厅暂无房间，点击上方创建"
                            })
                            .size(12.0)
                            .color(egui::Color32::GRAY),
                        );
                    });
                } else {
                    egui::ScrollArea::vertical().show(ui, |ui| {
                        for r in &self.lobby_rooms {
                            egui::Frame::NONE
                                .fill(egui::Color32::from_rgb(247, 247, 248))
                                .corner_radius(egui::CornerRadius::same(3))
                                .inner_margin(egui::Margin::symmetric(10, 7))
                                .show(ui, |ui| {
                                    ui.allocate_ui_with_layout(
                                        egui::vec2(ui.available_width(), 24.0),
                                        egui::Layout::left_to_right(egui::Align::Center),
                                        |ui| {
                                            ui.label(
                                                egui::RichText::new(&r.name).strong().size(12.5),
                                            );
                                            if r.has_password {
                                                ui.label(
                                                    egui::RichText::new("[加密]")
                                                        .size(11.0)
                                                        .color(egui::Color32::from_rgb(217, 119, 6)),
                                                );
                                            }
                                            ui.label(
                                                egui::RichText::new(format!(
                                                    "{} · {}",
                                                    r.host_name, r.id
                                                ))
                                                .size(11.0)
                                                .color(egui::Color32::GRAY),
                                            );
                                            ui.with_layout(
                                                egui::Layout::right_to_left(egui::Align::Center),
                                                |ui| {
                                                    if ui
                                                        .add_sized(
                                                            [46.0, 22.0],
                                                            egui::Button::new("加入"),
                                                        )
                                                        .clicked()
                                                    {
                                                        if r.has_password {
                                                            join_with_pw = Some(r.id.clone());
                                                        } else {
                                                            join_direct = Some(r.id.clone());
                                                        }
                                                    }
                                                    ui.label(
                                                        egui::RichText::new(format!(
                                                            "{} 人",
                                                            r.member_count
                                                        ))
                                                        .size(11.5)
                                                        .monospace()
                                                        .color(egui::Color32::from_rgb(82, 82, 91)),
                                                    );
                                                },
                                            );
                                        },
                                    );
                                });
                            ui.add_space(4.0);
                        }
                    });
                }
            });

        if go_back {
            self.page = Page::Home;
            self.status_is_error = false;
            self.status_text = "就绪".to_string();
            ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(egui::vec2(380.0, 320.0)));
        } else if do_refresh {
            self.refresh_lobby(ctx);
        } else if go_create {
            self.page = Page::OnlineRoom { is_host: true };
            self.status_is_error = false;
            self.status_text = "就绪".to_string();
            ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(egui::vec2(380.0, 320.0)));
        } else if let Some(rid) = join_direct {
            self.join_room_id = rid;
            self.room_password.clear();
            self.start_online_action(ctx, false);
        } else if let Some(rid) = join_with_pw {
            self.join_room_id = rid;
            self.page = Page::OnlineRoom { is_host: false };
            self.status_is_error = false;
            self.status_text = "就绪".to_string();
            ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(egui::vec2(380.0, 320.0)));
        }
    }

    fn render_home(&mut self, ctx: &egui::Context) {
        self.render_top_bar(ctx, "oneTable", false, true);

        self.render_status_bar(ctx);

        egui::CentralPanel::default()
            .frame(
                egui::Frame::NONE
                    .fill(egui::Color32::WHITE)
                    .inner_margin(egui::Margin::symmetric(14, 12)),
            )
            .show(ctx, |ui| {
                let gap = ui.spacing().item_spacing.x;
                let card_pad = 10.0;
                let inner_w = (ui.available_width() - card_pad * 2.0).max(160.0);

                // 1. Identity strip
                egui::Frame::NONE
                    .fill(egui::Color32::from_rgb(247, 247, 248))
                    .corner_radius(egui::CornerRadius::same(4))
                    .inner_margin(egui::Margin::symmetric(card_pad as i8, 8))
                    .show(ui, |ui| {
                        ui.allocate_ui_with_layout(
                            egui::vec2(inner_w, ROW_H),
                            egui::Layout::left_to_right(egui::Align::Center),
                            |ui| {
                                Self::fixed_label(ui, "昵称", LABEL_W);
                                let input_w = (inner_w - LABEL_W - gap).max(80.0);
                                Self::fixed_input(
                                    ui,
                                    &mut self.nickname,
                                    input_w,
                                    "输入显示昵称",
                                    false,
                                );
                            },
                        );
                    });

                ui.add_space(10.0);

                // 2. Primary Mode Card: Signaling Server (Lobby / Create / Join by ID)
                egui::Frame::NONE
                    .fill(egui::Color32::from_rgb(247, 247, 248))
                    .corner_radius(egui::CornerRadius::same(4))
                    .inner_margin(egui::Margin::symmetric(card_pad as i8, 10))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.label(
                                egui::RichText::new("联机房间")
                                    .size(12.5)
                                    .strong()
                                    .color(egui::Color32::from_rgb(24, 24, 27)),
                            );
                            ui.label(
                                egui::RichText::new("信令大厅 · 自动打洞")
                                    .size(11.0)
                                    .color(egui::Color32::from_rgb(113, 113, 122)),
                            );
                        });
                        ui.add_space(8.0);

                        let half_w = ((inner_w - gap) * 0.5).max(80.0);
                        ui.allocate_ui_with_layout(
                            egui::vec2(inner_w, ROW_H),
                            egui::Layout::left_to_right(egui::Align::Center),
                            |ui| {
                                if ui
                                    .add_sized(
                                        [half_w, ROW_H],
                                        egui::Button::new(
                                            egui::RichText::new("浏览大厅")
                                                .color(egui::Color32::WHITE),
                                        )
                                        .fill(egui::Color32::from_rgb(37, 99, 235)),
                                    )
                                    .clicked()
                                {
                                    self.open_lobby(ctx);
                                }
                                if ui
                                    .add_sized([half_w, ROW_H], egui::Button::new("创建房间"))
                                    .clicked()
                                {
                                    if self.save_nickname().is_some() {
                                        self.page = Page::OnlineRoom { is_host: true };
                                        self.status_is_error = false;
                                        self.status_text = "就绪".to_string();
                                    }
                                }
                            },
                        );

                        ui.add_space(6.0);
                        ui.allocate_ui_with_layout(
                            egui::vec2(inner_w, ROW_H),
                            egui::Layout::left_to_right(egui::Align::Center),
                            |ui| {
                                let input_w = (inner_w - BTN_JOIN_W - gap).max(80.0);
                                let resp = Self::fixed_input(
                                    ui,
                                    &mut self.join_room_id,
                                    input_w,
                                    "输入房间号直接加入",
                                    false,
                                );
                                let enter_join = resp.lost_focus()
                                    && ui.input(|i| i.key_pressed(egui::Key::Enter));

                                if enter_join
                                    || ui
                                        .add_sized([BTN_JOIN_W, ROW_H], egui::Button::new("加入"))
                                        .clicked()
                                {
                                    if self.save_nickname().is_some() {
                                        if self.join_room_id.trim().is_empty() {
                                            self.status_is_error = true;
                                            self.status_text = "请输入房间号".to_string();
                                        } else {
                                            self.page = Page::OnlineRoom { is_host: false };
                                            self.status_is_error = false;
                                            self.status_text = "就绪".to_string();
                                        }
                                    }
                                }
                            },
                        );
                    });

                ui.add_space(10.0);

                // 3. Secondary Mode Card: Serverless Direct Link
                egui::Frame::NONE
                    .fill(egui::Color32::from_rgb(247, 247, 248))
                    .corner_radius(egui::CornerRadius::same(4))
                    .inner_margin(egui::Margin::symmetric(card_pad as i8, 10))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.label(
                                egui::RichText::new("无服务器直连")
                                    .size(12.5)
                                    .strong()
                                    .color(egui::Color32::from_rgb(24, 24, 27)),
                            );
                            ui.label(
                                egui::RichText::new("复制链接 · 点对点")
                                    .size(11.0)
                                    .color(egui::Color32::from_rgb(113, 113, 122)),
                            );
                        });
                        ui.add_space(8.0);
                        ui.allocate_ui_with_layout(
                            egui::vec2(inner_w, ROW_H),
                            egui::Layout::left_to_right(egui::Align::Center),
                            |ui| {
                                if ui
                                    .add_sized([BTN_LEFT_W, ROW_H], egui::Button::new("生成链接"))
                                    .clicked()
                                {
                                    self.start_direct_room(ctx, None);
                                }

                                let input_w = (inner_w - BTN_LEFT_W - BTN_JOIN_W - gap * 2.0).max(80.0);
                                let resp = Self::fixed_input(
                                    ui,
                                    &mut self.direct_link_input,
                                    input_w,
                                    "onetable://...",
                                    false,
                                );
                                let enter_direct = resp.lost_focus()
                                    && ui.input(|i| i.key_pressed(egui::Key::Enter));

                                if enter_direct
                                    || ui
                                        .add_sized([BTN_JOIN_W, ROW_H], egui::Button::new("加入"))
                                        .clicked()
                                {
                                    let raw = self.direct_link_input.trim().to_string();
                                    if raw.is_empty() {
                                        self.status_is_error = true;
                                        self.status_text = "请粘贴直连链接".to_string();
                                    } else {
                                        self.start_direct_room(ctx, Some(raw));
                                    }
                                }
                            },
                        );
                    });
            });
    }

    fn render_online_room(&mut self, ctx: &egui::Context, is_host: bool) {
        self.render_top_bar(
            ctx,
            if is_host {
                "服务器 · 创建房间"
            } else {
                "服务器 · 加入房间"
            },
            true,
            true,
        );

        self.render_status_bar(ctx);

        egui::CentralPanel::default()
            .frame(
                egui::Frame::NONE
                    .fill(egui::Color32::WHITE)
                    .inner_margin(egui::Margin::symmetric(14, 16)),
            )
            .show(ctx, |ui| {
                let gap = ui.spacing().item_spacing.x;
                let total_w = ui.available_width();
                let input_w = (total_w - LABEL_W - gap).max(80.0);

                ui.allocate_ui_with_layout(
                    egui::vec2(total_w, ROW_H),
                    egui::Layout::left_to_right(egui::Align::Center),
                    |ui| {
                        if is_host {
                            Self::fixed_label(ui, "房间名", LABEL_W);
                            Self::fixed_input(ui, &mut self.room_name, input_w, "例如：今晚开黑", false);
                        } else {
                            Self::fixed_label(ui, "房间号", LABEL_W);
                            Self::fixed_input(ui, &mut self.join_room_id, input_w, "输入房间号", false);
                        }
                    },
                );

                ui.add_space(10.0);

                let mut submit = false;
                ui.allocate_ui_with_layout(
                    egui::vec2(total_w, ROW_H),
                    egui::Layout::left_to_right(egui::Align::Center),
                    |ui| {
                        Self::fixed_label(ui, "密码", LABEL_W);
                        let resp =
                            Self::fixed_input(ui, &mut self.room_password, input_w, "可选", true);
                        if resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                            submit = true;
                        }
                    },
                );

                ui.add_space(14.0);

                ui.allocate_ui_with_layout(
                    egui::vec2(total_w, ROW_H),
                    egui::Layout::left_to_right(egui::Align::Center),
                    |ui| {
                        ui.add_space(LABEL_W + gap);
                        let label = if self.connecting {
                            "连接中…"
                        } else if is_host {
                            "创建并进入"
                        } else {
                            "加入房间"
                        };
                        if ui
                            .add_enabled(
                                !self.connecting,
                                egui::Button::new(label).min_size(egui::vec2(98.0, ROW_H)),
                            )
                            .clicked()
                        {
                            submit = true;
                        }
                    },
                );

                if submit {
                    self.start_online_action(ctx, is_host);
                }

                ui.add_space(12.0);
                ui.label(
                    egui::RichText::new(format!("信令：{}", self.config.server_url))
                        .size(11.5)
                        .color(egui::Color32::GRAY),
                );
            });
    }

    fn render_in_room(&mut self, ctx: &egui::Context) {
        let Some(room) = self.active_room.as_ref() else {
            self.page = Page::Home;
            return;
        };

        let local_nat = room.local_nat;
        let has_local_v6 = room
            .self_peer
            .candidates
            .iter()
            .any(|c| c.kind == "ipv6");
        let is_direct = room.is_direct;
        let my_direct_link = room.my_direct_link.clone();
        let room_title = room.summary.name.clone();
        let room_id = room.summary.id.clone();
        let my_id = room.self_peer.identity.peer_id.clone();
        let my_ip = room
            .self_peer
            .identity
            .virtual_ip
            .clone()
            .unwrap_or_else(|| "—".to_string());
        let host_id = room.summary.host_id.clone();
        let is_host = host_id == my_id;
        let relay_id = room.summary.relay_peer_id.clone();
        let relay_manual = room.relay_manual;

        let mut all_members: Vec<(BootstrapPeer, bool)> = vec![(room.self_peer.clone(), true)];
        for p in &room.peers {
            all_members.push((p.clone(), false));
        }
        let status_snapshot: HashMap<String, PeerLinkStatus> = room
            .peer_status
            .iter()
            .map(|(k, v)| {
                (
                    k.clone(),
                    PeerLinkStatus {
                        mode: v.mode.clone(),
                        rtt_ms: v.rtt_ms,
                        endpoint: v.endpoint.clone(),
                        stats: v.stats.clone(),
                    },
                )
            })
            .collect();

        let mut leave_clicked = false;
        let mut copy_clicked = false;
        let mut copy_direct_clicked = false;
        let mut add_direct_clicked = false;
        let mut set_relay_cmd: Option<Option<String>> = None;
        let mut share_to_peer: Option<String> = None;
        let mut watch_peer: Option<String> = None;
        let mut send_file_to: Option<String> = None;

        // Expire stale peer-sharing indicators after 4s without packets
        let now = std::time::Instant::now();
        self.peer_sharing
            .retain(|_, ts| now.duration_since(*ts) < std::time::Duration::from_secs(4));
        let sharing_ids: Vec<String> = self.peer_sharing.keys().cloned().collect();

        // Top bar
        egui::TopBottomPanel::top("room_top_bar")
            .exact_height(36.0).show_separator_line(false)
            .frame(
                egui::Frame::NONE
                    .fill(egui::Color32::from_rgb(245, 245, 245))
                    .inner_margin(egui::Margin::symmetric(12, 4)),
            )
            .show(ctx, |ui| {
                ui.horizontal_centered(|ui| {
                    let (rect, _) = ui.allocate_exact_size(egui::vec2(8.0, 8.0), egui::Sense::hover());
                    ui.painter()
                        .circle_filled(rect.center(), 4.0, egui::Color32::from_rgb(22, 163, 74));
                    ui.label(egui::RichText::new(&room_title).strong().size(13.5));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.add_sized([52.0, 22.0], egui::Button::new("离开")).clicked() {
                            leave_clicked = true;
                        }
                    });
                });
            });

        // Room ID + Virtual IP strip (or Direct link copy/paste strip)
        if !is_direct {
            egui::TopBottomPanel::top("room_info_bar")
                .exact_height(30.0).show_separator_line(false)
                .frame(
                    egui::Frame::NONE
                        .fill(egui::Color32::from_rgb(250, 250, 250))
                        .inner_margin(egui::Margin::symmetric(12, 3)),
                )
                .show(ctx, |ui| {
                    ui.horizontal_centered(|ui| {
                        ui.label(
                            egui::RichText::new(format!("房间号 {room_id}"))
                                .size(12.0)
                                .monospace(),
                        );
                        if ui.add_sized([40.0, 20.0], egui::Button::new("复制")).clicked() {
                            copy_clicked = true;
                        }
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            ui.label(
                                egui::RichText::new(format!("本机 {my_ip}"))
                                    .size(12.0)
                                    .monospace()
                                    .color(egui::Color32::from_rgb(82, 82, 91)),
                            );
                        });
                    });
                });
        } else {
            egui::TopBottomPanel::top("direct_info_bar")
                .exact_height(68.0).show_separator_line(false)
                .frame(
                    egui::Frame::NONE
                        .fill(egui::Color32::from_rgb(250, 250, 250))
                        .inner_margin(egui::Margin::symmetric(12, 8)),
                )
                .show(ctx, |ui| {
                    let gap = ui.spacing().item_spacing.x;
                    let total_w = ui.available_width();

                    ui.allocate_ui_with_layout(
                        egui::vec2(total_w, 24.0),
                        egui::Layout::left_to_right(egui::Align::Center),
                        |ui| {
                            if ui
                                .add_enabled(
                                    !my_direct_link.is_empty(),
                                    egui::Button::new("复制我的链接").min_size(egui::vec2(96.0, 24.0)),
                                )
                                .clicked()
                            {
                                copy_direct_clicked = true;
                            }
                            ui.label(
                                egui::RichText::new(if my_direct_link.is_empty() {
                                    "生成中…"
                                } else {
                                    "发给对方"
                                })
                                .size(11.5)
                                .color(egui::Color32::GRAY),
                            );
                        },
                    );

                    ui.add_space(4.0);

                    ui.allocate_ui_with_layout(
                        egui::vec2(total_w, 24.0),
                        egui::Layout::left_to_right(egui::Align::Center),
                        |ui| {
                            let w = (total_w - 52.0 - gap).max(80.0);
                            let resp = ui.add_sized(
                                [w, 24.0],
                                egui::TextEdit::singleline(&mut self.direct_link_input)
                                    .hint_text("粘贴对方链接")
                                    .vertical_align(egui::Align::Center),
                            );
                            if (resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)))
                                || ui.add_sized([52.0, 24.0], egui::Button::new("添加")).clicked()
                            {
                                add_direct_clicked = true;
                            }
                        },
                    );
                });
        }


        // Feature strip: entering a room ONLY keeps P2P heartbeat alive; features toggle on demand.
        let mut toggle_share_click = false;
        let is_sharing = self.share_sender.is_some();
        let has_peer = room.peers.len() > 0;
        egui::TopBottomPanel::bottom("room_features_bar")
            .exact_height(34.0).show_separator_line(false)
            .frame(
                egui::Frame::NONE
                    .fill(egui::Color32::from_rgb(250, 250, 250))
                    .inner_margin(egui::Margin::symmetric(10, 4)),
            )
            .show(ctx, |ui| {
                ui.horizontal_centered(|ui| {
                    let _ = ui.add_enabled(false, egui::Button::new("虚拟局域网 · 关").small());
                    let _ = ui.add_enabled(false, egui::Button::new("语音 · 关").small());
                    let share_btn = if is_sharing {
                        egui::Button::new(
                            egui::RichText::new("停止共享")
                                .color(egui::Color32::from_rgb(220, 38, 38)),
                        )
                        .small()
                    } else {
                        egui::Button::new("共享屏幕").small()
                    };
                    if ui.add_enabled(has_peer || is_sharing, share_btn).clicked() {
                        toggle_share_click = true;
                    }
                    ui.checkbox(&mut self.allow_remote_control, "允许控制");
                });
            });

        if toggle_share_click {
            if is_sharing {
                self.stop_sharing();
                self.status_is_error = false;
                self.status_text = "已停止共享屏幕".to_string();
            } else if let Some(target_id) = self
                .active_room
                .as_ref()
                .and_then(|r| r.peers.first().map(|p| p.identity.peer_id.clone()))
            {
                self.start_sharing_to(target_id);
            }
        }
        self.render_status_bar(ctx);

        // Dense Radmin-style member list
        egui::CentralPanel::default()
            .frame(
                egui::Frame::NONE
                    .fill(egui::Color32::WHITE)
                    .inner_margin(egui::Margin::symmetric(10, 10)),
            )
            .show(ctx, |ui| {
                Self::render_section_header(ui, &format!("在线成员（{}）", all_members.len()));
                ui.add_space(6.0);

                egui::ScrollArea::vertical().show(ui, |ui| {
                    for (peer, is_me) in &all_members {
                        let pid = &peer.identity.peer_id;
                        let is_peer_host = pid == &host_id;
                        let is_relay = relay_id.as_deref() == Some(pid.as_str());
                        let vip = peer
                            .identity
                            .virtual_ip
                            .as_deref()
                            .unwrap_or("—");
                        let pstat = status_snapshot.get(pid);
                        let is_alive = *is_me || pstat.map(|s| s.mode != LinkMode::Probing).unwrap_or(false);
                        let (rtt_label, rtt_color, row_tip) = if *is_me {
                            let label = if has_local_v6 {
                                format!("{} · IPv6", local_nat.label_zh())
                            } else {
                                local_nat.label_zh().to_string()
                            };
                            let mut lines = vec![
                                format!("虚拟 IP：{vip}"),
                                format!("NAT 类型：{}", local_nat.label_zh()),
                                format!(
                                    "公网 IPv6：{}",
                                    if has_local_v6 { "已启用" } else { "未检测到" }
                                ),
                            ];
                            if !peer.candidates.is_empty() {
                                lines.push("本机候选地址：".to_string());
                                for c in &peer.candidates {
                                    let kind_zh = match c.kind.as_str() {
                                        "lan" => "局域网",
                                        "ipv6" => "IPv6",
                                        "srflx" => "公网",
                                        other => other,
                                    };
                                    lines.push(format!("  [{kind_zh}] {}", c.addr));
                                }
                            }
                            lines.push("优先级：局域网 → IPv6 → IPv4 P2P → 好友中继".to_string());
                            (
                                label,
                                match (local_nat, has_local_v6) {
                                    (_, true) | (NatKind::Cone, false) => {
                                        egui::Color32::from_rgb(15, 118, 110)
                                    }
                                    (NatKind::Symmetric, false) => {
                                        egui::Color32::from_rgb(217, 119, 6)
                                    }
                                    (NatKind::Unknown, false) => egui::Color32::GRAY,
                                },
                                lines.join("\n"),
                            )
                        } else if let Some(s) = pstat {
                            let mode_zh = match &s.mode {
                                LinkMode::Direct { channel: ChannelKind::Lan } => "局域网直连（IPv4 私网）",
                                LinkMode::Direct { channel: ChannelKind::Ipv6 } => "IPv6 端到端直连",
                                LinkMode::Direct { channel: ChannelKind::P2p } => "IPv4 P2P 打洞直连",
                                LinkMode::Relay { .. } => "好友中继转发",
                                LinkMode::Probing => "正在并行探测通道…",
                            };
                            let peer_nat_zh = match peer.network.nat_type.as_str() {
                                "full_cone" | "cone" => "锥形 NAT",
                                "symmetric" => "对称型 NAT",
                                _ => "未知",
                            };
                            let rtt_str = s
                                .rtt_ms
                                .map(|m| format!("{m} ms"))
                                .unwrap_or_else(|| "—".to_string());
                            let mut tip = format!(
                                "连接方式：{mode_zh}\n对端地址：{}\n当前延迟：{rtt_str}\n虚拟 IP：{vip}\n对方网络：{peer_nat_zh} · IPv6 {}\n候选数量：{} 个\n实时速率：↑ {}  ↓ {}\n累计流量：↑ {}  ↓ {}",
                                s.endpoint.as_deref().unwrap_or("—"),
                                if peer.network.has_ipv6 { "有" } else { "无" },
                                peer.candidates.len(),
                                kernel::format_rate(s.stats.tx_bps),
                                kernel::format_rate(s.stats.rx_bps),
                                kernel::format_bytes(s.stats.tx_total),
                                kernel::format_bytes(s.stats.rx_total),
                            );
                            if s.stats.relay_forwarded_total > 0 {
                                tip.push_str(&format!(
                                    "\n中继转发：{}",
                                    kernel::format_bytes(s.stats.relay_forwarded_total)
                                ));
                            }
                            match (&s.mode, s.rtt_ms) {
                                (LinkMode::Direct { channel }, Some(ms)) => {
                                    let color = if ms < 30 {
                                        egui::Color32::from_rgb(22, 163, 74)
                                    } else if ms < 80 {
                                        egui::Color32::from_rgb(217, 119, 6)
                                    } else {
                                        egui::Color32::from_rgb(220, 38, 38)
                                    };
                                    let ch = match channel {
                                        ChannelKind::Lan => "局域网",
                                        ChannelKind::Ipv6 => "IPv6",
                                        ChannelKind::P2p => "P2P",
                                    };
                                    (format!("{ch} {ms} ms"), color, tip)
                                }
                                (LinkMode::Relay { .. }, Some(ms)) => (
                                    format!("中继 {ms} ms"),
                                    egui::Color32::from_rgb(15, 118, 110),
                                    tip,
                                ),
                                (LinkMode::Relay { .. }, None) => (
                                    "中继已连".to_string(),
                                    egui::Color32::from_rgb(15, 118, 110),
                                    tip,
                                ),
                                _ => (
                                    "探测中…".to_string(),
                                    egui::Color32::from_rgb(217, 119, 6),
                                    tip,
                                ),
                            }
                        } else {
                            let tip = format!(
                                "连接方式：正在并行探测通道…\n虚拟 IP：{vip}\n候选数量：{} 个",
                                peer.candidates.len()
                            );
                            ("探测中…".to_string(), egui::Color32::from_rgb(217, 119, 6), tip)
                        };
                        let dot_color = if is_alive {
                            egui::Color32::from_rgb(22, 163, 74)
                        } else {
                            egui::Color32::from_rgb(217, 119, 6)
                        };

                        let row_resp = egui::Frame::NONE
                            .fill(if *is_me {
                                egui::Color32::from_rgb(242, 245, 248)
                            } else {
                                egui::Color32::from_rgb(247, 247, 248)
                            })
                            .corner_radius(egui::CornerRadius::same(3))
                            .inner_margin(egui::Margin::symmetric(10, 6))
                            .show(ui, |ui| {
                                ui.allocate_ui_with_layout(
                                    egui::vec2(ui.available_width(), 22.0),
                                    egui::Layout::left_to_right(egui::Align::Center),
                                    |ui| {
                                        let (rect, _) = ui.allocate_exact_size(
                                            egui::vec2(7.0, 7.0),
                                            egui::Sense::hover(),
                                        );
                                        ui.painter().circle_filled(rect.center(), 3.5, dot_color);

                                        ui.label(
                                            egui::RichText::new(&peer.identity.display_name)
                                                .strong()
                                                .size(12.5),
                                        );
                                        if *is_me {
                                            ui.label(
                                                egui::RichText::new("我")
                                                    .size(11.0)
                                                    .color(egui::Color32::GRAY),
                                            );
                                        }
                                        if is_peer_host {
                                            ui.label(
                                                egui::RichText::new("[房主]")
                                                    .size(11.0)
                                                    .color(egui::Color32::from_rgb(37, 99, 235)),
                                            );
                                        }
                                        if is_relay {
                                            ui.label(
                                                egui::RichText::new(if relay_manual {
                                                    "[中继·手动]"
                                                } else {
                                                    "[中继]"
                                                })
                                                .size(11.0)
                                                .color(egui::Color32::from_rgb(15, 118, 110)),
                                            );
                                        }
                                        let peer_is_sharing =
                                            !*is_me && sharing_ids.iter().any(|id| id == pid);
                                        if peer_is_sharing {
                                            let badge_resp = ui
                                                .add(
                                                    egui::Button::new(
                                                        egui::RichText::new("   观看")
                                                            .size(11.0)
                                                            .color(egui::Color32::WHITE),
                                                    )
                                                    .fill(egui::Color32::from_rgb(22, 163, 74))
                                                    .corner_radius(egui::CornerRadius::same(3))
                                                    .min_size(egui::vec2(54.0, 18.0)),
                                                )
                                                .on_hover_text("对方正在共享桌面，点击进入观看");
                                            let br = badge_resp.rect;
                                            let icon_rect = egui::Rect::from_center_size(
                                                egui::pos2(br.left() + 11.0, br.center().y - 1.0),
                                                egui::vec2(9.0, 6.5),
                                            );
                                            let stroke = egui::Stroke::new(1.0_f32, egui::Color32::WHITE);
                                            ui.painter().rect_stroke(
                                                icon_rect,
                                                1.0,
                                                stroke,
                                                egui::StrokeKind::Inside,
                                            );
                                            ui.painter().line_segment(
                                                [
                                                    egui::pos2(icon_rect.center().x - 2.5, icon_rect.bottom() + 2.0),
                                                    egui::pos2(icon_rect.center().x + 2.5, icon_rect.bottom() + 2.0),
                                                ],
                                                stroke,
                                            );
                                            if badge_resp.clicked() {
                                                watch_peer = Some(pid.clone());
                                            }
                                        }

                                        ui.with_layout(
                                            egui::Layout::right_to_left(egui::Align::Center),
                                            |ui| {
                                                ui.add_sized(
                                                    [108.0, 20.0],
                                                    egui::Label::new(
                                                        egui::RichText::new(&rtt_label)
                                                            .size(11.5)
                                                            .monospace()
                                                            .color(rtt_color),
                                                    ),
                                                );
                                                ui.add_sized(
                                                    [82.0, 20.0],
                                                    egui::Label::new(
                                                        egui::RichText::new(vip)
                                                            .size(11.5)
                                                            .monospace()
                                                            .color(egui::Color32::from_rgb(82, 82, 91)),
                                                    ),
                                                );
                                            },
                                        );
                                    },
                                );
                            })
                            .response
                            .interact(egui::Sense::click())
                            .on_hover_text(row_tip);
                        if !*is_me {
                            row_resp.context_menu(|ui| {
                                if sharing_ids.iter().any(|id| id == pid)
                                    && ui.button("观看对方桌面").clicked()
                                {
                                    watch_peer = Some(pid.clone());
                                    ui.close_menu();
                                }
                                if ui.button("共享屏幕给他").clicked() {
                                    share_to_peer = Some(pid.clone());
                                    ui.close_menu();
                                }
                                if ui.button("发送文件…").clicked() {
                                    send_file_to = Some(pid.clone());
                                    ui.close_menu();
                                }
                                if !is_direct && is_host {
                                    if is_relay && relay_manual {
                                        if ui.button("取消手动中继").clicked() {
                                            set_relay_cmd = Some(None);
                                            ui.close_menu();
                                        }
                                    } else if ui.button("设为中继节点").clicked() {
                                        set_relay_cmd = Some(Some(pid.clone()));
                                        ui.close_menu();
                                    }
                                }
                            });
                        }
                        ui.add_space(4.0);
                    }
                });

                if !self.file_transfers.pending_offers.is_empty() {
                    ui.add_space(10.0);
                    Self::render_section_header(ui, "待接收文件");
                    ui.add_space(4.0);
                    let mut accept_offer: Option<file_transfer::PendingOffer> = None;
                    let mut reject_offer: Option<(u64, String)> = None;
                    for offer in &self.file_transfers.pending_offers {
                        egui::Frame::NONE
                            .fill(egui::Color32::from_rgb(239, 246, 255))
                            .corner_radius(egui::CornerRadius::same(3))
                            .inner_margin(egui::Margin::symmetric(8, 6))
                            .show(ui, |ui| {
                                ui.horizontal(|ui| {
                                    ui.label(
                                        egui::RichText::new(format!(
                                            "{} 发来 {} ({})",
                                            offer.peer_name,
                                            offer.file_name,
                                            file_transfer::format_size(offer.total)
                                        ))
                                        .size(11.5)
                                        .strong(),
                                    );
                                    ui.with_layout(
                                        egui::Layout::right_to_left(egui::Align::Center),
                                        |ui| {
                                            if ui.small_button("拒绝").clicked() {
                                                reject_offer =
                                                    Some((offer.id, offer.from_peer_id.clone()));
                                            }
                                            if ui
                                                .add(
                                                    egui::Button::new(
                                                        egui::RichText::new("选择位置并接收")
                                                            .color(egui::Color32::WHITE)
                                                            .size(11.0),
                                                    )
                                                    .fill(egui::Color32::from_rgb(22, 163, 74))
                                                    .corner_radius(egui::CornerRadius::same(3)),
                                                )
                                                .clicked()
                                            {
                                                accept_offer = Some(offer.clone());
                                            }
                                        },
                                    );
                                });
                            });
                        ui.add_space(4.0);
                    }
                    if let Some(offer) = accept_offer {
                        if let Some(save_path) = file_transfer::pick_save_dialog(&offer.file_name) {
                            self.file_transfers
                                .pending_offers
                                .retain(|o| o.id != offer.id);
                            self.file_transfers.start_receive(
                                offer.id,
                                offer.peer_name.clone(),
                                offer.peer_ip,
                                offer.port,
                                offer.file_name.clone(),
                                offer.total,
                                save_path,
                                ctx.clone(),
                            );
                            self.status_is_error = false;
                            self.status_text = format!(
                                "正在接收 {} ({})",
                                offer.file_name,
                                file_transfer::format_size(offer.total)
                            );
                        }
                    }
                    if let Some((oid, from_pid)) = reject_offer {
                        self.file_transfers.pending_offers.retain(|o| o.id != oid);
                        if let Some(p2p) = &self.p2p {
                            remote_ui::send_control(
                                &p2p.cmd_tx,
                                &from_pid,
                                &ControlMsg::FileReject { id: oid },
                            );
                        }
                        self.status_is_error = false;
                        self.status_text = "已拒绝接收文件".to_string();
                    }
                }

                if !self.file_transfers.items.is_empty() {
                    ui.add_space(10.0);
                    Self::render_section_header(ui, "文件传输（TCP 直连）");
                    ui.add_space(4.0);
                    for item in &self.file_transfers.items {
                        let arrow = match item.direction {
                            TransferDirection::Send => "↑",
                            TransferDirection::Receive => "↓",
                        };
                        let pct = if item.total > 0 {
                            (item.transferred as f32 / item.total as f32).clamp(0.0, 1.0)
                        } else {
                            1.0
                        };
                        egui::Frame::NONE
                            .fill(egui::Color32::from_rgb(247, 247, 248))
                            .corner_radius(egui::CornerRadius::same(3))
                            .inner_margin(egui::Margin::symmetric(8, 6))
                            .show(ui, |ui| {
                                ui.horizontal(|ui| {
                                    ui.label(
                                        egui::RichText::new(format!("{arrow} {}", item.file_name))
                                            .size(11.5)
                                            .strong(),
                                    );
                                    ui.with_layout(
                                        egui::Layout::right_to_left(egui::Align::Center),
                                        |ui| match &item.state {
                                            TransferState::Done(p) => {
                                                if ui.small_button("打开位置").clicked() {
                                                    #[cfg(windows)]
                                                    {
                                                        use std::os::windows::process::CommandExt;
                                                        let arg = format!("/select,\"{}\"", p.to_string_lossy());
                                                        let _ = std::process::Command::new("explorer.exe")
                                                            .raw_arg(arg)
                                                            .spawn();
                                                    }
                                                }
                                                ui.label(
                                                    egui::RichText::new(format!(
                                                        "完成 · {} · {:.1}s",
                                                        file_transfer::format_speed(item.speed_bps),
                                                        item.elapsed_secs
                                                    ))
                                                    .size(11.0)
                                                    .monospace()
                                                    .color(egui::Color32::from_rgb(22, 163, 74)),
                                                );
                                            }
                                            TransferState::Failed(msg) => {
                                                ui.label(
                                                    egui::RichText::new(msg)
                                                        .size(11.0)
                                                        .color(egui::Color32::from_rgb(220, 38, 38)),
                                                );
                                            }
                                            TransferState::WaitingPeer => {
                                                ui.label(
                                                    egui::RichText::new("等待连接…")
                                                        .size(11.0)
                                                        .color(egui::Color32::from_rgb(217, 119, 6)),
                                                );
                                            }
                                            TransferState::Active => {
                                                ui.label(
                                                    egui::RichText::new(format!(
                                                        "{} / {} · {}",
                                                        file_transfer::format_size(item.transferred),
                                                        file_transfer::format_size(item.total),
                                                        file_transfer::format_speed(item.speed_bps),
                                                    ))
                                                    .size(11.0)
                                                    .monospace()
                                                    .color(egui::Color32::from_rgb(37, 99, 235)),
                                                );
                                            }
                                        },
                                    );
                                });
                                ui.add(
                                    egui::ProgressBar::new(pct)
                                        .desired_height(4.0)
                                        .corner_radius(egui::CornerRadius::same(2)),
                                );
                            });
                        ui.add_space(4.0);
                    }
                }
            });

        if copy_clicked {
            ctx.copy_text(room_id.clone());
            self.status_is_error = false;
            self.status_text = format!("已复制房间号：{room_id}");
        }
        if copy_direct_clicked {
            ctx.copy_text(my_direct_link);
            self.status_is_error = false;
            self.status_text = "已复制我的直连链接".to_string();
        }
        if add_direct_clicked {
            self.add_direct_peer_from_input();
        }
        if let Some(target) = share_to_peer {
            self.start_sharing_to(target);
        }
        if let Some(target) = watch_peer {
            self.open_remote_viewer(ctx, target);
        }
        if let Some(target) = send_file_to {
            self.start_send_file_to(ctx, target);
        }
        if let Some(target) = set_relay_cmd {
            if let Some(handle) = &self.signal {
                let _ = handle.cmd_tx.send(SignalCmd::SetManualRelay(target));
            }
        }
        if leave_clicked {
            self.leave_room(ctx);
        }
    }

    fn render_settings(&mut self, ctx: &egui::Context) {
        self.render_top_bar(ctx, "设置", true, false);

        self.render_status_bar(ctx);

        egui::CentralPanel::default()
            .frame(
                egui::Frame::NONE
                    .fill(egui::Color32::WHITE)
                    .inner_margin(egui::Margin::symmetric(14, 16)),
            )
            .show(ctx, |ui| {
                let gap = ui.spacing().item_spacing.x;
                let total_w = ui.available_width();

                Self::render_section_header(ui, "信令服务器");
                ui.add_space(8.0);
                ui.allocate_ui_with_layout(
                    egui::vec2(total_w, ROW_H),
                    egui::Layout::left_to_right(egui::Align::Center),
                    |ui| {
                        Self::fixed_label(ui, "地址", LABEL_W);
                        let input_w = (total_w - LABEL_W - gap).max(80.0);
                        Self::fixed_input(
                            ui,
                            &mut self.server_url,
                            input_w,
                            crate::config::DEFAULT_SERVER_URL,
                            false,
                        );
                    },
                );

                ui.add_space(14.0);
                ui.allocate_ui_with_layout(
                    egui::vec2(total_w, ROW_H),
                    egui::Layout::left_to_right(egui::Align::Center),
                    |ui| {
                        ui.add_space(LABEL_W + gap);
                        if ui.add_sized([72.0, ROW_H], egui::Button::new("保存")).clicked() {
                            let trimmed = self.server_url.trim().to_string();
                            if trimmed.is_empty() {
                                self.status_is_error = true;
                                self.status_text = "服务器地址不能为空".to_string();
                            } else {
                                self.server_url = trimmed.clone();
                                self.config.server_url = trimmed;
                                self.config.save();
                                self.status_is_error = false;
                                self.status_text = "已保存设置".to_string();
                                self.page = Page::Home;
                            }
                        }
                        if ui
                            .add_sized([84.0, ROW_H], egui::Button::new("恢复默认"))
                            .clicked()
                        {
                            self.server_url = crate::config::DEFAULT_SERVER_URL.to_string();
                        }
                    },
                );

                ui.add_space(18.0);
                Self::render_section_header(ui, "版本");
                ui.add_space(8.0);
                let mut check_clicked = false;
                let mut install_clicked = false;
                ui.allocate_ui_with_layout(
                    egui::vec2(total_w, ROW_H),
                    egui::Layout::left_to_right(egui::Align::Center),
                    |ui| {
                        ui.label(
                            egui::RichText::new(format!("当前 v{}", updater::LOCAL_VERSION))
                                .size(12.0)
                                .monospace()
                                .color(egui::Color32::from_rgb(82, 82, 91)),
                        );
                        ui.add_space(8.0);
                        if self.available_update.is_some() {
                            let btn = egui::Button::new(
                                egui::RichText::new(if self.update_downloading {
                                    "下载中…"
                                } else {
                                    "立即更新"
                                })
                                .color(egui::Color32::WHITE),
                            )
                            .fill(egui::Color32::from_rgb(22, 163, 74))
                            .min_size(egui::vec2(76.0, ROW_H));
                            if ui.add_enabled(!self.update_downloading, btn).clicked() {
                                install_clicked = true;
                            }
                        } else if ui
                            .add_enabled(
                                !self.update_checking && !self.update_downloading,
                                egui::Button::new(if self.update_checking {
                                    "检查中…"
                                } else {
                                    "检查更新"
                                })
                                .min_size(egui::vec2(76.0, ROW_H)),
                            )
                            .clicked()
                        {
                            check_clicked = true;
                        }
                    },
                );
                if check_clicked {
                    self.trigger_check_update(ctx);
                } else if install_clicked {
                    self.trigger_install_update(ctx);
                }
            });
    }
}

impl eframe::App for OneTableApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.poll_signal(ctx);
        self.poll_updater(ctx);
        self.poll_lobby();
        self.file_transfers.poll();
        match self.page {
            Page::Home => self.render_home(ctx),
            Page::Settings => self.render_settings(ctx),
            Page::Lobby => self.render_lobby(ctx),
            Page::OnlineRoom { is_host } => self.render_online_room(ctx, is_host),
            Page::InRoom => self.render_in_room(ctx),
        }
        self.render_remote_viewer(ctx);
    }
}

fn apply_compact_style(ctx: &egui::Context) {
    let mut style = (*ctx.style()).clone();
    style.visuals = egui::Visuals::light();
    style.visuals.widgets.noninteractive.bg_stroke = egui::Stroke::NONE;
    style.visuals.window_stroke = egui::Stroke::NONE;
    style.visuals.window_corner_radius = egui::CornerRadius::same(2);
    style.visuals.widgets.inactive.corner_radius = egui::CornerRadius::same(3);
    style.visuals.widgets.hovered.corner_radius = egui::CornerRadius::same(3);
    style.visuals.widgets.active.corner_radius = egui::CornerRadius::same(3);
    style.spacing.item_spacing = egui::vec2(6.0, 6.0);
    style.spacing.button_padding = egui::vec2(8.0, 0.0);
    style.text_styles.insert(
        egui::TextStyle::Body,
        egui::FontId::proportional(13.0),
    );
    style.text_styles.insert(
        egui::TextStyle::Button,
        egui::FontId::proportional(12.5),
    );
    ctx.set_style(style);
}

fn install_chinese_font(ctx: &egui::Context) {
    let candidates = [
        r"C:\Windows\Fonts\msyh.ttc",
        r"C:\Windows\Fonts\msyhl.ttc",
        r"C:\Windows\Fonts\simhei.ttf",
        r"C:\Windows\Fonts\simsun.ttc",
    ];
    for path in candidates {
        if let Ok(bytes) = std::fs::read(path) {
            let mut fonts = egui::FontDefinitions::default();
            fonts.font_data.insert(
                "cjk".to_string(),
                egui::FontData::from_owned(bytes).into(),
            );
            fonts
                .families
                .entry(egui::FontFamily::Proportional)
                .or_default()
                .insert(0, "cjk".to_string());
            fonts
                .families
                .entry(egui::FontFamily::Monospace)
                .or_default()
                .push("cjk".to_string());
            ctx.set_fonts(fonts);
            return;
        }
    }
}
