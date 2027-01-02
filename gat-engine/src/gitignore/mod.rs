//! Gat's managed block in the repository's root `.gitignore`: the rules
//! that keep every Gat-tracked path out of Git.
//!
//! The block contains the configured `git.ignore_patterns`, then derived
//! rules covering the remaining tracked paths. Sync and every mutation
//! run the same [`Reconciliation`]. A mutation can also propose rules for
//! the paths it just tracked. Text outside the block belongs to the user.
//!
//! The block closes by re-including Gat's own committed files, even if an
//! earlier rule such as `/*` would hide them from Git.
//!
//! `git.manage_gitignore false` turns all of it off.

use crate::repository::Repository as Repo;
use gat_core::config::Config;
use gat_core::git_ignore::{GitIgnorePattern, GitIgnoreRule};
use gat_core::lexical_path::GatPathRef;
use gat_core::lock::CanonicalDesiredIdentity;
use gat_core::managed_block::{self, BEGIN, END, Edit};
use gat_core::newline::strip_terminator;
use gat_io::{
    DesiredWalk, GitIgnoreObservation, GitIgnoreProof, LockStore, RepositoryLayout, ValidatedLock,
};
use std::cell::OnceCell;
use std::collections::HashSet;
use std::ops::Range;

mod error;
mod reconciliation;

pub use error::GitIgnoreError;
pub use error::GitIgnoreFailureKind;
use error::Result;
use reconciliation::Reconciliation;

/// Opens every block: whose it is, and where a reader's own patterns go.
const HEADER: &str =
    "# Managed by Gat: edits are overwritten. Configure git.ignore_patterns to add patterns.\n";
/// A configured pattern can look exactly like a derived rule. Keep its
/// provenance so unsetting it also removes it from the candidate set.
const PATTERNS_BEGIN: &str = "# Patterns from git.ignore_patterns";
const PATTERNS_END: &str = "# End of git.ignore_patterns";
/// Introduces the lines closing every block.
const KEEP_HEADER: &str = "# Keep Gat's own files in Git.\n";

/// Read each complete configured section as a single comment, preserving
/// its byte range for fragment cleanup. Never scan past another opening
/// marker when looking for a missing end marker. Gat writes only UTF-8, so a
/// line in another encoding reads as an empty one, which holds no rule.
fn block_lines(text: &[u8]) -> impl Iterator<Item = (Range<usize>, &str)> {
    let decode = |line| str::from_utf8(strip_terminator(line)).unwrap_or_default();
    let mut lines = text.split_inclusive(|byte| *byte == b'\n');
    let mut offset = 0;
    std::iter::from_fn(move || {
        let line = lines.next()?;
        let start = offset;
        offset += line.len();
        let text = decode(line);
        if text == PATTERNS_BEGIN
            && let Some(end) = lines
                .clone()
                .map(decode)
                .take_while(|line| !matches!(*line, BEGIN | PATTERNS_BEGIN))
                .position(|line| line == PATTERNS_END)
        {
            offset += lines.by_ref().take(end + 1).map(<[u8]>::len).sum::<usize>();
        }
        Some((start..offset, text))
    })
}

/// A line of a [`BlockConfig::fragments`] run.
struct FragmentLine<'a> {
    range: Range<usize>,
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

/// A current store can stream the same desired paths as the validated lock.
/// Mutations can also propose rules for newly tracked paths.
#[derive(Clone, Copy)]
enum Tracked<'a> {
    Lock(&'a ValidatedLock),
    Store {
        state: &'a gat_io::GitIgnoreState<'a>,
        proposed: &'a [GitIgnoreRule<'a>],
    },
}

impl Tracked<'_> {
    /// Visit paths in lexical order until one needs full reconciliation.
    /// A failed store read must still abort the operation.
    fn all_paths_in_order(self, mut accept: impl FnMut(GatPathRef<'_>) -> bool) -> Result<bool> {
        let state = match self {
            Self::Lock(lock) => return Ok(lock.ordered_paths().all(accept)),
            Self::Store { state, .. } => state,
        };
        enum Stop {
            Mismatch,
            Failed(GitIgnoreError),
        }
        impl From<gat_io::StateStoreError> for Stop {
            fn from(error: gat_io::StateStoreError) -> Self {
                Self::Failed(error.into())
            }
        }
        match state.walk_desired_paths(|path| {
            accept(path)
                .then_some(DesiredWalk::Next)
                .ok_or(Stop::Mismatch)
        }) {
            Ok(()) => Ok(true),
            Err(Stop::Mismatch) => Ok(false),
            Err(Stop::Failed(error)) => Err(error),
        }
    }
}

/// What configuration contributes to the block: the pinned patterns and
/// one rule per mount.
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
                .map(|mount| GitIgnoreRule::path(mount.target.as_borrowed()))
                .collect(),
        })
    }

    /// Everything besides the block itself that decides what reconciliation
    /// writes: the desired set's content identity (see
    /// [`gat_io::StateStore::desired_identity`]), the lines around the derived
    /// rules, which include the pinned patterns, and the mounts' rules.
    fn fingerprint(&self, desired: &CanonicalDesiredIdentity) -> [u8; 32] {
        let (opening, closing) = (self.opening(), Self::closing());
        let mut hasher = blake3::Hasher::new();
        hasher.update(desired.as_bytes());
        let texts = [opening.as_str(), closing.as_str()]
            .into_iter()
            .chain(self.mounts.iter().map(GitIgnoreRule::as_str));
        for text in texts {
            hasher.update(&(text.len() as u64).to_le_bytes());
            hasher.update(text.as_bytes());
        }
        *hasher.finalize().as_bytes()
    }

    /// Render a new body only when the existing one needs to change.
    /// An empty replacement removes the block.
    fn replacement(&self, existing: Option<&str>, rules: &[GitIgnoreRule<'_>]) -> Option<String> {
        if self.pinned.is_empty() && rules.is_empty() {
            return existing.map(|_| String::new());
        }
        let mut body = self.opening();
        let closing = Self::closing();
        if existing.is_some_and(|held| Self::holds(held, &body, &closing, rules)) {
            return None;
        }
        for rule in rules {
            body.push_str(rule.as_str());
            body.push('\n');
        }
        body.push_str(&closing);
        Some(body)
    }

    /// [`HEADER`], then the pinned patterns, verbatim and in their order.
    fn opening(&self) -> String {
        let mut lines = String::from(HEADER);
        if self.pinned.is_empty() {
            return lines;
        }
        lines.push_str(PATTERNS_BEGIN);
        lines.push('\n');
        for pattern in self.pinned {
            // A configured comment must not become a block delimiter.
            if matches!(
                pattern.as_str(),
                BEGIN | END | PATTERNS_BEGIN | PATTERNS_END
            ) {
                lines.push_str("# ");
            }
            lines.push_str(pattern.as_str());
            lines.push('\n');
        }
        lines.push_str(PATTERNS_END);
        lines.push('\n');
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
    fn fragments(before: &[u8]) -> Vec<FragmentLine<'_>> {
        let mut found = Vec::new();
        let mut lines = block_lines(before).peekable();
        while let Some((range, text)) = lines.next() {
            if text != BEGIN {
                continue;
            }
            let Some((header, _)) = lines.next_if(|&(_, next)| next == HEADER.trim_end()) else {
                continue;
            };
            found.push(FragmentLine {
                range: range.start..header.end,
                rule: None,
            });
            while let Some((range, text)) = lines.peek() {
                let rule = GitIgnoreRule::parse(text);
                if rule.is_none() && *text != PATTERNS_BEGIN {
                    break;
                }
                found.push(FragmentLine {
                    range: range.clone(),
                    rule,
                });
                lines.next();
            }
            // A lost end marker can leave the closing lines intact. Stop
            // there even if the user's next line looks like a derived rule.
            for expected in Self::closing().lines() {
                let Some((range, _)) = lines.next_if(|&(_, line)| line == expected) else {
                    break;
                };
                found.push(FragmentLine { range, rule: None });
            }
        }
        found
    }

    /// The derived lines of a block with the expected opening and closing.
    fn derived_lines<'a>(
        body: &'a str,
        opening: &str,
        closing: &str,
    ) -> Option<std::str::Lines<'a>> {
        let mut lines = body.lines();
        (opening.lines().all(|line| lines.next() == Some(line))
            && closing
                .lines()
                .rev()
                .all(|line| lines.next_back() == Some(line)))
        .then_some(lines)
    }

    /// Whether `body` already holds this configuration and exactly `rules`,
    /// in any order. Their order means nothing to Git, and Git's union merge
    /// does not keep it: rewriting a merged block only to sort it would leave
    /// the working tree dirty after every merge and checkout.
    fn holds(body: &str, opening: &str, closing: &str, rules: &[GitIgnoreRule<'_>]) -> bool {
        let Some(lines) = Self::derived_lines(body, opening, closing) else {
            return false;
        };
        let expected = rules.iter().map(GitIgnoreRule::as_str);
        if lines.clone().eq(expected.clone()) {
            return true;
        }
        // A sorted, unique block that differs is already known stale.
        // Only a possible union merge needs an unordered comparison.
        if lines.clone().is_sorted_by(|a, b| a < b) {
            return false;
        }
        let mut held: Vec<_> = lines.collect();
        held.sort_unstable();
        held.dedup();
        held.into_iter().eq(expected)
    }

    /// The count of a block that holds just the exact rule of every tracked
    /// path, found without building any rule. Tracked paths never lie below
    /// one another, so none of those rules can make another redundant. A
    /// checkout that updates `gat.lock` and `.gitignore` together leaves one.
    fn exact_rules(body: &str, tracked: Tracked<'_>) -> Result<Option<usize>> {
        let Some(mut lines) = Self::derived_lines(body, HEADER, &Self::closing()) else {
            return Ok(None);
        };
        let mut scratch = String::new();
        let mut matches = |path: GatPathRef<'_>, line: Option<&str>| {
            scratch.clear();
            line.is_some_and(|line| {
                GitIgnoreRule::append_exact_path(&mut scratch, path) == Some(line)
            })
        };
        match tracked {
            Tracked::Lock(lock) => {
                // Check the tail before merging a long common prefix.
                let Some(last) = lock.last_path() else {
                    return Ok(None);
                };
                let count = lock.len();
                let exact = matches(last, lines.next_back())
                    && lock
                        .ordered_paths()
                        .take(count - 1)
                        .all(|path| matches(path, lines.next()))
                    && lines.next().is_none();
                Ok(exact.then_some(count))
            }
            Tracked::Store { state, .. } => {
                let count = lines.clone().count();
                // A path added or dropped alone shows here, before any walk.
                if count == 0 || state.desired_count()? != count as u64 {
                    return Ok(None);
                }
                let exact = tracked.all_paths_in_order(|path| matches(path, lines.next()))?;
                Ok(exact.then_some(count))
            }
        }
    }

    /// Render a missing block directly unless an approximation or reordered
    /// escape requires the full coverage and sorting pass.
    fn missing_block(existing: &[u8], tracked: Tracked<'_>) -> Result<Option<(Edit, usize)>> {
        let mut out = String::from(HEADER);
        let mut previous = None;
        let mut count = 0;
        let exact = tracked.all_paths_in_order(|path| {
            let start = out.len();
            if GitIgnoreRule::append_exact_path(&mut out, path).is_none() {
                return false;
            }
            if let Some(range) = previous.replace(start..out.len())
                && out[range] >= out[start..]
            {
                return false;
            }
            out.push('\n');
            count += 1;
            true
        })?;
        if !exact {
            return Ok(None);
        }
        if count == 0 {
            return Ok(Some((Edit::Unchanged, 0)));
        }
        out.push_str(&Self::closing());
        Ok(Some((managed_block::converge(existing, &out), count)))
    }

    /// The edit that reconciles the block `existing` holds with the tracked
    /// paths and how many rules the block then has.
    fn reconcile(&self, existing: &[u8], tracked: Tracked<'_>) -> Result<(Edit, usize)> {
        let (before, body) = managed_block::split(existing);
        // A body that is not text is not Gat's work: rebuild it from nothing.
        let body = body.map(|body| str::from_utf8(body).unwrap_or_default());
        let fragments = Self::fragments(before);
        let proposed: &[GitIgnoreRule<'_>] = match tracked {
            Tracked::Lock(_) => &[],
            Tracked::Store { proposed, .. } => proposed,
        };
        if self.pinned.is_empty()
            && self.mounts.is_empty()
            && fragments.is_empty()
            && proposed.is_empty()
        {
            if let Some(body) = body {
                if let Some(count) = Self::exact_rules(body, tracked)? {
                    return Ok((Edit::Unchanged, count));
                }
            } else if let Some(result) = Self::missing_block(existing, tracked)? {
                return Ok(result);
            }
        }
        let candidates: Vec<_> = block_lines(body.unwrap_or_default().as_bytes())
            .filter_map(|(_, text)| GitIgnoreRule::parse(text))
            .chain(
                fragments
                    .iter()
                    .filter_map(|line| line.rule.as_ref())
                    .map(GitIgnoreRule::borrowed),
            )
            .chain(self.mounts.iter().map(GitIgnoreRule::borrowed))
            .chain(proposed.iter().map(GitIgnoreRule::borrowed))
            .collect();
        let rules = Reconciliation::reconcile(self.pinned, &candidates, |visit| match tracked {
            Tracked::Lock(lock) => {
                DesiredWalk::over_paths(lock.entries().map(|entry| entry.path), visit)
            }
            Tracked::Store { state, .. } => state.walk_desired_paths(visit),
        })?;
        let replacement = self.replacement(body, &rules);
        let apply = |text: &[u8]| {
            replacement
                .as_deref()
                .map_or(Edit::Unchanged, |body| managed_block::converge(text, body))
        };
        let edit = if fragments.is_empty() {
            apply(existing)
        } else {
            // A rule the block does not take over may be the user's own line
            // directly below the fragment, so it stays where it is.
            let mut text = Vec::with_capacity(existing.len());
            let mut copied = 0;
            for line in &fragments {
                if line
                    .rule
                    .as_ref()
                    .is_none_or(|rule| rules.binary_search(rule).is_ok())
                {
                    text.extend_from_slice(&existing[copied..line.range.start]);
                    copied = line.range.end;
                }
            }
            text.extend_from_slice(&existing[copied..]);
            match apply(&text) {
                Edit::Unchanged if text.is_empty() => Edit::Remove,
                Edit::Unchanged => Edit::Replace(text),
                edit => edit,
            }
        };
        Ok((edit, self.pinned.len() + rules.len()))
    }

    fn preview(&self, existing: &[u8], tracked: Tracked<'_>) -> Result<GitIgnoreStatus> {
        let (edit, count) = self.reconcile(existing, tracked)?;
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
    let lock = LockStore::read_repository(repo.layout())?;
    let (status, _) = publish(repo, &block, Tracked::Lock(&lock), None)?;
    Ok(Some(status))
}

/// What reconciling the managed block with `lock` would do, leaving
/// `.gitignore` as it is. `None` where `git.manage_gitignore` is off.
pub(crate) fn preview(
    repo: &Repo,
    cfg: &Config,
    lock: &ValidatedLock,
) -> Result<Option<GitIgnoreStatus>> {
    let Some(block) = BlockConfig::of(cfg) else {
        return Ok(None);
    };
    let existing = gat_io::read_gitignore(repo.layout())?.unwrap_or_default();
    block.preview(&existing, Tracked::Lock(lock)).map(Some)
}

/// Check the same inputs as a mutating sync without recording evidence or
/// writing a block. If the record is stale, reuse the file that proved it.
pub(crate) fn preview_mirror(
    repo: &Repo,
    cfg: &Config,
    state: &gat_io::GitIgnoreState<'_>,
) -> Result<Option<GitIgnoreStatus>> {
    let Some(block) = BlockConfig::of(cfg) else {
        return Ok(None);
    };
    let expected = block.fingerprint(&state.desired_identity()?);
    let existing = match state.preview_proof::<GitIgnoreError>(repo.layout(), expected)? {
        GitIgnoreProof::Current { count } => {
            return Ok(Some(GitIgnoreStatus {
                changed: false,
                count,
            }));
        }
        GitIgnoreProof::Stale(Some(file)) => file.into_contents(),
        GitIgnoreProof::Stale(None) => gat_io::read_gitignore(repo.layout())?.unwrap_or_default(),
    };
    block
        .preview(
            &existing,
            Tracked::Store {
                state,
                proposed: &[],
            },
        )
        .map(Some)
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
/// 3. **Reconcile**: anything else.
///
/// A proposed rule can earn its place while nothing else changed, so the
/// proof is enough only if the block already holds every proposed rule.
pub(crate) fn reconcile_proven(
    repo: &Repo,
    state: &mut gat_io::GitIgnoreState<'_>,
    cfg: &Config,
    proposed: &[GitIgnoreRule],
) -> Result<Option<GitIgnoreStatus>> {
    let Some(block) = BlockConfig::of(cfg) else {
        return Ok(None);
    };
    let expected = block.fingerprint(&state.desired_identity()?);
    let observed = match state.prove::<GitIgnoreError>(repo.layout(), expected)? {
        GitIgnoreProof::Current { count } => {
            if holds_proposed(repo, proposed)? {
                return Ok(Some(GitIgnoreStatus {
                    changed: false,
                    count,
                }));
            }
            None
        }
        GitIgnoreProof::Stale(observed) => observed,
    };
    let (status, update) = publish(repo, &block, Tracked::Store { state, proposed }, observed)?;
    state.record_gitignore_output(expected, status.count, update)?;
    Ok(Some(status))
}

fn holds_proposed(repo: &Repo, proposed: &[GitIgnoreRule<'_>]) -> Result<bool> {
    if proposed.is_empty() {
        return Ok(true);
    }
    let existing = gat_io::read_gitignore(repo.layout())?.unwrap_or_default();
    let body = managed_block::extract_body(&existing).unwrap_or_default();
    let mut absent: HashSet<_> = proposed.iter().map(GitIgnoreRule::as_str).collect();
    Ok(block_lines(body).any(|(_, line)| absent.remove(line) && absent.is_empty()))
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
    tracked: Tracked<'_>,
    observed: Option<GitIgnoreObservation>,
) -> Result<(GitIgnoreStatus, gat_io::GitIgnoreUpdate)> {
    let (update, count) = gat_io::mutate_gitignore(repo.layout(), observed, |existing| {
        block.reconcile(existing, tracked)
    })?;
    let status = GitIgnoreStatus {
        changed: update.changed(),
        count,
    };
    Ok((status, update))
}

/// How the root `.gitignore` compares with the rules required by the lock.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GitIgnoreInspect {
    /// `git.manage_gitignore` is off.
    Unmanaged,
    Current,
    Stale,
    /// The block exists, but its expected contents could not be determined.
    PresentButUnvalidated,
    /// No block exists and it is unclear whether one is needed.
    UnableToDeriveExpected,
}

pub(crate) fn inspect(
    repo: &Repo,
    lock: &OnceCell<Option<ValidatedLock>>,
) -> Result<GitIgnoreInspect> {
    let cfg = repo.load_config().ok();
    if unmanaged(cfg.as_ref()) {
        return Ok(GitIgnoreInspect::Unmanaged);
    }
    let existing = gat_io::read_gitignore(repo.layout())?.unwrap_or_default();
    Ok(
        match inspect_existing(repo, cfg.as_ref(), &existing, lock) {
            Some(status) if status.changed => GitIgnoreInspect::Stale,
            Some(_) => GitIgnoreInspect::Current,
            None if managed_block::extract_body(&existing).is_some() => {
                GitIgnoreInspect::PresentButUnvalidated
            }
            None => GitIgnoreInspect::UnableToDeriveExpected,
        },
    )
}

/// Only an explicit opt-out waives inspection. Invalid configuration
/// leaves the block unvalidated and must never authorize cleanup.
fn unmanaged(cfg: Option<&Config>) -> bool {
    cfg.is_some_and(|cfg| !cfg.git.manage_gitignore())
}

fn inspect_existing(
    repo: &Repo,
    cfg: Option<&Config>,
    existing: &[u8],
    lock: &OnceCell<Option<ValidatedLock>>,
) -> Option<GitIgnoreStatus> {
    let block = BlockConfig::of(cfg?)?;
    let lock = lock
        .get_or_init(|| LockStore::read_repository(repo.layout()).ok())
        .as_ref()?;
    block.preview(existing, Tracked::Lock(lock)).ok()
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
    let cfg = repo.load_config().ok();
    if unmanaged(cfg.as_ref()) {
        return Ok(GitIgnoreClean::Unmanaged);
    }
    let (_, outcome) = gat_io::mutate_gitignore(repo.layout(), None, |existing| -> Result<_> {
        if managed_block::extract_body(existing).is_none() {
            return Ok((Edit::Unchanged, GitIgnoreClean::Absent));
        }
        Ok(
            match inspect_existing(repo, cfg.as_ref(), existing, &OnceCell::new()) {
                Some(status) if status.changed => (
                    managed_block::converge(existing, ""),
                    GitIgnoreClean::RemovedStale,
                ),
                Some(_) => (Edit::Unchanged, GitIgnoreClean::Current),
                None => (Edit::Unchanged, GitIgnoreClean::PreservedUnvalidated),
            },
        )
    })?;
    Ok(outcome)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_harness::{git_repo, repository};
    use crate::test_support::refresh_desired_index;
    use gat_core::lexical_path::GatPath;
    use gat_core::lock::Lock;
    use gat_io::StateStore;
    use gat_io::gitignore_test_support as hooks;
    use gat_io::lock_test_support::validated_lock;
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
        refresh_desired_index(repo, &mut store).unwrap();
        store
    }

    fn configure(repo: &Repo, change: impl FnOnce(&mut gat_core::config::GitConfig)) {
        let mut cfg = repo.load_config().unwrap();
        change(&mut cfg.git);
        repo.write_config_fixture(&cfg).unwrap();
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
        let body = str::from_utf8(managed_block::extract_body(text.as_bytes())?).unwrap();
        let body = body.strip_prefix(HEADER).expect("header");
        Some(body.strip_suffix(KEPT).expect("kept lines").to_owned())
    }

    fn merged_block(rules: &str) -> String {
        format!("{BEGIN}\n{HEADER}{rules}{KEPT}{END}\n")
    }

    #[test]
    fn sharded_blocks_are_written_and_recognized_in_path_order() {
        let tmp = git_repo();
        let repo = repository(tmp.path());
        // The second name belongs to 00.tsv, ahead of the first on disk.
        let lock = lock_of(&["a", "file-0000344.bin"]);
        gat_io::lock_test_support::write_lock_externally(
            repo.layout(),
            &lock,
            gat_core::lock::LockShardLevels::new(1).unwrap(),
        )
        .unwrap();
        let lock = LockStore::read_repository(repo.layout()).unwrap();
        assert_eq!(lock.entries().next().unwrap().path, "file-0000344.bin");
        let mut store = StateStore::open(repo.layout()).unwrap();
        refresh_desired_index(&repo, &mut store).unwrap();
        let state = store.gitignore_state();
        let block = merged_block("/a\n/file-0000344.bin\n").into_bytes();
        let body = str::from_utf8(managed_block::extract_body(&block).unwrap()).unwrap();
        for tracked in [
            Tracked::Lock(&lock),
            Tracked::Store {
                state: &state,
                proposed: &[],
            },
        ] {
            assert_eq!(
                BlockConfig::missing_block(b"", tracked).unwrap(),
                Some((Edit::Replace(block.clone()), 2))
            );
            assert_eq!(BlockConfig::exact_rules(body, tracked).unwrap(), Some(2));
        }
    }

    #[test]
    fn a_missing_block_sorts_rendered_rules_and_reconciles_surrogate_wildcards() {
        for (paths, expected) in [
            (["z", "a"], "/a\n/z\n"),
            // Escaping a literal '*' reverses these paths' lexical order.
            (["a*", "a-"], "/a-\n/a\\*\n"),
            // Git can only represent the line feed with a wildcard.
            (["a\nb", "axb"], "/a?b\n"),
            (["dir/a\r ", "dir/é[1]"], "/dir/a[\r]\\ \n/dir/é\\[1\\]\n"),
        ] {
            let tmp = git_repo();
            let repo = repository(tmp.path());
            let lock = lock_of(&paths);
            let status = reconcile_lock(&repo, &lock).unwrap();
            assert_eq!(status.count, expected.lines().count());
            assert_eq!(block(tmp.path()).unwrap(), expected);
            assert!(!preview_lock(&repo, &lock).changed);

            let mut store = store_with_lock(&repo, &lock);
            let user = b"caf\xe9/\r\n";
            let file = gitignore(tmp.path());
            std::fs::write(&file, user).unwrap();
            assert_eq!(reconcile_store(&repo, &mut store, &[]), status);
            let rendered = merged_block(expected).replace('\n', "\r\n");
            assert_eq!(
                std::fs::read(file).unwrap(),
                [user.as_slice(), rendered.as_bytes()].concat()
            );
        }
    }

    #[test]
    fn a_fragment_can_supply_a_directory_rule_without_a_complete_block() {
        let tmp = git_repo();
        let repo = repository(tmp.path());
        let mut store = store_with_lock(&repo, &lock_of(&["data/a", "data/b"]));
        std::fs::write(gitignore(tmp.path()), format!("{BEGIN}\n{HEADER}/data\n")).unwrap();
        assert_eq!(reconcile_store(&repo, &mut store, &[]).count, 1);
        assert_eq!(
            std::fs::read_to_string(gitignore(tmp.path())).unwrap(),
            merged_block("/data\n")
        );
    }

    #[test]
    fn a_matching_prefix_does_not_hide_missing_stale_or_broader_rules() {
        let tmp = git_repo();
        let repo = repository(tmp.path());
        let lock = lock_of(&["a", "data/file"]);
        for (held, expected) in [
            ("/a\n", "/a\n/data/file\n"),
            ("/a\n/data/file\n/stale\n", "/a\n/data/file\n"),
            ("/a\n/data\n", "/a\n/data\n"),
            ("/a\n/data/*\n", "/a\n/data/*\n"),
        ] {
            std::fs::write(gitignore(tmp.path()), merged_block(held)).unwrap();
            let status = reconcile_lock(&repo, &lock).unwrap();
            assert_eq!(status.changed, held != expected);
            assert_eq!(block(tmp.path()).unwrap(), expected);
        }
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
            format!("{BEGIN}\n{HEADER}/a.bin\n{KEPT}/a.bin\n*.log\n"),
        )
        .unwrap();
        reconcile_lock(&repo, &lock_of(&["a.bin"])).unwrap();
        assert_eq!(
            std::fs::read_to_string(gitignore(tmp.path())).unwrap(),
            format!("/a.bin\n*.log\n{}", merged_block("/a.bin\n"))
        );
    }

    #[test]
    fn a_cached_block_does_not_hide_a_new_merge_fragment() {
        let tmp = git_repo();
        let repo = repository(tmp.path());
        let lock = lock_of(&["data/a.bin"]);
        let mut store = store_with_lock(&repo, &lock);
        reconcile_store(&repo, &mut store, &[]);

        let previous = merged_block("/data/a.bin\n");
        let merged = format!("{BEGIN}\n{HEADER}/data\n{previous}");
        std::fs::write(gitignore(tmp.path()), merged).unwrap();
        assert!(preview_lock(&repo, &lock).changed);
        assert!(reconcile_store(&repo, &mut store, &[]).changed);
        assert_eq!(block(tmp.path()).unwrap(), "/data\n");
        assert!(!preview_lock(&repo, &lock).changed);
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
        Ok(publish(repo, &block, Tracked::Lock(&validated_lock(lock)), None)?.0)
    }

    /// What reconciling the managed block with `lock` would do.
    fn preview_lock(repo: &Repo, lock: &Lock) -> GitIgnoreStatus {
        let cfg = repo.load_config().unwrap();
        preview(repo, &cfg, &validated_lock(lock))
            .unwrap()
            .expect("managed")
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
        let mut store = store_with_lock(&repo, &Lock::default());
        assert!(!reconcile_store(&repo, &mut store, &[]).changed);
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
    fn a_proposal_the_block_already_answers_changes_no_state() {
        let tmp = git_repo();
        let repo = repository(tmp.path());
        let mut store = store_with_lock(&repo, &lock_of(&["data/a.bin", "data/b.bin"]));
        let adopted = reconcile_store(&repo, &mut store, &["/data/*.bin"]);
        let visited = || gat_io::state_test_support::snapshot().walked_paths;
        let _blocker =
            gat_io::state_test_support::block_writes(&tmp.path().join(".gat/state/state.sqlite3"));

        let before = visited();
        let held = reconcile_store(&repo, &mut store, &["/data/*.bin"]);
        assert_eq!(visited(), before, "the proof makes a walk unnecessary");
        // Only a walk can tell that nothing needs this rule.
        let unneeded = reconcile_store(&repo, &mut store, &["/data/*.bin", "/unused/*"]);
        assert!(visited() > before);

        for status in [held, unneeded] {
            assert_eq!((status.changed, status.count), (false, adopted.count));
        }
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

    /// A checkout can bring any block along with a new lock.
    #[test]
    fn store_and_lock_agree_on_a_block_neither_has_recorded() {
        let paths = ["a.bin", "dir/[z].bin", "dir/x y.bin", "dir0", "é/ü.bin"];
        let exact = "/a.bin\n/dir/\\[z\\].bin\n/dir/x y.bin\n/dir0\n/é/ü.bin\n";
        for (held, kept) in [
            (exact.to_owned(), true),
            (exact.replace("/dir0\n", ""), false),
            (exact.replace("/dir0", "/dir1"), false),
            (exact.replace("/a.bin", "/*.bin"), true),
            (exact.replace("/dir0", "/dir"), false),
            (format!("{exact}/unused\n"), false),
        ] {
            let from_lock = git_repo();
            let repo = repository(from_lock.path());
            std::fs::write(gitignore(from_lock.path()), merged_block(&held)).unwrap();
            let expected = reconcile_lock(&repo, &lock_of(&paths)).unwrap();

            let from_store = git_repo();
            let repo = repository(from_store.path());
            let mut store = store_with_lock(&repo, &lock_of(&paths));
            std::fs::write(gitignore(from_store.path()), merged_block(&held)).unwrap();
            let status = reconcile_store(&repo, &mut store, &[]);

            assert_eq!(status, expected, "{held}");
            assert_eq!(status.changed, !kept, "{held}");
            assert_eq!(block(from_store.path()), block(from_lock.path()), "{held}");
        }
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
        assert_eq!(preview(&repo, &cfg, &validated_lock(&lock)).unwrap(), None);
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

        // An unmanaged file need not even be readable as UTF-8.
        let path = gitignore(tmp.path());
        std::fs::write(&path, [0xff]).unwrap();
        let reads = hooks::content_read_count();
        assert_eq!(
            inspect(&repo, &OnceCell::new()).unwrap(),
            GitIgnoreInspect::Unmanaged
        );
        assert_eq!(clean(&repo).unwrap(), GitIgnoreClean::Unmanaged);
        assert_eq!(hooks::content_read_count(), reads);
        assert_eq!(std::fs::read(path).unwrap(), [0xff]);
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
            format!(
                "{PATTERNS_BEGIN}\n*.safetensors\n/data/\n/unused/\n{PATTERNS_END}\n/other.bin\n"
            )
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
        assert_eq!(
            block(tmp.path()).unwrap(),
            format!("{PATTERNS_BEGIN}\n/data/\n{PATTERNS_END}\n")
        );

        set_ignore_patterns(&repo, &[]);
        assert!(reconcile_store(&repo, &mut store, &[]).changed);
        assert_eq!(block(tmp.path()).unwrap(), "/data/a.bin\n");
        assert!(!reconcile_store(&repo, &mut store, &[]).changed);
    }

    #[test]
    fn obsolete_configured_patterns_in_a_merge_do_not_become_derived_rules() {
        let tmp = git_repo();
        let repo = repository(tmp.path());
        let lock = lock_of(&["a.bin", "data/a.bin", "models/a.bin"]);
        let old_patterns = format!("{PATTERNS_BEGIN}\n/data/\n*.tmp\n{PATTERNS_END}\n");
        let fragment = format!("{BEGIN}\n{HEADER}{old_patterns}/models\n");
        let complete = merged_block(&format!("{old_patterns}/a.bin\n"));
        let merged = format!("{fragment}*.log\n{complete}").replace('\n', "\r\n");
        let path = gitignore(tmp.path());
        std::fs::write(&path, merged).unwrap();
        assert!(reconcile_lock(&repo, &lock).unwrap().changed);
        let body = merged_block("/a.bin\n/data/a.bin\n/models\n");
        assert_eq!(
            std::fs::read_to_string(path).unwrap(),
            format!("*.log\n{body}").replace('\n', "\r\n")
        );
        assert!(!preview_lock(&repo, &lock).changed);
    }

    #[test]
    fn configured_marker_comments_cannot_split_the_managed_block() {
        let tmp = git_repo();
        let repo = repository(tmp.path());
        set_ignore_patterns(&repo, &[END, BEGIN, PATTERNS_BEGIN, PATTERNS_END]);

        reconcile_lock(&repo, &lock_of(&["a.bin"])).unwrap();

        assert_eq!(
            block(tmp.path()).unwrap(),
            format!(
                "{PATTERNS_BEGIN}\n# {END}\n# {BEGIN}\n# {PATTERNS_BEGIN}\n# {PATTERNS_END}\n{PATTERNS_END}\n/a.bin\n"
            )
        );
        assert!(!preview_lock(&repo, &lock_of(&["a.bin"])).changed);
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
            assert_eq!(
                inspect(&repo, &OnceCell::new()).unwrap(),
                GitIgnoreInspect::Current
            );
            assert_eq!(clean(&repo).unwrap(), GitIgnoreClean::Absent);
            assert_eq!(std::fs::read_to_string(&path).unwrap(), user);
            reconcile_lock(&repo, &lock_of(&["a.bin"])).unwrap();
            assert_eq!(
                inspect(&repo, &OnceCell::new()).unwrap(),
                GitIgnoreInspect::Stale
            );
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
        assert_eq!(
            inspect(&repo, &OnceCell::new()).unwrap(),
            GitIgnoreInspect::UnableToDeriveExpected
        );
        assert_eq!(clean(&repo).unwrap(), GitIgnoreClean::Absent);

        let path = gitignore(tmp.path());
        let original = format!("{BEGIN}\n/big.bin\n{END}\n");
        std::fs::write(&path, &original).unwrap();
        assert_eq!(
            inspect(&repo, &OnceCell::new()).unwrap(),
            GitIgnoreInspect::PresentButUnvalidated
        );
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
    fn rules_in_another_encoding_keep_their_bytes() {
        let tmp = git_repo();
        let repo = repository(tmp.path());
        let user = b"caf\xe9/\n";
        // Gat's own block is always text, so one that is not gets rebuilt.
        let damaged = [user, BEGIN.as_bytes(), b"\n/\xe9\n", END.as_bytes(), b"\n"].concat();
        for held in [user.as_slice(), &damaged] {
            std::fs::write(gitignore(tmp.path()), held).unwrap();
            assert!(reconcile_lock(&repo, &lock_of(&["a.bin"])).unwrap().changed);
            assert_eq!(
                std::fs::read(gitignore(tmp.path())).unwrap(),
                [user, merged_block("/a.bin\n").as_bytes()].concat()
            );
            assert!(!preview_lock(&repo, &lock_of(&["a.bin"])).changed);
        }
        assert!(reconcile_lock(&repo, &Lock::default()).unwrap().changed);
        assert_eq!(std::fs::read(gitignore(tmp.path())).unwrap(), user);
    }

    #[test]
    fn the_fingerprint_covers_every_input_of_the_block() {
        let desired = CanonicalDesiredIdentity::empty();
        let pattern = |text: &str| GitIgnorePattern::parse(text).unwrap();
        let mount = |path: &str| GitIgnoreRule::path(GatPathRef::parse_canonical(path).unwrap());
        let (one, two) = ([pattern("a")], [pattern("a"), pattern("b")]);
        let prints: HashSet<_> = [
            (&[][..], vec![]),
            (&one[..], vec![]),
            (&two[..], vec![]),
            (&[][..], vec!["a"]),
            (&one[..], vec!["b"]),
        ]
        .into_iter()
        .map(|(pinned, mounts)| {
            let mounts = mounts.into_iter().map(mount).collect();
            BlockConfig { pinned, mounts }.fingerprint(&desired)
        })
        .collect();
        assert_eq!(prints.len(), 5);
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

    /// Rewrites landing between the stats that bracket every content read must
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

        for error in [proven.err().unwrap(), reconciled.err().unwrap()] {
            assert_eq!(error.failure_kind(), GitIgnoreFailureKind::Conflict);
        }
    }

    #[test]
    fn a_single_rewrite_during_the_read_is_read_again() {
        let tmp = git_repo();
        let repo = repository(tmp.path());
        reconcile_lock(&repo, &lock_of(&["a.bin"])).unwrap();

        let mut rewrite = Some(rewrite_on(tmp.path()));
        hooks::set(move |path: &Path| {
            if let Some(mut rewrite) = rewrite.take() {
                rewrite(path);
            }
        });
        let result = reconcile_lock(&repo, &lock_of(&["a.bin", "b.bin"]));
        hooks::clear();

        assert!(result.unwrap().changed);
        let text = std::fs::read_to_string(gitignore(tmp.path())).unwrap();
        assert_eq!(
            text,
            format!("{BEGIN}\n{HEADER}/a.bin\n/b.bin\n{KEPT}{END}\n# concurrent edit\n")
        );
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
    fn a_directory_rule_created_during_repair_survives_the_retry() {
        let tmp = git_repo();
        let repo = repository(tmp.path());
        let lock = lock_of(&["data/a", "data/b"]);
        hooks::set_before_revalidate(|path| {
            std::fs::write(path, merged_block("/data\n")).unwrap();
        });
        let result = reconcile_lock(&repo, &lock);
        hooks::clear_before_revalidate();

        let status = result.unwrap();
        assert_eq!((status.changed, status.count), (false, 1));
        assert_eq!(block(tmp.path()).unwrap(), "/data\n");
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
