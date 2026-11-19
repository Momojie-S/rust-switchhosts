//! remote 条目拉取与定时刷新循环（design.md §5）。
//!
//! 拉取失败记录状态下轮重试，不 panic。**内容实际变化才触发 apply**——
//! 定时刷新若每轮都写 hosts + 备份 + flushdns 会产生无意义 IO（对
//! AGENTS.md §4.4「写操作成功后自动 apply」的适用边界：刷新属内容同步，
//! 以「输出会变化」为 apply 条件）。

use crate::apply::ConflictPolicy;
use crate::state::{App, EntryKind, MAX_REFRESH_INTERVAL_SEC};
use anyhow::Context;
use log::{info, warn};
use std::time::Duration;

/// 拉取响应大小上限（防止异常响应吃爆内存）
const MAX_CONTENT_BYTES: usize = 10 * 1024 * 1024;

/// 单条刷新结果（r5b-plan §2.3 决议 4）：apply 段失败不再被吞——手动刷新据此
/// 区分「缓存已更新」与「缓存已更新；系统 hosts 未应用（冲突待处理等）」
#[derive(Debug, Clone)]
pub struct RefreshOutcome {
    pub changed: bool,
    /// apply 失败原因（含冲突跳写）；None = 已应用（或内容无变化无需 apply）
    pub apply_error: Option<String>,
}

/// 拉取客户端：rustls TLS，超时 30s（design.md §5）
pub fn new_client() -> reqwest::Client {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .build()
        .expect("构建 HTTP client 失败")
}

async fn fetch_content(client: &reqwest::Client, url: &str) -> anyhow::Result<String> {
    let resp = client
        .get(url)
        .send()
        .await
        .with_context(|| format!("请求失败: {url}"))?
        .error_for_status()
        .with_context(|| format!("响应状态异常: {url}"))?;
    if let Some(len) = resp.content_length() {
        if len as usize > MAX_CONTENT_BYTES {
            anyhow::bail!("响应过大（{len} 字节，上限 {MAX_CONTENT_BYTES}）: {url}");
        }
    }
    let text = resp.text().await.context("读取响应正文失败")?;
    if text.len() > MAX_CONTENT_BYTES {
        anyhow::bail!("响应过大（{} 字节）: {url}", text.len());
    }
    Ok(text)
}

/// 刷新到期判断（纯函数，单测覆盖边界）：
/// - 从未刷新（last=None）→ 到期（导入无缓存条目优先补）
/// - interval 未知（None）→ 永不到期
/// - `now - last >= min(interval, 365天)*1000` → 到期（interval 先收敛到
///   [`MAX_REFRESH_INTERVAL_SEC`] 上限再 cast——历史超限存量（导入路径无校验）
///   直接 `as i64` 会变负致恒到期高频刷新、`*1000` 会溢出 panic 杀死刷新循环）
fn is_due(last_refresh_ms: Option<i64>, refresh_interval_sec: Option<u64>, now_ms: i64) -> bool {
    match (last_refresh_ms, refresh_interval_sec) {
        (None, _) => true,
        (_, None) => false,
        (Some(last), Some(interval)) => {
            now_ms - last >= (interval.min(MAX_REFRESH_INTERVAL_SEC) as i64) * 1000
        }
    }
}

/// 拉取单个条目并更新缓存。返回 `Ok(changed)`：内容是否变化（决定调用方是否 apply）。
/// 只更新状态与持久化，不负责 apply。
pub async fn refresh_one(app: &App, client: &reqwest::Client, id: &str) -> Result<bool, String> {
    let url = {
        let st = app.read_state();
        let Some(e) = st.entries.iter().find(|e| e.id == id) else {
            return Err(format!("条目不存在: {id}"));
        };
        if e.kind != EntryKind::Remote {
            return Err(format!("条目 {id} 不是 remote 类型"));
        }
        match &e.url {
            Some(u) if !u.is_empty() => u.clone(),
            _ => return Err(format!("条目 {id} 缺少 url")),
        }
    };

    let content = match fetch_content(client, &url).await {
        Ok(c) => c,
        Err(e) => {
            // 失败原因落 entry（R5 UE #3）：UI 区分「从未尝试」与「在失败中」，
            // 不再无限期假死在「等待首次拉取…」；成功拉取时清除（下方写点）。
            // 有意只写内存不 persist（审计 M-5 接受现状）：失败是高频瞬态
            // （断网时每次 tick 都刷新此字段），落盘会把噪声写进 config；
            // 重启丢失「上次失败原因」可接受（回退「等待首次拉取」文案）
            let msg = format!("{e:#}");
            {
                let mut st = app.write_state();
                if let Some(e2) = st.entries.iter_mut().find(|e2| e2.id == id) {
                    e2.last_refresh_error = Some(msg.clone());
                }
            }
            app.waker.wake();
            return Err(msg);
        }
    };

    let changed = {
        let mut st = app.write_state();
        let Some(e) = st.entries.iter_mut().find(|e| e.id == id) else {
            return Err(format!("条目不存在: {id}"));
        };
        let changed = e.content != content;
        if changed {
            e.content = content;
        }
        e.last_refresh_ms = Some(crate::state::now_ms());
        e.last_refresh_error = None;
        changed
    };
    app.persist().await.map_err(|e| e.to_string())?;
    if changed {
        info!("remote 条目 {id} 内容已更新");
    }
    Ok(changed)
}

/// 刷新单个条目并在内容变化时 apply（MCP refresh_remote 带 id、UI「立即刷新」、
/// 首轮导入共用）。冲突策略由调用方定：GUI=Ask（冲突交模态）、MCP=Overwrite。
/// apply 失败（含冲突跳写）经 `RefreshOutcome.apply_error` 显式回传，不再静默。
pub async fn refresh_entry_and_apply(
    app: &App,
    client: &reqwest::Client,
    id: &str,
    policy: ConflictPolicy,
) -> Result<RefreshOutcome, String> {
    let changed = refresh_one(app, client, id).await?;
    if !changed {
        return Ok(RefreshOutcome {
            changed,
            apply_error: None,
        });
    }
    let report = app.apply_now_policy(policy).await;
    Ok(RefreshOutcome {
        changed,
        apply_error: report.error,
    })
}

/// 全量刷新结果：refreshed 携带各自的 apply 段结果（Some = 缓存已更新但未应用）
#[derive(Debug, Clone)]
pub struct RefreshAllResult {
    /// 拉取成功条目（id, apply 错误 None=已应用 / Some=未应用原因）
    pub refreshed: Vec<(String, Option<String>)>,
    /// 拉取失败：(id, 原因)
    pub failed: Vec<(String, String)>,
}

/// 刷新全部 remote 条目；内容变化的条目统一触发**一次** apply（策略由调用方定），
/// apply 失败并入每个 refreshed 条目的 apply_error（r5b-plan §2.3 决议 4）。
pub async fn refresh_all(app: &App, client: &reqwest::Client, policy: ConflictPolicy) -> RefreshAllResult {
    let ids: Vec<String> = {
        let st = app.read_state();
        st.entries
            .iter()
            // 回收站条目不刷（feature-pack-v0.2.md §2.6 遍历过滤矩阵）
            .filter(|e| e.kind == EntryKind::Remote)
            .map(|e| e.id.clone())
            .collect()
    };
    let mut refreshed = Vec::new();
    let mut failed = Vec::new();
    let mut any_changed = false;
    for id in ids {
        match refresh_one(app, client, &id).await {
            Ok(changed) => {
                any_changed |= changed;
                refreshed.push((id, None));
            }
            Err(e) => failed.push((id, e)),
        }
    }
    if any_changed {
        let report = app.apply_now_policy(policy).await;
        if !report.ok {
            // apply 失败显式落到每个成功拉取的条目上（缓存已更新、hosts 未应用）
            let msg = report
                .error
                .unwrap_or_else(|| "未知错误".to_string());
            for entry in refreshed.iter_mut() {
                entry.1 = Some(msg.clone());
            }
        }
    }
    RefreshAllResult { refreshed, failed }
}

/// 定时刷新循环：每 30s 检查一轮，到期条目（[`is_due`]）逐个拉取；
/// 有内容变化时统一 apply 一次。失败记录日志，下轮重试。
pub async fn spawn_refresh_loop(app: App) {
    let client = app.client.clone();
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(Duration::from_secs(30));
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            ticker.tick().await;
            if let Err(e) = tick_once(&app, &client).await {
                warn!("刷新轮次异常: {e}");
            }
        }
    });
}

async fn tick_once(app: &App, client: &reqwest::Client) -> anyhow::Result<()> {
    let now = crate::state::now_ms();
    let due: Vec<String> = {
        let st = app.read_state();
        st.entries
            .iter()
            // 回收站条目不刷（否则已删 remote 每 30s 一条 warn 刷屏）
            .filter(|e| e.kind == EntryKind::Remote)
            .filter(|e| is_due(e.last_refresh_ms, e.refresh_interval_sec, now))
            .map(|e| e.id.clone())
            .collect()
    };
    if due.is_empty() {
        return Ok(());
    }
    info!("定时刷新：{} 个条目到期", due.len());
    let mut any_changed = false;
    for id in due {
        match refresh_one(app, client, &id).await {
            Ok(changed) => any_changed |= changed,
            Err(e) => warn!("刷新条目 {id} 失败（下轮重试）: {e}"),
        }
    }
    if any_changed {
        let report = app.apply_now().await; // 后台循环 GUI 侧 Ask：冲突置位交模态
        if !report.ok {
            warn!("定时刷新轮的 apply 失败（缓存已更新，hosts 未应用）: {}",
                report.error.unwrap_or_default());
        }
    } else {
        app.waker.wake(); // last_refresh_ms 变了，刷新 UI 时间显示
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn t_is_due_boundaries() {
        // 从未刷新 → 到期（优先补）
        assert!(is_due(None, Some(3600), 1000));
        // interval 未知 → 永不到期
        assert!(!is_due(Some(0), None, 10_000_000));
        // 恰好到期（now-last == interval*1000）
        assert!(is_due(Some(0), Some(3600), 3_600_000));
        // 未到期
        assert!(!is_due(Some(0), Some(3600), 3_599_999));
        // 已过期很久
        assert!(is_due(Some(0), Some(60), 10_000_000));
    }

    /// 历史超限存量兜底（2026-11-20 代码质量加固批 A3）：导入路径无校验，
    /// interval 可残留天文数字——clamp 前旧实现 `as i64` 变负（now-last >= 负数
    /// 恒真 → 每 30s 高频刷新语义反转）、`*1000` 溢出 panic（杀死刷新循环）；
    /// clamp 后按 365 天上限封顶判定，不 panic 不变负
    #[test]
    fn t_is_due_overflow_clamp() {
        const YEAR_MS: i64 = 31_536_000_000; // 365 天（秒*1000）
                                             // u64::MAX：负 cast 值域远端
        let huge = u64::MAX;
        assert!(
            !is_due(Some(1_000_000), Some(huge), 1_001_000),
            "未满 365 天不得判到期"
        );
        assert!(is_due(Some(0), Some(huge), YEAR_MS), "满 365 天判到期");
        // i64::MAX as u64 + 1：恰跨入负 cast 值域的边界
        let neg_cast = (i64::MAX as u64) + 1;
        assert!(!is_due(Some(1_000_000), Some(neg_cast), 1_001_000));
        assert!(is_due(Some(0), Some(neg_cast), YEAR_MS));
        // 超限但未到 cast 边界（上限+1 秒）同样封顶为 365 天判定
        assert!(!is_due(Some(0), Some(MAX_REFRESH_INTERVAL_SEC + 1), YEAR_MS - 1000));
        assert!(is_due(Some(0), Some(MAX_REFRESH_INTERVAL_SEC + 1), YEAR_MS));
    }
}
