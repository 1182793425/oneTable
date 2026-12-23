//! Tokio + socket2 async dual-stack UDP smart transport kernel.
//!
//! Uses proven open-source foundations:
//! - `tokio` async I/O runtime (zero busy-waiting, crisp timer cadence)
//! - `socket2` cross-platform socket tuning (4 MB OS UDP buffers)
//! - RFC 5389 STUN with strict Transaction-ID matching & parallel queries
//! - RFC 6298 EWMA smoothed RTT, jitter (`rttvar`), and sliding-window packet loss
//! - RFC 8445 ICE-style path priority (`Lan > Ipv6 > P2p > Relay`) + hysteresis
//! - Built-in paced UDP echo quality speedtest (`SpeedtestResult`)

use std::{
    collections::HashMap,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    sync::Arc,
    thread,
    time::{Duration, Instant},
};

use serde::{Deserialize, Serialize};
use socket2::{Domain, Protocol, Socket, Type};
use tokio::{
    net::UdpSocket,
    sync::mpsc::{self, UnboundedReceiver, UnboundedSender},
    time,
};

use crate::{
    kernel::{
        frame::{Frame, FrameKind, TrafficClass},
        router::{select_route, ActiveRoute, ChannelKind, PeerLink},
        stats::TransferSnapshot,
    },
    logger,
};

const UDP_BUF_BYTES: usize = 4 * 1024 * 1024;
const SPEEDTEST_MAGIC: &[u8; 4] = b"OTST";
const SPEEDTEST_PROBES: u32 = 30;
const SPEEDTEST_PAYLOAD_LEN: usize = 1200;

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
pub struct SpeedtestResult {
    pub peer_id: String,
    pub sent: u32,
    pub received: u32,
    pub min_ms: f32,
    pub avg_ms: f32,
    pub max_ms: f32,
    pub jitter_ms: f32,
    pub loss_pct: f32,
    pub est_mbps: f32,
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
    RunSpeedtest(String),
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
        jitter_ms: u32,
        loss_pct: f32,
        endpoint: Option<String>,
        stats: TransferSnapshot,
    },
    NeedReconnectRefresh,
    SpeedtestDone(SpeedtestResult),
}

pub struct KernelHandle {
    pub cmd_tx: UnboundedSender<KernelCmd>,
    pub evt_rx: UnboundedReceiver<KernelEvent>,
}

struct ActiveSpeedtest {
    peer_id: String,
    sent: u32,
    received: u32,
    bytes_received: u64,
    started_at: Instant,
    last_send_at: Instant,
    sent_times: HashMap<u32, Instant>,
    rtts_ms: Vec<f32>,
}

impl ActiveSpeedtest {
    fn new(peer_id: String) -> Self {
        let now = Instant::now();
        Self {
            peer_id,
            sent: 0,
            received: 0,
            bytes_received: 0,
            started_at: now,
            last_send_at: now - Duration::from_millis(100),
            sent_times: HashMap::new(),
            rtts_ms: Vec::with_capacity(SPEEDTEST_PROBES as usize),
        }
    }

    fn finish(self) -> SpeedtestResult {
        let elapsed = self.started_at.elapsed().as_secs_f32().max(0.05);
        let (min_ms, avg_ms, max_ms, jitter_ms) = if self.rtts_ms.is_empty() {
            (0.0, 0.0, 0.0, 0.0)
        } else {
            let min = self.rtts_ms.iter().copied().fold(f32::INFINITY, f32::min);
            let max = self.rtts_ms.iter().copied().fold(0.0_f32, f32::max);
            let avg = self.rtts_ms.iter().sum::<f32>() / self.rtts_ms.len() as f32;
            let mut jit_sum = 0.0_f32;
            for w in self.rtts_ms.windows(2) {
                jit_sum += (w[1] - w[0]).abs();
            }
            let jitter = if self.rtts_ms.len() > 1 {
                jit_sum / (self.rtts_ms.len() - 1) as f32
            } else {
                0.0
            };
            (min, avg, max, jitter)
        };
        let sent = self.sent.max(1);
        let loss_pct = ((sent.saturating_sub(self.received)) as f32 / sent as f32) * 100.0;
        let est_mbps = (self.bytes_received as f32 * 8.0) / elapsed / 1_000_000.0;
        SpeedtestResult {
            peer_id: self.peer_id,
            sent: self.sent,
            received: self.received,
            min_ms,
            avg_ms,
            max_ms,
            jitter_ms,
            loss_pct,
            est_mbps,
        }
    }
}

fn create_tuned_udp(v6: bool) -> std::io::Result<UdpSocket> {
    let domain = if v6 { Domain::IPV6 } else { Domain::IPV4 };
    let sock = Socket::new(domain, Type::DGRAM, Some(Protocol::UDP))?;
    let _ = sock.set_recv_buffer_size(UDP_BUF_BYTES);
    let _ = sock.set_send_buffer_size(UDP_BUF_BYTES);
    sock.set_nonblocking(true)?;
    if v6 {
        let _ = sock.set_only_v6(true);
        sock.bind(&SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), 0).into())?;
    } else {
        sock.bind(&SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0).into())?;
    }
    UdpSocket::from_std(sock.into())
}

fn detect_local_ipv4() -> Option<Ipv4Addr> {
    let s = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    s.connect("223.5.5.5:80").ok()?;
    match s.local_addr().ok()?.ip() {
        IpAddr::V4(ip) if !ip.is_loopback() => Some(ip),
        _ => None,
    }
}

fn is_global_ipv6(ip: Ipv6Addr) -> bool {
    if ip.is_loopback() || ip.is_unspecified() || ip.is_multicast() {
        return false;
    }
    let first = ip.segments()[0];
    (first & 0xffc0) != 0xfe80 && (first & 0xfe00) != 0xfc00
}

fn detect_local_ipv6() -> Option<Ipv6Addr> {
    for probe in [
        "[2400:3200::1]:80",
        "[2402:4e00::]:80",
        "[2606:4700:4700::1111]:80",
    ] {
        if let Ok(s) = std::net::UdpSocket::bind("[::]:0") {
            if s.connect(probe).is_ok() {
                if let Ok(addr) = s.local_addr() {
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

fn make_stun_request(tx_id: [u8; 12]) -> [u8; 20] {
    let mut req = [0u8; 20];
    req[0] = 0x00;
    req[1] = 0x01; // Binding Request
    req[4..8].copy_from_slice(&0x2112_A442u32.to_be_bytes());
    req[8..20].copy_from_slice(&tx_id);
    req
}

fn parse_stun_binding_response(buf: &[u8], expected_tx: &[u8; 12]) -> Option<SocketAddr> {
    if buf.len() < 20 || buf[0] != 0x01 || buf[1] != 0x01 || &buf[8..20] != expected_tx {
        return None;
    }
    let mut pos = 20;
    while pos + 4 <= buf.len() {
        let attr_type = u16::from_be_bytes([buf[pos], buf[pos + 1]]);
        let attr_len = u16::from_be_bytes([buf[pos + 2], buf[pos + 3]]) as usize;
        pos += 4;
        if pos + attr_len > buf.len() {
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

async fn gather_candidates_async(
    sock_v4: &Arc<UdpSocket>,
    sock_v6: Option<&Arc<UdpSocket>>,
    pending_stun: &mut HashMap<[u8; 12], String>,
    emit: &impl Fn(KernelEvent),
) -> (Vec<CandidateAddr>, NatKind) {
    let mut candidates = Vec::new();
    let v4_port = sock_v4.local_addr().map(|a| a.port()).unwrap_or(0);

    if let Some(lan_ip) = detect_local_ipv4() {
        candidates.push(CandidateAddr {
            addr: format!("{lan_ip}:{v4_port}"),
            kind: "lan".to_string(),
        });
    }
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
        logger::info(
            "kernel",
            format!(
                "发现本地候选：{}",
                candidates
                    .iter()
                    .map(|c| format!("[{}]{}", c.kind, c.addr))
                    .collect::<Vec<_>>()
                    .join(" ")
            ),
        );
        emit(KernelEvent::LocalCandidates {
            candidates: candidates.clone(),
            nat_kind: NatKind::Unknown,
        });
    }

    // Fire RFC 5389 STUN requests concurrently on the SAME UDP socket so mapped ports are exact!
    let servers = [
        "121.36.250.174:8090",
        "stun.miwifi.com:3478",
        "stun.chat.bilibili.com:3478",
    ];
    let now_nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    for (i, srv) in servers.iter().enumerate() {
        if let Ok(mut addrs) = std::net::ToSocketAddrs::to_socket_addrs(srv) {
            if let Some(addr) = addrs.find(|a| a.is_ipv4()) {
                let mut tx = [0u8; 12];
                let stamp = now_nanos.wrapping_add((i as u128) * 1009).to_be_bytes();
                tx.copy_from_slice(&stamp[4..16]);
                pending_stun.insert(tx, (*srv).to_string());
                let req = make_stun_request(tx);
                let _ = sock_v4.send_to(&req, addr).await;
            }
        }
    }

    (candidates, NatKind::Unknown)
}

async fn send_udp_dual(
    sock_v4: &UdpSocket,
    sock_v6: Option<&Arc<UdpSocket>>,
    data: &[u8],
    addr: SocketAddr,
) -> bool {
    match addr {
        SocketAddr::V4(_) => sock_v4.send_to(data, addr).await.is_ok(),
        SocketAddr::V6(_) => match sock_v6 {
            Some(s6) => s6.send_to(data, addr).await.is_ok(),
            None => false,
        },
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

fn emit_peer_state(
    peer_id: &str,
    link: &mut PeerLink,
    now: Instant,
    route: &ActiveRoute,
    emit: &impl Fn(KernelEvent),
) {
    link.stats.maybe_roll(now);
    let (rtt_ms, jitter_ms, loss_pct) = link.quality_snapshot(now);
    let endpoint = link
        .best_direct_path_readonly(now)
        .map(|(a, _, _)| a.to_string());
    emit(KernelEvent::PeerUpdate {
        peer_id: peer_id.to_string(),
        mode: route_to_mode(route),
        rtt_ms,
        jitter_ms,
        loss_pct,
        endpoint,
        stats: link.stats.snapshot(),
    });
}

pub fn start_kernel(self_peer_id: String, egui_ctx: eframe::egui::Context) -> KernelHandle {
    let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel::<KernelCmd>();
    let (evt_tx, evt_rx) = mpsc::unbounded_channel::<KernelEvent>();

    let emit = move |ev: KernelEvent| {
        let _ = evt_tx.send(ev);
        egui_ctx.request_repaint();
    };

    thread::spawn(move || {
        let Ok(rt) = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        else {
            logger::error("kernel", "无法创建 tokio 运行时");
            return;
        };

        rt.block_on(async move {
            let sock_v4 = match create_tuned_udp(false) {
                Ok(s) => Arc::new(s),
                Err(e) => {
                    logger::error("kernel", format!("绑定 IPv4 UDP 失败：{e}"));
                    return;
                }
            };
            let sock_v6 = create_tuned_udp(true).ok().map(Arc::new);
            logger::info(
                "kernel",
                format!(
                    "tokio 内核启动：IPv4={} IPv6={}",
                    sock_v4.local_addr().map(|a| a.to_string()).unwrap_or_default(),
                    sock_v6
                        .as_ref()
                        .and_then(|s| s.local_addr().ok())
                        .map(|a| a.to_string())
                        .unwrap_or_else(|| "不可用".to_string())
                ),
            );

            let mut pending_stun: HashMap<[u8; 12], String> = HashMap::new();
            let mut stun_results: Vec<(String, SocketAddr)> = Vec::new();
            let (mut local_candidates, _) =
                gather_candidates_async(&sock_v4, sock_v6.as_ref(), &mut pending_stun, &emit).await;

            let mut peers: HashMap<String, PeerLink> = HashMap::new();
            let mut active_test: Option<ActiveSpeedtest> = None;

            let mut hb_tick = time::interval(Duration::from_millis(500));
            let mut test_tick = time::interval(Duration::from_millis(20));
            let mut tick_count: u64 = 0;

            let mut buf_v4 = vec![0u8; 65_535];
            let mut buf_v6 = vec![0u8; 65_535];

            loop {
                tokio::select! {
                    Some(cmd) = cmd_rx.recv() => {
                        match cmd {
                            KernelCmd::UpdatePeer { peer_id, candidates, allow_relay } => {
                                let entry = peers
                                    .entry(peer_id.clone())
                                    .or_insert_with(|| PeerLink::new(peer_id.clone()));
                                entry.allow_relay = allow_relay;
                                for c in candidates {
                                    if let Ok(addr) = c.addr.parse::<SocketAddr>() {
                                        entry.add_candidate(addr);
                                    }
                                }
                                logger::info("kernel", format!("更新成员 {peer_id} 候选（{} 个）", entry.candidates.len()));
                            }
                            KernelCmd::RemovePeer(pid) => {
                                peers.remove(&pid);
                            }
                            KernelCmd::RefreshCandidates => {
                                pending_stun.clear();
                                stun_results.clear();
                                let (c, _) = gather_candidates_async(&sock_v4, sock_v6.as_ref(), &mut pending_stun, &emit).await;
                                local_candidates = c;
                            }
                            KernelCmd::RunSpeedtest(pid) => {
                                logger::info("speedtest", format!("开始测速：{pid}（{SPEEDTEST_PROBES} 包）"));
                                active_test = Some(ActiveSpeedtest::new(pid));
                            }
                            KernelCmd::Stop => {
                                logger::info("kernel", "内核已停止");
                                return;
                            }
                        }
                    }

                    res = sock_v4.recv_from(&mut buf_v4) => {
                        if let Ok((n, from)) = res {
                            let pkt = &buf_v4[..n];
                            // Handle STUN Binding Response first
                            if pkt.len() >= 20 && pkt[0] == 0x01 && pkt[1] == 0x01 {
                                let tx: [u8; 12] = pkt[8..20].try_into().unwrap_or([0; 12]);
                                if let Some(srv) = pending_stun.remove(&tx) {
                                    if let Some(mapped) = parse_stun_binding_response(pkt, &tx) {
                                        logger::info("stun", format!("{srv} -> {mapped}"));
                                        if stun_results.is_empty() {
                                            let entry = CandidateAddr {
                                                addr: mapped.to_string(),
                                                kind: "srflx".to_string(),
                                            };
                                            if !local_candidates.contains(&entry) {
                                                local_candidates.push(entry);
                                            }
                                        }
                                        stun_results.push((srv, mapped));
                                        let local_nat = if stun_results.len() >= 2 {
                                            if stun_results[0].1.port() == stun_results[1].1.port() {
                                                NatKind::Cone
                                            } else {
                                                NatKind::Symmetric
                                            }
                                        } else {
                                            NatKind::Cone
                                        };
                                        emit(KernelEvent::LocalCandidates {
                                            candidates: local_candidates.clone(),
                                            nat_kind: local_nat,
                                        });
                                    }
                                }
                                continue;
                            }
                            if let Some(frame) = Frame::decode(pkt) {
                                handle_incoming_frame(
                                    &sock_v4,
                                    sock_v6.as_ref(),
                                    &mut peers,
                                    &self_peer_id,
                                    &mut active_test,
                                    frame,
                                    n,
                                    from,
                                    false,
                                    &emit,
                                ).await;
                            }
                        }
                    }

                    res = async {
                        match &sock_v6 {
                            Some(s6) => s6.recv_from(&mut buf_v6).await,
                            None => std::future::pending().await,
                        }
                    } => {
                        if let Ok((n, from)) = res {
                            if let Some(frame) = Frame::decode(&buf_v6[..n]) {
                                handle_incoming_frame(
                                    &sock_v4,
                                    sock_v6.as_ref(),
                                    &mut peers,
                                    &self_peer_id,
                                    &mut active_test,
                                    frame,
                                    n,
                                    from,
                                    false,
                                    &emit,
                                ).await;
                            }
                        }
                    }

                    _ = hb_tick.tick() => {
                        tick_count += 1;
                        let now = Instant::now();
                        let ids: Vec<String> = peers.keys().cloned().collect();

                        for pid in &ids {
                            if let Some(l) = peers.get_mut(pid) {
                                l.sweep_timed_out_probes(now);
                            }
                            let route = select_route(&mut peers, pid, now);
                            let is_probing = matches!(route, ActiveRoute::Probing);
                            // Probe fast (500ms) while connecting, steady (1000ms) when stable.
                            if !is_probing && tick_count % 2 != 0 {
                                if let Some(link) = peers.get_mut(pid) {
                                    emit_peer_state(pid, link, now, &route, &emit);
                                }
                                continue;
                            }

                            let need_refresh = peers
                                .get_mut(pid)
                                .map(|l| l.should_request_reconnect(now))
                                .unwrap_or(false);
                            if need_refresh {
                                logger::warn("kernel", format!("与 {pid} 直连中断，请求刷新候选地址"));
                                emit(KernelEvent::NeedReconnectRefresh);
                            }

                            let probe_all_paths = tick_count % 6 == 0;
                            let (seq, candidates) = {
                                let Some(link) = peers.get_mut(pid) else {
                                    continue;
                                };
                                link.seq += 1;
                                if link.sent_at.len() > 48 {
                                    let min_keep = link.seq.saturating_sub(32);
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
                                    if let Some(l) = peers.get_mut(pid) {
                                        l.sent_at.insert(seq, (now, Some(*addr)));
                                    }
                                    if send_udp_dual(&sock_v4, sock_v6.as_ref(), &ping_bytes, *addr).await {
                                        if let Some(l) = peers.get_mut(pid) {
                                            l.stats.record_tx(ping_bytes.len());
                                        }
                                    }
                                    if probe_all_paths {
                                        for c in &candidates {
                                            if c != addr {
                                                let _ = send_udp_dual(&sock_v4, sock_v6.as_ref(), &ping_bytes, *c).await;
                                            }
                                        }
                                    }
                                }
                                ActiveRoute::Relay { via_peer_id } => {
                                    for c in &candidates {
                                        let _ = send_udp_dual(&sock_v4, sock_v6.as_ref(), &ping_bytes, *c).await;
                                    }
                                    if let Some((relay_addr, _, _)) =
                                        peers.get(via_peer_id).and_then(|r| r.best_direct_path_readonly(now))
                                    {
                                        if let Some(l) = peers.get_mut(pid) {
                                            l.sent_at.insert(seq, (now, None));
                                        }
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
                                        if send_udp_dual(&sock_v4, sock_v6.as_ref(), &env, relay_addr).await {
                                            if let Some(r) = peers.get_mut(via_peer_id) {
                                                r.stats.record_tx(env.len());
                                            }
                                        }
                                    }
                                }
                                ActiveRoute::Probing => {
                                    for c in &candidates {
                                        if send_udp_dual(&sock_v4, sock_v6.as_ref(), &ping_bytes, *c).await {
                                            if let Some(l) = peers.get_mut(pid) {
                                                l.stats.record_tx(ping_bytes.len());
                                            }
                                        }
                                    }
                                }
                            }

                            if let Some(link) = peers.get_mut(pid) {
                                emit_peer_state(pid, link, now, &route, &emit);
                            }
                        }
                    }

                    _ = test_tick.tick(), if active_test.is_some() => {
                        let now = Instant::now();
                        let mut finished = false;
                        if let Some(ref mut st) = active_test {
                            if st.sent < SPEEDTEST_PROBES && st.last_send_at.elapsed() >= Duration::from_millis(35) {
                                let seq = st.sent + 1;
                                st.sent = seq;
                                st.last_send_at = now;
                                st.sent_times.insert(seq, now);

                                let mut payload = vec![0u8; SPEEDTEST_PAYLOAD_LEN];
                                payload[0..4].copy_from_slice(SPEEDTEST_MAGIC);
                                payload[4..8].copy_from_slice(&seq.to_be_bytes());
                                payload[8] = 0; // 0 = request

                                let pid = st.peer_id.clone();
                                let route = select_route(&mut peers, &pid, now);
                                let frame = Frame {
                                    kind: FrameKind::Data,
                                    class: TrafficClass::Realtime,
                                    flags: 0,
                                    seq: seq as u64,
                                    src: self_peer_id.clone(),
                                    dst: pid.clone(),
                                    payload,
                                }.encode();

                                match route {
                                    ActiveRoute::Direct { addr, .. } => {
                                        if send_udp_dual(&sock_v4, sock_v6.as_ref(), &frame, addr).await {
                                            if let Some(l) = peers.get_mut(&pid) {
                                                l.stats.record_tx(frame.len());
                                            }
                                        }
                                    }
                                    ActiveRoute::Relay { via_peer_id } => {
                                        if let Some((relay_addr, _, _)) =
                                            peers.get(&via_peer_id).and_then(|r| r.best_direct_path_readonly(now))
                                        {
                                            let env = Frame {
                                                kind: FrameKind::Relay,
                                                class: TrafficClass::Realtime,
                                                flags: 0,
                                                seq: seq as u64,
                                                src: self_peer_id.clone(),
                                                dst: pid,
                                                payload: frame,
                                            }.encode();
                                            let _ = send_udp_dual(&sock_v4, sock_v6.as_ref(), &env, relay_addr).await;
                                        }
                                    }
                                    ActiveRoute::Probing => {}
                                }
                            } else if st.sent >= SPEEDTEST_PROBES
                                && (st.received >= SPEEDTEST_PROBES
                                    || st.last_send_at.elapsed() >= Duration::from_millis(600))
                            {
                                finished = true;
                            }
                        }
                        if finished {
                            if let Some(st) = active_test.take() {
                                let res = st.finish();
                                logger::info(
                                    "speedtest",
                                    format!(
                                        "{} 完成：{}/{} 包, 延迟 {:.1}/{:.1}/{:.1}ms, 抖动 {:.1}ms, 丢包 {:.1}%, {:.2} Mbps",
                                        res.peer_id,
                                        res.received,
                                        res.sent,
                                        res.min_ms,
                                        res.avg_ms,
                                        res.max_ms,
                                        res.jitter_ms,
                                        res.loss_pct,
                                        res.est_mbps
                                    ),
                                );
                                emit(KernelEvent::SpeedtestDone(res));
                            }
                        }
                    }
                }
            }
        });
    });

    KernelHandle { cmd_tx, evt_rx }
}

#[allow(clippy::too_many_arguments)]
async fn handle_incoming_frame(
    sock_v4: &UdpSocket,
    sock_v6: Option<&Arc<UdpSocket>>,
    peers: &mut HashMap<String, PeerLink>,
    self_peer_id: &str,
    active_test: &mut Option<ActiveSpeedtest>,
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
                peers.get(&frame.dst).and_then(|p| p.best_direct_path_readonly(now))
            {
                let bytes = frame.encode();
                if send_udp_dual(sock_v4, sock_v6, &bytes, dst_addr).await {
                    if let Some(src_link) = peers.get_mut(&frame.src) {
                        src_link.stats.record_relay_fwd(bytes.len());
                    }
                }
            }
            return;
        }
        if let Some(inner) = Frame::decode(&frame.payload) {
            Box::pin(handle_incoming_frame(
                sock_v4,
                sock_v6,
                peers,
                self_peer_id,
                active_test,
                inner,
                raw_len,
                from,
                true,
                emit,
            ))
            .await;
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
                let _ = send_udp_dual(sock_v4, sock_v6, &env, from).await;
            } else {
                let _ = send_udp_dual(sock_v4, sock_v6, &pong, from).await;
            }
        }
        FrameKind::Pong => {
            let Some(link) = peers.get_mut(&frame.src) else {
                return;
            };
            let rtt_ms = link
                .sent_at
                .remove(&frame.seq)
                .map(|(s, _)| s.elapsed().as_secs_f32() * 1000.0);
            if via_relay {
                link.record_relay_pong(rtt_ms, now);
            } else {
                link.record_direct_pong(from, rtt_ms, now);
            }

            let route = select_route(peers, &frame.src, now);
            if let Some(l) = peers.get_mut(&frame.src) {
                emit_peer_state(&frame.src, l, now, &route, emit);
            }
        }
        FrameKind::Data => {
            // Built-in speedtest echo responder & receiver
            if frame.payload.len() >= 9 && &frame.payload[0..4] == SPEEDTEST_MAGIC {
                let t_seq = u32::from_be_bytes(frame.payload[4..8].try_into().unwrap_or([0; 4]));
                let is_reply = frame.payload[8] == 1;
                if !is_reply {
                    let mut reply_payload = frame.payload;
                    reply_payload[8] = 1;
                    let reply = Frame {
                        kind: FrameKind::Data,
                        class: TrafficClass::Realtime,
                        flags: 0,
                        seq: frame.seq,
                        src: self_peer_id.to_string(),
                        dst: frame.src.clone(),
                        payload: reply_payload,
                    }
                    .encode();
                    if via_relay {
                        let env = Frame {
                            kind: FrameKind::Relay,
                            class: TrafficClass::Realtime,
                            flags: 0,
                            seq: frame.seq,
                            src: self_peer_id.to_string(),
                            dst: frame.src,
                            payload: reply,
                        }
                        .encode();
                        let _ = send_udp_dual(sock_v4, sock_v6, &env, from).await;
                    } else {
                        let _ = send_udp_dual(sock_v4, sock_v6, &reply, from).await;
                    }
                } else if let Some(ref mut st) = active_test {
                    if st.peer_id == frame.src {
                        if let Some(sent_at) = st.sent_times.remove(&t_seq) {
                            st.received += 1;
                            st.bytes_received += frame.payload.len() as u64;
                            st.rtts_ms.push(sent_at.elapsed().as_secs_f32() * 1000.0);
                        }
                    }
                }
            }
        }
        FrameKind::Relay => unreachable!(),
    }
}
