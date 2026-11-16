# R5b 特性批设计（2026-11-16，经双路设计评审修订）

> 本文是 R5b 批四项特性的唯一设计依据，自包含。实现与本文冲突时，先改文档或改代码，
> 两者一致才算完成（AGENTS.md §1）。硬性约束见 AGENTS.md §4；hosts 写入规范见
> [hosts-merge.md](hosts-merge.md)；MCP 规范见 [mcp-api.md](mcp-api.md)。
> 修订记录：2026-11-16 双路设计评审（可行性评审 + 硬约束红队评审）意见已全部采纳，
> 决议逐条落在正文并汇总于 §8。
>
> 四项来源：R5a UE 走查收尾时用户确认的遗留清单。排序依据：③ 与 ④ 同在写管线
> （state.rs `apply_now` 汇聚点），先以低风险的 ③ 搭出「apply 前检测」地基，
> ④ 复用之；② 机械抽取；① 最小收尾。

## 0. 批内范围与排序

| # | 特性 | 核心落点 | 阻断性 |
|---|---|---|---|
| ③ | 跨条目重复主机名警告 | hosts.rs 纯函数 + state/apply 管线 + UI | 纯提示，不阻断 |
| ④ | 系统 hosts 区块外部修改冲突检测 | apply.rs + state.rs + GUI 模态 + MCP 策略 | 冲突未决期间跳过写盘 |
| ② | 「验证解析」按钮 | resolve.rs 抽取（自 mcp.rs）+ hosts.rs 解析 + UI | 只读操作 |
| ① | 首启导入反馈 | store.rs 枚举 + main/state 线穿 + UI InfoBar | 纯提示 |

提交切分：每特性一个独立 commit（小步），审计修复与 ui-style.md 留痕各一个。

### 0.1 行解析判据单点（③②共用，防判据漂移）

hosts.rs 抽出**单一行解析助手**：

```rust
/// 解析一行 hosts 映射：剥行尾 # 注释 → 空白切分 → 首词须合法 IP（v4/v6），
/// 其余词须全为合法主机名（ASCII [A-Za-z0-9._-]）。注释行/空行/非法行 → None。
/// count_suspicious_lines / find_duplicate_hostnames / parse_mappings 三处全走它，
/// is_valid_hosts_entry 并入其实现；既有 t_count_suspicious_lines 全绿防漂移。
pub fn parse_host_line(line: &str) -> Option<(std::net::IpAddr, Vec<String>)>
```

「无效行跳过」的定义自此三处严格一致（`1.2.3.4 bad$host` 在可疑行统计与重复
检测里同为病行，不再有两套判据）。

## 1. 特性 ③：跨条目重复主机名警告

### 1.1 问题

hosts 文件对同一主机名取**先到先得**（文件内首个映射生效）。两个启用条目含同一
主机名时，实际生效的是条目顺序靠前的那条——现状对此完全不可见，用户切换条目后
「为什么不生效」无从排查。原则不变：合并侧不清理重复（hosts-merge.md §2「用户或
远端数据的责任」），本特性只做**提示**（与可疑行统计同构：纯提示、不改行为、
不阻断、不修改内容，feature-pack-v0.2.md §2.8 先例）。

### 1.2 检测定义（纯函数 `hosts::find_duplicate_hostnames`）

- 输入：启用条目的投影 `&[DupEntry<'_>] { id, title, content }`（调用方过滤 on=true；
  关闭条目不参与——不进区块就不参与解析）
- 行解析：走 §0.1 `parse_host_line`；无效行跳过（可疑行统计已单独提示，一条病行
  不产生重复告警）
- 归一化：主机名按 **lowercase 精确匹配**。不去尾点（`foo.com.` 与 `foo.com` 在
  Windows hosts 是不同名字），不做其他归一——第一版从严判定，宁可漏报不误报
- **只报跨条目重复**：同一主机名出现在 ≥2 个启用条目。条目内重复行明确不报
  （留痕：条目内重复通常源于同一数据源自身，跨条目才是用户操作易踩的坑；
  hosts 解析同为先到先得，条目内语义与跨条目一致，单做一个内重复告警收益低）
- 输出：

```rust
pub struct DuplicateReport {
    /// 按主机名字典序（case-insensitive）排序；上限 50 组
    pub groups: Vec<DuplicateGroup>,
    /// 超出上限未列出的组数（UI 显示「+N」）
    pub truncated: usize,
}
pub struct DuplicateGroup {
    pub hostname: String,          // 归一化（小写）形态
    /// 参与条目，**按条目列表顺序**——顺序即写入区块顺序，首个为实际生效者
    pub participants: Vec<DupParticipant>,
}
pub struct DupParticipant { pub entry_id: String, pub title: String, pub ip: String }
```

- 每参与者取该条目内该主机名**首个**映射的 IP（条目内多行同主机名时）
- 同一 IP 的重复也算（两个条目写了相同映射仍是「谁先谁后」的隐患，且提示成本低）
- 上限 50 组防病态远端订阅刷屏；实现用 HashMap 聚合（5000 行 remote 正文
  冒烟测试护栏，防 O(n²) 实现）

### 1.3 计算点与存储

- **计算点 = `apply_now` 渲染前**：与 `rendered_block` 用**同一份 entries 快照**
  （读锁一次、投影一次，渲染与判重同源——并发变更下不会出现「告警描述的内容」
  与「落盘内容」不一致）。结果存 **`AppState.dup_warnings: DuplicateReport`**
  （运行时字段，不入盘，默认空报告），在 spawn_blocking 之前同步写入
- **语义定性（防过度设计）**：告警描述的是**本次 apply 投影的条目状态**，不是
  hosts 实况，也不追求实时——落后于 local 草稿输入 ≤800ms 防抖 + apply 耗时。
  首帧读到默认空报告属预期（首帧后 `startup_apply_if_needed` 的 apply 即补上，
  闪空一至两帧可接受）。**不做**独立失效机制、不做草稿实时判重
- 冲突跳写（§2）期间 apply_now 照常重算 dup_warnings（它描述条目而非 hosts 写盘
  结果，条目变了告警就该跟上）
- 退出路径 `flush_and_apply_sync` **不**重算（进程即退，无人消费）
- MCP 不新增暴露面（`ApplyReport` 的 **MCP JSON 映射**不加字段；重复是渲染输入侧
  的属性，MCP 调用方已可经 list_entries/get_entry_content 自查）。/health 不加

### 1.4 UI（非阻断，两处）

1. 状态栏：`groups.len() + truncated > 0` 时显示 `· 重名:N`（N=组数；截断时
   `N+M`），色 warning，hover tooltip 列明细：`hostname — 生效:「A」(ip)；被压:「B」(ip)`，
   与「可疑行」同款交互（>0 才出现、悬停解释）
2. 编辑区标题行下内联警示（选中条目参与任一重复组时）：一行 warning 色文案，
   列出该条目涉及的重复主机名与对方条目名，及「列表顺序在前者生效」说明；本条目
   为生效方时注明「本条目生效」，被压时注明「被「X」压制」。**条目级展示上限**：
   该条目参与的组 >3 时只列前 3 个主机名 +「等 N 组」（防长订阅顶爆版式），完整
   明细走状态栏 tooltip

### 1.5 单测（hosts.rs + state.rs）

| 测试 | 场景 |
|---|---|
| t_dup_none | 无重复 → 空 groups |
| t_dup_two_entries | 两启用条目同名不同 IP → 1 组，参与者按条目序，首个即生效者 |
| t_dup_case_insensitive | `Foo.com` vs `foo.com` 判重，hostname 输出小写 |
| t_dup_comments_and_invalid | 注释行/行尾注释/非法 IP 行/非法主机名字符行剔除，不参与判重 |
| t_dup_within_entry_ignored | 单条目内同主机名两行 → 不报；取首行 IP 为参与者值 |
| t_dup_same_ip_still_reported | 同 IP 跨条目重复也报 |
| t_dup_truncate_cap | 60 组 → groups=50、truncated=10 |
| t_dup_scale_smoke | 5000 行合成正文 ×2 条目 → 正确聚合、无 panic（规模护栏） |
| t_dup_state_lifecycle | apply_now 后 dup_warnings 有值；关掉一方条目再 apply → 组消失 |
| t_dup_conflict_skip_recomputes | 冲突跳写期间条目变更 → dup_warnings 仍随条目更新 |

## 2. 特性 ④：系统 hosts 区块外部修改冲突检测

### 2.1 问题与真冲突定义

merge 算法天然保真**区块外**内容（hosts-merge.md §3.5），区块外被外部程序（如
Tailscale）改写不构成冲突。真冲突只有一种：

> **磁盘上自有标记区块区域的内容 ≠ 本进程上次成功写入的区块内容**——说明有
> 本工具（GUI/MCP 同进程同实例，io_gate 串行）以外的写入者动过我们的区块
> （手工编辑、其他工具、还原备份、删除标记等）。此时按现状 apply 会**静默覆盖**
> 用户的手工修改。

单实例 mutex 保证跨进程无本工具第二写者；区块内任何与我们上次写入不符的差异
都判为外部修改（快照存什么就逐字节比什么，无需 diff 库）。

### 2.2 快照（落盘持久，检测与更新全收口在 apply 层）

- **快照内容 = `extract_managed_block` 提取的区块文本**（含标记行；非全文——
  等价信息、体积小），落盘为 **`%APPDATA%\rust-switchhosts\hosts.last`**
  （原子写 tmp+rename，随每次成功写盘更新；读失败/缺失/损坏 → 当作 None 并
  日志留痕，检测降级、本会话首跑重建）。**落盘持久化解决跨会话盲写**：
  改 hosts 后重启/自启后的首次 apply 照样能检出冲突（评审指出内存快照方案在该
  最常见场景静默覆写，已否决）
- **检测与更新收口在 apply.rs**（签名如下）：`apply_inner` 读盘成功后在 gate 内
  读快照文件 → 提取磁盘区块 → 比较 → 冲突则按策略分道；写盘成功后更新快照文件。
  快照读写天然被 io_gate 串行化（apply 全部经 gate），并发双 apply 不会读到
  交叉态（防「自己人打自己人」假冲突的结构性保证）
- **比较语义**：`extract(disk) != snapshot` 即冲突，含 `Some ≠ None`（磁盘标记
  整块被删也是外部修改——否则 merge 会静默文末追加，恰是要防的事）。
  snapshot=None（真首跑，无快照文件）→ 不判冲突、写盘后建快照；这是唯一的
  盲写窗口（无历史可比，记录为已接受残余风险）

```rust
pub enum ConflictPolicy { Ask, Overwrite }
pub enum ApplyCheck {
    Applied(ApplyReport),          // 含冲突策略为 Overwrite 时的覆写结果
    Conflict { disk_block: String, expected_block: Option<String> },
}
pub fn apply_system_hosts_checked(rendered_block: &str, flush_dns: bool, policy: ConflictPolicy) -> ApplyCheck
```

  `ApplyReport` 新增两个**内部字段**（MCP JSON 映射不输出 merged_content）：
  - `merged_content: String`——写盘成功后的合并全文（快照提取自它）
  - `external_overwritten: bool`——本次写入前检出冲突且策略为 Overwrite
    （MCP 响应 `external_block_overwritten` 字段的数据来源；GUI 可用于提示文案）
  兼容：现 `apply_system_hosts(block, flush)` 保留为薄包装（= checked + Overwrite），
  退出路径与 apply.rs 既有测试迁移到 checked 变体
- Conflict 分支**不备份、不写盘**（外部内容原样留在磁盘）；Overwrite 分支备份照做
  （外部内容进 hosts.bak）后写盘。磁盘区块经新纯函数
  `hosts::extract_managed_block(content) -> Option<String>` 提取（成对标记取
  [START..=END] 含标记行全文；无标记 → None；有 START 无 END → START 到 EOF；
  空文件 → None）

### 2.3 双端策略与冲突期操作语义（核心决策）

| 路径 | 策略 | 冲突时行为 |
|---|---|---|
| GUI 全部 apply（apply_now 默认、托盘、自动生效、刷新循环） | **Ask** | 跳过写盘 → `AppState.pending_conflict` 置位（dismissed 时只跳写不置位）→ apply 返回 ok=false、error=「系统 hosts 区块存在外部修改，待确认处理」→ UI 模态（未 dismissed 时） |
| MCP 全部写工具与 apply_hosts | **Overwrite** | 照常覆写（备份照做），`external_overwritten=true` → MCP 响应 text 加 `external_block_overwritten: true` 与一句说明 |
| 托盘「退出」最终 flush（`flush_and_apply_sync`） | **Ask（跳写）** | 编辑稿已先 persist（该函数先 persist 后 apply，**跳写不丢任何数据**——评审纠正原「丢稿」误述）；hosts 保持外部版，下次启动首启自动 apply 再次检测并以模态浮出。比静默覆写更符合特性目标，且不更新快照（下次会话仍可检出） |

理由：MCP 调用方无法应答模态，阻塞等于坏掉；覆写有 hosts.bak 兜底且响应文本
显式回告（满足 AGENTS.md §4.4 不静默）。GUI 路径跳写产生的 ok=false 走既有失败
反馈（状态栏「apply ✗」+ 行尾错误详情），模态就在眼前。

**冲突期各操作语义 = 完全沿用各操作既有的 apply 失败语义（不新造回滚机制）**——
冲突跳写就是一种 apply 失败，双轨语义就此归一（评审 B4 采纳）：

- **开关（toggle/flip）**：内存回滚 + 重 persist（既有语义，UE 审计 #23：
  杜绝「UI 开关亮着 hosts 却没写」的脱节）
- **local 编辑**：内容保留内存 + config（**不回滚**——回滚会与 UI 草稿永久分叉，
  之后每次 flush 都失败；评审 B 采纳），徽章 ✗ + 状态栏错误（既有反馈）；冲突
  「覆盖重写」后渲染当前 entries 自然收敛
- **delete / add / update / import**：变更保留（既有语义，现状 apply 失败即如此），
  显式报错。**已知发散态，显式留痕**：冲突期删除的条目，其映射在 hosts 外部版里
  仍然存在，直到冲突解决——模态与状态栏「待处理」段常驻可见，非无提示发散
- **remote 刷新**：拉取结果与 last_refresh_ms 保留（既有），apply 跳写不再被吞：
  `refresh_entry_and_apply` 捕获 apply 结果，手动刷新的完成反馈显式区分
  「缓存已更新」与「缓存已更新；系统 hosts 未应用（原因）」（warning），后台
  定时循环仅日志留痕
- 模态解决（覆盖重写/导入）后，所有保留的变更经一次 Overwrite apply 自然收敛

### 2.4 GUI 模态（三选）与冲突生命周期

- `AppState.pending_conflict: Option<ConflictInfo>`，
  `ConflictInfo { disk_block: String, expected_block: Option<String>, at_ms: i64 }`；
  `AppState.conflict_dismissed: bool`（均运行时字段，重启即清——下次会话检测
  重跑、重新浮出，属预期）
- `egui::Modal`（§8.5 既有形态，双夹宽度）。内容：
  - 标题「系统 hosts 区块被外部修改」+ 说明段：写明谁检测到什么（本工具上次写入
    的区块与磁盘当前不一致）、完整内容亦可在「系统 hosts」视图查看、选择覆盖时
    原内容存入 hosts.bak
  - 磁盘区块**只读预览**（ScrollArea，最高 ~200px，`draw_hosts_code_view` 复用）
  - 三按钮：
    1. **覆盖重写**（accent 主按钮）：触发 `apply_now`（Overwrite 策略）。
       **不做「先清 pending_conflict」**——清置收敛规则唯一化：
       **任何策略的实际写盘成功 → apply 层返回成功报告后由 state 层统一清
       `pending_conflict` 与 `conflict_dismissed`**（单一收敛点；防评审 G2 的
       置位竞态：清早了、窗口期内另一 Ask apply 会拿旧快照再置位）
    2. **导入为条目**：磁盘区块内容**逐字**（剥标记行；保留 `# [x] begin/end` 等
       注释行——保真原则）作为新 local 条目（on=true、标题「导入自系统 hosts
       <YYYY-MM-DD HH:MM:SS>」）→ `import_entries`（persist + 单次 Overwrite
       apply）→ 成功经 pending_select 自动选中新条目；清 pending_conflict 同走
       上述收敛规则
    3. **暂不处理**：`conflict_dismissed = true` 关模态；写盘继续跳过、hosts 保持
       外部版；状态栏常驻 warning 段「hosts 待处理 ⚠」+「处理」按钮重开模态
       （重置 dismissed）
  - **模态内错误槽**（沿用 EditDialog/DeleteConfirm 既有 `in_flight + error`
    模式）：覆盖/导入的异步 apply 失败（磁盘读失败、非 UTF-8、rename 失败）→
    红字留模态、pending_conflict 不清、按钮恢复可点
  - **Esc / 点击模态外部 = 暂不处理**（映射到 dismissed，防每帧重弹）
- **状态栏联动**：冲突未决（含 dismissed）期间，「重新应用」按钮（R5a UE #2）
  不再盲目重试（只会再吃一次跳写失败），改为**重开冲突模态**；「hosts 待处理 ⚠」
  段与「apply ✗」段并存时信息不冲突（前者指因、后者指果）

### 2.5 单测（hosts.rs + state.rs/apply.rs + mcp.rs）

| 测试 | 场景 |
|---|---|
| t_extract_block | 成对提取含标记全文；无标记 → None；单 START → 至 EOF；空文件 → None |
| t_snapshot_roundtrip | 首跑（无快照文件）→ 正常写 + 快照文件建立；同内容再 apply → 无冲突、幂等（文件快照读回比对） |
| t_conflict_clean_reapply | 成功写后无外部改动再 apply → 不判冲突（gate 内读快照的顺序回归） |
| t_conflict_outside_free | 只改区块外内容 → 不判冲突，外部改动逐字保留 |
| t_conflict_ask_skips_write | 区块内手改一行 → Ask：不写盘、pending_conflict 置位、磁盘保持手改版、快照文件不动、返回 ok=false 带说明 |
| t_conflict_overwrite_writes | 同场景 Overwrite：区块恢复、备份文件内容含手改版（兜底可回）、快照文件更新 |
| t_conflict_markers_deleted | 磁盘标记整块被删（extract=None vs snapshot=Some）→ 判冲突 |
| t_conflict_read_failure | 磁盘读失败/非 UTF-8 且快照存在 → ok=false、快照不动、不置 pending_conflict（沿用既有失败路径） |
| t_conflict_dismiss_stays | 暂不处理后：再 apply 跳写、不重复置位模态、快照不动 |
| t_conflict_clear_on_success | 覆盖重写成功 → pending_conflict 与 dismissed 一并清除（单一收敛规则） |
| t_conflict_import_resolves | 导入分支：新条目内容=磁盘区块剥标记、on=true、apply 后区块重写、pending 清除 |
| t_conflict_quit_ask | flush_and_apply_sync 冲突场景：跳写、config 已 persist、快照不动 |
| t_conflict_mcp_overwrite | MCP apply_hosts / set_entry_enabled 冲突场景照常生效且响应带 external_block_overwritten |
| t_toggle_rollback_unchanged | 冲突期 flip 失败回滚（既有语义在冲突场景不回归） |

## 3. 特性 ②：「验证解析」按钮

### 3.1 共享化：resolve.rs（自 mcp.rs 抽取）

- 新模块 `resolve.rs`：`pub async fn resolve_hostnames(hostnames: Vec<String>) ->
  Vec<ResolveOutcome>`；`ResolveOutcome { hostname: String, ips: Vec<String>,
  error: Option<String> }`。逻辑整体搬自 mcp.rs dispatch（去重保序、上限 50 截断、
  单项 5s 超时、spawn_blocking `to_socket_addrs`、join_all）
- **边界归属**：共享函数对空输入返回空 `Vec`（GUI 侧空映射不该走 RPC 错误语义）；
  「hostnames 至少提供 1 个」的 -32602 校验**留在 mcp 层**
- mcp.rs `resolve_hostnames` 工具改调共享函数，JSON 映射留在 mcp 层——
  **契约不变**（mcp-api.md §3.1 #7 schema 与返回形状零改动），既有 mcp 单测全保留
  （断言的是行为不是所在层，仍绿）
- hosts 解析辅助放 hosts.rs：`pub struct MappingEntry { hostname: String,
  expected: Vec<String> }`；`pub fn parse_mappings(content: &str) ->
  Vec<MappingEntry>`——走 §0.1 `parse_host_line`，小写归一、同条目内同主机名多行
  合并 expected、保持首现顺序

### 3.2 GUI

- 入口：**local 与 remote 编辑器标题行**加文字钮「验证解析」（MDL2 CheckMark
  E73E + 文案，filled_button 样式）。「系统 hosts」视图不提供（全文查看器，
  逐主机验证语义不成立，留痕）
- **验证对象**：local 条目取**草稿正文优先**（`drafts.get(id)`，无草稿用
  entry.content——用户刚改完未落盘也能验）；remote 取缓存正文
- 流程：点击 → `parse_mappings` 取当前正文 → 主机名 >50 截断并提示「共 N 个，
  仅验证前 50」→ `resolve::resolve_hostnames` → 结果面板
- 结果面板：标题行下内联卡片（默认展开、✕ 可收起、重验按钮复用入口）：
  每行 `hostname   期望 ip[,ip]   →  ✓ 命中 / ⚠ 解析为 x.x.x.x / ✗ 错误信息`
  - 判定纯函数 `verdict(mapping, outcome) -> Verdict`：`ips ∩ expected ≠ ∅` →
    Pass；outcome.error → Fail(原因)；否则 → Mismatch(实际 IP 列表)。**多 IP 期望**
    （round-robin 行）交集命中即 Pass
  - **面板按条目 id 键控，切换条目即丢弃**（不跨条目保留陈旧结果）
  - 运行中：按钮防重 + 行内 Spinner
  - 无映射行（空正文/全注释）→ 面板提示「正文没有可验证的映射行」
- remote 标题行 RTL 布局的 `TITLE_RESERVE` 预算须加「验证解析」按钮宽度
  （现 220px 按「图标 15 + 间距 + 行数 + 刷新时间」计，加文字钮后按实测调）
- 异步模式沿用 ui.rs 既有 spawn + Arc<Mutex> 回传（刷新按钮同款）

### 3.3 单测

| 测试 | 场景 |
|---|---|
| t_parse_mappings | 合法行提取；注释/空行/非法行剔除；大小写归一；多行合并 expected；保序 |
| t_resolve_shared | localhost 命中（尊重 hosts）、不存在域名 error 形态、去重、>50 截断、空输入返回空 Vec（搬自 mcp.rs 既有断言改挂新层） |
| t_verdict | 交集命中 Pass / 错误 Fail / 未命中 Mismatch 三分支 |
| （mcp.rs 既有） | resolve_hostnames 工具层测试不改全绿——证明抽取无契约回归 |

## 4. 特性 ①：首启导入反馈

### 4.1 问题

现状三条路径用户全不可见：导入成功（悄悄导入）、未发现旧数据（空白启动）、
导入失败（空配置 + 仅日志，用户旧条目「消失」且不知下次启动会重试）。

### 4.2 设计

- `store.rs` 新枚举（load_or_import 返回三元组第三位）：

```rust
pub enum StartupLoad {
    Loaded,                                      // config.json 已存在，正常加载
    Imported { entries: usize, remote_pending: usize }, // 首启导入成功
    NoLegacyEntries,                             // 无旧数据/旧数据为空 → 空白启动
    ImportFailed { reason: String },             // 导入失败：空配置启动
}
```

- 映射：config.json 存在 → `Loaded`（含回收站迁移——迁移是清理不是导入，不横幅，
  日志已有）；导入成功且 entries 非空 → `Imported`；导入成功但 0 条（含目录不存在、
  tree 里全是 folder）→ `NoLegacyEntries`（用户关心的是「旧条目拿到没有」，
  0 条与没有同语义）；导入失败 → `ImportFailed`
- 线穿：main.rs 构造 `App` 后 `app.write_state().startup_notice = Some(...)`；
  `AppState.startup_notice: Option<StartupLoad>`（运行时字段）。`App::new` 签名
  不动，既有测试零牵连；时序安全：写入发生在 `run_native` 之前（单线程
  happens-before），`UiApp::new` 在 AppCreator 回调才读状态
- UI：**Fluent InfoBar**（Win11 InfoBar 形态）显示于 CentralPanel 顶部（标题行下、
  条目内容上，系统 hosts 视图亦显示）：severity 图标 + 一句文案 + ✕ 关闭
  - Imported：info 色（accent）「已从旧版 SwitchHosts 导入 N 条条目」（remote_pending>0
    追加「，M 个 remote 条目正在拉取」）
  - NoLegacyEntries：info 色「未发现旧版 SwitchHosts 条目，已从空白配置开始」
  - ImportFailed：warning 色，**文案诚实（评审 F 采纳，不做重试假承诺）**：
    「导入旧版 SwitchHosts 数据失败：<原因>。本次以空配置启动，旧版数据未被改动；
    不做任何修改直接重启将重试导入」——重试仅在 config.json 仍未生成时成立
    （会话内一旦产生任何写操作即生成 config.json，下次启动走 Loaded 不再重试；
    已评估过 config 加 `import_pending` 标记的自动重试方案：重试需「合并导入到
    用户已编辑过的 config」，语义复杂易出错，判定为收益不抵复杂度，留痕不做）
  - **本次会话常驻直到手动 ✕**（失败提示不得静默溜走；不跨会话持久）

### 4.3 单测

| 测试 | 场景 |
|---|---|
| t_startup_loaded | config.json 存在 → Loaded |
| t_startup_imported | fixture tree + 正文 → Imported{entries, remote_pending} 计数正确 |
| t_startup_no_legacy | 目录不存在 → NoLegacyEntries；tree 全 folder → NoLegacyEntries |
| t_startup_failed | tree.json 非法 JSON → ImportFailed 且不落盘 config.json |

## 5. 文档同步清单（与代码同 commit）

| 文档 | 变更 |
|---|---|
| hosts-merge.md | +§5.2 重复主机名警告（定义与纯提示边界）；§5 写盘流程插入「冲突检测」步骤（快照文件、比较语义、双端策略表、冲突期操作语义表）；**明确「真首跑无快照 = 唯一盲写窗口」为已接受残余风险**；单测清单追加 ③④ 用例 |
| mcp-api.md | §3 注：写工具冲突时 Overwrite 语义 + `external_block_overwritten` 返回字段；相关写工具英文 description 补冲突副作用（§3.0 要求 description 写全）；§7 测试清单补冲突用例行；resolve_hostnames 实现移共享模块（契约不变留痕） |
| design.md | §3 决策表 +1 行（区块外部修改冲突策略）；§5 模块表 +resolve.rs 行、main.rs 行补「导入失败以 warning InfoBar 兑现明确反馈（不阻断启动）」；§10 交互总账补 InfoBar/冲突模态/验证解析/状态栏「重名:N」与「hosts 待处理 ⚠」段 |
| ui-style.md | §8 新增 §8.9：InfoBar、冲突模态、验证结果面板规格 + 状态栏新段（「重名:N」沿用可疑行同款、待处理段）+ §8.8 验收清单追加 |
| AGENTS.md | §2 目录树加 `resolve.rs` 行 |
| r5b-plan.md | 本文件；实现中偏离处回写 |

## 6. 实施顺序

1. ③：parse_host_line 单点重构（既有测试全绿）→ find_duplicate_hostnames+单测 →
   state.rs 计算点 → UI 两处 → 提交 A
2. ④：hosts.rs extract_block → apply.rs ApplyCheck + 快照文件 → state.rs 策略与
   字段 → GUI 模态与状态栏入口 → MCP 响应字段 → remote.rs 反馈治吞 → 提交 B
3. ②：resolve.rs 抽取（mcp.rs 改挂）→ hosts.rs parse_mappings → UI 按钮+面板 → 提交 C
4. ①：store.rs 枚举 → main/state 线穿 → UI InfoBar → 提交 D
5. 循环审计（代码子 agent + 实机截图）→ 修复 → ui-style.md §8.9 留痕 → 提交 E

每步 `cargo test` 全绿再进下一步（68 既有 + 本批新增）。

## 7. 实机验收清单（实现后逐项过）

1. ③：新建两条含同名主机的 local 条目 → 状态栏「重名:1」+ 两条编辑区警示 + hover
   明细正确标注生效方；删除其一 → 警示消失
2. ④-Ask：PowerShell（管理员）手改系统 hosts 区块内一行 → app 内切任一开关 →
   模态出现、hosts 仍是手改版、状态栏 apply ✗；「覆盖重写」→ 区块恢复、
   hosts.bak 内容=手改版
3. ④-导入：复现手改 → 「导入为条目」→ 新条目出现（内容=手改行）且自动选中、
   区块被本工具重写
4. ④-暂不处理：复现手改 → 「暂不处理」→ 状态栏「hosts 待处理 ⚠」常驻，期间
   开关操作被拒且提示明确；「处理」重开模态；重启后模态重新浮出（检测重跑）
5. ②：选中 GitHub520（remote 缓存）点「验证解析」→ 逐行 ✓/⚠/✗ 合理；local
   条目同验；无映射条目提示空态
6. ①：备份 config.json → 移走 → 启动 → InfoBar「已从旧版导入 N 条」；退出、
   恢复原 config.json（删掉新生的）
7. 收尾：测试条目全删、hosts 区块恢复原样、快照与 fixture 清理

风险与回退：全程 hosts 有滚动备份；实机操作仅经 app 自身管线与手工备份/恢复，
不直接写 hosts（除 §7.2 手改触发一步，改完即由验收流程复原）。

## 8. 设计评审决议记录（2026-11-16，全部采纳）

| # | 来源 | 决议 |
|---|---|---|
| 1 | 可行性 A / 红队 A2 | 快照回传通道定死：ApplyReport 加 `merged_content`（内部字段）；后改收口 apply 层落盘快照（决议 6 升级），字段保留供 MCP external 标志用 |
| 2 | 可行性 A2 | 快照读取必须在 io_gate 内防假冲突 → 收口 apply 层后天然满足（apply 全经 gate） |
| 3 | 可行性 B / 红队 B | §2.3 回滚段重写：冲突跳写沿用各操作既有 apply 失败语义（toggle 回滚、其余保留），删除「照常写入 config」与「回滚」的自相矛盾；local 编辑明确不回滚及理由 |
| 4 | 可行性 C | remote 刷新冲突期反馈治吞：手动刷新显式区分「缓存已更新 / 未应用（原因）」 |
| 5 | 可行性 D | ③ 滞后语义一句话定性 + 与 render 同快照计算 + 退出路径不算 dup（删无用功） |
| 6 | 红队 B5（跨会话盲写） | **快照落盘**（hosts.last）：重启后首次 apply 照样检出冲突，否决内存快照方案；真首跑盲写记为已接受残余风险并写入 hosts-merge.md |
| 7 | 可行性 F | ImportFailed 文案改诚实（去掉无条件重试承诺）；import_pending 自动重试机制评估后否决（合并语义复杂），留痕 |
| 8 | 可行性 G | 模态三件套：错误槽（in_flight+error 沿用）、Esc/点外部=暂不处理、**写盘成功统一清 pending**（单一收敛点，防置位竞态） |
| 9 | 可行性 H / 红队 H | 行解析判据单点化 parse_host_line（三处共用，t_count_suspicious_lines 全绿防漂移） |
| 10 | 红队 H | `Some ≠ None` 判冲突定死（标记整块被删也是外部修改）+ 专项用例 |
| 11 | 红队 E/F | 文档同步清单补全：design.md §5 模块表、AGENTS.md §2 目录树、ui-style.md §8.8、mcp-api.md §7 与写工具 description、design.md §5 main.rs 行 |
| 12 | 可行性 E | resolve.rs 空输入返回空 Vec，「至少 1 个」校验留 mcp 层 |
| 13 | 红队 G / 建议改 | r5b-plan 来源句去仓外引用；③ 内联警示条目级上限 3 组；② 草稿优先/面板 id 键控/TITLE_RESERVE 预算；冲突态「重新应用」钮改重开模态 |
| 14 | 可行性 建议 | hosts_snapshot 只存区块文本（含于决议 6 落盘设计）；快照文件损坏降级 None 并留痕 |

### 8.1 实现期偏离回写（2026-11-16 实现④时定案）

| 偏离 | 说明 |
|---|---|
| 快照收口 apply 层 | 决议 1/2 的「ApplyReport.merged_content 回传 + state 层存快照」简化为：快照读写全在 apply.rs 内（gate 内调用），state 层零快照管道——`merged_content` 字段不需要了，ApplyReport 只增 `external_overwritten` |
| ConflictInfo 去掉 at_ms | 模态与状态栏均不展示检测时刻，无消费者即不留字段 |
| add_entry 返回 (Entry, ApplyReport) | MCP add_entry 的 `external_block_overwritten` 回告需要本调用的报告；GUI 调用点解构忽略 |
| 策略参数直达 | MCP 六写工具与 refresh 双路径直接传 Overwrite（非评审设想的「Ask 跳写后二次覆写」——那会让 GUI 模态闪现一帧）；flush_and_apply_sync 与 GUI 全路径保持 Ask |
