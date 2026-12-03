# Google Antigravity (`agy`) on the phone

SwitchTether starts, continues and controls Antigravity conversations from the phone through
agy's own **Agent Client Protocol server** (`agy acp`). The initial protocol captures used
agy 1.5.9 on Windows. The live tests in §5 use agy 1.5.23.

## 1. agy's control interfaces

`agy --help` (1.5.9) offers three non-interactive ways in:

| Interface | What it is | Used? |
|---|---|---|
| `agy acp` | "Start the Agent Client Protocol (ACP) stdio server": JSON-RPC 2.0, one message per line on stdin/stdout. Flags: `--add-dir`, `--agent`, `--dangerously-skip-permissions`, `--sandbox`, `--gemini_dir`, `--app_data_dir`, `--process-per-session`, … | **Yes** |
| `agy -p` / `--print` with `--output-format stream-json` and `--input-format stream-json` | One process per prompt or an NDJSON turn stream; `--conversation <id>` / `-c` to resume; `--model`, `--effort low\|medium\|high\|xhigh\|max`, `--mode accept-edits\|auto\|plan`. Print mode never asks for permission (upstream notes: a denied tool ends up in `denied_actions`) | No: print mode omits interactive approval requests |
| `agy remote-control start\|status\|stop` | Registers a daemon for Google's own remote-control service | No: a third-party cloud relay, not a local interface |

Everything else (`agy` TUI, `--prompt-interactive`) is interactive; no PTY scraping is used.

### What `agy acp` answered (recorded in `src-tauri/crates/switchtether-core/tests/fixtures/agy/`)

- `initialize` (protocol 1): `agentInfo` "Antigravity ACP Server" 1.5.9; `loadSession: true`;
  `promptCapabilities {image: true, audio: false, embeddedContext: true}`; `sessionCapabilities`
  `resume`, `close`, `load`, `list`, `additionalDirectories`; `authMethods` (Google login, Gemini
  Enterprise, API key, Agent Platform). An already signed-in agy needs no `authenticate` call.
- `session/new {cwd, mcpServers: []}` (≈10–20 s) → `sessionId` (a UUID), `models.availableModels`
  (agy's tiered ids with display names, the `agy models` list), `modes` (`default`,
  `accept-edits`, `auto`, `plan` with agy's descriptions) and `configOptions`: `model` (base models
  such as `gemini-4-neon`, `claude-sonnet-5-5`, `gpt-oss-120b-medium`), `thought_level`
  (`low|medium|high|xhigh`, per model: Gemini 3.8 Flash and the Claude models have no `xhigh`) and
  `mode`. Followed by `available_commands_update` (slash commands and skills) and `usage_update`
  (context used / size).
- `session/set_config_option {configId, value}` → the whole new option list, plus a
  `config_option_update` notification. `session/set_mode {modeId}` → `{}`.
- `session/prompt` → `user_message_chunk` (the prompt echoed), `agent_message_chunk` (streamed text),
  `tool_call` / `tool_call_update` (`toolCallId`, agy tool `name` such as `run_command` /
  `write_file`, ACP `kind` `execute` / `edit` / …, `status` `pending → in_progress → completed`,
  `rawInput`, `rawOutput {output, exit_code}`, `content` with `diff` blocks, `locations`),
  `usage_update`, and finally the reply `{stopReason: "end_turn", usage: {inputTokens, outputTokens,
  cachedReadTokens, cachedWriteTokens, thoughtTokens, totalTokens}}`.
- `session/cancel` (notification) mid-answer → the prompt settles with `stopReason: "cancelled"`.
- `session/request_permission` (agy numbers its own requests with strings: `"id": "1"`) with
  `options [{optionId: "allow", kind: "allow_once"}, {optionId: "deny", kind: "reject_once"}]`,
  sent for `Remove-Item hello.txt` with agy's default permission settings; answering
  `{outcome: {outcome: "selected", optionId: "allow"}}` ran the command. The user's own agy
  configuration on the test machine is `toolPermission: always-proceed`, so with it agy asks nothing.
- `session/resume {sessionId, cwd}` reopens a conversation without replaying it; `session/load`
  replays it as `session/update`s but **leaves out answers** (only prompts, tool calls and error
  texts came back), so it is not used for history. `session/list` lists agy's conversations
  (cwd as `/C:/…` file-URI paths); `session/close` → `{}`.
- Conversations created through ACP are agy's ordinary ones: `brain/<id>/` and
  `conversations/<id>.db` in `~/.gemini/antigravity-cli/`, listed by agy (`session/list`) and by
  CC Switch's session index, so SwitchTether's history shows them too.
- agy does **not** keep the model, thinking level or mode with a conversation: a resumed one starts
  on agy's default model.
- Gemini models answer where Google's API serves the region. On 2026-11-27 the test machine first
  got `FAILED_PRECONDITION (code 400): User location is not supported for the API use` (agy reports
  such errors as answer text); through a supported region the full smoke run (`agy_smoke --
  gemini-3.8-flash low`: new, model/level change, mode, context usage, resume remembering the
  first answer, interrupt) passed, as it did with Claude Sonnet 5.5 through agy.

## 2. Design

- `crates/switchtether-core/src/agents/agy/` (no Tauri): `managed.rs` — `ManagedAgy`, an ACP client
  over `agy acp`'s stdio (or any byte stream, for tests) implementing `ManagedSession`; `transcript.rs` —
  `AgyParser`, rich NDJSON parser for `transcript_full.jsonl` / `transcript.jsonl` (tool calls, diffs,
  reasoning, `update_steps` plans, `ask_question`, background shell tasks, `invoke_subagent` rows, and
  usage); `live.rs` — `AgyObserver`, read-only SQLite + OS watch over `conversation_summaries.db` for
  live run status, generated titles and sub-agent hierarchy; `mod.rs` — `AcpMapper` (ACP updates →
  SwitchTether event kinds), binary lookup (`find_agy_bin`), `agy models` reader, model grouping and
  session tool helpers.
- Events use the generic kinds, so the phone needs no new renderer: text chunks are joined into
  one streaming `assistant_message` / `reasoning` per block, the echoed prompt is the
  `user_message` (with the phone's `clientId`), tool calls are `tool_call` (`tc:<id>`, updated in
  place, category from ACP `kind` and tool name) with a `tool_result` (`res:<id>`, output redacted and clipped),
  diffs are `file_change`, ACP `plan` and `update_steps` are `plan` rows, `invoke_subagent` produces a
  `subagent` row, each turn ends with a `usage` row and the rolling `status` row (`idle`, or `interrupted`
  after a cancel).
- Hub: `POST /v1/sessions {agent: "agy"}` (new, or `resumeFrom` an `agy:` conversation →
  `session/resume`), id `agy:<sessionId>`; history of a continued conversation is preloaded from
  `transcript_full.jsonl` via `AgyParser` (falling back to CC Switch's parser for legacy `.db`-only
  trajectories), and a `system` `continued` row says where the new turns run. External `agy` sessions
  running on the computer are discovered live (`Liveness::Live`, `Control::Observe`), tailed from
  `transcript_full.jsonl`, and refused for `continue` while `busy`. Terminal sessions launched via
  `st-agy` are mirrored through `switchtether-shim` PTY. A message to an agy conversation that is not
  running resumes it (`resume_on_send`); a run that ended here passes on its model, level and mode.
- Models: `GET /v1/agents/agy/models` groups agy's tiered list (`gemini-4-neon-high`, …) into
  models with thinking levels (`efforts`), as agy's own picker does; a running session answers
  from its `availableModels`. Any of the grouped id + effort, a tiered id or a display name is
  resolved against the session's `model` option (`gpt-oss-120b` + `medium` →
  `gpt-oss-120b-medium`). An effort the chosen model does not offer is refused (`422`), not ignored.
- Permission modes: agy's ACP modes as SwitchTether ids — `default`, `acceptEdits`
  (`accept-edits`), `auto`, `plan`, plus `bypassPermissions` (`--dangerously-skip-permissions`,
  gated by the terminal biometric step-up and seamlessly resumed via `session/resume` when toggled
  mid-session) — at start, in `POST …/options` and in the `permission_mode` session tool.
- Session tools (`sessionTools`): `commands` (agy's `available_commands_update`, seeded with agy's
  built-in slash commands before the first turn), `permission_mode`, `context_usage`, `task_output`,
  `plan` (`implementation_plan.md` or `update_steps`), `mcp_status` (`mcp_config.json`, read-only and
  redacted), `rename`, and `export`. Observed/history sessions also expose `task_output`, `plan`,
  `mcp_status`, `export` and full sub-agent trees (`GET …/subagents`).
- Approvals: `session/request_permission` → `approval_request` (first answer wins, `409` with
  `resolvedBy` after); interrupt answers open requests `cancelled` as ACP requires.
- Images: sent as ACP `image` blocks when agy advertises `promptCapabilities.image` (not verified).
- Phone attachments: the attachments folder is passed as `--add-dir`.
- Feature flag `managed_agy` in `GET /v1/capabilities`; the phone's launcher shows the Antigravity
  tab only on a desktop that lists it.
- Nothing of the user's agy configuration, login or settings is written; `agy acp` runs with the
  user's normal agy home, as `agy` in a terminal would.

## 3. Verification

Real agy 1.5.9, signed in, scratch directories under `%TEMP%`, model Claude Sonnet 5.5 (low):

- Raw ACP probe (Python, 8 short runs): initialize, `session/new`, `session/load`, `session/resume`,
  `session/list`, `session/close`, `set_config_option`, `set_mode`, prompts with a shell tool call
  and a file write, cancel mid-answer, and a permission request in an isolated `--gemini_dir`
  (fresh settings, login kept). Recorded and redacted as test fixtures.
- `cargo run -p switchtether-core --example agy_smoke` through the hub, exactly the phone's path:
  new session with model + level + `acceptEdits` → "PELICAN"; live model / level change (Gemini 3.8
  Flash medium and back), `permission_mode`, `context_usage`, `commands`; stop; a message resumed
  the same id `agy:<uuid>` in a new process and the answer was "PELICAN" (context kept); a long
  answer interrupted → status `interrupted`; a permission request (isolated `--gemini_dir`)
  approved from the phone path, second answer `409` with `resolvedBy`, the file was deleted. The
  conversation then appeared in agy's own `session/list`.
- Unit tests: `agents::agy::tests` (recorded streams → events, model grouping and resolution),
  `agents::agy::managed::tests` (the adapter against a fake agy on an in-memory pipe replaying the
  recordings: start options, one prompt at a time, `clientId`, cancel, approval once),
  `api::sessions` fixture `model_options_agy.json` (Rust and Kotlin).

Historical open cases included image prompts, ACP `plan` and `agent_thought_chunk` updates,
mobile UI, macOS and Linux, and resuming an isolated CC Switch API-key profile.
The newer results in §5 cover several of those paths.

## 4. Background tasks and subagents

`manage_task` is a background command operation, distinct from `manage_subagents`.
Both transcript observation and ACP name its list/status/kill/send_input calls, link
task log files to the original background command, and update that command when a
status reply reports completion, failure or cancellation. A RUNNING/PENDING status
header takes precedence over words such as "completed" in the log. Log payloads
use the existing `outputFile` mechanism, restricted to generated task `.log` files
under `brain/<conversation>/.system_generated/tasks/`; traversal is rejected.

Android renders the actions and statuses in English/Chinese, task ids, input text,
task lists and log output as labelled fields. Unknown replies retain the ordinary
text output. This uses existing tool_call/tool_result fields; no wire schema change.
Regression tests cover transcript and ACP status updates and Android argument/output
parsing. For releases that send tool lifecycle events without the result payload, Remote Core reads
the bounded tail of the current conversation's generated transcript. It matches background
commands and management calls by tool name, arguments and time, and updates the existing
ACP card. This also restores subagent IDs from `invoke_subagent` so the child can be linked to
the existing Antigravity subagent tree. Task payloads open from the conversation's own
generated directory.

## 5. Live verification with agy 1.5.23 on Windows

Run `cargo run -p switchtether-core --example agy_smoke` from `src-tauri`.
The smoke test uses a temporary workspace, defaults to Gemini 4 Neon, and fails
when the expected events or result markers are missing. An optional wrapper in
`AGY_SMOKE_APPROVAL_BIN` selects an isolated `--gemini_dir` to exercise approval.

- New session, streamed answer, model and thinking level changes, permission mode,
  context usage and commands. A stopped session resumed under the same ID and
  recalled the previous answer. Interrupt settled a streaming turn.
- A message sent during a streaming response reached agy through a second
  `session/prompt`. agy acknowledged the earlier request and eventually answered
  the steering message. agy can continue emitting output from the earlier request
  before it acts on the new one.
- `ask_question` produced a pending tool update followed by `end_turn`. Remote Core
  accepts the Android question action, sends the choice as the next prompt, and
  records the answer in the card. The live smoke verified the second device's
  conflict response. The Android emulator selected ALBATROSS and received a
  subsequent answer recognizing the selection. A separate ACP probe answered
  two questions in one card.
- Real background commands appeared in the task list and reported status. The
  smoke test read a log marker from `task_output`, sent input to an interactive
  command, read back the input, and verified that cancelling the task marked it
  as interrupted. The Android emulator also opened the task log after a server
  restart. A live subagent card linked to its child ID, and the child's answer
  reached the parent session.
- A red PNG attached through Remote Core was correctly identified. In an isolated
  permission profile, the first approval ran the command and a second answer was rejected.

The mobile integration uses local ACP sessions. Google Remote Control, IDE-only
features, and durable schedule execution across a desktop restart are outside the
verified paths here. macOS, Linux, and physical Android devices still need live tests.
