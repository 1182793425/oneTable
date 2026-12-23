//! Dual-stack background UDP smart transport engine.
//!
//! Automatically detects and races:
//! - LAN IPv4 direct
//! - Global IPv6 direct (separate `[::]:0` socket when OS supports IPv6)
//! - Public IPv4 UDP NAT hole-punching (`srflx` via STUN)
//! - Relay fallback via the lowest-RTT live friend node
//!
//! Continuously promotes better paths, detects link loss, triggers automatic
//! re-probing, and asks signaling to re-broadcast refreshed candidates.

use std::{
    collections::HashMap,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket},
    sync::mpsc::{self, Receiver, Sender},
    thread,
    time::{Duration, Instant},
};

use serde::{Deserialize, Serialize};

use crate::kernel::{
    frame::{Frame, FrameKind, TrafficClass},
    router::{select_route, ActiveRoute, ChannelKind, PeerLink},
    stats::TransferSnapshot,
};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CandidateAddr {
    pub addr: String,
    pub kind: String, // "lan" | "ipv6" | "srflx"
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LinkMode {
    Direct { channel: ChannelKind },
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
    RefreshCandidates,
    #[allow(dead_code)]
    SendData {
        dst_peer_id: String,
        class: TrafficClass,
        payload: Vec<u8>,
    },
    /// Send a burst of payloads (e.g. one video frame's chunks) back-to-back with minimal overhead.
    SendDataBatch {
        dst_peer_id: String,
        class: TrafficClass,
        payloads: Vec<Vec<u8>>,
    },
    Stop,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NatKind {
    Unknown,
    Cone,
    Symmetric,
}

impl NatKind {
    pub fn as_signal_str(self) -> &'static str {
        match self {
            Self::Unknown => "unknown",
            Self::Cone => "full_cone",
            Self::Symmetric => "symmetric",
        }
    }

    pub fn label_zh(self) -> &'static str {
        match self {
            Self::Unknown => "检测中",
            Self::Cone => "锥形 NAT",
            Self::Symmetric => "对称型 NAT",
        }
    }
}

#[derive(Debug, Clone)]
pub enum KernelEvent {
    LocalCandidates {
        candidates: Vec<CandidateAddr>,
        nat_kind: NatKind,
    },
    PeerUpdate {
        peer_id: String,
        mode: LinkMode,
        rtt_ms: Option<u32>,
        endpoint: Option<String>,
        stats: TransferSnapshot,
    },
    /// Fired when a previously connected direct peer drops and STUN/candidate refresh is recommended.
    NeedReconnectRefresh,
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

fn is_global_ipv6(ip: Ipv6Addr) -> bool {
    // Exclude loopback (::1), unspecified (::), link-local (fe80::/10), unique-local (fc00::/7), multicast.
    if ip.is_loopback() || ip.is_unspecified() || ip.is_multicast() {
        return false;
    }
    let first = ip.segments()[0];
    if (first & 0xffc0) == 0xfe80 || (first & 0xfe00) == 0xfc00 {
        return false;
    }
    true
}

fn detect_local_ipv6() -> Option<Ipv6Addr> {
    for probe in [
        "[2400:3200::1]:80",
        "[2402:4e00::]:80",
        "[2606:4700:4700::1111]:80",
    ] {
        if let Ok(sock) = UdpSocket::bind("[::]:0") {
            if sock.connect(probe).is_ok() {
                if let Ok(addr) = sock.local_addr() {
                    if let IpAddr::V6(ip) = addr.ip() {
                        if is_global_ipv6(ip) {
                            return Some(ip);
                        }
                    }
                }
            }
        }
    }
    None
}

/// Binds a dual-stack TCP listener (`[::]:0` with `IPV6_V6ONLY = 0`) so both IPv4 and
/// global IPv6 peers can connect to the exact same port, falling back to `0.0.0.0:0`.
pub fn bind_dual_tcp_listener() -> std::io::Result<std::net::TcpListener> {
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawSocket;
        use windows_sys::Win32::Networking::WinSock::{setsockopt, IPPROTO_IPV6, IPV6_V6ONLY};
        if let Ok(l) = std::net::TcpListener::bind("[::]:0") {
            let raw = l.as_raw_socket() as usize;
            let v6_only: i32 = 0;
            unsafe {
                setsockopt(
                    raw,
                    IPPROTO_IPV6,
                    IPV6_V6ONLY,
                    &v6_only as *const i32 as *const u8,
                    std::mem::size_of::<i32>() as i32,
                );
            }
            return Ok(l);
        }
    }
    std::net::TcpListener::bind("0.0.0.0:0")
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

fn gather_candidates(
    sock_v4: &UdpSocket,
    sock_v6: Option<&UdpSocket>,
    emit_immediate: &impl Fn(Vec<CandidateAddr>, NatKind),
) -> (Vec<CandidateAddr>, NatKind) {
    let mut candidates = Vec::new();
    let v4_port = sock_v4.local_addr().map(|a| a.port()).unwrap_or(0);

    // 1. LAN IPv4 (fastest local discovery — emit immediately!)
    if let Some(lan_ip) = detect_local_ipv4() {
        candidates.push(CandidateAddr {
            addr: format!("{lan_ip}:{v4_port}"),
            kind: "lan".to_string(),
        });
    }

    // 2. Global IPv6 direct (if machine has routable IPv6)
    if let Some(s6) = sock_v6 {
        let v6_port = s6.local_addr().map(|a| a.port()).unwrap_or(0);
        if let Some(g_v6) = detect_local_ipv6() {
            candidates.push(CandidateAddr {
                addr: format!("[{g_v6}]:{v6_port}"),
                kind: "ipv6".to_string(),
            });
        }
    }

    if !candidates.is_empty() {
        emit_immediate(candidates.clone(), NatKind::Unknown);
    }

    // 3. Query our own signalbox STUN first (UDP 8090), then an independent domestic STUN
    //    to accurately classify Cone vs Symmetric NAT and pick the real domestic IP.
    let mut mapped_ports: Vec<SocketAddr> = Vec::new();
    for stun in [
        "121.36.250.174:8090",
        "stun.miwifi.com:3478",
        "stun.chat.bilibili.com:3478",
    ] {
        if let Some(pub_addr) = query_stun(sock_v4, stun) {
            // Only add the FIRST domestic reflexive IP to candidates so proxy split-tunneling
            // doesn't pollute the candidate list with an unusable overseas exit IP.
            if mapped_ports.is_empty() {
                let entry = CandidateAddr {
                    addr: pub_addr.to_string(),
                    kind: "srflx".to_string(),
                };
                if !candidates.contains(&entry) {
                    candidates.push(entry);
                }
            }
            mapped_ports.push(pub_addr);
            if mapped_ports.len() >= 2 {
                break;
            }
        }
    }

    let nat_kind = if mapped_ports.len() >= 2 {
        if mapped_ports[0].port() == mapped_ports[1].port() {
            NatKind::Cone
        } else {
            NatKind::Symmetric
        }
    } else if mapped_ports.len() == 1 {
        NatKind::Cone
    } else {
        NatKind::Unknown
    };

    emit_immediate(candidates.clone(), nat_kind);
    (candidates, nat_kind)
}

fn send_udp_dual(sock_v4: &UdpSocket, sock_v6: Option<&UdpSocket>, data: &[u8], addr: SocketAddr) -> bool {
    match addr {
        SocketAddr::V4(_) => sock_v4.send_to(data, addr).is_ok(),
        SocketAddr::V6(_) => sock_v6.map(|s| s.send_to(data, addr).is_ok()).unwrap_or(false),
    }
}

fn route_to_mode(route: &ActiveRoute) -> LinkMode {
    match route {
        ActiveRoute::Direct { kind, .. } => LinkMode::Direct { channel: *kind },
        ActiveRoute::Relay { via_peer_id } => LinkMode::Relay {
            via_peer_id: via_peer_id.clone(),
        },
        ActiveRoute::Probing => LinkMode::Probing,
    }
}

#[cfg(windows)]
fn tune_udp_socket(sock: &UdpSocket) {
    use std::os::windows::io::AsRawSocket;
    use windows_sys::Win32::Networking::WinSock::{setsockopt, SOL_SOCKET, SO_RCVBUF, SO_SNDBUF};
    let raw = sock.as_raw_socket() as usize;
    let buf_size: i32 = 8 * 1024 * 1024; // 8 MB to eliminate LAN burst packet loss
    unsafe {
        setsockopt(
            raw,
            SOL_SOCKET,
            SO_RCVBUF,
            &buf_size as *const i32 as *const u8,
            std::mem::size_of::<i32>() as i32,
        );
        setsockopt(
            raw,
            SOL_SOCKET,
            SO_SNDBUF,
            &buf_size as *const i32 as *const u8,
            std::mem::size_of::<i32>() as i32,
        );
    }
}

#[cfg(not(windows))]
fn tune_udp_socket(_sock: &UdpSocket) {}

pub fn start_kernel(self_peer_id: String, egui_ctx: eframe::egui::Context) -> KernelHandle {
    let (cmd_tx, cmd_rx) = mpsc::channel::<KernelCmd>();
    let (evt_tx, evt_rx) = mpsc::channel::<KernelEvent>();

    let emit = move |ev: KernelEvent| {
        // Avoid spamming UI repaints on every single raw video chunk;
        // the background remote decoder requests repaint once per completed frame.
        let suppress_repaint = matches!(
            &ev,
            KernelEvent::DataReceived { payload, .. } if payload.first().copied() == Some(0x10)
        );
        let _ = evt_tx.send(ev);
        if !suppress_repaint {
            egui_ctx.request_repaint();
        }
    };

    thread::spawn(move || {
        let Ok(sock_v4) = UdpSocket::bind("0.0.0.0:0") else {
            return;
        };
        tune_udp_socket(&sock_v4);
        let sock_v6 = UdpSocket::bind("[::]:0").ok();
        if let Some(ref s6) = sock_v6 {
            tune_udp_socket(s6);
        }

        let _ = gather_candidates(&sock_v4, sock_v6.as_ref(), &|candidates, nat_kind| {
            emit(KernelEvent::LocalCandidates {
                candidates,
                nat_kind,
            });
        });

        let _ = sock_v4.set_read_timeout(Some(Duration::from_millis(1)));
        if let Some(ref s6) = sock_v6 {
            let _ = s6.set_nonblocking(true);
        }

        let mut peers: HashMap<String, PeerLink> = HashMap::new();
        let mut last_tick = Instant::now() - Duration::from_secs(5);
        let mut tick_count: u64 = 0;
        let mut buf = vec![0u8; 65_535];
        let mut rt_queue: Vec<KernelCmd> = Vec::new();
        let mut stream_queue: Vec<KernelCmd> = Vec::new();

        loop {
            // Drain commands and prioritize Realtime/Control (mouse/keyboard) ahead of video streams.
            while let Ok(cmd) = cmd_rx.try_recv() {
                match cmd {
                    KernelCmd::Stop => return,
                    KernelCmd::SendData { class, .. }
                        if matches!(class, TrafficClass::Realtime | TrafficClass::Control) =>
                    {
                        rt_queue.push(cmd);
                    }
                    KernelCmd::SendData { .. } | KernelCmd::SendDataBatch { .. } => {
                        stream_queue.push(cmd);
                    }
                    other => rt_queue.push(other),
                }
            }

            for cmd in rt_queue.drain(..).chain(stream_queue.drain(..)) {
                match cmd {
                    KernelCmd::UpdatePeer {
                        peer_id,
                        candidates,
                        allow_relay,
                    } => {
                        let entry = peers
                            .entry(peer_id.clone())
                            .or_insert_with(|| PeerLink::new(peer_id));
                        entry.allow_relay = allow_relay;
                        for c in candidates {
                            if let Ok(addr) = c.addr.parse::<SocketAddr>() {
                                entry.add_candidate(addr);
                            }
                        }
                    }
                    KernelCmd::RemovePeer(pid) => {
                        peers.remove(&pid);
                    }
                    KernelCmd::RefreshCandidates => {
                        let _ = gather_candidates(&sock_v4, sock_v6.as_ref(), &|candidates, nat_kind| {
                            emit(KernelEvent::LocalCandidates {
                                candidates,
                                nat_kind,
                            });
                        });
                        let _ = sock_v4.set_read_timeout(Some(Duration::from_millis(1)));
                    }
                    KernelCmd::SendData {
                        dst_peer_id,
                        class,
                        payload,
                    } => {
                        send_frame(
                            &sock_v4,
                            sock_v6.as_ref(),
                            &mut peers,
                            &self_peer_id,
                            &dst_peer_id,
                            FrameKind::Data,
                            class,
                            0,
                            payload,
                        );
                    }
                    KernelCmd::SendDataBatch {
                        dst_peer_id,
                        class,
                        payloads,
                    } => {
                        for payload in payloads {
                            send_frame(
                                &sock_v4,
                                sock_v6.as_ref(),
                                &mut peers,
                                &self_peer_id,
                                &dst_peer_id,
                                FrameKind::Data,
                                class,
                                0,
                                payload,
                            );
                        }
                    }
                    KernelCmd::Stop => return,
                }
            }

            let now = Instant::now();

            // Periodic heartbeat, multi-path upgrade probing, and automatic reconnect.
            if now.duration_since(last_tick) >= Duration::from_millis(1200) {
                last_tick = now;
                tick_count += 1;
                let probe_all_paths = tick_count % 3 == 0;

                let ids: Vec<String> = peers.keys().cloned().collect();
                for pid in &ids {
                    let route = select_route(&peers, pid, now);
                    let need_refresh = peers
                        .get_mut(pid)
                        .map(|l| l.should_request_reconnect(now))
                        .unwrap_or(false);
                    if need_refresh {
                        emit(KernelEvent::NeedReconnectRefresh);
                    }

                    let (seq, candidates) = {
                        let Some(link) = peers.get_mut(pid) else {
                            continue;
                        };
                        link.seq += 1;
                        link.sent_at.insert(link.seq, now);
                        if link.sent_at.len() > 24 {
                            let min_keep = link.seq.saturating_sub(18);
                            link.sent_at.retain(|k, _| *k >= min_keep);
                        }
                        (link.seq, link.candidates.clone())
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
                        ActiveRoute::Direct { addr, .. } => {
                            if send_udp_dual(&sock_v4, sock_v6.as_ref(), &ping_bytes, *addr) {
                                if let Some(l) = peers.get_mut(pid) {
                                    l.stats.record_tx(ping_bytes.len());
                                }
                            }
                            // Periodically probe alternate candidates (e.g., LAN / IPv6) to upgrade path automatically.
                            if probe_all_paths {
                                for c in &candidates {
                                    if c != addr {
                                        let _ = send_udp_dual(&sock_v4, sock_v6.as_ref(), &ping_bytes, *c);
                                    }
                                }
                            }
                        }
                        ActiveRoute::Relay { via_peer_id } => {
                            // Aggressively probe direct candidates to recover direct P2P ASAP.
                            for c in &candidates {
                                let _ = send_udp_dual(&sock_v4, sock_v6.as_ref(), &ping_bytes, *c);
                            }
                            if let Some((relay_addr, _, _)) =
                                peers.get(via_peer_id).and_then(|r| r.best_direct_path(now))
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
                                if send_udp_dual(&sock_v4, sock_v6.as_ref(), &env, relay_addr) {
                                    if let Some(r) = peers.get_mut(via_peer_id) {
                                        r.stats.record_tx(env.len());
                                    }
                                }
                            }
                        }
                        ActiveRoute::Probing => {
                            for c in &candidates {
                                if send_udp_dual(&sock_v4, sock_v6.as_ref(), &ping_bytes, *c) {
                                    if let Some(l) = peers.get_mut(pid) {
                                        l.stats.record_tx(ping_bytes.len());
                                    }
                                }
                            }
                        }
                    }

                    if let Some(link) = peers.get_mut(pid) {
                        link.stats.maybe_roll(now);
                        let endpoint = link
                            .best_direct_path(now)
                            .map(|(a, _, _)| a.to_string());
                        emit(KernelEvent::PeerUpdate {
                            peer_id: pid.clone(),
                            mode: route_to_mode(&route),
                            rtt_ms: link.effective_rtt_ms(now),
                            endpoint,
                            stats: link.stats.snapshot(),
                        });
                    }
                }
            }

            // Receive on IPv4 socket
            while let Ok((n, from)) = sock_v4.recv_from(&mut buf) {
                if let Some(frame) = Frame::decode(&buf[..n]) {
                    handle_incoming_frame(
                        &sock_v4,
                        sock_v6.as_ref(),
                        &mut peers,
                        &self_peer_id,
                        frame,
                        n,
                        from,
                        false,
                        &emit,
                    );
                }
            }

            // Receive on IPv6 socket (if available)
            if let Some(ref s6) = sock_v6 {
                while let Ok((n, from)) = s6.recv_from(&mut buf) {
                    if let Some(frame) = Frame::decode(&buf[..n]) {
                        handle_incoming_frame(
                            &sock_v4,
                            Some(s6),
                            &mut peers,
                            &self_peer_id,
                            frame,
                            n,
                            from,
                            false,
                            &emit,
                        );
                    }
                }
            }
        }
    });

    KernelHandle { cmd_tx, evt_rx }
}

#[allow(clippy::too_many_arguments)]
fn send_frame(
    sock_v4: &UdpSocket,
    sock_v6: Option<&UdpSocket>,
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
        ActiveRoute::Direct { addr, .. } => {
            if send_udp_dual(sock_v4, sock_v6, &raw, addr) {
                if let Some(l) = peers.get_mut(dst_peer_id) {
                    l.stats.record_tx(raw.len());
                }
            }
        }
        ActiveRoute::Relay { via_peer_id } => {
            let Some((relay_addr, _, _)) =
                peers.get(&via_peer_id).and_then(|r| r.best_direct_path(now))
            else {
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
            if send_udp_dual(sock_v4, sock_v6, &env, relay_addr) {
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
    sock_v4: &UdpSocket,
    sock_v6: Option<&UdpSocket>,
    peers: &mut HashMap<String, PeerLink>,
    self_peer_id: &str,
    frame: Frame,
    raw_len: usize,
    from: SocketAddr,
    via_relay: bool,
    emit: &impl Fn(KernelEvent),
) {
    let now = Instant::now();

    if frame.kind == FrameKind::Relay {
        if frame.dst != self_peer_id {
            if let Some((dst_addr, _, _)) =
                peers.get(&frame.dst).and_then(|p| p.best_direct_path(now))
            {
                let bytes = frame.encode();
                if send_udp_dual(sock_v4, sock_v6, &bytes, dst_addr) {
                    if let Some(src_link) = peers.get_mut(&frame.src) {
                        src_link.stats.record_relay_fwd(bytes.len());
                    }
                }
            }
            return;
        }
        if let Some(inner) = Frame::decode(&frame.payload) {
            handle_incoming_frame(sock_v4, sock_v6, peers, self_peer_id, inner, raw_len, from, true, emit);
        }
        return;
    }

    if let Some(link) = peers.get_mut(&frame.src) {
        link.stats.record_rx(raw_len);
        if !via_relay {
            link.add_candidate(from);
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
                let _ = send_udp_dual(sock_v4, sock_v6, &env, from);
            } else {
                let _ = send_udp_dual(sock_v4, sock_v6, &pong, from);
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
                link.record_direct_pong(from, rtt, now);
            }

            let route = select_route(peers, &frame.src, now);
            if let Some(l) = peers.get(&frame.src) {
                let endpoint = l.best_direct_path(now).map(|(a, _, _)| a.to_string());
                emit(KernelEvent::PeerUpdate {
                    peer_id: frame.src,
                    mode: route_to_mode(&route),
                    rtt_ms: l.effective_rtt_ms(now),
                    endpoint,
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
