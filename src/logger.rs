//! Ephemeral session logger.
//!
//! - Automatically cleared on **every startup** and **every shutdown**.
//! - Thread-safe in-memory ring buffer + optional session file mirrored to disk.
//! - Provides one-click diagnostic error extraction for copying to clipboard.

use std::{
    collections::VecDeque,
    fs::{self, OpenOptions},
    io::Write,
    path::PathBuf,
    sync::{Mutex, OnceLock},
    time::{SystemTime, UNIX_EPOCH},
};

use directories::ProjectDirs;

const MAX_LINES: usize = 1500;

struct LogStore {
    lines: VecDeque<(u64, String)>,
    next_seq: u64,
    file_path: Option<PathBuf>,
}

static STORE: OnceLock<Mutex<LogStore>> = OnceLock::new();

fn log_file_path() -> Option<PathBuf> {
    let dirs = ProjectDirs::from("io", "onetable", "oneTable")?;
    Some(dirs.config_dir().join("session.log"))
}

pub fn shared_log_file_path() -> Option<PathBuf> {
    let dirs = ProjectDirs::from("io", "onetable", "oneTable")?;
    Some(dirs.config_dir().join("peers_session.log"))
}

fn store() -> &'static Mutex<LogStore> {
    STORE.get_or_init(|| {
        Mutex::new(LogStore {
            lines: VecDeque::with_capacity(256),
            next_seq: 1,
            file_path: log_file_path(),
        })
    })
}

fn timestamp_hms() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let local = secs.wrapping_add(8 * 3600); // UTC+8 display convenience
    let h = (local / 3600) % 24;
    let m = (local / 60) % 60;
    let s = local % 60;
    format!("{h:02}:{m:02}:{s:02}")
}

/// Clears any previous session log file on startup and records the fresh boot line.
pub fn init_and_clear() {
    clear_all();
    info("app", format!("oneTable v{} 启动（已清理旧日志）", env!("CARGO_PKG_VERSION")));
}

/// Wipes both in-memory ring buffer and on-disk session log immediately.
pub fn clear_all() {
    if let Ok(mut g) = store().lock() {
        g.lines.clear();
        g.next_seq = 1;
        if let Some(ref p) = g.file_path {
            let _ = fs::remove_file(p);
        }
    }
    if let Some(p) = shared_log_file_path() {
        let _ = fs::remove_file(p);
    }
}

fn push(level: &str, scope: &str, msg: impl AsRef<str>) {
    let line = format!("[{}][{level}][{scope}] {}", timestamp_hms(), msg.as_ref());
    if let Ok(mut g) = store().lock() {
        if g.lines.len() >= MAX_LINES {
            g.lines.pop_front();
        }
        let seq = g.next_seq;
        g.next_seq += 1;
        g.lines.push_back((seq, line.clone()));
        if let Some(ref p) = g.file_path {
            if let Some(parent) = p.parent() {
                let _ = fs::create_dir_all(parent);
            }
            if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(p) {
                let _ = writeln!(f, "{line}");
            }
        }
    }
}

/// Returns `(new_cursor_seq, lines)` for all log entries with `seq > after_seq`,
/// capped to the latest `max_lines` entries so sync packets stay compact.
pub fn lines_since(after_seq: u64, max_lines: usize) -> (u64, Vec<(u64, String)>) {
    let Ok(g) = store().lock() else {
        return (after_seq, Vec::new());
    };
    let latest_seq = g.next_seq.saturating_sub(1);
    let mut matched: Vec<(u64, String)> = g
        .lines
        .iter()
        .filter(|(seq, _)| *seq > after_seq)
        .map(|(seq, line)| (*seq, line.clone()))
        .collect();
    if matched.len() > max_lines {
        let skip = matched.len() - max_lines;
        matched.drain(0..skip);
    }
    (latest_seq.max(after_seq), matched)
}

/// Returns the most recent `limit` local log lines for display in the Logs tab.
pub fn recent_lines(limit: usize) -> Vec<String> {
    let Ok(g) = store().lock() else {
        return Vec::new();
    };
    let len = g.lines.len();
    let skip = len.saturating_sub(limit);
    g.lines.iter().skip(skip).map(|(_, l)| l.clone()).collect()
}

/// Writes the combined multi-peer diagnostic log snapshot to `peers_session.log` on disk.
pub fn write_shared_snapshot(content: &str) {
    if let Some(p) = shared_log_file_path() {
        if let Some(parent) = p.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let _ = fs::write(p, content);
    }
}

pub fn info(scope: &str, msg: impl AsRef<str>) {
    push("INFO", scope, msg);
}

pub fn warn(scope: &str, msg: impl AsRef<str>) {
    push("WARN", scope, msg);
}

pub fn error(scope: &str, msg: impl AsRef<str>) {
    push("ERROR", scope, msg);
}

/// Returns `(error_warn_count, full_formatted_report)` for one-click extraction.
pub fn export_report(context_summary: &str) -> (usize, String) {
    let mut out = String::new();
    out.push_str(&format!("=== oneTable v{} 诊断日志 ===\n", env!("CARGO_PKG_VERSION")));
    if !context_summary.trim().is_empty() {
        out.push_str(context_summary.trim());
        out.push_str("\n\n");
    }

    let mut err_count = 0usize;
    let lines: Vec<String> = store()
        .lock()
        .map(|g| g.lines.iter().map(|(_, l)| l.clone()).collect())
        .unwrap_or_default();

    let mut errs = Vec::new();
    for l in &lines {
        if l.contains("[ERROR]") || l.contains("[WARN]") {
            err_count += 1;
            errs.push(l.as_str());
        }
    }

    out.push_str(&format!("--- 错误 / 警告（{} 条）---\n", errs.len()));
    if errs.is_empty() {
        out.push_str("（无错误或警告）\n");
    } else {
        for l in errs {
            out.push_str(l);
            out.push('\n');
        }
    }

    out.push_str(&format!("\n--- 最近事件（共 {} 条）---\n", lines.len()));
    for l in lines.iter().rev().take(120).rev() {
        out.push_str(l);
        out.push('\n');
    }
    (err_count, out)
}
