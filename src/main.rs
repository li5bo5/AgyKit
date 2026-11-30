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

    // 极速零 GUI 分支：供 Antigravity PreInvocation Hook 调用，不初始化窗口或单实例锁
    if raw_args
        .iter()
        .any(|arg| arg == modules::agy_command::HOOK_ACCOUNT_ARG)
    {
        let code = modules::agy_command::run_hook_account_cli();
        std::process::exit(code);
    }

    ui::controller::run_desktop_app(raw_args);
}
