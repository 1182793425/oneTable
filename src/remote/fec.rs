//! Video packetization, Reed-Solomon FEC (`reed-solomon-simd`), and receiver reassembly
//! inspired by Sunshine (`stream.cpp`) and moonlight-common-c (`RtpVideoQueue.c` / `VideoDepacketizer.c`).
//!
//! Key guarantees:
//! - Every shard strictly fits within `VIDEO_SHARD_PAYLOAD_MAX` (1160 B, even-aligned for RS-SIMD)
//!   so outer UDP packets never fragment across the 1240 B MTU.
//! - Fast path: if all `data_shards` arrive in-order, the frame is delivered immediately without
//!   waiting for parity shards.
//! - Recovery path: if packets are dropped and total received (data + parity) >= `data_shards`,
//!   missing data shards are reconstructed in-place via `reed-solomon-simd`.
//! - Congestion-safe IDR requests: on unrecoverable loss, enters `waiting_for_idr` and throttles
//!   `RequestIdr` based on RTT so loss bursts never trigger IDR storms.

use std::{
    collections::{BTreeMap, HashMap},
    time::{Duration, Instant},
};

use super::proto::{
    VideoCodec, VideoShardHeader, VFLAG_CODEC_H265, VFLAG_IDR, VFLAG_PARITY,
    VIDEO_SHARD_HEADER_LEN, VIDEO_SHARD_PAYLOAD_MAX,
};

const MAX_FEC_BLOCKS: usize = 4;
const MAX_SHARDS_PER_BLOCK: usize = 200;

/// Chooses adaptive FEC percentage and minimum parity shards based on kernel EWMA loss_pct.
/// On clean lossless LAN (`loss_pct < 0.1%`), disables parity overhead completely for maximum FPS & minimum latency.
pub fn adaptive_fec_params(loss_pct: f32) -> (u32, usize) {
    if loss_pct >= 5.0 {
        (30, 3)
    } else if loss_pct >= 1.5 {
        (20, 2)
    } else if loss_pct >= 0.1 {
        (10, 1)
    } else {
        (0, 0)
    }
}

/// Encodes one compressed Annex B video frame into `OTRV` UDP packets (data + RS parity shards).
pub fn packetize_frame_with_fec(
    frame_id: u32,
    frame_bytes: &[u8],
    is_idr: bool,
    codec: VideoCodec,
    fec_pct: u32,
    min_parity: usize,
) -> Vec<Vec<u8>> {
    if frame_bytes.is_empty() {
        return Vec::new();
    }

    // `reed-solomon-simd` requires shard length to be a non-zero multiple of 2 bytes.
    let shard_size = VIDEO_SHARD_PAYLOAD_MAX & !1;
    let total_data_shards = frame_bytes.len().div_ceil(shard_size);
    let block_count = total_data_shards
        .div_ceil(MAX_SHARDS_PER_BLOCK)
        .clamp(1, MAX_FEC_BLOCKS);

    let mut base_flags = 0u8;
    if is_idr {
        base_flags |= VFLAG_IDR;
    }
    if codec == VideoCodec::H265 {
        base_flags |= VFLAG_CODEC_H265;
    }

    let shards_per_block = total_data_shards.div_ceil(block_count);
    let mut out_packets = Vec::with_capacity(total_data_shards + block_count * 8);

    for block_idx in 0..block_count {
        let start_shard = block_idx * shards_per_block;
        if start_shard >= total_data_shards {
            break;
        }
        let end_shard = (start_shard + shards_per_block).min(total_data_shards);
        let data_shards = end_shard - start_shard;

        // Build padded fixed-size data shards for this block.
        let mut data_bufs: Vec<Vec<u8>> = Vec::with_capacity(data_shards);
        for s in start_shard..end_shard {
            let byte_off = s * shard_size;
            let byte_end = (byte_off + shard_size).min(frame_bytes.len());
            let mut shard = vec![0u8; shard_size];
            let copy_len = byte_end - byte_off;
            shard[..copy_len].copy_from_slice(&frame_bytes[byte_off..byte_end]);
            data_bufs.push(shard);
        }

        let parity_shards = if fec_pct == 0 || data_shards > MAX_SHARDS_PER_BLOCK {
            0
        } else {
            let p = ((data_shards * fec_pct as usize) + 99) / 100;
            p.max(min_parity).min(data_shards.max(4)).min(64)
        };

        let parity_bufs: Vec<Vec<u8>> = if parity_shards > 0 {
            let refs: Vec<&[u8]> = data_bufs.iter().map(|v| v.as_slice()).collect();
            match reed_solomon_simd::encode(data_shards, parity_shards, &refs) {
                Ok(p) => p,
                Err(_) => Vec::new(),
            }
        } else {
            Vec::new()
        };
        let actual_parity = parity_bufs.len();

        // Emit data packets
        for (i, shard) in data_bufs.iter().enumerate() {
            let hdr = VideoShardHeader {
                frame_id,
                block_idx: block_idx as u8,
                block_count: block_count as u8,
                shard_idx: i as u16,
                data_shards: data_shards as u16,
                parity_shards: actual_parity as u16,
                frame_len: frame_bytes.len() as u32,
                flags: base_flags,
                shard_size: shard_size as u16,
            };
            let mut pkt = Vec::with_capacity(VIDEO_SHARD_HEADER_LEN + shard.len());
            hdr.encode_into(&mut pkt);
            pkt.extend_from_slice(shard);
            out_packets.push(pkt);
        }

        // Emit parity packets
        for (i, shard) in parity_bufs.iter().enumerate() {
            let hdr = VideoShardHeader {
                frame_id,
                block_idx: block_idx as u8,
                block_count: block_count as u8,
                shard_idx: (data_shards + i) as u16,
                data_shards: data_shards as u16,
                parity_shards: actual_parity as u16,
                frame_len: frame_bytes.len() as u32,
                flags: base_flags | VFLAG_PARITY,
                shard_size: shard_size as u16,
            };
            let mut pkt = Vec::with_capacity(VIDEO_SHARD_HEADER_LEN + shard.len());
            hdr.encode_into(&mut pkt);
            pkt.extend_from_slice(shard);
            out_packets.push(pkt);
        }
    }

    out_packets
}

#[derive(Debug, Clone)]
pub struct ReassembledFrame {
    pub frame_id: u32,
    pub is_idr: bool,
    pub codec: VideoCodec,
    pub data: Vec<u8>,
    pub fec_recovered: bool,
}

#[derive(Debug, Clone)]
pub enum RecvAction {
    /// Complete frame ready to submit to hardware decoder.
    FrameReady(ReassembledFrame),
    /// Unrecoverable loss detected; caller should send `RequestIdr` over high-priority channel.
    NeedIdr(&'static str),
}

struct BlockState {
    data_shards: usize,
    parity_shards: usize,
    shard_size: usize,
    data: HashMap<usize, Vec<u8>>,
    parity: HashMap<usize, Vec<u8>>,
    completed: Option<Vec<u8>>,
    recovered: bool,
}

impl BlockState {
    fn new(data_shards: usize, parity_shards: usize, shard_size: usize) -> Self {
        Self {
            data_shards,
            parity_shards,
            shard_size,
            data: HashMap::with_capacity(data_shards),
            parity: HashMap::with_capacity(parity_shards),
            completed: None,
            recovered: false,
        }
    }

    fn insert(&mut self, shard_idx: usize, is_parity: bool, bytes: &[u8]) {
        if self.completed.is_some() {
            return;
        }
        let mut padded = vec![0u8; self.shard_size];
        let copy_len = bytes.len().min(self.shard_size);
        padded[..copy_len].copy_from_slice(&bytes[..copy_len]);

        if is_parity {
            if let Some(p_idx) = shard_idx.checked_sub(self.data_shards) {
                if p_idx < self.parity_shards {
                    self.parity.entry(p_idx).or_insert(padded);
                }
            }
        } else if shard_idx < self.data_shards {
            self.data.entry(shard_idx).or_insert(padded);
        }

        // Fast path: all data shards arrived (no RS work needed).
        if self.data.len() == self.data_shards {
            let mut joined = Vec::with_capacity(self.data_shards * self.shard_size);
            for i in 0..self.data_shards {
                if let Some(s) = self.data.get(&i) {
                    joined.extend_from_slice(s);
                }
            }
            self.completed = Some(joined);
            return;
        }

        // FEC recovery path: enough total shards (data + parity) arrived.
        if self.parity_shards > 0 && self.data.len() + self.parity.len() >= self.data_shards {
            let orig: Vec<(usize, &[u8])> = self
                .data
                .iter()
                .map(|(&idx, buf)| (idx, buf.as_slice()))
                .collect();
            let rec: Vec<(usize, &[u8])> = self
                .parity
                .iter()
                .map(|(&idx, buf)| (idx, buf.as_slice()))
                .collect();
            if let Ok(restored) =
                reed_solomon_simd::decode(self.data_shards, self.parity_shards, orig, rec)
            {
                let mut joined = Vec::with_capacity(self.data_shards * self.shard_size);
                for i in 0..self.data_shards {
                    if let Some(s) = self.data.get(&i) {
                        joined.extend_from_slice(s);
                    } else if let Some(s) = restored.get(&i) {
                        joined.extend_from_slice(s);
                    } else {
                        return;
                    }
                }
                self.recovered = true;
                self.completed = Some(joined);
            }
        }
    }
}

struct FrameAssembly {
    frame_id: u32,
    frame_len: usize,
    is_idr: bool,
    codec: VideoCodec,
    block_count: usize,
    blocks: HashMap<u8, BlockState>,
    first_rx: Instant,
}

impl FrameAssembly {
    fn try_finish(&self) -> Option<ReassembledFrame> {
        if self.blocks.len() < self.block_count {
            return None;
        }
        let mut recovered = false;
        let mut out = Vec::with_capacity(self.frame_len);
        for b in 0..self.block_count as u8 {
            let blk = self.blocks.get(&b)?;
            let bytes = blk.completed.as_ref()?;
            recovered |= blk.recovered;
            out.extend_from_slice(bytes);
        }
        out.truncate(self.frame_len);
        Some(ReassembledFrame {
            frame_id: self.frame_id,
            is_idr: self.is_idr,
            codec: self.codec,
            data: out,
            fec_recovered: recovered,
        })
    }
}

/// Stateful per-stream video FEC receiver with a 3-frame concurrent reassembly window
/// (tolerates cross-frame UDP reordering at 60–120 FPS without false IDR resets).
pub struct VideoFecReceiver {
    in_flight: BTreeMap<u32, FrameAssembly>,
    next_expected_frame: u32,
    waiting_for_idr: bool,
    last_idr_req: Option<Instant>,
    pub frames_delivered: u64,
    pub frames_recovered_fec: u64,
    pub frames_dropped: u64,
}

impl Default for VideoFecReceiver {
    fn default() -> Self {
        Self::new()
    }
}

impl VideoFecReceiver {
    pub fn new() -> Self {
        Self {
            in_flight: BTreeMap::new(),
            next_expected_frame: 1,
            waiting_for_idr: true,
            last_idr_req: None,
            frames_delivered: 0,
            frames_recovered_fec: 0,
            frames_dropped: 0,
        }
    }

    pub fn reset_for_idr(&mut self) {
        self.in_flight.clear();
        self.waiting_for_idr = true;
    }

    /// Ingests one `OTRV` packet and returns zero, one, or more actions (`FrameReady` / `NeedIdr`).
    pub fn push_packet(&mut self, packet: &[u8], rtt_ms: u32) -> Vec<RecvAction> {
        let mut actions = Vec::new();
        let Some((hdr, body)) = VideoShardHeader::decode(packet) else {
            return actions;
        };
        if hdr.data_shards == 0
            || hdr.block_count == 0
            || hdr.block_count as usize > MAX_FEC_BLOCKS
            || hdr.block_idx >= hdr.block_count
            || hdr.shard_size == 0
            || hdr.shard_size as usize > VIDEO_SHARD_PAYLOAD_MAX
        {
            return actions;
        }

        // Drop stale frames behind our already-delivered window.
        if hdr.frame_id < self.next_expected_frame {
            return actions;
        }

        let now = Instant::now();
        let is_idr = (hdr.flags & VFLAG_IDR) != 0;
        let codec = if (hdr.flags & VFLAG_CODEC_H265) != 0 {
            VideoCodec::H265
        } else {
            VideoCodec::H264
        };

        // While waiting for IDR, ignore non-IDR packets completely to avoid decoding artifacts.
        if self.waiting_for_idr && !is_idr {
            return actions;
        }

        // If an IDR arrives, discard any stale older partial frames immediately.
        if is_idr {
            self.in_flight.retain(|&fid, _| fid >= hdr.frame_id);
        }

        let asm = self.in_flight.entry(hdr.frame_id).or_insert_with(|| FrameAssembly {
            frame_id: hdr.frame_id,
            frame_len: hdr.frame_len as usize,
            is_idr,
            codec,
            block_count: hdr.block_count as usize,
            blocks: HashMap::with_capacity(hdr.block_count as usize),
            first_rx: now,
        });

        let blk = asm.blocks.entry(hdr.block_idx).or_insert_with(|| {
            BlockState::new(
                hdr.data_shards as usize,
                hdr.parity_shards as usize,
                hdr.shard_size as usize,
            )
        });
        blk.insert(hdr.shard_idx as usize, (hdr.flags & VFLAG_PARITY) != 0, body);

        // Check if the frame we just updated is complete.
        let finished = self
            .in_flight
            .get(&hdr.frame_id)
            .and_then(|a| a.try_finish());

        if let Some(frame) = finished {
            self.in_flight.remove(&hdr.frame_id);

            // If an older incomplete frame is still stuck ahead of a newly completed P-frame,
            // drop the older frame and request IDR (cannot decode P-frame across a gap).
            let has_older_gap =
                !frame.is_idr && frame.frame_id > self.next_expected_frame;
            if has_older_gap {
                let stale_ids: Vec<u32> = self
                    .in_flight
                    .keys()
                    .copied()
                    .filter(|&id| id < frame.frame_id)
                    .collect();
                self.frames_dropped += (frame.frame_id - self.next_expected_frame) as u64;
                for id in stale_ids {
                    self.in_flight.remove(&id);
                }
                self.next_expected_frame = frame.frame_id.wrapping_add(1);
                self.waiting_for_idr = true;
                if self.should_request_idr(now, rtt_ms) {
                    self.last_idr_req = Some(now);
                    actions.push(RecvAction::NeedIdr("frame_gap"));
                }
                return actions;
            }

            // Deliver in order!
            self.next_expected_frame = frame.frame_id.wrapping_add(1);
            if frame.is_idr {
                self.waiting_for_idr = false;
                // Clean up any frames older than this IDR.
                self.in_flight.retain(|&fid, _| fid > frame.frame_id);
            }
            self.frames_delivered += 1;
            if frame.fec_recovered {
                self.frames_recovered_fec += 1;
            }
            actions.push(RecvAction::FrameReady(frame));

            // Drain any subsequent already-completed frames in strict frame_id order.
            while let Some(next_frame) = self
                .in_flight
                .get(&self.next_expected_frame)
                .and_then(|a| a.try_finish())
            {
                self.in_flight.remove(&self.next_expected_frame);
                self.next_expected_frame = next_frame.frame_id.wrapping_add(1);
                self.frames_delivered += 1;
                if next_frame.fec_recovered {
                    self.frames_recovered_fec += 1;
                }
                actions.push(RecvAction::FrameReady(next_frame));
            }
        }

        // Cap concurrent in-flight frames to 3 so memory stays bounded.
        while self.in_flight.len() > 3 {
            if let Some((&oldest_id, _)) = self.in_flight.iter().next() {
                self.in_flight.remove(&oldest_id);
                self.frames_dropped += 1;
                if oldest_id >= self.next_expected_frame {
                    self.next_expected_frame = oldest_id.wrapping_add(1);
                    self.waiting_for_idr = true;
                    if self.should_request_idr(now, rtt_ms) {
                        self.last_idr_req = Some(now);
                        actions.push(RecvAction::NeedIdr("window_overflow"));
                    }
                }
            }
        }

        actions
    }

    /// Expires stalled partial frames after a bounded wait:
    /// - P-frames: `clamp(rtt + 25ms, 45ms..140ms)` for fast recovery.
    /// - IDR keyframes: `clamp(rtt * 2 + 120ms, 180ms..450ms)` so large paced WAN/Relay
    ///   keyframes (150-300 shards) are never prematurely killed mid-flight!
    pub fn poll_timeout(&mut self, rtt_ms: u32) -> Option<RecvAction> {
        let now = Instant::now();
        let oldest = self
            .in_flight
            .iter()
            .next()
            .map(|(&id, asm)| (id, asm.first_rx, asm.is_idr));
        if let Some((oldest_id, first_rx, is_idr)) = oldest {
            let max_wait = if is_idr {
                Duration::from_millis((rtt_ms as u64 * 2 + 120).clamp(180, 450))
            } else {
                Duration::from_millis((rtt_ms as u64 + 25).clamp(45, 140))
            };
            if now.duration_since(first_rx) >= max_wait {
                self.in_flight.remove(&oldest_id);
                self.next_expected_frame = oldest_id.wrapping_add(1);
                self.frames_dropped += 1;
                self.waiting_for_idr = true;
                if self.should_request_idr(now, rtt_ms) {
                    self.last_idr_req = Some(now);
                    return Some(RecvAction::NeedIdr("frame_timeout"));
                }
            }
        }
        None
    }

    fn should_request_idr(&self, now: Instant, rtt_ms: u32) -> bool {
        let cooldown = Duration::from_millis((rtt_ms as u64 * 2).clamp(150, 800));
        match self.last_idr_req {
            Some(prev) => now.duration_since(prev) >= cooldown,
            None => true,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fec_recovers_dropped_shards_and_preserves_exact_frame() {
        let mut original = Vec::with_capacity(12_345);
        for i in 0..12_345u32 {
            original.push((i.wrapping_mul(31) & 0xff) as u8);
        }

        let packets = packetize_frame_with_fec(1, &original, true, VideoCodec::H264, 25, 3);
        assert!(packets.len() > 11);
        for p in &packets {
            assert!(p.len() <= VIDEO_SHARD_HEADER_LEN + VIDEO_SHARD_PAYLOAD_MAX);
        }

        // Drop 2 data shards (#1 and #4) and feed the rest out-of-order.
        let mut rx = VideoFecReceiver::new();
        let mut delivered = None;
        for (idx, pkt) in packets.iter().enumerate().rev() {
            if idx == 1 || idx == 4 {
                continue;
            }
            for act in rx.push_packet(pkt, 20) {
                if let RecvAction::FrameReady(f) = act {
                    delivered = Some(f);
                }
            }
        }

        let frame = delivered.expect("RS FEC should reconstruct frame despite 2 dropped shards");
        assert!(frame.is_idr);
        assert!(frame.fec_recovered);
        assert_eq!(frame.data, original);
    }

    #[test]
    fn unrecoverable_loss_requests_idr_and_drops_subsequent_pframes() {
        let idr = vec![0xAA; 4_000];
        let p1 = vec![0xBB; 4_000];
        let p2 = vec![0xCC; 4_000];

        let mut rx = VideoFecReceiver::new();
        for pkt in packetize_frame_with_fec(1, &idr, true, VideoCodec::H264, 10, 1) {
            let _ = rx.push_packet(&pkt, 20);
        }
        assert_eq!(rx.frames_delivered, 1);

        // Send only 1 shard of frame 2 (unrecoverable), then send complete frame 3 (P-frame).
        let f2_pkts = packetize_frame_with_fec(2, &p1, false, VideoCodec::H264, 10, 1);
        let _ = rx.push_packet(&f2_pkts[0], 20);

        let mut saw_idr_req = false;
        let mut saw_p2 = false;
        for pkt in packetize_frame_with_fec(3, &p2, false, VideoCodec::H264, 10, 1) {
            for act in rx.push_packet(&pkt, 20) {
                match act {
                    RecvAction::NeedIdr(_) => saw_idr_req = true,
                    RecvAction::FrameReady(_) => saw_p2 = true,
                }
            }
        }
        assert!(saw_idr_req, "must request IDR on unrecoverable loss");
        assert!(!saw_p2, "must not deliver P-frame while waiting for IDR");
    }
}
