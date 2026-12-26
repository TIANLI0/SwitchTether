// Run with a schema directory produced by the target app-server. No account,
// executable discovery, workspace config, or access to a running client needed.
import { readFileSync } from "node:fs";
import { join } from "node:path";

const directory = process.argv[2];
if (!directory)
  throw new Error(
    "Pass an app-server generate-json-schema --experimental output directory",
  );
const schema = (name) =>
  JSON.parse(readFileSync(join(directory, name + ".json"), "utf8"));
const adapter = ["managed.rs", "managed/pages.rs", "desktop.rs", "mod.rs"]
  .map(
    (name) =>
      readFileSync(
        new URL(
          "../src-tauri/crates/switchtether-core/src/agents/codex/" + name,
          import.meta.url,
        ),
        "utf8",
      ).split(/#\[cfg\(test\)\]\s*mod /)[0],
  )
  .join("\n");
const fields = (s, key) =>
  s.oneOf.flatMap((entry) => entry.properties[key].enum);
const notifications = schema("ServerNotification");

// Explicit ledger of the contract. Keep private and machine-wide traffic
// separate from notifications for a single conversation.
const thread = [
  "error",
  "thread/started",
  "thread/status/changed",
  "thread/readState/changed",
  "thread/archived",
  "thread/deleted",
  "thread/unarchived",
  "thread/closed",
  "thread/reverted",
  "skills/changed",
  "thread/name/updated",
  "thread/section/changed",
  "thread/attachment/updated",
  "thread/goal/updated",
  "thread/prediction/updated",
  "thread/goal/cleared",
  "thread/queue/changed",
  "thread/project/updated",
  "thread/environment/connected",
  "thread/environment/disconnected",
  "thread/settings/updated",
  "thread/tokenUsage/updated",
  "turn/started",
  "turn/completed",
  "hook/started",
  "hook/completed",
  "turn/diff/updated",
  "turn/plan/updated",
  "item/started",
  "item/completed",
  "item/autoApprovalReview/started",
  "item/autoApprovalReview/completed",
  "autoApprovalReview/strictReviewRequired",
  "item/agentMessage/delta",
  "item/plan/delta",
  "item/commandExecution/outputDelta",
  "item/commandExecution/terminalInteraction",
  "item/fileChange/outputDelta",
  "item/fileChange/patchUpdated",
  "serverRequest/resolved",
  "item/mcpToolCall/progress",
  "mcpServer/oauthLogin/completed",
  "mcpServer/startupStatus/updated",
  "item/reasoning/summaryTextDelta",
  "item/reasoning/summaryPartAdded",
  "item/reasoning/textDelta",
  "thread/compacted",
  "model/rerouted",
  "modelProvider/authRecoveryStarted",
  "modelProvider/authRecoveryCompleted",
  "model/safetyBuffering/updated",
  "warning",
  "guardianWarning",
  "deprecationNotice",
  "configWarning",
  "thread/realtime/started",
  "thread/realtime/itemAdded",
  "thread/realtime/item/started",
  "thread/realtime/item/transcript/delta",
  "thread/realtime/item/completed",
  "thread/realtime/transcript/delta",
  "thread/realtime/transcript/done",
  "thread/realtime/error",
  "thread/realtime/closed",
];
const host = [
  // Service and account state, separate from session events.
  "project/changed",
  "account/updated",
  "account/gatewayOAuth/changed",
  "account/rateLimits/updated",
  "account/login/completed",
  "app/list/updated",
  "remoteControl/status/changed",
  "externalAgentConfig/import/progress",
  "externalAgentConfig/import/completed",
  "windows/worldWritableWarning",
  "windowsSandbox/setupCompleted",
  // Unscoped subscribers, file search, processes and internal background samples.
  "command/exec/outputDelta",
  "process/outputDelta",
  "process/exited",
  "thread/search/partial",
  "thread/sample/textDelta",
  "mcpServer/event/stream/notification",
  "fs/changed",
  "fuzzyFileSearch/sessionUpdated",
  "fuzzyFileSearch/sessionCompleted",
  // Private policy and media transport. Display comes from the approved item/transcript.
  "model/verification",
  "turn/moderationMetadata",
  "thread/realtime/outputAudio/delta",
  "thread/realtime/sdp",
];
const interactive = [
  "item/commandExecution/requestApproval",
  "item/fileChange/requestApproval",
  "item/tool/requestUserInput",
  "mcpServer/elicitation/request",
  "item/permissions/requestApproval",
  "applyPatchApproval",
  "execCommandApproval",
];
const owned = [
  "item/tool/call",
  "account/chatgptAuthTokens/refresh",
  "attestation/generate",
];
const items = [
  "userMessage",
  "hookPrompt",
  "agentMessage",
  "functionCallOutput",
  "plan",
  "reasoning",
  "commandExecution",
  "fileChange",
  "mcpToolCall",
  "dynamicToolCall",
  "collabAgentToolCall",
  "subAgentActivity",
  "webSearch",
  "imageView",
  "sleep",
  "imageGeneration",
  "enteredReviewMode",
  "exitedReviewMode",
  "contextCompaction",
];
function check(name, actual, routed, delegated = []) {
  const known = [...routed, ...delegated];
  const added = actual.filter((method) => !known.includes(method));
  const removed = known.filter((method) => !actual.includes(method));
  const missing = routed.filter(
    (method) => !adapter.includes(JSON.stringify(method)),
  );
  if (
    added.length ||
    removed.length ||
    missing.length ||
    new Set(known).size !== known.length
  ) {
    console.error(name, { added, removed, missing });
    process.exitCode = 1;
  } else {
    console.log(
      name,
      actual.length,
      "adapter",
      routed.length,
      "host",
      delegated.length,
    );
  }
}
check("notifications", fields(notifications, "method"), thread, host);
check(
  "server requests",
  fields(schema("ServerRequest"), "method"),
  interactive,
  owned,
);
check(
  "thread items",
  fields(notifications.definitions.ThreadItem, "type"),
  items,
);

const api = fields(schema("ClientRequest"), "method");
const calls = [
  ...new Set(
    Array.from(
      adapter.matchAll(/"((?:thread|turn|review|skills)\/[\w/]+)"/g),
      (m) => m[1],
    ),
  ),
].filter((m) => !thread.includes(m) && !m.endsWith("/"));
const unsupported = calls.filter((m) => !api.includes(m));
if (unsupported.length) {
  console.error("Missing client methods", unsupported);
  process.exitCode = 1;
}
