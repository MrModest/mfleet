# agent-fleet's December update: an agent's observations

Captured: 2026-12-23

> **Not the user's proposal.** An agent wrote this note after reading
> agent-fleet's recent commits. The user asked to keep it as a record of
> what the agent found. Nothing here is a wish, decision, or requirement
> from the user. The "possible fit" lines are the agent's guesses about how
> each item relates to other discovery notes. Treat them as unreviewed.

## Context

[kirmalyshev/agent-fleet](https://github.com/kirmalyshev/agent-fleet)
landed about 660 commits between 2026-12-01 and 2026-12-23. The agent read
the commit messages, `docs/GUIDE.md`, `docs/mux-t3code.md`, and the
author's screenshots of the web board, which the user shared. It ran
nothing. The PR and issue numbers below are agent-fleet's.

Most of the update is fleet machinery tied to herdr or to the hub, lead,
and coordinator model: merge gates, reviewer routing, standing leads,
context rotation, process reaping, and the board's phone layout. Those
are left out.

## Observations

### Message delivery through harness hooks

A message to a busy Claude Code agent arrives at its next tool call. A
`PostToolUse` hook (`agent-fleet hook unread`) prints it as additional
context. No text is typed into a terminal pane. The author's screenshot
shows the result: `queued: dv-207 busy, delivers at its next tool call
(hook mail) or when idle`.

- Claude Code drops a hook's output when it moves the hook to the
  background, and it cuts long output. Messages were lost while marked
  read. Now a message counts as read only once the session transcript
  shows a `hook_additional_context` entry with its event id. Otherwise it
  is printed again, at most 3 times. With no transcript, it is marked read
  when printed, as before. (#1270, commit 9e93025)
- When the hook is set up in both the user's and the project's settings,
  Claude Code runs both copies at once and every message showed twice. A
  per-agent non-blocking `flock` now stops the second copy. The kernel
  releases a dead holder's lock, so a crash blocks nothing. (commit
  056f76b)
- Codex and Antigravity have no tool-call hook that adds context, so a
  message waits until the agent is idle. Devin CLI gets messages through a
  separate `hook mail`.

Possible fit: the open delivery problem in
[Harness hooks](2026-11-23-harness-hooks.md), without a multiplexer.

### Inbox decision cards (`agent-fleet ask`)

Every question for the human becomes a card on the board. A card has a
title, a short context, a line on what the choice costs, numbered options
with one marked recommended, a free-text note, "Approve as written", and a
2-second Undo. The answer goes back to the asker as a message the asker
must acknowledge. The board also has a "What should the fleet do?" field
for new tasks (#1508).

`ask` refuses a context over 280 characters (links not counted) or with
two links, before it reads or writes anything (#1498).

Possible fit: `mfleet agents ask` in
[Agents, sessions, and roles](2026-11-23-agents-sessions-and-roles.md),
and [Tasks](2026-11-23-tasks.md).

### Lean spawn for Claude Code

A spawned Claude agent starts with project settings only, strict MCP, and
no user plugins, skills, or CLAUDE.md. The fleet's hooks, status line,
bypass-prompt skip, and Bash timeout go in through a `--settings` file
(#1162). A profile names the MCP servers its agents keep, by exact name.
The opening prompt lists the servers the agent was started without
(#1271). `spawn --mcp` adds a server for one agent.

Possible fit: profiles and agent files in the
[overview](2026-11-23-mfleet-overview.md), and reaching servers through
`mfleet connector call` instead of loading them as MCP.

### Sessions started outside the fleet

Harness sessions the fleet did not start appear as their own group in
`ps`, the TUI, and the board: "Running outside the fleet". The fleet sees
them but cannot message, steer, or retire them (#1432). A separate change
treats an adopted agent as if it had been spawned (#1405).

Possible fit: the overview's constraint that mfleet works inside T3 Code,
the desktop apps, and plain terminals, where sessions may not come from
`mfleet agents spawn`.

### A client with several hub URLs

A client takes a list of hub URLs and keeps the first one that answers. A
401 moves on to the next URL, and the client reports when every URL
refuses (#1473).

Possible fit: [Shared state across machines](2026-12-20-shared-state-across-machines.md).

### Hub restart from a saved state

On start, the hub replays only the events logged after its saved state. A
long replay saves its progress along the way (#1476).

Possible fit: [Event log reference](2026-11-23-event-log-reference.md).

### Scratchpad cleanup

A sweep deletes an ended Claude session's scratchpad only when it holds no
unique work. All of these must hold: no live session records it, no
process holds a file in it, and every repository in it is clean with its
commits on a remote ref. Repositories go at once, and files git cannot
judge go after 24 hours. Unproven ownership keeps everything, and a `keep`
at the top of a scratchpad holds it (#1436).

Possible fit: safe cleanup in [Harness hooks](2026-11-23-harness-hooks.md)
and the doctor section of the [overview](2026-11-23-mfleet-overview.md).

### Quota readings

A "full" quota reading taken before its reset time counts as unknown, not
free. One probe spawn may test it after the reset (#1080).

Possible fit: [Metrics events](2026-12-07-metrics-events.md).

### T3 Code as a backend

`docs/mux-t3code.md` studies T3 Code's source as an agent backend, without
running it. It recommends T3 Code's MCP server at `<origin>/mcp`. Calls
include `t3_thread_launch`, which is idempotent through a
`clientRequestId`. Auth uses `mcp-client` bearer sessions, through OAuth
PKCE or `t3 auth session issue`. The study says T3 Code supports reading
threads, sending, interrupting, and archiving. It does not give an agent
pid, a screen, or key presses. agent-fleet also added tmux panes next to
herdr (#1500).

### Self-update from CI binaries

CI publishes an attested binary for every green `main` (#1391). Before,
agent-fleet only updated by rebuilding from a git clone. The
[overview](2026-11-23-mfleet-overview.md) already records Atlas's signed
manifest and agent-fleet's rebuild approach.

## Related

- [mfleet overview](2026-11-23-mfleet-overview.md)
- [Event log, as agent-fleet does it](2026-11-23-event-log-reference.md)
- [Harness hooks](2026-11-23-harness-hooks.md)
