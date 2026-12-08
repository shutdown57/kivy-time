//! Cron expressions: parsing and finding the next matching wall-clock time.
//!
//! Fields: `[second] minute hour day-of-month month day-of-week`
//! (5 fields: second = 0). Syntax: `* , - /`, month and weekday names,
//! `?` (day fields), `L`, `LW`, `nW` (day-of-month), `nL`, `n#k`
//! (day-of-week), macros `@yearly @annually @monthly @weekly @daily
//! @midnight @hourly`. See docs/cron.md.

use std::fmt;

use jiff::civil::{Date, DateTime};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CronError {
    /// Byte offset in the expression.
    pub pos: usize,
    pub msg: String,
}

impl fmt::Display for CronError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} (at column {})", self.msg, self.pos + 1)
    }
}

impl std::error::Error for CronError {}

fn err<T>(pos: usize, msg: impl Into<String>) -> Result<T, CronError> {
    Err(CronError {
        pos,
        msg: msg.into(),
    })
}

/// How day-of-month and day-of-week combine.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum DayRule {
    /// Both restricted (neither starts with `*`): either may match (Vixie).
    Or,
    /// At least one starts with `*`: both must match (Vixie).
    And,
    /// Day-of-month is `?`: only day-of-week counts (Quartz).
    WeekdayOnly,
    /// Day-of-week is `?`: only day-of-month counts (Quartz).
    MonthDayOnly,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Cron {
    sec: u64,
    min: u64,
    hour: u32,
    /// Bits 1..=31.
    dom: u32,
    /// Bits 1..=12.
    month: u16,
    /// Bits 0..=6, Sunday = 0.
    dow: u8,
    dom_last: bool,
    dom_last_weekday: bool,
    /// `nW`: bits 1..=31.
    dom_nearest_weekday: u32,
    /// `nL`: last weekday n of the month, bits 0..=6.
    dow_last: u8,
    /// `n#k`: for weekday n, bits 1..=5 of k.
    dow_nth: [u8; 7],
    rule: DayRule,
    /// Minute and hour are plain values: the fixed-time DST rule applies.
    fixed: bool,
    source: String,
}

#[derive(Copy, Clone, PartialEq, Eq)]
enum Kind {
    Sec,
    Min,
    Hour,
    Dom,
    Month,
    Dow,
}

impl Kind {
    fn range(self) -> (u8, u8) {
        match self {
            Kind::Sec | Kind::Min => (0, 59),
            Kind::Hour => (0, 23),
            Kind::Dom => (1, 31),
            Kind::Month => (1, 12),
            Kind::Dow => (0, 7),
        }
    }

    fn name(self) -> &'static str {
        match self {
            Kind::Sec => "second",
            Kind::Min => "minute",
            Kind::Hour => "hour",
            Kind::Dom => "day-of-month",
            Kind::Month => "month",
            Kind::Dow => "day-of-week",
        }
    }
}

const MONTHS: [&str; 12] = [
    "JAN", "FEB", "MAR", "APR", "MAY", "JUN", "JUL", "AUG", "SEP", "OCT", "NOV", "DEC",
];
const DAYS: [&str; 7] = ["SUN", "MON", "TUE", "WED", "THU", "FRI", "SAT"];

/// The parsed parts of one field.
#[derive(Default)]
struct Field {
    bits: u64,
    star: bool,
    any: bool,
    last: bool,
    last_weekday: bool,
    nearest: u32,
    dow_last: u8,
    dow_nth: [u8; 7],
}

fn value(kind: Kind, s: &str, pos: usize) -> Result<u8, CronError> {
    let (lo, hi) = kind.range();
    let names: &[&str] = match kind {
        Kind::Month => &MONTHS,
        Kind::Dow => &DAYS,
        _ => &[],
    };
    if let Some(i) = names.iter().position(|n| n.eq_ignore_ascii_case(s)) {
        let i = u8::try_from(i).expect("< 12");
        return Ok(if kind == Kind::Month { i + 1 } else { i });
    }
    match s.parse::<u8>() {
        Ok(v) if (lo..=hi).contains(&v) => Ok(v),
        Ok(_) => err(pos, format!("{} must be {lo}-{hi}, got {s}", kind.name())),
        Err(_) if s.is_empty() => err(pos, format!("missing {} value", kind.name())),
        Err(_) => err(pos, format!("bad {} value {s:?}", kind.name())),
    }
}

fn parse_field(kind: Kind, text: &str, at: usize) -> Result<Field, CronError> {
    let mut f = Field {
        star: text.starts_with('*'),
        ..Field::default()
    };
    if text == "?" {
        if !matches!(kind, Kind::Dom | Kind::Dow) {
            return err(
                at,
                format!(
                    "? is only allowed in day-of-month and day-of-week, not {}",
                    kind.name()
                ),
            );
        }
        f.any = true;
        return Ok(f);
    }
    let (lo, hi) = kind.range();
    let mut pos = at;
    for item in text.split(',') {
        let up = item.to_ascii_uppercase();
        match (kind, up.as_str()) {
            (_, "") => return err(pos, format!("empty item in {}", kind.name())),
            (_, "?") => return err(pos, "? must be the whole field"),
            (Kind::Dom, "L") => f.last = true,
            (Kind::Dom, "LW") => f.last_weekday = true,
            (Kind::Dom, w) if w.len() > 1 && w.ends_with('W') => {
                let d = value(kind, &item[..w.len() - 1], pos)?;
                f.nearest |= 1 << d;
            }
            (Kind::Dow, "L") => {
                return err(
                    pos,
                    "L in day-of-week needs a weekday, like 5L (last Friday)",
                );
            }
            (Kind::Dow, l) if l.len() > 1 && l.ends_with('L') => {
                let d = value(kind, &item[..l.len() - 1], pos)? % 7;
                f.dow_last |= 1 << d;
            }
            (Kind::Dow, h) if h.contains('#') => {
                let (d, k) = item.split_once('#').expect("contains #");
                let kpos = pos + d.len() + 1;
                let d = value(kind, d, pos)? % 7;
                match k.parse::<u8>() {
                    Ok(k @ 1..=5) => f.dow_nth[usize::from(d)] |= 1 << k,
                    _ => return err(kpos, format!("#{k}: the week number must be 1-5")),
                }
            }
            (_, _) => {
                let (base, step) = match item.split_once('/') {
                    Some((b, s)) => match s.parse::<u8>() {
                        Ok(n) if n > 0 => (b, Some(n)),
                        _ => {
                            return err(
                                pos + b.len() + 1,
                                format!("bad step {s:?}: must be a positive number"),
                            );
                        }
                    },
                    None => (item, None),
                };
                let (a, b) = if base == "*" {
                    (lo, if kind == Kind::Dow { 6 } else { hi })
                } else if let Some((x, y)) = base.split_once('-') {
                    let a = value(kind, x, pos)?;
                    let b = value(kind, y, pos + x.len() + 1)?;
                    if a > b {
                        return err(pos, format!("range {base} goes backwards"));
                    }
                    (a, b)
                } else {
                    let a = value(kind, base, pos)?;
                    (a, if step.is_some() { hi } else { a })
                };
                let mut v = a;
                while v <= b {
                    f.bits |= 1 << if kind == Kind::Dow { v % 7 } else { v };
                    match v.checked_add(step.unwrap_or(1)) {
                        Some(n) => v = n,
                        None => break,
                    }
                }
            }
        }
        pos += item.len() + 1;
    }
    Ok(f)
}

/// Minute and hour fields made only of numbers (and commas).
fn literal(text: &str) -> bool {
    text.split(',')
        .all(|v| !v.is_empty() && v.bytes().all(|b| b.is_ascii_digit()))
}

impl Cron {
    /// Parses a cron expression.
    ///
    /// # Errors
    /// The position and reason of the first problem.
    pub fn parse(expr: &str) -> Result<Self, CronError> {
        let trimmed = expr.trim();
        let lead = expr.len() - expr.trim_start().len();
        let body = if trimmed.starts_with('@') {
            match trimmed.to_ascii_lowercase().as_str() {
                "@yearly" | "@annually" => "0 0 1 1 *",
                "@monthly" => "0 0 1 * *",
                "@weekly" => "0 0 * * 0",
                "@daily" | "@midnight" => "0 0 * * *",
                "@hourly" => "0 * * * *",
                m => return err(lead, format!("unknown macro {m}")),
            }
        } else {
            expr
        };
        let base = if body.as_ptr() == expr.as_ptr() {
            0
        } else {
            lead
        };
        // (offset, text) of each field
        let mut fields: Vec<(usize, &str)> = Vec::new();
        let mut start = None;
        for (i, c) in body
            .char_indices()
            .chain(std::iter::once((body.len(), ' ')))
        {
            match (c.is_whitespace(), start) {
                (true, Some(s)) => {
                    fields.push((s, &body[s..i]));
                    start = None;
                }
                (false, None) => start = Some(i),
                _ => {}
            }
        }
        let fields: Vec<(usize, &str)> = match fields.len() {
            5 => std::iter::once((usize::MAX, "0")).chain(fields).collect(),
            6 => fields,
            0 => return err(0, "empty cron expression"),
            n if n < 5 => {
                return err(
                    body.len(),
                    format!(
                        "{n} fields; need 5 (minute hour day month weekday) or 6 (with seconds first)"
                    ),
                );
            }
            _ => return err(fields[6].0, "too many fields; at most 6 (seconds first)"),
        };
        let at = |i: usize| {
            if fields[i].0 == usize::MAX {
                0
            } else {
                base + fields[i].0
            }
        };
        let kinds = [
            Kind::Sec,
            Kind::Min,
            Kind::Hour,
            Kind::Dom,
            Kind::Month,
            Kind::Dow,
        ];
        let mut parsed = Vec::with_capacity(6);
        for (i, k) in kinds.into_iter().enumerate() {
            parsed.push(parse_field(k, fields[i].1, at(i))?);
        }
        let (dom, dow) = (&parsed[3], &parsed[5]);
        let rule = match (dom.any, dow.any) {
            (true, true) => return err(at(5), "? can't be in both day-of-month and day-of-week"),
            (true, false) => DayRule::WeekdayOnly,
            (false, true) => DayRule::MonthDayOnly,
            _ if dom.star || dow.star => DayRule::And,
            _ => DayRule::Or,
        };
        #[allow(clippy::cast_possible_truncation)] // each field's bits fit its width
        Ok(Self {
            sec: parsed[0].bits,
            min: parsed[1].bits,
            hour: parsed[2].bits as u32,
            dom: dom.bits as u32,
            month: parsed[4].bits as u16,
            dow: dow.bits as u8,
            dom_last: dom.last,
            dom_last_weekday: dom.last_weekday,
            dom_nearest_weekday: dom.nearest,
            dow_last: dow.dow_last,
            dow_nth: dow.dow_nth,
            rule,
            fixed: literal(fields[1].1) && literal(fields[2].1),
            source: expr.trim().to_owned(),
        })
    }

    /// A fixed time on some weekdays (bits 0..=6, Sunday = 0).
    #[must_use]
    pub fn weekdays(days: u8, hour: u8, minute: u8, second: u8) -> Self {
        Self {
            sec: 1 << second,
            min: 1 << minute,
            hour: 1 << hour,
            dom: !0,
            month: !0,
            dow: days & 0x7f,
            dom_last: false,
            dom_last_weekday: false,
            dom_nearest_weekday: 0,
            dow_last: 0,
            dow_nth: [0; 7],
            rule: DayRule::And,
            fixed: true,
            source: format!("{second} {minute} {hour} * * {days:#09b}"),
        }
    }

    #[must_use]
    pub fn source(&self) -> &str {
        &self.source
    }

    /// Minute and hour are plain values (fixed-time DST rule).
    #[must_use]
    pub fn is_fixed(&self) -> bool {
        self.fixed
    }

    #[must_use]
    pub fn day_rule(&self) -> DayRule {
        self.rule
    }

    fn dom_matches(&self, d: Date) -> bool {
        let day = d.day().cast_unsigned();
        let last = d.days_in_month().cast_unsigned();
        if self.dom & (1 << day) != 0 || (self.dom_last && day == last) {
            return true;
        }
        if self.dom_last_weekday && day == nearest_weekday(d, last) {
            return true;
        }
        let mut w = self.dom_nearest_weekday;
        while w != 0 {
            let n = u8::try_from(w.trailing_zeros()).expect("< 32");
            w &= w - 1;
            if n <= last && day == nearest_weekday(d, n) {
                return true;
            }
        }
        false
    }

    fn dow_matches(&self, d: Date) -> bool {
        let wd = d.weekday().to_sunday_zero_offset().cast_unsigned();
        let day = d.day().cast_unsigned();
        self.dow & (1 << wd) != 0
            || (self.dow_last & (1 << wd) != 0 && day + 7 > d.days_in_month().cast_unsigned())
            || self.dow_nth[usize::from(wd)] & (1 << ((day - 1) / 7 + 1)) != 0
    }

    fn day_matches(&self, d: Date) -> bool {
        match self.rule {
            DayRule::WeekdayOnly => self.dow_matches(d),
            DayRule::MonthDayOnly => self.dom_matches(d),
            DayRule::And => self.dom_matches(d) && self.dow_matches(d),
            DayRule::Or => self.dom_matches(d) || self.dow_matches(d),
        }
    }

    /// Does this wall-clock time (whole second) match?
    #[must_use]
    pub fn matches(&self, dt: DateTime) -> bool {
        dt.subsec_nanosecond() == 0
            && self.month & (1 << dt.month()) != 0
            && self.day_matches(dt.date())
            && self.hour & (1 << dt.hour()) != 0
            && self.min & (1 << dt.minute()) != 0
            && self.sec & (1 << dt.second()) != 0
    }

    /// The first matching wall-clock time at or after `from` (whole seconds),
    /// searching at most 400 years ahead.
    #[must_use]
    pub fn next_civil(&self, from: DateTime) -> Option<DateTime> {
        let limit = from.year().saturating_add(400).min(9999);
        let mut date = from.date();
        let (mut h, mut m, mut s) = (
            from.hour().cast_unsigned(),
            from.minute().cast_unsigned(),
            from.second().cast_unsigned(),
        );
        if from.subsec_nanosecond() > 0 {
            s += 1;
        }
        loop {
            if date.year() > limit {
                return None;
            }
            let next_day = |date: Date| date.tomorrow().ok();
            if self.month & (1 << date.month()) == 0 {
                date = if date.month() == 12 {
                    Date::new(date.year().checked_add(1)?, 1, 1).ok()?
                } else {
                    Date::new(date.year(), date.month() + 1, 1).ok()?
                };
                (h, m, s) = (0, 0, 0);
                continue;
            }
            if !self.day_matches(date) {
                date = next_day(date)?;
                (h, m, s) = (0, 0, 0);
                continue;
            }
            match next_bit(u64::from(self.hour), h) {
                None => {
                    date = next_day(date)?;
                    (h, m, s) = (0, 0, 0);
                    continue;
                }
                Some(nh) if nh != h => (h, m, s) = (nh, 0, 0),
                Some(_) => {}
            }
            match next_bit(self.min, m) {
                None => {
                    (h, m, s) = (h + 1, 0, 0);
                    continue;
                }
                Some(nm) if nm != m => (m, s) = (nm, 0),
                Some(_) => {}
            }
            match next_bit(self.sec, s) {
                None => {
                    (m, s) = (m + 1, 0);
                    continue;
                }
                Some(ns) => {
                    #[allow(clippy::cast_possible_wrap)] // < 60
                    return Some(
                        date.to_datetime(
                            jiff::civil::Time::new(h as i8, m as i8, ns as i8, 0).ok()?,
                        ),
                    );
                }
            }
        }
    }

    /// Readable field values, for `kivy-time cron explain`.
    #[must_use]
    pub fn describe(&self) -> Vec<(&'static str, String)> {
        let list = |bits: u64, lo: u8, hi: u8, names: Option<&[&str]>| -> String {
            let all = (lo..=hi).all(|v| bits & (1 << v) != 0);
            if all {
                return "every".into();
            }
            let show =
                |v: u8| names.map_or_else(|| v.to_string(), |n| n[usize::from(v - lo)].to_string());
            let vals: Vec<u8> = (lo..=hi).filter(|v| bits & (1 << v) != 0).collect();
            let mut out = Vec::new();
            let mut i = 0;
            while i < vals.len() {
                let mut j = i;
                while j + 1 < vals.len() && vals[j + 1] == vals[j] + 1 {
                    j += 1;
                }
                if j - i >= 2 {
                    out.push(format!("{}-{}", show(vals[i]), show(vals[j])));
                } else {
                    out.extend(vals[i..=j].iter().map(|&v| show(v)));
                }
                i = j + 1;
            }
            if out.is_empty() {
                "none".into()
            } else {
                out.join(",")
            }
        };
        let mut dom = if self.rule == DayRule::WeekdayOnly {
            "?".to_owned()
        } else {
            list(u64::from(self.dom), 1, 31, None)
        };
        let specials = |s: &mut String, extra: String| {
            if s == "none" {
                *s = extra;
            } else {
                *s += &format!(" + {extra}");
            }
        };
        if self.dom_last {
            specials(&mut dom, "last day".into());
        }
        if self.dom_last_weekday {
            specials(&mut dom, "last weekday".into());
        }
        for n in (1..=31u8).filter(|n| self.dom_nearest_weekday & (1 << n) != 0) {
            specials(&mut dom, format!("weekday nearest day {n}"));
        }
        let mut dow = if self.rule == DayRule::MonthDayOnly {
            "?".to_owned()
        } else {
            list(u64::from(self.dow), 0, 6, Some(&DAYS))
        };
        for d in 0..7u8 {
            if self.dow_last & (1 << d) != 0 {
                specials(&mut dow, format!("last {}", DAYS[usize::from(d)]));
            }
            for k in (1..=5u8).filter(|k| self.dow_nth[usize::from(d)] & (1 << k) != 0) {
                specials(&mut dow, format!("{} #{k}", DAYS[usize::from(d)]));
            }
        }
        vec![
            ("second", list(self.sec, 0, 59, None)),
            ("minute", list(self.min, 0, 59, None)),
            ("hour", list(u64::from(self.hour), 0, 23, None)),
            ("day-of-month", dom),
            ("month", list(u64::from(self.month), 1, 12, Some(&MONTHS))),
            ("day-of-week", dow),
        ]
    }
}

/// Lowest set bit at or above `from`.
fn next_bit(bits: u64, from: u8) -> Option<u8> {
    if from >= 64 {
        return None;
    }
    let m = bits & (!0u64 << from);
    (m != 0).then(|| u8::try_from(m.trailing_zeros()).expect("< 64"))
}

/// Quartz `W`: the weekday (Mon–Fri) nearest to day `n` of `d`'s month,
/// never crossing into another month.
fn nearest_weekday(d: Date, n: u8) -> u8 {
    let last = d.days_in_month().cast_unsigned();
    #[allow(clippy::cast_possible_wrap)] // n <= 31
    let wd = Date::new(d.year(), d.month(), n as i8)
        .expect("valid day")
        .weekday()
        .to_sunday_zero_offset();
    match wd {
        6 if n == 1 => 3, // Saturday the 1st → Monday the 3rd
        6 => n - 1,
        0 if n == last => n - 2, // Sunday the last → Friday
        0 => n + 1,
        _ => n,
    }
}
