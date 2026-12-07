//! io_uring for the WAL's `pwrite` and `fdatasync` (feature `io-uring`,
//! used when `storage.io_uring = true`).
//!
//! One small ring per thread (the shard writer writes, its flusher syncs).
//! If a ring can't be made (`kernel.io_uring_disabled`, Docker's default
//! seccomp profile, systemd `SystemCallFilter`: EPERM / ENOSYS) or the
//! kernel lacks an opcode, this warns once and every later call returns
//! `None`: the caller uses std I/O.
//!
//! ponytail: no registered buffers or linked write+fsync. The WAL writes and
//! syncs on different threads, and each op waits for its completion, so
//! this saves no syscalls over `pwrite`/`fdatasync`. Batching submissions
//! would be the next step if benchmarks ever favour io_uring.
#![allow(unsafe_code)]

use std::cell::RefCell;
use std::fs::File;
use std::io;
use std::os::fd::AsRawFd;
use std::sync::atomic::{AtomicBool, Ordering};

use io_uring::{IoUring, opcode, squeue, types};

static DISABLED: AtomicBool = AtomicBool::new(false);

thread_local! {
    static RING: RefCell<Option<IoUring>> = const { RefCell::new(None) };
}

fn disable(why: &io::Error) {
    if !DISABLED.swap(true, Ordering::Relaxed) {
        tracing::warn!(error = %why, "io_uring unavailable; the WAL uses std I/O");
    }
}

/// Submits one entry and waits for it. `None`: io_uring is unavailable.
fn run(e: &squeue::Entry) -> Option<io::Result<i32>> {
    if DISABLED.load(Ordering::Relaxed) {
        return None;
    }
    RING.with(|r| {
        let mut r = r.borrow_mut();
        if r.is_none() {
            let made = (|| {
                fail::fail_point!("uring-setup", |_| Err(io::Error::from_raw_os_error(1))); // EPERM
                IoUring::new(8)
            })();
            match made {
                Ok(ring) => *r = Some(ring),
                Err(err) => {
                    disable(&err);
                    return None;
                }
            }
        }
        let ring = r.as_mut().expect("just made");
        // SAFETY: the entry's buffer and fd outlive the op: the caller keeps
        // them borrowed until this function returns, and it returns only
        // once the kernel is done with the entry (completed, or never taken).
        if unsafe { ring.submission().push(e) }.is_err() {
            return Some(Err(io::Error::other("io_uring submission queue full")));
        }
        loop {
            let waited = (|| {
                fail::fail_point!("uring-wait", |v| Err(match v.as_deref() {
                    Some("eintr") => io::Error::from(io::ErrorKind::Interrupted),
                    _ => io::Error::from_raw_os_error(16), // EBUSY
                }));
                ring.submit_and_wait(1)
            })();
            match waited {
                Ok(_) => break,
                // A signal: the entry may already be in flight. Wait again.
                Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
                // The kernel never took the entry: drop the ring with it, so
                // a later call can't submit it after the buffer is gone.
                Err(err) if !ring.submission().is_empty() => {
                    *r = None;
                    return Some(Err(err));
                }
                // The entry is in flight and we can't wait for it: returning
                // (or unwinding) would free a buffer the kernel still uses.
                Err(err) => {
                    tracing::error!(error = %err, "io_uring wait failed with an op in flight; aborting");
                    std::process::abort();
                }
            }
        }
        let res = ring.completion().next().map(|c| c.result())?;
        if res == -libc_enosys() || res == -libc_einval() {
            disable(&io::Error::from_raw_os_error(-res));
            return None;
        }
        Some(Ok(res))
    })
}

const fn libc_enosys() -> i32 {
    38
}

const fn libc_einval() -> i32 {
    22
}

fn result(r: i32) -> io::Result<i32> {
    if r < 0 {
        Err(io::Error::from_raw_os_error(-r))
    } else {
        Ok(r)
    }
}

/// `write_all_at` through io_uring; `None` when unavailable.
pub(crate) fn write_at(f: &File, mut buf: &[u8], mut off: u64) -> Option<io::Result<()>> {
    while !buf.is_empty() {
        let len = u32::try_from(buf.len()).unwrap_or(u32::MAX);
        let e = opcode::Write::new(types::Fd(f.as_raw_fd()), buf.as_ptr(), len)
            .offset(off)
            .build();
        match run(&e)?.and_then(result) {
            Ok(0) => return Some(Err(io::ErrorKind::WriteZero.into())),
            Ok(n) => {
                let n = n.unsigned_abs() as usize;
                buf = &buf[n..];
                off += n as u64;
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Some(Err(e)),
        }
    }
    Some(Ok(()))
}

/// `fdatasync` through io_uring; `None` when unavailable.
pub(crate) fn sync_data(f: &File) -> Option<io::Result<()>> {
    let e = opcode::Fsync::new(types::Fd(f.as_raw_fd()))
        .flags(types::FsyncFlags::DATASYNC)
        .build();
    Some(run(&e)?.and_then(result).map(|_| ()))
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::FileExt;

    fn file(t: &tempfile::TempDir) -> std::fs::File {
        std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(t.path().join("f"))
            .unwrap()
    }

    /// A failed wait never leaves a queued entry behind for a later call to
    /// submit (after its buffer is gone), and an interrupted wait is retried.
    #[cfg(feature = "failpoints")]
    #[test]
    fn failed_waits_leave_nothing_queued() {
        let scenario = fail::FailScenario::setup();
        let t = tempfile::tempdir().unwrap();
        let f = file(&t);
        if super::write_at(&f, b"probe", 0).is_none() {
            eprintln!("io_uring unavailable here");
            return;
        }
        fail::cfg("uring-wait", "1*return(eintr)").unwrap();
        super::write_at(&f, b"after eintr", 0).unwrap().unwrap();
        fail::cfg("uring-wait", "1*return(ebusy)").unwrap();
        let stale = vec![b'X'; 64];
        assert!(super::write_at(&f, &stale, 100).unwrap().is_err());
        drop(stale);
        // The next op runs on a fresh ring: the failed write never lands.
        super::write_at(&f, b"next", 200).unwrap().unwrap();
        let mut back = vec![0; 204];
        f.read_exact_at(&mut back, 0).unwrap();
        assert_eq!(&back[..11], b"after eintr");
        assert!(
            back[100..164].iter().all(|&b| b == 0),
            "failed write landed"
        );
        assert_eq!(&back[200..], b"next");
        scenario.teardown();
    }

    #[test]
    fn writes_and_syncs() {
        let t = tempfile::tempdir().unwrap();
        let f = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(t.path().join("f"))
            .unwrap();
        let data: Vec<u8> = (0..100_000u32).map(|i| (i % 251) as u8).collect();
        match super::write_at(&f, &data, 4096) {
            None => eprintln!("io_uring unavailable here; fallback path"),
            Some(r) => {
                r.unwrap();
                super::sync_data(&f).unwrap().unwrap();
                let mut back = vec![0; data.len()];
                f.read_exact_at(&mut back, 4096).unwrap();
                assert_eq!(back, data);
            }
        }
    }
}
