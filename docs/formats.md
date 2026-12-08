# Time formats

All times are stored as `Nanos`: **POSIX time** in nanoseconds since 1970-01-01T00:00:00Z (every day is 86 400 s, leap seconds not counted). Range: 1677-09-21 to 2262-04-11.

## Input

Formats are tried in this order. The first match wins.

| # | Form | Examples | Precision |
|---|---|---|---|
| 1 | `--input-format` strptime pattern (nothing else is tried) | `%d/%m/%Y %H:%M` | ns |
| 2 | scale prefix | `tai:1483228837`, `gps:1388000000`, `gps:2048,0`, `jd:2461016.5`, `mjd:61015`, `jd:tt:2451545`, `mjd:tt:51544.5` | ns |
| 3 | `@seconds[.fraction]` | `@1796540400.25` | from the fraction digits |
| 4 | unix integer `-?DIGITS[s\|ms\|us\|µs\|ns]` | `1796540400`, `1796540400123ms`, `-10s` | the unit |
| 5 | keyword (any case) | `now`, `today`, `tomorrow`, `yesterday` | ns / day |
| 6 | RFC 9557 / RFC 3339 / ISO 8601 | `2026-12-06T10:30:00+03:30[Asia/Tehran]`, `2026-12-06T07:00Z`, `20261206T070000Z` | from the text |
| 7 | ISO week date, ordinal date, year-month | `2026-W49-7`, `2026-340T07:00`, `2026-12` | day / month / from the time |
| 8 | civil date-time, date, time (in `--tz`; a time alone is today) | `2026-12-06T07:00`, `2026-12-06`, `07:00` | from the text |
| 9 | RFC 5322 | `Sun, 06 Dec 2026 07:00:00 +0000` | s |
| 10 | relative | `+10m`, `-2h`, `in 2h 30m`, `3d ago`, `1 week` | ns |

Rules:
- **Unix integer unit**: the suffix wins, then `--unit`, then the digit count: up to 10 digits = s, 11–13 = ms, 14–16 = µs, more = ns.
- **`-10s` is unix time −10 s** (rule 4 comes before rule 10). Write `10s ago` for a relative time.
- **Precision gives a half-open range**: `2026-12-06T07:00` means `[07:00, 07:01)`, and `2026-12-06` means the whole day in the zone. On DST days that is 23 or 25 hours.
- **Civil times in DST gaps and folds** use jiff's `compatible` rule: a time in a gap moves forward by the gap's length, and a time in a fold takes the earlier instant. An explicit offset (`01:30-05:00[America/New_York]`) is always respected.
- **Relative units** `d`, `w`, `mo`, `y` are calendar units in `--tz`: `in 1d` across a DST change keeps the wall-clock time. `h`, `m`, `s`, `ms`, `us`, `ns` are exact.
- **`-00:00`** (RFC 9557: UTC known, local offset unknown) parses as UTC.

## Output (`--time-format`)

| Name | Example (2026-12-06T07:00:00Z) |
|---|---|
| `ns` `us` `ms` `s` | `1796540400000000000` (rounded toward −∞) |
| `rfc3339`, `rfc3339:N` | `2026-12-06T07:00:00Z`, `2026-12-06T07:00:00.000Z`. Plain `rfc3339` prints as many fraction digits as needed; `:N` (0–9) always N. `Z` when the offset is zero |
| `rfc9557` | `2026-12-06T07:00:00+00:00[UTC]` |
| `rfc5322` | `Sun, 6 Dec 2026 07:00:00 +0000` (whole seconds) |
| `iso-week` | `2026-W49-7T07:00:00+00:00` |
| `iso-ordinal` | `2026-340T07:00:00+00:00` |
| `local` | `2026-12-06 10:30:00 +03:30 +0330` (in `--tz`) |
| `strftime:<pattern>` | `strftime:%Y/%m/%d` → `2026/12/06` |
| `tai`, `gps` | seconds, up to 9 fraction digits |
| `gps-week` | `2448,25218` (week,second-of-week; from 1980-01-06 only) |
| `jd`, `mjd`, `jd:tt`, `mjd:tt` | days, up to 15 fraction digits (86.4 ps), from integer nanoseconds and never through `f64` |
| `relative` | `in 1h 2m 3s`, `72h ago`, `now` |
| `all` | every format above |

## Durations

Flags and settings that take a length of time (`--every`, `--max-age`,
`--ack-wait`, `--timeout`, `nack --delay`, `webhooks.retry_schedule`, the
`every` schedule) read it with jiff's span syntax:

| Form | Examples |
|---|---|
| friendly | `10s`, `1h 30m`, `1h30m`, `1.5h`, `2 days`, `250ms`, `1w 1d` |
| ISO 8601 | `PT90M`, `P1D` |

- `d` is exactly 24 h and `w` exactly 7 × 24 h, whatever the zone.
- Months and years are refused (`every 1mo`: "months and years have no fixed
  length"). For wall-clock steps use a `calendar` schedule
  ([cron.md](cron.md)).
- Negative durations are refused, and an `every` interval must be more than zero (`--schedule 'every -1s'` and `every 0s` are refused).

These are lengths, not times: `+1d` as a time is a calendar day in `--tz`
(see Relative units above), `--every 1d` is 24 h.

## Generated keys

`POST /v1/keys`, `KT.ADD` and `kivy-time add` write under a key made from the
entry's time: prefix + the time in `[time] key_format`, in `[time] key_tz`.
Any output format above works except `relative`. The key and the entry's time
are the same instant.

| Want | `key_format` | `key_tz` | Example | Sorts as text |
|---|---|---|---|---|
| Datetime, UTC (default) | `rfc3339:9` | `UTC` | `2026-12-06T07:00:00.000000000Z` | yes |
| Datetime with offset | `rfc3339:9` | e.g. `Asia/Tehran` | `2026-12-06T10:30:00.000000000+03:30` | no: the offset changes (DST) |
| Datetime with offset and zone | `rfc9557` | e.g. `Europe/Berlin` | `2026-12-06T08:00:00+01:00[Europe/Berlin]` | no |
| Unix time | `s`, `ms`, `us`, `ns` | – | `1796540400` | yes (same digit count, 2001–2286 for `s`) |
| ISO 8601 basic (no `:`, file-name safe) | `strftime:%Y%m%dT%H%M%S%.9fZ` | `UTC` | `20261206T070000.000000000Z` | yes (`%.f` without the 9 varies in width: no) |
| Anything else | `strftime:…`, `iso-week`, `rfc5322`, `jd`, … | | | depends |

- **Collisions.** Two writes that render the same key don't overwrite each
  other: the second gets `-1`, the next `-2`, and so on. Coarse formats
  (`s`, `ms`, `rfc3339` without `:9`, a date-only strftime) collide often,
  and each collision costs one more write attempt. After 64 attempts the
  write fails with `CONFLICT`. Prefer `rfc3339:9` or `ns` for high write
  rates.
- **Order.** Key order is time order only for the formats marked "yes", and
  only while the clock doesn't step backwards.
- **One key per write.** Single keys have no retention, so generated keys
  stay until deleted. To record a series under one name, a history key
  (`append`, with `max_entries`/`max_age`) is usually the better fit.

## Time scales

| Scale | Definition |
|---|---|
| TAI | `POSIX + (TAI − UTC)`, counted from 1970 (the same as Linux `CLOCK_TAI`) |
| GPS | `TAI − 19 s`, counted from 1980-01-06T00:00:00 UTC. `gps:WEEK,SOW` takes the **full** week number (not modulo 1024) |
| TT | `TAI + 32.184 s` |
| JD / MJD | `JD = POSIX days + 2 440 587.5`, `MJD = JD − 2 400 000.5`, on the UTC/POSIX scale |
| JD:tt / MJD:tt | the same, on the TT scale |

- **Before 1972**, TAI, GPS and TT conversions are rejected, because UTC had no whole-second offset from TAI then.
- **A TAI time inside a leap second** (UTC `23:59:60.x`) maps to `23:59:59.999999999`. POSIX time cannot represent `:60`.
- **Hosts that smear leap seconds** in NTP shift event times by up to ±0.5 s around past leap seconds.

## Leap seconds

The embedded table has all 28 entries, from 1972-01-01 (TAI − UTC = 10 s) to 2017-01-01 (37 s). It is treated as **final**:

- The 28th CGPM (Versailles, October 2026) adopted Resolution 5, from Draft Resolution C. It stops leap seconds from **2027-05-20** and widens the allowed UT1 − UTC difference to one hour.
- The IERS announced no leap second before that date.
- So no IERS `leap-seconds.list` loader is needed.

Checked 2026-12-06 against press coverage and the BIPM draft resolutions. The final adopted text on bipm.org was not retrieved; re-check it before v1.0.

Sources: [statement by the CCTF president after the vote](https://www.bipm.org/documents/d/guest/statement-cctf-president-cgpm-2026) (re-checked for v1.0, December 2026), [BIPM CGPM-2026 draft resolutions](https://www.bipm.org/documents/d/guest/cgpm-2026-draft-resolutions), [Euronews, 2026-10-16](https://www.euronews.com/2026/10/16/global-timekeeping-rules-change-leap-second-scrapped-from-2027), [IERS Bulletin C](https://hpiers.obspm.fr/iers/bul/bulc/bulletinc.dat).
