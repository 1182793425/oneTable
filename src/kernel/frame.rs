//! Core binary frame wire format for the oneTable smart transport kernel.
//!
//! Layout (little-endian / network-friendly fixed header):
//! ```text
//! [0..4]   magic = b"OTK1"
//! [4]      version = 1
//! [5]      kind (Ping=1, Pong=2, Data=3, Relay=4)
//! [6]      traffic_class (Control=0, Realtime=1, Stream=2, Bulk=3)
//! [7]      flags (reserved for future FEC / encryption / compression bits)
//! [8..16]  seq (u64 big-endian)
//! [16]     src_len (u8, max 64)
//! [17..]   src_peer_id bytes
//! [..]     dst_len (u8, max 64)
//! [..]     dst_peer_id bytes
//! [..]     payload bytes
//! ```

pub const MAGIC: &[u8; 4] = b"OTK1";
pub const VERSION: u8 = 1;
pub const MAX_PEER_ID_LEN: usize = 64;

/// Scheduling priority / routing policy class for every packet entering the kernel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum TrafficClass {
    /// Heartbeats, RTT probes, routing updates (highest priority, never chunked).
    Control = 0,
    /// Virtual LAN game packets, gamepads, voice frames (lowest latency path).
    Realtime = 1,
    /// Screen share / live video stripes (multi-tree fan-out ready).
    Stream = 2,
    /// Large files / mods (Swarm chunking & bandwidth aggregation ready).
    Bulk = 3,
}

impl TrafficClass {
    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(Self::Control),
            1 => Some(Self::Realtime),
            2 => Some(Self::Stream),
            3 => Some(Self::Bulk),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum FrameKind {
    Ping = 1,
    Pong = 2,
    /// Opaque service payload delivered directly to the destination peer.
    Data = 3,
    /// Envelope forwarded by an intermediate relay peer without inspecting payload.
    Relay = 4,
}

impl FrameKind {
    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            1 => Some(Self::Ping),
            2 => Some(Self::Pong),
            3 => Some(Self::Data),
            4 => Some(Self::Relay),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    pub kind: FrameKind,
    pub class: TrafficClass,
    pub flags: u8,
    pub seq: u64,
    pub src: String,
    pub dst: String,
    pub payload: Vec<u8>,
}

impl Frame {
    /// Zero-allocation encoder that writes directly into a reusable scratch buffer.
    pub fn encode_into(
        kind: FrameKind,
        class: TrafficClass,
        flags: u8,
        seq: u64,
        src: &str,
        dst: &str,
        payload: &[u8],
        out: &mut Vec<u8>,
    ) {
        let src_b = src.as_bytes();
        let src_len = src_b.len().min(MAX_PEER_ID_LEN);
        let dst_b = dst.as_bytes();
        let dst_len = dst_b.len().min(MAX_PEER_ID_LEN);

        out.clear();
        out.reserve(18 + src_len + dst_len + payload.len());
        out.extend_from_slice(MAGIC);
        out.push(VERSION);
        out.push(kind as u8);
        out.push(class as u8);
        out.push(flags);
        out.extend_from_slice(&seq.to_be_bytes());
        out.push(src_len as u8);
        out.extend_from_slice(&src_b[..src_len]);
        out.push(dst_len as u8);
        out.extend_from_slice(&dst_b[..dst_len]);
        out.extend_from_slice(payload);
    }

    pub fn encode(&self) -> Vec<u8> {
        let mut buf = Vec::new();
        Self::encode_into(
            self.kind,
            self.class,
            self.flags,
            self.seq,
            &self.src,
            &self.dst,
            &self.payload,
            &mut buf,
        );
        buf
    }

    pub fn decode(data: &[u8]) -> Option<Self> {
        if data.len() < 18 || &data[0..4] != MAGIC || data[4] != VERSION {
            return None;
        }
        let kind = FrameKind::from_u8(data[5])?;
        let class = TrafficClass::from_u8(data[6])?;
        let flags = data[7];
        let seq = u64::from_be_bytes(data[8..16].try_into().ok()?);

        let mut pos = 16;
        let src_len = data[pos] as usize;
        pos += 1;
        if pos + src_len + 1 > data.len() {
            return None;
        }
        let src = String::from_utf8(data[pos..pos + src_len].to_vec()).ok()?;
        pos += src_len;

        let dst_len = data[pos] as usize;
        pos += 1;
        if pos + dst_len > data.len() {
            return None;
        }
        let dst = String::from_utf8(data[pos..pos + dst_len].to_vec()).ok()?;
        pos += dst_len;

        let payload = data[pos..].to_vec();
        Some(Self {
            kind,
            class,
            flags,
            seq,
            src,
            dst,
            payload,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_roundtrip() {
        let f = Frame {
            kind: FrameKind::Data,
            class: TrafficClass::Realtime,
            flags: 0x05,
            seq: 42_007,
            src: "peer-a".to_string(),
            dst: "peer-b".to_string(),
            payload: b"hello-onetable".to_vec(),
        };
        let bytes = f.encode();
        let decoded = Frame::decode(&bytes).expect("decode should succeed");
        assert_eq!(f, decoded);
    }

    #[test]
    fn frame_rejects_bad_magic() {
        assert!(Frame::decode(b"XXXX1234567890123456").is_none());
    }
}
