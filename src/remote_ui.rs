use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::Sender,
        Arc, Mutex,
    },
    thread,
    time::{Duration, Instant},
};

use eframe::egui;

use crate::{
    kernel::{frame::TrafficClass, KernelCmd},
    remote::{capture, encode_control, split_frame_chunks, ControlMsg, FrameReassembler, RemoteConfig},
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

        let cfg_t = Arc::clone(&cfg);
        let stop_t = Arc::clone(&stop_flag);
        let dst = target_peer_id.clone();

        thread::spawn(move || {
            let mut frame_id: u32 = 1;
            let mut window_start = Instant::now();
            let mut window_bytes: usize = 0;

            while !stop_t.load(Ordering::Relaxed) {
                let tick_start = Instant::now();
                let current_cfg = cfg_t.lock().map(|g| *g).unwrap_or_default();
                let frame_interval =
                    Duration::from_secs_f64(1.0 / current_cfg.fps.max(1) as f64);

                // Simple 1-second bitrate pacing budget
                if window_start.elapsed() >= Duration::from_secs(1) {
                    window_start = Instant::now();
                    window_bytes = 0;
                }
                let budget_bytes = (current_cfg.bitrate_mbps as usize) * 125_000;
                if window_bytes < budget_bytes {
                    if let Some((jpeg, _w, _h)) = capture::capture_screen_jpeg(current_cfg) {
                        let chunks = split_frame_chunks(frame_id, &jpeg);
                        frame_id = frame_id.wrapping_add(1);
                        window_bytes += jpeg.len();
                        for c in chunks {
                            if kernel_tx
                                .send(KernelCmd::SendData {
                                    dst_peer_id: dst.clone(),
                                    class: TrafficClass::Stream,
                                    payload: c,
                                })
                                .is_err()
                            {
                                return;
                            }
                        }
                    }
                }

                let spent = tick_start.elapsed();
                if spent < frame_interval {
                    thread::sleep(frame_interval - spent);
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

/// Active viewer state for rendering a remote peer's screen & sending mouse/keyboard events.
pub struct RemoteViewer {
    pub from_peer_id: String,
    pub peer_name: String,
    pub cfg: RemoteConfig,
    pub control_enabled: bool,
    pub reassembler: FrameReassembler,
    pub texture: Option<egui::TextureHandle>,
    pub frame_size: [usize; 2],
    fps_counter: u32,
    bytes_counter: u64,
    last_stat_at: Instant,
    pub live_fps: u32,
    pub live_kbps: u32,
}

impl RemoteViewer {
    pub fn new(from_peer_id: String, peer_name: String, cfg: RemoteConfig) -> Self {
        Self {
            from_peer_id,
            peer_name,
            cfg,
            control_enabled: true,
            reassembler: FrameReassembler::default(),
            texture: None,
            frame_size: [1280, 720],
            fps_counter: 0,
            bytes_counter: 0,
            last_stat_at: Instant::now(),
            live_fps: 0,
            live_kbps: 0,
        }
    }

    pub fn push_chunk(&mut self, ctx: &egui::Context, payload: &[u8]) {
        self.bytes_counter += payload.len() as u64;
        if let Some(jpeg) = self.reassembler.push(payload) {
            if let Ok(img) = image::load_from_memory_with_format(&jpeg, image::ImageFormat::Jpeg) {
                let rgba = img.to_rgba8();
                let size = [rgba.width() as usize, rgba.height() as usize];
                self.frame_size = size;
                let color = egui::ColorImage::from_rgba_unmultiplied(size, rgba.as_raw());
                match &mut self.texture {
                    Some(tex) => tex.set(color, egui::TextureOptions::LINEAR),
                    None => {
                        self.texture = Some(ctx.load_texture(
                            "remote_screen_tex",
                            color,
                            egui::TextureOptions::LINEAR,
                        ));
                    }
                }
                self.fps_counter += 1;
            }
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
        Key::ArrowLeft => 0x25,
        Key::ArrowUp => 0x26,
        Key::ArrowRight => 0x27,
        Key::ArrowDown => 0x28,
        Key::Home => 0x24,
        Key::End => 0x23,
        Key::PageUp => 0x21,
        Key::PageDown => 0x22,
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
