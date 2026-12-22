#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod api;
mod app;
mod config;
mod models;

use eframe::egui;

fn main() -> eframe::Result<()> {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("oneTable")
            .with_inner_size([340.0, 270.0])
            .with_min_inner_size([300.0, 240.0]),
        ..Default::default()
    };

    eframe::run_native(
        "oneTable",
        options,
        Box::new(|cc| Ok(Box::new(app::OneTableApp::new(cc)))),
    )
}
