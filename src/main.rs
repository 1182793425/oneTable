#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod config;

use eframe::egui;

fn main() -> eframe::Result<()> {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("oneTable")
            .with_inner_size([320.0, 290.0])
            .with_min_inner_size([280.0, 250.0]),
        ..Default::default()
    };

    eframe::run_native(
        "oneTable",
        options,
        Box::new(|cc| Ok(Box::new(app::OneTableApp::new(cc)))),
    )
}
