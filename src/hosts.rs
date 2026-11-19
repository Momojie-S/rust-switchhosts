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
/// **标记行单行化**（hosts-merge.md §2，2026-11-20）：title 与 origin tag
/// （remote 时内嵌 url）嵌入 begin/end 包裹行前经 [`one_line`] 收敛空白序列——
/// 自由文本可含换行注入生效映射行，与正文标记行剔除同属区块投影完整性防御。
pub fn render_block(entries: &[RenderEntry<'_>]) -> String {
    let mut out = String::from(MANAGED_START);
    for e in entries {
        out.push_str("\n# [");
        out.push_str(&one_line(e.title));
        out.push_str("] begin ");
        out.push_str(&one_line(&e.origin.tag()));
        let content = strip_marker_lines(&e.content.replace("\r\n", "\n"));
        if !content.is_empty() {
            out.push('\n');
            out.push_str(&content);
        }
        out.push_str("\n# [");
        out.push_str(&one_line(e.title));
        out.push_str("] end");
    }
    out.push('\n');
    out.push_str(MANAGED_END);
    out
}

/// 空白序列收敛为单空格（标记行单行化，2026-11-20）：换行/制表等全空白序列
/// 在标记行内不再可能成行，注入面关闭；标记行是注释非正文，空白收敛语义无损
fn one_line(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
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

/// 提取自有标记区块区域（r5b-plan §2.2，冲突检测用）：成对标记取
/// [START..=END] 含标记行全文；无任何自有标记 → None；有 START 无 END →
/// START 到文件尾。换行统一归一为 `\n` 再比较——换行风格差异不算外部修改
/// （merge 落盘本就会按原文件主风格统一，语义无损）。快照与磁盘两侧同函数
/// 提取后比较：`Some ≠ None` 判冲突（标记整块被删也是外部修改——否则 merge
/// 会静默文末追加，恰是要防的事）
pub fn extract_managed_block(content: &str) -> Option<String> {
    let normalized = content.replace("\r\n", "\n");
    let lines: Vec<&str> = normalized.split('\n').collect();
    let start = lines.iter().position(|l| is_marker(l, MANAGED_START))?;
    let end = lines[start + 1..]
        .iter()
        .position(|l| is_marker(l, MANAGED_END))
        .map(|p| p + start + 1);
    let last = end.unwrap_or(lines.len().saturating_sub(1));
    Some(lines[start..=last].join("\n"))
}

/// 剥离四类标记整行（公开版，供冲突模态「导入为条目」处理磁盘区块：
/// 区块内容剥标记行后逐字成为新条目正文，`# [x] begin/end` 等注释行保留）
pub fn strip_all_marker_lines(text: &str) -> String {
    text.lines()
        .filter(|l| !is_any_marker(l))
        .collect::<Vec<_>>()
        .join("\n")
}

// ---------------------------------------------------------------------------
// 「主机名 → 期望 IP」投影（r5b-plan §3.1，「验证解析」数据源）
// ---------------------------------------------------------------------------

/// 正文中的单条映射投影：hostname 已 lowercase 归一；同主机名多行合并
/// expected（round-robin 交集判定用）
#[derive(Debug, Clone, PartialEq)]
pub struct MappingEntry {
    pub hostname: String,
    pub expected: Vec<String>,
}

/// 解析正文为映射投影：走 [`parse_host_line`] 单点判据（非法行/注释剔除）、
/// 主机名 lowercase 归一、同条目内同主机名多行合并 expected、保持首现顺序
pub fn parse_mappings(content: &str) -> Vec<MappingEntry> {
    let mut out: Vec<MappingEntry> = Vec::new();
    let mut index: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    // 已见 (条目序号, IP) 对——病态正文（同主机名数千行 IP 各异）下 expected
    // 线性 contains 会退化为 O(n²)，HashSet 副本保平摊（审计 M-8）
    let mut seen: std::collections::HashSet<(usize, String)> = std::collections::HashSet::new();
    for line in content.lines() {
        let Some((ip, hosts)) = parse_host_line(line) else {
            continue;
        };
        for h in hosts {
            let key = h.to_ascii_lowercase();
            match index.get(&key) {
                Some(&i) => {
                    let ip_s = ip.to_string();
                    if seen.insert((i, ip_s.clone())) {
                        out[i].expected.push(ip_s);
                    }
                }
                None => {
                    let i = out.len();
                    index.insert(key.clone(), i);
                    let ip_s = ip.to_string();
                    seen.insert((i, ip_s.clone()));
                    out.push(MappingEntry {
                        hostname: key,
                        expected: vec![ip_s],
                    });
                }
            }
        }
    }
    out
}

/// 合并：把渲染好的区块落进原 hosts 文本（hosts-merge.md §3）。
///
/// 实现为「掩码标记」两段式：先在原始行序列上标记要删除的行区间（自有区块、
/// 遗留区块、孤儿标记行），再一次性过滤并落位新区块——避免顺序 drain 造成的
/// 索引错位，且保证遗留剥离不会命中自有区块内部的注入标记（红队 P0-1 修复）。
///
/// 幂等：对已合并文件按相同条目再次合并，输出不变（t_idempotent 验证）。
/// 可疑行统计（feature-pack-v0.2.md §2.8）：不符合 `<IP> + 1..n 个主机名`
/// 格式的**非注释非空**行数。统计对象 = 调用方给定全文（apply 侧传合并后落盘
/// 全文）。纯提示性计数，不改行为、不阻断（宽容解析原则不变）。
/// 空行/注释行不是「可疑」（它们本就不参与映射），在计数处预过滤——
/// parse_host_line 对它们的 None 与「解析失败的病行」共用，语义区分留在消费侧。
pub fn count_suspicious_lines(content: &str) -> usize {
    content
        .lines()
        .filter(|l| {
            let t = l.trim();
            !t.is_empty() && !t.starts_with('#') && parse_host_line(l).is_none()
        })
        .count()
}

/// 行解析单点（r5b-plan §0.1）：剥行尾 `#` 注释 → 空白切分 → 首词须合法 IP
/// （v4/v6，std 解析）→ 其余词须全为合法主机名（ASCII [A-Za-z0-9._-]）。
/// 注释行 / 空行 / 非法行 → None。
/// `count_suspicious_lines` / `find_duplicate_hostnames` / `parse_mappings`
/// 三处全走它，判据不漂移；主机名按原文返回（大小写归一是消费方的职责）。
pub fn parse_host_line(line: &str) -> Option<(std::net::IpAddr, Vec<String>)> {
    let trimmed = line.trim();
    if trimmed.is_empty() || trimmed.starts_with('#') {
        return None;
    }
    // 行尾 # 注释容忍：`1.2.3.4 host # 说明` 是合法 hosts 行
    let body = trimmed.split('#').next().unwrap_or("").trim();
    if body.is_empty() {
        return None;
    }
    let mut parts = body.split_whitespace();
    let ip: std::net::IpAddr = parts.next()?.parse().ok()?;
    let mut hosts = Vec::new();
    for h in parts {
        if !h.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '_' || c == '-')
        {
            return None;
        }
        hosts.push(h.to_string());
    }
    if hosts.is_empty() {
        return None;
    }
    Some((ip, hosts))
}

// ---------------------------------------------------------------------------
// 跨条目重复主机名检测（r5b-plan §1：纯提示，与可疑行统计同构——不改行为、
// 不阻断、不清理内容；hosts 对同名先到先得，告警只揭示「谁压谁」）
// ---------------------------------------------------------------------------

/// 判重输入投影（启用条目；调用方过滤 on=true——不进区块就不参与解析）
pub struct DupEntry<'a> {
    pub id: &'a str,
    pub title: &'a str,
    pub content: &'a str,
}

/// 判重报告（Default = 无重复；上限 50 组防病态远端订阅刷屏）
#[derive(Debug, Clone, Default, PartialEq)]
pub struct DuplicateReport {
    /// 按主机名字典序（key 已 lowercase）排序
    pub groups: Vec<DuplicateGroup>,
    /// 超出上限未列出的组数（UI 显示「+N」）
    pub truncated: usize,
}

#[derive(Debug, Clone, PartialEq)]
pub struct DuplicateGroup {
    /// 归一化（小写）形态
    pub hostname: String,
    /// 参与条目，**按条目列表顺序**——顺序即写入区块顺序，首个为实际生效者
    pub participants: Vec<DupParticipant>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct DupParticipant {
    pub entry_id: String,
    pub title: String,
    pub ip: String,
}

/// 跨条目重复主机名检测（r5b-plan §1.2）：
/// - 只报出现在 ≥2 个启用条目的主机名（条目内重复不报——同源数据自身问题，
///   语义与跨条目一致、单独告警收益低，留痕）
/// - 主机名 lowercase 精确匹配，不去尾点（`foo.com.` 与 `foo.com` 在 Windows
///   hosts 是不同名字）；同一 IP 重复也算（先到先得仍是谁压谁）
/// - 每参与者取该条目内该主机名首个映射 IP；无效行跳过（可疑行统计已单独提示）
pub fn find_duplicate_hostnames(entries: &[DupEntry<'_>]) -> DuplicateReport {
    const MAX_GROUPS: usize = 50;
    // hostname(lowercase) -> [(条目序, 首个映射 IP)]；列表天然按条目序增长
    let mut seen: std::collections::HashMap<String, Vec<(usize, String)>> =
        std::collections::HashMap::new();
    for (idx, e) in entries.iter().enumerate() {
        for line in e.content.lines() {
            let Some((ip, hosts)) = parse_host_line(line) else {
                continue;
            };
            for h in hosts {
                let key = h.to_ascii_lowercase();
                let list = seen.entry(key).or_default();
                // 同条目内同主机名只记首个映射 IP（条目内重复不参与判重）
                if !list.iter().any(|(i, _)| *i == idx) {
                    list.push((idx, ip.to_string()));
                }
            }
        }
    }
    let mut dup: Vec<(String, Vec<(usize, String)>)> = seen
        .into_iter()
        .filter(|(_, list)| list.len() >= 2)
        .collect();
    dup.sort_by(|a, b| a.0.cmp(&b.0));
    let truncated = dup.len().saturating_sub(MAX_GROUPS);
    dup.truncate(MAX_GROUPS);
    let groups = dup
        .into_iter()
        .map(|(hostname, list)| DuplicateGroup {
            hostname,
            participants: list
                .into_iter()
                .map(|(idx, ip)| DupParticipant {
                    entry_id: entries[idx].id.to_string(),
                    title: entries[idx].title.to_string(),
                    ip,
                })
                .collect(),
        })
        .collect();
    DuplicateReport { groups, truncated }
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

    // ------------------------------------------------------------------
    // 2026-11-20 代码质量加固批（I2 title/url 换行注入防御，
    // hosts-merge.md §2「标记行单行化」）
    // ------------------------------------------------------------------

    /// 注入复现（断言先行）：title 与 remote url（tag 嵌点）各含
    /// `\n1.2.3.4 evil.com\n` → 旧实现原样嵌入跑红（输出区块含独立注入行）；
    /// 修复后转绿——嵌入点空白收敛单空格、无独立注入行、其余字符保真
    #[test]
    fn t_render_block_newline_injection_single_lined() {
        // title 注入（begin 与 end 两处嵌入点）
        let block = render_block(&[entry("dev\n1.2.3.4 evil.com\nwww", "127.0.0.1 ok.local")]);
        assert!(
            !block.lines().any(|l| l.trim() == "1.2.3.4 evil.com"),
            "title 注入的映射行不得独立成行"
        );
        assert!(
            block.contains("# [dev 1.2.3.4 evil.com www] begin (local)"),
            "begin 标记行空白收敛单空格"
        );
        assert!(
            block.contains("# [dev 1.2.3.4 evil.com www] end"),
            "end 标记行同样单行化"
        );
        assert!(block.contains("127.0.0.1 ok.local"), "正文不受影响");
        // remote url 注入（origin.tag() 嵌点）
        let block2 = render_block(&[remote_entry(
            "gh",
            "https://x.test/a\n1.2.3.4 evil.com\nb",
            "127.0.0.1 ok2.local",
        )]);
        assert!(
            !block2.lines().any(|l| l.trim() == "1.2.3.4 evil.com"),
            "url 注入的映射行不得独立成行"
        );
        assert!(
            block2.contains("(remote: https://x.test/a 1.2.3.4 evil.com b)"),
            "origin tag 空白收敛单空格"
        );
        assert!(block2.contains("127.0.0.1 ok2.local"), "正文不受影响");
    }

    // -- 跨条目重复主机名检测（r5b-plan §1.5）------------------------------

    fn dup<'a>(id: &'a str, title: &'a str, content: &'a str) -> DupEntry<'a> {
        DupEntry { id, title, content }
    }

    #[test]
    fn t_parse_host_line() {
        // 合法形态：v4/v6、多主机名、tab、行尾注释、首尾空白
        let (ip, hosts) = parse_host_line("  1.2.3.4\tA.Example.com b # 注释").unwrap();
        assert_eq!(ip.to_string(), "1.2.3.4");
        assert_eq!(hosts, vec!["A.Example.com".to_string(), "b".to_string()]);
        let (ip, hosts) = parse_host_line("::1 localhost").unwrap();
        assert_eq!(ip.to_string(), "::1");
        assert_eq!(hosts, vec!["localhost".to_string()]);
        // 非法形态：注释行/空行/非法 IP/缺主机名/缺 IP/非法字符
        assert!(parse_host_line("# 全行注释").is_none());
        assert!(parse_host_line("").is_none());
        assert!(parse_host_line("   ").is_none());
        assert!(parse_host_line("300.1.2.3 host").is_none());
        assert!(parse_host_line("1.2.3.4").is_none());
        assert!(parse_host_line("1.2.3.4 # 只有注释").is_none());
        assert!(parse_host_line("localhost only").is_none());
        assert!(parse_host_line("1.2.3.4 bad!host x.y").is_none());
    }

    #[test]
    fn t_dup_none() {
        let r = find_duplicate_hostnames(&[
            dup("a", "A", "127.0.0.1 a.local\n1.2.3.4 b.local"),
            dup("b", "B", "127.0.0.1 c.local"),
        ]);
        assert_eq!(r, DuplicateReport::default());
        // 空输入
        assert_eq!(find_duplicate_hostnames(&[]), DuplicateReport::default());
    }

    #[test]
    fn t_dup_two_entries() {
        // 两启用条目同名不同 IP → 1 组，参与者按条目序，首个即生效者
        let r = find_duplicate_hostnames(&[
            dup("a", "first", "5.5.5.5 same.host"),
            dup("b", "second", "6.6.6.6 same.host"),
        ]);
        assert_eq!(r.groups.len(), 1);
        assert_eq!(r.truncated, 0);
        let g = &r.groups[0];
        assert_eq!(g.hostname, "same.host");
        assert_eq!(g.participants.len(), 2);
        assert_eq!(g.participants[0].entry_id, "a");
        assert_eq!(g.participants[0].ip, "5.5.5.5");
        assert_eq!(g.participants[1].entry_id, "b");
        assert_eq!(g.participants[1].ip, "6.6.6.6");
    }

    #[test]
    fn t_dup_case_insensitive() {
        // 大小写判重，hostname 输出小写；主机名按原文返回由本函数归一
        let r = find_duplicate_hostnames(&[
            dup("a", "A", "1.1.1.1 Foo.Com"),
            dup("b", "B", "2.2.2.2 foo.com"),
        ]);
        assert_eq!(r.groups.len(), 1);
        assert_eq!(r.groups[0].hostname, "foo.com");
    }

    #[test]
    fn t_dup_comments_and_invalid() {
        // 注释行/行尾注释保留合法部分；非法 IP 行/非法字符主机名行剔除
        let r = find_duplicate_hostnames(&[
            dup("a", "A", "# 3.3.3.3 cmt.host\n1.1.1.1 keep.host # 行尾\n9.9.9.9 bad!host\n300.1.2.3 skip.host"),
            dup("b", "B", "2.2.2.2 keep.host"),
        ]);
        assert_eq!(r.groups.len(), 1);
        assert_eq!(r.groups[0].hostname, "keep.host");
        assert_eq!(r.groups[0].participants.len(), 2);
    }

    #[test]
    fn t_dup_within_entry_ignored() {
        // 单条目内同主机名两行 → 不报；跨条目时取首行 IP 为参与者值
        let only = find_duplicate_hostnames(&[dup("a", "A", "1.1.1.1 x.host\n2.2.2.2 x.host")]);
        assert_eq!(only, DuplicateReport::default());
        let r = find_duplicate_hostnames(&[
            dup("a", "A", "1.1.1.1 x.host\n2.2.2.2 x.host"),
            dup("b", "B", "3.3.3.3 x.host"),
        ]);
        assert_eq!(r.groups.len(), 1);
        assert_eq!(r.groups[0].participants.len(), 2);
        assert_eq!(r.groups[0].participants[0].ip, "1.1.1.1", "同条目取首个映射 IP");
        assert_eq!(r.groups[0].participants[1].ip, "3.3.3.3");
    }

    #[test]
    fn t_dup_same_ip_still_reported() {
        let r = find_duplicate_hostnames(&[
            dup("a", "A", "1.1.1.1 same.ip.host"),
            dup("b", "B", "1.1.1.1 same.ip.host"),
        ]);
        assert_eq!(r.groups.len(), 1, "同 IP 跨条目重复也报（先到先得仍是谁压谁）");
    }

    #[test]
    fn t_dup_truncate_cap() {
        // 60 编号组 + base.host = 61 组 → groups=50、truncated=11；组按 hostname 字典序取前 50
        let mut a = String::from("1.1.1.1 base.host\n");
        let mut b = String::from("2.2.2.2 base.host\n");
        for i in 0..60 {
            a.push_str(&format!("1.1.1.1 h{i:03}.dup\n"));
            b.push_str(&format!("2.2.2.2 h{i:03}.dup\n"));
        }
        let r = find_duplicate_hostnames(&[dup("a", "A", &a), dup("b", "B", &b)]);
        assert_eq!(r.groups.len(), 50);
        assert_eq!(r.truncated, 11);
        assert_eq!(r.groups[0].hostname, "base.host");
        assert_eq!(r.groups[1].hostname, "h000.dup");
    }

    #[test]
    fn t_dup_scale_smoke() {
        // 5000 行合成正文 ×2 条目 → 正确聚合、无 panic（规模护栏，防 O(n²) 实现）
        let mut a = String::new();
        let mut b = String::new();
        for i in 0..5000 {
            a.push_str(&format!("10.0.0.{} scale{i}.host\n", i % 250 + 1));
            b.push_str(&format!("10.1.0.{} scale{i}.host\n", i % 250 + 1));
        }
        let r = find_duplicate_hostnames(&[dup("a", "A", &a), dup("b", "B", &b)]);
        assert_eq!(r.groups.len(), 50, "5000 组重复截断到上限");
        assert_eq!(r.truncated, 4950);
    }

    // -- 区块提取（r5b-plan §2.2，冲突检测用）---------------------------------

    #[test]
    fn t_extract_block() {
        // 成对提取：含标记行全文；换行风格归一（\r\n → \n）
        let content = "before\r\n# --- RUST_SWITCHHOSTS_CONTENT_START ---\r\n# [x] begin (local)\r\n1.1.1.1 x.host\r\n# [x] end\r\n# --- RUST_SWITCHHOSTS_CONTENT_END ---\r\nafter";
        let b = extract_managed_block(content).unwrap();
        assert!(b.starts_with(MANAGED_START));
        assert!(b.ends_with(MANAGED_END));
        assert!(b.contains("1.1.1.1 x.host"));
        assert!(!b.contains("before") && !b.contains("after"));
        assert_eq!(b, extract_managed_block(&content.replace("\r\n", "\n")).unwrap(), "换行风格不影响提取结果");
        // 无标记 → None
        assert_eq!(extract_managed_block("127.0.0.1 localhost\n"), None);
        // 空文件 → None
        assert_eq!(extract_managed_block(""), None);
        // 有 START 无 END → START 至文件尾
        let partial = "head\n# --- RUST_SWITCHHOSTS_CONTENT_START ---\nbody\n";
        let b2 = extract_managed_block(partial).unwrap();
        assert!(b2.starts_with(MANAGED_START));
        assert!(b2.contains("body"));
        assert!(!b2.contains("head"));
    }

    // -- 映射投影（r5b-plan §3.3，「验证解析」数据源）-------------------------

    #[test]
    fn t_parse_mappings() {
        // 合法行提取；注释/空行/非法行剔除
        let content = "# 注释\n127.0.0.1 A.Example.com\nbroken line\n300.1.2.3 bad.host\n\n1.2.3.4 b.local # 行尾\n1.2.3.4 a.example.com\n5.6.7.8 a.example.com";
        let m = parse_mappings(content);
        assert_eq!(
            m,
            vec![
                MappingEntry {
                    hostname: "a.example.com".into(),
                    // 三行同主机名合并：127.0.0.1（首行）+ 1.2.3.4 + 5.6.7.8
                    expected: vec!["127.0.0.1".into(), "1.2.3.4".into(), "5.6.7.8".into()],
                },
                MappingEntry {
                    hostname: "b.local".into(),
                    expected: vec!["1.2.3.4".into()],
                },
            ],
            "小写归一、多行合并 expected、保持首现顺序"
        );
        // 空正文/全注释 → 空
        assert!(parse_mappings("").is_empty());
        assert!(parse_mappings("# only comment\n").is_empty());
    }
}
