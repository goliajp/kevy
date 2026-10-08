//! A log whose file stops taking bytes partway through a write, as a full
//! disk or a file-size limit does, and later takes them again. Every record
//! appended lands exactly once, in order: none is lost with the write that
//! failed, none is written twice by the retry, and no torn record is left
//! in the middle of the file.
//!
//! Each test runs in a child copy of this binary, because the file-size
//! limit, and the SIGXFSZ the kernel sends with each refused write, apply
//! to the whole process.

#![cfg(unix)]
#![allow(clippy::unwrap_used)]

use kevy_persist::{Aof, Argv, Fsync, replay_aof};

const CHILD: &str = "KEVY_PERSIST_FULL_DISK_CHILD";
const NO_LIMIT: u64 = if cfg!(target_os = "linux") { u64::MAX } else { i64::MAX as u64 };

fn in_child(test: &str, body: impl FnOnce()) {
    if std::env::var(CHILD).as_deref() == Ok(test) {
        body();
        return;
    }
    let out = std::process::Command::new(std::env::current_exe().unwrap())
        .args([test, "--exact", "--test-threads=1"])
        .env(CHILD, test)
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "{stdout}{}", String::from_utf8_lossy(&out.stderr));
    assert!(stdout.contains("1 passed"), "the child ran no test: {stdout}");
}

/// Files this process writes may grow to `bytes`, and a write past that
/// fails instead of killing the process.
fn limit_file_size(bytes: u64) {
    extern "C" fn ignore(_: std::ffi::c_int) {}
    kevy_sys::install_signal_handler(kevy_sys::SIGXFSZ, ignore);
    #[repr(C)]
    struct Rlimit {
        cur: u64,
        max: u64,
    }
    const RLIMIT_FSIZE: i32 = 1;
    let lim = Rlimit { cur: bytes, max: NO_LIMIT };
    // SAFETY: `lim` lives on this frame for the call, which only reads it.
    let rc = unsafe { kevy_sys::os::setrlimit(RLIMIT_FSIZE, (&raw const lim).cast()) };
    assert_eq!(rc, 0, "{}", std::io::Error::last_os_error());
}

fn set(i: usize, size: usize) -> Argv {
    Argv::from(vec![
        b"SET".to_vec(),
        format!("k{i}").into_bytes(),
        vec![b'a' + (i % 26) as u8; size],
    ])
}

fn words(a: &Argv) -> Vec<Vec<u8>> {
    (0..a.len()).map(|i| a[i].to_vec()).collect()
}

fn assert_holds_exactly(path: &std::path::Path, appended: &[Argv]) {
    let mut got = Vec::new();
    replay_aof(path, |a| got.push(words(&a))).unwrap();
    let want: Vec<_> = appended.iter().map(words).collect();
    assert_eq!(got.len(), want.len(), "records replayed");
    assert!(got == want, "the log holds other records than were appended");
}

fn log_path(dir: &kevy_tmpdir::TmpDir) -> std::path::PathBuf {
    dir.path().join("aof-0.aof")
}

#[test]
fn a_log_written_straight_to_its_file_keeps_what_the_file_refused() {
    in_child("a_log_written_straight_to_its_file_keeps_what_the_file_refused", || {
        let dir = kevy_tmpdir::TmpDir::new("full-disk-direct");
        let mut log = Aof::open(&log_path(&dir), Fsync::No).unwrap();
        let start = std::fs::metadata(log_path(&dir)).unwrap().len();
        limit_file_size(start + 3000);
        let mut appended: Vec<Argv> = (0..10).map(|i| set(i, 1000)).collect();
        for a in &appended {
            log.append(a).unwrap();
        }
        assert!(log.tick().is_err(), "the buffer outgrows the limit on the way out");
        // larger than the write buffer: goes for the file straight away
        appended.push(set(10, 300 * 1024));
        assert!(log.append(&appended[10]).is_err());
        limit_file_size(NO_LIMIT);
        appended.push(set(11, 10));
        log.append(&appended[11]).unwrap();
        log.sync_now().unwrap();
        drop(log);
        assert_holds_exactly(&log_path(&dir), &appended);
    });
}

#[test]
fn a_queued_log_puts_back_what_the_file_refused() {
    in_child("a_queued_log_puts_back_what_the_file_refused", || {
        let dir = kevy_tmpdir::TmpDir::new("full-disk-queued");
        let mut log = Aof::open(&log_path(&dir), Fsync::EverySec).unwrap();
        log.enable_queued_appends();
        let start = std::fs::metadata(log_path(&dir)).unwrap().len();
        limit_file_size(start + 3000);
        let appended: Vec<Argv> = (0..10).map(|i| set(i, 1000)).collect();
        for a in &appended {
            log.append(a).unwrap();
        }
        assert!(log.sync_now().is_err());
        assert!(!log.queued_is_empty(), "the refused bytes are queued again");
        limit_file_size(NO_LIMIT);
        log.sync_now().unwrap();
        drop(log);
        assert_holds_exactly(&log_path(&dir), &appended);
    });
}

#[test]
fn a_staged_log_does_not_keep_a_drain_that_failed() {
    in_child("a_staged_log_does_not_keep_a_drain_that_failed", || {
        let dir = kevy_tmpdir::TmpDir::new("full-disk-staged");
        let mut log = Aof::open(&log_path(&dir), Fsync::EverySec).unwrap();
        let ring = dir.path().join("stage-0");
        log.open_stage(&ring, 64 * 1024, |_| {}).unwrap();
        let start = std::fs::metadata(log_path(&dir)).unwrap().len();
        limit_file_size(start + 3000);
        let appended: Vec<Argv> = (0..10).map(|i| set(i, 1000)).collect();
        for a in &appended {
            log.append(a).unwrap();
        }
        assert!(log.tick().is_err(), "the drain outgrows the limit");
        limit_file_size(NO_LIMIT);
        log.sync_now().unwrap();
        drop(log);
        assert_holds_exactly(&log_path(&dir), &appended);
    });
}
