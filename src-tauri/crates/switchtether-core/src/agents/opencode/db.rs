//! Read-only access to OpenCode's database (`$XDG_DATA_HOME/opencode/opencode.db`, default
//! `~/.local/share/opencode/opencode.db`; `OPENCODE_DB` overrides it like OpenCode does).
//!
//! Only the conversation tables are read (`session`, `message`, `part`, `todo`), never the
//! account / credential tables. The database is opened read-only for every query (OpenCode
//! writes it in WAL mode; a read never blocks it).

use std::collections::HashMap;
use std::path::PathBuf;
use std::time::{Duration, SystemTime};

use rusqlite::{Connection, OpenFlags, OptionalExtension};
use serde_json::{json, Value};

use super::mapper::{feed_rows, OcMapper};
use crate::agents::store::SessionLog;

/// OpenCode's data directory (it uses XDG paths on every platform).
pub fn data_dir() -> Option<PathBuf> {
    if let Some(x) = std::env::var_os("XDG_DATA_HOME").filter(|x| !x.is_empty()) {
        return Some(PathBuf::from(x).join("opencode"));
    }
    dirs::home_dir().map(|h| h.join(".local").join("share").join("opencode"))
}

/// Path of OpenCode's database.
pub fn db_path() -> Option<PathBuf> {
    if let Some(custom) = std::env::var_os("OPENCODE_DB").filter(|x| !x.is_empty()) {
        let p = PathBuf::from(custom);
        return Some(if p.is_absolute() {
            p
        } else {
            data_dir()?.join(p)
        });
    }
    data_dir().map(|d| d.join("opencode.db"))
}

/// Ids are OpenCode's (`ses_…`, `msg_…`, `prt_…`): plain ASCII.
pub fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

/// One session row.
#[derive(Debug, Clone, Default)]
pub struct SessionRow {
    pub id: String,
    pub parent_id: Option<String>,
    pub directory: Option<String>,
    pub title: Option<String>,
    pub created_ms: i64,
    pub updated_ms: i64,
    pub archived: bool,
}

impl SessionRow {
    /// OpenCode's placeholder title before it generated one.
    pub fn real_title(&self) -> Option<String> {
        self.title
            .clone()
            .filter(|t| !t.trim().is_empty() && !is_placeholder_title(t))
    }
}

/// `New session - 2026-12-01T15:27:41.872Z` / `Child session - …`: OpenCode's default titles.
pub fn is_placeholder_title(t: &str) -> bool {
    (t.starts_with("New session - ") || t.starts_with("Child session - ")) && t.ends_with('Z')
}

/// Live state of a session, read from its newest message.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct TurnState {
    /// The newest message is an assistant message still being written.
    pub open: bool,
    /// The newest assistant message ended with an error (not a user stop).
    pub error: bool,
    /// Last write to the session (message / part / session row), ms.
    pub last_write_ms: i64,
    /// `provider/model` and agent of the newest messages.
    pub model: Option<String>,
    pub agent: Option<String>,
}

/// File-version stamp of `opencode.db` and its `-wal` file.
pub type DbStamp = (Option<SystemTime>, u64, Option<SystemTime>, u64);

pub struct OcDb {
    path: PathBuf,
}

impl OcDb {
    pub fn new(path: PathBuf) -> Self {
        Self { path }
    }

    pub fn default_location() -> Option<Self> {
        db_path().map(Self::new)
    }

    pub fn exists(&self) -> bool {
        self.path.is_file()
    }

    pub fn path(&self) -> &std::path::Path {
        &self.path
    }

    /// `(mtime, len)` of the main DB file and its `-wal` sibling (`None` when the DB is absent).
    pub fn stamp(&self) -> Option<DbStamp> {
        let main = std::fs::metadata(&self.path).ok()?;
        let wal_path = PathBuf::from(format!("{}-wal", self.path.display()));
        let wal = std::fs::metadata(&wal_path).ok();
        Some((
            main.modified().ok(),
            main.len(),
            wal.as_ref().and_then(|m| m.modified().ok()),
            wal.as_ref().map(|m| m.len()).unwrap_or(0),
        ))
    }

    pub fn open(&self) -> rusqlite::Result<Connection> {
        let c = Connection::open_with_flags(
            &self.path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        c.busy_timeout(Duration::from_millis(500))?;
        Ok(c)
    }

    fn row(r: &rusqlite::Row<'_>) -> rusqlite::Result<SessionRow> {
        Ok(SessionRow {
            id: r.get(0)?,
            parent_id: r.get(1)?,
            directory: r.get(2)?,
            title: r.get(3)?,
            created_ms: r.get(4)?,
            updated_ms: r.get(5)?,
            archived: r.get::<_, Option<i64>>(6)?.is_some(),
        })
    }

    const COLS: &'static str =
        "id, parent_id, directory, title, time_created, time_updated, time_archived";

    pub fn session(&self, id: &str) -> Option<SessionRow> {
        if !valid_id(id) || !self.exists() {
            return None;
        }
        let c = self.open().ok()?;
        c.query_row(
            &format!("SELECT {} FROM session WHERE id = ?1", Self::COLS),
            [id],
            Self::row,
        )
        .optional()
        .ok()
        .flatten()
    }

    /// Sessions written since `since_ms`, newest first.
    pub fn recent(&self, since_ms: i64, limit: usize) -> Vec<SessionRow> {
        if !self.exists() {
            return Vec::new();
        }
        let Ok(c) = self.open() else {
            return Vec::new();
        };
        let Ok(mut st) = c.prepare(&format!(
            "SELECT {} FROM session WHERE time_updated >= ?1 ORDER BY time_updated DESC LIMIT ?2",
            Self::COLS
        )) else {
            return Vec::new();
        };
        st.query_map(rusqlite::params![since_ms, limit as i64], Self::row)
            .map(|it| it.flatten().collect())
            .unwrap_or_default()
    }

    /// Ids of sub-agent sessions (sessions with a parent), for filtering the session list.
    pub fn child_ids(&self) -> std::collections::HashSet<String> {
        let Ok(c) = self.open() else {
            return Default::default();
        };
        let Ok(mut st) = c.prepare("SELECT id FROM session WHERE parent_id IS NOT NULL") else {
            return Default::default();
        };
        st.query_map([], |r| r.get::<_, String>(0))
            .map(|it| it.flatten().collect())
            .unwrap_or_default()
    }

    /// Direct sub-agent sessions of `id`, oldest first.
    pub fn children(&self, id: &str) -> Vec<SessionRow> {
        if !valid_id(id) {
            return Vec::new();
        }
        let Ok(c) = self.open() else {
            return Vec::new();
        };
        let Ok(mut st) = c.prepare(&format!(
            "SELECT {} FROM session WHERE parent_id = ?1 ORDER BY time_created",
            Self::COLS
        )) else {
            return Vec::new();
        };
        st.query_map([id], Self::row)
            .map(|it| it.flatten().collect())
            .unwrap_or_default()
    }

    /// Every descendant of `id` (sub-agents of sub-agents too) with its depth (1 = direct).
    /// Reuses a single read-only SQLite connection across the traversal.
    pub fn descendants(&self, id: &str) -> Vec<(SessionRow, u32)> {
        if !valid_id(id) || !self.exists() {
            return Vec::new();
        }
        let Ok(c) = self.open() else {
            return Vec::new();
        };
        let sql = format!(
            "SELECT {} FROM session WHERE parent_id = ?1 ORDER BY time_created",
            Self::COLS
        );
        let mut out = Vec::new();
        let mut frontier = vec![(id.to_string(), 0u32)];
        while let Some((cur, depth)) = frontier.pop() {
            if out.len() > 500 || depth > 8 {
                break;
            }
            let Ok(mut st) = c.prepare_cached(&sql) else {
                break;
            };
            let rows: Vec<SessionRow> = st
                .query_map([cur.as_str()], Self::row)
                .map(|it| it.flatten().collect())
                .unwrap_or_default();
            for child in rows {
                frontier.push((child.id.clone(), depth + 1));
                out.push((child, depth + 1));
            }
        }
        out
    }

    /// The session's todo list (`[{content, status, priority}]`).
    pub fn todos(&self, id: &str) -> Vec<Value> {
        let Ok(c) = self.open() else {
            return Vec::new();
        };
        let Ok(mut st) = c.prepare(
            "SELECT content, status, priority FROM todo WHERE session_id = ?1 ORDER BY position",
        ) else {
            return Vec::new();
        };
        st.query_map([id], |r| {
            Ok(json!({
                "content": r.get::<_, String>(0)?,
                "status": r.get::<_, String>(1)?,
                "priority": r.get::<_, String>(2)?,
            }))
        })
        .map(|it| it.flatten().collect())
        .unwrap_or_default()
    }

    /// Live state of a session from its newest message and last write.
    pub fn turn_state(&self, id: &str) -> Option<TurnState> {
        if !valid_id(id) {
            return None;
        }
        let c = self.open().ok()?;
        let session_updated: i64 = c
            .query_row(
                "SELECT time_updated FROM session WHERE id = ?1",
                [id],
                |r| r.get(0),
            )
            .optional()
            .ok()??;
        Self::turn_state_on(&c, id, session_updated)
    }

    /// Batch `turn_state` for many rows on a single connection. Rows whose `updated_ms` is older
    /// than `live_cutoff_ms` can never be observed live and skip the per-row message/part queries,
    /// using `updated_ms` directly as `last_write_ms`.
    pub fn turn_states_for(
        &self,
        rows: &[SessionRow],
        live_cutoff_ms: i64,
    ) -> HashMap<String, TurnState> {
        let mut out = HashMap::with_capacity(rows.len());
        let need_db = rows
            .iter()
            .any(|r| r.updated_ms >= live_cutoff_ms && valid_id(&r.id));
        if !need_db {
            return out;
        }
        let Ok(c) = self.open() else {
            return out;
        };
        for r in rows {
            if r.updated_ms < live_cutoff_ms || !valid_id(&r.id) {
                continue;
            }
            if let Some(st) = Self::turn_state_on(&c, &r.id, r.updated_ms) {
                out.insert(r.id.clone(), st);
            }
        }
        out
    }

    fn turn_state_on(c: &Connection, id: &str, session_updated: i64) -> Option<TurnState> {
        let (data, msg_updated): (String, i64) = match c
            .prepare_cached(
                "SELECT data, time_updated FROM message WHERE session_id = ?1 ORDER BY id DESC LIMIT 1",
            )
            .ok()?
            .query_row([id], |r| Ok((r.get(0)?, r.get(1)?)))
            .optional()
            .ok()?
        {
            Some(x) => x,
            None => {
                return Some(TurnState {
                    last_write_ms: session_updated,
                    ..Default::default()
                })
            }
        };
        let part_updated: i64 = c
            .prepare_cached("SELECT MAX(time_updated) FROM part WHERE session_id = ?1")
            .ok()
            .and_then(|mut st| {
                st.query_row([id], |r| r.get::<_, Option<i64>>(0))
                    .ok()
                    .flatten()
            })
            .unwrap_or(0);
        let v: Value = serde_json::from_str(&data).unwrap_or(Value::Null);
        let assistant = v.get("role").and_then(Value::as_str) == Some("assistant");
        let done = v.pointer("/time/completed").is_some_and(|x| !x.is_null());
        let err_name = v.pointer("/error/name").and_then(Value::as_str);
        let model = match (
            v.get("providerID")
                .or_else(|| v.pointer("/model/providerID"))
                .and_then(Value::as_str),
            v.get("modelID")
                .or_else(|| v.pointer("/model/modelID"))
                .and_then(Value::as_str),
        ) {
            (Some(p), Some(m)) => Some(format!("{p}/{m}")),
            _ => None,
        };
        Some(TurnState {
            // A user message without an answer yet: the turn is starting.
            open: (assistant && !done) || v.get("role").and_then(Value::as_str) == Some("user"),
            error: assistant && err_name.is_some_and(|e| e != "MessageAbortedError"),
            last_write_ms: session_updated.max(msg_updated).max(part_updated),
            model,
            agent: v.get("agent").and_then(Value::as_str).map(String::from),
        })
    }
}

/// Busy / idle of a session OpenCode runs on the computer (no process to ask): a turn being
/// written (newest message open) is `busy` while it was written to in the last 15 minutes (a long
/// tool call, or a permission prompt, writes nothing for a while); an ended turn is `idle` (or
/// `error`) for 2 minutes after the last write. Older: not live.
pub fn observed_status(t: &TurnState, now_ms: i64) -> Option<&'static str> {
    let since = now_ms - t.last_write_ms;
    if t.open && since < 15 * 60 * 1000 {
        Some("busy")
    } else if !t.open && since < 2 * 60 * 1000 {
        Some(if t.error { "error" } else { "idle" })
    } else {
        None
    }
}

/// Follows one session's rows: everything written after the last read is mapped again (event ids
/// come from OpenCode's ids, so a changed part updates its event in place).
pub struct OcTail {
    pub session_id: String,
    pub mapper: OcMapper,
    since: i64,
    /// Row id → `time_updated` already applied, for rows at the `since` boundary.
    seen: HashMap<String, i64>,
    /// Last `opencode.db` + `-wal` file stamp polled; skips opening SQLite when unchanged.
    last_stamp: Option<DbStamp>,
}

impl OcTail {
    pub fn new(session_id: &str, cwd: Option<String>) -> Self {
        Self {
            session_id: session_id.to_string(),
            mapper: OcMapper::new(cwd),
            since: 0,
            seen: HashMap::new(),
            last_stamp: None,
        }
    }

    /// Read what changed since the last call into `log`. Returns whether anything was new.
    pub fn poll(
        &mut self,
        db: &OcDb,
        log: &mut SessionLog,
        publish: bool,
    ) -> rusqlite::Result<bool> {
        let Some(stamp) = db.stamp() else {
            return Ok(false);
        };
        if self.last_stamp.as_ref() == Some(&stamp) {
            return Ok(false);
        }
        let c = db.open()?;
        let mut messages: Vec<(String, Value)> = Vec::new();
        let mut parts: Vec<(String, String, Value)> = Vec::new();
        let mut newest = self.since;
        {
            let mut st = c.prepare(
                "SELECT id, data, time_updated FROM message WHERE session_id = ?1 AND time_updated >= ?2 ORDER BY id",
            )?;
            let rows = st.query_map(rusqlite::params![self.session_id, self.since], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, i64>(2)?,
                ))
            })?;
            for (id, data, upd) in rows.flatten() {
                if self.seen.get(&id) == Some(&upd) {
                    continue;
                }
                self.seen.insert(id.clone(), upd);
                newest = newest.max(upd);
                if let Ok(v) = serde_json::from_str::<Value>(&data) {
                    messages.push((id, v));
                }
            }
        }
        {
            let mut st = c.prepare(
                "SELECT id, message_id, data, time_updated FROM part WHERE session_id = ?1 AND time_updated >= ?2 ORDER BY id",
            )?;
            let rows = st.query_map(rusqlite::params![self.session_id, self.since], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, i64>(3)?,
                ))
            })?;
            for (id, mid, data, upd) in rows.flatten() {
                if self.seen.get(&id) == Some(&upd) {
                    continue;
                }
                self.seen.insert(id.clone(), upd);
                newest = newest.max(upd);
                if let Ok(v) = serde_json::from_str::<Value>(&data) {
                    parts.push((id, mid, v));
                }
            }
        }
        self.last_stamp = Some(stamp);
        if messages.is_empty() && parts.is_empty() {
            return Ok(false);
        }
        feed_rows(&mut self.mapper, &messages, &parts, log, publish);
        if newest > self.since {
            self.since = newest;
            // Rows older than the new boundary can never match it again.
            let since = self.since;
            self.seen.retain(|_, t| *t >= since);
        }
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn statuses_follow_the_newest_message() {
        let now = 10_000_000;
        let busy = TurnState {
            open: true,
            last_write_ms: now - 60_000,
            ..Default::default()
        };
        assert_eq!(observed_status(&busy, now), Some("busy"));
        let stale = TurnState {
            open: true,
            last_write_ms: now - 20 * 60_000,
            ..Default::default()
        };
        assert_eq!(observed_status(&stale, now), None);
        let idle = TurnState {
            last_write_ms: now - 30_000,
            ..Default::default()
        };
        assert_eq!(observed_status(&idle, now), Some("idle"));
        let err = TurnState {
            error: true,
            last_write_ms: now - 30_000,
            ..Default::default()
        };
        assert_eq!(observed_status(&err, now), Some("error"));
        let old = TurnState {
            last_write_ms: now - 3 * 60_000,
            ..Default::default()
        };
        assert_eq!(observed_status(&old, now), None);
    }

    #[test]
    fn placeholder_titles_are_not_titles() {
        assert!(is_placeholder_title(
            "New session - 2026-12-01T15:27:41.872Z"
        ));
        assert!(is_placeholder_title(
            "Child session - 2026-12-01T15:27:41.872Z"
        ));
        assert!(!is_placeholder_title("Fix the login bug"));
    }
}
