# rust-switchhosts

![CI](https://github.com/Momojie-S/rust-switchhosts/actions/workflows/ci.yml/badge.svg)

SwitchHosts 的 Rust 重写版：一个管理 Windows hosts 文件的桌面工具，并内置了 MCP 服务，让 AI 助手也能直接管理 hosts。

## 它是什么

SwitchHosts 是一个用来管理 hosts 文件的小工具：把常用的 hosts 规则存成一条条条目，按需开关，自动汇总写入系统 hosts。本项目用 Rust 重写了它，界面和操作习惯保持类似，同时增加了 MCP 功能——启动应用后，AI 编程助手可以通过本机 HTTP 接口查询和修改条目、开关规则、验证域名解析结果。

只支持 Windows x64，打包成单个 exe，不带浏览器内核。

## 主要功能

- **条目管理**：手写条目（local）和远程订阅条目（remote，定时自动拉取并刷新），支持搜索过滤；编辑内容立即生效
- **安全写入**：只替换或追加自己管理的 `RUST_SWITCHHOSTS_CONTENT` 区块，区块外的 hosts 内容逐字保留；每次写入前自动备份，写入采用原子替换，不会出现 hosts 短暂缺失
- **系统托盘与热键**：关闭窗口后驻留托盘，全局热键 `Alt+Shift+S` 呼出或隐藏主窗口
- **界面**：Windows 11 风格（Fluent 2），深色 / 浅色 / 跟随系统三选，字号可调，支持导入导出
- **MCP 服务**：内置 HTTP MCP server（默认 `127.0.0.1:17877`），共 11 个工具，可在设置中启停和改端口
- **开机自启**：通过计划任务实现，设置中可开关

## 接入 AI 助手（MCP）

MCP 是让 AI 助手调用外部工具的一套协议。应用启动后（设置里确认「启用 MCP」已打开），在支持 MCP 的客户端中添加：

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

MCP 工具覆盖：列出条目、读取和修改条目内容、新增和删除条目、启用和停用条目、刷新远程条目、强制写入系统 hosts、读取系统 hosts、解析域名以验证映射是否生效。完整工具说明见 [docs/mcp-api.md](docs/mcp-api.md)。

## 构建

需要 Rust（edition 2024，rust-version 1.95）和 MSVC 工具链。

```bash
cargo build --release            # 产出 target/release/rust-switchhosts.exe（单文件）
cargo run --release              # 默认带管理员权限声明，启动时弹一次权限确认
cargo run --no-default-features  # 开发调试：跳过提权（写 hosts 会失败）
cargo test                       # 运行全部测试
```

写入系统 hosts 需要管理员权限。
