# mfleet CLI

This is the reference for mfleet's command shape. Update it in the same PR as any change to commands, flags, or exit codes.

## Conventions

- Each top-level command is a singular noun for one area (`connector`, `skill`, `agent`, `config`). The one exception is `mcp`, which is a mode, not an area.
- Under a noun come fixed verbs, then arguments: `mfleet <noun> <verb> <args>`. User-defined names, such as connector or tool names, only ever appear as arguments, never as subcommands, so nothing needs to be reserved.
- Shortcuts such as a top-level `mfleet call` may be added later as aliases. The long form stays canonical.

## Command tree

Entries marked "later" aren't implemented yet.

```
mfleet
├── connector
│   ├── list                              configured connectors
│   ├── show <name>                       config, where it came from, reachability, tools
│   ├── call <name> <tool>
│   │   ├── --help                        description + input schema
│   │   ├── '<json>'                      inline payload
│   │   ├── -                             payload from stdin
│   │   └── --json                        raw MCP result
│   ├── add <name> …                      (later)
│   └── remove <name>                     (later)
├── skill …                               (later)
├── agent …                               (later)
├── config …                              (later)
└── mcp                                   run mfleet as a stdio MCP server (later)
```

## Connector files

A connector is a YAML file at `<config dir>/connectors/<name>.yml`. The config dir is `$MFLEET_CONFIG_DIR`, else `$XDG_CONFIG_HOME/mfleet`, else `~/.config/mfleet`.

```yaml
# connectors/github.yml
type: mcp
url: https://api.githubcopilot.com/mcp/
headers:
  Authorization: "Bearer ${secret:github.token}"
```

| Field | Required | Meaning |
|---|---|---|
| `type` | yes | Only `mcp`, an MCP server over streamable HTTP. |
| `url` | yes | HTTP or HTTPS URL of the server. It must not contain a username or password. |
| `headers` | no | HTTP headers sent with every request, as a map of name to value. Names ignore case, so each name may appear only once. mfleet sets `Accept`, `Content-Type`, `Last-Event-ID`, `Mcp-Protocol-Version`, and `Mcp-Session-Id` itself, so configuring one of them is a config error. |

`connector show` prints `url` and `headers` as written, with references unresolved.

### References

`url` and every value under `headers` may contain references of the form `${<namespace>:<key>}`. The namespace says where the value comes from. Only `secret` exists so far:

| Reference | Value |
|---|---|
| `${secret:github.token}` | The string at the dotted key path `github.token` in `<config dir>/secrets.sops.yml` |

An unknown namespace, such as `${var:domain}`, makes the connector file invalid. Header names and `type` never contain references.

To write a literal `$`, double it: `$${` produces `${`. A `$` that is not followed by `$` or `{` stays as it is.

A secret inserted into `url` is percent-encoded: every character except letters, digits, and `-._~` becomes `%XX`. A token can therefore go into a path segment or a query value, as in `https://ha.example.com/mcp?token=${secret:ha.token}`, without its `/`, `?`, `&`, `#`, or `+` changing the URL's structure. It also means a secret cannot hold a whole URL. Header values are inserted as they are.

Two more rules keep a secret from changing which server or path the URL names, and breaking either is a config error:

- The scheme and `://` must be written in the file before the first reference, as in `https://${secret:ha.host}/mcp`.
- A secret must not make a path segment `.` or `..`, which URL parsing would remove along with, for `..`, the segment before it. Dot segments written in the file are allowed.

### Secrets file

`<config dir>/secrets.sops.yml` is an ordinary YAML file encrypted with [sops](https://github.com/getsops/sops). Create and edit it with `sops`, using whatever keys sops is set up for, such as age:

```yaml
# sops secrets.sops.yml
github:
  token: ghp_...
```

mfleet runs `sops --decrypt` only when a command loads a connector that references a secret. A command keeps one decrypted copy, so it runs sops at most once. `connector list` never decrypts. Decrypted values stay in memory: mfleet does not write them to disk or print them. Anything it prints from the server or a library, such as tool results, tool descriptions, and error messages, has every resolved secret value, raw or URL-encoded, replaced with `[redacted]`, so an agent reading the output never sees one. A referenced key must hold a string. Keys that contain a dot cannot be referenced.

## Output

Commands print human-readable output by default. `--json` prints machine-readable output where a command supports it.

## Exit codes

| Code | Meaning |
|---|---|
| 0 | Success |
| 1 | The tool or operation ran and reported an error (for example an MCP result with `isError: true`) |
| 2 | Usage error: bad arguments or an invalid payload |
| 3 | Config error: unknown connector, an invalid connector file (including a reserved header or a URL that a secret would change), or a secret that cannot be read. The last covers a missing secrets file, `sops` missing from `PATH`, a failed decryption (sops's error follows), and a missing or non-string key, for example `error: secret "github.token" not found in <path>` |
| 4 | Connector unreachable, or an MCP protocol failure. When the server answers HTTP 401 or 403, the message says the token may be wrong or expired |
