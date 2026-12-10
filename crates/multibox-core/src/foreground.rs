//! Keeps background trash deletion out of the way of a worktree being made.
//!
//! On APFS, unlinking hundreds of thousands of files holds the volume's
//! metadata locks so often that a clone on the same volume, which needs them
//! for every file it creates, runs several times slower. Lowering the purge's
//! priority does not help: the lock is not scheduled by priority.
//!
//! So a foreground `add` holds a shared lock on a file named after its volume
//! for as long as it runs, and a background purge on that volume checks between
//! batches whether it can take the same lock exclusively. While it cannot, a
//! foreground add is running and the purge sleeps. The locks belong to the
//! operating system: a process that exits or crashes drops its lock, so a
//! purge can never be left waiting on a lease nobody holds. A foreground add
//! never waits for a purge, and purges run with `--wait` never check.

use sha2::{Digest, Sha256};
use std::fs::{File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

/// A directory every process of this user sees the same way. `TMPDIR` is not:
/// agents and sandboxes often give each task its own, and processes that look
/// for each other's locks in different places never find them. Falls back to
/// `TMPDIR` where the shared one cannot be used.
fn lock_dir() -> PathBuf {
    static DIR: OnceLock<PathBuf> = OnceLock::new();
    DIR.get_or_init(|| shared_lock_dir().unwrap_or_else(std::env::temp_dir))
        .clone()
}

/// `/tmp/multibox-u<uid>`, private to this user. Everyone can write to `/tmp`,
/// so the directory is only used if it is a real directory this user owns that
/// nobody else can enter, and only if files can actually be made in it.
#[cfg(unix)]
fn shared_lock_dir() -> Option<PathBuf> {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt};
    let uid = unsafe { libc::geteuid() };
    let dir = PathBuf::from(format!("/tmp/multibox-u{uid}"));
    match std::fs::DirBuilder::new().mode(0o700).create(&dir) {
        Ok(()) => {}
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
        Err(_) => return None,
    }
    let meta = std::fs::symlink_metadata(&dir).ok()?;
    if !meta.is_dir() || meta.uid() != uid || meta.mode() & 0o077 != 0 {
        return None;
    }
    open_lock(&dir.join("writable.lock")).ok()?;
    Some(dir)
}

#[cfg(windows)]
fn shared_lock_dir() -> Option<PathBuf> {
    let temp = PathBuf::from(std::env::var_os("LOCALAPPDATA")?).join("Temp");
    open_lock(&temp.join("multibox-writable.lock")).ok()?;
    Some(temp)
}

#[cfg(not(any(unix, windows)))]
fn shared_lock_dir() -> Option<PathBuf> {
    None
}

/// Lock file for `kind` and `key`, outside any worktree so it never clutters
/// one, and named per user in case it ends up in a directory users share.
pub(crate) fn lock_file_path(kind: &str, key: &str) -> PathBuf {
    let digest = Sha256::digest(key.as_bytes());
    let mut hex = String::with_capacity(16);
    for byte in &digest[..8] {
        use std::fmt::Write;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    #[cfg(unix)]
    let name = {
        let uid = unsafe { libc::geteuid() };
        format!("multibox-purge-{kind}-u{uid}-{hex}.lock")
    };
    #[cfg(not(unix))]
    let name = format!("multibox-purge-{kind}-{hex}.lock");
    lock_dir().join(name)
}

/// Names the volume holding `path`, which need not exist yet.
pub(crate) fn volume_key(path: &Path) -> String {
    multibox_clone::volume_at(path)
        .map(|volume| volume.root)
        .unwrap_or_else(|_| "default".to_owned())
}

/// Opens or makes a lock file. A link in its place is refused, never followed.
pub(crate) fn open_lock(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW);
    }
    options.open(path)
}

/// Takes a lock on `file` without waiting. `Ok(false)` when someone else holds
/// a conflicting one.
#[cfg(unix)]
fn try_lock(file: &File, exclusive: bool) -> io::Result<bool> {
    use std::os::fd::AsRawFd;
    let mode = if exclusive {
        libc::LOCK_EX
    } else {
        libc::LOCK_SH
    };
    loop {
        if unsafe { libc::flock(file.as_raw_fd(), mode | libc::LOCK_NB) } == 0 {
            return Ok(true);
        }
        let err = io::Error::last_os_error();
        match err.kind() {
            io::ErrorKind::Interrupted => continue,
            io::ErrorKind::WouldBlock => return Ok(false),
            _ => return Err(err),
        }
    }
}

#[cfg(unix)]
fn unlock(file: &File) {
    use std::os::fd::AsRawFd;
    unsafe {
        libc::flock(file.as_raw_fd(), libc::LOCK_UN);
    }
}

#[cfg(windows)]
fn try_lock(file: &File, exclusive: bool) -> io::Result<bool> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        LOCKFILE_EXCLUSIVE_LOCK, LOCKFILE_FAIL_IMMEDIATELY, LockFileEx,
    };
    use windows_sys::Win32::System::IO::OVERLAPPED;
    const ERROR_LOCK_VIOLATION: i32 = 33;
    let mut flags = LOCKFILE_FAIL_IMMEDIATELY;
    if exclusive {
        flags |= LOCKFILE_EXCLUSIVE_LOCK;
    }
    let mut overlapped: OVERLAPPED = unsafe { std::mem::zeroed() };
    let locked = unsafe { LockFileEx(file.as_raw_handle(), flags, 0, 1, 0, &mut overlapped) };
    if locked != 0 {
        return Ok(true);
    }
    let err = io::Error::last_os_error();
    if err.raw_os_error() == Some(ERROR_LOCK_VIOLATION) {
        Ok(false)
    } else {
        Err(err)
    }
}

#[cfg(windows)]
fn unlock(file: &File) {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::UnlockFileEx;
    use windows_sys::Win32::System::IO::OVERLAPPED;
    let mut overlapped: OVERLAPPED = unsafe { std::mem::zeroed() };
    unsafe {
        UnlockFileEx(file.as_raw_handle(), 0, 1, 0, &mut overlapped);
    }
}

fn lease_path(volume: &str) -> PathBuf {
    lock_file_path("fg", volume)
}

/// Marks volumes as busy with foreground work until dropped. Several leases on
/// one volume coexist.
pub(crate) struct ForegroundLease {
    _held: Vec<File>,
}

impl ForegroundLease {
    /// A purge holds its probe for an instant, so a few tries always get
    /// through; if they do not, the add goes ahead without a lease rather than
    /// wait on background work.
    const ATTEMPTS: usize = 20;

    pub(crate) fn acquire(paths: &[&Path]) -> ForegroundLease {
        let mut locks: Vec<PathBuf> = paths
            .iter()
            .map(|path| lease_path(&volume_key(path)))
            .collect();
        locks.sort();
        locks.dedup();
        ForegroundLease::hold(&locks)
    }

    fn hold(locks: &[PathBuf]) -> ForegroundLease {
        let held = locks
            .iter()
            .filter_map(|lock| {
                let file = open_lock(lock).ok()?;
                for _ in 0..Self::ATTEMPTS {
                    match try_lock(&file, false) {
                        Ok(true) => return Some(file),
                        Ok(false) => std::thread::sleep(Duration::from_millis(2)),
                        Err(_) => return None,
                    }
                }
                None
            })
            .collect();
        ForegroundLease { _held: held }
    }
}

/// How often a purge checks for foreground work, in calls to
/// [`PurgeGate::pause_while_busy`]: one per entry walked or removed.
const CHECK_EVERY: usize = 128;
const FIRST_PAUSE: Duration = Duration::from_millis(50);
const LONGEST_PAUSE: Duration = Duration::from_secs(1);
/// How long one purge steps aside in all. A suspended or hung add, or adds
/// run back to back, must not keep trash on the disk forever.
const MOST_YIELDED: Duration = Duration::from_secs(30 * 60);

/// The background purge's side of [`ForegroundLease`].
pub(crate) struct PurgeGate {
    file: Option<Mutex<File>>,
    calls: AtomicUsize,
    /// Milliseconds spent waiting so far, by all threads together.
    yielded_ms: AtomicU64,
    budget: Duration,
}

impl PurgeGate {
    /// A gate for purging on the volume holding `path`. If its lock file cannot
    /// be opened, the gate never closes: deleting slowly beats not deleting.
    pub(crate) fn for_volume_of(path: &Path) -> PurgeGate {
        PurgeGate::at(&lease_path(&volume_key(path)))
    }

    fn at(lock: &Path) -> PurgeGate {
        PurgeGate {
            file: open_lock(lock).ok().map(Mutex::new),
            calls: AtomicUsize::new(0),
            yielded_ms: AtomicU64::new(0),
            budget: MOST_YIELDED,
        }
    }

    /// Whether a foreground add holds a lease on this volume right now.
    fn busy(&self) -> bool {
        let Some(file) = &self.file else {
            return false;
        };
        // One probe at a time: two threads of this process taking the
        // exclusive lock at once would each take the other for a foreground add.
        let file = file.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        match try_lock(&file, true) {
            Ok(true) => {
                unlock(&file);
                false
            }
            Ok(false) => true,
            Err(_) => false,
        }
    }

    /// Sleeps for as long as a foreground add runs on this volume, until
    /// this purge has waited [`MOST_YIELDED`] in all.
    pub(crate) fn wait_while_busy(&self) {
        let mut pause = FIRST_PAUSE;
        while self.yielded() < self.budget && self.busy() {
            std::thread::sleep(pause);
            self.yielded_ms
                .fetch_add(pause.as_millis() as u64, Ordering::Relaxed);
            pause = (pause * 2).min(LONGEST_PAUSE);
        }
    }

    fn yielded(&self) -> Duration {
        Duration::from_millis(self.yielded_ms.load(Ordering::Relaxed))
    }

    /// Called between pieces of work; checks every [`CHECK_EVERY`] calls, so
    /// it costs next to nothing while no foreground add runs.
    pub(crate) fn pause_while_busy(&self) {
        if self.calls.fetch_add(1, Ordering::Relaxed) % CHECK_EVERY == 0 {
            self.wait_while_busy();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;
    use std::time::Instant;

    /// A lock of its own, so neither other tests nor a real add on this
    /// machine can touch it.
    fn private_lock(temp: &tempfile::TempDir) -> PathBuf {
        temp.path().join("fg.lock")
    }

    #[test]
    fn leases_share_a_volume_and_a_gate_sees_them() {
        let temp = tempfile::tempdir().unwrap();
        let lock = private_lock(&temp);
        let gate = PurgeGate::at(&lock);
        assert!(!gate.busy());
        let first = ForegroundLease::hold(std::slice::from_ref(&lock));
        let second = ForegroundLease::hold(std::slice::from_ref(&lock));
        assert_eq!(first._held.len(), 1);
        assert_eq!(second._held.len(), 1, "concurrent adds both get a lease");
        assert!(gate.busy());
        drop(first);
        assert!(gate.busy(), "the other add still runs");
        drop(second);
        assert!(released(&gate));
    }

    /// Whether the gate opens soon. A process forking a child, as other tests
    /// do to run git, briefly gives it a copy of every descriptor, a lease
    /// included, until the child execs and the copy closes.
    fn released(gate: &PurgeGate) -> bool {
        let deadline = Instant::now() + Duration::from_secs(5);
        while gate.busy() {
            if Instant::now() > deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        true
    }

    #[test]
    fn one_lease_per_volume() {
        let temp = tempfile::tempdir().unwrap();
        let lease = ForegroundLease::acquire(&[temp.path(), &temp.path().join("not-yet/made")]);
        assert_eq!(lease._held.len(), 1);
    }

    #[test]
    fn a_gate_waits_until_the_lease_is_gone() {
        let temp = tempfile::tempdir().unwrap();
        let lock = private_lock(&temp);
        let lease = ForegroundLease::hold(std::slice::from_ref(&lock));
        let gate = Arc::new(PurgeGate::at(&lock));
        let done = Arc::new(AtomicBool::new(false));
        let waiter = {
            let (gate, done) = (gate.clone(), done.clone());
            std::thread::spawn(move || {
                gate.wait_while_busy();
                done.store(true, Ordering::SeqCst);
            })
        };
        std::thread::sleep(Duration::from_millis(200));
        assert!(
            !done.load(Ordering::SeqCst),
            "must pause while the add runs"
        );
        let released = Instant::now();
        drop(lease);
        waiter.join().unwrap();
        assert!(done.load(Ordering::SeqCst));
        assert!(released.elapsed() < Duration::from_secs(3));
    }

    #[test]
    fn concurrent_probes_of_one_purge_do_not_mistake_each_other_for_an_add() {
        let temp = tempfile::tempdir().unwrap();
        let gate = PurgeGate::at(&private_lock(&temp));
        std::thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(|| {
                    for _ in 0..200 {
                        assert!(!gate.busy());
                    }
                });
            }
        });
    }

    /// Runs as a child of [`a_lease_dies_with_its_process`]; does nothing in a
    /// normal test run.
    #[test]
    fn lease_holding_child() {
        let Some(lock) = std::env::var_os("MULTIBOX_TEST_HOLD_LEASE") else {
            return;
        };
        let lease = ForegroundLease::hold(&[PathBuf::from(lock)]);
        assert_eq!(lease._held.len(), 1);
        println!("lease held");
        std::thread::sleep(Duration::from_secs(120));
    }

    /// A crashed add must not leave purges waiting forever.
    #[test]
    fn a_lease_dies_with_its_process() {
        use std::io::{BufRead, BufReader};
        use std::process::{Command, Stdio};
        let temp = tempfile::tempdir().unwrap();
        let lock = private_lock(&temp);
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "foreground::tests::lease_holding_child",
                "--nocapture",
                "--test-threads=1",
            ])
            .env("MULTIBOX_TEST_HOLD_LEASE", &lock)
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let stdout = child.stdout.take().unwrap();
        let held = BufReader::new(stdout)
            .lines()
            .map_while(Result::ok)
            .any(|line| line.contains("lease held"));
        assert!(held, "the child never took its lease");
        let gate = PurgeGate::at(&lock);
        assert!(gate.busy());
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(released(&gate), "the lease outlived its process");
    }

    #[test]
    fn a_purge_stops_waiting_once_it_has_waited_long_enough() {
        let temp = tempfile::tempdir().unwrap();
        let lock = private_lock(&temp);
        let _lease = ForegroundLease::hold(std::slice::from_ref(&lock));
        let mut gate = PurgeGate::at(&lock);
        gate.budget = Duration::from_millis(300);
        let started = Instant::now();
        gate.wait_while_busy();
        assert!(gate.busy(), "the add still runs");
        assert!(started.elapsed() < Duration::from_secs(5));
        // Once spent, the budget is not renewed.
        let again = Instant::now();
        gate.wait_while_busy();
        assert!(again.elapsed() < Duration::from_millis(100));
    }

    #[cfg(unix)]
    #[test]
    fn a_lock_file_link_is_refused() {
        let temp = tempfile::tempdir().unwrap();
        let target = temp.path().join("elsewhere");
        let link = temp.path().join("fg.lock");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert!(open_lock(&link).is_err());
        assert!(!target.exists());
    }

    #[test]
    fn locks_live_in_one_place_for_every_task() {
        let path = lock_file_path("fg", "/Volumes/Data");
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let uid = unsafe { libc::geteuid() };
            let dir = path.parent().unwrap();
            assert_eq!(dir, Path::new(&format!("/tmp/multibox-u{uid}")));
            let meta = std::fs::symlink_metadata(dir).unwrap();
            assert_eq!(meta.mode() & 0o077, 0, "private to its user");
        }
        assert_eq!(path, lock_file_path("fg", "/Volumes/Data"));
        assert_ne!(path, lock_file_path("vol", "/Volumes/Data"));
    }
}
