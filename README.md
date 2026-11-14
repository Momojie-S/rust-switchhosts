# rust-switchhosts

SwitchHosts 的 Rust 重写版：hosts 条目管理（egui 主窗口 + 系统托盘），内置 HTTP MCP server 供 agent 编程接入。仅支持 Windows x64，构建产物为单 exe，无浏览器内核。

## 功能

- **条目管理**：local 条目（手写 hosts 片段）/ remote 条目（URL 拉取 + 定时刷新），开关切换、增删改、立即刷新；**搜索过滤**（标题/内容/url 子串匹配）
- **回收站**：删除默认软删可恢复，彻底删除才不可逆（GUI 与 MCP 一致）
- **系统 hosts 写入**：只替换/追加 `RUST_SWITCHHOSTS_CONTENT` 标记区块，区块外内容逐字保留；自动迁移剥离旧 SwitchHosts 遗留区块；apply 报告统计可疑行（提示性）
- **安全写入**：每次写盘前滚动备份 `hosts.bak` + 首次固定 `hosts.bak-first`；临时文件 + rename 原子替换；`ipconfig /flushdns` 可在设置中关闭；可选 apply 后置命令（如重启其他服务）
- **系统托盘**：条目快捷开关、刷新全部、打开窗口、退出；关窗驻留托盘；**全局热键 Alt+Shift+S** 唤起/隐藏主窗口
- **界面**：现代深色主题为默认（Linear/Raycast 式分层 + 蓝 accent + Material 图标 + Inter 字体），浅色/跟随系统三选热切换；字号缩放（0.8–2.0，×系统 DPI）；导出条目归档 JSON / 合并结果全文
- **MCP server**：HTTP JSON-RPC（Streamable HTTP 无状态模式），默认 `127.0.0.1:17877`，可在设置中启停与改端口（热重启）；12 个工具（含 `restore_entry`、`resolve_hostnames` DNS 验证）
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

### 工具清单（12 个，与 GUI 可操作内容对应）

| 工具 | 说明 |
|---|---|
| `list_entries` | 列出条目（含开关状态与内容预览；`include_deleted` 可看回收站） |
| `get_entry_content` | 读取条目正文（remote 返回缓存，只读） |
| `set_entry_enabled` | 启用/停用条目（自动 apply） |
| `set_entry_content` | 修改 local 条目正文（自动 apply） |
| `add_entry` | 新增条目（默认停用；remote 校验 http/https） |
| `delete_entry` | 删除条目（默认软删入回收站可恢复；`permanent` 彻底删除） |
| `restore_entry` | 从回收站恢复条目（自动 apply 回填） |
| `resolve_hostnames` | 系统解析器解析域名（尊重 hosts 文件）——agent 验证映射是否生效 |
| `refresh_remote` | 刷新 remote 条目（缺省全部；内容变化才 apply） |
| `update_remote_settings` | 修改 remote 条目的 URL 与刷新间隔（interval ≥ 60） |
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
