//! Virtual LAN shell powered by WinTun (WireGuard's signed Windows L3 TUN driver).
//!
//! 100% decoupled from transport mechanics:
//! - Outbound IPv4 packets from the `oneTable` virtual adapter (`10.88.0.x/24`, `MTU 1240`)
//!   are forwarded via `KernelHandle::send` (unicast) or `KernelHandle::broadcast`
//!   (broadcast `10.88.0.255` / `255.255.255.255` and multicast `224.0.0.0/4`, e.g. Minecraft
//!   `224.0.2.60:4445`).
//! - TCP SYN segments have their MSS option clamped to `<= 1200` to avoid fragmentation.
//! - Broadcast/multicast packets are rate-limited per `(dst_ip, dst_port)` to prevent storms.
//! - Inbound `OTVL`-prefixed packets from `KernelEvent::DataReceived` are injected straight back
//!   into the WinTun adapter.

use std::{
    collections::HashMap,
    net::Ipv4Addr,
    path::PathBuf,
    process::Command,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, RwLock,
    },
    thread,
    time::{Duration, Instant},
};

#[cfg(windows)]
use std::os::windows::process::CommandExt;

use crate::{
    kernel::{KernelCmd, TrafficClass},
    logger,
};
use tokio::sync::mpsc::UnboundedSender;

pub const VLAN_MAGIC: &[u8; 4] = b"OTVL";
pub const VLAN_ADAPTER_NAME: &str = "oneTable";
pub const VLAN_FIREWALL_RULE: &str = "oneTable VLAN Allow";
pub const VLAN_MTU: u32 = 1240;
pub const TCP_MSS_LIMIT: u16 = 1200;
const WINTUN_ZIP_URL: &str = "https://www.wintun.net/builds/wintun-0.14.1.zip";

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Maps virtual IPv4 -> peer_id so outbound unicast packets route directly to the right peer.
pub type VlanRouteTable = Arc<RwLock<HashMap<Ipv4Addr, String>>>;

pub struct VlanSession {
    pub local_ip: Ipv4Addr,
    pub routes: VlanRouteTable,
    stop_flag: Arc<AtomicBool>,
    stopped: AtomicBool,
    #[cfg(windows)]
    adapter_session: Option<Arc<wintun::Session>>,
    #[cfg(windows)]
    adapter: Option<Arc<wintun::Adapter>>,
}

impl VlanSession {
    pub fn start(
        local_ip_str: &str,
        rt_cmd_tx: UnboundedSender<KernelCmd>,
        initial_routes: HashMap<Ipv4Addr, String>,
    ) -> Result<Self, String> {
        let local_ip: Ipv4Addr = local_ip_str
            .parse()
            .map_err(|_| format!("虚拟 IP 无效：{local_ip_str}"))?;

        #[cfg(not(windows))]
        {
            let _ = (rt_cmd_tx, initial_routes);
            return Err("虚拟局域网目前仅支持 Windows".to_string());
        }

        #[cfg(windows)]
        {
            let dll_path = ensure_wintun_dll()?;
            let wintun = unsafe { wintun::load_from_path(&dll_path) }
                .map_err(|e| format!("加载 wintun.dll 失败：{e}"))?;

            // Recreate cleanly if a previous crashed run left an adapter behind.
            let adapter = match wintun::Adapter::open(&wintun, VLAN_ADAPTER_NAME) {
                Ok(a) => a,
                Err(_) => wintun::Adapter::create(&wintun, VLAN_ADAPTER_NAME, "oneTable", None)
                    .map_err(|e| {
                        format!("创建虚拟网卡失败（请右键以管理员身份运行 oneTable）：{e}")
                    })?,
            };

            let session = Arc::new(
                adapter
                    .start_session(wintun::MAX_RING_CAPACITY)
                    .map_err(|e| format!("启动虚拟网卡会话失败：{e}"))?,
            );

            configure_adapter_ip_and_mtu(VLAN_ADAPTER_NAME, local_ip, VLAN_MTU)?;
            let fw_ok = configure_adapter_firewall(VLAN_ADAPTER_NAME);

            let routes = Arc::new(RwLock::new(initial_routes));
            let stop_flag = Arc::new(AtomicBool::new(false));

            let sess_r = Arc::clone(&session);
            let routes_r = Arc::clone(&routes);
            let stop_r = Arc::clone(&stop_flag);

            thread::spawn(move || {
                unsafe {
                    use windows::Win32::System::Threading::{
                        GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_ABOVE_NORMAL,
                    };
                    let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_ABOVE_NORMAL);
                }
                let mut limiter = BroadcastLimiter::default();
                while !stop_r.load(Ordering::Relaxed) {
                    let packet = match sess_r.receive_blocking() {
                        Ok(p) => p,
                        Err(_) => break,
                    };
                    let raw = packet.bytes();
                    if raw.len() < 20 || (raw[0] >> 4) != 4 {
                        continue; // IPv4 only
                    }

                    let dst_ip = Ipv4Addr::new(raw[16], raw[17], raw[18], raw[19]);
                    if dst_ip == local_ip {
                        continue;
                    }

                    let is_bcast_or_mcast = dst_ip.is_broadcast()
                        || dst_ip.is_multicast()
                        || (dst_ip.octets()[0] == 10
                            && dst_ip.octets()[1] == 88
                            && dst_ip.octets()[2] == 0
                            && dst_ip.octets()[3] == 255);

                    let mut payload = Vec::with_capacity(4 + raw.len());
                    payload.extend_from_slice(VLAN_MAGIC);
                    payload.extend_from_slice(raw);
                    clamp_tcp_mss_in_place(&mut payload[4..], TCP_MSS_LIMIT);

                    if is_bcast_or_mcast {
                        let dst_port = extract_udp_dst_port(raw).unwrap_or(0);
                        // Drop pure Windows OS background discovery noise (NetBIOS/SSDP/WSD/mDNS/LLMNR)
                        // while forwarding ALL games' broadcast & multicast discovery universally.
                        if matches!(dst_port, 137 | 138 | 1900 | 3702 | 5353 | 5355) {
                            continue;
                        }
                        if !limiter.allow((dst_ip, dst_port), Instant::now()) {
                            continue;
                        }
                        let _ = rt_cmd_tx.send(KernelCmd::BroadcastData {
                            class: TrafficClass::Realtime,
                            payload,
                        });
                    } else if let Some(target_peer) =
                        routes_r.read().ok().and_then(|g| g.get(&dst_ip).cloned())
                    {
                        let _ = rt_cmd_tx.send(KernelCmd::SendData {
                            dst_peer_id: target_peer,
                            class: TrafficClass::Realtime,
                            payload,
                        });
                    }
                }
            });

            logger::info(
                "vlan",
                if fw_ok {
                    format!("WinTun 虚拟网卡已开启：{local_ip}/24 MTU={VLAN_MTU}（防火墙已放行）")
                } else {
                    format!("WinTun 虚拟网卡已开启：{local_ip}/24 MTU={VLAN_MTU}（防火墙放行失败）")
                },
            );
            Ok(Self {
                local_ip,
                routes,
                stop_flag,
                stopped: AtomicBool::new(false),
                adapter_session: Some(session),
                adapter: Some(adapter),
            })
        }
    }

    pub fn update_routes(&self, next: HashMap<Ipv4Addr, String>) {
        if let Ok(mut g) = self.routes.write() {
            *g = next;
        }
    }

    /// Returns a lock-free fast-path dispatcher invoked directly on the tokio UDP thread
    /// so inbound `OTVL` game packets inject into WinTun in <0.05ms (bypasses egui completely,
    /// works at full speed even when oneTable is minimized to the system tray!).
    pub fn fast_inbound_dispatcher(&self) -> Arc<dyn Fn(&str, &[u8]) -> bool + Send + Sync> {
        #[cfg(windows)]
        {
            let sess_opt = self.adapter_session.clone();
            Arc::new(move |_from_peer: &str, payload: &[u8]| {
                if payload.len() <= 4 || &payload[0..4] != VLAN_MAGIC {
                    return false;
                }
                let ip_packet = &payload[4..];
                if ip_packet.len() >= 20 && (ip_packet[0] >> 4) == 4 {
                    if let Some(ref sess) = sess_opt {
                        if let Ok(mut buf) = sess.allocate_send_packet(ip_packet.len() as u16) {
                            buf.bytes_mut().copy_from_slice(ip_packet);
                            clamp_tcp_mss_in_place(buf.bytes_mut(), TCP_MSS_LIMIT);
                            sess.send_packet(buf);
                        }
                    }
                }
                true
            })
        }
        #[cfg(not(windows))]
        {
            Arc::new(|_from_peer: &str, _payload: &[u8]| false)
        }
    }

    /// Injects an inbound IPv4 packet (without `OTVL` prefix) directly into the local WinTun adapter.
    pub fn inject_inbound(&self, ip_packet: &[u8]) {
        #[cfg(windows)]
        {
            if ip_packet.len() < 20 || (ip_packet[0] >> 4) != 4 {
                return;
            }
            if let Some(sess) = &self.adapter_session {
                if let Ok(mut buf) = sess.allocate_send_packet(ip_packet.len() as u16) {
                    buf.bytes_mut().copy_from_slice(ip_packet);
                    clamp_tcp_mss_in_place(buf.bytes_mut(), TCP_MSS_LIMIT);
                    sess.send_packet(buf);
                }
            }
        }
        #[cfg(not(windows))]
        {
            let _ = ip_packet;
        }
    }

    pub fn stop(&mut self) {
        if self.stopped.swap(true, Ordering::SeqCst) {
            return;
        }
        self.stop_flag.store(true, Ordering::SeqCst);
        #[cfg(windows)]
        {
            // Shutdown ring session first, then drop both session & adapter handles so
            // WinTun immediately removes the ephemeral `oneTable` virtual adapter.
            if let Some(sess) = self.adapter_session.take() {
                let _ = sess.shutdown();
                drop(sess);
            }
            if let Some(ad) = self.adapter.take() {
                drop(ad);
            }
            remove_adapter_firewall();
        }
        logger::info("vlan", "WinTun 虚拟网卡及防火墙规则已清理关闭");
    }
}

impl Drop for VlanSession {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(windows)]
fn hidden_cmd(program: &str) -> Command {
    let mut cmd = Command::new(program);
    cmd.creation_flags(CREATE_NO_WINDOW);
    cmd
}

#[cfg(windows)]
fn ensure_wintun_dll() -> Result<PathBuf, String> {
    let exe = std::env::current_exe().map_err(|e| format!("无法定位程序路径：{e}"))?;
    let dir = exe
        .parent()
        .ok_or_else(|| "无法定位程序目录".to_string())?;
    let dll = dir.join("wintun.dll");
    if dll.exists() {
        return Ok(dll);
    }

    logger::info("vlan", "未找到 wintun.dll，正在从官方源下载…");
    let zip_path = dir.join("wintun_tmp.zip");
    let extract_dir = dir.join("wintun_tmp_dir");
    let out = hidden_cmd("curl.exe")
        .args([
            "-fsSL",
            "--max-time",
            "45",
            "-o",
            &zip_path.to_string_lossy(),
            WINTUN_ZIP_URL,
        ])
        .output()
        .map_err(|_| "未找到 wintun.dll，且无法调用 curl.exe 下载".to_string())?;

    if !out.status.success() || !zip_path.exists() {
        let _ = std::fs::remove_file(&zip_path);
        return Err("下载官方 wintun 驱动包失败，请手动放入 wintun.dll 到程序同目录".to_string());
    }

    let ps = format!(
        "Expand-Archive -Path '{}' -DestinationPath '{}' -Force; \
         Copy-Item -Path '{}\\wintun\\bin\\amd64\\wintun.dll' -Destination '{}' -Force",
        zip_path.to_string_lossy().replace('\'', "''"),
        extract_dir.to_string_lossy().replace('\'', "''"),
        extract_dir.to_string_lossy().replace('\'', "''"),
        dll.to_string_lossy().replace('\'', "''"),
    );
    let _ = hidden_cmd("powershell")
        .args(["-NoProfile", "-NonInteractive", "-Command", &ps])
        .output();
    let _ = std::fs::remove_file(&zip_path);
    let _ = std::fs::remove_dir_all(&extract_dir);

    if dll.exists() {
        logger::info("vlan", "wintun.dll 下载并解压完成");
        Ok(dll)
    } else {
        Err("解压 wintun.dll 失败，请手动放入程序同目录".to_string())
    }
}

#[cfg(windows)]
fn configure_adapter_ip_and_mtu(name: &str, ip: Ipv4Addr, mtu: u32) -> Result<(), String> {
    let ip_s = ip.to_string();
    let st = hidden_cmd("netsh")
        .args([
            "interface",
            "ipv4",
            "set",
            "address",
            &format!("name={name}"),
            "source=static",
            &format!("addr={ip_s}"),
            "mask=255.255.255.0",
            "store=active",
        ])
        .output()
        .map_err(|e| format!("执行 netsh 配置虚拟 IP 失败：{e}"))?;

    if !st.status.success() {
        return Err("配置虚拟网卡 IP 失败，请以管理员身份运行 oneTable".to_string());
    }

    let _ = hidden_cmd("netsh")
        .args([
            "interface",
            "ipv4",
            "set",
            "subinterface",
            name,
            &format!("mtu={mtu}"),
            "store=active",
        ])
        .output();

    // Universal game LAN discovery (zero game-specific hardcoding):
    // Because `oneTable` has NO default gateway (0.0.0.0/0), setting a low interface metric
    // + active 224.0.0.0/4 multicast route never affects internet or physical LAN unicast,
    // while ensuring ALL games' unbound 255.255.255.255 broadcast & 224.0.0.0/4 multicast
    // room discovery automatically traverse the virtual LAN (auto-removed when adapter closes).
    let _ = hidden_cmd("netsh")
        .args([
            "interface",
            "ipv4",
            "set",
            "interface",
            name,
            "metric=5",
            "store=active",
        ])
        .output();

    let _ = hidden_cmd("netsh")
        .args([
            "interface",
            "ipv4",
            "add",
            "route",
            "224.0.0.0/4",
            &format!("interface={name}"),
            "metric=5",
            "store=active",
        ])
        .output();

    Ok(())
}

/// Switches ONLY the `oneTable` virtual interface to `Private` profile and adds a single
/// interface-scoped inbound allow rule so Ping and LAN game discovery work without touching
/// any physical Wi-Fi/Ethernet adapter or global firewall profile.
#[cfg(windows)]
fn configure_adapter_firewall(name: &str) -> bool {
    // Use PowerShell `New-NetFirewallRule` because `netsh advfirewall add rule` does NOT support `interface=<alias>`.
    let ps = format!(
        "Set-NetConnectionProfile -InterfaceAlias '{name}' -NetworkCategory Private -ErrorAction SilentlyContinue; \
         Remove-NetFirewallRule -DisplayName '{VLAN_FIREWALL_RULE}' -ErrorAction SilentlyContinue; \
         New-NetFirewallRule -DisplayName '{VLAN_FIREWALL_RULE}' -Direction Inbound -InterfaceAlias '{name}' -Profile Any -Action Allow -ErrorAction Stop | Out-Null"
    );
    let st = hidden_cmd("powershell")
        .args(["-NoProfile", "-NonInteractive", "-Command", &ps])
        .output();

    match st {
        Ok(out) if out.status.success() => {
            logger::info(
                "vlan",
                format!("已将 {name} 设为专用网络并添加防火墙放行规则：{VLAN_FIREWALL_RULE}"),
            );
            true
        }
        Ok(out) => {
            let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
            logger::warn(
                "vlan",
                if err.is_empty() {
                    "添加虚拟网卡防火墙放行规则失败（请右键以管理员身份运行）".to_string()
                } else {
                    format!("添加虚拟网卡防火墙放行规则失败：{err}")
                },
            );
            false
        }
        Err(e) => {
            logger::warn("vlan", format!("调用 PowerShell 配置防火墙失败：{e}"));
            false
        }
    }
}

#[cfg(windows)]
fn remove_adapter_firewall() {
    let ps = format!(
        "Remove-NetFirewallRule -DisplayName '{VLAN_FIREWALL_RULE}' -ErrorAction SilentlyContinue"
    );
    let _ = hidden_cmd("powershell")
        .args(["-NoProfile", "-NonInteractive", "-Command", &ps])
        .output();
}

/// Limits broadcast/multicast discovery packets to max 10 packets/sec per `(dst_ip, dst_port)`
/// so Minecraft LAN discovery (`224.0.2.60:4445`) passes instantaneously while storms are blocked.
#[derive(Default)]
struct BroadcastLimiter {
    windows: HashMap<(Ipv4Addr, u16), (Instant, u32)>,
}

impl BroadcastLimiter {
    fn allow(&mut self, key: (Ipv4Addr, u16), now: Instant) -> bool {
        let entry = self.windows.entry(key).or_insert((now, 0));
        if now.duration_since(entry.0) >= Duration::from_secs(1) {
            *entry = (now, 1);
            return true;
        }
        if entry.1 < 10 {
            entry.1 += 1;
            true
        } else {
            false
        }
    }
}

fn extract_udp_dst_port(ip_pkt: &[u8]) -> Option<u16> {
    if ip_pkt.len() < 20 || ip_pkt[9] != 17 {
        return None;
    }
    let ihl = ((ip_pkt[0] & 0x0f) as usize) * 4;
    if ip_pkt.len() < ihl + 4 {
        return None;
    }
    Some(u16::from_be_bytes([ip_pkt[ihl + 2], ip_pkt[ihl + 3]]))
}

/// Clamps TCP SYN MSS option down to `max_mss` in place with RFC 1624 incremental checksum fix.
pub fn clamp_tcp_mss_in_place(ip_pkt: &mut [u8], max_mss: u16) {
    if ip_pkt.len() < 20 || (ip_pkt[0] >> 4) != 4 || ip_pkt[9] != 6 {
        return;
    }
    let ihl = ((ip_pkt[0] & 0x0f) as usize) * 4;
    if ip_pkt.len() < ihl + 20 {
        return;
    }
    let flags = ip_pkt[ihl + 13];
    if flags & 0x02 == 0 {
        return; // Not a SYN packet
    }
    let tcp_hdr_len = ((ip_pkt[ihl + 12] >> 4) as usize) * 4;
    if tcp_hdr_len <= 20 || ip_pkt.len() < ihl + tcp_hdr_len {
        return;
    }
    let mut off = ihl + 20;
    let end = ihl + tcp_hdr_len;
    while off < end {
        let kind = ip_pkt[off];
        if kind == 0 {
            break; // End of options
        }
        if kind == 1 {
            off += 1; // NOP
            continue;
        }
        if off + 1 >= end {
            break;
        }
        let opt_len = ip_pkt[off + 1] as usize;
        if opt_len < 2 || off + opt_len > end {
            break;
        }
        if kind == 2 && opt_len == 4 && off + 4 <= end {
            let old_mss = u16::from_be_bytes([ip_pkt[off + 2], ip_pkt[off + 3]]);
            if old_mss > max_mss {
                let new_bytes = max_mss.to_be_bytes();
                ip_pkt[off + 2] = new_bytes[0];
                ip_pkt[off + 3] = new_bytes[1];

                // RFC 1624 incremental TCP checksum update
                let old_sum = u16::from_be_bytes([ip_pkt[ihl + 16], ip_pkt[ihl + 17]]);
                let sum = (!old_sum as u32) + (!old_mss as u16 as u32) + (max_mss as u32);
                let folded = (sum & 0xffff) + (sum >> 16);
                let new_sum = !((folded + (folded >> 16)) as u16);
                let sb = new_sum.to_be_bytes();
                ip_pkt[ihl + 16] = sb[0];
                ip_pkt[ihl + 17] = sb[1];
            }
            break;
        }
        off += opt_len;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn broadcast_limiter_caps_per_second() {
        let mut lim = BroadcastLimiter::default();
        let now = Instant::now();
        let key = (Ipv4Addr::new(224, 0, 2, 60), 4445);
        for _ in 0..10 {
            assert!(lim.allow(key, now));
        }
        assert!(!lim.allow(key, now));
        assert!(lim.allow(key, now + Duration::from_secs(1)));
    }
}
