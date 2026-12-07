# Metrics as raw events from harness hooks

Captured: 2026-12-07

## Context

The user wants `mfleet` to collect metrics through harness hooks and keep
them in its own SQLite database, so they survive after harnesses delete
old session transcripts (see "Stats" in
[Harness hooks](2026-11-23-harness-hooks.md)). The metrics should be
stored as raw-ish events. The user asked which events to use, giving
`SessionStarted` and `SkillUsed` as examples.

## Ideas

The event list below was suggested by Claude in the conversation, not
decided by the user. It was then checked against what each harness
actually provides (see "What each harness provides").

Naming: dotted lowercase past tense, such as `session.started` and
`tool.finished`. This matches the agent-fleet style in
[Event log, as agent-fleet does it](2026-11-23-event-log-reference.md).

Fields on every event:

- `id` (ULID), `ts`;
- `host`, `harness` and harness version;
- `session_id`, `parent_session_id`;
- `project` (repo root), `cwd`;
- active profiles, agent type, role;
- `type`, `data`;
- `raw`: the harness's original hook payload, kept for metrics whose use
  isn't known yet.

Suggested events:

| Event | Main `data` |
|---|---|
| `session.started` | start reason (startup, resume, clear, compact, fork), model, permission mode |
| `session.ended` | reason, duration |
| `session.compacted` | trigger (manual or auto), tokens before |
| `session.state` | `working`, `waiting`, `idle`, or `done` |
| `turn.started` | prompt source, prompt length (a hash instead of the text) |
| `turn.ended` | duration, number of model calls, size of the last message |
| `usage.recorded` | one per model call: model, input, output, reasoning, cache read, and cache creation tokens |
| `tool.called` | tool name, tool call ID, input size, Bash command name |
| `tool.finished` | duration, exit code, raw output bytes, bytes sent to the agent (for the compression %) |
| `tool.blocked` | which hook, reason |
| `skill.used` | skill name, the profile or project it came from |
| `connector.called` | connector, operation, duration, ok or failed, auth failure |
| `context.injected` | what was injected (e.g. the orchestrator skill), size, why (start or compaction) |
| `hook.failed` | which hook, error, fail-open or hard stop |
| `agent.spawned`, `agent.finished`, `agent.asked` | agent type, model, harness, parent, result |
| `task.created`, `task.state` | as in [Tasks](2026-11-23-tasks.md) |

The user's idea: the event written at the end of each agent turn
(`turn.ended`) stores the context size so far and the estimated cost so
far. Then:

- the last turn's event holds the session's total cost;
- the cost growth over the session can be visualised, from start to end,
  turn by turn.

If a harness doesn't provide an estimated cost and `mfleet` has to
calculate it, compactions need to be accounted for. A compaction shrinks
the context, so the cost grows more slowly afterwards, but the cost so
far can only grow, faster or slower with each turn. It never goes down.

`connector.called`, `agent.*`, and `task.*` come from `mfleet`'s own
commands, so they don't depend on harness hooks. `connector.called` is
also where auth failures would show up (see
[Connectors, credentials, and secrets](2026-11-23-connectors-credentials-and-secrets.md)).

Keeping `usage.recorded` close to the fields CLIProxyAPI and cpamp use
(see [Harness hooks](2026-11-23-harness-hooks.md)) would make the data
easier to compare later. Hooks can't give time to first token or
per-request latency; only a proxy sees those.

## What each harness provides

Checked by three sub-agents on 2026-12-07 against official docs and
source code. Sources:

- Claude Code: https://code.claude.com/docs/en/hooks.md, plus the
  sessions, monitoring-usage, and statusline docs.
- Codex: https://learn.chatgpt.com/docs/hooks and `openai/codex` `main`
  (latest release rust-v0.174.0, 2026-12-04). The docs don't say which
  version added which event.
- Pi: `packages/coding-agent/docs/extensions.md` and related docs and
  source in `earendil-works/pi` (formerly `badlogic/pi-mono`), package
  `@earendil-works/pi-coding-agent` v1.8.0.

### Per event

| Event | Claude Code | Codex | Pi |
|---|---|---|---|
| `session.started` | `SessionStart`: `source` (startup, resume, clear, compact, fork), `model` (optional), `permission_mode`. Complete. | `SessionStart`: `source` (same values), `model`, `permission_mode`. Complete. | `session_start`: reason (startup, reload, new, resume, fork), model from `ctx.model`. No "clear" or "compact" reason; Pi has no permission modes. |
| `session.ended` | `SessionEnd`, with values clear, resume, logout, prompt_input_exit, other. Input fields unverified. No duration. | `SessionEnd`: `reason` is always `other`. Fires late (archive, close, or 30 minutes idle), 1s timeout. No duration. | `session_shutdown`: reason (quit, reload, new, resume, fork). Fires on Ctrl+C, Ctrl+D, SIGHUP, SIGTERM. No duration. |
| `session.compacted` | `PreCompact`: `trigger` (manual, auto). No token count. | `PreCompact` and `PostCompact`: `trigger`. No token count in the payload; the transcript's last `token_count` has it. | `session_before_compact`, `session_compact`, `session_compact_failed`: reason (manual, threshold, overflow) and `tokensBefore`. Complete. |
| `session.state` | Working on `UserPromptSubmit`, done on `Stop`. Waiting via `Notification` (`permission_prompt` about 6s after the prompt shows, `idle_prompt` about 60s after finishing) or `PermissionRequest` right away. No idle event. | Working on `UserPromptSubmit`, done on `Stop`, waiting for approval on `PermissionRequest`, plus `Interrupt`. No idle or "waiting for input" hook. | `agent_start`, `agent_settled` (truly idle), `ui_prompt_start` and `ui_prompt_end`, `ctx.isIdle()`. All states can be derived. |
| `turn.started` | `UserPromptSubmit`: `prompt`, so length works. No prompt source; `UserPromptExpansion` gives slash and MCP expansion type. | `UserPromptSubmit`: `turn_id`, `prompt`. Prompt source unverified. | `input`: text and source (interactive, rpc, extension). Pi's own "turn" is one model call; the user's turn is Pi's agent run. |
| `turn.ended` | `Stop`: `last_assistant_message`. No duration or model-call count. `StopFailure` has the error. | `Stop`: `last_assistant_message`. Duration is in the transcript (`TurnComplete.duration_ms`). Model calls can be counted from `PostModelRequest`. | `agent_settled` with `turn_end` and `message_end`. Count `turn_start` for model calls; compute duration. |
| `usage.recorded` | No hook has per-call tokens. Transcript usage per message is undocumented (the format is internal). The documented source is the OpenTelemetry event `claude_code.api_request` (model, input, output, cache read, cache creation, cost, duration), which needs telemetry on. | `PostModelRequest`: `token_usage` per model call (input, cached, cache write, output, reasoning), `status`, `error`. Complete. | `message_end` for assistant messages, or `turn_end.message.usage`: input, output, cache read, cache write, reasoning (optional), total, cost, provider, model. Complete. |
| `tool.called` | `PreToolUse`: `tool_name`, `tool_use_id`, `tool_input`. Complete. | `PreToolUse`: same fields. Hosted tools such as web search don't fire it. | `tool_call` or `tool_execution_start`: name, ID, input. Complete. |
| `tool.finished` | `PostToolUse` and `PostToolUseFailure`: `duration_ms` (optional). No exit code field; it only appears as "Exit code N" in the failure error text. Raw size from `tool_response`. | `PostToolUse`: `tool_response`. No documented duration or exit code. | `tool_execution_end`: `durationMs`. Exit code in `structuredContent.exit_code`. Raw bytes only when the output was truncated; otherwise measure the content. |
| `tool.blocked` | `PermissionDenied`: tool, ID, reason. Other hooks' blocks aren't attributed. | Only your own hook's decisions are visible. | Only your own extension's blocks are visible. |
| `skill.used` | No event. `PreToolUse` with tool name `Skill`; the skill name field is unverified. | No event. A read of `SKILL.md`, a `skills.read` tool call, or a `<skill>` block on a `$skill` mention. Codex detects skill use internally but doesn't expose it to hooks. | No event. A read of `SKILL.md`, `/skill:` input, or the list of available skills in `before_agent_start`. |
| `context.injected` | Only your own `additionalContext`. `InstructionsLoaded` reports loaded memory files. | Only your own hook output. `additionalContext` works on SessionStart, UserPromptSubmit, PreToolUse, PostToolUse, SubagentStart. Hook output is capped at about 2,500 tokens. | Only your own extension's injections. |
| `hook.failed` | No event. | No hook. `HookStarted` and `HookCompleted` exist only on the app-server stream. | No event. Extension errors are logged and the agent continues. |

### Gaps in all three

- No session duration. `mfleet` computes it from its own
  `session.started`.
- No event for a hook that failed, and no record of which hook blocked a
  tool or injected context. `mfleet hooks` logs its own.
- No skill-used event. It has to be inferred from tool calls or file
  reads.

### Other findings

- Claude Code also has `PreModelSwitch` and `PostModelSwitch`, and
  `SessionStart` on resume includes `context_tokens` and an estimated
  cache-write cost. Many other events were not verified (TaskCreated,
  FileChanged, WorktreeCreate, and others).
- Codex transcripts ("rollouts") keep `token_count`, `TurnStarted`, and
  `TurnComplete`, but not tool exit codes or hook events. Codex calls the
  transcript format unstable.
- Pi has many more events: model and thinking-level changes, fork and
  branch navigation, provider request and response, and more. An
  extension can call out over the network with `fetch` or run commands
  with `pi.exec`.

## Status line as a metrics source

Idea from the user, "if it helps": a `mfleet statusline claude`
subcommand that renders a status line the user likes and, at the same
time, records the metric data Claude Code passes to it. Example of the
look the user wants:

```
~/p/mfleet (main) | Opus 5.5 [medium] | ctx:46% (185k)
current ●●○○○○○○○○  20% ↻ 2hr 6min
weekly  ●○○○○○○○○○  10% ↻ sun 09:00
```

Where Claude Code's `/usage` screen gets its data (checked by a
sub-agent against https://code.claude.com/docs/en/costs.md,
https://code.claude.com/docs/en/statusline.md, and
https://code.claude.com/docs/en/monitoring-usage.md):

- **Plan limits** (current session and weekly %, reset times) come from
  "the usage endpoint" on Anthropic's servers. The endpoint isn't named
  in the docs. On failure, `/usage` shows the last bars from the past 60
  minutes.
- **"What's contributing to your usage"** (shares for skills, subagents,
  plugins, MCP servers over the last 24 hours or 7 days) is computed from
  local session history on the machine. The docs don't name the files.
- **The session block** (estimated cost, durations, code changes, tokens
  by model, prompt cache stats) is tracked in-process from the API
  responses' token fields. Cost is computed locally at list price
  (`modelPricing` can override it). It resets on `/clear`.

What a status line command receives as JSON on stdin:

- `rate_limits.five_hour` and `rate_limits.seven_day`, each with
  `used_percentage` and `resets_at` (epoch seconds). Only for Pro, Max,
  and Ultra subscribers, and only after the first API response.
- `cost.total_cost_usd`, `cost.total_duration_ms`,
  `cost.total_api_duration_ms`, `cost.total_lines_added`,
  `cost.total_lines_removed`.
- `context_window.*`.
- `prompt_cache.*`: `hit_ratio`, `misses`, `warm`, `ttl`, `expires_at`.

These are session totals, not per-call numbers, and the status line
isn't a hook. Plan limits aren't available anywhere else that's
documented: OpenTelemetry has no plan-limit metric.

Claude Code's OpenTelemetry export (needs telemetry on) has the metrics
`claude_code.token.usage` (`input`, `output`, `cacheRead`,
`cacheCreation`), `claude_code.cost.usage`, `claude_code.session.count`,
`claude_code.lines_of_code.count`, `claude_code.commit.count`, and
`claude_code.active_time.total`, plus the events
`claude_code.api_request` and `claude_code.subagent_completed`.

## Related

- [Harness hooks](2026-11-23-harness-hooks.md)
- [Event log, as agent-fleet does it](2026-11-23-event-log-reference.md)
- [mfleet overview](2026-11-23-mfleet-overview.md)
