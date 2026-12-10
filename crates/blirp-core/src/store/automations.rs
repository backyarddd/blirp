//! Local-only scheduled automations and their run history.

use super::{Result, Store, all, one};
use crate::model::{Automation, AutomationRun, AutomationRunStatus, PermissionMode, SessionStatus};
use rusqlite::{Row, params};

const IN_FLIGHT_LAUNCH_WINDOW_MS: i64 = 120_000;

fn automation_row(r: &Row<'_>) -> rusqlite::Result<Automation> {
    let perm_str: String = r.get("permission_mode")?;
    let permission_mode = perm_str
        .parse::<PermissionMode>()
        .unwrap_or(PermissionMode::AutoEdit);
    Ok(Automation {
        id: r.get("id")?,
        project_id: r.get("project_id")?,
        name: r.get("name")?,
        prompt: r.get("prompt")?,
        schedule: r.get("schedule")?,
        provider_id: r.get("provider_id")?,
        model_id: r.get("model_id")?,
        permission_mode,
        worktree: r.get::<_, i64>("worktree")? != 0,
        enabled: r.get::<_, i64>("enabled")? != 0,
        webhook_enabled: r.get::<_, i64>("webhook_enabled")? != 0,
        last_run_at: r.get("last_run_at")?,
        next_run_at: r.get("next_run_at")?,
        created_at: r.get("created_at")?,
        updated_at: r.get("updated_at")?,
    })
}

fn automation_run_row(r: &Row<'_>) -> rusqlite::Result<AutomationRun> {
    let status_str: String = r.get("status")?;
    let status = status_str
        .parse::<AutomationRunStatus>()
        .unwrap_or(AutomationRunStatus::Failed);
    Ok(AutomationRun {
        id: r.get("id")?,
        automation_id: r.get("automation_id")?,
        session_id: r.get("session_id")?,
        trigger: r.get("trigger")?,
        status,
        summary: r.get("summary")?,
        error: r.get("error")?,
        started_at: r.get("started_at")?,
        ended_at: r.get("ended_at")?,
    })
}

impl Store {
    /// List automations, optionally filtered to a single project, newest first.
    pub fn list_automations(&self, project_id: Option<&str>) -> Result<Vec<Automation>> {
        self.read(|c| match project_id {
            Some(pid) => all(
                c,
                "SELECT * FROM automations WHERE project_id = ?1 ORDER BY created_at DESC",
                params![pid],
                automation_row,
            ),
            None => all(
                c,
                "SELECT * FROM automations ORDER BY created_at DESC",
                [],
                automation_row,
            ),
        })
    }

    pub fn get_automation(&self, id: &str) -> Result<Option<Automation>> {
        self.read(|c| {
            one(
                c,
                "SELECT * FROM automations WHERE id = ?1",
                params![id],
                automation_row,
            )
        })
    }

    pub fn insert_automation(&self, a: &Automation) -> Result<()> {
        self.write(|tx| {
            tx.execute(
                "INSERT INTO automations (
                    id, project_id, name, prompt, schedule, provider_id, model_id,
                    permission_mode, worktree, enabled, webhook_enabled,
                    last_run_at, next_run_at, created_at, updated_at
                ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15)",
                params![
                    a.id,
                    a.project_id,
                    a.name,
                    a.prompt,
                    a.schedule,
                    a.provider_id,
                    a.model_id,
                    a.permission_mode.as_str(),
                    i64::from(a.worktree),
                    i64::from(a.enabled),
                    i64::from(a.webhook_enabled),
                    a.last_run_at,
                    a.next_run_at,
                    a.created_at,
                    a.updated_at,
                ],
            )?;
            Ok(())
        })
    }

    pub fn update_automation(&self, a: &Automation) -> Result<bool> {
        self.write(|tx| {
            let n = tx.execute(
                "UPDATE automations SET
                    name = ?2,
                    prompt = ?3,
                    schedule = ?4,
                    provider_id = ?5,
                    model_id = ?6,
                    permission_mode = ?7,
                    worktree = ?8,
                    enabled = ?9,
                    webhook_enabled = ?10,
                    last_run_at = ?11,
                    next_run_at = ?12,
                    updated_at = ?13
                WHERE id = ?1",
                params![
                    a.id,
                    a.name,
                    a.prompt,
                    a.schedule,
                    a.provider_id,
                    a.model_id,
                    a.permission_mode.as_str(),
                    i64::from(a.worktree),
                    i64::from(a.enabled),
                    i64::from(a.webhook_enabled),
                    a.last_run_at,
                    a.next_run_at,
                    a.updated_at,
                ],
            )?;
            Ok(n > 0)
        })
    }

    /// Delete an automation; foreign-key cascade deletes its run history.
    pub fn delete_automation(&self, id: &str) -> Result<bool> {
        self.write(|tx| {
            let n = tx.execute("DELETE FROM automations WHERE id = ?1", params![id])?;
            Ok(n > 0)
        })
    }

    pub fn list_automation_runs(
        &self,
        automation_id: &str,
        limit: i64,
    ) -> Result<Vec<AutomationRun>> {
        self.read(|c| {
            all(
                c,
                "SELECT * FROM automation_runs
                 WHERE automation_id = ?1
                 ORDER BY started_at DESC
                 LIMIT ?2",
                params![automation_id, limit],
                automation_run_row,
            )
        })
    }

    pub fn insert_automation_run(&self, run: &AutomationRun) -> Result<()> {
        self.write(|tx| {
            tx.execute(
                "INSERT INTO automation_runs (
                    id, automation_id, session_id, trigger, status, summary, error,
                    started_at, ended_at
                ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9)",
                params![
                    run.id,
                    run.automation_id,
                    run.session_id,
                    run.trigger,
                    run.status.as_str(),
                    run.summary,
                    run.error,
                    run.started_at,
                    run.ended_at,
                ],
            )?;
            Ok(())
        })
    }

    pub fn update_automation_run(
        &self,
        id: &str,
        status: AutomationRunStatus,
        session_id: Option<&str>,
        summary: Option<&str>,
        error: Option<&str>,
        ended_at: Option<i64>,
    ) -> Result<()> {
        self.write(|tx| {
            tx.execute(
                "UPDATE automation_runs
                 SET status = ?2,
                     session_id = COALESCE(?3, session_id),
                     summary = COALESCE(?4, summary),
                     error = COALESCE(?5, error),
                     ended_at = COALESCE(?6, ended_at)
                 WHERE id = ?1",
                params![id, status.as_str(), session_id, summary, error, ended_at],
            )?;
            Ok(())
        })
    }

    /// Returns true if an automation already has an active run (either a live
    /// session in `starting|working|waiting`, or an in-flight launch with
    /// `ended_at IS NULL` started within the last 2 minutes). Sessions in
    /// `idle` or `completed` reconcile to `completed`, and `failed`/`detached`
    /// or deleted sessions reconcile to `failed` automatically.
    pub fn has_running_automation_run(&self, automation_id: &str) -> Result<bool> {
        let now = crate::now_ms();
        self.write(|tx| {
            let runs = all(
                tx,
                "SELECT * FROM automation_runs
                 WHERE automation_id = ?1 AND status = 'running'
                 ORDER BY started_at DESC",
                params![automation_id],
                automation_run_row,
            )?;
            let mut active = false;
            for run in runs {
                if let Some(sid) = &run.session_id {
                    let sess: Option<(String, Option<i64>, i64)> = one(
                        tx,
                        "SELECT status, ended_at, last_activity_at FROM sessions WHERE id = ?1",
                        params![sid],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                    )?;
                    match sess {
                        Some((status_str, sess_ended_at, last_activity_at)) => {
                            match status_str.parse::<SessionStatus>().ok() {
                                Some(
                                    SessionStatus::Starting
                                    | SessionStatus::Working
                                    | SessionStatus::Waiting,
                                ) => {
                                    active = true;
                                }
                                Some(SessionStatus::Idle)
                                    if last_activity_at <= run.started_at
                                        && now.saturating_sub(run.started_at) < 15_000 =>
                                {
                                    // Newly launched harness sessions start Idle briefly before
                                    // the worker task flips them to Working on the queued prompt.
                                    active = true;
                                }
                                Some(SessionStatus::Idle | SessionStatus::Completed) => {
                                    let ended = sess_ended_at.unwrap_or(last_activity_at);
                                    tx.execute(
                                        "UPDATE automation_runs
                                         SET status = 'completed',
                                             ended_at = COALESCE(ended_at, ?2)
                                         WHERE id = ?1",
                                        params![run.id, ended],
                                    )?;
                                }
                                Some(SessionStatus::Failed | SessionStatus::Detached) | None => {
                                    let ended = sess_ended_at.unwrap_or(last_activity_at);
                                    tx.execute(
                                        "UPDATE automation_runs
                                         SET status = 'failed',
                                             error = COALESCE(error, 'session exited with error'),
                                             ended_at = COALESCE(ended_at, ?2)
                                         WHERE id = ?1",
                                        params![run.id, ended],
                                    )?;
                                }
                            }
                        }
                        None => {
                            tx.execute(
                                "UPDATE automation_runs
                                 SET status = 'failed',
                                     error = COALESCE(error, 'session no longer exists'),
                                     ended_at = COALESCE(ended_at, ?2)
                                 WHERE id = ?1",
                                params![run.id, now],
                            )?;
                        }
                    }
                } else if run.ended_at.is_none()
                    && now.saturating_sub(run.started_at) <= IN_FLIGHT_LAUNCH_WINDOW_MS
                {
                    active = true;
                } else {
                    tx.execute(
                        "UPDATE automation_runs
                         SET status = 'failed',
                             error = COALESCE(error, 'launch did not complete'),
                             ended_at = COALESCE(ended_at, ?2)
                         WHERE id = ?1",
                        params![run.id, now],
                    )?;
                }
            }
            Ok(active)
        })
    }

    /// Atomically claim all enabled automations whose `next_run_at <= now_ms`,
    /// advancing `next_run_at = compute_next(&schedule, now_ms)` (coalescing any
    /// missed ticks while the daemon was offline) and stamping `last_run_at`.
    pub fn claim_due_automations(
        &self,
        now_ms: i64,
        compute_next: impl Fn(&str, i64) -> Option<i64>,
    ) -> Result<Vec<Automation>> {
        self.write(|tx| {
            let mut due = all(
                tx,
                "SELECT * FROM automations
                 WHERE enabled = 1 AND next_run_at IS NOT NULL AND next_run_at <= ?1
                 ORDER BY next_run_at ASC",
                params![now_ms],
                automation_row,
            )?;
            for auto in &mut due {
                let next = compute_next(&auto.schedule, now_ms);
                if let Some(next_at) = next {
                    tx.execute(
                        "UPDATE automations
                         SET last_run_at = ?2, next_run_at = ?3, updated_at = ?2
                         WHERE id = ?1",
                        params![auto.id, now_ms, next_at],
                    )?;
                    auto.next_run_at = Some(next_at);
                } else {
                    tx.execute(
                        "UPDATE automations
                         SET last_run_at = ?2, enabled = 0, next_run_at = NULL, updated_at = ?2
                         WHERE id = ?1",
                        params![auto.id, now_ms],
                    )?;
                    auto.enabled = false;
                    auto.next_run_at = None;
                }
                auto.last_run_at = Some(now_ms);
                auto.updated_at = now_ms;
            }
            Ok(due)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{EngineKind, Session, SessionOrigin, SessionStatus};
    use crate::store::Change;

    fn temp_store() -> (tempfile::TempDir, Store) {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("test.db")).unwrap();
        (dir, store)
    }

    fn sample_automation(id: &str, project_id: &str, next_run_at: Option<i64>) -> Automation {
        Automation {
            id: id.into(),
            project_id: project_id.into(),
            name: format!("Auto {id}"),
            prompt: "Run checks".into(),
            schedule: "every 1h".into(),
            provider_id: None,
            model_id: None,
            permission_mode: PermissionMode::AutoEdit,
            worktree: true,
            enabled: true,
            webhook_enabled: false,
            last_run_at: None,
            next_run_at,
            created_at: 1_000,
            updated_at: 1_000,
        }
    }

    fn sample_session(id: &str, status: SessionStatus, ended_at: Option<i64>) -> Session {
        Session {
            id: id.into(),
            project_id: "proj-1".into(),
            machine_id: "mach-1".into(),
            agent: "anthropic".into(),
            agent_session_id: None,
            origin: SessionOrigin::Blirp,
            cwd: "/tmp".into(),
            title: Some("[auto] test".into()),
            status,
            branch: None,
            worktree: None,
            transcript_path: None,
            started_at: 1_000,
            ended_at,
            last_activity_at: 1_000,
            exit_code: Some(0),
            summary: None,
            distilled_through_seq: 0,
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
            permission_mode: Some(PermissionMode::AutoEdit),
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
    fn automations_crud_and_cascade_delete() {
        let (_dir, store) = temp_store();
        let mut a = sample_automation("auto-1", "proj-1", Some(5_000));
        store.insert_automation(&a).unwrap();

        let fetched = store.get_automation("auto-1").unwrap().unwrap();
        assert_eq!(fetched, a);
        assert_eq!(store.list_automations(Some("proj-1")).unwrap().len(), 1);
        assert_eq!(store.list_automations(Some("proj-2")).unwrap().len(), 0);
        assert_eq!(store.list_automations(None).unwrap().len(), 1);

        a.name = "Updated".into();
        a.webhook_enabled = true;
        a.updated_at = 2_000;
        assert!(store.update_automation(&a).unwrap());
        assert_eq!(
            store.get_automation("auto-1").unwrap().unwrap().name,
            "Updated"
        );

        let run = AutomationRun {
            id: "run-1".into(),
            automation_id: "auto-1".into(),
            session_id: None,
            trigger: "manual".into(),
            status: AutomationRunStatus::Completed,
            summary: Some("ok".into()),
            error: None,
            started_at: 2_000,
            ended_at: Some(2_500),
        };
        store.insert_automation_run(&run).unwrap();
        assert_eq!(store.list_automation_runs("auto-1", 10).unwrap().len(), 1);

        assert!(store.delete_automation("auto-1").unwrap());
        assert!(store.get_automation("auto-1").unwrap().is_none());
        assert!(store.list_automation_runs("auto-1", 10).unwrap().is_empty());
    }

    #[test]
    fn automations_claim_due_coalesces_missed_ticks() {
        let (_dir, store) = temp_store();
        let due = sample_automation("a-due", "proj-1", Some(1_000));
        let future = sample_automation("a-future", "proj-1", Some(99_000));
        let mut disabled = sample_automation("a-disabled", "proj-1", Some(1_000));
        disabled.enabled = false;

        store.insert_automation(&due).unwrap();
        store.insert_automation(&future).unwrap();
        store.insert_automation(&disabled).unwrap();

        let now = 50_000;
        let claimed = store
            .claim_due_automations(now, |_sched, t| Some(t + 3_600_000))
            .unwrap();
        assert_eq!(claimed.len(), 1);
        assert_eq!(claimed[0].id, "a-due");
        assert_eq!(claimed[0].last_run_at, Some(now));
        assert_eq!(claimed[0].next_run_at, Some(now + 3_600_000));

        // Second claim at same timestamp returns nothing (no catch-up storm).
        let second = store
            .claim_due_automations(now, |_sched, t| Some(t + 3_600_000))
            .unwrap();
        assert!(second.is_empty());
    }

    #[test]
    fn automations_has_running_run_checks_session_and_reconciles_orphans() {
        let (_dir, store) = temp_store();
        let a = sample_automation("auto-run", "proj-1", Some(10_000));
        store.insert_automation(&a).unwrap();

        // Live session -> true
        store
            .apply(Change::Session(sample_session(
                "sess-live",
                SessionStatus::Working,
                None,
            )))
            .unwrap();
        store
            .insert_automation_run(&AutomationRun {
                id: "run-live".into(),
                automation_id: "auto-run".into(),
                session_id: Some("sess-live".into()),
                trigger: "schedule".into(),
                status: AutomationRunStatus::Running,
                summary: None,
                error: None,
                started_at: crate::now_ms(),
                ended_at: None,
            })
            .unwrap();
        assert!(store.has_running_automation_run("auto-run").unwrap());

        // End session -> false, and run reconciled to Completed
        store
            .apply(Change::Session(sample_session(
                "sess-live",
                SessionStatus::Completed,
                Some(crate::now_ms()),
            )))
            .unwrap();
        assert!(!store.has_running_automation_run("auto-run").unwrap());
        let runs = store.list_automation_runs("auto-run", 10).unwrap();
        assert_eq!(runs[0].status, AutomationRunStatus::Completed);
        assert!(runs[0].ended_at.is_some());

        // Recent in-flight launch without session_id -> true
        store
            .insert_automation_run(&AutomationRun {
                id: "run-inflight".into(),
                automation_id: "auto-run".into(),
                session_id: None,
                trigger: "manual".into(),
                status: AutomationRunStatus::Running,
                summary: None,
                error: None,
                started_at: crate::now_ms(),
                ended_at: None,
            })
            .unwrap();
        assert!(store.has_running_automation_run("auto-run").unwrap());

        // Stale in-flight launch older than 2 min -> reconciled to Failed
        store
            .update_automation_run(
                "run-inflight",
                AutomationRunStatus::Completed,
                None,
                None,
                None,
                Some(crate::now_ms()),
            )
            .unwrap();
        store
            .insert_automation_run(&AutomationRun {
                id: "run-stale".into(),
                automation_id: "auto-run".into(),
                session_id: None,
                trigger: "manual".into(),
                status: AutomationRunStatus::Running,
                summary: None,
                error: None,
                started_at: crate::now_ms() - 300_000,
                ended_at: None,
            })
            .unwrap();
        assert!(!store.has_running_automation_run("auto-run").unwrap());
        let runs = store.list_automation_runs("auto-run", 10).unwrap();
        let stale = runs.iter().find(|r| r.id == "run-stale").unwrap();
        assert_eq!(stale.status, AutomationRunStatus::Failed);
    }

    #[test]
    fn automations_idle_session_reconciles_as_completed_and_unblocks() {
        let (_dir, store) = temp_store();
        let a = sample_automation("auto-idle", "proj-1", Some(10_000));
        store.insert_automation(&a).unwrap();

        let mut sess = sample_session("sess-idle", SessionStatus::Working, None);
        sess.last_activity_at = 42_000;
        store.apply(Change::Session(sess.clone())).unwrap();
        store
            .insert_automation_run(&AutomationRun {
                id: "run-idle".into(),
                automation_id: "auto-idle".into(),
                session_id: Some("sess-idle".into()),
                trigger: "schedule".into(),
                status: AutomationRunStatus::Running,
                summary: None,
                error: None,
                started_at: 10_000,
                ended_at: None,
            })
            .unwrap();
        assert!(store.has_running_automation_run("auto-idle").unwrap());

        // Transitioning to Idle reconciles the run to Completed using last_activity_at.
        sess.status = SessionStatus::Idle;
        sess.ended_at = None;
        sess.last_activity_at = 55_000;
        store.apply(Change::Session(sess)).unwrap();

        assert!(!store.has_running_automation_run("auto-idle").unwrap());
        let runs = store.list_automation_runs("auto-idle", 10).unwrap();
        assert_eq!(runs[0].status, AutomationRunStatus::Completed);
        assert_eq!(runs[0].ended_at, Some(55_000));

        // Detached session reconciles to Failed and does not block.
        let detached = sample_session("sess-det", SessionStatus::Detached, None);
        store.apply(Change::Session(detached)).unwrap();
        store
            .insert_automation_run(&AutomationRun {
                id: "run-det".into(),
                automation_id: "auto-idle".into(),
                session_id: Some("sess-det".into()),
                trigger: "schedule".into(),
                status: AutomationRunStatus::Running,
                summary: None,
                error: None,
                started_at: 60_000,
                ended_at: None,
            })
            .unwrap();
        assert!(!store.has_running_automation_run("auto-idle").unwrap());
        let runs = store.list_automation_runs("auto-idle", 10).unwrap();
        let det_run = runs.iter().find(|r| r.id == "run-det").unwrap();
        assert_eq!(det_run.status, AutomationRunStatus::Failed);
    }

    #[test]
    fn automations_claim_due_disables_when_compute_next_is_none() {
        let (_dir, store) = temp_store();
        let due = sample_automation("a-unsched", "proj-1", Some(1_000));
        store.insert_automation(&due).unwrap();

        let claimed = store.claim_due_automations(50_000, |_, _| None).unwrap();
        assert_eq!(claimed.len(), 1);
        assert!(!claimed[0].enabled);
        assert_eq!(claimed[0].next_run_at, None);

        let stored = store.get_automation("a-unsched").unwrap().unwrap();
        assert!(!stored.enabled);
        assert_eq!(stored.next_run_at, None);
        assert_eq!(stored.updated_at, 50_000);
    }
}
