//! 视觉主题（ui-style.md §8 是唯一设计依据，v0.5 Fluent 2 / Windows 11 定稿）：
//! - 深浅两套完整 Style（增量构造，保住 0.37 新增槽位如 ImeComposition）
//! - 系统字体运行时加载：Segoe UI（正文/标题）+ Segoe MDL2 Assets（图标），
//!   打包 Inter 仅作缺失兜底；**只用 add_font**（禁止 set_fonts 整体替换）
//! - MDL2 图标码位常量（E700+；图标字符一律 Proportional 族渲染——ui-bold 命名族
//!   不含图标字体，见 §8.1）
//! - palette 手绘位取色（每帧经 `palette(ctx.theme())` 取，禁止缓存 Theme）
//!
//! state 层只存 `ThemePref` 偏好；egui 副作用全部在本模块与 ui.rs logic()。

use egui::{
    Context, CornerRadius, FontData, FontFamily, FontId, FontInsert, FontPriority,
    InsertFontFamily, Sense, Style, TextStyle, Theme, Ui, Vec2, Visuals, WidgetText, emath::Rect,
    style::Selection,
};
use log::{info, warn};
use std::sync::OnceLock;

// ---------------------------------------------------------------------------
// MDL2 图标码位（ui-style.md §8.1；依据 Microsoft Learn MDL2 字形表 + 本机 cmap
// 实测。仅保留有消费位的条目）
// ---------------------------------------------------------------------------

/// 图标常量（`char`）。渲染走 Proportional 族（`RichText` 默认），经字体链命中
/// segmdl2.ttf；图标**不得**放进 Heading 等命名字体族文本
pub mod icon {
    /// 设置齿轮
    pub const SETTINGS: char = '\u{E713}';
    /// 新增 +
    pub const ADD: char = '\u{E710}';
    /// 删除
    pub const DELETE: char = '\u{E74D}';
    /// 刷新
    pub const REFRESH: char = '\u{E72C}';
    /// 搜索放大镜
    pub const SEARCH: char = '\u{E721}';
    /// 下载/导出
    pub const DOWNLOAD: char = '\u{E896}';
    /// 导入
    pub const IMPORT: char = '\u{E8B5}';
    /// globe（remote 条目）
    pub const GLOBE: char = '\u{E774}';
    /// 页（local 条目）
    pub const PAGE: char = '\u{E7C3}';
    /// 显示器（系统 hosts）
    pub const MONITOR: char = '\u{E7F4}';
    /// 编辑铅笔（✏ 配置）
    pub const EDIT: char = '\u{E70F}';
    /// 关闭 ✕（弹窗）
    pub const CLOSE: char = '\u{E711}';
    /// 亮度 ☀（主题快切，深色时显示）
    pub const BRIGHTNESS: char = '\u{E706}';
    /// 月亮 🌙（主题快切，浅色时显示；2026-11-15 复核纠错：E971 是 ChevronUpMed）
    pub const MOON: char = '\u{E708}';
    /// 信息 ⓘ（首启导入 InfoBar info 档，r5b-plan §4）
    pub const INFO: char = '\u{E946}';
    /// 警告 ⚠（首启导入 InfoBar warning 档，r5b-plan §4）
    pub const WARNING: char = '\u{E7BA}';
    /// Win11 标题栏最小化
    pub const CAPTION_MIN: char = '\u{E921}';
    /// Win11 标题栏最大化
    pub const CAPTION_MAX: char = '\u{E922}';
    /// Win11 标题栏还原
    pub const CAPTION_RESTORE: char = '\u{E923}';
    /// Win11 标题栏关闭
    pub const CAPTION_CLOSE: char = '\u{E8BB}';

    /// CheckMark（验证解析按钮/结果面板，r5b-plan §3.2）
    pub const CHECKMARK: char = '\u{E73E}';
}

// ---------------------------------------------------------------------------
// 设计 token（ui-style.md §2 + §8 覆盖：accent 系列/选中样式/danger.press）
// ---------------------------------------------------------------------------

pub struct Palette {
    pub window_bg: Color32,
    pub panel_bg: Color32,
    pub input_bg: Color32,
    pub hover_bg: Color32,
    /// 按下态（Fluent Subtle Tertiary 档：hover 再深一档，§8.2 交互反馈）
    pub pressed_bg: Color32,
    /// Win11 ListView 选中底（accent 淡底，§8.2；随 accent 派生的定值）
    pub selected_bg: Color32,
    pub border_default: Color32,
    pub border_focus: Color32,
    pub border_strong: Color32,
    pub text_primary: Color32,
    pub text_secondary: Color32,
    /// 占位/空态等弱化手绘文字（egui 禁用态走 disabled_alpha，无独立槽位）
    pub text_muted: Color32,
    /// Win11 系统强调蓝（深色 #0078D4 / 浅色 #005FB8，§8.1）
    pub accent: Color32,
    /// accent 底上的反白文字（primary_button 用）
    pub accent_fg: Color32,
    pub success: Color32,
    pub warning: Color32,
    pub danger: Color32,
    /// 标题栏 ✕ hover 红（Win11 close，深浅同值 #c42b1c，§8.3）
    pub danger_press: Color32,
    pub faint_bg: Color32,
    pub code_bg: Color32,
    /// hosts 语法高亮：注释行
    pub syntax_comment: Color32,
    /// hosts 语法高亮：IP token
    pub syntax_ip: Color32,
}

use egui::Color32;
const fn rgb(r: u8, g: u8, b: u8) -> Color32 {
    Color32::from_rgb(r, g, b)
}

/// 深色主题（默认）：Win11 深色分层 + 系统强调蓝
pub const DARK: Palette = Palette {
    window_bg: rgb(0x17, 0x18, 0x1A),
    panel_bg: rgb(0x1D, 0x1F, 0x22),
    input_bg: rgb(0x13, 0x14, 0x16),
    hover_bg: rgb(0x26, 0x28, 0x2C),
    pressed_bg: rgb(0x2C, 0x2F, 0x33),
    // accent #0078D4 以 ~30% 叠加在 panel_bg 上的近似值（Win11 ListView 淡底）
    selected_bg: rgb(0x1B, 0x33, 0x45),
    border_default: rgb(0x2C, 0x2F, 0x33),
    border_focus: rgb(0x3A, 0x3D, 0x42),
    border_strong: rgb(0x3A, 0x3D, 0x42),
    text_primary: rgb(0xE8, 0xEA, 0xED),
    text_secondary: rgb(0x9A, 0xA0, 0xA6),
    text_muted: rgb(0x5F, 0x63, 0x68),
    accent: rgb(0x00, 0x78, 0xD4),
    accent_fg: rgb(0xFF, 0xFF, 0xFF),
    success: rgb(0x3F, 0xB9, 0x50),
    warning: rgb(0xD2, 0x99, 0x22),
    danger: rgb(0xF8, 0x51, 0x49),
    danger_press: rgb(0xC4, 0x2B, 0x1C),
    faint_bg: rgb(0x1A, 0x1C, 0x1F),
    code_bg: rgb(0x1A, 0x1C, 0x1F),
    syntax_comment: rgb(0x6A, 0x99, 0x55),
    syntax_ip: rgb(0x61, 0xAF, 0xEF),
};

/// 浅色主题：Win11 浅色分层 + 浅色强调蓝 #005FB8
pub const LIGHT: Palette = Palette {
    window_bg: rgb(0xF6, 0xF7, 0xF8),
    panel_bg: rgb(0xFF, 0xFF, 0xFF),
    input_bg: rgb(0xFF, 0xFF, 0xFF),
    hover_bg: rgb(0xEC, 0xEE, 0xF0),
    pressed_bg: rgb(0xE2, 0xE4, 0xE8),
    // accent #005FB8 以 ~14% 叠加在白面板上的近似值
    selected_bg: rgb(0xDD, 0xEB, 0xF8),
    border_default: rgb(0xE1, 0xE3, 0xE6),
    border_focus: rgb(0xC9, 0xCD, 0xD3),
    border_strong: rgb(0xD0, 0xD3, 0xD8),
    text_primary: rgb(0x24, 0x29, 0x2F),
    text_secondary: rgb(0x57, 0x60, 0x6A),
    text_muted: rgb(0x6E, 0x77, 0x81),
    accent: rgb(0x00, 0x5F, 0xB8),
    accent_fg: rgb(0xFF, 0xFF, 0xFF),
    success: rgb(0x1A, 0x7F, 0x37),
    warning: rgb(0x9A, 0x67, 0x00),
    danger: rgb(0xCF, 0x22, 0x2E),
    danger_press: rgb(0xC4, 0x2B, 0x1C),
    faint_bg: rgb(0xF0, 0xF1, 0xF3),
    code_bg: rgb(0xF0, 0xF1, 0xF3),
    syntax_comment: rgb(0x3C, 0x80, 0x51),
    syntax_ip: rgb(0x09, 0x69, 0xDA),
};

/// 手绘位取色唯一入口：**每帧传 `ctx.theme()`**（system 模式下 OS 深浅切换时
/// 手绘位跟随），禁止启动时缓存 Theme（ui-style.md §5 评审 P2-1）
pub fn palette(theme: Theme) -> &'static Palette {
    match theme {
        Theme::Dark => &DARK,
        Theme::Light => &LIGHT,
    }
}

// ---------------------------------------------------------------------------
// 字体（ui-style.md §3 + §8.1：系统 Segoe/MDL2 运行时加载，Inter 打包兜底）
// ---------------------------------------------------------------------------

const INTER_REGULAR: &[u8] = include_bytes!("../assets/fonts/Inter-Regular.ttf");
const INTER_SEMIBOLD: &[u8] = include_bytes!("../assets/fonts/Inter-SemiBold.ttf");

/// Heading 命名字体族名（segoeuib.ttf → 文件缺失回落 Inter-SemiBold，族名不变，
/// ui-style.md §3 v0.5 注）
const BOLD_FAMILY: &str = "ui-bold";

fn read_system_font(name: &str) -> Option<Vec<u8>> {
    let path = std::path::PathBuf::from(r"C:\Windows\Fonts").join(name);
    match std::fs::read(&path) {
        Ok(bytes) => Some(bytes),
        Err(e) => {
            warn!("系统字体 {} 读取失败（{}）：回落打包 Inter", name, e);
            None
        }
    }
}

/// 字体安装（顺序钉死，评审 P2-2）：
/// 1. 正文：segoeui.ttf → Proportional Highest（缺失 → Inter-Regular 同槽）
/// 2. 标题：segoeuib.ttf → 命名族 `ui-bold` Highest（缺失 → Inter-SemiBold）
/// 3. 图标：segmdl2.ttf → Proportional **Lowest**（追加链尾——Inter 与 egui 内置
///    兜底字体在 E700–E8FF 区间均 0 字形（本机 cmap 实测），MDL2 仍是图标码位
///    第一命中；Inter 含 E145（Material 码位，v0.4 事故根因）但不在该区间）
///
/// **只用 `add_font`**：按名幂等追加；`set_fonts` 是整体替换语义，会抹掉已装字体
/// ——评审 P1-5。中文继续走 eframe system_fonts 的系统兜底（默认开启）。
pub fn install_fonts(ctx: &Context) {
    static DONE: OnceLock<()> = OnceLock::new();
    if DONE.set(()).is_err() {
        return;
    }
    let (body, bold) = match (
        read_system_font("segoeui.ttf"),
        read_system_font("segoeuib.ttf"),
    ) {
        (Some(b), Some(bold)) => (b, bold),
        (b, bold) => {
            warn!(
                "Segoe UI 系统字体不全（body={} bold={}），回落打包 Inter",
                b.is_some(),
                bold.is_some()
            );
            (INTER_REGULAR.to_vec(), INTER_SEMIBOLD.to_vec())
        }
    };
    ctx.add_font(FontInsert::new(
        "ui-body",
        FontData::from_owned(body),
        vec![InsertFontFamily {
            family: FontFamily::Proportional,
            priority: FontPriority::Highest,
        }],
    ));
    ctx.add_font(FontInsert::new(
        "ui-bold",
        FontData::from_owned(bold),
        vec![InsertFontFamily {
            family: FontFamily::Name(BOLD_FAMILY.into()),
            priority: FontPriority::Highest,
        }],
    ));
    // 图标字体：Proportional 链尾（Lowest = push）；缺失 → 图标位退化文字按钮
    // （ui-style.md §8.1 降级方案，§8.8 验收项改名 segmdl2.ttf 验证）
    match read_system_font("segmdl2.ttf") {
        Some(icons) => {
            ctx.add_font(FontInsert::new(
                "mdl2-icons",
                FontData::from_owned(icons),
                vec![InsertFontFamily {
                    family: FontFamily::Proportional,
                    priority: FontPriority::Lowest,
                }],
            ));
            info!("字体安装完成：Segoe UI（正文/ui-bold）+ MDL2 图标（Proportional 链尾）");
        }
        None => {
            warn!("segmdl2.ttf 缺失：图标将显示为 tofu，按钮位建议文字降级（§8.1）");
            info!("字体安装完成：Segoe UI（正文/ui-bold），图标字体缺失");
        }
    }
}

// ---------------------------------------------------------------------------
// 双 Style 构造（ui-style.md §2/§5）
// ---------------------------------------------------------------------------

/// 深浅各一份完整 Style（增量构造：基于 `Style::default()` + 对应基线 `Visuals`，
/// **禁止白手 new**——保住 0.37 新增槽位 ImeComposition/text_edit_bg_color/
/// disabled_alpha/weak_text_alpha 等，评审 P1-6）
fn build_style(theme: Theme) -> Style {
    let p = palette(theme);
    let mut style = Style::default();
    style.visuals = match theme {
        Theme::Dark => Visuals::dark(),
        Theme::Light => Visuals::light(),
    };

    let v = &mut style.visuals;
    v.window_fill = p.window_bg;
    v.panel_fill = p.panel_bg;
    v.extreme_bg_color = p.input_bg;
    v.text_edit_bg_color = Some(p.input_bg);
    v.faint_bg_color = p.faint_bg;
    v.code_bg_color = p.code_bg;
    v.window_stroke = egui::Stroke::new(1.0, p.border_default);
    v.window_corner_radius = CornerRadius::same(8);
    v.menu_corner_radius = CornerRadius::same(8);
    v.selection = Selection {
        bg_fill: p.selected_bg,
        stroke: egui::Stroke::new(1.0, p.accent),
    };
    v.hyperlink_color = p.accent;
    v.warn_fg_color = p.warning;
    v.error_fg_color = p.danger;
    v.weak_text_color = Some(p.text_secondary);
    // disabled_alpha 保持 0.5 默认；window/popup 阴影保持默认（ui-style.md §1 留痕）

    let w = &mut v.widgets;
    // 非交互区：正文文字 + 分隔线/缩进线（bg_stroke）
    w.noninteractive.fg_stroke = egui::Stroke::new(1.0, p.text_primary);
    w.noninteractive.bg_stroke = egui::Stroke::new(1.0, p.border_strong);
    // inactive：按钮/列表行静置态
    w.inactive.weak_bg_fill = p.panel_bg;
    w.inactive.bg_fill = p.panel_bg;
    w.inactive.bg_stroke = egui::Stroke::new(1.0, p.border_default);
    w.inactive.fg_stroke = egui::Stroke::new(1.0, p.text_primary);
    w.inactive.corner_radius = CornerRadius::same(4);
    // hovered：悬停上浮
    w.hovered.weak_bg_fill = p.hover_bg;
    w.hovered.bg_fill = p.hover_bg;
    w.hovered.bg_stroke = egui::Stroke::new(1.0, p.border_default);
    w.hovered.fg_stroke = egui::Stroke::new(1.0, p.text_primary);
    w.hovered.corner_radius = CornerRadius::same(4);
    // active：按下态（pressed_bg=hover 深一档，Fluent Subtle Tertiary；选中/聚焦
    // 淡底走 selected_bg/selection.stroke，不混用同一档）
    w.active.weak_bg_fill = p.pressed_bg;
    w.active.bg_fill = p.pressed_bg;
    w.active.bg_stroke = egui::Stroke::new(1.0, p.border_focus);
    w.active.fg_stroke = egui::Stroke::new(1.0, p.text_primary);
    w.active.corner_radius = CornerRadius::same(4);
    // open：ComboBox 等展开态（未设置会回退 egui 默认灰，脱离 palette）；
    // disabled 无独立档（0.37 走 Visuals::disable() 自动灰化）
    w.open = w.hovered.clone();

    // 间距节奏（4px 网格；ui-style.md §2.3）
    style.spacing.button_padding = Vec2::new(12.0, 6.0);
    style.spacing.item_spacing = Vec2::new(8.0, 8.0);
    style.spacing.interact_size.y = 28.0;
    // 界面文字不可选中（egui 默认 true 使所有 Label 悬浮显示 I-beam 编辑光标——
    // 「设置」等 chrome 文字像编辑态，2026-11-16 用户反馈）；hosts 内容区按行
    // 显式 Label::selectable(true)（draw_hosts_code_view），可复制语义只在内容区
    style.interaction.selectable_labels = false;

    // 字阶（FontId.size = 逻辑像素，无 CSS pt 换算——评审 P1-1；ui-style.md §2.3）
    // Heading 用 ui-bold 命名族（Segoe Bold → Inter-SemiBold 回落）
    style.text_styles = [
        (
            TextStyle::Heading,
            FontId::new(16.0, FontFamily::Name(BOLD_FAMILY.into())),
        ),
        (TextStyle::Body, FontId::proportional(14.0)),
        (TextStyle::Button, FontId::proportional(14.0)),
        (TextStyle::Small, FontId::proportional(12.0)),
        (TextStyle::Monospace, FontId::monospace(13.0)),
    ]
    .into();

    style
}

/// 深浅各装一份 Style（`set_style_of` 已含 visuals/spacing/text_styles，不做
/// 两次赋值——评审 P2-2），随后按偏好生效
pub fn install_styles(ctx: &Context) {
    ctx.set_style_of(Theme::Dark, build_style(Theme::Dark));
    ctx.set_style_of(Theme::Light, build_style(Theme::Light));
}

pub fn apply_preference(ctx: &Context, pref: egui::ThemePreference) {
    ctx.set_theme(pref);
}

/// 实底按钮（保存/删除/确认导入等 primary/danger，§8.2）：自绘 hover/pressed——
/// egui 0.37 显式 `.fill()` 会覆盖全局状态档（button.rs widget_style 后无条件
/// frame.fill(fill)），hover/pressed 无反馈；本 helper 复刻 Button 尺寸
/// （button_padding + Button 字阶）并做 Fluent 状态交替：hover 提亮 10%、
/// pressed 压暗 12% + 下移 1px；disabled 压暗混底色（禁用不止视于 hover）
pub fn filled_button(
    ui: &mut Ui,
    text: impl Into<WidgetText>,
    fill: Color32,
    enabled: bool,
) -> egui::Response {
    let p = palette(ui.ctx().theme());
    let label: String = text.into().text().to_string();
    let font_id = egui::FontId::proportional(ui.text_style_height(&TextStyle::Button));
    let galley = ui.painter().layout_no_wrap(label.clone(), font_id, p.accent_fg);
    let padding = ui.style().spacing.button_padding;
    let size = galley.size() + 2.0 * padding;
    let (rect, resp) = ui.allocate_exact_size(
        size,
        if enabled {
            Sense::click()
        } else {
            Sense::hover()
        },
    );
    let (fill, dy) = if !enabled {
        (mix_colors(fill, p.window_bg, 0.45), 0.0)
    } else if resp.is_pointer_button_down_on() {
        (mix_colors(fill, Color32::BLACK, 0.12), 1.0)
    } else if resp.hovered() {
        (mix_colors(fill, p.accent_fg, 0.10), 0.0)
    } else {
        (fill, 0.0)
    };
    let rect = rect.translate(Vec2::new(0.0, dy));
    ui.painter_at(rect)
        .rect_filled(rect, CornerRadius::same(4), fill);
    ui.painter().galley(
        egui::Pos2::new(
            rect.left() + padding.x,
            rect.center().y - 0.5 * galley.size().y,
        ),
        galley,
        p.accent_fg,
    );
    paint_focus_ring(ui, &resp, rect, 4);
    resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, enabled, label.clone()));
    resp
}

/// MDL2 图标 → RichText（Proportional 族；§8.1 图标一律经此构造，禁止放进
/// 命名字体族文本）
pub fn icon_text(code: char, size: f32) -> egui::RichText {
    egui::RichText::new(code.to_string())
        .size(size)
        .family(FontFamily::Proportional)
}

// -- Fluent 2 控件（ui-style.md §8.2）-----------------------------------------

/// Fluent ToggleSwitch（§8.2 用户拍板规格）：40×20 胶囊 + 12px 圆钮，
/// 0.12s 滑动动画；on = accent（蓝）、off = 灰。
/// 点击翻转（返回后的 Response 已 consumed 点击），widget_info 标注状态
pub fn toggle_switch(ui: &mut Ui, on: &mut bool) -> egui::Response {
    let size = Vec2::new(40.0, 20.0);
    let (rect, mut resp) = ui.allocate_exact_size(size, egui::Sense::click());
    if resp.clicked() {
        *on = !*on;
        resp.mark_changed();
    }
    let ctx = ui.ctx().clone();
    let p = palette(ctx.theme());
    // 滑动动画：0 → 1（off → on）
    let t = ctx.animate_value_with_time(resp.id, if *on { 1.0 } else { 0.0 }, 0.12);
    // hover 档（§8.2）：off 态 rest=border_focus，hover 加深一档（两主题同向；
    // 深色下 hover_bg 比 rest 更暗会互相抵消，不能用 hover_bg），on 态 accent 保持
    let off_bg = if resp.hovered() {
        mix_colors(p.border_focus, Color32::BLACK, 0.14)
    } else {
        p.border_focus
    };
    let bg = mix_colors(off_bg, p.accent, t);
    let painter = ui.painter_at(rect);
    painter.rect_filled(rect, CornerRadius::same(size.y as u8 / 2), bg);
    let knob_r = 6.0; // 12px 直径
    let knob_x = egui::lerp(
        (rect.left() + 4.0 + knob_r)..=(rect.right() - 4.0 - knob_r),
        t,
    );
    painter.circle_filled(egui::pos2(knob_x, rect.center().y), knob_r, p.accent_fg);
    paint_focus_ring(ui, &resp, rect, 10);
    resp.widget_info(|| {
        egui::WidgetInfo::selected(
            egui::Role::CheckBox,
            ui.is_enabled(),
            *on,
            if *on { "开启" } else { "关闭" },
        )
    });
    resp
}

/// 键盘焦点环（§8.2 可达性）：Tab 聚焦的自绘控件画 1.5px accent 圆角描边——
/// Space/Enter 实际可触发（Sense::click 含 FOCUSABLE），无环则焦点全隐形。
/// 定义在 theme.rs（唯一依赖 palette），ui.rs 各自绘控件共用
pub fn paint_focus_ring(ui: &Ui, resp: &egui::Response, rect: Rect, radius: u8) {
    if resp.has_focus() {
        ui.painter_at(rect).rect_stroke(
            rect,
            CornerRadius::same(radius),
            egui::Stroke::new(1.5, palette(ui.ctx().theme()).accent),
            egui::StrokeKind::Inside,
        );
    }
}

/// 两色线性插值（a 向 b 走 t∈[0,1]；Color32 无内建 mix，手写 u8 插值；
/// 只支持不透明色——调用处 fill 均为实底）
pub fn mix_colors(a: Color32, b: Color32, t: f32) -> Color32 {
    let lr = a.r() as f32 + (b.r() as f32 - a.r() as f32) * t;
    let lg = a.g() as f32 + (b.g() as f32 - a.g() as f32) * t;
    let lb = a.b() as f32 + (b.b() as f32 - a.b() as f32) * t;
    Color32::from_rgb(lr as u8, lg as u8, lb as u8)
}

/// hosts 行语法高亮（ui-style.md §7.2 纯函数，可单测；只读视图仍用）：
/// - `RUST_SWITCHHOSTS_CONTENT` 标记行 → accent 加粗
/// - `#` 开头整行注释色
/// - 非注释行：首 token 为 IP → syntax_ip，其余主机名 text_primary
pub fn hosts_line_job(line: &str, p: &Palette) -> egui::text::LayoutJob {
    use egui::text::{ByteIndex, LayoutJob, LayoutSection, TextFormat, TextWrapping};
    let mono = FontId::monospace(13.0);
    let base = TextFormat::simple(mono.clone(), p.text_primary);
    let mut job = LayoutJob {
        text: String::new(),
        sections: Vec::new(),
        wrap: TextWrapping::no_max_width(),
        break_on_newline: false,
        ..Default::default()
    };
    let push = |job: &mut LayoutJob, s: &str, color: Color32| {
        let start = job.text.len();
        job.text.push_str(s);
        let mut fmt = base.clone();
        fmt.color = color;
        job.sections.push(LayoutSection {
            leading_space: 0.0,
            byte_range: ByteIndex(start)..ByteIndex(job.text.len()),
            format: fmt,
        });
    };
    let trimmed = line.trim_start();
    let is_marker = trimmed.starts_with('#')
        && (trimmed.contains("RUST_SWITCHHOSTS_CONTENT_START")
            || trimmed.contains("RUST_SWITCHHOSTS_CONTENT_END"));
    if is_marker {
        push(&mut job, line, p.accent);
    } else if trimmed.starts_with('#') || trimmed.trim().is_empty() {
        push(&mut job, line, p.syntax_comment);
    } else {
        // 非注释：首 token 为合法 IP → 高亮，其余 → 正文色
        let first = line.split_whitespace().next().unwrap_or("");
        let is_ip = first.parse::<std::net::IpAddr>().is_ok();
        if is_ip {
            let ip_len = first.len().min(line.len());
            push(&mut job, &line[..ip_len], p.syntax_ip);
            push(&mut job, &line[ip_len..], p.text_primary);
        } else {
            push(&mut job, line, p.text_primary);
        }
    }
    job
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Mutex, PoisonError};
    use egui::TextStyle;

    #[test]
    fn t_hosts_line_job_highlight() {
        // ui-style.md §7.2：标记行 accent / 注释行 comment / IP 行双色 / 普通行正文
        let p = &DARK;
        let marker = hosts_line_job("# --- RUST_SWITCHHOSTS_CONTENT_START ---", p);
        assert_eq!(marker.sections.len(), 1);
        assert_eq!(marker.sections[0].format.color, p.accent);

        let comment = hosts_line_job("# GitHub520 Host Start", p);
        assert_eq!(comment.sections.len(), 1);
        assert_eq!(comment.sections[0].format.color, p.syntax_comment);

        let blank = hosts_line_job("   ", p);
        assert_eq!(blank.sections[0].format.color, p.syntax_comment);

        let ip_line = hosts_line_job("127.0.0.1 localhost # 备注", p);
        assert_eq!(ip_line.sections.len(), 2, "IP + 剩余两段");
        assert_eq!(ip_line.sections[0].format.color, p.syntax_ip);
        assert_eq!(
            &ip_line.text[..ip_line.sections[0].byte_range.end.0],
            "127.0.0.1"
        );
        assert_eq!(ip_line.sections[1].format.color, p.text_primary);

        let ipv6 = hosts_line_job("::1 localhost", p);
        assert_eq!(ipv6.sections[0].format.color, p.syntax_ip, "IPv6 同样高亮");

        let no_ip = hosts_line_job("not-an-ip foo", p);
        assert_eq!(no_ip.sections.len(), 1);
        assert_eq!(no_ip.sections[0].format.color, p.text_primary);
    }

    #[test]
    fn t_build_style_key_mappings() {
        // 评审 P2-3：token → egui 槽位映射钉死，防未来改错槽位无感
        let d = build_style(Theme::Dark);
        assert_eq!(d.visuals.window_fill, DARK.window_bg);
        assert_eq!(d.visuals.panel_fill, DARK.panel_bg);
        assert_eq!(d.visuals.extreme_bg_color, DARK.input_bg);
        assert_eq!(d.visuals.selection.bg_fill, DARK.selected_bg);
        assert_eq!(
            d.visuals.selection.stroke.color, DARK.accent,
            "TextEdit 聚焦环 = accent"
        );
        assert_eq!(d.visuals.hyperlink_color, DARK.accent);
        assert_eq!(d.visuals.warn_fg_color, DARK.warning);
        assert_eq!(d.visuals.error_fg_color, DARK.danger);
        assert_eq!(d.visuals.widgets.inactive.weak_bg_fill, DARK.panel_bg);
        assert_eq!(d.visuals.widgets.hovered.weak_bg_fill, DARK.hover_bg);
        // active = 按下态（pressed_bg），选中淡底走 selected_bg 不混用
        assert_eq!(d.visuals.widgets.active.weak_bg_fill, DARK.pressed_bg);
        assert_eq!(d.visuals.widgets.open, d.visuals.widgets.hovered);
        assert_eq!(
            d.visuals.widgets.inactive.fg_stroke.color,
            DARK.text_primary
        );
        // 圆角双档（Fluent：控件 4 / 窗口菜单 8）
        assert_eq!(d.visuals.window_corner_radius, CornerRadius::same(8));
        assert_eq!(d.visuals.menu_corner_radius, CornerRadius::same(8));
        assert_eq!(
            d.visuals.widgets.inactive.corner_radius,
            CornerRadius::same(4)
        );
        // 间距与字阶（ui-style.md §2.3；FontId.size = 逻辑像素）
        assert_eq!(d.spacing.button_padding, Vec2::new(12.0, 6.0));
        assert_eq!(d.spacing.item_spacing, Vec2::new(8.0, 8.0));
        assert_eq!(d.spacing.interact_size.y, 28.0);
        assert_eq!(d.text_styles[&TextStyle::Heading].size, 16.0);
        assert_eq!(
            d.text_styles[&TextStyle::Heading].family,
            FontFamily::Name("ui-bold".into()),
            "v0.5 Heading 族 = ui-bold（Segoe Bold → Inter 兜底）"
        );
        assert_eq!(d.text_styles[&TextStyle::Body].size, 14.0);
        assert_eq!(d.text_styles[&TextStyle::Button].size, 14.0);
        assert_eq!(d.text_styles[&TextStyle::Small].size, 12.0);
        assert_eq!(d.text_styles[&TextStyle::Monospace].size, 13.0);
        // 浅色对称抽查（accent #005FB8，ui-style.md §8.1）
        let l = build_style(Theme::Light);
        assert_eq!(l.visuals.extreme_bg_color, LIGHT.input_bg);
        assert_eq!(l.visuals.panel_fill, LIGHT.panel_bg);
        assert_eq!(l.visuals.selection.stroke.color, LIGHT.accent);
        assert_eq!(l.visuals.widgets.hovered.weak_bg_fill, LIGHT.hover_bg);
    }

    #[test]
    fn t_fluent_tokens() {
        // ui-style.md §8：accent 深浅两值、danger.press 深浅同值、选中底随主题派生
        assert_eq!(DARK.accent, rgb(0x00, 0x78, 0xD4), "深色 accent #0078D4");
        assert_eq!(LIGHT.accent, rgb(0x00, 0x5F, 0xB8), "浅色 accent #005FB8");
        assert_eq!(DARK.danger_press, rgb(0xC4, 0x2B, 0x1C), "Win11 close 红");
        assert_eq!(LIGHT.danger_press, DARK.danger_press, "深浅同值");
        assert_ne!(DARK.selected_bg, DARK.panel_bg, "选中底与面板底可区分");
        assert_ne!(LIGHT.selected_bg, LIGHT.panel_bg);
    }

    // -- UI 快照回归基座（AGENTS.md §6.1）------------------------------------
    // kittest 渲染进内存（不开真窗口），基准图入库 tests/snapshots/。
    // 确定性规则（每条必守，范本 = egui-fluent2 tests/）：内置字体（不调
    // install_fonts——系统 Segoe 因机器而异）+ allow_missing_glyphs（缺字形渲染
    // 替换形，确定不 panic）+ with_context_setup 钉 Style（不晚于首帧布局）+
    // with_theme 钉主题；有意改视觉 UPDATE_SNAPSHOTS=true 重生成基准，无意漂移
    // 即红灯。

    use egui_kittest::kittest::{NodeT, Queryable};

    /// wgpu 无头设备并行创建在本机会驱动级崩溃（STATUS_ACCESS_VIOLATION，RDP
    /// 会话对并发 GPU 实例敏感）——快照渲染经此锁全局串行；断言测试不渲染、
    /// 不受影响（范本同款，egui-fluent2 tests/check_box.rs）
    static RENDER_LOCK: Mutex<()> = Mutex::new(());

    fn button_harness(theme: egui::Theme) -> egui_kittest::Harness<'static, u32> {
        egui_kittest::Harness::builder()
            .with_size(egui::vec2(180.0, 64.0))
            .allow_missing_glyphs()
            .with_theme(theme)
            .with_context_setup(install_styles)
            .build_ui_state(
                |ui, clicks| {
                    egui::CentralPanel::default().show(ui, |ui| {
                        let p = palette(ui.ctx().theme());
                        if filled_button(ui, "Apply", p.accent, true).clicked() {
                            *clicks += 1;
                        }
                    });
                },
                0u32,
            )
    }

    #[test]
    fn t_snapshot_filled_button_dark() {
        let _g = RENDER_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
        let mut h = button_harness(egui::Theme::Dark);
        h.step();
        h.snapshot("filled-button-dark");
        // 层 1 交互断言：可访问性名可查 + 构造点击命中回调（无真窗口）
        h.get_by_label("Apply").click();
        h.run();
        assert_eq!(*h.state(), 1, "filled_button 构造点击应命中回调");
    }

    #[test]
    fn t_snapshot_filled_button_light() {
        let _g = RENDER_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
        let mut h = button_harness(egui::Theme::Light);
        h.step();
        h.snapshot("filled-button-light");
    }
}
