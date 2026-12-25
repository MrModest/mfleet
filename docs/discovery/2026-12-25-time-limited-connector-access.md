# Time-limited access to sensitive connectors

Captured: 2026-12-25

## Context

The user has a connector that accesses their Gmail. Now and then they want
an agent to look into their inbox, and maybe even write emails for them.

## Friction

Once a connector is configured, any agent can call it at any time. The
user doesn't want a connector like Gmail to be always available to every
agent.

## Desired outcome

The user can grant access to a sensitive connector for a limited time,
and optionally only to some of its tools. Without that grant, agents can't
call it.

## Ideas

The user first called these "one-time tokens" and then settled on
"time-limited tokens". A token works for any number of calls until it
expires. Once expired it is useless and cannot be re-enabled.

Mark a connector as needing a token in its YAML file:

```yaml
requireToken: true   # default: false
```

Generate a token with a command like:

```
mfleet connector access <connector-name> --expires-in=1440 --tool-matches=".*"
```

- `--expires-in` is the token lifetime in minutes. The default is 1440
  (24 hours).
- `--tool-matches` is a regexp for tool names, for when only some tools
  should be allowed. The default is all of the connector's tools. For
  example, to allow only read-only tools:

  ```
  mfleet connector access gmail --tool-matches="^(get|list|search|read)_"
  ```

- `--read-only` would allow only the tools that carry the MCP
  `readOnlyHint` annotation, without relying on tool naming:

  ```
  mfleet connector access gmail --read-only
  ```

  Combined with `--tool-matches`, both filters apply: the token allows
  only read-only tools whose names also match the regexp.

Every tool call to a connector with `requireToken: true` passes the token,
for example `--access-token=<token>`. The token could be base64-encoded so
it is safe to use in bash.

The check could stay simple. mfleet keeps a separate table of non-expired
tokens with their regexps:

- The token isn't in the table: no access.
- The token is in the table, but the tool name doesn't match its regexp:
  no access.
- The token is in the table, but its expiry time is before now: mfleet
  removes the token, and access is denied.

## Constraints and preferences

- The user sends the token to the agent in the session. That is why the
  token must be time-limited: it ends up in the session's context.
- If possible, `--read-only` should print a warning when the connector
  doesn't provide `readOnlyHint`, since the token would then allow zero
  tools.

## Related

- [Connectors, credentials, and secrets](2026-11-23-connectors-credentials-and-secrets.md)
