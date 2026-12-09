//! A durable shard: the in-memory engine plus its WAL and snapshots.
//!
//! Directory layout:
//! ```text
//! <data_dir>/LOCK  MANIFEST  quarantine/
//! <data_dir>/shard-<i>/wal/<seq>.log   snap/<rev>.snap
//! ```
//!
//! Write path per batch: apply in memory (unpublished) → encode changed ops
//! → `write()` → publish → reply. A failed `write()` rolls the batch back, so
//! readers never see a write that is not in the log. The flusher thread
//! fsyncs; `Durability::wait` blocks `group`/`sync` replies until then.

use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::engine::{Limits, MemoryEngine, Reader, Snapshot};
use crate::entry::{Op, OpResult};
use crate::error::Error;
use crate::manifest::Manifest;
use crate::time::Nanos;
use crate::vlog::{self, Vlog};
use crate::wal::{
    self, Bad, Durability, FileHeader, FlushLimits, FrameEncoder, HEADER_LEN, KIND_WAL, Wal,
};
use crate::{fsutil, snapshot};

/// What to do about a bad WAL record that is not a torn tail.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub enum RecoveryMode {
    /// Truncate a torn tail; refuse to start on corruption in the middle.
    #[default]
    TolerateTail,
    /// Stop at the first bad record and drop everything after it.
    PointInTime,
    /// Skip bad records and continue (revision gaps allowed).
    SkipCorrupted,
}

/// Which storage engine a data directory uses (fixed when it is created).
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub enum Engine {
    /// RAM index + WAL + snapshots.
    #[default]
    Memory,
    /// fjall LSM tree, for data larger than RAM.
    Fjall,
}

impl Engine {
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Memory => "memory",
            Self::Fjall => "fjall",
        }
    }

    #[must_use]
    pub fn from_name(s: &str) -> Option<Self> {
        [Self::Memory, Self::Fjall]
            .into_iter()
            .find(|e| e.name() == s)
    }
}

#[derive(Clone, Debug)]
pub struct StoreConfig {
    pub segment_bytes: u64,
    pub snapshot_interval: Duration,
    pub snapshot_wal_bytes: u64,
    pub snapshots_keep: usize,
    pub flush: FlushLimits,
    pub limits: Limits,
    pub recovery: RecoveryMode,
    pub engine: Engine,
    /// Memory engine: entry values this large or larger move to the value
    /// log when a snapshot is written. `usize::MAX`: never.
    pub vlog_threshold: usize,
    /// WAL writes and syncs through io_uring (process-wide; feature `io-uring`).
    pub io_uring: bool,
}

impl Default for StoreConfig {
    fn default() -> Self {
        Self {
            segment_bytes: 64 << 20,
            snapshot_interval: Duration::from_secs(300),
            snapshot_wal_bytes: 256 << 20,
            snapshots_keep: 2,
            flush: FlushLimits {
                max_unflushed_bytes: 64 << 20,
                max_unflushed_age: Duration::from_millis(100),
            },
            limits: Limits::default(),
            recovery: RecoveryMode::default(),
            engine: Engine::default(),
            vlog_threshold: usize::MAX,
            io_uring: false,
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum OpenError {
    // Not a `source`: the message already includes it.
    #[error("{what}: {err}")]
    Io { what: String, err: io::Error },
    #[error("{0}")]
    Manifest(String),
    #[error("corrupt data, refusing to start: {0}")]
    Corrupt(String),
}

fn io_err(what: impl Into<String>) -> impl FnOnce(io::Error) -> OpenError {
    let what = what.into();
    move |err| OpenError::Io { what, err }
}

/// An open data directory: holds the `LOCK` while alive.
#[derive(Debug)]
pub struct DataDir {
    pub path: PathBuf,
    pub manifest: Manifest,
    _lock: File,
}

impl DataDir {
    /// Creates (if needed), locks and checks a data directory.
    ///
    /// # Errors
    /// The directory is in use, unreadable, or its MANIFEST does not fit.
    pub fn open(path: &Path, shards: u16) -> Result<Self, OpenError> {
        Self::open_engine(path, shards, Engine::Memory)
    }

    /// Like `open`, for a directory of the given engine.
    ///
    /// # Errors
    /// As `open`; also when the directory uses another engine.
    pub fn open_engine(path: &Path, shards: u16, engine: Engine) -> Result<Self, OpenError> {
        fsutil::create_dir_durable(path).map_err(io_err(format!("creating {}", path.display())))?;
        let lock = fsutil::lock_dir(path).map_err(io_err(format!("locking {}", path.display())))?;
        crate::reshard::finish(path).map_err(io_err("finishing an interrupted reshard"))?;
        let manifest =
            Manifest::open_or_create(path, shards, engine.name()).map_err(OpenError::Manifest)?;
        Ok(Self {
            path: path.to_owned(),
            manifest,
            _lock: lock,
        })
    }

    pub(crate) fn shard_dir(&self, shard: u16) -> PathBuf {
        self.path.join(format!("shard-{shard}"))
    }
}

/// What recovery found and did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RecoveryReport {
    pub snapshot_rev: Option<u64>,
    pub bad_snapshots: Vec<String>,
    pub segments: usize,
    pub replayed: u64,
    pub rev: u64,
    /// Bytes moved to `quarantine/` (torn tail, or dropped by a recovery mode).
    pub quarantined_bytes: u64,
    /// Records skipped by `SkipCorrupted` / dropped by `PointInTime`.
    pub dropped: Vec<String>,
}

/// A background snapshot: its rev and the values it moved to the value log.
type SnapJob = JoinHandle<io::Result<(u64, Vec<vlog::Move>)>>;

#[derive(Debug)]
pub struct Store {
    engine: MemoryEngine,
    wal: Wal,
    enc: FrameEncoder,
    shard: u16,
    snap_dir: PathBuf,
    wal_dir: PathBuf,
    cfg: StoreConfig,
    snap_job: Option<SnapJob>,
    vlog: Arc<Vlog>,
    last_snap: Instant,
    last_snap_rev: u64,
    wal_bytes_since_snap: u64,
}

struct Segment {
    seq: u64,
    path: PathBuf,
    /// The file up to its last non-zero byte (at least the header). The
    /// rest, up to `len`, is zeros and is not kept: a preallocated segment
    /// costs its written bytes in RAM, not its size.
    bytes: Vec<u8>,
    /// The file's length.
    len: usize,
    header: FileHeader,
}

impl Segment {
    /// `wal::read_frame` at `at`, as if the zero tail were in memory.
    fn frame_at(&self, at: usize) -> Result<wal::Frame, Bad> {
        let b = &self.bytes[..];
        if at >= b.len() {
            return Err(Bad::Zeros); // only zeros follow
        }
        let mut head = [0u8; 4];
        let n = (b.len() - at).min(4);
        head[..n].copy_from_slice(&b[at..at + n]);
        let want = at
            .saturating_add(8)
            .saturating_add(u32::from_le_bytes(head) as usize);
        let end = want.min(self.len);
        if end <= b.len() {
            return wal::read_frame(b, at, self.seq, self.header.salt);
        }
        // The frame (or what is left of the file) runs into the dropped
        // zeros: hand those bytes over with the zeros put back.
        let mut tmp = b[at..].to_vec();
        tmp.resize(end - at, 0);
        wal::read_frame(&tmp, 0, self.seq, self.header.salt).map(|mut f| {
            f.end += at;
            f
        })
    }

    /// Whether every byte from `at` to the end of the file is zero.
    fn zeros_from(&self, at: usize) -> bool {
        self.bytes
            .get(at..)
            .is_none_or(|rest| rest.iter().all(|&b| b == 0))
    }
}

impl Store {
    /// Opens shard `shard`: loads the newest valid snapshot, replays the WAL,
    /// and starts the flusher.
    ///
    /// # Errors
    /// I/O errors, or corruption the recovery mode does not allow.
    pub fn open(
        dd: &DataDir,
        shard: u16,
        cfg: StoreConfig,
    ) -> Result<(Self, RecoveryReport), OpenError> {
        if shard >= dd.manifest.shards {
            return Err(OpenError::Manifest(format!(
                "shard {shard} out of range ({} shards)",
                dd.manifest.shards
            )));
        }
        let dir = dd.shard_dir(shard);
        let (wal_dir, snap_dir, quarantine) = (
            dir.join("wal"),
            dir.join("snap"),
            dd.path.join("quarantine"),
        );
        let new_wal_dir = !wal_dir.exists();
        for d in [&wal_dir, &snap_dir, &quarantine] {
            fsutil::create_dir_durable(d).map_err(io_err(format!("creating {}", d.display())))?;
        }
        if new_wal_dir {
            match fsutil::set_nocow_if_btrfs(&wal_dir) {
                Ok(true) => {
                    tracing::info!(dir = %wal_dir.display(), "btrfs: WAL directory set to NOCOW");
                }
                Ok(false) => {}
                Err(e) => {
                    tracing::warn!(dir = %wal_dir.display(), error = %e, "btrfs: could not set NOCOW on the WAL directory");
                }
            }
        }

        // Leftovers of interrupted snapshot writes.
        for e in fs::read_dir(&snap_dir)
            .map_err(io_err("listing snapshots"))?
            .filter_map(Result::ok)
        {
            if e.path().extension().is_some_and(|x| x == "tmp") {
                fs::remove_file(e.path())
                    .map_err(io_err(format!("removing {}", e.path().display())))?;
            }
        }

        wal::use_io_uring(cfg.io_uring);
        let vlog = Vlog::open(&dir.join("vlog")).map_err(io_err("opening the value log"))?;
        let mut report = RecoveryReport::default();
        let mut snap = Snapshot::default();
        snap.set_shard(shard);
        for (rev, path) in snapshot::list(&snap_dir).map_err(io_err("listing snapshots"))? {
            match snapshot::load(&path, shard, Some(&vlog)) {
                Ok(s) => {
                    snap = s;
                    report.snapshot_rev = Some(rev);
                    break;
                }
                Err(e) => {
                    tracing::warn!(path = %path.display(), error = %e, "snapshot unusable; trying an older one");
                    report
                        .bad_snapshots
                        .push(format!("{}: {e}", path.display()));
                }
            }
        }
        let base_rev = snap.rev();
        let mut engine = MemoryEngine::from_snapshot(snap, cfg.limits);

        let mut segs = load_segments(&wal_dir, shard)?;
        report.segments = segs.len();
        let mut first_revs = BTreeMap::new();
        let mut i = 0;
        'segments: while i < segs.len() {
            let seq = segs[i].seq;
            // Fully covered by the snapshot: the next segment starts at or
            // before base_rev + 1. Not even scanned.
            if engine.snapshot().rev() == base_rev
                && let Some(next) = segs.get(i + 1)
                && let Ok(f) = next.frame_at(HEADER_LEN)
                && f.rev <= base_rev + 1
            {
                i += 1;
                continue;
            }
            let mut at = HEADER_LEN;
            loop {
                match segs[i].frame_at(at) {
                    Ok(f) => {
                        if f.rev <= base_rev && engine.snapshot().rev() == base_rev {
                            at = f.end; // already in the snapshot
                            continue;
                        }
                        let expected = engine.snapshot().rev() + 1;
                        if f.rev != expected {
                            let why = format!(
                                "segment {seq} offset {at}: rev {} where {expected} was expected",
                                f.rev
                            );
                            match cfg.recovery {
                                RecoveryMode::SkipCorrupted if f.rev > expected => {
                                    tracing::warn!("{why}; continuing (skip-corrupted)");
                                    report.dropped.push(why);
                                    engine.set_rev(f.rev - 1);
                                }
                                RecoveryMode::SkipCorrupted => {
                                    tracing::warn!(
                                        "{why}; skipping an old record (skip-corrupted)"
                                    );
                                    report.dropped.push(why);
                                    at = f.end;
                                    continue;
                                }
                                RecoveryMode::PointInTime => {
                                    report.dropped.push(why);
                                    drop_from(&mut segs, i, at, &quarantine, shard, &mut report)?;
                                    break 'segments;
                                }
                                RecoveryMode::TolerateTail => return Err(OpenError::Corrupt(why)),
                            }
                        }
                        first_revs.entry(seq).or_insert(f.rev);
                        let got = engine.replay(f.op, f.ts).map_err(|e| {
                            OpenError::Corrupt(format!(
                                "segment {seq} offset {at}: replaying rev {} failed: {e}",
                                f.rev
                            ))
                        })?;
                        if got != f.rev {
                            return Err(OpenError::Corrupt(format!(
                                "segment {seq} offset {at}: replay produced rev {got}, log says {}",
                                f.rev
                            )));
                        }
                        report.replayed += 1;
                        at = f.end;
                    }
                    Err(bad) => {
                        let clean_end = bad == Bad::Zeros && segs[i].zeros_from(at);
                        if clean_end {
                            break;
                        }
                        let later = find_frame(&segs[i], at + 1).is_some()
                            || segs[i + 1..]
                                .iter()
                                .any(|s| find_frame(s, HEADER_LEN).is_some());
                        let why = format!("segment {seq} offset {at}: {bad:?}");
                        if !later {
                            // Torn tail: nothing valid follows. Quarantine and zero it.
                            let q = quarantine_tail(&segs[i], at, &quarantine, shard)?;
                            report.quarantined_bytes += q;
                            tracing::warn!(
                                segment = seq,
                                offset = at,
                                bytes = q,
                                "WAL torn tail quarantined"
                            );
                            break;
                        }
                        match cfg.recovery {
                            RecoveryMode::TolerateTail => {
                                return Err(OpenError::Corrupt(format!(
                                    "{why}, and valid records follow it (corruption in the middle of the WAL). \
                                     Start with --wal-recovery=point-in-time to keep everything before it, \
                                     or --wal-recovery=skip-corrupted to skip it"
                                )));
                            }
                            RecoveryMode::PointInTime => {
                                report.dropped.push(why);
                                drop_from(&mut segs, i, at, &quarantine, shard, &mut report)?;
                                break 'segments;
                            }
                            RecoveryMode::SkipCorrupted => {
                                report.dropped.push(why.clone());
                                tracing::warn!("{why}; skipping (skip-corrupted)");
                                match find_frame(&segs[i], at + 1) {
                                    Some(next) => at = next,
                                    None => break, // continue with the next segment
                                }
                            }
                        }
                    }
                }
            }
            i += 1;
        }
        report.rev = engine.snapshot().rev();

        // The writer always keeps the next segment ready. If it was never
        // written to, drop it and resume in the one before: otherwise every
        // restart would leave another preallocated segment behind.
        if segs.len() > 1 && segs.last().is_some_and(|s| s.zeros_from(HEADER_LEN)) {
            let spare = segs.pop().expect("checked above");
            fs::remove_file(&spare.path)
                .map_err(io_err(format!("removing {}", spare.path.display())))?;
            fsutil::fsync_dir(&wal_dir).map_err(io_err("fsync WAL dir"))?;
        }

        // Make everything replayed durable (it may still be only in the page cache).
        for s in &segs {
            File::open(&s.path)
                .and_then(|f| f.sync_data())
                .map_err(io_err(format!("fsync {}", s.path.display())))?;
        }

        // Resume in the last segment after its last valid frame. After a
        // skip-corrupted recovery, bad bytes may sit before valid frames there:
        // start a fresh segment instead (the offset forces a rotation).
        let (seq, salt, file, offset) = match segs.last() {
            Some(last) => {
                let skipped =
                    cfg.recovery == RecoveryMode::SkipCorrupted && !report.dropped.is_empty();
                let off = if skipped {
                    usize::try_from(cfg.segment_bytes).unwrap_or(usize::MAX)
                } else {
                    last_end(last)
                };
                (last.seq, last.header.salt, open_rw(&last.path)?, off)
            }
            None => {
                let (f, salt) = wal::create_segment(&wal_dir, shard, 1, cfg.segment_bytes)
                    .map_err(io_err("creating WAL segment 1"))?;
                (1, salt, f, HEADER_LEN)
            }
        };
        engine.publish();
        let wal = Wal::resume(
            wal_dir.clone(),
            shard,
            cfg.segment_bytes,
            seq,
            salt,
            file,
            offset as u64,
            report.rev,
            cfg.flush,
            first_revs,
        );
        let mut store = Self {
            engine,
            wal,
            enc: FrameEncoder::default(),
            shard,
            snap_dir,
            wal_dir,
            last_snap: Instant::now(),
            last_snap_rev: report.snapshot_rev.unwrap_or(0),
            cfg,
            snap_job: None,
            vlog,
            wal_bytes_since_snap: 0,
        };
        if !report.dropped.is_empty() {
            // Seal the repaired state so the bad records are never read again.
            store
                .snapshot_now()
                .map_err(io_err("snapshot after recovery"))?;
        }
        tracing::info!(
            shard,
            snapshot_rev = ?report.snapshot_rev,
            replayed = report.replayed,
            rev = report.rev,
            "shard recovered"
        );
        Ok((store, report))
    }

    #[must_use]
    pub fn reader(&self) -> Reader {
        self.engine.reader()
    }

    #[must_use]
    pub fn durability(&self) -> Durability {
        self.wal.durability()
    }

    #[must_use]
    pub fn rev(&self) -> u64 {
        self.engine.snapshot().rev()
    }

    /// Applies a batch: memory, then `write()`, then publish. Returns the shard
    /// rev after the batch; `group`/`sync` callers then `durability().wait(rev)`.
    pub fn apply(
        &mut self,
        ops: &mut Vec<Op>,
        now: Nanos,
        results: &mut Vec<Result<OpResult, Error>>,
    ) -> u64 {
        let start = results.len();
        let fail_all = |ops: &mut Vec<Op>, results: &mut Vec<_>, why: &str| {
            results.extend(
                ops.drain(..)
                    .map(|_| Err(Error::Unavailable(why.to_owned()))),
            );
        };
        if let Some(why) = self.wal.failed() {
            fail_all(
                ops,
                results,
                &format!(
                    "shard {} stopped after a storage failure: {why}",
                    self.shard
                ),
            );
            return self.rev();
        }
        if let Err(e) = self.wal.rotate_if_full() {
            fail_all(ops, results, &e.to_string());
            return self.rev();
        }
        self.wal.stall();
        let before = self.engine.snapshot().clone(); // O(1)
        self.enc.reset(self.wal.seq, self.wal.salt);
        self.engine.apply_logged(ops, now, results, &mut self.enc);
        if self.enc.is_empty() {
            return self.rev();
        }
        if let Err(e) = self.wal.write(&self.enc) {
            tracing::warn!(shard = self.shard, error = %e, "WAL write failed; batch rolled back");
            self.engine.restore(before);
            for r in &mut results[start..] {
                if r.is_ok() {
                    *r = Err(Error::Unavailable(format!("WAL write failed: {e}")));
                }
            }
            return self.rev();
        }
        self.wal_bytes_since_snap += self.enc.buf.len() as u64;
        self.engine.publish();
        self.maybe_snapshot();
        self.rev()
    }

    /// Starts a background snapshot when the interval or WAL volume says so.
    fn maybe_snapshot(&mut self) {
        if self.snap_job.as_ref().is_some_and(JoinHandle::is_finished) {
            self.finish_snapshot_job();
        }
        let due = self.last_snap.elapsed() >= self.cfg.snapshot_interval
            || self.wal_bytes_since_snap >= self.cfg.snapshot_wal_bytes;
        if self.snap_job.is_none() && due && self.rev() > self.last_snap_rev {
            self.snap_job = Some(self.spawn_snapshot());
            self.last_snap = Instant::now();
            self.wal_bytes_since_snap = 0;
        }
    }

    fn spawn_snapshot(&self) -> SnapJob {
        let mut snap = self.engine.snapshot().clone();
        let (vl, threshold) = (self.vlog.clone(), self.cfg.vlog_threshold);
        let (snap_dir, wal_dir, shard, keep) = (
            self.snap_dir.clone(),
            self.wal_dir.clone(),
            self.shard,
            self.cfg.snapshots_keep,
        );
        let first_revs = self.wal.first_revs.clone();
        std::thread::Builder::new()
            .name(format!("kt-snap-{shard}"))
            .spawn(move || {
                let moved = vlog::relocate(&mut snap, &vl, threshold)?;
                vlog::write_segs(&snap_dir, snap.rev(), &moved.segs)?;
                snapshot::write(&snap_dir, shard, &snap)?;
                let kept = retain(&snap_dir, &wal_dir, keep, &first_revs)?;
                vlog::retain(&snap_dir, &vl, &kept, moved.cutoff)?;
                Ok((snap.rev(), moved.moves))
            })
            .expect("spawn snapshot thread")
    }

    fn finish_snapshot_job(&mut self) {
        if let Some(h) = self.snap_job.take() {
            match h.join().expect("snapshot thread panicked") {
                Ok((rev, moves)) => {
                    self.engine.swap_values(&moves);
                    self.last_snap_rev = rev;
                    tracing::info!(shard = self.shard, rev, "snapshot written");
                }
                Err(e) => tracing::error!(shard = self.shard, error = %e, "snapshot failed"),
            }
        }
    }

    /// Writes a snapshot now and applies retention.
    ///
    /// # Errors
    /// Snapshot or retention I/O errors.
    pub fn snapshot_now(&mut self) -> io::Result<u64> {
        self.finish_snapshot_job();
        let h = self.spawn_snapshot();
        let (rev, moves) = h.join().expect("snapshot thread panicked")?;
        self.engine.swap_values(&moves);
        self.last_snap_rev = rev;
        self.last_snap = Instant::now();
        self.wal_bytes_since_snap = 0;
        Ok(rev)
    }
}

impl Drop for Store {
    fn drop(&mut self) {
        self.finish_snapshot_job();
    }
}

fn open_rw(path: &Path) -> Result<File, OpenError> {
    OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .map_err(io_err(format!("opening {}", path.display())))
}

/// End of the last valid frame in a segment (resume offset).
fn last_end(s: &Segment) -> usize {
    let mut at = HEADER_LEN;
    while let Ok(f) = s.frame_at(at) {
        at = f.end;
    }
    at
}

/// The first offset at or after `from` where a valid frame starts.
fn find_frame(s: &Segment, from: usize) -> Option<usize> {
    // A frame starts with a non-zero header, so it starts inside `bytes`.
    (from..s.len.saturating_sub(8).min(s.bytes.len()))
        .find(|&at| s.bytes[at..].iter().take(8).any(|&b| b != 0) && s.frame_at(at).is_ok())
}

/// Reads a segment in 1 MiB chunks, keeping it up to its last non-zero byte
/// (and at least the header): `(bytes, file length)`. So recovery never
/// holds the preallocated zeros, which are most of a fresh segment.
fn read_segment(path: &Path) -> io::Result<(Vec<u8>, usize)> {
    use std::io::Read;
    let mut f = File::open(path)?;
    let (mut bytes, mut len) = (Vec::new(), 0usize);
    let mut chunk = vec![0u8; 1 << 20];
    loop {
        let n = match f.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        if let Some(p) = chunk[..n].iter().rposition(|&b| b != 0) {
            bytes.resize(len, 0); // zeros between non-zero chunks are data
            bytes.extend_from_slice(&chunk[..=p]);
        }
        len += n;
    }
    if bytes.len() < HEADER_LEN.min(len) {
        bytes.resize(HEADER_LEN.min(len), 0);
    }
    Ok((bytes, len))
}

/// Reads every WAL segment, in seq order. A trailing segment with a broken
/// header is a leftover from an interrupted preparation and is removed.
fn load_segments(dir: &Path, shard: u16) -> Result<Vec<Segment>, OpenError> {
    let seqs = list_segments(dir)?;
    let mut segs = Vec::new();
    let n = seqs.len();
    for (i, (seq, path)) in seqs.into_iter().enumerate() {
        let (bytes, len) =
            read_segment(&path).map_err(io_err(format!("reading {}", path.display())))?;
        match FileHeader::decode(&bytes) {
            Ok(h) if h.kind == KIND_WAL && h.shard == shard && h.seq == seq => segs.push(Segment {
                seq,
                path,
                bytes,
                len,
                header: h,
            }),
            Ok(_) => {
                return Err(OpenError::Corrupt(format!(
                    "{}: header belongs to another file",
                    path.display()
                )));
            }
            Err(e) if i + 1 == n => {
                tracing::warn!(path = %path.display(), error = %e, "removing unfinished WAL segment");
                fs::remove_file(&path).map_err(io_err(format!("removing {}", path.display())))?;
                fsutil::fsync_dir(dir).map_err(io_err("fsync WAL dir"))?;
            }
            Err(e) => return Err(OpenError::Corrupt(format!("{}: {e}", path.display()))),
        }
    }
    Ok(segs)
}

/// Copies the non-zero bytes from `at` to `quarantine/`, then zeroes them
/// in the segment so they can never be read as frames again.
fn quarantine_tail(s: &Segment, at: usize, qdir: &Path, shard: u16) -> Result<u64, OpenError> {
    let end = s
        .bytes
        .iter()
        .rposition(|&b| b != 0)
        .map_or(at, |p| p + 1)
        .max(at);
    let tail = s.bytes.get(at..end).unwrap_or_default();
    if tail.is_empty() {
        return Ok(0);
    }
    let q = qdir.join(format!("shard-{shard}-wal-{:020}-at-{at}.bin", s.seq));
    fsutil::atomic_write(&q, tail).map_err(io_err(format!("writing {}", q.display())))?;
    let f = open_rw(&s.path)?;
    f.write_all_at(&vec![0; tail.len()], at as u64)
        .and_then(|()| f.sync_data())
        .map_err(io_err(format!("zeroing tail of {}", s.path.display())))?;
    Ok(tail.len() as u64)
}

/// `PointInTime`: quarantine segment `i` from `at`, and every later segment.
fn drop_from(
    segs: &mut Vec<Segment>,
    i: usize,
    at: usize,
    qdir: &Path,
    shard: u16,
    report: &mut RecoveryReport,
) -> Result<(), OpenError> {
    report.quarantined_bytes += quarantine_tail(&segs[i], at, qdir, shard)?;
    for s in segs.drain(i + 1..) {
        let q = qdir.join(format!(
            "shard-{shard}-{}",
            s.path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("segment")
        ));
        fs::rename(&s.path, &q)
            .map_err(io_err(format!("moving {} to quarantine", s.path.display())))?;
        report.quarantined_bytes += s.len as u64;
        let dir = s.path.parent().expect("segment has a dir");
        fsutil::fsync_dir(dir)
            .and_then(|()| fsutil::fsync_dir(qdir))
            .map_err(io_err("fsync after quarantine"))?;
    }
    Ok(())
}

/// Keeps the newest `keep` snapshots and the WAL needed to replay from the
/// oldest of them; deletes the rest. ponytail: P7 adds durable-subscription
/// cursors and the replay window to what the WAL must keep.
fn retain(
    snap_dir: &Path,
    wal_dir: &Path,
    keep: usize,
    first_revs: &std::sync::Mutex<BTreeMap<u64, u64>>,
) -> io::Result<Vec<u64>> {
    let snaps = snapshot::list(snap_dir)?;
    let kept: Vec<u64> = snaps.iter().take(keep.max(1)).map(|(r, _)| *r).collect();
    let mut changed = false;
    for (_, p) in snaps.iter().skip(keep.max(1)) {
        fs::remove_file(p)?;
        changed = true;
    }
    if changed {
        fsutil::fsync_dir(snap_dir)?;
    }
    let Some(&(oldest, _)) = snaps[..keep.max(1).min(snaps.len())].last() else {
        return Ok(kept);
    };
    let mut fr = first_revs
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let segs: Vec<(u64, u64)> = fr.iter().map(|(s, r)| (*s, *r)).collect();
    let mut removed = false;
    // Segment k is covered when the next one starts at or before oldest + 1.
    for w in segs.windows(2) {
        let ((seq, _), (_, next_first)) = (w[0], w[1]);
        if next_first <= oldest + 1 {
            fail::fail_point!("wal-unlink", |_| Err(io::Error::other(
                "failpoint: wal-unlink"
            )));
            match fs::remove_file(wal::segment_path(wal_dir, seq)) {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
            fr.remove(&seq);
            removed = true;
        }
    }
    drop(fr);
    if removed {
        fsutil::fsync_dir(wal_dir)?;
    }
    Ok(kept)
}

/// Opens an existing data directory with the shard count from its MANIFEST
/// and runs `verify`.
///
/// # Errors
/// No MANIFEST there, or the directory cannot be opened.
pub fn verify_dir(path: &Path) -> Result<Vec<String>, OpenError> {
    let text = fs::read_to_string(path.join("MANIFEST"))
        .map_err(io_err(format!("{}/MANIFEST", path.display())))?;
    let m: Manifest =
        serde_json::from_str(&text).map_err(|e| OpenError::Manifest(format!("MANIFEST: {e}")))?;
    if m.engine == Engine::Fjall.name() {
        let dd = DataDir::open_engine(path, m.shards, Engine::Fjall)?;
        return crate::engine::fjall::verify(&dd.path, m.shards);
    }
    verify(&DataDir::open(path, m.shards)?)
}

/// Read-only check of every shard: snapshots load, WAL frames validate and
/// revisions are continuous. Takes the `LOCK`, so the server must be stopped.
/// Returns one line per finding; problems start with `ERROR`/`WARN`.
///
/// # Errors
/// The directory cannot be opened.
pub fn verify(dd: &DataDir) -> Result<Vec<String>, OpenError> {
    let mut out = Vec::new();
    for shard in 0..dd.manifest.shards {
        let dir = dd.shard_dir(shard);
        let mut snap_rev = None;
        let vl = Vlog::open(&dir.join("vlog")).map_err(io_err("opening the value log"))?;
        for (rev, path) in snapshot::list(&dir.join("snap")).map_err(io_err("listing snapshots"))? {
            match snapshot::load(&path, shard, Some(&vl)) {
                Ok(s) => {
                    out.push(format!(
                        "shard {shard}: snapshot rev {rev}: ok ({} keys)",
                        s.stats().keys
                    ));
                    snap_rev.get_or_insert(rev);
                }
                Err(e) => out.push(format!(
                    "WARN shard {shard}: snapshot {}: {e}",
                    path.display()
                )),
            }
        }
        let segs = load_segments_readonly(&dir.join("wal"), shard, &mut out)?;
        let mut prev: Option<u64> = None;
        let mut frames = 0u64;
        for (i, s) in segs.iter().enumerate() {
            let mut at = HEADER_LEN;
            loop {
                match s.frame_at(at) {
                    Ok(f) => {
                        if let Some(p) = prev
                            && f.rev != p + 1
                        {
                            out.push(format!(
                                "ERROR shard {shard}: segment {} offset {at}: rev {} after {p}",
                                s.seq, f.rev
                            ));
                        }
                        prev = Some(f.rev);
                        frames += 1;
                        at = f.end;
                    }
                    Err(Bad::Zeros) if s.zeros_from(at) => break,
                    Err(bad) => {
                        let later = find_frame(s, at + 1).is_some()
                            || segs[i + 1..]
                                .iter()
                                .any(|t| find_frame(t, HEADER_LEN).is_some());
                        let kind = if later { "ERROR" } else { "WARN" };
                        let what = if kind == "WARN" {
                            "torn tail (repaired at next start)"
                        } else {
                            "corruption with valid records after it"
                        };
                        out.push(format!(
                            "{kind} shard {shard}: segment {} offset {at}: {what}: {bad:?}",
                            s.seq
                        ));
                        break;
                    }
                }
            }
        }
        if let (Some(first), Some(s)) = (
            segs.iter().find_map(|s| s.frame_at(HEADER_LEN).ok()),
            snap_rev,
        ) && first.rev > s + 1
        {
            out.push(format!(
                "ERROR shard {shard}: WAL starts at rev {} but the newest snapshot is rev {s}",
                first.rev
            ));
        }
        out.push(format!(
            "shard {shard}: {} WAL segments, {frames} records, last rev {}",
            segs.len(),
            prev.or(snap_rev).unwrap_or(0)
        ));
    }
    Ok(out)
}

fn load_segments_readonly(
    dir: &Path,
    shard: u16,
    out: &mut Vec<String>,
) -> Result<Vec<Segment>, OpenError> {
    let v = list_segments(dir)?;
    let mut segs = Vec::new();
    for (seq, path) in v {
        let (bytes, len) =
            read_segment(&path).map_err(io_err(format!("reading {}", path.display())))?;
        match FileHeader::decode(&bytes) {
            Ok(h) if h.kind == KIND_WAL && h.shard == shard && h.seq == seq => segs.push(Segment {
                seq,
                path,
                bytes,
                len,
                header: h,
            }),
            Ok(_) => out.push(format!(
                "ERROR shard {shard}: {}: header belongs to another file",
                path.display()
            )),
            Err(e) => out.push(format!("WARN shard {shard}: {}: {e}", path.display())),
        }
    }
    Ok(segs)
}

/// `(seq, path)` of every WAL segment, in seq order.
fn list_segments(dir: &Path) -> Result<Vec<(u64, PathBuf)>, OpenError> {
    let rd = match fs::read_dir(dir) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        r => r.map_err(io_err("listing WAL"))?,
    };
    let mut v: Vec<(u64, PathBuf)> = rd
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "log"))
        .filter_map(|p| Some((p.file_stem()?.to_str()?.parse().ok()?, p)))
        .collect();
    v.sort();
    Ok(v)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::value::Value;

    fn set(key: &str, value: Value) -> Op {
        Op::Set {
            key: Arc::from(key),
            time: Nanos(5),
            value,
            fire: true,
            mode: None,
        }
    }

    /// A trimmed segment answers exactly like the whole file read into
    /// memory: frames ending in zeros, frames across read chunks, garbage.
    #[test]
    fn trimmed_segment_reads_like_the_whole_file() {
        let t = tempfile::tempdir().unwrap();
        let (f, salt) = wal::create_segment(t.path(), 0, 1, 3 << 20).unwrap();
        let mut enc = FrameEncoder::default();
        enc.reset(1, salt);
        let zeros = Value::Bytes(Arc::from(vec![0u8; 5000]));
        let mut rev = 0;
        let mut frame = |op: Op| {
            enc.buf.clear();
            rev += 1;
            let m = enc.begin(&op, rev, Nanos(1));
            enc.commit(m, rev);
            enc.buf.clone()
        };
        let a = frame(set("a", Value::Int(1)));
        let z = frame(set("z", zeros.clone()));
        f.write_all_at(&a, HEADER_LEN as u64).unwrap();
        f.write_all_at(&z, (HEADER_LEN + a.len()) as u64).unwrap();
        // Across the first 1 MiB read chunk, after interior zeros.
        let across: usize = (1 << 20) - 100;
        f.write_all_at(&frame(set("b", zeros)), across as u64)
            .unwrap();
        // Garbage, then the zero-ending frame again as the very last data.
        f.write_all_at(&[7, 7, 7], (2 << 20) + 3).unwrap();
        f.write_all_at(&z, (2 << 20) + 64).unwrap();
        drop(f);

        let path = wal::segment_path(t.path(), 1);
        let full = fs::read(&path).unwrap();
        let (bytes, len) = read_segment(&path).unwrap();
        assert_eq!(len, full.len());
        assert!(bytes.len() < full.len() - (900 << 10), "zero tail not kept");
        let header = FileHeader::decode(&bytes).unwrap();
        let seg = Segment {
            seq: 1,
            path,
            bytes,
            len,
            header,
        };

        let old = |at: usize| match wal::read_frame(&full, at, 1, salt) {
            Ok(f) => Ok((f.rev, f.end)),
            Err(b) => Err(b),
        };
        let mut checked = 0;
        // Every offset around each frame, the garbage and the cut, plus the file end.
        let near = |c: usize| c.saturating_sub(300).max(HEADER_LEN)..c + 6000;
        let offsets = [HEADER_LEN, across, (2 << 20) + 3, seg.bytes.len()]
            .into_iter()
            .flat_map(near)
            .chain([full.len() - 8, full.len() - 3]);
        for at in offsets {
            let new = seg.frame_at(at).map(|f| (f.rev, f.end));
            assert_eq!(new, old(at), "frame at {at}");
            if at % 61 == 0 {
                let all = full[at..].iter().all(|&b| b == 0);
                assert_eq!(seg.zeros_from(at), all, "zeros from {at}");
            }
            checked += usize::from(new.is_ok());
        }
        assert_eq!(checked, 4, "a, z, b and the last z parse");
        let old_find = |from: usize| {
            (from..full.len() - 8).find(|&at| {
                full[at..at + 8] != [0; 8] && wal::read_frame(&full, at, 1, salt).is_ok()
            })
        };
        for from in [HEADER_LEN, HEADER_LEN + 1, across + 1, (2 << 20) + 1] {
            assert_eq!(find_frame(&seg, from), old_find(from), "find from {from}");
        }
    }
}
