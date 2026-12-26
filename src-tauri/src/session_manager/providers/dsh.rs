//! Read-only DeepSeek Harness session browser; native Web UI owns resume/delete.
use super::{blocks, utils};
use crate::session_manager::{
    model::{ContentRef, MessageMeta, SessionBlock, ToolStatus},
    SessionMessage, SessionMeta,
};
use serde_json::Value;
use std::{
    collections::HashSet,
    fs,
    io::Read,
    path::{Path, PathBuf},
};

const MAX_BYTES: u64 = 128 * 1024 * 1024;

pub fn session_roots() -> Vec<PathBuf> {
    vec![crate::dsh_config::data_dir().join("sessions")]
}

fn generation(path: &Path) -> Option<u64> {
    let name = path.file_name()?.to_str()?;
    name.strip_prefix("session.v")?
        .strip_suffix(".jsonl.zstd")
        .or_else(|| name.strip_prefix("session.v")?.strip_suffix(".jsonl"))?
        .parse()
        .ok()
}

/// Decompress complete independent frames; a partially appended final frame waits for the next scan.
pub(crate) fn read_session(path: &Path) -> Result<Vec<u8>, String> {
    let metadata = fs::metadata(path).map_err(|error| error.to_string())?;
    if metadata.len() > MAX_BYTES {
        return Err("DeepSeek Harness session is too large".into());
    }
    let bytes = fs::read(path).map_err(|error| error.to_string())?;
    if path.extension().is_none_or(|ext| ext != "zstd") {
        return Ok(bytes);
    }
    let mut output = vec![];
    let mut offset = 0;
    while offset < bytes.len() {
        let frame = &bytes[offset..];
        let size = match zstd::zstd_safe::find_frame_compressed_size(frame) {
            Ok(size) => size,
            Err(_) if frame.len() < 4 || frame.starts_with(&[0x28, 0xb5, 0x2f, 0xfd]) => break,
            Err(_) => return Err("Invalid DeepSeek Harness zstd session".into()),
        };
        let decoder =
            zstd::stream::read::Decoder::new(&frame[..size]).map_err(|error| error.to_string())?;
        decoder
            .take(MAX_BYTES + 1 - output.len() as u64)
            .read_to_end(&mut output)
            .map_err(|error| error.to_string())?;
        if output.len() as u64 > MAX_BYTES {
            return Err("DeepSeek Harness session is too large".into());
        }
        offset += size;
    }
    Ok(output)
}

fn files(root: &Path) -> Vec<PathBuf> {
    let mut result = vec![];
    // Native layout is <project>/<session>/session.vN.jsonl[.zstd]. Do not follow directory links.
    for project in fs::read_dir(root)
        .into_iter()
        .flatten()
        .flatten()
        .take(100_000)
    {
        if !project.file_type().is_ok_and(|kind| kind.is_dir()) {
            continue;
        }
        for session in fs::read_dir(project.path())
            .into_iter()
            .flatten()
            .flatten()
            .take(100_000)
        {
            if !session.file_type().is_ok_and(|kind| kind.is_dir()) {
                continue;
            }
            let selected = fs::read_dir(session.path())
                .into_iter()
                .flatten()
                .flatten()
                .filter(|file| file.file_type().is_ok_and(|kind| kind.is_file()))
                .map(|file| file.path())
                .filter_map(|path| generation(&path).map(|version| (version, path)))
                .max_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
            if let Some((_, path)) = selected {
                result.push(path);
            }
        }
    }
    result
}

// SwitchTether: unchanged files are not decompressed and parsed again on every scan (a few
// dozen zstd sessions took seconds per scan, which every session list paid). docs/UPSTREAM_SYNC.md
static PARSE_CACHE: std::sync::LazyLock<utils::FileParseCache> =
    std::sync::LazyLock::new(utils::FileParseCache::new);

pub fn scan_sessions() -> Vec<SessionMeta> {
    scan_cached(&PARSE_CACHE, &session_roots()[0])
}

#[cfg(test)]
fn scan(root: &Path) -> Vec<SessionMeta> {
    scan_cached(&utils::FileParseCache::new(), root)
}

fn scan_cached(cache: &utils::FileParseCache, root: &Path) -> Vec<SessionMeta> {
    cache.scan_with_status(
        files(root),
        |path| {
            // A file that cannot be read now (busy, too large) is not remembered as "no session".
            let data = read_session(path).map_err(std::io::Error::other)?;
            Ok(session_meta(path, &data))
        },
        &mut utils::ScanStatus::default(),
    )
}

// SwitchTether: lightweight typed metadata scan avoids building full SessionBlock/Value trees
// for every assistant response and tool output during directory scans. docs/UPSTREAM_SYNC.md
#[derive(serde::Deserialize)]
#[serde(untagged)]
enum OptStr {
    Str(String),
    Other(serde::de::IgnoredAny),
}

impl OptStr {
    fn as_str(&self) -> Option<&str> {
        match self {
            Self::Str(s) => Some(s.as_str()),
            Self::Other(_) => None,
        }
    }
}

#[derive(serde::Deserialize)]
#[serde(untagged)]
enum OptI64 {
    Int(i64),
    Other(serde::de::IgnoredAny),
}

impl OptI64 {
    fn as_i64(&self) -> Option<i64> {
        match self {
            Self::Int(n) => Some(*n),
            Self::Other(_) => None,
        }
    }
}

#[derive(serde::Deserialize)]
#[serde(untagged)]
enum SurfaceOp {
    Obj {
        #[serde(default)]
        op: Option<OptStr>,
    },
    Other(serde::de::IgnoredAny),
}

#[derive(serde::Deserialize)]
#[serde(untagged)]
enum OptSource {
    Obj {
        #[serde(default)]
        kind: Option<OptStr>,
    },
    Other(serde::de::IgnoredAny),
}

struct IsString(bool);

impl<'de> serde::Deserialize<'de> for IsString {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct Visitor;
        impl<'de> serde::de::Visitor<'de> for Visitor {
            type Value = IsString;

            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("any JSON value")
            }

            fn visit_str<E>(self, _: &str) -> Result<Self::Value, E> {
                Ok(IsString(true))
            }

            fn visit_borrowed_str<E>(self, _: &'de str) -> Result<Self::Value, E> {
                Ok(IsString(true))
            }

            fn visit_string<E>(self, _: String) -> Result<Self::Value, E> {
                Ok(IsString(true))
            }

            fn visit_bool<E>(self, _: bool) -> Result<Self::Value, E> {
                Ok(IsString(false))
            }

            fn visit_i64<E>(self, _: i64) -> Result<Self::Value, E> {
                Ok(IsString(false))
            }

            fn visit_u64<E>(self, _: u64) -> Result<Self::Value, E> {
                Ok(IsString(false))
            }

            fn visit_f64<E>(self, _: f64) -> Result<Self::Value, E> {
                Ok(IsString(false))
            }

            fn visit_unit<E>(self) -> Result<Self::Value, E> {
                Ok(IsString(false))
            }

            fn visit_none<E>(self) -> Result<Self::Value, E> {
                Ok(IsString(false))
            }

            fn visit_some<D2: serde::Deserializer<'de>>(
                self,
                d: D2,
            ) -> Result<Self::Value, D2::Error> {
                <serde::de::IgnoredAny as serde::Deserialize>::deserialize(d)?;
                Ok(IsString(false))
            }

            fn visit_seq<A: serde::de::SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> Result<Self::Value, A::Error> {
                while seq.next_element::<serde::de::IgnoredAny>()?.is_some() {}
                Ok(IsString(false))
            }

            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                mut map: A,
            ) -> Result<Self::Value, A::Error> {
                while map
                    .next_entry::<serde::de::IgnoredAny, serde::de::IgnoredAny>()?
                    .is_some()
                {}
                Ok(IsString(false))
            }
        }
        d.deserialize_any(Visitor)
    }
}

#[derive(serde::Deserialize)]
struct MetaHeader {
    #[serde(rename = "type", default)]
    kind: Option<OptStr>,
    #[serde(default)]
    id: Option<OptStr>,
    #[serde(default)]
    cwd: Option<OptStr>,
    #[serde(rename = "createdAt", default)]
    created_at: Option<OptI64>,
    #[serde(default)]
    origin: Option<OptStr>,
    #[serde(rename = "delegationDepth", default)]
    delegation_depth: Value,
}

#[derive(serde::Deserialize)]
struct UserContentPart {
    #[serde(rename = "type", default)]
    kind: Option<OptStr>,
    #[serde(default)]
    text: Option<OptStr>,
    #[serde(default)]
    name: Option<OptStr>,
}

#[derive(serde::Deserialize)]
#[serde(untagged)]
enum UserContent {
    Parts(Vec<UserContentPart>),
    Other(serde::de::IgnoredAny),
}

#[derive(serde::Deserialize)]
struct AssistantContentPart {
    #[serde(rename = "type", default)]
    kind: Option<OptStr>,
    #[serde(default)]
    text: Option<IsString>,
}

#[derive(serde::Deserialize)]
#[serde(untagged)]
enum AssistantContent {
    Parts(Vec<AssistantContentPart>),
    Other(serde::de::IgnoredAny),
}

#[derive(serde::Deserialize)]
struct MetaMessage {
    #[serde(default)]
    id: Option<OptStr>,
    #[serde(default)]
    content: Option<AssistantContent>,
}

#[derive(serde::Deserialize)]
#[serde(untagged)]
enum OptMetaMessage {
    Obj(MetaMessage),
    Other(serde::de::IgnoredAny),
}

#[derive(serde::Deserialize)]
struct MetaData {
    #[serde(default)]
    id: Option<OptStr>,
    #[serde(default)]
    source: Option<OptSource>,
    #[serde(default)]
    content: Option<UserContent>,
    #[serde(default)]
    message: Option<OptMetaMessage>,
}

#[derive(serde::Deserialize)]
#[serde(untagged)]
enum OptMetaData {
    Obj(MetaData),
    Other(serde::de::IgnoredAny),
}

#[derive(serde::Deserialize)]
struct MetaRecord {
    #[serde(rename = "type", default)]
    kind: Option<OptStr>,
    #[serde(default)]
    time: Option<OptI64>,
    #[serde(rename = "surfaceOp", default)]
    surface_op: Option<SurfaceOp>,
    #[serde(default)]
    data: Option<OptMetaData>,
}

fn session_meta(path: &Path, data: &[u8]) -> Option<SessionMeta> {
    let mut lines = data.split(|byte| *byte == b'\n');
    let header: MetaHeader = serde_json::from_slice(lines.next()?).ok()?;
    if !matches!(
        header.kind.as_ref().and_then(OptStr::as_str),
        Some("session" | "header")
    ) {
        return None;
    }
    // A parent alone also identifies ordinary rewind and side conversations.
    if header.origin.as_ref().and_then(OptStr::as_str) == Some("subagent")
        || header
            .delegation_depth
            .as_u64()
            .is_some_and(|depth| depth > 0)
    {
        return None;
    }
    let id = header
        .id
        .as_ref()
        .and_then(OptStr::as_str)
        .filter(|id| !id.is_empty())?
        .to_string();

    let mut seen: HashSet<String> = HashSet::new();
    let mut title: Option<String> = None;
    let mut last_active_at: Option<i64> = None;

    for line in data.split_inclusive(|byte| *byte == b'\n') {
        if !line.ends_with(b"\n") {
            break;
        }
        let record: MetaRecord = serde_json::from_slice(line).ok()?;
        if matches!(
            record.surface_op,
            Some(SurfaceOp::Obj { op: Some(ref op) }) if op.as_str() == Some("replace")
        ) {
            continue;
        }
        let kind = record.kind.as_ref().and_then(OptStr::as_str).unwrap_or("");
        let data_obj = match record.data {
            Some(OptMetaData::Obj(ref d)) => Some(d),
            _ => None,
        };
        let has_block = match kind {
            "user/message" => {
                let id = data_obj
                    .and_then(|d| d.id.as_ref())
                    .and_then(OptStr::as_str);
                if let Some(id) = id {
                    if !seen.insert(id.to_string()) {
                        continue;
                    }
                }
                let parts = match data_obj.and_then(|d| d.content.as_ref()) {
                    Some(UserContent::Parts(parts)) => parts.as_slice(),
                    _ => &[],
                };
                let mut any_block = false;
                let injected = matches!(
                    data_obj.and_then(|d| d.source.as_ref()),
                    Some(OptSource::Obj { kind: Some(k) }) if k.as_str().is_some_and(|s| s != "user")
                );
                let mut text_parts: Vec<String> = Vec::new();
                for part in parts {
                    match part.kind.as_ref().and_then(OptStr::as_str) {
                        Some("text") => {
                            if let Some(text) = part.text.as_ref().and_then(OptStr::as_str) {
                                any_block = true;
                                if title.is_none() && !injected && !text.trim().is_empty() {
                                    text_parts.push(text.to_string());
                                }
                            }
                        }
                        Some("thinking" | "reasoning") => {
                            any_block = true;
                        }
                        Some("tool-call") => {
                            any_block = true;
                            if title.is_none() && !injected {
                                let name = part
                                    .name
                                    .as_ref()
                                    .and_then(OptStr::as_str)
                                    .unwrap_or_default();
                                text_parts.push(format!("[Tool: {name}]"));
                            }
                        }
                        _ => {}
                    }
                }
                if any_block && title.is_none() && !injected {
                    let projected = text_parts.join("\n\n");
                    title = Some(utils::truncate_summary(&projected, utils::TITLE_MAX_CHARS));
                }
                any_block
            }
            "assistant/message" => {
                let msg = match data_obj.and_then(|d| d.message.as_ref()) {
                    Some(OptMetaMessage::Obj(m)) => Some(m),
                    _ => None,
                };
                if let Some(id) = msg.and_then(|m| m.id.as_ref()).and_then(OptStr::as_str) {
                    if !seen.insert(id.to_string()) {
                        continue;
                    }
                }
                let parts = match msg.and_then(|m| m.content.as_ref()) {
                    Some(AssistantContent::Parts(parts)) => parts.as_slice(),
                    _ => &[],
                };
                parts
                    .iter()
                    .any(|part| match part.kind.as_ref().and_then(OptStr::as_str) {
                        Some("text") => matches!(part.text, Some(IsString(true))),
                        Some("thinking" | "reasoning" | "tool-call") => true,
                        _ => false,
                    })
            }
            "tool/result" => {
                let msg = match data_obj.and_then(|d| d.message.as_ref()) {
                    Some(OptMetaMessage::Obj(m)) => Some(m),
                    _ => None,
                };
                if let Some(id) = msg.and_then(|m| m.id.as_ref()).and_then(OptStr::as_str) {
                    if !seen.insert(id.to_string()) {
                        continue;
                    }
                }
                true
            }
            _ => continue,
        };
        if !has_block {
            continue;
        }
        if let Some(ts) = record.time.as_ref().and_then(OptI64::as_i64) {
            last_active_at = Some(last_active_at.map_or(ts, |prev| prev.max(ts)));
        }
    }

    Some(SessionMeta {
        provider_id: "dsh".into(),
        session_id: id,
        title,
        summary: None,
        project_dir: header
            .cwd
            .as_ref()
            .and_then(OptStr::as_str)
            .map(str::to_string),
        created_at: header.created_at.as_ref().and_then(OptI64::as_i64),
        last_active_at,
        source_path: Some(path.to_string_lossy().into_owned()),
        resume_command: None,
    })
}

pub fn load_messages(path: &Path) -> Result<Vec<SessionMessage>, String> {
    parse_messages(&read_session(path)?)
}

fn parse_messages(data: &[u8]) -> Result<Vec<SessionMessage>, String> {
    let mut messages = vec![];
    let mut seen = HashSet::new();
    let mut offset = 0;
    for line in data.split_inclusive(|byte| *byte == b'\n') {
        let start = offset;
        offset += line.len();
        // An incomplete JSONL tail is still being written.
        if !line.ends_with(b"\n") {
            break;
        }
        let record: Value =
            serde_json::from_slice(line).map_err(|_| "Invalid DeepSeek Harness session JSONL")?;
        // Replacement copies only alter the model-visible surface. The human
        // transcript retains append-origin messages and full tool outputs.
        if record["surfaceOp"]["op"] == "replace" {
            continue;
        }
        let kind = record["type"].as_str().unwrap_or_default();
        let (raw, pointer, role) = match kind {
            "user/message" => (&record["data"], "/data", "user"),
            "assistant/message" => (&record["data"]["message"], "/data/message", "assistant"),
            "tool/result" => (&record["data"]["message"], "/data/message", "tool"),
            _ => continue,
        };
        if let Some(id) = raw["id"].as_str() {
            if !seen.insert(id.to_string()) {
                continue;
            }
        }
        let mut message_blocks = vec![];
        let reference = |pointer: String| {
            Some(ContentRef::Jsonl {
                offset: start as u64,
                len: line.len() as u32,
                pointer,
            })
        };
        if role == "tool" {
            let text = utils::extract_text(&raw["content"]);
            message_blocks.push(blocks::tool_result_block(
                raw["toolCallId"].as_str().unwrap_or_default(),
                if raw["isError"] == true {
                    ToolStatus::Error
                } else {
                    ToolStatus::Success
                },
                &text,
                || reference(format!("{pointer}/content")),
            ));
        } else {
            for (index, part) in raw["content"].as_array().into_iter().flatten().enumerate() {
                match part["type"].as_str() {
                    Some("text") => {
                        if let Some(text) = part["text"].as_str() {
                            message_blocks.push(SessionBlock::text(text));
                        }
                    }
                    Some("thinking" | "reasoning") => {
                        let field = if part.get("text").is_some() {
                            "text"
                        } else {
                            "thinking"
                        };
                        message_blocks.push(blocks::thinking_block(
                            part[field].as_str().unwrap_or_default(),
                            None,
                            None,
                            || reference(format!("{pointer}/content/{index}/{field}")),
                        ));
                    }
                    Some("tool-call") => {
                        let arguments = blocks::parse_arguments(&part["arguments"]);
                        message_blocks.push(blocks::tool_call_block(
                            blocks::ToolSource::Generic,
                            part["id"].as_str().unwrap_or_default(),
                            part["name"].as_str().unwrap_or_default(),
                            &arguments,
                            || reference(format!("{pointer}/content/{index}/arguments")),
                        ));
                    }
                    _ => {}
                }
            }
        }
        if message_blocks.is_empty() {
            continue;
        }
        let mut message =
            SessionMessage::from_blocks(role, record["time"].as_i64(), message_blocks);
        message.injected = role == "user"
            && raw["source"]["kind"]
                .as_str()
                .is_some_and(|kind| kind != "user");
        let usage = &record["data"]["usage"];
        if role == "assistant" {
            message.meta = Some(MessageMeta {
                model: raw["source"]["model"].as_str().map(str::to_string),
                input_tokens: usage["inputTokens"].as_u64(),
                output_tokens: usage["outputTokens"].as_u64(),
                cache_read_tokens: usage["cacheReadTokens"].as_u64(),
                cache_write_tokens: usage["cacheWriteTokens"].as_u64(),
                ..Default::default()
            });
        }
        messages.push(message);
    }
    blocks::assign_turn_ids(&mut messages);
    Ok(messages)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn fixture() -> Vec<u8> {
        [json!({"type":"session","version":4,"id":"test","cwd":"/project","createdAt":1000}),
         json!({"type":"user/message","seq":1,"surfaceOp":"append","time":1001,"data":{"id":"u","role":"user","source":{"kind":"user"},"content":[{"type":"text","text":"Fix this"}]}}),
         json!({"type":"assistant/message","seq":2,"surfaceOp":"append","time":2000,"data":{"message":{"id":"a","source":{"model":"route:model"},"content":[{"type":"text","text":"Fixed"},{"type":"tool-call","id":"call","name":"read","arguments":"{\"path\":\"test.rs\"}"}]},"usage":{"inputTokens":10,"outputTokens":20,"cacheReadTokens":30}}}),
         json!({"type":"tool/result","seq":3,"surfaceOp":"append","time":2001,"data":{"message":{"id":"result","role":"tool","toolCallId":"call","isError":false,"content":[{"type":"text","text":"contents"}]}}})]
            .iter().map(|line| format!("{line}\n")).collect::<String>().into_bytes()
    }

    #[test]
    fn browser_reads_concatenated_frames_and_ignores_incomplete_tail() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("project/test");
        fs::create_dir_all(&root).unwrap();
        let bytes = fixture();
        let boundary = bytes.iter().position(|byte| *byte == b'\n').unwrap() + 1;
        let mut compressed = zstd::encode_all(&bytes[..boundary], 1).unwrap();
        compressed.extend(zstd::encode_all(&bytes[boundary..], 1).unwrap());
        let tail = zstd::encode_all(b"{\"pending\":true}\n".as_slice(), 1).unwrap();
        compressed.extend(&tail[..tail.len() / 2]);
        let path = root.join("session.v4.jsonl.zstd");
        fs::write(&path, compressed).unwrap();
        assert_eq!(read_session(&path).unwrap(), bytes);
        let sessions = scan(temp.path());
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].title.as_deref(), Some("Fix this"));
        let messages = load_messages(&path).unwrap();
        assert_eq!(messages.len(), 3);
        assert_eq!(
            messages[1].meta.as_ref().unwrap().cache_read_tokens,
            Some(30)
        );
        assert!(matches!(
            messages[1].blocks[1],
            SessionBlock::ToolCall { .. }
        ));
        assert!(matches!(
            messages[2].blocks[0],
            SessionBlock::ToolResult { ref call_id, status: ToolStatus::Success, ref preview, .. }
                if call_id == "call" && preview == "contents"
        ));
    }

    #[test]
    fn subagent_children_are_not_listed_but_rewind_children_are() {
        let temp = tempfile::tempdir().unwrap();
        let body = fixture()
            .splitn(2, |byte| *byte == b'\n')
            .nth(1)
            .unwrap()
            .to_vec();
        for (id, header) in [
            (
                "top",
                json!({"type":"session","version":4,"id":"top","cwd":"/project","createdAt":1000,"delegationDepth":0}),
            ),
            (
                "child",
                json!({"type":"session","version":4,"id":"child","cwd":"/project","createdAt":1000,"parentSession":"top","origin":"subagent","delegationDepth":1}),
            ),
            (
                "depth-only",
                json!({"type":"session","version":4,"id":"depth-only","cwd":"/project","createdAt":1000,"parentSession":"top","delegationDepth":2}),
            ),
            (
                "rewind",
                json!({"type":"session","version":4,"id":"rewind","cwd":"/project","createdAt":1000,"parentSession":"top","origin":"rewind"}),
            ),
        ] {
            let dir = temp.path().join("project").join(id);
            fs::create_dir_all(&dir).unwrap();
            let mut bytes = format!("{header}\n").into_bytes();
            bytes.extend(&body);
            fs::write(dir.join("session.v4.jsonl"), bytes).unwrap();
        }
        let mut ids: Vec<_> = scan(temp.path())
            .into_iter()
            .map(|session| session.session_id)
            .collect();
        ids.sort();
        assert_eq!(ids, ["rewind", "top"]);
    }

    #[test]
    fn duplicate_messages_and_model_only_summaries_are_not_shown() {
        let mut bytes = fixture();
        let original = parse_messages(&bytes).unwrap();
        bytes.extend(format!("{}\n",json!({"type":"assistant/message","seq":4,"data":{"message":{"id":"a","content":[{"type":"text","text":"Duplicate"}]}}})).as_bytes());
        bytes.extend(format!("{}\n",json!({"type":"user/message","seq":5,"surfaceOp":{"op":"replace","startSeq":1,"endSeq":3},"data":{"id":"summary","content":[{"type":"text","text":"Summary"}]}})).as_bytes());
        let parsed = parse_messages(&bytes).unwrap();
        assert_eq!(parsed.len(), 3);
        assert_eq!(
            parsed
                .iter()
                .map(|message| &message.content)
                .collect::<Vec<_>>(),
            original
                .iter()
                .map(|message| &message.content)
                .collect::<Vec<_>>()
        );
        bytes.extend(b"{partial");
        assert_eq!(parse_messages(&bytes).unwrap().len(), 3);
    }

    #[test]
    fn native_tool_results_preserve_errors_empty_results_and_full_content() {
        let output = "failed output\n".repeat(20);
        for content in [json!([]), json!([{"type":"text","text":output}])] {
            let mut bytes = fixture();
            bytes.extend(format!("{}\n", json!({"type":"tool/result","seq":4,"data":{"message":{"id":"failure","role":"tool","toolCallId":"failed-call","isError":true,"content":content}}})).as_bytes());
            let messages = parse_messages(&bytes).unwrap();
            assert_eq!(messages.len(), 4);
            assert_eq!(messages[3].blocks.len(), 1);
            let SessionBlock::ToolResult {
                call_id,
                status: ToolStatus::Error,
                total_len,
                full,
                ..
            } = &messages[3].blocks[0]
            else {
                panic!("expected a native tool error result");
            };
            assert_eq!(call_id, "failed-call");
            let expected = utils::extract_text(&content);
            assert_eq!(*total_len as usize, expected.chars().count());
            if !expected.is_empty() {
                let ContentRef::Jsonl {
                    offset,
                    len,
                    pointer,
                } = full.as_ref().unwrap()
                else {
                    panic!("expected a JSONL content reference");
                };
                let record: Value = serde_json::from_slice(
                    &bytes[*offset as usize..*offset as usize + *len as usize],
                )
                .unwrap();
                assert_eq!(pointer, "/data/message/content");
                assert_eq!(
                    utils::extract_text(record.pointer(pointer).unwrap()),
                    expected
                );
            }
        }
    }

    #[test]
    fn surface_replacements_preserve_original_transcript_and_do_not_claim_message_ids() {
        let mut bytes = fixture();
        let original = parse_messages(&bytes).unwrap();
        let mut expected: Vec<_> = original
            .iter()
            .map(|message| message.content.as_str())
            .collect();
        expected.extend(["Keep this", "After compaction"]);
        for record in [
            json!({"type":"user/message","seq":4,"surfaceOp":"append","data":{"id":"later","content":[{"type":"text","text":"Keep this"}]}}),
            json!({"type":"user/message","seq":5,"surfaceOp":{"op":"replace","startSeq":1,"endSeq":2},"data":{"id":"summary","content":[{"type":"text","text":"Summary"}]}}),
            json!({"type":"user/message","seq":6,"surfaceOp":{"op":"replace","startSeq":5,"endSeq":3},"data":{"id":"summary-2","content":[{"type":"text","text":"New summary"}]}}),
            json!({"type":"tool/result","seq":7,"surfaceOp":{"op":"replace","startSeq":3,"endSeq":3},"data":{"message":{"id":"result","toolCallId":"call","content":[{"type":"text","text":"Trimmed output"}]}}}),
            json!({"type":"assistant/message","seq":8,"surfaceOp":{"op":"replace","startSeq":2,"endSeq":2},"data":{"message":{"id":"after","content":[{"type":"text","text":"Model-only copy"}]}}}),
            json!({"type":"assistant/message","seq":9,"surfaceOp":"append","data":{"message":{"id":"after","content":[{"type":"text","text":"After compaction"}]}}}),
        ] {
            bytes.extend(format!("{record}\n").as_bytes());
        }
        let messages = parse_messages(&bytes).unwrap();
        assert_eq!(
            messages
                .iter()
                .map(|message| message.content.as_str())
                .collect::<Vec<_>>(),
            expected
        );
        assert!(matches!(
            messages[2].blocks[0],
            SessionBlock::ToolResult { ref call_id, ref preview, .. }
                if call_id == "call" && preview == "contents"
        ));
    }
}
