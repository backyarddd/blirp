//! Agent-facing session control CLI commands (`blirp sessions new|prompt|read|wait|approve`,
//! `blirp events`) and shared wait/ID validation helpers used by MCP control tools.

use super::Client;
use anyhow::{Context as _, bail};
use blirp_core::model::{
    ApprovalDecision, Event, EventKind, EventsPage, LaunchSession, PermissionMode, Session,
    SessionDetail, SessionStatus, SessionsPage,
};
use reqwest::Method;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::process::ExitCode;
use std::str::FromStr;
use std::time::{Duration, Instant};

/// Exit code used on timeout (matches GNU `timeout`).
pub const TIMEOUT_EXIT_CODE: u8 = 124;

/// Validate that a session id matches `^[A-Za-z0-9_-]+$` before building any API URL.
pub(crate) fn validate_session_id(id: &str) -> Result<&str, String> {
    if !id.is_empty()
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        Ok(id)
    } else {
        Err(format!(
            "invalid session_id {id:?}; expected non-empty [A-Za-z0-9_-]+"
        ))
    }
}

/// Target state for `blirp sessions wait` and `session_wait`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WaitTarget {
    Idle,
    Waiting,
    Ended,
}

impl FromStr for WaitTarget {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim() {
            "idle" => Ok(Self::Idle),
            "waiting" => Ok(Self::Waiting),
            "ended" => Ok(Self::Ended),
            other => bail!("invalid wait target {other:?}; expected idle, waiting, or ended"),
        }
    }
}

/// Result of evaluating a single poll snapshot against a wait condition.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WaitOutcome {
    KeepWaiting,
    Matched { ended: bool },
}

/// Pure wait-condition evaluator shared by CLI and MCP.
///
/// Rejects unknown or empty status strings rather than treating them as ended.
/// A session is considered genuinely ended only when its status is one of
/// `completed`, `failed`, or `detached` AND `ended_at` is `Some(_)`.
///
/// When `after_seq` is set, requires evidence that the turn actually executed
/// past `after_seq`: either a non-`User` event with `seq > after_seq`, or
/// `saw_working == true` (the poller observed a non-target live status such as
/// `working` or `starting`), or a genuinely ended session.
pub(crate) fn evaluate_wait(
    target: WaitTarget,
    status: &str,
    ended_at: Option<i64>,
    latest_event: Option<(i64, EventKind)>,
    after_seq: Option<i64>,
    saw_working: bool,
) -> anyhow::Result<WaitOutcome> {
    let parsed: SessionStatus = status
        .trim()
        .parse()
        .map_err(|_| anyhow::anyhow!("unknown session status {status:?}"))?;

    let is_ended = matches!(
        parsed,
        SessionStatus::Completed | SessionStatus::Failed | SessionStatus::Detached
    ) && ended_at.is_some();

    if is_ended {
        return Ok(WaitOutcome::Matched { ended: true });
    }
    if target == WaitTarget::Ended {
        return Ok(WaitOutcome::KeepWaiting);
    }

    if let Some(baseline) = after_seq {
        let has_non_user_after_baseline =
            latest_event.is_some_and(|(seq, kind)| seq > baseline && kind != EventKind::User);
        if !has_non_user_after_baseline && !saw_working {
            return Ok(WaitOutcome::KeepWaiting);
        }
    }

    let matched = match target {
        WaitTarget::Idle => parsed == SessionStatus::Idle,
        WaitTarget::Waiting => parsed == SessionStatus::Waiting,
        WaitTarget::Ended => false,
    };
    if matched {
        Ok(WaitOutcome::Matched { ended: false })
    } else {
        Ok(WaitOutcome::KeepWaiting)
    }
}

pub(crate) struct NewSessionArgs {
    pub project: Option<String>,
    pub cwd: Option<PathBuf>,
    pub agent: Option<String>,
    pub provider: Option<String>,
    pub model: Option<String>,
    pub mode: Option<String>,
    pub prompt: Option<String>,
    pub worktree: bool,
    pub machine: Option<String>,
    pub json: bool,
}

pub(crate) async fn new_session(client: &Client, args: NewSessionArgs) -> anyhow::Result<ExitCode> {
    let permission_mode = match args.mode.as_deref() {
        Some(m) => Some(m.parse::<PermissionMode>().map_err(|_| {
            anyhow::anyhow!(
                "invalid permission mode {m:?} (expected plan, ask, auto_edit, or bypass)"
            )
        })?),
        None => None,
    };

    let cwd = match (args.project.as_ref(), args.cwd) {
        (_, Some(dir)) => {
            let abs = dunce::canonicalize(&dir).unwrap_or(dir);
            Some(abs.display().to_string())
        }
        (None, None) => {
            let cur = std::env::current_dir().context("determine current directory")?;
            Some(cur.display().to_string())
        }
        (Some(_), None) => None,
    };

    let agent = match (args.agent, args.provider.as_ref(), args.model.as_ref()) {
        (Some(a), _, _) => a,
        (None, Some(_), _) | (None, None, Some(_)) => String::new(),
        (None, None, None) => "claude".to_string(),
    };

    let body = LaunchSession {
        project_id: args.project,
        cwd,
        agent,
        provider_id: args.provider,
        model_id: args.model,
        permission_mode,
        prompt: args.prompt,
        worktree: args.worktree.then_some(true),
        machine: args.machine,
        ..Default::default()
    };

    let resp = client
        .send(
            Method::POST,
            "/api/sessions",
            Some(serde_json::to_value(&body)?),
        )
        .await?;
    let session: Session = resp.json().await?;
    if args.json {
        println!("{}", serde_json::to_string_pretty(&session)?);
    } else {
        println!(
            "{}  {}  {}  {}",
            session.id, session.status, session.agent, session.cwd
        );
    }
    Ok(ExitCode::SUCCESS)
}

async fn latest_event(client: &Client, id: &str) -> anyhow::Result<Option<(i64, EventKind)>> {
    let path = format!("/api/sessions/{id}/events?tail=1");
    let page: EventsPage = client.get(&path).await?;
    Ok(page.items.last().map(|e| (e.seq, e.kind)))
}

async fn latest_seq(client: &Client, id: &str) -> anyhow::Result<Option<i64>> {
    Ok(latest_event(client, id).await?.map(|(seq, _)| seq))
}

async fn poll_wait<F, Fut>(
    target: WaitTarget,
    timeout: Duration,
    after_seq: Option<i64>,
    poll_interval: Duration,
    mut fetch: F,
) -> anyhow::Result<Option<(Session, Option<i64>)>>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = anyhow::Result<(Session, Option<(i64, EventKind)>)>>,
{
    let deadline = Instant::now() + timeout;
    let mut saw_working = false;
    loop {
        let (session, latest) = fetch().await?;
        if matches!(
            session.status,
            SessionStatus::Working | SessionStatus::Starting
        ) {
            saw_working = true;
        }
        let outcome = evaluate_wait(
            target,
            session.status.as_str(),
            session.ended_at,
            latest,
            after_seq,
            saw_working,
        )?;
        if matches!(outcome, WaitOutcome::Matched { .. }) {
            return Ok(Some((session, latest.map(|(seq, _)| seq))));
        }
        let now = Instant::now();
        if now >= deadline {
            return Ok(None);
        }
        let remaining = deadline.saturating_duration_since(now);
        tokio::time::sleep(poll_interval.min(remaining)).await;
    }
}

async fn wait_for_session(
    client: &Client,
    id: &str,
    target: WaitTarget,
    timeout: Duration,
    after_seq: Option<i64>,
) -> anyhow::Result<Option<(Session, Option<i64>)>> {
    poll_wait(
        target,
        timeout,
        after_seq,
        Duration::from_millis(500),
        || async {
            // Read tail events BEFORE session status so we never pair a stale
            // pre-turn Idle status with an event written after the turn started.
            let latest = if after_seq.is_some() {
                latest_event(client, id).await?
            } else {
                None
            };
            let detail: SessionDetail = client.get(&format!("/api/sessions/{id}")).await?;
            Ok((detail.session, latest))
        },
    )
    .await
}

pub(crate) struct PromptSessionArgs {
    pub id: String,
    pub text: String,
    pub wait: bool,
    pub until: String,
    pub timeout: u64,
    pub json: bool,
}

pub(crate) async fn prompt_session(
    client: &Client,
    args: PromptSessionArgs,
) -> anyhow::Result<ExitCode> {
    let id = validate_session_id(&args.id).map_err(|e| anyhow::anyhow!(e))?;
    let target = if args.wait {
        Some(args.until.parse::<WaitTarget>()?)
    } else {
        None
    };

    // Snapshot the true latest seq BEFORE sending the prompt so --wait is race-free.
    let baseline_seq = if args.wait {
        Some(latest_seq(client, id).await?.unwrap_or(-1))
    } else {
        None
    };

    let path = format!("/api/sessions/{id}/prompt");
    client
        .send(
            Method::POST,
            &path,
            Some(serde_json::json!({ "prompt": args.text })),
        )
        .await?;

    if let (Some(target), Some(baseline)) = (target, baseline_seq) {
        let result = wait_for_session(
            client,
            id,
            target,
            Duration::from_secs(args.timeout.max(1)),
            Some(baseline),
        )
        .await?;
        let Some((session, seq)) = result else {
            eprintln!("error: timed out waiting for session {id}");
            return Ok(ExitCode::from(TIMEOUT_EXIT_CODE));
        };
        if args.json {
            println!(
                "{}",
                serde_json::to_string_pretty(&serde_json::json!({
                    "session": session,
                    "baseline_seq": baseline,
                    "latest_seq": seq,
                }))?
            );
        } else {
            println!(
                "{}  {}  seq={}",
                session.id,
                session.status,
                seq.map_or_else(|| "-".to_string(), |s| s.to_string())
            );
        }
        return Ok(ExitCode::SUCCESS);
    }

    if args.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "session_id": id,
                "accepted": true,
            }))?
        );
    } else {
        println!("Prompt sent to {id}");
    }
    Ok(ExitCode::SUCCESS)
}

pub(crate) async fn read_session(
    client: &Client,
    id: &str,
    last: u32,
    after: Option<i64>,
    json: bool,
) -> anyhow::Result<ExitCode> {
    let id = validate_session_id(id).map_err(|e| anyhow::anyhow!(e))?;
    let clamped = last.clamp(1, 500);
    let path = match after {
        Some(seq) => format!("/api/sessions/{id}/events?after={seq}&limit={clamped}"),
        None => format!("/api/sessions/{id}/events?tail={clamped}"),
    };
    let page: EventsPage = client.get(&path).await?;
    if json {
        println!("{}", serde_json::to_string_pretty(&page)?);
        return Ok(ExitCode::SUCCESS);
    }
    if page.items.is_empty() {
        println!("(no events)");
        return Ok(ExitCode::SUCCESS);
    }
    for e in &page.items {
        println!("[{} {}] {}", e.seq, e.kind, e.text.trim_end());
    }
    Ok(ExitCode::SUCCESS)
}

pub(crate) async fn wait_session(
    client: &Client,
    id: &str,
    until: &str,
    timeout: u64,
    after_seq: Option<i64>,
    json: bool,
) -> anyhow::Result<ExitCode> {
    let id = validate_session_id(id).map_err(|e| anyhow::anyhow!(e))?;
    let target: WaitTarget = until.parse()?;
    let result = wait_for_session(
        client,
        id,
        target,
        Duration::from_secs(timeout.max(1)),
        after_seq,
    )
    .await?;
    let Some((session, seq)) = result else {
        eprintln!("error: timed out waiting for session {id}");
        return Ok(ExitCode::from(TIMEOUT_EXIT_CODE));
    };
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "session": session,
                "latest_seq": seq,
            }))?
        );
    } else {
        println!("{}  {}", session.id, session.status);
    }
    Ok(ExitCode::SUCCESS)
}

pub(crate) async fn approve_session(
    client: &Client,
    id: &str,
    request_id: &str,
    decision: &str,
    message: Option<String>,
) -> anyhow::Result<ExitCode> {
    let id = validate_session_id(id).map_err(|e| anyhow::anyhow!(e))?;
    let rid = request_id.trim();
    if rid.is_empty() {
        bail!("request_id must not be empty");
    }
    let parsed_decision = match decision.trim() {
        "allow" | "allow_once" => ApprovalDecision::AllowOnce,
        "allow_session" => ApprovalDecision::AllowSession,
        "allow_project" => ApprovalDecision::AllowProject,
        "deny" => ApprovalDecision::Deny,
        other => bail!(
            "invalid decision {other:?}; expected allow, deny, allow_once, allow_session, or allow_project"
        ),
    };

    let mut url = reqwest::Url::parse("http://blirp.local/")?;
    url.path_segments_mut()
        .map_err(|()| anyhow::anyhow!("building approval path"))?
        .extend(["api", "sessions", id, "approvals", rid]);

    client
        .send(
            Method::POST,
            url.path(),
            Some(serde_json::json!({
                "decision": parsed_decision,
                "message": message,
            })),
        )
        .await?;
    println!("Resolved approval {rid} on {id}: {parsed_decision}");
    Ok(ExitCode::SUCCESS)
}

async fn list_all_sessions(client: &Client) -> anyhow::Result<Vec<Session>> {
    let mut all = Vec::new();
    let mut cursor: Option<String> = None;
    loop {
        let mut url = reqwest::Url::parse("http://blirp.local/api/sessions")?;
        {
            let mut pairs = url.query_pairs_mut();
            pairs.append_pair("include_children", "true");
            pairs.append_pair("limit", "100");
            if let Some(c) = &cursor {
                pairs.append_pair("cursor", c);
            }
        }
        let path = format!("{}?{}", url.path(), url.query().unwrap_or_default());
        let page: SessionsPage = client.get(&path).await?;
        all.extend(page.items);
        match page.next_cursor {
            Some(next) if !next.is_empty() => cursor = Some(next),
            _ => break,
        }
    }
    Ok(all)
}

fn print_event(e: &Event, json: bool) -> anyhow::Result<()> {
    if json {
        println!("{}", serde_json::to_string(e)?);
    } else {
        println!(
            "[{} #{} {}] {}",
            e.session_id,
            e.seq,
            e.kind,
            e.text.trim_end()
        );
    }
    Ok(())
}

fn should_poll_followed_session(
    session: &Session,
    cursors: &HashMap<String, i64>,
    last_activity_seen: &HashMap<String, i64>,
) -> bool {
    if !cursors.contains_key(&session.id) || session.status.is_live() {
        return true;
    }
    last_activity_seen
        .get(&session.id)
        .is_none_or(|&prev| session.last_activity_at > prev)
}

fn record_seed_result(
    sid: &str,
    result: anyhow::Result<Option<i64>>,
    cursors: &mut HashMap<String, i64>,
    pending_seed: &mut HashSet<String>,
) -> bool {
    match result {
        Ok(Some(seq)) => {
            cursors.insert(sid.to_string(), seq);
            pending_seed.remove(sid);
            true
        }
        Ok(None) => {
            cursors.insert(sid.to_string(), -1);
            pending_seed.remove(sid);
            true
        }
        Err(e) => {
            eprintln!("warning: failed to seed cursor for session {sid} ({e:#}); will retry");
            pending_seed.insert(sid.to_string());
            false
        }
    }
}

pub(crate) async fn events(
    client: &Client,
    follow: bool,
    session_filter: Option<String>,
    json: bool,
) -> anyhow::Result<ExitCode> {
    if let Some(ref sid) = session_filter {
        validate_session_id(sid).map_err(|e| anyhow::anyhow!(e))?;
    }

    if !follow {
        let ids: Vec<String> = match session_filter {
            Some(sid) => vec![sid],
            None => list_all_sessions(client)
                .await?
                .into_iter()
                .map(|s| s.id)
                .collect(),
        };
        let mut collected: Vec<Event> = Vec::new();
        for sid in ids {
            let page: EventsPage = client
                .get(&format!("/api/sessions/{sid}/events?tail=20"))
                .await?;
            collected.extend(page.items);
        }
        collected.sort_by_key(|e| (e.ts, e.seq));
        for e in &collected {
            print_event(e, json)?;
        }
        return Ok(ExitCode::SUCCESS);
    }

    // Seed cursors at ?tail=1 so --follow streams only NEW events without history flood.
    // Sessions whose initial seed fails stay in `pending_seed` and are retried before
    // any events are ever fetched for them (never coerced to -1, which would replay history).
    let mut cursors: HashMap<String, i64> = HashMap::new();
    let mut pending_seed: HashSet<String> = HashSet::new();
    let mut last_activity_seen: HashMap<String, i64> = HashMap::new();

    match &session_filter {
        Some(sid) => {
            let res = latest_seq(client, sid).await;
            record_seed_result(sid, res, &mut cursors, &mut pending_seed);
        }
        None => {
            for s in list_all_sessions(client).await? {
                last_activity_seen.insert(s.id.clone(), s.last_activity_at);
                let res = latest_seq(client, &s.id).await;
                record_seed_result(&s.id, res, &mut cursors, &mut pending_seed);
            }
        }
    }

    let mut backoff = Duration::from_secs(1);
    let max_backoff = Duration::from_secs(15);

    loop {
        let poll_res: anyhow::Result<()> = async {
            if let Some(ref sid) = session_filter {
                if pending_seed.contains(sid) {
                    let seq = latest_seq(client, sid).await?;
                    cursors.insert(sid.clone(), seq.unwrap_or(-1));
                    pending_seed.remove(sid);
                    return Ok(());
                }
                let cursor = *cursors.entry(sid.clone()).or_insert(-1);
                let page: EventsPage = client
                    .get(&format!(
                        "/api/sessions/{sid}/events?after={cursor}&limit=200"
                    ))
                    .await?;
                if let Some(last) = page.items.last() {
                    cursors.insert(sid.clone(), last.seq);
                }
                for e in &page.items {
                    print_event(e, json)?;
                }
                return Ok(());
            }

            let sessions = list_all_sessions(client).await?;
            for s in sessions {
                if pending_seed.contains(&s.id) {
                    let res = latest_seq(client, &s.id).await;
                    if record_seed_result(&s.id, res, &mut cursors, &mut pending_seed) {
                        last_activity_seen.insert(s.id.clone(), s.last_activity_at);
                    }
                    continue;
                }
                if !should_poll_followed_session(&s, &cursors, &last_activity_seen) {
                    continue;
                }
                // Newly discovered sessions after startup start at -1 so none of their events are missed.
                let cursor = *cursors.entry(s.id.clone()).or_insert(-1);
                let page: EventsPage = match client
                    .get(&format!(
                        "/api/sessions/{}/events?after={cursor}&limit=200",
                        s.id
                    ))
                    .await
                {
                    Ok(p) => p,
                    Err(e) => {
                        eprintln!(
                            "warning: failed to fetch events for session {} ({e:#}); skipping",
                            s.id
                        );
                        continue;
                    }
                };
                last_activity_seen.insert(s.id.clone(), s.last_activity_at);
                if let Some(last) = page.items.last() {
                    cursors.insert(s.id.clone(), last.seq);
                }
                for e in &page.items {
                    print_event(e, json)?;
                }
            }
            Ok(())
        }
        .await;

        let sleep_dur = match poll_res {
            Ok(()) => {
                backoff = Duration::from_secs(1);
                Duration::from_millis(500)
            }
            Err(e) => {
                eprintln!(
                    "warning: events poll failed ({e:#}); retrying in {}s",
                    backoff.as_secs()
                );
                let wait = backoff;
                backoff = (backoff * 2).min(max_backoff);
                wait
            }
        };

        tokio::select! {
            _ = tokio::time::sleep(sleep_dur) => {}
            _ = tokio::signal::ctrl_c() => {
                return Ok(ExitCode::SUCCESS);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]
    use super::*;
    use blirp_core::model::{EngineKind, SessionOrigin};

    fn dummy_session(status: SessionStatus, ended_at: Option<i64>) -> Session {
        Session {
            id: "s1".into(),
            project_id: "p1".into(),
            machine_id: "m1".into(),
            agent: "claude".into(),
            agent_session_id: None,
            origin: SessionOrigin::Blirp,
            cwd: "/tmp".into(),
            title: None,
            status,
            branch: None,
            worktree: None,
            transcript_path: None,
            started_at: 1000,
            ended_at,
            last_activity_at: 1000,
            exit_code: None,
            summary: None,
            distilled_through_seq: blirp_core::model::NOT_DISTILLED,
            tokens_in: 0,
            tokens_out: 0,
            cost_usd: 0.0,
            parent_session_id: None,
            stopped_by_user: false,
            title_updated_at: 0,
            project_updated_at: 0,
            compacted_at: None,
            context_near_full_at: None,
            engine_kind: EngineKind::Native,
            provider_id: None,
            model_id: None,
            effort: None,
            permission_mode: None,
            context_used: 0,
            context_limit: 0,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
            spawned_by_tool_call_id: None,
            agent_type: None,
            code_mode: false,
        }
    }

    #[test]
    fn validate_session_id_accepts_safe_ids_and_rejects_traversal() {
        assert_eq!(validate_session_id("abc_123-XYZ").unwrap(), "abc_123-XYZ");
        assert!(validate_session_id("").is_err());
        assert!(validate_session_id("..").is_err());
        assert!(validate_session_id("a/b").is_err());
        assert!(validate_session_id("a?b=1").is_err());
    }

    #[test]
    fn wait_target_rejects_unknown_strings() {
        assert_eq!("idle".parse::<WaitTarget>().unwrap(), WaitTarget::Idle);
        assert_eq!(
            "waiting".parse::<WaitTarget>().unwrap(),
            WaitTarget::Waiting
        );
        assert_eq!("ended".parse::<WaitTarget>().unwrap(), WaitTarget::Ended);
        assert!("bogus".parse::<WaitTarget>().is_err());
        assert!("".parse::<WaitTarget>().is_err());
    }

    #[test]
    fn evaluate_wait_rejects_unknown_or_empty_status() {
        assert!(evaluate_wait(WaitTarget::Ended, "", Some(1234), None, None, false).is_err());
        assert!(
            evaluate_wait(
                WaitTarget::Idle,
                "mystery",
                None,
                Some((5, EventKind::Assistant)),
                None,
                false,
            )
            .is_err()
        );
    }

    #[test]
    fn evaluate_wait_enforces_after_seq_and_genuinely_ended() {
        // Without new events beyond after_seq, idle does not match yet.
        assert_eq!(
            evaluate_wait(
                WaitTarget::Idle,
                "idle",
                None,
                Some((10, EventKind::Assistant)),
                Some(10),
                false,
            )
            .unwrap(),
            WaitOutcome::KeepWaiting
        );
        // A User prompt event at baseline+1 alone (with saw_working=false) must NOT match Idle.
        assert_eq!(
            evaluate_wait(
                WaitTarget::Idle,
                "idle",
                None,
                Some((11, EventKind::User)),
                Some(10),
                false,
            )
            .unwrap(),
            WaitOutcome::KeepWaiting
        );
        // Once a non-User event arrives at baseline+2, idle matches.
        assert_eq!(
            evaluate_wait(
                WaitTarget::Idle,
                "idle",
                None,
                Some((12, EventKind::Assistant)),
                Some(10),
                false,
            )
            .unwrap(),
            WaitOutcome::Matched { ended: false }
        );
        // Or if the poller observed Working/Starting, returning to Idle matches even if newest event is User.
        assert_eq!(
            evaluate_wait(
                WaitTarget::Idle,
                "idle",
                None,
                Some((11, EventKind::User)),
                Some(10),
                true,
            )
            .unwrap(),
            WaitOutcome::Matched { ended: false }
        );
        // Waiting target matches waiting when a non-User event arrived after baseline.
        assert_eq!(
            evaluate_wait(
                WaitTarget::Waiting,
                "waiting",
                None,
                Some((12, EventKind::ToolCall)),
                Some(10),
                false,
            )
            .unwrap(),
            WaitOutcome::Matched { ended: false }
        );
        // Completed WITHOUT ended_at is not treated as genuinely ended.
        assert_eq!(
            evaluate_wait(
                WaitTarget::Ended,
                "completed",
                None,
                Some((10, EventKind::Assistant)),
                Some(10),
                false,
            )
            .unwrap(),
            WaitOutcome::KeepWaiting
        );
        // Completed WITH ended_at immediately finishes even if seq didn't advance.
        assert_eq!(
            evaluate_wait(
                WaitTarget::Idle,
                "completed",
                Some(2000),
                Some((10, EventKind::User)),
                Some(10),
                false,
            )
            .unwrap(),
            WaitOutcome::Matched { ended: true }
        );
        assert_eq!(
            evaluate_wait(WaitTarget::Ended, "failed", Some(2000), None, None, false).unwrap(),
            WaitOutcome::Matched { ended: true }
        );
        assert_eq!(
            evaluate_wait(WaitTarget::Ended, "detached", Some(2000), None, None, false).unwrap(),
            WaitOutcome::Matched { ended: true }
        );
    }

    #[tokio::test]
    async fn poll_wait_times_out_when_condition_never_met() {
        let res = poll_wait(
            WaitTarget::Idle,
            Duration::from_millis(60),
            Some(5),
            Duration::from_millis(15),
            || async {
                Ok((
                    dummy_session(SessionStatus::Working, None),
                    Some((5, EventKind::Assistant)),
                ))
            },
        )
        .await
        .unwrap();
        assert!(res.is_none());
    }

    #[tokio::test]
    async fn poll_wait_ignores_user_prompt_event_and_matches_after_turn_runs() {
        let polls = std::sync::Arc::new(std::sync::atomic::AtomicI64::new(0));
        let p2 = polls.clone();
        let res = poll_wait(
            WaitTarget::Idle,
            Duration::from_secs(2),
            Some(5),
            Duration::from_millis(10),
            move || {
                let n = p2.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                async move {
                    match n {
                        // Stale Idle with baseline event
                        0 => Ok((
                            dummy_session(SessionStatus::Idle, None),
                            Some((5, EventKind::Assistant)),
                        )),
                        // User prompt written at seq=6 while status is still Idle -> must keep waiting!
                        1 => Ok((
                            dummy_session(SessionStatus::Idle, None),
                            Some((6, EventKind::User)),
                        )),
                        // Assistant response arrives at seq=7 and session is Idle -> match!
                        _ => Ok((
                            dummy_session(SessionStatus::Idle, None),
                            Some((7, EventKind::Assistant)),
                        )),
                    }
                }
            },
        )
        .await
        .unwrap();
        let (session, seq) = res.unwrap();
        assert_eq!(session.status, SessionStatus::Idle);
        assert_eq!(seq, Some(7));
    }

    #[test]
    fn follow_helpers_skip_unchanged_historical_sessions_and_defer_failed_seeds() {
        let mut cursors = HashMap::new();
        let mut pending = HashSet::new();
        let mut activity = HashMap::new();

        // Failed seed must NOT insert -1 into cursors; it stays in pending_seed.
        assert!(!record_seed_result(
            "s1",
            Err(anyhow::anyhow!("boom")),
            &mut cursors,
            &mut pending
        ));
        assert!(!cursors.contains_key("s1"));
        assert!(pending.contains("s1"));

        // Successful empty seed inserts -1 and clears pending_seed.
        assert!(record_seed_result(
            "s1",
            Ok(None),
            &mut cursors,
            &mut pending
        ));
        assert_eq!(cursors.get("s1"), Some(&-1));
        assert!(!pending.contains("s1"));

        // Historical completed session with unchanged last_activity_at is skipped.
        let mut done = dummy_session(SessionStatus::Completed, Some(2000));
        done.last_activity_at = 1500;
        activity.insert("s1".to_string(), 1500);
        assert!(!should_poll_followed_session(&done, &cursors, &activity));

        // If its last_activity_at increases, it is polled.
        done.last_activity_at = 1600;
        assert!(should_poll_followed_session(&done, &cursors, &activity));

        // Live sessions are always polled.
        let live = dummy_session(SessionStatus::Working, None);
        assert!(should_poll_followed_session(&live, &cursors, &activity));
    }
}
