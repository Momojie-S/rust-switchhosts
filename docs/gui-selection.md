# GUI 框架选型调研

> 2026-11-14 定稿。本文记录 egui 选型的完整依据（此前仅一句「egui 主窗口」无论证），供未来重审或升级时引用。三份并行调研（egui/eframe 深查、iced+Slint 深查、Dioxus/Tauri/gpui/托盘生态横查）的全部关键结论均经 GitHub issue / crates.io API / 官方文档当日记实核对。

## 1. 需求基准（来自 design.md，按优先级）

| # | 需求 | 对 GUI 的具体要求 |
|---|---|---|
| 1 | 单 exe、无浏览器内核、轻量 | 体积小、启动快、依赖少；**排除一切 webview 架构** |
| 2 | 托盘常驻（关闭=隐藏，提权常驻） | 空闲 CPU/GPU ≈ 0；隐藏/唤起窗口可靠 |
| 3 | UI 复杂度低 | 列表（checkbox 行）+ 多行等宽编辑器（local 条目）+ 只读预览（remote）+ 状态栏 |
| 4 | 中文用户本机使用 | Windows 中文 IME 输入正文必须可靠 |
| 5 | tray-icon 独立集成 | 框架不绑架托盘方案 |
| 6 | 维护健康、许可宽松 | 活跃维护、MIT/Apache 级许可优先 |

## 2. 候选全景与出局裁决

| 候选 | 2026-11 状态 | 裁决 | 出局/保留理由 |
|---|---|---|---|
| Tauri 2 | stable（v2.10+），生态最大 | ❌ 出局 | Windows 上渲染走系统 WebView2（Win10 1803+/Win11 随系统分发）——**违反「无浏览器内核」硬约束**；峰值内存 307-739MB（2026-08 Zenn 实测），对托盘常驻偏重 |
| Dioxus 0.7 | desktop 默认仍用 wry/WebView2，原生渲染器（Blitz）仅实验性；1.0 未发布；2026-09 团队并入 Cognition | ❌ 出局 | 同样违反「无浏览器内核」；文本编辑天花板是 HTML textarea；团队精力转向后节奏放缓 |
| gpui | Apache-2.0 独立发布；Windows 后端随 Zed 落地；官方自述「tied to Zed」 | ❌ 出局 | 裸框架**无内置文本输入组件**（需抄 780 行示例）、IME 输入-删除-再输入 panic（2026 survey 实测）、读屏不工作——与本需求 3/4 正面冲突 |
| Xilem 0.3 | pre-alpha（官方自述），月下载 ~530 | ❌ 出局 | 不可用于真实项目 |
| GTK4 (gtk-rs/Relm4) | 2.4k stars，Windows 打包/观感差 | ❌ 出局 | Windows 非主场，无优势 |
| **egui/eframe** | 0.37.0（2026-10-15），MIT OR Apache-2.0，Rerun 团队主导维护 | ✅ **选定** | 详见 §3 |
| **iced 0.14** | 0.14.0（2025-12-07），COSMIC 桌面背书 | ⚠️ 强候选，败于 IME | 详见 §4 |
| **Slint 1.18** | 1.18.1（2026-09-21），节奏最稳（2 月/minor） | ⚠️ 强候选，败于大文本 | 详见 §5 |

## 3. egui/eframe：选定依据

**版本线**：0.33 已停更（最后补丁 2025-12），当前 stable 为 0.36.x / 0.37.0；MSRV 1.95（本机 stable 1.100 满足）；**选 0.37 线**（最新线才持续收 patch，0.36 会在 0.38 发布后冻结）。发布节奏 2-3 月一个 minor，Rerun 团队主导，无停更迹象。

| 需求项 | egui 表现 | 证据 |
|---|---|---|
| 单 exe/体积 | glow 后端 + strip + LTO 约 **6-10MB**（社区数据，无权威基准，待本项目实测） | [性能对比](http://lukaskalbertodt.github.io/2023/02/03/tauri-iced-egui-performance-comparison.html) |
| 空闲占用 | reactive 按需重绘；最小化高 CPU（#3982）与隐藏窗口持续重绘（#4917）两个 issue 均**已修复**（2024）；强制每帧重绘才会 ~2.5% CPU（#4062 讨论） | [egui#4917](https://github.com/emilk/egui/issues/4917)、[讨论#4062](https://github.com/emilk/egui/discussions/4062) |
| 中文 IME | 候选窗跟随文本光标（PR #8681 已并入 egui-winit）；2026-08 survey 实测：**egui 是「IME + 屏幕阅读器双正常」仅有的两家之一**（另一家 Masonry） | [2026 survey](https://blog.wybxc.cc/blog/rust-gui-survey-2026/) |
| 多行编辑 | TextEdit 大文本 re-layout 卡顿（#3086）**已于 2025-04 修复关闭**；`code_editor()` 只提供等宽+锁定滚动，无行号（需要再加 `egui_code_editor`，可选） | [egui#3086](https://github.com/emilk/egui/issues/3086) |
| 隐藏到托盘 | Windows 完全隐藏可行（官方讨论 #737）；「Visible(false) 后唤不回」（#5229）已于 2026-03 修复（0.34+）；**#3655（对隐藏 viewport 发命令无效）仍 open → 必须走 EventLoopProxy 模式**（§6.1） | [egui#3655](https://github.com/emilk/egui/issues/3655) |
| tray-icon 集成 | tray-icon 仓库**官方自带 `examples/egui.rs`**（EventLoopProxy 桥接模式），即 design.md §4 引用的模式 | [tray-icon/examples/egui.rs](https://github.com/tauri-apps/tray-icon/blob/dev/examples/egui.rs) |
| 生产背书 | Rerun viewer、Tritium（法律 IDE）、Ferrite、Amazon Prime Video 内部工具链 | [Tritium](https://tritium.legal/blog/desktop) |

**内存**：142-157MB 峰值（2026-08 macOS 实测，含 ~25MB CJK 字体），与 iced 同档，约 Slint 的 1.1 倍、Tauri 的 1/2。

## 4. iced：强候选，为什么败

**杀手锏证据：Windows 中文输入有未修复的崩溃风险。** IME 支持是 0.14（2025-12）才加入的；中文 preedit 按字节切片越界 panic（PR #3290，2026-03）**至今未合并**——中文用户输入正文存在崩溃边角；Windows 日文 IME 候选窗异常（#3189）仍 open。对一个中文用户编辑 hosts 正文的工具，这是不可接受的已知风险。

次要理由：
- **发布节奏慢**：minor 间隔 7-15 个月，0.14 发布后 11 个月无补丁；COSMIC 背书重但那是 Linux 桌面场景，Windows 桌面工具案例少
- **GPU 回退缺陷**：找不到 GPU adapter 才回退 tiny-skia 软件渲染；枚举到 adapter 但渲染失败（老 GPU/VM/RDP 常见）会直接 panic。规避需编译纯 tiny-skia 构建，而 tiny-skia 后端文本渲染慢（#3368：1080p 整屏 ~40 行裁剪即卡）
- **text_editor 大文本**：千行级卡顿的社区报告存在，官方 FAQ 自认 text editing「likely has a bunch of issues still」，无官方 tracking issue
- **无内建托盘**（#124 自 2019 开放至今），仍需 tray-icon 桥接——这点与 egui 持平，不构成差异

## 5. Slint：强候选，为什么败

**杀手锏证据：大文本编辑是被记录且未根治的短板，Windows 上实测更差。**「365 行文件渲染就非常慢」（#9704，Windows 1.13.1）、「输入大量字符显著卡顿」（#6944）、社区优化 PR #12039（含 viewport culling）被维护者拒绝合并、自述「加 10000 行仍冻结」——截至 2026-09 **大文本编辑未根本解决**。GitHub520 块约 1400 行，正落在雷区。

次要理由：
- **Windows 微软拼音卡死**：#8716 维护者承认「issue remains real，多名用户报告，难以复现」未解决；IME 组合串丢字（#10861）open
- **软件渲染器文本「limited to western scripts」**（官方文档原文）：RDP/无 GL 环境回退 software 后 CJK 文本渲染有风险（未实测，存疑但存在）
- SystemTrayIcon 内建托盘是加分项，但 1.17（2026-06）才落地、仅 5 个月历史，1.19 还在修「菜单为空」（#13693）
- License 三选一（GPLv3 / Royalty-free 2.0 含署名义务 / 商业）：本项目可无义务使用，但相比 MIT/Apache 是长期心智负担

**值得承认的优点**：节奏最稳（2 月/minor）、体积最小（software 3.9MB/内存 14MB，femtovg 3.5MB/51MB）、默认 feature 含 system-tray、工业 HMI 生产案例扎实。若本项目是「小内容、按钮为主」的工具，Slint 甚至是更优解——是「多行编辑器 + 中文」两个需求把它压下去的。

## 6. 实现注意事项（调研直接产出的工程约束）

1. **隐藏/唤起窗口**：eframe 0.34+ 已修复「Visible(false) 后唤不回」（#5229，2026-03 关闭），官方示例模式可用——update() 里 poll 托盘事件后发 `ViewportCommand::Visible(true)`。#3655（对隐藏态 viewport 发命令无效）仍 open，故除 Visible 外不要对隐藏窗口发其他 viewport 命令；§7-3 的隐藏→唤起→再隐藏循环实测是兜底
2. **禁止任何每帧强制重绘**：remote 刷新等后台事件用 `ctx.request_repaint()` / `request_repaint_after` 唤醒；不做常驻动画。Tritium 团队公开踩过「CPU hog」坑（复杂 UI 每帧重绘），本工具 UI 简单 + reactive 模式即可近零占用
3. **TextEdit 规模预期**：#3086 修复后几十 KB 级正文可用；remote 预览只读，风险更低；若实测卡顿再引入 `egui_code_editor`（行号），不预先引入
4. **DPI**：egui-winit 自动同步缩放；跨不同缩放比例的多显示器拖拽有 open bug #7648，单显示器场景无碍，不投入
5. **tray-icon Windows 已知问题均为体验级**（tooltip 不可隐藏、菜单不随暗色模式、菜单可能弹到任务栏后、点击事件重复 #292），无阻塞级；#292 实现时留意事件去重
6. **渲染后端选型（2026-11-14 两轮决策，最终 wgpu）**：
   - 首版用了 eframe 默认 features（wgpu 后端），release 实测 19MB；为对照 §3「glow 约 6-10MB」预估改为 `default-features = false` + `glow`，实测 12.7MB
   - **复核后改回 wgpu 并定稿**：两个后端渲染同一套 egui tessellation/shader 管线，画质像素级等价，「效果」不是选型维度；真正的差异是故障兜底——Windows RDP 会话下 OpenGL context 创建失败致 glow **启动即崩**（egui #2573），wgpu 自动走 WARP 软渲染可用，且 eframe 无自动回退。本机为远程使用场景（ToDesk + RDP 侦听），健壮性优先；体积代价（19MB vs 12.7MB）经确认可接受
   - 配置：`default-features = false` + `wgpu`（保留 default_fonts/system_fonts/accesskit/clipboard/links/web_screen_reader，Linux 的 wayland/x11 裁掉）；启用多个渲染 feature 时需在 `NativeOptions.renderer` 显式指定 Wgpu（`Renderer::default()` 优先 Glow）

## 7. 残余风险与验证点（进入实现清单）

| # | 待验证 | 验证方式 |
|---|---|---|
| 1 | 托盘隐藏态实际 CPU/GPU 占用 | 实现后任务管理器/资源监视器实测，目标 ≈0% |
| 2 | GitHub520 规模（~1400 行）正文在 TextEdit 中编辑手感 | 以真实缓存正文做手测 |
| 3 | 隐藏→唤起→再隐藏循环可靠性（#5229 修复较新） | 托盘菜单反复切换 20 次 |
| 4 | release 体积 | ~~预期 6-10MB（glow 社区数据，egui 0.21 时代、无 system_fonts/accesskit）~~ **定稿 wgpu 后端实测 ≈ 19MB**：含 naga 着色器编译器与整条 GPU 抽象栈，换来 RDP/异常环境兜底（§6-6）；体积代价经确认接受。参照：Electron 版 SwitchHosts 安装体积 100MB+ |

## 8. 主要数据来源

- egui：[crates.io/eframe](https://crates.io/api/v1/crates/eframe)、[issue #3086](https://github.com/emilk/egui/issues/3086)、[#3655](https://github.com/emilk/egui/issues/3655)、[#5229](https://github.com/emilk/egui/issues/5229)、[#4917](https://github.com/emilk/egui/issues/4917)、[egui-winit CHANGELOG](https://github.com/emilk/egui/blob/main/crates/egui-winit/CHANGELOG.md)、[accessibility.md](https://github.com/emilk/egui/blob/main/docs/accessibility.md)
- iced：[CHANGELOG](https://github.com/iced-rs/iced/blob/master/CHANGELOG.md)、[PR #2777 (IME)](https://github.com/iced-rs/iced/pull/2777)、[PR #3290 (preedit panic, 未合并)](https://github.com/iced-rs/iced/pull/3290)、[issue #2719 (daemon 高 CPU)](https://github.com/iced-rs/iced/issues/2719)、[#3368 (tiny-skia 文本慢)](https://github.com/iced-rs/iced/issues/3368)、[#124 (托盘, open)](https://github.com/iced-rs/iced/issues/124)、[FAQ](https://book.iced.rs/faq.html)
- Slint：[Releases](https://github.com/slint-ui/slint/releases)、[LICENSE.md](https://github.com/slint-ui/slint/blob/master/LICENSE.md)、[TextEdit 大文本 #9704](https://github.com/slint-ui/slint/issues/9704)、[#6944](https://github.com/slint-ui/slint/issues/6944)、[PR #12039 (被拒)](https://github.com/slint-ui/slint/pull/12039)、[#8716 (微软拼音)](https://github.com/slint-ui/slint/issues/8716)、[SystemTrayIcon 文档](https://docs.slint.dev/latest/docs/slint/reference/window/systemtrayicon)、[渲染器文档](https://github.com/slint-ui/slint/blob/master/docs/astro/src/content/docs/guide/backends-and-renderers/backends_and_renderers.mdx)
- Dioxus/Tauri/gpui：[dioxus 0.7 发布](https://dioxuslabs.com/blog/release-070)、[加入 Cognition](https://dioxuslabs.com/blog/joining-cognition)、[Tauri WebView2 分发](https://v2.tauri.app/distribute/windows-installer/)、[gpui.rs](https://gpui.rs)、[Xilem pre-alpha 自述](https://github.com/linebender/xilem)
- 横向实测：[Zenn 15 框架内存实测 (2026-08)](https://zenn.dev/mizugeeks/articles/1019cf2353d343?locale=en)、[2026 GUI survey（IME/读屏功能实测）](https://blog.wybxc.cc/blog/rust-gui-survey-2026/)、[Kalbertodt 性能对比 (2023)](http://lukaskalbertodt.github.io/2023/02/03/tauri-iced-egui-performance-comparison.html)、[Tritium 博客](https://tritium.legal/blog/desktop)
- 托盘：[tray-icon 仓库](https://github.com/tauri-apps/tray-icon)（含 examples/egui.rs 与 open issues）
