//! Background UDP smart transport engine.
//!
//! Responsibilities:
//! - Binds a single UDP socket, emits LAN candidate immediately then appends STUN srflx.
//! - Maintains direct UDP hole-punching + heartbeat pings every 1.2s.
//! - Automatically switches to relay-via-friend when direct path fails, and back when direct recovers.
//! - Transparently forwards `FrameKind::Relay` envelopes for other peers (ciphertext-agnostic).
//! - Exposes `SendData { dst_peer_id, class, payload }` for ALL future services
//!   (virtual LAN, voice, screen share stripes, remote gamepads, file Swarm).

use std::{
    collections::HashMap,
    net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket},
    sync::mpsc::{self, Receiver, Sender},
    thread,
    time::{Duration, Instant},
};

use serde::{Deserialize, Serialize};

use crate::kernel::{
    frame::{Frame, FrameKind, TrafficClass},
    router::{select_route, ActiveRoute, PeerLink},
    stats::TransferSnapshot,
};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CandidateAddr {
    pub addr: String,
    pub kind: String, // "lan" | "ipv6" | "srflx"
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LinkMode {
    Direct,
    Relay { via_peer_id: String },
    Probing,
}

#[derive(Debug, Clone)]
pub enum KernelCmd {
    UpdatePeer {
        peer_id: String,
        candidates: Vec<CandidateAddr>,
        allow_relay: bool,
    },
    RemovePeer(String),
    /// Generic service data send — automatically routed via Direct or best live Relay.
    #[allow(dead_code)]
    SendData {
        dst_peer_id: String,
        class: TrafficClass,
        payload: Vec<u8>,
    },
    Stop,
}

#[derive(Debug, Clone)]
pub enum KernelEvent {
    LocalCandidates(Vec<CandidateAddr>),
    PeerUpdate {
        peer_id: String,
        mode: LinkMode,
        rtt_ms: Option<u32>,
        endpoint: Option<String>,
        stats: TransferSnapshot,
    },
    /// Delivered payload from any service (routed via Direct or Relay transparently).
    #[allow(dead_code)]
    DataReceived {
        from_peer_id: String,
        class: TrafficClass,
        payload: Vec<u8>,
    },
}

pub struct KernelHandle {
    pub cmd_tx: Sender<KernelCmd>,
    pub evt_rx: Receiver<KernelEvent>,
}

fn detect_local_ipv4() -> Option<Ipv4Addr> {
    let sock = UdpSocket::bind("0.0.0.0:0").ok()?;
    sock.connect("223.5.5.5:80").ok()?;
    match sock.local_addr().ok()?.ip() {
        IpAddr::V4(ip) if !ip.is_loopback() => Some(ip),
        _ => None,
    }
}

fn query_stun(sock: &UdpSocket, stun_server: &str) -> Option<SocketAddr> {
    let server_addr: SocketAddr = std::net::ToSocketAddrs::to_socket_addrs(stun_server)
        .ok()?
        .find(|a| a.is_ipv4())?;

    let mut req = [0u8; 20];
    req[0] = 0x00;
    req[1] = 0x01;
    req[4..8].copy_from_slice(&0x2112_A442u32.to_be_bytes());
    let tx_bytes = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos()
        .to_be_bytes();
    req[8..20].copy_from_slice(&tx_bytes[4..16]);

    let _ = sock.set_read_timeout(Some(Duration::from_millis(800)));
    sock.send_to(&req, server_addr).ok()?;

    let mut buf = [0u8; 512];
    let (n, _) = sock.recv_from(&mut buf).ok()?;
    if n < 20 || buf[0] != 0x01 || buf[1] != 0x01 {
        return None;
    }

    let mut pos = 20;
    while pos + 4 <= n {
        let attr_type = u16::from_be_bytes([buf[pos], buf[pos + 1]]);
        let attr_len = u16::from_be_bytes([buf[pos + 2], buf[pos + 3]]) as usize;
        pos += 4;
        if pos + attr_len > n {
            break;
        }
        if attr_type == 0x0020 && attr_len >= 8 && buf[pos + 1] == 0x01 {
            let port = u16::from_be_bytes([buf[pos + 2], buf[pos + 3]]) ^ 0x2112;
            let magic = 0x2112_A442u32.to_be_bytes();
            let ip = Ipv4Addr::new(
                buf[pos + 4] ^ magic[0],
                buf[pos + 5] ^ magic[1],
                buf[pos + 6] ^ magic[2],
                buf[pos + 7] ^ magic[3],
            );
            return Some(SocketAddr::new(IpAddr::V4(ip), port));
        }
        pos += (attr_len + 3) & !3;
    }
    None
}

fn route_to_mode(route: &ActiveRoute) -> LinkMode {
    match route {
        ActiveRoute::Direct { .. } => LinkMode::Direct,
        ActiveRoute::Relay { via_peer_id } => LinkMode::Relay {
            via_peer_id: via_peer_id.clone(),
        },
        ActiveRoute::Probing => LinkMode::Probing,
    }
}

pub fn start_kernel(self_peer_id: String, egui_ctx: eframe::egui::Context) -> KernelHandle {
    let (cmd_tx, cmd_rx) = mpsc::channel::<KernelCmd>();
    let (evt_tx, evt_rx) = mpsc::channel::<KernelEvent>();

    let emit = move |ev: KernelEvent| {
        let _ = evt_tx.send(ev);
        egui_ctx.request_repaint();
    };

    thread::spawn(move || {
        let Ok(sock) = UdpSocket::bind("0.0.0.0:0") else {
            return;
        };
        let local_port = sock.local_addr().map(|a| a.port()).unwrap_or(0);

        // 1. Emit LAN candidate immediately for instant loopback/LAN connectivity.
        let mut candidates = Vec::new();
        if let Some(lan_ip) = detect_local_ipv4() {
            candidates.push(CandidateAddr {
                addr: format!("{lan_ip}:{local_port}"),
                kind: "lan".to_string(),
            });
            emit(KernelEvent::LocalCandidates(candidates.clone()));
        }
        // 2. Append public STUN reflexive address for cross-NAT punching.
        for stun in [
            "stun.miwifi.com:3478",
            "stun.qq.com:3478",
            "stun.cloudflare.com:3478",
        ] {
            if let Some(pub_addr) = query_stun(&sock, stun) {
                let entry = CandidateAddr {
                    addr: pub_addr.to_string(),
                    kind: "srflx".to_string(),
                };
                if !candidates.contains(&entry) {
                    candidates.push(entry);
                    emit(KernelEvent::LocalCandidates(candidates.clone()));
                }
                break;
            }
        }
        if candidates.is_empty() {
            emit(KernelEvent::LocalCandidates(candidates));
        }

        let _ = sock.set_read_timeout(Some(Duration::from_millis(40)));

        let mut peers: HashMap<String, PeerLink> = HashMap::new();
        let mut last_tick = Instant::now() - Duration::from_secs(5);
        let mut buf = vec![0u8; 65_535];

        loop {
            // 1. Handle commands from UI / future services
            while let Ok(cmd) = cmd_rx.try_recv() {
                match cmd {
                    KernelCmd::UpdatePeer {
                        peer_id,
                        candidates,
                        allow_relay,
                    } => {
                        let parsed: Vec<SocketAddr> = candidates
                            .into_iter()
                            .filter_map(|c| c.addr.parse::<SocketAddr>().ok())
                            .collect();
                        let entry = peers
                            .entry(peer_id.clone())
                            .or_insert_with(|| PeerLink::new(peer_id));
                        entry.candidates = parsed;
                        entry.allow_relay = allow_relay;
                    }
                    KernelCmd::RemovePeer(pid) => {
                        peers.remove(&pid);
                    }
                    KernelCmd::SendData {
                        dst_peer_id,
                        class,
                        payload,
                    } => {
                        send_frame(
                            &sock,
                            &mut peers,
                            &self_peer_id,
                            &dst_peer_id,
                            FrameKind::Data,
                            class,
                            0,
                            payload,
                        );
                    }
                    KernelCmd::Stop => return,
                }
            }

            let now = Instant::now();

            // 2. Periodic heartbeat & route refresh every 1.2s
            if now.duration_since(last_tick) >= Duration::from_millis(1200) {
                last_tick = now;
                let ids: Vec<String> = peers.keys().cloned().collect();
                for pid in &ids {
                    let route = select_route(&peers, pid, now);

                    let (seq, candidates, active_addr) = {
                        let Some(link) = peers.get_mut(pid) else {
                            continue;
                        };
                        link.seq += 1;
                        link.sent_at.insert(link.seq, now);
                        if link.sent_at.len() > 20 {
                            let min_keep = link.seq.saturating_sub(14);
                            link.sent_at.retain(|k, _| *k >= min_keep);
                        }
                        (link.seq, link.candidates.clone(), link.active_addr)
                    };

                    let ping_bytes = Frame {
                        kind: FrameKind::Ping,
                        class: TrafficClass::Control,
                        flags: 0,
                        seq,
                        src: self_peer_id.clone(),
                        dst: pid.clone(),
                        payload: Vec::new(),
                    }
                    .encode();

                    match &route {
                        ActiveRoute::Direct { addr } => {
                            if sock.send_to(&ping_bytes, addr).is_ok() {
                                if let Some(l) = peers.get_mut(pid) {
                                    l.stats.record_tx(ping_bytes.len());
                                }
                            }
                        }
                        ActiveRoute::Relay { via_peer_id } => {
                            // Keep probing direct candidates quietly so we snap back once punch succeeds.
                            for c in &candidates {
                                let _ = sock.send_to(&ping_bytes, c);
                            }
                            if let Some(relay_addr) =
                                peers.get(via_peer_id).and_then(|r| r.active_addr)
                            {
                                let env = Frame {
                                    kind: FrameKind::Relay,
                                    class: TrafficClass::Control,
                                    flags: 0,
                                    seq,
                                    src: self_peer_id.clone(),
                                    dst: pid.clone(),
                                    payload: ping_bytes,
                                }
                                .encode();
                                if sock.send_to(&env, relay_addr).is_ok() {
                                    if let Some(r) = peers.get_mut(via_peer_id) {
                                        r.stats.record_tx(env.len());
                                    }
                                }
                            }
                        }
                        ActiveRoute::Probing => {
                            for c in &candidates {
                                if sock.send_to(&ping_bytes, c).is_ok() {
                                    if let Some(l) = peers.get_mut(pid) {
                                        l.stats.record_tx(ping_bytes.len());
                                    }
                                }
                            }
                            if let Some(addr) = active_addr {
                                let _ = sock.send_to(&ping_bytes, addr);
                            }
                        }
                    }

                    // Emit live stats + path status snapshot to UI.
                    if let Some(link) = peers.get_mut(pid) {
                        link.stats.maybe_roll(now);
                        emit(KernelEvent::PeerUpdate {
                            peer_id: pid.clone(),
                            mode: route_to_mode(&route),
                            rtt_ms: link.effective_rtt_ms(now),
                            endpoint: link.active_addr.map(|a| a.to_string()),
                            stats: link.stats.snapshot(),
                        });
                    }
                }
            }

            // 3. Receive & dispatch incoming UDP frames
            while let Ok((n, from)) = sock.recv_from(&mut buf) {
                let Some(frame) = Frame::decode(&buf[..n]) else {
                    continue;
                };
                handle_incoming_frame(&sock, &mut peers, &self_peer_id, frame, n, from, false, &emit);
            }
        }
    });

    KernelHandle { cmd_tx, evt_rx }
}

#[allow(clippy::too_many_arguments)]
fn send_frame(
    sock: &UdpSocket,
    peers: &mut HashMap<String, PeerLink>,
    self_peer_id: &str,
    dst_peer_id: &str,
    kind: FrameKind,
    class: TrafficClass,
    flags: u8,
    payload: Vec<u8>,
) {
    let now = Instant::now();
    let route = select_route(peers, dst_peer_id, now);
    let seq = if let Some(link) = peers.get_mut(dst_peer_id) {
        link.seq += 1;
        link.seq
    } else {
        return;
    };

    let raw = Frame {
        kind,
        class,
        flags,
        seq,
        src: self_peer_id.to_string(),
        dst: dst_peer_id.to_string(),
        payload,
    }
    .encode();

    match route {
        ActiveRoute::Direct { addr } => {
            if sock.send_to(&raw, addr).is_ok() {
                if let Some(l) = peers.get_mut(dst_peer_id) {
                    l.stats.record_tx(raw.len());
                }
            }
        }
        ActiveRoute::Relay { via_peer_id } => {
            let Some(relay_addr) = peers.get(&via_peer_id).and_then(|r| r.active_addr) else {
                return;
            };
            let env = Frame {
                kind: FrameKind::Relay,
                class,
                flags: 0,
                seq,
                src: self_peer_id.to_string(),
                dst: dst_peer_id.to_string(),
                payload: raw,
            }
            .encode();
            if sock.send_to(&env, relay_addr).is_ok() {
                if let Some(r) = peers.get_mut(&via_peer_id) {
                    r.stats.record_tx(env.len());
                }
            }
        }
        ActiveRoute::Probing => {}
    }
}

#[allow(clippy::too_many_arguments)]
fn handle_incoming_frame(
    sock: &UdpSocket,
    peers: &mut HashMap<String, PeerLink>,
    self_peer_id: &str,
    frame: Frame,
    raw_len: usize,
    from: SocketAddr,
    via_relay: bool,
    emit: &impl Fn(KernelEvent),
) {
    let now = Instant::now();

    // Relay envelope: forward blindly if meant for another peer, otherwise unwrap locally.
    if frame.kind == FrameKind::Relay {
        if frame.dst != self_peer_id {
            if let Some(dst_addr) = peers.get(&frame.dst).and_then(|p| p.active_addr) {
                let bytes = frame.encode();
                if sock.send_to(&bytes, dst_addr).is_ok() {
                    if let Some(src_link) = peers.get_mut(&frame.src) {
                        src_link.stats.record_relay_fwd(bytes.len());
                    }
                }
            }
            return;
        }
        if let Some(inner) = Frame::decode(&frame.payload) {
            handle_incoming_frame(sock, peers, self_peer_id, inner, raw_len, from, true, emit);
        }
        return;
    }

    if let Some(link) = peers.get_mut(&frame.src) {
        link.stats.record_rx(raw_len);
        if !via_relay {
            if !link.candidates.contains(&from) {
                link.candidates.push(from);
            }
            link.active_addr = Some(from);
        }
    } else {
        return;
    }

    match frame.kind {
        FrameKind::Ping => {
            let pong = Frame {
                kind: FrameKind::Pong,
                class: TrafficClass::Control,
                flags: 0,
                seq: frame.seq,
                src: self_peer_id.to_string(),
                dst: frame.src.clone(),
                payload: Vec::new(),
            }
            .encode();

            if via_relay {
                let env = Frame {
                    kind: FrameKind::Relay,
                    class: TrafficClass::Control,
                    flags: 0,
                    seq: frame.seq,
                    src: self_peer_id.to_string(),
                    dst: frame.src,
                    payload: pong,
                }
                .encode();
                let _ = sock.send_to(&env, from);
            } else {
                let _ = sock.send_to(&pong, from);
            }
        }
        FrameKind::Pong => {
            let Some(link) = peers.get_mut(&frame.src) else {
                return;
            };
            let rtt = link.sent_at.remove(&frame.seq).map(|s| s.elapsed().as_millis() as u32);
            if via_relay {
                link.last_relay_pong = Some(now);
                if let Some(ms) = rtt {
                    link.relay_rtt_ms = Some(ms);
                }
            } else {
                link.last_direct_pong = Some(now);
                link.active_addr = Some(from);
                if let Some(ms) = rtt {
                    link.direct_rtt_ms = Some(ms);
                }
            }

            let route = select_route(peers, &frame.src, now);
            if let Some(l) = peers.get(&frame.src) {
                emit(KernelEvent::PeerUpdate {
                    peer_id: frame.src,
                    mode: route_to_mode(&route),
                    rtt_ms: l.effective_rtt_ms(now),
                    endpoint: l.active_addr.map(|a| a.to_string()),
                    stats: l.stats.snapshot(),
                });
            }
        }
        FrameKind::Data => {
            emit(KernelEvent::DataReceived {
                from_peer_id: frame.src,
                class: frame.class,
                payload: frame.payload,
            });
        }
        FrameKind::Relay => unreachable!(),
    }
}
