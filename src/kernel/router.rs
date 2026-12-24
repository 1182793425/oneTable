//! RFC 8445 ICE-inspired multi-path router with RFC 6298 smoothed RTT,
//! jitter (`rttvar`), sliding-window packet loss, and hysteresis anti-flapping.
//!
//! Channel preference order (when alive):
//! 1. `Lan`   (RFC1918 / loopback / link-local private IPv4 — bias `-30 ms`)
//! 2. `Ipv6`  (Global IPv6 direct, zero NAT — bias `-10 ms`)
//! 3. `P2p`   (Public IPv4 UDP hole-punched direct — bias `0 ms`)
//! 4. `Relay` (Lowest-RTT live friend peer with `allow_relay == true`)

use std::{
    collections::{HashMap, VecDeque},
    net::{IpAddr, SocketAddr},
    time::{Duration, Instant},
};

use crate::kernel::stats::PeerStats;

pub const ALIVE_TIMEOUT: Duration = Duration::from_secs(6);
pub const DIRECT_EVICT_TIMEOUT: Duration = Duration::from_secs(15);
pub const RECONNECT_REFRESH_COOLDOWN: Duration = Duration::from_secs(12);
/// Require a competing direct path to beat the current active path by at least this
/// margin (in virtual ms) before switching, preventing jitter-induced route flapping.
pub const ROUTE_HYSTERESIS_MS: f32 = 8.0;
const LOSS_WINDOW: usize = 20;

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

    /// Priority bias subtracted from smoothed RTT (ms) when comparing alive direct paths.
    pub fn priority_bias(self) -> f32 {
        match self {
            Self::Lan => -30.0,
            Self::Ipv6 => -10.0,
            Self::P2p => 0.0,
        }
    }

    pub fn label_zh(self) -> &'static str {
        match self {
            Self::Lan => "局域网",
            Self::Ipv6 => "IPv6",
            Self::P2p => "P2P",
        }
    }
}

#[derive(Debug, Clone)]
pub struct PathState {
    pub kind: ChannelKind,
    pub last_pong: Option<Instant>,
    /// RFC 6298 exponentially weighted moving average RTT (ms).
    pub srtt_ms: Option<f32>,
    /// RFC 6298 smoothed RTT variation / jitter (ms).
    pub rttvar_ms: f32,
    /// Recent probe outcomes (`true` = pong received, `false` = timed out).
    outcomes: VecDeque<bool>,
}

impl PathState {
    pub fn new(addr: SocketAddr) -> Self {
        Self {
            kind: ChannelKind::classify(addr),
            last_pong: None,
            srtt_ms: None,
            rttvar_ms: 0.0,
            outcomes: VecDeque::with_capacity(LOSS_WINDOW),
        }
    }

    pub fn record_sample(&mut self, rtt_ms: f32, now: Instant) {
        self.last_pong = Some(now);
        match self.srtt_ms {
            None => {
                self.srtt_ms = Some(rtt_ms);
                self.rttvar_ms = 0.0;
            }
            Some(prev) => {
                // Jacobson/Karels EWMA (RFC 6298): alpha = 1/8, beta = 1/4
                let diff = (prev - rtt_ms).abs();
                self.rttvar_ms = 0.75 * self.rttvar_ms + 0.25 * diff;
                self.srtt_ms = Some(0.875 * prev + 0.125 * rtt_ms);
            }
        }
        self.push_outcome(true);
    }

    pub fn record_loss(&mut self) {
        self.push_outcome(false);
    }

    fn push_outcome(&mut self, ok: bool) {
        if self.outcomes.len() >= LOSS_WINDOW {
            self.outcomes.pop_front();
        }
        self.outcomes.push_back(ok);
    }

    pub fn loss_pct(&self) -> f32 {
        if self.outcomes.is_empty() {
            return 0.0;
        }
        let lost = self.outcomes.iter().filter(|&&ok| !ok).count();
        (lost as f32 / self.outcomes.len() as f32) * 100.0
    }

    pub fn is_alive(&self, now: Instant) -> bool {
        self.last_pong
            .map(|t| now.duration_since(t) < ALIVE_TIMEOUT)
            .unwrap_or(false)
    }

    pub fn rtt_ms_rounded(&self) -> Option<u32> {
        self.srtt_ms.map(|v| v.round().max(1.0) as u32)
    }

    pub fn jitter_ms_rounded(&self) -> u32 {
        self.rttvar_ms.round().max(0.0) as u32
    }

    pub fn score(&self) -> f32 {
        self.srtt_ms.unwrap_or(999.0) + self.kind.priority_bias()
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
    /// Currently pinned direct path for anti-flapping hysteresis.
    pub active_direct: Option<SocketAddr>,
    pub last_relay_pong: Option<Instant>,
    pub relay_srtt_ms: Option<f32>,
    pub relay_rttvar_ms: f32,
    pub was_direct_alive: bool,
    pub last_any_pong: Option<Instant>,
    pub last_reconnect_request: Option<Instant>,
    pub seq: u64,
    pub sent_at: HashMap<u64, (Instant, Option<SocketAddr>)>,
    pub stats: PeerStats,
}

impl PeerLink {
    pub fn new(peer_id: String) -> Self {
        Self {
            peer_id,
            candidates: Vec::new(),
            allow_relay: true,
            paths: HashMap::new(),
            active_direct: None,
            last_relay_pong: None,
            relay_srtt_ms: None,
            relay_rttvar_ms: 0.0,
            was_direct_alive: false,
            last_any_pong: None,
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

    pub fn record_direct_pong(&mut self, addr: SocketAddr, rtt_ms: Option<f32>, now: Instant) {
        if !self.candidates.contains(&addr) {
            self.candidates.push(addr);
        }
        let path = self.paths.entry(addr).or_insert_with(|| PathState::new(addr));
        if let Some(ms) = rtt_ms {
            path.record_sample(ms, now);
        } else {
            path.last_pong = Some(now);
        }
        self.was_direct_alive = true;
        self.last_any_pong = Some(now);
    }

    pub fn record_relay_pong(&mut self, rtt_ms: Option<f32>, now: Instant) {
        self.last_relay_pong = Some(now);
        self.last_any_pong = Some(now);
        if let Some(ms) = rtt_ms {
            match self.relay_srtt_ms {
                None => {
                    self.relay_srtt_ms = Some(ms);
                    self.relay_rttvar_ms = 0.0;
                }
                Some(prev) => {
                    let diff = (prev - ms).abs();
                    self.relay_rttvar_ms = 0.75 * self.relay_rttvar_ms + 0.25 * diff;
                    self.relay_srtt_ms = Some(0.875 * prev + 0.125 * ms);
                }
            }
        }
    }

    /// Expires unacknowledged probes older than 2.5s and marks packet loss on their path.
    pub fn sweep_timed_out_probes(&mut self, now: Instant) {
        let mut expired = Vec::new();
        for (&seq, &(sent, addr)) in &self.sent_at {
            if now.duration_since(sent) > Duration::from_millis(2500) {
                expired.push((seq, addr));
            }
        }
        for (seq, maybe_addr) in expired {
            self.sent_at.remove(&seq);
            if let Some(addr) = maybe_addr {
                if let Some(p) = self.paths.get_mut(&addr) {
                    p.record_loss();
                }
            }
        }
    }

    /// Picks the best alive direct path using channel priority + EWMA RTT + hysteresis.
    pub fn best_direct_path(&mut self, now: Instant) -> Option<(SocketAddr, ChannelKind, Option<u32>)> {
        let candidate = self
            .paths
            .iter()
            .filter(|(_, p)| p.is_alive(now))
            .min_by(|(_, a), (_, b)| a.score().total_cmp(&b.score()))
            .map(|(addr, p)| (*addr, p.kind, p.score()));

        let Some((best_addr, best_kind, best_score)) = candidate else {
            self.active_direct = None;
            return None;
        };

        // Keep currently active path unless challenger is strictly better by >= hysteresis margin.
        let chosen = if let Some(cur_addr) = self.active_direct {
            if let Some(cur_state) = self.paths.get(&cur_addr) {
                if cur_state.is_alive(now) && cur_addr != best_addr {
                    let cur_score = cur_state.score();
                    let higher_class = best_kind.priority_bias() < cur_state.kind.priority_bias();
                    if (higher_class && best_score < cur_score)
                        || best_score + ROUTE_HYSTERESIS_MS < cur_score
                    {
                        best_addr
                    } else {
                        cur_addr
                    }
                } else if cur_state.is_alive(now) {
                    cur_addr
                } else {
                    best_addr
                }
            } else {
                best_addr
            }
        } else {
            best_addr
        };

        self.active_direct = Some(chosen);
        let p = self.paths.get(&chosen)?;
        let _ = best_kind;
        Some((chosen, p.kind, p.rtt_ms_rounded()))
    }

    pub fn best_direct_path_readonly(&self, now: Instant) -> Option<(SocketAddr, ChannelKind, Option<u32>)> {
        if let Some(cur) = self.active_direct {
            if let Some(p) = self.paths.get(&cur) {
                if p.is_alive(now) {
                    return Some((cur, p.kind, p.rtt_ms_rounded()));
                }
            }
        }
        self.paths
            .iter()
            .filter(|(_, p)| p.is_alive(now))
            .min_by(|(_, a), (_, b)| a.score().total_cmp(&b.score()))
            .map(|(addr, p)| (*addr, p.kind, p.rtt_ms_rounded()))
    }

    pub fn is_direct_alive(&self, now: Instant) -> bool {
        self.best_direct_path_readonly(now).is_some()
    }

    pub fn is_relay_alive(&self, now: Instant) -> bool {
        self.last_relay_pong
            .map(|t| now.duration_since(t) < ALIVE_TIMEOUT)
            .unwrap_or(false)
    }

    pub fn quality_snapshot(&self, now: Instant) -> (Option<u32>, u32, f32) {
        if let Some((addr, _, rtt)) = self.best_direct_path_readonly(now) {
            if let Some(p) = self.paths.get(&addr) {
                return (rtt, p.jitter_ms_rounded(), p.loss_pct());
            }
        }
        if self.is_relay_alive(now) {
            return (
                self.relay_srtt_ms.map(|v| v.round().max(1.0) as u32),
                self.relay_rttvar_ms.round().max(0.0) as u32,
                0.0,
            );
        }
        (None, 0, 0.0)
    }

    /// Returns true when a previously connected peer has had no heartbeat for `DIRECT_EVICT_TIMEOUT`.
    pub fn is_evict_timed_out(&self, now: Instant) -> bool {
        if !self.was_direct_alive {
            return false;
        }
        self.last_any_pong
            .map(|t| now.duration_since(t) >= DIRECT_EVICT_TIMEOUT)
            .unwrap_or(false)
    }

    pub fn should_request_reconnect(&mut self, now: Instant) -> bool {
        if self.is_direct_alive(now) || !self.was_direct_alive {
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
    peers: &mut HashMap<String, PeerLink>,
    target_id: &str,
    now: Instant,
) -> ActiveRoute {
    if let Some(target) = peers.get_mut(target_id) {
        if let Some((addr, kind, _)) = target.best_direct_path(now) {
            return ActiveRoute::Direct { addr, kind };
        }
    } else {
        return ActiveRoute::Probing;
    }

    let best_relay = peers
        .values()
        .filter(|p| p.peer_id != target_id && p.allow_relay && p.is_direct_alive(now))
        .min_by_key(|p| {
            p.best_direct_path_readonly(now)
                .and_then(|x| x.2)
                .unwrap_or(u32::MAX)
        })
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
        let p2p: SocketAddr = "198.51.100.1:50000".parse().unwrap();

        peer.record_direct_pong(p2p, Some(12.0), now);
        assert_eq!(peer.best_direct_path(now).unwrap().1, ChannelKind::P2p);

        peer.record_direct_pong(v6, Some(14.0), now);
        assert_eq!(peer.best_direct_path(now).unwrap().1, ChannelKind::Ipv6);

        peer.record_direct_pong(lan, Some(2.0), now);
        assert_eq!(peer.best_direct_path(now).unwrap().1, ChannelKind::Lan);
    }

    #[test]
    fn ewma_smooths_jitter_and_hysteresis_prevents_flap() {
        let now = Instant::now();
        let mut peer = PeerLink::new("B".to_string());
        let a: SocketAddr = "198.51.100.2:40001".parse().unwrap();
        let b: SocketAddr = "198.51.100.3:40002".parse().unwrap();

        peer.record_direct_pong(a, Some(20.0), now);
        peer.record_direct_pong(a, Some(20.0), now);
        peer.record_direct_pong(a, Some(60.0), now); // single spike
        let srtt = peer.paths.get(&a).unwrap().srtt_ms.unwrap();
        assert!(srtt < 30.0, "EWMA should damp single spike, got {srtt}");
        assert!(peer.paths.get(&a).unwrap().rttvar_ms > 5.0);

        // Pin `a`, then introduce `b` only slightly faster -> stays on `a`
        assert_eq!(peer.best_direct_path(now).unwrap().0, a);
        peer.record_direct_pong(b, Some(srtt - 3.0), now);
        assert_eq!(peer.best_direct_path(now).unwrap().0, a);
    }

    #[test]
    fn falls_back_to_relay_and_triggers_reconnect() {
        let now = Instant::now();
        let mut peers = HashMap::new();

        let mut b = PeerLink::new("B".to_string());
        b.record_direct_pong("198.51.100.2:40002".parse().unwrap(), Some(10.0), now);
        b.allow_relay = true;

        let mut c = PeerLink::new("C".to_string());
        c.record_direct_pong("198.51.100.3:40003".parse().unwrap(), Some(25.0), now);
        c.allow_relay = true;

        peers.insert("B".to_string(), b);
        peers.insert("C".to_string(), c);

        assert!(matches!(
            select_route(&mut peers, "C", now),
            ActiveRoute::Direct { .. }
        ));

        let expired = now - Duration::from_secs(10);
        for p in peers.get_mut("C").unwrap().paths.values_mut() {
            p.last_pong = Some(expired);
        }
        assert_eq!(
            select_route(&mut peers, "C", now),
            ActiveRoute::Relay {
                via_peer_id: "B".to_string()
            }
        );
        assert!(peers.get_mut("C").unwrap().should_request_reconnect(now));
        assert!(!peers.get_mut("C").unwrap().should_request_reconnect(now));
    }
}
