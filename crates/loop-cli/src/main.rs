//! `loop`: the command-line client and server entry point.

use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Parser, Subcommand};
use jiff::tz::TimeZone;
use loop_core::time::{self, Format, Nanos, ParseOpts, Unit};
use loop_server::config::{Config, ConfigError, Env, Sources};

#[derive(Parser)]
#[command(name = "loop", version, about = "A temporal key/value database")]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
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
    /// Offline maintenance of a data directory (the server must be stopped).
    Admin {
        #[command(subcommand)]
        cmd: AdminCmd,
    },
}

#[derive(Subcommand)]
enum AdminCmd {
    /// Check snapshots and WAL checksums without changing anything.
    /// Exit code 1 when an error is found.
    Verify {
        /// Data directory. Default: storage.data_dir from the config.
        #[arg(long)]
        data_dir: Option<PathBuf>,
        #[command(flatten)]
        src: SourceArgs,
    },
    /// Change the number of shards (offline; checks a checksum before swapping).
    Reshard {
        /// New shard count.
        #[arg(long)]
        shards: u16,
        /// Data directory. Default: storage.data_dir from the config.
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
    /// Config file, on top of /etc/loop/loop.toml and ~/.config/loop/loop.toml.
    #[arg(short, long)]
    config: Option<PathBuf>,
    /// Override a setting: --set section.key=value (repeatable).
    #[arg(long = "set", value_name = "SECTION.KEY=VALUE")]
    set: Vec<String>,
}

#[derive(clap::Args)]
struct TimeOut {
    /// Output format (`loop time convert --time-format all now` lists them).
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
    if e.is::<ConfigError>() || e.is::<time::TimeError>() {
        2
    } else {
        1
    }
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let env: Env = std::env::vars().collect();
    match run(cli, &env) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {e:#}");
            ExitCode::from(exit_code(&e))
        }
    }
}

fn run(cli: Cli, env: &Env) -> anyhow::Result<()> {
    match cli.cmd {
        Cmd::Config { cmd } => config(cmd, env),
        Cmd::Time { cmd } => time_cmd(cmd),
        Cmd::Admin {
            cmd: AdminCmd::Verify { data_dir, src },
        } => {
            let dir = data_dir_of(data_dir, &src, env)?;
            let lines = loop_core::verify_dir(&dir)?;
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
                AdminCmd::Reshard {
                    shards,
                    data_dir,
                    src,
                },
        } => {
            let cfg = load(&src, env)?;
            let dir = data_dir.unwrap_or_else(|| cfg.data_dir().to_owned());
            let store = loop_server::db::db_config(&cfg, loop_core::RecoveryMode::default()).store;
            let r = loop_core::reshard(&dir, shards, &store)?;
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

fn zone(tz: Option<&str>) -> anyhow::Result<TimeZone> {
    Ok(match tz {
        Some(name) => TimeZone::get(name)?,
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
