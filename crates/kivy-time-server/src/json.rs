//! JSON forms of values, entries, events and keys (HTTP API and `kivy-time -o json`).

use jiff::tz::TimeZone;
use kivy_time_core::time::{self, Format, Nanos};
use std::sync::Arc;

use kivy_time_core::entry::{Entries, Repeat};
use kivy_time_core::schedule::{CatchUp, Limits, ScheduleSpec};
use kivy_time_core::{Entry, EntryState, Event, KeyEntry, Mode, Op, Value};
use serde_json::{Value as J, json};

/// How times are written.
#[derive(Clone, Debug)]
pub struct Out {
    pub fmt: Format,
    pub tz: TimeZone,
    pub now: Nanos,
}

impl Out {
    /// Numeric formats (`ns`, `s`, ...) become JSON numbers.
    #[must_use]
    pub fn time(&self, t: Nanos) -> J {
        let s = time::format(t, &self.fmt, &self.tz, self.now).unwrap_or_else(|_| t.0.to_string());
        s.parse::<i64>().map_or(J::String(s), J::from)
    }

    #[must_use]
    pub fn entry(&self, e: &Entry) -> J {
        json!({
            "time": self.time(e.time),
            "seq": e.seq,
            "entry_id": format!("{}:{}", e.time.0, e.seq),
            "state": state(e.state),
            "type": e.value.kind(),
            "value": value(&e.value),
        })
    }

    #[must_use]
    pub fn event(&self, e: &Event) -> J {
        json!({
            "id": e.id.to_string(),
            "key": &*e.key,
            "time": self.time(e.time),
            "seq": e.seq,
            "type": e.value.kind(),
            "value": value(&e.value),
            "fired_at": self.time(e.fired_at),
            "late_by_ns": e.late_by_ns,
            "missed": e.missed,
            "delivery_count": e.delivery_count,
        })
    }

    #[must_use]
    pub fn key(&self, k: &str, ke: &KeyEntry) -> J {
        let mode = match ke.mode {
            Mode::Single => json!("single"),
            Mode::History {
                max_entries,
                max_age_ns,
            } => {
                json!({"history": {"max_entries": max_entries, "max_age_ns": max_age_ns}})
            }
        };
        json!({
            "key": k,
            "mode": mode,
            "entries": ke.iter().count(),
            "create_rev": ke.create_rev,
            "mod_rev": ke.mod_rev,
            "version": ke.version,
            "repeating": ke.sched.is_some(),
            "latest": self.entry(ke.latest()),
        })
    }
}

fn mode_json(m: Mode) -> J {
    match m {
        Mode::Single => json!("single"),
        Mode::History {
            max_entries,
            max_age_ns,
        } => json!({"history": {"max_entries": max_entries, "max_age_ns": max_age_ns}}),
    }
}

fn typed(v: &Value) -> J {
    json!({"type": v.kind(), "value": value(v)})
}

/// One key's whole state, as a line of `kivy-time admin export` (times in ns).
/// `import_line` reads it back exactly; ids and revisions are left out.
#[must_use]
pub fn export_line(k: &str, ke: &KeyEntry) -> J {
    let sched = ke.sched.as_ref().map(|r| {
        json!({
            "schedule": r.spec.text(),
            "tz": r.spec.tz(),
            "until": r.limits.until.map(|t| t.0),
            "count": r.limits.count,
            "catch_up": match r.catch_up {
                CatchUp::One => "one",
                CatchUp::All => "all",
                CatchUp::Skip => "skip",
            },
            "anchor": r.anchor.0,
            "fired": r.fired,
            "template": typed(&r.template),
            "next": [r.next.0.0, r.next.1],
        })
    });
    let entries: Vec<J> = ke
        .iter()
        .map(|e| json!({"time": e.time.0, "seq": e.seq, "state": state(e.state), "type": e.value.kind(), "value": value(&e.value)}))
        .collect();
    json!({
        "key": k,
        "mode": mode_json(ke.mode),
        "next_seq": ke.next_seq,
        "created": ke.created.0,
        "updated": ke.updated.0,
        "entries": entries,
        "sched": sched,
    })
}

/// The `Op::Load` for an `export_line`.
///
/// # Errors
/// A missing or mistyped field.
pub fn import_line(j: &J) -> Result<Op, String> {
    let field = |o: &J, f: &str| o.get(f).filter(|v| !v.is_null()).cloned();
    let need = |o: &J, f: &str| field(o, f).ok_or_else(|| format!("missing {f:?}"));
    let int = |o: &J, f: &str| {
        need(o, f)?
            .as_i64()
            .ok_or_else(|| format!("{f:?} is not an integer"))
    };
    let uint = |o: &J, f: &str| {
        need(o, f)?
            .as_u64()
            .ok_or_else(|| format!("{f:?} is not a count"))
    };
    let text = |o: &J, f: &str| {
        need(o, f)?
            .as_str()
            .map(str::to_owned)
            .ok_or_else(|| format!("{f:?} is not a string"))
    };
    let tv = |o: &J| {
        parse_value(
            &o.get("value").cloned().unwrap_or(J::Null),
            Some(&text(o, "type")?),
        )
    };
    let u32_of = |n: u64, f: &str| u32::try_from(n).map_err(|_| format!("{f:?} is too large"));
    let key = text(j, "key")?;
    let mode = match need(j, "mode")? {
        J::String(s) if s == "single" => Mode::Single,
        m => {
            let h = m
                .get("history")
                .ok_or("mode is \"single\" or {\"history\": …}")?;
            Mode::History {
                max_entries: field(h, "max_entries").and_then(|v| v.as_u64()),
                max_age_ns: field(h, "max_age_ns").and_then(|v| v.as_i64()),
            }
        }
    };
    let mut list = Vec::new();
    for e in need(j, "entries")?
        .as_array()
        .ok_or("entries is not a list")?
    {
        list.push(Entry {
            time: Nanos(int(e, "time")?),
            seq: u32_of(uint(e, "seq")?, "seq")?,
            state: match text(e, "state")?.as_str() {
                "pending" => EntryState::Pending,
                "fired" => EntryState::Fired,
                "silent" => EntryState::Silent,
                s => return Err(format!("bad state {s:?}")),
            },
            value: tv(e)?,
        });
    }
    let entries = match (mode, list.len()) {
        (Mode::Single, 1) => Entries::Single(list.pop().expect("one")),
        (Mode::Single, n) => return Err(format!("a single key has {n} entries")),
        (Mode::History { .. }, 0) => return Err("no entries".into()),
        (Mode::History { .. }, _) => {
            Entries::History(list.into_iter().map(|e| ((e.time, e.seq), e)).collect())
        }
    };
    let sched = match field(j, "sched") {
        None => None,
        Some(r) => {
            let spec = ScheduleSpec::parse(&text(&r, "schedule")?, &text(&r, "tz")?)
                .map_err(|e| e.to_string())?;
            let next = need(&r, "next")?;
            let (nt, nq) = (
                next.get(0).and_then(J::as_i64),
                next.get(1).and_then(J::as_u64),
            );
            let (Some(nt), Some(nq)) = (nt, nq) else {
                return Err("sched.next is not [time, seq]".into());
            };
            Some(Arc::new(Repeat {
                spec,
                limits: Limits {
                    until: field(&r, "until").and_then(|v| v.as_i64()).map(Nanos),
                    count: field(&r, "count").and_then(|v| v.as_u64()),
                },
                catch_up: crate::input::catch_up(&text(&r, "catch_up")?)?,
                anchor: Nanos(int(&r, "anchor")?),
                fired: uint(&r, "fired")?,
                template: tv(&need(&r, "template")?)?,
                next: (Nanos(nt), u32_of(nq, "next")?),
            }))
        }
    };
    let ke = KeyEntry {
        id: 0,
        mode,
        entries,
        next_seq: u32_of(uint(j, "next_seq")?, "next_seq")?,
        create_rev: 0,
        mod_rev: 0,
        version: 0,
        created: Nanos(int(j, "created")?),
        updated: Nanos(int(j, "updated")?),
        sched,
    };
    Ok(Op::Load {
        key: key.into(),
        ke: Box::new(ke),
    })
}

#[must_use]
pub fn state(s: EntryState) -> &'static str {
    match s {
        EntryState::Pending => "pending",
        EntryState::Fired => "fired",
        EntryState::Silent => "silent",
    }
}

/// Strings, numbers, booleans and null map to themselves; JSON values are
/// inlined; bytes are lowercase hex (with `"type": "bytes"` next to them).
#[must_use]
pub fn value(v: &Value) -> J {
    match v {
        Value::None => J::Null,
        Value::Str(s) => J::from(&**s),
        Value::Int(i) => J::from(*i),
        Value::Float(f) => J::from(*f),
        Value::Bool(b) => J::from(*b),
        Value::Json(r) => serde_json::from_str(r.get()).unwrap_or(J::Null),
        Value::Bytes(b) => J::from(hex(b)),
        Value::Ref(_) => value(&v.resolved()), // core resolves reads; just in case
    }
}

#[must_use]
pub fn hex(b: &[u8]) -> String {
    const D: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(2 * b.len());
    for &x in b {
        s.push(char::from(D[usize::from(x >> 4)]));
        s.push(char::from(D[usize::from(x & 15)]));
    }
    s
}

/// The reverse of `hex`.
///
/// # Errors
/// Odd length or a non-hex digit.
pub fn unhex(s: &str) -> Result<Vec<u8>, String> {
    if !s.len().is_multiple_of(2) {
        return Err("hex text of odd length".into());
    }
    // Bytes, not str slices: a multi-byte char must be an error, not a panic.
    let nib = |c: u8| char::from(c).to_digit(16);
    s.as_bytes()
        .chunks(2)
        .map(|p| match (nib(p[0]), nib(p[1])) {
            #[allow(clippy::cast_possible_truncation)] // two hex digits < 256
            (Some(h), Some(l)) => Ok((h * 16 + l) as u8),
            _ => Err(format!("bad hex {:?}", String::from_utf8_lossy(p))),
        })
        .collect()
}

/// A value from JSON input. Without `ty`: string → string, integer → int,
/// other number → float, bool, null → none, array/object → json.
/// `ty` forces one: `string`, `int`, `float`, `bool`, `json` (any JSON),
/// `bytes` (hex string), `none`.
///
/// # Errors
/// `ty` does not match the JSON, or is unknown.
pub fn parse_value(v: &J, ty: Option<&str>) -> Result<Value, String> {
    let bad = |t: &str| format!("value {v} is not a valid {t}");
    Ok(match (ty, v) {
        (None | Some("none"), J::Null) => Value::None,
        (None | Some("string"), J::String(s)) => Value::str(s),
        (None | Some("bool"), J::Bool(b)) => Value::Bool(*b),
        (None | Some("int"), J::Number(n)) if n.is_i64() => Value::Int(n.as_i64().expect("i64")),
        (None | Some("float"), J::Number(n)) => {
            Value::float(n.as_f64().ok_or_else(|| bad("float"))?).map_err(|e| e.to_string())?
        }
        (None, J::Array(_) | J::Object(_)) | (Some("json"), _) => {
            // Same bytes as `Value::json(&v.to_string())`, without parsing them again.
            Value::json_raw(serde_json::value::to_raw_value(v).map_err(|e| e.to_string())?)
        }
        (Some("bytes"), J::String(s)) => Value::Bytes(unhex(s)?.into()),
        (Some(t @ ("none" | "string" | "bool" | "int" | "float" | "bytes")), _) => {
            return Err(bad(t));
        }
        (Some(t), _) => {
            return Err(format!(
                "unknown value type {t:?} (want string, int, float, bool, json, bytes or none)"
            ));
        }
    })
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    fn any_json() -> impl Strategy<Value = J> {
        let leaf = prop_oneof![
            Just(J::Null),
            any::<bool>().prop_map(J::from),
            any::<i64>().prop_map(J::from),
            any::<u64>().prop_map(J::from),
            any::<f64>()
                .prop_filter("finite", |f| f.is_finite())
                .prop_map(J::from),
            any::<String>().prop_map(J::from),
        ];
        leaf.prop_recursive(4, 64, 8, |inner| {
            prop_oneof![
                proptest::collection::vec(inner.clone(), 0..8).prop_map(J::Array),
                proptest::collection::btree_map(any::<String>(), inner, 0..8)
                    .prop_map(|m| J::Object(m.into_iter().collect())),
            ]
        })
    }

    /// The bytes stored for a JSON value are what the old two-parse path stored.
    fn same_as_before(v: &J) {
        let old = Value::json(&v.to_string()).unwrap();
        let new = parse_value(v, Some("json")).unwrap();
        let (Value::Json(a), Value::Json(b)) = (&old, &new) else {
            panic!("json values")
        };
        assert_eq!(a.get(), b.get());
        assert_eq!(old.size(), new.size());
    }

    proptest! {
        #[test]
        fn stored_json_is_unchanged(v in any_json()) {
            same_as_before(&v);
        }
    }

    #[test]
    fn hex_is_two_lowercase_digits_per_byte() {
        let all: Vec<u8> = (0..=255).collect();
        let want: String = all.iter().map(|x| format!("{x:02x}")).collect();
        assert_eq!(hex(&all), want);
        assert_eq!(unhex(&want).unwrap(), all);
        assert_eq!(hex(&[]), "");
    }

    #[test]
    fn stored_json_is_unchanged_on_odd_input() {
        for text in [
            r#"{"b":1,"a":2,"b":3}"#,
            r#"{"x":"\u0041\n\u00e9\ud83d\ude00\"\\"}"#,
            "[1e300,-0,-0.0,0.1,12345678901234567,1.7976931348623157e308,5e-324]",
            "[18446744073709551615,-9223372036854775808]",
            " { \"spaced\" : [ 1 , 2 ] } ",
            "\"just a string\"",
            "[[[[[[[[[[[[[[[[1]]]]]]]]]]]]]]]]",
        ] {
            same_as_before(&serde_json::from_str(text).unwrap());
        }
    }

    #[test]
    fn values() {
        let cases = [
            (json!("a"), None, Value::str("a")),
            (json!(3), None, Value::Int(3)),
            (json!(1.5), None, Value::Float(1.5)),
            (json!(3), Some("float"), Value::Float(3.0)),
            (json!(null), None, Value::None),
            (
                json!("6869"),
                Some("bytes"),
                Value::Bytes(b"hi".to_vec().into()),
            ),
            (json!("x"), Some("json"), Value::json("\"x\"").unwrap()),
        ];
        for (j, t, want) in cases {
            let got = parse_value(&j, t).unwrap();
            assert_eq!(got, want);
            if t != Some("float") {
                assert_eq!(value(&got), if t == Some("json") { json!("x") } else { j });
            }
        }
        assert!(parse_value(&json!({"a": 1}), None).unwrap().kind() == "json");
        assert!(parse_value(&json!("x"), Some("int")).is_err());
        assert!(parse_value(&json!(1), Some("nope")).is_err());
        assert!(unhex("abc").is_err() && unhex("zz").is_err());
        // Found by fuzzing: a multi-byte char panicked; a sign was accepted.
        assert!(unhex("\u{5ce}7").is_err());
        assert!(unhex("+f").is_err());
        assert_eq!(unhex("00fFa1").unwrap(), [0, 255, 161]);
    }
}
