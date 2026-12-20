# Shared config variables for connector files

Captured: 2026-12-20

## Context

While adding secret references to connector files (`${secret:github.token}`), the user described a related need for values that are not secret but repeat across many connectors.

## Friction

The user has about ten homelab connectors that all live under one domain, with URLs shaped like `https://<connector-name>.<my-domain>`. Each connector file has to spell out the domain, so changing it, or sharing the files with a different domain, means editing every file.

## Desired outcome

A value such as the homelab domain is defined once and referenced from each connector file.

## Ideas

- Semi-global config variables, defined somewhere in the config and referenced from connector files, for example `url: https://foo.${var:my-domain}`.
- Environment variables might become another source, for example `${env:...}`.

## Constraints and preferences

- A reference must show where its value comes from: secrets, config variables, or the environment. A reader should never have to guess whether a value is secret.

## Open questions

- Where variables are defined: `config.yml`, `host.yml`, a profile, or a separate file.
- Whether profiles or hosts can override a variable.

## Related

- [Connectors, credentials, and secrets](2026-11-23-connectors-credentials-and-secrets.md)
- [mfleet overview](2026-11-23-mfleet-overview.md), for the config layout, profiles, and the host file
- The reference syntax in [the CLI reference](../cli.md#references), which reserves the namespace form for this
