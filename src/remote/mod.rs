pub mod capture;
pub mod dxgi;
pub mod hw_codec;
pub mod input;

use std::collections::HashMap;

use serde::{Deserialize, Serialize};

pub const CHUNK_PAYLOAD_SIZE: usize = 1360;

/// Packet discriminator inside `KernelEvent::DataReceived` payloads for remote control.
pub const PKT_FRAME_CHUNK: u8 = 0x10;
pub const PKT_CONTROL_JSON: u8 = 0x11;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ResolutionPreset {
    Native,
    P1080,
    P720,
    P540,
}

impl ResolutionPreset {
    pub const ALL: [Self; 4] = [Self::Native, Self::P1080, Self::P720, Self::P540];

    pub fn label(self) -> &'static str {
        match self {
            Self::Native => "原画",
            Self::P1080 => "1080p",
            Self::P720 => "720p",
            Self::P540 => "540p",
        }
    }

    pub fn max_height(self) -> Option<u32> {
        match self {
            Self::Native => None,
            Self::P1080 => Some(1080),
            Self::P720 => Some(720),
            Self::P540 => Some(540),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteConfig {
    pub resolution: ResolutionPreset,
    pub fps: u32,
    /// Target video bitrate cap in Mbps (maps to JPEG quality & frame budget).
    pub bitrate_mbps: u32,
}

impl Default for RemoteConfig {
    fn default() -> Self {
        Self {
            resolution: ResolutionPreset::P1080,
            fps: 60,
            bitrate_mbps: 30,
        }
    }
}

impl RemoteConfig {
    pub const FPS_OPTIONS: [u32; 5] = [15, 30, 60, 90, 120];
    pub const BITRATE_OPTIONS: [u32; 6] = [4, 8, 16, 30, 50, 80];

    /// Maps target bitrate (Mbps) & FPS into a crisp JPEG quality (35..=92).
    pub fn jpeg_quality(&self) -> u8 {
        let bytes_per_frame = (self.bitrate_mbps as f32 * 125_000.0) / self.fps.max(1) as f32;
        if bytes_per_frame >= 140_000.0 {
            92
        } else if bytes_per_frame >= 90_000.0 {
            85
        } else if bytes_per_frame >= 55_000.0 {
            76
        } else if bytes_per_frame >= 32_000.0 {
            64
        } else if bytes_per_frame >= 18_000.0 {
            50
        } else {
            38
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum ControlMsg {
    SetConfig(RemoteConfig),
    StartShare,
    StopShare,
    MouseMove { nx: f32, ny: f32 },
    MouseButton { button: u8, down: bool }, // 0=left, 1=right, 2=middle
    MouseWheel { delta_y: f32 },
    Key { vk: u16, down: bool },
    FileOffer {
        id: u64,
        name: String,
        size: u64,
        port: u16,
    },
    FileReject {
        id: u64,
    },
    /// Announces a direct TCP low-latency video stream port (`codec`: "jpeg" | "hevc" | "av1" | "h264").
    StreamOffer {
        port: u16,
        codec: String,
        capture: String,
        #[serde(default)]
        width: u32,
        #[serde(default)]
        height: u32,
    },
}

pub fn encode_control(msg: &ControlMsg) -> Vec<u8> {
    let json = serde_json::to_vec(msg).unwrap_or_default();
    let mut out = Vec::with_capacity(1 + json.len());
    out.push(PKT_CONTROL_JSON);
    out.extend_from_slice(&json);
    out
}

pub fn decode_control(payload: &[u8]) -> Option<ControlMsg> {
    if payload.first().copied() != Some(PKT_CONTROL_JSON) {
        return None;
    }
    serde_json::from_slice(&payload[1..]).ok()
}

/// Chunk header: [PKT_FRAME_CHUNK, frame_id(u32 BE), idx(u16 BE), total(u16 BE), bytes...]
pub fn split_frame_chunks(frame_id: u32, jpeg: &[u8]) -> Vec<Vec<u8>> {
    let total = jpeg.len().div_ceil(CHUNK_PAYLOAD_SIZE).max(1);
    if total > u16::MAX as usize {
        return Vec::new();
    }
    let mut out = Vec::with_capacity(total);
    for (idx, chunk) in jpeg.chunks(CHUNK_PAYLOAD_SIZE).enumerate() {
        let mut pkt = Vec::with_capacity(9 + chunk.len());
        pkt.push(PKT_FRAME_CHUNK);
        pkt.extend_from_slice(&frame_id.to_be_bytes());
        pkt.extend_from_slice(&(idx as u16).to_be_bytes());
        pkt.extend_from_slice(&(total as u16).to_be_bytes());
        pkt.extend_from_slice(chunk);
        out.push(pkt);
    }
    out
}

struct PartialFrame {
    total: usize,
    received: usize,
    chunks: Vec<Option<Vec<u8>>>,
}

#[derive(Default)]
pub struct FrameReassembler {
    latest_done_id: u32,
    pending: HashMap<u32, PartialFrame>,
}

impl FrameReassembler {
    /// Feeds a raw packet payload; returns `Some(jpeg_bytes)` when a complete frame arrives.
    pub fn push(&mut self, payload: &[u8]) -> Option<Vec<u8>> {
        if payload.len() < 9 || payload[0] != PKT_FRAME_CHUNK {
            return None;
        }
        let frame_id = u32::from_be_bytes(payload[1..5].try_into().ok()?);
        let idx = u16::from_be_bytes(payload[5..7].try_into().ok()?) as usize;
        let total = u16::from_be_bytes(payload[7..9].try_into().ok()?) as usize;
        if total == 0 || idx >= total || frame_id < self.latest_done_id {
            return None;
        }

        // Drop old incomplete frames so we never accumulate stale latency.
        if self.pending.len() > 3 {
            let min_keep = frame_id.saturating_sub(2);
            self.pending.retain(|id, _| *id >= min_keep);
        }

        let entry = self.pending.entry(frame_id).or_insert_with(|| PartialFrame {
            total,
            received: 0,
            chunks: vec![None; total],
        });
        if entry.total != total {
            return None;
        }
        if entry.chunks[idx].is_none() {
            entry.chunks[idx] = Some(payload[9..].to_vec());
            entry.received += 1;
        }
        if entry.received == entry.total {
            let done = self.pending.remove(&frame_id)?;
            self.latest_done_id = frame_id;
            self.pending.retain(|id, _| *id > frame_id);
            let mut full = Vec::with_capacity(done.total * CHUNK_PAYLOAD_SIZE);
            for c in done.chunks.into_iter().flatten() {
                full.extend_from_slice(&c);
            }
            return Some(full);
        }
        None
    }
}
