#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod config;
mod direct;
mod instance;
mod kernel;
mod logger;
mod notify;
mod remote;
mod signal;
mod tray;
mod updater;
mod vlan;
mod voice;

use eframe::egui;

fn main() -> eframe::Result<()> {
    let cfg = config::LocalConfig::load();

    // Enforce single instance unless the user explicitly enabled multi-instance in Settings.
    let instance_guard = if cfg.allow_multi_instance {
        None
    } else {
        match instance::SingleInstanceGuard::acquire() {
            Some(g) => Some(g),
            None => return Ok(()),
        }
    };

    // Always clear previous session logs immediately on launch.
    logger::init_and_clear();

    let (icon_rgba, icon_w, icon_h) = tray::app_icon_rgba();
    let mut viewport = egui::ViewportBuilder::default()
        .with_title("oneTable")
        .with_icon(egui::IconData {
            rgba: icon_rgba,
            width: icon_w,
            height: icon_h,
        })
        .with_inner_size([380.0, 290.0])
        .with_min_inner_size([360.0, 270.0]);
    if let Some([x, y]) = cfg.window_pos {
        if x > -2000.0 && y > -1000.0 && x < 10000.0 && y < 6000.0 {
            viewport = viewport.with_position([x, y]);
        }
    }

    let options = eframe::NativeOptions {
        viewport,
        centered: cfg.window_pos.is_none(),
        ..Default::default()
    };

    let res = eframe::run_native(
        "oneTable",
        options,
        Box::new(move |cc| Ok(Box::new(app::OneTableApp::new(cc, instance_guard)))),
    );

    // Always clear all logs immediately on exit.
    logger::clear_all();
    res
}
