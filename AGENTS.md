# rust-switchhosts 工作指令

## 1. 项目简介

SwitchHosts 的 Rust 重写版：hosts 条目管理（egui 主窗口 + 系统托盘），内置 HTTP MCP server（127.0.0.1:17877）供 agent 使用。目标平台仅 Windows x64。

核心价值排序：① 写系统 hosts 绝不覆盖自己区块之外的内容 ② 轻量不卡（单 exe，无浏览器内核）③ agent 可编程接入。

设计的事实来源在 `docs/`，动手实现前必须先读：

- [docs/design.md](docs/design.md) —— 总体设计（背景、2026-11-14 现状侦察结论、已确认决策、架构、数据模型、实施顺序、验证清单）
- [docs/hosts-merge.md](docs/hosts-merge.md) —— 系统 hosts 合并规范（安全核心）
- [docs/mcp-api.md](docs/mcp-api.md) —— HTTP MCP server 规范
- [docs/gui-selection.md](docs/gui-selection.md) —— GUI 框架选型调研（egui 确认依据、版本策略与实现注意事项）

实现与文档冲突时：要么改文档、要么改代码，两者一致后才算完成；决策级变更（端口、标记格式、存储位置等）必须先改文档留痕再动代码。

## 2. 目录结构

```
rust-switchhosts/
├── AGENTS.md           # 本文件
├── README.md
├── docs/
│   ├── design.md       # 总体设计
│   ├── hosts-merge.md  # hosts 合并规范（含单测清单）
│   ├── mcp-api.md      # MCP server 规范（含工具清单与 schema）
│   ├── gui-selection.md # GUI 框架选型调研（egui 确认依据）
│   └── ui-style.md     # UI 视觉主题规范（token 表即实现验收标准）
├── src/                # 实现开始后按 docs/design.md 的模块划分建立
│   ├── main.rs         # 入口与启动序
│   ├── state.rs        # AppState 共享状态 + 写管线锁
│   ├── store.rs        # config.json 读写 + SwitchHosts 首启导入
│   ├── hosts.rs        # 合并/渲染纯函数（无 IO，单测主战场）
│   ├── apply.rs        # 写系统 hosts + 备份 + flushdns
│   ├── remote.rs       # remote 条目拉取与定时刷新
│   ├── mcp.rs          # axum JSON-RPC /mcp + 工具实现 + 生命周期 supervisor
│   ├── tray.rs         # 托盘图标与菜单
│   ├── theme.rs        # 深浅双 Style + 设计 token + 系统 Segoe/MDL2 加载（Inter 兜底）+ palette
│   ├── ui.rs           # eframe 主窗口
│   ├── win.rs          # Windows 杂项（单实例 mutex、schtasks 自启等）
│   └── testutil.rs     # 测试专用环境（cfg(test)，重定向 config/hosts 路径）
├── Cargo.toml
├── build.rs            # 提权 manifest + 图标嵌入
└── assets/
    ├── icon.ico
    └── fonts/          # Inter 字体（include_bytes 内嵌，ui-style.md §3）
```

## 3. 构建与运行

- `cargo build` / `cargo run` / `cargo test`
- 提权 manifest 由 feature 门控：默认构建带 `requireAdministrator`（启动弹一次 UAC）；开发调试用 `cargo run --no-default-features` 跳过提权，避免每次 run 都弹 UAC
- 发布：`cargo build --release` 产出单 exe

## 4. 硬性约束（违反即 bug）

1. 系统 hosts 写入只允许替换/追加 `RUST_SWITCHHOSTS_CONTENT` 标记区块，区块外内容逐字保留；唯一例外是旧 SwitchHosts 遗留区块的剥离（规则见 docs/hosts-merge.md）
2. 任何写系统 hosts 前先备份（滚动 `hosts.bak`，首次额外固定 `hosts.bak-first`）
3. `hosts.rs` 的 merge/render 与 `mcp.rs` 的 JSON-RPC/工具分发必须有单测；docs/hosts-merge.md 的单测清单必须全绿
4. 所有改变条目状态的写操作成功后自动 apply + `ipconfig /flushdns`（flush 可由 settings 关闭）；apply 失败必须显式反馈（UI 状态栏 / MCP isError），禁止静默失败
5. MCP 仅绑定 127.0.0.1，禁止 0.0.0.0
6. 不得「顺手」修复区块外内容（例如不得自动恢复被旧版覆盖丢失的 Tailscale 段——那是有主的内容，由用户自行处理）
7. 依赖保持精简：MCP 不用 rmcp，自研 axum 实现（理由见 docs/mcp-api.md）；不引入 GUI 框架之外的重量级依赖
8. 任何方案一律治本、最优优先：修根因而非表象，禁止补丁式绕过（吞错误、跳过或放宽测试、特例硬编码规避通用实现、重试掩盖失败等）；治本方案若代价更高，须先明示权衡再定，不得默认走捷径

## 5. 文档维护规范

- docs/ 各文档自包含，不引用本仓库之外目录的约定
- 本文件 §4 硬性约束与 docs/design.md 决策表需同步变更
