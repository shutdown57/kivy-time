//! Opening the database from the configuration.

use std::time::Duration;

use loop_core::{Db, DbConfig, FlushLimits, OpenError, RecoveryMode, RecoveryReport, StoreConfig};

use crate::config::{Config, DurabilityMode};

/// Core settings from `[storage]`, `[durability]` and `[limits]`.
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
            },
            recovery,
        },
        ..DbConfig::default()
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
    Db::open(
        cfg.data_dir(),
        cfg.storage.shards,
        &db_config(cfg, recovery),
    )
}
