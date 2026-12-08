//! `kivy-time`: the command-line client and server entry point. Reference:
//! docs/cli.md (every command and flag), docs/config.md (`serve`).

mod client;
mod profile;

use std::path::PathBuf;

#[cfg(feature = "mimalloc")]
#[global_allocator]
static ALLOC: mimalloc::MiMalloc = mimalloc::MiMalloc;
use std::process::ExitCode;

use clap::{CommandFactory, Parser, Subcommand, ValueEnum};
use jiff::tz::TimeZone;
use kivy_time_core::time::{self, Format, Nanos, ParseOpts, Unit};
use kivy_time_server::config::{Config, ConfigError, Env, Sources};

#[derive(Parser)]
#[command(name = "kivy-time", version, about = "A temporal key/value database")]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
    #[command(flatten)]
    global: client::Global,
}

#[derive(Subcommand)]
enum Cmd {
    /// Run the server (until SIGTERM / SIGINT; SIGHUP reloads the log filter, tokens and HTTPS certificates).
    Serve {
        #[command(flatten)]
        src: SourceArgs,
        /// What to do about WAL corruption with valid records after it
        /// (a torn tail is always repaired).
        #[arg(long, value_enum, default_value_t = WalRecovery::Strict)]
        wal_recovery: WalRecovery,
    },
    #[command(flatten)]
    Data(Box<client::DataCmd>),
    /// Show and check the server configuration.
    Config {
        #[command(subcommand)]
        cmd: ConfigCmd,
    },
    /// Parse and convert times (no server needed).
    Time {
        #[command(subcommand)]
        cmd: TimeCmd,
    },
    /// Explain cron expressions (no server needed).
    Cron {
        #[command(subcommand)]
        cmd: CronCmd,
    },
    /// Access tokens.
    Token {
        #[command(subcommand)]
        cmd: TokenCmd,
    },
    /// Print a shell completion script (with key-name completion from the server).
    /// bash: `source <(kivy-time completions bash)`; zsh: `source <(kivy-time completions zsh)`;
    /// fish: `kivy-time completions fish | source`.
    Completions { shell: Shell },
    /// Print the man page (or write one page per command into --dir).
    Man {
        #[arg(long)]
        dir: Option<PathBuf>,
    },
    /// Maintenance: `verify`, `restore` and `reshard` work on a stopped
    /// server's data directory; the others ask the running server.
    Admin {
        #[command(subcommand)]
        cmd: AdminCmd,
    },
}

#[derive(Subcommand)]
enum CronCmd {
    /// Show what an expression means and when it fires next.
    Explain {
        expr: String,
        /// Zone the expression runs in. Default: the system zone.
        #[arg(long)]
        tz: Option<String>,
        /// How many upcoming times to list.
        #[arg(long, default_value_t = 10)]
        next: usize,
        /// List times after this one (any `kivy-time time convert` input). Default: now.
        #[arg(long)]
        after: Option<String>,
    },
}

#[derive(Subcommand)]
enum TokenCmd {
    /// Print a new token and the config lines that accept it (only the hash is stored).
    Create {
        /// Name shown in logs and metrics.
        #[arg(long, default_value = "default")]
        name: String,
        /// Comma-separated: read, write, admin; `read:jobs/` limits a scope to a key prefix.
        #[arg(long, value_delimiter = ',', default_value = "read,write")]
        scopes: Vec<String>,
    },
}

#[derive(Copy, Clone, ValueEnum)]
enum WalRecovery {
    /// Refuse to start.
    Strict,
    /// Keep everything before the bad record, quarantine the rest.
    PointInTime,
    /// Skip bad records and go on (revisions may have gaps).
    SkipCorrupted,
}

impl From<WalRecovery> for kivy_time_core::RecoveryMode {
    fn from(w: WalRecovery) -> Self {
        match w {
            WalRecovery::Strict => Self::TolerateTail,
            WalRecovery::PointInTime => Self::PointInTime,
            WalRecovery::SkipCorrupted => Self::SkipCorrupted,
        }
    }
}

#[derive(Copy, Clone, ValueEnum)]
enum Shell {
    Bash,
    Zsh,
    Fish,
    Elvish,
    Powershell,
}

#[derive(Subcommand)]
enum AdminCmd {
    #[command(flatten)]
    Online(client::AdminOnline),
    /// Check snapshots and WAL checksums without changing anything.
    /// Exit code 1 when an error is found.
    Verify {
        /// Data directory. Default: server.data_dir from the config.
        #[arg(long)]
        data_dir: Option<PathBuf>,
        #[command(flatten)]
        src: SourceArgs,
    },
    /// Restore a backup into a new data directory (offline). Checks every
    /// file and the content checksum before moving it into place.
    Restore {
        /// The backup directory (from `kivy-time admin backup`).
        backup: PathBuf,
        /// New data directory; must not exist. Default: server.data_dir from the config.
        #[arg(long)]
        data_dir: Option<PathBuf>,
        /// Engine to restore into (memory or fjall). Default: the backup's.
        #[arg(long)]
        engine: Option<String>,
        #[command(flatten)]
        src: SourceArgs,
    },
    /// Change the number of shards (offline; checks a checksum before swapping).
    Reshard {
        /// New shard count.
        #[arg(long)]
        shards: u16,
        /// Data directory. Default: server.data_dir from the config.
        #[arg(long)]
        data_dir: Option<PathBuf>,
        #[command(flatten)]
        src: SourceArgs,
    },
}

#[derive(Subcommand)]
enum ConfigCmd {
    /// Print the default configuration as TOML.
    PrintDefault,
    /// Check a config file on its own; without PATH, check the full effective config.
    Check { path: Option<PathBuf> },
    /// Print the effective configuration (all layers merged).
    Show {
        #[command(flatten)]
        src: SourceArgs,
    },
}

#[derive(clap::Args)]
struct SourceArgs {
    /// Config file, on top of /etc/kivy-time/kivy-time.toml and ~/.config/kivy-time/kivy-time.toml.
    #[arg(short, long)]
    config: Option<PathBuf>,
    /// Override a setting: --set section.key=value (repeatable).
    #[arg(long = "set", value_name = "SECTION.KEY=VALUE")]
    set: Vec<String>,
}

#[derive(clap::Args)]
struct TimeOut {
    /// Output format (`kivy-time time convert --time-format all now` lists them).
    #[arg(long, default_value = "rfc3339")]
    time_format: String,
    /// Zone for civil input and zone-aware output. Default: the system zone.
    #[arg(long)]
    tz: Option<String>,
}

#[derive(Subcommand)]
enum TimeCmd {
    /// Print the current time.
    Now {
        #[command(flatten)]
        out: TimeOut,
    },
    /// Parse a time and print it in another format.
    Convert {
        input: String,
        #[command(flatten)]
        out: TimeOut,
        /// Unit for bare integers: s, ms, us, ns.
        #[arg(long)]
        unit: Option<Unit>,
        /// strptime pattern for the input.
        #[arg(long)]
        input_format: Option<String>,
        /// Also print the range the input names, e.g. a whole day for a date.
        #[arg(long)]
        range: bool,
    },
}

/// Exit codes follow the error table in plan.md: 2 = invalid input.
fn exit_code(e: &anyhow::Error) -> u8 {
    if let Some(c) = client::exit_code(e) {
        c
    } else if e.is::<ConfigError>() || e.is::<time::TimeError>() || e.is::<CronInputError>() {
        2
    } else {
        1
    }
}

fn main() -> ExitCode {
    // Answers the shell's completion requests (`COMPLETE=<shell> kivy-time ...`).
    clap_complete::CompleteEnv::with_factory(Cli::command).complete();
    let cli = Cli::parse();
    let env: Env = std::env::vars().collect();
    let old = kivy_time_server::config::old_env_vars(&env);
    if !old.is_empty() {
        eprintln!(
            "warning: ignored {} (loop was renamed kivy-time: use KIVY_TIME_*)",
            old.join(", ")
        );
    }
    match run(cli, &env) {
        Ok(()) => ExitCode::SUCCESS,
        // `kivy-time man | head`: the reader went away; not an error. A broken
        // pipe to the server is one, though.
        Err(e)
            if !e
                .chain()
                .any(<dyn std::error::Error>::is::<kivy_time_client::ClientError>)
                && e.chain().any(|c| {
                    c.downcast_ref::<std::io::Error>()
                        .is_some_and(|io| io.kind() == std::io::ErrorKind::BrokenPipe)
                }) =>
        {
            ExitCode::SUCCESS
        }
        Err(e) => {
            if !e.is::<client::Missing>() {
                eprintln!("error: {e:#}");
            }
            ExitCode::from(exit_code(&e))
        }
    }
}

fn run(cli: Cli, env: &Env) -> anyhow::Result<()> {
    match cli.cmd {
        Cmd::Serve { src, wal_recovery } => {
            let cfg = load(&src, env)?;
            let (file, set, env2) = (src.config.clone(), src.set.clone(), env.clone());
            let reload = move || {
                Config::load(&Sources {
                    config_file: file.as_deref(),
                    env: &env2,
                    overrides: &set,
                    skip_system_files: false,
                })
                .map_err(|e| e.to_string())
            };
            Ok(kivy_time_server::serve::serve(
                &cfg,
                env,
                wal_recovery.into(),
                reload,
            )?)
        }
        Cmd::Data(cmd) => client::data(cli.global, *cmd, env),
        Cmd::Admin {
            cmd: AdminCmd::Online(cmd),
        } => client::admin(cli.global, cmd, env),
        Cmd::Token {
            cmd: TokenCmd::Create { name, scopes },
        } => {
            for s in &scopes {
                kivy_time_server::tokens::check_scope(s).map_err(client::Usage)?;
            }
            let t = kivy_time_server::tokens::generate();
            println!("{t}\n");
            println!("# Add to kivy-time.toml (the token itself is not stored; keep it safe):");
            println!(
                "[[auth.tokens]]\nname = {name:?}\nsha256 = \"{}\"\nscopes = {scopes:?}",
                kivy_time_server::tokens::hash(&t)
            );
            Ok(())
        }
        Cmd::Completions { shell } => {
            let name = match shell {
                Shell::Bash => "bash",
                Shell::Zsh => "zsh",
                Shell::Fish => "fish",
                Shell::Elvish => "elvish",
                Shell::Powershell => "powershell",
            };
            // The registration script CompleteEnv prints for COMPLETE=<shell>.
            let st = std::process::Command::new(std::env::current_exe()?)
                .env("COMPLETE", name)
                .status()?;
            anyhow::ensure!(st.success(), "generating completions failed");
            Ok(())
        }
        Cmd::Man { dir } => {
            let cmd = Cli::command();
            match dir {
                Some(d) => {
                    std::fs::create_dir_all(&d)?;
                    clap_mangen::generate_to(cmd, &d)?;
                    println!("man pages written to {}", d.display());
                }
                None => clap_mangen::Man::new(cmd).render(&mut std::io::stdout())?,
            }
            Ok(())
        }
        Cmd::Config { cmd } => config(cmd, env),
        Cmd::Time { cmd } => time_cmd(cmd),
        Cmd::Cron {
            cmd:
                CronCmd::Explain {
                    expr,
                    tz,
                    next,
                    after,
                },
        } => cron_explain(&expr, tz.as_deref(), next, after.as_deref()),
        Cmd::Admin {
            cmd: AdminCmd::Verify { data_dir, src },
        } => {
            let dir = data_dir_of(data_dir, &src, env)?;
            let lines = kivy_time_core::verify_dir(&dir)?;
            for l in &lines {
                println!("{l}");
            }
            if lines.iter().any(|l| l.starts_with("ERROR")) {
                anyhow::bail!("{}: corruption found", dir.display());
            }
            println!("{}: ok", dir.display());
            Ok(())
        }
        Cmd::Admin {
            cmd:
                AdminCmd::Restore {
                    backup,
                    data_dir,
                    engine,
                    src,
                },
        } => {
            let cfg = load(&src, env)?;
            let dir = data_dir.unwrap_or_else(|| cfg.data_dir().to_owned());
            let store =
                kivy_time_server::db::db_config(&cfg, kivy_time_core::RecoveryMode::default())
                    .store;
            let engine = engine
                .map(|e| {
                    kivy_time_core::Engine::from_name(&e).ok_or_else(|| {
                        client::Usage(format!("unknown engine {e:?} (memory, fjall)"))
                    })
                })
                .transpose()?;
            let i = kivy_time_core::backup::restore(&backup, &dir, engine, &store)?;
            println!(
                "{}: restored {} keys over {} shards (revs {:?}, checksum {:016x})",
                dir.display(),
                i.keys,
                i.shards,
                i.revs,
                i.checksum
            );
            Ok(())
        }
        Cmd::Admin {
            cmd:
                AdminCmd::Reshard {
                    shards,
                    data_dir,
                    src,
                },
        } => {
            let cfg = load(&src, env)?;
            let dir = data_dir.unwrap_or_else(|| cfg.data_dir().to_owned());
            let store =
                kivy_time_server::db::db_config(&cfg, kivy_time_core::RecoveryMode::default())
                    .store;
            let r = kivy_time_core::reshard(&dir, shards, &store)?;
            println!(
                "{}: {} keys moved from {} to {} shards (checksum {:016x})",
                dir.display(),
                r.keys,
                r.from,
                r.to,
                r.checksum
            );
            Ok(())
        }
    }
}

fn load(src: &SourceArgs, env: &Env) -> anyhow::Result<Config> {
    Ok(Config::load(&Sources {
        config_file: src.config.as_deref(),
        env,
        overrides: &src.set,
        skip_system_files: false,
    })?)
}

fn data_dir_of(dir: Option<PathBuf>, src: &SourceArgs, env: &Env) -> anyhow::Result<PathBuf> {
    match dir {
        Some(d) => Ok(d),
        None => Ok(load(src, env)?.data_dir().to_owned()),
    }
}

fn config(cmd: ConfigCmd, env: &Env) -> anyhow::Result<()> {
    match cmd {
        ConfigCmd::PrintDefault => print!("{}", Config::default_toml()),
        ConfigCmd::Check { path: Some(p) } => {
            let empty = Env::from([("HOME".to_owned(), "/".to_owned())]);
            Config::load(&Sources {
                config_file: Some(&p),
                env: &empty,
                overrides: &[],
                skip_system_files: true,
            })?;
            println!("{}: ok", p.display());
        }
        ConfigCmd::Check { path: None } => {
            Config::load(&Sources {
                config_file: None,
                env,
                overrides: &[],
                skip_system_files: false,
            })?;
            println!("ok");
        }
        ConfigCmd::Show { src } => {
            let cfg = Config::load(&Sources {
                config_file: src.config.as_deref(),
                env,
                overrides: &src.set,
                skip_system_files: false,
            })?;
            print!("{}", cfg.to_toml());
        }
    }
    Ok(())
}

fn cron_explain(expr: &str, tz: Option<&str>, n: usize, after: Option<&str>) -> anyhow::Result<()> {
    use kivy_time_core::schedule::{Cron, DayRule, Schedule};
    let c = Cron::parse(expr)
        .map_err(|e| CronInputError(format!("{e}\n  {expr}\n  {}^", " ".repeat(e.pos))))?;
    let tz = zone(tz)?;
    let now = Nanos::now();
    let start = match after {
        Some(a) => time::parse(
            a,
            &ParseOpts {
                now,
                tz: tz.clone(),
                unit: None,
                input_format: None,
            },
        )?
        .start(),
        None => now,
    };
    println!("expression    {}", c.source());
    for (name, v) in c.describe() {
        println!("{name:<13} {v}");
    }
    let days = match c.day_rule() {
        DayRule::Or => "day-of-month OR day-of-week (both restricted)",
        DayRule::And => "day-of-month AND day-of-week (one starts with *)",
        DayRule::WeekdayOnly => "day-of-week only (day-of-month is ?)",
        DayRule::MonthDayOnly => "day-of-month only (day-of-week is ?)",
    };
    println!("days          {days}");
    let dst = if c.is_fixed() {
        "fixed time: a skipped time fires at the jump; a repeated time fires once"
    } else {
        "interval: follows real time (both copies of a repeated hour fire)"
    };
    println!("DST           {dst}");
    println!(
        "next {n} in {}:",
        tz.iana_name().unwrap_or("the system zone")
    );
    let s = Schedule::Cron(Box::new(c), tz.clone());
    let mut cur = start;
    for _ in 0..n {
        let Some(t) = s.next_after(start, cur) else {
            println!("  (no more occurrences within 400 years)");
            break;
        };
        println!("  {}", time::format(t, &Format::Rfc3339(None), &tz, now)?);
        cur = t;
    }
    Ok(())
}

/// A bad cron expression (exit code 2).
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
struct CronInputError(String);

fn zone(tz: Option<&str>) -> anyhow::Result<TimeZone> {
    Ok(match tz {
        Some(name) => {
            TimeZone::get(name).map_err(|e| client::Usage(format!("--tz {name:?}: {e}")))?
        }
        None => TimeZone::system(),
    })
}

fn print_time(t: Nanos, out: &TimeOut, tz: &TimeZone, now: Nanos) -> anyhow::Result<()> {
    if out.time_format == "all" {
        for (name, r) in time::format_all(t, tz, now) {
            match r {
                Ok(s) => println!("{name:<12} {s}"),
                Err(e) => println!("{name:<12} ({e})"),
            }
        }
    } else {
        let f: Format = out.time_format.parse()?;
        println!("{}", time::format(t, &f, tz, now)?);
    }
    Ok(())
}

fn time_cmd(cmd: TimeCmd) -> anyhow::Result<()> {
    let now = Nanos::now();
    match cmd {
        TimeCmd::Now { out } => print_time(now, &out, &zone(out.tz.as_deref())?, now),
        TimeCmd::Convert {
            input,
            out,
            unit,
            input_format,
            range,
        } => {
            let tz = zone(out.tz.as_deref())?;
            let opts = ParseOpts {
                now,
                tz: tz.clone(),
                unit,
                input_format: input_format.as_deref(),
            };
            let p = time::parse(&input, &opts)?;
            print_time(p.start(), &out, &tz, now)?;
            if range {
                let f = if out.time_format == "all" {
                    Format::Rfc3339(None)
                } else {
                    out.time_format.parse()?
                };
                println!(
                    "range [{}, {}) precision {:?}",
                    time::format(p.range.start, &f, &tz, now)?,
                    time::format(p.range.end, &f, &tz, now)?,
                    p.precision
                );
            }
            Ok(())
        }
    }
}
