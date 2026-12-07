//! `Idempotency-Key` (IETF draft): the first response for (token, key) is
//! kept for a TTL and replayed; the same key with another body is 422; a
//! key still in progress is 409.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

#[derive(Debug)]
enum Slot {
    Busy {
        hash: String,
    },
    Done {
        hash: String,
        status: u16,
        body: String,
        at: Instant,
    },
}

type Slots = HashMap<(String, String), Slot>;

#[derive(Debug, PartialEq, Eq)]
pub enum Begin {
    New,
    Replay { status: u16, body: String },
    Busy,
    Mismatch,
}

// ponytail: in memory, so replays are lost on restart; persist next to the
// WAL if clients rely on retries across restarts.
#[derive(Debug)]
pub struct Store {
    ttl: Duration,
    /// Slots by (token, key), and the last sweep.
    map: Mutex<(Slots, Instant)>,
}

impl Store {
    pub fn new(ttl: Duration) -> Self {
        Self {
            ttl,
            map: Mutex::new((HashMap::new(), Instant::now())),
        }
    }

    pub fn begin(&self, who: &str, key: &str, hash: &str) -> Begin {
        let mut g = self.map.lock().expect("idem");
        let (map, swept) = &mut *g;
        if swept.elapsed() > Duration::from_secs(60) {
            map.retain(|_, s| !matches!(s, Slot::Done { at, .. } if at.elapsed() > self.ttl));
            *swept = Instant::now();
        }
        let k = (who.to_owned(), key.to_owned());
        match map.get(&k) {
            Some(Slot::Done {
                hash: h,
                status,
                body,
                at,
            }) if at.elapsed() <= self.ttl => {
                if h == hash {
                    Begin::Replay {
                        status: *status,
                        body: body.clone(),
                    }
                } else {
                    Begin::Mismatch
                }
            }
            Some(Slot::Busy { hash: h }) => {
                if h == hash {
                    Begin::Busy
                } else {
                    Begin::Mismatch
                }
            }
            _ => {
                map.insert(
                    k,
                    Slot::Busy {
                        hash: hash.to_owned(),
                    },
                );
                Begin::New
            }
        }
    }

    /// Frees a key whose request never finished (timed out, or the client
    /// went away): a retry runs again rather than getting 409 forever.
    pub fn abandon(&self, who: &str, key: &str) {
        let mut g = self.map.lock().expect("idem");
        let k = (who.to_owned(), key.to_owned());
        if matches!(g.0.get(&k), Some(Slot::Busy { .. })) {
            g.0.remove(&k);
        }
    }

    /// Keeps the response (server errors are not kept: a retry may succeed).
    pub fn finish(&self, who: &str, key: &str, status: u16, body: String) {
        let mut g = self.map.lock().expect("idem");
        let k = (who.to_owned(), key.to_owned());
        if status >= 500 {
            g.0.remove(&k);
        } else if let Some(Slot::Busy { hash }) = g.0.remove(&k) {
            g.0.insert(
                k,
                Slot::Done {
                    hash,
                    status,
                    body,
                    at: Instant::now(),
                },
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replay() {
        let s = Store::new(Duration::from_secs(60));
        assert_eq!(s.begin("t", "k", "h1"), Begin::New);
        assert_eq!(s.begin("t", "k", "h1"), Begin::Busy);
        assert_eq!(s.begin("t", "k", "h2"), Begin::Mismatch);
        s.finish("t", "k", 200, "{}".into());
        assert_eq!(
            s.begin("t", "k", "h1"),
            Begin::Replay {
                status: 200,
                body: "{}".into()
            }
        );
        assert_eq!(s.begin("t", "k", "h2"), Begin::Mismatch);
        assert_eq!(s.begin("other", "k", "h2"), Begin::New, "per token");
        assert_eq!(s.begin("t", "e", "h"), Begin::New);
        s.finish("t", "e", 503, String::new());
        assert_eq!(s.begin("t", "e", "h"), Begin::New, "5xx not kept");
        s.abandon("t", "e");
        assert_eq!(s.begin("t", "e", "h"), Begin::New, "abandoned: free again");
        s.finish("t", "e", 200, String::new());
        s.abandon("t", "e");
        assert!(
            matches!(s.begin("t", "e", "h"), Begin::Replay { .. }),
            "a kept response stays"
        );
        let short = Store::new(Duration::ZERO);
        short.begin("t", "k", "h");
        short.finish("t", "k", 200, String::new());
        std::thread::sleep(Duration::from_millis(2));
        assert_eq!(short.begin("t", "k", "h"), Begin::New, "expired");
    }
}
