use crate::adapter::{self, Project};
use crate::config::{Config, LargeCaches};
use crate::{Error, Result};
use ignore::Match;
use ignore::gitignore::{Gitignore, GitignoreBuilder};
use multibox_clone::{Decision, TreeFilter};
use std::fs;
use std::path::Path;

pub const INCLUDE_FILE: &str = ".worktreeinclude";

/// Decides which ignored paths travel to a new worktree.
///
/// Patterns use gitignore syntax and are evaluated in order: engine defaults,
/// then engine exclusions, then the repository's `.worktreeinclude`, then the
/// includes and excludes of its `.multibox.toml`. The last match wins, so a
/// repository can override anything an adapter decided, with one exception:
/// paths an adapter refuses outright are never carried, other than single
/// files an adapter has verified.
pub struct Rules {
    matcher: Gitignore,
    refused: Gitignore,
    /// Verified files carried even inside a refused tree.
    exempt: Vec<String>,
    /// Carried files to hard-link rather than copy.
    shared: Gitignore,
    /// Cache trees whose empty directories carry no state and are omitted.
    prune_empty: Gitignore,
    literal_prefixes: Vec<String>,
    matches_anywhere: bool,
    exclude_patterns: Vec<ExcludePattern>,
    excludes_anywhere: bool,
}

struct ExcludePattern {
    segments: Vec<String>,
    /// Index of the first segment containing `**`, if any.
    double_star_at: Option<usize>,
}

impl ExcludePattern {
    fn parse(raw: &str) -> Option<ExcludePattern> {
        let trimmed = raw.trim_end_matches('/');
        if !raw.starts_with('/') && !trimmed.contains('/') {
            // Unanchored bare pattern: can match at any depth.
            return None;
        }
        let anchored = trimmed.trim_start_matches('/');
        if anchored.is_empty() {
            return None;
        }
        let segments: Vec<String> = anchored.split('/').map(str::to_owned).collect();
        let double_star_at = segments.iter().position(|seg| seg.contains("**"));
        Some(ExcludePattern {
            segments,
            double_star_at,
        })
    }

    /// Conservatively reports whether this exclusion pattern could match any
    /// entry strictly beneath `dir_segs`. False positives are safe; false
    /// negatives must not happen.
    fn may_match_under(&self, dir_segs: &[&str]) -> bool {
        let seg_matches = |pat: &str, actual: &str| {
            pat.contains(['*', '?', '[', '\\']) || pat.eq_ignore_ascii_case(actual)
        };
        if let Some(ds) = self.double_star_at {
            let check_len = ds.min(dir_segs.len());
            return self.segments[..check_len]
                .iter()
                .zip(&dir_segs[..check_len])
                .all(|(pat, actual)| seg_matches(pat, actual));
        }
        if self.segments.len() <= dir_segs.len() {
            return false;
        }
        self.segments[..dir_segs.len()]
            .iter()
            .zip(dir_segs)
            .all(|(pat, actual)| seg_matches(pat, actual))
    }
}

fn build(lines: &[String]) -> Result<Gitignore> {
    let mut builder = GitignoreBuilder::new("");
    for line in lines {
        builder
            .add_line(None, line)
            .map_err(|err| Error::new(format!("invalid pattern {line:?}: {err}")))?;
    }
    builder
        .build()
        .map_err(|err| Error::new(format!("invalid patterns: {err}")))
}

fn glob_free_prefix(pattern: &str) -> &str {
    let end = pattern.find(['*', '?', '[']).unwrap_or(pattern.len());
    &pattern[..end]
}

impl Rules {
    pub fn new(lines: &[String]) -> Result<Rules> {
        Rules::with_refusals(lines, &[], &[])
    }

    /// Like [`Rules::new`], but nothing matching `refused` is ever carried,
    /// except the files listed in `exempt`.
    pub fn with_refusals(lines: &[String], refused: &[String], exempt: &[String]) -> Result<Rules> {
        let mut kept = Vec::new();
        let mut literal_prefixes = Vec::new();
        let mut matches_anywhere = false;
        let mut exclude_patterns = Vec::new();
        let mut excludes_anywhere = false;
        for line in lines {
            let line = line.trim_end();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            kept.push(line.to_owned());
            if let Some(negated) = line.strip_prefix('!') {
                match ExcludePattern::parse(negated) {
                    Some(pattern) => exclude_patterns.push(pattern),
                    None => excludes_anywhere = true,
                }
                continue;
            }
            if line.trim_end_matches('/').contains('/') {
                let anchored = line.trim_start_matches('/');
                literal_prefixes.push(glob_free_prefix(anchored).to_owned());
            } else {
                matches_anywhere = true;
            }
        }
        for line in refused {
            let line = line.trim_end();
            if line.is_empty() || line.starts_with('#') || line.starts_with('!') {
                continue;
            }
            match ExcludePattern::parse(line) {
                Some(pattern) => exclude_patterns.push(pattern),
                None => excludes_anywhere = true,
            }
        }
        Ok(Rules {
            matcher: build(&kept)?,
            refused: build(refused)?,
            exempt: exempt.to_vec(),
            shared: build(&[])?,
            prune_empty: build(&[])?,
            literal_prefixes,
            matches_anywhere,
            exclude_patterns,
            excludes_anywhere,
        })
    }

    /// Combines adapter defaults for `projects` with the `.worktreeinclude`
    /// file at the root of `worktree`, if there is one, and the patterns of
    /// `config`. With `frugal` set, as in copy mode, caches that cost real disk
    /// space are left out too; `config` can change that default. Explicit
    /// patterns still bring any of them back. With `share` set, files the
    /// adapters know to be written once are hard-linked instead of copied,
    /// which makes some large caches cheap enough to carry anyway.
    pub fn load(
        worktree: &Path,
        projects: &[Project],
        frugal: bool,
        share: bool,
        config: &Config,
    ) -> Result<Rules> {
        let includes: Vec<String> = projects.iter().flat_map(adapter::includes).collect();
        let skip_expensive = match config.large_caches {
            LargeCaches::Auto => frugal,
            LargeCaches::Always => false,
            LargeCaches::Never => true,
        };
        // "never" means never, however cheap sharing would make a cache.
        let cheap_when_shared = share && config.large_caches == LargeCaches::Auto;
        let expensive: Vec<String> = if skip_expensive {
            projects
                .iter()
                .flat_map(|project| adapter::expensive(project, cheap_when_shared))
                .collect()
        } else {
            Vec::new()
        };
        let refused: Vec<String> = if frugal {
            projects.iter().flat_map(adapter::reflink_only).collect()
        } else {
            Vec::new()
        };
        // An expensive include is simply not made, so `.worktreeinclude` can
        // still ask for its whole tree. One inside a broader include has to be
        // excluded instead.
        let mut lines: Vec<String> = includes
            .iter()
            .filter(|pattern| !expensive.contains(pattern))
            .cloned()
            .collect();
        lines.extend(
            projects
                .iter()
                .flat_map(adapter::excludes)
                .map(|pattern| format!("!{pattern}")),
        );
        lines.extend(
            expensive
                .iter()
                .filter(|pattern| !includes.contains(pattern))
                .map(|pattern| format!("!{pattern}")),
        );
        match fs::read_to_string(worktree.join(INCLUDE_FILE)) {
            Ok(text) => lines.extend(text.lines().map(str::to_owned)),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(err.into()),
        }
        // The repository's own settings come last, so they win.
        lines.extend(config.include.iter().cloned());
        lines.extend(config.exclude.iter().map(|pattern| format!("!{pattern}")));
        let exempt: Vec<String> = projects
            .iter()
            .flat_map(|project| project.verified_files.iter().cloned())
            .collect();
        let mut rules = Rules::with_refusals(&lines, &refused, &exempt)?;
        let prune_empty: Vec<String> = projects
            .iter()
            .flat_map(adapter::prune_empty_dirs)
            .collect();
        rules.prune_empty = build(&prune_empty)?;
        if share {
            let shared: Vec<String> = projects.iter().flat_map(adapter::write_once).collect();
            rules.shared = build(&shared)?;
        }
        Ok(rules)
    }

    /// Whether a carried file is written once, so it can be hard-linked.
    pub fn shares(&self, rel: &str) -> bool {
        self.shared
            .matched_path_or_any_parents(rel, false)
            .is_ignore()
    }

    fn matched(&self, rel: &str, is_dir: bool) -> Match<()> {
        self.matcher
            .matched_path_or_any_parents(rel, is_dir)
            .map(|_| ())
    }

    fn is_refused(&self, rel: &str, is_dir: bool) -> bool {
        self.refused
            .matched_path_or_any_parents(rel, is_dir)
            .is_ignore()
    }

    fn leads_to_exempt(&self, dir: &str) -> bool {
        self.exempt.iter().any(|file| {
            file.strip_prefix(dir)
                .is_some_and(|rest| rest.starts_with('/'))
        })
    }

    pub fn includes(&self, rel: &str, is_dir: bool) -> bool {
        if self.is_refused(rel, is_dir) {
            return !is_dir && self.exempt.iter().any(|file| file == rel);
        }
        matches!(self.matched(rel, is_dir), Match::Ignore(()))
    }

    /// Whether the patterns ask for `rel` but an adapter refuses it.
    pub fn refuses(&self, rel: &str, is_dir: bool) -> bool {
        self.is_refused(rel, is_dir) && matches!(self.matched(rel, is_dir), Match::Ignore(()))
    }

    /// Whether a pattern could match something below `dir`, even though `dir`
    /// itself is not selected.
    fn may_contain(&self, dir: &str) -> bool {
        if self.matches_anywhere {
            return true;
        }
        let dir = format!("{dir}/");
        self.literal_prefixes
            .iter()
            .any(|prefix| prefix.starts_with(&dir) || dir.starts_with(prefix.as_str()))
    }
}

impl TreeFilter for Rules {
    fn check(&self, rel: &str, is_dir: bool) -> Decision {
        // Checked first, so a refused tree is never walked, except along the
        // path to a verified file.
        if self.is_refused(rel, is_dir) {
            return if is_dir && self.leads_to_exempt(rel) {
                Decision::Descend
            } else if self.includes(rel, is_dir) {
                Decision::Include
            } else {
                Decision::Exclude
            };
        }
        match self.matched(rel, is_dir) {
            Match::Ignore(()) => Decision::Include,
            Match::Whitelist(()) if !is_dir || !self.may_contain(rel) => Decision::Exclude,
            Match::None if !is_dir || !self.may_contain(rel) => Decision::Exclude,
            _ => Decision::Descend,
        }
    }

    fn includes_subtree(&self, dir: &str) -> bool {
        if dir.is_empty() || self.excludes_anywhere || !self.includes(dir, true) {
            return false;
        }
        let dir_segs: Vec<&str> = dir.split('/').collect();
        !self
            .exclude_patterns
            .iter()
            .any(|pattern| pattern.may_match_under(&dir_segs))
    }

    fn keep_empty_dirs(&self, dir: &str) -> bool {
        !self
            .prune_empty
            .matched_path_or_any_parents(dir, true)
            .is_ignore()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rules(lines: &[&str]) -> Rules {
        let lines: Vec<String> = lines.iter().map(|line| (*line).to_owned()).collect();
        Rules::new(&lines).unwrap()
    }

    #[test]
    fn exclusions_beat_the_directory_they_sit_in() {
        let rules = rules(&["/client/Library/", "!/client/Library/*-lock"]);
        assert!(rules.includes("client/Library/Artifacts/ab/cd", false));
        assert!(!rules.includes("client/Library/ArtifactDB-lock", false));
    }

    #[test]
    fn later_lines_override_earlier_ones() {
        let rules = rules(&["/Library/", "!/Library/Bee/", "/Library/Bee/keep"]);
        assert!(rules.includes("Library/Bee/keep", false));
        assert!(!rules.includes("Library/Bee/other", false));
    }

    #[test]
    fn walks_into_unselected_parents_of_a_selected_path() {
        let rules = rules(&["/client/Bundles/Android/"]);
        assert_eq!(rules.check("client/Bundles", true), Decision::Descend);
        assert_eq!(
            rules.check("client/Bundles/Android", true),
            Decision::Include
        );
        assert_eq!(rules.check("client/Bundles/iOS", true), Decision::Exclude);
        assert_eq!(rules.check("client/Builds", true), Decision::Exclude);
    }

    #[test]
    fn bare_names_match_at_any_depth() {
        let rules = rules(&["node_modules/"]);
        assert_eq!(rules.check("web/app", true), Decision::Descend);
        assert!(rules.includes("web/app/node_modules/left-pad/index.js", false));
    }

    #[test]
    fn refusals_beat_every_pattern_and_are_not_walked() {
        let lines = vec!["node_modules/".to_owned(), "/web/dist/".to_owned()];
        let refused = vec!["/**/node_modules/".to_owned()];
        let rules = Rules::with_refusals(&lines, &refused, &[]).unwrap();
        assert_eq!(rules.check("web/node_modules", true), Decision::Exclude);
        assert!(!rules.includes("web/node_modules/left-pad/index.js", false));
        assert!(rules.refuses("web/node_modules", true));
        assert!(rules.includes("web/dist/app.js", false));
        assert!(!rules.refuses("web/dist", true));
    }

    #[test]
    fn a_refusal_nobody_asked_for_is_not_reported() {
        let refused = vec!["/**/node_modules/".to_owned()];
        let rules = Rules::with_refusals(&["/web/dist/".to_owned()], &refused, &[]).unwrap();
        assert!(!rules.refuses("node_modules", true));
    }

    #[test]
    fn a_verified_file_is_reached_inside_a_refused_tree_and_nothing_else() {
        let file = "web/node_modules/.tmp/app.tsbuildinfo".to_owned();
        let lines = vec!["node_modules/".to_owned(), format!("/{file}")];
        let refused = vec!["/**/node_modules/".to_owned()];
        let rules = Rules::with_refusals(&lines, &refused, std::slice::from_ref(&file)).unwrap();
        assert_eq!(rules.check("web/node_modules", true), Decision::Descend);
        assert_eq!(
            rules.check("web/node_modules/.tmp", true),
            Decision::Descend
        );
        assert_eq!(
            rules.check("web/node_modules/react", true),
            Decision::Exclude
        );
        assert_eq!(rules.check(&file, false), Decision::Include);
        assert!(rules.includes(&file, false));
        assert!(!rules.includes("web/node_modules/.tmp/other.json", false));
        assert!(rules.refuses("web/node_modules", true));
    }

    #[test]
    fn includes_subtree_allows_clean_unity_subdirs_and_blocks_exclusions() {
        let rules = rules(&[
            "/client/Library/",
            "!/client/Library/EditorInstance.json",
            "!/client/Library/*.pid",
            "!/client/Library/*-lock",
            "!/client/Library/Pipeline/",
            "!/client/Library/Search/*-lock",
            "!/target/**/incremental/",
        ]);
        assert!(!rules.includes_subtree(""));
        assert!(!rules.includes_subtree("client/Library"));
        assert!(!rules.includes_subtree("client/Library/Search"));
        assert!(!rules.includes_subtree("client/library/search"));
        assert!(!rules.includes_subtree("client/Library/Pipeline"));
        assert!(rules.includes_subtree("client/Library/Artifacts"));
        assert!(rules.includes_subtree("client/Library/Artifacts/0a"));
        assert!(rules.includes_subtree("client/Library/PackageCache"));

        // An unanchored exclusion can match at any depth.
        let unanchored = rules_from(&["/client/Library/", "!*.tmp"]);
        assert!(!unanchored.includes_subtree("client/Library/Artifacts"));

        // A `**` exclusion blocks subtrees under its prefix.
        let cargo = rules_from(&["/target/", "!/target/**/incremental/"]);
        assert!(!cargo.includes_subtree("target/debug"));
    }

    #[test]
    fn unity_rules_prune_empty_dirs_only_inside_library() {
        let temp = tempfile::tempdir().unwrap();
        let project = Project {
            engine: "unity",
            root: "client".to_owned(),
            version: None,
            local_packages: Vec::new(),
            verified_files: Vec::new(),
            cache_dirs: Vec::new(),
            left_behind: Vec::new(),
        };
        let rules = Rules::load(temp.path(), &[project], false, false, &Config::default()).unwrap();
        assert!(!rules.keep_empty_dirs("client/Library/BuildCache/00/deadbeef"));
        assert!(!rules.keep_empty_dirs("client/Library/ShaderCache/00"));
        assert!(rules.keep_empty_dirs("client/Assets/EmptyFolder"));
        assert!(rules.keep_empty_dirs("client/Packages/EmptyFolder"));
        assert!(rules.keep_empty_dirs("client/ProjectSettings/EmptyFolder"));
        assert!(rules.keep_empty_dirs("other/Library/BuildCache/00"));
    }

    fn rules_from(lines: &[&str]) -> Rules {
        rules(lines)
    }
}
