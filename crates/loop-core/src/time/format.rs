//! Time output formats.

use jiff::tz::TimeZone;
use jiff::{SignedDuration, Unit, ZonedDateTime};

use super::{NS, Nanos, TimeError, format_decimal, scale};

/// Output format, as named by `--time-format`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Format {
    Ns,
    Us,
    Ms,
    S,
    /// RFC 3339 in the zone's offset (`Z` when the offset is zero); `Some(n)` fixes n fraction digits.
    Rfc3339(Option<u8>),
    Rfc9557,
    Rfc5322,
    IsoWeek,
    IsoOrdinal,
    Local,
    Strftime(String),
    Tai,
    Gps,
    GpsWeek,
    Jd,
    Mjd,
    JdTt,
    MjdTt,
    Relative,
}

/// Names accepted by `Format::from_str`, in the order `format_all` prints them.
pub const NAMES: &[&str] = &[
    "ns",
    "us",
    "ms",
    "s",
    "rfc3339",
    "rfc9557",
    "rfc5322",
    "iso-week",
    "iso-ordinal",
    "local",
    "tai",
    "gps",
    "gps-week",
    "jd",
    "mjd",
    "jd:tt",
    "mjd:tt",
    "relative",
];

impl std::str::FromStr for Format {
    type Err = TimeError;
    fn from_str(s: &str) -> Result<Self, TimeError> {
        if let Some(p) = s.strip_prefix("strftime:") {
            return Ok(Self::Strftime(p.to_owned()));
        }
        if let Some(d) = s.strip_prefix("rfc3339:") {
            return match d.parse::<u8>() {
                Ok(n) if n <= 9 => Ok(Self::Rfc3339(Some(n))),
                _ => Err(TimeError::UnknownFormat(s.to_owned())),
            };
        }
        Ok(match s {
            "ns" => Self::Ns,
            "us" => Self::Us,
            "ms" => Self::Ms,
            "s" => Self::S,
            "rfc3339" => Self::Rfc3339(None),
            "rfc9557" => Self::Rfc9557,
            "rfc5322" => Self::Rfc5322,
            "iso-week" => Self::IsoWeek,
            "iso-ordinal" => Self::IsoOrdinal,
            "local" => Self::Local,
            "tai" => Self::Tai,
            "gps" => Self::Gps,
            "gps-week" => Self::GpsWeek,
            "jd" => Self::Jd,
            "mjd" => Self::Mjd,
            "jd:tt" => Self::JdTt,
            "mjd:tt" => Self::MjdTt,
            "relative" => Self::Relative,
            _ => return Err(TimeError::UnknownFormat(s.to_owned())),
        })
    }
}

/// Formats `t`. `tz` applies to zone-aware formats; `now` to `relative`.
/// Integer formats (`s`, `ms`, `us`) round toward negative infinity.
/// Day counts print 15 fraction digits at most (86.4 ps), rounded.
///
/// # Errors
/// `BeforeLeapTable` for TAI/GPS/TT before 1972; `Jiff` for a bad strftime pattern.
pub fn format(t: Nanos, f: &Format, tz: &TimeZone, now: Nanos) -> Result<String, TimeError> {
    let ns = i128::from(t.0);
    let zdt = || t.to_timestamp().to_zoned_datetime(tz.clone());
    let secs = |v: i128| format_decimal(v, NS, 9);
    let days = |v: i128| format_decimal(v, scale::DAY_NS, 15);
    Ok(match f {
        Format::Ns => t.0.to_string(),
        Format::Us => t.0.div_euclid(1_000).to_string(),
        Format::Ms => t.0.div_euclid(1_000_000).to_string(),
        Format::S => t.0.div_euclid(1_000_000_000).to_string(),
        Format::Rfc3339(digits) => {
            let z = zdt();
            let off = z.offset();
            let ts = z.timestamp();
            match (off.seconds() == 0, digits) {
                (true, None) => format!("{ts}"),
                (true, Some(d)) => format!("{ts:.prec$}", prec = usize::from(*d)),
                (false, None) => format!("{}", ts.display_with_offset(off)),
                (false, Some(d)) => format!(
                    "{:.prec$}",
                    ts.display_with_offset(off),
                    prec = usize::from(*d)
                ),
            }
        }
        Format::Rfc9557 => zdt().to_string(),
        Format::Rfc5322 => jiff::fmt::rfc2822::to_string(&zdt())?,
        Format::IsoWeek => {
            let z = zdt();
            let w = z.iso_week_date();
            format!(
                "{:04}-W{:02}-{}T{}",
                w.year(),
                w.week(),
                w.weekday().to_monday_one_offset(),
                clock(&z)?
            )
        }
        Format::IsoOrdinal => {
            let z = zdt();
            format!("{:04}-{:03}T{}", z.year(), z.day_of_year(), clock(&z)?)
        }
        Format::Local => jiff::fmt::strtime::format("%Y-%m-%d %H:%M:%S%.f %:z %Z", &zdt())?,
        Format::Strftime(p) => jiff::fmt::strtime::format(p, &zdt())?,
        Format::Tai => secs(scale::to_tai(t)?),
        Format::Gps => secs(scale::to_gps(t)?),
        Format::GpsWeek => {
            let g = scale::to_gps(t)?;
            if g < 0 {
                return Err(TimeError::BeforeGpsEpoch);
            }
            format!(
                "{},{}",
                g.div_euclid(scale::GPS_WEEK),
                secs(g.rem_euclid(scale::GPS_WEEK))
            )
        }
        Format::Jd => days(scale::to_jd(t)),
        Format::Mjd => days(scale::to_mjd(t)),
        Format::JdTt => days(scale::to_jd_tt(t)?),
        Format::MjdTt => days(scale::to_mjd_tt(t)?),
        Format::Relative => relative(ns - i128::from(now.0)),
    })
}

fn clock(z: &ZonedDateTime) -> Result<String, TimeError> {
    Ok(jiff::fmt::strtime::format("%H:%M:%S%.f%:z", z)?)
}

/// `in 2h 5m 3s`, `3d 4h ago`, `now`. Rounded to the second when at least
/// one second away; exact below that.
fn relative(diff: i128) -> String {
    let d = SignedDuration::from_nanos_i128(diff);
    if d.is_zero() {
        return "now".to_owned();
    }
    let a = d.abs();
    let a = if a >= SignedDuration::from_secs(1) {
        a.round(Unit::Second).unwrap_or(a)
    } else {
        a
    };
    let text = jiff::fmt::friendly::SpanPrinter::new().duration_to_string(&a);
    if d.is_negative() {
        format!("{text} ago")
    } else {
        format!("in {text}")
    }
}

/// Every named format; entries that fail (e.g. TAI before 1972) carry the error.
#[must_use]
pub fn format_all(
    t: Nanos,
    tz: &TimeZone,
    now: Nanos,
) -> Vec<(&'static str, Result<String, TimeError>)> {
    NAMES
        .iter()
        .map(|&n| (n, n.parse::<Format>().and_then(|f| format(t, &f, tz, now))))
        .collect()
}
