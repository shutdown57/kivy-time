//! Repeating schedules: when an entry is due next.
//!
//! DST rule (docs/cron.md):
//! - fixed-time cron jobs (minute and hour are plain values) and `Weekdays`:
//!   a time inside a skipped hour fires once, at the first instant after the
//!   jump; in a repeated hour they fire on the first occurrence only
//! - wildcard/interval cron jobs follow real time: both copies of a repeated
//!   hour fire, and nothing that exists is skipped
//! - `Calendar` keeps the wall-clock time; skipped times move to the first
//!   instant after the jump, repeated times use the first occurrence

pub mod cron;
mod spec;

use jiff::civil::{DateTime, Time};
use jiff::tz::{AmbiguousOffset, Offset, TimeZone};
use jiff::{SignedDuration, Span, Timestamp};

pub use cron::{Cron, CronError, DayRule};
pub use spec::ScheduleSpec;

use crate::time::Nanos;

#[derive(Clone, Debug)]
pub enum Schedule {
    /// Exact elapsed time, anchored to the first due time.
    Every(SignedDuration),
    /// Calendar steps (`1 month`, `1 day 2 hours`) from the anchor's
    /// wall-clock time, always counted from the anchor (no drift: Jan 31 +
    /// 1 month → Feb 28, + 2 months → Mar 31).
    Calendar(Span, TimeZone),
    /// A fixed time on some weekdays (bits 0..=6, Sunday = 0).
    Weekdays(u8, Time, TimeZone),
    /// A cron expression; occurrences are whole seconds.
    Cron(Box<Cron>, TimeZone),
}

/// Stop repeating after `until` or after `count` occurrences.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct Limits {
    pub until: Option<Nanos>,
    pub count: Option<u64>,
}

/// What to do with occurrences missed while the server was down.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub enum CatchUp {
    /// Fire once for all of them.
    #[default]
    One,
    /// Fire each one (up to a cap).
    All,
    /// Fire none.
    Skip,
}

/// Most missed occurrences `CatchUp::All` fires at once.
pub const CATCH_UP_MAX: usize = 1000;

/// The result of `catch_up`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Fires {
    /// Occurrences to fire now (missed due times).
    pub fire: Vec<Nanos>,
    /// The next due time, if the schedule continues.
    pub next: Option<Nanos>,
}

impl Schedule {
    /// Checks that the schedule moves forward.
    ///
    /// # Errors
    /// A message for a zero/negative interval or step.
    pub fn validate(&self) -> Result<(), String> {
        match self {
            Schedule::Every(d) if !d.is_positive() => {
                Err(format!("interval must be positive, got {d}"))
            }
            Schedule::Calendar(s, _) if s.is_zero() || s.is_negative() => {
                Err(format!("calendar step must be positive, got {s}"))
            }
            Schedule::Weekdays(days, ..) if days & 0x7f == 0 => Err("no weekdays selected".into()),
            _ => Ok(()),
        }
    }

    /// The first occurrence strictly after `after`. `anchor` is the first
    /// due time (it sets the phase of `Every`/`Calendar`; `Cron` ignores it).
    /// `None` when there is none (within 400 years for cron).
    #[must_use]
    pub fn next_after(&self, anchor: Nanos, after: Nanos) -> Option<Nanos> {
        match self {
            Schedule::Every(d) => {
                let step = d.as_nanos();
                if step <= 0 {
                    return None;
                }
                let (a, t) = (i128::from(anchor.0), i128::from(after.0));
                let k = if t < a { 0 } else { (t - a) / step + 1 };
                Nanos::from_i128(a + k * step).ok()
            }
            Schedule::Calendar(span, tz) => calendar_next(span, tz, anchor, after),
            Schedule::Weekdays(days, time, tz) => {
                let c = Cron::weekdays(
                    *days,
                    time.hour().cast_unsigned(),
                    time.minute().cast_unsigned(),
                    time.second().cast_unsigned(),
                );
                cron_next(&c, tz, i64::from(time.subsec_nanosecond()), after)
            }
            // Cron fields name whole wall-clock seconds. The anchor is the
            // write's `start` or `now`, so its nanoseconds mean nothing here.
            Schedule::Cron(c, tz) => cron_next(c, tz, 0, after),
        }
    }

    /// Occurrences after `after`, honouring `limits` (`fired` = how many
    /// have fired already).
    pub fn upcoming(
        &self,
        anchor: Nanos,
        after: Nanos,
        limits: Limits,
        fired: u64,
    ) -> impl Iterator<Item = Nanos> + '_ {
        let mut cur = after;
        let left = limits.count.map_or(u64::MAX, |c| c.saturating_sub(fired));
        std::iter::from_fn(move || {
            let n = self.next_after(anchor, cur)?;
            cur = n;
            Some(n)
        })
        .take_while(move |n| limits.until.is_none_or(|u| *n <= u))
        .take(usize::try_from(left).unwrap_or(usize::MAX))
    }

    /// An entry due at `due` was missed and the clock now reads `now`
    /// (`due <= now`). Decides what fires now and when it is due next.
    /// `fired` counts earlier occurrences (for `limits.count`); `All` fires
    /// at most `CATCH_UP_MAX` occurrences, the oldest ones being dropped first.
    #[must_use]
    pub fn catch_up(
        &self,
        anchor: Nanos,
        due: Nanos,
        now: Nanos,
        limits: Limits,
        fired: u64,
        policy: CatchUp,
    ) -> Fires {
        let left = limits.count.map_or(u64::MAX, |c| c.saturating_sub(fired));
        let in_limits = |t: Nanos| limits.until.is_none_or(|u| t <= u);
        if left == 0 || !in_limits(due) {
            return Fires {
                fire: vec![],
                next: None,
            };
        }
        // Every missed occurrence: `due` and the ones after it up to `now`.
        let mut missed: Vec<Nanos> = std::iter::once(due)
            .chain(
                self.upcoming(anchor, due, limits, fired.saturating_add(1))
                    .take_while(|t| *t <= now),
            )
            .collect();
        let fire = match policy {
            CatchUp::Skip => vec![],
            CatchUp::One => vec![due],
            CatchUp::All => {
                let n = missed.len();
                missed.drain(..n.saturating_sub(CATCH_UP_MAX));
                missed.clone()
            }
        };
        let used = fired.saturating_add(fire.len() as u64);
        // The count limit counts fires, not skipped occurrences.
        let next = self.upcoming(anchor, now, limits, used).next();
        Fires { fire, next }
    }
}

/// Converts between `Nanos` and whole-second `Timestamp`s plus an offset.
fn ts(n: i64) -> Option<Timestamp> {
    Timestamp::from_nanosecond(i128::from(n)).ok()
}

/// Cron search with the DST rule. Occurrences are whole seconds + `sub` ns.
fn cron_next(c: &Cron, tz: &TimeZone, sub: i64, after: Nanos) -> Option<Nanos> {
    // First whole second strictly after (after - sub).
    let base = after.0.checked_sub(sub)?;
    let mut t = ts(base
        .div_euclid(1_000_000_000)
        .checked_add(1)?
        .checked_mul(1_000_000_000)?)?;
    // Each step moves to the next offset change; 2000 covers 400 years of DST.
    for _ in 0..2000 {
        let off = tz.to_offset(t);
        let mut from = off.to_datetime(t);
        if c.is_fixed()
            && let Some(end) = fold_end(tz, t)
        {
            from = from.max(end);
        }
        let dt = c.next_civil(from)?;
        let cand = off.to_timestamp(dt).ok()?;
        let next_tr = tz
            .following(t)
            .next()
            .map(|tr| (tr.timestamp(), tr.offset()));
        match next_tr {
            Some((tr, new_off)) if cand >= tr => {
                // Fixed-time jobs: a time skipped by a forward jump fires at the jump.
                if c.is_fixed() && new_off > off && dt < new_off.to_datetime(tr) {
                    return add_sub(tr, sub);
                }
                t = tr;
            }
            _ => return add_sub(cand, sub),
        }
    }
    None
}

fn add_sub(t: Timestamp, sub: i64) -> Option<Nanos> {
    i64::try_from(t.as_nanosecond())
        .ok()?
        .checked_add(sub)
        .map(Nanos)
}

/// If `t` is inside the second copy of a repeated hour, the wall-clock time
/// at which that copy ends (fixed-time jobs skip the repeat).
fn fold_end(tz: &TimeZone, t: Timestamp) -> Option<DateTime> {
    let after_t = t.checked_add(SignedDuration::from_nanos(1)).ok()?;
    let tr = tz.preceding(after_t).next()?; // last change at or before t
    let before: Offset = tz.to_offset(
        tr.timestamp()
            .checked_sub(SignedDuration::from_nanos(1))
            .ok()?,
    );
    if tr.offset() >= before {
        return None; // forward jump, not a repeat
    }
    let end = before.to_datetime(tr.timestamp());
    (tr.offset().to_datetime(t) < end).then_some(end)
}

/// A wall-clock time to an instant: skipped → the instant after the jump,
/// repeated → the first occurrence.
fn resolve(tz: &TimeZone, dt: DateTime) -> Option<Timestamp> {
    let amb = tz.to_ambiguous_timestamp(dt);
    match amb.offset() {
        AmbiguousOffset::Unambiguous { offset } => offset.to_timestamp(dt).ok(),
        AmbiguousOffset::Fold { before, .. } => before.to_timestamp(dt).ok(),
        AmbiguousOffset::Gap { after, .. } => {
            // The jump happens between dt read with `after` and with `before`.
            let lo = after.to_timestamp(dt).ok()?;
            tz.following(lo).next().map(|tr| tr.timestamp())
        }
    }
}

fn calendar_next(span: &Span, tz: &TimeZone, anchor: Nanos, after: Nanos) -> Option<Nanos> {
    let start = tz.to_datetime(anchor.to_timestamp());
    let occ = |k: i64| -> Option<Nanos> {
        let dt = start.checked_add(span.checked_mul(k).ok()?).ok()?;
        Nanos::from_timestamp(resolve(tz, dt)?).ok()
    };
    if occ(0)? > after {
        return occ(0);
    }
    // Doubling then bisection: occ(k) only grows with k.
    let (mut lo, mut hi) = (0i64, 1i64);
    loop {
        match occ(hi) {
            Some(t) if t > after => break,
            Some(_) => {
                lo = hi;
                hi = hi.checked_mul(2)?;
            }
            None => return None,
        }
    }
    while hi - lo > 1 {
        let mid = lo + (hi - lo) / 2;
        if occ(mid)? > after {
            hi = mid;
        } else {
            lo = mid;
        }
    }
    occ(hi)
}
