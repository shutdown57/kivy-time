//! The text form of a schedule, as clients send it and as it is stored:
//!
//! - `every 10s`, `every 1h30m` (exact elapsed time)
//! - `calendar 1 month`, `calendar 1d 6h` (wall-clock steps)
//! - `weekdays mon-fri 09:00`, `weekdays sat,sun 10:30:15.5`
//! - anything else is a cron expression (`*/5 * * * *`, `@daily`)
//!
//! plus an IANA zone name (`UTC`, `Europe/Berlin`).

use std::sync::Arc;

use jiff::tz::TimeZone;
use jiff::{SignedDuration, Span};

use super::{Cron, Schedule};

#[derive(Clone, Debug)]
pub struct ScheduleSpec {
    text: Arc<str>,
    tz: Arc<str>,
    schedule: Schedule,
}

impl PartialEq for ScheduleSpec {
    fn eq(&self, o: &Self) -> bool {
        self.text == o.text && self.tz == o.tz
    }
}

const DAYS: [&str; 7] = ["sun", "mon", "tue", "wed", "thu", "fri", "sat"];

fn weekday(s: &str) -> Result<u8, String> {
    DAYS.iter()
        .position(|d| d.eq_ignore_ascii_case(s))
        .map(|i| u8::try_from(i).expect("< 7"))
        .ok_or_else(|| format!("unknown weekday {s:?} (use sun, mon, ..., sat)"))
}

fn weekdays(text: &str) -> Result<Schedule, String> {
    let (days, time) = text
        .trim()
        .split_once(char::is_whitespace)
        .ok_or("weekdays needs days and a time: weekdays mon-fri 09:00")?;
    let mut mask = 0u8;
    for part in days.split(',') {
        match part.split_once('-') {
            Some((a, b)) => {
                let (a, b) = (weekday(a)?, weekday(b)?);
                if a > b {
                    return Err(format!(
                        "weekday range {part} goes backwards (sun is the first day)"
                    ));
                }
                (a..=b).for_each(|d| mask |= 1 << d);
            }
            None => mask |= 1 << weekday(part)?,
        }
    }
    let time: jiff::civil::Time = time
        .trim()
        .parse()
        .map_err(|e| format!("bad time {time:?}: {e}"))?;
    Ok(Schedule::Weekdays(mask, time, TimeZone::UTC))
}

impl ScheduleSpec {
    /// Parses a schedule in zone `tz` (an IANA name).
    ///
    /// # Errors
    /// A message saying what is wrong.
    pub fn parse(text: &str, tz: &str) -> Result<Self, String> {
        let zone = TimeZone::get(tz).map_err(|e| format!("time zone {tz:?}: {e}"))?;
        let t = text.trim();
        let word = |w: &str| {
            t.strip_prefix(w)
                .filter(|r| r.starts_with(char::is_whitespace))
        };
        let schedule = if let Some(d) = word("every") {
            let d: SignedDuration = d
                .trim()
                .parse()
                .map_err(|e| format!("bad interval {:?}: {e}", d.trim()))?;
            Schedule::Every(d)
        } else if let Some(s) = word("calendar") {
            let s: Span = s
                .trim()
                .parse()
                .map_err(|e| format!("bad calendar step {:?}: {e}", s.trim()))?;
            Schedule::Calendar(s, zone)
        } else if let Some(w) = word("weekdays") {
            match weekdays(w)? {
                Schedule::Weekdays(m, time, _) => Schedule::Weekdays(m, time, zone),
                _ => unreachable!(),
            }
        } else {
            Schedule::Cron(Box::new(Cron::parse(t).map_err(|e| e.to_string())?), zone)
        };
        schedule.validate()?;
        Ok(Self {
            text: Arc::from(t),
            tz: Arc::from(tz),
            schedule,
        })
    }

    #[must_use]
    pub fn text(&self) -> &str {
        &self.text
    }

    #[must_use]
    pub fn tz(&self) -> &str {
        &self.tz
    }

    #[must_use]
    pub fn schedule(&self) -> &Schedule {
        &self.schedule
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn forms() {
        assert!(
            matches!(ScheduleSpec::parse("every 1h30m", "UTC").unwrap().schedule(), Schedule::Every(d) if d.as_secs() == 5400)
        );
        assert!(matches!(
            ScheduleSpec::parse("calendar 1 month", "Europe/Berlin")
                .unwrap()
                .schedule(),
            Schedule::Calendar(..)
        ));
        assert!(matches!(
            ScheduleSpec::parse("weekdays mon-fri,sun 09:00", "UTC")
                .unwrap()
                .schedule(),
            Schedule::Weekdays(0b0011_1111, ..)
        ));
        assert!(matches!(
            ScheduleSpec::parse("@daily", "UTC").unwrap().schedule(),
            Schedule::Cron(..)
        ));
        for bad in [
            "every 0s",
            "every soon",
            "calendar -1 day",
            "weekdays fri-mon 09:00",
            "weekdays mon",
            "61 * * * *",
        ] {
            assert!(ScheduleSpec::parse(bad, "UTC").is_err(), "{bad}");
        }
        assert!(ScheduleSpec::parse("@daily", "Mars/Olympus").is_err());
    }
}
