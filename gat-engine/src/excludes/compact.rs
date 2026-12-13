//! Pure policy for compacting `gat.lock`'s tracked paths into gat's
//! managed `.git/info/exclude` block, kept separate from reading and
//! writing the managed block itself (`super`).
//!
//! The rendered block contains, in order:
//! 1. `git.ignore_patterns` -- user-configured, written verbatim, in
//!    configured order.
//! 2. One rule per `gat.lock` entry that (1) does not already cover, as
//!    broad as `git.exclude_granularity` allows ([`PathRules`]).
//!
//! Git matches every untracked path against every rule, so a rule per file
//! costs Git time quadratic in the tracked path count. A directory rule
//! covers every path below it at once, but hides whatever else is untracked
//! there, so it is written only for a directory Git tracks nothing in.

/// How a desired path that no configured pattern covers is excluded.
pub(super) enum PathRules {
    /// An exact rule per path.
    File,
    /// One rule for the highest directory above a path that Git tracks
    /// nothing in; an exact rule where every directory above it holds a
    /// tracked path.
    Directory(gat_io::GitTrackedDirectories),
}

impl PathRules {
    /// The rules `cfg` asks for when each stands for exactly one desired
    /// path, so a change to the desired set is the same change to the rules.
    /// Only those are known without observing Git.
    pub fn per_path(cfg: &gat_core::config::Config) -> Option<Self> {
        match cfg.git.exclude_granularity() {
            gat_core::config::ExcludeGranularity::File => Some(Self::File),
            gat_core::config::ExcludeGranularity::Directory => None,
        }
    }

    /// The directory whose rule excludes `path`, if a directory rule may.
    pub fn directory_of<'path>(&self, path: &'path str) -> Option<&'path str> {
        let Self::Directory(tracked) = self else {
            return None;
        };
        // Tracked directories are closed under ancestry, so the first
        // untracked ancestor from the root is the highest one.
        path.match_indices('/')
            .map(|(end, _)| &path[..end])
            .find(|directory| !tracked.contains(directory))
    }

    /// Whether these are [`Self::per_path`] rules.
    pub const fn is_per_path(&self) -> bool {
        matches!(self, Self::File)
    }

    /// Fold everything that decides [`Self::directory_of`] into `hasher`.
    pub fn fingerprint_into(&self, hasher: &mut blake3::Hasher) {
        match self {
            Self::File => hasher.update(b"file\0"),
            Self::Directory(tracked) => {
                tracked.fingerprint_into(hasher.update(b"directory\0"));
                hasher
            }
        };
    }
}

/// Proven literal-directory coverage plus the unchanged Git-ignore matcher
/// for patterns whose syntax cannot safely be translated to lexical ranges.
/// Pruning is safe because configured patterns cannot un-exclude paths.
pub(super) struct IgnoreCoveragePlan {
    pub excluded: gat_io::DesiredPathExclusions,
    residual: Option<gat_io::GitIgnoreMatcher>,
}

impl IgnoreCoveragePlan {
    pub fn new(patterns: &[gat_core::git_ignore::GitIgnorePattern]) -> Self {
        let mut directories = Vec::new();
        let mut residual = Vec::new();
        for pattern in patterns {
            if let Some(directory) = literal_directory(pattern.as_str()) {
                directories.push(directory);
            } else {
                residual.push(pattern.as_str());
            }
        }
        Self {
            excluded: gat_io::DesiredPathExclusions::new(directories),
            residual: (!residual.is_empty()).then(|| gat_io::GitIgnoreMatcher::new(residual)),
        }
    }

    /// Whether a pattern that has no lexical-range translation covers `path`.
    /// Patterns are validated exclusion-only, so every match is non-negated.
    pub fn residual_matches(&self, path: &gat_core::lexical_path::GatPath) -> bool {
        self.residual
            .as_ref()
            .is_some_and(|matcher| matcher.is_ignored(path.as_str()))
    }

    pub fn covers(&self, path: &gat_core::lexical_path::GatPath) -> bool {
        self.excluded.contains(path) || self.residual_matches(path)
    }
}

fn literal_directory(pattern: &str) -> Option<gat_core::lexical_path::GatPath> {
    let directory = pattern.strip_prefix('/')?.strip_suffix('/')?;
    if directory
        .chars()
        .any(|c| c.is_whitespace() || c.is_control() || matches!(c, '*' | '?' | '[' | ']' | '\\'))
    {
        return None;
    }
    gat_core::lexical_path::GatPath::parse_canonical(directory).ok()
}

/// The unoptimized matcher for every configured pattern; coverage plans must
/// agree with it.
#[cfg(test)]
pub(super) fn build_pattern_search(
    patterns: &[gat_core::git_ignore::GitIgnorePattern],
) -> Option<gat_io::GitIgnoreMatcher> {
    (!patterns.is_empty()).then(|| {
        gat_io::GitIgnoreMatcher::new(
            patterns
                .iter()
                .map(gat_core::git_ignore::GitIgnorePattern::as_str),
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use gat_core::git_ignore::GitIgnorePattern;

    fn patterns(raw: &[&str]) -> Vec<GitIgnorePattern> {
        raw.iter()
            .map(|p| GitIgnorePattern::parse(*p).unwrap())
            .collect()
    }

    fn directory_rules(tracked: &[&str]) -> PathRules {
        PathRules::Directory(gat_io::GitTrackedDirectories::of(
            tracked.iter().map(|path| path.as_bytes()),
        ))
    }

    #[test]
    fn directory_rule_is_the_highest_directory_git_tracks_nothing_in() {
        let rules = directory_rules(&["README.md", "src/main.rs", "data/README.md", "a/b/c/x"]);
        for (path, directory) in [
            ("assets/model.bin", Some("assets")),
            ("assets/deep/er/model.bin", Some("assets")),
            ("data/raw/model.bin", Some("data/raw")),
            ("data/raw/deep/model.bin", Some("data/raw")),
            ("a/b/c/d/model.bin", Some("a/b/c/d")),
            ("a/b/sibling/model.bin", Some("a/b/sibling")),
            ("data0/model.bin", Some("data0")),
            ("data/model.bin", None),
            ("src/model.bin", None),
            ("a/b/c/model.bin", None),
            ("model.bin", None),
        ] {
            assert_eq!(rules.directory_of(path), directory, "{path}");
            assert_eq!(PathRules::File.directory_of(path), None, "{path}");
        }
    }

    #[test]
    fn only_file_rules_are_per_path() {
        assert!(PathRules::File.is_per_path());
        assert!(!directory_rules(&[]).is_per_path());
    }

    #[test]
    fn fingerprint_separates_granularities_and_tracked_directories() {
        let fingerprint = |rules: &PathRules| {
            let mut hasher = blake3::Hasher::new();
            rules.fingerprint_into(&mut hasher);
            *hasher.finalize().as_bytes()
        };
        let untracked = fingerprint(&directory_rules(&[]));
        assert_ne!(fingerprint(&PathRules::File), untracked);
        assert_ne!(fingerprint(&directory_rules(&["src/x"])), untracked);
        assert_eq!(
            fingerprint(&directory_rules(&["src/x"])),
            fingerprint(&directory_rules(&["src/y", "top"]))
        );
    }

    #[test]
    fn coverage_plan_matches_git_ignore_semantics() {
        let paths = [
            "data",
            "data/a",
            "data/sub/x.bin",
            "data0/x",
            "Data/x",
            "other/data/a",
            "emptydir",
            "keep.bin",
            "keep.txt",
            "é/a",
            "a b/x",
            "data/[x]/a",
            "data/a\nb",
        ];
        for rules in [
            vec![],
            vec!["/data/"],
            vec!["/data/sub/", "/data/", "/data/"],
            vec!["*.bin"],
            vec!["/data/", "*.bin", "/é/", "/emptydir/"],
            vec!["data/", "/data/**", "/a b/"],
            vec!["/data/[x]/", "/data//", "/data/./"],
        ] {
            let patterns = patterns(&rules);
            let plan = IgnoreCoveragePlan::new(&patterns);
            let original = build_pattern_search(&patterns);
            for path in paths {
                let path = gat_core::lexical_path::GatPath::parse_canonical(path).unwrap();
                assert_eq!(
                    plan.covers(&path),
                    original
                        .as_ref()
                        .is_some_and(|s| s.is_ignored(path.as_str())),
                    "{rules:?}: {path}"
                );
            }
        }
    }

    #[test]
    fn ambiguous_directory_rules_remain_residual() {
        for pattern in [
            "data/",
            "/data",
            "/",
            "/data//",
            "/data/../",
            "/data/./",
            "/a b/",
            "/a\tb/",
            "/a*b/",
            "/a?b/",
            "/a[b]/",
            "/a\\b/",
        ] {
            assert!(literal_directory(pattern).is_none(), "{pattern:?}");
        }
        assert!(literal_directory("/data/models/").is_some());
        assert!(literal_directory("/é/").is_some());
    }

    #[test]
    fn pattern_matches_simple_glob() {
        let search = build_pattern_search(&patterns(&["*.safetensors"])).unwrap();
        assert!(search.is_ignored("model.safetensors"));
        assert!(search.is_ignored("nested/model.safetensors"));
        assert!(!search.is_ignored("model.bin"));
    }

    #[test]
    fn pattern_matches_anchored_directory_glob() {
        let search = build_pattern_search(&patterns(&["/artifacts/**/*.bin"])).unwrap();
        assert!(search.is_ignored("artifacts/sub/x.bin"));
        assert!(!search.is_ignored("other/artifacts/sub/x.bin"));
    }

    #[test]
    fn pattern_matches_directory_pattern_covers_descendants() {
        let search = build_pattern_search(&patterns(&["/data/"])).unwrap();
        assert!(search.is_ignored("data/models/x.bin"));
        assert!(!search.is_ignored("data2/x.bin"));
    }

    #[test]
    fn no_patterns_builds_no_search() {
        assert!(build_pattern_search(&[]).is_none());
    }
}
