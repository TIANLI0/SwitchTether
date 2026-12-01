# OpenCode (`opencode`) on the phone

SwitchTether shows, starts, continues and controls OpenCode sessions from the phone through
OpenCode's own **headless HTTP server** (`opencode serve`, the API its TUI, web UI and SDK use)
and its **database** (read-only). Observed with opencode **1.19.6** on Windows (2026-12-01); the
v1 HTTP API used here is the same in 1.2.x.

## 1. OpenCode's interfaces

| Interface | What it is | Used? |
|---|---|---|
| `opencode serve --hostname 127.0.0.1 --port 0` | HTTP server; Basic auth with `OPENCODE_SERVER_PASSWORD` (user `opencode`, or `OPENCODE_SERVER_USERNAME`); prints `opencode server listening on http://127.0.0.1:<port>`; OpenAPI at `/doc` | **Yes** — sessions SwitchTether runs |
| The TUI's own server (`opencode --port N --hostname 127.0.0.1`) | The interactive TUI runs the same server in-process; with `--port` it listens there | **Yes** — `st-opencode` (opt-in launcher) |
| `$XDG_DATA_HOME/opencode/opencode.db` (default `~/.local/share/opencode/opencode.db`, `OPENCODE_DB` overrides) | SQLite (WAL): `session`, `message`, `part`, `todo` (JSON in `data`, the same objects the server sends without their ids) | **Yes**, read-only — history and live observation |
| `opencode acp` | Agent Client Protocol | No: no question requests, no todo/sub-agent detail; the HTTP API covers everything |

Endpoints used: `POST /session`, `GET /session/{id}`, `POST /session/{id}/fork`, `GET
/session/{id}/message`, `POST /session/{id}/prompt_async` (`parts` text + images as `file`
data URLs, `model {providerID, modelID}`, `agent`, `variant`), `POST /session/{id}/command`,
`POST /session/{id}/summarize`, `revert` / `unrevert`, `share`, `POST /session/{id}/abort`,
`PATCH /session/{id}` (title), `GET /session/{id}/todo`, `GET /session/status`, `GET
/permission`, `POST /permission/{id}/reply {reply: once|always|reject, message?}`, `GET
/question`, `POST /question/{id}/reply {answers: [[label…]…]}` / `reject`, `GET /config/providers`,
`GET /command`, `GET /mcp`, `POST /mcp/{name}/connect`, `GET /event` (server-sent events:
`message.updated`, `message.part.updated`, `message.part.delta`, `session.status` busy / retry /
idle, `session.idle`, `session.error`, `session.updated`, `permission.asked` / `replied`,
`question.asked` / `replied` / `rejected`, `todo.updated`).

Recorded event streams (a real session with a permission, a question, todos, an abort; and
write / edit / a `task` sub-agent) are in
`src-tauri/crates/switchtether-core/tests/fixtures/opencode/`.

## 2. Design

`crates/switchtether-core/src/agents/opencode/` (no Tauri):

- `mapper.rs` — `OcMapper`: messages and parts → SwitchTether events, for database rows and live
  events alike. Ids come from OpenCode's (`ocu:<message>` user, `ocp:<part>` text / reasoning,
  `tc:` / `res:` / `fc:` / `sa:` / `plan:` / `q:` `<callID>`, `usage:<turn>`), so a part seen again
  updates its event in place. Tool names map to categories (`bash` shell, `read`, `write`, `edit`
  / `apply_patch`, `glob` / `grep` search, `webfetch` web, `task` sub-agent, `todowrite` plan,
  `question`); inputs also carry Claude Code's key names (`file_path`, `old_string`, …); `edit`
  diffs come from `metadata.filediff`, `write` from its content; a `task` call is a `subagent` row
  whose `agentId` is the child session; one `usage` row per turn (sum of its steps); a stopped turn
  ends with an `interrupted` marker, other errors are `error` rows; a compaction's summary is a
  `system` `compact_summary`; synthetic user text and a command's expanded prompt are not user
  messages.
- `db.rs` — read-only queries (never the account / credential tables), `OcTail` (rows written
  since the last read), and the live state of a session started elsewhere: its newest message
  open → `busy` (while written to in the last 15 min), ended → `idle` / `error` for 2 min.
- `http.rs` — minimal HTTP/1.1 + SSE client for a loopback server.
- `managed.rs` — `ManagedOpenCode`: one `opencode serve` per session, in the session's folder, on
  127.0.0.1 with a random port and password, in a job object / process group (killed with
  SwitchTether). The same client attaches to a TUI's server (`st-opencode`).

Hub: sessions are `opencode:<ses_…>` (OpenCode's own id); listed from the database (sub-agent
sessions only under their parent); continued (`session_for_send`, `resumeFrom`) on a new server
under the same id; `mode: "fork"` uses OpenCode's fork. Permission modes: `default` (the `build`
agent; OpenCode asks where the user's config says `ask`), `acceptEdits` (edit requests approved by
SwitchTether), `plan` (OpenCode's `plan` agent), `bypassPermissions` (every request approved, like
`opencode --auto`; terminal step-up). Files attached from the phone may be read without a prompt
(`external_directory` requests inside the attachments folder). Model ids are `provider/model`;
efforts are the model's variants (`GET /config/providers`, or `opencode models --verbose` when no
session runs). Session tools: `commands` (built-ins `compact`, `undo`, `redo`, `share`, `unshare` +
the server's commands, MCP prompts and skills), `permission_mode`, `context_usage`, `task_output`,
`plan` (todos), `mcp_status`, `mcp_reconnect`, `rename`, `export`; the Agent map can stop a
sub-agent (abort of its session).

`st-opencode` (Settings → Remote → terminal launchers): switchtether-shim runs the TUI in its PTY
(mirrored like `st-claude`) and, unless the user passed `--port` / `--hostname`, adds `--port
<free> --hostname 127.0.0.1` with a random `OPENCODE_SERVER_PASSWORD` (an existing one is kept)
and reports them to the desktop's attach broker (loopback, token). Once the TUI's conversation is
found (newest session of its folder written since it started), the phone's messages, approvals,
answers, interrupt, model and mode go through that server; the TUI shows them as its own. Without a
server the TUI is typed into and the conversation is read from the database.

## 3. Verification (2026-12-01, opencode 1.19.6, model `opencode/deepseek-v4.1-flash-free`)

- `cargo run -p switchtether-core --example opencode_smoke` (through the hub, scratch folder):
  new session answered; models (11, source agent), commands, context usage, MCP status, plan,
  rename; an `external_directory` permission request approved from the phone, a second answer
  refused `409 {resolvedBy: "phone"}`, the file was read; the `question` tool answered `{q0:
  "Blue"}` from the phone and the answer used it; server stopped → the next message continued the
  same `opencode:<id>` on a new server and remembered the first answer; interrupt mid-answer →
  `interrupted`; `/compact` → compaction and its summary; fork → a new session with the history.
- `cargo run -p switchtether-core --example opencode_tty_smoke` (real TUI in the shim's PTY,
  headless): first message typed into the TUI; the conversation was matched and then controlled
  through the TUI's server: a permission request approved from the phone, the answer arrived,
  context usage read; closing the TUI ended the session; no process left behind.
- Unit tests: `agents::opencode::*` (recorded streams through the mapper; database rows give the
  same timeline; hub history, sub-agents, live observation and tailing on a sandbox database;
  `ManagedOpenCode` against a fake server: prompt body, first answer wins, answered elsewhere,
  questions, acceptEdits auto-approval, plan agent, server commands, interrupt).

Not verified live: images sent from the phone, `/undo` / `/redo` / `/share`, MCP reconnect, a
running observed session's `waiting` state (OpenCode keeps open permission requests in memory
only, so a session started elsewhere shows `busy` while it waits), the Android UI on a device.
