//! Real hardware H.265 (HEVC) / AV1 / H.264 encode & decode pipes via `ffmpeg`.
//!
//! Automatically detects the best working GPU hardware encoder on the host machine
//! (NVIDIA NVENC, Intel Quick Sync Video, AMD AMF) and streams ultra-low-latency
//! Annex-B H.265/H.264 (or IVF AV1) over the direct TCP video channel.
//! Falls back transparently to `DXGI + JPEG` if `ffmpeg` is absent.

use std::{
    io::{Read, Write},
    process::{Child, ChildStdin, ChildStdout, Command, Stdio},
};

#[cfg(windows)]
use std::os::windows::process::CommandExt;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CodecKind {
    Av1,
    Hevc,
    H264,
    Jpeg,
}

impl CodecKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Av1 => "av1",
            Self::Hevc => "hevc",
            Self::H264 => "h264",
            Self::Jpeg => "jpeg",
        }
    }

    pub fn from_str_lossy(s: &str) -> Self {
        match s {
            "av1" => Self::Av1,
            "hevc" => Self::Hevc,
            "h264" => Self::H264,
            _ => Self::Jpeg,
        }
    }

    pub fn container_fmt(self) -> &'static str {
        match self {
            Self::Av1 => "ivf",
            Self::Hevc => "hevc",
            Self::H264 => "h264",
            Self::Jpeg => "mjpeg",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Av1 => "AV1 硬件",
            Self::Hevc => "H.265 硬件",
            Self::H264 => "H.264 硬件",
            Self::Jpeg => "JPEG",
        }
    }
}

#[derive(Debug, Clone)]
pub struct HwEncoderSpec {
    pub kind: CodecKind,
    pub ffmpeg_encoder: &'static str,
}

fn hidden_cmd(program: &str) -> Command {
    let mut cmd = Command::new(program);
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);
    cmd
}

/// Checks if `ffmpeg` is present in `PATH`.
pub fn has_ffmpeg() -> bool {
    hidden_cmd("ffmpeg")
        .args(["-version"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

/// Probes `ffmpeg -encoders` once to discover the best GPU hardware encoder available.
/// Priority: AV1 -> HEVC (H.265) -> H.264 across NVENC / QSV / AMF.
pub fn detect_best_hw_encoder() -> Option<HwEncoderSpec> {
    let out = hidden_cmd("ffmpeg")
        .args(["-hide_banner", "-encoders"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);

    let candidates: &[(CodecKind, &'static str)] = &[
        (CodecKind::Av1, "av1_nvenc"),
        (CodecKind::Av1, "av1_qsv"),
        (CodecKind::Av1, "av1_amf"),
        (CodecKind::Hevc, "hevc_nvenc"),
        (CodecKind::Hevc, "hevc_qsv"),
        (CodecKind::Hevc, "hevc_amf"),
        (CodecKind::H264, "h264_nvenc"),
        (CodecKind::H264, "h264_qsv"),
        (CodecKind::H264, "h264_amf"),
    ];

    for &(kind, name) in candidates {
        if text.contains(name) && probe_encoder_usable(name) {
            return Some(HwEncoderSpec {
                kind,
                ffmpeg_encoder: name,
            });
        }
    }
    None
}

fn probe_encoder_usable(encoder: &str) -> bool {
    let status = hidden_cmd("ffmpeg")
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-f",
            "lavfi",
            "-i",
            "color=c=black:s=256x256:r=30:d=0.05",
            "-frames:v",
            "1",
            "-c:v",
            encoder,
            "-f",
            "null",
            "-",
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    status.map(|s| s.success()).unwrap_or(false)
}

/// Persistent zero-latency hardware encoder subprocess: BGRA stdin -> Annex-B/IVF stdout.
pub struct HwEncoderPipe {
    pub spec: HwEncoderSpec,
    pub src_w: u32,
    pub src_h: u32,
    pub dst_w: u32,
    pub dst_h: u32,
    pub fps: u32,
    pub bitrate_mbps: u32,
    child: Child,
    stdin: Option<ChildStdin>,
    pub stdout: Option<ChildStdout>,
}

impl HwEncoderPipe {
    pub fn spawn(
        spec: HwEncoderSpec,
        src_w: u32,
        src_h: u32,
        dst_w: u32,
        dst_h: u32,
        fps: u32,
        bitrate_mbps: u32,
    ) -> Option<Self> {
        let fps = fps.max(1);
        let br = format!("{}M", bitrate_mbps.max(2));
        let gop = fps.to_string();
        let src_sz = format!("{src_w}x{src_h}");
        let fps_s = fps.to_string();

        let vf = if dst_w != src_w || dst_h != src_h {
            format!("scale={dst_w}:{dst_h}:flags=fast_bilinear,format=nv12")
        } else {
            "format=nv12".to_string()
        };

        let mut args: Vec<String> = vec![
            "-hide_banner".into(),
            "-loglevel".into(),
            "error".into(),
            "-fflags".into(),
            "nobuffer".into(),
            "-f".into(),
            "rawvideo".into(),
            "-pix_fmt".into(),
            "bgra".into(),
            "-s".into(),
            src_sz,
            "-r".into(),
            fps_s,
            "-i".into(),
            "pipe:0".into(),
            "-vf".into(),
            vf,
            "-an".into(),
            "-c:v".into(),
            spec.ffmpeg_encoder.into(),
        ];

        if spec.ffmpeg_encoder.ends_with("_qsv") {
            args.extend([
                "-preset".into(),
                "veryfast".into(),
                "-low_power".into(),
                "1".into(),
                "-async_depth".into(),
                "1".into(),
                "-bf".into(),
                "0".into(),
                "-g".into(),
                gop,
                "-b:v".into(),
                br.clone(),
                "-maxrate".into(),
                br.clone(),
                "-bufsize".into(),
                br,
            ]);
        } else if spec.ffmpeg_encoder.ends_with("_nvenc") {
            args.extend([
                "-preset".into(),
                "p1".into(),
                "-tune".into(),
                "ull".into(),
                "-zerolatency".into(),
                "1".into(),
                "-bf".into(),
                "0".into(),
                "-g".into(),
                gop,
                "-rc".into(),
                "cbr".into(),
                "-b:v".into(),
                br.clone(),
                "-maxrate".into(),
                br.clone(),
                "-bufsize".into(),
                br,
            ]);
        } else {
            // AMD AMF
            args.extend([
                "-quality".into(),
                "speed".into(),
                "-usage".into(),
                "ultralowlatency".into(),
                "-bf".into(),
                "0".into(),
                "-g".into(),
                gop,
                "-rc".into(),
                "cbr".into(),
                "-b:v".into(),
                br,
            ]);
        }

        args.extend([
            "-flush_packets".into(),
            "1".into(),
            "-f".into(),
            spec.kind.container_fmt().into(),
            "pipe:1".into(),
        ]);

        let mut child = hidden_cmd("ffmpeg")
            .args(&args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .ok()?;

        let stdin = child.stdin.take();
        let stdout = child.stdout.take();

        Some(Self {
            spec,
            src_w,
            src_h,
            dst_w,
            dst_h,
            fps,
            bitrate_mbps,
            child,
            stdin,
            stdout,
        })
    }

    pub fn write_bgra(&mut self, bgra: &[u8]) -> bool {
        let Some(ref mut stdin) = self.stdin else {
            return false;
        };
        stdin.write_all(bgra).is_ok()
    }
}

impl Drop for HwEncoderPipe {
    fn drop(&mut self) {
        self.stdin.take();
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Persistent low-latency decoder subprocess: Annex-B/IVF stdin -> tightly packed RGBA stdout.
pub struct HwDecoderPipe {
    child: Child,
    pub stdin: Option<ChildStdin>,
    pub stdout: Option<ChildStdout>,
}

impl HwDecoderPipe {
    pub fn spawn(kind: CodecKind, width: u32, height: u32) -> Option<Self> {
        let scale_vf = format!("scale={width}:{height}:flags=fast_bilinear");
        let mut child = hidden_cmd("ffmpeg")
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-flags",
                "low_delay",
                "-fflags",
                "nobuffer",
                "-f",
                kind.container_fmt(),
                "-i",
                "pipe:0",
                "-vf",
                &scale_vf,
                "-f",
                "rawvideo",
                "-pix_fmt",
                "rgba",
                "pipe:1",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .ok()?;

        let stdin = child.stdin.take();
        let stdout = child.stdout.take();

        Some(Self {
            child,
            stdin,
            stdout,
        })
    }
}

impl Drop for HwDecoderPipe {
    fn drop(&mut self) {
        self.stdin.take();
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Helper to read an exact buffer size cleanly from a pipe.
pub fn read_exact_or_eof(reader: &mut impl Read, buf: &mut [u8]) -> bool {
    let mut off = 0;
    while off < buf.len() {
        match reader.read(&mut buf[off..]) {
            Ok(0) => return false,
            Ok(n) => off += n,
            Err(_) => return false,
        }
    }
    true
}
