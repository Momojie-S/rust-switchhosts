//! 系统 hosts 渲染/合并纯函数（无 IO，单测主战场）。
//!
//! 本文件是 docs/hosts-merge.md 的实现。硬性约束（AGENTS.md §4.1/§4.6）：
//! 只有标记区块内可以被改动，区块外内容逐字保留；唯一例外是旧 SwitchHosts
//! 遗留区块的剥离与多余标记行的防御性清理（hosts-merge.md §3.4）。

/// 自有区块起始标记（整行匹配，允许首尾空白）
pub const MANAGED_START: &str = "# --- RUST_SWITCHHOSTS_CONTENT_START ---";
/// 自有区块结束标记
pub const MANAGED_END: &str = "# --- RUST_SWITCHHOSTS_CONTENT_END ---";
/// 旧 SwitchHosts 遗留起始标记（识别用于剥离）
pub const LEGACY_START: &str = "# --- SWITCHHOSTS_CONTENT_START ---";
/// 旧 SwitchHosts 遗留结束标记
pub const LEGACY_END: &str = "# --- SWITCHHOSTS_CONTENT_END ---";

/// 待渲染条目（已由调用方过滤 on=true）
#[derive(Debug, Clone)]
pub struct RenderEntry<'a> {
    pub title: &'a str,
    pub origin: Origin<'a>,
    pub content: &'a str,
}

/// 条目来源标签：`(local)` 或 `(remote: <url>)`
#[derive(Debug, Clone)]
pub enum Origin<'a> {
    Local,
    Remote { url: &'a str },
}

impl Origin<'_> {
    pub fn tag(&self) -> String {
        match self {
            Origin::Local => "(local)".to_string(),
            Origin::Remote { url } => format!("(remote: {url})"),
        }
    }
}

/// 合并结果：`legacy_stripped`/`had_managed_block` 供状态栏展示
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergeResult {
    pub content: String,
    pub legacy_stripped: bool,
    pub had_managed_block: bool,
}

/// 标记整行匹配：允许行首行尾空白，大小写敏感（hosts-merge.md §1）
fn is_marker(line: &str, marker: &str) -> bool {
    line.trim() == marker
}

fn is_any_marker(line: &str) -> bool {
    is_marker(line, MANAGED_START)
        || is_marker(line, MANAGED_END)
        || is_marker(line, LEGACY_START)
        || is_marker(line, LEGACY_END)
}

/// 渲染自有区块（hosts-merge.md §2）。产出以 `\n` 分行的区块文本（无尾换行），
/// 换行统一在 [`merge_hosts`] 中按原文件主风格落盘。
///
/// 条目正文原样嵌入，不解析、不改写（仅做 `\r\n`→`\n` 的换行归一化，属 §3.1 的
/// 文件级换行规则范畴）；条目正文内的重复行/冲突映射不做清理。
/// **唯一例外**：与四类区块标记整行匹配的行一律剔除——remote 内容可注入标记行，
/// 嵌入后再合并会复刻「旧版覆盖丢失 Tailscale 段」事故（hosts-merge.md §2，2026-11-14 红队评审）。
pub fn render_block(entries: &[RenderEntry<'_>]) -> String {
    let mut out = String::from(MANAGED_START);
    for e in entries {
        out.push_str("\n# [");
        out.push_str(e.title);
        out.push_str("] begin ");
        out.push_str(&e.origin.tag());
        let content = strip_marker_lines(&e.content.replace("\r\n", "\n"));
        if !content.is_empty() {
            out.push('\n');
            out.push_str(&content);
        }
        out.push_str("\n# [");
        out.push_str(e.title);
        out.push_str("] end");
    }
    out.push('\n');
    out.push_str(MANAGED_END);
    out
}

/// 消毒（条目正文用）：剔除与四类区块标记整行匹配的行（行首行尾空白容忍，与标记匹配规则一致）
fn strip_marker_lines(text: &str) -> String {
    text.lines()
        .filter(|l| !is_any_marker(l))
        .collect::<Vec<_>>()
        .join("\n")
}

/// 消毒（merge 侧 rendered_block 用，纵深防御）：剔除区块**内部**的标记行注入，
/// 但保留区块自身的首行 MANAGED_START 与尾行 MANAGED_END
fn sanitize_block_lines(text: &str) -> Vec<String> {
    let lines: Vec<&str> = text.lines().collect();
    let last = lines.len().saturating_sub(1);
    lines
        .iter()
        .enumerate()
        .filter_map(|(i, l)| {
            if is_any_marker(l) {
                let keep_self_start = i == 0 && is_marker(l, MANAGED_START);
                let keep_self_end = i == last && is_marker(l, MANAGED_END);
                if keep_self_start || keep_self_end {
                    Some((*l).to_string())
                } else {
                    None
                }
            } else {
                Some((*l).to_string())
            }
        })
        .collect()
}

/// 合并：把渲染好的区块落进原 hosts 文本（hosts-merge.md §3）。
///
/// 实现为「掩码标记」两段式：先在原始行序列上标记要删除的行区间（自有区块、
/// 遗留区块、孤儿标记行），再一次性过滤并落位新区块——避免顺序 drain 造成的
/// 索引错位，且保证遗留剥离不会命中自有区块内部的注入标记（红队 P0-1 修复）。
///
/// 幂等：对已合并文件按相同条目再次合并，输出不变（t_idempotent 验证）。
/// 可疑行统计（feature-pack-v0.2.md §2.8）：不符合 `<IP> + 1..n 个主机名`
/// 格式的非注释非空行数。统计对象 = 调用方给定全文（apply 侧传合并后落盘
/// 全文）。纯提示性计数，不改行为、不阻断（宽容解析原则不变）。
pub fn count_suspicious_lines(content: &str) -> usize {
    content
        .lines()
        .filter(|line| {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                return false;
            }
            // 行尾 # 注释容忍：`1.2.3.4 host # 说明` 是合法 hosts 行
            let body = line.split('#').next().unwrap_or("").trim();
            if body.is_empty() {
                return false;
            }
            !is_valid_hosts_entry(body)
        })
        .count()
}

/// `IP 主机名...` 格式校验：IP 用 std 解析（v4/v6），主机名 ASCII [A-Za-z0-9._-]
fn is_valid_hosts_entry(body: &str) -> bool {
    let mut parts = body.split_whitespace();
    let Some(ip) = parts.next() else {
        return false;
    };
    if ip.parse::<std::net::Ipv4Addr>().is_err() && ip.parse::<std::net::Ipv6Addr>().is_err() {
        return false;
    }
    let hosts: Vec<&str> = parts.collect();
    !hosts.is_empty()
        && hosts.iter().all(|h| {
            !h.is_empty()
                && h.chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '_' || c == '-')
        })
}

pub fn merge_hosts(original: &str, rendered_block: &str) -> MergeResult {
    let eol = if original.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    };
    let normalized = original.replace("\r\n", "\n");
    let mut lines: Vec<String> = normalized.split('\n').map(str::to_string).collect();
    // 空文件 split 出一个 ""，清空避免输出以空行开头
    if lines.len() == 1 && lines[0].is_empty() {
        lines.clear();
    }
    let n = lines.len();

    let mut removed = vec![false; n];
    let mut legacy_stripped = false;
    let mut had_managed_block = false;

    // —— 标记自有区块：第一处 START..=END 为替换目标，残余区块整块删除 ——
    // 有 START 无 END → 删 START 到文件尾（同遗留策略）
    let mut insert_orig_idx: Option<usize> = None;
    let mut scan_from = 0usize;
    while let Some(s) = (scan_from..n).find(|&k| !removed[k] && is_marker(&lines[k], MANAGED_START))
    {
        had_managed_block = true;
        if insert_orig_idx.is_none() {
            insert_orig_idx = Some(s);
        }
        match (s + 1..n).find(|&k| !removed[k] && is_marker(&lines[k], MANAGED_END)) {
            Some(e) => {
                for k in s..=e {
                    removed[k] = true;
                }
                scan_from = e + 1;
            }
            None => {
                for k in s..n {
                    removed[k] = true;
                }
                break;
            }
        }
    }

    // —— 标记遗留区块（反复剥离直至无残留；无 END 时其后全部视为遗留）——
    // 位于自有区块内部的遗留标记已随区块标记删除，天然跳过（注入防御核心）
    let mut scan_from = 0usize;
    while let Some(s) = (scan_from..n).find(|&k| !removed[k] && is_marker(&lines[k], LEGACY_START))
    {
        legacy_stripped = true;
        match (s + 1..n).find(|&k| !removed[k] && is_marker(&lines[k], LEGACY_END)) {
            Some(e) => {
                for k in s..=e {
                    removed[k] = true;
                }
                scan_from = e + 1;
            }
            None => {
                for k in s..n {
                    removed[k] = true;
                }
                break;
            }
        }
    }

    // —— 孤儿标记行清理（无 START 的散落 END 等未归属标记）——
    for k in 0..n {
        if !removed[k] && is_any_marker(&lines[k]) {
            removed[k] = true;
        }
    }

    // —— 新区块（消毒，防调用方注入；纵深防御，保留区块自身首尾标记）——
    let block = sanitize_block_lines(&rendered_block.replace("\r\n", "\n"));

    // —— 组装输出：过滤被标记行，并把新区块插到第一处自有区块 START 的原位 ——
    let mut out: Vec<String> = Vec::with_capacity(n);
    let mut insert_at: Option<usize> = None;
    for k in 0..n {
        if Some(k) == insert_orig_idx {
            insert_at = Some(out.len());
        }
        if !removed[k] {
            out.push(lines[k].clone());
        }
    }

    match insert_at {
        Some(at) => {
            out.splice(at..at, block);
        }
        None => {
            // 无标记：文末追加，与既有内容之间保证一个空行
            if let Some(last) = out.last() {
                if !last.trim().is_empty() {
                    out.push(String::new());
                }
            }
            out.extend(block);
        }
    }

    let mut content = out.join(eol);
    if !content.is_empty() && !content.ends_with(eol) {
        content.push_str(eol);
    }

    MergeResult {
        content,
        legacy_stripped,
        had_managed_block,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry<'a>(title: &'a str, content: &'a str) -> RenderEntry<'a> {
        RenderEntry {
            title,
            origin: Origin::Local,
            content,
        }
    }

    fn remote_entry<'a>(title: &'a str, url: &'a str, content: &'a str) -> RenderEntry<'a> {
        RenderEntry {
            title,
            origin: Origin::Remote { url },
            content,
        }
    }

    /// 2026-11-14 侦察到的用户机器真实 hosts 样本（71 行）的代表性 fixture：
    /// 前 22 行为系统头部 + localhost + Tailscale 式段落，第 23 行起为旧 SwitchHosts
    /// 遗留 START（无 END）+ GitHub520 块直到 EOF。CRLF 换行。
    const REAL_FIXTURE: &str = "# Copyright (c) 1993-2009 Microsoft Corp.\r\n#\r\n# This is a sample HOSTS file used by Microsoft TCP/IP for Windows.\r\n#\r\n# This file contains the mappings of IP addresses to host names. Each\r\n# entry should be kept on an individual line. The IP address should\r\n# be placed in the first column followed by the corresponding host name.\r\n# The IP address and the host name should be separated by at least one\r\n# space.\r\n#\r\n# Additionally, comments (such as these) may be inserted on individual\r\n# lines or following the machine name denoted by a '#' symbol.\r\n#\r\n# For example:\r\n#\r\n#      102.54.94.97     rhino.acme.com          # source server\r\n#      38.25.63.10      x.acme.com              # x client host\r\n\r\n# localhost name resolution is handled within DNS itself.\r\n# 127.0.0.1       localhost\r\n# ::1             localhost\r\n10.147.18.20     host.taile745e6.ts.net\r\n100.101.102.103  other.taile745e6.ts.net\r\n# --- SWITCHHOSTS_CONTENT_START ---\n# GitHub520 Host Start\n140.82.113.25 alive.github.com\n140.82.114.25 gist.github.com\n# GitHub520 Host End";

    #[test]
    fn t_normal_replace() {
        let original = "# head\r\n# --- RUST_SWITCHHOSTS_CONTENT_START ---\r\n# [old] begin (local)\r\n127.0.0.1 old\r\n# [old] end\r\n# --- RUST_SWITCHHOSTS_CONTENT_END ---\r\n# tail";
        let block = render_block(&[entry("dev", "127.0.0.1 example.local")]);
        let r = merge_hosts(original, &block);
        assert!(r.had_managed_block);
        assert!(!r.legacy_stripped);
        assert!(r.content.contains("# [dev] begin (local)"));
        assert!(r.content.contains("127.0.0.1 example.local"));
        assert!(!r.content.contains("[old]"));
        // 区块外保真（含补尾换行）
        assert!(r.content.starts_with("# head\r\n"));
        assert!(r.content.ends_with("\r\n# tail\r\n"));
        // 区块成对
        assert_eq!(r.content.matches(MANAGED_START).count(), 1);
        assert_eq!(r.content.matches(MANAGED_END).count(), 1);
    }

    #[test]
    fn t_legacy_no_end() {
        // 用户机器现状：遗留 START 无 END → 剥到 EOF，区块外内容保真
        let block = render_block(&[remote_entry(
            "github",
            "https://raw.hellogithub.com/hosts",
            "# GitHub520 Host Start\n140.82.113.25 alive.github.com\n# GitHub520 Host End",
        )]);
        let r = merge_hosts(REAL_FIXTURE, &block);
        assert!(r.legacy_stripped);
        assert!(!r.had_managed_block);
        // 遗留标记消失
        assert!(!r.content.contains(LEGACY_START));
        // 前 22 行逐字一致（真实样本回归）
        let orig_lines: Vec<&str> = REAL_FIXTURE.split("\r\n").collect();
        let out_lines: Vec<&str> = r.content.split("\r\n").collect();
        assert!(out_lines.len() > 22);
        for (i, orig_line) in orig_lines.iter().take(22).enumerate() {
            assert_eq!(&out_lines[i], orig_line, "line {i} diverged");
        }
        // Tailscale 段保留
        assert!(
            r.content
                .contains("10.147.18.20     host.taile745e6.ts.net")
        );
        assert!(
            r.content
                .contains("100.101.102.103  other.taile745e6.ts.net")
        );
        // 新区块落位
        assert!(r.content.contains(MANAGED_START));
        assert!(r.content.contains(MANAGED_END));
        assert!(
            r.content
                .contains("(remote: https://raw.hellogithub.com/hosts)")
        );
    }

    #[test]
    fn t_legacy_paired() {
        let original = "# head\n# --- SWITCHHOSTS_CONTENT_START ---\n# [old] begin (local)\n127.0.0.1 old\n# [old] end\n# --- SWITCHHOSTS_CONTENT_END ---\n# tail";
        let block = render_block(&[entry("dev", "127.0.0.1 dev.local")]);
        let r = merge_hosts(original, &block);
        assert!(r.legacy_stripped);
        assert!(!r.content.contains(LEGACY_START));
        assert!(!r.content.contains(LEGACY_END));
        assert!(!r.content.contains("[old]"));
        assert!(r.content.starts_with("# head\n"));
        assert!(r.content.contains("\n# tail\n"));
        // 无自有标记 → 新区块追加在文件尾
        assert!(
            r.content.ends_with(MANAGED_END) || r.content.ends_with(&format!("{MANAGED_END}\n"))
        );
        assert!(r.content.contains("# [dev] begin (local)"));
    }

    #[test]
    fn t_outside_preserved() {
        // 区块外（前后）内容逐字保留，包括 Tailscale 式段落
        let original = "# a\n10.147.18.20 host.ts.net\n# b\r\n# --- RUST_SWITCHHOSTS_CONTENT_START ---\r\nold\r\n# --- RUST_SWITCHHOSTS_CONTENT_END ---\r\n# after\n192.168.1.1 router.local";
        let block = render_block(&[entry("dev", "127.0.0.1 dev.local")]);
        let r = merge_hosts(original, &block);
        for keep in [
            "# a",
            "10.147.18.20 host.ts.net",
            "# b",
            "# after",
            "192.168.1.1 router.local",
        ] {
            assert!(r.content.contains(keep), "lost: {keep}");
        }
        assert!(!r.content.contains("old\n") && !r.content.contains("old\r\n"));
    }

    #[test]
    fn t_append_when_no_marker() {
        // 无任何标记 → 文件尾追加，间隔一个空行；原文件无尾换行也能落位
        let block = render_block(&[entry("dev", "127.0.0.1 dev.local")]);
        let r = merge_hosts("127.0.0.1 localhost", &block);
        assert_eq!(
            r.content,
            "127.0.0.1 localhost\n\n# --- RUST_SWITCHHOSTS_CONTENT_START ---\n# [dev] begin (local)\n127.0.0.1 dev.local\n# [dev] end\n# --- RUST_SWITCHHOSTS_CONTENT_END ---\n"
        );
        // 原文件以换行结尾时不产生多余空行
        let r2 = merge_hosts("127.0.0.1 localhost\n", &block);
        assert_eq!(
            r2.content,
            "127.0.0.1 localhost\n\n# --- RUST_SWITCHHOSTS_CONTENT_START ---\n# [dev] begin (local)\n127.0.0.1 dev.local\n# [dev] end\n# --- RUST_SWITCHHOSTS_CONTENT_END ---\n"
        );
    }

    #[test]
    fn t_eol_preserve() {
        let block = render_block(&[entry("dev", "127.0.0.1 dev.local")]);
        // CRLF 进 CRLF 出（每个 \n 前面都是 \r）
        let r_crlf = merge_hosts(
            "a\r\n# --- RUST_SWITCHHOSTS_CONTENT_START ---\r\nold\r\n# --- RUST_SWITCHHOSTS_CONTENT_END ---\r\nb",
            &block,
        );
        assert!(r_crlf.content.contains("a\r\n"));
        assert!(r_crlf.content.contains("\r\n# [dev] begin"));
        assert!(r_crlf.content.contains("\r\nb"));
        assert_eq!(
            r_crlf.content.matches("\r\n").count(),
            r_crlf.content.matches('\n').count(),
            "CRLF 输出中不得有孤立 LF"
        );
        // LF 进 LF 出
        let r_lf = merge_hosts(
            "a\n# --- RUST_SWITCHHOSTS_CONTENT_START ---\nold\n# --- RUST_SWITCHHOSTS_CONTENT_END ---\nb",
            &block,
        );
        assert!(r_lf.content.contains("a\n"));
        assert!(r_lf.content.contains("\n# [dev] begin"));
        assert!(!r_lf.content.contains("\r"));
    }

    #[test]
    fn t_order_and_off() {
        // 仅渲染 on=true 条目（调用方过滤），按传入顺序排列
        let block = render_block(&[
            remote_entry("github", "https://raw.hellogithub.com/hosts", "# gh"),
            entry("dev", "127.0.0.1 dev.local"),
        ]);
        let gh = block
            .find("# [github] begin (remote: https://raw.hellogithub.com/hosts)")
            .expect("github begin");
        let dev = block.find("# [dev] begin (local)").expect("dev begin");
        assert!(gh < dev, "entries must render in given order");
        // 「off 条目不出现」的过滤责任在 App::rendered_block（state.rs），见其专属测试
    }

    #[test]
    fn t_empty_block() {
        // 全 off → 空体区块仍带标记（保持标记存在以便下次定位替换）
        let block = render_block(&[]);
        assert!(block.contains(MANAGED_START));
        assert!(block.contains(MANAGED_END));
        assert!(!block.contains("] begin ("));
        // 空区块也能正确落位
        let r = merge_hosts("127.0.0.1 localhost", &block);
        assert_eq!(r.content.matches(MANAGED_START).count(), 1);
        assert_eq!(r.content.matches(MANAGED_END).count(), 1);
    }

    #[test]
    fn t_idempotent() {
        let block = render_block(&[remote_entry(
            "github",
            "https://raw.hellogithub.com/hosts",
            "# GitHub520 Host Start\n140.82.113.25 alive.github.com\n# GitHub520 Host End",
        )]);
        // 用真实样本（遗留无 END）跑两轮
        let first = merge_hosts(REAL_FIXTURE, &block);
        let second = merge_hosts(&first.content, &block);
        assert_eq!(first.content, second.content, "merge must be idempotent");
        // 且第二轮不再报 legacy_stripped
        assert!(!second.legacy_stripped);
        assert!(second.had_managed_block);
    }

    #[test]
    fn t_multi_start() {
        // 多处 START：取第一处 START 与其后第一处 END，多余标记行清理，不 panic
        let original = "# --- RUST_SWITCHHOSTS_CONTENT_START ---\nfirst\n# --- RUST_SWITCHHOSTS_CONTENT_START ---\nnested\n# --- RUST_SWITCHHOSTS_CONTENT_END ---\n# --- RUST_SWITCHHOSTS_CONTENT_START ---\nsecond\n# --- RUST_SWITCHHOSTS_CONTENT_END ---\n# tail";
        let block = render_block(&[entry("dev", "127.0.0.1 dev.local")]);
        let r = merge_hosts(original, &block);
        assert_eq!(r.content.matches(MANAGED_START).count(), 1);
        assert_eq!(r.content.matches(MANAGED_END).count(), 1);
        assert!(r.content.contains("# [dev] begin (local)"));
        assert!(r.content.contains("# tail"));
        // 三个区块范围内的旧内容全部清除
        assert!(!r.content.contains("first"));
        assert!(!r.content.contains("nested"));
        assert!(!r.content.contains("second"));
    }

    #[test]
    fn t_render_format() {
        // begin/end 注释格式与 origin 标签正确
        let block = render_block(&[
            remote_entry("github", "https://raw.hellogithub.com/hosts", "# gh"),
            entry("dev", "127.0.0.1 dev.local"),
        ]);
        let lines: Vec<&str> = block.split('\n').collect();
        assert_eq!(lines[0], MANAGED_START);
        assert_eq!(
            lines[1],
            "# [github] begin (remote: https://raw.hellogithub.com/hosts)"
        );
        assert_eq!(lines[2], "# gh");
        assert_eq!(lines[3], "# [github] end");
        assert_eq!(lines[4], "# [dev] begin (local)");
        assert_eq!(lines[5], "127.0.0.1 dev.local");
        assert_eq!(lines[6], "# [dev] end");
        assert_eq!(*lines.last().unwrap(), MANAGED_END);
        // 正文原样嵌入：GitHub520 自带注释块逐字保留
        let block2 = render_block(&[remote_entry(
            "github",
            "https://raw.hellogithub.com/hosts",
            "# GitHub520 Host Start\n# Update at 2026-01-01\n140.82.113.25 alive.github.com\n# GitHub520 Host End",
        )]);
        assert!(block2.contains("# Update at 2026-01-01\n140.82.113.25 alive.github.com"));
    }

    #[test]
    fn t_marker_with_whitespace() {
        // 标记整行匹配允许首尾空白
        let original = "a\n   # --- RUST_SWITCHHOSTS_CONTENT_START ---   \nold\n\t# --- RUST_SWITCHHOSTS_CONTENT_END ---\t\nb";
        let block = render_block(&[entry("dev", "127.0.0.1 dev.local")]);
        let r = merge_hosts(original, &block);
        assert!(r.had_managed_block);
        assert!(!r.content.contains("old"));
        assert!(r.content.contains("a\n"));
        assert!(r.content.contains("\nb"));
    }

    // ------------------------------------------------------------------
    // 2026-11-14 红队评审补充：正文标记注入防御（hosts-merge.md §6）
    // ------------------------------------------------------------------

    #[test]
    fn t_render_strips_markers() {
        // 条目正文含四类标记行 → render 剔除该行，其余正文逐字保留
        let content = "140.82.113.25 alive.github.com\n# --- SWITCHHOSTS_CONTENT_START ---\n# --- RUST_SWITCHHOSTS_CONTENT_END ---\n# --- SWITCHHOSTS_CONTENT_END ---\n# --- RUST_SWITCHHOSTS_CONTENT_START ---\n1.2.3.4 keep.example";
        let block = render_block(&[remote_entry("github", "https://x.test/hosts", content)]);
        assert!(
            !block.lines().any(|l| l.trim() == LEGACY_START),
            "遗留 START 不得嵌入"
        );
        assert!(
            !block.lines().any(|l| l.trim() == LEGACY_END),
            "遗留 END 不得嵌入"
        );
        assert_eq!(
            block.lines().filter(|l| l.trim() == MANAGED_END).count(),
            1,
            "仅区块自身尾 END"
        );
        assert_eq!(
            block.lines().filter(|l| l.trim() == MANAGED_START).count(),
            1,
            "仅区块自身首 START"
        );
        // 除注入行外正文逐字保留
        assert!(block.contains("140.82.113.25 alive.github.com"));
        assert!(block.contains("1.2.3.4 keep.example"));
    }

    #[test]
    fn t_merge_rejects_marker_in_block() {
        // 纵深防御：绕过 render 直调 merge，传入含标记行的 rendered_block → 消毒
        let poisoned = format!(
            "{MANAGED_START}\n# [evil] begin (local)\n127.0.0.1 evil.local\n{MANAGED_END}\n{LEGACY_START}\n# [evil] end\n{MANAGED_END}"
        );
        let original = "prefix\n";
        let r = merge_hosts(original, &poisoned);
        assert!(
            !r.content.lines().any(|l| l.trim() == LEGACY_START),
            "block 内的遗留 START 不得落盘"
        );
        assert_eq!(r.content.matches(MANAGED_START).count(), 1);
        assert!(r.content.contains("127.0.0.1 evil.local"), "正常正文保留");
        assert!(r.content.starts_with("prefix\n"));
    }

    #[test]
    fn t_legacy_inside_managed() {
        // 红队 P0-1 场景：历史文件的自有区块内含遗留 START（旧版注入残留），
        // 区块下方有「用户的」区块外内容 → 整块替换后不再剥离，区块外保真
        let original = "prefix\n\
            # --- RUST_SWITCHHOSTS_CONTENT_START ---\n\
            # [x] begin (local)\n\
            # --- SWITCHHOSTS_CONTENT_START ---\n\
            # [x] end\n\
            # --- RUST_SWITCHHOSTS_CONTENT_END ---\n\
            suffix\n\
            10.147.18.20 host.taile745e6.ts.net\n";
        let block = render_block(&[entry("dev", "127.0.0.1 dev.local")]);
        let r = merge_hosts(original, &block);
        assert!(r.had_managed_block);
        // 注入行随整块替换消失，遗留剥离不越界
        assert!(!r.content.contains(LEGACY_START));
        assert!(r.content.contains("prefix\n"));
        assert!(r.content.contains("suffix\n"));
        assert!(
            r.content.contains("10.147.18.20 host.taile745e6.ts.net"),
            "区块下方区块外内容必须保真"
        );
        assert!(r.content.contains("127.0.0.1 dev.local"));
        // 幂等
        let r2 = merge_hosts(&r.content, &block);
        assert_eq!(r.content, r2.content);
    }

    #[test]
    fn t_orphan_end_only() {
        // 只有孤儿 END（无 START）→ 清理后追加新区块
        let original = "a\n# --- RUST_SWITCHHOSTS_CONTENT_END ---\nb";
        let block = render_block(&[entry("dev", "127.0.0.1 dev.local")]);
        let r = merge_hosts(original, &block);
        assert!(!r.had_managed_block);
        assert_eq!(
            r.content.matches(MANAGED_END).count(),
            1,
            "孤儿 END 清理，仅存区块内 END"
        );
        assert!(r.content.contains("a\n"));
        assert!(r.content.contains("\nb"));
        assert!(r.content.contains("127.0.0.1 dev.local"));
    }

    #[test]
    fn t_mixed_eol() {
        // 混合换行（含孤立 \r，老 Mac 风格）→ 含 \r\n 即整体 CRLF，区块外逐行保真
        let original = "lf-line\nmixed-crlf\r\nlone-cr\rkeep\n# --- RUST_SWITCHHOSTS_CONTENT_START ---\r\nold\r\n# --- RUST_SWITCHHOSTS_CONTENT_END ---\r\nafter";
        let block = render_block(&[entry("dev", "127.0.0.1 dev.local")]);
        let r = merge_hosts(original, &block);
        assert_eq!(
            r.content.matches("\r\n").count(),
            r.content.matches('\n').count(),
            "输出全 CRLF"
        );
        for keep in ["lf-line", "mixed-crlf", "lone-cr\rkeep", "after"] {
            assert!(r.content.contains(keep), "lost: {keep}");
        }
        assert!(!r.content.contains("old\r\n") && !r.content.contains("\rold"));
    }

    #[test]
    fn t_count_suspicious_lines() {
        // 合法行不计：v4/v6、多主机名、tab 分隔、行尾 # 注释、注释行、空行
        let good = "127.0.0.1 localhost\n\
            ::1 localhost\n\
            0.0.0.0 a.example.com b.example.com\n\
            1.2.3.4\thost.example.com\n\
            5.6.7.8 host.example.com # 行尾注释\n\
            # 全行注释\n\
            \n   \n";
        assert_eq!(count_suspicious_lines(good), 0);
        // 可疑行计数：非法 IP / 缺主机名 / 缺 IP / 非法主机名字符 / 一行多个问题各计 1
        let bad = "300.1.2.3 host\n\
            1.2.3.4\n\
            localhost only\n\
            1.2.3.4 host!\n\
            9.9.9.9 bad!host x.y\n";
        assert_eq!(count_suspicious_lines(bad), 5);
        // 混合：可疑行数只计可疑部分；整行只剩注释（# 前无内容）不算可疑
        let mixed = "# c\n1.1.1.1 ok\nbroken line\n2.2.2.2 ok2 # trailing\n#only-comment\n";
        assert_eq!(count_suspicious_lines(mixed), 1);
        assert_eq!(count_suspicious_lines(""), 0);
    }

    #[test]
    fn t_legacy_no_end_before_managed() {
        // legacy START（无 END）位于自有区块之前 → 按规范其后的全部内容（含
        // 自有区块）视为遗留，剥到 EOF 再追加新区块
        let original = "prefix\n\
            # --- SWITCHHOSTS_CONTENT_START ---\n\
            junk\n\
            # --- RUST_SWITCHHOSTS_CONTENT_START ---\n\
            old-block\n\
            # --- RUST_SWITCHHOSTS_CONTENT_END ---\n\
            suffix\n";
        let block = render_block(&[entry("dev", "127.0.0.1 dev.local")]);
        let r = merge_hosts(original, &block);
        assert!(r.legacy_stripped);
        assert!(r.had_managed_block);
        // 遗留 junk 与旧区块全部清除
        assert!(!r.content.contains("junk"));
        assert!(!r.content.contains("old-block"));
        assert!(!r.content.contains("suffix"));
        // prefix 保留 + 新区块落位
        assert!(r.content.starts_with("prefix\n"));
        assert!(r.content.contains("127.0.0.1 dev.local"));
        assert_eq!(r.content.matches(MANAGED_START).count(), 1);
    }
}
