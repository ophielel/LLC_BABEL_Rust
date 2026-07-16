#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod controller;

fn main() -> eframe::Result {
    let args = std::env::args().skip(1).collect::<Vec<_>>();
    if llc_babel_windows::elevation::is_helper_invocation(&args) {
        std::process::exit(llc_babel_windows::elevation::helper_exit_code(&args));
    }

    let options = eframe::NativeOptions {
        viewport: eframe::egui::ViewportBuilder::default()
            .with_inner_size([760.0, 600.0])
            .with_min_inner_size([620.0, 480.0]),
        ..Default::default()
    };
    eframe::run_native(
        "LLC BABEL - 边狱公司加速",
        options,
        Box::new(|creation| {
            app::LlcBabelApp::new(creation)
                .map(|app| Box::new(app) as Box<dyn eframe::App>)
                .map_err(|error| Box::new(error) as Box<dyn std::error::Error + Send + Sync>)
        }),
    )
}
