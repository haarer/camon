//! camon library: config, ONVIF client, video capture, and the egui app.
pub mod app;
pub mod config;
pub mod onvif;
pub mod video;

use eframe::egui;

pub fn run() -> Result<(), eframe::Error> {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1100.0, 680.0])
            .with_min_inner_size([640.0, 400.0])
            .with_title("camon"),
        renderer: eframe::Renderer::Glow,
        ..Default::default()
    };
    eframe::run_native(
        "camon",
        options,
        Box::new(|cc| Ok(Box::new(app::CamonApp::new(cc)))),
    )
}
