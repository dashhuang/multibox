use super::{Adapter, Editor, Project, process_alive};
use std::fs;
use std::path::Path;

const VERSION_FILE: &str = "ProjectSettings/ProjectVersion.txt";

/// Unity keeps its import results in `Library/`, keyed by the exact contents of
/// `Assets/`, `Packages/` and `ProjectSettings/`. A carried Library therefore
/// only stays valid if every file it was built from comes along, including
/// ignored generated assets. That is why those three trees are carried whole.
pub struct Unity;

impl Adapter for Unity {
    fn detect(&self, worktree: &Path, tracked: &[&str]) -> Vec<Project> {
        tracked
            .iter()
            .filter_map(|path| path.strip_suffix(VERSION_FILE))
            .filter(|prefix| prefix.is_empty() || prefix.ends_with('/'))
            .map(|prefix| {
                let root = prefix.trim_end_matches('/').to_owned();
                let version = editor_version(&worktree.join(prefix));
                Project {
                    engine: "unity",
                    root,
                    version,
                    local_packages: Vec::new(),
                    verified_files: Vec::new(),
                    cache_dirs: Vec::new(),
                    left_behind: Vec::new(),
                }
            })
            .collect()
    }

    fn includes(&self, project: &Project) -> Vec<String> {
        [
            "Library/",
            "UserSettings/",
            "Assets/",
            "Packages/",
            "ProjectSettings/",
            "*.csproj",
            "*.sln",
            "*.slnx",
        ]
        .iter()
        .map(|path| format!("/{}", project.path(path)))
        .collect()
    }

    fn excludes(&self, project: &Project) -> Vec<String> {
        let mut patterns: Vec<String> = [
            // Records the PID of the editor that owns the source project.
            "Library/EditorInstance.json",
            // PIDs of helper processes. A new editor kills the process named in
            // ilpp.pid as a leftover, which would take down the source editor's
            // IL post-processing runner.
            "Library/*.pid",
            // The discovery file of the source editor's control server: its PID,
            // port and an access token. Carried over, tools running in the new
            // worktree would drive the source editor instead.
            "Library/Pipeline/",
            "Library/Search/*-lock",
            // LMDB lock files hold reader slots of live processes; Unity recreates them.
            "Library/*-lock",
            "Library/*.lock",
            "Library/Temp/",
            "Library/TempArtifacts/",
            // Multiplayer Play Mode's virtual players: rebuilt on demand, and they
            // hold junctions into the source project's Assets and ProjectSettings.
            "Library/VP/",
            "Assets/_Recovery/",
            "Assets/_Recovery.meta",
            "Temp/",
            "Logs/",
            "obj/",
        ]
        .iter()
        .map(|path| format!("/{}", project.path(path)))
        .collect();
        patterns.extend(
            project
                .left_behind
                .iter()
                .map(|path| format!("/{}", project.path(path))),
        );
        patterns
    }

    fn expensive(&self, project: &Project, _sharing: bool) -> Vec<String> {
        [
            // The build pipeline's cache: only player and bundle builds read it.
            "Library/BuildCache/",
            // The search index, 2.8 GiB in a project of 100,000 assets. The
            // editor rebuilds it in the background; nothing waits for it.
            "Library/Search/",
        ]
        .iter()
        .map(|path| format!("/{}", project.path(path)))
        .collect()
    }

    /// Import results are named after their content and moved into place from
    /// `Library/TempArtifacts/`; a new result is a new file. In a project of
    /// 93,000 artifacts written over its whole life, none was modified more
    /// than 0.2 seconds after it was created.
    ///
    /// `Library/PackageCache/` is not shared. The Package Manager never wrote
    /// into a shared file: removing, downgrading and restoring packages each
    /// extracted a new directory. But it holds C# sources that IDEs open, and
    /// an edit in the worktree reached the source's copy, which the editor only
    /// reported as an altered immutable package and did not revert.
    fn write_once(&self, project: &Project) -> Vec<String> {
        vec![format!("/{}", project.path("Library/Artifacts/"))]
    }

    /// `Library/` holds generated caches (`BuildCache/`, `ShaderCache/`, etc.)
    /// that create directories on demand; empty buckets carry no state, whereas
    /// empty folders in `Assets/` are tracked via `.meta` files and stay.
    fn prune_empty_dirs(&self, project: &Project) -> Vec<String> {
        vec![format!("/{}", project.path("Library/"))]
    }

    fn volatile_files(&self, project: &Project) -> Vec<String> {
        ["Library/ArtifactDB", "Library/SourceAssetDB"]
            .iter()
            .map(|path| project.path(path))
            .collect()
    }

    fn running_editor(&self, worktree: &Path, project: &Project) -> Option<Editor> {
        let root = worktree.join(&project.root);
        let instance = fs::read_to_string(root.join("Library/EditorInstance.json")).ok();
        if let Some(pid) = instance.as_deref().and_then(parse_process_id) {
            if process_alive(pid) {
                return Some(Editor {
                    process_id: Some(pid),
                });
            }
            return None;
        }
        // Without a readable instance file the lockfile is the only evidence.
        lockfile_held(&root.join("Temp/UnityLockfile")).then_some(Editor { process_id: None })
    }

    /// A bare `unity command` run in a project with no editor of its own falls
    /// back to whichever editor is open, so a worktree without a running editor
    /// would drive the main one. This variable makes the CLI fail instead.
    fn environment(&self, worktree: &Path, project: &Project) -> Vec<(String, String)> {
        let path = if project.root.is_empty() {
            worktree.to_path_buf()
        } else {
            worktree.join(&project.root)
        };
        let path = path.display().to_string();
        let path = if cfg!(windows) {
            path.replace('/', "\\")
        } else {
            path
        };
        vec![("UNITY_PROJECT_PATH".to_owned(), path)]
    }

    /// `.meta` files are small and alike, so git's default 50% similarity
    /// pairs unrelated ones as renames. Replaying a real project's history,
    /// that produced a fifth of all conflicts and once replaced a GUID both
    /// branches agreed on; 90% removed them without changing any clean merge.
    fn merge_options(&self, _project: &Project) -> Vec<String> {
        vec!["-X".to_owned(), "find-renames=90%".to_owned()]
    }
}

/// An editor that crashed or failed to start leaves its lockfile behind, so only a
/// lock some process still holds counts as an open editor.
#[cfg(windows)]
fn lockfile_held(path: &Path) -> bool {
    use std::os::windows::fs::OpenOptionsExt;
    const ERROR_SHARING_VIOLATION: i32 = 32;
    let opened = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .share_mode(0)
        .open(path);
    matches!(opened, Err(err) if err.raw_os_error() == Some(ERROR_SHARING_VIOLATION))
}

/// An editor that crashed or failed to start leaves its lockfile behind, so only a
/// lock some process still holds counts as an open editor.
#[cfg(unix)]
fn lockfile_held(path: &Path) -> bool {
    use std::os::fd::AsRawFd;
    let Ok(file) = fs::File::open(path) else {
        return false;
    };
    let free = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0;
    !free
}

/// DataStore can keep its database open after the Unity editor exits.
pub(super) fn datastore_in_use(root: &Path) -> bool {
    datastore_open(&root.join("Library/DataStore/uds.db"))
}

#[cfg(windows)]
fn datastore_open(path: &Path) -> bool {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Foundation::ERROR_SHARING_VIOLATION;
    use windows_sys::Win32::Storage::FileSystem::{
        DELETE, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
    };

    // Request the access a rename needs without moving the live database.
    let opened = fs::OpenOptions::new()
        .access_mode(DELETE)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
        .open(path);
    matches!(opened, Err(err) if err.raw_os_error() == Some(ERROR_SHARING_VIOLATION as i32))
}

#[cfg(unix)]
fn datastore_open(path: &Path) -> bool {
    use std::process::{Command, Stdio};

    if !path.is_file() {
        return false;
    }
    // A memory-mapped database need not hold an advisory lock.
    let lsof = if cfg!(target_os = "macos") {
        "/usr/sbin/lsof"
    } else {
        "lsof"
    };
    Command::new(lsof)
        .args(["-t", "--"])
        .arg(path)
        .stderr(Stdio::null())
        .output()
        .is_ok_and(|output| output.status.success() && !output.stdout.is_empty())
}

pub(super) fn editor_version(root: &Path) -> Option<String> {
    let text = fs::read_to_string(root.join(VERSION_FILE)).ok()?;
    parse_version(&text)
}

pub(super) fn editor_version_at_commit(
    worktree: &Path,
    commit: &str,
    project: &Project,
) -> Option<String> {
    let spec = format!("{commit}:{}", project.path(VERSION_FILE));
    let text = crate::git::output(worktree, &["show", &spec]).ok()?;
    parse_version(&text)
}

fn major_version(version: &str) -> Option<&str> {
    let major = version.split('.').next()?;
    (!major.is_empty() && major.bytes().all(|byte| byte.is_ascii_digit())).then_some(major)
}

/// Whether two Unity versions belong to different major release families
/// (such as `2022.3` vs `2020.3`, or `6000.0` vs `2022.3`), where `Library/`
/// cannot be reused and would only be rebuilt from scratch.
pub(super) fn major_version_differs(source: &str, target: &str) -> bool {
    match (major_version(source), major_version(target)) {
        (Some(a), Some(b)) => a != b,
        _ => false,
    }
}

fn parse_version(text: &str) -> Option<String> {
    text.lines()
        .find_map(|line| line.strip_prefix("m_EditorVersion:"))
        .map(|version| version.trim().to_owned())
}

fn parse_process_id(json: &str) -> Option<u32> {
    let after_key = &json[json.find("\"process_id\"")? + "\"process_id\"".len()..];
    let value = after_key.split_once(':')?.1.trim_start();
    let digits: String = value.chars().take_while(char::is_ascii_digit).collect();
    digits.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_projects_in_subdirectories_only_on_path_boundaries() {
        let tracked = [
            "client/ProjectSettings/ProjectVersion.txt",
            "ProjectSettings/ProjectVersion.txt",
            "notclientProjectSettings/ProjectVersion.txt.bak",
        ];
        let found = Unity.detect(Path::new("."), &tracked);
        let roots: Vec<_> = found.iter().map(|project| project.root.as_str()).collect();
        assert_eq!(roots, ["client", ""]);
    }

    #[test]
    fn reads_editor_version() {
        let text = "m_EditorVersion: 6000.4.10f1\nm_EditorVersionWithRevision: x\n";
        assert_eq!(parse_version(text).as_deref(), Some("6000.4.10f1"));
    }

    #[test]
    fn reads_process_id() {
        let text = "{\n  \"process_id\" : 19180,\n  \"version\" : \"6000\"\n}";
        assert_eq!(parse_process_id(text), Some(19180));
    }

    #[test]
    fn a_leftover_lockfile_is_not_an_open_editor() {
        let temp = tempfile::tempdir().unwrap();
        let lockfile = temp.path().join("UnityLockfile");
        fs::write(&lockfile, "").unwrap();
        assert!(!lockfile_held(&lockfile));
        assert!(!lockfile_held(&temp.path().join("missing")));
    }

    #[cfg(windows)]
    #[test]
    fn a_lockfile_held_open_is_an_open_editor() {
        use std::os::windows::fs::OpenOptionsExt;
        let temp = tempfile::tempdir().unwrap();
        let lockfile = temp.path().join("UnityLockfile");
        fs::write(&lockfile, "").unwrap();
        let _held = fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&lockfile)
            .unwrap();
        assert!(lockfile_held(&lockfile));
    }

    #[test]
    fn scopes_patterns_to_the_project() {
        let project = Project {
            engine: "unity",
            root: "client".to_owned(),
            version: None,
            local_packages: Vec::new(),
            verified_files: Vec::new(),
            cache_dirs: Vec::new(),
            left_behind: Vec::new(),
        };
        assert!(
            Unity
                .includes(&project)
                .contains(&"/client/Library/".to_owned())
        );
        let root = Project {
            engine: "unity",
            root: String::new(),
            version: None,
            local_packages: Vec::new(),
            verified_files: Vec::new(),
            cache_dirs: Vec::new(),
            left_behind: Vec::new(),
        };
        assert!(Unity.includes(&root).contains(&"/Library/".to_owned()));
    }

    #[test]
    fn detects_major_version_changes_without_blocking_same_major_upgrades() {
        assert!(major_version_differs("2022.3.76f1", "2020.3.13f1"));
        assert!(major_version_differs("6000.4.10f1", "2022.3.76f1"));
        assert!(!major_version_differs("6000.4.10f1", "6000.6.0f1"));
        assert!(!major_version_differs("2022.3.10f1", "2022.3.76f1"));
        assert!(!major_version_differs("custom", "2022.3.76f1"));
    }
}
