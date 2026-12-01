use crate::adapter::{self, Project};
use crate::config::{CONFIG_FILE, Config};
use crate::git::{self, Repo};
use crate::index::Index;
use crate::rules::Rules;
use crate::{Error, Result};
use multibox_clone::{Manifest, ScanRequest, scan};
use std::collections::HashSet;
use std::fs;
use std::path::Path;

/// What a new worktree will receive, before anything is written.
pub struct Plan {
    pub repo: Repo,
    /// The source index, when it can be reused.
    pub index: Option<Index>,
    /// Why the source index cannot be reused.
    pub index_problem: Option<String>,
    pub projects: Vec<Project>,
    pub manifest: Manifest,
    pub summary: PlanSummary,
    /// Ignored directories the rules asked for that an adapter refused to
    /// carry in this mode.
    pub refused: Vec<String>,
    /// The source's `.multibox.toml`.
    pub config: Config,
    /// Tracked paths that differ between the source HEAD and the target commit,
    /// skipped from cloning so `git reset --hard` checks them out directly.
    pub(crate) skipped_tracked: HashSet<String>,
    /// Planning-time notices (for example caches left behind across major
    /// engine versions).
    pub warnings: Vec<String>,
    /// Ignored cache roots (directories or files, excluding `.multibox.toml`)
    /// selected for carrying. Empty when no ignored caches will be copied.
    pub(crate) carried_cache_roots: Vec<String>,
    /// Top-level untracked entries in the source worktree, when queried.
    pub(crate) untracked_entries: Option<Vec<String>>,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct PlanSummary {
    pub tracked_files: u64,
    pub tracked_bytes: u64,
    pub cached_files: u64,
    pub cached_bytes: u64,
    /// Cached files hard-linked to the source rather than copied.
    pub shared_files: u64,
    pub shared_bytes: u64,
}

/// Top-level ignored entries of `worktree`. `--directory` stops git at the
/// outermost ignored directory, so huge caches are named but never walked here.
fn ignored_entries(worktree: &Path) -> Result<Vec<String>> {
    let out = git::output(
        worktree,
        &[
            "ls-files",
            "-z",
            "--others",
            "--ignored",
            "--exclude-standard",
            "--directory",
        ],
    )?;
    Ok(out
        .split('\0')
        .filter(|entry| !entry.is_empty())
        .map(str::to_owned)
        .collect())
}

/// Top-level untracked entries of `worktree`. `--directory` stops at the
/// outermost untracked directory, matching `ignored_entries`.
fn untracked_entries(worktree: &Path) -> Option<Vec<String>> {
    let out = git::output(
        worktree,
        &[
            "ls-files",
            "-z",
            "--others",
            "--exclude-standard",
            "--directory",
        ],
    )
    .ok()?;
    Some(
        out.split('\0')
            .filter(|entry| !entry.is_empty())
            .map(str::to_owned)
            .collect(),
    )
}

fn taint_ancestors(tainted: &mut HashSet<String>, path: &str) {
    let trimmed = path.trim_end_matches('/');
    if trimmed.is_empty() {
        return;
    }
    tainted.insert(trimmed.to_owned());
    let mut cur = trimmed;
    while let Some((parent, _)) = cur.rsplit_once('/') {
        if !tainted.insert(parent.to_owned()) {
            break;
        }
        cur = parent;
    }
}

/// Returns tracked directories whose entire subtree consists exclusively of
/// regular tracked files that match the target commit (no skipped diffs,
/// symlinks, submodules, sparse holes, ignored entries, untracked entries,
/// volatile databases, relocated files, or local `.multibox.toml`).
fn collect_tracked_whole_dirs(
    index: &Index,
    skipped_tracked: &HashSet<String>,
    ignored: &[String],
    untracked: &[String],
    projects: &[Project],
) -> Vec<String> {
    let mut tainted = HashSet::new();
    taint_ancestors(&mut tainted, CONFIG_FILE);
    for path in skipped_tracked {
        taint_ancestors(&mut tainted, path);
    }
    for entry in ignored {
        taint_ancestors(&mut tainted, entry);
    }
    for entry in untracked {
        taint_ancestors(&mut tainted, entry);
    }
    for file in projects.iter().flat_map(adapter::volatile_files) {
        taint_ancestors(&mut tainted, &file);
    }
    let relocated_patterns: Vec<String> = projects.iter().flat_map(adapter::relocated).collect();
    let relocated_rules = if relocated_patterns.is_empty() {
        None
    } else {
        Rules::new(&relocated_patterns).ok()
    };
    for entry in &index.entries {
        if entry.skip_worktree
            || entry.is_gitlink()
            || entry.is_symlink()
            || (entry.stage != 0 && entry.stage != 2)
            || relocated_rules
                .as_ref()
                .is_some_and(|rules| rules.includes(&entry.path, false))
        {
            taint_ancestors(&mut tainted, &entry.path);
        }
    }

    let mut clean = HashSet::new();
    for entry in &index.entries {
        if entry.skip_worktree
            || entry.is_gitlink()
            || entry.is_symlink()
            || (entry.stage != 0 && entry.stage != 2)
            || skipped_tracked.contains(entry.path.as_str())
        {
            continue;
        }
        let mut cur = entry.path.as_str();
        while let Some((parent, _)) = cur.rsplit_once('/') {
            if tainted.contains(parent) || !clean.insert(parent.to_owned()) {
                break;
            }
            cur = parent;
        }
    }
    clean.into_iter().collect()
}

fn read_index(repo: &Repo) -> (Option<Index>, Option<String>) {
    match Index::read(&repo.index_path(), repo.hash_len) {
        Ok(index) => (Some(index), None),
        Err(err) if err.is_unsupported() => (None, Some(err.to_string())),
        Err(err) => (None, Some(format!("unreadable index: {err}"))),
    }
}

fn diff_tracked_paths(worktree: &Path, source_head: &str, target_commit: &str) -> HashSet<String> {
    let Ok(out) = git::output(
        worktree,
        &[
            "diff-tree",
            "-r",
            "--no-renames",
            "--name-only",
            "-z",
            source_head,
            target_commit,
        ],
    ) else {
        return HashSet::new();
    };
    out.split('\0')
        .filter(|path| !path.is_empty())
        .map(str::to_owned)
        .collect()
}

/// Lists every file a new worktree should get from `source`, without writing.
/// With `carry` off, only tracked files are selected. `frugal` skips caches
/// that are only worth carrying when cloning is free. `share` marks the
/// carried files adapters know to be written once, for a hard link.
pub fn build_plan(
    source: &Path,
    carry: bool,
    frugal: bool,
    share: bool,
    threads: Option<usize>,
) -> Result<Plan> {
    build_plan_for_target(source, None, carry, frugal, share, threads)
}

/// Like [`build_plan`], taking the target commit the new worktree will check
/// out so differing tracked files and incompatible major-version engine caches
/// can be skipped before scanning or cloning.
pub(crate) fn build_plan_for_target(
    source: &Path,
    target_commit: Option<&str>,
    carry: bool,
    frugal: bool,
    share: bool,
    threads: Option<usize>,
) -> Result<Plan> {
    let repo = Repo::discover(source)?;
    let (index, index_problem) = read_index(&repo);

    // Project detection must not depend on the index being reusable: caches
    // are still worth carrying when git has to do the checkout itself.
    let listed;
    let tracked: Vec<&str> = match &index {
        Some(index) => index
            .entries
            .iter()
            .filter(|entry| entry.stage == 0 || entry.stage == 2)
            .map(|entry| entry.path.as_str())
            .collect(),
        None => {
            listed = git::output(&repo.worktree, &["ls-files", "-z"])?;
            listed.split('\0').filter(|path| !path.is_empty()).collect()
        }
    };
    let config = Config::load(&repo.worktree);
    let source_head = target_commit.and_then(|_| {
        git::output(
            &repo.worktree,
            &["rev-parse", "--verify", "--quiet", "HEAD^{commit}"],
        )
        .ok()
        .map(|oid| oid.trim().to_owned())
    });
    let cross_commit = target_commit.filter(|target| source_head.as_deref() != Some(*target));
    let query_ignored = carry || index.is_some();
    let query_untracked = index.is_some();
    let (skipped_tracked, ignored_result, untracked) = std::thread::scope(|scope| {
        let diff_handle = match (source_head.as_deref(), cross_commit) {
            (Some(head), Some(target)) if index.is_some() => {
                let wt = &repo.worktree;
                Some(scope.spawn(move || diff_tracked_paths(wt, head, target)))
            }
            _ => None,
        };
        let ignored_handle = if query_ignored {
            let wt = &repo.worktree;
            Some(scope.spawn(move || ignored_entries(wt)))
        } else {
            None
        };
        let untracked_handle = if query_untracked {
            let wt = &repo.worktree;
            Some(scope.spawn(move || untracked_entries(wt)))
        } else {
            None
        };
        let skipped = diff_handle
            .map(|h| h.join().expect("diff-tree worker panicked"))
            .unwrap_or_default();
        let ignored = ignored_handle.map(|h| h.join().expect("ignored-entries worker panicked"));
        let untracked =
            untracked_handle.and_then(|h| h.join().expect("untracked-entries worker panicked"));
        (skipped, ignored, untracked)
    });
    let ignored_list = match ignored_result {
        Some(Ok(list)) => Some(list),
        Some(Err(err)) if carry => return Err(err),
        Some(Err(_)) | None => None,
    };
    let mut projects = adapter::detect_enabled(&repo.worktree, &tracked, &config);
    let warnings = match cross_commit {
        Some(target) => {
            adapter::skip_incompatible_unity_caches(&repo.worktree, target, carry, &mut projects)
        }
        None => Vec::new(),
    };
    let rules = Rules::load(&repo.worktree, &projects, frugal, share, &config)?;
    let local_config = config.found && !tracked.contains(&CONFIG_FILE);

    let mut files = Vec::new();
    let mut links = Vec::new();
    let mut seen = HashSet::new();
    if let Some(index) = &index {
        for entry in &index.entries {
            if entry.skip_worktree
                || entry.is_gitlink()
                || skipped_tracked.contains(entry.path.as_str())
                || !seen.insert(entry.path.as_str())
            {
                continue;
            }
            if entry.is_symlink() {
                links.push(entry.path.clone());
            } else {
                files.push((entry.path.clone(), u64::from(entry.size)));
            }
        }
    }
    let tracked_files = files.len() as u64;
    let tracked_bytes: u64 = files.iter().map(|(_, size)| size).sum();

    let mut trees = Vec::new();
    let mut refused = Vec::new();
    let mut carried_cache_roots = Vec::new();
    if carry {
        if let Some(entries) = ignored_list.as_deref() {
            for entry in entries {
                if let Some(dir) = entry.strip_suffix('/') {
                    if rules.refuses(dir, true) {
                        refused.push(dir.to_owned());
                    }
                    if multibox_clone::TreeFilter::check(&rules, dir, true)
                        != multibox_clone::Decision::Exclude
                    {
                        trees.push(dir.to_owned());
                        carried_cache_roots.push(dir.to_owned());
                    }
                } else if rules.includes(entry, false) {
                    let size = fs::metadata(repo.worktree.join(entry)).map_or(0, |meta| meta.len());
                    files.push((entry.clone(), size));
                    if entry != CONFIG_FILE {
                        carried_cache_roots.push(entry.clone());
                    }
                }
            }
        }
    }
    // A configuration kept out of git still applies to commands run in the new
    // worktree, such as `finish`.
    if local_config && !files.iter().any(|(path, _)| path == CONFIG_FILE) {
        if let Ok(meta) = fs::metadata(repo.worktree.join(CONFIG_FILE)) {
            files.push((CONFIG_FILE.to_owned(), meta.len()));
        }
    }

    // Outermost first, so a report names the one a user would recognise.
    refused.sort_by_key(|dir| (dir.matches('/').count(), dir.clone()));

    let mut manifest = scan(
        &repo.worktree,
        &ScanRequest {
            files,
            links,
            trees,
            filter: &rules,
            threads,
        },
    )
    .map_err(|err| Error::new(format!("cannot scan {}: {err}", repo.worktree.display())))?;

    if let (Some(index), Some(ignored), Some(untracked)) =
        (&index, ignored_list.as_deref(), untracked.as_deref())
    {
        let tracked_whole =
            collect_tracked_whole_dirs(index, &skipped_tracked, ignored, untracked, &projects);
        if !tracked_whole.is_empty() {
            manifest.whole_dirs.extend(tracked_whole);
            manifest.whole_dirs.sort_unstable();
            manifest.whole_dirs.dedup();
        }
    }

    // Tracked files are edited, so only caches are ever shared.
    let (mut shared_files, mut shared_bytes) = (0, 0);
    if share {
        let tracked: HashSet<&str> = tracked.iter().copied().collect();
        for file in &mut manifest.files {
            if !tracked.contains(file.rel.as_str()) && rules.shares(&file.rel) {
                file.shared = true;
                shared_files += 1;
                shared_bytes += file.size;
            }
        }
    }

    let cached_files = (manifest.files.len() as u64).saturating_sub(tracked_files);
    let summary = PlanSummary {
        tracked_files,
        tracked_bytes,
        cached_files,
        cached_bytes: manifest.bytes.saturating_sub(tracked_bytes),
        shared_files,
        shared_bytes,
    };
    Ok(Plan {
        repo,
        index,
        index_problem,
        projects,
        manifest,
        summary,
        refused,
        config,
        skipped_tracked,
        warnings,
        carried_cache_roots,
        untracked_entries: untracked,
    })
}
