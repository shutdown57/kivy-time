//! File-system rules used everywhere (see plan.md, "fsync rules"):
//! - a created / renamed / deleted file counts only after its parent
//!   directory is fsynced
//! - an fsync error is never retried: the caller treats it as fatal

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

use rustix::fs::{FlockOperation, IFlags};

/// `statfs` magic for btrfs.
const BTRFS_SUPER_MAGIC: i64 = 0x9123_683E;

pub(crate) fn fsync_dir(dir: &Path) -> io::Result<()> {
    fail::fail_point!("fsync-dir", |_| Err(io::Error::other(
        "failpoint: fsync-dir"
    )));
    File::open(dir)?.sync_all()
}

/// Writes `bytes` to `path` atomically: tmp file, fsync, rename, dir fsync.
pub(crate) fn atomic_write(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let dir = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    let tmp = path.with_extension("tmp");
    let mut f = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&tmp)?;
    f.write_all(bytes)?;
    f.sync_all()?;
    drop(f);
    fs::rename(&tmp, path)?;
    fsync_dir(dir)
}

/// Creates `dir` (and parents) and fsyncs every directory it created, plus
/// the parent of the topmost one.
pub(crate) fn create_dir_durable(dir: &Path) -> io::Result<()> {
    if dir.as_os_str().is_empty() || dir.is_dir() {
        return Ok(());
    }
    // "" is the parent of a one-component relative path: the current dir.
    let parent = match dir.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    create_dir_durable(parent)?;
    match fs::create_dir(dir) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => return Ok(()),
        Err(e) => return Err(e),
    }
    fsync_dir(parent)
}

/// Takes an exclusive, non-blocking `flock` on `<dir>/LOCK`. Held while the
/// returned file is open.
pub(crate) fn lock_dir(dir: &Path) -> io::Result<File> {
    let f = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(dir.join("LOCK"))?;
    rustix::fs::flock(&f, FlockOperation::NonBlockingLockExclusive).map_err(|e| {
        if e == rustix::io::Errno::WOULDBLOCK {
            io::Error::new(
                io::ErrorKind::WouldBlock,
                format!("{} is in use by another kivy-time server", dir.display()),
            )
        } else {
            e.into()
        }
    })?;
    Ok(f)
}

/// Marks an empty directory NOCOW when it is on btrfs (files created in it
/// inherit the flag). Returns `Ok(false)` when not on btrfs.
pub(crate) fn set_nocow_if_btrfs(dir: &Path) -> io::Result<bool> {
    let d = File::open(dir)?;
    let st = rustix::fs::fstatfs(&d)?;
    #[allow(clippy::unnecessary_cast, clippy::cast_lossless)] // f_type's width differs by target
    if st.f_type as i64 != BTRFS_SUPER_MAGIC {
        return Ok(false);
    }
    let flags = rustix::fs::ioctl_getflags(&d)?;
    rustix::fs::ioctl_setflags(&d, flags | IFlags::NOCOW)?;
    Ok(true)
}

/// A random u64 (per-file salt).
pub(crate) fn random_u64() -> u64 {
    let mut b = [0u8; 8];
    rustix::rand::getrandom(&mut b, rustix::rand::GetRandomFlags::empty()).expect("getrandom");
    u64::from_le_bytes(b)
}

/// A whole file mapped read-only. Recovery reads WAL segments through this,
/// not `fs::read`: the pages are page cache (reclaimable, not counted as
/// anonymous memory), so startup does not allocate the whole WAL on the heap.
pub(crate) struct Mapped {
    ptr: *mut std::ffi::c_void,
    len: usize,
}

impl Mapped {
    /// Maps `path`. Only for files nothing truncates while mapped: WAL
    /// segments under the data-dir `LOCK` (fixed size, only unlinked/renamed).
    // ponytail: an I/O error on a mapped page is SIGBUS, not an `Err`; a
    // streaming reader if that ever matters (recovery fails either way).
    pub(crate) fn open(path: &Path) -> io::Result<Self> {
        let f = File::open(path)?;
        let len = usize::try_from(f.metadata()?.len()).map_err(io::Error::other)?;
        if len == 0 {
            // mmap refuses length 0 (an interrupted segment preparation).
            return Ok(Self {
                ptr: std::ptr::null_mut(),
                len: 0,
            });
        }
        #[allow(unsafe_code)]
        // SAFETY: a fresh private read-only mapping; the fd may close after.
        let ptr = unsafe {
            rustix::mm::mmap(
                std::ptr::null_mut(),
                len,
                rustix::mm::ProtFlags::READ,
                rustix::mm::MapFlags::PRIVATE,
                &f,
                0,
            )?
        };
        Ok(Self { ptr, len })
    }
}

impl std::ops::Deref for Mapped {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        if self.len == 0 {
            return &[];
        }
        #[allow(unsafe_code)]
        // SAFETY: `ptr..ptr+len` is mapped readable until `drop`, and the
        // file is never truncated while mapped (see `open`).
        unsafe {
            std::slice::from_raw_parts(self.ptr.cast::<u8>(), self.len)
        }
    }
}

impl Drop for Mapped {
    fn drop(&mut self) {
        if self.len != 0 {
            #[allow(unsafe_code)]
            // SAFETY: unmaps exactly what `open` mapped; no slices outlive `self`.
            let _ = unsafe { rustix::mm::munmap(self.ptr, self.len) };
        }
    }
}
