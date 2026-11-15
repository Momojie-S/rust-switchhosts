//! eframe 主窗口（v0.5 Fluent 2 定稿，ui-style.md §8 是唯一版式依据）：
//! 自绘无边框标题栏 + 左列（系统 hosts 卡片/工具行/过滤/条目行/设置卡片）+
//! 编辑区（local 自动生效 / remote 只读预览）+ 状态栏。
//!
//! eframe 0.37 App 形态：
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
use crate::theme::{self, icon};
use crate::tray::{Tray, TrayAction};
use egui::{Context, CursorIcon, Id, ResizeDirection, Sense, Vec2, ViewportCommand};
use log::error;
use std::collections::HashMap;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};
use tray_icon::menu::MenuEvent;
use tray_icon::{MouseButton, TrayIconEvent};

/// 自动生效防抖间隔（ui-style.md §8.5：输入停顿 ~800ms 落盘）
const AUTO_APPLY_DEBOUNCE: Duration = Duration::from_millis(800);

/// local 编辑草稿：text 是用户输入，base 是草稿生成时的正文快照——
/// base ≠ 当前正文且 text == base 说明外部改了正文（如 MCP），草稿未被动过则跟随
#[derive(Clone)]
struct LocalDraft {
    text: String,
    base: String,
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

/// ✏ 配置弹窗（新增/编辑共用，ui-style.md §8.5）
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
}

/// 🗑 删除确认弹窗（§8.5：删除后不可恢复；失败红字留在弹窗）
struct DeleteConfirm {
    id: String,
    title: String,
    in_flight: bool,
    error: Option<String>,
}

pub struct UiApp {
    app: App,
    tray: Tray,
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
    /// 导入预览（Some = 显示确认弹窗；§8.5 双格式）
    import_preview: Option<crate::store::ImportParse>,
    show_export: bool,
    elevated: bool,
    /// 最近业务错误（apply 失败/刷新失败/设置失败等），状态栏展示（评审 P2 泛化）
    last_error: Arc<StdMutex<Option<String>>>,
    /// 非错误类通知（导出成功等），状态栏蓝色展示
    last_info: Arc<StdMutex<Option<String>>>,
    /// toggle 失败 → muda 菜单勾选已本地翻转而 state 未变 → 强制重建托盘菜单
    tray_dirty_flag: Arc<StdMutex<bool>>,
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
    system_hosts_cache: Arc<StdMutex<Option<String>>>,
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

fn fmt_ms(ms: i64) -> String {
    chrono::DateTime::from_timestamp_millis(ms)
        .map(|t| {
            t.with_timezone(&chrono::Local)
                .format("%Y-%m-%d %H:%M:%S")
                .to_string()
        })
        .unwrap_or_else(|| "从未".to_string())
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
        // 主题安装（ui-style.md §8.1，setup 阶段完成避免首帧闪烁）：
        // 系统 Segoe/MDL2（Inter 兜底）→ 深浅双 Style → 按 settings 偏好生效
        theme::install_fonts(ctx);
        theme::install_styles(ctx);
        let applied_theme = app.read_state().settings.theme;
        theme::apply_preference(ctx, to_theme_preference(applied_theme));

        let tray = Tray::new()?;
        let id_map = tray.rebuild_menu(&app);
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
            import_preview: None,
            show_export: false,
            elevated: crate::win::is_elevated(),
            last_error: Arc::new(StdMutex::new(None)),
            last_info: Arc::new(StdMutex::new(None)),
            tray_dirty_flag: Arc::new(StdMutex::new(false)),
            filter: String::new(),
            hotkey_flag,
            window_visible: true,
            pending_select: Arc::new(StdMutex::new(None)),
            applied_theme,
            show_system_hosts: false,
            system_hosts_cache: Arc::new(StdMutex::new(None)),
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
            let outcome = match app.set_entry_content(&id, text).await {
                Ok(report) if report.ok => EditStatus::Applied,
                Ok(report) => {
                    *err.lock().expect("last_error") = Some(format!(
                        "自动生效失败: {}",
                        report.error.unwrap_or_else(|| "未知错误".into())
                    ));
                    EditStatus::Failed
                }
                Err(e) => {
                    *err.lock().expect("last_error") = Some(format!("自动生效失败: {e}"));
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
        while let Ok(ev) = MenuEvent::receiver().try_recv() {
            match self.tray.resolve(&self.id_map, &ev) {
                TrayAction::ToggleEntry(id) => {
                    let app = self.app.clone();
                    let err = self.last_error.clone();
                    let dirty = self.tray_dirty_flag.clone();
                    self.spawn(async move {
                        if let Err(e) = app.flip_entry(&id).await {
                            // muda 菜单勾选已本地翻转而 state 未必变化 → 强制重建对齐
                            *dirty.lock().expect("tray_dirty") = true;
                            *err.lock().expect("last_error") = Some(format!("切换条目失败: {e}"));
                        }
                    });
                }
                TrayAction::RefreshAll => {
                    let app = self.app.clone();
                    let err = self.last_error.clone();
                    self.spawn(async move {
                        let (_, failed) = crate::remote::refresh_all(&app, &app.client).await;
                        if !failed.is_empty() {
                            let msg = failed
                                .iter()
                                .map(|(id, e)| format!("{id}: {e}"))
                                .collect::<Vec<_>>()
                                .join("；");
                            *err.lock().expect("last_error") =
                                Some(format!("托盘「刷新全部」部分失败：{msg}"));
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
        let id = id.to_string();
        self.spawn(async move {
            if let Err(e) = app.flip_entry(&id).await {
                *dirty.lock().expect("tray_dirty") = true;
                *err.lock().expect("last_error") = Some(format!("切换条目失败: {e}"));
            }
        });
    }

    /// 条目签名变化 → 重建托盘菜单；失败脱钩（tray_dirty_flag）也重建
    fn sync_tray_if_needed(&mut self) {
        let dirty = *self.tray_dirty_flag.lock().expect("tray_dirty");
        let sig = self.app.entries_signature();
        if sig != self.last_signature || dirty {
            self.id_map = self.tray.rebuild_menu(&self.app);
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
        if at.elapsed() < Duration::from_millis(500) {
            return;
        }
        let s = pending.clone();
        self.pending_settings = None;
        let app = self.app.clone();
        let err = self.last_error.clone();
        self.spawn(async move {
            if let Err(e) = app.update_settings(s).await {
                *err.lock().expect("last_error") = Some(format!("保存设置失败: {e}"));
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

    /// async 删除结果消费：成功 → 关弹窗清选中；失败 → 红字留弹窗（§8.5）
    fn poll_delete_result(&mut self) {
        let result = self.delete_result.lock().expect("delete_result").take();
        if let Some((id, err)) = result {
            match err {
                None => {
                    self.delete_confirm = None;
                    if self.selected_id.as_deref() == Some(id.as_str()) {
                        self.selected_id = None;
                    }
                }
                Some(e) => {
                    if let Some(d) = self.delete_confirm.as_mut() {
                        if d.id == id {
                            d.in_flight = false;
                            d.error = Some(e);
                        }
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

    /// 导入解析第二步（UI 线程持锁拿 existing_ids 后真正 parse_import）
    fn poll_import_parse(&mut self) {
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
                    *self.last_error.lock().expect("last_error") =
                        Some("导入失败: 没有可导入的条目".to_string());
                } else {
                    self.import_preview = Some(parse);
                }
            }
            Err(e) => {
                *self.last_error.lock().expect("last_error") = Some(format!("导入失败: {e}"));
            }
        }
    }

    // ------------------------------------------------------------------
    // 布局（ui 阶段）
    // ------------------------------------------------------------------

    /// 边缘 resize 手柄（ui-style.md §8.3：8 区域命中，drag_started 当帧发
    /// BeginResize；官方 custom_window_frame 范例 0.37.0 无 resize 代码，自实现）。
    /// **每条手柄一个独立 Foreground 层 child Ui**——三个坑都是实机踩出来的：
    /// ① 根 Ui 直接 allocate 破坏 Panel 布局（2026-11-14 整窗黑屏）；
    /// ② `Area` 在 interactable 默认开时给整个包围盒注册隐式 click widget，而 8 条
    ///    手柄的包围盒=全窗口 → 全窗口点击被吞；
    /// ③ egui 0.37 每个 child Ui 都会把自身 max_rect 注册为 hover widget（`Ui::new`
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
            let resp = band_ui
                .allocate_rect(rect, Sense::click_and_drag())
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
                let drag = ui.interact(
                    rect,
                    ui.scope_id().with("titlebar-drag"),
                    Sense::click_and_drag(),
                );
                if drag.drag_started_by(egui::PointerButton::Primary) {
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
                if caption_button_at(
                    ui,
                    egui::Rect::from_min_size(egui::pos2(x, top), Vec2::new(bw, bh)),
                    icon::CAPTION_CLOSE,
                    10.0,
                    p.danger_press,
                    true,
                )
                .clicked()
                {
                    ctx.send_viewport_cmd(ViewportCommand::Close);
                }
                x -= bw;
                // □/还原
                let max_glyph = if maximized {
                    icon::CAPTION_RESTORE
                } else {
                    icon::CAPTION_MAX
                };
                if caption_button_at(
                    ui,
                    egui::Rect::from_min_size(egui::pos2(x, top), Vec2::new(bw, bh)),
                    max_glyph,
                    10.0,
                    p.hover_bg,
                    false,
                )
                .clicked()
                {
                    ctx.send_viewport_cmd(ViewportCommand::Maximized(!maximized));
                }
                x -= bw;
                // ─
                if caption_button_at(
                    ui,
                    egui::Rect::from_min_size(egui::pos2(x, top), Vec2::new(bw, bh)),
                    icon::CAPTION_MIN,
                    10.0,
                    p.hover_bg,
                    false,
                )
                .clicked()
                {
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
                if caption_button_at(
                    ui,
                    egui::Rect::from_min_size(egui::pos2(x, top), Vec2::new(bw, bh)),
                    glyph,
                    13.0,
                    p.hover_bg,
                    false,
                )
                .clicked()
                {
                    let target = match pref {
                        ThemePref::Dark => ThemePref::Light,
                        ThemePref::Light | ThemePref::System => ThemePref::Dark,
                    };
                    // 视图侧立即应用 + 异步持久化（settings patch 语义）
                    theme::apply_preference(&ctx, to_theme_preference(target));
                    self.applied_theme = target;
                    let mut s = self.app.read_state().settings.clone();
                    s.theme = target;
                    let app = self.app.clone();
                    let err = self.last_error.clone();
                    self.spawn(async move {
                        if let Err(e) = app.update_settings(s).await {
                            *err.lock().expect("last_error") =
                                Some(format!("保存主题设置失败: {e}"));
                        }
                    });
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
            .exact_size(300.0)
            .frame(egui::Frame::new().fill(p.window_bg))
            .show(ui, |ui| {
                ui.add_space(8.0);

                // 系统 hosts 固定行（与条目行同壳；选中态跟随只读视图）
                let sys_resp =
                    fixed_list_row(ui, icon::MONITOR, "系统 hosts", self.show_system_hosts);
                if sys_resp.clicked() {
                    self.show_system_hosts = true;
                    if self.system_hosts_cache.lock().expect("sys_hosts").is_none() {
                        self.load_system_hosts();
                    }
                }
                ui.add_space(6.0);

                // 工具行：+ 新增 / 导入 / 导出（§8.4/§8.5）
                ui.horizontal(|ui| {
                    if ui
                        .add(egui::Button::new(icon_label(icon::ADD, "新增", 13.0)))
                        .clicked()
                    {
                        self.open_edit_dialog(None);
                    }
                    if ui
                        .add(egui::Button::new(icon_label(icon::IMPORT, "导入", 13.0)))
                        .clicked()
                    {
                        self.start_import();
                    }
                    if ui
                        .add(egui::Button::new(icon_label(icon::DOWNLOAD, "导出", 13.0)))
                        .clicked()
                    {
                        self.show_export = true;
                    }
                });
                ui.add_space(4.0);

                // 过滤框（仅作用于条目行；两卡片常驻 §8.4）
                let filter_resp = ui.add(
                    egui::TextEdit::singleline(&mut self.filter)
                        .hint_text(icon_label(icon::SEARCH, "过滤：标题/内容/url", 13.0))
                        .desired_width(ui.available_width()),
                );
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
                ui.add_space(4.0);

                // 条目行（快照，锁外渲染）
                let f = self.filter.trim().to_lowercase();
                let entries: Vec<Entry> = self
                    .app
                    .read_state()
                    .entries
                    .iter()
                    .filter(|e| f.is_empty() || self.matches_filter(e, &f))
                    .cloned()
                    .collect();
                let shown = entries.len();
                let total = self.app.read_state().entries.len();

                // 底部设置行让位：ScrollArea 限高（4=行前间距 34=设置行高 8=行后间距，
                // 与下方 add_space(4)+fixed_list_row+add_space(8) 共用同一账目）
                let scroll_h = (ui.available_height() - 4.0 - 34.0 - 8.0).max(60.0);
                egui::ScrollArea::vertical()
                    .auto_shrink(false)
                    .max_height(scroll_h)
                    .show(ui, |ui| {
                        ui.spacing_mut().item_spacing.y = 2.0;
                        for entry in &entries {
                            self.draw_entry_row(ui, entry);
                        }
                        if shown == 0 {
                            ui.colored_label(p.text_muted, "无匹配条目");
                        } else if !f.is_empty() {
                            ui.weak(format!("{shown}/{total} 条"));
                        }
                    });

                // 设置固定行（§8.4 底部常驻，与条目行同壳）
                ui.add_space(4.0);
                let set_resp = fixed_list_row(ui, icon::SETTINGS, "设置", false);
                if set_resp.clicked() {
                    self.show_settings = true;
                }
                ui.add_space(8.0);
            });
    }

    /// 条目行 `[类型图标][标题] ··· [✏][🗑][开关]`（§8.4/§8.5）；
    /// 选中 = Win11 ListView：淡 accent 底 + 左缘 3px accent 竖条。
    /// 绘制序：先整行 allocate 取 hover → 画底/条 → 再画内容（后画会盖字）
    fn draw_entry_row(&mut self, ui: &mut egui::Ui, entry: &Entry) {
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
        // 内容画在底色之上（独立子 UI，边界内缩=inner_margin）
        let mut switch_clicked = false;
        let mut edit_clicked = false;
        let mut delete_clicked = false;
        let mut child = ui.new_child(egui::UiBuilder::new().max_rect(rect));
        child.horizontal(|ui| {
            ui.horizontal(|ui| {
                ui.add_space(10.0);
                let glyph = match entry.kind {
                    EntryKind::Remote => icon::GLOBE,
                    EntryKind::Local => icon::PAGE,
                };
                ui.label(icon_label(glyph, "", 13.0).color(p.text_secondary));
                ui.label(
                    egui::RichText::new(&entry.title)
                        .size(14.0)
                        .color(p.text_primary),
                );
                // 右侧动作区：✏ 🗑 开关（行内容短，spacer 右对齐安全）
                let actions_w = 26.0 + 26.0 + 46.0 + 6.0 + 10.0;
                ui.add_space((ui.available_width() - actions_w).max(0.0));
                if icon_button(ui, icon::EDIT, 14.0, "编辑配置").clicked() {
                    edit_clicked = true;
                }
                if icon_button(ui, icon::DELETE, 14.0, "删除条目（不可恢复）").clicked() {
                    delete_clicked = true;
                }
                let mut on = entry.on;
                let sw = theme::toggle_switch(ui, &mut on);
                if sw.changed() {
                    switch_clicked = true;
                }
                ui.add_space(10.0);
            });
        });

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
            if self.selected_id.as_deref() != Some(id.as_str()) {
                // 切换条目前 flush 当前编辑稿（§8.5 强制落盘触发集）
                if let Some(prev) = self.selected_id.clone() {
                    self.flush_local_edit(&prev);
                }
                self.selected_id = Some(id);
                self.show_system_hosts = false;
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
        self.delete_confirm = Some(DeleteConfirm {
            id: e.id.clone(),
            title: e.title.clone(),
            in_flight: false,
            error: None,
        });
    }

    /// 异步读系统 hosts（只读视图数据；结果进缓存 + 重绘）
    fn load_system_hosts(&self) {
        let cache = self.system_hosts_cache.clone();
        let err = self.last_error.clone();
        self.spawn(async move {
            let r =
                tokio::task::spawn_blocking(|| std::fs::read_to_string(crate::store::hosts_path()))
                    .await;
            match r {
                Ok(Ok(s)) => *cache.lock().expect("sys_hosts") = Some(s),
                Ok(Err(e)) => {
                    *err.lock().expect("last_error") = Some(format!("读取系统 hosts 失败: {e}"));
                }
                Err(e) => {
                    *err.lock().expect("last_error") = Some(format!("读取任务失败: {e}"));
                }
            }
        });
    }

    /// 导入入口（§8.5）：rfd 选文件 → 读字节 → 10MB/UTF-8 守卫 →（UI 线程）parse_import
    fn start_import(&mut self) {
        let err = self.last_error.clone();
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
                    *err.lock().expect("last_error") = Some(format!("导入失败: {e}"));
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
        e.title.to_lowercase().contains(f)
            || e.content.to_lowercase().contains(f)
            || e.url.as_deref().unwrap_or("").to_lowercase().contains(f)
    }

    // ------------------------------------------------------------------
    // 编辑区（CentralPanel）
    // ------------------------------------------------------------------

    fn draw_editor(&mut self, ui: &mut egui::Ui) {
        egui::CentralPanel::default().show(ui, |ui| {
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

    /// local 编辑器（§8.5 自动生效）：行号列 + 可编辑正文（单 ScrollArea 内并排，
    /// 防错位三硬约束见 §8.4）；标题行状态徽章 …/✓/✗
    fn draw_local_editor(&mut self, ui: &mut egui::Ui, entry: &Entry) {
        let p = theme::palette(ui.ctx().theme());
        // 草稿惰性初始化 + 外部变更跟随（评审：MCP 改文后 UI 草稿不得误报 dirty）
        {
            let draft = self.drafts.entry(entry.id.clone()).or_insert(LocalDraft {
                text: entry.content.clone(),
                base: entry.content.clone(),
            });
            if draft.text == draft.base && draft.base != entry.content {
                // 用户没改过，外部已更新 → 跟随
                *draft = LocalDraft {
                    text: entry.content.clone(),
                    base: entry.content.clone(),
                };
            }
        }

        // 标题行：图标 + 标题 + 状态徽章
        ui.horizontal(|ui| {
            ui.label(icon_label(icon::PAGE, "", 15.0).color(p.text_secondary));
            ui.heading(&entry.title);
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
            ui.weak("正文自动生效，无需保存");
        });
        ui.separator();

        let mut changed_this_frame = false;
        let edit_height = (ui.available_height() - 28.0).max(120.0);
        let text_id = Id::unique(("local-edit", entry.id.as_str()));
        egui::ScrollArea::both()
            .auto_shrink(false)
            .max_height(edit_height)
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    // 行号列（单 ScrollArea 内并排；item_spacing.y=0，顶部补偿
                    // TextEdit frame inner_margin；wrap Extend 防逻辑行≠视觉行）
                    let line_count = self
                        .drafts
                        .get(&entry.id)
                        .map(|d| d.text.lines().count())
                        .unwrap_or(1)
                        .max(1);
                    const MAX_LINES: usize = 5000;
                    let shown_lines = line_count.min(MAX_LINES);
                    egui::Frame::new()
                        .inner_margin(egui::Margin::same(6))
                        .show(ui, |ui| {
                            ui.spacing_mut().item_spacing.y = 0.0;
                            ui.set_min_width(34.0);
                            let mut job = egui::text::LayoutJob::default();
                            for i in 1..=shown_lines {
                                if i > 1 {
                                    job.text.push('\n');
                                }
                                job.append(
                                    &format!("{i:>3}"),
                                    0.0,
                                    egui::TextFormat::simple(
                                        egui::FontId::monospace(13.0),
                                        p.text_muted,
                                    ),
                                );
                            }
                            ui.label(job);
                        });
                    if let Some(draft) = self.drafts.get_mut(&entry.id) {
                        let mut no_wrap = |ui: &egui::Ui, text: &dyn egui::TextBuffer, _w: f32| {
                            let mut job = egui::text::LayoutJob::simple(
                                text.as_str().to_owned(),
                                egui::FontId::monospace(13.0),
                                p.text_primary,
                                f32::INFINITY,
                            );
                            job.wrap = egui::text::TextWrapping::no_max_width();
                            ui.fonts_mut(|f| f.layout_job(job))
                        };
                        let resp = egui::TextEdit::multiline(&mut draft.text)
                            .id(text_id)
                            .code_editor()
                            .layouter(&mut no_wrap)
                            .desired_width(ui.available_width())
                            .show(ui)
                            .response;
                        changed_this_frame = resp.changed();
                    }
                });
            });
        Self::draw_editor_footer(
            ui,
            &self
                .drafts
                .get(&entry.id)
                .map(|d| d.text.clone())
                .unwrap_or_default(),
        );

        if changed_this_frame {
            // 用户已输入：外部变更跟随失效（base 语义）——以当前输入为准
            if let Some(draft) = self.drafts.get_mut(&entry.id) {
                draft.base = draft.text.clone();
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
        // RTL 布局：先加的在右——刷新钮贴右缘，标题组靠左（Modal 头部同款已验证）
        ui.with_layout(egui::Layout::right_to_left(egui::Align::TOP), |ui| {
            if icon_button(ui, icon::REFRESH, 14.0, "立即刷新（写入缓存）").clicked() {
                refresh_clicked = true;
            }
            readonly_badge(ui);
            ui.add_space(4.0);
            ui.heading(&entry.title);
            ui.label(icon_label(icon::GLOBE, "", 15.0).color(p.text_secondary));
        });
        ui.separator();

        egui::ScrollArea::vertical()
            .auto_shrink(false)
            .max_height(ui.available_height() - 28.0)
            .show(ui, |ui| Self::draw_hosts_code_view(ui, &entry.content));
        Self::draw_editor_footer(ui, &entry.content);

        if refresh_clicked {
            let app = self.app.clone();
            let err = self.last_error.clone();
            let id = entry.id.clone();
            self.spawn(async move {
                if let Err(e) = crate::remote::refresh_entry_and_apply(&app, &app.client, &id).await
                {
                    *err.lock().expect("last_error") = Some(format!("刷新 remote 条目失败: {e}"));
                }
            });
        }
    }

    /// 编辑区底部小字「N 行 · X B」（§8.4）
    fn draw_editor_footer(ui: &mut egui::Ui, content: &str) {
        let p = theme::palette(ui.ctx().theme());
        // 显式下移到底（egui 0.37 with_layout child 在部分容器内不渲染——绕过留痕）
        ui.add_space((ui.available_height() - 20.0).max(0.0));
        ui.label(
            egui::RichText::new(format!(
                "{} 行 · {} B",
                content.lines().count(),
                content.len()
            ))
            .size(12.0)
            .color(p.text_muted),
        );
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
                ui.label(theme::hosts_line_job(line, p));
            });
        }
        let total = content.lines().count();
        if total == 0 {
            ui.colored_label(p.text_muted, "（空）");
        } else if total > MAX_LINES {
            ui.weak(format!("（仅渲染前 {MAX_LINES} 行，共 {total} 行）"));
        }
    }

    /// 「系统 hosts」只读视图：标题行（图标+标题+只读徽章+右缘刷新图标钮）与
    /// remote 编辑器标题行同构降噪（§8.4：只读徽章统一、刷新=纯图标钮全视图统一）
    fn draw_system_hosts_view(&mut self, ui: &mut egui::Ui) {
        let p = theme::palette(ui.ctx().theme());
        // RTL 布局：先加的在右——刷新钮贴右缘，标题组靠左（remote 标题行同款）
        ui.with_layout(egui::Layout::right_to_left(egui::Align::TOP), |ui| {
            if icon_button(ui, icon::REFRESH, 14.0, "重新读取系统 hosts").clicked() {
                self.load_system_hosts();
            }
            readonly_badge(ui);
            ui.add_space(4.0);
            ui.heading("系统 hosts");
            ui.label(icon_label(icon::MONITOR, "", 15.0).color(p.text_secondary));
        });
        ui.separator();

        let cache = self.system_hosts_cache.lock().expect("sys_hosts").clone();
        match cache {
            None => {
                self.load_system_hosts();
                ui.centered_and_justified(|ui| {
                    ui.colored_label(p.text_muted, "加载中…");
                });
            }
            Some(content) => {
                egui::ScrollArea::vertical()
                    .auto_shrink(false)
                    .max_height(ui.available_height() - 28.0) // 与 remote 视图同账目（同构）
                    .show(ui, |ui| Self::draw_hosts_code_view(ui, &content));
                Self::draw_editor_footer(ui, &content);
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
            ui.horizontal(|ui| {
                let st = app.read_state();
                match &st.apply_status {
                    Some(a) if a.ok => {
                        let time = chrono::DateTime::from_timestamp_millis(a.at_ms)
                            .map(|t| {
                                t.with_timezone(&chrono::Local)
                                    .format("%H:%M:%S")
                                    .to_string()
                            })
                            .unwrap_or_default();
                        let mut text = format!(
                            "✓ 已应用 {time} · {}B · 遗留区块剥离:{}",
                            a.bytes_written, a.legacy_stripped
                        );
                        if a.invalid_lines > 0 {
                            text.push_str(&format!(" · 可疑行:{}", a.invalid_lines));
                        }
                        ui.label(text);
                        if let Some(err) = &a.post_cmd_error {
                            ui.colored_label(p.warning, format!("后置命令 ✗ {err}"));
                        }
                    }
                    Some(a) => {
                        ui.colored_label(
                            p.danger,
                            format!("✗ apply 失败: {}", a.error.as_deref().unwrap_or("未知错误")),
                        );
                    }
                    None => {
                        ui.colored_label(p.text_muted, "尚未应用过");
                    }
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
                ui.separator();
                if let Some(err) = &st.hotkey_error {
                    ui.colored_label(p.warning, format!("热键 ✗ {err}"));
                }
                ui.separator();
                if elevated {
                    ui.colored_label(p.success, "提权 ✓");
                } else {
                    ui.colored_label(p.warning, "未提权（写 hosts 会失败）");
                }
                drop(st);
                if let Some(err) = last_error.lock().expect("last_error").as_ref() {
                    ui.separator();
                    ui.colored_label(p.danger, err.clone());
                }
                if let Some(info) = last_info.lock().expect("last_info").as_ref() {
                    ui.separator();
                    ui.colored_label(p.accent, info.clone());
                }
            });
        });
    }

    // ------------------------------------------------------------------
    // 弹窗（egui 0.37 Modal：居中 + 自带背景压暗；should_close 统一处理
    // 点外部/Esc，ui-style.md §8.5——勿手写 Window+遮罩旧方案）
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
            ui.set_min_width(420.0);
            ui.heading(modal_title);
            ui.separator();

            // 标题
            ui.horizontal(|ui| {
                ui.label("标题：");
                ui.add(
                    egui::TextEdit::singleline(&mut dlg.title)
                        .desired_width(300.0)
                        .hint_text("必填"),
                );
            });
            // 类型（新建可选；编辑只读徽章——创建后不可改，§8.5）
            ui.horizontal(|ui| {
                ui.label("类型：");
                if creating {
                    if seg_button(ui, "local", Some(icon::PAGE), dlg.kind == EntryKind::Local)
                        .clicked()
                    {
                        dlg.kind = EntryKind::Local;
                    }
                    if seg_button(
                        ui,
                        "remote",
                        Some(icon::GLOBE),
                        dlg.kind == EntryKind::Remote,
                    )
                    .clicked()
                    {
                        dlg.kind = EntryKind::Remote;
                    }
                } else {
                    let (name, glyph) = match dlg.kind {
                        EntryKind::Local => ("local", icon::PAGE),
                        EntryKind::Remote => ("remote", icon::GLOBE),
                    };
                    ui.label(icon_label(glyph, "", 12.0).color(p.text_secondary));
                    ui.weak(format!("{name}（创建后不可改）"));
                }
            });
            // URL / 刷新间隔（仅 remote）
            if dlg.kind == EntryKind::Remote {
                ui.horizontal(|ui| {
                    ui.label("URL：");
                    ui.add(
                        egui::TextEdit::singleline(&mut dlg.url)
                            .desired_width(300.0)
                            .hint_text("https://…"),
                    );
                });
                ui.horizontal(|ui| {
                    ui.label("刷新间隔：");
                    egui::ComboBox::from_id_salt("interval-combo")
                        .selected_text(interval_selected_text(
                            dlg.interval,
                            &dlg.interval_custom_label,
                        ))
                        .width(200.0)
                        .show_ui(ui, |ui| {
                            // 非预设旧值置顶展示（不静默改数据，§8.2）
                            if let Some(label) = &dlg.interval_custom_label {
                                if ui.selectable_label(true, label.clone()).clicked() {
                                    // 保持原值不变
                                }
                            }
                            for c in IntervalChoice::PRESETS {
                                if ui
                                    .selectable_label(dlg.interval == c.secs(), c.label())
                                    .clicked()
                                {
                                    dlg.interval = c.secs();
                                    dlg.interval_custom_label = None;
                                }
                            }
                        });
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
                    ui.label("上次刷新：");
                    ui.weak(time);
                });
            }
            // 校验红字
            if let Some(err) = &dlg.error {
                ui.colored_label(p.danger, err);
            }
            ui.separator();
            ui.horizontal(|ui| {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::TOP), |ui| {
                    if ui.add(theme::primary_button(ui, "保存")).clicked() {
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
                    if ui.button("取消").clicked() {
                        ui.close();
                    }
                });
            });
        });
        let mut close = res.should_close();
        if let Some((title, kind, url, interval)) = save {
            if let Some(id) = &dlg.edit_id {
                // 编辑：部分更新（title 通吃；url/interval 仅 remote——
                // update_entry 内部校验并处理 url 变更清 last_refresh_ms）
                let app = self.app.clone();
                let err = self.last_error.clone();
                let id = id.clone();
                let t = Some(title);
                let u = (kind == EntryKind::Remote).then_some(url);
                let i = (kind == EntryKind::Remote).then_some(interval).flatten();
                self.spawn(async move {
                    if let Err(e) = app.update_entry(&id, t, u, i).await {
                        *err.lock().expect("last_error") = Some(format!("更新条目失败: {e}"));
                    }
                });
            } else {
                // 新建：GUI 默认 on=true（新建即生效，§8.5）；MCP 保持 on=false
                let app = self.app.clone();
                let err = self.last_error.clone();
                let pending_select = self.pending_select.clone();
                let u = if kind == EntryKind::Remote {
                    Some(url)
                } else {
                    None
                };
                self.spawn(async move {
                    match app.add_entry(title, kind, None, u, interval, true).await {
                        Ok(entry) => {
                            *pending_select.lock().expect("pending_select") = Some(entry.id);
                        }
                        Err(e) => {
                            *err.lock().expect("last_error") = Some(format!("新增条目失败: {e}"));
                        }
                    }
                });
            }
            close = true;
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
        let mut confirm = false;
        let res = egui::Modal::new(Id::unique("delete-confirm")).show(ui.ctx(), |ui| {
            ui.set_min_width(320.0);
            ui.heading("删除条目");
            ui.separator();
            ui.label(format!("确定删除「{}」？", d.title));
            ui.colored_label(p.danger, "删除后不可恢复。");
            if let Some(err) = &d.error {
                ui.colored_label(p.danger, format!("删除失败：{err}"));
            }
            ui.separator();
            ui.horizontal(|ui| {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::TOP), |ui| {
                    if ui
                        .add_enabled(
                            !d.in_flight,
                            egui::Button::new(egui::RichText::new("删除").color(p.accent_fg))
                                .fill(p.danger),
                        )
                        .clicked()
                    {
                        confirm = true;
                    }
                    if ui.button("取消").clicked() {
                        ui.close();
                    }
                });
            });
        });
        if confirm {
            d.in_flight = true;
            d.error = None;
            let app = self.app.clone();
            let err = self.last_error.clone();
            let result = self.delete_result.clone();
            let id = d.id.clone();
            self.spawn(async move {
                match app.delete_entry(&id).await {
                    Ok(_) => {
                        *result.lock().expect("delete_result") = Some((id, None));
                    }
                    Err(e) => {
                        *err.lock().expect("last_error") = Some(format!("删除条目失败: {e}"));
                        *result.lock().expect("delete_result") = Some((id, Some(e.to_string())));
                    }
                }
            });
        }
        if res.should_close() && !confirm {
            self.delete_confirm = None;
            return;
        }
        self.delete_confirm = Some(d);
    }

    fn draw_import_dialog(&mut self, ui: &mut egui::Ui) {
        let Some(parse) = self.import_preview.take() else {
            return;
        };
        let p = theme::palette(ui.ctx().theme());
        let mut confirm = false;
        let res = egui::Modal::new(Id::unique("import-preview")).show(ui.ctx(), |ui| {
            ui.set_min_width(460.0);
            ui.heading("确认导入");
            ui.separator();
            for w in &parse.warnings {
                ui.colored_label(p.warning, w);
            }
            if parse.invalid_count > 0 {
                ui.weak(format!(
                    "另有 {} 条不合法条目已剔除，不导入。",
                    parse.invalid_count
                ));
            }
            ui.weak(format!("共 {} 条：", parse.entries.len()));
            egui::ScrollArea::vertical()
                .max_height(220.0)
                .show(ui, |ui| {
                    for e in &parse.entries {
                        let kind = match e.kind {
                            EntryKind::Local => "local",
                            EntryKind::Remote => "remote",
                        };
                        ui.label(format!("· {}（{kind}）", e.title));
                    }
                });
            ui.separator();
            ui.horizontal(|ui| {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::TOP), |ui| {
                    if ui
                        .add_enabled(
                            !parse.entries.is_empty(),
                            theme::primary_button(ui, "确认导入"),
                        )
                        .clicked()
                    {
                        confirm = true;
                    }
                    if ui.button("取消").clicked() {
                        ui.close();
                    }
                });
            });
        });
        if confirm {
            let app = self.app.clone();
            let err = self.last_error.clone();
            let info = self.last_info.clone();
            let entries = parse.entries.clone();
            self.spawn(async move {
                match app.import_entries(entries).await {
                    Ok(report) if report.ok => {
                        *info.lock().expect("last_info") = Some("导入完成并已应用".to_string());
                    }
                    Ok(report) => {
                        *err.lock().expect("last_error") = Some(format!(
                            "导入落盘失败: {}",
                            report.error.unwrap_or_else(|| "未知错误".into())
                        ));
                    }
                    Err(e) => {
                        *err.lock().expect("last_error") = Some(format!("导入失败: {e}"));
                    }
                }
            });
        }
        if res.should_close() && !confirm {
            self.import_preview = None;
            return;
        }
        self.import_preview = Some(parse);
    }

    // ------------------------------------------------------------------
    // 导出（v0.2 机制保留）
    // ------------------------------------------------------------------

    fn draw_export_window(&mut self, ui: &mut egui::Ui) {
        let mut open = self.show_export;
        let mut export_kind: Option<&'static str> = None;
        egui::Window::new("导出")
            .open(&mut open)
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
                ui.weak("导出文件写到对话框选定路径。");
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
                                    *err.lock().expect("last_error") =
                                        Some(format!("导出序列化失败: {e:#}"));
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
                                *err.lock().expect("last_error") = Some(e);
                            }
                            Ok(Err(e)) => {
                                *err.lock().expect("last_error") = Some(format!("导出失败: {e}"));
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
        err: Arc<StdMutex<Option<String>>>,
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
                *err.lock().expect("last_error") = Some(format!("导出失败: {e:#}"));
            }
            Err(e) => {
                *err.lock().expect("last_error") = Some(format!("导出任务失败: {e}"));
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
            let mcp_status_text = {
                let st = self.app.read_state();
                match (&st.mcp_status.error, st.mcp_status.running) {
                    (Some(_), _) => "错误（见状态栏）".to_string(),
                    (None, true) => format!(":{} 运行中", st.mcp_status.port),
                    (None, false) => "已停止".to_string(),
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
                                .size(12.0)
                                .color(p.text_secondary),
                        );
                    });
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::TOP), |ui| {
                        if ui
                            .add(egui::Button::new(icon_label(icon::CLOSE, "", 12.0)).frame(false))
                            .clicked()
                        {
                            ui.close();
                        }
                    });
                });
                ui.add_space(6.0);

                // 外观（Win11 设置样式：节标题 + 满宽卡片，行=左标签右控件）
                ui.label(
                    egui::RichText::new("外观")
                        .size(12.0)
                        .color(p.text_secondary),
                );
                card_frame(ui.ctx().theme()).show(ui, |ui| {
                    ui.set_min_width(476.0); // 卡片满宽=弹窗内容500-卡片内距24
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::TOP), |ui| {
                        // RTL：先加的在右——分段选择器贴右缘，标签居左（§8.6/§8.2 组件复用）；
                        // 值守卫：点已激活段不发起无谓保存（update_settings 虽 diff-aware，
                        // UI 层就不发起）
                        let click = seg_button(ui, "跟随系统", None, s.theme == ThemePref::System)
                            .clicked();
                        if click && s.theme != ThemePref::System {
                            s.theme = ThemePref::System;
                            changed = true;
                            immediate_theme = Some(s.theme);
                        }
                        let click =
                            seg_button(ui, "浅色", None, s.theme == ThemePref::Light).clicked();
                        if click && s.theme != ThemePref::Light {
                            s.theme = ThemePref::Light;
                            changed = true;
                            immediate_theme = Some(s.theme);
                        }
                        let click =
                            seg_button(ui, "深色", None, s.theme == ThemePref::Dark).clicked();
                        if click && s.theme != ThemePref::Dark {
                            s.theme = ThemePref::Dark;
                            changed = true;
                            immediate_theme = Some(s.theme);
                        }
                        ui.label("界面配色");
                    });
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::TOP), |ui| {
                        // 预设下拉（§8.6）：80/100/125/150/175/200%，自定义兜底
                        let preset = [0.8f32, 1.0, 1.25, 1.5, 1.75, 2.0];
                        let is_custom = !preset.contains(&s.ui_font_scale);
                        let pct = |v: f32| format!("{}%", (v * 100.0).round() as i32);
                        let selected = if is_custom {
                            format!("自定义 {}", pct(s.ui_font_scale))
                        } else {
                            pct(s.ui_font_scale)
                        };
                        egui::ComboBox::from_id_salt("font-scale-combo")
                            .selected_text(selected)
                            .width(160.0)
                            .show_ui(ui, |ui| {
                                if is_custom {
                                    let cur = s.ui_font_scale;
                                    let _ =
                                        ui.selectable_label(true, format!("自定义 {}", pct(cur)));
                                }
                                for v in preset {
                                    if ui.selectable_label(s.ui_font_scale == v, pct(v)).clicked() {
                                        s.ui_font_scale = v;
                                        changed = true;
                                        immediate_scale = Some(v);
                                    }
                                }
                            });
                        ui.label("界面字号");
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
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::TOP), |ui| {
                        // 开关行：开关贴右缘、标签居左（§8.6 表「开关」= ToggleSwitch）；
                        // 整行可点（Win11 设置行惯例）——label 点击=翻转开关
                        if theme::toggle_switch(ui, &mut s.flush_dns_after_apply).changed() {
                            changed = true;
                        }
                        if ui
                            .add(egui::Label::new("写入后自动刷新 DNS").sense(egui::Sense::click()))
                            .clicked()
                        {
                            s.flush_dns_after_apply = !s.flush_dns_after_apply;
                            changed = true;
                        }
                    });
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::TOP), |ui| {
                        let mut buf = s.post_apply_cmd.clone().unwrap_or_default();
                        let resp = ui.add(
                            egui::TextEdit::singleline(&mut buf)
                                .hint_text("如 taskkill /IM chrome.exe /F（可留空）")
                                .desired_width(280.0),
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
                        ui.label("apply 后置命令");
                    });
                    ui.label(
                        egui::RichText::new("apply 成功后后台执行 cmd /C；失败在状态栏显式提示")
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
                    ui.colored_label(
                        if mcp_status_text.contains("运行中") {
                            p.success
                        } else {
                            p.text_muted
                        },
                        mcp_status_text,
                    );
                });
                card_frame(ui.ctx().theme()).show(ui, |ui| {
                    ui.set_min_width(476.0); // 卡片满宽=弹窗内容500-卡片内距24
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::TOP), |ui| {
                        // 整行可点：label 点击=翻转开关（Win11 设置行惯例）
                        if theme::toggle_switch(ui, &mut s.mcp_enabled).changed() {
                            changed = true;
                        }
                        if ui
                            .add(
                                egui::Label::new("启动 MCP server（仅 127.0.0.1）")
                                    .sense(egui::Sense::click()),
                            )
                            .clicked()
                        {
                            s.mcp_enabled = !s.mcp_enabled;
                            changed = true;
                        }
                    });
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::TOP), |ui| {
                        if ui
                            .add(egui::DragValue::new(&mut s.mcp_port).range(1024..=65535))
                            .changed()
                        {
                            changed = true;
                        }
                        ui.label("端口");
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
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::TOP), |ui| {
                        // 整行可点：label 点击=翻转开关（Win11 设置行惯例）
                        if theme::toggle_switch(ui, &mut s.autostart).changed() {
                            changed = true;
                        }
                        if ui
                            .add(
                                egui::Label::new("开机自启（schtasks）")
                                    .sense(egui::Sense::click()),
                            )
                            .clicked()
                        {
                            s.autostart = !s.autostart;
                            changed = true;
                        }
                    });
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::TOP), |ui| {
                        if theme::toggle_switch(ui, &mut s.hotkey_enabled).changed() {
                            changed = true;
                        }
                        if ui
                            .add(
                                egui::Label::new("全局热键唤起 Alt+Shift+S")
                                    .sense(egui::Sense::click()),
                            )
                            .clicked()
                        {
                            s.hotkey_enabled = !s.hotkey_enabled;
                            changed = true;
                        }
                    });
                    if elevated {
                        ui.colored_label(p.success, "权限：管理员（可写系统 hosts）");
                    } else {
                        ui.colored_label(
                            p.warning,
                            "权限：未提权（写 hosts 会失败，开机自启需提权）",
                        );
                    }
                });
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
                        *err.lock().expect("last_error") = Some(format!("保存设置失败: {e}"));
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

/// Win11 标题栏 caption 按钮（绝对坐标命中区；hover 底色，close 用 danger_press）。
/// 标题栏禁用布局式定位（new_child 的 available_width 无限值 / with_layout child
/// 不渲染两条老坑，ui-style.md §8.3 实现留痕），统一绝对坐标
fn caption_button_at(
    ui: &mut egui::Ui,
    rect: egui::Rect,
    glyph: char,
    size: f32,
    hover_fill: egui::Color32,
    is_close: bool,
) -> egui::Response {
    let resp = ui.allocate_rect(rect, Sense::click());
    let p = theme::palette(ui.ctx().theme());
    let painter = ui.painter_at(rect);
    if resp.hovered() {
        painter.rect_filled(rect, egui::CornerRadius::ZERO, hover_fill);
    } else if resp.is_pointer_button_down_on() {
        painter.rect_filled(
            rect,
            egui::CornerRadius::ZERO,
            hover_fill.gamma_multiply(0.6),
        );
    }
    let text_color = if is_close && resp.hovered() {
        p.accent_fg
    } else {
        p.text_primary
    };
    painter.text(
        rect.center(),
        egui::Align2::CENTER_CENTER,
        glyph.to_string(),
        egui::FontId::proportional(size),
        text_color,
    );
    resp.widget_info(|| egui::WidgetInfo::new(egui::Role::Button));
    resp
}

/// 行内小图标按钮（✏ 🗑 等）
fn icon_button(ui: &mut egui::Ui, glyph: char, size: f32, tip: &str) -> egui::Response {
    let btn = egui::Button::new(theme::icon_text(glyph, size))
        .frame(false)
        .min_size(Vec2::new(26.0, 26.0));
    ui.add(btn).on_hover_text(tip)
}

/// 分段选择器按钮（新建条目类型/设置弹窗配色三选，§8.2/§8.5/§8.6）；
/// 无图标语义的段传 None（纯文本，不强加图标）
fn seg_button(ui: &mut egui::Ui, text: &str, glyph: Option<char>, active: bool) -> egui::Response {
    let p = theme::palette(ui.ctx().theme());
    let color = if active { p.accent_fg } else { p.text_primary };
    let label = match glyph {
        Some(g) => icon_label(g, text, 13.0).color(color),
        None => egui::RichText::new(text).size(13.0).color(color),
    };
    let btn = egui::Button::new(label)
        .fill(if active { p.accent } else { p.hover_bg })
        .stroke(egui::Stroke::NONE)
        .corner_radius(egui::CornerRadius::same(4));
    ui.add(btn)
}

/// 刷新间隔下拉的选中文案（非预设旧值 → 「自定义 N 秒」§8.2）
fn interval_selected_text(secs: Option<u64>, custom_label: &Option<String>) -> String {
    if let Some(l) = custom_label {
        return l.clone();
    }
    match IntervalChoice::from_secs(secs) {
        Some(c) => c.label().to_string(),
        None => match secs {
            Some(s) => format!("自定义 {s} 秒"),
            None => "关闭（不自动刷新）".to_string(),
        },
    }
}

impl eframe::App for UiApp {
    /// 每帧调用（窗口隐藏时也会被调用）——托盘轮询、设置防抖、自动生效防抖、
    /// 关窗拦截、字号缩放、热键消费
    fn logic(&mut self, ctx: &Context, _frame: &mut eframe::Frame) {
        self.poll_tray_events(ctx);
        self.sync_tray_if_needed();
        self.flush_pending_settings();
        self.tick_auto_apply();
        self.poll_delete_result();
        self.poll_pending_select();
        self.poll_import_parse();

        // 字号缩放：zoom_factor 与 native DPI 叠乘（egui: ppp = zoom_factor ×
        // native_pixels_per_point），DPI 变化由 egui-winit 自动管理
        let scale = self.app.read_state().settings.ui_font_scale;
        if (ctx.zoom_factor() - scale).abs() > f32::EPSILON {
            ctx.set_zoom_factor(scale);
        }

        // 主题偏好：state 层只存偏好；变化时应用（热切换）。
        // system 模式的 OS 深浅跟随由 egui 内部处理（双 Style 已各装一份）
        let pref = self.app.read_state().settings.theme;
        if pref != self.applied_theme {
            theme::apply_preference(ctx, to_theme_preference(pref));
            self.applied_theme = pref;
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
        self.draw_import_dialog(ui);
        self.draw_settings_dialog(ui);
        self.draw_export_window(ui);
    }
}
