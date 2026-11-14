//! 视觉主题（ui-style.md 是唯一设计依据）：
//! - 深浅两套完整 Style（增量构造，保住 0.37 新增槽位如 ImeComposition）
//! - Inter 字体安装（add_font，禁止 set_fonts——整体替换会抹掉图标字体）
//! - palette 手绘位取色（每帧经 `palette(ctx.theme())` 取，禁止缓存 Theme）
//!
//! state 层只存 `ThemePref` 偏好；egui 副作用全部在本模块与 ui.rs logic()。

use egui::{
    Context, CornerRadius, FontData, FontFamily, FontId, FontInsert, FontPriority,
    InsertFontFamily, Style, TextStyle, Theme, Ui, Vec2, Visuals, WidgetText, style::Selection,
};
use log::info;
use std::sync::OnceLock;

// -- 设计 token（ui-style.md §2，实现验收标准）-------------------------------

pub struct Palette {
    pub window_bg: Color32,
    pub panel_bg: Color32,
    pub input_bg: Color32,
    pub hover_bg: Color32,
    pub selected_bg: Color32,
    pub border_default: Color32,
    pub border_focus: Color32,
    pub border_strong: Color32,
    pub text_primary: Color32,
    pub text_secondary: Color32,
    /// 占位/空态等弱化手绘文字（egui 禁用态走 disabled_alpha，无独立槽位）
    pub text_muted: Color32,
    pub accent: Color32,
    /// accent 底上的反白文字（primary_button 用）
    pub accent_fg: Color32,
    pub success: Color32,
    pub warning: Color32,
    pub danger: Color32,
    pub faint_bg: Color32,
    pub code_bg: Color32,
}

use egui::Color32;
const fn rgb(r: u8, g: u8, b: u8) -> Color32 {
    Color32::from_rgb(r, g, b)
}

/// 深色主题（默认）：Linear/Raycast 式近黑深灰 + 蓝 accent + Primer 状态色
pub const DARK: Palette = Palette {
    window_bg: rgb(0x17, 0x18, 0x1A),
    panel_bg: rgb(0x1D, 0x1F, 0x22),
    input_bg: rgb(0x13, 0x14, 0x16),
    hover_bg: rgb(0x26, 0x28, 0x2C),
    selected_bg: rgb(0x2B, 0x2E, 0x33),
    border_default: rgb(0x2C, 0x2F, 0x33),
    border_focus: rgb(0x3A, 0x3D, 0x42),
    border_strong: rgb(0x3A, 0x3D, 0x42),
    text_primary: rgb(0xE8, 0xEA, 0xED),
    text_secondary: rgb(0x9A, 0xA0, 0xA6),
    text_muted: rgb(0x5F, 0x63, 0x68),
    accent: rgb(0x4C, 0x8D, 0xFF),
    accent_fg: rgb(0xFF, 0xFF, 0xFF),
    success: rgb(0x3F, 0xB9, 0x50),
    warning: rgb(0xD2, 0x99, 0x22),
    danger: rgb(0xF8, 0x51, 0x49),
    faint_bg: rgb(0x1A, 0x1C, 0x1F),
    code_bg: rgb(0x1A, 0x1C, 0x1F),
};

/// 浅色主题：Notion/Linear light 式白面板 + 浅灰窗底 + Primer light 状态色
pub const LIGHT: Palette = Palette {
    window_bg: rgb(0xF6, 0xF7, 0xF8),
    panel_bg: rgb(0xFF, 0xFF, 0xFF),
    input_bg: rgb(0xFF, 0xFF, 0xFF),
    hover_bg: rgb(0xEC, 0xEE, 0xF0),
    selected_bg: rgb(0xE8, 0xF0, 0xFE),
    border_default: rgb(0xE1, 0xE3, 0xE6),
    border_focus: rgb(0xC9, 0xCD, 0xD3),
    border_strong: rgb(0xD0, 0xD3, 0xD8),
    text_primary: rgb(0x24, 0x29, 0x2F),
    text_secondary: rgb(0x57, 0x60, 0x6A),
    text_muted: rgb(0x6E, 0x77, 0x81),
    accent: rgb(0x09, 0x69, 0xDA),
    accent_fg: rgb(0xFF, 0xFF, 0xFF),
    success: rgb(0x1A, 0x7F, 0x37),
    warning: rgb(0x9A, 0x67, 0x00),
    danger: rgb(0xCF, 0x22, 0x2E),
    faint_bg: rgb(0xF0, 0xF1, 0xF3),
    code_bg: rgb(0xF0, 0xF1, 0xF3),
};

/// 手绘位取色唯一入口：**每帧传 `ctx.theme()`**（system 模式下 OS 深浅切换时
/// 手绘位跟随），禁止启动时缓存 Theme（ui-style.md §5 评审 P2-1）
pub fn palette(theme: Theme) -> &'static Palette {
    match theme {
        Theme::Dark => &DARK,
        Theme::Light => &LIGHT,
    }
}

// -- 字体（ui-style.md §3）--------------------------------------------------

const INTER_REGULAR: &[u8] = include_bytes!("../assets/fonts/Inter-Regular.ttf");
const INTER_SEMIBOLD: &[u8] = include_bytes!("../assets/fonts/Inter-SemiBold.ttf");

/// Inter 两字重（OFL 许可；仅 include_bytes，单 exe 内嵌）。
/// **只用 `add_font`**：按名幂等追加；`set_fonts` 是整体替换语义，会抹掉已装
/// 字体（含图标字体）——评审 P1-5。中文继续走 eframe system_fonts 的
/// DirectWrite 系统兜底（`system_font_fallback` 默认 true，不动）。
pub fn install_fonts(ctx: &Context) {
    static DONE: OnceLock<()> = OnceLock::new();
    if DONE.set(()).is_err() {
        return;
    }
    // 正文/按钮等拉丁与数字：Proportional 最高优先（压过默认 Ubuntu-Light）
    ctx.add_font(FontInsert::new(
        "inter",
        FontData::from_static(INTER_REGULAR),
        vec![InsertFontFamily {
            family: FontFamily::Proportional,
            priority: FontPriority::Highest,
        }],
    ));
    // 页头 semibold：独立命名字体族，由 text_styles 的 Heading 槽引用；
    // 缺字形（中文）经 epaint 跨族 fallback → 系统字体
    ctx.add_font(FontInsert::new(
        "inter-semibold",
        FontData::from_static(INTER_SEMIBOLD),
        vec![InsertFontFamily {
            family: FontFamily::Name("inter-semibold".into()),
            priority: FontPriority::Highest,
        }],
    ));
    info!("字体安装完成：Inter Regular/SemiBold（拉丁），中文走系统兜底");
}

// -- 双 Style 构造（ui-style.md §2/§5）---------------------------------------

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
    // inactive：按钮/列表行静置态（弱底色 + 默认描边 + 中性文字——勾选标记同槽，
    // 决策：不为 accent 勾染 fg_stroke，ui-style.md §2.1）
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
    // active：按下/选中态 + 聚焦描边（TextEdit 聚焦走 selection.stroke）
    w.active.weak_bg_fill = p.selected_bg;
    w.active.bg_fill = p.selected_bg;
    w.active.bg_stroke = egui::Stroke::new(1.0, p.border_focus);
    w.active.fg_stroke = egui::Stroke::new(1.0, p.text_primary);
    w.active.corner_radius = CornerRadius::same(4);

    // 间距节奏（4px 网格；ui-style.md §2.3）
    style.spacing.button_padding = Vec2::new(12.0, 6.0);
    style.spacing.item_spacing = Vec2::new(8.0, 8.0);
    style.spacing.interact_size.y = 28.0;

    // 字阶（FontId.size = 逻辑像素，无 CSS pt 换算——评审 P1-1；ui-style.md §2.3）
    style.text_styles = [
        (
            TextStyle::Heading,
            FontId::new(16.0, FontFamily::Name("inter-semibold".into())),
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

/// 主按钮：accent 填充 + 反白文字（accent_fg，egui 无 primary 槽位，helper
/// 落地 ui-style.md §2.1）。返回 Button 由调用方 `ui.add` / `ui.add_enabled`
/// 落位（每帧构造，取色即时）
pub fn primary_button(ui: &Ui, text: impl Into<WidgetText>) -> egui::Button<'static> {
    let p = palette(ui.ctx().theme());
    let text = egui::RichText::new(text.into().text()).color(p.accent_fg);
    egui::Button::new(text)
        .fill(p.accent)
        .stroke(egui::Stroke::NONE)
        .min_size(Vec2::ZERO)
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::TextStyle;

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
        assert_eq!(d.visuals.widgets.active.weak_bg_fill, DARK.selected_bg);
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
            FontFamily::Name("inter-semibold".into())
        );
        assert_eq!(d.text_styles[&TextStyle::Body].size, 14.0);
        assert_eq!(d.text_styles[&TextStyle::Button].size, 14.0);
        assert_eq!(d.text_styles[&TextStyle::Small].size, 12.0);
        assert_eq!(d.text_styles[&TextStyle::Monospace].size, 13.0);
        // 浅色对称抽查
        let l = build_style(Theme::Light);
        assert_eq!(l.visuals.extreme_bg_color, LIGHT.input_bg);
        assert_eq!(l.visuals.panel_fill, LIGHT.panel_bg);
        assert_eq!(l.visuals.selection.stroke.color, LIGHT.accent);
        assert_eq!(l.visuals.widgets.hovered.weak_bg_fill, LIGHT.hover_bg);
    }
}
