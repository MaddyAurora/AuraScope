#![cfg_attr(not(test), windows_subsystem = "windows")]

mod app;
mod frame;
mod graph;
mod net;
mod services;
mod startup;
mod sys;
mod tray;

fn main() -> Result<(), slint::PlatformError> {
    app::run()
}
