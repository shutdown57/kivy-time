//! Input shared by the HTTP API and the CLI: durations and writes.

use std::time::Duration;

use jiff::tz::TimeZone;
use kivy_time_core::schedule::{CatchUp, Limits, ScheduleSpec};
use kivy_time_core::time::{self, Format, Nanos};
use kivy_time_core::{Filter, Key, Mode, Op, Value};

/// `10s`, `1h 30m`, `7d` (days are 24 h; see `kivy_time_core::time::duration`).
///
/// # Errors
/// Not a duration, or negative.
pub fn duration(s: &str) -> Result<Duration, String> {
    let d = kivy_time_core::time::duration(s)?;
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

/// Tries an auto-key write makes before giving up with `CONFLICT`.
// ponytail: one create-only write per collision; add an in-memory last-key/seq
// cache if coarse formats (`s`, `ms`) see many writes per unit.
pub const AUTO_KEY_TRIES: u32 = 64;

/// A key format: any time format but `relative`.
///
/// # Errors
/// Unknown, or `relative`.
pub fn key_format(s: &str) -> Result<Format, String> {
    match s.parse::<Format>() {
        Ok(Format::Relative) => Err("key format can't be relative".into()),
        Ok(f) => Ok(f),
        Err(e) => Err(e.to_string()),
    }
}

/// A zone by IANA name.
///
/// # Errors
/// Unknown zone.
pub fn zone(name: &str) -> Result<TimeZone, String> {
    TimeZone::get(name).map_err(|e| format!("tz {name:?}: {e}"))
}

/// The generated key for a value-only write: `prefix` + `t` in `fmt`/`tz`,
/// plus `-{attempt}` after a create-only write found the key taken.
///
/// # Errors
/// The format fails for `t` (TAI before 1972, a bad strftime pattern).
pub fn auto_key(
    prefix: &str,
    t: Nanos,
    fmt: &Format,
    tz: &TimeZone,
    attempt: u32,
) -> Result<Key, String> {
    let s = time::format(t, fmt, tz, t).map_err(|e| e.to_string())?;
    Ok(if attempt == 0 {
        format!("{prefix}{s}")
    } else {
        format!("{prefix}{s}-{attempt}")
    }
    .into())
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
        let utc = zone("UTC").unwrap();
        let t = Nanos(1_767_225_600_123_456_789); // 2026-01-01T00:00:00.123456789Z
        let k = |f: &str, tz: &TimeZone, a| auto_key("p/", t, &key_format(f).unwrap(), tz, a);
        assert_eq!(
            &*k("rfc3339:9", &utc, 0).unwrap(),
            "p/2026-01-01T00:00:00.123456789Z"
        );
        assert_eq!(&*k("ns", &utc, 0).unwrap(), "p/1767225600123456789");
        assert_eq!(&*k("s", &utc, 2).unwrap(), "p/1767225600-2");
        assert_eq!(
            &*k("rfc3339:9", &zone("Asia/Tehran").unwrap(), 0).unwrap(),
            "p/2026-01-01T03:30:00.123456789+03:30"
        );
        assert_eq!(
            &*k("strftime:%Y%m%dT%H%M%SZ", &utc, 0).unwrap(),
            "p/20260101T000000Z"
        );
        assert!(key_format("relative").is_err() && key_format("nope").is_err());
        assert!(zone("Nowhere/Land").is_err());
        assert!(duration("-1s").is_err() && catch_up("x").is_err());
        assert_eq!(duration("1m").unwrap(), Duration::from_secs(60));
        assert_eq!(duration("7d").unwrap(), Duration::from_secs(7 * 86_400));
    }
}
