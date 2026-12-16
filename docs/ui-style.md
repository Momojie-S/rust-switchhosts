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
单一蓝 accent + WinUI SystemFill 语义色；深色为默认主题，浅色与跟随系统可切换、热切换。
类目内（hosts 工具）没有颜值标杆，对标启动器类应用。

**明确不做**（留痕）：
- Mica/Acrylic 材质：eframe 无内置（issue #3050 多年未落地），window-vibrancy hack 在
  RDP/拖动场景性能与兼容风险高——视觉基座只用不透明纯色
- ~~自绘无边框圆角窗口~~：**2026-11-15 v0.5 用户拍板「要无边框」，本条翻案**——自绘
  标题栏定稿见 §8.3（失去 Aero Snap 的取舍用户已接受）。**窗口圆角 2026-11-23
  二次翻案（用户拍板「都做」）**：直角不再接受——无边框窗口经 DWM
  `DWMWA_WINDOW_CORNER_PREFERENCE = DWMWCP_ROUND` 由系统合成器上 8px 圆角（一行
  API、零自绘成本；此前「Win11 对无边框窗口不自动给圆角」的事实判断不变，但可经
  该 API 显式启用）。实现见 win.rs `apply_rounded_corners`；非 Win11 等失败环境
  静默降级直角
- Catppuccin 紫调底色：开发者同人审美强，底色放全窗「主题感」过重；仅编辑器语法高亮
  未来可选（本轮不做）
- 层级不靠阴影：深色下阴影几乎不可见，面板层级 = 色块差 + 1px 描边；**浮窗（设置/
  弹窗等）的 window_shadow/popup_shadow 保留 egui 默认**（仅消除验收歧义，非设计手段）

## 2. 设计 Token（实现验收标准）

> **v0.6 注（库真源）**：色板实现真源 = 自研库 egui-fluent2 `palette.rs`（path 依赖，
> design.md §3），本表为引用（逐字一致为持续同步义务）。accent 系列以 §8.2 为准
> （dark `#0078D4` / light `#005FB8`）。`visuals.selection` 槽位语义随库接入**不变**
> （bg=`selected.bg` 淡底、stroke=accent 兼选中文本前景与聚焦 TextEdit 边框——该槽双职，
> 库版「accent 实底 + 白字」成对演进经项目装配包装恢复现状，待阶段二 text_edit 迁移时
> 重裁定）；唯一采纳演进 = `text.cursor` = accent。

### 2.1 深色主题（默认）

| Token | hex | egui 落点 |
|---|---|---|
| `window.bg` | `#17181a` | `visuals.window_fill` |
| `panel.bg` | `#1d1f22` | `visuals.panel_fill` |
| `layer_bg` | `#212223` | 内容层面板底（构图批 B 档启用，库现役值——编辑区 CentralPanel fill） |
| `card_bg` | `#282A2D` | 卡层底（库卡组件现役值，构图批启用——`content_card_frame` fill） |
| `input.bg`（下沉层） | `#131416` | `visuals.extreme_bg_color`（TextEdit/滚动条；0.37 的 `text_edit_bg_color` 缺省取它） |
| `hover.bg` | `#26282c` | `widgets.hovered.weak_bg_fill` |
| `selected.bg` | `#1b3345` | `visuals.selection.bg_fill`（0.37 语义含 selectable_label 选中行） |
| `selection.fg / focus.ring` | = `accent` | `visuals.selection.stroke`——**TextEdit 聚焦描边走此槽**（非 active 桶），兼选中文字色 |
| `text.cursor` | = `accent` | `visuals.text_cursor.stroke`（文本框光标，1px accent——库 text-box 迭代定稿） |
| `border.default` | `#2c2f33` | `widgets.{inactive,hovered}.bg_stroke`、`window_stroke` |
| `border.focus` | `#3a3d42` | `widgets.active.bg_stroke`（按钮/交互件按下态描边） |
| `border.strong` | `#3a3d42` | `widgets.noninteractive.bg_stroke`（分隔线/缩进线） |
| `text.primary` | `#e8eaed` | `widgets.{inactive,hovered,active}.fg_stroke`（按钮文字与勾选标记同槽，**决策：均为中性文字色**，checkbox 勾不为 accent——accent 指示一律行内自绘/selection 槽，禁止为实现 accent 勾把 fg_stroke 染蓝） |
| `text.primary`（非交互区） | 同上 | `widgets.noninteractive.fg_stroke` |
| `text.secondary` | `#9aa0a6` | `visuals.weak_text_color`（0.37 槽位；占位/hint/`ui.weak` 均走它） |
| `text.muted` | `#5f6368` | **仅 palette 手绘位用**（禁用/占位性手绘文字）；egui 禁用态走 `disabled_alpha`（保持默认 0.5） |
| `accent` | `#0078D4` | `selection.stroke`/`hyperlink_color`/手绘指示/主按钮填充 |
| `accent.fg` | `#ffffff` | accent 底上的反白文字（主按钮 helper 用，egui 无 primary 槽位） |
| `toggle.off.bg` | `#1a1c1f` | 拨动开关 off 轨道底（库 palette，Fluent 直译） |
| `toggle.off.hover.bg` | `#27292c` | 拨动开关 off hover 档（库 toggle_switch 消费） |
| `toggle.off.pressed.bg` | `#2d2f32` | 拨动开关 off pressed 档（库 toggle_switch 消费） |
| `success` | `#6ccb5f` | apply 成功、MCP running（WinUI SystemFill Success dark） |
| `warning` | `#fce100` | 未保存修改、invalid_lines>0；同时落 `visuals.warn_fg_color`（WinUI SystemFill Caution dark） |
| `danger` | `#ff99a4` | 错误、删除按钮；同时落 `visuals.error_fg_color`（WinUI SystemFill Critical dark） |
| `danger.press` | `#c42b1c` | 标题栏 ✕ hover（Win11 close 红，v0.5 §8.3；深浅同值） |
| `info.bg` | `#242629` | InfoBar Informational 档底 |
| `success.bg` | `#393d1b` | InfoBar Success 档底 |
| `warning.bg` | `#433519` | InfoBar Warning 档底 |
| `error.bg` | `#442726` | InfoBar Error 档底（暂无项目消费位，随库收录保完整） |
| `text.inverse` | `#000000` | InfoBar 盘上反色字形（库内部消费） |
| `faint.bg` | `#1a1c1f` | `visuals.faint_bg_color`（Grid striped） |
| `code.bg` | `#1a1c1f` | `visuals.code_bg_color` |

四态 widget 桶逐桶配置：inactive `weak_bg_fill` = `#1d1f22`、hovered `#26282c`、
active = `pressed_bg`（`#2c2f33`）+ **border.focus 描边**（评审 P2-7 修正：交互聚焦的 accent 描边走
`selection.stroke`，不落 active 桶）；控件圆角 4px、窗口/菜单 8px（`window_corner_radius`/
`menu_corner_radius`=8、`WidgetVisuals.corner_radius`=4，Fluent 2 双档规范）。
主按钮（accent 填充）走库 `filled_button`（2026-11-19 随阶段二组件迁移换装；
hover 提亮 / pressed 压暗，§8.2），非全局机制。

### 2.2 浅色主题

| Token | hex |
|---|---|
| `window.bg` | `#f6f7f8` |
| `panel.bg` | `#ffffff` |
| `layer_bg` | `#FAFBFC` |
| `card_bg` | `#FFFFFF` |
| `input.bg` | `#ffffff`（描边划界） |
| `hover.bg` | `#eceef0` |
| `selected.bg` | `#ddebf8`（accent 淡底） |
| `selection.fg / focus.ring` | `#005FB8` |
| `text.cursor` | `#005FB8` |
| `border.default / border.strong` | `#e1e3e6` / `#d0d3d8` |
| `border.focus` | `#c9cdd3` |
| `text.primary/secondary/muted` | `#24292f` / `#57606a` / `#6e7781` |
| `accent / accent.fg` | `#005FB8` / `#ffffff` |
| `toggle.off.bg` | `#f9f9f9`（拨动开关 off 轨道底，库 palette） |
| `toggle.off.hover.bg` | `#f0f0f0`（拨动开关 off hover 档） |
| `toggle.off.pressed.bg` | `#e7e7e7`（拨动开关 off pressed 档） |
| `success/warning/danger` | `#0f7b0f` / `#9d5d00` / `#c42b1c`（WinUI SystemFill Success/Caution/Critical light） |
| `danger.press` | `#c42b1c` | 标题栏 ✕ hover（Win11 close 红，v0.5 §8.3；深浅同值） |
| `info.bg` | `#fafafa`（InfoBar Informational 档底） |
| `success.bg` | `#dff6dd`（InfoBar Success 档底） |
| `warning.bg` | `#fff4ce`（InfoBar Warning 档底） |
| `error.bg` | `#fde7e9`（InfoBar Error 档底；暂无项目消费位，随库收录保完整） |
| `text.inverse` | `#ffffff`（InfoBar 盘上反色字形，库内部消费） |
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
- 弹层阴影：`window_shadow` / `popup_shadow` 均维持 egui 基线（§1 既有裁定延续；库版
  popup_shadow=NONE 经项目装配包装恢复，不采纳，弹层阴影语义随阶段二 flyout/modal
  迁移时重议）

## 3. 字体

> **v0.5 注（§8.1 覆盖）**：正文/标题字体改系统 Segoe UI（Inter 降兜底，Heading 族 =
> 命名族 `ui-bold`：segoeuib.ttf → 文件缺失回落 Inter-SemiBold，family 名不变）；
> 安装机制本节仍有效；MDL2 图标装链顺序见 §8.1（本节「再 egui_material_icons::initialize」
> 步骤作废）。
> **v0.6 注**：安装机制实现真源 = 库 egui-fluent2 `fonts.rs`（`install_fonts(ctx,
> &FontFallback)`，兜底字节由调用方传入、库不内嵌资产）；装链顺序与 add_font 铁律
> 不变、随库。

- **打包 Inter**（OFL 许可）：`assets/fonts/Inter-Regular.ttf` + `Inter-SemiBold.ttf`
  （约 +300KB/字重），**仅作 `include_bytes!` 源，不参与运行时文件读取**（单 exe 硬约束）
- 安装机制（评审 P1-5 写死）：`ctx.add_font(FontInsert { name, data:
  FontData::from_static(include_bytes!(…)), families: [InsertFontFamily { family:
  Proportional, priority: FontPriority::Highest }] })`——`add_font` 按名幂等追加，
  语义安全；**禁止 `set_fonts`**（整体替换语义，会抹掉 add_font 生态已装字体——
  包括图标字体；此即放弃手工 FontDefinitions 的理由）
- 中文：eframe 0.37 `system_fonts` feature（fontique/DirectWrite）自动兜底零成本补齐，
  `system_font_fallback` 保持默认 true；不打包 MiSans 全同中西文（收益边际，留痕）
- 测试基座字体双模式（真源 = AGENTS.md §6.1 快照字体双模式条）：快照默认内置字体轨管
  跨环境红线；真实字体轨（系统 Segoe/雅黑/符号，显式 env 会话，本地基线不入库）管
  可读构图走查；kittest 裸 Context 不经 eframe 的系统字体 provider，故真实轨显式自装
  字体链
- 安装顺序：先 Inter `add_font` → 再 `egui_material_icons::initialize(&ctx)`
  （同为 add_font 机制，天然规避覆盖/顺序问题）
- 等宽：egui 默认 Hack 不动；`Settings.ui_font_scale`（v0.2）继续整套生效
  （`ctx.set_zoom_factor` 乘法机制不变，图标字形矢量栅格化不发糊）

## 4. 图标

> **v0.5 注（§8.1 覆盖）**：图标改系统 segmdl2.ttf（MDL2 码位表见 §8.1）；egui_material_icons
> 依赖移除；本节降级方案（文字按钮）由 §8.1 继承。
> **v0.6 注**：码位表真源 = 库 egui-fluent2 `icons.rs`（项目 theme.rs `pub use` 转发）。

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

## 7. 版式重构（v0.4，2026-11-14，对标原生 SwitchHosts）

> **⚠ 2026-11-15（v0.5）已被 §8 取代**：本节的 rail 图标栏、整行实心胶囊选中、
> 「保存/放弃」按钮等描述仅留痕，实现以 §8 定稿为准。

### 7.1 三栏骨架（替换 §6 的左右双栏）

```
┌────┬───────────────┬──────────────────────────────┐
│rail│ 条目列          │ 编辑区                        │
│56px│ ~280px         │ 中央面板                       │
│    │ [系统 hosts]    │ 工具行: [icon 标题] ··· [动作]  │
│ ☰  │ ────────       │ ┌─┬────────────────────┐     │
│ 🗑  │ [🔍 过滤框]     │ │行号│ 高亮正文（只读视图时）│   │
│    │ [icon 标题 开关] │ │  │                    │     │
│    │ [icon 标题 开关] │ └─┴────────────────────┘     │
│ ⚙  │                │ N 行 · X B                    │
└────┴───────────────┴──────────────────────────────┘
│ 窗口底部状态栏（MCP/apply/热键/提权/错误，保留）       │
```

- **图标栏 rail**（`SidePanel::exact(56px)`，无边框）：顶部条目视图图标（accent 淡底
  胶囊 = 当前视图指示）+ 回收站（带 tooltip 计数）；底部（bottom_up）设置齿轮。图标
  40×40 命中区、hover faint_bg
- **条目列**：顶部「系统 hosts」行（monitor 图标，无开关，点击 → 只读高亮视图）；
  过滤框（圆角、内嵌搜索图标）；条目行 = `[类型图标][标题]···[拨动开关]`
- **编辑区**：顶部工具行（类型图标 + 标题 heading；右侧 dirty 提示/保存/刷新）；
  中央内容；底部小字「N 行 · X B」（对齐原生 SwitchHosts 的 9 lines · 212 B）
- 窗口底部应用状态栏保留（AGENTS §4.4 显式反馈面），视觉压缩为小字。
  **段间 separator 规则（2026-11-16 用户反馈「MCP 和提权之间有未知空隙」定稿）**：
  separator 跟随其段——段恒有内容（提权 ✓/✗）则前置 separator 无条件画；
  段可选（热键错误仅失败时出现）则 separator 放进 `if let` 与内容同进退；
  禁止无条件画一排 separator 再拼内容（热键缺席时两条相邻 separator 夹出空档）

### 7.2 新控件（theme.rs）

- **`toggle_switch(ui, on) -> Response`**：38×22 圆角胶囊，白色圆钮，
  `ctx.animate_value_with_time` 0.12s 滑动动画；on = `success`（对齐原生 iOS 绿）、
  off = `border_focus` 灰；点击翻转，widget_info 标注 on/off。**替换全部列表 checkbox**
  ——开关语义走 `spawn_flip`（v0.3 已统一）
- **条目行选中态**：整行 `Frame` 实心 `accent` 圆角胶囊（对齐原生 SwitchHosts 的大
  色块选中，弃 v0.3 的「淡底 + 左缘条」），选中行文字/图标 = `accent_fg`
- **`hosts_line_job(line, p, sc) -> LayoutJob`**（纯函数，可单测）：hosts 行语法高亮
  ——`#` 开头整行为注释色（`syntax.comment`）；非注释行首 token 为 IP → `syntax.ip`，
  其余主机名 `text_primary`；`RUST_SWITCHHOSTS_CONTENT` 标记行 → accent 加粗。
  语法两色 token（comment/ip）住项目侧 SyntaxColors（theme.rs），不进库 Palette——
  hosts 专属语义
- **token 增量**（§2.1/2.2 补两行）：`syntax.comment`（dark `#6a9955` / light
  `#3c8051`）、`syntax.ip`（dark `#61afef` / light `#0969da`）
- **只读高亮代码视图** `draw_hosts_code_view`：ScrollArea 每行 `[行号(等宽右对齐,
  text_muted)][高亮 job]`——用于 remote 缓存正文与「系统 hosts」视图。可编辑的
  local 编辑器 2026-11-19 已迁库 multiline_text_edit（官方 TextBox 形态：Wrap 折行、
  无行号无高亮——高亮归只读视图；原「朴素渲染」留痕作废）
- 「系统 hosts」视图数据：UiApp 缓存 `Option<String>`，首次点击经 spawn_blocking 读
  `store::hosts_path()`，工具行提供刷新按钮

### 7.3 交互映射（不变项显式留痕）

- 行点击 = 选中；开关点击 = flip（与托盘/MCP 同语义）；过滤框、回收站、导出、设置、
  热键、字号缩放、主题三选均不变，只换落位（回收站/设置进 rail，导出进条目列顶部
  工具行）
- 验证：实机截图与 `sh_dark.png` 对照迭代（间距/圆角/色感）；hotkey 单测环境冲突
  惯例不变（跑测试前杀实例）

## 8. Fluent 2 定稿（v0.5，2026-11-15，用户逐项拍板）

> 用户反馈 v0.4「看不出是什么风格」。定稿：**Fluent 2 / Windows 11 原生设计语言**，
> 目标一眼可辨「Win11 原生应用」。本节覆盖 **§1–§7** 中与之冲突的部分（§7 整节作废；
> §1「明确不做」中的无边框条目已翻案）。设计评审通过后实现。

### 8.1 基础

- **字体**：运行时加载系统 `C:\Windows\Fonts\segoeui.ttf`（正文）+ `segoeuib.ttf`
  （标题 Bold，命名字体族 `ui-bold`）；文件缺失 → 回落打包 Inter（family 名不变）。
  中文由 eframe `system_fonts`（fontique）按 script+系统 locale 兜底（结果字体不
  契约化为「雅黑」，机制成立即可）
- **图标**：运行时加载系统 `segmdl2.ttf`（Segoe MDL2 Assets，E700+ 码位）。
  **装链顺序钉死（评审 P2 实测）**：MDL2 以 `FontPriority::Lowest` 追加到 Proportional
  链尾——egui 内置兜底字体（Ubuntu-Light/Hack/emoji 等）与 Inter 在 E700–E7FF 区间
  均 0 字形（本机 cmap 实测），MDL2 仍是 E7xx 第一命中；**Inter 含 E145（Material
  码位，v0.4 e145 事故根因实锤）但在 E700–E8FF 区间无字形**（实测），故 v0.5 全码位表安全。
  **图标字符一律以 Proportional 族渲染**（`ui-bold` 命名族不含 MDL2，标题族出现
  图标字符会走系统 discover 重演污染路径）。`egui_material_icons` 依赖**移除**
  （评审：保留「兜底依赖」与 unused-dependency 告警机制矛盾）；segmdl2.ttf 缺失 →
  图标位退化为纯文字按钮（§4 降级方案继承），tofu 不可接受
- 已验证本机 SegUIVar.ttf / segmdl2.ttf 存在；SegFluent-Icons.ttf 不存在（24H2 部分
  SKU 不带），用 MDL2 等价码位。码位表真源 = egui-fluent2 `icons.rs`（项目 theme.rs
  `pub use` 转发），仅保留有消费位的条目（E713 齿轮 / E710 新增 / E74D 删除 / E72C 刷新 /
  E721 搜索 / E896 下载 / E8B5 导入 / E774 globe / E7C3 页 / E7F4 显示器 / E70F 编辑铅笔 /
  E711 关闭 / E706 亮度☀ / **E708 月亮🌙** / **E921/E922/E923/E8BB 标题栏四钮** /
  **E946 信息 ⓘ / E7BA 警告 ⚠ / E73E 对勾**（InfoBar 三档与验证解析面板；E73E = Success 盘字形）——码位依据
  [Microsoft Learn MDL2 字形表](https://learn.microsoft.com/en-us/windows/apps/design/iconography/segoe-ui-symbol-font)
  + 本机 cmap 实测；2026-11-15 复核纠错：E971 是 ChevronUpMed 上箭头，月亮 = E708 QuietHours）
- **accent**：深色 `#0078D4` / **浅色 `#005FB8`**（Win11 系统强调蓝，用户选蓝）；hover/淡底派生。
  「读注册表跟随系统主题色」列为后续增强
- **文本光标与选区（2026-11-17 随库接入生效）**：`text_cursor` = accent 1px（唯一采纳
  演进）；`visuals.selection` 整对维持现状（bg=淡 selected_bg 底、stroke=accent 兼选中
  文字前景与聚焦 TextEdit 边框——单行四处与 hosts 多行编辑器均已迁库（聚焦=accent 下划线，
  不走本槽），本槽聚焦边框消费位清零——「库版 accent 实底成对演进」议题随之消解，
  selection 整对维持现状恢复点（bg=selected_bg 淡底、stroke=accent 兼选中文字色）；
  `popup_shadow` 维持 egui 基线（裁定延续）
- 窗口默认 **1080×720**

### 8.2 控件规格

- **拨动开关（库 toggle_switch，2026-11-19 随阶段二组件迁移换装）**：
  40×20 胶囊轨道 + knob 双态（rest 12×12 / hover 14 / pressed 17×14
  锚定拉伸：Off 向右伸 On 向左伸——官方直译）、off=`toggle.off.bg`
  （hover/pressed 档 token）+ 描边 border.strong、on=accent（hover/
  pressed 官方 opacity 阶梯 panel.bg 向 accent 插值 0.9/0.8——2026-11-19
  随库侧 accent 交互档换轨对齐）、命中区 40×30（官方 margin 0,5 直译）、83ms 位移
  动画（尺寸档三档直切/颜色档直切——库坑注有意偏离留档）、Tab +
  Enter/Space 合成点击 + 库焦点环（轨道外沿环角 10）、a11y `Switch`
  role + selected(bool)；规格真源 = egui-fluent2
  `docs/dev/components/toggle-switch.md`；消费位 = 条目行拨动开关 +
  设置弹窗四行（纯件形态，label 组合交调用方——条目行 label 带条目
  标题「拨动开关：{条目标题}」消歧义，设置四行用各自行文本）
- **列表选中（Win11 ListView 规范）**：淡 accent 底（accent 35% alpha 叠加）+
  **左缘 3px accent 竖条**；hover = faint_bg；弃 §7 的整行实心胶囊
- **预设下拉（库 combo_box，2026-11-18 随阶段二组件迁移换装）**：刷新间隔与界面字号
  用预设选项而非自由输入（用户拍板「不要自己填」）；条目已有非预设值（旧数据/MCP 设置）
  → 下拉顶部显示「自定义 N 秒 / N%」并保持选中——不静默改数据，换选即替换。
  控件形态随库（关闭态 32px input_bg 底 + ChevronDown、弹层 layer_bg 组件级无阴影
  ——库 Fluent 直译，不触碰 §2.3 的 window/popup_shadow 槽位裁定、选中项 accent pill、
  点项即关/点弹层空白不关不选/Escape 关/同窗互斥、宽度自然 hug），规格真源 =
  egui-fluent2 `docs/dev/components/combo-box.md`；非预设置顶映射 = 调用点值枚举
  （Custom 变体进项集，点击保值）
- **单行输入框（库 text_edit，2026-11-18 随阶段二组件迁移换装）**：过滤框 / 编辑弹窗
  标题与 URL / 设置·后置命令四处 + hosts 多行编辑器（2026-11-19 随阶段二组件迁移⑥
  换装）共五处换装。控件形态随库（32px 高 input_bg 底 + 1px 边框圆角 4、聚焦底边
  accent 2px 下划线、聚焦+非空清除钮（点击清空、不转移焦点）），规格真源 = egui-fluent2
  `docs/dev/components/text-edit.md`；单行宽度经 `text_edit_width` spacing 逐调用点
  覆盖（过滤框满宽 / 标题与 URL 300 / 后置命令默认 280——hint 形态调用点四处
  皆无 `_with_width` 组合变体〔家族签名核对，2026-11-20〕：三处 spacing 通道
  维持、后置命令默认 280 本无覆盖）；键语义保持：Esc 清过滤、
  标题 Enter=保存（UE 审计 #6）。多行 `multiline_text_edit`（hosts 正文编辑器）：
  官方 TextBox 单模板——Wrap 单档折行（宽度：库默认撑满 desired(available)，
  2026-11-20 库迭代㉙改——调用侧 spacing 覆盖已撤，唯一消费位零逐点覆盖）、
  高度封顶态内建纵向滚动（消费侧传可用高）、
  聚焦 accent 2px 底边下划线、hint 占位、无清除钮（官方多行恒无）、Enter 换行不丢焦；
  行号列随迁撤除（行数统计由编辑区标题行「N 行 · M B」承接）；编辑器 id = per-entry
  scope_id 作用域（跨条目 undoer 隔离 + 兄弟控件移位免疫）；无 layouter/字体通道
  （egui clip_text 对 multiline 静默无效，NoWrap 后置——库文档坑注）
- **信息条（库 info_bar，2026-11-18 随阶段二组件迁移换装）**：首启导入
  反馈横幅（编辑区顶部）换装，三档 severity 映射——Imported→Success
  （CHECKMARK 盘）、NoLegacyEntries→Informational（INFO 盘）、
  ImportFailed→Warning（WARNING 盘）。控件形态随库（最小高 48、
  severity 底色整片 + 1px 边框圆角 4、实心盘反色字形图标、14px 文案
  （横排单行，宽度不足整组换向纵向、段内自动换行）、
  官方 38×38 关闭钮「关闭」），规格
  真源 = egui-fluent2 `docs/dev/components/info-bar.md`；开合由
  startup_notice Option 持态（点关置 None，会话内常驻不跨会话）；
  动作钮槽不消费。
- **进度环（库 progress_ring，2026-11-18 随阶段二组件迁移换装）**：
  三处加载占位换装（编辑弹窗 remote 刷新位 26×26 槽 / 验证解析钮位
  busy 84×26 槽 / 验证面板 in_flight 行流内），一律不确定态（`None`，
  三处均无进度源等待语义）。控件形态随库（accent 弧无背环、直径 16
  =库下限、描边 1.5px@16 随 3/32 比例、两弧伸缩+旋转 2s 关键帧动画、
  ProgressIndicator role 不确定态无 value——与原 Spinner 同 role），
  规格真源 = egui-fluent2 `docs/dev/components/progress.md`；全局单飞期
  （他条目验证中）他条目验证钮 disabled + tooltip「另一条目验证中…」
  常驻指因——2026-11-20 补（原点击帧瞬态红字下帧即消失属无反馈）；
  两处固定槽位（行高不跳语义，布局审计 #2-7）与 hover 文案逐字保持。
- **内容对话框（库 ContentDialog，2026-11-18 随阶段二组件迁移换装）**：
  四处标准模态换装（删除确认 / 区块冲突三选 / 导入错误 / 导入预览；
  编辑与设置弹窗为复杂表单保持原生 egui::Modal）。控件形态随库（烟层
  30% 黑纯模态**点烟层不关**、居中框 clamp(320,548)×(184,756)、标题
  20 SemiBold、内容区提亮底 + 命令钮行三钮等分/两钮对半/单钮右半列、
  默认钮 accent 实底 + accent 让位焦点、出入场动画 250/167/83ms、
  Esc 关钮链、**命令钮点击必关**（无 keep-open——动作后反馈走重开
  或状态栏）、modal 层单实例），规格真源 = egui-fluent2
  `docs/dev/components/content-dialog.md`。语义映射：冲突模态
  「暂不处理」= close 钮（点击与 Esc 同归 None→dismissed）+ 恒可用
  （官方「保证永远有出路」）；冲突动作失败 → dismissed 不置自动重弹
  显示错误；删除钮 danger 红 → accent 实底（官方无 danger 命令钮档）、
  删除失败走状态栏（§8.5 修订）；冲突模态点烟层不再等同暂不处理。
- **分段选择器（连体容器，2026-11-16 R3 视觉审计修订）**：新建条目的类型选择、
  设置弹窗的主题三选（local|remote / 深色|浅色|跟随系统）用 `seg_control`——
  共享 1px 描边 + hover_bg 底座的单容器，段间 2px、active=accent 丸（内缩
  2px，hover/pressed 官方 opacity 阶梯 panel.bg 向 accent 插值 0.9/0.8——
  2026-11-19 随库侧 accent 交互档换轨对齐），
  非两颗独立按钮（中缝 8px 无容器语义）；无图标语义的段为纯文本
  （items 的 `glyph: Option<char>`）；段命中=容器 allocate + interact 分段，
  焦点环挂各段；调用侧注意 seg_control 内部 LTR 绘制，RTL 行直接传视觉序
- **交互状态档（2026-11-15 用户拍板「悬浮必须看得见」+ Fluent 2 调研落地）**：
  任何可交互控件 hover 必须有可见反馈；中性淡底档 pressed 比 hover 再深
  一档——`hover_bg`（浅 #ECEEF0 / 深 #26282C）→ `pressed_bg`（浅 #E2E4E8 /
  深 #2C2F33，新 token）；egui 0.37 显式 `.fill()` 会覆盖全局状态档，
  accent/danger 实底按钮一律走库 `filled_button`（色档官方 opacity 阶梯：
  hover = `panel.bg` 向钮底色插值 0.9 / pressed 插值 0.8——dark 两档均比
  rest 深（hover #026FC2 方向随官方）、light 两档均比 rest 浅（hover
  #196FBF，pressed 比 hover 更浅——官方阶梯方向随底色）；disabled 底 =
  官方静态灰（深 #404244 / 浅 #C8C8C8，accent 与 danger 一视同仁）——
  2026-11-19 随库侧 accent 交互档换轨对齐；官方 Fluent 2 Button 无按下
  位移；例外：内容对话框命令钮为库 ContentDialog 渲染，见 §8.2 内容
  对话框条）；`frame(false)` 按钮零反馈——
  图标钮 = 库 `icon_button`（Subtle 中性淡底档 hover_bg/pressed_bg 83ms 淡入、
  26×26、tip 兼读屏名）；按钮家族规格真源 =
  egui-fluent2 `docs/dev/components/button.md`；全局 `w.active` 档 =
  pressed_bg（不再混用 selected_bg）、`w.open` = hovered（弹层/浮窗展开态高亮；
  消费位：导出浮窗聚焦标题栏高亮）
- **seg_button 高度 28**（=控件行 interact_size），25 会与同段下拉/输入框错位
- **键盘可达（egui 0.37 Sense::click 含 FOCUSABLE，自绘控件焦点会隐形）**：
  自绘控件 `has_focus()` 画 1.5px accent 圆角描边（`paint_focus_ring`）；resize
  手柄/标题栏拖拽区用 `Sense::CLICK | Sense::DRAG`（不含 FOCUSABLE，防死焦点污染
  Tab 序）；Enter = 保存（✏ 标题框）/ 删除确认 / 导入确认；Esc = 清过滤框 /
  关弹窗 / 关导出窗
- **悬停提示（库 tooltip，2026-11-20 随阶段二组件迁移换装）**：附着于
  Response 的 Fluent 档弹层（layer_bg 底 + border_default 1px + 圆角 4 +
  内距 (9,6,9,8) + 最大宽 320 + 12 号字自动换行 + 淡入 83ms + **无阴影**
  〔弹层家族纪律〕）——全 app 悬停弹层统一走库件（egui 原生
  on_hover_text / on_disabled_hover_text 链已清零；icon_button tip 通道
  库内同源），默认上方档贴顶自动翻下方、键盘聚焦亦显、首显 0.8s
  （install_styles 全链生效）；disabled 控件的指因提示一律库件
  `tooltip_on_disabled` 变体（2026-11-20 随库迭代㉙接入：opt-in 设计——
  disabled 也弹，enabled 分支行为与 `tooltip` 逐字一致，调用点按业务
  条件门控；原 `tooltip` 保持 enabled 门禁不变，官方形态不受影响）。带名
  规则沿用四条：纯图标钮必带、有自明文字的不加、✕ 必须说明「隐藏到
  托盘（不退出）」、行开关显示当前态（「已生效，点击停用」）；规格真源 =
  egui-fluent2 `docs/dev/components/tooltip.md`
- 圆角：控件 4px / 浮层（弹窗）8px；`hyperlink_color`=accent

### 8.3 无边框自绘标题栏（用户拍板「要无边框」）

```
▓▓▓▓▓▓▓▓▓▓▓▓▓▓▓▓▓▓▓▓▓▓▓▓▓▓▓▓▓▓▓▓▓▓▓▓▓▓▓▓▓▓
 rust-switchhosts          [☀] [─] [□] [✕]
───────────── 拖拽/双击最大化 ─────────────
▓▓▓▓▓▓▓▓▓▓▓▓▓▓▓▓▓▓▓▓▓▓▓▓▓▓▓▓▓▓▓▓▓▓▓▓▓▓▓▓▓▓
```

- `ViewportBuilder::with_decorations(false)`，自绘 36px 标题栏：左侧标题文字、
  右侧 **[☀/🌙 主题快切][─ 最小化][□ 最大化][✕ 关闭]**——四钮 = 库
  `caption_button_at`（2026-11-19 随阶段二组件迁移换装；46×36 命中区保持——
  尺寸由调用方 rect 决定；close hover 库定 `#c42b1c`（token `danger.press`），
  hover 83ms 淡入、pressed 向 BLACK 混 12%；**不进键盘 Tab 序**（官方
  WindowCaptionButton IsTabStop False 对齐）；读屏名由调用点 widget_info 提供），
  中部拖拽区（`ViewportCommand::StartDrag`），
  双击切换最大化；✕ = 隐藏到托盘（与关窗拦截一致）
- **主题快切（用户拍板「主界面直接切换」）**：☀/🌙 图标指向**切换目标**（深色
  界面显示 ☀=点击转浅色；2026-11-16 R3 审计对齐语义，浏览器/系统惯例），
  MDL2 E706/E708；tooltip 动态（「切换到浅色/深色主题」），
  单击深↔浅瞬时切换并持久化；当前为「跟随系统」时首击按实际显示主题取反（转显式
  选择）；设置弹窗三选保留，两入口改同一 `settings.theme`
- **egui 0.37 API 备忘（可行性评审核实）**：命令名为 `Minimized(bool)`（无 Minimize）、
  `Maximized(bool)`（无 toggle 变体——读 `viewport().maximized` 取反后发）、
  `BeginResize(ResizeDirection)`（8 方向）；自绘 ✕ 发 `ViewportCommand::Close` 与
  原生 Alt+F4 走同一 `close_requested` 拦截路径，ui.rs 现有拦截原样生效；
  `StartDrag`/`BeginResize` 须在 `drag_started_by(Primary)`/`drag_started()` 的**当帧**
  发出（官方 caveat：须在左键按下后立刻调用），不得在 `dragged()` 里每帧发
- **resize（评审纠错：官方 custom_window_frame 范例 0.37.0 无 resize 代码）**：
  自实现 8 区域命中——窗口边缘/四角各一条不可见 `ui.interact(rect, …, Sense::click_and_drag())`
  手柄，`drag_started()` 时发 `ViewportCommand::BeginResize(ResizeDirection::*)`
  （须 `with_resizable(true)`，默认即 true）；**最大化态例外**：手柄禁用、拖拽标题栏
  = 还原（先 `Maximized(false)`），仿原生 Win11 行为（官方范例未实现还原，自实现）
- **最小化唤回（评审发现的断链）**：`ViewportCommand::Focus` 对最小化窗口无效
  （winit Windows `focus_window()` 跳过最小化窗口）——托盘唤回前须查
  `viewport().minimized == Some(true)` 则先发 `Minimized(false)` 再 `Focus`
- **实机踩坑留痕（2026-11-15 定位）**：① 按钮「不渲染」乌龙——150% DPI 机器上，
  DPI-unaware 的 PowerShell 捕获进程里 `GetWindowRect`/`PrintWindow` 坐标被虚拟化
  （1620×1080 真窗口报 1080×720，位图只含真实 surface 左上 2/3），右侧标题栏按钮
  一直在正常渲染；截图脚本必须先 `SetProcessDPIAware()`。② 根 Ui（`App::ui` 直收的
  Ui）上直接 `painter()` 画的东西垫在所有 Panel 背景之下（不可见）；叠加层一律走
  独立层（与 §8.4「根 Ui allocate 破坏 Panel」同源：根 Ui 只配 Panel 布局，
  别拿来做直接绘制）。③ **resize 手柄 = 全窗口点击失效的根因（实机定位，已修）**：
  egui 0.37 里 ⑴ `Area` 在 `interactable` 默认开时会给**整个 Area 包围盒**注册一个
  隐式 click widget；⑵ 每个 `new_child` 出的 Ui 也会把**自身 max_rect** 注册为
  hover widget（`Ui::new` 默认 `sense=hover`）——而 hit-test 的层包含逻辑不看
  sense：8 条手柄的包围盒=全窗口，任何一个全窗口的 Foreground widget 都会让
  hit-test 在层包含判定处 break，其余层的控件全部被剔除——表现即「整个界面点击
  无响应」。故手柄必须**每条一个独立 Foreground 层 child Ui、max_rect=条带本身**
  （ui.rs `draw_resize_handles` 实现留痕）。④ 所有跨帧存在的 Area/interact/控件
  id 必须逐帧稳定（egui 0.37 的 `Id::unique(source)` 是按 source 的确定性哈希，
  本身稳定；不要引入逐次递增式 id），否则会打断「按下帧→抬起帧」的点击
  配对（titlebar-drag / Modal / local TextEdit 已核对为稳定 id）。
- **已知取舍（用户接受）**：失去系统 resize 边缘与 Aero Snap
- Win11 对无边框窗口无自动圆角：**经 DWM `DWMWA_WINDOW_CORNER_PREFERENCE` 显式
  启用 8px 圆角**（2026-11-23 二次翻案，见 §1；win.rs `apply_rounded_corners`）；
  提权（requireAdministrator）× 自拖拽（winit 走 PostMessage WM_NCLBUTTONDOWN，
  不受 UIPI 限制）无已知冲突——实机验收保留（§8.8）

### 8.4 主界面布局（取消 rail，用户拍板「设置卡片放列表底部」；2026-11-15 二次修订：
列表条目统一行样式、remote 标题区降噪——用户反馈原卡片样式不一致、注解文字无用）

```
┌─ 自绘标题栏 ──────────────────────── [☀][─][□][✕] ┐
│ 左列 300px            │ 编辑区                     │
│ ▍🖥 系统 hosts（行）   │ [icon][标题][只读徽章] ··· [↻]│
│ [+ 新增] [导入] [导出] │ ┌─────────────────────┐  │
│ [🔍 过滤框]           │ │ local 可编辑正文(TextBox)│ │
│ ▍条目行 [✏][🗑][开关]  │ │行号│ remote 只读高亮   │  │
│  条目行 [✏][🗑][开关]  │ │行号│ 系统 hosts 只读   │  │
│  …（滚动）            │ └─────────────────────┘  │
│ ▍⚙ 设置（行）         │ N 行 · X B（footer）      │
├─ 状态栏（保留） ──────────────────────────────────┤
```

- **rail 整列取消**；左列 `SidePanel::exact(300)` 一列到底；**过滤框仅作用于条目行**
  （系统 hosts / 设置两行常驻不受过滤）
- **工具行档位（2026-11-23）**：`+ 新增` = `filled_button`（accent 实底
  主钮，WinUI AccentButton 直译）；`导入 / 导出` = 库 `standard_button`（Fluent
  标准钮：control_fill 底 + 1px 描边）；图标随按钮前景色，行为逻辑（tooltip/空态
  守卫/浮层 anchor）不变
- 左列顶距 12、工具行/过滤/滚动区间距 8（4px 网格）；编辑区标题行-分隔线间距 8
- 三层表面体系（2026-11-24 构图批，B 档）：窗底 = 左列 `window_bg`；内容层 =
  编辑区 CentralPanel `layer_bg`（面板 margin 8）；卡层 = hosts 编辑器/只读
  视图正文容器 `content_card_frame`（`card_bg` 底 + 1px `border_default`
  描边 + 圆角 8 + 内边距 12，卡 outer_margin 水平 8——卡外缘自窗缘 16）；
  编辑器正文底（下沉层）维持现状。标题栏/状态栏维持 `panel_bg`。
  **层级真源 = 库 palette 现役 token**（`window_bg`/`layer_bg`/`card_bg`），
  零新色值。附注：卡内高度账目以卡壳为界重算，卡内 ScrollArea 之外的兄弟
  元素（现无——卡内仅正文滚动区一件）若未来增加须一并计入（r3 M15）；
  标题行左缘（面板 margin 8）与卡外缘（16）水平错位 8px 为有意层次
  （r4 M-2 落正典）；**卡外瞬态条带与正文卡水平对齐**（2026-11-27 实机
  反馈修正：验证面板/重名警示/拉取失败/等待首拉行原随面板层缩进 x=8，
  与卡 x=16 上下错位观感如未对齐——统一经 `align_with_card` 加与卡
  outer_margin 同款水平 8，瞬态条带与卡同左右缘，成「卡 + 卡顶附属条」
  结构；标题行错位保留，系统 hosts 加载/失败为居中状态页不适用对齐）
- **列表条目统一行样式（用户反馈定稿）**：系统 hosts / 设置不再用卡片，改为与
  条目行同壳的固定行（`fixed_list_row`：34px、全宽撑满、hover 底、圆角 6、左缘
  内缩 10、图标 13、选中态淡底+左缘 3px accent 条——与条目行逐像素一致）；
  系统 hosts 顶部常驻（点击 → 只读视图，选中态跟随），设置底部常驻
  （点击 → 设置弹窗）
- 左列系统性页边距（2026-11-24 构图批）：左列 Panel `inner_margin` 水平 12
  ——系统 hosts 行/工具行/过滤框/条目行/设置行的行壳与控件宽度 300−24，
  hover/选中底随行壳缩进（Win11 NavigationView 形态）；行高 34 与
  `item_spacing.y=2` 密度不变；行样式既有句「全宽撑满」按**减去面板边距的
  内容区满宽**口径理解（r4 M-1 相对口径留痕）
- **条目行**：`[类型图标][标题] ··· [✏][🗑][拨动开关]`；行点击=选中（Win11 选中态）；
  ✏ = 配置弹窗；🗑 = 删除确认（见 8.5）；开关点击 = flip；**无右键菜单**
- **过滤空态判据树（按序短路）**：
  ①`total==0`（不论过滤词）→ 单行「还没有条目，点上方「+ 新增」创建」；②过滤词
  非空且 0 命中 → 主行「没有匹配「{echo}」的条目」（`{echo}` = 过滤词 trim / 换行
  折叠 / 超 20 字截断）+ Small 次行「清空过滤框查看全部 {total} 条」（不承诺 Esc
  快捷键——仅持焦生效，文案不得强于行为）；③过滤词非空有命中 → `{shown}/{total}
  条`。空态与计数行左内缩 10（容器内相对值），与条目行图标起点（行壳内
  add_space 10）**相对对齐**——面板级内缩不改该值，绝对坐标随容器。快照钉：
  `app-filter-empty-dark`、`app-entries-empty-dark`
- **编辑区标题行（用户反馈降噪）**：`[icon][标题][只读徽章] ··· [↻]`——remote 去掉
  「（remote 缓存，只读）」注解与「缓存正文（只读，语法高亮）：」头行，只留
  subtle「只读」徽章；刷新=**纯图标钮（弹簧贴右缘）**，remote 与系统 hosts
  两视图统一；系统 hosts 标题行同构降噪（注解「（只读；真正修改请走条目）」→
  只读徽章）；local 标题行 = `[icon][标题] │ [状态徽章 或「正文自动生效，无需
  保存」] │ [N 行 · M B] [验证解析]`——各段以分隔线隔开（状态说明与行数字节同为
  Small 弱化字，无分隔会连读）；自动生效状态徽章见 8.5
- **标题行布局与 y 轴口径（2026-12-16 实机反馈修订：底部对齐）**：local/remote/系统
  hosts 三处标题行统一经助手 `title_row_bottom_aligned`——**固定行高
  `BUTTON_HEIGHT`(32，库常量) + `Layout::left_to_right(Align::Max)` 整行底边对齐**：
  行内所有元素（图标/标题/文字 meta/徽章/按钮）的底边落在同一条水平线（实机反馈
  「按底部对齐，现在还是不对齐的」：原 `ui.horizontal` 中线对齐块中心一致但底边
  参差——只读徽章框底 71 vs 验证解析按钮框底 74，文字墨迹底 63~66）；右组经弹簧
  `add_space(available - 右组宽)` 贴右缘（条目行 ACTIONS_W 同款先例）；标题占位用
  `add_sized` 定宽 truncate（预算 = 标题之后一切控件宽度和，防 truncate 撑满顶出
  右组）。**禁用** `Layout::right_to_left(Align::TOP)`（顶对齐小字贴行顶、按钮文字
  居中钮内 ~6px 不齐）与 `right_to_left(Align::Center)`（egui 0.37 下元素竖排散架，
  对照实验证死，allocate_ui/add_sized 均救不了）；左组 meta 在前、视觉序 =
  `[meta·刷新于][行数·字节] [icon][标题] [徽章] ··· [验证解析][刷新]`
- 弱化提示与元信息语义的文字（标题行 meta、刷新时间、截断提示、弹窗/浮层/模态
  注记与说明、验证进行中提示等）统一 `Small` 12 档（§2.3 ramp 正用）；**例外**：
  列表计数行（空态判据分支③）与面板小标题维持现状；手写 `.size(12)` 仅提示语义
  位收编，标题栏应用名、设置节标题等专有位维持现状；heading/Body 档不动
- **hosts 正文编辑器（2026-11-19 迁库 multiline_text_edit）**：官方 TextBox 形态
  （Wrap 折行、聚焦 accent 下划线、封顶态内建滚动），行号列随迁撤除（原
  「评审钉死的防错位硬约束」条载体消失——行数统计由标题行「N 行 · M B」承接；
  per-entry scope_id 隔离，见 §8.2 多行规格句）；remote/系统 hosts 只读视图维持
  逐行 Label 方案（无 TextEdit 无错位面）
- ~~编辑区 footer「N 行 · X B」保留~~ **2026-11-16 撤销（用户反馈「滚动条到不了底」
  根因）：独立 footer 与 ScrollArea 的高度账目差（-28 hack）永远差几像素——治本 =
  footer 删除，「N 行 · X B」并入标题行**（底对齐行视觉序：
  `[meta][行数·字节] [icon][标题] [徽章] ··· [↻]`，
  图标与行数间 `add_space(8)`）；ScrollArea 经 `content_card_frame` 卡壳占满
  卡内剩余高度（卡底与面板底对齐；「滚动条到不了底」治本契约的卡内延续
  ——高度账目以卡壳为界）；
  刷新中进度环（16）居中于 26×26 `allocate_exact_size` 槽位占位（与 icon_button
  命中区等尺寸，行高不跳）

### 8.5 交互定稿

- **反馈闭环（2026-11-15 UE 双审计 24 项摩擦点修复定稿，治「以为坏了/点了没反应」）**：
  - remote「立即刷新」：进行中进度环占位防重连点；完成 → 状态栏蓝字
    「刷新完成：内容已更新 / 与缓存一致」，失败红字
  - ✏ 保存失败**留在弹窗**（in-flight 禁保存钮显示「保存中…」，结果回传
    `edit_save_result`）；保存中弹窗锁定——取消钮 disabled / Esc / 点烟层
    均不关（失败回显在场承诺，防「已取消的修改实际生效 / 失败被吞」双泄漏，
    2026-11-20 补）；新建 remote 保存成功立即首拉
    （不等 30s 定时循环），未拉取时编辑区显示「等待首次拉取…」
  - 开关 flip 失败：state 层回滚 `on` 到原值并回写 config（UI ≠ hosts 脱节治理），
    行右缘 3s danger 红条警示；local 编辑稿删回原文 → 「…（编辑中）」徽章立即
    转为「✓ 已生效」（不卡死）
  - 状态栏错误 = 10s 新鲜期（`ErrorSink` 写入打时间戳，旧错误永驻误导新操作）；
    导入文件级错误（>10MB/非 UTF-8/非归档 JSON）弹 Modal「导入失败」而非只进
    状态栏；「可疑行:N」悬停显示含义
  - 首启自动 apply：存在 on=true 条目且本会话从未 apply → 首帧补一次（条目全亮
    而 hosts 未写 = 用户以为已生效，直击核心价值①）
  - ✕ 隐藏到托盘：隐藏期间托盘 tooltip = 「已驻留托盘，左键图标唤回窗口」，
    唤回还原；✕ 悬停提示「隐藏到托盘（不退出）」
- **删除（用户拍板「行内图标按钮，不用右键」）**：🗑 点击 → 确认弹窗「删除条目？
  删除后不可恢复」[删除/取消]（库 ContentDialog Primary 左首）→ 物理删除
  （persist + apply 移出区块）；persist/apply 失败 → 弹窗关闭 + 状态栏红字详情
  （AGENTS §4.4，不静默；ContentDialog 点击必关模型；重试 = 重新点行内删除钮，
  删除进行中行内钮禁用）。误删兜底 = hosts.bak 滚动备份与导出归档
- **✏ 配置弹窗（新增/编辑共用组件）**：0.37 自带 **`egui::Modal`**（居中 + 自带背景
  压暗 + `should_close()` 统一处理点外部/Esc/✕；勿手写 Window+遮罩旧方案），宽
  ~400px，底部右对齐 [取消][保存（primary accent）]：
  - 编辑模式：标题（必填 trim）+ 类型只读徽章（创建后不可改）+ URL（remote）+
    刷新间隔预设下拉（remote）+ 上次刷新只读（无缓存显示「从未」）
  - 新建模式：类型**可选**（分段选择器 📄 local | 🌐 remote）；remote URL 必填
    （http/https 校验）；**新建条目默认 `on=true`**（GUI 人机确认回路与 agent 不同，
    新建即生效才配得上「正文自动生效、引导一步到位」；**MCP `add_entry` 保持
    `on=false` 不变**——两条入口在 state 层 `add_entry` 增加 `on` 参数区分）；
    保存后新条目追加列表尾部**并自动选中**（正文直接去编辑区写，自动生效接管）
  - 校验：弹窗内即时红字（字段下方），state 层 `update_entry`/`add_entry` 为最终
    校验权威（双保险）；保存失败红字留在弹窗内不静默
- **刷新间隔 = 预设下拉**（§8.2 ComboBox 规则）：关闭（无自动刷新，新建默认）/
  5 分钟 / 10 分钟 / 30 分钟 / 1 小时 / 6 小时 / 12 小时 / 每天 / 每周
- **local 正文自动生效（用户拍板「不要自己点保存」）**：TextEdit 输入停顿 ~800ms
  自动 persist + apply（+flushdns 视设置）；**无保存/放弃按钮**；标题行状态徽章
  「…（编辑中）/ ✓ 已生效 / ✗ 失败（详情见状态栏）」（代码渲染字样逐字一致）。
  强制落盘触发集（评审补全）：
  **切换条目前、隐藏到托盘（✕/热键隐藏）、托盘「退出」前**——退出序 = 编辑稿同步
  写进 state → `persist_sync` → gate 内同步 apply → exit（不留「config 新、hosts
  旧一拍」窗口）；✏/🗑 弹窗打开的瞬间也立即 flush pending 防抖（并发确定性）。
  **apply 串行 + 最新内容胜出（评审 P2）**：`rendered_block()` 快照挪进 io_gate
  **之内**重取，杜绝两次 debounce flush 的旧 block 后写覆盖新 block；UI 徽章跟随
  最后一次结果。已知代价（用户接受）：连续编辑中 hosts 以停顿后的中间状态短暂生效
- **导入（工具行「导入」，双格式自动识别）**：rfd 打开对话框 → 读文件字节 →
  **文件 >10MB 直接报错不进预览**（对齐 remote 拉取与条目正文上限）；非合法 UTF-8
  → 显式报错（与系统 hosts 严格 UTF-8 立场一致），UTF-8 BOM 剥离后解析；识别规则：
  JSON 语法成立 → **必须**是 `{"version":1,"entries":[…]}` 归档结构 → **归档导入**
  （逐条校验：kind ∈ local|remote（缺省 local）、remote url http(s)、interval ≥60、
  title 空补「未命名」、携带 deleted_at_ms 视为非法（防 serde 兼容读入后复活，评审 P3）、单条非法**剔除**并在预览标注「N 条不合法已剔除」——与
  state 层校验同规则；id 与现有或批内冲突 → 重生成 UUID，追加合并不覆盖；
  `on` 字段按归档原值保留）；JSON 成立但非归档结构（version≠1 / entries 非数组/
  任意其他 JSON）→ **显式报错不导入**（防把 JSON 垃圾静默塞进正文）；仅非 JSON
  内容 → **hosts 文本导入**（整个文件 = 1 条 local 条目，标题取文件名、预览窗可改，
  `on=true`）→ **预览确认弹窗**（格式、条数、标题列表、冲突说明、**「N 条将立即
  生效」提示**）→ 确认后批量 append + **单次** apply → 状态栏反馈。安全底线：只动
  entries 不动 settings（v0.2 §2.5 注入面不变）；hosts 文本进 local 条目正文，
  合并层标记行剥离防御照常；MCP 不暴露（交互动作）
- **update_entry 改 URL 的连带语义**：url 变更 → 清空 `last_refresh_ms`（复用
  30s 内补拉既有语义拉新地址，期间旧缓存正文保留渲染）；GUI 弹窗红字旁提示
  「URL 已变更，保存后自动拉取新地址」
- **导出**：保留 v0.2 两种格式（归档 JSON / 合并全文），rfd 保存对话框
- **系统 hosts 视图**：只读高亮 + 纯图标刷新钮（标题行同构降噪见 8.4；§7 机制保留）

### 8.6 设置弹窗（用户拍板「左列底部设置卡片」后重设计；2026-11-15 落地 Fluent 化修订）

- 形式：居中模态窗（同 8.5 规格），宽 ~500px，**无保存按钮**——每项改动即时保存
  即时生效（沿用 settings patch 语义）；✕/Esc/点外部关闭
- **Win11 设置页风格（2026-11-15 用户反馈：内容必须做成 Fluent 卡片）**：
  弹窗页底 = window_bg（哑光页底），组卡片 = panel_bg 满宽（8px 圆角 + 1px 描边 +
  12px 内距），组标题小字在卡片外；**每行 = label 左列（140px 对齐列）+ 控件贴右缘**
  （2026-11-16 修订：纯 RTL 把标签吸在控件旁、左侧大片空白，非 Win11 设置页样式；
  实现 = 外层 horizontal + `top_down(Align::LEFT)` 140px 标签列 + 嵌套
  `right_to_left(Align::Center)` 控件区）；标题下
  固定一行「更改即时保存并生效」小字，行内不再重复「（即时生效）」注解；必要行为
  说明（后置命令/热重启）以 11px 次要色置于行下
- **Modal 宽度收敛（2026-11-15 实测踩坑，勿回退）**：`egui::Modal` 是 Area——内容
  ui 的 `available_width()` = 全屏未收敛，卡片/RTL 行的 available 右缘会溢出弹窗
  （症状：卡片被 RTL 行撑到 558+ 弹窗超宽，或纯 checkbox 卡缩成内容宽）。治本 =
  弹窗内容闭包开头 `set_min_width(500.0)` **+ `set_max_width(500.0)`** 双夹，四张
  卡片内容开头 `set_min_width(476.0)`（=500−卡片内距24）；禁止散落固定值猜测
- **RTL 行 cross_align 陷阱（2026-11-15 实测踩坑）**：`Layout::right_to_left(align)`
  的参数是 **cross_align（垂直对齐）**；Align::Center 会让行在「剩余可用高度」（=
  整个面板/弹窗）里垂直居中——症状：标题行浮在面板正中、弹窗各行四散。一行式
  RTL 行一律 `right_to_left(Align::TOP)`（行贴光标下方）；行内控件错位用间距微调，
  不用 Center 兜底
- 分组与控件：

| 组 | 行 | 控件 |
|---|---|---|
| 外观 | 界面配色 | 分段选择器 深色/浅色/跟随系统（热切换） |
| 外观 | 界面字号 | 预设下拉 80/100/125/150/175/200%（非预设显示「自定义 N%」） |
| hosts 写入 | 写入后自动刷新 DNS | 开关 |
| hosts 写入 | apply 后置命令 | 文本输入（唯一保留的自由输入，命令本义） |
| MCP server（组标题右侧常驻状态徽章 `:17877 运行中`/已停止/错误；徽章三态均带 tooltip，错误态就地显示详情不逼用户去状态栏） | 启动 MCP server | 开关（变更热重启） |
| MCP server | 端口 | 数字输入（变更热重启） |
| 系统 | 开机自启 | 开关（schtasks 同步，失败红字就地显于弹窗底部；settings 已持久化不回滚开关） |
| 系统 | 全局热键 Alt+Shift+S | 开关（注册失败 → 红字就地显于弹窗底部，状态栏兜底） |
| 系统 | 权限 | 只读状态行：管理员（可写系统 hosts）/ 未提权（写 hosts 会失败，开机自启需提权） |

设置弹窗补充（2026-11-16 R3 审计）：内容体包 `ScrollArea::vertical`
（max_height = 视口高−180 预留）——矮窗/大字号下底部卡片可滚达（Modal 是 Area
无内建滚动）；编辑条目弹窗表单 = 固定 96px
标签列（值控件共享左缘，非流式标签锯齿），类型只读值 = 胶囊徽章 + 分离说明文字

- 错误反馈就地（2026-11-20 修订——原「失败进状态栏」在烟层后不可见且
  10s 过期）：保存设置失败（自启/persist 链）与热键注册失败红字显示于
  弹窗底部，两源在场时各占一行（对齐 MCP 徽章「错误态就地显示详情不逼
  用户去状态栏」原则）；清除分源——保存类失败（settings_save_error）
  由下一次任意保存成功清除、新失败覆盖旧文案，热键注册失败
  （hotkey_error）沿用热键线程既有生命周期；状态栏保留为弹窗已关时的
  兜底（MCP 徽章、权限行不变）

### 8.7 回收站移除（用户拍板「不要回收站」）

- **彻底移除软删机制**：删除 = 确认后物理删除；`Entry.deleted_at_ms` 退役
  （仅保留 serde 兼容**读取**；序列化恒跳过）；`find_active` 守卫、`restore_entry`、
  `trashed_count`、回收站窗口与 rail 入口全部移除
- **迁移语义写死（评审：防「复活进 hosts」误读）**：`store::load_or_import` 对
  带 `deleted_at_ms` 时间戳的残留条目 = **从 entries 数组物理移除**（retain，
  绝不是清空字段——清空 = 复活进区块，违背用户已拍板的删除意图），日志记录移除
  条数与标题，**清理后立即回写 config.json**（下次启动不再重复清理）；
  **必过迁移单测**：旧 config 含软删条目 → 加载后 entries 不含它、rendered_block
  不含其映射、序列化输出无该条目、日志有记录
- MCP 12→11：移除 `restore_entry`；`delete_entry` 移除 `permanent` 参数（恒物理删、
  不可恢复，idempotent=false）；`update_remote_settings` 扩展为
  `update_entry(id, title?, url?, refresh_interval_sec?)` 部分更新（title 通吃两种
  kind，url/interval 仅 remote，state 层单点校验）；`list_entries` 移除
  `include_deleted`；规范见 mcp-api.md §3.1
- 误删兜底：每次 apply 前的滚动备份 `hosts.bak` 仍在；条目级恢复走导出归档

### 8.8 验收清单（实现后逐项过）

> 截图验收工具约束（2026-11-15 教训）：本机 150% DPI，PowerShell 捕获脚本开头必须
> 调 `SetProcessDPIAware()`，再 `PrintWindow`（带 `PW_RENDERFULLCONTENT`=2）抓
> 窗口自身 surface——否则 DPI 虚拟化把真实 surface 裁成左上 2/3，右侧/底部元素
> 被误判「未渲染」。点击注入同理：
> `SetCursorPos` 是**屏幕坐标**，窗口位置随启动级联偏移（(0,0)→(76,76)→(342,342)
> 均实测），必须先 `GetWindowRect` 取窗口原点再换算窗口相对坐标，否则点击落在
> 窗口外、UI 被误判「点击无响应」。

- [ ] Segoe/MDL2 渲染无 tofu（深浅两主题目测）；Inter 兜底路径可用（改名系统字体临时
      验证）；segmdl2.ttf 改名 → 图标位退化文字按钮
- [ ] 标题栏：拖拽 / 双击最大化 / ☀ 深浅快切（跟随系统模式首击转显式选择）/ 最小化
      最大化关闭 / 边缘 8 区域 resize（最大化态拖拽=还原、手柄禁用）；✕ 后托盘可唤回；
      **[─] 最小化后托盘唤回**（Minimized(false) 链路）；提权 UAC 进程下拖拽/resize
      实机验证
- [ ] 列表：系统 hosts 行、设置行（fixed_list_row 与条目行同壳：34px/全宽/圆角 6/
      内缩 10/选中淡底+3px 条）、条目行 [✏][🗑][开关]、Win11 选中态（淡底+左缘
      3px 条）；过滤框不影响两固定行
- [ ] ✏ 弹窗：编辑（标题/URL/间隔预设/上次刷新只读）保存生效；新建（类型可选、
      默认 on）后自动选中且立即进区块；改 URL 后 30s 内补拉新地址
- [ ] 🗑 确认 → 物理消失；hosts 区块同步移除；apply 失败红字显式
- [ ] local 自动生效：停顿后 hosts 变化 + ✓ 徽章；切换条目/隐藏托盘/托盘退出均不丢字；
      apply 失败 ✗ 徽章 + 状态栏详情（`--no-default-features` 未提权下验证）；
      hosts 正文编辑器 = 库 TextBox 形态（聚焦下划线/封顶滚动），深浅两主题观感复验
- [ ] 导入：hosts 文本 → 单条目（立即生效提示）；归档 JSON → 追加（含 id 冲突重生
      成、非法条目剔除标注）；非归档 JSON / >10MB / 非 UTF-8 显式报错；settings
      未被动
- [ ] 刷新预设下拉：换选生效；旧非预设值显示「自定义 N 秒」
- [ ] 设置弹窗：分组即时生效（主题/字号/MCP 端口热重启/自启/热键）；四张 Fluent
      卡片满宽对齐（2026-11-15 定稿 §8.6）；RTL 行控件贴卡片右缘；Esc/✕/点外部关闭
- [ ] MCP：tools/list 11 工具；delete_entry 硬删；update_entry 部分更新
