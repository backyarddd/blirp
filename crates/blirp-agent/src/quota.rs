//! Provider quota & rate-limit tracking across Claude Code CLI, Codex app-server,
//! and OpenRouter.
//!
//! Claude Code quota information is strictly parsed from CLI stdout
//! `rate_limit_event` JSON frames (never by reading credential files).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError, RwLock};
use std::time::Duration;

use blirp_core::config::Config;
use blirp_core::model::{ProviderQuota, QuotaWindow};
use serde_json::{Value as JsonValue, json};
use tokio::io::{AsyncBufReadExt, BufReader};

use crate::runtimes::{
    STRIP_ENV_VARS, resolve_runtime_binary, spawn_runtime_stdio, spawn_stderr_drain,
    wrap_for_platform, write_json_line,
};

const CODEX_PROBE_TIMEOUT: Duration = Duration::from_secs(8);
const AGY_PROBE_TIMEOUT: Duration = Duration::from_secs(6);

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
                    for entry in entries {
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
        "seven_day_opus" | "sevenDayOpus" => ("7-day Opus".to_string(), Some(10_080)),
        "seven_day_sonnet" | "sevenDaySonnet" => ("7-day Sonnet".to_string(), Some(10_080)),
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
        let out = blirp_core::process::run(std_cmd, AGY_PROBE_TIMEOUT, 256 * 1024).ok()?;
        if !out.success() {
            return None;
        }
        parse_agy_usage_json(&String::from_utf8_lossy(&out.stdout))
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
}
