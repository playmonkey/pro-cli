//! MultiTab Console - a small, secure tabbed terminal for Windows.
//!
//! Design goals:
//! * Each tab owns an isolated PTY + child shell.
//! * Per-tab colour themes.
//! * The last tab session is remembered and offered for restore on startup.
//! * No network access, no dynamic code loading, no execution of data read
//!   from disk. Shells are chosen from a compiled-in allow-list.

#![forbid(unsafe_code)]
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod app;
mod session;
mod terminal;
mod themes;

use eframe::egui;

fn main() -> eframe::Result {
    let native_options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("MultiTab Console")
            .with_inner_size([1100.0, 720.0])
            .with_min_inner_size([560.0, 360.0]),
        ..Default::default()
    };

    eframe::run_native(
        "MultiTab Console",
        native_options,
        Box::new(|cc| Ok(Box::new(app::App::new(cc)))),
    )
}
