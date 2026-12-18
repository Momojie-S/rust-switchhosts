//! 写系统 hosts：冲突检测 → 备份 → 原子写（在 hosts 目录建临时文件被拒时降级
//! 直写，hosts-merge.md §5.4）→ flushdns（唯一允许写系统 hosts 的路径）。
//! 阻塞式函数，调用方负责放到 spawn_blocking，
//! 并由 state 层的 io_gate 保证进程内串行。
//!
//! 冲突检测（r5b-plan §2）：磁盘上自有标记区块 ≠ 上次成功写入的区块（快照文件
//! `%APPDATA%\rust-switchhosts\hosts.last`）= 外部修改。快照的读、写与写盘全部
//! 在 io_gate 内完成（本模块仅被 gate 内调用），并发 apply 不会读到交叉态。
//!
//! 直写降级（2026-12-18）：仅「写临时文件」一步 `PermissionDenied`（= 目录
//! 不可建文件，企业受管终端常见「etc 目录不可写、hosts 文件可写」ACL）时降级
//! 非原子直写——打开（读写方式、仅共享读）→ 预检经同一句柄复核原文 → 从首个
//! 差异字节写起 → set_len → sync_all → 回读校验，失败尽力以备份原文从偏移 0
//! 恢复（含截断）。rename 步失败（占用/只读）照旧显式报错、不降级。

use crate::hosts;
use crate::store;
use anyhow::{Context, Result};
use log::{info, warn};
use std::fs;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};

/// `CREATE_NO_WINDOW`：GUI 进程 spawn 控制台程序时避免闪黑窗
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// `FILE_SHARE_READ`（win32）：直写句柄的共享模式——仅共享读；本句柄打开
/// 期间其他程序的写入与替换被系统拒绝，写入窗口内第三方并发写被排除
///（r4-R4-I1）
const FILE_SHARE_READ: u32 = 0x0000_0001;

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
    /// 本次写入走了直写降级（在 hosts 目录建临时文件被拒、非原子直写成功）。
    /// MCP 响应映射为 `used_fallback` 显式回告；bytes_written 语义不变（仍等于
    /// 新全文长度，20-api §1.1 注）
    pub fallback_used: bool,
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
            fallback_used: false,
        }
    }

    /// Ask 策略检出冲突的跳写报告（ok=false 显式反馈，AGENTS.md §4.4：
    /// 不是静默失败——冲突模态/状态栏「待处理」段同步可见）
    pub fn conflict_skipped() -> Self {
        Self::fail("系统 hosts 区块存在外部修改，待确认处理（见冲突弹窗或状态栏）".into())
    }
}

/// 写盘能力（启动探测，提示面专用——**不裁决写路径**，D6：每 apply 仍先试
/// 原子，实际路径由 apply_now_policy 回填自愈；20-api §1.2）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteCapability {
    /// 目录可建文件（原子写路径可用；提权运行常态。rename 不检查目标文件
    /// 写权限——r2 实验三/四；只读属性例外照旧由 apply 显式报错）
    Atomic,
    /// 目录不可写、hosts 文件可写（直写降级可用）
    DirectOnly,
    /// 目录不可写且 hosts 文件无法以写方式打开（无权限或只读）
    NoPermission,
}

/// 降级日志「已见过降级」状态（模块级；首次 warn、其后 info——A12）
static FALLBACK_SEEN: AtomicBool = AtomicBool::new(false);

/// 消费「已见过降级」状态并置位（编排层降级分支调用）
fn take_fallback_seen() -> bool {
    FALLBACK_SEEN.swap(true, Ordering::SeqCst)
}

/// 日志级别纯函数（A12 直测）：首次降级 warn、其后 info
fn fallback_log_level(seen: bool) -> log::Level {
    if seen {
        log::Level::Info
    } else {
        log::Level::Warn
    }
}

/// 测试复位降级日志状态（供测试在 io_lock 内重置）
#[cfg(test)]
fn reset_fallback_seen() {
    FALLBACK_SEEN.store(false, Ordering::SeqCst);
}

/// 启动探测（提示面专用，不裁决写路径——D6）。以 store::hosts_path() 为准，
/// **有序判定**（r2-N-M9）：
/// 1. 目录探针 = 在其父目录建删 0 字节探针文件（`hosts.probe-<uuid>.tmp`，
///    建成即删，创建失败无残留；创建成功而删除失败记警告不阻断）：仅
///    `PermissionDenied` → 目录不可写；其他错误 → 返回 None（探测不定）；
///    成功 → 目录可写
/// 2. 目录可写 → **Atomic（不再做文件探针）**
/// 3. 目录不可写 → 文件探针 = write 模式打开即关（不 truncate 不写内容）：
///    `PermissionDenied` → NoPermission；成功 → DirectOnly；其他错误 → None
///
/// 错误分类口径：仅 `PermissionDenied`（os error 5）判「无权限/只读类」；
/// 占用类（os error 32，未分类）与其他错误一律探测不定（返回 None 的两个
/// 来源：①目录已判不可写后文件探针遇占用类错误；②目录探针自身非拒绝类
/// 失败——r3-R3-I1a）。目录可写时文件探针不执行——hosts 被独占也判 Atomic
/// （r3 实验二）。均为微秒级 IO，main 启动序同步调用。
pub fn probe_write_capability() -> Option<WriteCapability> {
    let hosts_path = store::hosts_path();
    let dir = hosts_path.parent()?.to_path_buf();
    let probe = dir.join(format!(
        "hosts.probe-{}.tmp",
        uuid::Uuid::new_v4().simple()
    ));
    match fs::File::create(&probe) {
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
            // 目录不可建文件 → 文件探针（write 模式打开即关，不 truncate）
            match fs::OpenOptions::new().write(true).open(&hosts_path) {
                Ok(_) => Some(WriteCapability::DirectOnly),
                Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
                    Some(WriteCapability::NoPermission)
                }
                Err(_) => None,
            }
        }
        Err(_) => None, // 目录探针非拒绝类失败 → 探测不定
        Ok(_) => {
            if let Err(e) = fs::remove_file(&probe) {
                warn!(
                    "写盘能力探针文件删除失败（残留 {}）: {e}",
                    probe.display()
                );
            }
            Some(WriteCapability::Atomic)
        }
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
    let hosts_path = store::hosts_path();
    match apply_inner_checked_with_readback(
        rendered_block,
        flush_dns,
        policy,
        real_readback(hosts_path),
    ) {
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

/// 内部写盘流程；readback 参数为直写回读闭包注入缝（r5-R5-M3）——公开包装
/// [`apply_system_hosts_checked`] 传真实读，测试可注入闭包构造「直写中途
/// 失败 → 恢复」的编排级文案路径（A7b）
fn apply_inner_checked_with_readback(
    rendered_block: &str,
    flush_dns: bool,
    policy: ConflictPolicy,
    readback: impl Fn() -> std::io::Result<Vec<u8>>,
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

    // 5. 写盘：原子写优先；仅「写临时文件」一步 PermissionDenied 时降级直写
    //    （hosts-merge.md §5/§5.4）。rename 步任何失败照旧显式报错、不降级
    //    （被占用/只读 ≠ 目录不可写）。临时文件路径由编排层生成（文件名带随机
    //    后缀防并发残留误用；失败由编排清理）。
    let tmp: PathBuf = hosts_path.with_extension(format!(
        "rust-switchhosts-{}.tmp",
        uuid::Uuid::new_v4().simple()
    ));
    let bak_display = bak.display().to_string();
    let fallback_used = match atomic_stage_temp(&tmp, merged.content.as_bytes()) {
        Ok(()) => {
            if let Err(e) = atomic_replace(&tmp, &hosts_path) {
                let _ = fs::remove_file(&tmp);
                return Err(anyhow::anyhow!(
                    "原子替换系统 hosts 失败（hosts 可能正被其他程序占用，或被设为只读）：{e}（{}）；可稍后用「重新应用」重试",
                    hosts_path.display()
                ));
            }
            false
        }
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
            // 降级前清理已建临时文件（若已建出）
            let _ = fs::remove_file(&tmp);
            let level = fallback_log_level(take_fallback_seen());
            log::log!(
                level,
                "在系统 hosts 目录创建临时文件被拒，降级直写（非原子）: {e}"
            );
            let atomic_reason = e.to_string();
            let hosts_display = hosts_path.display().to_string();
            write_direct(&hosts_path, merged.content.as_bytes(), &raw, readback).map_err(
                |de| anyhow::anyhow!(de.finalize(&atomic_reason, &bak_display, &hosts_display)),
            )?;
            true
        }
        Err(e) => {
            let _ = fs::remove_file(&tmp);
            return Err(anyhow::anyhow!("写临时文件失败: {e}（{}）", tmp.display()));
        }
    };

    // 6. flushdns：失败记录日志不阻断（hosts-merge.md §5.5）
    if flush_dns {
        flush_dns_now();
    }

    // 7. 快照更新（仅实际写盘成功后；Conflict 跳写不动快照，r5b-plan §2.2）
    save_snapshot(
        &hosts::extract_managed_block(&merged.content).unwrap_or_default(),
    );

    info!(
        "apply 完成：{} 字节，legacy_stripped={}，invalid_lines={}，external_overwritten={}，fallback_used={}",
        merged.content.len(),
        merged.legacy_stripped,
        invalid_lines,
        external_overwritten,
        fallback_used
    );
    Ok(ApplyFlow::Done(ApplyReport {
        ok: true,
        bytes_written: merged.content.len() as u64,
        backup_path: Some(bak_display),
        legacy_stripped: merged.legacy_stripped,
        invalid_lines,
        error: None,
        external_overwritten,
        fallback_used,
    }))
}

/// 生产侧回读闭包（真实 `fs::read`，r3-R3-M6 命名补记）：直写回读校验与
/// 恢复后的复核都以它读最终落盘内容
fn real_readback(hosts_path: PathBuf) -> impl Fn() -> std::io::Result<Vec<u8>> {
    move || fs::read(&hosts_path)
}

/// 原子写第 a 步（r2-N1 拆步）：在给定路径建临时文件并写入（文件名由编排层
/// 生成——`hosts.rust-switchhosts-<uuid>.tmp` 同目录，防并发残留误用；失败
/// 由编排清理）
fn atomic_stage_temp(tmp_path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    fs::write(tmp_path, bytes)
}

/// 原子写第 b 步：`fs::rename` 直接替换目标（MoveFileExW REPLACE_EXISTING
/// 语义，无「系统短暂无 hosts」窗口）；失败已由编排清理临时文件
fn atomic_replace(tmp: &Path, hosts_path: &Path) -> std::io::Result<()> {
    fs::rename(tmp, hosts_path)
}

/// 原文与新全文公共前缀长度（字节）：首个差异字节偏移（纯函数，A5a 独立直测）。
/// 全同 = 短者长度；空串边界自然成立
fn diff_start(old: &[u8], new: &[u8]) -> usize {
    let n = old.len().min(new.len());
    let mut i = 0;
    while i < n && old[i] == new[i] {
        i += 1;
    }
    i
}

/// 预检中止变体（20-api §1.3）：均不恢复——恢复会用原文盖掉外部修改，
/// 正是预检要防的事（r4-R4-M1）
#[derive(Debug)]
enum PrecheckAbort {
    /// 经同一句柄读全文 ≠ 写入前读入的原文 = 读入后有外部程序写过
    ContentMismatch,
    /// 同句柄读失败（负载留给 MCP 错误详情消费面，T3/T4 接线）
    ReadFailed(#[allow(dead_code)] std::io::Error),
}

/// 恢复结果（r5-R5-M3 列全）
#[derive(Debug)]
enum RestoreOutcome {
    /// 恢复写成功且真实读复核通过
    Restored,
    /// 恢复写或截断失败
    WriteFailed(std::io::Error),
    /// 恢复后复核不等（或复核读失败 = 无法确认）
    VerifyFailed,
}

/// 直写错误三变体（r3-R3-M1 + r4-R4-M1）：「两段原因 + 指引 + 备份路径」的
/// 最终文案由编排层 [`DirectWriteError::finalize`] 拼装——原语签名拿不到
/// 原子段原因、备份路径与 hosts 路径
#[derive(Debug)]
enum DirectWriteError {
    /// 打开被拒（不恢复）
    OpenDenied(std::io::Error),
    /// 预检中止（不落盘、不恢复）
    PrecheckAborted(PrecheckAbort),
    /// 打开成功后的失败（写/截/刷/回读不等；**不含预检中止**，r4-R4-M1），
    /// 已尽力恢复（单次、不递归）
    FailedAfterOpen {
        source: std::io::Error,
        restore: RestoreOutcome,
    },
}

impl DirectWriteError {
    /// 拼最终文案（编排层调用；20-api §1.4 错误文案表逐行）。
    /// `atomic_reason` = 原子段（写临时文件被拒）原因；`bak_display` = 备份
    /// 路径；`hosts_display` = hosts 路径
    fn finalize(
        &self,
        atomic_reason: &str,
        bak_display: &str,
        hosts_display: &str,
    ) -> String {
        match self {
            Self::OpenDenied(source) => {
                let hint = match source.raw_os_error() {
                    Some(5) => {
                        "请检查 hosts 只读属性、以管理员身份运行，或联系管理员放行"
                    }
                    Some(32) => {
                        "hosts 可能正被其他程序占用，可稍后用「重新应用」重试"
                    }
                    _ => "请稍后用「重新应用」重试，持续失败请检查 hosts 文件状态",
                };
                format!(
                    "在系统 hosts 目录创建临时文件被拒（{atomic_reason}）；\
                     hosts 文件也无法以写方式打开（{source}）。{hint}"
                )
            }
            Self::PrecheckAborted(_) => format!(
                "系统 hosts 在本次写入前被外部程序修改，已中止直写以防覆盖（{hosts_display}）；请检查外部修改后重试"
            ),
            Self::FailedAfterOpen { source, restore } => match restore {
                RestoreOutcome::Restored => format!(
                    "直写未完成已恢复原内容（失败原因: {source}）；此前内容已存 hosts.bak（{bak_display}）"
                ),
                RestoreOutcome::WriteFailed(re) => format!(
                    "直写失败且恢复失败（原因: {source}；恢复失败原因: {re}），请从 hosts.bak 手工恢复（{bak_display}）"
                ),
                RestoreOutcome::VerifyFailed => format!(
                    "直写失败且恢复失败（原因: {source}），请从 hosts.bak 手工恢复（{bak_display}）；已尝试恢复原内容但复核失败，请从 hosts.bak 手工恢复"
                ),
            },
        }
    }
}

/// 直写产出：写入区间（A5a 断言用，r2-N3）。注：与 `ApplyReport.bytes_written`
/// （恒等于新全文长度）同名不同义（20-api §1.1 注）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct WriteDirectOutcome {
    start_offset: u64,
    bytes_written: u64,
}

/// 原位直写（内部原语；单测直调，30-spec §2.4）。步骤顺序（r3-R3-M13 加固 +
/// r4-R4-I1 打开方式修正）：
/// 1. 打开：读写方式、**仅共享读**（`FILE_SHARE_READ`；不 truncate）——预检
///    要经本句柄读必须同时申请读权限；本句柄打开期间其他程序的写入与替换被
///    系统拒绝，写入窗口内第三方并发写被排除。打开被拒 → `OpenDenied`，不恢复
/// 2. 预检：经同一句柄读全文须与 original_raw 逐字节相等（内部函数持
///    `&mut File`，「同一句柄」结构上锁死）；不等/读失败 → `PrecheckAborted`
/// 3. `diff_start` 差异起点 → seek + write_all 余下部分（**先写后截**）
/// 4. `set_len(新全文长度)` → `sync_all`
/// 5. 回读全量校验（readback 闭包注入缝）
/// 6. 成功 → `WriteDirectOutcome`
/// 7. 打开成功后的失败 → **同句柄** `restore_from_zero`（无预检的内部步：
///    定位 0 + 写原文 + set_len(原文长度) 截断 + sync，单次不递归；直写句柄
///    仅共享读，重开写句柄会被自己拒绝——os error 32，恢复必须复用本句柄）
///    → 恢复后用**真实读**复核 → `FailedAfterOpen { source, restore }`
///
/// 残余风险（hosts-merge.md §5.4 同文）：同句柄预检 + 仅共享读加固后，用户态
/// 经普通文件写入的外部来源已被排除；内核驱动在读写路径上改内容不经过共享
/// 检查，理论上仍是来源（此情形恢复成原文也是对的）。回读不一致 = 本工具
/// 自身写入未按预期落盘；恢复写的是已备份原文
fn write_direct(
    path: &Path,
    new_bytes: &[u8],
    original_raw: &[u8],
    readback: impl Fn() -> std::io::Result<Vec<u8>>,
) -> Result<WriteDirectOutcome, DirectWriteError> {
    // 1. 打开（读写方式、仅共享读、不 truncate）
    let mut file = File::options()
        .read(true)
        .write(true)
        .share_mode(FILE_SHARE_READ)
        .open(path)
        .map_err(DirectWriteError::OpenDenied)?;
    // 2. 预检（同一句柄）
    precheck_same_handle(&mut file, original_raw)
        .map_err(DirectWriteError::PrecheckAborted)?;
    // 3-5. 写入主路径（同一句柄）；失败 → 同句柄单次恢复 + 真实读复核
    let start = diff_start(original_raw, new_bytes);
    match write_via_handle(&mut file, start, new_bytes, &readback) {
        Ok(outcome) => Ok(outcome),
        Err(source) => {
            let restore = restore_from_zero(&mut file, path, original_raw);
            Err(DirectWriteError::FailedAfterOpen { source, restore })
        }
    }
}

/// 写入主路径（第 3-5 步，持同一句柄）：差异起点 seek + write_all + set_len +
/// sync + 回读全量校验。**先写后截**：任何崩溃时刻文件都不为空
fn write_via_handle(
    file: &mut File,
    start: usize,
    new_bytes: &[u8],
    readback: &impl Fn() -> std::io::Result<Vec<u8>>,
) -> std::io::Result<WriteDirectOutcome> {
    file.seek(SeekFrom::Start(start as u64))?;
    file.write_all(&new_bytes[start..])?;
    file.set_len(new_bytes.len() as u64)?;
    file.sync_all()?;
    // 回读全量校验（注入缝）
    match readback() {
        Ok(bytes) if bytes == new_bytes => {}
        Ok(_) => {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "回读校验不一致",
            ))
        }
        Err(e) => return Err(e),
    }
    Ok(WriteDirectOutcome {
        start_offset: start as u64,
        bytes_written: (new_bytes.len() - start) as u64,
    })
}

/// 预检（内部函数持 `&mut File`——「同一句柄」结构上锁死，r4-R4-I1）：经
/// 同一句柄读全文，须与写入前读入的原文逐字节相等
fn precheck_same_handle(
    file: &mut File,
    original_raw: &[u8],
) -> std::result::Result<(), PrecheckAbort> {
    file.seek(SeekFrom::Start(0))
        .map_err(PrecheckAbort::ReadFailed)?;
    let mut buf = Vec::new();
    file.read_to_end(&mut buf)
        .map_err(PrecheckAbort::ReadFailed)?;
    if buf != original_raw {
        return Err(PrecheckAbort::ContentMismatch);
    }
    Ok(())
}

/// 无预检的恢复内部步（调用场景 = 本工具刚写入中间态后失败，内容必与原文
/// 不同，预检必不成立）：**同句柄**（直写句柄仅共享读，重开写句柄会被自己
/// 拒绝）定位 0 + 写原文 + `set_len(原文长度)`（截断尾巴，r3-R3-M3）+ sync；
/// **单次、不递归**。恢复复核用**真实读**（不走注入闭包，r5-R5-M3——A3 的
/// 注入闭包恒返回坏数据时恢复复核仍可确定通过；真实读为共享读访问，与
/// 直写句柄的仅共享读模式兼容）
fn restore_from_zero(file: &mut File, path: &Path, original_raw: &[u8]) -> RestoreOutcome {
    let r = (|| -> std::io::Result<()> {
        file.seek(SeekFrom::Start(0))?;
        file.write_all(original_raw)?;
        file.set_len(original_raw.len() as u64)?;
        file.sync_all()?;
        Ok(())
    })();
    match r {
        Err(e) => RestoreOutcome::WriteFailed(e),
        Ok(()) => match fs::read(path) {
            Ok(bytes) if bytes == original_raw => RestoreOutcome::Restored,
            _ => RestoreOutcome::VerifyFailed,
        },
    }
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
    use crate::testutil::{DenyGuard, HeldHandle, SHARE_NONE, SHARE_READ_WRITE_NO_DELETE};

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

    // -- 直写降级（change direct-write-fallback，20-api §1 为规格真源）-------
    // 验收编号对照 40-acceptance §1-§2；具名测试清单见 30-spec §2.4

    /// A5a：差异起点纯函数边界直测（首差异 / 全同 / 全异 / 空串）
    #[test]
    fn t_diff_start_pure() {
        assert_eq!(diff_start(b"abcdef", b"abcXYZ"), 3, "首差异字节位");
        assert_eq!(diff_start(b"same", b"same"), 4, "全同 = 短者长度");
        assert_eq!(diff_start(b"", b""), 0, "双空串");
        assert_eq!(diff_start(b"", b"new"), 0, "空原文 → 0（全文皆新）");
        assert_eq!(diff_start(b"old", b""), 0, "空新文 → 0");
        assert_eq!(diff_start(b"AAA", b"BBB"), 0, "全异 = 0");
        assert_eq!(diff_start(b"prefix", b"prefix-longer"), 6, "前缀公共尾部");
    }

    /// A1/A2：直写原语——新比旧长 / 新比旧短（截尾），落盘逐字节等于新全文
    #[tokio::test]
    async fn t_write_direct_overwrite_exact() {
        let _g = testutil::io_lock();
        testutil::test_root();
        let hf = testutil::hosts_file();
        // A1 新比旧长
        testutil::write_hosts("X");
        let new = b"NEW-LONGER-CONTENT";
        let outcome = write_direct(&hf, new, b"X", || fs::read(&hf))
            .expect("直写应成功");
        assert_eq!(fs::read(&hf).unwrap(), new, "落盘逐字节等于新全文");
        assert_eq!(outcome.bytes_written, (new.len() - outcome.start_offset as usize) as u64);
        // A2 新比旧短：尾部截净，无旧尾残留
        let old = b"0123456789ABCDEFGHIJ";
        let new_short = b"0123456789XY";
        testutil::write_hosts(std::str::from_utf8(old).unwrap());
        let outcome = write_direct(&hf, new_short, old, || fs::read(&hf))
            .expect("直写应成功");
        assert_eq!(fs::read(&hf).unwrap(), new_short, "落盘等于新全文");
        assert_eq!(
            fs::metadata(&hf).unwrap().len(),
            new_short.len() as u64,
            "旧尾巴必须被 set_len 截净"
        );
        assert_eq!(outcome.start_offset, 10, "公共前缀 10 字节");
        assert_eq!(outcome.bytes_written, 2);
    }

    /// A5a：差异起点生效两例夹具（r4-R4-M3 修正期望值）
    #[tokio::test]
    async fn t_write_direct_diff_start() {
        let _g = testutil::io_lock();
        testutil::test_root();
        let hf = testutil::hosts_file();
        // 例 1 原地替换：区块内条目变化 → start 不小于区块起点字节偏移
        let old_block = hosts::render_block(&[]);
        let original = format!("127.0.0.1 localhost\n{old_block}");
        let entry = hosts::RenderEntry {
            title: "dev",
            origin: hosts::Origin::Local,
            content: "1.2.3.4 dev.local",
        };
        let new = hosts::merge_hosts(&original, &hosts::render_block(&[entry])).content;
        testutil::write_hosts(&original);
        let outcome =
            write_direct(&hf, new.as_bytes(), original.as_bytes(), || fs::read(&hf))
                .expect("直写应成功");
        let block_start = original.find(hosts::MANAGED_START).expect("区块起点");
        assert!(
            outcome.start_offset as usize >= block_start,
            "start_offset {} 不小于区块起点 {block_start}",
            outcome.start_offset
        );
        assert_eq!(
            &original.as_bytes()[..outcome.start_offset as usize],
            &new.as_bytes()[..outcome.start_offset as usize],
            "差异起点之前逐字相同"
        );
        assert_eq!(
            outcome.bytes_written,
            (new.len() - outcome.start_offset as usize) as u64
        );
        assert_eq!(testutil::read_hosts(), new);
        // 例 2 文末追加：start_offset 恒等于原文长度（合并补的间隔空行，
        // 区块起始标记在其后 1~2 字节〔LF〕，r5-R5-M8①）
        let original = "127.0.0.1 localhost";
        let new = hosts::merge_hosts(original, &hosts::render_block(&[])).content;
        testutil::write_hosts(original);
        let outcome =
            write_direct(&hf, new.as_bytes(), original.as_bytes(), || fs::read(&hf))
                .expect("直写应成功");
        assert_eq!(
            outcome.start_offset as usize,
            original.len(),
            "文末追加 start_offset == 原文长度"
        );
        assert_eq!(
            outcome.bytes_written,
            (new.len() - original.len()) as u64
        );
        assert_eq!(testutil::read_hosts(), new);
    }

    /// A3：回读注入缝构造「写后不一致」（夹具取新比旧长——漏截断的实现必红）
    /// → 恢复原文（set_len 截断 + 真实读复核）→ FailedAfterOpen 含恢复成功
    #[tokio::test]
    async fn t_write_direct_readback_restore() {
        let _g = testutil::io_lock();
        testutil::test_root();
        let hf = testutil::hosts_file();
        testutil::write_hosts("X");
        let new = b"NEW-LONGER-CONTENT"; // 新比旧长
        let r = write_direct(&hf, new, b"X", || Ok(b"BAD-READBACK".to_vec()));
        match r {
            Err(DirectWriteError::FailedAfterOpen {
                restore: RestoreOutcome::Restored,
                ..
            }) => {}
            other => panic!("应得 FailedAfterOpen{{Restored}}，得 {other:?}"),
        }
        assert_eq!(
            fs::read(&hf).unwrap(),
            b"X",
            "恢复后文件逐字节等于原文（含 set_len 截断，漏截断则尾巴残留）"
        );
    }

    /// A4：直写 open 即拒（文件级 deny (WD,AD)，拦写不拦读）→ OpenDenied +
    /// 文件未动、不产生恢复写（两段原因断言归编排级 A7/A7b）
    #[tokio::test]
    async fn t_write_direct_open_denied_no_restore() {
        let _g = testutil::io_lock();
        testutil::test_root();
        let hf = testutil::hosts_file();
        testutil::write_hosts("X");
        let mut g = DenyGuard::deny_write_append(&hf);
        let r = write_direct(&hf, b"NEW-LONGER", b"X", || fs::read(&hf));
        match r {
            Err(DirectWriteError::OpenDenied(e)) => {
                assert_eq!(e.raw_os_error(), Some(5), "文件级 deny → os error 5");
            }
            other => panic!("应得 OpenDenied，得 {other:?}"),
        }
        assert_eq!(fs::read(&hf).unwrap(), b"X", "文件未动");
        assert!(g.remove(), "撤销拒绝项应成功");
    }

    /// A7a：预检——写前外部已改写 hosts → PrecheckAborted::ContentMismatch、
    /// 显式报错中止，不落盘不恢复
    #[tokio::test]
    async fn t_write_direct_precheck_external_write() {
        let _g = testutil::io_lock();
        testutil::test_root();
        let hf = testutil::hosts_file();
        testutil::write_hosts("ORIGINAL");
        // 写前外部已改写（不经本工具管线）
        fs::write(&hf, b"EXTERNAL").unwrap();
        let r = write_direct(&hf, b"NEW-LONGER", b"ORIGINAL", || fs::read(&hf));
        match r {
            Err(DirectWriteError::PrecheckAborted(PrecheckAbort::ContentMismatch)) => {}
            other => panic!("应得 PrecheckAborted::ContentMismatch，得 {other:?}"),
        }
        assert_eq!(
            fs::read(&hf).unwrap(),
            b"EXTERNAL",
            "预检中止：不落盘（保持外部版）、不恢复（恢复会用原文盖掉外部修改）"
        );
    }

    /// A5（核心复现）：`etc/` 夹具子目录 deny 建文件（不加继承标志；配置目录
    /// 可写）→ apply 成功、fallback_used=true、hosts == 合并全文、hosts.bak
    /// 为写前原文、hosts.last 快照更新
    #[tokio::test]
    async fn t_apply_fallback_when_dir_denied() {
        let _g = testutil::io_lock();
        testutil::test_root();
        reset_fallback_seen(); // 从干净降级状态出发（复位接口，A12 状态源）
        let original = "127.0.0.1 localhost\n";
        testutil::write_hosts(original);
        let block = hosts::render_block(&[]);
        let merged = hosts::merge_hosts(original, &block).content;
        // 声明顺序：io_lock 先、守卫后（目录 deny 只作用 etc/ 子目录本身）
        let mut g = DenyGuard::deny_write_append(testutil::hosts_dir());
        let r = apply_overwrite(&block, false);
        assert!(r.ok, "降级直写应成功: {:?}", r.error);
        assert!(r.fallback_used, "走直写降级必须回告");
        assert_eq!(testutil::read_hosts(), merged, "hosts == 合并全文");
        assert_eq!(
            fs::read_to_string(store::config_dir().join("hosts.bak")).unwrap(),
            original,
            "hosts.bak 为写前原文"
        );
        assert!(snapshot_file().exists(), "快照更新");
        assert_eq!(
            fs::read_to_string(snapshot_file()).unwrap(),
            hosts::extract_managed_block(&merged).unwrap(),
            "快照为区块文本"
        );
        assert!(g.remove(), "撤销拒绝项应成功");
    }

    /// A6：无 ACL 干预 → 成功且 fallback_used=false（原子零变化回归，显式断言）
    #[tokio::test]
    async fn t_apply_atomic_untouched() {
        let _g = testutil::io_lock();
        testutil::test_root();
        testutil::write_hosts("127.0.0.1 localhost\n");
        let block = hosts::render_block(&[]);
        let r = apply_overwrite(&block, false);
        assert!(r.ok, "apply 失败: {:?}", r.error);
        assert!(!r.fallback_used, "原子路径 fallback_used 必须为 false");
    }

    /// A6a：rename 步被拒不降级——句柄「共享读写、不共享删除」占住 hosts →
    /// 显式失败、fallback_used=false、hosts 未动、文案指因占用/只读
    ///（免 icacls；能力态不回填断言归 C2 经 App）
    #[tokio::test]
    async fn t_apply_rename_denied_no_fallback() {
        let _g = testutil::io_lock();
        testutil::test_root();
        let original = "127.0.0.1 localhost\n";
        testutil::write_hosts(original);
        let block = hosts::render_block(&[]);
        let _h = HeldHandle::open(&testutil::hosts_file(), SHARE_READ_WRITE_NO_DELETE);
        let r = apply_overwrite(&block, false);
        assert!(!r.ok, "rename 被拒必须显式失败");
        assert!(!r.fallback_used, "rename 失败不得降级直写");
        let err = r.error.as_deref().unwrap();
        assert!(
            err.contains("占用") || err.contains("只读"),
            "文案指因占用/只读: {err}"
        );
        assert!(
            err.contains(&hosts_marker_path()),
            "文案含 hosts 路径: {err}"
        );
        assert_eq!(testutil::read_hosts(), original, "hosts 未动");
    }

    /// A7：目录 deny 建文件 + 文件 deny (WD,AD) → ok=false、错误含两段原因 +
    /// 大白话指引（编排级拼装断言点；本场景文案不含备份路径）
    #[tokio::test]
    async fn t_apply_both_denied_fails_explicitly() {
        let _g = testutil::io_lock();
        testutil::test_root();
        testutil::write_hosts("127.0.0.1 localhost\n");
        let block = hosts::render_block(&[]);
        let mut g_dir = DenyGuard::deny_write_append(testutil::hosts_dir());
        let mut g_file = DenyGuard::deny_write_append(testutil::hosts_file());
        let r = apply_overwrite(&block, false);
        assert!(!r.ok, "目录+文件双拒必须显式失败");
        let err = r.error.as_deref().unwrap();
        assert!(
            err.contains("创建临时文件被拒"),
            "第一段（原子段）原因: {err}"
        );
        assert!(
            err.contains("无法以写方式打开"),
            "第二段（直写段）原因: {err}"
        );
        assert!(
            err.contains("以管理员身份运行"),
            "os error 5 指引（检查只读/提权/放行）: {err}"
        );
        assert!(
            !err.contains("hosts.bak"),
            "OpenDenied 文案不含备份路径（带路径的恢复文案归 A7b）: {err}"
        );
        assert!(g_file.remove(), "撤销文件拒绝项应成功");
        assert!(g_dir.remove(), "撤销目录拒绝项应成功");
    }

    /// A7b：编排级恢复文案（r4-R4-M2 + r5-R5-M3）——「恢复成功」例经编排层
    /// readback 注入缝构造（**目录 deny 触发降级**，否则走原子路径、注入缝
    /// 不会被触发）；「恢复失败」「复核失败」两例直接构造
    /// FailedAfterOpen 调 finalize 纯函数断言（不经文件系统故障覆盖）
    #[tokio::test]
    async fn t_apply_fallback_restore_copy() {
        let _g = testutil::io_lock();
        testutil::test_root();
        let original = "127.0.0.1 localhost\n";
        testutil::write_hosts(original);
        let block = hosts::render_block(&[]);
        // 例 1「恢复成功」：目录 deny 触发降级 + 注入 readback 恒返回坏数据 →
        // 直写回读校验失败 → 恢复（复核走真实读，不用注入闭包）→ 文案含备份路径
        let mut g = DenyGuard::deny_write_append(testutil::hosts_dir());
        let flow = apply_inner_checked_with_readback(
            &block,
            false,
            ConflictPolicy::Overwrite,
            || Ok(b"BAD-READBACK".to_vec()),
        );
        assert!(g.remove(), "撤销拒绝项应成功");
        let Err(e) = flow else {
            panic!("回读不一致必须失败");
        };
        let msg = format!("{e:#}");
        assert!(msg.contains("已恢复原内容"), "恢复成功文案: {msg}");
        assert!(msg.contains("失败原因"), "文案含直写失败原因: {msg}");
        assert!(
            msg.contains("hosts.bak"),
            "恢复成功文案含备份路径: {msg}"
        );
        assert_eq!(
            testutil::read_hosts(),
            original,
            "恢复成功后文件 == 原文"
        );
        // 例 2「恢复失败」：直接构造 FailedAfterOpen 调 finalize
        let e = DirectWriteError::FailedAfterOpen {
            source: std::io::Error::other("模拟直写失败"),
            restore: RestoreOutcome::WriteFailed(std::io::Error::other("模拟恢复失败")),
        };
        let msg = e.finalize("原子段原因", "X:\\fake\\bak\\hosts.bak", "X:\\fake\\etc\\hosts");
        assert!(msg.contains("恢复失败"), "恢复失败文案: {msg}");
        assert!(msg.contains("手工恢复"), "含手工恢复指引: {msg}");
        assert!(msg.contains("X:\\fake\\bak\\hosts.bak"), "含备份路径: {msg}");
        // 例 3「复核失败」：在恢复失败行基础上追加复核失败句
        let e = DirectWriteError::FailedAfterOpen {
            source: std::io::Error::other("模拟直写失败"),
            restore: RestoreOutcome::VerifyFailed,
        };
        let msg = e.finalize("原子段原因", "X:\\fake\\bak\\hosts.bak", "X:\\fake\\etc\\hosts");
        assert!(msg.contains("复核失败"), "复核失败文案: {msg}");
        assert!(msg.contains("手工恢复"), "含手工恢复指引: {msg}");
        assert!(msg.contains("hosts.bak"), "含备份路径: {msg}");
    }

    /// A9：备份失败阻断写盘——对 hosts.bak 文件本身 deny (WD,AD)（先确保
    /// 文件存在再 deny）→ 备份步失败、apply 失败、hosts 原文逐字节未动
    #[tokio::test]
    async fn t_backup_failure_blocks_write() {
        let _g = testutil::io_lock();
        testutil::test_root();
        // 自立基线：首跑建 bak / bak-first
        let _ = fs::remove_file(store::config_dir().join("hosts.bak-first"));
        testutil::write_hosts("X");
        let block = hosts::render_block(&[]);
        let r0 = apply_overwrite(&block, false);
        assert!(r0.ok, "首跑建备份基线: {:?}", r0.error);
        let bak = store::config_dir().join("hosts.bak");
        assert!(bak.exists(), "bak 已存在");
        // 对 hosts.bak 文件本身 deny (WD,AD)
        let mut g = DenyGuard::deny_write_append(&bak);
        testutil::write_hosts("Y");
        let r = apply_overwrite(&block, false);
        assert!(!r.ok, "备份失败必须阻断写盘");
        assert!(
            r.error.as_deref().unwrap().contains("备份"),
            "错误指因备份步: {:?}",
            r.error
        );
        assert_eq!(testutil::read_hosts(), "Y", "hosts 原文逐字节未动");
        assert!(g.remove(), "撤销拒绝项应成功");
    }

    // -- 探测（B 组，40-acceptance §2）---------------------------------------

    /// B1：目录可写 → Atomic（不做文件探针）；目录拒 + 文件可写 → DirectOnly；
    /// 目录拒 + 文件拒 → NoPermission
    #[tokio::test]
    async fn t_probe_capability_atomic() {
        let _g = testutil::io_lock();
        testutil::test_root(); // 先重定向（否则碰真机 drivers\etc）
        testutil::write_hosts("127.0.0.1 localhost\n");
        assert_eq!(
            probe_write_capability(),
            Some(WriteCapability::Atomic),
            "目录可写 → Atomic"
        );
    }

    #[tokio::test]
    async fn t_probe_capability_direct_only() {
        let _g = testutil::io_lock();
        testutil::test_root();
        testutil::write_hosts("127.0.0.1 localhost\n");
        let mut g = DenyGuard::deny_write_append(testutil::hosts_dir());
        assert_eq!(
            probe_write_capability(),
            Some(WriteCapability::DirectOnly),
            "目录拒 + 文件可写 → DirectOnly"
        );
        assert!(g.remove());
    }

    #[tokio::test]
    async fn t_probe_capability_no_permission() {
        let _g = testutil::io_lock();
        testutil::test_root();
        testutil::write_hosts("127.0.0.1 localhost\n");
        let mut g_dir = DenyGuard::deny_write_append(testutil::hosts_dir());
        let mut g_file = DenyGuard::deny_write_append(testutil::hosts_file());
        assert_eq!(
            probe_write_capability(),
            Some(WriteCapability::NoPermission),
            "目录拒 + 文件拒 → NoPermission"
        );
        assert!(g_file.remove());
        assert!(g_dir.remove());
    }

    /// B2：探针无残留——目录探针建成即删（可写态）；创建失败无残留（被拒态）
    #[tokio::test]
    async fn t_probe_temp_no_residue() {
        let _g = testutil::io_lock();
        testutil::test_root();
        testutil::write_hosts("127.0.0.1 localhost\n");
        let dir = testutil::hosts_dir();
        // 可写态：探针建成即删
        assert_eq!(probe_write_capability(), Some(WriteCapability::Atomic));
        assert!(
            probe_residue(&dir).is_empty(),
            "可写态探针文件建成即删，无残留"
        );
        // 被拒态：创建失败无残留
        let mut g = DenyGuard::deny_write_append(&dir);
        assert_eq!(probe_write_capability(), Some(WriteCapability::DirectOnly));
        assert!(
            probe_residue(&dir).is_empty(),
            "创建失败无残留"
        );
        assert!(g.remove());
    }

    /// B3：探测只影响提示面——DirectOnly 探测 + 目录实际恢复可写 → apply 仍走
    /// 原子（探测值不裁决写路径）
    #[tokio::test]
    async fn t_probe_advisory_only() {
        let _g = testutil::io_lock();
        testutil::test_root();
        testutil::write_hosts("127.0.0.1 localhost\n");
        let mut g = DenyGuard::deny_write_append(testutil::hosts_dir());
        assert_eq!(
            probe_write_capability(),
            Some(WriteCapability::DirectOnly),
            "deny 下探测得 DirectOnly"
        );
        assert!(g.remove(), "撤销后目录恢复可写");
        let block = hosts::render_block(&[]);
        let r = apply_overwrite(&block, false);
        assert!(r.ok, "apply 应成功: {:?}", r.error);
        assert!(
            !r.fallback_used,
            "探测值不裁决写路径：目录已可写仍走原子"
        );
    }

    /// B4：不定态——目录拒绝（icacls）+ hosts 独占句柄（目录探针 os error 5 →
    /// 文件探针 os error 32）→ None，不误报（目录可写时文件探针不执行，
    /// 独占句柄单独得不到 None）
    #[tokio::test]
    async fn t_probe_inconclusive_exclusive_handle() {
        let _g = testutil::io_lock();
        testutil::test_root();
        testutil::write_hosts("127.0.0.1 localhost\n");
        let mut g = DenyGuard::deny_write_append(testutil::hosts_dir());
        let _h = HeldHandle::open(&testutil::hosts_file(), SHARE_NONE);
        assert_eq!(
            probe_write_capability(),
            None,
            "目录拒 + 文件被独占 → 探测不定（None）"
        );
        drop(_h);
        assert!(g.remove());
    }

    /// A12：日志级别纯函数——首次 warn、其后 info
    #[test]
    fn t_fallback_log_level() {
        assert_eq!(
            fallback_log_level(false),
            log::Level::Warn,
            "首次降级 warn"
        );
        assert_eq!(fallback_log_level(true), log::Level::Info, "其后 info");
    }

    /// B2 辅助：目录里探针残留文件（`hosts.probe-*.tmp`）列表
    fn probe_residue(dir: &std::path::Path) -> Vec<std::path::PathBuf> {
        let mut out = Vec::new();
        if let Ok(entries) = fs::read_dir(dir) {
            for entry in entries.flatten() {
                let name = entry.file_name();
                let name = name.to_string_lossy();
                if name.starts_with("hosts.probe-") && name.ends_with(".tmp") {
                    out.push(entry.path());
                }
            }
        }
        out
    }

    /// A6a 辅助：hosts 路径字符串（错误文案应含它）
    fn hosts_marker_path() -> String {
        testutil::hosts_file().display().to_string()
    }
}
