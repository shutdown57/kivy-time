//! Commands that talk to a running server over the Unix socket.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use clap::{Args, Subcommand, ValueEnum};
use clap_complete::engine::{ArgValueCompleter, CompletionCandidate};
use jiff::tz::TimeZone;
use kivy_time_client::{Client, ClientError, Code, Durability, Response, WireError};
use kivy_time_core::schedule::CatchUp;
use kivy_time_core::time::{self, Format, Nanos, ParseOpts, TimeRange};
use kivy_time_core::{
    Cursor, Deliver, DlqAction, Entry, Event, EventId, Filter, Key, Op, OpResult, SubConfig, Value,
};
use kivy_time_server::config::Env;
use kivy_time_server::input;
use kivy_time_server::json::{self, Out};
use serde_json::{Value as J, json};

#[derive(Copy, Clone, Debug, PartialEq, Eq, ValueEnum, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OutFmt {
    Text,
    Json,
    Jsonl,
}

/// Flags shared by every server command. Unset ones come from the CLI
/// profile (`profile.rs`), then the defaults.
#[derive(Args, Debug, Default)]
pub struct Global {
    /// Profile from ~/.config/kivy-time/cli.toml (or set `KIVY_TIME_PROFILE`). Default: `default`.
    #[arg(long, global = true)]
    pub profile: Option<String>,
    /// Output format [default: text].
    #[arg(short = 'o', long = "output", global = true)]
    pub output: Option<OutFmt>,
    /// Time output format (see `kivy-time time convert --time-format all now`) [default: rfc3339].
    #[arg(long, global = true)]
    pub time_format: Option<String>,
    /// Zone for time input and output. Default: the system zone.
    #[arg(long, global = true)]
    pub tz: Option<String>,
    /// Server socket. Default: `$KIVY_TIME_SOCKET`, else `[unix] path` / the runtime directory.
    #[arg(long, global = true)]
    pub socket: Option<PathBuf>,
    /// File holding the access token (or set `KIVY_TIME_TOKEN`).
    #[arg(long, global = true)]
    pub token_file: Option<PathBuf>,
    /// Give up after this long (`30s`, `2m`); streams are not limited [default: 30s].
    #[arg(long, global = true)]
    pub timeout: Option<String>,
}

/// `Global` with the profile and defaults applied.
#[derive(Debug)]
pub struct Settings {
    pub output: OutFmt,
    pub time_format: String,
    pub tz: Option<String>,
    pub socket: Option<PathBuf>,
    pub token_file: Option<PathBuf>,
    pub timeout: String,
}

impl Global {
    fn settings(self, env: &Env) -> anyhow::Result<Settings> {
        let p = crate::profile::load(self.profile.as_deref(), env)?;
        Ok(Settings {
            output: self.output.or(p.output).unwrap_or(OutFmt::Text),
            time_format: self
                .time_format
                .or(p.time_format)
                .unwrap_or_else(|| "rfc3339".into()),
            tz: self.tz.or(p.tz),
            // flag > environment > profile
            socket: self
                .socket
                .or_else(|| {
                    env.get("KIVY_TIME_SOCKET")
                        .filter(|s| !s.is_empty())
                        .map(Into::into)
                })
                .or(p.socket),
            token_file: match self.token_file {
                Some(f) => Some(f),
                None if env.get("KIVY_TIME_TOKEN").is_some_and(|t| !t.is_empty()) => None,
                None => p.token_file,
            },
            timeout: self.timeout.or(p.timeout).unwrap_or_else(|| "30s".into()),
        })
    }
}

#[derive(Args, Debug, Default)]
#[group(multiple = false)]
pub struct ValueArg {
    /// A string value.
    #[arg(long)]
    value: Option<String>,
    #[arg(long, allow_hyphen_values = true)]
    int: Option<i64>,
    #[arg(long, allow_hyphen_values = true)]
    float: Option<f64>,
    #[arg(long)]
    bool: Option<bool>,
    /// JSON text.
    #[arg(long)]
    value_json: Option<String>,
    /// Bytes: `@path` reads a file, anything else is taken literally.
    #[arg(long)]
    bytes: Option<String>,
}

impl ValueArg {
    fn get(self) -> anyhow::Result<Value> {
        Ok(match self {
            Self { value: Some(s), .. } => Value::str(&s),
            Self { int: Some(i), .. } => Value::Int(i),
            Self { float: Some(f), .. } => Value::float(f)?,
            Self { bool: Some(b), .. } => Value::Bool(b),
            Self {
                value_json: Some(j),
                ..
            } => Value::json(&j)?,
            Self { bytes: Some(b), .. } => Value::Bytes(match b.strip_prefix('@') {
                Some(p) => std::fs::read(p)?.into(),
                None => b.into_bytes().into(),
            }),
            _ => Value::None,
        })
    }
}

#[derive(Args, Debug)]
pub struct ScheduleArgs {
    /// Repeat at this interval (`10s`, `1h 30m`).
    #[arg(long, conflicts_with = "schedule")]
    every: Option<String>,
    /// Repeat on a schedule: cron (`0 9 * * mon-fri`), `calendar 1 month`, `weekdays mon-fri 09:00`.
    #[arg(long)]
    schedule: Option<String>,
    /// Stop after this many occurrences.
    #[arg(long)]
    count: Option<u64>,
    /// Stop after this time.
    #[arg(long)]
    until: Option<String>,
    /// Occurrences missed while the server was down.
    #[arg(long, value_enum, default_value = "one")]
    catch_up: CatchUpArg,
}

#[derive(Copy, Clone, Debug, ValueEnum)]
enum CatchUpArg {
    One,
    All,
    Skip,
}

#[derive(Args, Debug)]
pub struct ModeArgs {
    /// Keep every entry instead of one.
    #[arg(long)]
    history: bool,
    /// History keys: keep at most this many entries (implies --history).
    #[arg(long)]
    max_entries: Option<u64>,
    /// History keys: drop entries older than this (`7d`) (implies --history).
    #[arg(long)]
    max_age: Option<String>,
}

#[derive(Subcommand, Debug)]
pub enum DataCmd {
    /// Check the server is up (exit 0) and print its version.
    Health,
    /// Write a key's entry at TIME (`2026-12-10T15:00:00Z`, `+10m`, `in 2h`, epoch numbers; default now).
    Set {
        #[arg(add = ArgValueCompleter::new(complete_keys))]
        key: String,
        time: Option<String>,
        #[command(flatten)]
        value: ValueArg,
        /// Fire even when TIME is already past (otherwise it is stored silently).
        #[arg(long)]
        fire: bool,
        #[command(flatten)]
        mode: ModeArgs,
        #[command(flatten)]
        sched: ScheduleArgs,
    },
    /// Add an entry to a history key (created when missing), at TIME (default now).
    Append {
        #[arg(add = ArgValueCompleter::new(complete_keys))]
        key: String,
        time: Option<String>,
        #[command(flatten)]
        value: ValueArg,
        #[arg(long)]
        fire: bool,
    },
    /// Write a value under a new key made from its time (`[time] key_format`,
    /// default RFC 3339 UTC with nanoseconds). Never overwrites: a taken key
    /// gets `-1`, `-2`, ... Prints the key.
    Add {
        /// Put before the generated part, e.g. `logs/`.
        #[arg(long, default_value = "")]
        prefix: String,
        /// The entry's time (default now).
        #[arg(long)]
        at: Option<String>,
        #[command(flatten)]
        value: ValueArg,
        /// Fire even when the time is already past (otherwise it is stored silently).
        #[arg(long)]
        fire: bool,
        /// Key format (any --time-format but `relative`); default the server config's `[time] key_format`.
        #[arg(long)]
        key_format: Option<String>,
        /// Zone of the key; default the server config's `[time] key_tz`.
        #[arg(long)]
        key_tz: Option<String>,
    },
    /// Show a key and its latest entry.
    Get {
        #[arg(add = ArgValueCompleter::new(complete_keys))]
        key: String,
    },
    /// List a history key's entries.
    History {
        #[arg(add = ArgValueCompleter::new(complete_keys))]
        key: String,
        #[arg(long)]
        from: Option<String>,
        #[arg(long)]
        to: Option<String>,
        #[arg(long, default_value_t = 100)]
        limit: u32,
        /// Newest first.
        #[arg(long)]
        reverse: bool,
    },
    /// Delete a key.
    Del {
        #[arg(add = ArgValueCompleter::new(complete_keys))]
        key: String,
    },
    /// Set only if the key's mod_rev is REV (0: only if it does not exist). Exit 4 otherwise.
    Cas {
        #[arg(add = ArgValueCompleter::new(complete_keys))]
        key: String,
        /// Default now.
        time: Option<String>,
        #[arg(long)]
        rev: u64,
        #[command(flatten)]
        value: ValueArg,
        #[arg(long)]
        fire: bool,
    },
    /// Exit 0 when the key exists, 3 when not.
    Exists {
        #[arg(add = ArgValueCompleter::new(complete_keys))]
        key: String,
    },
    /// Entries in the span TIME names (`2026-12-10` = that whole day).
    At {
        time: String,
        #[arg(long, default_value_t = 100)]
        limit: u32,
    },
    /// Entries with FROM <= time < TO.
    Range {
        from: String,
        to: String,
        #[arg(long, default_value_t = 100)]
        limit: u32,
    },
    /// The next N pending entries.
    Next {
        #[arg(short, long, default_value_t = 10)]
        n: u32,
    },
    /// Keys starting with PREFIX.
    Keys {
        #[arg(default_value = "")]
        prefix: String,
        #[arg(long, default_value_t = 100)]
        limit: u32,
    },
    /// Move a key's pending entry to TIME.
    Defer {
        #[arg(add = ArgValueCompleter::new(complete_keys))]
        key: String,
        time: String,
    },
    /// Print due events as they fire.
    Watch {
        /// Only this key; `prefix*` watches every key starting with `prefix`.
        #[arg(add = ArgValueCompleter::new(complete_keys))]
        key: Option<String>,
        /// Keys starting with this.
        #[arg(long, conflicts_with = "key")]
        prefix: Option<String>,
        /// Resume after this cursor (printed with `-o json`).
        #[arg(long)]
        from: Option<String>,
        /// Exit after this many events.
        #[arg(long)]
        count: Option<u64>,
    },
    /// Acknowledge an event of a durable subscription.
    Ack { sub: String, id: String },
    /// Give an event back for redelivery (after --delay, else the backoff).
    Nack {
        sub: String,
        id: String,
        #[arg(long)]
        delay: Option<String>,
    },
    /// Durable subscriptions.
    Subs {
        #[command(subcommand)]
        cmd: SubsCmd,
    },
}

#[derive(Subcommand, Debug)]
pub enum SubsCmd {
    /// Create a subscription (again with the same settings is fine; with other settings: CONFLICT).
    Create {
        name: String,
        /// Only this key.
        #[arg(long)]
        key: Option<String>,
        /// Keys starting with this (default: all keys).
        #[arg(long, conflicts_with = "key")]
        prefix: Option<String>,
        #[arg(long, default_value = "30s")]
        ack_wait: String,
        #[arg(long, default_value_t = 5)]
        max_deliveries: u32,
        #[arg(long, default_value_t = 1000)]
        max_inflight: u32,
        /// Start with events fired before creation (still retained).
        #[arg(long)]
        all: bool,
    },
    Delete {
        name: String,
    },
    List,
    Info {
        name: String,
    },
    /// Take up to MAX events (ack each one, or it comes back after ack_wait).
    Fetch {
        name: String,
        #[arg(long, default_value = "cli")]
        consumer: String,
        #[arg(long, default_value_t = 10)]
        max: u32,
    },
    /// Take over events in flight longer than MIN_IDLE.
    Claim {
        name: String,
        #[arg(long, default_value = "cli")]
        consumer: String,
        #[arg(long, default_value = "1m")]
        min_idle: String,
        #[arg(long, default_value_t = 10)]
        max: u32,
    },
    /// List the dead-letter queue, or replay / purge events from it.
    Dlq {
        name: String,
        #[arg(long, conflicts_with = "purge")]
        replay: bool,
        #[arg(long)]
        purge: bool,
        ids: Vec<String>,
    },
}

/// A usage error found by the CLI (exit code 2).
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct Usage(pub String);

fn usage(m: impl Into<String>) -> anyhow::Error {
    Usage(m.into()).into()
}

fn dur(s: &str) -> anyhow::Result<Duration> {
    input::duration(s).map_err(usage)
}

fn id(s: &str) -> anyhow::Result<EventId> {
    s.parse().map_err(usage)
}

pub struct Ctx {
    g: Settings,
    out: Out,
}

impl Ctx {
    fn parse(&self, s: &str) -> anyhow::Result<time::Parsed> {
        let opts = ParseOpts {
            now: self.out.now,
            tz: self.out.tz.clone(),
            unit: None,
            input_format: None,
        };
        Ok(time::parse(s, &opts)?)
    }

    fn at(&self, s: &str) -> anyhow::Result<Nanos> {
        Ok(self.parse(s)?.start())
    }

    /// A time argument; missing = now.
    fn at_or_now(&self, s: Option<&str>) -> anyhow::Result<Nanos> {
        s.map_or(Ok(self.out.now), |s| self.at(s))
    }

    fn time(&self, t: Nanos) -> J {
        self.out.time(t)
    }

    fn time_text(&self, t: Nanos) -> String {
        match self.time(t) {
            J::String(s) => s,
            v => v.to_string(),
        }
    }

    fn entry(&self, e: &Entry) -> J {
        self.out.entry(e)
    }

    fn event(&self, e: &Event) -> J {
        self.out.event(e)
    }

    fn entry_line(&self, e: &Entry) -> String {
        format!(
            "{}  {:<7} {}",
            self.time_text(e.time),
            json::state(e.state),
            text(&e.value)
        )
    }

    fn event_line(&self, e: &Event) -> String {
        format!(
            "{}  {}  {}  {}  late {}µs",
            e.id,
            e.key,
            self.time_text(e.time),
            text(&e.value),
            e.late_by_ns / 1000
        )
    }

    /// Prints a list: one line each (text), one array (json), one object per line (jsonl).
    fn list(&self, items: Vec<J>, lines: Vec<String>) {
        match self.g.output {
            OutFmt::Text => lines.iter().for_each(|l| println!("{l}")),
            OutFmt::Json => println!("{}", J::Array(items)),
            OutFmt::Jsonl => items.iter().for_each(|i| println!("{i}")),
        }
    }

    fn one(&self, item: J, line: impl FnOnce() -> String) {
        match self.g.output {
            OutFmt::Text => println!("{}", line()),
            OutFmt::Json | OutFmt::Jsonl => println!("{item}"),
        }
    }

    fn events(&self, es: &[Arc<Event>]) {
        self.list(
            es.iter().map(|e| self.event(e)).collect(),
            es.iter().map(|e| self.event_line(e)).collect(),
        );
    }

    fn keyed(&self, items: &[(Key, Entry)], more: bool) {
        let js = items
            .iter()
            .map(|(k, e)| {
                let mut j = self.entry(e);
                j["key"] = J::from(&**k);
                j
            })
            .collect();
        let lines = items
            .iter()
            .map(|(k, e)| format!("{k}  {}", self.entry_line(e)))
            .collect();
        self.list(js, lines);
        more_hint(more);
    }
}

fn more_hint(more: bool) {
    if more {
        eprintln!("(more results; raise --limit)");
    }
}

fn text(v: &Value) -> String {
    match v {
        Value::None => "-".into(),
        Value::Str(s) => s.to_string(),
        Value::Json(r) => r.get().to_owned(),
        v => json::value(v).to_string(),
    }
}

fn write_line(r: &OpResult) -> (J, String) {
    match r {
        OpResult::Put { rev, seq, .. } => {
            (json!({"rev": rev, "seq": seq}), format!("ok (rev {rev})"))
        }
        OpResult::Deleted { rev, existed } => (
            json!({"rev": rev, "deleted": existed}),
            if *existed {
                format!("deleted (rev {rev})")
            } else {
                "not found".into()
            },
        ),
        OpResult::Txn { rev, .. } => (json!({"rev": rev}), format!("ok (rev {rev})")),
        r => (json!({"result": format!("{r:?}")}), format!("{r:?}")),
    }
}

fn tz_name(cx: &Ctx) -> String {
    cx.g.tz
        .clone()
        .or_else(|| cx.out.tz.iana_name().map(str::to_owned))
        .unwrap_or_else(|| "UTC".into())
}

fn socket(g: &Settings, env: &Env) -> anyhow::Result<PathBuf> {
    if let Some(s) = &g.socket {
        return Ok(s.clone());
    }
    Ok(kivy_time_server::unix::socket_path(
        &server_config(env)?,
        env,
    ))
}

/// The server's config as this user sees it (default files and env).
fn server_config(env: &Env) -> anyhow::Result<kivy_time_server::config::Config> {
    Ok(kivy_time_server::config::Config::load(
        &kivy_time_server::config::Sources {
            config_file: None,
            env,
            overrides: &[],
            skip_system_files: false,
        },
    )?)
}

fn token(g: &Settings, env: &Env) -> anyhow::Result<Option<String>> {
    if let Some(p) = &g.token_file {
        return Ok(Some(std::fs::read_to_string(p)?.trim().to_owned()));
    }
    Ok(env
        .get("KIVY_TIME_TOKEN")
        .filter(|t| !t.is_empty())
        .cloned())
}

/// Runs a server command.
///
/// # Errors
/// Bad input (`Usage`, time errors), or the server's error (`ClientError`).
pub fn data(g: Global, mut cmd: DataCmd, env: &Env) -> anyhow::Result<()> {
    if let DataCmd::Add {
        key_format, key_tz, ..
    } = &mut cmd
        && (key_format.is_none() || key_tz.is_none())
    {
        let t = server_config(env)?.time;
        key_format.get_or_insert(t.key_format);
        key_tz.get_or_insert(t.key_tz);
    }
    let streaming = matches!(cmd, DataCmd::Watch { .. });
    run(g, env, streaming, async move |cx, c| exec(cx, c, cmd).await)
}

/// Connects (within `--timeout`, unless `streaming`) and runs `f`.
///
/// # Errors
/// Bad flags, connecting failed, or `f` failed.
pub fn run(
    g: Global,
    env: &Env,
    streaming: bool,
    f: impl AsyncFnOnce(&Ctx, &Client) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    let g = g.settings(env)?;
    let tz = match &g.tz {
        Some(n) => TimeZone::get(n).map_err(|e| usage(format!("--tz {n:?}: {e}")))?,
        None => TimeZone::system(),
    };
    let fmt: Format = g.time_format.parse()?;
    let limit = dur(&g.timeout)?;
    let path = socket(&g, env)?;
    let tok = token(&g, env)?;
    let cx = Ctx {
        g,
        out: Out {
            fmt,
            tz,
            now: Nanos::now(),
        },
    };
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    rt.block_on(async {
        let work = async {
            let c = Client::connect(&path, tok).await.map_err(|e| match e {
                ClientError::Io(io) => anyhow::Error::from(ClientError::Io(io))
                    .context(format!("connecting to {}", path.display())),
                e => e.into(),
            })?;
            f(&cx, &c).await
        };
        if streaming {
            work.await
        } else {
            tokio::time::timeout(limit, work).await.unwrap_or_else(|_| {
                Err(ClientError::Server(WireError::new(
                    Code::Timeout,
                    format!("no answer within {limit:?}"),
                ))
                .into())
            })
        }
    })
}

async fn exec(cx: &Ctx, c: &Client, cmd: DataCmd) -> anyhow::Result<()> {
    let d = Durability::Default;
    match cmd {
        DataCmd::Health => {
            let v = c.health().await?;
            cx.one(json!({"status": "ok", "server_version": v}), || {
                format!("ok (kivy-time {v})")
            });
        }
        DataCmd::Set {
            key,
            time,
            value,
            fire,
            mode: m,
            sched,
        } => {
            let w = input::Write {
                time: cx.at_or_now(time.as_deref())?,
                value: value.get()?,
                fire,
                mode: input::mode(m.history, m.max_entries, m.max_age.as_deref()).map_err(usage)?,
                schedule: match (sched.every, sched.schedule) {
                    (Some(e), _) => Some(format!("every {e}")),
                    (None, s) => s,
                },
                count: sched.count,
                until: sched.until.as_deref().map(|u| cx.at(u)).transpose()?,
                catch_up: match sched.catch_up {
                    CatchUpArg::One => CatchUp::One,
                    CatchUpArg::All => CatchUp::All,
                    CatchUpArg::Skip => CatchUp::Skip,
                },
            };
            let op = w
                .op(Key::from(key.as_str()), false, &tz_name(cx))
                .map_err(usage)?;
            let (j, l) = write_line(&c.write_one(op, d).await?);
            cx.one(j, || l);
        }
        DataCmd::Append {
            key,
            time,
            value,
            fire,
        } => {
            let op = Op::Append {
                key: Key::from(key.as_str()),
                time: cx.at_or_now(time.as_deref())?,
                value: value.get()?,
                fire,
            };
            let (j, l) = write_line(&c.write_one(op, d).await?);
            cx.one(j, || l);
        }
        DataCmd::Cas {
            key,
            time,
            rev,
            value,
            fire,
        } => {
            let k = Key::from(key.as_str());
            let set = Op::Set {
                key: k.clone(),
                time: cx.at_or_now(time.as_deref())?,
                value: value.get()?,
                fire,
                mode: None,
            };
            let (j, l) = write_line(&c.write_one(Op::cas(k, rev, set), d).await?);
            cx.one(j, || l);
        }
        DataCmd::Add {
            prefix,
            at,
            value,
            fire,
            key_format,
            key_tz,
        } => {
            let t = cx.at_or_now(at.as_deref())?;
            let fmt =
                input::key_format(key_format.as_deref().unwrap_or("rfc3339:9")).map_err(usage)?;
            let tz = input::zone(key_tz.as_deref().unwrap_or("UTC")).map_err(usage)?;
            let value = value.get()?;
            // Create-only, retried with a suffix: never overwrites (same as POST /v1/keys).
            for attempt in 0..input::AUTO_KEY_TRIES {
                let key = input::auto_key(&prefix, t, &fmt, &tz, attempt).map_err(usage)?;
                let set = Op::Set {
                    key: key.clone(),
                    time: t,
                    value: value.clone(),
                    fire,
                    mode: None,
                };
                match c.write_one(Op::cas(key.clone(), 0, set), d).await {
                    Ok(r) => {
                        let (mut j, _) = write_line(&r);
                        j["key"] = J::from(&*key);
                        cx.one(j, || key.to_string());
                        return Ok(());
                    }
                    Err(ClientError::Server(e)) if e.code == Code::Conflict => {}
                    Err(e) => return Err(e.into()),
                }
            }
            return Err(ClientError::Server(WireError::new(
                Code::Conflict,
                format!(
                    "{} generated keys were all taken; use a finer --key-format",
                    input::AUTO_KEY_TRIES
                ),
            ))
            .into());
        }
        DataCmd::Defer { key, time } => {
            let op = Op::Defer {
                key: Key::from(key.as_str()),
                to: cx.at(&time)?,
            };
            let (j, l) = write_line(&c.write_one(op, d).await?);
            cx.one(j, || l);
        }
        DataCmd::Del { key } => {
            let r = c
                .write_one(
                    Op::Del {
                        key: Key::from(key.as_str()),
                    },
                    d,
                )
                .await?;
            if let OpResult::Deleted { existed: false, .. } = r {
                return Err(ClientError::Server(WireError::new(
                    Code::NotFound,
                    format!("key {key:?}"),
                ))
                .into());
            }
            let (j, l) = write_line(&r);
            cx.one(j, || l);
        }
        DataCmd::Get { key } => {
            let ke = c.get(&key).await?.ok_or_else(|| {
                ClientError::Server(WireError::new(Code::NotFound, format!("key {key:?}")))
            })?;
            cx.one(cx.out.key(&key, &ke), || {
                format!(
                    "{key}  {}  (mod_rev {})",
                    cx.entry_line(ke.latest()),
                    ke.mod_rev
                )
            });
        }
        DataCmd::Exists { key } => {
            let found = c.get(&key).await?.is_some();
            cx.one(json!({"key": key, "exists": found}), || {
                if found { "yes".into() } else { "no".into() }
            });
            if !found {
                return Err(Missing.into());
            }
        }
        DataCmd::History {
            key,
            from,
            to,
            limit,
            reverse,
        } => {
            let range = match (from, to) {
                (None, None) => None,
                (f, t) => Some(TimeRange {
                    start: f.map(|f| cx.at(&f)).transpose()?.unwrap_or(Nanos(i64::MIN)),
                    end: t.map(|t| cx.at(&t)).transpose()?.unwrap_or(Nanos(i64::MAX)),
                }),
            };
            let (items, next) = c.history(&key, range, None, limit, reverse).await?;
            cx.list(
                items.iter().map(|e| cx.entry(e)).collect(),
                items.iter().map(|e| cx.entry_line(e)).collect(),
            );
            more_hint(next.is_some());
        }
        DataCmd::At { time, limit } => {
            let r = cx.parse(&time)?.range;
            let (items, next) = c.range(r, None, limit).await?;
            cx.keyed(&items, next.is_some());
        }
        DataCmd::Range { from, to, limit } => {
            let r = TimeRange {
                start: cx.at(&from)?,
                end: cx.at(&to)?,
            };
            let (items, next) = c.range(r, None, limit).await?;
            cx.keyed(&items, next.is_some());
        }
        DataCmd::Next { n } => cx.keyed(&c.next_due(n).await?, false),
        DataCmd::Keys { prefix, limit } => {
            let (keys, next) = c.keys(&prefix, None, limit).await?;
            cx.list(
                keys.iter().map(|k| J::from(&**k)).collect(),
                keys.iter().map(ToString::to_string).collect(),
            );
            more_hint(next.is_some());
        }
        DataCmd::Watch {
            key,
            prefix,
            from,
            count,
        } => {
            let filter = match (key, prefix) {
                (Some(k), _) => kivy_time_server::input::filter(&k),
                (None, p) => Filter::Prefix(p.unwrap_or_default().into()),
            };
            let from = from
                .map(|f| f.parse::<Cursor>())
                .transpose()
                .map_err(usage)?;
            let resumed = from.is_some();
            let mut cur = from.clone().unwrap_or_default();
            let mut w = c.watch(filter, from, 256)?;
            let mut n = 0;
            while count.is_none_or(|c| n < c) {
                match w.next().await? {
                    Some(Response::Event(e)) => {
                        cur.advance(&e);
                        let mut j = cx.event(&e);
                        j["cursor"] = J::from(cur.to_string());
                        match cx.g.output {
                            OutFmt::Text => println!("{}", cx.event_line(&e)),
                            _ => println!("{j}"),
                        }
                        n += 1;
                    }
                    Some(Response::Lagged(k)) => {
                        eprintln!("warning: {k} events dropped (watcher too slow)");
                    }
                    // Only a resumed watch can have missed something: a new
                    // one just starts at the oldest event the server holds.
                    Some(Response::Reset { shard }) if resumed => eprintln!(
                        "warning: shard {shard} trimmed events after --from; those were missed, continuing from the oldest it still holds"
                    ),
                    Some(Response::Reset { .. }) => {}
                    Some(r) => eprintln!("unexpected: {r:?}"),
                    None => break,
                }
            }
        }
        DataCmd::Ack { sub, id: i } => {
            let ok = c.ack(&sub, id(&i)?).await?;
            cx.one(json!({"acked": ok}), || {
                if ok {
                    "acked".into()
                } else {
                    "not in flight (already acked or redelivered)".into()
                }
            });
        }
        DataCmd::Nack { sub, id: i, delay } => {
            let delay = delay.as_deref().map(dur).transpose()?;
            let ok = c.nack(&sub, id(&i)?, delay).await?;
            cx.one(json!({"nacked": ok}), || {
                if ok {
                    "nacked".into()
                } else {
                    "not in flight".into()
                }
            });
        }
        DataCmd::Subs { cmd } => subs(cx, c, cmd).await?,
    }
    Ok(())
}

/// Shell completion of key names: asks the server (default socket / profile)
/// for keys starting with what is typed. Nothing when it is not reachable.
#[must_use]
pub fn complete_keys(current: &std::ffi::OsStr) -> Vec<CompletionCandidate> {
    let Some(prefix) = current.to_str() else {
        return vec![];
    };
    let env: Env = std::env::vars().collect();
    let Ok(g) = Global::default().settings(&env) else {
        return vec![];
    };
    let (Ok(path), Ok(tok)) = (socket(&g, &env), token(&g, &env)) else {
        return vec![];
    };
    let Ok(rt) = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    else {
        return vec![];
    };
    rt.block_on(async {
        let ask = async {
            let c = Client::connect(&path, tok).await.ok()?;
            c.keys(prefix, None, 200).await.ok()
        };
        let keys = tokio::time::timeout(Duration::from_secs(1), ask)
            .await
            .ok()
            .flatten();
        keys.map(|(ks, _)| ks.iter().map(|k| CompletionCandidate::new(&**k)).collect())
            .unwrap_or_default()
    })
}

/// Admin commands that need the running server.
#[derive(Subcommand, Debug)]
pub enum AdminOnline {
    /// Wait until every write so far is on stable storage.
    Flush,
    /// Write a snapshot of every shard now; old WAL segments are then removed.
    Snapshot,
    /// Write every key's whole state to stdout, one JSON object per line.
    Export {
        /// Only keys with this prefix.
        #[arg(long, default_value = "")]
        prefix: String,
        /// Only keys with an entry at or after this time (the whole key is written).
        #[arg(long)]
        from: Option<String>,
        /// Only keys with an entry before this time (the whole key is written).
        #[arg(long)]
        to: Option<String>,
    },
    /// Load keys from `export` lines (replacing each key) or from CSV
    /// `key,time[,value]` lines (each one a `set`).
    Import {
        /// File to read; `-` is stdin.
        file: PathBuf,
        #[arg(long, value_enum, default_value_t = ImportFormat::Jsonl)]
        format: ImportFormat,
        /// Ops per write.
        #[arg(long, default_value_t = 500)]
        batch: usize,
    },
    /// Back up a consistent cut of every shard while the server runs.
    Backup {
        /// New directory, written by the server (relative paths are taken
        /// from this command's working directory).
        dir: std::path::PathBuf,
    },
    /// Key, entry and pending counts.
    Stats,
    /// Server version, protocol limits and counts.
    Info,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
pub enum ImportFormat {
    Jsonl,
    Csv,
}

/// One import line as an op. CSV: `key,time[,value]`, the value taken as
/// text up to the end of the line; an empty time is now.
///
/// ponytail: no CSV quoting; keys can't contain commas. Use JSONL for those.
fn import_op(cx: &Ctx, format: ImportFormat, line: &str) -> anyhow::Result<Op> {
    match format {
        ImportFormat::Jsonl => {
            Ok(json::import_line(&serde_json::from_str(line)?).map_err(anyhow::Error::msg)?)
        }
        ImportFormat::Csv => {
            let mut f = line.splitn(3, ',');
            let (Some(key), Some(time)) = (f.next(), f.next()) else {
                anyhow::bail!("want key,time[,value]");
            };
            let time = time.trim();
            Ok(Op::Set {
                key: Arc::from(key),
                time: cx.at_or_now((!time.is_empty()).then_some(time))?,
                value: f.next().map_or(Value::None, Value::str),
                fire: true,
                mode: None,
            })
        }
    }
}

async fn export(
    cx: &Ctx,
    c: &Client,
    prefix: &str,
    from: Option<&str>,
    to: Option<&str>,
) -> anyhow::Result<u64> {
    use std::io::Write;
    let range = TimeRange {
        start: from
            .map(|t| cx.at(t))
            .transpose()?
            .unwrap_or(TimeRange::ALL.start),
        end: to
            .map(|t| cx.at(t))
            .transpose()?
            .unwrap_or(TimeRange::ALL.end),
    };
    let mut out = std::io::BufWriter::new(std::io::stdout().lock());
    let (mut after, mut n) = (None, 0);
    loop {
        let (keys, next) = c.keys(prefix, after, 1000).await?;
        for k in keys {
            // Deleted since the listing: skip.
            let Some(ke) = c.get(&k).await? else { continue };
            if ke.iter().any(|e| range.contains(e.time)) {
                writeln!(out, "{}", json::export_line(&k, &ke))?;
                n += 1;
            }
        }
        match next {
            Some(k) => after = Some(k.to_string()),
            None => break,
        }
    }
    out.flush()?;
    Ok(n)
}

async fn import(
    cx: &Ctx,
    c: &Client,
    file: &std::path::Path,
    format: ImportFormat,
    batch: usize,
) -> anyhow::Result<u64> {
    use std::io::BufRead;
    let r: Box<dyn BufRead> = if file.as_os_str() == "-" {
        Box::new(std::io::stdin().lock())
    } else {
        Box::new(std::io::BufReader::new(std::fs::File::open(file)?))
    };
    let (mut ops, mut lines, mut n) = (Vec::new(), Vec::new(), 0u64);
    let mut flush = async |ops: &mut Vec<Op>, lines: &mut Vec<usize>| -> anyhow::Result<()> {
        for (res, line) in c
            .write(std::mem::take(ops), Durability::Default)
            .await?
            .into_iter()
            .zip(lines.drain(..))
        {
            res.map_err(|e| anyhow::anyhow!("line {line}: {e}"))?;
            n += 1;
        }
        Ok(())
    };
    for (i, line) in r.lines().enumerate() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        ops.push(import_op(cx, format, &line).map_err(|e| anyhow::anyhow!("line {}: {e}", i + 1))?);
        lines.push(i + 1);
        if ops.len() >= batch.max(1) {
            flush(&mut ops, &mut lines).await?;
        }
    }
    flush(&mut ops, &mut lines).await?;
    Ok(n)
}

/// Runs an `admin` command against the server.
///
/// # Errors
/// See `run`.
pub fn admin(g: Global, cmd: AdminOnline, env: &Env) -> anyhow::Result<()> {
    run(g, env, false, async move |cx, c| {
        match cmd {
            AdminOnline::Flush => {
                c.flush().await?;
                cx.one(json!({"flushed": true}), || "flushed".into());
            }
            AdminOnline::Snapshot => {
                let revs = c.snapshot().await?;
                cx.one(json!({"revs": revs}), || {
                    format!("snapshot written for {} shards (revs {revs:?})", revs.len())
                });
            }
            AdminOnline::Export { prefix, from, to } => {
                let n = export(cx, c, &prefix, from.as_deref(), to.as_deref()).await?;
                eprintln!("exported {n} keys");
            }
            AdminOnline::Import {
                file,
                format,
                batch,
            } => {
                let n = import(cx, c, &file, format, batch).await?;
                cx.one(json!({"imported": n}), || format!("imported {n} keys"));
            }
            AdminOnline::Backup { dir } => {
                let dir = std::path::absolute(&dir)?;
                let revs = c.backup(&dir.to_string_lossy()).await?;
                cx.one(json!({"dir": dir, "revs": revs}), || {
                    format!("backup written to {} (revs {revs:?})", dir.display())
                });
            }
            AdminOnline::Stats | AdminOnline::Info => {
                let s = c.stats().await?;
                let mut j = json!({"rev": s.rev, "keys": s.keys, "entries": s.entries, "pending": s.pending});
                if matches!(cmd, AdminOnline::Info) {
                    let w = c.welcome();
                    j["server_version"] = json!(w.server_version);
                    j["protocol"] = json!(w.ver);
                    j["max_frame"] = json!(w.max_frame);
                    j["key_max"] = json!(w.key_max);
                    j["value_max"] = json!(w.value_max);
                }
                cx.one(j.clone(), || {
                    let o = j.as_object().expect("object");
                    o.iter()
                        .map(|(k, v)| {
                            format!(
                                "{k:<15} {}",
                                v.as_str().map_or_else(|| v.to_string(), str::to_owned)
                            )
                        })
                        .collect::<Vec<_>>()
                        .join("\n")
                });
            }
        }
        Ok(())
    })
}

/// `exists` found nothing (exit 3, no message).
#[derive(Debug, thiserror::Error)]
#[error("not found")]
pub struct Missing;

async fn subs(cx: &Ctx, c: &Client, cmd: SubsCmd) -> anyhow::Result<()> {
    let cfg_json = |c: &SubConfig| {
        json!({
            "filter": match &c.filter { Filter::Key(k) => json!({"key": &**k}), Filter::Prefix(p) => json!({"prefix": &**p}) },
            "ack_wait_ms": c.ack_wait.as_millis(),
            "max_deliveries": c.max_deliveries,
            "max_inflight": c.max_inflight,
        })
    };
    match cmd {
        SubsCmd::Create {
            name,
            key,
            prefix,
            ack_wait,
            max_deliveries,
            max_inflight,
            all,
        } => {
            let filter = match (key, prefix) {
                (Some(k), _) => kivy_time_server::input::filter(&k),
                (None, p) => Filter::Prefix(p.unwrap_or_default().into()),
            };
            let cfg = SubConfig {
                filter,
                ack_wait: dur(&ack_wait)?,
                max_deliveries,
                max_inflight,
                deliver: if all { Deliver::All } else { Deliver::New },
                ..SubConfig::default()
            };
            c.sub_create(&name, cfg).await?;
            cx.one(json!({"created": name}), || format!("created {name}"));
        }
        SubsCmd::Delete { name } => {
            c.sub_delete(&name).await?;
            cx.one(json!({"deleted": name}), || format!("deleted {name}"));
        }
        SubsCmd::List => {
            let v = c.subs().await?;
            cx.list(
                v.iter()
                    .map(|(n, c)| json!({"name": n, "config": cfg_json(c)}))
                    .collect(),
                v.iter()
                    .map(|(n, c)| format!("{n}  {}", cfg_json(c)))
                    .collect(),
            );
        }
        SubsCmd::Info { name } => {
            let i = c.sub_info(&name).await?;
            let j = json!({"name": name, "config": i.config.as_ref().map(cfg_json), "pending": i.pending, "inflight": i.inflight, "dlq": i.dlq});
            cx.one(j, || {
                format!(
                    "{name}  pending {}  in flight {}  dlq {}",
                    i.pending, i.inflight, i.dlq
                )
            });
        }
        SubsCmd::Fetch {
            name,
            consumer,
            max,
        } => cx.events(&c.fetch(&name, &consumer, max).await?),
        SubsCmd::Claim {
            name,
            consumer,
            min_idle,
            max,
        } => cx.events(&c.claim(&name, &consumer, dur(&min_idle)?, max).await?),
        SubsCmd::Dlq {
            name,
            replay,
            purge,
            ids,
        } => {
            if !replay && !purge {
                return {
                    cx.events(&c.dlq(&name).await?);
                    Ok(())
                };
            }
            if ids.is_empty() {
                return Err(usage(
                    "--replay / --purge need the event IDs (from `kivy-time subs dlq NAME`)",
                ));
            }
            let ids = ids
                .iter()
                .map(|i| id(i))
                .collect::<anyhow::Result<Vec<_>>>()?;
            let action = if replay {
                DlqAction::Replay
            } else {
                DlqAction::Purge
            };
            let n = c.dlq_apply(&name, ids, action).await?;
            cx.one(json!({"changed": n}), || {
                format!("{n} events {}", if replay { "replayed" } else { "purged" })
            });
        }
    }
    Ok(())
}

/// The exit code for a server error.
#[must_use]
pub fn exit_code(e: &anyhow::Error) -> Option<u8> {
    if e.is::<Missing>() {
        return Some(3);
    }
    if e.is::<Usage>() {
        return Some(2);
    }
    if let Some(c) = e.downcast_ref::<kivy_time_core::Error>() {
        return Some(Code::of(c).exit_code());
    }
    e.downcast_ref::<ClientError>()
        .map(|c| c.code().exit_code())
}
