---
seo:
  title: kivy-time
  description: A temporal key/value database with repeats and due-time events.
---

::u-page-hero
#title
kivy-time

#description
A temporal key/value database: each key maps to a time, with repeats (simple and cron) and due-time events over a socket, HTTP, the Redis protocol, webhooks and hooks. Written in Rust.

#links
  :::u-button{to="/docs/tutorials/getting-started" size="xl" trailing-icon="i-lucide-arrow-right"}
  Get started
  :::

  :::u-button{to="/docs" color="neutral" variant="subtle" size="xl"}
  Documentation
  :::

  :::u-button{to="https://github.com/shutdown57/kivy-time" target="_blank" color="neutral" variant="outline" size="xl" icon="i-simple-icons-github"}
  GitHub
  :::
::

::u-page-section{orientation="horizontal"}
#title
Introducing kivy-time

#description
"Do this at that time" usually ends up as a table that a cron job polls, or a Redis sorted set with a worker that wakes up and checks. kivy-time makes time the value. A key maps to a time and an optional typed value. An index from time back to keys answers "what is due next?", and when an entry's time comes, the server pushes an event to whoever is listening. It is one binary, with no other service to run. You talk to it over a Unix socket, HTTP or the Redis protocol.

#links
  :::u-button{to="/docs/explanation/concepts" color="neutral" variant="subtle" trailing-icon="i-lucide-arrow-right"}
  How the data model works
  :::

#default
  :::u-color-mode-image{alt="A terminal: kivy-time set schedules invoices/42 ten seconds ahead, get and next show it pending, and watch prints the event when it fires" class="w-full rounded-lg ring ring-default" light="/images/home/terminal-light.png" dark="/images/home/terminal-dark.png" width="900" height="430"}
  :::
::

::u-page-section{:ui='{"features": "sm:grid-cols-2 lg:grid-cols-4"}'}
#title
How it works

#features
  :::u-page-feature{icon="i-lucide-clock" to="/docs/explanation/concepts"}
  #title
  Keys map to times

  #description
  Every entry has a nanosecond time and a typed value: string, int, float, bool, JSON or bytes. Single keys hold one entry, history keys hold many.
  :::

  :::u-page-feature{icon="i-lucide-repeat" to="/docs/reference/cron"}
  #title
  Repeats and cron

  #description
  `every 10s`, `weekdays mon-fri 09:00`, `calendar 1 month` or a cron expression in a time zone, with defined behaviour across DST changes.
  :::

  :::u-page-feature{icon="i-lucide-radio" to="/docs/reference/events"}
  #title
  Events when entries are due

  #description
  Watch over the socket, SSE, WebSocket or RESP. For work that must not be lost, use durable subscriptions with ack, retries and a dead-letter queue, or webhooks and hook commands.
  :::

  :::u-page-feature{icon="i-lucide-hard-drive" to="/docs/explanation/durability"}
  #title
  Durable on disk

  #description
  A write-ahead log with group commit and snapshots, replayed at 2.66M records/s on start. Crash-tested and fuzzed.
  :::
::

::u-page-section
#title
What you can build with it

#description
Each of these uses one documented feature. Nothing needs glue code around the database.

  :::u-page-grid{class="lg:grid-cols-6"}
    ::::u-page-card{class="lg:col-span-2" icon="i-lucide-alarm-clock" to="/docs/reference/events#durable-subscriptions" spotlight}
    #title
    Delayed jobs and reminders

    #description
    `set reminders/u17 +30m`, then workers fetch from a durable subscription and `ack`. Unacked events are delivered again after a backoff and land in the DLQ after too many tries.
    ::::

    ::::u-page-card{class="lg:col-span-2" icon="i-lucide-calendar-clock" to="/docs/reference/webhooks" spotlight}
    #title
    Recurring schedules

    #description
    Replace per-host crontabs with keys like `backup/nightly --schedule '0 3 * * *'`. Each run is delivered as a signed webhook or a local hook command, and missed runs follow a catch-up rule.
    ::::

    ::::u-page-card{class="lg:col-span-2" icon="i-lucide-timer" to="/docs/reference/cli#writing" spotlight}
    #title
    Deadlines and expirations

    #description
    Trial ends, SLA timers, invoice reminders. Push a deadline back with `defer`, cancel it with `del`, and use `cas` so two services do not overwrite each other.
    ::::

    ::::u-page-card{class="lg:col-span-3" icon="i-lucide-list-ordered" to="/docs/reference/cli#reading" spotlight}
    #title
    "What is due?" queries

    #description
    `next -n 50` lists the soonest pending entries, and `range FROM TO` lists everything in a window, ordered by time. Useful for dashboards and for planning capacity.
    ::::

    ::::u-page-card{class="lg:col-span-3" icon="i-lucide-history" to="/docs/explanation/concepts#single-and-history-keys" spotlight}
    #title
    Event timelines

    #description
    History keys keep every entry in time order, for example last-seen times or readings, trimmed by `--max-entries` or `--max-age 7d`.
    ::::
  :::
::

::u-page-section
#title
Performance

#description
Measured on one desktop: Intel i5-14400F (16 threads), SATA SSD with btrfs, Linux, release build, `async` durability. The workload is random updates to 1M keys, all pending, which is the worst case for the indexes. The frontend runs use 16 shards, except the in-process RESP run; valkey-benchmark ran as a separate process against the SSD. Your hardware will give different numbers. The [benchmarks page](/docs/explanation/benchmarks) has every command, the limits, and what was tried and dropped.

  :::bench-bars
  ---
  title: Write throughput by shard count
  unit: ops/s
  series: [tmpfs, SSD]
  rows:
    - { label: "1 shard", values: [0.56, 0.46] }
    - { label: 2 shards, values: [1.08, 0.65] }
    - { label: 4 shards, values: [1.96, 1.31] }
    - { label: 8 shards, values: [2.28, 1.29] }
    - { label: 16 shards, values: [2.57, 1.62] }
  ---
  :::

  :::bench-bars
  ---
  title: Write throughput by frontend and batching
  unit: ops/s
  series: [ops/s]
  rows:
    - { label: "Socket, 64 ops/request", values: [2.20] }
    - { label: "RESP, pipeline 64", values: [1.04] }
    - { label: "RESP, valkey-benchmark -P 16", values: [0.44] }
    - { label: "Socket, 1 op/request", values: [0.274] }
  ---
  :::

  :::u-page-grid{class="lg:grid-cols-3"}
    ::::u-page-card{:ui='{"title": "text-2xl font-semibold tabular-nums"}'}
    #title
    228 ns

    #description
    `get` on a 1M-key shard, a snapshot load plus a hash lookup
    ::::

    ::::u-page-card{:ui='{"title": "text-2xl font-semibold tabular-nums"}'}
    #title
    86 ns p50 · 47 µs p99

    #description
    Fire lateness: how late the scheduler decides an entry is due (1k events over 1 s)
    ::::

    ::::u-page-card{:ui='{"title": "text-2xl font-semibold tabular-nums"}'}
    #title
    2.66M records/s

    #description
    WAL replay on restart, so 1M records come back in under half a second
    ::::
  :::
::

::u-page-section
#title
Built to be run

#description
Prometheus metrics with a ready Grafana dashboard, backups and restore, systemd units with hardening, a Docker image, and an OpenAPI description of the HTTP API.

  :::u-page-grid{class="lg:grid-cols-2"}
    ::::u-page-card{to="/docs/how-to-guides/operations" spotlight}
      :::::u-color-mode-image{alt="The kivy-time Grafana dashboard under load: keys, pending entries, retained events, uptime, and writes per second and flush lag by shard" class="w-full rounded-md" light="/images/home/grafana-light.png" dark="/images/home/grafana-dark.png" width="900" height="323"}
      :::::

    #title
    Metrics and dashboard

    #description
    `packaging/compose` starts kivy-time, Prometheus and Grafana with this dashboard already set up.
    ::::

    ::::u-page-card{to="/api" spotlight}
      :::::u-color-mode-image{alt="The HTTP API reference open at Write a key (PUT /v1/keys/{key}): its parameters and a curl example" class="w-full rounded-md" light="/images/home/api-light.png" dark="/images/home/api-dark.png" width="900" height="430"}
      :::::

    #title
    HTTP API reference

    #description
    Every route with its request and response schemas, generated from the OpenAPI 3.1 file.
    ::::
  :::
::

::u-page-section
#title
Know the limits

#description
kivy-time is pre-release. Check these before you depend on it.

#features
  :::u-page-feature{icon="i-lucide-server"}
  #title
  One machine

  #description
  A single process on Linux, with no replication or clustering. Copy data with `admin backup` and `restore`.
  :::

  :::u-page-feature{icon="i-lucide-split"}
  #title
  Transactions stay in one shard

  #description
  A transaction or compare-and-set must keep all its keys in one shard. Use `{hash tags}` to put them there.
  :::

  :::u-page-feature{icon="i-lucide-eye"}
  #title
  Plain watch is best effort

  #description
  Use durable subscriptions, webhooks or hooks, which deliver at least once, when an event must not be missed.
  :::
::

::u-page-section
  :::u-page-c-t-a{title="Try it in ten minutes" description="Start a server, schedule keys, watch them fire, and consume a durable subscription." variant="subtle"}
  #links
    ::::u-button{to="/docs/tutorials/getting-started" size="lg" trailing-icon="i-lucide-arrow-right"}
    Get started
    ::::
  :::
::
