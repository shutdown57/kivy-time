use jiff::tz::TimeZone;
use jiff::{SignedDuration, Span, Timestamp};
use kivy_time_core::schedule::{CatchUp, Cron, DayRule, Fires, Limits, Schedule};
use kivy_time_core::time::Nanos;
use proptest::prelude::*;

fn tz(name: &str) -> TimeZone {
    TimeZone::get(name).unwrap()
}

/// Parses "2026-03-08T01:15:00-05:00" (or with Z) to Nanos.
fn at(s: &str) -> Nanos {
    Nanos::from_timestamp(s.parse::<Timestamp>().unwrap()).unwrap()
}

fn show(n: Nanos, tz: &TimeZone) -> String {
    let z = n.to_timestamp().to_zoned_datetime(tz.clone());
    let frac = n.0.rem_euclid(1_000_000_000);
    let base = jiff::fmt::strtime::format("%Y-%m-%dT%H:%M:%S", &z).unwrap();
    let off = jiff::fmt::strtime::format("%:z", &z).unwrap();
    if frac == 0 {
        format!("{base}{off}")
    } else {
        format!("{base}.{frac:09}{off}")
    }
}

fn next_n(s: &Schedule, anchor: Nanos, after: &str, n: usize, zone: &TimeZone) -> Vec<String> {
    let mut cur = at(after);
    let mut out = Vec::new();
    for _ in 0..n {
        cur = s.next_after(anchor, cur).expect("an occurrence");
        out.push(show(cur, zone));
    }
    out
}

fn cron_in(expr: &str, zone: &str, after: &str, n: usize) -> Vec<String> {
    let z = tz(zone);
    let s = Schedule::Cron(Box::new(Cron::parse(expr).unwrap()), z.clone());
    next_n(&s, at(after), after, n, &z)
}

fn utc(expr: &str, after: &str, n: usize) -> Vec<String> {
    cron_in(expr, "UTC", after, n)
}

#[test]
fn parse_errors_point_at_the_problem() {
    let cases = [
        ("60 * * * *", 0, "minute must be 0-59"),
        ("* * * * MON-FOO", 12, "bad day-of-week value"),
        ("* * 32 * *", 4, "day-of-month must be 1-31"),
        ("*/0 * * * *", 2, "bad step"),
        ("* * * *", 7, "4 fields"),
        ("* * * * * * *", 12, "too many fields"),
        ("@reboot", 0, "unknown macro"),
        ("? * * * *", 0, "? is only allowed"),
        ("* * ? * ?", 8, "both"),
        ("5-1 * * * *", 0, "goes backwards"),
        ("0 0 * * L", 8, "needs a weekday"),
        ("0 0 * * 1#6", 10, "week number"),
        ("1,,2 * * * *", 2, "empty item"),
    ];
    for (expr, pos, msg) in cases {
        let e = Cron::parse(expr).unwrap_err();
        assert!(e.msg.contains(msg), "{expr}: {e}");
        assert_eq!(e.pos, pos, "{expr}: {e}");
    }
}

#[test]
fn basic_fields_steps_and_rollover() {
    assert_eq!(
        utc("*/15 * * * *", "2026-01-01T00:07:00Z", 3),
        [
            "2026-01-01T00:15:00+00:00",
            "2026-01-01T00:30:00+00:00",
            "2026-01-01T00:45:00+00:00"
        ]
    );
    // */7 in seconds restarts every minute: ..., 49, 56, then 0.
    assert_eq!(
        utc("*/7 * * * * *", "2026-01-01T00:00:50Z", 3),
        [
            "2026-01-01T00:00:56+00:00",
            "2026-01-01T00:01:00+00:00",
            "2026-01-01T00:01:07+00:00"
        ]
    );
    assert_eq!(
        utc("0 0 1 1 *", "2026-12-31T23:59:59Z", 1),
        ["2027-01-01T00:00:00+00:00"]
    );
    assert_eq!(
        utc("@yearly", "2026-06-01T00:00:00Z", 1),
        ["2027-01-01T00:00:00+00:00"]
    );
    assert_eq!(
        utc("59 23 31 12 *", "2026-12-31T23:59:00Z", 1),
        ["2027-12-31T23:59:00+00:00"]
    );
    assert_eq!(
        utc("0 9 * JAN,jul mon-fri", "2026-01-30T12:00:00Z", 2),
        ["2026-07-01T09:00:00+00:00", "2026-07-02T09:00:00+00:00"]
    );
    // 7 is Sunday too.
    assert_eq!(
        utc("0 0 * * 7", "2026-01-01T00:00:00Z", 1),
        ["2026-01-04T00:00:00+00:00"]
    );
    // Never matches: None, not a hang.
    let c = Cron::parse("0 0 30 2 *").unwrap();
    assert_eq!(
        Schedule::Cron(Box::new(c), TimeZone::UTC).next_after(Nanos(0), Nanos(0)),
        None
    );
}

#[test]
fn feb_29_and_last_day() {
    assert_eq!(
        utc("0 0 29 2 *", "2026-03-01T00:00:00Z", 2),
        ["2028-02-29T00:00:00+00:00", "2032-02-29T00:00:00+00:00"]
    );
    assert_eq!(
        utc("0 0 L * *", "2026-02-01T00:00:00Z", 3),
        [
            "2026-02-28T00:00:00+00:00",
            "2026-03-31T00:00:00+00:00",
            "2026-04-30T00:00:00+00:00"
        ]
    );
    assert_eq!(
        utc("0 0 L 2 *", "2027-03-01T00:00:00Z", 1),
        ["2028-02-29T00:00:00+00:00"]
    );
}

#[test]
fn quartz_specials() {
    // LW: Jan 31 2026 is a Saturday → Fri 30; Feb 28 Sat → 27; May 31 Sun → 29.
    assert_eq!(
        utc("0 0 LW * *", "2026-01-01T00:00:00Z", 2),
        ["2026-01-30T00:00:00+00:00", "2026-02-27T00:00:00+00:00"]
    );
    assert_eq!(
        utc("0 0 LW 5 *", "2026-01-01T00:00:00Z", 1),
        ["2026-05-29T00:00:00+00:00"]
    );
    // 15W: Feb 15 2026 is a Sunday → Mon 16; Aug 15 Sat → Fri 14.
    assert_eq!(
        utc("0 0 15W * *", "2026-02-01T00:00:00Z", 1),
        ["2026-02-16T00:00:00+00:00"]
    );
    assert_eq!(
        utc("0 0 15W 8 *", "2026-01-01T00:00:00Z", 1),
        ["2026-08-14T00:00:00+00:00"]
    );
    // 1W on Saturday Aug 1 → Monday Aug 3 (never back into July).
    assert_eq!(
        utc("0 0 1W 8 *", "2026-01-01T00:00:00Z", 1),
        ["2026-08-03T00:00:00+00:00"]
    );
    // 31W skips months without a 31st.
    assert_eq!(
        utc("0 0 31W 4-6 *", "2026-01-01T00:00:00Z", 1),
        ["2026-05-29T00:00:00+00:00"]
    );
    // 5L: last Friday. MON#2: second Monday.
    assert_eq!(
        utc("0 0 * * 5L", "2026-01-01T00:00:00Z", 2),
        ["2026-01-30T00:00:00+00:00", "2026-02-27T00:00:00+00:00"]
    );
    assert_eq!(
        utc("0 0 * * MON#2", "2026-01-01T00:00:00Z", 2),
        ["2026-01-12T00:00:00+00:00", "2026-02-09T00:00:00+00:00"]
    );
    assert_eq!(
        utc("0 0 ? * FRI#5", "2026-01-01T00:00:00Z", 1),
        ["2026-01-30T00:00:00+00:00"]
    );
}

#[test]
fn day_of_month_and_day_of_week() {
    // Both restricted: OR (the 13th, or any Friday).
    let c = Cron::parse("0 0 13 * FRI").unwrap();
    assert_eq!(c.day_rule(), DayRule::Or);
    assert_eq!(
        utc("0 0 13 * FRI", "2026-02-01T00:00:00Z", 5)[..5],
        [
            "2026-02-06T00:00:00+00:00",
            "2026-02-13T00:00:00+00:00",
            "2026-02-20T00:00:00+00:00",
            "2026-02-27T00:00:00+00:00",
            "2026-03-06T00:00:00+00:00"
        ]
    );
    assert_eq!(
        utc("0 0 1 * MON", "2026-02-02T00:00:00Z", 2),
        ["2026-02-09T00:00:00+00:00", "2026-02-16T00:00:00+00:00"]
    );
    assert_eq!(
        utc("0 0 1 * MON", "2026-02-23T00:00:00Z", 2),
        ["2026-03-01T00:00:00+00:00", "2026-03-02T00:00:00+00:00"]
    );
    // A field starting with * is "unrestricted" (Vixie): AND. Odd days that are Fridays.
    assert_eq!(
        Cron::parse("0 0 */2 * FRI").unwrap().day_rule(),
        DayRule::And
    );
    assert_eq!(
        utc("0 0 */2 * FRI", "2026-02-01T00:00:00Z", 3),
        [
            "2026-02-13T00:00:00+00:00",
            "2026-02-27T00:00:00+00:00",
            "2026-03-13T00:00:00+00:00"
        ]
    );
    // Quartz ?: only the other field counts.
    assert_eq!(
        utc("0 0 13 * ?", "2026-02-01T00:00:00Z", 1),
        ["2026-02-13T00:00:00+00:00"]
    );
    assert_eq!(
        utc("0 0 ? * FRI", "2026-02-07T00:00:00Z", 1),
        ["2026-02-13T00:00:00+00:00"]
    );
}

#[test]
fn dst_new_york() {
    let ny = "America/New_York"; // 2026: forward Mar 8 02:00, back Nov 1 02:00
    // Fixed time in the skipped hour: once, at the jump.
    assert_eq!(
        cron_in("30 2 * * *", ny, "2026-03-07T00:00:00-05:00", 3),
        [
            "2026-03-07T02:30:00-05:00",
            "2026-03-08T03:00:00-04:00",
            "2026-03-09T02:30:00-04:00"
        ]
    );
    // Several skipped times collapse into one.
    assert_eq!(
        cron_in("15,45 2 * * *", ny, "2026-03-08T00:00:00-05:00", 2),
        ["2026-03-08T03:00:00-04:00", "2026-03-09T02:15:00-04:00"]
    );
    // Fixed time in the repeated hour: first copy only.
    assert_eq!(
        cron_in("30 1 * * *", ny, "2026-10-31T00:00:00-04:00", 3),
        [
            "2026-10-31T01:30:00-04:00",
            "2026-11-01T01:30:00-04:00",
            "2026-11-02T01:30:00-05:00"
        ]
    );
    // ... also when starting inside the second copy.
    assert_eq!(
        cron_in("30 1 * * *", ny, "2026-11-01T01:10:00-05:00", 1),
        ["2026-11-02T01:30:00-05:00"]
    );
    // Wildcard: both copies of the repeated hour.
    assert_eq!(
        cron_in("*/30 * * * *", ny, "2026-11-01T00:45:00-04:00", 5),
        [
            "2026-11-01T01:00:00-04:00",
            "2026-11-01T01:30:00-04:00",
            "2026-11-01T01:00:00-05:00",
            "2026-11-01T01:30:00-05:00",
            "2026-11-01T02:00:00-05:00"
        ]
    );
    // Wildcard across the gap: real time goes on.
    assert_eq!(
        cron_in("*/30 * * * *", ny, "2026-03-08T01:15:00-05:00", 3),
        [
            "2026-03-08T01:30:00-05:00",
            "2026-03-08T03:00:00-04:00",
            "2026-03-08T03:30:00-04:00"
        ]
    );
    assert_eq!(
        cron_in("@hourly", ny, "2026-03-08T00:30:00-05:00", 2),
        ["2026-03-08T01:00:00-05:00", "2026-03-08T03:00:00-04:00"]
    );
    assert_eq!(
        cron_in("@hourly", ny, "2026-11-01T00:30:00-04:00", 3),
        [
            "2026-11-01T01:00:00-04:00",
            "2026-11-01T01:00:00-05:00",
            "2026-11-01T02:00:00-05:00"
        ]
    );
}

#[test]
fn dst_berlin_and_sydney() {
    let be = "Europe/Berlin"; // 2026: forward Mar 29 02:00, back Oct 25 03:00
    assert_eq!(
        cron_in("30 2 * * *", be, "2026-03-29T00:00:00+01:00", 2),
        ["2026-03-29T03:00:00+02:00", "2026-03-30T02:30:00+02:00"]
    );
    assert_eq!(
        cron_in("30 2 * * *", be, "2026-10-25T00:00:00+02:00", 2),
        ["2026-10-25T02:30:00+02:00", "2026-10-26T02:30:00+01:00"]
    );
    assert_eq!(
        cron_in("0,30 2 * * *", be, "2026-10-25T02:10:00+02:00", 2),
        ["2026-10-25T02:30:00+02:00", "2026-10-26T02:00:00+01:00"]
    );
    assert_eq!(
        cron_in("*/30 2 * * *", be, "2026-10-25T02:10:00+02:00", 4),
        [
            "2026-10-25T02:30:00+02:00",
            "2026-10-25T02:00:00+01:00",
            "2026-10-25T02:30:00+01:00",
            "2026-10-26T02:00:00+01:00"
        ]
    );
    let sy = "Australia/Sydney"; // 2026: back Apr 5 03:00 → 02:00, forward Oct 4 02:00 → 03:00
    assert_eq!(
        cron_in("30 2 * * *", sy, "2026-04-05T00:00:00+11:00", 2),
        ["2026-04-05T02:30:00+11:00", "2026-04-06T02:30:00+10:00"]
    );
    assert_eq!(
        cron_in("30 2 * * *", sy, "2026-10-04T00:00:00+10:00", 2),
        ["2026-10-04T03:00:00+11:00", "2026-10-05T02:30:00+11:00"]
    );
}

#[test]
fn cron_occurrences_are_whole_seconds() {
    let s = Schedule::Cron(
        Box::new(Cron::parse("*/10 * * * * *").unwrap()),
        TimeZone::UTC,
    );
    let anchor = at("2026-01-01T00:00:00.25Z");
    assert_eq!(
        next_n(&s, anchor, "2026-01-01T00:00:00.25Z", 2, &TimeZone::UTC),
        ["2026-01-01T00:00:10+00:00", "2026-01-01T00:00:20+00:00"]
    );
    // Strictly after: from just past an occurrence, the next one.
    assert_eq!(
        next_n(&s, anchor, "2026-01-01T00:00:10.2Z", 1, &TimeZone::UTC),
        ["2026-01-01T00:00:20+00:00"]
    );
    // Daily cron written at a random nanosecond (the reported bug).
    let daily = Schedule::Cron(Box::new(Cron::parse("0 3 * * *").unwrap()), TimeZone::UTC);
    let written = at("2026-12-14T09:29:30.142328065Z");
    assert_eq!(
        next_n(
            &daily,
            written,
            "2026-12-14T09:29:30.142328065Z",
            1,
            &TimeZone::UTC
        ),
        ["2026-12-15T03:00:00+00:00"]
    );
}

#[test]
fn calendar_every_and_weekdays() {
    let u = TimeZone::UTC;
    let month = Schedule::Calendar(Span::new().months(1), u.clone());
    let a = at("2026-01-31T10:00:00Z");
    assert_eq!(
        next_n(&month, a, "2026-01-31T10:00:00Z", 3, &u),
        [
            "2026-02-28T10:00:00+00:00",
            "2026-03-31T10:00:00+00:00",
            "2026-04-30T10:00:00+00:00"
        ]
    );
    assert_eq!(
        month.next_after(a, at("2026-01-01T00:00:00Z")),
        Some(a),
        "the anchor itself is the first occurrence"
    );
    assert_eq!(
        next_n(&month, a, "2030-06-15T00:00:00Z", 1, &u),
        ["2030-06-30T10:00:00+00:00"]
    );

    let ny = tz("America/New_York");
    let day = Schedule::Calendar(Span::new().days(1), ny.clone());
    let a = at("2026-03-07T02:30:00-05:00");
    assert_eq!(
        next_n(&day, a, "2026-03-07T02:30:00-05:00", 2, &ny),
        ["2026-03-08T03:00:00-04:00", "2026-03-09T02:30:00-04:00"]
    );
    let a = at("2026-10-31T01:30:00-04:00");
    assert_eq!(
        next_n(&day, a, "2026-10-31T01:30:00-04:00", 2, &ny),
        ["2026-11-01T01:30:00-04:00", "2026-11-02T01:30:00-05:00"]
    );

    let every = Schedule::Every(SignedDuration::from_nanos(10));
    assert_eq!(every.next_after(Nanos(100), Nanos(99)), Some(Nanos(100)));
    assert_eq!(every.next_after(Nanos(100), Nanos(100)), Some(Nanos(110)));
    assert_eq!(every.next_after(Nanos(100), Nanos(105)), Some(Nanos(110)));
    // Exact elapsed time: 24 h across the jump moves the wall clock by an hour.
    let daily = Schedule::Every(SignedDuration::from_hours(24));
    let a = at("2026-03-07T12:00:00-05:00");
    assert_eq!(
        next_n(&daily, a, "2026-03-07T12:00:00-05:00", 1, &ny),
        ["2026-03-08T13:00:00-04:00"]
    );

    // Mon, Wed, Fri at 09:00:00.5.
    let wd = Schedule::Weekdays(
        0b0010_1010,
        jiff::civil::time(9, 0, 0, 500_000_000),
        ny.clone(),
    );
    assert_eq!(
        next_n(&wd, Nanos(0), "2026-02-04T09:00:01-05:00", 2, &ny),
        [
            "2026-02-06T09:00:00.500000000-05:00",
            "2026-02-09T09:00:00.500000000-05:00"
        ]
    );

    assert!(Schedule::Every(SignedDuration::ZERO).validate().is_err());
    assert!(
        Schedule::Calendar(Span::new().days(-1), u.clone())
            .validate()
            .is_err()
    );
    assert!(
        Schedule::Weekdays(0, jiff::civil::time(0, 0, 0, 0), u)
            .validate()
            .is_err()
    );
}

#[test]
fn catch_up_policies_and_limits() {
    const S: i64 = 1_000_000_000;
    let s = Schedule::Every(SignedDuration::from_secs(10));
    let (anchor, due, now) = (Nanos(0), Nanos(10 * S), Nanos(45 * S));
    let none = Limits::default();
    let f = |l, fired, p| s.catch_up(anchor, due, now, l, fired, p);
    let n = |v: &[i64]| v.iter().map(|x| Nanos(x * S)).collect::<Vec<_>>();
    assert_eq!(
        f(none, 0, CatchUp::One),
        Fires {
            fire: n(&[10]),
            next: Some(Nanos(50 * S))
        }
    );
    assert_eq!(
        f(none, 0, CatchUp::All),
        Fires {
            fire: n(&[10, 20, 30, 40]),
            next: Some(Nanos(50 * S))
        }
    );
    assert_eq!(
        f(none, 0, CatchUp::Skip),
        Fires {
            fire: vec![],
            next: Some(Nanos(50 * S))
        }
    );
    // The cap keeps the newest missed occurrences.
    let tiny = Schedule::Every(SignedDuration::from_nanos(1));
    let many = tiny.catch_up(Nanos(0), Nanos(0), Nanos(5000), none, 0, CatchUp::All);
    assert_eq!(
        (many.fire.len(), many.fire[0], many.next),
        (
            kivy_time_core::schedule::CATCH_UP_MAX,
            Nanos(4001),
            Some(Nanos(5001))
        )
    );
    let count3 = Limits {
        count: Some(3),
        until: None,
    };
    assert_eq!(
        f(count3, 0, CatchUp::All),
        Fires {
            fire: n(&[10, 20, 30]),
            next: None
        }
    );
    assert_eq!(
        f(count3, 1, CatchUp::One),
        Fires {
            fire: n(&[10]),
            next: Some(Nanos(50 * S))
        }
    );
    assert_eq!(
        f(count3, 3, CatchUp::One),
        Fires {
            fire: vec![],
            next: None
        }
    );
    let until = Limits {
        until: Some(Nanos(35 * S)),
        count: None,
    };
    assert_eq!(
        f(until, 0, CatchUp::All),
        Fires {
            fire: n(&[10, 20, 30]),
            next: None
        }
    );
    let upcoming: Vec<_> = s
        .upcoming(
            anchor,
            Nanos(0),
            Limits {
                count: Some(5),
                until: None,
            },
            2,
        )
        .collect();
    assert_eq!(upcoming, n(&[10, 20, 30]));
}

// ---------- property tests ----------

fn field(choices: &'static [&'static str]) -> impl Strategy<Value = String> {
    prop::sample::select(choices).prop_map(str::to_owned)
}

fn expr() -> impl Strategy<Value = String> {
    (
        field(&["0", "*", "*/7", "15,45", "0-10/5"]),
        field(&["0", "*", "*/15", "5,35", "10-20"]),
        field(&["0", "*", "*/6", "2", "1,13", "9-17"]),
        field(&["*", "1", "13", "L", "15W", "LW", "1-7", "*/2", "?"]),
        field(&["*", "2", "1,7", "JAN-MAR", "*/3"]),
        field(&["*", "MON", "1-5", "5L", "MON#2", "SAT,SUN", "?"]),
    )
        .prop_filter("one ? at most", |f| !(f.3 == "?" && f.5 == "?"))
        .prop_map(|(s, m, h, d, mo, w)| format!("{s} {m} {h} {d} {mo} {w}"))
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 256, ..ProptestConfig::default() })]

    /// Occurrences increase strictly, each one matches, and in UTC none is
    /// skipped (checked second by second for gaps up to a day).
    #[test]
    fn occurrences_increase_and_match(e in expr(), start in 1_700_000_000i64..1_900_000_000, zone in prop::sample::select(&["UTC", "America/New_York", "Europe/Berlin", "Australia/Sydney"][..])) {
        let c = Cron::parse(&e).unwrap();
        let z = tz(zone);
        let s = Schedule::Cron(Box::new(c.clone()), z.clone());
        let mut cur = Nanos(start * 1_000_000_000);
        for _ in 0..4 {
            let Some(n) = s.next_after(Nanos(0), cur) else { break };
            prop_assert!(n > cur);
            let local = z.to_datetime(n.to_timestamp());
            // In a DST zone a fixed-time job may fire at a jump instead.
            if zone == "UTC" || !c.is_fixed() {
                prop_assert!(c.matches(local), "{e}: {local} does not match");
            }
            if zone == "UTC" && n.0 - cur.0 <= 86_400 * 1_000_000_000 {
                let mut t = cur.0.div_euclid(1_000_000_000) + 1;
                while t * 1_000_000_000 < n.0 {
                    let dt = z.to_datetime(Nanos(t * 1_000_000_000).to_timestamp());
                    prop_assert!(!c.matches(dt), "{e}: skipped {dt}");
                    t += 1;
                }
            }
            cur = n;
        }
    }

    /// Stand-in for the `cron` fuzz target (cargo-fuzz comes in P16):
    /// any input parses or errors, never panics, and so does the search.
    #[test]
    fn parser_never_panics(s in "[0-9*/,\\-?LW#@a-zA-Z ]{0,40}", t in any::<i64>()) {
        if let Ok(c) = Cron::parse(&s) {
            let _ = Schedule::Cron(Box::new(c), tz("America/New_York")).next_after(Nanos(t), Nanos(t));
        }
    }

    /// Same answers as croner in UTC, and in DST zones for jobs both
    /// classify alike (single values, or wildcards in minute and hour).
    #[test]
    fn differential_croner(e in expr(), start in prop_oneof![
        1_700_000_000i64..1_900_000_000,
        // Up to two days before a 2026 DST change (New York, Berlin).
        (prop::sample::select(&[1_772_953_200i64, 1_793_512_800, 1_774_746_000, 1_792_890_000][..]), 0i64..172_800).prop_map(|(t, d)| t - d),
    ], zone in prop::sample::select(&["UTC", "America/New_York", "Europe/Berlin"][..])) {
        let fields: Vec<&str> = e.split(' ').collect();
        let single = |f: &str| f.bytes().all(|b| b.is_ascii_digit());
        let wild = |f: &str| f.starts_with('*');
        let alike = (single(fields[0]) && single(fields[1]) && single(fields[2])) || (wild(fields[1]) && wild(fields[2]));
        prop_assume!(zone == "UTC" || alike);
        // Intended difference: croner ORs the day fields even when one starts with `*` (we follow Vixie: AND).
        prop_assume!(!((fields[3].starts_with('*') && fields[3] != "*") || (fields[5].starts_with('*') && fields[5] != "*")));
        compare(&e, zone, start)?;
    }
}

/// Our next 4 occurrences equal croner's.
fn compare(e: &str, zone: &str, start: i64) -> Result<(), TestCaseError> {
    let theirs = croner::parser::CronParser::builder()
        .seconds(croner::parser::Seconds::Required)
        .year(croner::parser::Year::Disallowed)
        .build()
        .parse(e);
    let Ok(theirs) = theirs else { return Ok(()) };
    let z = tz(zone);
    let ours = Schedule::Cron(Box::new(Cron::parse(e).unwrap()), z.clone());
    let mut cur = Nanos(start * 1_000_000_000);
    let mut zc = cur.to_timestamp().to_zoned_datetime(z.clone());
    for _ in 0..4 {
        let a = ours.next_after(Nanos(0), cur);
        let b = theirs.find_next_occurrence(&zc, false).ok();
        prop_assert_eq!(
            a.map(Nanos::to_timestamp),
            b.as_ref().map(jiff::ZonedDateTime::timestamp),
            "{} in {} after {}",
            e,
            zone,
            show(cur, &z)
        );
        let (Some(a), Some(b)) = (a, b) else { break };
        cur = a;
        zc = b;
    }
    Ok(())
}

proptest! {
    /// Around DST changes: fixed-time jobs at 01:00-03:59 and wildcard jobs.
    #[test]
    fn differential_croner_dst(
        e in prop_oneof![
            (prop::sample::select(&[0u8, 30][..]), prop::sample::select(&[0u8, 15, 30, 45][..]), 1u8..4).prop_map(|(s, m, h)| format!("{s} {m} {h} * * *")),
            prop::sample::select(&["0 */15 * * * *", "0 0 * * * *", "*/20 */7 * * * *", "0 30 * * * *"][..]).prop_map(str::to_owned),
        ],
        (zone, start) in prop::sample::select(&[
            ("America/New_York", 1_772_953_200i64), ("America/New_York", 1_793_512_800),
            ("Europe/Berlin", 1_774_746_000), ("Europe/Berlin", 1_792_890_000),
        ][..]).prop_flat_map(|(z, t)| (Just(z), (t - 172_800)..t + 3_600)),
    ) {
        compare(&e, zone, start)?;
    }
}
