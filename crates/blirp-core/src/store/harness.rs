//! Local-only SQLite persistence for native/runtime harness turns, file
//! checkpoints, task boards, and permission allowlists (V21).
//!
//! None of these tables enter `outbox` or `hub_log`: exact provider blobs
//! (thinking signatures, encrypted reasoning content, raw pre-edit file bytes)
//! stay local to the machine running the session, while human-readable redacted
//! summaries replicate through `events`.

use super::{Result, Store, all, one};
use crate::model::{BoardItem, HarnessCheckpoint};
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

    /// Spend rollup across non-deleted sessions: `(today_usd, week_usd, total_usd, sessions_today)`.
    pub fn spend_summary(&self, now_ms: i64) -> Result<(f64, f64, f64, i64)> {
        let today_cutoff = now_ms.saturating_sub(86_400_000);
        let week_cutoff = now_ms.saturating_sub(7 * 86_400_000);
        self.read(|c| {
            let row = c.query_row(
                "SELECT
                     COALESCE(SUM(CASE WHEN last_activity_at >= ?1 THEN cost_usd ELSE 0.0 END), 0.0),
                     COALESCE(SUM(CASE WHEN last_activity_at >= ?2 THEN cost_usd ELSE 0.0 END), 0.0),
                     COALESCE(SUM(cost_usd), 0.0),
                     COALESCE(SUM(CASE WHEN last_activity_at >= ?1 THEN 1 ELSE 0 END), 0)
                   FROM sessions
                  WHERE NOT EXISTS (
                      SELECT 1 FROM projects p
                       WHERE p.id = sessions.project_id
                         AND p.deleted = 1
                         AND p.merged_into IS NULL
                  )",
                params![today_cutoff, week_cutoff],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )?;
            Ok(row)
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
}
