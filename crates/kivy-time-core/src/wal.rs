//! Write-ahead log: segment files, frames, the flusher thread and the
//! durable-rev handshake.
//!
//! Segment file: 32-byte header, then frames, then zeros (segments are
//! zero-filled ahead of time so writes overwrite instead of growing the file).
//!
//! Frame: `[u32 len][u32 crc][u8 ver][u8 op][u32 seg_seq][u64 rev][u64 ts][payload]`.
//! `len` counts the bytes after `crc`. `crc` is CRC32C over the segment salt,
//! `len` and those bytes, so frames left from an earlier use of a file, or from
//! another segment, never validate.

use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{FileExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::codec::{self, Dec, DecodeError};
use crate::entry::Op;
use crate::error::Error;
use crate::fsutil;
use crate::time::Nanos;

pub(crate) const MAGIC: &[u8; 4] = b"KIVY";
/// Files written before the project was renamed: still read.
const OLD_MAGIC: &[u8; 4] = b"LOOP";
pub(crate) const FORMAT_VERSION: u8 = 1;
pub(crate) const KIND_WAL: u8 = 1;
pub(crate) const KIND_SNAP: u8 = 2;
pub(crate) const HEADER_LEN: usize = 32;
const FRAME_VER: u8 = 1;
/// Bytes after `len`+`crc` before the payload: ver, op, seg_seq, rev, ts.
const FRAME_FIXED: usize = 1 + 1 + 4 + 8 + 8;

/// The common 32-byte file header (WAL segments and snapshots).
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) struct FileHeader {
    pub kind: u8,
    pub shard: u16,
    /// Segment seq for WAL files, rev for snapshots.
    pub seq: u64,
    pub salt: u64,
}

impl FileHeader {
    pub(crate) fn encode(&self) -> [u8; HEADER_LEN] {
        let mut b = Vec::with_capacity(HEADER_LEN);
        b.extend_from_slice(MAGIC);
        b.push(self.kind);
        b.push(FORMAT_VERSION);
        codec::put_u16(&mut b, self.shard);
        codec::put_u64(&mut b, self.seq);
        codec::put_u64(&mut b, self.salt);
        codec::put_u32(&mut b, 0);
        let crc = crc32c::crc32c(&b);
        codec::put_u32(&mut b, crc);
        b.try_into().expect("32 bytes")
    }

    pub(crate) fn decode(b: &[u8]) -> Result<Self, String> {
        if b.len() < HEADER_LEN {
            return Err("file shorter than its header".into());
        }
        let h = &b[..HEADER_LEN];
        if &h[..4] != MAGIC && &h[..4] != OLD_MAGIC {
            return Err("bad magic".into());
        }
        let crc = u32::from_le_bytes(h[28..32].try_into().expect("4 bytes"));
        if crc32c::crc32c(&h[..28]) != crc {
            return Err("header checksum mismatch".into());
        }
        if h[5] != FORMAT_VERSION {
            return Err(format!(
                "format version {} (this build reads {FORMAT_VERSION})",
                h[5]
            ));
        }
        let shard = u16::from_le_bytes(h[6..8].try_into().expect("2 bytes"));
        let mut d = Dec::new(&h[8..28]);
        let seq = d.u64().map_err(|e| e.to_string())?;
        let salt = d.u64().map_err(|e| e.to_string())?;
        Ok(Self {
            kind: h[4],
            shard,
            seq,
            salt,
        })
    }
}

/// Builds the frames of one batch for one segment.
#[derive(Debug, Default)]
pub struct FrameEncoder {
    pub(crate) buf: Vec<u8>,
    seg_seq: u32,
    salt: u64,
    /// `(rev, ts)` of the first and last committed frame.
    pub(crate) first_rev: Option<u64>,
    pub(crate) last_rev: u64,
}

impl FrameEncoder {
    pub(crate) fn reset(&mut self, seg_seq: u64, salt: u64) {
        self.buf.clear();
        // seg_seq in the frame is the low 32 bits; the salt makes it unique.
        self.seg_seq = seq32(seg_seq);
        self.salt = salt;
        self.first_rev = None;
        self.last_rev = 0;
    }

    /// Encodes `op` as a frame for `rev`; returns a mark for `commit`/`rollback`.
    pub(crate) fn begin(&mut self, op: &Op, rev: u64, ts: Nanos) -> usize {
        let start = self.buf.len();
        self.buf.extend_from_slice(&[0; 8]); // len + crc, filled by commit
        codec::put_u8(&mut self.buf, FRAME_VER);
        codec::put_u8(&mut self.buf, codec::op_tag(op));
        codec::put_u32(&mut self.buf, self.seg_seq);
        codec::put_u64(&mut self.buf, rev);
        codec::put_i64(&mut self.buf, ts.0);
        codec::put_op_body(&mut self.buf, op);
        start
    }

    pub(crate) fn commit(&mut self, mark: usize, rev: u64) {
        let len = u32::try_from(self.buf.len() - mark - 8).expect("frame under 4 GiB");
        self.buf[mark..mark + 4].copy_from_slice(&len.to_le_bytes());
        let crc = frame_crc(self.salt, &self.buf[mark..mark + 4], &self.buf[mark + 8..]);
        self.buf[mark + 4..mark + 8].copy_from_slice(&crc.to_le_bytes());
        self.first_rev.get_or_insert(rev);
        self.last_rev = rev;
    }

    pub(crate) fn rollback(&mut self, mark: usize) {
        self.buf.truncate(mark);
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.buf.is_empty()
    }
}

/// A segment seq as stored in frames: the low 32 bits (the salt tells
/// segments apart; this catches frames copied between nearby segments).
#[allow(clippy::cast_possible_truncation)]
fn seq32(seq: u64) -> u32 {
    seq as u32
}

fn frame_crc(salt: u64, len: &[u8], rest: &[u8]) -> u32 {
    let c = crc32c::crc32c(&salt.to_le_bytes());
    let c = crc32c::crc32c_append(c, len);
    crc32c::crc32c_append(c, rest)
}

/// One decoded frame.
#[derive(Debug)]
pub(crate) struct Frame {
    pub rev: u64,
    pub ts: Nanos,
    pub op: Op,
    /// Offset just past this frame.
    pub end: usize,
}

/// Why a frame at some offset is not valid.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Bad {
    /// An all-zero header: the end of written data (if the rest is zeros too).
    Zeros,
    Invalid(&'static str),
    Undecodable(DecodeError),
}

/// Parses the frame at `at` in segment bytes `b`.
pub(crate) fn read_frame(b: &[u8], at: usize, seq: u64, salt: u64) -> Result<Frame, Bad> {
    let rest = &b[at..];
    if rest.len() < 8 {
        return if rest.iter().all(|&x| x == 0) {
            Err(Bad::Zeros)
        } else {
            Err(Bad::Invalid("short header"))
        };
    }
    let len = u32::from_le_bytes(rest[..4].try_into().expect("4")) as usize;
    let crc = u32::from_le_bytes(rest[4..8].try_into().expect("4"));
    if len == 0 && crc == 0 {
        return Err(Bad::Zeros);
    }
    if len < FRAME_FIXED || len > rest.len() - 8 {
        return Err(Bad::Invalid("bad length"));
    }
    let body = &rest[8..8 + len];
    // Cheap checks first: recovery calls this at every offset of a damaged area.
    if body[0] != FRAME_VER {
        return Err(Bad::Invalid("unknown frame version"));
    }
    let tag = body[1];
    if u32::from_le_bytes(body[2..6].try_into().expect("4")) != seq32(seq) {
        return Err(Bad::Invalid("frame from another segment"));
    }
    if frame_crc(salt, &rest[..4], body) != crc {
        return Err(Bad::Invalid("checksum mismatch"));
    }
    let rev = u64::from_le_bytes(body[6..14].try_into().expect("8"));
    let ts = Nanos(i64::from_le_bytes(body[14..22].try_into().expect("8")));
    let mut d = Dec::new(&body[FRAME_FIXED..]);
    let op = d.op_body(tag).map_err(Bad::Undecodable)?;
    if !d.is_empty() {
        return Err(Bad::Invalid("trailing bytes in frame"));
    }
    Ok(Frame {
        rev,
        ts,
        op,
        end: at + 8 + len,
    })
}

pub(crate) fn segment_path(dir: &Path, seq: u64) -> PathBuf {
    dir.join(format!("{seq:020}.log"))
}

/// Creates a zero-filled segment with its header, fsyncs it and its directory.
pub(crate) fn create_segment(
    dir: &Path,
    shard: u16,
    seq: u64,
    size: u64,
) -> io::Result<(File, u64)> {
    let salt = fsutil::random_u64();
    let path = segment_path(dir, seq);
    // A leftover from an interrupted preparation: segment `seq` is always
    // past the last written one, so it holds no frames.
    match std::fs::remove_file(&path) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
        _ => {}
    }
    let mut f = OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)?;
    f.write_all(
        &FileHeader {
            kind: KIND_WAL,
            shard,
            seq,
            salt,
        }
        .encode(),
    )?;
    let zeros = vec![0u8; 1 << 20];
    let mut left = size.saturating_sub(HEADER_LEN as u64);
    while left > 0 {
        let n = usize::try_from(left).unwrap_or(usize::MAX).min(zeros.len());
        f.write_all(&zeros[..n])?;
        left -= n as u64;
    }
    f.sync_all()?;
    fsutil::fsync_dir(dir)?;
    Ok((f, salt))
}

// ---------- durability state shared by writer, flusher and waiters ----------

/// What the flusher syncs: the current WAL segment, or another engine's log.
#[derive(Clone)]
enum Syncer {
    File(Arc<File>),
    Fn(Arc<dyn Fn() -> io::Result<()> + Send + Sync>),
}

impl Syncer {
    fn sync(&self) -> io::Result<()> {
        match self {
            Self::File(f) => sync_data(f),
            Self::Fn(f) => f(),
        }
    }
}

/// Called once a rev is durable, or with the error that stopped the shard.
pub type OnDurable = Box<dyn FnOnce(Result<(), Error>) + Send>;

struct Inner {
    /// In rev order (one writer registers them).
    waiters: std::collections::VecDeque<(u64, OnDurable)>,
    written_rev: u64,
    durable_rev: u64,
    written_bytes: u64,
    durable_bytes: u64,
    oldest_unsynced: Option<Instant>,
    file: Syncer,
    failed: Option<String>,
    shutdown: bool,
}

impl std::fmt::Debug for Inner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Inner")
            .field("written_rev", &self.written_rev)
            .field("durable_rev", &self.durable_rev)
            .field("waiters", &self.waiters.len())
            .field("failed", &self.failed)
            .finish_non_exhaustive()
    }
}

impl Inner {
    /// Waiters that can be completed now (call them after unlocking).
    fn ready(&mut self) -> Vec<(OnDurable, Result<(), Error>)> {
        let mut out = Vec::new();
        if let Some(why) = &self.failed {
            for (_, cb) in self.waiters.drain(..) {
                out.push((
                    cb,
                    Err(Error::Unavailable(format!("storage failed: {why}"))),
                ));
            }
        }
        while self
            .waiters
            .front()
            .is_some_and(|(r, _)| *r <= self.durable_rev)
        {
            let (_, cb) = self.waiters.pop_front().expect("checked");
            out.push((cb, Ok(())));
        }
        out
    }
}

fn fire(ready: Vec<(OnDurable, Result<(), Error>)>) {
    for (cb, r) in ready {
        cb(r);
    }
}

#[derive(Debug)]
struct Shared {
    m: Mutex<Inner>,
    /// Wakes the flusher.
    work: Condvar,
    /// Wakes `wait` callers and stalled writers.
    done: Condvar,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.m
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// Cloneable handle: the durable revision and waiting for it.
#[derive(Clone, Debug)]
pub struct Durability(Arc<Shared>);

impl Durability {
    /// Highest rev known to be on stable storage.
    #[must_use]
    pub fn durable_rev(&self) -> u64 {
        self.0.lock().durable_rev
    }

    /// The fsync error that stopped this shard, if any.
    #[must_use]
    pub fn failed(&self) -> Option<String> {
        self.0.lock().failed.clone()
    }

    /// Calls `cb` once `rev` is durable (right away if it already is), or
    /// with `Unavailable` if storage fails first. `cb` runs on the flusher
    /// thread: keep it short (send on a channel).
    pub fn on_durable(&self, rev: u64, cb: OnDurable) {
        let mut g = self.0.lock();
        g.waiters.push_back((rev, cb));
        let ready = g.ready();
        drop(g);
        fire(ready);
    }

    /// Blocks until `rev` is durable.
    ///
    /// # Errors
    /// `Unavailable` when an fsync failed before `rev` became durable.
    pub fn wait(&self, rev: u64) -> Result<(), Error> {
        let mut g = self.0.lock();
        while g.durable_rev < rev && g.failed.is_none() {
            g = self
                .0
                .done
                .wait(g)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
        }
        if g.durable_rev >= rev {
            Ok(())
        } else {
            Err(Error::Unavailable(format!(
                "storage failed: {}",
                g.failed.as_deref().unwrap_or("?")
            )))
        }
    }
}

/// Stall limits for `async` writes.
#[derive(Copy, Clone, Debug)]
pub struct FlushLimits {
    pub max_unflushed_bytes: u64,
    pub max_unflushed_age: Duration,
}

/// The writer's side of the WAL for one shard.
#[derive(Debug)]
pub(crate) struct Wal {
    dir: PathBuf,
    shard: u16,
    segment_bytes: u64,
    pub(crate) seq: u64,
    pub(crate) salt: u64,
    file: Arc<File>,
    pub(crate) offset: u64,
    next: Option<JoinHandle<io::Result<(File, u64)>>>,
    shared: Arc<Shared>,
    flusher: Option<JoinHandle<()>>,
    limits: FlushLimits,
    /// Rev of the first frame in each live segment, for retention.
    pub(crate) first_revs: Arc<Mutex<std::collections::BTreeMap<u64, u64>>>,
}

impl Wal {
    /// Continues writing segment `seq` at `offset`.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn resume(
        dir: PathBuf,
        shard: u16,
        segment_bytes: u64,
        seq: u64,
        salt: u64,
        file: File,
        offset: u64,
        rev: u64,
        limits: FlushLimits,
        first_revs: std::collections::BTreeMap<u64, u64>,
    ) -> Self {
        let file = Arc::new(file);
        let shared = Arc::new(Shared {
            m: Mutex::new(Inner {
                waiters: std::collections::VecDeque::new(),
                written_rev: rev,
                durable_rev: rev,
                written_bytes: 0,
                durable_bytes: 0,
                oldest_unsynced: None,
                file: Syncer::File(file.clone()),
                failed: None,
                shutdown: false,
            }),
            work: Condvar::new(),
            done: Condvar::new(),
        });
        let s = shared.clone();
        let flusher = std::thread::Builder::new()
            .name(format!("kt-flush-{shard}"))
            .spawn(move || flusher(&s))
            .expect("spawn flusher thread");
        let mut wal = Self {
            dir,
            shard,
            segment_bytes,
            seq,
            salt,
            file,
            offset,
            next: None,
            shared,
            flusher: Some(flusher),
            limits,
            first_revs: Arc::new(Mutex::new(first_revs)),
        };
        wal.prepare_next();
        wal
    }

    pub(crate) fn durability(&self) -> Durability {
        Durability(self.shared.clone())
    }

    pub(crate) fn failed(&self) -> Option<String> {
        self.shared.lock().failed.clone()
    }

    fn prepare_next(&mut self) {
        let (dir, shard, seq, size) = (
            self.dir.clone(),
            self.shard,
            self.seq + 1,
            self.segment_bytes,
        );
        self.next = Some(
            std::thread::Builder::new()
                .name(format!("kt-segprep-{shard}"))
                .spawn(move || create_segment(&dir, shard, seq, size))
                .expect("spawn segment thread"),
        );
    }

    fn fail(&self, why: String) {
        let mut g = self.shared.lock();
        g.failed.get_or_insert(why);
        let ready = g.ready();
        drop(g);
        self.shared.done.notify_all();
        fire(ready);
    }

    /// Switches to the next segment when the current one is full. The old
    /// segment is fsynced first, so a torn tail can only be in the last segment.
    pub(crate) fn rotate_if_full(&mut self) -> Result<(), Error> {
        if self.offset < self.segment_bytes {
            return Ok(());
        }
        if let Err(e) = sync_data(&self.file) {
            let why = format!("fdatasync of WAL segment {}: {e}", self.seq);
            self.fail(why.clone());
            return Err(Error::Unavailable(why));
        }
        let prepared = self
            .next
            .take()
            .map(|h| h.join().expect("segment thread panicked"));
        let (file, salt) = match prepared {
            Some(Ok(x)) => x,
            // The background attempt failed (or never ran): try once more here.
            Some(Err(_)) | None => {
                create_segment(&self.dir, self.shard, self.seq + 1, self.segment_bytes).map_err(
                    |e| Error::Unavailable(format!("creating WAL segment {}: {e}", self.seq + 1)),
                )?
            }
        };
        self.seq += 1;
        self.salt = salt;
        self.file = Arc::new(file);
        self.offset = HEADER_LEN as u64;
        let ready = {
            let mut g = self.shared.lock();
            g.durable_rev = g.written_rev;
            g.durable_bytes = g.written_bytes;
            g.oldest_unsynced = None;
            g.file = Syncer::File(self.file.clone());
            g.ready()
        };
        self.shared.done.notify_all();
        fire(ready);
        self.prepare_next();
        Ok(())
    }

    /// Blocks while too much is written but not yet synced.
    pub(crate) fn stall(&self) {
        static WARNED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let mut g = self.shared.lock();
        let mut since: Option<Instant> = None;
        while g.failed.is_none()
            && (g.written_bytes - g.durable_bytes > self.limits.max_unflushed_bytes
                || g.oldest_unsynced
                    .is_some_and(|t| t.elapsed() > self.limits.max_unflushed_age))
        {
            since.get_or_insert_with(Instant::now);
            g = self
                .shared
                .done
                .wait_timeout(g, Duration::from_millis(1))
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .0;
        }
        if let Some(t) = since
            && every_10s(&WARNED)
        {
            tracing::warn!(
                ms = t.elapsed().as_millis(),
                "writes stalled: durability.max_unflushed_bytes / max_unflushed_age_ms reached (the disk is behind)"
            );
        }
    }

    /// `write()`s the batch at the current offset. On error the file is cut
    /// back to the last good offset and nothing counts as written.
    pub(crate) fn write(&mut self, enc: &FrameEncoder) -> io::Result<()> {
        let r = write_at(&self.file, &enc.buf, self.offset);
        if let Err(e) = r {
            // Zero what may have reached the page cache; then the bytes are
            // just more zero-fill. Ignore errors here: the write already failed.
            let zeros = vec![0u8; enc.buf.len()];
            let _ = self.file.write_all_at(&zeros, self.offset);
            return Err(e);
        }
        self.offset += enc.buf.len() as u64;
        if let Some(first) = enc.first_rev {
            self.first_revs
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .entry(self.seq)
                .or_insert(first);
        }
        {
            let mut g = self.shared.lock();
            g.written_rev = enc.last_rev;
            g.written_bytes += enc.buf.len() as u64;
            g.oldest_unsynced.get_or_insert_with(Instant::now);
        }
        self.shared.work.notify_one();
        Ok(())
    }
}

impl Drop for Wal {
    fn drop(&mut self) {
        self.shared.lock().shutdown = true;
        self.shared.work.notify_all();
        if let Some(h) = self.flusher.take() {
            let _ = h.join();
        }
        if let Some(h) = self.next.take() {
            let _ = h.join();
        }
    }
}

/// Group commit for an engine with its own log: the writer reports revs as
/// written, a flusher thread calls `sync` and makes them durable.
pub(crate) struct ExternalSync {
    shared: Arc<Shared>,
    flusher: Option<JoinHandle<()>>,
}

impl std::fmt::Debug for ExternalSync {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ExternalSync").finish_non_exhaustive()
    }
}

impl ExternalSync {
    pub(crate) fn new(
        name: String,
        rev: u64,
        sync: impl Fn() -> io::Result<()> + Send + Sync + 'static,
    ) -> Self {
        let shared = Arc::new(Shared {
            m: Mutex::new(Inner {
                waiters: std::collections::VecDeque::new(),
                written_rev: rev,
                durable_rev: rev,
                written_bytes: 0,
                durable_bytes: 0,
                oldest_unsynced: None,
                file: Syncer::Fn(Arc::new(sync)),
                failed: None,
                shutdown: false,
            }),
            work: Condvar::new(),
            done: Condvar::new(),
        });
        let s = shared.clone();
        let flusher = std::thread::Builder::new()
            .name(name)
            .spawn(move || flusher(&s))
            .expect("spawn flusher thread");
        Self {
            shared,
            flusher: Some(flusher),
        }
    }

    pub(crate) fn durability(&self) -> Durability {
        Durability(self.shared.clone())
    }

    pub(crate) fn failed(&self) -> Option<String> {
        self.shared.lock().failed.clone()
    }

    /// `rev` is in the engine's log (not yet synced).
    pub(crate) fn written(&self, rev: u64) {
        self.shared.lock().written_rev = rev;
        self.shared.work.notify_one();
    }
}

impl Drop for ExternalSync {
    fn drop(&mut self) {
        self.shared.lock().shutdown = true;
        self.shared.work.notify_all();
        if let Some(h) = self.flusher.take() {
            let _ = h.join();
        }
    }
}

/// WAL I/O through io_uring (`storage.io_uring`; needs the `io-uring` feature).
static IO_URING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Turns io_uring for WAL writes and syncs on or off (process-wide).
pub(crate) fn use_io_uring(on: bool) {
    if on && !cfg!(feature = "io-uring") {
        tracing::warn!("storage.io_uring: this build has no io-uring feature; using std I/O");
    }
    IO_URING.store(on, std::sync::atomic::Ordering::Relaxed);
}

#[cfg(feature = "io-uring")]
fn uring() -> bool {
    IO_URING.load(std::sync::atomic::Ordering::Relaxed)
}

fn write_at(f: &File, buf: &[u8], offset: u64) -> io::Result<()> {
    fail::fail_point!("wal-write", |_| Err(io::Error::from_raw_os_error(28))); // ENOSPC
    #[cfg(feature = "io-uring")]
    if uring()
        && let Some(r) = crate::uring::write_at(f, buf, offset)
    {
        return r;
    }
    f.write_all_at(buf, offset)
}

/// An `fdatasync` this slow is logged at `warn`.
const SLOW_SYNC: Duration = Duration::from_millis(500);

/// True at most once per 10 s per `slot` (for warnings that could flood).
fn every_10s(slot: &std::sync::atomic::AtomicU64) -> bool {
    use std::sync::atomic::Ordering;
    let now = Nanos::now().0.cast_unsigned() / 1_000_000_000;
    let last = slot.load(Ordering::Relaxed);
    now >= last + 10
        && slot
            .compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed)
            .is_ok()
}

fn sync_data(f: &File) -> io::Result<()> {
    static WARNED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let t = Instant::now();
    let r = sync_data_raw(f);
    let took = t.elapsed();
    if took >= SLOW_SYNC && every_10s(&WARNED) {
        tracing::warn!(
            ms = took.as_millis(),
            "slow WAL fdatasync (the disk is slow or busy)"
        );
    }
    r
}

fn sync_data_raw(f: &File) -> io::Result<()> {
    fail::fail_point!("wal-fsync", |_| Err(io::Error::from_raw_os_error(5))); // EIO
    #[cfg(feature = "io-uring")]
    if uring()
        && let Some(r) = crate::uring::sync_data(f)
    {
        return r;
    }
    f.sync_data()
}

/// Flusher loop: fdatasync whatever is written, advance `durable_rev`, wake
/// waiters. Writes that land during an fsync go into the next one.
/// An fsync error is never retried: the shard stops.
fn flusher(s: &Shared) {
    loop {
        let mut g = s.lock();
        while !g.shutdown && g.failed.is_none() && g.written_rev == g.durable_rev {
            g = s
                .work
                .wait(g)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
        }
        if g.failed.is_some() || (g.shutdown && g.written_rev == g.durable_rev) {
            return;
        }
        let (target, bytes, file) = (g.written_rev, g.written_bytes, g.file.clone());
        drop(g);
        let r = file.sync();
        let mut g = s.lock();
        match r {
            Ok(()) => {
                if target > g.durable_rev {
                    g.durable_rev = target;
                    g.durable_bytes = g.durable_bytes.max(bytes);
                }
                g.oldest_unsynced = (g.written_rev > g.durable_rev).then(Instant::now);
            }
            Err(e) => {
                tracing::error!(error = %e, "log sync failed; shard stopped (fsync errors are never retried)");
                g.failed = Some(format!("fdatasync: {e}"));
            }
        }
        let ready = g.ready();
        drop(g);
        s.done.notify_all();
        fire(ready);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_files_from_before_the_rename() {
        let h = FileHeader {
            kind: KIND_WAL,
            shard: 3,
            seq: 7,
            salt: 9,
        };
        let with = |magic: &[u8; 4]| {
            let mut b = h.encode();
            b[..4].copy_from_slice(magic);
            let crc = crc32c::crc32c(&b[..28]);
            b[28..].copy_from_slice(&crc.to_le_bytes());
            FileHeader::decode(&b)
        };
        assert_eq!(&h.encode()[..4], b"KIVY");
        assert_eq!(with(b"LOOP"), Ok(h));
        assert!(with(b"NOPE").is_err());
    }
}
