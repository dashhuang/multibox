use crate::scan::{DirEntry, FileEntry, Manifest};
use crate::sys::{self, Capability, Outcome};
use crate::{join, thread_count};
use std::collections::HashSet;
use std::fs;
use std::io;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

const BATCH: usize = 64;

/// Whole-directory reflinks on APFS are split one level deeper above this size
/// so large caches (like `Library/Artifacts/00`..`ff`) run across threads, keep
/// progress responsive, and limit any fallback to a single subdirectory.
const WHOLE_DIR_SPLIT_FILES: usize = 2_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Strategy {
    /// Reflink when the volume supports it, copy otherwise.
    #[default]
    Auto,
    /// Always copy, even on a reflink-capable volume.
    Copy,
    /// Fail up front unless the volume supports reflinks.
    Reflink,
}

/// Live counters, safe to read from another thread while [`execute`] runs.
#[derive(Debug, Default)]
pub struct Progress {
    pub files: AtomicU64,
    pub bytes: AtomicU64,
}

#[derive(Default)]
pub struct Options<'a> {
    pub strategy: Strategy,
    pub threads: Option<usize>,
    pub progress: Option<&'a Progress>,
}

#[derive(Debug)]
pub struct Failure {
    pub path: String,
    pub error: io::Error,
}

#[derive(Debug, Default)]
pub struct Report {
    pub files: u64,
    pub bytes: u64,
    pub reflinked: u64,
    pub copied: u64,
    /// Shared files hard-linked to the source, and their size.
    pub hard_linked: u64,
    pub hard_linked_bytes: u64,
    /// Files where a reflink was attempted and refused, then copied instead.
    pub fallbacks: u64,
    /// Source files that disappeared between the scan and the clone.
    pub vanished: u64,
    pub dirs: u64,
    pub links: u64,
    pub failures: Vec<Failure>,
    pub elapsed: Duration,
    pub capability: Option<Capability>,
}

fn depth(rel: &str) -> usize {
    rel.bytes().filter(|byte| *byte == b'/').count()
}

/// Runs `job` for every item of `items` across `threads`.
fn parallel<T: Sync, S: Send>(
    items: &[T],
    threads: usize,
    batch: usize,
    state: impl Fn() -> S + Sync,
    job: impl Fn(&mut S, &T) + Sync,
) -> Vec<S> {
    let cursor = AtomicUsize::new(0);
    std::thread::scope(|scope| {
        let workers: Vec<_> = (0..threads.min(items.len().max(1)))
            .map(|_| {
                scope.spawn(|| {
                    let mut local = state();
                    loop {
                        let start = cursor.fetch_add(batch, Ordering::Relaxed);
                        if start >= items.len() {
                            return local;
                        }
                        for item in &items[start..(start + batch).min(items.len())] {
                            job(&mut local, item);
                        }
                    }
                })
            })
            .collect();
        workers
            .into_iter()
            .map(|worker| worker.join().expect("clone worker panicked"))
            .collect()
    })
}

fn create_dirs(dirs: &[&DirEntry], dst: &Path, threads: usize, failures: &Mutex<Vec<Failure>>) {
    let mut start = 0;
    while start < dirs.len() {
        let level = depth(&dirs[start].rel);
        let end = start
            + dirs[start..]
                .iter()
                .take_while(|dir| depth(&dir.rel) == level)
                .count();
        parallel(
            &dirs[start..end],
            threads,
            32,
            || (),
            |_, dir| match fs::create_dir(join(dst, &dir.rel)) {
                Ok(()) => {}
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
                Err(error) => failures.lock().unwrap().push(Failure {
                    path: dir.rel.clone(),
                    error,
                }),
            },
        );
        start = end;
    }
}

fn strip_verbatim(path: &Path) -> PathBuf {
    let text = path.to_string_lossy();
    PathBuf::from(text.strip_prefix(r"\\?\").unwrap_or(&text))
}

/// An absolute link into the source tree must follow the clone. Left alone it
/// would keep pointing at the source, and writes through the new tree would
/// change the original project.
fn rebase_link(target: &Path, src_root: &Path, dst_root: &Path) -> PathBuf {
    let plain_target = strip_verbatim(target);
    let plain_source = strip_verbatim(src_root);
    match plain_target.strip_prefix(&plain_source) {
        Ok(rest) => strip_verbatim(dst_root).join(rest),
        Err(_) => target.to_path_buf(),
    }
}

fn clone_link(src: &Path, dst: &Path, src_root: &Path, dst_root: &Path) -> io::Result<()> {
    let written = fs::read_link(src)?;
    // Compare where the link really leads, not how it is written: the target may
    // spell the source differently, for example with a Windows 8.3 short name.
    let resolved = if written.is_absolute() {
        fs::canonicalize(src).unwrap_or_else(|_| written.clone())
    } else {
        written.clone()
    };
    let rebased = rebase_link(&resolved, src_root, dst_root);
    let target = if rebased == resolved {
        written
    } else {
        rebased
    };
    sys::create_link(src, dst, &target)
}

#[derive(Default)]
struct Tally {
    reflinked: u64,
    copied: u64,
    hard_linked: u64,
    hard_linked_bytes: u64,
    fallbacks: u64,
    vanished: u64,
    failures: Vec<Failure>,
}

struct WholeUnit<'a> {
    rel: &'a str,
    files: Range<usize>,
    bytes: u64,
}

#[derive(Default)]
struct WholeTally {
    reflinked: u64,
    failed: Vec<usize>,
}

fn file_range_under(files: &[FileEntry], dir: &str) -> Range<usize> {
    let prefix = format!("{dir}/");
    let start = files.partition_point(|file| file.rel.as_str() < prefix.as_str());
    let end = start + files[start..].partition_point(|file| file.rel.starts_with(prefix.as_str()));
    start..end
}

fn has_child_dir(sorted_whole: &[&str], dir: &str) -> bool {
    let prefix = format!("{dir}/");
    let at = sorted_whole.partition_point(|entry| *entry < prefix.as_str());
    sorted_whole
        .get(at)
        .is_some_and(|entry| entry.starts_with(prefix.as_str()))
}

fn covered_by(rel: &str, selected: &HashSet<&str>) -> bool {
    if selected.contains(rel) {
        return true;
    }
    let mut cur = rel;
    while let Some((parent, _)) = cur.rsplit_once('/') {
        if selected.contains(parent) {
            return true;
        }
        cur = parent;
    }
    false
}

/// Picks non-overlapping clean subtrees to clone with a single directory
/// reflink call, splitting very large subtrees down to their children so work
/// stays parallel and fallbacks stay local.
fn select_whole_units(manifest: &Manifest) -> Vec<WholeUnit<'_>> {
    if manifest.whole_dirs.is_empty() || !manifest.files.is_sorted_by(|a, b| a.rel <= b.rel) {
        return Vec::new();
    }
    let mut sorted_whole: Vec<&str> = manifest.whole_dirs.iter().map(String::as_str).collect();
    sorted_whole.sort_unstable();
    sorted_whole.dedup();

    let mut top_down = sorted_whole.clone();
    top_down.sort_by_key(|rel| (depth(rel), *rel));

    let mut selected: HashSet<&str> = HashSet::new();
    let mut units = Vec::new();
    for dir in top_down {
        if covered_by(dir, &selected) {
            continue;
        }
        let range = file_range_under(&manifest.files, dir);
        if range.is_empty() {
            continue;
        }
        let slice = &manifest.files[range.clone()];
        if slice.iter().any(|file| file.shared) {
            continue;
        }
        if slice.len() > WHOLE_DIR_SPLIT_FILES && has_child_dir(&sorted_whole, dir) {
            continue;
        }
        let bytes = slice.iter().map(|file| file.size).sum();
        selected.insert(dir);
        units.push(WholeUnit {
            rel: dir,
            files: range,
            bytes,
        });
    }
    units
}

/// Materialises `manifest` under `dst_root`, which must already exist.
///
/// Per-file errors are collected in [`Report::failures`]; the call itself only
/// fails when the volumes cannot satisfy the requested [`Strategy`].
pub fn execute(
    manifest: &Manifest,
    src_root: &Path,
    dst_root: &Path,
    options: &Options<'_>,
) -> io::Result<Report> {
    let started = Instant::now();
    let src = fs::canonicalize(src_root)?;
    let dst = fs::canonicalize(dst_root)?;
    let threads = thread_count(options.threads);

    let mut capability = sys::probe(&src, &dst)?;
    match options.strategy {
        Strategy::Copy => capability.reflink = false,
        Strategy::Reflink if !capability.reflink => {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                format!(
                    "reflinks are unavailable between {} and {} ({})",
                    src.display(),
                    dst.display(),
                    capability.filesystem
                ),
            ));
        }
        _ => {}
    }

    let failures = Mutex::new(Vec::new());
    let whole_units = if cfg!(target_os = "macos") && capability.reflink {
        select_whole_units(manifest)
    } else {
        Vec::new()
    };

    let mut whole_reflinked = 0u64;
    let mut dirs_for_times: Vec<&DirEntry>;
    let mut per_file: Vec<&FileEntry>;
    let mut succeeded_whole: HashSet<&str> = HashSet::new();

    if whole_units.is_empty() {
        let mut dirs: Vec<&DirEntry> = manifest.dirs.iter().collect();
        dirs.sort_by_key(|dir| depth(&dir.rel));
        create_dirs(&dirs, &dst, threads, &failures);
        dirs_for_times = dirs;
        per_file = manifest.files.iter().collect();
    } else {
        let selected: HashSet<&str> = whole_units.iter().map(|unit| unit.rel).collect();
        let mut covered_file = vec![false; manifest.files.len()];
        for unit in &whole_units {
            covered_file[unit.files.clone()].fill(true);
        }

        let mut uncovered_dirs: Vec<&DirEntry> = manifest
            .dirs
            .iter()
            .filter(|dir| !covered_by(&dir.rel, &selected))
            .collect();
        uncovered_dirs.sort_by_key(|dir| depth(&dir.rel));
        create_dirs(&uncovered_dirs, &dst, threads, &failures);

        let indexed_units: Vec<(usize, &WholeUnit<'_>)> = whole_units.iter().enumerate().collect();
        let whole_tallies = parallel(
            &indexed_units,
            threads,
            1,
            WholeTally::default,
            |tally, (idx, unit)| {
                let from = join(&src, unit.rel);
                let to = join(&dst, unit.rel);
                // Guard against a dirty working tree replacing a tracked directory with a symlink.
                let is_real_dir =
                    fs::symlink_metadata(&from).is_ok_and(|meta| meta.file_type().is_dir());
                if is_real_dir && sys::clone_dir(&from, &to).is_ok() {
                    let count = unit.files.len() as u64;
                    tally.reflinked += count;
                    if let Some(progress) = options.progress {
                        progress.files.fetch_add(count, Ordering::Relaxed);
                        progress.bytes.fetch_add(unit.bytes, Ordering::Relaxed);
                    }
                } else {
                    tally.failed.push(*idx);
                }
            },
        );

        let mut fallback_indices = Vec::new();
        for tally in whole_tallies {
            whole_reflinked += tally.reflinked;
            fallback_indices.extend(tally.failed);
        }

        per_file = manifest
            .files
            .iter()
            .enumerate()
            .filter_map(|(idx, file)| (!covered_file[idx]).then_some(file))
            .collect();

        let fallback_set: HashSet<&str> = fallback_indices
            .iter()
            .map(|idx| whole_units[*idx].rel)
            .collect();
        succeeded_whole = selected
            .into_iter()
            .filter(|dir| !fallback_set.contains(dir))
            .collect();

        if !fallback_indices.is_empty() {
            let mut fallback_dirs: Vec<&DirEntry> = manifest
                .dirs
                .iter()
                .filter(|dir| covered_by(&dir.rel, &fallback_set))
                .collect();
            fallback_dirs.sort_by_key(|dir| depth(&dir.rel));
            create_dirs(&fallback_dirs, &dst, threads, &failures);
            uncovered_dirs.extend(fallback_dirs);
            for idx in fallback_indices {
                per_file.extend(manifest.files[whole_units[idx].files.clone()].iter());
            }
        }
        dirs_for_times = uncovered_dirs;
    }

    let tallies = parallel(&per_file, threads, BATCH, Tally::default, |tally, file| {
        let from = join(&src, &file.rel);
        let to = join(&dst, &file.rel);
        // A link only works within a volume. Any other refusal, such as the
        // filesystem's limit on links per file, falls back to a clone.
        if file.shared && capability.same_volume {
            match fs::hard_link(&from, &to) {
                Ok(()) => {
                    tally.hard_linked += 1;
                    tally.hard_linked_bytes += file.size;
                    if let Some(progress) = options.progress {
                        progress.files.fetch_add(1, Ordering::Relaxed);
                        progress.bytes.fetch_add(file.size, Ordering::Relaxed);
                    }
                    return;
                }
                Err(err) if err.kind() == io::ErrorKind::NotFound => {
                    tally.vanished += 1;
                    return;
                }
                Err(_) => {}
            }
        }
        match sys::clone_file(&from, &to, &capability) {
            Ok(Outcome::Reflinked) => tally.reflinked += 1,
            Ok(Outcome::Copied) => tally.copied += 1,
            Ok(Outcome::Fallback) => {
                tally.copied += 1;
                tally.fallbacks += 1;
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => tally.vanished += 1,
            Err(error) => tally.failures.push(Failure {
                path: file.rel.clone(),
                error,
            }),
        }
        if let Some(progress) = options.progress {
            progress.files.fetch_add(1, Ordering::Relaxed);
            progress.bytes.fetch_add(file.size, Ordering::Relaxed);
        }
    });

    let mut report = Report {
        files: manifest.files.len() as u64,
        bytes: manifest.bytes,
        reflinked: whole_reflinked,
        dirs: manifest.dirs.len() as u64,
        ..Report::default()
    };
    for tally in tallies {
        report.reflinked += tally.reflinked;
        report.copied += tally.copied;
        report.hard_linked += tally.hard_linked;
        report.hard_linked_bytes += tally.hard_linked_bytes;
        report.fallbacks += tally.fallbacks;
        report.vanished += tally.vanished;
        report.failures.extend(tally.failures);
    }

    for link in &manifest.links {
        if covered_by(&link.rel, &succeeded_whole) {
            report.links += 1;
            continue;
        }
        match clone_link(&join(&src, &link.rel), &join(&dst, &link.rel), &src, &dst) {
            Ok(()) => report.links += 1,
            Err(error) => report.failures.push(Failure {
                path: link.rel.clone(),
                error,
            }),
        }
    }

    // Children touch their parent's mtime, so directories go last and deepest first.
    dirs_for_times.sort_by_key(|dir| std::cmp::Reverse(depth(&dir.rel)));
    parallel(
        &dirs_for_times,
        threads,
        64,
        || (),
        |_, dir| {
            if let Some(times) = &dir.times {
                // Directory timestamps are best-effort: nothing relies on them for correctness.
                let _ = sys::set_dir_times(&join(&dst, &dir.rel), times);
            }
        },
    );

    report.failures.extend(failures.into_inner().unwrap());
    report.capability = Some(capability);
    report.elapsed = started.elapsed();
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rebases_links_into_the_source_tree() {
        let src = Path::new("/projects/game");
        let dst = Path::new("/work/feature");
        assert_eq!(
            rebase_link(Path::new("/projects/game/client/Assets"), src, dst),
            Path::new("/work/feature/client/Assets")
        );
    }

    #[test]
    fn leaves_other_links_alone() {
        let src = Path::new("/projects/game");
        let dst = Path::new("/work/feature");
        for target in ["/projects/gameplay/x", "/opt/sdk", "../relative"] {
            assert_eq!(rebase_link(Path::new(target), src, dst), Path::new(target));
        }
    }

    struct SubtreeFilter;

    impl crate::TreeFilter for SubtreeFilter {
        fn check(&self, rel: &str, _is_dir: bool) -> crate::Decision {
            if rel.ends_with(".lock") {
                crate::Decision::Exclude
            } else {
                crate::Decision::Include
            }
        }

        fn includes_subtree(&self, dir: &str) -> bool {
            dir == "cache/00" || dir == "cache/01" || dir == "cache/linked"
        }
    }

    #[test]
    fn whole_dir_cloning_copies_clean_subtrees_and_preserves_exclusions_and_cow() {
        let temp = tempfile::tempdir().unwrap();
        let src = temp.path().join("src");
        let dst = temp.path().join("dst");
        fs::create_dir_all(src.join("cache/00/nested")).unwrap();
        fs::create_dir_all(src.join("cache/01")).unwrap();
        fs::create_dir_all(src.join("cache/linked")).unwrap();
        fs::write(src.join("cache/00/a.dat"), "alpha").unwrap();
        fs::write(src.join("cache/00/nested/deep.dat"), "deep").unwrap();
        fs::write(src.join("cache/01/b.dat"), "beta").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink("a.dat", src.join("cache/00/rel-link")).unwrap();
        fs::write(src.join("cache/secret.lock"), "do not clone").unwrap();
        let canonical_src = fs::canonicalize(&src).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(canonical_src.join("cache/00"), src.join("cache/linked/ptr"))
            .unwrap();

        let manifest = crate::scan(
            &src,
            &crate::ScanRequest {
                files: Vec::new(),
                links: Vec::new(),
                trees: vec!["cache".to_owned()],
                filter: &SubtreeFilter,
                threads: Some(2),
            },
        )
        .unwrap();

        assert!(manifest.whole_dirs.contains(&"cache/00".to_owned()));
        assert!(manifest.whole_dirs.contains(&"cache/01".to_owned()));
        assert!(!manifest.whole_dirs.contains(&"cache".to_owned()));
        #[cfg(unix)]
        assert!(!manifest.whole_dirs.contains(&"cache/linked".to_owned()));

        fs::create_dir_all(&dst).unwrap();
        let progress = Progress::default();
        let report = execute(
            &manifest,
            &src,
            &dst,
            &Options {
                strategy: Strategy::Auto,
                threads: Some(2),
                progress: Some(&progress),
            },
        )
        .unwrap();

        assert!(report.failures.is_empty(), "{:?}", report.failures);
        assert_eq!(report.files, 3);
        assert_eq!(progress.files.load(Ordering::Relaxed), 3);
        assert_eq!(
            fs::read_to_string(dst.join("cache/00/a.dat")).unwrap(),
            "alpha"
        );
        assert_eq!(
            fs::read_to_string(dst.join("cache/00/nested/deep.dat")).unwrap(),
            "deep"
        );
        assert_eq!(
            fs::read_to_string(dst.join("cache/01/b.dat")).unwrap(),
            "beta"
        );
        assert!(!dst.join("cache/secret.lock").exists());

        // Copy-on-write isolation: mutating a whole-cloned file must leave src intact.
        fs::write(dst.join("cache/00/a.dat"), "mutated").unwrap();
        assert_eq!(
            fs::read_to_string(src.join("cache/00/a.dat")).unwrap(),
            "alpha"
        );

        #[cfg(unix)]
        {
            let rel = fs::read_link(dst.join("cache/00/rel-link")).unwrap();
            assert_eq!(rel, Path::new("a.dat"));
            let target = fs::read_link(dst.join("cache/linked/ptr")).unwrap();
            assert_eq!(target, fs::canonicalize(&dst).unwrap().join("cache/00"));
            assert_eq!(report.links, 2);
        }
    }

    #[test]
    fn whole_dir_fallback_handles_preexisting_directory() {
        let temp = tempfile::tempdir().unwrap();
        let src = temp.path().join("src");
        let dst = temp.path().join("dst");
        fs::create_dir_all(src.join("cache/00")).unwrap();
        fs::write(src.join("cache/00/a.dat"), "alpha").unwrap();
        fs::create_dir_all(dst.join("cache/00")).unwrap();

        let manifest = crate::scan(
            &src,
            &crate::ScanRequest {
                files: Vec::new(),
                links: Vec::new(),
                trees: vec!["cache".to_owned()],
                filter: &SubtreeFilter,
                threads: Some(2),
            },
        )
        .unwrap();
        let report = execute(&manifest, &src, &dst, &Options::default()).unwrap();
        assert!(report.failures.is_empty(), "{:?}", report.failures);
        assert_eq!(
            fs::read_to_string(dst.join("cache/00/a.dat")).unwrap(),
            "alpha"
        );
    }

    #[test]
    fn select_whole_units_splits_large_subtrees_and_skips_shared_files() {
        let mut files = Vec::new();
        for i in 0..=WHOLE_DIR_SPLIT_FILES {
            let bucket = if i % 2 == 0 { "00" } else { "01" };
            files.push(FileEntry {
                rel: format!("cache/{bucket}/f{i:04}"),
                size: 1,
                modified: None,
                shared: false,
            });
        }
        files.push(FileEntry {
            rel: "shared/a.dat".to_owned(),
            size: 1,
            modified: None,
            shared: true,
        });
        files.sort_unstable_by(|a, b| a.rel.cmp(&b.rel));
        let manifest = Manifest {
            dirs: Vec::new(),
            files,
            links: Vec::new(),
            bytes: 0,
            skipped: Vec::new(),
            whole_dirs: vec![
                "cache".to_owned(),
                "cache/00".to_owned(),
                "cache/01".to_owned(),
                "shared".to_owned(),
            ],
        };
        let units = select_whole_units(&manifest);
        let rels: Vec<&str> = units.iter().map(|unit| unit.rel).collect();
        assert_eq!(rels, ["cache/00", "cache/01"]);
    }
}
