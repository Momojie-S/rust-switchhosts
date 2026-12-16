# rust-switchhosts

![CI](https://github.com/Momojie-S/rust-switchhosts/actions/workflows/ci.yml/badge.svg)

SwitchHosts 的 Rust 重写版：hosts 条目管理（egui 主窗口 + 系统托盘），内置 HTTP MCP server 供 agent 编程接入。仅支持 Windows x64，构建产物为单 exe，无浏览器内核。

## 功能

- **条目管理**：local 条目（手写 hosts 片段）/ remote 条目（URL 拉取 + 定时刷新），行内开关 + ✏ 配置弹窗（刷新间隔预设下拉）+ 🗑 删除（确认后物理删除，不可恢复）；local 正文**自动生效**（输入停顿即 apply，无需保存）；**搜索过滤**（标题/内容/url 子串匹配）
- **系统 hosts 写入**：只替换/追加 `RUST_SWITCHHOSTS_CONTENT` 标记区块，区块外内容逐字保留；自动迁移剥离旧 SwitchHosts 遗留区块；apply 报告统计可疑行（提示性）
- **安全写入**：每次写盘前滚动备份 `hosts.bak` + 首次固定 `hosts.bak-first`；临时文件 + rename 原子替换；`ipconfig /flushdns` 可在设置中关闭；可选 apply 后置命令（如重启其他服务）
- **系统托盘**：条目快捷开关、刷新全部、打开窗口、退出；关窗驻留托盘；**全局热键 Alt+Shift+S** 唤起/隐藏主窗口
- **界面**：**Fluent 2 / Windows 11 原生设计语言**（Segoe UI + MDL2 图标 + `#0078D4` 强调蓝 + 无边框自绘标题栏），深色默认，浅色/跟随系统三选热切换；字号预设 80–200%（自定义 N% 兜底，×系统 DPI）；导入/导出（条目归档 JSON 追加合并 / 合并结果全文）
- **MCP server**：HTTP JSON-RPC（Streamable HTTP 无状态模式），默认 `127.0.0.1:17877`，可在设置中启停与改端口（热重启）；11 个工具（含 `resolve_hostnames` DNS 验证）
- **开机自启**：schtasks 实现，设置中开关

## 构建

需要 Rust stable（edition 2024）与 MSVC 工具链。

```
cargo build --release            # 产出 target/release/rust-switchhosts.exe（单文件）
cargo run --release              # 默认构建嵌 requireAdministrator manifest，启动弹一次 UAC
cargo run --no-default-features  # 开发调试：不嵌提权 manifest，跳过 UAC
cargo test                       # 全量单测（hosts 合并 / MCP / 状态层 / 备份语义等）
```

> 写系统 hosts 需要管理员权限；`--no-default-features` 模式下直接运行会因权限不足写盘失败（错误会显式反馈在 UI 状态栏与 MCP isError 中），仅适合调试 UI/逻辑。

> UI 组件库 [egui-fluent2](https://github.com/Momojie-S/egui-fluent2) 是私有仓，作为 git 依赖经凭据拉取（`.cargo/config.toml` 已配置走 git CLI）——无其访问权限的环境无法从源码构建，请直接下载 [Releases](https://github.com/Momojie-S/rust-switchhosts/releases) 的 exe。CI（push 到 main 自动 Windows 构建 + 全量测试）与发布（推 `v*` tag 自动出 release exe）见 [.github/workflows/](.github/workflows/)。

## 接入 agent（MCP）

启动应用后（设置中确认「启用 MCP」已开），在 ZCode 中添加：

```json
{
  "mcpServers": {
    "rust-switchhosts": {
      "type": "http",
      "url": "http://127.0.0.1:17877/mcp"
    }
  }
}
```

验证连通：

```
curl http://127.0.0.1:17877/health
curl -s http://127.0.0.1:17877/mcp -H 'Content-Type: application/json' ^
  -d '{"jsonrpc":"2.0","id":1,"method":"tools/list","params":{}}'
```

### 工具清单（11 个，与 GUI 可操作内容对应）

| 工具 | 说明 |
|---|---|
| `list_entries` | 列出条目（含开关状态与内容预览） |
| `get_entry_content` | 读取条目正文（remote 返回缓存，只读） |
| `set_entry_enabled` | 启用/停用条目（自动 apply） |
| `set_entry_content` | 修改 local 条目正文（自动 apply） |
| `add_entry` | 新增条目（默认停用；remote 校验 http/https） |
| `delete_entry` | 删除条目（物理删除，不可恢复） |
| `resolve_hostnames` | 系统解析器解析域名（尊重 hosts 文件）——agent 验证映射是否生效 |
| `refresh_remote` | 刷新 remote 条目（缺省全部；内容变化才 apply） |
| `update_entry` | 部分更新条目（title 通吃；url/间隔仅 remote，interval ≥ 60） |
| `apply_hosts` | 强制重渲染写系统 hosts（返回含可疑行统计） |
| `get_system_hosts` | 读取系统 hosts 全文（只读） |

GUI 上的设置项（MCP 启停、端口、flushdns、自启）不对 MCP 暴露。完整规范见 [docs/mcp-api.md](docs/mcp-api.md)。

## 安全设计（为什么不会像 SwitchHosts 那样覆盖你的 hosts）

1. **区块外逐字保留**：合并算法基于掩码标记，只动 `RUST_SWITCHHOSTS_CONTENT` 区块；Tailscale MagicDNS 等有主内容永不被触碰（唯一例外是旧 SwitchHosts 遗留区块的一次性剥离）
2. **标记注入防御**：条目内容中的标记行会被剥离（条目内容可来自任意 remote URL，不可信任）
3. **写前备份**：`hosts.bak`（滚动）+ `hosts.bak-first`（首次固定），备份失败阻断写盘
4. **原子替换**：同目录临时文件 + rename，无「系统短暂无 hosts」窗口
5. **严格 UTF-8**：系统 hosts 非合法 UTF-8 时拒绝写入而非 lossy 重写
6. **单点写路径**：全应用只有 apply 一条路径写 hosts，进程内 io_gate 串行

规范与测试清单见 [docs/hosts-merge.md](docs/hosts-merge.md)。

## 文档

- [docs/design.md](docs/design.md) —— 总体设计（背景、决策、架构、验证清单）
- [docs/hosts-merge.md](docs/hosts-merge.md) —— hosts 合并规范（安全核心）
- [docs/mcp-api.md](docs/mcp-api.md) —— MCP server 规范
- [docs/gui-selection.md](docs/gui-selection.md) —— GUI 框架选型调研（egui 确认依据）
