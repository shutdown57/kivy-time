//! Time: POSIX nanoseconds, parsing, formatting and time scales (TAI, GPS, JD).
//!
//! `Nanos` is POSIX time: every day has 86 400 s and leap seconds are not
//! counted. Scale conversions use the leap-second table in [`scale`].

mod format;
mod parse;
pub mod scale;

pub use format::{Format, format, format_all};
pub use parse::{ParseOpts, Parsed, Unit, parse};

use jiff::Timestamp;

/// Nanoseconds per second.
pub const NS: i128 = 1_000_000_000;

/// POSIX time in nanoseconds since 1970-01-01T00:00:00Z. Covers 1677..2262.
#[derive(Copy, Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Nanos(pub i64);

impl Nanos {
    /// The current wall-clock time (`CLOCK_REALTIME`).
    ///
    /// # Panics
    /// If the system clock is outside 1677..2262.
    #[must_use]
    pub fn now() -> Self {
        Self::from_timestamp(Timestamp::now()).expect("system clock outside 1677..2262")
    }

    /// Converts from a jiff timestamp.
    ///
    /// # Errors
    /// `OutOfRange` when the timestamp does not fit in `i64` nanoseconds.
    pub fn from_timestamp(ts: Timestamp) -> Result<Self, TimeError> {
        Self::from_i128(ts.as_nanosecond())
    }

    /// Converts from an `i128` nanosecond count.
    ///
    /// # Errors
    /// `OutOfRange` when the value does not fit in `i64`.
    pub fn from_i128(ns: i128) -> Result<Self, TimeError> {
        i64::try_from(ns)
            .map(Nanos)
            .map_err(|_| TimeError::OutOfRange)
    }

    /// Converts to a jiff timestamp. Every `i64` nanosecond value fits.
    #[must_use]
    pub fn to_timestamp(self) -> Timestamp {
        Timestamp::from_nanosecond(self.0.into()).expect("every i64 ns value is a valid Timestamp")
    }

    /// Adds `ns` nanoseconds; `None` on overflow.
    #[must_use]
    pub fn checked_add(self, ns: i64) -> Option<Self> {
        self.0.checked_add(ns).map(Nanos)
    }
}

/// How precisely a parsed input named its time.
#[derive(Copy, Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Precision {
    Nanosecond,
    Microsecond,
    Millisecond,
    Second,
    Minute,
    Hour,
    Day,
    Month,
    Year,
}

impl Precision {
    /// Exact length for sub-day precisions; `None` for calendar units.
    #[must_use]
    pub fn exact_nanos(self) -> Option<i64> {
        Some(match self {
            Self::Nanosecond => 1,
            Self::Microsecond => 1_000,
            Self::Millisecond => 1_000_000,
            Self::Second => 1_000_000_000,
            Self::Minute => 60_000_000_000,
            Self::Hour => 3_600_000_000_000,
            Self::Day | Self::Month | Self::Year => return None,
        })
    }
}

/// Half-open time range `[start, end)`.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub struct TimeRange {
    pub start: Nanos,
    pub end: Nanos,
}

impl TimeRange {
    /// Every time.
    pub const ALL: Self = Self {
        start: Nanos(i64::MIN),
        end: Nanos(i64::MAX),
    };

    #[must_use]
    pub fn contains(&self, t: Nanos) -> bool {
        self.start <= t && t < self.end
    }
}

#[derive(Debug, thiserror::Error)]
pub enum TimeError {
    #[error("cannot parse time {input:?}: {reason}")]
    Parse { input: String, reason: String },
    #[error("time out of range (supported: 1677-09-21 to 2262-04-11)")]
    OutOfRange,
    #[error("TAI/GPS/TT conversion is not defined before 1972-01-01")]
    BeforeLeapTable,
    #[error("GPS week/second-of-week is not defined before 1980-01-06")]
    BeforeGpsEpoch,
    #[error("unknown time format {0:?}")]
    UnknownFormat(String),
    #[error(transparent)]
    Jiff(#[from] jiff::Error),
}

impl TimeError {
    pub(crate) fn parse(input: &str, reason: impl Into<String>) -> Self {
        Self::Parse {
            input: input.to_owned(),
            reason: reason.into(),
        }
    }
}

/// Parses `[-]int[.frac]` and returns `round(value * scale)` exactly.
/// `scale` is nanoseconds per unit (1e9 for seconds, 86 400e9 for days).
/// Returns the scaled value and the number of fraction digits.
pub(crate) fn parse_decimal(s: &str, scale: i128) -> Option<(i128, usize)> {
    let (neg, body) = match s.strip_prefix('-') {
        Some(r) => (true, r),
        None => (false, s.strip_prefix('+').unwrap_or(s)),
    };
    let (int, frac) = body.split_once(['.', ',']).unwrap_or((body, ""));
    let digits = |p: &str| p.bytes().all(|b| b.is_ascii_digit());
    if int.is_empty() || int.len() > 20 || frac.len() > 18 || !digits(int) || !digits(frac) {
        return None;
    }
    let int: i128 = int.parse().ok()?;
    let mut v = int.checked_mul(scale)?;
    if !frac.is_empty() {
        let pow = 10i128.pow(u32::try_from(frac.len()).ok()?);
        let f: i128 = frac.parse().ok()?;
        v = v.checked_add((f * scale + pow / 2) / pow)?; // round half up on magnitude
    }
    Some((if neg { -v } else { v }, frac.len()))
}

/// Formats `ns / unit` as a decimal with up to `digits` fraction digits,
/// rounded, trailing zeros trimmed. Integer arithmetic only.
pub(crate) fn format_decimal(ns: i128, unit: i128, digits: u32) -> String {
    let neg = ns < 0;
    let a = ns.unsigned_abs();
    let unit = unit.unsigned_abs();
    let pow = 10u128.pow(digits);
    let mut int = a / unit;
    let mut frac = ((a % unit) * pow + unit / 2) / unit;
    if frac == pow {
        int += 1;
        frac = 0;
    }
    let sign = if neg && (int != 0 || frac != 0) {
        "-"
    } else {
        ""
    };
    if frac == 0 {
        return format!("{sign}{int}");
    }
    let f = format!("{frac:0width$}", width = digits as usize);
    format!("{sign}{int}.{}", f.trim_end_matches('0'))
}

/// An exact duration: `10s`, `1h 30m`, `1.5h`, `7d`, `2w` (jiff's friendly
/// format). Days and weeks count as 24 h and 7 × 24 h; months and years are
/// refused (they have no fixed length: use a `calendar` schedule).
///
/// # Errors
/// Not a duration, or months / years.
pub fn duration(s: &str) -> Result<jiff::SignedDuration, String> {
    let span: jiff::Span = s
        .trim()
        .parse()
        .map_err(|e| format!("bad duration {s:?}: {e}"))?;
    span.to_duration(jiff::SpanRelativeTo::days_are_24_hours())
        .map_err(|_| format!("bad duration {s:?}: months and years have no fixed length"))
}

#[cfg(test)]
mod tests {
    #[test]
    fn durations() {
        use jiff::SignedDuration as D;
        assert_eq!(super::duration("7d").unwrap(), D::from_hours(168));
        assert_eq!(super::duration("1w 1d").unwrap(), D::from_hours(192));
        assert_eq!(super::duration("1h 30m").unwrap(), D::from_mins(90));
        assert_eq!(super::duration("1.5h").unwrap(), D::from_mins(90));
        assert_eq!(super::duration("-2s").unwrap(), D::from_secs(-2));
        assert!(super::duration("1 month").is_err());
        assert!(super::duration("1y").is_err());
        assert!(super::duration("soon").is_err());
    }

    use super::*;

    #[test]
    fn decimal_roundtrip() {
        assert_eq!(parse_decimal("1.5", NS), Some((1_500_000_000, 1)));
        assert_eq!(parse_decimal("-1.5", NS), Some((-1_500_000_000, 1)));
        assert_eq!(parse_decimal("0.000000001", NS), Some((1, 9)));
        assert_eq!(parse_decimal("1.", NS), Some((NS, 0)));
        assert_eq!(parse_decimal(".5", NS), None);
        assert_eq!(parse_decimal("1e3", NS), None);
        assert_eq!(format_decimal(1_500_000_000, NS, 9), "1.5");
        assert_eq!(format_decimal(-1_500_000_000, NS, 9), "-1.5");
        assert_eq!(format_decimal(-1, NS, 9), "-0.000000001");
        assert_eq!(format_decimal(3 * NS, NS, 9), "3");
    }
}
