//! Session-scoped `/loop` recurring prompt parser and scheduling helpers.
//!
//! Matches Claude Code `/loop` cadence rules:
//! - Leading interval token: `/loop 5m /review-prs`, `/loop 2h check CI`
//! - Trailing `every` clause: `/loop check deploy every 20m`, `/loop check deploy every 2 hours`
//! - Default interval when omitted: `10m` (600s)
//! - Minimum interval: `60s` (`s` values round up to 60s), maximum: `7d` (604800s)
//! - Auto-expiry: 3 days (`DEFAULT_LOOP_EXPIRY_MS`)

/// Default interval when omitted (`10m`).
pub const DEFAULT_LOOP_INTERVAL_SECS: u64 = 600;
/// Minimum supported interval (`1m`).
pub const MIN_LOOP_INTERVAL_SECS: u64 = 60;
/// Maximum supported interval (`7d`).
pub const MAX_LOOP_INTERVAL_SECS: u64 = 7 * 24 * 3600;
/// Default safety auto-expiry (3 days).
pub const DEFAULT_LOOP_EXPIRY_MS: i64 = 3 * 24 * 3600 * 1000;
/// Maximum concurrent active loops per session.
pub const MAX_LOOPS_PER_SESSION: usize = 8;

/// Parsed `/loop` specification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedLoop {
    pub interval_secs: u64,
    pub prompt: String,
}

/// Parse a compact duration token such as `30s`, `5m`, `2h`, `1d`.
pub fn parse_duration_token(token: &str) -> Option<u64> {
    let trimmed = token.trim().to_ascii_lowercase();
    if trimmed.len() < 2 {
        return None;
    }
    let unit = trimmed.chars().last()?;
    let num_str = &trimmed[..trimmed.len() - 1];
    let n: u64 = num_str.parse().ok()?;
    if n == 0 {
        return None;
    }
    let raw_secs = match unit {
        's' => n,
        'm' => n.checked_mul(60)?,
        'h' => n.checked_mul(3600)?,
        'd' => n.checked_mul(86_400)?,
        _ => return None,
    };
    Some(raw_secs.clamp(MIN_LOOP_INTERVAL_SECS, MAX_LOOP_INTERVAL_SECS))
}

fn parse_unit_word(word: &str) -> Option<u64> {
    match word.trim().to_ascii_lowercase().as_str() {
        "s" | "sec" | "secs" | "second" | "seconds" => Some(1),
        "m" | "min" | "mins" | "minute" | "minutes" => Some(60),
        "h" | "hr" | "hrs" | "hour" | "hours" => Some(3600),
        "d" | "day" | "days" => Some(86_400),
        _ => None,
    }
}

/// Parse `/loop` argument text into an interval and prompt.
pub fn parse_loop_args(raw: &str) -> Result<ParsedLoop, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("usage: /loop [interval] <prompt> (e.g. /loop 5m check build status)".into());
    }
    if parse_duration_token(trimmed).is_some() {
        return Err("loop prompt cannot be empty".into());
    }

    // 1. Leading interval token: `5m <prompt>`
    if let Some((first, rest)) = trimmed.split_once(char::is_whitespace)
        && let Some(secs) = parse_duration_token(first)
    {
        let prompt = rest.trim();
        if prompt.is_empty() {
            return Err("loop prompt cannot be empty".into());
        }
        return Ok(ParsedLoop {
            interval_secs: secs,
            prompt: prompt.to_string(),
        });
    }

    // 2. Trailing `every <N><unit>` or `every <N> <unit-word>`
    let tokens: Vec<&str> = trimmed.split_whitespace().collect();
    if tokens.len() >= 3
        && tokens[tokens.len() - 2].eq_ignore_ascii_case("every")
        && let Some(secs) = parse_duration_token(tokens[tokens.len() - 1])
    {
        let prompt = tokens[..tokens.len() - 2].join(" ");
        if !prompt.trim().is_empty() {
            return Ok(ParsedLoop {
                interval_secs: secs,
                prompt,
            });
        }
    }
    if tokens.len() >= 4
        && tokens[tokens.len() - 3].eq_ignore_ascii_case("every")
        && let Ok(n) = tokens[tokens.len() - 2].parse::<u64>()
        && n > 0
        && let Some(mult) = parse_unit_word(tokens[tokens.len() - 1])
        && let Some(raw_secs) = n.checked_mul(mult)
    {
        let prompt = tokens[..tokens.len() - 3].join(" ");
        if !prompt.trim().is_empty() {
            return Ok(ParsedLoop {
                interval_secs: raw_secs.clamp(MIN_LOOP_INTERVAL_SECS, MAX_LOOP_INTERVAL_SECS),
                prompt,
            });
        }
    }

    // 3. Default 10-minute cadence
    Ok(ParsedLoop {
        interval_secs: DEFAULT_LOOP_INTERVAL_SECS,
        prompt: trimmed.to_string(),
    })
}

/// Clamp a caller-supplied interval (or fall back to default 10m).
pub fn normalize_interval_secs(interval_secs: Option<u64>) -> u64 {
    interval_secs
        .unwrap_or(DEFAULT_LOOP_INTERVAL_SECS)
        .clamp(MIN_LOOP_INTERVAL_SECS, MAX_LOOP_INTERVAL_SECS)
}

/// Small deterministic jitter (0..=10% capped at 30s) derived from loop id and
/// run count so recurring loops don't herd on exact clock boundaries.
pub fn compute_jitter_ms(loop_id: &str, interval_secs: u64, run_count: u32) -> u64 {
    let max_jitter_ms = ((interval_secs * 1000) / 10).min(30_000);
    if max_jitter_ms == 0 {
        return 0;
    }
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for b in loop_id.as_bytes() {
        hash ^= u64::from(*b);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash ^= u64::from(run_count);
    hash = hash.wrapping_mul(0x0100_0000_01b3);
    hash % (max_jitter_ms + 1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_leading_trailing_and_default_loop_syntax() {
        let a = parse_loop_args("5m check CI status").unwrap();
        assert_eq!(a.interval_secs, 300);
        assert_eq!(a.prompt, "check CI status");

        let b = parse_loop_args("30s watch deploy").unwrap();
        assert_eq!(b.interval_secs, 60);
        assert_eq!(b.prompt, "watch deploy");

        let c = parse_loop_args("check deploy every 20m").unwrap();
        assert_eq!(c.interval_secs, 1200);
        assert_eq!(c.prompt, "check deploy");

        let d = parse_loop_args("summarize PRs every 2 hours").unwrap();
        assert_eq!(d.interval_secs, 7200);
        assert_eq!(d.prompt, "summarize PRs");

        let e = parse_loop_args("check for build errors").unwrap();
        assert_eq!(e.interval_secs, DEFAULT_LOOP_INTERVAL_SECS);
        assert_eq!(e.prompt, "check for build errors");

        assert!(parse_loop_args("").is_err());
        assert!(parse_loop_args("5m   ").is_err());
    }
}
