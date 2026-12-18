//! 启动序（design.md §5 main.rs）：
//! 系统目录解析（config_dir/home_dir，失败即消息框报错退出——绝不回退
//! cwd 猜测）→ logger → 单实例 mutex → 加载 store（首启则导入）→ 写盘
//! 能力探测（probe_write_capability 写入 AppState，仅提示面）→ tokio
//! runtime（MCP supervisor + remote 刷新循环）→ eframe（AppCreator 内
//! 创建托盘）。
//! 初始化失败给明确报错：目录解析步早于 logger 初始化，该失败路径仅
//! 消息框可见；其余初始化失败路径消息框 + 日志。

// 发布构建静默：windows 子系统托盘驻留无控制台黑窗（design.md §3 决策行）；
// debug 保留控制台（panic 回显直显，形态零变化）
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod apply;
mod hosts;
mod mcp;
mod remote;
mod resolve;
mod state;
mod store;
#[cfg(test)]
mod testutil;
mod theme;
mod tray;
mod ui;
mod win;

use crate::state::App;
use anyhow::{Context, Result};
use log::info;
use std::io::Write;
use std::sync::Mutex;

fn main() {
    if let Err(e) = run() {
        // eframe 退出错误不算致命（窗口正常关闭返回 Err 部分 variant）
        log::error!("fatal: {e:#}");
        win::message_box_error(&format!("启动失败：{e:#}"));
        std::process::exit(1);
    }
}

fn run() -> Result<()> {
    // 系统目录解析（启动序第一步，先于 init_logger：init_logger → logs_dir
    // → config_dir 依赖解析结果）。失败时 logger 尚未初始化，log::error 是
    // no-op，报错可见性全靠 main 的消息框——绝不回退 cwd 猜测
    store::resolve_config_dir()?;
    store::resolve_home_dir()?;

    init_logger();

    info!("rust-switchhosts {} 启动", env!("CARGO_PKG_VERSION"));

    // 静默 GUI 子系统下 stderr 无处挂载——panic 落文件日志（唯一痕迹
    // 通道）后转调默认 hook 保语义（其内部忽略 stderr 写错误，无二次 panic）
    #[cfg(not(debug_assertions))]
    {
        let prev = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            log::error!("panic: {info}");
            prev(info);
        }));
    }

    // 单实例（重复实例已弹框提示）
    if !win::acquire_single_instance() {
        return Ok(());
    }

    // 配置加载 + 首启导入（返回需立即刷新的 remote 条目 + 首启加载结果）
    let (config, needs_refresh, startup) = store::load_or_import()?;

    // tokio runtime：MCP server 与 remote 刷新的后台执行环境
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("构建 tokio runtime 失败")?;
    let handle = rt.handle().clone();
    let client = remote::new_client();
    let (settings_tx, settings_rx) = tokio::sync::watch::channel(config.settings.clone());
    let app = App::new(config, handle, settings_tx, client);
    // 写盘能力启动探测（提示面专用，不裁决写路径；微秒级 IO 同步调用，
    // 20-api §1.2）：结果写入 AppState 供状态栏/设置弹窗消费，实际路径由
    // apply 后回填自愈
    {
        let capability = apply::probe_write_capability();
        if let Some(c) = &capability {
            info!("写盘能力探测: {c:?}");
        }
        app.write_state().write_capability = capability;
    }
    // 首启导入反馈线穿（r5b-plan §4）：run_native 之前写（单线程 happens-before，
    // UiApp 在 AppCreator 回调才读）；Loaded 无横幅不写入
    if !matches!(startup, store::StartupLoad::Loaded) {
        app.write_state().startup_notice = Some(startup);
    }

    // MCP supervisor（settings 驱动启停与端口热重启；内部自行 spawn）
    mcp::spawn_supervisor(app.clone(), settings_rx.clone());

    // remote 定时刷新循环
    app.tokio.spawn(remote::spawn_refresh_loop(app.clone()));

    // 首启导入后无缓存正文的 remote 条目立即刷新（design.md §7.2.3）
    if !needs_refresh.is_empty() {
        info!("首轮立即刷新 {} 个无缓存 remote 条目", needs_refresh.len());
        for id in needs_refresh {
            let a = app.clone();
            let h = a.tokio.clone();
            h.spawn(async move {
                if let Err(e) = remote::refresh_entry_and_apply(
                    &a,
                    &a.client,
                    &id,
                    crate::apply::ConflictPolicy::Ask,
                )
                .await
                {
                    log::warn!("首轮刷新条目 {id} 失败: {e}");
                }
            });
        }
    }

    // 自启期望状态调和（settings.autostart 为唯一真源，防 schtasks 被外部删掉）
    {
        let app2 = app.clone();
        let h = app2.tokio.clone();
        h.spawn(async move {
            state::reconcile_autostart(&app2).await;
        });
    }

    // 全局热键（feature-pack-v0.2.md §2.3）：初始注册 + watch 消费开关变化。
    // 注册失败写 hotkey_error（状态栏可见），不中断启动
    let hotkey_flag = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let hotkey_state =
        std::sync::Arc::new(std::sync::Mutex::new(Option::<win::HotkeyHandle>::None));
    {
        let flag = hotkey_flag.clone();
        let hotkey_state = hotkey_state.clone();
        let app2 = app.clone();
        let mut rx = settings_rx.clone();
        let h = app2.tokio.clone();
        h.spawn(async move {
            // 初始按 settings 注册
            let mut current_enabled = {
                let st = app2.read_state();
                st.settings.hotkey_enabled
            };
            if current_enabled {
                match win::spawn_hotkey_thread(app2.waker.clone(), flag.clone()) {
                    Ok(h) => *hotkey_state.lock().unwrap() = Some(h),
                    Err(e) => {
                        app2.write_state().hotkey_error = Some(e);
                        app2.waker.wake();
                    }
                }
            }
            // watch 变化 → 停止/重启
            while rx.changed().await.is_ok() {
                let enabled = rx.borrow().hotkey_enabled;
                if enabled == current_enabled {
                    continue;
                }
                current_enabled = enabled;
                let existing = hotkey_state.lock().unwrap().take();
                if let Some(h) = existing {
                    h.stop();
                }
                if enabled {
                    match win::spawn_hotkey_thread(app2.waker.clone(), flag.clone()) {
                        Ok(h) => {
                            app2.write_state().hotkey_error = None;
                            *hotkey_state.lock().unwrap() = Some(h);
                        }
                        Err(e) => {
                            app2.write_state().hotkey_error = Some(e);
                        }
                    }
                } else {
                    app2.write_state().hotkey_error = None;
                }
                app2.waker.wake();
            }
        });
    }

    // eframe 主窗口 + 托盘（Tray 在 AppCreator 内、主线程创建）
    let native = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("rust-switchhosts")
            .with_inner_size([1080.0, 720.0]) // ui-style.md §8.1
            // 最小尺寸下限（R3 P2#9）：左列 300 + 编辑区最小可读宽；矮窗会裁掉
            // 设置弹窗底部卡片
            .with_min_inner_size([760.0, 560.0])
            .with_decorations(false), // 自绘无边框标题栏（ui-style.md §8.3，用户拍板）
        ..Default::default()
    };
    let app_for_ui = app.clone();
    let flag_for_ui = hotkey_flag.clone();
    eframe::run_native(
        "rust-switchhosts",
        native,
        Box::new(move |cc| {
            app_for_ui.waker.set(cc.egui_ctx.clone());
            // DWM 显式圆角（ui-style.md §1/§8.3、design.md §3「窗口圆角」行）：
            // 窗口在闭包前已建成（CreationContext 实现 HasWindowHandle），
            // 此处一次性调用；失败 warn 后降级直角，不阻断启动
            use raw_window_handle::{HasWindowHandle, RawWindowHandle};
            if let Ok(handle) = cc.window_handle()
                && let RawWindowHandle::Win32(win) = handle.as_raw()
            {
                // rwh 0.6 的 hwnd = NonZeroIsize；windows-sys 0.59 的 HWND =
                // *mut c_void——isize 裸转（句柄值语义不变）
                win::apply_rounded_corners(win.hwnd.get() as *mut core::ffi::c_void);
            }
            // 系统 Segoe/MDL2 字体链安装（ui-style.md §8.1，setup 阶段避免首帧
            // 闪烁）；字体职责归启动序而非 UiApp——快照测试宿主不装系统字体
            // 保持确定性（AGENTS.md §6.1）。库版装链 + Inter 兜底字节经
            // FontFallback 传入（theme.rs 只留字节常量）
            egui_fluent2::install_fonts(
                &cc.egui_ctx,
                &egui_fluent2::FontFallback {
                    regular: Some(crate::theme::INTER_REGULAR),
                    bold: Some(crate::theme::INTER_SEMIBOLD),
                },
            );
            match ui::UiApp::new(app_for_ui, flag_for_ui, &cc.egui_ctx) {
                Ok(u) => Ok(Box::new(u) as Box<dyn eframe::App>),
                Err(e) => Err(format!("初始化托盘/界面失败: {e:#}").into()),
            }
        }),
    )
    .map_err(|e| anyhow::anyhow!("eframe 异常退出: {e}"))?;

    // run_native 返回 = 主窗口事件循环结束（仅调试构建无托盘退出路径时可能发生）
    info!("主事件循环结束，进程退出");
    Ok(())
}

/// 日志文件 sink：持锁写、锁损坏时静默丢弃（env_logger Pipe 目标）
struct LogSink(Mutex<std::fs::File>);

impl Write for LogSink {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        match self.0.lock() {
            Ok(mut f) => f.write(buf),
            Err(_) => Ok(buf.len()),
        }
    }
    fn flush(&mut self) -> std::io::Result<()> {
        match self.0.lock() {
            Ok(mut f) => f.flush(),
            Err(_) => Ok(()),
        }
    }
}

/// 日志：文件（%APPDATA%\rust-switchhosts\logs，启动时超过 2MB 轮转为 .old）。
/// RUST_LOG 可覆盖级别。
fn init_logger() {
    let log_dir = store::logs_dir();
    let log_file = log_dir.join("rust-switchhosts.log");
    let file = std::fs::create_dir_all(&log_dir).ok().and_then(|_| {
        // 简单轮转：超过 2MB → 移为 .old，开新文件
        if let Ok(meta) = std::fs::metadata(&log_file) {
            if meta.len() > 2 * 1024 * 1024 {
                let _ = std::fs::rename(&log_file, log_dir.join("rust-switchhosts.log.old"));
            }
        }
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&log_file)
            .ok()
    });

    let mut builder = env_logger::Builder::new();
    builder.format(|buf, record| {
        let time = chrono::Local::now().format("%Y-%m-%d %H:%M:%S");
        writeln!(buf, "[{time}] [{:5}] {}", record.level(), record.args())
    });
    match std::env::var("RUST_LOG") {
        Ok(spec) if !spec.is_empty() => builder.parse_filters(&spec),
        _ => builder.filter_level(log::LevelFilter::Info),
    };
    match file {
        Some(f) => builder.target(env_logger::Target::Pipe(Box::new(LogSink(Mutex::new(f))))),
        None => builder.target(env_logger::Target::Stderr),
    };
    let _ = builder.try_init();
}
