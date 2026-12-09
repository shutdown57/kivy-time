//! Prometheus metrics. Every metric is declared in [`METRICS`] and listed in
//! docs/operations.md; a test checks both, plus the naming rules:
//! `kivy_time_` prefix, base units, `_total` only on counters, no key names in labels.

use metrics_exporter_prometheus::{BuildError, PrometheusBuilder, PrometheusHandle};

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum Kind {
    Counter,
    Gauge,
    Histogram,
}

#[derive(Copy, Clone, Debug)]
pub struct Def {
    pub name: &'static str,
    pub kind: Kind,
    pub help: &'static str,
    pub labels: &'static [&'static str],
}

pub const BUILD_INFO: &str = "kivy_time_build_info";
pub const START_TIME: &str = "kivy_time_start_time_seconds";
pub const DELIVERIES: &str = "kivy_time_deliveries_total";
pub const SHARD_REV: &str = "kivy_time_shard_rev";
pub const SHARD_DURABLE_REV: &str = "kivy_time_shard_durable_rev";
pub const KEYS: &str = "kivy_time_keys";
pub const ENTRIES: &str = "kivy_time_entries";
pub const PENDING: &str = "kivy_time_pending_entries";
pub const EVENTS: &str = "kivy_time_events_retained";
pub const MEMORY_ANON: &str = "kivy_time_memory_anon_bytes";
pub const MEMORY_OVER_BUDGET: &str = "kivy_time_memory_over_budget";

/// Every metric `kivy-time` exports. Each phase adds its own here.
pub const METRICS: &[Def] = &[
    Def {
        name: BUILD_INFO,
        kind: Kind::Gauge,
        help: "Build information; the value is always 1.",
        labels: &["version"],
    },
    Def {
        name: START_TIME,
        kind: Kind::Gauge,
        help: "Process start time in seconds since the Unix epoch.",
        labels: &[],
    },
    Def {
        name: DELIVERIES,
        kind: Kind::Counter,
        help: "Webhook and hook delivery attempts by outcome (ok, failed, dead = sent to the DLQ, gone = 410).",
        labels: &["kind", "target", "outcome"],
    },
    Def {
        name: SHARD_REV,
        kind: Kind::Gauge,
        help: "The shard's revision: one per changing op, so its rate is the write rate.",
        labels: &["shard"],
    },
    Def {
        name: SHARD_DURABLE_REV,
        kind: Kind::Gauge,
        help: "The shard's highest revision on stable storage; rev minus this is the flush lag.",
        labels: &["shard"],
    },
    Def {
        name: KEYS,
        kind: Kind::Gauge,
        help: "Keys in the shard.",
        labels: &["shard"],
    },
    Def {
        name: ENTRIES,
        kind: Kind::Gauge,
        help: "Entries in the shard.",
        labels: &["shard"],
    },
    Def {
        name: PENDING,
        kind: Kind::Gauge,
        help: "Pending (not yet fired) entries in the shard.",
        labels: &["shard"],
    },
    Def {
        name: EVENTS,
        kind: Kind::Gauge,
        help: "Events retained in the shard's log (for replay and subscriptions).",
        labels: &["shard"],
    },
    Def {
        name: MEMORY_ANON,
        kind: Kind::Gauge,
        help: "Anonymous resident memory of the process (RssAnon), what limits.memory_budget_bytes is checked against.",
        labels: &[],
    },
    Def {
        name: MEMORY_OVER_BUDGET,
        kind: Kind::Gauge,
        help: "1 while over limits.memory_budget_bytes (writes that add data get OVERLOADED), else 0.",
        labels: &[],
    },
];

/// Sets the per-shard gauges from the current state (called per scrape).
#[allow(clippy::cast_precision_loss)] // counts and revs far below 2^53
pub fn sample(db: &kivy_time_core::Db) {
    let v = db.view();
    for i in 0..usize::from(db.shards()) {
        let (sv, shard) = (v.shard(i), i.to_string());
        let s = sv.stats();
        let set =
            |name: &'static str, x: f64| metrics::gauge!(name, "shard" => shard.clone()).set(x);
        set(SHARD_REV, s.rev as f64);
        set(SHARD_DURABLE_REV, db.durability(i).durable_rev() as f64);
        set(KEYS, s.keys as f64);
        set(ENTRIES, s.entries as f64);
        set(PENDING, s.pending as f64);
        set(EVENTS, sv.events().len() as f64);
    }
    if let Some(b) = crate::db::anon_rss_bytes() {
        metrics::gauge!(MEMORY_ANON).set(b as f64);
    }
    let over = db.over_budget().load(std::sync::atomic::Ordering::Relaxed);
    metrics::gauge!(MEMORY_OVER_BUDGET).set(f64::from(u8::from(over)));
}

/// Registers help text for every metric with the installed recorder.
pub fn describe() {
    for d in METRICS {
        match d.kind {
            Kind::Counter => metrics::describe_counter!(d.name, d.help),
            Kind::Gauge => metrics::describe_gauge!(d.name, d.help),
            Kind::Histogram => metrics::describe_histogram!(d.name, d.help),
        }
    }
}

/// Sets the metrics that never change after start.
pub fn record_static() {
    metrics::gauge!(BUILD_INFO, "version" => env!("CARGO_PKG_VERSION")).set(1.0);
    #[allow(clippy::cast_precision_loss)] // seconds since 1970 fit in f64 exactly
    let now = jiff::Timestamp::now().as_second() as f64;
    metrics::gauge!(START_TIME).set(now);
}

/// Installs the global Prometheus recorder. The handle renders `/metrics` (served from P9).
///
/// # Errors
/// A recorder is already installed.
pub fn install() -> Result<PrometheusHandle, BuildError> {
    let handle = PrometheusBuilder::new().install_recorder()?;
    describe();
    record_static();
    Ok(handle)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_follow_prometheus_rules() {
        let mut seen = std::collections::HashSet::new();
        for d in METRICS {
            assert!(seen.insert(d.name), "{} declared twice", d.name);
            assert!(
                d.name.starts_with("kivy_time_"),
                "{}: missing kivy_time_ prefix",
                d.name
            );
            assert!(
                d.name
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_'),
                "{}",
                d.name
            );
            assert_eq!(
                d.kind == Kind::Counter,
                d.name.ends_with("_total"),
                "{}: _total is for counters only",
                d.name
            );
            for bad in ["_ms", "_us", "_ns", "_milliseconds", "_kb", "_mb"] {
                assert!(
                    !d.name.contains(bad),
                    "{}: use base units (seconds, bytes)",
                    d.name
                );
            }
            assert!(
                !d.labels.iter().any(|l| l.contains("key")),
                "{}: no key names in labels",
                d.name
            );
            assert!(d.help.ends_with('.'), "{}: help text", d.name);
        }
    }

    #[test]
    fn listed_in_operations_doc() {
        let doc = include_str!("../../../docs/operations.md");
        for d in METRICS {
            assert!(
                doc.contains(&format!("`{}`", d.name)),
                "{} missing from docs/operations.md",
                d.name
            );
        }
    }

    #[test]
    fn shard_gauges_follow_the_data() {
        use std::sync::Arc;
        let dir = tempfile::tempdir().unwrap();
        let (db, _) =
            kivy_time_core::Db::open(dir.path(), 2, &kivy_time_core::DbConfig::default()).unwrap();
        let ops = (0..10)
            .map(|i| kivy_time_core::Op::Set {
                key: Arc::from(format!("k{i}")),
                time: kivy_time_core::time::Nanos(4_000_000_000_000_000_000),
                value: kivy_time_core::Value::Int(i),
                fire: true,
                mode: None,
            })
            .collect();
        let r = db.submit_blocking(ops, kivy_time_core::DurabilityMode::Group);
        assert!(r.iter().all(Result::is_ok));
        let recorder = PrometheusBuilder::new().build_recorder();
        let handle = recorder.handle();
        metrics::with_local_recorder(&recorder, || sample(&db));
        let out = handle.render();
        let sum = |name: &str| -> f64 {
            out.lines()
                .filter(|l| l.starts_with(&format!("{name}{{")))
                .map(|l| l.rsplit(' ').next().unwrap().parse::<f64>().unwrap())
                .sum()
        };
        assert_eq!(sum(KEYS), 10.0, "{out}");
        assert_eq!(sum(PENDING), 10.0);
        assert_eq!(
            sum(SHARD_REV),
            sum(SHARD_DURABLE_REV),
            "group writes are durable"
        );
        assert!(out.contains("kivy_time_shard_rev{shard=\"1\"}"), "{out}");
    }

    #[test]
    fn renders_exposition_format() {
        let recorder = PrometheusBuilder::new().build_recorder();
        let handle = recorder.handle();
        metrics::with_local_recorder(&recorder, || {
            describe();
            record_static();
        });
        let out = handle.render();
        assert!(out.contains("# TYPE kivy_time_build_info gauge"), "{out}");
        assert!(
            out.contains("# HELP kivy_time_start_time_seconds Process start time"),
            "{out}"
        );
        assert!(
            out.contains(&format!(
                "kivy_time_build_info{{version=\"{}\"}} 1",
                env!("CARGO_PKG_VERSION")
            )),
            "{out}"
        );
    }
}
