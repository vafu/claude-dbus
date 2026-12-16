# agent-dbus

A Rust D-Bus service that bridges lifecycle hooks from agentic coding tools to D-Bus. It is intentionally tool-agnostic: Claude Code, Codex, Gemini CLI, pi, or another hook-capable agent can all publish session state through the same service.

> **Work in progress** - agent hook schemas differ by tool and may change. The bridge keeps a stable D-Bus surface and maps known hook events onto it.

## How it works

```
Agent lifecycle hooks
      |
      v stdin JSON
agent-hook <agent> <EventName>   (CLI - wraps and forwards to socket)
      |
      v $XDG_RUNTIME_DIR/agent-dbus.sock
agent-dbus                       (long-running service)
      |
      +-- per-session D-Bus objects with properties
      +-- ObjectManager signals for session lifecycle
      +-- best-effort Locus DBus relations for window/app-instance -> agent-session
      +-- blocking approval/input requests -> waits for RespondToElicitation or RespondToElicitationById
      +-- Codex compact state watcher -> tails ~/.codex/log/codex-tui.log
      |
      v legacy optional
agent-dbus-locusfs-proxy         (mirrors D-Bus sessions into locusfs nodes/symlinks)
```

The service stores sessions under both agent name and session id, so `claude`, `codex`, `gemini`, and `pi` sessions can run at the same time without object-path collisions.

Hook-based session end is not sufficient on its own: Codex exposes no `SessionEnd` command hook at all, and for every agent the hook never runs if the terminal is killed. So `agent-hook` reports the pid of the owning agent process and `agent-dbus` removes top-level session objects once that process exits. `agent-hook` identifies that process by walking up the process tree for an ancestor whose name contains the agent name; if none is found it reports no pid and the session is left unwatched, because reaping the wrong pid (a short-lived wrapper shell, say) would delete live sessions.

`Stop` still means turn completion for top-level sessions. Codex subagent sessions are identified from Codex session metadata and are removed when their own `Stop` hook arrives.

Codex exposes `PreCompact`/`PostCompact`, so `compacting` state comes from hooks when they are configured. `agent-dbus` also watches the local Codex TUI log for `op.dispatch.compact` start/close lines as a fallback for Codex versions that do not emit them. The close path returns the session to `thinking`, because compaction happens inside a turn.

`Interrupt` ends a cancelled turn and returns the session to `idle`, since Codex does not emit `Stop` for an interrupted turn. `/clear` starts a new session without ending the previous one; on `SessionStart`, `agent-dbus` removes any older top-level session sharing the same window or app instance so stale hooks cannot keep reclaiming the window relation. A later `SessionStart` with `source: "resume"` reopens an ended session.

## Requirements

- Rust stable
- A running D-Bus session
- An agent tool that can run command hooks with JSON on stdin

## Build & Install

```bash
cargo build --release
cargo install --release --path agent-dbus-service
cargo install --release --path agent-dbus-locusfs-proxy
```

This installs:

- `agent-dbus` - the long-running D-Bus service
- `agent-hook` - the command invoked by agent hooks
- `agent-respond` - a terminal helper for answering pending requests
- `agent-dbus-locusfs-proxy` - optional D-Bus-to-locusfs node/symlink mirror

## Start The Service

Run `agent-dbus` before starting your agent tool. With systemd:

```ini
# ~/.config/systemd/user/agent-dbus.service
[Unit]
Description=Agent D-Bus bridge
PartOf=graphical-session.target

[Service]
ExecStart=%h/.cargo/bin/agent-dbus
Restart=on-failure

[Install]
WantedBy=graphical-session.target
```

```bash
systemctl --user enable --now agent-dbus
```

Or run it in a terminal:

```bash
agent-dbus
```

## Locus Relations

When hook metadata includes `window_id` or `app_instance_id`, `agent-dbus`
publishes best-effort relations to the Locus D-Bus service at
`org.rsynapse.Locus`:

```text
niri-window:<window-id> --org.rsynapse.window.agent-session--> agent-session:<agent>/<session-id>
app-instance:<app-instance-id> --org.rsynapse.app-instance.agent-session--> agent-session:<agent>/<session-id>
```

Relations use `SetOne`, so one window or app instance points at one current
agent session for that relation. Links are updated only when a session's
transport metadata changes, and normal session removal unsets the matching
relations when the stored `WindowId` or `AppInstanceId` is available.

## Legacy locusfs Symlink Mirror

Run `agent-dbus-locusfs-proxy` only if you still want active D-Bus sessions
mirrored into locusfs as `agent-session:<agent>/<session-id>` nodes with
window/app/project/subagent links.

The mirror writes through the locusfs filesystem surface. It creates node
directories, property files, and relation symlinks under `$LOCUS_ROOT`,
falling back to `$LOCUSFS_ROOT`, `$LOCUS_MOUNT`, or `/tmp/locusfs` when unset.
For example:

```text
/window/<window-id>/app-instance -> /app-instance/<app-instance-id>
/app-instance/<app-instance-id>/agent-session -> /agent-session/<agent>/<session-id>
/agent-session/<agent>/<session-id>/session-project -> /project/<project-root>
```

## Hook CLI

Use:

```bash
agent-hook <agent-name> <EventName>
```

Examples:

```bash
agent-hook codex Stop
agent-hook claude PermissionRequest
agent-hook gemini BeforeTool
```

If `<agent-name>` is omitted, `agent-hook` uses `$AGENT_DBUS_AGENT`, or `agent` when the environment variable is unset.

For Gemini CLI, `agent-hook gemini ...` prints `{}` when the bridge has no blocking response, because Gemini expects successful hooks to write a JSON object to stdout.

The socket message format is:

```json
{"agent":"codex","event":"Stop","data":{ "...": "agent hook input" },"app_instance_id":"...","window_id":"..."}
```

Hook metadata comes from the launching terminal environment. `app_instance_id`
uses `GHOSTTY_UUID`, then `LOCUS_APP_INSTANCE`. `window_id` uses
`NIRI_WINDOW_ID`, then `AGENT_DBUS_WINDOW`, then legacy `AGENT_DBUS_WINDOW_ID`.
If none of those are set, `agent-hook` sends empty metadata instead of guessing
from the currently focused window.

## Answer From A Terminal

If the UI is unavailable, answer a pending request directly:

```bash
agent-respond <agent-name> <session-id> "Allow"
agent-respond codex 019dea3f-6d06-79b3-96c5-35f0e602c169 "Deny"
agent-respond codex 019dea3f-6d06-79b3-96c5-35f0e602c169 --request-id req-2 "Allow"
```

Without `--request-id`, `agent-respond` answers the oldest pending request for the session. The session id is the original hook `session_id`; `agent-respond` applies the same D-Bus path escaping as the service.

## Configure Codex Hooks

Enable hooks in `~/.codex/config.toml`:

```toml
[features]
codex_hooks = true
```

Add hooks to `~/.codex/hooks.json` or `<repo>/.codex/hooks.json`:

```json
{
  "hooks": {
    "SessionStart": [{"hooks": [{"type": "command", "command": "agent-hook codex SessionStart"}]}],
    "UserPromptSubmit": [{"hooks": [{"type": "command", "command": "agent-hook codex UserPromptSubmit"}]}],
    "PreToolUse": [{"matcher": "*", "hooks": [{"type": "command", "command": "agent-hook codex PreToolUse"}]}],
    "PermissionRequest": [{"matcher": "*", "hooks": [{"type": "command", "command": "agent-hook codex PermissionRequest"}]}],
    "PostToolUse": [{"matcher": "*", "hooks": [{"type": "command", "command": "agent-hook codex PostToolUse"}]}],
    "PreCompact": [{"hooks": [{"type": "command", "command": "agent-hook codex PreCompact"}]}],
    "PostCompact": [{"hooks": [{"type": "command", "command": "agent-hook codex PostCompact"}]}],
    "Stop": [{"hooks": [{"type": "command", "command": "agent-hook codex Stop"}]}],
    "Interrupt": [{"hooks": [{"type": "command", "command": "agent-hook codex Interrupt"}]}]
  }
}
```

When Codex auto-review is enabled (`approvals_reviewer = "auto_review"` or `"guardian_subagent"`), `agent-dbus` defers the initial `PermissionRequest` hook without showing a dialog so Codex's reviewer can decide first. Dialogs are shown only for payloads that identify a reviewer-denied fallback, or when Codex is using the normal user reviewer.

Blocking permission requests are only claimed when an approval UI is attached.
Such a UI opts in by owning the well-known bus name
`io.github.AgentDBus.ApprovalUI`; while it is unowned, `agent-dbus` returns no
decision so the agent falls back to its own native approval prompt instead of
waiting on a request nothing can answer. This avoids the agent sitting on
`running hook` when no bridge approval client is running.

Codex session objects are cleaned up automatically when the originating Codex process exits, as they are for every other agent.

## Configure Gemini CLI Hooks

Add hooks to `~/.gemini/settings.json` or `<repo>/.gemini/settings.json`:

```json
{
  "general": {
    "defaultApprovalMode": "auto_edit"
  },
  "hooksConfig": {
    "enabled": true
  },
  "hooks": {
    "SessionStart":        [{"matcher": "*", "hooks": [{"type": "command", "command": "agent-hook gemini SessionStart"}]}],
    "SessionEnd":          [{"matcher": "*", "hooks": [{"type": "command", "command": "agent-hook gemini SessionEnd"}]}],
    "BeforeAgent":         [{"matcher": "*", "hooks": [{"type": "command", "command": "agent-hook gemini BeforeAgent"}]}],
    "AfterAgent":          [{"matcher": "*", "hooks": [{"type": "command", "command": "agent-hook gemini AfterAgent"}]}],
    "BeforeModel":         [{"matcher": "*", "hooks": [{"type": "command", "command": "agent-hook gemini BeforeModel"}]}],
    "AfterModel":          [{"matcher": "*", "hooks": [{"type": "command", "command": "agent-hook gemini AfterModel"}]}],
    "BeforeToolSelection": [{"matcher": "*", "hooks": [{"type": "command", "command": "agent-hook gemini BeforeToolSelection"}]}],
    "AfterTool":           [{"matcher": "*", "hooks": [{"type": "command", "command": "agent-hook gemini AfterTool"}]}],
    "PreCompress":         [{"matcher": "*", "hooks": [{"type": "command", "command": "agent-hook gemini PreCompress"}]}],
    "Notification":        [{"matcher": "*", "hooks": [{"type": "command", "command": "agent-hook gemini Notification"}]}]
  }
}
```

Do not enable `BeforeTool` with matcher `"*"` unless you want the bridge to ask before every tool call. Gemini hook matchers run by tool name/regex, not only when Gemini's policy engine would request confirmation. Let Gemini's native approval mode and policy engine handle tool permission prompts; the passive hooks above still publish status, model, lifecycle, notification, and post-tool updates.

## Configure Claude Code Hooks

Add hooks to `~/.claude/settings.json`:

```json
{
  "statusLine": {"type": "command", "command": "agent-hook claude UpdateState"},
  "hooks": {
    "Stop":              [{"hooks": [{"type": "command", "command": "agent-hook claude Stop"}]}],
    "SessionStart":      [{"hooks": [{"type": "command", "command": "agent-hook claude SessionStart"}]}],
    "SessionEnd":        [{"hooks": [{"type": "command", "command": "agent-hook claude SessionEnd"}]}],
    "Notification":      [{"hooks": [{"type": "command", "command": "agent-hook claude Notification"}]}],
    "PermissionRequest": [{"hooks": [{"type": "command", "command": "agent-hook claude PermissionRequest"}]}],
    "Elicitation":       [{"hooks": [{"type": "command", "command": "agent-hook claude Elicitation"}]}],
    "PreToolUse":        [{"hooks": [{"type": "command", "command": "agent-hook claude PreToolUse"}]}],
    "PostToolUse":       [{"hooks": [{"type": "command", "command": "agent-hook claude PostToolUse"}]}],
    "TaskCompleted":     [{"hooks": [{"type": "command", "command": "agent-hook claude TaskCompleted"}]}],
    "UserPromptSubmit":  [{"hooks": [{"type": "command", "command": "agent-hook claude UserPromptSubmit"}]}],
    "PreCompact":        [{"hooks": [{"type": "command", "command": "agent-hook claude PreCompact"}]}]
  }
}
```

## Configure OpenCode Hooks

OpenCode integrates through a plugin rather than command hooks. Copy
`opencode-plugin/agent-dbus.js` from this repository to
`~/.config/opencode/plugins/agent-dbus.js` (global) or
`<project>/.opencode/plugins/agent-dbus.js` (project), then restart OpenCode:

```bash
mkdir -p ~/.config/opencode/plugins
cp opencode-plugin/agent-dbus.js ~/.config/opencode/plugins/agent-dbus.js
```

The plugin forwards OpenCode lifecycle into the same hook events the other
agents use:

| OpenCode | agent-dbus event |
|----------|------------------|
| `session.created` | `SessionStart` |
| `chat.message` | `UserPromptSubmit` (thinking) |
| `chat.params` | `BeforeModel` (thinking + model) |
| `chat.headers` | `Telemetry` (effective reasoning effort after params hooks) |
| `message.part.updated` / `step-finish` | `Telemetry` (normalized per-request token consumption) |
| `tool.execute.before` | `PreToolUse` (tool-use) |
| `tool.execute.after` | `PostToolUse` (thinking) |
| `session.status` idle / `session.idle` | `Stop` (idle + task complete) |
| `session.status` busy | `UpdateState` (thinking) |
| `session.deleted` | `SessionEnd` (removes the session) |
| `experimental.session.compacting` | `PreCompact` (compacting) |
| `session.compacted` | `UpdateState` (idle) |
| `session.updated` | `UpdateState` (title/model/cost sync) |
| `session.error` | `Notification` |
| `permission.asked` | `PermissionRequest` (blocking approval) |
| `question.asked` | `AttentionRequired` with reason `question` |

Approval behavior notes:

- Answering in the shell UI replies `once` (`Allow`), `always`
  (`Always allow`), or `reject` (`Deny`) through OpenCode's permission API.
  Replies bypass the plugin SDK client and POST to the live OpenCode
  listener instead, because plugin SDK replies are silently dropped upstream
  (anomalyco/opencode#28037). The `permission.ask` hook itself never fires
  upstream (anomalyco/opencode#7006), so approvals use the
  `permission.asked` event path.
- Approving or denying in OpenCode's own UI first wins; the bridge copy of
  the request retires at the next turn boundary.
- `question` tool prompts are surfaced as attention only and must be
  answered in OpenCode's UI.
- OpenCode subagent sessions carry a parent id, so they are tracked as
  subagents (`IsSubagent`, `ParentSessionId`) and removed on `Stop`, like
  Codex subagents. Subagent sessions never claim window or app-instance
  linkage: they run inside their parent's context, and claiming it would
  shadow the parent wherever the first match wins. The plugin therefore
  repeats the parent id on every hook payload for known subagents.

When `agent-dbus` is not running (or `agent-hook` is missing), every plugin
hook degrades to a silent no-op and OpenCode keeps working with its native
approval prompts.

## Configure Pi Hooks

pi integrates through a TypeScript extension rather than command hooks. Copy
`pi-extension/agent-dbus.ts` from this repository to
`~/.pi/agent/extensions/agent-dbus.ts` (global) or
`<project>/.pi/extensions/agent-dbus.ts` (project), then restart pi:

```bash
mkdir -p ~/.pi/agent/extensions
cp pi-extension/agent-dbus.ts ~/.pi/agent/extensions/agent-dbus.ts
```

`agent-hook` must be on `PATH` (override with `AGENT_HOOK_BIN`). The extension
forwards pi lifecycle into the same hook events the other agents use:

| pi event | agent-dbus event |
|----------|------------------|
| `session_start` | `SessionStart` (also baselines resumed/forked history); `reload` sends `UpdateState` instead |
| `before_agent_start` | `UserPromptSubmit` (thinking) |
| `message_end` (assistant) | `Telemetry` (normalized usage) and `UpdateState` |
| `tool_result` with usage | `Telemetry` (nested tool LLM work) |
| `tool_execution_start` | `PreToolUse` (tool-use) |
| `tool_execution_end` | `PostToolUse` (thinking) |
| `agent_settled` | `Stop`, or `Interrupt` when the final response was aborted |
| `session_before_compact` | `PreCompact` (compacting) |
| `session_compact` / `session_compact_failed` | `PostCompact` + `UpdateState` (compaction usage becomes `Telemetry`) |
| `session_tree` with a branch summary | `Telemetry` (branch-summary usage) |
| `session_info_changed` | `UpdateState` (title sync) |
| `model_select` / `thinking_level_select` | `Telemetry` (model/effort metadata) |
| `agent_end` with error | `Notification` |
| `session_shutdown` | `SessionEnd` (not on `reload`) |
| `tool_call` | `PermissionRequest` when approvals are enabled |

Approval behavior notes:

- Approvals are opt-in. Pass `--agent-dbus-approvals` or set
  `AGENT_DBUS_PI_APPROVALS=1`; without it pi runs its own tool flow and the
  extension only mirrors passive events.
- Only mutating tools are gated: `bash`, `powershell`, `edit`, and `write`.
  Read-only tools such as `read`, `grep`, `find`, and `ls` never wait on the
  bridge.
- If no `io.github.AgentDBus.ApprovalUI` owns the bus name, the request returns
  immediately and the tool runs normally. Denying in the shell UI blocks the
  tool and reports a synthetic `PostToolUse` so pending attention clears.
- pi reports `max` thinking as `xhigh`, the highest agent-dbus effort level.

When `agent-dbus` is not running (or `agent-hook` is missing), every hook
degrades to a silent no-op and pi keeps working.

## D-Bus Interface

### Root Object

**Bus name:** `io.github.AgentDBus`
**Path:** `/io/github/AgentDBus`
**Interface:** `org.freedesktop.DBus.ObjectManager`

Use `GetManagedObjects` to list all active sessions.

A session object is published only after the triggering hook has been applied to
it, so its `InterfacesAdded` payload already carries the real `WindowId`,
`AppInstanceId`, `State` and `Cwd` rather than empty defaults. Consumers that
snapshot properties out of `InterfacesAdded` — rather than following
`PropertiesChanged` on the session path — can therefore match a session to its
window as soon as it appears.

Note that properties still change afterwards. `WindowId` in particular is
normally fixed for the life of a session, but it does change if the same session
id is resumed in a different terminal window, so a consumer that needs to follow
that must watch `PropertiesChanged`.

### Session Objects

**Path:** `/io/github/AgentDBus/sessions/<agent_name>/<session_id>`
**Interface:** `io.github.AgentDBus1.Session`

#### Properties

| Property | Type | Description |
|----------|------|-------------|
| `SessionId` | `s` | Original hook session id |
| `AgentName` | `s` | Agent backend name, such as `codex` or `claude` |
| `AppInstanceId` | `s` | App instance id supplied by hook environment, for metadata mirrors |
| `WindowId` | `s` | Window id supplied by hook environment, for metadata mirrors |
| `IsSubagent` | `b` | `true` when the session is a spawned subagent |
| `ParentSessionId` | `s` | Parent session id for subagents |
| `AgentNickname` | `s` | Codex subagent nickname when supplied |
| `AgentRole` | `s` | Codex subagent role, such as `explorer` or `worker`, when supplied |
| `SessionTitle` | `s` | Codex thread/session title when available, including automatic titles and manual renames |
| `State` | `s` | `no-session`, `idle`, `thinking`, `tool-use`, `compacting` |
| `TaskComplete` | `b` | `true` when the current task/turn completes |
| `RequiresAttention` | `b` | `true` when an approval/input request, Plan mode prompt, tool suggestion, or turn-complete attention marker is waiting |
| `AttentionReasons` | `as` | Active attention reason keys, including `pending-request`, `request-user-input`, `plan-mode-prompt`, `agent-turn-complete`, `tool-suggestion`, and native Codex approval aliases |
| `ContextPct` | `d` | Context window usage percentage when supplied by input |
| `ModelName` | `s` | Active model slug or display name |
| `ProviderId` | `s` | Configured provider id detected from the agent payload and profile. Codex resolves `openrouter` through its `CODEX_HOME` auth command to a key filename such as `openrouter-personal`; empty when unknown. Preserved when a later hook omits it |
| `ReasoningEffort` | `s` | Selected effort: `unknown`, `none`, `minimal`, `low`, `medium`, `high`, or `xhigh` |
| `TokenUsage` | `a{st}` | Provider-reported cumulative session token counters; absent keys are unavailable |
| `LastTokenUsage` | `a{st}` | Latest reported model-request counters, not a whole user turn |
| `UsageEpoch` | `t` | Counter epoch; changes when the source resets or is replaced |
| `UsageRevision` | `t` | Accepted usage observation revision within this exported session object |
| `Cwd` | `s` | Working directory |
| `CostUsd` | `d` | Total API cost when supplied by input |
| `FiveHourUsagePct` | `d` | Current 5-hour usage percentage, when available |
| `FiveHourResetsAt` | `t` | Unix timestamp for the 5-hour usage reset |
| `SevenDayUsagePct` | `d` | Current 7-day usage percentage, when available |
| `SevenDayResetsAt` | `t` | Unix timestamp for the 7-day usage reset |
| `PendingPrompt` | `s` | Prompt for the oldest pending request, for compatibility |
| `PendingDetailKind` | `s` | Detail format for the oldest pending request, such as `diff`, `command`, `json`, or `text` |
| `PendingDetailText` | `s` | Full detail text for the oldest pending request |
| `PendingOptions` | `as` | Options for the oldest pending request, for compatibility |
| `PendingOptionDescriptions` | `as` | Details for each option on the oldest pending request |
| `PendingCount` | `u` | Number of pending approval/input requests |
| `PendingRequestIds` | `as` | Request ids for all pending approval/input requests |
| `PendingPrompts` | `as` | Prompts for all pending approval/input requests |
| `PendingDetailKinds` | `as` | Detail formats for all pending approval/input requests |
| `PendingDetailTexts` | `as` | Full detail text for all pending approval/input requests |
| `PendingOptionsList` | `aas` | Options for all pending approval/input requests |
| `PendingOptionDescriptionsList` | `aas` | Details for each option on all pending approval/input requests |

#### Methods

| Method | Signature | Description |
|--------|-----------|-------------|
| `RespondToElicitation` | `s` | Send answer to the oldest pending approval/input request |
| `RespondToElicitationById` | `ss` | Send answer to a specific pending request id |

#### Signals

| Signal | Signature | Description |
|--------|-----------|-------------|
| `ElicitationRequested` | `sas` | `prompt`, `options` - agent needs user input |
| `ElicitationRequestedWithId` | `ssas` | `request_id`, `prompt`, `options` - id-aware request signal |
| `ElicitationRequestedWithDetails` | `sasas` | `prompt`, `options`, `option_descriptions` - includes per-option descriptions |
| `ElicitationRequestedWithIdAndDetails` | `ssasas` | `request_id`, `prompt`, `options`, `option_descriptions` - id-aware signal with per-option descriptions |
| `Notification` | `s` | `message` - notification from a compatible hook |
| `TokenUsageReported` | `(ttssssa{st}a{st})` | Coherent usage report: epoch, revision, source RFC3339 timestamp, turn id, model, reasoning effort, delta counters, cumulative counters |

### Provider Usage Objects

Provider usage is account-level and separate from per-session telemetry.
Configure one or more OpenRouter inference keys in
`$XDG_CONFIG_HOME/agent-dbus/providers.toml` (falling back to
`~/.config/agent-dbus/providers.toml`):

```toml
[[providers]]
name = "Personal OpenRouter"
kind = "openrouter"
key_file = "~/.secrets/openrouter-personal"
management_key_file = "~/.secrets/openrouter-management"
enabled = true
refresh_seconds = 300
```

Relative key paths resolve against the config directory, `~/` expands to
`$HOME`, and only the first non-empty line of a key file is read (trimmed,
with an optional `Bearer ` prefix). Key material and key-file paths are never
published on D-Bus or logged. The `Label` property is empty when the upstream
label looks like a key or masked key; otherwise it carries a human label.
The registry and key files are re-read without
restarting the service. A provider id defaults to the key filename; Codex
sessions use that same filename when resolving the account named by their
profile's auth command.

`management_key_file` is optional. When set, the provider also queries
`POST https://openrouter.ai/api/v1/analytics/query` for per-model spend and
publishes it as the model-usage fields. This needs an OpenRouter **management**
key (inference keys get `403`); create a read-only one at
`https://openrouter.ai/settings/management-keys` and keep it separate from the
inference key. Without it, budgets and spend are still published but the model
rows stay empty.

**Manager path:** `/io/github/AgentDBus/providers`
**Manager interface:** `io.github.AgentDBus1.Providers`

| Property | Type | Description |
|----------|------|-------------|
| `ProviderIds` | `as` | Configured provider ids |
| `ProviderPaths` | `as` | Provider object paths |
| `Revision` | `t` | Registry snapshot revision |
| `ConfigError` | `s` | Last invalid-reload error; empty when the registry is valid |
| `LastReloadUnix` | `t` | Last registry reload attempt, including failed reloads |

Methods: `RefreshAll()`, `RefreshProvider(id)`, and `ReloadConfig()`.

**Provider path:** `/io/github/AgentDBus/providers/<provider-id>`
**Provider interface:** `io.github.AgentDBus1.Provider`

Each provider object publishes `Id`, `Name`, `Kind`, `Enabled`, and `State`
(`disabled`, `pending`, `ok`, or `error`). OpenRouter fields map directly from
`GET https://openrouter.ai/api/v1/key`:

- Limits: `HasLimit`, `LimitUsd`, `HasLimitRemaining`,
  `LimitRemainingUsd`, `LimitReset`, `IncludeByokInLimit`.
- Spend: `UsageUsd`, `UsageDailyUsd`, `UsageWeeklyUsd`, `UsageMonthlyUsd`,
  and matching `ByokUsage*` fields.
- Free tier: `IsFreeTier`, `FreeModelDailyUsed`,
  `FreeModelDailyLimit`, `FreeModelDailyRemaining`.
- Effective budget: `EffectiveBudget` as one optional row of `(scope, limit,
  spend, remaining, reset interval, include BYOK)`. `Budgets` carries every
  applicable account budget in the same shape.
- Model usage: `ModelUsage` as rows of `(model, provider, requests, input
  tokens, output tokens, total tokens, cost, unpriced requests)`, plus
  `ModelUsageState` (`ok`, `empty`, or `unavailable`), `ModelUsageSource`,
  `ModelUsageWindowDays`, and `ModelUsageError` (analytics only).
- Health: `LastAttemptUnix`, `LastSuccessUnix`, `LastHttpStatus`,
  `RefreshError`, `Stale`, and `Revision`; method `Refresh()` and signal
  `Refreshed(revision)`.

Budget rows have signature `a(sdddsb)` and model rows have signature
`a(ssuuuu du)`. Consumers should treat the effective-budget list as empty when
no budget applies; it carries one row otherwise. Model rows come from the
analytics API when a `management_key_file` is configured: `ModelUsageState` is
`ok`, `empty`, or `unavailable`, `ModelUsageSource` is `openrouter-analytics`,
and `ModelUsageError` explains why rows are missing. AgentDBus does not publish
the management key, key-file paths, or workspace identifiers.

A failed refresh retains the last successful snapshot and reports the error.
Backoff is 1, 2, 5, 10, then 30 minutes; a manual refresh retries immediately.
`Stale` is true before the first success and after twice the configured
refresh interval without a success.

Multiple accounts share the provider kind `openrouter` but have distinct ids
from their key filenames. Codex sessions resolve through the `CODEX_HOME`
reported by `agent-hook`; if a session cannot be matched unambiguously, it
keeps the generic `openrouter` value instead of guessing.

### Reasoning and token telemetry

The vocabulary is provider-neutral; Codex, OpenCode, and pi implement it. Token
maps use `input`, `output`, `cache_read_input`, `cache_write_input`,
`reasoning_output`, and `total`. Counts are unsigned 64-bit integers. Missing
keys mean unavailable; an explicit zero means the producer reported zero.
Input includes cache reads/writes; output includes reasoning. These are
overlapping totals and breakdowns: do not add cache or reasoning to `total`.
Future provider adapters must normalize their accounting to this convention.

Codex telemetry follows `turn_context` and `event_msg/token_count` records in
its rollout under `$CODEX_HOME` (default `~/.codex`). Because several Codex
profiles commonly run side by side, the service reads every home it can find:
`$CODEX_HOME` of the service process (if set), `~/.codex`, and any `~/.codex-*`
profile directory that contains `sessions/` or `config.toml`. Session lookup,
the TUI log watchers, session-index titles, and `state_5.sqlite` titles all span
those homes. An inotify-backed watcher reads complete appended JSONL records
without a polling timer. Hooks reconcile
the same reader before updates and session removal. Partial lines are retained,
and replacement/truncation establishes a new epoch and historical baseline.
Telemetry updates metadata only; it never changes lifecycle state or creates
objects for sessions that have ended.

Initial history populates properties without replaying consumption signals.
Repeated cumulative snapshots and rate-limit-only events do not produce usage
increments. A counter decrease establishes a new baseline with an empty delta;
synthetic context-full records whose totals do not equal input plus output are
excluded. Newly appearing optional breakdowns are baselined rather than
backfilled. Session totals are the producer's totals, including resumed history;
consumers should baseline snapshots and use live deltas for time-range metrics.
Root and subagent usage remain separate, without adding children to their parent.

`TokenUsageReported` carries the model and effort associated with that record,
so clients need not join independent property notifications. The latest
properties support discovery and reconnect baselines; signals are live events,
not a durable replay log. Reasoning effort is selected configuration, not a
measurement of reasoning duration. Unavailable metadata is `unknown`.

OpenCode's plugin forwards unique `step-finish` parts, not assistant message
snapshots (which repeat usage) or streaming text/reasoning deltas. Its native
input bucket excludes cache reads/writes and its output bucket excludes
reasoning. The plugin adds those buckets back to produce the same inclusive
`input`, `output`, and `total` used by Codex. It validates nonnegative safe
integers; unavailable/incomplete usage is not synthesized as zero.

Reasoning effort comes from effective `chat.params` options, read again in
`chat.headers` after other params hooks have run. Arbitrary variant labels and
budget-only thinking configurations remain `unknown`. Each usage report uses
its assistant message's model and corresponding request context, independently
of the session's currently selected model. A single read of the live session
HTTP endpoint baselines resumed cumulative counters when available; historical
imports/forks are not emitted as new usage. Older OpenCode versions without
session-level counters expose totals for observed steps only.

Passive events and socket writes are serialized per session, preserving final
child usage before `Stop`. Duplicate step IDs are retained in a bounded
4096-event window by both plugin and bridge. Closed-session telemetry is ignored.
Bridge reconnects receive cumulative snapshots without replaying them as live
consumption. The plugin is loaded at OpenCode startup: after replacing it, quit
and restart OpenCode to enable the new hooks.

pi's extension applies the same normalization: its native `input` excludes
cache reads/writes, so the extension adds those buckets back, and its `output`
already includes reasoning. It baselines the branch at `session_start` without
replaying resumed or forked history, deduplicates live assistant messages by
timestamp and response id, deduplicates tool-result usage by call id, and sends
cumulative totals for bridge-restart recovery. Summarizer usage from compaction
and branch-summary entries is reported as live consumption rather than baseline
history. Model and thinking-level changes emit metadata-only telemetry.

Plugin/extension verification (no extra dependencies):

```sh
node --test opencode-plugin/agent-dbus.test.mjs
node --test pi-extension/agent-dbus.test.mjs
```

### Introspect

```bash
busctl --user tree io.github.AgentDBus
busctl --user introspect io.github.AgentDBus /io/github/AgentDBus/sessions/codex/<id>
busctl --user call io.github.AgentDBus /io/github/AgentDBus org.freedesktop.DBus.ObjectManager GetManagedObjects
```

## States

| State | Trigger |
|-------|---------|
| `no-session` | Default before first event |
| `idle` | `SessionStart`, `Stop`, `Interrupt`, `AfterAgent`, or first status update |
| `thinking` | `UserPromptSubmit`, `BeforeAgent`, `BeforeModel`, `BeforeToolSelection`, `AfterModel`, `PostToolUse`, `AfterTool`, or `PostCompact` |
| `tool-use` | `PreToolUse` or `BeforeTool` |
| `compacting` | `PreCompact` or `PreCompress` |
| `PostCompact` | Returns `compacting` to `thinking`; the turn is still running |

Completion is sticky until the next turn starts. A late hook from the finished
turn cannot move `State` back to `thinking`, `tool-use`, or `compacting` after
`Stop`, `AfterAgent`, `Interrupt`, or `TaskCompleted` has set `TaskComplete`.
`SessionStart`, `UserPromptSubmit`, `BeforeAgent`, `BeforeModel`, and
`BeforeToolSelection` begin a new turn and clear it. This ordering guarantee
matters because hook connections are processed concurrently, so an earlier
tool event may still be applying after the completion event arrives.

## Flags

| Flag | Set by | Cleared by |
|------|--------|------------|
| `TaskComplete` | `Stop`, `Interrupt`, `AfterAgent`, `TaskCompleted` | `SessionStart`, `UserPromptSubmit`, `BeforeAgent` |
| `RequiresAttention` | `PermissionRequest`, Gemini `BeforeTool`, `Elicitation`, `RequestUserInput`, Codex `PreToolUse` for `request_user_input`, `PlanModePrompt`, `AgentTurnCompleteAttention`, `ToolSuggestion`, native Codex approval aliases, `AttentionRequired` | `PostToolUse`, `AfterTool`, user response, matching `*Resolved` events, `AttentionResolved`, `UserPromptSubmit`, `BeforeAgent` |

Non-blocking attention events use internal reason keys so overlapping prompts do not clear each other. `AttentionRequired` and `AttentionResolved` accept `reason`, `kind`, or `attention_kind` in the hook data; if omitted, the reason is `attention`.

`RequiresAttention` is derived from both the attention reasons and the pending
request list, so a pending request keeps it set until that request is retired.
Agents may prompt in their own UI as well as through the hook, which leaves the
bridge holding a request nobody will answer. Two things retire those:

- A `PostToolUse`/`AfterTool` whose `tool_name` matches the request's tool. The
  tool only runs once the prompt is answered, so the request is moot. Matching
  is scoped to that tool because other tools may still be waiting on prompts of
  their own.
- A turn boundary — `SessionStart`, `Stop`/`AfterAgent`, `TaskCompleted`,
  `UserPromptSubmit`/`BeforeAgent`/`BeforeModel`/`BeforeToolSelection`,
  `PreCompact`/`PreCompress` — which cancels every pending request on the
  session.

Retiring a request this way cancels it, so the blocked hook returns immediately
with no answer and the agent falls back to its own decision, rather than waiting
out `AGENT_DBUS_ELICITATION_TIMEOUT_SECS` (10 minutes by default).
Native Codex approval aliases are `ExecApprovalRequest`, `ApplyPatchApprovalRequest`, `RequestPermissions`, and `McpServerElicitationRequest`, with matching `*Resolved` events.
