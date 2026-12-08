//! State-machine test: random op sequences against a `BTreeMap` model.

use std::collections::BTreeMap;
use std::sync::Arc;

use kivy_time_core::time::Nanos;
use kivy_time_core::{
    Check, Cond, EntryState, HistoryQuery, Limits, MemoryEngine, Mode, Op, OpResult, Value,
};
use proptest::prelude::*;

const NOW: i64 = 10;

#[derive(Clone, Debug, Default)]
struct MKey {
    history: Option<Option<u64>>, // None = single; Some(max_entries)
    entries: BTreeMap<(i64, u32), (i64, bool)>, // (value, pending)
    next_seq: u32,
    create_rev: u64,
    mod_rev: u64,
    version: u64,
}

#[derive(Clone, Debug, Default)]
struct Model {
    rev: u64,
    keys: BTreeMap<String, MKey>,
}

fn int(v: &Value) -> i64 {
    match v {
        Value::Int(i) => *i,
        _ => unreachable!(),
    }
}

impl Model {
    /// Returns Err(code) like the engine, and whether anything changed.
    fn write(&mut self, op: &Op, rev: u64) -> Result<bool, &'static str> {
        match op {
            Op::Set {
                key,
                time,
                value,
                fire,
                mode,
            } => self.put(key, time.0, int(value), *fire, *mode, false, rev),
            Op::Append {
                key,
                time,
                value,
                fire,
            } => self.put(key, time.0, int(value), *fire, None, true, rev),
            Op::Del { key } => Ok(self.keys.remove(&**key).is_some()),
            Op::DelEntry { key, time, seq } => {
                let k = self.keys.get_mut(&**key).ok_or("NOT_FOUND")?;
                k.entries.remove(&(time.0, *seq)).ok_or("NOT_FOUND")?;
                if k.entries.is_empty() {
                    self.keys.remove(&**key);
                } else {
                    k.mod_rev = rev;
                    k.version += 1;
                }
                Ok(true)
            }
            Op::RetentionSweep => Ok(false), // no max_age in this model
            // Covered by tests/repeat.rs (Load: tests/db.rs); not generated here.
            Op::Txn { .. }
            | Op::Load { .. }
            | Op::Repeat { .. }
            | Op::Defer { .. }
            | Op::Fire { .. }
            | Op::SubCreate { .. }
            | Op::SubDelete { .. }
            | Op::SubAck { .. }
            | Op::SubDlq { .. } => unreachable!(),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn put(
        &mut self,
        key: &str,
        t: i64,
        v: i64,
        fire: bool,
        mode: Option<Mode>,
        append: bool,
        rev: u64,
    ) -> Result<bool, &'static str> {
        let pending = fire || t > NOW;
        let want = mode.map(|m| match m {
            Mode::Single => None,
            Mode::History { max_entries, .. } => Some(max_entries),
        });
        let Some(k) = self.keys.get_mut(key) else {
            let history = want.unwrap_or(if append { Some(None) } else { None });
            let entries = BTreeMap::from([((t, 0), (v, pending))]);
            self.keys.insert(
                key.into(),
                MKey {
                    history,
                    entries,
                    next_seq: 1,
                    create_rev: rev,
                    mod_rev: rev,
                    version: 1,
                },
            );
            return Ok(true);
        };
        if k.history.is_none() && append {
            return Err("CONFLICT");
        }
        if k.history.is_some() && want == Some(None) {
            return Err("CONFLICT");
        }
        if let Some(w) = want {
            k.history = w;
        }
        let seq = k.next_seq;
        k.next_seq += 1;
        if k.history.is_none() {
            k.entries.clear();
        }
        k.entries.insert((t, seq), (v, pending));
        if let Some(Some(max)) = k.history {
            while k.entries.len() as u64 > max {
                let oldest = *k.entries.keys().find(|e| **e != (t, seq)).unwrap();
                k.entries.remove(&oldest);
            }
        }
        k.mod_rev = rev;
        k.version += 1;
        Ok(true)
    }

    fn apply(&mut self, op: &Op) -> Result<(), &'static str> {
        let rev = self.rev + 1;
        match op {
            Op::Txn { conds, ops } => {
                for c in conds {
                    let cur = self.keys.get(&*c.key);
                    let ok = match &c.check {
                        Check::ModRev(r) => cur.map_or(0, |k| k.mod_rev) == *r,
                        Check::Value(v) => {
                            cur.is_some_and(|k| k.entries.values().next_back().unwrap().0 == int(v))
                        }
                    };
                    if !ok {
                        return Err("CONFLICT");
                    }
                }
                let backup = self.clone();
                let mut changed = false;
                for o in ops {
                    match self.write(o, rev) {
                        Ok(c) => changed |= c,
                        Err(e) => {
                            *self = backup;
                            return Err(e);
                        }
                    }
                }
                if changed {
                    self.rev = rev;
                }
                Ok(())
            }
            op => {
                if self.write(op, rev)? {
                    self.rev = rev;
                }
                Ok(())
            }
        }
    }
}

fn simple_op() -> impl Strategy<Value = Op> {
    let key = prop::sample::select(vec!["a", "b", "c"]).prop_map(Arc::<str>::from);
    let mode = prop_oneof![
        Just(None),
        Just(Some(Mode::Single)),
        Just(Some(Mode::HISTORY)),
        (1u64..4).prop_map(|n| Some(Mode::History {
            max_entries: Some(n),
            max_age_ns: None
        })),
    ];
    prop_oneof![
        4 => (key.clone(), 0i64..20, 0i64..4, any::<bool>(), mode)
            .prop_map(|(key, t, v, fire, mode)| Op::Set { key, time: Nanos(t), value: Value::Int(v), fire, mode }),
        3 => (key.clone(), 0i64..20, 0i64..4, any::<bool>())
            .prop_map(|(key, t, v, fire)| Op::Append { key, time: Nanos(t), value: Value::Int(v), fire }),
        1 => key.clone().prop_map(|key| Op::Del { key }),
        2 => (key, 0i64..20, 0u32..6).prop_map(|(key, t, seq)| Op::DelEntry { key, time: Nanos(t), seq }),
        1 => Just(Op::RetentionSweep),
    ]
}

fn op() -> impl Strategy<Value = Op> {
    let cond = (
        prop::sample::select(vec!["a", "b", "c"]),
        prop_oneof![
            (0u64..12).prop_map(Check::ModRev),
            (0i64..4).prop_map(|v| Check::Value(Value::Int(v))),
        ],
    )
        .prop_map(|(k, check)| Cond {
            key: Arc::from(k),
            check,
        });
    prop_oneof![
        5 => simple_op(),
        1 => (prop::collection::vec(cond, 0..2), prop::collection::vec(simple_op().prop_filter("no sweep in txn", |o| !matches!(o, Op::RetentionSweep)), 0..4))
            .prop_map(|(conds, ops)| Op::Txn { conds, ops }),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 512, ..ProptestConfig::default() })]

    #[test]
    fn engine_matches_model(ops in prop::collection::vec(op(), 1..60)) {
        let mut e = MemoryEngine::new(Limits::default());
        let mut m = Model::default();
        let mut out = Vec::new();
        for op in ops {
            out.clear();
            e.apply(&mut vec![op.clone()], Nanos(NOW), &mut out);
            let got = out.pop().unwrap();
            let want = m.apply(&op);
            prop_assert_eq!(got.as_ref().map(|_| ()).map_err(kivy_time_core::Error::code), want, "{:?}", op);
            if let Ok(OpResult::Put { rev, .. } | OpResult::Txn { rev, .. }) = got {
                prop_assert_eq!(rev, m.rev);
            }
            let s = e.reader().load_full();
            prop_assert_eq!(s.rev(), m.rev);
            s.check_invariants().map_err(TestCaseError::fail)?;
            prop_assert_eq!(s.stats().keys, m.keys.len());
            for (key, mk) in &m.keys {
                let ke = s.get(key).unwrap();
                prop_assert_eq!((ke.create_rev, ke.mod_rev, ke.version), (mk.create_rev, mk.mod_rev, mk.version), "{}", key);
                prop_assert_eq!(matches!(ke.mode, Mode::History { .. }), mk.history.is_some());
                let got: Vec<_> = s.history(key, &HistoryQuery { limit: 1000, ..Default::default() }).unwrap().items
                    .into_iter()
                    .map(|en| ((en.time.0, en.seq), (int(&en.value), en.state == EntryState::Pending)))
                    .collect();
                let want: Vec<_> = mk.entries.iter().map(|(k, v)| (*k, *v)).collect();
                prop_assert_eq!(got, want, "{}", key);
            }
        }
    }
}
