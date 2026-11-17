//! 测试专用环境：把 store 的 config 目录与系统 hosts 路径重定向到进程级临时目录。
//! `cargo test` 全部测试共享同一套 override（OnceLock 语义），需要特定 hosts
//! 内容的测试直接重写 `test_root()/hosts` 文件。

#![cfg(test)]

use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, OnceLock};

static IO_LOCK: OnceLock<Mutex<()>> = OnceLock::new();
static RENDER_LOCK: OnceLock<Mutex<()>> = OnceLock::new();

/// 串行化所有触碰共享文件（hosts/config/备份目录）的测试
pub fn io_lock() -> MutexGuard<'static, ()> {
    IO_LOCK
        .get_or_init(|| Mutex::new(()))
        .lock()
        .unwrap_or_else(|p| p.into_inner())
}

/// 串行化所有 wgpu 无头渲染（kittest 快照）：wgpu 设备并发创建在本机会驱动级
/// 崩溃（STATUS_ACCESS_VIOLATION，RDP 会话对并发 GPU 实例敏感）——快照测试分居
/// 多个模块（theme.rs / ui.rs），锁必须跨模块共享，放 testutil 单点
pub fn render_lock() -> MutexGuard<'static, ()> {
    RENDER_LOCK
        .get_or_init(|| Mutex::new(()))
        .lock()
        .unwrap_or_else(|p| p.into_inner())
}

/// 测试根目录（进程唯一）。首次调用时完成 store override 初始化。
pub fn test_root() -> &'static Path {
    static ROOT: OnceLock<PathBuf> = OnceLock::new();
    ROOT.get_or_init(|| {
        let dir =
            std::env::temp_dir().join(format!("rust-switchhosts-tests-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("创建测试目录失败");
        let hosts = dir.join("hosts");
        std::fs::write(&hosts, "127.0.0.1 localhost\n").expect("写测试 hosts 失败");
        crate::store::set_test_overrides(dir.clone(), hosts);
        crate::store::set_test_sh_dir(dir.join(".SwitchHosts"));
        dir
    })
}

pub fn hosts_file() -> PathBuf {
    test_root().join("hosts")
}

/// 覆写测试 hosts 文件内容。快照文件（hosts.last）是 hosts 的衍生物，
/// 随本次覆写一并删除——每个测试从「无快照」基线出发，互不继承冲突状态
/// （首个 apply 建快照，后续 apply 正常比对）
pub fn write_hosts(content: &str) {
    std::fs::write(hosts_file(), content).expect("覆写测试 hosts 失败");
    let _ = std::fs::remove_file(crate::store::config_dir().join("hosts.last"));
}

pub fn read_hosts() -> String {
    std::fs::read_to_string(hosts_file()).expect("读测试 hosts 失败")
}
