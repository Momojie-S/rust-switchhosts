# 系统 hosts 合并规范（安全核心）

> 本文是 `src/hosts.rs`（纯函数）与 `src/apply.rs`（IO 层）的唯一实现依据。实现与本文冲突时，先改文档或改代码，两者一致才算完成。硬性约束见 [AGENTS.md](../AGENTS.md) §4。

## 1. 标记定义

自有区块标记（本工具管辖）：

```
# --- RUST_SWITCHHOSTS_CONTENT_START ---
# --- RUST_SWITCHHOSTS_CONTENT_END ---
```

遗留标记（旧 SwitchHosts 4.2.0 写入，识别用于剥离）：

```
# --- SWITCHHOSTS_CONTENT_START ---
# --- SWITCHHOSTS_CONTENT_END ---
```

标记按**整行**匹配（允许行首行尾空白），大小写敏感，且必须与上述字符串完全一致。

## 2. 输出区块格式

```
# --- RUST_SWITCHHOSTS_CONTENT_START ---
# [github] begin (remote: https://raw.hellogithub.com/hosts)
# GitHub520 Host Start
140.82.113.25 alive.github.com
...
# GitHub520 Host End
# [github] end
# [dev] begin (local)
127.0.0.1 example.local
# [dev] end
# --- RUST_SWITCHHOSTS_CONTENT_END ---
```

规则：

- 仅渲染 `on=true` 的条目，按条目列表顺序
- 每个条目用 `# [<title>] begin (<origin>)` / `# [<title>] end` 包裹；origin 为 `(local)` 或 `(remote: <url>)`
- 条目正文**原样嵌入，不解析、不改写**（GitHub520 自带的注释块逐字保留）。**唯一例外（2026-11-14 红队评审新增）**：与四类区块标记整行匹配的行（允许首尾空白）**不得嵌入**——remote 内容可被注入标记行，嵌入后再合并会复刻「旧版覆盖丢失 Tailscale 段」事故（遗留剥离在区块内命中 START 且无 END → 截断区块外内容）。render 侧剔除 + merge 侧对 rendered_block 复检（纵深防御）。**条目包裹行单行化（2026-11-20 新增）**：条目标题与来源 tag（remote 时内嵌 url）中的空白序列在嵌入 begin/end 包裹行时收敛为单空格——title/url 自由文本可含换行注入生效映射行，与正文标记行剔除同属区块投影完整性防御
- 所有条目都 off 时区块仍然输出（空体），保持标记存在以便下次定位替换
- 本工具不清理条目正文内的重复行/冲突映射——那是用户或远端数据的责任

## 3. 合并算法（`merge_hosts(original: &str, rendered_block: &str) -> MergeResult`）

纯函数，无 IO。步骤：

1. **换行风格**：`original` 含任意 `\r\n` 则输出统一 CRLF，否则 LF（简单规则，全文件统一，不做逐行主风格统计）
2. **落位自有区块**（**先于遗留剥离**——2026-11-14 红队评审调整顺序：整块替换会连带清掉历史版本可能注入到区块内的标记行，使后续遗留剥离不会误伤区块外内容）：
   - 已有成对的 `RUST_SWITCHHOSTS_CONTENT_START/END` → 整块替换为 `rendered_block`
   - 有 START 无 END → 删 START 到文件尾，再接 `rendered_block`（同遗留策略）
   - 残余的自有区块（旧版本可能写过多个）整块删除、内容不保留
   - 完全无标记 → 在文件末尾追加（与既有内容之间保证一个空行；原文件不以换行结尾时先补换行）
3. **剥离遗留区块**（**反复剥离直至无残留**）：找到 `# --- SWITCHHOSTS_CONTENT_START ---` 首次出现的整行：
   - 若其后存在 `# --- SWITCHHOSTS_CONTENT_END ---` → 删除 [START, END] 闭区间各行
   - 若不存在 END → **删除 START 行到文件尾**（用户机器 2026-11-14 的现状正是这种）
   - 遗留区块内容**无需保留**：对应条目已迁移进本项目数据（remote 缓存/本地正文），渲染时会重新输出
4. **重复/嵌套 START 的防御与消毒**：自有区块取第一处 START 及其后第一处 END 作为**整块替换目标**；`rendered_block` 中与四类标记整行匹配的行一律剔除（消毒，见 §2）；孤儿标记行（无 START 的散落 END 等）顺带清理。全程不得 panic
5. **区块外保真**：除上述被删除的区间外，其余内容（含 Tailscale 式段落、手动条目、默认注释）**逐字节保留**，禁止任何「顺手修复」
6. 返回 `MergeResult { content, legacy_stripped: bool, had_managed_block: bool }` 供状态栏展示

**幂等性**：对已合并文件按相同条目再次合并，输出必须不变。

## 4. 渲染（`render_block(entries_on: &[(title, origin, content)]) -> String`）

纯函数，产出 §2 格式区块文本。与 merge 解耦，便于单测。

## 5. 写盘流程（`apply.rs`，唯一允许写系统 hosts 的路径）

1. 读系统 hosts（`C:\Windows\System32\drivers\etc\hosts`），严格 UTF-8 解码
2. **冲突检测**（r5b-plan §2.2/§5.3，2026-11-16 R5b 新增）：磁盘自有区块 ≠ 上次
   成功写入的区块快照 = 外部修改，按策略 Ask/Overwrite 分道（见 §5.3）
3. `render_block` + `merge_hosts`
4. **备份**（写盘前必做）：
   - 滚动备份 `%APPDATA%\rust-switchhosts\hosts.bak`（每次写前覆盖）
   - 首次写额外固定 `%APPDATA%\rust-switchhosts\hosts.bak-first`（存在则不再覆盖）
5. **原子写**：临时文件写在 hosts **同目录**（`drivers\etc\` 下——同卷才能 rename），文件名带随机后缀（`hosts.rust-switchhosts-<uuid>.tmp`，防并发残留误用）→ `fs::rename` **直接替换**目标（Windows 语义为 MoveFileExW REPLACE_EXISTING，不存在「系统短暂无 hosts」窗口）。**进程内并发**由调用方（state 层）的写管线锁串行化——单实例 mutex 只防跨进程，进程内的 apply/persist 并发必须由 `App` 持有的互斥锁保证（2026-11-14 评审修正：原「单实例保证无并发写」论证不覆盖进程内）。
6. **flushdns**：`ipconfig /flushdns`（仅当 `settings.flush_dns_after_apply`；以 CREATE_NO_WINDOW 后台执行，避免 GUI 进程闪控制台窗口；失败记录日志不阻断）
7. **快照更新**：仅实际写盘成功后，把本次落盘内容的自有区块提取文本原子写入
   `hosts.last`；冲突跳写与一切失败路径不动快照
8. 返回 `ApplyReport { ok, bytes_written, backup_path, legacy_stripped, invalid_lines, error, external_overwritten }`；**失败必须显式上抛**（UI 状态栏 + MCP isError），禁止静默

### 5.1 可疑行统计 `invalid_lines`（feature-pack-v0.2.md §2.8）

- **定义**：合并后落盘全文中，不符合「`<IPv4|IPv6> + 1..n 个主机名`」格式的非注释、非空行数；行尾 `#` 注释剥离后校验（`1.2.3.4 host # 说明` 是合法行），整行只有注释不计
- **语义**：**纯提示性计数**——不改行为、不阻断写盘、不修改任何内容（宽容解析原则不变）；用于帮用户发现手误（如 `300.1.2.3`、缺主机名、非法字符）
- **透出点**：`ApplyReport.invalid_lines` → UI 状态栏「可疑行:N」+ MCP `apply_hosts` 返回 + /health `last_apply.invalid_lines`
- 实现：`hosts.rs::count_suspicious_lines` 纯函数（单测 t_count_suspicious_lines）

另：apply 成功后若 `settings.post_apply_cmd` 非空，以 `cmd /C` 后台执行（CREATE_NO_WINDOW，15s 超时），结果经 `ApplyStatus.post_cmd_error` 异步显式可见（不并入 ok、不阻断）；统计与后置命令均不改「唯一允许写系统 hosts 的路径 = apply.rs」边界。

编码：读入严格按 UTF-8 解码——**解码失败时 apply 显式失败**（错误上抛、不写盘、不备份：解码在读入步即失败，流程未达备份步骤，原文件原样不动），不做 lossy 兜底回写（lossy 会把非 UTF-8 字节永久替换为 U+FFFD，违反区块外逐字节保留）。hosts 文件实际以 ASCII 为主；写出 UTF-8 无 BOM。

### 5.2 跨条目重复主机名警告（r5b-plan §1，纯提示）
- **定义**：同一主机名（lowercase 精确匹配，不去尾点）出现在 ≥2 个**启用**条目；
  hosts 对同名先到先得，条目序在前者实际生效——告警只揭示「谁压谁」，不改行为、
  不阻断写盘、不清理内容（与 §5.1 可疑行同构，宽容解析原则不变）
- **边界**：条目内重复行不报（同源数据自身问题，留痕）；无效行跳过（可疑行统计
  已单独提示）；同一 IP 的重复也报（先到先得仍是谁压谁）；上限 50 组，超出计
  `truncated`
- **计算点**：`apply_now` 渲染前与 `render_block` 用同一份条目快照重算，结果存
  `AppState.dup_warnings`（运行时字段）。告警描述**本次 apply 投影的条目状态**，
  非 hosts 实况，落后 local 草稿 ≤800ms 防抖 + apply 耗时；不做独立失效机制
- **透出点**：UI 状态栏「重名:N」段（>0 才出现，悬停明细）+ 编辑区标题行下内联
  警示（参与条目视角，条目级 >3 组只列前 3）；**不进 MCP 与 /health**（调用方可经
  list_entries/get_entry_content 自查）
- 实现：`hosts.rs::find_duplicate_hostnames` 纯函数（单测 t_dup_*）；行解析走
  §5.1 同源的 `parse_host_line` 单点（与可疑行统计判据一致，防漂移）

### 5.3 区块外部修改冲突检测（r5b-plan §2，2026-11-16 R5b 新增）

- **真冲突定义**：磁盘上自有标记区块（`extract_managed_block` 提取，含标记行、
  换行归一为 `\n`）≠ 上次成功写入的区块快照。区块外变化不算（§3.5 天然保真）；
  `Some ≠ None` 判冲突（标记整块被删也是外部修改——否则 merge 会静默文末追加）。
  单实例 mutex 保证跨进程无本工具第二写者，故区块内任何与快照不符的差异都判
  为外部修改（逐字节比较，无 diff 库）
- **快照**：`%APPDATA%\rust-switchhosts\hosts.last`（落盘持久，tmp+rename 原子写）。
  读、写与写盘全在 io_gate 内收口于 apply 层——并发 apply 不会读到交叉态；
  快照缺失/损坏 → 本会话检测降级（日志留痕），写盘成功后重建。**真首跑（无快照
  文件）是唯一的盲写窗口**——已接受残余风险（无历史可比）；落盘持久化使「改
  hosts 后重启/自启后的首次 apply」照常检出冲突，不再有跨会话盲写
- **双端策略**：

  | 路径 | 策略 | 冲突时 |
  |---|---|---|
  | GUI 全部 apply（apply_now 默认） | Ask | 跳写 + `pending_conflict` 置位 + ok=false 显式反馈 → UI 模态三选（覆盖重写/导入为条目/暂不处理） |
  | MCP 全部写工具与 apply_hosts | Overwrite | 照常覆写（备份先行），响应 `external_block_overwritten: true` 显式回告 |
  | 托盘「退出」最终 flush | Ask（跳写） | persist 先行不丢数据；hosts 保持外部版，下次启动首启自动 apply 再检测浮出模态 |

- **冲突期操作语义 = 沿用各操作既有 apply 失败语义**（不新造回滚）：开关回滚
  （UE 审计 #23）；local 编辑内容保留内存+config 不回滚（回滚会与草稿永久分叉）；
  delete/add/update/import 变更保留 + 显式报错（冲突期删除的条目，其映射在
  hosts 外部版保留到冲突解决——模态常驻可见的已知发散态，非无提示发散）；
  remote 刷新 apply 段失败显式回传（手动刷新区分「已更新/未应用」、MCP 移入
  failed 列表）。**实际写盘成功 → 统一清 pending_conflict 与 dismissed**（单一
  收敛点，防模态按钮清早了被并发 Ask apply 重新置位）
- **「暂不处理」**：dismissed 标志——写盘继续跳过、模态不自动弹，状态栏
  「hosts 待处理 ⚠」常驻 +「处理冲突」钮重开；重启即清（下会话检测重跑重新浮出）
- 实现：`apply.rs::apply_system_hosts_checked(block, flush, policy) -> ApplyCheck`
  （唯一入口，策略参数直达；测试经局部 helper 走 Overwrite）。单测 t_extract_block /
  t_snapshot_roundtrip / t_conflict_* / t_dup_conflict_skip_recomputes（state.rs +
  apply.rs + mcp.rs::t_conflict_mcp_overwrite）

## 6. 单元测试清单（hosts.rs，必须全绿）

| 测试 | 场景 |
|---|---|
| t_normal_replace | 成对自有区块整体替换 |
| t_legacy_no_end | 遗留 START 无 END → 剥到 EOF，区块外内容保真（**用户机器现状**，用真实样本做 fixture） |
| t_legacy_paired | 遗留成对区块删除后正确落位新区块 |
| t_outside_preserved | Tailscale 式段落逐字保留 |
| t_append_when_no_marker | 无任何标记 → 文件尾追加 |
| t_eol_preserve | CRLF 进 CRLF 出；LF 进 LF 出 |
| t_order_and_off | 多条目按序渲染；off 条目不出现 |
| t_empty_block | 全 off → 空体区块仍带标记 |
| t_idempotent | 重复合并输出不变 |
| t_multi_start | 多处 START 取第一处，不 panic |
| t_render_format | begin/end 注释格式与 origin 标签正确 |

另加一个**真实样本回归**：以 2026-11-14 侦察到的实际 hosts 文件（71 行、legacy START 无 END、GitHub520 块）为 fixture，验证合并后区块外部分与原文件前 22 行逐字一致。

**2026-11-14 红队评审补充用例**（正文标记注入防御）：

| 测试 | 场景 |
|---|---|
| t_render_strips_markers | 条目正文含四类标记行 → render 输出不含该行，其余正文逐字保留 |
| t_merge_rejects_marker_in_block | 构造含标记行的 rendered_block（绕过 render 直调 merge）→ merge 消毒后落盘内容无标记行 |
| t_legacy_inside_managed | 历史文件的自有区块内含遗留 START（旧版注入残留）→ 先整块替换再剥遗留，区块外内容不受影响 |
| t_orphan_end_only | 文件只有孤儿 END（无 START）→ 清理后追加新区块 |
| t_mixed_eol | 混合换行（含孤立 \r）→ 含 \r\n 即整体 CRLF，区块外内容逐行保真 |
| t_legacy_no_end_before_managed | legacy START（无 END）在自有区块之前 → 剥到 EOF 追加新区块 |
| t_count_suspicious_lines | 可疑行统计：合法行（v4/v6/多主机名/tab/行尾 # 注释/注释行/空行）=0；非法 IP/缺主机名/缺 IP/非法字符各计 1；混合计数 |
| t_parse_host_line | 行解析单点：v4/v6/多主机名/tab/行尾注释/空白容忍合法；注释行/空行/非法 IP/缺主机名/非法字符 → None（可疑行统计与判重共用判据，r5b-plan §0.1） |
| t_dup_none | 无重复/空输入 → 空报告 |
| t_dup_two_entries | 两启用条目同名 → 1 组，参与者按条目序、首个为生效者 |
| t_dup_case_insensitive | 大小写判重、hostname 归一小写 |
| t_dup_comments_and_invalid | 注释行/行尾注释保留合法部分；非法 IP/非法字符行剔除 |
| t_dup_within_entry_ignored | 条目内重复不报、参与者取首个映射 IP |
| t_dup_same_ip_still_reported | 同 IP 跨条目重复也报 |
| t_dup_truncate_cap | 61 组 → groups=50、truncated=11，按 hostname 字典序取前 50 |
| t_dup_scale_smoke | 5000 行 ×2 条目规模冒烟（防 O(n²)） |

另（state.rs）：t_dup_state_lifecycle（apply 后告警有值/关一方后消失）。

**2026-11-16 R5b 补充用例**（冲突检测，hosts.rs/apply.rs/state.rs/mcp.rs）：

| 测试 | 场景 |
|---|---|
| t_extract_block | 成对提取含标记全文；换行归一；无标记/空文件 → None；单 START → 至 EOF |
| t_snapshot_roundtrip | 首跑建快照文件；同内容再 apply（Ask）无冲突幂等；快照=区块文本 |
| t_conflict_read_failure | 磁盘读失败且快照存在 → 走失败路径不产生 Conflict、快照不动 |
| t_conflict_ask_skips_write | 区块内手改 → Ask 跳写、置位、磁盘保持手改版、flip 回滚不回归 |
| t_conflict_overwrite_writes | 同场景 Overwrite 覆写成功、备份含手改版、pending 清除、快照更新 |
| t_conflict_outside_free | 只改区块外 → 不判冲突、外部改动逐字保留 |
| t_conflict_markers_deleted | 标记整块被删（None vs Some）→ 判冲突 |
| t_conflict_dismiss_then_clear_on_success | dismissed 不被冲突路径清掉；覆盖成功一并清除 |
| t_conflict_import_resolves | 导入分支：新条目剥标记、on=true、区块重写、pending 清除 |
| t_conflict_quit_ask_skips_write | 退出 flush 冲突跳写、config 已 persist、hosts 保持外部版 |
| t_dup_conflict_skip_recomputes | 冲突跳写期间 dup_warnings 仍随条目更新 |
| t_conflict_mcp_overwrite（mcp.rs） | apply_hosts/set_entry_enabled 冲突照常生效 + external_block_overwritten、不置 pending |

**2026-11-20 补充用例**（条目包裹行单行化——title/url 换行注入防御，代码质量加固批）：

| 测试 | 场景 |
|---|---|
| t_render_block_newline_injection_single_lined | title/url 含换行注入映射行（\n1.2.3.4 evil.com\n）→ 输出区块内不存在独立注入行（空白收敛单空格）；其余字符保真 |
