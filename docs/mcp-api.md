# HTTP MCP server 规范

> 本文是 `src/mcp.rs` 的唯一实现依据。决策：**不用 rmcp**——本 server 只需要 tools 能力、无状态、无 SSE，自研 axum 实现约几百行，避免 rmcp 快速演进的 API 变动风险，且便于精确控制错误语义（见 AGENTS.md §4.7）。

## 1. 传输与端点

- 监听 `127.0.0.1:17877`（`settings.mcp_port` 可改；**仅 loopback，禁止 0.0.0.0**）
- 无状态 Streamable HTTP：无 session、无 SSE、无 GET 事件流。规范依据：MCP Streamable HTTP 允许 server 对 POST 以 `Content-Type: application/json` 单响应作答

| 端点 | 行为 |
|---|---|
| `POST /mcp` | JSON-RPC 2.0 单请求（不支持 batch，2025-06-18 版规范已移除 batch）；响应 `application/json` |
| `GET /mcp` | `405`（无 SSE 端点） |
| `DELETE /mcp` | `405`（无状态，无 session 可关） |
| `GET /health` | `{"ok":true,"version":"<CARGO_PKG_VERSION>","entries":<条目数>,"mcp_status":{"running","port","error"?},"last_apply":<ApplyReport 摘要，含 invalid_lines / post_cmd_error>}` |

- 请求头里的 `Mcp-Session-Id` 一律忽略
- server 生命周期随 settings：`mcp_enabled=false` 时完全不监听；`mcp_port` 改动即时热重启（旧 listener graceful shutdown → 新端口重启），无需重启应用
- `notifications/*`（无 id）→ HTTP `202`，空 body
- 非 JSON body → JSON-RPC error `-32700`

## 2. JSON-RPC 方法

| 方法 | 行为 |
|---|---|
| `initialize` | `result.protocolVersion`：**版本协商**（2026-11-14 修订，对齐官方 lifecycle MUST「server MUST respond with another protocol version it supports」）：server 唯一支持 `2025-06-18`；客户端请求版本在支持列表内则回显，否则回 `2025-06-18`（客户端无法支持时会自行断开，属规范行为）；`capabilities: {"tools": {"listChanged": false}}`；`serverInfo: {"name": "rust-switchhosts", "title": "Rust SwitchHosts", "version": <CARGO_PKG_VERSION>}`；`instructions`：给调用方 LLM 的使用提示（id 生命周期、自动 apply 语义、remote 正文只读、区块外不可编辑、GUI 设置不暴露） |
| `notifications/initialized` | `202` 空 |
| `tools/list` | 11 个工具（§3），含 inputSchema |
| `tools/call` | 分发执行；成功 `result.content=[{"type":"text","text":"<JSON 字符串>"}]`；业务失败 `result.isError=true`（§4） |
| `ping` | `result: {}` |
| 其他（resources/prompts 等） | error `-32601` |

> 2026-11-14 变更：工具集从 9 个增至 10 个（原 9 个 + `update_remote_settings`）。
> 2026-11-14（第二次）：工具元数据对齐官方规范（§3.0）——每工具补 `title` + 完整
> `annotations` 四项 hint，description 改英文并写全副作用/返回/错误条件，initialize
> 补 `serverInfo.title` 与 `instructions`，无参 schema 改官方推荐形式，interval 声明
> integer+minimum:60。
> 2026-11-14（第二次评审修订）：未知工具改 -32602（官方归 Protocol Errors，§4）；
> 版本协商改为固定回 2025-06-18（不再盲目回显，官方 lifecycle MUST）；delete_entry
> idempotentHint 修为 true；§5 留痕 rate limit 豁免理由。
> 2026-11-14（v0.2 特性包，feature-pack-v0.2.md）：工具 10→12（+`restore_entry`、
> +`resolve_hostnames`）；`delete_entry` 改回收站语义（默认软删可恢复，`permanent`
> 彻底删）；`list_entries` 加 `include_deleted`；`apply_hosts` 返回加 `invalid_lines`；
> §3.0 openWorld 表述随之修订（openWorld=true：refresh_remote + resolve_hostnames）。
> 2026-11-15（v0.5，用户拍板「不要回收站」，ui-style.md §8.5）：工具 12→11——移除
> `restore_entry`；`delete_entry` 回归硬删（移除 `permanent`，恒物理删除不可恢复，
> idempotentHint 改 false）；`list_entries` 移除 `include_deleted`；
> `update_remote_settings` 扩展为 `update_entry`（部分更新：title 通吃两种 kind，
> url/interval 仅 remote）；软删守卫段落随之移除（不存在已删状态）。
> 2026-11-16（R5b，r5b-plan §2.3）：**区块外部修改冲突语义**——MCP 全部写工具与
> `apply_hosts` 恒 Overwrite：检出系统 hosts 托管区块被外部修改（≠ 上次写入快照）
> 时照常覆写（备份先行，原内容进 hosts.bak），成功响应加
> `external_block_overwritten: true` 字段显式回告（GUI 侧为 Ask：跳写 + 模态三选，
> 见 hosts-merge.md §5.3）。`refresh_remote` 的 apply 段失败不再被吞：缓存已更新
> 但未应用的条目移入 `failed`（error 前缀「缓存已更新但未应用」），isError=true
> 语义不变。`resolve_hostnames` 实现移至共享模块 `resolve.rs`（契约零改动）。
> **Breaking change 提示**：工具更名与参数移除对持有旧 tools/list 缓存的调用方
> 不兼容（旧名 `update_remote_settings` / 已移除参数 → -32602）——调用方须重新
> `tools/list` 刷新。
> 原则：MCP 暴露的工具 = GUI 上可操作的内容（条目增删改/开关/刷新/apply），GUI 的
> 设置类操作（MCP 开关与端口、flushdns、开机自启）**不**进 MCP。

## 3. 工具清单（tools/list 的 inputSchema 按此表生成）

所有写操作（标注 ✍）成功后自动触发 apply（render + merge + 冲突检测 + 备份 + 原子写 + flushdns，见 hosts-merge.md §5）；apply 失败 → `isError=true` 并在 text 中带 `ApplyReport.error`。MCP 路径冲突恒 Overwrite，覆写成功的响应带 `external_block_overwritten: true`（§2 变更注记，2026-11-16）。

### 3.0 官方规范对齐（2026-11-14 修订）

工具元数据按 MCP 官方规范（协议版本 `2025-06-18`，命名规则引自 SEP-986）生成，以下为本仓实现约定：

- **命名**：工具名一律 snake_case，仅 `[A-Za-z0-9_.]`，1-64 字符（SEP-986 字符集）
- **`title`**：每工具必带英文展示名（官方展示优先级 title → annotations.title → name）
- **`description` / `instructions` 语言**：**英文**。这两个字段是给调用方 LLM 的输入（官方定位 "hint to the model"），官方示例均英文，模型兼容面最大；UI/日志/业务错误文本仍中文不变
- **description 内容**：说明做什么、副作用（自动 apply + 备份）、参数语义、返回 JSON 形状、错误条件——按官方「给模型的提示」定位写全
- **`annotations`**：每工具带全部四项 hint，语义严格按官方字段：
  - `readOnlyHint=true`：list_entries / get_entry_content / get_system_hosts / resolve_hostnames（不改环境）
  - `destructiveHint=true`：仅 delete_entry（物理删除不可恢复；其余写工具均为覆盖式可逆更新 → false，与官方 filesystem server 先例一致）
  - `idempotentHint=true`：同参重复调用无额外副作用者。delete_entry 重复调用第二次即「条目不存在」错误 → false；唯一另一 false 是 add_entry（重复调用新增重复条目）
  - `openWorldHint=true`：refresh_remote（访问条目 url 指向的外部世界）与 resolve_hostnames（系统解析器触达外部 DNS）
- **inputSchema**：无参数工具用官方推荐形式 `{"type":"object","additionalProperties":false}`；所有属性带 `description`；update_entry 的 `refresh_interval_sec` 声明为 `["integer","null"]` + `minimum:60` + `maximum:31536000`（三态：缺省=不修改 / null=清空 / 数字=设置；与 state 层校验一致，interval 本就是整数秒）；add_entry 的 `refresh_interval_sec` 声明为 `integer` + `minimum:60` + `maximum:31536000`（「无定时」由缺省承载，无 null 通道）
- **`outputSchema`/`structuredContent` 未启用（有意为之）**：规范为可选；本 server 所有返回本就是 text 内 JSON 字符串（单一形状，错误/成功同构），引入 structuredContent 需保证全部错误路径过 schema，收益不抵复杂度；将来需要再开

### 3.1 工具与元数据表（v0.5：11 工具）

✍ = 写工具（成功后自动 apply）；全部 ✍ 工具检出区块外部修改时恒 Overwrite 覆写（备份先行），覆写成功的响应额外带 `external_block_overwritten: true`（§2 变更注记；各工具英文 description 均已同步该副作用，refresh_remote 例外：覆写事实不单独回告字段）。

| # | 工具 | title | annotations | 参数 | 返回（text 内 JSON） |
|---|---|---|---|---|---|
| 1 | `list_entries` | List hosts entries | RO / idem | 无 | `{"entries":[{"id","title","kind","on","url?","refresh_interval_sec?","content_preview","last_refresh_ms?"}]}`（content_preview 取正文前 200 字符） |
| 2 | `set_entry_enabled` ✍ | Enable or disable a hosts entry | idem | `id: string, enabled: boolean` | `{"id","on","applied":true,"applied_at_ms"}` |
| 3 | `get_entry_content` | Get entry content | RO / idem | `id: string` | `{"id","kind","content","url?"}`（remote 返回缓存正文，只读） |
| 4 | `set_entry_content` ✍ | Set local entry content | idem | `id: string, content: string` | 仅 local；remote → isError 提示改用 refresh_remote；`{"id","applied":true}` |
| 5 | `add_entry` ✍ | Add a hosts entry | —（非幂等） | `title: string, kind: "local"|"remote", content?: string, url?: string, refresh_interval_sec?: integer(≥60, ≤31536000)` | `{"id","on":false}`；remote 必须给 url 且校验 http/https；新建条目默认 `on=false`，创建时不拉取（无 interval = 无定时刷新，创建后 30s 内自动补拉一次，之后仅 refresh_remote）；isError 可能已部分落盘（§4） |
| 6 | `delete_entry` ✍ | Delete a hosts entry | destructive | `id: string` | **物理删除，不可恢复**（自动 apply 移出区块）；重复调用第二次 → isError「条目不存在」；`{"deleted":true}` |
| 7 | `resolve_hostnames` | Resolve hostnames via system DNS | RO / idem / openWorld | `hostnames: string[]（1–50，去重）` | 系统解析器（尊重 hosts 文件）并发解析、单项 5s 超时；`{"results":[{"hostname","ips":[...]}` 或 `{"hostname","error"}]}`；解析失败是数据不是调用失败 → isError=false；空数组违反 minItems:1 → -32602（schema 级，不走 isError） |
| 8 | `refresh_remote` ✍ | Refresh remote entries | idem / openWorld | `id?: string` | 缺省刷新全部 remote 条目；`{"refreshed":[...],"failed":[...]}`；failed 非空时 isError=true 并带详情，refreshed 条目仍生效；单次拉取 10MB / 30s 上限 |
| 9 | `get_system_hosts` | Get system hosts file | RO / idem | 无 | `{"path":"C:\\Windows\\System32\\drivers\\etc\\hosts","content":"<全文>"}` |
| 10 | `apply_hosts` ✍ | Force apply to system hosts | idem | 无 | 强制重渲染写入；`{"bytes_written","backup_path","legacy_stripped","invalid_lines"}`（invalid_lines=合并后全文可疑行数，提示性） |
| 11 | `update_entry` ✍ | Update entry settings | idem | `id: string, title?: string, url?: string, refresh_interval_sec?: integer(≥60, ≤31536000)|null` | 部分更新（仅传的字段生效）：title 通吃两种 kind（空/纯空白 → isError，与 add_entry 同规则）；url/refresh_interval_sec 仅 remote（local 传 url → isError）；url 须 http/https、interval ∈ [60, 31536000]（**state 层单点校验**）；**url 变更时清空 `last_refresh_ms`**（复用 30s 内补拉语义拉新地址，旧缓存正文保留渲染至补拉成功）；`refresh_interval_sec` 三态——缺省=不修改 / null=显式清空（关闭自动刷新，与 GUI「关闭」预设同语义）/ 数字=设置；local 条目传 null 同样按「提供了 interval 字段」拒绝 → isError（2026-11-20 前的静默忽略系缺陷，与 GUI「关闭」无效同源，一并治愈）；`{"id","applied":true}`；isError 可能已部分落盘（§4） |

> annotations 列缩写：RO=readOnlyHint=true，idem=idempotentHint=true，destructive=destructiveHint=true，openWorld=openWorldHint=true。全部工具均携带完整四项 hint，表中只标关键项（未标字段的取值以 tools/list 返回为准）。
>
> 不存在「已删除条目」状态（v0.5 移除回收站）：任何按 id 操作对不存在的条目统一
> isError「条目不存在」。误删兜底 = apply 前滚动备份 `hosts.bak` 与条目导出归档。

## 4. 错误约定

| 层 | 情形 | 表现 |
|---|---|---|
| JSON-RPC | body 非 JSON | error `-32700` |
| JSON-RPC | 请求结构非法 | error `-32600` |
| JSON-RPC | 未知方法 | error `-32601` |
| JSON-RPC | 必填参数缺失/类型不符（schema 级） | error `-32602` |
| JSON-RPC | 未知工具名（`tools/call` name 不存在） | error `-32602`（官方规范将 Unknown tools 归类为 Protocol Errors；工具未执行，不产生 isError 结果。2026-11-14 修订，原走 isError） |
| 工具业务 | entry 不存在、remote 只读拒绝、拉取失败、**hosts 写入失败（含未提权）** | HTTP 200 + `result.isError=true`，text 为原因 JSON（含 `"error"` 字段） |

原则：工具已执行但失败（业务问题）一律走 `isError`，让调用方 LLM 看到错误并自我纠正；JSON-RPC error 只留给协议层问题（请求结构非法、未知方法/工具、参数 schema 不符——这些工具根本没执行）。

**非原子性提示**：`add_entry`/`update_entry` 返回 isError 时条目可能已部分落盘（条目写入与 persist/apply 非原子——前者成功后者失败），调用方重试前应先 `list_entries`/`get_entry_content` 核对现状避免产生重复条目。

## 5. 安全

- 仅绑定 127.0.0.1；同机免鉴权，v1 不做 token（需要时再加 `Authorization` 校验）
- 服务随主进程（提权）运行：任何 agent 的 tools/call 都能改系统 hosts——这是本工具的用途本身；风险控制靠「仅 loopback + 单实例 + 每次写前备份」
- 官方规范 Security Considerations 要求 server 对工具调用做 rate limiting：本 server **有意豁免**并在此留痕（2026-11-14）——服务仅 loopback、调用方为同机可信 agent，限速只会损害刷新/切换的响应性；若将来开放鉴权或多用户，必须补限速

## 6. 接入与验证

ZCode（`~/.zcode/...` mcpServers 配置）：

```json
{"mcpServers": {"rust-switchhosts": {"type": "http", "url": "http://127.0.0.1:17877/mcp"}}}
```

curl 手工三连（无状态，无需握手即可用）：

```bash
curl -s http://127.0.0.1:17877/mcp -H 'Content-Type: application/json' \
  -d '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"curl","version":"0"}}}'
curl -s http://127.0.0.1:17877/mcp -H 'Content-Type: application/json' -d '{"jsonrpc":"2.0","id":2,"method":"tools/list"}'
curl -s http://127.0.0.1:17877/mcp -H 'Content-Type: application/json' -d '{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"list_entries","arguments":{}}}'
```

## 7. 单元测试清单（mcp.rs）

| 测试 | 场景 |
|---|---|
| t_initialize_echo | 协议版本回显；未给时缺省；serverInfo.title 与 instructions 存在且内容引导先 list_entries |
| t_tools_list_schema | 11 个工具齐全（无 restore_entry）；SEP-986 命名字符集；每工具 title/annotations 四项 hint/描述长度；只读、destructive、openWorld 的 hint 值逐一断言；**idempotentHint 逐值断言**（delete_entry=false、add_entry=false、update_entry=true、其余写工具=true）；无参工具（list_entries/get_system_hosts/apply_hosts）schema 为官方推荐形式且**不含已移除参数**；带参工具属性全带 description；update_entry interval 的 ["integer","null"]+minimum:60+maximum:31536000 与三态 description（「无 null 通道」旧声明不残留）/ add_entry interval 的 integer+minimum:60+maximum:31536000；initialize instructions **不含 trashcan/restore_entry 字样** |
| t_call_dispatch_and_apply_chain | 每个工具走通分发；真实文件 store（testutil 重定向），验证 MCP 返回值与 hosts 文件内容对应、备份与幂等 |
| t_refresh_remote_via_local_http | 本地 axum 内容服务器 → 刷新 → 自动 apply 全链路（无 id 与带 id 两种参数） |
| t_call_error_paths | entry 不存在 / remote 只读拒绝 → isError；参数缺失、参数类型错误、未知工具名 → -32602；refresh 单条目失败 → isError + failed 详情 |
| t_refresh_all_mixed_results | 一好一坏 remote → refreshed/failed 并存、isError=true，好条目内容仍落盘 |
| t_content_preview_truncation | content_preview 截断到 200 字符 |
| t_delete_hard_delete | 物理删除全链：删除 → hosts 区块移除 → list 不再出现 → 重复删除 isError「条目不存在」→ delete_entry 无 permanent 参数（schema 断言） |
| t_update_entry_partial | update_entry 部分更新：只传 title（local 条目也生效）；url/interval（remote）；local 传 url → isError；不传字段不变化 |
| t_update_entry_interval_null_clears | interval 三态端到端：数字 → 设置；缺省 → 不动；null → 清空（手写解包通道）；local + null → isError（2026-11-20 ue-feedback-chain） |
| t_resolve_hostnames | localhost 解析（尊重 hosts）、无效域名 error（isError=false）、去重 |
| t_resolve_hostnames_empty_is_32602 | 空 hostnames 数组（违反 minItems:1）→ -32602 JSON-RPC error，非 isError（审计 I-2 修复） |
| t_resolve_hostnames_schema_limits | >50 截断到 50（服务端兜底） |
| t_toggle_off_chain | enabled=false → 映射从 hosts 消失、空体区块保留标记 |
| t_apply_failure_feedback | hosts 文件缺失 → MCP isError 且带 error 字段（AGENTS §4.4 端到端） |
| t_health | GET /health schema 与取值 |
| t_supervisor_restart | settings 驱动的启停与端口热重启（真实监听） |
| t_notification_202 | notifications → 202 空 body |
| t_parse_error | 非 JSON → -32700；非对象/缺 method → -32600；未知方法 → -32601；ping |
| t_get_405_delete_405 | GET/DELETE /mcp → 405 |
| t_conflict_mcp_overwrite | 区块外部修改冲突：apply_hosts/set_entry_enabled 照常生效 + `external_block_overwritten: true`、外部注入行被覆写、不置 pending_conflict（r5b-plan §2.5） |
