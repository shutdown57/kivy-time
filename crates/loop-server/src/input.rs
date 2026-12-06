//! Input shared by the HTTP API and the CLI: durations and writes.

use std::time::Duration;

use loop_core::schedule::{CatchUp, Limits, ScheduleSpec};
use loop_core::time::Nanos;
use loop_core::{Filter, Key, Mode, Op, Value};

/// `10s`, `1h 30m`, `7d` (jiff's friendly format).
///
/// # Errors
/// Not a duration, or negative.
pub fn duration(s: &str) -> Result<Duration, String> {
    let d: jiff::SignedDuration = s.parse().map_err(|e| format!("bad duration {s:?}: {e}"))?;
    d.try_into().map_err(|_| format!("negative duration {s:?}"))
}

/// `history` / `max_entries` / `max_age`: `None` keeps the key's mode.
///
/// # Errors
/// A bad `max_age`.
pub fn mode(
    history: bool,
    max_entries: Option<u64>,
    max_age: Option<&str>,
) -> Result<Option<Mode>, String> {
    if !history && max_entries.is_none() && max_age.is_none() {
        return Ok(None);
    }
    let max_age_ns = max_age
        .map(|a| duration(a).map(|d| i64::try_from(d.as_nanos()).unwrap_or(i64::MAX)))
        .transpose()?;
    Ok(Some(Mode::History {
        max_entries,
        max_age_ns,
    }))
}

/// A watch / subscription filter: `key`, `prefix*`, `*` or empty (everything).
#[must_use]
pub fn filter(s: &str) -> Filter {
    match s.strip_suffix('*') {
        Some(p) => Filter::Prefix(p.into()),
        None if s.is_empty() => Filter::Prefix("".into()),
        None => Filter::Key(Key::from(s)),
    }
}

/// `one`, `all`, `skip`.
///
/// # Errors
/// Anything else.
pub fn catch_up(s: &str) -> Result<CatchUp, String> {
    match s {
        "one" => Ok(CatchUp::One),
        "all" => Ok(CatchUp::All),
        "skip" => Ok(CatchUp::Skip),
        _ => Err(format!("bad catch_up {s:?} (want one, all or skip)")),
    }
}

/// A `set` / `append`, with an optional repeat schedule.
#[derive(Clone, Debug)]
pub struct Write {
    pub time: Nanos,
    pub value: Value,
    /// Fire even when `time` is already past.
    pub fire: bool,
    pub mode: Option<Mode>,
    /// `every 10s`, cron, `calendar 1 month`, `weekdays mon-fri 09:00`.
    pub schedule: Option<String>,
    pub count: Option<u64>,
    pub until: Option<Nanos>,
    pub catch_up: CatchUp,
}

impl Write {
    /// The op. `tz`: IANA zone for schedules.
    ///
    /// # Errors
    /// A bad schedule, `count` / `until` without one, or a schedule on `append`.
    pub fn op(self, key: Key, append: bool, tz: &str) -> Result<Op, String> {
        let Some(text) = self.schedule else {
            if self.count.is_some() || self.until.is_some() {
                return Err("count / until need a schedule (every / schedule)".into());
            }
            return Ok(if append {
                Op::Append {
                    key,
                    time: self.time,
                    value: self.value,
                    fire: self.fire,
                }
            } else {
                Op::Set {
                    key,
                    time: self.time,
                    value: self.value,
                    fire: self.fire,
                    mode: self.mode,
                }
            });
        };
        if append {
            return Err("append takes no schedule; use set with history".into());
        }
        Ok(Op::Repeat {
            key,
            value: self.value,
            mode: self.mode,
            spec: ScheduleSpec::parse(&text, tz)?,
            limits: Limits {
                until: self.until,
                count: self.count,
            },
            catch_up: self.catch_up,
            start: Some(self.time),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes() {
        let w = Write {
            time: Nanos(5),
            value: Value::Int(1),
            fire: false,
            mode: mode(false, Some(3), None).unwrap(),
            schedule: None,
            count: None,
            until: None,
            catch_up: CatchUp::One,
        };
        assert!(matches!(
            w.clone().op("k".into(), false, "UTC"),
            Ok(Op::Set {
                mode: Some(Mode::History {
                    max_entries: Some(3),
                    ..
                }),
                ..
            })
        ));
        assert!(matches!(
            w.clone().op("k".into(), true, "UTC"),
            Ok(Op::Append { .. })
        ));
        let rep = Write {
            schedule: Some("every 1s".into()),
            count: Some(2),
            ..w.clone()
        };
        assert!(matches!(
            rep.clone().op("k".into(), false, "UTC"),
            Ok(Op::Repeat { .. })
        ));
        assert!(rep.op("k".into(), true, "UTC").is_err());
        assert!(
            Write {
                count: Some(1),
                ..w
            }
            .op("k".into(), false, "UTC")
            .is_err()
        );
        assert!(duration("-1s").is_err() && catch_up("x").is_err());
        assert_eq!(duration("1m").unwrap(), Duration::from_secs(60));
    }
}
