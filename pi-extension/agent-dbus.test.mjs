import assert from "node:assert/strict";
import { chmod, mkdtemp, readFile, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import test from "node:test";

import agentDbus, {
  addUsage,
  effortLevel,
  normalizeUsage,
  parsePermissionResponse,
} from "../pi-extension/agent-dbus.ts";

const HOOK_SCRIPT = `#!${process.execPath}
import { appendFileSync } from "node:fs";

let input = "";
process.stdin.on("data", (chunk) => {
  input += chunk;
});
process.stdin.on("end", () => {
  const event = process.argv[3];
  const data = JSON.parse(input || "{}");
  appendFileSync(process.env.TEST_LOG, JSON.stringify({ event, data }) + "\\n");
  if (event === "PermissionRequest" && process.env.TEST_PERMISSION_REPLY) {
    process.stdout.write(process.env.TEST_PERMISSION_REPLY);
  }
});
`;

function fakePi() {
  const handlers = new Map();
  const flags = new Map();
  const bus = new Map();
  const emitted = [];
  return {
    handlers,
    flags,
    emitted,
    events: {
      on(channel, handler) {
        const list = bus.get(channel) ?? [];
        list.push(handler);
        bus.set(channel, list);
        return () => {
          const current = bus.get(channel) ?? [];
          const idx = current.indexOf(handler);
          if (idx >= 0) current.splice(idx, 1);
        };
      },
      emit(channel, payload) {
        emitted.push({ channel, payload });
        for (const handler of [...(bus.get(channel) ?? [])]) {
          handler(payload);
        }
      },
    },
    on(type, handler) {
      const list = handlers.get(type) ?? [];
      list.push(handler);
      handlers.set(type, list);
    },
    registerFlag(name, options) {
      if (!flags.has(name)) flags.set(name, options.default);
    },
    getFlag(name) {
      return flags.get(name);
    },
    async emit(type, event, ctx) {
      let result;
      for (const handler of handlers.get(type) ?? []) {
        result = await handler(event, ctx);
      }
      return result;
    },
  };
}

function context(overrides = {}) {
  const sessionId = overrides.sessionId ?? "session-1";
  const model = overrides.model ?? { id: "claude-sonnet", provider: "anthropic" };
  const branch = overrides.branch ?? [];
  return {
    cwd: overrides.cwd ?? "/work/repo",
    model,
    thinkingLevel: overrides.thinkingLevel ?? "medium",
    sessionManager: {
      getSessionId: () => sessionId,
      getSessionName: () => overrides.title,
      getBranch: () => branch,
      getLeafId: () => overrides.leafId ?? "leaf-1",
    },
    getContextUsage: () => ({
      tokens: 10,
      contextWindow: 200_000,
      percent: overrides.contextPercent ?? 12.5,
    }),
  };
}

async function fixture(t, options = {}) {
  const dir = await mkdtemp(join(tmpdir(), "pi-agent-dbus-"));
  const log = join(dir, "events.jsonl");
  const hook = join(dir, "agent-hook.mjs");
  await writeFile(hook, HOOK_SCRIPT);
  await chmod(hook, 0o755);

  const previous = {
    AGENT_HOOK_BIN: process.env.AGENT_HOOK_BIN,
    AGENT_DBUS_PI_APPROVALS: process.env.AGENT_DBUS_PI_APPROVALS,
    TEST_LOG: process.env.TEST_LOG,
    TEST_PERMISSION_REPLY: process.env.TEST_PERMISSION_REPLY,
  };
  process.env.AGENT_HOOK_BIN = options.hookBin ?? hook;
  process.env.TEST_LOG = log;
  if (options.approvals) process.env.AGENT_DBUS_PI_APPROVALS = "1";
  else delete process.env.AGENT_DBUS_PI_APPROVALS;
  if (options.permissionReply === undefined) delete process.env.TEST_PERMISSION_REPLY;
  else process.env.TEST_PERMISSION_REPLY = options.permissionReply;

  const pi = fakePi();
  agentDbus(pi);

  t.after(async () => {
    for (const [key, value] of Object.entries(previous)) {
      if (value === undefined) delete process.env[key];
      else process.env[key] = value;
    }
    await rm(dir, { recursive: true, force: true });
  });

  return {
    pi,
    log,
    ctx: context,
    events: async () => {
      try {
        const text = await readFile(log, "utf8");
        return text
          .trim()
          .split("\n")
          .filter(Boolean)
          .map((line) => JSON.parse(line));
      } catch {
        return [];
      }
    },
  };
}

function byEvent(events, name) {
  return events.filter((entry) => entry.event === name);
}

/** Telemetry events that carry a usage record, not metadata-only passes. */
function usageEvents(events) {
  return byEvent(events, "Telemetry").filter((entry) => entry.data.usage_event_id);
}

test("maps session, turn, and abort lifecycle", async (t) => {
  const { pi, ctx, events } = await fixture(t);
  const c = ctx();
  await pi.emit("session_start", { reason: "startup" }, c);
  await pi.emit("before_agent_start", {}, c);
  await pi.emit("agent_end", {
    messages: [{ role: "assistant", stopReason: "aborted", timestamp: 1 }],
  }, c);
  await pi.emit("agent_settled", {}, c);
  await pi.emit("session_shutdown", { reason: "quit" }, c);

  const log = await events();
  assert.deepEqual(
    log.map((entry) => entry.event),
    [
      "SessionStart",
      "Telemetry",
      "UserPromptSubmit",
      "Interrupt",
      "SessionEnd",
    ],
  );
  assert.equal(log[0].data.session_id, "session-1");
  assert.equal(log[0].data.source, "startup");
  assert.equal(log[0].data.model, "claude-sonnet");
  assert.equal(log[0].data.cwd, "/work/repo");
  assert.equal(log[0].data.reasoning_effort, "medium");
});

test("stop follows the final assistant stop reason", async (t) => {
  const { pi, ctx, events } = await fixture(t);
  const c = ctx();
  await pi.emit("session_start", { reason: "startup" }, c);
  await pi.emit("before_agent_start", {}, c);
  await pi.emit("agent_end", {
    messages: [
      { role: "assistant", stopReason: "toolUse" },
      { role: "assistant", stopReason: "stop" },
    ],
  }, c);
  await pi.emit("agent_settled", {}, c);

  const log = await events();
  assert.equal(byEvent(log, "Stop").length, 1);
  assert.equal(byEvent(log, "Interrupt").length, 0);
});

test("ended sessions are replaced, but reload keeps the session", async (t) => {
  const { pi, ctx, events } = await fixture(t);
  await pi.emit("session_start", { reason: "startup" }, ctx({ sessionId: "one" }));
  await pi.emit("session_shutdown", { reason: "new" }, ctx({ sessionId: "one" }));
  await pi.emit("session_start", { reason: "startup" }, ctx({ sessionId: "two" }));
  await pi.emit("session_shutdown", { reason: "reload" }, ctx({ sessionId: "two" }));

  const log = await events();
  const ends = byEvent(log, "SessionEnd");
  assert.equal(ends.length, 1);
  assert.equal(ends[0].data.session_id, "one");
  assert.deepEqual(
    byEvent(log, "SessionStart").map((entry) => entry.data.session_id),
    ["one", "two"],
  );
});

test("baselines history, normalizes usage, and reports cumulative cost", async (t) => {
  const { pi, ctx, events } = await fixture(t);
  const c = ctx({
    branch: [
      {
        type: "message",
        message: {
          role: "assistant",
          usage: {
            input: 100,
            output: 20,
            cacheRead: 50,
            cacheWrite: 10,
            totalTokens: 180,
            cost: { total: 0.1 },
          },
        },
      },
    ],
  });
  await pi.emit("session_start", { reason: "resume" }, c);
  await pi.emit("message_end", {
    message: {
      role: "assistant",
      model: "claude-sonnet",
      timestamp: 123,
      responseId: "resp-1",
      usage: {
        input: 10,
        output: 4,
        cacheRead: 5,
        cacheWrite: 3,
        reasoning: 2,
        totalTokens: 22,
        cost: { total: 0.25 },
      },
    },
  }, c);

  const log = await events();
  const telemetry = byEvent(log, "Telemetry");
  assert.equal(telemetry.length, 2);
  assert.equal(telemetry[1].data.usage_event_id, "message:123:resp-1:claude-sonnet");
  assert.deepEqual(telemetry[0].data.usage_baseline, {
    input: 160,
    output: 20,
    cache_read_input: 50,
    cache_write_input: 10,
    total: 180,
  });
  assert.deepEqual(telemetry[1].data.token_usage, {
    input: 18,
    output: 4,
    cache_read_input: 5,
    cache_write_input: 3,
    reasoning_output: 2,
    total: 22,
  });
  assert.deepEqual(telemetry[1].data.cumulative_token_usage, {
    input: 178,
    output: 24,
    cache_read_input: 55,
    cache_write_input: 13,
    reasoning_output: 2,
    total: 202,
  });
  const update = byEvent(log, "UpdateState").at(-1);
  assert.equal(update.data.cost.total_cost_usd, 0.35);
  assert.equal(update.data.context_window.used_percentage, 12.5);
});

test("repeated message_end events only count once", async (t) => {
  const { pi, ctx, events } = await fixture(t);
  const c = ctx();
  const message = {
    role: "assistant",
    model: "claude-sonnet",
    timestamp: 123,
    responseId: "resp-1",
    usage: { input: 10, output: 4, totalTokens: 14 },
  };
  await pi.emit("session_start", { reason: "startup" }, c);
  await pi.emit("message_end", { message }, c);
  await pi.emit("message_end", { message }, c);

  const log = await events();
  assert.equal(usageEvents(log).length, 1);
});

test("tool result usage is reported separately", async (t) => {
  const { pi, ctx, events } = await fixture(t);
  const c = ctx();
  await pi.emit("session_start", { reason: "startup" }, c);
  await pi.emit("tool_result", {
    toolCallId: "call-1",
    toolName: "bash",
    usage: { input: 7, output: 2, totalTokens: 9, cost: { total: 0.05 } },
  }, c);

  const log = await events();
  const telemetry = usageEvents(log);
  assert.equal(telemetry.length, 1);
  assert.deepEqual(telemetry[0].data.token_usage, {
    input: 7,
    output: 2,
    cache_read_input: 0,
    cache_write_input: 0,
    total: 9,
  });
});

test("denied permission blocks the tool and clears pending state", async (t) => {
  const { pi, ctx, events } = await fixture(t, {
    approvals: true,
    permissionReply: JSON.stringify({
      hookSpecificOutput: {
        hookEventName: "PermissionRequest",
        decision: { behavior: "deny", message: "no" },
      },
    }),
  });
  const c = ctx();
  await pi.emit("session_start", { reason: "startup" }, c);
  const result = await pi.emit("tool_call", {
    toolName: "bash",
    toolCallId: "call-1",
    input: { command: "rm -rf /tmp/x" },
  }, c);

  assert.deepEqual(result, {
    block: true,
    reason: "Denied by agent-dbus approval UI",
  });
  const log = await events();
  const permission = byEvent(log, "PermissionRequest");
  assert.equal(permission.length, 1);
  assert.equal(permission[0].data.tool_name, "bash");
  assert.equal(permission[0].data.tool_input.command, "rm -rf /tmp/x");
  assert.equal(byEvent(log, "PostToolUse").length, 1);
});

test("permission allow and absent UI both run the tool", async (t) => {
  for (const permissionReply of [
    JSON.stringify({
      hookSpecificOutput: {
        hookEventName: "PermissionRequest",
        decision: { behavior: "allow" },
      },
    }),
    undefined,
  ]) {
    const { pi, ctx, events } = await fixture(t, { approvals: true, permissionReply });
    const c = ctx();
    await pi.emit("session_start", { reason: "startup" }, c);
    const result = await pi.emit("tool_call", {
      toolName: "bash",
      toolCallId: "call-1",
      input: { command: "true" },
    }, c);
    assert.equal(result, undefined);
    assert.equal(byEvent(await events(), "PostToolUse").length, 0);
  }
});

test("read-only tools and disabled approvals skip the permission bridge", async (t) => {
  const { pi, ctx, events } = await fixture(t, { approvals: true });
  const c = ctx();
  await pi.emit("session_start", { reason: "startup" }, c);
  const result = await pi.emit("tool_call", {
    toolName: "read",
    toolCallId: "call-1",
    input: { path: "/tmp/x" },
  }, c);
  assert.equal(result, undefined);
  assert.equal(byEvent(await events(), "PermissionRequest").length, 0);

  const second = await fixture(t);
  await second.pi.emit("session_start", { reason: "startup" }, second.ctx());
  await second.pi.emit("tool_call", {
    toolName: "bash",
    toolCallId: "call-2",
    input: { command: "true" },
  }, second.ctx());
  assert.equal(byEvent(await second.events(), "PermissionRequest").length, 0);
});

test("edit approvals expose a service-friendly diff shape", async (t) => {
  const { pi, ctx, events } = await fixture(t, {
    approvals: true,
    permissionReply: "{}",
  });
  const c = ctx();
  await pi.emit("session_start", { reason: "startup" }, c);
  await pi.emit("tool_call", {
    toolName: "edit",
    toolCallId: "call-1",
    input: { path: "/work/repo/a.ts", edits: [{ oldText: "a", newText: "b" }] },
  }, c);

  const permission = byEvent(await events(), "PermissionRequest")[0];
  assert.equal(permission.data.tool_input.file_path, "/work/repo/a.ts");
  assert.equal(permission.data.tool_input.old_string, "a");
  assert.equal(permission.data.tool_input.new_string, "b");
});

test("reload refreshes state instead of restarting the session", async (t) => {
  const { pi, ctx, events } = await fixture(t);
  const c = ctx();
  await pi.emit("session_start", { reason: "startup" }, c);
  await pi.emit("session_start", { reason: "reload" }, c);

  const log = await events();
  assert.equal(byEvent(log, "SessionStart").length, 1);
  assert.equal(byEvent(log, "UpdateState").length, 1);
});

test("compaction and branch summary usage become telemetry", async (t) => {
  const { pi, ctx, events } = await fixture(t);
  const c = ctx();
  await pi.emit("session_start", { reason: "startup" }, c);
  await pi.emit("session_compact", {
    reason: "threshold",
    compactionEntry: {
      id: "compact-1",
      timestamp: "2024-01-01T00:00:00.000Z",
      usage: { input: 30, output: 5, totalTokens: 35, cost: { total: 0.02 } },
    },
  }, c);
  await pi.emit("session_tree", {
    newLeafId: "leaf-1",
    summaryEntry: {
      id: "summary-1",
      timestamp: "2024-01-01T00:01:00.000Z",
      usage: { input: 12, output: 3, totalTokens: 15 },
    },
  }, c);

  const telemetry = usageEvents(await events());
  assert.equal(telemetry.length, 2);
  assert.deepEqual(telemetry[0].data.token_usage, {
    input: 30,
    output: 5,
    cache_read_input: 0,
    cache_write_input: 0,
    total: 35,
  });
  assert.equal(telemetry[0].data.usage_event_id, "compaction:compact-1");
  assert.equal(telemetry[0].data.usage_timestamp, "2024-01-01T00:00:00.000Z");
  assert.equal(telemetry[1].data.usage_event_id, "branch_summary:summary-1");
});

test("tool execution and compaction map to existing events", async (t) => {
  const { pi, ctx, events } = await fixture(t);
  const c = ctx({ contextPercent: 40 });
  await pi.emit("session_start", { reason: "startup" }, c);
  await pi.emit("tool_execution_start", {
    toolName: "bash",
    toolCallId: "call-1",
    args: { command: "true" },
  }, c);
  await pi.emit("tool_execution_end", {
    toolName: "bash",
    toolCallId: "call-1",
    isError: false,
  }, c);
  await pi.emit("session_before_compact", { reason: "manual" }, c);
  await pi.emit("session_compact", { reason: "manual" }, c);
  await pi.emit("session_compact_failed", { reason: "manual", errorMessage: "boom" }, c);

  const log = await events();
  assert.equal(byEvent(log, "PreToolUse").length, 1);
  assert.equal(byEvent(log, "PostToolUse").length, 1);
  assert.equal(byEvent(log, "PreCompact").length, 1);
  assert.equal(byEvent(log, "PostCompact").length, 2);
});

test("model and thinking changes emit metadata telemetry", async (t) => {
  const { pi, ctx, events } = await fixture(t);
  const c = ctx();
  await pi.emit("session_start", { reason: "startup" }, c);
  await pi.emit("model_select", {
    model: { id: "gpt-5", provider: "openai" },
    source: "user",
  }, c);
  await pi.emit("thinking_level_select", { level: "max" }, c);

  const telemetry = byEvent(await events(), "Telemetry");
  assert.equal(telemetry.length, 3);
  assert.equal(telemetry[0].data.reasoning_effort, "medium");
  assert.equal(telemetry[1].data.model, "gpt-5");
  assert.equal(telemetry[1].data.provider_id, "openai");
  assert.equal(telemetry[1].data.reasoning_effort, "medium");
  assert.equal(telemetry[2].data.reasoning_effort, "xhigh");
});

test("session title changes and notification errors are forwarded", async (t) => {
  const { pi, ctx, events } = await fixture(t);
  const c = ctx();
  await pi.emit("session_start", { reason: "startup" }, c);
  await pi.emit("session_info_changed", { name: "Fix the bug" }, c);
  await pi.emit("agent_end", {
    messages: [
      { role: "assistant", stopReason: "error", errorMessage: "provider down" },
    ],
  }, c);

  const log = await events();
  assert.equal(byEvent(log, "UpdateState").at(-1).data.title, "Fix the bug");
  assert.equal(byEvent(log, "Notification")[0].data.message, "provider down");
});

test("missing agent-hook never breaks pi", async (t) => {
  const { pi, ctx, events } = await fixture(t, {
    hookBin: "/definitely/missing/agent-hook",
  });
  const c = ctx();
  await pi.emit("session_start", { reason: "startup" }, c);
  await pi.emit("before_agent_start", {}, c);
  await pi.emit("tool_execution_start", {
    toolName: "bash",
    toolCallId: "call-1",
    args: { command: "true" },
  }, c);
  assert.deepEqual(await events(), []);
});

test("normalizeUsage is inclusive and rejects malformed usage", () => {
  assert.deepEqual(
    normalizeUsage({
      input: 10,
      output: 4,
      cacheRead: 5,
      cacheWrite: 3,
      reasoning: 2,
      totalTokens: 22,
    }),
    {
      input: 18,
      output: 4,
      cache_read_input: 5,
      cache_write_input: 3,
      reasoning_output: 2,
      total: 22,
    },
  );
  assert.equal(normalizeUsage(undefined), null);
  assert.equal(normalizeUsage({ input: -1, output: 1 }), null);
  assert.equal(normalizeUsage({ input: 1.5, output: 1 }), null);
});

test("addUsage omits absent keys and rejects overflow", () => {
  assert.deepEqual(addUsage({ input: 1 }, { output: 2 }), {
    input: 1,
    output: 2,
  });
  assert.equal(
    addUsage({ input: Number.MAX_SAFE_INTEGER }, { input: 1 }),
    null,
  );
});

test("effort and permission parsing match the agent-dbus vocabulary", () => {
  assert.equal(effortLevel("off"), "none");
  assert.equal(effortLevel("max"), "xhigh");
  assert.equal(effortLevel("medium"), "medium");
  assert.equal(effortLevel("unexpected"), "unknown");
  assert.equal(parsePermissionResponse(""), "");
  assert.equal(parsePermissionResponse("not json"), "");
  assert.equal(
    parsePermissionResponse(
      JSON.stringify({ hookSpecificOutput: { decision: { behavior: "allow" } } }),
    ),
    "allow",
  );
  assert.equal(
    parsePermissionResponse(
      JSON.stringify({ hookSpecificOutput: { decision: { behavior: "deny" } } }),
    ),
    "deny",
  );
});

test("background task host API drives waiting and idle state transitions", async (t) => {
  const f = await fixture(t);
  const ctx = f.ctx();
  const REQUEST_CHANNEL = "pi-background-tasks:host:request:v1";
  const RESPONSE_CHANNEL = "pi-background-tasks:host:response:v1";
  const CHANGED_CHANNEL = "pi-background-tasks:host:changed:v1";

  await f.pi.emit("session_start", { reason: "startup" }, ctx);
  const sub = f.pi.emitted.find(
    (item) =>
      item.channel === REQUEST_CHANNEL && item.payload.operation === "subscribe",
  );
  assert.ok(sub, "expected subscribe request on session_start");

  f.pi.events.emit(RESPONSE_CHANNEL, {
    schema_version: "pi-background-tasks.host-response.v1",
    request_id: sub.payload.request_id,
    operation: "subscribe",
    ok: true,
    result: {
      leaseId: "lease-1",
      activationId: "act-1",
      counts: { running: 0 },
    },
  });

  // Running tasks while unsettled should not emit waiting.
  await f.pi.emit("before_agent_start", {}, ctx);
  f.pi.events.emit(CHANGED_CHANNEL, {
    schema_version: "pi-background-tasks.host-changed.v1",
    kind: "changed",
    counts: { running: 2 },
  });
  let events = await f.events();
  assert.equal(
    events.some((e) => e.data?.state === "waiting"),
    false,
  );

  // Settling while tasks are running sends Stop with state: "waiting" and count.
  await f.pi.emit("agent_settled", {}, ctx);
  events = await f.events();
  const stop = events.find((e) => e.event === "Stop");
  assert.equal(stop?.data?.state, "waiting");
  assert.equal(stop?.data?.waiting_task_count, 2);

  // Decrementing from 2 -> 1 while settled updates waiting_task_count.
  f.pi.events.emit(CHANGED_CHANNEL, {
    schema_version: "pi-background-tasks.host-changed.v1",
    kind: "changed",
    counts: { running: 1 },
  });
  await new Promise((resolve) => setTimeout(resolve, 200));
  events = await f.events();
  assert.equal(
    events.some(
      (e) =>
        e.event === "UpdateState" &&
        e.data?.state === "waiting" &&
        e.data?.waiting_task_count === 1,
    ),
    true,
  );

  // Draining to 0 while settled transitions back to idle with count 0.
  f.pi.events.emit(CHANGED_CHANNEL, {
    schema_version: "pi-background-tasks.host-changed.v1",
    kind: "changed",
    counts: { running: 0 },
  });
  // Wait briefly for queued fire() hook to flush.
  await new Promise((resolve) => setTimeout(resolve, 200));
  events = await f.events();
  assert.equal(
    events.some(
      (e) =>
        e.event === "UpdateState" &&
        e.data?.state === "idle" &&
        e.data?.waiting_task_count === 0,
    ),
    true,
  );

  // Starting another task while settled transitions back to waiting.
  f.pi.events.emit(CHANGED_CHANNEL, {
    schema_version: "pi-background-tasks.host-changed.v1",
    kind: "changed",
    counts: { running: 1 },
  });
  await new Promise((resolve) => setTimeout(resolve, 200));
  events = await f.events();
  assert.equal(
    events.some(
      (e) =>
        e.event === "UpdateState" &&
        e.data?.state === "waiting" &&
        e.data?.waiting_task_count === 1,
    ),
    true,
  );

  // Host ready re-subscribes.
  const subsBefore = f.pi.emitted.filter(
    (item) =>
      item.channel === REQUEST_CHANNEL && item.payload.operation === "subscribe",
  ).length;
  f.pi.events.emit(CHANGED_CHANNEL, {
    schema_version: "pi-background-tasks.host-changed.v1",
    kind: "ready",
    counts: { running: 1 },
  });
  const subsAfter = f.pi.emitted.filter(
    (item) =>
      item.channel === REQUEST_CHANNEL && item.payload.operation === "subscribe",
  ).length;
  assert.equal(subsAfter, subsBefore + 1);

  // Simulate response for re-subscribe and verify reload unsubscribes.
  const sub2 = f.pi.emitted
    .filter(
      (item) =>
        item.channel === REQUEST_CHANNEL && item.payload.operation === "subscribe",
    )
    .at(-1);
  f.pi.events.emit(RESPONSE_CHANNEL, {
    schema_version: "pi-background-tasks.host-response.v1",
    request_id: sub2.payload.request_id,
    operation: "subscribe",
    ok: true,
    result: {
      leaseId: "lease-2",
      activationId: "act-2",
      counts: { running: 0 },
    },
  });
  await f.pi.emit("session_shutdown", { reason: "reload" }, ctx);
  const unsub = f.pi.emitted.find(
    (item) =>
      item.channel === REQUEST_CHANNEL && item.payload.operation === "unsubscribe",
  );
  assert.ok(unsub, "expected unsubscribe request on reload shutdown");
  assert.equal(unsub.payload.payload.leaseId, "lease-2");
  assert.equal(unsub.payload.payload.activationId, "act-2");
  assert.equal(unsub.payload.payload.sequence, 1);
  events = await f.events();
  assert.equal(events.some((e) => e.event === "SessionEnd"), false);
});
