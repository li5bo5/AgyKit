use std::path::Path;

fn emit_rerun_recursive(dir: &Path) {
    println!("cargo:rerun-if-changed={}", dir.display());
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                emit_rerun_recursive(&path);
            } else {
                println!("cargo:rerun-if-changed={}", path.display());
            }
        }
    }
}

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    emit_rerun_recursive(Path::new("ui"));
    emit_rerun_recursive(Path::new("assets"));

    // 使用支持动态明暗色切换的 fluent 样式，配合 Palette.color-scheme 同步日/夜主题
    let config = slint_build::CompilerConfiguration::new().with_style("fluent".into());
    slint_build::compile_with_config("ui/app_window.slint", config)
        .expect("编译 Slint 界面文件失败");

    #[cfg(target_os = "windows")]
    {
        let mut res = winresource::WindowsResource::new();
        res.set_icon_with_id("assets/icon.ico", "1");
        res.set("ProductName", "AgyKit");
        res.set("FileDescription", "AgyKit - Antigravity 账号管理与顶栏状态助手");
        res.compile().expect("嵌入 Windows 图标资源失败");
    }
}
