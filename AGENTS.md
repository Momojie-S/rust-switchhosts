# rust-switchhosts 工作指令

## 1. 项目简述

SwitchHosts 的 Rust 重写版：hosts 条目管理（egui 主窗口 + 系统托盘），内置 HTTP MCP server（127.0.0.1:17877）供 agent 使用。目标平台仅 Windows x64。

核心价值排序（冲突时按此裁决）：

1. **安全写入**：写系统 hosts 绝不覆盖自己区块之外的内容
2. **轻量不卡**：单 exe，无浏览器内核
3. **Agent 可编程接入**

实现与文档冲突时：要么改文档、要么改代码，两者一致后才算完成；决策级变更（端口、标记格式、存储位置等）必须先改文档留痕再动代码。

设计的事实来源在 `docs/`，动手实现前必须先读：

- [docs/design.md](docs/design.md) —— 总体设计（背景、现状侦察结论、已确认决策表、架构、数据模型、实施顺序、验证清单）
- [docs/hosts-merge.md](docs/hosts-merge.md) —— 系统 hosts 合并规范（安全核心，含单测清单）
- [docs/mcp-api.md](docs/mcp-api.md) —— HTTP MCP server 规范（含工具清单与 schema）
- [docs/ui-style.md](docs/ui-style.md) —— UI 视觉主题规范（token 表即实现验收标准）
- [docs/gui-selection.md](docs/gui-selection.md) —— GUI 框架选型调研（egui 确认依据）
- [docs/r5b-plan.md](docs/r5b-plan.md) —— R5b 批设计（过渡性批文档：R5b 收口后长期结论已回写上述正典，本文档迁档，见 §7）

### 1.1 临时目录

一切临时需要的文件（过程稿、实验脚本、验收截图等），存放到 `.temp/` 目录下（已 gitignore，不入库）；改动过程档案固定放 `.temp/changes/`（§5.1）。

## 2. 目录结构

```
rust-switchhosts/
├── AGENTS.md           # 本文件
├── README.md
├── docs/               # 正典文档（§1 清单；只写当前设计，§7）
├── src/
│   ├── main.rs         # 入口与启动序
│   ├── state.rs        # AppState 共享状态 + 写管线锁（io_gate）+ 条目操作
│   ├── store.rs        # config.json 原子读写 + SwitchHosts 首启导入 + 导入导出解析
│   ├── hosts.rs        # 合并/渲染/判重/区块提取纯函数（无 IO，单测主战场）
│   ├── apply.rs        # 写系统 hosts：冲突检测 → 备份 → 原子写 → flushdns（唯一写路径）
│   ├── remote.rs       # remote 条目拉取与定时刷新
│   ├── mcp.rs          # axum JSON-RPC /mcp + 11 工具分发 + 生命周期 supervisor
│   ├── resolve.rs      # DNS 解析共享层（GUI「验证解析」与 MCP resolve_hostnames 共用）
│   ├── tray.rs         # 托盘图标与菜单
│   ├── theme.rs        # 视觉门面：egui-fluent2 主题层转发 + install_styles 装配包装
│                       #   + 项目特有件（hosts 语法高亮、filled_button 转发壳/focus_ring）
│   ├── ui.rs           # eframe 主窗口（自绘标题栏 + 左列 + 编辑区 + 状态栏 + 弹窗）
│   ├── win.rs          # Windows 杂项（单实例 mutex、schtasks 自启、热键线程等）
│   └── testutil.rs     # 测试专用环境（cfg(test)，重定向 config/hosts/快照路径）
├── Cargo.toml
├── build.rs            # 提权 manifest + 图标嵌入
└── assets/
    ├── icon.ico
    └── fonts/          # Inter 字体（include_bytes 内嵌，ui-style.md §3）
```

## 3. 构建与运行

- `cargo build` / `cargo run` / `cargo test`
- 提权 manifest 由 feature 门控：默认构建带 `requireAdministrator`（启动弹一次 UAC）；开发调试用 `cargo run --no-default-features` 跳过提权，避免每次 run 都弹 UAC（此时写 hosts 权限失败属预期，可用于测试失败反馈路径）
- 发布：`cargo build --release` 产出单 exe
- CI/发布：push 到 main 触发 GitHub Actions Windows 构建 + 测试（`.github/workflows/ci.yml`；像素快照层仅本机，见 §6.1 CI 口径条）；推 `v*` tag 自动构建 release exe 并发 GitHub Release（`.github/workflows/release.yml`）。egui-fluent2 为私有仓 git 依赖（Cargo.lock 钉 commit，`.cargo/config.toml` 走 git CLI 拉取），CI 经仓库 secret `PRIVATE_LIB_TOKEN` 获取私库读权限

## 4. 硬性约束（违反即 bug）

1. 系统 hosts 写入只允许替换/追加 `RUST_SWITCHHOSTS_CONTENT` 标记区块，区块外内容逐字保留；唯一例外是旧 SwitchHosts 遗留区块的剥离（规则见 docs/hosts-merge.md）
2. 任何写系统 hosts 前先备份（滚动 `hosts.bak`，首次额外固定 `hosts.bak-first`）
3. `hosts.rs` 的 merge/render 与 `mcp.rs` 的 JSON-RPC/工具分发必须有单测；docs/hosts-merge.md 的单测清单必须全绿
4. 所有改变条目状态的写操作成功后自动 apply + `ipconfig /flushdns`（flush 可由 settings 关闭）；apply 失败必须显式反馈（UI 状态栏 / MCP isError），禁止静默失败
5. MCP 仅绑定 127.0.0.1，禁止 0.0.0.0
6. 不得「顺手」修复区块外内容（例如不得自动恢复被旧版覆盖丢失的 Tailscale 段——那是有主的内容，由用户自行处理）
7. 依赖保持精简：MCP 不用 rmcp，自研 axum 实现（理由见 docs/mcp-api.md）；不引入 GUI 框架之外的重量级依赖
8. 任何方案一律治本、最优优先：修根因而非表象，禁止补丁式绕过（吞错误、跳过或放宽测试、特例硬编码规避通用实现、重试掩盖失败等）；治本方案若代价更高，须先明示权衡再定，不得默认走捷径

## 5. 开发流程规范

项目改动，遵循「迭代设计 → 设计 review → 代码实现 → 代码 review → 文档更新」的开发周期。改动分级：决策级内容（行为语义、正典文档结论、对外契约）走完整周期；调参与文案等非决策内容直接修改。

两个 review 关口均由子 agent 执行，用户不参与 review。

### 5.1 迭代设计

在 `.temp/changes/` 下创建 `yyyy-MM-dd-xxx/` 目录（每次改动一个目录），内部采用总分方式写设计文档：

```text
.temp/changes/<slug>/
├── overview.md        # 总文档（必有）：状态行（阶段/轮次/终态）、背景与目标、
│                      #   非目标、方案对比（带推荐与理由）、决策表（决策/选择/理由，
│                      #   重审翻案标 🔁）、分文档索引
├── 10-ui.md           # 分：UI / 交互规格（token、控件、状态档、视觉验收点）
├── 20-api.md          # 分：接口/契约设计（state 层签名、MCP 工具契约变化、破坏性标注）
├── 30-spec.md         # 分：正典文档修订草案（决策级变更必填：改哪个文件哪些节、改成什么）
├── 40-acceptance.md   # 分：验收标准（单测点 + 实机验收操作；每条标注 §6.2 四层归属）
├── 50-plan.md         # 分：实现策略（任务分解、实现顺序、依赖、每任务验证点）
├── review-design/     # 设计 review 产物：r1.md、r2.md…
└── review-code/       # 代码 review 产物：<阶段>-rN.md、overall-rN.md
```

- 分文档按需开：五个常见件不是必开清单，小改动可以只有 `overview.md` 加一个分文档
- `50-plan.md` 在设计 review 无阻断项后定稿；设计被打回重改则实现顺序与依赖作废重排
- 过渡说明：R5b 批的 `docs/r5b-plan.md` 先于本规范存在，保留至批收口，此后批设计一律走本节

### 5.2 设计 review

发起子 agent 做**无前提** review：审查者只拿到 `.temp/changes/<目录>/` 的设计文档本身，不带设计者的意图说明与倾向引导，自由挖掘设计中的问题。

结论分三级：Critical（阻断项，立即处理）、Important（阻断项，不处理不得进入下一阶段）、Minor（记录，不阻断）。目标是收敛到无阻断项：发现阻断项打回 5.1 优化设计，迭代至无阻断项再进入代码实现。

review 多轮进行，每轮都是**全量**无前提 review——冷读当前版全部设计文档、自由挖掘，不做「只核对上轮修复」的范围收窄；第 2 轮起额外带入上一轮发现清单（`review-design/r(N-1).md`）。每轮产出 `review-design/rN.md`：三级发现清单 + 终态（仍有阻断项 → 打回 5.1；无阻断项 → 放行）。

### 5.3 代码实现

按定稿的 `50-plan.md` 分阶段派子 agent 实现。**每阶段**实现完成后触发代码 review（机制见 5.4，阶段级），发现问题打回**该阶段的实现子 agent**修复，修完重审；阶段收敛到无阻断项才进入下一阶段。进入新阶段时可以换新的实现子 agent。实现遵循 §6.3 的测试先行分级。

### 5.4 代码 review

无前提 review（同 5.2 机制：冷读全量、自由挖掘、三级分诊、多轮至无阻断项，每轮产出 rN 文件），审查对象从设计文档换成代码。两个触发场景：

- **阶段级**（5.3 引用）：每阶段实现完成后审查该阶段交付；有问题打回该阶段实现 agent
- **整体级**：全部阶段完成后做 change 收口审查——跨阶段集成 + 对照 `40-acceptance.md` 全量验收（`cargo test` 全绿 / 实机验收逐项过），产物 `review-code/overall-rN.md`；过了这道进入 5.5 文档更新

### 5.5 文档更新

1. `30-spec.md` 草案正式回写正典（改哪节、改成什么，设计期已定稿）
2. 派子 agent 核对回写完整性：对照 change 目录逐项检查正典是否更新到位、数值/契约是否与代码一致（对照表见 §7.2）
3. 核对通过后本 change 才算关闭；`.temp/changes/` 下该目录为过程档案，不入库，关闭后可清理——结论已进正典

## 6. 测试规范

### 6.1 测试基座

- **`cargo test` 单元测试**：纯逻辑主战场——`hosts.rs`（合并/渲染/判重/解析，§4.3）与 `mcp.rs`（JSON-RPC 分发与工具链路）必须持单测；`state.rs`（冲突语义/开关原子性/导入批）、`store.rs`（导入导出）、`remote.rs`（到期判断）、`resolve.rs`（解析/判定）随行为走
- **快照回归（egui_kittest）**：UI 视觉与交互验收的**主体基座**——渲染进内存（不开真窗口，桌面零干扰）、输入是构造事件直接进 egui 队列；dev-dependency 与 egui **严格同版**（0.37，跨版不保渲染一致）。基座确定性规则（每条必守，范本 = 自用库 egui-fluent2 的 tests/）：
  - **快照字体双模式**：默认（内置字体轨）——测试内只用 egui 内置字体，不调 `install_fonts`（系统 Segoe 因机器而异）；CJK/图标字形显式 `.allow_missing_glyphs()`（渲染替换形，确定且不 panic）；基准图入库 `tests/snapshots/`，跨机器字节恒定，green/red 权威。真实字体轨（本地评审面，显式会话 `SNAPSHOT_FONT_MODE=real`）——探测到系统 Segoe UI / Segoe UI Symbol / MDL2 / 微软雅黑五文件俱读（正文/标题/图标/中文/符号）则整会话切换：测试侧自装生产同构字体链 per-Context（**不调库 `install_fonts`**——其 OnceLock 进程级幂等只装首个 Context；族名引库 pub 常量 `BOLD_FAMILY`；msyh.ttc 走 egui FontData 的 TTC face index **同份字节装 Proportional / BOLD_FAMILY / Monospace 三族各 Lowest**——epaint 字形回退按族构建，kittest 裸 Context 零 provider，缺族即该族中文方块；seguisym.ttf（Segoe UI Symbol）三族各 Lowest、插在中文档前，覆盖状态栏 ✓/✗ 符号；两档均为测试特有，生产中文/符号走 eframe provider）+ 字节指纹护栏（指纹不符或指纹文件损坏本地基线整体作废重播），基准图落 `tests/snapshots-real/`（gitignore，不入库），供可读构图/排版走查与本机度量级回归；真实轨经 builder 级 `with_options` 只切输出目录，快照调用点零改动，a11y 校验与默认轨同跑（`snapshot()` 同一入口）；`real` 指定而字体探测失败 → 降级 builtin 并提示原因。播种配方：本地基线 = `SNAPSHOT_FONT_MODE=real UPDATE_SNAPSHOTS=1 cargo test snapshot`，入库基线 = 裸 `UPDATE_SNAPSHOTS=1`；字体文件零入库——读本机系统盘与生产运行时同授权场景
  - Style 经 `with_context_setup(install_styles)` 安装（不晚于首帧布局）
  - 钉死 pixels_per_point 与主题；含动效的内容钉 time（`input_mut().time = Some(1.0)`——不钉则动效相位是 kittest 内部循环步数的副产品，升版会静默移位）
  - 基准图入库 `tests/snapshots/`；有意改视觉 `UPDATE_SNAPSHOTS=true` 重生成基准，无意漂移即红灯
  - 状态矩阵口径：控件 × 深浅主题 × rest/hover/pressed/focus/disabled 逐态一图（随控件接入逐步铺开）
  - **UI 面验收口径**：改 UI（新面板/新状态档/布局改动）的视觉与交互验收**先走 kittest 状态注入快照**——App 状态经 `write_state` 注入（`startup_notice` / `pending_conflict` / `dup_warnings` 等运行时字段），渲染目标面板出快照 + 构造事件断言交互，**不依赖真窗口、不造 fixture 文件、不打扰桌面**；快照入库成为永久回归基线。App 级快照要求 `UiApp` 可 headless 构造（无托盘、不装系统字体——字体安装职责归 main 启动序；真实字体轨会话的测试侧字体装配见本节快照字体双模式条，属评审面豁免）
- **CI 口径**：GitHub Actions（windows-latest）跑第 1 层断言、交互/a11y 与全量编译；`t_snapshot_*` 像素层仅本机评审——基准在生成机 GPU 上逐像素钉死，跨适配器不保字节一致（实证 2026-12-16：WARP 软渲染 22 张中 19 张字节全同，仅编辑弹窗三景 ~120px AA 漂移）；CI 用 `cargo test -- --skip t_snapshot` 过滤（按函数名前缀命中，不误伤 testutil 模式解析逻辑测试）
- **实机截图管线**（`%TEMP%\sh-ui\`：capture4.ps1 / click.ps1 / sendkey.ps1）：真实窗口走查（150% 缩放机器须 `SetProcessDPIAware`），**只承接 kittest 覆盖不了的专项**：系统 Segoe/MDL2 字体链的真实渲染（图标字形、缺字形检查）、真实系统集成端到端（真系统 hosts 比对、真 DNS、提权路径）；产出图交子 agent 读图（§6.2 第 3 层）

两条基座规则：

- **测试内环境确定性**：hosts/config/快照路径经 `testutil` 重定向到进程级临时目录（`write_hosts` 连带清冲突快照，测试从「无快照」基线出发互不继承）；涉及解析的测试用确定结果源（localhost / `.invalid` 域名），不依赖外网
- **实机验收不裸奔**：凡改 hosts 的实机操作走 app 自身管线（有备份兜底）；手工触发场景（如冲突检测的手改区块）改完即复原，收尾核对 hosts/测试条目/fixture 全部还原（r5b-plan §7 为范例）

### 6.2 四层测试模型

| 层 | 谁判断 | 本仓判断什么 |
|---|---|---|
| 1 断言 | 机器自动（cargo test） | 合并/渲染输出逐字比对、冲突状态机（跳写/置位/收敛/回滚）、MCP 契约形状（schema/isError/-32602）、判重结果与顺序、导入解析与校验；kittest 内的交互断言（点击命中/状态翻转/折叠展开/可访问性名） |
| 2 快照回归 | 机器像素对比 | **UI 视觉验收主体**：状态注入快照与基准图逐像素比对——布局账目（无顶出/裁切/滚动到底）、Fluent 形态（选中态/焦点环/hover 分档的像素呈现）、深浅主题可读性、交互前后状态翻转；有意改视觉时 `UPDATE_SNAPSHOTS=true` 重生成基准，无意漂移即红灯 |
| 3 agent 读图 | 子 agent 读实机截图 | **kittest 覆盖不了的专项**：Segoe/MDL2 字体链真实渲染（图标字形正确性、tofu 检查）、真实系统集成端到端走查（真系统 hosts 比对命中 → 模态浮出、真 DNS 判定列、提权路径）；判断标准写在 `40-acceptance.md` 或批验收清单 |
| 4 人验收 | 用户 | 最终观感拍板、手感（拖拽/动效/响应节奏） |

第 3 层的图来自实机截图管线；agent 判断不了的条目升级给人。**UI 验收顺序：第 2 层先收敛（状态注入快照全过），第 3 层只补专项**——不为 kittest 能判的事开真窗口。

### 6.3 测试先行分级

按改动性质分级适用，不搞一刀切：

- **新纯函数 / 新行为语义 / 修 bug**：断言先行——先写测试跑红（且**正确地失败**：失败原因必须是功能缺失；报错是假红先修测试，直接通过说明测的是已有行为），再实现到绿。修 bug 禁止无复现测试
- **接线类改动**（UI 按钮挂已有操作、文案调整）：实现后补关键断言，视觉归第 2/4 层
- **调参 / 观感类**（颜色/间距/文案手感）：不要求断言先行，由读图与人验收把关

改动的归类写在 change 的 `overview.md` 或 `50-plan.md`；实现子 agent 按类执行，代码 review 按类核对。

### 6.4 绿的定义

整个测试套件全过才算绿（`cargo test` 全量，不只跑新测试）；跑出的无关失败也要如实报告，禁止静默跳过或放宽测试（§4.8）。

## 7. 文档规范

文档只描述当前设计：不写「当前是什么、准备做什么、何时裁定」这类过程与历史信息——历史归 git 提交信息，过程归 `.temp/changes/`，文档更新即覆盖，不追加变更记录。

### 7.1 数值的单一真源

数值分三层，各有唯一住处，其余地方只引用名字或逐字复制，两处各写一份即违规：

| 层 | 例子 | 住处 |
|---|---|---|
| 颜色 token（随主题变） | accent #0078D4、hover_bg、pressed_bg | **egui-fluent2 `palette.rs` 的 Palette**（path 依赖，深浅各一份）+ ui-style.md §2；项目特有 syntax 两色住 `theme.rs` SyntaxColors |
| 共享几何/动效常量（不随主题变） | 标题栏 36px、左列 300px、防抖 800ms、焦点环 | egui-fluent2（`style.rs` 装配值；`spec.rs` 具名常量随库控件重建接线）+ `theme.rs` 项目专有常量（焦点环宽 1.5px 等，阶段二随件迁库）+ `ui.rs` 顶部具名常量（布局/控件专有）+ ui-style.md 对应节 |
| 控件/局部专有规格 | 验证面板列宽、进度环占位 26×26 | 控件代码旁具名常量 + ui-style.md §8 控件规格 |

### 7.2 正典同步义务

| 改动触及 | 必须同步 |
|---|---|
| 条目模型 / 存储位置 / 提权 / 端口等决策 | docs/design.md §3 决策表（先改文档再动代码，§1） |
| 合并/渲染/冲突检测行为 | docs/hosts-merge.md（含单测清单全绿，§4.3） |
| MCP 工具契约（schema/语义/错误约定） | docs/mcp-api.md（写工具 description 同步副作用说明） |
| token / 版式 / 控件规格 / 新 UI 面 | docs/ui-style.md（token 表即验收标准） |
| 模块增删 | 本文件 §2 目录树 + docs/design.md §5 模块表 |

### 7.3 外部正典（UI 视觉，与 ui-style.md 冲突时以 ui-style.md 为准）

1. [Fluent 2 官网](https://fluent2.microsoft.design) —— 设计语言总纲
2. [Geometry in Windows 11](https://learn.microsoft.com/en-us/windows/apps/design/signature-experiences/geometry) —— 圆角分层规范
3. [Typography in Windows](https://learn.microsoft.com/en-us/windows/apps/design/signature-experiences/typography) —— 字阶 ramp
4. [Segoe Fluent Icons 字形表](https://learn.microsoft.com/en-us/windows/apps/design/style/segoe-fluent-icons-font) —— 图标码位（兼容 MDL2）
5. [microsoft-ui-xaml 源码](https://github.com/microsoft/microsoft-ui-xaml) —— 控件状态色实际数值（hover/pressed 档）
