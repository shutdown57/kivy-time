# Upgrading, backups and migrations

How to move kivy-time to a new version, a new engine, a new shard count or a new
machine. What each version number promises is in
[versioning.md](versioning.md). Changes per release are in
[CHANGELOG.md](../CHANGELOG.md).

## Compatibility rules

| What | Rule |
|---|---|
| On-disk format (`MANIFEST` `format_version`, now 1) | A build reads every older format and refuses a newer one. Downgrading across a format change needs a backup taken by the older build. |
| Socket protocol (now 1) | Client and server agree on a version in the handshake, so old clients keep working. |
| HTTP API (`/v1/`) | Additions only. A breaking change would be `/v2/`, with `/v1/` kept. |
| Configuration | Unknown keys are refused at start (`config: unknown field ...`). A removed setting breaks startup until you delete it from the file. |

## Upgrading a server

1. Read the release's changelog entry for removed or renamed settings.
2. Check your config with the new binary. This needs no running server:

   ```sh
   kivy-time config check /etc/kivy-time/kivy-time.toml
   ```

3. Take a backup while the old server runs (below).
4. Replace the binary or package, then restart:
   `systemctl restart kivy-time`. Recovery replays the WAL; `Type=notify` makes
   `restart` return once every shard is ready.
5. `kivy-time health` and `kivy-time admin info` show the new version.

`systemctl reload` (SIGHUP) does not replace the binary. It re-reads the log
filter, tokens and TLS certificates only.

## Removed and changed settings

| Setting | Change | What to do |
|---|---|---|
| `durability.flush_interval_ms` | Removed. The flusher syncs whenever data is unsynced; the setting did nothing. | Delete it. `kivy-time config check` names it as an unknown field. |
| `storage.retention_sweep_secs` | New (default 60). | Nothing; set it to change how often idle history keys are trimmed. |
| `limits.memory_budget_bytes` | Now enforced from the process RSS. | Check it is above your normal RSS, or writes that add data get `OVERLOADED`. `0` turns it off. |

## Backups

A backup is a consistent cut of every shard, taken while the server runs:

```sh
kivy-time admin backup /var/backups/kivy-time-2026-12-07
```

```text
backup written to /var/backups/kivy-time-2026-12-07 (revs [2, 1, 1, 1, 1, 2, 1, 7, 1, 3, 5, 1, 2, 3, 1, 1])
```

- **Contents.** The directory holds one snapshot per shard and
  `BACKUP.json`: format version, server version, engine, shard count,
  revisions, key count, a content checksum and an xxh3 for every file.
- **Who writes it.** The server writes the directory, so the server's user
  needs write access to the parent. With the system unit, back up into
  `/var/lib/kivy-time` (its state directory), then move the result.
- **Must be new.** The directory must not exist yet.
- **Acknowledged writes.** Writes acknowledged before the call are in the
  backup.

### Restore

Restore is offline and writes a new data directory. Before moving the
directory into place, it checks every file and the content checksum:

```sh
kivy-time admin restore /var/backups/kivy-time-2026-12-07 --data-dir /var/lib/kivy-time.new
```

```text
/var/lib/kivy-time.new: restored 10 keys over 16 shards (revs [...], checksum be999f0219785383)
```

Then stop the server, swap the directories and start it again. `--data-dir`
defaults to `storage.data_dir` and must not exist.

## Changing the engine

The engine is fixed per data directory. To move between `memory` and
`fjall`, restore a backup into the other engine:

```sh
kivy-time admin backup /var/backups/pre-fjall
kivy-time admin restore /var/backups/pre-fjall --data-dir /var/lib/kivy-time.fjall --engine fjall
```

Then start the server with `storage.engine = "fjall"` and the new directory.
The content checksum is the same before and after.

## Changing the shard count

Offline, in place. The new shards are checked against a checksum before they
replace the old ones:

```sh
systemctl stop kivy-time
kivy-time admin reshard --shards 4 --data-dir /var/lib/kivy-time
```

```text
/var/lib/kivy-time: 10 keys moved from 16 to 4 shards (checksum be999f0219785383)
```

Keys that share a `{tag}` stay together ([sharding.md](sharding.md)). If
reshard is interrupted after its checks pass, the next run finishes it.

## Moving to another machine

Either:

- **Backup and restore.** Back up, copy the backup directory, then restore
  on the new machine. This works across architectures (the format is
  little-endian everywhere).
- **Copy the directory.** Stop the server, then copy the data directory
  whole (`rsync -a`). On btrfs, a reflink or btrfs snapshot makes WAL files
  copy-on-write again until they are rewritten
  ([durability.md](durability.md#btrfs)).

## Export and import

For moving keys between unrelated servers, or into other tools:

```sh
kivy-time admin export > keys.jsonl            # one JSON object per key, whole state
kivy-time admin import keys.jsonl              # replaces each key
kivy-time admin import data.csv --format csv   # key,time[,value] lines, each a set
```

Export is not a consistent cut across shards, and it does not carry
subscriptions or retained events. Use `admin backup` for disaster recovery
([cli.md](cli.md)).

## Checking a data directory

```sh
kivy-time admin verify --data-dir /var/lib/kivy-time     # server stopped
```

Exit 0 when every snapshot and WAL checksum is good (on fjall: every record
reads back and decodes), 1 otherwise.
