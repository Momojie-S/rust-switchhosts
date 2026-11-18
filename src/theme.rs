//! 视觉主题门面（ui-style.md §8 是唯一设计依据，v0.5 Fluent 2 / Windows 11 定稿）：
//! - 单一真源在自研库 egui-fluent2（palette / 双 Style / 字体装链 / 图标码位），
//!   本模块 `pub use` 转发，调用点零改动；token 变更只改库侧
//! - 项目特有件：install_styles 项目装配包装（库版 + 三差异槽位恢复，10-ui §1）、
//!   SyntaxColors（hosts 语法高亮两 token，项目专属语义）、hosts_line_job、
//!   filled_button / toggle_switch / paint_focus_ring（阶段二控件迁移时统一到库）
//! - Inter 兜底字节常量留项目（assets/fonts/）：main.rs 经 FontFallback 传入库
//!   install_fonts（字体栈安装规则见库 fonts.rs 模块文档）
//!
//! state 层只存 `ThemePref` 偏好；egui 副作用全部在本模块与 ui.rs logic()。

use egui::{
    Color32, Context, CornerRadius, FontId, Sense, TextStyle, Theme, Ui, Vec2, Visuals,
    WidgetText, emath::Rect, style::Selection,
};

// ---------------------------------------------------------------------------
// 库件转发（语义逐值一致，pub use 后调用点零改动）
// ---------------------------------------------------------------------------

// bin crate 无外部 API 面：DARK/LIGHT 现无 crate 内非测试消费者（token 取值
// 统一走 palette()），但转发是门面契约的一部分（调用点可直接引用常量名）；
// bin 的 pub use 未被 crate 内消费会触发 unused_imports，仅对这两项局部豁免
#[allow(unused_imports)]
pub use egui_fluent2::{DARK, LIGHT};
pub use egui_fluent2::{Palette, apply_preference, icon, icon_text, mix_colors, palette};
// 阶段二组件迁移转发（一组件一行，随消费位落门面）：ui.rs 两处下拉
// （编辑弹窗刷新间隔 / 设置弹窗界面字号）+ 四处单行文本框
// （列表过滤框 / 编辑弹窗标题与 URL / 设置·apply 后置命令）
// + 首启导入反馈信息条（库 info_bar，三态 severity 映射）
// + 三处加载占位进度环（编辑弹窗刷新位 / 验证解析钮位 / 验证面板 in_flight 行）
// + 四弹窗换库内容对话框（删除确认 / 区块冲突三选 / 导入错误 / 导入预览）：
//   函数 + 参数集 builder + 命令钮档与结果两枚举
pub use egui_fluent2::combo_box;
pub use egui_fluent2::progress_ring;
pub use egui_fluent2::text_edit_with_hint;
// hosts 正文多行编辑器（阶段二迁移⑥）：官方 TextBox 单模板，Wrap 单档
pub use egui_fluent2::multiline_text_edit;
pub use egui_fluent2::{info_bar, InfoBarSeverity};
// 枚举核实结论（r1-I3 / r3 自核，对库源码 src/widgets/content_dialog.rs 逐字核对）：
// ContentDialogButton 四成员 None/Primary/Secondary/Close（None = 未设默认钮，
//   new 的默认值）；ContentDialogResult 三成员 None/Primary/Secondary——无 Close
//   成员，关钮点击与 Esc 两路同归 None（官方「非命令关闭」语义），程序关闭不发
//   Result。两者勿混：Button 档用于 default_button 属性，Result 是返回值/回调面
pub use egui_fluent2::{content_dialog, ContentDialog, ContentDialogButton, ContentDialogResult};
// INFOBAR_CLOSE_BUTTON_LABEL 唯一消费位在 cfg(test) 断言（bin 编译单元
// 零消费触发 unused_imports）——DARK/LIGHT 先例同款局部豁免
#[allow(unused_imports)]
pub use egui_fluent2::INFOBAR_CLOSE_BUTTON_LABEL;

// ---------------------------------------------------------------------------
// hosts 语法高亮 token（hosts 行高亮是本项目专属语义，不进库 Palette）：
// 仅 hosts_line_job 消费
// ---------------------------------------------------------------------------

/// hosts 行语法高亮配色（ui-style.md §7.2）
pub struct SyntaxColors {
    /// 注释行（`#` 开头与空白行）
    pub comment: Color32,
    /// IP token（非注释行首 token 为合法 IP）
    pub ip: Color32,
}

/// 深色语法高亮
pub const SYNTAX_DARK: SyntaxColors = SyntaxColors {
    comment: Color32::from_rgb(0x6A, 0x99, 0x55),
    ip: Color32::from_rgb(0x61, 0xAF, 0xEF),
};

/// 浅色语法高亮
pub const SYNTAX_LIGHT: SyntaxColors = SyntaxColors {
    comment: Color32::from_rgb(0x3C, 0x80, 0x51),
    ip: Color32::from_rgb(0x09, 0x69, 0xDA),
};

/// 语法高亮取色（与 palette 同款约定：每帧传 `ctx.theme()`，禁止缓存 Theme）
pub fn syntax_colors(theme: Theme) -> &'static SyntaxColors {
    match theme {
        Theme::Dark => &SYNTAX_DARK,
        Theme::Light => &SYNTAX_LIGHT,
    }
}

// ---------------------------------------------------------------------------
// Inter 兜底字节（库不内嵌资产，经 FontFallback 传入库 install_fonts——调用位
// main.rs 启动序）
// ---------------------------------------------------------------------------

/// Inter Regular 兜底字节（Segoe 正文缺失时同槽回落）
pub const INTER_REGULAR: &[u8] = include_bytes!("../assets/fonts/Inter-Regular.ttf");
/// Inter SemiBold 兜底字节（Segoe Bold 缺失时 Heading 回落，族名不变）
pub const INTER_SEMIBOLD: &[u8] = include_bytes!("../assets/fonts/Inter-SemiBold.ttf");

// ---------------------------------------------------------------------------
// 双 Style 装配（库版 + 项目差异点恢复）
// ---------------------------------------------------------------------------

/// 深浅各装一份库版 Style（`set_style_of` 已含 visuals/spacing/text_styles，不做
/// 两次赋值），随后**两主题各修三差异槽位**（取值自 `ctx.style_of` 克隆后
/// `set_style_of` 回写）：
/// - `selection` 整对恢复现状（bg_fill=selected_bg 淡底、stroke=accent）——egui
///   0.37 此槽双职：`stroke.color` 兼**选中文本前景色**与**聚焦 TextEdit 边框**；
///   单行四处与 hosts 多行编辑器均已迁库（聚焦=accent 下划线，不走本槽），
///   本槽聚焦边框消费位清零——「库版 accent 实底成对演进」议题随之消解，
///   整对维持现状恢复点（stroke=accent 兼选中文字色，2026-11-19 裁定）
/// - `popup_shadow` 恢复 egui 基线——项目 Modal 弹窗（Frame::popup）与 tooltip
///   消费此槽，ui-style.md §1「window/popup 阴影保留 egui 默认」裁定延续
///   ——**阶段二弹层语言重议时重审**
///
/// `text_cursor` 采库版 accent 不动（唯一采纳演进，唯一预期视觉变化）
pub fn install_styles(ctx: &Context) {
    egui_fluent2::install_styles(ctx);
    for theme in [Theme::Dark, Theme::Light] {
        let p = palette(theme);
        let mut style = (*ctx.style_of(theme)).clone();
        let v = &mut style.visuals;
        v.selection = Selection {
            bg_fill: p.selected_bg,
            stroke: egui::Stroke::new(1.0, p.accent),
        };
        v.popup_shadow = match theme {
            Theme::Dark => Visuals::dark().popup_shadow,
            Theme::Light => Visuals::light().popup_shadow,
        };
        ctx.set_style_of(theme, style);
    }
}

/// 实底按钮（保存/删除/确认导入等 primary/danger，§8.2）：自绘 hover/pressed——
/// egui 0.37 显式 `.fill()` 会覆盖全局状态档（button.rs widget_style 后无条件
/// frame.fill(fill)），hover/pressed 无反馈；本 helper 复刻 Button 尺寸
/// （button_padding + Button 字阶）并做 Fluent 状态交替：hover 提亮 10%、
/// pressed 压暗 12% + 下移 1px；disabled 压暗混底色（禁用不止视于 hover）。
/// 库重建 button 控件后迁出（阶段二）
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

/// Fluent ToggleSwitch（§8.2 用户拍板规格）：40×20 胶囊 + 12px 圆钮，
/// 0.12s 滑动动画；on = accent（蓝）、off = 灰。
/// 点击翻转（返回后的 Response 已 consumed 点击），widget_info 标注状态。
/// 库重建 toggle-switch 控件后迁出（阶段二）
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
/// 定义在 theme.rs（唯一依赖 palette），ui.rs 各自绘控件共用。
/// 留项目自持、不转发库版（决策 D10）：库版无 `has_focus` 门控（门控在库各控件
/// 调用点）且描边 Inside→Outside 语义已变，同签名转发会编译通过但每帧常亮画环
/// ——阶段二控件迁移统一到库约定后重审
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

/// hosts 行语法高亮（ui-style.md §7.2 纯函数，可单测；只读视图仍用）：
/// - `RUST_SWITCHHOSTS_CONTENT` 标记行 → accent 加粗
/// - `#` 开头整行注释色（SyntaxColors.comment）
/// - 非注释行：首 token 为 IP → SyntaxColors.ip，其余主机名 text_primary
pub fn hosts_line_job(line: &str, p: &Palette, sc: &SyntaxColors) -> egui::text::LayoutJob {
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
        push(&mut job, line, sc.comment);
    } else {
        // 非注释：首 token 为合法 IP → 高亮，其余 → 正文色
        let first = line.split_whitespace().next().unwrap_or("");
        let is_ip = first.parse::<std::net::IpAddr>().is_ok();
        if is_ip {
            let ip_len = first.len().min(line.len());
            push(&mut job, &line[..ip_len], sc.ip);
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
    use crate::testutil;

    use egui::{FontFamily, TextStyle};

    #[test]
    fn t_hosts_line_job_highlight() {
        // ui-style.md §7.2：标记行 accent / 注释行 comment / IP 行双色 / 普通行正文
        let p = &DARK;
        let sc = &SYNTAX_DARK;
        let marker = hosts_line_job("# --- RUST_SWITCHHOSTS_CONTENT_START ---", p, sc);
        assert_eq!(marker.sections.len(), 1);
        assert_eq!(marker.sections[0].format.color, p.accent);

        let comment = hosts_line_job("# GitHub520 Host Start", p, sc);
        assert_eq!(comment.sections.len(), 1);
        assert_eq!(comment.sections[0].format.color, sc.comment);

        let blank = hosts_line_job("   ", p, sc);
        assert_eq!(blank.sections[0].format.color, sc.comment);

        let ip_line = hosts_line_job("127.0.0.1 localhost # 备注", p, sc);
        assert_eq!(ip_line.sections.len(), 2, "IP + 剩余两段");
        assert_eq!(ip_line.sections[0].format.color, sc.ip);
        assert_eq!(
            &ip_line.text[..ip_line.sections[0].byte_range.end.0],
            "127.0.0.1"
        );
        assert_eq!(ip_line.sections[1].format.color, p.text_primary);

        let ipv6 = hosts_line_job("::1 localhost", p, sc);
        assert_eq!(ipv6.sections[0].format.color, sc.ip, "IPv6 同样高亮");

        let no_ip = hosts_line_job("not-an-ip foo", p, sc);
        assert_eq!(no_ip.sections.len(), 1);
        assert_eq!(no_ip.sections[0].format.color, p.text_primary);
    }

    #[test]
    fn t_build_style_key_mappings() {
        // 项目装配测试（20-api §2.3）：经项目 install_styles 装配后从 ctx 读回
        // （Arc<Style>）断言，守装配生效 + 三恢复点不被库版覆没；承接原 build_style
        // 测试全部断言条目（禁净删）+ 差异点断言（10-ui §1：三恢复 + 一采纳）。
        // 如实定位：本测试 = 装配生效与差异点守备，非全量逐槽守备（全量守备归库侧
        // style 测试，r3-I1）
        let ctx = egui::Context::default();
        install_styles(&ctx);
        let d = ctx.style_of(Theme::Dark);
        assert_eq!(d.visuals.window_fill, DARK.window_bg);
        assert_eq!(d.visuals.panel_fill, DARK.panel_bg);
        assert_eq!(d.visuals.extreme_bg_color, DARK.input_bg);
        // 差异点（装配恢复现状恢复点，2026-11-19 裁定：聚焦边框消费位已随单行
        // 四处+多行编辑器迁库清零——描边兼选中文字色，非聚焦环语义）
        assert_eq!(d.visuals.selection.bg_fill, DARK.selected_bg);
        assert_eq!(
            d.visuals.selection.stroke.color, DARK.accent,
            "选区描边 = accent（兼选中文字色）"
        );
        // 差异点（装配恢复现状，阶段二控件迁移时重审）：弹层阴影恢复 egui 基线
        assert_eq!(d.visuals.popup_shadow, Visuals::dark().popup_shadow);
        // 差异点（采纳库版，唯一视觉演进）：光标 accent
        assert_eq!(d.visuals.text_cursor.stroke.color, DARK.accent);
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
        let l = ctx.style_of(Theme::Light);
        assert_eq!(l.visuals.extreme_bg_color, LIGHT.input_bg);
        assert_eq!(l.visuals.panel_fill, LIGHT.panel_bg);
        assert_eq!(l.visuals.selection.stroke.color, LIGHT.accent);
        assert_eq!(l.visuals.widgets.hovered.weak_bg_fill, LIGHT.hover_bg);
    }

    #[test]
    fn t_icon_forward_codepoints() {
        // 图标转发编译面（40-acceptance A5）：转发库 icons 后三码位与项目旧值
        // 逐位相等（E946/E7BA/E73E，其余常量由 ui.rs 21 处消费面编译把关）
        assert_eq!(icon::INFO, '\u{E946}');
        assert_eq!(icon::WARNING, '\u{E7BA}');
        assert_eq!(icon::CHECKMARK, '\u{E73E}');
    }

    #[test]
    fn t_fluent_tokens() {
        // ui-style.md §8：accent 深浅两值、danger.press 深浅同值、选中底随主题派生
        assert_eq!(
            DARK.accent,
            Color32::from_rgb(0x00, 0x78, 0xD4),
            "深色 accent #0078D4"
        );
        assert_eq!(
            LIGHT.accent,
            Color32::from_rgb(0x00, 0x5F, 0xB8),
            "浅色 accent #005FB8"
        );
        assert_eq!(
            DARK.danger_press,
            Color32::from_rgb(0xC4, 0x2B, 0x1C),
            "Win11 close 红"
        );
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

    use egui_kittest::kittest::Queryable;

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
        let _g = testutil::render_lock();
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
        let _g = testutil::render_lock();
        let mut h = button_harness(egui::Theme::Light);
        h.step();
        h.snapshot("filled-button-light");
    }
}
