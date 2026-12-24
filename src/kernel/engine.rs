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
        crypto::{LocalIdentityKey, PeerCipher, FLAG_ENCRYPTED},
        frame::{Frame, FrameKind, TrafficClass},
        multipath::{
            chunk_payload, select_multipath_routes, MultipathReassembler, CHUNK_PAYLOAD_MAX,
            FLAG_MULTIPATH,
        },
        router::{select_route, ActiveRoute, ChannelKind, PeerLink},
        stats::TransferSnapshot,
    },
    logger,
};

const UDP_BUF_BYTES: usize = 16 * 1024 * 1024;
const SPEEDTEST_MAGIC: &[u8; 4] = b"OTST";
const SPEEDTEST_PROBES: u32 = 20;
const SPEEDTEST_PAYLOAD_LEN: usize = 1160;
const SPEEDTEST_FLOOD_MS: u64 = 1200;
const ST_OP_PING: u8 = 0;
const ST_OP_PONG: u8 = 1;
const ST_OP_UP_DATA: u8 = 2;
const ST_OP_UP_REPORT: u8 = 3;
const ST_OP_DOWN_REQ: u8 = 4;
const ST_OP_DOWN_DATA: u8 = 5;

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
    pub up_mbps: f32,
    pub down_mbps: f32,
}

#[derive(Debug, Clone)]
pub enum KernelCmd {
    UpdatePeer {
        peer_id: String,
        candidates: Vec<CandidateAddr>,
        allow_relay: bool,
    },
    /// Registers a peer's 64-char hex X25519 public key to establish ChaCha20-Poly1305 E2EE.
    SetPeerPublicKey {
        peer_id: String,
        public_key: String,
    },
    RemovePeer(String),
    RefreshCandidates,
    RunSpeedtest(String),
    /// Updates local virtual LAN membership flag broadcast in Ping/Pong heartbeats.
    SetVlanJoined(bool),
    /// Updates local remote desktop sharing flag broadcast in Ping/Pong heartbeats.
    SetRemoteSharing(bool),
    /// Updates local voice room membership flag broadcast in Ping/Pong heartbeats.
    SetVoiceJoined(bool),
    /// Generic upload to a single peer (auto single-path or multi-path striped).
    SendData {
        dst_peer_id: String,
        class: TrafficClass,
        payload: Vec<u8>,
    },
    /// Batched upload of pre-MTU-sized packets (e.g. video + FEC shards) resolving route once
    /// with gentle micro-pacing to avoid overflowing UDP socket buffers on bursty IDR frames.
    SendDataBatch {
        dst_peer_id: String,
        class: TrafficClass,
        payloads: Vec<Vec<u8>>,
    },
    /// Generic upload broadcast to all room peers.
    BroadcastData {
        class: TrafficClass,
        payload: Vec<u8>,
    },
    /// Notify all peers that we are leaving intentionally, then stop.
    BroadcastLeaveAndStop,
    Stop,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NatKind {
    Unknown,
    Cone,
    Symmetric,
}

impl NatKind {
    pub fn to_byte(self) -> u8 {
        match self {
            Self::Unknown => 0,
            Self::Cone => 1,
            Self::Symmetric => 2,
        }
    }

    pub fn from_byte(b: u8) -> Self {
        match b {
            1 => Self::Cone,
            2 => Self::Symmetric,
            _ => Self::Unknown,
        }
    }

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
        peer_nat: Option<NatKind>,
        peer_has_ipv6: Option<bool>,
        peer_vlan_joined: Option<bool>,
        peer_remote_sharing: Option<bool>,
        peer_voice_joined: Option<bool>,
    },
    NeedReconnectRefresh,
    SpeedtestDone(SpeedtestResult),
    /// Generic download: clean, reassembled payload delivered to the business layer.
    DataReceived {
        from_peer_id: String,
        class: TrafficClass,
        payload: Vec<u8>,
    },
    PeerExplicitLeft(String),
    PeerTimedOut(String),
}

pub type FastDataSink = Arc<dyn Fn(&str, &[u8]) -> bool + Send + Sync>;

pub struct KernelHandle {
    pub rt_cmd_tx: UnboundedSender<KernelCmd>,
    pub bulk_cmd_tx: UnboundedSender<KernelCmd>,
    pub evt_rx: UnboundedReceiver<KernelEvent>,
    fast_sink: Arc<std::sync::RwLock<Option<FastDataSink>>>,
}

impl KernelHandle {
    /// Registers a zero-GUI-thread fast-path consumer for high-rate packets (e.g. remote video/input).
    /// Returning `true` consumes the packet directly on the tokio thread without waking egui.
    pub fn set_fast_data_sink(&self, sink: Option<FastDataSink>) {
        if let Ok(mut g) = self.fast_sink.write() {
            *g = sink;
        }
    }

    /// Send a control/management command on the high-priority queue.
    pub fn cmd(&self, cmd: KernelCmd) {
        let _ = self.rt_cmd_tx.send(cmd);
    }

    /// Unified upload interface to one peer. `Control`/`Realtime` (games, voice, chat)
    /// always preempt `Stream`/`Bulk` (video, files) via dual-priority kernel queues.
    pub fn send(&self, dst_peer_id: String, class: TrafficClass, payload: Vec<u8>) {
        let cmd = KernelCmd::SendData {
            dst_peer_id,
            class,
            payload,
        };
        if matches!(class, TrafficClass::Control | TrafficClass::Realtime) {
            let _ = self.rt_cmd_tx.send(cmd);
        } else {
            let _ = self.bulk_cmd_tx.send(cmd);
        }
    }

    /// Unified broadcast upload interface to all room peers.
    pub fn broadcast(&self, class: TrafficClass, payload: Vec<u8>) {
        let cmd = KernelCmd::BroadcastData { class, payload };
        if matches!(class, TrafficClass::Control | TrafficClass::Realtime) {
            let _ = self.rt_cmd_tx.send(cmd);
        } else {
            let _ = self.bulk_cmd_tx.send(cmd);
        }
    }
}

const LEAVE_MAGIC: &[u8; 4] = b"OTLV";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TestPhase {
    Latency,
    Upload,
    Download,
}

struct ActiveSpeedtest {
    peer_id: String,
    phase: TestPhase,
    sent: u32,
    received: u32,
    started_at: Instant,
    phase_started_at: Instant,
    last_send_at: Instant,
    sent_times: HashMap<u32, Instant>,
    rtts_ms: Vec<f32>,
    up_mbps: f32,
    down_bytes: u64,
    down_first_at: Option<Instant>,
    down_last_at: Option<Instant>,
    down_req_sent: bool,
}

/// Tracks an inbound upload flood test from a remote peer so we can report real received Mbps.
struct InboundUploadTrack {
    bytes: u64,
    first_at: Instant,
    last_at: Instant,
    reported: bool,
}

/// Active outbound download flood marker (actual paced sending runs in a spawned tokio task).
struct OutboundDownFlood;

impl ActiveSpeedtest {
    fn new(peer_id: String) -> Self {
        let now = Instant::now();
        Self {
            peer_id,
            phase: TestPhase::Latency,
            sent: 0,
            received: 0,
            started_at: now,
            phase_started_at: now,
            last_send_at: now - Duration::from_millis(100),
            sent_times: HashMap::new(),
            rtts_ms: Vec::with_capacity(SPEEDTEST_PROBES as usize),
            up_mbps: 0.0,
            down_bytes: 0,
            down_first_at: None,
            down_last_at: None,
            down_req_sent: false,
        }
    }

    fn finish(self) -> SpeedtestResult {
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
        let down_mbps = match (self.down_first_at, self.down_last_at) {
            (Some(a), Some(b)) => {
                let secs = b.duration_since(a).as_secs_f32().max(0.05);
                (self.down_bytes as f32 * 8.0) / secs / 1_000_000.0
            }
            _ => 0.0,
        };
        let _ = self.started_at;
        SpeedtestResult {
            peer_id: self.peer_id,
            sent: self.sent,
            received: self.received,
            min_ms,
            avg_ms,
            max_ms,
            jitter_ms,
            loss_pct,
            up_mbps: self.up_mbps,
            down_mbps,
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
        "stun.miwifi.com:3478",
        "stun.chat.bilibili.com:3478",
        "stun.qq.com:3478",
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
    peer_net: Option<(NatKind, bool, bool, bool, bool)>,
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
        peer_nat: peer_net.map(|x| x.0),
        peer_has_ipv6: peer_net.map(|x| x.1),
        peer_vlan_joined: peer_net.map(|x| x.2),
        peer_remote_sharing: peer_net.map(|x| x.3),
        peer_voice_joined: peer_net.map(|x| x.4),
    });
}

pub fn start_kernel(
    self_peer_id: String,
    local_key: LocalIdentityKey,
    egui_ctx: eframe::egui::Context,
) -> KernelHandle {
    let (rt_cmd_tx, mut rt_cmd_rx) = mpsc::unbounded_channel::<KernelCmd>();
    let (bulk_cmd_tx, mut bulk_cmd_rx) = mpsc::unbounded_channel::<KernelCmd>();
    let (evt_tx, evt_rx) = mpsc::unbounded_channel::<KernelEvent>();
    let fast_sink: Arc<std::sync::RwLock<Option<FastDataSink>>> =
        Arc::new(std::sync::RwLock::new(None));
    let fast_sink_bg = Arc::clone(&fast_sink);

    let emit = move |ev: KernelEvent| {
        if let KernelEvent::DataReceived {
            ref from_peer_id,
            ref payload,
            ..
        } = ev
        {
            if let Ok(guard) = fast_sink_bg.read() {
                if let Some(ref sink) = *guard {
                    if sink(from_peer_id, payload) {
                        return;
                    }
                }
            }
        }
        let _ = evt_tx.send(ev);
        egui_ctx.request_repaint();
    };

    thread::spawn(move || {
        #[cfg(windows)]
        unsafe {
            use windows::Win32::System::Threading::{
                GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_ABOVE_NORMAL,
            };
            let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_ABOVE_NORMAL);
        }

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
            let mut local_nat_cur = NatKind::Unknown;
            let mut local_vlan_joined = false;
            let mut local_remote_sharing = false;
            let mut local_voice_joined = false;
            let mut peer_net_info: HashMap<String, (NatKind, bool, bool, bool, bool)> =
                HashMap::new();

            let mut peers: HashMap<String, PeerLink> = HashMap::new();
            let mut peer_ciphers: HashMap<String, PeerCipher> = HashMap::new();
            let mut active_test: Option<ActiveSpeedtest> = None;
            let mut inbound_uploads: HashMap<String, InboundUploadTrack> = HashMap::new();
            let mut outbound_down: Option<OutboundDownFlood> = None;
            let mut reassembler = MultipathReassembler::default();
            let mut next_msg_id: u32 = 1;

            // Preemptive outbound pacing queue for Stream/Bulk shards + reusable zero-alloc buffers.
            // 1024-packet capacity guarantees large IDR keyframes (200-400 shards) are NEVER amputated
            // mid-frame while still bounding worst-case bufferbloat!
            const MAX_BULK_QUEUE: usize = 1024;
            struct QueuedBulkPkt {
                dst_peer_id: String,
                class: TrafficClass,
                seq: u64,
                payload: Vec<u8>,
            }
            let mut bulk_tx_queue: std::collections::VecDeque<QueuedBulkPkt> =
                std::collections::VecDeque::with_capacity(MAX_BULK_QUEUE);
            let mut bulk_pacer_tokens: f64 = 12_000.0;
            let mut bulk_pacer_last = Instant::now();
            let mut bulk_pacer_next_at = Instant::now();
            let mut tx_scratch: Vec<u8> = Vec::with_capacity(2048);
            let mut relay_scratch: Vec<u8> = Vec::with_capacity(2048);

            let mut hb_tick = time::interval(Duration::from_millis(500));
            let mut test_tick = time::interval(Duration::from_millis(5));
            let mut tick_count: u64 = 0;

            let mut buf_v4 = vec![0u8; 65_535];
            let mut buf_v6 = vec![0u8; 65_535];

            loop {
                tokio::select! {
                    // Biased polling ensures Realtime (games/voice/control) ALWAYS preempts Bulk/Stream.
                    biased;
                    Some(cmd) = rt_cmd_rx.recv() => {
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
                            KernelCmd::SetPeerPublicKey {
                                peer_id,
                                public_key,
                            } => {
                                if let Some(cipher) = local_key.derive_peer_cipher(&public_key) {
                                    peer_ciphers.insert(peer_id.clone(), cipher);
                                    logger::info(
                                        "kernel",
                                        format!("已与 {peer_id} 建立 X25519 + ChaCha20-Poly1305 端到端加密通道"),
                                    );
                                }
                            }
                            KernelCmd::RemovePeer(pid) => {
                                peers.remove(&pid);
                                peer_ciphers.remove(&pid);
                                peer_net_info.remove(&pid);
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
                            KernelCmd::SetVlanJoined(joined) => {
                                local_vlan_joined = joined;
                                logger::info("vlan", if joined { "已广播加入局域网状态" } else { "已广播退出局域网状态" });
                            }
                            KernelCmd::SetRemoteSharing(sharing) => {
                                local_remote_sharing = sharing;
                                logger::info("remote", if sharing { "已广播桌面共享状态" } else { "已停止桌面共享广播" });
                            }
                            KernelCmd::SetVoiceJoined(joined) => {
                                local_voice_joined = joined;
                                logger::info("voice", if joined { "已广播加入语音状态" } else { "已停止语音状态广播" });
                            }
                            KernelCmd::SendData {
                                dst_peer_id,
                                class,
                                payload,
                            } => {
                                send_abstract_payload(
                                    &sock_v4,
                                    sock_v6.as_ref(),
                                    &mut peers,
                                    &peer_ciphers,
                                    &self_peer_id,
                                    &dst_peer_id,
                                    class,
                                    &payload,
                                    &mut next_msg_id,
                                )
                                .await;
                            }
                            KernelCmd::SendDataBatch {
                                dst_peer_id,
                                class,
                                payloads,
                            } => {
                                // Enqueue into preemptive bounded queue (drop oldest Stream shards on
                                // congestion to prevent bufferbloat; drained 8 pkts/turn below so
                                // Realtime mouse/keyboard ALWAYS preempts video bursts mid-frame!).
                                for (idx, payload) in payloads.into_iter().enumerate() {
                                    if bulk_tx_queue.len() >= MAX_BULK_QUEUE {
                                        let _ = bulk_tx_queue.pop_front();
                                    }
                                    bulk_tx_queue.push_back(QueuedBulkPkt {
                                        dst_peer_id: dst_peer_id.clone(),
                                        class,
                                        seq: idx as u64,
                                        payload,
                                    });
                                }
                            }
                            KernelCmd::BroadcastData { class, payload } => {
                                let peer_ids: Vec<String> = peers.keys().cloned().collect();
                                for pid in peer_ids {
                                    send_abstract_payload(
                                        &sock_v4,
                                        sock_v6.as_ref(),
                                        &mut peers,
                                        &peer_ciphers,
                                        &self_peer_id,
                                        &pid,
                                        class,
                                        &payload,
                                        &mut next_msg_id,
                                    )
                                    .await;
                                }
                            }
                            KernelCmd::BroadcastLeaveAndStop => {
                                let payload = LEAVE_MAGIC.to_vec();
                                let now = Instant::now();
                                let peer_ids: Vec<String> = peers.keys().cloned().collect();
                                for pid in peer_ids {
                                    send_speedtest_pkt(
                                        &sock_v4,
                                        sock_v6.as_ref(),
                                        &mut peers,
                                        &self_peer_id,
                                        &pid,
                                        0,
                                        payload.clone(),
                                        now,
                                    )
                                    .await;
                                }
                                logger::info("kernel", "已广播离开通知并停止内核");
                                return;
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
                                        local_nat_cur = local_nat;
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
                                    &peer_ciphers,
                                    &mut peer_net_info,
                                    &self_peer_id,
                                    local_nat_cur,
                                    local_candidates.iter().any(|c| c.kind == "ipv6"),
                                    local_vlan_joined,
                                    local_remote_sharing,
                                    local_voice_joined,
                                    &mut active_test,
                                    &mut inbound_uploads,
                                    &mut outbound_down,
                                    &mut reassembler,
                                    frame,
                                    n,
                                    from,
                                    false,
                                    &emit,
                                ).await;
                            }
                            // Drain up to 15 more already-buffered LAN/P2P packets in a tight burst
                            // without re-entering tokio::select!, while keeping preemption < 0.05ms.
                            for _ in 0..63 {
                                match sock_v4.try_recv_from(&mut buf_v4) {
                                    Ok((bn, bfrom)) => {
                                        let bpkt = &buf_v4[..bn];
                                        if let Some(frame) = Frame::decode(bpkt) {
                                            handle_incoming_frame(
                                                &sock_v4,
                                                sock_v6.as_ref(),
                                                &mut peers,
                                                &peer_ciphers,
                                                &mut peer_net_info,
                                                &self_peer_id,
                                                local_nat_cur,
                                                local_candidates.iter().any(|c| c.kind == "ipv6"),
                                                local_vlan_joined,
                                                local_remote_sharing,
                                                local_voice_joined,
                                                &mut active_test,
                                                &mut inbound_uploads,
                                                &mut outbound_down,
                                                &mut reassembler,
                                                frame,
                                                bn,
                                                bfrom,
                                                false,
                                                &emit,
                                            ).await;
                                        }
                                    }
                                    Err(_) => break,
                                }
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
                                    &peer_ciphers,
                                    &mut peer_net_info,
                                    &self_peer_id,
                                    local_nat_cur,
                                    local_candidates.iter().any(|c| c.kind == "ipv6"),
                                    local_vlan_joined,
                                    local_remote_sharing,
                                    local_voice_joined,
                                    &mut active_test,
                                    &mut inbound_uploads,
                                    &mut outbound_down,
                                    &mut reassembler,
                                    frame,
                                    n,
                                    from,
                                    false,
                                    &emit,
                                ).await;
                            }
                        }
                    }

                    Some(cmd) = bulk_cmd_rx.recv() => {
                        match cmd {
                            KernelCmd::SendData {
                                dst_peer_id,
                                class,
                                payload,
                            } => {
                                send_abstract_payload(
                                    &sock_v4,
                                    sock_v6.as_ref(),
                                    &mut peers,
                                    &peer_ciphers,
                                    &self_peer_id,
                                    &dst_peer_id,
                                    class,
                                    &payload,
                                    &mut next_msg_id,
                                )
                                .await;
                            }
                            KernelCmd::SendDataBatch {
                                dst_peer_id,
                                class,
                                payloads,
                            } => {
                                // Enqueue into preemptive bounded queue (drop oldest Stream shards on
                                // congestion to prevent bufferbloat; drained 8 pkts/turn below so
                                // Realtime mouse/keyboard ALWAYS preempts video bursts mid-frame!).
                                for (idx, payload) in payloads.into_iter().enumerate() {
                                    if bulk_tx_queue.len() >= MAX_BULK_QUEUE {
                                        let _ = bulk_tx_queue.pop_front();
                                    }
                                    bulk_tx_queue.push_back(QueuedBulkPkt {
                                        dst_peer_id: dst_peer_id.clone(),
                                        class,
                                        seq: idx as u64,
                                        payload,
                                    });
                                }
                            }
                            KernelCmd::BroadcastData { class, payload } => {
                                let peer_ids: Vec<String> = peers.keys().cloned().collect();
                                for pid in peer_ids {
                                    send_abstract_payload(
                                        &sock_v4,
                                        sock_v6.as_ref(),
                                        &mut peers,
                                        &peer_ciphers,
                                        &self_peer_id,
                                        &pid,
                                        class,
                                        &payload,
                                        &mut next_msg_id,
                                    )
                                    .await;
                                }
                            }
                            _ => {}
                        }
                    }

                    // Preemptive token-bucket paced Stream/Bulk drainer:
                    // - Smoothly paces WAN/Relay bursts (45 Mbps, 12 KB max burst) so home routers
                    //   never tail-drop large 150-300 shard IDR keyframes!
                    // - Keeps LAN blazing fast (256 Mbps, 48 KB burst) with near-zero latency.
                    // - Uses biased `select!` so Realtime input & incoming UDP ALWAYS preempt < 0.05ms!
                    _ = async {
                        let now = Instant::now();
                        if bulk_pacer_next_at > now {
                            time::sleep_until(tokio::time::Instant::from_std(bulk_pacer_next_at)).await;
                        } else {
                            tokio::task::yield_now().await;
                        }
                    }, if !bulk_tx_queue.is_empty() => {
                        let now = Instant::now();
                        // (peer_id, target_addr, is_relay, is_lan)
                        let mut cached_peer: Option<(String, SocketAddr, bool, bool)> = None;
                        for _ in 0..16 {
                            let Some(front) = bulk_tx_queue.front() else {
                                break;
                            };
                            let target = match &cached_peer {
                                Some((pid, addr, is_relay, is_lan)) if pid == &front.dst_peer_id => {
                                    Some((*addr, *is_relay, *is_lan))
                                }
                                _ => {
                                    let route = select_route(&mut peers, &front.dst_peer_id, now);
                                    let resolved = match &route {
                                        ActiveRoute::Direct { addr, kind } => {
                                            Some((*addr, false, *kind == ChannelKind::Lan))
                                        }
                                        ActiveRoute::Relay { via_peer_id } => peers
                                            .get(via_peer_id)
                                            .and_then(|r| r.best_direct_path_readonly(now))
                                            .map(|(a, _, _)| (a, true, false)),
                                        ActiveRoute::Probing => None,
                                    };
                                    if let Some((a, r, l)) = resolved {
                                        cached_peer = Some((front.dst_peer_id.clone(), a, r, l));
                                    }
                                    resolved
                                }
                            };
                            let Some((addr, is_relay, is_lan)) = target else {
                                let _ = bulk_tx_queue.pop_front();
                                continue;
                            };

                            let (rate_bps, max_burst) = if is_lan {
                                (32_000_000.0_f64, 48_000.0_f64) // 256 Mbps on LAN
                            } else {
                                (5_625_000.0_f64, 12_000.0_f64) // 45 Mbps smooth pacing on WAN/Relay
                            };
                            let t_now = Instant::now();
                            let elapsed = t_now.duration_since(bulk_pacer_last).as_secs_f64();
                            bulk_pacer_last = t_now;
                            bulk_pacer_tokens =
                                (bulk_pacer_tokens + elapsed * rate_bps).min(max_burst);

                            let est_wire = (front.payload.len() + if is_relay { 200 } else { 110 }) as f64;
                            if bulk_pacer_tokens < est_wire {
                                let deficit = est_wire - bulk_pacer_tokens;
                                let wait_us = ((deficit / rate_bps) * 1_000_000.0)
                                    .ceil()
                                    .clamp(200.0, 2000.0) as u64;
                                bulk_pacer_next_at = t_now + Duration::from_micros(wait_us);
                                break;
                            }

                            let Some(item) = bulk_tx_queue.pop_front() else {
                                break;
                            };
                            let (wire_flags, enc_buf): (u8, Option<Vec<u8>>) =
                                if let Some(cipher) = peer_ciphers.get(&item.dst_peer_id) {
                                    match cipher.encrypt(
                                        FrameKind::Data,
                                        item.class,
                                        FLAG_ENCRYPTED,
                                        &self_peer_id,
                                        &item.dst_peer_id,
                                        &item.payload,
                                    ) {
                                        Some(ct) => (FLAG_ENCRYPTED, Some(ct)),
                                        None => continue,
                                    }
                                } else {
                                    (0, None)
                                };
                            let final_payload: &[u8] =
                                enc_buf.as_deref().unwrap_or(item.payload.as_slice());
                            Frame::encode_into(
                                FrameKind::Data,
                                item.class,
                                wire_flags,
                                item.seq,
                                &self_peer_id,
                                &item.dst_peer_id,
                                final_payload,
                                &mut tx_scratch,
                            );
                            let wire: &[u8] = if is_relay {
                                Frame::encode_into(
                                    FrameKind::Relay,
                                    item.class,
                                    0,
                                    item.seq,
                                    &self_peer_id,
                                    &item.dst_peer_id,
                                    &tx_scratch,
                                    &mut relay_scratch,
                                );
                                &relay_scratch
                            } else {
                                &tx_scratch
                            };
                            bulk_pacer_tokens -= wire.len() as f64;
                            if send_udp_dual(&sock_v4, sock_v6.as_ref(), wire, addr).await {
                                if let Some(l) = peers.get_mut(&item.dst_peer_id) {
                                    l.stats.record_tx(wire.len());
                                }
                            }
                        }
                    }

                    _ = hb_tick.tick() => {
                        tick_count += 1;
                        let now = Instant::now();
                        let ids: Vec<String> = peers.keys().cloned().collect();

                        for pid in &ids {
                            let mut timed_out = false;
                            if let Some(l) = peers.get_mut(pid) {
                                l.sweep_timed_out_probes(now);
                                timed_out = l.is_evict_timed_out(now);
                            }
                            if timed_out {
                                peers.remove(pid);
                                peer_net_info.remove(pid);
                                logger::warn("kernel", format!("成员 {pid} 心跳超时（>15s），已移出"));
                                emit(KernelEvent::PeerTimedOut(pid.clone()));
                                continue;
                            }
                            let route = select_route(&mut peers, pid, now);
                            let is_probing = matches!(route, ActiveRoute::Probing);
                            // Probe fast (500ms) while connecting, steady (1000ms) when stable.
                            if !is_probing && tick_count % 2 != 0 {
                                if let Some(link) = peers.get_mut(pid) {
                                    emit_peer_state(pid, link, now, &route, peer_net_info.get(pid).copied(), &emit);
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

                            let has_v6_byte = u8::from(local_candidates.iter().any(|c| c.kind == "ipv6"));
                            let ping_bytes = Frame {
                                kind: FrameKind::Ping,
                                class: TrafficClass::Control,
                                flags: 0,
                                seq,
                                src: self_peer_id.clone(),
                                dst: pid.clone(),
                                payload: vec![
                                    local_nat_cur.to_byte(),
                                    has_v6_byte,
                                    u8::from(local_vlan_joined),
                                    u8::from(local_remote_sharing),
                                    u8::from(local_voice_joined),
                                ],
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
                                emit_peer_state(pid, link, now, &route, peer_net_info.get(pid).copied(), &emit);
                            }
                        }
                    }

                    _ = test_tick.tick(), if active_test.is_some() || outbound_down.is_some() || !inbound_uploads.is_empty() => {
                        let now = Instant::now();

                        // 1. Report any finished inbound upload flood back to sender
                        let mut to_report: Vec<(String, u64, u32)> = Vec::new();
                        for (src_id, tr) in inbound_uploads.iter_mut() {
                            if !tr.reported && now.duration_since(tr.last_at) >= Duration::from_millis(220) {
                                tr.reported = true;
                                let ms = tr.last_at.duration_since(tr.first_at).as_millis().max(10) as u32;
                                to_report.push((src_id.clone(), tr.bytes, ms));
                            }
                        }
                        inbound_uploads.retain(|_, tr| !tr.reported);
                        for (dst_id, rx_bytes, elapsed_ms) in to_report {
                            let mut payload = vec![0u8; 21];
                            payload[0..4].copy_from_slice(SPEEDTEST_MAGIC);
                            payload[4..8].copy_from_slice(&0u32.to_be_bytes());
                            payload[8] = ST_OP_UP_REPORT;
                            payload[9..17].copy_from_slice(&rx_bytes.to_be_bytes());
                            payload[17..21].copy_from_slice(&elapsed_ms.to_be_bytes());
                            send_speedtest_pkt(&sock_v4, sock_v6.as_ref(), &mut peers, &self_peer_id, &dst_id, 0, payload, now).await;
                        }

                        // 2. Download flood runs smoothly in its own spawned tokio pacing task
                        outbound_down = None;

                        // 3. Drive our own active speedtest state machine: Latency -> Upload -> Download
                        let mut finished = false;
                        if let Some(ref mut st) = active_test {
                            let pid = st.peer_id.clone();
                            match st.phase {
                                TestPhase::Latency => {
                                    if st.sent < SPEEDTEST_PROBES && st.last_send_at.elapsed() >= Duration::from_millis(30) {
                                        let seq = st.sent + 1;
                                        st.sent = seq;
                                        st.last_send_at = now;
                                        st.sent_times.insert(seq, now);

                                        let mut payload = vec![0u8; 64];
                                        payload[0..4].copy_from_slice(SPEEDTEST_MAGIC);
                                        payload[4..8].copy_from_slice(&seq.to_be_bytes());
                                        payload[8] = ST_OP_PING;
                                        send_speedtest_pkt(&sock_v4, sock_v6.as_ref(), &mut peers, &self_peer_id, &pid, seq as u64, payload, now).await;
                                    } else if st.sent >= SPEEDTEST_PROBES
                                        && (st.received >= SPEEDTEST_PROBES
                                            || st.last_send_at.elapsed() >= Duration::from_millis(350))
                                    {
                                        st.phase = TestPhase::Upload;
                                        st.phase_started_at = now;
                                    }
                                }
                                TestPhase::Upload => {
                                    // Spawn smooth token-bucket ramp task ONCE (15 -> 35 -> 65 -> 100 Mbps)
                                    if !st.down_req_sent {
                                        st.down_req_sent = true;
                                        let route = select_route(&mut peers, &pid, now);
                                        let relay_addr = if let ActiveRoute::Relay { ref via_peer_id } = route {
                                            peers.get(via_peer_id).and_then(|r| r.best_direct_path_readonly(now)).map(|x| x.0)
                                        } else {
                                            None
                                        };
                                        spawn_paced_ramp_flood(
                                            Arc::clone(&sock_v4),
                                            sock_v6.clone(),
                                            self_peer_id.clone(),
                                            pid.clone(),
                                            route,
                                            relay_addr,
                                            ST_OP_UP_DATA,
                                        );
                                    } else if st.up_mbps > 0.0
                                        || now.duration_since(st.phase_started_at) >= Duration::from_millis(SPEEDTEST_FLOOD_MS + 750)
                                    {
                                        st.phase = TestPhase::Download;
                                        st.phase_started_at = now;
                                        st.down_req_sent = false;
                                    }
                                }
                                TestPhase::Download => {
                                    if !st.down_req_sent {
                                        st.down_req_sent = true;
                                        let mut payload = vec![0u8; 16];
                                        payload[0..4].copy_from_slice(SPEEDTEST_MAGIC);
                                        payload[4..8].copy_from_slice(&0u32.to_be_bytes());
                                        payload[8] = ST_OP_DOWN_REQ;
                                        send_speedtest_pkt(&sock_v4, sock_v6.as_ref(), &mut peers, &self_peer_id, &pid, 0, payload, now).await;
                                    } else if now.duration_since(st.phase_started_at) >= Duration::from_millis(SPEEDTEST_FLOOD_MS + 450) {
                                        finished = true;
                                    }
                                }
                            }
                        }

                        if finished {
                            if let Some(st) = active_test.take() {
                                let res = st.finish();
                                logger::info(
                                    "speedtest",
                                    format!(
                                        "{} 完成：{}/{} 包, 延迟 {:.1}/{:.1}/{:.1}ms, 抖动 {:.1}ms, 丢包 {:.1}%, ↑ {:.1} Mbps, ↓ {:.1} Mbps",
                                        res.peer_id,
                                        res.received,
                                        res.sent,
                                        res.min_ms,
                                        res.avg_ms,
                                        res.max_ms,
                                        res.jitter_ms,
                                        res.loss_pct,
                                        res.up_mbps,
                                        res.down_mbps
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

    KernelHandle {
        rt_cmd_tx,
        bulk_cmd_tx,
        evt_rx,
        fast_sink,
    }
}

/// Spawns a smooth token-bucket paced ramp flood (`15 → 35 → 65 → 100 Mbps`, 300 ms each)
/// so home routers never overflow their UDP queues during speedtesting.
fn spawn_paced_ramp_flood(
    sock_v4: Arc<UdpSocket>,
    sock_v6: Option<Arc<UdpSocket>>,
    self_peer_id: String,
    dst_peer_id: String,
    route: ActiveRoute,
    relay_addr: Option<SocketAddr>,
    op: u8,
) {
    let mut payload = vec![0u8; SPEEDTEST_PAYLOAD_LEN];
    payload[0..4].copy_from_slice(SPEEDTEST_MAGIC);
    payload[8] = op;

    let inner = Frame {
        kind: FrameKind::Data,
        class: TrafficClass::Realtime,
        flags: 0,
        seq: 0,
        src: self_peer_id.clone(),
        dst: dst_peer_id.clone(),
        payload,
    }
    .encode();

    let (target_addr, wire_bytes) = match route {
        ActiveRoute::Direct { addr, .. } => (addr, inner),
        ActiveRoute::Relay { .. } => {
            let Some(ra) = relay_addr else {
                return;
            };
            let env = Frame {
                kind: FrameKind::Relay,
                class: TrafficClass::Realtime,
                flags: 0,
                seq: 0,
                src: self_peer_id,
                dst: dst_peer_id,
                payload: inner,
            }
            .encode();
            (ra, env)
        }
        ActiveRoute::Probing => return,
    };

    tokio::spawn(async move {
        let stages: &[(f64, u64)] = &[
            (15.0, 300),
            (35.0, 300),
            (65.0, 300),
            (100.0, 300),
        ];
        let pkt_bytes = wire_bytes.len() as f64;
        for &(mbps, dur_ms) in stages {
            let bytes_per_sec = (mbps * 1_000_000.0) / 8.0;
            let stage_start = Instant::now();
            let stage_dur = Duration::from_millis(dur_ms);
            let mut sent_bytes = 0.0_f64;

            while stage_start.elapsed() < stage_dur {
                let due = stage_start.elapsed().as_secs_f64() * bytes_per_sec;
                if sent_bytes < due {
                    if !send_udp_dual(&sock_v4, sock_v6.as_ref(), &wire_bytes, target_addr).await {
                        break;
                    }
                    sent_bytes += pkt_bytes;
                } else {
                    tokio::task::yield_now().await;
                }
            }
        }
    });
}

#[allow(clippy::too_many_arguments)]
async fn send_speedtest_pkt(
    sock_v4: &UdpSocket,
    sock_v6: Option<&Arc<UdpSocket>>,
    peers: &mut HashMap<String, PeerLink>,
    self_peer_id: &str,
    dst_peer_id: &str,
    seq: u64,
    payload: Vec<u8>,
    now: Instant,
) {
    let route = select_route(peers, dst_peer_id, now);
    let frame = Frame {
        kind: FrameKind::Data,
        class: TrafficClass::Realtime,
        flags: 0,
        seq,
        src: self_peer_id.to_string(),
        dst: dst_peer_id.to_string(),
        payload,
    }
    .encode();

    match route {
        ActiveRoute::Direct { addr, .. } => {
            if send_udp_dual(sock_v4, sock_v6, &frame, addr).await {
                if let Some(l) = peers.get_mut(dst_peer_id) {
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
                    seq,
                    src: self_peer_id.to_string(),
                    dst: dst_peer_id.to_string(),
                    payload: frame,
                }
                .encode();
                let _ = send_udp_dual(sock_v4, sock_v6, &env, relay_addr).await;
            }
        }
        ActiveRoute::Probing => {}
    }
}

/// Fast batched sender for streaming video/FEC shards: resolves route ONCE per frame
/// and yields every 16 packets so Windows SO_SNDBUF & peer recv buffers never overflow.
#[allow(clippy::too_many_arguments)]
async fn send_batch_payloads(
    sock_v4: &UdpSocket,
    sock_v6: Option<&Arc<UdpSocket>>,
    peers: &mut HashMap<String, PeerLink>,
    self_peer_id: &str,
    dst_peer_id: &str,
    class: TrafficClass,
    payloads: &[Vec<u8>],
) {
    if payloads.is_empty() {
        return;
    }
    let now = Instant::now();
    let route = select_route(peers, dst_peer_id, now);
    let target_addr = match &route {
        ActiveRoute::Direct { addr, .. } => Some((*addr, false)),
        ActiveRoute::Relay { via_peer_id } => peers
            .get(via_peer_id)
            .and_then(|r| r.best_direct_path_readonly(now))
            .map(|(a, _, _)| (a, true)),
        ActiveRoute::Probing => None,
    };
    let Some((addr, is_relay)) = target_addr else {
        return;
    };

    let mut total_bytes = 0usize;
    for (idx, payload) in payloads.iter().enumerate() {
        let inner = Frame {
            kind: FrameKind::Data,
            class,
            flags: 0,
            seq: idx as u64,
            src: self_peer_id.to_string(),
            dst: dst_peer_id.to_string(),
            payload: payload.clone(),
        }
        .encode();
        let wire = if is_relay {
            Frame {
                kind: FrameKind::Relay,
                class,
                flags: 0,
                seq: idx as u64,
                src: self_peer_id.to_string(),
                dst: dst_peer_id.to_string(),
                payload: inner,
            }
            .encode()
        } else {
            inner
        };
        if send_udp_dual(sock_v4, sock_v6, &wire, addr).await {
            total_bytes += wire.len();
        }
        if (idx + 1) % 16 == 0 {
            tokio::task::yield_now().await;
        }
    }
    if total_bytes > 0 {
        if let Some(l) = peers.get_mut(dst_peer_id) {
            l.stats.record_tx(total_bytes);
        }
    }
}

/// Unified kernel upload dispatcher:
/// - Small payloads (`<= CHUNK_PAYLOAD_MAX`) use the single lowest-score route.
/// - Large payloads are striped across **all** alive paths (direct LAN/IPv6/P2P + healthy
///   friend relays for `Stream`/`Bulk`) using weighted round-robin.
#[allow(clippy::too_many_arguments)]
async fn send_abstract_payload(
    sock_v4: &UdpSocket,
    sock_v6: Option<&Arc<UdpSocket>>,
    peers: &mut HashMap<String, PeerLink>,
    peer_ciphers: &HashMap<String, PeerCipher>,
    self_peer_id: &str,
    dst_peer_id: &str,
    class: TrafficClass,
    payload: &[u8],
    next_msg_id: &mut u32,
) {
    let now = Instant::now();
    if payload.len() <= CHUNK_PAYLOAD_MAX {
        let (flags, wire_payload) = if let Some(cipher) = peer_ciphers.get(dst_peer_id) {
            let Some(ct) = cipher.encrypt(
                FrameKind::Data,
                class,
                FLAG_ENCRYPTED,
                self_peer_id,
                dst_peer_id,
                payload,
            ) else {
                return;
            };
            (FLAG_ENCRYPTED, ct)
        } else {
            (0, payload.to_vec())
        };
        let route = select_route(peers, dst_peer_id, now);
        let frame = Frame {
            kind: FrameKind::Data,
            class,
            flags,
            seq: 0,
            src: self_peer_id.to_string(),
            dst: dst_peer_id.to_string(),
            payload: wire_payload,
        }
        .encode();
        match route {
            ActiveRoute::Direct { addr, .. } => {
                if send_udp_dual(sock_v4, sock_v6, &frame, addr).await {
                    if let Some(l) = peers.get_mut(dst_peer_id) {
                        l.stats.record_tx(frame.len());
                    }
                }
            }
            ActiveRoute::Relay { via_peer_id } => {
                if let Some((relay_addr, _, _)) = peers
                    .get(&via_peer_id)
                    .and_then(|r| r.best_direct_path_readonly(now))
                {
                    let env = Frame {
                        kind: FrameKind::Relay,
                        class,
                        flags: 0,
                        seq: 0,
                        src: self_peer_id.to_string(),
                        dst: dst_peer_id.to_string(),
                        payload: frame,
                    }
                    .encode();
                    if send_udp_dual(sock_v4, sock_v6, &env, relay_addr).await {
                        if let Some(r) = peers.get_mut(&via_peer_id) {
                            r.stats.record_tx(env.len());
                        }
                    }
                }
            }
            ActiveRoute::Probing => {}
        }
        return;
    }

    let include_relays = matches!(class, TrafficClass::Stream | TrafficClass::Bulk);
    let schedule = select_multipath_routes(peers, dst_peer_id, now, include_relays);
    if schedule.is_empty() {
        return;
    }

    let msg_id = *next_msg_id;
    *next_msg_id = next_msg_id.wrapping_add(1);
    let chunks = chunk_payload(msg_id, payload);

    for (idx, chunk) in chunks.into_iter().enumerate() {
        let route = &schedule[idx % schedule.len()];
        let (flags, wire_chunk) = if let Some(cipher) = peer_ciphers.get(dst_peer_id) {
            let f = FLAG_MULTIPATH | FLAG_ENCRYPTED;
            let Some(ct) = cipher.encrypt(
                FrameKind::Data,
                class,
                f,
                self_peer_id,
                dst_peer_id,
                &chunk,
            ) else {
                continue;
            };
            (f, ct)
        } else {
            (FLAG_MULTIPATH, chunk)
        };
        let inner = Frame {
            kind: FrameKind::Data,
            class,
            flags,
            seq: idx as u64,
            src: self_peer_id.to_string(),
            dst: dst_peer_id.to_string(),
            payload: wire_chunk,
        }
        .encode();

        match route {
            ActiveRoute::Direct { addr, .. } => {
                if send_udp_dual(sock_v4, sock_v6, &inner, *addr).await {
                    if let Some(l) = peers.get_mut(dst_peer_id) {
                        l.stats.record_tx(inner.len());
                    }
                }
            }
            ActiveRoute::Relay { via_peer_id } => {
                if let Some((relay_addr, _, _)) = peers
                    .get(via_peer_id)
                    .and_then(|r| r.best_direct_path_readonly(now))
                {
                    let env = Frame {
                        kind: FrameKind::Relay,
                        class,
                        flags: 0,
                        seq: idx as u64,
                        src: self_peer_id.to_string(),
                        dst: dst_peer_id.to_string(),
                        payload: inner,
                    }
                    .encode();
                    if send_udp_dual(sock_v4, sock_v6, &env, relay_addr).await {
                        if let Some(r) = peers.get_mut(via_peer_id) {
                            r.stats.record_tx(env.len());
                        }
                    }
                }
            }
            ActiveRoute::Probing => {}
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_incoming_frame(
    sock_v4: &Arc<UdpSocket>,
    sock_v6: Option<&Arc<UdpSocket>>,
    peers: &mut HashMap<String, PeerLink>,
    peer_ciphers: &HashMap<String, PeerCipher>,
    peer_net_info: &mut HashMap<String, (NatKind, bool, bool, bool, bool)>,
    self_peer_id: &str,
    local_nat: NatKind,
    local_has_v6: bool,
    local_vlan_joined: bool,
    local_remote_sharing: bool,
    local_voice_joined: bool,
    active_test: &mut Option<ActiveSpeedtest>,
    inbound_uploads: &mut HashMap<String, InboundUploadTrack>,
    outbound_down: &mut Option<OutboundDownFlood>,
    reassembler: &mut MultipathReassembler,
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
                peer_ciphers,
                peer_net_info,
                self_peer_id,
                local_nat,
                local_has_v6,
                local_vlan_joined,
                local_remote_sharing,
                local_voice_joined,
                active_test,
                inbound_uploads,
                outbound_down,
                reassembler,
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
            if frame.payload.len() >= 2 {
                let vlan = frame.payload.get(2).copied().unwrap_or(0) != 0;
                let remote = frame.payload.get(3).copied().unwrap_or(0) != 0;
                let voice = frame.payload.get(4).copied().unwrap_or(0) != 0;
                peer_net_info.insert(
                    frame.src.clone(),
                    (
                        NatKind::from_byte(frame.payload[0]),
                        frame.payload[1] != 0,
                        vlan,
                        remote,
                        voice,
                    ),
                );
            }
            let pong = Frame {
                kind: FrameKind::Pong,
                class: TrafficClass::Control,
                flags: 0,
                seq: frame.seq,
                src: self_peer_id.to_string(),
                dst: frame.src.clone(),
                payload: vec![
                    local_nat.to_byte(),
                    u8::from(local_has_v6),
                    u8::from(local_vlan_joined),
                    u8::from(local_remote_sharing),
                    u8::from(local_voice_joined),
                ],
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
            if frame.payload.len() >= 2 {
                let vlan = frame.payload.get(2).copied().unwrap_or(0) != 0;
                let remote = frame.payload.get(3).copied().unwrap_or(0) != 0;
                let voice = frame.payload.get(4).copied().unwrap_or(0) != 0;
                peer_net_info.insert(
                    frame.src.clone(),
                    (
                        NatKind::from_byte(frame.payload[0]),
                        frame.payload[1] != 0,
                        vlan,
                        remote,
                        voice,
                    ),
                );
            }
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
                emit_peer_state(&frame.src, l, now, &route, peer_net_info.get(&frame.src).copied(), emit);
            }
        }
        FrameKind::Data => {
            // Strict E2EE authentication & decryption:
            // If a session cipher is established for `frame.src`, any business packet MUST carry
            // FLAG_ENCRYPTED and pass ChaCha20-Poly1305 + AAD(src,dst) verification (blocks spoofing!).
            let raw_data = if frame.flags & FLAG_ENCRYPTED != 0 {
                let Some(cipher) = peer_ciphers.get(&frame.src) else {
                    return;
                };
                let Some(pt) = cipher.decrypt(
                    FrameKind::Data,
                    frame.class,
                    frame.flags,
                    &frame.src,
                    &frame.dst,
                    &frame.payload,
                ) else {
                    return; // Tampered or spoofed packet -> drop silently!
                };
                pt
            } else {
                // Allow unencrypted synthetic speedtest/leave probes only; drop spoofed unencrypted business data!
                let is_probe = (frame.payload.len() == 4 && &frame.payload[0..4] == LEAVE_MAGIC)
                    || (frame.payload.len() >= 9 && &frame.payload[0..4] == SPEEDTEST_MAGIC);
                if !is_probe && peer_ciphers.contains_key(&frame.src) {
                    return;
                }
                frame.payload
            };

            // Reassemble multi-path striped payloads transparently before inspecting or delivering.
            let payload = if frame.flags & FLAG_MULTIPATH != 0 {
                let Some(full) = reassembler.push(&frame.src, &raw_data, now) else {
                    return;
                };
                full
            } else {
                raw_data
            };

            if payload.len() == 4 && &payload[0..4] == LEAVE_MAGIC {
                peers.remove(&frame.src);
                peer_net_info.remove(&frame.src);
                logger::info("kernel", format!("收到成员 {} 主动离开通知", frame.src));
                emit(KernelEvent::PeerExplicitLeft(frame.src));
                return;
            }
            if payload.len() >= 9 && &payload[0..4] == SPEEDTEST_MAGIC {
                let t_seq = u32::from_be_bytes(payload[4..8].try_into().unwrap_or([0; 4]));
                let op = payload[8];
                match op {
                    ST_OP_PING => {
                        let mut reply_payload = payload;
                        reply_payload[8] = ST_OP_PONG;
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
                    }
                    ST_OP_PONG => {
                        if let Some(ref mut st) = active_test {
                            if st.peer_id == frame.src {
                                if let Some(sent_at) = st.sent_times.remove(&t_seq) {
                                    st.received += 1;
                                    st.rtts_ms.push(sent_at.elapsed().as_secs_f32() * 1000.0);
                                }
                            }
                        }
                    }
                    ST_OP_UP_DATA => {
                        let entry = inbound_uploads
                            .entry(frame.src)
                            .or_insert_with(|| InboundUploadTrack {
                                bytes: 0,
                                first_at: now,
                                last_at: now,
                                reported: false,
                            });
                        entry.bytes += payload.len() as u64;
                        entry.last_at = now;
                    }
                    ST_OP_UP_REPORT => {
                        if payload.len() >= 21 {
                            let rx_bytes =
                                u64::from_be_bytes(payload[9..17].try_into().unwrap_or([0; 8]));
                            let elapsed_ms =
                                u32::from_be_bytes(payload[17..21].try_into().unwrap_or([10; 4]))
                                    .max(10);
                            if let Some(ref mut st) = active_test {
                                if st.peer_id == frame.src {
                                    st.up_mbps = (rx_bytes as f32 * 8.0)
                                        / (elapsed_ms as f32 / 1000.0)
                                        / 1_000_000.0;
                                }
                            }
                        }
                    }
                    ST_OP_DOWN_REQ => {
                        let route = select_route(peers, &frame.src, now);
                        let relay_addr = if let ActiveRoute::Relay { ref via_peer_id } = route {
                            peers
                                .get(via_peer_id)
                                .and_then(|r| r.best_direct_path_readonly(now))
                                .map(|x| x.0)
                        } else {
                            None
                        };
                        spawn_paced_ramp_flood(
                            Arc::clone(sock_v4),
                            sock_v6.cloned(),
                            self_peer_id.to_string(),
                            frame.src,
                            route,
                            relay_addr,
                            ST_OP_DOWN_DATA,
                        );
                        *outbound_down = Some(OutboundDownFlood);
                    }
                    ST_OP_DOWN_DATA => {
                        if let Some(ref mut st) = active_test {
                            if st.peer_id == frame.src {
                                if st.down_first_at.is_none() {
                                    st.down_first_at = Some(now);
                                }
                                st.down_last_at = Some(now);
                                st.down_bytes += payload.len() as u64;
                            }
                        }
                    }
                    _ => {}
                }
                return;
            }

            // Deliver any opaque business-layer payload through the single abstract download event.
            emit(KernelEvent::DataReceived {
                from_peer_id: frame.src,
                class: frame.class,
                payload,
            });
        }
        FrameKind::Relay => unreachable!(),
    }
}
