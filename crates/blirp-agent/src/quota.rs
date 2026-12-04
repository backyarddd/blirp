//! Provider quota & rate-limit tracking across Claude Code CLI, Codex app-server,
//! and OpenRouter.
//!
//! Claude Code quota information is strictly parsed from CLI stdout
//! `rate_limit_event` JSON frames (never by reading credential files).

use std::collections::HashMap;
use std::sync::{Arc, PoisonError, RwLock};
use std::time::Duration;

use blirp_core::config::Config;
use blirp_core::model::{ProviderQuota, QuotaWindow};
use serde_json::{Value as JsonValue, json};
use tokio::io::{AsyncBufReadExt, BufReader};

use crate::runtimes::{
    resolve_runtime_binary, spawn_runtime_stdio, spawn_stderr_drain, write_json_line,
};

const CODEX_PROBE_TIMEOUT: Duration = Duration::from_secs(3);

/// In-memory tracker of the latest observed [`ProviderQuota`] per provider.
#[derive(Debug, Clone, Default)]
pub struct QuotaTracker {
    inner: Arc<RwLock<HashMap<String, ProviderQuota>>>,
}

fn quota_status_rank(status: &str) -> u8 {
    match status.trim().to_ascii_lowercase().as_str() {
        "rejected" | "limited" => 2,
        "allowed_warning" | "warning" => 1,
        _ => 0,
    }
}

impl QuotaTracker {
    pub fn new() -> Self {
        Self::default()
    }

    /// Record a freshly observed quota snapshot.
    ///
    /// - For `claude_code` (where CLI `rate_limit_event` frames arrive one
    ///   `rateLimitType` window at a time), windows are merged by label, the
    ///   overall status reflects the highest severity across the incoming
    ///   status and all merged windows, and `detail` is overwritten so stale
    ///   overage messages clear cleanly.
    /// - For all other providers (full snapshots such as Codex and OpenRouter),
    ///   the entry is replaced directly so stale fields/windows never linger.
    pub fn record(&self, incoming: ProviderQuota) {
        let mut map = self.inner.write().unwrap_or_else(PoisonError::into_inner);
        if incoming.provider_id != "claude_code" {
            if let Some(existing) = map.get(&incoming.provider_id)
                && incoming.observed_at < existing.observed_at
            {
                return;
            }
            map.insert(incoming.provider_id.clone(), incoming);
            return;
        }

        match map.get_mut(&incoming.provider_id) {
            Some(existing) => {
                if incoming.observed_at < existing.observed_at {
                    return;
                }
                existing.display_name = incoming.display_name;
                if incoming.plan_type.is_some() {
                    existing.plan_type = incoming.plan_type;
                }
                existing.balance_usd = incoming.balance_usd;
                existing.limit_usd = incoming.limit_usd;
                existing.usage_daily_usd = incoming.usage_daily_usd;
                existing.usage_weekly_usd = incoming.usage_weekly_usd;
                existing.detail = incoming.detail;

                for win in incoming.windows {
                    if let Some(slot) = existing.windows.iter_mut().find(|w| w.label == win.label) {
                        *slot = win;
                    } else {
                        existing.windows.push(win);
                    }
                }

                let mut max_rank = quota_status_rank(&incoming.status);
                for win in &existing.windows {
                    if win.used_percent >= 100.0 {
                        max_rank = max_rank.max(2);
                    } else if win.used_percent >= 80.0 {
                        max_rank = max_rank.max(1);
                    }
                }
                existing.status = match max_rank {
                    2 => "rejected".to_string(),
                    1 => "allowed_warning".to_string(),
                    _ => "allowed".to_string(),
                };
                existing.observed_at = incoming.observed_at;
            }
            None => {
                map.insert(incoming.provider_id.clone(), incoming);
            }
        }
    }

    /// Fetch the latest tracked quota for a single provider, if any.
    pub fn get(&self, provider_id: &str) -> Option<ProviderQuota> {
        self.inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .get(provider_id)
            .cloned()
    }

    /// Return all tracked provider quotas sorted by `provider_id`.
    pub fn list(&self) -> Vec<ProviderQuota> {
        let mut out: Vec<ProviderQuota> = self
            .inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .values()
            .cloned()
            .collect();
        out.sort_by(|a, b| a.provider_id.cmp(&b.provider_id));
        out
    }
}

fn normalize_unix_ms(raw: i64) -> i64 {
    if raw > 0 && raw < 10_000_000_000 {
        raw.saturating_mul(1_000)
    } else {
        raw
    }
}

fn read_timestamp_ms(obj: &JsonValue, keys: &[&str]) -> Option<i64> {
    keys.iter().find_map(|k| {
        let v = obj.get(*k)?;
        if let Some(n) = v.as_i64() {
            return Some(normalize_unix_ms(n));
        }
        if let Some(f) = v.as_f64()
            && f.is_finite()
            && f > 0.0
        {
            #[allow(clippy::cast_possible_truncation)]
            return Some(normalize_unix_ms(f as i64));
        }
        if let Some(s) = v.as_str()
            && let Ok(n) = s.trim().parse::<i64>()
        {
            return Some(normalize_unix_ms(n));
        }
        None
    })
}

fn read_f64_lossy(obj: &JsonValue, keys: &[&str]) -> Option<f64> {
    keys.iter().find_map(|k| {
        let v = obj.get(*k)?;
        v.as_f64()
            .or_else(|| v.as_str().and_then(|s| s.trim().parse::<f64>().ok()))
            .filter(|f| f.is_finite())
    })
}

fn format_window_label(window_mins: Option<u32>, fallback: &str) -> String {
    match window_mins {
        Some(300) => "5-hour".to_string(),
        Some(10_080) => "7-day".to_string(),
        Some(m) if m >= 1440 && m % 1440 == 0 => format!("{}-day", m / 1440),
        Some(m) if m >= 60 && m % 60 == 0 => format!("{}-hour", m / 60),
        Some(m) if m > 0 => format!("{m}-min"),
        _ => fallback.to_string(),
    }
}

/// Parse a Claude Code CLI stdout `rate_limit_event` JSON frame into a [`ProviderQuota`].
pub fn parse_claude_rate_limit_event(val: &JsonValue) -> Option<ProviderQuota> {
    if let Some(t) = val.get("type").and_then(JsonValue::as_str)
        && t != "rate_limit_event"
    {
        return None;
    }
    let info = val
        .get("rate_limit_info")
        .or_else(|| val.get("rateLimitInfo"))?;
    if !info.is_object() {
        return None;
    }

    let status = info
        .get("status")
        .and_then(JsonValue::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("allowed")
        .to_string();

    let rate_limit_type = info
        .get("rateLimitType")
        .or_else(|| info.get("rate_limit_type"))
        .and_then(JsonValue::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let (label, window_mins) = match rate_limit_type {
        Some("five_hour" | "5h") => ("5-hour".to_string(), Some(300)),
        Some("seven_day" | "7d") => ("7-day".to_string(), Some(10_080)),
        Some("seven_day_opus") => ("7-day Opus".to_string(), Some(10_080)),
        Some("seven_day_sonnet") => ("7-day Sonnet".to_string(), Some(10_080)),
        Some("overage") => ("Overage".to_string(), None),
        Some(other) => (other.replace('_', " "), None),
        None => ("Rate limit".to_string(), None),
    };

    let utilization = read_f64_lossy(info, &["utilization"]).map(|u| {
        let pct = if u > 1.0 { u } else { u * 100.0 };
        pct.clamp(0.0, 100.0)
    });
    let resets_at = read_timestamp_ms(info, &["resetsAt", "resets_at"]);

    let is_using_overage = info
        .get("isUsingOverage")
        .or_else(|| info.get("is_using_overage"))
        .and_then(JsonValue::as_bool)
        .unwrap_or(false);
    let overage_status = info
        .get("overageStatus")
        .or_else(|| info.get("overage_status"))
        .and_then(JsonValue::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let detail = match (is_using_overage, overage_status) {
        (true, Some(os)) => Some(format!("Using overage ({os})")),
        (true, None) => Some("Using overage".to_string()),
        (false, Some(os)) => Some(format!("Overage: {os}")),
        (false, None) => None,
    };

    let mut windows = Vec::new();
    if utilization.is_some() || resets_at.is_some() || rate_limit_type.is_some() {
        let used_percent = utilization.unwrap_or(if status == "rejected" { 100.0 } else { 0.0 });
        windows.push(QuotaWindow {
            label,
            used_percent,
            resets_at,
            window_mins,
        });
    }

    Some(ProviderQuota {
        provider_id: "claude_code".to_string(),
        display_name: "Claude Code".to_string(),
        status,
        plan_type: None,
        windows,
        balance_usd: None,
        limit_usd: None,
        usage_daily_usd: None,
        usage_weekly_usd: None,
        detail,
        observed_at: blirp_core::now_ms(),
    })
}

fn parse_codex_window(obj: &JsonValue, fallback_label: &str) -> Option<QuotaWindow> {
    if !obj.is_object() {
        return None;
    }
    let used_percent = read_f64_lossy(obj, &["usedPercent", "used_percent"])?.clamp(0.0, 100.0);
    let window_mins = obj
        .get("windowDurationMins")
        .or_else(|| obj.get("window_duration_mins"))
        .and_then(JsonValue::as_u64)
        .and_then(|v| u32::try_from(v).ok());
    let resets_at = read_timestamp_ms(obj, &["resetsAt", "resets_at"]);
    let label = format_window_label(window_mins, fallback_label);
    Some(QuotaWindow {
        label,
        used_percent,
        resets_at,
        window_mins,
    })
}

/// Parse a Codex `account/rateLimits/updated` notification or `account/rateLimits/read`
/// RPC result payload into a [`ProviderQuota`].
pub fn parse_codex_rate_limits_payload(val: &JsonValue) -> Option<ProviderQuota> {
    let root = val
        .get("rateLimits")
        .or_else(|| val.get("params").and_then(|p| p.get("rateLimits")))
        .or_else(|| val.get("result").and_then(|r| r.get("rateLimits")))
        .or_else(|| val.get("params"))
        .or_else(|| val.get("result"))
        .unwrap_or(val);
    if !root.is_object() {
        return None;
    }

    let mut windows = Vec::new();
    if let Some(primary) = root.get("primary")
        && let Some(w) = parse_codex_window(primary, "Primary")
    {
        windows.push(w);
    }
    if let Some(secondary) = root.get("secondary")
        && let Some(w) = parse_codex_window(secondary, "Secondary")
    {
        windows.push(w);
    }

    let plan_type = root
        .get("planType")
        .or_else(|| root.get("plan_type"))
        .and_then(JsonValue::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    let credits = root.get("credits");
    let balance_usd = credits.and_then(|c| read_f64_lossy(c, &["balance"]));
    let unlimited = credits
        .and_then(|c| c.get("unlimited"))
        .and_then(JsonValue::as_bool)
        .unwrap_or(false);
    let has_credits = credits
        .and_then(|c| c.get("hasCredits").or_else(|| c.get("has_credits")))
        .and_then(JsonValue::as_bool)
        .unwrap_or(false);

    let detail = if unlimited {
        Some("Unlimited credits".to_string())
    } else if has_credits && balance_usd.is_none() {
        Some("Credits available".to_string())
    } else {
        None
    };

    if windows.is_empty() && plan_type.is_none() && balance_usd.is_none() && detail.is_none() {
        return None;
    }

    let max_used = windows
        .iter()
        .map(|w| w.used_percent)
        .fold(0.0_f64, f64::max);
    let status = if max_used >= 100.0 {
        "rejected"
    } else if max_used >= 80.0 {
        "allowed_warning"
    } else {
        "allowed"
    }
    .to_string();

    Some(ProviderQuota {
        provider_id: "codex".to_string(),
        display_name: "Codex".to_string(),
        status,
        plan_type,
        windows,
        balance_usd,
        limit_usd: None,
        usage_daily_usd: None,
        usage_weekly_usd: None,
        detail,
        observed_at: blirp_core::now_ms(),
    })
}

/// Probe Codex CLI rate limits on demand via a short-lived `codex app-server`
/// (`initialize` + `account/rateLimits/read`) with a 3-second total timeout.
/// Never blocks indefinitely or fails loudly.
pub async fn probe_codex_rate_limits(config: &Config) -> Option<ProviderQuota> {
    if std::env::var_os("BLIRP_LOOPBACK_ONLY").is_some_and(|v| v == "1") {
        return None;
    }
    let provider_cfg = config.providers.get("codex");
    if provider_cfg.is_some_and(|p| !p.enabled) {
        return None;
    }
    let binary = provider_cfg
        .and_then(|p| p.command.as_deref())
        .filter(|c| !c.trim().is_empty())
        .unwrap_or("codex");
    resolve_runtime_binary(binary)?;

    let cwd = std::env::temp_dir();
    let args = codex_probe_args(provider_cfg);

    let mut child = spawn_runtime_stdio(binary, &args, &cwd, &[]).ok()?;
    let mut stdin = child.child.stdin.take()?;
    let stdout = child.child.stdout.take()?;
    let stderr = child.child.stderr.take()?;
    let stderr_task = spawn_stderr_drain(stderr, "codex_quota_probe");
    let mut lines = BufReader::new(stdout).lines();

    let probe_fut = async {
        let init_req = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "clientInfo": {
                    "name": "blirp",
                    "version": env!("CARGO_PKG_VERSION"),
                },
                "capabilities": {},
            }
        });
        write_json_line(&mut stdin, &init_req).await.ok()?;

        // Wait for initialize response (id == 1)
        let mut init_ok = false;
        while let Ok(Some(line)) = lines.next_line().await {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let Ok(msg) = serde_json::from_str::<JsonValue>(trimmed) else {
                continue;
            };
            if msg.get("id").and_then(JsonValue::as_u64) == Some(1) {
                if msg.get("error").is_some_and(|e| !e.is_null()) {
                    return None;
                }
                init_ok = true;
                break;
            }
        }
        if !init_ok {
            return None;
        }

        let initialized_notif = json!({
            "jsonrpc": "2.0",
            "method": "initialized",
            "params": {},
        });
        write_json_line(&mut stdin, &initialized_notif).await.ok()?;

        let read_req = json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "account/rateLimits/read",
            "params": {},
        });
        write_json_line(&mut stdin, &read_req).await.ok()?;

        while let Ok(Some(line)) = lines.next_line().await {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let Ok(msg) = serde_json::from_str::<JsonValue>(trimmed) else {
                continue;
            };
            if msg.get("id").and_then(JsonValue::as_u64) == Some(2) {
                if msg.get("error").is_some_and(|e| !e.is_null()) {
                    return None;
                }
                let result = msg.get("result").unwrap_or(&JsonValue::Null);
                return parse_codex_rate_limits_payload(result);
            }
            if msg.get("method").and_then(JsonValue::as_str) == Some("account/rateLimits/updated")
                && let Some(params) = msg.get("params")
                && let Some(parsed) = parse_codex_rate_limits_payload(params)
            {
                return Some(parsed);
            }
        }
        None
    };

    let result = tokio::time::timeout(CODEX_PROBE_TIMEOUT, probe_fut)
        .await
        .ok()
        .flatten();

    drop(stdin);
    child.kill_tree().await;
    stderr_task.abort();
    result
}

fn codex_probe_args(provider_cfg: Option<&blirp_core::config::ProviderConfig>) -> Vec<String> {
    let mut args = vec![
        "app-server".to_string(),
        "-c".to_string(),
        "project_doc_max_bytes=0".to_string(),
        "-c".to_string(),
        "mcp_servers={}".to_string(),
    ];
    if let Some(cfg) = provider_cfg {
        args.extend(cfg.args.iter().cloned());
    }
    args
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_claude_rate_limit_event_handles_fractional_and_percent_values() {
        let frame = json!({
            "type": "rate_limit_event",
            "rate_limit_info": {
                "status": "allowed_warning",
                "rateLimitType": "five_hour",
                "utilization": 0.84,
                "resetsAt": 1_750_000_000_i64,
                "isUsingOverage": true,
                "overageStatus": "active"
            }
        });

        let quota = parse_claude_rate_limit_event(&frame).expect("parsed quota");
        assert_eq!(quota.provider_id, "claude_code");
        assert_eq!(quota.status, "allowed_warning");
        assert_eq!(quota.windows.len(), 1);
        assert_eq!(quota.windows[0].label, "5-hour");
        assert!((quota.windows[0].used_percent - 84.0).abs() < 1e-6);
        assert_eq!(quota.windows[0].resets_at, Some(1_750_000_000_000));
        assert_eq!(quota.windows[0].window_mins, Some(300));
        assert_eq!(quota.detail.as_deref(), Some("Using overage (active)"));

        // Utilization already expressed as > 1 percent and resetsAt already in ms.
        let frame_pct = json!({
            "type": "rate_limit_event",
            "rate_limit_info": {
                "status": "allowed",
                "rateLimitType": "seven_day",
                "utilization": 42.5,
                "resetsAt": 1_750_500_000_000_i64
            }
        });
        let quota2 = parse_claude_rate_limit_event(&frame_pct).expect("parsed percent quota");
        assert_eq!(quota2.windows[0].label, "7-day");
        assert!((quota2.windows[0].used_percent - 42.5).abs() < 1e-6);
        assert_eq!(quota2.windows[0].resets_at, Some(1_750_500_000_000));
        assert_eq!(quota2.windows[0].window_mins, Some(10_080));

        // Tracker merges distinct windows by label for the same provider.
        let tracker = QuotaTracker::new();
        tracker.record(quota);
        tracker.record(quota2);
        let merged = tracker.get("claude_code").expect("tracked");
        assert_eq!(merged.windows.len(), 2);
        assert_eq!(merged.windows[0].label, "5-hour");
        assert_eq!(merged.windows[1].label, "7-day");
    }

    #[test]
    fn parse_codex_rate_limits_payload_parses_windows_plan_and_credits() {
        let payload = json!({
            "rateLimits": {
                "planType": "plus",
                "primary": {
                    "usedPercent": 28.5,
                    "windowDurationMins": 300,
                    "resetsAt": 1_750_001_000_i64
                },
                "secondary": {
                    "usedPercent": 61.0,
                    "windowDurationMins": 10080,
                    "resetsAt": 1_750_600_000_i64
                },
                "credits": {
                    "balance": "12.50",
                    "hasCredits": true,
                    "unlimited": false
                }
            }
        });

        let quota = parse_codex_rate_limits_payload(&payload).expect("parsed codex quota");
        assert_eq!(quota.provider_id, "codex");
        assert_eq!(quota.status, "allowed");
        assert_eq!(quota.plan_type.as_deref(), Some("plus"));
        assert_eq!(quota.balance_usd, Some(12.5));
        assert_eq!(quota.windows.len(), 2);
        assert_eq!(quota.windows[0].label, "5-hour");
        assert!((quota.windows[0].used_percent - 28.5).abs() < 1e-6);
        assert_eq!(quota.windows[0].resets_at, Some(1_750_001_000_000));
        assert_eq!(quota.windows[1].label, "7-day");
        assert!((quota.windows[1].used_percent - 61.0).abs() < 1e-6);
        assert_eq!(quota.windows[1].window_mins, Some(10_080));

        // Direct params envelope with warning threshold.
        let notif = json!({
            "params": {
                "rateLimits": {
                    "primary": {
                        "usedPercent": 90.0,
                        "windowDurationMins": 300
                    },
                    "credits": {
                        "unlimited": true
                    }
                }
            }
        });
        let quota2 = parse_codex_rate_limits_payload(&notif).expect("parsed notif quota");
        assert_eq!(quota2.status, "allowed_warning");
        assert_eq!(quota2.detail.as_deref(), Some("Unlimited credits"));
    }

    #[test]
    fn quota_tracker_preserves_claude_highest_severity_and_replaces_full_snapshots() {
        let tracker = QuotaTracker::new();

        // 1. Claude five_hour rejected (100%) with overage detail.
        let rejected_5h = ProviderQuota {
            provider_id: "claude_code".into(),
            display_name: "Claude Code".into(),
            status: "rejected".into(),
            plan_type: None,
            windows: vec![QuotaWindow {
                label: "5-hour".into(),
                used_percent: 100.0,
                resets_at: Some(1_750_000_000_000),
                window_mins: Some(300),
            }],
            balance_usd: None,
            limit_usd: None,
            usage_daily_usd: None,
            usage_weekly_usd: None,
            detail: Some("Using overage".into()),
            observed_at: 1000,
        };
        tracker.record(rejected_5h);

        // 2. Followed by seven_day allowed (25%) with no detail: overall status MUST stay "rejected"
        //    while stale `detail` is cleared.
        let allowed_7d = ProviderQuota {
            provider_id: "claude_code".into(),
            display_name: "Claude Code".into(),
            status: "allowed".into(),
            plan_type: None,
            windows: vec![QuotaWindow {
                label: "7-day".into(),
                used_percent: 25.0,
                resets_at: Some(1_750_500_000_000),
                window_mins: Some(10_080),
            }],
            balance_usd: None,
            limit_usd: None,
            usage_daily_usd: None,
            usage_weekly_usd: None,
            detail: None,
            observed_at: 1001,
        };
        tracker.record(allowed_7d);

        let merged = tracker.get("claude_code").expect("claude tracked");
        assert_eq!(merged.status, "rejected");
        assert_eq!(merged.windows.len(), 2);
        assert!(merged.detail.is_none());

        // 3. When 5-hour resets to 10% allowed, overall status recovers to "allowed".
        let recovered_5h = ProviderQuota {
            provider_id: "claude_code".into(),
            display_name: "Claude Code".into(),
            status: "allowed".into(),
            plan_type: None,
            windows: vec![QuotaWindow {
                label: "5-hour".into(),
                used_percent: 10.0,
                resets_at: Some(1_750_018_000_000),
                window_mins: Some(300),
            }],
            balance_usd: None,
            limit_usd: None,
            usage_daily_usd: None,
            usage_weekly_usd: None,
            detail: None,
            observed_at: 1002,
        };
        tracker.record(recovered_5h);
        let recovered = tracker.get("claude_code").expect("claude tracked");
        assert_eq!(recovered.status, "allowed");

        // 4. Full-snapshot providers (e.g. codex) replace cleanly so stale detail/balance/windows never linger.
        tracker.record(ProviderQuota {
            provider_id: "codex".into(),
            display_name: "Codex".into(),
            status: "allowed_warning".into(),
            plan_type: Some("pro".into()),
            windows: vec![
                QuotaWindow {
                    label: "5-hour".into(),
                    used_percent: 85.0,
                    resets_at: None,
                    window_mins: Some(300),
                },
                QuotaWindow {
                    label: "7-day".into(),
                    used_percent: 50.0,
                    resets_at: None,
                    window_mins: Some(10_080),
                },
            ],
            balance_usd: Some(25.0),
            limit_usd: None,
            usage_daily_usd: None,
            usage_weekly_usd: None,
            detail: Some("Credits available".into()),
            observed_at: 2000,
        });
        tracker.record(ProviderQuota {
            provider_id: "codex".into(),
            display_name: "Codex".into(),
            status: "allowed".into(),
            plan_type: Some("plus".into()),
            windows: vec![QuotaWindow {
                label: "5-hour".into(),
                used_percent: 12.0,
                resets_at: None,
                window_mins: Some(300),
            }],
            balance_usd: None,
            limit_usd: None,
            usage_daily_usd: None,
            usage_weekly_usd: None,
            detail: None,
            observed_at: 2001,
        });
        let codex = tracker.get("codex").expect("codex tracked");
        assert_eq!(codex.status, "allowed");
        assert_eq!(codex.plan_type.as_deref(), Some("plus"));
        assert_eq!(codex.windows.len(), 1);
        assert!(codex.balance_usd.is_none());
        assert!(codex.detail.is_none());
    }

    #[test]
    fn codex_probe_args_disable_project_docs_and_mcp_servers() {
        let args = codex_probe_args(None);
        assert_eq!(
            args,
            vec![
                "app-server",
                "-c",
                "project_doc_max_bytes=0",
                "-c",
                "mcp_servers={}",
            ]
        );
    }
}
