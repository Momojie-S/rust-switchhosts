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

/// 测试专用：重定向 config 目录与系统 hosts 路径（OnceLock，仅可设置一次，
/// 由 `testutil::test_root()` 统一初始化）
#[cfg(test)]
pub fn set_test_overrides(config_dir: PathBuf, hosts_path: PathBuf) {
    let _ = OVERRIDE_CONFIG_DIR.set(config_dir);
    let _ = OVERRIDE_HOSTS_PATH.set(hosts_path);
}

/// `%APPDATA%\rust-switchhosts`
pub fn config_dir() -> PathBuf {
    OVERRIDE_CONFIG_DIR.get().cloned().unwrap_or_else(|| {
        dirs::config_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join("rust-switchhosts")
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

/// 启动时加载配置；config.json 不存在则执行一次 SwitchHosts 导入并落盘。
/// config.json 损坏时显式报错（design.md §5：初始化失败要给明确报错），不自动覆盖。
/// 返回 `(配置, 导入后需立即刷新的 remote 条目 id)`。
pub fn load_or_import() -> Result<(Config, Vec<String>)> {
    let path = config_path();
    if path.exists() {
        let raw = fs::read_to_string(&path)
            .with_context(|| format!("读取配置失败: {}", path.display()))?;
        let config: Config = serde_json::from_str(&raw).with_context(|| {
            format!(
                "config.json 解析失败（不自动覆盖，请手工修复或删除该文件后重启以重新导入）: {}",
                path.display()
            )
        })?;
        let needs = config
            .entries
            .iter()
            .filter(|e| e.active() && e.kind == EntryKind::Remote && e.content.is_empty())
            .map(|e| e.id.clone())
            .collect();
        return Ok((config, needs));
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
            Ok((outcome.config, outcome.needs_refresh))
        }
        Err(e) => {
            // 旧数据存在但读取失败：本次以空配置启动、不落盘，下次启动重试导入
            warn!("SwitchHosts 导入失败（不落盘 config.json，下次启动重试）: {e:#}");
            Ok((Config::default(), Vec::new()))
        }
    }
}

fn switchhosts_dir() -> PathBuf {
    dirs::home_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".SwitchHosts")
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

/// 活跃条目归档 JSON（**不含 settings**：post_apply_cmd 是提权进程执行的任意
/// 命令行，随任选路径落盘违背最小暴露；**不含软删条目**：导出语义 = 当前
/// 生效数据集）。`write_to` 落盘由调用方（UI 经 rfd 选路径）负责。
pub fn export_entries_json(entries: &[Entry]) -> Result<String> {
    let archive = serde_json::json!({
        "version": EXPORT_VERSION,
        "entries": entries.iter().filter(|e| e.active()).collect::<Vec<_>>(),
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
        warn!("旧版条目树不是数组，按空树处理");
        return Ok(ImportOutcome::default());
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
            }],
            ..Default::default()
        };
        save(&config).unwrap();
        let (loaded, needs) = load_or_import().unwrap();
        assert_eq!(loaded.entries.len(), 1);
        assert_eq!(loaded.entries[0].id, "only");
        assert!(needs.is_empty());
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
    async fn t_export_entries_json_roundtrip_and_filters() {
        // 导出只含活跃条目（软删过滤），归档 JSON 可被反序列化回来（roundtrip）
        let e1 = Entry {
            id: "a".into(),
            title: "local-1".into(),
            kind: EntryKind::Local,
            on: true,
            content: "1.2.3.4 a.local".into(),
            url: None,
            refresh_interval_sec: None,
            last_refresh_ms: None,
            deleted_at_ms: None,
        };
        let mut e2 = e1.clone();
        e2.id = "b".into();
        e2.kind = EntryKind::Remote;
        e2.url = Some("http://x.test/h".into());
        e2.deleted_at_ms = Some(1234567890);
        let json = export_entries_json(&[e1.clone(), e2]).unwrap();
        let v: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(v["version"], 1, "自描述版本号");
        let arr = v["entries"].as_array().unwrap();
        assert_eq!(arr.len(), 1, "软删条目不进导出");
        assert_eq!(arr[0]["id"], "a");
        assert!(
            v.get("settings").is_none(),
            "导出不含 settings（§2.5 定位）"
        );
        // roundtrip：entries 数组可解析回 Vec<Entry>
        let back: Vec<Entry> = serde_json::from_value(v["entries"].clone()).unwrap();
        assert_eq!(back.len(), 1);
        assert_eq!(back[0].content, e1.content);

        // write_export_bytes 原子写：内容一致
        let _g = testutil::io_lock();
        testutil::test_root();
        let out = config_dir().join("export-test.json");
        write_export_bytes(&out, json.as_bytes()).unwrap();
        assert_eq!(fs::read_to_string(&out).unwrap(), json);
        let _ = fs::remove_file(&out);
    }
}
