//! Engine adapters teach Multibox what a project's caches look like.
//!
//! An adapter only describes a project; it does no file work of its own. That
//! keeps the clone pipeline identical for every engine, so adding one means
//! answering a few questions: where are the projects, which ignored paths are
//! worth carrying, which must stay behind, which carried files record where the
//! project lives, and is an editor using this project?
//!
//! Every answer has to leave the new worktree at least as good as a native one.
//! A cache is carried only if it is cheaper to clone than to rebuild, and only
//! in a form that cannot reach back into the source.

mod cargo;
mod pnpm;
mod typescript;
mod unity;

pub use cargo::Cargo;
pub use pnpm::Pnpm;
pub use typescript::TypeScript;
pub use unity::Unity;

use crate::Result;
use crate::config::Config;
use crate::git::{self, Repo};
use ignore::gitignore::GitignoreBuilder;
use std::path::Path;

/// A project found inside the repository.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Project {
    pub engine: &'static str,
    /// Project root relative to the worktree root; empty for the root itself.
    pub root: String,
    pub version: Option<String>,
    /// Packages the project compiles from its own sources. Their build output
    /// records where the project lives, so it is never carried.
    pub local_packages: Vec<String>,
    /// Ignored files the adapter read during detection and found safe to
    /// carry, relative to the worktree root.
    pub verified_files: Vec<String>,
    /// Cache directories found on disk during detection, relative to the
    /// project root.
    pub cache_dirs: Vec<String>,
    /// Paths found on disk during detection that must stay behind, as
    /// gitignore patterns relative to the project root.
    pub left_behind: Vec<String>,
}

impl Project {
    pub fn path(&self, relative: &str) -> String {
        if self.root.is_empty() {
            relative.to_owned()
        } else {
            format!("{}/{relative}", self.root)
        }
    }
}

/// An editor process holding a project open.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Editor {
    pub process_id: Option<u32>,
}

pub trait Adapter: Sync {
    /// Finds projects from the list of tracked paths.
    fn detect(&self, worktree: &Path, tracked: &[&str]) -> Vec<Project>;
    /// Gitignore-style patterns, relative to the worktree root.
    fn includes(&self, project: &Project) -> Vec<String>;
    /// Patterns that override [`Adapter::includes`].
    fn excludes(&self, project: &Project) -> Vec<String>;
    /// Large caches that are worth carrying only when cloning them is free.
    /// Left behind in copy mode, where each one costs real disk space.
    /// `sharing` says whether [`Adapter::write_once`] files will be hard-linked
    /// instead of copied, which can make a cache cheap after all.
    fn expensive(&self, _project: &Project, _sharing: bool) -> Vec<String> {
        Vec::new()
    }
    /// Ignored files written once and never changed in place: a new version
    /// gets a new file. Where the filesystem cannot clone, a worktree on the
    /// same volume shares them with its source through hard links instead of
    /// copying them. Only list files observed to behave so, because a tool
    /// that rewrote one in place would change the source's copy too.
    fn write_once(&self, _project: &Project) -> Vec<String> {
        Vec::new()
    }
    /// Caches whose own tool restores them faster than a copy could carry them.
    /// Unlike [`Adapter::expensive`] ones, they stay behind in copy mode even
    /// when `.worktreeinclude` asks for them.
    fn reflink_only(&self, _project: &Project) -> Vec<String> {
        Vec::new()
    }
    /// Carried cache trees whose empty directories carry no state and can be
    /// omitted when cloning (for example Unity's `Library/`, where
    /// `BuildCache/` and `ShaderCache/` accumulate tens of thousands of empty
    /// hash buckets).
    fn prune_empty_dirs(&self, _project: &Project) -> Vec<String> {
        Vec::new()
    }
    /// Carried files that record the project's absolute path. The source path
    /// in them is rewritten to the new worktree after cloning.
    fn relocated(&self, _project: &Project) -> Vec<String> {
        Vec::new()
    }
    /// Databases an editor writes to while running. They are cloned before
    /// everything else and retried if they change, so keep this list short.
    fn volatile_files(&self, _project: &Project) -> Vec<String> {
        Vec::new()
    }
    fn running_editor(&self, _worktree: &Path, _project: &Project) -> Option<Editor> {
        None
    }
    /// Variables that keep engine tooling inside this worktree.
    fn environment(&self, _worktree: &Path, _project: &Project) -> Vec<(String, String)> {
        Vec::new()
    }
    /// Extra arguments for `git merge` when `finish` merges a branch back.
    fn merge_options(&self, _project: &Project) -> Vec<String> {
        Vec::new()
    }
}

pub fn adapters() -> &'static [&'static dyn Adapter] {
    &[&Unity, &Cargo, &Pnpm, &TypeScript]
}

/// The engines adapters exist for, as projects and `.multibox.toml` name them.
pub const ENGINES: [&str; 4] = ["unity", "cargo", "pnpm", "typescript"];

fn adapter_for(project: &Project) -> Option<&'static dyn Adapter> {
    match project.engine {
        "unity" => Some(&Unity),
        "cargo" => Some(&Cargo),
        "pnpm" => Some(&Pnpm),
        "typescript" => Some(&TypeScript),
        _ => None,
    }
}

/// Every project in the repository, across all adapters.
pub fn detect(worktree: &Path, tracked: &[&str]) -> Vec<Project> {
    adapters()
        .iter()
        .flat_map(|adapter| adapter.detect(worktree, tracked))
        .collect()
}

/// Whether a detected subproject lives inside a path excluded by `[carry].exclude`.
/// Excluding a vendored subproject (such as a third-party Unity package under
/// `Server/`) keeps it from competing for engine environment variables like
/// `UNITY_PROJECT_PATH` or triggering bogus editor/cache checks.
pub(crate) fn is_project_excluded(project: &Project, config: &Config) -> bool {
    if project.root.is_empty() || config.exclude.is_empty() {
        return false;
    }
    let mut builder = GitignoreBuilder::new("");
    for pattern in &config.exclude {
        let _ = builder.add_line(None, pattern);
    }
    builder.build().is_ok_and(|matcher| {
        matcher
            .matched_path_or_any_parents(&project.root, true)
            .is_ignore()
    })
}

/// The projects of engines `config` leaves on and does not exclude by root path.
pub fn detect_enabled(worktree: &Path, tracked: &[&str], config: &Config) -> Vec<Project> {
    let mut projects = detect(worktree, tracked);
    projects.retain(|project| {
        config.engine_enabled(project.engine) && !is_project_excluded(project, config)
    });
    projects
}

pub fn includes(project: &Project) -> Vec<String> {
    adapter_for(project).map_or_else(Vec::new, |adapter| adapter.includes(project))
}

pub fn excludes(project: &Project) -> Vec<String> {
    adapter_for(project).map_or_else(Vec::new, |adapter| adapter.excludes(project))
}

pub fn expensive(project: &Project, sharing: bool) -> Vec<String> {
    adapter_for(project).map_or_else(Vec::new, |adapter| adapter.expensive(project, sharing))
}

pub fn write_once(project: &Project) -> Vec<String> {
    adapter_for(project).map_or_else(Vec::new, |adapter| adapter.write_once(project))
}

pub fn reflink_only(project: &Project) -> Vec<String> {
    adapter_for(project).map_or_else(Vec::new, |adapter| adapter.reflink_only(project))
}

pub fn prune_empty_dirs(project: &Project) -> Vec<String> {
    adapter_for(project).map_or_else(Vec::new, |adapter| adapter.prune_empty_dirs(project))
}

pub fn relocated(project: &Project) -> Vec<String> {
    adapter_for(project).map_or_else(Vec::new, |adapter| adapter.relocated(project))
}

pub fn volatile_files(project: &Project) -> Vec<String> {
    adapter_for(project).map_or_else(Vec::new, |adapter| adapter.volatile_files(project))
}

/// Merge arguments the projects ask for, each once, in detection order.
pub fn merge_options(projects: &[Project]) -> Vec<String> {
    let mut options: Vec<String> = Vec::new();
    for project in projects {
        let Some(adapter) = adapter_for(project) else {
            continue;
        };
        for pair in adapter.merge_options(project).chunks(2) {
            if !options.chunks(2).any(|seen| seen == pair) {
                options.extend_from_slice(pair);
            }
        }
    }
    options
}

pub fn running_editor(worktree: &Path, project: &Project) -> Option<Editor> {
    adapter_for(project).and_then(|adapter| adapter.running_editor(worktree, project))
}

pub(crate) fn unity_datastore_in_use(worktree: &Path, project: &Project) -> bool {
    project.engine == "unity" && unity::datastore_in_use(&worktree.join(&project.root))
}

/// Marks any Unity project's `Library/` to be left behind when `target_commit`
/// uses a different major Unity release than the source worktree, avoiding a
/// costly clone of an incompatible cache before scanning or copying.
pub(crate) fn skip_incompatible_unity_caches(
    worktree: &Path,
    target_commit: &str,
    carry: bool,
    projects: &mut [Project],
) -> Vec<String> {
    let mut warnings = Vec::new();
    for project in projects
        .iter_mut()
        .filter(|project| project.engine == "unity")
    {
        let Some(source) = project.version.as_deref() else {
            continue;
        };
        let Some(target) = unity::editor_version_at_commit(worktree, target_commit, project) else {
            continue;
        };
        if !unity::major_version_differs(source, &target) {
            continue;
        }
        if !project.left_behind.iter().any(|path| path == "Library/") {
            project.left_behind.push("Library/".to_owned());
        }
        if carry && worktree.join(&project.root).join("Library").is_dir() {
            warnings.push(format!(
                "Unity {} left behind: the source is on {source}, but the target branch uses {target}",
                project.path("Library/")
            ));
        }
    }
    warnings
}

pub(crate) fn unity_cache_version_warning(worktree: &Path, project: &Project) -> Option<String> {
    let root = worktree.join(&project.root);
    if project.engine != "unity" || !root.join("Library").is_dir() {
        return None;
    }
    let source = project.version.as_deref()?;
    let target = unity::editor_version(&root)?;
    (source != target).then(|| {
        format!(
            "Unity Library at {} came from a project on {source}; this branch uses {target} and may reimport assets",
            root.display()
        )
    })
}

/// Environment for tools running in `worktree`. A variable claimed by two
/// projects is dropped: silently picking one could send commands to the wrong
/// editor, which is exactly what these variables exist to prevent.
pub fn environment(worktree: &Path, projects: &[Project]) -> Vec<(String, String)> {
    let found: Vec<(String, String)> = projects
        .iter()
        .filter_map(|project| Some((adapter_for(project)?, project)))
        .flat_map(|(adapter, project)| adapter.environment(worktree, project))
        .collect();
    found
        .iter()
        .filter(|(key, _)| found.iter().filter(|(other, _)| other == key).count() == 1)
        .cloned()
        .collect()
}

/// The environment of the worktree containing `dir`.
pub fn worktree_environment(dir: &Path) -> Result<Vec<(String, String)>> {
    let repo = Repo::discover(dir)?;
    let listed = git::output(&repo.worktree, &["ls-files", "-z"])?;
    let tracked: Vec<&str> = listed.split('\0').filter(|path| !path.is_empty()).collect();
    let config = Config::load(&repo.worktree);
    Ok(environment(
        &repo.worktree,
        &detect_enabled(&repo.worktree, &tracked, &config),
    ))
}

#[cfg(windows)]
pub(crate) fn process_alive(pid: u32) -> bool {
    use windows_sys::Win32::Foundation::{CloseHandle, STILL_ACTIVE};
    use windows_sys::Win32::System::Threading::{
        GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    };
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle.is_null() {
            return false;
        }
        let mut code = 0u32;
        let ok = GetExitCodeProcess(handle, &mut code);
        CloseHandle(handle);
        ok != 0 && code == STILL_ACTIVE as u32
    }
}

#[cfg(unix)]
pub(crate) fn process_alive(pid: u32) -> bool {
    unsafe { libc::kill(pid as libc::pid_t, 0) == 0 }
}
