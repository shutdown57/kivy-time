//! `[[hooks]]`: a command per event, without a shell. The event JSON is on
//! stdin, `KIVY_TIME_*` variables describe it; exit 0 acks, anything else (or the
//! timeout) retries. Delivery runs through `webhooks::deliver`.

use std::process::Stdio;
use std::time::Duration;

use kivy_time_core::Event;
use kivy_time_core::time::{Format, Nanos};
use tokio::io::AsyncWriteExt;

use crate::config::Hook;
use crate::json::Out;
use crate::webhooks::Outcome;

pub async fn run(h: &Hook, ev: &Event) -> Outcome {
    let retry = |why: String| Outcome::Retry { after: None, why };
    let out = Out {
        fmt: Format::Rfc3339(None),
        tz: jiff::tz::TimeZone::UTC,
        now: Nanos::now(),
    };
    let mut cmd = tokio::process::Command::new(&h.command[0]);
    cmd.args(&h.command[1..])
        .env("KIVY_TIME_HOOK", &h.name)
        .env("KIVY_TIME_KEY", &*ev.key)
        .env("KIVY_TIME_EVENT_ID", ev.id.to_string())
        .env(
            "KIVY_TIME_TIME",
            out.time(ev.time).as_str().unwrap_or_default(),
        )
        .env("KIVY_TIME_TIME_NS", ev.time.0.to_string())
        .env("KIVY_TIME_DELIVERY_COUNT", ev.delivery_count.to_string())
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .process_group(0)
        .kill_on_drop(true);
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => return retry(format!("{}: {e}", h.command[0])),
    };
    let pid = child.id();
    if let Some(mut stdin) = child.stdin.take() {
        // A command that doesn't read stdin closes it early: not an error.
        let _ = stdin
            .write_all(format!("{}\n", out.event(ev)).as_bytes())
            .await;
    }
    match tokio::time::timeout(
        Duration::from_secs(h.timeout_secs),
        child.wait_with_output(),
    )
    .await
    {
        Ok(Ok(o)) if o.status.success() => Outcome::Ok,
        Ok(Ok(o)) => {
            let err = String::from_utf8_lossy(&o.stderr);
            let tail: String = err
                .chars()
                .rev()
                .take(500)
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect();
            retry(format!("{}: {}: {}", h.command[0], o.status, tail.trim()))
        }
        Ok(Err(e)) => retry(format!("{}: {e}", h.command[0])),
        Err(_) => {
            // The whole process group, so children of the command go too.
            if let Some(pid) = pid.and_then(|p| rustix::process::Pid::from_raw(p.cast_signed())) {
                let _ = rustix::process::kill_process_group(pid, rustix::process::Signal::KILL);
            }
            retry(format!(
                "{}: timed out after {}s",
                h.command[0], h.timeout_secs
            ))
        }
    }
}
