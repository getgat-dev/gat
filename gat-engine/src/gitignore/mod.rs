//! Gat's managed block in the repository's root `.gitignore`: the rules
//! that keep every Gat-tracked path out of Git.
//!
//! The block opens with a comment telling a reader that Gat owns it, then
//! the configured `git.ignore_patterns`, verbatim, and continues with the rules [`Reconciliation`] settles on: every tracked path
//! those patterns leave uncovered is covered by a rule, and no rule covers
//! nothing. Sync and every mutation run that same reconciliation; a
//! mutation only adds the rules it proposes for what it just tracked.
//! Everything outside the block's marker lines belongs to the user.
//!
//! The block closes by re-including what Gat itself commits, under a
//! comment saying so, so that no line before them hides those files from Git: not a broad rule of the
//! block, such as the root's `/*` that `gat add .` proposes, nor a line of
//! the user's above it.
//!
//! `git.manage_gitignore false` turns all of it off.

use crate::repository::Repository as Repo;
use gat_core::config::Config;
use gat_core::git_ignore::{GitIgnorePattern, GitIgnoreRule};
use gat_core::lexical_path::GatPath;
use gat_core::lock::Lock;
use gat_core::managed_block::{self, BEGIN, END, Edit};
use gat_io::{DesiredWalk, GitIgnoreObservation, GitIgnoreProof, LockStore, RepositoryLayout};

mod error;
mod reconciliation;

pub use error::GitIgnoreError;
pub use error::GitIgnoreFailureKind;
use error::Result;
use reconciliation::Reconciliation;

/// Opens every block: whose it is, and where a reader's own patterns go.
const HEADER: &str =
    "# Managed by Gat: edits are overwritten. Configure git.ignore_patterns to add patterns.\n";
/// Introduces the lines closing every block.
const KEEP_HEADER: &str = "# Keep Gat's own files in Git.\n";

/// A line of a [`BlockConfig::fragments`] run.
struct FragmentLine<'a> {
    range: std::ops::Range<usize>,
    /// The rule on it; `None` for a line only Gat writes.
    rule: Option<GitIgnoreRule<'a>>,
}

/// Whether a reconciliation changed `.gitignore`, and how many rules Gat
/// now manages there, for a `uv sync`-style status line after a command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GitIgnoreStatus {
    pub changed: bool,
    pub count: usize,
}

/// What configuration contributes to the block: the pinned patterns and
/// one rule per mount. Only this reads `git.manage_gitignore`.
struct BlockConfig<'cfg> {
    pinned: &'cfg [GitIgnorePattern],
    /// A mount owns everything below its target, so one rule covers it.
    mounts: Vec<GitIgnoreRule<'static>>,
}

impl<'cfg> BlockConfig<'cfg> {
    /// `None` where `git.manage_gitignore` is off.
    fn of(cfg: &'cfg Config) -> Option<Self> {
        cfg.git.manage_gitignore().then(|| Self {
            pinned: cfg.git.effective_ignore_patterns(),
            mounts: cfg
                .mounts
                .by_name
                .values()
                .map(|mount| GitIgnoreRule::path(&mount.target))
                .collect(),
        })
    }

    /// Everything besides the block itself that decides what reconciliation
    /// writes: this configuration and the desired set's content identity
    /// (see [`gat_io::StateStore::desired_fingerprint`]).
    fn fingerprint(&self, desired_fingerprint: &[u8; 32]) -> [u8; 32] {
        let mut hasher = blake3::Hasher::new();
        hasher.update(b"gat-gitignore-v1\0");
        hasher.update(desired_fingerprint);
        // Either text can contain NUL, so lengths frame both lists.
        hasher.update(&(self.pinned.len() as u64).to_le_bytes());
        let texts = self
            .pinned
            .iter()
            .map(GitIgnorePattern::as_str)
            .chain(self.mounts.iter().map(GitIgnoreRule::as_str));
        for text in texts {
            hasher.update(&(text.len() as u64).to_le_bytes());
            hasher.update(text.as_bytes());
        }
        *hasher.finalize().as_bytes()
    }

    /// The block's body: [`Self::opening`], then `rules`, then
    /// [`Self::closing`]. With nothing to ignore there is no body, and so no
    /// block.
    fn render(&self, rules: &[GitIgnoreRule<'_>]) -> String {
        if self.pinned.is_empty() && rules.is_empty() {
            return String::new();
        }
        let mut body = self.opening();
        for rule in rules {
            body.push_str(rule.as_str());
            body.push('\n');
        }
        body.push_str(&Self::closing());
        body
    }

    /// [`HEADER`], then the pinned patterns, verbatim and in their order.
    fn opening(&self) -> String {
        let mut lines = String::from(HEADER);
        for pattern in self.pinned {
            // A configured comment must not become a block delimiter.
            if matches!(pattern.as_str(), BEGIN | END) {
                lines.push_str("# ");
            }
            lines.push_str(pattern.as_str());
            lines.push('\n');
        }
        lines
    }

    /// The lines keeping Gat's own committed files in Git's sight whatever
    /// was written above them, in the block or before it.
    fn closing() -> String {
        let mut lines = String::from(KEEP_HEADER);
        for name in RepositoryLayout::COMMITTED_ROOT_NAMES {
            lines.push_str("!/");
            lines.push_str(name);
            lines.push('\n');
            if name == RepositoryLayout::LOCK_NAME {
                // Reopening the directory alone leaves shards subject to
                // globs like /**/*.tsv.
                lines.push_str("!/");
                lines.push_str(name);
                lines.push_str("/**\n");
            }
        }
        lines
    }

    /// The lines of unclosed Gat blocks ahead of the live one. A union merge
    /// leaves such a fragment where both sides added their first block and
    /// one also added a line above it: the closing lines the sides share are
    /// merged into one. A fragment starts with the marker and [`HEADER`], and
    /// ends at the first line that could not be in a block.
    fn fragments<'a>(&self, existing: &'a str) -> Vec<FragmentLine<'a>> {
        let header = HEADER.trim_end();
        // The lines a block holds whatever its rules.
        let fixed = self.opening() + &Self::closing();
        let mut found = Vec::new();
        let mut inside = false;
        let mut offset = 0;
        let mut lines = managed_block::preceding(existing)
            .split_inclusive('\n')
            .map(|line| (line.len(), gat_core::newline::strip_terminator(line)))
            .peekable();
        while let Some((len, text)) = lines.next() {
            let opens = text == BEGIN && lines.peek().is_some_and(|&(_, next)| next == header);
            let rule = GitIgnoreRule::parse(text);
            let own = opens || (inside && fixed.lines().any(|line| line == text));
            inside = own || (inside && rule.is_some());
            if inside {
                found.push(FragmentLine {
                    range: offset..offset + len,
                    rule: rule.filter(|_| !own),
                });
            }
            offset += len;
        }
        found
    }

    /// Whether `body` already holds this configuration and exactly `rules`,
    /// in any order. Their order means nothing to Git, and Git's union merge
    /// does not keep it: rewriting a merged block only to sort it would leave
    /// the working tree dirty after every merge and checkout.
    fn holds(&self, body: &str, rules: &[GitIgnoreRule<'_>]) -> bool {
        let (opening, closing) = (self.opening(), Self::closing());
        let opening: Vec<&str> = opening.lines().collect();
        let closing: Vec<&str> = closing.lines().collect();
        let body: Vec<&str> = body.lines().collect();
        let Some(held) = body
            .strip_prefix(opening.as_slice())
            .and_then(|rest| rest.strip_suffix(closing.as_slice()))
            .filter(|held| !rules.is_empty() && held.len() >= rules.len())
        else {
            return false;
        };
        let mut held = held.to_vec();
        held.sort_unstable();
        held.dedup();
        // Reconciled rules are sorted and unique already.
        held.into_iter().eq(rules.iter().map(GitIgnoreRule::as_str))
    }

    /// The edit that reconciles the block `existing` holds with the tracked
    /// paths `walk_tracked` offers, and how many rules the block then has.
    /// The candidates are the rules already in the block, those in
    /// [`Self::fragments`], one per configured mount, and `proposed`.
    fn reconcile(
        &self,
        existing: &str,
        proposed: &[GitIgnoreRule],
        walk_tracked: impl FnOnce(&mut dyn FnMut(&GatPath) -> Result<DesiredWalk>) -> Result<()>,
    ) -> Result<(Edit, usize)> {
        let body = managed_block::extract_body(existing).unwrap_or_default();
        let fragments = self.fragments(existing);
        let candidates: Vec<_> = body
            .lines()
            .filter_map(GitIgnoreRule::parse)
            .chain(
                fragments
                    .iter()
                    .filter_map(|line| line.rule.as_ref())
                    .map(GitIgnoreRule::borrowed),
            )
            .chain(self.mounts.iter().map(GitIgnoreRule::borrowed))
            .chain(proposed.iter().map(GitIgnoreRule::borrowed))
            .collect();
        let mut reconciliation = Reconciliation::new(self.pinned, &candidates);
        walk_tracked(&mut |path| Ok(reconciliation.cover(path)))?;
        let rules = reconciliation.finish();
        let wanted = self.render(&rules);
        let edit = if fragments.is_empty() {
            match managed_block::converge(existing, &wanted) {
                Edit::Replace(_) if self.holds(body, &rules) => Edit::Unchanged,
                edit => edit,
            }
        } else {
            // A rule the block does not take over may be the user's own line
            // directly below the fragment, so it stays where it is.
            let mut text = String::with_capacity(existing.len());
            let mut copied = 0;
            for line in &fragments {
                if line
                    .rule
                    .as_ref()
                    .is_none_or(|rule| rules.binary_search(rule).is_ok())
                {
                    text.push_str(&existing[copied..line.range.start]);
                    copied = line.range.end;
                }
            }
            text.push_str(&existing[copied..]);
            match managed_block::converge(&text, &wanted) {
                Edit::Unchanged if text.is_empty() => Edit::Remove,
                Edit::Unchanged => Edit::Replace(text),
                edit => edit,
            }
        };
        Ok((edit, self.pinned.len() + rules.len()))
    }

    /// What reconciling `existing` with `lock` would do, without doing it.
    fn preview(&self, existing: &str, lock: &Lock) -> Result<GitIgnoreStatus> {
        let (edit, count) =
            self.reconcile(existing, &[], |visit| DesiredWalk::over_lock(lock, visit))?;
        Ok(GitIgnoreStatus {
            changed: edit != Edit::Unchanged,
            count,
        })
    }
}

/// Reconcile the managed block with the on-disk `gat.lock`, for
/// maintenance. `None` where `git.manage_gitignore` is off.
pub fn reconcile(repo: &Repo) -> Result<Option<GitIgnoreStatus>> {
    let cfg = repo.load_config().map_err(Box::new)?;
    let Some(block) = BlockConfig::of(&cfg) else {
        return Ok(None);
    };
    // Justified full read: the block must cover every tracked path, so this
    // operation's input is the full desired state. Callers that already hold
    // a refreshed mirror use [`reconcile_proven`], which streams the same
    // paths out of SQLite instead.
    let lock = LockStore::load_repository(repo.layout())?;
    let (status, _) = publish(repo, &block, &[], None, |visit| {
        DesiredWalk::over_lock(&lock, visit)
    })?;
    Ok(Some(status))
}

/// What reconciling the managed block with `lock` would do, leaving
/// `.gitignore` as it is. `None` where `git.manage_gitignore` is off.
pub(crate) fn preview(repo: &Repo, cfg: &Config, lock: &Lock) -> Result<Option<GitIgnoreStatus>> {
    let Some(block) = BlockConfig::of(cfg) else {
        return Ok(None);
    };
    let existing = gat_io::read_gitignore(repo.layout())?.unwrap_or_default();
    block.preview(&existing, lock).map(Some)
}

/// The reconciliation sync and every repository mutation share. `proposed`
/// holds the rules a mutation suggests for the paths it just tracked.
///
/// Reconciling a block with the desired state it was reconciled with before
/// changes nothing, so an unchanged block and unchanged inputs prove the
/// work done. Three tiers, cheapest first:
/// 1. **Proof hit**: the recorded input fingerprint still matches and one
///    stat of `.gitignore` matches the recorded stat proof. The file is
///    never read.
/// 2. **Proof miss, inputs unchanged**: the fingerprint matches but the
///    stat proof does not. The file is read once, coherently, and only the
///    managed block's lines are compared against the recorded identity. A
///    read that straddles a rewrite fails closed; one that finds the block
///    changed is the read the reconciliation then starts from.
/// 3. **Reconcile**: anything else, and always when a rule is proposed,
///    since a proposal can earn its place while nothing else changed.
pub(crate) fn reconcile_proven(
    repo: &Repo,
    state: &mut gat_io::GitIgnoreState<'_>,
    cfg: &Config,
    proposed: &[GitIgnoreRule],
) -> Result<Option<GitIgnoreStatus>> {
    let Some(block) = BlockConfig::of(cfg) else {
        return Ok(None);
    };
    let expected = block.fingerprint(&state.desired_fingerprint()?);
    let observed = if proposed.is_empty() {
        match state.prove::<GitIgnoreError>(repo.layout(), expected)? {
            GitIgnoreProof::Current { count } => {
                return Ok(Some(GitIgnoreStatus {
                    changed: false,
                    count,
                }));
            }
            GitIgnoreProof::Stale(observed) => observed,
        }
    } else {
        None
    };
    let (status, update) = publish(repo, &block, proposed, observed, |visit| {
        state.walk_desired_paths::<GitIgnoreError>(visit)
    })?;
    state.record_gitignore_output(expected, status.count, update)?;
    Ok(Some(status))
}

/// Reconcile the block `.gitignore` holds (see [`BlockConfig::reconcile`])
/// and write the result unless nothing changed. `observed` is that file
/// where the caller has just read it. The receipt beside the status is the
/// evidence [`reconcile_proven`] records to prove the block current later.
///
/// Coherent observation of the file, bounded retries and atomic publication
/// are [`gat_io::mutate_gitignore`]'s; a retry reconciles afresh against
/// what the file then holds.
fn publish(
    repo: &Repo,
    block: &BlockConfig<'_>,
    proposed: &[GitIgnoreRule],
    observed: Option<GitIgnoreObservation>,
    walk_tracked: impl Fn(&mut dyn FnMut(&GatPath) -> Result<DesiredWalk>) -> Result<()>,
) -> Result<(GitIgnoreStatus, gat_io::GitIgnoreUpdate)> {
    let (update, count) = gat_io::mutate_gitignore(repo.layout(), observed, |existing| {
        block.reconcile(existing, proposed, &walk_tracked)
    })?;
    let status = GitIgnoreStatus {
        changed: update.changed(),
        count,
    };
    Ok((status, update))
}

/// How the root `.gitignore` compares with the rules required by the lock.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GitInspect {
    /// `git.manage_gitignore` is off.
    Unmanaged,
    Current,
    Stale,
    /// The block exists, but its expected contents could not be determined.
    PresentButUnvalidated,
    /// No block exists and it is unclear whether one is needed.
    UnableToDeriveExpected,
}

pub(crate) fn inspect(repo: &Repo) -> Result<GitInspect> {
    let existing = gat_io::read_gitignore(repo.layout())?.unwrap_or_default();
    Ok(inspect_existing(repo, &existing))
}

fn inspect_existing(repo: &Repo, existing: &str) -> GitInspect {
    let preview = || -> Result<Option<GitIgnoreStatus>> {
        let cfg = repo.load_config().map_err(Box::new)?;
        let Some(block) = BlockConfig::of(&cfg) else {
            return Ok(None);
        };
        // Justified full read: see [`reconcile`].
        let lock = LockStore::load_repository(repo.layout())?;
        block.preview(existing, &lock).map(Some)
    };
    match preview() {
        Ok(None) => GitInspect::Unmanaged,
        Ok(Some(status)) if status.changed => GitInspect::Stale,
        Ok(Some(_)) => GitInspect::Current,
        Err(_) if managed_block::extract_body(existing).is_some() => {
            GitInspect::PresentButUnvalidated
        }
        Err(_) => GitInspect::UnableToDeriveExpected,
    }
}

/// Outcome of cleaning the root `.gitignore` in this worktree.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GitIgnoreClean {
    Absent,
    Unmanaged,
    Current,
    RemovedStale,
    PreservedUnvalidated,
}

/// Always validate the file generation being edited, including on retry.
pub(crate) fn clean(repo: &Repo) -> Result<GitIgnoreClean> {
    let (_, outcome) = gat_io::mutate_gitignore(repo.layout(), None, |existing| -> Result<_> {
        if managed_block::extract_body(existing).is_none() {
            return Ok((Edit::Unchanged, GitIgnoreClean::Absent));
        }
        Ok(match inspect_existing(repo, existing) {
            GitInspect::Unmanaged => (Edit::Unchanged, GitIgnoreClean::Unmanaged),
            GitInspect::Current => (Edit::Unchanged, GitIgnoreClean::Current),
            GitInspect::Stale => (
                managed_block::converge(existing, ""),
                GitIgnoreClean::RemovedStale,
            ),
            GitInspect::PresentButUnvalidated | GitInspect::UnableToDeriveExpected => {
                (Edit::Unchanged, GitIgnoreClean::PreservedUnvalidated)
            }
        })
    })?;
    Ok(outcome)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_harness::{git_repo, repository};
    use crate::workspace::sync::desired_index;
    use gat_io::StateStore;
    use gat_io::gitignore_test_support as hooks;
    use std::path::{Path, PathBuf};

    fn lock_of(paths: &[&str]) -> Lock {
        let mut lock = Lock::default();
        for path in paths {
            lock.upsert(
                GatPath::parse_canonical(path).unwrap(),
                gat_core::oid::Oid::from_hex(&"a".repeat(64)).unwrap(),
            );
        }
        lock
    }

    fn store_with_lock(repo: &Repo, lock: &Lock) -> StateStore {
        repo.publish_lock_fixture(lock).unwrap();
        let mut store = StateStore::open(repo.layout()).unwrap();
        desired_index::refresh(repo, &mut store).unwrap();
        store
    }

    fn configure(repo: &Repo, change: impl FnOnce(&mut gat_core::config::GitConfig)) {
        let mut cfg = repo.load_config().unwrap();
        change(&mut cfg.git);
        repo.save_config(&cfg).unwrap();
    }

    fn set_ignore_patterns(repo: &Repo, patterns: &[&str]) {
        configure(repo, |git| {
            git.ignore_patterns = Some(
                patterns
                    .iter()
                    .map(|s| gat_core::git_ignore::GitIgnorePattern::parse(*s).unwrap())
                    .collect(),
            );
        });
    }

    fn gitignore(root: &Path) -> PathBuf {
        gat_io::RepositoryLayout::at(root.to_path_buf()).gitignore_path()
    }

    /// The comment opening every block, spelled out to pin what Gat writes.
    const HEADER: &str =
        "# Managed by Gat: edits are overwritten. Configure git.ignore_patterns to add patterns.\n";

    /// The lines closing every block, which keep Gat's own files in Git.
    const KEPT: &str = "# Keep Gat's own files in Git.\n!/gat.lock\n!/gat.lock/**\n!/gat.yaml\n!/.gitignore\n!/.gatignore\n";

    /// What the managed block ignores: its body between the opening
    /// [`HEADER`] and the closing [`KEPT`] lines. `None` when `.gitignore` holds no block.
    fn block(root: &Path) -> Option<String> {
        let text = std::fs::read_to_string(gitignore(root)).ok()?;
        let body = managed_block::extract_body(&text)?;
        let body = body.strip_prefix(HEADER).expect("header");
        Some(body.strip_suffix(KEPT).expect("kept lines").to_owned())
    }

    fn merged_block(rules: &str) -> String {
        format!("{BEGIN}\n{HEADER}{rules}{KEPT}{END}\n")
    }

    #[test]
    fn a_union_merged_block_in_another_order_is_left_alone() {
        let tmp = git_repo();
        let repo = repository(tmp.path());
        let lock = lock_of(&["a.bin", "b.bin", "c.bin"]);
        // Git can also repeat a rule both sides added.
        let merged = merged_block("/c.bin\n/a.bin\n/b.bin\n/a.bin\n");
        std::fs::write(gitignore(tmp.path()), &merged).unwrap();
        assert!(!preview_lock(&repo, &lock).changed);
        let status = reconcile_lock(&repo, &lock).unwrap();
        assert_eq!((status.changed, status.count), (false, 3));
        assert_eq!(
            std::fs::read_to_string(gitignore(tmp.path())).unwrap(),
            merged
        );

        // A change that matters sorts the rules again.
        reconcile_lock(&repo, &lock_of(&["a.bin", "c.bin"])).unwrap();
        assert_eq!(block(tmp.path()).unwrap(), "/a.bin\n/c.bin\n");
    }

    #[test]
    fn rules_after_the_kept_lines_are_not_left_alone() {
        let tmp = git_repo();
        let repo = repository(tmp.path());
        std::fs::write(
            gitignore(tmp.path()),
            format!("{BEGIN}\n{HEADER}{KEPT}/a.bin\n{END}\n"),
        )
        .unwrap();
        assert!(reconcile_lock(&repo, &lock_of(&["a.bin"])).unwrap().changed);
        assert_eq!(block(tmp.path()).unwrap(), "/a.bin\n");
    }

    #[test]
    fn a_fragment_left_by_a_union_merge_joins_the_block() {
        let tmp = git_repo();
        let repo = repository(tmp.path());
        let fragment = format!("{BEGIN}\n{HEADER}/b.bin\n/build\n");
        for newline in ["\n", "\r\n"] {
            let merged = format!("foo\n{fragment}*.log\n{}bar\n", merged_block("/a.bin\n"));
            std::fs::write(gitignore(tmp.path()), merged.replace('\n', newline)).unwrap();
            reconcile_lock(&repo, &lock_of(&["a.bin", "b.bin"])).unwrap();
            // `/build` covers nothing tracked, so it may be the user's.
            assert_eq!(
                std::fs::read_to_string(gitignore(tmp.path())).unwrap(),
                format!(
                    "foo\n/build\n*.log\n{}bar\n",
                    merged_block("/a.bin\n/b.bin\n")
                )
                .replace('\n', newline)
            );
        }
        assert!(!preview_lock(&repo, &lock_of(&["a.bin", "b.bin"])).changed);
        reconcile_lock(&repo, &lock_of(&["a.bin"])).unwrap();
        assert!(
            !std::fs::read_to_string(gitignore(tmp.path()))
                .unwrap()
                .contains("b.bin")
        );
    }

    #[test]
    fn a_block_that_lost_its_end_marker_is_absorbed_whole() {
        let tmp = git_repo();
        let repo = repository(tmp.path());
        std::fs::write(
            gitignore(tmp.path()),
            format!("{BEGIN}\n{HEADER}/a.bin\n{KEPT}*.log\n"),
        )
        .unwrap();
        reconcile_lock(&repo, &lock_of(&["a.bin"])).unwrap();
        assert_eq!(
            std::fs::read_to_string(gitignore(tmp.path())).unwrap(),
            format!("*.log\n{}", merged_block("/a.bin\n"))
        );
    }

    #[test]
    fn a_marker_without_gats_header_stays_user_text() {
        let tmp = git_repo();
        let repo = repository(tmp.path());
        let user = format!("{BEGIN}\n/mine\n");
        std::fs::write(gitignore(tmp.path()), &user).unwrap();
        reconcile_lock(&repo, &lock_of(&["mine"])).unwrap();
        assert_eq!(
            std::fs::read_to_string(gitignore(tmp.path())).unwrap(),
            format!("{user}{}", merged_block("/mine\n"))
        );
    }

    fn rule(line: &str) -> GitIgnoreRule<'_> {
        GitIgnoreRule::parse(line).unwrap()
    }

    /// Reconciles `store`'s desired state with `proposed` rules.
    fn reconcile_store(repo: &Repo, store: &mut StateStore, proposed: &[&str]) -> GitIgnoreStatus {
        let cfg = repo.load_config().unwrap();
        let proposed: Vec<_> = proposed.iter().map(|line| rule(line)).collect();
        reconcile_proven(repo, &mut store.gitignore_state(), &cfg, &proposed)
            .unwrap()
            .expect("managed")
    }

    /// Reconciles the managed block with `lock`.
    fn reconcile_lock(repo: &Repo, lock: &Lock) -> Result<GitIgnoreStatus> {
        let cfg = repo.load_config().map_err(Box::new)?;
        let block = BlockConfig::of(&cfg).expect("managed");
        let walk = |visit: &mut dyn FnMut(&GatPath) -> Result<DesiredWalk>| {
            DesiredWalk::over_lock(lock, visit)
        };
        Ok(publish(repo, &block, &[], None, walk)?.0)
    }

    /// What reconciling the managed block with `lock` would do.
    fn preview_lock(repo: &Repo, lock: &Lock) -> GitIgnoreStatus {
        let cfg = repo.load_config().unwrap();
        preview(repo, &cfg, lock).unwrap().expect("managed")
    }

    #[test]
    fn every_block_closes_by_keeping_gats_own_files_in_git() {
        let tmp = git_repo();
        let repo = repository(tmp.path());
        // The user's own line would hide `gat.lock`; the block comes after.
        std::fs::write(gitignore(tmp.path()), "*.lock\n").unwrap();

        reconcile_lock(&repo, &lock_of(&["a.bin"])).unwrap();

        assert_eq!(
            std::fs::read_to_string(gitignore(tmp.path())).unwrap(),
            format!("*.lock\n{BEGIN}\n{HEADER}/a.bin\n{KEPT}{END}\n")
        );
    }

    #[test]
    fn nothing_tracked_means_no_block_and_no_file_of_gats_making() {
        let tmp = git_repo();
        let repo = repository(tmp.path());

        assert!(!reconcile_lock(&repo, &Lock::default()).unwrap().changed);
        assert!(!gitignore(tmp.path()).exists());

        reconcile_lock(&repo, &lock_of(&["a.bin"])).unwrap();
        assert!(reconcile_lock(&repo, &Lock::default()).unwrap().changed);
        assert!(!gitignore(tmp.path()).exists());

        std::fs::write(gitignore(tmp.path()), "*.log\n").unwrap();
        reconcile_lock(&repo, &lock_of(&["a.bin"])).unwrap();
        reconcile_lock(&repo, &Lock::default()).unwrap();
        assert_eq!(
            std::fs::read_to_string(gitignore(tmp.path())).unwrap(),
            "*.log\n"
        );
    }

    #[test]
    fn a_proposed_rule_replaces_the_exact_rules_it_makes_unnecessary() {
        let tmp = git_repo();
        let repo = repository(tmp.path());
        let mut store = store_with_lock(&repo, &lock_of(&["data/a.bin", "data/b.bin", "c.txt"]));

        let status = reconcile_store(&repo, &mut store, &["/data/*.bin", "/unused/*"]);

        assert_eq!(status.count, 2);
        assert_eq!(block(tmp.path()).unwrap(), "/c.txt\n/data/*.bin\n");
    }

    #[test]
    fn an_adopted_rule_stays_until_nothing_tracked_needs_it() {
        let tmp = git_repo();
        let repo = repository(tmp.path());
        let mut store = store_with_lock(&repo, &lock_of(&["data/a.bin", "data/b.bin"]));
        reconcile_store(&repo, &mut store, &["/data"]);
        assert_eq!(block(tmp.path()).unwrap(), "/data\n");

        let mut store = store_with_lock(&repo, &lock_of(&["data/b.bin", "other.bin"]));
        reconcile_store(&repo, &mut store, &[]);
        assert_eq!(block(tmp.path()).unwrap(), "/data\n/other.bin\n");

        let mut store = store_with_lock(&repo, &lock_of(&["other.bin"]));
        reconcile_store(&repo, &mut store, &[]);
        assert_eq!(block(tmp.path()).unwrap(), "/other.bin\n");
    }

    #[test]
    fn a_rule_is_proposed_and_adopted_even_when_nothing_else_changed() {
        let tmp = git_repo();
        let repo = repository(tmp.path());
        let mut store = store_with_lock(&repo, &lock_of(&["data/a.bin"]));
        reconcile_store(&repo, &mut store, &[]);

        let status = reconcile_store(&repo, &mut store, &["/data"]);

        assert!(status.changed);
        assert_eq!(block(tmp.path()).unwrap(), "/data\n");
    }

    #[test]
    fn store_and_lock_reconcile_to_the_same_block() {
        let paths = ["a\nb", "dir/x y.bin", "dir/[z].bin", "top.bin", "é/ü.bin"];
        let from_lock = git_repo();
        reconcile_lock(&repository(from_lock.path()), &lock_of(&paths)).unwrap();

        let from_store = git_repo();
        let repo = repository(from_store.path());
        let mut store = store_with_lock(&repo, &lock_of(&paths));
        reconcile_store(&repo, &mut store, &[]);

        assert_eq!(block(from_store.path()), block(from_lock.path()));
    }

    #[test]
    fn git_ignores_every_tracked_path_through_the_block() {
        let paths = [
            "a\nb",
            "a\r",
            "dir/x y.bin ",
            "dir/[z]*?.bin",
            "#top",
            "!bang",
        ];
        let tmp = git_repo();
        reconcile_lock(&repository(tmp.path()), &lock_of(&paths)).unwrap();

        let body = block(tmp.path()).unwrap();
        let matcher = gat_io::GitIgnoreMatcher::new(body.lines());
        for path in paths {
            assert!(matcher.is_ignored(path), "{path:?} in {body:?}");
        }
        for path in ["dir/x y.bin", "dir/zab.bin", "top", "bang", "ab"] {
            assert!(!matcher.is_ignored(path), "{path:?} in {body:?}");
        }
    }

    #[test]
    fn sync_is_idempotent_and_a_dry_run_writes_nothing() {
        let tmp = git_repo();
        let repo = repository(tmp.path());
        let lock = lock_of(&["a.bin"]);

        let preview = preview_lock(&repo, &lock);
        assert!(preview.changed);
        assert_eq!(preview.count, 1);
        assert!(!gitignore(tmp.path()).exists());

        assert!(reconcile_lock(&repo, &lock).unwrap().changed);
        assert!(!reconcile_lock(&repo, &lock).unwrap().changed);
        assert!(!preview_lock(&repo, &lock).changed);
    }

    #[test]
    fn disabling_management_leaves_gitignore_alone() {
        let tmp = git_repo();
        let repo = repository(tmp.path());
        configure(&repo, |git| git.manage_gitignore = Some(false));
        let lock = lock_of(&["a.bin"]);

        let cfg = repo.load_config().unwrap();
        assert_eq!(preview(&repo, &cfg, &lock).unwrap(), None);
        let mut store = store_with_lock(&repo, &lock);
        let proposed = [rule("/a.bin")];
        assert_eq!(
            reconcile_proven(&repo, &mut store.gitignore_state(), &cfg, &proposed).unwrap(),
            None
        );
        assert!(!gitignore(tmp.path()).exists());

        let user = format!("{BEGIN}\n/stale\n{END}\n");
        std::fs::write(gitignore(tmp.path()), &user).unwrap();
        assert_eq!(reconcile(&repo).unwrap(), None);
        assert_eq!(
            std::fs::read_to_string(gitignore(tmp.path())).unwrap(),
            user
        );
    }

    #[test]
    fn configured_patterns_lead_the_block_and_spare_what_they_cover_a_rule() {
        let tmp = git_repo();
        let repo = repository(tmp.path());
        set_ignore_patterns(&repo, &["*.safetensors", "/data/", "/unused/"]);

        let status = reconcile_lock(
            &repo,
            &lock_of(&["data/a.bin", "m.safetensors", "other.bin"]),
        )
        .unwrap();

        assert_eq!(status.count, 4);
        assert_eq!(
            block(tmp.path()).unwrap(),
            "*.safetensors\n/data/\n/unused/\n/other.bin\n"
        );
    }

    #[test]
    fn the_root_rule_alone_remains_and_reads_back_unchanged() {
        let tmp = git_repo();
        let repo = repository(tmp.path());
        let lock = lock_of(&["a.bin", "data/b.bin", "data/sub/c.bin"]);
        let mut store = store_with_lock(&repo, &lock);
        reconcile_store(&repo, &mut store, &["/data"]);

        let status = reconcile_store(&repo, &mut store, &["/*"]);
        assert!(status.changed);
        assert_eq!(status.count, 1);
        let whole = "/*\n";
        assert_eq!(block(tmp.path()).unwrap(), whole);

        // Read back, the re-including lines are no candidates, and narrower
        // proposals earn nothing beside the rule that covers everything.
        assert!(!reconcile_store(&repo, &mut store, &[]).changed);
        assert!(!reconcile_store(&repo, &mut store, &["/data", "/a.bin"]).changed);
        assert!(!reconcile_lock(&repo, &lock).unwrap().changed);
        assert_eq!(block(tmp.path()).unwrap(), whole);
    }

    #[test]
    fn changing_configured_patterns_alone_reconciles_again() {
        let tmp = git_repo();
        let repo = repository(tmp.path());
        let mut store = store_with_lock(&repo, &lock_of(&["data/a.bin"]));
        reconcile_store(&repo, &mut store, &[]);
        assert_eq!(block(tmp.path()).unwrap(), "/data/a.bin\n");

        set_ignore_patterns(&repo, &["/data/"]);
        assert!(reconcile_store(&repo, &mut store, &[]).changed);
        assert_eq!(block(tmp.path()).unwrap(), "/data/\n");
    }

    #[test]
    fn configured_marker_comments_cannot_split_the_managed_block() {
        let tmp = git_repo();
        let repo = repository(tmp.path());
        set_ignore_patterns(&repo, &[END, BEGIN]);

        reconcile_lock(&repo, &lock_of(&["a.bin"])).unwrap();

        assert_eq!(
            block(tmp.path()).unwrap(),
            format!("# {END}\n# {BEGIN}\n/a.bin\n")
        );
    }

    #[test]
    fn negated_configured_pattern_is_rejected() {
        let tmp = git_repo();
        let repo = repository(tmp.path());
        // Hand-edited: `gat config` would refuse the pattern itself.
        std::fs::write(
            tmp.path().join("gat.yaml"),
            "git:\n  ignore_patterns:\n  - \"!keep.txt\"\n",
        )
        .unwrap();

        let err = reconcile(&repo).unwrap_err();
        assert!(format!("{err:?}").contains("negated"));
    }

    #[test]
    fn inline_and_malformed_markers_are_not_managed_blocks() {
        let tmp = git_repo();
        let repo = repository(tmp.path());
        let path = gitignore(tmp.path());
        for user in [
            format!("# example {BEGIN}\n*.user\n# example {END}\n"),
            format!("{END}\n*.user\n{BEGIN}\n"),
        ] {
            std::fs::write(&path, &user).unwrap();
            assert_eq!(inspect(&repo).unwrap(), GitInspect::Current);
            assert_eq!(clean(&repo).unwrap(), GitIgnoreClean::Absent);
            assert_eq!(std::fs::read_to_string(&path).unwrap(), user);
            reconcile_lock(&repo, &lock_of(&["a.bin"])).unwrap();
            assert_eq!(inspect(&repo).unwrap(), GitInspect::Stale);
            assert_eq!(clean(&repo).unwrap(), GitIgnoreClean::RemovedStale);
            assert_eq!(std::fs::read_to_string(&path).unwrap(), user);
        }
    }

    #[test]
    fn user_lines_and_crlf_line_endings_survive() {
        let tmp = git_repo();
        let repo = repository(tmp.path());
        let path = gitignore(tmp.path());
        std::fs::write(&path, "# my own rule\r\n*.log\r\n").unwrap();

        reconcile_lock(&repo, &lock_of(&["big.bin"])).unwrap();
        reconcile_lock(&repo, &lock_of(&["big.bin", "more.bin"])).unwrap();

        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(
            text,
            format!(
                "# my own rule\r\n*.log\r\n{BEGIN}\r\n{}/big.bin\r\n/more.bin\r\n{}{END}\r\n",
                HEADER.replace('\n', "\r\n"),
                KEPT.replace('\n', "\r\n")
            )
        );
        assert_eq!(clean(&repo).unwrap(), GitIgnoreClean::RemovedStale);
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "# my own rule\r\n*.log\r\n"
        );
    }

    #[test]
    fn invalid_config_distinguishes_an_absent_block_from_one_to_preserve() {
        let tmp = git_repo();
        let repo = repository(tmp.path());
        std::fs::write(tmp.path().join("gat.yaml"), "git: [").unwrap();
        assert_eq!(inspect(&repo).unwrap(), GitInspect::UnableToDeriveExpected);
        assert_eq!(clean(&repo).unwrap(), GitIgnoreClean::Absent);

        let path = gitignore(tmp.path());
        let original = format!("{BEGIN}\n/big.bin\n{END}\n");
        std::fs::write(&path, &original).unwrap();
        assert_eq!(inspect(&repo).unwrap(), GitInspect::PresentButUnvalidated);
        assert_eq!(clean(&repo).unwrap(), GitIgnoreClean::PreservedUnvalidated);
        assert_eq!(std::fs::read_to_string(path).unwrap(), original);
    }

    #[test]
    fn cleanup_deletes_a_file_that_was_only_the_stale_block() {
        let tmp = git_repo();
        let repo = repository(tmp.path());
        let path = gitignore(tmp.path());
        std::fs::write(&path, format!("{BEGIN}\r\n/big.bin\r\n{END}\r\n")).unwrap();

        assert_eq!(clean(&repo).unwrap(), GitIgnoreClean::RemovedStale);

        assert!(!path.exists());
    }

    #[test]
    fn hand_edits_inside_the_block_are_reconciled_away() {
        let tmp = git_repo();
        let repo = repository(tmp.path());
        let mut store = store_with_lock(&repo, &lock_of(&["a.bin"]));
        reconcile_store(&repo, &mut store, &[]);
        std::fs::write(
            gitignore(tmp.path()),
            format!("{BEGIN}\n# note\n*.tmp\n/forged\n/a.bin\n{END}\n"),
        )
        .unwrap();

        assert!(reconcile_store(&repo, &mut store, &[]).changed);

        assert_eq!(block(tmp.path()).unwrap(), "/a.bin\n");
    }

    #[test]
    fn warm_sync_proves_the_block_current_without_reading_it() {
        let tmp = git_repo();
        let repo = repository(tmp.path());
        let mut store = store_with_lock(&repo, &lock_of(&["a.bin"]));
        assert!(reconcile_store(&repo, &mut store, &[]).changed);

        let reads = hooks::content_read_count();
        let status = reconcile_store(&repo, &mut store, &[]);

        assert!(!status.changed);
        assert_eq!(status.count, 1);
        assert_eq!(hooks::content_read_count(), reads);
    }

    #[test]
    fn proof_miss_reads_once_then_refreshes_the_warm_path() {
        let tmp = git_repo();
        let repo = repository(tmp.path());
        let mut store = store_with_lock(&repo, &lock_of(&["a.bin"]));
        reconcile_store(&repo, &mut store, &[]);
        let existing = std::fs::read_to_string(gitignore(tmp.path())).unwrap();
        std::fs::write(gitignore(tmp.path()), format!("# user rule\n{existing}")).unwrap();

        let reads_before = hooks::content_read_count();
        assert!(!reconcile_store(&repo, &mut store, &[]).changed);
        let reads_after = hooks::content_read_count();
        assert_eq!(
            reads_after - reads_before,
            1,
            "a proof miss with an unchanged managed block must read contents once"
        );

        assert!(!reconcile_store(&repo, &mut store, &[]).changed);
        assert_eq!(
            hooks::content_read_count(),
            reads_after,
            "the refreshed proof must make the next verification read-free"
        );
    }

    #[test]
    fn a_deleted_gitignore_is_written_again() {
        let tmp = git_repo();
        let repo = repository(tmp.path());
        let mut store = store_with_lock(&repo, &lock_of(&["a.bin"]));
        reconcile_store(&repo, &mut store, &[]);
        std::fs::remove_file(gitignore(tmp.path())).unwrap();

        assert!(reconcile_store(&repo, &mut store, &[]).changed);

        assert_eq!(block(tmp.path()).unwrap(), "/a.bin\n");
    }

    /// Rewrites `.gitignore` under `repo` whenever `hook` fires for it.
    fn rewrite_on(root: &Path) -> impl FnMut(&Path) + 'static {
        let watched = gitignore(root);
        move |path: &Path| {
            if path == watched {
                let existing = std::fs::read_to_string(path).unwrap();
                std::fs::write(path, format!("{existing}# concurrent edit\n")).unwrap();
            }
        }
    }

    /// A rewrite landing between the stats that bracket a content read must
    /// fail the sync closed, even though the bytes read still hold a
    /// well-formed block. The hook forces the race deterministically.
    #[test]
    fn a_rewrite_during_the_read_fails_the_sync_closed() {
        let tmp = git_repo();
        let repo = repository(tmp.path());
        let mut store = store_with_lock(&repo, &lock_of(&["a.bin"]));
        reconcile_store(&repo, &mut store, &[]);
        // Byte-identical content with a fresh stat: the proof misses, the
        // fingerprint still matches, and the block must be read.
        let existing = std::fs::read_to_string(gitignore(tmp.path())).unwrap();
        std::fs::write(gitignore(tmp.path()), existing).unwrap();
        let cfg = repo.load_config().unwrap();

        hooks::set(rewrite_on(tmp.path()));
        let proven = reconcile_proven(&repo, &mut store.gitignore_state(), &cfg, &[]);
        let reconciled = reconcile_lock(&repo, &lock_of(&["a.bin", "b.bin"]));
        hooks::clear();

        assert!(proven.is_err());
        assert!(reconciled.is_err());
    }

    /// An edit landing after the read but before publication is retried
    /// against what the file then holds, never overwritten.
    #[test]
    fn a_concurrent_edit_before_publication_is_retried() {
        let tmp = git_repo();
        let repo = repository(tmp.path());
        reconcile_lock(&repo, &lock_of(&["a.bin"])).unwrap();

        let mut rewrite = rewrite_on(tmp.path());
        let mut attempts = 0;
        hooks::set_before_revalidate(move |path: &Path| {
            attempts += 1;
            if attempts == 1 {
                rewrite(path);
            }
        });
        let result = reconcile_lock(&repo, &lock_of(&["a.bin", "b.bin"]));
        hooks::clear_before_revalidate();

        assert!(result.unwrap().changed);
        let text = std::fs::read_to_string(gitignore(tmp.path())).unwrap();
        assert_eq!(
            text,
            format!("{BEGIN}\n{HEADER}/a.bin\n/b.bin\n{KEPT}{END}\n# concurrent edit\n")
        );
    }

    #[test]
    fn cleanup_preserves_a_block_repaired_before_publication() {
        let tmp = git_repo();
        let repo = repository(tmp.path());
        let lock = lock_of(&["current.bin"]);
        repo.publish_lock_fixture(&lock).unwrap();
        let path = gitignore(tmp.path());
        std::fs::write(&path, format!("{BEGIN}\n/stale.bin\n{END}\n")).unwrap();
        let repaired = format!("{BEGIN}\n{HEADER}/current.bin\n{KEPT}{END}\n");
        let replacement = repaired.clone();
        hooks::set_before_revalidate(move |path| std::fs::write(path, &replacement).unwrap());
        let result = clean(&repo);
        hooks::clear_before_revalidate();

        assert_eq!(result.unwrap(), GitIgnoreClean::Current);
        assert_eq!(std::fs::read_to_string(path).unwrap(), repaired);
    }

    #[test]
    fn concurrent_edits_on_every_attempt_surface_a_clear_error() {
        let tmp = git_repo();
        let repo = repository(tmp.path());
        reconcile_lock(&repo, &lock_of(&["a.bin"])).unwrap();

        hooks::set_before_revalidate(rewrite_on(tmp.path()));
        let synced = reconcile_lock(&repo, &lock_of(&["a.bin", "b.bin"]));
        let removed = clean(&repo);
        hooks::clear_before_revalidate();

        for message in [
            synced.unwrap_err().to_string(),
            removed.unwrap_err().to_string(),
        ] {
            assert!(
                message.contains("modified concurrently")
                    && message.contains("giving up after 3 attempts"),
                "unexpected error message: {message}"
            );
        }
    }
}
