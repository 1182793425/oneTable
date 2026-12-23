use std::{
    io::{Read, Write},
    net::{IpAddr, SocketAddr, TcpStream},
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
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
        capture::{BgraOutcome, CaptureOutcome, CaptureSession},
        encode_control,
        hw_codec::{
            detect_best_hw_encoder, has_ffmpeg, read_exact_or_eof, CodecKind, HwDecoderPipe,
            HwEncoderPipe,
        },
        split_frame_chunks, ControlMsg, FrameReassembler, RemoteConfig,
    },
};

#[cfg(windows)]
fn tune_stream_tcp(stream: &TcpStream) {
    use std::os::windows::io::AsRawSocket;
    use windows_sys::Win32::Networking::WinSock::{setsockopt, SOL_SOCKET, SO_RCVBUF, SO_SNDBUF};
    let raw = stream.as_raw_socket() as usize;
    let buf_size: i32 = 4 * 1024 * 1024;
    unsafe {
        setsockopt(
            raw,
            SOL_SOCKET,
            SO_SNDBUF,
            &buf_size as *const i32 as *const u8,
            std::mem::size_of::<i32>() as i32,
        );
        setsockopt(
            raw,
            SOL_SOCKET,
            SO_RCVBUF,
            &buf_size as *const i32 as *const u8,
            std::mem::size_of::<i32>() as i32,
        );
    }
    let _ = stream.set_nodelay(true);
}

#[cfg(not(windows))]
fn tune_stream_tcp(stream: &TcpStream) {
    let _ = stream.set_nodelay(true);
}

fn target_dims(src_w: u32, src_h: u32, cfg: RemoteConfig) -> (u32, u32) {
    match cfg.resolution.max_height() {
        Some(max_h) if src_h > max_h => {
            let dh = max_h & !1;
            let dw = ((src_w as f32) * (dh as f32 / src_h as f32)).round() as u32;
            ((dw & !1).max(2), dh.max(2))
        }
        _ => ((src_w & !1).max(2), (src_h & !1).max(2)),
    }
}

/// Background screen-sharing sender:
/// - Captures via DXGI Desktop Duplication (< 1 ms GPU capture, skips static frames).
/// - Uses **real GPU hardware H.265 / AV1 / H.264** (`NVENC` / `QSV` / `AMF`) over direct TCP
///   when `ffmpeg` + hardware encoder are available.
/// - Automatically falls back to `DXGI · JPEG · TCP` or UDP chunks if unavailable.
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

        let tcp_listener = crate::kernel::engine::bind_dual_tcp_listener().ok();
        let tcp_port = tcp_listener
            .as_ref()
            .and_then(|l| l.local_addr().ok())
            .map(|a| a.port())
            .unwrap_or(0);
        if let Some(ref l) = tcp_listener {
            let _ = l.set_nonblocking(true);
        }

        // Notify peer immediately so they see the clickable screen-share badge without waiting.
        send_control(&kernel_tx, &target_peer_id, &ControlMsg::StartShare);

        let cfg_t = Arc::clone(&cfg);
        let stop_t = Arc::clone(&stop_flag);
        let dst = target_peer_id.clone();

        thread::spawn(move || {
            let Some(mut session) = CaptureSession::new() else {
                return;
            };
            let capture_label = session.backend_label().to_string();
            let hw_spec = if tcp_port > 0 {
                detect_best_hw_encoder()
            } else {
                None
            };
            let (init_w, init_h) = session.current_dimensions();
            let (dst_w, dst_h) = target_dims(init_w, init_h, initial_cfg);

            if tcp_port > 0 {
                let codec_str = hw_spec
                    .as_ref()
                    .map(|h| h.kind.as_str())
                    .unwrap_or(CodecKind::Jpeg.as_str())
                    .to_string();
                send_control(
                    &kernel_tx,
                    &dst,
                    &ControlMsg::StreamOffer {
                        port: tcp_port,
                        codec: codec_str,
                        capture: capture_label.clone(),
                        width: dst_w,
                        height: dst_h,
                    },
                );
            }

            // Active hardware encoder pipe + TCP pump when a viewer connects and hw_spec is Some
            let mut tcp_client: Option<TcpStream> = None;
            let mut hw_pipe: Option<HwEncoderPipe> = None;
            let mut last_hw_cfg = initial_cfg;
            let mut frame_id: u32 = 1;
            let mut ema_bytes_per_sec: f32 = 0.0;
            let mut dynamic_quality: Option<u8> = None;

            while !stop_t.load(Ordering::Relaxed) {
                let tick_start = Instant::now();
                let current_cfg = cfg_t.lock().map(|g| *g).unwrap_or_default();
                let frame_interval =
                    Duration::from_secs_f64(1.0 / current_cfg.fps.max(1) as f64);

                // Accept direct TCP viewer if one connects
                if tcp_client.is_none() && hw_pipe.is_none() {
                    if let Some(ref l) = tcp_listener {
                        if let Ok((s, _)) = l.accept() {
                            let _ = s.set_nonblocking(false);
                            let _ = s.set_write_timeout(Some(Duration::from_millis(500)));
                            tune_stream_tcp(&s);
                            tcp_client = Some(s);
                        }
                    }
                }

                // Real hardware H.265 / AV1 / H.264 path over direct TCP
                if let Some(ref spec) = hw_spec {
                    let (sw, sh) = session.current_dimensions();
                    let (tw, th) = target_dims(sw, sh, current_cfg);

                    let need_restart = hw_pipe.as_ref().map_or(false, |p| {
                        p.src_w != sw
                            || p.src_h != sh
                            || p.dst_w != tw
                            || p.dst_h != th
                            || p.fps != current_cfg.fps
                            || p.bitrate_mbps != current_cfg.bitrate_mbps
                    });
                    if need_restart {
                        hw_pipe = None;
                        last_hw_cfg = current_cfg;
                    }

                    // Spawn hardware encoder once a TCP viewer has connected
                    if hw_pipe.is_none() {
                        if let Some(mut stream) = tcp_client.take() {
                            if let Some(mut pipe) = HwEncoderPipe::spawn(
                                spec.clone(),
                                sw,
                                sh,
                                tw,
                                th,
                                current_cfg.fps,
                                current_cfg.bitrate_mbps,
                            ) {
                                if let Some(mut enc_out) = pipe.stdout.take() {
                                    let stop_pump = Arc::clone(&stop_t);
                                    thread::spawn(move || {
                                        let mut buf = vec![0u8; 64 * 1024];
                                        while !stop_pump.load(Ordering::Relaxed) {
                                            match enc_out.read(&mut buf) {
                                                Ok(0) => break,
                                                Ok(n) => {
                                                    if stream.write_all(&buf[..n]).is_err() {
                                                        break;
                                                    }
                                                }
                                                Err(_) => break,
                                            }
                                        }
                                    });
                                }
                                last_hw_cfg = current_cfg;
                                hw_pipe = Some(pipe);
                            }
                        }
                    }

                    if let Some(ref mut pipe) = hw_pipe {
                        match session.capture_bgra() {
                            BgraOutcome::Frame { data, .. } => {
                                if !pipe.write_bgra(data) {
                                    // Viewer disconnected or pipe closed; wait for next TCP accept
                                    hw_pipe = None;
                                }
                            }
                            BgraOutcome::Unchanged => {
                                // Still sleep frame interval cleanly
                            }
                            BgraOutcome::Failed => {}
                        }
                        let _ = last_hw_cfg;
                        pace_frame(tick_start, frame_interval);
                        continue;
                    }

                    // No viewer connected yet — stay idle lightly so we don't burn CPU
                    thread::sleep(Duration::from_millis(40));
                    continue;
                }

                // Fallback path: DXGI + JPEG over direct TCP (or UDP chunks)
                match session.capture_jpeg(current_cfg, dynamic_quality) {
                    CaptureOutcome::Frame(jpeg) => {
                        let jpeg_len = jpeg.len();
                        let mut sent_tcp = false;
                        if let Some(ref mut s) = tcp_client {
                            let len_hdr = (jpeg_len as u32).to_le_bytes();
                            if s.write_all(&len_hdr).is_ok() && s.write_all(jpeg).is_ok() {
                                sent_tcp = true;
                            } else {
                                tcp_client = None;
                            }
                        }

                        if !sent_tcp {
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
                        }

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
                    CaptureOutcome::Unchanged => {}
                    CaptureOutcome::Failed => {}
                }

                pace_frame(tick_start, frame_interval);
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

fn pace_frame(tick_start: Instant, frame_interval: Duration) {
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

struct DecodedFrame {
    image: egui::ColorImage,
    decode_ms: u32,
}

/// Active viewer state with off-thread latest-frame-only decoder for both
/// real hardware H.265/AV1/H.264 TCP streams and JPEG fallback.
pub struct RemoteViewer {
    pub from_peer_id: String,
    pub peer_name: String,
    pub cfg: RemoteConfig,
    pub control_enabled: bool,
    pub fullscreen: bool,
    pub transport_label: String,
    pub reassembler: FrameReassembler,
    pub texture: Option<egui::TextureHandle>,
    pub frame_size: [usize; 2],
    decode_queue: Arc<(Mutex<Option<Vec<u8>>>, Condvar)>,
    decoded_slot: Arc<Mutex<Option<DecodedFrame>>>,
    stop_flag: Arc<AtomicBool>,
    tcp_bytes: Arc<AtomicU64>,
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
        stream_offer: Option<(IpAddr, u16, String, String, u32, u32)>,
    ) -> Self {
        let decode_queue = Arc::new((Mutex::new(None::<Vec<u8>>), Condvar::new()));
        let decoded_slot = Arc::new(Mutex::new(None::<DecodedFrame>));
        let stop_flag = Arc::new(AtomicBool::new(false));
        let tcp_bytes = Arc::new(AtomicU64::new(0));

        let mut transport_label = "UDP".to_string();

        let use_hw_stream = stream_offer
            .as_ref()
            .map(|(_, _, codec, _, w, h)| {
                let kind = CodecKind::from_str_lossy(codec);
                kind != CodecKind::Jpeg && *w >= 2 && *h >= 2 && has_ffmpeg()
            })
            .unwrap_or(false);

        if use_hw_stream {
            if let Some((ip, port, codec, capture, w, h)) = stream_offer {
                let kind = CodecKind::from_str_lossy(&codec);
                transport_label = format!("{capture} · {} · TCP", kind.label());

                let out_t = Arc::clone(&decoded_slot);
                let stop_t = Arc::clone(&stop_flag);
                let bytes_t = Arc::clone(&tcp_bytes);
                let ctx_dec = ctx.clone();

                thread::spawn(move || {
                    let addr = SocketAddr::new(ip, port);
                    let Ok(mut stream) =
                        TcpStream::connect_timeout(&addr, Duration::from_secs(4))
                    else {
                        return;
                    };
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                    tune_stream_tcp(&stream);

                    let Some(mut dec) = HwDecoderPipe::spawn(kind, w, h) else {
                        return;
                    };
                    let (Some(mut dec_in), Some(mut dec_out)) = (dec.stdin.take(), dec.stdout.take())
                    else {
                        return;
                    };

                    // Pump TCP -> ffmpeg decoder stdin
                    let stop_in = Arc::clone(&stop_t);
                    thread::spawn(move || {
                        let mut net_buf = vec![0u8; 64 * 1024];
                        while !stop_in.load(Ordering::Relaxed) {
                            match stream.read(&mut net_buf) {
                                Ok(0) => break,
                                Ok(n) => {
                                    bytes_t.fetch_add(n as u64, Ordering::Relaxed);
                                    if dec_in.write_all(&net_buf[..n]).is_err() {
                                        break;
                                    }
                                }
                                Err(_) => break,
                            }
                        }
                    });

                    // Read decoded RGBA frames -> overwrite latest-frame slot
                    let frame_bytes = (w as usize) * (h as usize) * 4;
                    let mut rgba_buf = vec![0u8; frame_bytes];
                    while !stop_t.load(Ordering::Relaxed) {
                        let t0 = Instant::now();
                        if !read_exact_or_eof(&mut dec_out, &mut rgba_buf) {
                            break;
                        }
                        let color = egui::ColorImage::from_rgba_unmultiplied(
                            [w as usize, h as usize],
                            &rgba_buf,
                        );
                        let decode_ms = t0.elapsed().as_millis() as u32;
                        if let Ok(mut out) = out_t.lock() {
                            *out = Some(DecodedFrame {
                                image: color,
                                decode_ms,
                            });
                        }
                        ctx_dec.request_repaint();
                    }
                    // Keep `dec` alive until reader loop exits
                    drop(dec);
                });
            }
        } else {
            // Off-thread latest-frame-only JPEG decoder (fallback)
            let q_t = Arc::clone(&decode_queue);
            let out_t = Arc::clone(&decoded_slot);
            let stop_t = Arc::clone(&stop_flag);
            let ctx_dec = ctx.clone();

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
                            let color =
                                egui::ColorImage::from_rgba_unmultiplied(size, rgba.as_raw());
                            let decode_ms = t0.elapsed().as_millis() as u32;
                            if let Ok(mut out) = out_t.lock() {
                                *out = Some(DecodedFrame {
                                    image: color,
                                    decode_ms,
                                });
                            }
                            ctx_dec.request_repaint();
                        }
                    }
                }
            });

            if let Some((ip, port, codec, capture, _, _)) = stream_offer {
                let c_label = CodecKind::from_str_lossy(&codec).label();
                transport_label = format!("{capture} · {c_label} · TCP");
                let q_tcp = Arc::clone(&decode_queue);
                let stop_tcp = Arc::clone(&stop_flag);
                let bytes_tcp = Arc::clone(&tcp_bytes);
                thread::spawn(move || {
                    let addr = SocketAddr::new(ip, port);
                    let Ok(mut stream) =
                        TcpStream::connect_timeout(&addr, Duration::from_secs(3))
                    else {
                        return;
                    };
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                    tune_stream_tcp(&stream);

                    let mut len_buf = [0u8; 4];
                    while !stop_tcp.load(Ordering::Relaxed) {
                        if stream.read_exact(&mut len_buf).is_err() {
                            break;
                        }
                        let len = u32::from_le_bytes(len_buf) as usize;
                        if len == 0 || len > 16 * 1024 * 1024 {
                            break;
                        }
                        let mut frame = vec![0u8; len];
                        if stream.read_exact(&mut frame).is_err() {
                            break;
                        }
                        bytes_tcp.fetch_add((len + 4) as u64, Ordering::Relaxed);
                        let (lock, cvar) = &*q_tcp;
                        if let Ok(mut guard) = lock.lock() {
                            *guard = Some(frame);
                            cvar.notify_one();
                        }
                    }
                });
            }
        }

        Self {
            from_peer_id,
            peer_name,
            cfg,
            control_enabled: true,
            fullscreen: false,
            transport_label,
            reassembler: FrameReassembler::default(),
            texture: None,
            frame_size: [1920, 1080],
            decode_queue,
            decoded_slot,
            stop_flag,
            tcp_bytes,
            fps_counter: 0,
            bytes_counter: 0,
            last_stat_at: Instant::now(),
            live_fps: 0,
            live_kbps: 0,
            live_decode_ms: 0,
        }
    }

    pub fn push_chunk(&mut self, payload: &[u8]) {
        self.bytes_counter += payload.len() as u64;
        if let Some(jpeg) = self.reassembler.push(payload) {
            let (lock, cvar) = &*self.decode_queue;
            if let Ok(mut guard) = lock.lock() {
                *guard = Some(jpeg);
                cvar.notify_one();
            }
        }
    }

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
            let tcp_b = self.tcp_bytes.swap(0, Ordering::Relaxed);
            let total_b = self.bytes_counter + tcp_b;
            self.live_fps = (self.fps_counter as f32 / secs).round() as u32;
            self.live_kbps = ((total_b as f32 * 8.0) / 1000.0 / secs).round() as u32;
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
