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
    /// For every carried cache, the entries of the source's ignored listing
    /// that hold it, without a trailing `/`; one list per distinct set. A path
    /// may sit in several, as git lists both a directory whose contents are
    /// all ignored and an ignored directory inside it.
    pub(crate) carried_root_groups: Vec<Vec<String>>,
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

/// Groups the carried paths of `manifest` by the `roots` they lie in; see
/// [`Plan::carried_root_groups`]. Tracked files are not carried: whatever the
/// new worktree's branch does not track, `git reset --hard` removes.
fn carried_root_groups(roots: &[String], manifest: &Manifest) -> Vec<Vec<String>> {
    if roots.is_empty() {
        return Vec::new();
    }
    let roots: HashSet<&str> = roots
        .iter()
        .map(|root| root.trim_end_matches('/'))
        .collect();
    let mut groups: HashSet<Vec<&str>> = HashSet::new();
    let mut visit = |rel: &str| {
        let mut holding = Vec::new();
        let mut path = rel;
        loop {
            if let Some(root) = roots.get(path) {
                holding.push(*root);
            }
            match path.rsplit_once('/') {
                Some((parent, _)) => path = parent,
                None => break,
            }
        }
        // Everything found by walking a root lies in one. A path in none is
        // tracked, such as a link git checked out as a plain file because
        // the volume has no links: `git reset --hard` deals with it.
        if !holding.is_empty() {
            groups.insert(holding);
        }
    };
    for file in &manifest.files {
        // Files found on disk come from walking a root. Listed ones are
        // tracked, the local configuration, or ignored files that are roots
        // themselves.
        if file.modified.is_some() || roots.contains(file.rel.as_str()) {
            visit(&file.rel);
        }
    }
    for link in &manifest.links {
        if roots.contains(link.rel.as_str())
            || link
                .rel
                .match_indices('/')
                .any(|(at, _)| roots.contains(&link.rel[..at]))
        {
            visit(&link.rel);
        }
    }
    for dir in &manifest.whole_dirs {
        visit(dir);
    }
    let mut groups: Vec<Vec<String>> = groups
        .into_iter()
        .map(|group| group.into_iter().map(str::to_owned).collect())
        .collect();
    groups.sort();
    groups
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
    let skipped_tracked = match (source_head.as_deref(), cross_commit) {
        (Some(head), Some(target)) if index.is_some() => {
            diff_tracked_paths(&repo.worktree, head, target)
        }
        _ => HashSet::new(),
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
    let mut carried_roots = Vec::new();
    if carry {
        for entry in ignored_entries(&repo.worktree)? {
            if let Some(dir) = entry.strip_suffix('/') {
                if rules.refuses(dir, true) {
                    refused.push(dir.to_owned());
                }
                if multibox_clone::TreeFilter::check(&rules, dir, true)
                    != multibox_clone::Decision::Exclude
                {
                    trees.push(dir.to_owned());
                    carried_roots.push(entry);
                }
            } else if rules.includes(&entry, false) {
                let size = fs::metadata(repo.worktree.join(&entry)).map_or(0, |meta| meta.len());
                carried_roots.push(entry.clone());
                files.push((entry, size));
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

    let carried_root_groups = carried_root_groups(&carried_roots, &manifest);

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
        carried_root_groups,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use multibox_clone::{FileEntry, LinkEntry};
    use std::time::SystemTime;

    fn file(rel: &str, found: bool) -> FileEntry {
        FileEntry {
            rel: rel.to_owned(),
            size: 1,
            modified: found.then(SystemTime::now),
            shared: false,
        }
    }

    #[test]
    fn groups_carried_paths_by_the_roots_that_hold_them() {
        let roots: Vec<String> = [
            "client/Library/",
            "sub/",
            "sub/Deep/",
            "a.csproj",
            "unused/",
        ]
        .iter()
        .map(|root| (*root).to_owned())
        .collect();
        let manifest = Manifest {
            files: vec![
                file("client/Assets/tracked.txt", false),
                file("client/Library/ArtifactDB", true),
                file("client/Library/Artifacts/ab/abcd", true),
                file("sub/Deep/x.bin", true),
                file("a.csproj", false),
                file("docs/link-as-file", true),
                file(".multibox.toml", false),
            ],
            links: vec![
                LinkEntry {
                    rel: "tracked-link".to_owned(),
                },
                // A tracked link checked out as a file, found on disk.
                LinkEntry {
                    rel: "docs/link-as-file".to_owned(),
                },
                LinkEntry {
                    rel: "client/Library/link".to_owned(),
                },
            ],
            whole_dirs: vec!["client/Library/Artifacts".to_owned()],
            ..Manifest::default()
        };
        assert_eq!(
            carried_root_groups(&roots, &manifest),
            vec![
                vec!["a.csproj".to_owned()],
                vec!["client/Library".to_owned()],
                vec!["sub/Deep".to_owned(), "sub".to_owned()],
            ]
        );
    }

    #[test]
    fn nothing_carried_means_no_groups() {
        let manifest = Manifest {
            files: vec![file("client/Assets/tracked.txt", false)],
            ..Manifest::default()
        };
        assert!(carried_root_groups(&[], &manifest).is_empty());
        assert!(carried_root_groups(&["client/Library/".to_owned()], &manifest).is_empty());
    }
}
