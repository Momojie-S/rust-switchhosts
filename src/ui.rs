//! eframe 主窗口：左侧条目列表 + 右侧编辑区 + 底部状态栏 + 设置窗口（design.md §10）。
//!
//! eframe 0.37 App 形态：
//! - `logic()`：每帧调用且**窗口隐藏时也会被调用**（`Context::run_logic`）——托盘事件
//!   poll、托盘菜单同步、设置防抖提交、关窗拦截、兜底重绘都放这里，托盘常驻期零 egui pass
//! - `ui()`：仅在需要重绘时调用，收根 `Ui`；Panel/CentralPanel/Window 都挂在其上
//!
//! 交互要点（调研 gui-selection.md §6）：隐藏/唤起只用 `ViewportCommand::Visible`+`Focus`。
//! 并发要点（评审）：开关走 `flip_entry`（state 写锁内原子取反）；设置改动本地 pending
//! 防抖 500ms 合并提交；所有业务失败进 `last_error` 通道在状态栏显式展示（AGENTS §4.4）。

use crate::state::{App, Entry, EntryKind};
use crate::tray::{Tray, TrayAction};
use egui::{Color32, Context, ViewportCommand};
use log::error;
use std::collections::HashMap;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};
use tray_icon::menu::MenuEvent;
use tray_icon::{MouseButton, TrayIconEvent};

/// local 编辑草稿：text 是用户输入，base 是草稿生成时的正文快照——
/// base ≠ 当前正文且 text == base 说明外部改了正文（如 MCP），草稿未被动过则跟随
#[derive(Clone)]
struct LocalDraft {
    text: String,
    base: String,
}

/// remote 设置草稿
#[derive(Clone)]
struct RemoteDraft {
    url: String,
    interval: u64,
    base_url: String,
    base_interval: u64,
}

impl RemoteDraft {
    fn dirty(&self, entry: &Entry) -> bool {
        self.url != entry.url.as_deref().unwrap_or("")
            || self.interval != entry.refresh_interval_sec.unwrap_or(3600)
    }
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
    drafts: HashMap<String, LocalDraft>,
    remote_drafts: HashMap<String, RemoteDraft>,
    show_settings: bool,
    /// 设置窗口 pending（防抖：拖拽端口时每帧都变，合并 500ms 提交一次）
    pending_settings: Option<(crate::state::Settings, Instant)>,
    show_add: bool,
    show_delete_confirm: bool,
    add_draft: AddDraft,
    elevated: bool,
    /// 最近业务错误（apply 失败/刷新失败/设置失败等），状态栏展示（评审 P2 泛化）
    last_error: Arc<StdMutex<Option<String>>>,
    /// 非错误类通知（导出成功等），状态栏蓝色展示
    last_info: Arc<StdMutex<Option<String>>>,
    /// toggle 失败 → muda 菜单勾选已本地翻转而 state 未变 → 强制重建托盘菜单
    tray_dirty_flag: Arc<StdMutex<bool>>,
    /// 左侧列表过滤框（大小写不敏感子串：标题/内容/url；feature-pack-v0.2.md §2.1）
    filter: String,
    /// 全局热键触发标志（win.rs 线程置位，logic() swap 消费）
    hotkey_flag: Arc<std::sync::atomic::AtomicBool>,
    /// 窗口可见性自持（#3655：不依赖 ViewportInfo；热键 toggle 依据）
    window_visible: bool,
    show_trashcan: bool,
    /// 回收站「彻底删除」确认（持有条目 id）
    purge_confirm: Option<String>,
    show_export: bool,
}

#[derive(Default)]
struct AddDraft {
    title: String,
    kind: EntryKind,
    url: String,
    interval: String,
    content: String,
}

impl UiApp {
    pub fn new(app: App, hotkey_flag: Arc<std::sync::atomic::AtomicBool>) -> anyhow::Result<Self> {
        let tray = Tray::new()?;
        let id_map = tray.rebuild_menu(&app);
        let signature = app.entries_signature();
        // 初始选中第一个**活跃**条目（config 可能带回收站数据，评审 P2-5）
        let selected_id = app
            .read_state()
            .entries
            .iter()
            .find(|e| e.active())
            .map(|e| e.id.clone());
        Ok(Self {
            app,
            tray,
            id_map,
            last_signature: signature,
            selected_id,
            drafts: HashMap::new(),
            remote_drafts: HashMap::new(),
            show_settings: false,
            pending_settings: None,
            show_add: false,
            show_delete_confirm: false,
            add_draft: AddDraft {
                kind: EntryKind::Local,
                ..Default::default()
            },
            elevated: crate::win::is_elevated(),
            last_error: Arc::new(StdMutex::new(None)),
            last_info: Arc::new(StdMutex::new(None)),
            tray_dirty_flag: Arc::new(StdMutex::new(false)),
            filter: String::new(),
            hotkey_flag,
            window_visible: true,
            show_trashcan: false,
            purge_confirm: None,
            show_export: false,
        })
    }

    fn spawn<F>(&self, fut: F)
    where
        F: std::future::Future<Output = ()> + Send + 'static,
    {
        self.app.tokio.spawn(fut);
    }

    fn current_entry(&self, id: &str) -> Option<Entry> {
        // 只返回活跃条目（评审 P2-4：MCP 软删当前选中条目后，编辑区不得继续
        // 渲染幽灵条目；draw_editor 拿不到 → selected_id 置空回退选择态）
        self.app
            .read_state()
            .entries
            .iter()
            .find(|e| e.id == id && e.active())
            .cloned()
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

    fn show_window(&mut self, ctx: &Context) {
        ctx.send_viewport_cmd(ViewportCommand::Visible(true));
        ctx.send_viewport_cmd(ViewportCommand::Focus);
        self.window_visible = true;
    }

    fn quit(&self) {
        if let Err(e) = self.app.persist_sync() {
            error!("退出前保存配置失败: {e:#}");
        }
        std::process::exit(0);
    }

    fn spawn_toggle(&self, id: &str, on: bool) {
        let app = self.app.clone();
        let err = self.last_error.clone();
        let dirty = self.tray_dirty_flag.clone();
        let id = id.to_string();
        self.spawn(async move {
            if let Err(e) = app.toggle_entry(&id, on).await {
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
        // 清理已消失条目的草稿（软删条目也清——编辑区不会再显示它）
        let ids: Vec<String> = self
            .app
            .read_state()
            .entries
            .iter()
            .filter(|e| e.active())
            .map(|e| e.id.clone())
            .collect();
        self.drafts.retain(|k, _| ids.iter().any(|i| i == k));
        self.remote_drafts.retain(|k, _| ids.iter().any(|i| i == k));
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

    // ------------------------------------------------------------------
    // 布局（ui 阶段）
    // ------------------------------------------------------------------

    fn draw_left_panel(&mut self, ui: &mut egui::Ui) {
        egui::Panel::left("entries")
            .resizable(true)
            .default_size(240.0)
            .show(ui, |ui| {
                ui.add_space(6.0);
                // 过滤框（feature-pack-v0.2.md §2.1）：大小写不敏感子串
                // 命中 title ∨ content ∨ url 任一字段
                let filter_resp = ui.add(
                    egui::TextEdit::singleline(&mut self.filter)
                        .hint_text("过滤：标题/内容/url")
                        .desired_width(ui.available_width()),
                );
                if filter_resp.changed() {
                    // 选中态保护：当前选中被滤掉 → 切到过滤结果首项（§2.1）
                    let f = self.filter.trim().to_lowercase();
                    let still_visible = self.selected_id.as_deref().is_some_and(|sel| {
                        self.app
                            .read_state()
                            .entries
                            .iter()
                            .any(|e| e.id == sel && e.active() && self.matches_filter(e, &f))
                    });
                    if !still_visible {
                        self.selected_id = self
                            .app
                            .read_state()
                            .entries
                            .iter()
                            .find(|e| e.active() && self.matches_filter(e, &f))
                            .map(|e| e.id.clone());
                    }
                }
                ui.separator();
                // 克隆快照，避免在闭包里持锁；列表只显示活跃条目（回收站另开窗口）
                let f = self.filter.trim().to_lowercase();
                let entries: Vec<(String, String, EntryKind, bool)> = self
                    .app
                    .read_state()
                    .entries
                    .iter()
                    .filter(|e| e.active())
                    .filter(|e| f.is_empty() || self.matches_filter(e, &f))
                    .map(|e| (e.id.clone(), e.title.clone(), e.kind, e.on))
                    .collect();
                let shown = entries.len();
                egui::ScrollArea::vertical().show(ui, |ui| {
                    for (id, title, kind, on) in entries {
                        let selected = self.selected_id.as_deref() == Some(id.as_str());
                        ui.horizontal(|ui| {
                            let icon = match kind {
                                EntryKind::Remote => "🌐",
                                EntryKind::Local => "📄",
                            };
                            let mut checked = on;
                            if ui
                                .checkbox(&mut checked, format!("{icon} {title}"))
                                .changed()
                            {
                                self.spawn_toggle(&id, !on);
                            }
                            if ui.selectable_label(selected, title).clicked() {
                                self.selected_id = Some(id.clone());
                            }
                        });
                    }
                });
                if !f.is_empty() {
                    let total = self
                        .app
                        .read_state()
                        .entries
                        .iter()
                        .filter(|e| e.active())
                        .count();
                    if shown == 0 {
                        ui.colored_label(Color32::GRAY, "无匹配条目");
                    } else {
                        ui.weak(format!("{shown}/{total} 条"));
                    }
                }
                ui.with_layout(egui::Layout::bottom_up(egui::Align::Center), |ui| {
                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        if ui.button("新增条目").clicked() {
                            self.show_add = true;
                        }
                        if ui
                            .add_enabled(self.selected_id.is_some(), egui::Button::new("删除选中"))
                            .clicked()
                        {
                            self.show_delete_confirm = true;
                        }
                    });
                    ui.horizontal(|ui| {
                        let trashed = self.app.trashed_count();
                        if ui.button(format!("回收站 ({trashed})")).clicked() {
                            self.show_trashcan = !self.show_trashcan;
                        }
                        if ui.button("导出…").clicked() {
                            self.show_export = true;
                        }
                    });
                });
            });
    }

    /// 过滤匹配（§2.1）：大小写不敏感子串命中 title/content/url 任一
    fn matches_filter(&self, e: &Entry, f: &str) -> bool {
        if f.is_empty() {
            return true;
        }
        e.title.to_lowercase().contains(f)
            || e.content.to_lowercase().contains(f)
            || e.url.as_deref().unwrap_or("").to_lowercase().contains(f)
    }

    fn draw_editor(&mut self, ui: &mut egui::Ui) {
        egui::CentralPanel::default().show(ui, |ui| {
            let Some(id) = self.selected_id.clone() else {
                ui.centered_and_justified(|ui| ui.label("左侧选择一个条目"));
                return;
            };
            let Some(entry) = self.current_entry(&id) else {
                self.selected_id = None;
                return;
            };

            ui.heading(format!(
                "{} {}",
                match entry.kind {
                    EntryKind::Remote => "🌐",
                    EntryKind::Local => "📄",
                },
                entry.title
            ));
            ui.separator();

            match entry.kind {
                EntryKind::Local => self.draw_local_editor(ui, &entry),
                EntryKind::Remote => self.draw_remote_editor(ui, &entry),
            }
        });
    }

    fn draw_local_editor(&mut self, ui: &mut egui::Ui, entry: &Entry) {
        // 草稿惰性初始化 + 外部变更跟随（评审：MCP 改文后 UI 草稿不得误报 dirty）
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
        let mut save_clicked = false;
        let mut discard_clicked = false;
        if let Some(draft) = self.drafts.get_mut(&entry.id) {
            let dirty = draft.text != entry.content;
            if dirty {
                ui.colored_label(Color32::YELLOW, "● 有未保存修改");
            }
            let editor = egui::TextEdit::multiline(&mut draft.text)
                .code_editor()
                .desired_width(ui.available_width())
                .desired_rows(20);
            ui.add_sized([ui.available_width(), ui.available_height() - 44.0], editor);
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                save_clicked = ui.add_enabled(dirty, egui::Button::new("保存")).clicked();
                if dirty && ui.button("放弃修改").clicked() {
                    discard_clicked = true;
                }
            });
        }
        if save_clicked {
            let content = self
                .drafts
                .get(&entry.id)
                .map(|d| d.text.clone())
                .unwrap_or_default();
            let app = self.app.clone();
            let err = self.last_error.clone();
            let id = entry.id.clone();
            self.spawn(async move {
                if let Err(e) = app.set_entry_content(&id, content).await {
                    *err.lock().expect("last_error") = Some(format!("保存条目失败: {e}"));
                }
            });
        }
        if discard_clicked {
            self.drafts.insert(
                entry.id.clone(),
                LocalDraft {
                    text: entry.content.clone(),
                    base: entry.content.clone(),
                },
            );
        }
    }

    fn draw_remote_editor(&mut self, ui: &mut egui::Ui, entry: &Entry) {
        // 草稿惰性初始化 + 外部变更跟随
        let draft = self
            .remote_drafts
            .entry(entry.id.clone())
            .or_insert(RemoteDraft {
                url: entry.url.clone().unwrap_or_default(),
                interval: entry.refresh_interval_sec.unwrap_or(3600),
                base_url: entry.url.clone().unwrap_or_default(),
                base_interval: entry.refresh_interval_sec.unwrap_or(3600),
            });
        if draft.url == draft.base_url
            && draft.interval == draft.base_interval
            && draft.dirty(entry)
        {
            // 用户没改过，外部已更新 → 跟随
            *draft = RemoteDraft {
                url: entry.url.clone().unwrap_or_default(),
                interval: entry.refresh_interval_sec.unwrap_or(3600),
                base_url: entry.url.clone().unwrap_or_default(),
                base_interval: entry.refresh_interval_sec.unwrap_or(3600),
            };
        }

        let mut save_clicked = false;
        let mut refresh_clicked = false;
        if let Some(draft) = self.remote_drafts.get_mut(&entry.id) {
            let dirty = draft.dirty(entry);
            egui::Grid::new("remote-grid")
                .num_columns(2)
                .spacing([8.0, 6.0])
                .show(ui, |ui| {
                    ui.label("URL:");
                    ui.add(egui::TextEdit::singleline(&mut draft.url).desired_width(420.0));
                    ui.end_row();
                    ui.label("刷新间隔（秒）:");
                    ui.add(egui::DragValue::new(&mut draft.interval).range(60..=86400 * 7));
                    ui.end_row();
                    ui.label("上次刷新:");
                    let time = entry
                        .last_refresh_ms
                        .and_then(chrono::DateTime::from_timestamp_millis)
                        .map(|t| {
                            t.with_timezone(&chrono::Local)
                                .format("%Y-%m-%d %H:%M:%S")
                                .to_string()
                        })
                        .unwrap_or_else(|| "从未".to_string());
                    ui.label(time);
                    ui.end_row();
                });
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                let url_ok = draft.url.starts_with("http://") || draft.url.starts_with("https://");
                if ui
                    .add_enabled(dirty && url_ok, egui::Button::new("保存设置"))
                    .clicked()
                {
                    save_clicked = true;
                }
                if ui.button("立即刷新").clicked() {
                    refresh_clicked = true;
                }
                if dirty && !url_ok {
                    ui.colored_label(Color32::YELLOW, "url 须以 http(s):// 开头");
                }
            });
        }

        ui.separator();
        ui.label("缓存正文（只读）：");
        egui::ScrollArea::vertical().show(ui, |ui| {
            let mut preview = entry.content.clone();
            ui.add(
                egui::TextEdit::multiline(&mut preview)
                    .code_editor()
                    .desired_width(ui.available_width())
                    .desired_rows(12)
                    .interactive(false),
            );
        });

        if save_clicked {
            if let Some(d) = self.remote_drafts.get(&entry.id).cloned() {
                let app = self.app.clone();
                let err = self.last_error.clone();
                let id = entry.id.clone();
                let (url, interval) = (d.url, d.interval);
                self.spawn(async move {
                    if let Err(e) = app.update_remote_settings(&id, url, interval).await {
                        *err.lock().expect("last_error") =
                            Some(format!("更新 remote 设置失败: {e}"));
                    }
                });
            }
        }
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

    // ------------------------------------------------------------------
    // 状态栏
    // ------------------------------------------------------------------

    fn draw_status_bar(&mut self, ui: &mut egui::Ui) {
        egui::Panel::bottom("status").show(ui, |ui| {
            let mut open_settings = false;
            {
                let app = &self.app;
                let elevated = self.elevated;
                let last_error = self.last_error.clone();
                let last_info = self.last_info.clone();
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
                                ui.colored_label(Color32::YELLOW, format!("后置命令 ✗ {err}"));
                            }
                        }
                        Some(a) => {
                            ui.colored_label(
                                Color32::RED,
                                format!(
                                    "✗ apply 失败: {}",
                                    a.error.as_deref().unwrap_or("未知错误")
                                ),
                            );
                        }
                        None => {
                            ui.label("尚未应用过");
                        }
                    }
                    ui.separator();
                    match (&st.mcp_status.error, st.mcp_status.running) {
                        (Some(err), _) => {
                            ui.colored_label(Color32::RED, format!("MCP ✗ {err}（5s 后重试）"));
                        }
                        (None, true) => {
                            ui.label(format!("MCP ✓ 127.0.0.1:{}", st.mcp_status.port));
                        }
                        (None, false) => {
                            ui.label("MCP ✗ 已停用");
                        }
                    }
                    ui.separator();
                    if let Some(err) = &st.hotkey_error {
                        ui.colored_label(Color32::YELLOW, format!("热键 ✗ {err}"));
                    }
                    ui.separator();
                    if elevated {
                        ui.label("提权 ✓");
                    } else {
                        ui.colored_label(Color32::YELLOW, "未提权（写 hosts 会失败）");
                    }
                    drop(st);
                    if let Some(err) = last_error.lock().expect("last_error").as_ref() {
                        ui.separator();
                        ui.colored_label(Color32::RED, err.clone());
                    }
                    if let Some(info) = last_info.lock().expect("last_info").as_ref() {
                        ui.separator();
                        ui.colored_label(Color32::LIGHT_BLUE, info.clone());
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.button("设置").clicked() {
                            open_settings = true;
                        }
                    });
                });
            }
            if open_settings {
                self.show_settings = true;
            }
        });
    }

    // ------------------------------------------------------------------
    // 设置窗口（pending 防抖提交）
    // ------------------------------------------------------------------

    fn draw_settings_window(&mut self, ui: &mut egui::Ui) {
        // pending 未初始化时从当前 settings 派生
        if self.pending_settings.is_none() && self.show_settings {
            let s = self.app.read_state().settings.clone();
            self.pending_settings = Some((s, Instant::now() - Duration::from_secs(1)));
        }
        let mut window_open = self.show_settings;
        let mut close_now = false;
        if let Some((s, at)) = &mut self.pending_settings {
            let mut changed = false;
            egui::Window::new("设置")
                .open(&mut window_open)
                .resizable(false)
                .show(ui, |ui| {
                    if ui
                        .checkbox(&mut s.mcp_enabled, "启动 MCP server（仅 127.0.0.1）")
                        .changed()
                    {
                        changed = true;
                    }
                    ui.horizontal(|ui| {
                        ui.label("MCP 端口:");
                        if ui
                            .add(egui::DragValue::new(&mut s.mcp_port).range(1024..=65535))
                            .changed()
                        {
                            changed = true;
                        }
                        ui.weak("（改动即时热重启监听）");
                    });
                    ui.separator();
                    if ui
                        .checkbox(&mut s.flush_dns_after_apply, "apply 后自动 flushdns")
                        .changed()
                    {
                        changed = true;
                    }
                    if ui
                        .checkbox(&mut s.autostart, "开机自启（schtasks）")
                        .changed()
                    {
                        changed = true;
                    }
                    ui.separator();
                    // 字号缩放（feature-pack-v0.2.md §2.2；state 层单点 clamp 0.8–2.0）
                    ui.horizontal(|ui| {
                        ui.label("界面字号:");
                        if ui
                            .add(
                                egui::DragValue::new(&mut s.ui_font_scale)
                                    .speed(0.05)
                                    .range(0.8..=2.0),
                            )
                            .changed()
                        {
                            changed = true;
                        }
                        ui.weak("（×系统 DPI，即时生效）");
                    });
                    if ui
                        .checkbox(&mut s.hotkey_enabled, "全局热键 Alt+Shift+S 唤起/隐藏窗口")
                        .changed()
                    {
                        changed = true;
                    }
                    ui.horizontal(|ui| {
                        ui.label("apply 后置命令:");
                        let mut buf = s.post_apply_cmd.clone().unwrap_or_default();
                        let resp = ui.add(
                            egui::TextEdit::singleline(&mut buf)
                                .hint_text("如 taskkill /IM chrome.exe /F")
                                .desired_width(260.0),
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
                    });
                    ui.weak("（apply 成功后后台执行 cmd /C；失败在状态栏显式提示）");
                    ui.separator();
                    if self.elevated {
                        ui.label("提权状态：✓ 管理员");
                    } else {
                        ui.colored_label(
                            Color32::YELLOW,
                            "提权状态：✗ 未提权（写 hosts 会失败，开机自启需提权）",
                        );
                    }
                });
            if changed {
                *at = Instant::now();
            }
            if !window_open {
                close_now = true;
            }
        }
        self.show_settings = window_open;
        if close_now {
            // 窗口关闭 → 立即提交 pending（不等 500ms）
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

    // ------------------------------------------------------------------
    // 新增 / 删除窗口
    // ------------------------------------------------------------------

    fn draw_add_window(&mut self, ui: &mut egui::Ui) {
        let mut open = self.show_add;
        let mut created: Option<AddDraft> = None;
        egui::Window::new("新增条目")
            .open(&mut open)
            .resizable(false)
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label("标题:");
                    ui.text_edit_singleline(&mut self.add_draft.title);
                });
                ui.horizontal(|ui| {
                    ui.label("类型:");
                    ui.radio_value(&mut self.add_draft.kind, EntryKind::Local, "local");
                    ui.radio_value(&mut self.add_draft.kind, EntryKind::Remote, "remote");
                });
                match self.add_draft.kind {
                    EntryKind::Remote => {
                        ui.horizontal(|ui| {
                            ui.label("URL:");
                            ui.add(
                                egui::TextEdit::singleline(&mut self.add_draft.url)
                                    .desired_width(380.0),
                            );
                        });
                        ui.horizontal(|ui| {
                            ui.label("刷新间隔（秒）:");
                            ui.text_edit_singleline(&mut self.add_draft.interval);
                        });
                    }
                    EntryKind::Local => {
                        ui.label("正文:");
                        ui.add(
                            egui::TextEdit::multiline(&mut self.add_draft.content)
                                .code_editor()
                                .desired_width(460.0)
                                .desired_rows(8),
                        );
                    }
                }
                ui.separator();
                ui.horizontal(|ui| {
                    let valid = match self.add_draft.kind {
                        EntryKind::Local => !self.add_draft.title.trim().is_empty(),
                        EntryKind::Remote => {
                            !self.add_draft.title.trim().is_empty()
                                && (self.add_draft.url.starts_with("http://")
                                    || self.add_draft.url.starts_with("https://"))
                        }
                    };
                    if ui
                        .add_enabled(valid, egui::Button::new("创建（默认停用）"))
                        .clicked()
                    {
                        created = Some(AddDraft {
                            title: self.add_draft.title.clone(),
                            kind: self.add_draft.kind,
                            url: self.add_draft.url.clone(),
                            interval: self.add_draft.interval.clone(),
                            content: self.add_draft.content.clone(),
                        });
                    }
                });
            });
        self.show_add = open;
        if let Some(d) = created {
            let app = self.app.clone();
            let err = self.last_error.clone();
            self.spawn(async move {
                let interval = d.interval.trim().parse::<u64>().ok();
                let result = app
                    .add_entry(
                        d.title.trim().to_string(),
                        d.kind,
                        Some(d.content.clone()).filter(|_| d.kind == EntryKind::Local),
                        Some(d.url.trim().to_string()).filter(|_| d.kind == EntryKind::Remote),
                        interval,
                    )
                    .await;
                if let Err(e) = result {
                    *err.lock().expect("last_error") = Some(format!("新增条目失败: {e}"));
                }
            });
        }
        if !open {
            let kind = self.add_draft.kind;
            self.add_draft = AddDraft {
                kind,
                ..Default::default()
            };
        }
    }

    fn draw_delete_confirm(&mut self, ui: &mut egui::Ui) {
        let mut open = self.show_delete_confirm;
        let mut confirmed = false;
        let mut cancelled = false;
        let Some(id) = self.selected_id.clone() else {
            self.show_delete_confirm = false;
            return;
        };
        let Some(title) = self.current_entry(&id).map(|e| e.title) else {
            self.show_delete_confirm = false;
            return;
        };
        egui::Window::new("确认删除")
            .open(&mut open)
            .resizable(false)
            .show(ui, |ui| {
                ui.label(format!(
                    "确定删除条目「{title}」？\n删除后可在「回收站」恢复（彻底删除才不可恢复）。"
                ));
                ui.separator();
                ui.horizontal(|ui| {
                    if ui
                        .button(egui::RichText::new("删除").color(Color32::RED))
                        .clicked()
                    {
                        confirmed = true;
                    }
                    if ui.button("取消").clicked() {
                        cancelled = true;
                    }
                });
            });
        if cancelled {
            open = false;
        }
        self.show_delete_confirm = open;
        if confirmed {
            let app = self.app.clone();
            let err = self.last_error.clone();
            let id2 = id.clone();
            self.spawn(async move {
                if let Err(e) = app.delete_entry(&id2, false).await {
                    *err.lock().expect("last_error") = Some(format!("删除条目失败: {e}"));
                }
            });
            self.selected_id = None;
        }
    }

    // ------------------------------------------------------------------
    // 回收站 / 彻底删除确认 / 导出（feature-pack-v0.2.md §2.5/§2.6）
    // ------------------------------------------------------------------

    fn draw_trashcan_window(&mut self, ui: &mut egui::Ui) {
        let mut open = self.show_trashcan;
        let mut restore_id: Option<String> = None;
        let mut ask_purge: Option<String> = None;
        // 快照软删条目（锁内只读）
        let trashed: Vec<(String, String, i64)> = {
            let st = self.app.read_state();
            st.entries
                .iter()
                .filter(|e| !e.active())
                .map(|e| (e.id.clone(), e.title.clone(), e.deleted_at_ms.unwrap_or(0)))
                .collect()
        };
        egui::Window::new("回收站")
            .open(&mut open)
            .resizable(false)
            .default_width(380.0)
            .show(ui, |ui| {
                if trashed.is_empty() {
                    ui.label("回收站为空");
                }
                egui::ScrollArea::vertical()
                    .max_height(300.0)
                    .show(ui, |ui| {
                        for (id, title, at) in &trashed {
                            ui.horizontal(|ui| {
                                let time = chrono::DateTime::from_timestamp_millis(*at)
                                    .map(|t| {
                                        t.with_timezone(&chrono::Local)
                                            .format("%Y-%m-%d %H:%M")
                                            .to_string()
                                    })
                                    .unwrap_or_default();
                                ui.label(format!("{title}（{time} 删除）"));
                                if ui.small_button("恢复").clicked() {
                                    restore_id = Some(id.clone());
                                }
                                if ui
                                    .small_button(
                                        egui::RichText::new("彻底删除").color(Color32::RED),
                                    )
                                    .clicked()
                                {
                                    ask_purge = Some(id.clone());
                                }
                            });
                        }
                    });
            });
        self.show_trashcan = open;
        if let Some(id) = restore_id {
            let app = self.app.clone();
            let err = self.last_error.clone();
            self.spawn(async move {
                if let Err(e) = app.restore_entry(&id).await {
                    *err.lock().expect("last_error") = Some(format!("恢复条目失败: {e}"));
                }
            });
        }
        if ask_purge.is_some() {
            self.purge_confirm = ask_purge;
        }
    }

    fn draw_purge_confirm(&mut self, ui: &mut egui::Ui) {
        let Some(id) = self.purge_confirm.clone() else {
            return;
        };
        let Some(title) = self.current_entry(&id).map(|e| e.title) else {
            self.purge_confirm = None;
            return;
        };
        let mut open = true;
        let mut confirmed = false;
        egui::Window::new("确认彻底删除")
            .open(&mut open)
            .resizable(false)
            .show(ui, |ui| {
                ui.colored_label(
                    Color32::RED,
                    format!("彻底删除「{title}」？此操作不可恢复！"),
                );
                ui.separator();
                if ui
                    .button(egui::RichText::new("彻底删除").color(Color32::RED))
                    .clicked()
                {
                    confirmed = true;
                }
            });
        if confirmed {
            self.purge_confirm = None;
            let app = self.app.clone();
            let err = self.last_error.clone();
            self.spawn(async move {
                if let Err(e) = app.delete_entry(&id, true).await {
                    *err.lock().expect("last_error") = Some(format!("彻底删除失败: {e}"));
                }
            });
        }
        if !open {
            self.purge_confirm = None;
        }
    }

    fn draw_export_window(&mut self, ui: &mut egui::Ui) {
        let mut open = self.show_export;
        let mut export_kind: Option<&'static str> = None;
        egui::Window::new("导出")
            .open(&mut open)
            .resizable(false)
            .show(ui, |ui| {
                ui.label("选择导出内容（保存对话框会弹出）：");
                ui.separator();
                if ui.button("条目归档 JSON（仅活跃条目，不含设置）").clicked() {
                    export_kind = Some("json");
                }
                if ui.button("合并结果全文（含标记区块，.txt）").clicked() {
                    export_kind = Some("txt");
                }
                ui.weak("导出文件写到对话框选定路径；软删条目不进导出。");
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
                        // 合并结果全文（feature-pack-v0.2.md §2.5）：merge 后的
                        // 完整 hosts 落盘内容（含区块外内容），非仅自有区块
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

    /// rfd 保存对话框（spawn_blocking 防卡 egui 帧，§2.5 评审）+ 原子写盘；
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
}

impl eframe::App for UiApp {
    /// 每帧调用（窗口隐藏时也会被调用）——托盘轮询、设置防抖、关窗拦截、
    /// 字号缩放、热键消费
    fn logic(&mut self, ctx: &Context, _frame: &mut eframe::Frame) {
        self.poll_tray_events(ctx);
        self.sync_tray_if_needed();
        self.flush_pending_settings();

        // 字号缩放（feature-pack-v0.2.md §2.2）：zoom_factor 与 native DPI 叠乘
        // （egui: ppp = zoom_factor × native_pixels_per_point），DPI 变化由
        // egui-winit 自动管理、每帧比较自然纠回用户缩放
        let scale = self.app.read_state().settings.ui_font_scale;
        if (ctx.zoom_factor() - scale).abs() > f32::EPSILON {
            ctx.set_zoom_factor(scale);
        }

        // 全局热键消费（feature-pack-v0.2.md §2.3）：swap 防丢按；toggle 可见性。
        // #3655 约束：隐藏态只保证 Visible 命令有效 → 唤起只发 Visible(true)，
        // 置前不保证（降级可接受，设计留痕）
        if self
            .hotkey_flag
            .swap(false, std::sync::atomic::Ordering::SeqCst)
        {
            if self.window_visible {
                ctx.send_viewport_cmd(ViewportCommand::Visible(false));
                self.window_visible = false;
            } else {
                ctx.send_viewport_cmd(ViewportCommand::Visible(true));
                self.window_visible = true;
            }
        }

        // 主窗口关闭 → 隐藏到托盘（退出仅走托盘「退出」，design.md §4）
        if ctx.input(|i| i.viewport().close_requested()) {
            ctx.send_viewport_cmd(ViewportCommand::CancelClose);
            ctx.send_viewport_cmd(ViewportCommand::Visible(false));
            self.window_visible = false;
        }

        // 兜底重绘：保证托盘事件被及时 poll（design.md §4）
        ctx.request_repaint_after(std::time::Duration::from_millis(500));
    }

    /// 需要重绘时调用；根 Ui 上挂各面板与窗口
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.draw_status_bar(ui);
        self.draw_left_panel(ui);
        self.draw_editor(ui);
        self.draw_settings_window(ui);
        self.draw_add_window(ui);
        self.draw_delete_confirm(ui);
        self.draw_trashcan_window(ui);
        self.draw_purge_confirm(ui);
        self.draw_export_window(ui);
    }
}
