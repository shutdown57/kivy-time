//! `kivy-time serve`: open the database, bind the frontends, run until a signal.

use std::sync::Arc;
use std::time::Duration;

use kivy_time_core::RecoveryMode;
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::watch;

use crate::config::{Config, Env};
use crate::{db, logging, unix};

#[derive(Debug, thiserror::Error)]
pub enum ServeError {
    #[error("logging: {0}")]
    Log(#[from] logging::LogError),
    #[error(transparent)]
    Open(#[from] kivy_time_core::OpenError),
    #[error("binding {path}: {err}")]
    Bind { path: String, err: std::io::Error },
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error("{0}")]
    Tls(String),
    #[error("{0}")]
    Delivery(String),
}

/// Sends a `sd_notify` message when started by systemd (`$NOTIFY_SOCKET`).
fn notify(env: &Env, msg: &str) {
    let Some(path) = env.get("NOTIFY_SOCKET").filter(|p| !p.is_empty()) else {
        return;
    };
    let Ok(sock) = std::os::unix::net::UnixDatagram::unbound() else {
        return;
    };
    let r = if let Some(name) = path.strip_prefix('@') {
        use std::os::linux::net::SocketAddrExt;
        std::os::unix::net::SocketAddr::from_abstract_name(name.as_bytes())
            .and_then(|a| sock.send_to_addr(msg.as_bytes(), &a))
    } else {
        sock.send_to(msg.as_bytes(), path)
    };
    if let Err(e) = r {
        tracing::warn!("sd_notify {msg:?}: {e}");
    }
}

/// Runs the server until SIGTERM / SIGINT. SIGHUP calls `reload` and applies
/// what can change live (the log filter, tokens, HTTPS certificates).
///
/// # Errors
/// Logging, recovery or binding failed.
pub fn serve(
    cfg: &Config,
    env: &Env,
    recovery: RecoveryMode,
    reload: impl Fn() -> Result<Config, String> + Send + 'static,
) -> Result<(), ServeError> {
    let log = logging::init(&cfg.log, cfg.data_dir(), env)?;
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .thread_name("kt-io")
        .build()?;
    rt.block_on(async {
        let c = cfg.clone();
        let (db, reports) = tokio::task::spawn_blocking(move || db::open(&c, recovery))
            .await
            .expect("open task")?;
        for (i, r) in reports.iter().enumerate() {
            tracing::debug!(shard = i, snapshot = ?r.snapshot_rev, records = r.replayed, "recovered");
        }
        let replayed: u64 = reports.iter().map(|r| r.replayed).sum();
        tracing::info!(shards = reports.len(), replayed, "recovered");
        let db = Arc::new(db);
        db::enforce_memory_budget(&db, cfg.limits.memory_budget_bytes);
        db::sweep_periodically(&db, cfg.storage.retention_sweep_secs);
        let path = unix::socket_path(cfg, env);
        let listener = unix::bind(&path, &cfg.unix).map_err(|err| ServeError::Bind { path: path.display().to_string(), err })?;
        let tcp = if cfg.http.listen.is_empty() {
            None
        } else {
            let l = tokio::net::TcpListener::bind(&cfg.http.listen)
                .await
                .map_err(|err| ServeError::Bind { path: cfg.http.listen.clone(), err })?;
            Some(l)
        };
        let resp_l = if cfg.resp.listen.is_empty() {
            None
        } else {
            let l = tokio::net::TcpListener::bind(&cfg.resp.listen)
                .await
                .map_err(|err| ServeError::Bind { path: cfg.resp.listen.clone(), err })?;
            Some(l)
        };
        let metrics = if cfg.metrics.enabled {
            crate::metrics::install().map_err(|e| tracing::warn!("metrics: {e}")).ok()
        } else {
            None
        };
        tracing::info!(socket = %path.display(), http = %cfg.http.listen, resp = %cfg.resp.listen, shards = db.shards(), "kivy-time is ready");
        notify(env, "READY=1");

        let (stop_tx, stop_rx) = watch::channel(false);
        let grace = Duration::from_millis(cfg.server.shutdown_timeout_ms);
        let ctx = Arc::new(unix::Ctx::new(db.clone(), cfg));
        let unix_task = tokio::spawn(unix::run(listener, ctx, stop_rx.clone()));
        let app = crate::http::App::new(db.clone(), cfg, stop_rx.clone(), metrics).map_err(ServeError::Tls)?;
        let deliveries = crate::webhooks::start(&db, cfg, &stop_rx).await.map_err(ServeError::Delivery)?;
        crate::http::tls::files(cfg.resp.tls_cert.as_deref(), cfg.resp.tls_key.as_deref()).map_err(ServeError::Tls)?;
        let resp_task = resp_l.map(|l| {
            let (app, stop) = (app.clone(), stop_rx.clone());
            tokio::spawn(async move {
                if let Err(e) = crate::resp::run(l, app, stop, grace).await {
                    tracing::error!("resp: {e}");
                }
            })
        });
        let http_task = tcp.map(|l| tokio::spawn(crate::http::run(l, app.clone(), stop_rx, grace)));
        let watchdog = env
            .get("WATCHDOG_USEC")
            .and_then(|v| v.parse::<u64>().ok())
            .map(|us| Duration::from_micros(us / 2));
        let mut term = signal(SignalKind::terminate())?;
        let mut int = signal(SignalKind::interrupt())?;
        let mut hup = signal(SignalKind::hangup())?;
        let mut tick = tokio::time::interval(watchdog.unwrap_or(Duration::from_secs(3600)));
        loop {
            tokio::select! {
                _ = term.recv() => break,
                _ = int.recv() => break,
                _ = hup.recv() => match reload() {
                    Ok(new) => {
                        app.reload(&new);
                        match log.set_filter(&new.log.level) {
                            Ok(()) => tracing::info!(level = %new.log.level, tokens = new.auth.tokens.len(), "configuration reloaded (log filter, tokens); other settings need a restart"),
                            Err(e) => tracing::warn!("reload: {e}"),
                        }
                    }
                    Err(e) => tracing::warn!("reload: {e}"),
                },
                _ = tick.tick(), if watchdog.is_some() => notify(env, "WATCHDOG=1"),
            }
        }
        tracing::info!("shutting down");
        notify(env, "STOPPING=1");
        let _ = stop_tx.send(true);
        let drained = async {
            let _ = unix_task.await;
            if let Some(h) = http_task {
                let _ = h.await;
            }
            if let Some(h) = resp_task {
                let _ = h.await;
            }
            for d in deliveries {
                let _ = d.await;
            }
        };
        if tokio::time::timeout(grace + Duration::from_secs(1), drained).await.is_err() {
            tracing::warn!("connections did not drain within {grace:?}; closing");
        }
        let _ = std::fs::remove_file(&path);
        // Writers flush and join when the last handle goes.
        tokio::task::spawn_blocking(move || drop(db)).await.expect("close task");
        Ok(())
    })
}
