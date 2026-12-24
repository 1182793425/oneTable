use std::{
    net::TcpStream,
    sync::mpsc::{self, Receiver, Sender},
    thread,
    time::{Duration, Instant},
};

use serde::{Deserialize, Serialize};
use tungstenite::{stream::MaybeTlsStream, Message, WebSocket};
use url::Url;

use crate::kernel::CandidateAddr;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PeerIdentity {
    pub peer_id: String,
    pub display_name: String,
    pub public_key: String,
    pub virtual_ip: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct NetworkHint {
    pub nat_type: String,
    pub has_ipv6: bool,
    pub upload_mbps: Option<f32>,
    pub allow_relay: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BootstrapPeer {
    pub identity: PeerIdentity,
    #[serde(default)]
    pub candidates: Vec<CandidateAddr>,
    #[serde(default)]
    pub network: NetworkHint,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RoomSummary {
    pub id: String,
    pub name: String,
    pub has_password: bool,
    pub host_id: String,
    pub host_name: String,
    pub member_count: usize,
    pub relay_peer_id: Option<String>,
}

#[derive(Debug, Clone)]
pub enum SignalCmd {
    LeaveAndClose,
    SetManualRelay(Option<String>),
    KickMember(String),
    SetRoomPassword(Option<String>),
    UpdateCandidates {
        candidates: Vec<CandidateAddr>,
        nat_type: String,
    },
}

#[derive(Debug, Clone)]
pub enum StartAction {
    CreateRoom {
        name: String,
        password: Option<String>,
        hidden: bool,
    },
    JoinRoom {
        room_id: String,
        password: Option<String>,
    },
}

#[derive(Debug, Clone)]
pub enum SignalEvent {
    Connecting,
    RoomJoined {
        room: RoomSummary,
        self_peer: BootstrapPeer,
        peers: Vec<BootstrapPeer>,
    },
    PeerJoined(BootstrapPeer),
    PeerLeft(String),
    PeerCandidatesUpdated {
        peer_id: String,
        candidates: Vec<CandidateAddr>,
        network: Option<NetworkHint>,
    },
    RelayChanged {
        relay_peer_id: Option<String>,
        manual: bool,
    },
    Kicked(String),
    RoomPasswordUpdated {
        has_password: bool,
    },
    Error(String),
    Disconnected(String),
}

pub struct SignalHandle {
    pub cmd_tx: Sender<SignalCmd>,
    pub evt_rx: Receiver<SignalEvent>,
}

fn to_ws_url(base_http: &str, nickname: &str, access_key: &str) -> Result<String, String> {
    let trimmed = base_http.trim().trim_end_matches('/');
    let mut u = Url::parse(trimmed).map_err(|e| format!("服务器地址无效：{e}"))?;
    match u.scheme() {
        "http" => {
            let _ = u.set_scheme("ws");
        }
        "https" => {
            let _ = u.set_scheme("wss");
        }
        "ws" | "wss" => {}
        other => return Err(format!("不支持的协议：{other}")),
    }
    u.set_path("/ws/signal");
    {
        let mut qp = u.query_pairs_mut();
        qp.append_pair("nickname", nickname);
        let ak = access_key.trim();
        if !ak.is_empty() {
            qp.append_pair("access_key", ak);
        }
    }
    Ok(u.to_string())
}

pub fn connect_and_enter(
    server_url: String,
    access_key: String,
    nickname: String,
    public_key: String,
    action: StartAction,
    egui_ctx: eframe::egui::Context,
) -> SignalHandle {
    let (cmd_tx, cmd_rx) = mpsc::channel::<SignalCmd>();
    let (evt_tx, evt_rx) = mpsc::channel::<SignalEvent>();

    let emit = move |ev: SignalEvent| {
        let _ = evt_tx.send(ev);
        egui_ctx.request_repaint();
    };

    thread::spawn(move || {
        emit(SignalEvent::Connecting);

        let ws_url = match to_ws_url(&server_url, &nickname, &access_key) {
            Ok(u) => u,
            Err(e) => {
                emit(SignalEvent::Error(e));
                emit(SignalEvent::Disconnected("连接失败".to_string()));
                return;
            }
        };

        let (mut socket, _) = match tungstenite::connect(ws_url.as_str()) {
            Ok(pair) => pair,
            Err(e) => {
                emit(SignalEvent::Error(format!("无法连接信令服务器：{e}")));
                emit(SignalEvent::Disconnected("连接失败".to_string()));
                return;
            }
        };

        // Switch underlying TCP stream to short read timeout so we can poll cmds & ping smoothly.
        set_read_timeout(&mut socket, Some(Duration::from_millis(80)));

        let net_hint = serde_json::json!({
            "nat_type": "unknown",
            "has_ipv6": false,
            "allow_relay": true,
        });

        let init_msg = match action {
            StartAction::CreateRoom {
                name,
                password,
                hidden,
            } => serde_json::json!({
                "type": "create_room",
                "name": name,
                "password": password,
                "hidden": hidden,
                "public_key": public_key,
                "network": net_hint,
            }),
            StartAction::JoinRoom { room_id, password } => serde_json::json!({
                "type": "join_room",
                "room_id": room_id,
                "password": password,
                "public_key": public_key,
                "network": net_hint,
            }),
        };

        if let Err(e) = socket.send(Message::Text(init_msg.to_string().into())) {
            emit(SignalEvent::Error(format!("发送建房/进房请求失败：{e}")));
            emit(SignalEvent::Disconnected("发送失败".to_string()));
            return;
        }

        let mut last_ping = Instant::now();

        loop {
            // Check UI commands
            while let Ok(cmd) = cmd_rx.try_recv() {
                match cmd {
                    SignalCmd::LeaveAndClose => {
                        let _ = socket.send(Message::Text(
                            serde_json::json!({ "type": "leave_room" }).to_string().into(),
                        ));
                        let _ = socket.close(None);
                        emit(SignalEvent::Disconnected("已离开房间".to_string()));
                        return;
                    }
                    SignalCmd::SetManualRelay(peer_id) => {
                        let msg = serde_json::json!({
                            "type": "set_manual_relay",
                            "peer_id": peer_id,
                        });
                        let _ = socket.send(Message::Text(msg.to_string().into()));
                    }
                    SignalCmd::KickMember(peer_id) => {
                        let msg = serde_json::json!({
                            "type": "kick_member",
                            "peer_id": peer_id,
                        });
                        let _ = socket.send(Message::Text(msg.to_string().into()));
                    }
                    SignalCmd::SetRoomPassword(password) => {
                        let msg = serde_json::json!({
                            "type": "set_room_password",
                            "password": password,
                        });
                        let _ = socket.send(Message::Text(msg.to_string().into()));
                    }
                    SignalCmd::UpdateCandidates {
                        candidates,
                        nat_type,
                    } => {
                        let has_ipv6 = candidates.iter().any(|c| c.kind == "ipv6");
                        let msg = serde_json::json!({
                            "type": "update_candidates",
                            "candidates": candidates,
                            "network": {
                                "nat_type": nat_type,
                                "has_ipv6": has_ipv6,
                                "allow_relay": true,
                            },
                        });
                        let _ = socket.send(Message::Text(msg.to_string().into()));
                    }
                }
            }

            // Keepalive ping every 15s
            if last_ping.elapsed() >= Duration::from_secs(15) {
                last_ping = Instant::now();
                let _ = socket.send(Message::Text(
                    serde_json::json!({ "type": "ping" }).to_string().into(),
                ));
            }

            // Read incoming WebSocket frames
            match socket.read() {
                Ok(Message::Text(raw)) => {
                    if let Ok(val) = serde_json::from_str::<serde_json::Value>(&raw) {
                        handle_server_json(val, &emit);
                    }
                }
                Ok(Message::Close(_)) => {
                    emit(SignalEvent::Disconnected("服务器已关闭连接".to_string()));
                    return;
                }
                Ok(_) => {}
                Err(tungstenite::Error::Io(ref e))
                    if e.kind() == std::io::ErrorKind::WouldBlock
                        || e.kind() == std::io::ErrorKind::TimedOut =>
                {
                    // Expected timeout to keep polling UI commands.
                }
                Err(e) => {
                    emit(SignalEvent::Disconnected(format!("连接中断：{e}")));
                    return;
                }
            }
        }
    });

    SignalHandle { cmd_tx, evt_rx }
}

fn handle_server_json(val: serde_json::Value, emit: &impl Fn(SignalEvent)) {
    let Some(t) = val.get("type").and_then(|v| v.as_str()) else {
        return;
    };
    match t {
        "room_joined" => {
            if let (Ok(room), Ok(self_peer), Ok(peers)) = (
                serde_json::from_value::<RoomSummary>(val["room"].clone()),
                serde_json::from_value::<BootstrapPeer>(val["self_peer"].clone()),
                serde_json::from_value::<Vec<BootstrapPeer>>(val["peers"].clone()),
            ) {
                emit(SignalEvent::RoomJoined {
                    room,
                    self_peer,
                    peers,
                });
            }
        }
        "peer_joined" => {
            if let Ok(peer) = serde_json::from_value::<BootstrapPeer>(val["peer"].clone()) {
                emit(SignalEvent::PeerJoined(peer));
            }
        }
        "peer_left" => {
            if let Some(pid) = val.get("peer_id").and_then(|v| v.as_str()) {
                emit(SignalEvent::PeerLeft(pid.to_string()));
            }
        }
        "peer_candidates_updated" => {
            if let (Some(pid), Ok(candidates)) = (
                val.get("peer_id").and_then(|v| v.as_str()),
                serde_json::from_value::<Vec<CandidateAddr>>(val["candidates"].clone()),
            ) {
                let network = val
                    .get("network")
                    .and_then(|v| serde_json::from_value::<NetworkHint>(v.clone()).ok());
                emit(SignalEvent::PeerCandidatesUpdated {
                    peer_id: pid.to_string(),
                    candidates,
                    network,
                });
            }
        }
        "relay_changed" => {
            let relay_peer_id = val
                .get("relay_peer_id")
                .and_then(|v| v.as_str())
                .map(ToString::to_string);
            let manual = val.get("manual").and_then(|v| v.as_bool()).unwrap_or(false);
            emit(SignalEvent::RelayChanged {
                relay_peer_id,
                manual,
            });
        }
        "kicked" => {
            let reason = val
                .get("reason")
                .and_then(|v| v.as_str())
                .unwrap_or("你已被移出房间")
                .to_string();
            emit(SignalEvent::Kicked(reason));
        }
        "room_password_updated" => {
            let has_password = val
                .get("has_password")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            emit(SignalEvent::RoomPasswordUpdated { has_password });
        }
        "error" => {
            let msg = val
                .get("message")
                .and_then(|v| v.as_str())
                .unwrap_or("信令错误")
                .to_string();
            emit(SignalEvent::Error(msg));
        }
        _ => {}
    }
}

fn set_read_timeout(socket: &mut WebSocket<MaybeTlsStream<TcpStream>>, dur: Option<Duration>) {
    if let MaybeTlsStream::Plain(stream) = socket.get_mut() {
        let _ = stream.set_read_timeout(dur);
    }
}

#[derive(Debug, Deserialize)]
struct RoomsApiResponse {
    ok: bool,
    #[serde(default)]
    data: Vec<RoomSummary>,
}

/// Fetches the public room lobby list from `<server_url>/api/rooms` on a background thread.
pub fn fetch_rooms(
    server_url: String,
    access_key: String,
    egui_ctx: eframe::egui::Context,
) -> Receiver<Result<Vec<RoomSummary>, String>> {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let base = server_url.trim().trim_end_matches('/');
        let url = format!("{base}/api/rooms");
        let mut cmd = std::process::Command::new("curl.exe");
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        }
        cmd.args(["-fsSL", "-k", "--max-time", "6"]);
        let ak = access_key.trim();
        if !ak.is_empty() {
            cmd.args(["-H", &format!("X-Access-Key: {ak}")]);
        }
        let out = cmd.arg(&url).output();

        let res = match out {
            Ok(o) if o.status.success() => match serde_json::from_slice::<RoomsApiResponse>(&o.stdout) {
                Ok(parsed) if parsed.ok => Ok(parsed.data),
                _ => Err("大厅数据格式无效".to_string()),
            },
            Ok(o) => {
                let msg = String::from_utf8_lossy(&o.stderr);
                let brief = msg.lines().next().unwrap_or("服务器无响应").trim();
                Err(format!("获取大厅失败：{brief}"))
            }
            Err(_) => Err("无法调用 curl.exe 获取大厅".to_string()),
        };
        let _ = tx.send(res);
        egui_ctx.request_repaint();
    });
    rx
}
