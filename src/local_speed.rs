//! Local baseline Internet speedtest using built-in Windows `curl.exe` (zero extra crates).
//! Measures raw Download & Upload Mbps against Cloudflare's public speed endpoint.

use std::{
    process::Command,
    sync::mpsc::{self, Receiver},
    thread,
};

#[cfg(windows)]
use std::os::windows::process::CommandExt;

use eframe::egui;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

const DOWN_URL: &str = "https://speed.cloudflare.com/__down?bytes=20000000";
const UP_URL: &str = "https://speed.cloudflare.com/__up";
const UP_BYTES: usize = 8 * 1024 * 1024; // 8 MB upload payload

#[derive(Debug, Clone)]
pub struct LocalSpeedResult {
    pub down_mbps: f32,
    pub up_mbps: f32,
}

fn hidden_cmd(program: &str) -> Command {
    let mut cmd = Command::new(program);
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);
    cmd
}

/// Parses `curl.exe -w "%{speed_download}"` (bytes/sec) into Mbps.
fn parse_curl_mbps(stdout: &[u8]) -> Option<f32> {
    let s = String::from_utf8_lossy(stdout).trim().to_string();
    let bytes_per_sec: f64 = s.parse().ok()?;
    if bytes_per_sec <= 0.0 {
        return None;
    }
    Some(((bytes_per_sec * 8.0) / 1_000_000.0) as f32)
}

pub fn run_local_speedtest(ctx: egui::Context) -> Receiver<Result<LocalSpeedResult, String>> {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        // 1. Download test (20 MB)
        let down_out = hidden_cmd("curl.exe")
            .args([
                "-sS",
                "-L",
                "--max-time",
                "12",
                "-o",
                "NUL",
                "-w",
                "%{speed_download}",
                DOWN_URL,
            ])
            .output();

        let down_mbps = match down_out {
            Ok(o) if o.status.success() => parse_curl_mbps(&o.stdout).unwrap_or(0.0),
            _ => {
                let _ = tx.send(Err("本地下行测速失败，请检查网络".to_string()));
                ctx.request_repaint();
                return;
            }
        };

        // 2. Upload test (8 MB temp file)
        let tmp = std::env::temp_dir().join("onetable_up_probe.bin");
        let _ = std::fs::write(&tmp, vec![0x5Au8; UP_BYTES]);
        let up_out = hidden_cmd("curl.exe")
            .args([
                "-sS",
                "-L",
                "--max-time",
                "15",
                "-o",
                "NUL",
                "-X",
                "POST",
                "--data-binary",
                &format!("@{}", tmp.to_string_lossy()),
                "-w",
                "%{speed_upload}",
                UP_URL,
            ])
            .output();
        let _ = std::fs::remove_file(&tmp);

        let up_mbps = match up_out {
            Ok(o) if o.status.success() => parse_curl_mbps(&o.stdout).unwrap_or(0.0),
            _ => 0.0,
        };

        let _ = tx.send(Ok(LocalSpeedResult {
            down_mbps,
            up_mbps,
        }));
        ctx.request_repaint();
    });
    rx
}
