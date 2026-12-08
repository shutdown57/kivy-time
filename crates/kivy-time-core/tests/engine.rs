use std::sync::Arc;

use kivy_time_core::time::Nanos;
use kivy_time_core::time::TimeRange;
use kivy_time_core::{
    Check, Cond, EntryState, Error, HistoryQuery, Key, Limits, MemoryEngine, Mode, Op, OpResult,
    Value,
};

const NOW: Nanos = Nanos(1_000_000);

fn k(s: &str) -> Key {
    Arc::from(s)
}

fn eng() -> MemoryEngine {
    MemoryEngine::new(Limits::default())
}

fn run(e: &mut MemoryEngine, op: Op) -> Result<OpResult, Error> {
    run_at(e, op, NOW)
}

fn run_at(e: &mut MemoryEngine, op: Op, now: Nanos) -> Result<OpResult, Error> {
    let mut out = Vec::new();
    e.apply(&mut vec![op], now, &mut out);
    e.snapshot().check_invariants().unwrap();
    assert_eq!(
        e.reader().load().rev(),
        e.snapshot().rev(),
        "published after apply"
    );
    out.pop().unwrap()
}

fn set(key: &str, t: i64, v: i64) -> Op {
    Op::Set {
        key: k(key),
        time: Nanos(t),
        value: Value::Int(v),
        fire: false,
        mode: None,
    }
}

fn set_mode(key: &str, t: i64, v: i64, mode: Mode) -> Op {
    Op::Set {
        key: k(key),
        time: Nanos(t),
        value: Value::Int(v),
        fire: false,
        mode: Some(mode),
    }
}

fn append(key: &str, t: i64, v: i64) -> Op {
    Op::Append {
        key: k(key),
        time: Nanos(t),
        value: Value::Int(v),
        fire: false,
    }
}

fn all(q_limit: usize) -> HistoryQuery {
    HistoryQuery {
        limit: q_limit,
        ..HistoryQuery::default()
    }
}

fn values(e: &MemoryEngine, key: &str) -> Vec<i64> {
    let s = e.reader().load_full();
    s.history(key, &all(100))
        .unwrap()
        .items
        .iter()
        .map(|en| match en.value {
            Value::Int(i) => i,
            _ => panic!(),
        })
        .collect()
}

#[test]
fn single_set_replaces_and_tracks_revisions() {
    let mut e = eng();
    assert_eq!(
        run(&mut e, set("a", 5, 1)),
        Ok(OpResult::Put {
            rev: 1,
            time: Nanos(5),
            seq: 0
        })
    );
    assert_eq!(
        run(&mut e, set("b", 6, 1)),
        Ok(OpResult::Put {
            rev: 2,
            time: Nanos(6),
            seq: 0
        })
    );
    assert_eq!(
        run(&mut e, set("a", 7, 2)),
        Ok(OpResult::Put {
            rev: 3,
            time: Nanos(7),
            seq: 1
        })
    );
    let s = e.reader().load_full();
    let a = s.get("a").unwrap();
    assert_eq!((a.create_rev, a.mod_rev, a.version), (1, 3, 2));
    assert_eq!(a.latest().time, Nanos(7));
    assert_eq!(values(&e, "a"), [2]);
    assert_eq!(s.stats().entries, 2, "the old entry left the time index");
}

#[test]
fn firing_rule() {
    let mut e = eng();
    run(&mut e, set("future", NOW.0 + 1, 0)).unwrap();
    run(&mut e, set("past", NOW.0, 0)).unwrap();
    run(
        &mut e,
        Op::Set {
            key: k("forced"),
            time: Nanos(1),
            value: Value::None,
            fire: true,
            mode: None,
        },
    )
    .unwrap();
    let s = e.reader().load_full();
    assert_eq!(s.get("future").unwrap().latest().state, EntryState::Pending);
    assert_eq!(s.get("past").unwrap().latest().state, EntryState::Silent);
    assert_eq!(s.get("forced").unwrap().latest().state, EntryState::Pending);
    let due: Vec<_> = s
        .next_due(10)
        .into_iter()
        .map(|(k, _)| k.to_string())
        .collect();
    assert_eq!(due, ["forced", "future"], "ordered by due time");
}

#[test]
fn history_mode_appends_and_converts() {
    let mut e = eng();
    run(&mut e, set("h", 10, 1)).unwrap();
    assert!(
        matches!(run(&mut e, append("h", 20, 2)), Err(Error::Conflict(_))),
        "append on single"
    );
    run(&mut e, set_mode("h", 20, 2, Mode::HISTORY)).unwrap();
    run(&mut e, set("h", 15, 3)).unwrap();
    run(&mut e, append("h", 15, 4)).unwrap();
    assert_eq!(values(&e, "h"), [1, 3, 4, 2], "ordered by (time, seq)");
    assert!(matches!(
        run(&mut e, set_mode("h", 1, 1, Mode::Single)),
        Err(Error::Conflict(_))
    ));
    let s = e.reader().load_full();
    assert_eq!(s.get("h").unwrap().latest().time, Nanos(20));
    // append creates a history key
    run(&mut e, append("new", 1, 1)).unwrap();
    assert!(matches!(
        e.snapshot().get("new").unwrap().mode,
        Mode::History { .. }
    ));
}

#[test]
fn history_queries() {
    let mut e = eng();
    run(&mut e, set_mode("h", 0, 0, Mode::HISTORY)).unwrap();
    for i in 1..10 {
        run(&mut e, append("h", i * 10, i)).unwrap();
    }
    let s = e.reader().load_full();
    let page = s.history("h", &all(4)).unwrap();
    assert_eq!(page.items.len(), 4);
    assert_eq!(page.next, Some((Nanos(30), 3)));
    let page2 = s
        .history(
            "h",
            &HistoryQuery {
                after: page.next,
                limit: 100,
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(page2.items.first().unwrap().time, Nanos(40));
    assert_eq!(page2.next, None);

    let r = TimeRange {
        start: Nanos(25),
        end: Nanos(55),
    };
    let q = HistoryQuery {
        range: Some(r),
        limit: 100,
        ..Default::default()
    };
    let times: Vec<_> = s
        .history("h", &q)
        .unwrap()
        .items
        .iter()
        .map(|e| e.time.0)
        .collect();
    assert_eq!(times, [30, 40, 50]);
    let q = HistoryQuery {
        range: Some(r),
        limit: 2,
        reverse: true,
        ..Default::default()
    };
    let p = s.history("h", &q).unwrap();
    assert_eq!(
        p.items.iter().map(|e| e.time.0).collect::<Vec<_>>(),
        [50, 40]
    );
    let q = HistoryQuery {
        range: Some(r),
        limit: 2,
        reverse: true,
        after: p.next,
    };
    assert_eq!(
        s.history("h", &q)
            .unwrap()
            .items
            .iter()
            .map(|e| e.time.0)
            .collect::<Vec<_>>(),
        [30]
    );
    assert!(matches!(
        s.history("nope", &all(1)),
        Err(Error::NotFound(_))
    ));
}

#[test]
fn range_keys_and_pagination() {
    let mut e = eng();
    for (i, key) in ["user:1", "user:2", "user:3", "job:1", "userx"]
        .iter()
        .enumerate()
    {
        run(&mut e, set(key, i64::try_from(i).unwrap() * 10, 0)).unwrap();
    }
    let s = e.reader().load_full();
    let p = s.keys("user:", None, 2);
    assert_eq!(
        p.items.iter().map(AsRef::as_ref).collect::<Vec<_>>(),
        ["user:1", "user:2"]
    );
    let p = s.keys("user:", p.next.as_deref(), 2);
    assert_eq!(
        p.items.iter().map(AsRef::as_ref).collect::<Vec<_>>(),
        ["user:3"]
    );
    assert_eq!(p.next, None);
    assert_eq!(s.keys("", None, 100).items.len(), 5);

    let r = TimeRange {
        start: Nanos(10),
        end: Nanos(40),
    };
    let p = s.range(r, None, 2);
    assert_eq!(
        p.items.iter().map(|(k, _)| k.as_ref()).collect::<Vec<_>>(),
        ["user:2", "user:3"]
    );
    let p = s.range(r, p.next, 2);
    assert_eq!(
        p.items.iter().map(|(k, _)| k.as_ref()).collect::<Vec<_>>(),
        ["job:1"]
    );
    assert_eq!(p.next, None);
}

#[test]
fn delete_key_and_entry() {
    let mut e = eng();
    assert_eq!(
        run(&mut e, Op::Del { key: k("x") }),
        Ok(OpResult::Deleted {
            rev: 0,
            existed: false
        })
    );
    run(&mut e, set_mode("h", 1, 1, Mode::HISTORY)).unwrap();
    run(&mut e, append("h", 2, 2)).unwrap();
    assert_eq!(
        run(
            &mut e,
            Op::DelEntry {
                key: k("h"),
                time: Nanos(1),
                seq: 0
            }
        ),
        Ok(OpResult::Deleted {
            rev: 3,
            existed: true
        })
    );
    assert_eq!(values(&e, "h"), [2]);
    assert!(matches!(
        run(
            &mut e,
            Op::DelEntry {
                key: k("h"),
                time: Nanos(1),
                seq: 0
            }
        ),
        Err(Error::NotFound(_))
    ));
    run(
        &mut e,
        Op::DelEntry {
            key: k("h"),
            time: Nanos(2),
            seq: 1,
        },
    )
    .unwrap();
    assert!(
        !e.snapshot().exists("h"),
        "the last entry takes the key with it"
    );
    run(&mut e, set("s", 1, 1)).unwrap();
    assert_eq!(
        run(&mut e, Op::Del { key: k("s") }),
        Ok(OpResult::Deleted {
            rev: 6,
            existed: true
        })
    );
    assert_eq!(e.snapshot().stats().entries, 0);
    // a recreated key starts over
    run(&mut e, set("s", 1, 1)).unwrap();
    let s = e.snapshot().get("s").unwrap();
    assert_eq!((s.create_rev, s.version), (7, 1));
}

#[test]
fn retention() {
    let mut e = eng();
    let m = Mode::History {
        max_entries: Some(3),
        max_age_ns: None,
    };
    run(&mut e, set_mode("h", 1, 1, m)).unwrap();
    for i in 2..=5 {
        run(&mut e, append("h", i, i)).unwrap();
    }
    assert_eq!(values(&e, "h"), [3, 4, 5]);
    // an old write is kept even though it is the oldest
    run(&mut e, append("h", 0, 0)).unwrap();
    assert_eq!(values(&e, "h"), [0, 4, 5]);

    let m = Mode::History {
        max_entries: None,
        max_age_ns: Some(100),
    };
    run(&mut e, set_mode("a", 950_000, 1, m)).unwrap();
    run(&mut e, append("a", 999_950, 2)).unwrap();
    assert_eq!(values(&e, "a"), [2], "older than now - max_age");
    let r = run_at(&mut e, Op::RetentionSweep, Nanos(NOW.0 + 100)).unwrap();
    assert!(matches!(r, OpResult::Swept { removed: 1, .. }));
    assert!(
        !e.snapshot().exists("a"),
        "a history emptied by the sweep is deleted"
    );
    let r = run(&mut e, Op::RetentionSweep).unwrap();
    assert!(matches!(r, OpResult::Swept { removed: 0, .. }));

    assert!(matches!(
        run(
            &mut e,
            set_mode(
                "z",
                1,
                1,
                Mode::History {
                    max_entries: Some(0),
                    max_age_ns: None
                }
            )
        ),
        Err(Error::InvalidArgument(_))
    ));
}

#[test]
fn txn_and_cas() {
    let mut e = eng();
    run(&mut e, set("a", 1, 1)).unwrap();
    // cas with the right mod_rev
    let r = run(&mut e, Op::cas(k("a"), 1, set("a", 2, 2))).unwrap();
    assert_eq!(
        r,
        OpResult::Txn {
            rev: 2,
            results: vec![OpResult::Put {
                rev: 2,
                time: Nanos(2),
                seq: 1
            }]
        }
    );
    // stale mod_rev
    assert!(matches!(
        run(&mut e, Op::cas(k("a"), 1, set("a", 3, 3))),
        Err(Error::Conflict(_))
    ));
    // create-if-absent
    run(&mut e, Op::cas(k("b"), 0, set("b", 1, 1))).unwrap();
    assert!(matches!(
        run(&mut e, Op::cas(k("b"), 0, set("b", 1, 1))),
        Err(Error::Conflict(_))
    ));
    // value condition + several ops under one rev
    let t = Op::Txn {
        conds: vec![Cond {
            key: k("a"),
            check: Check::Value(Value::Int(2)),
        }],
        ops: vec![set("a", 9, 9), set("c", 9, 9), Op::Del { key: k("b") }],
    };
    let OpResult::Txn { rev, results } = run(&mut e, t).unwrap() else {
        panic!()
    };
    assert_eq!(rev, 4);
    assert!(results.iter().all(|r| matches!(
        r,
        OpResult::Put { rev: 4, .. } | OpResult::Deleted { rev: 4, .. }
    )));
    // all-or-nothing: a failing op rolls back the earlier ones
    let before = e.snapshot().stats();
    let t = Op::Txn {
        conds: vec![],
        ops: vec![set("d", 1, 1), append("a", 1, 1)],
    };
    assert!(matches!(run(&mut e, t), Err(Error::Conflict(_))));
    assert!(!e.snapshot().exists("d"));
    assert_eq!(e.snapshot().stats(), before);
    // nesting is refused
    let nested = Op::Txn {
        conds: vec![],
        ops: vec![Op::Txn {
            conds: vec![],
            ops: vec![],
        }],
    };
    assert!(matches!(
        run(&mut e, nested),
        Err(Error::InvalidArgument(_))
    ));
}

#[test]
fn limits() {
    let mut e = MemoryEngine::new(Limits {
        key_max_bytes: 4,
        value_max_bytes: 3,
        txn_max_ops: 2,
        ..Limits::default()
    });
    assert!(matches!(
        run(&mut e, set("12345", 1, 1)),
        Err(Error::TooLarge(_))
    ));
    assert!(matches!(
        run(&mut e, set("", 1, 1)),
        Err(Error::InvalidArgument(_))
    ));
    assert!(matches!(
        run(&mut e, set("a\nb", 1, 1)),
        Err(Error::InvalidArgument(_))
    ));
    let big = Op::Set {
        key: k("a"),
        time: Nanos(1),
        value: Value::str("abcd"),
        fire: false,
        mode: None,
    };
    assert!(matches!(run(&mut e, big), Err(Error::TooLarge(_))));
    let t = Op::Txn {
        conds: vec![],
        ops: vec![set("a", 1, 1), set("b", 1, 1), set("c", 1, 1)],
    };
    assert!(matches!(run(&mut e, t), Err(Error::TooLarge(_))));
    assert_eq!(e.snapshot().rev(), 0, "nothing applied");
}

#[test]
fn batch_publishes_once_and_reports_each_op() {
    let mut e = eng();
    let reader = e.reader();
    let mut ops = vec![set("a", 1, 1), append("a", 2, 2), set("b", 1, 1)];
    let mut out = Vec::new();
    e.apply(&mut ops, NOW, &mut out);
    assert!(ops.is_empty(), "drained for reuse");
    assert_eq!(out.len(), 3);
    assert!(out[1].is_err());
    assert_eq!(reader.load().rev(), 2);
    assert_eq!(reader.load().stats().keys, 2);
}
