//! Opening the database from the configuration.

use std::time::Duration;

use kivy_time_core::schedule::CatchUp;
use kivy_time_core::{
    Db, DbConfig, FlushLimits, OpenError, RecoveryMode, RecoveryReport, SchedulerConfig,
    StoreConfig,
};

use crate::config::{self, Config, DurabilityMode};

/// Core settings from `[storage]`, `[durability]`, `[limits]`, `[scheduler]`
/// and `[events]` (`subscriber_queue` is used by the servers, P8+).
/// There is no flush interval: the flusher syncs as soon as there is unsynced
/// data (a batching delay was measured slower, docs/benchmarks.md).
#[must_use]
pub fn db_config(cfg: &Config, recovery: RecoveryMode) -> DbConfig {
    let (s, d, l) = (&cfg.storage, &cfg.durability, &cfg.limits);
    DbConfig {
        store: StoreConfig {
            segment_bytes: s.wal_segment_bytes,
            snapshot_interval: Duration::from_secs(s.snapshot_interval_secs),
            snapshot_wal_bytes: s.snapshot_wal_bytes,
            snapshots_keep: s.snapshots_keep as usize,
            flush: FlushLimits {
                max_unflushed_bytes: d.max_unflushed_bytes,
                max_unflushed_age: Duration::from_millis(d.max_unflushed_age_ms),
            },
            limits: kivy_time_core::Limits {
                key_max_bytes: l.key_max_bytes as usize,
                value_max_bytes: l.value_max_bytes as usize,
                txn_max_ops: l.txn_max_ops as usize,
                event_window_ns: i64::try_from(
                    cfg.events.replay_window_secs.saturating_mul(1_000_000_000),
                )
                .unwrap_or(i64::MAX),
                event_max: usize::try_from(cfg.events.replay_max_events).unwrap_or(usize::MAX),
            },
            recovery,
            vlog_threshold: usize::try_from(s.vlog_threshold_bytes).unwrap_or(usize::MAX),
            io_uring: s.io_uring,
            engine: match s.engine {
                config::Engine::Memory => kivy_time_core::Engine::Memory,
                config::Engine::Fjall => kivy_time_core::Engine::Fjall,
            },
        },
        scheduler: Some(scheduler_config(&cfg.scheduler)),
        ..DbConfig::default()
    }
}

/// `realtime_priority` is not applied yet (needs `sched_setscheduler`); `open` warns.
fn scheduler_config(c: &config::Scheduler) -> SchedulerConfig {
    SchedulerConfig {
        spin_window: Duration::from_micros(c.spin_window_us.into()),
        cpu: c.cpu,
        late_warn: Duration::from_micros(c.late_warn_threshold_us),
        catch_up: match c.catch_up_default {
            config::CatchUp::One => CatchUp::One,
            config::CatchUp::All => CatchUp::All,
            config::CatchUp::Skip => CatchUp::Skip,
        },
        test_clock: None,
    }
}

/// The default acknowledgement mode for writes.
#[must_use]
pub fn durability(cfg: &Config) -> kivy_time_core::DurabilityMode {
    match cfg.durability.default {
        DurabilityMode::Async => kivy_time_core::DurabilityMode::Async,
        DurabilityMode::Group => kivy_time_core::DurabilityMode::Group,
        DurabilityMode::Sync => kivy_time_core::DurabilityMode::Sync,
    }
}

/// Opens `server.data_dir` with `storage.shards` (0 = keep the directory's
/// count, or the CPU count for a new directory) and recovers every shard.
///
/// # Errors
/// See `kivy_time_core::Db::open`.
pub fn open(cfg: &Config, recovery: RecoveryMode) -> Result<(Db, Vec<RecoveryReport>), OpenError> {
    if let Some(p) = cfg.scheduler.realtime_priority {
        tracing::warn!(
            priority = p,
            "scheduler.realtime_priority is not supported yet; using normal scheduling"
        );
    }
    Db::open(
        cfg.data_dir(),
        cfg.storage.shards,
        &db_config(cfg, recovery),
    )
}

/// Resident memory of this process (`VmRSS` in `/proc/self/status`).
#[must_use]
pub fn rss_bytes() -> Option<u64> {
    let s = std::fs::read_to_string("/proc/self/status").ok()?;
    let kb = s.lines().find_map(|l| l.strip_prefix("VmRSS:"))?;
    kb.trim()
        .strip_suffix("kB")?
        .trim()
        .parse::<u64>()
        .ok()
        .map(|k| k * 1024)
}

/// Enforces `limits.memory_budget_bytes` (`0` = off): samples resident memory
/// every 100 ms and, while it is over, has `Db::route` refuse ops that add
/// data with `OVERLOADED`.
// ponytail: whole-process RSS (allocator caches count too); per-shard byte
// accounting if the budget needs to be exact.
pub fn enforce_memory_budget(db: &std::sync::Arc<Db>, budget: u64) {
    use std::sync::atomic::Ordering;
    if budget == 0 {
        return;
    }
    let flag = db.over_budget().clone();
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_millis(100));
        loop {
            tick.tick().await;
            let Some(rss) = rss_bytes() else {
                tracing::warn!(
                    "limits.memory_budget_bytes: can't read /proc/self/status; not enforced"
                );
                return;
            };
            let over = rss > budget;
            if flag.swap(over, Ordering::Relaxed) != over {
                if over {
                    tracing::warn!(
                        rss,
                        budget,
                        "over limits.memory_budget_bytes: refusing writes that add data"
                    );
                } else {
                    tracing::info!(
                        rss,
                        budget,
                        "back under limits.memory_budget_bytes: writes accepted"
                    );
                }
            }
        }
    });
}

/// Sends `Op::RetentionSweep` to every shard each `every` (0 = off), so
/// `max_age` and the event replay window apply while a shard is idle.
pub fn sweep_periodically(db: &std::sync::Arc<Db>, every_secs: u64) {
    if every_secs == 0 {
        return;
    }
    let db = db.clone();
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_secs(every_secs));
        tick.tick().await; // the first tick is immediate
        loop {
            tick.tick().await;
            for s in 0..usize::from(db.shards()) {
                let r = db
                    .submit_to(
                        s,
                        vec![kivy_time_core::Op::RetentionSweep],
                        kivy_time_core::DurabilityMode::Async,
                    )
                    .await;
                match r.into_iter().next() {
                    Some(Ok(kivy_time_core::OpResult::Swept { removed, .. })) if removed > 0 => {
                        tracing::debug!(shard = s, removed, "retention sweep");
                    }
                    Some(Err(e)) => tracing::warn!(shard = s, "retention sweep: {e}"),
                    _ => {}
                }
            }
        }
    });
}
