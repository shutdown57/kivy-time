# The `loop` command

Reference for every command and flag. `loop --help` and `loop <command> --help`
print the same flags. `loop man` prints the man page; `loop man --dir DIR`
writes one page per command (`loop.1`, `loop-set.1`, ...).

Times are read as in [formats.md](formats.md), durations as in
[formats.md](formats.md#durations), schedules as in [cron.md](cron.md).

## Commands

| Command | Needs the server | What it does |
|---|---|---|
| [`loop serve`](#serve) | is the server | Runs the server |
| [`loop health`](#reading) | yes | Checks the server is up and prints its version |
| [`loop set`](#set) | yes | Writes a key's entry, optionally repeating |
| [`loop append`](#append) | yes | Adds an entry to a history key |
| [`loop add`](#add) | yes | Writes a value under a new key made from its time |
| [`loop cas`](#cas) | yes | `set` if the key's revision matches |
| [`loop defer`](#defer) | yes | Moves a key's pending entry |
| [`loop del`](#del) | yes | Deletes a key |
| [`loop get`](#reading) | yes | Prints a key's latest entry |
| [`loop exists`](#reading) | yes | Exit 0 if the key exists, 3 if not |
| [`loop history`](#reading) | yes | Lists a history key's entries |
| [`loop at`](#reading), [`loop range`](#reading) | yes | Entries in a time span |
| [`loop next`](#reading) | yes | The next pending entries |
| [`loop keys`](#reading) | yes | Keys with a prefix |
| [`loop watch`](#watch) | yes | Prints events as they fire |
| [`loop subs`](#subs-ack-nack), [`loop ack`](#subs-ack-nack), [`loop nack`](#subs-ack-nack) | yes | Durable subscriptions |
| [`loop admin`](#admin) | depends | Backup, restore, export, import, verify, reshard, stats |
| [`loop config`](#config) | no | Shows and checks the server configuration |
| [`loop time`](#time) | no | Parses and converts times |
| [`loop cron`](#cron) | no | Explains a cron expression |
| [`loop token`](#token) | no | Makes an access token |
| [`loop completions`](#completions) | no | Prints a shell completion script |
| [`loop man`](#loop-man) | no | Prints man pages |

## Global flags

Every command takes these:

| Flag | Default | Meaning |
|---|---|---|
| `--profile NAME` | `$LOOP_PROFILE`, else `default` | Profile from `cli.toml` ([below](#profiles)) |
| `-o`, `--output FMT` | `text` | `text`, `json` (one document) or `jsonl` (one object per line) |
| `--time-format F` | `rfc3339` | How times are printed. Any output format in [formats.md](formats.md#output---time-format) |
| `--tz ZONE` | the system zone | IANA zone for time input and output, and for schedules |
| `--socket PATH` | see [Connecting](#connecting) | Server socket |
| `--token-file PATH` | `$LOOP_TOKEN` | File holding an access token |
| `--timeout D` | `30s` | Gives up on the whole command after this long. `watch` is not limited |

`serve`, `config show` and `admin verify` / `restore` / `reshard` also take:

| Flag | Meaning |
|---|---|
| `-c`, `--config FILE` | Config file, read on top of `/etc/loop/loop.toml` and `~/.config/loop/loop.toml` |
| `--set SECTION.KEY=VALUE` | Overrides one setting. Repeatable. See [config.md](config.md#overrides) |

## Connecting

Each setting comes from the first of these that is set: the flag, then the
environment, then the profile, then the default.

| Setting | Flag | Environment | Profile | Default |
|---|---|---|---|---|
| Socket | `--socket` | `LOOP_SOCKET` | `socket` | The server config's `[unix] path`, else `$RUNTIME_DIRECTORY/loop.sock`, else `$XDG_RUNTIME_DIR/loop/loop.sock`, else `<data_dir>/loop.sock` |
| Token | `--token-file` | `LOOP_TOKEN` | `token_file` | none |
| Output, time format, zone, timeout | `-o`, `--time-format`, `--tz`, `--timeout` | – | `output`, `time_format`, `tz`, `timeout` | `text`, `rfc3339`, system zone, `30s` |

- The default socket path is worked out from the server config this user
  sees: the config files and `LOOP_*` variables, as `loop serve` would.
- An empty `LOOP_SOCKET` or `LOOP_TOKEN` counts as unset.
- There is no `--token` flag: a token on the command line shows in `ps` and in
  shell history.
- **The Unix socket ignores tokens.** The CLI sends one if it has one, but the
  socket allows or refuses a client by its uid (`[unix] peer_uids`,
  `peer_gid`; see [security.md](security.md)). Tokens matter for HTTP and RESP.
- No server at the socket: exit 6 (`connecting to PATH: ...`).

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

- Keys: `socket`, `token_file`, `output`, `tz`, `time_format`, `timeout`.
  Unknown keys are an error.
- `~` at the start of `socket` and `token_file` is the home directory.
- A missing file is the same as an empty one. Naming a profile that is not in
  it is an error (exit 2). A missing `default` profile is not.

## Output

- `-o text` (the default) is for people. Strings print as they are, other
  values as JSON, `-` for none.
- `-o json` prints one JSON document; lists are one array.
- `-o jsonl` prints one JSON object per line.

Times are printed with `--time-format`, in `--tz`. Numeric formats (`ns`,
`ms`, `s`, ...) are JSON numbers. The CLI never prints colour, so `NO_COLOR` is
always respected.

A list that was cut at `--limit` prints `(more results; raise --limit)` on stderr. List commands don't
page further; use the HTTP API or `loop-client` for that.

## Writing

### Values

`set`, `append`, `cas` and `add` take at most one of:

| Flag | Stored as |
|---|---|
| `--value TEXT` | string |
| `--int N` | 64-bit integer |
| `--float X` | 64-bit float (not NaN or infinite) |
| `--bool true\|false` | boolean |
| `--value-json JSON` | JSON (checked) |
| `--bytes TEXT` | bytes; `--bytes @path` reads a file |
| none | no value |

`--value '{"a":1}'` stores a string; use `--value-json` for JSON. Values are at
most `[limits] value_max_bytes` (1 MiB).

### Time and `--fire`

TIME is optional for `set`, `append` and `cas`: without it the entry is at now
(the CLI's clock). An entry whose time is already past is stored silently: it
is not pending and never fires. `--fire` makes it fire at once instead.

### `set`

```text
loop set KEY [TIME] [VALUE] [--fire] [MODE] [SCHEDULE]
```

Replaces the key's entry. On a history key it adds one, like `append`.

Mode flags (without them the key keeps its mode; a new key is single):

| Flag | Meaning |
|---|---|
| `--history` | Keep every entry instead of one |
| `--max-entries N` | Keep at most N entries (implies --history) |
| `--max-age D` | Drop entries older than D, e.g. `7d` (implies --history) |

Schedule flags make the entry repeat. TIME is the first due time, and sets
the phase of `--every`. A TIME already past waits for the first occurrence
after now.

| Flag | Meaning |
|---|---|
| `--every D` | Every D of elapsed time (`10s`, `1h 30m`, `1d`). Same as `--schedule 'every D'` |
| `--schedule S` | Cron (`0 9 * * mon-fri`), `calendar 1 month`, `weekdays mon-fri 09:00`, or `every D` |
| `--count N` | Stop after N fires |
| `--until TIME` | No occurrence after TIME |
| `--catch-up one\|all\|skip` | Occurrences missed while the server was down. Default `one` |

`--every` and `--schedule` can't be used together. A schedule is evaluated in
`--tz` (else the profile's `tz`, else the system zone, else UTC), and the zone
is stored with it. A schedule that never fires within its limits (`0 0 30 2 *`)
is rejected (exit 2).

```sh
loop set invoices/42 +10s --value-json '{"amount": 120}'
loop set backup/nightly +1m --schedule '0 3 * * *'   # 03:00 every day, first check in a minute
loop set report 09:00 --schedule 'weekdays mon-fri 09:00' --tz Europe/Berlin
loop set readings --max-age 7d
```

### `append`

```text
loop append KEY [TIME] [VALUE] [--fire]
```

Adds an entry to a history key; a missing key is created as a history key.
On a single key it fails with `CONFLICT` (exit 4).

### `add`

```text
loop add [--prefix P] [--at TIME] [VALUE] [--fire] [--key-format F] [--key-tz Z]
```

Writes under a new key made from the entry's time and prints that key. It
never overwrites: a taken key gets `-1`, `-2`, ... and after 64 tries the
command fails with `CONFLICT` (exit 4). `--key-format` and `--key-tz` default to
`[time] key_format` / `key_tz` of the server config this user sees. See
[formats.md](formats.md#generated-keys).

```sh
loop add --prefix temp/ --float 21.5      # → temp/2026-12-07T09:51:03.123456789Z
loop add --key-format s --value up        # → 1796637063, then 1796637063-1 in the same second
```

### `cas`

```text
loop cas KEY [TIME] --rev N [VALUE] [--fire]
```

`set` only if the key's `mod_rev` is N (`loop get` prints it). `--rev 0` means
the key must not exist. A mismatch is `CONFLICT` (exit 4).

### `defer`

```text
loop defer KEY TIME
```

Moves the key's pending entry to TIME. No pending entry, or no key: exit 3.

### `del`

```text
loop del KEY
```

Deletes the key with all its entries and its schedule. A missing key: exit 3.

## Reading

| Command | Prints |
|---|---|
| `loop health` | `ok (loop VERSION)`, exit 0 when the server answers |
| `loop get KEY` | The latest entry and `mod_rev`. With `-o json` the whole key: mode, revisions, entry count |
| `loop exists KEY` | `yes` (exit 0) or `no` (exit 3) |
| `loop history KEY [--from T] [--to T] [--limit N] [--reverse]` | Entries of a history key in `[from, to)`, oldest first (`--reverse`: newest first). `--limit` default 100 |
| `loop at TIME [--limit N]` | Entries in the span TIME names: `2026-12-10` is that whole day, `2026-12-10T15:00` that minute |
| `loop range FROM TO [--limit N]` | Entries with FROM ≤ time < TO, ordered by time, then key |
| `loop next [-n N]` | The next N pending entries, soonest first. Default 10 |
| `loop keys [PREFIX] [--limit N]` | Keys starting with PREFIX, in byte order. Default: all, limit 100 |

`--limit` is capped by the server's `[limits] list_max` (10000).

An entry line is `TIME  STATE  VALUE`. The state is `pending` (will fire),
`fired`, or `silent` (written in the past without `--fire`).

## `watch`

```text
loop watch [KEY | 'prefix*'] [--prefix P] [--from CURSOR] [--count N]
```

Prints events as they fire, until interrupted or `--count` events.

- `KEY` watches one key; `'prefix*'` (quote it) and `--prefix P` watch every
  key starting with the prefix. Neither: all keys.
- Events the server still retains (`[events] replay_window_secs`, one hour by
  default) are printed first, then live ones.
- With `-o json` or `jsonl` each event has a `cursor`. `--from CURSOR`
  resumes after it, without duplicates.
- A watcher too slow for the server's queue gets `warning: N events dropped`
  on stderr. When the server trimmed past the cursor it prints a warning and
  goes on from the oldest event it has.

Plain watch is best effort. For at-least-once delivery use a subscription. See
[events.md](events.md).

## `subs`, `ack`, `nack`

Durable subscriptions ([events.md](events.md#durable-subscriptions)):

| Command | What it does |
|---|---|
| `loop subs create NAME [--key K \| --prefix P] [--ack-wait D] [--max-deliveries N] [--max-inflight N] [--all]` | Creates a subscription. Defaults: all keys, `30s`, `5`, `1000`. `--key 'p*'` is the same as `--prefix p`. `--all` starts with the events still retained; otherwise only new ones |
| `loop subs delete NAME` | Deletes it |
| `loop subs list` | Names and settings |
| `loop subs info NAME` | Pending, in-flight and dead-letter counts |
| `loop subs fetch NAME [--consumer C] [--max N]` | Takes up to N events (default 10, consumer `cli`). Each must be acked, or it comes back after `ack_wait` |
| `loop subs claim NAME [--consumer C] [--min-idle D] [--max N]` | Takes over events in flight longer than D (default `1m`) |
| `loop subs dlq NAME` | Lists the dead-letter queue |
| `loop subs dlq NAME --replay ID...` | Puts these events back for delivery. Prints how many changed. IDs are required (exit 2 without) |
| `loop subs dlq NAME --purge ID...` | Drops these events |
| `loop ack SUB ID` | Acknowledges an event |
| `loop nack SUB ID [--delay D]` | Gives it back, for redelivery after D, else after the backoff |

- `subs create` with the settings of an existing subscription does nothing;
  different settings are `CONFLICT` (exit 4).
- `ack` and `nack` print `not in flight` when the event was already acked or
  redelivered; that is exit 0.
- An unknown subscription is exit 3.

```sh
loop subs create billing --prefix invoices/
loop subs fetch billing --max 5 -o jsonl      # id is the "id" field
loop ack billing 1-11-0
```

## `admin`

| Command | Server | What it does |
|---|---|---|
| `loop admin flush` | running | Waits until every write so far is durable |
| `loop admin snapshot` | running | Snapshots every shard now, then removes WAL segments that are no longer needed |
| `loop admin stats` | running | `rev`, `keys`, `entries`, `pending` |
| `loop admin info` | running | `stats`, plus server version, protocol version, `max_frame`, `key_max`, `value_max` |
| `loop admin backup DIR` | running | Backs up a consistent cut of every shard into the new directory DIR (written by the server; a relative DIR is taken from the CLI's working directory) |
| `loop admin export [--prefix P] [--from T] [--to T]` | running | Writes every key's whole state to stdout as JSON lines |
| `loop admin import FILE [--format jsonl\|csv] [--batch N]` | running | Loads `export` lines or CSV; `-` reads stdin |
| `loop admin verify [--data-dir X]` | stopped | Checks snapshot and WAL checksums; exit 1 on an error |
| `loop admin restore BACKUP [--data-dir X] [--engine memory\|fjall]` | stopped | Restores a backup into a new data directory |
| `loop admin reshard --shards N [--data-dir X]` | stopped | Changes the shard count |

The offline commands default `--data-dir` to the server config's
`server.data_dir`. They take `LOCK`, so they refuse a directory a server is
using. `reshard` works on the memory engine only; `verify` checks either engine. For the
in-memory engine, `admin snapshot` also does the job of a compaction.

Details: [durability.md](durability.md#backup-and-restore) (backup, restore,
verify), [sharding.md](sharding.md#resharding).

### Export and import

`export` writes one line per key, times in nanoseconds since the epoch. Values
carry their `type`, as in the HTTP API, so the round trip is exact:

```json
{"key":"h","mode":{"history":{"max_entries":null,"max_age_ns":null}},"next_seq":2,"created":1796564246283663530,"updated":1796564246288123362,"entries":[{"time":1767225600000000000,"seq":0,"state":"fired","type":"int","value":1}],"sched":null}
```

- `sched`: `{schedule, tz, until, count, catch_up, anchor, fired, template: {type, value}, next: [time, seq]}`.
- Ids and revisions are not exported: the importing server assigns its own.
- `--from` / `--to` select keys with an entry in `[from, to)` and export each
  such key whole.
- Export reads one key at a time while the server keeps writing, so it is not
  a consistent cut. Use `admin backup` for that. It prints `exported N keys` on
  stderr.

`import`:

- A JSONL line replaces its key with the line's state. Imported pending
  entries fire as usual.
- A CSV line is `key,time[,value]`: a `set` with `--fire`, so a time already
  past fires at once. An empty time is now. The value is everything after the
  second comma, as text (commas included). There is no quoting, so keys can't
  contain commas; use JSONL for those. Times take any input format
  ([formats.md](formats.md)).
- Lines go in batches of `--batch` ops (default 500). **Import is not atomic:**
  on the first bad line it stops with `line N: ...` (exit 1), and the batches
  already written stay.
- Empty lines are skipped.

## `config`

| Command | What it does |
|---|---|
| `loop config show [-c FILE] [--set ...]` | Prints the effective configuration, all layers merged. Webhook secrets are hidden |
| `loop config check` | Loads and checks the full effective config, as `serve` would |
| `loop config check PATH` | Checks PATH on its own: no system files, no `LOOP_*` variables |
| `loop config print-default` | Prints the default configuration |

An invalid config is exit 2. See [config.md](config.md).

## `serve`

```text
loop serve [-c FILE] [--set S.K=V ...] [--wal-recovery strict|point-in-time|skip-corrupted]
```

Runs the server in the foreground until SIGTERM or SIGINT. SIGHUP reloads the
log filter, tokens and TLS certificates. `--wal-recovery` (default `strict`)
decides what happens to WAL corruption that has valid records after it; see
[durability.md](durability.md#recovery). Running it as a service:
[operations.md](operations.md).

## `time`

| Command | What it does |
|---|---|
| `loop time now [--time-format F]` | Prints the current time |
| `loop time convert INPUT [--time-format F] [--unit s\|ms\|us\|ns] [--input-format PATTERN] [--range]` | Parses INPUT and prints it |

- `--unit` sets the unit of a bare integer (otherwise it is guessed from the
  digit count).
- `--input-format` parses with a strptime pattern and nothing else.
- `--range` also prints the span the input names: `2026-12-06` is the whole
  day.
- `--time-format all` prints every format.

```text
$ loop time convert 2026-12-06 --range --tz UTC
2026-12-06T00:00:00Z
range [2026-12-06T00:00:00Z, 2026-12-07T00:00:00Z) precision Day
```

## `cron`

`loop cron explain EXPR [--next N] [--after TIME]` shows how an expression is read
and its next N times (default 10) after TIME (default now), in `--tz`. A bad
expression is exit 2, with the column marked. See [cron.md](cron.md).

## `token`

`loop token create [--name N] [--scopes S]` prints:

- a new token: `loop_` + 30 random base62 characters + a 6-character crc32c checksum
- the `[[auth.tokens]]` lines to add to `loop.toml`

Defaults: name `default`, scopes `read,write`. Scopes are `read`, `write` and
`admin`, each optionally limited to a key prefix (`read:jobs/`). Only the
sha256 is stored; the token is printed once. A bad scope is exit 2.

```sh
loop token create --name ci --scopes read,write:jobs/
```

Tokens are checked by HTTP and RESP, not by the Unix socket. See
[security.md](security.md).

## Completions

```sh
source <(loop completions bash)     # ~/.bashrc
source <(loop completions zsh)      # ~/.zshrc
loop completions fish | source      # ~/.config/fish/config.fish
loop completions elvish             # eval the output in rc.elv
loop completions powershell         # add the output to $PROFILE
```

- Key arguments (`get`, `set`, `watch`, ...) complete from the running server's
  keys, up to 200 of them.
- The completer uses the default socket and profile, and waits at most 1 s.
  With no server it completes nothing.

## `loop man`

`loop man` prints `loop(1)`. `loop man --dir DIR` writes `loop.1` and one page
per subcommand, e.g. `loop-admin-backup.1`.

## Exit codes

| Code | Meaning | Examples |
|---|---|---|
| 0 | ok | also `ack`/`nack` of an event not in flight |
| 1 | internal error, or an error with no code | `loop admin verify` found damage, `admin import` bad line, an offline command on a locked or wrong-engine directory |
| 2 | invalid input | bad flag, time, duration, schedule, cron, scope, config, unknown profile; `INVALID_ARGUMENT`, `UNPROCESSABLE` (e.g. cross-shard), `TOO_LARGE` |
| 3 | not found | `get`, `del`, `defer`, `exists` on a missing key; `defer` with no pending entry; unknown subscription |
| 4 | conflict | `cas` revision mismatch, `append` to a single key, `add` with every suffix taken, `subs create` with other settings |
| 5 | not allowed | peer uid refused, token, scope |
| 6 | unavailable or overloaded | no server at the socket, `OVERLOADED`, `UNAVAILABLE`, `RATE_LIMITED` |
| 7 | timeout | `--timeout` passed, server `TIMEOUT` |

Writing to a closed pipe (`loop man | head`) is exit 0. The error codes behind
these are listed in [protocol.md](protocol.md).
