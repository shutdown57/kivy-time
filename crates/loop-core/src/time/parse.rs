//! Time input parsing. Formats are tried in this fixed order (docs/formats.md):
//!
//! 1. `--input-format` strptime pattern, when given (nothing else is tried)
//! 2. scale prefixes: `tai:` `gps:` (`gps:WEEK,SOW`) `jd:` `mjd:` `jd:tt:` `mjd:tt:`
//! 3. `@sec[.frac]`
//! 4. unix integer `-?DIGITS[s|ms|us|ns]`; the unit comes from the suffix, then
//!    `--unit`, then the digit count (≤10 s, ≤13 ms, ≤16 µs, else ns)
//! 5. `now`, `today`, `tomorrow`, `yesterday`
//! 6. RFC 9557 with `[Zone]`, then RFC 3339 / ISO 8601 with `Z` or an offset
//! 7. ISO week date `2026-W49-6`, ordinal date `2026-339`, year-month `2026-12`
//!    (optionally followed by `T` and a time)
//! 8. civil date-time, date, or time, resolved in `--tz`
//! 9. RFC 5322 (`Sat, 06 Dec 2026 07:00:00 +0000`)
//! 10. relative: `+10m`, `-2h`, `in 2h 30m`, `3d ago`, `1 week`
//!
//! `-10s` is the unix time −10 s (rule 4); write `10s ago` for a relative time.

use jiff::civil::{Date, DateTime, ISOWeekDate, Time, Weekday};
use jiff::fmt::friendly::SpanParser;
use jiff::tz::TimeZone;
use jiff::{Timestamp, ZonedDateTime};

use super::{NS, Nanos, Precision, TimeError, TimeRange, parse_decimal, scale};

/// Unit for bare unix integers.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum Unit {
    S,
    Ms,
    Us,
    Ns,
}

impl Unit {
    fn nanos(self) -> i128 {
        match self {
            Self::S => NS,
            Self::Ms => 1_000_000,
            Self::Us => 1_000,
            Self::Ns => 1,
        }
    }

    fn precision(self) -> Precision {
        match self {
            Self::S => Precision::Second,
            Self::Ms => Precision::Millisecond,
            Self::Us => Precision::Microsecond,
            Self::Ns => Precision::Nanosecond,
        }
    }

    fn from_suffix(s: &str) -> Option<Self> {
        Some(match s {
            "s" => Self::S,
            "ms" => Self::Ms,
            "us" | "µs" => Self::Us,
            "ns" => Self::Ns,
            _ => return None,
        })
    }
}

impl std::str::FromStr for Unit {
    type Err = TimeError;
    fn from_str(s: &str) -> Result<Self, TimeError> {
        Self::from_suffix(s).ok_or_else(|| TimeError::parse(s, "unit must be s, ms, us or ns"))
    }
}

/// Parsing context. `now` is passed in so results are reproducible.
#[derive(Clone, Debug)]
pub struct ParseOpts<'a> {
    pub now: Nanos,
    /// Zone for civil inputs (no offset) and calendar arithmetic.
    pub tz: TimeZone,
    pub unit: Option<Unit>,
    pub input_format: Option<&'a str>,
}

impl ParseOpts<'_> {
    #[must_use]
    pub fn new(now: Nanos) -> Self {
        Self {
            now,
            tz: TimeZone::UTC,
            unit: None,
            input_format: None,
        }
    }
}

/// A parsed time: the half-open range the input names, and its precision.
/// `2026-12-06T07:00Z` gives `[07:00, 07:01)` with minute precision.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct Parsed {
    pub range: TimeRange,
    pub precision: Precision,
}

impl Parsed {
    #[must_use]
    pub fn start(&self) -> Nanos {
        self.range.start
    }
}

/// Parses a time input. See the module docs for the order.
///
/// # Errors
/// `Parse` when no format matches; `OutOfRange` outside 1677..2262;
/// `BeforeLeapTable` for TAI/GPS/TT before 1972.
pub fn parse(input: &str, o: &ParseOpts) -> Result<Parsed, TimeError> {
    let s = input.trim();
    if s.is_empty() {
        return Err(TimeError::parse(input, "empty"));
    }
    if let Some(fmt) = o.input_format {
        return strptime(s, fmt, o);
    }
    if let Some(r) = scale_prefix(s) {
        return r.and_then(|t| point(t, Precision::Nanosecond));
    }
    if let Some(rest) = s.strip_prefix('@') {
        let (ns, digits) = parse_decimal(rest, NS)
            .ok_or_else(|| TimeError::parse(s, "expected @SECONDS[.FRACTION]"))?;
        return point(
            Nanos::from_i128(ns)?,
            frac_precision(digits, Precision::Second),
        );
    }
    if let Some(r) = unix_int(s, o.unit) {
        return r;
    }
    if let Some(r) = keyword(s, o) {
        return r;
    }
    // The common write form ("+10m", "in 1h"): skip six failing jiff parses,
    // each of which allocates an error. A span is never also an ISO time.
    if (s.starts_with('+') || s.starts_with("in "))
        && let Some(r) = relative(s, o)
    {
        return r;
    }
    if s.contains('[') {
        let z: ZonedDateTime = s
            .parse()
            .map_err(|e: jiff::Error| TimeError::parse(s, e.to_string()))?;
        let p = iso_precision(s);
        // With a time, keep jiff's resolved instant: re-resolving the civil
        // time would drop the offset and pick the wrong side of a DST fold.
        if p.exact_nanos().is_some() {
            return point(Nanos::from_timestamp(z.timestamp())?, p);
        }
        return civil_range(z.datetime(), p, z.time_zone());
    }
    if let Ok(ts) = s.parse::<Timestamp>() {
        return point(Nanos::from_timestamp(ts)?, iso_precision(s));
    }
    if let Some(r) = iso_extended(s, o) {
        return r;
    }
    if let Ok(dt) = s.parse::<DateTime>() {
        return civil_range(dt, iso_precision(s), &o.tz);
    }
    if let Ok(d) = s.parse::<Date>() {
        return civil_range(d.to_datetime(Time::midnight()), Precision::Day, &o.tz);
    }
    if let Ok(t) = s.parse::<Time>() {
        let today = now_zoned(o).date();
        return civil_range(today.to_datetime(t), time_precision(s), &o.tz);
    }
    if let Ok(z) = jiff::fmt::rfc2822::parse(s) {
        return point(Nanos::from_timestamp(z.timestamp())?, Precision::Second);
    }
    if let Some(r) = relative(s, o) {
        return r;
    }
    Err(TimeError::parse(s, "unrecognized time format"))
}

fn point(t: Nanos, p: Precision) -> Result<Parsed, TimeError> {
    let len = p.exact_nanos().expect("point precisions are sub-day");
    let end = t.checked_add(len).ok_or(TimeError::OutOfRange)?;
    Ok(Parsed {
        range: TimeRange { start: t, end },
        precision: p,
    })
}

/// Range for a civil date-time in `tz`. Calendar precisions (day, month,
/// year) end at the next unit boundary in the zone, so DST days are 23 or 25 h.
fn civil_range(dt: DateTime, p: Precision, tz: &TimeZone) -> Result<Parsed, TimeError> {
    let start = dt.to_zoned_datetime(tz.clone())?;
    let end = match p {
        Precision::Day => dt.date().tomorrow()?,
        Precision::Month => dt
            .date()
            .first_of_month()
            .checked_add(jiff::Span::new().months(1))?,
        Precision::Year => Date::new(dt.year().checked_add(1).ok_or(TimeError::OutOfRange)?, 1, 1)?,
        _ => {
            let t = Nanos::from_timestamp(start.timestamp())?;
            return point(t, p);
        }
    };
    let end = end.to_zoned_datetime(tz.clone())?;
    Ok(Parsed {
        range: TimeRange {
            start: Nanos::from_timestamp(start.timestamp())?,
            end: Nanos::from_timestamp(end.timestamp())?,
        },
        precision: p,
    })
}

fn now_zoned(o: &ParseOpts) -> ZonedDateTime {
    o.now.to_timestamp().to_zoned_datetime(o.tz.clone())
}

fn frac_precision(digits: usize, whole: Precision) -> Precision {
    match digits {
        0 => whole,
        1..=3 => Precision::Millisecond,
        4..=6 => Precision::Microsecond,
        _ => Precision::Nanosecond,
    }
}

/// Precision of an ISO 8601 string: day if it has no time part, else from
/// the time part.
fn iso_precision(s: &str) -> Precision {
    let s = s.split('[').next().unwrap_or(s);
    // The date part is at least `YYYYMMDD` long; the time starts after T/t/space.
    match s.get(8..).and_then(|rest| rest.find(['T', 't', ' '])) {
        Some(i) => time_precision(&s[8 + i + 1..]),
        None => Precision::Day,
    }
}

/// Precision of a time like `07`, `07:00`, `0700`, `07:00:00.123`.
fn time_precision(t: &str) -> Precision {
    let mut digits = 0;
    let mut frac = None;
    for c in t.chars() {
        match (c, frac.as_mut()) {
            ('0'..='9', None) => digits += 1,
            ('0'..='9', Some(f)) => *f += 1,
            (':', None) => {}
            ('.' | ',', None) => frac = Some(0),
            _ => break,
        }
    }
    let whole = match digits {
        0..=2 => Precision::Hour,
        3..=4 => Precision::Minute,
        _ => Precision::Second,
    };
    frac_precision(frac.unwrap_or(0), whole)
}

fn scale_prefix(s: &str) -> Option<Result<Nanos, TimeError>> {
    let (prefix, rest) = s.split_once(':')?;
    let bad = |what: &str| TimeError::parse(s, format!("expected {what}"));
    let day = scale::DAY_NS;
    let num = |v: &str, unit: i128, what: &str| {
        parse_decimal(v, unit).map(|x| x.0).ok_or_else(|| bad(what))
    };
    Some(match prefix.to_ascii_lowercase().as_str() {
        "tai" => num(rest, NS, "tai:SECONDS").and_then(scale::from_tai),
        "gps" => match rest.split_once(',') {
            Some((week, sow)) => (|| {
                let week: i128 = week.trim().parse().map_err(|_| bad("gps:WEEK,SOW"))?;
                if week < 0 {
                    return Err(bad("a non-negative GPS week"));
                }
                let sow = num(sow.trim(), NS, "gps:WEEK,SOW")?;
                if !(0..scale::GPS_WEEK).contains(&sow) {
                    return Err(bad("seconds of week in 0..604800"));
                }
                let ns = week
                    .checked_mul(scale::GPS_WEEK)
                    .and_then(|w| w.checked_add(sow))
                    .ok_or_else(|| bad("a GPS week in range"))?;
                scale::from_gps(ns)
            })(),
            None => num(rest, NS, "gps:SECONDS").and_then(scale::from_gps),
        },
        "jd" | "mjd" => {
            let (tt, v) = match rest.split_once(':') {
                Some((p, v)) if p.eq_ignore_ascii_case("tt") => (true, v),
                _ => (false, rest),
            };
            num(v, day, "jd:DAYS / mjd:DAYS").and_then(|d| match (prefix.len() == 2, tt) {
                (true, false) => scale::from_jd(d),
                (false, false) => scale::from_mjd(d),
                (true, true) => scale::from_jd_tt(d),
                (false, true) => scale::from_mjd_tt(d),
            })
        }
        _ => return None,
    })
}

fn unix_int(s: &str, unit: Option<Unit>) -> Option<Result<Parsed, TimeError>> {
    let body = s.strip_prefix('-').unwrap_or(s);
    let end = body
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(body.len());
    let (digits, suffix) = body.split_at(end);
    if digits.is_empty() {
        return None;
    }
    let unit = if suffix.is_empty() {
        unit.unwrap_or(match digits.len() {
            0..=10 => Unit::S,
            11..=13 => Unit::Ms,
            14..=16 => Unit::Us,
            _ => Unit::Ns,
        })
    } else {
        Unit::from_suffix(suffix)?
    };
    Some((|| {
        let v: i128 = digits.parse().map_err(|_| TimeError::OutOfRange)?;
        let v = v.checked_mul(unit.nanos()).ok_or(TimeError::OutOfRange)?;
        let v = if s.starts_with('-') { -v } else { v };
        point(Nanos::from_i128(v)?, unit.precision())
    })())
}

fn keyword(s: &str, o: &ParseOpts) -> Option<Result<Parsed, TimeError>> {
    let days = match s.to_ascii_lowercase().as_str() {
        "now" => return Some(point(o.now, Precision::Nanosecond)),
        "today" => 0,
        "tomorrow" => 1,
        "yesterday" => -1,
        _ => return None,
    };
    Some((|| {
        let d = now_zoned(o)
            .date()
            .checked_add(jiff::Span::new().days(days))?;
        civil_range(d.to_datetime(Time::midnight()), Precision::Day, &o.tz)
    })())
}

/// ISO week date, ordinal date and year-month, with an optional `T` time.
fn iso_extended(s: &str, o: &ParseOpts) -> Option<Result<Parsed, TimeError>> {
    let (date, time) = match s.split_once(['T', 't']) {
        Some((d, t)) => (d, Some(t)),
        None => (s, None),
    };
    let num = |p: &str| -> Option<i64> {
        p.bytes()
            .all(|b| b.is_ascii_digit())
            .then(|| p.parse().ok())
            .flatten()
    };
    let (y, rest) = date.split_once('-')?;
    if y.len() != 4 {
        return None;
    }
    let year = i16::try_from(num(y)?).ok()?;
    let (d, p) = if let Some(w) = rest.strip_prefix('W') {
        let (wk, wd) = w.split_once('-')?;
        if wk.len() != 2 || wd.len() != 1 {
            return None;
        }
        let r = (|| {
            let wd =
                Weekday::from_monday_one_offset(i8::try_from(num(wd).unwrap_or(0)).unwrap_or(0))?;
            ISOWeekDate::new(year, i8::try_from(num(wk).unwrap_or(0)).unwrap_or(0), wd)
        })();
        match r {
            Ok(w) => (w.date(), Precision::Day),
            Err(e) => return Some(Err(e.into())),
        }
    } else if rest.len() == 3 {
        let doy = i16::try_from(num(rest)?).ok()?;
        match Date::new(year, 1, 1).and_then(|d| d.with().day_of_year(doy).build()) {
            Ok(d) => (d, Precision::Day),
            Err(e) => return Some(Err(e.into())),
        }
    } else if rest.len() == 2 && time.is_none() {
        let m = i8::try_from(num(rest)?).ok()?;
        match Date::new(year, m, 1) {
            Ok(d) => (d, Precision::Month),
            Err(e) => return Some(Err(e.into())),
        }
    } else {
        return None;
    };
    Some(match time {
        None => civil_range(d.to_datetime(Time::midnight()), p, &o.tz),
        Some(t) => match t.parse::<Time>() {
            Ok(tm) => civil_range(d.to_datetime(tm), time_precision(t), &o.tz),
            // A time with an offset: rebuild as RFC 3339 and parse that.
            Err(_) => format!("{d}T{t}")
                .parse::<Timestamp>()
                .map_err(|e| TimeError::parse(s, e.to_string()))
                .and_then(|ts| point(Nanos::from_timestamp(ts)?, time_precision(t))),
        },
    })
}

fn relative(s: &str, o: &ParseOpts) -> Option<Result<Parsed, TimeError>> {
    let body = s.strip_prefix("in ").unwrap_or(s);
    let span = SpanParser::new().parse_span(body).ok()?;
    Some((|| {
        let t = now_zoned(o).checked_add(span)?;
        point(Nanos::from_timestamp(t.timestamp())?, Precision::Nanosecond)
    })())
}

fn strptime(s: &str, fmt: &str, o: &ParseOpts) -> Result<Parsed, TimeError> {
    let tm = jiff::fmt::strtime::parse(fmt, s).map_err(|e| TimeError::parse(s, e.to_string()))?;
    let ts = if tm.iana_time_zone().is_some() {
        tm.to_zoned_datetime()?.timestamp()
    } else if tm.offset().is_some() {
        tm.to_timestamp()?
    } else {
        tm.to_datetime()?
            .to_zoned_datetime(o.tz.clone())?
            .timestamp()
    };
    point(Nanos::from_timestamp(ts)?, Precision::Nanosecond)
}
