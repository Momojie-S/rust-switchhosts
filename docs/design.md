# rust-switchhosts 总体设计

> 状态：实现进行中（v0.1–v0.3 已提交，v0.5 Fluent 2 定稿设计评审通过后实施中）。
> 动手实现前通读本文 + [hosts-merge.md](hosts-merge.md) + [mcp-api.md](mcp-api.md) + [ui-style.md](ui-style.md)（§8 定稿），按 §11 实施顺序开工。

## 1. 背景与目标

用户现用 SwitchHosts 4.2.0（Electron 应用，装于 `D:\softwares\SwitchHosts`），频繁卡死，切换 hosts 时尤甚。且已发生一次真实事故：SwitchHosts 整文件替换写入系统 hosts 时，把文件中原有的 Tailscale MagicDNS 段覆盖丢失。

新工具的三条目标（优先级即排序）：

1. **安全写入**：只替换自己管辖的标记区块，区块外内容逐字保留
2. **轻量不卡**：单 exe 纯 Rust（egui + tray-icon），无浏览器内核
3. **Agent 可编程**：内置 HTTP MCP server（127.0.0.1:17877），供 ZCode 等 agent 查询/切换 hosts

## 2. 现状侦察结论（2026-11-14，实现时的迁移输入）

### 2.1 旧版 SwitchHosts 数据

- 版本 4.2.0，安装于 `D:\softwares\SwitchHosts\SwitchHosts.exe`；业务数据在 `C:\Users\Administrator\.SwitchHosts\`（4.x 多文件格式）：
  - `data\list\tree.json` —— 条目树数组。字段：`type`（remote / local / folder）、`url`（remote 条目）、`refresh_interval`（秒）、`title`、`id`（UUID）、`on`、`last_refresh` / `last_refresh_ms`
  - `data\collection\hosts\data\<n>.json` —— `{"id":"<条目UUID>","content":"<正文全文>","_id":"<n>"}`。注意 `id:"0"` 的那条是**系统原始 hosts 快照**，不是条目
  - `data\collection\hosts\ids.json` / `meta.json` —— 条目 id 列表与自增序号
  - `data\collection\history\` —— hosts 变更历史快照（本项目**不迁移**）
- 当前用户只有 1 条 remote 条目：GitHub520（`url: https://raw.hellogithub.com/hosts`，`refresh_interval: 3600`，`on: true`，缓存正文为 GitHub520 块）

### 2.2 系统 hosts 现状（事故现场）

- 文件：`C:\Windows\System32\drivers\etc\hosts`，71 行
- 第 23 行起有 `# --- SWITCHHOSTS_CONTENT_START ---`，**无对应 END 标记**，其后到文件尾全是 GitHub520 内容
- 旧版快照（`collection\hosts\data\1.json`，即 id "0" 系统快照）里存在的 Tailscale 段（两条 `*.taile745e6.ts.net` 映射）已被整文件替换覆盖丢失
- **本项目不自动恢复 Tailscale 段**（那是有主的内容，由用户重开 Tailscale MagicDNS 或从快照手工找回）；但新工具必须保证不再发生同类覆盖

### 2.3 开发环境

- Rust 工具链已装（2026-11-14，§11 步骤 0 完成）：rustup 1.29.3 管理，stable 1.100.0，host triple `x86_64-pc-windows-msvc`；MSVC 链接器复用既有 VS 2022 Build Tools（含 VC x64 工具集），无需另装
- `D:\code\workspace\` 下无既有 Rust 项目可参考

## 3. 已确认决策（用户拍板，不再重议）

| 决策点 | 结论 |
|---|---|
| UI 形态 | 系统托盘 + egui 主窗口（tray-icon crate） |
| 数据存储 | 自有格式（`%APPDATA%\rust-switchhosts\config.json`）+ 首次运行导入 `~/.SwitchHosts` |
| 提权 | 应用整体提权：manifest `requireAdministrator`，启动弹一次 UAC |
| 发布构建形态 | **静默 GUI 子系统**（2026-11-20）：`#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]`——release 无控制台黑窗（托盘静默驻留，panic 经 hook 落文件日志为唯一痕迹通道）；debug 保留控制台（panic 回显直显，形态零变化） |
| 项目位置 | `D:\code\workspace\rust-switchhosts` |
| MCP 实现 | 自研 axum 无状态 streamable HTTP（POST 回 `application/json`），不用 rmcp（理由见 mcp-api.md） |
| MCP 端口 | 127.0.0.1:17877（config 可改）；`settings.mcp_enabled` 可整体开关，**改动热生效**——关=不监听，改端口=旧 listener graceful shutdown 后按新端口重启，无需重启应用 |
| Rust 基线 | stable 1.100+（2026-11-14 现状）；`edition = "2024"`；不建 `rust-toolchain.toml`，随 rustup 全局 stable 走 |
| 工程原则 | 任何方案治本、最优优先，禁止补丁式绕过（AGENTS.md §4.8）；权衡取舍先明示再定 |
| GUI 版本策略 | egui 0.38 线（0.38.1，2026-12 现状；组件库 egui-fluent2 同批升 0.38），Cargo.lock 锁定，minor 升级视为独立变更；选型依据与实现注意见 [gui-selection.md](gui-selection.md) |
| UI 主题 | **Fluent 2 / Windows 11 原生设计语言**（2026-11-15 v0.5 定稿，ui-style.md §8，用户拍板）：Segoe UI + MDL2 图标（系统字体运行时加载，Inter/Material 兜底）、accent `#0078D4`、Win11 ListView 选中式、Fluent ToggleSwitch、**自绘无边框标题栏**（用户明确「要无边框」，失去系统 resize/Snap 的取舍已接受）；深浅/跟随系统三选热切换保留（`settings.theme`）；Mica/Acrylic 材质仍不做 |
| 窗口圆角 | **DWM 显式圆角**（2026-11-23 用户拍板「都做」，翻 v0.5「直角接受」案）：无边框窗口经 `DWMWA_WINDOW_CORNER_PREFERENCE=DWMWCP_ROUND` 由系统合成器上 8px 圆角（win.rs `apply_rounded_corners`，run_native 闭包内一次性调用）；失败环境（非 Win11 等）warn 后静默降级直角；Aero Snap 取舍维持 v0.5 已接受状态（ui-style.md §1/§8.3 同步翻案） |
| 三层表面体系 | **B 档卡片承载**（2026-11-24 用户从 A/B/C 三候选对比快照中拍板）：窗底 `window_bg`（左列）→ 内容层 `layer_bg`（编辑区）→ 卡层 `card_bg`+描边（hosts 正文容器 `content_card_frame`）三级梯度；系统性页边距（左列 12/编辑区外缘 16）；全用库现役 token 零库改动；瞬态行/验证面板跟随标题行所在层（B=卡外面板层）；最小窗 760×560 快照档入验收（ui-style.md §8.4 三层表面体系句/页边距句同步） |
| 回收站 | **移除**（2026-11-15 v0.5，用户拍板「不要回收站」）：删除 = 确认后物理删除（不可恢复）；MCP 12→11（restore_entry 移除、delete_entry 硬删、update_remote_settings→update_entry 部分更新）；`deleted_at_ms` 字段退役（仅 serde 兼容读取 + 加载清理）；误删兜底 = hosts.bak 滚动备份（ui-style.md §8.5） |
| 删除确认 Enter 默认钮 | **主钮 = 删除**（2026-11-20 用户拍板，不再重议）：WinUI ContentDialog default button = Primary 标准直译，平台一致性优先；误删兜底同回收站行（hosts.bak + 删条目不动区块外内容）；不取「谨慎档」（Enter=取消）——只防弹窗弹出瞬间正在打字的窄场景，代价是全体键盘用户长期多一步（ui.rs default=Primary 现状实现，ui-style.md §8 快捷键表在案） |
| 导入 | 双格式自动识别 + 追加合并（2026-11-15 v0.5）：纯 hosts 文本 → 1 条 local 条目（业界通用格式）；本工具归档 JSON → 逐条追加（id 冲突重生成 UUID）；均预览确认，**不覆盖现有条目、不动 settings**；MCP 不暴露（ui-style.md §8.5） |
| 区块外部修改冲突 | 检测（快照 `hosts.last` 落盘逐字节比对，2026-11-16 R5b 用户确认遗留清单）+ **GUI=Ask**（跳写 + 模态三选：覆盖重写/导入为条目/暂不处理）+ **MCP/模态解决=Overwrite**（备份先行、响应显式回告）+ 退出 flush=Ask；真首跑无快照为唯一盲写窗口（已接受残余风险）；冲突期操作沿用既有 apply 失败语义、实际写盘成功统一收敛清除——细则见 hosts-merge.md §5.3 与 docs/r5b-plan.md §2 |
| UI 组件库 | **自研库 egui-fluent2 接入**（2026-11-17）：Fluent 2 主题与控件子集提炼为独立自用库（GitHub Momojie-S/egui-fluent2，同机 `../egui-fluent2`），本项目以 path 依赖消费；主题层单一真源在库（palette/双 Style/字体装链/图标码位），theme.rs 瘦身为门面：转发 + 项目装配包装（`install_styles` 转发后修三槽位：`selection.bg_fill`/`selection.stroke` 整对恢复现状——该槽双职兼选中文本前景与聚焦 TextEdit 边框，accent 实底演进只能成对采、随阶段二 text_edit 迁移裁定；`popup_shadow` 恢复 egui 基线——弹窗阴影裁定延续；`text_cursor`=accent 为唯一采纳演进）+ 项目特有件；控件层随库「一组件一迭代」重建逐个迁移（阶段二，每组件一个 change，装配差异点届时逐项重审）。库稳定后 path 切 git 锁版本 |

## 4. 架构总览

单进程，三部分：

- **主线程**：eframe/egui 事件循环（主窗口 + `update()` 内 poll 托盘事件）
- **托盘**：tray-icon 在主线程创建，`TrayIcon` 存于 App state 保活（丢弃即消失）；事件经全局 receiver（`TrayIconEvent::receiver()` / `tray_icon::menu::MenuEvent::receiver()`）poll。集成模式参考 tray-icon 官方仓库 `examples/egui.rs`：事件轮询 + `ctx.request_repaint_after(500ms)` 兜底重绘
- **后台**：独立 tokio runtime 跑两件事：axum MCP server、remote 条目定时刷新循环

状态共享：`Arc<RwLock<AppState>>`（entries、settings、apply_status、mcp_status），全局唯一真源；后台线程改完状态后调用线程安全的 `egui::Context::request_repaint()` 唤醒 UI 重绘（egui Context 本身 Send+Sync，比 EventLoopProxy 简单直连）。

其他进程级约束：

- 单实例：命名 mutex（如 `rust-switchhosts-single`），第二个实例检测到即弹消息框退出，避免 MCP 端口冲突
- 退出路径唯一：托盘菜单「退出」；主窗口关闭 → 隐藏到托盘（`ViewportCommand::Visible(false)`）

## 5. 模块划分（src/）

| 模块 | 职责 | 关键点 |
|---|---|---|
| `main.rs` | 启动序：系统目录解析（config_dir/home_dir，None 即弹窗报错退出——**绝不回退 cwd 猜测**）→ logger → 单实例 mutex → 加载 store（首启则导入）→ 起 tokio runtime（MCP + 刷新循环）→ eframe（AppCreator 内创建托盘） | 初始化失败要给明确报错 |
| `state.rs` | `AppState{entries, settings, apply_status, mcp_status}` + `Arc<RwLock<…>>` + 条目增删改/开关/apply 触发等操作方法 | 全局唯一真源 |
| `store.rs` | `config.json` 原子读写（tmp+rename）；首次运行从 `~/.SwitchHosts` 导入 | 导入只读旧目录，绝不回写；目录解析 fail-fast（resolve 函数 + OnceLock，测试走 OVERRIDE） |
| `hosts.rs` | 系统 hosts 渲染/合并**纯函数**（无 IO） | 单测主战场，规范见 hosts-merge.md |
| `apply.rs` | merge → 备份 → 原子写系统 hosts → `ipconfig /flushdns` | flushdns 子进程以 CREATE_NO_WINDOW 静默执行，GUI 下不闪控制台窗口；返回 ApplyReport{ok, bytes, backup, error}；规范见 hosts-merge.md §5 |
| `remote.rs` | reqwest 拉取 remote 条目 + tokio 定时刷新循环 | rustls TLS；超时 30s；失败记录状态下轮重试，不 panic |
| `mcp.rs` | axum `POST /mcp` JSON-RPC + 11 个工具分发 | 工具集 = GUI 可操作内容（设置类不进 MCP）；规范见 mcp-api.md，含单测 |
| `resolve.rs` | DNS 解析共享层（GUI「验证解析」与 MCP `resolve_hostnames` 共用；去重/50 上限/5s 超时/判定纯函数） | r5b-plan §3，2026-11-16 自 mcp.rs 抽取，工具契约零改动 |
| `tray.rs` | tray-icon 构建与菜单（每条目 CheckMenuItem 开关、打开窗口、刷新全部、退出） | 官方 egui.rs 示例模式 |
| `theme.rs` | 视觉门面：转发 egui-fluent2 主题层（palette/双 Style/图标码位；字体装链经 main.rs 直调库）+ 装配包装 `install_styles`（转发后修三槽位：`selection.bg_fill`/`selection.stroke` 整对恢复现状、`popup_shadow` 恢复 egui 基线；`text_cursor`=accent 采库版）+ 项目特有件（hosts 语法高亮 token SyntaxColors 与 hosts_line_job、paint_focus_ring 自门控实现 + filled_button 纯转发〔atom align2 布局上下文适配壳已退役：库迭代㉛ button 内容对齐显式化（CENTER_CENTER 钉死），2026-11-21 壳退役批〕；钮类四件已于阶段二迁库） | state 层只存偏好；egui 副作用在 setup + logic()；图标一律 Proportional 族渲染（规则真源在库） |
| `ui.rs` | eframe 主窗口 | 交互见 §10 |
| `win.rs` | Windows 杂项：单实例 mutex、schtasks 开机自启（`/RL HIGHEST`）、UAC 状态检查、全局热键线程（Alt+Shift+S，HotkeyHandle 停止句柄） | 自启与热键开关放 UI 设置区 |

## 6. 依赖（实现时取 crates.io 当前最新稳定版，不在文档锁版本）

eframe（egui）、tray-icon、tokio、axum、reqwest（rustls-tls）、serde + serde_json、anyhow、log + env_logger（日志文件写 `%APPDATA%\rust-switchhosts\logs`）、dirs、uuid（v4）、chrono（时间展示）、futures（join_all 并发解析）、rfd（导入/导出对话框，最新稳定线）、embed-manifest + embed-resource（build.rs 用）、windows-sys（单实例/提权检查/消息框/全局热键）、tower（dev-dependency，axum oneshot 测试用）、egui-fluent2（path 依赖 `../egui-fluent2`，自研 Fluent 2 主题与控件子集；传递依赖仅 egui + log，树内已有——零新增；同 egui 0.38 线，升版与 egui 同步，见 §3 GUI 版本策略）。（v0.5：egui_material_icons 已移除——图标改系统 segmdl2.ttf，ui-style.md §8.1）

cargo（1.100+）默认对未使用依赖告警，构建时留意清理，作为 AGENTS.md §4.7「依赖保持精简」的例行检查手段。

## 7. 数据模型 / 存储与导入

### 7.1 config.json（`%APPDATA%\rust-switchhosts\config.json`，原子写）

```json
{
  "version": 1,
  "entries": [
    {
      "id": "<uuid>",
      "title": "github",
      "kind": "remote",
      "on": true,
      "url": "https://raw.hellogithub.com/hosts",
      "refresh_interval_sec": 3600,
      "last_refresh_ms": 1777138265038
    },
    {
      "id": "<uuid>",
      "title": "dev",
      "kind": "local",
      "on": false,
      "content": "127.0.0.1 example.local"
    }
  ],
  "settings": {
    "mcp_enabled": true,
    "mcp_port": 17877,
    "flush_dns_after_apply": true,
    "autostart": false,
    "ui_font_scale": 1.0,
    "hotkey_enabled": true,
    "post_apply_cmd": null,
    "theme": "dark"
  }
}
```

- 条目正文内联存储（个人规模足够，不做多文件拆分）
- 所有写盘走 tmp + rename
- ~~`deleted_at_ms`：回收站软删时间~~（v0.5 移除回收站，ui-style.md §8.5；字段仅
  保留 serde 兼容**读取**用于旧 config 迁移——加载时清理带时间戳的软删残留条目，
  序列化恒跳过）
- 新增 settings 字段均有 serde default，旧 config.json 直接兼容（v0.2）
- `theme`：UI 主题偏好 dark/light/system（v0.3 ui-style.md §5；default dark）

### 7.2 首启导入（`%APPDATA%` 无 config.json 时执行一次）

1. 读 `~/.SwitchHosts/data/list/tree.json`，逐条映射：
   - `remote` → kind=remote（保留 url / refresh_interval / on / title / **原 UUID**）
   - `local` → kind=local（保留 on / title / 原 UUID）
   - `folder` → 忽略并记日志（拍平策略，用户的树当前无 folder）
2. 正文匹配：扫 `data/collection/hosts/data/*.json`，按文件内 `id` 字段等于条目 id 取 `content`（跳过 id "0" 系统快照）
3. remote 条目若无缓存正文 → 导入后立即触发一次刷新
4. 导入完成后写 config.json；此后**永不重导**（目录里已有 config.json 就跳过）
5. 对 `~/.SwitchHosts` 只读，绝不回写（保证旧版仍可用，用户可随时切回）

## 8. 提权与自启

- manifest `requireAdministrator` 由 build.rs 嵌入（embed-manifest），feature 门控：默认 feature `elevated` 打开；`cargo run --no-default-features` 开发调试不弹 UAC（此时写 hosts 会权限失败，属预期，可用于测试失败反馈路径）
- 开机自启（UI 设置区开关）：应用已提权，可直接 `schtasks /Create /SC ONLOGON /TN rust-switchhosts /TR "<exe全路径>" /RL HIGHEST /F`；关闭即 `/Delete /TN rust-switchhosts /F`

## 9. hosts 合并与 MCP —— 摘要

- hosts 合并算法、标记格式、遗留区块处理、备份与原子写、单测清单：**全文见 [hosts-merge.md](hosts-merge.md)**
- MCP 传输、JSON-RPC 方法、11 个工具 schema、错误约定、ZCode 接入：**全文见 [mcp-api.md](mcp-api.md)**

## 10. UI 与托盘交互

### 主窗口（ui.rs）

视觉：**Fluent 2 / Windows 11 原生设计语言**（v0.5 定稿，完整版式/控件/弹窗/验收
规范见 ui-style.md §8——本节只留交互总账，细节以 ui-style.md 为验收标准）。

- **自绘无边框标题栏**（36px）：标题文字 + 拖拽区（StartDrag、双击最大化）+
  主题快切 ☀/🌙 + 最小化/最大化/关闭（✕=隐藏到托盘）；边缘 8 区域交互 resize
  （Aero Snap 放弃，用户接受）
- **左列 300px（rail 取消）**：系统 hosts 卡片（顶部常驻）→ 工具行（+新增/导入/
  导出）→ 过滤框 → 条目行 `[类型图标][标题] ··· [✏][🗑][拨动开关]`（选中 = Win11
  ListView 淡 accent 底 + 左缘 3px 条）→ 设置卡片（底部常驻）
- **✏ 配置弹窗**（新增/编辑共用）：标题 / 类型徽章（新建可选、创建后只读）/
  URL / 刷新间隔预设下拉 / 上次刷新只读；保存 = `update_entry`/`add_entry` 持久化
  + apply；新建后自动选中
- **🗑 行内删除**：确认「删除后不可恢复」→ 物理删除（无右键菜单）
- **冲突模态**（R5b，r5b-plan §2.4）：检出区块外部修改时弹出（Esc/「暂不处理」钮=暂不处理，点烟层不关）——
  覆盖重写（accent 主钮）/ 导入为条目（磁盘区块剥标记成新 local 条目并自动选中）/
  暂不处理（dismissed；状态栏「hosts 待处理 ⚠」常驻 +「处理冲突」钮重开，
  「重新应用」钮在冲突态改重开模态）；模态内失败红字留窗、按钮防双发
- 右侧编辑区（随选中条目切换）：
  - local：可编辑正文（库 multiline_text_edit：Wrap 折行、无行号），**停顿 ~800ms
    自动 persist+apply（无保存按钮）**，标题行状态徽章 …/✓/✗，切换/关窗前强制落盘
  - remote：标题行刷新按钮 + **验证解析按钮**（缓存正文逐主机 `期望→实际` 判定，
    结果卡片内联展示，R5b r5b-plan §3.2）+ 缓存正文只读预览（行号 + 语法高亮）
  - 系统 hosts：只读查看 + 刷新按钮
- 底部状态栏：上次 apply 结果（成功时间/**可疑行数**仅 >0 时显示/错误详情/**后置命令错误**——2026-11-15 用户反馈降噪：字节数与遗留剥离标志对用户无意义，仅保留在 MCP `apply_hosts` 返回值中，状态栏不再显示；业务错误 10s 新鲜期，旧错误不永驻——UE 审计 #22）、**跨条目重名段「重名:N」**（>0 才出现、悬停明细，R5b §5.2 与可疑行同款）、MCP server 状态（端口/已启动）、**热键注册错误**、提权状态、最近业务错误与通知；local/remote 编辑区标题行下另有跨条目重名内联警示（参与条目视角，R5b docs/r5b-plan.md §1.4）
- 左侧列表工具行：**+ 新增 / 导入… / 导出…**；导入 = 双格式自动识别（hosts 文本 →
  1 条 local 条目 / 归档 JSON → 追加合并、id 冲突重生成 UUID）+ 预览确认 + 单次
  apply，只动 entries 不动 settings；导出 = 归档 JSON / 合并全文（rfd 对话框）
- 过滤框：大小写不敏感子串匹配标题/内容/url（v0.2；内嵌搜索图标）
- **设置弹窗**（设置卡片打开）：分组卡片（外观/hosts 写入/MCP server/系统）、无保存
  按钮、每项即时生效——主题三选、字号预设下拉、flushdns 开关、后置命令、MCP 开关
  +端口（热重启）+运行徽章、自启、热键、权限只读行（ui-style.md §8.6 全表）
- 全局热键 Alt+Shift+S：唤起/隐藏主窗口（settings.hotkey_enabled 可关；注册失败在状态栏显式提示）

### 设置弹窗（ui.rs，2026-11-15 v0.5 重设计）

左列底部**设置卡片**打开；规格与分组全表见 ui-style.md §8.6（v0.2/v0.3 的「顶部
设置按钮 + 自由拖条字号」旧规格作废）。要点：分组卡片（外观/hosts 写入/MCP server/
系统）、无保存按钮每项即时生效（settings patch 语义）、字号改预设下拉（80–200%，
自定义 N% 兜底）、MCP 组带运行状态徽章。

### 托盘（tray.rs）

- 菜单：每条目一个 CheckMenuItem（勾选=on，点击即切换并 apply）、分隔线、「刷新全部」「打开窗口」「退出」
- 左键/双击图标 → 打开/唤起主窗口（`ViewportCommand::Visible(true)` + Focus；**窗口处于最小化时须先发 `Minimized(false)` 再 Focus**——winit 对最小化窗口 focus 是 no-op，ui-style.md §8.3）
- **「退出」前强制落盘**（v0.5）：local 编辑稿同步写进 state → `persist_sync` → gate 内同步 apply → exit（不留 config 新/hosts 旧窗口；ui-style.md §8.5）
- 事件在 `update()` 里 poll receiver + `request_repaint_after(500ms)` 兜底

## 11. 实施顺序

0. **环境**：`winget install Rustlang.Rustup`（默认 x86_64-pc-windows-msvc）；rustup 报缺 VS Build Tools 时 `winget install Microsoft.VisualStudio.2022.BuildTools --override "--add Microsoft.VisualStudio.Workload.VCTools"`（若已有 VS 则跳过）
1. `cargo new` + Cargo.toml 依赖骨架 + `.gitignore` 已有
2. `store.rs`：config 读写 + 导入（先有数据层）
3. `hosts.rs`：渲染/合并纯函数 + 单测（安全核心先行，hosts-merge.md 单测清单全绿再往下）
4. `apply.rs`：备份 + 原子写 + flushdns
5. `mcp.rs`：axum JSON-RPC + 工具 + 单测
6. `tray.rs` + `ui.rs` 接线（托盘事件、窗口、状态栏）
7. `remote.rs`：拉取 + 定时刷新循环
8. `build.rs` manifest/icon + feature 门控；`win.rs` 自启
9. `main.rs` 串启动序 + 单实例
10. README 收尾（含 ZCode MCP 接入示例与截图占位）

## 12. 验证清单

1. `cargo test` 全绿（hosts-merge.md 清单 + mcp.rs 分发测试）
2. `cargo run` → UAC → 窗口 + 托盘出现；确认 GitHub520 条目已导入且 on
3. curl 三连（见 mcp-api.md §6）：`initialize` → `tools/list` → `tools/call list_entries`，均得合法 JSON-RPC 响应
4. curl `tools/call set_entry_enabled` 切换 → 检查系统 hosts：旧 SWITCHHOSTS 区块已收敛为带 END 的 RUST_SWITCHHOSTS 区块，区块外其余行逐字未动
5. `ipconfig /displaydns | findstr github` 验证 flushdns 生效
6. ZCode 配置 `{"mcpServers": {"rust-switchhosts": {"type": "http", "url": "http://127.0.0.1:17877/mcp"}}}`，让 agent 实际调用切换并复核 hosts
7. 负向：`cargo run --no-default-features`（未提权）下触发写 hosts → 得到明确权限错误反馈，程序不崩
8. 设置区关掉「启动 MCP」→ 17877 连接拒绝；开启并改端口 → 新端口 curl 三连可用、旧端口连接拒绝
9. **v0.2 手动项**（feature-pack-v0.2.md §5）：Alt+Shift+S 唤起/隐藏循环 20 次；字号预设档位目测（80/100/125/150/175/200%，§8.6）；过滤框输入关键词看列表/计数；~~删除 → 回收站恢复/彻底删除~~（v0.5 改：删除 → 确认框 → 物理消失）；导出两种格式落盘核对；后置命令配置后 apply 看状态栏反馈
10. **v0.3 UI 手动项**（ui-style.md §6）：新配色可读性（深色下各层级/描边目测）；设置窗口主题三选热切换 + system 模式跟随 Windows 深浅色；Segoe/中文兜底混排基线对齐目测（v0.5）；图标在字号缩放下不发糊；主按钮 accent 填充与选中条 accent 条显示正确
11. **v0.5 Fluent 2 手动项**（ui-style.md §8.8 验收清单全过）：自绘标题栏（拖拽/双击最大化/☀ 快切/三钮/边缘 resize/✕ 托盘唤回）；卡片布局（系统 hosts 卡片、设置卡片、行内 ✏🗑）；✏ 弹窗编辑+新建（自动选中）；🗑 确认后物理删除；local 自动生效（停顿落盘+徽章）；导入双格式（hosts 文本/JSON 含 id 冲突）；刷新预设下拉（自定义兜底）；设置弹窗即时生效；Segoe/MDL2 无 tofu；MCP 11 工具 curl 抽查


## 13. 非目标（v1 明确不做）

- hosts 变更历史/快照（旧版有，个人不需要；v0.2 的回收站曾为条目级软删，v0.5 已随用户拍板整体移除，见 ui-style.md §8.5）
- 多语言（~~主题切换~~ 已随 v0.3 实现——2026-11-14 移出非目标；~~自绘无边框窗~~ 2026-11-15 随 Fluent 2 定稿实现并接受失去 Aero Snap 的取舍，ui-style.md §8.3。材质 mica/acrylic 仍不做，见 ui-style.md §1）
- 回收站/条目级软删恢复（2026-11-15 用户拍板移除并加入非目标；误删兜底走 hosts.bak 备份与导出归档）
- MCP token 鉴权（仅 127.0.0.1 + 本机使用；将来需要再加）
- 跨平台（macOS/Linux）
- remote 条目正文编辑（只读缓存预览）
- 其他工具（如 old 版 SwitchHosts 3.x）配置导入
- v0.2 特性包内排除项见 feature-pack-v0.2.md §1.3（云同步/变量模板/定时切换/退出恢复默认 hosts/泛域名等）
