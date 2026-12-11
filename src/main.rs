#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod error;
mod events;
mod models;
mod modules;
mod platform;
mod service;
mod ui;
mod utils;

fn main() {
    let raw_args: Vec<String> = std::env::args().collect();
    ui::controller::run_desktop_app(raw_args);
}
