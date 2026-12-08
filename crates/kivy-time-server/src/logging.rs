//! Logging: `tracing` with a reloadable `EnvFilter`, text or JSON, to
//! stderr/stdout, rolling files or journald.

use std::io::IsTerminal;
use std::path::Path;

use tracing::Subscriber;
use tracing_appender::non_blocking::WorkerGuard;
use tracing_subscriber::fmt::writer::BoxMakeWriter;
use tracing_subscriber::layer::{Layered, SubscriberExt};
use tracing_subscriber::{EnvFilter, Layer, Registry, fmt, reload};

use crate::config::{Env, Log, LogFormat, LogOutput, Rotation};

type Filtered = Layered<reload::Layer<EnvFilter, Registry>, Registry>;
type BoxLayer = Box<dyn Layer<Filtered> + Send + Sync>;

#[derive(Debug, thiserror::Error)]
pub enum LogError {
    #[error("log filter: {0}")]
    Filter(#[from] tracing_subscriber::filter::ParseError),
    #[error("journald: {0}")]
    Journald(std::io::Error),
    #[error("log directory {path}: {source}")]
    Dir {
        path: String,
        source: std::io::Error,
    },
    #[error("reload: {0}")]
    Reload(#[from] reload::Error),
    #[error("a global logger is already installed")]
    AlreadySet,
}

/// Keeps the file writer flushing and allows changing the filter at runtime.
/// Drop it only at exit: dropping flushes and stops the file writer.
pub struct Logging {
    filter: reload::Handle<EnvFilter, Registry>,
    _guard: Option<WorkerGuard>,
}

impl Logging {
    /// Replaces the filter (SIGHUP / admin reload).
    ///
    /// # Errors
    /// Bad directives, or the subscriber is gone.
    pub fn set_filter(&self, directives: &str) -> Result<(), LogError> {
        let f = EnvFilter::builder().parse(directives)?;
        self.filter.reload(f)?;
        Ok(())
    }
}

/// RFC 3339 UTC timestamps with nanoseconds.
struct Nanos;

impl fmt::time::FormatTime for Nanos {
    fn format_time(&self, w: &mut fmt::format::Writer<'_>) -> std::fmt::Result {
        write!(w, "{:.9}", jiff::Timestamp::now())
    }
}

/// `RUST_LOG` (when set) overrides `log.level`.
fn filter(cfg: &Log, env: &Env) -> Result<EnvFilter, LogError> {
    let d = env
        .get("RUST_LOG")
        .filter(|s| !s.is_empty())
        .unwrap_or(&cfg.level);
    Ok(EnvFilter::builder().parse(d)?)
}

fn fmt_layer(format: LogFormat, writer: BoxMakeWriter, ansi: bool) -> BoxLayer {
    match format {
        LogFormat::Text => fmt::layer()
            .with_timer(Nanos)
            .with_ansi(ansi)
            .with_writer(writer)
            .boxed(),
        LogFormat::Json => fmt::layer()
            .json()
            .with_timer(Nanos)
            .flatten_event(true)
            .with_current_span(true)
            .with_span_list(false)
            .with_writer(writer)
            .boxed(),
    }
}

/// Builds the subscriber without installing it.
///
/// # Errors
/// Bad filter, unwritable log directory, or no journald socket.
pub fn build(
    cfg: &Log,
    data_dir: &Path,
    env: &Env,
) -> Result<(impl Subscriber + Send + Sync, Logging), LogError> {
    let color = |tty: bool| tty && !env.contains_key("NO_COLOR");
    let mut guard = None;
    let layer = match cfg.output {
        LogOutput::Stderr => fmt_layer(
            cfg.format,
            BoxMakeWriter::new(std::io::stderr),
            color(std::io::stderr().is_terminal()),
        ),
        LogOutput::Stdout => fmt_layer(
            cfg.format,
            BoxMakeWriter::new(std::io::stdout),
            color(std::io::stdout().is_terminal()),
        ),
        LogOutput::File => {
            let dir = cfg.file_dir.clone().unwrap_or_else(|| data_dir.join("log"));
            std::fs::create_dir_all(&dir).map_err(|source| LogError::Dir {
                path: dir.display().to_string(),
                source,
            })?;
            let appender = match cfg.file_rotation {
                Rotation::Hourly => tracing_appender::rolling::hourly(&dir, "kivy-time.log"),
                Rotation::Daily => tracing_appender::rolling::daily(&dir, "kivy-time.log"),
                Rotation::Never => tracing_appender::rolling::never(&dir, "kivy-time.log"),
            };
            let (w, g) = tracing_appender::non_blocking(appender);
            guard = Some(g);
            fmt_layer(cfg.format, BoxMakeWriter::new(w), false)
        }
        LogOutput::Journald => tracing_journald::layer()
            .map_err(LogError::Journald)?
            .boxed(),
    };
    build_with(filter(cfg, env)?, layer, guard)
}

/// Builds a subscriber that writes to `writer` (tests).
///
/// # Errors
/// Bad filter.
pub fn build_with_writer(
    cfg: &Log,
    env: &Env,
    writer: BoxMakeWriter,
) -> Result<(impl Subscriber + Send + Sync, Logging), LogError> {
    build_with(
        filter(cfg, env)?,
        fmt_layer(cfg.format, writer, false),
        None,
    )
}

#[allow(clippy::unnecessary_wraps)] // keeps both builders' signatures the same
fn build_with(
    filter: EnvFilter,
    layer: BoxLayer,
    guard: Option<WorkerGuard>,
) -> Result<(impl Subscriber + Send + Sync, Logging), LogError> {
    let (filter_layer, handle) = reload::Layer::new(filter);
    let sub = tracing_subscriber::registry()
        .with(filter_layer)
        .with(layer);
    Ok((
        sub,
        Logging {
            filter: handle,
            _guard: guard,
        },
    ))
}

/// Installs the global subscriber and a panic hook that logs panics.
///
/// # Errors
/// See [`build`]; `AlreadySet` when called twice.
pub fn init(cfg: &Log, data_dir: &Path, env: &Env) -> Result<Logging, LogError> {
    let (sub, logging) = build(cfg, data_dir, env)?;
    tracing::subscriber::set_global_default(sub).map_err(|_| LogError::AlreadySet)?;
    let prev = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let p = info.payload();
        let msg = p
            .downcast_ref::<&str>()
            .copied()
            .or_else(|| p.downcast_ref::<String>().map(String::as_str));
        let location = info.location().map(ToString::to_string);
        tracing::error!(target: "panic", location, "panic: {}", msg.unwrap_or("<non-string payload>"));
        prev(info);
    }));
    Ok(logging)
}
