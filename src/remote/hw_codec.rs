//! Hardware H.265 (HEVC) / AV1 / H.264 video codec probe & low-latency pipe helpers.
//!
//! Automatically detects available GPU encoders via `ffmpeg` when present on the machine
//! (NVIDIA NVENC, Intel Quick Sync Video, AMD AMF) while keeping `oneTable.exe` tiny with
//! zero bundled DLLs. Falls back cleanly to `DXGI + fast JPEG over TCP` when unavailable.

use std::process::Command;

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

/// Runs a tiny 1-frame synthetic null encode to verify the GPU actually supports the encoder.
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
        .status();
    status.map(|s| s.success()).unwrap_or(false)
}
