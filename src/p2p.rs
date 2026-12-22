use std::{
    collections::HashMap,
    net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket},
    sync::mpsc::{self, Receiver, Sender},
    thread,
    time::{Duration, Instant},
};

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CandidateAddr {
    pub addr: String,
    pub kind: String, // "lan" | "ipv6" | "srflx"
}

#[derive(Debug, Clone)]
pub struct PeerTarget {
    pub peer_id: String,
    pub candidates: Vec<SocketAddr>,
    pub last_pong: Option<Instant>,
    pub rtt_ms: Option<u32>,
    pub active_addr: Option<SocketAddr>,
    pub seq: u64,
    pub sent_at: HashMap<u64, Instant>,
}

#[derive(Debug, Clone)]
pub enum P2pCmd {
    UpdatePeer {
        peer_id: String,
        candidates: Vec<CandidateAddr>,
    },
    RemovePeer(String),
    Stop,
}

#[derive(Debug, Clone)]
pub enum P2pEvent {
    LocalCandidates(Vec<CandidateAddr>),
    PeerStatus {
        peer_id: String,
        rtt_ms: Option<u32>,
        direct_addr: Option<String>,
        alive: bool,
    },
}

pub struct P2pHandle {
    pub cmd_tx: Sender<P2pCmd>,
    pub evt_rx: Receiver<P2pEvent>,
}

/// Wire format for lightweight UDP heartbeat packets (no heavy payload).
const MAGIC: &[u8; 4] = b"OTHB";
const KIND_PING: u8 = 1;
const KIND_PONG: u8 = 2;

fn build_packet(kind: u8, seq: u64, peer_id: &str) -> Vec<u8> {
    let pid = peer_id.as_bytes();
    let len = pid.len().min(64) as u8;
    let mut buf = Vec::with_capacity(14 + len as usize);
    buf.extend_from_slice(MAGIC);
    buf.push(kind);
    buf.extend_from_slice(&seq.to_be_bytes());
    buf.push(len);
    buf.extend_from_slice(&pid[..len as usize]);
    buf
}

fn parse_packet(data: &[u8]) -> Option<(u8, u64, String)> {
    if data.len() < 14 || &data[0..4] != MAGIC {
        return None;
    }
    let kind = data[4];
    let seq = u64::from_be_bytes(data[5..13].try_into().ok()?);
    let len = data[13] as usize;
    if data.len() < 14 + len {
        return None;
    }
    let peer_id = String::from_utf8(data[14..14 + len].to_vec()).ok()?;
    Some((kind, seq, peer_id))
}

/// Discover local outbound LAN IPv4 address using a non-sending UDP connect trick.
fn detect_local_ipv4() -> Option<Ipv4Addr> {
    let sock = UdpSocket::bind("0.0.0.0:0").ok()?;
    sock.connect("223.5.5.5:80").ok()?;
    match sock.local_addr().ok()?.ip() {
        IpAddr::V4(ip) if !ip.is_loopback() => Some(ip),
        _ => None,
    }
}

/// Minimal RFC 5389 STUN Binding Request over the same UDP socket to learn public IP:port.
fn query_stun(sock: &UdpSocket, stun_server: &str) -> Option<SocketAddr> {
    let server_addr: SocketAddr = std::net::ToSocketAddrs::to_socket_addrs(stun_server)
        .ok()?
        .find(|a| a.is_ipv4())?;

    let mut req = [0u8; 20];
    req[0] = 0x00;
    req[1] = 0x01; // Binding Request
    req[4..8].copy_from_slice(&0x2112_A442u32.to_be_bytes()); // Magic cookie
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
        // XOR-MAPPED-ADDRESS (0x0020)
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

pub fn start_heartbeat_engine(
    self_peer_id: String,
    egui_ctx: eframe::egui::Context,
) -> P2pHandle {
    let (cmd_tx, cmd_rx) = mpsc::channel::<P2pCmd>();
    let (evt_tx, evt_rx) = mpsc::channel::<P2pEvent>();

    let emit = move |ev: P2pEvent| {
        let _ = evt_tx.send(ev);
        egui_ctx.request_repaint();
    };

    thread::spawn(move || {
        let Ok(sock) = UdpSocket::bind("0.0.0.0:0") else {
            return;
        };
        let local_port = sock.local_addr().map(|a| a.port()).unwrap_or(0);

        // Gather LAN candidate first and emit IMMEDIATELY so same-LAN / loopback connects in <100ms!
        let mut candidates = Vec::new();
        if let Some(lan_ip) = detect_local_ipv4() {
            candidates.push(CandidateAddr {
                addr: format!("{lan_ip}:{local_port}"),
                kind: "lan".to_string(),
            });
            emit(P2pEvent::LocalCandidates(candidates.clone()));
        }
        // Then query STUN to append public srflx address for cross-NAT hole punching.
        let stun_servers = [
            "stun.miwifi.com:3478",
            "stun.qq.com:3478",
            "stun.cloudflare.com:3478",
        ];
        for s in stun_servers {
            if let Some(pub_addr) = query_stun(&sock, s) {
                let entry = CandidateAddr {
                    addr: pub_addr.to_string(),
                    kind: "srflx".to_string(),
                };
                if !candidates.contains(&entry) {
                    candidates.push(entry);
                    emit(P2pEvent::LocalCandidates(candidates.clone()));
                }
                break;
            }
        }
        if candidates.is_empty() {
            emit(P2pEvent::LocalCandidates(candidates));
        }

        let _ = sock.set_read_timeout(Some(Duration::from_millis(80)));

        let mut peers: HashMap<String, PeerTarget> = HashMap::new();
        let mut last_ping = Instant::now() - Duration::from_secs(5);
        let mut buf = [0u8; 1024];

        loop {
            // Handle UI/signaling commands
            while let Ok(cmd) = cmd_rx.try_recv() {
                match cmd {
                    P2pCmd::UpdatePeer {
                        peer_id,
                        candidates,
                    } => {
                        let parsed: Vec<SocketAddr> = candidates
                            .into_iter()
                            .filter_map(|c| c.addr.parse::<SocketAddr>().ok())
                            .collect();
                        let entry = peers.entry(peer_id.clone()).or_insert_with(|| PeerTarget {
                            peer_id,
                            candidates: Vec::new(),
                            last_pong: None,
                            rtt_ms: None,
                            active_addr: None,
                            seq: 0,
                            sent_at: HashMap::new(),
                        });
                        entry.candidates = parsed;
                    }
                    P2pCmd::RemovePeer(pid) => {
                        peers.remove(&pid);
                    }
                    P2pCmd::Stop => return,
                }
            }

            // Send lightweight UDP heartbeat ping every 1.2s
            if last_ping.elapsed() >= Duration::from_millis(1200) {
                last_ping = Instant::now();
                let now = Instant::now();
                for target in peers.values_mut() {
                    target.seq += 1;
                    let pkt = build_packet(KIND_PING, target.seq, &self_peer_id);
                    target.sent_at.insert(target.seq, now);
                    if target.sent_at.len() > 16 {
                        let min_keep = target.seq.saturating_sub(12);
                        target.sent_at.retain(|k, _| *k >= min_keep);
                    }

                    // If already connected directly, ping active_addr; otherwise probe all candidates to punch hole.
                    let alive = target
                        .last_pong
                        .map(|t| t.elapsed() < Duration::from_secs(5))
                        .unwrap_or(false);

                    if alive {
                        if let Some(addr) = target.active_addr {
                            let _ = sock.send_to(&pkt, addr);
                        }
                    } else {
                        for addr in &target.candidates {
                            let _ = sock.send_to(&pkt, addr);
                        }
                        if target.rtt_ms.is_some() {
                            target.rtt_ms = None;
                            emit(P2pEvent::PeerStatus {
                                peer_id: target.peer_id.clone(),
                                rtt_ms: None,
                                direct_addr: None,
                                alive: false,
                            });
                        }
                    }
                }
            }

            // Receive incoming UDP ping/pong packets
            while let Ok((n, from)) = sock.recv_from(&mut buf) {
                let Some((kind, seq, from_peer_id)) = parse_packet(&buf[..n]) else {
                    continue;
                };
                if kind == KIND_PING {
                    let pong = build_packet(KIND_PONG, seq, &self_peer_id);
                    let _ = sock.send_to(&pong, from);
                    // Learning peer's reflexive address helps symmetric/cone punch succeed faster.
                    if let Some(t) = peers.get_mut(&from_peer_id) {
                        if !t.candidates.contains(&from) {
                            t.candidates.push(from);
                        }
                    }
                } else if kind == KIND_PONG {
                    if let Some(t) = peers.get_mut(&from_peer_id) {
                        t.last_pong = Some(Instant::now());
                        t.active_addr = Some(from);
                        if let Some(sent) = t.sent_at.remove(&seq) {
                            let rtt = sent.elapsed().as_millis() as u32;
                            t.rtt_ms = Some(rtt);
                            emit(P2pEvent::PeerStatus {
                                peer_id: t.peer_id.clone(),
                                rtt_ms: Some(rtt),
                                direct_addr: Some(from.to_string()),
                                alive: true,
                            });
                        }
                    }
                }
            }
        }
    });

    P2pHandle { cmd_tx, evt_rx }
}
