# 特性包 v0.2 设计（2026-11-14，经设计评审修订）

> 本文是 v0.2 特性包的唯一设计依据，自包含。决策级变更须先改本文再动代码（AGENTS.md §1）。
> 来源：oldj/SwitchHosts（27.4k stars，v5 Tauri 架构）官方功能清单 + 社区 issue 热度调研
>（2026-11-14 经 gh api 实测 reactions/comments），对照本项目 v0.1.0 现状筛选。
> 修订记录：2026-11-14 设计评审（P0-1 热键 API 矛盾、P1-1 按 id 守卫矩阵、P1-2 delete 边界、
> P1-3 invalid_lines 定义、P1-4 resolve 元数据、P1-5 导出定位、P1-6 字号 DPI 机制、
> P1-7 post_cmd 显式化、P2 全部）——已全部采纳。

## 1. 调研与筛选

### 1.1 原版 v5 官方功能 vs 本项目 v0.1.0

| 原版功能 | 本项目 | 差距判定 |
|---|---|---|
| local/remote/group/folder 条目 | local/remote 平铺 | 分组未做（见 §1.3 排除） |
| 主窗口/托盘快速切换 | 已有 | — |
| hosts 语法高亮 | 无高亮 | 编辑器增强（本轮不做，见 §1.3） |
| Find and replace across entries | **无** | → 特性 1（搜索过滤） |
| remote 手动/定时/启动时刷新 | 已有（30s 轮 + 启动首轮） | — |
| **import/export hosts data** | 仅 SwitchHosts 导入 | → 特性 5（导出） |
| **回收站（trashcan，可恢复删除）** | 硬删 + 确认框 | → 特性 6（回收站） |
| preferences：post-apply commands / launch at login / local HTTP API | 自启/MCP 已有；**post-apply 无** | → 特性 4 |
| 写系统 hosts 前编码备份 | 我们更严：非 UTF-8 拒写 | 保持现状（更安全） |

### 1.2 社区高热度需求（open issues，2026-11-14 实测）

| issue | 需求 | 热度 | 判定 |
|---|---|---|---|
| #270 | 全局快捷键唤起 | r=4（FR 最高） | → 特性 3 |
| #454 / #371 | 字号调整 | r=4, c=8 | → 特性 2 |
| #91 | 退出时恢复默认 hosts | r=3 | 排除（§1.3） |
| #403 | 预览合并结果 | r=0 | → 由特性 5 的「导出合并结果」覆盖 |
| #406 | 检测 IP/ping 可达 | r=0 | → 特性 7（DNS 解析验证，agent 化） |
| #451 | 「删除功能在哪」/ 误删恢复 | r=0 但原版为它建了 trashcan | → 特性 6 |
| #446 / #560 | 变量/占位符 | r=0 | 排除 |
| #557 | 命令模式 | r=0 | 已被 MCP 天然覆盖 |
| #562 | 启动时更新订阅 + 一键全部刷新 | — | 已有 |
| #630 | 定时切换 | r=0 | 排除 |
| #651 | 泛域名 | r=0 | 排除 |

### 1.3 排除项与理由（留痕）

- **云同步 / gist / Git 拉取**（#258/#524/#558/#480）：超出单机工具定位，引入账号/凭据面；将来需要可走 remote 条目 URL 已覆盖大半场景
- **变量/环境变量占位符**（#446/#560）：模板引擎复杂度高、热度低；hosts 内容直写更可审计
- **定时切换**（#630）：个人使用频次低；且 remote 条目的定时刷新已覆盖「按时间更新内容」的主场景
- **退出恢复默认 hosts**（#91）：与「关窗驻留托盘、关闭后仍生效」的核心语义冲突，且误关软件导致 hosts 失效是危险行为；已有备份 + 单条目停用流程足够
- **泛域名**（#651）：系统 hosts 文件本身不支持通配符，实现只能是软件层 DNS 劫持，远超本项目边界
- **编辑器语法高亮/行号**：egui CodeMirror 级编辑器成本高；hosts 内容通常短，合并预览（特性 5 导出）已可核对
- **分文件夹/分组**：v5 才加，v4 主流版本无；条目搜索（特性 1）解决「多」的问题后，分组的必要性显著下降

## 2. 特性设计

### 2.1 特性 1：条目搜索过滤（UI）

- 左侧列表顶部加 `TextEdit` 单行过滤框（占位符「过滤：标题/内容/url」）
- 语义：大小写不敏感的子串匹配，命中 `title` ∨ `content` ∨ `url` 任一字段即显示；空输入 = 全部
- 纯 UI 层过滤（读态）：不改变数据、不影响托盘菜单与 MCP `list_entries`
- 计数提示：过滤生效时列表底部显示「N/M 条」；0 命中显示空态文案
- 选中态保护：过滤后当前选中条目被滤掉 → 切换到过滤结果首项（或清选），不保留悬空选中

### 2.2 特性 2：字号缩放（UI + 设置）

- `Settings.ui_font_scale: f32`（serde default 1.0；合法域 0.8–2.0，**state 层单点 clamp**，update_settings 内完成）
- 实现（**DPI 机制**，2026-11-14 评审修订）：`pixels_per_point = native_dpi_ppp × ui_font_scale`。
  **实现留痕（代码评审 P2-12）**：egui 0.38 提供 `ctx.set_zoom_factor(scale)`，官方语义
  ppp = zoom_factor × native_pixels_per_point 且 egui-winit 只管 native 部分、不重置
  zoom_factor——故实现为 `logic()` 里比较 `ctx.zoom_factor()` 与 settings 值、不等才
  set，与设计的乘法机制等价且更贴合 0.38 API；DPI 变化自动叠加，用户缩放互不覆盖
- **v0.5 注（ui-style §8.6 覆盖）**：字号已从 drag 滑条改预设下拉（80–200%，自定义 N% 兜底）；本节提交机制（防抖即时提交）仍有效。
- 设置窗口 drag 值滑条；提交沿用现有机制：**500ms 防抖即时提交 + 关窗立即提交**（ui.rs 现状如此，非「关窗才提交」）
- 实现注意：比较用 f32 精确相等即可（同值来源）；跨显示器 DPI 变化无需额外事件，每帧比较天然自适应

### 2.3 特性 3：全局热键（Win32 + 设置）

- `Settings.hotkey_enabled: bool`（serde default true）；热键固定 `Alt+Shift+S`（v1 不做自定义键位——RegisterHotKey 组合有限，固定键覆盖 #270 主诉求，避免键位编辑 UI）
- `win.rs` 新增：
  ```rust
  pub struct HotkeyHandle { pub thread_id: u32, join: JoinHandle<()> }
  pub fn spawn_hotkey_thread(waker: Waker, flag: Arc<AtomicBool>) -> Result<HotkeyHandle, String>
  ```
  - 线程入口先 `GetCurrentThreadId` 经 channel 回传 thread_id（handle 持有），再 `RegisterHotKeyW(HWND_MESSAGE, id=1, MOD_ALT|MOD_SHIFT|MOD_NOREPEAT, 'S')`，失败经同一 channel 回传 Err；成功后进入 `GetMessageW` 循环
  - `WM_HOTKEY` → `flag.swap(true)`（防丢按）+ `waker.wake()`
  - 停止 = `PostThreadMessageW(thread_id, WM_QUIT)` + `join()`；**线程退出时 Windows 自动注销其注册的热键**（这是重启后能重新注册的前提，属平台语义，留痕于此）
- 状态面落点（2026-11-14 评审修订）：`AppState.hotkey_error: Option<String>`（Some = 注册失败原因）——UI 状态栏显示；注册成功时清空。热键不进 McpStatus
- **接线点**（评审修订，写死实现层）：生命周期由 `main.rs` 管理，风格对齐现有 supervisor：
  - 启动：`settings.hotkey_enabled == true` → spawn；失败写 `hotkey_error`
  - 变更：main.rs 消费 `settings_rx`（watch，与 mcp supervisor 同源），`hotkey_enabled` 变化 → 停止（PostThreadMessage+join）或重启；state 层只存数据不做 Win32 副作用
- UI `logic()` 轮询 flag（`swap(false)` 消费）→ **visibility 判定用 UiApp 自持 bool**（不依赖 ViewportInfo）：可见 → `ViewportCommand::Visible(false)`；不可见 → `Visible(true)`。**Focus 降级声明**（#3655：隐藏态只保证 Visible 命令有效）：唤起只发 `Visible(true)`；置前不保证，可接受（若实测不置前，后续帧在窗口可见后补发 Focus——两段式，不在同一帧对隐藏 viewport 发非 Visible 命令）
- 热键只在提权进程内有效；未提权（--no-default-features）下同样注册，无提权依赖

### 2.4 特性 4：apply 后置命令（设置）

- `Settings.post_apply_cmd: Option<String>`（serde default None）
- 触发点：`apply_inner` 成功写盘且 flushdns 步骤之后（apply.rs 末尾），读 settings 取命令，`cmd /C <cmd>` + `CREATE_NO_WINDOW` **后台 spawn（不 join、不阻塞 apply 返回）**
- 结果可见性（2026-11-14 评审修订，不静默）：命令完成后写 `ApplyStatus.post_cmd_error: Option<String>`（共享状态，ApplyStatus 本就是 /health 与 UI 状态栏的上次 apply 摘要载体）；成功则清空。**时序语义**：因命令异步执行，同步 `ApplyReport` 不含该字段（响应先于命令完成），错误经 ApplyStatus 异步可见——UI 状态栏显示「后置命令失败：<原因>」，/health 的 last_apply 摘要透出
- 不并入 `ApplyReport.ok`（hosts 写入成功即 ok，AGENTS §4.4 语义不变）；post_cmd 是附属动作，失败显式但不阻断、不回滚
- 不暴露给 MCP（设置类，遵循「GUI 设置不进 MCP」既定原则）
- 安全边界：命令由本机用户在 GUI 配置，以当前（提权）进程权限执行；非 remote 可注入面

### 2.5 特性 5：导出（store + UI）

> **2026-11-15（v0.5）修订**：「不做导入」已翻案——用户质疑「有导出为什么没有导入」，
> 定稿**双格式导入**（纯 hosts 文本 → 单条 local 条目；本工具归档 JSON → 追加合并、
> 预览确认 + id 冲突重生成 UUID + **只动 entries 不动 settings**，原注入面底线不变），
> 见 ui-style.md §8.5；入口已从「左侧列表底部」移至左列工具行。其余导出语义不变。

- 入口：左侧列表底部「导出…」按钮 → 弹窗选择类型 → `rfd` 系统保存对话框（**最新稳定线**，不锁死版本，design.md §6 原则；阻塞式 `FileDialog::save_file()` 必须放 `spawn_blocking`，避免卡 egui 帧与托盘事件）
- **定位（2026-11-14 评审修订，选最贴合「hosts data」语义的方案 a）**：导出仅条目数据（entries），**不含 settings**——`post_apply_cmd` 是提权进程执行的任意命令行、mcp_port/条目正文（内网域名）同样敏感，随任选路径落盘违背最小暴露；导出 = 活跃条目数据归档（**不含软删条目**，导出语义 = 当前生效数据集）
- 两种导出：
  1. **本工具配置归档 JSON**：`{"version":1,"entries":[…]}`（与 config.json 的 entries 同构；自描述格式，本项目可用；~~不做对应导入~~ → v0.5 实现追加合并导入，settings 永不出现在交换格式里）
  2. **合并结果全文**（当前 `merge_hosts` 输出，含标记区块，`.txt`）——即 #403 预览需求的落点
- MCP 不暴露导出（文件对话框是交互动作）

### 2.6 特性 6：回收站（软删除，模型级）

> **⚠ 2026-11-15（v0.5）整体作废**：用户拍板「不要回收站」，软删机制彻底移除——
> 删除 = 确认后物理删除；`deleted_at_ms` 退役（仅 serde 兼容读取 + 加载清理）；
> MCP 12→11（restore_entry 移除、delete_entry 回归硬删、update_remote_settings→
> update_entry 部分更新、list_entries 移除 include_deleted）。以下原文仅留痕，
> 实现与测试以下列修订后的 mcp-api.md §3.1 / ui-style.md §8.5 为准。

- `Entry` 增加 `deleted_at_ms: Option<i64>`（serde default → 旧 config.json 无此字段直接兼容）
- 状态机：
  - `delete_entry(id)`：活跃条目 → **软删**（写锁内置 `deleted_at_ms=Some(now)`）→ persist + apply（从渲染区块移除）；**已删条目再软删 → 幂等成功**（无变化不重复 apply，idempotentHint 保持 true）
  - `restore_entry(id)`：已删 → 清 `deleted_at_ms` → persist + apply（回归渲染）；活跃条目 → Err「条目未删除」；不存在 → Err
  - `purge_entry(id)`：仅已软删条目可物理移除（活跃条目须先软删）；**不触发 apply**（不在区块内，与 remote.rs「内容变化才 apply」先例同理由）；UI 彻底删除走二次确认框，MCP `delete_entry{permanent:true}` 直接执行（agent 显式传参 = 显式意图，description 写明不可恢复）
- **过滤矩阵（2026-11-14 评审修订，两类分开枚举，state 层单点守卫）**：
  - **遍历/列表类**（统一过滤 `deleted_at_ms.is_some()`）：`rendered_block`、托盘菜单重建、remote 刷新循环（`refresh_all` 的 ids 收集 + `tick_once` 的 due 收集）、`entries_signature`、`store::load_or_import` 的启动首轮 needs 收集、UI 左侧列表、`UiApp::new` 初始选中
  - **按 id 操作类守卫**（state 层统一助手 `find_active(id)`，单点校验，错误文案统一「条目已删除（可 restore_entry 恢复）」）：`set_entry_on_and_apply`（toggle/flip）、`set_entry_content`、`update_remote_settings`、`get_entry_content` 路径、`refresh_one`（remote.rs，对已删条目 Err）；`delete_entry`/`purge_entry`/`restore_entry` 例外（它们本身就是回收站操作，按状态机语义处理）
- UI：左侧底部「回收站 (N)」按钮 → 弹窗列表（标题/删除时间），每行「恢复 / 彻底删除」；托盘菜单与左侧列表均不显示已删条目
- 膨胀：软删条目保留在 config.json，条目数有限（人工管理规模）+ 单条正文 ≤10MB 上限，膨胀有界；不自动清理（用户显式 purge），留痕
- MCP（tools 10→12）：
  - `delete_entry`：新增可选 `permanent: bool`（default false）。**工具 description 重写**（旧文案 "Permanently delete… cannot be undone" 在软删化后不成立）：默认软删可恢复；permanent=true 物理删除不可恢复；destructiveHint 维持 true（permanent 路径存在）
  - 新增 `restore_entry(id)`：annotations (readOnly=false, destructive=false, idempotent=true, openWorld=false)；返回 `{"id","restored":true}`
  - `list_entries` 加可选 `include_deleted: bool`（default false）；true 时返回体条目含 `deleted_at_ms` 字段
  - `get_entry_content`/`set_entry_enabled`/`set_entry_content`/`update_remote_settings`/`refresh_remote` 对已删条目 → isError「条目已删除（可 restore_entry 恢复）」
  - initialize `instructions` 补一句回收站语义（删除默认可恢复、purge 不可逆）
- UI 现有删除确认框文案改写（原「不可撤销」→「已删除条目可在回收站恢复」；彻底删除单独确认）

### 2.7 特性 7：MCP `resolve_hostnames`（DNS 验证）

- 参数：`{"hostnames": ["a.example.com", ...]}`，**inputSchema 声明 `minItems:1, maxItems:50`**（与 -32602 校验一致）；服务端去重、截断到 50
- 实现：`spawn_blocking` + `futures` 并发（或 tokio join_all）：每项 `(host.as_str(), 80u16).to_socket_addrs()`（std 系统解析器，**尊重 hosts 文件 → 正好验证 hosts 生效**），单项 `tokio::time::timeout(5s)` 包裹；并发执行避免顺序 50×5s 最坏情况撞客户端超时
- 返回：`{"results":[{"hostname","ips":["1.2.3.4"],"error"?}]}`；解析失败是数据不是调用失败 → **不 isError**（error 在 result 内）
- annotations（2026-11-14 评审修订）：readOnlyHint=true、destructiveHint=false、idempotentHint=true、**openWorldHint=true**（系统解析器触达外部 DNS，符合 mcp-api.md §3.0 openWorld 语义；该文档「仅 refresh_remote」的表述随 step 9 一并修订）
- 用途：agent 改完 hosts 后闭环验证「域名是否解析到预期 IP」——对应 #406 的 agent 化，比 ping 更普适（ping 常被防火墙拦）

### 2.8 特性 8：无效行统计（hosts-merge 规范小扩展）

- `hosts.rs` 新增纯函数 `count_suspicious_lines(content: &str) -> usize`：
  - **统计对象（2026-11-14 评审修订，写死）**：合并后落盘全文（`apply_inner` 在 merge 之后调用一行）——顺带反映 remote 内容质量；区块内/外都算（hosts 文件整体的可疑行数）
  - 对**非注释、非空**行做格式检查：先剥离行尾 `#` 注释（hosts 格式允许 `IP host # comment`，不容忍会大面积误报），再校验 `<IPv4|IPv6> + 1..n 个主机名`（IP 用 std 解析校验，主机名字符集 `[A-Za-z0-9._-]`，每行至少一个）
  - 返回可疑行数；**纯计数、不改行为、不阻断**（hosts-merge 宽容解析原则不变）
- `ApplyReport` 增加 `invalid_lines: usize`；UI 状态栏 apply 摘要显示「N 行可疑」；MCP `apply_hosts` 返回值增加该字段
- hosts-merge.md 新小节（定义 + 用例）+ §5.6 ApplyReport 表 + 单测清单同步

## 3. 兼容与迁移

- `Settings` 新字段（ui_font_scale/hotkey_enabled/post_apply_cmd）全部 `#[serde(default)]`，旧 config.json 直接加载
- `Entry.deleted_at_ms` 同上；老数据无此字段 = 未删除（v0.5：字段退役，加载时清理残留软删条目）
- MCP 工具从 10 → 12：`restore_entry`、`resolve_hostnames` 新增；`delete_entry`/`list_entries` 新参数全可选——旧调用方语义兼容（delete 从「硬删」变「软删」是行为变化：更安全、可恢复，不破坏既有调用；tools/list 刷新后 12 工具可见）
- `/health` 的 `entries` 计数口径改为**活跃条目数**（留痕）
- config `version` 保持 1（字段只增不改语义）

## 4. 实施顺序（每步全绿再下一步）

1. `hosts.rs`：`count_suspicious_lines` 纯函数 + 单测（IPv4/IPv6/注释/行尾 # 注释/多主机名/非法行/空行边界）
2. `state.rs`：`deleted_at_ms` + 软删状态机（delete 幂等/restore/purge 守卫）+ `find_active(id)` 守卫助手接入全部按 id 操作 + 遍历过滤 + `Settings` 三新字段（scale clamp 单点/hotkey_enabled/post_apply_cmd）+ `ApplyStatus.post_cmd_error` + `AppState.hotkey_error` + patch 语义扩展 + 单测（软删状态机全链：delete→hosts 移除 / restore→回填 / purge 不 apply / purge 仅限已删 / 重复 delete / 对已删条目各操作报错 / signature 变化 / refresh_all+tick_once 跳过已删）
3. `store.rs`：旧配置兼容（serde default 天然覆盖）+ 导出函数（活跃条目归档 JSON / 合并全文）+ roundtrip 单测（导出 JSON 可被 load 路径解析）
4. `mcp.rs`：`restore_entry`/`resolve_hostnames` 新工具 + `delete_entry(permanent)` + `list_entries(include_deleted)` + `apply_hosts` 返回 invalid_lines + 12 工具 schema/annotations 全量更新（delete_entry description 重写、resolve openWorld=true）+ tests（单测矩阵：resolve 用 `localhost` + `*.invalid`（RFC 2606 永不解析域）避免真网依赖；软删经 MCP 全链）
5. `apply.rs`：ApplyReport.invalid_lines 透出 + post_apply_cmd 后台执行点（完成后更新 ApplyStatus.post_cmd_error）+ 单测
6. `win.rs`：`HotkeyHandle` + `spawn_hotkey_thread` + 单测（注册→PostThreadMessage 停止→join→再注册成功——同时验证停止句柄设计）
7. `ui.rs`：过滤框（含选中态保护）/ 字号滑条（ppp 乘法逻辑）/ 回收站窗口 / 导出弹窗（rfd in spawn_blocking）/ 设置窗口新项（滑条/热键开关/post_cmd 输入框）/ 热键 flag 消费（UiApp 自持 visibility bool + swap）/ 状态栏新增 hotkey_error 与 post_cmd_error 显示
8. `Cargo.toml`：+rfd（最新稳定线）；windows-sys +`Win32_UI_Input_KeyboardAndMouse`
9. docs 同步：design.md（§5 模块表、§6 依赖表 +rfd、§7.1 config schema 补新字段、§10 UI、§11 顺序、§12 验证清单）、mcp-api.md（12 工具表 + annotations 修订含「openWorld 仅 refresh_remote」表述、§7 测试清单）、hosts-merge.md（invalid_lines 新小节 + §5.6 + 单测清单）、README（功能清单）
10. release 构建 + 全量验证 + 提交

## 5. 风险与验证点

| # | 风险 | 验证 |
|---|---|---|
| 1 | 热键被其他软件占用 | 注册失败 → `hotkey_error` + 状态栏提示不崩溃；手动验证 Alt+Shift+S 唤起/隐藏循环 20 次 |
| 2 | 软删条目被定时刷新/托盘/MCP 误处理 | 过滤矩阵（§2.6）逐点单测覆盖 |
| 3 | MCP 旧调用方拿 10 工具缓存 | 新参数全可选；delete 软删语义更安全；tools/list 后 12 工具 |
| 4 | rfd 对话框在提权进程/egui 帧的行为 | spawn_blocking 隔离；手动验证导出弹窗 |
| 5 | 字号缩放与 DPI 叠乘失真 | §2.2 乘法机制 + 手动 0.8/1.0/1.5/2.0 四档目测 + 跨屏拖动 |
| 6 | 后置命令阻塞 apply | 后台 spawn 不 join；post_cmd_error 经 ApplyStatus 异步可见 |
| 7 | 热键线程生命周期（开关切换/重复注册） | win.rs 单测「注册→停止→再注册」；main.rs watch 消费切换 |
