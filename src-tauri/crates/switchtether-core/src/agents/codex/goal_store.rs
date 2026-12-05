//! The rollout records goal changes, but accounting and terminal states can be newer in SQLite.
use std::path::Path;
use std::time::Duration;

use rusqlite::{Connection, OpenFlags, OptionalExtension};
use serde_json::json;

use super::activity::{cleared_goal, goal, GOAL_ID};
use crate::agents::store::SessionLog;

pub(in crate::agents) fn rollout_home(path: &Path) -> Option<&Path> {
    path.ancestors()
        .find(|p| {
            matches!(
                p.file_name().and_then(|s| s.to_str()),
                Some("sessions" | "archived_sessions")
            )
        })?
        .parent()
}

pub(super) fn sqlite_home(home: &Path) -> std::path::PathBuf {
    if let Some(path) = std::env::var_os("CODEX_SQLITE_HOME").filter(|p| !p.is_empty()) {
        let default = super::codex_home();
        if home == default
            || std::fs::canonicalize(home)
                .ok()
                .zip(std::fs::canonicalize(default).ok())
                .is_some_and(|(a, b)| a == b)
        {
            return path.into();
        }
    }
    home.to_owned()
}

pub(crate) struct GoalStore(Connection);

impl GoalStore {
    pub(in crate::agents) fn open(home: &Path) -> Option<Self> {
        let home = sqlite_home(home);
        let dedicated = home.join("goals_1.sqlite");
        let path = if dedicated.is_file() {
            dedicated
        } else {
            home.join("state_5.sqlite")
        };
        let conn = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .ok()?;
        conn.busy_timeout(Duration::from_millis(20)).ok()?;
        Some(Self(conn))
    }

    /// An absent row clears the rolling event. An inaccessible or unknown schema leaves
    /// the rollout intact; never project a database error as a user clearing their goal.
    pub(in crate::agents) fn sync(&self, thread: &str, log: &mut SessionLog, publish: bool) {
        let Ok(mut query) = self.0.prepare_cached("SELECT objective, status, token_budget, tokens_used, time_used_seconds, created_at_ms, updated_at_ms FROM thread_goals WHERE thread_id = ?1") else { return };
        let result = query.query_row([thread], |r| {
            let status: String = r.get(1)?;
            Ok(json!({
                "objective": r.get::<_, String>(0)?, "status": match status.as_str() {
                    "budget_limited" => "budgetLimited", "usage_limited" => "usageLimited", other => other,
                },
                "tokenBudget": r.get::<_, Option<u64>>(2)?, "tokensUsed": r.get::<_, u64>(3)?,
                "timeUsedSeconds": r.get::<_, u64>(4)?, "createdAt": r.get::<_, u64>(5)? / 1000,
                "updatedAt": r.get::<_, u64>(6)? / 1000,
            }))
        }).optional();
        let current = log.get(GOAL_ID);
        let ts = crate::util::now_rfc3339();
        let draft = match result {
            Ok(Some(value)) => goal(&value, &ts),
            Ok(None) if current.is_some_and(|e| !e.data["goal"].is_null()) => {
                Some(cleared_goal(&ts))
            }
            _ => None,
        };
        if let Some(draft) = draft.filter(|d| current.is_none_or(|e| e.data != d.data)) {
            log.upsert(draft, publish);
        }
    }
}

/// The same desktop queue for observe-only sessions. Codex persists UserInput.content, whereas
/// app-server returns QueuedSubmission.input. Neither form exposes provider metadata to the phone.
pub(in crate::agents) fn sync_queue(
    home: &Path,
    thread: &str,
    log: &mut SessionLog,
    publish: bool,
) {
    let Ok(db) = Connection::open_with_flags(
        sqlite_home(home).join("queue_1.sqlite"),
        OpenFlags::SQLITE_OPEN_READ_ONLY,
    ) else {
        return;
    };
    if db.busy_timeout(Duration::from_millis(20)).is_err() {
        return;
    }
    let Ok(mut q) = db.prepare(
        "SELECT payload_json FROM queued_items WHERE thread_id=?1 ORDER BY queue_order LIMIT 31",
    ) else {
        return;
    };
    let Ok(rows) = q
        .query_map([thread], |r| r.get::<_, String>(0))
        .and_then(|rows| rows.collect::<rusqlite::Result<Vec<_>>>())
    else {
        return;
    };
    let more = rows.len() > 30;
    let entries: Vec<_> = rows
        .into_iter()
        .take(30)
        .filter_map(|row| {
            let v: serde_json::Value = serde_json::from_str(&row).ok()?;
            super::activity::queue_entry(v.pointer("/UserInput/content")?)
        })
        .collect();
    let id = "cx-desktop-queue";
    let data = json!({"subtype":"desktop_queue","entries":entries,"hasMore":more,"text":"Desktop message queue"});
    if log.get(id).map_or(!entries.is_empty(), |e| e.data != data) {
        log.upsert(
            crate::agents::model::EventDraft::new(id, "system", crate::util::now_rfc3339(), data),
            publish,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn persisted_queue_is_thread_scoped_and_clears_after_desktop_delivery() {
        let dir = tempfile::tempdir().unwrap();
        let db = Connection::open(dir.path().join("queue_1.sqlite")).unwrap();
        db.execute_batch(
            "CREATE TABLE queued_items(thread_id TEXT, queue_order INT, payload_json TEXT)",
        )
        .unwrap();
        let payload = json!({"UserInput":{"content":[{"type":"text","text":"Check notes"},{"type":"localImage","path":"private"}],"client_id":"private"}});
        for thread in ["t", "other"] {
            db.execute(
                "INSERT INTO queued_items VALUES(?1, 0, ?2)",
                [thread, &payload.to_string()],
            )
            .unwrap();
        }
        let mut log = SessionLog::new("codex:t", None);
        sync_queue(dir.path(), "t", &mut log, false);
        assert_eq!(
            log.get("cx-desktop-queue").unwrap().data["entries"],
            json!([{"text":"Check notes","attachments":1}])
        );
        db.execute("DELETE FROM queued_items WHERE thread_id='t'", [])
            .unwrap();
        sync_queue(dir.path(), "t", &mut log, false);
        assert_eq!(
            log.get("cx-desktop-queue").unwrap().data["entries"],
            json!([])
        );
    }

    #[test]
    fn persisted_state_wins_over_an_older_rollout_and_read_errors_keep_it() {
        let dir = tempfile::tempdir().unwrap();
        assert!(GoalStore::open(dir.path()).is_none());
        let path = dir.path().join("goals_1.sqlite");
        let writer = Connection::open(path).unwrap();
        writer.execute_batch("CREATE TABLE thread_goals(thread_id TEXT, objective TEXT, status TEXT, token_budget INT, tokens_used INT, time_used_seconds INT, created_at_ms INT, updated_at_ms INT);
            INSERT INTO thread_goals VALUES ('th', 'Check sk-abcdefghijklmnopqrstuvwxyz', 'usage_limited', NULL, 80, 4, 2000, 5000)").unwrap();
        let reader = GoalStore::open(dir.path()).unwrap();
        let mut log = SessionLog::new("codex:th", None);
        reader.sync("th", &mut log, false);
        let data = &log.get(GOAL_ID).unwrap().data;
        assert_eq!(data["goal"]["status"], "usageLimited");
        assert_eq!(data["goal"]["updatedAt"], 5);
        assert!(!data.to_string().contains("sk-"));
        assert!(reader.0.execute("DELETE FROM thread_goals", []).is_err());
        writer.execute("DELETE FROM thread_goals", []).unwrap();
        reader.sync("th", &mut log, false);
        assert!(log.get(GOAL_ID).unwrap().data["goal"].is_null());
        writer.execute("DROP TABLE thread_goals", []).unwrap();
        let original = goal(&json!({"objective":"from rollout","status":"paused"}), "ts").unwrap();
        log.upsert(original, false);
        reader.sync("th", &mut log, false);
        assert_eq!(log.get(GOAL_ID).unwrap().data["goal"]["status"], "paused");
    }
}
