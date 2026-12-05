# Agent compatibility

Status legend:

- **VERIFIED** — exercised on real software with the evidence listed.
- **PARTIAL** — works with stated limitations.
- **BLOCKED** — not possible through any legitimate, supported interface of the upstream
  client; evidence and reproduction steps are in `docs/research/`.
- **UNTESTED** — implemented or plausible but not exercised end-to-end.

Test machine: Windows 11, Claude Code CLI **2.1.282**, Claude Code VS Code extension
**2.1.323** (bundled CLI 2.1.323), Codex CLI **0.137.0**, Codex Desktop
**26.1106.6628.0** (bundled codex 0.167.0-alpha.4.1). Dates: 2026-11-14.
Update 2026-11-25: Claude Code CLI **2.1.325**, Codex Desktop **26.1117.4957.0** (bundled codex
**0.171.0-alpha.13**, the binary SwitchTether picks for managed Codex sessions; the separate
`OpenAI.CodexPrimaryRuntime` package only ships tools — node, python, git — not Codex).

## 1. Summary

SwitchTether surfaces three kinds of sessions and never presents one as another:

| Kind | Origin label | What the phone can do |
|---|---|---|
| A session you started yourself (terminal CLI, VS Code panel, Codex Desktop) | `cli` / `vscode` / `desktop_app` | **Observe**: discover, read history, near-real-time events. In-place control is **BLOCKED** upstream — unless the takeover hook for that client is on (§6b). |
| A session you started yourself **with the takeover hook on** (§6b) | `cli` / `vscode` / `desktop_app`, `control: full`, `managed: false` | Send, approve, interrupt (terminal: through the mirrored terminal) |
| History indexed by CC Switch (all supported agents) | `unknown`, liveness `ended` | Read |
| A **new session started by SwitchTether** on your request (optionally continuing an old Claude history as a fork) | `managed` | Full control: send, approve, answer, interrupt |

The hard requirement "take over an already running session in place" is **not met** for any
of the four clients, because none of them offers a supported external control interface for
an existing session. SwitchTether does not work around this by injecting into processes,
replacing executables, editing hooks/settings, resuming the same session in a second process
or rewriting transcript files.

## 2. Claude Code CLI (interactive terminal session started by the user)

| Capability | Status | Evidence |
|---|---|---|
| Discover live sessions | VERIFIED | `claude agents --json` (documented as "the supported way to read session state from outside Claude Code") + `~/.claude/sessions/<pid>.json` fallback. Live check on this machine via `dev_client get /v1/sessions` (2 live sessions found). Unit tests `agents::claude::live::*`. |
| Read full history | VERIFIED | Transcript `~/.claude/projects/<proj>/<id>.jsonl` parsed into 1086 normalized events for a real session (tool calls paired with results, 17 file diffs). Unit tests `agents::claude::transcript::*`. Format is internal and may change between versions. |
| Real-time events | PARTIAL | Transcript tailing (≈0.8 s). Completed records only — no token streaming, no visibility of an open permission dialog except `status: waiting` / `waitingFor` from `claude agents --json` / the registry. Status changes are pushed as they happen: an OS change notification for the registry directory (`notify`: ReadDirectoryChangesW / inotify / FSEvents) triggers an immediate re-read; a metadata check every 2 s (0.5 s when no OS watch is available) and a full `claude agents --json` refresh every 4 s are the safety nets (unit test `a_short_turn_between_full_refreshes_is_published`: a 0.3 s turn between polling ticks is published). |
| Send message into the live session | BLOCKED | Interactive input is the TTY of the user's terminal. Cross-session messaging (named pipe) delivers a note "from another session", cannot approve anything and is not a user turn. Remote Control is first-party only and disabled by policy on the test account. Channels require launching with `--channels`. See research §A.2–A.4. |
| Answer questions / approve permissions | BLOCKED | Only hooks configured before launch, channels (launch flag) or the Agent SDK of the owning process can answer. Auto-installing hooks is forbidden by the product requirements. Research §D. |
| Interrupt | BLOCKED | Same. |
| Concurrency control | n/a | — |
| Plugins/skills/MCP/hooks unaffected | VERIFIED (by construction) | SwitchTether never writes `~/.claude` (file policy also denies `.claude/.credentials.json`). |

## 3. Claude Code VS Code extension (panel session)

| Capability | Status | Evidence |
|---|---|---|
| Discover live sessions | VERIFIED | Same registry; entrypoint `claude-vscode` → origin `vscode`. |
| Read full history | VERIFIED | Same transcript format (the extension and CLI share history). |
| Real-time events | PARTIAL | As above. Whether `status` flips to `waiting` for panel permission prompts is UNTESTED (both observed panel sessions only showed `busy`). |
| Send / approve / answer / interrupt | BLOCKED | The panel drives `claude.exe` over private stdin/stdout pipes (`--input-format stream-json --permission-prompt-tool=stdio`). The extension exports no API; its URI handler only pre-fills the prompt box. Research §B. |
| Official extension UI parity | PARTIAL | The phone renders the same structured content natively (messages, thinking, tool calls, diffs, todo plans, questions). Extension-private UI state (open tabs, editor diff view) is not exposed by any interface. |

## 4. Codex CLI

| Capability | Status | Evidence |
|---|---|---|
| Discover live sessions | PARTIAL | No supported registry. Rollout mtime/index only; SwitchTether does not probe `thread-writer-locks` (could block the owner). |
| Read full history | VERIFIED (parser; compressed `rollout-*.jsonl.zst` too: all 247 rollouts of the test machine, 240 of them compressed by Codex Desktop, read without error, 2026-11-25) / PARTIAL (formats) | Rollout parser unit tests (`agents::codex::rollout::*`) for message/function_call/apply_patch/update_plan/token_count; Desktop 0.167 "paginated" rollouts use the same item types. CLI-0.137-written rollouts were not available on the test machine. |
| Real-time events | PARTIAL | Rollout tailing; completed items only, pending approvals invisible. |
| Send / approve / interrupt in the live session | BLOCKED | The interactive TUI of 0.137 runs its app-server in-process. A second app-server calling `thread/resume` on the live thread is rejected: `-32600 "thread <id> already has an active writer"` (verified, research §B.3). |
| Shared background app-server (CLI ≥ 0.157) | UNTESTED | Would allow attach without launch changes on newer CLIs (Unix default; opt-in on Windows). Not implemented: the installed CLI is 0.137 and the daemon is not running. |

## 5. Codex Desktop

| Capability | Status | Evidence |
|---|---|---|
| Discover / history / events | PARTIAL | Same as CLI (rollouts written by its bundled 0.167). |
| Send / approve / interrupt | BLOCKED | Desktop runs a private stdio app-server with no network listener; its ChatGPT remote-control relay protocol is not public. Research §D.1. |
| Resume a Desktop thread in SwitchTether | PARTIAL by design | Codex allows a single writer per thread: while Desktop has the thread open, `thread/resume` is refused and the API answers 409; once it is closed there, SwitchTether can continue it (§6a), and Desktop cannot write to it meanwhile. |

## 6. SwitchTether-managed sessions (new sessions started from the phone)

| Capability | Claude Code | Codex |
|---|---|---|
| Start with the user's normal config, plugins, skills, MCP, hooks | VERIFIED — `--setting-sources user,project,local` | VERIFIED (protocol) — own `codex app-server`, normal `~/.codex` |
| Send message | VERIFIED (live run, model `haiku`, 2026-11-14) | VERIFIED (live, 2026-11-25, codex 0.171, `codex_smoke`) |
| Streaming text | VERIFIED (`stream_event` deltas → in-place updates) | VERIFIED (live: `item/agentMessage/delta`; reasoning and plan deltas implemented, unit-tested) |
| Tool calls + results | VERIFIED | VERIFIED (live: shell commands, results, usage) |
| Approve permission request | VERIFIED (`can_use_tool` → allow → tool ran) | VERIFIED (live: `untrusted` mode, `item/commandExecution/requestApproval` → allow → command ran) |
| First answer wins (second device gets 409 `resolvedBy`) | VERIFIED | Implemented, unit-tested |
| Answer AskUserQuestion | UNTESTED (implemented via `updatedInput.answers`) | Implemented (`item/tool/requestUserInput`), unit-tested |
| Interrupt | VERIFIED (status `interrupted`) | VERIFIED (live: `turn/interrupt` during a running command → `interrupted`) |
| Permission modes at start and mid-session | VERIFIED (live, 2026-11-25, `claude_modes_smoke`: `default` asked → switched to `bypassPermissions` mid-session → no approval, command ran → `auto` → `default` asked again) | VERIFIED (live: `untrusted` asked; `plan` ran a planning turn without approvals or edits; `bypassPermissions` (full access) ran without approvals; `auto` / `readOnly` unit-tested only) |
| Slash commands from the phone | see below | VERIFIED (live: `/status`, `/compact` → compaction, `/review` → review turn with findings, `/mcp`; goal lifecycle through a real app-server with a loopback model; `/rename`, `/plan`, skills unit-tested) |
| Context usage / MCP status tools | VERIFIED | VERIFIED (live: `context_usage` from token usage, `mcp_status` from `mcpServerStatus/list`) |
| Files attached from the phone | PARTIAL — `attachments_reach_the_agent_as_paths_and_images_inline` covers the upload path | Every agent receives file paths in a marked block of the message (PROTOCOL §sessions). Managed Claude Code adds the attachments folder via `--add-dir`. Images ≤ 3 MiB can also arrive inline for Claude Code, Codex and managed dsh when its ACP server advertises image prompts. Path-only sessions may ask for permission to read the file. |
| Slash commands (`/compact`, `/clear`, custom commands, skills, plugin commands) | PARTIAL — the list comes from the process's `initialize` response (`commands`: `name`, `description`, `argumentHint`, `aliases`) plus `slash_commands` of `system`/`init`, replaced by `system`/`commands_changed`, served by the `commands` session tool; a command is run by sending `/name args` as a message. Verified only by unit tests with a fake agent (`commands_tool_lists_what_the_agent_reported`, `initialize_response_and_init_message_fill_the_command_list`, `commands_changed_replaces_the_command_list`, `slash_commands_and_their_local_output`, `stream_json_slash_command_records`, `attached_slash_command_replay_is_not_a_second_bubble`). Read from the Claude Code VS Code extension 2.1.331 (host and webview code), not a live run: the schema it validates the `initialize` response with (`commands: [{name, description, argumentHint, aliases?, builtin?, plugin?}]`, names without a leading slash; `aliases` is passed on, `builtin` / `plugin` are not); `commands_changed` with `commands` in that shape; a slash command is sent as the text of an ordinary user message (the extension checks for a text block starting with `/`); a replayed user message (`isReplay`) keeps the `uuid` it was sent with and its text may change (the webview replaces its bubble's text, and rereads the transcript after a slash command); local output is a user message starting with `<local-command-stdout>` / `<local-command-stderr>` (no `local_command_output` subtype exists in the extension); `isSynthetic` is the stream's `isMeta`. NOT verified with a live Claude Code process: the exact sequence of records a real process emits for `/compact`, a prompt command or a skill. Taken-over VS Code panels: a list only if the IDE's `initialize` response or an `init` message passed through switchtether-shim while attached, else `source: "none"` | n/a (no such list is read from Codex) |
| Continue an old history | PARTIAL — `--resume <id>` continues the same conversation (refused while the original is busy / waiting; a second request while it already runs in SwitchTether returns that session); `--fork-session` on request (§6a) | PARTIAL — `thread/resume` (§6a) |

| Official conversation id (`claude:<uuid>` via `--session-id`; Claude Code's own transcript; listed by `claude --resume`) | VERIFIED (live, 2026-11-21, `resume_smoke`) | VERIFIED (live: `codex:<thread id>`, same id after resume) |
| Change model / effort while running | VERIFIED (live: `set_model` to `sonnet` → next reply from `claude-sonnet-5-5`; `apply_flag_settings {effortLevel}` accepted) | VERIFIED (live, `codex_model_smoke`: Codex's own `turn_context` records show turn 1 on `gpt-6.1-sol` / `low`, turn 2 after the switch on `gpt-6-luna` / `medium`) |
| MCP elicitation (an MCP server asks the user something) | UNTESTED live — shape confirmed against the VS Code extension 2.1.331 host code: `elicitation` control request (`mcp_server_name`, `message`, `mode`, `url`, `elicitation_id`, `requested_schema`, `title`, `display_name`, `description`) → `question` event → `{action: "accept"\|"decline"\|"cancel", content?}` as the response payload (fake-agent tests `elicitation_form_is_a_question_answered_with_typed_content`, `elicitation_single_field_url_cancel_and_decline`, `elicitation_texts_are_redacted_and_urls_checked`). The extension's host answers `{action: "decline"}` when it has no elicitation handler, so the CLI sends the request without the host declaring support; its host aborts a pending elicitation on `control_cancel_request` (SwitchTether resolves the question as `cancelled` and the session goes back to running). Messages and field texts are redacted; only `http(s)` URLs reach the phone. Not known without a live run: which Claude Code versions send `elicitation` at all. Hook callbacks stay declined with an error (`hook_callbacks_are_still_declined`): the phone cannot run a hook | Implemented — `mcpServer/elicitation/request` → `question` event → `{action, content}` (fake app-server test `codex_user_input_elicitation_and_subagent_routing`); UNTESTED live |
| Rewind files (`rewind_files`) | BLOCKED — switched off (`REWIND_FILES_ENABLED = false`); needs `CLAUDE_CODE_ENABLE_SDK_FILE_CHECKPOINTING=1` on the managed process; no live evidence recorded | n/a |
| Resume on send after the process ended (desktop restart) | VERIFIED (live: new hub, same id, `claude --resume <uuid>`, remembered the first turn's code word) | VERIFIED (live: process stopped, next message resumed the thread with `excludeTurns`, same id, remembered the first turn) |

Live evidence command: `cargo run -p switchtether-core --example resume_smoke -- haiku sonnet` (new session with effort
`low` → switch to `sonnet` / `medium` → drop the hub → send to the same id from a fresh hub). Output excerpt (2026-11-21,
Claude Code 2.1.325):

```
1. created id=claude:cde1ab97-… native=cde1ab97-… effort=Some("low")
  assistant (claude-haiku-5-5): ALPHA
   official transcript: Some("C:\\Users\\…\\.claude\\projects\\C--Users-…-Temp--tmpvvKmSh\\cde1ab97-….jsonl")
   model options (source "agent"): default, opus, fable, sonnet, haiku, …, opusplan
2. switched: model=Some("sonnet") effort=Some("medium")
  assistant (claude-sonnet-5-5): BETA
3. after restart: liveness="ended" sendMessage="PARTIAL" eventCount=8
  assistant (claude-sonnet-5-5): ZEBRA-42
   resumed: id="claude:cde1ab97-…" liveness="live" remembers=true
```

SwitchTether no longer sets its own `CLAUDE_CODE_ENTRYPOINT`; Claude Code names stream-json sessions `sdk-cli` itself,
as for the official Agent SDK.

Earlier live evidence command: `cargo run -p switchtether-core --example managed_smoke -- claude haiku`
(with `SMOKE_PROMPT` / `SMOKE_INTERRUPT` variants). Output excerpt:

```
tool_call          "Bash" ["running"] "Create directory switchtether_smoke_dir"
approval_request   "Create directory switchtether_smoke_dir" resolved=false
  -> approve: ok
  -> second answer rejected: Conflict {"resolvedBy":"smoke"}
tool_call          "Bash" ["completed"] …
assistant_message  DONE
status             "idle"
```

### Codex event coverage (2026-12-05)

Compared the 87 server notifications and 19 thread item variants emitted by the experimental schema generators
in CLI 0.173.0 and the Windows desktop bundle 0.173.0-alpha.4.1. These counts describe each installed
schema. Queue, reverted history and host activity coverage was updated on 2026-12-06.

| Event family | Phone behavior and remaining gaps |
|---|---|
| Goals | A compact row above the message input shows status, the objective and numerical usage or elapsed time. Its button pauses or resumes the goal. Slash commands use native get/set/clear. Session detail restores the goal outside the newest event page. Observed threads also reconcile the read-only goals table because a rollout's last status can be stale. |
| Turn and tool activity | A cumulative turn diff opens with file names, hunks, rename/mode and binary change summaries. Hook runs and automatic approval reviews replace their initial row on completion. Nonempty terminal input produces an indicator. Retry notices retain the turn's latest reason. Provider authentication recovery updates a single row from start to completion. |
| Agent messages and subagents | A writable root conversation accepts choices and free text for individual async questions. Submission preserves the composer and associates replies from either client with the original questions. Older events without native question IDs support drafting a reply. Child reasoning and proposed-plan deltas stay under the correct child when item IDs repeat. |
| Command approvals and synchronous input | The phone can select Codex's exact command-prefix and network-host rule proposals. A resolved card identifies the chosen rule. Notification shortcuts follow the offered decisions. Cancelling a synchronous question returns an empty native answer map. MCP forms include the server's introduction. |
| Follow-ups and plan updates | If Codex explicitly rejects a steer because the turn ended, the core can start one turn with the original input. A failed turn start preserves the chosen permission mode for retry. Plan explanations survive history replay. Child plans, incremental patches, retries and errors appear in the corresponding child timeline. |
| Realtime | The phone displays speakers, streaming transcripts, session start/end and errors. Legacy role-based and current item-based transcripts share rows when both arrive. Negotiation and available audio duration are summarized. Microphone capture, playback and SDP/media transport are outside this adapter. |
| Thread workspace state | The desktop queue is readable above the composer, including attachment counts. Suggestions can be copied to the draft. Environment, attachment, project, section, read state, closure, archive and deletion changes update per-thread rows. These are read-only projections. |
| Reverted turns | Managed or attached threads read every page of the native retained-turn index before pruning reverted rows and their children. Android refreshes its event page. For observed sessions the adapter follows the active rollout and the retained byte prefix of each predecessor, including compressed files. |
| Host and model | `/status` shows the latest observed account, rate limit, MCP, sandbox, process and watcher state. The report omits credentials, authentication URLs, process output and watched paths. Thread-scoped MCP notifications, model verification, moderation receipt and active safety buffering have conversation rows. |
| Legacy aliases and raw items | The standalone compaction notification and structured item share a per-turn row. Unmatched function outputs expose a bounded preview and image count. Idle `sleep` items and unrecognized realtime payloads are quiet. |

References include [the official goal lifecycle](https://github.com/openai/codex/blob/main/codex-rs/tui/src/app/thread_goal_actions.rs),
[the Codex goal guide](https://developers.openai.com/cookbook/examples/codex/using_goals_in_codex),
[CodexMonitor's event inventory](https://github.com/Dimillian/CodexMonitor/blob/main/docs/app-server-events.md),
[codex_web_ui's command support](https://github.com/nathan-chappell/codex_web_ui) and
[ChatGPT Desktop's activity timeline and task controls](https://help.openai.com/en/articles/20001530-getting-started-with-your-dot).

## 6a. Continuing an externally started session ("接续会话")

Because in-place control of the original process is BLOCKED, SwitchTether offers the strongest
legitimate alternative: the **same conversation** continues in a new SwitchTether-owned process.

| | Claude Code (CLI / VS Code) | Codex (CLI / Desktop) |
|---|---|---|
| Mechanism | `claude --resume <same id>` (no fork) with the user's settings | `thread/resume` on SwitchTether's own `codex app-server` |
| Status | **PARTIAL — VERIFIED live** (2026-11-14): an external `claude -p` session was told a code word; continuing it from SwitchTether answered with that word, and the new turn was appended to the original transcript file | PARTIAL — implemented; not run live (no isolated authenticated Codex home) |
| Safety guard | refused while the original is `busy`/`waiting` (unit test `continuing_a_busy_external_session_is_refused`) | Codex itself refuses while the thread is open elsewhere ("active writer"), surfaced as 409 |
| Limitations | the original window (terminal / VS Code panel) does not show the phone's turns and must not be used at the same time; it is not an in-place takeover | the original client cannot write to the thread while SwitchTether holds it |

## 6b. Takeover of sessions you start yourself ("接管")

On by default, under the user's control per client in Settings → Remote → "Take over sessions I
start myself". At first run (new installs, and once for existing installs that never used the
switches) SwitchTether turns on every hook whose target is present and unset, through the same
code path as the switches: it backs up first, never replaces a value the user set (an existing
wrapper or `CODEX_CLI_PATH` is skipped), and skips missing clients. A marker
(`~/.switchtether/remote/takeover-defaults.json`) makes this happen once: a switch the user
turns off stays off. If `~/.switchtether/remote/takeover.json` already exists the user's
switches are kept as they are. Not run under `CC_SWITCH_TEST_HOME`. Each switch
points the client at `switchtether-shim`, a pass-through wrapper shipped with SwitchTether
(copied to `~/.switchtether/bin`). The shim starts the real agent, forwards everything between
the client and the agent unchanged, and mirrors the traffic to SwitchTether's local attach
broker; the phone's input is injected into the same stream. If SwitchTether is not running the
shim only passes through. Nothing is injected into running processes: the hook applies to
sessions started after it is turned on.

| Client | Hook (on by default once, backed up, unset values only, removed exactly) | Phone can | Status / evidence (2026-11-14) |
|---|---|---|---|
| Claude Code in VS Code (and Insiders, Cursor, Windsurf, VSCodium) | `claudeCode.claudeProcessWrapper` in the editor's user `settings.json`; never replaces an existing wrapper | send, approve / deny (first answer wins; the IDE dialog is dismissed with `control_cancel_request`), interrupt; prompts typed in the IDE appear on the phone; model, effort and permission mode from the phone (the IDE's own control requests, through the shim) and changes made in the IDE followed on the phone; answers chosen in the IDE shown on the phone's card (test `attached_claude_session_changes_model_and_follows_the_ide`). Switching the panel to `bypassPermissions` works only if the extension launched it with "allow dangerously skip permissions"; otherwise Claude Code's refusal is shown. When the panel is closed, the next phone message resumes the conversation under the same id | **PARTIAL** — verified live with the shim wrapping real `claude` and a test harness speaking the extension's stream-json protocol: phone approval ran the command and dismissed the host's dialog, a phone message produced a turn whose output reached the host, the session ended when the host closed. Inside the real VS Code extension: UNTESTED (needs the user to open a new panel). Interrupt: implemented, not exercised live. |
| Codex Desktop (Windows) | user environment variable `CODEX_CLI_PATH` (refused if already set); restart Codex Desktop | every thread loaded in Desktop: send (`turn/start`, `turn/steer`), approve (Desktop gets `serverRequest/resolved`), interrupt, model / effort / permission mode for the phone's turns, Codex commands and skills; approvals and answers given in Desktop show their decision on the phone; settings changed in Desktop (`thread/settings/updated`) are followed. After Desktop is closed the next phone message resumes the thread under the same id (unit-tested) | **PARTIAL** — verified live with Codex Desktop's own bundled `codex.exe` 0.167 behind the shim and a harness playing Desktop: phone approval ran the command, a phone message produced a turn streamed to the host. Real Codex Desktop launching the shim: UNTESTED (needs a Desktop restart). |
| Terminal | `st-claude` / `st-codex` / `st-agy` launchers in `~/.switchtether/bin` (Windows: added to the user PATH). Plain `claude` / `codex` / `agy` are never redirected | the TUI is mirrored as an external terminal (step-up gated like any terminal); messages are typed into the TUI (bracketed paste + Enter; `!` shell lines refused); Esc interrupts; prompts are answered in the terminal view; conversation read from the transcript once the session id is matched (pid / cwd) | **PARTIAL** — real `claude` TUI rendered through the shim's PTY and mirrored (folder-trust screen captured); typing/size/exit covered by `tests/attach_broker.rs`. Typing into a live authenticated TUI: UNTESTED. |

Attached sessions are listed with their real origin (`vscode`, `desktop_app`, `cli`),
`control: "full"` and `managed: false`; they are never labelled `managed`, and quitting
SwitchTether never stops them. The observed id (`claude:<id>` / `codex:<id>`) of the same
conversation resolves to the attached session.

## 7. Other agents (Gemini CLI, …)

History from CC Switch's session index is shown read-only (`readHistory: PARTIAL`, plain
role/text). No live control.

Google Antigravity (`agy`) history is read the same way (JSONL transcripts and trajectory
databases through CC Switch's parser, also covered by content search); unlike the others it can be
started and continued from the phone, see the next section.

### Google Antigravity (`agy`)

Details and evidence: [AGY_REMOTE.md](AGY_REMOTE.md). agy 1.5.9, Windows, signed-in account.

| Capability | Status | How |
|---|---|---|
| History, search & live observation of the user's conversations | VERIFIED (history) / PARTIAL (live observation) | `AgyParser` parses `brain/<id>/.system_generated/logs/transcript_full.jsonl` (tool calls, file diffs, reasoning, `update_steps` plans, background shells, sub-agents, token usage; legacy `.db` trajectories fall back to CC Switch's parser) and tails open sessions live; `AgyObserver` reads `conversation_summaries.db` read-only + OS file notifications (`CASCADE_RUN_STATUS_RUNNING`, `not_fully_idle`, titles, sub-agent hierarchy) |
| Terminal takeover (`st-agy`) | PARTIAL | Opt-in `st-agy` launcher mirrors the TUI via `switchtether-shim` PTY and tails `transcript_full.jsonl` once matched by `cwd` |
| Sub-agents & Agent map | PARTIAL | Child conversations (`parent_conversation_id`, `nesting_depth >= 1`) excluded from top-level list and served via `GET …/subagents` & `GET …/subagents/{agentId}/events` |
| Managed sessions: new, send, live events, interrupt | VERIFIED — real agy through the hub (`examples/agy_smoke.rs`): answer streamed, tool calls, cancel mid-answer → `interrupted` | SwitchTether's own `agy acp` process (Agent Client Protocol v1, stdio): `session/new`, `session/prompt`, `session/cancel`; the user's normal agy login and settings, nothing written |
| Continue a conversation (`resumeFrom`, or a message to history) | VERIFIED — stopped run resumed under the same `agy:<id>`, the answer used the earlier turn | `session/resume` in a new `agy acp`; rich history preloaded via `AgyParser` (refused while external session is `busy`); a `continued` row says that an Antigravity window still showing it does not see the new turns |
| Approvals | VERIFIED — permission request (agy with default permission settings in an isolated `--gemini_dir`) approved from the phone path, second answer `409` | `session/request_permission` → `approval_request`; agy asks only where its own permission settings say so (`toolPermission: always-proceed` asks nothing) |
| Model / thinking level / mode / session tools | VERIFIED — set at start and changed while running | `session/set_config_option` (`model`, `thought_level`), `session/set_mode` (`default`, `accept-edits`, `auto`, `plan`) plus `bypassPermissions` (`--dangerously-skip-permissions`, terminal step-up gated); session tools `commands`, `permission_mode`, `context_usage`, `task_output`, `plan`, `mcp_status`, `rename`, `export` |
| Questions | VERIFIED on Windows with agy 1.5.23 and the Android emulator | Pending `ask_question` updates become a question card. Submitting a choice sends the next ACP prompt. The first answer wins. |
| Images | VERIFIED through Remote Core on Windows with agy 1.5.23 | A Gemini model identified the color of an attached PNG via ACP `image` input. |
| Answers of Gemini models | VERIFIED — `agy_smoke -- gemini-3.8-flash low` (new, change model/level, resume, interrupt) | Needs a region Google's API serves; otherwise agy answers with `User location is not supported`, shown as its answer text |

## 8. What would unblock in-place takeover

| Client | Interface that would be needed | Status upstream |
|---|---|---|
| Claude Code | A documented local control socket for interactive sessions (inject user turn, answer `can_use_tool`, interrupt), or third-party access to Remote Control | Not available; channels exist but require a launch flag |
| VS Code extension | An exported extension API (`exports`) for send/approve/interrupt | Not available |
| Codex CLI | Default shared app-server on all platforms (≥ 0.157 has it on Unix) | Available on newer CLIs; SwitchTether could attach via `thread/resume` on the shared server — follow-up work |
| Codex Desktop | Opt-in local app-server sharing (`CODEX_APP_SERVER_USE_LOCAL_DAEMON`) on Windows | Present only on non-Windows behind an opt-in variable |

## DeepSeek Harness (`dsh`)

| Capability | Status | How |
|---|---|---|
| History / live view of the user's own sessions | PARTIAL — checked read-only against real sessions on the development machine | `$DSH_HOME/sessions/<project>/<session>/session.vN.jsonl[.zstd]`, independent zstd frames tailed frame by frame. Live (observe) state comes from the log's last turn, read incrementally: an open turn (`turn/start` without `turn/end`) is busy while the log was written in the last 10 min (long tool calls write nothing for a while); an ended turn is idle (or `error`) for 2 min after the last write, then the session counts as ended. `turn/end` kinds seen in real logs: `completed`, `interrupted`, `aborted` (`reason.kind: "user"`, a stop in the dsh UI) and `error` (e.g. 402 quota) — `interrupted` / `aborted` add an "interrupted" marker, `error` an error row; managed and plugin-attached sessions take busy / idle from the same turn state (unit tests `every_turn_end_kind_is_reported`, `observed_dsh_status_follows_the_last_turn`). Model-only context (`time-context`, `skill-catalog`, …) and `surfaceOp: replace` copies are skipped. Title = the latest `session/title` (dsh's fallback, its generated title or a rename in dsh), model / effort from `request/header` / `model/selection` (also for managed and plugin-attached sessions); an approval open in dsh makes an observed session `waiting`. Slash commands, plan (`todo/write`), compaction, retries, goals, presented files, per-turn usage and approvals answered in dsh are shown (unit tests `dsh_title_model_and_effort_follow_the_log`, `other_dsh_records_reach_the_timeline`; titles checked read-only against the real logs). |
| Sub-agent branches | PARTIAL — real session with a `subagent_fork` child | Children are sessions of their own (`parentSession`, `delegationDepth`); listed only under their parent. |
| Managed sessions (new / continue) | PARTIAL — live: `session/new` + `session/prompt` through SwitchTether's own `dsh --profile acp`, user message read back from the log; the model call itself failed with "Insufficient Balance" on the freshly initialised `acp` profile (account routing), so a full answer, approvals and cancel are not yet verified | ACP v1 over stdio: `initialize`, `session/new` / `session/resume`, `session/prompt` (one at a time), `session/cancel`, `session/request_permission` → approval cards. The timeline is the persisted log. Uses the user's existing `acp` profile (initialised by dsh on first use; CC Switch adds providers to initialised profiles). |
| Control of the user's own `dsh web` sessions | PARTIAL — bridge plugin installed and removed in a sandbox `DSH_HOME` with dsh's own plugin manager; it loaded in `dsh web` and connected to the attach broker; plugin logic (prompt, cancel, phone-first and web-first approvals, disconnect fallback) tested with a fake host; broker side covered by `dsh_bridge_plugin_sessions_are_controllable`. A message or approval through a real dsh web session is not yet verified, nor whether the dsh UI withdraws its approval card when the phone answers first | Settings → Remote → "DeepSeek Harness · Web" (§6b): writes `switchtether-dsh-bridge` to `~/.switchtether/dsh-plugin`, backs up the `web` profile's `package.json`, `cordis.patch.yml`, `pnpm-lock.yaml`, `compatibility.json`, runs `dsh plugin --profile web add link:…` (dsh enables the bundle); off runs `dsh plugin --profile web remove` and puts the manifest back byte for byte when nothing else changed. The plugin reports live sessions, races each `approval/request` between the phone and the dsh UI (first answer wins) and calls `sessionController.prompt` / `cancel`. dsh refuses CLI plugin management of its Desktop profile: the desktop app is not covered. |
| DeepSeek Harness Web on the phone | PARTIAL — real `dsh web` started, found, forwarded-port sign-in checked with `curl`, and stopped (process tree gone) in a sandbox `DSH_HOME`; the phone's WebView not yet run on a device | PROTOCOL §7.14: the desktop reuses a running `dsh web` (found by its `401` answer) or starts `dsh web --no-open --host 127.0.0.1 --port 0` as its own child — the command the user would run, with the existing `web` profile, nothing written to it — and the phone opens it in a WebView over a port forward. Only an instance SwitchTether started is stopped (on request or when SwitchTether exits); one the user started is never touched. Unlike the bridge plugin this needs no change to the user's dsh profile, but it is dsh's own UI, not SwitchTether's session view. |

## OpenCode (`opencode`)

Details and evidence: [OPENCODE_REMOTE.md](OPENCODE_REMOTE.md). opencode 1.19.6, Windows, 2026-12-01.

| Capability | Status | How |
|---|---|---|
| History, search & live observation of the user's own sessions (TUI, `opencode run`, web, IDE) | VERIFIED (history: sandbox database built from a recorded real session; hub tests `opencode_history_subagents_and_read_only_tools`) / PARTIAL (live observation) | OpenCode's database read-only (`session`, `message`, `part`, `todo`); the same mapper as for live events; new rows followed every 0.8 s while open on the phone, the live list refreshed every 4 s. Busy / idle from the newest message (test `opencode_session_written_now_is_observed_live_and_tailed`); an open permission prompt is not in the database, so such a session shows `busy`, not `waiting`. Sub-agent sessions listed only under their parent |
| Managed sessions: new, send, streaming, tool calls, diffs, interrupt | VERIFIED — `opencode_smoke` (through the hub) | SwitchTether's own `opencode serve` on 127.0.0.1 (random port and password), the user's normal OpenCode configuration and login, nothing written |
| Approvals (first answer wins, second 409) | VERIFIED — `external_directory` request approved from the phone, second answer `409 {resolvedBy: "phone"}` | `permission.asked` → `approval_request` (`allow` = once, `allow_session` = always, `deny` = reject); answered elsewhere → resolved `by: "desktop"` (unit test) |
| Questions | VERIFIED — OpenCode's `question` tool answered from the phone, the answer used | `question.asked` → `question` card; `POST /question/{id}/reply` / `reject` |
| Continue (resume on send / `resumeFrom`) and fork | VERIFIED — stopped server, the next message continued the same `opencode:<id>` and remembered the first answer; fork made a new session with the history | same session id on a new server; OpenCode's own fork |
| Model / effort / permission mode at start and mid-session | VERIFIED (set through the hub; the next prompt uses them) | `provider/model`, the model's variants as efforts; modes `default`, `acceptEdits`, `plan` (OpenCode's plan agent), `bypassPermissions` (step-up) |
| Slash commands, skills | VERIFIED (`/compact` live; server commands unit-tested) / UNTESTED (`/undo`, `/redo`, `/share` live) | built-ins through the API, the server's commands / MCP prompts / skills through `POST …/command` |
| Session tools | VERIFIED (`commands`, `context_usage`, `mcp_status`, `plan`, `rename` live) | plus `task_output`, `mcp_reconnect`, `export`; observed / history sessions get `task_output`, `plan`, `export` read-only |
| Sub-agents & Agent map | VERIFIED (history: recorded `task` sub-agent; steps of the child session served) / UNTESTED (stopping one live) | `task` → `subagent` row (`agentId` = child session); `GET …/subagents/{id}/events` reads the child session; stop = abort of the child session |
| Images | UNTESTED | `file` parts with data URLs |
| `st-opencode` terminal takeover | VERIFIED — `opencode_tty_smoke`: real TUI in the shim's PTY; first message typed into the TUI, then the conversation controlled through the TUI's own server (approval from the phone, answer received, context usage); closing the TUI ended the session | the shim adds `--port <free> --hostname 127.0.0.1` and a random password unless the user chose a port, and reports them to the attach broker; nothing is written to OpenCode's configuration. A real user's terminal: UNTESTED |
