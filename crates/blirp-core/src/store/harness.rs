//! Local-only SQLite persistence for native/runtime harness turns, live
//! events, file checkpoints, task boards, and permission allowlists (V21/V22).
//!
//! None of these tables enter `outbox` or `hub_log`: exact provider blobs
//! (thinking signatures, encrypted reasoning content, raw pre-edit file bytes)
//! stay local to the machine running the session, while human-readable redacted
//! summaries replicate through `events`.

use super::sessions::IS_CHILD;
use super::{Result, Store, all, one};
use crate::model::{
    BoardItem, HarnessCheckpoint, HarnessEvent, ProviderUsageSummary, SequencedHarnessEvent,
};
use rusqlite::params;

/// One persisted canonical turn row for exact provider replay.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredTurn {
    pub session_id: String,
    pub turn_seq: i64,
    pub segment_id: String,
    pub engine_kind: String,
    pub provider_id: String,
    pub model_id: String,
    pub role: String,
    pub canonical_json: String,
    pub created_at: i64,
}

/// One persisted pre-edit file checkpoint for instant revert.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredCheckpoint {
    pub id: String,
    pub session_id: String,
    pub turn_seq: i64,
    pub path: String,
    pub pre_hash: Option<String>,
    pub pre_blob: Option<Vec<u8>>,
    pub post_hash: Option<String>,
    pub created_at: i64,
}

impl StoredCheckpoint {
    pub fn to_summary(&self) -> HarnessCheckpoint {
        HarnessCheckpoint {
            id: self.id.clone(),
            session_id: self.session_id.clone(),
            turn_seq: self.turn_seq,
            path: self.path.clone(),
            created_at: self.created_at,
            existed_before: self.pre_blob.is_some(),
        }
    }
}

impl Store {
    /// Next sequential `events.seq` for `session_id` (0 when none exist yet).
    pub fn next_event_seq(&self, session_id: &str) -> Result<i64> {
        self.read(|c| {
            let max: Option<i64> = c.query_row(
                "SELECT MAX(seq) FROM events WHERE session_id = ?1",
                params![session_id],
                |r| r.get(0),
            )?;
            Ok(max.map_or(0, |m| m + 1))
        })
    }

    /// Append a canonical turn for `session_id`, returning its assigned `turn_seq`.
    pub fn append_harness_turn(&self, turn: &StoredTurn) -> Result<i64> {
        self.write(|tx| {
            let seq = if turn.turn_seq >= 0 {
                turn.turn_seq
            } else {
                let max: Option<i64> = tx.query_row(
                    "SELECT MAX(turn_seq) FROM harness_turns WHERE session_id = ?1",
                    params![turn.session_id],
                    |r| r.get(0),
                )?;
                max.map_or(0, |m| m + 1)
            };
            tx.execute(
                "INSERT INTO harness_turns(session_id, turn_seq, segment_id, engine_kind,
                    provider_id, model_id, role, canonical_json, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
                 ON CONFLICT(session_id, turn_seq) DO UPDATE SET
                    canonical_json = excluded.canonical_json,
                    model_id = excluded.model_id,
                    provider_id = excluded.provider_id",
                params![
                    turn.session_id,
                    seq,
                    turn.segment_id,
                    turn.engine_kind,
                    turn.provider_id,
                    turn.model_id,
                    turn.role,
                    turn.canonical_json,
                    turn.created_at,
                ],
            )?;
            Ok(seq)
        })
    }

    /// Load all canonical turns for `session_id` in order.
    pub fn list_harness_turns(&self, session_id: &str) -> Result<Vec<StoredTurn>> {
        self.read(|c| {
            all(
                c,
                "SELECT session_id, turn_seq, segment_id, engine_kind, provider_id,
                        model_id, role, canonical_json, created_at
                   FROM harness_turns
                  WHERE session_id = ?1
                  ORDER BY turn_seq ASC",
                params![session_id],
                |r| {
                    Ok(StoredTurn {
                        session_id: r.get(0)?,
                        turn_seq: r.get(1)?,
                        segment_id: r.get(2)?,
                        engine_kind: r.get(3)?,
                        provider_id: r.get(4)?,
                        model_id: r.get(5)?,
                        role: r.get(6)?,
                        canonical_json: r.get(7)?,
                        created_at: r.get(8)?,
                    })
                },
            )
        })
    }

    /// Replace earlier turns with a single compacted turn (keeps turns at or above `keep_from_seq`).
    pub fn compact_harness_turns(
        &self,
        session_id: &str,
        keep_from_seq: i64,
        summary_turn: &StoredTurn,
    ) -> Result<()> {
        self.write(|tx| {
            tx.execute(
                "DELETE FROM harness_turns WHERE session_id = ?1 AND turn_seq < ?2",
                params![session_id, keep_from_seq],
            )?;
            tx.execute(
                "INSERT INTO harness_turns(session_id, turn_seq, segment_id, engine_kind,
                    provider_id, model_id, role, canonical_json, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
                 ON CONFLICT(session_id, turn_seq) DO UPDATE SET
                    canonical_json = excluded.canonical_json",
                params![
                    summary_turn.session_id,
                    summary_turn.turn_seq,
                    summary_turn.segment_id,
                    summary_turn.engine_kind,
                    summary_turn.provider_id,
                    summary_turn.model_id,
                    summary_turn.role,
                    summary_turn.canonical_json,
                    summary_turn.created_at,
                ],
            )?;
            Ok(())
        })
    }

    /// Save a pre-edit file checkpoint.
    pub fn insert_harness_checkpoint(&self, cp: &StoredCheckpoint) -> Result<()> {
        self.write(|tx| {
            tx.execute(
                "INSERT INTO harness_checkpoints(id, session_id, turn_seq, path,
                    pre_hash, pre_blob, post_hash, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                params![
                    cp.id,
                    cp.session_id,
                    cp.turn_seq,
                    cp.path,
                    cp.pre_hash,
                    cp.pre_blob,
                    cp.post_hash,
                    cp.created_at,
                ],
            )?;
            Ok(())
        })
    }

    /// Fetch a checkpoint by id (must belong to `session_id`).
    pub fn get_harness_checkpoint(
        &self,
        session_id: &str,
        checkpoint_id: &str,
    ) -> Result<Option<StoredCheckpoint>> {
        self.read(|c| {
            one(
                c,
                "SELECT id, session_id, turn_seq, path, pre_hash, pre_blob, post_hash, created_at
                   FROM harness_checkpoints
                  WHERE id = ?1 AND session_id = ?2",
                params![checkpoint_id, session_id],
                |r| {
                    Ok(StoredCheckpoint {
                        id: r.get(0)?,
                        session_id: r.get(1)?,
                        turn_seq: r.get(2)?,
                        path: r.get(3)?,
                        pre_hash: r.get(4)?,
                        pre_blob: r.get(5)?,
                        post_hash: r.get(6)?,
                        created_at: r.get(7)?,
                    })
                },
            )
        })
    }

    /// List all checkpoints for a session, newest first.
    pub fn list_harness_checkpoints(&self, session_id: &str) -> Result<Vec<StoredCheckpoint>> {
        self.read(|c| {
            all(
                c,
                "SELECT id, session_id, turn_seq, path, pre_hash, pre_blob, post_hash, created_at
                   FROM harness_checkpoints
                  WHERE session_id = ?1
                  ORDER BY created_at DESC",
                params![session_id],
                |r| {
                    Ok(StoredCheckpoint {
                        id: r.get(0)?,
                        session_id: r.get(1)?,
                        turn_seq: r.get(2)?,
                        path: r.get(3)?,
                        pre_hash: r.get(4)?,
                        pre_blob: r.get(5)?,
                        post_hash: r.get(6)?,
                        created_at: r.get(7)?,
                    })
                },
            )
        })
    }

    /// Save the session's task board items.
    pub fn put_harness_board(&self, session_id: &str, items: &[BoardItem]) -> Result<()> {
        let json = serde_json::to_string(items)?;
        let now = crate::now_ms();
        self.write(|tx| {
            tx.execute(
                "INSERT INTO harness_board(session_id, items_json, updated_at)
                 VALUES (?1, ?2, ?3)
                 ON CONFLICT(session_id) DO UPDATE SET
                    items_json = excluded.items_json,
                    updated_at = excluded.updated_at",
                params![session_id, json, now],
            )?;
            Ok(())
        })
    }

    /// Load the session's task board items (empty when unset).
    pub fn get_harness_board(&self, session_id: &str) -> Result<Vec<BoardItem>> {
        self.read(|c| {
            let raw: Option<String> = one(
                c,
                "SELECT items_json FROM harness_board WHERE session_id = ?1",
                params![session_id],
                |r| r.get(0),
            )?;
            match raw {
                Some(s) => Ok(serde_json::from_str(&s)?),
                None => Ok(Vec::new()),
            }
        })
    }

    /// Persist a permission allowlist rule for a scope (`project:<id>` or `session:<id>`).
    pub fn add_harness_allow_rule(&self, scope: &str, pattern: &str) -> Result<()> {
        let now = crate::now_ms();
        self.write(|tx| {
            tx.execute(
                "INSERT OR IGNORE INTO harness_allowlist(scope, pattern, created_at)
                 VALUES (?1, ?2, ?3)",
                params![scope, pattern, now],
            )?;
            Ok(())
        })
    }

    /// List allowlist rules for a scope.
    pub fn list_harness_allow_rules(&self, scope: &str) -> Result<Vec<String>> {
        self.read(|c| {
            all(
                c,
                "SELECT pattern FROM harness_allowlist WHERE scope = ?1 ORDER BY created_at ASC",
                params![scope],
                |r| r.get(0),
            )
        })
    }

    /// List checkpoints strictly after `after_turn_seq`, newest first.
    pub fn list_harness_checkpoints_after(
        &self,
        session_id: &str,
        after_turn_seq: i64,
    ) -> Result<Vec<StoredCheckpoint>> {
        self.read(|c| {
            all(
                c,
                "SELECT id, session_id, turn_seq, path, pre_hash, pre_blob, post_hash, created_at
                   FROM harness_checkpoints
                  WHERE session_id = ?1 AND turn_seq > ?2
                  ORDER BY created_at DESC, rowid DESC",
                params![session_id, after_turn_seq],
                |r| {
                    Ok(StoredCheckpoint {
                        id: r.get(0)?,
                        session_id: r.get(1)?,
                        turn_seq: r.get(2)?,
                        path: r.get(3)?,
                        pre_hash: r.get(4)?,
                        pre_blob: r.get(5)?,
                        post_hash: r.get(6)?,
                        created_at: r.get(7)?,
                    })
                },
            )
        })
    }

    /// Delete checkpoints strictly after `after_turn_seq`.
    pub fn delete_harness_checkpoints_after(
        &self,
        session_id: &str,
        after_turn_seq: i64,
    ) -> Result<usize> {
        self.write(|tx| {
            let n = tx.execute(
                "DELETE FROM harness_checkpoints WHERE session_id = ?1 AND turn_seq > ?2",
                params![session_id, after_turn_seq],
            )?;
            Ok(n)
        })
    }

    /// Delete canonical turns strictly after `keep_through_seq`.
    pub fn truncate_harness_turns_after(
        &self,
        session_id: &str,
        keep_through_seq: i64,
    ) -> Result<usize> {
        self.write(|tx| {
            let n = tx.execute(
                "DELETE FROM harness_turns WHERE session_id = ?1 AND turn_seq > ?2",
                params![session_id, keep_through_seq],
            )?;
            Ok(n)
        })
    }

    /// Copy canonical turns up to and including `through_seq` into a forked session.
    pub fn clone_harness_turns_through(
        &self,
        from_session_id: &str,
        to_session_id: &str,
        through_seq: i64,
    ) -> Result<usize> {
        self.write(|tx| {
            let n = tx.execute(
                "INSERT INTO harness_turns(session_id, turn_seq, segment_id, engine_kind,
                    provider_id, model_id, role, canonical_json, created_at)
                 SELECT ?2, turn_seq, segment_id, engine_kind, provider_id, model_id,
                        role, canonical_json, created_at
                   FROM harness_turns
                  WHERE session_id = ?1 AND turn_seq <= ?3
                  ORDER BY turn_seq ASC",
                params![from_session_id, to_session_id, through_seq],
            )?;
            Ok(n)
        })
    }

    /// Persist or update a sequenced live harness event for `ev.session_id`.
    /// Coalesced deltas sharing the same `(session_id, seq)` overwrite in place.
    pub fn append_harness_event(&self, ev: &SequencedHarnessEvent) -> Result<()> {
        let json = serde_json::to_string(&ev.event)?;
        self.write(|tx| {
            tx.execute(
                "INSERT INTO harness_events(session_id, seq, ts, event_json)
                 VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT(session_id, seq) DO UPDATE SET
                    ts = excluded.ts,
                    event_json = excluded.event_json",
                params![ev.session_id, ev.seq, ev.ts, json],
            )?;
            Ok(())
        })
    }

    /// Load persisted live harness events for `session_id` ordered by `seq ASC`.
    /// Corrupt or unparseable rows are skipped cleanly rather than failing the load.
    pub fn list_harness_events(&self, session_id: &str) -> Result<Vec<SequencedHarnessEvent>> {
        let rows: Vec<(i64, i64, String)> = self.read(|c| {
            all(
                c,
                "SELECT seq, ts, event_json
                   FROM harness_events
                  WHERE session_id = ?1
                  ORDER BY seq ASC",
                params![session_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
        })?;
        let mut out = Vec::with_capacity(rows.len());
        for (seq, ts, event_json) in rows {
            match serde_json::from_str::<HarnessEvent>(&event_json) {
                Ok(event) => out.push(SequencedHarnessEvent {
                    session_id: session_id.to_string(),
                    seq,
                    ts,
                    event,
                }),
                Err(err) => {
                    tracing::warn!(
                        session_id,
                        seq,
                        error = %err,
                        "skipping corrupt harness_events row"
                    );
                }
            }
        }
        Ok(out)
    }

    /// Highest persisted harness event `seq` for `session_id`, if any.
    pub fn latest_harness_seq(&self, session_id: &str) -> Result<Option<i64>> {
        self.read(|c| {
            c.query_row(
                "SELECT MAX(seq) FROM harness_events WHERE session_id = ?1",
                params![session_id],
                |r| r.get::<_, Option<i64>>(0),
            )
            .map_err(Into::into)
        })
    }

    /// Load the last `limit` persisted live harness events for `session_id` ordered by `seq ASC`.
    pub fn list_harness_events_tail(
        &self,
        session_id: &str,
        limit: i64,
    ) -> Result<Vec<SequencedHarnessEvent>> {
        let cap = limit.clamp(1, 2000);
        let rows: Vec<(i64, i64, String)> = self.read(|c| {
            all(
                c,
                "SELECT seq, ts, event_json
                   FROM (
                     SELECT seq, ts, event_json
                       FROM harness_events
                      WHERE session_id = ?1
                      ORDER BY seq DESC
                      LIMIT ?2
                   )
                  ORDER BY seq ASC",
                params![session_id, cap],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
        })?;
        let mut out = Vec::with_capacity(rows.len());
        for (seq, ts, event_json) in rows {
            match serde_json::from_str::<HarnessEvent>(&event_json) {
                Ok(event) => out.push(SequencedHarnessEvent {
                    session_id: session_id.to_string(),
                    seq,
                    ts,
                    event,
                }),
                Err(err) => {
                    tracing::warn!(
                        session_id,
                        seq,
                        error = %err,
                        "skipping corrupt harness_events row"
                    );
                }
            }
        }
        Ok(out)
    }

    /// Delete all persisted live harness events for `session_id`.
    pub fn delete_harness_events(&self, session_id: &str) -> Result<()> {
        self.write(|tx| {
            tx.execute(
                "DELETE FROM harness_events WHERE session_id = ?1",
                params![session_id],
            )?;
            Ok(())
        })
    }

    /// Spend rollup across non-deleted, non-child sessions:
    /// `(today_usd, week_usd, total_usd, sessions_today)`.
    /// Child subagent sessions are excluded because their usage/cost rolls up
    /// into their parent session rows.
    pub fn spend_summary(&self, now_ms: i64) -> Result<(f64, f64, f64, i64)> {
        let today_cutoff = now_ms.saturating_sub(86_400_000);
        let week_cutoff = now_ms.saturating_sub(7 * 86_400_000);
        let sql = format!(
            "SELECT
                 COALESCE(SUM(CASE WHEN last_activity_at >= ?1 THEN cost_usd ELSE 0.0 END), 0.0),
                 COALESCE(SUM(CASE WHEN last_activity_at >= ?2 THEN cost_usd ELSE 0.0 END), 0.0),
                 COALESCE(SUM(cost_usd), 0.0),
                 COALESCE(SUM(CASE WHEN last_activity_at >= ?1 THEN 1 ELSE 0 END), 0)
               FROM sessions
              WHERE NOT {IS_CHILD}
                AND NOT EXISTS (
                  SELECT 1 FROM projects p
                   WHERE p.id = sessions.project_id
                     AND p.deleted = 1
                     AND p.merged_into IS NULL
              )"
        );
        self.read(|c| {
            let row = c.query_row(&sql, params![today_cutoff, week_cutoff], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
            })?;
            Ok(row)
        })
    }

    /// Per-provider usage rollup across non-deleted projects, grouped by
    /// `COALESCE(NULLIF(provider_id, ''), agent)` and `engine_kind`.
    ///
    /// Harness sessions (`engine_kind != 'pty'`) include both root and child
    /// subagent sessions, subtracting each session's direct harness children so
    /// every session's own usage is attributed to its own provider without
    /// double-counting. PTY child subagent sessions remain excluded (matching
    /// [`Self::spend_summary`]).
    pub fn provider_usage_summary(&self, now_ms: i64) -> Result<Vec<ProviderUsageSummary>> {
        let today_cutoff = now_ms.saturating_sub(86_400_000);
        let week_cutoff = now_ms.saturating_sub(7 * 86_400_000);
        let sql = format!(
            "WITH child_rollup AS (
               SELECT
                 parent_session_id AS pid,
                 COALESCE(SUM(cost_usd), 0.0) AS child_cost,
                 COALESCE(SUM(tokens_in), 0) AS child_in,
                 COALESCE(SUM(tokens_out), 0) AS child_out,
                 COALESCE(SUM(cache_read_tokens), 0) AS child_cr,
                 COALESCE(SUM(cache_write_tokens), 0) AS child_cw
               FROM sessions
               WHERE parent_session_id IS NOT NULL
                 AND engine_kind != 'pty'
                 AND {IS_CHILD}
                 AND NOT EXISTS (
                   SELECT 1 FROM projects p
                    WHERE p.id = sessions.project_id
                      AND p.deleted = 1
                      AND p.merged_into IS NULL
                 )
               GROUP BY parent_session_id
             ),
             effective AS (
               SELECT
                 COALESCE(NULLIF(s.provider_id, ''), s.agent) AS resolved_provider,
                 s.engine_kind AS engine_kind,
                 s.last_activity_at AS last_activity_at,
                 CASE WHEN s.engine_kind != 'pty'
                      THEN MAX(0.0, s.cost_usd - COALESCE(cr.child_cost, 0.0))
                      ELSE s.cost_usd END AS own_cost,
                 CASE WHEN s.engine_kind != 'pty'
                      THEN MAX(0, s.tokens_in - COALESCE(cr.child_in, 0))
                      ELSE s.tokens_in END AS own_in,
                 CASE WHEN s.engine_kind != 'pty'
                      THEN MAX(0, s.tokens_out - COALESCE(cr.child_out, 0))
                      ELSE s.tokens_out END AS own_out,
                 CASE WHEN s.engine_kind != 'pty'
                      THEN MAX(0, s.cache_read_tokens - COALESCE(cr.child_cr, 0))
                      ELSE s.cache_read_tokens END AS own_cr,
                 CASE WHEN s.engine_kind != 'pty'
                      THEN MAX(0, s.cache_write_tokens - COALESCE(cr.child_cw, 0))
                      ELSE s.cache_write_tokens END AS own_cw
               FROM sessions s
               LEFT JOIN child_rollup cr ON cr.pid = s.id
               WHERE (s.engine_kind != 'pty' OR NOT {IS_CHILD})
                 AND NOT EXISTS (
                   SELECT 1 FROM projects p
                    WHERE p.id = s.project_id
                      AND p.deleted = 1
                      AND p.merged_into IS NULL
                 )
             )
             SELECT
               resolved_provider,
               engine_kind,
               COALESCE(SUM(CASE WHEN last_activity_at >= ?1 THEN own_cost ELSE 0.0 END), 0.0),
               COALESCE(SUM(CASE WHEN last_activity_at >= ?2 THEN own_cost ELSE 0.0 END), 0.0),
               COALESCE(SUM(own_cost), 0.0),
               COALESCE(SUM(own_in), 0),
               COALESCE(SUM(own_out), 0),
               COALESCE(SUM(own_cr), 0),
               COALESCE(SUM(own_cw), 0),
               COALESCE(SUM(CASE WHEN last_activity_at >= ?1 THEN 1 ELSE 0 END), 0),
               COUNT(*)
             FROM effective
             GROUP BY resolved_provider, engine_kind
             ORDER BY COALESCE(SUM(own_cost), 0.0) DESC,
                      (COALESCE(SUM(own_in), 0) + COALESCE(SUM(own_out), 0)) DESC"
        );
        self.read(|c| {
            all(c, &sql, params![today_cutoff, week_cutoff], |r| {
                Ok(ProviderUsageSummary {
                    provider_id: r.get(0)?,
                    engine_kind: r.get(1)?,
                    today_usd: r.get(2)?,
                    week_usd: r.get(3)?,
                    total_usd: r.get(4)?,
                    tokens_in: r.get(5)?,
                    tokens_out: r.get(6)?,
                    cache_read_tokens: r.get(7)?,
                    cache_write_tokens: r.get(8)?,
                    sessions_today: r.get(9)?,
                    sessions_total: r.get(10)?,
                })
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{EngineKind, NOT_DISTILLED, Project, Session, SessionOrigin, SessionStatus};
    use crate::store::Change;

    fn temp_store() -> (tempfile::TempDir, Store) {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("blirp.db")).unwrap();
        (dir, store)
    }

    fn sample_turn(session_id: &str, turn_seq: i64) -> StoredTurn {
        StoredTurn {
            session_id: session_id.into(),
            turn_seq,
            segment_id: "seg-1".into(),
            engine_kind: "native".into(),
            provider_id: "anthropic".into(),
            model_id: "claude-sonnet-4-6".into(),
            role: if turn_seq % 2 == 0 {
                "user".into()
            } else {
                "assistant".into()
            },
            canonical_json: format!(r#"{{"seq":{turn_seq}}}"#),
            created_at: 1_000 + turn_seq * 10,
        }
    }

    fn sample_checkpoint(
        id: &str,
        session_id: &str,
        turn_seq: i64,
        created_at: i64,
    ) -> StoredCheckpoint {
        StoredCheckpoint {
            id: id.into(),
            session_id: session_id.into(),
            turn_seq,
            path: format!("file_{turn_seq}.rs"),
            pre_hash: Some("pre".into()),
            pre_blob: Some(b"hello".to_vec()),
            post_hash: Some("post".into()),
            created_at,
        }
    }

    fn sample_session(id: &str, project_id: &str, last_activity_at: i64, cost_usd: f64) -> Session {
        Session {
            id: id.into(),
            project_id: project_id.into(),
            machine_id: "m1".into(),
            agent: "native".into(),
            agent_session_id: None,
            origin: SessionOrigin::Blirp,
            cwd: "/tmp/repo".into(),
            title: Some(id.into()),
            status: SessionStatus::Completed,
            branch: None,
            worktree: None,
            transcript_path: None,
            started_at: last_activity_at,
            ended_at: Some(last_activity_at),
            last_activity_at,
            exit_code: Some(0),
            summary: None,
            distilled_through_seq: NOT_DISTILLED,
            tokens_in: 100,
            tokens_out: 50,
            cost_usd,
            parent_session_id: None,
            stopped_by_user: false,
            title_updated_at: 0,
            project_updated_at: 0,
            compacted_at: None,
            context_near_full_at: None,
            engine_kind: EngineKind::Native,
            provider_id: Some("anthropic".into()),
            model_id: Some("claude-sonnet-4-6".into()),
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
    fn rewind_turns_and_checkpoints_and_clone() {
        let (_dir, store) = temp_store();
        for seq in 0..=4 {
            store.append_harness_turn(&sample_turn("s1", seq)).unwrap();
        }
        store
            .insert_harness_checkpoint(&sample_checkpoint("c0", "s1", 0, 100))
            .unwrap();
        store
            .insert_harness_checkpoint(&sample_checkpoint("c2", "s1", 2, 200))
            .unwrap();
        // Same created_at as c3a to verify rowid DESC tie-breaker.
        store
            .insert_harness_checkpoint(&sample_checkpoint("c3a", "s1", 3, 300))
            .unwrap();
        store
            .insert_harness_checkpoint(&sample_checkpoint("c3b", "s1", 3, 300))
            .unwrap();
        store
            .insert_harness_checkpoint(&sample_checkpoint("c4", "s1", 4, 400))
            .unwrap();

        // Clone turns 0..=2 into forked session s2.
        let cloned = store.clone_harness_turns_through("s1", "s2", 2).unwrap();
        assert_eq!(cloned, 3);
        let s2_turns = store.list_harness_turns("s2").unwrap();
        assert_eq!(
            s2_turns.iter().map(|t| t.turn_seq).collect::<Vec<_>>(),
            vec![0, 1, 2]
        );
        assert!(s2_turns.iter().all(|t| t.session_id == "s2"));

        // List checkpoints after turn 2 -> c4, c3b, c3a.
        let after = store.list_harness_checkpoints_after("s1", 2).unwrap();
        assert_eq!(
            after.iter().map(|c| c.id.as_str()).collect::<Vec<_>>(),
            vec!["c4", "c3b", "c3a"]
        );

        // Delete checkpoints after turn 2 -> 3 removed; c0 and c2 remain.
        let deleted_cp = store.delete_harness_checkpoints_after("s1", 2).unwrap();
        assert_eq!(deleted_cp, 3);
        let remaining_cp = store.list_harness_checkpoints("s1").unwrap();
        assert_eq!(
            remaining_cp
                .iter()
                .map(|c| c.id.as_str())
                .collect::<Vec<_>>(),
            vec!["c2", "c0"]
        );

        // Truncate turns after turn 2 -> 2 removed (3, 4); 0, 1, 2 remain.
        let removed_turns = store.truncate_harness_turns_after("s1", 2).unwrap();
        assert_eq!(removed_turns, 2);
        let remaining_turns = store.list_harness_turns("s1").unwrap();
        assert_eq!(
            remaining_turns
                .iter()
                .map(|t| t.turn_seq)
                .collect::<Vec<_>>(),
            vec![0, 1, 2]
        );
    }

    #[test]
    fn spend_summary_aggregates_by_window_and_excludes_deleted_projects() {
        let (_dir, store) = temp_store();
        let now = 100 * 86_400_000_i64;
        let day = 86_400_000_i64;

        let active_proj = Project {
            id: "p-active".into(),
            name: "Active".into(),
            created_at: now,
            updated_at: now,
            deleted: false,
            chats: false,
            merged_into: None,
        };
        let mut deleted_proj = Project {
            id: "p-deleted".into(),
            name: "Deleted".into(),
            created_at: now,
            updated_at: now,
            deleted: false,
            chats: false,
            merged_into: None,
        };
        store.apply(Change::Project(active_proj)).unwrap();
        store.apply(Change::Project(deleted_proj.clone())).unwrap();

        // Today (within 24h)
        store
            .insert_session(&sample_session("s-today-1", "p-active", now - 1_000, 1.5))
            .unwrap();
        store
            .insert_session(&sample_session(
                "s-today-2",
                "p-active",
                now - day / 2,
                2.25,
            ))
            .unwrap();
        // Within week (3 days ago)
        store
            .insert_session(&sample_session("s-week", "p-active", now - 3 * day, 4.0))
            .unwrap();
        // Older than week (10 days ago)
        store
            .insert_session(&sample_session("s-old", "p-active", now - 10 * day, 10.0))
            .unwrap();
        // Session belonging to a project that is then moved to trash should be excluded
        store
            .insert_session(&sample_session("s-del-proj", "p-deleted", now - 500, 99.0))
            .unwrap();
        deleted_proj.deleted = true;
        deleted_proj.updated_at = now + 1;
        store.apply(Change::Project(deleted_proj)).unwrap();

        let (today, week, total, sessions_today) = store.spend_summary(now).unwrap();
        assert!((today - 3.75).abs() < 1e-9, "today={today}");
        assert!((week - 7.75).abs() < 1e-9, "week={week}");
        assert!((total - 17.75).abs() < 1e-9, "total={total}");
        assert_eq!(sessions_today, 2);
    }

    #[test]
    fn provider_usage_summary_groups_by_provider_and_engine_and_sorts() {
        let (_dir, store) = temp_store();
        let now = 100 * 86_400_000_i64;
        let day = 86_400_000_i64;

        let active_proj = Project {
            id: "p-active".into(),
            name: "Active".into(),
            created_at: now,
            updated_at: now,
            deleted: false,
            chats: false,
            merged_into: None,
        };
        let mut deleted_proj = Project {
            id: "p-deleted".into(),
            name: "Deleted".into(),
            created_at: now,
            updated_at: now,
            deleted: false,
            chats: false,
            merged_into: None,
        };
        store.apply(Change::Project(active_proj)).unwrap();
        store.apply(Change::Project(deleted_proj.clone())).unwrap();

        // Native anthropic session today
        let mut s1 = sample_session("s1", "p-active", now - 1_000, 2.5);
        s1.tokens_in = 1000;
        s1.tokens_out = 400;
        s1.cache_read_tokens = 250;
        s1.cache_write_tokens = 50;
        store.insert_session(&s1).unwrap();

        // Native anthropic session 3 days ago
        let mut s2 = sample_session("s2", "p-active", now - 3 * day, 1.0);
        s2.tokens_in = 500;
        s2.tokens_out = 200;
        store.insert_session(&s2).unwrap();

        // Runtime codex session with $0 cost but lots of tokens (fallback to agent when provider_id empty)
        let mut s3 = sample_session("s3", "p-active", now - 2_000, 0.0);
        s3.engine_kind = EngineKind::Runtime;
        s3.provider_id = Some(String::new());
        s3.agent = "codex".into();
        s3.tokens_in = 50_000;
        s3.tokens_out = 10_000;
        s3.cache_read_tokens = 20_000;
        store.insert_session(&s3).unwrap();

        // Runtime claude_code session with $0 cost and fewer tokens
        let mut s4 = sample_session("s4", "p-active", now - 10 * day, 0.0);
        s4.engine_kind = EngineKind::Runtime;
        s4.provider_id = Some("claude_code".into());
        s4.tokens_in = 1_000;
        s4.tokens_out = 500;
        store.insert_session(&s4).unwrap();

        // Deleted project session should be excluded
        let s_del = sample_session("s-del", "p-deleted", now - 1_000, 50.0);
        store.insert_session(&s_del).unwrap();
        deleted_proj.deleted = true;
        deleted_proj.updated_at = now + 1;
        store.apply(Change::Project(deleted_proj)).unwrap();

        let providers = store.provider_usage_summary(now).unwrap();
        assert_eq!(providers.len(), 3);

        // 1st: anthropic/native ($3.50)
        assert_eq!(providers[0].provider_id, "anthropic");
        assert_eq!(providers[0].engine_kind, EngineKind::Native);
        assert!((providers[0].today_usd - 2.5).abs() < 1e-9);
        assert!((providers[0].week_usd - 3.5).abs() < 1e-9);
        assert!((providers[0].total_usd - 3.5).abs() < 1e-9);
        assert_eq!(providers[0].tokens_in, 1500);
        assert_eq!(providers[0].tokens_out, 600);
        assert_eq!(providers[0].cache_read_tokens, 250);
        assert_eq!(providers[0].cache_write_tokens, 50);
        assert_eq!(providers[0].sessions_today, 1);
        assert_eq!(providers[0].sessions_total, 2);

        // 2nd: codex/runtime ($0, 60k tokens)
        assert_eq!(providers[1].provider_id, "codex");
        assert_eq!(providers[1].engine_kind, EngineKind::Runtime);
        assert_eq!(providers[1].tokens_in, 50_000);
        assert_eq!(providers[1].tokens_out, 10_000);
        assert_eq!(providers[1].cache_read_tokens, 20_000);
        assert_eq!(providers[1].sessions_today, 1);
        assert_eq!(providers[1].sessions_total, 1);

        // 3rd: claude_code/runtime ($0, 1.5k tokens)
        assert_eq!(providers[2].provider_id, "claude_code");
        assert_eq!(providers[2].engine_kind, EngineKind::Runtime);
        assert_eq!(providers[2].sessions_today, 0);
        assert_eq!(providers[2].sessions_total, 1);
    }

    #[test]
    fn harness_events_append_coalesce_list_and_delete() {
        let (_dir, store) = temp_store();
        let ev1 = SequencedHarnessEvent {
            session_id: "s1".into(),
            seq: 1,
            ts: 1_000,
            event: HarnessEvent::TextDelta {
                turn_id: "t1".into(),
                text: "Hel".into(),
            },
        };
        let ev2 = SequencedHarnessEvent {
            session_id: "s1".into(),
            seq: 2,
            ts: 2_000,
            event: HarnessEvent::SubagentSpawned {
                child_session_id: "child-1".into(),
                role: "research".into(),
                status: SessionStatus::Working,
                call_id: Some("call-1".into()),
                description: Some("Inspect codebase".into()),
                agent_type: Some("research".into()),
                model_id: Some("claude-sonnet-4-6".into()),
                tokens_used: Some(1_234),
                tool_uses: Some(3),
                summary: None,
                started_at: Some(2_000),
                ended_at: None,
            },
        };
        let other = SequencedHarnessEvent {
            session_id: "s2".into(),
            seq: 1,
            ts: 1_500,
            event: HarnessEvent::TextDelta {
                turn_id: "t2".into(),
                text: "other".into(),
            },
        };

        store.append_harness_event(&ev2).unwrap();
        store.append_harness_event(&ev1).unwrap();
        store.append_harness_event(&other).unwrap();

        // Coalesce seq 1 in place with updated text and ts.
        let ev1_updated = SequencedHarnessEvent {
            session_id: "s1".into(),
            seq: 1,
            ts: 1_250,
            event: HarnessEvent::TextDelta {
                turn_id: "t1".into(),
                text: "Hello world".into(),
            },
        };
        store.append_harness_event(&ev1_updated).unwrap();

        // Inject a corrupt row for s1 to ensure list_harness_events skips it cleanly.
        store
            .write(|tx| {
                tx.execute(
                    "INSERT INTO harness_events(session_id, seq, ts, event_json) VALUES (?1, ?2, ?3, ?4)",
                    params!["s1", 3_i64, 3_000_i64, "{not valid json"],
                )?;
                Ok(())
            })
            .unwrap();

        let listed = store.list_harness_events("s1").unwrap();
        assert_eq!(listed, vec![ev1_updated, ev2]);

        store.delete_harness_events("s1").unwrap();
        assert!(store.list_harness_events("s1").unwrap().is_empty());
        assert_eq!(
            store.list_harness_events("s2").unwrap(),
            vec![other.clone()]
        );

        // Deleting a session cleans up its harness_events (and child subagents' harness_events).
        let parent = sample_session("s2", "p1", 5_000, 0.0);
        let mut child = sample_session("s2-child", "p1", 5_100, 0.0);
        child.agent = "subagent:research".into();
        child.parent_session_id = Some("s2".into());
        store.insert_session(&parent).unwrap();
        store.insert_session(&child).unwrap();
        store
            .append_harness_event(&SequencedHarnessEvent {
                session_id: "s2-child".into(),
                seq: 1,
                ts: 5_100,
                event: HarnessEvent::TextDelta {
                    turn_id: "tc".into(),
                    text: "child".into(),
                },
            })
            .unwrap();
        store.delete_session("s2").unwrap();
        assert!(store.list_harness_events("s2").unwrap().is_empty());
        assert!(store.list_harness_events("s2-child").unwrap().is_empty());
    }

    #[test]
    fn session_subagent_columns_roundtrip_and_list_child_sessions() {
        let (_dir, store) = temp_store();
        let parent = sample_session("parent-1", "p1", 1_000, 0.0);
        store.insert_session(&parent).unwrap();

        let mut child_b = sample_session("child-b", "p1", 2_000, 0.1);
        child_b.agent = "subagent:coder".into();
        child_b.parent_session_id = Some("parent-1".into());
        child_b.spawned_by_tool_call_id = Some("toolu_b".into());
        child_b.agent_type = Some("coder".into());

        let mut child_a = sample_session("child-a", "p1", 1_500, 0.05);
        child_a.agent = "subagent:research".into();
        child_a.parent_session_id = Some("parent-1".into());
        child_a.spawned_by_tool_call_id = Some("toolu_a".into());
        child_a.agent_type = Some("research".into());

        // A user-forked/continued session has parent_session_id set, origin Blirp, regular agent:
        // must NOT be returned by list_child_sessions (IS_CHILD excludes it).
        let mut fork = sample_session("fork-1", "p1", 1_800, 0.0);
        fork.agent = "claude".into();
        fork.origin = SessionOrigin::Blirp;
        fork.parent_session_id = Some("parent-1".into());

        store.insert_session(&child_b).unwrap();
        store.insert_session(&child_a).unwrap();
        store.insert_session(&fork).unwrap();

        let loaded_a = store.get_session("child-a").unwrap().unwrap();
        assert_eq!(loaded_a.spawned_by_tool_call_id.as_deref(), Some("toolu_a"));
        assert_eq!(loaded_a.agent_type.as_deref(), Some("research"));

        let children = store.list_child_sessions("parent-1").unwrap();
        assert_eq!(
            children.iter().map(|s| s.id.as_str()).collect::<Vec<_>>(),
            vec!["child-a", "child-b"]
        );
        assert_eq!(
            children[0].spawned_by_tool_call_id.as_deref(),
            Some("toolu_a")
        );
        assert_eq!(children[0].agent_type.as_deref(), Some("research"));
        assert_eq!(
            children[1].spawned_by_tool_call_id.as_deref(),
            Some("toolu_b")
        );
        assert_eq!(children[1].agent_type.as_deref(), Some("coder"));
    }

    #[test]
    fn spend_and_provider_usage_exclude_child_subagents_to_avoid_double_counting() {
        let (_dir, store) = temp_store();
        let now = 100 * 86_400_000_i64;

        let active_proj = Project {
            id: "p-active".into(),
            name: "Active".into(),
            created_at: now,
            updated_at: now,
            deleted: false,
            chats: false,
            merged_into: None,
        };
        store.apply(Change::Project(active_proj)).unwrap();

        // Parent row already includes its own usage ($1.00, 1000 in, 400 out)
        // plus rolled-up child usage ($0.50, 500 in, 200 out) = $1.50, 1500 in, 600 out.
        let mut parent = sample_session("parent-rollup", "p-active", now - 1_000, 1.50);
        parent.tokens_in = 1500;
        parent.tokens_out = 600;
        store.insert_session(&parent).unwrap();

        // Native subagent child row records its own usage ($0.50, 500 in, 200 out)
        // under its own provider ("openai").
        let mut child = sample_session("child-rollup", "p-active", now - 900, 0.50);
        child.provider_id = Some("openai".into());
        child.agent = "subagent:coder".into();
        child.parent_session_id = Some("parent-rollup".into());
        child.tokens_in = 500;
        child.tokens_out = 200;
        store.insert_session(&child).unwrap();

        // External CLI (PTY) subagent child row must be excluded from both spend
        // and provider usage summaries.
        let mut ext_child = sample_session("ext-child-rollup", "p-active", now - 800, 0.75);
        ext_child.engine_kind = EngineKind::Pty;
        ext_child.origin = SessionOrigin::External;
        ext_child.agent = "subagent:research".into();
        ext_child.parent_session_id = Some("parent-rollup".into());
        ext_child.tokens_in = 800;
        ext_child.tokens_out = 300;
        store.insert_session(&ext_child).unwrap();

        // User-forked/continued session (origin Blirp, regular agent) is NOT a child subagent
        // and MUST still be counted.
        let mut fork = sample_session("fork-session", "p-active", now - 500, 0.25);
        fork.agent = "native".into();
        fork.origin = SessionOrigin::Blirp;
        fork.parent_session_id = Some("parent-rollup".into());
        fork.tokens_in = 250;
        fork.tokens_out = 100;
        store.insert_session(&fork).unwrap();

        let (today, week, total, sessions_today) = store.spend_summary(now).unwrap();
        assert!((today - 1.75).abs() < 1e-9, "today={today}");
        assert!((week - 1.75).abs() < 1e-9, "week={week}");
        assert!((total - 1.75).abs() < 1e-9, "total={total}");
        assert_eq!(sessions_today, 2);

        // Provider usage attributes parent's own usage ($1.00) + fork ($0.25) to anthropic
        // and the harness subagent's own usage ($0.50) to openai, while excluding the PTY child.
        let providers = store.provider_usage_summary(now).unwrap();
        assert_eq!(providers.len(), 2);

        assert_eq!(providers[0].provider_id, "anthropic");
        assert_eq!(providers[0].engine_kind, EngineKind::Native);
        assert!((providers[0].total_usd - 1.25).abs() < 1e-9);
        assert_eq!(providers[0].tokens_in, 1250);
        assert_eq!(providers[0].tokens_out, 500);
        assert_eq!(providers[0].sessions_today, 2);
        assert_eq!(providers[0].sessions_total, 2);

        assert_eq!(providers[1].provider_id, "openai");
        assert_eq!(providers[1].engine_kind, EngineKind::Native);
        assert!((providers[1].total_usd - 0.50).abs() < 1e-9);
        assert_eq!(providers[1].tokens_in, 500);
        assert_eq!(providers[1].tokens_out, 200);
        assert_eq!(providers[1].sessions_today, 1);
        assert_eq!(providers[1].sessions_total, 1);

        let sum_usd: f64 = providers.iter().map(|p| p.total_usd).sum();
        assert!((sum_usd - total).abs() < 1e-9, "sum_usd={sum_usd}");
    }

    #[test]
    fn provider_usage_summary_attributes_cross_provider_subagents_without_double_counting() {
        let (_dir, store) = temp_store();
        let now = 100 * 86_400_000_i64;

        let active_proj = Project {
            id: "p-active".into(),
            name: "Active".into(),
            created_at: now,
            updated_at: now,
            deleted: false,
            chats: false,
            merged_into: None,
        };
        store.apply(Change::Project(active_proj)).unwrap();

        // Depth-2 cross-provider hierarchy:
        // Antigravity root: $9.00 total (own $5.00 + Claude Code child $4.00)
        let mut root = sample_session("ag-root", "p-active", now - 1_000, 9.0);
        root.engine_kind = EngineKind::Runtime;
        root.provider_id = Some("antigravity".into());
        root.agent = "antigravity".into();
        root.tokens_in = 9_000;
        root.tokens_out = 900;
        root.cache_read_tokens = 900;
        root.cache_write_tokens = 180;
        store.insert_session(&root).unwrap();

        // Claude Code child: $4.00 total (own $3.00 + Codex grandchild $1.00)
        let mut child = sample_session("cc-child", "p-active", now - 900, 4.0);
        child.engine_kind = EngineKind::Runtime;
        child.provider_id = Some("claude_code".into());
        child.agent = "subagent:coder".into();
        child.parent_session_id = Some("ag-root".into());
        child.tokens_in = 4_000;
        child.tokens_out = 400;
        child.cache_read_tokens = 400;
        child.cache_write_tokens = 80;
        store.insert_session(&child).unwrap();

        // Codex grandchild: $1.00 own
        let mut grandchild = sample_session("cx-grandchild", "p-active", now - 800, 1.0);
        grandchild.engine_kind = EngineKind::Runtime;
        grandchild.provider_id = Some("codex".into());
        grandchild.agent = "subagent:research".into();
        grandchild.parent_session_id = Some("cc-child".into());
        grandchild.tokens_in = 1_000;
        grandchild.tokens_out = 100;
        grandchild.cache_read_tokens = 100;
        grandchild.cache_write_tokens = 20;
        store.insert_session(&grandchild).unwrap();

        let (_, _, spend_total, _) = store.spend_summary(now).unwrap();
        assert!(
            (spend_total - 9.0).abs() < 1e-9,
            "spend_total={spend_total}"
        );

        let providers = store.provider_usage_summary(now).unwrap();
        assert_eq!(providers.len(), 3);

        assert_eq!(providers[0].provider_id, "antigravity");
        assert!((providers[0].total_usd - 5.0).abs() < 1e-9);
        assert_eq!(providers[0].tokens_in, 5_000);
        assert_eq!(providers[0].tokens_out, 500);
        assert_eq!(providers[0].cache_read_tokens, 500);
        assert_eq!(providers[0].cache_write_tokens, 100);
        assert_eq!(providers[0].sessions_total, 1);

        assert_eq!(providers[1].provider_id, "claude_code");
        assert!((providers[1].total_usd - 3.0).abs() < 1e-9);
        assert_eq!(providers[1].tokens_in, 3_000);
        assert_eq!(providers[1].tokens_out, 300);
        assert_eq!(providers[1].cache_read_tokens, 300);
        assert_eq!(providers[1].cache_write_tokens, 60);
        assert_eq!(providers[1].sessions_total, 1);

        assert_eq!(providers[2].provider_id, "codex");
        assert!((providers[2].total_usd - 1.0).abs() < 1e-9);
        assert_eq!(providers[2].tokens_in, 1_000);
        assert_eq!(providers[2].tokens_out, 100);
        assert_eq!(providers[2].cache_read_tokens, 100);
        assert_eq!(providers[2].cache_write_tokens, 20);
        assert_eq!(providers[2].sessions_total, 1);

        let sum_usd: f64 = providers.iter().map(|p| p.total_usd).sum();
        assert!((sum_usd - spend_total).abs() < 1e-9, "sum_usd={sum_usd}");
    }
}
