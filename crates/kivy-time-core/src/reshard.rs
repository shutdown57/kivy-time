//! Offline change of the shard count.
//!
//! 1. recover every old shard, split its keys by the new routing
//! 2. write one snapshot per new shard into `<dir>/reshard.tmp/`, plus a MANIFEST
//! 3. reload them and compare a content checksum with the old shards
//! 4. write `reshard.tmp/COMPLETE`; from here on the change only rolls forward
//! 5. swap (`finish`): old `shard-*` → `reshard.old/`, new ones into place,
//!    new MANIFEST, delete `reshard.old/` and `reshard.tmp/`
//!
//! Every step of 5 can be redone, so `DataDir::open` calls `finish` and a
//! crash at any point ends either before step 4 (old data untouched) or with
//! the new layout.

use std::fs;
use std::io;
use std::path::Path;
use std::sync::Arc;

use crate::codec;
use crate::engine::Snapshot;
use crate::entry::{Key, KeyEntry};
use crate::fsutil;
use crate::manifest::Manifest;
use crate::router::shard_for;
use crate::snapshot;
use crate::store::{DataDir, OpenError, Store, StoreConfig};

const STAGING: &str = "reshard.tmp";
const OLD: &str = "reshard.old";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReshardReport {
    pub from: u16,
    pub to: u16,
    pub keys: u64,
    pub checksum: u64,
}

fn io_err(what: &str) -> impl FnOnce(io::Error) -> OpenError + '_ {
    move |err| OpenError::Io {
        what: what.to_owned(),
        err,
    }
}

/// Order-independent checksum of all keys and entries (key ids excluded:
/// they are per shard).
pub(crate) fn digest<'a>(keys: impl Iterator<Item = (&'a Key, &'a KeyEntry)>) -> (u64, u64) {
    let (mut sum, mut n) = (0u64, 0u64);
    let mut b = Vec::new();
    for (k, ke) in keys {
        b.clear();
        codec::put_key_entry(&mut b, k, ke);
        let id_at = 4 + k.len();
        b[id_at..id_at + 8].fill(0);
        sum = sum.wrapping_add(xxhash_rust::xxh3::xxh3_64(&b));
        n += 1;
    }
    (sum, n)
}

/// Changes the shard count of the data directory at `path` to `to`.
///
/// # Errors
/// The directory can't be opened or recovered, or the new snapshots don't
/// match the old data (nothing is changed then).
pub fn reshard(path: &Path, to: u16, cfg: &StoreConfig) -> Result<ReshardReport, OpenError> {
    if to == 0 {
        return Err(OpenError::Manifest(
            "the new shard count must be at least 1".into(),
        ));
    }
    if !path.join("MANIFEST").exists() {
        return Err(OpenError::Manifest(format!(
            "{} is not a kivy-time data directory (no MANIFEST)",
            path.display()
        )));
    }
    let dd = DataDir::open(path, 0)?;
    let from = dd.manifest.shards;
    let mut old = Vec::with_capacity(from.into());
    for i in 0..from {
        let (s, _) = Store::open(&dd, i, cfg.clone())?;
        old.push(s.reader().load_full());
    }
    let (want, keys) = old.iter().fold((0u64, 0u64), |(a, n), s| {
        let (d, c) = digest(s.parts().2);
        (a.wrapping_add(d), n + c)
    });
    let rev = old.iter().map(|s| s.rev()).max().unwrap_or(0);
    let subs = old
        .first()
        .map(|s| crate::subs::reset(s.subs()))
        .unwrap_or_default();

    let mut parts: Vec<Vec<(Key, KeyEntry)>> = (0..to).map(|_| Vec::new()).collect();
    for s in &old {
        for (k, ke) in s.parts().2 {
            let p = &mut parts[shard_for(k, to)];
            // Values in the old shard's value log are inlined.
            let mut ke = (*crate::engine::resolved_key(&Arc::new(ke.clone()))).clone();
            ke.id = p.len() as u64;
            p.push((Arc::clone(k), ke));
        }
    }
    drop(old);

    let staging = path.join(STAGING);
    if staging.exists() {
        fs::remove_dir_all(&staging).map_err(io_err("removing an old reshard.tmp"))?;
    }
    fsutil::create_dir_durable(&staging).map_err(io_err("creating reshard.tmp"))?;
    let mut got = 0u64;
    let mut got_keys = 0u64;
    for (i, entries) in parts.into_iter().enumerate() {
        let i = u16::try_from(i).expect("< to");
        let next_id = entries.len() as u64;
        let x = crate::engine::Extras {
            shard: i,
            subs: subs.clone(),
            ..Default::default()
        };
        let snap = Snapshot::from_parts(rev, next_id, entries, x).map_err(OpenError::Corrupt)?;
        let dir = staging.join(format!("shard-{i}/snap"));
        fsutil::create_dir_durable(&dir).map_err(io_err("creating a staging shard"))?;
        let file = snapshot::write(&dir, i, &snap).map_err(io_err("writing a staging snapshot"))?;
        // Check what is on disk, not what is in memory.
        let back = snapshot::load(&file, i, None).map_err(OpenError::Corrupt)?;
        let (d, c) = digest(back.parts().2);
        got = got.wrapping_add(d);
        got_keys += c;
    }
    if (got, got_keys) != (want, keys) {
        let _ = fs::remove_dir_all(&staging);
        return Err(OpenError::Corrupt(format!(
            "reshard check failed: {keys} keys / checksum {want:016x} before, {got_keys} / {got:016x} after; nothing changed"
        )));
    }
    let mut m = dd.manifest.clone();
    m.shards = to;
    m.save(&staging).map_err(OpenError::Manifest)?;
    fsutil::atomic_write(&staging.join("COMPLETE"), b"")
        .map_err(io_err("writing reshard.tmp/COMPLETE"))?;
    finish(path).map_err(io_err("swapping in the resharded data"))?;
    Ok(ReshardReport {
        from,
        to,
        keys,
        checksum: want,
    })
}

fn shard_dirs(dir: &Path) -> io::Result<Vec<String>> {
    let mut v = Vec::new();
    for e in fs::read_dir(dir)? {
        let name = e?.file_name().to_string_lossy().into_owned();
        if name.starts_with("shard-") {
            v.push(name);
        }
    }
    Ok(v)
}

/// Completes (or discards) an interrupted reshard. Call with the `LOCK` held.
pub(crate) fn finish(path: &Path) -> io::Result<()> {
    let staging = path.join(STAGING);
    if !staging.exists() {
        return Ok(());
    }
    if !staging.join("COMPLETE").exists() {
        tracing::warn!("discarding an unfinished reshard (old data is unchanged)");
        fs::remove_dir_all(&staging)?;
        return fsutil::fsync_dir(path);
    }
    let old = path.join(OLD);
    let manifest = staging.join("MANIFEST");
    if manifest.exists() {
        let to = serde_json::from_str::<Manifest>(&fs::read_to_string(&manifest)?)
            .map_err(io::Error::other)?
            .shards;
        fsutil::create_dir_durable(&old)?;
        // All new shards still staged: the old ones may still be in place.
        if shard_dirs(&staging)?.len() == usize::from(to) {
            for d in shard_dirs(path)? {
                fs::rename(path.join(&d), old.join(&d))?;
            }
            fsutil::fsync_dir(&old)?;
            fsutil::fsync_dir(path)?;
        }
        fail::fail_point!("reshard-swap", |_| Err(io::Error::other(
            "failpoint: reshard-swap"
        )));
        for d in shard_dirs(&staging)? {
            fs::rename(staging.join(&d), path.join(&d))?;
        }
        fsutil::fsync_dir(&staging)?;
        fsutil::fsync_dir(path)?;
        fs::rename(&manifest, path.join("MANIFEST"))?;
        fsutil::fsync_dir(path)?;
    }
    if old.exists() {
        fs::remove_dir_all(&old)?;
    }
    fs::remove_dir_all(&staging)?;
    fsutil::fsync_dir(path)?;
    tracing::info!("reshard finished");
    Ok(())
}
