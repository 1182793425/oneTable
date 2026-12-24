//! Lightweight self-updater backed by GitHub Releases API using built-in Windows `curl.exe`
//! and `cmd.exe` (zero extra crates).

use std::{
    process::Command,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver},
        Arc,
    },
    thread,
    time::Duration,
};

#[cfg(windows)]
use std::os::windows::process::CommandExt;

use eframe::egui;
use serde::Deserialize;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

pub const GITHUB_REPO: &str = "1182793425/oneTable";
pub const VERSION_URL: &str =
    "https://api.github.com/repos/1182793425/oneTable/releases/latest";
pub const DEFAULT_DOWNLOAD_URL: &str =
    "https://github.com/1182793425/oneTable/releases/latest/download/onetable.exe";
pub const LOCAL_VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(Debug, Clone)]
pub struct RemoteVersionInfo {
    pub version: String,
    pub notes: String,
    pub download_url: String,
}

#[derive(Debug, Deserialize)]
struct GitHubRelease {
    tag_name: String,
    #[serde(default)]
    body: String,
    #[serde(default)]
    assets: Vec<GitHubAsset>,
}

#[derive(Debug, Deserialize)]
struct GitHubAsset {
    name: String,
    browser_download_url: String,
}

#[derive(Debug, Clone)]
pub enum UpdateEvent {
    UpToDate,
    Available(RemoteVersionInfo),
    Downloading,
    Cancelled,
    ReadyToRestart,
    Error(String),
}

pub struct UpdateHandle {
    pub rx: Receiver<UpdateEvent>,
    cancel_flag: Arc<AtomicBool>,
}

impl UpdateHandle {
    pub fn cancel(&self) {
        self.cancel_flag.store(true, Ordering::SeqCst);
    }
}

fn hidden_cmd(program: &str) -> Command {
    let mut cmd = Command::new(program);
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);
    cmd
}

/// Parses a semver-like tag (`v0.2.1`, `0.2.1`, `v1.0.0-rc.1`) into `(major, minor, patch)`.
fn parse_semver(raw: &str) -> Option<(u64, u64, u64)> {
    let s = raw.trim().trim_start_matches(['v', 'V']);
    let core = s.split(['-', '+']).next()?;
    let mut parts = core.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next().unwrap_or("0").parse().ok()?;
    let patch = parts.next().unwrap_or("0").parse().ok()?;
    Some((major, minor, patch))
}

fn is_newer_version(remote: &str, local: &str) -> bool {
    match (parse_semver(remote), parse_semver(local)) {
        (Some(r), Some(l)) => r > l,
        _ => remote.trim().trim_start_matches(['v', 'V'])
            != local.trim().trim_start_matches(['v', 'V']),
    }
}

fn parse_github_release(json: &[u8]) -> Result<RemoteVersionInfo, String> {
    let rel: GitHubRelease =
        serde_json::from_slice(json).map_err(|_| "GitHub Release 响应格式无效".to_string())?;

    let asset = rel
        .assets
        .iter()
        .find(|a| a.name.eq_ignore_ascii_case("onetable.exe"))
        .or_else(|| {
            rel.assets
                .iter()
                .find(|a| a.name.to_ascii_lowercase().ends_with(".exe"))
        });

    let Some(asset) = asset else {
        return Err("最新 GitHub Release 未包含 exe 安装包".to_string());
    };

    let version = rel.tag_name.trim().trim_start_matches(['v', 'V']).to_string();
    Ok(RemoteVersionInfo {
        version,
        notes: rel.body.trim().to_string(),
        download_url: asset.browser_download_url.clone(),
    })
}

pub fn check_update(ctx: egui::Context) -> UpdateHandle {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let out = hidden_cmd("curl.exe")
            .args([
                "-fsSL",
                "--max-time",
                "12",
                "-H",
                "Accept: application/vnd.github+json",
                "-H",
                "User-Agent: oneTable-updater",
                VERSION_URL,
            ])
            .output();

        match out {
            Ok(o) if o.status.success() => match parse_github_release(&o.stdout) {
                Ok(info) => {
                    if is_newer_version(&info.version, LOCAL_VERSION) {
                        let _ = tx.send(UpdateEvent::Available(info));
                    } else {
                        let _ = tx.send(UpdateEvent::UpToDate);
                    }
                }
                Err(msg) => {
                    let _ = tx.send(UpdateEvent::Error(msg));
                }
            },
            Ok(o) => {
                let msg = String::from_utf8_lossy(&o.stderr);
                let brief = msg.lines().next().unwrap_or("GitHub 无响应").trim();
                let friendly = if brief.contains("404") {
                    format!("仓库 {GITHUB_REPO} 暂无 GitHub Release 版本")
                } else {
                    format!("检查更新失败：{brief}")
                };
                let _ = tx.send(UpdateEvent::Error(friendly));
            }
            Err(_) => {
                let _ = tx.send(UpdateEvent::Error("无法调用 curl.exe 检查更新".to_string()));
            }
        }
        ctx.request_repaint();
    });

    UpdateHandle {
        rx,
        cancel_flag: Arc::new(AtomicBool::new(false)),
    }
}

pub fn download_and_install(url: String, ctx: egui::Context) -> UpdateHandle {
    let (tx, rx) = mpsc::channel();
    let cancel_flag = Arc::new(AtomicBool::new(false));
    let cancel_bg = Arc::clone(&cancel_flag);
    thread::spawn(move || {
        let _ = tx.send(UpdateEvent::Downloading);
        ctx.request_repaint();

        let Ok(cur_exe) = std::env::current_exe() else {
            let _ = tx.send(UpdateEvent::Error("无法定位当前程序路径".to_string()));
            ctx.request_repaint();
            return;
        };
        let Some(parent) = cur_exe.parent() else {
            let _ = tx.send(UpdateEvent::Error("无法定位程序目录".to_string()));
            ctx.request_repaint();
            return;
        };
        let tmp_exe = parent.join("onetable.new.exe");
        let target_url = if url.trim().is_empty() {
            DEFAULT_DOWNLOAD_URL
        } else {
            url.trim()
        };

        let mut child = match hidden_cmd("curl.exe")
            .args([
                "-fSL",
                "--max-time",
                "180",
                "-H",
                "User-Agent: oneTable-updater",
                "-o",
                &tmp_exe.to_string_lossy(),
                target_url,
            ])
            .spawn()
        {
            Ok(c) => c,
            Err(_) => {
                let _ = tx.send(UpdateEvent::Error("无法启动 curl.exe 下载更新".to_string()));
                ctx.request_repaint();
                return;
            }
        };

        let status = loop {
            if cancel_bg.load(Ordering::SeqCst) {
                let _ = child.kill();
                let _ = child.wait();
                let _ = std::fs::remove_file(&tmp_exe);
                let _ = tx.send(UpdateEvent::Cancelled);
                ctx.request_repaint();
                return;
            }
            match child.try_wait() {
                Ok(Some(st)) => break Ok(st),
                Ok(None) => thread::sleep(Duration::from_millis(80)),
                Err(e) => break Err(e),
            }
        };

        match status {
            Ok(st) if st.success() && tmp_exe.exists() => {
                let bat_path = parent.join("onetable_update.bat");
                let cur_s = cur_exe.to_string_lossy();
                let tmp_s = tmp_exe.to_string_lossy();
                let bat = format!(
                    "@echo off\r\n\
                     timeout /t 1 /nobreak >nul\r\n\
                     :retry\r\n\
                     move /Y \"{tmp_s}\" \"{cur_s}\" >nul 2>&1\r\n\
                     if errorlevel 1 (\r\n\
                       timeout /t 1 /nobreak >nul\r\n\
                       goto retry\r\n\
                     )\r\n\
                     start \"\" \"{cur_s}\"\r\n\
                     del \"%~f0\"\r\n"
                );
                if std::fs::write(&bat_path, bat).is_ok() {
                    let _ = hidden_cmd("cmd.exe")
                        .args(["/C", &bat_path.to_string_lossy()])
                        .spawn();
                    let _ = tx.send(UpdateEvent::ReadyToRestart);
                } else {
                    let _ = tx.send(UpdateEvent::Error("无法写入更新脚本".to_string()));
                }
            }
            _ => {
                let _ = std::fs::remove_file(&tmp_exe);
                let _ = tx.send(UpdateEvent::Error("下载更新失败，请稍后重试".to_string()));
            }
        }
        ctx.request_repaint();
    });

    UpdateHandle { rx, cancel_flag }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compares_semver_tags() {
        assert!(is_newer_version("v0.2.1", "0.2.0"));
        assert!(is_newer_version("1.0.0", "0.9.9"));
        assert!(!is_newer_version("v0.2.0", "0.2.0"));
        assert!(!is_newer_version("0.1.9", "0.2.0"));
        assert!(is_newer_version("v0.3.0-rc.1", "0.2.9"));
    }

    #[test]
    fn parses_github_release_with_exe_asset() {
        let sample = br#"{
            "tag_name": "v0.2.1",
            "body": "Fix VLAN firewall rule",
            "assets": [
                {
                    "name": "checksums.txt",
                    "browser_download_url": "https://example.com/checksums.txt"
                },
                {
                    "name": "onetable.exe",
                    "browser_download_url": "https://github.com/1182793425/oneTable/releases/download/v0.2.1/onetable.exe"
                }
            ]
        }"#;
        let info = parse_github_release(sample).expect("should parse");
        assert_eq!(info.version, "0.2.1");
        assert_eq!(info.notes, "Fix VLAN firewall rule");
        assert_eq!(
            info.download_url,
            "https://github.com/1182793425/oneTable/releases/download/v0.2.1/onetable.exe"
        );
    }

    #[test]
    fn rejects_release_without_exe_asset() {
        let sample = br#"{
            "tag_name": "v0.2.1",
            "body": "Source only",
            "assets": []
        }"#;
        assert!(parse_github_release(sample).is_err());
    }
}
