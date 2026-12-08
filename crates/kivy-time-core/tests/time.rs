use jiff::tz::TimeZone;
use kivy_time_core::time::{
    Format, Nanos, ParseOpts, Precision, TimeError, Unit, format, format_all, parse,
};
use proptest::prelude::*;

const S: i64 = 1_000_000_000;
/// 2026-12-06T07:00:00Z
const NOW: Nanos = Nanos(1_796_540_400 * S);

fn opts() -> ParseOpts<'static> {
    ParseOpts::new(NOW)
}

fn tz(name: &str) -> ParseOpts<'static> {
    ParseOpts {
        tz: TimeZone::get(name).unwrap(),
        ..opts()
    }
}

fn p(s: &str) -> (i64, i64, Precision) {
    p_with(s, &opts())
}

fn p_with(s: &str, o: &ParseOpts) -> (i64, i64, Precision) {
    let r = parse(s, o).unwrap_or_else(|e| panic!("{s}: {e}"));
    (r.range.start.0, r.range.end.0, r.precision)
}

fn start(s: &str) -> i64 {
    p(s).0
}

fn f(t: i64, fmt: &str) -> String {
    format(Nanos(t), &fmt.parse().unwrap(), &TimeZone::UTC, NOW).unwrap()
}

#[test]
fn unix_integers() {
    assert_eq!(p("1796540400"), (NOW.0, NOW.0 + S, Precision::Second));
    assert_eq!(start("1796540400000"), NOW.0);
    assert_eq!(start("1796540400000000"), NOW.0);
    assert_eq!(
        p("1796540400000000000"),
        (NOW.0, NOW.0 + 1, Precision::Nanosecond)
    );
    assert_eq!(start("10ms"), 10_000_000);
    assert_eq!(start("-10s"), -10 * S);
    assert_eq!(start("@1796540400.5"), NOW.0 + S / 2);
    assert_eq!(p("@-1.25").0, -S - S / 4);
    let o = ParseOpts {
        unit: Some(Unit::Ms),
        ..opts()
    };
    assert_eq!(p_with("1000", &o).0, S);
    assert!(matches!(
        parse("99999999999999999999", &opts()),
        Err(TimeError::OutOfRange)
    ));
}

#[test]
fn rfc3339_and_9557() {
    assert_eq!(
        p("2026-12-06T07:00:00Z"),
        (NOW.0, NOW.0 + S, Precision::Second)
    );
    assert_eq!(
        p("2026-12-06T07:00Z"),
        (NOW.0, NOW.0 + 60 * S, Precision::Minute)
    );
    assert_eq!(p("2026-12-06T07Z").2, Precision::Hour);
    assert_eq!(p("2026-12-06 10:30:00+03:30").0, NOW.0);
    assert_eq!(
        p("2026-12-06T07:00:00.000000123Z"),
        (NOW.0 + 123, NOW.0 + 124, Precision::Nanosecond)
    );
    assert_eq!(p("2026-12-06T07:00:00.5Z").2, Precision::Millisecond);
    assert_eq!(p("2026-12-06T07:00:00.1234Z").2, Precision::Microsecond);
    assert_eq!(start("2026-12-06T07:00:00-00:00"), NOW.0);
    assert_eq!(start("2026-12-06T10:30:00[Asia/Tehran]"), NOW.0);
    assert_eq!(start("2026-12-06T10:30:00+03:30[Asia/Tehran]"), NOW.0);
    assert_eq!(start("20261206T070000Z"), NOW.0);
}

#[test]
fn iso_extensions() {
    // 2026-12-06 is a Sunday in ISO week 49 and day 340 of the year.
    let day = (NOW.0 - 7 * 3600 * S, NOW.0 + 17 * 3600 * S, Precision::Day);
    assert_eq!(p("2026-W49-7"), day);
    assert_eq!(p("2026-340"), day);
    assert_eq!(p("2026-12-06"), day);
    assert_eq!(
        p("2026-340T07:00"),
        (NOW.0, NOW.0 + 60 * S, Precision::Minute)
    );
    assert_eq!(start("2026-W49-7T07:00:00Z"), NOW.0);
    let m = p("2026-12");
    assert_eq!(m.2, Precision::Month);
    assert_eq!(m.1 - m.0, 31 * 86_400 * S);
    assert!(parse("2026-W54-1", &opts()).is_err());
    assert!(parse("2026-367", &opts()).is_err());
}

#[test]
fn rfc5322_civil_keywords_relative() {
    assert_eq!(
        p("Sun, 06 Dec 2026 07:00:00 +0000"),
        (NOW.0, NOW.0 + S, Precision::Second)
    );
    assert_eq!(start("2026-12-06T07:00:00"), NOW.0);
    assert_eq!(p("07:00"), (NOW.0, NOW.0 + 60 * S, Precision::Minute));
    assert_eq!(p("now"), (NOW.0, NOW.0 + 1, Precision::Nanosecond));
    assert_eq!(start("today"), NOW.0 - 7 * 3600 * S);
    assert_eq!(start("tomorrow"), NOW.0 + 17 * 3600 * S);
    assert_eq!(start("yesterday"), NOW.0 - 31 * 3600 * S);
    assert_eq!(start("+10m"), NOW.0 + 600 * S);
    assert_eq!(start("-2h"), NOW.0 - 7200 * S);
    assert_eq!(start("in 2h 30m"), NOW.0 + 9000 * S);
    assert_eq!(start("3d ago"), NOW.0 - 3 * 86_400 * S);
    assert_eq!(start("1 week"), NOW.0 + 7 * 86_400 * S);
    assert!(parse("next tuesday-ish", &opts()).is_err());
    assert!(parse("", &opts()).is_err());
}

#[test]
fn strptime_input_format() {
    let o = ParseOpts {
        input_format: Some("%d/%m/%Y %H:%M"),
        ..opts()
    };
    assert_eq!(p_with("06/12/2026 07:00", &o).0, NOW.0);
    let o = ParseOpts {
        input_format: Some("%d/%m/%Y %H:%M %z"),
        ..opts()
    };
    assert_eq!(p_with("06/12/2026 10:30 +0330", &o).0, NOW.0);
}

#[test]
fn dst_gaps_and_overlaps() {
    let ny = tz("America/New_York");
    // gap: 02:30 does not exist; compatible → 03:30 EDT (07:30Z)
    assert_eq!(
        p_with("2024-03-10T02:30", &ny).0,
        start("2024-03-10T07:30Z")
    );
    // overlap: 01:30 happens twice; compatible → the earlier (EDT, 05:30Z)
    assert_eq!(
        p_with("2024-11-03T01:30", &ny).0,
        start("2024-11-03T05:30Z")
    );
    // an explicit offset picks the later side of the fold (regression)
    assert_eq!(
        start("2024-11-03T01:30:00-05:00[America/New_York]"),
        start("2024-11-03T06:30Z")
    );
    // the DST days are 23 h and 25 h long
    let d = p_with("2024-03-10", &ny);
    assert_eq!(d.1 - d.0, 23 * 3600 * S);
    let d = p_with("2024-11-03", &ny);
    assert_eq!(d.1 - d.0, 25 * 3600 * S);

    let berlin = tz("Europe/Berlin");
    assert_eq!(
        p_with("2026-03-29T02:30", &berlin).0,
        start("2026-03-29T01:30Z")
    );
    assert_eq!(
        p_with("2026-10-25T02:30", &berlin).0,
        start("2026-10-25T00:30Z")
    );

    // Iran's last DST start: 2022-03-22 00:00 → 01:00 (+03:30 → +04:30)
    let tehran = tz("Asia/Tehran");
    assert_eq!(
        p_with("2022-03-22T00:30", &tehran).0,
        start("2022-03-21T21:00Z")
    );
    let d = p_with("2022-03-22", &tehran);
    assert_eq!(d.1 - d.0, 23 * 3600 * S);
}

#[test]
fn in_one_day_across_dst() {
    let now = Nanos(start("2024-03-10T02:00Z")); // 2024-03-09 21:00 EST
    let o = ParseOpts {
        now,
        tz: TimeZone::get("America/New_York").unwrap(),
        ..opts()
    };
    // same wall-clock time next day, 23 real hours later
    assert_eq!(p_with("in 1d", &o).0, start("2024-03-11T01:00Z"));
    assert_eq!(p_with("in 24h", &o).0, start("2024-03-11T02:00Z"));
}

#[test]
fn scales() {
    let y2017 = start("2017-01-01T00:00:00Z");
    assert_eq!(start("tai:1483228837"), y2017);
    // inside the leap second 2016-12-31T23:59:60
    assert_eq!(start("tai:1483228836.5"), y2017 - 1);
    assert_eq!(f(y2017, "tai"), "1483228837");
    assert_eq!(f(y2017 - S, "tai"), "1483228835");
    assert!(matches!(
        parse("tai:0", &opts()),
        Err(TimeError::BeforeLeapTable)
    ));

    assert_eq!(start("gps:1024,0"), start("1999-08-21T23:59:47Z"));
    assert_eq!(start("gps:2048,0"), start("2019-04-06T23:59:42Z"));
    assert_eq!(f(start("2019-04-06T23:59:42Z"), "gps-week"), "2048,0");
    assert!(parse("gps:1,604800", &opts()).is_err());
    assert!(parse("gps:-1,0", &opts()).is_err());
    // Found by fuzzing: a huge week overflowed (panic in debug, wrapped in release).
    assert!(parse(&format!("gps:{},0", "6".repeat(30)), &opts()).is_err());
    let before = format(
        Nanos(start("1979-01-01T00:00Z")),
        &Format::GpsWeek,
        &TimeZone::UTC,
        NOW,
    );
    assert!(matches!(before, Err(TimeError::BeforeGpsEpoch)));

    assert_eq!(f(0, "jd"), "2440587.5");
    assert_eq!(f(0, "mjd"), "40587");
    assert_eq!(start("jd:2440587.5"), 0);
    assert_eq!(start("mjd:40587.25"), 6 * 3600 * S);
    assert_eq!(start("jd:tt:2451545"), start("2000-01-01T11:58:55.816Z"));
    assert_eq!(f(start("2000-01-01T11:58:55.816Z"), "jd:tt"), "2451545");
    assert_eq!(f(1, "mjd"), "40587.000000000000012");
}

#[test]
fn formats() {
    let t = NOW.0 + 123;
    assert_eq!(f(t, "ns"), "1796540400000000123");
    assert_eq!(f(t, "us"), "1796540400000000");
    assert_eq!(f(-1, "s"), "-1");
    assert_eq!(f(t, "rfc3339"), "2026-12-06T07:00:00.000000123Z");
    assert_eq!(f(NOW.0, "rfc3339:3"), "2026-12-06T07:00:00.000Z");
    assert_eq!(f(NOW.0, "rfc9557"), "2026-12-06T07:00:00+00:00[UTC]");
    assert_eq!(f(NOW.0, "rfc5322"), "Sun, 6 Dec 2026 07:00:00 +0000");
    assert_eq!(f(NOW.0, "iso-week"), "2026-W49-7T07:00:00+00:00");
    assert_eq!(f(NOW.0, "iso-ordinal"), "2026-340T07:00:00+00:00");
    assert_eq!(f(NOW.0, "strftime:%Y/%m/%d"), "2026/12/06");
    assert_eq!(f(NOW.0 + 3723 * S, "relative"), "in 1h 2m 3s");
    assert_eq!(f(NOW.0 - 3 * 86_400 * S, "relative"), "72h ago");
    assert_eq!(f(NOW.0, "relative"), "now");

    let tehran = TimeZone::get("Asia/Tehran").unwrap();
    let local = |fmt: &str| format(NOW, &fmt.parse().unwrap(), &tehran, NOW).unwrap();
    assert_eq!(local("rfc3339"), "2026-12-06T10:30:00+03:30");
    assert_eq!(local("rfc9557"), "2026-12-06T10:30:00+03:30[Asia/Tehran]");
    assert_eq!(local("local"), "2026-12-06 10:30:00 +03:30 +0330");

    assert!("bogus".parse::<Format>().is_err());
    assert!("rfc3339:10".parse::<Format>().is_err());
    let all = format_all(Nanos(0), &TimeZone::UTC, NOW);
    assert!(all.iter().any(|(n, r)| *n == "tai" && r.is_err()));
    assert!(all.iter().any(|(n, r)| *n == "jd" && r.is_ok()));
}

proptest! {
    #[test]
    fn rfc3339_roundtrip(t in any::<i64>()) {
        let s = f(t, "rfc3339");
        prop_assert_eq!(start(&s), t);
    }

    #[test]
    fn ns_roundtrip(t in any::<i64>()) {
        prop_assert_eq!(start(&format!("{t}ns")), t);
    }

    #[test]
    fn scale_roundtrip(t in 63_072_000 * S..i64::MAX - 100 * S) {
        for fmt in ["tai", "gps", "jd", "mjd", "jd:tt", "mjd:tt"] {
            let s = format!("{fmt}:{}", f(t, fmt));
            prop_assert_eq!(start(&s), t, "{}", s);
        }
        if t >= 315_964_800 * S {
            prop_assert_eq!(start(&format!("gps:{}", f(t, "gps-week"))), t);
        }
    }

    #[test]
    fn rfc9557_tz_roundtrip(t in -6_000_000_000 * S..9_000_000_000 * S) {
        let tz = TimeZone::get("America/New_York").unwrap();
        let s = format(Nanos(t), &Format::Rfc9557, &tz, NOW).unwrap();
        prop_assert_eq!(start(&s), t);
    }

    /// Stand-in for the `time_parse` fuzz target until cargo-fuzz is set up.
    #[test]
    fn parse_never_panics(s in "\\PC{0,40}") {
        let _ = parse(&s, &opts());
    }

    #[test]
    fn parse_never_panics_structured(s in "[-+@a-zT:0-9., W\\[\\]/]{0,30}") {
        let _ = parse(&s, &opts());
    }
}

/// `+…` is tried as a relative span first; ISO expanded years must still parse.
#[test]
fn plus_prefix_relative_vs_expanded_year() {
    assert_eq!(
        start("+002026-01-01T00:00:00Z"),
        start("2026-01-01T00:00:00Z")
    );
    assert_eq!(start("+1h") - start("+0s"), 3_600_000_000_000);
    assert_eq!(start("in 1h") - start("+0s"), 3_600_000_000_000);
    assert!(parse("+banana", &opts()).is_err());
}
