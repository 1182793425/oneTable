#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod config;
mod direct;
mod kernel;
mod local_speed;
mod logger;
mod signal;
mod updater;

use eframe::egui;

fn main() -> eframe::Result<()> {
    // Always clear previous session logs immediately on launch.
    logger::init_and_clear();

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("oneTable")
            .with_inner_size([400.0, 390.0])
            .with_min_inner_size([380.0, 360.0]),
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
