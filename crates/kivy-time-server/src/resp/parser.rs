//! RESP request parsing (multibulk and inline) with limits checked before
//! allocating, and the RESP2 / RESP3 reply encoder.

use kivy_time_core::OpResult;
use serde_json::Value as J;

#[derive(Clone, Copy, Debug)]
pub struct Limits {
    /// One bulk string.
    pub bulk: usize,
    /// Items in one multibulk.
    pub items: usize,
    /// One inline command line.
    pub inline: usize,
}

/// A command's arguments and the bytes it took.
pub type Command = (Vec<Vec<u8>>, usize);

/// `<int>\r\n` starting at `at`: the number and the index after it.
fn line_int(b: &[u8], at: usize) -> Result<Option<(i64, usize)>, String> {
    let rest = &b[at.min(b.len())..];
    let Some(p) = rest.windows(2).position(|w| w == b"\r\n") else {
        return if rest.len() > 21 {
            Err("invalid length".into())
        } else {
            Ok(None)
        };
    };
    let n = std::str::from_utf8(&rest[..p])
        .ok()
        .and_then(|s| s.parse::<i64>().ok())
        .ok_or("invalid length")?;
    Ok(Some((n, at + p + 2)))
}

/// The command at the front of `b` and the bytes it took; `Ok(None)` until
/// it is complete. An empty command (`*0`, a blank line) is skipped by the caller.
///
/// # Errors
/// A protocol error or a limit; the connection should be closed.
pub fn parse(b: &[u8], l: &Limits) -> Result<Option<Command>, String> {
    let Some(&first) = b.first() else {
        return Ok(None);
    };
    if first != b'*' {
        let Some(end) = b.iter().position(|&c| c == b'\n') else {
            return if b.len() > l.inline {
                Err("too big inline request".into())
            } else {
                Ok(None)
            };
        };
        if end > l.inline {
            return Err("too big inline request".into());
        }
        let line = b[..end].strip_suffix(b"\r").unwrap_or(&b[..end]);
        let args: Vec<_> = line
            .split(|c| *c == b' ' || *c == b'\t')
            .filter(|a| !a.is_empty())
            .map(<[u8]>::to_vec)
            .collect();
        if args.len() > l.items {
            return Err("too many arguments".into());
        }
        return Ok(Some((args, end + 1)));
    }
    let Some((n, mut at)) = line_int(b, 1)? else {
        return Ok(None);
    };
    if n <= 0 {
        return Ok(Some((Vec::new(), at)));
    }
    let n = usize::try_from(n).map_err(|_| "invalid multibulk length")?;
    if n > l.items {
        return Err("invalid multibulk length".into());
    }
    let mut args = Vec::with_capacity(n.min(64));
    for _ in 0..n {
        let Some(&c) = b.get(at) else { return Ok(None) };
        if c != b'$' {
            return Err(format!("expected '$', got '{}'", char::from(c)));
        }
        let Some((len, next)) = line_int(b, at + 1)? else {
            return Ok(None);
        };
        let len = usize::try_from(len)
            .ok()
            .filter(|&n| n <= l.bulk)
            .ok_or("invalid bulk length")?;
        let Some(end) = next.checked_add(len) else {
            return Err("invalid bulk length".into());
        };
        if b.len() < end + 2 {
            return Ok(None);
        }
        if &b[end..end + 2] != b"\r\n" {
            return Err("bad bulk string terminator".into());
        }
        args.push(b[next..end].to_vec());
        at = end + 2;
    }
    Ok(Some((args, at)))
}

/// Reply writer; `v3` after `HELLO 3`.
#[derive(Debug, Default)]
pub struct W {
    pub buf: Vec<u8>,
    pub v3: bool,
}

impl W {
    fn line(&mut self, prefix: u8, s: &str) {
        self.buf.push(prefix);
        self.buf.extend(
            s.bytes()
                .map(|b| if b == b'\r' || b == b'\n' { b' ' } else { b }),
        );
        self.buf.extend_from_slice(b"\r\n");
    }
    pub fn simple(&mut self, s: &str) {
        self.line(b'+', s);
    }
    pub fn ok(&mut self) {
        self.simple("OK");
    }
    /// `CODE message`, e.g. `ERR syntax error`.
    pub fn err(&mut self, s: &str) {
        self.line(b'-', s);
    }
    pub fn int(&mut self, i: i64) {
        self.line(b':', &i.to_string());
    }
    pub fn bulk(&mut self, b: &[u8]) {
        self.line(b'$', &b.len().to_string());
        self.buf.extend_from_slice(b);
        self.buf.extend_from_slice(b"\r\n");
    }
    pub fn null(&mut self) {
        self.buf
            .extend_from_slice(if self.v3 { b"_\r\n" } else { b"$-1\r\n" });
    }
    pub fn arr(&mut self, n: usize) {
        self.line(b'*', &n.to_string());
    }
    /// RESP2: a flat array of keys and values.
    pub fn map(&mut self, n: usize) {
        if self.v3 {
            self.line(b'%', &n.to_string());
        } else {
            self.arr(2 * n);
        }
    }
    /// Out-of-band message (pub/sub): a push in RESP3, an array in RESP2.
    pub fn push(&mut self, n: usize) {
        if self.v3 {
            self.line(b'>', &n.to_string());
        } else {
            self.arr(n);
        }
    }
    pub fn boolean(&mut self, v: bool) {
        if self.v3 {
            self.line(b'#', if v { "t" } else { "f" });
        } else {
            self.int(i64::from(v));
        }
    }
    pub fn double(&mut self, f: f64) {
        if self.v3 {
            self.line(b',', &f.to_string());
        } else {
            self.bulk(f.to_string().as_bytes());
        }
    }
    /// `routes::result_json(r)` as RESP without building the JSON: the same
    /// keys in the same (sorted) order, numbers as `json` writes them.
    pub fn result(&mut self, r: &OpResult) {
        let (k, v) = match r {
            OpResult::Put { rev, time, seq } => {
                self.map(3);
                self.bulk(b"entry_id");
                self.bulk(format!("{}:{}", time.0, seq).as_bytes());
                self.bulk(b"rev");
                self.uint(*rev);
                self.bulk(b"seq");
                self.uint(u64::from(*seq));
                return;
            }
            OpResult::Deleted { rev, existed } => {
                self.map(2);
                self.bulk(b"deleted");
                self.boolean(*existed);
                self.bulk(b"rev");
                self.uint(*rev);
                return;
            }
            OpResult::Txn { rev, results } => {
                self.map(2);
                self.bulk(b"results");
                self.arr(results.len());
                results.iter().for_each(|x| self.result(x));
                self.bulk(b"rev");
                self.uint(*rev);
                return;
            }
            OpResult::Swept { rev, removed } => ((&b"removed"[..], *removed), *rev),
            OpResult::Count { rev, n } => ((&b"count"[..], *n), *rev),
            OpResult::Fired { rev, events } => ((&b"fired"[..], events.len() as u64), *rev),
        };
        // `k` sorts before "rev" in all three.
        self.map(2);
        self.bulk(k.0);
        self.uint(k.1);
        self.bulk(b"rev");
        self.uint(v);
    }

    /// An unsigned JSON number as `json` writes it: a double past `i64::MAX`.
    fn uint(&mut self, n: u64) {
        match i64::try_from(n) {
            Ok(i) => self.int(i),
            #[allow(clippy::cast_precision_loss)] // what serde_json's `as_f64` gives
            Err(_) => self.double(n as f64),
        }
    }

    /// JSON as native RESP: objects → maps, arrays → arrays, and so on.
    pub fn json(&mut self, j: &J) {
        match j {
            J::Null => self.null(),
            J::Bool(b) => self.boolean(*b),
            J::Number(n) => match n.as_i64() {
                Some(i) => self.int(i),
                None => self.double(n.as_f64().unwrap_or(f64::NAN)),
            },
            J::String(s) => self.bulk(s.as_bytes()),
            J::Array(a) => {
                self.arr(a.len());
                a.iter().for_each(|x| self.json(x));
            }
            J::Object(o) => {
                self.map(o.len());
                for (k, v) in o {
                    self.bulk(k.as_bytes());
                    self.json(v);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;
    use crate::http::routes::result_json;
    use kivy_time_core::time::Nanos;
    use kivy_time_core::{Event, EventId, Value};
    use std::sync::Arc;

    fn results() -> Vec<OpResult> {
        let ev = Arc::new(Event {
            id: EventId {
                shard: 0,
                rev: 1,
                idx: 0,
            },
            key: Arc::from("k"),
            seq: 0,
            time: Nanos(1),
            value: Value::None,
            fired_at: Nanos(2),
            late_by_ns: 0,
            missed: 0,
            delivery_count: 0,
        });
        let mut v = Vec::new();
        for n in [0, 1, i64::MAX as u64, i64::MAX as u64 + 1, u64::MAX] {
            v.push(OpResult::Put {
                rev: n,
                time: Nanos(-5),
                seq: u32::MAX,
            });
            v.push(OpResult::Put {
                rev: n,
                time: Nanos(i64::MAX),
                seq: 0,
            });
            v.push(OpResult::Deleted {
                rev: n,
                existed: true,
            });
            v.push(OpResult::Deleted {
                rev: n,
                existed: false,
            });
            v.push(OpResult::Swept { rev: n, removed: n });
            v.push(OpResult::Count { rev: 1, n });
            v.push(OpResult::Fired {
                rev: n,
                events: vec![ev.clone(); 3],
            });
        }
        let flat = v.clone();
        v.push(OpResult::Txn {
            rev: 9,
            results: flat.clone(),
        });
        v.push(OpResult::Txn {
            rev: u64::MAX,
            results: vec![],
        });
        v.push(OpResult::Txn {
            rev: 1,
            results: vec![OpResult::Txn {
                rev: 2,
                results: flat,
            }],
        });
        v
    }

    #[test]
    fn result_is_the_json_reply_byte_for_byte() {
        for v3 in [false, true] {
            for r in results() {
                let (mut a, mut b) = (W { buf: vec![], v3 }, W { buf: vec![], v3 });
                a.json(&result_json(&r));
                b.result(&r);
                assert_eq!(
                    String::from_utf8_lossy(&a.buf),
                    String::from_utf8_lossy(&b.buf),
                    "{r:?} v3={v3}"
                );
            }
        }
    }

    const L: Limits = Limits {
        bulk: 1024,
        items: 100,
        inline: 64,
    };

    #[test]
    fn inline_respects_the_item_limit() {
        // Found by fuzzing: inline commands were only limited by length.
        let line = format!("{}\n", "a ".repeat(31));
        let l = Limits { items: 30, ..L };
        assert!(parse(line.as_bytes(), &l).is_err());
        assert_eq!(parse(line.as_bytes(), &L).unwrap().unwrap().0.len(), 31);
    }

    #[test]
    fn requests() {
        let p = |b: &[u8]| parse(b, &L);
        assert_eq!(
            p(b"*2\r\n$3\r\nGET\r\n$1\r\nk\r\n").unwrap(),
            Some((vec![b"GET".to_vec(), b"k".to_vec()], 20))
        );
        assert_eq!(p(b"*2\r\n$3\r\nGET\r\n$1\r\n").unwrap(), None, "incomplete");
        assert_eq!(p(b"*2\r\n$3\r\nGET").unwrap(), None);
        assert_eq!(
            p(b"PING  x\r\n").unwrap(),
            Some((vec![b"PING".to_vec(), b"x".to_vec()], 9))
        );
        assert_eq!(p(b"*0\r\n").unwrap(), Some((vec![], 4)));
        assert_eq!(p(b"*-1\r\n").unwrap(), Some((vec![], 5)));
        assert_eq!(p(b"\r\n").unwrap(), Some((vec![], 2)));
        // Limits fail before any allocation or wait for more data.
        assert!(p(b"*101\r\n").is_err());
        assert!(p(b"*1\r\n$1025\r\n").is_err());
        assert!(p(b"*1\r\n$-5\r\n").is_err());
        assert!(p(b"*1\r\n$99999999999999999999999\r\n").is_err());
        assert!(
            p(&[b'x'; 65]).is_err(),
            "inline without newline past the limit"
        );
        assert!(p(b"*1\r\n:3\r\n").is_err());
        assert!(p(b"*1\r\n$1\r\nab\r\n").is_err(), "terminator");
        assert!(p(b"*abc\r\n").is_err());
    }

    #[test]
    fn replies() {
        let mut w = W::default();
        w.json(&serde_json::json!({"a": [1, "x", null, true, 1.5]}));
        assert_eq!(
            w.buf,
            b"*2\r\n$1\r\na\r\n*5\r\n:1\r\n$1\r\nx\r\n$-1\r\n:1\r\n$3\r\n1.5\r\n"
        );
        let mut w = W {
            buf: Vec::new(),
            v3: true,
        };
        w.json(&serde_json::json!({"a": [null, true, 1.5]}));
        assert_eq!(w.buf, b"%1\r\n$1\r\na\r\n*3\r\n_\r\n#t\r\n,1.5\r\n");
        let mut w = W::default();
        w.err("ERR bad\r\nthing");
        assert_eq!(w.buf, b"-ERR bad  thing\r\n");
    }

    proptest! {
        // The fuzz target's property, run in tests: any input parses, waits
        // or errors, never panics, and never claims more bytes than it has.
        #[test]
        fn never_panics(b in proptest::collection::vec(any::<u8>(), 0..256)) {
            if let Ok(Some((_, n))) = parse(&b, &L) {
                prop_assert!(n <= b.len() && n > 0);
            }
        }

        #[test]
        fn round_trips(args in proptest::collection::vec(proptest::collection::vec(any::<u8>(), 0..40), 1..8)) {
            let mut b = format!("*{}\r\n", args.len()).into_bytes();
            for a in &args {
                b.extend(format!("${}\r\n", a.len()).bytes());
                b.extend(a);
                b.extend(b"\r\n");
            }
            prop_assert_eq!(parse(&b, &L).unwrap(), Some((args, b.len())));
        }
    }
}
