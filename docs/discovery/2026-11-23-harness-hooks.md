# Harness hooks: agent status, safety, and context savings

Captured: 2026-11-23

## Context

`mfleet` can only rely on the harness it runs in (see the
[overview](2026-11-23-mfleet-overview.md)). Harness hooks are how it
would see what agents do. Three uses came up: tracking agent status,
keeping agents safe and on-role, and cutting how many tokens tool output
puts into the context.

## Friction

agent-fleet gets agent status from herdr, which `mfleet` must not depend
on. Registration there is push-based through herdr, not through harness
hooks. The host process subscribes to herdr's socket events and turns
them into presence events in the log (from the user's paste, citing
agent-fleet's `PROTOCOL.md` and `host.rs`):

| herdr event | agent-fleet event |
|---|---|
| `pane.agent_detected` | `agent.up` |
| `pane.closed`, `pane.exited`, `workspace.closed` | `agent.down` |
| `pane.agent_status_changed` (per agent) | `agent.state` |

On startup the host calls herdr's `agent.list` to emit `agent.up` for
everything already running, and marks `agent.down` anything the hub
thought was up but herdr no longer has. Each state change is published to
the hub (or the local queue), so the state stays current without any
cooperation from the agent program.

This only works inside herdr. `mfleet` should work in herdr, T3 Code, the
Claude or Codex desktop apps, or a plain terminal.

## Desired outcome

- `mfleet` knows agent status (started, stopped, failed, and so on) using
  only the harness: Claude Code, Codex, or Pi.
- Less tool-call output (mainly Bash) in the agent's context.

## Hooks the user needs

1. **Re-inject the orchestrator skill.** On session start and after
   compaction, re-inject the orchestrator skill into orchestration
   sessions.
2. **Session status.** Update the session status when an agent's turn
   ends, so `mfleet` knows whether an agent is waiting, idle, working, or
   done, similar to what herdr or `herdr-code` does.
3. **Stats.** Collect metrics:
   - token usage per host, project, and session;
   - skill and connector usage;
   - raw metrics that might give insights later, for uses not known yet.
     For example, collect the same metrics that
     [CLIProxyAPI](https://github.com/router-for-me/CLIProxyAPI) collects.

   Harnesses delete old session transcripts
   (`project/<name>/<session-id>.jsonl`) under their retention policy. The
   stats stay in `mfleet`'s own database after that. The idea is SQLite,
   e.g. `stats.db` in the global config folder (see the
   [overview](2026-11-23-mfleet-overview.md) for how that folder is named).
   Which events to collect, and what each harness supports, is in
   [Metrics as raw events from harness hooks](2026-12-07-metrics-events.md).

### What CLIProxyAPI collects

From DeepWiki, for reference. CLIProxyAPI is a proxy in front of model
APIs. Its README says built-in usage statistics were removed in v6.10.0.
Its in-memory aggregates are off by default. Each request's usage record
still goes to plugins, with these fields:

- IDs: request, trace, selection, session, and parent session;
- routing: provider, base URL, executor type, model, alias, response
  model;
- auth: API key, native-key flag, access provider, auth ID, index, and
  type;
- request: source, reasoning effort, service tier, generate and stream
  flags;
- timing: requested-at timestamp, latency, time to first token;
- result: failed flag, failure HTTP status and body, response headers;
- tokens: input, output, reasoning, cached, cache read, cache creation,
  total; optionally cache-creation counts by TTL, input by kind (text,
  image, audio, video, file), cached input by kind (text, image, audio),
  and output by kind (text, image, audio).

Its management API (`GET /v0/management/api-key-usage`) only reports
success and failure counts and recent request buckets per provider and
API key. Durable history comes from external tools such as CPA Usage
Keeper, which syncs to SQLite.

### What cpamp collects

The user views CLIProxyAPI's token statistics with
[cpamp](https://github.com/cpamp-hq/cpamp) ("CPA Manager Plus"). DeepWiki
has no index for it, so a sub-agent read the code. Reference only.

cpamp collects and stores stats itself (in its "Full Mode"; a
"Lightweight Panel" mode has no service and no database). It is a Go
server plus a React and TypeScript web UI with ECharts.

How it gets data: it drains CLIProxyAPI's usage queue, using the Redis
protocol (subscribe or pop) on CLIProxyAPI's port, or HTTP polling of
`GET /v0/management/usage-queue?count=N`, authenticated with the CPA
management key. It also reads CLIProxyAPI's config, API keys, and auth
files, and probes provider quotas for Codex and xAI. No log parsing, no
plugin.

Storage: local SQLite (`usage.sqlite`, WAL mode). The raw table
`usage_events` has one row per request, including the raw JSON. Workers
build hourly and daily rollups from it. Request history can be exported
and imported as JSONL, and old events can be archived.

Fields per request:

- IDs: request ID, event hash, timestamp, session ID, parent session ID;
- routing: provider, executor type, model (requested, resolved,
  response), endpoint, method, path;
- auth: auth type and index, source, API key hash, and account,
  credential, and project details;
- client: IP and user agent (for monitoring only);
- request: stream and generate flags, reasoning effort, service tier,
  cache input mode;
- tokens: input, output, reasoning, cached, cache read, cache creation,
  total, plus normalized uncached and total input;
- timing: latency, time to first token;
- result: failed flag, failure status code, summary, and body;
- from response headers: quota recovery time, quota used percent, plan
  type, error kind and code, trace ID.

Aggregates: hourly and daily, by model, billing model, service tier, and
failure. Each holds call counts, success and failure counts, the token
types above, a split for long-context calls (over 272k input tokens),
latency sums, and zero-token calls. Views cover account, credential, API
key (with aliases), project, channel, and time range.

Cost is estimated from model prices synced from models.dev, with LiteLLM
and OpenRouter as fallbacks and local overrides. Prices cover service
tiers and long-context tiers.

It also shows Codex and xAI quota windows, resets, and forecasts,
credential health checks, quota cooldowns, and a queue of suggested
account actions.

## Ideas

- Maybe a `mfleet hooks` subcommand, registered in each harness's settings
  for session start, stop, failure, and similar events.
- Measure the compression percentage by comparing the raw output of an MCP
  tool call or Bash command with the compressed output actually sent to
  the agent. (Atlas instead estimates savings against a "what the agent
  would have read without Atlas" baseline.)

## Constraints and preferences

- Failure behaviour is configurable per hook. Most hooks can fail without
  stopping the agent. Some of the user's hooks may be deal-breakers: if
  those fail, the agent should hard stop. (agent-fleet always fails open:
  its hook exits successfully on any error and gives up after one second.)
- Safe killing of processes can be part of the hooks flow. In agent-fleet,
  a Bash hook refuses raw `kill`, `pkill`, and `killall` from agents. Its
  own kill command never kills harness processes or the caller's parent
  processes, re-checks that a process is really hung, then sends TERM
  followed by KILL.
- After auto-compaction, the hooks flow re-injects important behavioural
  skills or prompts, such as "you are an orchestrator session, ..." or
  "you are a UI tester, ...". The compaction summary already keeps track
  of the work itself, so Atlas's checkpoint and resume-card approach isn't
  needed.
- For tools like rtk, the user doesn't want to maintain their own version.
  `mfleet` uses the same rtk under the hood.
- An explicit env var switches off context interception, e.g.
  `MFLEET_CONTEXT_HOOK=0`, so tool output goes through as is. This is for
  when context processing is half-broken but the rest of the CLI should
  still work. Inspired by Atlas's `ATLAS_RAW=1`, with a more explicit name.

## What each harness gives a hook

From Context7 docs, for reference:

| | Claude Code | Codex | Pi |
|---|---|---|---|
| Mechanism | shell command, JSON on stdin | shell command, JSON on stdin (`hooks.json`) | TypeScript extension, `pi.on("<event>", handler)` |
| Common fields | `session_id`, `transcript_path`, `cwd`, `permission_mode`, `prompt_id`; `agent_id` and `agent_type` inside subagents | `session_id`, `turn_id`, `transcript_path`, `cwd`, `model`, `permission_mode`, `agent_id`, `agent_type` | `ctx.sessionManager` (session state up to the current message) |
| Tool events | `tool_name`, `tool_input`, `tool_use_id`, plus the tool's response after it runs | `tool_name`, `tool_input`, `tool_use_id` | `tool_call`: `toolName`, `toolCallId`, mutable `input`; `tool_result`: the result, patchable |
| Other | `UserPromptSubmit` has `prompt` and `source` (`user`, `sdk`, `system`, ...) | `SessionStart` has `source` (`startup`, `resume`, `clear`, `compact`, `fork`); `Stop` has `last_assistant_message` | |
| Block or stop | exit 2 blocks the tool call and shows stderr to the agent; exit 1 is a non-blocking error shown only to the user; JSON output can also stop the session | similar JSON output | return `{ block: true, reason, terminate }`; `terminate` stops the agent |
| Change output | `PostToolUse` can return `updatedToolOutput` and `additionalContext` | `PreToolUse.updatedInput` (depends on the version) | `tool_result` handlers can replace the content |

Pi has no shell-command hooks, so hooking into Pi means a small Pi
extension.

## How others save context

Reference only, not a decision. Researched through DeepWiki.

### rtk ([rtk-ai/rtk](https://github.com/rtk-ai/rtk))

Rewrites commands **before** they run (`PreToolUse`), so the output is
compact at the source.

- A Rust CLI proxy: `git status` becomes `rtk git status`. It filters
  noise, groups similar results, shortens diffs, collapses passing tests
  to a count, and dedupes repeated lines.
- Integrations: `rtk init -g` (Claude Code hook), `rtk init --codex`
  (Codex `PreToolUse.updatedInput`), and plugins or prompt rules for other
  harnesses.
- Interface for another tool: `rtk rewrite "<cmd>"`. The caller reads
  stdout and the exit code together:

  | Exit | Meaning |
  |---|---|
  | `0` | Rewritten command printed; allowed by explicit allow rules |
  | `1` | No rewrite; run the original command |
  | `2` | Deny matched; no output means defer to the harness, a message means block |
  | `3` | Rewritten command printed, but needs the harness's approval |

  Exit `3` is still a successful rewrite. There are also native hook
  processors (`rtk hook claude`, `rtk hook codex`, ...) that read hook
  JSON on stdin.
- Reported savings cover Bash output only, estimated as bytes / 4.

### context-mode ([mksglu/context-mode](https://github.com/mksglu/context-mode))

An MCP server plus hooks. It keeps raw output out of the context and lets
the agent search it.

- `ctx_execute` and `ctx_execute_file` run code in a subprocess. Only
  printed output enters the context.
- Large output is indexed into a local SQLite FTS5 store, and the agent
  pulls relevant snippets with `ctx_search`. `ctx_fetch_and_index` does
  the same for web content.
- Claude Code hooks: `PreToolUse` (Bash, WebFetch, Read, Grep),
  `PostToolUse`, `UserPromptSubmit`, `PreCompact`, `SessionStart`, `Stop`.
  Routing blocks `curl`, `wget`, and WebFetch, and steers large-output
  commands to the sandbox tools.
- Session state is captured, snapshotted before compaction, and restored
  at session start.
- Codex: hooks via `context-mode hook codex <event>`. `PreCompact` and
  `updatedInput` support depend on the Codex version.

### Atlas ([bloodfeast/atlas](https://github.com/bloodfeast/atlas))

Replaces large output **after** the tool runs (`PostToolUse`). Only
Claude Code is documented.

- Output digests: large Bash, PowerShell, Read, Grep, and Glob output is
  stored in full in SQLite. The agent gets a digest in the original
  tool's output shape plus a handle (`h:ID`). Digests are specific to the
  kind of output: test totals and failures, compiler diagnostics, grep
  hits grouped by file, file outlines. Details come back via
  `recall key=h:ID` with selectors (`item`, `failures`, `lines`, `grep`),
  capped at 8 KB per slice. Small output passes through, errors fail
  open, and `ATLAS_RAW=1` bypasses it.
- A light `PreToolUse`: it doesn't wrap commands, because that would
  change what the harness asks permission for. It only appends a
  read-only exit-code tail so failing commands still reach `PostToolUse`.
- Repeated identical reads return "unchanged since your call #N" or only
  the changed lines. `fresh: true` forces the full answer.
- Memory recall on prompt submit and subagent start, gated by relevance
  and a budget (600 tokens by default). The same record is never injected
  twice per session.
- 14 tools listed instead of 47. Four core tools are always loaded, the
  rest on demand.
- Compaction: `PreCompact` writes a checkpoint (active work, files,
  recent tool results, pending work). After compaction, `SessionStart`
  injects it and checks the summary against it. "Misses" count the agent
  looking up the same unchanged target again after compaction.
- Measurement: `--token-report` estimates savings against a "without
  Atlas" baseline, with a `Net` view that subtracts Atlas's own context
  cost. `--hook-report` and `--tune-floor` check whether injected memories
  were used and suggest a relevance threshold.

### agent-fleet

Does nothing for context savings. Its `hook bash` is only a safety guard
(it refuses raw `kill`, `pkill`, and `killall`), and its hooks fail open
with a one-second cap.

### rtk and Atlas together

rtk and Atlas act at different points and could be combined. rtk
rewrites before the command runs, which needs the harness to support
rewriting tool input. Atlas digests whatever is still large afterwards,
which needs the harness to support replacing tool output.

## Related

- [mfleet overview](2026-11-23-mfleet-overview.md), with the per-machine
  server idea that hooks could call
- [Agents, sessions, and roles](2026-11-23-agents-sessions-and-roles.md)
- [Event log, as agent-fleet does it](2026-11-23-event-log-reference.md)
- [Code index](2026-11-23-code-index.md)
