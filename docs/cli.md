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

## Output

Commands print human-readable output by default. `--json` prints machine-readable output where a command supports it.

## Exit codes

| Code | Meaning |
|---|---|
| 0 | Success |
| 1 | The tool or operation ran and reported an error (for example an MCP result with `isError: true`) |
| 2 | Usage error: bad arguments or an invalid payload |
| 3 | Config error: unknown connector, or an invalid connector file |
| 4 | Connector unreachable, or an MCP protocol failure |
