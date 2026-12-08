use super::*;
use kivy_time_core::Value;
use proptest::prelude::*;

fn k(s: &str) -> Key {
    Arc::from(s)
}

fn ev() -> Arc<Event> {
    Arc::new(Event {
        id: EventId {
            shard: 3,
            rev: 9,
            idx: 1,
        },
        key: k("a"),
        seq: 2,
        time: Nanos(5),
        value: Value::Int(7),
        fired_at: Nanos(6),
        late_by_ns: 1,
        missed: 4,
        delivery_count: 2,
    })
}

fn entry() -> Entry {
    Entry {
        time: Nanos(-1),
        seq: 3,
        value: Value::str("v"),
        state: EntryState::Silent,
    }
}

#[test]
fn requests_roundtrip() {
    let id = EventId {
        shard: 1,
        rev: 2,
        idx: 3,
    };
    let reqs = vec![
        Request::Hello(Hello {
            min_ver: 1,
            max_ver: 2,
            features: 5,
            token: Some("t".into()),
        }),
        Request::Hello(Hello {
            min_ver: 1,
            max_ver: 1,
            features: 0,
            token: None,
        }),
        Request::Write {
            durability: Durability::Sync,
            ops: vec![
                Op::Del { key: k("x") },
                Op::Defer {
                    key: k("y"),
                    to: Nanos(3),
                },
            ],
        },
        Request::Get { key: k("g") },
        Request::History {
            key: k("h"),
            range: Some(TimeRange {
                start: Nanos(1),
                end: Nanos(2),
            }),
            after: Some((Nanos(1), 2)),
            limit: 5,
            reverse: true,
        },
        Request::History {
            key: k("h"),
            range: None,
            after: None,
            limit: 0,
            reverse: false,
        },
        Request::Range {
            range: TimeRange {
                start: Nanos(1),
                end: Nanos(9),
            },
            after: Some((Nanos(2), k("c"), 1)),
            limit: 7,
        },
        Request::Next { n: 4 },
        Request::Keys {
            prefix: "p".into(),
            after: Some("q".into()),
            limit: 2,
        },
        Request::Stats,
        Request::Health,
        Request::Watch {
            filter: Filter::Prefix("a/".into()),
            from: Some(Cursor(vec![(1, 2), (3, 0)])),
            credit: 64,
        },
        Request::Watch {
            filter: Filter::Key(k("a")),
            from: None,
            credit: 1,
        },
        Request::Credit { n: 10 },
        Request::Cancel,
        Request::SubCreate {
            name: "s".into(),
            cfg: SubConfig::default(),
        },
        Request::SubDelete { name: "s".into() },
        Request::SubList,
        Request::SubInfo { name: "s".into() },
        Request::Fetch {
            name: "s".into(),
            consumer: "c".into(),
            max: 3,
        },
        Request::Ack {
            name: "s".into(),
            id,
        },
        Request::Nack {
            name: "s".into(),
            id,
            delay: Some(Duration::from_millis(5)),
        },
        Request::Nack {
            name: "s".into(),
            id,
            delay: None,
        },
        Request::Claim {
            name: "s".into(),
            consumer: "c".into(),
            min_idle: Duration::from_secs(1),
            max: 9,
        },
        Request::Dlq { name: "s".into() },
        Request::DlqApply {
            name: "s".into(),
            ids: vec![id],
            action: DlqAction::Purge,
        },
    ];
    for (i, r) in reqs.iter().enumerate() {
        let id = u32::try_from(i).unwrap();
        let f = split(&r.encode(id), DEFAULT_MAX_FRAME).unwrap();
        assert_eq!(f.req_id, id);
        assert_eq!(&Request::decode(&f).unwrap(), r);
    }
}

#[test]
fn responses_roundtrip() {
    let resps = vec![
        Response::Welcome(Welcome {
            ver: 1,
            features: 0,
            max_frame: 9,
            key_max: 1,
            value_max: 2,
            server_version: "x".into(),
        }),
        Response::Results(vec![
            Ok(OpResult::Put {
                rev: 1,
                time: Nanos(2),
                seq: 3,
            }),
            Ok(OpResult::Txn {
                rev: 2,
                results: vec![OpResult::Deleted {
                    rev: 2,
                    existed: true,
                }],
            }),
            Ok(OpResult::Fired {
                rev: 3,
                events: vec![ev()],
            }),
            Ok(OpResult::Count { rev: 1, n: 2 }),
            Ok(OpResult::Swept { rev: 1, removed: 2 }),
            Err(WireError::new(Code::Conflict, "nope")),
        ]),
        Response::Key(None),
        Response::Entries {
            items: vec![entry()],
            next: Some((Nanos(1), 1)),
        },
        Response::KeyedEntries {
            items: vec![(k("a"), entry())],
            next: Some((Nanos(1), k("a"), 0)),
        },
        Response::Keys {
            items: vec![k("a")],
            next: Some(k("a")),
        },
        Response::Stats(Stats {
            rev: 1,
            keys: 2,
            entries: 3,
            pending: 4,
        }),
        Response::Event(ev()),
        Response::Lagged(3),
        Response::Reset { shard: 2 },
        Response::End,
        Response::Events(vec![ev(), ev()]),
        Response::Subs(vec![("s".into(), SubConfig::default())]),
        Response::SubInfo(SubInfo {
            config: Some(SubConfig::default()),
            pending: 1,
            inflight: 2,
            dlq: 3,
        }),
        Response::Bool(true),
        Response::Count(5),
        Response::Ok {
            server_version: "1".into(),
        },
        Response::Error(WireError::new(Code::Timeout, "slow")),
        Response::Revs(vec![1, 2]),
    ];
    for r in &resps {
        let f = split(&r.encode(77), DEFAULT_MAX_FRAME).unwrap();
        assert_eq!(&Response::decode(&f).unwrap(), r);
    }
}

#[test]
fn limits_and_codes() {
    assert_eq!(
        check_len(DEFAULT_MAX_FRAME + 1, DEFAULT_MAX_FRAME)
            .unwrap_err()
            .code,
        Code::TooLarge
    );
    assert!(check_len(3, DEFAULT_MAX_FRAME).is_err());
    for c in Code::ALL {
        assert_eq!(Code::from_u16(c as u16), c);
    }
    assert_eq!(
        WireError::from(&Error::NotFound("key \"a\"".into())).message,
        "key \"a\""
    );
    // A trailing byte is rejected.
    let mut b = Request::Stats.encode(1);
    b.push(0);
    let len = u32::try_from(b.len() - 4).unwrap();
    b[..4].copy_from_slice(&len.to_le_bytes());
    assert!(Request::decode(&split(&b, DEFAULT_MAX_FRAME).unwrap()).is_err());
}

proptest! {
    /// Stand-in for the `frame` / `handshake` fuzz targets (cargo-fuzz in P16).
    #[test]
    fn decoding_never_panics(bytes in proptest::collection::vec(any::<u8>(), 0..200), kind in any::<u8>()) {
        let f = Frame { kind, flags: 0, req_id: 1, payload: bytes.clone() };
        let _ = Request::decode(&f);
        let _ = Response::decode(&f);
        let _ = split(&bytes, 1 << 10);
    }
}
