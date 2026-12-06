//! Pub/sub on the plain watch: `SUBSCRIBE loop:due:<key>`,
//! `PSUBSCRIBE loop:due:<prefix>*`. Each subscription is a watch with the
//! `[events] subscriber_queue` bound; a client that falls behind it is
//! disconnected (Redis's output buffer limit).

use std::collections::HashMap;
use std::sync::Arc;

use loop_core::{Cursor, Delivery, Event, Filter, Overflow};
use tokio::sync::mpsc;
use tokio::task::AbortHandle;

use crate::http::St;
use crate::http::auth::{Need, Principal};
use crate::http::problem::ApiError;
use crate::http::routes::need_filter;

pub const PREFIX: &str = "loop:due:";

pub struct Msg {
    /// The pattern, for `pmessage`.
    pub pattern: Option<String>,
    pub ev: Option<Arc<Event>>,
}

pub struct Subs {
    tx: mpsc::Sender<Msg>,
    pub rx: mpsc::Receiver<Msg>,
    /// (pattern?, name) → the forwarding task.
    active: HashMap<(bool, String), AbortHandle>,
}

impl Default for Subs {
    fn default() -> Self {
        let (tx, rx) = mpsc::channel(64);
        Self {
            tx,
            rx,
            active: HashMap::new(),
        }
    }
}

impl Drop for Subs {
    fn drop(&mut self) {
        self.clear();
    }
}

impl Subs {
    pub fn active(&self) -> bool {
        !self.active.is_empty()
    }

    pub fn count(&self) -> usize {
        self.active.len()
    }

    pub fn names(&self, pattern: bool) -> Vec<String> {
        let mut v: Vec<String> = self
            .active
            .keys()
            .filter(|k| k.0 == pattern)
            .map(|k| k.1.clone())
            .collect();
        v.sort();
        v
    }

    pub fn clear(&mut self) {
        self.active.drain().for_each(|(_, h)| h.abort());
    }

    pub fn unsubscribe(&mut self, pattern: bool, name: &str) {
        if let Some(h) = self.active.remove(&(pattern, name.to_owned())) {
            h.abort();
        }
    }

    /// # Errors
    /// Not a `loop:due:` channel, a pattern other than a trailing `*`, or no read scope.
    pub fn subscribe(
        &mut self,
        st: &St,
        p: &Principal,
        pattern: bool,
        name: &str,
    ) -> Result<(), ApiError> {
        let rest = name
            .strip_prefix(PREFIX)
            .ok_or_else(|| ApiError::bad(format!("only {PREFIX}<key> channels exist")))?;
        let filter = if pattern {
            let pre = rest
                .strip_suffix('*')
                .filter(|p| !p.contains(['*', '?', '[', '\\']));
            Filter::Prefix(
                pre.ok_or_else(|| {
                    ApiError::bad("patterns: only a trailing * (loop:due:<prefix>*)")
                })?
                .into(),
            )
        } else {
            Filter::Key(rest.into())
        };
        need_filter(p, Need::Read, &filter)?;
        if self.active.contains_key(&(pattern, name.to_owned())) {
            return Ok(());
        }
        let mut sub = st
            .db
            .watch(filter, st.queue, Overflow::Disconnect, &Cursor::default());
        let (tx, pat) = (self.tx.clone(), pattern.then(|| name.to_owned()));
        let h = tokio::spawn(async move {
            while let Some(d) = sub.recv().await {
                let ev = match d {
                    Delivery::Event(e) => Some(e),
                    Delivery::Lagged(_) => None,
                    Delivery::Reset { .. } => continue,
                };
                let lagged = ev.is_none();
                if tx
                    .send(Msg {
                        pattern: pat.clone(),
                        ev,
                    })
                    .await
                    .is_err()
                    || lagged
                {
                    return;
                }
            }
        });
        self.active
            .insert((pattern, name.to_owned()), h.abort_handle());
        Ok(())
    }
}
