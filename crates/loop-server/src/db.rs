//! Opening the database from the configuration.

use std::time::Duration;

use loop_core::schedule::CatchUp;
use loop_core::{
    Db, DbConfig, FlushLimits, OpenError, RecoveryMode, RecoveryReport, SchedulerConfig,
    StoreConfig,
};

use crate::config::{self, Config, DurabilityMode};

/// Core settings from `[storage]`, `[durability]`, `[limits]`, `[scheduler]`
/// and `[events]` (`subscriber_queue` is used by the servers, P8+).
/// `durability.flush_interval_ms` needs no setting: the flusher syncs as soon
/// as there is unsynced data, which is always within the interval.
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
            limits: loop_core::Limits {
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
                config::Engine::Memory => loop_core::Engine::Memory,
                config::Engine::Fjall => loop_core::Engine::Fjall,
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
pub fn durability(cfg: &Config) -> loop_core::DurabilityMode {
    match cfg.durability.default {
        DurabilityMode::Async => loop_core::DurabilityMode::Async,
        DurabilityMode::Group => loop_core::DurabilityMode::Group,
        DurabilityMode::Sync => loop_core::DurabilityMode::Sync,
    }
}

/// Opens `server.data_dir` with `storage.shards` (0 = keep the directory's
/// count, or the CPU count for a new directory) and recovers every shard.
///
/// # Errors
/// See `loop_core::Db::open`.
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
