//! HTTP MCP server（docs/mcp-api.md 的唯一实现依据）。
//!
//! 无状态 Streamable HTTP：`POST /mcp` 收 JSON-RPC 2.0 单请求，以
//! `application/json` 单响应作答；无 session、无 SSE、无 batch。
//! 不用 rmcp 的决策见 mcp-api.md 头注。仅绑定 127.0.0.1（AGENTS.md §4.5）。
//!
//! 生命周期：supervisor 监听 settings 变更——`mcp_enabled=false` 完全不监听，
//! 端口改动 graceful shutdown 后按新端口重启（热生效，design.md §3 决策表）。

use crate::state::{App, EntryKind, McpStatus, Settings};
use crate::{remote, store};
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use log::{error, info};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use std::sync::Arc;

pub const PROTOCOL_VERSION: &str = "2025-06-18";
pub const SERVER_NAME: &str = "rust-switchhosts";

pub struct McpCtx {
    pub app: App,
    pub client: reqwest::Client,
}

pub fn router(ctx: Arc<McpCtx>) -> Router {
    Router::new()
        .route(
            "/mcp",
            post(post_mcp)
                .get(|| async { StatusCode::METHOD_NOT_ALLOWED })
                .delete(|| async { StatusCode::METHOD_NOT_ALLOWED }),
        )
        .route("/health", get(health))
        .with_state(ctx)
}

// ---------------------------------------------------------------------------
// HTTP 层
// ---------------------------------------------------------------------------

async fn post_mcp(State(ctx): State<Arc<McpCtx>>, body: Bytes) -> Response {
    let text = String::from_utf8_lossy(&body);
    handle_raw(&ctx, &text).await
}

async fn health(State(ctx): State<Arc<McpCtx>>) -> Json<Value> {
    let st = ctx.app.read_state();
    let last_apply = st.apply_status.as_ref().map(|a| {
        json!({
            "ok": a.ok,
            "at_ms": a.at_ms,
            "bytes_written": a.bytes_written,
            "legacy_stripped": a.legacy_stripped,
            "invalid_lines": a.invalid_lines,
            "post_cmd_error": a.post_cmd_error,
            "error": a.error,
        })
    });
    // mcp_status.error 条件输出（mcp-api.md:15 契约 "error"?：Some 时插键、
    // None 时键整体缺席——不是 null）
    let mut mcp_status =
        json!({ "running": st.mcp_status.running, "port": st.mcp_status.port });
    if let Some(e) = &st.mcp_status.error {
        mcp_status["error"] = json!(e);
    }
    Json(json!({
        "ok": true,
        "version": env!("CARGO_PKG_VERSION"),
        // 条目数（v0.5 起无软删概念，即全部条目）
        "entries": st.entries.len(),
        "mcp_status": mcp_status,
        "last_apply": last_apply,
    }))
}

// ---------------------------------------------------------------------------
// JSON-RPC 核心（独立于 axum，便于单测）
// ---------------------------------------------------------------------------

/// 协议层错误
struct RpcError {
    code: i32,
    message: String,
}

impl RpcError {
    fn new(code: i32, message: &str) -> Self {
        Self {
            code,
            message: message.to_string(),
        }
    }
}

fn rpc_response(id: Option<Value>, result: Value) -> Response {
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "application/json")],
        Json(json!({ "jsonrpc": "2.0", "id": id, "result": result })),
    )
        .into_response()
}

fn rpc_error_response(id: Option<Value>, err: &RpcError) -> Response {
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "application/json")],
        Json(json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": { "code": err.code, "message": err.message },
        })),
    )
        .into_response()
}

fn accepted() -> Response {
    StatusCode::ACCEPTED.into_response()
}

/// 处理一段原始 JSON 文本，返回完整 HTTP 响应。供 axum handler 与单测共用。
pub async fn handle_raw(ctx: &McpCtx, text: &str) -> Response {
    let Ok(v) = serde_json::from_str::<Value>(text) else {
        return rpc_error_response(None, &RpcError::new(-32700, "Parse error"));
    };

    let Some(obj) = v.as_object() else {
        return rpc_error_response(None, &RpcError::new(-32600, "Invalid Request"));
    };
    if obj.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
        return rpc_error_response(
            None,
            &RpcError::new(-32600, "Invalid Request: jsonrpc must be \"2.0\""),
        );
    }
    let Some(method) = obj.get("method").and_then(Value::as_str) else {
        return rpc_error_response(
            None,
            &RpcError::new(-32600, "Invalid Request: missing method"),
        );
    };
    // 通知（无 id）：不回 JSON-RPC 响应，HTTP 202（mcp-api.md §1）
    let Some(id) = obj.get("id").cloned() else {
        // notifications/initialized 等一律静默受理
        return accepted();
    };
    let params = obj.get("params").cloned().unwrap_or(Value::Null);

    match method {
        "initialize" => {
            let result = handle_initialize(&params);
            rpc_response(Some(id), result)
        }
        "notifications/initialized" => {
            // 带 id 的 initialized 也按成功处理（客户端行为容错）
            rpc_response(Some(id), json!({}))
        }
        "tools/list" => rpc_response(Some(id), json!({ "tools": tool_definitions() })),
        "tools/call" => match handle_tools_call(ctx, &params).await {
            Ok(result) => rpc_response(Some(id), result),
            Err(e) => rpc_error_response(Some(id), &e),
        },
        "ping" => rpc_response(Some(id), json!({})),
        _ => rpc_error_response(Some(id), &RpcError::new(-32601, "Method not found")),
    }
}

fn handle_initialize(_params: &Value) -> Value {
    // 版本协商（mcp-api.md §2，2026-11-14 对齐官方 lifecycle MUST）：
    // server 唯一支持 2025-06-18，故无论客户端请求什么版本（或不给）都回
    // 2025-06-18；客户端无法支持时按规范自行断开。支持列表只有一项，
    // 将来多版本时改为「请求在列表内则回显，否则回最新支持版本」
    let version = PROTOCOL_VERSION;
    // instructions 是规范定义的「给模型的提示」字段（InitializeResult.instructions）：
    // 把 id 生命周期、自动 apply 语义、remote 只读约束提前告诉 agent，
    // 免得模型靠试错发现。英文（description/instructions 是给任意 LLM 的输入，
    // 官方示例均为英文；UI/日志仍中文不变）
    let instructions = "Manages Windows hosts file entries (SwitchHosts-like). Workflow: call list_entries first to get entry ids (ids are stable UUIDs); then toggle/modify via the other tools. Every successful write tool automatically persists config and re-applies the managed block to the system hosts file (with rolling backup) - there is no separate 'save' step; apply_hosts only forces an extra re-render. Remote entry bodies are a read-only cache: update them via refresh_remote, never set_entry_content. delete_entry physically removes an entry and cannot be undone (rolling hosts backups exist as a safety net) - use resolve_hostnames to verify mappings took effect after changes. All hosts lines outside this app's RUST_SWITCHHOSTS_CONTENT marker block are preserved verbatim and cannot be edited through this server. GUI settings (MCP server toggle/port, flushdns, autostart) are intentionally not exposed as tools.";
    json!({
        "protocolVersion": version,
        "capabilities": { "tools": { "listChanged": false } },
        "serverInfo": {
            "name": SERVER_NAME,
            "title": "Rust SwitchHosts",
            "version": env!("CARGO_PKG_VERSION"),
        },
        "instructions": instructions,
    })
}

// ---------------------------------------------------------------------------
// tools/call 分发
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
struct CallArgs {
    name: String,
    #[serde(default)]
    arguments: Option<Value>,
}

async fn handle_tools_call(ctx: &McpCtx, params: &Value) -> Result<Value, RpcError> {
    let args: CallArgs = serde_json::from_value(params.clone())
        .map_err(|_| RpcError::new(-32602, "Invalid params: 需要 {name, arguments?}"))?;
    let arguments: Map<String, Value> = match args.arguments {
        None => Map::new(),
        Some(Value::Object(m)) => m,
        Some(_) => {
            return Err(RpcError::new(
                -32602,
                "Invalid params: arguments 必须是对象",
            ));
        }
    };
    let outcome = dispatch_tool(ctx, &args.name, arguments).await;
    Ok(match outcome {
        Ok(v) => tool_text(v, false),
        Err(ToolFailure::Tool(v)) => tool_text(v, true),
        Err(ToolFailure::Rpc(e)) => return Err(e),
    })
}

/// 工具结果 → MCP content 包装（mcp-api.md §2：text 内为 JSON 字符串）
fn tool_text(v: Value, is_error: bool) -> Value {
    let text =
        serde_json::to_string(&v).unwrap_or_else(|_| "{\"error\":\"序列化失败\"}".to_string());
    json!({
        "content": [{ "type": "text", "text": text }],
        "isError": is_error,
    })
}

/// dispatch_tool 的失败类型：Rpc=协议层（-32602 等走 JSON-RPC error）；
/// Tool=业务层（isError=true，mcp-api.md §4）
enum ToolFailure {
    Rpc(RpcError),
    Tool(Value),
}

impl From<RpcError> for ToolFailure {
    fn from(e: RpcError) -> Self {
        ToolFailure::Rpc(e)
    }
}

fn terr(msg: impl Into<String>) -> ToolFailure {
    ToolFailure::Tool(tool_err(msg.into()))
}

fn tool_err(msg: String) -> Value {
    json!({ "error": msg })
}

/// 冲突覆写回告（r5b-plan §2.3）：MCP 恒 Overwrite，检出区块外部修改并覆写成功
/// 时在响应 text 加 `external_block_overwritten` 字段——不静默（AGENTS.md §4.4），
/// 调用方 LLM 可据实告知「原区块内容已被覆盖，hosts.bak 可回退」
fn with_external_flag(mut v: Value, report: &crate::apply::ApplyReport) -> Value {
    if report.external_overwritten {
        if let Some(obj) = v.as_object_mut() {
            obj.insert("external_block_overwritten".into(), json!(true));
        }
    }
    v
}

/// 参数 schema 校验：反序列化失败 → -32602（mcp-api.md §4 schema 级）
fn args_as<T: for<'de> Deserialize<'de>>(arguments: Map<String, Value>) -> Result<T, RpcError> {
    serde_json::from_value(Value::Object(arguments))
        .map_err(|e| RpcError::new(-32602, &format!("Invalid params: {e}")))
}

#[derive(Deserialize)]
struct ResolveArgs {
    /// 待解析主机名（1–50，去重）
    hostnames: Vec<String>,
}

#[derive(Deserialize)]
struct IdArgs {
    id: String,
}
#[derive(Deserialize)]
struct EnableArgs {
    id: String,
    enabled: bool,
}
#[derive(Deserialize)]
struct ContentArgs {
    id: String,
    content: String,
}
#[derive(Deserialize)]
struct AddArgs {
    title: String,
    kind: String,
    #[serde(default)]
    content: Option<String>,
    #[serde(default)]
    url: Option<String>,
    #[serde(default)]
    refresh_interval_sec: Option<u64>,
}
/// `Option<Option<u64>>` 手写解包（ue-feedback-chain 20-api §3）：纯 derive 下
/// JSON null 经 deserialize_option 直接 visit_none，与缺字段不可区分——null 会
/// 静默变「跳过」。字段在场必经本函数：null → Some(None)（显式清空）、数字 →
/// Some(Some(n))（设置）；缺字段走 serde(default) → None（跳过），不经本函数。
/// 仅 UpdateArgs 使用（AddArgs 的「无定时」由缺省承载，20-api §2）
fn deserialize_opt_opt_u64<'de, D>(d: D) -> Result<Option<Option<u64>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(Some(Option::<u64>::deserialize(d)?))
}

#[derive(Deserialize)]
struct UpdateArgs {
    id: String,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    url: Option<String>,
    #[serde(default, deserialize_with = "deserialize_opt_opt_u64")]
    refresh_interval_sec: Option<Option<u64>>,
}
#[derive(Deserialize)]
struct RefreshArgs {
    #[serde(default)]
    id: Option<String>,
}

async fn dispatch_tool(
    ctx: &McpCtx,
    name: &str,
    arguments: Map<String, Value>,
) -> Result<Value, ToolFailure> {
    match name {
        "list_entries" => {
            // v0.5：无参数（include_deleted 随回收站移除，mcp-api.md §3.1 #1）
            let _ = arguments;
            let st = ctx.app.read_state();
            let entries: Vec<Value> = st
                .entries
                .iter()
                .map(|e| {
                    let mut m = json!({
                        "id": e.id,
                        "title": e.title,
                        "kind": e.kind,
                        "on": e.on,
                        "content_preview": e.content.chars().take(200).collect::<String>(),
                    });
                    let obj = m.as_object_mut().expect("json! object");
                    if let Some(url) = &e.url {
                        obj.insert("url".into(), json!(url));
                    }
                    if let Some(sec) = e.refresh_interval_sec {
                        obj.insert("refresh_interval_sec".into(), json!(sec));
                    }
                    if let Some(ms) = e.last_refresh_ms {
                        obj.insert("last_refresh_ms".into(), json!(ms));
                    }
                    m
                })
                .collect();
            Ok(json!({ "entries": entries }))
        }
        "set_entry_enabled" => {
            let a: EnableArgs = args_as(arguments)?;
            // MCP 路径恒 Overwrite（r5b-plan §2.3：调用方无法应答模态，覆写有
            // 备份兜底且响应显式回告）
            let report = ctx
                .app
                .toggle_entry(&a.id, a.enabled, crate::apply::ConflictPolicy::Overwrite)
                .await
                .map_err(terr)?;
            if !report.ok {
                return Err(terr(report.error.unwrap_or_else(|| "apply 失败".into())));
            }
            Ok(with_external_flag(
                json!({
                    "id": a.id,
                    "on": a.enabled,
                    "applied": true,
                    "applied_at_ms": crate::state::now_ms(),
                }),
                &report,
            ))
        }
        "get_entry_content" => {
            let a: IdArgs = args_as(arguments)?;
            let st = ctx.app.read_state();
            let Some(e) = st.entries.iter().find(|e| e.id == a.id) else {
                return Err(terr(format!("条目不存在: {}", a.id)));
            };
            let mut m = json!({ "id": e.id, "kind": e.kind, "content": e.content });
            let obj = m.as_object_mut().expect("json! object");
            if let Some(url) = &e.url {
                obj.insert("url".into(), json!(url));
            }
            Ok(m)
        }
        "set_entry_content" => {
            let a: ContentArgs = args_as(arguments)?;
            let report = ctx
                .app
                .set_entry_content(&a.id, a.content, crate::apply::ConflictPolicy::Overwrite)
                .await
                .map_err(terr)?;
            if !report.ok {
                return Err(terr(report.error.unwrap_or_else(|| "apply 失败".into())));
            }
            Ok(with_external_flag(json!({ "id": a.id, "applied": true }), &report))
        }
        "add_entry" => {
            let a: AddArgs = args_as(arguments)?;
            let kind = match a.kind.as_str() {
                "local" => EntryKind::Local,
                "remote" => EntryKind::Remote,
                other => return Err(terr(format!("kind 必须是 local|remote，收到 {other:?}"))),
            };
            let (entry, report) = ctx
                .app
                .add_entry(
                    a.title,
                    kind,
                    a.content,
                    a.url,
                    a.refresh_interval_sec,
                    false,
                    crate::apply::ConflictPolicy::Overwrite,
                )
                .await
                .map_err(terr)?;
            Ok(with_external_flag(
                json!({ "id": entry.id, "on": entry.on }),
                &report,
            ))
        }
        "delete_entry" => {
            let a: IdArgs = args_as(arguments)?;
            let report = ctx
                .app
                .delete_entry(&a.id, crate::apply::ConflictPolicy::Overwrite)
                .await
                .map_err(terr)?;
            if !report.ok {
                return Err(terr(report.error.unwrap_or_else(|| "apply 失败".into())));
            }
            Ok(with_external_flag(json!({ "deleted": true }), &report))
        }
        "resolve_hostnames" => {
            let a: ResolveArgs = args_as(arguments)?;
            // 「至少 1 个」校验留在 mcp 层（共享层对空输入返回空 Vec——GUI 空
            // 映射不走 RPC 错误语义，r5b-plan §3.1）；空数组违反 schema
            // minItems:1 → schema 级不符走 -32602 而非 isError（mcp-api.md §4）
            if a.hostnames.is_empty() {
                return Err(ToolFailure::Rpc(RpcError::new(
                    -32602,
                    "Invalid params: hostnames 至少提供 1 个",
                )));
            }
            // 去重 + 上限 50 + 并发解析 + 5s 超时全在共享层（resolve.rs，
            // 2026-11-16 R5b 抽取；系统解析器尊重 hosts 文件）。
            // 解析失败是数据不是调用失败 → 不 isError（mcp-api.md §3 工具表）
            let outcomes = crate::resolve::resolve_hostnames(a.hostnames).await;
            let results: Vec<Value> = outcomes
                .into_iter()
                .map(|o| match o.error {
                    Some(e) => json!({ "hostname": o.hostname, "error": e }),
                    None => json!({ "hostname": o.hostname, "ips": o.ips }),
                })
                .collect();
            Ok(json!({ "results": results }))
        }
        "update_entry" => {
            let a: UpdateArgs = args_as(arguments)?;
            let report = ctx
                .app
                .update_entry(
                    &a.id,
                    a.title,
                    a.url,
                    a.refresh_interval_sec,
                    crate::apply::ConflictPolicy::Overwrite,
                )
                .await
                .map_err(terr)?;
            if !report.ok {
                return Err(terr(report.error.unwrap_or_else(|| "apply 失败".into())));
            }
            Ok(with_external_flag(json!({ "id": a.id, "applied": true }), &report))
        }
        "refresh_remote" => {
            let a: RefreshArgs = args_as(arguments)?;
            let client = ctx.client.clone();
            // 带 id 与无 id 两条路径都要在内容变化时 apply（评审 P0 修复：
            // 原带 id 分支漏 apply，config 与系统 hosts 脱节）；MCP 恒 Overwrite。
            // apply 段失败不再被吞（r5b-plan §2.3 决议 4）：缓存已更新但未应用的
            // 条目移入 failed，让调用方 LLM 看到真实状态
            let mut refreshed = Vec::new();
            let mut failed: Vec<(String, String)> = Vec::new();
            match &a.id {
                Some(id) => {
                    match remote::refresh_entry_and_apply(&ctx.app, &client, id, crate::apply::ConflictPolicy::Overwrite).await
                    {
                        Ok(outcome) => match outcome.apply_error {
                            None => refreshed.push(id.clone()),
                            Some(e) => failed.push((id.clone(), format!("缓存已更新但未应用: {e}"))),
                        },
                        Err(e) => failed.push((id.clone(), e)),
                    }
                }
                None => {
                    let result = remote::refresh_all(&ctx.app, &client, crate::apply::ConflictPolicy::Overwrite).await;
                    for (id, apply_err) in result.refreshed {
                        match apply_err {
                            None => refreshed.push(id),
                            Some(e) => failed.push((id, format!("缓存已更新但未应用: {e}"))),
                        }
                    }
                    failed.extend(result.failed);
                }
            }
            if !failed.is_empty() {
                let failed_json: Vec<Value> = failed
                    .iter()
                    .map(|(id, err)| json!({ "id": id, "error": err }))
                    .collect();
                Err(ToolFailure::Tool(json!({
                    "error": "部分条目刷新失败",
                    "refreshed": refreshed,
                    "failed": failed_json,
                })))
            } else {
                Ok(json!({ "refreshed": refreshed, "failed": [] }))
            }
        }
        "get_system_hosts" => {
            let path = store::hosts_path();
            let raw = tokio::task::spawn_blocking(move || std::fs::read(&path))
                .await
                .map_err(|e| terr(format!("读取系统 hosts 任务失败: {e}")))?
                .map_err(|e| terr(format!("读取系统 hosts 失败: {e}")))?;
            Ok(json!({
                "path": store::hosts_path().display().to_string(),
                "content": String::from_utf8_lossy(&raw),
            }))
        }
        "apply_hosts" => {
            // MCP 恒 Overwrite（r5b-plan §2.3）：冲突照常覆写并以
            // external_block_overwritten 显式回告
            let report = ctx
                .app
                .apply_now_policy(crate::apply::ConflictPolicy::Overwrite)
                .await;
            if !report.ok {
                return Err(terr(report.error.unwrap_or_else(|| "apply 失败".into())));
            }
            Ok(with_external_flag(
                json!({
                    "bytes_written": report.bytes_written,
                    "backup_path": report.backup_path,
                    "legacy_stripped": report.legacy_stripped,
                    "invalid_lines": report.invalid_lines,
                }),
                &report,
            ))
        }
        // 官方规范将 Unknown tools 归为 Protocol Errors（工具未执行，不产生
        // isError 结果）：走 -32602 而非 isError（mcp-api.md §4，2026-11-14 修订）
        other => Err(ToolFailure::Rpc(RpcError::new(
            -32602,
            &format!("Unknown tool: {other}"),
        ))),
    }
}

// ---------------------------------------------------------------------------
// 工具定义（tools/list，schema 与 mcp-api.md §3 一致）
// ---------------------------------------------------------------------------

fn tool_definitions() -> Vec<Value> {
    // ToolAnnotations 按官方字段语义（2025-06-18，全部为 hint）：
    // readOnly=true 不改环境；destructive=false 仅可逆/覆盖式更新，true 才标记
    // 删除类；idempotent=true 同参重复调用无额外副作用；openWorld=true 会访问
    // 外部实体。hint 组合与官方 filesystem server 的先例一致：覆盖类更新
    // destructive=false + idempotent=true，删除类 destructive=true。
    vec![
        tool(
            "list_entries",
            "List hosts entries",
            "List all hosts entries managed by this app. Returns {\"entries\":[{\"id\",\"title\",\"kind\":\"local\"|\"remote\",\"on\",\"url?\",\"refresh_interval_sec?\",\"content_preview\",\"last_refresh_ms?\"}]} where content_preview is the first 200 characters of the entry body. Read-only; call this first - all entry-addressing tools take the returned id.",
            annotations(true, false, true, false),
            json!({ "type": "object", "additionalProperties": false }),
        ),
        tool(
            "set_entry_enabled",
            "Enable or disable a hosts entry",
            "Enable (enabled=true) or disable (enabled=false) one entry by id. On success the config is persisted and the managed block is automatically re-applied to the system hosts file (with backup), so disabled mappings disappear immediately. If the managed block was changed outside this app since the last write, this call overwrites those external changes (the previous content is kept in hosts.bak) and the response carries \"external_block_overwritten\": true. Returns {\"id\",\"on\",\"applied\":true,\"applied_at_ms\"}. Fails with isError when the id does not exist or the hosts write or config persistence fails (the error names the cause).",
            annotations(false, false, true, false),
            json!({
                "type": "object",
                "required": ["id", "enabled"],
                "properties": {
                    "id": { "type": "string", "description": "Entry id as returned by list_entries" },
                    "enabled": { "type": "boolean", "description": "true = include this entry in the rendered hosts block, false = exclude it" }
                }
            }),
        ),
        tool(
            "get_entry_content",
            "Get entry content",
            "Read the full body of one entry by id. For remote entries this is the cached content from the last successful refresh - a read-only snapshot; to update it use refresh_remote, never set_entry_content. Returns {\"id\",\"kind\",\"content\",\"url?\"}. Fails with isError when the id does not exist.",
            annotations(true, false, true, false),
            json!({
                "type": "object",
                "required": ["id"],
                "properties": {
                    "id": { "type": "string", "description": "Entry id as returned by list_entries" }
                }
            }),
        ),
        tool(
            "set_entry_content",
            "Set local entry content",
            "Replace the body of a local entry with new hosts lines and automatically apply them to the system hosts file. Only local entries are writable; remote entries return isError pointing to refresh_remote. If the managed block was changed outside this app since the last write, this call overwrites those external changes (the previous content is kept in hosts.bak) and the response carries \"external_block_overwritten\": true. Returns {\"id\",\"applied\":true}. Fails with isError when the id does not exist, the entry is remote, or the hosts write or config persistence fails.",
            annotations(false, false, true, false),
            json!({
                "type": "object",
                "required": ["id", "content"],
                "properties": {
                    "id": { "type": "string", "description": "Local entry id as returned by list_entries" },
                    "content": { "type": "string", "description": "Full hosts-lines body for this entry, e.g. \"127.0.0.1 dev.local\"; existing content is replaced entirely" }
                }
            }),
        ),
        tool(
            "add_entry",
            "Add a hosts entry",
            "Create a new entry; it always starts disabled (on=false), so existing system hosts content is unchanged until you enable it (unless this is the first entry: the managed marker block itself gets created). kind=local should provide content (hosts lines); kind=remote requires an http/https url and may set refresh_interval_sec (60-31536000 seconds, i.e. up to 365 days; if omitted the entry has no recurring refresh schedule - it is fetched once shortly after creation, then only via refresh_remote). No content is fetched synchronously during creation. The managed block is re-applied after creation; if it was changed outside this app since the last write, this call overwrites those external changes (the previous content is kept in hosts.bak) and the response carries \"external_block_overwritten\": true. Returns {\"id\",\"on\":false}; the id is a generated UUID needed by all other tools. Fails with isError on empty title, missing/invalid remote url, or interval outside 60-31536000. If the call returns isError, the entry may already be partially written - verify via list_entries before retrying to avoid duplicates.",
            annotations(false, false, false, false),
            json!({
                "type": "object",
                "required": ["title", "kind"],
                "properties": {
                    "title": { "type": "string", "description": "Display name of the entry, non-empty" },
                    "kind": { "type": "string", "enum": ["local", "remote"], "description": "local = hand-written hosts lines, remote = fetched periodically from url" },
                    "content": { "type": "string", "description": "Initial body for local entries (hosts lines)" },
                    "url": { "type": "string", "description": "Fetch url for remote entries, must start with http:// or https://" },
                    "refresh_interval_sec": { "type": "integer", "minimum": 60, "maximum": 31536000, "description": "Remote refresh interval in seconds, >=60, <=31536000 (365 days); omit for no recurring schedule" }
                }
            }),
        ),
        tool(
            "delete_entry",
            "Delete a hosts entry",
            "Physically delete one entry by id and automatically re-apply the removal to the system hosts file. The deletion is irreversible (no trashcan; rolling hosts backups exist as a safety net). If the managed block was changed outside this app since the last write, this call overwrites those external changes (the previous content is kept in hosts.bak) and the response carries \"external_block_overwritten\": true. Repeating the call on the same id fails because the entry no longer exists. Returns {\"deleted\":true}. Fails with isError when the id does not exist or the hosts write or config persistence fails.",
            annotations(false, true, false, false),
            json!({
                "type": "object",
                "required": ["id"],
                "properties": {
                    "id": { "type": "string", "description": "Entry id as returned by list_entries" }
                }
            }),
        ),
        tool(
            "resolve_hostnames",
            "Resolve hostnames via system DNS",
            "Resolve hostnames to IP addresses using the system resolver, which honors the hosts file - so this verifies that a hosts mapping actually took effect after changes. Returns {\"results\":[{\"hostname\",\"ips\":[...]}]} per hostname; unresolved hostnames carry an \"error\" field in their result (data outcome, not a call failure - isError stays false). Up to 50 unique hostnames, resolved concurrently, each with a 5s timeout. Read-only.",
            annotations(true, false, true, true),
            json!({
                "type": "object",
                "required": ["hostnames"],
                "properties": {
                    "hostnames": { "type": "array", "items": { "type": "string" }, "minItems": 1, "maxItems": 50, "description": "Hostnames to resolve (1-50, deduplicated); e.g. [\"dev.local\"]" }
                }
            }),
        ),
        tool(
            "refresh_remote",
            "Refresh remote entries",
            "Fetch current content of remote entries from their urls and update the cached bodies. Omit id to refresh all remote entries, or pass one id. The system hosts file is re-applied only when some fetched content actually changed; if that re-apply finds the managed block changed outside this app since the last write, the external changes are overwritten (the previous content is kept in hosts.bak). Returns {\"refreshed\":[ids],\"failed\":[]}; when any entry fails, the whole result is isError and failed lists {\"id\",\"error\"} per failing entry while refreshed entries still take effect. Each fetch is capped at 10MB with a 30s timeout.",
            annotations(false, false, true, true),
            json!({
                "type": "object",
                "properties": {
                    "id": { "type": "string", "description": "Remote entry id to refresh; omit to refresh all remote entries" }
                }
            }),
        ),
        tool(
            "get_system_hosts",
            "Get system hosts file",
            "Read the current Windows system hosts file verbatim, including all content outside this app's managed marker block (which belongs to other software and the OS). Returns {\"path\",\"content\"}. Read-only; fails with isError when the file cannot be read. Bytes that are not valid UTF-8 are replaced with U+FFFD rather than causing an error.",
            annotations(true, false, true, false),
            json!({ "type": "object", "additionalProperties": false }),
        ),
        tool(
            "apply_hosts",
            "Force apply to system hosts",
            "Force-render all enabled entries and write the managed block to the system hosts file now, with backup and (per settings) ipconfig /flushdns. Normally unnecessary because every write tool already applies automatically; use it to verify the write path or to re-assert the managed block. If the managed block was changed outside this app since the last write, this call overwrites those external changes (the previous content is kept in hosts.bak) and the response carries \"external_block_overwritten\": true. Returns {\"bytes_written\",\"backup_path\",\"legacy_stripped\",\"invalid_lines\"} where invalid_lines counts lines in the resulting file that do not look like valid IP + hostname mappings (informational only). Fails with isError when the write fails.",
            annotations(false, false, true, false),
            json!({ "type": "object", "additionalProperties": false }),
        ),
        tool(
            "update_entry",
            "Update entry settings",
            "Partial update of one entry's settings: only the provided fields change. title works for both local and remote entries. url and refresh_interval_sec apply to remote entries only (passing them for a local entry is an error, a null refresh_interval_sec included); url must start with http:// or https:// and interval must be 60-31536000 seconds (365 days max); changing the url clears last_refresh_ms so the new address is re-fetched shortly. refresh_interval_sec is three-state: omit it to leave the interval unchanged, pass null to clear it (turns auto-refresh off, same as the GUI preset \"off\"), or pass a number in 60-31536000 to set it. Persists config and re-applies as usual (hosts content itself is unchanged until the next refresh for remote entries); if the managed block was changed outside this app since the last write, this call overwrites those external changes (the previous content is kept in hosts.bak) and the response carries \"external_block_overwritten\": true. Returns {\"id\",\"applied\":true}. Fails with isError on empty/blank title, invalid url/interval, non-remote id for url/interval, missing id, or config persistence failure. If the call returns isError, the entry may already be partially written - verify via list_entries before retrying to avoid duplicates.",
            annotations(false, false, true, false),
            json!({
                "type": "object",
                "required": ["id"],
                "properties": {
                    "id": { "type": "string", "description": "Entry id as returned by list_entries" },
                    "title": { "type": "string", "description": "New display name, non-empty (applies to both local and remote entries)" },
                    "url": { "type": "string", "description": "New fetch url for remote entries, must start with http:// or https://" },
                    "refresh_interval_sec": { "type": ["integer", "null"], "minimum": 60, "maximum": 31536000, "description": "New refresh interval in seconds for remote entries, >=60, <=31536000 (365 days); null clears the interval (turns auto-refresh off); omit to leave unchanged" }
                }
            }),
        ),
    ]
}

/// ToolAnnotations（官方 2025-06-18 字段，全部为 hint 而非保证）
fn annotations(read_only: bool, destructive: bool, idempotent: bool, open_world: bool) -> Value {
    json!({
        "readOnlyHint": read_only,
        "destructiveHint": destructive,
        "idempotentHint": idempotent,
        "openWorldHint": open_world,
    })
}

fn tool(
    name: &str,
    title: &str,
    description: &str,
    annotations: Value,
    input_schema: Value,
) -> Value {
    json!({
        "name": name,
        "title": title,
        "description": description,
        "annotations": annotations,
        "inputSchema": input_schema,
    })
}

// ---------------------------------------------------------------------------
// 生命周期 supervisor（settings 驱动热重启）
// ---------------------------------------------------------------------------

struct McpServer {
    port: u16,
    shutdown_tx: tokio::sync::oneshot::Sender<()>,
    join: tokio::task::JoinHandle<()>,
}

impl McpServer {
    async fn start(ctx: Arc<McpCtx>, port: u16) -> anyhow::Result<Self> {
        let addr = format!("127.0.0.1:{port}");
        let listener = tokio::net::TcpListener::bind(&addr)
            .await
            .map_err(|e| anyhow::anyhow!("绑定 {addr} 失败: {e}"))?;
        let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
        let router = router(ctx.clone());
        let join = tokio::spawn(async move {
            if let Err(e) = axum::serve(listener, router)
                .with_graceful_shutdown(async {
                    let _ = shutdown_rx.await;
                })
                .await
            {
                error!("MCP server 异常退出: {e}");
            }
        });
        info!("MCP server 已启动: http://{addr}/mcp");
        Ok(Self {
            port,
            shutdown_tx,
            join,
        })
    }

    async fn shutdown(self) {
        let _ = self.shutdown_tx.send(());
        let _ = self.join.await;
        info!("MCP server（端口 {}）已停止", self.port);
    }
}

/// settings → server 状态的调和循环：关=不监听；改端口=旧 listener 关闭后按新端口重启。
/// 绑定失败（端口被占）→ `mcp_status.error` 显式可见 + 每 5s 自动重试（AGENTS.md §4.4）。
/// **经 `app.tokio`（handle）spawn 而非裸 `tokio::spawn`**：本函数在 main.rs 启动序
/// 的同步环境调用（彼时不在 runtime 上下文内，裸调必 panic「no reactor running」；
/// 2026-11-14 修复 v0.1.0 起的启动必死 bug，测试见 t_spawn_supervisor_no_runtime_ctx）。
pub fn spawn_supervisor(app: App, mut rx: tokio::sync::watch::Receiver<Settings>) {
    let ctx = Arc::new(McpCtx {
        client: app.client.clone(),
        app: app.clone(),
    });
    let handle = app.tokio.clone();
    handle.spawn(async move {
        let mut running: Option<McpServer> = None;
        loop {
            let (enabled, port) = {
                let s = rx.borrow().clone();
                (s.mcp_enabled, s.mcp_port)
            };
            // 关闭不合预期的 server
            if let Some(srv) = running.take() {
                if !enabled || srv.port != port {
                    srv.shutdown().await;
                } else {
                    running = Some(srv); // 端口没变，复用
                }
            }
            // 启动需要的 server
            let mut bind_error: Option<String> = None;
            if enabled && running.is_none() {
                match McpServer::start(ctx.clone(), port).await {
                    Ok(srv) => running = Some(srv),
                    Err(e) => {
                        error!("MCP server 启动失败: {e:#}");
                        bind_error = Some(format!("{e:#}"));
                    }
                }
            }
            {
                let mut st = app.write_state();
                st.mcp_status = McpStatus {
                    running: running.is_some(),
                    port,
                    error: bind_error.clone(),
                };
            }
            app.waker.wake();
            // 绑定失败 → 5s 后重试；否则等 settings 变化（sender 丢弃 = 进程退出）
            if bind_error.is_some() {
                match tokio::time::timeout(std::time::Duration::from_secs(5), rx.changed()).await {
                    Ok(Ok(())) => {}
                    Ok(Err(_)) => break,
                    Err(_) => {} // 超时重试
                }
            } else if rx.changed().await.is_err() {
                break;
            }
        }
        if let Some(srv) = running.take() {
            srv.shutdown().await;
        }
    });
}

// ---------------------------------------------------------------------------
// 单测（mcp-api.md §7 清单）：直接打 router（tower oneshot）。共享环境经
// testutil 重定向到临时目录，flushdns 关闭，apply 真实落盘到临时 hosts。
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::{Config, Entry, Settings};
    use crate::testutil;
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use tower::ServiceExt;

    fn test_entry(id: &str, title: &str, kind: EntryKind, on: bool, content: &str) -> Entry {
        Entry {
            id: id.to_string(),
            title: title.to_string(),
            kind,
            on,
            content: content.to_string(),
            url: None,
            refresh_interval_sec: None,
            last_refresh_ms: None,
            deleted_at_ms: None,
            last_refresh_error: None,
        }
    }

    /// 带条目的测试 App（flushdns 关闭，避免测试触发 ipconfig）
    fn test_app(entries: Vec<Entry>) -> App {
        testutil::test_root();
        let settings = Settings {
            flush_dns_after_apply: false,
            ..Default::default()
        };
        let config = Config {
            version: 1,
            entries,
            settings: settings.clone(),
        };
        let (tx, _rx) = tokio::sync::watch::channel(settings);
        App::new(
            config,
            tokio::runtime::Handle::current(),
            tx,
            crate::remote::new_client(),
        )
    }

    fn router_for(app: &App) -> Router {
        router(Arc::new(McpCtx {
            app: app.clone(),
            client: app.client.clone(),
        }))
    }

    async fn call(router: &Router, body: &str) -> (StatusCode, Value) {
        let resp = router
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/mcp")
                    .header("content-type", "application/json")
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        (status, value)
    }

    async fn call_tool(router: &Router, name: &str, args: Value) -> (StatusCode, Value) {
        let body = json!({
            "jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": { "name": name, "arguments": args }
        });
        call(router, &body.to_string()).await
    }

    /// 从 tools/call 响应中取出业务 JSON（text 内容）与 isError
    fn tool_payload(v: &Value) -> (bool, Value) {
        let result = v.get("result").expect("tools/call must return result");
        let is_error = result
            .get("isError")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let text = result["content"][0]["text"].as_str().expect("text content");
        (is_error, serde_json::from_str(text).expect("text is JSON"))
    }

    #[tokio::test]
    async fn t_initialize_echo() {
        let app = test_app(vec![]);
        let r = router_for(&app);
        // 版本协商：server 仅支持 2025-06-18，请求其他版本也回 2025-06-18
        // （2026-11-14 修订：原实现盲目回显任意版本，违反官方 lifecycle MUST）
        let (status, v) = call(&r, r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26"}}"#).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(v["result"]["protocolVersion"], PROTOCOL_VERSION);
        assert_eq!(v["result"]["serverInfo"]["name"], "rust-switchhosts");
        assert_eq!(
            v["result"]["serverInfo"]["version"],
            env!("CARGO_PKG_VERSION")
        );
        // 官方规范：serverInfo.title（展示名）与 instructions（给模型的提示）
        assert_eq!(v["result"]["serverInfo"]["title"], "Rust SwitchHosts");
        let instructions = v["result"]["instructions"]
            .as_str()
            .expect("instructions 存在");
        assert!(
            instructions.contains("list_entries"),
            "instructions 引导先拿 id"
        );
        assert!(instructions.contains("refresh_remote"));
        // 请求支持的版本 → 一致；未给版本 → 缺省
        let (_, v) = call(&r, r#"{"jsonrpc":"2.0","id":2,"method":"initialize","params":{"protocolVersion":"2025-06-18"}}"#).await;
        assert_eq!(v["result"]["protocolVersion"], PROTOCOL_VERSION);
        let (_, v) = call(&r, r#"{"jsonrpc":"2.0","id":3,"method":"initialize"}"#).await;
        assert_eq!(v["result"]["protocolVersion"], PROTOCOL_VERSION);
        assert_eq!(v["result"]["capabilities"]["tools"]["listChanged"], false);
        assert!(v["result"]["instructions"].is_string());
    }

    #[tokio::test]
    async fn t_tools_list_schema() {
        let app = test_app(vec![]);
        let r = router_for(&app);
        let (_, v) = call(&r, r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#).await;
        let tools = v["result"]["tools"].as_array().expect("tools array");
        assert_eq!(tools.len(), 11, "mcp-api.md §3 工具清单（v0.5 11 工具）");
        let names: Vec<&str> = tools.iter().filter_map(|t| t["name"].as_str()).collect();
        for expected in [
            "list_entries",
            "set_entry_enabled",
            "get_entry_content",
            "set_entry_content",
            "add_entry",
            "delete_entry",
            "resolve_hostnames",
            "refresh_remote",
            "get_system_hosts",
            "apply_hosts",
            "update_entry",
        ] {
            assert!(names.contains(&expected), "missing tool {expected}");
        }
        assert!(!names.contains(&"restore_entry"), "v0.5 移除 restore_entry");

        // 官方规范合规性：SEP-986 命名字符集 / title+annotations 必备 /
        // 每工具四项 hint / 描述非空
        for t in tools {
            let name = t["name"].as_str().unwrap();
            assert!(
                name.chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-' || c == '.')
                    && (1..=64).contains(&name.chars().count()),
                "工具名 {name} 违反 SEP-986 字符集/长度"
            );
            assert!(
                t["title"].is_string() && !t["title"].as_str().unwrap().is_empty(),
                "{name} 缺 title"
            );
            assert!(
                t["description"].as_str().unwrap_or("").len() >= 40,
                "{name} 描述过短"
            );
            let a = &t["annotations"];
            for field in [
                "readOnlyHint",
                "destructiveHint",
                "idempotentHint",
                "openWorldHint",
            ] {
                assert!(a[field].is_boolean(), "{name} 缺 annotations.{field}");
            }
            // inputSchema 必为 object
            assert_eq!(
                t["inputSchema"]["type"], "object",
                "{name} inputSchema 须为 object"
            );
        }
        // 只读三件套 readOnlyHint=true（resolve_hostnames 读取解析结果也是只读）
        for n in [
            "list_entries",
            "get_entry_content",
            "get_system_hosts",
            "resolve_hostnames",
        ] {
            let t = tools.iter().find(|t| t["name"] == n).unwrap();
            assert_eq!(
                t["annotations"]["readOnlyHint"],
                json!(true),
                "{n} 应为只读"
            );
        }
        // 写操作 readOnlyHint=false；删除唯一 destructiveHint=true；openWorld=true：refresh_remote + resolve_hostnames
        let an = |n: &str| tools.iter().find(|t| t["name"] == n).unwrap()["annotations"].clone();
        assert_eq!(an("delete_entry")["destructiveHint"], json!(true));
        assert_eq!(an("set_entry_enabled")["destructiveHint"], json!(false));
        assert_eq!(an("refresh_remote")["openWorldHint"], json!(true));
        assert_eq!(
            an("resolve_hostnames")["openWorldHint"],
            json!(true),
            "DNS 触达外部世界"
        );
        for n in [
            "list_entries",
            "set_entry_enabled",
            "delete_entry",
            "apply_hosts",
            "get_entry_content",
        ] {
            assert_eq!(an(n)["openWorldHint"], json!(false), "{n} 不访问外部世界");
        }
        // idempotentHint 逐值断言：delete_entry=false（重复删除报不存在）、add_entry=false（重复新增）
        for n in [
            "set_entry_enabled",
            "set_entry_content",
            "refresh_remote",
            "apply_hosts",
            "update_entry",
            "resolve_hostnames",
        ] {
            assert_eq!(an(n)["idempotentHint"], json!(true), "{n} 应幂等");
        }
        for n in ["add_entry", "delete_entry"] {
            assert_eq!(
                an(n)["idempotentHint"],
                json!(false),
                "{n} 非幂等（重复调用有错误或副作用）"
            );
        }
        // 无参数工具 schema = 官方推荐形式（2026-07-28 spec：{type:object, additionalProperties:false}）
        for n in ["list_entries", "get_system_hosts", "apply_hosts"] {
            let t = tools.iter().find(|t| t["name"] == n).unwrap();
            assert_eq!(
                t["inputSchema"],
                json!({"type":"object","additionalProperties":false}),
                "{n} 无参 schema"
            );
        }

        // 关键 inputSchema 校验
        let by_name = |n: &str| tools.iter().find(|t| t["name"] == n).unwrap();
        assert_eq!(
            by_name("set_entry_enabled")["inputSchema"]["required"],
            json!(["id", "enabled"])
        );
        assert_eq!(
            by_name("add_entry")["inputSchema"]["properties"]["kind"]["enum"],
            json!(["local", "remote"])
        );
        // required 数组逐一覆盖（与 dispatch 的 args_as 必填字段一一对应）
        assert_eq!(
            by_name("get_entry_content")["inputSchema"]["required"],
            json!(["id"])
        );
        assert_eq!(
            by_name("set_entry_content")["inputSchema"]["required"],
            json!(["id", "content"])
        );
        assert_eq!(
            by_name("delete_entry")["inputSchema"]["required"],
            json!(["id"])
        );
        // v0.5：delete_entry 无 permanent 参数（物理删除，mcp-api.md §3.1 #6）
        assert!(
            by_name("delete_entry")["inputSchema"]["properties"]
                .get("permanent")
                .is_none(),
            "delete_entry 不再接受 permanent"
        );
        assert_eq!(
            by_name("update_entry")["inputSchema"]["required"],
            json!(["id"])
        );
        assert_eq!(
            by_name("resolve_hostnames")["inputSchema"]["required"],
            json!(["hostnames"])
        );
        // resolve_hostnames 数组约束（feature-pack-v0.2.md §2.7）
        let hn = by_name("resolve_hostnames")["inputSchema"]["properties"]["hostnames"].clone();
        assert_eq!(hn["type"], "array");
        assert_eq!(hn["minItems"], json!(1));
        assert_eq!(hn["maxItems"], json!(50));
        // update_entry interval 在 schema 层是三态 ["integer","null"] + minimum:60
        // （null=清空通道，ue-feedback-chain 20-api §4 #1；与 state 层校验一致）
        let interval =
            by_name("update_entry")["inputSchema"]["properties"]["refresh_interval_sec"].clone();
        assert_eq!(interval["type"], json!(["integer", "null"]));
        assert_eq!(interval["minimum"], json!(60));
        // 上限（2026-11-20 代码质量加固批）：>365 天在 state 层拒绝（isError），
        // schema 声明 maximum 供合规客户端自查自纠
        assert_eq!(interval["maximum"], json!(31536000));
        // A3 schema 断言：属性 description 与工具 description 均带三态语义句，
        // 且「无 null 通道」旧限制声明不残留（悬挂声明清零）
        assert!(
            interval["description"]
                .as_str()
                .unwrap()
                .contains("null clears the interval"),
            "update_entry schema 属性 description 应带 null 清空语义"
        );
        let upd_desc = by_name("update_entry")["description"].as_str().unwrap();
        assert!(
            !upd_desc.contains("no null channel"),
            "update_entry description 不应残留「无 null 通道」旧限制声明"
        );
        assert!(
            upd_desc.contains("pass null to clear"),
            "update_entry description 应带三态语义句（null clears）"
        );
        let interval =
            by_name("add_entry")["inputSchema"]["properties"]["refresh_interval_sec"].clone();
        assert_eq!(interval["type"], "integer");
        assert_eq!(interval["minimum"], json!(60));
        assert_eq!(interval["maximum"], json!(31536000));
        // M6（canonical-consistency-fixes）：写工具可能非原子（部分写入后才失败），
        // add_entry/update_entry description 尾带重试防重提示句（§4 语义上收进
        // LLM 唯一可见面）
        for n in ["add_entry", "update_entry"] {
            let d = by_name(n)["description"].as_str().unwrap();
            assert!(
                d.contains("partially written"),
                "{n} description 应带非原子性提示（partially written）"
            );
            assert!(
                d.contains("avoid duplicates"),
                "{n} description 应带重试防重动机（avoid duplicates）"
            );
        }
        // 带参工具属性都要有 description（官方示例全部带）
        for n in [
            "set_entry_enabled",
            "get_entry_content",
            "set_entry_content",
            "add_entry",
            "delete_entry",
            "resolve_hostnames",
            "refresh_remote",
            "update_entry",
        ] {
            let props = by_name(n)["inputSchema"]["properties"].as_object().unwrap();
            for (pname, p) in props {
                assert!(
                    p["description"].is_string(),
                    "{n}.{pname} 缺参数 description"
                );
            }
        }
    }

    #[tokio::test]
    async fn t_call_dispatch_and_apply_chain() {
        let _g = testutil::io_lock();
        testutil::write_hosts("# head\n127.0.0.1 keep.local\n");
        let entries = vec![
            test_entry("l1", "dev", EntryKind::Local, false, "127.0.0.1 dev.local"),
            test_entry("r1", "remote-a", EntryKind::Remote, false, ""),
        ];
        let app = test_app(entries);
        let r = router_for(&app);

        // list_entries
        let (s, v) = call_tool(&r, "list_entries", json!({})).await;
        assert_eq!(s, StatusCode::OK);
        let (is_err, payload) = tool_payload(&v);
        assert!(!is_err);
        assert_eq!(payload["entries"].as_array().unwrap().len(), 2);
        assert_eq!(
            payload["entries"][0]["content_preview"],
            "127.0.0.1 dev.local"
        );

        // set_entry_enabled → apply → 系统 hosts 收敛为自有区块
        let (s, v) = call_tool(
            &r,
            "set_entry_enabled",
            json!({"id": "l1", "enabled": true}),
        )
        .await;
        assert_eq!(s, StatusCode::OK);
        let (is_err, payload) = tool_payload(&v);
        assert!(!is_err);
        assert_eq!(payload["on"], true);
        assert_eq!(payload["applied"], true);
        let hosts = testutil::read_hosts();
        assert!(
            hosts.contains(crate::hosts::MANAGED_START)
                && hosts.contains(crate::hosts::MANAGED_END)
        );
        assert!(hosts.contains("127.0.0.1 dev.local"));
        assert!(hosts.contains("127.0.0.1 keep.local"), "区块外保真");

        // get_entry_content
        let (_, v) = call_tool(&r, "get_entry_content", json!({"id": "l1"})).await;
        let (is_err, payload) = tool_payload(&v);
        assert!(!is_err);
        assert_eq!(payload["kind"], "local");
        assert_eq!(payload["content"], "127.0.0.1 dev.local");

        // set_entry_content → 自动 apply
        let (_, v) = call_tool(
            &r,
            "set_entry_content",
            json!({"id": "l1", "content": "127.0.0.2 dev2.local"}),
        )
        .await;
        let (is_err, _) = tool_payload(&v);
        assert!(!is_err);
        assert!(testutil::read_hosts().contains("127.0.0.2 dev2.local"));

        // update_entry（部分更新：url+interval；合法）
        let (_, v) = call_tool(
            &r,
            "update_entry",
            json!({"id": "r1", "url": "http://example.test/hosts", "refresh_interval_sec": 600}),
        )
        .await;
        let (is_err, _) = tool_payload(&v);
        assert!(!is_err);

        // update_entry（非法 url / 间隔）→ isError（state 层单点校验）
        let (_, v) = call_tool(
            &r,
            "update_entry",
            json!({"id": "r1", "url": "ftp://bad", "refresh_interval_sec": 600}),
        )
        .await;
        let (is_err, payload) = tool_payload(&v);
        assert!(is_err, "非法 url 必须 isError");
        assert!(payload["error"].as_str().unwrap().contains("http"));
        let (_, v) = call_tool(
            &r,
            "update_entry",
            json!({"id": "r1", "url": "http://ok.test/h", "refresh_interval_sec": 30}),
        )
        .await;
        let (is_err, payload) = tool_payload(&v);
        assert!(is_err, "间隔 <60 必须 isError");
        assert!(payload["error"].as_str().unwrap().contains("60"));

        // update_entry（title 部分更新：local 条目也生效；url 字段对 local → isError）
        let (_, v) = call_tool(&r, "update_entry", json!({"id": "l1", "title": "renamed"})).await;
        let (is_err, _) = tool_payload(&v);
        assert!(!is_err, "title 部分更新合法");
        assert!(testutil::read_hosts().contains("[renamed]"), "标题进区块头");
        let (_, v) = call_tool(
            &r,
            "update_entry",
            json!({"id": "l1", "url": "http://x.test/h"}),
        )
        .await;
        let (is_err, payload) = tool_payload(&v);
        assert!(is_err, "local 条目传 url 必须 isError");
        assert!(payload["error"].as_str().unwrap().contains("remote"));

        // add_entry（remote 合法）
        let (_, v) = call_tool(
            &r,
            "add_entry",
            json!({"title": "new", "kind": "remote", "url": "http://127.0.0.1:1/x", "refresh_interval_sec": 300}),
        )
        .await;
        let (is_err, payload) = tool_payload(&v);
        assert!(!is_err);
        assert_eq!(payload["on"], false, "新建条目默认 off");
        let new_id = payload["id"].as_str().unwrap().to_string();

        // add_entry（remote 非法 url）→ isError
        let (_, v) = call_tool(&r, "add_entry", json!({"title": "bad", "kind": "remote"})).await;
        let (is_err, payload) = tool_payload(&v);
        assert!(is_err);
        assert!(payload["error"].as_str().unwrap().contains("http"));

        // delete_entry
        let (_, v) = call_tool(&r, "delete_entry", json!({"id": new_id})).await;
        let (is_err, payload) = tool_payload(&v);
        assert!(!is_err);
        assert_eq!(payload["deleted"], true);

        // get_system_hosts
        let (_, v) = call_tool(&r, "get_system_hosts", json!({})).await;
        let (is_err, payload) = tool_payload(&v);
        assert!(!is_err);
        assert!(payload["content"].as_str().unwrap().contains("keep.local"));

        // apply_hosts（幂等重放）
        let before = testutil::read_hosts();
        let (_, v) = call_tool(&r, "apply_hosts", json!({})).await;
        let (is_err, payload) = tool_payload(&v);
        assert!(!is_err);
        assert!(payload["bytes_written"].as_u64().unwrap() > 0);
        assert_eq!(testutil::read_hosts(), before, "apply 幂等");

        // 备份存在
        assert!(crate::store::config_dir().join("hosts.bak").exists());
        assert!(crate::store::config_dir().join("hosts.bak-first").exists());
    }

    /// update_entry refresh_interval_sec 三态端到端（ue-feedback-chain A3，20-api
    /// §4 #5）：数字 → 设置；缺省 → 不动（MCP 老客户端零变化，20-api §5）；null →
    /// 清空（手写解包通道 deserialize_opt_opt_u64——纯 derive 下 null 与缺字段不
    /// 可区分，null 会静默变跳过）；local + null → isError（Some(None)=清空意图
    /// 被既有校验拒绝，20-api §5 行为 delta 钉住）
    #[tokio::test]
    async fn t_update_entry_interval_null_clears() {
        let _g = testutil::io_lock();
        testutil::write_hosts("127.0.0.1 localhost\n");
        let mut r1 = test_entry("r1", "remote-a", EntryKind::Remote, false, "");
        r1.url = Some("http://x.test/hosts".to_string());
        r1.refresh_interval_sec = Some(3600);
        let app = test_app(vec![
            r1,
            test_entry("l1", "dev", EntryKind::Local, false, "127.0.0.1 dev.local"),
        ]);
        let r = router_for(&app);
        let interval_of = |app: &App| {
            app.read_state()
                .entries
                .iter()
                .find(|e| e.id == "r1")
                .unwrap()
                .refresh_interval_sec
        };

        // 数字 → 设置
        let (_, v) = call_tool(
            &r,
            "update_entry",
            json!({ "id": "r1", "refresh_interval_sec": 600 }),
        )
        .await;
        let (is_err, _) = tool_payload(&v);
        assert!(!is_err);
        assert_eq!(interval_of(&app), Some(600), "数字应设置间隔");

        // 缺省 → 不动（serde default → None = 跳过）
        let (_, v) = call_tool(&r, "update_entry", json!({ "id": "r1" })).await;
        let (is_err, _) = tool_payload(&v);
        assert!(!is_err);
        assert_eq!(interval_of(&app), Some(600), "缺省应跳过不动");

        // null → 清空（手写解包通道：Some(None)；机械中间态下被忽略 → 本断言跑红）
        let (_, v) = call_tool(
            &r,
            "update_entry",
            json!({ "id": "r1", "refresh_interval_sec": null }),
        )
        .await;
        let (is_err, _) = tool_payload(&v);
        assert!(!is_err);
        assert_eq!(
            interval_of(&app),
            None,
            "null 应显式清空间隔（关闭自动刷新）"
        );

        // local + null → isError（非 remote 拒改 interval 字段的既有校验语义）
        let (_, v) = call_tool(
            &r,
            "update_entry",
            json!({ "id": "l1", "refresh_interval_sec": null }),
        )
        .await;
        let (is_err, payload) = tool_payload(&v);
        assert!(is_err, "local 条目 + null 必须 isError");
        assert!(payload["error"].as_str().unwrap().contains("remote"));
    }

    /// interval 超上限 → isError（2026-11-20 代码质量加固批 A4 覆盖件）：
    /// schema maximum 是声明性约束（合规客户端自查），服务端不解析 JSON Schema，
    /// 实际拒绝路径在 state 层校验（A2 钉）→ 工具调用 isError 带 365 天说明，
    /// 被拒条目不入库、原值不被污染
    #[tokio::test]
    async fn t_refresh_interval_upper_bound_is_error() {
        let _g = testutil::io_lock();
        testutil::write_hosts("127.0.0.1 localhost\n");
        let mut r1 = test_entry("r1", "remote-a", EntryKind::Remote, false, "");
        r1.url = Some("http://x.test/hosts".to_string());
        let app = test_app(vec![r1]);
        let r = router_for(&app);
        // add_entry 超限 → isError 且条目不入库
        let (_, v) = call_tool(
            &r,
            "add_entry",
            json!({"title": "huge", "kind": "remote", "url": "http://x.test/h", "refresh_interval_sec": 31536001}),
        )
        .await;
        let (is_err, payload) = tool_payload(&v);
        assert!(is_err, "interval 超上限必须 isError");
        assert!(payload["error"].as_str().unwrap().contains("365"));
        assert!(
            app.read_state().entries.iter().all(|e| e.title != "huge"),
            "被拒条目不得入库"
        );
        // update_entry 超限 → isError 且原值不动
        let (_, v) = call_tool(
            &r,
            "update_entry",
            json!({"id": "r1", "refresh_interval_sec": 31536001}),
        )
        .await;
        let (is_err, payload) = tool_payload(&v);
        assert!(is_err, "interval 超上限必须 isError");
        assert!(payload["error"].as_str().unwrap().contains("365"));
        let st = app.read_state();
        let e0 = st.entries.iter().find(|e| e.id == "r1").unwrap();
        assert_eq!(e0.refresh_interval_sec, None, "超限请求不得污染状态");
    }

    #[tokio::test]
    async fn t_refresh_remote_via_local_http() {
        let _g = testutil::io_lock();
        testutil::write_hosts("127.0.0.1 localhost\n");
        // 本地内容服务器
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let axum_app = axum::Router::new().route(
            "/hosts",
            axum::routing::get(|| async { "140.82.113.25 alive.github.com\n" }),
        );
        tokio::spawn(async move {
            let _ = axum::serve(listener, axum_app).await;
        });
        let url = format!("http://{addr}/hosts");

        let mut e = test_entry("r1", "github", EntryKind::Remote, true, "");
        e.url = Some(url);
        e.refresh_interval_sec = Some(3600);
        // 预置失败态（内存直置，mcp.rs:1498 url 直置同款先例）：验证成功刷新的
        // 清除语义（remote.rs:117——「在失败中/从未尝试」区分的数据源，R5 UE #3）
        e.last_refresh_error = Some("旧错".into());
        let app = test_app(vec![e]);
        let r = router_for(&app);

        // 无 id → 刷新全部 → 自动 apply
        let (s, v) = call_tool(&r, "refresh_remote", json!({})).await;
        assert_eq!(s, StatusCode::OK);
        let (is_err, payload) = tool_payload(&v);
        assert!(!is_err);
        assert_eq!(payload["refreshed"], json!(["r1"]));
        assert!(
            testutil::read_hosts().contains("140.82.113.25 alive.github.com"),
            "刷新后自动 apply"
        );
        // 成功清除语义（remote.rs:117）：预置的 last_refresh_error 必须被清空，
        // 连带 last_refresh_ms 已置位——UI 据此区分「在失败中/从未尝试」
        // （ui.rs 消费位）的回归钉；块作用域限读守卫，不让它跨后续 call_tool
        {
            let st = app.read_state();
            let e0 = st.entries.iter().find(|e| e.id == "r1").unwrap();
            assert!(
                e0.last_refresh_error.is_none(),
                "刷新成功应清除 last_refresh_error（remote.rs:117）"
            );
            assert!(
                e0.last_refresh_ms.is_some(),
                "刷新成功应更新 last_refresh_ms"
            );
        }

        // 带 id → 同样自动 apply（评审 P0：原实现漏 apply）。
        // 先把缓存清空模拟陈旧缓存，使本次刷新内容确实有变化
        app.write_state().entries[0].content.clear();
        testutil::write_hosts("127.0.0.1 localhost\n");
        let (s, v) = call_tool(&r, "refresh_remote", json!({"id": "r1"})).await;
        assert_eq!(s, StatusCode::OK);
        let (is_err, payload) = tool_payload(&v);
        assert!(!is_err);
        assert_eq!(payload["refreshed"], json!(["r1"]));
        assert!(
            testutil::read_hosts().contains("140.82.113.25 alive.github.com"),
            "带 id 刷新后也必须自动 apply"
        );

        // 带不存在 id → isError + failed 详情
        let (_, v) = call_tool(&r, "refresh_remote", json!({"id": "nope"})).await;
        let (is_err, payload) = tool_payload(&v);
        assert!(is_err);
        assert_eq!(payload["error"], "部分条目刷新失败");
        assert_eq!(payload["failed"][0]["id"], "nope");
        assert!(
            payload["failed"][0]["error"]
                .as_str()
                .unwrap()
                .contains("不存在")
        );
    }

    #[tokio::test]
    async fn t_refresh_all_mixed_results() {
        // 一好一坏 → refreshed 与 failed 同时非空、isError=true；好条目内容仍要落盘
        let _g = testutil::io_lock();
        testutil::write_hosts("127.0.0.1 localhost\n");
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let axum_app = axum::Router::new().route(
            "/hosts",
            axum::routing::get(|| async { "140.82.113.25 alive.github.com\n" }),
        );
        tokio::spawn(async move {
            let _ = axum::serve(listener, axum_app).await;
        });
        let mut good = test_entry("good", "ok-remote", EntryKind::Remote, true, "");
        good.url = Some(format!("http://{addr}/hosts"));
        good.refresh_interval_sec = Some(3600);
        let mut bad = test_entry("bad", "dead-remote", EntryKind::Remote, true, "");
        bad.url = Some("http://127.0.0.1:1/x".to_string());
        bad.refresh_interval_sec = Some(3600);
        let app = test_app(vec![good, bad]);
        let r = router_for(&app);

        let (_, v) = call_tool(&r, "refresh_remote", json!({})).await;
        let (is_err, payload) = tool_payload(&v);
        assert!(is_err, "failed 非空 → isError");
        assert_eq!(payload["error"], "部分条目刷新失败");
        assert_eq!(
            payload["refreshed"],
            json!(["good"]),
            "好条目计入 refreshed"
        );
        assert_eq!(payload["failed"][0]["id"], "bad");
        assert!(
            testutil::read_hosts().contains("140.82.113.25 alive.github.com"),
            "部分失败不得吞掉好条目的 apply"
        );
        // 失败置位语义（remote.rs:99——R5 UE #3 回归钉）：bad 条目失败后必置
        // Some，文案含 url 特征（fetch_content with_context 展开必带 url）；
        // good 条目保持 None——此断言非恒真：防「成功路径误置错误」与
        // 「find 谓词写错导致错条目错配」两类真实回归，勿当冗余清理
        {
            let st = app.read_state();
            let good = st.entries.iter().find(|e| e.id == "good").unwrap();
            assert!(
                good.last_refresh_error.is_none(),
                "成功刷新不得置位 last_refresh_error"
            );
            let bad = st.entries.iter().find(|e| e.id == "bad").unwrap();
            let err = bad
                .last_refresh_error
                .as_ref()
                .expect("失败条目应置位 last_refresh_error（remote.rs:99）");
            assert!(
                err.contains("http://127.0.0.1:1/x"),
                "错误文案应含 url 特征: {err}"
            );
        }
    }

    #[tokio::test]
    async fn t_delete_hard_delete_via_mcp() {
        // 物理删除全链（v0.5 ui-style.md §8.7）：删除 → hosts 移除 → 列表消失 →
        // 重复删除「条目不存在」→ 无 permanent 参数（schema 断言在 t_tools_list_schema）
        let _g = testutil::io_lock();
        testutil::write_hosts("127.0.0.1 localhost\n");
        let app = test_app(vec![test_entry(
            "l1",
            "dev",
            EntryKind::Local,
            true,
            "127.0.0.1 dev.local",
        )]);
        let r = router_for(&app);
        call_tool(
            &r,
            "set_entry_enabled",
            json!({"id": "l1", "enabled": true}),
        )
        .await;
        assert!(testutil::read_hosts().contains("127.0.0.1 dev.local"));

        // 删除：hosts 移除、返回 {"deleted":true}
        let (_, v) = call_tool(&r, "delete_entry", json!({"id": "l1"})).await;
        let (is_err, payload) = tool_payload(&v);
        assert!(!is_err);
        assert_eq!(payload["deleted"], true);
        assert!(!testutil::read_hosts().contains("127.0.0.1 dev.local"));

        // list_entries 不再出现
        let (_, v) = call_tool(&r, "list_entries", json!({})).await;
        let (_, payload) = tool_payload(&v);
        assert_eq!(payload["entries"].as_array().unwrap().len(), 0);
        assert!(app.read_state().entries.is_empty(), "物理删除");

        // 重复删除 → 「条目不存在」
        let (_, v) = call_tool(&r, "delete_entry", json!({"id": "l1"})).await;
        let (is_err, payload) = tool_payload(&v);
        assert!(is_err, "重复删除必须 isError");
        assert!(payload["error"].as_str().unwrap().contains("不存在"));

        // 误删兜底留痕：hosts.bak 滚动备份仍存在（apply 前备份语义）
        let backup = testutil::test_root().join("hosts.bak");
        assert!(backup.exists(), "删除触发的 apply 产生了 hosts.bak");
    }

    #[tokio::test]
    async fn t_resolve_hostnames() {
        // DNS 验证工具：localhost 解析成功、无效域名 error（不 isError）、去重
        let app = test_app(vec![]);
        let r = router_for(&app);
        let (_, v) = call_tool(
            &r,
            "resolve_hostnames",
            json!({"hostnames": ["localhost", "localhost", "does-not-exist.invalid"]}),
        )
        .await;
        let (is_err, payload) = tool_payload(&v);
        assert!(!is_err, "解析失败是数据不是调用失败");
        let results = payload["results"].as_array().unwrap();
        assert_eq!(results.len(), 2, "去重后 2 项");
        let by_host = |h: &str| results.iter().find(|x| x["hostname"] == h).unwrap().clone();
        let localhost = by_host("localhost");
        let ips = localhost["ips"].as_array().expect("localhost 应解析成功");
        assert!(
            ips.iter().any(|ip| ip == "127.0.0.1"),
            "localhost 含 127.0.0.1（系统解析器尊重 hosts）"
        );
        let bad = by_host("does-not-exist.invalid");
        assert!(bad["error"].is_string(), "无效域名带 error 字段");
        assert!(bad["ips"].is_null());
    }

    #[tokio::test]
    async fn t_resolve_hostnames_schema_limits() {
        // 上限 51 个（>50 截断到 50，服务端兜底）→ 正常返回 50 条结果
        let app = test_app(vec![]);
        let r = router_for(&app);
        let hosts: Vec<String> = (0..51).map(|i| format!("h{i}.invalid")).collect();
        let (_, v) = call_tool(&r, "resolve_hostnames", json!({"hostnames": hosts})).await;
        let (_, payload) = tool_payload(&v);
        assert_eq!(
            payload["results"].as_array().unwrap().len(),
            50,
            "超限截断到 50"
        );
    }

    #[tokio::test]
    async fn t_resolve_hostnames_empty_is_32602() {
        // 空数组违反 schema minItems:1 → schema 级不符走 -32602（JSON-RPC
        // error），不产生 isError 结果（mcp-api.md §4 原则，审计 I-2 修复）
        let app = test_app(vec![]);
        let r = router_for(&app);
        let (_, v) = call(
            &r,
            r#"{"jsonrpc":"2.0","id":77,"method":"tools/call","params":{"name":"resolve_hostnames","arguments":{"hostnames":[]}}}"#,
        )
        .await;
        assert_eq!(
            v["error"]["code"], -32602,
            "空 hostnames 是 schema 级错误（minItems:1），走 -32602 而非 isError"
        );
    }

    #[tokio::test]
    async fn t_refresh_all_no_remote_entries() {
        // 无 remote 条目时无 id 刷新 → 空 refreshed/failed、非 isError
        // （v0.5 前「软删条目跳过刷新」回归测试随回收站移除作废——现在
        // refresh_all 就是全量 remote，无条目即空结果）
        let _g = testutil::io_lock();
        testutil::write_hosts("127.0.0.1 localhost\n");
        let app = test_app(vec![test_entry(
            "l1",
            "local-only",
            EntryKind::Local,
            true,
            "127.0.0.1 l1.local",
        )]);
        let r = router_for(&app);

        let (_, v) = call_tool(&r, "refresh_remote", json!({})).await;
        let (is_err, payload) = tool_payload(&v);
        assert!(!is_err);
        assert_eq!(payload["refreshed"], json!([]));
        assert_eq!(payload["failed"], json!([]));
    }

    #[test]
    fn t_spawn_supervisor_no_runtime_ctx() {
        // 回归（2026-11-14 启动必死 bug）：spawn_supervisor 在**无 runtime 上下文**
        // 的同步环境必须可用——main.rs 启动序只持 handle。本测试故意用普通
        // #[test] 而非 #[tokio::test]：修复前裸 tokio::spawn 在此必 panic
        // 「no reactor running」（GUI 实机启动路径）。
        let _g = testutil::io_lock();
        testutil::test_root();
        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();
        let settings = Settings {
            mcp_enabled: false, // 不真实监听，supervisor 进 idle 循环
            flush_dns_after_apply: false,
            ..Default::default()
        };
        let config = Config {
            version: 1,
            entries: vec![],
            settings: settings.clone(),
        };
        let (tx, _rx) = tokio::sync::watch::channel(settings.clone());
        let app = App::new(config, rt.handle().clone(), tx, crate::remote::new_client());
        let (_stx, srx) = tokio::sync::watch::channel(settings);
        spawn_supervisor(app, srx);
        std::thread::sleep(std::time::Duration::from_millis(200));
        rt.shutdown_timeout(std::time::Duration::from_secs(2));
    }

    #[tokio::test]
    async fn t_toggle_off_chain() {
        // 关条目链路（评审：enabled=false 从未验证过）
        let _g = testutil::io_lock();
        testutil::write_hosts("127.0.0.1 localhost\n");
        let app = test_app(vec![test_entry(
            "l1",
            "dev",
            EntryKind::Local,
            true,
            "127.0.0.1 dev.local",
        )]);
        let r = router_for(&app);
        // 先开
        call_tool(
            &r,
            "set_entry_enabled",
            json!({"id": "l1", "enabled": true}),
        )
        .await;
        assert!(testutil::read_hosts().contains("127.0.0.1 dev.local"));
        // 关 → 映射消失、空体区块保留标记
        let (_, v) = call_tool(
            &r,
            "set_entry_enabled",
            json!({"id": "l1", "enabled": false}),
        )
        .await;
        let (is_err, payload) = tool_payload(&v);
        assert!(!is_err);
        assert_eq!(payload["on"], false);
        let hosts = testutil::read_hosts();
        assert!(!hosts.contains("127.0.0.1 dev.local"), "关闭后映射必须消失");
        assert_eq!(hosts.matches(crate::hosts::MANAGED_START).count(), 1);
        assert_eq!(hosts.matches(crate::hosts::MANAGED_END).count(), 1);
        assert!(hosts.contains("127.0.0.1 localhost"), "区块外保真");
    }

    #[tokio::test]
    async fn t_apply_failure_feedback() {
        // hosts 文件缺失 → MCP isError 且带 error 字段（AGENTS §4.4 端到端）
        let _g = testutil::io_lock();
        let hosts_file = testutil::hosts_file();
        let backup = std::fs::read_to_string(&hosts_file).unwrap_or_default();
        std::fs::remove_file(&hosts_file).unwrap();
        let app = test_app(vec![test_entry(
            "l1",
            "dev",
            EntryKind::Local,
            true,
            "127.0.0.1 dev.local",
        )]);
        let r = router_for(&app);
        let (_, v) = call_tool(
            &r,
            "set_entry_enabled",
            json!({"id": "l1", "enabled": true}),
        )
        .await;
        let (is_err, payload) = tool_payload(&v);
        assert!(is_err, "apply 失败必须 isError");
        assert!(
            payload["error"]
                .as_str()
                .unwrap()
                .contains("读取系统 hosts 失败")
        );
        // 状态恢复
        std::fs::write(&hosts_file, backup).unwrap();
    }

    #[tokio::test]
    async fn t_health() {
        let _g = testutil::io_lock();
        let app = test_app(vec![
            test_entry("l1", "dev", EntryKind::Local, true, "127.0.0.1 dev.local"),
            test_entry("l2", "dev2", EntryKind::Local, false, "x"),
        ]);
        let r = router_for(&app);
        let resp = r
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/health")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let v: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(v["ok"], true);
        assert_eq!(v["version"], env!("CARGO_PKG_VERSION"));
        assert_eq!(v["entries"], 2);
        assert!(v["mcp_status"].is_object());
        // error = None（默认基线）→ 键整体缺席（mcp-api.md:15 "error"? 可选语义 =
        // 缺席非 null；.get() 断言缺席——索引取缺失键返回 Null 与显式 null 不可分）
        assert!(
            v["mcp_status"].get("error").is_none(),
            "error=None 时 mcp_status 内不应出现 error 键"
        );
        assert_eq!(v["last_apply"], Value::Null, "尚未 apply 过");
        // 触发一次 apply 后有摘要
        call_tool(&r, "apply_hosts", json!({})).await;
        let (_, v) = call(
            &r,
            r#"{"jsonrpc":"2.0","id":1,"method":"list_entries"}"#, // 占位，health 再查
        )
        .await;
        let _ = v;
        let resp = r
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/health")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let v: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(v["last_apply"]["ok"], true);
        assert!(v["last_apply"]["bytes_written"].as_u64().unwrap() > 0);
    }

    #[tokio::test]
    async fn t_health_error_field() {
        // mcp_status.error = Some（绑定失败等显式错误，state.rs §McpStatus）→
        // GET /health 的 mcp_status 对象内带 error 键（docs/mcp-api.md:15
        // 既定契约 "mcp_status":{"running","port","error"?}；§4.4 失败必须可见，
        // agent 唯一观测面是 /health）
        let _g = testutil::io_lock();
        let app = test_app(vec![test_entry(
            "l1",
            "dev",
            EntryKind::Local,
            true,
            "127.0.0.1 dev.local",
        )]);
        app.write_state().mcp_status.error = Some("端口占用".into());
        let r = router_for(&app);
        let resp = r
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/health")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let v: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(
            v["mcp_status"]["error"],
            json!("端口占用"),
            "error 键应在 mcp_status 对象内（JSON 内层路径）"
        );
        // 注入只动了 error，其余两键照常
        assert_eq!(v["mcp_status"]["running"], false);
        assert_eq!(
            v["mcp_status"]["port"],
            app.read_state().settings.mcp_port
        );
    }

    #[tokio::test]
    async fn t_content_preview_truncation() {
        let long = "x".repeat(300) + "TAIL";
        let app = test_app(vec![test_entry(
            "l1",
            "big",
            EntryKind::Local,
            false,
            &long,
        )]);
        let r = router_for(&app);
        let (_, v) = call_tool(&r, "list_entries", json!({})).await;
        let (is_err, payload) = tool_payload(&v);
        assert!(!is_err);
        let preview = payload["entries"][0]["content_preview"].as_str().unwrap();
        assert_eq!(preview.chars().count(), 200, "preview 截断为 200 字符");
        assert!(!preview.contains("TAIL"), "必须是前缀");
    }

    #[tokio::test]
    async fn t_supervisor_restart() {
        // 真实监听：启停与端口热重启（评审：supervisor 完全没测）
        use std::time::Duration;
        let _g = testutil::io_lock();
        testutil::test_root();
        let config = Config::default();
        let (settings_tx, rx) = tokio::sync::watch::channel(config.settings.clone());
        let tx = settings_tx.clone();
        let app = App::new(
            config,
            tokio::runtime::Handle::current(),
            settings_tx,
            crate::remote::new_client(),
        );
        crate::mcp::spawn_supervisor(app.clone(), rx);

        async fn probe(port: u16) -> bool {
            tokio::net::TcpStream::connect(("127.0.0.1", port))
                .await
                .is_ok()
        }
        async fn wait_port(port: u16, want: bool) -> bool {
            for _ in 0..40 {
                if probe(port).await == want {
                    return true;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            false
        }

        let p1 = 27001u16;
        tx.send(Settings {
            mcp_enabled: true,
            mcp_port: p1,
            ..Default::default()
        })
        .unwrap();
        assert!(wait_port(p1, true).await, "开启后端口可连");

        // 端口热重启
        let p2 = 27002u16;
        tx.send(Settings {
            mcp_enabled: true,
            mcp_port: p2,
            ..Default::default()
        })
        .unwrap();
        assert!(wait_port(p2, true).await, "新端口可连");
        assert!(wait_port(p1, false).await, "旧端口已关闭");

        // 关闭
        tx.send(Settings {
            mcp_enabled: false,
            mcp_port: p2,
            ..Default::default()
        })
        .unwrap();
        assert!(wait_port(p2, false).await, "停用后端口关闭");
        // 状态可见
        assert!(!app.read_state().mcp_status.running);
    }

    #[tokio::test]
    async fn t_call_error_paths() {
        let _g = testutil::io_lock();
        let entries = vec![test_entry(
            "r1",
            "remote-a",
            EntryKind::Remote,
            false,
            "cached",
        )];
        let app = test_app(entries);
        let r = router_for(&app);

        // entry 不存在 → isError
        let (_, v) = call_tool(
            &r,
            "set_entry_enabled",
            json!({"id": "nope", "enabled": true}),
        )
        .await;
        let (is_err, payload) = tool_payload(&v);
        assert!(is_err);
        assert!(payload["error"].as_str().unwrap().contains("不存在"));

        // remote 只读 → isError
        let (_, v) = call_tool(&r, "set_entry_content", json!({"id": "r1", "content": "x"})).await;
        let (is_err, payload) = tool_payload(&v);
        assert!(is_err);
        assert!(payload["error"].as_str().unwrap().contains("只读"));

        // 参数缺失 → -32602（JSON-RPC error，非 isError）
        let (_, v) = call(
            &r,
            r#"{"jsonrpc":"2.0","id":9,"method":"tools/call","params":{"name":"set_entry_enabled","arguments":{"id":"r1"}}}"#,
        )
        .await;
        assert_eq!(
            v["error"]["code"], -32602,
            "schema 级参数错误走 JSON-RPC error"
        );

        // 参数类型错误 → -32602
        let (_, v) = call(
            &r,
            r#"{"jsonrpc":"2.0","id":10,"method":"tools/call","params":{"name":"set_entry_enabled","arguments":{"id":"r1","enabled":"yes"}}}"#,
        )
        .await;
        assert_eq!(v["error"]["code"], -32602);

        // 未知工具 → -32602 协议错误（官方规范：Unknown tools 属 Protocol Errors，
        // 工具未执行不产生 isError 结果；2026-11-14 修订，原断言 isError）
        let (_, v) = call_tool(&r, "nonexistent", json!({})).await;
        assert_eq!(
            v["error"]["code"], -32602,
            "Unknown tool 必须走 JSON-RPC error"
        );
        assert!(
            v["error"]["message"]
                .as_str()
                .unwrap()
                .contains("nonexistent"),
            "错误信息应带工具名（可自我纠正）"
        );

        // refresh_remote 单条目失败 → isError + failed 详情（不可达端口）
        let mut e = test_entry("r2", "bad-remote", EntryKind::Remote, false, "");
        e.url = Some("http://127.0.0.1:1/x".to_string());
        e.refresh_interval_sec = Some(3600);
        let app2 = test_app(vec![e]);
        let r2 = router_for(&app2);
        let (_, v) = call_tool(&r2, "refresh_remote", json!({"id": "r2"})).await;
        let (is_err, payload) = tool_payload(&v);
        assert!(is_err, "failed 非空 → isError");
        assert!(!payload["failed"].as_array().unwrap().is_empty());
    }

    #[tokio::test]
    async fn t_notification_202() {
        let app = test_app(vec![]);
        let r = router_for(&app);
        let resp = r
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/mcp")
                    .body(Body::from(
                        r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::ACCEPTED);
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        assert!(bytes.is_empty(), "202 空 body");
    }

    #[tokio::test]
    async fn t_parse_error() {
        let app = test_app(vec![]);
        let r = router_for(&app);
        let (status, v) = call(&r, "not-json{{{").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(v["error"]["code"], -32700);
        // 非对象 body → -32600
        let (_, v) = call(&r, "[1,2,3]").await;
        assert_eq!(v["error"]["code"], -32600);
        // 缺 method → -32600
        let (_, v) = call(&r, r#"{"jsonrpc":"2.0","id":1}"#).await;
        assert_eq!(v["error"]["code"], -32600);
        // 未知方法 → -32601
        let (_, v) = call(&r, r#"{"jsonrpc":"2.0","id":1,"method":"resources/list"}"#).await;
        assert_eq!(v["error"]["code"], -32601);
        // ping
        let (_, v) = call(&r, r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#).await;
        assert_eq!(v["result"], json!({}));
    }

    #[tokio::test]
    async fn t_conflict_mcp_overwrite() {
        // MCP 恒 Overwrite（r5b-plan §2.3）：检出区块外部修改仍照常生效，响应带
        // external_block_overwritten=true；不置 pending_conflict（无人应答模态）
        let _g = testutil::io_lock();
        testutil::write_hosts("127.0.0.1 localhost\n");
        let app = test_app(vec![test_entry(
            "a",
            "dev",
            EntryKind::Local,
            true,
            "1.1.1.1 dev.local",
        )]);
        app.apply_now().await; // 建快照
        // 外部手改区块内一行
        let hosts = testutil::read_hosts();
        std::fs::write(
            testutil::hosts_file(),
            hosts.replace("1.1.1.1 dev.local", "9.9.9.9 hacked.local"),
        )
        .unwrap();

        let router = router_for(&app);
        // apply_hosts：冲突照常覆写 + 回告
        let (code, v) = call_tool(&router, "apply_hosts", json!({})).await;
        assert_eq!(code, StatusCode::OK);
        let (is_err, payload) = tool_payload(&v);
        assert!(!is_err);
        assert_eq!(payload["external_block_overwritten"], json!(true));
        assert!(
            testutil::read_hosts().contains("1.1.1.1 dev.local"),
            "区块恢复为本工具渲染内容"
        );
        // 写工具同样 Overwrite：外部注入行被覆写、开关照常生效、响应回告
        let hosts2 = testutil::read_hosts();
        std::fs::write(
            testutil::hosts_file(),
            hosts2.replace("# [dev] begin", "# [dev] begin\n9.9.9.9 injected.local"),
        )
        .unwrap();
        let (_, v2) = call_tool(
            &router,
            "set_entry_enabled",
            json!({"id": "a", "enabled": false}),
        )
        .await;
        let (is_err2, payload2) = tool_payload(&v2);
        assert!(!is_err2);
        assert_eq!(payload2["external_block_overwritten"], json!(true));
        let after = testutil::read_hosts();
        assert!(!after.contains("injected.local"), "外部注入行被覆写");
        assert!(!after.contains("dev.local"), "enabled=false 映射移出区块");
        // Overwrite 路径不置 pending_conflict（模态是 GUI 专属）
        assert!(app.read_state().pending_conflict.is_none());
    }

    #[tokio::test]
    async fn t_get_405_delete_405() {
        let app = test_app(vec![]);
        let r = router_for(&app);
        for method in ["GET", "DELETE"] {
            let resp = r
                .clone()
                .oneshot(
                    Request::builder()
                        .method(method)
                        .uri("/mcp")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(
                resp.status(),
                StatusCode::METHOD_NOT_ALLOWED,
                "{method} /mcp → 405"
            );
        }
    }
}
