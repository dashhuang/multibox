use crate::{Times, join, thread_count};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io;
use std::path::Path;
use std::sync::{Condvar, Mutex};
use std::time::SystemTime;

/// What to do with a path found while walking a tree.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Decision {
    /// Take this entry. For a directory, keep walking it.
    Include,
    /// Skip this entry and everything below it.
    Exclude,
    /// Directories only: walk it, but only create it if something inside is taken.
    Descend,
}

pub trait TreeFilter: Sync {
    fn check(&self, rel: &str, is_dir: bool) -> Decision;

    /// Whether every path strictly below `dir` is guaranteed to be included
    /// by this filter (no exclusion or refusal pattern can match inside it).
    /// Returning `false` is always safe and causes the directory to be cloned
    /// entry by entry.
    fn includes_subtree(&self, _dir: &str) -> bool {
        false
    }

    /// Whether an empty directory at `dir` (containing no included files or
    /// links anywhere beneath it) should still be created in the destination.
    /// Defaults to `true`; cache trees whose empty hash buckets carry no state
    /// can return `false` to avoid creating and deleting tens of thousands of
    /// empty directories.
    fn keep_empty_dirs(&self, _dir: &str) -> bool {
        true
    }
}

impl<F: Fn(&str, bool) -> Decision + Sync> TreeFilter for F {
    fn check(&self, rel: &str, is_dir: bool) -> Decision {
        self(rel, is_dir)
    }
}

/// Input to [`scan`]. All paths are relative to the source root and use `/`.
pub struct ScanRequest<'a> {
    /// Individual files the caller already knows about, with their expected size.
    pub files: Vec<(String, u64)>,
    /// Paths that may be symbolic links; they are classified on disk.
    pub links: Vec<String>,
    /// Directories to walk.
    pub trees: Vec<String>,
    /// Applied to every entry found under `trees`.
    pub filter: &'a dyn TreeFilter,
    pub threads: Option<usize>,
}

#[derive(Clone, Debug)]
pub struct FileEntry {
    pub rel: String,
    pub size: u64,
    /// Known for files found on disk; absent for ones the caller listed.
    pub modified: Option<SystemTime>,
    /// Written once and never changed in place, so [`crate::execute`] may
    /// hard-link it to the source instead of copying it. Callers set this.
    pub shared: bool,
}

#[derive(Clone, Debug)]
pub struct DirEntry {
    pub rel: String,
    pub times: Option<Times>,
}

#[derive(Clone, Debug)]
pub struct LinkEntry {
    pub rel: String,
}

/// Everything [`crate::execute`] will create.
#[derive(Clone, Debug, Default)]
pub struct Manifest {
    pub dirs: Vec<DirEntry>,
    pub files: Vec<FileEntry>,
    pub links: Vec<LinkEntry>,
    pub bytes: u64,
    /// Entries that could not be represented or read during the scan.
    pub skipped: Vec<String>,
    /// Directories whose entire source subtree is included in this manifest
    /// (regular files and subdirectories only, with no exclusions, symlinks, or
    /// unreadable entries). Platforms with recursive directory reflinks can
    /// clone these in one call instead of file by file.
    pub whole_dirs: Vec<String>,
}

impl Manifest {
    /// Drops `rel` and every ancestor directory of `rel` from `whole_dirs`, so
    /// callers that pull individual files out of the manifest (such as volatile
    /// databases cloned ahead of the rest) never let a directory clone touch
    /// them again.
    pub fn exclude_whole_ancestors(&mut self, rel: &str) {
        if self.whole_dirs.is_empty() {
            return;
        }
        self.whole_dirs.retain(|dir| {
            dir != rel
                && !rel
                    .strip_prefix(dir.as_str())
                    .is_some_and(|rest| rest.starts_with('/'))
        });
    }
}

#[derive(Default)]
struct Found {
    dirs: Vec<DirEntry>,
    files: Vec<FileEntry>,
    links: Vec<LinkEntry>,
    skipped: Vec<String>,
    clean_dirs: Vec<(String, Vec<String>)>,
}

struct Queue {
    state: Mutex<(Vec<(String, bool)>, usize)>,
    wake: Condvar,
}

impl Queue {
    fn next(&self) -> Option<(String, bool)> {
        let mut state = self.state.lock().unwrap();
        loop {
            if let Some(item) = state.0.pop() {
                state.1 += 1;
                return Some(item);
            }
            if state.1 == 0 {
                self.wake.notify_all();
                return None;
            }
            state = self.wake.wait(state).unwrap();
        }
    }

    fn finish(&self, more: Vec<(String, bool)>) {
        let mut state = self.state.lock().unwrap();
        state.0.extend(more);
        state.1 -= 1;
        self.wake.notify_all();
    }
}

fn times_of(meta: &fs::Metadata) -> Option<Times> {
    Some(Times {
        modified: meta.modified().ok()?,
        created: meta.created().ok(),
    })
}

fn walk_dir(
    root: &Path,
    rel: &str,
    inherited_subtree: bool,
    filter: &dyn TreeFilter,
    found: &mut Found,
    more: &mut Vec<(String, bool)>,
) {
    let entries = match fs::read_dir(join(root, rel)) {
        Ok(entries) => entries,
        Err(err) => {
            found.skipped.push(format!("{rel}: {err}"));
            return;
        }
    };
    let subtree_included = inherited_subtree
        || (!rel.is_empty()
            && filter.check(rel, true) == Decision::Include
            && filter.includes_subtree(rel));
    let mut clean = subtree_included;
    let mut child_dirs = Vec::new();
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(err) => {
                found.skipped.push(format!("{rel}: {err}"));
                clean = false;
                continue;
            }
        };
        let Ok(name) = entry.file_name().into_string() else {
            found.skipped.push(format!(
                "{rel}/{:?}: name is not unicode",
                entry.file_name()
            ));
            clean = false;
            continue;
        };
        let child = if rel.is_empty() {
            name
        } else {
            format!("{rel}/{name}")
        };
        let Ok(meta) = entry.metadata() else {
            found.skipped.push(format!("{child}: unreadable"));
            clean = false;
            continue;
        };
        let kind = meta.file_type();
        if kind.is_symlink() {
            clean = false;
            if subtree_included || filter.check(&child, false) == Decision::Include {
                found.links.push(LinkEntry { rel: child });
            }
        } else if kind.is_dir() {
            let decision = if subtree_included {
                Decision::Include
            } else {
                filter.check(&child, true)
            };
            match decision {
                Decision::Include => {
                    if clean {
                        child_dirs.push(child.clone());
                    }
                    found.dirs.push(DirEntry {
                        rel: child.clone(),
                        times: times_of(&meta),
                    });
                    more.push((child, subtree_included));
                }
                Decision::Descend => {
                    clean = false;
                    more.push((child, false));
                }
                Decision::Exclude => {
                    clean = false;
                }
            }
        } else {
            if !kind.is_file() {
                clean = false;
            }
            if subtree_included || filter.check(&child, false) == Decision::Include {
                found.files.push(FileEntry {
                    rel: child,
                    size: meta.len(),
                    modified: meta.modified().ok(),
                    shared: false,
                });
            } else {
                clean = false;
            }
        }
    }
    if clean {
        found.clean_dirs.push((rel.to_owned(), child_dirs));
    }
}

fn walk_trees(root: &Path, req: &ScanRequest<'_>, threads: usize) -> Vec<Found> {
    let initial: Vec<(String, bool)> = req.trees.iter().map(|rel| (rel.clone(), false)).collect();
    let queue = Queue {
        state: Mutex::new((initial, 0)),
        wake: Condvar::new(),
    };
    std::thread::scope(|scope| {
        let workers: Vec<_> = (0..threads)
            .map(|_| {
                scope.spawn(|| {
                    let mut found = Found::default();
                    while let Some((rel, subtree_included)) = queue.next() {
                        let mut more = Vec::new();
                        walk_dir(
                            root,
                            &rel,
                            subtree_included,
                            req.filter,
                            &mut found,
                            &mut more,
                        );
                        queue.finish(more);
                    }
                    found
                })
            })
            .collect();
        workers
            .into_iter()
            .map(|worker| worker.join().expect("scan worker panicked"))
            .collect()
    })
}

/// Collects the times of `rels` from disk, in parallel.
fn stat_dirs(root: &Path, rels: Vec<String>, threads: usize) -> Vec<DirEntry> {
    let cursor = std::sync::atomic::AtomicUsize::new(0);
    let rels = &rels;
    let cursor = &cursor;
    std::thread::scope(|scope| {
        let workers: Vec<_> = (0..threads)
            .map(|_| {
                scope.spawn(move || {
                    let mut out = Vec::new();
                    loop {
                        let start = cursor.fetch_add(128, std::sync::atomic::Ordering::Relaxed);
                        if start >= rels.len() {
                            return out;
                        }
                        for rel in &rels[start..(start + 128).min(rels.len())] {
                            let times = fs::metadata(join(root, rel))
                                .ok()
                                .and_then(|meta| times_of(&meta));
                            out.push(DirEntry {
                                rel: rel.clone(),
                                times,
                            });
                        }
                    }
                })
            })
            .collect();
        workers
            .into_iter()
            .flat_map(|worker| worker.join().expect("scan worker panicked"))
            .collect()
    })
}

/// Expands `req` into a [`Manifest`]. Unreadable entries end up in
/// [`Manifest::skipped`] instead of failing the whole scan.
pub fn scan(src_root: &Path, req: &ScanRequest<'_>) -> io::Result<Manifest> {
    let root = fs::canonicalize(src_root)?;
    let threads = thread_count(req.threads);
    let mut manifest = Manifest::default();
    let mut dirs: HashMap<String, DirEntry> = HashMap::new();
    let mut clean_dirs: HashMap<String, Vec<String>> = HashMap::new();

    for found in walk_trees(&root, req, threads) {
        manifest.files.extend(found.files);
        manifest.links.extend(found.links);
        manifest.skipped.extend(found.skipped);
        for dir in found.dirs {
            dirs.insert(dir.rel.clone(), dir);
        }
        for (rel, children) in found.clean_dirs {
            clean_dirs.insert(rel, children);
        }
    }
    manifest
        .files
        .extend(req.files.iter().map(|(rel, size)| FileEntry {
            rel: rel.clone(),
            size: *size,
            modified: None,
            shared: false,
        }));
    for rel in &req.links {
        match fs::symlink_metadata(join(&root, rel)) {
            Ok(meta) if meta.file_type().is_symlink() => {
                manifest.links.push(LinkEntry { rel: rel.clone() });
            }
            // A tracked link checked out as a plain file (core.symlinks=false).
            Ok(meta) => manifest.files.push(FileEntry {
                rel: rel.clone(),
                size: meta.len(),
                modified: meta.modified().ok(),
                shared: false,
            }),
            Err(_) => {}
        }
    }

    manifest.files.sort_unstable_by(|a, b| a.rel.cmp(&b.rel));
    manifest.files.dedup_by(|a, b| a.rel == b.rel);
    manifest.links.sort_unstable_by(|a, b| a.rel.cmp(&b.rel));
    manifest.links.dedup_by(|a, b| a.rel == b.rel);
    manifest.bytes = manifest.files.iter().map(|file| file.size).sum();

    let mut parents = HashSet::new();
    let leaves = manifest
        .files
        .iter()
        .map(|file| file.rel.as_str())
        .chain(manifest.links.iter().map(|link| link.rel.as_str()));
    for leaf in leaves {
        let mut path = leaf;
        while let Some((parent, _)) = path.rsplit_once('/') {
            if !parents.insert(parent.to_owned()) {
                break;
            }
            path = parent;
        }
    }
    if !clean_dirs.is_empty() {
        // Explicit file/link requests must never be folded into a directory clone.
        for path in req
            .files
            .iter()
            .map(|(rel, _)| rel.as_str())
            .chain(req.links.iter().map(String::as_str))
        {
            let mut cur = path;
            clean_dirs.remove(cur);
            while let Some((parent, _)) = cur.rsplit_once('/') {
                clean_dirs.remove(parent);
                cur = parent;
            }
        }
        let mut candidates: Vec<String> = clean_dirs
            .keys()
            .filter(|rel| dirs.contains_key(rel.as_str()) || parents.contains(rel.as_str()))
            .cloned()
            .collect();
        // Propagate bottom-up so a directory is whole-cloneable only when every
        // subdirectory beneath it is too. Run before pruning empty cache
        // directories so an empty clean bucket does not block a parent's
        // recursive directory clone.
        candidates.sort_unstable_by_key(|rel| {
            std::cmp::Reverse(rel.bytes().filter(|byte| *byte == b'/').count())
        });
        let mut whole = HashSet::new();
        for rel in candidates {
            if let Some(children) = clean_dirs.get(&rel) {
                if children.iter().all(|child| whole.contains(child.as_str())) {
                    whole.insert(rel);
                }
            }
        }
        let mut whole_dirs: Vec<String> = whole
            .into_iter()
            .filter(|rel| parents.contains(rel) || req.filter.keep_empty_dirs(rel))
            .collect();
        whole_dirs.sort_unstable();
        manifest.whole_dirs = whole_dirs;
    }

    dirs.retain(|rel, _| parents.contains(rel) || req.filter.keep_empty_dirs(rel));
    let unknown = parents
        .into_iter()
        .filter(|parent| !dirs.contains_key(parent))
        .collect();
    manifest.dirs = dirs.into_values().collect();
    manifest.dirs.extend(stat_dirs(&root, unknown, threads));
    Ok(manifest)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct PruneCacheFilter;

    impl TreeFilter for PruneCacheFilter {
        fn check(&self, _rel: &str, _is_dir: bool) -> Decision {
            Decision::Include
        }

        fn includes_subtree(&self, dir: &str) -> bool {
            dir == "cache" || dir.starts_with("cache/")
        }

        fn keep_empty_dirs(&self, dir: &str) -> bool {
            dir != "cache" && !dir.starts_with("cache/")
        }
    }

    #[test]
    fn prunes_empty_cache_dirs_while_keeping_non_empty_and_non_cache_dirs() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        fs::create_dir_all(root.join("cache/00/nonempty")).unwrap();
        fs::create_dir_all(root.join("cache/00/empty")).unwrap();
        fs::create_dir_all(root.join("cache/01/deep/empty")).unwrap();
        fs::create_dir_all(root.join("assets/empty_folder")).unwrap();
        fs::write(root.join("cache/00/nonempty/a.bin"), "data").unwrap();
        fs::write(root.join("assets/keep.txt"), "ok").unwrap();

        let manifest = scan(
            root,
            &ScanRequest {
                files: Vec::new(),
                links: Vec::new(),
                trees: vec!["cache".to_owned(), "assets".to_owned()],
                filter: &PruneCacheFilter,
                threads: Some(2),
            },
        )
        .unwrap();

        let dir_rels: HashSet<&str> = manifest.dirs.iter().map(|d| d.rel.as_str()).collect();
        assert!(dir_rels.contains("cache"));
        assert!(dir_rels.contains("cache/00"));
        assert!(dir_rels.contains("cache/00/nonempty"));
        assert!(!dir_rels.contains("cache/00/empty"));
        assert!(!dir_rels.contains("cache/01"));
        assert!(!dir_rels.contains("cache/01/deep"));
        assert!(!dir_rels.contains("cache/01/deep/empty"));
        assert!(dir_rels.contains("assets"));
        assert!(dir_rels.contains("assets/empty_folder"));

        // An empty clean subdir inside `cache` must not block whole-dir cloning
        // of its non-empty parent, while the pruned empty subdirs themselves are
        // omitted from `whole_dirs`.
        assert!(manifest.whole_dirs.contains(&"cache".to_owned()));
        assert!(manifest.whole_dirs.contains(&"cache/00".to_owned()));
        assert!(!manifest.whole_dirs.contains(&"cache/00/empty".to_owned()));
        assert!(!manifest.whole_dirs.contains(&"cache/01".to_owned()));
    }
}
