# mfleet overview: one CLI for agent configs, skills, connectors, and fleets

Captured: 2026-11-23

## Context

`mfleet` is a CLI the user wants to build. Nothing has been decided or
built yet. The user is collecting wishes, frustrations with other tools,
and ideas from other projects before deciding what `mfleet` should be.

This note is the entry point. Each area has its own note, linked below.

## Desired outcome

A CLI tool, `mfleet`, that:

- handles the user's configs, skills, and connectors;
- manages and orchestrates fleets of agents.

In the end it should work, and be easy to maintain and improve.

## Constraints and preferences

- `mfleet` must not depend on any terminal multiplexer, such as herdr.
  Agents should be able to use it the same way inside herdr, T3 Code, the
  Claude or Codex desktop apps, or a plain Ghostty terminal session.
- The only environment `mfleet` relies on is the harness it runs in: the
  Claude Code, Codex, and Pi CLIs.
- Ideas borrowed from other projects are references, not decisions.

## Areas

| Area | Subcommands mentioned so far | Note |
|---|---|---|
| Agents, sessions, roles | `mfleet agents spawn`, `mfleet agents wait <agent-id>`, `mfleet agents ask <agent-id>` | [Agents, sessions, and roles](2026-11-23-agents-sessions-and-roles.md) |
| Tasks | `mfleet tasks` | [Tasks shared between agents and humans](2026-11-23-tasks.md) |
| Harness hooks: status, safety, context savings | `mfleet hooks` (maybe) | [Harness hooks](2026-11-23-harness-hooks.md) |
| Connectors, credentials, secrets, new hosts | `mfleet connectors` | [Connectors, credentials, and secrets](2026-11-23-connectors-credentials-and-secrets.md) |
| Skills | `mfleet skills` | [Skills](2026-11-23-skills.md) |
| Code index | `mfleet index` | [Code index](2026-11-23-code-index.md) |
| Event log (reference) | | [Event log, as agent-fleet does it](2026-11-23-event-log-reference.md) |
| Metrics events, status line | `mfleet statusline claude` | [Metrics as raw events from harness hooks](2026-12-07-metrics-events.md) |
| Doctor | `mfleet doctor` | this note |

All subcommand names are ideas.

## Config

Rough sketch of the global config layout:

```
$XDG_CONFIG_HOME/mfleet/       # the synced repo
├── config.yml
├── host.yml                   # untracked (git-ignored)
├── connectors/
│   ├── atlassian.yml
│   ├── slack.yml
│   └── github.yml
├── agents/
│   ├── android-ui-tester.md
│   ├── pr-creator.md
│   └── web-ui-tester.md
├── skills/
│   ├── mattpocock/
│   │   └── wayfinder/
│   │       └── SKILL.md
│   └── delivery-hero/
├── secrets.sops.yml
├── secrets.work.sops.yml
└── secrets.personal.sops.yml
```

Agent files are Markdown with frontmatter (see
[Agents, sessions, and roles](2026-11-23-agents-sessions-and-roles.md)).

What the user wants from config:

- One big registry of all their connectors and tools, skills, hooks, and
  agents, kept as one repo they can sync between machines.
- A way to say which of those agents, skills, and hooks apply to a
  particular host.

### Profiles and the host file

The global `config.yml` is synced. It lists what is available everywhere
and defines profiles. A profile lists skills, connectors, hooks, and
agents.

`host.yml` sits next to it in `$XDG_CONFIG_HOME/mfleet/`, is git-ignored,
and holds only host-specific info: the host alias and the list of active
profiles.

When a host has several active profiles, they are merged. This lets the
user keep a `base` profile with what works on several hosts and stack
more specific profiles on top, for example:

- `[base, base-personal, macbook-personal]`
- `[base, base-work, sandbox-vm-work]`

A list of active profiles covers sharing between profiles, so profiles
don't need to extend each other.

```yaml
# config.yml (synced)
version: 1

skills:
  - humanise                 # available on all hosts and in all profiles
  - orchestrator-meta-skill  # common behavioural patterns; each project or
                             # profile may want its own tailored orchestrator
                             # skill that reuses them

profiles:
  - name: homelab
    skills:
      - homelab/infra
      - superpower/brainstorming
      - mattpocock/grill-me
    connectors:
      - home-assistant-mcp
      - gh-proxy
      - obsidian-mcp
    hooks:
      - ...
    agents:
      - orchestrator
      - deployer
  - name: work
    connectors:
      - atlassian
    skills:
      - company-name/aws-k8s-infra
  - name: finance
    connectors:
      - ynab-mcp
```

```yaml
# host.yml (untracked)
version: 1

host:
  alias: work-laptop

active-profiles: [base, base-work, sandbox-vm-work]
```

Skill names use the `mattpocock` spelling everywhere.

### Project config

```
<project-root>/.mfleet/        # committed with the repo
├── config.yml
├── connectors/
│   └── *.yml
└── secrets.sops.yml
```

`<project-root>/.mfleet/` is committed with the repo, like the
project-scoped `.claude`, `.pi`, `.codex`, and `.agents` folders. Its
`config.yml` declares skills, connectors, or hooks local to the project.

A project can define its own connectors in
`<project-root>/.mfleet/connectors/*.yml`, with their secrets in
`<project-root>/.mfleet/secrets.sops.yml`, and its own skills, for things
not needed globally. Example: the project offers an MCP server. To test
its tools during development, the user defines a custom connector that
points to `localhost:<dev port>/mcp`.

The `mfleet` CLI knows which folder it runs in and takes that project's
config into account.

A project doesn't define or pick a profile. Needing a profile per project
would mean more profiles to manage. The CLI merges the project config with
the host's active profiles, the same way as if it were one more profile.

### Excluding items (maybe later)

The user might later add an `exclude` property that mirrors the profile
fields. Profiles are applied in the order listed in `active-profiles`, and
order matters:

```yaml
# config.yml
profiles:
  - name: base-work
    skills:
      - work/aws-infra
  - name: work-private-tools
    exclude:
      skills:
        - work/aws-infra
    skills:
      - work/golang-codestyle

# host.yml
active-profiles: [base-work, work-private-tools]
```

- `base-work` adds `work/aws-infra`.
- Merging `work-private-tools` alone wouldn't remove it, but its explicit
  `exclude` does.
- With `[base-work, work-private-tools, base-work]`, the skill comes back:
  the second `base-work` overrides the earlier `exclude`.

### Secrets per profile

`secrets.sops.yml` holds secrets for every profile.
`secrets.<profile-name>.sops.yml` holds secrets for one profile, and they
merge. For example:

- Secrets for the `atlassian` connector live only in
  `secrets.work.sops.yml`, because the user doesn't use Jira in personal
  projects.
- `secrets.personal.sops.yml` and `secrets.work.sops.yml` each hold their
  own `grafana` secrets, so each profile connects to its own Grafana. For
  the agent it is the same `mfleet connect grafana ...` in either session.

### What doesn't need to be in `mfleet` config

- Harness preferences, such as default model or effort level. These stay
  in each harness's own config. The user sees nothing about harnesses
  that would need to differ between hosts.
- A default model per role. Agent files cover this: even the
  orchestrator is an agent file, `agents/orchestrator.md`.
- An env var to pick profiles for a session, such as `MFLEET_PROFILES`.
  The user doesn't see a need for it yet.

### General rules

Naming of the global config folder:

- If `XDG_CONFIG_HOME` is unset or points to `$HOME`, the folder is
  `$HOME/.mfleet`, with a dot.
- If it points somewhere like `$HOME/.config`, the folder is
  `$XDG_CONFIG_HOME/mfleet`, without a dot.

The user agrees with what Atlas and agent-fleet both do:

- unknown or misspelled config keys are errors;
- config lives in the standard user config folder (`$XDG_CONFIG_HOME/<tool>` on
  Linux and macOS);
- an env var can point to another config folder.

Profiles replace the earlier idea of a fixed global, machine, and repo
hierarchy. (In agent-fleet, a repo's own config replaces the machine
config entirely instead of merging with it, and a profile names a
harness, its arguments, env vars to remove, and so on.)

## A long-running server on each machine

The user thinks `mfleet` needs a long-running server on each machine that
runs agents. This came from Atlas, whose hooks mostly call a resident
server instead of starting a new process for every hook event, and from
agent-fleet, which runs a host process per machine.

## Self-update

The user thinks self-update "might be useful". Reference only.

How Atlas does it:

- Release builds check for updates at session start, at most once an
  hour, with a 10-second limit. When offline or on error, the installed
  version starts anyway (fails open).
- Trust chain: a manifest signed with Ed25519 is checked against a public
  key built into the binary. Then the downloaded binary's SHA-256 is
  checked against the manifest.
- An update can't replace a newer version with an older one. A version
  can be pinned, and updates and notices can be switched off.
- A running server downloads the new binary but keeps serving the old one
  until it is reconnected.

agent-fleet instead updates from source: each machine pulls the git clone
its binary was built from, rebuilds, and restarts.

## Doctor

The user thinks a doctor command "might be useful". Reference only.

How agent-fleet does it: `agent-fleet doctor` lists things that need
attention, and `--apply` cleans up what it can. Findings include:

- stale agents (idle, done, or blocked for 2+ hours);
- hung agents (working for 30 minutes with low CPU and no change in the
  worktree);
- forgotten worktrees;
- commits left unpushed for over an hour;
- orphan PRs (no live agent on the branch, untouched for 3 days).

It doesn't check credentials, auth expiry, or missing env vars, which is
where the user's own pain is (see
[Connectors, credentials, and secrets](2026-11-23-connectors-credentials-and-secrets.md)).

## Prior art

These projects were researched through DeepWiki only. What they do is
recorded as reference in the notes, not as decisions.

- [agent-fleet](https://github.com/kirmalyshev/agent-fleet): Rust. A
  central hub, a host process per machine, and herdr for identity,
  presence, and message delivery. The user doesn't want the herdr part.
- [Atlas](https://github.com/bloodfeast/atlas): a Rust MCP server with
  hooks, documented for Claude Code only. Output digests, code index,
  memory recall, compaction checkpoints, signed self-update.
- [rtk](https://github.com/rtk-ai/rtk): rewrites shell commands so their
  output is compact.
- [context-mode](https://github.com/mksglu/context-mode): an MCP server
  plus hooks that keeps raw output out of the context and makes it
  searchable.
- [The home repo pattern](https://www.aihero.dev/the-home-repo-pattern):
  one repo holds skills, `AGENTS.md`, and shared docs, and agents start
  from it. The user follows it partly.

## Open questions

- What should the tool look like overall? The user doesn't know yet.
- How merging works when profiles or the project config disagree, for
  example two entries for the same connector.
