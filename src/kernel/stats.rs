//! Per-peer bandwidth, rate, and cumulative byte accounting.

use std::time::{Duration, Instant};

#[derive(Debug, Clone, Default)]
pub struct TransferSnapshot {
    pub tx_bps: u64,
    pub rx_bps: u64,
    pub tx_total: u64,
    pub rx_total: u64,
    pub relay_forwarded_total: u64,
}

#[derive(Debug, Clone)]
pub struct PeerStats {
    pub tx_total: u64,
    pub rx_total: u64,
    pub relay_forwarded_total: u64,
    win_tx: u64,
    win_rx: u64,
    tx_bps: u64,
    rx_bps: u64,
    last_roll: Instant,
}

impl Default for PeerStats {
    fn default() -> Self {
        Self {
            tx_total: 0,
            rx_total: 0,
            relay_forwarded_total: 0,
            win_tx: 0,
            win_rx: 0,
            tx_bps: 0,
            rx_bps: 0,
            last_roll: Instant::now(),
        }
    }
}

impl PeerStats {
    pub fn record_tx(&mut self, bytes: usize) {
        let b = bytes as u64;
        self.tx_total += b;
        self.win_tx += b;
    }

    pub fn record_rx(&mut self, bytes: usize) {
        let b = bytes as u64;
        self.rx_total += b;
        self.win_rx += b;
    }

    pub fn record_relay_fwd(&mut self, bytes: usize) {
        self.relay_forwarded_total += bytes as u64;
    }

    /// Recomputes moving bytes/sec rate if at least 1 second has elapsed.
    pub fn maybe_roll(&mut self, now: Instant) -> bool {
        let elapsed = now.duration_since(self.last_roll);
        if elapsed < Duration::from_secs(1) {
            return false;
        }
        let secs = elapsed.as_secs_f64().max(0.1);
        self.tx_bps = (self.win_tx as f64 / secs) as u64;
        self.rx_bps = (self.win_rx as f64 / secs) as u64;
        self.win_tx = 0;
        self.win_rx = 0;
        self.last_roll = now;
        true
    }

    pub fn snapshot(&self) -> TransferSnapshot {
        TransferSnapshot {
            tx_bps: self.tx_bps,
            rx_bps: self.rx_bps,
            tx_total: self.tx_total,
            rx_total: self.rx_total,
            relay_forwarded_total: self.relay_forwarded_total,
        }
    }
}

pub fn format_bytes(bytes: u64) -> String {
    if bytes < 1024 {
        format!("{bytes} B")
    } else if bytes < 1024 * 1024 {
        format!("{:.1} KB", bytes as f64 / 1024.0)
    } else if bytes < 1024 * 1024 * 1024 {
        format!("{:.1} MB", bytes as f64 / 1024.0 / 1024.0)
    } else {
        format!("{:.2} GB", bytes as f64 / 1024.0 / 1024.0 / 1024.0)
    }
}

pub fn format_rate(bps: u64) -> String {
    format!("{}/s", format_bytes(bps))
}
