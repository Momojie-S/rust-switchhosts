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
    /// toggle 失败 → muda 菜单勾选已本地翻转而 state 未变 → 强制重建托盘菜单
    tray_dirty_flag: Arc<StdMutex<bool>>,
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
    pub fn new(app: App) -> anyhow::Result<Self> {
        let tray = Tray::new()?;
        let id_map = tray.rebuild_menu(&app);
        let signature = app.entries_signature();
        let selected_id = app.read_state().entries.first().map(|e| e.id.clone());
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
            tray_dirty_flag: Arc::new(StdMutex::new(false)),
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
                TrayIconEvent::Click { button: MouseButton::Left, .. }
                    | TrayIconEvent::DoubleClick { button: MouseButton::Left, .. }
            );
            if open {
                self.show_window(ctx);
            }
        }
    }

    fn show_window(&self, ctx: &Context) {
        ctx.send_viewport_cmd(ViewportCommand::Visible(true));
        ctx.send_viewport_cmd(ViewportCommand::Focus);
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
        // 清理已删除条目的草稿
        let ids: Vec<String> = self.app.read_state().entries.iter().map(|e| e.id.clone()).collect();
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
                // 克隆快照，避免在闭包里持锁
                let entries: Vec<(String, String, EntryKind, bool)> = self
                    .app
                    .read_state()
                    .entries
                    .iter()
                    .map(|e| (e.id.clone(), e.title.clone(), e.kind, e.on))
                    .collect();
                egui::ScrollArea::vertical().show(ui, |ui| {
                    for (id, title, kind, on) in entries {
                        let selected = self.selected_id.as_deref() == Some(id.as_str());
                        ui.horizontal(|ui| {
                            let icon = match kind {
                                EntryKind::Remote => "🌐",
                                EntryKind::Local => "📄",
                            };
                            let mut checked = on;
                            if ui.checkbox(&mut checked, format!("{icon} {title}")).changed() {
                                self.spawn_toggle(&id, !on);
                            }
                            if ui.selectable_label(selected, title).clicked() {
                                self.selected_id = Some(id.clone());
                            }
                        });
                    }
                });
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
                });
            });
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
            let content = self.drafts.get(&entry.id).map(|d| d.text.clone()).unwrap_or_default();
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
        if draft.url == draft.base_url && draft.interval == draft.base_interval && draft.dirty(entry)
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
                if ui.add_enabled(dirty && url_ok, egui::Button::new("保存设置")).clicked() {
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
                        *err.lock().expect("last_error") = Some(format!("更新 remote 设置失败: {e}"));
                    }
                });
            }
        }
        if refresh_clicked {
            let app = self.app.clone();
            let err = self.last_error.clone();
            let id = entry.id.clone();
            self.spawn(async move {
                if let Err(e) = crate::remote::refresh_entry_and_apply(&app, &app.client, &id).await {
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
                            ui.label(format!(
                                "✓ 已应用 {time} · {}B · 遗留区块剥离:{}",
                                a.bytes_written, a.legacy_stripped
                            ));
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
                    if ui.checkbox(&mut s.mcp_enabled, "启动 MCP server（仅 127.0.0.1）").changed() {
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
                    if ui.checkbox(&mut s.flush_dns_after_apply, "apply 后自动 flushdns").changed() {
                        changed = true;
                    }
                    if ui.checkbox(&mut s.autostart, "开机自启（schtasks）").changed() {
                        changed = true;
                    }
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
                    if ui.add_enabled(valid, egui::Button::new("创建（默认停用）")).clicked() {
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
            self.add_draft = AddDraft { kind, ..Default::default() };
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
                ui.label(format!("确定删除条目「{title}」？此操作不可撤销。"));
                ui.separator();
                ui.horizontal(|ui| {
                    if ui.button(egui::RichText::new("删除").color(Color32::RED)).clicked() {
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
                if let Err(e) = app.delete_entry(&id2).await {
                    *err.lock().expect("last_error") = Some(format!("删除条目失败: {e}"));
                }
            });
            self.selected_id = None;
        }
    }
}

impl eframe::App for UiApp {
    /// 每帧调用（窗口隐藏时也会被调用）——托盘轮询、设置防抖、关窗拦截
    fn logic(&mut self, ctx: &Context, _frame: &mut eframe::Frame) {
        self.poll_tray_events(ctx);
        self.sync_tray_if_needed();
        self.flush_pending_settings();

        // 主窗口关闭 → 隐藏到托盘（退出仅走托盘「退出」，design.md §4）
        if ctx.input(|i| i.viewport().close_requested()) {
            ctx.send_viewport_cmd(ViewportCommand::CancelClose);
            ctx.send_viewport_cmd(ViewportCommand::Visible(false));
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
    }
}
