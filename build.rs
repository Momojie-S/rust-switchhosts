fn main() {
    // 提权 manifest：默认构建要求管理员权限（启动弹一次 UAC）。
    // 开发调试：cargo build --no-default-features 不嵌入。
    #[cfg(feature = "elevated")]
    {
        use embed_manifest::manifest::ExecutionLevel;
        embed_manifest::embed_manifest(
            embed_manifest::new_manifest("rust-switchhosts")
                .requested_execution_level(ExecutionLevel::RequireAdministrator),
        )
        .expect("嵌入提权 manifest 失败");
    }

    // exe 图标资源（文件管理器/任务栏展示用；托盘图标在运行时由 tray.rs 的 icon_rgba() 纯算术绘制）
    embed_resource::compile("assets/app.rc", embed_resource::NONE);

    println!("cargo:rerun-if-changed=assets/app.rc");
    println!("cargo:rerun-if-changed=assets/icon.ico");
}
