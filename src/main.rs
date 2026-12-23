#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod config;
mod direct;
mod kernel;
mod logger;
mod signal;
mod updater;
mod vlan;

use eframe::egui;

fn main() -> eframe::Result<()> {
    // Always clear previous session logs immediately on launch.
    logger::init_and_clear();

    let cfg = config::LocalConfig::load();
    let mut viewport = egui::ViewportBuilder::default()
        .with_title("oneTable")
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
        Box::new(|cc| Ok(Box::new(app::OneTableApp::new(cc)))),
    );

    // Always clear all logs immediately on exit.
    logger::clear_all();
    res
}
