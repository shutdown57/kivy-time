# Schedules and cron

A repeating entry has a schedule that decides its next due time.

| Schedule | Meaning |
|----------|---------|
| `Every(duration)` | Exact elapsed time from the first due time (`24h` across a DST change moves the wall clock by an hour). |
| `Calendar(span, tz)` | Wall-clock steps from the first due time: `1 month`, `1 day 6 hours`. Always counted from the first due time, so Jan 31 + 1 month = Feb 28 and + 2 months = Mar 31. |
| `Weekdays(days, time, tz)` | A fixed time on chosen weekdays. |
| `Cron(expr, tz)` | A cron expression, below. |

Limits: `until` (no occurrence after this time) and `count` (at most this
many fires). A schedule with no occurrence within its limits, such as
`0 0 30 2 *` (February 30th), is refused when it is written
(`INVALID_ARGUMENT`). Cron searches at most 400 years ahead.

The entry's own time is the first due time (the anchor). Each later
occurrence is the first one strictly after the previous.

## Text form

Clients send a schedule as text, plus an IANA zone: the CLI's `--tz` (else the profile's `tz`,
else the system zone, else UTC), HTTP's `tz` (default `[time] default_tz`). Both are stored
with the entry.

| Text | Schedule | Rules |
|---|---|---|
| `every D` | `Every` | D is a [duration](formats.md#durations): `every 10s`, `every 1h30m`, `every 1d` (exactly 24 h). More than zero; no months or years |
| `calendar S` | `Calendar` | S is a jiff span, which may use months and years: `calendar 1 month`, `calendar 1d 6h`, `calendar 1y`. More than zero |
| `weekdays DAYS TIME` | `Weekdays` | DAYS: `sun`…`sat`, lists and ranges (`mon-fri`, `sat,sun`, `mon-wed,fri`); a range can't wrap (`fri-mon` is an error). TIME: `09:00`, `10:30:15.5` |
| anything else | `Cron` | A cron expression or macro, below |

The words `every`, `calendar` and `weekdays` are lowercase and followed by a
space; `Every 1h` is read as a (bad) cron expression.

## Cron syntax

```text
[second] minute hour day-of-month month day-of-week
```

With 5 fields the second is 0. With 6, the first field is the second.
Occurrences are whole seconds, whatever the sub-second part of the write's
start time.

| Field | Values | Specials |
|-------|--------|----------|
| second | 0–59 | |
| minute | 0–59 | |
| hour | 0–23 | |
| day-of-month | 1–31 | `?`, `L` (last day), `LW` (last weekday), `15W` (weekday nearest the 15th) |
| month | 1–12, `JAN`–`DEC` | |
| day-of-week | 0–7 (0 and 7 = Sunday), `SUN`–`SAT` | `?`, `5L` (last Friday), `MON#2` (second Monday; `#1`–`#5`, and `#5` skips months without a fifth) |

Every field accepts `*`, lists `1,15`, ranges `9-17`, and steps `*/15`,
`10/5` (10, 15, … to the end), `0-30/10`. Names are case-insensitive.
Ranges can't wrap (`FRI-MON` is an error; write `FRI-SAT,SUN,MON`).

`nW` never leaves its month: `1W` on a Saturday is Monday the 3rd, and `31W`
doesn't fire in months without a 31st.

Macros: `@yearly` = `@annually` = `0 0 1 1 *`, `@monthly` = `0 0 1 * *`,
`@weekly` = `0 0 * * 0`, `@daily` = `@midnight` = `0 0 * * *`,
`@hourly` = `0 * * * *`.

Errors name the field and the column:

```text
$ kivy-time cron explain "*/5 * * * x"
error: bad day-of-week value "x" (at column 11)
  */5 * * * x
            ^
```

### Day-of-month and day-of-week

- Both restricted (neither starts with `*`): a day matches if **either**
  field matches (Vixie cron). `0 0 13 * FRI` runs on every 13th and every Friday.
- One of them starts with `*` (including `*/2`): **both** must match, as in
  Vixie cron. `0 0 */2 * FRI` runs on odd-numbered Fridays.
- `?` in one field (Quartz): only the other field counts.
  `0 0 13 * ?` runs on the 13th only.

## Daylight saving time

Two kinds of cron job:

- **Fixed-time jobs**: the minute and hour fields are plain numbers or lists
  of numbers (`30 2 * * *`, `0,30 9 * * *`). `Weekdays` schedules count as
  fixed-time.
  - A time inside a skipped hour fires once, at the first instant after the
    jump (02:30 on a spring-forward night fires at 03:00). Several skipped
    times collapse into one fire.
  - A time inside a repeated hour fires on the first occurrence only.
- **Interval jobs**: everything else (`*/15 * * * *`, `0 * * * *`,
  `@hourly`, `0 9-17 * * *`). They follow real time: both copies of a
  repeated hour fire, and wall-clock times that don't exist are simply not
  there (`@hourly` on a spring-forward night: 01:00, then 03:00).

`Calendar` keeps the wall-clock time: a skipped time moves to the first
instant after the jump, a repeated time uses the first occurrence.

## Catch-up

When the server starts, entries whose due time passed while it was down are
handled once, by policy:

- A repeating key uses its own policy, set when it was written
  (`kivy-time set --catch-up`, HTTP `catch_up`; default `one`).
- Any other overdue entry uses `[scheduler] catch_up_default` (default
  `one`): `one` and `all` fire it, `skip` leaves it unfired (`silent`).

| Policy | Repeating key |
|---|---|
| `one` (default) | Fire once, for the first missed occurrence, then continue from the next occurrence after now |
| `all` | Fire every missed occurrence, at most 1000 (the oldest are dropped first) |
| `skip` | Fire none; continue from the next occurrence after now |

The event's `missed` field counts the occurrences not fired. `count` counts
fires, not skipped occurrences. The server logs a `warn` with the number of
overdue entries it fired.

While the server runs, a repeating entry that fires late (a stalled machine)
fires once; occurrences already past are coalesced into it and counted in
`missed`.

## `kivy-time cron explain`

```text
$ kivy-time cron explain "30 2 * * *" --tz America/New_York --after 2026-03-07 --next 3
expression    30 2 * * *
second        0
minute        30
hour          2
day-of-month  every
month         every
day-of-week   every
days          day-of-month AND day-of-week (one starts with *)
DST           fixed time: a skipped time fires at the jump; a repeated time fires once
next 3 in America/New_York:
  2026-03-07T02:30:00-05:00
  2026-03-08T03:00:00-04:00
  2026-03-09T02:30:00-04:00
```

## Compared with croner

The test suite compares results with the `croner` crate, in UTC and around
DST changes. Intended differences:

- croner ORs the day fields even when one starts with `*` (like `*/2`); kivy-time
  follows Vixie cron and ANDs them.
- Fixed-time vs interval: croner's default treats a job as fixed-time only
  when second, minute and hour are single values. kivy-time also counts lists of
  plain numbers (`0,30 2 * * *`) and ignores the second field, so
  `0,30 2 * * *` fires once at the jump in kivy-time and not at all in croner.
- `L` alone in day-of-week (Quartz: Saturday) is an error in kivy-time; write `6` or `SAT`.
