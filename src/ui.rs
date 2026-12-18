//! eframe 主窗口（v0.5 Fluent 2 定稿，ui-style.md §8 是唯一版式依据）：
//! 自绘无边框标题栏 + 左列（系统 hosts 卡片/工具行/过滤/条目行/设置卡片）+
//! 编辑区（local 自动生效 / remote 只读预览）+ 状态栏。
//!
//! eframe 0.38 App 形态：
//! - `logic()`：每帧调用且**窗口隐藏时也会被调用**（`Context::run_logic`）——托盘事件
//!   poll、托盘菜单同步、设置防抖提交、**local 自动生效防抖 flush**、关窗拦截、
//!   兜底重绘都放这里，托盘常驻期零 egui pass
//! - `ui()`：仅在需要重绘时调用，收根 `Ui`；标题栏/面板/弹窗都挂在其上
//!
//! 交互要点（评审钉死）：
//! - 自绘 ✕ 发 `ViewportCommand::Close` 与原生关窗走同一 `close_requested` 拦截路径
//! - `StartDrag`/`BeginResize` 必须在 `drag_started` 当帧发出（官方 caveat）
//! - 托盘唤回前先查 `minimized`（winit 对最小化窗口 focus 是 no-op）→ 先 `Minimized(false)`
//! - 条目开关统一走 `flip_entry`（写锁内原子取反）；local 正文 800ms 防抖自动
//!   persist+apply，切换条目/隐藏/弹窗打开/退出前强制 flush（ui-style.md §8.5）

use crate::state::{App, Entry, EntryKind, Settings, ThemePref};
use crate::store;
use crate::theme::{self, icon};
use crate::tray::{Tray, TrayAction};
use egui::{Context, CornerRadius, CursorIcon, Id, ResizeDirection, Sense, Vec2, ViewportCommand};
use log::error;
use std::collections::HashMap;
use std::sync::{
    Arc, Mutex as StdMutex, atomic::AtomicI64 as StdAtomicI64, atomic::Ordering as StdOrdering,
};
use std::time::{Duration, Instant};
use tray_icon::menu::MenuEvent;
use tray_icon::{MouseButton, TrayIconEvent};

/// 自动生效防抖间隔（ui-style.md §8.5：输入停顿 ~800ms 落盘）
const AUTO_APPLY_DEBOUNCE: Duration = Duration::from_millis(800);

/// local 编辑草稿三分语义：text 是用户输入，base 是草稿生成/最近输入时的正文
/// 快照，edited 是用户编辑标记——
/// 未编辑（false）：外部改文（base ≠ entry.content）→ 草稿跟随（如 MCP 改文）；
/// 编辑中/已编辑未落盘（true）：不跟随，输入为准（外部跟随失效）；
/// 编辑已收敛（text == base == entry.content）：复位 false，恢复跟随
#[derive(Clone)]
struct LocalDraft {
    text: String,
    base: String,
    /// 用户动过草稿（changed 帧）→ 外部跟随失效；落盘收敛后帧头复位
    edited: bool,
}

/// local 自动生效状态徽章（标题行 …/✓/✗，§8.5）。跨线程共享：async 写入，
/// UI 每帧读
#[derive(Clone, PartialEq)]
enum EditStatus {
    /// 落盘任务在途
    Pending,
    /// 已生效
    Applied,
    /// 落盘失败（详情状态栏）
    Failed,
}

type EditStatusMap = Arc<StdMutex<HashMap<String, EditStatus>>>;

/// 刷新间隔预设（§8.2/§8.5：预设下拉，不要自由填写；非预设旧值显示「自定义 N 秒」）
#[derive(Clone, Copy, PartialEq, Debug)]
enum IntervalChoice {
    Off,
    Min5,
    Min10,
    Min30,
    Hour1,
    Hour6,
    Hour12,
    Day,
    Week,
}

impl IntervalChoice {
    const PRESETS: [IntervalChoice; 9] = [
        IntervalChoice::Off,
        IntervalChoice::Min5,
        IntervalChoice::Min10,
        IntervalChoice::Min30,
        IntervalChoice::Hour1,
        IntervalChoice::Hour6,
        IntervalChoice::Hour12,
        IntervalChoice::Day,
        IntervalChoice::Week,
    ];

    fn label(&self) -> &'static str {
        match self {
            IntervalChoice::Off => "关闭（不自动刷新）",
            IntervalChoice::Min5 => "5 分钟",
            IntervalChoice::Min10 => "10 分钟",
            IntervalChoice::Min30 => "30 分钟",
            IntervalChoice::Hour1 => "1 小时",
            IntervalChoice::Hour6 => "6 小时",
            IntervalChoice::Hour12 => "12 小时",
            IntervalChoice::Day => "每天",
            IntervalChoice::Week => "每周",
        }
    }

    fn secs(&self) -> Option<u64> {
        match self {
            IntervalChoice::Off => None,
            IntervalChoice::Min5 => Some(300),
            IntervalChoice::Min10 => Some(600),
            IntervalChoice::Min30 => Some(1800),
            IntervalChoice::Hour1 => Some(3600),
            IntervalChoice::Hour6 => Some(21600),
            IntervalChoice::Hour12 => Some(43200),
            IntervalChoice::Day => Some(86400),
            IntervalChoice::Week => Some(604800),
        }
    }

    /// 既有值 → 预设（非预设值返回 None，UI 显示「自定义 N 秒」）
    fn from_secs(secs: Option<u64>) -> Option<IntervalChoice> {
        Self::PRESETS.into_iter().find(|c| c.secs() == secs)
    }
}

/// 刷新间隔下拉值（库 combo_box 的 alternatives 载体，change 20-api §2.1）：
/// 预设 或 非预设旧值——Custom 进项集置顶展示，点它保值（不静默改数据 §8.2）；
/// 旧值本体在 dlg.interval / dlg.interval_custom_label，下拉只表达「选中态是自定义」
#[derive(Clone, PartialEq)]
enum IntervalOpt {
    Preset(IntervalChoice),
    Custom,
}

/// 界面字号下拉值：预设百分比 或 非预设旧值（Custom 置顶，点击保值；
/// 旧值本体在 pending ui_font_scale）
#[derive(Clone, PartialEq)]
enum FontOpt {
    Preset(f32),
    Custom,
}

/// ✏ 配置弹窗（新增/编辑共用，ui-style.md §8.5）
/// 业务错误汇总槽（写入即打时间戳）：状态栏只显示 10s 内的「新鲜错误」——
/// 旧错误永驻会误导新操作（UE 审计 #22）；弹窗内回显用 peek 不过期
#[derive(Clone)]
struct ErrorSink {
    slot: Arc<StdMutex<Option<String>>>,
    at: Arc<StdMutex<Option<Instant>>>,
}

impl ErrorSink {
    fn new() -> Self {
        Self {
            slot: Arc::new(StdMutex::new(None)),
            at: Arc::new(StdMutex::new(None)),
        }
    }
    fn set(&self, msg: String) {
        *self.slot.lock().expect("last_error") = Some(msg);
        *self.at.lock().expect("last_error_at") = Some(Instant::now());
    }
    /// 仅取 10s 内的错误（状态栏展示）
    fn fresh(&self) -> Option<String> {
        let at = *self.at.lock().expect("last_error_at");
        let slot = self.slot.lock().expect("last_error").clone();
        match (at, slot) {
            (Some(t), Some(m)) if t.elapsed() < std::time::Duration::from_secs(10) => Some(m),
            _ => None,
        }
    }
}

struct EditDialog {
    /// None = 新建；Some = 编辑目标 id
    edit_id: Option<String>,
    title: String,
    kind: EntryKind,
    url: String,
    /// 弹窗持有的刷新间隔（秒；None=关闭）；非预设旧值经 custom_label 展示
    interval: Option<u64>,
    interval_custom_label: Option<String>,
    error: Option<String>,
    /// 保存进行中（update_entry/add_entry 异步期禁用保存钮，结果经 edit_save_result 回传）
    save_in_flight: bool,
}

/// 🗑 删除确认弹窗（§8.5：删除后不可恢复）。库 ContentDialog 点击必关模型：
/// open 持态供退场写回检测（库自收敛，零外部写）；双发防护上移 UiApp
/// delete_in_flight（r1-C1.5），失败反馈走 last_error 状态栏（30-spec §3）
struct DeleteConfirm {
    id: String,
    title: String,
    /// 确认框上下文摘要（R5 UE #7）：同名/相似标题不可分辨——类型 + URL 或
    /// 行数一行说清「删的是哪个、删了会发生什么」
    summary: String,
    open: bool,
}

/// 导入错误弹窗包装（20-api §4）：text = 错误文案快照 + open 持态（库
/// ContentDialog 退场写回检测；ImportErrorUi 自排除 hold 防退场窗口内第二
/// 错误被写回链吞没，r5-M-r5-3）
struct ImportErrorUi {
    text: String,
    open: bool,
}

/// 导入预览弹窗包装（20-api §4）：ImportParse 在 store.rs（本 change 零触碰，
/// r2-I-r2-2）——open 持态 + 打开抑制门（兄弟开着不调库不写回不收敛，
/// r3-I-r3-3）+ poll_import_parse 自排除 hold（r7-I-r7-1）
struct ImportPreviewUi {
    parse: crate::store::ImportParse,
    open: bool,
}

/// 列表行投影（R3 性能 P2#12）：每帧只拷行绘制所需字段，条目正文不进 UI 帧
struct RowVm {
    id: String,
    title: String,
    kind: EntryKind,
    on: bool,
}

/// 「验证解析」单行结果（r5b-plan §3.2）
#[derive(Clone)]
struct VerifyRow {
    hostname: String,
    expected: Vec<String>,
    verdict: crate::resolve::Verdict,
}

/// 验证结果面板状态（按条目 id 键控——切换条目即隐藏，不跨条目保留陈旧结果）
#[derive(Clone)]
struct VerifyState {
    entry_id: String,
    rows: Vec<VerifyRow>,
    /// 主机名 >50 截断提示
    truncated_note: Option<String>,
}

/// 系统 hosts 只读缓存状态（R3 P2#8）：Loading/Failed 哨兵杜绝读失败后每帧
/// 重拉刷屏；Failed 内联展示 + 手动重试。失效走 apply_status.at_ms 比对
/// （P2#7：GUI flip/编辑/导入与 MCP apply_hosts 同汇 apply_now，一处比对全覆盖）。
/// Loaded 预存行数/字节数（标题行统计不逐帧扫描），正文渲染持锁不克隆（性能）
enum SysHostsCache {
    Unloaded,
    Loading,
    Failed(String),
    Loaded {
        content: String,
        line_count: usize,
        bytes: usize,
    },
}

/// 窗口隐藏到托盘后的托盘 tooltip（✕ / Alt+Shift+S 两分支共用，R3 P2#4）；
/// 唤回窗口时恢复为项目名
const TRAY_HIDDEN_TIP: &str = "rust-switchhosts — 已驻留托盘，左键图标或 Alt+Shift+S 唤回";

pub struct UiApp {
    app: App,
    /// 托盘句柄（None = headless 快照宿主，kittest build_eframe 无托盘环境）
    tray: Option<Tray>,
    /// 托盘菜单项 id 字符串 → entry id（托盘菜单重建后刷新）
    id_map: HashMap<String, String>,
    /// 上次托盘菜单重建时的条目签名
    last_signature: String,
    /// toggle 失败等导致菜单勾选态与真实状态脱钩时强制重建（评审 P2）
    selected_id: Option<String>,
    /// local 可编辑草稿（自动生效前持有用户输入）
    drafts: HashMap<String, LocalDraft>,
    /// 自动生效防抖：id → 最近编辑时刻（logic() 800ms 到期 flush）
    pending_flush: HashMap<String, Instant>,
    /// 自动生效状态徽章（async 写 / UI 读）
    edit_status: EditStatusMap,
    show_settings: bool,
    /// 设置窗口 pending（防抖：拖拽端口时每帧都变，合并 500ms 提交一次）
    pending_settings: Option<(Settings, Instant)>,
    /// ✏ 配置弹窗（新增/编辑共用）
    edit_dialog: Option<EditDialog>,
    /// 🗑 删除确认弹窗
    delete_confirm: Option<DeleteConfirm>,
    /// 删除结果回传（async → logic 消费：成功关弹窗，失败红字留弹窗）
    delete_result: Arc<StdMutex<Option<(String, Option<String>)>>>,
    /// ✏ 保存结果回传（async → logic 消费：成功关弹窗自动选中，失败红字留弹窗 §8.5）
    edit_save_result: Arc<StdMutex<Option<(String, Option<String>)>>>,
    /// 导入预览（Some = 显示确认弹窗；§8.5 双格式）——包装结构持态（open 供
    /// ContentDialog 退场写回检测，20-api §4）
    import_preview: Option<ImportPreviewUi>,
    /// 导入文件级错误（>10MB/非 UTF-8/非归档 JSON）——弹窗呈现而非只进状态栏
    ///（UE 审计 #10：选完文件界面毫无动静 = 「点击没反应」重灾区）
    import_error: Arc<StdMutex<Option<String>>>,
    /// 导入错误弹窗（logic 从 import_error 消费置入，Some = 显示）
    import_error_ui: Option<ImportErrorUi>,
    /// 冲突模态渲染门（20-api §3 D9：与库 open 值分离——清零信号只认
    /// 「传入 true 且库写回 false」的转换帧，r2-C-r2-1）
    conflict_modal_open: bool,
    /// 本门周期出现过 Some(_) 路由的跨帧记录（r3-I-r3-1）——门开帧复位、
    /// 路由帧置位、门清零帧随门复位；程序关闭触发 = !routed && pending-None
    ///（禁止 dismissed/in_flight/error 推断——失败在退场窗口内快速送达时
    /// 三者组合与「从未路由」不可区分，推断会把 stamp 孤儿复活）
    conflict_routed: bool,
    /// 门周期内容缓存 + 代际见证（r3-I-r3-4/r4-C-r4-1）：门开帧随 pending
    /// 置入、门清零帧不清（留作代际见证下次门开帧覆盖）、门开期间代际检查
    /// 点刷新——退场窗口内 state 层可能已清 pending，content 一律从缓存渲染
    conflict_info_cache: Option<crate::state::ConflictInfo>,
    /// 检测事件见证（r5-I-r5-2）：draw 每帧 `|= pending.is_none()`（观察
    /// None 即置位、Some 帧不清）——代际身份 = 「内容≠cache || 经 None→
    /// 再 Some」；清零两处 = 门开成功帧 + 代际检查命中新代随 cache 刷新
    conflict_saw_pending_none: bool,
    /// 删除动作在途（双发防护，r1-C1.5）：spawn 置位 / poll 消费清；
    /// 行内 🗑 add_enabled(!delete_in_flight) 防 async 窗口期再删/再开
    delete_in_flight: bool,
    /// 首启自动 apply 幂等标记（每会话一次，UE 审计 #1）
    startup_apply_done: bool,
    show_export: bool,
    /// 导出浮层锚点 = 触发按钮 left_bottom（R3 视觉审计 P1：浮层默认位置压标题栏
    /// 且与触发按钮无关联；每帧点击时刷新）
    export_anchor: Option<egui::Pos2>,
    elevated: bool,
    /// 最近业务错误（apply 失败/刷新失败/设置失败等，带时间戳 10s 新鲜期 §8.5）
    last_error: ErrorSink,
    /// 非错误类通知（导出成功等），状态栏蓝色展示
    last_info: Arc<StdMutex<Option<String>>>,
    /// 进行中的手动 remote 刷新（条目 id 集合；按钮防重 + 进行态显示 §8.4）
    refreshing: Arc<StdMutex<std::collections::HashSet<String>>>,
    /// toggle 失败 → muda 菜单勾选已本地翻转而 state 未变 → 强制重建托盘菜单
    tray_dirty_flag: Arc<StdMutex<bool>>,
    /// flip 失败的条目（id + 时刻；行内 3s 红边警示，UE 审计 #23）
    flip_failed: Arc<StdMutex<Option<(String, std::time::Instant)>>>,
    /// 冲突模态动作进行中（覆盖重写/导入异步期禁用按钮，防双发）
    conflict_in_flight: bool,
    /// 冲突模态 expected 折叠自管状态：模态 Area id 每帧新（egui 0.38 Modal 无
    /// 固定 id 通道），CollapsingHeader 的 id_salt 相对父 id → 开合态跨帧不保持，
    /// 自管字段补保持
    conflict_expected_open: bool,
    /// 冲突模态动作失败红字（async 经 conflict_result 回传；pending 清除即复位）
    conflict_action_error: Option<String>,
    /// 冲突模态动作结果回传（Some=错误文案；成功时 pending 由 state 层收敛清除，
    /// 模态自动消失，无需回传）
    conflict_result: Arc<StdMutex<Option<String>>>,
    /// 「验证解析」进行中（全局单飞防重；值=正在验证的条目 id，行内 spinner 归属）
    verify_in_flight: Arc<StdMutex<Option<String>>>,
    /// 验证结果面板（✕ 关闭即取 None；条目 id 键控切换即隐藏）
    verify_result: Arc<StdMutex<Option<VerifyState>>>,
    /// 左侧列表过滤框（大小写不敏感子串：标题/内容/url；仅作用于条目行 §8.4）
    filter: String,
    /// 全局热键触发标志（win.rs 线程置位，logic() swap 消费）
    hotkey_flag: Arc<std::sync::atomic::AtomicBool>,
    /// 窗口可见性自持（#3655：不依赖 ViewportInfo；热键 toggle 依据）
    window_visible: bool,
    /// 新建成功后待选中的条目 id（async → logic 消费，「自动选中」§8.5）
    pending_select: Arc<StdMutex<Option<String>>>,
    /// 已应用到 egui 的主题偏好（logic() 与 settings.theme 比较做热切换）
    applied_theme: ThemePref,
    /// 「系统 hosts」只读视图（§8.4 卡片入口；None = 未加载/加载中）
    show_system_hosts: bool,
    system_hosts_cache: Arc<StdMutex<SysHostsCache>>,
    /// 缓存正文对应的 apply_status.at_ms（P2#7：apply 成功且 at_ms 前进 → 失效重读）；
    /// Atomic 因 async 读完成回写（spawn 闭包不可借 &mut self）
    sys_hosts_cache_at: Arc<StdAtomicI64>,
}

/// ThemePref → egui 偏好（state 层无 egui 类型依赖）
fn to_theme_preference(p: ThemePref) -> egui::ThemePreference {
    match p {
        ThemePref::Dark => egui::ThemePreference::Dark,
        ThemePref::Light => egui::ThemePreference::Light,
        ThemePref::System => egui::ThemePreference::System,
    }
}

/// 图标+文字混排（Proportional 族：PUA 码位经字体链命中 MDL2，拉丁走 Segoe/Inter，
/// ui-style.md §8.1；图标**不得**放进 ui-bold 等命名字体族）
fn icon_label(glyph: char, text: &str, size: f32) -> egui::RichText {
    let s = if text.is_empty() {
        glyph.to_string()
    } else {
        format!("{glyph} {text}")
    };
    egui::RichText::new(s)
        .size(size)
        .family(egui::FontFamily::Proportional)
}

/// 弱化提示/元信息统一 Small 12 档（ui-style.md §8.4 meta 字号句，§2.3 ramp
/// 正用；10-ui §2 逐处枚举表收编位共用）——weak 色语义保持（原 ui.weak）
fn weak_small(text: impl Into<String>) -> egui::RichText {
    egui::RichText::new(text.into())
        .weak()
        .text_style(egui::TextStyle::Small)
}

/// 左列列表空态种类（ui-style.md §8.4 过滤空态判据树，10-ui §3；按序短路）
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum ListEmptyState {
    /// 分支④：过滤词为空 → 无空态（逐行渲染）
    None,
    /// 分支③：过滤词非空有命中 → `{shown}/{total} 条` 计数行
    Count,
    /// 分支②：过滤词非空零命中 → 两行（主行带 {echo} 回显 + Small 次行）
    NoMatch,
    /// 分支①：无条目（不论过滤词，短路优先）→ 单行引导
    NoEntries,
}

/// 判据树纯函数（按序短路）：total==0 不论过滤词 → NoEntries；过滤词
/// （trim 后）空 → None；有过滤词按命中数分 NoMatch/Count
fn list_empty_state(total: usize, shown: usize, filter: &str) -> ListEmptyState {
    if total == 0 {
        ListEmptyState::NoEntries
    } else if filter.trim().is_empty() {
        ListEmptyState::None
    } else if shown == 0 {
        ListEmptyState::NoMatch
    } else {
        ListEmptyState::Count
    }
}

/// 过滤词回显单行化（10-ui §3 回显形态约束）：trim → 换行折叠为空格 →
/// 超 20 字符截断加 `…`（防多行/超长撑爆单行 Label；引号不做处理）
fn filter_echo(filter: &str) -> String {
    const ECHO_MAX_CHARS: usize = 20;
    let trimmed = filter.trim();
    // 换行折叠为空格：按换行族（\r\n / \n / \r）切分，空段滤掉（连续换行
    // 不产生双空格），再以单空格接回
    let single_line = trimmed
        .split(['\r', '\n'])
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    // 超 20 字符截断（按字符计数，中文不双计），恰好 20 不截
    if single_line.chars().count() > ECHO_MAX_CHARS {
        format!("{}…", single_line.chars().take(ECHO_MAX_CHARS).collect::<String>())
    } else {
        single_line
    }
}

fn fmt_ms(ms: i64) -> String {
    chrono::DateTime::from_timestamp_millis(ms)
        .map(|t| {
            t.with_timezone(&chrono::Local)
                .format("%Y-%m-%d %H:%M:%S")
                .to_string()
        })
        .unwrap_or_else(|| "从未".to_string())
}

/// 重名段 hover 明细（r5b-plan §1.4）：首个参与者 = 条目序在前 = 实际生效者
fn dup_tooltip(report: &crate::hosts::DuplicateReport) -> String {
    let mut tip = String::new();
    for g in &report.groups {
        let Some(p0) = g.participants.first() else {
            continue;
        };
        let mut line = format!("{} — 生效:「{}」({})", g.hostname, p0.title, p0.ip);
        for p in &g.participants[1..] {
            line.push_str(&format!("；被压:「{}」({})", p.title, p.ip));
        }
        tip.push_str(&line);
        tip.push('\n');
    }
    if report.truncated > 0 {
        tip.push_str(&format!("…另有 {} 组未列出", report.truncated));
    }
    tip.trim_end().to_string()
}

/// 编辑区标题行下的跨条目重名内联文案（r5b-plan §1.4；条目级 >3 组只列前 3，
/// 完整明细走状态栏 hover）。None = 本条目不参与任何重复组
fn dup_warning_line(report: &crate::hosts::DuplicateReport, entry_id: &str) -> Option<String> {
    let mut mine: Vec<&crate::hosts::DuplicateGroup> = report
        .groups
        .iter()
        .filter(|g| g.participants.iter().any(|p| p.entry_id == entry_id))
        .collect();
    if mine.is_empty() {
        return None;
    }
    const MAX_SHOW: usize = 3;
    let total = mine.len();
    mine.truncate(MAX_SHOW);
    let mut parts: Vec<String> = Vec::new();
    for g in mine {
        let p0 = &g.participants[0];
        if p0.entry_id == entry_id {
            let others: Vec<String> = g.participants[1..]
                .iter()
                .map(|p| format!("「{}」", p.title))
                .collect();
            parts.push(format!(
                "{}（本条目生效，压制 {}）",
                g.hostname,
                others.join("、")
            ));
        } else {
            parts.push(format!("{}（被「{}」压制）", g.hostname, p0.title));
        }
    }
    let mut s = format!("跨条目重名：{}", parts.join("、"));
    if total > MAX_SHOW {
        s.push_str(&format!("…等 {total} 组"));
    }
    s.push_str("——列表顺序在前者生效");
    Some(s)
}

/// 导入文件读取的跨任务通道（rfd/读文件在 spawn_blocking，解析在 UI 线程持锁做，
/// 需要 existing_ids）
static IMPORT_PENDING: StdMutex<Option<(String, String)>> = StdMutex::new(None);

impl UiApp {
    pub fn new(
        app: App,
        hotkey_flag: Arc<std::sync::atomic::AtomicBool>,
        ctx: &Context,
    ) -> anyhow::Result<Self> {
        // 托盘（须主线程，eframe AppCreator 内；失败显式报错不静默降级）
        let tray = Tray::new()?;
        let id_map = tray.rebuild_menu(&app);
        Self::new_common(app, hotkey_flag, ctx, Some(tray), id_map)
    }

    /// 快照测试宿主（kittest `build_eframe`）：无托盘（测试进程不建托盘）、
    /// 不装系统字体（AGENTS.md §6.1 确定性规则——字体安装职责归 main 启动序）
    #[cfg(test)]
    pub fn new_headless(
        app: App,
        hotkey_flag: Arc<std::sync::atomic::AtomicBool>,
        ctx: &Context,
    ) -> anyhow::Result<Self> {
        Self::new_common(app, hotkey_flag, ctx, None, HashMap::new())
    }

    fn new_common(
        app: App,
        hotkey_flag: Arc<std::sync::atomic::AtomicBool>,
        ctx: &Context,
        tray: Option<Tray>,
        id_map: HashMap<String, String>,
    ) -> anyhow::Result<Self> {
        // 主题安装（ui-style.md §8.1，setup 阶段完成避免首帧闪烁）：
        // 深浅双 Style → 按 settings 偏好生效；系统 Segoe/MDL2 字体链由
        // main 启动序安装（快照测试不装，保持内置字体确定性）
        theme::install_styles(ctx);
        let applied_theme = app.read_state().settings.theme;
        theme::apply_preference(ctx, to_theme_preference(applied_theme));

        let signature = app.entries_signature();
        // 初始选中第一个条目
        let selected_id = app.read_state().entries.iter().next().map(|e| e.id.clone());
        Ok(Self {
            app,
            tray,
            id_map,
            last_signature: signature,
            selected_id,
            drafts: HashMap::new(),
            pending_flush: HashMap::new(),
            edit_status: Arc::new(StdMutex::new(HashMap::new())),
            show_settings: false,
            pending_settings: None,
            edit_dialog: None,
            delete_confirm: None,
            delete_result: Arc::new(StdMutex::new(None)),
            edit_save_result: Arc::new(StdMutex::new(None)),
            import_preview: None,
            import_error: Arc::new(StdMutex::new(None)),
            import_error_ui: None,
            conflict_modal_open: false,
            conflict_routed: false,
            conflict_info_cache: None,
            conflict_saw_pending_none: false,
            delete_in_flight: false,
            startup_apply_done: false,
            show_export: false,
            export_anchor: None,
            elevated: crate::win::is_elevated(),
            last_error: ErrorSink::new(),
            last_info: Arc::new(StdMutex::new(None)),
            refreshing: Arc::new(StdMutex::new(std::collections::HashSet::new())),
            tray_dirty_flag: Arc::new(StdMutex::new(false)),
            flip_failed: Arc::new(StdMutex::new(None)),
            conflict_in_flight: false,
            conflict_expected_open: false,
            conflict_action_error: None,
            conflict_result: Arc::new(StdMutex::new(None)),
            verify_in_flight: Arc::new(StdMutex::new(None)),
            verify_result: Arc::new(StdMutex::new(None)),
            filter: String::new(),
            hotkey_flag,
            window_visible: true,
            pending_select: Arc::new(StdMutex::new(None)),
            applied_theme,
            show_system_hosts: false,
            system_hosts_cache: Arc::new(StdMutex::new(SysHostsCache::Unloaded)),
            sys_hosts_cache_at: Arc::new(StdAtomicI64::new(0)),
        })
    }

    fn spawn<F>(&self, fut: F)
    where
        F: std::future::Future<Output = ()> + Send + 'static,
    {
        self.app.tokio.spawn(fut);
    }

    fn current_entry(&self, id: &str) -> Option<Entry> {
        self.app
            .read_state()
            .entries
            .iter()
            .find(|e| e.id == id)
            .cloned()
    }

    // ------------------------------------------------------------------
    // local 自动生效（ui-style.md §8.5）
    // ------------------------------------------------------------------

    /// 草稿是否落后于 state（需要落盘）
    fn draft_dirty(&self, id: &str) -> bool {
        match (self.drafts.get(id), self.current_entry(id)) {
            (Some(d), Some(e)) if e.kind == EntryKind::Local => d.text != e.content,
            _ => false,
        }
    }

    /// 立即 flush 某条目的 local 编辑稿（切换条目/隐藏/弹窗打开触发）
    fn flush_local_edit(&mut self, id: &str) {
        self.pending_flush.remove(id);
        if !self.draft_dirty(id) {
            // 草稿与已生效内容一致（输入后删回原文）→ 清掉卡死的「…（编辑中）」
            // 徽章（UE 审计 #2：提前 return 时 Pending 永不消退）
            let mut st = self.edit_status.lock().expect("edit_status");
            if matches!(st.get(id), Some(EditStatus::Pending)) {
                st.insert(id.to_string(), EditStatus::Applied);
            }
            return;
        }
        let Some(text) = self.drafts.get(id).map(|d| d.text.clone()) else {
            return;
        };
        self.edit_status
            .lock()
            .expect("edit_status")
            .insert(id.to_string(), EditStatus::Pending);
        let app = self.app.clone();
        let err = self.last_error.clone();
        let status = self.edit_status.clone();
        let id = id.to_string();
        self.spawn(async move {
            let outcome = match app
                .set_entry_content(&id, text, crate::apply::ConflictPolicy::Ask)
                .await
            {
                Ok(report) if report.ok => EditStatus::Applied,
                Ok(report) => {
                    err.set(format!(
                        "自动生效失败: {}",
                        report.error.unwrap_or_else(|| "未知错误".into())
                    ));
                    EditStatus::Failed
                }
                Err(e) => {
                    err.set(format!("自动生效失败: {e}"));
                    EditStatus::Failed
                }
            };
            status.lock().expect("edit_status").insert(id, outcome);
        });
    }

    /// flush 全部待落盘编辑稿（隐藏窗口/弹窗打开前）
    fn flush_all_pending(&mut self) {
        let ids: Vec<String> = self.pending_flush.keys().cloned().collect();
        for id in ids {
            self.flush_local_edit(&id);
        }
    }

    // ------------------------------------------------------------------
    // 托盘事件（logic 阶段：窗口隐藏时也运行）
    // ------------------------------------------------------------------

    fn poll_tray_events(&mut self, ctx: &Context) {
        // headless 快照宿主无托盘：菜单事件无从产生，直接跳过
        let Some(tray) = &self.tray else {
            return;
        };
        // 先收集（resolve 需不可变借 self），后处理（臂内 show_window/quit 需
        // 可变借 self，不能在 tray 借用作用域内 match）
        let mut actions = Vec::new();
        while let Ok(ev) = MenuEvent::receiver().try_recv() {
            actions.push(tray.resolve(&self.id_map, &ev));
        }
        for action in actions {
            match action {
                TrayAction::ToggleEntry(id) => {
                    let app = self.app.clone();
                    let err = self.last_error.clone();
                    let dirty = self.tray_dirty_flag.clone();
                    self.spawn(async move {
                        if let Err(e) = app.flip_entry(&id).await {
                            // muda 菜单勾选已本地翻转而 state 未必变化 → 强制重建对齐
                            *dirty.lock().expect("tray_dirty") = true;
                            err.set(format!("切换条目失败: {e}"));
                        }
                    });
                }
                TrayAction::RefreshAll => {
                    let app = self.app.clone();
                    let err = self.last_error.clone();
                    self.spawn(async move {
                        let result = crate::remote::refresh_all(
                            &app,
                            &app.client,
                            crate::apply::ConflictPolicy::Ask,
                        )
                        .await;
                        // apply 段失败不再被吞（r5b-plan §2.3 决议 4）
                        let mut problems: Vec<String> = result
                            .refreshed
                            .iter()
                            .filter_map(|(id, apply_err)| {
                                apply_err.as_ref().map(|e| format!("{id}: 缓存已更新但未应用: {e}"))
                            })
                            .collect();
                        for (id, e) in &result.failed {
                            problems.push(format!("{id}: {e}"));
                        }
                        if !problems.is_empty() {
                            let msg = problems.join("；");
                            err.set(format!("托盘「刷新全部」部分失败：{msg}"));
                        }
                    });
                }
                TrayAction::OpenWindow => self.show_window(ctx),
                TrayAction::Quit => self.quit(),
                TrayAction::None => {}
            }
        }
        while let Ok(ev) = TrayIconEvent::receiver().try_recv() {
            let open = matches!(
                ev,
                TrayIconEvent::Click {
                    button: MouseButton::Left,
                    ..
                } | TrayIconEvent::DoubleClick {
                    button: MouseButton::Left,
                    ..
                }
            );
            if open {
                self.show_window(ctx);
            }
        }
    }

    /// 唤回窗口（评审 P2-5：最小化时 winit focus 是 no-op，须先 Minimized(false)）
    fn show_window(&mut self, ctx: &Context) {
        let minimized = ctx.input(|i| i.viewport().minimized) == Some(true);
        if minimized {
            ctx.send_viewport_cmd(ViewportCommand::Minimized(false));
        }
        ctx.send_viewport_cmd(ViewportCommand::Visible(true));
        ctx.send_viewport_cmd(ViewportCommand::Focus);
        self.window_visible = true;
        // 唤回即还原托盘提示（隐藏期的指路 tooltip 用完即撤）
        if let Some(tray) = &self.tray {
            tray.set_tooltip("rust-switchhosts");
        }
    }

    /// 退出（托盘「退出」）：local 编辑稿**同步**写进 state → persist_sync →
    /// gate 内同步 apply → exit（不留 config 新/hosts 旧一拍窗口，§8.5 退出序；
    /// 不走异步 flush，避免与同步 apply 竞态）
    fn quit(&mut self) {
        let dirty: Vec<(String, String)> = self
            .drafts
            .iter()
            .filter(|(id, _)| self.draft_dirty(id))
            .map(|(id, d)| (id.clone(), d.text.clone()))
            .collect();
        for (id, text) in dirty {
            self.app.set_entry_content_sync(&id, text);
        }
        let (persist_r, apply_err) = self.app.flush_and_apply_sync();
        if let Err(e) = persist_r {
            error!("退出前保存配置失败: {e:#}");
        }
        if let Some(e) = apply_err {
            error!("退出前 apply 失败: {e}");
        }
        std::process::exit(0);
    }

    /// 列表行开关：flip_entry（state 写锁内原子取反，与托盘一致；评审 P2-6）
    fn spawn_flip(&self, id: &str) {
        let app = self.app.clone();
        let err = self.last_error.clone();
        let dirty = self.tray_dirty_flag.clone();
        let failed = self.flip_failed.clone();
        let id = id.to_string();
        self.spawn(async move {
            if let Err(e) = app.flip_entry(&id).await {
                *dirty.lock().expect("tray_dirty") = true;
                err.set(format!("切换条目失败: {e}"));
                // 行内红边标记（state 已回滚原值）：该条目 UI 与 hosts 曾脱节，3s 警示
                *failed.lock().expect("flip_failed") = Some((id, std::time::Instant::now()));
            }
        });
    }

    /// 条目签名变化 → 重建托盘菜单；失败脱钩（tray_dirty_flag）也重建
    fn sync_tray_if_needed(&mut self) {
        let dirty = *self.tray_dirty_flag.lock().expect("tray_dirty");
        let sig = self.app.entries_signature();
        if sig != self.last_signature || dirty {
            if let Some(tray) = &self.tray {
                self.id_map = tray.rebuild_menu(&self.app);
            }
            self.last_signature = sig;
            *self.tray_dirty_flag.lock().expect("tray_dirty") = false;
        }
        // 清理已消失条目的草稿与状态
        let ids: Vec<String> = self
            .app
            .read_state()
            .entries
            .iter()
            .map(|e| e.id.clone())
            .collect();
        self.drafts.retain(|k, _| ids.iter().any(|i| i == k));
        self.pending_flush.retain(|k, _| ids.iter().any(|i| i == k));
        self.edit_status
            .lock()
            .expect("edit_status")
            .retain(|k, _| ids.iter().any(|i| i == k));
    }

    /// 设置 pending 防抖提交（500ms 合并；窗口关闭时立即提交由 draw 侧处理）
    fn flush_pending_settings(&mut self) {
        let Some((pending, at)) = &self.pending_settings else {
            return;
        };
        // state 已追上 pending（提交落地或外部同值改写）→ 清缓冲；
        // 提交在途时保留 pending 作为「待生效视图」，logic() 的主题/字号同步
        // 以它为准（R3 P1#2：否则同步循环把 egui 拉回旧值，落地后再翻新 = 闪烁）
        if *pending == self.app.read_state().settings {
            self.pending_settings = None;
            return;
        }
        if at.elapsed() < Duration::from_millis(500) {
            return;
        }
        let s = pending.clone();
        // 重置计时：防抖到 → 发起提交 → 再等 500ms；落地前每 500ms 重发兜底
        // （update_settings 幂等，重复提交无害），state 追上即停
        if let Some((_, at)) = &mut self.pending_settings {
            *at = Instant::now();
        }
        let app = self.app.clone();
        let err = self.last_error.clone();
        self.spawn(async move {
            if let Err(e) = app.update_settings(s).await {
                err.set(format!("保存设置失败: {e}"));
            }
        });
    }

    /// 自动生效防抖到期 flush（logic() 调用）
    fn tick_auto_apply(&mut self) {
        let due: Vec<String> = self
            .pending_flush
            .iter()
            .filter(|(_, at)| at.elapsed() >= AUTO_APPLY_DEBOUNCE)
            .map(|(id, _)| id.clone())
            .collect();
        for id in due {
            self.flush_local_edit(&id);
        }
    }

    /// async 删除结果消费：成功 → 清选中收敛面；失败 → last_error 详情已在
    /// spawn set。两路都只复位 delete_in_flight（双发防护），**零写弹窗状态**
    /// ——ContentDialog 点击必关模型下弹窗由库退场写回收敛，poll 误清 =
    /// stamp 孤儿 brick 本会话弹窗（20-api §5.1，r2-C-r2-1 修法 2）
    fn poll_delete_result(&mut self) {
        let result = self.delete_result.lock().expect("delete_result").take();
        if let Some((id, err)) = result {
            self.delete_in_flight = false;
            if err.is_none() && self.selected_id.as_deref() == Some(id.as_str()) {
                self.selected_id = None;
            }
        }
    }

    /// ✏ 保存结果消费：成功关弹窗（新建自动选中已由 pending_select 兜底）、
    /// 失败红字留弹窗不静默（§8.5）
    fn poll_edit_save_result(&mut self) {
        let result = self
            .edit_save_result
            .lock()
            .expect("edit_save_result")
            .take();
        if let Some((id, err)) = result {
            match err {
                None => {
                    self.edit_dialog = None;
                    // 新建 remote 立即首拉（UE 审计 #5：等定时循环最长 30s 空白 =
                    // 「点了保存没反应」）
                    let entry = self
                        .app
                        .read_state()
                        .entries
                        .iter()
                        .find(|e| e.id == id)
                        .cloned();
                    let is_remote = entry.as_ref().map(|e| e.kind == EntryKind::Remote);
                    // interval=Off 提示（R5 UE #4①）：默认关闭且无任何暗示，「永不
                    // 自动更新」需要让用户在创建时就知道
                    if is_remote == Some(true)
                        && entry
                            .as_ref()
                            .and_then(|e| e.refresh_interval_sec)
                            .is_none()
                    {
                        *self.last_info.lock().expect("last_info") = Some(
                            "已创建（未开自动刷新：GitHub 换 IP 需手动 ↻，或在 ✏ 里开刷新间隔）"
                                .into(),
                        );
                    }
                    if is_remote == Some(true) {
                        let app = self.app.clone();
                        let err2 = self.last_error.clone();
                        self.spawn(async move {
                            match crate::remote::refresh_entry_and_apply(
                                &app,
                                &app.client,
                                &id,
                                crate::apply::ConflictPolicy::Ask,
                            )
                            .await
                            {
                                Err(e) => err2.set(format!("首次拉取失败: {e}")),
                                // apply 段失败不再被吞（r5b-plan §2.3 决议 4）
                                Ok(outcome) => {
                                    if let Some(apply_err) = outcome.apply_error {
                                        err2.set(format!(
                                            "首次拉取完成，但系统 hosts 未应用：{apply_err}"
                                        ));
                                    }
                                }
                            }
                        });
                    }
                }
                Some(e) => {
                    if let Some(d) = self.edit_dialog.as_mut() {
                        d.save_in_flight = false;
                        d.error = Some(format!("保存失败：{e}"));
                    }
                }
            }
        }
    }

    /// 新建成功 → 自动选中（async → logic 消费，§8.5）
    fn poll_pending_select(&mut self) {
        let id = self.pending_select.lock().expect("pending_select").take();
        if let Some(id) = id {
            self.selected_id = Some(id);
            self.show_system_hosts = false;
        }
    }

    /// 冲突模态动作结果消费（async → UI）：失败红字留模态、按钮恢复；成功时
    /// pending_conflict 已由 state 层收敛清除，模态随之消失（r5b-plan §2.4）
    fn poll_conflict_result(&mut self) {
        if let Some(e) = self.conflict_result.lock().expect("conflict_result").take() {
            self.conflict_in_flight = false;
            self.conflict_action_error = Some(e);
        }
    }

    /// 导入解析第二步（UI 线程持锁拿 existing_ids 后真正 parse_import）
    /// 首启自动 apply（UE 审计 #1）：条目全亮而 hosts 未写、仅一行「尚未应用过」——
    /// 用户会以为已生效。存在 on=true 条目且本会话从未 apply 过 → 首帧补一次
    fn startup_apply_if_needed(&mut self) {
        if self.startup_apply_done {
            return;
        }
        self.startup_apply_done = true;
        let st = self.app.read_state();
        let needs = st.apply_status.is_none() && st.entries.iter().any(|e| e.on);
        drop(st);
        if !needs {
            return;
        }
        let app = self.app.clone();
        let err = self.last_error.clone();
        self.spawn(async move {
            let report = app.apply_now().await;
            if !report.ok {
                err.set(format!(
                    "启动自动应用失败: {}",
                    report.error.unwrap_or_else(|| "未知错误".into())
                ));
            }
        });
    }

    fn poll_import_parse(&mut self) {
        // 自排除 hold（r7-I-r7-1，与 poll_import_error 错误侧完全对称）：预览
        // 开着含退场期（Closing 167ms 窗口）不材料化新解析结果——防第二个预览
        // 整包覆盖 wrapper 后被转换帧清链静默吞掉；槽位保留待下帧
        if self.import_preview.is_some() {
            return;
        }
        let pending = IMPORT_PENDING.lock().expect("import_pending").take();
        let Some((raw, fallback_title)) = pending else {
            return;
        };
        let existing_ids: Vec<String> = self
            .app
            .read_state()
            .entries
            .iter()
            .map(|e| e.id.clone())
            .collect();
        match crate::store::parse_import(&raw, &fallback_title, &existing_ids) {
            Ok(parse) => {
                if parse.entries.is_empty() {
                    *self.import_error.lock().expect("import_error") =
                        Some("没有可导入的条目".into());
                } else {
                    self.import_preview = Some(ImportPreviewUi {
                        parse,
                        open: true,
                    });
                }
            }
            Err(e) => {
                *self.import_error.lock().expect("import_error") = Some(e);
            }
        }
    }

    // ------------------------------------------------------------------
    // 布局（ui 阶段）
    // ------------------------------------------------------------------

    /// 边缘 resize 手柄（ui-style.md §8.3：8 区域命中，drag_started 当帧发
    /// BeginResize；官方 custom_window_frame 范例 0.38.0 无 resize 代码，自实现）。
    /// **每条手柄一个独立 Foreground 层 child Ui**——三个坑都是实机踩出来的：
    /// ① 根 Ui 直接 allocate 破坏 Panel 布局（2026-11-14 整窗黑屏）；
    /// ② `Area` 在 interactable 默认开时给整个包围盒注册隐式 click widget，而 8 条
    ///    手柄的包围盒=全窗口 → 全窗口点击被吞；
    /// ③ egui 0.38 每个 child Ui 都会把自身 max_rect 注册为 hover widget（`Ui::new`
    ///    默认 sense=hover），hit-test 的层包含逻辑不看 sense——所以单个覆盖全窗口
    ///    的 child Ui 同样屏蔽全部点击。只有「每条手柄一个小 Ui、max_rect=条带本身」
    ///    才能既盖住边缘又不遮主界面。最大化态禁用。
    fn draw_resize_handles(&mut self, ui: &mut egui::Ui) {
        let maximized = ui.ctx().input(|i| i.viewport().maximized).unwrap_or(false);
        if maximized {
            return;
        }
        let content = ui.ctx().input(|i| i.content_rect());
        // 稳定 id：层 id 逐帧一致是 hit-test 跨帧配对的前提
        let layer = egui::LayerId::new(
            egui::Order::Foreground,
            ui.scope_id().with("resize-handles"),
        );
        // egui 全程屏幕坐标（无平移变换）：手柄用 content 的屏幕矩形
        let (l, t) = (content.left(), content.top());
        let (r, bm) = (content.right(), content.bottom());
        let b = 6.0;
        let c = 14.0; // 角部捕获区稍大，易命中
        let handles = [
            // 四边
            (
                egui::Rect::from_min_max(egui::pos2(l + c, t), egui::pos2(r - c, t + b)),
                ResizeDirection::North,
                CursorIcon::ResizeVertical,
            ),
            (
                egui::Rect::from_min_max(egui::pos2(l + c, bm - b), egui::pos2(r - c, bm)),
                ResizeDirection::South,
                CursorIcon::ResizeVertical,
            ),
            (
                egui::Rect::from_min_max(egui::pos2(r - b, t + c), egui::pos2(r, bm - c)),
                ResizeDirection::East,
                CursorIcon::ResizeHorizontal,
            ),
            (
                egui::Rect::from_min_max(egui::pos2(l, t + c), egui::pos2(l + b, bm - c)),
                ResizeDirection::West,
                CursorIcon::ResizeHorizontal,
            ),
            // 四角
            (
                egui::Rect::from_min_size(egui::pos2(l, t), Vec2::splat(c)),
                ResizeDirection::NorthWest,
                CursorIcon::ResizeNwSe,
            ),
            (
                egui::Rect::from_min_size(egui::pos2(r - c, t), Vec2::splat(c)),
                ResizeDirection::NorthEast,
                CursorIcon::ResizeNeSw,
            ),
            (
                egui::Rect::from_min_size(egui::pos2(l, bm - c), Vec2::splat(c)),
                ResizeDirection::SouthWest,
                CursorIcon::ResizeNeSw,
            ),
            (
                egui::Rect::from_min_size(egui::pos2(r - c, bm - c), Vec2::splat(c)),
                ResizeDirection::SouthEast,
                CursorIcon::ResizeNwSe,
            ),
        ];
        for (rect, dir, cursor) in handles {
            // 每条手柄独立小 Ui：自身注册的 hover widget 只覆盖条带，不遮主界面
            let mut band_ui = ui.new_child(egui::UiBuilder::new().layer_id(layer).max_rect(rect));
            // CLICK|DRAG（不含 FOCUSABLE）：手柄不进 Tab 焦点序（死焦点污染 Tab，UE 审计 #5）
            let resp = band_ui
                .allocate_rect(rect, Sense::CLICK | Sense::DRAG)
                .on_hover_cursor(cursor);
            if resp.drag_started() {
                // 官方 caveat：BeginResize 必须在左键按下（drag_started）当帧发出
                band_ui
                    .ctx()
                    .send_viewport_cmd(ViewportCommand::BeginResize(dir));
            }
        }
    }

    /// 自绘标题栏（ui-style.md §8.3）：标题 + 拖拽区（双击最大化）+
    /// [☀/🌙][─][□][✕]；✕ = 驻留托盘；close hover = danger_press
    fn draw_titlebar(&mut self, ui: &mut egui::Ui) {
        let p = theme::palette(ui.ctx().theme());
        egui::Panel::top("titlebar")
            .exact_size(36.0)
            .frame(egui::Frame::new().fill(p.panel_bg))
            .show(ui, |ui| {
                let ctx = ui.ctx().clone();
                let maximized = ctx.input(|i| i.viewport().maximized).unwrap_or(false);

                // 整条拖拽区（官方 custom_window_frame 范例模式：interact 先于按钮，
                // 按钮画在其上命中优先）
                let rect = ui.max_rect();
                // 稳定 id：跨帧恒定才能完成「按下帧→抬起帧」的点击配对
                // CLICK|DRAG（不含 FOCUSABLE）：拖拽区不进 Tab 焦点序
                let drag = ui.interact(
                    rect,
                    ui.scope_id().with("titlebar-drag"),
                    Sense::CLICK | Sense::DRAG,
                );
                if drag.drag_started_by(egui::PointerButton::Primary) {
                    // 最大化态拖拽标题栏 = 先还原再拖（ui-style.md :456-457 正典
                    // 承诺兑现，F6/I5——实现此前只有 StartDrag，最大化态拖不动）
                    if maximized {
                        ctx.send_viewport_cmd(ViewportCommand::Maximized(false));
                    }
                    ctx.send_viewport_cmd(ViewportCommand::StartDrag);
                }
                if drag.double_clicked() {
                    ctx.send_viewport_cmd(ViewportCommand::Maximized(!maximized));
                }

                // 按钮组：right_to_left 布局 child（从右缘向左排——**禁用 available_width
                // spacer 数学**：new_child 里 available_width 可为无限值，v0.4/§8.4 同款
                // 踩坑复现，按钮曾被推到窗口外裁剪）。注意用 with_layout 而非
                // horizontal()——后者会重置回 left_to_right
                // 按钮组：**绝对坐标 allocate_rect**——new_child/with_layout 的两条老坑
                // （available_width 无限值、with_layout child 不渲染）在这里都踩过，
                // rect（panel max_rect）是有限屏幕坐标，直接算位最稳
                let bw = 46.0;
                let bh = rect.height().max(36.0);
                let margin = 8.0;
                let top = rect.top();
                let mut x = rect.right() - margin - bw;
                // ✕（hover 红；与原生关窗同一拦截路径 → logic() 隐藏托盘）
                let close_btn = caption_button_at(
                    ui,
                    egui::Rect::from_min_size(egui::pos2(x, top), Vec2::new(bw, bh)),
                    icon::CAPTION_CLOSE,
                    10.0,
                    p.danger_press,
                    true,
                );
                theme::tooltip(&close_btn, "隐藏到托盘（不退出）");
                // a11y 读屏名调用点补（库件 caption 无 label 通道——20-api §2）
                close_btn
                    .widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, "关闭窗口"));
                if close_btn.clicked() {
                    ctx.send_viewport_cmd(ViewportCommand::Close);
                }
                x -= bw;
                // □/还原
                let max_glyph = if maximized {
                    icon::CAPTION_RESTORE
                } else {
                    icon::CAPTION_MAX
                };
                let max_btn = caption_button_at(
                    ui,
                    egui::Rect::from_min_size(egui::pos2(x, top), Vec2::new(bw, bh)),
                    max_glyph,
                    10.0,
                    p.hover_bg,
                    false,
                );
                theme::tooltip(&max_btn, "最大化 / 还原");
                // a11y 读屏名调用点补（库件 caption 无 label 通道——20-api §2）
                max_btn.widget_info(|| {
                    egui::WidgetInfo::labeled(egui::Role::Button, true, "最大化 / 还原")
                });
                if max_btn.clicked() {
                    ctx.send_viewport_cmd(ViewportCommand::Maximized(!maximized));
                }
                x -= bw;
                // ─
                let min_btn = caption_button_at(
                    ui,
                    egui::Rect::from_min_size(egui::pos2(x, top), Vec2::new(bw, bh)),
                    icon::CAPTION_MIN,
                    10.0,
                    p.hover_bg,
                    false,
                );
                theme::tooltip(&min_btn, "最小化");
                // a11y 读屏名调用点补（库件 caption 无 label 通道——20-api §2）
                min_btn
                    .widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, "最小化"));
                if min_btn.clicked() {
                    ctx.send_viewport_cmd(ViewportCommand::Minimized(true));
                }
                x -= bw;
                // ☀/🌙 主题快切（§8.3：跟随系统时按当前显示主题取反）
                let pref = self.app.read_state().settings.theme;
                let glyph = match pref {
                    ThemePref::Dark => icon::BRIGHTNESS,
                    ThemePref::Light => icon::MOON,
                    ThemePref::System => {
                        if ctx.theme() == egui::Theme::Dark {
                            icon::BRIGHTNESS
                        } else {
                            icon::MOON
                        }
                    }
                };
                // 图标语义 = 切换目标（深色界面显示 ☀ = 点击转浅色；R3 视觉 P2-5
                // 与 §8.3 文档对齐取此语义——浏览器/系统惯例）
                let tip = match glyph {
                    icon::BRIGHTNESS => "切换到浅色主题",
                    _ => "切换到深色主题",
                };
                let theme_btn = caption_button_at(
                    ui,
                    egui::Rect::from_min_size(egui::pos2(x, top), Vec2::new(bw, bh)),
                    glyph,
                    13.0,
                    p.hover_bg,
                    false,
                );
                theme::tooltip(&theme_btn, tip);
                // a11y 读屏名调用点补（库件 caption 无 label 通道——20-api §2）
                theme_btn
                    .widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, tip));
                if theme_btn.clicked() {
                    // §8.3「按实际显示主题取反」（C2 根治，D2）：target 锚显示
                    // 主题而非偏好——图标/tooltip 亦按显示主题，点击目标与承诺
                    // 一致；结果恒为显式 Dark/Light（快切后 pref 不再停留
                    // System，「回到跟随」只能经设置弹窗重选，与现状一致）
                    let target = match ctx.theme() {
                        egui::Theme::Dark => ThemePref::Light,
                        egui::Theme::Light => ThemePref::Dark,
                    };
                    // 视图侧立即应用；持久化走 pending 防抖（与设置弹窗同缓冲，
                    // 直接 spawn 会在 pending 未提交时被其旧 theme 回写覆盖——
                    // R3 代码审计 P1#2 写写竞态）
                    theme::apply_preference(&ctx, to_theme_preference(target));
                    self.applied_theme = target;
                    match &mut self.pending_settings {
                        Some((s, _)) => s.theme = target,
                        None => {
                            let mut s = self.app.read_state().settings.clone();
                            s.theme = target;
                            self.pending_settings = Some((s, Instant::now()));
                        }
                    }
                }
                // 标题：left_to_right child（左缘，该路径实测渲染正常）
                let mut title_child = ui.new_child(egui::UiBuilder::new().max_rect(rect));
                title_child.horizontal(|ui| {
                    ui.add_space(10.0);
                    ui.label(
                        egui::RichText::new("rust-switchhosts")
                            .size(12.0)
                            .color(p.text_secondary),
                    );
                });
            });
    }

    /// 左列 300px（ui-style.md §8.4）：系统 hosts 行 → 工具行 → 过滤 → 条目行
    /// → 设置行（底部常驻）——列表内所有可点条目统一行样式（用户反馈：卡片
    /// 与条目行不一致、宽度未撑满，2026-11-15）
    fn draw_list_panel(&mut self, ui: &mut egui::Ui) {
        let p = theme::palette(ui.ctx().theme());
        egui::Panel::left("entries")
            // Side 面板 egui 默认 resizable=true（Top/Bottom 是 false）——exact_size 锁宽后
            // 分隔条显示可拖光标却拖不动（假 affordance，2026-11-16 用户反馈）
            .resizable(false)
            .exact_size(300.0)
            .frame(
                egui::Frame::new()
                    .fill(p.window_bg)
                    // 左列系统性页边距（2026-11-24 构图批，ui-style.md §8.4）：内容
                    // 水平内缩 12，行壳/控件宽 300−24，hover/选中底随行壳缩进
                    // （Win11 NavigationView 形态）；顶距 12 由下方 add_space 承担
                    // 不变（Margin 字段 pub i8，无单边构造器——epaint-0.38 直写）
                    .inner_margin(egui::Margin { left: 12, right: 12, top: 0, bottom: 0 }),
            )
            .show(ui, |ui| {
                // 左列顶距 12（ui-style.md §8.4 留白句，2026-11-23：8→12）
                ui.add_space(12.0);

                // 系统 hosts 固定行（与条目行同壳；选中态跟随只读视图）
                let sys_resp =
                    fixed_list_row(ui, icon::MONITOR, "系统 hosts", self.show_system_hosts);
                if sys_resp.clicked() {
                    self.show_system_hosts = true;
                    // Unloaded 才自动首拉（Loading/Failed/Loaded 不重复发起；
                    // apply 失效由 logic() 的 at_ms 比对接管）
                    let stale = matches!(
                        *self.system_hosts_cache.lock().expect("sys_hosts"),
                        SysHostsCache::Unloaded
                    );
                    if stale {
                        self.load_system_hosts();
                    }
                }
                // 系统 hosts 行 → 工具行 8（ui-style.md §8.4 留白句，2026-11-23：6→8）
                ui.add_space(8.0);

                // 工具行：+ 新增（accent 实底主钮）/ 导入 / 导出（Fluent 标准钮）
                //（ui-style.md §8.4 工具行档位，2026-11-23）
                ui.horizontal(|ui| {
                    if theme::filled_button(ui, icon_label(icon::ADD, "新增", 13.0), p.accent, true)
                        .clicked()
                    {
                        self.open_edit_dialog(None);
                    }
                    if egui_fluent2::standard_button(ui, icon_label(icon::IMPORT, "导入", 13.0))
                        .clicked()
                    {
                        self.start_import();
                    }
                    let export_resp = egui_fluent2::standard_button(
                        ui,
                        icon_label(icon::DOWNLOAD, "导出", 13.0),
                    );
                    theme::tooltip(
                        &export_resp,
                        if self.app.read_state().entries.is_empty() {
                            "没有条目可导出"
                        } else {
                            "导出归档 JSON 或合并全文"
                        },
                    );
                    if export_resp.clicked() {
                        // 空态守卫：0 条目导出只会产出空 JSON（UE 审计 #12）
                        if !self.app.read_state().entries.is_empty() {
                            // 锚点 = 按钮左下角（R3 视觉审计 P1：浮层贴按钮下方展开，
                            // 不再落 Window 默认位压标题栏）
                            self.export_anchor = Some(export_resp.rect.left_bottom());
                            self.show_export = true;
                        } else {
                            self.last_error.set("没有条目可导出".into());
                        }
                    }
                });
                // 工具行 → 过滤框 8（ui-style.md §8.4 留白句，2026-11-23：4→8）
                ui.add_space(8.0);

                // 过滤框（仅作用于条目行；两卡片常驻 §8.4）；Esc 清空（UE 审计）。
                // 库 text_edit（阶段二迁移②）：宽度由 text_edit_width spacing 承担
                // （scope 覆盖为满宽，egui 正典机制，change 20-api §3.1）
                let filter_resp = ui
                    .scope(|ui| {
                        ui.spacing_mut().text_edit_width = ui.available_width();
                        theme::text_edit_with_hint(
                            ui,
                            &mut self.filter,
                            icon_label(icon::SEARCH, "过滤：标题/内容/url", 13.0),
                        )
                    })
                    .inner;
                // Esc 清空（UE 审计）。egui 0.38 引擎在帧初把无修饰 Escape 映射为
                // 焦点 surrender（memory Focus::begin_pass；TextEdit 默认
                // EventFilter.escape=false 不拦）——Escape 帧绘制时 has_focus 已
                // false，旧判定「has_focus && Escape」在引擎语义下恒假（死分支，
                // A4-⑥ 复现测试先红实证）。等价语义 = Escape 帧焦点属过滤框：
                // surrender 帧上一帧焦点恰经 lost_focus() 表达，本帧持焦走
                // has_focus()（覆盖库件未来声明 escape filter 的形态）
                if ui.input(|i| i.key_pressed(egui::Key::Escape))
                    && (filter_resp.has_focus() || filter_resp.lost_focus())
                {
                    self.filter.clear();
                }
                if filter_resp.changed() {
                    // 选中态保护：当前选中被滤掉 → 切到过滤结果首项
                    let f = self.filter.trim().to_lowercase();
                    let still_visible = self.selected_id.as_deref().is_some_and(|sel| {
                        self.app
                            .read_state()
                            .entries
                            .iter()
                            .any(|e| e.id == sel && self.matches_filter(e, &f))
                    });
                    if !still_visible {
                        self.selected_id = self
                            .app
                            .read_state()
                            .entries
                            .iter()
                            .find(|e| self.matches_filter(e, &f))
                            .map(|e| e.id.clone());
                    }
                }
                // 过滤框 → 滚动区 8（ui-style.md §8.4 留白句，2026-11-23：4→8；
                // 设置行前 add_space(4.0) 属 scroll_h -12 高度账目不动）
                ui.add_space(8.0);

                // 条目行（快照，锁外渲染）——投影只拷行所需字段（R3 性能 P2#12：
                // 原 Vec<Entry> 连正文逐帧 clone，挂大条目时交互期每帧 MB 级分配）
                let f = self.filter.trim().to_lowercase();
                let entries: Vec<RowVm> = self
                    .app
                    .read_state()
                    .entries
                    .iter()
                    .filter(|e| f.is_empty() || self.matches_filter(e, &f))
                    .map(|e| RowVm {
                        id: e.id.clone(),
                        title: e.title.clone(),
                        kind: e.kind,
                        on: e.on,
                    })
                    .collect();
                let shown = entries.len();
                let total = self.app.read_state().entries.len();

                // 底部设置行让位：ScrollArea 限高（4=行前间距 34=设置行高 8=行后间距，
                // 与下方 add_space(4)+fixed_list_row+add_space(8) 共用同一账目）
                // 账目：ScrollArea 收尾自带 item_spacing.y=8 + add_space(4) 行前距 = 12，
                // 加设置行 34（布局审计：原 -4-34-8 漏算收尾尾距，行底贴死面板）
                let scroll_h = (ui.available_height() - 12.0 - 34.0).max(60.0);
                egui::ScrollArea::vertical()
                    .auto_shrink(false)
                    .max_height(scroll_h)
                    .show(ui, |ui| {
                        ui.spacing_mut().item_spacing.y = 2.0;
                        for entry in &entries {
                            self.draw_entry_row(ui, entry);
                        }
                        // 空态判据树（ui-style.md §8.4，10-ui §3；r1 I6：
                        // 「无匹配条目」误导修正——空列表与无命中可分辨）
                        // 左缘与条目行图标起点对齐（内缩 10，同 draw_entry_row /
                        // fixed_list_row 的行内 add_space——文字贴面板左缘与上下行
                        // 内容错位）。无空态分支不分配空间（Frame 空壳仍占
                        // item_spacing，会改变列表内容高度）
                        match list_empty_state(total, shown, &self.filter) {
                            ListEmptyState::None => {}
                            state => {
                                egui::Frame::new()
                                    .inner_margin(egui::Margin { left: 10, right: 0, top: 0, bottom: 0 })
                                    .show(ui, |ui| match state {
                                        ListEmptyState::NoEntries => {
                                            ui.colored_label(p.text_muted, "还没有条目，点上方「+ 新增」创建");
                                        }
                                        ListEmptyState::NoMatch => {
                                            ui.colored_label(
                                                p.text_muted,
                                                format!("没有匹配「{}」的条目", filter_echo(&self.filter)),
                                            );
                                            // Small 次行（文案不承诺 Esc——仅持焦生效，
                                            // 文案不得强于行为）
                                            ui.label(weak_small(format!("清空过滤框查看全部 {total} 条")));
                                        }
                                        ListEmptyState::Count => {
                                            ui.weak(format!("{shown}/{total} 条"));
                                        }
                                        ListEmptyState::None => {}
                                    });
                            }
                        }
                    });

                // 设置固定行（§8.4 底部常驻，与条目行同壳）
                ui.add_space(4.0);
                let set_resp = fixed_list_row(ui, icon::SETTINGS, "设置", false);
                if set_resp.clicked() {
                    self.show_settings = true;
                }
                // 行尾距由行前距对称预留（原 add_space(8) 落在面板外永不渲染）
            });
    }

    /// 条目行 `[类型图标][标题] ··· [✏][🗑][开关]`（§8.4/§8.5）；
    /// 选中 = Win11 ListView：淡 accent 底 + 左缘 3px accent 竖条。
    /// 绘制序：先整行 allocate 取 hover → 画底/条 → 再画内容（后画会盖字）
    fn draw_entry_row(&mut self, ui: &mut egui::Ui, entry: &RowVm) {
        let p = theme::palette(ui.ctx().theme());
        let selected =
            !self.show_system_hosts && self.selected_id.as_deref() == Some(entry.id.as_str());
        let id = entry.id.clone();

        let row_h = 34.0;
        let row_w = ui.available_width();
        let (rect, row_resp) = ui.allocate_exact_size(Vec2::new(row_w, row_h), Sense::click());
        // 底色（选中 accent 淡底 / hover 灰）与左缘 3px accent 条
        if selected || row_resp.hovered() {
            ui.painter_at(rect).rect_filled(
                rect,
                egui::CornerRadius::same(6),
                if selected { p.selected_bg } else { p.hover_bg },
            );
        }
        if selected {
            let bar_y0 = rect.top() + 4.0;
            let bar_y1 = rect.bottom() - 4.0;
            ui.painter_at(rect).rect_filled(
                egui::Rect::from_min_max(
                    egui::pos2(rect.left() + 3.0, bar_y0),
                    egui::pos2(rect.left() + 6.0, bar_y1),
                ),
                egui::CornerRadius::same(2),
                p.accent,
            );
        }
        // flip 失败 3s 内右缘红条（state 已回滚原值，警示「这次切换没生效」UE 审计 #23）
        let flip_fail = self
            .flip_failed
            .lock()
            .expect("flip_failed")
            .as_ref()
            .map(|(fid, at)| *fid == entry.id && at.elapsed() < std::time::Duration::from_secs(3))
            .unwrap_or(false);
        if flip_fail {
            ui.painter_at(rect).rect_filled(
                egui::Rect::from_min_max(
                    egui::pos2(rect.right() - 3.0, rect.top() + 4.0),
                    egui::pos2(rect.right(), rect.bottom() - 4.0),
                ),
                egui::CornerRadius::same(2),
                p.danger,
            );
        }
        // 内容画在底色之上（独立子 UI，边界内缩=inner_margin）
        let mut switch_clicked = false;
        let mut edit_clicked = false;
        let mut delete_clicked = false;
        // 删除双发防护（r1-C1.5）：async 窗口期（弹窗已关烟层已消、条目未删完）
        // 禁行内 🗑 再删/再开——提前读局部量避开行闭包内可变借 self
        let delete_busy = self.delete_in_flight;
        let mut child = ui.new_child(egui::UiBuilder::new().max_rect(rect));
        child.horizontal(|ui| {
            ui.horizontal(|ui| {
                ui.add_space(10.0);
                let glyph = match entry.kind {
                    EntryKind::Remote => icon::GLOBE,
                    EntryKind::Local => icon::PAGE,
                };
                ui.label(icon_label(glyph, "", 13.0).color(p.text_secondary));
                // 右侧动作区：✏(26)+间距8+🗑(26)+间距8+开关(40)+右内缩10
                const ACTIONS_W: f32 = 26.0 + 8.0 + 26.0 + 8.0 + 40.0 + 10.0;
                // 标题先占满「剩余减动作区」的定宽再 truncate（P0：egui 0.38
                // Label::truncate 会把 galley 撑到全部剩余宽，后续 add_space 补偿
                // 恒为 0，动作控件被分配到行矩形外且被 child clip_rect 裁掉不可点）
                let label_w = (ui.available_width() - ACTIONS_W).max(40.0);
                ui.allocate_ui(egui::Vec2::new(label_w, 18.0), |ui| {
                    let title_resp = ui.add(
                        egui::Label::new(
                            egui::RichText::new(&entry.title)
                                .size(14.0)
                                .color(p.text_primary),
                        )
                        .truncate(),
                    );
                    // 截断/缺字形兜底：悬停看完整标题（R4 视觉 P1 tofu 行衍生）
                    theme::tooltip(&title_resp, &entry.title);
                });
                ui.add_space((ui.available_width() - ACTIONS_W).max(0.0));
                if icon_button(ui, icon::EDIT, 14.0, "编辑配置").clicked() {
                    edit_clicked = true;
                }
                // 🗑 删除进行中禁用（delete_in_flight 置位→poll 消费清的窗口期）
                ui.add_enabled_ui(!delete_busy, |ui| {
                    if icon_button(ui, icon::DELETE, 14.0, "删除条目（不可恢复）").clicked() {
                        delete_clicked = true;
                    }
                });
                let mut on = entry.on;
                let sw = theme::toggle_switch(ui, &mut on);
                theme::tooltip(
                    &sw,
                    if on {
                        "已生效，点击停用"
                    } else {
                        "已停用，点击启用"
                    },
                );
                // a11y 补名（D3，拨动开关换库 change）：库纯件无文本名——widget_info
                // 显式覆盖。Role::Switch 必须显式传：egui 帧内同一 builder 二次填充
                //（response.rs accesskit_node_builder 只插一次），CheckBox+selected=
                // None 会 set_toggled(Mixed) 打回库值，Switch 不命中该分支、库先写
                // 的 toggled 保留（label 槽位独立，40-acceptance A2）；label 带条目
                // 标题消歧义（主视图多条目并存，裸名不足以定位）
                sw.widget_info(|| {
                    egui::WidgetInfo::labeled(
                        egui::Role::Switch,
                        ui.is_enabled(),
                        format!("拨动开关：{}", entry.title),
                    )
                });
                if sw.changed() {
                    switch_clicked = true;
                }
                ui.add_space(10.0);
            });
        });
        // 焦点环最后画（R4 N1：画在底色前会被 hover/选中不透明填充盖住）
        theme::paint_focus_ring(ui, &row_resp, rect, 6);

        // 交互（按钮/开关自身点击优先，行点击 = 选中）
        if switch_clicked {
            self.spawn_flip(&id);
        }
        if edit_clicked {
            self.open_edit_dialog(Some(&id));
        }
        if delete_clicked {
            self.ask_delete(&id);
        }
        if !switch_clicked && !edit_clicked && !delete_clicked && row_resp.clicked() {
            // 退出系统 hosts 只读视图与「换条目」正交：视图下条目行不显示高亮
            // （:1414），但内部 selected_id 未动——若退出嵌在选中比较内，「已
            // 选中条目」在 hosts 视图下点自己永远切不回（2026-11-21 实机 bug）
            self.show_system_hosts = false;
            if self.selected_id.as_deref() != Some(id.as_str()) {
                // 切换条目前 flush 当前编辑稿（§8.5 强制落盘触发集）
                if let Some(prev) = self.selected_id.clone() {
                    self.flush_local_edit(&prev);
                }
                self.selected_id = Some(id);
            }
        }
    }

    /// 打开 ✏ 配置弹窗（新增/编辑共用）；打开瞬间 flush 待落盘编辑稿（§8.5）
    fn open_edit_dialog(&mut self, id: Option<&str>) {
        self.flush_all_pending();
        let dlg = match id {
            Some(id) => {
                let Some(e) = self.current_entry(id) else {
                    return;
                };
                let secs = e.refresh_interval_sec;
                EditDialog {
                    edit_id: Some(e.id.clone()),
                    title: e.title.clone(),
                    kind: e.kind,
                    url: e.url.clone().unwrap_or_default(),
                    interval: secs,
                    interval_custom_label: if IntervalChoice::from_secs(secs).is_none() {
                        secs.map(|s| format!("自定义 {s} 秒"))
                    } else {
                        None
                    },
                    error: None,
                    save_in_flight: false,
                }
            }
            None => EditDialog {
                edit_id: None,
                title: String::new(),
                kind: EntryKind::Local,
                url: String::new(),
                interval: None,
                interval_custom_label: None,
                error: None,
                save_in_flight: false,
            },
        };
        self.edit_dialog = Some(dlg);
    }

    /// 🗑 删除确认（打开瞬间 flush 待落盘编辑稿，防并发语义混乱 §8.5）
    fn ask_delete(&mut self, id: &str) {
        self.flush_all_pending();
        let Some(e) = self.current_entry(id) else {
            return;
        };
        // 摘要（R5 UE #7）：remote 显示 URL，local 显示首条映射；附行数与生效态
        let lines = e.content.lines().count();
        let detail = match (&e.kind, &e.url) {
            (EntryKind::Remote, Some(u)) => u.clone(),
            _ => e
                .content
                .lines()
                .find(|l| !l.trim().is_empty() && !l.trim().starts_with('#'))
                .unwrap_or("（空正文）")
                .trim()
                .to_string(),
        };
        let summary = format!(
            "{} · {} · {lines} 行 · {}",
            if e.kind == EntryKind::Remote {
                "remote"
            } else {
                "local"
            },
            detail,
            if e.on { "当前已生效" } else { "未生效" },
        );
        self.delete_confirm = Some(DeleteConfirm {
            id: e.id.clone(),
            title: e.title.clone(),
            summary,
            open: true,
        });
    }

    /// 异步读系统 hosts（只读视图数据；结果进缓存 + 重绘）
    fn load_system_hosts(&self) {
        {
            // Loading 哨兵防重入（R3 P2#8：读失败后每帧自动重拉刷屏）
            let mut c = self.system_hosts_cache.lock().expect("sys_hosts");
            if matches!(*c, SysHostsCache::Loading) {
                return;
            }
            *c = SysHostsCache::Loading;
        }
        let cache = self.system_hosts_cache.clone();
        let err = self.last_error.clone();
        let app = self.app.clone();
        let at_slot = self.sys_hosts_cache_at.clone();
        // 读前采样 apply 时间戳（R4 N3）：若在「读完成后」采样，落在读文件窗口
        // 内的 apply 会让 cache_at 记到新值而正文是旧的 → 陈旧内容冻结到下次 apply；
        // 读前采样则读中/读后的任何 apply 都使 at_ms 前进 → logic() 必判失效重读
        let at_before = app
            .read_state()
            .apply_status
            .as_ref()
            .map(|a| a.at_ms)
            .unwrap_or(0);
        self.spawn(async move {
            let r =
                tokio::task::spawn_blocking(|| std::fs::read_to_string(crate::store::hosts_path()))
                    .await;
            at_slot.store(at_before, StdOrdering::SeqCst);
            let mut c = cache.lock().expect("sys_hosts");
            match r {
                Ok(Ok(s)) => {
                    let line_count = s.lines().count();
                    let bytes = s.len();
                    *c = SysHostsCache::Loaded {
                        content: s,
                        line_count,
                        bytes,
                    };
                }
                Ok(Err(e)) => {
                    err.set(format!("读取系统 hosts 失败: {e}"));
                    *c = SysHostsCache::Failed(format!("读取系统 hosts 失败: {e}"));
                }
                Err(e) => {
                    err.set(format!("读取任务失败: {e}"));
                    *c = SysHostsCache::Failed(format!("读取任务失败: {e}"));
                }
            }
        });
    }

    /// 导入入口（§8.5）：rfd 选文件 → 读字节 → 10MB/UTF-8 守卫 →（UI 线程）parse_import
    fn start_import(&mut self) {
        let import_err = self.import_error.clone();
        self.spawn(async move {
            let picked = tokio::task::spawn_blocking(|| {
                rfd::FileDialog::new()
                    .add_filter("hosts / 归档 JSON", &["txt", "hosts", "json"])
                    .pick_file()
            })
            .await
            .ok()
            .flatten();
            let Some(path) = picked else {
                return; // 用户取消
            };
            // 文件可能大：读取/元数据放 blocking；解析需要 existing_ids → 回 UI 线程做
            let read = tokio::task::spawn_blocking(move || -> Result<(String, String), String> {
                let meta = std::fs::metadata(&path).map_err(|e| format!("读取文件失败: {e}"))?;
                if meta.len() > 10_000_000 {
                    return Err(format!("文件 {} 字节超过 10MB 上限，不导入", meta.len()));
                }
                let bytes = std::fs::read(&path).map_err(|e| format!("读取文件失败: {e}"))?;
                let raw = String::from_utf8(bytes).map_err(|_| {
                    "文件不是合法 UTF-8（与系统 hosts 严格 UTF-8 立场一致），拒绝导入".to_string()
                })?;
                let fallback_title = path
                    .file_stem()
                    .map(|s| s.to_string_lossy().to_string())
                    .unwrap_or_else(|| "导入条目".to_string());
                Ok((raw, fallback_title))
            })
            .await
            .map_err(|e| format!("导入任务失败: {e}"))
            .and_then(|r| r);
            match read {
                Err(e) => {
                    *import_err.lock().expect("import_error") = Some(e);
                }
                Ok(pair) => {
                    *IMPORT_PENDING.lock().expect("import_pending") = Some(pair);
                }
            }
        });
    }

    /// 过滤匹配：大小写不敏感子串命中 title/content/url 任一
    fn matches_filter(&self, e: &Entry, f: &str) -> bool {
        if f.is_empty() {
            return true;
        }
        // 短路序 title→url→content（R4 N6b）：content 是大字段且 to_lowercase
        // 每次分配——仅小字段未命中才算。彻底免分配需 entries 版本号驱动的
        // 投影缓存（state 层加 rev + 写点埋点），条目量级小、收益不成比例，
        // 权衡后不做（AGENTS §8 留痕）
        e.title.to_lowercase().contains(f)
            || e.url.as_deref().unwrap_or("").to_lowercase().contains(f)
            || e.content.to_lowercase().contains(f)
    }

    // ------------------------------------------------------------------
    // 编辑区（CentralPanel）
    // ------------------------------------------------------------------

    /// 首启导入反馈信息条（库 info_bar 直译形态，ui-style.md §8.2「信息条」；
    /// severity 映射见 startup_severity）：本次会话常驻直到手动关闭（失败
    /// 提示不得静默溜走），不跨会话
    fn draw_startup_notice(&mut self, ui: &mut egui::Ui) {
        let Some(notice) = self.app.read_state().startup_notice.clone() else {
            return;
        };
        let Some(severity) = startup_severity(&notice) else {
            return; // Loaded 防御（main 已过滤）
        };
        let msg = match &notice {
            store::StartupLoad::Imported {
                entries,
                remote_pending,
            } => {
                let mut m = format!("已从旧版 SwitchHosts 导入 {entries} 条条目");
                if *remote_pending > 0 {
                    m.push_str(&format!("，{remote_pending} 个 remote 条目正在拉取"));
                }
                m
            }
            store::StartupLoad::NoLegacyEntries => {
                "未发现旧版 SwitchHosts 条目，已从空白配置开始".to_string()
            }
            store::StartupLoad::ImportFailed { reason } => {
                // 文案诚实（评审 F）：不承诺自动重试——重试仅在 config.json 仍未
                // 生成时成立，会话内产生任何写操作即生成 config，下次启动走 Loaded
                format!(
                    "导入旧版 SwitchHosts 数据失败：{reason}。本次以空配置启动，\
                     旧版数据未被改动；不做任何修改直接重启将重试导入"
                )
            }
            // severity 守卫已滤（main 已过滤），match 穷尽性防御兜底
            store::StartupLoad::Loaded => return,
        };
        // open 持态（D1 A1 每帧派生）：startup_notice Option 即开合真值，局部
        // bool 只是库 API 的临时桥——点关库置 false，当帧写回 None 下帧不渲染
        let mut open = true;
        theme::info_bar(
            ui,
            &mut open,
            severity,
            None::<&str>,
            msg,
            None::<fn(&mut egui::Ui)>,
        );
        if !open {
            self.app.write_state().startup_notice = None;
        }
    }

    fn draw_editor(&mut self, ui: &mut egui::Ui) {
        let p = theme::palette(ui.ctx().theme());
        // 编辑区面板换色（2026-11-24 构图批 B 档，ui-style.md §8.4 三层表面体系）：
        // panel_bg → layer_bg（内容层）；显式 frame 复刻 egui central_panel 默认
        // 账目（Frame::central_panel = inner_margin(8) + fill），只换 fill 不动
        // margin——标题栏/状态栏不动（维持 panel_bg）
        let editor_frame = egui::Frame::new()
            .inner_margin(egui::Margin::same(8))
            .fill(p.layer_bg);
        egui::CentralPanel::default().frame(editor_frame).show(ui, |ui| {
            // 首启导入反馈 InfoBar（r5b-plan §4）：面板顶、条目内容上，系统
            // hosts 视图亦显示
            self.draw_startup_notice(ui);
            if self.show_system_hosts {
                self.draw_system_hosts_view(ui);
                return;
            }
            let Some(id) = self.selected_id.clone() else {
                let p = theme::palette(ui.ctx().theme());
                ui.centered_and_justified(|ui| {
                    ui.colored_label(p.text_muted, "左侧选择一个条目");
                });
                return;
            };
            let Some(entry) = self.current_entry(&id) else {
                self.selected_id = None;
                return;
            };

            match entry.kind {
                EntryKind::Local => self.draw_local_editor(ui, &entry),
                EntryKind::Remote => self.draw_remote_editor(ui, &entry),
            }
        });
    }

    /// local 编辑器（§8.5 自动生效）：可编辑正文（库 multiline_text_edit，2026-11-19
    /// 随阶段二组件迁移⑥换装——Wrap 折行、无行号，行数统计由标题行「N 行 · M B」
    /// 承接）；标题行状态徽章 …/✓/✗
    fn draw_local_editor(&mut self, ui: &mut egui::Ui, entry: &Entry) {
        let p = theme::palette(ui.ctx().theme());
        // 草稿惰性初始化 + 外部变更跟随（评审：MCP 改文后 UI 草稿不得误报 dirty）。
        // edited 三分语义（editor-draft-follow-bug）：text==base 曾与「未编辑」判据
        // 共用一字段，被 changed 帧的 base:=text 自我破坏——输入次帧即回置丢字
        // （假「✓ 已生效」），改为显式 edited 标记裁决跟随
        {
            let draft = self.drafts.entry(entry.id.clone()).or_insert(LocalDraft {
                text: entry.content.clone(),
                base: entry.content.clone(),
                edited: false,
            });
            if draft.edited && draft.text == draft.base && draft.base == entry.content {
                // 编辑已收敛（落盘成功/删回原文）：复位编辑标记，重新武装跟随。
                // 挂 draw 帧头 = 只对当前显示条目惰性生效（flush 失败时 state 层
                // content 已先写不回滚，同样收敛复位——语义见 change 档案 D6）
                draft.edited = false;
            }
            if !draft.edited && draft.base != entry.content {
                // 用户没改过（未编辑或已收敛），外部已更新 → 跟随
                *draft = LocalDraft {
                    text: entry.content.clone(),
                    base: entry.content.clone(),
                    edited: false,
                };
            }
        }

        // 标题行：图标 + 标题 + 状态徽章。标题定宽截断（R4 N2：truncate 吃满
        // 剩余宽会把右侧徽章/行数顶出裁掉——同条目行 P0 根因，先给右侧留够
        // 状态徽章最长档「✗ 失败（详情见状态栏）」+行数+间距的定宽）。
        // 底对齐（title_row_bottom_aligned）：整行底边一条线（实机反馈 2026-12-16）
        title_row_bottom_aligned(ui, |ui| {
            ui.label(icon_label(icon::PAGE, "", 15.0).color(p.text_secondary));
            const TITLE_RESERVE: f32 = 380.0; // R5b ②：原 300 + 验证解析钮（状态徽章最长档+行数+钮+余量）
            let label_w = (ui.available_width() - TITLE_RESERVE).max(60.0);
            ui.allocate_ui(egui::Vec2::new(label_w, 20.0), |ui| {
                let title_resp = ui
                    .add(egui::Label::new(egui::RichText::new(&entry.title).heading()).truncate());
                theme::tooltip(&title_resp, &entry.title);
            });
            let status_map = self.edit_status.lock().expect("edit_status");
            match status_map.get(&entry.id) {
                Some(EditStatus::Pending) => {
                    ui.colored_label(p.text_secondary, "…（编辑中）");
                }
                Some(EditStatus::Applied) => {
                    ui.colored_label(p.success, "✓ 已生效");
                }
                Some(EditStatus::Failed) => {
                    ui.colored_label(p.danger, "✗ 失败（详情见状态栏）");
                }
                None => {}
            }
            drop(status_map);
            ui.separator();
            ui.label(weak_small("正文自动生效，无需保存"));
            // 状态说明与行数字节同为 Small 弱化字——无分隔会连读成一句
            // （「…无需保存 1 行」）；与左侧「标题 │ 状态」同用分隔线
            ui.separator();
            // 行数字节并入标题行（同 remote/系统 hosts：消除 footer 账目 hack，
            // 2026-11-16 用户反馈「滚动条到不了底」）；借用计数不 clone 全文（R4 N6a）
            let (lines, bytes) = self
                .drafts
                .get(&entry.id)
                .map(|d| (d.text.lines().count(), d.text.len()))
                .unwrap_or_else(|| (entry.content.lines().count(), entry.content.len()));
            ui.label(weak_small(format!("{lines} 行 · {bytes} B")));
            // 「验证解析」（r5b-plan §3.2）：草稿正文优先——刚改完未落盘也能验
            let draft_text = self
                .drafts
                .get(&entry.id)
                .map(|d| d.text.clone())
                .unwrap_or_else(|| entry.content.clone());
            self.draw_verify_button(ui, &entry.id, draft_text);
        });
        ui.separator();
        // 跨条目重名内联警示（r5b-plan §1.4，内容区顶部；卡外但与卡水平对齐）
        if let Some(w) = dup_warning_line(&self.app.read_state().dup_warnings, &entry.id) {
            align_with_card(ui, |ui| {
                ui.colored_label(p.warning, format!("⚠ {w}"));
            });
        }
        // 验证解析结果卡片（r5b-plan §3.2）
        self.draw_verify_panel(ui, &entry.id);

        let mut changed_this_frame = false;
        // 无独立 footer（2026-11-24 构图批卡化）：编辑器包进正文卡壳（B 档），
        // 高度账目以卡壳为界——正文高 = 卡内容可用高（卡 inner_margin 12×2 +
        // 描边 1px×2 由 Frame 账目吃掉：outer = content + inner_margin +
        // 2×stroke，卡底与面板底精确对齐；沿用面板级 edit_height 会溢卡底
        // ~26px）；「滚动条到不了底」治本契约的卡内延续；120 地板防面板极矮
        content_card_frame(ui.ctx().theme())
            .outer_margin(egui::Margin { left: 8, right: 8, top: 0, bottom: 0 })
            .show(ui, |card| {
                let edit_height = card.available_height().max(120.0);
                // per-entry id 作用域（UiBuilder::scope_id = Explicit IdSource，子 Ui 计数
                // 与父计数解耦）：库件 auto-id 落在 scope 基上——跨条目 undoer 隔离（否则
                // A/B 条目共享 id，B 中 Ctrl+Z 把 A 内容写进 B 缓冲 → changed→base→800ms
                // 自动 apply 落脏 hosts）+ 兄弟控件移位免疫（dup 警示/验证面板行数变化
                // 不改编辑器 id → 焦点/撤销历史/滚动不丢）
                card.scope_builder(
                    egui::UiBuilder::new().scope_id(Id::unique(("local-edit", entry.id.as_str()))),
                    |inner| {
                        // 宽度：库 multiline 默认撑满 desired(available)（库迭代㉙改）——
                        // 调用侧 spacing 覆盖已撤，唯一消费位零逐点覆盖
                        if let Some(draft) = self.drafts.get_mut(&entry.id) {
                            let resp = theme::multiline_text_edit(
                                inner,
                                &mut draft.text,
                                "输入 hosts 条目，一行一条…",
                                Some(edit_height),
                            );
                            // 可访问名覆盖：显式传 MultilineTextInput（传 TextInput 会把库
                            // 内建 role 打回）+ label「条目正文」——读屏/kittest 断言名不变
                            resp.widget_info(|| {
                                egui::WidgetInfo::labeled(
                                    egui::Role::MultilineTextInput,
                                    true,
                                    "条目正文",
                                )
                            });
                            changed_this_frame = resp.changed();
                        }
                    },
                );
            });

        if changed_this_frame {
            // 用户已输入：置编辑标记 + base 同步输入（外部跟随失效）——以当前输入
            // 为准；undo（Ctrl+Z）同走 changed 帧，语义一致
            if let Some(draft) = self.drafts.get_mut(&entry.id) {
                draft.base = draft.text.clone();
                draft.edited = true;
            }
            self.pending_flush.insert(entry.id.clone(), Instant::now());
            self.edit_status
                .lock()
                .expect("edit_status")
                .insert(entry.id.clone(), EditStatus::Pending);
        }
    }

    /// remote 编辑器：标题行（图标+标题+只读徽章+右缘刷新图标钮）+ 缓存正文
    /// 只读高亮（§8.4/§8.5；url/间隔/上次刷新在 ✏ 配置弹窗）。
    /// 用户反馈（2026-11-15）：注解文字（remote 缓存/只读/语法高亮）对用户无意义，
    /// 只留「只读」徽章；刷新按钮纯图标。
    fn draw_remote_editor(&mut self, ui: &mut egui::Ui, entry: &Entry) {
        let p = theme::palette(ui.ctx().theme());
        let mut refresh_clicked = false;
        // LTR 横排 + 弹簧右贴 + 底对齐（实机反馈 2026-12-16「按底部对齐」：
        // 原 horizontal 中线对齐底边参差 3px；title_row_bottom_aligned 固定
        // 行高 32 + cross_align=Max）。视觉序与原 RTL 形态一致：meta 在左、
        // 图标+标题居中组、验证/刷新贴右。刷新中 = 进度环占位防重连点
        //（§8.4 刷新零反馈修复）
        title_row_bottom_aligned(ui, |ui| {
            // 上次刷新时间进标题行（R5 UE #4③：原藏在 ✏ 弹窗里，自动刷新
            // 是否在正常跑用户不可见）
            if let Some(ms) = entry.last_refresh_ms {
                ui.label(weak_small(format!("· 刷新于 {}", fmt_ms(ms))));
            }
            // 行数字节并入标题行（原独立 footer 与 ScrollArea 的 -28 账目 hack
            // 让「滚动条到不了底」，2026-11-16 用户反馈）
            ui.label(weak_small(format!(
                "{} 行 · {} B",
                entry.content.lines().count(),
                entry.content.len()
            )));
            ui.add_space(8.0);
            ui.label(icon_label(icon::GLOBE, "", 15.0).color(p.text_secondary));
            // 定宽截断（R4 N2）：truncate 吃满会把右侧元素顶出左缘；预算 =
            // 标题之后一切：间距4 + 只读徽章~40 + 右组110（验证钮 84 见
            // busy 占位实测 + 刷新钮 26）
            const TITLE_RESERVE: f32 = 4.0 + 40.0 + 84.0 + 26.0;
            let label_w = (ui.available_width() - TITLE_RESERVE).max(60.0);
            let title_resp = ui.add_sized(
                [label_w, 20.0],
                egui::Label::new(egui::RichText::new(&entry.title).heading()).truncate(),
            );
            theme::tooltip(&title_resp, &entry.title);
            ui.add_space(4.0);
            readonly_badge(ui);
            // 弹簧：右组贴右缘（验证钮 84 + 刷新钮/进度环 26，无间距）
            const RIGHT_GROUP_W: f32 = 84.0 + 26.0;
            ui.add_space((ui.available_width() - RIGHT_GROUP_W).max(0.0));
            // 「验证解析」（r5b-plan §3.2）：remote 验证缓存正文（只读）
            self.draw_verify_button(ui, &entry.id, entry.content.clone());
            if self
                .refreshing
                .lock()
                .expect("refreshing")
                .contains(&entry.id)
            {
                // 26×26 与 icon_button 命中区等尺寸占位，刷新开始/结束行高
                // 不跳（布局审计 #2-7）；环经子 Ui 限位槽 rect 居中绘制
                //（progress_ring 是立即绘制函数，ui.put 不可编译——new_child
                // 复刻 put 的居中布局语义）
                let (rect, _) =
                    ui.allocate_exact_size(egui::Vec2::splat(26.0), egui::Sense::hover());
                let mut slot = ui.new_child(
                    egui::UiBuilder::new().max_rect(rect).layout(
                        egui::Layout::centered_and_justified(egui::Direction::TopDown),
                    ),
                );
                let ring_resp = theme::progress_ring(&mut slot, None, 16.0);
                theme::tooltip(&ring_resp, "正在刷新…");
            } else if icon_button(ui, icon::REFRESH, 14.0, "立即刷新（写入缓存）").clicked()
            {
                refresh_clicked = true;
            }
        });
        ui.separator();
        // 失败/等待行卡外但与卡水平对齐（align_with_card，同警示行）
        align_with_card(ui, |ui| {
            if let Some(err) = &entry.last_refresh_error {
                // 失败态内联（R5 UE #3）：「在失败中」与「从未尝试」可分辨——原判据
                // 只看 last_refresh_ms，首拉失败无限期假死在「等待首次拉取…」
                ui.colored_label(p.danger, format!("上次拉取失败：{err}"));
                ui.label(
                    egui::RichText::new("每 30s 自动重试；URL 填错时点 ✏ 修改（改址后立即补拉）")
                        .text_style(egui::TextStyle::Small)
                        .color(p.text_secondary),
                );
            } else if entry.last_refresh_ms.is_none() {
                // 新建 remote 未拉取（UE 审计 #5）：空正文不再只是「0 行 · 0 B」
                ui.label(
                    egui::RichText::new("等待首次拉取…")
                        .text_style(egui::TextStyle::Small)
                        .color(p.text_muted),
                );
            }
        });
        // 跨条目重名内联警示（r5b-plan §1.4，内容区顶部，与 local 编辑器同位；
        // 卡外但与卡水平对齐）
        if let Some(w) = dup_warning_line(&self.app.read_state().dup_warnings, &entry.id) {
            align_with_card(ui, |ui| {
                ui.colored_label(p.warning, format!("⚠ {w}"));
            });
        }
        // 验证解析结果卡片（r5b-plan §3.2，与 local 编辑器同位）
        self.draw_verify_panel(ui, &entry.id);

        // 无独立 footer（2026-11-24 构图批卡化）：缓存正文包正文卡壳——瞬态行
        // （拉取失败/等待首拉/重名/验证面板）留卡外面板层（跟随标题行所在层）；
        // ScrollArea auto_shrink(false) 撑满卡内容可用高（高度账目以卡壳为界，
        // 卡底与面板底精确对齐；「滚动条到不了底」治本契约的卡内延续）
        content_card_frame(ui.ctx().theme())
            .outer_margin(egui::Margin { left: 8, right: 8, top: 0, bottom: 0 })
            .show(ui, |ui| {
                egui::ScrollArea::vertical()
                    .auto_shrink(false)
                    .show(ui, |ui| Self::draw_hosts_code_view(ui, &entry.content));
            });

        if refresh_clicked {
            let id = entry.id.clone();
            let busy = self.refreshing.lock().expect("refreshing").contains(&id);
            if !busy {
                // 内容快照：完成后对比，给「已更新/无变化」显式反馈（§8.4 刷新零反馈修复）
                let before = self
                    .app
                    .read_state()
                    .entries
                    .iter()
                    .find(|e| e.id == id)
                    .map(|e| e.content.clone());
                self.refreshing
                    .lock()
                    .expect("refreshing")
                    .insert(id.clone());
                let app = self.app.clone();
                let err = self.last_error.clone();
                let info = self.last_info.clone();
                let refreshing = self.refreshing.clone();
                self.spawn(async move {
                    let result = crate::remote::refresh_entry_and_apply(
                        &app,
                        &app.client,
                        &id,
                        crate::apply::ConflictPolicy::Ask,
                    )
                    .await;
                    refreshing.lock().expect("refreshing").remove(&id);
                    match result {
                        Ok(outcome) => {
                            // apply 段失败不再被吞（r5b-plan §2.3 决议 4）：缓存已更新
                            // 但 hosts 未应用（冲突待处理等）必须显式可见
                            if let Some(apply_err) = outcome.apply_error {
                                err.set(format!("刷新完成，但系统 hosts 未应用：{apply_err}"));
                                return;
                            }
                            let changed = outcome.changed
                                || before
                                    .map(|b| {
                                        b != app
                                            .read_state()
                                            .entries
                                            .iter()
                                            .find(|e| e.id == id)
                                            .map(|e| e.content.clone())
                                            .unwrap_or_default()
                                    })
                                    .unwrap_or(true);
                            *info.lock().expect("last_info") = Some(if changed {
                                "刷新完成：内容已更新".into()
                            } else {
                                "刷新完成：与缓存一致".into()
                            });
                        }
                        Err(e) => {
                            err.set(format!("刷新 remote 条目失败: {e}"));
                        }
                    }
                });
            }
        }
    }

    /// 只读高亮代码视图（§7.2 机制保留）：每行 [行号][语法高亮]。
    /// 行数上限护栏：>5000 行只渲染前 5000（remote 大订阅防卡帧）
    fn draw_hosts_code_view(ui: &mut egui::Ui, content: &str) {
        let p = theme::palette(ui.ctx().theme());
        const MAX_LINES: usize = 5000;
        for (i, line) in content.lines().enumerate() {
            if i >= MAX_LINES {
                break;
            }
            let line = line.trim_end_matches('\r');
            ui.horizontal(|ui| {
                ui.label(
                    egui::RichText::new(format!("{:>4}", i + 1))
                        .size(12.0)
                        .color(p.text_muted)
                        .family(egui::FontFamily::Proportional),
                );
                // 内容行可选（可复制是内容区真实需求；界面 chrome 文字已全局
                // selectable_labels=false——I-beam 只属于这里与输入框）
                ui.add(
                    egui::Label::new(theme::hosts_line_job(
                        line,
                        p,
                        theme::syntax_colors(ui.ctx().theme()),
                    ))
                    .selectable(true),
                );
            });
        }
        let total = content.lines().count();
        if total == 0 {
            ui.colored_label(p.text_muted, "（空）");
        } else if total > MAX_LINES {
            ui.label(weak_small(format!("（仅渲染前 {MAX_LINES} 行，共 {total} 行）")));
        }
    }

    /// 「系统 hosts」只读视图：标题行（图标+标题+只读徽章+右缘刷新图标钮）与
    /// remote 编辑器标题行同构降噪（§8.4：只读徽章统一、刷新=纯图标钮全视图统一）
    fn draw_system_hosts_view(&mut self, ui: &mut egui::Ui) {
        let p = theme::palette(ui.ctx().theme());
        // 标题行统计：短锁取预计算二元组（不逐帧克隆/扫描全文）
        let stats = {
            let g = self.system_hosts_cache.lock().expect("sys_hosts");
            match &*g {
                SysHostsCache::Loaded {
                    line_count, bytes, ..
                } => Some((*line_count, *bytes)),
                _ => None,
            }
        };
        // LTR 横排 + 弹簧右贴 + 底对齐（同 remote 标题行：title_row_bottom_aligned
        // 固定行高 32 + cross_align=Max）。视觉序与原 RTL 形态一致：meta 在左、
        // 图标+标题组居中左、只读徽章、刷新钮贴右缘
        title_row_bottom_aligned(ui, |ui| {
            // 行数字节并入标题行（同 remote：消除 footer 账目 hack）
            if let Some((lines, bytes)) = stats {
                ui.label(weak_small(format!("{lines} 行 · {bytes} B")));
            }
            // add_space 隔开行数与图标（同 remote 标题行）
            ui.add_space(8.0);
            ui.label(icon_label(icon::MONITOR, "", 15.0).color(p.text_secondary));
            ui.heading("系统 hosts");
            ui.add_space(4.0);
            readonly_badge(ui);
            // 弹簧：刷新钮贴右缘（宽 = icon_button 命中区 26）
            ui.add_space((ui.available_width() - 26.0).max(0.0));
            if icon_button(
                ui,
                icon::REFRESH,
                14.0,
                "重新读取系统 hosts\n\n误改回退备份：%APPDATA%\\rust-switchhosts\\hosts.bak（首次备份固定为 hosts.bak-first）",
            )
            .clicked()
            {
                self.load_system_hosts();
            }
        });
        ui.separator();

        // 先窥判别（短锁），再行动——Loaded 渲染持锁直接借正文（零克隆），
        // Unloaded/Loading 分支先放锁再 load（load 重入同一锁，防死锁）
        enum SysView {
            ToLoad,
            Failed(String),
            Loaded,
        }
        let view = {
            let g = self.system_hosts_cache.lock().expect("sys_hosts");
            match &*g {
                SysHostsCache::Unloaded | SysHostsCache::Loading => SysView::ToLoad,
                SysHostsCache::Failed(e) => SysView::Failed(e.clone()),
                SysHostsCache::Loaded { .. } => SysView::Loaded,
            }
        };
        match view {
            SysView::Loaded => {
                let g = self.system_hosts_cache.lock().expect("sys_hosts");
                if let SysHostsCache::Loaded { content, .. } = &*g {
                    // 无独立 footer（2026-11-24 构图批卡化）：系统 hosts 正文包正文
                    // 卡壳——加载中/失败行留卡外面板层（跟随标题行所在层，B 档）；
                    // ScrollArea auto_shrink(false) 撑满卡内容可用高（高度账目以
                    // 卡壳为界，卡底与面板底精确对齐）
                    content_card_frame(ui.ctx().theme())
                        .outer_margin(egui::Margin { left: 8, right: 8, top: 0, bottom: 0 })
                        .show(ui, |ui| {
                            egui::ScrollArea::vertical()
                                .auto_shrink(false)
                                .show(ui, |ui| Self::draw_hosts_code_view(ui, content));
                        });
                }
            }
            SysView::Failed(e) => {
                // 读失败不再自动重拉（哨兵），内联错误 + 手动重试（R3 P2#8）
                ui.centered_and_justified(|ui| {
                    ui.colored_label(p.danger, e);
                });
                ui.with_layout(egui::Layout::top_down(egui::Align::Center), |ui| {
                    if ui.button("重试读取").clicked() {
                        self.load_system_hosts();
                    }
                });
            }
            SysView::ToLoad => {
                self.load_system_hosts();
                ui.centered_and_justified(|ui| {
                    ui.colored_label(p.text_muted, "加载中…");
                });
            }
        }
    }

    // ------------------------------------------------------------------
    // 状态栏
    // ------------------------------------------------------------------

    fn draw_status_bar(&mut self, ui: &mut egui::Ui) {
        egui::Panel::bottom("status").show(ui, |ui| {
            let app = &self.app;
            let elevated = self.elevated;
            let last_error = self.last_error.clone();
            let last_info = self.last_info.clone();
            let p = theme::palette(ui.ctx().theme());
            // 冲突重开旗标（闭包持 &self.app 不可变借用，error 复位移到闭包外
            // 统一执行——两个重开入口 = 新动作周期，r3-M-r3-10）
            let mut conflict_reopen = false;
            ui.horizontal(|ui| {
                let st = app.read_state();
                // 长错误详情先取出（drop 前借 st），统一画在行尾反馈区（R4 N5：
                // 行首 Extend 段会把 MCP/提权段全顶出窗口——概览段恒短、详情段
                // 归拢行尾 truncate）
                let apply_fail =
                    st.apply_status.as_ref().filter(|a| !a.ok).map(|a| {
                        format!("✗ apply 失败: {}", a.error.as_deref().unwrap_or("未知错误"))
                    });
                let post_cmd_fail = st
                    .apply_status
                    .as_ref()
                    .and_then(|a| a.post_cmd_error.clone())
                    .map(|e| format!("后置命令 ✗ {e}"));
                match &st.apply_status {
                    Some(a) if a.ok => {
                        let time = chrono::DateTime::from_timestamp_millis(a.at_ms)
                            .map(|t| {
                                t.with_timezone(&chrono::Local)
                                    .format("%H:%M:%S")
                                    .to_string()
                            })
                            .unwrap_or_default();
                        let mut text = format!("✓ 已应用 {time}");
                        // 字节数/遗留剥离不进状态栏（对用户无意义，仅 MCP apply_hosts 返回）；
                        // 可疑行是真实警示，>0 才显示（悬停说明含义，UE 审计 #20）
                        if a.invalid_lines > 0 {
                            text.push_str(&format!(" · 可疑行:{}", a.invalid_lines));
                        }
                        let applied_resp = ui.label(text);
                        theme::tooltip(
                            &applied_resp,
                            "可疑行 = 不符合「IP + 主机名」标准格式的行，已原样写入但不参与映射",
                        );
                    }
                    // 失败态行首只放短标记（详情见行尾反馈区）
                    Some(_) => {
                        ui.colored_label(p.danger, "apply ✗");
                    }
                    None => {
                        ui.colored_label(p.text_muted, "尚未应用过");
                    }
                }
                // 跨条目重名段（r5b-plan §1.4）：描述条目投影，独立于 apply 成败；
                // 与「可疑行」同款交互（>0 才出现、悬停解释）
                let dup_n = st.dup_warnings.groups.len() + st.dup_warnings.truncated;
                if dup_n > 0 {
                    let tip = dup_tooltip(&st.dup_warnings);
                    let dup_resp = ui.colored_label(p.warning, format!("· 重名:{dup_n}"));
                    theme::tooltip(&dup_resp, tip);
                }
                // 区块外部修改冲突段（r5b-plan §2.4）：写入已暂缓的常驻可见态
                let conflict_pending = st.pending_conflict.is_some();
                let conflict_dismissed = st.conflict_dismissed;
                if conflict_pending {
                    let conflict_resp = ui.colored_label(
                        p.warning,
                        if conflict_dismissed {
                            "· hosts 待处理 ⚠（已暂缓）"
                        } else {
                            "· hosts 待处理 ⚠"
                        },
                    );
                    theme::tooltip(
                        &conflict_resp,
                        "系统 hosts 托管区块被外部修改，写入已暂缓；点行尾「处理冲突」选择覆盖重写或导入为条目",
                    );
                }
                ui.separator();
                match (&st.mcp_status.error, st.mcp_status.running) {
                    (Some(err), _) => {
                        ui.colored_label(p.danger, format!("MCP ✗ {err}（5s 后重试）"));
                    }
                    (None, true) => {
                        ui.colored_label(
                            p.success,
                            format!("MCP ✓ 127.0.0.1:{}", st.mcp_status.port),
                        );
                    }
                    (None, false) => {
                        ui.colored_label(p.text_secondary, "MCP ✗ 已停用");
                    }
                }
                // 热键段可选：separator 跟随内容（无条件画会在热键错误为 None 时
                // 与下一段 separator 夹出「未知空隙」，2026-11-16 用户反馈）
                if let Some(err) = &st.hotkey_error {
                    ui.separator();
                    ui.colored_label(p.warning, format!("热键 ✗ {err}"));
                }
                // 提权段恒有内容（✓/✗ 二态），前置 separator 无条件；
                // 热键段 separator 已随内容条件化，热键 None 时不会出现双线空隙
                ui.separator();
                if elevated {
                    ui.colored_label(p.success, "提权 ✓");
                } else {
                    ui.colored_label(p.warning, "未提权（写 hosts 会失败）");
                }
                drop(st);
                // 行尾反馈区：长错误全 truncate + tooltip（R4 N5）
                if let Some(t) = apply_fail {
                    ui.separator();
                    let apply_fail_resp =
                        ui.add(egui::Label::new(egui::RichText::new(&t).color(p.danger)).truncate());
                    theme::tooltip(
                        &apply_fail_resp,
                        format!(
                            "{t}\n\n回退兜底：滚动备份 hosts.bak / hosts.bak-first 在 %APPDATA%\\rust-switchhosts\\"
                        ),
                    );
                    // 重试应用（R5 UE #2）：apply 失败不再死路——环境性失败（杀软
                    // 锁文件等）修好后可手动重触发，不必「随便改点东西」。
                    // 冲突未决态下盲目重试只会再吃一次跳写失败 → 改为重开冲突模态
                    //（r5b-plan §2.4：状态栏联动）
                    if icon_button(ui, icon::REFRESH, 12.0, "重新应用（重试写入系统 hosts）")
                        .clicked()
                    {
                        if conflict_pending {
                            // 重开 = 新动作周期：dismissed 复位（error 复位随旗标
                            // 在闭包外统一执行，r3-M-r3-10）
                            self.app.write_state().conflict_dismissed = false;
                            conflict_reopen = true;
                        } else {
                            let app = self.app.clone();
                            let err = self.last_error.clone();
                            self.spawn(async move {
                                let r = app.apply_now().await;
                                if !r.ok {
                                    if let Some(e) = r.error {
                                        err.set(format!("重试 apply 失败: {e}"));
                                    }
                                }
                            });
                        }
                    }
                }
                // 冲突处理入口（r5b-plan §2.4）：模态被「暂不处理」关掉后从这里重开
                if conflict_pending {
                    ui.separator();
                    if ui.button("处理冲突").clicked() {
                        // 重开 = 新动作周期：dismissed 复位（error 复位随旗标在
                        // 闭包外统一执行，r3-M-r3-10）
                        self.app.write_state().conflict_dismissed = false;
                        conflict_reopen = true;
                    }
                }
                if let Some(t) = post_cmd_fail {
                    ui.separator();
                    let post_cmd_resp =
                        ui.add(egui::Label::new(egui::RichText::new(&t).color(p.warning)).truncate());
                    theme::tooltip(&post_cmd_resp, &t);
                }
                // 错误仅 10s 新鲜期显示（旧错误永驻误导新操作，UE 审计 #22）
                if let Some(err) = last_error.fresh() {
                    ui.separator();
                    let last_err_resp =
                        ui.add(egui::Label::new(egui::RichText::new(&err).color(p.danger)).truncate());
                    theme::tooltip(&last_err_resp, &err);
                }
                if let Some(info) = last_info.lock().expect("last_info").as_ref() {
                    ui.separator();
                    let last_info_resp =
                        ui.add(egui::Label::new(egui::RichText::new(info).color(p.accent)).truncate());
                    theme::tooltip(&last_info_resp, info);
                }
            });
            // 冲突重开入口的 error 复位（r3-M-r3-10）：重开 = 新动作周期，
            // 避免陈旧红字（旗标在闭包内置位——闭包持 &self.app 不可变借用）
            if conflict_reopen {
                self.conflict_action_error = None;
            }
        });
    }

    // ------------------------------------------------------------------
    // 弹窗：编辑/设置为复杂表单保持 egui 0.38 Modal（居中 + 自带背景压暗；
    // should_close 统一处理点外部/Esc，ui-style.md §8.5）；删除确认/区块
    // 冲突三选/导入错误/导入预览四处标准内容对话框已换库 ContentDialog
    //（烟层纯模态点烟层不关、命令钮点击必关、退场写回收敛——见各 draw
    // 函数与 theme.rs 转发区）
    // ------------------------------------------------------------------

    fn draw_edit_dialog(&mut self, ui: &mut egui::Ui) {
        let Some(mut dlg) = self.edit_dialog.take() else {
            return;
        };
        let p = theme::palette(ui.ctx().theme());
        let creating = dlg.edit_id.is_none();
        let modal_title = if creating {
            "新建条目"
        } else {
            "编辑条目"
        };
        let mut save: Option<(String, EntryKind, String, Option<u64>)> = None;
        let res = egui::Modal::new(Id::unique("edit-dialog")).show(ui.ctx(), |ui| {
            // 宽度双夹（§8.6 同款）：Modal 是 Area 首帧 max_rect=600×400 默认值，
            // 只设 min 会被 RTL 底部按钮行锁死在 600px 宽（布局审计 #2-1）
            ui.set_min_width(420.0);
            ui.set_max_width(420.0);
            ui.heading(modal_title);
            ui.separator();
            let mut save_clicked = false;
            // 表单标签列对齐（R3 视觉 P2-2：流式标签让值控件左缘锯齿状）——
            // 固定 96px 标签列，值控件共享左缘（form 风格：值靠列不靠右）

            // 标题（Enter = 保存，UE 审计 #6：唯一文本输入的主提交键）
            ui.horizontal(|ui| {
                ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                    ui.set_min_width(96.0);
                    ui.label("标题");
                });
                let title_resp = ui.scope(|ui| {
                    ui.spacing_mut().text_edit_width = 300.0;
                    theme::text_edit_with_hint(ui, &mut dlg.title, "必填")
                })
                .inner;
                if title_resp.lost_focus()
                    && ui.input(|i| i.key_pressed(egui::Key::Enter))
                    // Enter 路径守卫（R3 P2#11）：在途保存时再按 Enter 会双发
                    && !dlg.save_in_flight
                {
                    save_clicked = true;
                }
            });
            // 类型（新建可选；编辑只读徽章——创建后不可改，§8.5）
            ui.horizontal(|ui| {
                ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                    ui.set_min_width(96.0);
                    ui.label("类型");
                });
                if creating {
                    // 连体分段（R3 视觉 P2-3）；RTL 行内先加的在右 = local 在左
                    // 绘制 LTR：local 左 / remote 右（与旧版视觉序一致）
                    let items = [(Some(icon::PAGE), "local"), (Some(icon::GLOBE), "remote")];
                    let active = if dlg.kind == EntryKind::Local { 0 } else { 1 };
                    if let Some(i) = seg_control(ui, &items, active) {
                        dlg.kind = if i == 0 {
                            EntryKind::Local
                        } else {
                            EntryKind::Remote
                        };
                    }
                } else {
                    // 类型只读徽章（R3 视觉 P2-4）：胶囊形，说明文字分离
                    let (name, glyph) = match dlg.kind {
                        EntryKind::Local => ("local", icon::PAGE),
                        EntryKind::Remote => ("remote", icon::GLOBE),
                    };
                    egui::Frame::new()
                        .fill(p.faint_bg)
                        .stroke(egui::Stroke::new(1.0, p.border_default))
                        .corner_radius(egui::CornerRadius::same(4))
                        .inner_margin(egui::Margin::symmetric(6, 2))
                        .show(ui, |ui| {
                            ui.label(
                                egui::RichText::new(format!(
                                    "{} {name}",
                                    theme::icon_text(glyph, 11.0).text()
                                ))
                                .size(11.0)
                                .color(p.text_secondary),
                            );
                        });
                    ui.label(weak_small("（创建后不可改）"));
                }
            });
            // URL / 刷新间隔（仅 remote）
            if dlg.kind == EntryKind::Remote {
                ui.horizontal(|ui| {
                    ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                        ui.set_min_width(96.0);
                        ui.label("URL");
                    });
                    ui.scope(|ui| {
                        ui.spacing_mut().text_edit_width = 300.0;
                        theme::text_edit_with_hint(ui, &mut dlg.url, "https://…")
                    });
                });
                // URL 变更提示（§8.5 :586-588 正典承诺兑现，F7/I6）：编辑 remote
                // 且 URL ≠ 原值（trim 后比较，r1-M6）→ muted 提示句；原值从
                // entries 读（新建无原值无提示）
                if !creating {
                    let original = dlg
                        .edit_id
                        .as_deref()
                        .and_then(|id| self.current_entry(id))
                        .and_then(|e| e.url.clone());
                    if let Some(orig) = original {
                        if dlg.url.trim() != orig.trim() {
                            ui.label(
                                egui::RichText::new("URL 已变更，保存后自动拉取新地址")
                                    .size(11.0)
                                    .color(p.text_muted),
                            );
                        }
                    }
                }
                ui.horizontal(|ui| {
                    ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                        ui.set_min_width(96.0);
                        ui.label("刷新间隔");
                    });
                    // 库 combo_box（阶段二迁移①，值枚举映射见 change 20-api §2.2）：
                    // 非预设旧值置顶展示且恒选中，点置顶项保值不静默改数据（§8.2）
                    let preset = IntervalChoice::from_secs(dlg.interval);
                    let is_custom = dlg.interval_custom_label.is_some() || preset.is_none();
                    let mut selected = Some(match (&dlg.interval_custom_label, preset) {
                        (Some(_), _) | (None, None) => IntervalOpt::Custom,
                        (None, Some(c)) => IntervalOpt::Preset(c),
                    });
                    let mut alternatives = Vec::new();
                    if is_custom {
                        // 置顶项：标签在场用标签；防御分支（标签丢失而值在的数据
                        // 异常态）→「自定义 N 秒」进项集与 selected 同值——否则
                        // selected=Custom 不在项集显 placeholder（违反恒有值 D3；
                        // unwrap_or_default 的 None 支不可达：None 已被 Off 吸收）
                        let label = dlg.interval_custom_label.clone().unwrap_or_else(|| {
                            format!("自定义 {} 秒", dlg.interval.unwrap_or_default())
                        });
                        alternatives.push((IntervalOpt::Custom, label));
                    }
                    for c in IntervalChoice::PRESETS {
                        alternatives.push((IntervalOpt::Preset(c), c.label().to_string()));
                    }
                    theme::combo_box(ui, &mut selected, "请选择", alternatives);
                    // 事件载体：库 API 返回 ()，唯一载体是被原地改写的 selected
                    // ——调用后读取做副作用（Some(Custom)=保值无操作）；无点击时
                    // selected 恒等当前值，赋值为幂等无操作
                    if let Some(IntervalOpt::Preset(c)) = selected {
                        dlg.interval = c.secs();
                        dlg.interval_custom_label = None;
                    }
                });
            }
            // 上次刷新（编辑 remote 只读）
            if !creating && dlg.kind == EntryKind::Remote {
                let time = dlg
                    .edit_id
                    .as_deref()
                    .and_then(|id| self.current_entry(id))
                    .and_then(|e| e.last_refresh_ms)
                    .map(fmt_ms)
                    .unwrap_or_else(|| "从未".to_string());
                ui.horizontal(|ui| {
                    ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                        ui.set_min_width(96.0);
                        ui.label("上次刷新");
                    });
                    ui.label(weak_small(time));
                });
            }
            // 校验红字
            if let Some(err) = &dlg.error {
                ui.colored_label(p.danger, err);
            }
            ui.separator();
            ui.horizontal(|ui| {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::TOP), |ui| {
                    if theme::filled_button(
                        ui,
                        if dlg.save_in_flight {
                            "保存中…"
                        } else {
                            "保存"
                        },
                        p.accent,
                        !dlg.save_in_flight,
                    )
                    .clicked()
                        || save_clicked
                    {
                        // 前端校验（state 层为最终权威，双保险 §8.5）
                        let title = dlg.title.trim().to_string();
                        if title.is_empty() {
                            dlg.error = Some("标题不能为空".into());
                        } else if dlg.kind == EntryKind::Remote
                            && !(dlg.url.starts_with("http://") || dlg.url.starts_with("https://"))
                        {
                            dlg.error = Some("URL 须以 http:// 或 https:// 开头".into());
                        } else {
                            dlg.error = None;
                            save = Some((
                                title,
                                dlg.kind,
                                dlg.url.trim().to_string(),
                                if dlg.kind == EntryKind::Remote {
                                    dlg.interval
                                } else {
                                    None
                                },
                            ));
                        }
                    }
                    // 保存中锁窗（F4/I2）：取消钮 disabled——「已取消的修改
                    // 实际生效 / 失败被吞」双泄漏堵点之一
                    if ui
                        .add_enabled(!dlg.save_in_flight, egui::Button::new("取消"))
                        .clicked()
                    {
                        ui.close();
                    }
                });
            });
        });
        // 保存中锁窗（F4/I2）：Esc / 点烟层统一走 Modal should_close 汇聚点
        //（egui 0.38 modal.rs:151-163——Esc 经 consume_key 亦达此处），
        // in-flight 期门控即堵死全部被动关闭通道；保存完成恢复（成功关 /
        // 失败留窗红字，poll_edit_save_result 既有链路）
        let close = !dlg.save_in_flight && res.should_close();
        if let Some((title, kind, url, interval)) = save {
            // 保存失败留在弹窗（§8.5，对齐删除弹窗 result 回传模式）：
            // in-flight 禁保存钮，结果由 poll_edit_save_result 消费
            dlg.save_in_flight = true;
            dlg.error = None;
            let result = self.edit_save_result.clone();
            if let Some(id) = &dlg.edit_id {
                // 编辑：部分更新（title 通吃；url/interval 仅 remote——
                // update_entry 内部校验并处理 url 变更清 last_refresh_ms）
                let app = self.app.clone();
                let id = id.clone();
                let t = Some(title);
                let u = (kind == EntryKind::Remote).then_some(url);
                // 三态（ue-feedback-chain 20-api §2）：remote 时 dlg.interval=None
                // = 显式清空（「关闭」终于生效）；local 传 None=跳过
                let i = (kind == EntryKind::Remote).then_some(dlg.interval);
                self.spawn(async move {
                    let r = match app
                        .update_entry(&id, t, u, i, crate::apply::ConflictPolicy::Ask)
                        .await
                    {
                        Ok(_) => Some((id, None)),
                        Err(e) => Some((id, Some(e.to_string()))),
                    };
                    *result.lock().expect("edit_save_result") = r;
                });
            } else {
                // 新建：GUI 默认 on=true（新建即生效，§8.5）；MCP 保持 on=false
                let app = self.app.clone();
                let u = if kind == EntryKind::Remote {
                    Some(url)
                } else {
                    None
                };
                self.spawn(async move {
                    let r = match app
                        .add_entry(
                            title, kind, None, u, interval, true,
                            crate::apply::ConflictPolicy::Ask,
                        )
                        .await
                    {
                        Ok((entry, _)) => Some((entry.id, None)),
                        Err(e) => Some((String::new(), Some(e.to_string()))),
                    };
                    *result.lock().expect("edit_save_result") = r;
                });
            }
        }
        if close {
            self.edit_dialog = None;
        } else {
            self.edit_dialog = Some(dlg);
        }
    }

    fn draw_delete_confirm(&mut self, ui: &mut egui::Ui) {
        let Some(mut d) = self.delete_confirm.take() else {
            return;
        };
        let p = theme::palette(ui.ctx().theme());
        let mut open = d.open;
        // 库 ContentDialog（20-api §5.1）：primary=删除 / secondary=取消 /
        // default=Primary（Enter 确认等价）；点击必关——Some(Primary) 帧 spawn
        // 后零写 open（库自转 Closing 退场写回），取消/Esc 零动作自动退场
        let dialog = theme::ContentDialog::new("删除条目")
            .primary("删除")
            .secondary("取消")
            .default_button(theme::ContentDialogButton::Primary);
        let ret = theme::content_dialog(
            ui.ctx(),
            Id::unique("delete-confirm"),
            &mut open,
            &dialog,
            |ui| {
                ui.label(format!("确定删除「{}」？", d.title));
                // 上下文摘要（R5 UE #7）：同名/雷同标题可分辨；「当前已生效」同时
                // 说明删除会立即改写系统 hosts
                ui.label(weak_small(&d.summary));
                ui.colored_label(
                    p.danger,
                    if d.summary.contains("当前已生效") {
                        "删除后不可恢复，且会立即从系统 hosts 移除其映射。"
                    } else {
                        "删除后不可恢复。"
                    },
                );
            },
            Option::<fn(theme::ContentDialogResult)>::None,
        );
        if ret == Some(theme::ContentDialogResult::Primary) {
            // Some(Primary) 帧：置双发防护 + spawn（err 走 last_error 既有通道；
            // 失败不再回弹窗——弹窗已随点击关闭，30-spec §3 修订）
            self.delete_in_flight = true;
            let app = self.app.clone();
            let err = self.last_error.clone();
            let result = self.delete_result.clone();
            let id = d.id.clone();
            self.spawn(async move {
                match app.delete_entry(&id, crate::apply::ConflictPolicy::Ask).await {
                    Ok(_) => {
                        *result.lock().expect("delete_result") = Some((id, None));
                    }
                    Err(e) => {
                        err.set(format!("删除条目失败: {e}"));
                        *result.lock().expect("delete_result") = Some((id, Some(e.to_string())));
                    }
                }
            });
        }
        // 转换帧收敛（prev=true 且库写回 false = 唯一可观测收敛信号，20-api §3）
        if d.open && !open {
            return; // delete_confirm 已 take = 清门
        }
        d.open = open;
        self.delete_confirm = Some(d);
    }

    /// import_error（async 写）→ UI 弹窗快照消费。hold 四字段逐字（r2-M-r2-5
    /// + r5-M-r5-3 自排除）：任一兄弟开着含退场期不 take——槽位保留待下帧
    ///（delete_confirm 退场期仍 Some，hold 到退场写回才放行时序正好正确；
    /// import_error_ui 自排除防退场窗口内第二错误被写回链静默吞没）
    fn poll_import_error(&mut self) {
        if self.delete_confirm.is_some()
            || self.import_preview.is_some()
            || self.conflict_modal_open
            || self.import_error_ui.is_some()
        {
            return;
        }
        if let Some(e) = self.import_error.lock().expect("import_error").take() {
            self.import_error_ui = Some(ImportErrorUi {
                text: e,
                open: true,
            });
        }
    }

    // -- 系统 hosts 区块外部修改冲突（r5b-plan §2.4）--------------------------

    /// 代际检查（r4-C-r4-1 + r5-I-r5-2 检测事件身份，20-api §3(5)）：pending
    /// Some 且 ((disk_block, expected_block) ≠ cache || conflict_saw_pending_none)
    /// → 新检测事件：刷 cache + 复位 in_flight/error + saw=false。二元组手工
    /// 比较（不加 derive 不触 state.rs，ConflictInfo 无 PartialEq）。
    /// 复位安全性依据 = io_gate 串行——新冲突的检出必在旧动作 apply 完成
    /// （io_gate 释放）之后，复位时旧动作必然已收口，不存在「复位放行第二
    /// 次 spawn 打架」。① 门开判定前与 ② 门开每帧共用本检查。
    fn conflict_generation_refresh(&mut self, pending: &Option<crate::state::ConflictInfo>) {
        let Some(info) = pending else {
            return;
        };
        let content_differs = match &self.conflict_info_cache {
            Some(c) => {
                c.disk_block != info.disk_block || c.expected_block != info.expected_block
            }
            None => true,
        };
        if content_differs || self.conflict_saw_pending_none {
            self.conflict_info_cache = Some(info.clone());
            self.conflict_in_flight = false;
            self.conflict_action_error = None;
            self.conflict_saw_pending_none = false;
        }
    }

    /// 冲突模态（三选，换库 ContentDialog，20-api §5.2）：primary=覆盖重写 /
    /// secondary=导入为条目 / close=暂不处理（Esc 同归 Some(None) 点击帧）；
    /// default 不设（Enter 无操作）；点烟层不再 = 暂不处理（D6）。
    /// 按钮只触发动作，**不清 pending**——清置由 state 层「实际写盘成功」统一
    /// 收敛（单一收敛点，防窗口期被另一 Ask apply 重新置位）。
    ///
    /// 状态收敛模型（20-api §3，最高优先纪律）：
    /// - 渲染门（conflict_modal_open）与库 open 值分离——清零信号只认
    ///   「传入 true 且库写回 false」的转换帧（r2-C-r2-1：程序关闭分支被
    ///   Closing 相位门禁排除，退场窗口内调用方置 open=false 不收敛无信号）；
    /// - 门开期间每帧必调库（dismissed 不在调库前早退；content 一律从
    ///   conflict_info_cache 渲染——退场帧 pending 可能已被清，r3-I-r3-4）；
    /// - 程序关闭触发 = `!conflict_routed && pending-None`（读显式字段，
    ///   r3-I-r3-1/r5-I-r5-1）；
    /// - 代际切换检测（r4-C-r4-1/r5-I-r5-2）：门开每帧 + 门关①判定前各查一次。
    fn draw_conflict_modal(&mut self, ui: &mut egui::Ui) {
        let pending = self.app.read_state().pending_conflict.clone();
        // 帧尾见证置位（r5-I-r5-2）：观察 None 即置位、Some 帧不清（|= 单向）。
        // 置位在 ⑤ 早退 return 之前执行（r6-M-r6-2 钉死落位——含 ⑤ 早退帧）
        self.conflict_saw_pending_none |= pending.is_none();
        // ⑤ pending-None 且门关 → 原样 return（in_flight/error 复位保留 =
        // 成功路径 in_flight 复位唯一承载点，r4-I-r4-1；stamp 无挂——门没开过
        // 就没有 stamp）
        if pending.is_none() && !self.conflict_modal_open {
            self.conflict_in_flight = false;
            self.conflict_action_error = None;
            return;
        }
        if self.conflict_modal_open {
            // ② 门开期间：帧首代际检查（判据同①含 saw_pending_none 臂）——
            // 命中新代刷 cache（内容当帧跟随，活视图语义保持）
            self.conflict_generation_refresh(&pending);
        } else {
            // ① 打开门判定：代际检查先行（门关时也查，r4-C-r4-1）
            self.conflict_generation_refresh(&pending);
            let dismissed = self.app.read_state().conflict_dismissed;
            // 守卫三兄弟全关（单实例 stamp 唯一持有者判定的正向守卫，D7）+
            // 结果已知门**析取式**（r3-C-r3-1）：首开/手动重开 in_flight=false
            // 走第二支放行；失败重弹 error=Some 走第一支放行；「error=None &&
            // in_flight=true」（动作已点结果未知）两支皆不满足不开门（防闪弹）
            let siblings_closed = self.delete_confirm.is_none()
                && self.import_preview.is_none()
                && self.import_error_ui.is_none();
            let result_known =
                self.conflict_action_error.is_some() || !self.conflict_in_flight;
            if pending.is_none()
                || dismissed
                || !siblings_closed
                || !result_known
            {
                return;
            }
            // 门开成功帧：open=true + routed=false + cache=pending + saw=false
            self.conflict_modal_open = true;
            self.conflict_routed = false;
            self.conflict_info_cache = pending.clone();
            self.conflict_saw_pending_none = false;
        }
        // ④a 程序关闭触发（r5-I-r5-1）：门开期间 state 层收敛清 pending
        //（MCP 覆写成功/外部还原后 apply 成功）且从未路由 → 传 open=false
        //（库程序关闭分支只看相位不看 open 值 :421-431——模态立即消失无退场
        // 动画，现状 pending-None 即消失语义保持）
        let mut open = self.conflict_modal_open;
        if !self.conflict_routed && pending.is_none() {
            open = false;
        }
        let p = theme::palette(ui.ctx().theme());
        let dialog = theme::ContentDialog::new("系统 hosts 区块被外部修改")
            .primary("覆盖重写")
            .secondary("导入为条目")
            .close("暂不处理")
            .primary_enabled(!self.conflict_in_flight)
            .secondary_enabled(!self.conflict_in_flight);
        // close=暂不处理恒可用（官方无 IsCloseButtonEnabled——「保证永远有出路」）
        let ret = theme::content_dialog(
            ui.ctx(),
            Id::unique("conflict-modal"),
            &mut open,
            &dialog,
            |ui| {
                // content 一律从 conflict_info_cache 渲染（退场窗口内 state 层
                // 可能已清 pending——每帧 clone pending 的做法在退场帧无数据源，
                // r3-I-r3-4）
                let Some(info) = self.conflict_info_cache.clone() else {
                    return;
                };
                ui.label("本工具上次写入的托管区块与磁盘当前内容不一致（可能被手工编辑或其他工具改写），继续应用会覆盖这些修改。");
                ui.label(weak_small("区块完整内容亦可在「系统 hosts」视图查看；选择覆盖时，原内容会先存入滚动备份 hosts.bak。"));
                egui::ScrollArea::vertical()
                    .max_height(180.0)
                    .id_salt("conflict-disk-preview")
                    .show(ui, |ui| match &info.disk_block {
                        Some(b) => Self::draw_hosts_code_view(ui, b),
                        None => {
                            ui.colored_label(
                                p.warning,
                                "（托管区块标记已不存在——整块被外部移除）",
                            );
                        }
                    });
                // 本工具上次写入的区块（expected）折叠预览：用户可肉眼对比两侧
                // 差异（设计 §2.4「写明谁检测到什么」的内容层兑现）。开合态自管
                let collapsing = egui::CollapsingHeader::new("本工具上次写入的区块（展开对比）")
                    .id_salt("conflict-expected-preview")
                    .open(Some(self.conflict_expected_open))
                    .show(ui, |ui| {
                        egui::ScrollArea::vertical()
                            .max_height(180.0)
                            .id_salt("conflict-expected-code")
                            .show(ui, |ui| match &info.expected_block {
                                Some(b) => Self::draw_hosts_code_view(ui, b),
                                None => {
                                    ui.label(weak_small("（无快照）"));
                                }
                            });
                    });
                if collapsing.header_response.clicked() {
                    self.conflict_expected_open = !self.conflict_expected_open;
                }
                // 可访问性名：CollapsingHeader 的三角钮 egui 内建不带 label（读屏/
                // kittest 均不可辨），补标题语义名
                collapsing.header_response.widget_info(|| {
                    egui::WidgetInfo::labeled(
                        egui::Role::Button,
                        true,
                        "本工具上次写入的区块（展开对比）".to_string(),
                    )
                });
                if let Some(e) = &self.conflict_action_error {
                    ui.colored_label(p.danger, format!("操作失败：{e}"));
                }
            },
            Option::<fn(theme::ContentDialogResult)>::None,
        );
        // ③ 路由（点击帧；任一 Some(_) 帧同时置 routed=true——r3-I-r3-1）
        if let Some(r) = ret {
            self.conflict_routed = true;
            match r {
                theme::ContentDialogResult::Primary => self.conflict_overwrite(),
                theme::ContentDialogResult::Secondary => {
                    // disk_block 取自 conflict_info_cache——与所见一致
                    //（display-what-you-act-on，r6-M-r6-3）
                    let disk = self
                        .conflict_info_cache
                        .as_ref()
                        .and_then(|i| i.disk_block.clone());
                    self.conflict_import(disk.as_deref());
                }
                theme::ContentDialogResult::None => {
                    self.app.write_state().conflict_dismissed = true;
                }
            }
        }
        // ④ 收敛（互斥二选一）：转换帧（prev=true → 库写回 false 或程序关闭）
        // → 门清 + routed 随门复位；**cache 不清**（留作代际见证，r4-C-r4-1）
        if self.conflict_modal_open && !open {
            self.conflict_modal_open = false;
            self.conflict_routed = false;
        }
    }

    /// 覆盖重写：Overwrite apply（备份先行，外部内容进 hosts.bak）。成功由
    /// state 层收敛清除 pending；失败红字留模态（按钮恢复可点）
    fn conflict_overwrite(&mut self) {        if self.conflict_in_flight {
            return;
        }
        self.conflict_in_flight = true;
        self.conflict_action_error = None;
        let app = self.app.clone();
        let slot = self.conflict_result.clone();
        self.spawn(async move {
            let report = app
                .apply_now_policy(crate::apply::ConflictPolicy::Overwrite)
                .await;
            if !report.ok {
                *slot.lock().expect("conflict_result") =
                    Some(report.error.unwrap_or_else(|| "未知错误".into()));
            }
        });
    }

    /// 导入为条目：磁盘区块剥标记行后逐字成为新 local 条目（on=true），走
    /// resolve_conflict_import（Overwrite 单次落盘）；成功自动选中（§8.5）
    fn conflict_import(&mut self, disk_block: Option<&str>) {
        if self.conflict_in_flight {
            return;
        }
        let Some(disk) = disk_block else {
            // 标记整块被删：无内容可导入——显式回告，不静默
            self.conflict_action_error = Some(
                "区块标记已不存在，没有可导入的内容；请选择「覆盖重写」，或在「系统 hosts」视图手工查看当前文件".into(),
            );
            return;
        };
        self.conflict_in_flight = true;
        self.conflict_action_error = None;
        let content = crate::hosts::strip_all_marker_lines(disk);
        let title = format!(
            "导入自系统 hosts {}",
            chrono::Local::now().format("%Y-%m-%d %H:%M:%S")
        );
        let app = self.app.clone();
        let slot = self.conflict_result.clone();
        let pending = self.pending_select.clone();
        self.spawn(async move {
            match app.resolve_conflict_import(title, content).await {
                Ok((_, entry_id)) => {
                    *pending.lock().expect("pending_select") = Some(entry_id);
                }
                Err(e) => {
                    *slot.lock().expect("conflict_result") = Some(e);
                }
            }
        });
    }

    // -- 验证解析（r5b-plan §3.2）--------------------------------------------

    /// 发起「验证解析」：parse_mappings → 取前 50 → 共享层并发解析 → 结果面板。
    /// 全局单飞（防连点）；面板按条目 id 键控，切换条目即隐藏不保留陈旧结果
    fn spawn_verify(&mut self, entry_id: String, content: String) {
        {
            let g = self.verify_in_flight.lock().expect("verify_in_flight");
            if g.is_some() {
                return; // 单飞防重
            }
        }
        let mappings = crate::hosts::parse_mappings(&content);
        let total = mappings.len();
        let rows_source: Vec<crate::hosts::MappingEntry> =
            mappings.into_iter().take(50).collect();
        let hostnames: Vec<String> = rows_source.iter().map(|m| m.hostname.clone()).collect();
        *self.verify_in_flight.lock().expect("verify_in_flight") = Some(entry_id.clone());
        let in_flight = self.verify_in_flight.clone();
        let result_slot = self.verify_result.clone();
        self.spawn(async move {
            let outcomes = crate::resolve::resolve_hostnames(hostnames).await;
            let by_host: std::collections::HashMap<String, crate::resolve::ResolveOutcome> =
                outcomes
                    .into_iter()
                    .map(|o| (o.hostname.clone(), o))
                    .collect();
            let rows: Vec<VerifyRow> = rows_source
                .iter()
                .map(|m| {
                    let verdict = match by_host.get(&m.hostname) {
                        Some(o) => crate::resolve::verdict(&m.expected, o),
                        None => crate::resolve::Verdict::Fail("无结果".into()),
                    };
                    VerifyRow {
                        hostname: m.hostname.clone(),
                        expected: m.expected.clone(),
                        verdict,
                    }
                })
                .collect();
            let truncated_note =
                (total > 50).then(|| format!("共 {total} 个主机名，仅验证前 50"));
            *result_slot.lock().expect("verify_result") = Some(VerifyState {
                entry_id,
                rows,
                truncated_note,
            });
            *in_flight.lock().expect("verify_in_flight") = None;
        });
    }

    /// 「验证解析」标题行按钮（local 与 remote 共用）：in_flight 显示等尺寸
    /// 进度环占位（行高不跳，§8.4 刷新钮同款）；他条目验证中（全局单飞）→
    /// disabled + 指因提示常驻（F3/D3——替换原点击帧瞬态红字：一帧即逝 =
    /// 无反馈）
    fn draw_verify_button(&mut self, ui: &mut egui::Ui, entry_id: &str, content: String) {
        let busy = {
            let g = self.verify_in_flight.lock().expect("verify_in_flight");
            g.as_deref().map(|id| id == entry_id).unwrap_or(false)
        };
        if busy {
            // 84×26 与「验证解析」按钮等宽占位（行高不跳）；环经子 Ui 限位
            // 槽 rect 居中绘制（new_child 复刻 put 居中语义，刷新钮同款）
            let (rect, _) =
                ui.allocate_exact_size(egui::Vec2::new(84.0, 26.0), egui::Sense::hover());
            let mut slot = ui.new_child(
                egui::UiBuilder::new()
                    .max_rect(rect)
                    .layout(egui::Layout::centered_and_justified(egui::Direction::TopDown)),
            );
            let ring_resp = theme::progress_ring(&mut slot, None, 16.0);
            theme::tooltip(&ring_resp, "正在验证解析…");
        } else {
            let global_busy = self.verify_in_flight.lock().expect("verify_in_flight").is_some();
            let btn = ui.add_enabled(!global_busy, egui::Button::new("验证解析"));
            if global_busy {
                // 全局单飞指因（F3/D3）走库 disabled 指因变体（迭代㉙ opt-in）：
                // tooltip_on_disabled 的 disabled 分支也弹，enabled 分支与
                // tooltip 逐字一致同样会弹——零弹全靠调用点钉死本 if 分支门控
                theme::tooltip_on_disabled(&btn, "另一条目验证中…");
            } else if btn.clicked() {
                self.spawn_verify(entry_id.to_string(), content);
            }
        }
    }

    /// 「验证解析」结果卡片（标题行下内联）：逐行 `hostname 期望 → 判定`；
    /// ✕ 关闭；in_flight 行内进度环；空映射行提示空态
    fn draw_verify_panel(&mut self, ui: &mut egui::Ui, entry_id: &str) {
        let in_flight = {
            let g = self.verify_in_flight.lock().expect("verify_in_flight");
            g.as_deref() == Some(entry_id)
        };
        let snapshot = self.verify_result.lock().expect("verify_result").clone();
        let showing = snapshot
            .as_ref()
            .map(|s| s.entry_id == entry_id)
            .unwrap_or(false);
        if !in_flight && !showing {
            return;
        }
        let p = theme::palette(ui.ctx().theme());
        // 卡外瞬态条带与正文卡水平对齐（实机反馈：面板层 x=308 vs 卡 x=316
        // 上下错位 8px 观感如未对齐）——外层透明壳只做缩进，见 align_with_card
        align_with_card(ui, |ui| {
            egui::Frame::new()
                .stroke(egui::Stroke::new(1.0, p.border_default))
                .corner_radius(CornerRadius::same(6))
                .inner_margin(egui::Margin::same(8))
                .show(ui, |ui| {
                // 标题行：图标 + 标题 + 右缘 ✕（RTL 贴右缘，§8.4 同款）
                ui.with_layout(egui::Layout::right_to_left(egui::Align::TOP), |ui| {
                    if icon_button(ui, icon::CLOSE, 12.0, "关闭验证结果").clicked() {
                        *self.verify_result.lock().expect("verify_result") = None;
                    }
                    ui.weak("验证解析结果");
                    ui.label(
                        icon_label(icon::CHECKMARK, "", 14.0).color(p.text_secondary),
                    );
                });
                ui.separator();
                if let Some(vs) = snapshot.as_ref().filter(|s| s.entry_id == entry_id) {
                    for row in &vs.rows {
                        ui.horizontal(|ui| {
                            // 定宽三列：主机名 200 / 期望 180 / 判定吃剩余
                            ui.allocate_ui(egui::Vec2::new(200.0, 18.0), |ui| {
                                let hostname_resp = ui.add(
                                    egui::Label::new(
                                        egui::RichText::new(&row.hostname)
                                            .family(egui::FontFamily::Monospace),
                                    )
                                    .truncate(),
                                );
                                theme::tooltip(&hostname_resp, &row.hostname);
                            });
                            ui.allocate_ui(egui::Vec2::new(180.0, 18.0), |ui| {
                                let expected_resp = ui.add(
                                    egui::Label::new(
                                        egui::RichText::new(format!(
                                            "期望 {}",
                                            row.expected.join(", ")
                                        ))
                                        .family(egui::FontFamily::Monospace)
                                        .color(p.text_secondary),
                                    )
                                    .truncate(),
                                );
                                theme::tooltip(&expected_resp, row.expected.join(", "));
                            });
                            match &row.verdict {
                                crate::resolve::Verdict::Pass => {
                                    ui.colored_label(p.success, "✓ 命中");
                                }
                                crate::resolve::Verdict::Mismatch(ips) => {
                                    ui.colored_label(
                                        p.warning,
                                        format!("⚠ 解析为 {}", ips.join(", ")),
                                    );
                                }
                                crate::resolve::Verdict::Fail(e) => {
                                    let fail_resp = ui.colored_label(p.danger, format!("✗ {e}"));
                                    theme::tooltip(&fail_resp, e);
                                }
                            }
                        });
                    }
                    if let Some(note) = &vs.truncated_note {
                        ui.colored_label(p.text_secondary, note);
                    }
                    if vs.rows.is_empty() {
                        ui.colored_label(p.text_muted, "正文没有可验证的映射行");
                    }
                }
                if in_flight {
                    ui.horizontal(|ui| {
                        theme::progress_ring(ui, None, 16.0);
                        ui.label(weak_small("正在验证…（系统解析器，单项 5s 超时）"));
                    });
                }
            });
        });
    }

    /// 导入文件级错误弹窗（UE 审计 #10：>10MB/非 UTF-8/非归档 JSON 只进状态栏 =
    /// 选完文件毫无动静；换库 ContentDialog 单钮右半列形态，20-api §5.3）
    fn draw_import_error(&mut self, ui: &mut egui::Ui) {
        let Some(mut w) = self.import_error_ui.take() else {
            return;
        };
        let p = theme::palette(ui.ctx().theme());
        let mut open = w.open;
        let dialog = theme::ContentDialog::new("导入失败").primary("确定");
        let _ret = theme::content_dialog(
            ui.ctx(),
            Id::unique("import-error"),
            &mut open,
            &dialog,
            |ui| {
                ui.colored_label(p.danger, &w.text);
            },
            Option::<fn(theme::ContentDialogResult)>::None,
        );
        // Some(Primary)（确定点击）帧零动作：库点击必关自收敛（零外部写 open）；
        // Esc → Some(None) 点击帧 → 同样自动退场
        if w.open && !open {
            return; // 转换帧收敛（prev=true 且库写回 false）：清 import_error_ui
        }
        w.open = open;
        self.import_error_ui = Some(w);
    }

    /// 导入预览（换库 ContentDialog，20-api §5.4）：title=「确认导入」与
    /// primary 钮同文案两处都迁（r5-M-r5-1）；primary enabled=非空 + default=
    /// Primary（Enter 确认等价）；确认点击即关（行为变化——现状留存至 async
    /// 完成，r1-M5：现状无防双发隐患随之消失）。
    fn draw_import_dialog(&mut self, ui: &mut egui::Ui) {
        let Some(mut w) = self.import_preview.take() else {
            return;
        };
        // 打开抑制门（r3-I-r3-3——异步材料化反向撞单实例）：兄弟开着不调库
        // 不写回不收敛（wrapper.open 保持 true，兄弟全关的首帧传 true 自然开）
        //——烟层拦得住点击拦不住已出发的异步链（原生文件对话框不受烟层约束，
        // poll_import_parse 先于 draws 无守卫材料化）
        if w.open
            && (self.delete_confirm.is_some()
                || self.import_error_ui.is_some()
                || self.conflict_modal_open)
        {
            self.import_preview = Some(w);
            return;
        }
        let p = theme::palette(ui.ctx().theme());
        let mut open = w.open;
        let dialog = theme::ContentDialog::new("确认导入")
            .primary("确认导入")
            .secondary("取消")
            .primary_enabled(!w.parse.entries.is_empty())
            .default_button(theme::ContentDialogButton::Primary);
        let ret = theme::content_dialog(
            ui.ctx(),
            Id::unique("import-preview"),
            &mut open,
            &dialog,
            |ui| {
                for warning in &w.parse.warnings {
                    ui.colored_label(p.warning, warning);
                }
                if w.parse.invalid_count > 0 {
                    ui.label(weak_small(format!(
                        "另有 {} 条不合法条目已剔除，不导入。",
                        w.parse.invalid_count
                    )));
                }
                ui.label(weak_small(format!("共 {} 条：", w.parse.entries.len())));
                egui::ScrollArea::vertical()
                    .max_height(220.0)
                    .show(ui, |ui| {
                        for e in &w.parse.entries {
                            let kind = match e.kind {
                                EntryKind::Local => "local",
                                EntryKind::Remote => "remote",
                            };
                            ui.label(format!("· {}（{kind}）", e.title));
                        }
                    });
            },
            Option::<fn(theme::ContentDialogResult)>::None,
        );
        if ret == Some(theme::ContentDialogResult::Primary) {
            // Some(Primary) 帧：spawn 批导入（原样，结果走 last_info/last_error
            // 既有通道）——零写 open（点击必关）
            let app = self.app.clone();
            let err = self.last_error.clone();
            let info = self.last_info.clone();
            let entries = w.parse.entries.clone();
            self.spawn(async move {
                match app
                    .import_entries(entries, crate::apply::ConflictPolicy::Ask)
                    .await
                {
                    Ok(report) if report.ok => {
                        *info.lock().expect("last_info") = Some("导入完成并已应用".to_string());
                    }
                    Ok(report) => {
                        err.set(format!(
                            "导入落盘失败: {}",
                            report.error.unwrap_or_else(|| "未知错误".into())
                        ));
                    }
                    Err(e) => {
                        err.set(format!("导入失败: {e}"));
                    }
                }
            });
        }
        // Some(Secondary)/Some(None)（取消/Esc）：零动作自动退场
        if w.open && !open {
            return; // 转换帧收敛（prev=true 且库写回 false）：清 import_preview
        }
        w.open = open;
        self.import_preview = Some(w);
    }

    // ------------------------------------------------------------------
    // 导出（v0.2 机制保留）
    // ------------------------------------------------------------------

    fn draw_export_window(&mut self, ui: &mut egui::Ui) {
        // Esc 关闭（唯一非 Modal 弹层，UE 审计 #7：与其他弹窗语义统一）
        if self.show_export && ui.input(|i| i.key_pressed(egui::Key::Escape)) {
            self.show_export = false;
        }
        let mut open = self.show_export;
        let mut export_kind: Option<&'static str> = None;
        // 锚定触发按钮下方（R3 视觉审计 P1）；collapsible(false) 去 Window 默认
        // 折叠三角（P2）；锚点缺失兜底标题栏下安全位
        let anchor = self.export_anchor.unwrap_or_else(|| egui::pos2(16.0, 44.0));
        egui::Window::new("导出")
            .open(&mut open)
            .collapsible(false)
            .fixed_pos(anchor)
            .resizable(false)
            .show(ui.ctx(), |ui| {
                ui.label("选择导出内容（保存对话框会弹出）：");
                ui.separator();
                if ui.button("条目归档 JSON（不含设置）").clicked() {
                    export_kind = Some("json");
                }
                if ui.button("合并结果全文（含标记区块，.txt）").clicked() {
                    export_kind = Some("txt");
                }
                ui.label(weak_small("导出文件写到对话框选定路径。"));
            });
        self.show_export = open;
        if let Some(kind) = export_kind {
            let app = self.app.clone();
            let err = self.last_error.clone();
            let info = self.last_info.clone();
            self.spawn(async move {
                match kind {
                    "json" => {
                        let json =
                            match crate::store::export_entries_json(&app.read_state().entries) {
                                Ok(j) => j,
                                Err(e) => {
                                    err.set(format!("导出序列化失败: {e:#}"));
                                    return;
                                }
                            };
                        Self::export_to_file(
                            "rust-switchhosts-entries.json",
                            &["json"],
                            json.into_bytes(),
                            info,
                            err,
                        )
                        .await;
                    }
                    _ => {
                        // 合并结果全文：merge 后的完整 hosts 落盘内容（含区块外内容）
                        let result = tokio::task::spawn_blocking(move || {
                            let raw = std::fs::read_to_string(crate::store::hosts_path())
                                .map_err(|e| format!("读取系统 hosts 失败: {e}"))?;
                            let block = app.rendered_block();
                            Ok::<_, String>(crate::hosts::merge_hosts(&raw, &block).content)
                        })
                        .await
                        .map_err(|e| format!("导出任务失败: {e}"));
                        match result {
                            Err(e) => {
                                err.set(e);
                            }
                            Ok(Err(e)) => {
                                err.set(format!("导出失败: {e}"));
                            }
                            Ok(Ok(content)) => {
                                Self::export_to_file(
                                    "rust-switchhosts-merged-hosts.txt",
                                    &["txt"],
                                    content.into_bytes(),
                                    info,
                                    err,
                                )
                                .await;
                            }
                        }
                    }
                }
            });
        }
    }

    /// rfd 保存对话框（spawn_blocking 防卡 egui 帧）+ 原子写盘；
    /// 结果走通知条（成功蓝字 / 失败红字）
    async fn export_to_file(
        default_name: &str,
        ext: &[&str],
        bytes: Vec<u8>,
        info: Arc<StdMutex<Option<String>>>,
        err: ErrorSink,
    ) {
        let name = default_name.to_string();
        let exts: Vec<String> = ext.iter().map(|s| format!("*.{s}")).collect();
        let picked = tokio::task::spawn_blocking(move || {
            let ext_refs: Vec<&str> = exts.iter().map(String::as_str).collect();
            rfd::FileDialog::new()
                .set_file_name(&name)
                .add_filter("rust-switchhosts", &ext_refs)
                .save_file()
        })
        .await
        .ok()
        .flatten();
        let Some(path) = picked else {
            return; // 用户取消
        };
        let write =
            tokio::task::spawn_blocking(move || crate::store::write_export_bytes(&path, &bytes));
        match write.await {
            Ok(Ok(())) => {
                *info.lock().expect("last_info") = Some("导出完成".to_string());
            }
            Ok(Err(e)) => {
                err.set(format!("导出失败: {e:#}"));
            }
            Err(e) => {
                err.set(format!("导出任务失败: {e}"));
            }
        }
    }

    // ------------------------------------------------------------------
    // 设置弹窗（分组卡片 + 即时生效，ui-style.md §8.6；pending 防抖提交机制沿用）
    // ------------------------------------------------------------------

    fn draw_settings_dialog(&mut self, ui: &mut egui::Ui) {
        if !self.show_settings {
            return;
        }
        // pending 未初始化时从当前 settings 派生
        if self.pending_settings.is_none() {
            let s = self.app.read_state().settings.clone();
            self.pending_settings = Some((s, Instant::now() - Duration::from_secs(1)));
        }
        let p = theme::palette(ui.ctx().theme());
        let mut should_close = false;
        let mut immediate_theme: Option<ThemePref> = None;
        let mut immediate_scale: Option<f32> = None;
        let mut changed = false;
        if let Some((s, at)) = &mut self.pending_settings {
            let (mcp_status_text, mcp_err) = {
                let st = self.app.read_state();
                match (&st.mcp_status.error, st.mcp_status.running) {
                    (Some(err), _) => ("错误".to_string(), Some(err.clone())),
                    (None, true) => (format!(":{} 运行中", st.mcp_status.port), None),
                    (None, false) => ("已停止".to_string(), None),
                }
            };
            let elevated = self.elevated;
            let res = egui::Modal::new(Id::unique("settings-dialog")).show(ui.ctx(), |ui| {
                // Modal 是 Area：available_width=全屏未收敛，必须显式夹住宽度，
                // 否则卡片满宽/RTL 行 available 右缘会溢出弹窗（§8.6）
                ui.set_min_width(500.0);
                ui.set_max_width(500.0);
                ui.horizontal(|ui| {
                    ui.vertical(|ui| {
                        ui.heading("设置");
                        ui.label(
                            egui::RichText::new("更改即时保存并生效")
                                .text_style(egui::TextStyle::Small)
                                .color(p.text_secondary),
                        );
                    });
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::TOP), |ui| {
                        if icon_button(ui, icon::CLOSE, 12.0, "关闭").clicked() {
                            ui.close();
                        }
                    });
                });
                ui.add_space(6.0);

                // 内容体滚动（R3 P2#9：Modal 是 Area 无内建滚动，矮窗/大字号下
                // 底部卡片够不着；高度 = 屏高 - 头部/状态栏/边距预留）。
                // 贴内容（R4 N4：auto_shrink(false) 会让大屏下弹窗撑近全高、
                // 内容下方大片空白）——超过 max_height 才出现滚动
                let scroll_max_h =
                    (ui.ctx().input(|i| i.viewport_rect().height()) - 180.0).max(280.0);
                egui::ScrollArea::vertical()
                    .max_height(scroll_max_h)
                    .show(ui, |ui| {
                        // 外观（Win11 设置样式：节标题 + 满宽卡片，行=左标签右控件）
                        ui.label(
                            egui::RichText::new("外观")
                                .size(12.0)
                                .color(p.text_secondary),
                        );
                        card_frame(ui.ctx().theme()).show(ui, |ui| {
                            ui.set_min_width(476.0); // 卡片满宽=弹窗内容500-卡片内距24
                            // 左标签右控件（Win11 设置行惯例，§8.6）：外层 LTR 标签贴左缘，
                            // 内层嵌套 RTL 占据剩余宽——控件贴行右缘（纯 RTL 的「标签贴控件」
                            // 右聚簇左侧大空白，布局审计 3-4）
                            ui.horizontal(|ui| {
                                ui.with_layout(egui::Layout::top_down(egui::Align::LEFT), |ui| {
                                    ui.set_min_width(140.0); // 标签列宽（对齐各行）
                                    ui.label("界面配色");
                                });
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        // 连体分段控件（R3 视觉 P2-3）+ 值守卫（点已激活段不发保存）
                                        let order = [
                                            (ThemePref::Dark, "深色"),
                                            (ThemePref::Light, "浅色"),
                                            (ThemePref::System, "跟随系统"),
                                        ];
                                        let active = order
                                            .iter()
                                            .position(|(t, _)| *t == s.theme)
                                            .unwrap_or(0);
                                        // seg_control 内部 LTR：视觉左→右 = 深色/浅色/跟随系统
                                        let items: [(Option<char>, &str); 3] =
                                            [(None, "深色"), (None, "浅色"), (None, "跟随系统")];
                                        if let Some(i) = seg_control(ui, &items, active) {
                                            let target = order[i].0;
                                            if s.theme != target {
                                                s.theme = target;
                                                changed = true;
                                                immediate_theme = Some(target);
                                            }
                                        }
                                    },
                                );
                            });
                            ui.horizontal(|ui| {
                                ui.with_layout(egui::Layout::top_down(egui::Align::LEFT), |ui| {
                                    ui.set_min_width(140.0);
                                    ui.label("界面字号");
                                });
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        // 库 combo_box（阶段二迁移①）预设下拉（§8.6）：
                                        // 80/100/125/150/175/200%，自定义兜底置顶保值
                                        let preset = [0.8f32, 1.0, 1.25, 1.5, 1.75, 2.0];
                                        let is_custom = !preset.contains(&s.ui_font_scale);
                                        let pct =
                                            |v: f32| format!("{}%", (v * 100.0).round() as i32);
                                        let mut selected = Some(if is_custom {
                                            FontOpt::Custom
                                        } else {
                                            FontOpt::Preset(s.ui_font_scale)
                                        });
                                        let mut alternatives = Vec::new();
                                        if is_custom {
                                            alternatives.push((
                                                FontOpt::Custom,
                                                format!("自定义 {}", pct(s.ui_font_scale)),
                                            ));
                                        }
                                        for v in preset {
                                            alternatives.push((FontOpt::Preset(v), pct(v)));
                                        }
                                        theme::combo_box(ui, &mut selected, "请选择", alternatives);
                                        // 事件载体：库原地改写 selected（返回 ()）——点击
                                        // 当帧直写 pending（pending_settings.0 即时反映新
                                        // 值；settings 字段经 500ms 防抖 + 异步提交才翻转）。
                                        // 换值守卫：无点击帧 selected 恒等当前值，防每帧
                                        // 重置防抖时钟 / 重放 zoom
                                        if let Some(FontOpt::Preset(v)) = selected {
                                            if s.ui_font_scale != v {
                                                s.ui_font_scale = v;
                                                changed = true;
                                                immediate_scale = Some(v);
                                            }
                                        }
                                        // （标签已在外层画）
                                    },
                                );
                            });
                        });

                        // hosts 写入
                        ui.label(
                            egui::RichText::new("hosts 写入")
                                .size(12.0)
                                .color(p.text_secondary),
                        );
                        card_frame(ui.ctx().theme()).show(ui, |ui| {
                            ui.set_min_width(476.0); // 卡片满宽=弹窗内容500-卡片内距24
                            // 开关行：左标签右开关
                            ui.horizontal(|ui| {
                                ui.with_layout(egui::Layout::top_down(egui::Align::LEFT), |ui| {
                                    ui.set_min_width(140.0);
                                    ui.label("写入后自动刷新 DNS");
                                });
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        // a11y 补名（D3 同条目行）：Switch 显式传防
                                        // toggled 打回，label = 行文本（设置弹窗内
                                        // 同 role 四枚并存，行文本天然互异可定位）
                                        let sw = theme::toggle_switch(
                                            ui,
                                            &mut s.flush_dns_after_apply,
                                        );
                                        sw.widget_info(|| {
                                            egui::WidgetInfo::labeled(
                                                egui::Role::Switch,
                                                ui.is_enabled(),
                                                "写入后自动刷新 DNS",
                                            )
                                        });
                                        if sw.changed() {
                                            changed = true;
                                        }
                                    },
                                );
                            });
                            // 后置命令行：标签左、输入框右（280 宽）
                            ui.horizontal(|ui| {
                                ui.with_layout(egui::Layout::top_down(egui::Align::LEFT), |ui| {
                                    ui.set_min_width(140.0);
                                    ui.label("apply 后置命令");
                                });
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        let mut buf = s.post_apply_cmd.clone().unwrap_or_default();
                                        // 库 text_edit（阶段二迁移②）：默认 text_edit_width
                                        // 280 与原 desired_width(280) 等宽，spacing 不动
                                        let resp = theme::text_edit_with_hint(
                                            ui,
                                            &mut buf,
                                            "如 taskkill /IM chrome.exe /F（可留空）",
                                        );
                                        if resp.changed() {
                                            let cmd = buf.trim();
                                            s.post_apply_cmd = if cmd.is_empty() {
                                                None
                                            } else {
                                                Some(cmd.to_string())
                                            };
                                            changed = true;
                                        }
                                        // （标签已在外层画）
                                    },
                                );
                            });
                            ui.label(
                                egui::RichText::new(
                                    "apply 成功后后台执行 cmd /C；失败在状态栏显式提示",
                                )
                                .size(11.0)
                                .color(p.text_secondary),
                            );
                        });

                        // MCP server（组标题右侧运行状态徽章 §8.6）
                        ui.horizontal(|ui| {
                            ui.label(
                                egui::RichText::new("MCP server")
                                    .size(12.0)
                                    .color(p.text_secondary),
                            );
                            // 徽章胶囊化（R4 视觉 P2-2：裸 colored_label 无徽章外形，
                            // 与类型徽章同壳 faint 底 + 1px 描边；三态配色在文字色）
                            // + 三态 tooltip（UE #13）：错误详情就地可读，不逼用户去状态栏
                            let badge_color = if mcp_err.is_some() {
                                p.danger
                            } else if mcp_status_text.contains("运行中") {
                                p.success
                            } else {
                                p.text_muted
                            };
                            let badge = egui::Frame::new()
                                .fill(p.faint_bg)
                                .stroke(egui::Stroke::new(1.0, p.border_default))
                                .corner_radius(egui::CornerRadius::same(4))
                                .inner_margin(egui::Margin::symmetric(6, 2))
                                .show(ui, |ui| {
                                    ui.label(
                                        egui::RichText::new(&mcp_status_text)
                                            .size(11.0)
                                            .color(badge_color),
                                    );
                                })
                                .response;
                            if let Some(err) = &mcp_err {
                                theme::tooltip(
                                    &badge,
                                    format!("{err}（状态栏同步显示，5s 自动重试）"),
                                );
                            } else if mcp_status_text.contains("运行中") {
                                theme::tooltip(
                                    &badge,
                                    format!(
                                        "HTTP JSON-RPC 已监听 127.0.0.1:{}，agent 经 /mcp 编程接入",
                                        self.app.read_state().mcp_status.port
                                    ),
                                );
                            } else {
                                theme::tooltip(
                                    &badge,
                                    "设置开关未启用；启用后本机 agent 可编程读写 hosts",
                                );
                            }
                        });
                        card_frame(ui.ctx().theme()).show(ui, |ui| {
                            ui.set_min_width(476.0); // 卡片满宽=弹窗内容500-卡片内距24
                            ui.horizontal(|ui| {
                                ui.with_layout(egui::Layout::top_down(egui::Align::LEFT), |ui| {
                                    ui.set_min_width(140.0);
                                    ui.label("启动 MCP server（仅 127.0.0.1）");
                                });
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        let sw = theme::toggle_switch(ui, &mut s.mcp_enabled);
                                        // a11y 补名（D3 同条目行）
                                        sw.widget_info(|| {
                                            egui::WidgetInfo::labeled(
                                                egui::Role::Switch,
                                                ui.is_enabled(),
                                                "启动 MCP server（仅 127.0.0.1）",
                                            )
                                        });
                                        if sw.changed() {
                                            changed = true;
                                        }
                                    },
                                );
                            });
                            // 端口行
                            ui.horizontal(|ui| {
                                ui.with_layout(egui::Layout::top_down(egui::Align::LEFT), |ui| {
                                    ui.set_min_width(140.0);
                                    ui.label("端口");
                                });
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        let port_resp = ui.add(
                                            egui::DragValue::new(&mut s.mcp_port)
                                                .range(1024..=65535),
                                        );
                                        // 可访问性补名（kittest 快照 a11y 名检查硬
                                        // 门槛；设置弹窗首次进快照暴露的既有缺口，
                                        // 折叠头/标题栏四钮补名先例）：SpinButton
                                        // 值语义独立，名只述字段
                                        port_resp.widget_info(|| {
                                            egui::WidgetInfo::labeled(
                                                egui::Role::SpinButton,
                                                ui.is_enabled(),
                                                "MCP 端口".to_string(),
                                            )
                                        });
                                        if port_resp.changed() {
                                            changed = true;
                                        }
                                    },
                                );
                            });
                            ui.label(
                                egui::RichText::new("改动端口即时热重启监听")
                                    .size(11.0)
                                    .color(p.text_secondary),
                            );
                        });

                        // 系统
                        ui.label(
                            egui::RichText::new("系统")
                                .size(12.0)
                                .color(p.text_secondary),
                        );
                        card_frame(ui.ctx().theme()).show(ui, |ui| {
                            ui.set_min_width(476.0); // 卡片满宽=弹窗内容500-卡片内距24
                            ui.horizontal(|ui| {
                                ui.with_layout(egui::Layout::top_down(egui::Align::LEFT), |ui| {
                                    ui.set_min_width(140.0);
                                    ui.label("开机自启（schtasks）");
                                });
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        let sw = theme::toggle_switch(ui, &mut s.autostart);
                                        // a11y 补名（D3 同条目行）
                                        sw.widget_info(|| {
                                            egui::WidgetInfo::labeled(
                                                egui::Role::Switch,
                                                ui.is_enabled(),
                                                "开机自启（schtasks）",
                                            )
                                        });
                                        if sw.changed() {
                                            changed = true;
                                        }
                                    },
                                );
                            });
                            ui.horizontal(|ui| {
                                ui.with_layout(egui::Layout::top_down(egui::Align::LEFT), |ui| {
                                    ui.set_min_width(140.0);
                                    ui.label("全局热键唤起 Alt+Shift+S");
                                });
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        let sw =
                                            theme::toggle_switch(ui, &mut s.hotkey_enabled);
                                        // a11y 补名（D3 同条目行）
                                        sw.widget_info(|| {
                                            egui::WidgetInfo::labeled(
                                                egui::Role::Switch,
                                                ui.is_enabled(),
                                                "全局热键唤起 Alt+Shift+S",
                                            )
                                        });
                                        if sw.changed() {
                                            changed = true;
                                        }
                                    },
                                );
                            });
                            if elevated {
                                ui.colored_label(p.success, "权限：管理员（可写系统 hosts）");
                            } else {
                                ui.colored_label(
                                    p.warning,
                                    "权限：未提权（写 hosts 会失败，开机自启需提权）",
                                );
                            }
                        }); // card_frame「系统」
                    }); // ScrollArea 内容体
                    // 设置保存失败/热键失败就地红字（F5 修订 ui-style.md §8.6，
                    // 原「失败进状态栏」在烟层后不可见且 10s 过期）：两源在场时
                    // 各占一行独立呈现——settings_save_error 由 state 层
                    // update_settings 置位/清除（收口其内部），hotkey_error 沿用
                    // 热键线程既有生命周期，此处只读呈现；ScrollArea 外常驻可见
                    //（滚动区内会被顶出视口，失去「就地」意义）；状态栏保留为
                    // 弹窗已关时的兜底（既有 ErrorSink 链路不变）
                    {
                        let st = self.app.read_state();
                        if let Some(err) = &st.settings_save_error {
                            ui.colored_label(p.danger, err);
                        }
                        if let Some(err) = &st.hotkey_error {
                            ui.colored_label(p.danger, err);
                        }
                    }
            });
            if changed {
                *at = Instant::now();
            }
            if res.should_close() {
                should_close = true;
            }
        }
        // 主题/字号视图侧即时应用（pending 借用结束后；logic() 重放幂等）
        if let Some(pref) = immediate_theme {
            theme::apply_preference(ui.ctx(), to_theme_preference(pref));
            self.applied_theme = pref;
        }
        if let Some(v) = immediate_scale {
            ui.ctx().set_zoom_factor(v);
        }
        if should_close {
            self.show_settings = false;
            // 弹窗关闭 → 立即提交 pending（不等 500ms）
            if let Some((s, _)) = self.pending_settings.take() {
                let app = self.app.clone();
                let err = self.last_error.clone();
                self.spawn(async move {
                    if let Err(e) = app.update_settings(s).await {
                        err.set(format!("保存设置失败: {e}"));
                    }
                });
            }
        }
    }
}

// ---------------------------------------------------------------------------
// 绘制小助手（无状态）
// ---------------------------------------------------------------------------

/// 弹窗/卡片容器底（淡底 + 边框，Win11 卡片风格 §8.6）
fn card_frame(theme: egui::Theme) -> egui::Frame {
    let p = theme::palette(theme);
    egui::Frame::new()
        .fill(p.panel_bg)
        .stroke(egui::Stroke::new(1.0, p.border_default))
        .corner_radius(egui::CornerRadius::same(8))
        .inner_margin(egui::Margin::same(12))
}

/// 正文卡壳（2026-11-24 构图批 B 档，与现役 `card_frame` 独立变体——设置弹窗
/// 4 处调用零改动）：编辑区 hosts 编辑器/只读视图正文容器卡化，`card_bg` 底
/// + 1px `border_default` 描边 + 圆角 8 + 内边距 12（ui-style.md §8.4 三层
/// 表面体系卡层）；调用侧追加 `outer_margin` 水平 8（卡外缘自窗缘 16）
fn content_card_frame(theme: egui::Theme) -> egui::Frame {
    let p = theme::palette(theme);
    egui::Frame::new()
        .fill(p.card_bg)
        .stroke(egui::Stroke::new(1.0, p.border_default))
        .corner_radius(egui::CornerRadius::same(8))
        .inner_margin(egui::Margin::same(12))
}

/// 卡外瞬态元素与正文卡水平对齐（构图批收口后实机反馈：验证面板/警示行
/// 从面板层 x=308 起画、正文卡 outer_margin 后从 x=316 起，上下错位 8px
/// 观感如未对齐）——透明壳只做水平 8 缩进（与卡 outer_margin 同款），
/// 瞬态条带与卡同左右缘，成「卡 + 卡顶附属条」结构
fn align_with_card<R>(
    ui: &mut egui::Ui,
    add: impl FnOnce(&mut egui::Ui) -> R,
) -> egui::InnerResponse<R> {
    egui::Frame::new()
        .inner_margin(egui::Margin {
            left: 8,
            right: 8,
            top: 0,
            bottom: 0,
        })
        .show(ui, add)
}

/// 编辑区标题行（local / remote / 系统 hosts 三处共用）：整行**底部对齐**。
/// 实机反馈（2026-12-16「按底部对齐，现在还是不对齐的」）：原 `ui.horizontal`
/// 是中线对齐（各元素中心都在同一 y），但底边参差——只读徽章框底 71、验证
/// 解析按钮框底 74（差 3px）、文字墨迹底 63~66 参差不齐；用户要整行底边落
/// 在同一条水平线上。实现：固定行高 32（= 库 `BUTTON_HEIGHT`，行内最高控
/// 件约定）+ `left_to_right(Align::Max)` 底对齐。`allocate_ui_with_layout`
/// 把整行 max_rect 钉成 32 高：cross_align=Max 时各 widget 的 frame 底对齐
/// 到 available_rect 底（egui layout.rs:604-623），widget 自身在其 frame 内
/// 底对齐 → 整行底边同线。行内 `add_space` 弹簧走 main 方向（advance_cursor）
/// 不受 cross_align 影响，右组贴右缘语义不变
fn title_row_bottom_aligned<R>(
    ui: &mut egui::Ui,
    add: impl FnOnce(&mut egui::Ui) -> R,
) -> egui::InnerResponse<R> {
    let row_h = theme::BUTTON_HEIGHT;
    let width = ui.available_width();
    ui.allocate_ui_with_layout(
        egui::Vec2::new(width, row_h),
        egui::Layout::left_to_right(egui::Align::Max),
        add,
    )
}

/// 左列固定行（系统 hosts / 设置）：与条目行同壳——34px、全宽、hover 底、
/// 圆角 6、左缘内缩 10、图标 13、选中态淡底+左缘 3px accent 条（与 draw_entry_row
/// 逐像素一致，§8.4「同壳统一」+ §8.2 选中规范）
fn fixed_list_row(ui: &mut egui::Ui, glyph: char, text: &str, selected: bool) -> egui::Response {
    let p = theme::palette(ui.ctx().theme());
    let row_h = 34.0;
    let row_w = ui.available_width();
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(row_w, row_h), Sense::click());
    if selected || resp.hovered() {
        ui.painter_at(rect).rect_filled(
            rect,
            egui::CornerRadius::same(6),
            if selected { p.selected_bg } else { p.hover_bg },
        );
    }
    if selected {
        let bar_y0 = rect.top() + 4.0;
        let bar_y1 = rect.bottom() - 4.0;
        ui.painter_at(rect).rect_filled(
            egui::Rect::from_min_max(
                egui::pos2(rect.left() + 3.0, bar_y0),
                egui::pos2(rect.left() + 6.0, bar_y1),
            ),
            egui::CornerRadius::same(2),
            p.accent,
        );
    }
    let mut content = ui.new_child(egui::UiBuilder::new().max_rect(rect));
    content.horizontal(|ui| {
        ui.add_space(10.0);
        ui.label(theme::icon_text(glyph, 13.0).color(p.text_secondary));
        ui.label(egui::RichText::new(text).size(14.0).color(p.text_primary));
    });
    theme::paint_focus_ring(ui, &resp, rect, 6);
    resp
}

/// 「只读」小徽章（remote / 系统 hosts 标题行共用；subtle 胶囊，不喧宾夺主）
fn readonly_badge(ui: &mut egui::Ui) {
    let p = theme::palette(ui.ctx().theme());
    egui::Frame::new()
        .fill(p.faint_bg)
        .stroke(egui::Stroke::new(1.0, p.border_default))
        .corner_radius(egui::CornerRadius::same(4))
        .inner_margin(egui::Margin::symmetric(6, 2))
        .show(ui, |ui| {
            ui.label(
                egui::RichText::new("只读")
                    .size(11.0)
                    .color(p.text_secondary),
            );
        });
}

/// Win11 标题栏 caption 按钮：库 `caption_button_at` 直转——rect 绝对坐标命中区
/// （标题栏禁用布局式定位两条老坑，ui-style.md §8.3 实现留痕，库件同为
/// allocate_rect 手绘路线）。库件无 label 通道（button.md 坑注），a11y 读屏名
/// 归调用点 widget_info 补（⑪ widget_info 覆盖先例）
fn caption_button_at(
    ui: &mut egui::Ui,
    rect: egui::Rect,
    glyph: char,
    size: f32,
    hover_fill: egui::Color32,
    is_close: bool,
) -> egui::Response {
    egui_fluent2::caption_button_at(ui, rect, glyph, size, hover_fill, is_close)
}

/// 首启信息条 severity 映射（库 InfoBar 四档色面，D2 三档语义）：Imported→
/// Success（导入成功用对勾）/ NoLegacyEntries→Informational（中性信息）/
/// ImportFailed→Warning（非阻断失败不变档）；Loaded 防御兜底 None（main
/// 已过滤不写入，渲染前双保险）。纯函数可单测（t_startup_severity_mapping）
fn startup_severity(notice: &store::StartupLoad) -> Option<theme::InfoBarSeverity> {
    match notice {
        store::StartupLoad::Imported { .. } => Some(theme::InfoBarSeverity::Success),
        store::StartupLoad::NoLegacyEntries => Some(theme::InfoBarSeverity::Informational),
        store::StartupLoad::ImportFailed { .. } => Some(theme::InfoBarSeverity::Warning),
        store::StartupLoad::Loaded => None, // 防御兜底（main 已过滤）
    }
}

/// 行内小图标按钮（✏ 🗑 等）：库 `icon_button` 纯转发——库迭代㉛ button_atom
/// 显式 CENTER_CENTER + 自占位（对齐不再依赖宿主 align2），两段式适配壳退役
/// 〔2026-11-21〕。tip 悬停 tooltip 且兼作 a11y label（库件内建）
fn icon_button(ui: &mut egui::Ui, glyph: char, size: f32, tip: &str) -> egui::Response {
    egui_fluent2::icon_button(ui, glyph, size, tip)
}

/// 分段选择器（连体容器版，R3 视觉 P2-3：原两颗独立 seg_button 中缝 8px 不是
/// Fluent 分段控件语义）——共享 1px 描边圆角容器 + 内嵌各段（active=accent 丸），
/// 段间 2px。返回被点击段下标；无图标语义的段 glyph 传 None（§8.2/§8.6）
fn seg_control(ui: &mut egui::Ui, items: &[(Option<char>, &str)], active: usize) -> Option<usize> {
    let p = theme::palette(ui.ctx().theme());
    let font = egui::FontId::proportional(13.0);
    // 预排各段 galley 定宽（active 色差不影响宽度：字体同号同字号）
    let galleys: Vec<_> = items
        .iter()
        .map(|(glyph, text)| {
            let g = ui
                .painter()
                .layout_no_wrap(text.to_string(), font.clone(), p.text_primary);
            let icon_w = if glyph.is_some() { 13.0 } else { 0.0 };
            let gap = if glyph.is_some() { 4.0 } else { 0.0 };
            (g, icon_w, gap)
        })
        .collect();
    let seg_h = 24.0; // 容器 inner_margin 2 → 总高 28（=控件行 interact_size）
    let mut total_w = 4.0; // 容器内距 2×2
    for (g, icon_w, gap) in &galleys {
        total_w += icon_w + gap + g.size().x + 16.0 + 2.0; // 段内距 8×2 + 段距 2
    }
    total_w -= 2.0; // 末段无段距
    let (rect, container) =
        ui.allocate_exact_size(egui::Vec2::new(total_w, seg_h + 4.0), Sense::hover());
    // 容器底：hover_bg 实底 + 1px 描边（Fluent 分段控件底座）
    ui.painter_at(rect)
        .rect_filled(rect, CornerRadius::same(5), p.hover_bg);
    ui.painter_at(rect).rect_stroke(
        rect,
        CornerRadius::same(5),
        egui::Stroke::new(1.0, p.border_default),
        egui::StrokeKind::Inside,
    );
    // 命中区整座容器逐段划分（allocate_exact_size 一次，手动分段命中）
    let mut clicked = None;
    let mut x = rect.left() + 2.0;
    for (i, ((glyph, text), (g, icon_w, gap))) in items.iter().zip(&galleys).enumerate() {
        let seg_w = icon_w + gap + g.size().x + 16.0;
        let seg_rect = egui::Rect::from_min_size(
            egui::pos2(x, rect.top() + 2.0),
            egui::Vec2::new(seg_w, seg_h),
        );
        let seg_resp = ui.interact(seg_rect, container.id.with(i), Sense::click());
        let is_active = i == active;
        let color = if is_active {
            p.accent_fg
        } else {
            p.text_primary
        };
        let (fill, dy) = if is_active {
            if seg_resp.is_pointer_button_down_on() {
                (
                    theme::mix_colors(p.panel_bg, p.accent, theme::ACCENT_PRESSED_OPACITY),
                    1.0,
                )
            } else if seg_resp.hovered() {
                (
                    theme::mix_colors(p.panel_bg, p.accent, theme::ACCENT_HOVER_OPACITY),
                    0.0,
                )
            } else {
                (p.accent, 0.0)
            }
        } else if seg_resp.is_pointer_button_down_on() {
            (p.pressed_bg, 1.0)
        } else if seg_resp.hovered() {
            (p.pressed_bg, 0.0)
        } else {
            (egui::Color32::TRANSPARENT, 0.0)
        };
        let draw_rect = seg_rect.translate(egui::Vec2::new(0.0, dy));
        if fill != egui::Color32::TRANSPARENT {
            ui.painter_at(draw_rect)
                .rect_filled(draw_rect, CornerRadius::same(3), fill);
        }
        let cy = draw_rect.center().y - 0.5 * g.size().y;
        let mut tx = draw_rect.left() + 8.0;
        if let Some(gc) = glyph {
            ui.painter().text(
                egui::pos2(tx + icon_w * 0.5, draw_rect.center().y),
                egui::Align2::CENTER_CENTER,
                gc.to_string(),
                font.clone(),
                color,
            );
            tx += icon_w + gap;
        }
        // 逐段重排着色 galley（宽度同号不变）
        let colored = ui
            .painter()
            .layout_no_wrap(text.to_string(), font.clone(), color);
        ui.painter()
            .galley(egui::pos2(tx, cy), colored, p.text_primary);
        if seg_resp.clicked() {
            clicked = Some(i);
        }
        theme::paint_focus_ring(ui, &seg_resp, seg_rect, 3);
        seg_resp.widget_info(|| {
            egui::WidgetInfo::selected(egui::Role::RadioButton, ui.is_enabled(), is_active, *text)
        });
        x += seg_w + 2.0;
    }
    clicked
}

impl eframe::App for UiApp {
    /// 每帧调用（窗口隐藏时也会被调用）——托盘轮询、设置防抖、自动生效防抖、
    /// 关窗拦截、字号缩放、热键消费
    fn logic(&mut self, ctx: &Context, _frame: &mut eframe::Frame) {
        self.startup_apply_if_needed();
        self.poll_tray_events(ctx);
        self.sync_tray_if_needed();
        self.flush_pending_settings();
        self.tick_auto_apply();
        self.poll_delete_result();
        self.poll_edit_save_result();
        self.poll_pending_select();
        self.poll_import_parse();
        self.poll_conflict_result();

        // 系统 hosts 缓存失效（R3 P2#7）：apply 成功且时间戳前进（GUI flip/编辑/
        // 导入与 MCP apply_hosts 都汇 apply_now，一处比对全覆盖）→ 缓存回 Unloaded，
        // 只读视图下次渲染自动重读
        {
            let st = self.app.read_state();
            if let Some(a) = &st.apply_status {
                if a.ok && self.sys_hosts_cache_at.load(StdOrdering::SeqCst) != a.at_ms {
                    *self.system_hosts_cache.lock().expect("sys_hosts") = SysHostsCache::Unloaded;
                    self.sys_hosts_cache_at.store(a.at_ms, StdOrdering::SeqCst);
                }
            }
        }

        // 字号缩放：zoom_factor 与 native DPI 叠乘（egui: ppp = zoom_factor ×
        // native_pixels_per_point），DPI 变化由 egui-winit 自动管理。
        // P1 修复：防抖提交期（pending_settings）以 pending 为准——否则每帧
        // logic() 把 zoom/主题同步回 state 旧值，提交完成再翻新，用户看到闪回
        let (eff_scale, eff_pref) = match &self.pending_settings {
            Some((s, _)) => (s.ui_font_scale, s.theme),
            None => {
                let st = self.app.read_state();
                (st.settings.ui_font_scale, st.settings.theme)
            }
        };
        if (ctx.zoom_factor() - eff_scale).abs() > f32::EPSILON {
            ctx.set_zoom_factor(eff_scale);
        }

        // 主题偏好：state 层只存偏好；变化时应用（热切换）。
        // system 模式的 OS 深浅跟随由 egui 内部处理（双 Style 已各装一份）
        if eff_pref != self.applied_theme {
            theme::apply_preference(ctx, to_theme_preference(eff_pref));
            self.applied_theme = eff_pref;
        }

        // 全局热键消费：swap 防丢按；toggle 可见性。隐藏前 flush 编辑稿（§8.5）
        if self
            .hotkey_flag
            .swap(false, std::sync::atomic::Ordering::SeqCst)
        {
            if self.window_visible {
                self.flush_all_pending();
                ctx.send_viewport_cmd(ViewportCommand::Visible(false));
                self.window_visible = false;
                // 隐藏后托盘 tooltip 指路（否则托盘只显示项目名，用户不知道
                // 程序还活着、左键可唤回）
                if let Some(tray) = &self.tray {
                    tray.set_tooltip(TRAY_HIDDEN_TIP);
                }
            } else {
                self.show_window(ctx);
            }
        }

        // 主窗口关闭（✕/Alt+F4）→ 隐藏到托盘（退出仅走托盘「退出」，design.md §4）
        if ctx.input(|i| i.viewport().close_requested()) {
            self.flush_all_pending();
            ctx.send_viewport_cmd(ViewportCommand::CancelClose);
            ctx.send_viewport_cmd(ViewportCommand::Visible(false));
            self.window_visible = false;
            if let Some(tray) = &self.tray {
                tray.set_tooltip(TRAY_HIDDEN_TIP);
            }
        }

        // 兜底重绘：保证托盘事件被及时 poll（design.md §4）
        ctx.request_repaint_after(std::time::Duration::from_millis(500));
    }

    /// 需要重绘时调用；根 Ui 上挂 resize 手柄/标题栏/面板/弹窗
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.draw_resize_handles(ui);
        self.draw_status_bar(ui);
        self.draw_titlebar(ui);
        self.draw_list_panel(ui);
        self.draw_editor(ui);
        self.draw_edit_dialog(ui);
        self.draw_delete_confirm(ui);
        self.draw_conflict_modal(ui);
        self.poll_import_error();
        self.draw_import_dialog(ui);
        self.draw_import_error(ui);
        self.draw_settings_dialog(ui);
        self.draw_export_window(ui);
    }
}

// ---------------------------------------------------------------------------
// App 级状态注入快照（AGENTS.md §6.1 UI 面验收口径，kittest build_eframe）：
// App 状态经 write_state 注入，全窗渲染出快照 + 构造事件断言交互；不依赖真
// 窗口、不造 fixture 文件。基准图入库 tests/snapshots/，UPDATE_SNAPSHOTS=true
// 重生成。确定性：内置字体（new_headless 不装系统字体）+ allow_missing_glyphs
//（CJK/图标替换形）+ install_styles；主题由注入的 settings.theme 驱动
// ---------------------------------------------------------------------------

#[cfg(test)]
mod snapshot_tests {
    use super::*;
    use crate::state::ConflictInfo;
    use crate::testutil;
    use egui_kittest::kittest::{NodeT, Queryable};

    /// headless UiApp harness（kittest build_eframe：Frame 由 kittest 自造，不开
    /// 真窗口）。调用方持 io_lock + render_lock 至测试尾
    fn app_harness(
        entries: Vec<Entry>,
        theme_pref: ThemePref,
    ) -> egui_kittest::Harness<'static, UiApp> {
        app_harness_sized(entries, theme_pref, egui::vec2(1080.0, 720.0))
    }

    /// 尺寸注入变体（2026-11-24 构图批 A3 最小窗档）：窗口尺寸参数化，其余
    /// 与 app_harness 同源（fixture 口径一致保证跨尺寸可比）
    fn app_harness_sized(
        entries: Vec<Entry>,
        theme_pref: ThemePref,
        size: egui::Vec2,
    ) -> egui_kittest::Harness<'static, UiApp> {
        let mut config = crate::state::Config {
            entries,
            ..Default::default()
        };
        config.settings.theme = theme_pref;
        config.settings.mcp_enabled = false;
        let handle = tokio::runtime::Handle::current();
        let (settings_tx, _settings_rx) = tokio::sync::watch::channel(config.settings.clone());
        let app = App::new(config, handle, settings_tx, crate::remote::new_client());
        let flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let builder = egui_kittest::Harness::builder()
            .with_size(size)
            .allow_missing_glyphs()
            // with_theme 钉真主题：kittest from_builder 在 app 构造后无条件
            // set_theme(builder 默认 Dark)，覆写 new_headless 的 apply_preference，
            // 不显式钉则 theme_pref 参数无视觉效果
            .with_theme(match theme_pref {
                ThemePref::Light => egui::Theme::Light,
                ThemePref::Dark | ThemePref::System => egui::Theme::Dark,
            });
        // 快照字体双模式接线（20-api §4，change snapshot-real-font-mode）：
        // Real（SNAPSHOT_FONT_MODE=real 显式会话）= 自装真实字体链（先于
        // install_styles，与生产启动序一致）+ builder 级 with_options 把基线
        // 目录钉到 tests/snapshots-real/——h.snapshot(x) 同一入口走 builder
        // 默认选项（a11y 校验照跑），调用点零改动；Builtin（默认）= 照旧内置
        // 字体 + 入库目录
        let builder = match testutil::snapshot_font_mode() {
            testutil::SnapshotFontMode::Real => builder
                .with_context_setup(|ctx| {
                    testutil::install_real_fonts(ctx);
                    theme::install_styles(ctx);
                })
                .with_options(testutil::real_snapshot_options()),
            testutil::SnapshotFontMode::Builtin => {
                builder.with_context_setup(theme::install_styles)
            }
        };
        builder.build_eframe(move |cc| {
            UiApp::new_headless(app, flag, &cc.egui_ctx).expect("headless UiApp 构造失败")
        })
    }

    fn local_entry(id: &str, title: &str, content: &str, on: bool) -> Entry {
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

    /// 手写一段标记区块文本（快照只作展示，格式不参与判定）
    fn marked_block(content_line: &str) -> String {
        let entries = [crate::hosts::RenderEntry {
            title: "预览",
            origin: crate::hosts::Origin::Local,
            content: content_line,
        }];
        crate::hosts::render_block(&entries)
    }

    #[test]
    fn t_startup_severity_mapping() {
        // D2 severity 映射（change 20-api §3.1）：三态各归档 + Loaded 防御
        // 兜底 None（main 已过滤不写入，渲染前双保险，r1-M1 口径）
        use crate::store::StartupLoad;
        assert_eq!(
            startup_severity(&StartupLoad::Imported {
                entries: 3,
                remote_pending: 1,
            }),
            Some(theme::InfoBarSeverity::Success),
            "Imported → Success（导入成功语义）"
        );
        assert_eq!(
            startup_severity(&StartupLoad::NoLegacyEntries),
            Some(theme::InfoBarSeverity::Informational),
            "NoLegacyEntries → Informational（中性信息）"
        );
        assert_eq!(
            startup_severity(&StartupLoad::ImportFailed {
                reason: "旧版条目树非法: tree.json".to_string(),
            }),
            Some(theme::InfoBarSeverity::Warning),
            "ImportFailed → Warning（非阻断失败不变档）"
        );
        assert_eq!(
            startup_severity(&StartupLoad::Loaded),
            None,
            "Loaded → None（防御兜底，不渲染）"
        );
    }

    #[tokio::test]
    async fn t_snapshot_app_startup_imported_dark() {
        let _g = testutil::io_lock();
        let _r = testutil::render_lock();
        testutil::test_root();
        testutil::write_hosts("127.0.0.1 localhost\n");
        let mut h = app_harness(
            vec![
                local_entry("a1", "开发环境", "127.0.0.1 dev.local", true),
                local_entry("a2", "测试环境", "127.0.0.2 test.local", false),
            ],
            ThemePref::Dark,
        );
        h.state_mut().app.write_state().startup_notice = Some(
            crate::store::StartupLoad::Imported {
                entries: 3,
                remote_pending: 1,
            },
        );
        h.step();
        h.snapshot("app-startup-imported-dark");
        // 交互断言：库关闭钮（Role=Button + INFOBAR_CLOSE_BUTTON_LABEL，role
        // 辨析沿 combo 家规设防）→ click 后 run（时序家规）→ 清空（第 1 层）
        h.get_by_role_and_label(egui::Role::Button, theme::INFOBAR_CLOSE_BUTTON_LABEL)
            .click();
        h.run();
        assert!(
            h.state_mut().app.read_state().startup_notice.is_none(),
            "InfoBar 关闭钮应清空 startup_notice"
        );
    }

    #[tokio::test]
    async fn t_snapshot_app_min_window_dark() {
        // 最小窗档（2026-11-24 构图批 A3）：760×560 尺寸注入——卡 + 页边距
        // 挤压面可查（40-acceptance A3/A4 双档覆盖「滚动条到不了底」历史
        // 回归面）；fixture 与 app-startup-imported 同口径（跨尺寸可比）
        let _g = testutil::io_lock();
        let _r = testutil::render_lock();
        testutil::test_root();
        testutil::write_hosts("127.0.0.1 localhost\n");
        let mut h = app_harness_sized(
            vec![
                local_entry("a1", "开发环境", "127.0.0.1 dev.local", true),
                local_entry("a2", "测试环境", "127.0.0.2 test.local", false),
            ],
            ThemePref::Dark,
            egui::vec2(760.0, 560.0),
        );
        h.state_mut().app.write_state().startup_notice = Some(
            crate::store::StartupLoad::Imported {
                entries: 3,
                remote_pending: 1,
            },
        );
        h.step();
        h.snapshot("app-min-window-dark");
    }

    #[tokio::test]
    async fn t_snapshot_app_min_window_light() {
        // 最小窗档浅色（40-acceptance A3：两主题各一张）
        let _g = testutil::io_lock();
        let _r = testutil::render_lock();
        testutil::test_root();
        testutil::write_hosts("127.0.0.1 localhost\n");
        let mut h = app_harness_sized(
            vec![
                local_entry("a1", "开发环境", "127.0.0.1 dev.local", true),
                local_entry("a2", "测试环境", "127.0.0.2 test.local", false),
            ],
            ThemePref::Light,
            egui::vec2(760.0, 560.0),
        );
        h.state_mut().app.write_state().startup_notice = Some(
            crate::store::StartupLoad::Imported {
                entries: 3,
                remote_pending: 1,
            },
        );
        h.step();
        h.snapshot("app-min-window-light");
    }

    #[tokio::test]
    async fn t_snapshot_app_startup_failed_dark() {
        let _g = testutil::io_lock();
        let _r = testutil::render_lock();
        testutil::test_root();
        testutil::write_hosts("127.0.0.1 localhost\n");
        let mut h = app_harness(
            vec![local_entry("a1", "开发环境", "127.0.0.1 dev.local", true)],
            ThemePref::Dark,
        );
        h.state_mut().app.write_state().startup_notice = Some(
            crate::store::StartupLoad::ImportFailed {
                reason: "旧版条目树非法: tree.json".to_string(),
            },
        );
        h.step();
        h.snapshot("app-startup-failed-dark");
    }

    #[tokio::test]
    async fn t_snapshot_app_conflict_modal_dark() {
        let _g = testutil::io_lock();
        let _r = testutil::render_lock();
        testutil::test_root();
        testutil::write_hosts("127.0.0.1 localhost\n");
        let mut h = app_harness(
            vec![local_entry("a1", "开发环境", "127.0.0.1 dev.local", true)],
            ThemePref::Dark,
        );
        // 跳过首帧 startup apply（写盘成功会统一收敛，把注入的 pending 冲掉）+
        // 关 flushdns（守卫注入家规）
        guard_no_apply(&mut h);
        inject_pending(&mut h, "127.0.0.1 disk-now.local", "127.0.0.1 last-write.local");
        // 门开帧 t=1.0，入场动画全长（250+83ms）钉 time 推帧走完（动效相位
        // 确定——Modal 旧版无动画，ContentDialog 换库后必须钉帧）
        push_frames(&mut h, 1.0, 20);
        h.snapshot("app-conflict-modal-dark");
        // 展开态快照走状态注入：CollapsingHeader 的 clicked 在 headless 事件注入
        // 下不翻转（kittest 事件时序与 egui 折叠头兼容缺口，实机点击正常）——
        // 真实点击交互归实机第 3 层验证（r5b-plan §8.1 留痕）；「暂不处理」钮的
        // 构造点击已证有效（下方断言），点击机制本身有覆盖
        h.state_mut().conflict_expected_open = true;
        push_frames(&mut h, 2.5, 3);
        h.snapshot("app-conflict-expected-expanded-dark");
        // 暂不处理 → Some(None) 点击帧当帧置 dismissed、pending 保留（状态栏
        // 待处理段依赖）
        h.get_by_label("暂不处理").click();
        h.input_mut().time = Some(3.5);
        h.step();
        let st = h.state_mut().app.read_state();
        assert!(
            st.conflict_dismissed && st.pending_conflict.is_some(),
            "暂不处理应置 dismissed 且 pending 保留（状态栏常驻）"
        );
    }

    #[tokio::test]
    async fn t_snapshot_app_dup_warning_dark() {
        let _g = testutil::io_lock();
        let _r = testutil::render_lock();
        testutil::test_root();
        testutil::write_hosts("127.0.0.1 localhost\n");
        let mut h = app_harness(
            vec![
                local_entry("a1", "甲", "127.0.0.1 same.local", true),
                local_entry("a2", "乙", "127.0.0.2 same.local", true),
            ],
            ThemePref::Dark,
        );
        // dup_warnings 与 apply_now 同源重算（真实 find_duplicate_hostnames 路径）
        let mut st = h.state_mut().app.write_state();
        let dup: Vec<crate::hosts::DupEntry<'_>> = st
            .entries
            .iter()
            .filter(|e| e.on)
            .map(|e| crate::hosts::DupEntry {
                id: &e.id,
                title: &e.title,
                content: &e.content,
            })
            .collect();
        st.dup_warnings = crate::hosts::find_duplicate_hostnames(&dup);
        drop(st);
        h.step();
        h.snapshot("app-dup-warning-dark");
    }

    #[tokio::test]
    async fn t_snapshot_app_verify_panel_dark() {
        let _g = testutil::io_lock();
        let _r = testutil::render_lock();
        testutil::test_root();
        testutil::write_hosts("127.0.0.1 localhost\n");
        let mut h = app_harness(
            vec![local_entry("a1", "开发环境", "127.0.0.1 dev.local", true)],
            ThemePref::Dark,
        );
        // 跳过首帧 apply（状态稳定）；验证结果直接注入（判定展示归本层，真
        // DNS 端到端归第 3 层实机）
        h.state_mut().startup_apply_done = true;
        *h.state_mut().verify_result.lock().expect("verify_result") = Some(VerifyState {
            entry_id: "a1".to_string(),
            rows: vec![
                VerifyRow {
                    hostname: "dev.local".to_string(),
                    expected: vec!["127.0.0.1".to_string()],
                    verdict: crate::resolve::Verdict::Pass,
                },
                VerifyRow {
                    hostname: "stale.local".to_string(),
                    expected: vec!["127.0.0.1".to_string()],
                    verdict: crate::resolve::Verdict::Mismatch(vec!["10.9.8.7".to_string()]),
                },
            ],
            truncated_note: None,
        });
        h.step();
        h.snapshot("app-verify-panel-dark");
    }

    #[tokio::test]
    async fn t_snapshot_app_verify_busy_dark() {
        let _g = testutil::io_lock();
        let _r = testutil::render_lock();
        testutil::test_root();
        testutil::write_hosts("127.0.0.1 localhost\n");
        let mut h = app_harness(
            vec![local_entry("a1", "开发环境", "127.0.0.1 dev.local", true)],
            ThemePref::Dark,
        );
        // 跳过首帧 apply（状态稳定）；busy 直接注入（不经 spawn_verify，无
        // 异步竞态面）——同帧双环画面：钮位占位环 + 面板 in_flight 行环由
        // 同一 verify_in_flight 驱动无互斥（r1-C2 口径）
        h.state_mut().startup_apply_done = true;
        *h.state_mut().verify_in_flight.lock().expect("verify_in_flight") =
            Some("a1".to_string());
        // 不确定环动画相位钉死（t=1.0 → 相位 0.5 → 确定半弧）；含不确定环
        // 的画面禁 run()（request_repaint 使 settle 永不退出，库 progress.md
        // 坑注家规）——本测试无 click 断言，全程 step 单帧
        h.input_mut().time = Some(1.0);
        h.step();
        h.snapshot("app-verify-busy-dark");
        // role 计数恰 2：get_by_role 单节点契约遇双环必 panic，计数用
        // get_all 变体（r1-C2）
        assert_eq!(
            h.get_all_by_role(egui::Role::ProgressIndicator).count(),
            2,
            "busy 同帧双环（验证解析钮位 + 面板 in_flight 行）"
        );
        // 解除注入 → 环消失（钮位回按钮分支、面板整体不渲染）；空匹配
        // 计数必须 query_all 变体（get_all 空匹配即 panic 假红，r2-M-1）
        *h.state_mut().verify_in_flight.lock().expect("verify_in_flight") = None;
        h.step();
        assert_eq!(
            h.query_all_by_role(egui::Role::ProgressIndicator).count(),
            0,
            "busy 解除后画面无进度环"
        );
    }

    #[tokio::test]
    async fn t_snapshot_app_startup_nolegacy_light() {
        let _g = testutil::io_lock();
        let _r = testutil::render_lock();
        testutil::test_root();
        testutil::write_hosts("127.0.0.1 localhost\n");
        let mut h = app_harness(
            vec![local_entry("a1", "开发环境", "127.0.0.1 dev.local", true)],
            ThemePref::Light,
        );
        h.state_mut().app.write_state().startup_notice = Some(
            crate::store::StartupLoad::NoLegacyEntries,
        );
        h.step();
        h.snapshot("app-startup-nolegacy-light");
    }

    // -- combo_box 换库（change 2026-11-17-fluent2-combo-box）------------------
    // 快照 5 张（10-ui §3）+ 交互断言 4 组（10-ui §4）。
    // 时序家规（库 tests/combo_box.rs 同款）：kittest click 只入队不推帧——
    // 每次 click 后必须 run() 再查询/再下一步；关闭类断言 run(); run() 双帧
    // 收敛；展开态快照按库 popup.rs opened() 家规：点锚件 → run 收敛 sizing
    // → remove_cursor → run（合成光标消失、hover 清）。
    // role 辨析（r2-I1）：锚件 Role=ComboBox（label=当前值文本），层内项
    // Role=MenuItem——开层后同名场景按 role+label 查唯一，get_by_label 双匹配
    // 必 panic。

    /// remote 条目夹具（id 与 edit_dialog.edit_id 对齐——「上次刷新」行走
    /// current_entry 查找，条目须在场防空态干扰；last_refresh_ms 固定绝对
    /// 时间，fmt_ms 输出确定）
    fn remote_entry(id: &str, title: &str, url: &str, interval_sec: Option<u64>) -> Entry {
        Entry {
            id: id.to_string(),
            title: title.to_string(),
            kind: EntryKind::Remote,
            on: true,
            content: String::new(),
            url: Some(url.to_string()),
            refresh_interval_sec: interval_sec,
            last_refresh_ms: Some(1_700_000_000_000),
            deleted_at_ms: None,
            last_refresh_error: None,
        }
    }

    /// 编辑弹窗注入（私有字段同 crate 直置，change 20-api §4）：interval 与
    /// 自定义标签按用例钉值；先例步 `startup_apply_done = true` 防启动 apply
    /// 分支入图（r5-M6，仓内 conflict-modal/verify-panel 先例）
    fn inject_edit_dialog(
        h: &mut egui_kittest::Harness<'static, UiApp>,
        interval: Option<u64>,
        custom_label: Option<&str>,
    ) {
        h.state_mut().startup_apply_done = true;
        h.state_mut().edit_dialog = Some(EditDialog {
            edit_id: Some("r1".to_string()),
            title: "GitHub 加速".to_string(),
            kind: EntryKind::Remote,
            url: "https://example.com/hosts".to_string(),
            interval,
            interval_custom_label: custom_label.map(str::to_string),
            error: None,
            save_in_flight: false,
        });
    }

    /// 设置弹窗注入：pending ui_font_scale 钉值（非预设值 → 「自定义 N%」
    /// 置顶态，r2-I1）；pending 在场时 logic() 每帧以 pending 为准重放 zoom
    fn inject_settings(h: &mut egui_kittest::Harness<'static, UiApp>, font_scale: f32) {
        h.state_mut().startup_apply_done = true;
        let mut s = h.state().app.read_state().settings.clone();
        s.ui_font_scale = font_scale;
        h.state_mut().pending_settings = Some((s, Instant::now()));
        h.state_mut().show_settings = true;
    }

    // ---- 快照 5 张（10-ui §3）----

    /// S1：编辑弹窗 remote + 非预设自定义态（深色）
    #[tokio::test]
    async fn t_snapshot_app_edit_dialog_remote_dark() {
        let _g = testutil::io_lock();
        let _r = testutil::render_lock();
        testutil::test_root();
        testutil::write_hosts("127.0.0.1 localhost\n");
        let mut h = app_harness(
            vec![remote_entry(
                "r1",
                "GitHub 加速",
                "https://example.com/hosts",
                Some(90),
            )],
            ThemePref::Dark,
        );
        inject_edit_dialog(&mut h, Some(90), Some("自定义 90 秒"));
        h.step();
        h.step(); // Modal 首帧 sizing/discard 收敛（conflict-modal 先例，r3-M3）
        h.snapshot("app-edit-dialog-remote-dark");
    }

    /// S2：同 S1 浅色
    #[tokio::test]
    async fn t_snapshot_app_edit_dialog_remote_light() {
        let _g = testutil::io_lock();
        let _r = testutil::render_lock();
        testutil::test_root();
        testutil::write_hosts("127.0.0.1 localhost\n");
        let mut h = app_harness(
            vec![remote_entry(
                "r1",
                "GitHub 加速",
                "https://example.com/hosts",
                Some(90),
            )],
            ThemePref::Light,
        );
        inject_edit_dialog(&mut h, Some(90), Some("自定义 90 秒"));
        h.step();
        h.step();
        h.snapshot("app-edit-dialog-remote-light");
    }

    /// S3：设置弹窗 + 字号 0.9 非预设置顶态（深色）
    #[tokio::test]
    async fn t_snapshot_app_settings_font_scale_dark() {
        let _g = testutil::io_lock();
        let _r = testutil::render_lock();
        testutil::test_root();
        testutil::write_hosts("127.0.0.1 localhost\n");
        let mut h = app_harness(
            vec![local_entry("a1", "开发环境", "127.0.0.1 dev.local", true)],
            ThemePref::Dark,
        );
        inject_settings(&mut h, 0.9);
        h.step();
        h.step(); // 双 step 收敛同 S1
        h.snapshot("app-settings-font-scale-dark");
    }

    /// S4：同 S3 浅色
    #[tokio::test]
    async fn t_snapshot_app_settings_font_scale_light() {
        let _g = testutil::io_lock();
        let _r = testutil::render_lock();
        testutil::test_root();
        testutil::write_hosts("127.0.0.1 localhost\n");
        let mut h = app_harness(
            vec![local_entry("a1", "开发环境", "127.0.0.1 dev.local", true)],
            ThemePref::Light,
        );
        inject_settings(&mut h, 0.9);
        h.step();
        h.step();
        h.snapshot("app-settings-font-scale-light");
    }

    /// S5：interval 下拉展开态（复用 S1 注入态，r3-M2）。展开态是 egui Memory
    /// 不可注入——opened() 家规逐字照搬（r2-I2）：点锚件 → run（收敛 Modal/
    /// 弹层 sizing；kittest builder 恒置 animation_time=0，fade-in 瞬时完成，
    /// r4-M1）→ remove_cursor → run → 快照
    #[tokio::test]
    async fn t_snapshot_app_combo_open_dark() {
        let _g = testutil::io_lock();
        let _r = testutil::render_lock();
        testutil::test_root();
        testutil::write_hosts("127.0.0.1 localhost\n");
        let mut h = app_harness(
            vec![remote_entry(
                "r1",
                "GitHub 加速",
                "https://example.com/hosts",
                Some(90),
            )],
            ThemePref::Dark,
        );
        inject_edit_dialog(&mut h, Some(90), Some("自定义 90 秒"));
        h.step();
        h.step();
        // 锚件 label=当前值文本，开层后与置顶项同名——role 辨析
        h.get_by_role_and_label(egui::Role::ComboBox, "自定义 90 秒")
            .click();
        h.run();
        h.remove_cursor();
        h.run();
        h.snapshot("app-combo-open-dark");
    }

    // ---- 交互断言 4 组（10-ui §4）----

    /// 断言 1（选预设翻转）：夹具钉 interval=Some(300)（「5 分钟」）+ 自定义
    /// 标签 None——选「30 分钟」翻转到 1800 才可观测（初始即 1800 则断言空转，
    /// r2-I1）；关闭判定走 role 通道（MenuItem 缺席；锚件关层后仍在，按 label
    /// 查恒假失败，r5-M4）
    #[tokio::test]
    async fn t_combo_interval_select_preset() {
        let _g = testutil::io_lock();
        let _r = testutil::render_lock();
        testutil::test_root();
        testutil::write_hosts("127.0.0.1 localhost\n");
        let mut h = app_harness(
            vec![remote_entry(
                "r1",
                "GitHub 加速",
                "https://example.com/hosts",
                Some(300),
            )],
            ThemePref::Dark,
        );
        inject_edit_dialog(&mut h, Some(300), None);
        h.step();
        h.step(); // Modal sizing 收敛后再交互
        h.get_by_role_and_label(egui::Role::ComboBox, "5 分钟")
            .click(); // 开层
        h.run(); // 时序家规：click 只入队不推帧
        h.get_by_role_and_label(egui::Role::MenuItem, "30 分钟")
            .click();
        h.run();
        h.run(); // 关闭类双帧收敛（r4-M2）
        let dlg = h.state().edit_dialog.as_ref().expect("编辑弹窗应保持开");
        assert_eq!(dlg.interval, Some(1800), "选「30 分钟」应翻转 interval=1800");
        assert!(dlg.interval_custom_label.is_none(), "选预设应清自定义标签");
        assert!(
            h.query_by_role_and_label(egui::Role::MenuItem, "30 分钟")
                .is_none(),
            "弹层应关（MenuItem 缺席探针）"
        );
    }

    /// 断言 2（置顶保值）：复用 S1 夹具（interval=90 + 自定义标签在场——
    /// 断言 1 的夹具无 Custom 项、置顶不存在，r3-I1）；置顶项 role+label
    /// 辨析点击 → 保值且标签原样保留（误清标签变体可漏检，r5-M5）
    #[tokio::test]
    async fn t_combo_interval_custom_keeps_value() {
        let _g = testutil::io_lock();
        let _r = testutil::render_lock();
        testutil::test_root();
        testutil::write_hosts("127.0.0.1 localhost\n");
        let mut h = app_harness(
            vec![remote_entry(
                "r1",
                "GitHub 加速",
                "https://example.com/hosts",
                Some(90),
            )],
            ThemePref::Dark,
        );
        inject_edit_dialog(&mut h, Some(90), Some("自定义 90 秒"));
        h.step();
        h.step();
        h.get_by_role_and_label(egui::Role::ComboBox, "自定义 90 秒")
            .click(); // 开层
        h.run();
        // 展开态下锚件 label 与置顶项同名——get_by_label 双匹配必 panic（r2-I1）
        h.get_by_role_and_label(egui::Role::MenuItem, "自定义 90 秒")
            .click();
        h.run();
        let dlg = h.state().edit_dialog.as_ref().expect("编辑弹窗应保持开");
        assert_eq!(dlg.interval, Some(90), "点置顶项应保值不变");
        assert_eq!(
            dlg.interval_custom_label.as_deref(),
            Some("自定义 90 秒"),
            "标签必须原样保留（误清标签变体，r5-M5）"
        );
    }

    /// 断言 3（Escape 关层不关弹窗）：Esc → 弹层关（判定通道同断言 1）且
    /// 编辑弹窗本体保持开（r1-M3；egui Modal 在 any_popup_open 时不消费
    /// Escape——containers/modal.rs should_close 判据）
    #[tokio::test]
    async fn t_combo_escape_closes_popup_not_dialog() {
        let _g = testutil::io_lock();
        let _r = testutil::render_lock();
        testutil::test_root();
        testutil::write_hosts("127.0.0.1 localhost\n");
        let mut h = app_harness(
            vec![remote_entry(
                "r1",
                "GitHub 加速",
                "https://example.com/hosts",
                Some(90),
            )],
            ThemePref::Dark,
        );
        inject_edit_dialog(&mut h, Some(90), Some("自定义 90 秒"));
        h.step();
        h.step();
        h.get_by_role_and_label(egui::Role::ComboBox, "自定义 90 秒")
            .click();
        h.run();
        assert!(
            h.query_by_role_and_label(egui::Role::MenuItem, "每周")
                .is_some(),
            "前置：层应已开"
        );
        h.key_press(egui::Key::Escape);
        h.run();
        h.run(); // 关闭类双帧收敛
        assert!(
            h.query_by_role_and_label(egui::Role::MenuItem, "每周")
                .is_none(),
            "Escape 后弹层应关"
        );
        assert!(
            h.state().edit_dialog.is_some(),
            "Escape 只关弹层，编辑弹窗本体应保持开（r1-M3）"
        );
    }

    /// 断言 4（字号组）：点「125%」→ 点击当帧直写 pending（r4-I1）——观测
    /// `pending_settings.0.ui_font_scale==1.25`；`settings` 字段要等 500ms
    /// 防抖 + 异步 update_settings 才翻，禁作断言面；`zoom_factor()` 即时
    /// 生效佐证（immediate_scale）
    #[tokio::test]
    async fn t_combo_font_scale_writes_pending() {
        let _g = testutil::io_lock();
        let _r = testutil::render_lock();
        testutil::test_root();
        testutil::write_hosts("127.0.0.1 localhost\n");
        let mut h = app_harness(
            vec![local_entry("a1", "开发环境", "127.0.0.1 dev.local", true)],
            ThemePref::Dark,
        );
        inject_settings(&mut h, 0.9);
        h.step();
        h.step();
        h.get_by_role_and_label(egui::Role::ComboBox, "自定义 90%")
            .click(); // 开层
        h.run();
        h.get_by_label("125%").click(); // 项文本专有唯一（全文精确匹配，r1-M2）
        h.run();
        let pending = h
            .state()
            .pending_settings
            .as_ref()
            .expect("pending_settings 应在场");
        assert!(
            (pending.0.ui_font_scale - 1.25).abs() < f32::EPSILON,
            "点击当帧应直写 pending ui_font_scale=1.25"
        );
        assert!(
            (h.ctx.zoom_factor() - 1.25).abs() < f32::EPSILON,
            "immediate_scale 应即时生效（zoom_factor 佐证）"
        );
    }

    // ---- interval 清空通道（change 2026-11-20-ue-feedback-chain A2）-----------

    /// C1 复现原路径（断言先行三步法 T1b）：remote 弹窗选「关闭」预设 → 保存 →
    /// state 真实清空（读回 None）+ 重开弹窗回显「关闭」预设项。T1a 机械中间态
    /// 下 Some(None) 被 update_entry 忽略 → state 清空断言跑红（清空不生效），
    /// T1c 转终态后转绿。url 用 127.0.0.1:1（保存成功触发的立即首拉秒拒连，
    /// 不触外网、不影响断言）；守卫注入双份（guard_no_apply 先例）
    #[tokio::test]
    async fn t_edit_dialog_remote_off_preset_clears_interval() {
        let _g = testutil::io_lock();
        let _r = testutil::render_lock();
        testutil::test_root();
        testutil::write_hosts("127.0.0.1 localhost\n");
        let mut h = app_harness(
            vec![remote_entry(
                "r1",
                "GitHub 加速",
                "http://127.0.0.1:1/hosts",
                Some(3600),
            )],
            ThemePref::Dark,
        );
        guard_no_apply(&mut h);
        h.state_mut().edit_dialog = Some(EditDialog {
            edit_id: Some("r1".to_string()),
            title: "GitHub 加速".to_string(),
            kind: EntryKind::Remote,
            url: "http://127.0.0.1:1/hosts".to_string(),
            interval: Some(3600),
            interval_custom_label: None,
            error: None,
            save_in_flight: false,
        });
        h.step();
        h.step(); // Modal sizing 收敛后再交互
        // 开层 → 选「关闭」预设（预设项 label 专有唯一）
        h.get_by_role_and_label(egui::Role::ComboBox, "1 小时")
            .click();
        h.run();
        h.get_by_role_and_label(egui::Role::MenuItem, "关闭（不自动刷新）")
            .click();
        h.run();
        h.run(); // 关闭类双帧收敛（r4-M2）
        {
            let dlg = h.state().edit_dialog.as_ref().expect("编辑弹窗应保持开");
            assert_eq!(
                dlg.interval, None,
                "选「关闭」应把弹窗 interval 翻转为 None"
            );
            assert!(dlg.interval_custom_label.is_none(), "选预设应清自定义标签");
        }
        // 保存 → 确定性轮询（r3-M5）：yield_now+run 循环至 edit_dialog 关。
        //（保存前清飞行残留快照（2026-12-05 环境确定化）：前序测试泄漏的
        // spawn_blocking apply 跨测试边界存活（App 后台任务不受 testutil
        // io_lock 约束），可在本测试 write_hosts 清盘清快照之后追写 hosts.last
        //（其写盘→写快照几 ms 窗口被插入）——快照残留 + 盘面干净 → 保存
        // apply 判冲突 → 失败留窗 → 本断言（弹窗关）永不满足，全量负载下
        // 稳定复现。测试世界从「无快照」基线出发是 write_hosts 契约，此处
        // 在 apply 触发前对齐同一契约）
        let _ = std::fs::remove_file(crate::store::config_dir().join("hosts.last"));
        h.get_by_role_and_label(egui::Role::Button, "保存").click();
        for _ in 0..100 {
            if h.state().edit_dialog.is_none() {
                break;
            }
            tokio::task::yield_now().await;
            tokio::time::sleep(std::time::Duration::from_millis(1)).await;
            h.run();
        }
        assert!(
            h.state().edit_dialog.is_none(),
            "轮询上限 100 次超限：保存未完成、编辑弹窗未关"
        );
        // C1 根治断言：state 真实清空（机械中间态下 interval 仍 Some(3600) → 红跑）
        let st = h.state().app.read_state();
        let saved = st
            .entries
            .iter()
            .find(|e| e.id == "r1")
            .expect("remote 条目应仍在场");
        assert_eq!(
            saved.refresh_interval_sec, None,
            "选「关闭」保存后 interval 应真实清空（C1 根治）"
        );
        drop(st);
        // C1 症状断言：重开弹窗刷新间隔回显「关闭」预设项（缺陷症状=重开显示旧值）
        h.state_mut().open_edit_dialog(Some("r1"));
        h.step();
        h.step();
        assert!(
            h.query_by_role_and_label(egui::Role::ComboBox, "关闭（不自动刷新）")
                .is_some(),
            "重开弹窗刷新间隔应回显「关闭」预设项"
        );
    }

    // ---- text_edit 换库（change 2026-11-18-fluent2-text-edit）------------------
    // 交互断言 2 组（10-ui §4 全规程）。守卫注入双份（r4-M1）：remote 夹具 on=true
    // 首帧会 spawn 启动 apply 真跑 flushdns 子进程——startup_apply_done=true 跳过
    // 启动分支（conflict-modal 先例）+ settings.flush_dns_after_apply=false 双保险。
    // 本 change 不加新快照面；12 张既有 app 快照有意重生成（UPDATE_SNAPSHOTS 跑）。

    /// 「清除」字面量：库 egui-fluent2 私有常量 CLEAR_BUTTON_LABEL（src/widgets/
    /// text_edit.rs:71）无 pub 导出，app 测试用字面量——库值变更时此处同步维护（r3-M2）
    const CLEAR_BUTTON_LABEL: &str = "清除";

    /// 断言 1（过滤框清除钮）：夹具钉 filter="zzz-no-match" 零命中（"example" 会经
    /// url 字段自相命中 github 夹具条目，r3-M1——钉子避开）且选中非首项（清除后
    /// matches_filter("") 恒真、选中保护不切换——「保持不变」须与「切首项」可辨，
    /// r1-I2）→ 聚焦过滤框（单行 TextInput role 通道唯一——多行编辑器是
    /// MultilineTextInput 不混入，r2-M7；列表被滤空但编辑区仍渲染选中条目 r1——
    /// remote 编辑器无单行 TextInput，本断言 role 通道多命中即 panic 响亮兜底）
    /// → run 后先断清除钮在场（防空转守卫，库 tests/text_edit.rs:89-93 同款）
    /// → 点清除钮 → 双帧收敛 → 断 filter 空 + 选中 id 保持不变
    #[tokio::test]
    async fn t_text_edit_filter_clear_button() {
        let _g = testutil::io_lock();
        let _r = testutil::render_lock();
        testutil::test_root();
        testutil::write_hosts("127.0.0.1 localhost\n");
        let mut h = app_harness(
            vec![
                local_entry("a1", "开发环境", "127.0.0.1 dev.local", true),
                remote_entry("r1", "GitHub 加速", "https://example.com/hosts", Some(90)),
            ],
            ThemePref::Dark,
        );
        // 守卫注入双份（r4-M1）：跳过首帧启动 apply + 关 flushdns 子进程
        h.state_mut().startup_apply_done = true;
        h.state_mut().app.write_state().settings.flush_dns_after_apply = false;
        // 钉子：filter 零命中（选中被滤掉态）+ 选中非首项
        {
            let st = h.state_mut();
            st.filter = "zzz-no-match".to_string();
            st.selected_id = Some("r1".to_string());
        }
        h.step();
        h.step();
        // 聚焦过滤框：单行 TextInput 全窗唯一（库规程 role 通道，r1-M3）
        h.get_by_role(egui::Role::TextInput).click();
        h.run();
        h.run(); // 授焦滞后一帧（库内建机制），补帧收敛清除钮可见性
        // 防空转守卫：清除钮必须已在场（聚焦+非空），否则后续点击空转假绿（r2-M5）
        assert!(
            h.query_by_label(CLEAR_BUTTON_LABEL).is_some(),
            "前置：聚焦+非空时清除钮应在场"
        );
        // 案 B：点击分流于 TextEdit 自身命中区，清空且焦点恒留框内（不转移焦点）
        h.get_by_role_and_label(egui::Role::Button, CLEAR_BUTTON_LABEL)
            .click();
        h.run();
        h.run(); // 关闭类双帧收敛
        assert_eq!(h.state().filter, "", "点击清除钮应清空过滤词");
        assert_eq!(
            h.state().selected_id.as_deref(),
            Some("r1"),
            "清除后选中保护不切换（matches_filter(\"\") 恒真，不是切首项）"
        );
    }

    /// 断言 2（标题 Enter 保存）：local 夹具 + 注入 dlg.title 钉异值「新标题」
    /// （同值 Enter 只是原样重存、断言无可观测差值，r3-I1）+ 三注入守卫
    /// （startup_apply_done=true 先例 + flush_dns_after_apply=false +
    /// save_in_flight=false 初始态）。聚焦标题框走 role+value 组合通道（弹窗标题框
    /// 与主窗过滤框同为单行 TextInput，双匹配——异值 value 唯一辨析）→ Enter
    /// → 确定性轮询（r3-M5）：yield_now+run 循环至 edit_dialog 关，上限 100 次
    /// 超限 panic——弹窗关闭发生在异步保存结果被 poll 消费时（非同步态；终止条件
    /// 不钉 save_in_flight——成功路径不回位，r2-I1）→ 断弹窗关 + entries 标题
    /// 更新（保存走 app 管线写 testutil 重定向的临时 hosts，非真系统 hosts）
    #[tokio::test]
    async fn t_text_edit_title_enter_saves() {
        let _g = testutil::io_lock();
        let _r = testutil::render_lock();
        testutil::test_root();
        testutil::write_hosts("127.0.0.1 localhost\n");
        let mut h = app_harness(
            vec![local_entry("a1", "开发环境", "127.0.0.1 dev.local", true)],
            ThemePref::Dark,
        );
        h.state_mut().startup_apply_done = true;
        h.state_mut().app.write_state().settings.flush_dns_after_apply = false;
        // 注入异值标题（≠条目现标题「开发环境」，r3-I1）；save_in_flight=false
        // 初始态（Enter 路径守卫 ui.rs :2419 不因在途保存拒发）
        h.state_mut().edit_dialog = Some(EditDialog {
            edit_id: Some("a1".to_string()),
            title: "新标题".to_string(),
            kind: EntryKind::Local,
            url: String::new(),
            interval: None,
            interval_custom_label: None,
            error: None,
            save_in_flight: false,
        });
        h.step();
        h.step(); // Modal sizing 收敛后再交互（conflict-modal 先例）
        // 聚焦标题框：弹窗标题框与主窗过滤框同为单行 TextInput——role+value 异值
        // 组合唯一（By 组合过滤器，每次临时借用不与 h.run() 的 &mut 冲突）
        h.get(
            egui_kittest::kittest::By::new()
                .role(egui::Role::TextInput)
                .value("新标题"),
        )
        .click();
        h.run();
        h.run();
        // 防空转守卫：标题框必须已聚焦（焦点不在则 Enter 不进 lost_focus+Enter 分支）
        assert!(
            h.get(
                egui_kittest::kittest::By::new()
                    .role(egui::Role::TextInput)
                    .value("新标题"),
            )
            .is_focused(),
            "前置：标题框应已聚焦（role+value 通道）"
        );
        h.key_press(egui::Key::Enter);
        h.run(); // Enter 帧：单行框 surrender_focus（egui builder.rs:1357）同帧
                 // lost_focus → save_clicked → spawn 异步保存
        // 确定性轮询（r3-M5）：异步保存结果被 poll 消费后才关弹窗
        for _ in 0..100 {
            if h.state().edit_dialog.is_none() {
                break;
            }
            tokio::task::yield_now().await;
            tokio::time::sleep(std::time::Duration::from_millis(1)).await;
            h.run();
        }
        assert!(
            h.state().edit_dialog.is_none(),
            "轮询上限 100 次超限：保存未完成、编辑弹窗未关"
        );
        let st = h.state().app.read_state();
        let saved = st
            .entries
            .iter()
            .find(|e| e.id == "a1")
            .expect("local 条目应仍在场");
        assert_eq!(
            saved.title, "新标题",
            "Enter 保存应把条目标题更新为注入异值"
        );
    }

    // ---- 拨动开关换库（change 2026-11-19-fluent2-toggle-switch）----------------
    // A1/A2 条目行交互链 + a11y 双槽、A3 设置行保存链（40-acceptance §A）。
    // 时序家规：kittest click 只入队不推帧——每次 click 后 run()；flip/保存走
    // tokio spawn + 墙钟防抖——yield_now+run 轮询 / 真 sleep 过防抖（editor-draft
    // 组 424a6f1 手法）。
    // a11y 槽位机制（实现期核实 egui response.rs/context.rs）：帧内同 id 复用同一
    // accesskit builder（Vacant entry 只插一次）——库件 widget_info 先写 toggled、
    // 调用点 widget_info 后写 label；Role::Switch 不命中 CheckBox+selected=None 的
    // set_toggled(Mixed) 打回分支（response.rs :1069-1072），双槽并存。

    /// A1+A2（条目行开关）：双条目 fixture 两枚 Switch role 并存——get_by_role
    /// 单节点契约遇多节点必 panic（verify-busy 先例），计数走 query_all 变体、
    /// 定位走 role+label「拨动开关：{条目标题}」（D3 消歧义）→ 双槽断言（label
    /// 可查 + accesskit toggled 直达）→ 点击 → yield_now+run 轮询驱动 spawn_flip
    /// 的 tokio 任务（step 单帧不 poll runtime，r2-M-4）→ entry.on 翻转 +
    /// toggled 随态；另一枚不受影响。
    #[tokio::test]
    async fn t_entry_row_switch_flip_and_a11y() {
        let _g = testutil::io_lock();
        let _r = testutil::render_lock();
        testutil::test_root();
        testutil::write_hosts("127.0.0.1 localhost\n");
        let mut h = app_harness(
            vec![
                local_entry("a1", "开发环境", "127.0.0.1 dev.local", true),
                local_entry("a2", "测试环境", "127.0.0.2 test.local", false),
            ],
            ThemePref::Dark,
        );
        guard_no_apply(&mut h);
        h.state_mut().selected_id = Some("a1".to_string());
        h.step();
        // 前置：role 计数恰 2（同 role 多节点 get_by_role 必 panic）
        assert_eq!(
            h.query_all_by_role(egui::Role::Switch).count(),
            2,
            "前置：双条目 fixture 两枚 Switch 并存"
        );
        // A2 双槽并存：label 槽（get_by_role_and_label 单节点命中）+ toggled 直达
        assert_eq!(
            h.get_by_role_and_label(egui::Role::Switch, "拨动开关：开发环境")
                .accesskit_node()
                .toggled(),
            Some(egui::accesskit::Toggled::True),
            "A2：库 toggled 直达（widget_info label 覆盖不擦 toggled）"
        );
        assert_eq!(
            h.get_by_role_and_label(egui::Role::Switch, "拨动开关：测试环境")
                .accesskit_node()
                .toggled(),
            Some(egui::accesskit::Toggled::False),
            "A2：off 枚 toggled=False 同通道可断"
        );
        // A1：点击 → 轮询 flip 消费（entry.on 翻转）
        h.get_by_role_and_label(egui::Role::Switch, "拨动开关：开发环境")
            .click();
        let mut flipped = false;
        for _ in 0..100 {
            tokio::task::yield_now().await;
            tokio::time::sleep(std::time::Duration::from_millis(1)).await;
            h.run();
            if h
                .state()
                .app
                .read_state()
                .entries
                .iter()
                .find(|e| e.id == "a1")
                .map(|e| e.on)
                == Some(false)
            {
                flipped = true;
                break;
            }
        }
        assert!(flipped, "A1：点击开关应经 spawn_flip 翻转 entry.on");
        // a11y 随态：toggled 翻 False；另一枚不受影响
        assert_eq!(
            h.get_by_role_and_label(egui::Role::Switch, "拨动开关：开发环境")
                .accesskit_node()
                .toggled(),
            Some(egui::accesskit::Toggled::False),
            "A1：翻转后 toggled 随态"
        );
        assert_eq!(
            h.state()
                .app
                .read_state()
                .entries
                .iter()
                .find(|e| e.id == "a2")
                .map(|e| e.on),
            Some(false),
            "A1：未点击的另一枚不受影响"
        );
    }

    // ---- 系统 hosts 只读视图退出（2026-11-21 实机 bug：点「系统 hosts」后点
    // 已选中条目行切不回条目视图——退出视图嵌在「换条目」分支内，选中未变则
    // 永不执行）--------------------------------------------------------------
    /// 注入 selected_id=a1 + show_system_hosts=true（实机卡死态：hosts 视图下
    /// 条目行不显示高亮但内部仍选中）→ 点击 a1 行体左半空白（行体无 a11y 名——
    /// 借同行 Switch 节点 rect 取行中心 y，x=50 面板空白区避开右缘钮/开关；
    /// 事件注入照抄 kittest node.click_button 的 PointerMoved+press+release 三段）
    /// → 断言 show_system_hosts 翻 false（纯视图退出）+ 选中保持不变。
    #[tokio::test]
    async fn t_system_hosts_view_exit_by_clicking_selected_row() {
        let _g = testutil::io_lock();
        let _r = testutil::render_lock();
        testutil::test_root();
        testutil::write_hosts("127.0.0.1 localhost\n");
        let mut h = app_harness(
            vec![
                local_entry("a1", "开发环境", "127.0.0.1 dev.local", true),
                local_entry("a2", "测试环境", "127.0.0.2 test.local", false),
            ],
            ThemePref::Dark,
        );
        guard_no_apply(&mut h);
        h.state_mut().selected_id = Some("a1".to_string());
        h.state_mut().show_system_hosts = true;
        h.step();
        assert!(h.state().show_system_hosts, "前置：hosts 只读视图在位");
        let sw_rect = h
            .get_by_role_and_label(egui::Role::Switch, "拨动开关：开发环境")
            .rect();
        let row_pos = egui::pos2(50.0, sw_rect.center().y);
        h.event(egui::Event::PointerMoved(row_pos));
        for pressed in [true, false] {
            h.event(egui::Event::PointerButton {
                pos: row_pos,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: egui::Modifiers::default(),
            });
        }
        h.run();
        assert!(
            !h.state().show_system_hosts,
            "点已选中条目行应退出系统 hosts 只读视图（退出与换条目是两件事）"
        );
        assert_eq!(
            h.state().selected_id.as_deref(),
            Some("a1"),
            "选中保持不变（本就选中，无需切换）"
        );
    }

    /// A3（设置行开关交互链）：设置弹窗打开 → 四开关各自点击（label = 各自行
    /// 文本，同 role 四并存一律 role+label 通道）→ changed 当帧直写 pending
    /// （r4-I1 同源）→ 保存走墙钟 500ms 防抖 + tokio spawn（kittest 仿真时间
    /// 推不动 Instant——真 sleep ≥600ms + run 轮询，editor-draft 组手法）→
    /// state 落地 + pending 清空（flush_pending_settings「state 追上即停」收敛）。
    /// autostart 预置 true、点击翻回 false（净零——update_settings 的 autostart
    /// 分支不触发，避开真 schtasks 子进程）；底部卡片在滚动折叠线下（settings
    /// 快照实证）——先 scroll_to_me 再点击。
    #[tokio::test]
    async fn t_settings_switches_click_saves() {
        let _g = testutil::io_lock();
        let _r = testutil::render_lock();
        testutil::test_root();
        testutil::write_hosts("127.0.0.1 localhost\n");
        let mut h = app_harness(
            vec![local_entry("a1", "开发环境", "127.0.0.1 dev.local", true)],
            ThemePref::Dark,
        );
        h.state_mut().startup_apply_done = true;
        let mut s = h.state().app.read_state().settings.clone();
        s.autostart = true;
        h.state_mut().pending_settings = Some((s, Instant::now()));
        h.state_mut().show_settings = true;
        h.step();
        h.step(); // Modal sizing 收敛（S3 先例）
        assert_eq!(
            h.query_all_by_role(egui::Role::Switch).count(),
            5,
            "前置：设置弹窗四枚 Switch + 烟层下主视图条目行一枚（弹窗类画面条目列表仍入树，r2-I-1 口径）"
        );
        // 不在场断言（settings-button-removal A4）：「启用/停用」文字钮已删——
        // Role::Button + label 精确等值零命中（query 语义精确匹配非包含；role
        // 过滤承重：弹窗画面仍有「启用」字样〔徽章 tooltip/状态栏〕但均非
        // Button role——防钮被加回时无红灯）
        for label in ["启用", "停用"] {
            assert!(
                h.query_by_role_and_label(egui::Role::Button, label).is_none(),
                "A4：设置弹窗不应再有「{label}」文字钮（开关单独承职）"
            );
        }
        for label in [
            "写入后自动刷新 DNS",
            "启动 MCP server（仅 127.0.0.1）",
            "开机自启（schtasks）",
            "全局热键唤起 Alt+Shift+S",
        ] {
            h.get_by_role_and_label(egui::Role::Switch, label)
                .scroll_to_me();
            h.run();
            h.get_by_role_and_label(egui::Role::Switch, label).click();
            h.run();
        }
        // 点击当帧直写 pending：四字段翻转（flush true→false、mcp false→true、
        // autostart 翻回 state 值 false、hotkey true→false）
        {
            let pending = &h
                .state()
                .pending_settings
                .as_ref()
                .expect("pending_settings 应在场")
                .0;
            assert!(
                !pending.flush_dns_after_apply,
                "A3：点击应翻转 pending flush_dns_after_apply"
            );
            assert!(pending.mcp_enabled, "A3：点击应翻转 pending mcp_enabled");
            assert!(!pending.autostart, "A3：autostart 应翻回 false（净零）");
            assert!(
                !pending.hotkey_enabled,
                "A3：点击应翻转 pending hotkey_enabled"
            );
        }
        // 保存链：真 sleep 过 500ms 防抖 + run 轮询至 state 字段落地。收敛信号
        // 必须用 state（pending None 不可用：弹窗开着时 flush 的「state 追上即清」
        // 与 draw 侧「pending 缺席即从 state 重派生」（backdated 1s）恒等 ping-pong，
        // pending 永不可观测为 None——实现期诊断实证）
        std::thread::sleep(std::time::Duration::from_millis(600));
        let mut saved = false;
        for _ in 0..100 {
            tokio::task::yield_now().await;
            tokio::time::sleep(std::time::Duration::from_millis(1)).await;
            h.run();
            let st = h.state().app.read_state();
            if !st.settings.flush_dns_after_apply
                && st.settings.mcp_enabled
                && !st.settings.hotkey_enabled
            {
                saved = true;
                break;
            }
        }
        assert!(saved, "A3：防抖到期应真提交（update_settings）且 state 落地");
        let st = h.state().app.read_state();
        assert!(
            !st.settings.flush_dns_after_apply,
            "A3：flush_dns_after_apply 落地"
        );
        assert!(st.settings.mcp_enabled, "A3：mcp_enabled 落地");
        assert!(
            !st.settings.autostart,
            "A3：autostart 保持 false（未触发 schtasks）"
        );
        assert!(!st.settings.hotkey_enabled, "A3：hotkey_enabled 落地");
    }

    // ---- 按钮家族换库（change 2026-11-19-fluent2-button-family）--------------
    // A1 caption 四钮交互链 + A2 a11y label 恢复钉 + A3 filled 保存钮链
    //（40-acceptance §A，接线类断言随实现钉住）。
    // 时序家规：kittest click 只入队不推帧——每次 click 后 run()；保存走
    // tokio spawn 异步消费——yield_now+run 轮询（t_text_edit_title_enter_saves
    // 先例）。caption 四钮同 role 并存（get_by_label 双匹配必 panic 家规），
    // 一律 role+label 通道。

    /// A1+A2：标题栏四钮 label 可达（caption 调用点 widget_info 补名——库件
    /// 无 label 通道，迁移丢失面的回归钉）+ ✕/□/─ 三钮 click 通路存在
    ///（ViewportCommand 属 eframe 层 headless 不可断，窗控语义归实机第 4 层）
    /// + 主题快切钮 state 断言（点击后 applied_theme 翻转 + pending_settings
    /// 随写——纯 state 可查面）；A2 另两类：icon labeled(tip)（条目行 ✏，
    /// 库件内建 labeled）可查。A2 filled labeled(text) 由 A3 保存钮链覆盖
    ///（egui::Button 载体白得 label）
    #[tokio::test]
    async fn t_caption_buttons_click_and_theme_flip() {
        let _g = testutil::io_lock();
        let _r = testutil::render_lock();
        testutil::test_root();
        testutil::write_hosts("127.0.0.1 localhost\n");
        let mut h = app_harness(
            vec![local_entry("a1", "开发环境", "127.0.0.1 dev.local", true)],
            ThemePref::Dark,
        );
        guard_no_apply(&mut h);
        h.state_mut().selected_id = Some("a1".to_string());
        h.step();
        // A2 caption 四钮 label 恢复钉（Dark pref → ☀ glyph → 快切 tip =
        // 「切换到浅色主题」）：query 单节点命中即证（get 同通道，空匹配 panic）
        assert!(
            h.query_by_role_and_label(egui::Role::Button, "关闭窗口").is_some(),
            "A2：✕ 钮读屏名（调用点 widget_info 补）应可查"
        );
        assert!(
            h.query_by_role_and_label(egui::Role::Button, "最大化 / 还原").is_some(),
            "A2：□ 钮读屏名应可查"
        );
        assert!(
            h.query_by_role_and_label(egui::Role::Button, "最小化").is_some(),
            "A2：─ 钮读屏名应可查"
        );
        assert!(
            h.query_by_role_and_label(egui::Role::Button, "切换到浅色主题").is_some(),
            "A2：主题快切钮读屏名（tip 变量）应可查"
        );
        // A2 icon 类：条目行 ✏ label=tip（库 icon_button 内建 labeled(tip)）
        assert!(
            h.query_by_role_and_label(egui::Role::Button, "编辑配置").is_some(),
            "A2：icon 钮 label=tip（库件内建）应可查"
        );
        // A1 ✕/□/─ 三钮：click 不炸即证（label 可达 + 点击通路存在）
        h.get_by_role_and_label(egui::Role::Button, "关闭窗口").click();
        h.run();
        h.get_by_role_and_label(egui::Role::Button, "最大化 / 还原")
            .click();
        h.run();
        h.get_by_role_and_label(egui::Role::Button, "最小化").click();
        h.run();
        // A1 主题快切钮：state 断言（Dark → Light 翻转 + pending 随写）
        h.get_by_role_and_label(egui::Role::Button, "切换到浅色主题")
            .click();
        h.run();
        assert_eq!(
            h.state().applied_theme,
            ThemePref::Light,
            "A1：主题快切点击应翻转 applied_theme Dark→Light"
        );
        let pending = &h
            .state()
            .pending_settings
            .as_ref()
            .expect("A1：主题快切应写 pending_settings（持久化防抖缓冲）")
            .0;
        assert_eq!(
            pending.theme,
            ThemePref::Light,
            "A1：pending.theme 应随快切写 Light"
        );
    }

    /// A3：filled 保存钮链——编辑弹窗 → 库 filled_button「保存」（A2 filled
    /// labeled(text) 白得的同通道）→ 点击 → 保存路径断言。仿
    /// t_text_edit_title_enter_saves：注入异值标题（同值重存无可观测差）+
    /// 守卫（startup_apply_done / flushdns off / save_in_flight=false 初始态
    /// ——点击帧校验分支放行）。save_in_flight disabled 档不涉（成功路径
    /// 不回位——r2-I1 同口径），disabled 断言随行不立
    #[tokio::test]
    async fn t_filled_button_save_saves() {
        let _g = testutil::io_lock();
        let _r = testutil::render_lock();
        testutil::test_root();
        testutil::write_hosts("127.0.0.1 localhost\n");
        let mut h = app_harness(
            vec![local_entry("a1", "开发环境", "127.0.0.1 dev.local", true)],
            ThemePref::Dark,
        );
        h.state_mut().startup_apply_done = true;
        h.state_mut().app.write_state().settings.flush_dns_after_apply = false;
        h.state_mut().edit_dialog = Some(EditDialog {
            edit_id: Some("a1".to_string()),
            title: "新标题".to_string(),
            kind: EntryKind::Local,
            url: String::new(),
            interval: None,
            interval_custom_label: None,
            error: None,
            save_in_flight: false,
        });
        h.step();
        h.step(); // Modal sizing 收敛后再交互（conflict-modal 先例）
        // 防空转守卫：保存钮必须在场（label=「保存」，save_in_flight=false）
        assert!(
            h.query_by_role_and_label(egui::Role::Button, "保存").is_some(),
            "前置：filled 保存钮（label=「保存」）应在场"
        );
        // 保存前清飞行残留快照（off-preset 测试同款：前序测试泄漏的
        // spawn_blocking apply 跨测试边界追写 hosts.last → 保存 apply 判
        // 冲突失败留窗 → 弹窗关断言假红；对齐 write_hosts「无快照基线」契约）
        let _ = std::fs::remove_file(crate::store::config_dir().join("hosts.last"));
        h.get_by_role_and_label(egui::Role::Button, "保存").click();
        h.run();
        // 确定性轮询（r3-M5）：异步保存结果被 poll 消费后才关弹窗
        for _ in 0..100 {
            if h.state().edit_dialog.is_none() {
                break;
            }
            tokio::task::yield_now().await;
            tokio::time::sleep(std::time::Duration::from_millis(1)).await;
            h.run();
        }
        assert!(
            h.state().edit_dialog.is_none(),
            "轮询上限 100 次超限：保存未完成、编辑弹窗未关"
        );
        let st = h.state().app.read_state();
        let saved = st
            .entries
            .iter()
            .find(|e| e.id == "a1")
            .expect("local 条目应仍在场");
        assert_eq!(
            saved.title, "新标题",
            "点击保存应把条目标题更新为注入异值"
        );
    }

    // ---- 内容对话框换库（change 2026-11-18-fluent2-content-dialog）------------
    // A1-A6 交互断言（40-acceptance §A）+ 快照 3 张（§B2）。
    // 时序家规：钉 time 推帧照库 tests/content_dialog.rs push_frames——egui
    // time = raw.time.unwrap_or(prev + dt)，每帧显式钉完全确定；点击帧断
    // 路由动作（Some 值当帧），open 写回/状态清断在退场完成后帧（167ms）。
    // 异步断言家规：确定性轮询 yield_now + 真 sleep 1ms + step 上限 100
    //（delete_result / conflict_result / 批导入消费）+ 钉 time 推帧（退场
    // 时序）两组手法并用。sleep 不可省（2026-12-05 根治墙钟竞态假红）：
    // yield_now 是非阻塞让步只轮询已就绪任务，spawn_blocking 线程池冷启动
    // 完成唤醒实测 3-12ms，纯 yield_now 空转必然跑赢唤醒交付——负载越重
    // 越容易超限假红（全量并发下实测复现）；真 sleep 让 runtime 经 timer
    // 驱动消费外部线程唤醒，条件达成即 break，上限只防死锁不进断言语义。
    // 守卫注入家规：startup_apply_done=true 跳过首帧启动 apply +
    // flush_dns_after_apply=false（触发真实 apply 的测试不跑 flushdns 子进程）。

    /// 钉 time 推帧（库 push_frames 同款）。
    fn push_frames(h: &mut egui_kittest::Harness<'static, UiApp>, base: f64, n: usize) {
        for i in 0..n {
            h.input_mut().time = Some(base + i as f64 * (1.0 / 60.0));
            h.step();
        }
    }

    /// 守卫注入（真实 apply 触发类测试共用）：跳过首帧启动 apply + 关 flushdns
    fn guard_no_apply(h: &mut egui_kittest::Harness<'static, UiApp>) {
        h.state_mut().startup_apply_done = true;
        h.state_mut().app.write_state().settings.flush_dns_after_apply = false;
    }

    /// 注入删除确认弹窗（open=true，open 字段供 ContentDialog 退场写回检测）
    fn inject_delete_confirm(h: &mut egui_kittest::Harness<'static, UiApp>, id: &str) {
        guard_no_apply(h);
        h.state_mut().delete_confirm = Some(DeleteConfirm {
            id: id.to_string(),
            title: "开发环境".to_string(),
            summary: "local · 127.0.0.1 dev.local · 1 行 · 当前已生效".to_string(),
            open: true,
        });
    }

    /// 注入冲突 pending（disk/expected 各一行标记区块，写入即整包替换——
    /// state 层 Some→Some 无条件覆盖语义，20-api §5.2 代际检测的现实来源）
    fn inject_pending(
        h: &mut egui_kittest::Harness<'static, UiApp>,
        disk_line: &str,
        expected_line: &str,
    ) {
        guard_no_apply(h);
        h.state_mut().app.write_state().pending_conflict = Some(ConflictInfo {
            disk_block: Some(marked_block(disk_line)),
            expected_block: Some(marked_block(expected_line)),
        });
    }

    /// 行内 🗑 disabled 面查询（By predicate 直查 accesskit is_disabled 位——
    /// A2 add_enabled 断言面；icon_button 的 widget_info 需携带 label+enabled）
    fn inline_delete_disabled(h: &egui_kittest::Harness<'static, UiApp>) -> bool {
        h.query(
            egui_kittest::kittest::By::new()
                .role(egui::Role::Button)
                .label("删除条目（不可恢复）")
                .predicate(|n| n.is_disabled()),
        )
        .is_some()
    }

    /// A1 主链路：Primary 点击帧 spawn（delete_in_flight 置位）→ 退场窗口内
    /// delete_result 被 poll 消费后 delete_confirm 仍 Some（poll 零写弹窗状态
    /// ——误恢复「poll 成功清 delete_confirm」= stamp 孤儿 brick，此断言红，
    /// r8-I-r8-1）→ 写回帧清 → 同 harness 重开成功（stamp 完整性钉）。
    /// A2 尾段：非 in_flight 期行内 🗑 可用。
    #[tokio::test]
    async fn t_content_dialog_delete_primary_exit_and_stamp_reopen() {
        let _g = testutil::io_lock();
        let _r = testutil::render_lock();
        testutil::test_root();
        testutil::write_hosts("127.0.0.1 localhost\n");
        let mut h = app_harness(
            vec![local_entry("a1", "开发环境", "127.0.0.1 dev.local", true)],
            ThemePref::Dark,
        );
        // 守卫注入双份（r4-M1 同款先例——combo/filled 钮测试）：跳过首帧
        // 启动 apply + 关 flushdns 子进程。缺守卫时本测 delete 链路含真实
        // flushdns 子进程（默认 flush=true），全量并发负载下墙钟尖峰可突破
        // 下方退场窗口消费预算——flaky 根因（2026-11-19 根治；源码语义无涉：
        // in_flight 持至 apply 完成系设计行为）
        h.state_mut().startup_apply_done = true;
        h.state_mut().app.write_state().settings.flush_dns_after_apply = false;
        inject_delete_confirm(&mut h, "a1");
        push_frames(&mut h, 1.0, 20); // 门开帧 t=1.0，入场全长钉帧走完
        assert!(
            h.query_by_role_and_label(egui::Role::Dialog, "删除条目")
                .is_some(),
            "前置：删除确认对话框应已打开"
        );
        // Primary 点击帧（t=2.0 = 退场 anim_start 锚）
        h.get_by_role_and_label(egui::Role::Button, "删除").click();
        h.input_mut().time = Some(2.0);
        h.step();
        assert!(
            h.state().delete_in_flight,
            "Primary 点击帧应置 delete_in_flight（spawn 路由）"
        );
        assert!(
            h.state().delete_confirm.is_some(),
            "点击帧 delete_confirm 仍 Some（库点击必关——退场动画期未写回）"
        );
        // 先推一帧（不先 yield——spawn 闭包在 current-thread runtime 上无
        // yield 不前进，in_flight 期画面确定）：A2 核心断言，行内 🗑 disabled
        h.input_mut().time = Some(2.0 + 1.0 / 60.0);
        h.step();
        assert!(
            h.state().delete_in_flight,
            "退场首帧删除仍在途（未 yield 异步未推进）"
        );
        assert!(
            inline_delete_disabled(&h),
            "A2：in_flight 期行内 🗑 应 disabled（add_enabled 双发防护，r1-C1.5）"
        );
        // 退场窗口中间帧：delete_result 被 poll 消费（in_flight 复位可观测）
        // 而 delete_confirm 仍 Some。（2026-12-05 根治墙钟竞态假红：yield_now
        // 是非阻塞让步只轮询已就绪任务，不等待 blocking 线程池冷启动的完成
        // 唤醒——实测 3-12ms；原 2..=12 帧预算 1ms 内跑完必然扑空，环境稍慢
        // 即稳定红〔worktree 四配置复现〕。条件轮询 + 每帧真 sleep 1ms 给墙钟
        // 收敛机会；egui time 钉在退场窗口内与墙钟解耦——「窗口内消费」语义
        // 不变，200 次上限仅防死锁）
        let mut consumed = false;
        for i in 2..=200usize {
            tokio::task::yield_now().await;
            tokio::time::sleep(std::time::Duration::from_millis(1)).await;
            h.input_mut().time = Some(2.0 + (i as f64 / 60.0).min(12.0 / 60.0));
            h.step();
            if !h.state().delete_in_flight {
                consumed = true;
                break;
            }
        }
        assert!(
            consumed,
            "退场窗口内 delete_result 应被 poll 消费（delete_in_flight 复位）"
        );
        assert!(
            h.state().delete_confirm.is_some(),
            "poll 消费后 delete_confirm 仍 Some（poll 零写弹窗状态——误清即 stamp 孤儿，r2-C-r2-1）"
        );
        // 写回帧（t=2.5 > anim_start+167ms）：退场完成 → open 写回 → 转换帧清门
        push_frames(&mut h, 2.5, 20);
        assert!(
            h.state().delete_confirm.is_none(),
            "退场写回收敛帧 delete_confirm 应清"
        );
        // 异步删除本体落地（成功路径：条目移除）
        for _ in 0..100 {
            if h.state().app.read_state().entries.iter().all(|e| e.id != "a1") {
                break;
            }
            tokio::task::yield_now().await;
            tokio::time::sleep(std::time::Duration::from_millis(1)).await;
            h.run();
        }
        assert!(
            h.state().app.read_state().entries.iter().all(|e| e.id != "a1"),
            "异步删除应落地（条目移除）"
        );
        // 同 harness 重开成功（前一只 stamp 已由退场写回分支清——撞单实例
        // debug_assert 即红）
        inject_delete_confirm(&mut h, "a1");
        push_frames(&mut h, 4.0, 20);
        assert!(
            h.query_by_role_and_label(egui::Role::Dialog, "删除条目")
                .is_some(),
            "写回收敛后重开应正常打开（stamp 完整性）"
        );
        // A2 尾段：非 in_flight 期行内 🗑 可用（模态下 a11y 树仍含主界面）
        assert!(
            !inline_delete_disabled(&h),
            "非 in_flight 期行内 🗑 应可用"
        );
    }

    /// A1 失败路径 + A2 恢复：hosts 文件缺失 → 真实异步删除失败 → last_error
    /// 状态栏（spawn 既有通道，30-spec §3 修订）+ delete_in_flight 复位 +
    /// 行内 🗑 恢复可用；弹窗本体照常退场关闭（点击必关模型，失败不回弹窗）。
    #[tokio::test]
    async fn t_content_dialog_delete_failure_status_bar() {
        let _g = testutil::io_lock();
        let _r = testutil::render_lock();
        testutil::test_root();
        testutil::write_hosts("127.0.0.1 localhost\n");
        let mut h = app_harness(
            vec![local_entry("a1", "开发环境", "127.0.0.1 dev.local", true)],
            ThemePref::Dark,
        );
        std::fs::remove_file(testutil::hosts_file()).expect("移除 hosts 触发 apply 失败");
        inject_delete_confirm(&mut h, "a1");
        push_frames(&mut h, 1.0, 20);
        assert!(!inline_delete_disabled(&h), "前置：行内 🗑 初始可用");
        h.get_by_role_and_label(egui::Role::Button, "删除").click();
        h.input_mut().time = Some(2.0);
        h.step();
        assert!(h.state().delete_in_flight, "点击帧置 in_flight");
        // 异步失败落地 → poll 消费（in_flight 复位 + last_error 已由 spawn set）
        let mut failed = false;
        for _ in 0..100 {
            tokio::task::yield_now().await;
            tokio::time::sleep(std::time::Duration::from_millis(1)).await;
            h.run();
            if !h.state().delete_in_flight {
                failed = true;
                break;
            }
        }
        assert!(failed, "删除失败应经 poll 消费复位 delete_in_flight");
        // 弹窗照常退场关闭（失败反馈改状态栏，不回弹窗）
        push_frames(&mut h, 2.5, 20);
        assert!(
            h.state().delete_confirm.is_none(),
            "点击必关模型：失败也不回弹窗（退场写回收敛）"
        );
        let fresh = h.state().last_error.fresh();
        assert!(
            fresh
                .as_ref()
                .is_some_and(|m| m.contains("删除条目失败")),
            "失败应走 last_error 状态栏通道：{fresh:?}"
        );
        assert!(
            !inline_delete_disabled(&h),
            "失败复位后行内 🗑 恢复可用（可重试，30-spec §3）"
        );
    }

    /// A1 导入预览确认同族（r9-M-r9-1/r8-I-r8-1）：Some(Primary) spawn 批导入
    ///（结果走 last_info 既有通道，无专用槽）→ 退场期 import_preview 仍 Some
    /// → 写回帧清。
    #[tokio::test]
    async fn t_content_dialog_import_confirm_exit_window() {
        let _g = testutil::io_lock();
        let _r = testutil::render_lock();
        testutil::test_root();
        testutil::write_hosts("127.0.0.1 localhost\n");
        let mut h = app_harness(
            vec![local_entry("a1", "开发环境", "127.0.0.1 dev.local", true)],
            ThemePref::Dark,
        );
        guard_no_apply(&mut h);
        h.state_mut().import_preview = Some(ImportPreviewUi {
            parse: crate::store::ImportParse {
                entries: vec![local_entry("i1", "导入条目", "127.0.0.9 imported.local", true)],
                invalid_count: 0,
                warnings: vec![],
            },
            open: true,
        });
        push_frames(&mut h, 1.0, 20);
        assert!(
            h.query_by_role_and_label(egui::Role::Dialog, "确认导入").is_some(),
            "前置：导入预览对话框应已打开"
        );
        h.get_by_role_and_label(egui::Role::Button, "确认导入").click();
        h.input_mut().time = Some(2.0);
        h.step();
        // 退场窗口内等批导入结果落 last_info（既有通道可观测消费点）。
        //（2026-12-05 根治墙钟竞态假红，同 delete_primary 退场循环：条件轮询
        // + 每帧真 sleep 1ms 给墙钟收敛机会，egui time 钉窗口内与墙钟解耦，
        // 200 次上限仅防死锁）
        let mut done = false;
        for i in 1..=200usize {
            tokio::task::yield_now().await;
            tokio::time::sleep(std::time::Duration::from_millis(1)).await;
            h.input_mut().time = Some(2.0 + (i as f64 / 60.0).min(8.0 / 60.0));
            h.step();
            if h.state().last_info.lock().expect("last_info").is_some() {
                done = true;
                break;
            }
        }
        assert!(done, "批导入结果应落 last_info（既有通道，无专用槽）");
        assert!(
            h.state().import_preview.is_some(),
            "退场窗口内 import_preview 仍 Some（零外部写 open）"
        );
        push_frames(&mut h, 2.5, 20);
        assert!(
            h.state().import_preview.is_none(),
            "写回帧 import_preview 清"
        );
    }

    /// A3 三钮点击帧路由 + 退场复位 + 双重开入口 error 复位（r3-M-r3-10）：
    /// Some(Primary)→overwrite / Some(Secondary)→import / Some(None)→dismissed
    /// 当帧；退场完成帧 conflict_modal_open 复位；「处理冲突」与「重新应用」
    /// 重开均复位陈旧红字。
    #[tokio::test]
    async fn t_content_dialog_conflict_three_button_routing() {
        let _g = testutil::io_lock();
        let _r = testutil::render_lock();
        testutil::test_root();
        testutil::write_hosts("127.0.0.1 localhost\n");
        let mut h = app_harness(
            vec![local_entry("a1", "开发环境", "127.0.0.1 dev.local", true)],
            ThemePref::Dark,
        );
        guard_no_apply(&mut h);
        inject_pending(&mut h, "127.0.0.1 disk-a.local", "127.0.0.1 last-write.local");
        push_frames(&mut h, 1.0, 20);
        assert!(
            h.query_by_role_and_label(egui::Role::Dialog, "系统 hosts 区块被外部修改")
                .is_some(),
            "前置：冲突模态应已打开"
        );
        // Some(Primary) 当帧路由 overwrite
        h.get_by_role_and_label(egui::Role::Button, "覆盖重写").click();
        h.input_mut().time = Some(2.0);
        h.step();
        {
            let st = h.state();
            assert!(st.conflict_in_flight, "Some(Primary) 点击帧应置 conflict_in_flight");
            assert!(
                st.conflict_action_error.is_none(),
                "点击帧置位序含 action_error=None"
            );
            assert!(st.conflict_routed, "Some(_) 路由帧应置 conflict_routed（r3-I-r3-1）");
        }
        // 退场写回 → 门复位；真实成功收敛（state 层清 pending）→ ⑤ 复位 in_flight
        push_frames(&mut h, 2.5, 20);
        for _ in 0..100 {
            if h.state().app.read_state().pending_conflict.is_none() {
                break;
            }
            tokio::task::yield_now().await;
            tokio::time::sleep(std::time::Duration::from_millis(1)).await;
            h.run();
        }
        assert!(
            !h.state().conflict_modal_open,
            "退场完成帧 conflict_modal_open 复位"
        );
        assert!(
            !h.state().conflict_in_flight,
            "成功路径 ⑤ 分支应复位 in_flight（r4-I-r4-1）"
        );
        // Some(Secondary) 当帧路由 import
        inject_pending(&mut h, "127.0.0.1 disk-b.local", "127.0.0.1 last-write.local");
        push_frames(&mut h, 4.0, 20);
        h.get_by_role_and_label(egui::Role::Button, "导入为条目").click();
        h.input_mut().time = Some(5.0);
        h.step();
        {
            let st = h.state();
            assert!(
                st.conflict_in_flight,
                "Some(Secondary) 点击帧路由 conflict_import"
            );
            assert!(st.conflict_routed, "Some(_) 路由帧应置 conflict_routed");
        }
        push_frames(&mut h, 5.5, 20);
        for _ in 0..100 {
            if h.state().app.read_state().pending_conflict.is_none() {
                break;
            }
            tokio::task::yield_now().await;
            tokio::time::sleep(std::time::Duration::from_millis(1)).await;
            h.run();
        }
        assert!(
            h.state()
                .app
                .read_state()
                .entries
                .iter()
                .any(|e| e.title.starts_with("导入自系统 hosts")),
            "导入为条目应落地新 local 条目"
        );
        // Some(None) 当帧 dismissed（close 钮 = 暂不处理）
        inject_pending(&mut h, "127.0.0.1 disk-c.local", "127.0.0.1 last-write.local");
        push_frames(&mut h, 7.0, 20);
        h.get_by_role_and_label(egui::Role::Button, "暂不处理").click();
        h.input_mut().time = Some(8.0);
        h.step();
        {
            let st = h.state().app.read_state();
            assert!(st.conflict_dismissed, "Some(None) 点击帧当帧置 dismissed");
            assert!(st.pending_conflict.is_some(), "dismissed 不清 pending（状态栏常驻）");
        }
        push_frames(&mut h, 8.5, 20);
        assert!(
            !h.state().conflict_modal_open,
            "dismissed 路由后照常退场写回收敛"
        );
        // 双重开入口 error 复位：error 在场 + dismissed 态门不重开 →
        // 「处理冲突」重开复位 error 且无红字
        *h.state().conflict_result.lock().expect("conflict_result") =
            Some("mock 失败".to_string());
        h.run(); // poll_conflict_result 消费（原样零改动通道）
        assert_eq!(
            h.state().conflict_action_error.as_deref(),
            Some("mock 失败"),
            "poll_conflict_result 应回填 error 并复位 in_flight"
        );
        push_frames(&mut h, 9.0, 3);
        assert!(
            !h.state().conflict_modal_open,
            "dismissed 态不自动重开（防重弹）"
        );
        h.get_by_label("处理冲突").click();
        h.run();
        {
            let st = h.state();
            assert!(
                st.conflict_action_error.is_none(),
                "「处理冲突」重开应复位 error（r3-M-r3-10）"
            );
            assert!(
                !st.app.read_state().conflict_dismissed,
                "「处理冲突」应复位 dismissed"
            );
        }
        push_frames(&mut h, 10.0, 20);
        assert!(h.state().conflict_modal_open, "重开后模态应打开");
        assert!(
            h.query_by_label_contains("操作失败").is_none(),
            "陈旧红字不显示"
        );
        // 「重新应用」入口同款（r8-M-r8-4）：造 error + dismissed + apply_fail
        *h.state().conflict_result.lock().expect("conflict_result") =
            Some("mock 失败 2".to_string());
        h.run();
        h.get_by_role_and_label(egui::Role::Button, "暂不处理").click();
        h.input_mut().time = Some(11.0);
        h.step();
        push_frames(&mut h, 11.5, 20);
        h.state_mut().app.write_state().apply_status = Some(crate::state::ApplyStatus {
            ok: false,
            at_ms: 1_700_000_000_000,
            bytes_written: 0,
            legacy_stripped: false,
            invalid_lines: 0,
            error: Some("mock apply 失败".to_string()),
            post_cmd_error: None,
            fallback_used: false,
        });
        h.run(); // 状态栏出现「重新应用」钮
        h.get_by_label("重新应用（重试写入系统 hosts）").click();
        h.run();
        {
            let st = h.state();
            assert!(
                st.conflict_action_error.is_none(),
                "「重新应用」重开应复位 error（r3-M-r3-10）"
            );
            assert!(
                !st.app.read_state().conflict_dismissed,
                "「重新应用」应复位 dismissed"
            );
        }
    }

    /// A4 (i)-(iv)：失败重弹 / 成功不重弹 / 成功后再开（⑤+代际双保险）/
    /// ⑤ 直接钉。失败与成功都走真实 apply 管线（hosts 文件移除/恢复）。
    #[tokio::test]
    async fn t_content_dialog_conflict_failure_reopen_success_no_reopen() {
        let _g = testutil::io_lock();
        let _r = testutil::render_lock();
        testutil::test_root();
        testutil::write_hosts("127.0.0.1 localhost\n");
        let mut h = app_harness(
            vec![local_entry("a1", "开发环境", "127.0.0.1 dev.local", true)],
            ThemePref::Dark,
        );
        guard_no_apply(&mut h);
        inject_pending(&mut h, "127.0.0.1 disk-a.local", "127.0.0.1 last-write.local");
        push_frames(&mut h, 1.0, 20);
        // (i) 真实失败链：移除 hosts → 覆盖重写 → apply 失败 → poll 回填 →
        // 退场写回 → 门关 → 析取门第一支自动重弹红字
        std::fs::remove_file(testutil::hosts_file()).expect("移除 hosts 触发 apply 失败");
        h.get_by_role_and_label(egui::Role::Button, "覆盖重写").click();
        h.input_mut().time = Some(2.0);
        h.step();
        assert!(h.state().conflict_in_flight, "点击帧置 in_flight");
        // 失败落地条件轮询（2026-12-05 根治墙钟竞态假红，同 delete_primary
        // 退场循环：yield_now 非阻塞让步等不到 blocking 线程池冷启动完成唤醒
        // （3-12ms），钉帧预算扑空即假红；条件轮询 + 每帧真 sleep 1ms，egui
        // time 钉 min(i,8)/60 保持退场窗内——写回后才重弹的时序可辨性不变，
        // 200 次上限仅防死锁）
        let mut failed = false;
        for i in 1..=200usize {
            tokio::task::yield_now().await;
            tokio::time::sleep(std::time::Duration::from_millis(1)).await;
            h.input_mut().time = Some(2.0 + (i as f64 / 60.0).min(8.0 / 60.0));
            h.step();
            let st = h.state();
            if !st.conflict_in_flight && st.conflict_action_error.is_some() {
                failed = true;
                break;
            }
        }
        assert!(failed, "apply 失败应经 poll_conflict_result 回填 error");
        push_frames(&mut h, 2.5, 1); // 写回帧（t=2.5 ≥ anim_start+167ms）
        assert!(
            !h.state().conflict_modal_open,
            "失败后门经退场写回关闭（路由过必等写回）"
        );
        push_frames(&mut h, 3.0, 3);
        assert!(
            h.state().conflict_modal_open,
            "(i) 失败重弹：error=Some 走析取门第一支自动重开"
        );
        assert!(
            h.query_by_label_contains("操作失败").is_some(),
            "(i) 重弹模态应显示红字"
        );
        assert!(
            h.state().app.read_state().pending_conflict.is_some(),
            "真实失败不动 pending（模态错误槽承载）"
        );
        // (ii) 真实成功链：恢复 hosts → 覆盖重写 → apply 成功 → state 层清
        // pending → 退场写回 → 门关且保持关不闪弹
        testutil::write_hosts("127.0.0.1 localhost\n");
        h.get_by_role_and_label(egui::Role::Button, "覆盖重写").click();
        h.input_mut().time = Some(4.0);
        h.step();
        assert!(h.state().conflict_in_flight, "(ii) 点击帧置 in_flight");
        for _ in 0..100 {
            if h.state().app.read_state().pending_conflict.is_none() {
                break;
            }
            tokio::task::yield_now().await;
            h.run();
        }
        assert!(
            h.state().app.read_state().pending_conflict.is_none(),
            "(ii) 成功应由 state 层收敛清 pending"
        );
        push_frames(&mut h, 4.5, 20);
        assert!(!h.state().conflict_modal_open, "(ii) 写回帧门关");
        push_frames(&mut h, 5.0, 3);
        assert!(
            !h.state().conflict_modal_open,
            "(ii) 成功路径保持关不闪弹"
        );
        assert!(
            h.state().conflict_action_error.is_none(),
            "(ii) 成功路径 error 保持空"
        );
        // (iv) ⑤ 直接钉：写回收敛且 pending=None 的次帧 in_flight 必复位
        //（删 ⑤ 即红，与代际无关，r6-I-r6-1）
        assert!(
            !h.state().conflict_in_flight,
            "(iv) ⑤ pending-None 门关分支应复位 in_flight（删 ⑤ 即红）"
        );
        // (iii) 成功后再开：注入异值新 pending → 模态自动重开（⑤ 复位与代际
        // 复位双保险——两处复位点皆删时此断言红，单删其一被另一掩蔽仍绿）
        inject_pending(&mut h, "127.0.0.1 disk-new.local", "127.0.0.1 last-write.local");
        push_frames(&mut h, 6.0, 20);
        assert!(
            h.state().conflict_modal_open,
            "(iii) 成功收敛后注入异值新 pending 应自动重开"
        );
    }

    /// A4 同值注入变体（r5-I-r5-2 原始死锁序列复现）：成功收敛落进退场窗口
    ///（写回帧之前、已有至少一帧观察到 pending=None）注入与旧冲突逐字相同的
    /// pending → 中间帧断言 ② 代际检查已把 in_flight 复位 + 写回后自动重开
    ///——身份退回内容相等（删 saw 臂）时 in_flight 滞留此断言红。
    #[tokio::test]
    async fn t_content_dialog_conflict_same_value_regeneration() {
        let _g = testutil::io_lock();
        let _r = testutil::render_lock();
        testutil::test_root();
        testutil::write_hosts("127.0.0.1 localhost\n");
        let mut h = app_harness(
            vec![local_entry("a1", "开发环境", "127.0.0.1 dev.local", true)],
            ThemePref::Dark,
        );
        guard_no_apply(&mut h);
        inject_pending(&mut h, "127.0.0.1 disk-a.local", "127.0.0.1 last-write.local");
        push_frames(&mut h, 1.0, 20);
        // 点击覆盖重写（真实成功链），退场 anim_start = 2.0
        h.get_by_role_and_label(egui::Role::Button, "覆盖重写").click();
        h.input_mut().time = Some(2.0);
        h.step();
        assert!(h.state().conflict_in_flight, "点击帧置 in_flight");
        // 退场窗口内等 state 层收敛清 pending（2026-12-05 根治墙钟竞态假红，
        // 同 delete_primary 退场循环：yield_now 非阻塞让步等不到 blocking 线程
        // 池冷启动完成唤醒（3-12ms），钉帧预算 1ms 内跑完必然扑空——条件轮询
        // + 每帧真 sleep 1ms；egui time 钉 min(i,8)/60 保持退场窗口内，收敛
        // 等待不越窗语义不变，200 次上限仅防死锁）
        let mut cleared = false;
        for i in 1..=200usize {
            tokio::task::yield_now().await;
            tokio::time::sleep(std::time::Duration::from_millis(1)).await;
            h.input_mut().time = Some(2.0 + (i as f64 / 60.0).min(8.0 / 60.0));
            h.step();
            if h.state().app.read_state().pending_conflict.is_none() {
                cleared = true;
                break;
            }
        }
        assert!(cleared, "真实 apply 管线应收敛清 pending（条件轮询）");
        assert!(
            h.state().conflict_saw_pending_none,
            "观察到 pending=None 的帧应置 saw 见证（r5-I-r5-2）"
        );
        // 退场窗口内注入逐字相同 pending（外部工具周期性重断言同值威胁模型）
        h.state_mut().app.write_state().pending_conflict = Some(ConflictInfo {
            disk_block: Some(marked_block("127.0.0.1 disk-a.local")),
            expected_block: Some(marked_block("127.0.0.1 last-write.local")),
        });
        // 中间帧（t=2.15 < 2.167）：② 代际检查经 saw 臂判新代 → in_flight 复位
        h.input_mut().time = Some(2.0 + 9.0 / 60.0);
        h.step();
        assert!(
            !h.state().conflict_in_flight,
            "② 代际检查（saw 臂）应复位 in_flight——身份退回内容相等时此断言红"
        );
        // 写回帧 → 门关 → 析取门第二支（in_flight=false）自动重开
        push_frames(&mut h, 2.5, 1);
        assert!(!h.state().conflict_modal_open, "写回帧门关");
        push_frames(&mut h, 2.6, 20);
        assert!(
            h.state().conflict_modal_open,
            "同值再检出应写回后自动重开（新检测事件身份）"
        );
    }

    /// A4 门开代际检查活视图用例（r6-M-r6-6）：门开（无动作，in_flight=false）
    /// 期间注入异值 pending → content 当帧换新 + in_flight/error 保持复位 +
    /// 模态保持开不闪（② 与 ① 共用同一检查函数——本用例钉 ② 路径）。
    #[tokio::test]
    async fn t_content_dialog_conflict_live_view_generation() {
        let _g = testutil::io_lock();
        let _r = testutil::render_lock();
        testutil::test_root();
        testutil::write_hosts("127.0.0.1 localhost\n");
        let mut h = app_harness(
            vec![local_entry("a1", "开发环境", "127.0.0.1 dev.local", true)],
            ThemePref::Dark,
        );
        guard_no_apply(&mut h);
        inject_pending(&mut h, "127.0.0.1 disk-a.local", "127.0.0.1 last-write.local");
        push_frames(&mut h, 1.0, 20);
        assert!(
            h.query_by_label_contains("disk-a.local").is_some(),
            "前置：门开内容应显示旧冲突"
        );
        // 门开期间注入异值 pending（活视图语义——现状每帧 clone pending 被替换
        // 即跟随，cache 冻结旧预览 = 行为回退）
        inject_pending(&mut h, "127.0.0.1 disk-live.local", "127.0.0.1 last-write.local");
        h.input_mut().time = Some(2.0);
        h.step();
        {
            let st = h.state();
            assert!(st.conflict_modal_open, "活视图：门保持开不闪");
            assert!(
                !st.conflict_in_flight && st.conflict_action_error.is_none(),
                "② 代际复位后 in_flight/error 保持复位态"
            );
            let cache = st
                .conflict_info_cache
                .as_ref()
                .expect("② 代际检查应刷 cache");
            assert!(
                cache
                    .disk_block
                    .as_deref()
                    .is_some_and(|s| s.contains("disk-live.local")),
                "② 代际检查应刷 cache（内容当帧跟随新冲突）"
            );
        }
        assert!(
            h.query_by_label_contains("disk-live.local").is_some(),
            "content 当帧换新（活视图）"
        );
        assert!(
            h.query_by_label_contains("disk-a.local").is_none(),
            "旧内容不再渲染"
        );
    }

    /// A5 单实例守卫正向 + 反向 + hold 两处：删除确认/导入错误开着 + pending →
    /// 冲突模态不渲染（守卫），关（退场写回收敛）后补弹；import_error poll 在
    /// 冲突模态开着时 hold 不消费；冲突模态开着 + import_parse 完成 → 预览
    /// 不渲染（抑制门），关后补弹；parse hold——预览退场窗口内第二次 parse
    /// 完成不材料化，写回收敛清后补显。
    #[tokio::test]
    async fn t_content_dialog_single_instance_guards_and_holds() {
        let _g = testutil::io_lock();
        let _r = testutil::render_lock();
        testutil::test_root();
        testutil::write_hosts("127.0.0.1 localhost\n");
        let mut h = app_harness(
            vec![local_entry("a1", "开发环境", "127.0.0.1 dev.local", true)],
            ThemePref::Dark,
        );
        // ① 守卫：删除确认开着 + pending 注入 → 冲突模态不渲染
        inject_delete_confirm(&mut h, "a1");
        inject_pending(&mut h, "127.0.0.1 disk-g.local", "127.0.0.1 last-write.local");
        push_frames(&mut h, 1.0, 20);
        assert!(
            h.query_by_role_and_label(egui::Role::Dialog, "删除条目").is_some(),
            "前置：删除确认应打开"
        );
        assert!(
            !h.state().conflict_modal_open,
            "守卫：删除确认开着冲突模态不渲染"
        );
        // 删除确认退场写回收敛 → 冲突模态补弹
        h.get_by_role_and_label(egui::Role::Button, "取消").click();
        push_frames(&mut h, 2.5, 20);
        assert!(h.state().delete_confirm.is_none(), "删除确认退场写回收敛");
        push_frames(&mut h, 3.0, 3);
        assert!(
            h.state().conflict_modal_open,
            "兄弟全关后冲突模态应补弹（每帧重试）"
        );
        // ② 冲突模态开着 → import_error poll hold 不消费（槽位保留）
        *h.state().import_error.lock().expect("import_error") =
            Some("槽位错误".to_string());
        push_frames(&mut h, 3.5, 2);
        assert!(
            h.state().import_error.lock().expect("import_error").is_some(),
            "hold：冲突模态开着时 import_error 槽位不被 take"
        );
        assert!(
            h.state().import_error_ui.is_none(),
            "hold：错误弹窗不置入"
        );
        // ③ 冲突模态关闭（dismissed 路由 → 退场写回）→ hold 释放 → 置入
        h.get_by_role_and_label(egui::Role::Button, "暂不处理").click();
        h.input_mut().time = Some(4.0);
        h.step();
        push_frames(&mut h, 4.5, 20);
        assert!(!h.state().conflict_modal_open, "冲突模态退场写回收敛");
        push_frames(&mut h, 5.0, 2);
        {
            let st = h.state();
            let w = st.import_error_ui.as_ref().expect("hold 放行后应置入错误弹窗");
            assert_eq!(w.text, "槽位错误");
            assert!(w.open, "置入 open=true");
        }
        // ④ 守卫：导入错误开着 + pending 变体 → 冲突模态不渲染
        inject_pending(&mut h, "127.0.0.1 disk-h.local", "127.0.0.1 last-write.local");
        h.state_mut().app.write_state().conflict_dismissed = false; // 直置等效「处理冲突」
        push_frames(&mut h, 6.0, 3);
        assert!(
            !h.state().conflict_modal_open,
            "守卫：导入错误开着冲突模态不渲染"
        );
        // 导入错误关闭（确定 click → 退场写回）→ 冲突模态补弹
        h.get_by_role_and_label(egui::Role::Button, "确定").click();
        push_frames(&mut h, 7.5, 20);
        assert!(h.state().import_error_ui.is_none(), "导入错误退场写回收敛");
        push_frames(&mut h, 8.0, 3);
        assert!(
            h.state().conflict_modal_open,
            "导入错误关闭后冲突模态补弹"
        );
        // ⑤ 反向抑制：冲突模态开着 + import_parse 完成 → 预览不渲染（抑制门）
        *IMPORT_PENDING.lock().expect("import_pending") = Some((
            "127.0.0.41 first-import.local\n".to_string(),
            "导入文件".to_string(),
        ));
        push_frames(&mut h, 8.5, 2); // logic poll 材料化 import_preview；抑制门不渲染
        assert!(
            h.state().import_preview.is_some(),
            "抑制门不拦材料化：import_preview 已置位"
        );
        assert!(
            h.query_by_role_and_label(egui::Role::Dialog, "确认导入").is_none(),
            "抑制门：冲突模态开着预览不渲染"
        );
        // ⑥ 冲突模态关后 → 预览补弹
        h.get_by_role_and_label(egui::Role::Button, "暂不处理").click();
        h.input_mut().time = Some(9.0);
        h.step();
        push_frames(&mut h, 9.5, 20);
        push_frames(&mut h, 10.0, 3);
        assert!(
            h.query_by_role_and_label(egui::Role::Dialog, "确认导入").is_some(),
            "冲突模态关后预览应补弹"
        );
        // ⑦ parse hold：预览退场窗口内第二次 parse 完成 → 不材料化不覆盖
        h.get_by_role_and_label(egui::Role::Button, "确认导入").click();
        h.input_mut().time = Some(11.0);
        h.step();
        *IMPORT_PENDING.lock().expect("import_pending") = Some((
            "127.0.0.42 second-import.local\n".to_string(),
            "导入文件二".to_string(),
        ));
        // 退场窗口内钉帧：poll_import_parse 被 hold 拦（wrapper 保持第一个）
        h.input_mut().time = Some(11.0 + 1.0 / 60.0);
        tokio::task::yield_now().await;
        h.step();
        h.input_mut().time = Some(11.0 + 2.0 / 60.0);
        tokio::task::yield_now().await;
        h.step();
        {
            let st = h.state();
            let w = st.import_preview.as_ref().expect("退场窗口 wrapper 应仍 Some");
            assert!(
                w.parse
                    .entries
                    .iter()
                    .all(|e| !e.content.contains("second-import.local")),
                "parse hold：第二次 parse 不应覆盖（仍第一个解析）"
            );
            assert!(
                w.parse
                    .entries
                    .iter()
                    .any(|e| e.content.contains("first-import.local")),
                "parse hold：第一个解析原样保留"
            );
        }
        // 写回收敛清 → poll 放行 → 补显第二个（写回帧先单钉——写回后下帧
        // poll 即材料化第二个，同循环内断 none 会撞上补显）
        push_frames(&mut h, 11.5, 1);
        assert!(h.state().import_preview.is_none(), "写回收敛帧清预览");
        push_frames(&mut h, 12.0, 2);
        {
            let st = h.state();
            let w = st.import_preview.as_ref().expect("hold 放行后应补显第二个解析");
            assert!(
                w.parse
                    .entries
                    .iter()
                    .any(|e| e.content.contains("second-import.local")),
                "补显的应是第二个解析"
            );
        }
        // ⑧ 守卫：导入预览开着 + pending 注入 → 冲突模态不渲染（A5 预览开态
        // 守卫支，10-ui §4——③彼时 dismissed=true 走的是 dismissed 阻断，
        // 本支直置 dismissed=false 钉兄弟守卫本体）
        inject_pending(&mut h, "127.0.0.1 disk-i.local", "127.0.0.1 last-write.local");
        h.state_mut().app.write_state().conflict_dismissed = false;
        push_frames(&mut h, 13.0, 3);
        assert!(
            !h.state().conflict_modal_open,
            "守卫：导入预览开着冲突模态不渲染"
        );
    }

    /// A6 D9 铁律回归双用例：(a) 从未路由程序关闭——门开后 pending 被 state
    /// 层清空且无路由 → 调库 open=false 当帧收敛、stamp 清（后续弹窗正常开）；
    /// (b) 路由后外部清 pending——Closing 窗口内门未清未收敛无转换，跨 167ms
    /// 写回帧才清门 + cache 不清（代际见证）+ 后续删除确认正常开。
    #[tokio::test]
    async fn t_content_dialog_d9_program_close_vs_routed_close() {
        let _g = testutil::io_lock();
        let _r = testutil::render_lock();
        testutil::test_root();
        testutil::write_hosts("127.0.0.1 localhost\n");
        let mut h = app_harness(
            vec![local_entry("a1", "开发环境", "127.0.0.1 dev.local", true)],
            ThemePref::Dark,
        );
        guard_no_apply(&mut h);
        // (a) 从未路由程序关闭
        inject_pending(&mut h, "127.0.0.1 disk-a.local", "127.0.0.1 last-write.local");
        push_frames(&mut h, 1.0, 20);
        assert!(h.state().conflict_modal_open, "前置：门开");
        h.state_mut().app.write_state().pending_conflict = None;
        push_frames(&mut h, 2.0, 1);
        assert!(
            !h.state().conflict_modal_open,
            "(a) 程序关闭（!routed && pending-None）应当帧收敛清门"
        );
        assert!(
            h.query_by_role_and_label(egui::Role::Dialog, "系统 hosts 区块被外部修改")
                .is_none(),
            "(a) 模态立即消失（无退场动画，现状 pending-None 即消失语义）"
        );
        // stamp 已清：后续删除确认正常开
        inject_delete_confirm(&mut h, "a1");
        push_frames(&mut h, 3.0, 20);
        assert!(
            h.query_by_role_and_label(egui::Role::Dialog, "删除条目").is_some(),
            "(a) 程序关闭收敛后 stamp 清（后续弹窗正常开）"
        );
        // 关掉删除确认恢复干净态
        h.get_by_role_and_label(egui::Role::Button, "取消").click();
        push_frames(&mut h, 4.5, 20);
        assert!(h.state().delete_confirm.is_none());
        // (b) 路由后外部清 pending
        inject_pending(&mut h, "127.0.0.1 disk-b.local", "127.0.0.1 last-write.local");
        push_frames(&mut h, 5.0, 20);
        h.get_by_role_and_label(egui::Role::Button, "暂不处理").click();
        h.input_mut().time = Some(6.0);
        h.step();
        assert!(h.state().conflict_routed, "(b) 点击帧路由置位");
        // Closing 窗口内 state 层清 pending（生产真实外部事件 = 成功收敛）
        h.state_mut().app.write_state().pending_conflict = None;
        // 钉帧 < 167ms：门未清、未收敛、无转换
        h.input_mut().time = Some(6.0 + 5.0 / 60.0);
        h.step();
        assert!(
            h.state().conflict_modal_open,
            "(b) Closing 窗口内门不清（稳定期 None + pending 已清 ≠ 收敛信号）"
        );
        // 跨 167ms → 写回帧
        push_frames(&mut h, 6.5, 20);
        assert!(!h.state().conflict_modal_open, "(b) 写回帧门清");
        assert!(
            h.state().conflict_info_cache.is_some(),
            "(b) cache 不清（留作代际见证，下次门开帧刷新，r4-C-r4-1）"
        );
        // stamp 已清：后续删除确认正常开
        inject_delete_confirm(&mut h, "a1");
        push_frames(&mut h, 7.5, 20);
        assert!(
            h.query_by_role_and_label(egui::Role::Dialog, "删除条目").is_some(),
            "(b) 写回收敛后 stamp 清（后续弹窗正常开）"
        );
    }

    // ---- B2 快照 3 张（10-ui §5：状态注入 + 动画钉 time 照库 push_frames）----

    /// 删除确认对话框（dark，Open 稳定帧）
    #[tokio::test]
    async fn t_snapshot_app_delete_confirm_dark() {
        let _g = testutil::io_lock();
        let _r = testutil::render_lock();
        testutil::test_root();
        testutil::write_hosts("127.0.0.1 localhost\n");
        let mut h = app_harness(
            vec![local_entry("a1", "开发环境", "127.0.0.1 dev.local", true)],
            ThemePref::Dark,
        );
        inject_delete_confirm(&mut h, "a1");
        push_frames(&mut h, 1.0, 20); // 入场全长钉帧走完（动效相位确定）
        h.snapshot("app-delete-confirm-dark");
    }

    /// 导入错误对话框（dark，Open 稳定帧）
    #[tokio::test]
    async fn t_snapshot_app_import_error_dark() {
        let _g = testutil::io_lock();
        let _r = testutil::render_lock();
        testutil::test_root();
        testutil::write_hosts("127.0.0.1 localhost\n");
        let mut h = app_harness(
            vec![local_entry("a1", "开发环境", "127.0.0.1 dev.local", true)],
            ThemePref::Dark,
        );
        guard_no_apply(&mut h);
        h.state_mut().import_error_ui = Some(ImportErrorUi {
            text: "文件超过 10 MB 上限，无法导入".to_string(),
            open: true,
        });
        push_frames(&mut h, 1.0, 20);
        h.snapshot("app-import-error-dark");
    }

    /// 导入预览对话框（dark，Open 稳定帧）
    #[tokio::test]
    async fn t_snapshot_app_import_preview_dark() {
        let _g = testutil::io_lock();
        let _r = testutil::render_lock();
        testutil::test_root();
        testutil::write_hosts("127.0.0.1 localhost\n");
        let mut h = app_harness(
            vec![local_entry("a1", "开发环境", "127.0.0.1 dev.local", true)],
            ThemePref::Dark,
        );
        guard_no_apply(&mut h);
        h.state_mut().import_preview = Some(ImportPreviewUi {
            parse: crate::store::ImportParse {
                entries: vec![
                    local_entry("i1", "开发环境", "127.0.0.1 dev.local", true),
                    local_entry("i2", "GitHub 加速", "140.82.121.4 github.local", true),
                ],
                invalid_count: 1,
                warnings: vec!["2 条与现有条目同名，已重新生成唯一标题".to_string()],
            },
            open: true,
        });
        push_frames(&mut h, 1.0, 20);
        h.snapshot("app-import-preview-dark");
    }

    // ---- 工具行主次 + 断言补齐（change 2026-11-23-ui-quick-wins，40-A4 六项）----
    // 工具行换库件载体（新增 = filled_button accent 实底主钮；导入/导出 = 库
    // standard_button）后的行为回归网为本批新写（r1 I4：换载体前全仓无工具行
    // 断言）。三钮 a11y label = icon_label 原始文本（图标码位 + 空格 + 文字；
    // 库件 widget_info 自设 label 取着色前纯文本）→ By role + label_contains
    // 组合通道匹配（r1 M3）。导入 = rfd 系统 native 对话框 headless 不可测——
    // 读码核对 + 人验收承载（40-C4 分账），此处无对应断言属有意留空

    /// A4-① 三钮 Role::Button 可查，label 含图标码位前缀；get_ 通道零/多命中
    /// panic 响亮兜底（role 通道唯一先例同口径）
    #[tokio::test]
    async fn t_toolrow_three_buttons_role_button() {
        let _g = testutil::io_lock();
        let _r = testutil::render_lock();
        testutil::test_root();
        testutil::write_hosts("127.0.0.1 localhost\n");
        let mut h = app_harness(
            vec![local_entry("a1", "开发环境", "127.0.0.1 dev.local", true)],
            ThemePref::Dark,
        );
        guard_no_apply(&mut h);
        h.step();
        for (glyph, name) in [
            (icon::ADD, "新增"),
            (icon::IMPORT, "导入"),
            (icon::DOWNLOAD, "导出"),
        ] {
            let label_contains = format!("{glyph} {name}");
            h.get(
                egui_kittest::kittest::By::new()
                    .role(egui::Role::Button)
                    .label_contains(label_contains.as_str()),
            );
        }
    }

    /// A4-② 点「新增」→ 编辑弹窗开（新建模式：edit_id=None）
    #[tokio::test]
    async fn t_toolrow_add_opens_edit_dialog() {
        let _g = testutil::io_lock();
        let _r = testutil::render_lock();
        testutil::test_root();
        testutil::write_hosts("127.0.0.1 localhost\n");
        let mut h = app_harness(
            vec![local_entry("a1", "开发环境", "127.0.0.1 dev.local", true)],
            ThemePref::Dark,
        );
        guard_no_apply(&mut h);
        h.step();
        let add_label = format!("{} 新增", icon::ADD);
        h.get(
            egui_kittest::kittest::By::new()
                .role(egui::Role::Button)
                .label_contains(add_label.as_str()),
        )
        .click();
        h.run();
        let st = h.state();
        let dlg = st
            .edit_dialog
            .as_ref()
            .expect("点「新增」应开编辑弹窗");
        assert!(dlg.edit_id.is_none(), "工具行新增 = 新建模式（edit_id=None）");
    }

    /// A4-③ 空条目点「导出」→ 空态守卫：浮层不开 + 状态栏报错（ErrorSink 10s
    /// 新鲜期窗口内断言，测试同步执行恒新鲜）
    #[tokio::test]
    async fn t_toolrow_export_empty_guard() {
        let _g = testutil::io_lock();
        let _r = testutil::render_lock();
        testutil::test_root();
        testutil::write_hosts("127.0.0.1 localhost\n");
        let mut h = app_harness(vec![], ThemePref::Dark);
        guard_no_apply(&mut h);
        h.step();
        let export_label = format!("{} 导出", icon::DOWNLOAD);
        h.get(
            egui_kittest::kittest::By::new()
                .role(egui::Role::Button)
                .label_contains(export_label.as_str()),
        )
        .click();
        h.run();
        let st = h.state();
        assert!(!st.show_export, "空态守卫：0 条目导出浮层不得开");
        assert_eq!(
            st.last_error.fresh().as_deref(),
            Some("没有条目可导出"),
            "空态守卫：状态栏应报错「没有条目可导出」"
        );
    }

    /// A4-④⑤ 有条目「导出」hover → tooltip 文案出现；click → 浮层开 + anchor
    /// （按钮左下角）。tooltip 首显延迟 0.8s（install_styles 钉 tooltip_delay，
    /// 库 tooltip 悬停分支吃 delay；kittest input.time=None 走系统时钟）——
    /// hover 后真实时间步进推帧（6 × 200ms > 0.8s）过 delay 再查文案。弹层
    /// 内容节点以值具名（库 tooltip a11y 坑注：Role::Label 语义 value 即名字）
    /// ——label/value 双通道 predicate 并集精确钉该文案，非模糊放宽
    #[tokio::test]
    async fn t_toolrow_export_flyout_and_tooltip() {
        let _g = testutil::io_lock();
        let _r = testutil::render_lock();
        testutil::test_root();
        testutil::write_hosts("127.0.0.1 localhost\n");
        let mut h = app_harness(
            vec![local_entry("a1", "开发环境", "127.0.0.1 dev.local", true)],
            ThemePref::Dark,
        );
        guard_no_apply(&mut h);
        h.step();
        let export_label = format!("{} 导出", icon::DOWNLOAD);
        // ⑤ hover → tooltip 文案（有条目分支）
        h.get(
            egui_kittest::kittest::By::new()
                .role(egui::Role::Button)
                .label_contains(export_label.as_str()),
        )
        .hover();
        for _ in 0..6 {
            h.step();
            std::thread::sleep(std::time::Duration::from_millis(200));
        }
        const EXPORT_TIP: &str = "导出归档 JSON 或合并全文";
        assert!(
            h.query(egui_kittest::kittest::By::new().predicate(|n| {
                n.label().as_deref() == Some(EXPORT_TIP) || n.value().as_deref() == Some(EXPORT_TIP)
            }))
            .is_some(),
            "「导出」hover 应出现 tooltip 文案「{EXPORT_TIP}」（有条目分支）"
        );
        // ④ click → 浮层开 + anchor
        h.get(
            egui_kittest::kittest::By::new()
                .role(egui::Role::Button)
                .label_contains(export_label.as_str()),
        )
        .click();
        h.run();
        let st = h.state();
        assert!(st.show_export, "有条目点「导出」浮层应开");
        assert!(
            st.export_anchor.is_some(),
            "导出浮层 anchor = 按钮左下角（R3 视觉审计 P1 行为保持）"
        );
    }

    /// A4-⑥ 过滤框持焦按 Escape → 清空。聚焦走单行 TextInput role 通道全窗
    /// 唯一先例（多行编辑器是 MultilineTextInput 不混入）；授焦滞后一帧 run
    /// 双帧 + is_focused 防空转守卫（filter_clear 先例同口径）；filter="zzz-no-match"
    /// 零命中钉子 + 选中非首项（先例同款，防「清除≠清空」假绿）
    #[tokio::test]
    async fn t_toolrow_filter_escape_clears() {
        let _g = testutil::io_lock();
        let _r = testutil::render_lock();
        testutil::test_root();
        testutil::write_hosts("127.0.0.1 localhost\n");
        let mut h = app_harness(
            vec![
                local_entry("a1", "开发环境", "127.0.0.1 dev.local", true),
                local_entry("a2", "测试环境", "127.0.0.2 test.local", false),
            ],
            ThemePref::Dark,
        );
        guard_no_apply(&mut h);
        {
            let st = h.state_mut();
            st.filter = "zzz-no-match".to_string();
            st.selected_id = Some("a2".to_string());
        }
        h.step();
        h.step();
        h.get_by_role(egui::Role::TextInput).click();
        h.run();
        h.run(); // 授焦滞后一帧（库内建机制）
        assert!(
            h.get_by_role(egui::Role::TextInput).is_focused(),
            "前置：过滤框应持焦"
        );
        h.key_press(egui::Key::Escape);
        h.run();
        assert_eq!(h.state().filter, "", "过滤框持焦按 Escape 应清空");
    }

    // ---- 空态判据树 + {echo} 单行化（40-A3；§6.3 第一档断言先行——纯函数
    // ---- 单测先红后绿，渲染分支与快照随后改写）

    /// 判据树四分支全量（含分支①对分支④的短路优先回归钉：total==0 +
    /// 过滤词非空 → NoEntries——过滤词在场不得把「还没有条目」误报成
    /// 「无匹配」）
    #[test]
    fn t_list_empty_state_decision_tree() {
        use ListEmptyState::{Count, NoEntries, NoMatch, None as NoFilter};
        // 分支④：过滤词（trim 后）空 → 逐行渲染无空态
        assert_eq!(list_empty_state(3, 3, ""), NoFilter);
        assert_eq!(list_empty_state(3, 3, "   "), NoFilter, "空白过滤词 = 空");
        // 分支③：过滤词非空有命中 → 计数行
        assert_eq!(list_empty_state(5, 2, "dev"), Count);
        // 分支②：过滤词非空零命中 → 两行空态
        assert_eq!(list_empty_state(5, 0, "dev"), NoMatch);
        // 分支①：无条目（不论过滤词）
        assert_eq!(list_empty_state(0, 0, ""), NoEntries);
        // 分支①短路优先（r3 I3 回归钉）：total==0 + 过滤词非空 → 仍是 NoEntries
        assert_eq!(list_empty_state(0, 0, "dev"), NoEntries);
    }

    /// {echo} 单行化三步规则一一对应（10-ui §3）：trim / 换行折叠为空格 /
    /// 超 20 字符截断加 …（引号不做处理——规则未定义的行为不设断言，r4 M4）
    #[test]
    fn t_filter_echo_single_line() {
        // trim
        assert_eq!(filter_echo("  dev  "), "dev");
        // 换行折叠为空格（含 \r\n 与连续换行）
        assert_eq!(filter_echo("dev\nlocal"), "dev local");
        assert_eq!(filter_echo("dev\r\nlocal"), "dev local");
        assert_eq!(filter_echo("dev\n\nlocal"), "dev local", "连续换行折叠为单空格");
        // 先 trim 再折叠（首尾空白连换行一并去）
        assert_eq!(filter_echo(" dev\nlocal\n"), "dev local");
        // 恰好 20 字符不截断
        assert_eq!(filter_echo("abcdefghij1234567890"), "abcdefghij1234567890");
        // 超 20 字符截断加 …（中文字符逐字计数）
        assert_eq!(filter_echo("abcdefghij12345678901"), "abcdefghij1234567890…");
        assert_eq!(
            filter_echo("一二三四五六七八九十一二三四五六七八九十一"),
            "一二三四五六七八九十一二三四五六七八九十…",
            "中文按字符计数截断"
        );
    }

    // ---- 空态快照两张（10-ui §3；r4 M5 注入态显式留痕）----

    /// 分支②快照（total>0 + 过滤词无命中）：主行「没有匹配「{echo}」的条目」
    /// + Small 次行「清空过滤框查看全部 1 条」两行结构（文案逐字归读图 B4 核）
    #[tokio::test]
    async fn t_snapshot_app_filter_empty_dark() {
        let _g = testutil::io_lock();
        let _r = testutil::render_lock();
        testutil::test_root();
        testutil::write_hosts("127.0.0.1 localhost\n");
        let mut h = app_harness(
            vec![local_entry("a1", "开发环境", "127.0.0.1 dev.local", true)],
            ThemePref::Dark,
        );
        guard_no_apply(&mut h);
        // 注入：过滤词无命中（zzz-no-match 钉子词——不与夹具内容自相命中）
        h.state_mut().filter = "zzz-no-match".to_string();
        h.step();
        h.snapshot("app-filter-empty-dark");
    }

    /// 分支①短路优先快照（r4 M5：entries 空 + 过滤词非空——「还没有条目」
    /// 单行引导，不因过滤词在场误报「无匹配」）
    #[tokio::test]
    async fn t_snapshot_app_entries_empty_dark() {
        let _g = testutil::io_lock();
        let _r = testutil::render_lock();
        testutil::test_root();
        testutil::write_hosts("127.0.0.1 localhost\n");
        let mut h = app_harness(vec![], ThemePref::Dark);
        guard_no_apply(&mut h);
        // 注入：entries 空 + 过滤词非空（钉分支①对分支②的短路优先）
        h.state_mut().filter = "zzz-no-match".to_string();
        h.step();
        h.snapshot("app-entries-empty-dark");
    }

    // ---- multiline_text_edit 换库（change 2026-11-19-fluent2-multiline-text-edit）
    // ----
    // 交互断言 A1/A2/A4（40-acceptance §A，接线类随行断言——change→base→800ms
    // 防抖→pending_flush 语义链零变化的回归钉）。守卫注入双份（家规）：
    // startup_apply_done=true 跳过首帧启动 apply + flush_dns_after_apply=false。
    // A3 行号列零残留：代码级 grep（无 code_editor / 行号 Frame / 旧 text_id）
    // + 重生成快照画面双证，下方 A1 再带行号 Label 形负证兜底
    // （原行号列 = Frame 内 Label，首行文本「  1」——退行即证）。
    //
    // 帧时序家规（本组断言特有，实现批实证沉淀）：编辑事件帧内 changed→base→
    // pending_flush 同步完成，断言紧跟该帧（step 单帧）。输入后的下一帧会命中
    // 草稿外部变更跟随块（ui.rs draw_local_editor 头部）——editor-draft-follow-bug
    // 批修复前该块按 text==base 判定会回置编辑态草稿（多帧 settle 卷进断言面，
    // 故旧例一律 step 单帧）；修复后跟随只对未编辑草稿生效（edited 三分语义），
    // 本组输入帧使 edited=true，run() settle 不再回置——step 单帧纪律保留
    //（事件帧断言口径），follow-bug 批的 A1-A6 则有意 run() 多帧命中跟随/收敛帧。
    // A2/A4 焦点类断言照常 run()。

    /// A1 编辑链路 + A3 负证：label 寻址 + accesskit Focus action 聚焦（A1 设计
    /// 双通道之二；封顶态框内实际 TextEdit 只占顶部内容自然高——kittest click 打
    /// 框中心会落在 ScrollArea 空白错过控件，Focus action 与几何无关）→ End 键
    /// 光标移行尾 → 输入「X」→ changed → draft.text 更新 + base == 输入值
    /// （输入即更新 base 语义钉）+ pending_flush 置位（800ms 防抖链起点）
    /// + edit_status = Pending——全部断言事件帧内成立（组头帧时序家规）
    #[tokio::test]
    async fn t_multiline_edit_chain_base_and_flush() {
        let _g = testutil::io_lock();
        let _r = testutil::render_lock();
        testutil::test_root();
        testutil::write_hosts("127.0.0.1 localhost\n");
        let mut h = app_harness(
            vec![local_entry("a1", "开发环境", "127.0.0.1 dev.local", true)],
            ThemePref::Dark,
        );
        guard_no_apply(&mut h);
        h.step();
        // A3 负证：行号列 Label（首行「  1」）零残留
        assert!(
            h.query(
                egui_kittest::kittest::By::new()
                    .role(egui::Role::Label)
                    .label("  1")
            )
            .is_none(),
            "A3：编辑区不应再有行号列 Label"
        );
        // 聚焦编辑器：accesskit Focus action（组头帧时序家规同源：click 通道
        // 几何陷阱），授焦滞后一帧（库内建机制）→ run 双帧
        h.get_by_role_and_label(egui::Role::MultilineTextInput, "条目正文")
            .focus();
        h.run();
        h.run();
        assert!(
            h.get_by_role_and_label(egui::Role::MultilineTextInput, "条目正文")
                .is_focused(),
            "A1 前置：编辑器应持焦点"
        );
        // 输入：End 移光标到行尾（Wrap 下单行文本行尾 = 文本尾，确定性追加），
        // 再输入「X」→ 单帧（step）断言事件帧
        h.key_press(egui::Key::End);
        h.run();
        h.get_by_role_and_label(egui::Role::MultilineTextInput, "条目正文")
            .type_text("X");
        h.step();
        let st = h.state();
        let draft = st.drafts.get("a1").expect("A1 前置：草稿应在场");
        assert_eq!(draft.text, "127.0.0.1 dev.localX", "A1：输入应进草稿正文");
        assert_eq!(
            draft.base, draft.text,
            "A1：changed 即更新 base（输入以当前输入为准）"
        );
        assert!(
            st.pending_flush.contains_key("a1"),
            "A1：changed 应置位 pending_flush（800ms 防抖链起点）"
        );
        assert!(
            matches!(
                st.edit_status.lock().expect("edit_status").get("a1"),
                Some(EditStatus::Pending)
            ),
            "A1：编辑状态徽章应转 Pending"
        );
    }

    /// A2 可访问名：MultilineTextInput + label「条目正文」可寻址且全窗唯一
    /// （消费侧覆盖显式传 MultilineTextInput——传 TextInput 会把库内建 role 打回，
    /// r1-I-r1-1；单行 TextInput role 通道不混入，过滤框断言先例同口径）
    #[tokio::test]
    async fn t_multiline_editor_a11y_addressable() {
        let _g = testutil::io_lock();
        let _r = testutil::render_lock();
        testutil::test_root();
        testutil::write_hosts("127.0.0.1 localhost\n");
        let mut h = app_harness(
            vec![local_entry("a1", "开发环境", "127.0.0.1 dev.local", true)],
            ThemePref::Dark,
        );
        h.step();
        // get_ 通道零/多命中均 panic 响亮兜底（role 通道唯一先例）——命中即证
        // role=MultilineTextInput + label=「条目正文」同节点双达
        h.get_by_role_and_label(egui::Role::MultilineTextInput, "条目正文");
        // 负证：同 label 不得再挂旧 Role::TextInput（覆盖打回 role 即红）
        assert!(
            h.query(
                egui_kittest::kittest::By::new()
                    .role(egui::Role::TextInput)
                    .predicate(|n| n.label().as_deref() == Some("条目正文")),
            )
            .is_none(),
            "A2：「条目正文」不得以 TextInput role 重复在场（role 未被打回）"
        );
    }

    /// A4(a) 跨条目隔离（r1-C-r1-3 数据破坏通路回归钉）：A 输入 → 切 B → B 聚焦
    /// 独立 + Ctrl+Z 无 A 的 undo 历史（不把 A 内容写进 B）+ A 草稿不受切换影响。
    /// 判别力：若 id 共享（缺陷态），B 编辑器会加载 A 的 TextEditState——A 撤销
    /// 栈存有 A 正文（≠B 正文）→ has_undo 成立 → Ctrl+Z 把 A 内容写进 B 缓冲并
    /// 触发 changed 链（pending_flush a2 置位）；per-entry scope_id 下 B 撤销栈
    /// 仅含 B 自身首帧状态（back==当前）→ Ctrl+Z 空操作
    #[tokio::test]
    async fn t_multiline_editor_per_entry_isolation() {
        let _g = testutil::io_lock();
        let _r = testutil::render_lock();
        testutil::test_root();
        testutil::write_hosts("127.0.0.1 localhost\n");
        let mut h = app_harness(
            vec![
                local_entry("a1", "开发环境", "127.0.0.1 dev.local", true),
                local_entry("a2", "测试环境", "127.0.0.2 test.local", false),
            ],
            ThemePref::Dark,
        );
        guard_no_apply(&mut h);
        h.step();
        // A 条目输入「X」（Focus action 聚焦，几何陷阱见组头；输入后 run settle
        // ——撤销栈留有 A 正文残迹（缺陷态下即串文载荷）；editor-draft-follow-bug
        // 批修复后编辑态草稿不再被跟随块回置，输入幸存）
        h.get_by_role_and_label(egui::Role::MultilineTextInput, "条目正文")
            .focus();
        h.run();
        h.run();
        h.key_press(egui::Key::End);
        h.run();
        h.get_by_role_and_label(egui::Role::MultilineTextInput, "条目正文")
            .type_text("X");
        h.run();
        let st = h.state();
        assert_eq!(
            st.drafts.get("a1").map(|d| d.text.as_str()),
            Some("127.0.0.1 dev.localX"),
            "A4(a) 前置：A 输入幸存（编辑态不回置，editor-draft-follow-bug 新语义）"
        );
        assert!(
            st.pending_flush.contains_key("a1"),
            "A4(a) 前置：输入帧 changed 已置位 pending"
        );
        // 清 stale pending，让「Ctrl+Z 不触发 changed 链」可观测
        h.state_mut().pending_flush.clear();
        // 切 B 条目（状态注入 selected_id，t_text_edit_filter_clear_button 先例）
        h.state_mut().selected_id = Some("a2".to_string());
        h.step();
        // B 编辑器聚焦独立：切条目后焦点不残留，Focus action 可独立聚焦
        assert!(
            !h.get_by_role_and_label(egui::Role::MultilineTextInput, "条目正文")
                .is_focused(),
            "A4(a)：切条目后编辑器不应残留焦点"
        );
        h.get_by_role_and_label(egui::Role::MultilineTextInput, "条目正文")
            .focus();
        h.run();
        h.run();
        assert!(
            h.get_by_role_and_label(egui::Role::MultilineTextInput, "条目正文")
                .is_focused(),
            "A4(a) 前置：B 编辑器应可独立聚焦"
        );
        // B 无 A 的 undo 历史：Ctrl+Z 不串文（step 单帧断言，组头帧时序家规）
        h.key_combination_modifiers(egui::Modifiers::COMMAND, &[egui::Key::Z]);
        h.step();
        let st = h.state();
        assert_eq!(
            st.drafts.get("a2").map(|d| d.text.as_str()),
            Some("127.0.0.2 test.local"),
            "A4(a)：Ctrl+Z 不应把 A 内容写进 B（per-entry undoer 隔离）"
        );
        assert!(
            !st.pending_flush.contains_key("a2"),
            "A4(a)：空 undo 历史上的 Ctrl+Z 不应触发 changed 链"
        );
        assert_eq!(
            st.drafts.get("a1").map(|d| d.text.as_str()),
            Some("127.0.0.1 dev.localX"),
            "A4(a)：A 条目草稿不受切换影响（含幸存输入 X）"
        );
    }

    /// A4(b) id 稳定性：验证面板出现/消失（行数变化）前后编辑器焦点保持 + 面板
    /// 在场时编辑器仍在线（输入照常进草稿）——per-entry scope_id 与兄弟控件数
    /// 解耦，否则面板增删行移位编辑器 auto-id（TextEditState 按 id 持久化：
    /// 焦点/撤销历史/滚动全丢）。撤销历史保持与焦点保持同机制同根因（egui 状态
    /// 按 id 寻址——id 不移位即同一 TextEditState），焦点面已钉 id 稳定；
    /// 撤销栈内容不可独立观测（undo 点成熟需状态稳定 1s/连续 30s；先存跟随块
    /// 每帧回置正文曾使成熟不可达——该障碍随 editor-draft-follow-bug 修复消除，
    /// 编辑态正文已稳定，成熟面是否补测属后续 change），A4(a) 的 Ctrl+Z 空操作
    /// 已承担 undoer 隔离的判别面
    #[tokio::test]
    async fn t_multiline_editor_id_stable_across_verify_panel() {
        let _g = testutil::io_lock();
        let _r = testutil::render_lock();
        testutil::test_root();
        testutil::write_hosts("127.0.0.1 localhost\n");
        let mut h = app_harness(
            vec![local_entry("a1", "开发环境", "127.0.0.1 dev.local", true)],
            ThemePref::Dark,
        );
        guard_no_apply(&mut h);
        h.step();
        // 聚焦 + 输入「X」（Focus action 聚焦，几何陷阱见组头）
        h.get_by_role_and_label(egui::Role::MultilineTextInput, "条目正文")
            .focus();
        h.run();
        h.run();
        h.get_by_role_and_label(egui::Role::MultilineTextInput, "条目正文")
            .type_text("X");
        h.step();
        assert_eq!(
            h.state().drafts.get("a1").map(|d| d.text.as_str()),
            Some("127.0.0.1 dev.localX"),
            "A4(b) 前置：输入已进草稿"
        );
        // 验证面板出现（2 行注入态，verify-panel 快照同款）：编辑器上方凭空
        // 多出卡片 → 兄弟控件数变化
        *h.state_mut().verify_result.lock().expect("verify_result") = Some(VerifyState {
            entry_id: "a1".to_string(),
            rows: vec![
                VerifyRow {
                    hostname: "dev.local".to_string(),
                    expected: vec!["127.0.0.1".to_string()],
                    verdict: crate::resolve::Verdict::Pass,
                },
                VerifyRow {
                    hostname: "stale.local".to_string(),
                    expected: vec!["127.0.0.1".to_string()],
                    verdict: crate::resolve::Verdict::Mismatch(vec!["10.9.8.7".to_string()]),
                },
            ],
            truncated_note: None,
        });
        h.step();
        assert!(
            h.get_by_role_and_label(egui::Role::MultilineTextInput, "条目正文")
                .is_focused(),
            "A4(b)：面板出现（行数变化）后编辑器焦点应保持"
        );
        // 面板在场时编辑器仍在线：输入「Y」照常进草稿（id 不移位的功能面证）
        h.get_by_role_and_label(egui::Role::MultilineTextInput, "条目正文")
            .type_text("Y");
        h.step();
        assert_eq!(
            h.state().drafts.get("a1").map(|d| d.text.as_str()),
            Some("127.0.0.1 dev.localXY"),
            "A4(b)：面板在场输入仍应进草稿（编辑器状态连续；X 幸存 + Y 追加，editor-draft-follow-bug 新语义）"
        );
        // 行数再变化（2 行 → 3 行）：焦点仍保持
        *h.state_mut().verify_result.lock().expect("verify_result") = Some(VerifyState {
            entry_id: "a1".to_string(),
            rows: vec![
                VerifyRow {
                    hostname: "dev.local".to_string(),
                    expected: vec!["127.0.0.1".to_string()],
                    verdict: crate::resolve::Verdict::Pass,
                },
                VerifyRow {
                    hostname: "stale.local".to_string(),
                    expected: vec!["127.0.0.1".to_string()],
                    verdict: crate::resolve::Verdict::Mismatch(vec!["10.9.8.7".to_string()]),
                },
                VerifyRow {
                    hostname: "empty.invalid".to_string(),
                    expected: vec!["127.0.0.1".to_string()],
                    verdict: crate::resolve::Verdict::Fail("解析失败".to_string()),
                },
            ],
            truncated_note: None,
        });
        h.step();
        assert!(
            h.get_by_role_and_label(egui::Role::MultilineTextInput, "条目正文")
                .is_focused(),
            "A4(b)：面板行数增减后编辑器焦点应保持"
        );
        // 面板消失：焦点仍保持
        *h.state_mut().verify_result.lock().expect("verify_result") = None;
        h.step();
        assert!(
            h.get_by_role_and_label(egui::Role::MultilineTextInput, "条目正文")
                .is_focused(),
            "A4(b)：面板消失后编辑器焦点应保持"
        );
    }

    // ---- local 草稿外部跟随 edited 三分语义（change 2026-11-19-editor-draft-follow-bug）
    // ----
    // 修 bug 类（AGENTS.md §6.3）复现测试先行：A1 幸存断言子集先跑红（红因 =
    // 帧头跟随块把草稿回置为 entry.content，输入丢失），T2 修复转绿。
    // 推进手法（50-plan 执行注意钉死，不得改用其他手法）：pending_flush 存墙钟
    // Instant、消费 tick 用 Instant::elapsed——kittest 仿真时间推不动，唯一可行
    // = 真 sleep ≥900ms + run 轮询（yield_now 让出推进 spawn 任务）；全仓无
    // flush 链测试先例，本组为首个（sleep 成本 ~1s/测，A2/A5/A6 三处 ~3s）。

    /// A1+A2：输入幸存（编辑态不回置）→ 防抖到期真 flush → entry.content ==
    /// 输入值 + 徽章 Applied（非假 ✓）。fixture 用空正文条目（r2-M-r2-3 口径）：
    /// End 锚光标后逐键输入的累计终态「127.0.0.1 test」即草稿全文，断言值免拼接。
    /// 修复前 A1 红：输入帧 changed 同步 base:=text，下一帧帧头跟随块判定
    /// text==base && base!=entry.content → 草稿整体回置，输入丢失。
    #[tokio::test]
    async fn t_local_draft_typing_survives_and_auto_applies() {
        let _g = testutil::io_lock();
        let _r = testutil::render_lock();
        testutil::test_root();
        testutil::write_hosts("127.0.0.1 localhost\n");
        let mut h = app_harness(
            vec![local_entry("a1", "开发环境", "", true)],
            ThemePref::Dark,
        );
        guard_no_apply(&mut h);
        h.step();
        // 聚焦编辑器（Focus action 通道，几何陷阱见 multiline 组头）+ End 锚光标
        //（行尾确定性先例，r1-M）
        h.get_by_role_and_label(egui::Role::MultilineTextInput, "条目正文")
            .focus();
        h.run();
        h.run();
        assert!(
            h.get_by_role_and_label(egui::Role::MultilineTextInput, "条目正文")
                .is_focused(),
            "A1 前置：编辑器应持焦点"
        );
        h.key_press(egui::Key::End);
        h.run();
        // 逐键输入（kittest type_text = Text 事件通道）：空正文下累计终态即全文
        h.get_by_role_and_label(egui::Role::MultilineTextInput, "条目正文")
            .type_text("127.0.0.1 test");
        // run 多帧（≥2）：输入帧 changed 同步 base，下一帧帧头命中跟随块——
        // 修复前此帧回置丢输入（A1 红因），修复后 edited 短路、输入幸存
        h.run();
        h.run();
        let st = h.state();
        let draft = st.drafts.get("a1").expect("A1 前置：草稿应在场");
        assert_eq!(
            draft.text, "127.0.0.1 test",
            "A1：输入应在多帧后幸存（修复前红：帧头跟随块回置 entry.content，输入丢失）"
        );
        assert_eq!(
            draft.base, "127.0.0.1 test",
            "A1：base 应随输入同步（回置会把 base 一并抹回 entry.content）"
        );
        assert!(
            draft.edited,
            "A1：changed 帧应置编辑标记（外部跟随失效，输入为准）"
        );
        assert!(
            st.pending_flush.contains_key("a1"),
            "A1：changed 应置位 pending_flush（防抖链起点）"
        );

        // A2：防抖推进 = 真 sleep ≥900ms + run 轮询（墙钟 Instant 链路，kittest
        // 仿真时间推不动——50-plan 执行注意钉死；yield_now 让出推进 flush spawn）
        std::thread::sleep(AUTO_APPLY_DEBOUNCE + std::time::Duration::from_millis(100));
        let mut applied = false;
        for _ in 0..100 {
            tokio::task::yield_now().await;
            h.run();
            if matches!(
                h.state().edit_status.lock().expect("edit_status").get("a1"),
                Some(EditStatus::Applied)
            ) {
                applied = true;
                break;
            }
        }
        assert!(
            applied,
            "A2：防抖到期应真 flush 且 apply 成功（徽章 Applied，非修复前的假 ✓）"
        );
        assert_eq!(
            h.state()
                .app
                .read_state()
                .entries
                .iter()
                .find(|e| e.id == "a1")
                .map(|e| e.content.as_str()),
            Some("127.0.0.1 test"),
            "A2：flush 应把输入落盘（entry.content == 输入值）"
        );
    }

    /// A3：未编辑跟随保持（原评审诉求回归钉）——不编辑，state 层直写
    /// entry.content（模拟 MCP，write_state 通道）→ 下帧帧头跟随块生效，草稿
    /// 显示新文且 edited 保持 false（不误报 dirty）
    #[tokio::test]
    async fn t_local_draft_follows_external_change_when_unedited() {
        let _g = testutil::io_lock();
        let _r = testutil::render_lock();
        testutil::test_root();
        testutil::write_hosts("127.0.0.1 localhost\n");
        let mut h = app_harness(
            vec![local_entry("a1", "开发环境", "127.0.0.1 dev.local", true)],
            ThemePref::Dark,
        );
        guard_no_apply(&mut h);
        h.step();
        assert_eq!(
            h.state().drafts.get("a1").map(|d| d.text.as_str()),
            Some("127.0.0.1 dev.local"),
            "A3 前置：草稿应惰性初始化为条目正文"
        );
        assert!(
            !h.state().drafts.get("a1").expect("草稿应在场").edited,
            "A3 前置：未编辑 edited=false"
        );
        // 模拟 MCP 改文：state 层直写（write_state 注入先例），下帧
        // current_entry 从 state 读即见新值
        {
            let mut st = h.state_mut().app.write_state();
            st.entries
                .iter_mut()
                .find(|e| e.id == "a1")
                .expect("条目在场")
                .content = "10.0.0.1 mcp.local".to_string();
        }
        h.step();
        let draft = h.state().drafts.get("a1").expect("A3：草稿应在场");
        assert_eq!(
            draft.text, "10.0.0.1 mcp.local",
            "A3：未编辑草稿应跟随外部改文"
        );
        assert_eq!(draft.base, "10.0.0.1 mcp.local", "A3：跟随回置应同步 base");
        assert!(!draft.edited, "A3：跟随不置编辑标记（不得误报 dirty）");
    }

    /// A4：编辑中不跟随——输入置 edited=true 后外部改文，草稿保持用户输入
    /// （外部跟随失效，输入为准）
    #[tokio::test]
    async fn t_local_draft_no_follow_while_editing() {
        let _g = testutil::io_lock();
        let _r = testutil::render_lock();
        testutil::test_root();
        testutil::write_hosts("127.0.0.1 localhost\n");
        let mut h = app_harness(
            vec![local_entry("a1", "开发环境", "127.0.0.1 dev.local", true)],
            ThemePref::Dark,
        );
        guard_no_apply(&mut h);
        h.step();
        h.get_by_role_and_label(egui::Role::MultilineTextInput, "条目正文")
            .focus();
        h.run();
        h.run();
        h.key_press(egui::Key::End);
        h.run();
        h.get_by_role_and_label(egui::Role::MultilineTextInput, "条目正文")
            .type_text("X");
        h.run();
        h.run();
        {
            let draft = h.state().drafts.get("a1").expect("A4 前置：草稿应在场");
            assert_eq!(
                draft.text, "127.0.0.1 dev.localX",
                "A4 前置：输入应幸存（编辑态不回置）"
            );
            assert!(draft.edited, "A4 前置：输入应置编辑标记");
        }
        // 外部改文落在编辑态：不跟随
        {
            let mut st = h.state_mut().app.write_state();
            st.entries
                .iter_mut()
                .find(|e| e.id == "a1")
                .expect("条目在场")
                .content = "10.0.0.1 mcp.local".to_string();
        }
        h.step();
        let draft = h.state().drafts.get("a1").expect("A4：草稿应在场");
        assert_eq!(
            draft.text, "127.0.0.1 dev.localX",
            "A4：编辑中外部改文不应跟随（输入为准）"
        );
        assert!(draft.edited, "A4：编辑标记应保持（未收敛不复位）");
    }

    /// A5：落盘收敛复位 → 后续 MCP 改文恢复跟随。全链推进同 A2 手法：输入 →
    /// 真 sleep 防抖 flush（apply 成功 content 收敛）→ 帧头三值相等复位 edited
    /// → 再直写 content → 未编辑跟随恢复
    #[tokio::test]
    async fn t_local_draft_rearm_follow_after_converge() {
        let _g = testutil::io_lock();
        let _r = testutil::render_lock();
        testutil::test_root();
        testutil::write_hosts("127.0.0.1 localhost\n");
        let mut h = app_harness(
            vec![local_entry("a1", "开发环境", "127.0.0.1 dev.local", true)],
            ThemePref::Dark,
        );
        guard_no_apply(&mut h);
        h.step();
        h.get_by_role_and_label(egui::Role::MultilineTextInput, "条目正文")
            .focus();
        h.run();
        h.run();
        h.key_press(egui::Key::End);
        h.run();
        h.get_by_role_and_label(egui::Role::MultilineTextInput, "条目正文")
            .type_text("X");
        h.run();
        h.run();
        assert_eq!(
            h.state()
                .drafts
                .get("a1")
                .expect("A5 前置：草稿应在场")
                .text,
            "127.0.0.1 dev.localX",
            "A5 前置：输入幸存"
        );
        // 防抖 flush（推进同 A2：真 sleep + run 轮询）
        std::thread::sleep(AUTO_APPLY_DEBOUNCE + std::time::Duration::from_millis(100));
        let mut applied = false;
        for _ in 0..100 {
            tokio::task::yield_now().await;
            h.run();
            if matches!(
                h.state().edit_status.lock().expect("edit_status").get("a1"),
                Some(EditStatus::Applied)
            ) {
                applied = true;
                break;
            }
        }
        assert!(applied, "A5 前置：防抖 flush 应成功（Applied）");
        assert_eq!(
            h.state()
                .app
                .read_state()
                .entries
                .iter()
                .find(|e| e.id == "a1")
                .map(|e| e.content.as_str()),
            Some("127.0.0.1 dev.localX"),
            "A5 前置：content 已随 flush 收敛"
        );
        // 收敛复位：flush 完成后下一帧头 text==base==content → edited=false
        h.run();
        {
            let draft = h.state().drafts.get("a1").expect("A5：草稿应在场");
            assert!(!draft.edited, "A5：收敛后编辑标记应复位（重新武装跟随）");
            assert_eq!(draft.text, "127.0.0.1 dev.localX", "A5：复位不动草稿文");
        }
        // MCP 再改文 → 未编辑 → 跟随恢复
        {
            let mut st = h.state_mut().app.write_state();
            st.entries
                .iter_mut()
                .find(|e| e.id == "a1")
                .expect("条目在场")
                .content = "10.0.0.1 mcp.local".to_string();
        }
        h.step();
        let draft = h.state().drafts.get("a1").expect("A5：草稿应在场");
        assert_eq!(
            draft.text, "10.0.0.1 mcp.local",
            "A5：收敛复位后外部改文应恢复跟随"
        );
        assert!(!draft.edited, "A5：跟随不置编辑标记");
    }

    /// A6：输入后删回原文（End + Backspace 逐字删——键事件通道）→ 防抖 flush
    /// 走 draft_dirty=false 早退分支置 Applied（UE 审计 #2 保持）+ 收敛复位
    /// edited（推进同 A2 手法）
    #[tokio::test]
    async fn t_local_draft_delete_back_to_original_early_applied() {
        let _g = testutil::io_lock();
        let _r = testutil::render_lock();
        testutil::test_root();
        testutil::write_hosts("127.0.0.1 localhost\n");
        let mut h = app_harness(
            vec![local_entry("a1", "开发环境", "127.0.0.1 dev.local", true)],
            ThemePref::Dark,
        );
        guard_no_apply(&mut h);
        h.step();
        h.get_by_role_and_label(egui::Role::MultilineTextInput, "条目正文")
            .focus();
        h.run();
        h.run();
        h.key_press(egui::Key::End);
        h.run();
        // 输入「X」再 Backspace 删回原文：两帧均为 changed 帧（step 单帧断言家规
        // ——事件帧内 changed→base→pending_flush 同步完成）
        h.get_by_role_and_label(egui::Role::MultilineTextInput, "条目正文")
            .type_text("X");
        h.step();
        assert_eq!(
            h.state().drafts.get("a1").expect("A6 前置：草稿应在场").text,
            "127.0.0.1 dev.localX",
            "A6 前置：输入已进草稿"
        );
        h.key_press(egui::Key::Backspace);
        h.step();
        assert_eq!(
            h.state().drafts.get("a1").expect("A6：草稿应在场").text,
            "127.0.0.1 dev.local",
            "A6：Backspace 应删回原文"
        );
        let st = h.state();
        assert!(
            st.pending_flush.contains_key("a1"),
            "A6：删除帧 changed 应置位 pending_flush"
        );
        assert!(
            matches!(
                st.edit_status.lock().expect("edit_status").get("a1"),
                Some(EditStatus::Pending)
            ),
            "A6：删除帧编辑状态应转 Pending"
        );
        // 防抖推进（真 sleep + run 轮询）：flush 走早退分支（draft_dirty=false）
        std::thread::sleep(AUTO_APPLY_DEBOUNCE + std::time::Duration::from_millis(100));
        let mut applied = false;
        for _ in 0..100 {
            tokio::task::yield_now().await;
            h.run();
            if matches!(
                h.state().edit_status.lock().expect("edit_status").get("a1"),
                Some(EditStatus::Applied)
            ) {
                applied = true;
                break;
            }
        }
        assert!(
            applied,
            "A6：删回原文应早退 flush 且徽章置 Applied（UE 审计 #2：Pending 不卡死）"
        );
        assert!(
            !h.state().pending_flush.contains_key("a1"),
            "A6：flush 早退仍应移除 pending_flush"
        );
        // 收敛复位帧：text==base==content 三值相等 → edited=false
        h.run();
        assert!(
            !h.state()
                .drafts
                .get("a1")
                .expect("A6：草稿应在场")
                .edited,
            "A6：收敛复位后编辑标记应复位（恢复跟随武装）"
        );
    }

    // ---- tooltip 换库（change 2026-11-20-fluent2-tooltip）--------------------
    // A1 代表位悬停显弹层 ×4 + A2 caption 点击回归 + A3 动态文案逐字符
    //（40-acceptance §A，接线类断言随实现钉住）。手法钉位（设计定稿）：
    // - delay=0 置零必须在 app 构造之后（h.ctx.all_styles_mut——Harness.ctx
    //   pub 字段）：本仓 install_styles 跑在 UiApp 构造器内（new_common），
    //   with_context_setup 期置零会被构造器二次装配覆写回 0.8 → 短拍必假红
    //   （r2-I-2；库 tests/tooltip.rs 的 setup 闭包内置零落位在本仓时序不
    //   成立，禁照抄落位）
    // - 弹层在场断言走 Role::Tooltip 节点查询（r2-I-1/r3-M-3）：条目行标题
    //   锚件 Label 与弹层内容 Label 同 role 同串、主题快切钮 a11y 名==tip 串
    //   ——get_by_label 在这些位双匹配 panic；get_all 族空匹配 panic 假红
    //   ——一律 query 变体（is_some / count）
    #[tokio::test]
    async fn t_tooltip_hover_shows_layer_and_click_regression() {
        let _g = testutil::io_lock();
        let _r = testutil::render_lock();
        testutil::test_root();
        testutil::write_hosts("127.0.0.1 localhost\n");
        let mut h = app_harness(
            vec![local_entry("a1", "开发环境", "127.0.0.1 dev.local", true)],
            ThemePref::Dark,
        );
        guard_no_apply(&mut h);
        // delay=0 置零：app 构造后（r2-I-2 落位钉）
        h.ctx.all_styles_mut(|s| s.interaction.tooltip_delay = 0.0);
        h.step();
        // 位 1（caption ✕，链拆语句形态）：锚件 a11y 名「关闭窗口」≠ tip，
        // 文案断言单匹配安全；只悬停不点击（click 会发 Close 命令）
        let close_rect = h
            .get_by_role_and_label(egui::Role::Button, "关闭窗口")
            .rect();
        h.hover_at(close_rect.center());
        h.run();
        assert!(
            h.query_by_role(egui::Role::Tooltip).is_some(),
            "A1：caption ✕ 悬停应显弹层（Role::Tooltip 在场）"
        );
        h.get_by_label("隐藏到托盘（不退出）");
        // 位 2（条目行开关，动态文案 on=true 分支）：锚件 label=「拨动开关：…」
        // ≠ tip，文案断言单匹配安全
        let sw_rect = h
            .get_by_role_and_label(egui::Role::Switch, "拨动开关：开发环境")
            .rect();
        h.hover_at(sw_rect.center());
        h.run();
        assert!(
            h.query_by_role(egui::Role::Tooltip).is_some(),
            "A1：条目行开关悬停应显弹层（Role::Tooltip 在场）"
        );
        h.get_by_label("已生效，点击停用");
        // 位 3（条目行标题，同串位）：锚件 Label 与弹层内容 Label 同 role 同串
        // ——只断 Role::Tooltip 计数，禁 get_by_label（r2-I-1 双匹配 panic）。
        // 实测坑（r2-I-1 变体）：UiApp 构造默认选中首条目（new_common）→ 编辑
        // 区标题行锚件与列表行标题锚件**同串并存**（两锚均在迁移面 :1479/:1847）
        // ——hover 前查询就双匹配。先置 selected_id=None 关编辑区消同串锚件，
        // rect 须在 hover 前取（hover 后弹层内容 Label 同串入树）
        h.state_mut().selected_id = None;
        h.step();
        let title_rect = h
            .get_by_role_and_label(egui::Role::Label, "开发环境")
            .rect();
        h.hover_at(title_rect.center());
        h.run();
        assert!(
            h.query_all_by_role(egui::Role::Tooltip).count() >= 1,
            "A1：条目行标题悬停应显弹层（Role::Tooltip 计数 ≥1）"
        );
        // 指针离锚 → 弹层关（egui 离锚即关语义随迁移保持）；标题栏拖拽区空白
        h.hover_at(egui::pos2(400.0, 18.0));
        h.run();
        assert_eq!(
            h.query_all_by_role(egui::Role::Tooltip).count(),
            0,
            "指针离锚后弹层应关闭"
        );
        // A2：caption 钮链拆语句后 .clicked() 消费不断——主题快切点击 →
        // applied_theme 翻转（t_caption_buttons_click_and_theme_flip 同口径）
        h.get_by_role_and_label(egui::Role::Button, "切换到浅色主题")
            .click();
        h.run();
        assert_eq!(
            h.state().applied_theme,
            ThemePref::Light,
            "A2：主题快切 clicked 应照常消费（链拆语句后不断）"
        );
    }

    /// A1 位 4 + A3：设置错误 badge 悬停显弹层 + 动态 format! 文案逐字符
    ///（r3-M-3 安全位——锚件 label「错误」≠ tip，get_by_label 单匹配；
    /// get_by_label 精确等值，注入 err + 固定后缀差一字即 panic）。
    /// badge = Frame response，内层 label rect ⊆ 外框 rect——悬停内层即命中。
    #[tokio::test]
    async fn t_tooltip_badge_error_tip_text_exact() {
        let _g = testutil::io_lock();
        let _r = testutil::render_lock();
        testutil::test_root();
        testutil::write_hosts("127.0.0.1 localhost\n");
        let mut h = app_harness(
            vec![local_entry("a1", "开发环境", "127.0.0.1 dev.local", true)],
            ThemePref::Dark,
        );
        // 错误态注入（McpStatus.error pub 字段）+ 设置弹窗注入（pending 未
        // 初始化时 draw_settings_dialog 自派生，无需预置）
        h.state_mut().startup_apply_done = true;
        h.state_mut().app.write_state().mcp_status.error = Some("端口被占用".to_string());
        h.state_mut().show_settings = true;
        h.ctx.all_styles_mut(|s| s.interaction.tooltip_delay = 0.0);
        h.step();
        h.step(); // Modal 首帧 sizing 收敛（conflict-modal 先例）
        let badge_rect = h.get_by_role_and_label(egui::Role::Label, "错误").rect();
        h.hover_at(badge_rect.center());
        h.run();
        assert!(
            h.query_by_role(egui::Role::Tooltip).is_some(),
            "A1：设置错误 badge 悬停应显弹层（Role::Tooltip 在场）"
        );
        // A3：动态 format! 文案逐字符一致
        h.get_by_label("端口被占用（状态栏同步显示，5s 自动重试）");
    }

    // ---- ue-feedback-chain 阶段 2（F2-F7，2026-11-20）------------------------
    // A4/A5/A6/A7/A9 断言（40-acceptance §A）。F2/F4 系修 bug = 断言先行
    //（三步法：T2/T4 红跑留档 .temp/t2-red.log、.temp/t4-red.log，语义红
    // 非编译错），F3/F5/F7 接线类随实现钉断言。

    /// 烟层点击（模态内容 rect 外）：PointerMoved 落位 + press/release 同帧
    /// 成对（kittest Node::click 同款事件序列）；A6 三关闭通道断言专用
    fn backdrop_click(h: &mut egui_kittest::Harness<'static, UiApp>, pos: egui::Pos2) {
        let events = &mut h.input_mut().events;
        events.push(egui::Event::PointerMoved(pos));
        for pressed in [true, false] {
            events.push(egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: egui::Modifiers::default(),
            });
        }
    }

    /// A4（F2 断言先行 T2b）：C2 复现——pref=System + 显示 Dark 下点击主题
    /// 快切钮 → 应按**显示主题**取反落盘显式 Light（图标/tooltip 已按显示
    /// 主题承诺「切换到浅色」，正典 §8.3「按实际显示主题取反」）；画面同帧
    /// 转浅色。现状 target 按 pref 取反（System→Dark）与显示相同 = 画面零
    /// 变化 → 断言红（语义红非编译错）。Light 分支（pref=Light + 显示
    /// Light → 显式 Dark）双向钉（现状恰已正确，防修复回归）。
    #[tokio::test]
    async fn t_theme_flip_system_pref_inverts_by_display_theme() {
        let _g = testutil::io_lock();
        let _r = testutil::render_lock();
        testutil::test_root();
        testutil::write_hosts("127.0.0.1 localhost\n");
        // System 分支（C2 主战场）：app_harness 把 System 钉为显示 Dark
        let mut h = app_harness(
            vec![local_entry("a1", "开发环境", "127.0.0.1 dev.local", true)],
            ThemePref::System,
        );
        guard_no_apply(&mut h);
        h.step();
        assert_eq!(
            h.ctx.theme(),
            egui::Theme::Dark,
            "前置：System 偏好 harness 应钉显示 Dark"
        );
        assert!(
            h.query_by_role_and_label(egui::Role::Button, "切换到浅色主题")
                .is_some(),
            "前置：显示 Dark 下快切钮应承诺「切换到浅色主题」"
        );
        h.get_by_role_and_label(egui::Role::Button, "切换到浅色主题")
            .click();
        h.run();
        assert_eq!(
            h.state().applied_theme,
            ThemePref::Light,
            "A4：点击应按显示主题取反落盘显式 Light（C2：现状按 pref 取反落 Dark）"
        );
        let pending = &h
            .state()
            .pending_settings
            .as_ref()
            .expect("A4：主题快切应写 pending_settings（持久化防抖缓冲）")
            .0;
        assert_eq!(
            pending.theme, ThemePref::Light,
            "A4：pending.theme 应落显式 Light（快切后偏好不再停留 System，D2）"
        );
        assert_eq!(
            h.ctx.theme(),
            egui::Theme::Light,
            "A4：画面应转浅色（显示主题翻转——C2 症状「画面零变化」的反面）"
        );
        // Light 分支：pref=Light + 显示 Light 下点击 → 显式 Dark（双向钉）
        let mut h = app_harness(
            vec![local_entry("a1", "开发环境", "127.0.0.1 dev.local", true)],
            ThemePref::Light,
        );
        guard_no_apply(&mut h);
        h.step();
        assert_eq!(
            h.ctx.theme(),
            egui::Theme::Light,
            "前置：Light 偏好 harness 应钉显示 Light"
        );
        h.get_by_role_and_label(egui::Role::Button, "切换到深色主题")
            .click();
        h.run();
        assert_eq!(
            h.state().applied_theme,
            ThemePref::Dark,
            "A4：Light+Light 分支点击应落显式 Dark"
        );
        assert_eq!(h.ctx.theme(), egui::Theme::Dark, "A4：画面应转深色");
    }

    /// A6（F4 断言先行 T4b）：保存中三关闭通道逐一 + 完成恢复。注入
    /// save_in_flight=true（in-flight 持态不经真实异步链，确定性）：① Esc
    /// 不关 ② 点烟层不关（两通道同走 Modal should_close 汇聚点）③ 取消钮
    /// disabled（点击也不关）；注入失败结果消费后恢复——红字留窗、in_flight
    /// 复位、取消钮回可用、Esc 回复可关。现状无门控：Esc/烟层即关弹窗 →
    /// 断言红（语义红非编译错，.temp/t4-red.log 留档）。
    #[tokio::test]
    async fn t_edit_dialog_save_in_flight_locks_all_close_channels() {
        let _g = testutil::io_lock();
        let _r = testutil::render_lock();
        testutil::test_root();
        testutil::write_hosts("127.0.0.1 localhost\n");
        let mut h = app_harness(
            vec![local_entry("a1", "开发环境", "127.0.0.1 dev.local", true)],
            ThemePref::Dark,
        );
        guard_no_apply(&mut h);
        h.state_mut().edit_dialog = Some(EditDialog {
            edit_id: Some("a1".to_string()),
            title: "开发环境".to_string(),
            kind: EntryKind::Local,
            url: String::new(),
            interval: None,
            interval_custom_label: None,
            error: None,
            save_in_flight: true,
        });
        h.step();
        h.step(); // Modal sizing 收敛后再交互（conflict-modal 先例）
        // ① Esc 不关（egui Modal should_close 统一通道）
        h.key_press(egui::Key::Escape);
        h.run();
        h.run(); // 关闭类双帧收敛
        assert!(
            h.state().edit_dialog.is_some(),
            "A6：保存中 Esc 不应关弹窗（in-flight 关闭泄漏——现状 should_close 无门控即关）"
        );
        // ② 点烟层不关（模态内容 rect 外左缘中部——烟层全窗覆盖）
        backdrop_click(&mut h, egui::pos2(15.0, 400.0));
        h.run();
        h.run();
        assert!(
            h.state().edit_dialog.is_some(),
            "A6：保存中点烟层不应关弹窗（烟层点击同走 should_close）"
        );
        // ③ 取消钮 disabled（可点感消失）
        assert!(
            h.query(
                egui_kittest::kittest::By::new()
                    .role(egui::Role::Button)
                    .label("取消")
                    .predicate(|n| n.is_disabled()),
            )
            .is_some(),
            "A6：保存中取消钮应 disabled"
        );
        h.get_by_role_and_label(egui::Role::Button, "取消").click();
        h.run();
        h.run();
        assert!(
            h.state().edit_dialog.is_some(),
            "A6：保存中点取消不应关弹窗（disabled 钮点击空过）"
        );
        // 保存完成恢复（失败路径）：注入失败结果 → poll 消费（确定性轮询
        // r3-M5 家规）→ 红字留窗、in_flight 复位
        *h.state_mut().edit_save_result.lock().expect("edit_save_result") =
            Some(("a1".to_string(), Some("boom".to_string())));
        for _ in 0..100 {
            if h
                .state()
                .edit_dialog
                .as_ref()
                .is_none_or(|d| !d.save_in_flight)
            {
                break;
            }
            tokio::task::yield_now().await;
            h.run();
        }
        assert!(
            h.state()
                .edit_dialog
                .as_ref()
                .is_some_and(|d| !d.save_in_flight),
            "A6：失败结果消费后 in_flight 应复位（轮询上限 100 次超限）"
        );
        assert!(
            h.query_by_label("保存失败：boom").is_some(),
            "A6：保存失败红字应留弹窗在场（失败回显承诺）"
        );
        // 恢复：取消钮回可用
        assert!(
            h.query(
                egui_kittest::kittest::By::new()
                    .role(egui::Role::Button)
                    .label("取消")
                    .predicate(|n| !n.is_disabled()),
            )
            .is_some(),
            "A6：保存完成后取消钮应恢复可用"
        );
        // Esc 回复可关
        h.key_press(egui::Key::Escape);
        h.run();
        h.run();
        assert!(
            h.state().edit_dialog.is_none(),
            "A6：保存完成后 Esc 应回复关窗"
        );
    }

    /// A5（F3）：全局单飞期他条目验证钮 disabled（可点感消失）+ 指因 tooltip
    /// 在场；busy 解除后恢复可点且提示不再在场（原瞬态 label 分支已删）。
    /// tooltip 载体 = 库 tooltip_on_disabled 变体（迭代㉙ opt-in：disabled
    /// 也弹，enabled 分支与 tooltip 逐字一致——零弹靠调用点 if global_busy
    /// 分支门控，见 draw_verify_button 注释）；delay=0 置零落位随家规（app 构造后，
    /// t_tooltip 系 r2-I-2 先例）。
    #[tokio::test]
    async fn t_verify_button_disabled_with_reason_while_other_busy() {
        let _g = testutil::io_lock();
        let _r = testutil::render_lock();
        testutil::test_root();
        testutil::write_hosts("127.0.0.1 localhost\n");
        let mut h = app_harness(
            vec![
                local_entry("a1", "开发环境", "127.0.0.1 dev.local", true),
                local_entry("a2", "测试环境", "127.0.0.2 test.local", true),
            ],
            ThemePref::Dark,
        );
        guard_no_apply(&mut h);
        // 他条目验证中（全局单飞占用者 = a2 ≠ 选中 a1）；不点真实 spawn
        //（resolve 走真 DNS，A5 只断按钮态不触网）
        h.state_mut().selected_id = Some("a1".to_string());
        *h.state_mut().verify_in_flight.lock().expect("verify_in_flight") =
            Some("a2".to_string());
        h.ctx.all_styles_mut(|s| s.interaction.tooltip_delay = 0.0);
        h.step();
        // disabled（可点感消失）
        assert!(
            h.query(
                egui_kittest::kittest::By::new()
                    .role(egui::Role::Button)
                    .label("验证解析")
                    .predicate(|n| n.is_disabled()),
            )
            .is_some(),
            "A5：他条目验证中本条目验证钮应 disabled"
        );
        // hover → 指因 tooltip 在场
        let rect = h
            .get_by_role_and_label(egui::Role::Button, "验证解析")
            .rect();
        h.hover_at(rect.center());
        h.run();
        h.get_by_label("另一条目验证中…");
        assert!(
            h.query_by_role(egui::Role::Tooltip).is_some(),
            "A5：disabled 期 hover 应显指因弹层（Role::Tooltip 在场）"
        );
        // busy 解除 → 恢复可点，指因提示不再在场（瞬态 label 分支已删、
        // tooltip 只挂 disabled 档）
        *h.state_mut().verify_in_flight.lock().expect("verify_in_flight") = None;
        h.step();
        assert!(
            h.query(
                egui_kittest::kittest::By::new()
                    .role(egui::Role::Button)
                    .label("验证解析")
                    .predicate(|n| !n.is_disabled()),
            )
            .is_some(),
            "A5：busy 解除后验证钮应恢复可点"
        );
        h.hover_at(rect.center());
        h.run();
        assert!(
            h.query_by_label("另一条目验证中…").is_none(),
            "A5：恢复后不应再有指因提示"
        );
    }

    /// A7（F5 渲染断言）：状态注入 settings_save_error + hotkey_error → 设置
    /// 弹窗打开 → 两源红字各占一行在场可读；hotkey_error 只读呈现（渲染不
    /// 清除，生命周期归热键线程）；settings_save_error 清空后其错误行消失而
    /// 热键行保留（分源独立投影）。逻辑断言（DI 桩 + 清除规则）归 state.rs
    /// t_update_settings_save_error_lifecycle。
    #[tokio::test]
    async fn t_settings_dialog_error_lines_two_sources_in_place() {
        let _g = testutil::io_lock();
        let _r = testutil::render_lock();
        testutil::test_root();
        testutil::write_hosts("127.0.0.1 localhost\n");
        let mut h = app_harness(
            vec![local_entry("a1", "开发环境", "127.0.0.1 dev.local", true)],
            ThemePref::Dark,
        );
        h.state_mut().app.write_state().settings_save_error =
            Some("开机自启切换失败（settings 已保存）: schtasks 拒绝".to_string());
        h.state_mut().app.write_state().hotkey_error =
            Some("热键注册失败: 已被占用".to_string());
        inject_settings(&mut h, 0.9);
        h.step();
        h.step(); // Modal sizing 收敛（conflict-modal 先例）
        assert!(
            h.query_by_label("开机自启切换失败（settings 已保存）: schtasks 拒绝")
                .is_some(),
            "A7：settings_save_error 红字应就地显于弹窗底部"
        );
        assert!(
            h.query_by_label("热键注册失败: 已被占用").is_some(),
            "A7：hotkey_error 应同场独立行呈现"
        );
        // 只读呈现：弹窗渲染不清热键源（生命周期归热键线程，A7 不强改）
        assert!(
            h.state().app.read_state().hotkey_error.is_some(),
            "A7：弹窗呈现不得清 hotkey_error（只读呈现）"
        );
        // 保存源清空 → 其错误行消失，热键行保留（分源独立）
        h.state_mut().app.write_state().settings_save_error = None;
        h.step();
        assert!(
            h.query_by_label("开机自启切换失败（settings 已保存）: schtasks 拒绝")
                .is_none(),
            "A7：settings_save_error 清除后错误行应消失"
        );
        assert!(
            h.query_by_label("热键注册失败: 已被占用").is_some(),
            "A7：热键源不受保存源清除影响（分源独立）"
        );
    }

    /// A9（F7）：编辑 remote 且 URL ≠ 原值（trim 后比较，r1-M6）→ muted
    /// 提示句在场；未变 / 仅空白差 → 不显示。原值从 entries 读（r1 夹具
    /// url 为基准）；新建无原值无提示。
    #[tokio::test]
    async fn t_edit_dialog_url_changed_hint() {
        let _g = testutil::io_lock();
        let _r = testutil::render_lock();
        testutil::test_root();
        testutil::write_hosts("127.0.0.1 localhost\n");
        let mut h = app_harness(
            vec![remote_entry(
                "r1",
                "GitHub 加速",
                "https://example.com/hosts",
                Some(90),
            )],
            ThemePref::Dark,
        );
        guard_no_apply(&mut h);
        // 未变：注入原值 → 无提示
        inject_edit_dialog(&mut h, Some(90), None);
        h.step();
        h.step(); // Modal sizing 收敛（conflict-modal 先例）
        assert!(
            h.query_by_label("URL 已变更，保存后自动拉取新地址").is_none(),
            "A9：URL 未变不应显示提示"
        );
        // 变更：改 URL → 提示在场
        h.state_mut().edit_dialog.as_mut().expect("弹窗在场").url =
            "https://other.example.com/hosts".to_string();
        h.step();
        assert!(
            h.query_by_label("URL 已变更，保存后自动拉取新地址").is_some(),
            "A9：URL 变更应显示 muted 提示句（§8.5 :586-588 承诺）"
        );
        // trim 语义：仅空白差 ≠ 变更 → 提示消失
        h.state_mut().edit_dialog.as_mut().expect("弹窗在场").url =
            "  https://example.com/hosts  ".to_string();
        h.step();
        assert!(
            h.query_by_label("URL 已变更，保存后自动拉取新地址").is_none(),
            "A9：trim 后相等不算变更（仅空白差无提示）"
        );
    }
}
