//! JSON costs on the RESP and HTTP paths (docs/benchmarks.md, "JSON").
//! Run: `taskset -c 2-11 cargo bench -p kivy-time-server --bench json`.

use std::hint::black_box;
use std::sync::Arc;

use criterion::{BenchmarkId, Criterion, Throughput, criterion_group, criterion_main};
use kivy_time_core::time::{Format, Nanos};
use kivy_time_core::{Event, EventId, OpResult, Value};
use kivy_time_server::bench_api::{
    Out, W, WriteBody, hex, parse, parse_value, resp_write, result_json, value,
};
use serde_json::Value as J;

/// A JSON object of about `n` bytes.
fn doc(n: usize) -> String {
    let mut s = String::from("{");
    let mut i = 0;
    while s.len() < n {
        if i > 0 {
            s.push(',');
        }
        s.push_str(&format!(
            r#""field_{i}":{{"name":"item {i}","n":{i},"x":{}.5,"ok":true,"tags":["a","b"]}}"#,
            i * 7
        ));
        i += 1;
    }
    s.push('}');
    s
}

fn args(a: &[&[u8]]) -> Vec<Vec<u8>> {
    a.iter().map(|x| x.to_vec()).collect()
}

fn out() -> Out {
    Out {
        fmt: Format::Rfc3339(None),
        tz: jiff::tz::TimeZone::UTC,
        now: Nanos(1_765_000_000_000_000_000),
    }
}

fn event(v: Value) -> Event {
    Event {
        id: EventId {
            shard: 3,
            rev: 123_456,
            idx: 0,
        },
        key: Arc::from("bench/12345"),
        seq: 1,
        time: Nanos(1_765_000_000_123_456_789),
        value: v,
        fired_at: Nanos(1_765_000_000_123_500_000),
        late_by_ns: 43_211,
        missed: 0,
        delivery_count: 1,
    }
}

fn benches(c: &mut Criterion) {
    let k4 = doc(4096);

    let mut g = c.benchmark_group("resp_write");
    let set = args(&[b"bench/1", b"1765000000000000000", b"VALUE", b"x"]);
    g.bench_function("set_str", |b| b.iter(|| resp_write(black_box(&set))));
    let setj = args(&[
        b"bench/1",
        b"1765000000000000000",
        b"TYPE",
        b"json",
        b"VALUE",
        k4.as_bytes(),
    ]);
    g.bench_function("set_json_4k", |b| b.iter(|| resp_write(black_box(&setj))));
    let k1 = doc(1024);
    let setj1 = args(&[
        b"bench/1",
        b"1765000000000000000",
        b"TYPE",
        b"json",
        b"VALUE",
        k1.as_bytes(),
    ]);
    g.bench_function("set_json_1k", |b| b.iter(|| resp_write(black_box(&setj1))));
    let j1: J = serde_json::from_str(&k1).unwrap();
    g.bench_function("parse_value_1k", |b| {
        b.iter(|| parse_value(black_box(&j1), Some("json")).unwrap());
    });
    g.finish();

    let mut g = c.benchmark_group("http_parse_write_body");
    for n in [100usize, 1024, 4096, 65536] {
        let body = if n == 100 {
            br#"{"time":"2026-12-10T15:00:00Z","value":"hello","fire":true}"#.to_vec()
        } else {
            format!(r#"{{"time":"2026-12-10T15:00:00Z","value":{}}}"#, doc(n)).into_bytes()
        };
        let body = axum::body::Bytes::from(body);
        g.throughput(Throughput::Bytes(body.len() as u64));
        g.bench_with_input(BenchmarkId::from_parameter(n), &body, |b, body| {
            b.iter(|| parse::<WriteBody>(black_box(body)).unwrap());
        });
    }
    g.finish();

    let mut g = c.benchmark_group("parse_value");
    let j: J = serde_json::from_str(&k4).unwrap();
    g.bench_function("json_4k", |b| {
        b.iter(|| parse_value(black_box(&j), None).unwrap());
    });
    g.finish();

    let mut g = c.benchmark_group("reply");
    let r = OpResult::Put {
        rev: 1_234_567,
        time: Nanos(1_765_000_000_000_000_000),
        seq: 0,
    };
    g.bench_function("put_resp3", |b| {
        b.iter(|| {
            let mut w = W {
                buf: Vec::with_capacity(128),
                v3: true,
            };
            w.json(&result_json(black_box(&r)));
            w.buf
        });
    });
    g.bench_function("put_resp3_direct", |b| {
        b.iter(|| {
            let mut w = W {
                buf: Vec::with_capacity(128),
                v3: true,
            };
            w.result(black_box(&r));
            w.buf
        });
    });
    g.finish();

    let mut g = c.benchmark_group("event_json");
    let o = out();
    let es = event(Value::str("hello"));
    g.bench_function("str", |b| b.iter(|| o.event(black_box(&es)).to_string()));
    let ej = event(Value::json(&k4).unwrap());
    g.bench_function("json_4k", |b| {
        b.iter(|| o.event(black_box(&ej)).to_string());
    });
    g.finish();

    let mut g = c.benchmark_group("value_out");
    for n in [4096usize, 65536] {
        let v = Value::json(&doc(n)).unwrap();
        g.throughput(Throughput::Bytes(n as u64));
        g.bench_with_input(BenchmarkId::from_parameter(n), &v, |b, v| {
            b.iter(|| value(black_box(v)));
        });
    }
    g.finish();

    let mut g = c.benchmark_group("hex");
    let bytes: Vec<u8> = (0..=255u8).cycle().take(1024).collect();
    g.throughput(Throughput::Bytes(1024));
    g.bench_function("1k", |b| b.iter(|| hex(black_box(&bytes))));
    g.finish();
}

criterion_group!(json, benches);
criterion_main!(json);
