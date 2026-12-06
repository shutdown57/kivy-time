//! Time scales: TAI, GPS, TT, Julian Date, Modified Julian Date.
//!
//! The leap-second table is final. The 28th CGPM (2026) adopted Resolution 5:
//! no leap seconds are inserted from 2027-05-20, and IERS announced none
//! before that date. See docs/formats.md.
//!
//! Scale counts are `i128` nanoseconds:
//! - TAI: seconds since 1970-01-01T00:00:00 on the TAI scale, so
//!   `tai = posix + (TAI − UTC)`, the same as Linux `CLOCK_TAI`
//! - GPS: seconds since 1980-01-06T00:00:00 UTC, `GPS = TAI − 19 s`
//! - TT: `TAI + 32.184 s`
//! - JD/MJD: days; the plain forms are on the POSIX (UTC) scale,
//!   the `tt` forms on the TT scale

use super::{NS, Nanos, TimeError};

const DAY: i128 = 86_400 * NS;
/// GPS epoch (1980-01-06T00:00:00 UTC) as a TAI count: POSIX 315 964 800 + 19 s.
const GPS_EPOCH_TAI: i128 = (315_964_800 + 19) * NS;
/// TT − TAI.
const TT_MINUS_TAI: i128 = 32_184_000_000;
/// JD of the POSIX epoch: 2 440 587.5 days.
const JD_EPOCH: i128 = 2_440_587 * DAY + DAY / 2;
/// MJD of the POSIX epoch: 40 587 days.
const MJD_EPOCH: i128 = 40_587 * DAY;
pub const GPS_WEEK: i128 = 604_800 * NS;

/// Days since 1970-01-01 for a proleptic Gregorian date (H. Hinnant).
const fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

const fn at(y: i64, m: i64) -> i64 {
    days_from_civil(y, m, 1) * 86_400
}

/// `(POSIX second the offset starts at, TAI − UTC in seconds)`.
pub const LEAP_TABLE: [(i64, i64); 28] = [
    (at(1972, 1), 10),
    (at(1972, 7), 11),
    (at(1973, 1), 12),
    (at(1974, 1), 13),
    (at(1975, 1), 14),
    (at(1976, 1), 15),
    (at(1977, 1), 16),
    (at(1978, 1), 17),
    (at(1979, 1), 18),
    (at(1980, 1), 19),
    (at(1981, 7), 20),
    (at(1982, 7), 21),
    (at(1983, 7), 22),
    (at(1985, 7), 23),
    (at(1988, 1), 24),
    (at(1990, 1), 25),
    (at(1991, 1), 26),
    (at(1992, 7), 27),
    (at(1993, 7), 28),
    (at(1994, 7), 29),
    (at(1996, 1), 30),
    (at(1997, 7), 31),
    (at(1999, 1), 32),
    (at(2006, 1), 33),
    (at(2009, 1), 34),
    (at(2012, 7), 35),
    (at(2015, 7), 36),
    (at(2017, 1), 37),
];

/// TAI − UTC in seconds at POSIX time `t`.
///
/// # Errors
/// `BeforeLeapTable` before 1972-01-01.
pub fn tai_minus_utc(t: Nanos) -> Result<i64, TimeError> {
    let t = i128::from(t.0);
    LEAP_TABLE
        .iter()
        .rev()
        .find(|(start, _)| t >= i128::from(*start) * NS)
        .map(|&(_, off)| off)
        .ok_or(TimeError::BeforeLeapTable)
}

/// POSIX → TAI count.
///
/// # Errors
/// `BeforeLeapTable` before 1972-01-01.
pub fn to_tai(t: Nanos) -> Result<i128, TimeError> {
    Ok(i128::from(t.0) + i128::from(tai_minus_utc(t)?) * NS)
}

/// TAI count → POSIX. A TAI instant inside a leap second (`23:59:60.x` UTC)
/// maps to `23:59:59.999999999`, the last POSIX nanosecond before it.
///
/// # Errors
/// `BeforeLeapTable` before 1972-01-01; `OutOfRange` past 2262.
pub fn from_tai(tai: i128) -> Result<Nanos, TimeError> {
    for (i, &(start, off)) in LEAP_TABLE.iter().enumerate().rev() {
        let (start, off) = (i128::from(start), i128::from(off));
        if tai >= (start + off) * NS {
            return Nanos::from_i128(tai - off * NS);
        }
        // Each step after the first adds exactly one second: the leap second.
        if i > 0 && tai >= (start + off - 1) * NS {
            return Nanos::from_i128(start * NS - 1);
        }
    }
    Err(TimeError::BeforeLeapTable)
}

/// POSIX → GPS count.
///
/// # Errors
/// `BeforeLeapTable` before 1972-01-01.
pub fn to_gps(t: Nanos) -> Result<i128, TimeError> {
    Ok(to_tai(t)? - GPS_EPOCH_TAI)
}

/// GPS count → POSIX.
///
/// # Errors
/// See [`from_tai`].
pub fn from_gps(gps: i128) -> Result<Nanos, TimeError> {
    from_tai(gps + GPS_EPOCH_TAI)
}

/// POSIX → TT count (seconds since 1970 on the TT scale).
///
/// # Errors
/// `BeforeLeapTable` before 1972-01-01.
pub fn to_tt(t: Nanos) -> Result<i128, TimeError> {
    Ok(to_tai(t)? + TT_MINUS_TAI)
}

/// TT count → POSIX.
///
/// # Errors
/// See [`from_tai`].
pub fn from_tt(tt: i128) -> Result<Nanos, TimeError> {
    from_tai(tt - TT_MINUS_TAI)
}

/// POSIX → Julian Date in nanoseconds (UTC/POSIX scale).
#[must_use]
pub fn to_jd(t: Nanos) -> i128 {
    i128::from(t.0) + JD_EPOCH
}

/// POSIX → Modified Julian Date in nanoseconds (UTC/POSIX scale).
#[must_use]
pub fn to_mjd(t: Nanos) -> i128 {
    i128::from(t.0) + MJD_EPOCH
}

/// Julian Date (ns) → POSIX.
///
/// # Errors
/// `OutOfRange`.
pub fn from_jd(jd: i128) -> Result<Nanos, TimeError> {
    Nanos::from_i128(jd - JD_EPOCH)
}

/// Modified Julian Date (ns) → POSIX.
///
/// # Errors
/// `OutOfRange`.
pub fn from_mjd(mjd: i128) -> Result<Nanos, TimeError> {
    Nanos::from_i128(mjd - MJD_EPOCH)
}

/// POSIX → JD on the TT scale.
///
/// # Errors
/// `BeforeLeapTable` before 1972-01-01.
pub fn to_jd_tt(t: Nanos) -> Result<i128, TimeError> {
    Ok(to_tt(t)? + JD_EPOCH)
}

/// POSIX → MJD on the TT scale.
///
/// # Errors
/// `BeforeLeapTable` before 1972-01-01.
pub fn to_mjd_tt(t: Nanos) -> Result<i128, TimeError> {
    Ok(to_tt(t)? + MJD_EPOCH)
}

/// JD on the TT scale → POSIX.
///
/// # Errors
/// See [`from_tai`].
pub fn from_jd_tt(jd: i128) -> Result<Nanos, TimeError> {
    from_tt(jd - JD_EPOCH)
}

/// MJD on the TT scale → POSIX.
///
/// # Errors
/// See [`from_tai`].
pub fn from_mjd_tt(mjd: i128) -> Result<Nanos, TimeError> {
    from_tt(mjd - MJD_EPOCH)
}

pub(crate) const DAY_NS: i128 = DAY;

#[cfg(test)]
mod tests {
    use super::*;

    const Y2017: i128 = 1_483_228_800; // 2017-01-01T00:00:00Z

    #[test]
    fn table_dates() {
        assert_eq!(LEAP_TABLE[0].0, 63_072_000);
        assert_eq!(i128::from(LEAP_TABLE[27].0), Y2017);
        assert!(
            LEAP_TABLE
                .windows(2)
                .all(|w| w[1].1 == w[0].1 + 1 && w[1].0 > w[0].0)
        );
    }

    #[test]
    fn leap_second_2016() {
        let before = Nanos(i64::try_from((Y2017 - 1) * NS).unwrap()); // 23:59:59 UTC
        assert_eq!(to_tai(before).unwrap(), (Y2017 + 35) * NS);
        assert_eq!(
            to_tai(Nanos(i64::try_from(Y2017 * NS).unwrap())).unwrap(),
            (Y2017 + 37) * NS
        );
        // TAI 2017-01-01T00:00:36 TAI is 23:59:60 UTC: maps to :59.999999999
        let leap = from_tai((Y2017 + 36) * NS).unwrap();
        assert_eq!(i128::from(leap.0), Y2017 * NS - 1);
        let leap_end = from_tai((Y2017 + 37) * NS - 1).unwrap();
        assert_eq!(i128::from(leap_end.0), Y2017 * NS - 1);
        assert_eq!(
            i128::from(from_tai((Y2017 + 37) * NS).unwrap().0),
            Y2017 * NS
        );
    }

    #[test]
    fn pre_1972_rejected() {
        assert!(matches!(to_tai(Nanos(0)), Err(TimeError::BeforeLeapTable)));
        assert!(matches!(from_tai(0), Err(TimeError::BeforeLeapTable)));
        assert!(to_tai(Nanos(63_072_000 * 1_000_000_000)).is_ok());
    }

    #[test]
    fn gps_epoch_and_rollovers() {
        assert_eq!(from_gps(0).unwrap().0, 315_964_800 * 1_000_000_000);
        // week 1024: 1999-08-22T00:00:00 GPS = 1999-08-21T23:59:47Z (GPS−UTC = 13 s)
        assert_eq!(
            from_gps(1024 * GPS_WEEK).unwrap().0,
            935_279_987 * 1_000_000_000
        );
        // week 2048: 2019-04-07T00:00:00 GPS = 2019-04-06T23:59:42Z (GPS−UTC = 18 s)
        assert_eq!(
            from_gps(2048 * GPS_WEEK).unwrap().0,
            1_554_595_182 * 1_000_000_000
        );
    }

    #[test]
    fn julian_dates() {
        assert_eq!(to_jd(Nanos(0)), 2_440_587 * DAY + DAY / 2);
        assert_eq!(to_mjd(Nanos(0)), 40_587 * DAY);
        // J2000.0 = JD 2451545.0 TT = 2000-01-01T11:58:55.816Z
        let j2000 = from_jd_tt(2_451_545 * DAY).unwrap();
        assert_eq!(j2000.0, 946_727_935_816_000_000);
        assert_eq!(to_jd_tt(j2000).unwrap(), 2_451_545 * DAY);
    }
}
