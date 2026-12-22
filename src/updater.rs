//! Lightweight self-updater using built-in Windows `curl.exe` and `cmd.exe` (zero extra crates).

use std::{
    process::Command,
    sync::mpsc::{self, Receiver},
    thread,
};

#[cfg(windows)]
use std::os::windows::process::CommandExt;

use eframe::egui;
use serde::Deserialize;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

pub const VERSION_URL: &str = "https://121.36.250.174:8080/dl/version.json";
pub const DEFAULT_DOWNLOAD_URL: &str = "https://121.36.250.174:8080/dl/onetable.exe";
pub const LOCAL_VERSION: &str = env!("CARGO_PKG_VERSION");

pub fn local_build_ts() -> u64 {
    env!("ONETABLE_BUILD_TS").parse().unwrap_or(0)
}

#[derive(Debug, Clone, Deserialize)]
pub struct RemoteVersionInfo {
    pub version: String,
    #[serde(default)]
    pub build_ts: u64,
    #[serde(default)]
    pub notes: String,
    #[serde(default)]
    pub download_url: String,
}

#[derive(Debug, Clone)]
pub enum UpdateEvent {
    UpToDate,
    Available(RemoteVersionInfo),
    Downloading,
    ReadyToRestart,
    Error(String),
}

pub struct UpdateHandle {
    pub rx: Receiver<UpdateEvent>,
}

fn hidden_cmd(program: &str) -> Command {
    let mut cmd = Command::new(program);
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);
    cmd
}

pub fn check_update(ctx: egui::Context) -> UpdateHandle {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let out = hidden_cmd("curl.exe")
            .args(["-fsSL", "-k", "--max-time", "8", VERSION_URL])
            .output();

        match out {
            Ok(o) if o.status.success() => match serde_json::from_slice::<RemoteVersionInfo>(&o.stdout) {
                Ok(info) => {
                    let local_ts = local_build_ts();
                    let is_newer = info.build_ts > local_ts
                        || (info.build_ts == 0 && info.version != LOCAL_VERSION);
                    if is_newer {
                        let _ = tx.send(UpdateEvent::Available(info));
                    } else {
                        let _ = tx.send(UpdateEvent::UpToDate);
                    }
                }
                Err(_) => {
                    let _ = tx.send(UpdateEvent::Error("更新信息格式无效".to_string()));
                }
            },
            Ok(o) => {
                let msg = String::from_utf8_lossy(&o.stderr);
                let brief = msg.lines().next().unwrap_or("服务器无响应").trim();
                let _ = tx.send(UpdateEvent::Error(format!("检查失败：{brief}")));
            }
            Err(_) => {
                let _ = tx.send(UpdateEvent::Error("无法调用 curl.exe 检查更新".to_string()));
            }
        }
        ctx.request_repaint();
    });

    UpdateHandle { rx }
}

pub fn download_and_install(url: String, ctx: egui::Context) -> UpdateHandle {
    let (tx, rx) = mpsc::channel();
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

        let out = hidden_cmd("curl.exe")
            .args([
                "-fSL",
                "-k",
                "--max-time",
                "120",
                "-o",
                &tmp_exe.to_string_lossy(),
                target_url,
            ])
            .output();

        match out {
            Ok(o) if o.status.success() && tmp_exe.exists() => {
                // Spawn a tiny detached helper that waits for this process to exit, swaps, and relaunches.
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
                let _ = tx.send(UpdateEvent::Error("下载更新失败，请稍后重试".to_string()));
            }
        }
        ctx.request_repaint();
    });

    UpdateHandle { rx }
}
