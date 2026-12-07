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

## Writes without a time or a key

- `set`, `append` and `cas` take TIME as optional: without it the entry is at now (the CLI's clock). A time that is already past is stored silently (no event) unless `--fire`.
- `loop add [--prefix P] [--at TIME] [--value ...] [--fire] [--key-format F] [--key-tz Z]` writes under a new key made from the entry's time and prints that key. `--key-format`/`--key-tz` default to `[time] key_format`/`key_tz` from the config files this user sees. See [formats.md](formats.md#generated-keys).

```sh
loop add --prefix temp/ --float 21.5      # → temp/2026-12-07T09:51:03.123456789Z
loop add --key-format ms --value up       # → 1796636463123
```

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
| `admin export [--prefix P] [--from T] [--to T]` | running | Writes every key's whole state to stdout as JSON lines |
| `admin import FILE [--format jsonl\|csv] [--batch N]` | running | Loads `export` lines (each replaces its key) or CSV `key,time[,value]` (each a `set`; an empty time is now); `-` reads stdin |
| `admin flush` | running | Waits until every write so far is durable |
| `admin snapshot` | running | Snapshots every shard now, then removes WAL segments that are no longer needed |
| `admin stats` | running | Key, entry and pending counts |
| `admin info` | running | Server version, protocol limits and counts |

For the in-memory engine, `admin snapshot` also does the job of `compact`.

### Export and import

One line per key, times in nanoseconds since the epoch. Values carry their `type`, as in the HTTP API, so the round trip is exact:

```json
{"key":"h","mode":{"history":{"max_entries":null,"max_age_ns":null}},"next_seq":2,"created":1796564246283663530,"updated":1796564246288123362,"entries":[{"time":1767225600000000000,"seq":0,"state":"fired","type":"int","value":1}],"sched":null}
```

- `sched`: `{schedule, tz, until, count, catch_up, anchor, fired, template: {type, value}, next: [time, seq]}`.
- Ids and revisions are not exported: the importing server assigns its own.
- `--from` / `--to` select keys that have an entry in `[from, to)`, and export each such key whole.
- Import replaces each key with its line's state (`Op::Load`). Imported pending entries fire as usual.
- CSV has no quoting: everything after the second comma is the value, as text. A time can be in any input format (docs/formats.md).
- Export reads a key at a time while the server keeps writing, so it is not a consistent cut. Use `admin backup` for that.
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
