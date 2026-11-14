# UI 风格现代化设计（v0.3，2026-11-14，经设计评审修订）

> 本文是 UI 视觉改造的唯一设计依据，自包含。决策级变更须先改本文再动代码（AGENTS.md §1）。
> 来源：两路调研（2026-11-14，egui 0.37 主题化能力 + 2025–2026 桌面 UI 风格趋势，事实均核对
> docs.rs 0.37 rustdoc / crates.io 依赖 / 官方设计文档）。
> 修订记录：2026-11-14 设计评审（P0-1 design.md §13 非目标冲突未同步、P1-1 字阶换算公式错、
> P1-2 selection.stroke 缺失与 border.focus 落点错、P1-3 fg_stroke 与 accent 勾选冲突、
> P1-4 text.muted 错映射、P1-5 字体安装机制未写死、P1-6 Visuals 构造基线缺失、
> P2-1/2/3/4/5/7/8/10 采纳）——P0/P1 全部采纳，P2 除 P2-6（行高写实测验收值由实现定）、
> P2-9（双 title 收敛列为实现注意）外全部采纳。

## 1. 现状与目标

**现状（为什么显得复古）**：egui 默认样式——Ubuntu-Light 拉丁字体、窗口/侧栏/编辑器一灰到底
无层级、无圆角节奏、无图标、状态色裸用 `Color32::RED/YELLOW`。SwitchHosts 原版被嫌复古的
点（大面积高饱和选中块、层级扁平）在默认样式里以另一种形式存在。

**目标**：开发者工具「现代深色」——Linear/Raycast 式中性深灰分层 + 1px 低透明度描边 +
单一蓝 accent + GitHub Primer 状态色；深色为默认主题，浅色与跟随系统可切换、热切换。
类目内（hosts 工具）没有颜值标杆，对标启动器类应用。

**明确不做**（留痕）：
- Mica/Acrylic 材质：eframe 无内置（issue #3050 多年未落地），window-vibrancy hack 在
  RDP/拖动场景性能与兼容风险高——视觉基座只用不透明纯色
- 自绘无边框圆角窗口：失去原生 resize/阴影/Aero Snap，收益低；Win11 DWM 对系统标题栏
  窗口自动给 8px 圆角，白拿
- Catppuccin 紫调底色：开发者同人审美强，底色放全窗「主题感」过重；仅编辑器语法高亮
  未来可选（本轮不做）
- 层级不靠阴影：深色下阴影几乎不可见，面板层级 = 色块差 + 1px 描边；**浮窗（设置/回收站
  等egui::Window）的 window_shadow/popup_shadow 保留 egui 默认**（仅消除验收歧义，非设计手段）

## 2. 设计 Token（实现验收标准）

### 2.1 深色主题（默认）

| Token | hex | egui 落点 |
|---|---|---|
| `window.bg` | `#17181a` | `visuals.window_fill` |
| `panel.bg` | `#1d1f22` | `visuals.panel_fill` |
| `input.bg`（下沉层） | `#131416` | `visuals.extreme_bg_color`（TextEdit/滚动条；0.37 的 `text_edit_bg_color` 缺省取它） |
| `hover.bg` | `#26282c` | `widgets.hovered.weak_bg_fill` |
| `selected.bg` | `#2b2e33` | `visuals.selection.bg_fill`（0.37 语义含 selectable_label 选中行） |
| `selection.fg / focus.ring` | = `accent` | `visuals.selection.stroke`——**TextEdit 聚焦描边走此槽**（非 active 桶），兼选中文字色 |
| `border.default` | `#2c2f33` | `widgets.{inactive,hovered}.bg_stroke`、`window_stroke` |
| `border.focus` | `#3a3d42` | `widgets.active.bg_stroke`（按钮/交互件按下态描边） |
| `border.strong` | `#3a3d42` | `widgets.noninteractive.bg_stroke`（分隔线/缩进线） |
| `text.primary` | `#e8eaed` | `widgets.{inactive,hovered,active}.fg_stroke`（按钮文字与勾选标记同槽，**决策：均为中性文字色**，checkbox 勾不为 accent——accent 指示一律行内自绘/selection 槽，禁止为实现 accent 勾把 fg_stroke 染蓝） |
| `text.primary`（非交互区） | 同上 | `widgets.noninteractive.fg_stroke` |
| `text.secondary` | `#9aa0a6` | `visuals.weak_text_color`（0.37 槽位；占位/hint/`ui.weak` 均走它） |
| `text.muted` | `#5f6368` | **仅 palette 手绘位用**（禁用/占位性手绘文字）；egui 禁用态走 `disabled_alpha`（保持默认 0.5） |
| `accent` | `#4c8dff` | `selection.stroke`/`hyperlink_color`/手绘指示/主按钮填充；hover 变体 `#5d99ff` 与淡底 `rgba(76,141,255,0.15)` 留给未来手绘位需要时使用（本轮 Palette 无此字段，避免无消费 token） |
| `accent.fg` | `#ffffff` | accent 底上的反白文字（主按钮 helper 用，egui 无 primary 槽位） |
| `success` | `#3fb950` | apply 成功、MCP running、条目 on（Primer dark） |
| `warning` | `#d29922` | 未保存修改、invalid_lines>0；同时落 `visuals.warn_fg_color` |
| `danger` | `#f85149` | 错误、删除按钮；同时落 `visuals.error_fg_color` |
| `faint.bg` | `#1a1c1f` | `visuals.faint_bg_color`（Grid striped） |
| `code.bg` | `#1a1c1f` | `visuals.code_bg_color` |

四态 widget 桶逐桶配置：inactive `weak_bg_fill` = `#1d1f22`、hovered `#26282c`、
active = `#2b2e33` + **border.focus 描边**（评审 P2-7 修正：交互聚焦的 accent 描边走
`selection.stroke`，不落 active 桶）；控件圆角 4px、窗口/菜单 8px（`window_corner_radius`/
`menu_corner_radius`=8、`WidgetVisuals.corner_radius`=4，Fluent 2 双档规范）。
主按钮（accent 填充）经 theme.rs 提供 helper（`Button::fill`），非全局机制。

### 2.2 浅色主题

| Token | hex |
|---|---|
| `window.bg` | `#f6f7f8` |
| `panel.bg` | `#ffffff` |
| `input.bg` | `#ffffff`（描边划界） |
| `hover.bg` | `#eceef0` |
| `selected.bg` | `#e8f0fe`（accent 淡底） |
| `selection.fg / focus.ring` | `#0969da` |
| `border.default / border.strong` | `#e1e3e6` / `#d0d3d8` |
| `border.focus` | `#c9cdd3` |
| `text.primary/secondary/muted` | `#24292f` / `#57606a` / `#6e7781` |
| `accent / accent.fg` | `#0969da` / `#ffffff` |
| `success/warning/danger` | `#1a7f37` / `#9a6700` / `#cf222e`（Primer light） |
| `faint.bg / code.bg` | `#f0f1f3` / `#f0f1f3` |

### 2.3 几何与字阶

- 圆角双档：控件 4px、窗口/菜单/弹窗 8px
- 间距 4px 网格（4/8/12/16/24）；`spacing.button_padding = (12, 6)`、`item_spacing = (8, 8)`、
  `interact_size.y = 28`（列表行/输入框高度基准 ≥28px，实测验收值由实现按该基准微调）
- 字阶：**egui `FontId.size` 语义 = 逻辑像素（直接乘 ppp），无 CSS pt 换算**。落到
  `Style.text_styles`：Heading=16（semibold）、Body=Button=14（regular）、Small=12、
  Monospace=13。semibold 经 Inter-SemiBold 字体族/按 TextStyle 绑定实现
- 滚动条：保持 0.37 默认 floating ScrollStyle（悬浮、静止隐形、hover 展开），颜色随
  `extreme_bg_color`，不另行定制（留痕）

## 3. 字体

- **打包 Inter**（OFL 许可）：`assets/fonts/Inter-Regular.ttf` + `Inter-SemiBold.ttf`
  （约 +300KB/字重），**仅作 `include_bytes!` 源，不参与运行时文件读取**（单 exe 硬约束）
- 安装机制（评审 P1-5 写死）：`ctx.add_font(FontInsert { name, data:
  FontData::from_static(include_bytes!(…)), families: [InsertFontFamily { family:
  Proportional, priority: FontPriority::Highest }] })`——`add_font` 按名幂等追加，
  语义安全；**禁止 `set_fonts`**（整体替换语义，会抹掉 add_font 生态已装字体——
  包括图标字体；此即放弃手工 FontDefinitions 的理由）
- 中文：eframe 0.37 `system_fonts` feature（fontique/DirectWrite）自动兜底零成本补齐，
  `system_font_fallback` 保持默认 true；不打包 MiSans 全同中西文（收益边际，留痕）
- 安装顺序：先 Inter `add_font` → 再 `egui_material_icons::initialize(&ctx)`
  （同为 add_font 机制，天然规避覆盖/顺序问题）
- 等宽：egui 默认 Hack 不动；`Settings.ui_font_scale`（v0.2）继续整套生效
  （`ctx.set_zoom_factor` 乘法机制不变，图标字形矢量栅格化不发糊）

## 4. 图标

- 引入 **egui_material_icons 0.9**（crates.io 核实 `egui ^0.37`；Material Symbols 单色
  线性图标字体；**原字体 1.8MB，启用 crate 的 compressed feature 惰性解压内嵌**——
  2026-11-14 代码评审 P1-2 修正调研时「约 +300KB」的失实体积，AGENTS §4.7）：`initialize(&ctx)`
  启动装一次（自动 Highest/Proportional 兜底），图标常量 `ICON_REFRESH` 等拼进按钮文本，
  颜色随主题文字色
- 使用点：工具栏/列表行按钮（刷新/删除/恢复/彻底删除/导出/回收站/新建）、过滤框内嵌
  放大镜、状态栏「设置」入口按钮；托盘与窗口标题不受影响（状态栏 ✓/✗ 指示文本保持
  文字形态——实现裁剪，2026-11-14 代码评审 P2-8 留痕）
- 若 crate 不可用（版本冲突等）降级方案：egui 内置图标 + 文字按钮（不 block 主流程）

## 5. 主题切换

- `Settings.theme: ThemePref`（serde `rename_all=lowercase`，`dark|light|system`，
  **default dark**；旧 config.json 无此字段 → 深色默认）。`ThemePref` derive
  `PartialEq/Eq/Clone/Copy`
- 实现（评审 P2-2 收敛为单入口）：启动 setup 阶段用 `ctx.set_style_of(Theme::Dark, style_dark)`
  与 `ctx.set_style_of(Theme::Light, style_light)` **各装一份完整 Style**（含 visuals/
  spacing/text_styles；`set_style_of` 已含 visuals，不做两次赋值），然后按
  `Settings.theme` 调 `ctx.set_theme(ThemePreference::…)`；`system` 时跟随 OS 自动
- **Visuals 构造基线（评审 P1-6）**：两份 Style 一律增量构造
  `Visuals { token 覆盖, ..Visuals::dark()/light() }`（Style 同理基于
  `Style::default()` 派生），**禁止白手 new**——保住 0.37 新增槽位：`ImeComposition`
  （中文输入组合串下划线配色，本项目核心场景）、`text_edit_bg_color`、
  `disabled_alpha`、`weak_text_alpha` 等
- 接线（评审 P2-7/P2-8 写死）：
  - state 层：`update_settings` patch 加 `theme` 分支（显式赋值，与现有逐字段风格一致）
    + `t_settings_new_fields_patch` 同型单测；**theme 不进 MCP**（设置类不进 MCP 既定原则）
  - main.rs：把 `cc.egui_ctx` 传入 `UiApp::new`（签名扩展），setup 阶段完成字体/图标/
    双 Style 安装（避免首帧闪烁）
  - ui.rs `logic()`：比较内存 `settings.theme` 与上次已应用值（`ThemePref` 可 Eq），
    变化才调 `ctx.set_theme`——state 层无 egui 副作用，与 hotkey 同模式
- 手绘取色唯一入口（评审 P2-1）：`theme::palette(ctx.theme())` **每帧取**，禁止启动时
  缓存 Theme——否则 system 模式下 OS 深浅切换后手绘位脱钩

## 6. 实施边界与映射

- 新模块 `src/theme.rs`：token 常量（`Color32`）+ 深浅两套 Style 构造 + Inter/图标字体
  安装 + `pub fn palette(theme: egui::Theme) -> &'static Palette`（状态点、选中行左缘
  2px accent 条、分隔线等手绘位取色）
- ui.rs 现有 15 处硬编码色（RED×7 + YELLOW×6 + GRAY×1 + LIGHT_BLUE×1）全部改走
  palette（danger/warning/text.secondary/accent）——禁止散落色值
- 列表选中条目：`selection.bg_fill` + 左缘 2px accent 条（painter 直线）
- **实现注意（评审 P2-9，本轮顺带收敛）**：现列表行 checkbox 文本与 selectable_label
  各显示一次 title（ui.rs ~334-341 行），图标化改造时一并收敛为单一文本 + 行级选中，
  避免新样式固化旧病灶
- 依赖变更：`+egui_material_icons = "0.9"`；assets 新增 Inter 两字重
- docs 同步：design.md（§3 决策表 +1 行「UI 主题」、§5 模块表 +theme.rs、§7.1 settings
  schema +theme、§10 UI、**§13 非目标清单：移除「主题切换」**——理由留痕：v0.2 设置区已有
  ui_font_scale，主题是其自然延伸，装两份 Style 的成本已压到最低）、README；本文 §2
  token 表即实现验收标准
- 风险验证：RDP/wgpu 下新配色可读性（手动）；`system` 模式跟随 Win11 深浅色（手动）；
  Inter 与雅黑混排基线对齐（FontTweak y_offset 微调，实机目测）；图标在
  `ui_font_scale` 缩放下矢量渲染预期无风险（实机复核）
