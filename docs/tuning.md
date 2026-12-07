# Scheduler tuning

`[scheduler]` settings:

| Setting | Default | |
|---|---|---|
| `spin_window_us` | 20 | the timer goes off this early; the rest is a busy spin on the clock |
| `cpu` | unset | pin the scheduler thread to this CPU |
| `late_warn_threshold_us` | 1000 | a fire pass later than this logs a warning |
| `catch_up_default` | `one` | startup policy for entries without their own |
| `realtime_priority` | unset | **not applied yet**: logs a warning |

The scheduler sets its timer slack to 1 ns (`PR_SET_TIMERSLACK`).

For lower and steadier lateness on Linux:
- isolate a CPU for the scheduler: `isolcpus=domain,managed_irq,N nohz_full=N
  rcu_nocbs=N`, keep interrupts off it (`irqaffinity=`), then set `cpu = N`
- a larger `spin_window_us` hides timer wake-up jitter at the cost of CPU time
- `SCHED_FIFO` (once supported): since Linux 6.12 the fair server reserves
  time for normal tasks on each CPU, so a spinning FIFO task on a shared CPU
  is throttled; use it on an isolated CPU
- PREEMPT_RT (mainline since 6.12) bounds the worst case further

Fire decisions are made on the shard's writer thread, so anything that blocks
the writer makes fires late. On **btrfs**, a `pwrite` to a file waits while
another thread `fdatasync`s that same file (even with NOCOW): measured here,
p99.9 0.9 ms, up to 8.5 ms, and up to tens of ms in the scheduler tests; a
write to a different file never waits. The WAL flusher syncs the segment the
writer is appending to, so with durable writes running, fires on btrfs can be
late by an fsync. This hasn't been measured on ext4 or xfs yet; if fire
lateness matters, check your filesystem with the scheduler benchmark
(`docs/benchmarks.md`, P7) under write load.

`async` write throughput on btrfs is often set by fsync speed: when the
oldest unsynced write is older than `durability.max_unflushed_age_ms`
(100 ms), writers wait for the flusher. In the RESP benchmark (docs/benchmarks.md)
that capped a SATA SSD at 0.44M ops/s; 10 s allowed 0.57–0.70M. The
setting is the power-loss window for `async` writes, so raise it only if
losing that much is acceptable.

Other platforms use a plain condvar sleep (announced at startup); clock
changes are noticed only at the next wake-up.
