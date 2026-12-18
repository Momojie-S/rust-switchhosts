//! Windows 杂项：单实例 mutex、UAC 状态检查、schtasks 开机自启（design.md §5 win.rs）。

use anyhow::{Context, Result, anyhow};
use log::info;
use std::os::windows::process::CommandExt;
use std::process::Command;

/// `CREATE_NO_WINDOW`：控制台子进程静默执行
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const AUTOSTART_TASK_NAME: &str = "rust-switchhosts";

/// 命名 mutex 单实例。返回 false 表示不得继续启动（已有实例 / mutex 创建失败）。
/// 第二实例检测到冲突时弹消息框提示（design.md §4：避免 MCP 端口冲突）。
/// 评审修正：mutex 创建失败也拒绝启动——hosts-merge.md §5.4 的进程外并发防护依赖它。
pub fn acquire_single_instance() -> bool {
    use windows_sys::Win32::Foundation::{ERROR_ALREADY_EXISTS, GetLastError};
    use windows_sys::Win32::System::Threading::CreateMutexW;

    let name: Vec<u16> = "rust-switchhosts-single\0".encode_utf16().collect();
    let handle = unsafe { CreateMutexW(std::ptr::null(), 0, name.as_ptr()) };
    if handle.is_null() {
        let err = unsafe { GetLastError() };
        message_box_error(&format!(
            "单实例 mutex 创建失败（Win32 错误码 {err}），为避免并发写 hosts 拒绝启动。"
        ));
        return false;
    }
    // 故意不关闭 handle：需要它保持持有到进程结束
    if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
        message_box_error("rust-switchhosts 已经在运行（托盘图标可能有）。请勿重复启动。");
        return false;
    }
    true
}

/// 当前进程是否以管理员身份运行（提权即写盘能力常态可原子写；非提权时
/// hosts 写盘取决于文件权限：目录不可建文件时降级直写仍可生效，目录与
/// 文件均不可写才失败——hosts-merge.md §5.4）
pub fn is_elevated() -> bool {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::Security::{
        GetTokenInformation, TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation,
    };
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    unsafe {
        let mut token: *mut core::ffi::c_void = std::ptr::null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
            return false;
        }
        let mut elevation = TOKEN_ELEVATION { TokenIsElevated: 0 };
        let mut ret_len = 0u32;
        let ok = GetTokenInformation(
            token,
            TokenElevation,
            (&mut elevation as *mut TOKEN_ELEVATION).cast(),
            std::mem::size_of::<TOKEN_ELEVATION>() as u32,
            &mut ret_len,
        );
        let _ = CloseHandle(token);
        ok != 0 && elevation.TokenIsElevated != 0
    }
}

/// DWM 显式圆角（ui-style.md §1/§8.3、design.md §3 决策表「窗口圆角」行，
/// 2026-11-23 用户拍板翻「直角接受」案）：无边框窗口经
/// `DWMWA_WINDOW_CORNER_PREFERENCE = DWMWCP_ROUND` 请求系统合成器上 8px 圆角
/// ——一行 API、零自绘成本；此前「Win11 对无边框窗口不自动给圆角」的事实
/// 判断不变，此处经该 API 显式启用。
/// 调用点唯一 = main.rs `run_native` app 创建闭包内一次性（窗口在闭包前已建成，
/// `CreationContext` 实现 `HasWindowHandle`，eframe epi.rs:101）。
/// 失败（非 Win11 等环境）warn 后静默降级直角——不阻断启动。
pub fn apply_rounded_corners(hwnd: windows_sys::Win32::Foundation::HWND) {
    use windows_sys::Win32::Graphics::Dwm::{
        DwmSetWindowAttribute, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND,
    };

    let preference = DWMWCP_ROUND; // = 2（DWM_WINDOW_CORNER_PREFERENCE = i32）
    let hr = unsafe {
        DwmSetWindowAttribute(
            hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE as u32, // = 33
            &preference as *const i32 as *const core::ffi::c_void,
            std::mem::size_of::<i32>() as u32,
        )
    };
    if hr != 0 {
        log::warn!("DWM 圆角设置失败（HRESULT {hr:#x}），窗口降级为直角");
    } else {
        info!("DWM 圆角已启用（DWMWCP_ROUND）");
    }
}

/// 开机自启：schtasks ONLOGON + RL HIGHEST（提权构建下直接生效）；
/// 非提权调试构建下 schtasks 失败 → Err 显式上抛（UI 反馈）。
/// 删除前先 /Query（评审 P2：幂等判断不依赖 stderr 文案）
pub fn set_autostart(enabled: bool) -> Result<()> {
    if enabled {
        let exe = std::env::current_exe().context("获取 exe 路径失败")?;
        let tr = format!("/TR \"{}\"", exe.display());
        let out = Command::new("schtasks")
            .args([
                "/Create",
                "/SC",
                "ONLOGON",
                "/TN",
                AUTOSTART_TASK_NAME,
                "/RL",
                "HIGHEST",
                "/F",
            ])
            .raw_arg(&tr)
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .context("启动 schtasks 失败")?;
        ensure_schtasks_ok(out, "创建自启任务")?;
        info!("开机自启已开启（任务 {AUTOSTART_TASK_NAME}）");
    } else {
        // 任务不存在 → 视为已关闭（幂等）
        if !autostart_task_exists() {
            info!("开机自启已关闭（任务本就不存在）");
            return Ok(());
        }
        let out = Command::new("schtasks")
            .args(["/Delete", "/TN", AUTOSTART_TASK_NAME, "/F"])
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .context("启动 schtasks 失败")?;
        ensure_schtasks_ok(out, "删除自启任务")?;
        info!("开机自启已关闭");
    }
    Ok(())
}

fn autostart_task_exists() -> bool {
    Command::new("schtasks")
        .args(["/Query", "/TN", AUTOSTART_TASK_NAME])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

/// 任务不存在时的删除视为成功（幂等）
fn ensure_schtasks_ok(out: std::process::Output, what: &str) -> Result<()> {
    if out.status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
    if what.contains("删除")
        && (stderr.contains("找不到") || stderr.contains("ERROR: The system cannot find"))
    {
        return Ok(());
    }
    Err(anyhow!("{what}失败: {stderr}"))
}

/// 独立消息框（启动失败/重复启动提示；不依赖 egui）
pub fn message_box_error(text: &str) {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        MB_ICONERROR, MB_OK, MB_SETFOREGROUND, MessageBoxW,
    };
    let title: Vec<u16> = "rust-switchhosts\0".encode_utf16().collect();
    let body: Vec<u16> = format!("{text}\0").encode_utf16().collect();
    unsafe {
        MessageBoxW(
            std::ptr::null_mut(),
            body.as_ptr(),
            title.as_ptr(),
            MB_OK | MB_ICONERROR | MB_SETFOREGROUND,
        );
    }
}

// ---------------------------------------------------------------------------
// 全局热键（feature-pack-v0.2.md §2.3）：Alt+Shift+S 唤起/隐藏主窗口
// ---------------------------------------------------------------------------

/// 热键监听线程句柄：持线程 id（跨线程投递 WM_QUIT）与 join。
/// 线程退出时 Windows 自动注销其注册的热键（平台语义）——这是
/// 「停用后再启用可重新注册」的前提。
pub struct HotkeyHandle {
    pub thread_id: u32,
    join: std::thread::JoinHandle<()>,
}

impl HotkeyHandle {
    /// 停止热键监听（设置关闭 / 端到端清理时调用）
    pub fn stop(self) {
        use windows_sys::Win32::Foundation::{LPARAM, WPARAM};
        use windows_sys::Win32::UI::WindowsAndMessaging::{PostThreadMessageW, WM_QUIT};
        unsafe {
            PostThreadMessageW(self.thread_id, WM_QUIT, 0 as WPARAM, 0 as LPARAM);
        }
        let _ = self.join.join();
    }
}

const HOTKEY_ID: i32 = 1;
/// 固定热键 Alt+Shift+S（'S'；v1 不做自定义键位，见设计文档 §2.3）
const HOTKEY_VK_S: u32 = 0x53;

/// 注册全局热键并启动监听线程（独立线程 GetMessageW 循环，不占 UI 消息泵）。
/// 成功经 channel 回传 thread_id；注册失败（被占用等）返回 Err——调用方写
/// `AppState.hotkey_error` 显式可见，不中断启动。
pub fn spawn_hotkey_thread(
    waker: std::sync::Arc<crate::state::Waker>,
    flag: std::sync::Arc<std::sync::atomic::AtomicBool>,
) -> Result<HotkeyHandle, String> {
    use windows_sys::Win32::Foundation::GetLastError;
    use windows_sys::Win32::System::Threading::GetCurrentThreadId;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
        MOD_ALT, MOD_NOREPEAT, MOD_SHIFT, RegisterHotKey,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        DispatchMessageW, GetMessageW, MSG, TranslateMessage, WM_HOTKEY,
    };

    let (tx, rx) = std::sync::mpsc::channel::<Result<u32, String>>();
    let join = std::thread::spawn(move || {
        let thread_id = unsafe { GetCurrentThreadId() };
        // hwnd=NULL：WM_HOTKEY 投递到调用线程消息队列（GetMessageW 可收；
        // RegisterHotKey 不接受 HWND_MESSAGE，会报 1400 无效句柄）
        let ok = unsafe {
            RegisterHotKey(
                std::ptr::null_mut(),
                HOTKEY_ID,
                MOD_ALT | MOD_SHIFT | MOD_NOREPEAT,
                HOTKEY_VK_S,
            )
        };
        if ok == 0 {
            let err = unsafe { GetLastError() };
            let _ = tx.send(Err(format!(
                "热键注册失败（Win32 错误码 {err}，可能被其他程序占用）"
            )));
            return;
        }
        let _ = tx.send(Ok(thread_id));
        info!("全局热键 Alt+Shift+S 已注册");
        let mut msg: MSG = unsafe { std::mem::zeroed() };
        loop {
            // 0 = WM_QUIT；-1 = 错误；>0 = 继续分发
            let r = unsafe { GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) };
            if r <= 0 {
                break;
            }
            if msg.message == WM_HOTKEY && msg.wParam as i32 == HOTKEY_ID {
                // swap(true)：重复触发只置位一次，消费端 swap(false) 防丢按
                flag.swap(true, std::sync::atomic::Ordering::SeqCst);
                waker.wake();
            }
            unsafe {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        info!("热键线程退出（Windows 已自动注销热键）");
    });
    match rx.recv_timeout(std::time::Duration::from_secs(3)) {
        Ok(Ok(thread_id)) => Ok(HotkeyHandle { thread_id, join }),
        Ok(Err(e)) => {
            let _ = join.join();
            Err(e)
        }
        Err(_) => {
            // 线程卡死（不应发生）：放弃 join，直接报错；进程退出时 OS 清理
            Err("热键线程启动超时".to_string())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn t_is_elevated_does_not_panic() {
        // 仅验证调用不 panic；具体值取决于运行环境（cargo test 一般非提权 → false）
        let _ = is_elevated();
    }

    #[test]
    fn t_ensure_schtasks_ok_semantics() {
        // 纯逻辑分支（评审：原测试会真的执行 schtasks 有副作用，改为构造 Output 测）
        use std::os::windows::process::ExitStatusExt;
        use std::process::Output;
        let ok = Output {
            status: std::process::ExitStatus::from_raw(0),
            stdout: vec![],
            stderr: vec![],
        };
        assert!(ensure_schtasks_ok(ok.clone(), "创建自启任务").is_ok());
        // 删除分支对「任务不存在」退出码也视为成功
        let not_found = Output {
            status: std::process::ExitStatus::from_raw(1),
            stdout: vec![],
            stderr: b"ERROR: The system cannot find the file specified.".to_vec(),
        };
        assert!(ensure_schtasks_ok(not_found.clone(), "删除自启任务").is_ok());
        // 创建分支不允许「任务不存在」借口
        assert!(ensure_schtasks_ok(not_found, "创建自启任务").is_err());
        // 真失败
        let real_err = Output {
            status: std::process::ExitStatus::from_raw(2),
            stdout: vec![],
            stderr: b"Access denied".to_vec(),
        };
        assert!(ensure_schtasks_ok(real_err, "删除自启任务").is_err());
    }

    #[test]
    fn t_hotkey_register_stop_reregister() {
        // 生命周期（feature-pack-v0.2.md §5 风险 7）：注册 → 停止 → 再注册成功。
        // 同时验证 HotkeyHandle 停止句柄设计与「线程退出自动注销」平台语义
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};
        let waker = Arc::new(crate::state::Waker::default());
        let flag = Arc::new(AtomicBool::new(false));

        let h1 = match spawn_hotkey_thread(waker.clone(), flag.clone()) {
            Ok(h) => h,
            // 全局热键是系统级单例资源，测试无法隔离环境：1409 = 已被其他程序
            // 占用（含本机真实例）→ 显式跳过并留输出，不静默；其他错误照常失败
            Err(e) if e.contains("1409") => {
                eprintln!(
                    "跳过本测：Alt+Shift+S 已被其他程序占用（环境噪音，非代码缺陷）: {e}"
                );
                return;
            }
            Err(e) => panic!("首次注册因非占用原因失败: {e}"),
        };
        assert_ne!(h1.thread_id, 0);
        h1.stop();
        // 停止后立刻再注册（若注销未生效会因占用而失败）
        let h2 = spawn_hotkey_thread(waker, flag.clone())
            .expect("停止后重新注册应成功（线程退出自动注销）");
        h2.stop();
        // 未按热键时 flag 不被误触发
        assert!(!flag.load(Ordering::SeqCst));
    }
}
