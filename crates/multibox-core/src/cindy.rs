//! Cindy publishes a runtime lease while an agent (or its detached children)
//! can still use a worktree. Read that evidence without changing Cindy's state.
//!
//! Two kinds of lease stop protecting a worktree:
//!
//! - One left by a Cindy process that has exited. A lease names its owner (pid
//!   and start time) and how often a live owner rewrites it. Once the owner is
//!   gone and the file has missed two heartbeats, nobody will release it.
//! - One held by the session asking for the removal: its Cindy process is an
//!   ancestor of this command, and the command runs inside the worktree. Other
//!   sessions of the same Cindy cannot remove that worktree.
//!
//! Leases that lack this information keep protecting, as do unreadable ones.
//! Removal past a waived lease only ever moves the whole worktree aside in one
//! step, so a program still holding files there leaves it untouched.

use crate::{Error, Result};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

const LEASES: &str = "worktree-runtime-leases";
/// Missed heartbeats after which the lease of an exited owner no longer counts.
const STALE_HEARTBEATS: u32 = 2;
/// How far a lease's recorded start time may differ from the system's.
const START_TOLERANCE_MS: u64 = 2_000;

fn env_path(name: &str) -> Option<PathBuf> {
    std::env::var_os(name)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

fn app_data_dir() -> Option<PathBuf> {
    #[cfg(windows)]
    return env_path("APPDATA")
        .or_else(|| env_path("USERPROFILE").map(|home| home.join("AppData/Roaming")));
    #[cfg(target_os = "macos")]
    return env_path("HOME").map(|home| home.join("Library/Application Support"));
    #[cfg(not(any(windows, target_os = "macos")))]
    return env_path("XDG_CONFIG_HOME")
        .or_else(|| env_path("HOME").map(|home| home.join(".config")));
}

fn entries(dir: &Path) -> io::Result<Vec<fs::DirEntry>> {
    match fs::read_dir(dir) {
        Ok(entries) => entries.collect(),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(err) => Err(err),
    }
}

fn lease_directories(app_data: Option<&Path>, explicit: &[PathBuf]) -> io::Result<Vec<PathBuf>> {
    let mut directories: Vec<_> = explicit
        .iter()
        .map(|profile| profile.join(LEASES))
        .collect();
    if let Some(app_data) = app_data {
        // Both regional editions, development profiles, and the older shared
        // directory can hold leases for the very same physical worktree.
        directories.push(app_data.join("Cindy/shared-worktree-runtime-leases"));
        for entry in entries(app_data)? {
            if entry
                .file_name()
                .to_string_lossy()
                .to_ascii_lowercase()
                .starts_with("cindy")
            {
                let profile = entry.path();
                if profile.is_dir() {
                    directories.push(profile.join(LEASES));
                }
            }
        }
        for region in ["cn", "global"] {
            directories.push(app_data.join("CindyHost").join(region).join(LEASES));
        }
    }
    directories.sort();
    directories.dedup();
    Ok(directories)
}

fn profile_directories() -> Result<Vec<PathBuf>> {
    let explicit: Vec<_> = ["XDT_USER_DATA_DIR", "CINDY_HOST_DATA_DIR"]
        .iter()
        .filter_map(|name| env_path(name))
        .collect();
    lease_directories(app_data_dir().as_deref(), &explicit)
        .map_err(|err| Error::new(format!("cannot list Cindy profiles: {err}")))
}

fn lease_name(name: &str) -> bool {
    let Some((pid, hash)) = name
        .strip_suffix(".json")
        .and_then(|name| name.split_once('-'))
    else {
        return false;
    };
    !pid.is_empty()
        && pid.bytes().all(|byte| byte.is_ascii_digit())
        && hash.len() == 64
        && hash.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn path_key(path: &Path) -> String {
    let physical = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let text = physical.to_string_lossy().into_owned();
    #[cfg(windows)]
    return text
        .trim_start_matches(r"\\?\")
        .replace('/', "\\")
        .trim_end_matches('\\')
        .to_lowercase();
    #[cfg(not(windows))]
    return text;
}

/// Whether `dir` is `worktree` or lies inside it.
pub(crate) fn inside(dir: &Path, worktree: &Path) -> bool {
    let (dir, worktree) = (path_key(dir), path_key(worktree));
    let separator = if cfg!(windows) { '\\' } else { '/' };
    dir == worktree
        || dir
            .strip_prefix(worktree.as_str())
            .is_some_and(|rest| rest.starts_with(separator))
}

/// What one lease file says about its owner.
#[derive(Debug)]
struct Lease {
    file: PathBuf,
    pid: Option<u32>,
    started_at_ms: Option<u64>,
    heartbeat: Option<Duration>,
    modified: Option<SystemTime>,
}

/// Every lease on this physical worktree.
fn leases_on(worktree: &Path, directories: &[PathBuf]) -> Result<Vec<Lease>> {
    let target = path_key(worktree);
    let mut found = Vec::new();
    for directory in directories {
        for entry in entries(directory).map_err(|err| {
            Error::new(format!(
                "cannot read Cindy leases in {}: {err}",
                directory.display()
            ))
        })? {
            if !lease_name(&entry.file_name().to_string_lossy()) {
                continue;
            }
            let file = entry.path();
            let bytes = match fs::read(&file) {
                Ok(bytes) => bytes,
                // A session can release its lease while the directory is read.
                Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
                Err(err) => {
                    return Err(Error::new(format!(
                        "cannot read Cindy lease {}: {err}",
                        file.display()
                    )));
                }
            };
            let lease = serde_json::from_slice::<serde_json::Value>(&bytes).ok();
            let (lease, path) = lease
                .as_ref()
                .filter(|lease| lease["version"].as_u64() == Some(1))
                .and_then(|lease| Some((lease, lease["path"].as_str()?)))
                .filter(|(_, path)| Path::new(path).is_absolute())
                .ok_or_else(|| {
                    Error::new(format!(
                        "unreadable Cindy lease {}; cannot safely remove a worktree",
                        file.display()
                    ))
                })?;
            if path_key(Path::new(path)) != target {
                continue;
            }
            found.push(Lease {
                pid: lease["pid"]
                    .as_u64()
                    .and_then(|pid| u32::try_from(pid).ok()),
                started_at_ms: lease["processIdentity"]["startedAtMs"].as_u64(),
                heartbeat: lease["heartbeatMs"].as_u64().map(Duration::from_millis),
                modified: fs::metadata(&file).and_then(|meta| meta.modified()).ok(),
                file,
            });
        }
    }
    Ok(found)
}

/// What the operating system knows about the processes a lease names.
trait Processes {
    fn alive(&self, pid: u32) -> bool;
    /// When the process started, in milliseconds since the Unix epoch.
    fn started_at_ms(&self, pid: u32) -> Option<u64>;
    /// This process's ancestors, nearest first; empty when unknown.
    fn ancestors(&self) -> Vec<u32>;
}

/// Whether the lease's owner still runs; `None` when the lease cannot tell.
fn owner_alive(lease: &Lease, processes: &dyn Processes) -> Option<bool> {
    let pid = lease.pid?;
    if !processes.alive(pid) {
        return Some(false);
    }
    // A live process with another start time took over a recycled pid.
    match (lease.started_at_ms, processes.started_at_ms(pid)) {
        (Some(recorded), Some(actual)) => Some(recorded.abs_diff(actual) <= START_TOLERANCE_MS),
        _ => Some(true),
    }
}

/// Who holds a worktree, as far as Cindy's leases tell.
#[derive(Debug, Default)]
pub(crate) struct Occupancy {
    /// Leases of sessions that may still use the worktree.
    pub active: Vec<PathBuf>,
    /// Leases of the session asking for the removal from inside the worktree,
    /// including the ones it handed over to finish the removal.
    pub requester: Vec<PathBuf>,
    /// Leases of Cindy processes that have exited and stopped refreshing them.
    pub stale: Vec<PathBuf>,
}

impl Occupancy {
    /// Some session other than the asking one may still use the worktree.
    pub fn in_use(&self) -> bool {
        !self.active.is_empty()
    }

    /// A lease was set aside, so removal must not leave half a worktree.
    pub fn waived(&self) -> bool {
        !self.requester.is_empty() || !self.stale.is_empty()
    }
}

fn assess(
    leases: Vec<Lease>,
    requested_inside: bool,
    handed_over: &[String],
    processes: &dyn Processes,
    now: SystemTime,
) -> Occupancy {
    let mut occupancy = Occupancy::default();
    let mut ancestors = None;
    for lease in leases {
        if handed_over.contains(&path_key(&lease.file)) {
            occupancy.requester.push(lease.file);
            continue;
        }
        match owner_alive(&lease, processes) {
            Some(true) => {
                let ancestors = ancestors.get_or_insert_with(|| processes.ancestors());
                if requested_inside && lease.pid.is_some_and(|pid| ancestors.contains(&pid)) {
                    occupancy.requester.push(lease.file);
                } else {
                    occupancy.active.push(lease.file);
                }
            }
            Some(false) => {
                let expired = match (lease.heartbeat, lease.modified) {
                    (Some(heartbeat), Some(modified)) if !heartbeat.is_zero() => now
                        .duration_since(modified)
                        .is_ok_and(|age| age > heartbeat * STALE_HEARTBEATS),
                    _ => false,
                };
                if expired {
                    occupancy.stale.push(lease.file);
                } else {
                    occupancy.active.push(lease.file);
                }
            }
            None => occupancy.active.push(lease.file),
        }
    }
    occupancy
}

/// Who holds this physical worktree. `requested_from` is the directory a
/// removal was asked from, if any; `handed_over` lists the leases of a session
/// that already asked for it and handed the removal over.
pub(crate) fn occupancy(
    worktree: &Path,
    requested_from: Option<&Path>,
    handed_over: &[PathBuf],
) -> Result<Occupancy> {
    let leases = leases_on(worktree, &profile_directories()?)?;
    let handed_over: Vec<_> = handed_over.iter().map(|file| path_key(file)).collect();
    let requested_inside = requested_from.is_some_and(|dir| inside(dir, worktree));
    Ok(assess(
        leases,
        requested_inside,
        &handed_over,
        &system::System,
        SystemTime::now(),
    ))
}

/// Whether a Cindy session may still use this physical worktree.
///
/// A lease whose owner has exited still protects a detached child until it
/// has missed two heartbeats; a lease without that information always counts.
/// Missing profiles are fine; unreadable evidence must not authorize deletion.
pub fn cindy_worktree_in_use(worktree: &Path) -> Result<bool> {
    Ok(occupancy(worktree, None, &[])?.in_use())
}

pub(crate) fn refuse_active(worktree: &Path, occupancy: &Occupancy) -> Result<()> {
    if occupancy.in_use() {
        return Err(Error::new(format!(
            "a Cindy session is using {}; remove it from that session inside the worktree, or stop the session and wait for its worktree lease to be released",
            worktree.display()
        )));
    }
    Ok(())
}

pub(crate) fn refuse_if_in_use(worktree: &Path) -> Result<()> {
    refuse_active(worktree, &occupancy(worktree, None, &[])?)
}

mod system {
    use super::Processes;

    pub(super) struct System;

    impl Processes for System {
        fn alive(&self, pid: u32) -> bool {
            crate::adapter::process_alive(pid)
        }

        fn started_at_ms(&self, pid: u32) -> Option<u64> {
            started_at_ms(pid)
        }

        fn ancestors(&self) -> Vec<u32> {
            let parent_of = parents();
            let mut chain = Vec::new();
            let mut child = std::process::id();
            let mut child_started = started_at_ms(child);
            while let Some(parent) = parent_of(child) {
                if parent == 0 || parent == child || chain.contains(&parent) {
                    break;
                }
                let parent_started = started_at_ms(parent);
                // A parent that started after its child is a recycled pid.
                if let (Some(parent), Some(child)) = (parent_started, child_started)
                    && parent > child
                {
                    break;
                }
                chain.push(parent);
                child = parent;
                child_started = parent_started;
            }
            chain
        }
    }

    #[cfg(windows)]
    fn started_at_ms(pid: u32) -> Option<u64> {
        use windows_sys::Win32::Foundation::{CloseHandle, FILETIME};
        use windows_sys::Win32::System::Threading::{
            GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
        };
        let zero = FILETIME {
            dwLowDateTime: 0,
            dwHighDateTime: 0,
        };
        let (mut created, mut exited, mut kernel, mut user) = (zero, zero, zero, zero);
        // SAFETY: the handle is checked before use and closed exactly once.
        let ok = unsafe {
            let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if handle.is_null() {
                return None;
            }
            let ok = GetProcessTimes(handle, &mut created, &mut exited, &mut kernel, &mut user);
            CloseHandle(handle);
            ok
        };
        if ok == 0 {
            return None;
        }
        // FILETIME counts 100 ns intervals since 1601.
        let ticks = (u64::from(created.dwHighDateTime) << 32) | u64::from(created.dwLowDateTime);
        ticks
            .checked_sub(116_444_736_000_000_000)
            .map(|since_epoch| since_epoch / 10_000)
    }

    /// One snapshot of every process's parent, so the walk sees one moment.
    #[cfg(windows)]
    fn parents() -> impl Fn(u32) -> Option<u32> {
        use std::collections::HashMap;
        use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
        use windows_sys::Win32::System::Diagnostics::ToolHelp::{
            CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW,
            TH32CS_SNAPPROCESS,
        };
        let mut parents = HashMap::new();
        // SAFETY: the entry is sized as the API requires and the snapshot
        // handle is closed exactly once.
        unsafe {
            let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
            if snapshot != INVALID_HANDLE_VALUE {
                let mut entry: PROCESSENTRY32W = std::mem::zeroed();
                entry.dwSize = size_of::<PROCESSENTRY32W>() as u32;
                let mut more = Process32FirstW(snapshot, &mut entry);
                while more != 0 {
                    parents.insert(entry.th32ProcessID, entry.th32ParentProcessID);
                    more = Process32NextW(snapshot, &mut entry);
                }
                CloseHandle(snapshot);
            }
        }
        move |pid| parents.get(&pid).copied()
    }

    #[cfg(target_os = "macos")]
    fn info(pid: u32) -> Option<libc::proc_bsdinfo> {
        // SAFETY: proc_pidinfo writes at most `size` bytes into `info`.
        let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
        let size = size_of::<libc::proc_bsdinfo>() as libc::c_int;
        let read = unsafe {
            libc::proc_pidinfo(
                pid as libc::c_int,
                libc::PROC_PIDTBSDINFO,
                0,
                (&raw mut info).cast(),
                size,
            )
        };
        (read == size).then_some(info)
    }

    #[cfg(target_os = "macos")]
    fn started_at_ms(pid: u32) -> Option<u64> {
        info(pid).map(|info| info.pbi_start_tvsec * 1_000 + info.pbi_start_tvusec / 1_000)
    }

    #[cfg(target_os = "macos")]
    fn parents() -> impl Fn(u32) -> Option<u32> {
        |pid| info(pid).map(|info| info.pbi_ppid)
    }

    /// Start times are not compared here, which only keeps more leases.
    #[cfg(all(unix, not(target_os = "macos")))]
    fn started_at_ms(_pid: u32) -> Option<u64> {
        None
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    fn parents() -> impl Fn(u32) -> Option<u32> {
        |pid| {
            let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
            // The command name may hold spaces and parentheses; fields follow the last ')'.
            stat.rsplit_once(')')?
                .1
                .split_whitespace()
                .nth(1)?
                .parse()
                .ok()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tempfile::TempDir;

    fn lease(directory: &Path, path: &Path) -> PathBuf {
        fs::create_dir_all(directory).unwrap();
        let file = directory.join(format!("1-{}.json", "a".repeat(64)));
        fs::write(
            &file,
            json!({ "version": 1, "pid": 1, "path": path }).to_string(),
        )
        .unwrap();
        file
    }

    /// Process 10 runs this command, started by 20, started by Cindy 30; Cindy
    /// 40 runs beside it, and pid 1 stands for any other live process.
    struct Fake;

    impl Processes for Fake {
        fn alive(&self, pid: u32) -> bool {
            [1, 10, 20, 30, 40].contains(&pid)
        }
        fn started_at_ms(&self, pid: u32) -> Option<u64> {
            match pid {
                30 => Some(5_000),
                40 => Some(9_000),
                _ => None,
            }
        }
        fn ancestors(&self) -> Vec<u32> {
            vec![20, 30]
        }
    }

    fn in_use_in(worktree: &Path, directories: &[PathBuf]) -> Result<bool> {
        let leases = leases_on(worktree, directories)?;
        Ok(assess(leases, false, &[], &Fake, SystemTime::now()).in_use())
    }

    const HEARTBEAT: Option<u64> = Some(300_000);

    fn ago(seconds: u64) -> SystemTime {
        SystemTime::now() - Duration::from_secs(seconds)
    }

    fn held(pid: u32, started: Option<u64>, heartbeat_ms: Option<u64>, at: SystemTime) -> Lease {
        Lease {
            file: PathBuf::from(format!("{pid}-lease.json")),
            pid: Some(pid),
            started_at_ms: started,
            heartbeat: heartbeat_ms.map(Duration::from_millis),
            modified: Some(at),
        }
    }

    fn judge(leases: Vec<Lease>, inside: bool, handed_over: &[String]) -> Occupancy {
        assess(leases, inside, handed_over, &Fake, SystemTime::now())
    }

    #[test]
    fn an_exited_owners_lease_stops_protecting_once_it_misses_two_heartbeats() {
        let stale = judge(vec![held(99, Some(1), HEARTBEAT, ago(3_600))], false, &[]);
        assert!(!stale.in_use() && stale.waived());
        assert!(judge(vec![held(99, Some(1), HEARTBEAT, ago(400))], false, &[]).in_use());
        // Without a heartbeat nothing says when it would have been refreshed.
        assert!(judge(vec![held(99, None, None, ago(3_600))], false, &[]).in_use());
        // A live owner keeps its lease however old the file is.
        assert!(
            judge(
                vec![held(40, Some(9_000), HEARTBEAT, ago(3_600))],
                false,
                &[]
            )
            .in_use()
        );
        // A recycled pid belongs to another process: the owner has exited.
        assert!(!judge(vec![held(40, Some(1), HEARTBEAT, ago(3_600))], false, &[]).in_use());
        assert!(judge(vec![held(40, Some(1), HEARTBEAT, ago(0))], false, &[]).in_use());
    }

    #[test]
    fn only_the_session_asking_from_inside_its_worktree_waives_its_lease() {
        let own = judge(vec![held(30, Some(5_000), HEARTBEAT, ago(0))], true, &[]);
        assert!(!own.in_use() && own.requester.len() == 1);
        // Asked from elsewhere: the session might still work there.
        assert!(judge(vec![held(30, Some(5_000), None, ago(0))], false, &[]).in_use());
        // Another Cindy, or a recycled pid that only looks like an ancestor.
        assert!(judge(vec![held(40, Some(9_000), None, ago(0))], true, &[]).in_use());
        assert!(judge(vec![held(30, Some(1), None, ago(0))], true, &[]).in_use());
        // A second session's lease on the same worktree still protects it.
        let both = judge(
            vec![held(30, None, None, ago(0)), held(40, None, None, ago(0))],
            true,
            &[],
        );
        assert!(both.in_use() && both.requester.len() == 1);
        // A handed-over lease stays waived once nobody asks from inside.
        let handed_over = [path_key(Path::new("40-lease.json"))];
        let finishing = judge(vec![held(40, None, None, ago(0))], false, &handed_over);
        assert!(!finishing.in_use() && finishing.requester.len() == 1);
    }

    #[test]
    fn requests_count_as_inside_only_below_the_worktree_itself() {
        let temp = TempDir::new().unwrap();
        let worktree = temp.path().join("task");
        let sibling = temp.path().join("task-other");
        fs::create_dir_all(worktree.join("sub")).unwrap();
        fs::create_dir(&sibling).unwrap();
        assert!(inside(&worktree, &worktree));
        assert!(inside(&worktree.join("sub"), &worktree));
        assert!(!inside(&sibling, &worktree));
        assert!(!inside(temp.path(), &worktree));
    }

    #[test]
    fn this_process_knows_when_it_started_and_who_started_it() {
        let system = system::System;
        if cfg!(any(windows, target_os = "macos")) {
            let now = SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_millis() as u64;
            let started = system.started_at_ms(std::process::id()).unwrap();
            assert!(started <= now && now - started < 86_400_000);
        }
        assert!(!system.ancestors().is_empty());
    }

    #[test]
    fn occupied_worktree_stays_protected_until_the_last_profile_releases_it() {
        let temp = TempDir::new().unwrap();
        let worktree = temp.path().join("worktree");
        fs::create_dir(&worktree).unwrap();
        let directories = [
            temp.path().join("Cindy").join(LEASES),
            temp.path().join("CindyGlobal-dev2-dev").join(LEASES),
        ];
        assert!(!in_use_in(&worktree, &directories).unwrap());
        let first = lease(&directories[0], &worktree);
        let second = lease(&directories[1], &worktree.join("."));
        assert!(in_use_in(&worktree, &directories).unwrap());
        assert!(!in_use_in(temp.path(), &directories).unwrap());
        fs::remove_file(first).unwrap();
        assert!(in_use_in(&worktree, &directories).unwrap());
        fs::remove_file(second).unwrap();
        assert!(!in_use_in(&worktree, &directories).unwrap());
    }

    #[test]
    fn partial_leases_block_removal_but_release_receipts_are_not_leases() {
        let temp = TempDir::new().unwrap();
        let file = lease(temp.path(), temp.path());
        fs::write(&file, "{\"version\":").unwrap();
        assert!(in_use_in(temp.path(), &[temp.path().to_path_buf()]).is_err());
        fs::rename(&file, file.with_extension("json.release")).unwrap();
        assert!(!in_use_in(temp.path(), &[temp.path().to_path_buf()]).unwrap());
    }

    #[test]
    fn discovers_regional_development_shared_host_and_explicit_profiles() {
        let temp = TempDir::new().unwrap();
        for name in ["Cindy", "CindyGlobal", "CindyGlobal-dev2-dev", "unrelated"] {
            fs::create_dir(temp.path().join(name)).unwrap();
        }
        let custom = temp.path().join("custom-profile");
        let directories =
            lease_directories(Some(temp.path()), std::slice::from_ref(&custom)).unwrap();
        for profile in [
            "Cindy",
            "CindyGlobal",
            "CindyGlobal-dev2-dev",
            "CindyHost/cn",
            "CindyHost/global",
        ] {
            assert!(directories.contains(&temp.path().join(profile).join(LEASES)));
        }
        assert!(directories.contains(&temp.path().join("Cindy/shared-worktree-runtime-leases")));
        assert!(directories.contains(&custom.join(LEASES)));
        assert!(!directories.contains(&temp.path().join("unrelated").join(LEASES)));
    }

    #[cfg(windows)]
    #[test]
    fn windows_paths_match_across_case_slashes_and_extended_prefix() {
        let temp = TempDir::new().unwrap();
        let canonical = fs::canonicalize(temp.path()).unwrap();
        let reported = canonical
            .to_string_lossy()
            .trim_start_matches(r"\\?\")
            .replace('\\', "/")
            .to_uppercase();
        lease(temp.path(), Path::new(&reported));
        assert!(in_use_in(&canonical, &[temp.path().to_path_buf()]).unwrap());
    }
}
