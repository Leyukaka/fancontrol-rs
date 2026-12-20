//! Desktop UI for fancontrol-rs (egui + eframe).

#[macro_use]
extern crate rust_i18n;

i18n!("locales", fallback = "en");

mod activity;
mod app;
mod autostart;
mod cpu_panel;
mod curve_editor;
mod elevation;
mod gpu_panel;
mod graph;
mod i18n;
mod memory;
mod panel_metrics;
mod poll;
mod settings;
mod shaders;
mod theme;
mod tray;
mod update_check;
mod write_queue;

pub use app::{BackendStatus, UiOptions};

use std::fmt;

pub fn run(options: UiOptions) -> Result<(), UiError> {
    app::run_native(options)
}

#[derive(Debug)]
pub enum UiError {
    Eframe(String),
}

impl fmt::Display for UiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            UiError::Eframe(s) => write!(f, "{s}"),
        }
    }
}

impl std::error::Error for UiError {}
