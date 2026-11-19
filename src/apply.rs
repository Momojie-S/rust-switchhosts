//! 写系统 hosts：冲突检测 → 备份 → 原子写 → flushdns（唯一允许写系统 hosts 的路径，
//! hosts-merge.md §5）。阻塞式函数，调用方负责放到 spawn_blocking，
//! 并由 state 层的 io_gate 保证进程内串行。
//!
//! 冲突检测（r5b-plan §2）：磁盘上自有标记区块 ≠ 上次成功写入的区块（快照文件
//! `%APPDATA%\rust-switchhosts\hosts.last`）= 外部修改。快照的读、写与写盘全部
//! 在 io_gate 内完成（本模块仅被 gate 内调用），并发 apply 不会读到交叉态。

use crate::hosts;
use crate::store;
use anyhow::{Context, Result};
use log::{info, warn};
use std::fs;
use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::process::Command;

/// `CREATE_NO_WINDOW`：GUI 进程 spawn 控制台程序时避免闪黑窗
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// 冲突处理策略（r5b-plan §2.3）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConflictPolicy {
    /// GUI 路径：检出冲突即跳过写盘、置 pending_conflict 由模态二选一
    Ask,
    /// MCP 写工具/模态解决路径：检出冲突仍照常覆写（备份先行），以
    /// `external_overwritten` 显式回告（不静默）
    Overwrite,
}

/// checked 写盘结果：Applied（含失败报告）或 Conflict（仅 Ask 策略产生，
/// 此时不备份不写盘，外部内容原样留在磁盘）
#[derive(Debug)]
pub enum ApplyCheck {
    Applied(ApplyReport),
    Conflict {
        disk_block: Option<String>,
        expected_block: Option<String>,
    },
}

#[derive(Debug, Clone)]
pub struct ApplyReport {
    pub ok: bool,
    pub bytes_written: u64,
    pub backup_path: Option<String>,
    pub legacy_stripped: bool,
    /// 合并后全文的可疑行数（feature-pack-v0.2.md §2.8，提示性统计不阻断）
    pub invalid_lines: usize,
    pub error: Option<String>,
    /// 本次写入前检出区块外部修改且策略为 Overwrite（覆写成功）。MCP 响应映射为
    /// `external_block_overwritten` 显式回告；GUI 不单独展示（模态/状态栏已承载）
    pub external_overwritten: bool,
}

impl ApplyReport {
    fn fail(err: String) -> Self {
        Self {
            ok: false,
            bytes_written: 0,
            backup_path: None,
            legacy_stripped: false,
            invalid_lines: 0,
            error: Some(err),
            external_overwritten: false,
        }
    }

    /// Ask 策略检出冲突的跳写报告（ok=false 显式反馈，AGENTS.md §4.4：
    /// 不是静默失败——冲突模态/状态栏「待处理」段同步可见）
    pub fn conflict_skipped() -> Self {
        Self::fail("系统 hosts 区块存在外部修改，待确认处理（见冲突弹窗或状态栏）".into())
    }
}

/// 冲突检测快照路径（config_dir 可被测试重定向；r5b-plan §2.2）
fn snapshot_path() -> PathBuf {
    store::config_dir().join("hosts.last")
}

/// 读快照：缺失/空 → None（真首跑或降级）；其他读失败 → None + 日志留痕
/// （检测降级为「本会话不判冲突」，写盘成功后重建快照）
fn load_snapshot() -> Option<String> {
    match fs::read_to_string(snapshot_path()) {
        Ok(s) => {
            let s = s.trim_end_matches(['\n', '\r']).to_string();
            if s.is_empty() {
                None
            } else {
                Some(s)
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => {
            warn!("读冲突检测快照失败（本会话检测降级，写盘成功后重建）: {e}");
            None
        }
    }
}

/// 原子写快照（tmp + rename）；失败仅日志——检测降级，不影响本次写盘结果
fn save_snapshot(block: &str) {
    let path = snapshot_path();
    let Some(dir) = path.parent() else {
        return;
    };
    if let Err(e) = fs::create_dir_all(dir) {
        warn!("创建快照目录失败: {e}");
        return;
    }
    let tmp = dir.join(format!("hosts.last-{}.tmp", uuid::Uuid::new_v4().simple()));
    let r = fs::write(&tmp, block).and_then(|_| fs::rename(&tmp, &path));
    if let Err(e) = r {
        let _ = fs::remove_file(&tmp);
        warn!("写冲突检测快照失败（下次 apply 检测降级）: {e}");
    }
}

/// checked 写盘流程（hosts-merge.md §5 + r5b-plan §2）。任何一步失败都以
/// ok=false 显式上抛；Ask 策略检出冲突返回 [`ApplyCheck::Conflict`]。
pub fn apply_system_hosts_checked(
    rendered_block: &str,
    flush_dns: bool,
    policy: ConflictPolicy,
) -> ApplyCheck {
    match apply_inner_checked(rendered_block, flush_dns, policy) {
        Ok(flow) => match flow {
            ApplyFlow::Done(r) => ApplyCheck::Applied(r),
            ApplyFlow::Conflict {
                disk_block,
                expected_block,
            } => ApplyCheck::Conflict {
                disk_block,
                expected_block,
            },
        },
        Err(e) => ApplyCheck::Applied(ApplyReport::fail(format!("{e:#}"))),
    }
}

enum ApplyFlow {
    Done(ApplyReport),
    Conflict {
        disk_block: Option<String>,
        expected_block: Option<String>,
    },
}

fn apply_inner_checked(
    rendered_block: &str,
    flush_dns: bool,
    policy: ConflictPolicy,
) -> Result<ApplyFlow> {
    let hosts_path = store::hosts_path();

    // 1. 读系统 hosts。严格 UTF-8 解码——失败则显式报错（不写盘、不备份：
    //    解码在读入步即失败，备份步骤未达，原文件原样不动；hosts-merge.md
    //    §5 编码条款；lossy 会把非 UTF-8 字节永久替换为 U+FFFD）
    let raw = fs::read(&hosts_path)
        .with_context(|| format!("读取系统 hosts 失败: {}", hosts_path.display()))?;
    let original = String::from_utf8(raw.clone()).with_context(|| {
        format!(
            "系统 hosts 不是合法 UTF-8（拒绝写入以防逐字节损坏，请手工检查 {}）",
            hosts_path.display()
        )
    })?;

    // 2. 冲突检测（读盘成功后、备份与写盘前；r5b-plan §2.2）。比较对象 =
    //    上次成功写入的区块快照（两侧同 extract_managed_block 提取后比较）；
    //    expected=None（真首跑）不判冲突——唯一的盲写窗口，留痕为已接受残余风险
    let disk_block = hosts::extract_managed_block(&original);
    let expected = load_snapshot();
    let mut external_overwritten = false;
    if expected.is_some() && disk_block != expected {
        match policy {
            ConflictPolicy::Ask => {
                info!(
                    "检出系统 hosts 区块外部修改，Ask 策略跳过写盘（待 GUI 模态处理）"
                );
                return Ok(ApplyFlow::Conflict {
                    disk_block,
                    expected_block: expected,
                });
            }
            ConflictPolicy::Overwrite => {
                warn!(
                    "检出系统 hosts 区块外部修改，Overwrite 策略照常覆写（原内容进本次备份）"
                );
                external_overwritten = true;
            }
        }
    }

    // 3. 渲染 + 合并（纯函数）；顺带统计合并后全文可疑行数（提示性）
    let merged = hosts::merge_hosts(&original, rendered_block);
    let invalid_lines = hosts::count_suspicious_lines(&merged.content);
    if invalid_lines > 0 {
        warn!(
            "apply 全文含 {} 行可疑条目（详见 UI 状态栏/MCP 报告）",
            invalid_lines
        );
    }

    // 4. 备份（写盘前必做；备份失败必须阻断写 hosts）：滚动 hosts.bak；首次额外固定 hosts.bak-first
    let backup_dir = store::config_dir();
    fs::create_dir_all(&backup_dir)
        .with_context(|| format!("创建备份目录失败: {}", backup_dir.display()))?;
    let bak = backup_dir.join("hosts.bak");
    fs::write(&bak, &raw).with_context(|| format!("写滚动备份失败: {}", bak.display()))?;
    let bak_first = backup_dir.join("hosts.bak-first");
    if !bak_first.exists() {
        fs::write(&bak_first, &raw)
            .with_context(|| format!("写首次备份失败: {}", bak_first.display()))?;
        info!("首次备份已固定: {}", bak_first.display());
    } else if fs::metadata(&bak_first).map(|m| m.len()).unwrap_or(0) == 0 && !raw.is_empty() {
        warn!("hosts.bak-first 为空（可能曾被外部清空），本次以当前内容重建");
        let _ = fs::write(&bak_first, &raw);
    }

    // 5. 原子写：hosts 同目录临时文件（同卷）→ fs::rename 直接替换目标
    //    （Windows 语义 = MoveFileExW REPLACE_EXISTING，无「系统短暂无 hosts」窗口）。
    //    文件名带随机后缀防并发残留误用；失败清理 tmp。
    let tmp: PathBuf = hosts_path.with_extension(format!(
        "rust-switchhosts-{}.tmp",
        uuid::Uuid::new_v4().simple()
    ));
    fs::write(&tmp, merged.content.as_bytes())
        .with_context(|| format!("写临时文件失败: {}", tmp.display()))?;
    if let Err(e) = fs::rename(&tmp, &hosts_path) {
        let _ = fs::remove_file(&tmp);
        return Err(e)
            .with_context(|| format!("rename 到系统 hosts 失败: {}", hosts_path.display()));
    }

    // 6. flushdns：失败记录日志不阻断（hosts-merge.md §5.5）
    if flush_dns {
        flush_dns_now();
    }

    // 7. 快照更新（仅实际写盘成功后；Conflict 跳写不动快照，r5b-plan §2.2）
    save_snapshot(
        &hosts::extract_managed_block(&merged.content).unwrap_or_default(),
    );

    info!(
        "apply 完成：{} 字节，legacy_stripped={}，invalid_lines={}，external_overwritten={}",
        merged.content.len(),
        merged.legacy_stripped,
        invalid_lines,
        external_overwritten
    );
    Ok(ApplyFlow::Done(ApplyReport {
        ok: true,
        bytes_written: merged.content.len() as u64,
        backup_path: Some(bak.display().to_string()),
        legacy_stripped: merged.legacy_stripped,
        invalid_lines,
        error: None,
        external_overwritten,
    }))
}

/// 执行 `ipconfig /flushdns`（CREATE_NO_WINDOW 静默执行）；失败只记日志
pub fn flush_dns_now() {
    match Command::new("ipconfig")
        .arg("/flushdns")
        .creation_flags(CREATE_NO_WINDOW)
        .output()
    {
        Ok(out) if out.status.success() => {
            info!("flushdns 完成");
        }
        Ok(out) => {
            warn!(
                "flushdns 返回非零: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        Err(e) => {
            warn!("flushdns 执行失败: {e}");
        }
    }
}

/// apply 后置命令（feature-pack-v0.2.md §2.4）：`cmd /C <cmd>` 后台执行。
/// 调用方（state.apply_now）在 tokio 任务里 await 本函数，完成经
/// `ApplyStatus.post_cmd_error` 显式可见；15s 超时防挂起命令拖住后台任务。
/// 返回 None = 成功；Some = 失败原因。
pub async fn run_post_apply_cmd(cmd: &str) -> Option<String> {
    run_post_apply_cmd_with_timeout(cmd, std::time::Duration::from_secs(15)).await
}

/// 超时秒数参数化（生产 15s；测试用短超时覆盖超时分支）。
/// **超时路径 kill 子进程并 wait 收尾**（评审 P1-2：不残留提权 cmd 进程）。
/// 全部进程操作在单个 spawn_blocking 内完成（spawn + try_wait 轮询 + kill），
/// 外层 timeout 仅作 blocking 任务意外卡死的兜底。
pub async fn run_post_apply_cmd_with_timeout(
    cmd: &str,
    timeout: std::time::Duration,
) -> Option<String> {
    let cmd = cmd.trim().to_string();
    if cmd.is_empty() {
        return None;
    }
    let r = tokio::time::timeout(
        timeout * 2,
        tokio::task::spawn_blocking(move || {
            let mut child = Command::new("cmd")
                .arg("/C")
                .arg(&cmd)
                // 输出无人消费（契约只读退出码）→ 显式置 null：防子进程报错
                // 顺 inherit 漏进调用方控制台（cargo test 噪音源——无效命令
                // 的 GBK 报错打印，2026-11-19 根治）+ GUI 无控制台形态下的
                // 句柄继承怪癖
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .creation_flags(CREATE_NO_WINDOW)
                .spawn()?;
            let start = std::time::Instant::now();
            loop {
                match child.try_wait()? {
                    Some(status) => {
                        return Ok(if status.success() {
                            info!("apply 后置命令完成");
                            None
                        } else {
                            Some(format!("post_cmd 非零退出（码 {:?}）", status.code()))
                        });
                    }
                    None if start.elapsed() >= timeout => {
                        let _ = child.kill();
                        let _ = child.wait(); // 收尾防僵尸
                        return Ok(Some("post_cmd 超时（进程已终止）".to_string()));
                    }
                    None => std::thread::sleep(std::time::Duration::from_millis(100)),
                }
            }
            #[allow(unreachable_code)]
            Ok::<Option<String>, std::io::Error>(None)
        }),
    )
    .await;
    match r {
        Err(_) => Some("post_cmd 超时（blocking 任务意外卡死）".to_string()),
        Ok(Err(e)) => Some(format!("post_cmd 任务失败: {e}")),
        Ok(Ok(Err(e))) => Some(format!("post_cmd 执行失败: {e}")),
        Ok(Ok(Ok(outcome))) => outcome,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil;

    /// 测试用 Overwrite 包装（生产包装已删：生产全部走 checked，策略参数直达；
    /// r5b-plan §2.2 承诺测试迁 checked 变体）
    fn apply_overwrite(block: &str, flush: bool) -> ApplyReport {
        match apply_system_hosts_checked(block, flush, ConflictPolicy::Overwrite) {
            ApplyCheck::Applied(r) => r,
            ApplyCheck::Conflict { .. } => unreachable!("Overwrite 不产生 Conflict"),
        }
    }

    #[tokio::test]
    async fn t_backup_semantics() {
        let _g = testutil::io_lock();
        testutil::test_root();
        // 备份内容正确性：写前内容为 "X"，apply 后 hosts.bak == "X"
        // bak-first 跨测试存活（testutil 有意不清备份目录）——本测要断言
        // 「首次固定」语义，先自立基线：删掉别的测试留下的 bak-first
        let _ = std::fs::remove_file(store::config_dir().join("hosts.bak-first"));
        testutil::write_hosts("X");
        let block = hosts::render_block(&[]);
        let r = apply_overwrite(&block, false);
        assert!(r.ok, "apply 失败: {:?}", r.error);
        assert_eq!(
            std::fs::read_to_string(store::config_dir().join("hosts.bak")).unwrap(),
            "X",
            "滚动备份必须是 merge 前原文"
        );
        // bak-first 固定语义：手工改写哨兵值后再次 apply 不被覆盖
        let first = store::config_dir().join("hosts.bak-first");
        assert_eq!(std::fs::read_to_string(&first).unwrap(), "X");
        std::fs::write(&first, "SENTINEL").unwrap();
        testutil::write_hosts("Y");
        let r2 = apply_overwrite(&block, false);
        assert!(r2.ok);
        assert_eq!(
            std::fs::read_to_string(&first).unwrap(),
            "SENTINEL",
            "bak-first 不得被覆盖"
        );
        assert_eq!(
            std::fs::read_to_string(store::config_dir().join("hosts.bak")).unwrap(),
            "Y"
        );
    }

    #[tokio::test]
    async fn t_missing_hosts_fails_explicitly() {
        let _g = testutil::io_lock();
        // hosts 文件缺失 → ok=false 且错误含路径（AGENTS.md §4.4 禁止静默失败）
        let hosts_file = testutil::hosts_file();
        let backup = std::fs::read_to_string(&hosts_file).unwrap_or_default();
        std::fs::remove_file(&hosts_file).unwrap();
        let block = hosts::render_block(&[]);
        let r = apply_overwrite(&block, false);
        assert!(!r.ok);
        assert!(r.error.as_deref().unwrap().contains("读取系统 hosts 失败"));
        // bytes_written 为 0
        assert_eq!(r.bytes_written, 0);
        // 还原，避免影响其他测试
        std::fs::write(&hosts_file, backup).unwrap();
    }

    #[tokio::test]
    async fn t_invalid_utf8_rejected() {
        let _g = testutil::io_lock();
        // 非 UTF-8 字节 → 显式失败，不回写损坏（hosts-merge.md §5 编码条款）
        let hosts_file = testutil::hosts_file();
        std::fs::write(&hosts_file, [0x47, 0x42, 0xC4, 0xE3, 0x0A]).unwrap(); // GBK "你好" + \n
        // 自立备份基线（bak 跨测试存活，同 t_backup_semantics 手法）——
        // 断言「解码失败不达备份步骤」（审计 I-1）
        let bak = store::config_dir().join("hosts.bak");
        let _ = std::fs::remove_file(&bak);
        let block = hosts::render_block(&[]);
        let r = apply_overwrite(&block, false);
        assert!(!r.ok);
        assert!(r.error.as_deref().unwrap().contains("UTF-8"));
        // 原字节未被覆盖
        let after = std::fs::read(&hosts_file).unwrap();
        assert_eq!(
            after,
            vec![0x47, 0x42, 0xC4, 0xE3, 0x0A],
            "hosts 不得被 lossy 回写"
        );
        assert!(
            !bak.exists(),
            "解码失败在读入步即失败，备份步骤未达、不得产生 bak"
        );
        // 恢复合法内容，避免污染并行测试
        testutil::write_hosts("127.0.0.1 localhost\n");
    }

    #[tokio::test]
    async fn t_post_apply_cmd_paths() {
        // 后置命令全路径（评审 P1-3）
        // 1. 空/纯空白命令 → None（幂等，不执行）
        assert_eq!(run_post_apply_cmd("   ").await, None);
        // 2. 成功路径（退出码 0）
        assert_eq!(run_post_apply_cmd("exit /b 0").await, None);
        // 3. 非零退出 → 错误含退出码
        let err = run_post_apply_cmd("exit /b 7").await;
        assert!(err.unwrap().contains("7"));
        // 4. 超时分支：2s 超时 + ping 挂 6s → 进程被 kill（评审 P1-2：不残留）
        let err = run_post_apply_cmd_with_timeout(
            "ping -n 6 127.0.0.1 > nul",
            std::time::Duration::from_secs(2),
        )
        .await;
        assert!(err.unwrap().contains("超时"));
        // 5. 无效命令名 → cmd 报错非零退出（error 路径不 panic）
        let err = run_post_apply_cmd("definitely-not-a-real-command-xyz").await;
        assert!(err.is_some());
    }

    // -- 冲突检测（r5b-plan §2.5：快照文件回路与读失败边界）-------------------

    fn snapshot_file() -> std::path::PathBuf {
        store::config_dir().join("hosts.last")
    }

    #[tokio::test]
    async fn t_snapshot_roundtrip() {
        let _g = testutil::io_lock();
        // 首跑（write_hosts 已清快照）→ 正常写 + 快照文件建立
        testutil::write_hosts("127.0.0.1 localhost\n");
        assert!(!snapshot_file().exists(), "基线无快照");
        let block = hosts::render_block(&[]);
        let r = apply_system_hosts_checked(&block, false, ConflictPolicy::Ask);
        let ApplyCheck::Applied(report) = &r else {
            panic!("无快照首跑不得判冲突");
        };
        assert!(report.ok);
        assert!(!report.external_overwritten);
        assert!(snapshot_file().exists(), "写盘成功后建立快照");
        // 同内容再 apply（Ask）→ 无冲突、幂等（gate 内读快照的顺序回归）
        let r2 = apply_system_hosts_checked(&block, false, ConflictPolicy::Ask);
        let ApplyCheck::Applied(report2) = &r2 else {
            panic!("同内容再 apply 不得判冲突");
        };
        assert!(report2.ok && !report2.external_overwritten);
        // 快照内容 = 提取后的区块文本（非全文）
        let disk = std::fs::read_to_string(testutil::hosts_file()).unwrap();
        let snap = std::fs::read_to_string(snapshot_file()).unwrap();
        assert_eq!(
            snap,
            hosts::extract_managed_block(&disk).unwrap(),
            "快照应为区块文本而非全文"
        );
    }

    #[tokio::test]
    async fn t_conflict_read_failure() {
        let _g = testutil::io_lock();
        // 快照存在 + 磁盘读失败 → ok=false、快照不动、不产生 Conflict
        //（沿用既有失败路径；r5b-plan §2.5）
        testutil::write_hosts("127.0.0.1 localhost\n");
        let block = hosts::render_block(&[]);
        let r = apply_system_hosts_checked(&block, false, ConflictPolicy::Ask);
        assert!(matches!(r, ApplyCheck::Applied(ref rep) if rep.ok), "先正常写建快照");
        std::fs::remove_file(testutil::hosts_file()).unwrap();
        let r2 = apply_system_hosts_checked(&block, false, ConflictPolicy::Ask);
        let ApplyCheck::Applied(report) = &r2 else {
            panic!("读失败走失败路径，不产生 Conflict");
        };
        assert!(!report.ok);
        assert!(report.error.as_deref().unwrap().contains("读取系统 hosts 失败"));
        // 快照未被失败路径改动
        assert!(snapshot_file().exists());
        // 还原 hosts，避免污染并行测试
        testutil::write_hosts("127.0.0.1 localhost\n");
    }
}
