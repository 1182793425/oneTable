use std::{
    collections::HashMap,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::Receiver,
        Arc,
    },
};

use eframe::egui;

use crate::{
    config::LocalConfig,
    direct::{self, DirectInvite},
    instance::SingleInstanceGuard,
    kernel::{
        self, crypto::LocalIdentityKey, ChannelKind, KernelCmd, KernelEvent, KernelHandle,
        LinkMode, NatKind, SpeedtestResult, TrafficClass, TransferSnapshot,
    },
    logger,
    notify::{NotificationCenter, NotifyKind},
    remote::{
        proto::{decode_ctrl, StreamParams, REMOTE_CTRL_MAGIC, REMOTE_VIDEO_MAGIC},
        HostUiEvent, RemoteHostSession, RemoteViewerSession,
    },
    signal::{
        self, BootstrapPeer, PeerIdentity, RoomSummary, SignalCmd, SignalEvent, SignalHandle,
        StartAction,
    },
    tray::{self, TrayEvent, TrayHandle},
    updater::{self, RemoteVersionInfo, UpdateEvent, UpdateHandle},
    vlan::{VlanSession, VLAN_MAGIC},
    voice::{VoiceSession, VoiceSettings},
};

const CHAT_MAGIC: &[u8; 4] = b"OTCH";
const LOG_MAGIC: &[u8; 4] = b"OTLG";
const ROW_H: f32 = 28.0;
const BTN_LEFT_W: f32 = 82.0;
const BTN_JOIN_W: f32 = 54.0;
const LABEL_W: f32 = 46.0;
const HOME_SIZE: [f32; 2] = [380.0, 310.0];
const SETTINGS_SIZE: [f32; 2] = [380.0, 535.0];
const ROOM_SIZE: [f32; 2] = [720.0, 580.0];
const COL_VIP_W: f32 = 76.0;
const COL_VOICE_W: f32 = 52.0;
const COL_REMOTE_W: f32 = 52.0;
const COL_VLAN_W: f32 = 48.0;
const COL_NAT_W: f32 = 104.0;
const COL_LINK_W: f32 = 88.0;
const LOBBY_SIZE: [f32; 2] = [460.0, 460.0];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Page {
    Home,
    Settings,
    Lobby,
    OnlineRoom { is_host: bool },
    InRoom,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HomeTab {
    Server,
    Direct,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RoomTab {
    Members,
    Chat,
    Logs,
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
struct SharedLogPacket {
    name: String,
    version: String,
    nat: String,
    local_ips: Vec<String>,
    virtual_ip: Option<String>,
    peers_brief: Vec<String>,
    full_sync: bool,
    lines: Vec<String>,
    /// Per-line monotonically increasing sequence numbers (receiver de-duplicates by these).
    #[serde(default)]
    seqs: Vec<u64>,
}

#[derive(Clone, Default)]
struct PeerSharedLog {
    name: String,
    version: String,
    nat: String,
    local_ips: Vec<String>,
    virtual_ip: Option<String>,
    peers_brief: Vec<String>,
    updated_at_hms: String,
    last_seq: u64,
    lines: std::collections::VecDeque<String>,
}

#[derive(Clone)]
struct PeerLinkStatus {
    mode: LinkMode,
    rtt_ms: Option<u32>,
    jitter_ms: u32,
    loss_pct: f32,
    endpoint: Option<String>,
    stats: TransferSnapshot,
    vlan_joined: bool,
    remote_sharing: bool,
    voice_joined: bool,
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
struct ChatMessage {
    id: String,
    ts: u64,
    time: String,
    sender_id: String,
    sender: String,
    text: String,
}

impl ChatMessage {
    fn new(sender_id: String, sender: String, text: String) -> Self {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let ts = (nanos / 1_000_000_000) as u64;
        Self {
            id: format!("{sender_id}:{:x}", nanos),
            ts,
            time: now_hms(),
            sender_id,
            sender,
            text,
        }
    }
}

struct ActiveRoom {
    is_direct: bool,
    summary: RoomSummary,
    room_password: Option<String>,
    self_peer: BootstrapPeer,
    peers: Vec<BootstrapPeer>,
    relay_manual: bool,
    my_direct_link: String,
    local_nat: NatKind,
    peer_status: HashMap<String, PeerLinkStatus>,
    last_speedtest: HashMap<String, SpeedtestResult>,
    chat_messages: Vec<ChatMessage>,
    peer_logs: HashMap<String, PeerSharedLog>,
}

pub struct OneTableApp {
    config: LocalConfig,
    page: Page,

    nickname: String,
    server_url: String,
    server_access_key: String,

    // Online room form
    room_name: String,
    room_password: String,
    room_hidden: bool,
    join_room_id: String,
    pending_local_key: Option<LocalIdentityKey>,

    // Direct mode (no server)
    direct_link_input: String,
    // In-room text chat input
    chat_input: String,
    ime_composing: bool,
    ime_just_committed: bool,
    editing_room_pw: bool,
    edit_room_pw_input: String,
    last_saved_pos: Option<[f32; 2]>,
    home_tab: HomeTab,
    room_tab: RoomTab,
    unread_chat: usize,
    log_sync_seq: u64,
    last_log_sync_at: std::time::Instant,
    last_log_hb_at: std::time::Instant,
    log_filter_peer: Option<String>,
    synced_log_peers: std::collections::HashSet<String>,

    // Live signaling & smart transport kernel state
    signal: Option<SignalHandle>,
    p2p: Option<KernelHandle>,
    vlan: Option<VlanSession>,
    vlan_connecting: bool,
    vlan_rx: Option<Receiver<Result<VlanSession, String>>>,
    show_admin_modal: bool,
    remote_host: Option<RemoteHostSession>,
    remote_viewer: Option<RemoteViewerSession>,
    remote_params: StreamParams,
    remote_allow_control: bool,
    voice: Option<VoiceSession>,
    voice_settings: VoiceSettings,
    peer_voice_volumes: HashMap<String, f32>,
    active_room: Option<ActiveRoom>,
    connecting: bool,
    speedtesting_peer: Option<String>,

    // Lobby state
    lobby_rooms: Vec<RoomSummary>,
    lobby_loading: bool,
    lobby_rx: Option<Receiver<Result<Vec<RoomSummary>, String>>>,

    // Self-updater state
    updater: Option<UpdateHandle>,
    update_checking: bool,
    update_downloading: bool,
    available_update: Option<RemoteVersionInfo>,

    status_text: String,
    status_is_error: bool,

    // Single-instance, system tray, and background Windows notification layer
    _instance_guard: Option<SingleInstanceGuard>,
    wake_requested: Arc<AtomicBool>,
    tray: TrayHandle,
    tray_rx: Receiver<TrayEvent>,
    notifier: NotificationCenter,
    allow_exit: bool,
    window_hidden: bool,
    window_focused: bool,
    hid_to_tray_notified: bool,
}

impl OneTableApp {
    pub fn new(
        cc: &eframe::CreationContext<'_>,
        instance_guard: Option<SingleInstanceGuard>,
    ) -> Self {
        install_chinese_font(&cc.egui_ctx);
        apply_compact_style(&cc.egui_ctx);

        let (tray, tray_rx) = tray::spawn_tray(cc.egui_ctx.clone());
        let notifier = NotificationCenter::windows_tray(tray.clone());
        let wake_requested = Arc::new(AtomicBool::new(false));
        if let Some(ref guard) = instance_guard {
            let wake_flag = Arc::clone(&wake_requested);
            let wake_ctx = cc.egui_ctx.clone();
            let wake_tray = tray.clone();
            guard.spawn_wake_listener(move || {
                wake_flag.store(true, Ordering::SeqCst);
                wake_tray.restore_main_window();
                wake_ctx.request_repaint();
            });
        }

        let config = LocalConfig::load();
        let last_saved_pos = config.window_pos;
        Self {
            nickname: config.nickname.clone(),
            server_url: config.server_url.clone(),
            server_access_key: String::new(), // Strictly write-only; never populated from disk!
            config,
            page: Page::Home,
            room_name: String::new(),
            room_password: Self::gen_random_room_password(),
            room_hidden: false,
            join_room_id: String::new(),
            pending_local_key: None,
            direct_link_input: String::new(),
            chat_input: String::new(),
            ime_composing: false,
            ime_just_committed: false,
            editing_room_pw: false,
            edit_room_pw_input: String::new(),
            last_saved_pos,
            home_tab: HomeTab::Server,
            room_tab: RoomTab::Members,
            unread_chat: 0,
            log_sync_seq: 0,
            last_log_sync_at: std::time::Instant::now(),
            last_log_hb_at: std::time::Instant::now(),
            log_filter_peer: None,
            synced_log_peers: std::collections::HashSet::new(),
            signal: None,
            p2p: None,
            vlan: None,
            vlan_connecting: false,
            vlan_rx: None,
            show_admin_modal: false,
            remote_host: None,
            remote_viewer: None,
            remote_params: StreamParams::default(),
            remote_allow_control: false,
            voice: None,
            voice_settings: VoiceSettings::default(),
            peer_voice_volumes: HashMap::new(),
            active_room: None,
            connecting: false,
            speedtesting_peer: None,
            lobby_rooms: Vec::new(),
            lobby_loading: false,
            lobby_rx: None,
            updater: None,
            update_checking: false,
            update_downloading: false,
            available_update: None,
            status_text: "就绪".to_string(),
            status_is_error: false,
            _instance_guard: instance_guard,
            wake_requested,
            tray,
            tray_rx,
            notifier,
            allow_exit: false,
            window_hidden: false,
            window_focused: true,
            hid_to_tray_notified: false,
        }
    }

    fn is_foreground(&self) -> bool {
        !self.window_hidden && self.window_focused
    }

    fn show_main_window(&mut self, ctx: &egui::Context) {
        self.window_hidden = false;
        self.tray.restore_main_window();
        ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
        ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
        ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
        ctx.request_repaint();
    }

    fn sync_kernel_fast_sink(&self) {
        let Some(p2p) = &self.p2p else {
            return;
        };
        let voice_fn = self.voice.as_ref().map(|v| v.fast_inbound_dispatcher());
        let vlan_fn = self.vlan.as_ref().map(|v| v.fast_inbound_dispatcher());
        let host_fn = self.remote_host.as_ref().map(|h| h.fast_ctrl_dispatcher());
        let viewer_fn = self
            .remote_viewer
            .as_ref()
            .map(|v| v.fast_video_dispatcher());
        if voice_fn.is_none() && vlan_fn.is_none() && host_fn.is_none() && viewer_fn.is_none() {
            p2p.set_fast_data_sink(None);
            return;
        }
        p2p.set_fast_data_sink(Some(Arc::new(move |peer_id: &str, payload: &[u8]| {
            // Priority #1: Real-time Voice (`OTVO`) & Virtual LAN (`OTVL`) -> direct, tray-safe (<0.05ms)
            if let Some(ref vcf) = voice_fn {
                if vcf(peer_id, payload) {
                    return true;
                }
            }
            if let Some(ref vl) = vlan_fn {
                if vl(peer_id, payload) {
                    return true;
                }
            }
            if let Some(ref vf) = viewer_fn {
                if vf(peer_id, payload) {
                    return true;
                }
            }
            if let Some(ref hf) = host_fn {
                if hf(peer_id, payload) {
                    return true;
                }
            }
            false
        })));
    }

    fn toggle_voice(&mut self) {
        if let Some(v) = self.voice.take() {
            v.stop();
            if let Some(p2p) = &self.p2p {
                p2p.cmd(KernelCmd::SetVoiceJoined(false));
            }
            self.sync_kernel_fast_sink();
            self.set_status("已退出语音频道", false);
            return;
        }
        let Some(p2p) = &self.p2p else {
            self.set_status("请先进入房间", true);
            return;
        };
        match VoiceSession::start(
            p2p.rt_cmd_tx.clone(),
            self.voice_settings.clone(),
            self.peer_voice_volumes.clone(),
        ) {
            Ok(sess) => {
                self.voice = Some(sess);
                p2p.cmd(KernelCmd::SetVoiceJoined(true));
                self.sync_kernel_fast_sink();
                self.set_status("已加入语音（已开启 RNNoise 降噪 + 回声消除）", false);
            }
            Err(e) => {
                self.set_status(e, true);
            }
        }
    }

    fn stop_voice(&mut self) {
        if let Some(v) = self.voice.take() {
            v.stop();
        }
        if let Some(p2p) = &self.p2p {
            p2p.cmd(KernelCmd::SetVoiceJoined(false));
        }
    }

    fn stop_remote_all(&mut self) {
        if let Some(h) = self.remote_host.take() {
            h.stop();
        }
        if let Some(v) = self.remote_viewer.take() {
            v.stop();
        }
        if let Some(p2p) = &self.p2p {
            p2p.set_fast_data_sink(None);
            p2p.cmd(KernelCmd::SetRemoteSharing(false));
        }
    }

    fn toggle_remote_share(&mut self) {
        if let Some(h) = self.remote_host.take() {
            h.stop();
            if let Some(p2p) = &self.p2p {
                p2p.cmd(KernelCmd::SetRemoteSharing(false));
            }
            self.sync_kernel_fast_sink();
            self.set_status("已停止桌面共享", false);
            return;
        }
        let Some(p2p) = &self.p2p else {
            self.set_status("请先进入房间", true);
            return;
        };
        let host = RemoteHostSession::start(
            p2p.rt_cmd_tx.clone(),
            p2p.bulk_cmd_tx.clone(),
            self.remote_allow_control,
        );
        self.remote_host = Some(host);
        p2p.cmd(KernelCmd::SetRemoteSharing(true));
        self.sync_kernel_fast_sink();
        self.set_status("已开启桌面共享（等待成员点击查看）", false);
    }

    fn toggle_remote_allow_control(&mut self) {
        self.remote_allow_control = !self.remote_allow_control;
        if let Some(host) = &mut self.remote_host {
            host.set_allow_control(self.remote_allow_control);
        }
        self.set_status(
            if self.remote_allow_control {
                "已开启允许控制：首个发起请求者将自动获得控制权"
            } else {
                "已关闭自动允许控制：需手动同意控制请求"
            },
            false,
        );
    }

    fn start_remote_watch(&mut self, peer_id: String, peer_name: String) {
        let Some(p2p) = &self.p2p else {
            return;
        };
        if let Some(old) = self.remote_viewer.take() {
            old.stop();
        }
        let my_name = self
            .active_room
            .as_ref()
            .map(|r| r.self_peer.identity.display_name.clone())
            .unwrap_or_else(|| self.nickname.clone());
        let viewer = RemoteViewerSession::start(
            peer_id,
            peer_name.clone(),
            my_name,
            self.remote_params.clone(),
            p2p.rt_cmd_tx.clone(),
        );
        self.remote_viewer = Some(viewer);
        self.sync_kernel_fast_sink();
        self.set_status(format!("正在查看 {peer_name} 的远程桌面…"), false);
    }

    fn on_peer_departed_cleanup_remote(&mut self, peer_id: &str) {
        if let Some(host) = &self.remote_host {
            host.remove_peer(peer_id);
        }
        let close_viewer = self
            .remote_viewer
            .as_ref()
            .map(|v| v.host_peer_id == peer_id)
            .unwrap_or(false);
        if close_viewer {
            if let Some(v) = self.remote_viewer.take() {
                v.stop();
            }
            self.set_status("对方已离开房间，远程桌面已关闭", false);
        }
    }

    fn poll_remote(&mut self) {
        let mut viewer_closed = false;
        if let Some(viewer) = &mut self.remote_viewer {
            if viewer.is_closed() {
                viewer_closed = true;
            } else {
                let (rtt, tx_bps, rx_bps, conn_mode) = self
                    .active_room
                    .as_ref()
                    .and_then(|r| r.peer_status.get(&viewer.host_peer_id))
                    .map(|s| {
                        let mode_lbl = match &s.mode {
                            LinkMode::Direct { channel } => channel.label_zh().to_string(),
                            LinkMode::Relay { .. } => "好友中继".to_string(),
                            LinkMode::Probing => "探测中".to_string(),
                        };
                        (
                            s.rtt_ms,
                            s.stats.tx_bps,
                            s.stats.rx_bps,
                            mode_lbl,
                        )
                    })
                    .unwrap_or_else(|| (None, 0, 0, "连接中".to_string()));
                viewer.poll_tick(rtt, tx_bps, rx_bps, conn_mode);
            }
        }
        if viewer_closed {
            if let Some(v) = self.remote_viewer.take() {
                v.stop();
            }
            self.sync_kernel_fast_sink();
            self.set_status("已关闭远程桌面", false);
        }

        let mut host_events = Vec::new();
        if let Some(host) = &mut self.remote_host {
            host_events = host.poll_ui_events();
            if let Some(room) = &self.active_room {
                let max_loss = room
                    .peer_status
                    .values()
                    .map(|s| s.loss_pct)
                    .fold(0.0f32, f32::max);
                host.update_loss_pct(max_loss);
            }
        }
        for ev in host_events {
            match ev {
                HostUiEvent::ControlRequested { name, .. } => {
                    self.set_status(format!("{name} 请求控制你的桌面"), false);
                    self.notifier.notify_if_background(
                        self.is_foreground(),
                        NotifyKind::System {
                            title: "远程控制请求".to_string(),
                            body: format!("{name} 请求控制你的桌面，请打开 oneTable 同意或拒绝"),
                        },
                    );
                }
                HostUiEvent::ControllerChanged(Some((_, name))) => {
                    self.set_status(format!("{name} 已获得桌面控制权"), false);
                }
                HostUiEvent::ControllerChanged(None) => {
                    self.set_status("桌面控制权已释放", false);
                }
                HostUiEvent::ViewerCountChanged(_) => {}
            }
        }
    }

    fn request_real_exit(&mut self, ctx: &egui::Context) {
        self.allow_exit = true;
        self.stop_voice();
        self.stop_remote_all();
        if let Some(mut v) = self.vlan.take() {
            v.stop();
        }
        self.vlan_connecting = false;
        self.vlan_rx = None;
        if let Some(p2p) = self.p2p.take() {
            let is_direct = self.active_room.as_ref().map(|r| r.is_direct).unwrap_or(false);
            if is_direct {
                p2p.cmd(KernelCmd::BroadcastLeaveAndStop);
            } else {
                p2p.cmd(KernelCmd::Stop);
            }
        }
        if let Some(handle) = self.signal.take() {
            let _ = handle.cmd_tx.send(SignalCmd::LeaveAndClose);
        }
        self.tray.shutdown();
        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
    }

    fn poll_tray_and_wake(&mut self, ctx: &egui::Context) {
        if self.wake_requested.swap(false, Ordering::SeqCst) {
            self.show_main_window(ctx);
        }
        let mut events = Vec::new();
        while let Ok(ev) = self.tray_rx.try_recv() {
            events.push(ev);
        }
        for ev in events {
            match ev {
                TrayEvent::ShowWindow => self.show_main_window(ctx),
                TrayEvent::Exit => self.request_real_exit(ctx),
            }
        }
    }

    fn set_status(&mut self, msg: impl Into<String>, is_error: bool) {
        let s = msg.into();
        if is_error {
            logger::error("ui", &s);
        }
        self.status_is_error = is_error;
        self.status_text = s;
    }

    fn gen_random_room_password() -> String {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos() as u64;
        let mixed = nanos
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        const CHARS: &[u8; 32] = b"23456789ABCDEFGHJKLMNPQRSTUVWXYZ";
        let mut out = String::with_capacity(6);
        let mut v = mixed;
        for _ in 0..6 {
            out.push(CHARS[(v & 31) as usize] as char);
            v >>= 5;
        }
        out
    }

    fn save_nickname(&mut self) -> Option<String> {
        let nick = self.nickname.trim().to_string();
        if nick.is_empty() {
            self.set_status("请先填写昵称", true);
            return None;
        }
        self.nickname = nick.clone();
        self.config.nickname = nick.clone();
        self.config.save();
        self.status_is_error = false;
        Some(nick)
    }

    fn resize_viewport(ctx: &egui::Context, size: [f32; 2]) {
        ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(egui::vec2(size[0], size[1])));
    }

    fn build_log_context(&self) -> String {
        let mut s = format!(
            "信令服务器：{}\n昵称：{}\n",
            self.config.server_url, self.nickname
        );
        if let Some(room) = &self.active_room {
            let has_v6 = room
                .self_peer
                .candidates
                .iter()
                .any(|c| c.kind == "ipv6");
            s.push_str(&format!(
                "当前模式：{}\n房间：{} ({})\n本机 NAT：{} · 公网 IPv6：{}\n成员数：{}\n",
                if room.is_direct { "无服务器直连" } else { "信令服务器" },
                room.summary.name,
                room.summary.id,
                room.local_nat.label_zh(),
                if has_v6 { "有" } else { "无" },
                room.peers.len() + 1
            ));
            for p in &room.peers {
                let pid = &p.identity.peer_id;
                let st = room.peer_status.get(pid);
                let ep = st.and_then(|x| x.endpoint.as_deref()).unwrap_or("—");
                let rtt = st
                    .and_then(|x| x.rtt_ms)
                    .map(|m| format!("{m}ms"))
                    .unwrap_or_else(|| "—".to_string());
                s.push_str(&format!(
                    "  - {} ({}) nat={} v6={} ep={} rtt={}\n",
                    p.identity.display_name,
                    pid,
                    p.network.nat_type,
                    p.network.has_ipv6,
                    ep,
                    rtt
                ));
            }
        }
        s
    }

    fn build_shared_peer_logs_text(&self) -> String {
        let Some(room) = &self.active_room else {
            return String::new();
        };
        if room.peer_logs.is_empty() {
            return String::new();
        }
        let mut out = String::new();
        let mut entries: Vec<(&String, &PeerSharedLog)> = room.peer_logs.iter().collect();
        entries.sort_by(|a, b| a.1.name.cmp(&b.1.name));
        for (pid, pl) in entries {
            out.push_str(&format!(
                "\n================ 远端成员日志：{} ({}) ================\n",
                pl.name, pid
            ));
            out.push_str(&format!(
                "版本：v{} · NAT：{} · 更新于：{}\n",
                pl.version, pl.nat, pl.updated_at_hms
            ));
            let ips = if pl.local_ips.is_empty() {
                "—".to_string()
            } else {
                pl.local_ips.join(", ")
            };
            let vip = pl.virtual_ip.as_deref().unwrap_or("—");
            out.push_str(&format!("本机地址：{ips} · 虚拟IP：{vip}\n"));
            if !pl.peers_brief.is_empty() {
                out.push_str("连接状态：\n");
                for b in &pl.peers_brief {
                    out.push_str(&format!("  - {b}\n"));
                }
            }
            out.push_str(&format!("--- 远端事件（最近 {} 条）---\n", pl.lines.len()));
            for l in pl.lines.iter().rev().take(120).rev() {
                out.push_str(l);
                out.push('\n');
            }
        }
        out
    }

    fn build_local_log_packet(
        &self,
        full_sync: bool,
        seq_lines: Vec<(u64, String)>,
    ) -> Option<Vec<u8>> {
        let (seqs, lines): (Vec<u64>, Vec<String>) = seq_lines.into_iter().unzip();
        let room = self.active_room.as_ref()?;
        let local_ips: Vec<String> = room
            .self_peer
            .candidates
            .iter()
            .map(|c| format!("[{}]{}", c.kind, c.addr))
            .collect();
        let mut peers_brief = Vec::new();
        for p in &room.peers {
            let pid = &p.identity.peer_id;
            let name = &p.identity.display_name;
            if let Some(st) = room.peer_status.get(pid) {
                let mode_str = match &st.mode {
                    LinkMode::Direct { channel } => channel.label_zh().to_string(),
                    LinkMode::Relay { via_peer_id } => {
                        let vname = room
                            .peers
                            .iter()
                            .find(|x| &x.identity.peer_id == via_peer_id)
                            .map(|x| x.identity.display_name.as_str())
                            .unwrap_or(via_peer_id.as_str());
                        format!("中继({vname})")
                    }
                    LinkMode::Probing => "探测中".to_string(),
                };
                let rtt_str = st
                    .rtt_ms
                    .map(|m| format!("{m}ms"))
                    .unwrap_or_else(|| "--ms".to_string());
                let ep = st.endpoint.as_deref().unwrap_or("—");
                peers_brief.push(format!(
                    "{name}: {mode_str} {rtt_str} 抖动{}ms 丢包{:.0}% ↑{:.1}Mbps ↓{:.1}Mbps ep={ep}",
                    st.jitter_ms,
                    st.loss_pct,
                    (st.stats.tx_bps as f64 * 8.0) / 1_000_000.0,
                    (st.stats.rx_bps as f64 * 8.0) / 1_000_000.0,
                ));
            } else {
                peers_brief.push(format!("{name}: 未连接"));
            }
        }
        let pkt = SharedLogPacket {
            name: self.nickname.clone(),
            version: env!("CARGO_PKG_VERSION").to_string(),
            nat: room.local_nat.label_zh().to_string(),
            local_ips,
            virtual_ip: room.self_peer.identity.virtual_ip.clone(),
            peers_brief,
            full_sync,
            lines,
            seqs,
        };
        let json = serde_json::to_vec(&pkt).ok()?;
        let mut out = Vec::with_capacity(4 + json.len());
        out.extend_from_slice(LOG_MAGIC);
        out.extend_from_slice(&json);
        Some(out)
    }

    fn poll_log_sharing(&mut self) {
        if !self.config.share_logs {
            return;
        }
        let (Some(room), Some(p2p)) = (&self.active_room, &self.p2p) else {
            return;
        };

        // 1. Send a one-shot catch-up snapshot to newly connected peers so everyone has full history.
        let mut new_connected: Vec<String> = Vec::new();
        for (pid, st) in &room.peer_status {
            if !matches!(st.mode, LinkMode::Probing) && !self.synced_log_peers.contains(pid) {
                new_connected.push(pid.clone());
            }
        }
        if !new_connected.is_empty() {
            let (_, recent) = logger::lines_since(0, 60);
            if let Some(payload) = self.build_local_log_packet(true, recent) {
                for pid in new_connected {
                    self.synced_log_peers.insert(pid.clone());
                    p2p.send(pid, TrafficClass::Bulk, payload.clone());
                }
            }
        }

        // 2. Periodically broadcast incremental new log lines (every 2s) or IP/route heartbeat (every 6s).
        if self.last_log_sync_at.elapsed() >= std::time::Duration::from_secs(2) {
            self.last_log_sync_at = std::time::Instant::now();
            let (new_seq, new_lines) = logger::lines_since(self.log_sync_seq, 40);
            let hb_due = self.last_log_hb_at.elapsed() >= std::time::Duration::from_secs(6);
            if !new_lines.is_empty() || hb_due {
                self.log_sync_seq = new_seq;
                self.last_log_hb_at = std::time::Instant::now();
                if let Some(payload) = self.build_local_log_packet(false, new_lines) {
                    p2p.broadcast(TrafficClass::Bulk, payload);
                }
            }
        }
    }

    fn extract_logs(&mut self, ctx: &egui::Context) {
        let ctx_summary = self.build_log_context();
        let (err_cnt, mut report) = logger::export_report(&ctx_summary);
        let shared = self.build_shared_peer_logs_text();
        if !shared.is_empty() {
            report.push_str(&shared);
        }
        let peer_cnt = self
            .active_room
            .as_ref()
            .map(|r| r.peer_logs.len())
            .unwrap_or(0);
        ctx.copy_text(report);
        self.status_is_error = false;
        self.status_text = if peer_cnt > 0 {
            format!("已提取本机 + {peer_cnt} 位成员日志到剪贴板（含 {err_cnt} 条本机错误/警告）")
        } else {
            format!("已提取日志到剪贴板（含 {err_cnt} 条错误/警告）")
        };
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
                hidden: self.room_hidden,
            }
        } else {
            let rid = self.join_room_id.trim();
            if rid.is_empty() {
                self.set_status("请输入房间号", true);
                return;
            }
            StartAction::JoinRoom {
                room_id: rid.to_string(),
                password: pw,
            }
        };

        if let Some(prev) = self.signal.take() {
            let _ = prev.cmd_tx.send(SignalCmd::LeaveAndClose);
        }

        if self.config.server_url.trim().is_empty() {
            self.set_status("请先在右上角「设置」中填写信令服务器地址", true);
            return;
        }
        let local_key = LocalIdentityKey::generate();
        let pub_hex = local_key.public_key_str().to_string();
        self.pending_local_key = Some(local_key);

        self.connecting = true;
        logger::info("signal", format!("开始连接信令服务器：{}", self.config.server_url));
        self.set_status("正在连接信令服务器…", false);
        self.signal = Some(signal::connect_and_enter(
            self.config.server_url.clone(),
            self.config.get_access_key(),
            nick,
            pub_hex,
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
                    self.set_status(e, true);
                    return;
                }
            }
        } else {
            None
        };

        if let Some(mut v) = self.vlan.take() {
            v.stop();
        }
        if let Some(p2p) = self.p2p.take() {
            p2p.cmd(KernelCmd::Stop);
        }
        if let Some(sig) = self.signal.take() {
            let _ = sig.cmd_tx.send(SignalCmd::LeaveAndClose);
        }

        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let my_id = format!("d-{:x}", nanos & 0xffff_ffff_ffff);
        let local_key = LocalIdentityKey::generate();
        let my_pub_key = local_key.public_key_str().to_string();
        let p2p_handle = kernel::start_kernel(my_id.clone(), local_key, ctx.clone());

        let mut peers = Vec::new();
        if let Some(inv) = remote_invite {
            if !inv.public_key.is_empty() {
                p2p_handle.cmd(KernelCmd::SetPeerPublicKey {
                    peer_id: inv.peer_id.clone(),
                    public_key: inv.public_key.clone(),
                });
            }
            p2p_handle.cmd(KernelCmd::UpdatePeer {
                peer_id: inv.peer_id.clone(),
                candidates: inv.candidates.clone(),
                allow_relay: true,
            });
            peers.push(BootstrapPeer {
                identity: PeerIdentity {
                    peer_id: inv.peer_id,
                    display_name: inv.display_name,
                    public_key: inv.public_key,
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
                public_key: my_pub_key,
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
            room_password: None,
            self_peer,
            peers,
            relay_manual: false,
            my_direct_link: String::new(),
            local_nat: NatKind::Unknown,
            peer_status: HashMap::new(),
            last_speedtest: HashMap::new(),
            chat_messages: Vec::new(),
            peer_logs: HashMap::new(),
        });
        self.synced_log_peers.clear();
        self.log_filter_peer = None;
        self.direct_link_input.clear();
        self.room_tab = RoomTab::Members;
        self.unread_chat = 0;
        self.page = Page::InRoom;
        self.set_status("正在探测本机直连地址…", false);
        Self::resize_viewport(ctx, ROOM_SIZE);
    }

    fn add_direct_peer_from_input(&mut self) {
        let raw = self.direct_link_input.trim().to_string();
        if raw.is_empty() {
            self.set_status("请粘贴对方直连链接", true);
            return;
        }
        let inv = match direct::decode_link(&raw) {
            Ok(i) => i,
            Err(e) => {
                self.set_status(e, true);
                return;
            }
        };
        if let Some(p2p) = &self.p2p {
            p2p.cmd(KernelCmd::UpdatePeer {
                peer_id: inv.peer_id.clone(),
                candidates: inv.candidates.clone(),
                allow_relay: true,
            });
        }
        if let Some(room) = &mut self.active_room {
            if inv.peer_id == room.self_peer.identity.peer_id {
                self.set_status("不能添加自己的链接", true);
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
            logger::info("direct", format!("添加直连成员：{name}"));
            self.set_status(format!("已添加 {name}，正在探测通道…"), false);
        }
        self.sync_vlan_routes();
    }

    fn sync_vlan_routes(&self) {
        let Some(vlan) = &self.vlan else { return };
        let Some(room) = &self.active_room else {
            return;
        };
        let mut map = HashMap::new();
        for p in &room.peers {
            if let Some(ip_str) = &p.identity.virtual_ip {
                if let Ok(ip) = ip_str.parse::<std::net::Ipv4Addr>() {
                    map.insert(ip, p.identity.peer_id.clone());
                }
            }
        }
        vlan.update_routes(map);
    }

    fn stop_vlan_async(&mut self) {
        self.vlan_connecting = false;
        self.vlan_rx = None;
        if let Some(mut v) = self.vlan.take() {
            self.sync_kernel_fast_sink();
            std::thread::spawn(move || {
                v.stop();
            });
        }
    }

    fn toggle_vlan(&mut self, ctx: &egui::Context) {
        if self.vlan_connecting {
            return;
        }
        if self.vlan.is_some() {
            self.stop_vlan_async();
            if let Some(p2p) = &self.p2p {
                p2p.cmd(KernelCmd::SetVlanJoined(false));
            }
            self.set_status("已退出局域网服务，正在清理虚拟网卡…", false);
            return;
        }
        if !is_running_as_admin() {
            self.show_admin_modal = true;
            return;
        }
        let (Some(p2p), Some(room)) = (&self.p2p, &self.active_room) else {
            self.set_status("请先进入房间", true);
            return;
        };
        let Some(my_ip) = room.self_peer.identity.virtual_ip.clone() else {
            self.set_status("当前未分配虚拟 IP", true);
            return;
        };
        let mut initial_routes = HashMap::new();
        for p in &room.peers {
            if let Some(ip_str) = &p.identity.virtual_ip {
                if let Ok(ip) = ip_str.parse::<std::net::Ipv4Addr>() {
                    initial_routes.insert(ip, p.identity.peer_id.clone());
                }
            }
        }
        let rt_tx = p2p.rt_cmd_tx.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        let ctx_bg = ctx.clone();
        std::thread::spawn(move || {
            let res = VlanSession::start(&my_ip, rt_tx, initial_routes);
            let _ = tx.send(res);
            ctx_bg.request_repaint();
        });
        self.vlan_connecting = true;
        self.vlan_rx = Some(rx);
        self.set_status("正在连接局域网服务…", false);
        ctx.request_repaint();
    }

    fn poll_vlan(&mut self) {
        let Some(rx) = &self.vlan_rx else {
            return;
        };
        let Ok(res) = rx.try_recv() else {
            return;
        };
        self.vlan_rx = None;
        self.vlan_connecting = false;
        match res {
            Ok(sess) => {
                // If user left the room while connecting, drop immediately to remove adapter & firewall rule.
                if self.active_room.is_none() || self.p2p.is_none() {
                    std::thread::spawn(move || drop(sess));
                    return;
                }
                let ip = sess.local_ip;
                self.vlan = Some(sess);
                self.sync_vlan_routes();
                self.sync_kernel_fast_sink();
                if let Some(p2p) = &self.p2p {
                    p2p.cmd(KernelCmd::SetVlanJoined(true));
                }
                self.set_status(format!("已加入局域网服务（{ip}/24）"), false);
            }
            Err(e) => {
                self.set_status(e, true);
            }
        }
    }

    fn leave_room(&mut self, ctx: &egui::Context) {
        self.speedtesting_peer = None;
        self.stop_voice();
        self.stop_remote_all();
        self.stop_vlan_async();
        let is_direct = self.active_room.as_ref().map(|r| r.is_direct).unwrap_or(false);
        if let Some(p2p) = self.p2p.take() {
            if is_direct {
                p2p.cmd(KernelCmd::BroadcastLeaveAndStop);
            } else {
                p2p.cmd(KernelCmd::Stop);
            }
        }
        if let Some(handle) = self.signal.take() {
            let _ = handle.cmd_tx.send(SignalCmd::LeaveAndClose);
        }
        self.active_room = None;
        self.connecting = false;
        self.chat_input.clear();
        self.editing_room_pw = false;
        self.edit_room_pw_input.clear();
        self.room_tab = RoomTab::Members;
        self.unread_chat = 0;
        self.page = Page::Home;
        logger::info("room", "已离开房间");
        self.set_status("已离开房间", false);
        Self::resize_viewport(ctx, HOME_SIZE);
    }

    /// Removes a peer from a direct room and deterministically promotes a new host
    /// if the departed peer was the current host (all surviving peers agree on the same ID).
    fn remove_direct_peer_and_rehost(&mut self, peer_id: &str, reason: &str) {
        let mut msg = None;
        if let Some(room) = &mut self.active_room {
            if !room.is_direct {
                return;
            }
            let departed_name = room
                .peers
                .iter()
                .find(|p| p.identity.peer_id == peer_id)
                .map(|p| p.identity.display_name.clone())
                .unwrap_or_else(|| "成员".to_string());
            let was_host = room.summary.host_id == peer_id;

            room.peers.retain(|p| p.identity.peer_id != peer_id);
            room.peer_status.remove(peer_id);
            room.last_speedtest.remove(peer_id);
            room.summary.member_count = room.peers.len() + 1;

            if was_host {
                let mut candidates: Vec<(&str, &str)> = vec![(
                    room.self_peer.identity.peer_id.as_str(),
                    room.self_peer.identity.display_name.as_str(),
                )];
                for p in &room.peers {
                    candidates.push((p.identity.peer_id.as_str(), p.identity.display_name.as_str()));
                }
                if let Some((new_hid, new_hname)) = candidates.into_iter().min_by_key(|(id, _)| *id)
                {
                    let nh_id = new_hid.to_string();
                    let nh_name = new_hname.to_string();
                    room.summary.host_id = nh_id;
                    room.summary.host_name = nh_name.clone();
                    msg = Some(format!("{departed_name} {reason}，{nh_name} 成为新房主"));
                }
            } else {
                msg = Some(format!("{departed_name} {reason}"));
            }
        }
        if let Some(m) = msg {
            logger::info("direct", &m);
            self.set_status(m, false);
        }
        self.on_peer_departed_cleanup_remote(peer_id);
    }

    fn run_speedtest_for(&mut self, peer_id: String) {
        if self.speedtesting_peer.is_some() {
            return;
        }
        if let Some(p2p) = &self.p2p {
            p2p.cmd(KernelCmd::RunSpeedtest(peer_id.clone()));
            self.speedtesting_peer = Some(peer_id);
            self.set_status("正在测试连接质量（30 包）…", false);
        }
    }

    fn poll_signal_and_kernel(&mut self, ctx: &egui::Context) {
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
                    self.set_status("正在连接信令服务器…", false);
                }
                SignalEvent::RoomJoined {
                    room,
                    self_peer,
                    peers,
                } => {
                    self.connecting = false;
                    logger::info(
                        "signal",
                        format!("已进入房间 {}（{}），成员 {} 人", room.name, room.id, peers.len() + 1),
                    );
                    self.set_status(
                        format!("连接保持中 · 房间 {}（{} 人）", room.id, peers.len() + 1),
                        false,
                    );

                    if let Some(old_p2p) = self.p2p.take() {
                        old_p2p.cmd(KernelCmd::Stop);
                    }
                    let local_key = self
                        .pending_local_key
                        .take()
                        .unwrap_or_else(LocalIdentityKey::generate);
                    let p2p_handle = kernel::start_kernel(
                        self_peer.identity.peer_id.clone(),
                        local_key,
                        ctx.clone(),
                    );
                    for p in &peers {
                        if !p.identity.public_key.is_empty() {
                            p2p_handle.cmd(KernelCmd::SetPeerPublicKey {
                                peer_id: p.identity.peer_id.clone(),
                                public_key: p.identity.public_key.clone(),
                            });
                        }
                        if !p.candidates.is_empty() {
                            p2p_handle.cmd(KernelCmd::UpdatePeer {
                                peer_id: p.identity.peer_id.clone(),
                                candidates: p.candidates.clone(),
                                allow_relay: p.network.allow_relay,
                            });
                        }
                    }
                    self.p2p = Some(p2p_handle);

        let saved_pw = {
            let trimmed = self.room_password.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_string())
            }
        };
                    self.active_room = Some(ActiveRoom {
                        is_direct: false,
                        summary: room,
                        room_password: saved_pw,
                        self_peer,
                        peers,
                        relay_manual: false,
                        my_direct_link: String::new(),
                        local_nat: NatKind::Unknown,
                        peer_status: HashMap::new(),
                        last_speedtest: HashMap::new(),
                        chat_messages: Vec::new(),
                        peer_logs: HashMap::new(),
                    });
                    self.synced_log_peers.clear();
                    self.log_filter_peer = None;
                    self.room_tab = RoomTab::Members;
                    self.unread_chat = 0;
                    self.chat_input.clear();
                    self.editing_room_pw = false;
                    self.edit_room_pw_input.clear();
                    self.page = Page::InRoom;
                    Self::resize_viewport(ctx, ROOM_SIZE);
                }
                SignalEvent::PeerJoined(peer) => {
                    if let Some(p2p) = &self.p2p {
                        if !peer.identity.public_key.is_empty() {
                            p2p.cmd(KernelCmd::SetPeerPublicKey {
                                peer_id: peer.identity.peer_id.clone(),
                                public_key: peer.identity.public_key.clone(),
                            });
                        }
                        if !peer.candidates.is_empty() {
                            p2p.cmd(KernelCmd::UpdatePeer {
                                peer_id: peer.identity.peer_id.clone(),
                                candidates: peer.candidates.clone(),
                                allow_relay: peer.network.allow_relay,
                            });
                        }
                    }
                    let mut joined_name = None;
                    if let Some(room) = &mut self.active_room {
                        room.peers
                            .retain(|p| p.identity.peer_id != peer.identity.peer_id);
                        let name = peer.identity.display_name.clone();
                        room.peers.push(peer);
                        room.summary.member_count = room.peers.len() + 1;
                        logger::info("room", format!("{name} 加入房间"));
                        self.set_status(format!("{name} 加入房间"), false);
                        joined_name = Some(name);
                    }
                    if let Some(name) = joined_name {
                        self.notifier
                            .notify_if_background(self.is_foreground(), NotifyKind::PeerJoined { name });
                    }
                    self.sync_vlan_routes();
                }
                SignalEvent::PeerLeft(peer_id) => {
                    if let Some(p2p) = &self.p2p {
                        p2p.cmd(KernelCmd::RemovePeer(peer_id.clone()));
                    }
                    let mut left_name = None;
                    if let Some(room) = &mut self.active_room {
                        left_name = room
                            .peers
                            .iter()
                            .find(|p| p.identity.peer_id == peer_id)
                            .map(|p| p.identity.display_name.clone());
                        room.peers.retain(|p| p.identity.peer_id != peer_id);
                        room.peer_status.remove(&peer_id);
                        room.last_speedtest.remove(&peer_id);
                        room.summary.member_count = room.peers.len() + 1;
                        logger::info("room", format!("成员离开：{peer_id}"));
                        self.set_status("有成员离开房间", false);
                    }
                    if let Some(name) = left_name {
                        self.notifier
                            .notify_if_background(self.is_foreground(), NotifyKind::PeerLeft { name });
                    }
                    self.on_peer_departed_cleanup_remote(&peer_id);
                    self.sync_vlan_routes();
                }
                SignalEvent::PeerCandidatesUpdated {
                    peer_id,
                    candidates,
                    network,
                } => {
                    if let Some(p2p) = &self.p2p {
                        p2p.cmd(KernelCmd::UpdatePeer {
                            peer_id: peer_id.clone(),
                            candidates: candidates.clone(),
                            allow_relay: network.as_ref().map(|n| n.allow_relay).unwrap_or(true),
                        });
                    }
                    if let Some(room) = &mut self.active_room {
                        if let Some(p) = room
                            .peers
                            .iter_mut()
                            .find(|p| p.identity.peer_id == peer_id)
                        {
                            p.candidates = candidates;
                            if let Some(net) = network {
                                p.network = net;
                            }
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
                    self.stop_voice();
                    self.stop_remote_all();
                    self.stop_vlan_async();
                    if let Some(p2p) = self.p2p.take() {
                        p2p.cmd(KernelCmd::Stop);
                    }
                    self.signal = None;
                    self.active_room = None;
                    self.connecting = false;
                    self.chat_input.clear();
                    self.editing_room_pw = false;
                    self.page = Page::Home;
                    self.notifier.notify_if_background(
                        self.is_foreground(),
                        NotifyKind::Kicked {
                            reason: reason.clone(),
                        },
                    );
                    self.set_status(reason, true);
                    Self::resize_viewport(ctx, HOME_SIZE);
                }
                SignalEvent::RoomPasswordUpdated { has_password } => {
                    if let Some(room) = &mut self.active_room {
                        room.summary.has_password = has_password;
                        if !has_password {
                            room.room_password = None;
                        }
                    }
                    self.set_status(
                        if has_password {
                            "房间密码已更新"
                        } else {
                            "房间密码已清除"
                        },
                        false,
                    );
                }
                SignalEvent::Error(msg) => {
                    self.connecting = false;
                    self.set_status(msg, true);
                }
                SignalEvent::Disconnected(reason) => {
                    self.stop_voice();
                    self.stop_remote_all();
                    self.stop_vlan_async();
                    if let Some(p2p) = self.p2p.take() {
                        p2p.cmd(KernelCmd::Stop);
                    }
                    self.signal = None;
                    self.connecting = false;
                    if self.active_room.is_some() {
                        self.active_room = None;
                        self.page = Page::Home;
                        Self::resize_viewport(ctx, HOME_SIZE);
                    }
                    if !self.status_is_error {
                        logger::info("signal", &reason);
                        self.status_text = reason;
                    }
                }
            }
        }

        // Poll tokio UDP transport kernel events
        let mut p2p_events = Vec::new();
        if let Some(p2p) = &mut self.p2p {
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
                                public_key: room.self_peer.identity.public_key.clone(),
                                candidates: cands,
                            };
                            room.my_direct_link = direct::encode_link(&inv);
                            self.set_status(
                                format!("直连链接已生成 · 本机 {}", nat_kind.label_zh()),
                                false,
                            );
                        }
                    }
                }
                KernelEvent::PeerUpdate {
                    peer_id,
                    mode,
                    rtt_ms,
                    jitter_ms,
                    loss_pct,
                    endpoint,
                    stats,
                    peer_nat,
                    peer_has_ipv6,
                    peer_vlan_joined,
                    peer_remote_sharing,
                    peer_voice_joined,
                } => {
                    if let Some(room) = &mut self.active_room {
                        if let (Some(nat), Some(has_v6)) = (peer_nat, peer_has_ipv6) {
                            if let Some(p) = room
                                .peers
                                .iter_mut()
                                .find(|p| p.identity.peer_id == peer_id)
                            {
                                if nat != NatKind::Unknown {
                                    p.network.nat_type = nat.as_signal_str().to_string();
                                }
                                p.network.has_ipv6 = has_v6;
                            }
                        }
                        let prev_vlan = room
                            .peer_status
                            .get(&peer_id)
                            .map(|s| s.vlan_joined)
                            .unwrap_or(false);
                        let prev_remote = room
                            .peer_status
                            .get(&peer_id)
                            .map(|s| s.remote_sharing)
                            .unwrap_or(false);
                        let prev_voice = room
                            .peer_status
                            .get(&peer_id)
                            .map(|s| s.voice_joined)
                            .unwrap_or(false);
                        let was_alive = room
                            .peer_status
                            .get(&peer_id)
                            .map(|s| s.mode != LinkMode::Probing)
                            .unwrap_or(false);
                        let alive = mode != LinkMode::Probing;
                        let prev_mode = room.peer_status.get(&peer_id).map(|s| s.mode.clone());
                        let mode_copy = mode.clone();
                        room.peer_status.insert(
                            peer_id.clone(),
                            PeerLinkStatus {
                                mode,
                                rtt_ms,
                                jitter_ms,
                                loss_pct,
                                endpoint,
                                stats,
                                vlan_joined: peer_vlan_joined.unwrap_or(prev_vlan),
                                remote_sharing: peer_remote_sharing.unwrap_or(prev_remote),
                                voice_joined: peer_voice_joined.unwrap_or(prev_voice),
                            },
                        );
                        if let Some(pm) = &prev_mode {
                            if alive && was_alive && *pm != mode_copy {
                                let label = |m: &LinkMode| match m {
                                    LinkMode::Direct { channel } => channel.label_zh().to_string(),
                                    LinkMode::Relay { via_peer_id } => format!("中继({via_peer_id})"),
                                    LinkMode::Probing => "探测中".to_string(),
                                };
                                let who = room
                                    .peers
                                    .iter()
                                    .find(|p| p.identity.peer_id == peer_id)
                                    .map(|p| p.identity.display_name.clone())
                                    .unwrap_or_else(|| peer_id.clone());
                                logger::info(
                                    "route",
                                    format!(
                                        "与 {who} 链路切换：{} → {}（{}）",
                                        label(pm),
                                        label(&mode_copy),
                                        room.peer_status
                                            .get(&peer_id)
                                            .and_then(|s| s.endpoint.clone())
                                            .unwrap_or_else(|| "—".to_string())
                                    ),
                                );
                            }
                        }
                        if alive && !was_alive {
                            let name = room
                                .peers
                                .iter()
                                .find(|p| p.identity.peer_id == peer_id)
                                .map(|p| p.identity.display_name.as_str())
                                .unwrap_or("成员");
                            let kind = match mode_copy {
                                LinkMode::Direct { channel: ChannelKind::Lan } => "局域网",
                                LinkMode::Direct { channel: ChannelKind::Ipv6 } => "IPv6",
                                LinkMode::Direct { channel: ChannelKind::P2p } => "P2P",
                                LinkMode::Relay { .. } => "中继",
                                LinkMode::Probing => "探测中",
                            };
                            let msg = match rtt_ms {
                                Some(ms) => format!("已连接（{kind}）{name} · {ms} ms"),
                                None => format!("已连接（{kind}）{name}"),
                            };
                            logger::info("kernel", &msg);
                            self.set_status(msg, false);
                        } else if !alive && was_alive {
                            logger::warn("kernel", format!("与 {peer_id} 连接中断，正在重连"));
                            self.set_status("连接中断，正在重连…", false);
                        }
                    }
                    // Backup close: if host heartbeat flips remote_sharing -> false, close viewer cleanly.
                    if peer_remote_sharing == Some(false) {
                        let watching_this = self
                            .remote_viewer
                            .as_ref()
                            .map(|v| v.host_peer_id == peer_id)
                            .unwrap_or(false);
                        if watching_this {
                            if let Some(v) = self.remote_viewer.take() {
                                v.stop();
                            }
                            self.sync_kernel_fast_sink();
                            self.set_status("对方已停止桌面共享", false);
                        }
                    }
                }
                KernelEvent::NeedReconnectRefresh => {
                    if let Some(p2p) = &self.p2p {
                        p2p.cmd(KernelCmd::RefreshCandidates);
                    }
                    self.set_status("检测到通道中断，正在刷新候选地址…", false);
                }
                KernelEvent::SpeedtestDone(res) => {
                    if self.speedtesting_peer.as_deref() == Some(res.peer_id.as_str()) {
                        self.speedtesting_peer = None;
                    }
                    let summary = format!(
                        "测速完成：{:.1}/{:.1}/{:.1} ms · 抖动 {:.1} ms · 丢包 {:.0}% · ↑ {:.1} Mbps · ↓ {:.1} Mbps",
                        res.min_ms,
                        res.avg_ms,
                        res.max_ms,
                        res.jitter_ms,
                        res.loss_pct,
                        res.up_mbps,
                        res.down_mbps
                    );
                    if let Some(room) = &mut self.active_room {
                        room.last_speedtest.insert(res.peer_id.clone(), res);
                    }
                    self.set_status(summary, false);
                }
                KernelEvent::PeerExplicitLeft(peer_id) => {
                    self.remove_direct_peer_and_rehost(&peer_id, "已离开房间");
                }
                KernelEvent::PeerTimedOut(peer_id) => {
                    let is_direct = self.active_room.as_ref().map(|r| r.is_direct).unwrap_or(false);
                    if is_direct {
                        self.remove_direct_peer_and_rehost(&peer_id, "心跳超时，已移出房间");
                    }
                }
                KernelEvent::DataReceived {
                    from_peer_id,
                    payload,
                    ..
                } => {
                    if payload.len() > 4 && &payload[0..4] == REMOTE_VIDEO_MAGIC {
                        if let Some(viewer) = &mut self.remote_viewer {
                            if viewer.host_peer_id == from_peer_id {
                                viewer.handle_video_shard(&payload);
                            }
                        }
                    } else if payload.len() > 4 && &payload[0..4] == REMOTE_CTRL_MAGIC {
                        if let Some(msg) = decode_ctrl(&payload) {
                            if let Some(host) = &self.remote_host {
                                host.handle_ctrl_from_peer(&from_peer_id, msg.clone());
                            }
                            let mut close_viewer = false;
                            let mut viewer_status: Option<String> = None;
                            if let Some(viewer) = &mut self.remote_viewer {
                                if viewer.host_peer_id == from_peer_id {
                                    let (keep, status) = viewer.handle_ctrl_from_host(msg);
                                    viewer_status = status;
                                    if !keep {
                                        close_viewer = true;
                                    }
                                }
                            }
                            if close_viewer {
                                self.remote_viewer = None;
                            }
                            if let Some(st) = viewer_status {
                                self.set_status(st, false);
                            }
                        }
                    } else if payload.len() > 4 && &payload[0..4] == VLAN_MAGIC {
                        if let Some(v) = &self.vlan {
                            v.inject_inbound(&payload[4..]);
                        }
                    } else if payload.len() > 4 && &payload[0..4] == CHAT_MAGIC {
                        if let Ok(text) = String::from_utf8(payload[4..].to_vec()) {
                            let mut chat_notify: Option<(String, String)> = None;
                            if let Some(room) = &mut self.active_room {
                                let sender = room
                                    .peers
                                    .iter()
                                    .find(|p| p.identity.peer_id == from_peer_id)
                                    .map(|p| p.identity.display_name.clone())
                                    .unwrap_or_else(|| "成员".to_string());
                                let msg = serde_json::from_str::<ChatMessage>(&text)
                                    .unwrap_or_else(|_| ChatMessage::new(from_peer_id, sender, text));
                                if !room.chat_messages.iter().any(|m| m.id == msg.id) {
                                    let notify_sender = msg.sender.clone();
                                    let notify_text = msg.text.clone();
                                    room.chat_messages.push(msg);
                                    if room.chat_messages.len() > 200 {
                                        let drop_n = room.chat_messages.len() - 200;
                                        room.chat_messages.drain(0..drop_n);
                                    }
                                    if self.room_tab != RoomTab::Chat {
                                        self.unread_chat += 1;
                                    }
                                    if !self.config.chat_dnd {
                                        chat_notify = Some((notify_sender, notify_text));
                                    }
                                }
                            }
                            if let Some((sender, text)) = chat_notify {
                                self.notifier.notify_if_background(
                                    self.is_foreground(),
                                    NotifyKind::ChatMessage { sender, text },
                                );
                            }
                        }
                    } else if payload.len() > 4 && &payload[0..4] == LOG_MAGIC {
                        if let Ok(pkt) = serde_json::from_slice::<SharedLogPacket>(&payload[4..]) {
                            let mut updated = false;
                            if let Some(room) = &mut self.active_room {
                                let entry = room
                                    .peer_logs
                                    .entry(from_peer_id.clone())
                                    .or_default();
                                entry.name = pkt.name;
                                entry.version = pkt.version;
                                entry.nat = pkt.nat;
                                entry.local_ips = pkt.local_ips;
                                entry.virtual_ip = pkt.virtual_ip;
                                entry.peers_brief = pkt.peers_brief;
                                entry.updated_at_hms = now_hms();
                                // A full sync means the sender (re)started or just met us: reset history.
                                if pkt.full_sync {
                                    entry.lines.clear();
                                    entry.last_seq = 0;
                                }
                                if pkt.seqs.len() == pkt.lines.len() {
                                    // Exact de-duplication by sender-side sequence number.
                                    for (s, l) in pkt.seqs.into_iter().zip(pkt.lines) {
                                        if s > entry.last_seq {
                                            entry.last_seq = s;
                                            entry.lines.push_back(l);
                                        }
                                    }
                                } else {
                                    // Legacy peers without sequence numbers.
                                    for l in pkt.lines {
                                        if !entry.lines.iter().rev().take(80).any(|x| *x == l) {
                                            entry.lines.push_back(l);
                                        }
                                    }
                                }
                                while entry.lines.len() > 400 {
                                    entry.lines.pop_front();
                                }
                                updated = true;
                            }
                            if updated {
                                let snap = self.build_shared_peer_logs_text();
                                logger::write_shared_snapshot(&snap);
                            }
                        }
                    }
                }
            }
        }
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
                    self.set_status(format!("已是最新版本 v{}", updater::LOCAL_VERSION), false);
                }
                UpdateEvent::Available(info) => {
                    self.update_checking = false;
                    self.updater = None;
                    self.set_status(
                        if info.notes.is_empty() {
                            format!("发现新版本 v{}", info.version)
                        } else {
                            format!("发现新版本：{}", info.notes)
                        },
                        false,
                    );
                    self.notifier.notify_if_background(
                        self.is_foreground(),
                        NotifyKind::UpdateAvailable {
                            version: info.version.clone(),
                        },
                    );
                    self.available_update = Some(info);
                }
                UpdateEvent::Downloading => {
                    self.update_downloading = true;
                    self.set_status("正在下载更新…（点击按钮可取消）", false);
                }
                UpdateEvent::Cancelled => {
                    self.update_downloading = false;
                    self.updater = None;
                    self.set_status("已取消更新下载", false);
                }
                UpdateEvent::ReadyToRestart => {
                    self.update_downloading = false;
                    self.updater = None;
                    self.set_status("更新已就绪，正在重启…", false);
                    self.request_real_exit(ctx);
                }
                UpdateEvent::Error(msg) => {
                    self.update_checking = false;
                    self.update_downloading = false;
                    self.updater = None;
                    self.set_status(msg, true);
                }
            }
        }
    }

    fn trigger_check_update(&mut self, ctx: &egui::Context) {
        if self.update_checking || self.update_downloading {
            return;
        }
        self.update_checking = true;
        self.set_status("正在检查更新…", false);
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
        self.set_status("正在下载更新…", false);
        self.updater = Some(updater::download_and_install(url, ctx.clone()));
    }

    fn cancel_install_update(&mut self) {
        if let Some(u) = &self.updater {
            u.cancel();
        }
        self.update_downloading = false;
        self.set_status("正在取消更新下载…", false);
    }

    fn open_lobby(&mut self, ctx: &egui::Context) {
        if self.save_nickname().is_none() {
            return;
        }
        self.page = Page::Lobby;
        Self::resize_viewport(ctx, LOBBY_SIZE);
        self.refresh_lobby(ctx);
    }

    fn refresh_lobby(&mut self, ctx: &egui::Context) {
        self.lobby_loading = true;
        self.set_status("正在刷新房间大厅…", false);
        if self.config.server_url.trim().is_empty() {
            self.lobby_loading = false;
            self.set_status("请先在右上角「设置」中填写信令服务器地址", true);
            return;
        }
        self.lobby_rx = Some(signal::fetch_rooms(
            self.config.server_url.clone(),
            self.config.get_access_key(),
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
                    self.set_status(format!("大厅共 {} 个房间", rooms.len()), false);
                    self.lobby_rooms = rooms;
                }
                Err(e) => self.set_status(e, true),
            }
        }
    }

    fn fixed_input(
        ui: &mut egui::Ui,
        value: &mut String,
        width: f32,
        hint: &str,
        password: bool,
    ) -> egui::Response {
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

    fn render_top_bar(
        &mut self,
        ctx: &egui::Context,
        title: &str,
        show_back: bool,
        show_settings: bool,
    ) {
        let mut do_install_update = false;
        let has_update = self.available_update.is_some();
        let downloading = self.update_downloading;

        egui::TopBottomPanel::top("top_bar")
            .exact_height(34.0)
            .show_separator_line(false)
            .frame(
                egui::Frame::NONE
                    .fill(egui::Color32::from_rgb(245, 245, 245))
                    .inner_margin(egui::Margin::symmetric(12, 4)),
            )
            .show(ctx, |ui| {
                ui.horizontal_centered(|ui| {
                    ui.label(egui::RichText::new(title).strong().size(13.5));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if show_back
                            && ui.add_sized([46.0, 22.0], egui::Button::new("返回")).clicked()
                        {
                            if self.page == Page::Settings {
                                self.server_url = self.config.server_url.clone();
                                self.server_access_key.clear();
                            }
                            self.connecting = false;
                            self.page = Page::Home;
                            self.set_status("就绪", false);
                            Self::resize_viewport(ctx, HOME_SIZE);
                        }
                        if show_settings
                            && ui.add_sized([46.0, 22.0], egui::Button::new("设置")).clicked()
                        {
                            self.server_url = self.config.server_url.clone();
                            self.server_access_key.clear();
                            self.page = Page::Settings;
                            Self::resize_viewport(ctx, SETTINGS_SIZE);
                        }
                        if show_settings && has_update {
                            if downloading {
                                let btn = egui::Button::new(
                                    egui::RichText::new("取消下载").color(egui::Color32::WHITE),
                                )
                                .fill(egui::Color32::from_rgb(220, 38, 38));
                                if ui.add(btn).clicked() {
                                    self.cancel_install_update();
                                }
                            } else {
                                let btn = egui::Button::new(
                                    egui::RichText::new("有更新").color(egui::Color32::WHITE),
                                )
                                .fill(egui::Color32::from_rgb(22, 163, 74));
                                if ui.add(btn).clicked() {
                                    do_install_update = true;
                                }
                            }
                        }
                    });
                });
            });

        if do_install_update {
            self.trigger_install_update(ctx);
        }
    }

    fn render_status_bar(&self, ctx: &egui::Context) {
        egui::TopBottomPanel::bottom("status_bar")
            .exact_height(24.0)
            .show_separator_line(false)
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

    fn render_home(&mut self, ctx: &egui::Context) {
        self.render_top_bar(ctx, "oneTable", false, true);
        self.render_status_bar(ctx);

        egui::CentralPanel::default()
            .frame(
                egui::Frame::NONE
                    .fill(egui::Color32::WHITE)
                    .inner_margin(egui::Margin::symmetric(16, 14)),
            )
            .show(ctx, |ui| {
                let gap = ui.spacing().item_spacing.x;
                let total_w = ui.available_width();

                // 1. Compact 2-tab switcher tightly below top bar (same size & style as room tabs)
                ui.allocate_ui_with_layout(
                    egui::vec2(total_w, 26.0),
                    egui::Layout::left_to_right(egui::Align::Center),
                    |ui| {
                        let s_active = self.home_tab == HomeTab::Server;
                        let s_btn = egui::Button::new(
                            egui::RichText::new("信令联机")
                                .size(12.0)
                                .strong()
                                .color(if s_active {
                                    egui::Color32::WHITE
                                } else {
                                    egui::Color32::from_rgb(63, 63, 70)
                                }),
                        )
                        .fill(if s_active {
                            egui::Color32::from_rgb(37, 99, 235)
                        } else {
                            egui::Color32::from_rgb(244, 244, 245)
                        })
                        .corner_radius(egui::CornerRadius::same(4))
                        .min_size(egui::vec2(78.0, 26.0));
                        if ui.add(s_btn).clicked() {
                            self.home_tab = HomeTab::Server;
                        }

                        let d_active = self.home_tab == HomeTab::Direct;
                        let d_btn = egui::Button::new(
                            egui::RichText::new("无信令直连")
                                .size(12.0)
                                .strong()
                                .color(if d_active {
                                    egui::Color32::WHITE
                                } else {
                                    egui::Color32::from_rgb(63, 63, 70)
                                }),
                        )
                        .fill(if d_active {
                            egui::Color32::from_rgb(37, 99, 235)
                        } else {
                            egui::Color32::from_rgb(244, 244, 245)
                        })
                        .corner_radius(egui::CornerRadius::same(4))
                        .min_size(egui::vec2(86.0, 26.0));
                        if ui.add(d_btn).clicked() {
                            self.home_tab = HomeTab::Direct;
                        }
                    },
                );

                ui.add_space(12.0);

                // 2. Shared Nickname row
                ui.allocate_ui_with_layout(
                    egui::vec2(total_w, ROW_H),
                    egui::Layout::left_to_right(egui::Align::Center),
                    |ui| {
                        Self::fixed_label(ui, "昵称", LABEL_W);
                        let input_w = (total_w - LABEL_W - gap).max(80.0);
                        Self::fixed_input(ui, &mut self.nickname, input_w, "输入显示昵称", false);
                    },
                );

                ui.add_space(12.0);

                // 3. Active tab body (all neutral buttons; blue reserved for active tab ONLY)
                let card_pad = 12.0;
                let inner_w = (total_w - card_pad * 2.0).max(160.0);
                egui::Frame::NONE
                    .fill(egui::Color32::from_rgb(247, 247, 248))
                    .corner_radius(egui::CornerRadius::same(4))
                    .inner_margin(egui::Margin::symmetric(card_pad as i8, 14))
                    .show(ui, |ui| {
                        if self.home_tab == HomeTab::Server {
                            let half_w = ((inner_w - gap) * 0.5).max(80.0);
                            ui.allocate_ui_with_layout(
                                egui::vec2(inner_w, ROW_H),
                                egui::Layout::left_to_right(egui::Align::Center),
                                |ui| {
                                    if ui
                                        .add_sized([half_w, ROW_H], egui::Button::new("创建房间"))
                                        .clicked()
                                    {
                                        if self.save_nickname().is_some() {
                                            self.page = Page::OnlineRoom { is_host: true };
                                            self.set_status("就绪", false);
                                        }
                                    }
                                    if ui
                                        .add_sized([half_w, ROW_H], egui::Button::new("浏览大厅"))
                                        .clicked()
                                    {
                                        self.open_lobby(ctx);
                                    }
                                },
                            );

                            ui.add_space(10.0);
                            ui.allocate_ui_with_layout(
                                egui::vec2(inner_w, ROW_H),
                                egui::Layout::left_to_right(egui::Align::Center),
                                |ui| {
                                    let btn_w = 72.0;
                                    let input_w = (inner_w - btn_w - gap).max(80.0);
                                    let resp = Self::fixed_input(
                                        ui,
                                        &mut self.join_room_id,
                                        input_w,
                                        "粘贴房间链接或房间号",
                                        false,
                                    );
                                    let enter_join = resp.lost_focus()
                                        && ui.input(|i| i.key_pressed(egui::Key::Enter));

                                    if enter_join
                                        || ui
                                            .add_sized([btn_w, ROW_H], egui::Button::new("链接直连"))
                                            .clicked()
                                    {
                                        if self.save_nickname().is_some() {
                                            match direct::parse_room_link_or_id(&self.join_room_id)
                                            {
                                                Ok((rid, pw)) => {
                                                    self.join_room_id = rid;
                                                    self.room_password = pw.unwrap_or_default();
                                                    self.start_online_action(ctx, false);
                                                }
                                                Err(e) => self.set_status(e, true),
                                            }
                                        }
                                    }
                                },
                            );
                        } else {
                            ui.allocate_ui_with_layout(
                                egui::vec2(inner_w, ROW_H),
                                egui::Layout::left_to_right(egui::Align::Center),
                                |ui| {
                                    if ui
                                        .add_sized(
                                            [inner_w, ROW_H],
                                            egui::Button::new("生成我的直连链接"),
                                        )
                                        .clicked()
                                    {
                                        self.start_direct_room(ctx, None);
                                    }
                                },
                            );

                            ui.add_space(10.0);
                            ui.allocate_ui_with_layout(
                                egui::vec2(inner_w, ROW_H),
                                egui::Layout::left_to_right(egui::Align::Center),
                                |ui| {
                                    let input_w = (inner_w - BTN_JOIN_W - gap).max(80.0);
                                    let resp = Self::fixed_input(
                                        ui,
                                        &mut self.direct_link_input,
                                        input_w,
                                        "粘贴对方直连链接 onetable://...",
                                        false,
                                    );
                                    let enter_direct = resp.lost_focus()
                                        && ui.input(|i| i.key_pressed(egui::Key::Enter));

                                    if enter_direct
                                        || ui
                                            .add_sized(
                                                [BTN_JOIN_W, ROW_H],
                                                egui::Button::new("加入"),
                                            )
                                            .clicked()
                                    {
                                        let raw = self.direct_link_input.trim().to_string();
                                        if raw.is_empty() {
                                            self.set_status("请粘贴直连链接", true);
                                        } else {
                                            self.start_direct_room(ctx, Some(raw));
                                        }
                                    }
                                },
                            );
                        }
                    });
            });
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
                            "粘贴房间链接或房间号加入",
                            false,
                        );
                        let enter_join =
                            resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                        if enter_join
                            || ui
                                .add_sized([BTN_JOIN_W, ROW_H], egui::Button::new("加入"))
                                .clicked()
                        {
                            match direct::parse_room_link_or_id(&self.join_room_id) {
                                Ok((rid, pw)) => {
                                    join_with_pw = Some(rid);
                                    if pw.is_some() {
                                        self.room_password = pw.unwrap_or_default();
                                        join_direct = join_with_pw.take();
                                    } else {
                                        self.room_password.clear();
                                        join_direct = join_with_pw.take();
                                    }
                                }
                                Err(e) => self.set_status(e, true),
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
                    egui::ScrollArea::vertical()
                    .id_salt("member_scroll")
                    .max_height(210.0)
                    .show(ui, |ui| {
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
            self.set_status("就绪", false);
            Self::resize_viewport(ctx, HOME_SIZE);
        } else if do_refresh {
            self.refresh_lobby(ctx);
        } else if go_create {
            self.page = Page::OnlineRoom { is_host: true };
            self.set_status("就绪", false);
            Self::resize_viewport(ctx, HOME_SIZE);
        } else if let Some(rid) = join_direct {
            self.join_room_id = rid;
            self.start_online_action(ctx, false);
        } else if let Some(rid) = join_with_pw {
            self.join_room_id = rid;
            self.page = Page::OnlineRoom { is_host: false };
            self.set_status("就绪", false);
            Self::resize_viewport(ctx, HOME_SIZE);
        }
    }

    fn render_online_room(&mut self, ctx: &egui::Context, is_host: bool) {
        self.render_top_bar(
            ctx,
            if is_host { "创建房间" } else { "加入房间" },
            true,
            false,
        );
        self.render_status_bar(ctx);

        egui::CentralPanel::default()
            .frame(
                egui::Frame::NONE
                    .fill(egui::Color32::WHITE)
                    .inner_margin(egui::Margin::symmetric(16, 18)),
            )
            .show(ctx, |ui| {
                let gap = ui.spacing().item_spacing.x;
                let total_w = ui.available_width();
                let mut submit = false;

                ui.allocate_ui_with_layout(
                    egui::vec2(total_w, ROW_H),
                    egui::Layout::left_to_right(egui::Align::Center),
                    |ui| {
                        Self::fixed_label(ui, if is_host { "名称" } else { "房号" }, LABEL_W);
                        let input_w = (total_w - LABEL_W - gap).max(80.0);
                        let resp = if is_host {
                            Self::fixed_input(ui, &mut self.room_name, input_w, "留空自动命名", false)
                        } else {
                            Self::fixed_input(ui, &mut self.join_room_id, input_w, "输入房间号", false)
                        };
                        if resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                            submit = true;
                        }
                    },
                );

                ui.add_space(10.0);
                ui.allocate_ui_with_layout(
                    egui::vec2(total_w, ROW_H),
                    egui::Layout::left_to_right(egui::Align::Center),
                    |ui| {
                        Self::fixed_label(ui, "密码", LABEL_W);
                        let input_w = (total_w - LABEL_W - gap).max(80.0);
                        let resp = Self::fixed_input(
                            ui,
                            &mut self.room_password,
                            input_w,
                            if is_host { "默认已随机生成，可修改或留空" } else { "输入房间密码" },
                            !is_host,
                        );
                        if resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                            submit = true;
                        }
                    },
                );

                if is_host {
                    ui.add_space(8.0);
                    ui.allocate_ui_with_layout(
                        egui::vec2(total_w, 22.0),
                        egui::Layout::left_to_right(egui::Align::Center),
                        |ui| {
                            ui.add_space(LABEL_W + gap);
                            ui.checkbox(&mut self.room_hidden, "隐藏房间（不在大厅显示，仅链接可入）");
                        },
                    );
                }

                ui.add_space(16.0);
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
                            "加入并进入"
                        };
                        if ui
                            .add_enabled(
                                !self.connecting,
                                egui::Button::new(label).min_size(egui::vec2(104.0, ROW_H)),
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

                ui.add_space(14.0);
                ui.label(
                    egui::RichText::new(format!("信令：{}", self.config.server_url))
                        .size(11.5)
                        .color(egui::Color32::GRAY),
                );
            });
    }

    /// Unified, identically structured hover tooltip for EVERY member row (self and remote peers).
    fn format_peer_tooltip(
        peer: &BootstrapPeer,
        is_me: bool,
        is_peer_host: bool,
        local_nat: NatKind,
        has_local_v6: bool,
        pstat: Option<&PeerLinkStatus>,
        last_test: Option<&SpeedtestResult>,
    ) -> String {
        let role = match (is_me, is_peer_host) {
            (true, true) => "我 · 房主",
            (true, false) => "我",
            (false, true) => "房主",
            (false, false) => "成员",
        };
        let vip = peer.identity.virtual_ip.as_deref().unwrap_or("—");

        let (mode_zh, endpoint, quality_str, rate_str) = if is_me {
            (
                "本机节点".to_string(),
                "本机多候选监听".to_string(),
                "—".to_string(),
                "—".to_string(),
            )
        } else if let Some(s) = pstat {
            let m = match &s.mode {
                LinkMode::Direct { channel: ChannelKind::Lan } => "局域网直连（IPv4 私网）",
                LinkMode::Direct { channel: ChannelKind::Ipv6 } => "IPv6 端到端直连",
                LinkMode::Direct { channel: ChannelKind::P2p } => "IPv4 P2P 打洞直连",
                LinkMode::Relay { .. } => "好友中继转发",
                LinkMode::Probing => "并行探测中…",
            };
            let ep = s.endpoint.as_deref().unwrap_or("—").to_string();
            let q = match s.rtt_ms {
                Some(ms) => format!(
                    "{ms} ms · 抖动 {} ms · 丢包 {:.0}%",
                    s.jitter_ms, s.loss_pct
                ),
                None => "—".to_string(),
            };
            let mut r = format!(
                "↑ {}  ↓ {}（累计 ↑ {}  ↓ {}）",
                kernel::format_rate(s.stats.tx_bps),
                kernel::format_rate(s.stats.rx_bps),
                kernel::format_bytes(s.stats.tx_total),
                kernel::format_bytes(s.stats.rx_total),
            );
            if s.stats.relay_forwarded_total > 0 {
                r.push_str(&format!(
                    " · 转发 {}",
                    kernel::format_bytes(s.stats.relay_forwarded_total)
                ));
            }
            (m.to_string(), ep, q, r)
        } else {
            (
                "并行探测中…".to_string(),
                "—".to_string(),
                "—".to_string(),
                "—".to_string(),
            )
        };

        let (nat_zh, v6_zh) = if is_me {
            (
                local_nat.label_zh().to_string(),
                if has_local_v6 { "已启用" } else { "未检测到" },
            )
        } else {
            let n = match peer.network.nat_type.as_str() {
                "full_cone" | "cone" => "锥形 NAT",
                "symmetric" => "对称型 NAT",
                _ => "未知",
            };
            (
                n.to_string(),
                if peer.network.has_ipv6 { "已启用" } else { "未检测到" },
            )
        };

        let mut lines = vec![
            format!("成员：{}（{role}）", peer.identity.display_name),
            format!("连接方式：{mode_zh}"),
            format!("对端地址：{endpoint}"),
            format!("NAT 类型：{nat_zh}"),
            format!("公网 IPv6：{v6_zh}"),
            format!("虚拟 IP：{vip}"),
            format!("延迟质量：{quality_str}"),
            format!("流量统计：{rate_str}"),
            "选路权重：局域网(-30) > IPv6(-10) > P2P(0) > 中继".to_string(),
        ];

        if let Some(st) = last_test {
            lines.push(format!(
                "最近测速：{}/{} 包 · {:.1}/{:.1}/{:.1} ms · 抖动 {:.1} ms · 丢包 {:.0}% · ↑ {:.1} Mbps · ↓ {:.1} Mbps",
                st.received, st.sent, st.min_ms, st.avg_ms, st.max_ms, st.jitter_ms, st.loss_pct, st.up_mbps, st.down_mbps
            ));
        }

        if !peer.candidates.is_empty() {
            lines.push(format!("候选地址（{}）：", peer.candidates.len()));
            for c in &peer.candidates {
                let k = match c.kind.as_str() {
                    "lan" => "局域网",
                    "ipv6" => "IPv6",
                    "srflx" => "公网",
                    other => other,
                };
                lines.push(format!("  [{k}] {}", c.addr));
            }
        }
        lines.join("\n")
    }

    fn render_in_room(&mut self, ctx: &egui::Context) {
        let Some(room) = self.active_room.as_ref() else {
            self.page = Page::Home;
            return;
        };

        let local_nat = room.local_nat;
        let has_local_v6 = room.self_peer.candidates.iter().any(|c| c.kind == "ipv6");
        let is_direct = room.is_direct;
        let my_direct_link = room.my_direct_link.clone();
        let room_title = room.summary.name.clone();
        let room_id = room.summary.id.clone();
        let room_pw = room.room_password.clone();
        let my_name = room.self_peer.identity.display_name.clone();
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
        let first_peer_id = room.peers.first().map(|p| p.identity.peer_id.clone());
        let _ = first_peer_id;

        let mut all_members: Vec<(BootstrapPeer, bool)> = vec![(room.self_peer.clone(), true)];
        for p in &room.peers {
            all_members.push((p.clone(), false));
        }
        let status_snapshot = room.peer_status.clone();
        let speedtest_snapshot = room.last_speedtest.clone();

        let mut leave_clicked = false;
        let mut copy_clicked = false;
        let mut copy_direct_clicked = false;
        let mut add_direct_clicked = false;
        let mut set_relay_cmd: Option<Option<String>> = None;
        let mut kick_peer_id: Option<String> = None;
        let mut watch_peer: Option<(String, String)> = None;
        let mut delete_msg_id: Option<String> = None;
        let mut clear_chat_clicked = false;
        let mut save_room_pw: Option<Option<String>> = None;
        let mut test_peer_id: Option<String> = None;
        let mut export_logs_clicked = false;
        let mut send_chat_clicked = false;

        // Top bar
        egui::TopBottomPanel::top("room_top_bar")
            .exact_height(36.0)
            .show_separator_line(false)
            .frame(
                egui::Frame::NONE
                    .fill(egui::Color32::from_rgb(245, 245, 245))
                    .inner_margin(egui::Margin::symmetric(12, 4)),
            )
            .show(ctx, |ui| {
                ui.horizontal_centered(|ui| {
                    let (rect, _) =
                        ui.allocate_exact_size(egui::vec2(8.0, 8.0), egui::Sense::hover());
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

        // Room ID strip or Direct link strip
        if !is_direct {
            egui::TopBottomPanel::top("room_info_bar")
                .exact_height(32.0)
                .show_separator_line(false)
                .frame(
                    egui::Frame::NONE
                        .fill(egui::Color32::from_rgb(250, 250, 250))
                        .inner_margin(egui::Margin::symmetric(12, 5)),
                )
                .show(ctx, |ui| {
                    let total_w = ui.available_width();
                    ui.allocate_ui_with_layout(
                        egui::vec2(total_w, 22.0),
                        egui::Layout::left_to_right(egui::Align::Center),
                        |ui| {
                            ui.add_sized(
                                [0.0, 22.0],
                                egui::Label::new(
                                    egui::RichText::new(format!("房间号 {room_id}"))
                                        .size(12.0)
                                        .monospace(),
                                )
                                .selectable(false),
                            );
                            if let Some(ref pw) = room_pw {
                                if !pw.is_empty() {
                                    ui.add_space(4.0);
                                    ui.add_sized(
                                        [0.0, 22.0],
                                        egui::Label::new(
                                            egui::RichText::new(format!("密码 {pw}"))
                                                .size(12.0)
                                                .monospace()
                                                .color(egui::Color32::from_rgb(217, 119, 6)),
                                        )
                                        .selectable(false),
                                    );
                                }
                            }
                            ui.add_space(4.0);
                            if ui
                                .add_sized([64.0, 22.0], egui::Button::new("复制链接"))
                                .clicked()
                            {
                                copy_clicked = true;
                            }
                            if is_host {
                                ui.add_space(4.0);
                                if self.editing_room_pw {
                                    ui.add_sized(
                                        [82.0, 22.0],
                                        egui::TextEdit::singleline(&mut self.edit_room_pw_input)
                                            .hint_text("留空去密码")
                                            .vertical_align(egui::Align::Center),
                                    );
                                    if ui
                                        .add_sized([38.0, 22.0], egui::Button::new("确定"))
                                        .clicked()
                                    {
                                        let trimmed = self.edit_room_pw_input.trim().to_string();
                                        save_room_pw = Some(if trimmed.is_empty() {
                                            None
                                        } else {
                                            Some(trimmed)
                                        });
                                        self.editing_room_pw = false;
                                    }
                                    if ui
                                        .add_sized([38.0, 22.0], egui::Button::new("取消"))
                                        .clicked()
                                    {
                                        self.editing_room_pw = false;
                                    }
                                } else if ui
                                    .add_sized([50.0, 22.0], egui::Button::new("改密码"))
                                    .clicked()
                                {
                                    self.edit_room_pw_input = room_pw.clone().unwrap_or_default();
                                    self.editing_room_pw = true;
                                }
                            }
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    ui.add_sized(
                                        [0.0, 22.0],
                                        egui::Label::new(
                                            egui::RichText::new(format!("本机 {my_ip}"))
                                                .size(12.0)
                                                .monospace()
                                                .color(egui::Color32::from_rgb(82, 82, 91)),
                                        )
                                        .selectable(false),
                                    );
                                },
                            );
                        },
                    );
                });
        } else {
            egui::TopBottomPanel::top("direct_info_bar")
                .resizable(false)
                .show_separator_line(false)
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
                                    egui::Button::new("复制我的链接")
                                        .min_size(egui::vec2(96.0, 24.0)),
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

                    ui.add_space(6.0);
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

        // Bottom tools bar: Local Speedtest link + Log Export
        let testing = self.speedtesting_peer.is_some();
        egui::TopBottomPanel::bottom("room_tools_bar")
            .exact_height(34.0)
            .show_separator_line(false)
            .frame(
                egui::Frame::NONE
                    .fill(egui::Color32::from_rgb(250, 250, 250))
                    .inner_margin(egui::Margin::symmetric(10, 4)),
            )
            .show(ctx, |ui| {
                ui.horizontal_centered(|ui| {
                    let vlan_on = self.vlan.is_some();
                    let vlan_busy = self.vlan_connecting;
                    let vlan_label = if vlan_busy {
                        "连接中…"
                    } else if vlan_on {
                        "退出局域网服务"
                    } else {
                        "加入局域网服务"
                    };
                    if ui
                        .add_enabled(!vlan_busy, egui::Button::new(vlan_label).small())
                        .on_hover_text("开启/关闭本机 WinTun 虚拟网卡（10.88.0.x/24，需管理员权限）")
                        .clicked()
                    {
                        self.toggle_vlan(ctx);
                    }
                    let voice_on = self.voice.is_some();
                    if ui
                        .add(
                            egui::Button::new(
                                egui::RichText::new(if voice_on {
                                    "退出语音"
                                } else {
                                    "加入语音"
                                })
                                .color(if voice_on {
                                    egui::Color32::from_rgb(22, 163, 74)
                                } else {
                                    egui::Color32::from_rgb(24, 24, 27)
                                }),
                            )
                            .small(),
                        )
                        .on_hover_text("加入/退出低延迟 P2P 实时语音（内置 RNNoise 降噪与回声消除）")
                        .clicked()
                    {
                        self.toggle_voice();
                    }
                    let share_on = self.remote_host.is_some();
                    if ui
                        .add(
                            egui::Button::new(if share_on {
                                "停止共享"
                            } else {
                                "共享桌面"
                            })
                            .small(),
                        )
                        .on_hover_text("共享本机桌面供房间成员查看（默认只读，不会自动弹窗）")
                        .clicked()
                    {
                        self.toggle_remote_share();
                    }
                    let allow_on = self.remote_allow_control;
                    if ui
                        .add(
                            egui::Button::new(
                                egui::RichText::new(if allow_on {
                                    "允许控制：开"
                                } else {
                                    "允许控制：关"
                                })
                                .color(if allow_on {
                                    egui::Color32::from_rgb(22, 163, 74)
                                } else {
                                    egui::Color32::from_rgb(82, 82, 91)
                                }),
                            )
                            .small(),
                        )
                        .on_hover_text(if allow_on {
                            "已开启：第一个请求控制的成员将自动获得独占控制权限"
                        } else {
                            "默认关闭：成员请求控制时需你手动点同意，且仅允许一人控制"
                        })
                        .clicked()
                    {
                        self.toggle_remote_allow_control();
                    }
                    if ui
                        .add(egui::Button::new("本地测速 ↗").small())
                        .on_hover_text("在浏览器打开 test.ustc.edu.cn 测量本机公网宽带")
                        .clicked()
                    {
                        ctx.open_url(egui::OpenUrl::new_tab("https://test.ustc.edu.cn"));
                    }
                    if ui
                        .add(egui::Button::new("提取日志").small())
                        .on_hover_text("复制当前会话错误与网络诊断日志到剪贴板（关闭时自动清空）")
                        .clicked()
                    {
                        export_logs_clicked = true;
                    }
                });
            });

        self.render_status_bar(ctx);

        // Docked bottom Voice Control Bar (sits cleanly right above the status bar when joined voice)
        if self.voice.is_some() {
            let mut settings_changed = false;
            let self_lvl = self.voice.as_ref().map(|v| v.self_level()).unwrap_or(0.0);
            let self_spk = self
                .voice
                .as_ref()
                .map(|v| v.is_self_speaking())
                .unwrap_or(false);
            egui::TopBottomPanel::bottom("room_voice_bar")
                .show_separator_line(false)
                .frame(
                    egui::Frame::NONE
                        .fill(egui::Color32::from_rgb(245, 247, 250))
                        .stroke(egui::Stroke::new(
                            1.0_f32,
                            egui::Color32::from_rgb(228, 228, 231),
                        ))
                        .inner_margin(egui::Margin::symmetric(12, 6)),
                )
                .show(ctx, |ui| {
                    ui.spacing_mut().slider_width = 76.0;
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing.x = 8.0;
                        let mute_lbl = if self.voice_settings.mic_muted {
                            "已闭麦"
                        } else if self_spk {
                            "讲话中"
                        } else {
                            "开麦中"
                        };
                        if ui
                            .add(
                                egui::Button::new(
                                    egui::RichText::new(mute_lbl).size(11.5).color(
                                        if self.voice_settings.mic_muted {
                                            egui::Color32::from_rgb(220, 38, 38)
                                        } else if self_spk {
                                            egui::Color32::from_rgb(22, 163, 74)
                                        } else {
                                            egui::Color32::from_rgb(24, 24, 27)
                                        },
                                    ),
                                )
                                .small(),
                            )
                            .clicked()
                        {
                            self.voice_settings.mic_muted = !self.voice_settings.mic_muted;
                            settings_changed = true;
                        }

                        // Live mini mic level meter
                        let (bar_rect, _) =
                            ui.allocate_exact_size(egui::vec2(26.0, 6.0), egui::Sense::hover());
                        let p = ui.painter();
                        p.rect_filled(
                            bar_rect,
                            egui::CornerRadius::same(2),
                            egui::Color32::from_rgb(220, 224, 228),
                        );
                        let fill_w =
                            (bar_rect.width() * (self_lvl * 3.5).clamp(0.0, 1.0)).max(0.0);
                        if fill_w > 0.5 {
                            let r = egui::Rect::from_min_size(
                                bar_rect.min,
                                egui::vec2(fill_w, bar_rect.height()),
                            );
                            p.rect_filled(
                                r,
                                egui::CornerRadius::same(2),
                                egui::Color32::from_rgb(22, 163, 74),
                            );
                        }

                        ui.label(egui::RichText::new("麦克风").size(11.5));
                        let mut mic_pct =
                            (self.voice_settings.mic_volume * 100.0).round() as u32;
                        if ui
                            .add(
                                egui::DragValue::new(&mut mic_pct)
                                    .range(0..=200)
                                    .speed(1)
                                    .suffix("%"),
                            )
                            .on_hover_text("左右拖动调节，单击可直接输入数字 (0%~200%)")
                            .changed()
                        {
                            self.voice_settings.mic_volume = (mic_pct as f32) / 100.0;
                            settings_changed = true;
                        }

                        ui.label(egui::RichText::new("总音量").size(11.5));
                        let mut out_pct =
                            (self.voice_settings.master_volume * 100.0).round() as u32;
                        if ui
                            .add(
                                egui::DragValue::new(&mut out_pct)
                                    .range(0..=200)
                                    .speed(1)
                                    .suffix("%"),
                            )
                            .on_hover_text("左右拖动调节，单击可直接输入数字 (0%~200%)")
                            .changed()
                        {
                            self.voice_settings.master_volume = (out_pct as f32) / 100.0;
                            settings_changed = true;
                        }

                        if ui
                            .checkbox(&mut self.voice_settings.enable_denoise, "智能降噪")
                            .on_hover_text("RNNoise 神经网络实时降噪（抑制键盘声/风扇声/环境底噪）")
                            .changed()
                        {
                            settings_changed = true;
                        }
                        if ui
                            .checkbox(&mut self.voice_settings.enable_aec, "回声消除")
                            .on_hover_text("NLMS 自适应声学回声消除（外放防重音回声）")
                            .changed()
                        {
                            settings_changed = true;
                        }
                    });
                });
            if settings_changed {
                if let Some(v) = &self.voice {
                    v.update_settings(self.voice_settings.clone());
                }
            }
            ctx.request_repaint_after(std::time::Duration::from_millis(80));
        }

        // Tabbed room panel: [在线成员（N）]  [聊天室]
        egui::CentralPanel::default()
            .frame(
                egui::Frame::NONE
                    .fill(egui::Color32::WHITE)
                    .inner_margin(egui::Margin::symmetric(10, 10)),
            )
            .show(ctx, |ui| {
                // Host remote-control status & approval banner (when sharing)
                if let Some(host) = &mut self.remote_host {
                    let pending = host.pending_request.clone();
                    let controller = host.controller.clone();
                    let vcount = host.viewer_count;
                    if pending.is_some() || controller.is_some() || vcount > 0 {
                        let mut approve_id: Option<String> = None;
                        let mut deny_id: Option<String> = None;
                        let mut revoke = false;
                        egui::Frame::NONE
                            .fill(egui::Color32::from_rgb(244, 244, 245))
                            .corner_radius(egui::CornerRadius::same(4))
                            .inner_margin(egui::Margin::symmetric(8, 5))
                            .show(ui, |ui| {
                                ui.horizontal_wrapped(|ui| {
                                    ui.label(
                                        egui::RichText::new(format!("共享中 · {vcount} 人查看"))
                                            .size(11.5)
                                            .strong()
                                            .color(egui::Color32::from_rgb(22, 163, 74)),
                                    );
                                    if let Some((_, ref cname)) = controller {
                                        ui.label(
                                            egui::RichText::new(format!("控制者：{cname}"))
                                                .size(11.5)
                                                .color(egui::Color32::from_rgb(217, 119, 6)),
                                        );
                                        if ui.add(egui::Button::new("收回控制").small()).clicked() {
                                            revoke = true;
                                        }
                                    }
                                    if let Some((ref pid, ref pname)) = pending {
                                        ui.label(
                                            egui::RichText::new(format!("{pname} 请求控制"))
                                                .size(11.5)
                                                .strong(),
                                        );
                                        if ui.add(egui::Button::new("同意").small()).clicked() {
                                            approve_id = Some(pid.clone());
                                        }
                                        if ui.add(egui::Button::new("拒绝").small()).clicked() {
                                            deny_id = Some(pid.clone());
                                        }
                                    }
                                });
                            });
                        if let Some(pid) = approve_id {
                            host.approve_control(pid);
                        }
                        if let Some(pid) = deny_id {
                            host.deny_control(pid);
                        }
                        if revoke {
                            host.revoke_control();
                        }
                        ui.add_space(6.0);
                    }
                }

                // Sleek tab strip (viewer controls live inside the popped-out DX11 viewer window's top menu bar)
                ui.allocate_ui_with_layout(
                    egui::vec2(ui.available_width(), 26.0),
                    egui::Layout::left_to_right(egui::Align::Center),
                    |ui| {
                        let members_label = format!("在线成员（{}）", all_members.len());
                        let m_active = self.room_tab == RoomTab::Members;
                        let m_btn = egui::Button::new(
                            egui::RichText::new(members_label)
                                .size(12.0)
                                .strong()
                                .color(if m_active {
                                    egui::Color32::WHITE
                                } else {
                                    egui::Color32::from_rgb(63, 63, 70)
                                }),
                        )
                        .fill(if m_active {
                            egui::Color32::from_rgb(37, 99, 235)
                        } else {
                            egui::Color32::from_rgb(244, 244, 245)
                        })
                        .corner_radius(egui::CornerRadius::same(4))
                        .min_size(egui::vec2(96.0, 26.0));
                        if ui.add(m_btn).clicked() {
                            self.room_tab = RoomTab::Members;
                        }

                        let chat_label = if self.unread_chat > 0 {
                            format!("聊天室（{}）", self.unread_chat)
                        } else {
                            "聊天室".to_string()
                        };
                        let c_active = self.room_tab == RoomTab::Chat;
                        let c_btn = egui::Button::new(
                            egui::RichText::new(chat_label)
                                .size(12.0)
                                .strong()
                                .color(if c_active {
                                    egui::Color32::WHITE
                                } else if self.unread_chat > 0 {
                                    egui::Color32::from_rgb(22, 163, 74)
                                } else {
                                    egui::Color32::from_rgb(63, 63, 70)
                                }),
                        )
                        .fill(if c_active {
                            egui::Color32::from_rgb(37, 99, 235)
                        } else {
                            egui::Color32::from_rgb(244, 244, 245)
                        })
                        .corner_radius(egui::CornerRadius::same(4))
                        .min_size(egui::vec2(78.0, 26.0));
                        if ui.add(c_btn).clicked() {
                            self.room_tab = RoomTab::Chat;
                            self.unread_chat = 0;
                        }

                        let peer_log_cnt = self
                            .active_room
                            .as_ref()
                            .map(|r| r.peer_logs.len() + 1)
                            .unwrap_or(1);
                        let l_active = self.room_tab == RoomTab::Logs;
                        let l_btn = egui::Button::new(
                            egui::RichText::new(format!("日志（{peer_log_cnt}）"))
                                .size(12.0)
                                .strong()
                                .color(if l_active {
                                    egui::Color32::WHITE
                                } else {
                                    egui::Color32::from_rgb(63, 63, 70)
                                }),
                        )
                        .fill(if l_active {
                            egui::Color32::from_rgb(37, 99, 235)
                        } else {
                            egui::Color32::from_rgb(244, 244, 245)
                        })
                        .corner_radius(egui::CornerRadius::same(4))
                        .min_size(egui::vec2(76.0, 26.0));
                        if ui.add(l_btn).clicked() {
                            self.room_tab = RoomTab::Logs;
                        }

                        if self.room_tab == RoomTab::Logs {
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    if ui
                                        .add_sized([68.0, 22.0], egui::Button::new("复制全部"))
                                        .on_hover_text("复制本机与所有共享成员的完整 IP、路由及诊断日志")
                                        .clicked()
                                    {
                                        export_logs_clicked = true;
                                    }
                                    ui.add_space(4.0);
                                    let share_on = self.config.share_logs;
                                    let share_lbl = if share_on { "共享：开" } else { "共享：关" };
                                    let share_btn = egui::Button::new(
                                        egui::RichText::new(share_lbl).size(11.5).color(if share_on {
                                            egui::Color32::from_rgb(22, 163, 74)
                                        } else {
                                            egui::Color32::from_rgb(113, 113, 122)
                                        }),
                                    );
                                    if ui
                                        .add_sized([64.0, 22.0], share_btn)
                                        .on_hover_text("默认开启：加密共享本机 IP、网络拓扑与运行日志给房间成员")
                                        .clicked()
                                    {
                                        self.config.share_logs = !share_on;
                                        self.config.save();
                                    }
                                },
                            );
                        }

                        if self.room_tab == RoomTab::Chat {
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    if ui
                                        .add_sized([26.0, 22.0], egui::Button::new("A+"))
                                        .on_hover_text("增大聊天字体")
                                        .clicked()
                                    {
                                        self.config.chat_font_size =
                                            (self.config.chat_font_size + 1.0).min(24.0);
                                        self.config.save();
                                    }
                                    ui.label(
                                        egui::RichText::new(format!(
                                            "{:.0}",
                                            self.config.chat_font_size
                                        ))
                                        .size(11.5)
                                        .monospace()
                                        .color(egui::Color32::from_rgb(82, 82, 91)),
                                    );
                                    if ui
                                        .add_sized([26.0, 22.0], egui::Button::new("A-"))
                                        .on_hover_text("减小聊天字体")
                                        .clicked()
                                    {
                                        self.config.chat_font_size =
                                            (self.config.chat_font_size - 1.0).max(12.0);
                                        self.config.save();
                                    }
                                    ui.add_space(6.0);
                                    let dnd_on = self.config.chat_dnd;
                                    let dnd_label = if dnd_on { "免打扰：开" } else { "免打扰" };
                                    let dnd_btn = egui::Button::new(
                                        egui::RichText::new(dnd_label).size(11.5).color(if dnd_on {
                                            egui::Color32::from_rgb(217, 119, 6)
                                        } else {
                                            egui::Color32::from_rgb(63, 63, 70)
                                        }),
                                    );
                                    if ui
                                        .add_sized([if dnd_on { 68.0 } else { 48.0 }, 22.0], dnd_btn)
                                        .on_hover_text(if dnd_on {
                                            "聊天室免打扰已开启：后台收到新消息不弹出 Windows 通知（点击关闭）"
                                        } else {
                                            "开启后，后台收到聊天消息不再弹出 Windows 通知"
                                        })
                                        .clicked()
                                    {
                                        self.config.chat_dnd = !self.config.chat_dnd;
                                        self.config.save();
                                        self.set_status(
                                            if self.config.chat_dnd {
                                                "已开启聊天室免打扰"
                                            } else {
                                                "已关闭聊天室免打扰"
                                            },
                                            false,
                                        );
                                    }
                                    ui.add_space(4.0);
                                    if ui
                                        .add_sized([40.0, 22.0], egui::Button::new("清屏"))
                                        .on_hover_text("清空自己看到的聊天记录")
                                        .clicked()
                                    {
                                        clear_chat_clicked = true;
                                    }
                                },
                            );
                        }
                    },
                );
                ui.add_space(8.0);

                if self.room_tab == RoomTab::Members {
                    // Dynamically compute right-side column widths so long NAT/link/IP strings never clip
                    // and headers stay strictly aligned with every member row.
                    let mut col_nat_w = COL_NAT_W;
                    let mut col_link_w = COL_LINK_W;
                    let mut col_vip_w = COL_VIP_W;
                    for (peer, is_me) in &all_members {
                        let pid = &peer.identity.peer_id;
                        let pstat = status_snapshot.get(pid);
                        let vip = peer.identity.virtual_ip.as_deref().unwrap_or("—");
                        col_vip_w = col_vip_w.max((vip.len() as f32 * 7.2 + 8.0).min(115.0));
                        let has_v6 = if *is_me {
                            has_local_v6
                        } else {
                            peer.network.has_ipv6
                        };
                        if has_v6 {
                            col_nat_w = col_nat_w.max(122.0);
                        }
                        if let Some(s) = pstat {
                            if let Some(ms) = s.rtt_ms {
                                if ms >= 100 {
                                    col_link_w = col_link_w.max(98.0);
                                }
                            }
                        }
                    }

                    // Fixed aligned column headers
                    egui::Frame::NONE
                        .fill(egui::Color32::TRANSPARENT)
                        .inner_margin(egui::Margin::symmetric(10, 2))
                        .show(ui, |ui| {
                            ui.allocate_ui_with_layout(
                                egui::vec2(ui.available_width(), 16.0),
                                egui::Layout::left_to_right(egui::Align::Center),
                                |ui| {
                                    let muted = egui::Color32::from_rgb(113, 113, 122);
                                    ui.label(egui::RichText::new("成员").size(11.0).color(muted));
                                    ui.with_layout(
                                        egui::Layout::right_to_left(egui::Align::Center),
                                        |ui| {
                                            ui.add_sized(
                                                [col_link_w, 16.0],
                                                egui::Label::new(
                                                    egui::RichText::new("连接方式")
                                                        .size(11.0)
                                                        .color(muted),
                                                ),
                                            );
                                            ui.add_sized(
                                                [col_nat_w, 16.0],
                                                egui::Label::new(
                                                    egui::RichText::new("NAT")
                                                        .size(11.0)
                                                        .color(muted),
                                                ),
                                            );
                                            ui.add_sized(
                                                [COL_VLAN_W, 16.0],
                                                egui::Label::new(
                                                    egui::RichText::new("组网")
                                                        .size(11.0)
                                                        .color(muted),
                                                ),
                                            );
                                            ui.add_sized(
                                                [COL_REMOTE_W, 16.0],
                                                egui::Label::new(
                                                    egui::RichText::new("桌面")
                                                        .size(11.0)
                                                        .color(muted),
                                                ),
                                            );
                                            ui.add_sized(
                                                [COL_VOICE_W, 16.0],
                                                egui::Label::new(
                                                    egui::RichText::new("语音")
                                                        .size(11.0)
                                                        .color(muted),
                                                ),
                                            );
                                            ui.add_sized(
                                                [col_vip_w, 16.0],
                                                egui::Label::new(
                                                    egui::RichText::new("虚拟 IP")
                                                        .size(11.0)
                                                        .color(muted),
                                                ),
                                            );
                                        },
                                    );
                                },
                            );
                        });
                    ui.add_space(2.0);

                    egui::ScrollArea::vertical()
                        .id_salt("member_scroll")
                        .show(ui, |ui| {
                            for (peer, is_me) in &all_members {
                                let pid = &peer.identity.peer_id;
                                let is_peer_host = pid == &host_id;
                                let is_relay = relay_id.as_deref() == Some(pid.as_str());
                                let vip = peer.identity.virtual_ip.as_deref().unwrap_or("—");
                                let pstat = status_snapshot.get(pid);
                                let last_test = speedtest_snapshot.get(pid);
                                let is_alive = *is_me
                                    || pstat
                                        .map(|s| s.mode != LinkMode::Probing)
                                        .unwrap_or(false);

                                let (nat_label, nat_color) = if *is_me {
                                    let label = if has_local_v6 {
                                        format!("{} · v6", local_nat.label_zh())
                                    } else {
                                        local_nat.label_zh().to_string()
                                    };
                                    let color = match (local_nat, has_local_v6) {
                                        (_, true) | (NatKind::Cone, false) => {
                                            egui::Color32::from_rgb(15, 118, 110)
                                        }
                                        (NatKind::Symmetric, false) => {
                                            egui::Color32::from_rgb(217, 119, 6)
                                        }
                                        (NatKind::Unknown, false) => egui::Color32::GRAY,
                                    };
                                    (label, color)
                                } else {
                                    let (base, is_cone, is_sym) =
                                        match peer.network.nat_type.as_str() {
                                            "full_cone" | "cone" => ("锥形 NAT", true, false),
                                            "symmetric" => ("对称型 NAT", false, true),
                                            _ => ("未知", false, false),
                                        };
                                    let label = if peer.network.has_ipv6 {
                                        format!("{base} · v6")
                                    } else {
                                        base.to_string()
                                    };
                                    let color = if peer.network.has_ipv6 || is_cone {
                                        egui::Color32::from_rgb(15, 118, 110)
                                    } else if is_sym {
                                        egui::Color32::from_rgb(217, 119, 6)
                                    } else {
                                        egui::Color32::GRAY
                                    };
                                    (label, color)
                                };

                                let (link_label, link_color) = if *is_me {
                                    ("本机".to_string(), egui::Color32::from_rgb(82, 82, 91))
                                } else if let Some(s) = pstat {
                                    match (&s.mode, s.rtt_ms) {
                                        (LinkMode::Direct { channel }, Some(ms)) => {
                                            let color = if ms < 30 {
                                                egui::Color32::from_rgb(22, 163, 74)
                                            } else if ms < 80 {
                                                egui::Color32::from_rgb(217, 119, 6)
                                            } else {
                                                egui::Color32::from_rgb(220, 38, 38)
                                            };
                                            (format!("{} {ms} ms", channel.label_zh()), color)
                                        }
                                        (LinkMode::Relay { .. }, Some(ms)) => (
                                            format!("中继 {ms} ms"),
                                            egui::Color32::from_rgb(15, 118, 110),
                                        ),
                                        (LinkMode::Relay { .. }, None) => (
                                            "中继已连".to_string(),
                                            egui::Color32::from_rgb(15, 118, 110),
                                        ),
                                        _ => (
                                            "探测中…".to_string(),
                                            egui::Color32::from_rgb(217, 119, 6),
                                        ),
                                    }
                                } else {
                                    (
                                        "探测中…".to_string(),
                                        egui::Color32::from_rgb(217, 119, 6),
                                    )
                                };

                                let row_tip = Self::format_peer_tooltip(
                                    peer,
                                    *is_me,
                                    is_peer_host,
                                    local_nat,
                                    has_local_v6,
                                    pstat,
                                    last_test,
                                );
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
                                                ui.painter()
                                                    .circle_filled(rect.center(), 3.5, dot_color);

                                                ui.label(
                                                    egui::RichText::new(
                                                        &peer.identity.display_name,
                                                    )
                                                    .strong()
                                                    .size(12.5),
                                                );
                                                if *is_me {
                                                    let (r, resp) = ui.allocate_exact_size(
                                                        egui::vec2(15.0, 14.0),
                                                        egui::Sense::hover(),
                                                    );
                                                    let p = ui.painter();
                                                    p.rect_filled(
                                                        r,
                                                        egui::CornerRadius::same(3),
                                                        egui::Color32::from_rgb(228, 228, 231),
                                                    );
                                                    p.text(
                                                        r.center(),
                                                        egui::Align2::CENTER_CENTER,
                                                        "我",
                                                        egui::FontId::proportional(9.5),
                                                        egui::Color32::from_rgb(82, 82, 91),
                                                    );
                                                    resp.on_hover_text("本机");
                                                }
                                                if is_peer_host {
                                                    // Crisp golden crown icon (replaces "[房主]" text)
                                                    let (r, resp) = ui.allocate_exact_size(
                                                        egui::vec2(14.0, 12.0),
                                                        egui::Sense::hover(),
                                                    );
                                                    let p = ui.painter();
                                                    let gold = egui::Color32::from_rgb(217, 119, 6);
                                                    let pts = vec![
                                                        egui::pos2(r.left() + 1.5, r.bottom() - 2.0),
                                                        egui::pos2(r.left() + 1.0, r.top() + 3.0),
                                                        egui::pos2(r.left() + 4.5, r.center().y + 1.0),
                                                        egui::pos2(r.center().x, r.top() + 1.5),
                                                        egui::pos2(r.right() - 4.5, r.center().y + 1.0),
                                                        egui::pos2(r.right() - 1.0, r.top() + 3.0),
                                                        egui::pos2(r.right() - 1.5, r.bottom() - 2.0),
                                                    ];
                                                    p.add(egui::Shape::convex_polygon(
                                                        pts,
                                                        gold,
                                                        egui::Stroke::NONE,
                                                    ));
                                                    resp.on_hover_text("房主");
                                                }
                                                if is_relay {
                                                    // Crisp teal relay-node icon (replaces "[中继]" text)
                                                    let (r, resp) = ui.allocate_exact_size(
                                                        egui::vec2(14.0, 12.0),
                                                        egui::Sense::hover(),
                                                    );
                                                    let p = ui.painter();
                                                    let teal = egui::Color32::from_rgb(15, 118, 110);
                                                    let stroke = egui::Stroke::new(1.5_f32, teal);
                                                    let c = r.center();
                                                    p.circle_filled(
                                                        egui::pos2(r.left() + 2.5, c.y),
                                                        2.0,
                                                        teal,
                                                    );
                                                    p.circle_filled(
                                                        egui::pos2(r.right() - 2.5, c.y),
                                                        2.0,
                                                        teal,
                                                    );
                                                    p.line_segment(
                                                        [
                                                            egui::pos2(r.left() + 4.0, c.y - 2.2),
                                                            egui::pos2(r.right() - 4.0, c.y - 2.2),
                                                        ],
                                                        stroke,
                                                    );
                                                    p.line_segment(
                                                        [
                                                            egui::pos2(r.left() + 4.0, c.y + 2.2),
                                                            egui::pos2(r.right() - 4.0, c.y + 2.2),
                                                        ],
                                                        stroke,
                                                    );
                                                    resp.on_hover_text(if relay_manual {
                                                        "中继节点（手动指定）"
                                                    } else {
                                                        "自动中继节点"
                                                    });
                                                }

                                                ui.with_layout(
                                                    egui::Layout::right_to_left(
                                                        egui::Align::Center,
                                                    ),
                                                    |ui| {
                                                        ui.add_sized(
                                                            [col_link_w, 20.0],
                                                            egui::Label::new(
                                                                egui::RichText::new(&link_label)
                                                                    .size(11.5)
                                                                    .monospace()
                                                                    .color(link_color),
                                                            ),
                                                        );
                                                        ui.add_sized(
                                                            [col_nat_w, 20.0],
                                                            egui::Label::new(
                                                                egui::RichText::new(&nat_label)
                                                                    .size(11.5)
                                                                    .monospace()
                                                                    .color(nat_color),
                                                            ),
                                                        );
                                                        let (vlan_text, vlan_color) = if *is_me {
                                                            if self.vlan_connecting {
                                                                (
                                                                    "连接中",
                                                                    egui::Color32::from_rgb(
                                                                        217, 119, 6,
                                                                    ),
                                                                )
                                                            } else if self.vlan.is_some() {
                                                                (
                                                                    "已加入",
                                                                    egui::Color32::from_rgb(
                                                                        22, 163, 74,
                                                                    ),
                                                                )
                                                            } else {
                                                                (
                                                                    "未加入",
                                                                    egui::Color32::from_rgb(
                                                                        161, 161, 170,
                                                                    ),
                                                                )
                                                            }
                                                        } else if pstat
                                                            .map(|s| s.vlan_joined)
                                                            .unwrap_or(false)
                                                        {
                                                            (
                                                                "已加入",
                                                                egui::Color32::from_rgb(
                                                                    22, 163, 74,
                                                                ),
                                                            )
                                                        } else {
                                                            (
                                                                "未加入",
                                                                egui::Color32::from_rgb(
                                                                    161, 161, 170,
                                                                ),
                                                            )
                                                        };
                                                        ui.add_sized(
                                                            [COL_VLAN_W, 20.0],
                                                            egui::Label::new(
                                                                egui::RichText::new(vlan_text)
                                                                    .size(11.0)
                                                                    .color(vlan_color),
                                                            ),
                                                        );
                                                        let peer_sharing = if *is_me {
                                                            self.remote_host.is_some()
                                                        } else {
                                                            pstat
                                                                .map(|s| s.remote_sharing)
                                                                .unwrap_or(false)
                                                        };
                                                        ui.add_sized(
                                                            [COL_REMOTE_W, 20.0],
                                                            egui::Label::new(
                                                                egui::RichText::new(
                                                                    if peer_sharing {
                                                                        "共享中"
                                                                    } else {
                                                                        "未共享"
                                                                    },
                                                                )
                                                                .size(11.0)
                                                                .color(if peer_sharing {
                                                                    egui::Color32::from_rgb(
                                                                        22, 163, 74,
                                                                    )
                                                                } else {
                                                                    egui::Color32::from_rgb(
                                                                        161, 161, 170,
                                                                    )
                                                                }),
                                                            ),
                                                        );
                                                        let (voice_txt, voice_col) = if *is_me {
                                                            if let Some(v) = &self.voice {
                                                                if self.voice_settings.mic_muted {
                                                                    (
                                                                        "已闭麦",
                                                                        egui::Color32::from_rgb(
                                                                            217, 119, 6,
                                                                        ),
                                                                    )
                                                                } else if v.is_self_speaking() {
                                                                    (
                                                                        "讲话中",
                                                                        egui::Color32::from_rgb(
                                                                            22, 163, 74,
                                                                        ),
                                                                    )
                                                                } else {
                                                                    (
                                                                        "已加入",
                                                                        egui::Color32::from_rgb(
                                                                            15, 118, 110,
                                                                        ),
                                                                    )
                                                                }
                                                            } else {
                                                                (
                                                                    "未加入",
                                                                    egui::Color32::from_rgb(
                                                                        161, 161, 170,
                                                                    ),
                                                                )
                                                            }
                                                        } else {
                                                            let p_speaking = self
                                                                .voice
                                                                .as_ref()
                                                                .map(|v| v.is_peer_speaking(pid))
                                                                .unwrap_or(false);
                                                            let p_joined = pstat
                                                                .map(|s| s.voice_joined)
                                                                .unwrap_or(false);
                                                            if p_speaking {
                                                                (
                                                                    "讲话中",
                                                                    egui::Color32::from_rgb(
                                                                        22, 163, 74,
                                                                    ),
                                                                )
                                                            } else if p_joined {
                                                                (
                                                                    "已加入",
                                                                    egui::Color32::from_rgb(
                                                                        15, 118, 110,
                                                                    ),
                                                                )
                                                            } else {
                                                                (
                                                                    "未加入",
                                                                    egui::Color32::from_rgb(
                                                                        161, 161, 170,
                                                                    ),
                                                                )
                                                            }
                                                        };
                                                        ui.add_sized(
                                                            [COL_VOICE_W, 20.0],
                                                            egui::Label::new(
                                                                egui::RichText::new(voice_txt)
                                                                    .size(11.0)
                                                                    .color(voice_col),
                                                            ),
                                                        );
                                                        ui.add_sized(
                                                            [col_vip_w, 20.0],
                                                            egui::Label::new(
                                                                egui::RichText::new(vip)
                                                                    .size(11.5)
                                                                    .monospace()
                                                                    .color(
                                                                        egui::Color32::from_rgb(
                                                                            82, 82, 91,
                                                                        ),
                                                                    ),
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
                                    let peer_sharing_menu =
                                        pstat.map(|s| s.remote_sharing).unwrap_or(false);
                                    row_resp.context_menu(|ui| {
                                        // Clean, compact per-peer voice slider (no redundant text number above)
                                        let cur_vol = self
                                            .peer_voice_volumes
                                            .get(pid)
                                            .copied()
                                            .unwrap_or(1.0);
                                        let mut pct = (cur_vol * 100.0).round() as u32;
                                        ui.horizontal(|ui| {
                                            ui.label(egui::RichText::new("音量").size(11.5));
                                            if ui
                                                .add(
                                                    egui::DragValue::new(&mut pct)
                                                        .range(0..=200)
                                                        .speed(1)
                                                        .suffix("%"),
                                                )
                                                .on_hover_text("左右拖动调节，单击可直接输入数字 (0%~200%)")
                                                .changed()
                                            {
                                                let nv = (pct as f32) / 100.0;
                                                self.peer_voice_volumes.insert(pid.clone(), nv);
                                                if let Some(v) = &self.voice {
                                                    v.set_peer_volume(pid, nv);
                                                }
                                            }
                                        });
                                        if ui
                                            .button(if cur_vol <= 0.001 {
                                                "恢复此人声音"
                                            } else {
                                                "静音此人"
                                            })
                                            .clicked()
                                        {
                                            let nv = if cur_vol <= 0.001 { 1.0 } else { 0.0 };
                                            self.peer_voice_volumes.insert(pid.clone(), nv);
                                            if let Some(v) = &self.voice {
                                                v.set_peer_volume(pid, nv);
                                            }
                                            ui.close_menu();
                                        }
                                        ui.separator();
                                        if peer_sharing_menu && ui.button("查看远程桌面").clicked()
                                        {
                                            watch_peer = Some((
                                                pid.clone(),
                                                peer.identity.display_name.clone(),
                                            ));
                                            ui.close_menu();
                                        }
                                        if ui
                                            .add_enabled(!testing, egui::Button::new("测试连接质量"))
                                            .clicked()
                                        {
                                            test_peer_id = Some(pid.clone());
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
                                            if ui.button("踢出房间").clicked() {
                                                kick_peer_id = Some(pid.clone());
                                                ui.close_menu();
                                            }
                                        }
                                    });
                                }
                                ui.add_space(4.0);
                            }
                        });
                } else if self.room_tab == RoomTab::Chat {
                    let chat_msgs: Vec<ChatMessage> = self
                        .active_room
                        .as_ref()
                        .map(|r| r.chat_messages.clone())
                        .unwrap_or_default();

                    let input_area_h = ROW_H + 8.0;
                    let scroll_h = (ui.available_height() - input_area_h).max(100.0);

                    let msg_font = self.config.chat_font_size.clamp(12.0, 24.0);

                    // Top: flat, bubble-free plain text conversation stream (timestamp shown on hover)
                    egui::ScrollArea::vertical()
                        .id_salt("chat_scroll")
                        .stick_to_bottom(true)
                        .auto_shrink([false, false])
                        .max_height(scroll_h)
                        .show(ui, |ui| {
                            if chat_msgs.is_empty() {
                                ui.add_space(4.0);
                                ui.label(
                                    egui::RichText::new("暂无消息")
                                        .size(msg_font)
                                        .color(egui::Color32::GRAY),
                                );
                            } else {
                                for m in &chat_msgs {
                                    let is_self = m.sender_id == my_id;
                                    let mut job = egui::text::LayoutJob::default();
                                    job.append(
                                        &format!("{}：", m.sender),
                                        0.0,
                                        egui::TextFormat {
                                            font_id: egui::FontId::proportional(msg_font),
                                            color: if is_self {
                                                egui::Color32::from_rgb(37, 99, 235)
                                            } else {
                                                egui::Color32::from_rgb(24, 24, 27)
                                            },
                                            valign: egui::Align::BOTTOM,
                                            ..Default::default()
                                        },
                                    );
                                    job.append(
                                        &m.text,
                                        0.0,
                                        egui::TextFormat {
                                            font_id: egui::FontId::proportional(msg_font),
                                            color: egui::Color32::from_rgb(39, 39, 42),
                                            valign: egui::Align::BOTTOM,
                                            ..Default::default()
                                        },
                                    );
                                    let msg_resp = ui
                                        .add(egui::Label::new(job).sense(egui::Sense::click()).wrap())
                                        .on_hover_text(format!("发送时间：{}（右键可删除）", m.time));
                                    msg_resp.context_menu(|ui| {
                                        if ui.button("删除此条").clicked() {
                                            delete_msg_id = Some(m.id.clone());
                                            ui.close_menu();
                                        }
                                    });
                                    ui.add_space(3.0);
                                }
                            }
                        });

                    // Pinned at the very bottom: flat single-line input + Send button
                    ui.add_space(6.0);
                    let gap = ui.spacing().item_spacing.x;
                    let total_w = ui.available_width();
                    ui.allocate_ui_with_layout(
                        egui::vec2(total_w, ROW_H),
                        egui::Layout::left_to_right(egui::Align::Center),
                        |ui| {
                            let input_w = (total_w - 56.0 - gap).max(80.0);
                            let was_composing = self.ime_composing;
                            let was_just_committed = self.ime_just_committed;

                            // Update persistent IME composition state across frames (Sogou/Windows IME fix)
                            let mut saw_commit = false;
                            ui.input(|i| {
                                for e in &i.events {
                                    if let egui::Event::Ime(ev) = e {
                                        match ev {
                                            egui::ImeEvent::Preedit(s) => {
                                                self.ime_composing = !s.is_empty();
                                            }
                                            egui::ImeEvent::Commit(_) => {
                                                self.ime_composing = false;
                                                saw_commit = true;
                                            }
                                            egui::ImeEvent::Disabled => {
                                                self.ime_composing = false;
                                            }
                                            egui::ImeEvent::Enabled => {}
                                        }
                                    }
                                }
                            });
                            self.ime_just_committed = saw_commit;

                            let enter_pressed = ui.input(|i| i.key_pressed(egui::Key::Enter));
                            let ime_busy = was_composing
                                || self.ime_composing
                                || was_just_committed
                                || saw_commit;

                            let resp = Self::fixed_input(
                                ui,
                                &mut self.chat_input,
                                input_w,
                                "输入文字消息，回车发送…",
                                false,
                            );

                            // If Sogou/IME committed or confirmed on Enter, KEEP focus so text is never lost!
                            if resp.lost_focus() && enter_pressed {
                                if ime_busy {
                                    resp.request_focus();
                                } else {
                                    send_chat_clicked = true;
                                    resp.request_focus();
                                }
                            } else if saw_commit && !resp.has_focus() {
                                resp.request_focus();
                            }

                            if ui.add_sized([56.0, ROW_H], egui::Button::new("发送")).clicked() {
                                send_chat_clicked = true;
                                resp.request_focus();
                            }
                        },
                    );
                } else {
                    // RoomTab::Logs — Live multi-member shared diagnostics & IP/route viewer
                    let peer_logs_snap: Vec<(String, PeerSharedLog)> = self
                        .active_room
                        .as_ref()
                        .map(|r| {
                            let mut v: Vec<(String, PeerSharedLog)> = r
                                .peer_logs
                                .iter()
                                .map(|(k, val)| (k.clone(), val.clone()))
                                .collect();
                            v.sort_by(|a, b| a.1.name.cmp(&b.1.name));
                            v
                        })
                        .unwrap_or_default();

                    let local_ips_str = self
                        .active_room
                        .as_ref()
                        .map(|r| {
                            r.self_peer
                                .candidates
                                .iter()
                                .map(|c| format!("[{}]{}", c.kind, c.addr))
                                .collect::<Vec<_>>()
                                .join(", ")
                        })
                        .unwrap_or_default();
                    let local_nat_str = self
                        .active_room
                        .as_ref()
                        .map(|r| r.local_nat.label_zh().to_string())
                        .unwrap_or_else(|| "未知".to_string());
                    let local_vip_str = self
                        .active_room
                        .as_ref()
                        .and_then(|r| r.self_peer.identity.virtual_ip.clone())
                        .unwrap_or_else(|| "—".to_string());

                    // Member selector chips
                    ui.horizontal_wrapped(|ui| {
                        let sel_all = self.log_filter_peer.is_none();
                        if ui.selectable_label(sel_all, "全部成员").clicked() {
                            self.log_filter_peer = None;
                        }
                        let sel_me = self.log_filter_peer.as_deref() == Some("__self__");
                        if ui
                            .selectable_label(sel_me, format!("本机 ({my_name})"))
                            .clicked()
                        {
                            self.log_filter_peer = Some("__self__".to_string());
                        }
                        for (pid, pl) in &peer_logs_snap {
                            let sel = self.log_filter_peer.as_deref() == Some(pid.as_str());
                            if ui.selectable_label(sel, &pl.name).clicked() {
                                self.log_filter_peer = Some(pid.clone());
                            }
                        }
                    });
                    ui.add_space(4.0);

                    // Selected member network/IP summary box
                    egui::Frame::NONE
                        .fill(egui::Color32::from_rgb(247, 247, 248))
                        .corner_radius(egui::CornerRadius::same(4))
                        .inner_margin(egui::Margin::symmetric(8, 6))
                        .show(ui, |ui| {
                            match self.log_filter_peer.as_deref() {
                                Some("__self__") => {
                                    ui.label(
                                        egui::RichText::new(format!(
                                            "本机 {my_name} · v{} · NAT：{local_nat_str} · 虚拟IP：{local_vip_str}",
                                            env!("CARGO_PKG_VERSION")
                                        ))
                                        .size(11.5)
                                        .strong(),
                                    );
                                    ui.label(
                                        egui::RichText::new(format!(
                                            "地址：{}",
                                            if local_ips_str.is_empty() { "探测中…" } else { &local_ips_str }
                                        ))
                                        .size(11.0)
                                        .monospace()
                                        .color(egui::Color32::from_rgb(82, 82, 91)),
                                    );
                                }
                                Some(pid) => {
                                    if let Some((_, pl)) = peer_logs_snap.iter().find(|(k, _)| k == pid) {
                                        let ips = if pl.local_ips.is_empty() {
                                            "—".to_string()
                                        } else {
                                            pl.local_ips.join(", ")
                                        };
                                        ui.label(
                                            egui::RichText::new(format!(
                                                "{} · v{} · NAT：{} · 虚拟IP：{} · 更新：{}",
                                                pl.name,
                                                pl.version,
                                                pl.nat,
                                                pl.virtual_ip.as_deref().unwrap_or("—"),
                                                pl.updated_at_hms
                                            ))
                                            .size(11.5)
                                            .strong(),
                                        );
                                        ui.label(
                                            egui::RichText::new(format!("地址：{ips}"))
                                                .size(11.0)
                                                .monospace()
                                                .color(egui::Color32::from_rgb(82, 82, 91)),
                                        );
                                        if !pl.peers_brief.is_empty() {
                                            ui.label(
                                                egui::RichText::new(pl.peers_brief.join("  |  "))
                                                    .size(10.5)
                                                    .monospace()
                                                    .color(egui::Color32::from_rgb(100, 116, 139)),
                                            );
                                        }
                                    }
                                }
                                None => {
                                    ui.label(
                                        egui::RichText::new(format!(
                                            "已同步 {} 位成员日志（含本机 IP/NAT/路由，同时写入本地 peers_session.log）",
                                            peer_logs_snap.len() + 1
                                        ))
                                        .size(11.5)
                                        .color(egui::Color32::from_rgb(82, 82, 91)),
                                    );
                                }
                            }
                        });
                    ui.add_space(6.0);

                    let scroll_h = ui.available_height().max(120.0);
                    egui::ScrollArea::vertical()
                        .id_salt("shared_logs_scroll")
                        .stick_to_bottom(true)
                        .auto_shrink([false, false])
                        .max_height(scroll_h)
                        .show(ui, |ui| {
                            let mut display_lines: Vec<(String, String)> = Vec::new();
                            match self.log_filter_peer.as_deref() {
                                Some("__self__") => {
                                    for l in logger::recent_lines(200) {
                                        display_lines.push((my_name.clone(), l));
                                    }
                                }
                                Some(pid) => {
                                    if let Some((_, pl)) = peer_logs_snap.iter().find(|(k, _)| k == pid) {
                                        for l in &pl.lines {
                                            display_lines.push((pl.name.clone(), l.clone()));
                                        }
                                    }
                                }
                                None => {
                                    for l in logger::recent_lines(80) {
                                        display_lines.push((my_name.clone(), l));
                                    }
                                    for (_, pl) in &peer_logs_snap {
                                        let len = pl.lines.len();
                                        for l in pl.lines.iter().skip(len.saturating_sub(80)) {
                                            display_lines.push((pl.name.clone(), l.clone()));
                                        }
                                    }
                                    display_lines.sort_by(|a, b| a.1.cmp(&b.1));
                                }
                            }

                            if display_lines.is_empty() {
                                ui.label(
                                    egui::RichText::new("暂无日志记录…")
                                        .size(12.0)
                                        .color(egui::Color32::from_rgb(161, 161, 170)),
                                );
                            } else {
                                let show_prefix = self.log_filter_peer.is_none();
                                for (who, line) in &display_lines {
                                    let color = if line.contains("[ERROR]") {
                                        egui::Color32::from_rgb(220, 38, 38)
                                    } else if line.contains("[WARN]") {
                                        egui::Color32::from_rgb(217, 119, 6)
                                    } else {
                                        egui::Color32::from_rgb(55, 65, 81)
                                    };
                                    let text = if show_prefix {
                                        format!("[{who}] {line}")
                                    } else {
                                        line.clone()
                                    };
                                    ui.label(
                                        egui::RichText::new(text)
                                            .size(11.0)
                                            .monospace()
                                            .color(color),
                                    );
                                }
                            }
                        });
                }
            });

        if copy_clicked {
            let link = direct::encode_room_link(&room_id, room_pw.as_deref());
            ctx.copy_text(link);
            self.set_status("已复制房间链接（含密码）", false);
        }
        if send_chat_clicked {
            let text = self.chat_input.trim().to_string();
            if !text.is_empty() {
                let msg = ChatMessage::new(my_id, my_name, text);
                if let Ok(json) = serde_json::to_string(&msg) {
                    if let Some(p2p) = &self.p2p {
                        let mut payload = Vec::with_capacity(4 + json.len());
                        payload.extend_from_slice(CHAT_MAGIC);
                        payload.extend_from_slice(json.as_bytes());
                        p2p.broadcast(TrafficClass::Realtime, payload);
                    }
                }
                if let Some(room) = &mut self.active_room {
                    room.chat_messages.push(msg);
                    if room.chat_messages.len() > 200 {
                        let drop_n = room.chat_messages.len() - 200;
                        room.chat_messages.drain(0..drop_n);
                    }
                }
                self.chat_input.clear();
            }
        }
        if copy_direct_clicked {
            ctx.copy_text(my_direct_link);
            self.set_status("已复制我的直连链接", false);
        }
        if add_direct_clicked {
            self.add_direct_peer_from_input();
        }
        if let Some(target) = test_peer_id {
            self.run_speedtest_for(target);
        }
        if export_logs_clicked {
            self.extract_logs(ctx);
        }
        if clear_chat_clicked {
            if let Some(room) = &mut self.active_room {
                room.chat_messages.clear();
            }
            self.set_status("已清空本地聊天记录", false);
        }
        if let Some(mid) = delete_msg_id {
            if let Some(room) = &mut self.active_room {
                room.chat_messages.retain(|m| m.id != mid);
            }
        }
        if let Some(new_pw) = save_room_pw {
            if let Some(room) = &mut self.active_room {
                room.room_password = new_pw.clone();
                room.summary.has_password = new_pw.is_some();
            }
            if let Some(handle) = &self.signal {
                let _ = handle.cmd_tx.send(SignalCmd::SetRoomPassword(new_pw));
            }
        }
        if let Some(target) = kick_peer_id {
            if let Some(handle) = &self.signal {
                let _ = handle.cmd_tx.send(SignalCmd::KickMember(target));
            }
        }
        if let Some(target) = set_relay_cmd {
            if let Some(handle) = &self.signal {
                let _ = handle.cmd_tx.send(SignalCmd::SetManualRelay(target));
            }
        }
        if let Some((pid, pname)) = watch_peer {
            self.start_remote_watch(pid, pname);
        }
        if leave_clicked {
            self.leave_room(ctx);
        }
    }

    fn render_settings(&mut self, ctx: &egui::Context) {
        self.render_top_bar(ctx, "设置", true, false);
        self.render_status_bar(ctx);

        let mut export_logs_clicked = false;
        let mut check_clicked = false;
        let mut install_clicked = false;

        egui::CentralPanel::default()
            .frame(
                egui::Frame::NONE
                    .fill(egui::Color32::WHITE)
                    .inner_margin(egui::Margin::symmetric(14, 14)),
            )
            .show(ctx, |ui| {
                let gap = ui.spacing().item_spacing.x;
                let card_pad = 12.0;
                let inner_w = (ui.available_width() - card_pad * 2.0).max(180.0);

                // Card 1: Signaling Server
                egui::Frame::NONE
                    .fill(egui::Color32::from_rgb(247, 247, 248))
                    .corner_radius(egui::CornerRadius::same(4))
                    .inner_margin(egui::Margin::symmetric(card_pad as i8, 12))
                    .show(ui, |ui| {
                        ui.label(
                            egui::RichText::new("信令服务器")
                                .size(12.5)
                                .strong()
                                .color(egui::Color32::from_rgb(24, 24, 27)),
                        );
                        ui.add_space(8.0);
                        ui.allocate_ui_with_layout(
                            egui::vec2(inner_w, ROW_H),
                            egui::Layout::left_to_right(egui::Align::Center),
                            |ui| {
                                Self::fixed_input(
                                    ui,
                                    &mut self.server_url,
                                    inner_w,
                                    "例如 http://your-server:8090",
                                    false,
                                );
                            },
                        );
                        ui.add_space(6.0);
                        let ak_hint = if self.config.has_access_key() {
                            "访问口令已加密保存（不可查看，输入新值可覆盖）"
                        } else {
                            "输入访问口令（可选，保存后加密且不可查看）"
                        };
                        ui.allocate_ui_with_layout(
                            egui::vec2(inner_w, ROW_H),
                            egui::Layout::left_to_right(egui::Align::Center),
                            |ui| {
                                Self::fixed_input(
                                    ui,
                                    &mut self.server_access_key,
                                    inner_w,
                                    ak_hint,
                                    true,
                                );
                            },
                        );
                        ui.add_space(8.0);
                        let half_w = ((inner_w - gap) * 0.5).max(80.0);
                        ui.allocate_ui_with_layout(
                            egui::vec2(inner_w, ROW_H),
                            egui::Layout::left_to_right(egui::Align::Center),
                            |ui| {
                                if ui
                                    .add_sized([half_w, ROW_H], egui::Button::new("保存"))
                                    .clicked()
                                {
                                    let trimmed = self.server_url.trim().to_string();
                                    if trimmed.is_empty() {
                                        self.set_status("服务器地址不能为空", true);
                                    } else {
                                        self.server_url = trimmed.clone();
                                        self.config.server_url = trimmed;
                                        let new_ak = self.server_access_key.trim().to_string();
                                        if !new_ak.is_empty() {
                                            self.config.set_access_key(&new_ak);
                                        }
                                        // Immediately clear write-only buffer so it can never be viewed!
                                        self.server_access_key.clear();
                                        self.config.save();
                                        self.set_status("已保存设置（访问口令已本地加密）", false);
                                        self.page = Page::Home;
                                    }
                                }
                                let clear_lbl = if self.config.has_access_key() {
                                    "清除已存口令"
                                } else {
                                    "清空输入"
                                };
                                if ui
                                    .add_sized([half_w, ROW_H], egui::Button::new(clear_lbl))
                                    .clicked()
                                {
                                    self.server_access_key.clear();
                                    if self.config.has_access_key() {
                                        self.config.clear_access_key();
                                        self.config.save();
                                        self.set_status("已清除本地保存的访问口令", false);
                                    }
                                }
                            },
                        );
                    });

                ui.add_space(12.0);

                // Card 2: Version & Updates
                egui::Frame::NONE
                    .fill(egui::Color32::from_rgb(247, 247, 248))
                    .corner_radius(egui::CornerRadius::same(4))
                    .inner_margin(egui::Margin::symmetric(card_pad as i8, 12))
                    .show(ui, |ui| {
                        ui.allocate_ui_with_layout(
                            egui::vec2(inner_w, ROW_H),
                            egui::Layout::left_to_right(egui::Align::Center),
                            |ui| {
                                ui.vertical(|ui| {
                                    ui.label(
                                        egui::RichText::new("版本与更新")
                                            .size(12.5)
                                            .strong()
                                            .color(egui::Color32::from_rgb(24, 24, 27)),
                                    );
                                    ui.label(
                                        egui::RichText::new(format!(
                                            "当前版本 v{}",
                                            updater::LOCAL_VERSION
                                        ))
                                        .size(11.0)
                                        .color(egui::Color32::from_rgb(113, 113, 122)),
                                    );
                                });
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        if self.update_downloading {
                                            let btn = egui::Button::new(
                                                egui::RichText::new("取消下载")
                                                    .color(egui::Color32::WHITE),
                                            )
                                            .fill(egui::Color32::from_rgb(220, 38, 38))
                                            .min_size(egui::vec2(82.0, ROW_H));
                                            if ui.add(btn).clicked() {
                                                self.cancel_install_update();
                                            }
                                        } else if self.available_update.is_some() {
                                            let btn = egui::Button::new(
                                                egui::RichText::new("立即更新")
                                                    .color(egui::Color32::WHITE),
                                            )
                                            .fill(egui::Color32::from_rgb(22, 163, 74))
                                            .min_size(egui::vec2(82.0, ROW_H));
                                            if ui.add(btn).clicked() {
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
                                                .min_size(egui::vec2(82.0, ROW_H)),
                                            )
                                            .clicked()
                                        {
                                            check_clicked = true;
                                        }
                                    },
                                );
                            },
                        );
                    });

                ui.add_space(12.0);

                // Card 3: Diagnostics Log
                egui::Frame::NONE
                    .fill(egui::Color32::from_rgb(247, 247, 248))
                    .corner_radius(egui::CornerRadius::same(4))
                    .inner_margin(egui::Margin::symmetric(card_pad as i8, 12))
                    .show(ui, |ui| {
                        ui.allocate_ui_with_layout(
                            egui::vec2(inner_w, ROW_H),
                            egui::Layout::left_to_right(egui::Align::Center),
                            |ui| {
                                ui.vertical(|ui| {
                                    ui.label(
                                        egui::RichText::new("诊断日志")
                                            .size(12.5)
                                            .strong()
                                            .color(egui::Color32::from_rgb(24, 24, 27)),
                                    );
                                    ui.label(
                                        egui::RichText::new("默认房间内加密共享，关闭自动清空")
                                            .size(11.0)
                                            .color(egui::Color32::from_rgb(113, 113, 122)),
                                    );
                                });
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        if ui
                                            .add_sized(
                                                [72.0, ROW_H],
                                                egui::Button::new("提取日志"),
                                            )
                                            .clicked()
                                        {
                                            export_logs_clicked = true;
                                        }
                                        let share_on = self.config.share_logs;
                                        let share_btn = egui::Button::new(
                                            egui::RichText::new(if share_on { "共享：开" } else { "共享：关" })
                                                .color(if share_on {
                                                    egui::Color32::from_rgb(22, 163, 74)
                                                } else {
                                                    egui::Color32::from_rgb(82, 82, 91)
                                                }),
                                        );
                                        if ui.add_sized([68.0, ROW_H], share_btn).clicked() {
                                            self.config.share_logs = !share_on;
                                            self.config.save();
                                        }
                                    },
                                );
                            },
                        );
                    });

                ui.add_space(12.0);

                // Card 4: Multi-instance toggle (for local testing)
                egui::Frame::NONE
                    .fill(egui::Color32::from_rgb(247, 247, 248))
                    .corner_radius(egui::CornerRadius::same(4))
                    .inner_margin(egui::Margin::symmetric(card_pad as i8, 12))
                    .show(ui, |ui| {
                        ui.allocate_ui_with_layout(
                            egui::vec2(inner_w, ROW_H),
                            egui::Layout::left_to_right(egui::Align::Center),
                            |ui| {
                                ui.vertical(|ui| {
                                    ui.label(
                                        egui::RichText::new("允许软件多开")
                                            .size(12.5)
                                            .strong()
                                            .color(egui::Color32::from_rgb(24, 24, 27)),
                                    );
                                    ui.label(
                                        egui::RichText::new("便于本机同时启动多个窗口测试")
                                            .size(11.0)
                                            .color(egui::Color32::from_rgb(113, 113, 122)),
                                    );
                                });
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        let on = self.config.allow_multi_instance;
                                        let btn = egui::Button::new(
                                            egui::RichText::new(if on { "已开启" } else { "已关闭" })
                                                .color(if on {
                                                    egui::Color32::from_rgb(22, 163, 74)
                                                } else {
                                                    egui::Color32::from_rgb(82, 82, 91)
                                                }),
                                        );
                                        if ui.add_sized([82.0, ROW_H], btn).clicked() {
                                            self.config.allow_multi_instance = !on;
                                            self.config.save();
                                            self.set_status(
                                                if self.config.allow_multi_instance {
                                                    "已允许软件多开（下次启动可直接多开）"
                                                } else {
                                                    "已关闭软件多开（仅保留单实例）"
                                                },
                                                false,
                                            );
                                        }
                                    },
                                );
                            },
                        );
                    });

                ui.add_space(12.0);

                // Card 5: Open-source GitHub links
                egui::Frame::NONE
                    .fill(egui::Color32::from_rgb(247, 247, 248))
                    .corner_radius(egui::CornerRadius::same(4))
                    .inner_margin(egui::Margin::symmetric(card_pad as i8, 10))
                    .show(ui, |ui| {
                        ui.allocate_ui_with_layout(
                            egui::vec2(inner_w, ROW_H),
                            egui::Layout::left_to_right(egui::Align::Center),
                            |ui| {
                                ui.vertical(|ui| {
                                    ui.label(
                                        egui::RichText::new("开源项目")
                                            .size(12.5)
                                            .strong()
                                            .color(egui::Color32::from_rgb(24, 24, 27)),
                                    );
                                    ui.label(
                                        egui::RichText::new("github.com/1182793425/oneTable")
                                            .size(11.0)
                                            .color(egui::Color32::from_rgb(113, 113, 122)),
                                    );
                                });
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        if ui
                                            .add_sized([82.0, ROW_H], egui::Button::new("GitHub ↗"))
                                            .on_hover_text("在浏览器打开 oneTable GitHub 仓库")
                                            .clicked()
                                        {
                                            ctx.open_url(egui::OpenUrl::new_tab(
                                                "https://github.com/1182793425/oneTable",
                                            ));
                                        }
                                    },
                                );
                            },
                        );
                    });
            });

        if check_clicked {
            self.trigger_check_update(ctx);
        } else if install_clicked {
            self.trigger_install_update(ctx);
        } else if export_logs_clicked {
            self.extract_logs(ctx);
        }
    }
}

fn now_hms() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let local = secs.wrapping_add(8 * 3600);
    format!("{:02}:{:02}", (local / 3600) % 24, (local / 60) % 60)
}

impl eframe::App for OneTableApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.tray.capture_main_window();
        self.window_focused = ctx.input(|i| i.viewport().focused).unwrap_or(false);
        self.poll_tray_and_wake(ctx);

        // If tray "退出 oneTable" was clicked, allow close & run clean teardown immediately.
        if self.tray.is_exit_requested() && !self.allow_exit {
            self.request_real_exit(ctx);
            return;
        }

        // Intercept window close (top-right X): hide to system tray via Win32 ShowWindow(SW_HIDE).
        if ctx.input(|i| i.viewport().close_requested()) && !self.allow_exit {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            self.tray.hide_main_window();
            self.window_hidden = true;
            if !self.hid_to_tray_notified {
                self.hid_to_tray_notified = true;
                self.notifier.notify_if_background(
                    false,
                    NotifyKind::System {
                        title: "oneTable 已最小化到托盘".to_string(),
                        body: "点击托盘图标恢复窗口，右键托盘图标可退出程序。".to_string(),
                    },
                );
            }
            return;
        }

        // Track window position in memory so we persist it cleanly on exit
        if !self.window_hidden {
            if let Some(rect) = ctx.input(|i| i.viewport().outer_rect) {
                if rect.min.x.is_finite() && rect.min.y.is_finite() {
                    self.last_saved_pos = Some([rect.min.x, rect.min.y]);
                }
            }
        }
        self.poll_signal_and_kernel(ctx);
        self.poll_vlan();
        self.poll_remote();
        self.poll_log_sharing();
        self.poll_updater(ctx);
        self.poll_lobby();
        match self.page {
            Page::Home => self.render_home(ctx),
            Page::Settings => self.render_settings(ctx),
            Page::Lobby => self.render_lobby(ctx),
            Page::OnlineRoom { is_host } => self.render_online_room(ctx, is_host),
            Page::InRoom => self.render_in_room(ctx),
        }
        if self.show_admin_modal {
            egui::Window::new("需要管理员权限")
                .collapsible(false)
                .resizable(false)
                .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
                .fixed_size([300.0, 110.0])
                .show(ctx, |ui| {
                    ui.add_space(6.0);
                    ui.label("开启局域网服务（WinTun 虚拟网卡）需要管理员权限。");
                    ui.label(
                        egui::RichText::new("请关闭软件后，右键选择「以管理员身份运行」再试。")
                            .color(egui::Color32::from_rgb(82, 82, 91)),
                    );
                    ui.add_space(12.0);
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.add_sized([72.0, 26.0], egui::Button::new("知道了")).clicked() {
                            self.show_admin_modal = false;
                        }
                    });
                });
        }
        if self.vlan_connecting {
            ctx.request_repaint_after(std::time::Duration::from_millis(80));
        }
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.stop_voice();
        self.stop_remote_all();
        if let Some(mut v) = self.vlan.take() {
            v.stop();
        }
        self.tray.shutdown();
        // Save last window position for next launch.
        if self.last_saved_pos.is_some() {
            self.config.window_pos = self.last_saved_pos;
            self.config.save();
        }
        // Ensure all session logs are wiped immediately when the window closes.
        logger::clear_all();
    }
}

fn apply_compact_style(ctx: &egui::Context) {
    let mut style = (*ctx.style()).clone();
    style.visuals = egui::Visuals::light();
    style.visuals.panel_fill = egui::Color32::WHITE;
    style.visuals.widgets.noninteractive.bg_stroke = egui::Stroke::NONE;
    style.visuals.window_stroke = egui::Stroke::NONE;
    style.visuals.window_corner_radius = egui::CornerRadius::same(2);
    style.visuals.widgets.inactive.corner_radius = egui::CornerRadius::same(3);
    style.visuals.widgets.hovered.corner_radius = egui::CornerRadius::same(3);
    style.visuals.widgets.active.corner_radius = egui::CornerRadius::same(3);
    style.spacing.item_spacing = egui::vec2(6.0, 6.0);
    style.spacing.button_padding = egui::vec2(8.0, 0.0);
    style
        .text_styles
        .insert(egui::TextStyle::Body, egui::FontId::proportional(13.0));
    style
        .text_styles
        .insert(egui::TextStyle::Button, egui::FontId::proportional(12.5));
    ctx.set_style(style);
}

#[cfg(windows)]
fn is_running_as_admin() -> bool {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    std::process::Command::new("net")
        .arg("session")
        .creation_flags(CREATE_NO_WINDOW)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

#[cfg(not(windows))]
fn is_running_as_admin() -> bool {
    false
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
            fonts
                .font_data
                .insert("cjk".to_string(), egui::FontData::from_owned(bytes).into());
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
