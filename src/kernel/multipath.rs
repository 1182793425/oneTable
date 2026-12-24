//! Multi-path bandwidth aggregation scheduler and out-of-order chunk reassembler.
//!
//! Business layers only see two abstract operations:
//! - Upload:   `handle.send(dst, class, bytes)` / `handle.broadcast(class, bytes)`
//! - Download: `KernelEvent::DataReceived { from_peer_id, class, payload }`
//!
//! Inside the kernel:
//! - `Control` / `Realtime` small packets take the single lowest-score route (`Lan > Ipv6 > P2p > Relay`).
//! - Large `Stream` / `Bulk` payloads (exceeding `CHUNK_PAYLOAD_MAX`) are automatically striped
//!   across **all** alive paths (direct LAN/IPv6/P2P + healthy friend relays) using weighted
//!   round-robin based on channel priority & inverse smoothed RTT.
//! - Chunks carry `FLAG_MULTIPATH` with an 8-byte header `[msg_id(u32), idx(u16), total(u16)]`
//!   and are reassembled transparently on the receiver even when arriving out of order across
//!   different physical paths.

use std::{
    collections::HashMap,
    time::{Duration, Instant},
};

use crate::kernel::router::{ActiveRoute, ChannelKind, PeerLink};

pub const FLAG_MULTIPATH: u8 = 0x01;
pub const CHUNK_PAYLOAD_MAX: usize = 1280;
const CHUNK_HEADER_LEN: usize = 8;
const REASSEMBLY_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_INFLIGHT_MSGS: usize = 32;

/// Returns a weighted list of all alive paths to `target_id` suitable for parallel striping.
///
/// Faster paths (LAN / IPv6 / low-RTT P2P) receive proportionally more slots than slower paths
/// or friend relays. When `include_relays` is false, relays are used only if no direct path is alive.
pub fn select_multipath_routes(
    peers: &HashMap<String, PeerLink>,
    target_id: &str,
    now: Instant,
    include_relays: bool,
) -> Vec<ActiveRoute> {
    let mut weighted: Vec<(ActiveRoute, usize)> = Vec::new();

    if let Some(target) = peers.get(target_id) {
        for (&addr, state) in &target.paths {
            if !state.is_alive(now) {
                continue;
            }
            let rtt = state.srtt_ms.unwrap_or(50.0).max(1.0);
            let class_mul = match state.kind {
                ChannelKind::Lan => 4.0,
                ChannelKind::Ipv6 => 2.5,
                ChannelKind::P2p => 1.5,
            };
            // Higher weight for faster / higher-priority paths, clamped to 1..=8 slots.
            let raw_w = ((30.0 / rtt) * class_mul).round() as usize;
            let weight = raw_w.clamp(1, 8);
            weighted.push((
                ActiveRoute::Direct {
                    addr,
                    kind: state.kind,
                },
                weight,
            ));
        }
    }

    if include_relays || weighted.is_empty() {
        let mut relays: Vec<(String, f32)> = peers
            .values()
            .filter(|p| p.peer_id != target_id && p.allow_relay && p.is_direct_alive(now))
            .map(|p| {
                let rtt = p
                    .best_direct_path_readonly(now)
                    .and_then(|x| x.2)
                    .unwrap_or(80) as f32;
                (p.peer_id.clone(), rtt)
            })
            .collect();
        relays.sort_by(|a, b| a.1.total_cmp(&b.1));
        for (relay_id, _rtt) in relays.into_iter().take(3) {
            weighted.push((
                ActiveRoute::Relay {
                    via_peer_id: relay_id,
                },
                1,
            ));
        }
    }

    // Interleave slots cleanly so consecutive chunks spread across distinct paths.
    let mut schedule = Vec::new();
    let max_w = weighted.iter().map(|(_, w)| *w).max().unwrap_or(0);
    for round in 0..max_w {
        for (route, w) in &weighted {
            if round < *w {
                schedule.push(route.clone());
            }
        }
    }
    schedule
}

/// Splits a large payload into `FLAG_MULTIPATH` chunk payloads ready for `OTK1` frames.
pub fn chunk_payload(msg_id: u32, data: &[u8]) -> Vec<Vec<u8>> {
    let total = data.len().div_ceil(CHUNK_PAYLOAD_MAX).max(1);
    if total > u16::MAX as usize {
        return Vec::new();
    }
    let mut out = Vec::with_capacity(total);
    for (idx, slice) in data.chunks(CHUNK_PAYLOAD_MAX).enumerate() {
        let mut pkt = Vec::with_capacity(CHUNK_HEADER_LEN + slice.len());
        pkt.extend_from_slice(&msg_id.to_be_bytes());
        pkt.extend_from_slice(&(idx as u16).to_be_bytes());
        pkt.extend_from_slice(&(total as u16).to_be_bytes());
        pkt.extend_from_slice(slice);
        out.push(pkt);
    }
    out
}

struct InflightMsg {
    total: usize,
    received: usize,
    chunks: Vec<Option<Vec<u8>>>,
    started_at: Instant,
}

/// Reassembles out-of-order `FLAG_MULTIPATH` chunks arriving from multiple paths.
#[derive(Default)]
pub struct MultipathReassembler {
    inflight: HashMap<(String, u32), InflightMsg>,
}

impl MultipathReassembler {
    pub fn push(&mut self, src_peer_id: &str, payload: &[u8], now: Instant) -> Option<Vec<u8>> {
        if payload.len() < CHUNK_HEADER_LEN {
            return None;
        }
        let msg_id = u32::from_be_bytes(payload[0..4].try_into().ok()?);
        let idx = u16::from_be_bytes(payload[4..6].try_into().ok()?) as usize;
        let total = u16::from_be_bytes(payload[6..8].try_into().ok()?) as usize;
        if total == 0 || idx >= total {
            return None;
        }

        // Sweep stale incomplete messages to keep memory strictly bounded.
        self.inflight
            .retain(|_, m| now.duration_since(m.started_at) < REASSEMBLY_TIMEOUT);
        if self.inflight.len() >= MAX_INFLIGHT_MSGS {
            if let Some(oldest_key) = self
                .inflight
                .iter()
                .min_by_key(|(_, m)| m.started_at)
                .map(|(k, _)| k.clone())
            {
                self.inflight.remove(&oldest_key);
            }
        }

        let key = (src_peer_id.to_string(), msg_id);
        let entry = self.inflight.entry(key.clone()).or_insert_with(|| InflightMsg {
            total,
            received: 0,
            chunks: vec![None; total],
            started_at: now,
        });
        if entry.total != total {
            return None;
        }
        if entry.chunks[idx].is_none() {
            entry.chunks[idx] = Some(payload[CHUNK_HEADER_LEN..].to_vec());
            entry.received += 1;
        }
        if entry.received == entry.total {
            let done = self.inflight.remove(&key)?;
            let mut full = Vec::with_capacity(done.total * CHUNK_PAYLOAD_MAX);
            for part in done.chunks.into_iter().flatten() {
                full.extend_from_slice(&part);
            }
            return Some(full);
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::SocketAddr;

    #[test]
    fn reassembles_out_of_order_chunks_across_paths() {
        let now = Instant::now();
        let data: Vec<u8> = (0..(CHUNK_PAYLOAD_MAX * 3 + 123))
            .map(|i| (i % 251) as u8)
            .collect();
        let chunks = chunk_payload(99, &data);
        assert_eq!(chunks.len(), 4);

        let mut reasm = MultipathReassembler::default();
        // Deliver strictly out of order + duplicate chunk 1
        assert!(reasm.push("peer-a", &chunks[3], now).is_none());
        assert!(reasm.push("peer-a", &chunks[1], now).is_none());
        assert!(reasm.push("peer-a", &chunks[1], now).is_none());
        assert!(reasm.push("peer-a", &chunks[0], now).is_none());
        let done = reasm.push("peer-a", &chunks[2], now).expect("should complete");
        assert_eq!(done, data);
    }

    #[test]
    fn aggregates_direct_and_relay_paths_with_priority_weights() {
        let now = Instant::now();
        let mut peers = HashMap::new();

        let mut c = PeerLink::new("C".to_string());
        let lan: SocketAddr = "192.168.1.9:50000".parse().unwrap();
        let v6: SocketAddr = "[240e:3b0::9]:50000".parse().unwrap();
        c.record_direct_pong(lan, Some(2.0), now);
        c.record_direct_pong(v6, Some(15.0), now);
        peers.insert("C".to_string(), c);

        let mut b = PeerLink::new("B".to_string());
        b.record_direct_pong("198.51.100.2:40000".parse().unwrap(), Some(12.0), now);
        b.allow_relay = true;
        peers.insert("B".to_string(), b);

        let routes = select_multipath_routes(&peers, "C", now, true);
        let has_lan = routes
            .iter()
            .any(|r| matches!(r, ActiveRoute::Direct { kind: ChannelKind::Lan, .. }));
        let has_v6 = routes
            .iter()
            .any(|r| matches!(r, ActiveRoute::Direct { kind: ChannelKind::Ipv6, .. }));
        let has_relay = routes
            .iter()
            .any(|r| matches!(r, ActiveRoute::Relay { .. }));
        assert!(has_lan && has_v6 && has_relay);

        let lan_count = routes
            .iter()
            .filter(|r| matches!(r, ActiveRoute::Direct { kind: ChannelKind::Lan, .. }))
            .count();
        let relay_count = routes
            .iter()
            .filter(|r| matches!(r, ActiveRoute::Relay { .. }))
            .count();
        assert!(lan_count > relay_count, "LAN should carry more weight than relay");
    }
}
