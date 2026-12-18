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

/// remote 条目刷新间隔上限：365 天（2026-11-20 代码质量加固批）。
/// 超限入口拒绝（add_entry/update_entry，报错给 LLM 自纠）；remote.rs is_due
/// 对历史超限存量（导入路径无校验可残留）按此 clamp，防 `*1000` 溢出 panic
/// 与 `as i64` 负 cast 语义反转
pub(crate) const MAX_REFRESH_INTERVAL_SEC: u64 = 31_536_000;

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
    /// 最近一次拉取失败原因（remote；成功拉取即清）。UI 区分「从未尝试」（等待
    /// 首次拉取）与「一直在失败」（内联红字 + 30s 自动重试说明）——R5 UE 走查 #3：
    /// 首拉失败曾无限期显示「等待首次拉取…」假死，失败只进 10s 新鲜期状态栏
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_refresh_error: Option<String>,
    /// 已废弃（v0.5 移除回收站，ui-style.md §8.7）：仅保留 serde 兼容**读取**用于旧
    /// config 迁移——带时间戳的软删残留条目在 `store::load_or_import` 加载时物理移除；
    /// 运行期恒 None，序列化恒跳过（`skip_serializing`）
    #[serde(default, skip_serializing)]
    pub deleted_at_ms: Option<i64>,
}

/// UI 主题偏好（ui-style.md §5）。深色为默认——旧 config.json 无此字段时走
/// serde default；state 层只存数据，egui 副作用由 ui.rs logic() 应用（与热键同模式）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ThemePref {
    #[default]
    Dark,
    Light,
    System,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Settings {
    pub mcp_enabled: bool,
    pub mcp_port: u16,
    pub flush_dns_after_apply: bool,
    pub autostart: bool,
    /// UI 全局字号缩放（×native DPI ppp，合法域 0.8–2.0，state 层单点 clamp）
    #[serde(default = "default_font_scale")]
    pub ui_font_scale: f32,
    /// 全局热键 Alt+Shift+S 唤起/隐藏主窗口（生命周期由 main.rs 的 watch 消费者管理）
    #[serde(default = "default_true")]
    pub hotkey_enabled: bool,
    /// apply 成功后的后置命令（cmd /C 执行，后台不阻塞；feature-pack-v0.2.md §2.4）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub post_apply_cmd: Option<String>,
    /// UI 主题：dark（默认）/ light / system 跟随系统（ui-style.md §5）
    #[serde(default)]
    pub theme: ThemePref,
}

fn default_font_scale() -> f32 {
    1.0
}
fn default_true() -> bool {
    true
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            mcp_enabled: true,
            mcp_port: 17877,
            flush_dns_after_apply: true,
            autostart: false,
            ui_font_scale: 1.0,
            hotkey_enabled: true,
            post_apply_cmd: None,
            theme: ThemePref::Dark,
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
    /// 合并后全文的可疑行数（feature-pack-v0.2.md §2.8，提示性不阻断）
    pub invalid_lines: usize,
    pub error: Option<String>,
    /// apply 后置命令的异步执行错误（命令后台跑，完成经此显式可见；成功清空）
    pub post_cmd_error: Option<String>,
    /// 本次写入走了直写降级（在 hosts 目录建临时文件被拒、非原子直写成功）；
    /// UI 状态栏「✓ 已应用 · 直写」标记与 MCP `used_fallback` 的数据源
    pub fallback_used: bool,
}

#[derive(Debug, Clone)]
pub struct McpStatus {
    pub running: bool,
    pub port: u16,
    /// 绑定失败等显式错误（AGENTS.md §4.4：失败必须可见，禁止静默降级为「已停用」）
    pub error: Option<String>,
}

/// 系统 hosts 区块外部修改冲突（r5b-plan §2.4）：GUI 模态的数据源。
/// 运行时字段（pending_conflict / conflict_dismissed 均不入盘）——重启即清，
/// 下次会话检测重跑、重新浮出，属预期
#[derive(Debug, Clone)]
pub struct ConflictInfo {
    /// 磁盘当前区块（None = 标记整块被删）
    pub disk_block: Option<String>,
    /// 本进程上次写入的区块（置位路径恒 Some——无快照不判冲突）
    pub expected_block: Option<String>,
}

#[derive(Debug)]
pub struct AppState {
    pub entries: Vec<Entry>,
    pub settings: Settings,
    pub apply_status: Option<ApplyStatus>,
    pub mcp_status: McpStatus,
    /// 全局热键注册失败原因（Some = 注册失败，UI 状态栏显示；成功注册/停用清空）
    pub hotkey_error: Option<String>,
    /// 跨条目重复主机名告警（r5b-plan §1.3）：apply_now 渲染前随同一份条目快照
    /// 重算——描述本次 apply 投影的条目状态（非 hosts 实况，落后草稿 ≤800ms 防抖
    /// + apply 耗时），冲突跳写期间也随条目更新。运行时字段，不入盘
    pub dup_warnings: hosts::DuplicateReport,
    /// 未决的区块外部修改冲突（Some = Ask 策略检出且未收敛）；实际写盘成功即
    /// 清空（单一收敛点，r5b-plan §2.4）
    pub pending_conflict: Option<ConflictInfo>,
    /// 「暂不处理」后的静默标志：写盘继续跳过、模态不再自动弹出（状态栏
    /// 「hosts 待处理 ⚠」常驻，按钮可重开模态）；重启即清
    pub conflict_dismissed: bool,
    /// 首启加载结果（r5b-plan §4）：`store::load_or_import` 第三返回位经 main
    /// 线穿（`Loaded` 不写入），编辑区顶部 InfoBar 兑现「导入成功/无旧数据/
    /// 导入失败」反馈；用户 ✕ 关闭即清 None。本次会话常驻，不跨会话。
    /// 运行时字段，不入盘
    pub startup_notice: Option<store::StartupLoad>,
    /// 设置保存失败就地反馈（ue-feedback-chain F5）：update_settings 失败
    /// （persist / 自启链）置位、成功清除，置位/清除收口在其内部（最新失败
    /// 覆盖旧文案）；设置弹窗底部红字呈现，状态栏保留为弹窗已关时的兜底。
    /// 热键失败不入此源（hotkey_error 自有生命周期，弹窗分源只读呈现）。
    /// 运行时字段，不入盘
    pub settings_save_error: Option<String>,
    /// 写盘能力（启动探测，仅提示面；apply_now_policy 按实际落盘路径回填
    /// 自愈——直写成功 → DirectOnly，原子成功 → Atomic；失败不回填，
    /// 「写盘 ✓」与「apply ✗」短暂并存属已知留痕，r2-N-M15）。
    /// 运行时字段，不入盘；None = 未探测/探测不定（测试、启动前、占用类干扰）
    pub write_capability: Option<apply::WriteCapability>,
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
    /// 自启切换注入缝（ue-feedback-chain F5/D6）：update_settings 宿主，默认
    /// `default_autostart_runner`（win::set_autostart 包装）；测试同 crate 直改
    /// 字段注入失败桩（fn 指针 Copy+Send+Sync，Clone 派生不受影响）
    pub(crate) autostart_runner: fn(bool) -> Result<(), String>,
    /// 进程内写管线互斥（persist 与 apply 全部经由它串行化）
    io_gate: Arc<Mutex<()>>,
}

/// F5 DI 默认实现：schtasks 直跑路径（win::set_autostart 包装，错误链转
/// String 与 update_settings 的错误口径一致）
fn default_autostart_runner(enabled: bool) -> Result<(), String> {
    crate::win::set_autostart(enabled).map_err(|e| format!("{e:#}"))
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
            hotkey_error: None,
            dup_warnings: hosts::DuplicateReport::default(),
            pending_conflict: None,
            conflict_dismissed: false,
            startup_notice: None,
            settings_save_error: None,
            write_capability: None,
        };
        Self {
            state: Arc::new(RwLock::new(state)),
            waker: Arc::new(Waker::default()),
            tokio,
            client,
            settings_tx,
            autostart_runner: default_autostart_runner,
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

    /// 渲染 + 判重（r5b-plan §1.3 同源要求）：同一份条目快照产出区块文本与
    /// 跨条目重名报告，避免「告警描述的内容」与「落盘内容」不一致
    fn render_and_scan(entries: &[Entry]) -> (String, hosts::DuplicateReport) {
        let on: Vec<hosts::RenderEntry<'_>> = entries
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
        let dup: Vec<hosts::DupEntry<'_>> = entries
            .iter()
            .filter(|e| e.on)
            .map(|e| hosts::DupEntry {
                id: &e.id,
                title: &e.title,
                content: &e.content,
            })
            .collect();
        (
            hosts::render_block(&on),
            hosts::find_duplicate_hostnames(&dup),
        )
    }

    /// 渲染当前 on=true 条目为自有区块文本（hosts-merge.md §2）。只渲染不判重
    /// （消费方只要区块文本；判重唯一消费路径 = apply_now_policy 的同源快照，
    /// 审计 M-6：退出 flush 等路径不应多付一次判重）
    pub fn rendered_block(&self) -> String {
        let st = self.read_state();
        let on: Vec<hosts::RenderEntry<'_>> = st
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
        hosts::render_block(&on)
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

    /// 退出路径的同步 flush（ui-style.md §8.5 退出序）：编辑稿由调用方先写进
    /// state（`set_entry_content_sync`），此处 persist_sync → gate 内同步 apply，
    /// 不留「config 新、hosts 旧一拍」窗口。`rendered_block()` 在 gate 内重取
    /// （自动生效「最新内容胜出」语义，评审 P2-4）。
    /// 冲突策略 **Ask**（r5b-plan §2.3）：退出时无人应答模态——跳写不丢任何数据
    /// （persist 先于 apply，编辑稿已落 config.json），hosts 保持外部版，下次启动
    /// 首启自动 apply 再次检测并以模态浮出，比静默覆写外部修改更符合特性目标。
    /// 返回 (persist 结果, apply 错误)；调用方显式记录，不静默。
    pub fn flush_and_apply_sync(&self) -> (Result<()>, Option<String>) {
        let flush = self.read_state().settings.flush_dns_after_apply;
        let gate = self.io_gate.clone();
        let _g = gate.lock().unwrap_or_else(|p| p.into_inner());
        let persist_r = store::save(&self.snapshot_config());
        // gate 内重取渲染（而非锁外快照），杜绝旧 block 覆盖新 block
        let block = self.rendered_block();
        let report = match apply::apply_system_hosts_checked(&block, flush, apply::ConflictPolicy::Ask)
        {
            apply::ApplyCheck::Applied(r) => r,
            apply::ApplyCheck::Conflict { .. } => apply::ApplyReport::conflict_skipped(),
        };
        let mut st = self.write_state();
        let post_cmd_error = st
            .apply_status
            .as_ref()
            .and_then(|s| s.post_cmd_error.clone());
        st.apply_status = Some(ApplyStatus {
            ok: report.ok,
            at_ms: now_ms(),
            bytes_written: report.bytes_written,
            legacy_stripped: report.legacy_stripped,
            invalid_lines: report.invalid_lines,
            error: report.error.clone(),
            post_cmd_error,
            fallback_used: report.fallback_used,
        });
        (persist_r, report.error)
    }

    /// local 编辑稿同步写进 state（退出路径专用；不走异步 apply，由
    /// [`Self::flush_and_apply_sync`] 统一落盘）
    pub fn set_entry_content_sync(&self, id: &str, content: String) {
        let mut st = self.write_state();
        if let Some(e) = st.entries.iter_mut().find(|e| e.id == id) {
            if e.kind == EntryKind::Local {
                e.content = content;
            }
        }
    }

    // -- apply ---------------------------------------------------------------

    /// 渲染 + 合并 + 冲突检测 + 备份 + 写盘（原子优先；在 hosts 目录建临时
    /// 文件被拒时降级直写，hosts-merge.md §5.4）+ flushdns（视 settings）。
    /// GUI 全路径默认 Ask（冲突跳写 + 置 pending_conflict 交模态二选一）；
    /// MCP/模态解决路径用 [`Self::apply_now_policy`]（Overwrite）。
    /// 经 io_gate 与 persist 串行化。失败显式反馈（AGENTS.md §4.4）。
    pub async fn apply_now(&self) -> apply::ApplyReport {
        self.apply_now_policy(apply::ConflictPolicy::Ask).await
    }

    /// 指定冲突策略的 apply（r5b-plan §2.3）：
    /// - Ask + 检出冲突 → 跳写、`AppState.pending_conflict` 置位（dismissed 时
    ///   同样跳写但 UI 不自动弹模态）、返回 ok=false 显式反馈
    /// - Overwrite + 检出冲突 → 照常覆写（备份先行），`external_overwritten=true`
    /// - **实际写盘成功 → 清 `pending_conflict` 与 `conflict_dismissed`**（单一
    ///   收敛点，防模态按钮「先清后写」窗口期内被另一 Ask apply 重新置位）
    pub async fn apply_now_policy(&self, policy: apply::ConflictPolicy) -> apply::ApplyReport {
        // 渲染与判重同源（同一份条目快照）；告警在 spawn_blocking 前同步落 state，
        // 冲突跳写期间也随条目更新（它描述条目投影而非写盘结果，r5b-plan §1.3）
        let (block, dup) = {
            let st = self.read_state();
            Self::render_and_scan(&st.entries)
        };
        self.write_state().dup_warnings = dup;
        let flush = self.read_state().settings.flush_dns_after_apply;
        let gate = self.io_gate.clone();
        let (report, conflict) = self
            .tokio
            .spawn_blocking(move || {
                let _g = gate.lock().unwrap_or_else(|p| p.into_inner());
                match apply::apply_system_hosts_checked(&block, flush, policy) {
                    apply::ApplyCheck::Applied(r) => (r, None),
                    apply::ApplyCheck::Conflict {
                        disk_block,
                        expected_block,
                    } => (apply::ApplyReport::conflict_skipped(), Some((disk_block, expected_block))),
                }
            })
            .await
            .unwrap_or_else(|e| {
                (
                    apply::ApplyReport {
                        ok: false,
                        bytes_written: 0,
                        backup_path: None,
                        legacy_stripped: false,
                        invalid_lines: 0,
                        error: Some(format!("apply 任务 join 失败: {e}")),
                        external_overwritten: false,
                        fallback_used: false,
                    },
                    None,
                )
            });
        {
            let mut st = self.write_state();
            // 冲突置位 / 成功收敛（见方法注释；真实失败不动 pending——模态错误槽承载）。
            // 已知理论竞态（审计 M-1，接受现状）：GUI Ask 与 MCP Overwrite 并发 apply
            // 时两者 write_state 的先后由 tokio 调度决定，若「清除」先于「置位」落锁
            // 会残留 stale pending（幽灵模态）——下一次成功 apply 或模态任选其一动作
            // 即收敛，概率极低；「单一收敛点」防的反向竞态（清早了被重置位）已正确覆盖
            if let Some((disk_block, expected_block)) = conflict {
                st.pending_conflict = Some(ConflictInfo {
                    disk_block,
                    expected_block,
                });
            } else if report.ok {
                st.pending_conflict = None;
                st.conflict_dismissed = false;
                // 写盘能力回填（自愈，r2-N-M15）：按实际落盘路径——直写成功
                // → DirectOnly、原子成功 → Atomic；失败不回填（走 else 分支
                // 之外，能力态保持原值）
                st.write_capability = Some(if report.fallback_used {
                    apply::WriteCapability::DirectOnly
                } else {
                    apply::WriteCapability::Atomic
                });
            }
            // post_cmd_error 保留上一轮值（post_cmd 异步执行，完成时单独更新此字段）
            let post_cmd_error = st
                .apply_status
                .as_ref()
                .and_then(|s| s.post_cmd_error.clone());
            st.apply_status = Some(ApplyStatus {
                ok: report.ok,
                at_ms: now_ms(),
                bytes_written: report.bytes_written,
                legacy_stripped: report.legacy_stripped,
                invalid_lines: report.invalid_lines,
                error: report.error.clone(),
                post_cmd_error,
                fallback_used: report.fallback_used,
            });
        }
        self.waker.wake();
        if let Some(err) = &report.error {
            error!("apply 失败: {err}");
        }
        // apply 后置命令（feature-pack-v0.2.md §2.4）：成功才触发；后台执行不阻塞
        // apply 返回（时序：结果经 ApplyStatus.post_cmd_error 异步可见）
        if report.ok {
            let post_cmd = self.read_state().settings.post_apply_cmd.clone();
            if let Some(cmd) = post_cmd {
                let me = self.clone();
                self.tokio.spawn(async move {
                    let err = crate::apply::run_post_apply_cmd(&cmd).await;
                    if let Some(e) = &err {
                        error!("apply 后置命令失败: {e}");
                    }
                    let mut st = me.write_state();
                    if let Some(status) = st.apply_status.as_mut() {
                        status.post_cmd_error = err;
                    }
                    drop(st);
                    me.waker.wake();
                });
            }
        }
        report
    }

    /// 写操作公共尾段：persist（失败不阻断 apply）→ apply（按调用方策略）→
    /// 合并错误反馈。冲突跳写沿各操作既有失败语义返回 Err（r5b-plan §2.3）
    async fn finish_write(
        &self,
        persist_err_prefix: &str,
        policy: apply::ConflictPolicy,
    ) -> std::result::Result<apply::ApplyReport, String> {
        let mut errs: Vec<String> = Vec::new();
        if let Err(e) = self.persist().await {
            errs.push(format!("{persist_err_prefix}: {e:#}"));
        }
        let report = self.apply_now_policy(policy).await;
        if !report.ok {
            errs.push(format!(
                "apply 失败: {}",
                report.error.clone().unwrap_or_default()
            ));
        }
        if errs.is_empty() {
            Ok(report)
        } else {
            Err(errs.join("；"))
        }
    }

    // -- 条目操作（写操作成功后自动 apply，AGENTS.md §4.4）-------------------

    /// 按 id 定位条目（单点校验）。不存在 → 显式 Err。
    /// 返回写锁内可变引用，供各操作原地修改。
    fn find_entry<'a>(
        st: &'a mut crate::state::AppState,
        id: &str,
    ) -> Result<&'a mut Entry, String> {
        st.entries
            .iter_mut()
            .find(|e| e.id == id)
            .ok_or_else(|| format!("条目不存在: {id}"))
    }

    /// 原子设值：在写锁内按当前状态计算新 on（flip = 取反，toggle = 显式设值）；
    /// 失败回滚内存 on 到原值并尽力回写 config——杜绝「UI 开关亮着 hosts 却没写」
    /// 的 UI/现实脱节（2026-11-15 UE 审计 #23）。冲突跳写同走此回滚（r5b-plan §2.3）
    async fn set_entry_on_and_apply(
        &self,
        id: &str,
        compute: impl FnOnce(bool) -> bool,
        policy: apply::ConflictPolicy,
    ) -> std::result::Result<apply::ApplyReport, String> {
        let original = {
            let mut st = self.write_state();
            let e = Self::find_entry(&mut st, id)?;
            let original = e.on;
            e.on = compute(e.on);
            original
        };
        match self.finish_write("config 保存失败", policy).await {
            Ok(r) => Ok(r),
            Err(e) => {
                {
                    let mut st = self.write_state();
                    if let Ok(e2) = Self::find_entry(&mut st, id) {
                        e2.on = original;
                    }
                }
                let _ = self.persist().await;
                Err(e)
            }
        }
    }

    /// MCP set_entry_enabled：显式设值（幂等）；MCP 路径恒 Overwrite
    pub async fn toggle_entry(
        &self,
        id: &str,
        on: bool,
        policy: apply::ConflictPolicy,
    ) -> std::result::Result<apply::ApplyReport, String> {
        self.set_entry_on_and_apply(id, |_| on, policy).await
    }

    /// 托盘/UI 开关：写锁内原子取反（评审修复：杜绝读-改-写竞态连点丢切换）。
    /// GUI 路径恒 Ask
    pub async fn flip_entry(&self, id: &str) -> std::result::Result<apply::ApplyReport, String> {
        self.set_entry_on_and_apply(id, |cur| !cur, apply::ConflictPolicy::Ask)
            .await
    }

    /// local 正文写入（GUI 自动生效与 MCP set_entry_content 共用；策略由调用方定：
    /// GUI=Ask、MCP=Overwrite）。冲突期**不回滚**——回滚会与 UI 草稿永久分叉，
    /// 内容保留内存+config，冲突解决（覆盖重写）后自然收敛（r5b-plan §2.3）
    pub async fn set_entry_content(
        &self,
        id: &str,
        content: String,
        policy: apply::ConflictPolicy,
    ) -> std::result::Result<apply::ApplyReport, String> {
        {
            let mut st = self.write_state();
            let e = Self::find_entry(&mut st, id)?;
            if e.kind != EntryKind::Local {
                return Err("remote 条目正文只读，请改用 refresh_remote".to_string());
            }
            e.content = content;
        }
        self.finish_write("config 保存失败", policy).await
    }

    /// 部分更新条目配置（GUI ✏ 配置弹窗与 MCP `update_entry` 共用；**仅传的字段
    /// 生效**）：title 通吃两种 kind；url/refresh_interval_sec 仅 remote。
    /// interval 三态：None=未提供跳过 / Some(None)=显式清空（关闭自动刷新）/
    /// Some(Some(s))=设置。url 须 http/https、interval ∈ [60, 365 天]
    /// （[`MAX_REFRESH_INTERVAL_SEC`]）、title 空拒绝——
    /// state 层单点校验。url 变更 → 清空 `last_refresh_ms`（复用 30s 内补拉
    /// 语义拉新地址，ui-style.md §8.5 / mcp-api.md §3.1 #11）
    pub async fn update_entry(
        &self,
        id: &str,
        title: Option<String>,
        url: Option<String>,
        refresh_interval_sec: Option<Option<u64>>,
        policy: apply::ConflictPolicy,
    ) -> std::result::Result<apply::ApplyReport, String> {
        if let Some(t) = &title {
            if t.trim().is_empty() {
                return Err("标题不能为空".to_string());
            }
        }
        if let Some(u) = &url {
            if !(u.starts_with("http://") || u.starts_with("https://")) {
                return Err("url 须以 http:// 或 https:// 开头".to_string());
            }
        }
        if let Some(Some(sec)) = refresh_interval_sec {
            if sec < 60 {
                return Err("刷新间隔不得小于 60 秒".to_string());
            }
            if sec > MAX_REFRESH_INTERVAL_SEC {
                return Err("刷新间隔不得超过 365 天".to_string());
            }
        }
        {
            let mut st = self.write_state();
            let e = Self::find_entry(&mut st, id)?;
            if (url.is_some() || refresh_interval_sec.is_some()) && e.kind != EntryKind::Remote {
                return Err("仅 remote 条目可修改 url/刷新间隔".to_string());
            }
            if let Some(t) = title {
                e.title = t.trim().to_string();
            }
            if let Some(u) = url {
                if e.url.as_deref() != Some(u.as_str()) {
                    e.last_refresh_ms = None; // 地址变更 → 让 30s 补拉拉新地址
                }
                e.url = Some(u);
            }
            // 三态 patch（ue-feedback-chain 20-api §1）：None 跳过 / Some(None)
            // 显式清空（关闭自动刷新）/ Some(Some(s)) 设置
            if let Some(sec) = refresh_interval_sec {
                e.refresh_interval_sec = sec;
            }
        }
        self.finish_write("config 保存失败", policy).await
    }

    /// 新增条目。`on` 由调用方定：GUI ✏ 弹窗传 true（新建即生效，配合正文自动生效
    /// 一步到位，ui-style.md §8.5）；MCP `add_entry` 传 false（mcp-api.md §3.1 #5
    /// 契约不变）。
    #[allow(clippy::too_many_arguments)]
    pub async fn add_entry(
        &self,
        title: String,
        kind: EntryKind,
        content: Option<String>,
        url: Option<String>,
        refresh_interval_sec: Option<u64>,
        on: bool,
        policy: apply::ConflictPolicy,
    ) -> std::result::Result<(Entry, apply::ApplyReport), String> {
        let title = title.trim().to_string();
        if title.is_empty() {
            return Err("标题不能为空".to_string());
        }
        if let Some(sec) = refresh_interval_sec {
            if sec < 60 {
                return Err("刷新间隔不得小于 60 秒".to_string());
            }
            if sec > MAX_REFRESH_INTERVAL_SEC {
                return Err("刷新间隔不得超过 365 天".to_string());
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
            on,
            content: content.unwrap_or_default(),
            url,
            refresh_interval_sec,
            last_refresh_ms: None,
            last_refresh_error: None,
            deleted_at_ms: None,
        };
        {
            let mut st = self.write_state();
            st.entries.push(entry.clone());
        }
        // 返回 apply 报告：MCP 需要它的 external_overwritten 做覆写回告（r5b-plan §2.3）
        let report = self.finish_write("config 保存失败", policy).await?;
        Ok((entry, report))
    }

    /// 导入条目批量追加（ui-style.md §8.5）：预览确认后调用，batch append +
    /// **单次** persist+apply。条目已由 `store::parse_import` 校验与去冲突。
    /// GUI 导入对话框恒 Ask；冲突模态「导入为条目」走
    /// [`Self::resolve_conflict_import`]（Overwrite）
    pub async fn import_entries(
        &self,
        entries: Vec<Entry>,
        policy: apply::ConflictPolicy,
    ) -> std::result::Result<apply::ApplyReport, String> {
        if entries.is_empty() {
            return Err("没有可导入的条目".to_string());
        }
        {
            let mut st = self.write_state();
            st.entries.extend(entries.iter().cloned());
        }
        self.finish_write("config 保存失败", policy).await
    }

    /// 冲突模态「导入为条目」（r5b-plan §2.4）：磁盘区块内容（调用方已剥标记行）
    /// 成为新 local 条目（on=true）后，以 **Overwrite** 单次 persist+apply 落盘
    /// （Ask 会再次检出同一冲突跳写）。返回 (报告, 新条目 id) 供 UI 自动选中；
    /// 成功后 pending_conflict 经 apply_now_policy 的收敛规则清除
    pub async fn resolve_conflict_import(
        &self,
        title: String,
        content: String,
    ) -> std::result::Result<(apply::ApplyReport, String), String> {
        let entry = Entry {
            id: uuid::Uuid::new_v4().to_string(),
            title,
            kind: EntryKind::Local,
            on: true,
            content,
            url: None,
            refresh_interval_sec: None,
            last_refresh_ms: None,
            last_refresh_error: None,
            deleted_at_ms: None,
        };
        let entry_id = entry.id.clone();
        {
            let mut st = self.write_state();
            st.entries.push(entry);
        }
        let report = self
            .finish_write("config 保存失败", apply::ConflictPolicy::Overwrite)
            .await?;
        Ok((report, entry_id))
    }

    /// 删除条目：**物理删除，不可恢复**（v0.5 移除回收站，ui-style.md §8.7）。
    /// persist + apply（从渲染区块移出）。重复删除 → 「条目不存在」错误。
    /// 冲突期删除**不回滚**（变更保留，显式报错；hosts 外部版里映射保留到冲突
    /// 解决——已知发散态、模态常驻可见，r5b-plan §2.3 留痕）
    pub async fn delete_entry(
        &self,
        id: &str,
        policy: apply::ConflictPolicy,
    ) -> std::result::Result<apply::ApplyReport, String> {
        {
            let mut st = self.write_state();
            let before = st.entries.len();
            st.entries.retain(|e| e.id != id);
            if st.entries.len() == before {
                return Err(format!("条目不存在: {id}"));
            }
        }
        self.finish_write("config 保存失败", policy).await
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
            // ui_font_scale：state 层单点 clamp（feature-pack-v0.2.md §2.2）；
            // is_finite 守卫（评审 P2-5：NaN 可过 clamp 比较并写入，serde 序列化
            // 为 null 后下次启动 config.json 解析失败拒启）
            let new_scale = if new_settings.ui_font_scale.is_finite() {
                new_settings.ui_font_scale.clamp(0.8, 2.0)
            } else {
                old.ui_font_scale
            };
            if old.ui_font_scale != new_scale {
                st.settings.ui_font_scale = new_scale;
                changed = true;
            }
            if old.hotkey_enabled != new_settings.hotkey_enabled {
                st.settings.hotkey_enabled = new_settings.hotkey_enabled;
                changed = true;
            }
            if old.post_apply_cmd != new_settings.post_apply_cmd {
                st.settings.post_apply_cmd = new_settings.post_apply_cmd.clone();
                changed = true;
            }
            // theme：state 层只存偏好，egui 应用在 ui.rs logic()（ui-style.md §5）
            if old.theme != new_settings.theme {
                st.settings.theme = new_settings.theme;
                changed = true;
            }
            (changed, autostart_enabled_changed)
        };
        if !changed {
            return Ok(());
        }
        let latest = self.read_state().settings.clone();
        if let Err(e) = self.persist().await {
            // F5：失败就地置位（设置弹窗底部红字源），状态栏经 UI spawn 位
            // err.set 兜底；返回 Err 口径不变
            let msg = format!("config 保存失败: {e:#}");
            self.write_state().settings_save_error = Some(msg.clone());
            return Err(msg);
        }
        let _ = self.settings_tx.send(latest.clone());
        if autostart_enabled_changed {
            let enabled = latest.autostart;
            let runner = self.autostart_runner;
            let r = self
                .tokio
                .spawn_blocking(move || runner(enabled))
                .await
                .unwrap_or_else(|e| Err(e.to_string()));
            if let Err(e) = r {
                // F5：同上，失败就地置位（settings 已持久化不回滚开关，文案保留该语义）
                let msg = format!("开机自启切换失败（settings 已保存）: {e}");
                self.write_state().settings_save_error = Some(msg.clone());
                return Err(msg);
            }
        }
        // F5：任意保存成功清除（r2-I-4 分源——settings_save_error 生命周期
        // 收口于此；hotkey_error 自有生命周期不在此触碰）
        self.write_state().settings_save_error = None;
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

/// 启动时自启期望状态调和（settings.autostart 为唯一真源，防 schtasks 被
/// 外部删掉）：读已持久化的 settings.autostart，经 autostart_runner（DI 缝，
/// e68f8ee I4 先例）幂等对齐 schtasks；失败写 settings_save_error 反馈
/// （startup-silence-fixes I2/D3/D4——与手动切换失败同字段同落点，文案
/// 「调和失败」区分手动「切换失败」，join 失败归并同前缀），原日志两行
/// 保留（日志与 UI 双通道）。
pub(crate) async fn reconcile_autostart(app: &App) {
    let desired = {
        let st = app.read_state();
        st.settings.autostart
    };
    let runner = app.autostart_runner;
    // 幂等：任务不存在时的删除视为成功（ensure_schtasks_ok 容错）
    let r = app.tokio.spawn_blocking(move || runner(desired)).await;
    match r {
        Ok(Ok(())) => {}
        Ok(Err(e)) => {
            log::warn!("自启状态调和失败: {e:#}");
            // I2 反馈接线（D4 文案逐字）：settings 已持久化，与手动切换失败
            // 同字段同落点（设置弹窗底部），wake 唤醒 UI（热键先例 main.rs
            // write+wake）；成功路径不清除（清除语义收口在 update_settings）
            let msg = format!("开机自启状态调和失败（settings 已保存）: {e}");
            app.write_state().settings_save_error = Some(msg);
            app.waker.wake();
        }
        Err(e) => {
            log::warn!("自启调和任务 join 失败: {e}");
            let msg = format!("开机自启状态调和失败（settings 已保存）: {e}");
            app.write_state().settings_save_error = Some(msg);
            app.waker.wake();
        }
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
        App::new(
            config,
            tokio::runtime::Handle::current(),
            tx,
            crate::remote::new_client(),
        )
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
            deleted_at_ms: None,
            last_refresh_error: None,
        }
    }

    /// 测试默认走 GUI 同款 Ask 策略（冲突语义测试另用 Overwrite 断言）
    fn ask() -> apply::ConflictPolicy {
        apply::ConflictPolicy::Ask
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
        assert!(
            !testutil::read_hosts().contains("127.0.0.1 dev.local"),
            "关闭后映射消失"
        );
        assert!(
            testutil::read_hosts().contains(crate::hosts::MANAGED_START),
            "空体区块保留标记"
        );
        // 不存在的条目
        assert!(app.flip_entry("nope").await.is_err());
    }

    #[tokio::test]
    async fn t_update_entry_partial() {
        let _g = testutil::io_lock();
        testutil::write_hosts("127.0.0.1 localhost\n");
        let mut e = local("r", "remote", false, "");
        e.kind = EntryKind::Remote;
        e.url = Some("http://x.test/hosts".to_string());
        e.refresh_interval_sec = Some(3600);
        e.last_refresh_ms = Some(1234);
        let app = app_with(vec![e]);

        // 非法 url → 拒绝且不改状态
        let err = app
            .update_entry("r", None, Some("ftp://x".into()), None, ask())
            .await
            .unwrap_err();
        assert!(err.contains("http"));
        assert_eq!(
            app.read_state().entries[0].url.as_deref(),
            Some("http://x.test/hosts"),
            "非法请求不得污染状态"
        );
        // 非法间隔 / 空标题 → 拒绝
        assert!(
            app.update_entry("r", None, None, Some(Some(30)), ask())
                .await
                .is_err()
        );
        assert!(
            app.update_entry("r", Some("   ".into()), None, None, ask())
                .await
                .is_err()
        );
        // 部分更新：只传 title → url/interval/last_refresh 不动（title 通吃 kind）
        app.update_entry("r", Some("renamed".into()), None, None, ask())
            .await
            .unwrap();
        let st = app.read_state();
        assert_eq!(st.entries[0].title, "renamed");
        assert_eq!(st.entries[0].url.as_deref(), Some("http://x.test/hosts"));
        assert_eq!(st.entries[0].last_refresh_ms, Some(1234));
        drop(st);
        // url 变更 → last_refresh_ms 清空（30s 补拉新地址语义）
        app.update_entry("r", None, Some("https://y.test/h".into()), None, ask())
            .await
            .unwrap();
        let st = app.read_state();
        assert_eq!(st.entries[0].url.as_deref(), Some("https://y.test/h"));
        assert_eq!(
            st.entries[0].last_refresh_ms, None,
            "url 变更清 last_refresh_ms"
        );
        drop(st);
        // url 未变（同值）→ last_refresh_ms 保留
        app
            .update_entry("r", None, None, Some(Some(120)), ask())
            .await
            .unwrap();
        let e0 = &app.read_state().entries[0];
        assert_eq!(e0.refresh_interval_sec, Some(120));
    }

    #[tokio::test]
    async fn t_update_entry_local_rejects_url_fields() {
        let _g = testutil::io_lock();
        testutil::write_hosts("127.0.0.1 localhost\n");
        let app = app_with(vec![local("l", "dev", false, "127.0.0.1 a")]);
        // local 条目传 url/interval → 拒绝
        assert!(
            app.update_entry("l", None, Some("http://x.test".into()), None, ask())
                .await
                .unwrap_err()
                .contains("remote")
        );
        // 不存在的条目
        assert!(
            app.update_entry("nope", Some("t".into()), None, None, ask())
                .await
                .is_err()
        );
    }

    /// update_entry interval 三态（ue-feedback-chain A1，断言先行三步法）：
    /// Some(Some)=设置 / None=跳过 / Some(None)=显式清空（C1 根治——GUI「关闭」
    /// 与 MCP null 同根治愈）。T1a 机械中间态下 Some(None) 被忽略 → 末段断言
    /// 跑红（清空不生效，语义失败非编译错），T1c 转终态后转绿
    #[tokio::test]
    async fn t_update_entry_interval_three_state() {
        let _g = testutil::io_lock();
        testutil::write_hosts("127.0.0.1 localhost\n");
        let mut e = local("r", "remote", false, "");
        e.kind = EntryKind::Remote;
        e.url = Some("http://x.test/hosts".to_string());
        e.refresh_interval_sec = Some(3600);
        let app = app_with(vec![e]);
        let interval_of = |app: &App| {
            app.read_state()
                .entries
                .iter()
                .find(|e| e.id == "r")
                .unwrap()
                .refresh_interval_sec
        };
        // Some(Some(120)) → 设置
        app.update_entry("r", None, None, Some(Some(120)), ask())
            .await
            .unwrap();
        assert_eq!(interval_of(&app), Some(120), "Some(Some) 应设置间隔");
        // None → 跳过（patch 语义：未提供不动）
        app.update_entry("r", None, None, None, ask()).await.unwrap();
        assert_eq!(interval_of(&app), Some(120), "None 应跳过不动");
        // Some(None) → 显式清空（关闭自动刷新）
        app.update_entry("r", None, None, Some(None), ask())
            .await
            .unwrap();
        assert_eq!(
            interval_of(&app),
            None,
            "Some(None) 应显式清空间隔（关闭自动刷新）"
        );
    }

    /// interval 上限（2026-11-20 代码质量加固批 A2，断言先行）：add_entry/
    /// update_entry 超 365 天（31_536_001）→ Err（旧实现静默接受 → is_due
    /// `*1000` 溢出 panic / 负 cast 高频刷新双态可达）；边界 31_536_000 接受
    #[tokio::test]
    async fn t_refresh_interval_upper_bound() {
        let _g = testutil::io_lock();
        testutil::write_hosts("127.0.0.1 localhost\n");
        let app = app_with(vec![]);
        // add_entry 超限 → Err（红跑点：旧实现接受并落库）
        let err = app
            .add_entry(
                "huge".into(),
                EntryKind::Remote,
                None,
                Some("http://x.test/hosts".into()),
                Some(MAX_REFRESH_INTERVAL_SEC + 1),
                false,
                ask(),
            )
            .await
            .unwrap_err();
        assert!(err.contains("365"), "超限报错应说明 365 天上限: {err}");
        // 边界 31_536_000（恰 365 天）→ 接受
        let (e, _) = app
            .add_entry(
                "edge".into(),
                EntryKind::Remote,
                None,
                Some("http://x.test/hosts".into()),
                Some(MAX_REFRESH_INTERVAL_SEC),
                false,
                ask(),
            )
            .await
            .unwrap();
        assert_eq!(e.refresh_interval_sec, Some(MAX_REFRESH_INTERVAL_SEC));
        // update_entry 超限 → Err 且状态不被污染
        let err = app
            .update_entry(
                &e.id,
                None,
                None,
                Some(Some(MAX_REFRESH_INTERVAL_SEC + 1)),
                ask(),
            )
            .await
            .unwrap_err();
        assert!(err.contains("365"), "超限报错应说明 365 天上限: {err}");
        assert_eq!(
            app.read_state().entries[0].refresh_interval_sec,
            Some(MAX_REFRESH_INTERVAL_SEC),
            "超限请求不得污染状态"
        );
    }

    #[tokio::test]
    async fn t_add_entry_on_semantics() {
        // add_entry 的 on 由调用方定：GUI 传 true（新建即生效）、MCP 传 false（契约）
        let _g = testutil::io_lock();
        testutil::write_hosts("127.0.0.1 localhost\n");
        let app = app_with(vec![]);
        let (on_entry, _) = app
            .add_entry(
                "gui".into(),
                EntryKind::Local,
                Some("127.0.0.1 gui.local".into()),
                None,
                None,
                true,
                ask(),
            )
            .await
            .unwrap();
        assert!(on_entry.on);
        assert!(
            testutil::read_hosts().contains("127.0.0.1 gui.local"),
            "on=true 新建即渲染进区块"
        );
        let (off_entry, _) = app
            .add_entry(
                "mcp".into(),
                EntryKind::Local,
                Some("127.0.0.1 mcp.local".into()),
                None,
                None,
                false,
                ask(),
            )
            .await
            .unwrap();
        assert!(!off_entry.on);
        assert!(
            !testutil::read_hosts().contains("127.0.0.1 mcp.local"),
            "on=false 不渲染（MCP add_entry 契约不变）"
        );
    }

    #[tokio::test]
    async fn t_update_settings_patch_semantics() {
        let _g = testutil::io_lock();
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
            ..Default::default()
        };
        app.update_settings(snapshot).await.unwrap();
        let s = app.read_state().settings.clone();
        assert_eq!(s.mcp_port, 18500, "端口变化生效");
        assert!(s.mcp_enabled, "未变字段保持");
        assert!(!s.flush_dns_after_apply, "未变字段保持");
        assert_eq!(app.settings_tx.borrow().mcp_port, 18500, "watch 收到新值");
    }

    /// F5（A7 逻辑断言）：DI 缝注入失败桩 → update_settings 失败就地置位
    /// settings_save_error；新失败覆盖旧文案（500ms 防抖重发下以最新尝试
    /// 为准，r2-I-4）；换成功桩后再存 → 清除（「下一次任意保存成功」——
    /// 非 autostart 字段的保存同样清除）；全程不触碰 hotkey_error（分源，
    /// 热键源生命周期归热键线程）。
    #[tokio::test]
    async fn t_update_settings_save_error_lifecycle() {
        let _g = testutil::io_lock();
        let mut app = app_with(vec![]);
        app.write_state().hotkey_error = Some("热键注册失败: 已被占用".to_string());
        // 失败桩：autostart 翻转触发 runner → Err
        app.autostart_runner = |_| Err("schtasks 拒绝".to_string());
        let mut s = app.read_state().settings.clone();
        s.autostart = !s.autostart;
        let r = app.update_settings(s).await;
        assert!(r.is_err(), "失败桩应使 update_settings 返回 Err");
        assert_eq!(
            app.read_state().settings_save_error.as_deref(),
            Some("开机自启切换失败（settings 已保存）: schtasks 拒绝"),
            "失败应就地置位 settings_save_error（F5）"
        );
        // 新失败覆盖旧文案（autostart 翻回，再次触发 runner）
        app.autostart_runner = |_| Err("第二个失败".to_string());
        let mut s2 = app.read_state().settings.clone();
        s2.autostart = !s2.autostart;
        assert!(app.update_settings(s2).await.is_err());
        assert_eq!(
            app.read_state().settings_save_error.as_deref(),
            Some("开机自启切换失败（settings 已保存）: 第二个失败"),
            "新失败应覆盖旧文案"
        );
        // 分源：update_settings 全程不触碰 hotkey_error
        assert_eq!(
            app.read_state().hotkey_error.as_deref(),
            Some("热键注册失败: 已被占用"),
            "update_settings 不得干预 hotkey_error（分源，r2-I-4）"
        );
        // 成功桩：再一次任意保存（非 autostart 字段）成功 → 清除
        app.autostart_runner = |_| Ok(());
        let mut s3 = app.read_state().settings.clone();
        s3.flush_dns_after_apply = !s3.flush_dns_after_apply;
        assert!(app.update_settings(s3).await.is_ok());
        assert!(
            app.read_state().settings_save_error.is_none(),
            "下一次任意保存成功应清除 settings_save_error"
        );
        assert_eq!(
            app.read_state().hotkey_error.as_deref(),
            Some("热键注册失败: 已被占用"),
            "成功清除也只清保存源（分源）"
        );
    }

    /// startup-silence-fixes I2/A3：启动调和失败反馈接线三路径。
    /// 失败路径：runner DI 注入 Err → reconcile_autostart 置位
    /// settings_save_error（D4 文案逐字，「调和失败」前缀区分手动「切换失败」）；
    /// 成功路径：零置位；join 失败路径：runner panic → JoinError 归并同前缀
    /// （JoinError 文本含任务号，前缀断言——JoinError 归并先例同构）。
    #[tokio::test]
    async fn t_reconcile_autostart_failure_sets_save_error() {
        let _g = testutil::io_lock();
        let mut app = app_with(vec![]);
        app.autostart_runner = |_| Err("schtasks 拒绝".to_string());
        reconcile_autostart(&app).await;
        assert_eq!(
            app.read_state().settings_save_error.as_deref(),
            Some("开机自启状态调和失败（settings 已保存）: schtasks 拒绝"),
            "调和失败应置位 settings_save_error（I2/D4 文案逐字）"
        );
    }

    #[tokio::test]
    async fn t_reconcile_autostart_success_zero_set() {
        let _g = testutil::io_lock();
        let mut app = app_with(vec![]);
        app.autostart_runner = |_| Ok(());
        reconcile_autostart(&app).await;
        assert!(
            app.read_state().settings_save_error.is_none(),
            "调和成功不得置位 settings_save_error"
        );
    }

    #[tokio::test]
    async fn t_reconcile_autostart_join_error_merges_prefix() {
        let _g = testutil::io_lock();
        let mut app = app_with(vec![]);
        // runner 本体 panic → spawn_blocking join 产出 JoinError
        app.autostart_runner = |_| -> Result<(), String> { panic!("join 面桩") };
        reconcile_autostart(&app).await;
        let err = app
            .read_state()
            .settings_save_error
            .clone()
            .expect("join 失败应置位 settings_save_error");
        assert!(
            err.starts_with("开机自启状态调和失败（settings 已保存）: "),
            "join 失败应归并同前缀（JoinError 归并先例同构）: {err}"
        );
    }

    #[tokio::test]
    async fn t_delete_hard_delete() {
        // 物理删除全链（v0.5 移除回收站，ui-style.md §8.7）
        let _g = testutil::io_lock();
        testutil::write_hosts("127.0.0.1 localhost\n");
        let app = app_with(vec![local("a", "dev", true, "127.0.0.1 dev.local")]);
        app.apply_now().await; // 初始渲染（on=true 条目进区块）
        assert!(testutil::read_hosts().contains("127.0.0.1 dev.local"));

        // 删除 → hosts 区块移除、条目消失、签名不含它
        app.delete_entry("a", ask()).await.unwrap();
        assert!(
            !testutil::read_hosts().contains("127.0.0.1 dev.local"),
            "删除后移出区块"
        );
        assert!(app.read_state().entries.is_empty(), "物理删除");
        assert!(app.entries_signature().is_empty());

        // 重复删除 → 「条目不存在」
        let err = app.delete_entry("a", ask()).await.unwrap_err();
        assert!(err.contains("条目不存在"), "重复删除报错: {err}");

        // 不存在的条目
        assert!(app.delete_entry("nope", ask()).await.is_err());
    }

    #[tokio::test]
    async fn t_import_entries_batch_single_apply() {
        // 导入批量追加 + 单次 apply（ui-style.md §8.5）
        let _g = testutil::io_lock();
        testutil::write_hosts("127.0.0.1 localhost\n");
        let app = app_with(vec![]);
        let batch = vec![
            local("i1", "imported-1", true, "127.0.0.1 i1.local"),
            local("i2", "imported-2", false, "127.0.0.1 i2.local"),
        ];
        app.import_entries(batch, ask()).await.unwrap();
        let hosts = testutil::read_hosts();
        assert!(hosts.contains("127.0.0.1 i1.local"), "on=true 条目入区块");
        assert!(!hosts.contains("127.0.0.1 i2.local"));
        assert_eq!(app.read_state().entries.len(), 2);
        // 空批次 → 显式错误
        assert!(app.import_entries(vec![], ask()).await.is_err());
        // 不存在的条目操作依旧
        assert!(app.flip_entry("nope").await.is_err());
    }

    #[tokio::test]
    async fn t_settings_new_fields_patch() {
        let _g = testutil::io_lock();
        let app = app_with(vec![]);
        // clamp 单点：越界 scale 收敛到 0.8–2.0
        let s = Settings {
            ui_font_scale: 9.9,
            post_apply_cmd: Some("echo hi".into()),
            hotkey_enabled: false,
            theme: ThemePref::System,
            ..Default::default()
        };
        app.update_settings(s).await.unwrap();
        let got = app.read_state().settings.clone();
        assert_eq!(got.ui_font_scale, 2.0, "越界 scale clamp 到上限");
        assert!(!got.hotkey_enabled);
        assert_eq!(got.post_apply_cmd.as_deref(), Some("echo hi"));
        assert_eq!(got.theme, ThemePref::System);
        // 未变化 → 不持久化副作用（patch 语义对新字段同样生效）
        let before = got.clone();
        app.update_settings(before).await.unwrap();
        assert_eq!(app.read_state().settings.theme, ThemePref::System);
    }

    #[tokio::test]
    async fn t_dup_state_lifecycle() {
        // apply_now 后 dup_warnings 有值；关掉一方条目再 apply → 组消失（r5b-plan §1.5）
        let _g = testutil::io_lock();
        testutil::write_hosts("127.0.0.1 localhost\n");
        let app = app_with(vec![
            local("a", "one", true, "1.1.1.1 clash.host"),
            local("b", "two", true, "2.2.2.2 clash.host"),
        ]);
        assert!(app.read_state().dup_warnings.groups.is_empty(), "初始空报告");
        app.apply_now().await;
        {
            let st = app.read_state();
            let groups = &st.dup_warnings.groups;
            assert_eq!(groups.len(), 1, "apply 后告警随投影更新");
            assert_eq!(groups[0].hostname, "clash.host");
            assert_eq!(groups[0].participants.len(), 2);
            assert_eq!(groups[0].participants[0].entry_id, "a", "参与者按条目序");
        }
        // 关掉一方 → 下一轮 apply 告警消失
        app.flip_entry("b").await.unwrap();
        assert!(app.read_state().dup_warnings.groups.is_empty(), "flip 后立即重算");
    }

    #[tokio::test]
    async fn t_dup_conflict_skip_recomputes() {
        // 冲突跳写期间告警仍随条目更新（dup_warnings 描述条目投影而非写盘结果，
        // r5b-plan §1.3）：新增重复方 add_entry 虽 apply 失败但变更保留，参与者变 3
        let _g = testutil::io_lock();
        testutil::write_hosts("127.0.0.1 localhost\n");
        let app = app_with(vec![
            local("a", "one", true, "1.1.1.1 clash.host"),
            local("b", "two", true, "2.2.2.2 clash.host"),
        ]);
        app.apply_now().await;
        // 外部手改区块内一行 → 后续 apply 全部冲突跳写
        let hosts = testutil::read_hosts();
        std::fs::write(
            testutil::hosts_file(),
            hosts.replace("1.1.1.1 clash.host", "9.9.9.9 hacked.local"),
        )
        .unwrap();
        let err = app
            .add_entry(
                "three".into(),
                EntryKind::Local,
                Some("5.5.5.5 clash.host".into()),
                None,
                None,
                true,
                ask(),
            )
            .await
            .unwrap_err();
        assert!(err.contains("外部修改"), "冲突期 add 显式报错: {err}");
        let st = app.read_state();
        assert_eq!(st.entries.len(), 3, "add 失败但变更保留（既有失败语义）");
        assert_eq!(st.dup_warnings.groups.len(), 1);
        assert_eq!(
            st.dup_warnings.groups[0].participants.len(),
            3,
            "冲突跳写期间告警仍随条目更新"
        );
    }

    // -- ④ 区块外部修改冲突检测（r5b-plan §2.5）------------------------------

    /// 模拟外部写入者：直接改磁盘区块内一行（不经 write_hosts——快照不动）
    fn hand_edit_host_line(old: &str, new: &str) {
        let hosts = testutil::read_hosts();
        let edited = hosts.replace(old, new);
        assert_ne!(edited, hosts, "hand edit must change something");
        std::fs::write(testutil::hosts_file(), edited).unwrap();
    }

    #[tokio::test]
    async fn t_conflict_ask_skips_write() {
        let _g = testutil::io_lock();
        testutil::write_hosts("127.0.0.1 localhost\n");
        let app = app_with(vec![local("a", "dev", true, "1.1.1.1 dev.local")]);
        app.apply_now().await; // 建快照
        assert!(app.read_state().pending_conflict.is_none());

        hand_edit_host_line("1.1.1.1 dev.local", "9.9.9.9 hacked.local");

        // Ask：跳写、置位、磁盘保持手改版、ok=false 带说明
        let report = app.apply_now().await;
        assert!(!report.ok);
        assert!(report.error.as_deref().unwrap().contains("外部修改"));
        let pc = app.read_state().pending_conflict.clone().expect("应置位");
        assert!(
            pc.expected_block
                .as_deref()
                .unwrap()
                .contains("# [dev] begin"),
            "expected = 上次写入区块快照"
        );
        assert!(pc.disk_block.as_deref().unwrap().contains("hacked.local"));
        assert!(
            testutil::read_hosts().contains("hacked.local"),
            "磁盘保持手改版"
        );
        // toggle 回滚（既有语义在冲突场景不回归，UE 审计 #23）
        let err = app.flip_entry("a").await.unwrap_err();
        assert!(err.contains("外部修改"));
        assert!(app.read_state().entries[0].on, "flip 失败回滚 on=true");
    }

    #[tokio::test]
    async fn t_conflict_overwrite_writes() {
        let _g = testutil::io_lock();
        testutil::write_hosts("127.0.0.1 localhost\n");
        let app = app_with(vec![local("a", "dev", true, "1.1.1.1 dev.local")]);
        app.apply_now().await;
        hand_edit_host_line("1.1.1.1 dev.local", "9.9.9.9 hacked.local");

        let report = app.apply_now_policy(apply::ConflictPolicy::Overwrite).await;
        assert!(report.ok);
        assert!(report.external_overwritten, "覆写成功必须显式回告");
        assert!(
            !testutil::read_hosts().contains("hacked.local"),
            "区块恢复为本工具渲染内容"
        );
        // 备份含手改版（兜底可回，AGENTS §4.2）
        let bak =
            std::fs::read_to_string(store::config_dir().join("hosts.bak")).unwrap();
        assert!(bak.contains("hacked.local"));
        // 收敛规则：写盘成功 → pending 清除；快照已更新 → 再 apply 无冲突
        assert!(app.read_state().pending_conflict.is_none());
        let r2 = app.apply_now_policy(apply::ConflictPolicy::Ask).await;
        assert!(r2.ok);
        assert!(app.read_state().pending_conflict.is_none());
    }

    #[tokio::test]
    async fn t_conflict_outside_free() {
        // 只改区块外内容 → 不判冲突，外部改动逐字保留（hosts-merge.md §3.5 边界）
        let _g = testutil::io_lock();
        testutil::write_hosts("127.0.0.1 localhost\n");
        let app = app_with(vec![local("a", "dev", true, "1.1.1.1 dev.local")]);
        app.apply_now().await;
        // 区块外（文件头）追加一行
        let hosts = testutil::read_hosts();
        std::fs::write(
            testutil::hosts_file(),
            format!("10.9.8.7 outside.host\n{hosts}"),
        )
        .unwrap();
        let r = app.apply_now().await; // Ask
        assert!(r.ok, "区块外改动不算冲突: {:?}", r.error);
        assert!(app.read_state().pending_conflict.is_none());
        assert!(
            testutil::read_hosts().contains("10.9.8.7 outside.host"),
            "外部改动逐字保留"
        );
    }

    #[tokio::test]
    async fn t_conflict_markers_deleted() {
        // 磁盘标记整块被删（如外部还原 hosts 备份）→ extract=None vs 快照 Some 判冲突
        //（否则 merge 会静默文末追加，恰是要防的事）
        let _g = testutil::io_lock();
        testutil::write_hosts("127.0.0.1 localhost\n");
        let app = app_with(vec![local("a", "dev", true, "1.1.1.1 dev.local")]);
        app.apply_now().await;
        std::fs::write(
            testutil::hosts_file(),
            "127.0.0.1 localhost\n9.9.9.9 restored.local\n",
        )
        .unwrap();
        let r = app.apply_now().await;
        assert!(!r.ok);
        let pc = app
            .read_state()
            .pending_conflict
            .clone()
            .expect("标记被删也是冲突");
        assert!(pc.disk_block.is_none());
        assert!(pc.expected_block.is_some());
    }

    #[tokio::test]
    async fn t_conflict_dismiss_then_clear_on_success() {
        let _g = testutil::io_lock();
        testutil::write_hosts("127.0.0.1 localhost\n");
        let app = app_with(vec![local("a", "dev", true, "1.1.1.1 dev.local")]);
        app.apply_now().await;
        hand_edit_host_line("1.1.1.1 dev.local", "9.9.9.9 hacked.local");
        app.apply_now().await; // conflict pending
        app.write_state().conflict_dismissed = true;

        // dismissed：再 apply 仍跳写、dismissed 不被冲突路径清掉（幂等不重弹）
        let r = app.apply_now().await;
        assert!(!r.ok);
        {
            let st = app.read_state();
            assert!(st.pending_conflict.is_some());
            assert!(st.conflict_dismissed, "冲突跳写不清 dismissed");
        }
        // 覆盖重写成功 → pending 与 dismissed 一并清除（单一收敛规则）
        let r2 = app.apply_now_policy(apply::ConflictPolicy::Overwrite).await;
        assert!(r2.ok);
        let st = app.read_state();
        assert!(st.pending_conflict.is_none() && !st.conflict_dismissed);
    }

    #[tokio::test]
    async fn t_conflict_import_resolves() {
        let _g = testutil::io_lock();
        testutil::write_hosts("127.0.0.1 localhost\n");
        let app = app_with(vec![local("a", "dev", false, "1.1.1.1 dev.local")]);
        app.apply_now().await; // 空体区块建快照
        hand_edit_host_line("# --- RUST_SWITCHHOSTS_CONTENT_END ---", "9.9.9.9 hacked.local\n# --- RUST_SWITCHHOSTS_CONTENT_END ---");
        let r = app.apply_now().await;
        assert!(!r.ok);
        let disk = app
            .read_state()
            .pending_conflict
            .as_ref()
            .unwrap()
            .disk_block
            .clone()
            .expect("区块被手改应含内容");

        let title = "导入自系统 hosts 测试";
        let content = crate::hosts::strip_all_marker_lines(&disk);
        let (report, _) = app
            .resolve_conflict_import(title.into(), content)
            .await
            .unwrap();
        assert!(report.ok);
        let st = app.read_state();
        assert!(st.pending_conflict.is_none(), "导入成功收敛清除");
        let imported = st
            .entries
            .iter()
            .find(|e| e.title == title)
            .expect("新条目存在");
        assert!(imported.on && imported.content.contains("9.9.9.9 hacked.local"));
        assert!(
            !imported.content.contains("RUST_SWITCHHOSTS_CONTENT"),
            "标记行已剥"
        );
        let hosts = testutil::read_hosts();
        assert!(
            hosts.contains("# [导入自系统 hosts 测试] begin"),
            "导入条目按本工具条目渲染进区块"
        );
        assert!(hosts.contains("9.9.9.9 hacked.local"), "外部映射经条目保留");
    }

    #[tokio::test]
    async fn t_conflict_quit_ask_skips_write() {
        // 退出 flush 冲突跳写：persist 先行不丢编辑稿，hosts 保持外部版（r5b-plan §2.3）
        let _g = testutil::io_lock();
        testutil::write_hosts("127.0.0.1 localhost\n");
        let app = app_with(vec![local("a", "dev", true, "1.1.1.1 dev.local")]);
        app.apply_now().await;
        hand_edit_host_line("1.1.1.1 dev.local", "9.9.9.9 hacked.local");
        app.set_entry_content_sync("a", "8.8.8.8 dev.local".into()); // 编辑稿入 state

        let (persist_r, apply_err) = app.flush_and_apply_sync();
        assert!(persist_r.is_ok());
        assert!(apply_err.unwrap().contains("外部修改"), "退出冲突跳写显式上抛");
        assert!(
            testutil::read_hosts().contains("hacked.local"),
            "hosts 保持外部版"
        );
        // 编辑稿已 persist 进 config.json（跳写不丢数据）
        let cfg = std::fs::read_to_string(store::config_path()).unwrap();
        assert!(cfg.contains("8.8.8.8 dev.local"));
    }

    #[test]
    fn t_theme_pref_serde_compat() {
        // 旧 config.json 无 theme 字段 → serde default = Dark；新字段序列化为小写字符串
        let s: Settings = serde_json::from_str(
            r#"{"mcp_enabled":true,"mcp_port":17877,"flush_dns_after_apply":true,"autostart":false}"#,
        )
        .unwrap();
        assert_eq!(s.theme, ThemePref::Dark);
        assert_eq!(
            serde_json::to_string(&ThemePref::System).unwrap(),
            "\"system\""
        );
        // 各合法值解析 + 非法值显式报错（评审 P2-3）
        assert_eq!(
            serde_json::from_str::<ThemePref>("\"light\"").unwrap(),
            ThemePref::Light
        );
        assert_eq!(
            serde_json::from_str::<ThemePref>("\"system\"").unwrap(),
            ThemePref::System
        );
        assert!(serde_json::from_str::<ThemePref>("\"blue\"").is_err());
    }

    // -- 直写降级接线（C 组，40-acceptance §3）--------------------------------

    /// C1：apply_now_policy 透传 fallback_used 进 ApplyStatus（:504 主构造），
    /// 原子（false）与降级（true）两态各断言一次
    #[tokio::test]
    async fn t_apply_status_fallback_passthrough() {
        let _g = testutil::io_lock();
        testutil::write_hosts("127.0.0.1 localhost\n");
        let app = app_with(vec![local("a", "dev", true, "1.1.1.1 dev.local")]);
        // 原子路径：false 透传
        let report = app.apply_now().await;
        assert!(report.ok && !report.fallback_used);
        assert!(
            !app.read_state()
                .apply_status
                .as_ref()
                .expect("ApplyStatus 应已写入")
                .fallback_used,
            "原子路径 fallback_used=false 透传"
        );
        // 降级路径：true 透传
        let mut g = testutil::DenyGuard::deny_write_append(testutil::hosts_dir());
        let report = app.apply_now().await;
        assert!(report.ok && report.fallback_used, "降级成功: {:?}", report.error);
        assert!(
            app.read_state()
                .apply_status
                .as_ref()
                .expect("ApplyStatus 应已写入")
                .fallback_used,
            "降级路径 fallback_used=true 透传"
        );
        assert!(g.remove());
    }

    /// C2：能力回填自愈——原子成功回填 Atomic；直写成功回填 DirectOnly；
    /// 失败不回填（断言前先把能力态置为有值再令 apply 失败——区分「未回填」
    /// 与「回填成空」，r4-R4-M11.4）
    #[tokio::test]
    async fn t_capability_backfill() {
        let _g = testutil::io_lock();
        testutil::write_hosts("127.0.0.1 localhost\n");
        let app = app_with(vec![local("a", "dev", true, "1.1.1.1 dev.local")]);
        // 原子成功 → Atomic
        let report = app.apply_now().await;
        assert!(report.ok);
        assert_eq!(
            app.read_state().write_capability,
            Some(apply::WriteCapability::Atomic),
            "原子成功回填 Atomic"
        );
        // 直写成功 → DirectOnly
        let mut g = testutil::DenyGuard::deny_write_append(testutil::hosts_dir());
        let report = app.apply_now().await;
        assert!(report.ok && report.fallback_used);
        assert_eq!(
            app.read_state().write_capability,
            Some(apply::WriteCapability::DirectOnly),
            "直写成功回填 DirectOnly（自愈）"
        );
        assert!(g.remove());
        // 失败不回填：句柄「共享读写、不共享删除」占住 hosts → rename 失败；
        // 先置有值（DirectOnly）→ 失败后仍为 DirectOnly
        let _h = testutil::HeldHandle::open(
            &testutil::hosts_file(),
            testutil::SHARE_READ_WRITE_NO_DELETE,
        );
        app.write_state().write_capability = Some(apply::WriteCapability::DirectOnly);
        let report = app.apply_now().await;
        assert!(!report.ok, "rename 被拒不降级，显式失败");
        assert!(
            !report.fallback_used,
            "rename 失败不降级（A6a 语义在编排层）"
        );
        assert_eq!(
            app.read_state().write_capability,
            Some(apply::WriteCapability::DirectOnly),
            "失败不回填——保持置入的原值（区分「未回填」与「回填成空」）"
        );
    }

    /// C3：退出同步 flush 路径透传 fallback_used、不回填能力（能力态保持
    /// 调用前的值）
    #[tokio::test]
    async fn t_quit_flush_fallback_passthrough() {
        let _g = testutil::io_lock();
        testutil::write_hosts("127.0.0.1 localhost\n");
        let app = app_with(vec![local("a", "dev", true, "1.1.1.1 dev.local")]);
        // 能力态置 None（调用前状态），退出 flush 后应保持 None（不回填）
        app.write_state().write_capability = None;
        let (persist_r, apply_err) = app.flush_and_apply_sync();
        assert!(persist_r.is_ok(), "persist 应成功");
        assert!(apply_err.is_none(), "apply 应成功: {apply_err:?}");
        let st = app.read_state();
        assert!(
            !st.apply_status
                .as_ref()
                .expect("ApplyStatus 应已写入")
                .fallback_used,
            "fallback_used 透传（原子路径 false）"
        );
        assert_eq!(
            st.write_capability, None,
            "退出 flush 路径不回填能力"
        );
    }
}
