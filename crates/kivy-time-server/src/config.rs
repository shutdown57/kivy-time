//! Configuration: TOML layers, environment variables and `--set` overrides.
//!
//! Priority, highest first:
//! 1. `--set section.key=value` (CLI)
//! 2. `KIVY_TIME_<SECTION>_<KEY>` environment variables
//! 3. `--config <file>`
//! 4. `$XDG_CONFIG_HOME/kivy-time/kivy-time.toml` (default `~/.config/kivy-time/kivy-time.toml`)
//! 5. `/etc/kivy-time/kivy-time.toml`
//! 6. built-in defaults
//!
//! The environment is passed in as a map, so tests never touch the process
//! environment (`std::env::set_var` is `unsafe` in edition 2024).

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use toml::{Table, Value};

pub type Env = HashMap<String, String>;

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Config {
    pub server: Server,
    pub storage: Storage,
    pub durability: Durability,
    pub limits: Limits,
    pub time: Time,
    pub scheduler: Scheduler,
    pub events: Events,
    pub unix: Unix,
    pub http: Http,
    pub auth: Auth,
    pub resp: Resp,
    pub webhooks: Webhooks,
    pub log: Log,
    pub metrics: Metrics,
    /// `[[hooks]]`: commands run for matching events.
    pub hooks: Vec<Hook>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Resp {
    /// `host:port` for the Redis protocol (docs/resp.md); empty = off.
    pub listen: String,
    /// PEM certificate chain and key: TLS on this listener.
    pub tls_cert: Option<PathBuf>,
    pub tls_key: Option<PathBuf>,
    pub max_connections: u32,
    /// Unparsed input kept per client (pipelines, a large command).
    pub query_buffer_max_bytes: u64,
    /// Items in one command.
    pub multibulk_max: u32,
    /// One inline (non-RESP) command line.
    pub inline_max_bytes: u32,
}

impl Default for Resp {
    fn default() -> Self {
        Self {
            listen: String::new(),
            tls_cert: None,
            tls_key: None,
            max_connections: 10_000,
            query_buffer_max_bytes: 1 << 30,
            multibulk_max: 1_000_000,
            inline_max_bytes: 64 << 10,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Webhooks {
    /// Wait before each attempt (the first is usually `0s`); its length is
    /// the number of attempts. After the last one the event goes to the DLQ.
    pub retry_schedule: Vec<String>,
    /// Allow private, loopback and link-local addresses (SSRF protection off).
    pub allow_private: bool,
    /// Hosts (names or IPs) exempt from the private-address check.
    pub allow_hosts: Vec<String>,
    pub https_only: bool,
    pub connect_timeout_ms: u64,
    /// Whole request, response body included.
    pub timeout_ms: u64,
    /// Response bodies are read up to this size, then dropped.
    pub max_response_bytes: u32,
    /// Requests in flight per receiving host, across endpoints.
    pub per_host_concurrency: u32,
    /// Deliveries in flight per endpoint.
    pub max_inflight: u32,
    pub endpoints: Vec<Endpoint>,
}

impl Default for Webhooks {
    fn default() -> Self {
        Self {
            retry_schedule: ["0s", "5s", "5m", "30m", "2h", "5h", "10h", "10h"]
                .map(String::from)
                .to_vec(),
            allow_private: false,
            allow_hosts: Vec::new(),
            https_only: false,
            connect_timeout_ms: 5000,
            timeout_ms: 15000,
            max_response_bytes: 64 << 10,
            per_host_concurrency: 8,
            max_inflight: 16,
            endpoints: Vec::new(),
        }
    }
}

/// One `[[webhooks.endpoints]]` receiver.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Endpoint {
    pub name: String,
    pub url: String,
    /// `key`, `prefix*`, `*` or empty (everything).
    #[serde(default)]
    pub filter: String,
    /// `whsec_<base64>`. Every secret signs (rotation: add the new one, then
    /// drop the old one once receivers have it).
    pub secrets: Vec<String>,
}

/// One `[[hooks]]` command.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Hook {
    pub name: String,
    #[serde(default)]
    pub filter: String,
    /// argv; run without a shell.
    pub command: Vec<String>,
    #[serde(default = "Hook::default_timeout")]
    pub timeout_secs: u64,
    #[serde(default = "Hook::default_concurrency")]
    pub max_concurrency: u32,
    /// Runs per event before it goes to the DLQ.
    #[serde(default = "Hook::default_attempts")]
    pub max_attempts: u32,
}

impl Hook {
    fn default_timeout() -> u64 {
        30
    }
    fn default_concurrency() -> u32 {
        1
    }
    fn default_attempts() -> u32 {
        5
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Unix {
    /// Unset: `$RUNTIME_DIRECTORY/kivy-time.sock` (systemd), else
    /// `$XDG_RUNTIME_DIR/kivy-time/kivy-time.sock`, else `<data_dir>/kivy-time.sock`.
    pub path: Option<PathBuf>,
    /// Socket file mode (TOML accepts `0o660`).
    pub mode: u32,
    /// Group id for the socket file (with `mode = 0o660`).
    pub gid: Option<u32>,
    /// Peers allowed by uid; empty: the server's own uid and root.
    pub peer_uids: Vec<u32>,
    /// Peers in this group are allowed too.
    pub peer_gid: Option<u32>,
    pub max_connections: u32,
    /// Close connections idle this long (no frames); 0 = never.
    pub idle_timeout_secs: u64,
    pub max_frame_bytes: u32,
}

impl Default for Unix {
    fn default() -> Self {
        Self {
            path: None,
            mode: 0o600,
            gid: None,
            peer_uids: Vec::new(),
            peer_gid: None,
            max_connections: 1024,
            idle_timeout_secs: 0,
            max_frame_bytes: 16 << 20,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Http {
    /// `host:port`; empty = HTTP off. Without `[[auth.tokens]]` only a
    /// loopback address is allowed.
    pub listen: String,
    pub body_max_bytes: u32,
    pub header_max_bytes: u32,
    pub header_read_timeout_ms: u64,
    /// Request/response routes only (not streams).
    pub request_timeout_ms: u64,
    pub max_connections: u32,
    /// Request/response routes in progress; more get 503 OVERLOADED.
    pub max_concurrent_requests: u32,
    /// Open event streams (SSE); more get 503 OVERLOADED.
    pub max_streams: u32,
    pub http2_max_concurrent_streams: u32,
    pub sse_keepalive_secs: u64,
    pub sse_retry_ms: u64,
    /// How long an `Idempotency-Key` response is kept.
    pub idempotency_ttl_secs: u64,
    /// Serve `/metrics` without a token.
    pub metrics_public: bool,
    /// Browser origins allowed by CORS and the WebSocket `Origin` check
    /// (`https://app.example.com`; `*` = any). Empty: none.
    pub allowed_origins: Vec<String>,
    /// gzip responses when the client accepts it (never event streams).
    pub compression: bool,
    /// PEM certificate chain and key: HTTPS instead of HTTP. Reloaded on SIGHUP.
    pub tls_cert: Option<PathBuf>,
    pub tls_key: Option<PathBuf>,
    pub ws_ping_secs: u64,
    /// Largest message a WebSocket client may send.
    pub ws_max_message_bytes: u32,
    /// Lifetime of a `POST /v1/tickets` ticket (single use).
    pub ticket_ttl_secs: u64,
}

impl Default for Http {
    fn default() -> Self {
        Self {
            listen: "127.0.0.1:7170".into(),
            body_max_bytes: 8 << 20,
            header_max_bytes: 16 << 10,
            header_read_timeout_ms: 10_000,
            request_timeout_ms: 30_000,
            max_connections: 10_000,
            max_concurrent_requests: 1024,
            max_streams: 1000,
            http2_max_concurrent_streams: 100,
            sse_keepalive_secs: 15,
            sse_retry_ms: 3000,
            idempotency_ttl_secs: 86_400,
            metrics_public: true,
            allowed_origins: Vec::new(),
            compression: true,
            tls_cert: None,
            tls_key: None,
            ws_ping_secs: 30,
            ws_max_message_bytes: 64 << 10,
            ticket_ttl_secs: 30,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Auth {
    /// Empty: no token needed (only allowed with a loopback `http.listen`).
    pub tokens: Vec<Token>,
}

/// One accepted token (`kivy-time token create` prints these lines).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Token {
    pub name: String,
    /// Lowercase hex sha256 of the token.
    pub sha256: String,
    /// `read`, `write`, `admin`, each optionally `:<key prefix>`.
    pub scopes: Vec<String>,
    /// Requests per second (0 = unlimited), with bursts up to `burst`.
    #[serde(default)]
    pub rate_per_sec: u32,
    #[serde(default)]
    pub burst: u32,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Events {
    /// Fired events are kept this long for watch resume and new subscriptions
    /// (longer while a durable subscription still needs them).
    pub replay_window_secs: u64,
    /// At most this many retained events per shard (same exception).
    pub replay_max_events: u64,
    /// Queue length of each plain-watch subscriber.
    pub subscriber_queue: u32,
}

impl Default for Events {
    fn default() -> Self {
        Self {
            replay_window_secs: 3600,
            replay_max_events: 1_000_000,
            subscriber_queue: 1024,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Server {
    /// Unset: `$STATE_DIRECTORY` (systemd), else `$XDG_DATA_HOME/kivy-time`,
    /// else `~/.local/share/kivy-time`.
    pub data_dir: Option<PathBuf>,
    pub shutdown_timeout_ms: u64,
}

impl Default for Server {
    fn default() -> Self {
        Self {
            data_dir: None,
            shutdown_timeout_ms: 30_000,
        }
    }
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Engine {
    Memory,
    Fjall,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Storage {
    pub engine: Engine,
    /// Fixed when the data directory is created. 0 = number of CPUs.
    pub shards: u16,
    pub wal_segment_bytes: u64,
    pub snapshot_interval_secs: u64,
    /// Also snapshot after this much WAL is written.
    pub snapshot_wal_bytes: u64,
    pub snapshots_keep: u32,
    pub vlog_threshold_bytes: u64,
    /// WAL writes and syncs through io_uring (needs the `io-uring` build
    /// feature; falls back to std I/O when the kernel refuses).
    pub io_uring: bool,
    /// Drop entries past `max_age` and trim retained events every this many
    /// seconds, even when nothing is written or fires. 0 = only on write/fire.
    pub retention_sweep_secs: u64,
}

impl Default for Storage {
    fn default() -> Self {
        Self {
            engine: Engine::Memory,
            shards: 0,
            wal_segment_bytes: 64 << 20,
            snapshot_interval_secs: 300,
            snapshot_wal_bytes: 256 << 20,
            snapshots_keep: 2,
            vlog_threshold_bytes: 4096,
            io_uring: false,
            retention_sweep_secs: 60,
        }
    }
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DurabilityMode {
    Async,
    Group,
    Sync,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Durability {
    pub default: DurabilityMode,
    pub max_unflushed_bytes: u64,
    pub max_unflushed_age_ms: u64,
}

impl Default for Durability {
    fn default() -> Self {
        Self {
            default: DurabilityMode::Async,
            max_unflushed_bytes: 64 << 20,
            max_unflushed_age_ms: 100,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Limits {
    pub key_max_bytes: u32,
    pub value_max_bytes: u32,
    pub txn_max_ops: u32,
    pub batch_max_ops: u32,
    pub list_max: u32,
    /// 0 = unlimited.
    pub memory_budget_bytes: u64,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            key_max_bytes: 1024,
            value_max_bytes: 1 << 20,
            txn_max_ops: 1000,
            batch_max_ops: 10_000,
            list_max: 10_000,
            memory_budget_bytes: 0,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Time {
    /// IANA zone for civil times without an offset.
    pub default_tz: String,
    /// Format of generated keys (value-only writes): any time format but `relative`.
    pub key_format: String,
    /// IANA zone generated keys are written in.
    pub key_tz: String,
}

impl Default for Time {
    fn default() -> Self {
        Self {
            default_tz: "UTC".into(),
            key_format: "rfc3339:9".into(),
            key_tz: "UTC".into(),
        }
    }
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CatchUp {
    One,
    All,
    Skip,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Scheduler {
    /// Busy-wait before each due time. At most 50.
    pub spin_window_us: u32,
    /// `SCHED_FIFO` priority 1..=99; unset = normal scheduling.
    pub realtime_priority: Option<u8>,
    /// Pin the scheduler thread to this CPU.
    pub cpu: Option<usize>,
    pub late_warn_threshold_us: u64,
    pub catch_up_default: CatchUp,
}

impl Default for Scheduler {
    fn default() -> Self {
        Self {
            spin_window_us: 20,
            realtime_priority: None,
            cpu: None,
            late_warn_threshold_us: 1000,
            catch_up_default: CatchUp::One,
        }
    }
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LogFormat {
    Text,
    Json,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LogOutput {
    Stderr,
    Stdout,
    File,
    Journald,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Rotation {
    Hourly,
    Daily,
    Never,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Log {
    /// `EnvFilter` directives, e.g. `info,kivy_time_core::wal=debug`.
    /// `RUST_LOG` overrides it.
    pub level: String,
    pub format: LogFormat,
    pub output: LogOutput,
    /// For `output = "file"`. Unset: `<data_dir>/log`.
    pub file_dir: Option<PathBuf>,
    pub file_rotation: Rotation,
    pub access_log: bool,
    /// Log operations slower than this at `warn`. 0 = off.
    pub slow_op_ms: u64,
}

impl Default for Log {
    fn default() -> Self {
        Self {
            level: "info".into(),
            format: LogFormat::Text,
            output: LogOutput::Stderr,
            file_dir: None,
            file_rotation: Rotation::Daily,
            access_log: false,
            slow_op_ms: 100,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Metrics {
    pub enabled: bool,
}

impl Default for Metrics {
    fn default() -> Self {
        Self { enabled: true }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("{path}: {source}")]
    Read {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("{origin}: {message}")]
    Parse { origin: String, message: String },
    #[error("invalid config: {0}")]
    Invalid(String),
}

/// Where to load from. `env` is usually `std::env::vars().collect()`.
#[derive(Clone, Debug)]
pub struct Sources<'a> {
    pub config_file: Option<&'a Path>,
    pub env: &'a Env,
    /// `section.key=value` pairs from `--set`, applied in order.
    pub overrides: &'a [String],
    /// Skip `/etc/kivy-time/kivy-time.toml` and the XDG file (for `config check <file>` and tests).
    pub skip_system_files: bool,
}

const SECTIONS: &[&str] = &[
    "server",
    "storage",
    "durability",
    "limits",
    "time",
    "scheduler",
    "events",
    "unix",
    "http",
    "auth",
    "resp",
    "webhooks",
    "log",
    "metrics",
];

impl Config {
    /// Loads all layers, then validates and resolves `data_dir`.
    ///
    /// # Errors
    /// Unreadable or malformed files, unknown keys, invalid values.
    pub fn load(src: &Sources) -> Result<Self, ConfigError> {
        let mut merged =
            Table::try_from(Self::default()).map_err(|e| ConfigError::Invalid(e.to_string()))?;
        if !src.skip_system_files {
            for p in system_files(src.env) {
                if p.exists() {
                    merge(&mut merged, read_toml(&p)?);
                }
            }
        }
        if let Some(p) = src.config_file {
            merge(&mut merged, read_toml(p)?);
        }
        let mut env_vars: Vec<_> = src.env.iter().collect();
        env_vars.sort(); // deterministic error messages
        for (k, v) in env_vars {
            if let Some((section, key)) = env_key(k) {
                set(&mut merged, section, &key, v, &format!("env {k}"))?;
            }
        }
        for o in src.overrides {
            let (path, v) = o.split_once('=').ok_or_else(|| {
                ConfigError::Invalid(format!("--set {o:?}: expected section.key=value"))
            })?;
            let (section, key) = path.split_once('.').ok_or_else(|| {
                ConfigError::Invalid(format!("--set {o:?}: expected section.key=value"))
            })?;
            set(&mut merged, section, key, v, &format!("--set {path}"))?;
        }
        let mut cfg: Self = Value::Table(merged)
            .try_into()
            .map_err(|e: toml::de::Error| ConfigError::Parse {
                origin: "config".into(),
                message: e.to_string(),
            })?;
        cfg.validate()?;
        if cfg.server.data_dir.is_none() {
            cfg.server.data_dir = Some(default_data_dir(src.env)?);
        }
        Ok(cfg)
    }

    /// The default config as TOML, for `kivy-time config print-default`.
    ///
    /// # Panics
    /// Never: the default config always serializes.
    #[must_use]
    pub fn default_toml() -> String {
        toml::to_string_pretty(&Self::default()).expect("default config serializes")
    }

    /// The config as TOML, webhook secrets hidden (tokens are stored hashed).
    ///
    /// # Panics
    /// Never: every config value serializes.
    #[must_use]
    pub fn to_toml(&self) -> String {
        let mut c = self.clone();
        for e in &mut c.webhooks.endpoints {
            e.secrets
                .iter_mut()
                .for_each(|s| *s = "whsec_<hidden>".into());
        }
        toml::to_string_pretty(&c).expect("config serializes")
    }

    /// Checks values serde can't.
    ///
    /// # Errors
    /// `Invalid` naming the first bad setting.
    pub fn validate(&self) -> Result<(), ConfigError> {
        let bad = |m: String| Err(ConfigError::Invalid(m));
        if jiff::tz::TimeZone::get(&self.time.default_tz).is_err() {
            return bad(format!(
                "time.default_tz: unknown time zone {:?}",
                self.time.default_tz
            ));
        }
        let key_tz = crate::input::zone(&self.time.key_tz)
            .map_err(|e| ConfigError::Invalid(format!("time.key_tz: {e}")))?;
        let now = kivy_time_core::time::Nanos::now();
        crate::input::key_format(&self.time.key_format)
            .and_then(|f| crate::input::auto_key("", now, &f, &key_tz, 0))
            .and_then(|k| {
                (!k.is_empty() && !k.chars().any(char::is_control))
                    .then_some(())
                    .ok_or_else(|| format!("makes the key {k:?}"))
            })
            .map_err(|e| ConfigError::Invalid(format!("time.key_format: {e}")))?;
        if self.scheduler.spin_window_us > 50 {
            return bad(format!(
                "scheduler.spin_window_us: {} is over the maximum of 50",
                self.scheduler.spin_window_us
            ));
        }
        if let Some(p) = self.scheduler.realtime_priority
            && !(1..=99).contains(&p)
        {
            return bad(format!("scheduler.realtime_priority: {p} is not in 1..=99"));
        }
        if let Err(e) = tracing_subscriber::EnvFilter::builder().parse(&self.log.level) {
            return bad(format!("log.level: {e}"));
        }
        if self.storage.snapshots_keep < 1 {
            return bad("storage.snapshots_keep: must be at least 1".into());
        }
        if self.storage.wal_segment_bytes < 1 << 20 {
            return bad("storage.wal_segment_bytes: must be at least 1 MiB".into());
        }
        if !self.http.listen.is_empty() {
            let addr: std::net::SocketAddr = self.http.listen.parse().map_err(|e| {
                ConfigError::Invalid(format!("http.listen: {:?}: {e}", self.http.listen))
            })?;
            if self.auth.tokens.is_empty() && !addr.ip().is_loopback() {
                return bad(format!(
                    "http.listen: {addr} is not a loopback address; add [[auth.tokens]] (see `kivy-time token create`) first"
                ));
            }
        }
        if self.http.tls_cert.is_some() != self.http.tls_key.is_some() {
            return bad("http.tls_cert and http.tls_key go together".into());
        }
        for t in &self.auth.tokens {
            if t.sha256.len() != 64
                || !t
                    .sha256
                    .bytes()
                    .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
            {
                return bad(format!(
                    "auth.tokens {:?}: sha256 must be 64 lowercase hex digits",
                    t.name
                ));
            }
            for sc in &t.scopes {
                crate::tokens::check_scope(sc)
                    .map_err(|e| ConfigError::Invalid(format!("auth.tokens {:?}: {e}", t.name)))?;
            }
        }
        self.validate_delivery().map_err(ConfigError::Invalid)?;
        if !self.resp.listen.is_empty() {
            let a: std::net::SocketAddr = self.resp.listen.parse().map_err(|e| {
                ConfigError::Invalid(format!("resp.listen {:?}: {e}", self.resp.listen))
            })?;
            if !a.ip().is_loopback() && self.auth.tokens.is_empty() {
                return bad(format!(
                    "resp.listen {a}: a non-loopback address needs [[auth.tokens]]"
                ));
            }
            if self.resp.tls_cert.is_some() != self.resp.tls_key.is_some() {
                return bad("resp.tls_cert and resp.tls_key go together".into());
            }
        }
        Ok(())
    }

    fn validate_delivery(&self) -> Result<(), String> {
        let w = &self.webhooks;
        if w.retry_schedule.is_empty() {
            return Err("webhooks.retry_schedule: needs at least one entry".into());
        }
        for (i, d) in w.retry_schedule.iter().enumerate() {
            let d =
                crate::input::duration(d).map_err(|e| format!("webhooks.retry_schedule: {e}"))?;
            if i == 0 && !d.is_zero() {
                return Err(
                    "webhooks.retry_schedule: the first attempt is immediate; start with \"0s\""
                        .into(),
                );
            }
        }
        if w.timeout_ms == 0 || w.per_host_concurrency == 0 || w.max_inflight == 0 {
            return Err(
                "webhooks: timeout_ms, per_host_concurrency and max_inflight must be at least 1"
                    .into(),
            );
        }
        let name_ok = |n: &str| {
            !n.is_empty()
                && n.len() <= 64
                && n.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        };
        let mut seen = std::collections::HashSet::new();
        for e in &w.endpoints {
            let at = format!("webhooks.endpoints {:?}", e.name);
            if !name_ok(&e.name) || !seen.insert(&e.name) {
                return Err(format!("{at}: names are unique, 1-64 of A-Z a-z 0-9 - _"));
            }
            crate::webhooks::check_url(&e.url, w.https_only).map_err(|m| format!("{at}: {m}"))?;
            if e.secrets.is_empty() {
                return Err(format!("{at}: needs a secret (whsec_...)"));
            }
            for s in &e.secrets {
                crate::webhooks::sign::key(s).map_err(|m| format!("{at}: {m}"))?;
            }
        }
        let mut seen = std::collections::HashSet::new();
        for h in &self.hooks {
            let at = format!("hooks {:?}", h.name);
            if !name_ok(&h.name) || !seen.insert(&h.name) {
                return Err(format!("{at}: names are unique, 1-64 of A-Z a-z 0-9 - _"));
            }
            if h.command.first().is_none_or(String::is_empty) {
                return Err(format!("{at}: command needs a program"));
            }
            if h.timeout_secs == 0 || h.max_concurrency == 0 || h.max_attempts == 0 {
                return Err(format!(
                    "{at}: timeout_secs, max_concurrency and max_attempts must be at least 1"
                ));
            }
        }
        Ok(())
    }

    /// The resolved data directory. Set by `load`.
    ///
    /// # Panics
    /// When called on a config that did not come from `load`.
    #[must_use]
    pub fn data_dir(&self) -> &Path {
        self.server
            .data_dir
            .as_deref()
            .expect("data_dir is resolved by Config::load")
    }
}

fn home(env: &Env) -> Result<PathBuf, ConfigError> {
    env.get("HOME")
        .filter(|h| !h.is_empty())
        .map(PathBuf::from)
        .ok_or_else(|| ConfigError::Invalid("HOME is not set; set server.data_dir".into()))
}

/// XDG base dir: `$var` if set to an absolute path, else `~/<fallback>`.
fn xdg(env: &Env, var: &str, fallback: &str) -> Result<PathBuf, ConfigError> {
    match env.get(var).map(PathBuf::from) {
        Some(p) if p.is_absolute() => Ok(p),
        _ => Ok(home(env)?.join(fallback)),
    }
}

fn system_files(env: &Env) -> Vec<PathBuf> {
    let mut v = vec![PathBuf::from("/etc/kivy-time/kivy-time.toml")];
    if let Ok(dir) = xdg(env, "XDG_CONFIG_HOME", ".config") {
        v.push(dir.join("kivy-time/kivy-time.toml"));
    }
    v
}

fn default_data_dir(env: &Env) -> Result<PathBuf, ConfigError> {
    // systemd sets STATE_DIRECTORY (colon-separated) for StateDirectory=.
    if let Some(d) = env
        .get("STATE_DIRECTORY")
        .and_then(|s| s.split(':').next())
        .filter(|s| !s.is_empty())
    {
        return Ok(PathBuf::from(d));
    }
    Ok(xdg(env, "XDG_DATA_HOME", ".local/share")?.join("kivy-time"))
}

fn read_toml(path: &Path) -> Result<Table, ConfigError> {
    let text = std::fs::read_to_string(path).map_err(|source| ConfigError::Read {
        path: path.to_owned(),
        source,
    })?;
    text.parse::<Table>().map_err(|e| ConfigError::Parse {
        origin: path.display().to_string(),
        message: e.to_string(),
    })
}

/// Deep-merges `over` into `base`; tables merge, everything else replaces.
fn merge(base: &mut Table, over: Table) {
    for (k, v) in over {
        match (base.get_mut(&k), v) {
            (Some(Value::Table(b)), Value::Table(o)) => merge(b, o),
            (_, v) => {
                base.insert(k, v);
            }
        }
    }
}

/// Set variables with the prefix from before the project was renamed
/// (`LOOP_*`), which nothing reads any more: worth a warning.
#[must_use]
pub fn old_env_vars(env: &Env) -> Vec<&str> {
    let mut v: Vec<&str> = env
        .keys()
        .map(String::as_str)
        .filter(|k| k.starts_with("LOOP_"))
        .collect();
    v.sort_unstable();
    v
}

/// `KIVY_TIME_LOG_FILE_DIR` → `("log", "file_dir")`. Variables whose second part
/// is not a config section (e.g. `KIVY_TIME_TOKEN`) are not config and are skipped.
fn env_key(var: &str) -> Option<(&'static str, String)> {
    let rest = var.strip_prefix("KIVY_TIME_")?;
    let (section, key) = rest.split_once('_')?;
    let section = SECTIONS.iter().find(|s| s.eq_ignore_ascii_case(section))?;
    Some((section, key.to_ascii_lowercase()))
}

/// Sets `[section] key` from a string: parsed as a TOML value when it is one
/// (`5`, `true`, `"x"`, `[1, 2]`), else taken as a plain string.
fn set(
    t: &mut Table,
    section: &str,
    key: &str,
    raw: &str,
    origin: &str,
) -> Result<(), ConfigError> {
    if !SECTIONS.contains(&section) {
        return Err(ConfigError::Invalid(format!(
            "{origin}: unknown section {section:?}"
        )));
    }
    let value = format!("v = {raw}")
        .parse::<Table>()
        .ok()
        .and_then(|mut t| t.remove("v"))
        .unwrap_or_else(|| Value::String(raw.to_owned()));
    match t
        .entry(section)
        .or_insert_with(|| Value::Table(Table::new()))
    {
        Value::Table(s) => {
            s.insert(key.to_owned(), value);
            Ok(())
        }
        _ => Err(ConfigError::Invalid(format!(
            "{origin}: {section} is not a table"
        ))),
    }
}
