use crate::adapter;
use crate::foreground::{PurgeGate, lock_file_path, volume_key};
use crate::git::{self, Repo, worktrees};
use crate::index::Index;
use crate::{Error, Result};
use std::collections::HashSet;
#[cfg(windows)]
use std::fs::OpenOptions;
use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const TRASH_PREFIX: &str = ".multibox-trash-";

/// Background trash deletion runs while the user and foreground clones are
/// active. On macOS APFS a volume-wide metadata lock serialises unlinks, so
/// capping a background worker to 2 threads avoids starving VFS callers.
#[cfg(target_os = "macos")]
const BACKGROUND_PURGE_THREADS: usize = 2;
#[cfg(not(target_os = "macos"))]
const BACKGROUND_PURGE_THREADS: usize = 4;

#[derive(Debug, Default, Clone)]
pub struct RemoveOptions {
    pub path: String,
    /// Number of `--force` flags, with the same meaning as in `git worktree remove`.
    pub force: u8,
    /// Directory the removal was asked from. A Cindy session asking from
    /// inside its own worktree may remove it despite its runtime lease.
    pub requested_from: Option<PathBuf>,
    /// Leases of the session that asked for this removal and handed it over
    /// to finish once its command had exited; see [`Handover`].
    pub handed_over: Vec<PathBuf>,
}

#[derive(Debug)]
pub struct RemoveOutcome {
    pub path: PathBuf,
    /// Directory still being deleted, when removal was deferred.
    pub trash: Option<PathBuf>,
    /// Set when nothing was removed yet: see [`Handover`].
    pub handover: Option<Handover>,
}

/// A session asked to remove its own worktree, but a command it runs there,
/// typically the `git` that started multibox, keeps the directory from moving
/// on Windows. Run [`remove_handed_over`] from `main` once that command exits.
#[derive(Debug, Clone)]
pub struct Handover {
    /// The main worktree, a directory outside the one being removed.
    pub main: PathBuf,
    /// The asking session's leases, to stay waived without it.
    pub leases: Vec<PathBuf>,
}

/// How long a handed-over removal waits for the asking command to exit.
const HANDOVER_PATIENCE: Duration = Duration::from_secs(60);
const HANDOVER_RETRY: Duration = Duration::from_millis(200);

pub(crate) fn same_path(a: &Path, b: &Path) -> bool {
    match (fs::canonicalize(a), fs::canonicalize(b)) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

/// The repository of a directory git lists as a worktree.
///
/// `git rev-parse` walks up from a directory without a `.git`, so a worktree
/// whose `.git` is gone, typically while another tool is deleting it, reads as
/// whatever repository contains it. For a worktree kept inside the main one,
/// such as `.cindy-worktrees/feat`, that is the main worktree, whose editor
/// and changes would then be reported as this worktree's.
pub(crate) fn discover_worktree(dir: &Path, shown: &str) -> Result<Repo> {
    let repo = Repo::discover(dir)?;
    if !same_path(&repo.worktree, dir) {
        return Err(Error::new(format!(
            "'{shown}' has lost its .git, so git no longer sees a working tree there; \
             if no other tool is deleting it, check what is left in it, \
             then delete it and run `git worktree prune`"
        )));
    }
    Ok(repo)
}

pub(crate) fn refuse_if_unity_in_use(repo: &Repo, force_editor: bool) -> Result<()> {
    let Ok(index) = Index::read(&repo.index_path(), repo.hash_len) else {
        return Ok(());
    };
    let tracked: Vec<&str> = index.entries.iter().map(|e| e.path.as_str()).collect();
    for project in adapter::detect(&repo.worktree, &tracked) {
        if !force_editor && adapter::running_editor(&repo.worktree, &project).is_some() {
            return Err(Error::new(format!(
                "a {} editor has {} open; close it or use --force",
                project.engine,
                repo.worktree.join(&project.root).display()
            )));
        }
        if adapter::unity_datastore_in_use(&repo.worktree, &project) {
            return Err(Error::new(format!(
                "Unity DataStore still has its database open in {}; close Unity and retry after DataStore exits",
                repo.worktree.join(&project.root).display()
            )));
        }
    }
    Ok(())
}

fn trash_path(target: &Path) -> Option<PathBuf> {
    let parent = target.parent()?;
    let name = target.file_name()?.to_string_lossy();
    Some(parent.join(format!("{TRASH_PREFIX}{name}-{}", std::process::id())))
}

/// Moves the worktree aside and leaves a stub for `git worktree remove`, so git
/// still performs its own bookkeeping while the expensive delete happens later.
fn detach_contents(target: &Path, trash: &Path) -> std::io::Result<()> {
    fs::rename(target, trash)?;
    let stub =
        fs::create_dir(target).and_then(|()| fs::copy(trash.join(".git"), target.join(".git")));
    if let Err(err) = stub {
        let _ = fs::remove_dir_all(target);
        fs::rename(trash, target)?;
        return Err(err);
    }
    Ok(())
}

/// Whether moving a directory failed because a program has something open in
/// it, which on Windows includes a process whose working directory is there.
fn held_open(err: &io::Error) -> bool {
    const ERROR_ACCESS_DENIED: i32 = 5;
    const ERROR_SHARING_VIOLATION: i32 = 32;
    cfg!(windows)
        && matches!(
            err.raw_os_error(),
            Some(ERROR_ACCESS_DENIED | ERROR_SHARING_VIOLATION)
        )
}

/// Removes a linked worktree with the semantics of `git worktree remove`:
/// a dirty or locked worktree needs `--force`, the main worktree is refused.
/// A Cindy runtime lease prevents removal, including with `--force`, unless
/// its owner has exited and stopped refreshing it, or the session holding it
/// asks from inside the worktree. Past such a lease the worktree is only ever
/// moved aside as a whole, so nothing is deleted while a program has it open.
///
/// Returns right after detaching the contents. The caller decides how to run
/// [`purge_trash`] on [`RemoveOutcome::trash`], typically in a background process.
pub fn remove(cwd: &Path, options: &RemoveOptions) -> Result<RemoveOutcome> {
    let target = cwd.join(&options.path);
    let list = worktrees(cwd)?;
    let position = list
        .iter()
        .position(|info| same_path(&info.path, &target))
        .ok_or_else(|| Error::new(format!("'{}' is not a working tree", options.path)))?;
    if position == 0 {
        return Err(Error::new(format!(
            "'{}' is a main working tree",
            options.path
        )));
    }
    let info = &list[position];
    let target = info.path.clone();
    let force_required = if info.locked { 2 } else { 0 };
    if options.force < force_required {
        return Err(Error::new(format!(
            "'{}' is locked; use 'remove -f -f' to override",
            options.path
        )));
    }

    let repo = discover_worktree(&target, &options.path)?;
    if options.force == 0 {
        let dirty = git::output(
            &target,
            &["status", "--porcelain", "--ignore-submodules=none"],
        )?;
        if !dirty.is_empty() {
            return Err(Error::new(format!(
                "'{}' contains modified or untracked files, use --force to delete it",
                options.path
            )));
        }
    }

    let flags: Vec<&str> =
        std::iter::repeat_n("--force", usize::from(options.force.max(1))).collect();
    let target_text = target.to_string_lossy().into_owned();
    let mut args = vec!["worktree", "remove"];
    args.extend(&flags);
    args.push(&target_text);

    // Submodules need git's own checks, and the fast path cannot help anyway.
    let has_submodules = repo.git_dir.join("modules").exists();
    let trash = trash_path(&target).filter(|_| !has_submodules);
    // Re-read runtime evidence immediately before changing the directory. This
    // also applies to --force: it only authorizes discarding local changes.
    let occupancy = crate::cindy::occupancy(
        &target,
        options.requested_from.as_deref(),
        &options.handed_over,
    )?;
    crate::cindy::refuse_active(&target, &occupancy)?;
    refuse_if_unity_in_use(&repo, options.force > 0)?;
    if occupancy.waived() {
        let main = list[0].path.clone();
        return remove_whole(&target, &main, trash.as_deref(), &args, occupancy.requester);
    }
    if let Some(trash) = &trash {
        if detach_contents(&target, trash).is_ok() {
            if let Err(err) = git::quiet(cwd, &args) {
                let _ = fs::remove_dir_all(&target);
                fs::rename(trash, &target)?;
                return Err(err);
            }
            return Ok(RemoveOutcome {
                path: target,
                trash: Some(trash.clone()),
                handover: None,
            });
        }
    }

    // Something inside is held open, or the fast path does not apply.
    crate::cindy::refuse_if_in_use(&target)?;
    refuse_if_unity_in_use(&repo, options.force > 0)?;
    git::quiet(cwd, &args)?;
    Ok(RemoveOutcome {
        path: target,
        trash: None,
        handover: None,
    })
}

/// Removes a worktree whose lease was waived, all at once or not at all: the
/// lease no longer says whether a program still works in it, and `git worktree
/// remove` would delete file by file around anything held open.
fn remove_whole(
    target: &Path,
    main: &Path,
    trash: Option<&Path>,
    args: &[&str],
    requester: Vec<PathBuf>,
) -> Result<RemoveOutcome> {
    let trash = trash.ok_or_else(|| {
        Error::new(format!(
            "{} has submodules, which only git can remove; stop the Cindy session using it first",
            target.display()
        ))
    })?;
    // Asked from inside, this process must not be what holds the worktree.
    if std::env::current_dir().is_ok_and(|dir| crate::cindy::inside(&dir, target)) {
        std::env::set_current_dir(main)?;
    }
    if let Err(err) = detach_contents(target, trash) {
        if held_open(&err) && !requester.is_empty() {
            return Ok(RemoveOutcome {
                path: target.to_path_buf(),
                trash: None,
                handover: Some(Handover {
                    main: main.to_path_buf(),
                    leases: requester,
                }),
            });
        }
        return Err(Error::new(format!(
            "cannot move {} aside ({err}); a program may still have files open there, so nothing was removed",
            target.display()
        )));
    }
    if let Err(err) = git::quiet(main, args) {
        let _ = fs::remove_dir_all(target);
        fs::rename(trash, target)?;
        return Err(err);
    }
    Ok(RemoveOutcome {
        path: target.to_path_buf(),
        trash: Some(trash.to_path_buf()),
        handover: None,
    })
}

/// Finishes a removal handed over by [`remove`]: retries from the main
/// worktree until the command that asked for it has exited. Every check runs
/// again on each attempt; if the worktree stays held open past a minute, it is
/// left as it was.
pub fn remove_handed_over(main: &Path, options: &RemoveOptions) -> Result<RemoveOutcome> {
    let deadline = Instant::now() + HANDOVER_PATIENCE;
    loop {
        let outcome = remove(main, options)?;
        if outcome.handover.is_none() || Instant::now() >= deadline {
            return Ok(outcome);
        }
        std::thread::sleep(HANDOVER_RETRY);
    }
}

/// Deletes a directory created by [`remove`]. Any other path is refused, so a
/// bad argument can never turn into deleting something else.
pub fn purge_trash(path: &Path) -> Result<multibox_clone::PurgeReport> {
    purge_trash_with_threads(path, None, None)
}

fn validate_trash_name(path: &Path) -> Result<String> {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .filter(|name| name.starts_with(TRASH_PREFIX))
        .ok_or_else(|| {
            Error::new(format!(
                "refusing to purge {}: not a multibox trash directory",
                path.display()
            ))
        })
}

fn purge_trash_with_threads(
    path: &Path,
    threads: Option<usize>,
    gate: Option<&PurgeGate>,
) -> Result<multibox_clone::PurgeReport> {
    let name = validate_trash_name(path)?;
    let Some(claimed) = claim(path, &name)? else {
        return Ok(multibox_clone::PurgeReport::default());
    };
    Ok(match gate {
        Some(gate) => multibox_clone::purge_paced(&claimed, threads, &|| gate.pause_while_busy())?,
        None => multibox_clone::purge(&claimed, threads)?,
    })
}

/// Lowers the current process's CPU and disk I/O priority so a detached
/// background `__purge` process yields to interactive work and foreground
/// worktree clones. Only call this from a dedicated background worker process,
/// never from an interactive CLI or UI process.
pub fn lower_background_priority() {
    #[cfg(target_os = "macos")]
    {
        unsafe extern "C" {
            fn setiopolicy_np(
                iotype: libc::c_int,
                scope: libc::c_int,
                policy: libc::c_int,
            ) -> libc::c_int;
        }
        const IOPOL_TYPE_DISK: libc::c_int = 0;
        const IOPOL_SCOPE_PROCESS: libc::c_int = 0;
        const IOPOL_THROTTLE: libc::c_int = 3;
        unsafe {
            libc::setpriority(libc::PRIO_PROCESS, 0, 19);
            setiopolicy_np(IOPOL_TYPE_DISK, IOPOL_SCOPE_PROCESS, IOPOL_THROTTLE);
        }
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        unsafe {
            libc::setpriority(libc::PRIO_PROCESS, 0, 19);
        }
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::Threading::{
            BELOW_NORMAL_PRIORITY_CLASS, GetCurrentProcess, PROCESS_MODE_BACKGROUND_BEGIN,
            SetPriorityClass,
        };
        unsafe {
            let process = GetCurrentProcess();
            if SetPriorityClass(process, PROCESS_MODE_BACKGROUND_BEGIN) == 0 {
                SetPriorityClass(process, BELOW_NORMAL_PRIORITY_CLASS);
            }
        }
    }
}

/// Cross-process lock file held in the OS temp directory so lock files never
/// clutter worktree parents and the kernel releases locks automatically if a
/// worker crashes.
struct LockFile {
    _file: File,
}

impl LockFile {
    #[cfg(unix)]
    fn open(path: &Path) -> io::Result<File> {
        crate::foreground::open_lock(path)
    }

    #[cfg(unix)]
    fn try_acquire(path: &Path) -> io::Result<Option<Self>> {
        use std::os::fd::AsRawFd;
        let file = Self::open(path)?;
        loop {
            let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
            if rc == 0 {
                return Ok(Some(Self { _file: file }));
            }
            let err = io::Error::last_os_error();
            match err.kind() {
                io::ErrorKind::Interrupted => continue,
                io::ErrorKind::WouldBlock => return Ok(None),
                _ => return Err(err),
            }
        }
    }

    #[cfg(unix)]
    fn acquire_blocking(path: &Path) -> io::Result<Self> {
        use std::os::fd::AsRawFd;
        let file = Self::open(path)?;
        loop {
            let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) };
            if rc == 0 {
                return Ok(Self { _file: file });
            }
            let err = io::Error::last_os_error();
            if err.kind() != io::ErrorKind::Interrupted {
                return Err(err);
            }
        }
    }

    #[cfg(windows)]
    fn try_acquire(path: &Path) -> io::Result<Option<Self>> {
        use std::os::windows::fs::OpenOptionsExt;
        const ERROR_SHARING_VIOLATION: i32 = 32;
        const ERROR_LOCK_VIOLATION: i32 = 33;
        match OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .share_mode(0)
            .open(path)
        {
            Ok(file) => Ok(Some(Self { _file: file })),
            Err(err)
                if matches!(
                    err.raw_os_error(),
                    Some(ERROR_SHARING_VIOLATION | ERROR_LOCK_VIOLATION)
                ) =>
            {
                Ok(None)
            }
            Err(err) => Err(err),
        }
    }

    #[cfg(windows)]
    fn acquire_blocking(path: &Path) -> io::Result<Self> {
        loop {
            if let Some(lock) = Self::try_acquire(path)? {
                return Ok(lock);
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
    }
}

fn trash_base_name(name: &str) -> &str {
    name.split_once(CLAIM_MARK).map_or(name, |(base, _)| base)
}

fn is_claimed_by_other_live_process(name: &str) -> bool {
    let own = std::process::id();
    let Some((_, owner)) = name.split_once(CLAIM_MARK) else {
        return false;
    };
    matches!(owner.parse::<u32>(), Ok(pid) if pid != own && adapter::process_alive(pid))
}

fn list_claimable_trash(parent: &Path, attempted: &HashSet<String>) -> Vec<(String, PathBuf)> {
    let Ok(entries) = fs::read_dir(parent) else {
        return Vec::new();
    };
    let mut found = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.starts_with(TRASH_PREFIX) {
            continue;
        }
        if is_claimed_by_other_live_process(&name) {
            continue;
        }
        let base = trash_base_name(&name).to_owned();
        if attempted.contains(&base) {
            continue;
        }
        found.push((base, entry.path()));
    }
    found.sort_by(|a, b| a.0.cmp(&b.0));
    found
}

/// Background worker drain routine for `git-multibox __purge <trash>`:
///
/// 1. Validates `<trash>` is a multibox trash path (refusing arbitrary paths).
/// 2. Deduplicates per parent directory with a non-blocking lock: if another
///    background worker is already draining this directory, exits immediately.
/// 3. Serialises actual unlinks per volume with a blocking lock and drains all
///    claimable trash directories in the parent one at a time using capped
///    concurrency, double-checking after releasing the directory lock so newly
///    renamed trash is never missed.
///
/// Between batches the worker steps aside while a foreground `add` runs on
/// the same volume; see [`crate::foreground`].
///
/// Callers running in a dedicated detached worker should also call
/// [`lower_background_priority`] beforehand.
pub fn purge_trash_background(path: &Path) -> Result<multibox_clone::PurgeReport> {
    let _ = validate_trash_name(path)?;
    let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) else {
        return Ok(multibox_clone::PurgeReport::default());
    };
    let canonical_parent = match fs::canonicalize(parent) {
        Ok(dir) => dir,
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            return Ok(multibox_clone::PurgeReport::default());
        }
        Err(_) => parent.to_path_buf(),
    };

    let dir_lock_path = lock_file_path("dir", &canonical_parent.to_string_lossy());
    let vol_lock_path = lock_file_path("vol", &volume_key(&canonical_parent));
    let gate = PurgeGate::for_volume_of(&canonical_parent);
    let mut total = multibox_clone::PurgeReport::default();
    let mut attempted = HashSet::new();

    loop {
        let Some(dir_lock) = LockFile::try_acquire(&dir_lock_path)? else {
            return Ok(total);
        };
        loop {
            let pending = list_claimable_trash(&canonical_parent, &attempted);
            if pending.is_empty() {
                break;
            }
            for (base, entry) in pending {
                attempted.insert(base);
                let _vol_lock = LockFile::acquire_blocking(&vol_lock_path)?;
                gate.wait_while_busy();
                match purge_trash_with_threads(&entry, Some(BACKGROUND_PURGE_THREADS), Some(&gate))
                {
                    Ok(report) => {
                        total.files += report.files;
                        total.dirs += report.dirs;
                        total.failures.extend(report.failures);
                    }
                    Err(err) => {
                        total.failures.push(format!("{}: {err}", entry.display()));
                    }
                }
            }
        }
        drop(dir_lock);
        if list_claimable_trash(&canonical_parent, &attempted).is_empty() {
            return Ok(total);
        }
    }
}

const CLAIM_MARK: &str = "~purging-";

/// Renames trash to mark this process as the one deleting it. Several removals
/// running at once each sweep up leftover trash, and two of them deleting the
/// same tree trip over each other. A rename succeeds for exactly one.
///
/// Returns `None` when there is nothing to do: the trash is gone, or another
/// live process has claimed it. A claim whose process has exited is taken over.
fn claim(path: &Path, name: &str) -> Result<Option<PathBuf>> {
    let own = std::process::id();
    let base = match name.split_once(CLAIM_MARK) {
        Some((base, owner)) => match owner.parse::<u32>() {
            Ok(pid) if pid == own => return Ok(Some(path.to_path_buf())),
            Ok(pid) if adapter::process_alive(pid) => return Ok(None),
            _ => base,
        },
        None => name,
    };
    let claimed = path.with_file_name(format!("{base}{CLAIM_MARK}{own}"));
    // On Windows a rename that loses the race to another one does not always
    // find the trash gone: while the winner's rename is under way it is denied
    // access, as it is while an indexer or a virus scanner holds the directory.
    // Once the trash is gone it was claimed; until then, try again shortly.
    let mut delay = std::time::Duration::from_millis(20);
    for attempt in 0.. {
        match fs::rename(path, &claimed) {
            Ok(()) => return Ok(Some(claimed)),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(_) if fs::symlink_metadata(path).is_err() => return Ok(None),
            Err(err) if attempt == 6 => return Err(err.into()),
            Err(_) => {
                std::thread::sleep(delay);
                delay *= 2;
            }
        }
    }
    unreachable!("the loop returns by its seventh attempt")
}

/// A pipe held by the caller stays open for as long as any process has a copy of
/// it, so a child that inherits one keeps the caller waiting for EOF. Rust's
/// spawn passes on every inheritable handle, even with stdio redirected.
#[cfg(windows)]
fn disown_standard_handles() {
    use windows_sys::Win32::Foundation::{HANDLE_FLAG_INHERIT, SetHandleInformation};
    use windows_sys::Win32::System::Console::{
        GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE,
    };
    for id in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
        unsafe {
            SetHandleInformation(GetStdHandle(id), HANDLE_FLAG_INHERIT, 0);
        }
    }
}

/// Runs `command` as a background process that outlives this one and does not
/// hold on to the caller's terminal or pipes.
pub fn spawn_detached(mut command: Command) -> std::io::Result<()> {
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        command.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP);
        disown_standard_handles();
    }
    command.spawn().map(|_| ())
}

/// Finds trash left next to the worktrees of this repository by an interrupted
/// purge, so it can be resumed.
pub fn sweep_trash(cwd: &Path) -> Vec<PathBuf> {
    let Ok(list) = worktrees(cwd) else {
        return Vec::new();
    };
    let mut parents: Vec<PathBuf> = list
        .iter()
        .filter_map(|info| info.path.parent().map(Path::to_path_buf))
        .collect();
    parents.sort();
    parents.dedup();
    let mut found = Vec::new();
    for parent in parents {
        let Ok(entries) = fs::read_dir(&parent) else {
            continue;
        };
        for entry in entries.flatten() {
            if entry
                .file_name()
                .to_string_lossy()
                .starts_with(TRASH_PREFIX)
            {
                found.push(entry.path());
            }
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_trash(parent: &Path, name: &str) -> PathBuf {
        let dir = parent.join(name);
        fs::create_dir_all(dir.join("sub")).unwrap();
        fs::write(dir.join("sub/file.txt"), b"data").unwrap();
        dir
    }

    #[test]
    fn background_purge_refuses_non_trash_paths() {
        let temp = tempfile::tempdir().unwrap();
        let regular = temp.path().join("not-trash");
        fs::create_dir(&regular).unwrap();
        let err = purge_trash_background(&regular).unwrap_err();
        assert!(err.to_string().contains("refusing to purge"), "{err}");
        assert!(regular.exists());
    }

    #[test]
    fn background_purge_drains_all_trash_in_parent_including_stale_claims() {
        let temp = tempfile::tempdir().unwrap();
        let parent = temp.path();
        let first = make_trash(parent, ".multibox-trash-one-1");
        let second = make_trash(parent, ".multibox-trash-two-2");
        let stale = make_trash(parent, ".multibox-trash-three-3~purging-999999");
        let keep = parent.join("active-worktree");
        fs::create_dir(&keep).unwrap();

        let report = purge_trash_background(&first).unwrap();
        assert!(report.failures.is_empty(), "{:?}", report.failures);
        assert_eq!(report.files, 3);
        assert!(!first.exists());
        assert!(!second.exists());
        assert!(!stale.exists());
        assert!(keep.exists());

        // Lock files live in temp_dir, never inside the worktree parent.
        let entries: Vec<_> = fs::read_dir(parent)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(entries, ["active-worktree"]);
    }

    #[test]
    fn background_purge_exits_when_directory_lock_is_already_held() {
        let temp = tempfile::tempdir().unwrap();
        let canonical = fs::canonicalize(temp.path()).unwrap();
        let trash = make_trash(&canonical, ".multibox-trash-queued-1");
        let lock_path = lock_file_path("dir", &canonical.to_string_lossy());

        let held = LockFile::try_acquire(&lock_path)
            .unwrap()
            .expect("should acquire free directory lock");
        let skipped = purge_trash_background(&trash).unwrap();
        assert_eq!(skipped.files, 0);
        assert!(trash.exists(), "locked worker must not run concurrently");

        drop(held);
        let drained = purge_trash_background(&trash).unwrap();
        assert!(drained.failures.is_empty(), "{:?}", drained.failures);
        assert_eq!(drained.files, 1);
        assert!(!trash.exists());
    }

    #[test]
    fn background_purge_steps_aside_while_a_worktree_is_being_added() {
        let temp = tempfile::tempdir().unwrap();
        let canonical = fs::canonicalize(temp.path()).unwrap();
        let trash = make_trash(&canonical, ".multibox-trash-yield-1");
        let lease = crate::foreground::ForegroundLease::acquire(&[&canonical]);

        let worker_trash = trash.clone();
        let worker = std::thread::spawn(move || purge_trash_background(&worker_trash));
        std::thread::sleep(std::time::Duration::from_millis(300));
        assert!(trash.exists(), "must not delete while an add runs");
        assert!(!worker.is_finished());

        drop(lease);
        let report = worker.join().unwrap().unwrap();
        assert!(report.failures.is_empty(), "{:?}", report.failures);
        assert_eq!(report.files, 1);
        assert!(!trash.exists());
    }

    #[test]
    fn waiting_removal_never_steps_aside() {
        let temp = tempfile::tempdir().unwrap();
        let canonical = fs::canonicalize(temp.path()).unwrap();
        let trash = make_trash(&canonical, ".multibox-trash-wait-1");
        let _lease = crate::foreground::ForegroundLease::acquire(&[&canonical]);
        let report = purge_trash(&trash).unwrap();
        assert_eq!(report.files, 1);
        assert!(!trash.exists());
    }

    #[test]
    fn background_purge_waits_for_volume_lock_before_unlinking() {
        let temp = tempfile::tempdir().unwrap();
        let canonical = fs::canonicalize(temp.path()).unwrap();
        let trash = make_trash(&canonical, ".multibox-trash-vol-1");
        let vol_lock_path = lock_file_path("vol", &volume_key(&canonical));

        let held = LockFile::acquire_blocking(&vol_lock_path).unwrap();
        let worker_trash = trash.clone();
        let worker = std::thread::spawn(move || purge_trash_background(&worker_trash));

        // While the volume lock is held, the worker must wait instead of deleting.
        std::thread::sleep(std::time::Duration::from_millis(120));
        assert!(
            trash.exists(),
            "worker must wait on volume lock before deleting"
        );

        drop(held);
        let report = worker.join().unwrap().unwrap();
        assert!(report.failures.is_empty(), "{:?}", report.failures);
        assert_eq!(report.files, 1);
        assert!(!trash.exists());
    }
}
