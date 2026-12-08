//! Webhooks (Standard Webhooks over HTTP POST) and the delivery loop they
//! share with hooks. Each target is a durable subscription (`webhook/<name>`,
//! `hook/<name>`), so it gets the retained log, `durable_rev` gating,
//! redelivery and the DLQ.

pub mod sign;
pub mod ssrf;

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use kivy_time_core::time::{Format, Nanos};
use kivy_time_core::{Db, Deliver, Event, SubConfig};
use serde_json::json;
use tokio::sync::{Semaphore, watch};
use tokio::task::{JoinHandle, JoinSet};

use crate::config::{Config, Endpoint};
use crate::json::Out;
use crate::metrics::DELIVERIES;

/// What a delivery attempt came to.
#[derive(Debug)]
pub enum Outcome {
    Ok,
    /// Try again, after `after` (`Retry-After`) or the schedule's next step.
    Retry {
        after: Option<Duration>,
        why: String,
    },
    /// The receiver is gone for good (`410 Gone`): stop delivering.
    Gone(String),
}

/// One webhook endpoint or hook.
pub struct Target {
    pub kind: &'static str,
    pub name: String,
    pub sub: String,
    /// Wait before each attempt; its length is the number of attempts.
    pub schedule: Vec<Duration>,
    pub concurrency: usize,
}

/// `webhook://https://...` style URL check for the config: http(s), with a host.
///
/// # Errors
/// What is wrong with it.
pub fn check_url(url: &str, https_only: bool) -> Result<(), String> {
    let u = reqwest::Url::parse(url).map_err(|e| format!("url {url:?}: {e}"))?;
    match u.scheme() {
        "https" => {}
        "http" if !https_only => {}
        s => {
            return Err(format!(
                "url {url:?}: scheme {s} not allowed (http, https; webhooks.https_only)"
            ));
        }
    }
    if u.host_str().is_none_or(str::is_empty) {
        return Err(format!("url {url:?}: no host"));
    }
    Ok(())
}

fn random_bytes<const N: usize>() -> [u8; N] {
    let mut b = [0u8; N];
    rustix::rand::getrandom(&mut b, rustix::rand::GetRandomFlags::empty()).expect("getrandom");
    b
}

/// `d` ± 20%.
fn jitter(d: Duration) -> Duration {
    let r = f64::from(u32::from_le_bytes(random_bytes())) / f64::from(u32::MAX);
    d.mul_f64(0.8 + 0.4 * r)
}

/// Runs `target` until `stop`: fetch, deliver with `send`, then ack or
/// schedule the retry. After the last attempt the event goes to the DLQ.
pub async fn deliver<F, Fut>(db: Arc<Db>, t: Target, mut stop: watch::Receiver<bool>, send: F)
where
    F: Fn(Arc<Event>) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Outcome> + Send + 'static,
{
    let (send, t) = (Arc::new(send), Arc::new(t));
    let slots = Arc::new(Semaphore::new(t.concurrency));
    let gone = Arc::new(AtomicBool::new(false));
    let mut tasks = JoinSet::new();
    let mut idle = Duration::from_millis(2);
    while !*stop.borrow() && !gone.load(Ordering::Relaxed) {
        while tasks.try_join_next().is_some() {}
        let free = slots.available_permits();
        let evs = if free == 0 {
            Vec::new()
        } else {
            db.fetch(&t.sub, "deliver", free).await.unwrap_or_else(|e| {
                tracing::warn!(kind = t.kind, target = %t.name, "fetch: {e}");
                Vec::new()
            })
        };
        // ponytail: polls (2 → 200 ms) like the HTTP long poll; a notify would cut the latency.
        if evs.is_empty() {
            tokio::select! {
                () = tokio::time::sleep(idle) => {}
                _ = stop.changed() => {}
            }
            idle = (idle * 2).min(Duration::from_millis(200));
            continue;
        }
        idle = Duration::from_millis(2);
        for ev in evs {
            let permit = slots.clone().acquire_owned().await.expect("never closed");
            let (db, t, send, gone) = (db.clone(), t.clone(), send.clone(), gone.clone());
            tasks.spawn(async move {
                let out = send(ev.clone()).await;
                settle(&db, &t, &ev, out, &gone).await;
                drop(permit);
            });
        }
    }
    while tasks.join_next().await.is_some() {}
}

async fn settle(db: &Db, t: &Target, ev: &Event, out: Outcome, gone: &AtomicBool) {
    let count = |o: &'static str| {
        metrics::counter!(DELIVERIES, "kind" => t.kind, "target" => t.name.clone(), "outcome" => o)
            .increment(1);
    };
    let (kind, name, id, n) = (t.kind, &t.name, ev.id, ev.delivery_count);
    match out {
        Outcome::Ok => {
            count("ok");
            if let Err(e) = db.ack(&t.sub, ev.id).await {
                tracing::warn!(kind, target = %name, %id, "ack: {e}");
            }
        }
        Outcome::Gone(why) => {
            count("gone");
            gone.store(true, Ordering::Relaxed);
            // ponytail: disabled until restart, and the subscription keeps holding
            // retained events; remove the endpoint from the config to free them.
            tracing::error!(kind, target = %name, "{why}: delivery stopped until restart; remove it from the config if it is gone for good");
        }
        Outcome::Retry { after, why } => {
            let n = n as usize;
            let delay = if n >= t.schedule.len() {
                count("dead");
                tracing::error!(kind, target = %name, %id, attempts = n, "{why}; giving up, the event goes to the DLQ");
                Duration::ZERO
            } else {
                count("failed");
                let d = after.map_or_else(
                    || jitter(t.schedule[n]),
                    |a| a.min(Duration::from_secs(86_400)),
                );
                tracing::warn!(kind, target = %name, %id, attempt = n, "{why}; retrying in {d:?}");
                d
            };
            let _ = db.nack(&t.sub, ev.id, Some(delay));
        }
    }
}

/// The subscription behind a target.
fn sub_config(filter: &str, attempts: usize, ack_wait: Duration, inflight: usize) -> SubConfig {
    SubConfig {
        filter: crate::input::filter(filter),
        ack_wait,
        max_inflight: u32::try_from(inflight).unwrap_or(u32::MAX),
        max_deliveries: u32::try_from(attempts).unwrap_or(u32::MAX),
        backoff: Vec::new(),
        ordered_per_key: false,
        deliver: Deliver::New,
    }
}

/// Creates the subscriptions for `want`; drops `webhook/` and `hook/` ones
/// that are no longer configured or whose config changed (a changed one
/// starts over from new events).
async fn reconcile(db: &Db, want: &[(String, SubConfig)]) -> Result<(), kivy_time_core::Error> {
    let w: HashMap<&str, &SubConfig> = want.iter().map(|(n, c)| (n.as_str(), c)).collect();
    for (name, cfg) in db.subs() {
        if !(name.starts_with("webhook/") || name.starts_with("hook/")) {
            continue;
        }
        match w.get(&*name) {
            Some(c) if **c == cfg => continue,
            Some(_) => tracing::warn!(sub = %name, "config changed: starting over from new events"),
            None => tracing::info!(sub = %name, "no longer configured: removed"),
        }
        db.sub_delete(&name).await?;
    }
    for (n, c) in want {
        db.sub_create(n, c.clone()).await?;
    }
    Ok(())
}

struct Sender {
    client: reqwest::Client,
    guard: ssrf::Guard,
    hosts: Mutex<HashMap<String, Arc<Semaphore>>>,
    per_host: usize,
    max_body: usize,
}

struct Ep {
    url: reqwest::Url,
    keys: Vec<Vec<u8>>,
}

fn chain(e: &dyn std::error::Error) -> String {
    let mut s = e.to_string();
    let mut cur = e.source();
    while let Some(c) = cur {
        s = format!("{s}: {c}");
        cur = c.source();
    }
    s
}

fn retry_after(h: &reqwest::header::HeaderMap) -> Option<Duration> {
    let v = h.get(reqwest::header::RETRY_AFTER)?.to_str().ok()?.trim();
    if let Ok(s) = v.parse::<u64>() {
        return Some(Duration::from_secs(s));
    }
    let at = jiff::fmt::rfc2822::DateTimeParser::new()
        .parse_timestamp(v)
        .ok()?;
    Some(
        jiff::Timestamp::now()
            .duration_until(at)
            .try_into()
            .unwrap_or_default(),
    )
}

impl Sender {
    async fn post(&self, ep: &Ep, ev: &Event) -> Outcome {
        let retry = |why: String| Outcome::Retry { after: None, why };
        let host = ep.url.host_str().unwrap_or_default().to_ascii_lowercase();
        if let Err(e) = self.guard.check_literal(&host) {
            return retry(e);
        }
        let slot = self
            .hosts
            .lock()
            .expect("hosts")
            .entry(host)
            .or_insert_with(|| Arc::new(Semaphore::new(self.per_host)))
            .clone();
        let _slot = slot.acquire_owned().await.expect("never closed");
        let out = Out {
            fmt: Format::Rfc3339(None),
            tz: jiff::tz::TimeZone::UTC,
            now: Nanos::now(),
        };
        let body =
            json!({"type": "kivy-time.due", "timestamp": out.time(ev.fired_at), "data": out.event(ev)})
                .to_string();
        let (id, ts) = (ev.id.to_string(), jiff::Timestamp::now().as_second());
        let trace: String = random_bytes::<24>()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        let r = self
            .client
            .post(ep.url.clone())
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .header("webhook-id", &id)
            .header("webhook-timestamp", ts.to_string())
            .header(
                "webhook-signature",
                sign::sign(&ep.keys, &id, ts, body.as_bytes()),
            )
            .header(
                "traceparent",
                format!("00-{}-{}-01", &trace[..32], &trace[32..]),
            )
            .body(body)
            .send()
            .await;
        let mut resp = match r {
            Ok(r) => r,
            Err(e) => return retry(chain(&e)),
        };
        let status = resp.status();
        let after = retry_after(resp.headers());
        // Read (and drop) the body up to the cap so the connection can be reused.
        let mut read = 0;
        while read <= self.max_body {
            match resp.chunk().await {
                Ok(Some(c)) => read += c.len(),
                _ => break,
            }
        }
        match status.as_u16() {
            200..=299 => Outcome::Ok,
            410 => Outcome::Gone(format!("{} answered 410 Gone", ep.url)),
            300..=399 => retry(format!("HTTP {status} (redirects are not followed)")),
            _ => Outcome::Retry {
                after,
                why: format!("HTTP {status}"),
            },
        }
    }
}

/// Reconciles the subscriptions, then runs every webhook endpoint and hook
/// until `stop`.
///
/// # Errors
/// A bad endpoint, or creating a subscription failed.
pub async fn start(
    db: &Arc<Db>,
    cfg: &Config,
    stop: &watch::Receiver<bool>,
) -> Result<Vec<JoinHandle<()>>, String> {
    let w = &cfg.webhooks;
    let schedule: Vec<Duration> = w
        .retry_schedule
        .iter()
        .map(|d| crate::input::duration(d))
        .collect::<Result<_, _>>()?;
    let timeout = Duration::from_millis(w.timeout_ms);
    // Unacked this long → redelivered; well past a slow attempt.
    let ack_wait = timeout * 2 + Duration::from_secs(60);
    let mut want = Vec::new();
    for e in &w.endpoints {
        want.push((
            format!("webhook/{}", e.name),
            sub_config(&e.filter, schedule.len(), ack_wait, w.max_inflight as usize),
        ));
    }
    let hook_schedule = |h: &crate::config::Hook| -> Vec<Duration> {
        let steps = [0, 1, 5, 30, 300];
        (0..h.max_attempts as usize)
            .map(|i| Duration::from_secs(steps[i.min(steps.len() - 1)]))
            .collect()
    };
    for h in &cfg.hooks {
        let ack = Duration::from_secs(h.timeout_secs) + Duration::from_secs(60);
        want.push((
            format!("hook/{}", h.name),
            sub_config(
                &h.filter,
                h.max_attempts as usize,
                ack,
                h.max_concurrency as usize,
            ),
        ));
    }
    reconcile(db, &want)
        .await
        .map_err(|e| format!("webhook / hook subscriptions: {e}"))?;

    let mut tasks = Vec::new();
    if !w.endpoints.is_empty() {
        let guard = ssrf::Guard {
            allow_private: w.allow_private,
            allow_hosts: w
                .allow_hosts
                .iter()
                .map(|h| h.to_ascii_lowercase())
                .collect(),
        };
        let client = reqwest::Client::builder()
            .dns_resolver(Arc::new(ssrf::Resolver::system(guard.clone())))
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .https_only(w.https_only)
            .connect_timeout(Duration::from_millis(w.connect_timeout_ms))
            .timeout(timeout)
            .user_agent(concat!("kivy-time/", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(|e| format!("webhooks: {e}"))?;
        let sender = Arc::new(Sender {
            client,
            guard,
            hosts: Mutex::new(HashMap::new()),
            per_host: w.per_host_concurrency as usize,
            max_body: w.max_response_bytes as usize,
        });
        for e in &w.endpoints {
            let ep = Arc::new(endpoint(e, &sender.guard)?);
            let t = Target {
                kind: "webhook",
                name: e.name.clone(),
                sub: format!("webhook/{}", e.name),
                schedule: schedule.clone(),
                concurrency: w.max_inflight as usize,
            };
            let sender = sender.clone();
            tasks.push(tokio::spawn(deliver(
                db.clone(),
                t,
                stop.clone(),
                move |ev| {
                    let (sender, ep) = (sender.clone(), ep.clone());
                    async move { sender.post(&ep, &ev).await }
                },
            )));
        }
    }
    for h in &cfg.hooks {
        let t = Target {
            kind: "hook",
            name: h.name.clone(),
            sub: format!("hook/{}", h.name),
            schedule: hook_schedule(h),
            concurrency: h.max_concurrency as usize,
        };
        let h = Arc::new(h.clone());
        tasks.push(tokio::spawn(deliver(
            db.clone(),
            t,
            stop.clone(),
            move |ev| {
                let h = h.clone();
                async move { crate::hooks::run(&h, &ev).await }
            },
        )));
    }
    Ok(tasks)
}

fn endpoint(e: &Endpoint, guard: &ssrf::Guard) -> Result<Ep, String> {
    let at = |m: String| format!("webhooks.endpoints {:?}: {m}", e.name);
    let url = reqwest::Url::parse(&e.url).map_err(|x| at(x.to_string()))?;
    guard
        .check_literal(url.host_str().unwrap_or_default())
        .map_err(at)?;
    let keys = e
        .secrets
        .iter()
        .map(|s| sign::key(s))
        .collect::<Result<_, _>>()
        .map_err(at)?;
    Ok(Ep { url, keys })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn helpers() {
        assert!(check_url("https://a.example/x", true).is_ok());
        assert!(check_url("http://a.example/x", true).is_err());
        assert!(check_url("ftp://a.example", false).is_err() && check_url("nope", false).is_err());
        for _ in 0..100 {
            let d = jitter(Duration::from_secs(10));
            assert!(
                d >= Duration::from_secs(8) && d <= Duration::from_secs(12),
                "{d:?}"
            );
        }
        let mut h = reqwest::header::HeaderMap::new();
        h.insert("retry-after", "7".parse().unwrap());
        assert_eq!(retry_after(&h), Some(Duration::from_secs(7)));
        h.insert(
            "retry-after",
            "Wed, 21 Oct 2015 07:28:00 GMT".parse().unwrap(),
        );
        assert_eq!(retry_after(&h), Some(Duration::ZERO), "past dates: now");
    }
}
