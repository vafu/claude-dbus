// agent-dbus bridge extension for pi.
//
// Forwards pi session, turn, tool, compaction, and usage lifecycle into the
// agent-dbus service through the existing `agent-hook` socket protocol.
//
// Install: copy this file to `~/.pi/agent/extensions/agent-dbus.ts` (global)
// or `<project>/.pi/extensions/agent-dbus.ts` (project), then restart pi.
// Requires `agent-hook` on PATH (override with AGENT_HOOK_BIN) and a running
// `agent-dbus` service. When the service is unavailable every hook degrades to
// a silent no-op and pi keeps working.
//
// Approvals are opt-in: pass `--agent-dbus-approvals` or set
// AGENT_DBUS_PI_APPROVALS=1. Only mutating tools are gated; read-only tools
// are never held up. If no agent-dbus approval UI owns the bus name, the
// request is left to pi and the tool runs normally.

import { spawn } from "node:child_process";
import type { ExtensionAPI } from "@earendil-works/pi-coding-agent";

const AGENT = "pi";
const FLAG_APPROVALS = "agent-dbus-approvals";
const FAST_TIMEOUT_MS = 3000;
const PERMISSION_TIMEOUT_MS = 590_000;
const MAX_ARGS_BYTES = 200_000;
const MAX_TRACKED_EVENTS = 4096;
const APPROVAL_TOOLS = new Set(["bash", "powershell", "edit", "write"]);
const BG_HOST_REQUEST_CHANNEL = "pi-background-tasks:host:request:v1";
const BG_HOST_RESPONSE_CHANNEL = "pi-background-tasks:host:response:v1";
const BG_HOST_CHANGED_CHANNEL = "pi-background-tasks:host:changed:v1";
const BG_HOST_REQUEST_SCHEMA = "pi-background-tasks.host-request.v1";
const BG_HOST_RESPONSE_SCHEMA = "pi-background-tasks.host-response.v1";
const BG_HOST_CHANGED_SCHEMA = "pi-background-tasks.host-changed.v1";

type TokenMap = Record<string, number>;

interface PiUsage {
  input?: number;
  output?: number;
  cacheRead?: number;
  cacheWrite?: number;
  reasoning?: number;
  totalTokens?: number;
  cost?: { total?: number };
}

interface SessionMeta {
  model: string;
  providerId: string;
  cwd: string;
  title: string;
  effort: string;
  costUsd: number;
  contextPct: number | null;
  baseline: TokenMap;
  totals: TokenMap;
  events: Set<string>;
  eventOrder: string[];
  delivery: Promise<unknown>;
  lastStopReason: string;
  settled: boolean;
  reportedWaitingCount: number;
  ended: boolean;
}

function nonNegativeInt(value: unknown): number | null {
  return typeof value === "number" && Number.isSafeInteger(value) && value >= 0
    ? value
    : null;
}

/** Normalize pi's exclusive cache buckets into agent-dbus's inclusive totals. */
export function normalizeUsage(usage: PiUsage | undefined): TokenMap | null {
  if (!usage) return null;
  const input = nonNegativeInt(usage.input);
  const output = nonNegativeInt(usage.output);
  if (input === null || output === null) return null;
  const cacheRead = usage.cacheRead == null ? 0 : nonNegativeInt(usage.cacheRead);
  const cacheWrite = usage.cacheWrite == null ? 0 : nonNegativeInt(usage.cacheWrite);
  if (cacheRead === null || cacheWrite === null) return null;
  const inclusiveInput = input + cacheRead + cacheWrite;
  const total = inclusiveInput + output;
  if (!Number.isSafeInteger(inclusiveInput) || !Number.isSafeInteger(total)) {
    return null;
  }
  const result: TokenMap = {
    input: inclusiveInput,
    output,
    cache_read_input: cacheRead,
    cache_write_input: cacheWrite,
    total,
  };
  if (usage.reasoning != null) {
    const reasoning = nonNegativeInt(usage.reasoning);
    if (reasoning === null) return null;
    result.reasoning_output = reasoning;
  }
  return result;
}

export function addUsage(totals: TokenMap, delta: TokenMap): TokenMap | null {
  const next: TokenMap = { ...totals };
  for (const [key, value] of Object.entries(delta)) {
    const sum = (next[key] ?? 0) + value;
    if (!Number.isSafeInteger(sum)) return null;
    next[key] = sum;
  }
  return next;
}

function costOf(usage: PiUsage | undefined): number | null {
  const total = usage?.cost?.total;
  return typeof total === "number" && Number.isFinite(total) && total >= 0
    ? total
    : null;
}

export function effortLevel(level: string | undefined): string {
  if (!level) return "unknown";
  if (level === "off") return "none";
  if (level === "max") return "xhigh";
  return ["minimal", "low", "medium", "high", "xhigh"].includes(level)
    ? level
    : "unknown";
}

export function parsePermissionResponse(stdout: string): "allow" | "deny" | "" {
  try {
    const parsed = JSON.parse(stdout || "{}");
    const behavior = parsed?.hookSpecificOutput?.decision?.behavior;
    if (behavior === "allow") return "allow";
    if (behavior === "deny") return "deny";
    return "";
  } catch {
    return "";
  }
}

export function truncateValue(value: unknown, maxBytes = MAX_ARGS_BYTES): unknown {
  try {
    const text = JSON.stringify(value ?? {});
    if (typeof text !== "string") return {};
    if (text.length <= maxBytes) return value ?? {};
    return { truncated: true, preview: `${text.slice(0, maxBytes)}...` };
  } catch {
    return {};
  }
}

function runHook(event: string, data: unknown, timeoutMs = FAST_TIMEOUT_MS): Promise<string> {
  return new Promise((resolve) => {
    let child;
    try {
      child = spawn(process.env.AGENT_HOOK_BIN ?? "agent-hook", [AGENT, event], {
        stdio: ["pipe", "pipe", "ignore"],
        env: process.env,
      });
    } catch {
      resolve("");
      return;
    }
    let stdout = "";
    let done = false;
    const finish = (value: string) => {
      if (done) return;
      done = true;
      clearTimeout(timer);
      try {
        child.kill("SIGKILL");
      } catch {}
      resolve(value);
    };
    const timer = setTimeout(() => finish(stdout), timeoutMs);
    child.on("error", () => finish(""));
    child.stdout?.on("data", (chunk) => {
      stdout += chunk.toString();
    });
    child.on("close", () => finish(stdout));
    try {
      child.stdin?.write(JSON.stringify(data));
      child.stdin?.end();
    } catch {
      finish("");
    }
  });
}

function baselineFromContext(ctx: any): { totals: TokenMap; costUsd: number } {
  const totals: TokenMap = {};
  let costUsd = 0;
  try {
    const branch =
      typeof ctx?.sessionManager?.getBranch === "function"
        ? ctx.sessionManager.getBranch()
        : [];
    for (const entry of branch) {
      let usage: PiUsage | undefined;
      if (entry?.type === "message" && entry.message?.role === "assistant") {
        usage = entry.message.usage;
      } else if (entry?.type === "compaction" || entry?.type === "branch_summary") {
        usage = entry.usage;
      }
      if (!usage) continue;
      const normalized = normalizeUsage(usage);
      const next = normalized ? addUsage(totals, normalized) : null;
      if (next) Object.assign(totals, next);
      const cost = costOf(usage);
      if (cost !== null) costUsd += cost;
    }
  } catch {}
  return { totals, costUsd };
}

function contextPct(ctx: any): number | null {
  try {
    const usage = ctx?.getContextUsage?.();
    return typeof usage?.percent === "number" ? usage.percent : null;
  } catch {
    return null;
  }
}

function permissionToolInput(event: any): unknown {
  const input = truncateValue(event?.input ?? {});
  if (!input || typeof input !== "object") return input;
  const object = input as Record<string, any>;
  if (event.toolName === "edit") {
    const first = Array.isArray(object.edits) ? object.edits[0] : undefined;
    return {
      ...object,
      file_path: object.path,
      old_string: first?.oldText,
      new_string: first?.newText,
    };
  }
  if (event.toolName === "write") {
    return { ...object, file_path: object.path };
  }
  return object;
}

function approvalsEnabled(pi: ExtensionAPI): boolean {
  try {
    const flag = pi.getFlag?.(FLAG_APPROVALS);
    if (flag === true) return true;
    if (flag === false) return false;
  } catch {}
  const raw = String(process.env.AGENT_DBUS_PI_APPROVALS ?? "").toLowerCase();
  return raw === "1" || raw === "true" || raw === "yes";
}

export default function agentDbusExtension(pi: ExtensionAPI): void {
  const meta = new Map<string, SessionMeta>();
  let cachedSessionId = "";
  const bgClientId = `agent-dbus:${process.pid}:${Math.random().toString(36).slice(2, 10)}`;
  let bgSeq = 0;
  let bgLease: { leaseId: string; activationId: string; sequence: number } | null = null;
  let bgSubscribeRequestId: string | null = null;
  let bgRunningCount = 0;
  const bgUnsubs: Array<() => void> = [];

  function bgRequestId(prefix: string): string {
    bgSeq += 1;
    return `agent-dbus-${prefix}-${process.pid}-${bgSeq}`;
  }

  function applyBgRunningCount(raw: unknown): void {
    const count =
      typeof raw === "number" && Number.isSafeInteger(raw) && raw >= 0 ? raw : 0;
    bgRunningCount = count;
    if (!cachedSessionId) return;
    const entry = cached(cachedSessionId);
    if (entry.ended || !entry.settled) return;
    if (count > 0 && entry.reportedWaitingCount !== count) {
      entry.reportedWaitingCount = count;
      void fire("UpdateState", cachedSessionId, {
        state: "waiting",
        waiting_task_count: count,
      });
    } else if (count === 0 && entry.reportedWaitingCount > 0) {
      entry.reportedWaitingCount = 0;
      void fire("UpdateState", cachedSessionId, {
        state: "idle",
        waiting_task_count: 0,
      });
    }
  }

  function subscribeBgHost(): void {
    const events = (pi as any).events;
    if (!events || typeof events.emit !== "function" || bgLease || bgSubscribeRequestId) {
      return;
    }
    const requestId = bgRequestId("sub");
    bgSubscribeRequestId = requestId;
    try {
      events.emit(BG_HOST_REQUEST_CHANNEL, {
        schema_version: BG_HOST_REQUEST_SCHEMA,
        request_id: requestId,
        operation: "subscribe",
        payload: { clientId: bgClientId },
      });
    } catch {
      bgSubscribeRequestId = null;
    }
  }

  function unsubscribeBgHost(): void {
    const events = (pi as any).events;
    const lease = bgLease;
    bgLease = null;
    bgSubscribeRequestId = null;
    if (!events || typeof events.emit !== "function" || !lease) return;
    lease.sequence += 1;
    try {
      events.emit(BG_HOST_REQUEST_CHANNEL, {
        schema_version: BG_HOST_REQUEST_SCHEMA,
        request_id: bgRequestId("unsub"),
        operation: "unsubscribe",
        payload: {
          leaseId: lease.leaseId,
          activationId: lease.activationId,
          sequence: lease.sequence,
        },
      });
    } catch {}
  }

  function attachBgHost(): void {
    const events = (pi as any).events;
    if (!events || typeof events.on !== "function" || bgUnsubs.length > 0) return;
    try {
      const unsubResponse = events.on(BG_HOST_RESPONSE_CHANNEL, (frame: any) => {
        if (
          !frame ||
          frame.schema_version !== BG_HOST_RESPONSE_SCHEMA ||
          frame.request_id !== bgSubscribeRequestId ||
          frame.operation !== "subscribe"
        ) {
          return;
        }
        bgSubscribeRequestId = null;
        if (!frame.ok || !frame.result) return;
        const { leaseId, activationId, counts } = frame.result;
        if (typeof leaseId === "string" && typeof activationId === "string") {
          bgLease = { leaseId, activationId, sequence: 0 };
        }
        applyBgRunningCount(counts?.running);
      });
      const unsubChanged = events.on(BG_HOST_CHANGED_CHANNEL, (frame: any) => {
        if (!frame || frame.schema_version !== BG_HOST_CHANGED_SCHEMA) return;
        if (frame.kind === "ready") {
          bgLease = null;
          bgSubscribeRequestId = null;
          subscribeBgHost();
        } else if (frame.kind === "closed") {
          bgLease = null;
          bgSubscribeRequestId = null;
          applyBgRunningCount(0);
        } else if (frame.kind === "changed") {
          applyBgRunningCount(frame.counts?.running);
        }
      });
      if (typeof unsubResponse === "function") bgUnsubs.push(unsubResponse);
      if (typeof unsubChanged === "function") bgUnsubs.push(unsubChanged);
    } catch {}
  }

  function detachBgHost(): void {
    unsubscribeBgHost();
    while (bgUnsubs.length > 0) {
      const unsub = bgUnsubs.pop();
      try {
        unsub?.();
      } catch {}
    }
  }

  attachBgHost();

  try {
    pi.registerFlag(FLAG_APPROVALS, {
      type: "boolean",
      description: "Ask agent-dbus before pi runs mutating tools",
    });
  } catch {}

  function cached(sessionId: string): SessionMeta {
    let entry = meta.get(sessionId);
    if (!entry) {
      entry = {
        model: "unknown",
        providerId: "",
        cwd: "",
        title: "",
        effort: "unknown",
        costUsd: 0,
        contextPct: null,
        baseline: {},
        totals: {},
        events: new Set(),
        eventOrder: [],
        delivery: Promise.resolve(""),
        lastStopReason: "",
        settled: false,
        reportedWaitingCount: 0,
        ended: false,
      };
      meta.set(sessionId, entry);
    }
    return entry;
  }

  function currentSessionId(ctx: any): string {
    try {
      const id = ctx?.sessionManager?.getSessionId?.();
      if (typeof id === "string" && id) return id;
    } catch {}
    return cachedSessionId;
  }

  function syncMeta(entry: SessionMeta, ctx: any, model?: any, level?: string): void {
    if (typeof ctx?.cwd === "string" && ctx.cwd) entry.cwd = ctx.cwd;
    const selected = model ?? ctx?.model;
    if (typeof selected?.id === "string" && selected.id) entry.model = selected.id;
    if (typeof selected?.provider === "string" && selected.provider) {
      entry.providerId = selected.provider;
    }
    const selectedLevel = level ?? ctx?.thinkingLevel;
    if (typeof selectedLevel === "string" && selectedLevel) {
      entry.effort = effortLevel(selectedLevel);
    }
    try {
      const title = ctx?.sessionManager?.getSessionName?.();
      if (typeof title === "string") entry.title = title;
    } catch {}
  }

  function basePayload(sessionId: string, extra: Record<string, unknown> = {}) {
    const entry = cached(sessionId);
    return {
      session_id: sessionId,
      cwd: entry.cwd,
      model: entry.model || "unknown",
      provider_id: entry.providerId,
      reasoning_effort: entry.effort,
      session_title: entry.title,
      title: entry.title,
      cost: { total_cost_usd: entry.costUsd },
      ...(entry.contextPct !== null
        ? { context_window: { used_percentage: entry.contextPct } }
        : {}),
      ...extra,
    };
  }

  function fire(
    event: string,
    sessionId: string,
    extra: Record<string, unknown> = {},
  ): Promise<unknown> {
    if (!sessionId) return Promise.resolve("");
    const entry = cached(sessionId);
    entry.delivery = entry.delivery
      .catch(() => "")
      .then(() => runHook(event, basePayload(sessionId, extra)));
    return entry.delivery;
  }

  async function recordUsage(
    sessionId: string,
    ctx: any,
    usage: PiUsage | undefined,
    eventId: string,
    timestamp: number,
    model: string,
    effort: string,
  ): Promise<void> {
    const entry = cached(sessionId);
    if (entry.ended || !eventId || entry.events.has(eventId)) return;
    const delta = normalizeUsage(usage);
    if (!delta) return;
    const totals = addUsage(entry.totals, delta);
    if (!totals) return;
    const cost = costOf(usage);
    entry.events.add(eventId);
    entry.eventOrder.push(eventId);
    if (entry.eventOrder.length > MAX_TRACKED_EVENTS) {
      const old = entry.eventOrder.shift();
      if (old) entry.events.delete(old);
    }
    entry.totals = totals;
    if (cost !== null) entry.costUsd += cost;
    let turnId = "";
    try {
      turnId = String(ctx?.sessionManager?.getLeafId?.() ?? "");
    } catch {}
    await fire("Telemetry", sessionId, {
      usage_event_id: eventId,
      usage_timestamp: new Date(
        Number.isFinite(timestamp) ? timestamp : Date.now(),
      ).toISOString(),
      turn_id: turnId,
      model: model || entry.model,
      reasoning_effort: effort || entry.effort,
      provider_id: entry.providerId,
      token_usage: delta,
      cumulative_token_usage: totals,
    });
  }

  pi.on("session_start", async (event, ctx) => {
    try {
      const sessionId = currentSessionId(ctx);
      if (!sessionId) return;
      cachedSessionId = sessionId;
      const entry = cached(sessionId);
      entry.ended = false;
      entry.lastStopReason = "";
      attachBgHost();
      subscribeBgHost();
      if (event.reason !== "reload") {
        entry.settled = false;
        entry.reportedWaitingCount = 0;
      }
      syncMeta(entry, ctx);
      const baseline = baselineFromContext(ctx);
      entry.baseline = { ...baseline.totals };
      entry.totals = { ...baseline.totals };
      entry.costUsd = baseline.costUsd;
      entry.contextPct = contextPct(ctx);
      entry.events.clear();
      entry.eventOrder = [];
      // `reload` re-runs this extension mid-session: it must refresh metadata
      // without restarting the turn, superseding the session, or clearing a
      // pending approval request.
      if (event.reason === "reload") {
        await fire("UpdateState", sessionId);
      } else {
        await fire("SessionStart", sessionId, { source: event.reason });
      }
      // Always send the metadata-only baseline pass: it carries model and
      // effort, which no lifecycle event applies on its own.
      await fire("Telemetry", sessionId, {
        usage_baseline: entry.baseline,
        model: entry.model,
        reasoning_effort: entry.effort,
      });
    } catch {}
  });

  pi.on("session_info_changed", async (event, ctx) => {
    try {
      const sessionId = currentSessionId(ctx);
      if (!sessionId) return;
      const entry = cached(sessionId);
      entry.title = event.name ?? "";
      await fire("UpdateState", sessionId);
    } catch {}
  });

  pi.on("before_agent_start", async (_event, ctx) => {
    try {
      const sessionId = currentSessionId(ctx);
      if (!sessionId) return;
      const entry = cached(sessionId);
      entry.lastStopReason = "";
      entry.settled = false;
      entry.reportedWaitingCount = 0;
      syncMeta(entry, ctx);
      await fire("UserPromptSubmit", sessionId);
    } catch {}
  });

  pi.on("model_select", async (event, ctx) => {
    try {
      const sessionId = currentSessionId(ctx);
      if (!sessionId) return;
      const entry = cached(sessionId);
      syncMeta(entry, ctx, event.model);
      await fire("Telemetry", sessionId);
    } catch {}
  });

  pi.on("thinking_level_select", async (event, ctx) => {
    try {
      const sessionId = currentSessionId(ctx);
      if (!sessionId) return;
      const entry = cached(sessionId);
      entry.effort = effortLevel(event.level);
      await fire("Telemetry", sessionId);
    } catch {}
  });

  pi.on("tool_call", async (event, ctx) => {
    try {
      if (!approvalsEnabled(pi) || !APPROVAL_TOOLS.has(event.toolName)) return;
      const sessionId = currentSessionId(ctx);
      if (!sessionId) return;
      const entry = cached(sessionId);
      syncMeta(entry, ctx);
      const startedAt = Date.now();
      const stdout = await runHook(
        "PermissionRequest",
        basePayload(sessionId, {
          tool_name: event.toolName,
          tool_input: permissionToolInput(event),
          tool_use_id: event.toolCallId,
        }),
        PERMISSION_TIMEOUT_MS,
      );
      const decision = parsePermissionResponse(stdout);
      const timedOut =
        !decision && Date.now() - startedAt >= PERMISSION_TIMEOUT_MS - 1000;
      if (decision !== "deny" && !timedOut) return;
      await fire("PostToolUse", sessionId, {
        tool_name: event.toolName,
        tool_use_id: event.toolCallId,
        tool_response: {
          error: timedOut
            ? "agent-dbus approval request timed out"
            : "denied by agent-dbus approval UI",
        },
      });
      return timedOut
        ? { block: true, reason: "agent-dbus approval request timed out" }
        : { block: true, reason: "Denied by agent-dbus approval UI" };
    } catch {}
  });

  pi.on("tool_execution_start", async (event, ctx) => {
    try {
      const sessionId = currentSessionId(ctx);
      if (!sessionId) return;
      await fire("PreToolUse", sessionId, {
        tool_name: event.toolName,
        tool_input: truncateValue(event.args ?? {}),
        tool_use_id: event.toolCallId,
      });
    } catch {}
  });

  pi.on("tool_execution_end", async (event, ctx) => {
    try {
      const sessionId = currentSessionId(ctx);
      if (!sessionId) return;
      await fire("PostToolUse", sessionId, {
        tool_name: event.toolName,
        tool_use_id: event.toolCallId,
        tool_response: { error: event.isError ? "tool execution failed" : undefined },
      });
    } catch {}
  });

  pi.on("tool_result", async (event, ctx) => {
    try {
      const sessionId = currentSessionId(ctx);
      if (!sessionId || !event.usage) return;
      const entry = cached(sessionId);
      const eventId = `tool:${event.toolCallId}:${event.usage.totalTokens ?? ""}:${
        event.usage.input ?? ""
      }:${event.usage.output ?? ""}`;
      await recordUsage(
        sessionId,
        ctx,
        event.usage,
        eventId,
        Date.now(),
        entry.model,
        entry.effort,
      );
    } catch {}
  });

  pi.on("message_end", async (event, ctx) => {
    try {
      const message = event.message;
      if (!message || message.role !== "assistant") return;
      const sessionId = currentSessionId(ctx);
      if (!sessionId) return;
      const entry = cached(sessionId);
      syncMeta(entry, ctx);
      if (typeof message.stopReason === "string") {
        entry.lastStopReason = message.stopReason;
      }
      if (message.usage) {
        const model =
          typeof message.responseModel === "string"
            ? message.responseModel
            : typeof message.model === "string"
              ? message.model
              : entry.model;
        const effort =
          typeof message.providerThinkingLevel === "string"
            ? effortLevel(message.providerThinkingLevel)
            : entry.effort;
        const eventId = `message:${message.timestamp}:${
          message.responseId ?? ""
        }:${message.model ?? ""}`;
        await recordUsage(
          sessionId,
          ctx,
          message.usage,
          eventId,
          message.timestamp,
          model,
          effort,
        );
      }
      const pct = contextPct(ctx);
      if (pct !== null) entry.contextPct = pct;
      await fire("UpdateState", sessionId);
    } catch {}
  });

  pi.on("agent_end", async (event, ctx) => {
    try {
      const sessionId = currentSessionId(ctx);
      if (!sessionId) return;
      const entry = cached(sessionId);
      let last: any;
      for (const message of event.messages ?? []) {
        if (message?.role === "assistant") last = message;
      }
      if (typeof last?.stopReason === "string") {
        entry.lastStopReason = last.stopReason;
      }
      if (last?.stopReason === "error") {
        await fire("Notification", sessionId, {
          message: last.errorMessage || "pi agent error",
        });
      }
    } catch {}
  });

  pi.on("agent_settled", async (_event, ctx) => {
    try {
      const sessionId = currentSessionId(ctx);
      if (!sessionId) return;
      const entry = cached(sessionId);
      const reason = entry.lastStopReason;
      entry.lastStopReason = "";
      entry.settled = true;
      const waitingCount = reason !== "aborted" ? bgRunningCount : 0;
      entry.reportedWaitingCount = waitingCount;
      await fire(
        reason === "aborted" ? "Interrupt" : "Stop",
        sessionId,
        waitingCount > 0
          ? { state: "waiting", waiting_task_count: waitingCount }
          : { waiting_task_count: 0 },
      );
    } catch {}
  });

  pi.on("session_before_compact", async (_event, ctx) => {
    try {
      const sessionId = currentSessionId(ctx);
      if (!sessionId) return;
      await fire("PreCompact", sessionId);
    } catch {}
  });

  pi.on("session_compact", async (event, ctx) => {
    try {
      const sessionId = currentSessionId(ctx);
      if (!sessionId) return;
      const entry = cached(sessionId);
      const compaction = event.compactionEntry;
      if (compaction?.usage) {
        // The summarizer's own LLM call is real spend that no assistant
        // message reports.
        await recordUsage(
          sessionId,
          ctx,
          compaction.usage,
          `compaction:${compaction.id ?? compaction.timestamp ?? "unknown"}`,
          Date.parse(compaction.timestamp ?? "") || Date.now(),
          entry.model,
          entry.effort,
        );
      }
      const pct = contextPct(ctx);
      if (pct !== null) entry.contextPct = pct;
      await fire("PostCompact", sessionId);
      await fire("UpdateState", sessionId);
    } catch {}
  });

  pi.on("session_tree", async (event, ctx) => {
    try {
      const sessionId = currentSessionId(ctx);
      if (!sessionId) return;
      const summary = event.summaryEntry;
      if (summary?.usage) {
        const entry = cached(sessionId);
        await recordUsage(
          sessionId,
          ctx,
          summary.usage,
          `branch_summary:${summary.id ?? summary.timestamp ?? "unknown"}`,
          Date.parse(summary.timestamp ?? "") || Date.now(),
          entry.model,
          entry.effort,
        );
      }
    } catch {}
  });

  pi.on("session_compact_failed", async (_event, ctx) => {
    try {
      const sessionId = currentSessionId(ctx);
      if (!sessionId) return;
      await fire("PostCompact", sessionId);
    } catch {}
  });

  pi.on("session_shutdown", async (event) => {
    try {
      detachBgHost();
      const sessionId = cachedSessionId;
      if (!sessionId || event.reason === "reload") return;
      const entry = cached(sessionId);
      entry.ended = true;
      await fire("SessionEnd", sessionId);
    } catch {}
  });
}
