//! CLI profiles: `~/.config/kivy-time/cli.toml` (or `$XDG_CONFIG_HOME/kivy-time/cli.toml`).
//!
//! ```toml
//! [profiles.default]          # used when no --profile / KIVY_TIME_PROFILE is given
//! socket = "/run/kivy-time/kivy-time.sock"
//! output = "json"
//!
//! [profiles.prod]
//! socket = "/srv/kivy-time/kivy-time.sock"
//! token_file = "~/.config/kivy-time/prod.token"
//! tz = "UTC"
//! time_format = "ns"
//! timeout = "5s"
//! ```

use std::collections::BTreeMap;
use std::path::PathBuf;

use kivy_time_server::config::Env;
use serde::Deserialize;

use crate::client::{OutFmt, Usage};

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Profile {
    pub socket: Option<PathBuf>,
    pub token_file: Option<PathBuf>,
    pub output: Option<OutFmt>,
    pub tz: Option<String>,
    pub time_format: Option<String>,
    pub timeout: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct File {
    #[serde(default)]
    profiles: BTreeMap<String, Profile>,
}

fn path(env: &Env) -> Option<PathBuf> {
    let base = env
        .get("XDG_CONFIG_HOME")
        .filter(|d| !d.is_empty())
        .map(PathBuf::from)
        .or_else(|| env.get("HOME").map(|h| PathBuf::from(h).join(".config")))?;
    Some(base.join("kivy-time/cli.toml"))
}

fn expand(p: PathBuf, env: &Env) -> PathBuf {
    match (p.strip_prefix("~"), env.get("HOME")) {
        (Ok(rest), Some(h)) => PathBuf::from(h).join(rest),
        _ => p,
    }
}

/// The profile `name` (else `$KIVY_TIME_PROFILE`, else `default`). A missing file
/// or a missing `default` profile is fine; a missing named profile is not.
///
/// # Errors
/// The file does not parse, or the named profile does not exist.
pub fn load(name: Option<&str>, env: &Env) -> anyhow::Result<Profile> {
    let name = name.map(str::to_owned).or_else(|| {
        env.get("KIVY_TIME_PROFILE")
            .filter(|p| !p.is_empty())
            .cloned()
    });
    let Some(p) = path(env) else {
        return Ok(Profile::default());
    };
    let text = match std::fs::read_to_string(&p) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(anyhow::Error::from(e).context(format!("reading {}", p.display()))),
    };
    let mut f: File = toml::from_str(&text).map_err(|e| Usage(format!("{}: {e}", p.display())))?;
    let prof = match name {
        Some(n) => f
            .profiles
            .remove(&n)
            .ok_or_else(|| Usage(format!("no profile {n:?} in {}", p.display())))?,
        None => f.profiles.remove("default").unwrap_or_default(),
    };
    Ok(Profile {
        socket: prof.socket.map(|s| expand(s, env)),
        token_file: prof.token_file.map(|s| expand(s, env)),
        ..prof
    })
}
