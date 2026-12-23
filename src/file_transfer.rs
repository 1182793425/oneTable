//! High-speed pipelined direct TCP file transfer (full gigabit+ LAN speed).
//!
//! Signaling (`FileOffer` / `FileReject`) travels over the existing P2P kernel control channel.
//! Data streams over a dedicated direct TCP socket using:
//! - 4 MB direct chunks (no BufReader/BufWriter double copies)
//! - 2-thread overlapped disk ↔ network pipeline (16 MB in-flight)
//! - 8 MB OS TCP socket buffers (SO_SNDBUF / SO_RCVBUF)

use std::{
    fs::{self, File},
    io::{Read, Write},
    net::{IpAddr, SocketAddr, TcpStream},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, Sender},
        Arc,
    },
    thread,
    time::{Duration, Instant},
};

use eframe::egui;

const CHUNK_SIZE: usize = 4 * 1024 * 1024; // 4 MB direct I/O chunk
const PIPELINE_DEPTH: usize = 4; // 4 * 4 MB = 16 MB in-flight ring
const SOCK_BUF_SIZE: i32 = 8 * 1024 * 1024; // 8 MB SO_SNDBUF / SO_RCVBUF

#[derive(Debug, Clone)]
pub enum TransferDirection {
    Send,
    Receive,
}

#[derive(Debug, Clone)]
pub enum TransferState {
    WaitingPeer,
    Active,
    Done(PathBuf),
    Failed(String),
}

#[derive(Debug, Clone)]
pub struct TransferProgress {
    pub id: u64,
    #[allow(dead_code)]
    pub peer_name: String,
    pub file_name: String,
    pub direction: TransferDirection,
    pub transferred: u64,
    pub total: u64,
    pub speed_bps: f64,
    pub elapsed_secs: f64,
    pub state: TransferState,
}

#[derive(Debug, Clone)]
pub struct TransferUpdate {
    pub id: u64,
    pub transferred: u64,
    pub speed_bps: f64,
    pub elapsed_secs: f64,
    pub state: TransferState,
}

#[cfg(windows)]
fn tune_tcp_socket(stream: &TcpStream) {
    use std::os::windows::io::AsRawSocket;
    use windows_sys::Win32::Networking::WinSock::{setsockopt, SOL_SOCKET, SO_RCVBUF, SO_SNDBUF};
    let raw = stream.as_raw_socket() as usize;
    unsafe {
        setsockopt(
            raw,
            SOL_SOCKET,
            SO_SNDBUF,
            &SOCK_BUF_SIZE as *const i32 as *const u8,
            std::mem::size_of::<i32>() as i32,
        );
        setsockopt(
            raw,
            SOL_SOCKET,
            SO_RCVBUF,
            &SOCK_BUF_SIZE as *const i32 as *const u8,
            std::mem::size_of::<i32>() as i32,
        );
    }
}

#[cfg(not(windows))]
fn tune_tcp_socket(_stream: &TcpStream) {}

/// Opens a native Windows file-picker dialog and returns the chosen path.
#[cfg(windows)]
pub fn pick_file_dialog() -> Option<PathBuf> {
    use windows_sys::Win32::UI::Controls::Dialogs::{
        GetOpenFileNameW, OFN_FILEMUSTEXIST, OFN_NOCHANGEDIR, OFN_PATHMUSTEXIST, OPENFILENAMEW,
    };

    let mut file_buf = vec![0u16; 1024];
    let filter: Vec<u16> = "所有文件 (*.*)\0*.*\0\0".encode_utf16().collect();
    let title: Vec<u16> = "选择要发送的文件\0".encode_utf16().collect();

    let mut ofn: OPENFILENAMEW = unsafe { std::mem::zeroed() };
    ofn.lStructSize = std::mem::size_of::<OPENFILENAMEW>() as u32;
    ofn.lpstrFilter = filter.as_ptr();
    ofn.lpstrFile = file_buf.as_mut_ptr();
    ofn.nMaxFile = file_buf.len() as u32;
    ofn.lpstrTitle = title.as_ptr();
    ofn.Flags = OFN_FILEMUSTEXIST | OFN_PATHMUSTEXIST | OFN_NOCHANGEDIR;

    let ok = unsafe { GetOpenFileNameW(&mut ofn) };
    if ok == 0 {
        return None;
    }
    let end = file_buf.iter().position(|&c| c == 0).unwrap_or(file_buf.len());
    Some(PathBuf::from(String::from_utf16_lossy(&file_buf[..end])))
}

/// Opens a native Windows Save-As dialog prefilled with `default_name`.
#[cfg(windows)]
pub fn pick_save_dialog(default_name: &str) -> Option<PathBuf> {
    use windows_sys::Win32::UI::Controls::Dialogs::{
        GetSaveFileNameW, OFN_NOCHANGEDIR, OFN_OVERWRITEPROMPT, OFN_PATHMUSTEXIST, OPENFILENAMEW,
    };

    let safe_name = Path::new(default_name)
        .file_name()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("received_file");

    let mut file_buf = vec![0u16; 1024];
    let name_utf16: Vec<u16> = safe_name.encode_utf16().collect();
    let copy_len = name_utf16.len().min(file_buf.len() - 1);
    file_buf[..copy_len].copy_from_slice(&name_utf16[..copy_len]);

    let filter: Vec<u16> = "所有文件 (*.*)\0*.*\0\0".encode_utf16().collect();
    let title: Vec<u16> = "选择保存位置\0".encode_utf16().collect();

    let mut ofn: OPENFILENAMEW = unsafe { std::mem::zeroed() };
    ofn.lStructSize = std::mem::size_of::<OPENFILENAMEW>() as u32;
    ofn.lpstrFilter = filter.as_ptr();
    ofn.lpstrFile = file_buf.as_mut_ptr();
    ofn.nMaxFile = file_buf.len() as u32;
    ofn.lpstrTitle = title.as_ptr();
    ofn.Flags = OFN_OVERWRITEPROMPT | OFN_PATHMUSTEXIST | OFN_NOCHANGEDIR;

    let ok = unsafe { GetSaveFileNameW(&mut ofn) };
    if ok == 0 {
        return None;
    }
    let end = file_buf.iter().position(|&c| c == 0).unwrap_or(file_buf.len());
    Some(PathBuf::from(String::from_utf16_lossy(&file_buf[..end])))
}

#[cfg(not(windows))]
pub fn pick_save_dialog(_default_name: &str) -> Option<PathBuf> {
    None
}

/// Incoming file offer awaiting explicit user acceptance and save path selection.
#[derive(Debug, Clone)]
pub struct PendingOffer {
    pub id: u64,
    pub from_peer_id: String,
    pub peer_name: String,
    pub peer_ip: IpAddr,
    pub port: u16,
    pub file_name: String,
    pub total: u64,
}

#[cfg(not(windows))]
pub fn pick_file_dialog() -> Option<PathBuf> {
    None
}

/// Picks a non-colliding save path in the user's Downloads folder.
#[allow(dead_code)]
pub fn unique_download_path(file_name: &str) -> PathBuf {
    let safe_name = Path::new(file_name)
        .file_name()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("received_file");

    let base_dir = directories::UserDirs::new()
        .and_then(|u| u.download_dir().map(|p| p.to_path_buf()))
        .unwrap_or_else(std::env::temp_dir);
    let _ = fs::create_dir_all(&base_dir);

    let candidate = base_dir.join(safe_name);
    if !candidate.exists() {
        return candidate;
    }

    let stem = Path::new(safe_name)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("file");
    let ext = Path::new(safe_name)
        .extension()
        .and_then(|s| s.to_str())
        .map(|e| format!(".{e}"))
        .unwrap_or_default();

    for i in 1..=999 {
        let next = base_dir.join(format!("{stem} ({i}){ext}"));
        if !next.exists() {
            return next;
        }
    }
    base_dir.join(format!("{stem}_new{ext}"))
}

pub fn format_size(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = KB * 1024.0;
    const GB: f64 = MB * 1024.0;
    let b = bytes as f64;
    if b >= GB {
        format!("{:.2} GB", b / GB)
    } else if b >= MB {
        format!("{:.1} MB", b / MB)
    } else if b >= KB {
        format!("{:.0} KB", b / KB)
    } else {
        format!("{bytes} B")
    }
}

pub fn format_speed(bps: f64) -> String {
    let mb = bps / (1024.0 * 1024.0);
    if mb >= 1.0 {
        format!("{mb:.1} MB/s")
    } else {
        format!("{:.0} KB/s", bps / 1024.0)
    }
}

pub struct FileTransferManager {
    tx: Sender<TransferUpdate>,
    pub rx: Receiver<TransferUpdate>,
    pub items: Vec<TransferProgress>,
    pub pending_offers: Vec<PendingOffer>,
    next_id: u64,
}

impl FileTransferManager {
    pub fn new() -> Self {
        let (tx, rx) = mpsc::channel();
        Self {
            tx,
            rx,
            items: Vec::new(),
            pending_offers: Vec::new(),
            next_id: 1,
        }
    }

    pub fn alloc_id(&mut self) -> u64 {
        let id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1);
        id
    }

    /// Starts listening on an ephemeral TCP port and streams `file_path` with a
    /// pipelined disk-reader → TCP-writer architecture (recycled 4 MB buffers).
    pub fn start_send(
        &mut self,
        id: u64,
        peer_name: String,
        file_path: PathBuf,
        ctx: egui::Context,
    ) -> Result<(u16, String, u64), String> {
        let meta = fs::metadata(&file_path).map_err(|e| format!("无法读取文件：{e}"))?;
        let total = meta.len();
        let file_name = file_path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("file")
            .to_string();

        let listener = crate::kernel::engine::bind_dual_tcp_listener()
            .map_err(|e| format!("绑定传输端口失败：{e}"))?;
        let port = listener
            .local_addr()
            .map_err(|e| format!("获取端口失败：{e}"))?
            .port();
        let _ = listener.set_nonblocking(true);

        self.items.push(TransferProgress {
            id,
            peer_name,
            file_name: file_name.clone(),
            direction: TransferDirection::Send,
            transferred: 0,
            total,
            speed_bps: 0.0,
            elapsed_secs: 0.0,
            state: TransferState::WaitingPeer,
        });

        let tx = self.tx.clone();
        let cancel = Arc::new(AtomicBool::new(false));
        let path_t = file_path.clone();

        thread::spawn(move || {
            let wait_start = Instant::now();
            let mut stream = loop {
                if cancel.load(Ordering::Relaxed) || wait_start.elapsed() > Duration::from_secs(60)
                {
                    let _ = tx.send(TransferUpdate {
                        id,
                        transferred: 0,
                        speed_bps: 0.0,
                        elapsed_secs: 0.0,
                        state: TransferState::Failed("等待对方连接超时".to_string()),
                    });
                    ctx.request_repaint();
                    return;
                }
                match listener.accept() {
                    Ok((s, _)) => break s,
                    Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(50));
                    }
                    Err(e) => {
                        let _ = tx.send(TransferUpdate {
                            id,
                            transferred: 0,
                            speed_bps: 0.0,
                            elapsed_secs: 0.0,
                            state: TransferState::Failed(format!("接受连接失败：{e}")),
                        });
                        ctx.request_repaint();
                        return;
                    }
                }
            };

            let _ = stream.set_nonblocking(false);
            let _ = stream.set_write_timeout(Some(Duration::from_secs(15)));
            tune_tcp_socket(&stream);

            let mut file = match File::open(&path_t) {
                Ok(f) => f,
                Err(_) => {
                    let _ = tx.send(TransferUpdate {
                        id,
                        transferred: 0,
                        speed_bps: 0.0,
                        elapsed_secs: 0.0,
                        state: TransferState::Failed("打开本地文件失败".to_string()),
                    });
                    ctx.request_repaint();
                    return;
                }
            };

            // 16-byte header: id (u64 LE) + file_size (u64 LE)
            if stream.write_all(&id.to_le_bytes()).is_err()
                || stream.write_all(&total.to_le_bytes()).is_err()
            {
                let _ = tx.send(TransferUpdate {
                    id,
                    transferred: 0,
                    speed_bps: 0.0,
                    elapsed_secs: 0.0,
                    state: TransferState::Failed("发送文件头失败".to_string()),
                });
                ctx.request_repaint();
                return;
            }

            // Recycled buffer pool for zero per-chunk heap allocation
            let (full_tx, full_rx) = mpsc::sync_channel::<(Vec<u8>, usize)>(PIPELINE_DEPTH);
            let (free_tx, free_rx) = mpsc::sync_channel::<Vec<u8>>(PIPELINE_DEPTH);
            for _ in 0..PIPELINE_DEPTH {
                let _ = free_tx.send(vec![0u8; CHUNK_SIZE]);
            }

            let reader_handle = thread::spawn(move || -> Result<(), String> {
                while let Ok(mut buf) = free_rx.recv() {
                    let mut filled = 0;
                    while filled < buf.len() {
                        match file.read(&mut buf[filled..]) {
                            Ok(0) => break,
                            Ok(n) => filled += n,
                            Err(e) => return Err(format!("读取失败：{e}")),
                        }
                    }
                    if filled == 0 {
                        break;
                    }
                    if full_tx.send((buf, filled)).is_err() {
                        break;
                    }
                }
                Ok(())
            });

            let t0 = Instant::now();
            let mut last_emit = Instant::now();
            let mut sent: u64 = 0;
            let mut write_err: Option<String> = None;

            while let Ok((buf, n)) = full_rx.recv() {
                if let Err(e) = stream.write_all(&buf[..n]) {
                    write_err = Some(format!("发送中断：{e}"));
                    break;
                }
                let _ = free_tx.send(buf);
                sent += n as u64;
                if last_emit.elapsed() >= Duration::from_millis(120) {
                    let secs = t0.elapsed().as_secs_f64().max(0.001);
                    let _ = tx.send(TransferUpdate {
                        id,
                        transferred: sent,
                        speed_bps: sent as f64 / secs,
                        elapsed_secs: secs,
                        state: TransferState::Active,
                    });
                    ctx.request_repaint();
                    last_emit = Instant::now();
                }
            }
            drop(full_rx);
            drop(free_tx);
            let read_res = reader_handle.join().unwrap_or(Ok(()));

            let secs = t0.elapsed().as_secs_f64().max(0.001);
            let state = if let Some(err) = write_err {
                TransferState::Failed(err)
            } else if let Err(err) = read_res {
                TransferState::Failed(err)
            } else {
                TransferState::Done(path_t)
            };
            let _ = tx.send(TransferUpdate {
                id,
                transferred: sent,
                speed_bps: sent as f64 / secs,
                elapsed_secs: secs,
                state,
            });
            ctx.request_repaint();
        });

        Ok((port, file_name, total))
    }

    /// Connects to the sender's IP + offered TCP port and writes the file to the explicit
    /// user-chosen `save_path` using a pipelined TCP-reader → disk-writer architecture.
    pub fn start_receive(
        &mut self,
        id: u64,
        peer_name: String,
        peer_ip: IpAddr,
        port: u16,
        file_name: String,
        total: u64,
        save_path: PathBuf,
        ctx: egui::Context,
    ) {
        self.items.push(TransferProgress {
            id,
            peer_name,
            file_name,
            direction: TransferDirection::Receive,
            transferred: 0,
            total,
            speed_bps: 0.0,
            elapsed_secs: 0.0,
            state: TransferState::WaitingPeer,
        });

        let tx = self.tx.clone();
        let addr = SocketAddr::new(peer_ip, port);

        thread::spawn(move || {
            let mut stream = match TcpStream::connect_timeout(&addr, Duration::from_secs(6)) {
                Ok(s) => s,
                Err(e) => {
                    let _ = tx.send(TransferUpdate {
                        id,
                        transferred: 0,
                        speed_bps: 0.0,
                        elapsed_secs: 0.0,
                        state: TransferState::Failed(format!("直连对方 TCP {addr} 失败：{e}")),
                    });
                    ctx.request_repaint();
                    return;
                }
            };
            let _ = stream.set_read_timeout(Some(Duration::from_secs(15)));
            tune_tcp_socket(&stream);

            let mut hdr = [0u8; 16];
            if stream.read_exact(&mut hdr).is_err() {
                let _ = tx.send(TransferUpdate {
                    id,
                    transferred: 0,
                    speed_bps: 0.0,
                    elapsed_secs: 0.0,
                    state: TransferState::Failed("读取文件头失败".to_string()),
                });
                ctx.request_repaint();
                return;
            }
            let file_size = u64::from_le_bytes(hdr[8..16].try_into().unwrap_or([0; 8]));

            let mut file = match File::create(&save_path) {
                Ok(f) => f,
                Err(_) => {
                    let _ = tx.send(TransferUpdate {
                        id,
                        transferred: 0,
                        speed_bps: 0.0,
                        elapsed_secs: 0.0,
                        state: TransferState::Failed("创建本地文件失败".to_string()),
                    });
                    ctx.request_repaint();
                    return;
                }
            };
            // Pre-allocate file size to reduce NTFS fragmentation & speed up sequential writes
            if file_size > 0 {
                let _ = file.set_len(file_size);
            }

            let (full_tx, full_rx) = mpsc::sync_channel::<(Vec<u8>, usize)>(PIPELINE_DEPTH);
            let (free_tx, free_rx) = mpsc::sync_channel::<Vec<u8>>(PIPELINE_DEPTH);
            for _ in 0..PIPELINE_DEPTH {
                let _ = free_tx.send(vec![0u8; CHUNK_SIZE]);
            }

            let writer_handle = thread::spawn(move || -> Result<(), String> {
                while let Ok((buf, n)) = full_rx.recv() {
                    if let Err(e) = file.write_all(&buf[..n]) {
                        return Err(format!("写入磁盘失败：{e}"));
                    }
                    let _ = free_tx.send(buf);
                }
                Ok(())
            });

            let t0 = Instant::now();
            let mut last_emit = Instant::now();
            let mut received: u64 = 0;
            let mut net_err: Option<String> = None;

            while let Ok(mut buf) = free_rx.recv() {
                let mut want = buf.len();
                if file_size > 0 {
                    let rem = file_size.saturating_sub(received);
                    if rem == 0 {
                        break;
                    }
                    want = want.min(rem as usize);
                }
                match stream.read(&mut buf[..want]) {
                    Ok(0) => break,
                    Ok(n) => {
                        if full_tx.send((buf, n)).is_err() {
                            break;
                        }
                        received += n as u64;
                        if last_emit.elapsed() >= Duration::from_millis(120) {
                            let secs = t0.elapsed().as_secs_f64().max(0.001);
                            let _ = tx.send(TransferUpdate {
                                id,
                                transferred: received,
                                speed_bps: received as f64 / secs,
                                elapsed_secs: secs,
                                state: TransferState::Active,
                            });
                            ctx.request_repaint();
                            last_emit = Instant::now();
                        }
                    }
                    Err(e) => {
                        net_err = Some(format!("接收中断：{e}"));
                        break;
                    }
                }
            }
            drop(full_tx);
            drop(free_rx);
            let write_res = writer_handle.join().unwrap_or(Ok(()));

            let secs = t0.elapsed().as_secs_f64().max(0.001);
            let state = if let Some(err) = net_err {
                TransferState::Failed(err)
            } else if let Err(err) = write_res {
                TransferState::Failed(err)
            } else {
                TransferState::Done(save_path)
            };
            let _ = tx.send(TransferUpdate {
                id,
                transferred: received,
                speed_bps: received as f64 / secs,
                elapsed_secs: secs,
                state,
            });
            ctx.request_repaint();
        });
    }

    pub fn poll(&mut self) {
        while let Ok(u) = self.rx.try_recv() {
            if let Some(item) = self.items.iter_mut().find(|i| i.id == u.id) {
                item.transferred = u.transferred;
                item.speed_bps = u.speed_bps;
                item.elapsed_secs = u.elapsed_secs;
                item.state = u.state;
            }
        }
        // Keep the latest 4 entries visible so UI stays compact.
        if self.items.len() > 4 {
            let drain = self.items.len() - 4;
            self.items.drain(0..drain);
        }
    }
}
