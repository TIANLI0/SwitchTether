//! Codex revert creates a new rollout segment with a byte-limited reference to its predecessor.
use super::goal_store::{rollout_home, sqlite_home};
use super::rollout::CodexParser;
use crate::agents::{is_zstd_file, load_file, SessionLog, Tail, MAX_TRANSCRIPT_BYTES};
use crate::error::ApiResult;
use parking_lot::Mutex;
use rusqlite::{Connection, OpenFlags};
use serde_json::Value;
use std::collections::HashSet;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub(super) fn valid_id(id: &str) -> bool {
    !id.is_empty() && id.len() < 128 && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

pub(in crate::agents) fn active_path(home: &Path, thread: &str) -> Option<PathBuf> {
    let db = Connection::open_with_flags(
        sqlite_home(home).join("state_5.sqlite"),
        OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .ok()?;
    db.busy_timeout(std::time::Duration::from_millis(20)).ok()?;
    let path: String = db
        .query_row(
            "SELECT rollout_path FROM threads WHERE id = ?1",
            [thread],
            |r| r.get(0),
        )
        .ok()?;
    let path = std::fs::canonicalize(path).ok()?;
    if !crate::agents::is_rollout_file(&path)
        || !path.is_file()
        || !segment_name_matches(&path, thread)
        || rollout_home(&path)? != std::fs::canonicalize(home).ok()?
    {
        return None;
    }
    Some(path)
}

fn segment_name_matches(path: &Path, thread: &str) -> bool {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    let Some(stem) = name.trim_end_matches(".zst").strip_suffix(".jsonl") else {
        return false;
    };
    let prefix = stem.split_once('_').map_or(stem, |(first, _)| first);
    prefix.ends_with(&format!("-{thread}"))
}

fn reader(path: &Path) -> std::io::Result<Box<dyn Read>> {
    let f = std::fs::File::open(path)?;
    if is_zstd_file(path) {
        Ok(Box::new(zstd::stream::read::Decoder::new(f)?))
    } else {
        Ok(Box::new(f))
    }
}

fn segment_meta(path: &Path, thread: &str) -> Option<Value> {
    let mut header = Vec::new();
    BufReader::new(reader(path).ok()?.take(4 * 1024 * 1024))
        .read_until(b'\n', &mut header)
        .ok()?;
    let v: Value = serde_json::from_slice(&header).ok()?;
    let meta = &v["payload"];
    if v["type"] != "session_meta"
        || meta["session_id"].as_str().or_else(|| meta["id"].as_str()) != Some(thread)
    {
        return None;
    }
    Some(meta.clone())
}

fn base(path: &Path, thread: &str) -> Option<(String, u64)> {
    let meta = segment_meta(path, thread)?;
    let id = meta.pointer("/history_base/thread_id")?.as_str()?;
    valid_id(id).then_some((
        id.to_owned(),
        meta.pointer("/history_base/end_byte_offset")?.as_u64()?,
    ))
}

fn predecessor(home: &Path, thread: &str, segment: &str) -> Option<PathBuf> {
    let suffix = if segment == thread {
        thread.to_owned()
    } else {
        format!("{thread}_{segment}")
    };
    let canonical_home = std::fs::canonicalize(home).ok()?;
    for dir in ["sessions", "archived_sessions"] {
        let Some(path) = crate::agents::find_rollout_in(&home.join(dir), &suffix) else {
            continue;
        };
        let path = std::fs::canonicalize(path).ok()?;
        if rollout_home(&path) == Some(canonical_home.as_path())
            && segment_meta(&path, thread).is_some()
        {
            return Some(path);
        }
    }
    None
}

pub(in crate::agents) fn load(
    path: &Path,
    thread: &str,
    log: &Arc<Mutex<SessionLog>>,
) -> ApiResult<Tail> {
    let home = rollout_home(path);
    let path = home
        .and_then(|h| active_path(h, thread))
        .unwrap_or_else(|| path.to_owned());
    let mut chain = Vec::new();
    let mut seen = HashSet::new();
    let mut current = path.clone();
    let mut omitted = false;
    while let Some((id, end)) = base(&current, thread) {
        if end == 0 {
            break;
        }
        if !seen.insert(id.clone()) || chain.len() >= 128 {
            omitted = true;
            break;
        }
        let Some(parent) = home.and_then(|h| predecessor(h, thread, &id)) else {
            omitted = true;
            break;
        };
        if end > MAX_TRANSCRIPT_BYTES
            || chain.iter().map(|(_, size)| size).sum::<u64>() > MAX_TRANSCRIPT_BYTES - end
        {
            omitted = true;
            break;
        }
        chain.push((parent.clone(), end));
        current = parent;
    }
    let mut parser = CodexParser::new();
    for (parent, end) in chain.iter().rev() {
        let mut bytes = Vec::new();
        if reader(parent)
            .and_then(|r| r.take(*end).read_to_end(&mut bytes))
            .is_err()
            || bytes.len() as u64 != *end
        {
            omitted = true;
            continue;
        }
        let mut log = log.lock();
        for line in bytes.split(|b| *b == b'\n') {
            if let Ok(v) = serde_json::from_slice(line) {
                for event in parser.feed(&v) {
                    log.upsert(event, false);
                }
            }
        }
    }
    if omitted {
        let notice = crate::agents::model::EventDraft::new(
            "cx-base-omitted",
            "system",
            crate::util::now_rfc3339(),
            serde_json::json!({"subtype": "truncated", "text": "Part of the earlier Codex history is unavailable."}),
        );
        log.lock().upsert(notice, false);
    }
    load_file(&path, Box::new(parser), log)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn line(v: Value) -> String {
        format!("{v}\n")
    }
    fn header(base: Option<(&str, u64)>) -> String {
        let mut meta = json!({"id":"thread","session_id":"thread"});
        if let Some((id, end)) = base {
            meta["history_base"] = json!({"thread_id":id,"end_byte_offset":end});
        }
        line(json!({"type":"session_meta","payload":meta}))
    }
    fn turn(id: &str, text: &str) -> String {
        line(json!({"type":"event_msg","payload":{"type":"task_started","turn_id":id}}))
            + &line(
                json!({"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":text}]}}),
            )
    }
    #[test]
    fn indexed_head_replays_only_each_retained_prefix() {
        let tmp = tempfile::tempdir().unwrap();
        let day = tmp.path().join("sessions/2026/12/06");
        std::fs::create_dir_all(&day).unwrap();
        let first = day.join("rollout-0-thread.jsonl.zst");
        let second = day.join("rollout-1-thread_mid.jsonl");
        let head = day.join("rollout-2-thread_last.jsonl");
        let a = header(None) + &turn("t1", "first");
        std::fs::write(
            &first,
            zstd::encode_all((a.clone() + &turn("old-1", "discard-one")).as_bytes(), 1).unwrap(),
        )
        .unwrap();
        let b = header(Some(("thread", a.len() as u64))) + &turn("t2", "second");
        std::fs::write(&second, b.clone() + &turn("old-2", "discard-two")).unwrap();
        std::fs::write(
            &head,
            header(Some(("mid", b.len() as u64))) + &turn("t3", "third"),
        )
        .unwrap();
        let db = Connection::open(tmp.path().join("state_5.sqlite")).unwrap();
        db.execute_batch("CREATE TABLE threads(id TEXT,rollout_path TEXT)")
            .unwrap();
        db.execute(
            "INSERT INTO threads VALUES('thread',?1)",
            [head.to_str().unwrap()],
        )
        .unwrap();
        let log = Arc::new(Mutex::new(SessionLog::new("codex:thread", None)));
        let t = load(&first, "thread", &log).unwrap();
        assert_eq!(t.path, std::fs::canonicalize(head).unwrap());
        let messages: Vec<_> = log
            .lock()
            .iter()
            .filter(|e| e.kind == "user_message")
            .map(|e| e.data["text"].clone())
            .collect();
        assert_eq!(
            messages,
            vec![json!("first"), json!("second"), json!("third")]
        );
    }
    /// Supply a scratch rollout and the matching native thread/turns/list response (JSON array of ids).
    #[test]
    #[ignore = "requires a reverted scratch Codex thread and its native retained turn ids"]
    fn recorded_revert_matches_native_retained_turns() {
        let path = PathBuf::from(std::env::var_os("SWITCHTETHER_REVERT_ROLLOUT").unwrap());
        let thread = std::env::var("SWITCHTETHER_REVERT_THREAD").unwrap();
        let ids: HashSet<String> =
            serde_json::from_str(&std::env::var("SWITCHTETHER_REVERT_TURNS").unwrap()).unwrap();
        let log = Arc::new(Mutex::new(SessionLog::new("codex:revert", None)));
        load(&path, &thread, &log).unwrap();
        let retained: HashSet<_> = log
            .lock()
            .iter()
            .filter(|e| e.kind == "user_message")
            .filter_map(|e| e.turn_id.clone())
            .collect();
        assert_eq!(retained, ids);
    }
}
