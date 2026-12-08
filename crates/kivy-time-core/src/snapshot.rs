//! Snapshot files: `snap/<rev>.snap`.
//!
//! Layout: 32-byte file header (kind = snapshot, seq = rev), then chunks
//! `[u32 len][u32 crc32c(salt‖payload)][payload]` of tagged records (0 key
//! entry, 1 retained event, 2 subscription, 3 event-log trim point), then
//! the footer `[u32 0xFFFF_FFFF][u64 rev][u64 next_id][u64 count][u64 xxh3]`.
//! Only a file with a valid footer is usable.

use std::fs::{self, File, OpenOptions};
use std::io::{self, BufWriter, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use xxhash_rust::xxh3::Xxh3;

use crate::codec::{self, Dec};
use std::sync::Arc;

use crate::engine::{Extras, Snapshot};
use crate::fsutil;
use crate::wal::{FileHeader, HEADER_LEN, KIND_SNAP};

const CHUNK: usize = 1 << 20;
const FOOTER_MARK: u32 = u32::MAX;
const FOOTER_LEN: usize = 4 + 8 * 4;

pub(crate) fn snapshot_path(dir: &Path, rev: u64) -> PathBuf {
    dir.join(format!("{rev:020}.snap"))
}

enum Rec<'a> {
    Key(&'a crate::entry::Key, &'a crate::entry::KeyEntry),
    Event(&'a crate::events::Event),
    Sub(&'a str, &'a crate::subs::SubState),
    Trim(crate::events::EvPos),
}

/// Writes `s` as `<dir>/<rev>.snap`: tmp file, fsync, rename, dir fsync.
pub(crate) fn write(dir: &Path, shard: u16, s: &Snapshot) -> io::Result<PathBuf> {
    let (rev, next_id, keys) = s.parts();
    let path = snapshot_path(dir, rev);
    let tmp = path.with_extension("snap.tmp");
    let salt = fsutil::random_u64();
    let f = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&tmp)?;
    let mut w = BufWriter::with_capacity(CHUNK + 64, f);
    w.write_all(
        &FileHeader {
            kind: KIND_SNAP,
            shard,
            seq: rev,
            salt,
        }
        .encode(),
    )?;
    let mut hash = Xxh3::new();
    let mut chunk = Vec::with_capacity(CHUNK + 4096);
    let mut count = 0u64;
    let mut flush = |chunk: &mut Vec<u8>, w: &mut BufWriter<File>| -> io::Result<()> {
        if chunk.is_empty() {
            return Ok(());
        }
        let crc = crc32c::crc32c_append(crc32c::crc32c(&salt.to_le_bytes()), chunk);
        w.write_all(
            &u32::try_from(chunk.len())
                .expect("chunk < 4 GiB")
                .to_le_bytes(),
        )?;
        w.write_all(&crc.to_le_bytes())?;
        w.write_all(chunk)?;
        hash.update(chunk);
        chunk.clear();
        Ok(())
    };
    let x = s.extras();
    let mut records = keys
        .map(|(k, ke)| Rec::Key(k, ke))
        .chain(x.events.list.values().map(|e| Rec::Event(e)))
        .chain(x.subs.iter().map(|(n, st)| Rec::Sub(n, st)))
        .chain(std::iter::once(Rec::Trim(x.events.trimmed)));
    for r in &mut records {
        match r {
            Rec::Key(k, ke) => {
                codec::put_u8(&mut chunk, 0);
                codec::put_key_entry(&mut chunk, k, ke);
            }
            Rec::Event(e) => {
                codec::put_u8(&mut chunk, 1);
                codec::put_event(&mut chunk, e);
            }
            Rec::Sub(n, st) => {
                codec::put_u8(&mut chunk, 2);
                codec::put_sub_state(&mut chunk, n, st);
            }
            Rec::Trim((r, i)) => {
                codec::put_u8(&mut chunk, 3);
                codec::put_u64(&mut chunk, r);
                codec::put_u32(&mut chunk, i);
            }
        }
        count += 1;
        if chunk.len() >= CHUNK {
            flush(&mut chunk, &mut w)?;
        }
    }
    flush(&mut chunk, &mut w)?;
    let mut footer = Vec::with_capacity(FOOTER_LEN);
    codec::put_u32(&mut footer, FOOTER_MARK);
    codec::put_u64(&mut footer, rev);
    codec::put_u64(&mut footer, next_id);
    codec::put_u64(&mut footer, count);
    codec::put_u64(&mut footer, hash.digest());
    w.write_all(&footer)?;
    let f = w.into_inner().map_err(io::IntoInnerError::into_error)?;
    f.sync_all()?;
    drop(f);
    fail::fail_point!("snap-rename", |_| Err(io::Error::other(
        "failpoint: snap-rename"
    )));
    fs::rename(&tmp, &path)?;
    fsutil::fsync_dir(dir)?;
    Ok(path)
}

/// Reads and fully checks a snapshot file.
pub(crate) fn load(
    path: &Path,
    shard: u16,
    vlog: Option<&Arc<crate::vlog::Vlog>>,
) -> Result<Snapshot, String> {
    let b = fs::read(path).map_err(|e| e.to_string())?;
    let h = FileHeader::decode(&b)?;
    if h.kind != KIND_SNAP || h.shard != shard {
        return Err(format!("not a snapshot of shard {shard}"));
    }
    let mut at = HEADER_LEN;
    let mut hash = Xxh3::new();
    let mut entries = Vec::new();
    let mut x = Extras {
        shard,
        ..Extras::default()
    };
    let mut records = 0u64;
    loop {
        if b.len() - at < 4 {
            return Err("no footer (incomplete snapshot)".into());
        }
        let len = u32::from_le_bytes(b[at..at + 4].try_into().expect("4"));
        if len == FOOTER_MARK {
            break;
        }
        let len = len as usize;
        if b.len() - at < 8 + len {
            return Err(format!("chunk at {at} runs past the end of the file"));
        }
        let crc = u32::from_le_bytes(b[at + 4..at + 8].try_into().expect("4"));
        let payload = &b[at + 8..at + 8 + len];
        if crc32c::crc32c_append(crc32c::crc32c(&h.salt.to_le_bytes()), payload) != crc {
            return Err(format!("chunk at {at}: checksum mismatch"));
        }
        hash.update(payload);
        let mut d = Dec::new(payload).with_vlog(vlog.cloned());
        while !d.is_empty() {
            let bad = |e: codec::DecodeError| format!("chunk at {at}: {e}");
            match d.u8().map_err(bad)? {
                0 => entries.push(d.key_entry().map_err(bad)?),
                1 => {
                    let e = d.event(shard).map_err(bad)?;
                    x.events.list.insert(e.pos(), Arc::new(e));
                }
                2 => {
                    let (n, st) = d.sub_state(shard).map_err(bad)?;
                    x.subs.insert(n, Arc::new(st));
                }
                3 => x.events.trimmed = (d.u64().map_err(bad)?, d.u32().map_err(bad)?),
                t => return Err(format!("chunk at {at}: bad record tag {t}")),
            }
            records += 1;
        }
        at += 8 + len;
    }
    if b.len() - at != FOOTER_LEN {
        return Err("bytes after the footer".into());
    }
    let mut d = Dec::new(&b[at + 4..]);
    let (rev, next_id, count, digest) = (
        d.u64().map_err(|e| e.to_string())?,
        d.u64().map_err(|e| e.to_string())?,
        d.u64().map_err(|e| e.to_string())?,
        d.u64().map_err(|e| e.to_string())?,
    );
    if rev != h.seq {
        return Err(format!(
            "footer rev {rev} does not match header rev {}",
            h.seq
        ));
    }
    if count != records {
        return Err(format!("footer says {count} records, found {records}"));
    }
    if digest != hash.digest() {
        return Err("xxh3 checksum mismatch".into());
    }
    Snapshot::from_parts(rev, next_id, entries, x)
}

/// Snapshot files in `dir`, newest first, as `(rev, path)`.
pub(crate) fn list(dir: &Path) -> io::Result<Vec<(u64, PathBuf)>> {
    let mut v = Vec::new();
    let rd = match fs::read_dir(dir) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(v),
        r => r?,
    };
    for e in rd {
        let p = e?.path();
        if p.extension().is_some_and(|x| x == "snap")
            && let Some(rev) = p
                .file_stem()
                .and_then(|s| s.to_str())
                .and_then(|s| s.parse::<u64>().ok())
        {
            v.push((rev, p));
        }
    }
    v.sort_by_key(|e| std::cmp::Reverse(e.0));
    Ok(v)
}
