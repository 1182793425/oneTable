//! Pure-Rust low-latency P2P Voice Chat engine (`cpal` WASAPI + `nnnoiseless` RNNoise + NLMS AEC + 24kHz IMA-ADPCM).
//!
//! - Captures microphone via Windows WASAPI, runs 80Hz HPF -> RNNoise neural denoising -> NLMS AEC ->
//!   gain/soft-limiter -> VAD gating, encodes 20ms HD voice frames (252 B) and sends over `TrafficClass::Realtime`.
//! - Receives remote `OTVO` voice packets directly on the tokio UDP thread (`fast_sink`, zero egui overhead),
//!   decodes into per-peer adaptive jitter buffers, mixes with individual peer volumes & master volume,
//!   and feeds the mixed output back into the AEC far-end reference ring buffer.

pub mod codec;
pub mod dsp;

use std::{
    collections::{HashMap, VecDeque},
    sync::{
        atomic::{AtomicBool, AtomicU32, Ordering},
        Arc, Mutex, RwLock,
    },
    thread,
    time::{Duration, Instant},
};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use tokio::sync::mpsc::UnboundedSender;

use crate::{
    kernel::{KernelCmd, TrafficClass},
    logger,
    voice::{
        codec::{decode_voice_packet, ImaAdpcmEncoder, VOICE_FRAME_SAMPLES, VOICE_MAGIC},
        dsp::{resample_linear, CaptureDsp, PeerJitterBuffer},
    },
};

#[derive(Debug, Clone)]
pub struct VoiceSettings {
    /// Own microphone gain multiplier (`0.0..=2.0`, default `1.0`).
    pub mic_volume: f32,
    /// Master speaker output volume multiplier (`0.0..=2.0`, default `1.0`).
    pub master_volume: f32,
    /// Self microphone mute toggle.
    pub mic_muted: bool,
    /// Enable RNNoise neural noise suppression (default `true`).
    pub enable_denoise: bool,
    /// Enable NLMS Acoustic Echo Cancellation (default `true`).
    pub enable_aec: bool,
}

impl Default for VoiceSettings {
    fn default() -> Self {
        Self {
            mic_volume: 1.0,
            master_volume: 1.0,
            mic_muted: false,
            enable_denoise: true,
            enable_aec: true,
        }
    }
}

struct SharedVoiceState {
    settings: RwLock<VoiceSettings>,
    /// Per-peer output volume multiplier (`0.0..=2.0`, default `1.0`).
    peer_volumes: RwLock<HashMap<String, f32>>,
    /// Per-peer adaptive jitter buffers (written by tokio UDP fast_sink, read by playback mixer).
    jitter_bufs: Mutex<HashMap<String, PeerJitterBuffer>>,
    /// Last active voice packet timestamp per peer (for live "讲话中" UI indicator).
    peer_speaking: RwLock<HashMap<String, Instant>>,
    /// Far-end 24kHz mono reference samples written by playback mixer, read by capture AEC.
    far_ref_24k: Mutex<VecDeque<f32>>,
    /// Self speaking indicator + input level (0..1000).
    self_speaking: AtomicBool,
    self_level_x1000: AtomicU32,
    stop_flag: AtomicBool,
}

pub struct VoiceSession {
    shared: Arc<SharedVoiceState>,
    _worker: Option<thread::JoinHandle<()>>,
}

impl VoiceSession {
    pub fn start(
        rt_cmd_tx: UnboundedSender<KernelCmd>,
        initial_settings: VoiceSettings,
        initial_peer_volumes: HashMap<String, f32>,
    ) -> Result<Self, String> {
        let host = cpal::default_host();
        if host.default_output_device().is_none() && host.default_input_device().is_none() {
            return Err("未检测到可用的麦克风或扬声器设备".to_string());
        }

        let shared = Arc::new(SharedVoiceState {
            settings: RwLock::new(initial_settings),
            peer_volumes: RwLock::new(initial_peer_volumes),
            jitter_bufs: Mutex::new(HashMap::new()),
            peer_speaking: RwLock::new(HashMap::new()),
            far_ref_24k: Mutex::new(VecDeque::with_capacity(4800)),
            self_speaking: AtomicBool::new(false),
            self_level_x1000: AtomicU32::new(0),
            stop_flag: AtomicBool::new(false),
        });

        let shared_bg = Arc::clone(&shared);
        let (init_tx, init_rx) = std::sync::mpsc::channel::<Result<String, String>>();

        let handle = thread::spawn(move || {
            run_voice_worker(shared_bg, rt_cmd_tx, init_tx);
        });

        match init_rx.recv_timeout(Duration::from_secs(4)) {
            Ok(Ok(info)) => {
                logger::info("voice", info);
                Ok(Self {
                    shared,
                    _worker: Some(handle),
                })
            }
            Ok(Err(e)) => {
                shared.stop_flag.store(true, Ordering::SeqCst);
                Err(e)
            }
            Err(_) => {
                shared.stop_flag.store(true, Ordering::SeqCst);
                Err("初始化语音设备超时".to_string())
            }
        }
    }

    pub fn update_settings(&self, s: VoiceSettings) {
        if let Ok(mut g) = self.shared.settings.write() {
            *g = s;
        }
    }

    pub fn set_peer_volume(&self, peer_id: &str, vol: f32) {
        if let Ok(mut g) = self.shared.peer_volumes.write() {
            g.insert(peer_id.to_string(), vol.clamp(0.0, 2.0));
        }
    }

    pub fn is_self_speaking(&self) -> bool {
        self.shared.self_speaking.load(Ordering::Relaxed)
    }

    pub fn self_level(&self) -> f32 {
        (self.shared.self_level_x1000.load(Ordering::Relaxed) as f32) / 1000.0
    }

    pub fn is_peer_speaking(&self, peer_id: &str) -> bool {
        self.shared
            .peer_speaking
            .read()
            .ok()
            .and_then(|g| g.get(peer_id).copied())
            .map(|ts| ts.elapsed() < Duration::from_millis(350))
            .unwrap_or(false)
    }

    /// Returns a lock-free fast-path dispatcher invoked directly on the tokio UDP thread
    /// so inbound `OTVO` voice packets bypass egui completely (works cleanly in system tray!).
    pub fn fast_inbound_dispatcher(&self) -> Arc<dyn Fn(&str, &[u8]) -> bool + Send + Sync> {
        let shared = Arc::clone(&self.shared);
        Arc::new(move |from_peer: &str, payload: &[u8]| {
            if payload.len() <= 4 || &payload[0..4] != VOICE_MAGIC {
                return false;
            }
            if let Some((_seq, pcm_24k)) = decode_voice_packet(payload) {
                if let Ok(mut bufs) = shared.jitter_bufs.lock() {
                    bufs.entry(from_peer.to_string()).or_default().push(pcm_24k);
                }
                if let Ok(mut spk) = shared.peer_speaking.write() {
                    spk.insert(from_peer.to_string(), Instant::now());
                }
            }
            true
        })
    }

    pub fn stop(&self) {
        self.shared.stop_flag.store(true, Ordering::SeqCst);
        self.shared.self_speaking.store(false, Ordering::Relaxed);
    }
}

impl Drop for VoiceSession {
    fn drop(&mut self) {
        self.stop();
    }
}

fn run_voice_worker(
    shared: Arc<SharedVoiceState>,
    rt_cmd_tx: UnboundedSender<KernelCmd>,
    init_tx: std::sync::mpsc::Sender<Result<String, String>>,
) {
    #[cfg(windows)]
    unsafe {
        use windows::Win32::System::Threading::{
            GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_ABOVE_NORMAL,
        };
        let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_ABOVE_NORMAL);
    }

    let host = cpal::default_host();

    // 1. Setup Playback (Output) Stream
    let mut out_name = "无扬声器".to_string();
    let mut _out_stream: Option<cpal::Stream> = None;
    if let Some(out_dev) = host.default_output_device() {
        out_name = out_dev.name().unwrap_or_else(|_| "默认扬声器".to_string());
        if let Ok(def_cfg) = out_dev.default_output_config() {
            let out_rate = def_cfg.sample_rate().0;
            let out_ch = def_cfg.channels() as usize;
            let cfg: cpal::StreamConfig = def_cfg.into();
            let sh_out = Arc::clone(&shared);
            let mut out_fifo: VecDeque<f32> = VecDeque::with_capacity(4800);
            let mut peer_tmp = [0.0f32; VOICE_FRAME_SAMPLES];
            let mut mix_24k = [0.0f32; VOICE_FRAME_SAMPLES];

            let stream_res = out_dev.build_output_stream(
                &cfg,
                move |data: &mut [f32], _| {
                    let needed_frames = data.len() / out_ch.max(1);
                    while out_fifo.len() < needed_frames {
                        mix_24k.fill(0.0);
                        let master_vol = sh_out
                            .settings
                            .read()
                            .map(|s| s.master_volume)
                            .unwrap_or(1.0)
                            .clamp(0.0, 2.0);
                        let pvols = sh_out
                            .peer_volumes
                            .read()
                            .map(|g| g.clone())
                            .unwrap_or_default();

                        if let Ok(mut bufs) = sh_out.jitter_bufs.lock() {
                            for (pid, jb) in bufs.iter_mut() {
                                let pv = pvols.get(pid).copied().unwrap_or(1.0).clamp(0.0, 2.0);
                                if jb.pop_into(&mut peer_tmp) && pv > 0.001 {
                                    for i in 0..VOICE_FRAME_SAMPLES {
                                        mix_24k[i] += peer_tmp[i] * pv;
                                    }
                                }
                            }
                        }

                        // Apply master volume + soft limiter (tanh prevents multi-speaker clipping)
                        for s in mix_24k.iter_mut() {
                            *s = (*s * master_vol).tanh();
                        }

                        // Feed exact speaker output into AEC far-end reference ring buffer
                        if let Ok(mut far) = sh_out.far_ref_24k.lock() {
                            while far.len() > 2400 {
                                let _ = far.pop_front();
                            }
                            for &s in &mix_24k {
                                far.push_back(s);
                            }
                        }

                        // Resample 24kHz -> output device sample rate
                        let resampled = resample_linear(&mix_24k, 24_000, out_rate);
                        out_fifo.extend(resampled);
                    }

                    for frame in data.chunks_exact_mut(out_ch.max(1)) {
                        let sample = out_fifo.pop_front().unwrap_or(0.0);
                        for ch in frame.iter_mut() {
                            *ch = sample;
                        }
                    }
                },
                |err| logger::warn("voice", format!("扬声器音频流异常：{err}")),
                None,
            );
            if let Ok(s) = stream_res {
                if s.play().is_ok() {
                    _out_stream = Some(s);
                }
            }
        }
    }

    // 2. Setup Capture (Input) Stream
    let cap_ring = Arc::new(Mutex::new(VecDeque::<f32>::with_capacity(9600)));
    let mut in_name = "无麦克风（仅收听）".to_string();
    let mut _in_stream: Option<cpal::Stream> = None;
    if let Some(in_dev) = host.default_input_device() {
        in_name = in_dev.name().unwrap_or_else(|_| "默认麦克风".to_string());
        if let Ok(def_cfg) = in_dev.default_input_config() {
            let in_rate = def_cfg.sample_rate().0;
            let in_ch = def_cfg.channels() as usize;
            let cfg: cpal::StreamConfig = def_cfg.into();
            let ring_w = Arc::clone(&cap_ring);

            let stream_res = in_dev.build_input_stream(
                &cfg,
                move |data: &[f32], _| {
                    let frames = data.len() / in_ch.max(1);
                    let mut mono = Vec::with_capacity(frames);
                    for f in data.chunks_exact(in_ch.max(1)) {
                        let sum: f32 = f.iter().copied().sum();
                        mono.push(sum / (in_ch.max(1) as f32));
                    }
                    let pcm_48k = resample_linear(&mono, in_rate, 48_000);
                    if let Ok(mut q) = ring_w.lock() {
                        while q.len() > 9600 {
                            let _ = q.pop_front();
                        }
                        q.extend(pcm_48k);
                    }
                },
                |err| logger::warn("voice", format!("麦克风采集异常：{err}")),
                None,
            );
            if let Ok(s) = stream_res {
                if s.play().is_ok() {
                    _in_stream = Some(s);
                }
            }
        }
    }

    if _out_stream.is_none() && _in_stream.is_none() {
        let _ = init_tx.send(Err("无法打开任何音频设备（麦克风与扬声器均初始化失败）".to_string()));
        return;
    }

    let _ = init_tx.send(Ok(format!(
        "语音引擎已启动：输入=[{in_name}] 输出=[{out_name}] (RNNoise + NLMS AEC + 24kHz ADPCM)"
    )));

    // 3. Dedicated DSP + Encode + Broadcast Loop (20ms frames = 960 samples @ 48 kHz)
    let mut dsp = CaptureDsp::new();
    let mut encoder = ImaAdpcmEncoder::default();
    let mut seq: u32 = 1;
    let mut frame_48k = [0.0f32; 960];
    let mut far_24k = [0.0f32; 480];

    while !shared.stop_flag.load(Ordering::Relaxed) {
        let has_frame = {
            if let Ok(mut q) = cap_ring.lock() {
                if q.len() >= 960 {
                    for s in frame_48k.iter_mut() {
                        *s = q.pop_front().unwrap_or(0.0);
                    }
                    true
                } else {
                    false
                }
            } else {
                false
            }
        };

        if !has_frame {
            thread::sleep(Duration::from_millis(4));
            continue;
        }

        let settings = shared
            .settings
            .read()
            .map(|g| g.clone())
            .unwrap_or_default();

        if settings.mic_muted || settings.mic_volume <= 0.001 {
            shared.self_speaking.store(false, Ordering::Relaxed);
            shared.self_level_x1000.store(0, Ordering::Relaxed);
            continue;
        }

        // Pull matching 480-sample far-end playback reference for AEC
        far_24k.fill(0.0);
        if let Ok(mut far) = shared.far_ref_24k.lock() {
            let take = far.len().min(480);
            for i in 0..take {
                far_24k[i] = far.pop_front().unwrap_or(0.0);
            }
        }

        let (pcm_24k, is_speaking, level) = dsp.process_20ms_48k(
            &mut frame_48k,
            &far_24k,
            settings.mic_volume,
            settings.enable_denoise,
            settings.enable_aec,
        );

        shared.self_speaking.store(is_speaking, Ordering::Relaxed);
        shared
            .self_level_x1000
            .store((level * 1000.0) as u32, Ordering::Relaxed);

        if is_speaking {
            let pkt = encoder.encode_packet(seq, &pcm_24k);
            seq = seq.wrapping_add(1).max(1);
            let _ = rt_cmd_tx.send(KernelCmd::BroadcastData {
                class: TrafficClass::Realtime,
                payload: pkt,
            });
        }
    }

    drop(_in_stream);
    drop(_out_stream);
    logger::info("voice", "语音引擎已关闭");
}
