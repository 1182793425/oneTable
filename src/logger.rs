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
    lines: VecDeque<String>,
    file_path: Option<PathBuf>,
}

static STORE: OnceLock<Mutex<LogStore>> = OnceLock::new();

fn log_file_path() -> Option<PathBuf> {
    let dirs = ProjectDirs::from("io", "onetable", "oneTable")?;
    Some(dirs.config_dir().join("session.log"))
}

fn store() -> &'static Mutex<LogStore> {
    STORE.get_or_init(|| {
        Mutex::new(LogStore {
            lines: VecDeque::with_capacity(256),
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
        if let Some(ref p) = g.file_path {
            let _ = fs::remove_file(p);
        }
    }
}

fn push(level: &str, scope: &str, msg: impl AsRef<str>) {
    let line = format!("[{}][{level}][{scope}] {}", timestamp_hms(), msg.as_ref());
    if let Ok(mut g) = store().lock() {
        if g.lines.len() >= MAX_LINES {
            g.lines.pop_front();
        }
        g.lines.push_back(line.clone());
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
        .map(|g| g.lines.iter().cloned().collect())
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
