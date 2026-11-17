//! DNS 解析共享模块（r5b-plan §3.1）：GUI「验证解析」按钮与 MCP
//! `resolve_hostnames` 工具共用。系统解析器（尊重 hosts 文件）并发解析、
//! 单项 5s 超时；**解析失败是数据不是调用失败**（mcp-api.md §3 #7 语义）。
//! 空输入返回空 Vec——「hostnames 至少提供 1 个」的 -32602 校验留在 mcp 层
//! （GUI 空映射不该走 RPC 错误语义）。逻辑自 mcp.rs 原地搬迁，工具契约零改动。

use std::net::ToSocketAddrs;

/// 单主机解析结果：成功带 ips；失败带 error（ips 为空）。两字段互斥，
/// JSON 映射（mcp 层）与 GUI 判定各取所需
#[derive(Debug, Clone)]
pub struct ResolveOutcome {
    pub hostname: String,
    pub ips: Vec<String>,
    pub error: Option<String>,
}

/// 并发解析（去重保序、上限 50 截断——schema 层 minItems/maxItems 与 GUI 侧
/// 双重一致，共享层兜底）。单 hostname 多 IP 全部返回（round-robin 判定用）
pub async fn resolve_hostnames(hostnames: Vec<String>) -> Vec<ResolveOutcome> {
    let mut seen = std::collections::HashSet::new();
    let hostnames: Vec<String> = hostnames
        .into_iter()
        .filter(|h| seen.insert(h.clone()))
        .take(50)
        .collect();
    let tasks: Vec<_> = hostnames
        .into_iter()
        .map(|h| async move {
            let hostname = h.clone();
            let r = tokio::time::timeout(
                std::time::Duration::from_secs(5),
                tokio::task::spawn_blocking(move || {
                    (hostname.as_str(), 80u16)
                        .to_socket_addrs()
                        .map(|it| it.map(|a| a.ip().to_string()).collect::<Vec<String>>())
                }),
            )
            .await;
            match r {
                Err(_) => ResolveOutcome {
                    hostname: h,
                    ips: Vec::new(),
                    error: Some("解析超时（>5s）".to_string()),
                },
                Ok(Err(e)) => ResolveOutcome {
                    hostname: h,
                    ips: Vec::new(),
                    error: Some(format!("任务失败: {e}")),
                },
                Ok(Ok(Err(e))) => ResolveOutcome {
                    hostname: h,
                    ips: Vec::new(),
                    error: Some(format!("{e}")),
                },
                Ok(Ok(Ok(ips))) => ResolveOutcome {
                    hostname: h,
                    ips,
                    error: None,
                },
            }
        })
        .collect();
    futures::future::join_all(tasks).await
}

/// 单主机验证判定（r5b-plan §3.2）：`实际 ∩ 期望 ≠ ∅` → Pass（多 IP 期望
/// round-robin 交集命中即过）；解析报错 → Fail(原因)；否则 Mismatch(实际 IP 列表)
#[derive(Debug, Clone, PartialEq)]
pub enum Verdict {
    Pass,
    Mismatch(Vec<String>),
    Fail(String),
}

pub fn verdict(expected: &[String], outcome: &ResolveOutcome) -> Verdict {
    if let Some(e) = &outcome.error {
        return Verdict::Fail(e.clone());
    }
    let hit = outcome.ips.iter().any(|ip| expected.contains(ip));
    if hit {
        Verdict::Pass
    } else {
        Verdict::Mismatch(outcome.ips.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn out(hostname: &str, ips: &[&str], error: Option<&str>) -> ResolveOutcome {
        ResolveOutcome {
            hostname: hostname.to_string(),
            ips: ips.iter().map(|s| s.to_string()).collect(),
            error: error.map(|s| s.to_string()),
        }
    }

    #[tokio::test]
    async fn t_resolve_shared() {
        // localhost 命中（尊重 hosts）；空输入 → 空 Vec（schema 校验在 mcp 层）
        let r = resolve_hostnames(vec!["localhost".into()]).await;
        assert_eq!(r.len(), 1);
        assert!(r[0].error.is_none());
        assert!(!r[0].ips.is_empty(), "localhost 应解析成功");
        // 不存在域名 → error 形态（解析失败是数据不是调用失败）
        let r = resolve_hostnames(vec!["definitely-invalid-hostname-xyz.invalid".into()]).await;
        assert_eq!(r.len(), 1);
        assert!(r[0].error.is_some());
        // 去重保序
        let r = resolve_hostnames(vec![
            "localhost".into(),
            "localhost".into(),
            "127.0.0.1.nip.io".into(),
        ])
        .await;
        assert_eq!(r.len(), 2, "重复主机名去重");
        // >50 截断
        let many: Vec<String> = (0..60).map(|i| format!("h{i}.example.invalid")).collect();
        let r = resolve_hostnames(many).await;
        assert_eq!(r.len(), 50, "共享层兜底截断到 50");
        // 空输入
        assert!(resolve_hostnames(vec![]).await.is_empty());
    }

    #[test]
    fn t_verdict() {
        let expected = vec!["1.2.3.4".to_string()];
        // 交集命中 → Pass
        assert_eq!(
            verdict(&expected, &out("h", &["1.2.3.4", "5.6.7.8"], None)),
            Verdict::Pass
        );
        // 多 IP 期望，命中其一即 Pass
        let multi = vec!["1.2.3.4".to_string(), "5.6.7.8".to_string()];
        assert_eq!(verdict(&multi, &out("h", &["5.6.7.8"], None)), Verdict::Pass);
        // 解析成功但不含期望 → Mismatch 带实际列表
        assert_eq!(
            verdict(&expected, &out("h", &["9.9.9.9"], None)),
            Verdict::Mismatch(vec!["9.9.9.9".to_string()])
        );
        // 解析报错 → Fail 带原因
        assert_eq!(
            verdict(&expected, &out("h", &[], Some("解析超时（>5s）"))),
            Verdict::Fail("解析超时（>5s）".to_string())
        );
    }
}
