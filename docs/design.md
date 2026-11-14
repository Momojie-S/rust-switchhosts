# rust-switchhosts 总体设计

> 状态：设计已定稿（2026-11-14），**实现未开始**。本目录骨架（AGENTS.md / README.md / docs/ / .gitignore / git init）由定稿会话建立。
> 动手实现前通读本文 + [hosts-merge.md](hosts-merge.md) + [mcp-api.md](mcp-api.md)，按 §11 实施顺序开工。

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
| 项目位置 | `D:\code\workspace\rust-switchhosts` |
| MCP 实现 | 自研 axum 无状态 streamable HTTP（POST 回 `application/json`），不用 rmcp（理由见 mcp-api.md） |
| MCP 端口 | 127.0.0.1:17877（config 可改）；`settings.mcp_enabled` 可整体开关，**改动热生效**——关=不监听，改端口=旧 listener graceful shutdown 后按新端口重启，无需重启应用 |
| Rust 基线 | stable 1.100+（2026-11-14 现状）；`edition = "2024"`；不建 `rust-toolchain.toml`，随 rustup 全局 stable 走 |
| 工程原则 | 任何方案治本、最优优先，禁止补丁式绕过（AGENTS.md §4.8）；权衡取舍先明示再定 |
| GUI 版本策略 | egui 0.37 线（0.37.0，2026-11 现状），Cargo.lock 锁定，minor 升级视为独立变更；选型依据与实现注意见 [gui-selection.md](gui-selection.md) |
| UI 主题 | 视觉现代化（2026-11-14 v0.3，ui-style.md）：开发者深色为默认主题（Linear/Raycast 式 token），浅色/跟随系统三选可热切换（`settings.theme`）；实现 = `theme.rs` 深浅双 Style + Inter/图标字体，Mica/Acrylic 材质与自绘无边框窗明确不做 |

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
| `main.rs` | 启动序：logger → 单实例 mutex → 加载 store（首启则导入）→ 起 tokio runtime（MCP + 刷新循环）→ tray-icon → eframe | 初始化失败要给明确报错 |
| `state.rs` | `AppState{entries, settings, apply_status, mcp_status}` + `Arc<RwLock<…>>` + 条目增删改/开关/apply 触发等操作方法 | 全局唯一真源 |
| `store.rs` | `config.json` 原子读写（tmp+rename）；首次运行从 `~/.SwitchHosts` 导入 | 导入只读旧目录，绝不回写 |
| `hosts.rs` | 系统 hosts 渲染/合并**纯函数**（无 IO） | 单测主战场，规范见 hosts-merge.md |
| `apply.rs` | merge → 备份 → 原子写系统 hosts → `ipconfig /flushdns` | flushdns 子进程以 CREATE_NO_WINDOW 静默执行，GUI 下不闪控制台窗口；返回 ApplyReport{ok, bytes, backup, error}；规范见 hosts-merge.md §5 |
| `remote.rs` | reqwest 拉取 remote 条目 + tokio 定时刷新循环 | rustls TLS；超时 30s；失败记录状态下轮重试，不 panic |
| `mcp.rs` | axum `POST /mcp` JSON-RPC + 12 个工具分发 | 工具集 = GUI 可操作内容（设置类不进 MCP）；规范见 mcp-api.md，含单测 |
| `tray.rs` | tray-icon 构建与菜单（每条目 CheckMenuItem 开关、打开窗口、刷新全部、退出） | 官方 egui.rs 示例模式 |
| `theme.rs` | 视觉主题：深浅双 Style 构造、设计 token（ui-style.md §2）、Inter/图标字体安装、palette 手绘取色 | state 层只存偏好；egui 副作用在 setup + logic() |
| `ui.rs` | eframe 主窗口 | 交互见 §10 |
| `win.rs` | Windows 杂项：单实例 mutex、schtasks 开机自启（`/RL HIGHEST`）、UAC 状态检查、全局热键线程（Alt+Shift+S，HotkeyHandle 停止句柄） | 自启与热键开关放 UI 设置区 |

## 6. 依赖（实现时取 crates.io 当前最新稳定版，不在文档锁版本）

eframe（egui）、tray-icon、tokio、axum、reqwest（rustls-tls）、serde + serde_json、anyhow、log + env_logger（日志文件写 `%APPDATA%\rust-switchhosts\logs`）、dirs、uuid（v4）、chrono（时间展示）、futures（join_all 并发解析）、rfd（导出保存对话框，最新稳定线）、egui_material_icons（Material 图标字体，ui-style.md §4）、embed-manifest + embed-resource（build.rs 用）、windows-sys（单实例/提权检查/消息框/全局热键）、tower（dev-dependency，axum oneshot 测试用）。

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
      "content": "127.0.0.1 example.local",
      "deleted_at_ms": null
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
- `deleted_at_ms`：回收站软删时间（v0.2 feature-pack-v0.2.md §2.6；None=活跃）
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
- MCP 传输、JSON-RPC 方法、9 个工具 schema、错误约定、ZCode 接入：**全文见 [mcp-api.md](mcp-api.md)**

## 10. UI 与托盘交互

### 主窗口（ui.rs）

视觉：开发者深色为默认主题（v0.3，token/几何/字体/图标规范见 ui-style.md）——Inter
拉丁字体 + 系统兜底中文、Material 图标、深浅双 Style 热切换；手绘取色一律走
`theme::palette(ctx.theme())`。

- 左侧条目列表：每行 `[on/off 勾选][类型图标 local/remote][title]`，选中行左缘 2px
  accent 条；底部按钮：新增条目、删除选中（需确认）
- 右侧编辑区（随选中条目切换）：
  - local：多行等宽编辑器 + 保存按钮（显式保存，不做自动保存；主按钮 accent 填充）
  - remote：url 输入框、刷新间隔（秒）、上次刷新时间、「立即刷新」按钮、缓存正文只读预览
- 底部状态栏：上次 apply 结果（成功时间/字节数/遗留剥离/**可疑行数**/错误详情/**后置命令错误**）、MCP server 状态（端口/已启动）、**热键注册错误**、提权状态、最近业务错误与通知
- 左侧列表底部：**「回收站 (N)」**（软删条目列表窗口：恢复/彻底删除）、**「导出…」**（条目归档 JSON / 合并结果全文，rfd 保存对话框）
- 左侧列表顶部：**过滤框**（大小写不敏感子串匹配标题/内容/url，v0.2；内嵌搜索图标）
- 全局热键 Alt+Shift+S：唤起/隐藏主窗口（settings.hotkey_enabled 可关；注册失败在状态栏显式提示）

### 设置窗口（ui.rs 内 egui::Window）

主窗口顶部「设置」按钮弹出；改动即时保存并即时生效：

- 「主题」三选：深色（默认）/ 浅色 / 跟随系统（settings.theme，ui-style.md §5，热切换）
- 「启动 MCP」开关（settings.mcp_enabled）+ MCP 端口输入框（改动 → MCP server 热重启，状态栏同步反映）
- 「apply 后自动 flushdns」开关（settings.flush_dns_after_apply）
- 「开机自启」开关（settings.autostart；提权构建下 schtasks 直接生效；非提权调试构建失败须显式反馈）
- 「界面字号」缩放（settings.ui_font_scale，0.8–2.0，×系统 DPI 即时生效）
- 「全局热键」开关（settings.hotkey_enabled，Alt+Shift+S）
- 「apply 后置命令」（settings.post_apply_cmd，apply 成功后后台执行 cmd /C；失败经状态栏显式提示）
- 当前提权状态只读展示

### 托盘（tray.rs）

- 菜单：每条目一个 CheckMenuItem（勾选=on，点击即切换并 apply）、分隔线、「刷新全部」「打开窗口」「退出」
- 左键/双击图标 → 打开/唤起主窗口（`ViewportCommand::Visible(true)` + Focus）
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
9. **v0.2 手动项**（feature-pack-v0.2.md §5）：Alt+Shift+S 唤起/隐藏循环 20 次；字号四档目测（0.8/1.0/1.5/2.0）；过滤框输入关键词看列表/计数；删除 → 回收站恢复/彻底删除；导出两种格式落盘核对；后置命令配置后 apply 看状态栏反馈
10. **v0.3 UI 手动项**（ui-style.md §6）：新配色可读性（深色下各层级/描边目测）；设置窗口主题三选热切换 + system 模式跟随 Windows 深浅色；Inter/雅黑混排基线对齐目测；图标在字号缩放下不发糊；主按钮 accent 填充与选中条 accent 条显示正确


## 13. 非目标（v1 明确不做）

- hosts 变更历史/快照（旧版有，个人不需要；v0.2 的回收站是**条目级软删**，不是 hosts 内容历史，二者不冲突）
- 多语言（~~主题切换~~ 已随 v0.3 实现——2026-11-14 移出非目标：设置区已有 ui_font_scale，主题是其自然延伸，深浅双 Style 热切换成本已压到最低；ui-style.md §5。材质 mica/acrylic 与自绘无边框窗仍不做，见 ui-style.md §1）
- MCP token 鉴权（仅 127.0.0.1 + 本机使用；将来需要再加）
- 跨平台（macOS/Linux）
- remote 条目正文编辑（只读缓存预览）
- 其他工具（如 old 版 SwitchHosts 3.x）配置导入
- v0.2 特性包内排除项见 feature-pack-v0.2.md §1.3（云同步/变量模板/定时切换/退出恢复默认 hosts/泛域名等）
