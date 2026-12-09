//! Provider quota & rate-limit tracking across Claude Code CLI, Codex app-server,
//! and OpenRouter.
//!
//! Claude Code quota information is captured from CLI stdout `rate_limit_event`
//! JSON frames and transparent loopback API response headers (never by reading
//! credential files or inspecting auth headers).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError, RwLock};
use std::time::Duration;

use axum::body::{Body, HttpBody as _};
use axum::extract::{Request, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use blirp_core::config::Config;
use blirp_core::model::{ProviderQuota, QuotaWindow};
use futures_util::StreamExt;
use serde_json::{Value as JsonValue, json};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio_util::sync::CancellationToken;

use crate::runtimes::{
    STRIP_ENV_VARS, resolve_runtime_binary, spawn_runtime_stdio, spawn_stderr_drain,
    wrap_for_platform, write_json_line,
};

const CODEX_PROBE_TIMEOUT: Duration = Duration::from_secs(8);
const AGY_PROBE_TIMEOUT: Duration = Duration::from_secs(6);
const CLAUDE_AUTH_STATUS_TIMEOUT: Duration = Duration::from_secs(4);
const CLAUDE_PROBE_TIMEOUT: Duration = Duration::from_secs(12);

/// In-memory tracker of the latest observed [`ProviderQuota`] per provider,
/// optionally backed by an atomic JSON file cache on disk.
#[derive(Debug, Clone, Default)]
pub struct QuotaTracker {
    inner: Arc<RwLock<HashMap<String, ProviderQuota>>>,
    cache_path: Option<Arc<PathBuf>>,
    persist_lock: Arc<Mutex<()>>,
}

fn persist_quotas(path: &Path, quotas: &[ProviderQuota]) {
    let Ok(bytes) = serde_json::to_vec(quotas) else {
        return;
    };
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
        && let Err(e) = std::fs::create_dir_all(parent)
    {
        tracing::debug!(path = %parent.display(), error = %e, "failed to create quota cache dir");
        return;
    }
    let suffix = match blirp_core::random_hex::<8>() {
        Ok(s) => s,
        Err(e) => {
            tracing::debug!(path = %path.display(), error = %e, "failed to generate quota cache temp suffix");
            return;
        }
    };
    let tmp = path.with_extension(format!("{suffix}.tmp"));
    let write_res = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&tmp)
        .and_then(|mut f| std::io::Write::write_all(&mut f, &bytes))
        .and_then(|()| std::fs::rename(&tmp, path));
    if let Err(e) = write_res {
        let _ = std::fs::remove_file(&tmp);
        tracing::debug!(path = %path.display(), error = %e, "failed to atomically write quota cache");
    }
}

fn quota_status_rank(status: &str) -> u8 {
    match status.trim().to_ascii_lowercase().as_str() {
        "rejected" | "limited" => 2,
        "allowed_warning" | "warning" => 1,
        _ => 0,
    }
}

fn sanitize_loaded_quota(mut entry: ProviderQuota) -> Option<ProviderQuota> {
    if entry.provider_id == "claude_code" && entry.status.eq_ignore_ascii_case("allowed") {
        let has_legacy_overage_detail = entry.detail.as_deref().is_some_and(|d| {
            let lower = d.trim().to_ascii_lowercase();
            lower == "overage: rejected" || lower == "overage: disabled"
        });
        if has_legacy_overage_detail {
            entry.detail = None;
            // Older builds fabricated a 0% window whenever `utilization` was omitted
            // alongside `overageStatus: "rejected"`. Drop that poisoned cache entry
            // so a fresh probe populates real utilization instead of showing 0%.
            if entry.windows.iter().all(|w| w.used_percent <= 0.0) {
                return None;
            }
        }
    }
    Some(entry)
}

impl QuotaTracker {
    pub fn new() -> Self {
        Self::default()
    }

    /// Create a tracker backed by a JSON file on disk, loading any previously
    /// persisted `Vec<ProviderQuota>` snapshots if the file exists and is valid.
    pub fn with_cache_path(path: PathBuf) -> Self {
        let mut map = HashMap::new();
        if let Ok(bytes) = std::fs::read(&path) {
            match serde_json::from_slice::<Vec<ProviderQuota>>(&bytes) {
                Ok(entries) => {
                    for entry in entries.into_iter().filter_map(sanitize_loaded_quota) {
                        map.insert(entry.provider_id.clone(), entry);
                    }
                }
                Err(e) => {
                    tracing::debug!(path = %path.display(), error = %e, "ignoring corrupt quota cache");
                }
            }
        }
        Self {
            inner: Arc::new(RwLock::new(map)),
            cache_path: Some(Arc::new(path)),
            persist_lock: Arc::new(Mutex::new(())),
        }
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
        {
            let mut map = self.inner.write().unwrap_or_else(PoisonError::into_inner);
            if incoming.provider_id != "claude_code" {
                if let Some(existing) = map.get(&incoming.provider_id)
                    && incoming.observed_at < existing.observed_at
                {
                    return;
                }
                map.insert(incoming.provider_id.clone(), incoming);
            } else {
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
                            if let Some(slot) =
                                existing.windows.iter_mut().find(|w| w.label == win.label)
                            {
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
        }

        if let Some(path) = self.cache_path.as_deref() {
            let _guard = self
                .persist_lock
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let snapshot = {
                let map = self.inner.read().unwrap_or_else(PoisonError::into_inner);
                let mut out: Vec<ProviderQuota> = map.values().cloned().collect();
                out.sort_by(|a, b| a.provider_id.cmp(&b.provider_id));
                out
            };
            persist_quotas(path, &snapshot);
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
        if let Some(s) = v.as_str() {
            if let Ok(n) = s.trim().parse::<i64>() {
                return (n > 0).then(|| normalize_unix_ms(n));
            }
            if let Some(ms) = parse_rfc3339_ms(s) {
                return Some(ms);
            }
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

fn parse_rfc3339_ms(raw: &str) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(raw.trim())
        .ok()
        .map(|dt| dt.timestamp_millis())
        .filter(|&ms| ms > 0)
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

fn claude_window_meta(key: &str) -> (String, Option<u32>) {
    match key {
        "five_hour" | "fiveHour" | "5h" => ("5-hour".to_string(), Some(300)),
        "seven_day" | "sevenDay" | "7d" => ("7-day".to_string(), Some(10_080)),
        "seven_day_opus" | "sevenDayOpus" | "7d_opus" => ("7-day Opus".to_string(), Some(10_080)),
        "seven_day_sonnet" | "sevenDaySonnet" | "7d_sonnet" => {
            ("7-day Sonnet".to_string(), Some(10_080))
        }
        "overage" => ("Overage".to_string(), None),
        other => (other.replace('_', " "), None),
    }
}

fn read_utilization_percent(obj: &JsonValue) -> Option<f64> {
    if let Some(pct) = read_f64_lossy(obj, &["used_percentage", "usedPercentage", "usedPercent"]) {
        return Some(pct.clamp(0.0, 100.0));
    }
    read_f64_lossy(obj, &["utilization"]).map(|u| {
        let pct = if u > 1.0 { u } else { u * 100.0 };
        pct.clamp(0.0, 100.0)
    })
}

fn parse_claude_window_map(map: &serde_json::Map<String, JsonValue>) -> Vec<QuotaWindow> {
    let mut out = Vec::new();
    for (k, v) in map {
        if !v.is_object() {
            continue;
        }
        let Some(used_percent) = read_utilization_percent(v) else {
            continue;
        };
        let resets_at = read_timestamp_ms(v, &["resetsAt", "resets_at"]);
        let (label, window_mins) = claude_window_meta(k);
        out.push(QuotaWindow {
            label,
            used_percent,
            resets_at,
            window_mins,
        });
    }
    out.sort_by_key(|w| w.window_mins.unwrap_or(u32::MAX));
    out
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
        Some(k) => claude_window_meta(k),
        None => ("Rate limit".to_string(), None),
    };

    let utilization = read_utilization_percent(info);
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

    let mut windows = Vec::new();
    // Parse nested multi-window utilization maps (`unifiedWindows` / `rate_limits` / `windows`)
    // emitted by newer Claude Code CLI builds.
    for map_key in [
        "unifiedWindows",
        "unified_windows",
        "rate_limits",
        "rateLimits",
        "windows",
    ] {
        if let Some(obj) = info.get(map_key).and_then(JsonValue::as_object) {
            for win in parse_claude_window_map(obj) {
                if let Some(slot) = windows
                    .iter_mut()
                    .find(|w: &&mut QuotaWindow| w.label == win.label)
                {
                    *slot = win;
                } else {
                    windows.push(win);
                }
            }
        }
    }
    // Also check direct five_hour / seven_day sub-objects on rate_limit_info.
    for direct_key in [
        "five_hour",
        "fiveHour",
        "seven_day",
        "sevenDay",
        "seven_day_opus",
        "seven_day_sonnet",
    ] {
        if let Some(sub) = info.get(direct_key)
            && sub.is_object()
            && let Some(used_percent) = read_utilization_percent(sub)
        {
            let (lbl, wm) = claude_window_meta(direct_key);
            let win = QuotaWindow {
                label: lbl,
                used_percent,
                resets_at: read_timestamp_ms(sub, &["resetsAt", "resets_at"]),
                window_mins: wm,
            };
            if let Some(slot) = windows.iter_mut().find(|w| w.label == win.label) {
                *slot = win;
            } else {
                windows.push(win);
            }
        }
    }

    // Only emit a top-level window when real utilization is present (or the request
    // was rejected at 100%). When status is "allowed" and Claude omits `utilization`,
    // never fabricate a fake 0% window.
    if utilization.is_some() || status == "rejected" {
        let used_percent = utilization.unwrap_or(100.0);
        let win = QuotaWindow {
            label,
            used_percent,
            resets_at,
            window_mins,
        };
        if let Some(slot) = windows.iter_mut().find(|w| w.label == win.label) {
            *slot = win;
        } else {
            windows.push(win);
        }
    }
    windows.sort_by_key(|w| w.window_mins.unwrap_or(u32::MAX));

    let detail = match (is_using_overage, overage_status) {
        (true, Some(os)) => Some(format!("Using overage ({os})")),
        (true, None) => Some("Using overage".to_string()),
        (false, Some(os))
            if status == "allowed"
                && matches!(os.to_ascii_lowercase().as_str(), "rejected" | "disabled") =>
        {
            None
        }
        (false, Some(os)) => Some(format!("Overage: {os}")),
        (false, None) => None,
    };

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

/// Parse Claude Code's `statusLine` JSON payload (`rate_limits.five_hour`,
/// `rate_limits.seven_day`) into a [`ProviderQuota`].
pub fn parse_claude_statusline_json(text: &str) -> Option<ProviderQuota> {
    let val: JsonValue = serde_json::from_str(text.trim()).ok()?;
    let rl = val
        .get("rate_limits")
        .or_else(|| val.get("rateLimits"))
        .and_then(JsonValue::as_object)?;
    let windows = parse_claude_window_map(rl);
    if windows.is_empty() {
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
        provider_id: "claude_code".to_string(),
        display_name: "Claude Code".to_string(),
        status,
        plan_type: None,
        windows,
        balance_usd: None,
        limit_usd: None,
        usage_daily_usd: None,
        usage_weekly_usd: None,
        detail: None,
        observed_at: blirp_core::now_ms(),
    })
}

fn header_str<'a>(headers: &'a reqwest::header::HeaderMap, name: &str) -> Option<&'a str> {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn parse_header_utilization(raw: &str) -> Option<f64> {
    let u = raw.trim().parse::<f64>().ok().filter(|f| f.is_finite())?;
    let pct = if u > 1.0 { u } else { u * 100.0 };
    Some(pct.clamp(0.0, 100.0))
}

fn parse_header_reset_ms(raw: &str) -> Option<i64> {
    let trimmed = raw.trim();
    if let Ok(n) = trimmed.parse::<i64>() {
        return (n > 0).then(|| normalize_unix_ms(n));
    }
    if let Ok(f) = trimmed.parse::<f64>()
        && f.is_finite()
        && f > 0.0
    {
        #[allow(clippy::cast_possible_truncation)]
        return Some(normalize_unix_ms(f as i64));
    }
    parse_rfc3339_ms(trimmed)
}

/// Parse Anthropic API response rate-limit headers (both unified Claude
/// subscription headers and standard API-key token/request rate-limit headers)
/// into a [`ProviderQuota`].
pub fn parse_anthropic_ratelimit_headers(
    headers: &reqwest::header::HeaderMap,
) -> Option<ProviderQuota> {
    let unified_status = header_str(headers, "anthropic-ratelimit-unified-status");
    let overage_status = header_str(headers, "anthropic-ratelimit-unified-overage-status");

    let mut windows = Vec::new();
    let mut max_rank = unified_status.map_or(0, quota_status_rank);

    let keyed_specs = [
        (
            "anthropic-ratelimit-unified-5h-utilization",
            "anthropic-ratelimit-unified-5h-reset",
            "anthropic-ratelimit-unified-5h-status",
            "5-hour",
            Some(300_u32),
        ),
        (
            "anthropic-ratelimit-unified-7d-utilization",
            "anthropic-ratelimit-unified-7d-reset",
            "anthropic-ratelimit-unified-7d-status",
            "7-day",
            Some(10_080_u32),
        ),
        (
            "anthropic-ratelimit-unified-7d_sonnet-utilization",
            "anthropic-ratelimit-unified-7d_sonnet-reset",
            "anthropic-ratelimit-unified-7d_sonnet-status",
            "7-day Sonnet",
            Some(10_080_u32),
        ),
        (
            "anthropic-ratelimit-unified-7d_opus-utilization",
            "anthropic-ratelimit-unified-7d_opus-reset",
            "anthropic-ratelimit-unified-7d_opus-status",
            "7-day Opus",
            Some(10_080_u32),
        ),
    ];

    for (util_hdr, reset_hdr, status_hdr, label, window_mins) in keyed_specs {
        let win_status = header_str(headers, status_hdr);
        if let Some(st) = win_status {
            max_rank = max_rank.max(quota_status_rank(st));
        }
        let util = header_str(headers, util_hdr).and_then(parse_header_utilization);
        let used_percent = util.or_else(|| {
            win_status
                .filter(|s| s.eq_ignore_ascii_case("rejected"))
                .map(|_| 100.0)
        });
        if let Some(used_percent) = used_percent {
            let resets_at = header_str(headers, reset_hdr).and_then(parse_header_reset_ms);
            windows.push(QuotaWindow {
                label: label.to_string(),
                used_percent,
                resets_at,
                window_mins,
            });
        }
    }

    if windows.is_empty()
        && let Some(used_percent) = header_str(headers, "anthropic-ratelimit-unified-utilization")
            .and_then(parse_header_utilization)
    {
        let (label, window_mins) =
            header_str(headers, "anthropic-ratelimit-unified-representative-claim")
                .map_or_else(|| ("Rate limit".to_string(), None), claude_window_meta);
        let resets_at = header_str(headers, "anthropic-ratelimit-unified-reset")
            .and_then(parse_header_reset_ms);
        windows.push(QuotaWindow {
            label,
            used_percent,
            resets_at,
            window_mins,
        });
    }

    if windows.is_empty() {
        for (limit_hdr, rem_hdr, reset_hdr, label) in [
            (
                "anthropic-ratelimit-tokens-limit",
                "anthropic-ratelimit-tokens-remaining",
                "anthropic-ratelimit-tokens-reset",
                "Tokens (1-min)",
            ),
            (
                "anthropic-ratelimit-requests-limit",
                "anthropic-ratelimit-requests-remaining",
                "anthropic-ratelimit-requests-reset",
                "Requests (1-min)",
            ),
        ] {
            if let (Some(limit), Some(remaining)) = (
                header_str(headers, limit_hdr)
                    .and_then(|s| s.parse::<f64>().ok())
                    .filter(|f| f.is_finite() && *f > 0.0),
                header_str(headers, rem_hdr)
                    .and_then(|s| s.parse::<f64>().ok())
                    .filter(|f| f.is_finite()),
            ) {
                let used_percent = ((limit - remaining) / limit * 100.0).clamp(0.0, 100.0);
                let resets_at = header_str(headers, reset_hdr).and_then(parse_header_reset_ms);
                windows.push(QuotaWindow {
                    label: label.to_string(),
                    used_percent,
                    resets_at,
                    window_mins: Some(1),
                });
            }
        }
    }

    if windows.is_empty() && unified_status.is_none() {
        return None;
    }

    windows.sort_by_key(|w| w.window_mins.unwrap_or(u32::MAX));

    for win in &windows {
        if win.used_percent >= 100.0 {
            max_rank = max_rank.max(2);
        } else if win.used_percent >= 80.0 {
            max_rank = max_rank.max(1);
        }
    }
    let status = match max_rank {
        2 => "rejected",
        1 => "allowed_warning",
        _ => "allowed",
    }
    .to_string();

    let detail = overage_status.and_then(|os| {
        let lower = os.to_ascii_lowercase();
        if lower == "rejected" && status == "allowed" {
            None
        } else if matches!(lower.as_str(), "active" | "using")
            || (status == "rejected" && matches!(lower.as_str(), "allowed" | "allowed_warning"))
        {
            Some(format!("Using overage ({os})"))
        } else {
            Some(format!("Overage: {os}"))
        }
    });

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

/// Parse Claude's `/api/oauth/usage` JSON response payload into a [`ProviderQuota`].
pub fn parse_claude_oauth_usage_json(body: &[u8]) -> Option<ProviderQuota> {
    let val: JsonValue = serde_json::from_slice(body).ok()?;
    let obj = val.as_object()?;

    let mut windows = Vec::new();
    for key in [
        "five_hour",
        "fiveHour",
        "seven_day",
        "sevenDay",
        "seven_day_sonnet",
        "sevenDaySonnet",
        "seven_day_opus",
        "sevenDayOpus",
    ] {
        let Some(sub) = obj.get(key) else {
            continue;
        };
        if !sub.is_object() {
            continue;
        }
        let Some(used_percent) = read_utilization_percent(sub) else {
            continue;
        };
        let resets_at = read_timestamp_ms(sub, &["resets_at", "resetsAt"]);
        let (label, window_mins) = claude_window_meta(key);
        if let Some(slot) = windows
            .iter_mut()
            .find(|w: &&mut QuotaWindow| w.label == label)
        {
            *slot = QuotaWindow {
                label,
                used_percent,
                resets_at,
                window_mins,
            };
        } else {
            windows.push(QuotaWindow {
                label,
                used_percent,
                resets_at,
                window_mins,
            });
        }
    }

    if windows.is_empty() {
        return None;
    }
    windows.sort_by_key(|w| w.window_mins.unwrap_or(u32::MAX));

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
        provider_id: "claude_code".to_string(),
        display_name: "Claude Code".to_string(),
        status,
        plan_type: None,
        windows,
        balance_usd: None,
        limit_usd: None,
        usage_daily_usd: None,
        usage_weekly_usd: None,
        detail: None,
        observed_at: blirp_core::now_ms(),
    })
}

const MAX_OAUTH_USAGE_BUFFER_BYTES: usize = 128 * 1024;

struct ClaudeQuotaProxyState {
    http: reqwest::Client,
    upstream_base_url: String,
    on_quota: Arc<dyn Fn(ProviderQuota) + Send + Sync>,
}

/// Transparent loopback HTTP reverse proxy for Claude Code (`ANTHROPIC_BASE_URL`).
///
/// Forwards requests and SSE streams unchanged to upstream without reading,
/// storing, or logging any credentials or authorization headers, while passively
/// observing `anthropic-ratelimit-*` response headers and `/api/oauth/usage`
/// payloads to update real-time Claude usage limits.
pub struct ClaudeQuotaProxy {
    base_url: String,
    shutdown: CancellationToken,
}

impl std::fmt::Debug for ClaudeQuotaProxy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ClaudeQuotaProxy")
            .field("base_url", &self.base_url)
            .finish()
    }
}

impl ClaudeQuotaProxy {
    /// Start a loopback HTTP reverse proxy forwarding to `upstream_base_url`.
    pub async fn start(
        http: reqwest::Client,
        upstream_base_url: String,
        on_quota: Arc<dyn Fn(ProviderQuota) + Send + Sync>,
    ) -> Result<Self, String> {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .map_err(|e| format!("failed to bind claude quota proxy: {e}"))?;
        let addr = listener
            .local_addr()
            .map_err(|e| format!("failed to read claude quota proxy addr: {e}"))?;
        let base_url = format!("http://{addr}");
        let shutdown = CancellationToken::new();

        let state = Arc::new(ClaudeQuotaProxyState {
            http,
            upstream_base_url,
            on_quota,
        });
        let app = axum::Router::new()
            .fallback(axum::routing::any(handle_claude_quota_proxy))
            .with_state(state);

        let shutdown_task = shutdown.clone();
        tokio::spawn(async move {
            let server =
                axum::serve(listener, app).with_graceful_shutdown(shutdown_task.cancelled_owned());
            if let Err(e) = server.await {
                tracing::debug!(error = %e, "claude quota proxy stopped");
            }
        });

        Ok(Self { base_url, shutdown })
    }

    /// Loopback base URL (e.g. `http://127.0.0.1:54321`) suitable for `ANTHROPIC_BASE_URL`.
    pub fn base_url(&self) -> &str {
        &self.base_url
    }
}

impl Drop for ClaudeQuotaProxy {
    fn drop(&mut self) {
        self.shutdown.cancel();
    }
}

fn is_hop_by_hop_request_header(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "host"
            | "connection"
            | "transfer-encoding"
            | "keep-alive"
            | "proxy-connection"
            | "te"
            | "trailer"
            | "upgrade"
    )
}

fn is_hop_by_hop_response_header(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "transfer-encoding" | "connection" | "keep-alive"
    )
}

async fn handle_claude_quota_proxy(
    State(state): State<Arc<ClaudeQuotaProxyState>>,
    req: Request,
) -> Response {
    let method = req.method().clone();
    let path = req.uri().path().to_string();
    let is_oauth_usage = path.contains("/api/oauth/usage");
    let skip_body = matches!(
        method,
        axum::http::Method::GET
            | axum::http::Method::HEAD
            | axum::http::Method::DELETE
            | axum::http::Method::OPTIONS
    ) && req.body().size_hint().exact() == Some(0);
    let path_and_query = req
        .uri()
        .path_and_query()
        .map_or("/", axum::http::uri::PathAndQuery::as_str);
    let upstream_url = if path_and_query.starts_with('/') {
        format!(
            "{}{}",
            state.upstream_base_url.trim_end_matches('/'),
            path_and_query
        )
    } else {
        format!(
            "{}/{}",
            state.upstream_base_url.trim_end_matches('/'),
            path_and_query
        )
    };

    let mut req_builder = state.http.request(method, &upstream_url);
    for (name, value) in req.headers() {
        let name_str = name.as_str();
        if is_hop_by_hop_request_header(name_str) {
            continue;
        }
        if !skip_body && name_str.eq_ignore_ascii_case("content-length") {
            continue;
        }
        if is_oauth_usage && name_str.eq_ignore_ascii_case("accept-encoding") {
            continue;
        }
        req_builder = req_builder.header(name, value);
    }
    if is_oauth_usage {
        req_builder = req_builder.header(reqwest::header::ACCEPT_ENCODING, "identity");
    }

    if !skip_body {
        let body_stream = req.into_body().into_data_stream();
        req_builder = req_builder.body(reqwest::Body::wrap_stream(body_stream));
    }

    let resp = match req_builder.send().await {
        Ok(r) => r,
        Err(e) => {
            tracing::debug!(error = %e, "claude quota proxy upstream request failed");
            return (
                StatusCode::BAD_GATEWAY,
                "upstream Anthropic API request failed",
            )
                .into_response();
        }
    };

    let status = resp.status();
    let resp_headers = resp.headers().clone();

    if let Some(quota) = parse_anthropic_ratelimit_headers(&resp_headers) {
        (state.on_quota)(quota);
    }

    let mut builder = axum::http::Response::builder().status(status);
    for (name, value) in &resp_headers {
        if is_hop_by_hop_response_header(name.as_str()) {
            continue;
        }
        builder = builder.header(name, value);
    }

    let should_inspect_oauth_usage = is_oauth_usage
        && status.is_success()
        && resp
            .content_length()
            .is_none_or(|len| len <= MAX_OAUTH_USAGE_BUFFER_BYTES as u64);

    let response_body = if should_inspect_oauth_usage {
        let mut stream = resp.bytes_stream();
        let mut buf = Vec::new();
        let mut exceeded = false;
        while let Some(chunk_res) = stream.next().await {
            match chunk_res {
                Ok(chunk) => {
                    if buf.len().saturating_add(chunk.len()) > MAX_OAUTH_USAGE_BUFFER_BYTES {
                        buf.extend_from_slice(&chunk);
                        exceeded = true;
                        break;
                    }
                    buf.extend_from_slice(&chunk);
                }
                Err(e) => {
                    tracing::debug!(error = %e, "claude quota proxy read error on oauth usage");
                    return (
                        StatusCode::BAD_GATEWAY,
                        "upstream Anthropic API read failed",
                    )
                        .into_response();
                }
            }
        }
        if exceeded {
            let prefix =
                futures_util::stream::once(std::future::ready(Ok::<bytes::Bytes, reqwest::Error>(
                    bytes::Bytes::from(buf),
                )));
            Body::from_stream(prefix.chain(stream))
        } else {
            if let Some(quota) = parse_claude_oauth_usage_json(&buf) {
                (state.on_quota)(quota);
            }
            Body::from(buf)
        }
    } else {
        Body::from_stream(resp.bytes_stream())
    };

    builder
        .body(response_body)
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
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
/// (`initialize` + `account/rateLimits/read`) with an 8-second total timeout.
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

fn extract_agy_groups(val: &JsonValue) -> Option<&Vec<JsonValue>> {
    val.pointer("/command/data/groups")
        .or_else(|| val.pointer("/data/groups"))
        .or_else(|| val.get("groups"))
        .and_then(JsonValue::as_array)
}

/// Parse `agy usage --json` stdout into a [`ProviderQuota`].
pub fn parse_agy_usage_json(text: &str) -> Option<ProviderQuota> {
    let trimmed = text.trim();
    let val: JsonValue = serde_json::from_str::<JsonValue>(trimmed)
        .ok()
        .filter(|v| extract_agy_groups(v).is_some())
        .or_else(|| {
            text.match_indices('{').find_map(|(idx, _)| {
                serde_json::Deserializer::from_str(&text[idx..])
                    .into_iter::<JsonValue>()
                    .next()
                    .and_then(Result::ok)
                    .filter(|v| extract_agy_groups(v).is_some())
            })
        })?;

    let groups = extract_agy_groups(&val)?;

    let mut windows = Vec::new();
    for group in groups {
        let group_name = group
            .get("name")
            .and_then(JsonValue::as_str)
            .unwrap_or_default()
            .trim();
        let lower_group = group_name.to_ascii_lowercase();
        let short_group = if lower_group.contains("gemini") {
            "Gemini"
        } else if lower_group.contains("claude") || lower_group.contains("gpt") {
            "Claude/GPT"
        } else {
            group_name
        };

        let Some(buckets) = group.get("buckets").and_then(JsonValue::as_array) else {
            continue;
        };

        let mut group_windows = Vec::new();
        for bucket in buckets {
            let Some(remaining) =
                read_f64_lossy(bucket, &["remaining_fraction", "remainingFraction"])
            else {
                continue;
            };
            let used_percent = ((1.0 - remaining.clamp(0.0, 1.0)) * 100.0).clamp(0.0, 100.0);
            let window_raw = bucket
                .get("window")
                .and_then(JsonValue::as_str)
                .unwrap_or_default()
                .trim()
                .to_ascii_lowercase();
            let (win_label, window_mins) = match window_raw.as_str() {
                "5h" | "five_hour" => ("5-hour", Some(300)),
                "weekly" | "7d" | "seven_day" => ("7-day", Some(10_080)),
                _ => (
                    bucket
                        .get("name")
                        .and_then(JsonValue::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .unwrap_or(window_raw.as_str()),
                    None,
                ),
            };
            let label = if short_group.is_empty() {
                win_label.to_string()
            } else {
                format!("{short_group} · {win_label}")
            };
            let resets_at = bucket
                .get("reset_time")
                .or_else(|| bucket.get("resetTime"))
                .and_then(JsonValue::as_str)
                .and_then(parse_rfc3339_ms);

            group_windows.push(QuotaWindow {
                label,
                used_percent,
                resets_at,
                window_mins,
            });
        }
        group_windows.sort_by_key(|w| w.window_mins.unwrap_or(u32::MAX));
        windows.extend(group_windows);
    }

    if windows.is_empty() {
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
    };

    Some(ProviderQuota {
        provider_id: "antigravity".into(),
        display_name: "Antigravity".into(),
        status: status.into(),
        plan_type: None,
        windows,
        balance_usd: None,
        limit_usd: None,
        usage_daily_usd: None,
        usage_weekly_usd: None,
        detail: None,
        observed_at: blirp_core::now_ms(),
    })
}

/// Probe Antigravity (`agy usage --json`) rate limits on demand with a 6-second timeout.
pub async fn probe_agy_rate_limits(config: &Config) -> Option<ProviderQuota> {
    if std::env::var_os("BLIRP_LOOPBACK_ONLY").is_some_and(|v| v == "1") {
        return None;
    }
    let provider_cfg = config.providers.get("antigravity");
    if provider_cfg.is_some_and(|p| !p.enabled) {
        return None;
    }
    let binary = provider_cfg
        .and_then(|p| p.command.as_deref())
        .filter(|c| !c.trim().is_empty())
        .unwrap_or("agy");
    let bin_path = resolve_runtime_binary(binary)?;

    tokio::task::spawn_blocking(move || {
        let wrapped = wrap_for_platform(&bin_path, vec!["usage".into(), "--json".into()]).ok()?;
        let mut std_cmd = wrapped.std_command();
        for var in STRIP_ENV_VARS {
            std_cmd.env_remove(var);
        }
        let out = blirp_core::process::run_isolated(std_cmd, AGY_PROBE_TIMEOUT, 256 * 1024).ok()?;
        if !out.success() {
            return None;
        }
        parse_agy_usage_json(&String::from_utf8_lossy(&out.stdout))
    })
    .await
    .ok()
    .flatten()
}

/// Parse `claude auth status` JSON output into `(logged_in, plan_type)`.
/// Never inspects credentials; only reads public status metadata (`loggedIn`,
/// `planTier`, `subscriptionType`).
pub fn parse_claude_auth_status_json(text: &str) -> Option<(bool, Option<String>)> {
    let val: JsonValue = serde_json::from_str(text.trim()).ok()?;
    let logged_in = val.get("loggedIn").and_then(JsonValue::as_bool)?;
    let raw_plan = val
        .get("planTier")
        .or_else(|| val.get("plan_tier"))
        .or_else(|| val.get("subscriptionType"))
        .or_else(|| val.get("subscription_type"))
        .and_then(JsonValue::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let plan_type = raw_plan.map(|s| s.replace('_', " "));
    Some((logged_in, plan_type))
}

fn claude_probe_args(provider_cfg: Option<&blirp_core::config::ProviderConfig>) -> Vec<String> {
    let mut args = vec![
        "-p".to_string(),
        ".".to_string(),
        "--model".to_string(),
        "haiku".to_string(),
        "--effort".to_string(),
        "low".to_string(),
        "--max-turns".to_string(),
        "1".to_string(),
        "--tools".to_string(),
        String::new(),
        "--strict-mcp-config".to_string(),
        "--disable-slash-commands".to_string(),
        "--no-session-persistence".to_string(),
        "--setting-sources".to_string(),
        String::new(),
        "--system-prompt".to_string(),
        "Reply ok.".to_string(),
        "--output-format".to_string(),
        "stream-json".to_string(),
        "--verbose".to_string(),
    ];
    if let Some(cfg) = provider_cfg {
        args.extend(cfg.args.iter().cloned());
    }
    args
}

/// Parse one or more `rate_limit_event` lines from `claude -p --output-format stream-json --verbose`
/// stdout into a merged [`ProviderQuota`], attaching `plan_type` when known.
pub fn parse_claude_probe_stdout(text: &str, plan_type: Option<String>) -> Option<ProviderQuota> {
    let mut merged: Option<ProviderQuota> = None;
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || !trimmed.starts_with('{') {
            continue;
        }
        let Ok(val) = serde_json::from_str::<JsonValue>(trimmed) else {
            continue;
        };
        let Some(incoming) = parse_claude_rate_limit_event(&val) else {
            continue;
        };
        match &mut merged {
            Some(existing) => {
                for win in incoming.windows {
                    if let Some(slot) = existing.windows.iter_mut().find(|w| w.label == win.label) {
                        *slot = win;
                    } else {
                        existing.windows.push(win);
                    }
                }
                existing
                    .windows
                    .sort_by_key(|w| w.window_mins.unwrap_or(u32::MAX));
                let mut max_rank =
                    quota_status_rank(&existing.status).max(quota_status_rank(&incoming.status));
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
                existing.detail = incoming.detail;
                existing.observed_at = incoming.observed_at;
            }
            None => {
                merged = Some(incoming);
            }
        }
    }
    let mut quota = merged?;
    if quota.windows.is_empty() && quota.status == "allowed" {
        return None;
    }
    if plan_type.is_some() {
        quota.plan_type = plan_type;
    }
    Some(quota)
}

/// Probe Claude Code rate limits on demand by spawning the user's `claude` binary.
///
/// First runs `claude auth status` (zero tokens, zero credentials read) to verify
/// authentication and discover the subscription tier, then executes a minimal
/// isolated Haiku `--no-session-persistence` turn with tools/MCP/settings disabled
/// to capture live `rate_limit_event` windows (and `anthropic-ratelimit-*` headers
/// when routed through [`ClaudeQuotaProxy`]).
pub async fn probe_claude_rate_limits(
    config: &Config,
    proxy_base_url: Option<String>,
) -> Option<ProviderQuota> {
    if std::env::var_os("BLIRP_LOOPBACK_ONLY").is_some_and(|v| v == "1") {
        return None;
    }
    let provider_cfg = config.providers.get("claude_code");
    if provider_cfg.is_some_and(|p| !p.enabled) {
        return None;
    }
    let binary = provider_cfg
        .and_then(|p| p.command.as_deref())
        .filter(|c| !c.trim().is_empty())
        .unwrap_or("claude");
    let bin_path = resolve_runtime_binary(binary)?;
    let probe_args = claude_probe_args(provider_cfg);

    tokio::task::spawn_blocking(move || {
        // Step 1: fast zero-token auth check + plan tier discovery.
        let auth_wrapped =
            wrap_for_platform(&bin_path, vec!["auth".into(), "status".into()]).ok()?;
        let mut auth_cmd = auth_wrapped.std_command();
        auth_cmd.current_dir(std::env::temp_dir());
        for var in STRIP_ENV_VARS {
            auth_cmd.env_remove(var);
        }
        let auth_out =
            blirp_core::process::run_isolated(auth_cmd, CLAUDE_AUTH_STATUS_TIMEOUT, 64 * 1024)
                .ok()?;
        let (logged_in, plan_type) =
            parse_claude_auth_status_json(&String::from_utf8_lossy(&auth_out.stdout))?;
        if !logged_in {
            return None;
        }

        // Step 2: minimal isolated Haiku probe to read live rate-limit headers/events.
        let wrapped =
            wrap_for_platform(&bin_path, probe_args.into_iter().map(Into::into).collect()).ok()?;
        let mut std_cmd = wrapped.std_command();
        std_cmd.current_dir(std::env::temp_dir());
        for var in STRIP_ENV_VARS {
            std_cmd.env_remove(var);
        }
        std_cmd.env("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC", "1");
        if let Some(url) = proxy_base_url.as_deref() {
            std_cmd.env("ANTHROPIC_BASE_URL", url);
        }
        let out =
            blirp_core::process::run_isolated(std_cmd, CLAUDE_PROBE_TIMEOUT, 512 * 1024).ok()?;
        parse_claude_probe_stdout(&String::from_utf8_lossy(&out.stdout), plan_type)
    })
    .await
    .ok()
    .flatten()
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

    #[test]
    fn parse_agy_usage_json_parses_groups_and_ignores_epoch_reset() {
        let raw = r#"{"command":{"name":"usage","data":{"groups":[
            {
                "name":"Gemini Models",
                "buckets":[
                    {
                        "window":"weekly",
                        "remaining_fraction":0.4172,
                        "reset_time":"2026-04-24T12:00:00Z"
                    },
                    {
                        "window":"5h",
                        "remaining_fraction":1.0,
                        "reset_time":"1970-01-01T00:00:00Z"
                    }
                ]
            },
            {
                "name":"Claude & GPT Models",
                "buckets":[
                    {
                        "window":"weekly",
                        "remaining_fraction":0.15,
                        "reset_time":"2026-04-25T00:00:00Z"
                    },
                    {
                        "window":"5h",
                        "remaining_fraction":0.75,
                        "reset_time":"2026-04-18T05:00:00Z"
                    }
                ]
            }
        ]}}}"#;

        let quota = parse_agy_usage_json(raw).expect("parsed agy quota");
        assert_eq!(quota.provider_id, "antigravity");
        assert_eq!(quota.display_name, "Antigravity");
        assert_eq!(quota.status, "allowed_warning");
        assert_eq!(quota.windows.len(), 4);

        // Gemini group sorted 5-hour before 7-day; epoch reset becomes None.
        assert_eq!(quota.windows[0].label, "Gemini · 5-hour");
        assert!((quota.windows[0].used_percent - 0.0).abs() < 1e-6);
        assert_eq!(quota.windows[0].resets_at, None);
        assert_eq!(quota.windows[0].window_mins, Some(300));

        assert_eq!(quota.windows[1].label, "Gemini · 7-day");
        assert!((quota.windows[1].used_percent - 58.28).abs() < 1e-6);
        assert_eq!(
            quota.windows[1].resets_at,
            Some(
                chrono::DateTime::parse_from_rfc3339("2026-04-24T12:00:00Z")
                    .expect("valid rfc3339")
                    .timestamp_millis()
            )
        );
        assert_eq!(quota.windows[1].window_mins, Some(10_080));

        // Claude/GPT group sorted 5-hour before 7-day.
        assert_eq!(quota.windows[2].label, "Claude/GPT · 5-hour");
        assert!((quota.windows[2].used_percent - 25.0).abs() < 1e-6);
        assert_eq!(quota.windows[2].window_mins, Some(300));

        assert_eq!(quota.windows[3].label, "Claude/GPT · 7-day");
        assert!((quota.windows[3].used_percent - 85.0).abs() < 1e-6);
        assert_eq!(quota.windows[3].window_mins, Some(10_080));

        // Tolerates leading non-JSON log lines before a final JSON line.
        let with_prefix = format!(
            "checking credentials...\n{}\n",
            raw.lines().map(str::trim).collect::<Vec<_>>().join("")
        );
        let quota_prefixed = parse_agy_usage_json(&with_prefix).expect("parsed with prefix");
        assert_eq!(quota_prefixed.windows.len(), 4);
    }

    #[test]
    fn parse_agy_usage_json_marks_rejected_when_remaining_zero() {
        let raw = r#"{"data":{"groups":[
            {
                "name":"Claude / GPT",
                "buckets":[
                    {
                        "window":"5h",
                        "remaining_fraction":0.0,
                        "reset_time":"2026-04-18T10:00:00Z"
                    }
                ]
            }
        ]}}"#;

        let quota = parse_agy_usage_json(raw).expect("parsed rejected agy quota");
        assert_eq!(quota.provider_id, "antigravity");
        assert_eq!(quota.status, "rejected");
        assert_eq!(quota.windows.len(), 1);
        assert_eq!(quota.windows[0].label, "Claude/GPT · 5-hour");
        assert!((quota.windows[0].used_percent - 100.0).abs() < 1e-6);
    }

    #[test]
    fn quota_tracker_persists_and_reloads_from_disk_cache() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cache_path = dir.path().join("nested").join("quotas.json");

        // Nonexistent cache file starts empty.
        let tracker = QuotaTracker::with_cache_path(cache_path.clone());
        assert!(tracker.list().is_empty());

        let codex = ProviderQuota {
            provider_id: "codex".into(),
            display_name: "Codex".into(),
            status: "allowed".into(),
            plan_type: Some("plus".into()),
            windows: vec![QuotaWindow {
                label: "5-hour".into(),
                used_percent: 33.5,
                resets_at: Some(1_750_000_000_000),
                window_mins: Some(300),
            }],
            balance_usd: Some(10.0),
            limit_usd: None,
            usage_daily_usd: None,
            usage_weekly_usd: None,
            detail: None,
            observed_at: 2000,
        };
        let agy = ProviderQuota {
            provider_id: "antigravity".into(),
            display_name: "Antigravity".into(),
            status: "allowed_warning".into(),
            plan_type: None,
            windows: vec![QuotaWindow {
                label: "Gemini · 5-hour".into(),
                used_percent: 82.0,
                resets_at: None,
                window_mins: Some(300),
            }],
            balance_usd: None,
            limit_usd: None,
            usage_daily_usd: None,
            usage_weekly_usd: None,
            detail: None,
            observed_at: 2500,
        };

        tracker.record(codex.clone());
        tracker.record(agy.clone());
        assert!(cache_path.is_file());

        // Reloading from the same path restores the exact sorted ProviderQuotas.
        let reloaded = QuotaTracker::with_cache_path(cache_path.clone());
        let list = reloaded.list();
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].provider_id, "antigravity");
        assert_eq!(list[0].status, agy.status);
        assert_eq!(list[0].windows.len(), 1);
        assert_eq!(list[0].windows[0].label, "Gemini · 5-hour");
        assert!((list[0].windows[0].used_percent - 82.0).abs() < 1e-6);
        assert_eq!(list[0].observed_at, 2500);

        assert_eq!(list[1].provider_id, "codex");
        assert_eq!(list[1].plan_type, codex.plan_type);
        assert_eq!(list[1].balance_usd, codex.balance_usd);
        assert_eq!(list[1].observed_at, 2000);

        // Corrupt JSON file starts empty without panicking.
        let corrupt_path = dir.path().join("corrupt.json");
        std::fs::write(&corrupt_path, b"{not valid json").expect("write corrupt");
        let corrupt_tracker = QuotaTracker::with_cache_path(corrupt_path);
        assert!(corrupt_tracker.list().is_empty());
    }

    #[test]
    fn parse_agy_usage_json_handles_multiline_json_after_log_prefix() {
        let raw = r#"Fetching usage...
{"notice": "warming cache"}
{
  "command": {
    "data": {
      "groups": [
        {
          "name": "Gemini",
          "buckets": [
            {
              "window": "5h",
              "remaining_fraction": 0.65,
              "reset_time": "2026-04-18T10:00:00Z"
            }
          ]
        }
      ]
    }
  }
}
Done."#;

        let quota = parse_agy_usage_json(raw).expect("parsed multiline agy json after log prefix");
        assert_eq!(quota.provider_id, "antigravity");
        assert_eq!(quota.status, "allowed");
        assert_eq!(quota.windows.len(), 1);
        assert_eq!(quota.windows[0].label, "Gemini · 5-hour");
        assert!((quota.windows[0].used_percent - 35.0).abs() < 1e-6);
        assert_eq!(quota.windows[0].window_mins, Some(300));
    }

    #[test]
    fn parse_claude_rate_limit_event_parses_unified_windows_and_omits_fake_zero_when_allowed() {
        // Status "allowed" without utilization must not fabricate a 0% window.
        let status_only = json!({
            "type": "rate_limit_event",
            "rate_limit_info": {
                "status": "allowed",
                "rateLimitType": "seven_day",
                "resetsAt": 1_796_605_200_i64,
                "overageStatus": "rejected",
                "isUsingOverage": false
            }
        });
        let q_only = parse_claude_rate_limit_event(&status_only).expect("parsed status-only");
        assert_eq!(q_only.status, "allowed");
        assert!(
            q_only.windows.is_empty(),
            "must not invent a 0% window when utilization is absent: {:?}",
            q_only.windows
        );

        // Nested unifiedWindows are extracted into 5-hour and 7-day windows.
        let unified = json!({
            "type": "rate_limit_event",
            "rate_limit_info": {
                "status": "allowed",
                "rateLimitType": "five_hour",
                "unifiedWindows": {
                    "five_hour": { "utilization": 0.27, "resetsAt": 1_796_520_000_i64 },
                    "seven_day": { "utilization": 0.14, "resetsAt": 1_797_100_000_i64 }
                }
            }
        });
        let q_uni = parse_claude_rate_limit_event(&unified).expect("parsed unifiedWindows");
        assert_eq!(q_uni.windows.len(), 2);
        assert_eq!(q_uni.windows[0].label, "5-hour");
        assert!((q_uni.windows[0].used_percent - 27.0).abs() < 1e-6);
        assert_eq!(q_uni.windows[1].label, "7-day");
        assert!((q_uni.windows[1].used_percent - 14.0).abs() < 1e-6);

        // Statusline JSON payload parses five_hour / seven_day used_percentage.
        let sl = r#"{"rate_limits":{"five_hour":{"used_percentage":42.5,"resets_at":1796520000},"seven_day":{"used_percentage":18.0,"resets_at":1797100000}}}"#;
        let q_sl = parse_claude_statusline_json(sl).expect("parsed statusline");
        assert_eq!(q_sl.windows.len(), 2);
        assert_eq!(q_sl.windows[0].label, "5-hour");
        assert!((q_sl.windows[0].used_percent - 42.5).abs() < 1e-6);
        assert_eq!(q_sl.windows[1].label, "7-day");
        assert!((q_sl.windows[1].used_percent - 18.0).abs() < 1e-6);
    }

    #[test]
    fn parse_anthropic_ratelimit_headers_extracts_unified_5h_and_7d() {
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert(
            "anthropic-ratelimit-unified-5h-utilization",
            reqwest::header::HeaderValue::from_static("0.35"),
        );
        headers.insert(
            "anthropic-ratelimit-unified-5h-reset",
            reqwest::header::HeaderValue::from_static("1796520000"),
        );
        headers.insert(
            "anthropic-ratelimit-unified-5h-status",
            reqwest::header::HeaderValue::from_static("allowed"),
        );
        headers.insert(
            "anthropic-ratelimit-unified-7d-utilization",
            reqwest::header::HeaderValue::from_static("0.42"),
        );
        headers.insert(
            "anthropic-ratelimit-unified-7d-reset",
            reqwest::header::HeaderValue::from_static("1797100000"),
        );
        headers.insert(
            "anthropic-ratelimit-unified-7d_sonnet-utilization",
            reqwest::header::HeaderValue::from_static("0.18"),
        );
        headers.insert(
            "anthropic-ratelimit-unified-7d_opus-utilization",
            reqwest::header::HeaderValue::from_static("0.55"),
        );
        headers.insert(
            "anthropic-ratelimit-unified-status",
            reqwest::header::HeaderValue::from_static("allowed"),
        );
        headers.insert(
            "anthropic-ratelimit-unified-overage-status",
            reqwest::header::HeaderValue::from_static("rejected"),
        );

        let quota = parse_anthropic_ratelimit_headers(&headers).expect("parsed unified headers");
        assert_eq!(quota.provider_id, "claude_code");
        assert_eq!(quota.display_name, "Claude Code");
        assert_eq!(quota.status, "allowed");
        assert!(
            quota.detail.is_none(),
            "overage-status=rejected with status=allowed must leave detail empty"
        );
        assert_eq!(quota.windows.len(), 4);
        assert_eq!(quota.windows[0].label, "5-hour");
        assert!((quota.windows[0].used_percent - 35.0).abs() < 1e-6);
        assert_eq!(quota.windows[0].resets_at, Some(1_796_520_000_000));
        assert_eq!(quota.windows[0].window_mins, Some(300));
        assert_eq!(quota.windows[1].label, "7-day");
        assert!((quota.windows[1].used_percent - 42.0).abs() < 1e-6);
        assert_eq!(quota.windows[1].resets_at, Some(1_797_100_000_000));
        assert_eq!(quota.windows[1].window_mins, Some(10_080));
        assert_eq!(quota.windows[2].label, "7-day Sonnet");
        assert!((quota.windows[2].used_percent - 18.0).abs() < 1e-6);
        assert_eq!(quota.windows[3].label, "7-day Opus");
        assert!((quota.windows[3].used_percent - 55.0).abs() < 1e-6);

        // Representative-claim fallback when only unkeyed unified utilization is sent.
        let mut rep_headers = reqwest::header::HeaderMap::new();
        rep_headers.insert(
            "anthropic-ratelimit-unified-utilization",
            reqwest::header::HeaderValue::from_static("0.88"),
        );
        rep_headers.insert(
            "anthropic-ratelimit-unified-representative-claim",
            reqwest::header::HeaderValue::from_static("five_hour"),
        );
        rep_headers.insert(
            "anthropic-ratelimit-unified-reset",
            reqwest::header::HeaderValue::from_static("1796520000"),
        );
        rep_headers.insert(
            "anthropic-ratelimit-unified-overage-status",
            reqwest::header::HeaderValue::from_static("active"),
        );
        let rep_quota =
            parse_anthropic_ratelimit_headers(&rep_headers).expect("parsed representative header");
        assert_eq!(rep_quota.status, "allowed_warning");
        assert_eq!(rep_quota.windows.len(), 1);
        assert_eq!(rep_quota.windows[0].label, "5-hour");
        assert!((rep_quota.windows[0].used_percent - 88.0).abs() < 1e-6);
        assert_eq!(rep_quota.detail.as_deref(), Some("Using overage (active)"));
    }

    #[test]
    fn parse_anthropic_ratelimit_headers_falls_back_to_api_key_headers() {
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert(
            "anthropic-ratelimit-tokens-limit",
            reqwest::header::HeaderValue::from_static("100000"),
        );
        headers.insert(
            "anthropic-ratelimit-tokens-remaining",
            reqwest::header::HeaderValue::from_static("25000"),
        );
        headers.insert(
            "anthropic-ratelimit-tokens-reset",
            reqwest::header::HeaderValue::from_static("2026-04-24T12:00:00Z"),
        );
        headers.insert(
            "anthropic-ratelimit-requests-limit",
            reqwest::header::HeaderValue::from_static("50"),
        );
        headers.insert(
            "anthropic-ratelimit-requests-remaining",
            reqwest::header::HeaderValue::from_static("45"),
        );
        headers.insert(
            "anthropic-ratelimit-requests-reset",
            reqwest::header::HeaderValue::from_static("1796520000"),
        );

        let quota = parse_anthropic_ratelimit_headers(&headers).expect("parsed api key headers");
        assert_eq!(quota.provider_id, "claude_code");
        assert_eq!(quota.status, "allowed");
        assert_eq!(quota.windows.len(), 2);
        assert_eq!(quota.windows[0].label, "Tokens (1-min)");
        assert!((quota.windows[0].used_percent - 75.0).abs() < 1e-6);
        assert_eq!(quota.windows[0].window_mins, Some(1));
        assert_eq!(
            quota.windows[0].resets_at,
            Some(
                chrono::DateTime::parse_from_rfc3339("2026-04-24T12:00:00Z")
                    .expect("rfc3339")
                    .timestamp_millis()
            )
        );
        assert_eq!(quota.windows[1].label, "Requests (1-min)");
        assert!((quota.windows[1].used_percent - 10.0).abs() < 1e-6);
        assert_eq!(quota.windows[1].resets_at, Some(1_796_520_000_000));
        assert_eq!(quota.windows[1].window_mins, Some(1));

        // Empty headers return None.
        assert!(parse_anthropic_ratelimit_headers(&reqwest::header::HeaderMap::new()).is_none());
    }

    #[test]
    fn parse_claude_oauth_usage_json_parses_rfc3339_and_percent() {
        let payload = br#"{
            "five_hour": {
                "utilization": 34.5,
                "resets_at": "2026-04-24T15:30:00Z"
            },
            "seven_day": {
                "utilization": 0.62,
                "resets_at": 1797100000
            },
            "seven_day_sonnet": {
                "utilization": 12.0,
                "resets_at": "2026-04-30T00:00:00Z"
            },
            "seven_day_opus": {
                "utilization": 85.0,
                "resets_at": "2026-04-30T00:00:00Z"
            }
        }"#;

        let quota = parse_claude_oauth_usage_json(payload).expect("parsed oauth usage");
        assert_eq!(quota.provider_id, "claude_code");
        assert_eq!(quota.status, "allowed_warning");
        assert_eq!(quota.windows.len(), 4);
        assert_eq!(quota.windows[0].label, "5-hour");
        assert!((quota.windows[0].used_percent - 34.5).abs() < 1e-6);
        assert_eq!(
            quota.windows[0].resets_at,
            Some(
                chrono::DateTime::parse_from_rfc3339("2026-04-24T15:30:00Z")
                    .expect("rfc3339")
                    .timestamp_millis()
            )
        );
        assert_eq!(quota.windows[1].label, "7-day");
        assert!((quota.windows[1].used_percent - 62.0).abs() < 1e-6);
        assert_eq!(quota.windows[1].resets_at, Some(1_797_100_000_000));
        assert_eq!(quota.windows[2].label, "7-day Sonnet");
        assert!((quota.windows[2].used_percent - 12.0).abs() < 1e-6);
        assert_eq!(quota.windows[3].label, "7-day Opus");
        assert!((quota.windows[3].used_percent - 85.0).abs() < 1e-6);
    }

    #[tokio::test]
    async fn claude_quota_proxy_forwards_request_and_captures_ratelimit_headers() {
        let upstream_listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock upstream");
        let upstream_addr = upstream_listener.local_addr().expect("upstream addr");
        let upstream_app = axum::Router::new().route(
            "/v1/messages",
            axum::routing::post(|body: bytes::Bytes| async move {
                let mut resp = axum::http::Response::builder()
                    .status(StatusCode::OK)
                    .header("content-type", "application/json")
                    .header("anthropic-ratelimit-unified-5h-utilization", "0.35")
                    .header("anthropic-ratelimit-unified-7d-utilization", "0.42")
                    .header("anthropic-ratelimit-unified-status", "allowed")
                    .body(Body::from(body))
                    .expect("build mock response");
                resp.headers_mut().insert(
                    "x-echo-upstream",
                    axum::http::HeaderValue::from_static("ok"),
                );
                resp
            }),
        );
        let upstream_shutdown = CancellationToken::new();
        let upstream_shutdown_task = upstream_shutdown.clone();
        tokio::spawn(async move {
            let _ = axum::serve(upstream_listener, upstream_app)
                .with_graceful_shutdown(upstream_shutdown_task.cancelled_owned())
                .await;
        });

        let captured: Arc<Mutex<Vec<ProviderQuota>>> = Arc::new(Mutex::new(Vec::new()));
        let captured_cb = captured.clone();
        let http = reqwest::Client::new();
        let proxy = ClaudeQuotaProxy::start(
            http.clone(),
            format!("http://{upstream_addr}"),
            Arc::new(move |q| {
                captured_cb
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .push(q);
            }),
        )
        .await
        .expect("start proxy");

        let payload =
            br#"{"model":"claude-sonnet-4-6","messages":[{"role":"user","content":"hi"}]}"#;
        let resp = http
            .post(format!("{}/v1/messages", proxy.base_url()))
            .header("content-type", "application/json")
            .body(payload.as_slice())
            .send()
            .await
            .expect("send through proxy");

        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers()
                .get("x-echo-upstream")
                .and_then(|v| v.to_str().ok()),
            Some("ok")
        );
        let echoed = resp.bytes().await.expect("read body");
        assert_eq!(echoed.as_ref(), payload.as_slice());

        let seen = captured
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].provider_id, "claude_code");
        assert_eq!(seen[0].windows.len(), 2);
        assert_eq!(seen[0].windows[0].label, "5-hour");
        assert!((seen[0].windows[0].used_percent - 35.0).abs() < 1e-6);
        assert_eq!(seen[0].windows[1].label, "7-day");
        assert!((seen[0].windows[1].used_percent - 42.0).abs() < 1e-6);

        drop(proxy);
        upstream_shutdown.cancel();
    }

    #[test]
    fn parse_claude_rate_limit_event_suppresses_rejected_overage_when_allowed() {
        for overage in ["rejected", "disabled"] {
            let frame = json!({
                "type": "rate_limit_event",
                "rate_limit_info": {
                    "status": "allowed",
                    "rateLimitType": "five_hour",
                    "utilization": 0.25,
                    "isUsingOverage": false,
                    "overageStatus": overage
                }
            });
            let quota = parse_claude_rate_limit_event(&frame).expect("parsed allowed event");
            assert_eq!(quota.status, "allowed");
            assert!(
                quota.detail.is_none(),
                "status=allowed with overageStatus={overage} must leave detail empty"
            );
        }

        let rejected = json!({
            "type": "rate_limit_event",
            "rate_limit_info": {
                "status": "rejected",
                "rateLimitType": "five_hour",
                "isUsingOverage": false,
                "overageStatus": "rejected"
            }
        });
        let q_rej = parse_claude_rate_limit_event(&rejected).expect("parsed rejected event");
        assert_eq!(q_rej.status, "rejected");
        assert_eq!(q_rej.detail.as_deref(), Some("Overage: rejected"));
    }

    #[tokio::test]
    async fn claude_quota_proxy_get_oauth_usage_omits_chunked_sets_identity_and_captures_windows() {
        let seen_headers: Arc<Mutex<Option<axum::http::HeaderMap>>> = Arc::new(Mutex::new(None));
        let seen_headers_srv = seen_headers.clone();

        let upstream_listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock upstream");
        let upstream_addr = upstream_listener.local_addr().expect("upstream addr");
        let upstream_app = axum::Router::new().route(
            "/api/oauth/usage",
            axum::routing::get(move |headers: axum::http::HeaderMap| {
                let seen_headers_srv = seen_headers_srv.clone();
                async move {
                    *seen_headers_srv
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner) = Some(headers);
                    let body = br#"{
                        "five_hour": { "utilization": 31.5, "resets_at": "2026-04-24T15:30:00Z" },
                        "seven_day": { "utilization": 0.48, "resets_at": 1797100000 }
                    }"#;
                    axum::http::Response::builder()
                        .status(StatusCode::OK)
                        .header("content-type", "application/json")
                        .body(Body::from(body.as_slice()))
                        .expect("build oauth usage response")
                }
            }),
        );
        let upstream_shutdown = CancellationToken::new();
        let upstream_shutdown_task = upstream_shutdown.clone();
        tokio::spawn(async move {
            let _ = axum::serve(upstream_listener, upstream_app)
                .with_graceful_shutdown(upstream_shutdown_task.cancelled_owned())
                .await;
        });

        let captured: Arc<Mutex<Vec<ProviderQuota>>> = Arc::new(Mutex::new(Vec::new()));
        let captured_cb = captured.clone();
        let http = reqwest::Client::new();
        let proxy = ClaudeQuotaProxy::start(
            http.clone(),
            format!("http://{upstream_addr}"),
            Arc::new(move |q| {
                captured_cb
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .push(q);
            }),
        )
        .await
        .expect("start proxy");

        let resp = http
            .get(format!("{}/api/oauth/usage", proxy.base_url()))
            .header("accept-encoding", "gzip, br")
            .send()
            .await
            .expect("send GET oauth usage through proxy");
        assert_eq!(resp.status(), StatusCode::OK);
        let _ = resp.bytes().await.expect("read oauth usage response");

        let upstream_hdrs = seen_headers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
            .expect("upstream received request");
        assert!(
            !upstream_hdrs.contains_key("transfer-encoding"),
            "GET /api/oauth/usage must not send transfer-encoding: chunked, got: {upstream_hdrs:?}"
        );
        assert_eq!(
            upstream_hdrs
                .get("accept-encoding")
                .and_then(|v| v.to_str().ok()),
            Some("identity")
        );

        let seen = captured
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].provider_id, "claude_code");
        assert_eq!(seen[0].windows.len(), 2);
        assert_eq!(seen[0].windows[0].label, "5-hour");
        assert!((seen[0].windows[0].used_percent - 31.5).abs() < 1e-6);
        assert_eq!(seen[0].windows[1].label, "7-day");
        assert!((seen[0].windows[1].used_percent - 48.0).abs() < 1e-6);

        drop(proxy);
        upstream_shutdown.cancel();
    }

    #[tokio::test]
    async fn claude_quota_proxy_post_with_content_length_avoids_conflicting_framing_headers() {
        let seen_headers: Arc<Mutex<Option<axum::http::HeaderMap>>> = Arc::new(Mutex::new(None));
        let seen_headers_srv = seen_headers.clone();

        let upstream_listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock upstream");
        let upstream_addr = upstream_listener.local_addr().expect("upstream addr");
        let upstream_app = axum::Router::new().route(
            "/v1/messages",
            axum::routing::post(move |headers: axum::http::HeaderMap, body: bytes::Bytes| {
                let seen_headers_srv = seen_headers_srv.clone();
                async move {
                    *seen_headers_srv
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner) = Some(headers);
                    axum::http::Response::builder()
                        .status(StatusCode::OK)
                        .header("content-type", "application/json")
                        .body(Body::from(body))
                        .expect("build post response")
                }
            }),
        );
        let upstream_shutdown = CancellationToken::new();
        let upstream_shutdown_task = upstream_shutdown.clone();
        tokio::spawn(async move {
            let _ = axum::serve(upstream_listener, upstream_app)
                .with_graceful_shutdown(upstream_shutdown_task.cancelled_owned())
                .await;
        });

        let http = reqwest::Client::new();
        let proxy = ClaudeQuotaProxy::start(
            http.clone(),
            format!("http://{upstream_addr}"),
            Arc::new(|_| {}),
        )
        .await
        .expect("start proxy");

        let payload = br#"{"model":"claude-sonnet-4-6","max_tokens":16}"#;
        let resp = http
            .post(format!("{}/v1/messages", proxy.base_url()))
            .header("content-type", "application/json")
            .header("content-length", payload.len().to_string())
            .body(payload.as_slice())
            .send()
            .await
            .expect("send POST through proxy");
        assert_eq!(resp.status(), StatusCode::OK);
        let echoed = resp.bytes().await.expect("read echoed body");
        assert_eq!(echoed.as_ref(), payload.as_slice());

        let upstream_hdrs = seen_headers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
            .expect("upstream received POST");
        assert!(
            !(upstream_hdrs.contains_key("content-length")
                && upstream_hdrs.contains_key("transfer-encoding")),
            "upstream POST must not carry both content-length and transfer-encoding: {upstream_hdrs:?}"
        );

        drop(proxy);
        upstream_shutdown.cancel();
    }

    #[test]
    fn parse_claude_auth_status_json_reads_login_and_plan_tier() {
        let raw = r#"{"loggedIn":true,"subscriptionType":"max","planTier":"max_20x"}"#;
        let (logged_in, plan) = parse_claude_auth_status_json(raw).expect("parsed auth status");
        assert!(logged_in);
        assert_eq!(plan.as_deref(), Some("max 20x"));

        let logged_out = r#"{"loggedIn":false}"#;
        let (ok, plan2) = parse_claude_auth_status_json(logged_out).expect("parsed logged out");
        assert!(!ok);
        assert!(plan2.is_none());
    }

    #[test]
    fn parse_claude_probe_stdout_extracts_unified_windows_and_plan() {
        let stdout = concat!(
            r#"{"type":"system","subtype":"init"}"#,
            "\n",
            r#"{"type":"rate_limit_event","rate_limit_info":{"status":"allowed","resetsAt":1796605200,"rateLimitType":"seven_day","overageStatus":"rejected","isUsingOverage":false,"unifiedWindows":{"seven_day":{"utilization":0.43,"resetsAt":1796605200,"status":"allowed"}}}}"#,
            "\n",
            r#"{"type":"result","total_cost_usd":0.00015}"#,
            "\n"
        );
        let quota = parse_claude_probe_stdout(stdout, Some("max 20x".to_string()))
            .expect("parsed probe stdout");
        assert_eq!(quota.provider_id, "claude_code");
        assert_eq!(quota.status, "allowed");
        assert_eq!(quota.plan_type.as_deref(), Some("max 20x"));
        assert!(quota.detail.is_none());
        assert_eq!(quota.windows.len(), 1);
        assert_eq!(quota.windows[0].label, "7-day");
        assert!((quota.windows[0].used_percent - 43.0).abs() < 1e-6);
        assert_eq!(quota.windows[0].resets_at, Some(1_796_605_200_000));
    }

    #[test]
    fn with_cache_path_drops_legacy_poisoned_claude_zero_percent_entry() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cache_file = dir.path().join("quotas.json");
        let legacy = json!([
            {
                "provider_id": "claude_code",
                "display_name": "Claude Code",
                "status": "allowed",
                "plan_type": null,
                "windows": [{
                    "label": "7-day",
                    "used_percent": 0.0,
                    "resets_at": 1796605200000_i64,
                    "window_mins": 10080
                }],
                "balance_usd": null,
                "limit_usd": null,
                "usage_daily_usd": null,
                "usage_weekly_usd": null,
                "detail": "Overage: rejected",
                "observed_at": 1796505676096_i64
            },
            {
                "provider_id": "codex",
                "display_name": "Codex",
                "status": "allowed",
                "plan_type": "go",
                "windows": [{
                    "label": "30-day",
                    "used_percent": 54.0,
                    "resets_at": 1799031359000_i64,
                    "window_mins": 43200
                }],
                "balance_usd": null,
                "limit_usd": null,
                "usage_daily_usd": null,
                "usage_weekly_usd": null,
                "detail": null,
                "observed_at": 1796542430329_i64
            }
        ]);
        std::fs::write(
            &cache_file,
            serde_json::to_vec(&legacy).expect("serialize legacy cache"),
        )
        .expect("write legacy cache");

        let tracker = QuotaTracker::with_cache_path(cache_file);
        assert!(
            tracker.get("claude_code").is_none(),
            "legacy 0% + Overage: rejected entry must be dropped on load"
        );
        assert!(tracker.get("codex").is_some());
    }

    #[test]
    fn claude_probe_args_are_minimal_and_non_persistent() {
        let args = claude_probe_args(None);
        assert!(args.contains(&"--no-session-persistence".to_string()));
        assert!(args.contains(&"--strict-mcp-config".to_string()));
        assert!(args.contains(&"--disable-slash-commands".to_string()));
        assert!(args.contains(&"--tools".to_string()));
        assert!(args.contains(&"--model".to_string()));
        assert!(args.contains(&"haiku".to_string()));
    }
}
