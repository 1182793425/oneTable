//! Remote desktop sharing, collaborative fading annotation, and exclusive single-controller
//! session orchestrator (`RemoteHostSession` + `RemoteViewerSession`).
//!
//! - Multiple viewers can watch simultaneously and draw fading annotations visible to the host
//!   and every viewer.
//! - At most ONE viewer may hold exclusive control permission at any time:
//!   - If host enabled `允许控制`, the first requester automatically gets control.
//!   - If `允许控制` is OFF (default), the host receives an approval prompt (`同意` / `拒绝`).
//! - 6-second viewer heartbeat timeout + explicit `PeerLeft` / `PeerTimedOut` hooks automatically
//!   clean up stale viewers and release the control lock on crash or network drop.

pub mod capture;
pub mod decoder;
pub mod encoder;
pub mod fec;
pub mod input;
pub mod overlay;
pub mod proto;
pub mod viewer;

use std::{
    collections::HashMap,
    sync::{
        atomic::{AtomicBool, AtomicU32, Ordering},
        mpsc::{self, Receiver, Sender},
        Arc,
    },
    thread,
    time::{Duration, Instant},
};

use tokio::sync::mpsc::UnboundedSender;

use crate::{
    kernel::{KernelCmd, TrafficClass},
    logger,
};

use self::{
    fec::{adaptive_fec_params, packetize_frame_with_fec},
    overlay::{spawn_host_overlay, OverlayHandle, StrokeSeg},
    proto::{decode_ctrl, encode_ctrl, RemoteControlMsg, RemoteInputEvent, StreamParams},
    viewer::{spawn_viewer_window, ViewerCmd, ViewerHandle, ViewerUiAction},
};

const VIEWER_TIMEOUT: Duration = Duration::from_secs(6);
const VIEWER_HB_INTERVAL: Duration = Duration::from_secs(2);

#[derive(Debug, Clone)]
pub enum HostUiEvent {
    ControlRequested { peer_id: String, name: String },
    ControllerChanged(Option<(String, String)>),
    ViewerCountChanged(usize),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ViewerControlState {
    ViewOnly,
    Requesting,
    Controlling,
}

enum HostCtrl {
    AttachViewer { peer_id: String, params: StreamParams },
    UpdateParams { peer_id: String, params: StreamParams },
    DetachViewer { peer_id: String },
    ViewerHeartbeat { peer_id: String },
    ViewerFeedback { peer_id: String, loss_permille: u16, rx_kbps: u32 },
    RequestControl { peer_id: String, name: String },
    ReleaseControl { peer_id: String },
    SetAllowControl(bool),
    ApproveControl { peer_id: String },
    DenyControl { peer_id: String },
    RevokeControl,
    Input { peer_id: String, ev: RemoteInputEvent },
    DrawStroke { from_peer_id: String, seg: StrokeSeg },
    ForceIdr,
    UpdateLossPct(f32),
    Stop,
}

/// Runs on the shared (host) PC: DXGI capture -> GPU NV12 -> MFT HW encode -> RS FEC fan-out,
/// exclusive single-controller lock, and host-side fading annotation overlay.
pub struct RemoteHostSession {
    ctrl_tx: Sender<HostCtrl>,
    pub ui_rx: Receiver<HostUiEvent>,
    stop_flag: Arc<AtomicBool>,
    pub allow_control: bool,
    pub controller: Option<(String, String)>,
    pub pending_request: Option<(String, String)>,
    pub viewer_count: usize,
    active_controller_id: Arc<std::sync::RwLock<Option<String>>>,
}

impl RemoteHostSession {
    pub fn start(
        rt_cmd_tx: UnboundedSender<KernelCmd>,
        bulk_cmd_tx: UnboundedSender<KernelCmd>,
        initial_allow_control: bool,
    ) -> Self {
        let (ctrl_tx, ctrl_rx) = mpsc::channel();
        let (ui_tx, ui_rx) = mpsc::channel();
        let stop_flag = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop_flag);
        let active_controller_id: Arc<std::sync::RwLock<Option<String>>> =
            Arc::new(std::sync::RwLock::new(None));
        let ctrl_id_bg = Arc::clone(&active_controller_id);

        thread::spawn(move || {
            #[cfg(windows)]
            run_host_loop(
                ctrl_rx,
                ui_tx,
                stop_bg,
                ctrl_id_bg,
                rt_cmd_tx,
                bulk_cmd_tx,
                initial_allow_control,
            );
            #[cfg(not(windows))]
            let _ = (
                ctrl_rx,
                ui_tx,
                stop_bg,
                ctrl_id_bg,
                rt_cmd_tx,
                bulk_cmd_tx,
                initial_allow_control,
            );
        });

        Self {
            ctrl_tx,
            ui_rx,
            stop_flag,
            allow_control: initial_allow_control,
            controller: None,
            pending_request: None,
            viewer_count: 0,
            active_controller_id,
        }
    }

    pub fn set_allow_control(&mut self, allow: bool) {
        self.allow_control = allow;
        let _ = self.ctrl_tx.send(HostCtrl::SetAllowControl(allow));
    }

    pub fn approve_control(&mut self, peer_id: String) {
        self.pending_request = None;
        let _ = self.ctrl_tx.send(HostCtrl::ApproveControl { peer_id });
    }

    pub fn deny_control(&mut self, peer_id: String) {
        self.pending_request = None;
        let _ = self.ctrl_tx.send(HostCtrl::DenyControl { peer_id });
    }

    pub fn revoke_control(&mut self) {
        let _ = self.ctrl_tx.send(HostCtrl::RevokeControl);
    }

    pub fn remove_peer(&self, peer_id: &str) {
        let _ = self.ctrl_tx.send(HostCtrl::DetachViewer {
            peer_id: peer_id.to_string(),
        });
    }

    pub fn handle_ctrl_from_peer(&self, peer_id: &str, msg: RemoteControlMsg) {
        match msg {
            RemoteControlMsg::StartWatch { params } => {
                let _ = self.ctrl_tx.send(HostCtrl::AttachViewer {
                    peer_id: peer_id.to_string(),
                    params,
                });
            }
            RemoteControlMsg::UpdateParams { params } => {
                let _ = self.ctrl_tx.send(HostCtrl::UpdateParams {
                    peer_id: peer_id.to_string(),
                    params,
                });
            }
            RemoteControlMsg::StopWatch => {
                let _ = self.ctrl_tx.send(HostCtrl::DetachViewer {
                    peer_id: peer_id.to_string(),
                });
            }
            RemoteControlMsg::ViewerHeartbeat => {
                let _ = self.ctrl_tx.send(HostCtrl::ViewerHeartbeat {
                    peer_id: peer_id.to_string(),
                });
            }
            RemoteControlMsg::ViewerFeedback {
                loss_permille,
                rx_kbps,
            } => {
                let _ = self.ctrl_tx.send(HostCtrl::ViewerFeedback {
                    peer_id: peer_id.to_string(),
                    loss_permille,
                    rx_kbps,
                });
            }
            RemoteControlMsg::RequestControl { requester_name } => {
                let _ = self.ctrl_tx.send(HostCtrl::RequestControl {
                    peer_id: peer_id.to_string(),
                    name: requester_name,
                });
            }
            RemoteControlMsg::ReleaseControl => {
                let _ = self.ctrl_tx.send(HostCtrl::ReleaseControl {
                    peer_id: peer_id.to_string(),
                });
            }
            RemoteControlMsg::RequestIdr { .. } => {
                let _ = self.ctrl_tx.send(HostCtrl::ForceIdr);
            }
            RemoteControlMsg::Input(ev) => {
                let _ = self.ctrl_tx.send(HostCtrl::Input {
                    peer_id: peer_id.to_string(),
                    ev,
                });
            }
            RemoteControlMsg::DrawStroke {
                x0,
                y0,
                x1,
                y1,
                color,
                width,
                ttl_ms,
            } => {
                let _ = self.ctrl_tx.send(HostCtrl::DrawStroke {
                    from_peer_id: peer_id.to_string(),
                    seg: StrokeSeg {
                        x0,
                        y0,
                        x1,
                        y1,
                        color,
                        width,
                        ttl_ms,
                    },
                });
            }
            _ => {}
        }
    }

    pub fn poll_ui_events(&mut self) -> Vec<HostUiEvent> {
        let mut out = Vec::new();
        while let Ok(ev) = self.ui_rx.try_recv() {
            match &ev {
                HostUiEvent::ControlRequested { peer_id, name } => {
                    self.pending_request = Some((peer_id.clone(), name.clone()));
                }
                HostUiEvent::ControllerChanged(c) => {
                    self.controller = c.clone();
                    if c.is_some() {
                        self.pending_request = None;
                    }
                }
                HostUiEvent::ViewerCountChanged(n) => {
                    self.viewer_count = *n;
                }
            }
            out.push(ev);
        }
        out
    }

    pub fn update_loss_pct(&self, loss_pct: f32) {
        let _ = self.ctrl_tx.send(HostCtrl::UpdateLossPct(loss_pct));
    }

    /// Returns a lock-free fast-path dispatcher invoked directly on the tokio UDP thread
    /// so input events inject in <0.1ms (never queued behind capture/encode!) and strokes/heartbeats/IDR bypass egui.
    pub fn fast_ctrl_dispatcher(&self) -> Arc<dyn Fn(&str, &[u8]) -> bool + Send + Sync> {
        let tx = self.ctrl_tx.clone();
        let active_ctrl = Arc::clone(&self.active_controller_id);
        Arc::new(move |peer_id: &str, payload: &[u8]| {
            let Some(msg) = decode_ctrl(payload) else {
                return false;
            };
            match msg {
                RemoteControlMsg::Input(ev) => {
                    // Priority #1: inject mouse & keyboard directly on the UDP receive thread (<0.1ms)!
                    if let Ok(guard) = active_ctrl.read() {
                        if guard.as_deref() == Some(peer_id) {
                            input::inject_input(&ev);
                        }
                    }
                    true
                }
                RemoteControlMsg::DrawStroke {
                    x0,
                    y0,
                    x1,
                    y1,
                    color,
                    width,
                    ttl_ms,
                } => {
                    let _ = tx.send(HostCtrl::DrawStroke {
                        from_peer_id: peer_id.to_string(),
                        seg: StrokeSeg {
                            x0,
                            y0,
                            x1,
                            y1,
                            color,
                            width,
                            ttl_ms,
                        },
                    });
                    true
                }
                RemoteControlMsg::ViewerHeartbeat => {
                    let _ = tx.send(HostCtrl::ViewerHeartbeat {
                        peer_id: peer_id.to_string(),
                    });
                    true
                }
                RemoteControlMsg::ViewerFeedback {
                    loss_permille,
                    rx_kbps,
                } => {
                    let _ = tx.send(HostCtrl::ViewerFeedback {
                        peer_id: peer_id.to_string(),
                        loss_permille,
                        rx_kbps,
                    });
                    true
                }
                RemoteControlMsg::RequestIdr { .. } => {
                    let _ = tx.send(HostCtrl::ForceIdr);
                    true
                }
                _ => false,
            }
        })
    }

    pub fn stop(&self) {
        self.stop_flag.store(true, Ordering::SeqCst);
        let _ = self.ctrl_tx.send(HostCtrl::Stop);
    }
}

impl Drop for RemoteHostSession {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(windows)]
fn send_ctrl_to(tx: &UnboundedSender<KernelCmd>, peer_id: &str, msg: &RemoteControlMsg) {
    if let Some(payload) = encode_ctrl(msg) {
        let _ = tx.send(KernelCmd::SendData {
            dst_peer_id: peer_id.to_string(),
            class: TrafficClass::Realtime,
            payload,
        });
    }
}

#[cfg(windows)]
fn run_host_loop(
    ctrl_rx: mpsc::Receiver<HostCtrl>,
    ui_tx: Sender<HostUiEvent>,
    stop_flag: Arc<AtomicBool>,
    active_controller_id: Arc<std::sync::RwLock<Option<String>>>,
    rt_cmd_tx: UnboundedSender<KernelCmd>,
    bulk_cmd_tx: UnboundedSender<KernelCmd>,
    initial_allow_control: bool,
) {
    use crate::remote::{capture::DxgiCapturer, encoder::MftHardwareEncoder};
    use windows::Win32::{
        Media::{timeBeginPeriod, timeEndPeriod},
        System::Threading::{GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_HIGHEST},
    };

    // Enable 1ms Windows timer precision, elevate capture/encode thread, and start physical mouse monitor!
    unsafe {
        let _ = timeBeginPeriod(1);
        let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST);
    }
    input::ensure_local_mouse_monitor();

    let host_overlay: OverlayHandle = spawn_host_overlay();
    let mut capturer: Option<DxgiCapturer> = None;
    let mut encoder: Option<MftHardwareEncoder> = None;
    let mut viewers: HashMap<String, Instant> = HashMap::new();
    let mut allow_control = initial_allow_control;
    let mut controller: Option<(String, String)> = None;
    let mut pending_req: Option<(String, String)> = None;
    let mut desired_params = StreamParams::default();
    let mut effective_bitrate_kbps = desired_params.bitrate_kbps;
    // Rebuild pacing + ramp cool-down: hardware MFTs frequently ignore live bitrate changes, so
    // large/persistent deviations rebuild the encoder AT the congestion-controlled bitrate.
    let mut last_enc_rebuild_at = Instant::now();
    let mut no_ramp_until = Instant::now();
    let mut last_cc_at = Instant::now();
    let mut idr_fec_boost_until: Option<Instant> = None;
    let mut idr_req_window_start = Instant::now();
    let mut idr_req_in_window: u32 = 0;
    let mut need_idr = false;
    let mut loss_pct: f32 = 0.0;
    // Per-viewer REAL video-path feedback: (received_at, frame_loss_pct, rx_kbps).
    let mut viewer_fb: HashMap<String, (Instant, f32, u32)> = HashMap::new();
    let mut frame_id: u32 = 1;
    let mut last_encode_at = Instant::now();
    let mut stat_at = Instant::now();
    let mut stat_cap_frames: u32 = 0;
    let mut stat_enc_frames: u32 = 0;
    let mut stat_enc_us: u64 = 0;
    let mut stat_bytes: u64 = 0;
    let mut stat_pkts: u64 = 0;

    while !stop_flag.load(Ordering::Relaxed) {
        let now = Instant::now();

        // Drain control messages first.
        while let Ok(cmd) = ctrl_rx.try_recv() {
            match cmd {
                HostCtrl::AttachViewer { peer_id, params } => {
                    logger::info("remote", format!("成员查看桌面：{peer_id}"));
                    let was_empty = viewers.is_empty();
                    viewers.insert(peer_id.clone(), now);
                    let _ = ui_tx.send(HostUiEvent::ViewerCountChanged(viewers.len()));
                    if was_empty {
                        desired_params = params;
                        effective_bitrate_kbps = desired_params.bitrate_kbps;
                        encoder = None;
                        frame_id = 1;
                    } else if let Some(ref enc) = encoder {
                        let (mw, mh) = capturer
                            .as_ref()
                            .map(|c| (c.width, c.height))
                            .unwrap_or((enc.params().width, enc.params().height));
                        send_ctrl_to(
                            &rt_cmd_tx,
                            &peer_id,
                            &RemoteControlMsg::StreamStarted {
                                params: enc.params().clone(),
                                host_max_w: mw,
                                host_max_h: mh,
                            },
                        );
                    }
                    need_idr = true;
                }
                HostCtrl::UpdateParams { peer_id, params } => {
                    if viewers.contains_key(&peer_id) {
                        effective_bitrate_kbps = params.bitrate_kbps;
                        desired_params = params;
                        encoder = None;
                        need_idr = true;
                    }
                }
                HostCtrl::DetachViewer { peer_id } => {
                    viewer_fb.remove(&peer_id);
                    if viewers.remove(&peer_id).is_some() {
                        logger::info("remote", format!("成员退出查看：{peer_id}"));
                        let _ = ui_tx.send(HostUiEvent::ViewerCountChanged(viewers.len()));
                    }
                    if controller.as_ref().map(|(id, _)| id.as_str()) == Some(peer_id.as_str()) {
                        controller = None;
                        if let Ok(mut g) = active_controller_id.write() {
                            *g = None;
                        }
                        let _ = ui_tx.send(HostUiEvent::ControllerChanged(None));
                    }
                    if pending_req.as_ref().map(|(id, _)| id.as_str()) == Some(peer_id.as_str()) {
                        pending_req = None;
                    }
                    if viewers.is_empty() {
                        encoder = None;
                    }
                }
                HostCtrl::ViewerHeartbeat { peer_id } => {
                    if let Some(ts) = viewers.get_mut(&peer_id) {
                        *ts = now;
                    }
                }
                HostCtrl::SetAllowControl(allow) => {
                    allow_control = allow;
                    // If host enabled allow_control while a request is waiting and no one controls, auto-grant it.
                    if allow && controller.is_none() {
                        if let Some((pid, pname)) = pending_req.take() {
                            if viewers.contains_key(&pid) {
                                controller = Some((pid.clone(), pname.clone()));
                                if let Ok(mut g) = active_controller_id.write() {
                                    *g = Some(pid.clone());
                                }
                                send_ctrl_to(&rt_cmd_tx, &pid, &RemoteControlMsg::ControlGranted);
                                let _ = ui_tx.send(HostUiEvent::ControllerChanged(Some((pid, pname))));
                            }
                        }
                    }
                }
                HostCtrl::RequestControl { peer_id, name } => {
                    if !viewers.contains_key(&peer_id) {
                        continue;
                    }
                    if let Some((ref cur_id, ref cur_name)) = controller {
                        if cur_id == &peer_id {
                            send_ctrl_to(&rt_cmd_tx, &peer_id, &RemoteControlMsg::ControlGranted);
                        } else {
                            send_ctrl_to(
                                &rt_cmd_tx,
                                &peer_id,
                                &RemoteControlMsg::ControlDenied {
                                    reason: format!("{cur_name} 正在控制桌面"),
                                },
                            );
                        }
                    } else if allow_control {
                        // First requester wins immediately when `允许控制` is enabled.
                        logger::info("remote", format!("自动授予控制权：{name} ({peer_id})"));
                        controller = Some((peer_id.clone(), name.clone()));
                        if let Ok(mut g) = active_controller_id.write() {
                            *g = Some(peer_id.clone());
                        }
                        pending_req = None;
                        send_ctrl_to(&rt_cmd_tx, &peer_id, &RemoteControlMsg::ControlGranted);
                        let _ = ui_tx.send(HostUiEvent::ControllerChanged(Some((peer_id, name))));
                    } else {
                        logger::info("remote", format!("收到控制请求（待手动同意）：{name} ({peer_id})"));
                        pending_req = Some((peer_id.clone(), name.clone()));
                        let _ = ui_tx.send(HostUiEvent::ControlRequested { peer_id, name });
                    }
                }
                HostCtrl::ApproveControl { peer_id } => {
                    if let Some((ref cur_id, _)) = controller {
                        if cur_id != &peer_id {
                            send_ctrl_to(
                                &rt_cmd_tx,
                                cur_id,
                                &RemoteControlMsg::ControlRevoked {
                                    reason: "被控方已将控制权交给其他成员".to_string(),
                                },
                            );
                        }
                    }
                    let name = pending_req
                        .take()
                        .filter(|(id, _)| id == &peer_id)
                        .map(|(_, n)| n)
                        .unwrap_or_else(|| "成员".to_string());
                    if viewers.contains_key(&peer_id) {
                        controller = Some((peer_id.clone(), name.clone()));
                        if let Ok(mut g) = active_controller_id.write() {
                            *g = Some(peer_id.clone());
                        }
                        send_ctrl_to(&rt_cmd_tx, &peer_id, &RemoteControlMsg::ControlGranted);
                        let _ = ui_tx.send(HostUiEvent::ControllerChanged(Some((peer_id, name))));
                    }
                }
                HostCtrl::DenyControl { peer_id } => {
                    if pending_req.as_ref().map(|(id, _)| id.as_str()) == Some(peer_id.as_str()) {
                        pending_req = None;
                    }
                    send_ctrl_to(
                        &rt_cmd_tx,
                        &peer_id,
                        &RemoteControlMsg::ControlDenied {
                            reason: "被控方拒绝了控制请求".to_string(),
                        },
                    );
                }
                HostCtrl::ReleaseControl { peer_id } => {
                    if controller.as_ref().map(|(id, _)| id.as_str()) == Some(peer_id.as_str()) {
                        controller = None;
                        if let Ok(mut g) = active_controller_id.write() {
                            *g = None;
                        }
                        let _ = ui_tx.send(HostUiEvent::ControllerChanged(None));
                    }
                }
                HostCtrl::RevokeControl => {
                    if let Some((cid, _)) = controller.take() {
                        if let Ok(mut g) = active_controller_id.write() {
                            *g = None;
                        }
                        send_ctrl_to(
                            &rt_cmd_tx,
                            &cid,
                            &RemoteControlMsg::ControlRevoked {
                                reason: "被控方已收回控制权限".to_string(),
                            },
                        );
                        let _ = ui_tx.send(HostUiEvent::ControllerChanged(None));
                    }
                }
                HostCtrl::Input { peer_id, ev } => {
                    // Strict single-controller enforcement!
                    if controller.as_ref().map(|(id, _)| id.as_str()) == Some(peer_id.as_str()) {
                        input::inject_input(&ev);
                    }
                }
                HostCtrl::DrawStroke { from_peer_id, seg } => {
                    // Render on host's own desktop overlay AND broadcast to all other viewers.
                    host_overlay.add_stroke(seg.clone());
                    let wire = RemoteControlMsg::DrawStroke {
                        x0: seg.x0,
                        y0: seg.y0,
                        x1: seg.x1,
                        y1: seg.y1,
                        color: seg.color,
                        width: seg.width,
                        ttl_ms: seg.ttl_ms,
                    };
                    for v_pid in viewers.keys() {
                        if v_pid != &from_peer_id {
                            send_ctrl_to(&rt_cmd_tx, v_pid, &wire);
                        }
                    }
                }
                HostCtrl::ForceIdr => {
                    need_idr = true;
                    // Viewer reported unrecoverable packet loss -> immediately boost RS FEC for 10s
                    // so the recovery IDR keyframe is guaranteed to arrive intact!
                    let now_idr = Instant::now();
                    idr_fec_boost_until = Some(now_idr + Duration::from_secs(10));
                    if now_idr.duration_since(idr_req_window_start) > Duration::from_secs(4) {
                        idr_req_window_start = now_idr;
                        idr_req_in_window = 1;
                    } else {
                        idr_req_in_window += 1;
                    }
                    // If a viewer keeps requesting IDR (e.g. WAN/relay congestion or GPU driver
                    // ignoring ForceKeyFrame), step down bitrate & recreate encoder automatically!
                    if idr_req_in_window == 3 {
                        let new_br = ((effective_bitrate_kbps as f32) * 0.75)
                            .round()
                            .max(1_500.0)
                            .min(desired_params.bitrate_kbps.max(1_500) as f32)
                            as u32;
                        no_ramp_until = now_idr + Duration::from_secs(20);
                        if new_br != effective_bitrate_kbps {
                            effective_bitrate_kbps = new_br;
                            if let Some(ref mut enc) = encoder {
                                enc.set_dynamic_bitrate(new_br);
                            }
                            logger::info(
                                "remote",
                                format!("检测到连续丢帧请求 IDR，自动降码率至 {new_br} kbps"),
                            );
                        }
                    } else if idr_req_in_window >= 6 {
                        logger::warn(
                            "remote",
                            "连续 6 次 IDR 请求未恢复，自动重建硬编码器以强制刷新关键帧",
                        );
                        encoder = None;
                        last_enc_rebuild_at = now_idr;
                        idr_req_window_start = now_idr;
                        idr_req_in_window = 0;
                    }
                }
                HostCtrl::ViewerFeedback {
                    peer_id,
                    loss_permille,
                    rx_kbps,
                } => {
                    if viewers.contains_key(&peer_id) {
                        viewer_fb.insert(
                            peer_id,
                            (Instant::now(), loss_permille as f32 / 10.0, rx_kbps),
                        );
                    }
                }
                HostCtrl::UpdateLossPct(l) => {
                    // The kernel's loss figure is a 20-probe sliding window of heartbeat pings, so a
                    // SINGLE lost ping reads as exactly 5.0% and lingers ~20s. That one stale ping was
                    // collapsing a healthy 20 Mbps stream to 2 Mbps within seconds (and adding 30% FEC).
                    // Only react once at least two probes were lost (> 5%).
                    loss_pct = if l <= 5.0 { 0.0 } else { l };
                }
                HostCtrl::Stop => {
                    for v_pid in viewers.keys() {
                        send_ctrl_to(&rt_cmd_tx, v_pid, &RemoteControlMsg::HostStopped);
                    }
                    host_overlay.close();
                    return;
                }
            }
        }

        // Reap crashed / abnormally disconnected viewers (>6s without ViewerHeartbeat).
        let stale: Vec<String> = viewers
            .iter()
            .filter(|(_, ts)| now.duration_since(**ts) > VIEWER_TIMEOUT)
            .map(|(id, _)| id.clone())
            .collect();
        if !stale.is_empty() {
            for pid in stale {
                viewers.remove(&pid);
                logger::warn("remote", format!("观察者心跳超时，已清理残留：{pid}"));
                if controller.as_ref().map(|(id, _)| id.as_str()) == Some(pid.as_str()) {
                    controller = None;
                    if let Ok(mut g) = active_controller_id.write() {
                        *g = None;
                    }
                    let _ = ui_tx.send(HostUiEvent::ControllerChanged(None));
                }
            }
            let _ = ui_tx.send(HostUiEvent::ViewerCountChanged(viewers.len()));
            if viewers.is_empty() {
                encoder = None;
            }
        }

        if viewers.is_empty() {
            thread::sleep(Duration::from_millis(30));
            continue;
        }

        if capturer.is_none() {
            match DxgiCapturer::new() {
                Ok(c) => capturer = Some(c),
                Err(e) => {
                    logger::error("remote", format!("初始化 DXGI 抓屏失败：{e}"));
                    thread::sleep(Duration::from_millis(500));
                    continue;
                }
            }
        }
        let cap = capturer.as_mut().unwrap();

        if encoder.is_none() {
            // Rebuilds (IDR-loop recovery, resolution change, ...) KEEP the congestion-controlled
            // bitrate instead of snapping back to the viewer's requested maximum!
            let mut start_params = desired_params.clone();
            let max_br = desired_params.bitrate_kbps.max(1_500);
            start_params.bitrate_kbps = effective_bitrate_kbps.clamp(1_500, max_br);
            match MftHardwareEncoder::new(
                &cap.device,
                &cap.context,
                cap.width,
                cap.height,
                start_params,
            ) {
                Ok(enc) => {
                    let mut negotiated = enc.params().clone();
                    // Viewers must keep seeing the REQUESTED bitrate (not the temporary reduced one).
                    negotiated.bitrate_kbps = desired_params.bitrate_kbps;
                    for v_pid in viewers.keys() {
                        send_ctrl_to(
                            &rt_cmd_tx,
                            v_pid,
                            &RemoteControlMsg::StreamStarted {
                                params: negotiated.clone(),
                                host_max_w: cap.width,
                                host_max_h: cap.height,
                            },
                        );
                    }
                    encoder = Some(enc);
                    last_enc_rebuild_at = Instant::now();
                    need_idr = true;
                }
                Err(e) => {
                    logger::error("remote", format!("初始化 MFT 硬编码器失败：{e}"));
                    thread::sleep(Duration::from_millis(500));
                    continue;
                }
            }
        }
        let enc = encoder.as_mut().unwrap();

        // WAN/P2P/Relay AIMD congestion control (runs every 1s):
        // Priority: 1. Input -> 2. FPS -> 3. Quality. On loss >= 2%, step down bitrate
        // dynamically without restarting the encoder; on clean link (<0.5%), ramp back up.
        // Prefer the viewers' REAL measured video loss (fresh < 4s); fall back to the kernel's
        // heartbeat-ping loss only for old viewers that send no feedback.
        let mut fb_loss: f32 = 0.0;
        let mut fb_rx_kbps: u32 = 0;
        let mut have_fb = false;
        for (_, (at, l, rx)) in viewer_fb.iter() {
            if at.elapsed() < Duration::from_secs(4) {
                have_fb = true;
                if *l >= fb_loss {
                    fb_loss = *l;
                    fb_rx_kbps = *rx;
                }
            }
        }
        let cc_loss = if have_fb { fb_loss } else { loss_pct };

        if last_cc_at.elapsed() >= Duration::from_secs(1) {
            last_cc_at = Instant::now();
            let target_max = desired_params.bitrate_kbps.max(1_500);
            let new_br = if cc_loss >= 2.0 {
                // Congestion: back off and hold off ramping for 20s so we settle near the real
                // path capacity instead of oscillating around a carrier UDP throttle.
                no_ramp_until = Instant::now() + Duration::from_secs(20);
                let stepped = (effective_bitrate_kbps as f32) * 0.75;
                // Jump straight to what the receiver actually got through (minus FEC headroom)
                // instead of crawling down 25% per second on a hard-capped path.
                let goodput_cap = if have_fb && fb_rx_kbps > 0 {
                    fb_rx_kbps as f32 * 0.8
                } else {
                    f32::MAX
                };
                stepped.min(goodput_cap) as u32
            } else if cc_loss < 0.5
                && effective_bitrate_kbps < target_max
                && Instant::now() >= no_ramp_until
            {
                ((effective_bitrate_kbps as f32) * 1.10).ceil() as u32
            } else {
                effective_bitrate_kbps
            }
            .clamp(1_500, target_max);
            if new_br != effective_bitrate_kbps {
                effective_bitrate_kbps = new_br;
                enc.set_dynamic_bitrate(new_br);
                logger::info(
                    "remote",
                    format!(
                        "自适应码率调整：{} kbps（当前丢包 {:.1}%）",
                        new_br, loss_pct
                    ),
                );
            }

            // Hardware MFT drivers often ignore live MEAN_BIT_RATE updates (log showed a 2.2 Mbps
            // target while the encoder kept emitting ~15 Mbps). If the effective target drifted far
            // from what the encoder was actually initialised with, rebuild it at the new bitrate.
            let init_br = enc.params().bitrate_kbps as f32;
            let eff = effective_bitrate_kbps as f32;
            let rebuild_down =
                eff < init_br * 0.75 && last_enc_rebuild_at.elapsed() >= Duration::from_secs(3);
            let rebuild_up =
                eff > init_br * 1.5 && last_enc_rebuild_at.elapsed() >= Duration::from_secs(12);
            if rebuild_down || rebuild_up {
                logger::info(
                    "remote",
                    format!(
                        "码率目标 {} kbps 偏离编码器实际 {} kbps，重建编码器使其真正生效",
                        effective_bitrate_kbps, init_br as u32
                    ),
                );
                last_enc_rebuild_at = Instant::now();
                encoder = None;
                need_idr = true;
                continue;
            }
        }

        // Compute effective FEC: boost to >=20% (min 3 parity) whenever a viewer recently
        // requested IDR recovery, so recovery keyframes never stall in a loss loop!
        let fec_boosted = idr_fec_boost_until
            .map(|until| Instant::now() < until)
            .unwrap_or(false);
        let effective_loss = if fec_boosted {
            cc_loss.max(2.0)
        } else {
            cc_loss
        };

        // First drain any already-finished GPU encoded packets immediately (overlapped pipeline!).
        if let Ok(ready_pkts) = enc.drain_ready() {
            if !ready_pkts.is_empty() {
                let (fec_pct, min_parity) = adaptive_fec_params(effective_loss);
                for pkt in ready_pkts {
                    stat_enc_frames += 1;
                    stat_bytes += pkt.data.len() as u64;
                    if pkt.is_idr {
                        need_idr = false;
                    }
                    let fid = frame_id;
                    frame_id = frame_id.wrapping_add(1).max(1);
                    let shards = packetize_frame_with_fec(
                        fid,
                        &pkt.data,
                        pkt.is_idr,
                        enc.params().codec,
                        fec_pct,
                        min_parity,
                    );
                    stat_pkts += shards.len() as u64;
                    for v_pid in viewers.keys() {
                        let _ = bulk_cmd_tx.send(KernelCmd::SendDataBatch {
                            dst_peer_id: v_pid.clone(),
                            class: TrafficClass::Stream,
                            payloads: shards.clone(),
                        });
                    }
                }
            }
        }

        let frame_interval = Duration::from_micros(1_000_000 / enc.params().fps.max(15) as u64);
        // Tight 2ms DXGI wait overlaps cleanly with GPU encoding: locks 60/120Hz VSync with
        // zero blocking stall and <=2ms flush latency on trailing frames!
        let acquired = match cap.acquire_frame(2) {
            Ok(f) => f,
            Err(e) => {
                logger::warn("remote", format!("抓屏异常：{e}"));
                capturer = None;
                encoder = None;
                continue;
            }
        };

        let mut tex_to_encode = None;
        if let Some(frame) = acquired {
            if let Some(shape) = frame.cursor_shape {
                let msg = RemoteControlMsg::CursorShape {
                    hash: shape.hash,
                    width: shape.width,
                    height: shape.height,
                    hot_x: shape.hot_x,
                    hot_y: shape.hot_y,
                    bgra: shape.bgra,
                };
                for v_pid in viewers.keys() {
                    send_ctrl_to(&rt_cmd_tx, v_pid, &msg);
                }
            }
            if let Some(pos) = frame.cursor_pos {
                let msg = RemoteControlMsg::CursorPos {
                    x_norm: pos.x_norm,
                    y_norm: pos.y_norm,
                    visible: pos.visible,
                };
                for v_pid in viewers.keys() {
                    send_ctrl_to(&rt_cmd_tx, v_pid, &msg);
                }
            }
            // Only cap when monitor refresh rate exceeds target stream FPS (allow 2ms VSync jitter).
            let within_fps_budget =
                last_encode_at.elapsed() + Duration::from_millis(2) >= frame_interval;
            if (frame.has_image_update && within_fps_budget) || need_idr {
                tex_to_encode = Some(frame.texture);
            }
        } else if need_idr {
            tex_to_encode = cap.last_texture();
        }

        if let Some(tex) = tex_to_encode {
            stat_cap_frames += 1;
            last_encode_at = Instant::now();
            let enc_t0 = Instant::now();
            match enc.encode_frame(&tex, need_idr) {
                Ok(pkts) => {
                    stat_enc_us += enc_t0.elapsed().as_micros() as u64;
                    let (fec_pct, min_parity) = adaptive_fec_params(effective_loss);
                    for pkt in pkts {
                        stat_enc_frames += 1;
                        stat_bytes += pkt.data.len() as u64;
                        if pkt.is_idr {
                            need_idr = false;
                        }
                        let fid = frame_id;
                        frame_id = frame_id.wrapping_add(1).max(1);
                        let shards = packetize_frame_with_fec(
                            fid,
                            &pkt.data,
                            pkt.is_idr,
                            enc.params().codec,
                            fec_pct,
                            min_parity,
                        );
                        stat_pkts += shards.len() as u64;
                        for v_pid in viewers.keys() {
                            let _ = bulk_cmd_tx.send(KernelCmd::SendDataBatch {
                                dst_peer_id: v_pid.clone(),
                                class: TrafficClass::Stream,
                                payloads: shards.clone(),
                            });
                        }
                    }
                }
                Err(e) => {
                    logger::warn("remote", format!("硬编码帧失败（重建编码器）：{e}"));
                    encoder = None;
                }
            }
        }

        if stat_at.elapsed() >= Duration::from_secs(2) {
            let secs = stat_at.elapsed().as_secs_f32().max(0.1);
            let avg_enc_ms = if stat_enc_frames > 0 {
                (stat_enc_us as f32 / stat_enc_frames as f32) / 1000.0
            } else {
                0.0
            };
            let avg_kb = if stat_enc_frames > 0 {
                (stat_bytes as f32 / stat_enc_frames as f32) / 1024.0
            } else {
                0.0
            };
            let mbps = (stat_bytes as f32 * 8.0) / secs / 1_000_000.0;
            logger::info(
                "remote-stat",
                format!(
                    "host: cap={:.0}fps enc={:.0}fps avg_enc={:.1}ms avg_frame={:.1}KB rate={:.1}Mbps pkts={:.0}/s viewers={}",
                    stat_cap_frames as f32 / secs,
                    stat_enc_frames as f32 / secs,
                    avg_enc_ms,
                    avg_kb,
                    mbps,
                    stat_pkts as f32 / secs,
                    viewers.len()
                ),
            );
            stat_at = Instant::now();
            stat_cap_frames = 0;
            stat_enc_frames = 0;
            stat_enc_us = 0;
            stat_bytes = 0;
            stat_pkts = 0;
        }
    }

    // Always notify all active viewers when host loop exits (even if stopped via stop_flag!).
    for v_pid in viewers.keys() {
        send_ctrl_to(&rt_cmd_tx, v_pid, &RemoteControlMsg::HostStopped);
    }
    host_overlay.close();
    unsafe {
        let _ = timeEndPeriod(1);
    }
}

/// Runs on the viewer/controller PC: receives `OTRV` shards directly on the viewer thread
/// (bypassing egui completely), draws fading laser annotations, and requests/releases control.
pub struct RemoteViewerSession {
    pub host_peer_id: String,
    pub host_name: String,
    pub my_name: String,
    pub params: StreamParams,
    pub control_state: ViewerControlState,
    rt_cmd_tx: UnboundedSender<KernelCmd>,
    viewer: ViewerHandle,
    ui_rx: Receiver<ViewerUiAction>,
    closed_flag: Arc<AtomicBool>,
    last_hb_at: Instant,
    pub rtt_ms: Arc<AtomicU32>,
}

impl RemoteViewerSession {
    pub fn start(
        host_peer_id: String,
        host_name: String,
        my_name: String,
        params: StreamParams,
        rt_cmd_tx: UnboundedSender<KernelCmd>,
    ) -> Self {
        let closed_flag = Arc::new(AtomicBool::new(false));
        let closed_cb = Arc::clone(&closed_flag);
        let input_tx = rt_cmd_tx.clone();
        let input_peer = host_peer_id.clone();
        let stroke_tx = rt_cmd_tx.clone();
        let stroke_peer = host_peer_id.clone();
        let idr_tx = rt_cmd_tx.clone();
        let idr_peer = host_peer_id.clone();
        let fb_tx = rt_cmd_tx.clone();
        let fb_peer = host_peer_id.clone();

        let (viewer, ui_rx) = spawn_viewer_window(
            host_name.clone(),
            params.clone(),
            move |ev: RemoteInputEvent| {
                if let Some(payload) = encode_ctrl(&RemoteControlMsg::Input(ev)) {
                    let _ = input_tx.send(KernelCmd::SendData {
                        dst_peer_id: input_peer.clone(),
                        class: TrafficClass::Realtime,
                        payload,
                    });
                }
            },
            move |seg: StrokeSeg| {
                if let Some(payload) = encode_ctrl(&RemoteControlMsg::DrawStroke {
                    x0: seg.x0,
                    y0: seg.y0,
                    x1: seg.x1,
                    y1: seg.y1,
                    color: seg.color,
                    width: seg.width,
                    ttl_ms: seg.ttl_ms,
                }) {
                    let _ = stroke_tx.send(KernelCmd::SendData {
                        dst_peer_id: stroke_peer.clone(),
                        class: TrafficClass::Realtime,
                        payload,
                    });
                }
            },
            move |reason: &'static str| {
                if let Some(payload) = encode_ctrl(&RemoteControlMsg::RequestIdr {
                    reason: reason.to_string(),
                }) {
                    let _ = idr_tx.send(KernelCmd::SendData {
                        dst_peer_id: idr_peer.clone(),
                        class: TrafficClass::Realtime,
                        payload,
                    });
                }
            },
            move |loss_permille: u16, rx_kbps: u32| {
                if let Some(payload) = encode_ctrl(&RemoteControlMsg::ViewerFeedback {
                    loss_permille,
                    rx_kbps,
                }) {
                    let _ = fb_tx.send(KernelCmd::SendData {
                        dst_peer_id: fb_peer.clone(),
                        class: TrafficClass::Realtime,
                        payload,
                    });
                }
            },
            move || {
                closed_cb.store(true, Ordering::SeqCst);
            },
        );

        if let Some(payload) = encode_ctrl(&RemoteControlMsg::StartWatch {
            params: params.clone(),
        }) {
            let _ = rt_cmd_tx.send(KernelCmd::SendData {
                dst_peer_id: host_peer_id.clone(),
                class: TrafficClass::Realtime,
                payload,
            });
        }

        Self {
            host_peer_id,
            host_name,
            my_name,
            params,
            control_state: ViewerControlState::ViewOnly,
            rt_cmd_tx,
            viewer,
            ui_rx,
            closed_flag,
            last_hb_at: Instant::now(),
            rtt_ms: Arc::new(AtomicU32::new(20)),
        }
    }

    /// Returns a lock-free fast-path dispatcher invoked directly on the tokio UDP thread
    /// so `OTRV` video shards and `DrawStroke`/`CursorShape` bypass egui completely!
    pub fn fast_video_dispatcher(&self) -> Arc<dyn Fn(&str, &[u8]) -> bool + Send + Sync> {
        let target_host = self.host_peer_id.clone();
        let v_tx = self.viewer.cmd_tx.clone();
        Arc::new(move |from_peer: &str, payload: &[u8]| {
            if from_peer != target_host {
                return false;
            }
            if payload.len() > 4 && &payload[0..4] == self::proto::REMOTE_VIDEO_MAGIC {
                let _ = v_tx.send(ViewerCmd::RawVideoShard(payload.to_vec()));
                return true;
            }
            if let Some(msg) = decode_ctrl(payload) {
                match msg {
                    RemoteControlMsg::DrawStroke {
                        x0,
                        y0,
                        x1,
                        y1,
                        color,
                        width,
                        ttl_ms,
                    } => {
                        let _ = v_tx.send(ViewerCmd::AddStroke(StrokeSeg {
                            x0,
                            y0,
                            x1,
                            y1,
                            color,
                            width,
                            ttl_ms,
                        }));
                        return true;
                    }
                    RemoteControlMsg::CursorShape {
                        width,
                        height,
                        hot_x,
                        hot_y,
                        bgra,
                        ..
                    } => {
                        let _ = v_tx.send(ViewerCmd::CursorShape {
                            width,
                            height,
                            hot_x,
                            hot_y,
                            bgra,
                        });
                        return true;
                    }
                    _ => {}
                }
            }
            false
        })
    }

    pub fn is_closed(&self) -> bool {
        self.closed_flag.load(Ordering::Relaxed)
    }

    pub fn request_control(&mut self) {
        if self.control_state != ViewerControlState::ViewOnly {
            return;
        }
        self.control_state = ViewerControlState::Requesting;
        self.viewer
            .send(ViewerCmd::SetControlState(ViewerControlState::Requesting));
        if let Some(payload) = encode_ctrl(&RemoteControlMsg::RequestControl {
            requester_name: self.my_name.clone(),
        }) {
            let _ = self.rt_cmd_tx.send(KernelCmd::SendData {
                dst_peer_id: self.host_peer_id.clone(),
                class: TrafficClass::Realtime,
                payload,
            });
        }
    }

    pub fn release_control(&mut self) {
        if self.control_state == ViewerControlState::ViewOnly {
            return;
        }
        self.control_state = ViewerControlState::ViewOnly;
        self.viewer
            .send(ViewerCmd::SetControlState(ViewerControlState::ViewOnly));
        if let Some(payload) = encode_ctrl(&RemoteControlMsg::ReleaseControl) {
            let _ = self.rt_cmd_tx.send(KernelCmd::SendData {
                dst_peer_id: self.host_peer_id.clone(),
                class: TrafficClass::Realtime,
                payload,
            });
        }
    }

    pub fn update_params(&mut self, params: StreamParams) {
        self.params = params.clone();
        self.viewer.send(ViewerCmd::ResetFec);
        if let Some(payload) = encode_ctrl(&RemoteControlMsg::UpdateParams { params }) {
            let _ = self.rt_cmd_tx.send(KernelCmd::SendData {
                dst_peer_id: self.host_peer_id.clone(),
                class: TrafficClass::Realtime,
                payload,
            });
        }
    }

    /// Returns `(keep_open, optional_status_message)`.
    pub fn handle_ctrl_from_host(&mut self, msg: RemoteControlMsg) -> (bool, Option<String>) {
        match msg {
            RemoteControlMsg::StreamStarted {
                params,
                host_max_w,
                host_max_h,
            } => {
                self.params = params.clone();
                self.viewer.send(ViewerCmd::StreamInfo {
                    params,
                    host_max_w,
                    host_max_h,
                });
                self.viewer.send(ViewerCmd::ResetFec);
                (true, None)
            }
            RemoteControlMsg::ControlGranted => {
                self.control_state = ViewerControlState::Controlling;
                self.viewer
                    .send(ViewerCmd::SetControlState(ViewerControlState::Controlling));
                (true, Some("已获得远程控制权限（已自动关闭并禁用画笔）".to_string()))
            }
            RemoteControlMsg::ControlDenied { reason } => {
                self.control_state = ViewerControlState::ViewOnly;
                self.viewer
                    .send(ViewerCmd::SetControlState(ViewerControlState::ViewOnly));
                (true, Some(reason))
            }
            RemoteControlMsg::ControlRevoked { reason } => {
                self.control_state = ViewerControlState::ViewOnly;
                self.viewer
                    .send(ViewerCmd::SetControlState(ViewerControlState::ViewOnly));
                (true, Some(reason))
            }
            RemoteControlMsg::HostStopped => {
                self.viewer.send(ViewerCmd::Close);
                (false, Some("对方已停止桌面共享".to_string()))
            }
            _ => (true, None),
        }
    }

    pub fn handle_video_shard(&mut self, packet: &[u8]) {
        self.viewer.send(ViewerCmd::RawVideoShard(packet.to_vec()));
    }

    pub fn poll_tick(&mut self, rtt_ms: Option<u32>, tx_bps: u64, rx_bps: u64, conn_mode: String) {
        let mut actions = Vec::new();
        while let Ok(act) = self.ui_rx.try_recv() {
            actions.push(act);
        }
        for act in actions {
            match act {
                ViewerUiAction::RequestControl => self.request_control(),
                ViewerUiAction::ReleaseControl => self.release_control(),
                ViewerUiAction::UpdateParams(p) => self.update_params(p),
                ViewerUiAction::Disconnect => self.closed_flag.store(true, Ordering::SeqCst),
            }
        }

        self.rtt_ms.store(rtt_ms.unwrap_or(20), Ordering::Relaxed);
        self.viewer.send(ViewerCmd::SetNetStats {
            rtt_ms,
            tx_bps,
            rx_bps,
            conn_mode,
        });
        if self.last_hb_at.elapsed() >= VIEWER_HB_INTERVAL {
            self.last_hb_at = Instant::now();
            if let Some(payload) = encode_ctrl(&RemoteControlMsg::ViewerHeartbeat) {
                let _ = self.rt_cmd_tx.send(KernelCmd::SendData {
                    dst_peer_id: self.host_peer_id.clone(),
                    class: TrafficClass::Realtime,
                    payload,
                });
            }
        }
    }

    pub fn stop(&self) {
        if self.control_state != ViewerControlState::ViewOnly {
            if let Some(payload) = encode_ctrl(&RemoteControlMsg::ReleaseControl) {
                let _ = self.rt_cmd_tx.send(KernelCmd::SendData {
                    dst_peer_id: self.host_peer_id.clone(),
                    class: TrafficClass::Realtime,
                    payload,
                });
            }
        }
        if let Some(payload) = encode_ctrl(&RemoteControlMsg::StopWatch) {
            let _ = self.rt_cmd_tx.send(KernelCmd::SendData {
                dst_peer_id: self.host_peer_id.clone(),
                class: TrafficClass::Realtime,
                payload,
            });
        }
        self.viewer.send(ViewerCmd::Close);
    }
}

impl Drop for RemoteViewerSession {
    fn drop(&mut self) {
        self.stop();
    }
}
