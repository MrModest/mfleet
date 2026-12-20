# One shared set of tasks and agent statuses across machines

Captured: 2026-12-20

## Context

The user runs agents on more than one machine: some on a Mac, others on a
remote machine (ai-sandbox).

## Friction

If each machine keeps its own SQLite database of tasks, the machines end
up with different task lists. A task created on the Mac doesn't exist on
ai-sandbox. When one agent runs on the Mac and another on the remote
machine, they see different tasks only because each host stores its own.

## Desired outcome

All agents see the same tasks and the same agent statuses, whichever
machine they run on and wherever a task was created.

## Ideas

A central server that holds all the metadata, such as task lists and
agent statuses, so there is nothing to sync between machines.
(agent-fleet does something similar: an append-only event log in SQLite
on a central hub, see the
[event log note](2026-11-23-event-log-reference.md).)

## Open questions

- What else counts as "metadata" beyond tasks and agent statuses?
- How this relates to the
  [long-running server on each machine](2026-11-23-mfleet-overview.md#a-long-running-server-on-each-machine).

## Related

- [Tasks shared between agents and humans](2026-11-23-tasks.md)
- [Event log, as agent-fleet does it](2026-11-23-event-log-reference.md),
  including its behaviour when the hub is unreachable
- [Harness hooks](2026-11-23-harness-hooks.md), which tracks agent status
