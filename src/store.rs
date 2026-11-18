//! config.json 原子读写 + SwitchHosts 首启导入（design.md §7）。
//!
//! 对 `~/.SwitchHosts` 只读，绝不回写（保证旧版仍可用）。导入只执行一次：
//! 目录里已有 config.json 就跳过，此后永不重导。
//! **导入失败策略**（2026-11-14 评审）：确认无旧数据/树为空 → 空配置落盘；
//! 旧数据存在但读取/解析失败 → 本次以空配置启动但**不落盘 config.json**，
//! 下次启动重试导入（瞬时失败不被永久化）。
//! 测试可通过 [`set_test_overrides`]（配合 `testutil::test_root()`）把
//! config 目录与系统 hosts 路径指到临时位置。

use crate::state::{Config, Entry, EntryKind};
use anyhow::{Context, Result};
use log::{info, warn};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

static OVERRIDE_CONFIG_DIR: OnceLock<PathBuf> = OnceLock::new();
static OVERRIDE_HOSTS_PATH: OnceLock<PathBuf> = OnceLock::new();
static OVERRIDE_SH_DIR: OnceLock<PathBuf> = OnceLock::new();

/// 测试专用：重定向 config 目录与系统 hosts 路径（OnceLock，仅可设置一次，
/// 由 `testutil::test_root()` 统一初始化）
#[cfg(test)]
pub fn set_test_overrides(config_dir: PathBuf, hosts_path: PathBuf) {
    let _ = OVERRIDE_CONFIG_DIR.set(config_dir);
    let _ = OVERRIDE_HOSTS_PATH.set(hosts_path);
}

/// 测试专用：重定向旧版 SwitchHosts 数据目录（`~/.SwitchHosts`）
#[cfg(test)]
pub fn set_test_sh_dir(dir: PathBuf) {
    let _ = OVERRIDE_SH_DIR.set(dir);
}

// ---------------------------------------------------------------------------
// 系统目录解析（fail-fast，绝不回退 cwd 猜测——config-dir-failfast）
// ---------------------------------------------------------------------------

/// 启动序解析结果缓存：main `run()` 第一步经 resolve 外壳各 set 一次，
/// 此后全进程只读。测试环境经 OVERRIDE 分支取值，不依赖此处
static RESOLVED_CONFIG_DIR: OnceLock<PathBuf> = OnceLock::new();
static RESOLVED_HOME_DIR: OnceLock<PathBuf> = OnceLock::new();

/// 纯函数：系统应用数据目录 → config 目录。None（Known Folder 不可用，
/// 极端环境损坏）= 显式报错；Some = join `rust-switchhosts`。
/// dirs 外部函数不可注入，None 分支的单测走这里（D4）
fn resolve_config_from(dirs: Option<PathBuf>) -> Result<PathBuf> {
    match dirs {
        Some(p) => Ok(p.join("rust-switchhosts")),
        None => Err(anyhow::anyhow!("无法确定配置目录（系统应用数据目录不可用）")),
    }
}

/// 纯函数：用户主目录 → 恒等返回。`.SwitchHosts` 拼接属
/// [`switchhosts_dir`] 取值层的 RESOLVED 分支（与 testutil OVERRIDE 预拼
/// 语义一致），纯函数层不做 join（r2-I-1）
fn resolve_home_from(dirs: Option<PathBuf>) -> Result<PathBuf> {
    match dirs {
        Some(p) => Ok(p),
        None => Err(anyhow::anyhow!("无法确定用户主目录")),
    }
}

/// 启动序第一步：解析系统配置目录。失败返回 Err（→ main 消息框报错退出，
/// **绝不回退 cwd 猜测**）；`set` 幂等让位（OnceLock 被占返回 Err 不 panic，
/// 重复调用安全，D8）
pub fn resolve_config_dir() -> Result<()> {
    let dir = resolve_config_from(dirs::config_dir())?;
    let _ = RESOLVED_CONFIG_DIR.set(dir);
    Ok(())
}

/// 启动序：解析用户主目录（首启导入源 `~/.SwitchHosts` 依赖）。语义同
/// [`resolve_config_dir`]
pub fn resolve_home_dir() -> Result<()> {
    let dir = resolve_home_from(dirs::home_dir())?;
    let _ = RESOLVED_HOME_DIR.set(dir);
    Ok(())
}

/// `%APPDATA%\rust-switchhosts`
pub fn config_dir() -> PathBuf {
    OVERRIDE_CONFIG_DIR.get().cloned().unwrap_or_else(|| {
        RESOLVED_CONFIG_DIR
            .get()
            .cloned()
            .expect("配置目录未解析：main 启动序缺失或测试缺 test_root")
    })
}

/// `C:\Windows\System32\drivers\etc\hosts`
pub fn hosts_path() -> PathBuf {
    OVERRIDE_HOSTS_PATH
        .get()
        .cloned()
        .unwrap_or_else(|| PathBuf::from(r"C:\Windows\System32\drivers\etc\hosts"))
}

/// 日志目录 `%APPDATA%\rust-switchhosts\logs`
pub fn logs_dir() -> PathBuf {
    config_dir().join("logs")
}

pub fn config_path() -> PathBuf {
    config_dir().join("config.json")
}

/// 首启加载结果（r5b-plan §4）：load_or_import 第三返回位，main 线穿进
/// `AppState.startup_notice`，UI 以 InfoBar 兑现「导入成功/无旧数据/导入失败」
/// 三条路径的用户可见反馈。运行时通知，不入盘
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StartupLoad {
    /// config.json 已存在，正常加载（无横幅）
    Loaded,
    /// 首启导入成功：entries = 导入条目数，remote_pending = 无缓存待首拉 remote 数
    Imported {
        entries: usize,
        remote_pending: usize,
    },
    /// 无旧数据 / 旧数据为空（0 条与没有同语义：用户关心的是「旧条目拿到没有」）
    NoLegacyEntries,
    /// 导入失败：本次以空配置启动、不落盘 config.json，下次启动重试
    ImportFailed { reason: String },
}

/// 启动时加载配置；config.json 不存在则执行一次 SwitchHosts 导入并落盘。
/// config.json 损坏时显式报错（design.md §5：初始化失败要给明确报错），不自动覆盖。
/// 返回 `(配置, 导入后需立即刷新的 remote 条目 id, 首启加载结果)`。
pub fn load_or_import() -> Result<(Config, Vec<String>, StartupLoad)> {
    let path = config_path();
    if path.exists() {
        let raw = fs::read_to_string(&path)
            .with_context(|| format!("读取配置失败: {}", path.display()))?;
        let mut config: Config = serde_json::from_str(&raw).with_context(|| {
            format!(
                "config.json 解析失败（不自动覆盖，请手工修复或删除该文件后重启以重新导入）: {}",
                path.display()
            )
        })?;
        // v0.5 回收站移除迁移（ui-style.md §8.7）：带 deleted_at_ms 时间戳的软删
        // 残留条目**物理移除**（绝不是清空字段——清空 = 复活进区块），日志留痕，
        // 清理后立即回写 config.json（下次启动不再重复清理）
        let before = config.entries.len();
        config.entries.retain(|e| e.deleted_at_ms.is_none());
        let removed = before - config.entries.len();
        if removed > 0 {
            warn!(
                "回收站迁移：清理 {} 条软删残留条目（v0.5 移除回收站，已物理移除并回写）",
                removed
            );
            save(&config)?;
        }
        let needs = config
            .entries
            .iter()
            .filter(|e| e.kind == EntryKind::Remote && e.content.is_empty())
            .map(|e| e.id.clone())
            .collect();
        return Ok((config, needs, StartupLoad::Loaded));
    }

    info!("未找到 config.json，执行 SwitchHosts 首启导入");
    match inner_import(&switchhosts_dir()) {
        Ok(outcome) => {
            save(&outcome.config)?;
            info!(
                "导入完成：{} 条条目 → {}",
                outcome.config.entries.len(),
                path.display()
            );
            // 导入成功但 0 条（目录不存在 / tree 全 folder）= NoLegacyEntries：
            // 用户关心的是「旧条目拿到没有」，0 条与没有同语义
            let n = outcome.config.entries.len();
            let startup = if n > 0 {
                StartupLoad::Imported {
                    entries: n,
                    remote_pending: outcome.needs_refresh.len(),
                }
            } else {
                StartupLoad::NoLegacyEntries
            };
            Ok((outcome.config, outcome.needs_refresh, startup))
        }
        Err(e) => {
            // 旧数据存在但读取失败：本次以空配置启动、不落盘，下次启动重试导入
            warn!("SwitchHosts 导入失败（不落盘 config.json，下次启动重试）: {e:#}");
            Ok((
                Config::default(),
                Vec::new(),
                StartupLoad::ImportFailed { reason: format!("{e:#}") },
            ))
        }
    }
}

fn switchhosts_dir() -> PathBuf {
    OVERRIDE_SH_DIR.get().cloned().unwrap_or_else(|| {
        RESOLVED_HOME_DIR
            .get()
            .cloned()
            .expect("用户主目录未解析：main 启动序缺失或测试缺 test_root")
            .join(".SwitchHosts")
    })
}

/// 原子写盘：tmp（随机后缀，防并发残留）+ rename，经 state 层 io_gate 串行化
pub fn save(config: &Config) -> Result<()> {
    let dir = config_dir();
    fs::create_dir_all(&dir).with_context(|| format!("创建配置目录失败: {}", dir.display()))?;
    let path = config_path();
    let tmp = dir.join(format!("config.json-{}.tmp", uuid::Uuid::new_v4().simple()));
    let json = serde_json::to_string_pretty(config).context("配置序列化失败")?;
    fs::write(&tmp, json.as_bytes())
        .with_context(|| format!("写临时文件失败: {}", tmp.display()))?;
    fs::rename(&tmp, &path)
        .with_context(|| format!("重命名配置失败: {} -> {}", tmp.display(), path.display()))?;
    Ok(())
}

// ---------------------------------------------------------------------------
// 导出（feature-pack-v0.2.md §2.5）
// ---------------------------------------------------------------------------

/// 导出归档的版本号（独立于 config.version 语义，自描述格式）
const EXPORT_VERSION: u32 = 1;

/// 条目归档 JSON（**不含 settings**：post_apply_cmd 是提权进程执行的任意
/// 命令行，随任选路径落盘违背最小暴露）。v0.5 起无软删概念，即全部条目。
/// `write_to` 落盘由调用方（UI 经 rfd 选路径）负责。
pub fn export_entries_json(entries: &[Entry]) -> Result<String> {
    let archive = serde_json::json!({
        "version": EXPORT_VERSION,
        "entries": entries,
    });
    serde_json::to_string_pretty(&archive).context("导出序列化失败")
}

/// 导出文件原子写（tmp + rename；路径来自保存对话框，UI 与测试共用）
pub fn write_export_bytes(path: &Path, bytes: &[u8]) -> Result<()> {
    let tmp = path.with_extension(format!("{}.tmp", uuid::Uuid::new_v4().simple()));
    fs::write(&tmp, bytes).with_context(|| format!("写导出临时文件失败: {}", tmp.display()))?;
    fs::rename(&tmp, path).with_context(|| format!("导出失败: {}", path.display()))?;
    Ok(())
}

// ---------------------------------------------------------------------------
// 导入解析（v0.5 ui-style.md §8.5：双格式自动识别 + 追加合并）
// ---------------------------------------------------------------------------

/// 导入解析结果（预览确认弹窗的数据源；确认后 `App::import_entries` 落盘）
#[derive(Debug)]
pub struct ImportParse {
    /// 条目正文长度上限（对齐 remote 拉取与单条正文上限，feature-pack-v0.2.md §2.6）
    pub entries: Vec<Entry>,
    /// 归档导入中被剔除的非法条目数（预览标注「N 条不合法已剔除」）
    pub invalid_count: usize,
    /// 预览窗警示说明（剔除/冲突重生成/立即生效提示）
    pub warnings: Vec<String>,
}

/// 单条正文长度上限（10MB，与 remote 拉取一致）
const IMPORT_MAX_CONTENT_BYTES: usize = 10_000_000;

/// 双格式导入解析（**纯解析校验，不落盘不 apply**——预览确认由 UI 负责）：
/// - 合法 UTF-8（BOM 剥离）输入；JSON 语法成立时**必须**是
///   `{"version":1,"entries":[…]}` 归档结构 → 逐条校验追加（id 与 existing_ids
///   或批内冲突 → 重生成 UUID，不覆盖现有；携带 `deleted_at_ms` 视为非法剔除；
///   kind 缺省 local；remote 须 http(s) url；interval ≥60；title 空补「未命名」；
///   单条正文 ≤10MB；非法条目剔除计数，不整批拒绝）
/// - JSON 成立但非归档结构 → 显式 Err（防 JSON 垃圾静默进正文）
/// - 非 JSON → hosts 文本导入：整个文件 = 1 条 local 条目（标题取 `fallback_title`，
///   on=true，用户已在预览显式确认）
pub fn parse_import(
    raw: &str,
    fallback_title: &str,
    existing_ids: &[String],
) -> Result<ImportParse, String> {
    let raw = raw.strip_prefix('\u{feff}').unwrap_or(raw);
    let trimmed = raw.trim_start();
    if trimmed.starts_with('{') || trimmed.starts_with('[') {
        return parse_archive_import(raw, existing_ids);
    }
    // hosts 文本导入
    if raw.trim().is_empty() {
        return Err("文件为空".to_string());
    }
    Ok(ImportParse {
        entries: vec![Entry {
            id: uuid::Uuid::new_v4().to_string(),
            title: fallback_title.to_string(),
            kind: EntryKind::Local,
            on: true,
            content: raw.to_string(),
            url: None,
            refresh_interval_sec: None,
            last_refresh_ms: None,
            last_refresh_error: None,
            deleted_at_ms: None,
        }],
        invalid_count: 0,
        warnings: vec![
            "识别为 hosts 文本：将作为 1 条启用的 local 条目导入（立即生效）".to_string(),
        ],
    })
}

/// 归档 JSON 解析：`{"version":1,"entries":[…]}`，逐条校验追加
fn parse_archive_import(raw: &str, existing_ids: &[String]) -> Result<ImportParse, String> {
    let v: serde_json::Value = serde_json::from_str(raw)
        .map_err(|e| format!("JSON 解析失败: {e}（如为 hosts 文本请检查是否被 JSON 语法误判）"))?;
    let obj = v
        .as_object()
        .ok_or_else(|| "不是本工具的归档结构（顶层须为对象）".to_string())?;
    let version = obj.get("version").and_then(|x| x.as_u64());
    if version != Some(1) {
        return Err(format!(
            "不是本工具的归档结构（version={}，须为 1）——非归档 JSON 不导入",
            version
                .map(|x| x.to_string())
                .unwrap_or_else(|| "缺失".into())
        ));
    }
    let Some(arr) = obj.get("entries").and_then(|x| x.as_array()) else {
        return Err("不是本工具的归档结构（entries 须为数组）".to_string());
    };

    let mut entries = Vec::new();
    let mut invalid_count = 0usize;
    let mut conflicts = 0usize;
    let mut seen_ids: std::collections::HashSet<String> = existing_ids.iter().cloned().collect();
    for (i, item) in arr.iter().enumerate() {
        match parse_archive_entry(item, &mut seen_ids) {
            Ok(Some(e)) => {
                if e.id != item.get("id").and_then(|x| x.as_str()).unwrap_or("") {
                    conflicts += 1;
                }
                entries.push(e);
            }
            Ok(None) => invalid_count += 1,
            Err(e) => {
                log::debug!("导入条目 #{i} 校验失败: {e}");
                invalid_count += 1;
            }
        }
    }
    if entries.is_empty() && invalid_count > 0 {
        return Err(format!(
            "全部 {invalid_count} 条条目均不合法，未导入任何条目"
        ));
    }
    let mut warnings = Vec::new();
    if invalid_count > 0 {
        warnings.push(format!("{invalid_count} 条不合法已剔除"));
    }
    if conflicts > 0 {
        warnings.push(format!(
            "{conflicts} 条 id 与现有条目冲突，已重新生成（不覆盖现有）"
        ));
    }
    let active = entries.iter().filter(|e| e.on).count();
    if active > 0 {
        warnings.push(format!("{active} 条将立即生效"));
    }
    Ok(ImportParse {
        entries,
        invalid_count,
        warnings,
    })
}

/// 归档单条校验映射：Ok(None) = 非法剔除；Ok(Some) = 合法（id 冲突时已重生成）
fn parse_archive_entry(
    item: &serde_json::Value,
    seen_ids: &mut std::collections::HashSet<String>,
) -> std::result::Result<Option<Entry>, String> {
    let Some(o) = item.as_object() else {
        return Err("条目不是对象".to_string());
    };
    // 携带软删时间戳 = 回收站残留（v0.2 导出永不产生），剔除防复活
    if o.get("deleted_at_ms").and_then(|x| x.as_i64()).is_some() {
        return Err("条目携带 deleted_at_ms（回收站残留）".to_string());
    }
    let title = o
        .get("title")
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    let title = if title.is_empty() {
        "未命名".to_string()
    } else {
        title
    };
    let kind = match o.get("kind").and_then(|x| x.as_str()) {
        None | Some("local") => EntryKind::Local,
        Some("remote") => EntryKind::Remote,
        Some(other) => return Err(format!("未知 kind: {other}")),
    };
    let content = o.get("content").and_then(|x| x.as_str()).unwrap_or("");
    if content.len() > IMPORT_MAX_CONTENT_BYTES {
        return Err(format!("正文超限（{} 字节）", content.len()));
    }
    let mut url = None;
    let mut refresh_interval_sec = None;
    if kind == EntryKind::Remote {
        let u = o.get("url").and_then(|x| x.as_str()).unwrap_or("");
        if !(u.starts_with("http://") || u.starts_with("https://")) {
            return Err(format!("remote 条目 url 非法: {u}"));
        }
        url = Some(u.to_string());
        match o.get("refresh_interval_sec") {
            None | Some(serde_json::Value::Null) => {}
            Some(v) => {
                let sec = v.as_u64().ok_or("refresh_interval_sec 非法")?;
                if sec < 60 {
                    return Err(format!("refresh_interval_sec {sec} < 60"));
                }
                refresh_interval_sec = Some(sec);
            }
        }
    } else if o.get("url").and_then(|x| x.as_str()).is_some() {
        return Err("local 条目不得携带 url".to_string());
    }
    let id = match o.get("id").and_then(|x| x.as_str()) {
        Some(id) if !id.is_empty() && !seen_ids.contains(id) => {
            seen_ids.insert(id.to_string());
            id.to_string()
        }
        // 缺失/空/与现有或批内冲突 → 重生成 UUID（追加合并不覆盖）
        other => {
            let _ = other;
            let new_id = loop {
                let cand = uuid::Uuid::new_v4().to_string();
                if !seen_ids.contains(&cand) {
                    seen_ids.insert(cand.clone());
                    break cand;
                }
            };
            new_id
        }
    };
    Ok(Some(Entry {
        id,
        title,
        kind,
        on: o.get("on").and_then(|x| x.as_bool()).unwrap_or(false),
        content: content.to_string(),
        url,
        refresh_interval_sec,
        last_refresh_ms: None,
        deleted_at_ms: None,
        last_refresh_error: None,
    }))
}

// ---------------------------------------------------------------------------
// SwitchHosts 4.x 导入（design.md §7.2）
// ---------------------------------------------------------------------------

#[derive(Default)]
struct ImportOutcome {
    config: Config,
    /// remote 条目无缓存正文的 id 列表（导入后需立即刷新）
    needs_refresh: Vec<String>,
}

/// 参数化的导入实现（`sh_dir` 可注入，供测试用 fixture）
fn inner_import(sh_dir: &Path) -> Result<ImportOutcome> {
    let tree_path = sh_dir.join("data").join("list").join("tree.json");
    if !tree_path.exists() {
        info!(
            "未发现旧版 SwitchHosts 数据（{}），使用空配置",
            tree_path.display()
        );
        return Ok(ImportOutcome::default());
    }

    // 正文池：data/collection/hosts/data/*.json 的 {id, content}；id=="0" 是系统
    // hosts 快照，不是条目（design.md §2.1），跳过
    let mut contents: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    let data_dir = sh_dir
        .join("data")
        .join("collection")
        .join("hosts")
        .join("data");
    if data_dir.is_dir() {
        for file in fs::read_dir(&data_dir)?.flatten() {
            let p = file.path();
            if p.extension().and_then(|e| e.to_str()) != Some("json") {
                continue;
            }
            let Ok(raw) = fs::read_to_string(&p) else {
                warn!("跳过不可读文件: {}", p.display());
                continue;
            };
            let Ok(v) = serde_json::from_str::<serde_json::Value>(&raw) else {
                warn!("跳过非法 JSON: {}", p.display());
                continue;
            };
            let Some(id) = v.get("id").and_then(|x| x.as_str()) else {
                continue;
            };
            if id == "0" {
                continue;
            }
            if let Some(content) = v.get("content").and_then(|x| x.as_str()) {
                contents.insert(id.to_string(), content.to_string());
            }
        }
    } else {
        warn!("旧版正文目录不存在: {}", data_dir.display());
    }

    // 条目树：remote/local 逐条映射，folder 忽略并记日志
    let tree_raw = fs::read_to_string(&tree_path)
        .with_context(|| format!("读取旧版条目树失败: {}", tree_path.display()))?;
    let tree: serde_json::Value = serde_json::from_str(&tree_raw)
        .with_context(|| format!("旧版条目树非法: {}", tree_path.display()))?;
    let Some(nodes) = tree.as_array() else {
        // 合法 JSON 但非数组 = 结构性损坏（格式升级/文件损坏），与非法 JSON
        // 同道走失败：不得按「无旧数据」落盘空 config 永久放弃导入（审计 I-4）
        return Err(anyhow::anyhow!(
            "旧版条目树不是数组（结构性损坏）: {}",
            tree_path.display()
        ));
    };

    let mut entries = Vec::new();
    let mut needs_refresh = Vec::new();
    for node in nodes {
        let node_type = node.get("type").and_then(|x| x.as_str()).unwrap_or("");
        let id = node
            .get("id")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_string();
        let title = node
            .get("title")
            .and_then(|x| x.as_str())
            .unwrap_or("未命名")
            .to_string();
        let on = node.get("on").and_then(|x| x.as_bool()).unwrap_or(false);
        match node_type {
            "remote" => {
                let url = node
                    .get("url")
                    .and_then(|x| x.as_str())
                    .unwrap_or("")
                    .to_string();
                let interval = node
                    .get("refresh_interval")
                    .and_then(|x| x.as_u64())
                    .unwrap_or(3600);
                let content = contents.get(&id).cloned().unwrap_or_default();
                if content.is_empty() {
                    needs_refresh.push(id.clone());
                }
                entries.push(Entry {
                    id: id.clone(), // 保留原 UUID
                    title,
                    kind: EntryKind::Remote,
                    on,
                    content,
                    url: Some(url),
                    refresh_interval_sec: Some(interval),
                    last_refresh_ms: None,
                    deleted_at_ms: None,
                    last_refresh_error: None,
                });
            }
            "local" => {
                let content = contents.get(&id).cloned().unwrap_or_default();
                entries.push(Entry {
                    id: id.clone(),
                    title,
                    kind: EntryKind::Local,
                    on,
                    content,
                    url: None,
                    refresh_interval_sec: None,
                    last_refresh_ms: None,
                    deleted_at_ms: None,
                    last_refresh_error: None,
                });
            }
            "folder" => {
                info!("忽略 folder 节点: {title}（拍平策略）");
            }
            other => {
                warn!("忽略未知节点类型 {other:?}: {title}");
            }
        }
    }

    Ok(ImportOutcome {
        config: Config {
            version: 1,
            entries,
            settings: Default::default(),
        },
        needs_refresh,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil;
    use std::fs;

    /// 构造旧版 SwitchHosts 数据 fixture：remote（有缓存）/ remote（无缓存）/
    /// local / folder / 未知类型 + id=="0" 系统快照
    fn make_fixture(
        root: &Path,
    ) -> (
        String, /*remote-with-cache id*/
        String, /*remote-no-cache id*/
    ) {
        let data = root.join("data");
        fs::create_dir_all(data.join("list")).unwrap();
        fs::create_dir_all(data.join("collection/hosts/data")).unwrap();

        fs::write(
            data.join("list/tree.json"),
            r#"[
            {"type":"remote","id":"uuid-remote-cache","title":"GitHub520","url":"https://raw.hellogithub.com/hosts","refresh_interval":1800,"on":true},
            {"type":"remote","id":"uuid-remote-empty","title":"empty-remote","url":"https://x.test/h","refresh_interval":9999,"on":false},
            {"type":"local","id":"uuid-local","title":"dev","on":true},
            {"type":"folder","id":"uuid-folder","title":"分组","expanded":true},
            {"type":"weird","id":"uuid-weird","title":"?"},
            {"type":"local","id":"uuid-notitle","on":false}
        ]"#,
        )
        .unwrap();

        let d = data.join("collection/hosts/data");
        // id=="0" 系统快照（必须跳过）
        fs::write(
            d.join("0.json"),
            r#"{"id":"0","content":"0.0.0.0 snapshot","_id":"0"}"#,
        )
        .unwrap();
        fs::write(
            d.join("1.json"),
            r#"{"id":"uuid-remote-cache","content":"140.82.113.25 alive.github.com","_id":"1"}"#,
        )
        .unwrap();
        fs::write(
            d.join("2.json"),
            r#"{"id":"uuid-local","content":"127.0.0.1 dev.local","_id":"2"}"#,
        )
        .unwrap();
        // remote-empty 无缓存文件
        (
            String::from("uuid-remote-cache"),
            String::from("uuid-remote-empty"),
        )
    }

    #[tokio::test]
    async fn t_import_fixture() {
        let _g = testutil::io_lock();
        let root = testutil::test_root().join("switchhosts-fixture");
        let _ = fs::remove_dir_all(&root);
        let (cache_id, empty_id) = make_fixture(&root);

        let outcome = inner_import(&root).expect("导入应成功");
        let entries = &outcome.config.entries;
        // 5 个非 folder/未知节点：2 remote + 2 local（含未命名）
        assert_eq!(entries.len(), 4, "folder 与未知类型被忽略");
        // remote（有缓存）
        let rc = entries.iter().find(|e| e.id == cache_id).unwrap();
        assert_eq!(rc.title, "GitHub520");
        assert!(rc.on);
        assert_eq!(rc.url.as_deref(), Some("https://raw.hellogithub.com/hosts"));
        assert_eq!(rc.refresh_interval_sec, Some(1800));
        assert!(rc.content.contains("140.82.113.25"));
        // remote（无缓存）→ needs_refresh
        assert_eq!(outcome.needs_refresh, vec![empty_id.clone()]);
        let re = entries.iter().find(|e| e.id == empty_id).unwrap();
        assert_eq!(re.refresh_interval_sec, Some(9999), "interval 原样继承");
        assert!(re.content.is_empty());
        // local
        let lc = entries.iter().find(|e| e.id == "uuid-local").unwrap();
        assert_eq!(lc.content, "127.0.0.1 dev.local");
        // 缺 title → 「未命名」
        let nt = entries.iter().find(|e| e.id == "uuid-notitle").unwrap();
        assert_eq!(nt.title, "未命名");
        // id=="0" 快照不入池
        assert!(!entries.iter().any(|e| e.content.contains("snapshot")));
        // 清理 fixture
        let _ = fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn t_load_or_import_existing_config_no_reimport() {
        let _g = testutil::io_lock();
        testutil::test_root();
        // 预置合法 config.json → 直接读它，不触发导入
        let config = Config {
            entries: vec![Entry {
                id: "only".into(),
                title: "t".into(),
                kind: EntryKind::Local,
                on: true,
                content: "1.2.3.4 a".into(),
                url: None,
                refresh_interval_sec: None,
                last_refresh_ms: None,
                deleted_at_ms: None,
                last_refresh_error: None,
            }],
            ..Default::default()
        };
        save(&config).unwrap();
        let (loaded, needs, startup) = load_or_import().unwrap();
        assert_eq!(loaded.entries.len(), 1);
        assert_eq!(loaded.entries[0].id, "only");
        assert!(needs.is_empty());
        // r5b-plan §4.3 t_startup_loaded 场景并入本测（同前置：config.json 存在）
        assert_eq!(startup, StartupLoad::Loaded, "既有 config 走正常加载无横幅");
    }

    /// sh override 目录（test_root() 初始化时指向 `<test_root>/.SwitchHosts`），
    /// 各测试自行清理重建其内容（OnceLock 全进程一次，路径固定）
    fn sh_dir() -> PathBuf {
        testutil::test_root().join(".SwitchHosts")
    }

    #[tokio::test]
    async fn t_startup_imported_counts() {
        let _g = testutil::io_lock();
        testutil::test_root();
        let _ = fs::remove_file(config_path());
        let root = sh_dir();
        let _ = fs::remove_dir_all(&root);
        make_fixture(&root);

        let (config, needs, startup) = load_or_import().unwrap();
        assert_eq!(
            startup,
            StartupLoad::Imported {
                entries: 4,
                remote_pending: 1
            },
            "导入计数：4 条目（folder/未知忽略）+ 1 个无缓存 remote"
        );
        assert_eq!(config.entries.len(), 4);
        assert_eq!(needs.len(), 1);
        // config.json 已落盘：下次启动走 Loaded 不再重导
        assert!(config_path().exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn t_startup_no_legacy_dir_missing() {
        let _g = testutil::io_lock();
        testutil::test_root();
        let _ = fs::remove_file(config_path());
        let root = sh_dir();
        let _ = fs::remove_dir_all(&root);

        let (_, _, startup) = load_or_import().unwrap();
        assert_eq!(
            startup, StartupLoad::NoLegacyEntries,
            "目录不存在与 0 条同语义：用户关心的是旧条目拿到没有"
        );
        // 确认无旧数据 → 空配置落盘（既有导入语义），下次启动不再走导入
        assert!(config_path().exists());
    }

    #[tokio::test]
    async fn t_startup_no_legacy_folders_only() {
        let _g = testutil::io_lock();
        testutil::test_root();
        let _ = fs::remove_file(config_path());
        let root = sh_dir();
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("data/list")).unwrap();
        fs::write(
            root.join("data/list/tree.json"),
            r#"[{"type":"folder","id":"f1","title":"分组"}]"#,
        )
        .unwrap();

        let (_, _, startup) = load_or_import().unwrap();
        assert_eq!(startup, StartupLoad::NoLegacyEntries, "tree 全 folder = 0 条");
        let _ = fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn t_startup_failed_no_config_written() {
        let _g = testutil::io_lock();
        testutil::test_root();
        let _ = fs::remove_file(config_path());
        let root = sh_dir();
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("data/list")).unwrap();
        fs::write(root.join("data/list/tree.json"), "{not valid json").unwrap();

        let (config, needs, startup) = load_or_import().unwrap();
        let StartupLoad::ImportFailed { reason } = &startup else {
            panic!("应为 ImportFailed，实际 {startup:?}");
        };
        assert!(reason.contains("旧版条目树非法"), "原因链可读: {reason}");
        assert_eq!(config.entries.len(), 0, "失败以空配置启动");
        assert!(needs.is_empty());
        // 失败不落盘 config.json：下次启动重试导入（瞬时失败不被永久化）
        assert!(!config_path().exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn t_startup_failed_non_array_tree() {
        // tree.json 合法 JSON 但非数组（结构损坏/格式升级）→ 与非法 JSON 同道：
        // ImportFailed、不落盘、下次重试——不得按「无旧数据」落盘空 config
        // 永久放弃导入（审计 I-4）
        let _g = testutil::io_lock();
        testutil::test_root();
        let _ = fs::remove_file(config_path());
        let root = sh_dir();
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("data/list")).unwrap();
        fs::write(root.join("data/list/tree.json"), r#"{"nodes":[]}"#).unwrap();

        let (_, _, startup) = load_or_import().unwrap();
        assert!(
            matches!(startup, StartupLoad::ImportFailed { .. }),
            "非数组 tree 是结构性损坏，不得报 NoLegacyEntries"
        );
        assert!(!config_path().exists(), "失败不落盘 config.json");
        let _ = fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn t_load_or_import_corrupt_config_errors_without_overwrite() {
        let _g = testutil::io_lock();
        testutil::test_root();
        let path = config_path();
        let _ = fs::remove_file(&path);
        fs::write(&path, "{not valid json").unwrap();
        let r = load_or_import();
        assert!(r.is_err(), "损坏 config 必须显式报错");
        // 文件未被覆盖
        assert_eq!(fs::read_to_string(&path).unwrap(), "{not valid json");
        let _ = fs::remove_file(&path);
    }

    #[tokio::test]
    async fn t_migration_cleans_soft_deleted_entries() {
        // v0.5 回收站移除迁移（ui-style.md §8.7 必过单测，四断言）：
        // 旧 config 含软删残留 → 物理移除 + 回写 + 不复活
        let _g = testutil::io_lock();
        testutil::test_root();
        let path = config_path();
        let _ = fs::remove_file(&path);
        // 手工构造旧版 config：1 活跃 + 1 软删（带 deleted_at_ms）
        fs::write(
            &path,
            r#"{
              "version": 1,
              "entries": [
                {"id":"alive","title":"alive","kind":"local","on":true,"content":"1.2.3.4 alive.local"},
                {"id":"trashed","title":"trashed","kind":"local","on":true,"content":"1.2.3.4 trashed.local","deleted_at_ms":1234567890}
              ],
              "settings": {"mcp_enabled":true,"mcp_port":17877,"flush_dns_after_apply":true,"autostart":false}
            }"#,
        )
        .unwrap();
        let (config, needs, _) = load_or_import().unwrap();
        // 断言 1：entries 不含软删条目
        assert_eq!(config.entries.len(), 1);
        assert_eq!(config.entries[0].id, "alive");
        assert!(needs.is_empty());
        // 断言 2：rendered_block 不含其映射（活跃条目做对照）
        let block = crate::hosts::render_block(&[crate::hosts::RenderEntry {
            title: &config.entries[0].title,
            origin: crate::hosts::Origin::Local,
            content: &config.entries[0].content,
        }]);
        assert!(block.contains("alive.local"));
        assert!(!block.contains("trashed.local"));
        // 断言 3：回写后的序列化输出无该条目、无 deleted_at_ms 字段
        let saved = fs::read_to_string(&path).unwrap();
        assert!(!saved.contains("trashed"), "回写后无软删条目");
        assert!(!saved.contains("deleted_at_ms"), "字段退役不再序列化");
        // 断言 4（回写幂等）：二次加载不再清理（无日志可断言处，用行为等价断言）
        let (config2, _, _) = load_or_import().unwrap();
        assert_eq!(config2.entries.len(), 1, "二次加载稳定");
        let _ = fs::remove_file(&path);
    }

    #[tokio::test]
    async fn t_export_entries_json_roundtrip() {
        // 导出全部条目（v0.5 无软删概念），归档 JSON 可被反序列化回来（roundtrip）
        let mut e1 = Entry {
            id: "a".into(),
            title: "local-1".into(),
            kind: EntryKind::Local,
            on: true,
            content: "1.2.3.4 a.local".into(),
            url: None,
            refresh_interval_sec: None,
            last_refresh_ms: None,
            deleted_at_ms: None,
            last_refresh_error: None,
        };
        let e2 = Entry {
            id: "b".into(),
            title: "remote-1".into(),
            kind: EntryKind::Remote,
            on: false,
            content: String::new(),
            url: Some("http://x.test/h".into()),
            refresh_interval_sec: Some(3600),
            last_refresh_ms: None,
            deleted_at_ms: None,
            last_refresh_error: None,
        };
        e1.last_refresh_ms = Some(999);
        let json = export_entries_json(&[e1.clone(), e2]).unwrap();
        let v: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(v["version"], 1, "自描述版本号");
        let arr = v["entries"].as_array().unwrap();
        assert_eq!(arr.len(), 2);
        assert!(
            v.get("settings").is_none(),
            "导出不含 settings（§2.5 定位）"
        );
        // roundtrip：entries 数组可解析回 Vec<Entry>，字段不丢
        let back: Vec<Entry> = serde_json::from_value(v["entries"].clone()).unwrap();
        assert_eq!(back.len(), 2);
        assert_eq!(back[0].content, e1.content);
        assert_eq!(back[0].last_refresh_ms, Some(999));
        assert_eq!(back[1].url.as_deref(), Some("http://x.test/h"));
        assert_eq!(back[1].refresh_interval_sec, Some(3600));

        // write_export_bytes 原子写：内容一致
        let _g = testutil::io_lock();
        testutil::test_root();
        let out = config_dir().join("export-test.json");
        write_export_bytes(&out, json.as_bytes()).unwrap();
        assert_eq!(fs::read_to_string(&out).unwrap(), json);
        let _ = fs::remove_file(&out);
    }

    // -- 导入解析（ui-style.md §8.5 双格式）-----------------------------------

    #[test]
    fn t_parse_import_hosts_text() {
        let raw = "127.0.0.1 a.local\n# comment\n10.0.0.1 b.local\n";
        let p = parse_import(raw, "github520", &[]).unwrap();
        assert_eq!(p.entries.len(), 1);
        let e = &p.entries[0];
        assert_eq!(e.kind, EntryKind::Local);
        assert!(e.on, "hosts 文本导入默认启用");
        assert_eq!(e.title, "github520");
        assert_eq!(e.content, raw);
        assert!(p.warnings.iter().any(|w| w.contains("立即生效")));
        // BOM 剥离
        let p2 = parse_import("\u{feff}127.0.0.1 c.local", "t", &[]).unwrap();
        assert!(!p2.entries[0].content.contains('\u{feff}'));
        // 空文件 → Err
        assert!(parse_import("   \n", "t", &[]).is_err());
    }

    #[test]
    fn t_parse_import_archive() {
        let raw = r#"{"version":1,"entries":[
            {"id":"a1","title":"dev","kind":"local","on":true,"content":"1.2.3.4 dev"},
            {"id":"a2","title":"r","kind":"remote","on":false,"content":"","url":"https://x.test/h","refresh_interval_sec":1800},
            {"id":"","title":"noid","kind":"local","on":false,"content":""},
            {"id":"dup1","title":"dup","kind":"local","on":false,"content":""},
            {"id":"bad-url","title":"bad","kind":"remote","on":false,"content":"","url":"ftp://x"},
            {"id":"bad-int","title":"bad2","kind":"remote","on":false,"content":"","url":"https://x.test/h","refresh_interval_sec":30},
            {"title":" nokind","on":true,"content":"5.6.7.8 k"}
        ]}"#;
        // existing 含 a1（冲突重生成）与 dup1
        let p = parse_import(raw, "t", &["a1".to_string(), "dup1".to_string()]).unwrap();
        assert_eq!(
            p.entries.len(),
            5,
            "4 合法 + 1 缺 kind 兜底 local；2 非法剔除"
        );
        assert_eq!(p.invalid_count, 2, "bad-url 与 bad-int 剔除");
        // a1 与 existing 冲突 → 重生成；a2 不冲突 → 保留原 id
        assert_ne!(p.entries[0].id, "a1", "冲突 id 重生成");
        let a2 = p.entries.iter().find(|e| e.title == "r").unwrap();
        assert_eq!(a2.id, "a2", "非冲突 id 原样保留");
        let noid = p.entries.iter().find(|e| e.title == "noid").unwrap();
        assert_ne!(noid.id, "", "缺 id → 重生成");
        let dup = p.entries.iter().find(|e| e.title == "dup").unwrap();
        assert_ne!(dup.id, "dup1", "冲突 id → 重生成，不覆盖现有");
        let nokind = p.entries.iter().find(|e| e.title == "nokind").unwrap();
        assert_eq!(nokind.kind, EntryKind::Local, "kind 缺省 local");
        assert!(nokind.on, "on 原值保留");
        assert!(p.warnings.iter().any(|w| w.contains("不合法已剔除")));
        assert!(p.warnings.iter().any(|w| w.contains("冲突")));
        // 全部非法 → Err
        assert!(
            parse_import(
                r#"{"version":1,"entries":[{"id":"x","kind":"remote","url":"ftp://y"}]}"#,
                "t",
                &[]
            )
            .is_err()
        );
    }

    #[test]
    fn t_parse_import_rejects_non_archive_json_and_trash_residue() {
        // JSON 成立但非归档结构 → 显式报错（不静默当 hosts 文本）
        for bad in [
            r#"{"version":2,"entries":[]}"#,
            r#"{"entries":[]}"#,
            r#"[{"id":"x"}]"#,
            r#"{"foo":"bar"}"#,
        ] {
            let err = parse_import(bad, "t", &[]).unwrap_err();
            assert!(err.contains("归档结构"), "非归档 JSON 报错: {err}");
        }
        // 归档内携带 deleted_at_ms（回收站残留）→ 剔除防复活
        let raw = r#"{"version":1,"entries":[
            {"id":"ok","title":"ok","kind":"local","on":false,"content":""},
            {"id":"t1","title":"t","kind":"local","on":true,"content":"1.2.3.4 t","deleted_at_ms":999}
        ]}"#;
        let p = parse_import(raw, "t", &[]).unwrap();
        assert_eq!(p.entries.len(), 1);
        assert_eq!(p.entries[0].id, "ok");
        assert_eq!(p.invalid_count, 1);
    }

    // -- 目录解析 fail-fast（config-dir-failfast）------------------------------
    // D8 口径：只测纯函数 resolve_*_from，不触 resolve_config_dir() /
    // resolve_home_dir() 外壳——RESOLVED OnceLock 一旦 set 全进程不可变，
    // 测试不得污染全局（否则同进程其余测试的非确定性依赖）

    #[test]
    fn t_resolve_config_from_none_is_err() {
        // bug 复现：旧行为 None 静默回退 "."（配置落点随进程 cwd 漂移），
        // 新行为显式 Err 且消息可读
        let err = resolve_config_from(None).unwrap_err();
        assert!(
            err.to_string().contains("无法确定配置目录"),
            "消息可读: {err}"
        );
    }

    #[test]
    fn t_resolve_config_from_some_joins() {
        let p = PathBuf::from(r"C:\Users\demo\AppData\Roaming");
        assert_eq!(
            resolve_config_from(Some(p.clone())).unwrap(),
            p.join("rust-switchhosts"),
            "config 目录 = 系统应用数据目录 + rust-switchhosts"
        );
    }

    #[test]
    fn t_resolve_home_from_none_is_err() {
        // 同病复现：旧行为 home None 静默回退 "."（cwd 误读 → 找不到旧目录
        // → NoLegacyEntries → 首启导入一次语义下永久放弃旧版数据导入）
        let err = resolve_home_from(None).unwrap_err();
        assert!(
            err.to_string().contains("无法确定用户主目录"),
            "消息可读: {err}"
        );
    }

    #[test]
    fn t_resolve_home_from_some_is_identity() {
        // 恒等：home 纯函数不做 join——.SwitchHosts 拼接属 switchhosts_dir
        // 的 RESOLVED 分支（与 testutil OVERRIDE 预拼语义一致，r2-I-1）
        let p = PathBuf::from(r"C:\Users\demo");
        assert_eq!(
            resolve_home_from(Some(p.clone())).unwrap(),
            p,
            "恒等返回，无 join"
        );
    }
}
