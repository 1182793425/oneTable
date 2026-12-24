//! Remote control session orchestrator (`RemoteHostSession` + `RemoteViewerSession`).
//!
//! Decoupled business shell riding purely on `oneTable`'s transport kernel:
//! - High-priority (`TrafficClass::Realtime`): `OTRC` control, mouse/keyboard input, cursor, IDR requests
//! - Streaming (`TrafficClass::Stream`): `OTRV` video + Reed-Solomon FEC shards (<= 1160 B payload)

pub mod capture;
pub mod decoder;
pub mod encoder;
pub mod fec;
pub mod input;
pub mod proto;
pub mod viewer;

use std::{
    sync::{
        atomic::{AtomicBool, AtomicU32, Ordering},
        mpsc::{self, Sender},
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
    fec::{adaptive_fec_params, packetize_frame_with_fec, RecvAction, VideoFecReceiver},
    proto::{encode_ctrl, RemoteControlMsg, RemoteInputEvent, StreamParams},
    viewer::{spawn_viewer_window, ViewerCmd, ViewerHandle},
};

enum HostCtrl {
    AttachViewer { peer_id: String, params: StreamParams },
    UpdateParams { peer_id: String, params: StreamParams },
    DetachViewer { peer_id: String },
    ForceIdr,
    UpdateLossPct(f32),
    Stop,
}

/// Runs on the shared (host) PC: DXGI capture -> GPU NV12 -> MFT HW encode -> RS FEC -> Kernel.
pub struct RemoteHostSession {
    ctrl_tx: Sender<HostCtrl>,
    stop_flag: Arc<AtomicBool>,
}

impl RemoteHostSession {
    pub fn start(
        rt_cmd_tx: UnboundedSender<KernelCmd>,
        bulk_cmd_tx: UnboundedSender<KernelCmd>,
    ) -> Self {
        let (ctrl_tx, ctrl_rx) = mpsc::channel();
        let stop_flag = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop_flag);

        thread::spawn(move || {
            #[cfg(windows)]
            run_host_loop(ctrl_rx, stop_bg, rt_cmd_tx, bulk_cmd_tx);
            #[cfg(not(windows))]
            let _ = (ctrl_rx, stop_bg, rt_cmd_tx, bulk_cmd_tx);
        });

        Self { ctrl_tx, stop_flag }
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
            RemoteControlMsg::RequestIdr { .. } => {
                let _ = self.ctrl_tx.send(HostCtrl::ForceIdr);
            }
            RemoteControlMsg::Input(ev) => {
                input::inject_input(&ev);
            }
            _ => {}
        }
    }

    pub fn update_loss_pct(&self, loss_pct: f32) {
        let _ = self.ctrl_tx.send(HostCtrl::UpdateLossPct(loss_pct));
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
fn run_host_loop(
    ctrl_rx: mpsc::Receiver<HostCtrl>,
    stop_flag: Arc<AtomicBool>,
    rt_cmd_tx: UnboundedSender<KernelCmd>,
    bulk_cmd_tx: UnboundedSender<KernelCmd>,
) {
    use crate::remote::{capture::DxgiCapturer, encoder::MftHardwareEncoder};

    let mut capturer: Option<DxgiCapturer> = None;
    let mut encoder: Option<MftHardwareEncoder> = None;
    let mut viewer_peer: Option<String> = None;
    let mut desired_params = StreamParams::default();
    let mut need_idr = false;
    let mut loss_pct: f32 = 0.0;
    let mut frame_id: u32 = 1;
    let mut last_encode_at = Instant::now();

    while !stop_flag.load(Ordering::Relaxed) {
        // Drain control messages first.
        while let Ok(cmd) = ctrl_rx.try_recv() {
            match cmd {
                HostCtrl::AttachViewer { peer_id, params } => {
                    logger::info("remote", format!("远程控制接入：{peer_id}"));
                    viewer_peer = Some(peer_id.clone());
                    desired_params = params;
                    encoder = None;
                    need_idr = true;
                    frame_id = 1;
                }
                HostCtrl::UpdateParams { peer_id, params } => {
                    if viewer_peer.as_deref() == Some(peer_id.as_str()) {
                        desired_params = params;
                        encoder = None;
                        need_idr = true;
                    }
                }
                HostCtrl::DetachViewer { peer_id } => {
                    if viewer_peer.as_deref() == Some(peer_id.as_str()) {
                        logger::info("remote", format!("远程控制断开：{peer_id}"));
                        viewer_peer = None;
                        encoder = None;
                    }
                }
                HostCtrl::ForceIdr => {
                    need_idr = true;
                }
                HostCtrl::UpdateLossPct(l) => {
                    loss_pct = l;
                }
                HostCtrl::Stop => {
                    if let Some(vp) = viewer_peer.take() {
                        if let Some(payload) = encode_ctrl(&RemoteControlMsg::HostStopped) {
                            let _ = rt_cmd_tx.send(KernelCmd::SendData {
                                dst_peer_id: vp,
                                class: TrafficClass::Realtime,
                                payload,
                            });
                        }
                    }
                    return;
                }
            }
        }

        let Some(ref target_peer) = viewer_peer else {
            // Idle while sharing is enabled but no viewer is attached (zero GPU/CPU cost).
            thread::sleep(Duration::from_millis(30));
            continue;
        };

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
            match MftHardwareEncoder::new(
                &cap.device,
                &cap.context,
                cap.width,
                cap.height,
                desired_params.clone(),
            ) {
                Ok(enc) => {
                    let negotiated = enc.params().clone();
                    if let Some(payload) = encode_ctrl(&RemoteControlMsg::StreamStarted {
                        params: negotiated,
                    }) {
                        let _ = rt_cmd_tx.send(KernelCmd::SendData {
                            dst_peer_id: target_peer.clone(),
                            class: TrafficClass::Realtime,
                            payload,
                        });
                    }
                    encoder = Some(enc);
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

        // Pace capture to requested FPS.
        let frame_interval = Duration::from_micros(1_000_000 / enc.params().fps.max(15) as u64);
        let elapsed = last_encode_at.elapsed();
        let timeout_ms = if elapsed < frame_interval {
            (frame_interval - elapsed).as_millis().min(20) as u32
        } else {
            16
        };

        let acquired = match cap.acquire_frame(timeout_ms) {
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
            // Decoupled hardware cursor shape & position sent over Realtime queue.
            if let Some(shape) = frame.cursor_shape {
                if let Some(payload) = encode_ctrl(&RemoteControlMsg::CursorShape {
                    hash: shape.hash,
                    width: shape.width,
                    height: shape.height,
                    hot_x: shape.hot_x,
                    hot_y: shape.hot_y,
                    bgra: shape.bgra,
                }) {
                    let _ = rt_cmd_tx.send(KernelCmd::SendData {
                        dst_peer_id: target_peer.clone(),
                        class: TrafficClass::Realtime,
                        payload,
                    });
                }
            }
            if let Some(pos) = frame.cursor_pos {
                if let Some(payload) = encode_ctrl(&RemoteControlMsg::CursorPos {
                    x_norm: pos.x_norm,
                    y_norm: pos.y_norm,
                    visible: pos.visible,
                }) {
                    let _ = rt_cmd_tx.send(KernelCmd::SendData {
                        dst_peer_id: target_peer.clone(),
                        class: TrafficClass::Realtime,
                        payload,
                    });
                }
            }
            if frame.has_image_update || need_idr {
                tex_to_encode = Some(frame.texture);
            }
        } else if need_idr {
            tex_to_encode = cap.last_texture();
        }

        if let Some(tex) = tex_to_encode {
            last_encode_at = Instant::now();
            match enc.encode_frame(&tex, need_idr) {
                Ok(pkts) => {
                    let (fec_pct, min_parity) = adaptive_fec_params(loss_pct);
                    for pkt in pkts {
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
                        for shard in shards {
                            let _ = bulk_cmd_tx.send(KernelCmd::SendData {
                                dst_peer_id: target_peer.clone(),
                                class: TrafficClass::Stream,
                                payload: shard,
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
    }
}

/// Runs on the controller (viewer) PC: receives `OTRV` shards -> RS FEC -> DX11 Viewer window.
pub struct RemoteViewerSession {
    pub host_peer_id: String,
    pub host_name: String,
    pub params: StreamParams,
    rt_cmd_tx: UnboundedSender<KernelCmd>,
    viewer: ViewerHandle,
    fec_rx: VideoFecReceiver,
    closed_flag: Arc<AtomicBool>,
    fps_counter: u32,
    last_stat_at: Instant,
    pub current_fps: u32,
    pub rtt_ms: Arc<AtomicU32>,
}

impl RemoteViewerSession {
    pub fn start(
        host_peer_id: String,
        host_name: String,
        params: StreamParams,
        rt_cmd_tx: UnboundedSender<KernelCmd>,
    ) -> Self {
        let closed_flag = Arc::new(AtomicBool::new(false));
        let closed_cb = Arc::clone(&closed_flag);
        let input_tx = rt_cmd_tx.clone();
        let input_peer = host_peer_id.clone();

        let title = format!("oneTable 远程控制 · {host_name}（F11 全屏）");
        let viewer = spawn_viewer_window(
            title,
            params.width,
            params.height,
            move |ev: RemoteInputEvent| {
                if let Some(payload) = encode_ctrl(&RemoteControlMsg::Input(ev)) {
                    let _ = input_tx.send(KernelCmd::SendData {
                        dst_peer_id: input_peer.clone(),
                        class: TrafficClass::Realtime,
                        payload,
                    });
                }
            },
            move || {
                closed_cb.store(true, Ordering::SeqCst);
            },
        );

        // Request host to begin streaming with desired params.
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
            params,
            rt_cmd_tx,
            viewer,
            fec_rx: VideoFecReceiver::new(),
            closed_flag,
            fps_counter: 0,
            last_stat_at: Instant::now(),
            current_fps: 0,
            rtt_ms: Arc::new(AtomicU32::new(20)),
        }
    }

    pub fn is_closed(&self) -> bool {
        self.closed_flag.load(Ordering::Relaxed)
    }

    pub fn update_params(&mut self, params: StreamParams) {
        self.params = params.clone();
        self.fec_rx.reset_for_idr();
        if let Some(payload) = encode_ctrl(&RemoteControlMsg::UpdateParams { params }) {
            let _ = self.rt_cmd_tx.send(KernelCmd::SendData {
                dst_peer_id: self.host_peer_id.clone(),
                class: TrafficClass::Realtime,
                payload,
            });
        }
    }

    pub fn toggle_fullscreen(&self) {
        self.viewer.send(ViewerCmd::ToggleFullscreen);
    }

    pub fn handle_ctrl_from_host(&mut self, msg: RemoteControlMsg) -> bool {
        match msg {
            RemoteControlMsg::StreamStarted { params } => {
                self.params = params;
                self.fec_rx.reset_for_idr();
                true
            }
            RemoteControlMsg::CursorShape {
                width,
                height,
                hot_x,
                hot_y,
                bgra,
                ..
            } => {
                self.viewer.send(ViewerCmd::CursorShape {
                    width,
                    height,
                    hot_x,
                    hot_y,
                    bgra,
                });
                true
            }
            RemoteControlMsg::HostStopped => {
                self.viewer.send(ViewerCmd::Close);
                false
            }
            _ => true,
        }
    }

    pub fn handle_video_shard(&mut self, packet: &[u8]) {
        let rtt = self.rtt_ms.load(Ordering::Relaxed);
        let actions = self.fec_rx.push_packet(packet, rtt);
        self.process_fec_actions(actions);
    }

    pub fn poll_tick(&mut self, rtt_ms: u32) {
        self.rtt_ms.store(rtt_ms, Ordering::Relaxed);
        if let Some(act) = self.fec_rx.poll_timeout(rtt_ms) {
            self.process_fec_actions(vec![act]);
        }
        if self.last_stat_at.elapsed() >= Duration::from_secs(1) {
            self.current_fps = self.fps_counter;
            self.fps_counter = 0;
            self.last_stat_at = Instant::now();
            let title = format!(
                "oneTable 远程控制 · {} · {} {}x{} · {} FPS · {} ms · FEC恢复 {}（F11 全屏）",
                self.host_name,
                self.params.codec.label(),
                self.params.width,
                self.params.height,
                self.current_fps,
                rtt_ms,
                self.fec_rx.frames_recovered_fec,
            );
            self.viewer.send(ViewerCmd::UpdateTitle(title));
        }
    }

    fn process_fec_actions(&mut self, actions: Vec<RecvAction>) {
        for act in actions {
            match act {
                RecvAction::FrameReady(frame) => {
                    self.fps_counter += 1;
                    self.viewer.send(ViewerCmd::VideoFrame {
                        codec: frame.codec,
                        data: frame.data,
                        width: self.params.width,
                        height: self.params.height,
                    });
                }
                RecvAction::NeedIdr(reason) => {
                    if let Some(payload) = encode_ctrl(&RemoteControlMsg::RequestIdr {
                        reason: reason.to_string(),
                    }) {
                        let _ = self.rt_cmd_tx.send(KernelCmd::SendData {
                            dst_peer_id: self.host_peer_id.clone(),
                            class: TrafficClass::Realtime,
                            payload,
                        });
                    }
                }
            }
        }
    }

    pub fn stop(&self) {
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
