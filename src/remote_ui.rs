use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::Sender,
        Arc, Condvar, Mutex,
    },
    thread,
    time::{Duration, Instant},
};

use eframe::egui;

use crate::{
    kernel::{frame::TrafficClass, KernelCmd},
    remote::{
        capture::CaptureSession, encode_control, split_frame_chunks, ControlMsg, FrameReassembler,
        RemoteConfig,
    },
};

/// Background screen-sharing sender tied to a single target peer.
pub struct ShareSender {
    pub target_peer_id: String,
    pub cfg: Arc<Mutex<RemoteConfig>>,
    stop_flag: Arc<AtomicBool>,
}

impl ShareSender {
    pub fn start(
        target_peer_id: String,
        initial_cfg: RemoteConfig,
        kernel_tx: Sender<KernelCmd>,
    ) -> Self {
        let cfg = Arc::new(Mutex::new(initial_cfg));
        let stop_flag = Arc::new(AtomicBool::new(false));

        // Notify peer immediately so they see the clickable screen-share icon without waiting.
        send_control(&kernel_tx, &target_peer_id, &ControlMsg::StartShare);

        let cfg_t = Arc::clone(&cfg);
        let stop_t = Arc::clone(&stop_flag);
        let dst = target_peer_id.clone();

        thread::spawn(move || {
            let Some(mut session) = CaptureSession::new() else {
                return;
            };
            let mut frame_id: u32 = 1;
            let mut ema_bytes_per_sec: f32 = 0.0;
            let mut dynamic_quality: Option<u8> = None;

            while !stop_t.load(Ordering::Relaxed) {
                let tick_start = Instant::now();
                let current_cfg = cfg_t.lock().map(|g| *g).unwrap_or_default();
                let frame_interval =
                    Duration::from_secs_f64(1.0 / current_cfg.fps.max(1) as f64);

                if let Some(jpeg) = session.capture_jpeg(current_cfg, dynamic_quality) {
                    let jpeg_len = jpeg.len();
                    let chunks = split_frame_chunks(frame_id, jpeg);
                    frame_id = frame_id.wrapping_add(1);

                    if !chunks.is_empty()
                        && kernel_tx
                            .send(KernelCmd::SendDataBatch {
                                dst_peer_id: dst.clone(),
                                class: TrafficClass::Stream,
                                payloads: chunks,
                            })
                            .is_err()
                    {
                        return;
                    }

                    // Smooth adaptive JPEG quality pacing (never freezes the stream mid-second!).
                    let target_bps = current_cfg.bitrate_mbps as f32 * 125_000.0;
                    let inst_bps = jpeg_len as f32 * current_cfg.fps.max(1) as f32;
                    ema_bytes_per_sec = if ema_bytes_per_sec == 0.0 {
                        inst_bps
                    } else {
                        ema_bytes_per_sec * 0.8 + inst_bps * 0.2
                    };
                    let base_q = current_cfg.jpeg_quality() as i32;
                    let cur_q = dynamic_quality.unwrap_or(base_q as u8) as i32;
                    if ema_bytes_per_sec > target_bps * 1.15 && cur_q > 32 {
                        dynamic_quality = Some((cur_q - 4).max(32) as u8);
                    } else if ema_bytes_per_sec < target_bps * 0.85 && cur_q < base_q {
                        dynamic_quality = Some((cur_q + 3).min(base_q) as u8);
                    } else if cur_q > base_q {
                        dynamic_quality = Some(base_q as u8);
                    }
                }

                // Accurate frame pacing: sleep coarse interval, yield final sub-millisecond tail.
                loop {
                    let spent = tick_start.elapsed();
                    if spent >= frame_interval {
                        break;
                    }
                    let remain = frame_interval - spent;
                    if remain > Duration::from_millis(2) {
                        thread::sleep(remain - Duration::from_millis(1));
                    } else {
                        thread::yield_now();
                    }
                }
            }
        });

        Self {
            target_peer_id,
            cfg,
            stop_flag,
        }
    }

    pub fn update_config(&self, next: RemoteConfig) {
        if let Ok(mut g) = self.cfg.lock() {
            *g = next;
        }
    }

    pub fn stop(&self) {
        self.stop_flag.store(true, Ordering::Relaxed);
    }
}

impl Drop for ShareSender {
    fn drop(&mut self) {
        self.stop();
    }
}

struct DecodedFrame {
    image: egui::ColorImage,
    decode_ms: u32,
}

/// Active viewer state with an off-thread latest-frame-only JPEG decoder.
pub struct RemoteViewer {
    pub from_peer_id: String,
    pub peer_name: String,
    pub cfg: RemoteConfig,
    pub control_enabled: bool,
    pub fullscreen: bool,
    pub reassembler: FrameReassembler,
    pub texture: Option<egui::TextureHandle>,
    pub frame_size: [usize; 2],
    decode_queue: Arc<(Mutex<Option<Vec<u8>>>, Condvar)>,
    decoded_slot: Arc<Mutex<Option<DecodedFrame>>>,
    stop_flag: Arc<AtomicBool>,
    fps_counter: u32,
    bytes_counter: u64,
    last_stat_at: Instant,
    pub live_fps: u32,
    pub live_kbps: u32,
    pub live_decode_ms: u32,
}

impl RemoteViewer {
    pub fn new(
        from_peer_id: String,
        peer_name: String,
        cfg: RemoteConfig,
        ctx: egui::Context,
    ) -> Self {
        let decode_queue = Arc::new((Mutex::new(None::<Vec<u8>>), Condvar::new()));
        let decoded_slot = Arc::new(Mutex::new(None::<DecodedFrame>));
        let stop_flag = Arc::new(AtomicBool::new(false));

        let q_t = Arc::clone(&decode_queue);
        let out_t = Arc::clone(&decoded_slot);
        let stop_t = Arc::clone(&stop_flag);

        thread::spawn(move || {
            let (lock, cvar) = &*q_t;
            loop {
                let jpeg = {
                    let Ok(mut guard) = lock.lock() else {
                        return;
                    };
                    while guard.is_none() && !stop_t.load(Ordering::Relaxed) {
                        guard = match cvar.wait(guard) {
                            Ok(g) => g,
                            Err(_) => return,
                        };
                    }
                    if stop_t.load(Ordering::Relaxed) {
                        return;
                    }
                    guard.take()
                };

                if let Some(bytes) = jpeg {
                    let t0 = Instant::now();
                    if let Ok(img) =
                        image::load_from_memory_with_format(&bytes, image::ImageFormat::Jpeg)
                    {
                        let rgba = img.to_rgba8();
                        let size = [rgba.width() as usize, rgba.height() as usize];
                        let color = egui::ColorImage::from_rgba_unmultiplied(size, rgba.as_raw());
                        let decode_ms = t0.elapsed().as_millis() as u32;
                        if let Ok(mut out) = out_t.lock() {
                            *out = Some(DecodedFrame {
                                image: color,
                                decode_ms,
                            });
                        }
                        ctx.request_repaint();
                    }
                }
            }
        });

        Self {
            from_peer_id,
            peer_name,
            cfg,
            control_enabled: true,
            fullscreen: false,
            reassembler: FrameReassembler::default(),
            texture: None,
            frame_size: [1920, 1080],
            decode_queue,
            decoded_slot,
            stop_flag,
            fps_counter: 0,
            bytes_counter: 0,
            last_stat_at: Instant::now(),
            live_fps: 0,
            live_kbps: 0,
            live_decode_ms: 0,
        }
    }

    /// Reassembles incoming UDP chunk payloads and hands only the newest complete frame
    /// to the background decoder thread (zero UI blocking!).
    pub fn push_chunk(&mut self, payload: &[u8]) {
        self.bytes_counter += payload.len() as u64;
        if let Some(jpeg) = self.reassembler.push(payload) {
            let (lock, cvar) = &*self.decode_queue;
            if let Ok(mut guard) = lock.lock() {
                *guard = Some(jpeg); // overwrite stale frame if decoder is busy
                cvar.notify_one();
            }
        }
    }

    /// Uploads the latest decoded frame (if any) to the GPU texture and updates FPS/bitrate stats.
    pub fn poll_decoded_frame(&mut self, ctx: &egui::Context) {
        let next = self.decoded_slot.lock().ok().and_then(|mut g| g.take());
        if let Some(frame) = next {
            self.frame_size = frame.image.size;
            self.live_decode_ms = frame.decode_ms;
            match &mut self.texture {
                Some(tex) => tex.set(frame.image, egui::TextureOptions::LINEAR),
                None => {
                    self.texture = Some(ctx.load_texture(
                        "remote_screen_tex",
                        frame.image,
                        egui::TextureOptions::LINEAR,
                    ));
                }
            }
            self.fps_counter += 1;
        }

        let elapsed = self.last_stat_at.elapsed();
        if elapsed >= Duration::from_secs(1) {
            let secs = elapsed.as_secs_f32().max(0.1);
            self.live_fps = (self.fps_counter as f32 / secs).round() as u32;
            self.live_kbps = ((self.bytes_counter as f32 * 8.0) / 1000.0 / secs).round() as u32;
            self.fps_counter = 0;
            self.bytes_counter = 0;
            self.last_stat_at = Instant::now();
        }
    }
}

impl Drop for RemoteViewer {
    fn drop(&mut self) {
        self.stop_flag.store(true, Ordering::Relaxed);
        let (_, cvar) = &*self.decode_queue;
        cvar.notify_all();
    }
}

pub fn send_control(kernel_tx: &Sender<KernelCmd>, dst_peer_id: &str, msg: &ControlMsg) {
    let _ = kernel_tx.send(KernelCmd::SendData {
        dst_peer_id: dst_peer_id.to_string(),
        class: TrafficClass::Realtime,
        payload: encode_control(msg),
    });
}

/// Maps common `egui::Key` values to Windows Virtual-Key codes (`VK_*`).
pub fn egui_key_to_vk(key: egui::Key) -> Option<u16> {
    use egui::Key;
    Some(match key {
        Key::A => 0x41,
        Key::B => 0x42,
        Key::C => 0x43,
        Key::D => 0x44,
        Key::E => 0x45,
        Key::F => 0x46,
        Key::G => 0x47,
        Key::H => 0x48,
        Key::I => 0x49,
        Key::J => 0x4A,
        Key::K => 0x4B,
        Key::L => 0x4C,
        Key::M => 0x4D,
        Key::N => 0x4E,
        Key::O => 0x4F,
        Key::P => 0x50,
        Key::Q => 0x51,
        Key::R => 0x52,
        Key::S => 0x53,
        Key::T => 0x54,
        Key::U => 0x55,
        Key::V => 0x56,
        Key::W => 0x57,
        Key::X => 0x58,
        Key::Y => 0x59,
        Key::Z => 0x5A,
        Key::Num0 => 0x30,
        Key::Num1 => 0x31,
        Key::Num2 => 0x32,
        Key::Num3 => 0x33,
        Key::Num4 => 0x34,
        Key::Num5 => 0x35,
        Key::Num6 => 0x36,
        Key::Num7 => 0x37,
        Key::Num8 => 0x38,
        Key::Num9 => 0x39,
        Key::Space => 0x20,
        Key::Enter => 0x0D,
        Key::Escape => 0x1B,
        Key::Backspace => 0x08,
        Key::Tab => 0x09,
        Key::Delete => 0x2E,
        Key::Insert => 0x2D,
        Key::ArrowLeft => 0x25,
        Key::ArrowUp => 0x26,
        Key::ArrowRight => 0x27,
        Key::ArrowDown => 0x28,
        Key::Home => 0x24,
        Key::End => 0x23,
        Key::PageUp => 0x21,
        Key::PageDown => 0x22,
        Key::Minus => 0xBD,
        Key::Equals => 0xBB,
        Key::Comma => 0xBC,
        Key::Period => 0xBE,
        Key::Slash => 0xBF,
        Key::Backslash => 0xDC,
        Key::Semicolon => 0xBA,
        Key::Quote => 0xDE,
        Key::OpenBracket => 0xDB,
        Key::CloseBracket => 0xDD,
        Key::Backtick => 0xC0,
        Key::F1 => 0x70,
        Key::F2 => 0x71,
        Key::F3 => 0x72,
        Key::F4 => 0x73,
        Key::F5 => 0x74,
        Key::F6 => 0x75,
        Key::F7 => 0x76,
        Key::F8 => 0x77,
        Key::F9 => 0x78,
        Key::F10 => 0x79,
        Key::F11 => 0x7A,
        Key::F12 => 0x7B,
        _ => return None,
    })
}
