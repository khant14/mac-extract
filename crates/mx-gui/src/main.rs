//! MacExtract.app — native archive browser and compressor for macOS.

mod app;
mod icons;
mod macos;
mod prompt;
mod shot;
mod style;
mod util;
mod widgets;

use std::path::PathBuf;

use eframe::egui;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    // Paths given on the command line (Finder launches deliver them as open events).
    let args = std::env::args_os()
        .skip(1)
        .map(PathBuf::from)
        .filter(|p| !p.to_string_lossy().starts_with("-psn_"));
    macos::queue_paths(args);

    // Build the event loop ourselves so the open-documents handler can be added
    // to winit's app delegate before launch-time documents arrive.
    let event_loop = winit::event_loop::EventLoop::<eframe::UserEvent>::with_user_event().build()?;
    macos::install_open_handler();

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("MacExtract")
            .with_app_id("io.github.khant14.MacExtract")
            .with_inner_size([980.0, 640.0])
            .with_min_inner_size([640.0, 380.0])
            .with_drag_and_drop(true)
            // Unified title bar: our toolbar draws under a transparent native title bar.
            .with_fullsize_content_view(true)
            .with_titlebar_shown(false),
        ..Default::default()
    };
    let mut app = eframe::create_native(
        "MacExtract",
        options,
        Box::new(|cc| Ok(Box::new(app::App::new(cc)))),
        &event_loop,
    );
    event_loop.run_app(&mut app)?;
    Ok(())
}
