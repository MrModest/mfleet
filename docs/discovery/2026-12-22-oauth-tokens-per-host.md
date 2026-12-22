# OAuth logins have to be repeated on every host

Captured: 2026-12-22

## Context

`mfleet connector login` stores an OAuth connector's tokens in the state
directory of the host that logged in (`~/.local/state/mfleet/tokens.sops.yml`),
not in the config directory, because the config directory may be synced
across hosts. Many authorization servers rotate the refresh token on every
refresh, so two hosts that share one refresh token would invalidate each
other's copy.

## Friction

Each host needs its own login for each OAuth connector, and the login
needs a browser. On a headless host the user opens the URL on another
machine and pastes the redirect address back. Adding a host therefore
still means one manual login per OAuth connector, which is part of the
per-host setup the
[connectors note](2026-11-23-connectors-credentials-and-secrets.md)
wants to avoid.

Each login without a configured `client_id` also registers a new OAuth
client with the authorization server, so a user with several hosts ends
up with one registered client per host and connector.

## Ideas

- Sync tokens across hosts in a way that survives refresh-token rotation,
  for example through one place that does every refresh, such as the
  central server in the [shared state note](2026-12-20-shared-state-across-machines.md).
- Keep the encryption key in 1Password, as the connectors note suggests
  for `secrets.sops.yml`.
- Support Client ID Metadata Documents (CIMD, SEP-991) for `auth: oauth`.
  rmcp can use one instead of dynamic registration, which also avoids a
  new client per host, and some providers offer CIMD without dynamic
  registration. It needs a published HTTPS URL that serves mfleet's client
  metadata, which mfleet does not have. Raised in the review of PR #10.

## Open questions

- Do the servers the user relies on rotate refresh tokens? If not, copying
  the token file to a new host would be enough.

## Related

- [Connectors, credentials, and secrets](2026-11-23-connectors-credentials-and-secrets.md)
- [Shared state across machines](2026-12-20-shared-state-across-machines.md)
