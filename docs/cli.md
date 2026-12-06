# The `loop` command

`loop --help` and `loop <command> --help` list every flag. `loop man` prints
the man page. `loop man --dir DIR` writes one page per command.

## Connecting

- The socket is the first of these that is set: `--socket`, `$LOOP_SOCKET`, the profile's `socket`, the server config's `[unix] path`, `$RUNTIME_DIRECTORY/loop.sock`, `$XDG_RUNTIME_DIR/loop/loop.sock`, `<data_dir>/loop.sock`.
- The token comes from `--token-file` or `$LOOP_TOKEN`, never from a flag, which would show in `ps` and shell history.
- `--timeout` (default `30s`) limits a whole command. `watch` is not limited.

## Profiles

`~/.config/loop/cli.toml` (or `$XDG_CONFIG_HOME/loop/cli.toml`):

```toml
[profiles.default]        # used unless --profile / LOOP_PROFILE names another
output = "json"

[profiles.prod]
socket = "/srv/loop/loop.sock"
token_file = "~/.config/loop/prod.token"
tz = "UTC"
time_format = "ns"
timeout = "5s"
```

Flags given on the command line override the profile, and the profile overrides the defaults. Naming a profile that does not exist is an error (exit 2).

## Output

- `-o text` (the default) is for people.
- `-o json` prints one JSON document.
- `-o jsonl` prints one JSON object per line.

Times are printed with `--time-format`, in `--tz`. Numeric formats (`ns`, `ms`, `s`, ...) appear as JSON numbers. The CLI never prints colour, so `NO_COLOR` is always respected.

## Completion

```sh
source <(loop completions bash)     # or zsh; fish: loop completions fish | source
```

- Key arguments (`get`, `set`, `watch`, ...) complete from the running server's keys.
- The completer uses the default socket and profile, and waits at most 1 s.

## Tokens

`loop token create --name ci --scopes read,write:jobs/` prints:

- a new token: `loop_` + 30 random base62 characters + a 6-character crc32c checksum
- the `[[auth.tokens]]` lines to add to `loop.toml`

Only the sha256 is stored. The token is printed once; keep it safe. Scopes are `read`, `write` and `admin`, each optionally limited to a key prefix (`read:jobs/`). Tokens are checked by the HTTP API (P9).

## Admin

| Command | Server | What it does |
|---|---|---|
| `admin verify` | stopped | Checks snapshot and WAL checksums |
| `admin reshard --shards N` | stopped | Changes the shard count |
| `admin restore DIR [--data-dir X] [--engine E]` | stopped | Restores a backup into a new data directory, with either engine |
| `admin backup DIR` | running | Backs up a consistent cut of every shard into a new directory (written by the server) |
| `admin flush` | running | Waits until every write so far is durable |
| `admin snapshot` | running | Snapshots every shard now, then removes WAL segments that are no longer needed |
| `admin stats` | running | Key, entry and pending counts |
| `admin info` | running | Server version, protocol limits and counts |

For the in-memory engine, `admin snapshot` also does the job of `compact`.
`backup`, `restore`, `export`, `import` and `migrate` come in P13.

## Exit codes

| Code | Meaning |
|---|---|
| 0 | ok |
| 1 | internal error |
| 2 | invalid input |
| 3 | not found (also `exists` when the key is missing) |
| 4 | conflict (`cas`) |
| 5 | not allowed (peer, token, scope) |
| 6 | unavailable or overloaded (including no server) |
| 7 | timeout |

The error codes behind these are listed in docs/protocol.md.
