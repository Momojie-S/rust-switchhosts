//! AppState 共享状态与操作方法（全局唯一真源，design.md §4/§5）。
//!
//! `App` 是跨线程句柄集合：`Arc<RwLock<AppState>>` 为唯一真源，后台线程改完状态后
//! 调 `Waker::wake()`（线程安全的 `egui::Context::request_repaint`）唤醒 UI。
//! 所有持久化走 store，所有写系统 hosts 走 apply——本模块不得直接碰 hosts 文件。
//!
//! 并发模型（2026-11-14 评审确立）：
//! - `io_gate`：进程内写管线互斥锁，串行化「persist（config.json）」与「apply（系统 hosts）」
//!   两条写路径。单实例 mutex 只防跨进程，进程内并发写必须在此收口（hosts-merge.md §5.4）
//! - mutate→persist→apply 的顺序：persist 失败**不阻断** apply（以内存态为准，用户的
//!   意图尽量落进 hosts），两类错误合并返回显式反馈（AGENTS.md §4.4，禁止静默）
//! - 托盘/UI 的开关切换用 [`App::flip_entry`]（写锁内原子取反），杜绝读-改-写竞态

use crate::{apply, hosts, store};
use anyhow::Result;
use log::error;
use serde::{Deserialize, Serialize};
use std::sync::{Arc, Mutex, OnceLock, RwLock, RwLockReadGuard, RwLockWriteGuard};
use tokio::sync::watch;

// ---------------------------------------------------------------------------
// 数据模型（design.md §7.1 config.json schema）
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum EntryKind {
    Local,
    Remote,
}

impl Default for EntryKind {
    fn default() -> Self {
        EntryKind::Local
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Entry {
    pub id: String,
    pub title: String,
    pub kind: EntryKind,
    pub on: bool,
    /// local：用户正文；remote：缓存正文
    pub content: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refresh_interval_sec: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_refresh_ms: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Settings {
    pub mcp_enabled: bool,
    pub mcp_port: u16,
    pub flush_dns_after_apply: bool,
    pub autostart: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            mcp_enabled: true,
            mcp_port: 17877,
            flush_dns_after_apply: true,
            autostart: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Config {
    #[serde(default = "default_version")]
    pub version: u32,
    #[serde(default)]
    pub entries: Vec<Entry>,
    #[serde(default)]
    pub settings: Settings,
}

fn default_version() -> u32 {
    1
}

impl Default for Config {
    fn default() -> Self {
        Self {
            version: 1,
            entries: Vec::new(),
            settings: Settings::default(),
        }
    }
}

// ---------------------------------------------------------------------------
// 运行时状态（不入盘）
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct ApplyStatus {
    pub ok: bool,
    pub at_ms: i64,
    pub bytes_written: u64,
    pub legacy_stripped: bool,
    pub error: Option<String>,
}

#[derive(Debug, Clone)]
pub struct McpStatus {
    pub running: bool,
    pub port: u16,
    /// 绑定失败等显式错误（AGENTS.md §4.4：失败必须可见，禁止静默降级为「已停用」）
    pub error: Option<String>,
}

#[derive(Debug)]
pub struct AppState {
    pub entries: Vec<Entry>,
    pub settings: Settings,
    pub apply_status: Option<ApplyStatus>,
    pub mcp_status: McpStatus,
}

// ---------------------------------------------------------------------------
// Waker：后台线程 → UI 重绘
// ---------------------------------------------------------------------------

#[derive(Default)]
pub struct Waker(OnceLock<egui::Context>);

impl Waker {
    pub fn set(&self, ctx: egui::Context) {
        let _ = self.0.set(ctx);
    }
    pub fn wake(&self) {
        if let Some(ctx) = self.0.get() {
            ctx.request_repaint();
        }
    }
}

// ---------------------------------------------------------------------------
// App：跨线程共享句柄
// ---------------------------------------------------------------------------

#[derive(Clone)]
pub struct App {
    pub state: Arc<RwLock<AppState>>,
    pub waker: Arc<Waker>,
    pub tokio: tokio::runtime::Handle,
    pub client: reqwest::Client,
    pub settings_tx: watch::Sender<Settings>,
    /// 进程内写管线互斥（persist 与 apply 全部经由它串行化）
    io_gate: Arc<Mutex<()>>,
}

impl App {
    pub fn new(
        config: Config,
        tokio: tokio::runtime::Handle,
        settings_tx: watch::Sender<Settings>,
        client: reqwest::Client,
    ) -> Self {
        let port = config.settings.mcp_port;
        let state = AppState {
            entries: config.entries,
            settings: config.settings,
            apply_status: None,
            mcp_status: McpStatus {
                running: false,
                port,
                error: None,
            },
        };
        Self {
            state: Arc::new(RwLock::new(state)),
            waker: Arc::new(Waker::default()),
            tokio,
            client,
            settings_tx,
            io_gate: Arc::new(Mutex::new(())),
        }
    }

    // -- 锁助手（毒锁恢复式读取，避免单点 panic 连环炸）---------------------

    pub fn read_state(&self) -> RwLockReadGuard<'_, AppState> {
        self.state.read().unwrap_or_else(|p| p.into_inner())
    }
    pub fn write_state(&self) -> RwLockWriteGuard<'_, AppState> {
        self.state.write().unwrap_or_else(|p| p.into_inner())
    }

    // -- 渲染 ---------------------------------------------------------------

    /// 渲染当前 on=true 条目为自有区块文本（hosts-merge.md §2，仅渲染 on 条目）
    pub fn rendered_block(&self) -> String {
        let st = self.read_state();
        let entries: Vec<hosts::RenderEntry<'_>> = st
            .entries
            .iter()
            .filter(|e| e.on)
            .map(|e| hosts::RenderEntry {
                title: &e.title,
                origin: match e.kind {
                    EntryKind::Local => hosts::Origin::Local,
                    EntryKind::Remote => hosts::Origin::Remote {
                        url: e.url.as_deref().unwrap_or(""),
                    },
                },
                content: &e.content,
            })
            .collect();
        hosts::render_block(&entries)
    }

    // -- 持久化 -------------------------------------------------------------

    fn snapshot_config(&self) -> Config {
        let st = self.read_state();
        Config {
            version: 1,
            entries: st.entries.clone(),
            settings: st.settings.clone(),
        }
    }

    /// 原子写盘（tmp + rename），经 io_gate 与 apply 串行化
    pub async fn persist(&self) -> Result<()> {
        let config = self.snapshot_config();
        let gate = self.io_gate.clone();
        self.tokio
            .spawn_blocking(move || {
                let _g = gate.lock().unwrap_or_else(|p| p.into_inner());
                store::save(&config)
            })
            .await
            .map_err(|e| anyhow::anyhow!("persist join 失败: {e}"))?
    }

    /// 退出路径用的同步落盘（UI 线程直调，文件很小；同样经 io_gate）
    pub fn persist_sync(&self) -> Result<()> {
        let _g = self.io_gate.lock().unwrap_or_else(|p| p.into_inner());
        store::save(&self.snapshot_config())
    }

    // -- apply ---------------------------------------------------------------

    /// 渲染 + 合并 + 备份 + 原子写系统 hosts（+flushdns，视 settings）。
    /// 经 io_gate 与 persist 串行化。失败显式反馈（AGENTS.md §4.4）。
    pub async fn apply_now(&self) -> apply::ApplyReport {
        let block = self.rendered_block();
        let flush = self.read_state().settings.flush_dns_after_apply;
        let gate = self.io_gate.clone();
        let report = self
            .tokio
            .spawn_blocking(move || {
                let _g = gate.lock().unwrap_or_else(|p| p.into_inner());
                apply::apply_system_hosts(&block, flush)
            })
            .await
            .unwrap_or_else(|e| apply::ApplyReport {
                ok: false,
                bytes_written: 0,
                backup_path: None,
                legacy_stripped: false,
                    error: Some(format!("apply 任务 join 失败: {e}")),
            });
        {
            let mut st = self.write_state();
            st.apply_status = Some(ApplyStatus {
                ok: report.ok,
                at_ms: now_ms(),
                bytes_written: report.bytes_written,
                legacy_stripped: report.legacy_stripped,
                error: report.error.clone(),
            });
        }
        self.waker.wake();
        if let Some(err) = &report.error {
            error!("apply 失败: {err}");
        }
        report
    }

    /// 写操作公共尾段：persist（失败不阻断 apply）→ apply → 合并错误反馈
    async fn finish_write(
        &self,
        persist_err_prefix: &str,
    ) -> std::result::Result<apply::ApplyReport, String> {
        let mut errs: Vec<String> = Vec::new();
        if let Err(e) = self.persist().await {
            errs.push(format!("{persist_err_prefix}: {e:#}"));
        }
        let report = self.apply_now().await;
        if !report.ok {
            errs.push(format!("apply 失败: {}", report.error.clone().unwrap_or_default()));
        }
        if errs.is_empty() {
            Ok(report)
        } else {
            Err(errs.join("；"))
        }
    }

    // -- 条目操作（写操作成功后自动 apply，AGENTS.md §4.4）-------------------

    /// 原子设值：在写锁内按当前状态计算新 on（flip = 取反，toggle = 显式设值）
    async fn set_entry_on_and_apply(
        &self,
        id: &str,
        compute: impl FnOnce(bool) -> bool,
    ) -> std::result::Result<apply::ApplyReport, String> {
        {
            let mut st = self.write_state();
            let Some(e) = st.entries.iter_mut().find(|e| e.id == id) else {
                return Err(format!("条目不存在: {id}"));
            };
            e.on = compute(e.on);
        }
        self.finish_write("config 保存失败").await
    }

    /// MCP set_entry_enabled：显式设值（幂等）
    pub async fn toggle_entry(
        &self,
        id: &str,
        on: bool,
    ) -> std::result::Result<apply::ApplyReport, String> {
        self.set_entry_on_and_apply(id, |_| on).await
    }

    /// 托盘/UI 开关：写锁内原子取反（评审修复：杜绝读-改-写竞态连点丢切换）
    pub async fn flip_entry(&self, id: &str) -> std::result::Result<apply::ApplyReport, String> {
        self.set_entry_on_and_apply(id, |cur| !cur).await
    }

    pub async fn set_entry_content(
        &self,
        id: &str,
        content: String,
    ) -> std::result::Result<apply::ApplyReport, String> {
        {
            let mut st = self.write_state();
            let Some(e) = st.entries.iter_mut().find(|e| e.id == id) else {
                return Err(format!("条目不存在: {id}"));
            };
            if e.kind != EntryKind::Local {
                return Err("remote 条目正文只读，请改用 refresh_remote".to_string());
            }
            e.content = content;
        }
        self.finish_write("config 保存失败").await
    }

    /// remote 条目的 url / 刷新间隔修改（GUI 与 MCP update_remote_settings 共用；
    /// url 须 http/https、interval ≥ 60——state 层单点校验，2026-11-14 评审）
    pub async fn update_remote_settings(
        &self,
        id: &str,
        url: String,
        refresh_interval_sec: u64,
    ) -> std::result::Result<apply::ApplyReport, String> {
        if !(url.starts_with("http://") || url.starts_with("https://")) {
            return Err("url 须以 http:// 或 https:// 开头".to_string());
        }
        if refresh_interval_sec < 60 {
            return Err("刷新间隔不得小于 60 秒".to_string());
        }
        {
            let mut st = self.write_state();
            let Some(e) = st.entries.iter_mut().find(|e| e.id == id) else {
                return Err(format!("条目不存在: {id}"));
            };
            if e.kind != EntryKind::Remote {
                return Err("仅 remote 条目可修改 url/刷新间隔".to_string());
            }
            e.url = Some(url);
            e.refresh_interval_sec = Some(refresh_interval_sec);
        }
        self.finish_write("config 保存失败").await
    }

    pub async fn add_entry(
        &self,
        title: String,
        kind: EntryKind,
        content: Option<String>,
        url: Option<String>,
        refresh_interval_sec: Option<u64>,
    ) -> std::result::Result<Entry, String> {
        let title = title.trim().to_string();
        if title.is_empty() {
            return Err("标题不能为空".to_string());
        }
        if let Some(sec) = refresh_interval_sec {
            if sec < 60 {
                return Err("刷新间隔不得小于 60 秒".to_string());
            }
        }
        if kind == EntryKind::Remote {
            let url = url.as_deref().unwrap_or("");
            if !(url.starts_with("http://") || url.starts_with("https://")) {
                return Err("remote 条目必须提供 http/https url".to_string());
            }
        }
        let entry = Entry {
            id: uuid::Uuid::new_v4().to_string(),
            title,
            kind,
            on: false, // 新建条目默认 off（mcp-api.md §3 add_entry）
            content: content.unwrap_or_default(),
            url,
            refresh_interval_sec,
            last_refresh_ms: None,
        };
        {
            let mut st = self.write_state();
            st.entries.push(entry.clone());
        }
        self.finish_write("config 保存失败").await?;
        Ok(entry)
    }

    pub async fn delete_entry(&self, id: &str) -> std::result::Result<apply::ApplyReport, String> {
        {
            let mut st = self.write_state();
            let before = st.entries.len();
            st.entries.retain(|e| e.id != id);
            if st.entries.len() == before {
                return Err(format!("条目不存在: {id}"));
            }
        }
        self.finish_write("config 保存失败").await
    }

    /// settings 变更（**patch 语义**：仅真正变化的字段生效，防 UI 快照回写丢更新；
    /// 2026-11-14 评审）。持久化 + 通知 MCP supervisor（热重启由其自行处理）+
    /// 自启开关同步 schtasks。
    pub async fn update_settings(&self, new_settings: Settings) -> std::result::Result<(), String> {
        let (changed, autostart_enabled_changed) = {
            let mut st = self.write_state();
            let old = st.settings.clone();
            let mut changed = false;
            let mut autostart_enabled_changed = false;
            if old.mcp_enabled != new_settings.mcp_enabled {
                st.settings.mcp_enabled = new_settings.mcp_enabled;
                changed = true;
            }
            if old.mcp_port != new_settings.mcp_port {
                st.settings.mcp_port = new_settings.mcp_port;
                changed = true;
                st.mcp_status.port = new_settings.mcp_port;
            }
            if old.flush_dns_after_apply != new_settings.flush_dns_after_apply {
                st.settings.flush_dns_after_apply = new_settings.flush_dns_after_apply;
                changed = true;
            }
            if old.autostart != new_settings.autostart {
                st.settings.autostart = new_settings.autostart;
                changed = true;
                autostart_enabled_changed = true;
            }
            (changed, autostart_enabled_changed)
        };
        if !changed {
            return Ok(());
        }
        let latest = self.read_state().settings.clone();
        if let Err(e) = self.persist().await {
            return Err(format!("config 保存失败: {e:#}"));
        }
        let _ = self.settings_tx.send(latest.clone());
        if autostart_enabled_changed {
            let enabled = latest.autostart;
            let r = self
                .tokio
                .spawn_blocking(move || crate::win::set_autostart(enabled))
                .await
                .map_err(|e| e.to_string())?;
            r.map_err(|e| format!("开机自启切换失败（settings 已保存）: {e}"))?;
        }
        Ok(())
    }

    // -- 辅助 ----------------------------------------------------------------

    /// 条目签名（托盘菜单重建判断用）
    pub fn entries_signature(&self) -> String {
        let st = self.read_state();
        st.entries
            .iter()
            .map(|e| format!("{}|{}|{}", e.id, e.title, e.on))
            .collect::<Vec<_>>()
            .join(";")
    }
}

pub fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil;

    fn app_with(entries: Vec<Entry>) -> App {
        testutil::test_root();
        let config = Config {
            entries,
            settings: Settings {
                flush_dns_after_apply: false,
                ..Default::default()
            },
            ..Default::default()
        };
        let (tx, rx) = watch::channel(config.settings.clone());
        // 注意：watch 在无 receiver 时 send() 会失败且不更新值，
        // 这里 keep-alive 保证 settings_tx.send 语义与生产一致（生产由 supervisor 持有 rx）
        std::mem::forget(rx);
        App::new(config, tokio::runtime::Handle::current(), tx, crate::remote::new_client())
    }

    fn local(id: &str, title: &str, on: bool, content: &str) -> Entry {
        Entry {
            id: id.to_string(),
            title: title.to_string(),
            kind: EntryKind::Local,
            on,
            content: content.to_string(),
            url: None,
            refresh_interval_sec: None,
            last_refresh_ms: None,
        }
    }

    #[tokio::test]
    async fn t_rendered_block_filters_off() {
        let app = app_with(vec![
            local("a", "on-entry", true, "127.0.0.1 a.local"),
            local("b", "off-entry", false, "127.0.0.1 b.local"),
        ]);
        let block = app.rendered_block();
        assert!(block.contains("[on-entry] begin"));
        assert!(!block.contains("[off-entry]"), "off 条目不得渲染");
        assert!(!block.contains("b.local"));
    }

    #[tokio::test]
    async fn t_flip_entry_is_atomic_and_applies() {
        let _g = testutil::io_lock();
        testutil::write_hosts("127.0.0.1 localhost\n");
        let app = app_with(vec![local("a", "dev", false, "127.0.0.1 dev.local")]);
        // flip 两次：off→on→off，hosts 跟随
        app.flip_entry("a").await.unwrap();
        assert!(testutil::read_hosts().contains("127.0.0.1 dev.local"));
        app.flip_entry("a").await.unwrap();
        assert!(!testutil::read_hosts().contains("127.0.0.1 dev.local"), "关闭后映射消失");
        assert!(testutil::read_hosts().contains(crate::hosts::MANAGED_START), "空体区块保留标记");
        // 不存在的条目
        assert!(app.flip_entry("nope").await.is_err());
    }

    #[tokio::test]
    async fn t_update_remote_settings_validates_url_and_interval() {
        let _g = testutil::io_lock();
        testutil::write_hosts("127.0.0.1 localhost\n");
        let mut e = local("r", "remote", false, "");
        e.kind = EntryKind::Remote;
        e.url = Some("http://x.test/hosts".to_string());
        e.refresh_interval_sec = Some(3600);
        let app = app_with(vec![e]);

        // 非法 url → 拒绝且不改状态
        let err = app
            .update_remote_settings("r", "ftp://x".to_string(), 600)
            .await
            .unwrap_err();
        assert!(err.contains("http"));
        assert_eq!(
            app.read_state().entries[0].url.as_deref(),
            Some("http://x.test/hosts"),
            "非法请求不得污染状态"
        );
        // 非法间隔 → 拒绝
        assert!(app.update_remote_settings("r", "http://x.test/hosts".to_string(), 30).await.is_err());
        // 合法 → 生效
        app.update_remote_settings("r", "https://y.test/h".to_string(), 120).await.unwrap();
        assert_eq!(app.read_state().entries[0].url.as_deref(), Some("https://y.test/h"));
    }

    #[tokio::test]
    async fn t_update_settings_patch_semantics() {
        // 当前: enabled=true, port=17877, flush=false, autostart=false
        let app = app_with(vec![]);
        // 快照只改端口、其余字段与当前一致 → 仅端口生效
        // （「陈旧快照整份覆盖」竞态由 UI 层 pending 防抖消除——单一提交源、
        //  累计用户操作；state 层 patch 语义保证未变字段不产生副作用）
        let snapshot = Settings {
            mcp_enabled: true,
            mcp_port: 18500,
            flush_dns_after_apply: false,
            autostart: false,
        };
        app.update_settings(snapshot).await.unwrap();
        let s = app.read_state().settings.clone();
        assert_eq!(s.mcp_port, 18500, "端口变化生效");
        assert!(s.mcp_enabled, "未变字段保持");
        assert!(!s.flush_dns_after_apply, "未变字段保持");
        assert_eq!(app.settings_tx.borrow().mcp_port, 18500, "watch 收到新值");
    }
}
