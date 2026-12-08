//! Backups and restore.
//!
//! A backup is a consistent cut of every shard (`Db::cut`), each written as
//! a snapshot file with value-log pointers inlined:
//!
//! ```text
//! <dir>/shard-<i>/snap/<rev>.snap
//! <dir>/BACKUP.json     written last: engine, shards, revs, content checksum, file checksums
//! ```
//!
//! Restore checks the file checksums, builds a new data directory in
//! `<to>.restore-tmp` (either engine), reopens it, compares the content
//! checksum, then renames it to `<to>`.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::engine::fjall::FjallStore;
use crate::engine::{ShardView, Snapshot};
use crate::fsutil;
use crate::manifest::FORMAT_VERSION;
use crate::reshard::digest;
use crate::snapshot;
use crate::store::{DataDir, Engine, OpenError, Store, StoreConfig};

const INFO: &str = "BACKUP.json";

/// `BACKUP.json`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackupInfo {
    pub format_version: u32,
    pub version: String,
    pub engine: String,
    pub shards: u16,
    /// Each shard's rev at the cut.
    pub revs: Vec<u64>,
    pub keys: u64,
    /// Order-independent checksum of all keys and entries.
    pub checksum: u64,
    pub files: Vec<FileSum>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileSum {
    pub path: String,
    pub bytes: u64,
    pub xxh3: u64,
}

fn io_err(what: &str) -> impl FnOnce(io::Error) -> OpenError + '_ {
    move |err| OpenError::Io {
        what: what.to_owned(),
        err,
    }
}

fn shard_snapshot(i: u16, v: &ShardView) -> Result<Snapshot, String> {
    match v {
        ShardView::Mem(s) => Ok(s.inlined()),
        ShardView::Fjall(f) => f.to_snapshot(i),
    }
}

fn sum(path: &Path) -> io::Result<(u64, u64)> {
    let b = fs::read(path)?;
    Ok((b.len() as u64, xxhash_rust::xxh3::xxh3_64(&b)))
}

/// Writes the cut `views` into `dir`, which must not exist (its parent must).
///
/// # Errors
/// I/O errors; a half-written backup has no `BACKUP.json`.
pub fn write(dir: &Path, views: &[ShardView], engine: &str) -> Result<BackupInfo, OpenError> {
    if !dir.is_absolute() {
        return Err(OpenError::Manifest(format!(
            "backup directory {} must be an absolute path",
            dir.display()
        )));
    }
    fs::create_dir(dir).map_err(|e| match e.kind() {
        io::ErrorKind::AlreadyExists => {
            OpenError::Manifest(format!("{} already exists", dir.display()))
        }
        _ => io_err("creating the backup directory")(e),
    })?;
    let mut info = BackupInfo {
        format_version: FORMAT_VERSION,
        version: env!("CARGO_PKG_VERSION").into(),
        engine: engine.into(),
        shards: u16::try_from(views.len()).expect("at most 65535 shards"),
        revs: Vec::new(),
        keys: 0,
        checksum: 0,
        files: Vec::new(),
    };
    for (i, v) in views.iter().enumerate() {
        let i = u16::try_from(i).expect("< shards");
        let snap = shard_snapshot(i, v).map_err(OpenError::Corrupt)?;
        let (d, n) = digest(snap.parts().2);
        info.checksum = info.checksum.wrapping_add(d);
        info.keys += n;
        info.revs.push(snap.rev());
        let sdir = dir.join(format!("shard-{i}"));
        fsutil::create_dir_durable(&sdir.join("snap"))
            .map_err(io_err("creating a shard directory"))?;
        let file =
            snapshot::write(&sdir.join("snap"), i, &snap).map_err(io_err("writing a snapshot"))?;
        let (bytes, xxh3) = sum(&file).map_err(io_err("reading back a snapshot"))?;
        let path = file
            .strip_prefix(dir)
            .expect("inside")
            .to_string_lossy()
            .into_owned();
        info.files.push(FileSum { path, bytes, xxh3 });
    }
    let json = serde_json::to_vec_pretty(&info).expect("serializable");
    fsutil::atomic_write(&dir.join(INFO), &json).map_err(io_err("writing BACKUP.json"))?;
    tracing::info!(dir = %dir.display(), keys = info.keys, revs = ?info.revs, "backup written");
    Ok(info)
}

/// Reads `BACKUP.json` and checks every file's size and checksum.
///
/// # Errors
/// A missing or unreadable backup, a newer format, or a damaged file.
pub fn check(dir: &Path) -> Result<BackupInfo, OpenError> {
    let b = fs::read(dir.join(INFO)).map_err(io_err("reading BACKUP.json (incomplete backup?)"))?;
    let info: BackupInfo =
        serde_json::from_slice(&b).map_err(|e| OpenError::Corrupt(format!("BACKUP.json: {e}")))?;
    if info.format_version > FORMAT_VERSION {
        return Err(OpenError::Manifest(format!(
            "backup format {} was written by kivy-time {}; this build reads up to {FORMAT_VERSION}",
            info.format_version, info.version
        )));
    }
    for f in &info.files {
        let got = sum(&dir.join(&f.path)).map_err(io_err("reading a backup file"))?;
        if got != (f.bytes, f.xxh3) {
            return Err(OpenError::Corrupt(format!(
                "backup file {} is damaged",
                f.path
            )));
        }
    }
    Ok(info)
}

/// Restores the backup in `from` into a new data directory `to` (which must
/// not exist), with `engine` or the backup's own.
///
/// # Errors
/// See `check`; `to` exists; the restored data doesn't match the backup.
pub fn restore(
    from: &Path,
    to: &Path,
    engine: Option<Engine>,
    cfg: &StoreConfig,
) -> Result<BackupInfo, OpenError> {
    let info = check(from)?;
    if to.exists() {
        return Err(OpenError::Manifest(format!(
            "{} exists; restore makes a new data directory",
            to.display()
        )));
    }
    let engine = match engine {
        Some(e) => e,
        None => Engine::from_name(&info.engine)
            .ok_or_else(|| OpenError::Manifest(format!("unknown engine {:?}", info.engine)))?,
    };
    let mut staging = to.as_os_str().to_owned();
    staging.push(".restore-tmp");
    let staging = PathBuf::from(staging);
    if staging.exists() {
        fs::remove_dir_all(&staging).map_err(io_err("removing an old .restore-tmp"))?;
    }
    let (got, keys) = build(from, &staging, &info, engine, cfg)?;
    if (got, keys) != (info.checksum, info.keys) {
        let _ = fs::remove_dir_all(&staging);
        return Err(OpenError::Corrupt(format!(
            "restore check failed: {} keys / checksum {:016x} in the backup, {keys} / {got:016x} restored",
            info.keys, info.checksum
        )));
    }
    fsutil::fsync_dir(&staging).map_err(io_err("syncing the restored directory"))?;
    fs::rename(&staging, to).map_err(io_err("renaming the restored directory"))?;
    let parent = to
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    fsutil::fsync_dir(parent).map_err(io_err("syncing the parent directory"))?;
    tracing::info!(to = %to.display(), keys, engine = engine.name(), "backup restored");
    Ok(info)
}

/// Builds the data directory in `staging` and returns the content
/// checksum and key count read back from it.
fn build(
    from: &Path,
    staging: &Path,
    info: &BackupInfo,
    engine: Engine,
    cfg: &StoreConfig,
) -> Result<(u64, u64), OpenError> {
    let dd = DataDir::open_engine(staging, info.shards, engine)?;
    let fj = match engine {
        Engine::Memory => None,
        Engine::Fjall => Some(FjallStore::open_db(staging)?),
    };
    let (mut got, mut keys) = (0u64, 0u64);
    for (i, f) in info.files.iter().enumerate() {
        let i = u16::try_from(i).expect("< shards");
        let src = from.join(&f.path);
        let back = match &fj {
            None => {
                let snap_dir = dd.shard_dir(i).join("snap");
                fsutil::create_dir_durable(&snap_dir).map_err(io_err("creating a shard"))?;
                let dst = snap_dir.join(src.file_name().expect("a file"));
                fs::copy(&src, &dst).map_err(io_err("copying a snapshot"))?;
                fs::File::open(&dst)
                    .and_then(|f| f.sync_all())
                    .map_err(io_err("syncing a snapshot"))?;
                fsutil::fsync_dir(&snap_dir).map_err(io_err("syncing a shard"))?;
                let cfg = StoreConfig {
                    engine,
                    ..cfg.clone()
                };
                let (s, _) = Store::open(&dd, i, cfg)?;
                (*s.reader().load_full()).clone()
            }
            Some(db) => {
                let snap = snapshot::load(&src, i, None).map_err(OpenError::Corrupt)?;
                let (mut s, _) = FjallStore::open(db, i, cfg.limits)?;
                s.ingest(&snap)?;
                drop(s);
                let (s, _) = FjallStore::open(db, i, cfg.limits)?;
                let ShardView::Fjall(v) = s.view() else {
                    unreachable!("a fjall store")
                };
                v.to_snapshot(i).map_err(OpenError::Corrupt)?
            }
        };
        let (d, n) = digest(back.parts().2);
        got = got.wrapping_add(d);
        keys += n;
    }
    Ok((got, keys))
}
