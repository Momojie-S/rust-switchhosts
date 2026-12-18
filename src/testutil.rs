//! 测试专用环境：把 store 的 config 目录与系统 hosts 路径重定向到进程级临时目录
//! （hosts 在 `test_root()/etc/hosts`——独立子目录，供访问控制类测试对目录本身
//! 加 deny 而不波及共享根目录）。`cargo test` 全部测试共享同一套 override
//! （OnceLock 语义），需要特定 hosts 内容的测试直接重写 `hosts_file()` 文件。
//!
//! 另含访问控制测试基建（直写降级批）：icacls deny 守卫（`DenyGuard`，SID 形式
//! 加拒绝项 / 显式 remove + Drop 兜底）与 `share_mode` 占用句柄夹具（`HeldHandle`）。

#![cfg(test)]

use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, OnceLock};

static IO_LOCK: OnceLock<Mutex<()>> = OnceLock::new();
static RENDER_LOCK: OnceLock<Mutex<()>> = OnceLock::new();

/// 串行化所有触碰共享文件（hosts/config/备份目录）的测试
pub fn io_lock() -> MutexGuard<'static, ()> {
    IO_LOCK
        .get_or_init(|| Mutex::new(()))
        .lock()
        .unwrap_or_else(|p| p.into_inner())
}

/// 串行化所有 wgpu 无头渲染（kittest 快照）：wgpu 设备并发创建在本机会驱动级
/// 崩溃（STATUS_ACCESS_VIOLATION，RDP 会话对并发 GPU 实例敏感）——快照测试分居
/// 多个模块（theme.rs / ui.rs），锁必须跨模块共享，放 testutil 单点
pub fn render_lock() -> MutexGuard<'static, ()> {
    RENDER_LOCK
        .get_or_init(|| Mutex::new(()))
        .lock()
        .unwrap_or_else(|p| p.into_inner())
}

/// 测试根目录（进程唯一）。首次调用时完成 store override 初始化。
pub fn test_root() -> &'static Path {
    static ROOT: OnceLock<PathBuf> = OnceLock::new();
    ROOT.get_or_init(|| {
        let dir =
            std::env::temp_dir().join(format!("rust-switchhosts-tests-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("创建测试目录失败");
        // hosts 放独立子目录 etc/：ACL 类测试对目录本身加 deny（拦新建临时文件）
        // 时不波及共享根目录（r2 已核对全仓夹具访问无旁路）；**先建目录再设覆盖**
        let etc = dir.join("etc");
        std::fs::create_dir_all(&etc).expect("创建测试 etc 目录失败");
        let hosts = etc.join("hosts");
        std::fs::write(&hosts, "127.0.0.1 localhost\n").expect("写测试 hosts 失败");
        crate::store::set_test_overrides(dir.clone(), hosts);
        crate::store::set_test_sh_dir(dir.join(".SwitchHosts"));
        dir
    })
}

pub fn hosts_file() -> PathBuf {
    test_root().join("etc").join("hosts")
}

/// hosts 夹具所在目录（`test_root()/etc`）——ACL 类测试对目录本身加 deny 的目标
pub fn hosts_dir() -> PathBuf {
    test_root().join("etc")
}

// ---------------------------------------------------------------------------
// 访问控制测试基建（直写降级批；30-spec §2.5 ACL 测试守则）
// ---------------------------------------------------------------------------

/// `icacls` 的 `CREATE_NO_WINDOW`：测试进程 spawn 控制台程序避免闪黑窗
const ICACLS_NO_WINDOW: u32 = 0x0800_0000;

/// Users 组 SID（icacls 用 `*SID` 形式——不受系统语言影响，对提权/非提权进程
/// 均生效）
const USERS_SID: &str = "*S-1-5-32-545";

/// 跑 icacls 子命令，返回退出码是否为 0（**只判退出码不解析输出**——本机
/// 输出中文，r2 守则）
fn icacls_exit_ok(path: &Path, args: &[&str]) -> bool {
    std::process::Command::new("icacls")
        .arg(path)
        .args(args)
        .creation_flags(ICACLS_NO_WINDOW)
        .output()
        .map(|out| out.status.success())
        .unwrap_or(false)
}

/// icacls deny 守卫：构造时对目标路径加 Users 组 deny ACE（`(WD,AD)`，写数据 +
/// 追加数据——拦新建/写入，不拦读），显式 `remove()` 撤销；Drop 仅兜底
/// （已移除则不动、失败不 panic 只记一行）。
///
/// 守则（30-spec §2.5）：
/// - 目录 deny **不加继承标志**（icacls 默认即不加、只作用目录本身；加了
///   `(OI)(CI)` 会让目录内已有文件立刻继承拒绝项）
/// - 撤销命令 `icacls <路径> /remove:d *S-1-5-32-545` **不带权限掩码**——带掩码
///   写法静默无效（提示处理 0 个文件、退出码 1337、拒绝项残留，r4-R4-M5）
/// - icacls 本身失败 = 测试显式红（环境问题不得静默跳过，AGENTS.md §6.4）
/// - 声明顺序：`io_lock` 在前、守卫在后（Rust 逆序 Drop：守卫先移除拒绝、再放锁）
pub struct DenyGuard {
    path: PathBuf,
    removed: bool,
}

impl DenyGuard {
    /// 对路径加 deny `(WD,AD)`（不加继承标志）。icacls 失败即 panic（显式红）
    pub fn deny_write_append(path: impl Into<PathBuf>) -> Self {
        let path = path.into();
        assert!(
            icacls_exit_ok(&path, &["/deny", &format!("{USERS_SID}:(WD,AD)")]),
            "icacls 加拒绝项失败（路径 {}）——ACL 夹具环境问题，测试显式红",
            path.display()
        );
        Self {
            path,
            removed: false,
        }
    }

    /// 显式撤销拒绝项（`/remove:d` **不带权限掩码**）。可重复调用；返回撤销
    /// 是否成功（退出码 0）。测试体末尾调用并断言
    pub fn remove(&mut self) -> bool {
        if self.removed {
            return true;
        }
        let ok = icacls_exit_ok(&self.path, &["/remove:d", USERS_SID]);
        if ok {
            self.removed = true;
        }
        ok
    }
}

impl Drop for DenyGuard {
    fn drop(&mut self) {
        if self.removed {
            return; // 已显式移除，兜底不动
        }
        if !self.remove() {
            // 兜底失败不 panic（Drop 中 panic 会连环炸）；记一行留痕
            eprintln!(
                "[testutil] DenyGuard Drop 兜底撤销失败（路径 {}）——拒绝项可能残留",
                self.path.display()
            );
        }
    }
}

/// `share_mode` 占用句柄夹具：以指定共享模式打开文件并持住句柄，Drop 时关闭。
/// 构造失败 panic（夹具自身失败 = 环境问题，显式红）
///
/// 典型用法（r2 实验六）：
/// - `SHARE_READ_WRITE_NO_DELETE`（共享读写、不共享删除）占住 hosts → 其他
///   rename（替换目标 = 需删除）报 os error 5
/// - `SHARE_NONE`（独占）占住 hosts → 其他写打开报 os error 32
pub struct HeldHandle {
    _file: std::fs::File,
}

/// 共享读 + 共享写、**不共享删除**（FILE_SHARE_READ | FILE_SHARE_WRITE）
pub const SHARE_READ_WRITE_NO_DELETE: u32 = 0x0000_0001 | 0x0000_0002;

/// 独占（不共享任何访问）
pub const SHARE_NONE: u32 = 0x0000_0000;

impl HeldHandle {
    /// 以读+写访问权、指定共享模式打开文件（不 truncate）
    pub fn open(path: &Path, share_mode: u32) -> Self {
        use std::os::windows::fs::OpenOptionsExt;
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .share_mode(share_mode)
            .open(path)
            .unwrap_or_else(|e| panic!("占用句柄夹具打开失败（{}）: {e}", path.display()));
        Self { _file: file }
    }
}

/// 覆写测试 hosts 文件内容。快照文件（hosts.last）是 hosts 的衍生物，
/// 随本次覆写一并删除——每个测试从「无快照」基线出发，互不继承冲突状态
/// （首个 apply 建快照，后续 apply 正常比对）
pub fn write_hosts(content: &str) {
    std::fs::write(hosts_file(), content).expect("覆写测试 hosts 失败");
    let _ = std::fs::remove_file(crate::store::config_dir().join("hosts.last"));
}

pub fn read_hosts() -> String {
    std::fs::read_to_string(hosts_file()).expect("读测试 hosts 失败")
}

// ---------------------------------------------------------------------------
// 快照字体双模式（change snapshot-real-font-mode，20-api.md 为实现规格真源）：
// 默认 Builtin（红线轨，行为与现状逐字节一致）；SNAPSHOT_FONT_MODE=real 显式
// 进入真实轨会话（系统字体自装链 + 基线目录指向 tests/snapshots-real/）。
// 进程级单模式——kittest 渲染按 pass 缓存且无 remove_font，装入不可逆，
// 双轨双跑机制证死（r2 C1），单模式会话天然不交叉
// ---------------------------------------------------------------------------

/// 快照字体模式（进程级单选——单模式会话，r2 C1 修复路径 Ⅲ）
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum SnapshotFontMode {
    /// 默认：仅内置字体轨（红线），行为与现状完全一致
    Builtin,
    /// 显式会话：真实字体轨（字体链替换 + 基线目录指向本地）
    Real,
}

/// 探测结果（五系统字体文件存在 = 真实轨可用）
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ProbeResult {
    Available,
    Unavailable,
}

/// 系统字体目录（读取路径拼法与库 `read_system_font` 一致：固定拼接无环境
/// 探测，r2 M3 落定 R1）
const SYSTEM_FONT_DIR: &str = "C:\\Windows\\Fonts";

/// 五系统字体文件名（正文 / 标题 / 图标 / 中文 / 符号，序即指纹混合序；
/// 符号档 = Segoe UI Symbol，r6 附录——状态栏 ✓/✗ 的字形来源）
const SYSTEM_FONT_FILES: [&str; 5] = [
    "segoeui.ttf",
    "segoeuib.ttf",
    "segmdl2.ttf",
    "msyh.ttc",
    "seguisym.ttf",
];

/// 五文件**存在性**探测（仅 5 次 stat，零字节 IO——r3 M3 / r5 M3：builtin 裸跑
/// 不做任何字体字节读取）
fn probe_system_fonts() -> ProbeResult {
    let dir = std::path::Path::new(SYSTEM_FONT_DIR);
    let all_exist = SYSTEM_FONT_FILES
        .iter()
        .all(|name| dir.join(name).exists());
    if all_exist {
        ProbeResult::Available
    } else {
        ProbeResult::Unavailable
    }
}

/// 纯函数（可单测，注入 env 值与探测结果）：缺省 / `"builtin"` → Builtin；
/// `"real"` + 探测可用 → Real；`"real"` + 探测不可用 → 降级 Builtin（eprintln
/// 说明原因）；其他值 panic（信息列出合法值，对齐 kittest UPDATE_SNAPSHOTS
/// 非法值行为）
pub fn resolve_mode(env_value: Option<&str>, probe: ProbeResult) -> SnapshotFontMode {
    match env_value {
        None => SnapshotFontMode::Builtin,
        Some("builtin") => SnapshotFontMode::Builtin,
        Some("real") => match probe {
            ProbeResult::Available => SnapshotFontMode::Real,
            ProbeResult::Unavailable => {
                eprintln!(
                    "[snapshot-font] SNAPSHOT_FONT_MODE=real 但系统字体探测不可用\
                    （{SYSTEM_FONT_DIR} 下需 {}），降级 Builtin",
                    SYSTEM_FONT_FILES.join(" / ")
                );
                SnapshotFontMode::Builtin
            }
        },
        Some(other) => panic!(
            "SNAPSHOT_FONT_MODE 非法值 {other:?}（合法值：builtin | real，缺省 = builtin）"
        ),
    }
}

/// 进程级壳：OnceLock 一次执行「读 env + 五文件存在性探测」。字节惰性——
/// builtin 会话全程零字体字节 IO（探测仅存在性 stat）
pub fn snapshot_font_mode() -> SnapshotFontMode {
    static MODE: OnceLock<SnapshotFontMode> = OnceLock::new();
    *MODE.get_or_init(|| {
        let env_value = std::env::var("SNAPSHOT_FONT_MODE").ok();
        resolve_mode(env_value.as_deref(), probe_system_fonts())
    })
}

/// 五文件字节 FNV-1a 64 顺序混合（纯函数，跨进程稳定——std `DefaultHasher`
/// 不保证跨版本稳定，不适用；手写零新依赖）。缺失文件以空切片参与混合
pub fn font_fingerprint(bytes: [&[u8]; 5]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325; // FNV-1a 64 offset basis
    for slice in bytes {
        for &byte in slice {
            hash ^= u64::from(byte);
            hash = hash.wrapping_mul(0x100_0000_01b3); // FNV-1a 64 prime
        }
    }
    hash
}

/// epaint `Blob` 同构别名（egui 根未再导出 Blob；`FontData::from_blob` 形参
/// 即此类型）
type FontBlob = std::sync::Arc<dyn AsRef<[u8]> + Send + Sync>;

/// 真实轨字体资产（进程级惰性缓存，仅 real 会话触发读盘一次）：同一份字节
/// 两用——安装 Blob + 指纹（r2 M2/M5，顺序钉死：读字节 → 算指纹 → 缓存）
pub struct RealFontAssets {
    /// segoeui.ttf 字节（读取失败 None → 整体回落 assets Inter，TOCTOU 防御档）
    pub body: Option<FontBlob>,
    /// segoeuib.ttf 字节（与 body 成对回落）
    pub bold: Option<FontBlob>,
    /// segmdl2.ttf 字节（独立判断，缺失仅图标位 tofu）
    pub icons: Option<FontBlob>,
    /// msyh.ttc 字节（face 0 同份字节装三族）
    pub cjk: Option<FontBlob>,
    /// seguisym.ttf 字节（同份字节装三族——状态栏 ✓/✗ 等符号字形来源，r6 附录）
    pub symbols: Option<FontBlob>,
    /// 五文件字节 FNV-1a 64 指纹（缺失文件以空切片参与）
    pub fingerprint: u64,
}

/// 字节缓存（惰性，仅 real 会话经 `install_real_fonts` / `real_snapshot_options`
/// 触发）：首次调用读五文件字节 → Blob（Arc）进程级缓存 + FNV-1a 指纹，
/// 同一份字节两用（安装 + 指纹）；builtin 会话全程不进此函数，零字体字节 IO
pub fn real_font_assets() -> &'static RealFontAssets {
    static ASSETS: OnceLock<RealFontAssets> = OnceLock::new();
    ASSETS.get_or_init(|| {
        let dir = std::path::Path::new(SYSTEM_FONT_DIR);
        let mut slots: [Option<Vec<u8>>; 5] = [None, None, None, None, None];
        for (slot, name) in slots.iter_mut().zip(SYSTEM_FONT_FILES) {
            match std::fs::read(dir.join(name)) {
                Ok(bytes) => *slot = Some(bytes),
                Err(e) => {
                    eprintln!("[snapshot-font] 系统字体 {name} 读取失败（{e}）：该档按缺失处理")
                }
            }
        }
        let [body, bold, icons, cjk, symbols] = slots;
        let fingerprint = font_fingerprint([
            body.as_deref().unwrap_or(&[]),
            bold.as_deref().unwrap_or(&[]),
            icons.as_deref().unwrap_or(&[]),
            cjk.as_deref().unwrap_or(&[]),
            symbols.as_deref().unwrap_or(&[]),
        ]);
        RealFontAssets {
            body: body.map(|b| std::sync::Arc::new(b) as FontBlob),
            bold: bold.map(|b| std::sync::Arc::new(b) as FontBlob),
            icons: icons.map(|b| std::sync::Arc::new(b) as FontBlob),
            cjk: cjk.map(|b| std::sync::Arc::new(b) as FontBlob),
            symbols: symbols.map(|b| std::sync::Arc::new(b) as FontBlob),
            fingerprint,
        }
    })
}

/// 真实轨基线目录（相对 crate 根，与 kittest 默认 `tests/snapshots` 同口径）
const REAL_SNAPSHOT_DIR: &str = "tests/snapshots-real";

/// 清空真实轨基线目录的 png（.png / .new.png / .diff.png / .old.png 一并），
/// 返回删除张数（`ensure_real_baseline_dir` 的「指纹不符 / 指纹文件损坏」共用）
fn clear_real_baseline_pngs(dir: &std::path::Path) -> usize {
    let mut removed = 0usize;
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().is_some_and(|ext| ext.eq_ignore_ascii_case("png"))
                && std::fs::remove_file(&path).is_ok()
            {
                removed += 1;
            }
        }
    }
    removed
}

/// 维护真实轨基线目录（D3 护栏，**全参数化**——r1 I3 + r3 I1：dir 与
/// fingerprint 均显式传入，生产调用点传 `REAL_SNAPSHOT_DIR` 与
/// `real_font_assets().fingerprint`，单测传临时目录 + fixture 字节直算）。
/// 目录/指纹文件缺失 → 创建 + 写当前指纹；指纹不符 → 清空该目录 png + 覆写
/// 指纹 + eprintln（Windows 更新换字体字节后本地基线整体过期；清目录后红因
/// 变 baseline missing，kittest 报错自带 UPDATE_SNAPSHOTS=1 播种指引）；
/// 指纹文件存在但内容非数字（手改坏 / 写入中断半截）→ 按过期处理（M1，
/// stage1-r1：损坏 = 不可验证 = 过期，同样清 png + 覆写，eprintln 单独说明
/// 损坏原因——红因统一收敛到 baseline missing 带播种指引）。
/// 幂等：指纹一致直接返回（重复调用廉价，只读一次指纹文件）
pub fn ensure_real_baseline_dir(dir: &std::path::Path, fingerprint: u64) {
    let marker = dir.join(".font-fingerprint");
    let raw = std::fs::read_to_string(&marker).ok();
    let current = raw.as_deref().and_then(|text| text.trim().parse::<u64>().ok());
    if current == Some(fingerprint) {
        return;
    }
    if raw.is_some() {
        // 指纹不符或指纹文件损坏：本地基线整体过期——清空 png
        let removed = clear_real_baseline_pngs(dir);
        match current {
            Some(old) => eprintln!(
                "[snapshot-font] 字体指纹变化（{old} → {fingerprint}）：真实轨基线过期，\
                已清 {removed} 张 png；请以 SNAPSHOT_FONT_MODE=real UPDATE_SNAPSHOTS=1 重播基线"
            ),
            None => eprintln!(
                "[snapshot-font] 指纹文件损坏（内容非数字，按过期处理）：\
                已清 {removed} 张 png；请以 SNAPSHOT_FONT_MODE=real UPDATE_SNAPSHOTS=1 重播基线"
            ),
        }
    }
    std::fs::create_dir_all(dir).expect("创建真实轨基线目录失败");
    std::fs::write(&marker, format!("{fingerprint}")).expect("写真实轨字体指纹失败");
}

/// real 模式 builder 级快照选项（20-api §4）：output_path = tests/snapshots-real/。
/// 内部先执行 `ensure_real_baseline_dir` 护栏（r3 I2 接线点：只在 harness builder
/// 构造时调用、每 harness 一次 → 时序必然先于任何快照比较）。
/// 构造 = `SnapshotOptions::new().output_path(dir)`——kittest `SnapshotOptions`
/// 为 #[non_exhaustive]，禁结构体字面量（含 FRU，r2 I1）
pub fn real_snapshot_options() -> egui_kittest::SnapshotOptions {
    let assets = real_font_assets();
    ensure_real_baseline_dir(std::path::Path::new(REAL_SNAPSHOT_DIR), assets.fingerprint);
    egui_kittest::SnapshotOptions::new().output_path(REAL_SNAPSHOT_DIR)
}

/// 每个 real 模式 harness 的 context_setup 里调用（接线侧保证字体先于
/// `theme::install_styles`——与生产启动序一致：Heading 命名族装了 segoeuib 后
/// styles 的字阶绑定才有真实字形）。**不加 OnceLock**：kittest context_setup
/// 是每 harness FnOnce，天然 per-Context——库 `install_fonts` 的进程级
/// OnceLock 幂等在 kittest 每 harness 独立 Context 下只装首个 Context，其余
/// 拿内置字体渲染且全绿、首播固化错误基线（r1 C1），故自装链不调库
/// `install_fonts`、也不加 OnceLock。字节取 `real_font_assets()` 进程级缓存
/// （读盘一次，Arc 共享，安装零重复 IO；每 harness 仍有字体解析 CPU 成本，
/// r3 M6 口径）
pub fn install_real_fonts(ctx: &egui::Context) {
    let assets = real_font_assets();

    // 正文 + 标题（复刻库链路两档，同 Priority）：Segoe 任一缺失 → 整体回落
    // assets Inter 两字重（库「避免混搭」语义；覆盖探测通过后到安装之间文件
    // 被移除的 TOCTOU 防御窗口，r3 M4——防御性代码，按存在性核对不要求单测可达）
    let (body, bold) = match (&assets.body, &assets.bold) {
        (Some(body_bytes), Some(bold_bytes)) => (
            egui::FontData::from_blob(body_bytes.clone(), 0),
            egui::FontData::from_blob(bold_bytes.clone(), 0),
        ),
        _ => {
            eprintln!(
                "[snapshot-font] Segoe 正文/标题字节读取缺失（TOCTOU 窗口），回落 assets Inter"
            );
            (
                egui::FontData::from_static(crate::theme::INTER_REGULAR),
                egui::FontData::from_static(crate::theme::INTER_SEMIBOLD),
            )
        }
    };
    ctx.add_font(egui::FontInsert::new(
        "ui-body",
        body,
        vec![egui::InsertFontFamily {
            family: egui::FontFamily::Proportional,
            priority: egui::FontPriority::Highest,
        }],
    ));
    ctx.add_font(egui::FontInsert::new(
        // 族名引用库 pub 常量（D7 零漂移），非字面量
        egui_fluent2::BOLD_FAMILY,
        bold,
        vec![egui::InsertFontFamily {
            family: egui::FontFamily::Name(egui_fluent2::BOLD_FAMILY.into()),
            priority: egui::FontPriority::Highest,
        }],
    ));

    // 图标档（复刻库链路，独立判断）：Proportional Lowest——链尾，兜底字体与
    // egui 内置在 E700-E8FF 区间均 0 字形，MDL2 仍是图标码位第一命中
    if let Some(icons) = &assets.icons {
        ctx.add_font(egui::FontInsert::new(
            "mdl2-icons",
            egui::FontData::from_blob(icons.clone(), 0),
            vec![egui::InsertFontFamily {
                family: egui::FontFamily::Proportional,
                priority: egui::FontPriority::Lowest,
            }],
        ));
    } else {
        eprintln!("[snapshot-font] segmdl2.ttf 缺失：真实轨图标位将为 tofu");
    }

    // 符号档（测试特有，r6 附录 B3 触发）：seguisym.ttf 同份字节**单次
    // FontInsert 携三族**各 Lowest（add_font 按名幂等，同名多次调用会静默丢族，
    // 同 r5 M1 规则）。**插入序在中文档之前**：同族 Lowest 内按插入序查找，
    // 镜像生产「符号库（Segoe UI Symbol）优先于 CJK 字体」的 provider 发现
    // 顺序——状态栏「MCP ✗ 已停用」「提权 ✓」的 ✓/✗ 已装四档（Segoe/雅黑/
    // MDL2/Inter）全不含，缺此档即方块（B3 读图实锤）
    if let Some(symbols) = &assets.symbols {
        ctx.add_font(egui::FontInsert::new(
            "seguisym",
            egui::FontData::from_blob(symbols.clone(), 0),
            vec![
                egui::InsertFontFamily {
                    family: egui::FontFamily::Proportional,
                    priority: egui::FontPriority::Lowest,
                },
                egui::InsertFontFamily {
                    family: egui::FontFamily::Name(egui_fluent2::BOLD_FAMILY.into()),
                    priority: egui::FontPriority::Lowest,
                },
                egui::InsertFontFamily {
                    family: egui::FontFamily::Monospace,
                    priority: egui::FontPriority::Lowest,
                },
            ],
        ));
    } else {
        eprintln!("[snapshot-font] seguisym.ttf 缺失：真实轨状态栏符号（✓/✗）将显示为方块");
    }

    // 中文档（测试特有，r4 I1）：msyh.ttc face 0 同份字节**单次 FontInsert 携
    // 三族**各 Lowest（egui 0.38 原生支持 TTC index）——生产中文走 eframe
    // provider 按族发现，kittest 裸 Context 零 provider 且 epaint 字形回退按族
    // 构建（本族 → provider → notdef），缺族即该族中文 tofu；同名三次 add_font
    // 会静默丢两族（add_font 按名幂等，r5 M1 实证）。Lowest：雅黑含拉丁字形，
    // 高档会抢 Segoe/Inter 字形
    if let Some(cjk) = &assets.cjk {
        ctx.add_font(egui::FontInsert::new(
            "msyh",
            egui::FontData::from_blob(cjk.clone(), 0),
            vec![
                egui::InsertFontFamily {
                    family: egui::FontFamily::Proportional,
                    priority: egui::FontPriority::Lowest,
                },
                egui::InsertFontFamily {
                    family: egui::FontFamily::Name(egui_fluent2::BOLD_FAMILY.into()),
                    priority: egui::FontPriority::Lowest,
                },
                egui::InsertFontFamily {
                    family: egui::FontFamily::Monospace,
                    priority: egui::FontPriority::Lowest,
                },
            ],
        ));
    } else {
        eprintln!("[snapshot-font] msyh.ttc 缺失：真实轨中文将显示为方块");
    }
}

#[cfg(test)]
mod snapshot_font_mode_tests {
    use super::*;

    #[test]
    fn t_font_fingerprint_deterministic() {
        // A1：同字节同值（跨调用稳定）/ 异字节异值 / 顺序敏感 / 空切片参与 /
        // 符号档字节参与混合（r6 附录：指纹集四→五）
        let a: &[u8] = b"alpha";
        let b: &[u8] = b"beta";
        let c: &[u8] = b"gamma";
        let d: &[u8] = b"delta";
        let e: &[u8] = b"epsilon";
        assert_eq!(
            font_fingerprint([a, b, c, d, e]),
            font_fingerprint([a, b, c, d, e]),
            "同字节同值（跨调用稳定）"
        );
        let d2: &[u8] = b"deltt";
        assert_ne!(
            font_fingerprint([a, b, c, d, e]),
            font_fingerprint([a, b, c, d2, e]),
            "异字节异值"
        );
        assert_ne!(
            font_fingerprint([a, b, c, d, e]),
            font_fingerprint([b, a, c, d, e]),
            "顺序敏感（文件序即混合序）"
        );
        assert_ne!(
            font_fingerprint([a, b, c, d, e]),
            font_fingerprint([a, b, c, d, &[]]),
            "缺一文件（空切片）指纹改变"
        );
        // 符号档（第 5 位）字节参与混合：替换符号字节 → 指纹变
        let e2: &[u8] = b"epsilo";
        assert_ne!(
            font_fingerprint([a, b, c, d, e]),
            font_fingerprint([a, b, c, d, e2]),
            "符号档字节参与指纹混合（r6 附录回归钉）"
        );
        // FNV-1a 64 算法钉：五个空切片 = 仅偏移基（FNV-1a 64 offset basis）
        assert_eq!(
            font_fingerprint([&[], &[], &[], &[], &[]]),
            0xcbf2_9ce4_8422_2325,
            "空输入 = FNV-1a 64 offset basis（算法回归钉）"
        );
    }

    #[test]
    fn t_resolve_mode_matrix() {
        // A2：env 值与探测结果均为注入参数（不经进程壳——r3 I1 调度序解耦）
        assert_eq!(
            resolve_mode(None, ProbeResult::Available),
            SnapshotFontMode::Builtin,
            "缺省 → Builtin（红线默认）"
        );
        assert_eq!(
            resolve_mode(None, ProbeResult::Unavailable),
            SnapshotFontMode::Builtin
        );
        assert_eq!(
            resolve_mode(Some("builtin"), ProbeResult::Available),
            SnapshotFontMode::Builtin
        );
        assert_eq!(
            resolve_mode(Some("builtin"), ProbeResult::Unavailable),
            SnapshotFontMode::Builtin
        );
        assert_eq!(
            resolve_mode(Some("real"), ProbeResult::Available),
            SnapshotFontMode::Real,
            "real + 探测可用 → Real"
        );
        assert_eq!(
            resolve_mode(Some("real"), ProbeResult::Unavailable),
            SnapshotFontMode::Builtin,
            "real + 探测不可用 → 降级 Builtin"
        );
    }

    #[test]
    #[should_panic(expected = "SNAPSHOT_FONT_MODE")]
    fn t_resolve_mode_illegal_panics() {
        // 非法值 panic（对齐 kittest UPDATE_SNAPSHOTS 非法值行为），信息列出合法值
        let _ = resolve_mode(Some("auto"), ProbeResult::Available);
    }

    /// M4（stage1-r1）：断言 panic 时也清理临时目录——Drop 兜底，测试体不再
    /// 手动 remove（正常路径由 Drop 收尾，失败路径不再泄漏 %TEMP% 空壳）
    struct TempDirGuard(std::path::PathBuf);
    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn t_ensure_real_baseline_dir_lifecycle() {
        // A3：dir 传临时目录 + fingerprint 由 fixture 字节直算——不触碰本机真实
        // 基线、不依赖进程壳初始化顺序（r1 I3 + r3 I1）
        let dir = std::env::temp_dir().join(format!(
            "rust-switchhosts-ensure-baseline-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _guard = TempDirGuard(dir.clone());
        let fp = font_fingerprint([b"fa", b"fb", b"fc", b"fd", b"fe"]);
        // 1) 目录缺失 → 创建 + 写指纹
        ensure_real_baseline_dir(&dir, fp);
        assert!(dir.is_dir(), "目录缺失应被创建");
        let marker = dir.join(".font-fingerprint");
        assert_eq!(
            std::fs::read_to_string(&marker).unwrap(),
            fp.to_string(),
            "指纹文件应写入当前指纹"
        );
        // 2) 指纹一致 → 不动目录（哨兵 png 重跑后仍在）
        std::fs::write(dir.join("sentinel.png"), b"png-bytes").unwrap();
        ensure_real_baseline_dir(&dir, fp);
        assert!(dir.join("sentinel.png").exists(), "指纹一致不应清目录");
        assert_eq!(std::fs::read_to_string(&marker).unwrap(), fp.to_string());
        // 3) 指纹不符 → 清空 png、覆写指纹、目录仍在
        let fp2 = font_fingerprint([b"fa2", b"fb", b"fc", b"fd", b"fe"]);
        assert_ne!(fp, fp2);
        ensure_real_baseline_dir(&dir, fp2);
        assert!(!dir.join("sentinel.png").exists(), "指纹不符应清空 png");
        assert!(dir.is_dir(), "清空后目录仍在");
        assert_eq!(
            std::fs::read_to_string(&marker).unwrap(),
            fp2.to_string(),
            "指纹文件应覆写为新指纹"
        );
        // 4) 指纹文件损坏（内容非数字）→ 按过期处理：清空 png、覆写指纹
        //（M1，stage1-r1：损坏不可验证 = 过期，红因统一为 baseline missing 带播种指引）
        std::fs::write(&marker, "not-a-number").unwrap();
        std::fs::write(dir.join("sentinel2.png"), b"png-bytes").unwrap();
        ensure_real_baseline_dir(&dir, fp2);
        assert!(
            !dir.join("sentinel2.png").exists(),
            "指纹文件损坏应按过期处理清空 png"
        );
        assert!(dir.is_dir(), "损坏处理后目录仍在");
        assert_eq!(
            std::fs::read_to_string(&marker).unwrap(),
            fp2.to_string(),
            "损坏后指纹文件应覆写为当前指纹"
        );
    }
}
