//! Rust client for `loop` over the Unix socket. Requests are pipelined: any
//! number can be in flight on one connection.

use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

pub use loop_proto::{Code, Durability, Response, WireError};
use loop_proto::{Frame, Hello, Request, VERSION, Welcome, check_len};
use tokio::io::{AsyncReadExt, AsyncWriteExt, BufReader, BufWriter};
use tokio::net::UnixStream;
use tokio::sync::{mpsc, oneshot};

use loop_core::engine::RangeCursor;
use loop_core::time::{Nanos, TimeRange};
use loop_core::{
    Cursor, DlqAction, Entry, Event, EventId, Filter, Key, KeyEntry, Op, OpResult, Stats,
    SubConfig, SubInfo,
};

#[derive(Debug, thiserror::Error)]
pub enum ClientError {
    #[error(transparent)]
    Server(#[from] WireError),
    #[error("connection")]
    Io(#[from] std::io::Error),
    #[error("the connection closed")]
    Closed,
    #[error("unexpected response: {0}")]
    Unexpected(String),
}

impl ClientError {
    /// The error table code (`Unavailable` for connection problems).
    #[must_use]
    pub fn code(&self) -> Code {
        match self {
            ClientError::Server(e) => e.code,
            ClientError::Io(_) | ClientError::Closed => Code::Unavailable,
            ClientError::Unexpected(_) => Code::Internal,
        }
    }
}

type Result<T> = std::result::Result<T, ClientError>;

enum Waiter {
    One(oneshot::Sender<Response>),
    Stream(mpsc::UnboundedSender<Response>),
}

#[derive(Default)]
struct Pending(Mutex<HashMap<u32, Waiter>>);

#[derive(Clone)]
pub struct Client {
    out: mpsc::UnboundedSender<Vec<u8>>,
    pending: Arc<Pending>,
    next: Arc<AtomicU32>,
    welcome: Arc<Welcome>,
}

impl std::fmt::Debug for Client {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Client")
            .field("welcome", &self.welcome)
            .finish_non_exhaustive()
    }
}

async fn read_frame<R: AsyncReadExt + Unpin>(r: &mut R, max: u32) -> Result<Frame> {
    let mut len = [0u8; 4];
    r.read_exact(&mut len).await?;
    let n = check_len(u32::from_le_bytes(len), max)?;
    let mut rest = vec![0; n];
    r.read_exact(&mut rest).await?;
    Ok(Frame::parse(&rest)?)
}

impl Client {
    /// Connects and does the handshake.
    ///
    /// # Errors
    /// Connecting failed or the server refused (version, peer check).
    pub async fn connect(path: &Path, token: Option<String>) -> Result<Self> {
        let s = UnixStream::connect(path).await?;
        let (rd, wr) = s.into_split();
        let (mut rd, mut wr) = (BufReader::new(rd), BufWriter::new(wr));
        let hello = Request::Hello(Hello {
            min_ver: VERSION,
            max_ver: VERSION,
            features: 0,
            token,
        });
        wr.write_all(&hello.encode(0)).await?;
        wr.flush().await?;
        let welcome =
            match Response::decode(&read_frame(&mut rd, loop_proto::DEFAULT_MAX_FRAME).await?)? {
                Response::Welcome(w) => w,
                Response::Error(e) => return Err(e.into()),
                r => return Err(ClientError::Unexpected(format!("{r:?}"))),
            };
        let max = welcome.max_frame;
        let pending = Arc::new(Pending::default());
        let (out, mut rx) = mpsc::unbounded_channel::<Vec<u8>>();
        tokio::spawn(async move {
            while let Some(b) = rx.recv().await {
                if wr.write_all(&b).await.is_err() {
                    return;
                }
                while let Ok(b) = rx.try_recv() {
                    if wr.write_all(&b).await.is_err() {
                        return;
                    }
                }
                if wr.flush().await.is_err() {
                    return;
                }
            }
        });
        let p = pending.clone();
        tokio::spawn(async move {
            while let Ok(f) = read_frame(&mut rd, max).await {
                let Ok(r) = Response::decode(&f) else {
                    continue;
                };
                let mut g = p.0.lock().expect("pending");
                match g.get(&f.req_id) {
                    Some(Waiter::Stream(tx)) => {
                        let last = r.is_final();
                        let _ = tx.send(r);
                        if last {
                            g.remove(&f.req_id);
                        }
                    }
                    Some(Waiter::One(_)) => {
                        if let Some(Waiter::One(tx)) = g.remove(&f.req_id) {
                            let _ = tx.send(r);
                        }
                    }
                    None => {}
                }
            }
            p.0.lock().expect("pending").clear(); // wakes everyone with Closed
        });
        Ok(Self {
            out,
            pending,
            next: Arc::new(AtomicU32::new(1)),
            welcome: Arc::new(welcome),
        })
    }

    #[must_use]
    pub fn welcome(&self) -> &Welcome {
        &self.welcome
    }

    /// A free req_id (wraps around; skips ids in flight and 0).
    fn register(&self, w: Waiter) -> u32 {
        let mut g = self.pending.0.lock().expect("pending");
        loop {
            let id = self.next.fetch_add(1, Ordering::Relaxed);
            if id != 0 && !g.contains_key(&id) {
                g.insert(id, w);
                return id;
            }
        }
    }

    /// Sends one request and waits for its response (errors become `Err`).
    ///
    /// # Errors
    /// A server error, or the connection closed.
    pub async fn call(&self, req: &Request) -> Result<Response> {
        let (tx, rx) = oneshot::channel();
        let id = self.register(Waiter::One(tx));
        self.out
            .send(req.encode(id))
            .map_err(|_| ClientError::Closed)?;
        match rx.await.map_err(|_| ClientError::Closed)? {
            Response::Error(e) => Err(e.into()),
            r => Ok(r),
        }
    }

    /// Writes ops; one result per op.
    ///
    /// # Errors
    /// A request-level error (each op's own error is in its result).
    pub async fn write(
        &self,
        ops: Vec<Op>,
        durability: Durability,
    ) -> Result<Vec<std::result::Result<OpResult, WireError>>> {
        match self.call(&Request::Write { durability, ops }).await? {
            Response::Results(r) => Ok(r),
            r => Err(unexpected(&r)),
        }
    }

    /// One op; its error becomes `Err`.
    ///
    /// # Errors
    /// The op failed.
    pub async fn write_one(&self, op: Op, durability: Durability) -> Result<OpResult> {
        let mut r = self.write(vec![op], durability).await?;
        Ok(r.pop()
            .ok_or_else(|| ClientError::Unexpected("no result".into()))??)
    }

    /// # Errors
    /// See `call`.
    pub async fn get(&self, key: &str) -> Result<Option<KeyEntry>> {
        match self
            .call(&Request::Get {
                key: Key::from(key),
            })
            .await?
        {
            Response::Key(k) => Ok(k.map(|(_, ke)| ke)),
            r => Err(unexpected(&r)),
        }
    }

    /// # Errors
    /// See `call`.
    pub async fn history(
        &self,
        key: &str,
        range: Option<TimeRange>,
        after: Option<(Nanos, u32)>,
        limit: u32,
        reverse: bool,
    ) -> Result<(Vec<Entry>, Option<(Nanos, u32)>)> {
        let req = Request::History {
            key: Key::from(key),
            range,
            after,
            limit,
            reverse,
        };
        match self.call(&req).await? {
            Response::Entries { items, next } => Ok((items, next)),
            r => Err(unexpected(&r)),
        }
    }

    /// # Errors
    /// See `call`.
    pub async fn range(
        &self,
        range: TimeRange,
        after: Option<RangeCursor>,
        limit: u32,
    ) -> Result<(Vec<(Key, Entry)>, Option<RangeCursor>)> {
        match self
            .call(&Request::Range {
                range,
                after,
                limit,
            })
            .await?
        {
            Response::KeyedEntries { items, next } => Ok((items, next)),
            r => Err(unexpected(&r)),
        }
    }

    /// # Errors
    /// See `call`.
    pub async fn next_due(&self, n: u32) -> Result<Vec<(Key, Entry)>> {
        match self.call(&Request::Next { n }).await? {
            Response::KeyedEntries { items, .. } => Ok(items),
            r => Err(unexpected(&r)),
        }
    }

    /// # Errors
    /// See `call`.
    pub async fn keys(
        &self,
        prefix: &str,
        after: Option<String>,
        limit: u32,
    ) -> Result<(Vec<Key>, Option<Key>)> {
        match self
            .call(&Request::Keys {
                prefix: prefix.into(),
                after,
                limit,
            })
            .await?
        {
            Response::Keys { items, next } => Ok((items, next)),
            r => Err(unexpected(&r)),
        }
    }

    /// # Errors
    /// See `call`.
    pub async fn stats(&self) -> Result<Stats> {
        match self.call(&Request::Stats).await? {
            Response::Stats(s) => Ok(s),
            r => Err(unexpected(&r)),
        }
    }

    /// The server's version.
    ///
    /// # Errors
    /// See `call`.
    pub async fn health(&self) -> Result<String> {
        match self.call(&Request::Health).await? {
            Response::Ok { server_version } => Ok(server_version),
            r => Err(unexpected(&r)),
        }
    }

    /// A due-event stream; `window` events may be in flight before the
    /// client grants more (it does as events are taken).
    ///
    /// # Errors
    /// The connection closed.
    pub fn watch(&self, filter: Filter, from: Option<Cursor>, window: u32) -> Result<Watch> {
        let (tx, rx) = mpsc::unbounded_channel();
        let id = self.register(Waiter::Stream(tx));
        let window = window.max(1);
        self.out
            .send(
                Request::Watch {
                    filter,
                    from,
                    credit: window,
                }
                .encode(id),
            )
            .map_err(|_| ClientError::Closed)?;
        Ok(Watch {
            client: self.clone(),
            id,
            rx,
            window,
            used: 0,
            done: false,
        })
    }

    /// # Errors
    /// See `call`.
    pub async fn sub_create(&self, name: &str, cfg: SubConfig) -> Result<()> {
        self.call(&Request::SubCreate {
            name: name.into(),
            cfg,
        })
        .await
        .map(drop)
    }

    /// # Errors
    /// See `call`.
    pub async fn sub_delete(&self, name: &str) -> Result<()> {
        self.call(&Request::SubDelete { name: name.into() })
            .await
            .map(drop)
    }

    /// # Errors
    /// See `call`.
    pub async fn subs(&self) -> Result<Vec<(String, SubConfig)>> {
        match self.call(&Request::SubList).await? {
            Response::Subs(v) => Ok(v),
            r => Err(unexpected(&r)),
        }
    }

    /// # Errors
    /// See `call`.
    pub async fn sub_info(&self, name: &str) -> Result<SubInfo> {
        match self.call(&Request::SubInfo { name: name.into() }).await? {
            Response::SubInfo(i) => Ok(i),
            r => Err(unexpected(&r)),
        }
    }

    /// # Errors
    /// See `call`.
    pub async fn fetch(&self, name: &str, consumer: &str, max: u32) -> Result<Vec<Arc<Event>>> {
        events(
            self.call(&Request::Fetch {
                name: name.into(),
                consumer: consumer.into(),
                max,
            })
            .await?,
        )
    }

    /// # Errors
    /// See `call`.
    pub async fn ack(&self, name: &str, id: EventId) -> Result<bool> {
        boolean(
            self.call(&Request::Ack {
                name: name.into(),
                id,
            })
            .await?,
        )
    }

    /// # Errors
    /// See `call`.
    pub async fn nack(&self, name: &str, id: EventId, delay: Option<Duration>) -> Result<bool> {
        boolean(
            self.call(&Request::Nack {
                name: name.into(),
                id,
                delay,
            })
            .await?,
        )
    }

    /// # Errors
    /// See `call`.
    pub async fn claim(
        &self,
        name: &str,
        consumer: &str,
        min_idle: Duration,
        max: u32,
    ) -> Result<Vec<Arc<Event>>> {
        events(
            self.call(&Request::Claim {
                name: name.into(),
                consumer: consumer.into(),
                min_idle,
                max,
            })
            .await?,
        )
    }

    /// # Errors
    /// See `call`.
    pub async fn dlq(&self, name: &str) -> Result<Vec<Arc<Event>>> {
        events(self.call(&Request::Dlq { name: name.into() }).await?)
    }

    /// Waits until every write so far is durable.
    ///
    /// # Errors
    /// See `call`.
    pub async fn flush(&self) -> Result<()> {
        self.call(&Request::Flush).await.map(drop)
    }

    /// Snapshots every shard now; one rev per shard.
    ///
    /// # Errors
    /// See `call`.
    pub async fn snapshot(&self) -> Result<Vec<u64>> {
        match self.call(&Request::Snapshot).await? {
            Response::Revs(v) => Ok(v),
            r => Err(unexpected(&r)),
        }
    }

    /// Backs up a consistent cut into `dir` (an absolute path on the
    /// server that must not exist); one rev per shard.
    ///
    /// # Errors
    /// See `call`.
    pub async fn backup(&self, dir: &str) -> Result<Vec<u64>> {
        match self.call(&Request::Backup { dir: dir.into() }).await? {
            Response::Revs(v) => Ok(v),
            r => Err(unexpected(&r)),
        }
    }

    /// # Errors
    /// See `call`.
    pub async fn dlq_apply(&self, name: &str, ids: Vec<EventId>, action: DlqAction) -> Result<u64> {
        match self
            .call(&Request::DlqApply {
                name: name.into(),
                ids,
                action,
            })
            .await?
        {
            Response::Count(n) => Ok(n),
            r => Err(unexpected(&r)),
        }
    }
}

fn unexpected(r: &Response) -> ClientError {
    ClientError::Unexpected(format!("{r:?}"))
}

fn events(r: Response) -> Result<Vec<Arc<Event>>> {
    match r {
        Response::Events(v) => Ok(v),
        r => Err(unexpected(&r)),
    }
}

fn boolean(r: Response) -> Result<bool> {
    match r {
        Response::Bool(b) => Ok(b),
        r => Err(unexpected(&r)),
    }
}

/// A watch stream. Dropping it cancels the stream on the server.
pub struct Watch {
    client: Client,
    id: u32,
    rx: mpsc::UnboundedReceiver<Response>,
    window: u32,
    used: u32,
    done: bool,
}

impl std::fmt::Debug for Watch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Watch")
            .field("id", &self.id)
            .finish_non_exhaustive()
    }
}

impl Watch {
    /// The next `Event`, `Lagged` or `Reset`; `None` at the end.
    ///
    /// # Errors
    /// The server ended the stream with an error.
    pub async fn next(&mut self) -> Result<Option<Response>> {
        if self.done {
            return Ok(None);
        }
        let Some(r) = self.rx.recv().await else {
            self.done = true;
            return Err(ClientError::Closed);
        };
        match r {
            Response::End => {
                self.done = true;
                Ok(None)
            }
            Response::Error(e) => {
                self.done = true;
                Err(e.into())
            }
            r => {
                self.used += 1;
                // Top the window back up once half of it is used.
                if self.used >= self.window.div_ceil(2) {
                    let n = std::mem::take(&mut self.used);
                    let _ = self.client.out.send(Request::Credit { n }.encode(self.id));
                }
                Ok(Some(r))
            }
        }
    }

    /// Asks the server to stop; `next` then returns `None`.
    pub fn cancel(&self) {
        let _ = self.client.out.send(Request::Cancel.encode(self.id));
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        if !self.done {
            self.cancel();
        }
    }
}
