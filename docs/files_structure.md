# Files and folders

These are the files and folders mfleet reads or creates. Update this page in the same PR as any change to them.

The paths below assume these values, which are also the defaults when the variables are unset:

```sh
XDG_CONFIG_HOME=~/.config
XDG_STATE_HOME=~/.local/state
XDG_CACHE_HOME=~/.cache
```

`MFLEET_CONFIG_DIR`, `MFLEET_STATE_DIR` and `MFLEET_CACHE_DIR` each replace a whole `mfleet` folder and win over the `XDG_*` variables.

`[you]` marks what you create and mfleet only reads. `[mfleet]` marks what mfleet creates when it first needs it. Every file is optional until you use the feature it belongs to.

```text
~
├── .config
│   ├── mfleet                            [you]     can be synced between hosts
│   │   ├── config.yml                    [you]     address and token reference of the gateway this host uses
│   │   ├── secrets.sops.yml              [you]     secrets, encrypted with sops
│   │   ├── clients.yml                   [you]     gateway host only: who may use the gateway
│   │   └── connectors                    [you]
│   │       └── <connector>.yml           [you]     one file per connector
│   └── sops
│       └── age
│           └── keys.txt                  [you]     age private key; read by sops, never by mfleet
├── .local
│   └── state
│       └── mfleet                        [mfleet]  belongs to this host, do not sync
│           ├── tokens.sops.yml           [mfleet]  OAuth logins, encrypted with sops
│           ├── tokens.sops.yml.lock      [mfleet]  empty, makes token updates take turns
│           ├── access-tokens.yml         [mfleet]  connector access grants, with token digests only
│           ├── access-tokens.yml.lock    [mfleet]  empty, makes grant updates take turns
│           ├── logs                      [mfleet]
│           │   ├── <connector>.log       [mfleet]  stderr of a stdio connector
│           │   ├── <connector>.log.1     [mfleet]  previous log, kept when the log reaches about 1 MiB
│           │   └── <connector>.log.lock  [mfleet]  empty, makes log writes take turns
│           └── builtin                   [mfleet]
│               └── <connector>           [mfleet]  state of a built-in connector; none keeps any yet
└── .cache
    └── mfleet                            [mfleet]  safe to delete
        └── connector-tools-v1            [mfleet]
            └── <connector>.json          [mfleet]  tool list, fresh for a day; none for built-in connectors
```

`<connector>` is the connector's name on this host, which is its file name without `.yml`. Under `builtin` it is the name of the built-in connector.

## Notes

- **Gateway:** a gateway host uses the same folders. A connector that runs on the gateway keeps its secrets, logins, grants and logs there. The client host has only its connector file, `config.yml`, the gateway token in `secrets.sops.yml`, and the cached tool list. The gateway writes its own log to stderr, not to a file.
- **Container:** the [Docker image](deployment.md) sets the three `MFLEET_*_DIR` variables to `/etc/mfleet`, `/var/lib/mfleet` and `/var/cache/mfleet`. The files inside are the same.
- **Temporary files:** mfleet replaces the token, grant and cache files by writing a temporary file named `.tmp` plus random characters in the same folder and renaming it. One can be left behind if mfleet is killed while writing, and is safe to delete when no mfleet process is running.
- **age key:** sops decides where to look for it. The path above is its Linux default. On macOS the default is `~/Library/Application Support/sops/age/keys.txt` unless `XDG_CONFIG_HOME` is set. `SOPS_AGE_KEY_FILE` names another file, and sops can also use other kinds of keys. OAuth logins need `secrets.sops.yml` to be encrypted with at least one age key.
- **Programs:** mfleet runs `sops` from `PATH`, the `command` of each stdio connector, and for an OAuth login `$BROWSER`, or `xdg-open` (`open` on macOS) if that is unset. A stdio connector can read and write files of its own, which are not listed here.

See [cli.md](cli.md) for what goes into each file.
