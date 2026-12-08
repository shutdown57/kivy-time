use std::io::Write;
use std::sync::{Arc, Mutex};

use kivy_time_server::config::{Env, Log, LogFormat};
use kivy_time_server::logging::build_with_writer;
use tracing_subscriber::fmt::MakeWriter;
use tracing_subscriber::fmt::writer::BoxMakeWriter;

#[derive(Clone, Default)]
struct Buf(Arc<Mutex<Vec<u8>>>);

impl Write for Buf {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(b);
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> MakeWriter<'a> for Buf {
    type Writer = Buf;
    fn make_writer(&'a self) -> Buf {
        self.clone()
    }
}

impl Buf {
    fn lines(&self) -> Vec<String> {
        String::from_utf8(self.0.lock().unwrap().clone())
            .unwrap()
            .lines()
            .map(str::to_owned)
            .collect()
    }
}

#[test]
fn json_lines_parse() {
    let buf = Buf::default();
    let cfg = Log {
        format: LogFormat::Json,
        ..Log::default()
    };
    let (sub, _l) = build_with_writer(&cfg, &Env::new(), BoxMakeWriter::new(buf.clone())).unwrap();
    tracing::subscriber::with_default(sub, || {
        let span = tracing::info_span!("req", request_id = "r-1");
        let _e = span.enter();
        tracing::info!(shard = 3, "snapshot written");
    });
    let lines = buf.lines();
    assert_eq!(lines.len(), 1, "{lines:?}");
    let v: serde_json::Value = serde_json::from_str(&lines[0]).unwrap();
    assert_eq!(v["level"], "INFO");
    assert_eq!(v["message"], "snapshot written");
    assert_eq!(v["shard"], 3);
    assert_eq!(v["span"]["request_id"], "r-1");
    let ts = v["timestamp"].as_str().unwrap();
    assert!(
        ts.parse::<jiff::Timestamp>().is_ok() && ts.len() == "2026-12-06T07:00:00.000000000Z".len(),
        "{ts}"
    );
}

#[test]
fn filter_reload() {
    let buf = Buf::default();
    let (sub, logging) = build_with_writer(
        &Log::default(),
        &Env::new(),
        BoxMakeWriter::new(buf.clone()),
    )
    .unwrap();
    tracing::subscriber::with_default(sub, || {
        tracing::debug!("hidden");
        logging.set_filter("debug").unwrap();
        tracing::debug!("shown");
        assert!(logging.set_filter("[[[").is_err());
        tracing::debug!("still shown");
    });
    let out = buf.lines().join("\n");
    assert!(
        !out.contains("hidden") && out.contains("shown") && out.contains("still shown"),
        "{out}"
    );
}

#[test]
fn rust_log_overrides_level() {
    let buf = Buf::default();
    let env = Env::from([("RUST_LOG".to_owned(), "warn".to_owned())]);
    let cfg = Log {
        level: "trace".into(),
        ..Log::default()
    };
    let (sub, _l) = build_with_writer(&cfg, &env, BoxMakeWriter::new(buf.clone())).unwrap();
    tracing::subscriber::with_default(sub, || {
        tracing::info!("dropped");
        tracing::warn!("kept");
    });
    let out = buf.lines().join("\n");
    assert!(!out.contains("dropped") && out.contains("kept"), "{out}");
}
