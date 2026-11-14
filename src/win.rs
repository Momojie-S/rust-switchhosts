//! Windows 杂项：单实例 mutex、UAC 状态检查、schtasks 开机自启（design.md §5 win.rs）。

use anyhow::{anyhow, Context, Result};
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
    use windows_sys::Win32::Foundation::{GetLastError, ERROR_ALREADY_EXISTS};
    use windows_sys::Win32::System::Threading::CreateMutexW;

    let name: Vec<u16> = "rust-switchhosts-single\0".encode_utf16().collect();
    let handle = unsafe { CreateMutexW(std::ptr::null(), 0, name.as_ptr()) };
    if handle.is_null() {
        let err = unsafe { GetLastError() };
        message_box_error(&format!("单实例 mutex 创建失败（Win32 错误码 {err}），为避免并发写 hosts 拒绝启动。"));
        return false;
    }
    // 故意不关闭 handle：需要它保持持有到进程结束
    if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
        message_box_error("rust-switchhosts 已经在运行（托盘图标可能有）。请勿重复启动。");
        return false;
    }
    true
}

/// 当前进程是否以管理员身份运行（写系统 hosts 的前提）
pub fn is_elevated() -> bool {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::Security::{
        GetTokenInformation, TokenElevation, TOKEN_ELEVATION, TOKEN_QUERY,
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
    if what.contains("删除") && (stderr.contains("找不到") || stderr.contains("ERROR: The system cannot find")) {
        return Ok(());
    }
    Err(anyhow!("{what}失败: {stderr}"))
}

/// 独立消息框（启动失败/重复启动提示；不依赖 egui）
pub fn message_box_error(text: &str) {
    use windows_sys::Win32::UI::WindowsAndMessaging::{MessageBoxW, MB_ICONERROR, MB_OK, MB_SETFOREGROUND};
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
}
