//! Multi-path channel classifier, best-channel selector, and relay failover router.
//!
//! Channel preference order (when alive):
//! 1. `Lan`   (RFC1918 / loopback private IPv4 — lowest latency, no NAT overhead)
//! 2. `Ipv6`  (Global IPv6 direct — no NAT, stable end-to-end)
//! 3. `P2p`   (Public IPv4 UDP hole-punched direct)
//! 4. `Relay` (Lowest-RTT live friend peer with `allow_relay == true`)
//!
//! Every peer maintains per-address `PathState` so better channels are promoted
//! seamlessly and dead paths trigger fast re-probing / candidate refresh.

use std::{
    collections::HashMap,
    net::{IpAddr, SocketAddr},
    time::{Duration, Instant},
};

use crate::kernel::stats::PeerStats;

pub const ALIVE_TIMEOUT: Duration = Duration::from_secs(5);
pub const RECONNECT_REFRESH_COOLDOWN: Duration = Duration::from_secs(12);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChannelKind {
    Lan,
    Ipv6,
    P2p,
}

impl ChannelKind {
    pub fn classify(addr: SocketAddr) -> Self {
        match addr.ip() {
            IpAddr::V4(ip) => {
                if ip.is_private() || ip.is_loopback() || ip.is_link_local() {
                    Self::Lan
                } else {
                    Self::P2p
                }
            }
            IpAddr::V6(ip) => {
                if ip.is_loopback() {
                    Self::Lan
                } else {
                    Self::Ipv6
                }
            }
        }
    }

    /// Priority bias subtracted from RTT (in virtual ms) when comparing alive direct paths.
    fn priority_bias(self) -> i32 {
        match self {
            Self::Lan => -30,
            Self::Ipv6 => -10,
            Self::P2p => 0,
        }
    }
}

#[derive(Debug, Clone)]
pub struct PathState {
    pub kind: ChannelKind,
    pub last_pong: Option<Instant>,
    pub rtt_ms: Option<u32>,
}

impl PathState {
    pub fn new(addr: SocketAddr) -> Self {
        Self {
            kind: ChannelKind::classify(addr),
            last_pong: None,
            rtt_ms: None,
        }
    }

    pub fn is_alive(&self, now: Instant) -> bool {
        self.last_pong
            .map(|t| now.duration_since(t) < ALIVE_TIMEOUT)
            .unwrap_or(false)
    }

    pub fn score(&self) -> i32 {
        self.rtt_ms.unwrap_or(999) as i32 + self.kind.priority_bias()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ActiveRoute {
    Direct { addr: SocketAddr, kind: ChannelKind },
    Relay { via_peer_id: String },
    Probing,
}

#[derive(Debug, Clone)]
pub struct PeerLink {
    pub peer_id: String,
    pub candidates: Vec<SocketAddr>,
    pub allow_relay: bool,
    pub paths: HashMap<SocketAddr, PathState>,
    pub last_relay_pong: Option<Instant>,
    pub relay_rtt_ms: Option<u32>,
    pub was_direct_alive: bool,
    pub last_reconnect_request: Option<Instant>,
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
            paths: HashMap::new(),
            last_relay_pong: None,
            relay_rtt_ms: None,
            was_direct_alive: false,
            last_reconnect_request: None,
            seq: 0,
            sent_at: HashMap::new(),
            stats: PeerStats::default(),
        }
    }

    pub fn add_candidate(&mut self, addr: SocketAddr) {
        if !self.candidates.contains(&addr) {
            self.candidates.push(addr);
        }
        self.paths.entry(addr).or_insert_with(|| PathState::new(addr));
    }

    pub fn record_direct_pong(&mut self, addr: SocketAddr, rtt: Option<u32>, now: Instant) {
        if !self.candidates.contains(&addr) {
            self.candidates.push(addr);
        }
        let path = self.paths.entry(addr).or_insert_with(|| PathState::new(addr));
        path.last_pong = Some(now);
        if let Some(ms) = rtt {
            path.rtt_ms = Some(ms);
        }
        self.was_direct_alive = true;
    }

    /// Picks the best currently alive direct path using channel priority + RTT.
    pub fn best_direct_path(&self, now: Instant) -> Option<(SocketAddr, ChannelKind, Option<u32>)> {
        self.paths
            .iter()
            .filter(|(_, p)| p.is_alive(now))
            .min_by_key(|(_, p)| p.score())
            .map(|(addr, p)| (*addr, p.kind, p.rtt_ms))
    }

    pub fn is_direct_alive(&self, now: Instant) -> bool {
        self.best_direct_path(now).is_some()
    }

    pub fn is_relay_alive(&self, now: Instant) -> bool {
        self.last_relay_pong
            .map(|t| now.duration_since(t) < ALIVE_TIMEOUT)
            .unwrap_or(false)
    }

    pub fn effective_rtt_ms(&self, now: Instant) -> Option<u32> {
        if let Some((_, _, rtt)) = self.best_direct_path(now) {
            rtt
        } else if self.is_relay_alive(now) {
            self.relay_rtt_ms
        } else {
            None
        }
    }

    /// Returns true when we just lost direct connectivity and should ask signaling to refresh candidates.
    pub fn should_request_reconnect(&mut self, now: Instant) -> bool {
        if self.is_direct_alive(now) {
            return false;
        }
        if !self.was_direct_alive {
            return false;
        }
        let cooldown_ok = self
            .last_reconnect_request
            .map(|t| now.duration_since(t) >= RECONNECT_REFRESH_COOLDOWN)
            .unwrap_or(true);
        if cooldown_ok {
            self.last_reconnect_request = Some(now);
            true
        } else {
            false
        }
    }
}

/// Computes the optimal route for `target_id`.
pub fn select_route(
    peers: &HashMap<String, PeerLink>,
    target_id: &str,
    now: Instant,
) -> ActiveRoute {
    let Some(target) = peers.get(target_id) else {
        return ActiveRoute::Probing;
    };

    if let Some((addr, kind, _)) = target.best_direct_path(now) {
        return ActiveRoute::Direct { addr, kind };
    }

    let best_relay = peers
        .values()
        .filter(|p| p.peer_id != target_id && p.allow_relay && p.is_direct_alive(now))
        .min_by_key(|p| p.best_direct_path(now).and_then(|x| x.2).unwrap_or(u32::MAX))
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
    fn selects_lan_over_ipv6_over_p2p() {
        let now = Instant::now();
        let mut peer = PeerLink::new("B".to_string());
        let lan: SocketAddr = "192.168.1.5:50000".parse().unwrap();
        let v6: SocketAddr = "[240e:3b0::1]:50000".parse().unwrap();
        let p2p: SocketAddr = "121.36.250.1:50000".parse().unwrap();

        peer.record_direct_pong(p2p, Some(12), now);
        assert_eq!(peer.best_direct_path(now).unwrap().1, ChannelKind::P2p);

        peer.record_direct_pong(v6, Some(14), now);
        assert_eq!(peer.best_direct_path(now).unwrap().1, ChannelKind::Ipv6);

        peer.record_direct_pong(lan, Some(2), now);
        assert_eq!(peer.best_direct_path(now).unwrap().1, ChannelKind::Lan);
    }

    #[test]
    fn falls_back_to_relay_and_triggers_reconnect() {
        let now = Instant::now();
        let mut peers = HashMap::new();

        let mut b = PeerLink::new("B".to_string());
        b.record_direct_pong("121.36.1.2:40002".parse().unwrap(), Some(10), now);
        b.allow_relay = true;

        let mut c = PeerLink::new("C".to_string());
        c.record_direct_pong("121.36.1.3:40003".parse().unwrap(), Some(25), now);
        c.allow_relay = true;

        peers.insert("B".to_string(), b);
        peers.insert("C".to_string(), c);

        assert!(matches!(
            select_route(&peers, "C", now),
            ActiveRoute::Direct { .. }
        ));

        // Simulate C direct drop
        let expired = now - Duration::from_secs(10);
        for p in peers.get_mut("C").unwrap().paths.values_mut() {
            p.last_pong = Some(expired);
        }
        assert_eq!(
            select_route(&peers, "C", now),
            ActiveRoute::Relay {
                via_peer_id: "B".to_string()
            }
        );
        assert!(peers.get_mut("C").unwrap().should_request_reconnect(now));
        // Cooldown prevents spamming candidate refreshes
        assert!(!peers.get_mut("C").unwrap().should_request_reconnect(now));
    }
}
