//! Automatic path selection & multi-peer relay failover router.
//!
//! Policy:
//! 1. Direct P2P ALWAYS wins when alive (shortest physical path, zero extra hops).
//! 2. If direct path is dead/unreachable, automatically pick the lowest-RTT live
//!    peer in the room that allows relaying (`allow_relay == true`).
//! 3. As soon as direct path recovers, seamlessly switch back to `Direct`.

use std::{
    collections::HashMap,
    net::SocketAddr,
    time::{Duration, Instant},
};

use crate::kernel::stats::PeerStats;

pub const ALIVE_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ActiveRoute {
    /// Direct UDP hole-punched or LAN connection.
    Direct { addr: SocketAddr },
    /// Forwarded through a friend peer's relay envelope.
    Relay { via_peer_id: String },
    /// Currently probing candidates; no working path yet.
    Probing,
}

#[derive(Debug, Clone)]
pub struct PeerLink {
    pub peer_id: String,
    pub candidates: Vec<SocketAddr>,
    pub allow_relay: bool,
    pub active_addr: Option<SocketAddr>,
    pub last_direct_pong: Option<Instant>,
    pub last_relay_pong: Option<Instant>,
    pub direct_rtt_ms: Option<u32>,
    pub relay_rtt_ms: Option<u32>,
    pub seq: u64,
    pub sent_at: HashMap<u64, Instant>,
    pub stats: PeerStats,
}

impl PeerLink {
    pub fn new(peer_id: String) -> Self {
        Self {
            peer_id,
            candidates: Vec::new(),
            allow_relay: true,
            active_addr: None,
            last_direct_pong: None,
            last_relay_pong: None,
            direct_rtt_ms: None,
            relay_rtt_ms: None,
            seq: 0,
            sent_at: HashMap::new(),
            stats: PeerStats::default(),
        }
    }

    pub fn is_direct_alive(&self, now: Instant) -> bool {
        self.last_direct_pong
            .map(|t| now.duration_since(t) < ALIVE_TIMEOUT)
            .unwrap_or(false)
            && self.active_addr.is_some()
    }

    pub fn is_relay_alive(&self, now: Instant) -> bool {
        self.last_relay_pong
            .map(|t| now.duration_since(t) < ALIVE_TIMEOUT)
            .unwrap_or(false)
    }

    pub fn effective_rtt_ms(&self, now: Instant) -> Option<u32> {
        if self.is_direct_alive(now) {
            self.direct_rtt_ms
        } else if self.is_relay_alive(now) {
            self.relay_rtt_ms
        } else {
            None
        }
    }
}

/// Computes the best route for `target_id` given the current peer table.
pub fn select_route(
    peers: &HashMap<String, PeerLink>,
    target_id: &str,
    now: Instant,
) -> ActiveRoute {
    let Some(target) = peers.get(target_id) else {
        return ActiveRoute::Probing;
    };

    if target.is_direct_alive(now) {
        if let Some(addr) = target.active_addr {
            return ActiveRoute::Direct { addr };
        }
    }

    // Fallback: lowest-RTT directly reachable peer that allows relaying.
    let best_relay = peers
        .values()
        .filter(|p| p.peer_id != target_id && p.allow_relay && p.is_direct_alive(now))
        .min_by_key(|p| p.direct_rtt_ms.unwrap_or(u32::MAX))
        .map(|p| p.peer_id.clone());

    match best_relay {
        Some(via_peer_id) => ActiveRoute::Relay { via_peer_id },
        None => ActiveRoute::Probing,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prefers_direct_over_relay_and_falls_back() {
        let now = Instant::now();
        let mut peers = HashMap::new();

        let mut b = PeerLink::new("B".to_string());
        b.active_addr = Some("127.0.0.1:40002".parse().unwrap());
        b.last_direct_pong = Some(now);
        b.direct_rtt_ms = Some(10);
        b.allow_relay = true;

        let mut c = PeerLink::new("C".to_string());
        c.active_addr = Some("127.0.0.1:40003".parse().unwrap());
        c.last_direct_pong = Some(now);
        c.direct_rtt_ms = Some(25);
        c.allow_relay = true;

        peers.insert("B".to_string(), b);
        peers.insert("C".to_string(), c);

        // C is directly alive -> picks Direct
        assert!(matches!(
            select_route(&peers, "C", now),
            ActiveRoute::Direct { .. }
        ));

        // C direct path dies -> automatically fails over to lowest-RTT relay B
        peers.get_mut("C").unwrap().last_direct_pong = Some(now - Duration::from_secs(10));
        assert_eq!(
            select_route(&peers, "C", now),
            ActiveRoute::Relay {
                via_peer_id: "B".to_string()
            }
        );

        // C recovers direct -> switches right back to Direct
        peers.get_mut("C").unwrap().last_direct_pong = Some(now);
        assert!(matches!(
            select_route(&peers, "C", now),
            ActiveRoute::Direct { .. }
        ));
    }
}
