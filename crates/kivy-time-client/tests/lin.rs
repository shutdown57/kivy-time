//! Linearizability: concurrent clients run get / set / compare-and-set on
//! one key of a real server over the socket, and stateright's
//! `LinearizabilityTester` checks the recorded history against a register.
//!
//! Invocations are recorded just before a request is sent and returns just
//! after its reply arrives, under one lock, so the recorded order respects
//! real time. A history the checker accepts has a sequential order that a
//! single register would also have produced.

use std::path::Path;
use std::sync::{Arc, Mutex};

use kivy_time_client::{Client, Durability};
use kivy_time_core::entry::{Check, Cond};
use kivy_time_core::time::Nanos;
use kivy_time_core::{Op, RecoveryMode, Value};
use kivy_time_server::config::Config;
use kivy_time_server::unix;
use stateright::semantics::{ConsistencyTester, LinearizabilityTester, SequentialSpec};
use tokio::sync::watch;

#[derive(Clone, Debug, PartialEq)]
enum LinOp {
    Get,
    Set(i64),
    /// Set to `.1` only if the value is `.0` (`None`: the key doesn't exist).
    Cas(Option<i64>, i64),
}

#[derive(Clone, Debug, PartialEq)]
enum LinRet {
    Value(Option<i64>),
    Ok,
    CasFailed,
}

/// The sequential reference: one optional integer.
#[derive(Clone, Debug, Default)]
struct Register(Option<i64>);

impl SequentialSpec for Register {
    type Op = LinOp;
    type Ret = LinRet;
    fn invoke(&mut self, op: &LinOp) -> LinRet {
        match *op {
            LinOp::Get => LinRet::Value(self.0),
            LinOp::Set(v) => {
                self.0 = Some(v);
                LinRet::Ok
            }
            LinOp::Cas(expect, v) if expect == self.0 => {
                self.0 = Some(v);
                LinRet::Ok
            }
            LinOp::Cas(..) => LinRet::CasFailed,
        }
    }
}

const KEY: &str = "lin/k";
const T: Nanos = Nanos(4_000_000_000_000_000_000); // far future: never fires

fn set_op(v: i64) -> Op {
    Op::Set {
        key: Arc::from(KEY),
        time: T,
        value: Value::Int(v),
        fire: false,
        mode: None,
    }
}

async fn run(c: &Client, op: &LinOp) -> LinRet {
    match *op {
        LinOp::Get => LinRet::Value(c.get(KEY).await.unwrap().map(|ke| match ke.latest().value {
            Value::Int(v) => v,
            ref v => panic!("unexpected value {v:?}"),
        })),
        LinOp::Set(v) => {
            let r = c.write(vec![set_op(v)], Durability::Default).await.unwrap();
            r.into_iter().next().unwrap().unwrap();
            LinRet::Ok
        }
        LinOp::Cas(expect, v) => {
            let check = match expect {
                Some(e) => Check::Value(Value::Int(e)),
                None => Check::ModRev(0),
            };
            let txn = Op::Txn {
                conds: vec![Cond {
                    key: Arc::from(KEY),
                    check,
                }],
                ops: vec![set_op(v)],
            };
            let r = c.write(vec![txn], Durability::Default).await.unwrap();
            match r.into_iter().next().unwrap() {
                Ok(_) => LinRet::Ok,
                Err(e) if e.code == kivy_time_client::Code::Conflict => LinRet::CasFailed,
                Err(e) => panic!("cas: {e:?}"),
            }
        }
    }
}

/// A small deterministic PRNG (xorshift), so a failing seed reproduces.
fn rng(seed: u64) -> impl FnMut(u64) -> u64 {
    let mut x = seed | 1;
    move |n| {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        x % n
    }
}

type Tester = LinearizabilityTester<usize, Register>;

async fn history(path: &Path, clients: usize, ops: usize, seed: u64) -> Tester {
    let tester = Arc::new(Mutex::new(Tester::new(Register::default())));
    let mut tasks = Vec::new();
    for id in 0..clients {
        let (tester, path) = (tester.clone(), path.to_owned());
        tasks.push(tokio::spawn(async move {
            let c = Client::connect(&path, None).await.unwrap();
            let mut r = rng(seed.wrapping_mul(31).wrapping_add(id as u64));
            for i in 0..ops {
                // Values 1..=3 only, so compare-and-set often succeeds.
                let mut v = || (r(3) + 1).cast_signed();
                let op = match i % 3 {
                    0 => LinOp::Get,
                    1 => LinOp::Set(v()),
                    _ => LinOp::Cas((v() != 3).then(&mut v), v()),
                };
                tester.lock().unwrap().on_invoke(id, op.clone()).unwrap();
                let ret = run(&c, &op).await;
                tester.lock().unwrap().on_return(id, ret).unwrap();
            }
        }));
    }
    for t in tasks {
        t.await.unwrap();
    }
    Arc::into_inner(tester).unwrap().into_inner().unwrap()
}

async fn server(root: &Path) -> (watch::Sender<bool>, std::path::PathBuf) {
    let mut cfg = Config::default();
    cfg.server.data_dir = Some(root.join("data"));
    cfg.unix.path = Some(root.join("kivy-time.sock"));
    cfg.storage.shards = 2;
    cfg.storage.wal_segment_bytes = 1 << 20;
    let c = cfg.clone();
    let db = tokio::task::spawn_blocking(move || {
        kivy_time_server::db::open(&c, RecoveryMode::default())
            .unwrap()
            .0
    })
    .await
    .unwrap();
    let path = cfg.unix.path.clone().unwrap();
    let l = unix::bind(&path, &cfg.unix).unwrap();
    let (stop, rx) = watch::channel(false);
    tokio::spawn(unix::run(
        l,
        Arc::new(unix::Ctx::new(Arc::new(db), &cfg)),
        rx,
    ));
    (stop, path)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn get_set_cas_are_linearizable() {
    // ponytail: the check is exponential in overlapping ops, and rejecting a
    // history means trying every order: 3 clients x 6 ops keeps even a
    // failure to well under a second. Coverage comes from many rounds.
    let (mut cas_ok, mut cas_failed, mut reads) = (0, 0, 0);
    for seed in 1..=100 {
        let dir = tempfile::tempdir().unwrap();
        let (_stop, path) = server(dir.path()).await;
        let t = history(&path, 3, 6, seed).await;
        let Some(h) = t.serialized_history() else {
            panic!("seed {seed}: not linearizable: {t:?}");
        };
        for (op, ret) in h {
            match (op, ret) {
                (LinOp::Cas(..), LinRet::Ok) => cas_ok += 1,
                (LinOp::Cas(..), _) => cas_failed += 1,
                (LinOp::Get, LinRet::Value(Some(_))) => reads += 1,
                _ => {}
            }
        }
    }
    // The histories exercised both CAS outcomes and saw written values.
    assert!(
        cas_ok > 20 && cas_failed > 20 && reads > 20,
        "{cas_ok} {cas_failed} {reads}"
    );
}

/// The checker itself: a read that misses a completed write is rejected.
#[test]
fn stale_read_is_caught() {
    let mut t = Tester::new(Register::default());
    t.on_invoke(0, LinOp::Set(1)).unwrap();
    t.on_return(0, LinRet::Ok).unwrap();
    t.on_invoke(1, LinOp::Get).unwrap();
    t.on_return(1, LinRet::Value(None)).unwrap();
    assert!(t.serialized_history().is_none());
    // Overlapping, the same read is fine.
    let mut t = Tester::new(Register::default());
    t.on_invoke(0, LinOp::Set(1)).unwrap();
    t.on_invoke(1, LinOp::Get).unwrap();
    t.on_return(1, LinRet::Value(None)).unwrap();
    t.on_return(0, LinRet::Ok).unwrap();
    assert!(t.serialized_history().is_some());
}
