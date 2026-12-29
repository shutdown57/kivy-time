//! Value log (memory engine): large entry values on disk instead of in RAM.
//!
//! Large values are written inside the WAL like any other (one fsync covers
//! them). When a snapshot is written, entry values of at least the threshold
//! move into a new segment `vlog/<seg>.vlog`. The snapshot and, once the
//! job is done, the in-memory state hold a pointer (`Value::Ref`) instead.
//! Reads resolve pointers with `pread`, through an LRU cache.
//!
//! GC happens in the same job: the live values of segments less than half
//! live are copied into the new segment. A segment is deleted when no
//! retained snapshot references it (each snapshot lists its segments in
//! `snap/<rev>.segs`) and it is older than the newest snapshot's job.
//!
//! Moving a value is not a logical change: no revision, no WAL record.
//! Recovery gives the same state: the snapshot's pointers plus the WAL's
//! inline values.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{FileExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

use crate::engine::{KeyTable, Snapshot};
use crate::entry::{Entries, Key};
use crate::fsutil;
use crate::time::Nanos;
use crate::value::Value;

/// Where a value lives: `(segment, offset, length, crc32c, kind)`.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub struct Loc {
    pub seg: u64,
    pub off: u64,
    pub len: u32,
    pub crc: u32,
    /// 1 string, 5 JSON, 6 bytes (the codec's value tags).
    pub kind: u8,
}

/// A value in the log. Resolving needs the log, so the pointer carries it.
#[derive(Clone)]
pub struct VRef {
    pub(crate) vlog: Arc<Vlog>,
    pub loc: Loc,
}

impl std::fmt::Debug for VRef {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "VRef({:?})", self.loc)
    }
}

impl VRef {
    /// The value itself.
    ///
    /// # Panics
    /// When the segment can't be read or fails its checksum. The log is
    /// written once and fsynced, so that is a damaged data directory; like
    /// a failed fsync it is not retried, and the reader (or the shard's
    /// writer) stops instead of serving wrong data.
    #[must_use]
    pub fn load(&self) -> Value {
        self.vlog
            .get(self.loc)
            .unwrap_or_else(|e| panic!("value log read failed ({:?}): {e}", self.loc))
    }
}

#[derive(Clone)]
struct ByLen;

impl quick_cache::Weighter<Loc, Value> for ByLen {
    fn weight(&self, k: &Loc, _: &Value) -> u64 {
        u64::from(k.len).max(1)
    }
}

/// One shard's value log.
pub struct Vlog {
    dir: PathBuf,
    files: RwLock<BTreeMap<u64, Arc<File>>>,
    cache: quick_cache::sync::Cache<Loc, Value, ByLen>,
}

impl std::fmt::Debug for Vlog {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Vlog")
            .field("dir", &self.dir)
            .finish_non_exhaustive()
    }
}

fn seg_path(dir: &Path, seg: u64) -> PathBuf {
    dir.join(format!("{seg:020}.vlog"))
}

/// The segments a snapshot references: `snap/<rev>.segs`.
pub(crate) fn segs_path(snap_dir: &Path, rev: u64) -> PathBuf {
    snap_dir.join(format!("{rev:020}.segs"))
}

/// Cache budget per shard.
const CACHE_BYTES: u64 = 64 << 20;

impl Vlog {
    /// Opens (creating) `dir` and every segment in it.
    ///
    /// # Errors
    /// I/O errors.
    pub fn open(dir: &Path) -> io::Result<Arc<Self>> {
        fsutil::create_dir_durable(dir)?;
        let mut files = BTreeMap::new();
        for e in fs::read_dir(dir)? {
            let p = e?.path();
            if p.extension().is_some_and(|x| x == "vlog")
                && let Some(seg) = p
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .and_then(|s| s.parse::<u64>().ok())
            {
                files.insert(seg, Arc::new(File::open(&p)?));
            } else if p.extension().is_some_and(|x| x == "tmp") {
                fs::remove_file(&p)?; // an interrupted job's segment
            }
        }
        Ok(Arc::new(Self {
            dir: dir.to_owned(),
            files: RwLock::new(files),
            cache: quick_cache::sync::Cache::with_weighter(1024, CACHE_BYTES, ByLen),
        }))
    }

    fn file(&self, seg: u64) -> Option<Arc<File>> {
        self.files
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&seg)
            .cloned()
    }

    fn get(&self, loc: Loc) -> io::Result<Value> {
        if let Some(v) = self.cache.get(&loc) {
            return Ok(v);
        }
        let f = self
            .file(loc.seg)
            .ok_or_else(|| io::Error::other(format!("segment {} is gone", loc.seg)))?;
        let mut b = vec![0; loc.len as usize];
        f.read_exact_at(&mut b, loc.off)?;
        if crc32c::crc32c(&b) != loc.crc {
            return Err(io::Error::other("checksum mismatch"));
        }
        let v = decode(loc.kind, b)?;
        self.cache.insert(loc, v.clone());
        Ok(v)
    }

    /// Segment sizes, for the live ratio.
    fn sizes(&self) -> io::Result<BTreeMap<u64, u64>> {
        let files = self
            .files
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        files
            .iter()
            .map(|(s, f)| Ok((*s, f.metadata()?.len())))
            .collect()
    }

    fn next_seg(&self) -> u64 {
        self.files
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .last_key_value()
            .map_or(1, |(s, _)| s + 1)
    }

    fn remove(&self, seg: u64) -> io::Result<()> {
        self.files
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&seg);
        match fs::remove_file(seg_path(&self.dir, seg)) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        }
    }
}

fn decode(kind: u8, b: Vec<u8>) -> io::Result<Value> {
    let bad = |e: &dyn std::fmt::Display| io::Error::other(format!("bad value: {e}"));
    Ok(match kind {
        1 => Value::Str(Arc::from(String::from_utf8(b).map_err(|e| bad(&e))?)),
        5 => {
            let s = String::from_utf8(b).map_err(|e| bad(&e))?;
            let raw = serde_json::value::RawValue::from_string(s).map_err(|e| bad(&e))?;
            Value::Json(Arc::from(raw))
        }
        6 => Value::Bytes(Arc::from(b)),
        k => return Err(bad(&format!("kind {k}"))),
    })
}

/// A large inline value's kind and bytes.
fn payload(v: &Value) -> Option<(u8, &[u8])> {
    match v {
        Value::Str(s) => Some((1, s.as_bytes())),
        Value::Json(j) => Some((5, j.get().as_bytes())),
        Value::Bytes(b) => Some((6, b)),
        _ => None,
    }
}

/// One entry's value changed representation: `old` → `new` (same content).
#[derive(Clone, Debug)]
pub(crate) struct Move {
    key: Key,
    time: Nanos,
    seq: u32,
    old: Value,
    new: Value,
}

/// Same representation (not just same content): the swap only applies
/// when the entry still holds exactly what the job moved.
fn same(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Str(x), Value::Str(y)) => Arc::ptr_eq(x, y),
        (Value::Json(x), Value::Json(y)) => Arc::ptr_eq(x, y),
        (Value::Bytes(x), Value::Bytes(y)) => Arc::ptr_eq(x, y),
        (Value::Ref(x), Value::Ref(y)) => x.loc == y.loc,
        _ => false,
    }
}

/// What a snapshot job did to the log.
#[derive(Debug, Default)]
pub(crate) struct Moved {
    pub moves: Vec<Move>,
    /// Segments the snapshot references.
    pub segs: BTreeSet<u64>,
    /// Segments at or after this were made by this job (or later).
    pub cutoff: u64,
}

/// In the snapshot job, on the job's copy: moves large inline values and
/// the live values of sparse segments into one new segment.
pub(crate) fn relocate(
    snap: &mut Snapshot,
    vlog: &Arc<Vlog>,
    threshold: usize,
) -> io::Result<Moved> {
    let cutoff = vlog.next_seg();
    let sizes = vlog.sizes()?;
    let mut live: BTreeMap<u64, u64> = BTreeMap::new();
    let mut todo = Vec::new();
    for (k, ke) in snap.parts().2 {
        for e in ke.iter() {
            match &e.value {
                Value::Ref(r) => *live.entry(r.loc.seg).or_default() += u64::from(r.loc.len),
                v if payload(v).is_some_and(|(_, b)| b.len() >= threshold) => {
                    todo.push((k.clone(), e.time, e.seq));
                }
                _ => {}
            }
        }
    }
    let sparse: BTreeSet<u64> = sizes
        .iter()
        .filter(|(s, size)| live.get(s).copied().unwrap_or(0) * 2 < **size)
        .map(|(s, _)| *s)
        .collect();
    if !sparse.is_empty() {
        for (k, ke) in snap.parts().2 {
            for e in ke.iter() {
                if let Value::Ref(r) = &e.value
                    && sparse.contains(&r.loc.seg)
                {
                    todo.push((k.clone(), e.time, e.seq));
                }
            }
        }
    }
    let mut moved = Moved {
        cutoff,
        ..Moved::default()
    };
    if !todo.is_empty() {
        let tmp = seg_path(&vlog.dir, cutoff).with_extension("tmp");
        let f = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)?;
        let mut w = io::BufWriter::new(&f);
        let mut off = 0u64;
        for (key, time, seq) in todo {
            let old = entry_value(snap, &key, time, seq);
            let content = match &old {
                Value::Ref(r) => r.load(),
                v => v.clone(),
            };
            let (kind, b) = payload(&content).expect("large values only");
            w.write_all(b)?;
            let loc = Loc {
                seg: cutoff,
                off,
                len: u32::try_from(b.len()).map_err(io::Error::other)?,
                crc: crc32c::crc32c(b),
                kind,
            };
            off += b.len() as u64;
            let new = Value::Ref(Arc::new(VRef {
                vlog: vlog.clone(),
                loc,
            }));
            set_value(snap, &key, time, seq, new.clone());
            moved.moves.push(Move {
                key,
                time,
                seq,
                old,
                new,
            });
        }
        w.flush()?;
        drop(w);
        f.sync_data()?;
        let path = seg_path(&vlog.dir, cutoff);
        fs::rename(&tmp, &path)?;
        fsutil::fsync_dir(&vlog.dir)?;
        vlog.files
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(cutoff, Arc::new(File::open(&path)?));
    }
    for (_, ke) in snap.parts().2 {
        for e in ke.iter() {
            if let Value::Ref(r) = &e.value {
                moved.segs.insert(r.loc.seg);
            }
        }
    }
    Ok(moved)
}

fn entry_value(s: &Snapshot, key: &str, time: Nanos, seq: u32) -> Value {
    s.get(key)
        .and_then(|ke| ke.entry(time, seq))
        .map(|e| e.value.clone())
        .expect("collected from this snapshot")
}

fn set_value(s: &mut Snapshot, key: &str, time: Nanos, seq: u32, v: Value) {
    if let Some(ke) = s.keys.get_mut(key) {
        match &mut ke.entries {
            Entries::Single(e) if e.time == time && e.seq == seq => e.value = v,
            Entries::History(m) => {
                if let Some(e) = m.get_mut(&(time, seq)) {
                    e.value = v;
                }
            }
            Entries::Single(_) => {}
        }
    }
}

/// In the writer, after the job: entries that still hold what was moved
/// get the pointer. Returns how many changed.
pub(crate) fn swap(s: &mut Snapshot, moves: &[Move]) -> usize {
    let mut n = 0;
    for m in moves {
        let held = s
            .get(&m.key)
            .and_then(|ke| ke.entry(m.time, m.seq))
            .is_some_and(|e| same(&e.value, &m.old));
        if held {
            set_value(s, &m.key, m.time, m.seq, m.new.clone());
            n += 1;
        }
    }
    n
}

/// Writes the snapshot's segment list (before the snapshot itself).
pub(crate) fn write_segs(snap_dir: &Path, rev: u64, segs: &BTreeSet<u64>) -> io::Result<()> {
    if segs.is_empty() {
        return Ok(()); // a missing list means none
    }
    let text: String = segs.iter().map(|s| format!("{s}\n")).collect();
    fsutil::atomic_write(&segs_path(snap_dir, rev), text.as_bytes())
}

/// After snapshot retention: deletes the lists of removed snapshots and the
/// segments no kept snapshot references (older than `cutoff`).
pub(crate) fn retain(snap_dir: &Path, vlog: &Vlog, kept: &[u64], cutoff: u64) -> io::Result<()> {
    let mut used = BTreeSet::new();
    for rev in kept {
        match fs::read_to_string(segs_path(snap_dir, *rev)) {
            Ok(t) => used.extend(t.lines().filter_map(|l| l.parse::<u64>().ok())),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
    }
    for e in fs::read_dir(snap_dir)? {
        let p = e?.path();
        let rev = p
            .file_stem()
            .and_then(|s| s.to_str())
            .and_then(|s| s.parse::<u64>().ok());
        if p.extension().is_some_and(|x| x == "segs") && rev.is_some_and(|r| !kept.contains(&r)) {
            fs::remove_file(&p)?;
        }
    }
    let old: Vec<u64> = vlog
        .sizes()?
        .into_keys()
        .filter(|s| *s < cutoff && !used.contains(s))
        .collect();
    for s in &old {
        vlog.remove(*s)?;
    }
    if !old.is_empty() {
        fsutil::fsync_dir(&vlog.dir)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The cache splits its budget over its shards and drops a value that
    /// doesn't fit one: a 1 MiB value must still fit.
    #[test]
    fn large_values_are_cached() {
        let t = tempfile::tempdir().unwrap();
        let v = Vlog::open(t.path()).unwrap();
        let loc = Loc {
            seg: 1,
            off: 0,
            len: 1 << 20,
            crc: 0,
            kind: 0,
        };
        v.cache.insert(loc, Value::str("x"));
        assert!(v.cache.get(&loc).is_some());
    }
}
