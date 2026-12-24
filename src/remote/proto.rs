//! Wire protocol for oneTable Remote Control (`OTRC` high-priority control/input/cursor
//! and `OTRV` streaming video + Reed-Solomon FEC shards).
//!
//! Strictly fits inside `oneTable`'s 1240-byte MTU:
//! - `OTRV` header = 24 bytes
//! - `VIDEO_SHARD_PAYLOAD_MAX` = 1160 bytes
//! - Total `OTRV` payload = 1184 bytes (leaving ample room for `OTK1` + UDP/IP headers).

use serde::{Deserialize, Serialize};

pub const REMOTE_CTRL_MAGIC: &[u8; 4] = b"OTRC";
pub const REMOTE_VIDEO_MAGIC: &[u8; 4] = b"OTRV";

/// Fixed shard payload size fitting cleanly inside 1240-byte MTU without outer UDP fragmentation.
pub const VIDEO_SHARD_PAYLOAD_MAX: usize = 1160;
pub const VIDEO_SHARD_HEADER_LEN: usize = 24;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum VideoCodec {
    H264,
    H265,
}

impl VideoCodec {
    pub fn label(self) -> &'static str {
        match self {
            VideoCodec::H264 => "H.264",
            VideoCodec::H265 => "H.265",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StreamParams {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate_kbps: u32,
    pub codec: VideoCodec,
}

impl Default for StreamParams {
    fn default() -> Self {
        Self {
            width: 1920,
            height: 1080,
            fps: 60,
            bitrate_kbps: 20_000,
            codec: VideoCodec::H264,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum RemoteControlMsg {
    /// Viewer requests to attach to a sharing host with desired stream parameters.
    StartWatch { params: StreamParams },
    /// Viewer updates bitrate / fps / resolution / codec on the fly.
    UpdateParams { params: StreamParams },
    /// Viewer disconnects from remote session.
    StopWatch,
    /// Host confirms negotiated actual stream parameters & its native max monitor resolution.
    StreamStarted {
        params: StreamParams,
        #[serde(default)]
        host_max_w: u32,
        #[serde(default)]
        host_max_h: u32,
    },
    /// Host stopped sharing desktop.
    HostStopped,
    /// Viewer requests an immediate IDR keyframe (on start or unrecoverable packet loss).
    RequestIdr { reason: String },
    /// Viewer heartbeat (every 2s) so host can detect crashed/disconnected viewers & release control lock.
    ViewerHeartbeat,
    /// Viewer -> host (1 Hz): REAL video-path quality (frames lost this second in permille and the
    /// received video bitrate). Lets the host steer bitrate/FEC from the actual receiver view
    /// instead of guessing from unrelated heartbeat-ping loss.
    ViewerFeedback { loss_permille: u16, rx_kbps: u32 },
    /// Viewer requests exclusive control permission (only one controller allowed).
    RequestControl { requester_name: String },
    /// Controller voluntarily releases control permission.
    ReleaseControl,
    /// Host grants exclusive control permission to this viewer.
    ControlGranted,
    /// Host denies a control request (rejected by host or already held by someone else).
    ControlDenied { reason: String },
    /// Host revokes active control permission.
    ControlRevoked { reason: String },
    /// Collaborative fading pen stroke in normalized [0.0..1.0] coordinates.
    DrawStroke {
        x0: f32,
        y0: f32,
        x1: f32,
        y1: f32,
        color: [u8; 3],
        width: f32,
        ttl_ms: u32,
    },
    /// Mouse/keyboard input injected on the host (ignored unless sender holds exclusive control).
    Input(RemoteInputEvent),
    /// Hardware cursor position/visibility update (high-priority, decoupled from video frames).
    CursorPos {
        x_norm: f32,
        y_norm: f32,
        visible: bool,
    },
    /// Hardware cursor bitmap shape update (sent only when hash changes).
    CursorShape {
        hash: u64,
        width: u32,
        height: u32,
        hot_x: u32,
        hot_y: u32,
        /// Premultiplied/straight BGRA 32bpp bitmap (`width * height * 4` bytes).
        bgra: Vec<u8>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum RemoteInputEvent {
    MouseMoveAbs { x_norm: f32, y_norm: f32 },
    MouseButton { button: u8, down: bool },
    MouseWheel { delta_y: i16, delta_x: i16 },
    Key { vk: u16, scan: u16, extended: bool, down: bool },
}

pub fn encode_ctrl(msg: &RemoteControlMsg) -> Option<Vec<u8>> {
    let json = serde_json::to_vec(msg).ok()?;
    let mut out = Vec::with_capacity(4 + json.len());
    out.extend_from_slice(REMOTE_CTRL_MAGIC);
    out.extend_from_slice(&json);
    Some(out)
}

pub fn decode_ctrl(payload: &[u8]) -> Option<RemoteControlMsg> {
    if payload.len() <= 4 || &payload[0..4] != REMOTE_CTRL_MAGIC {
        return None;
    }
    serde_json::from_slice(&payload[4..]).ok()
}

pub const VFLAG_IDR: u8 = 0x01;
pub const VFLAG_PARITY: u8 = 0x02;
pub const VFLAG_CODEC_H265: u8 = 0x04;

/// Compact 24-byte binary header for `OTRV` video/FEC shards:
/// - `[0..4]`   magic `"OTRV"`
/// - `[4..8]`   `frame_id: u32` (big-endian)
/// - `[8]`      `block_idx: u8` (0..block_count)
/// - `[9]`      `block_count: u8` (1..=4)
/// - `[10..12]` `shard_idx: u16` (0..data_shards for data, data_shards..total for parity)
/// - `[12..14]` `data_shards: u16`
/// - `[14..16]` `parity_shards: u16`
/// - `[16..20]` `frame_len: u32` (exact unpadded Annex B frame byte length)
/// - `[20]`     `flags: u8` (`VFLAG_IDR | VFLAG_PARITY | VFLAG_CODEC_H265`)
/// - `[21]`     reserved
/// - `[22..24]` `shard_size: u16` (fixed shard size for this FEC block, <= `VIDEO_SHARD_PAYLOAD_MAX`)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VideoShardHeader {
    pub frame_id: u32,
    pub block_idx: u8,
    pub block_count: u8,
    pub shard_idx: u16,
    pub data_shards: u16,
    pub parity_shards: u16,
    pub frame_len: u32,
    pub flags: u8,
    pub shard_size: u16,
}

impl VideoShardHeader {
    pub fn encode_into(&self, dst: &mut Vec<u8>) {
        dst.extend_from_slice(REMOTE_VIDEO_MAGIC);
        dst.extend_from_slice(&self.frame_id.to_be_bytes());
        dst.push(self.block_idx);
        dst.push(self.block_count);
        dst.extend_from_slice(&self.shard_idx.to_be_bytes());
        dst.extend_from_slice(&self.data_shards.to_be_bytes());
        dst.extend_from_slice(&self.parity_shards.to_be_bytes());
        dst.extend_from_slice(&self.frame_len.to_be_bytes());
        dst.push(self.flags);
        dst.push(0);
        dst.extend_from_slice(&self.shard_size.to_be_bytes());
    }

    pub fn decode(buf: &[u8]) -> Option<(Self, &[u8])> {
        if buf.len() < VIDEO_SHARD_HEADER_LEN || &buf[0..4] != REMOTE_VIDEO_MAGIC {
            return None;
        }
        let hdr = Self {
            frame_id: u32::from_be_bytes([buf[4], buf[5], buf[6], buf[7]]),
            block_idx: buf[8],
            block_count: buf[9],
            shard_idx: u16::from_be_bytes([buf[10], buf[11]]),
            data_shards: u16::from_be_bytes([buf[12], buf[13]]),
            parity_shards: u16::from_be_bytes([buf[14], buf[15]]),
            frame_len: u32::from_be_bytes([buf[16], buf[17], buf[18], buf[19]]),
            flags: buf[20],
            shard_size: u16::from_be_bytes([buf[22], buf[23]]),
        };
        Some((hdr, &buf[VIDEO_SHARD_HEADER_LEN..]))
    }
}
