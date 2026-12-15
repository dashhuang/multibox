use crate::adapter;
use crate::config::{CONFIG_FILE, Config};
use crate::foreground::ForegroundLease;
use crate::git::{self, Repo};
use crate::index::{Index, Stat};
use crate::lstat::{Lstat, time_parts};
use crate::plan::{Plan, PlanSummary, build_plan_for_target};
use crate::record::{self, Record};
use crate::rules::Rules;
use crate::{Error, Result};
use multibox_clone::{
    Capability, DirEntry, Manifest, Options, Progress, Report, Strategy, execute, free_space, probe,
};
use std::collections::HashSet;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

struct PhaseGuard<'a>(&'a dyn Observer);

impl<'a> PhaseGuard<'a> {
    fn start(observer: &'a dyn Observer, name: &str) -> Self {
        observer.phase_started(name);
        Self(observer)
    }
}

impl Drop for PhaseGuard<'_> {
    fn drop(&mut self) {
        self.0.phase_finished();
    }
}

/// How files reach the new worktree.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Mode {
    /// Reflink where possible, copy otherwise.
    #[default]
    Auto,
    Copy,
    Reflink,
}

pub struct AddOptions {
    /// Arguments for `git worktree add`, passed through verbatim.
    pub git_args: Vec<String>,
    /// The `<path>` among `git_args`.
    pub path: String,
    /// Worktree to clone from; defaults to the one containing `cwd`.
    pub from: Option<PathBuf>,
    pub mode: Mode,
    /// Carry ignored engine caches and `.worktreeinclude` matches.
    pub carry: bool,
    /// Report the plan and stop.
    pub dry_run: bool,
    pub threads: Option<usize>,
}

/// Receives progress from [`add`]. All methods have empty defaults, so an
/// embedding program only implements what it wants to surface.
pub trait Observer: Sync {
    fn note(&self, _message: &str) {}
    fn warn(&self, _message: &str) {}
    fn clone_started(&self, _files: u64, _bytes: u64, _progress: Arc<Progress>) {}
    fn clone_finished(&self) {}
    fn phase_started(&self, _name: &str) {}
    fn phase_finished(&self) {}
}

#[derive(Debug)]
pub struct AddOutcome {
    pub path: PathBuf,
    pub summary: PlanSummary,
    pub capability: Capability,
    /// False when the source index had to be discarded.
    pub reused_index: bool,
    pub report: Option<Report>,
    pub warnings: Vec<String>,
    /// Variables that keep engine tooling inside the new worktree.
    pub environment: Vec<(String, String)>,
    /// True when `.multibox.toml` turned Multibox off and git did everything.
    pub native: bool,
    /// True when the new worktree had to be walked for carried caches its
    /// branch does not ignore; false when its ignore rules already covered
    /// everything carried.
    pub scanned_for_unignored: bool,
}

const DATABASE_ATTEMPTS: usize = 3;
const DATABASE_RETRY_DELAY: Duration = Duration::from_secs(2);

/// Space kept free on top of the plan, so a copy never fills the volume.
const FREE_SPACE_MARGIN: u64 = 1 << 30;

fn human_bytes(bytes: u64) -> String {
    const GIB: f64 = (1u64 << 30) as f64;
    const MIB: f64 = (1u64 << 20) as f64;
    let value = bytes as f64;
    if value >= GIB {
        format!("{:.1} GiB", value / GIB)
    } else {
        format!("{:.1} MiB", value / MIB)
    }
}

type Snapshot = Vec<(PathBuf, Option<(u64, Option<SystemTime>)>)>;

fn snapshot(paths: &[PathBuf]) -> Snapshot {
    paths
        .iter()
        .map(|path| {
            let state = fs::metadata(path)
                .ok()
                .map(|meta| (meta.len(), meta.modified().ok()));
            (path.clone(), state)
        })
        .collect()
}

/// Takes the engine's databases out of the manifest and clones them first.
///
/// The order matters. Imported artifacts are immutable and only ever added, so
/// a database older than the artifact store it is copied with still resolves
/// every reference; a newer one could point at files that were not copied. A
/// write during the copy is detected and retried, which keeps the window to the
/// moment the database is read rather than the whole clone.
///
/// Returns false if the database kept changing through every attempt.
fn capture_databases(
    plan: &mut Plan,
    new: &Repo,
    databases: &[String],
    options: &Options<'_>,
) -> Result<bool> {
    let (first, rest): (Vec<_>, Vec<_>) = std::mem::take(&mut plan.manifest.files)
        .into_iter()
        .partition(|file| databases.contains(&file.rel));
    plan.manifest.files = rest;
    if first.is_empty() {
        return Ok(true);
    }
    for file in &first {
        plan.manifest.exclude_whole_ancestors(&file.rel);
    }
    let mut dirs: Vec<String> = Vec::new();
    for file in &first {
        let mut path = file.rel.as_str();
        while let Some((parent, _)) = path.rsplit_once('/') {
            dirs.push(parent.to_owned());
            path = parent;
        }
    }
    dirs.sort();
    dirs.dedup();
    let bytes = first.iter().map(|file| file.size).sum();
    plan.manifest.bytes -= bytes;
    let sources: Vec<PathBuf> = first
        .iter()
        .map(|file| plan.repo.worktree.join(&file.rel))
        .collect();
    let manifest = Manifest {
        dirs: dirs
            .into_iter()
            .map(|rel| DirEntry { rel, times: None })
            .collect(),
        files: first,
        links: Vec::new(),
        bytes,
        skipped: Vec::new(),
        whole_dirs: Vec::new(),
    };

    for attempt in 0..DATABASE_ATTEMPTS {
        let before = snapshot(&sources);
        execute(&manifest, &plan.repo.worktree, &new.worktree, options)?;
        if before == snapshot(&sources) {
            return Ok(true);
        }
        if attempt + 1 < DATABASE_ATTEMPTS {
            for file in &manifest.files {
                fs::remove_file(new.worktree.join(&file.rel))?;
            }
            std::thread::sleep(DATABASE_RETRY_DELAY);
        }
    }
    Ok(false)
}

fn check_free_space(plan: &Plan, target: &Path, capability: &Capability) -> Result<()> {
    if capability.reflink {
        return Ok(());
    }
    let free = free_space(target)?;
    // Hard links take no space for their data.
    let needed = plan.manifest.bytes - plan.summary.shared_bytes + FREE_SPACE_MARGIN;
    if needed > free {
        return Err(Error::new(format!(
            "not enough space on the target volume: need {}, {} free",
            human_bytes(needed),
            human_bytes(free)
        )));
    }
    Ok(())
}

fn resolve_mode(mode: Mode) -> Strategy {
    match mode {
        Mode::Auto => Strategy::Auto,
        Mode::Copy => Strategy::Copy,
        Mode::Reflink => Strategy::Reflink,
    }
}

/// Whether the source file is certainly what the index says it is. Git builds
/// differ on nanosecond support, so a recorded zero is not a mismatch. A file
/// no older than the index itself is "racy": its stat data proves nothing.
fn clean_in_source(recorded: &Stat, actual: &Stat, index_time: (u32, u32)) -> bool {
    let time_matches = |recorded: (u32, u32), actual: (u32, u32)| {
        recorded.0 == actual.0 && (recorded.1 == 0 || recorded.1 == actual.1)
    };
    recorded.size == actual.size
        && recorded.ino == actual.ino
        && time_matches(
            (recorded.mtime_sec, recorded.mtime_nsec),
            (actual.mtime_sec, actual.mtime_nsec),
        )
        && time_matches(
            (recorded.ctime_sec, recorded.ctime_nsec),
            (actual.ctime_sec, actual.ctime_nsec),
        )
        && (actual.mtime_sec, actual.mtime_nsec) < index_time
}

/// A clone differs from its source in ways that cannot be set back: a new inode
/// and ctime on Unix, a new creation time on Windows. Cached stat data therefore
/// has to be rewritten to match what git will see in the new worktree.
///
/// Only entries that are clean in the source qualify. A file edited there must
/// keep its stale entry: rewriting it would tell git the clone's content is
/// what the index records, and the edit would survive `reset --hard` unseen.
pub(crate) fn refresh_stat(index: &mut Index, source: &Path, index_path: &Path, worktree: &Path) {
    refresh_stat_skipping(index, source, index_path, worktree, &HashSet::new(), None);
}

/// Index entries a stat worker claims at a time. Large enough that a worker
/// stays in the same directories for a while, small enough to share the work
/// out evenly when some parts of the tree are slower than others.
const STAT_BATCH: usize = 4096;

/// What `refresh_stat` writes for entry `at`, if anything.
fn refreshed(
    index: &Index,
    at: usize,
    skip: &HashSet<String>,
    index_time: (u32, u32),
    source: &mut Lstat,
    clone: &mut Lstat,
) -> Option<Stat> {
    let entry = &index.entries[at];
    if !skip.is_empty() && skip.contains(entry.path.as_str()) {
        // Not cloned; clear cached stat so `git reset --hard` always checks
        // out or removes the target version.
        return Some(Stat::default());
    }
    // Neither is cloned: a submodule is checked out by git, a skip-worktree
    // entry is not on disk at all. Leaving their stat data alone is always
    // safe; git checks them itself.
    if entry.skip_worktree || entry.is_gitlink() {
        return None;
    }
    let recorded = index.stat(at).ok()?;
    // The source is looked at after the clone was made: a file changed since
    // then no longer matches and keeps its stale entry.
    let original = source.stat(&entry.path)?;
    if !clean_in_source(&recorded, &original, index_time) {
        return None;
    }
    clone.stat(&entry.path)
}

fn refresh_stat_skipping(
    index: &mut Index,
    source: &Path,
    index_path: &Path,
    worktree: &Path,
    skip: &HashSet<String>,
    requested_threads: Option<usize>,
) {
    let Ok(index_meta) = fs::metadata(index_path) else {
        return;
    };
    let index_time = time_parts(index_meta.modified());
    let shared: &Index = index;
    let entries = shared.entries.len();
    let threads = match requested_threads {
        Some(n) => multibox_clone::thread_count(Some(n)),
        None => multibox_clone::thread_count(None).min(16),
    }
    .min(entries.div_ceil(STAT_BATCH))
    .max(1);
    let cursor = AtomicUsize::new(0);
    let updates: Vec<(usize, Stat)> = std::thread::scope(|scope| {
        let workers: Vec<_> = (0..threads)
            .map(|_| {
                scope.spawn(|| {
                    let mut original = Lstat::new(source);
                    let mut clone = Lstat::new(worktree);
                    let mut found = Vec::new();
                    loop {
                        let start = cursor.fetch_add(STAT_BATCH, Ordering::Relaxed);
                        if start >= entries {
                            return found;
                        }
                        for at in start..(start + STAT_BATCH).min(entries) {
                            if let Some(stat) =
                                refreshed(shared, at, skip, index_time, &mut original, &mut clone)
                            {
                                found.push((at, stat));
                            }
                        }
                    }
                })
            })
            .collect();
        workers
            .into_iter()
            .flat_map(|worker| worker.join().expect("stat worker panicked"))
            .collect()
    });
    for (at, stat) in updates {
        index.set_stat(at, &stat);
    }
}

/// Installs the source index in the new worktree, then makes the worktree an
/// exact checkout of its HEAD. Files the source had modified, staged or deleted
/// are the only ones git has to touch.
fn finish_checkout(
    plan: &mut Plan,
    new: &Repo,
    threads: Option<usize>,
    observer: &dyn Observer,
) -> Result<()> {
    let index = plan
        .index
        .as_mut()
        .ok_or_else(|| Error::new("no index to install"))?;
    {
        let _phase = PhaseGuard::start(observer, "refreshing index");
        refresh_stat_skipping(
            index,
            &plan.repo.worktree,
            &plan.repo.index_path(),
            &new.worktree,
            &plan.skipped_tracked,
            threads,
        );
        fs::write(new.index_path(), index.to_worktree_bytes()?)?;
    }
    let _phase = PhaseGuard::start(observer, "checking out");
    git::quiet(&new.worktree, &["reset", "--hard", "--quiet"])
}

/// How files spell a path: with forward slashes, escaped as in a JSON string,
/// and natively. Only Windows paths differ between the three.
fn spellings(path: &Path) -> [String; 3] {
    let text = path.display().to_string();
    let native = text.strip_prefix(r"\\?\").unwrap_or(&text).to_owned();
    if cfg!(windows) {
        let native = native.replace('/', "\\");
        [
            native.replace('\\', "/"),
            native.replace('\\', r"\\"),
            native,
        ]
    } else {
        [native.clone(), native.clone(), native]
    }
}

/// Pairs every spelling of the source, as given and as the filesystem resolves
/// it, with the target spelt the same way. Longest first, so that no spelling
/// is replaced inside another.
fn relocations(source: &Path, target: &Path) -> Vec<(String, String)> {
    let resolved = |path: &Path| fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let to = spellings(&resolved(target));
    let mut pairs: Vec<(String, String)> = Vec::new();
    for from in [spellings(source), spellings(&resolved(source))] {
        for (from, to) in from.into_iter().zip(&to) {
            if !pairs.iter().any(|(seen, _)| *seen == from) {
                pairs.push((from, to.clone()));
            }
        }
    }
    pairs.sort_by_key(|(from, _)| std::cmp::Reverse(from.len()));
    pairs
}

/// Replaces `from` wherever it names the whole path, not the start of a
/// longer name. Windows paths compare without case.
fn replace_path(text: &str, from: &str, to: &str) -> Option<String> {
    let fold = |text: &str| {
        if cfg!(windows) {
            text.to_ascii_lowercase()
        } else {
            text.to_owned()
        }
    };
    let (haystack, needle) = (fold(text), fold(from));
    let in_name = |c: char| c.is_alphanumeric() || "-_.~".contains(c);
    let mut out = String::with_capacity(text.len());
    let (mut copied, mut at) = (0, 0);
    while let Some(found) = haystack[at..].find(&needle) {
        let start = at + found;
        let end = start + needle.len();
        let before = text[..start].chars().next_back();
        let after = text[end..].chars().next();
        if !before.is_some_and(in_name) && !after.is_some_and(|c| in_name(c) || c == ' ') {
            out.push_str(&text[copied..start]);
            out.push_str(to);
            copied = end;
            at = end;
        } else {
            at = start + text[start..].chars().next().map_or(1, char::len_utf8);
        }
    }
    (copied > 0).then(|| {
        out.push_str(&text[copied..]);
        out
    })
}

fn relocate_text(text: &str, pairs: &[(String, String)]) -> Option<String> {
    let mut changed: Option<String> = None;
    for (from, to) in pairs {
        let current = changed.as_deref().unwrap_or(text);
        if let Some(next) = replace_path(current, from, to) {
            changed = Some(next);
        }
    }
    changed
}

fn relocate_file(path: &Path, pairs: &[(String, String)]) -> io::Result<()> {
    let Some(text) = relocate_text(&fs::read_to_string(path)?, pairs) else {
        return Ok(());
    };
    let modified = fs::metadata(path)?.modified()?;
    let mut file = fs::File::options().write(true).truncate(true).open(path)?;
    file.write_all(text.as_bytes())?;
    file.set_modified(modified)
}

/// Points carried files that record the project's location at the new
/// worktree. Left alone, their tools would treat the worktree as a moved
/// project, or reach back into the source.
fn relocate(plan: &Plan, target: &Path, warnings: &mut Vec<String>) -> Result<()> {
    let patterns: Vec<String> = plan.projects.iter().flat_map(adapter::relocated).collect();
    if patterns.is_empty() {
        return Ok(());
    }
    let rules = Rules::new(&patterns)?;
    let pairs = relocations(&plan.repo.worktree, target);
    for file in &plan.manifest.files {
        if rules.includes(&file.rel, false) {
            if let Err(err) = relocate_file(&target.join(&file.rel), &pairs) {
                warnings.push(format!("could not update the paths in {}: {err}", file.rel));
            }
        }
    }
    Ok(())
}

/// `git worktree add --no-checkout` skips the hook, so it runs here to behave
/// like a real checkout. As in git, a failing hook does not fail the command.
fn run_post_checkout(new: &Repo, observer: &dyn Observer) {
    let Ok(head) = git::output(&new.worktree, &["rev-parse", "HEAD"]) else {
        return;
    };
    let zero = "0".repeat(if new.hash_len == 32 { 64 } else { 40 });
    let args = [
        "hook",
        "run",
        "--ignore-missing",
        "post-checkout",
        "--",
        zero.as_str(),
        head.trim(),
        "1",
    ];
    if let Err(err) = git::quiet(&new.worktree, &args) {
        observer.warn(&format!("post-checkout hook failed: {err}"));
    }
}

/// Whether the new worktree's own ignore rules cover everything carried, so
/// that [`drop_unignored`] would find nothing and its walk can be skipped.
///
/// Every carried path lies in an entry of the source's ignored listing; the
/// plan groups the entries holding each path. When git ignores a directory, it
/// ignores all below it: no deeper pattern can bring a file back, and listing
/// untracked files never descends into it. So if `git check-ignore`, asked in
/// the new worktree with its checked-out `.gitignore` files, the shared
/// exclude files and its own configuration, confirms one entry of every group,
/// nothing carried can be untracked there.
///
/// Whatever differs between the source and the branch shows up here: a nested
/// `.gitignore` the branch lacks, or an uncommitted edit in the source, leaves
/// an entry unconfirmed. So does a directory git listed only because all of
/// its contents are ignored, which may rest on a `.gitignore` inside it. Any
/// group without a confirmed entry, or git failing, answers no and the walk
/// runs as before.
fn carried_caches_ignored(new: &Repo, groups: &[Vec<String>]) -> bool {
    if groups.is_empty() {
        return true;
    }
    let mut roots: Vec<&str> = groups.iter().flatten().map(String::as_str).collect();
    roots.sort_unstable();
    roots.dedup();
    let mut input = Vec::new();
    for root in &roots {
        // "./" keeps a name starting with ':' from reading as pathspec magic.
        // No trailing '/': given one, check-ignore matches the directory
        // against the .gitignore inside it.
        input.extend_from_slice(b"./");
        input.extend_from_slice(root.as_bytes());
        input.push(0);
    }
    // Exit code 1 means "none ignored", which is an answer, not a failure.
    let Ok(listed) = git::output_with_input(
        &new.worktree,
        &["check-ignore", "--no-index", "-z", "--stdin"],
        input,
        &[1],
    ) else {
        return false;
    };
    let ignored: HashSet<&str> = listed
        .split('\0')
        .filter_map(|path| path.strip_prefix("./"))
        .collect();
    groups
        .iter()
        .all(|group| group.iter().any(|root| ignored.contains(root.as_str())))
}

/// Removes carried caches that the checked-out commit does not ignore.
///
/// The plan picks caches by the source's `.gitignore` files. When the commit
/// checked out here lacks one of them, as when the source is on a branch that
/// added a nested `.gitignore`, the copy would sit in the new worktree as
/// untracked files and make it look dirty from the start. A worktree made a
/// moment ago has nothing untracked of its own, so whatever git lists here came
/// from the carry; the source keeps its copy. Directories go through
/// [`multibox_clone::purge`], which removes links without following them.
fn drop_unignored(new: &Repo, threads: Option<usize>, warnings: &mut Vec<String>) {
    let listed = match git::output(
        &new.worktree,
        &[
            "ls-files",
            "-z",
            "--others",
            "--exclude-standard",
            "--directory",
            "--no-empty-directory",
        ],
    ) {
        Ok(listed) => listed,
        Err(err) => {
            warnings.push(format!(
                "cannot check the new worktree for untracked files: {err}"
            ));
            return;
        }
    };
    let mut dropped = Vec::new();
    for entry in listed.split('\0').filter(|entry| !entry.is_empty()) {
        // A configuration kept out of git is carried on purpose; see build_plan.
        if entry == CONFIG_FILE {
            continue;
        }
        let path = new.worktree.join(entry.trim_end_matches('/'));
        let removed = if entry.ends_with('/') {
            multibox_clone::purge(&path, threads).and_then(|report| match report.failures.first() {
                None => Ok(()),
                Some(first) => Err(io::Error::other(first.clone())),
            })
        } else {
            // A link to a directory is an entry too; on Windows it needs remove_dir.
            fs::remove_file(&path).or_else(|err| fs::remove_dir(&path).map_err(|_| err))
        };
        match removed {
            Ok(()) => dropped.push(entry),
            Err(err) => warnings.push(format!(
                "{entry} is not ignored on this branch and could not be removed: {err}"
            )),
        }
    }
    if let Some(first) = dropped.first() {
        let more = match dropped.len() {
            1 => String::new(),
            n => format!(" and {} more", n - 1),
        };
        warnings.push(format!(
            "{first}{more} left behind: the source ignores it, but this branch does not, so it would be untracked here"
        ));
    }
}

fn rollback(cwd: &Path, target: &Path, observer: &dyn Observer) {
    let path = target.to_string_lossy();
    let args = ["worktree", "remove", "--force", path.as_ref()];
    if let Err(err) = git::quiet(cwd, &args) {
        observer.warn(&format!("could not clean up {path}: {err}"));
    }
}

fn describe_failures(report: &Report, warnings: &mut Vec<String>) {
    if report.failures.is_empty() {
        return;
    }
    let sample: Vec<String> = report
        .failures
        .iter()
        .take(5)
        .map(|failure| format!("{}: {}", failure.path, failure.error))
        .collect();
    warnings.push(format!(
        "{} file(s) could not be cloned; tracked files were restored by git, cached ones will be rebuilt by the engine:\n  {}",
        report.failures.len(),
        sample.join("\n  ")
    ));
}

fn config_warnings(config: &Config) -> Vec<String> {
    config
        .problems
        .iter()
        .map(|problem| format!("{CONFIG_FILE}: {problem}"))
        .collect()
}

/// A worktree on another volume is a full copy. Says so when the source's own
/// volume would have shared the data instead.
fn other_volume_hint(source: &Repo, target: &Path, capability: &Capability) -> Option<String> {
    if capability.same_volume {
        return None;
    }
    // Probing writes a scratch file on some systems; git's directory hides it.
    let home = probe(&source.worktree, &source.common_dir).ok()?;
    home.reflink.then(|| {
        format!(
            "{} is on another volume than {}, so everything is copied; next to the source, on its {} volume, a worktree would share its data and take almost no space",
            target.display(),
            source.worktree.display(),
            home.filesystem
        )
    })
}

/// `.multibox.toml` turned Multibox off, so git does all of it.
fn add_natively(
    cwd: &Path,
    options: &AddOptions,
    target: PathBuf,
    capability: Capability,
    config: &Config,
) -> Result<AddOutcome> {
    let mut warnings = config_warnings(config);
    warnings.push(format!(
        "{CONFIG_FILE} sets enabled = false, so this is a plain git worktree"
    ));
    let path = if options.dry_run {
        target
    } else {
        let mut args = vec!["worktree", "add"];
        args.extend(options.git_args.iter().map(String::as_str));
        git::run(cwd, &args)?;
        Repo::discover(&target).map_or(target, |repo| repo.worktree)
    };
    Ok(AddOutcome {
        path,
        summary: PlanSummary::default(),
        capability,
        reused_index: false,
        report: None,
        warnings,
        environment: Vec::new(),
        native: true,
        scanned_for_unignored: false,
    })
}

fn parse_target_args(git_args: &[String]) -> Option<(Option<&str>, bool, Option<bool>)> {
    let mut commit_ish: Option<&str> = None;
    let mut explicit_branch_or_detach = false;
    let mut guess_remote = None;
    let mut after_double_dash = false;
    let mut positional = 0usize;
    let mut i = 0usize;
    while i < git_args.len() {
        let arg = git_args[i].as_str();
        if !after_double_dash && arg == "--" {
            after_double_dash = true;
            i += 1;
            continue;
        }
        if !after_double_dash && arg.starts_with('-') && arg.len() > 1 {
            match arg {
                "--orphan" => return None,
                "-b" | "-B" => {
                    explicit_branch_or_detach = true;
                    i += 2;
                    continue;
                }
                "--reason" => {
                    i += 2;
                    continue;
                }
                "-d" | "--detach" => explicit_branch_or_detach = true,
                "--guess-remote" => guess_remote = Some(true),
                "--no-guess-remote" => guess_remote = Some(false),
                flag if flag.starts_with("--orphan=") => return None,
                flag if flag.starts_with("-b") || flag.starts_with("-B") => {
                    explicit_branch_or_detach = true;
                }
                flag if !flag.starts_with("--") => {
                    let bytes = &flag.as_bytes()[1..];
                    for (pos, &byte) in bytes.iter().enumerate() {
                        match byte {
                            b'd' => explicit_branch_or_detach = true,
                            b'b' | b'B' => {
                                explicit_branch_or_detach = true;
                                if pos + 1 == bytes.len() {
                                    i += 1;
                                }
                                break;
                            }
                            _ => {}
                        }
                    }
                }
                _ => {}
            }
            i += 1;
            continue;
        }
        if positional == 1 {
            commit_ish = Some(arg);
        }
        positional += 1;
        i += 1;
    }
    Some((commit_ish, explicit_branch_or_detach, guess_remote))
}

fn resolve_commit(dir: &Path, rev: &str) -> Option<String> {
    let spec = format!("{rev}^{{commit}}");
    git::output(dir, &["rev-parse", "--verify", "--quiet", &spec])
        .ok()
        .map(|oid| oid.trim().to_owned())
        .filter(|oid| !oid.is_empty())
}

/// Resolves the commit that `git worktree add` will check out so planning can
/// skip differing tracked files and incompatible major-version engine caches.
/// Returns `None` when the target is ambiguous or invalid, letting git itself
/// report any error.
fn resolve_target_commit(cwd: &Path, git_args: &[String], target_path: &str) -> Option<String> {
    let (commit_ish, explicit_branch_or_detach, guess_remote) = parse_target_args(git_args)?;
    if let Some(spec) = commit_ish {
        return resolve_commit(cwd, spec);
    }
    if explicit_branch_or_detach {
        return resolve_commit(cwd, "HEAD");
    }
    if let Some(name) = Path::new(target_path).file_name().and_then(|n| n.to_str()) {
        if let Some(oid) = resolve_commit(cwd, &format!("refs/heads/{name}")) {
            return Some(oid);
        }
        let guess_remote = guess_remote.unwrap_or_else(|| {
            git::output(cwd, &["config", "--type=bool", "worktree.guessRemote"])
                .is_ok_and(|value| value.trim() == "true")
        });
        if guess_remote {
            let pattern = format!("refs/remotes/*/{name}");
            if let Ok(out) = git::output(cwd, &["for-each-ref", "--format=%(objectname)", &pattern])
            {
                let mut lines = out.lines().filter(|line| !line.is_empty());
                match (lines.next(), lines.next()) {
                    (Some(first), None) => return resolve_commit(cwd, first),
                    (Some(_), Some(_)) => return None,
                    (None, _) => {}
                }
            }
        }
    }
    resolve_commit(cwd, "HEAD")
}

/// Creates a worktree, as `git worktree add` would, carrying over everything
/// the plan selected. `cwd` is where a relative `path` is resolved.
pub fn add(cwd: &Path, options: &AddOptions, observer: &dyn Observer) -> Result<AddOutcome> {
    let started = Instant::now();
    let source = options
        .from
        .as_ref()
        .map_or_else(|| cwd.to_path_buf(), |from| cwd.join(from));
    let target = cwd.join(&options.path);
    if let Some(from) = &options.from {
        if !source.is_dir() {
            return Err(Error::new(format!(
                "'{}' is not a working tree",
                from.display()
            )));
        }
    }
    let source_repo = Repo::discover(&source)?;
    let capability = probe(&source_repo.worktree, &target)?;
    let config = Config::load(&source_repo.worktree);
    if !config.enabled {
        return add_natively(cwd, options, target, capability, &config);
    }
    // Background trash deletion on these volumes waits until this returns.
    let _lease = (!options.dry_run).then(|| ForegroundLease::acquire(&[&source, &target]));
    let strategy = resolve_mode(options.mode);
    let frugal = !capability.reflink || strategy == Strategy::Copy;
    // Where clones are free there is nothing to gain from sharing a file, and
    // --copy asks for independent copies.
    let share = options.mode == Mode::Auto
        && !capability.reflink
        && capability.same_volume
        && config.share_write_once;
    let target_commit = resolve_target_commit(cwd, &options.git_args, &options.path);
    let mut plan = {
        let _phase = (!options.dry_run).then(|| PhaseGuard::start(observer, "scanning files"));
        build_plan_for_target(
            &source,
            target_commit.as_deref(),
            options.carry,
            frugal,
            share,
            options.threads,
        )?
    };
    if strategy == Strategy::Reflink && !capability.reflink {
        return Err(Error::new(format!(
            "reflinks are unavailable here ({}, same volume: {}); run `git multibox doctor`",
            capability.filesystem, capability.same_volume
        )));
    }

    let mut warnings = config_warnings(&plan.config);
    warnings.extend(plan.warnings.iter().cloned());
    if let Some(problem) = &plan.index_problem {
        warnings.push(format!(
            "source index not reused ({problem}); git will do a full checkout"
        ));
    }
    if let Some(first) = plan.refused.first() {
        let more = match plan.refused.len() {
            1 => String::new(),
            n => format!(" and {} more", n - 1),
        };
        warnings.push(format!(
            "{first}{more} left behind: reinstalling is faster than a copy, so it is only carried as a reflink"
        ));
    }
    if options.mode != Mode::Copy {
        warnings.extend(other_volume_hint(&source_repo, &target, &capability));
    }
    if !plan.manifest.skipped.is_empty() {
        warnings.push(format!(
            "{} entries could not be read during the scan, first: {}",
            plan.manifest.skipped.len(),
            plan.manifest.skipped[0]
        ));
    }
    let databases: Vec<String> = plan
        .projects
        .iter()
        .flat_map(adapter::volatile_files)
        .collect();
    for project in &plan.projects {
        if let Some(editor) = adapter::running_editor(&plan.repo.worktree, project) {
            let who = editor
                .process_id
                .map_or_else(String::new, |pid| format!(" (pid {pid})"));
            observer.warn(&format!(
                "{} editor{who} has {} open",
                project.engine,
                plan.repo.worktree.join(&project.root).display()
            ));
        }
    }
    if capability.reflink
        && let Ok(volume) = multibox_clone::volume_at(&target)
        && let Some(warning) = crate::disk::low_headroom_warning(&volume)
    {
        observer.warn(&warning);
    }

    if options.dry_run {
        return Ok(AddOutcome {
            environment: adapter::environment(&target, &plan.projects),
            path: target,
            summary: plan.summary,
            capability,
            reused_index: plan.index.is_some(),
            report: None,
            warnings,
            native: false,
            scanned_for_unignored: false,
        });
    }
    if !capability.reflink {
        check_free_space(&plan, &target, &capability)?;
    }
    // Read again once the worktree is made: the difference is what it took.
    let free_before = free_space(&target).ok();

    // With no reusable index, git performs the checkout and only caches are cloned.
    let mut git_args: Vec<&str> = vec!["worktree", "add"];
    if plan.index.is_some() {
        git_args.push("--no-checkout");
    }
    git_args.extend(options.git_args.iter().map(String::as_str));
    {
        let _phase = plan
            .index
            .is_none()
            .then(|| PhaseGuard::start(observer, "checking out"));
        git::run(cwd, &git_args)?;
    }

    let hook_needed = plan.index.is_some();
    let mut scanned_for_unignored = false;
    let result = (|| -> Result<(Repo, Report)> {
        let new = Repo::discover(&target)?;
        let quiet = Options {
            strategy,
            threads: options.threads,
            progress: None,
        };
        if !capture_databases(&mut plan, &new, &databases, &quiet)? {
            warnings.push(
                "the engine was writing to its asset database throughout the clone; the first launch may need to repair it"
                    .to_owned(),
            );
        }
        let progress = Arc::new(Progress::default());
        observer.clone_started(
            plan.manifest.files.len() as u64,
            plan.manifest.bytes,
            progress.clone(),
        );
        let report = execute(
            &plan.manifest,
            &plan.repo.worktree,
            &new.worktree,
            &Options {
                strategy,
                threads: options.threads,
                progress: Some(&progress),
            },
        );
        observer.clone_finished();
        let report = report?;
        describe_failures(&report, &mut warnings);
        relocate(&plan, &new.worktree, &mut warnings)?;
        if plan.index.is_some() {
            let started = Instant::now();
            finish_checkout(&mut plan, &new, options.threads, observer)?;
            observer.note(&format!(
                "checked out in {:.1}s",
                started.elapsed().as_secs_f32()
            ));
        }
        // Only now does the worktree hold the checked-out commit's own .gitignore files.
        if options.carry && !carried_caches_ignored(&new, &plan.carried_root_groups) {
            let _phase = PhaseGuard::start(observer, "checking untracked files");
            drop_unignored(&new, options.threads, &mut warnings);
            scanned_for_unignored = true;
        }
        warnings.extend(
            plan.projects
                .iter()
                .filter_map(|project| adapter::unity_cache_version_warning(&new.worktree, project)),
        );
        Ok((new, report))
    })();

    match result {
        Ok((new, report)) => {
            if hook_needed {
                let _phase = PhaseGuard::start(observer, "running post-checkout hook");
                run_post_checkout(&new, observer);
            }
            let capability = report.capability.clone().unwrap_or(capability);
            let record = Record {
                created: SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map_or(0, |since| since.as_secs()),
                seconds: started.elapsed().as_secs_f64(),
                files: plan.summary.tracked_files + plan.summary.cached_files,
                bytes: plan.summary.tracked_bytes + plan.summary.cached_bytes,
                cached_bytes: plan.summary.cached_bytes,
                shared_bytes: report.hard_linked_bytes,
                reflink: capability.reflink,
                disk_used: free_before.and_then(|before| {
                    free_space(&new.worktree)
                        .ok()
                        .map(|after| before.saturating_sub(after))
                }),
                crates: record::carried_crates(&plan),
                assets: record::carried_assets(&plan, &new),
            };
            if let Err(err) = record.write(&new.git_dir) {
                warnings.push(format!(
                    "cannot note what this worktree was given, so the window will not show what it saved: {err}"
                ));
            }
            Ok(AddOutcome {
                environment: adapter::environment(&new.worktree, &plan.projects),
                path: new.worktree,
                summary: plan.summary,
                capability,
                reused_index: plan.index.is_some(),
                report: Some(report),
                warnings,
                native: false,
                scanned_for_unignored,
            })
        }
        Err(err) => {
            rollback(cwd, &target, observer);
            Err(err)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stat(mtime: (u32, u32), size: u32) -> Stat {
        Stat {
            mtime_sec: mtime.0,
            mtime_nsec: mtime.1,
            ctime_sec: mtime.0,
            ctime_nsec: mtime.1,
            ino: 7,
            size,
            ..Stat::default()
        }
    }

    #[test]
    fn an_unchanged_older_file_is_clean() {
        let recorded = stat((100, 5), 10);
        assert!(clean_in_source(&recorded, &stat((100, 5), 10), (200, 0)));
    }

    #[test]
    fn a_zero_recorded_nanosecond_is_not_a_mismatch() {
        let recorded = stat((100, 0), 10);
        assert!(clean_in_source(&recorded, &stat((100, 5), 10), (200, 0)));
    }

    #[test]
    fn any_difference_means_dirty() {
        let recorded = stat((100, 5), 10);
        assert!(!clean_in_source(&recorded, &stat((100, 6), 10), (200, 0)));
        assert!(!clean_in_source(&recorded, &stat((101, 5), 10), (200, 0)));
        assert!(!clean_in_source(&recorded, &stat((100, 5), 11), (200, 0)));
    }

    fn pair(from: &str, to: &str) -> Vec<(String, String)> {
        vec![(from.to_owned(), to.to_owned())]
    }

    #[test]
    fn replaces_whole_paths_only() {
        let pairs = pair("/src/game", "/wt/feature");
        let text = r#"{"a": "/src/game/node_modules", "b": "/src/game", "c": "/src/games", "d": "/x/src/game"}"#;
        assert_eq!(
            relocate_text(text, &pairs).unwrap(),
            r#"{"a": "/wt/feature/node_modules", "b": "/wt/feature", "c": "/src/games", "d": "/x/src/game"}"#
        );
        assert_eq!(relocate_text("/src/game copy/x", &pairs), None);
        assert_eq!(relocate_text("nothing here", &pairs), None);
    }

    #[test]
    fn a_target_inside_the_source_is_replaced_once() {
        let pairs = pair("/src/game", "/src/game/.worktrees/feature");
        assert_eq!(
            relocate_text("dir: /src/game/node_modules", &pairs).unwrap(),
            "dir: /src/game/.worktrees/feature/node_modules"
        );
    }

    #[cfg(windows)]
    #[test]
    fn relocates_every_spelling_of_a_windows_path() {
        let pairs = relocations(Path::new("E:/Games/main"), Path::new("E:/Games/feature"));
        let text = r#"{"virtualStoreDir": "e:\\games\\main\\node_modules\\.pnpm", "dir": "E:/Games/main", "raw": "E:\Games\main\x"}"#;
        assert_eq!(
            relocate_text(text, &pairs).unwrap(),
            r#"{"virtualStoreDir": "E:\\Games\\feature\\node_modules\\.pnpm", "dir": "E:/Games/feature", "raw": "E:\Games\feature\x"}"#
        );
    }

    #[test]
    fn a_file_as_new_as_the_index_proves_nothing() {
        let recorded = stat((100, 5), 10);
        assert!(!clean_in_source(&recorded, &stat((100, 5), 10), (100, 5)));
        assert!(!clean_in_source(&recorded, &stat((100, 5), 10), (100, 4)));
    }

    fn repo_with(gitignore: &str, files: &[&str]) -> (tempfile::TempDir, Repo) {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        git::quiet(root, &["init", "-q"]).unwrap();
        fs::write(root.join(".gitignore"), gitignore).unwrap();
        for rel in files {
            let path = root.join(rel);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, rel.as_bytes()).unwrap();
        }
        let repo = Repo::discover(root).unwrap();
        (temp, repo)
    }

    fn groups(lists: &[&[&str]]) -> Vec<Vec<String>> {
        lists
            .iter()
            .map(|group| group.iter().map(|root| (*root).to_owned()).collect())
            .collect()
    }

    #[test]
    fn carried_roots_the_worktree_ignores_need_no_walk() {
        let (_temp, repo) = repo_with(
            "Library/\n/Top/\nsub/Deep/\n*.csproj\n",
            &["Library/a/b", "Top/x", "sub/Deep/y", "Game.csproj"],
        );
        assert!(carried_caches_ignored(&repo, &[]));
        assert!(carried_caches_ignored(
            &repo,
            &groups(&[
                &["Library"],
                &["Top"],
                &["sub/Deep", "sub"],
                &["Game.csproj"]
            ])
        ));
        // One confirmed entry per group is enough.
        assert!(carried_caches_ignored(
            &repo,
            &groups(&[&["sub/Deep", "sub"]])
        ));
    }

    #[test]
    fn a_carried_root_the_worktree_does_not_ignore_needs_the_walk() {
        let (_temp, repo) = repo_with("Library/\n", &["Library/a", "Local/b"]);
        assert!(!carried_caches_ignored(
            &repo,
            &groups(&[&["Library"], &["Local"]])
        ));
        // A name git would read as pathspec magic is still asked about plainly.
        // A colon is not a legal file name character on Windows, so only Unix
        // can create such a directory.
        #[cfg(unix)]
        {
            fs::create_dir_all(repo.worktree.join(":odd")).unwrap();
            fs::write(repo.worktree.join(":odd/c"), b"c").unwrap();
            assert!(!carried_caches_ignored(&repo, &groups(&[&[":odd"]])));
        }
        // An empty group can never be confirmed.
        assert!(!carried_caches_ignored(&repo, &groups(&[&[]])));
    }

    /// Asked about `dir/`, check-ignore matches it against `dir/.gitignore`,
    /// which here would hide that `keep.txt` is not ignored.
    #[test]
    fn a_directory_is_not_confirmed_by_its_own_gitignore() {
        let (_temp, repo) = repo_with("", &["generated/out.bin", "generated/keep.txt"]);
        fs::write(repo.worktree.join("generated/.gitignore"), "*\n!keep.txt\n").unwrap();
        assert!(!carried_caches_ignored(&repo, &groups(&[&["generated"]])));
    }

    #[test]
    fn git_failing_means_the_walk_runs() {
        let (temp, repo) = repo_with("Library/\n", &["Library/a"]);
        let gone = Repo {
            worktree: temp.path().join("gone"),
            ..repo
        };
        assert!(!carried_caches_ignored(&gone, &groups(&[&["Library"]])));
    }

    #[test]
    fn parses_target_commit_from_git_worktree_add_arguments() {
        let s = |items: &[&str]| items.iter().map(|v| (*v).to_owned()).collect::<Vec<_>>();
        assert_eq!(
            parse_target_args(&s(&["-b", "feat", "../wt", "origin/legacy"])),
            Some((Some("origin/legacy"), true, None))
        );
        assert_eq!(
            parse_target_args(&s(&["-Bfeat", "../wt", "v1.0"])),
            Some((Some("v1.0"), true, None))
        );
        assert_eq!(
            parse_target_args(&s(&["--detach", "../wt"])),
            Some((None, true, None))
        );
        assert_eq!(
            parse_target_args(&s(&["--reason", "ci", "-df", "../wt"])),
            Some((None, true, None))
        );
        assert_eq!(
            parse_target_args(&s(&["--no-guess-remote", "../wt"])),
            Some((None, false, Some(false)))
        );
        assert_eq!(
            parse_target_args(&s(&["--", "-weird", "release"])),
            Some((Some("release"), false, None))
        );
        assert_eq!(parse_target_args(&s(&["--orphan", "empty", "../wt"])), None);
    }
}
