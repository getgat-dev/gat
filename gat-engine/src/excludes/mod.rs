//! Managed Git exclusions derived from desired paths, explicit ignore
//! patterns, and -- for directory rules -- the directories Git tracks paths
//! in. Sync and mutations maintain one marked `.git/info/exclude` block;
//! unchanged inputs and a valid output proof avoid regeneration.

use crate::repository::Repository as Repo;
use gat_core::lock::Lock;
use gat_io::LockStore;
use gat_io::StateStore;
#[cfg(test)]
use std::path::Path;

mod compact;
mod error;

pub use error::ExcludesError;
use error::Result;

use gat_core::git_ignore::{MANAGED_EXCLUDE_BEGIN as BEGIN, MANAGED_EXCLUDE_END as END};

/// Whether `sync` changed `.git/info/exclude`, and how many paths are now
/// managed there, for a `uv sync`-style status line after every command.
#[derive(Debug)]
pub struct SyncStatus {
    pub changed: bool,
    pub count: usize,
}

/// Regenerate the gat-managed block in `.git/info/exclude` from the
/// on-disk `gat.lock`, `git.ignore_patterns`, and `git.exclude_granularity`.
/// A `git.ignore_patterns` entry (hand-authored) is written verbatim; every
/// `gat.lock` entry it leaves uncovered gets the broadest rule the
/// granularity allows (see [`compact::PathRules`]). A path containing LF
/// has no exact rule, which Git cannot express, and is recorded as a
/// comment instead. Anything outside the marker lines is left untouched.
/// No-op write if nothing changed. Pass `dry_run: true` (from
/// `gat sync --dry-run`) to compute and report what would change without
/// touching `.git/info/exclude` at all.
pub fn sync(repo: &Repo, dry_run: bool) -> Result<SyncStatus> {
    // Justified full read: the managed exclude block names every
    // tracked path, so this operation's *result* is the full desired state.
    // Callers that already hold a refreshed mirror use `sync_from_store`,
    // which streams the same rows out of SQLite instead.
    let lock = LockStore::load_repository(repo.layout())?;
    sync_from_lock(repo, &lock, dry_run)
}

/// How `repo`'s uncovered desired paths become rules under `cfg`. Only
/// directory rules observe Git: exact rules never read its index.
fn path_rules(repo: &Repo, cfg: &gat_core::config::Config) -> Result<compact::PathRules> {
    Ok(match compact::PathRules::per_path(cfg) {
        Some(rules) => rules,
        None => compact::PathRules::Directory(gat_io::GitTrackedDirectories::read(repo.layout())?),
    })
}

/// Combine a desired-lock-set fingerprint (see
/// [`gat_io::StateStore::desired_fingerprint`]) with `rules` and
/// `git.ignore_patterns` into the single fingerprint that decides
/// whether the gat-managed `.git/info/exclude` block needs regenerating.
/// Any input that can change what [`sync_from_lock`] would write (the
/// desired lock set's content identity, how its paths become rules, or the
/// configured exclude patterns) must be folded in here so an unchanged
/// fingerprint really does mean an unchanged managed block.
fn fingerprint(
    desired_fingerprint: &[u8; 32],
    rules: &compact::PathRules,
    ignore_patterns: &[gat_core::git_ignore::GitIgnorePattern],
) -> [u8; 32] {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"gat-excludes-v6\0");
    hasher.update(desired_fingerprint);
    rules.fingerprint_into(&mut hasher);
    for pattern in ignore_patterns {
        // Patterns can contain NUL; a delimiter alone cannot frame the list.
        hasher.update(&(pattern.as_str().len() as u64).to_le_bytes());
        hasher.update(pattern.as_str().as_bytes());
    }
    *hasher.finalize().as_bytes()
}

/// Regenerate the gat-managed block in `.git/info/exclude` from an already
/// loaded `gat.lock`, avoiding a second lock-file read when the caller
/// already has the desired state in memory.
pub fn sync_from_lock(repo: &Repo, lock: &Lock, dry_run: bool) -> Result<SyncStatus> {
    let cfg = repo.load_config().map_err(Box::new)?;
    sync_from_lock_with_config(repo, lock, dry_run, &cfg)
}

/// As [`sync_from_lock`], but reuses an already-loaded effective config
/// snapshot instead of reading `gat.yaml` again -- the entry point a
/// top-level sync (`engine::workspace::sync::sync_from_snapshot`) uses so
/// regenerating `.git/info/exclude` doesn't reload config a second time
/// within one operation.
pub(crate) fn sync_from_lock_with_config(
    repo: &Repo,
    lock: &Lock,
    dry_run: bool,
    cfg: &gat_core::config::Config,
) -> Result<SyncStatus> {
    let rules = path_rules(repo, cfg)?;
    let plan = compact::IgnoreCoveragePlan::new(cfg.git.effective_ignore_patterns());
    let mut body = ExcludeBody::new(cfg);
    for entry in &lock.entries {
        if !plan.covers(&entry.path) {
            body.push_path(&rules, entry.path.as_str());
        }
    }
    Ok(render_with_proof(repo, body.finish(), dry_run)?.0)
}

/// Regenerate the gat-managed block straight from the state store's desired
/// mirror, streaming ordered paths instead of materializing a `Lock`.
#[cfg(test)]
pub fn sync_from_store(repo: &Repo, store: &StateStore, dry_run: bool) -> Result<SyncStatus> {
    let cfg = repo.load_config().map_err(Box::new)?;
    sync_from_store_with_config(repo, store, dry_run, &cfg)
}

/// Regenerate excludes after a mount mutation and record their generating
/// inputs, without reopening desired state or exposing its publication shape.
/// Mount changes are prefix-wide, so they always render in full.
pub(crate) fn sync_from_mount_mutation(
    repo: &Repo,
    session: &mut gat_io::MountMutationSession<'_>,
    cfg: &gat_core::config::Config,
) -> Result<SyncStatus> {
    Ok(sync_proven(repo, &mut session.exclude_state(), cfg, None)?.0)
}

/// As [`sync_from_store`], but reuses an already-loaded effective config
/// snapshot instead of reading `gat.yaml` again.
#[cfg(test)]
pub(crate) fn sync_from_store_with_config(
    repo: &Repo,
    store: &StateStore,
    dry_run: bool,
    cfg: &gat_core::config::Config,
) -> Result<SyncStatus> {
    let body = body_from_paths(cfg, &path_rules(repo, cfg)?, |excluded, visit| {
        store.visit_desired_paths_excluding(excluded, visit)
    })?;
    Ok(render_with_proof(repo, body.finish(), dry_run)?.0)
}

/// The source supplies sorted, unique paths and applies indexed exclusions.
/// Append directly to the final body without retaining another path collection.
/// Path order almost always is rule order, so normalization rarely sorts.
fn body_from_paths(
    cfg: &gat_core::config::Config,
    rules: &compact::PathRules,
    visit_paths: impl FnOnce(
        &gat_io::DesiredPathExclusions,
        &mut dyn FnMut(&gat_core::lexical_path::GatPath) -> Result<()>,
    ) -> Result<()>,
) -> Result<ExcludeBody> {
    let plan = compact::IgnoreCoveragePlan::new(cfg.git.effective_ignore_patterns());
    let mut body = ExcludeBody::new(cfg);
    visit_paths(&plan.excluded, &mut |path| {
        if !plan.residual_matches(path) {
            body.push_path(rules, path.as_str());
        }
        Ok(())
    })?;
    Ok(body)
}

/// A rendered managed block and its rule count; LF-path comments are not rules.
struct RenderedBlock {
    body: String,
    count: usize,
}

/// Builds the canonical managed block: configured patterns verbatim, then
/// the line of each uncovered desired path (its directory's rule, an exact
/// rule, or a comment for an LF path), sorted bytewise and unique. Every
/// rule here excludes, so line order has no Git meaning; the canonical order
/// lets a mutation edit a block of per-path rules line by line
/// ([`apply_delta`]) with the same result as a render.
struct ExcludeBody {
    body: String,
    patterns: usize,
    rules_start: usize,
    last_line: usize,
    /// Rules among the lines after the patterns.
    rules: usize,
    canonical: bool,
    /// The directory, up to and including its closing `/`, that the rule
    /// written for the last path names; empty when that rule names the path.
    covered: String,
}

impl ExcludeBody {
    fn new(cfg: &gat_core::config::Config) -> Self {
        let mut body = String::new();
        let patterns = cfg.git.effective_ignore_patterns();
        for pattern in patterns {
            // Configured comments must not become managed-block delimiters.
            if matches!(pattern.as_str(), BEGIN | END) {
                body.push_str("# ");
            }
            body.push_str(pattern.as_str());
            body.push('\n');
        }
        Self {
            rules_start: body.len(),
            last_line: body.len(),
            body,
            patterns: patterns.len(),
            rules: 0,
            canonical: true,
            covered: String::new(),
        }
    }

    fn push_path(&mut self, rules: &compact::PathRules, path: &str) {
        // Paths arrive sorted, so the paths one directory rule covers arrive
        // together and all but the first need no look at `rules`. `finish`
        // drops the duplicate lines of paths that arrive in any other order.
        if !self.covered.is_empty() && path.starts_with(&self.covered) {
            return;
        }
        let start = self.body.len();
        self.covered.clear();
        if let Some(directory) = render_path_line(&mut self.body, rules, path) {
            self.covered.push_str(directory);
            self.covered.push('/');
        }
        if start > self.rules_start {
            let previous = &self.body[self.last_line..start - 1];
            self.canonical &= previous < &self.body[start..];
        }
        self.end_line(start);
        self.last_line = start;
    }

    /// Append an already-rendered line the caller keeps in canonical order.
    fn push_line(&mut self, line: &str) {
        let start = self.body.len();
        self.body.push_str(line);
        self.end_line(start);
    }

    fn end_line(&mut self, start: usize) {
        self.rules += usize::from(self.body[start..].starts_with('/'));
        self.body.push('\n');
    }

    /// Sort and deduplicate the rule lines unless they already arrived so.
    fn finish(mut self) -> RenderedBlock {
        if !self.canonical {
            let mut lines: Vec<&str> = self.body[self.rules_start..].lines().collect();
            lines.sort_unstable();
            lines.dedup();
            let mut body = String::with_capacity(self.body.len());
            body.push_str(&self.body[..self.rules_start]);
            self.rules = 0;
            for line in lines {
                self.rules += usize::from(line.starts_with('/'));
                body.push_str(line);
                body.push('\n');
            }
            self.body = body;
        }
        RenderedBlock {
            count: self.patterns + self.rules,
            body: self.body,
        }
    }
}

/// The managed-block line excluding `path`: a rule starts with `/` and names
/// either the directory `rules` chose (ending in `/`) or `path` itself; the
/// comment Git needs instead for an LF path starts with `#`. Distinct paths
/// render distinct lines unless one directory rule covers them. Returns the
/// directory a rule was written for.
fn render_path_line<'path>(
    out: &mut String,
    rules: &compact::PathRules,
    path: &'path str,
) -> Option<&'path str> {
    // A line cannot name an LF directory, and every rule below it has LF too.
    let directory = rules
        .directory_of(path)
        .filter(|directory| !directory.contains('\n'));
    match directory {
        Some(directory) => {
            append_exact_exclude_pattern(out, directory);
            out.push('/');
        }
        None if path.contains('\n') => {
            out.push_str("# No exact Git exclusion for LF path: ");
            append_quoted_path(out, path);
        }
        None => append_exact_exclude_pattern(out, path),
    }
    directory
}

/// Quote `path` on one line: `\` and `"` are backslash-escaped and control
/// characters use lowercase `\xhh`, so the encoding is injective and stable.
fn append_quoted_path(out: &mut String, path: &str) {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    out.push('"');
    for c in path.chars() {
        match c {
            '\\' | '"' => {
                out.push('\\');
                out.push(c);
            }
            c if c.is_ascii_control() => {
                let byte = c as u8;
                out.push_str("\\x");
                out.push(char::from(HEX[usize::from(byte >> 4)]));
                out.push(char::from(HEX[usize::from(byte & 0xf)]));
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

/// A block a mutation may edit instead of re-rendering: the identity of the
/// block recorded for the desired state the mutation started from, and how
/// that state has changed since. The current desired set is
/// `(baseline set - removed) | inserted`, with the two disjoint.
///
/// Only a block of per-path rules ([`compact::PathRules::per_path`]) has an
/// edit: a directory rule stays until the last path below it goes, which no
/// delta records, so that block is always rendered.
#[derive(Debug)]
pub(crate) struct ExcludeEdit {
    baseline: [u8; 32],
    inserted: std::collections::BTreeSet<gat_core::lexical_path::GatPath>,
    removed: std::collections::BTreeSet<gat_core::lexical_path::GatPath>,
}

impl ExcludeEdit {
    /// Start from the block recorded for `state`'s current desired paths, if
    /// any. A record that cannot be read only means there is nothing to edit.
    pub fn begin(state: &gat_io::ExcludeState<'_>, cfg: &gat_core::config::Config) -> Option<Self> {
        Self::recorded(cfg, state.desired_fingerprint(), || {
            let record = state.exclude_record()?;
            Ok((record.fingerprint(), record.block_identity()))
        })
    }

    /// The baseline a record of `(fingerprint, block identity)` provides for
    /// `desired`; any read failure means none.
    fn recorded<E>(
        cfg: &gat_core::config::Config,
        desired: std::result::Result<[u8; 32], E>,
        record: impl FnOnce() -> std::result::Result<(Option<[u8; 32]>, Option<[u8; 32]>), E>,
    ) -> Option<Self> {
        let rules = compact::PathRules::per_path(cfg)?;
        let expected = fingerprint(&desired.ok()?, &rules, cfg.git.effective_ignore_patterns());
        let (recorded, identity) = record().ok()?;
        identity
            .filter(|_| recorded == Some(expected))
            .map(Self::from_baseline)
    }

    /// An edit of the block identified by `baseline`, with nothing changed yet.
    const fn from_baseline(baseline: [u8; 32]) -> Self {
        Self {
            baseline,
            inserted: std::collections::BTreeSet::new(),
            removed: std::collections::BTreeSet::new(),
        }
    }

    pub fn insert(&mut self, paths: impl IntoIterator<Item = gat_core::lexical_path::GatPath>) {
        for path in paths {
            self.removed.remove(&path);
            self.inserted.insert(path);
        }
    }

    pub fn remove(&mut self, paths: impl IntoIterator<Item = gat_core::lexical_path::GatPath>) {
        for path in paths {
            self.inserted.remove(&path);
            self.removed.insert(path);
        }
    }
}

/// Edit a canonical block rendered for desired set `D` into the block for
/// `(D - removed) | inserted`, and report whether any line changed.
/// `inserted` holds the lines of uncovered paths; both slices are sorted and
/// unique. `None` when `body` is not terminated or does not start with
/// `header`. The caller proves `body` canonical (it hashes to a recorded
/// render), so merging keeps the output canonical without re-checking it.
fn apply_delta(
    body: &str,
    header: ExcludeBody,
    inserted: &[String],
    removed: &[String],
) -> Option<(RenderedBlock, bool)> {
    let mut rules = body.strip_prefix(header.body.as_str())?;
    let mut out = header;
    let mut changed = false;
    out.body
        .reserve(body.len() + inserted.iter().map(|l| l.len() + 1).sum::<usize>());
    let mut inserted = inserted.iter().map(String::as_str).peekable();
    while !rules.is_empty() {
        let (line, rest) = rules.split_once('\n')?;
        rules = rest;
        while let Some(new) = inserted.next_if(|new| *new < line) {
            out.push_line(new);
            changed = true;
        }
        if inserted.next_if_eq(&line).is_none()
            && removed.binary_search_by(|r| r.as_str().cmp(line)).is_ok()
        {
            changed = true;
            continue;
        }
        out.push_line(line);
    }
    for new in inserted {
        out.push_line(new);
        changed = true;
    }
    let block = RenderedBlock {
        count: out.patterns + out.rules,
        body: out.body,
    };
    Some((block, changed))
}

/// Encode a root-anchored literal Git-ignore rule. The caller handles LF
/// paths separately because the line-based format cannot express them.
/// Glob metacharacters and trailing spaces are escaped; CR uses a character
/// class so Git cannot strip it as part of a line ending.
fn append_exact_exclude_pattern(escaped: &mut String, path: &str) {
    let head = path.trim_end_matches(' ');
    let trailing_spaces = path.len() - head.len();
    escaped.push('/');
    for c in head.chars() {
        if c == '\r' {
            escaped.push_str("[\r]");
            continue;
        }
        if matches!(c, '\\' | '*' | '?' | '[' | ']') {
            escaped.push('\\');
        }
        escaped.push(c);
    }
    for _ in 0..trailing_spaces {
        escaped.push_str("\\ ");
    }
}

/// Write `body` into the gat-managed `.git/info/exclude` block unless
/// `dry_run` or nothing changed. Also returns the block's own content
/// identity and the opaque I/O update receipt, which only
/// [`sync_from_store_fast_path`]'s rebuild tier records.
///
/// Delegates coherent source observation, bounded retries, and atomic
/// publication to [`gat_io::mutate_info_exclude`]. Only the managed block
/// is replaced; content outside its markers remains user-owned.
fn render_with_proof(
    repo: &Repo,
    RenderedBlock { body, count }: RenderedBlock,
    dry_run: bool,
) -> Result<(SyncStatus, [u8; 32], gat_io::InfoExcludeUpdate)> {
    let block_identity = *blake3::hash(body.as_bytes()).as_bytes();

    let update = gat_io::mutate_info_exclude(repo.layout(), dry_run, |existing| {
        let updated = gat_core::managed_block::upsert(existing, BEGIN, END, &body);
        if updated == existing {
            gat_io::InfoExcludeMutation::Unchanged
        } else {
            gat_io::InfoExcludeMutation::Replace(updated)
        }
    })?;
    Ok((
        SyncStatus {
            changed: update.changed(),
            count,
        },
        block_identity,
        update,
    ))
}

/// Tier 3 without reading desired state: when the file's managed block is
/// exactly the edit's baseline, apply the delta to it and publish the result.
/// `None` (nothing published) when the baseline is not what the file holds.
fn publish_edit(
    repo: &Repo,
    cfg: &gat_core::config::Config,
    edit: &ExcludeEdit,
) -> Result<Option<(SyncStatus, [u8; 32], gat_io::InfoExcludeUpdate)>> {
    let plan = compact::IgnoreCoveragePlan::new(cfg.git.effective_ignore_patterns());
    let lines = |paths: &mut dyn Iterator<Item = &gat_core::lexical_path::GatPath>| {
        let mut lines: Vec<String> = paths
            .map(|path| {
                let mut line = String::new();
                render_path_line(&mut line, &compact::PathRules::File, path.as_str());
                line
            })
            .collect();
        lines.sort_unstable();
        lines.dedup();
        lines
    };
    let inserted = lines(&mut edit.inserted.iter().filter(|path| !plan.covers(path)));
    let removed = lines(&mut edit.removed.iter());
    let mut edited = None;
    let update = gat_io::mutate_info_exclude(repo.layout(), false, |existing| {
        edited = gat_core::managed_block::extract_body(existing, BEGIN, END)
            .filter(|body| *blake3::hash(body.as_bytes()).as_bytes() == edit.baseline)
            .and_then(|body| apply_delta(body, ExcludeBody::new(cfg), &inserted, &removed));
        match &edited {
            // A different body is a different file; only an unchanged body
            // needs the comparison a full render makes.
            Some((block, true)) => gat_io::InfoExcludeMutation::Replace(
                gat_core::managed_block::upsert(existing, BEGIN, END, &block.body),
            ),
            Some((block, false)) => {
                let updated = gat_core::managed_block::upsert(existing, BEGIN, END, &block.body);
                if updated == existing {
                    gat_io::InfoExcludeMutation::Unchanged
                } else {
                    gat_io::InfoExcludeMutation::Replace(updated)
                }
            }
            None => gat_io::InfoExcludeMutation::Unchanged,
        }
    })?;
    Ok(edited.map(|(block, changed)| {
        let block_identity = if changed {
            *blake3::hash(block.body.as_bytes()).as_bytes()
        } else {
            edit.baseline
        };
        (
            SyncStatus {
                changed: update.changed(),
                count: block.count,
            },
            block_identity,
            update,
        )
    }))
}

/// Whether `.git/info/exclude` currently contains Gat's managed marker block
/// at all, regardless of whether the block's *contents* are current.
pub fn managed_block_present(repo: &Repo) -> Result<bool> {
    let Some(snapshot) = gat_io::read_info_exclude(repo.layout())? else {
        return Ok(false);
    };
    Ok(gat_core::managed_block::extract_body(snapshot.contents(), BEGIN, END).is_some())
}

/// Remove only Gat's managed block from `.git/info/exclude`, leaving every
/// other user-managed line untouched. If Gat never wrote a managed block
/// there, this is a no-op returning `false`. Deletes the file entirely when
/// nothing but Gat's block was present.
///
/// Uses [`gat_io::mutate_info_exclude`] to preserve a coherent observation of
/// user-owned content and revalidate it before replacement or removal.
pub fn remove_managed_block(repo: &Repo) -> Result<bool> {
    let update = gat_io::mutate_info_exclude(repo.layout(), false, |existing| {
        let Some(updated) = gat_core::managed_block::remove(existing, BEGIN, END) else {
            return gat_io::InfoExcludeMutation::Unchanged;
        };
        if updated.trim().is_empty() {
            gat_io::InfoExcludeMutation::Remove
        } else {
            gat_io::InfoExcludeMutation::Replace(updated)
        }
    })?;
    Ok(update.changed())
}

/// Combine `store`'s desired-lock-set fingerprint with `git.ignore_patterns`
/// and how `git.exclude_granularity` turns paths into rules, then decide
/// whether `.git/info/exclude`'s gat-managed block still needs
/// regenerating -- the one coordinator both `Validation::TrustState` and
/// `Validation::Validate` call, so a warm default validated sync gets the
/// same "prove nothing
/// changed, skip a full desired-path read" fast path `TrustState` already
/// had, instead of only `TrustState` ever skipping the regeneration read.
///
/// Three tiers, cheapest first:
/// 1. **Proof hit**: the recorded fingerprint still matches and a stat of
///    the current output file exactly matches the
///    recorded stat proof -- unchanged, the output file is never read.
/// 2. **Proof miss, inputs unchanged**: the recorded fingerprint still
///    matches but the stat proof didn't confirm (moved or never minted)
///    -- read the file exactly once through the shared coherent-
///    observation primitive, hash only the gat-managed block's own bytes
///    (via `gat_core::managed_block::extract_body`), and compare against
///    the recorded block identity. An observed pre/post mutation fails
///    closed rather than trusting bytes that couldn't be proven to
///    describe one coherent filesystem state.
/// 3. **Rebuild**: fingerprint mismatch, missing output file, or a
///    differing block identity -- regenerate only the managed block,
///    preserving every other line, then mint a fresh proof from one
///    post-write observation and record the new fingerprint/count/block
///    identity/proof.
///
/// Directory rules depend on the directories Git tracks paths in, so their
/// fingerprint reads the Git index once, ahead of every tier.
pub(crate) fn sync_from_store_fast_path(
    repo: &Repo,
    store: &mut StateStore,
    cfg: &gat_core::config::Config,
) -> Result<SyncStatus> {
    Ok(sync_proven(repo, &mut store.exclude_state(), cfg, None)?.0)
}

/// The three-tier coordinator described on [`sync_from_store_fast_path`],
/// shared by sync and every repository mutation. A mutation's `edit`
/// replaces the tier-3 render when it applies. Also returns the edit later
/// publications may extend: one of the block now recorded, when it has one.
pub(crate) fn sync_proven(
    repo: &Repo,
    state: &mut gat_io::ExcludeState<'_>,
    cfg: &gat_core::config::Config,
    edit: Option<&ExcludeEdit>,
) -> Result<(SyncStatus, Option<ExcludeEdit>)> {
    let rules = path_rules(repo, cfg)?;
    let next_edit = |block_identity: Option<[u8; 32]>| {
        block_identity
            .filter(|_| rules.is_per_path())
            .map(ExcludeEdit::from_baseline)
    };
    let expected_fingerprint = fingerprint(
        &state.desired_fingerprint()?,
        &rules,
        cfg.git.effective_ignore_patterns(),
    );
    let record = state.exclude_record()?;
    if record.fingerprint() == Some(expected_fingerprint) {
        let verification = record.verify_info_exclude(repo.layout())?;
        if verification.is_current() {
            state.refresh_exclude_verification(verification)?;
            let status = SyncStatus {
                changed: false,
                count: record.count(),
            };
            return Ok((status, next_edit(record.block_identity())));
        }
    }

    let published = match edit {
        Some(edit) => publish_edit(repo, cfg, edit)?,
        None => None,
    };
    let (status, block_identity, update) = if let Some(published) = published {
        #[cfg(test)]
        EDITS_PUBLISHED.with(|count| count.set(count.get() + 1));
        published
    } else {
        // Tier 3: rebuild. Regenerates only the gat-managed block, preserving
        // any bytes outside gat's markers. The rebuilt block's identity and
        // (when a write happened) its write proof come straight back from
        // `render_with_proof`, without re-reading the file.
        let body = body_from_paths(cfg, &rules, |excluded, visit| {
            state.visit_desired_paths::<ExcludesError>(excluded, visit)
        })?;
        render_with_proof(repo, body.finish(), false)?
    };
    state.record_exclude_output(expected_fingerprint, status.count, block_identity, update)?;
    Ok((status, next_edit(Some(block_identity))))
}

#[cfg(test)]
thread_local! {
    /// Blocks published by editing a recorded block instead of rendering.
    static EDITS_PUBLISHED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Test-only seam for deterministically exercising the pre-read/post-read
/// stat race window inside [`sync_from_store_fast_path`]'s tier-2 read,
/// mirroring `engine::workspace::sync::desired_index`'s `race_test_hooks`.
/// Production code never calls into this module.
///
/// The hooks are thread-local, so they fire only for the exclude work the
/// installing test performs on its own thread; every exclude read and
/// publication below runs synchronously on the caller's thread.
#[cfg(test)]
mod race_test_hooks {
    use std::path::Path;

    pub(super) fn set(hook: impl FnMut(&Path) + 'static) {
        gat_io::git_info_exclude_test_support::set(hook);
    }

    pub(super) fn clear() {
        gat_io::git_info_exclude_test_support::clear();
    }

    /// A second, independent hook point fired immediately before
    /// `render_with_proof`/`remove_managed_block` revalidate that their
    /// already-acquired `ExcludeSource` is still current -- i.e. after the
    /// coherent read has already completed, simulating a concurrent editor
    /// landing a change in the read-to-revalidate window rather than mid-read
    /// (which `BEFORE_READ` above simulates instead). Tests use this to
    /// exercise the bounded-retry/retry-exhaustion behavior specifically,
    /// as distinct from `acquire_exclude_source`'s own mid-read coherence
    /// failure.
    pub(super) fn set_before_revalidate(hook: impl FnMut(&Path) + 'static) {
        gat_io::git_info_exclude_test_support::set_before_revalidate(hook);
    }

    pub(super) fn clear_before_revalidate() {
        gat_io::git_info_exclude_test_support::clear_before_revalidate();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_harness::git_repo;
    use crate::workspace::sync::desired_index;
    use gat_core::config::ExcludeGranularity;
    use gat_core::selection::DesiredScope;
    use gat_io::StateStore;

    fn insert(lock: &mut Lock, path: &str, oid_digit: char) {
        lock.upsert(
            gat_core::lexical_path::GatPath::parse_canonical(path).unwrap(),
            gat_core::oid::Oid::from_hex(&oid_digit.to_string().repeat(64)).unwrap(),
        );
    }

    fn store_with_lock(repo: &Repo, lock: &Lock) -> StateStore {
        repo.publish_lock_fixture(lock).unwrap();
        let mut store = StateStore::open(repo.layout()).unwrap();
        desired_index::refresh(repo, &mut store).unwrap();
        store
    }

    fn set_ignore_patterns(repo: &Repo, patterns: &[&str]) {
        let mut cfg = repo.load_config().unwrap();
        cfg.git.ignore_patterns = Some(
            patterns
                .iter()
                .map(|s| gat_core::git_ignore::GitIgnorePattern::parse(*s).unwrap())
                .collect(),
        );
        repo.save_config(&cfg).unwrap();
    }

    /// Writes a hand-edited `gat.yaml` containing a raw, not-yet-validated
    /// `git.ignore_patterns` entry directly, bypassing
    /// [`gat_core::git_ignore::GitIgnorePattern::parse`] entirely --
    /// simulating a project config someone edited by hand rather than
    /// through `gat config`, the only way a negated pattern can still
    /// reach a `Config` at all now that construction validates it.
    fn write_raw_ignore_pattern(root: &Path, pattern: &str) {
        std::fs::write(
            root.join("gat.yaml"),
            format!("git:\n  ignore_patterns:\n  - \"{pattern}\"\n"),
        )
        .unwrap();
    }

    /// Whether git's own ignore engine (via gix) would consider `path`
    /// ignored by `exclude_text` -- proving the *semantics* of a rendered
    /// `.git/info/exclude` block, not merely that some substring of it
    /// happens to appear in the file.
    fn is_ignored(exclude_text: &str, path: &str) -> bool {
        let lines: Vec<&str> = exclude_text
            .lines()
            .filter(|l| !l.trim().is_empty() && !l.trim_start().starts_with('#'))
            .collect();
        gat_io::GitIgnoreMatcher::new(lines).is_ignored(path)
    }

    #[test]
    fn inline_and_malformed_markers_are_not_managed_exclude_blocks() {
        let tmp = git_repo();
        let repo = crate::test_harness::repository(tmp.path());
        let path = tmp.path().join(".git/info/exclude");
        for user in [
            format!("# example {BEGIN}\n*.user\n# example {END}\n"),
            format!("{END}\n*.user\n{BEGIN}\n"),
        ] {
            std::fs::write(&path, &user).unwrap();
            assert!(!managed_block_present(&repo).unwrap());
            assert!(!remove_managed_block(&repo).unwrap());
            assert_eq!(std::fs::read_to_string(&path).unwrap(), user);
            sync_from_lock(&repo, &Lock::default(), false).unwrap();
            assert!(managed_block_present(&repo).unwrap());
            assert!(remove_managed_block(&repo).unwrap());
            assert_eq!(std::fs::read_to_string(&path).unwrap(), user);
        }
    }

    #[test]
    fn changing_nul_separated_patterns_invalidates_the_exclude_proof() {
        let tmp = git_repo();
        let repo = crate::test_harness::repository(tmp.path());
        let mut store = store_with_lock(&repo, &Lock::default());
        set_ignore_patterns(&repo, &["first\0second"]);
        let first = repo.load_config().unwrap();
        assert!(
            sync_from_store_fast_path(&repo, &mut store, &first)
                .unwrap()
                .changed
        );
        set_ignore_patterns(&repo, &["first", "second"]);
        let second = repo.load_config().unwrap();
        let desired = store.desired_fingerprint().unwrap();
        assert_ne!(
            fingerprint(
                &desired,
                &compact::PathRules::File,
                first.git.effective_ignore_patterns()
            ),
            fingerprint(
                &desired,
                &compact::PathRules::File,
                second.git.effective_ignore_patterns()
            ),
        );
        let status = sync_from_store_fast_path(&repo, &mut store, &second).unwrap();
        assert!(status.changed);
        assert_eq!(status.count, 2);
        let contents = std::fs::read_to_string(tmp.path().join(".git/info/exclude")).unwrap();
        assert_eq!(
            gat_core::managed_block::extract_body(&contents, BEGIN, END),
            Some("first\nsecond\n"),
        );
        assert!(
            !sync_from_store_fast_path(&repo, &mut store, &second)
                .unwrap()
                .changed
        );
    }

    #[test]
    fn pruned_store_and_lock_render_like_the_original_matcher() {
        let tmp = git_repo();
        let repo = crate::test_harness::repository(tmp.path());
        set_granularity(&repo, ExcludeGranularity::File);
        let mut lock = Lock::default();
        for path in [
            "data/a",
            "data/sub/b",
            "data0/x",
            "é/x",
            "a b/x",
            "keep.bin",
            "keep.txt",
            "emptydir",
            "odd\npath",
            "tail\r",
            "space  ",
            "meta[?]*",
        ] {
            insert(&mut lock, path, 'a');
        }
        let store = store_with_lock(&repo, &lock);
        let exclude_path = tmp.path().join(".git/info/exclude");
        for rules in [
            vec![],
            vec!["/data/"],
            vec!["/data/sub/", "/data/", "/data/"],
            vec!["*.bin"],
            vec!["/é/", "/data/", "*.bin", "/emptydir/"],
            vec!["data/", "/a b/", "/*.txt"],
        ] {
            set_ignore_patterns(&repo, &rules);
            let cfg = repo.load_config().unwrap();
            let matcher = compact::build_pattern_search(cfg.git.effective_ignore_patterns());
            let mut exact: Vec<_> = lock
                .entries
                .iter()
                .filter(|e| {
                    !matcher
                        .as_ref()
                        .is_some_and(|m| m.is_ignored(e.path.as_str()))
                })
                .map(|e| e.path.as_str())
                .collect();
            exact.sort_unstable();
            exact.dedup();
            let mut body = ExcludeBody::new(&cfg);
            for path in exact {
                body.push_path(&compact::PathRules::File, path);
            }
            let expected_count = render_with_proof(&repo, body.finish(), false)
                .unwrap()
                .0
                .count;
            let expected = std::fs::read_to_string(&exclude_path).unwrap();
            sync_from_lock_with_config(&repo, &lock, false, &cfg).unwrap();
            assert_eq!(std::fs::read_to_string(&exclude_path).unwrap(), expected);
            let status = sync_from_store_with_config(&repo, &store, false, &cfg).unwrap();
            assert_eq!(status.count, expected_count);
            assert_eq!(std::fs::read_to_string(&exclude_path).unwrap(), expected);
        }
    }

    #[test]
    fn control_paths_cannot_inject_rules_or_lose_trailing_carriage_return() {
        let tmp = git_repo();
        let repo = crate::test_harness::repository(tmp.path());
        let mut lock = Lock::default();
        insert(&mut lock, "a\nb", 'a');
        insert(&mut lock, "tail\r", 'b');
        repo.publish_lock_fixture(&lock).unwrap();
        sync(&repo, false).unwrap();
        let text = std::fs::read_to_string(tmp.path().join(".git/info/exclude")).unwrap();
        assert!(text.contains("# No exact Git exclusion for LF path:"));
        for (path, ignored) in [
            ("a\nb", false),
            ("a", false),
            ("b", false),
            ("tail\r", true),
            ("tail", false),
        ] {
            let output = test_support_git::GitCommand::new(
                tmp.path(),
                &["check-ignore", "--no-index", "--", path],
            )
            .output();
            assert_eq!(output.status.code(), Some(i32::from(!ignored)), "{path:?}");
        }
    }

    #[test]
    fn exact_exclude_pattern_escapes_glob_metacharacters_and_anchors_root() {
        fn exact_exclude_pattern(path: &str) -> String {
            let mut output = String::new();
            append_exact_exclude_pattern(&mut output, path);
            output
        }
        assert_eq!(exact_exclude_pattern("data/model.bin"), "/data/model.bin");
        assert_eq!(
            exact_exclude_pattern("data/[foo]/model?.bin"),
            "/data/\\[foo\\]/model\\?.bin"
        );
        assert_eq!(exact_exclude_pattern("a*b.bin"), "/a\\*b.bin");
        assert_eq!(exact_exclude_pattern("a\\b.bin"), "/a\\\\b.bin");
        assert_eq!(exact_exclude_pattern("trailing.bin "), "/trailing.bin\\ ");
    }

    /// A root-tracked file must not cause git to also ignore a same-named
    /// file nested elsewhere in the tree: exact rules are root-anchored.
    #[test]
    fn root_managed_file_does_not_hide_unrelated_nested_file() {
        let tmp = git_repo();
        let repo = crate::test_harness::repository(tmp.path());
        let mut lock = Lock::default();
        insert(&mut lock, "model.bin", 'a');
        repo.publish_lock_fixture(&lock).unwrap();

        sync(&repo, false).unwrap();

        let text = std::fs::read_to_string(tmp.path().join(".git/info/exclude")).unwrap();
        assert!(
            is_ignored(&text, "model.bin"),
            "tracked root file must be ignored"
        );
        assert!(
            !is_ignored(&text, "nested/model.bin"),
            "unrelated nested file with the same name must not be ignored"
        );
    }

    /// Literal glob metacharacters in a tracked path (a directory name in
    /// this case) must be treated as literal characters, not glob syntax,
    /// by git's own ignore engine.
    #[test]
    fn literal_metacharacter_directory_is_ignored_via_git_semantics() {
        let tmp = git_repo();
        let repo = crate::test_harness::repository(tmp.path());
        set_granularity(&repo, ExcludeGranularity::File);
        let mut lock = Lock::default();
        insert(&mut lock, "data/[foo]/model.bin", 'a');
        repo.publish_lock_fixture(&lock).unwrap();

        sync(&repo, false).unwrap();

        let text = std::fs::read_to_string(tmp.path().join(".git/info/exclude")).unwrap();
        assert!(is_ignored(&text, "data/[foo]/model.bin"));
        // A sibling directory whose name happens to satisfy the character
        // class `[foo]` would match were the rule not escaped.
        assert!(!is_ignored(&text, "data/f/model.bin"));
    }

    /// Same idea, but the metacharacters are in the final filename
    /// component rather than a directory name.
    #[test]
    fn literal_metacharacter_filename_is_ignored_without_wildcarding_to_siblings() {
        let tmp = git_repo();
        let repo = crate::test_harness::repository(tmp.path());
        set_granularity(&repo, ExcludeGranularity::File);
        let mut lock = Lock::default();
        insert(&mut lock, "data/model?.bin", 'a');
        insert(&mut lock, "data/file[1].bin", 'b');
        repo.publish_lock_fixture(&lock).unwrap();

        sync(&repo, false).unwrap();

        let text = std::fs::read_to_string(tmp.path().join(".git/info/exclude")).unwrap();
        assert!(is_ignored(&text, "data/model?.bin"));
        assert!(is_ignored(&text, "data/file[1].bin"));
        // `?` is a single-char wildcard and `[1]` a character class in
        // plain Git-ignore syntax -- neither must wildcard to a sibling.
        assert!(!is_ignored(&text, "data/modelx.bin"));
        assert!(!is_ignored(&text, "data/file1.bin"));
    }

    fn set_granularity(repo: &Repo, granularity: ExcludeGranularity) {
        let mut cfg = repo.load_config().unwrap();
        cfg.git.exclude_granularity = Some(granularity);
        repo.save_config(&cfg).unwrap();
    }

    /// Makes Git track an empty file at `path`, ignored or not.
    fn git_track(root: &Path, path: &str) {
        let file = root.join(path);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, "").unwrap();
        test_support_git::run_git(root, &["add", "--force", "--", path]);
    }

    /// The lines of the managed block currently in `.git/info/exclude`.
    fn managed_block(root: &Path) -> String {
        let text = std::fs::read_to_string(root.join(".git/info/exclude")).unwrap();
        gat_core::managed_block::extract_body(&text, BEGIN, END)
            .unwrap()
            .to_owned()
    }

    fn lock_of(paths: &[&str]) -> Lock {
        let mut lock = Lock::default();
        for path in paths {
            insert(&mut lock, path, 'a');
        }
        lock
    }

    const MIXED_TREE: [&str; 6] = [
        "data/raw/a.bin",
        "data/raw/deep/b.bin",
        "models/c.bin",
        "src/weights.bin",
        "src/assets/d.bin",
        "top.bin",
    ];

    /// By default one rule covers each highest directory Git tracks nothing
    /// in, and only a path sharing every directory above it with Git-tracked
    /// files keeps an exact rule.
    #[test]
    fn default_writes_one_rule_per_directory_git_tracks_nothing_in() {
        let tmp = git_repo();
        let repo = crate::test_harness::repository(tmp.path());
        git_track(tmp.path(), "src/main.rs");
        git_track(tmp.path(), "data/README.md");
        repo.publish_lock_fixture(&lock_of(&MIXED_TREE)).unwrap();

        let status = sync(&repo, false).unwrap();

        assert_eq!(
            managed_block(tmp.path()),
            "/data/raw/\n/models/\n/src/assets/\n/src/weights.bin\n/top.bin\n"
        );
        assert_eq!(status.count, 5);
        let block = managed_block(tmp.path());
        for path in MIXED_TREE {
            assert!(is_ignored(&block, path), "{path}");
        }
        for visible in ["src/new.rs", "data/NOTES.md", "new.txt", "models.bin"] {
            assert!(!is_ignored(&block, visible), "{visible}");
        }
    }

    #[test]
    fn file_granularity_writes_an_exact_rule_per_path() {
        let tmp = git_repo();
        let repo = crate::test_harness::repository(tmp.path());
        set_granularity(&repo, ExcludeGranularity::File);
        repo.publish_lock_fixture(&lock_of(&MIXED_TREE)).unwrap();

        let status = sync(&repo, false).unwrap();

        let block = managed_block(tmp.path());
        let mut exact = MIXED_TREE.map(|path| format!("/{path}"));
        exact.sort_unstable();
        assert_eq!(block.lines().collect::<Vec<_>>(), exact);
        assert_eq!(status.count, MIXED_TREE.len());
        assert!(!is_ignored(&block, "models/unrelated.txt"));
    }

    /// Once Git tracks a file below a directory rule, the proof of that rule
    /// is stale: the next sync narrows it without any change to `gat.lock`.
    #[test]
    fn tracking_a_file_below_a_directory_rule_narrows_it_on_the_next_sync() {
        let tmp = git_repo();
        let repo = crate::test_harness::repository(tmp.path());
        let cfg = repo.load_config().unwrap();
        let mut store = store_with_lock(&repo, &lock_of(&MIXED_TREE));
        sync_from_store_fast_path(&repo, &mut store, &cfg).unwrap();
        assert_eq!(
            managed_block(tmp.path()),
            "/data/\n/models/\n/src/\n/top.bin\n"
        );
        assert!(
            !sync_from_store_fast_path(&repo, &mut store, &cfg)
                .unwrap()
                .changed
        );

        git_track(tmp.path(), "data/raw/README.md");
        let status = sync_from_store_fast_path(&repo, &mut store, &cfg).unwrap();
        assert!(status.changed);
        assert_eq!(
            managed_block(tmp.path()),
            "/data/raw/a.bin\n/data/raw/deep/\n/models/\n/src/\n/top.bin\n"
        );

        // A tracked file in an already tracked directory changes nothing, and
        // the block is proven current without being read.
        git_track(tmp.path(), "data/raw/CHANGELOG.md");
        let reads = gat_io::git_info_exclude_test_support::content_read_count();
        assert!(
            !sync_from_store_fast_path(&repo, &mut store, &cfg)
                .unwrap()
                .changed
        );
        assert_eq!(
            gat_io::git_info_exclude_test_support::content_read_count(),
            reads
        );
    }

    /// Changing the granularity alone regenerates the block both ways.
    #[test]
    fn sync_regenerates_excludes_after_the_granularity_changes_alone() {
        let tmp = git_repo();
        let repo = crate::test_harness::repository(tmp.path());
        let mut store = store_with_lock(&repo, &lock_of(&["data/a.bin", "data/b.bin"]));
        let directory = repo.load_config().unwrap();
        sync_from_store_fast_path(&repo, &mut store, &directory).unwrap();
        assert_eq!(managed_block(tmp.path()), "/data/\n");

        set_granularity(&repo, ExcludeGranularity::File);
        let file = repo.load_config().unwrap();
        assert!(
            sync_from_store_fast_path(&repo, &mut store, &file)
                .unwrap()
                .changed
        );
        assert_eq!(managed_block(tmp.path()), "/data/a.bin\n/data/b.bin\n");

        assert!(
            sync_from_store_fast_path(&repo, &mut store, &directory)
                .unwrap()
                .changed
        );
        assert_eq!(managed_block(tmp.path()), "/data/\n");
    }

    /// A directory rule also covers an LF path, which has no exact rule. An
    /// LF directory has no rule of its own, so its paths fall back to one
    /// each.
    #[test]
    fn directory_rules_cover_lf_paths_but_never_name_an_lf_directory() {
        let tmp = git_repo();
        let repo = crate::test_harness::repository(tmp.path());
        let lock = lock_of(&["data/odd\nname", "odd\ndir/a.bin", "glob*dir /b.bin"]);
        repo.publish_lock_fixture(&lock).unwrap();

        let status = sync(&repo, false).unwrap();

        assert_eq!(
            managed_block(tmp.path()),
            "# No exact Git exclusion for LF path: \"odd\\x0adir/a.bin\"\n\
             /data/\n\
             /glob\\*dir\\ /\n"
        );
        assert_eq!(status.count, 2);
        let block = managed_block(tmp.path());
        assert!(is_ignored(&block, "data/odd\nname"));
        assert!(is_ignored(&block, "glob*dir /b.bin"));
        assert!(!is_ignored(&block, "globXdir /b.bin"));
    }

    /// The streamed store render and the lock render agree on directory
    /// rules, whatever order the lock's entries are in.
    #[test]
    fn sync_from_store_matches_sync_from_lock_with_directory_rules() {
        let tmp = git_repo();
        let repo = crate::test_harness::repository(tmp.path());
        git_track(tmp.path(), "src/main.rs");
        let mut lock = lock_of(&MIXED_TREE);
        lock.entries.reverse();
        let store = store_with_lock(&repo, &lock);

        sync_from_lock(&repo, &lock, false).unwrap();
        let from_lock = managed_block(tmp.path());
        assert!(!sync_from_store(&repo, &store, true).unwrap().changed);
        assert_eq!(
            from_lock,
            "/data/\n/models/\n/src/assets/\n/src/weights.bin\n/top.bin\n"
        );
    }

    #[test]
    fn default_writes_only_exact_tracked_paths_into_info_exclude() {
        let tmp = git_repo();
        let repo = crate::test_harness::repository(tmp.path());
        let mut lock = Lock::default();
        insert(&mut lock, "big.bin", 'a');
        repo.publish_lock_fixture(&lock).unwrap();

        sync(&repo, false).unwrap();

        let text = std::fs::read_to_string(tmp.path().join(".git/info/exclude")).unwrap();
        assert!(text.contains("big.bin"));
        assert!(!text.contains(".gat/"));
    }

    #[test]
    fn configured_marker_comments_cannot_split_the_managed_block() {
        let tmp = git_repo();
        let repo = crate::test_harness::repository(tmp.path());
        let path = tmp.path().join(".git/info/exclude");
        set_ignore_patterns(&repo, &[BEGIN, "*.model", END, "*.weights"]);
        for eol in ["\n", "\r\n"] {
            let user = format!("# user rules{eol}*.private{eol}");
            std::fs::write(&path, &user).unwrap();
            sync_from_lock(&repo, &Lock::default(), false).unwrap();
            let installed = std::fs::read_to_string(&path).unwrap();
            assert_eq!(installed.lines().filter(|line| *line == BEGIN).count(), 1);
            assert_eq!(installed.lines().filter(|line| *line == END).count(), 1);
            assert!(is_ignored(&installed, "a.model"));
            assert!(is_ignored(&installed, "a.weights"));
            assert!(
                !sync_from_lock(&repo, &Lock::default(), false)
                    .unwrap()
                    .changed
            );
            assert_eq!(std::fs::read_to_string(&path).unwrap(), installed);
            assert!(remove_managed_block(&repo).unwrap());
            assert_eq!(std::fs::read_to_string(&path).unwrap(), user);
        }
    }

    #[test]
    fn sync_is_idempotent() {
        let tmp = git_repo();
        let repo = crate::test_harness::repository(tmp.path());
        let mut lock = Lock::default();
        insert(&mut lock, "big.bin", 'a');
        repo.publish_lock_fixture(&lock).unwrap();

        sync(&repo, false).unwrap();
        let first = std::fs::read_to_string(tmp.path().join(".git/info/exclude")).unwrap();
        sync(&repo, false).unwrap();
        let second = std::fs::read_to_string(tmp.path().join(".git/info/exclude")).unwrap();
        assert_eq!(first, second);
    }

    #[test]
    fn sync_drops_removed_paths_after_lock_update() {
        let tmp = git_repo();
        let repo = crate::test_harness::repository(tmp.path());
        let mut lock = Lock::default();
        insert(&mut lock, "big.bin", 'a');
        repo.publish_lock_fixture(&lock).unwrap();
        sync(&repo, false).unwrap();

        repo.publish_lock_fixture(&Lock::default()).unwrap();
        sync(&repo, false).unwrap();

        let text = std::fs::read_to_string(tmp.path().join(".git/info/exclude")).unwrap();
        assert!(!text.contains("big.bin"));
        assert!(!text.contains(".gat/"));
    }

    #[test]
    fn dry_run_reports_change_without_writing() {
        let tmp = git_repo();
        let repo = crate::test_harness::repository(tmp.path());
        let mut lock = Lock::default();
        insert(&mut lock, "big.bin", 'a');
        repo.publish_lock_fixture(&lock).unwrap();

        let status = sync(&repo, true).unwrap();
        assert!(status.changed);
        let text = std::fs::read_to_string(tmp.path().join(".git/info/exclude")).unwrap();
        assert!(!text.contains("big.bin"));

        let status = sync(&repo, false).unwrap();
        assert!(status.changed);
        let status = sync(&repo, true).unwrap();
        assert!(!status.changed);
    }

    #[test]
    fn loaded_lock_excludes_are_sorted_unique_and_idempotent() {
        let tmp = git_repo();
        let repo = crate::test_harness::repository(tmp.path());
        let mut lock = Lock::default();
        insert(&mut lock, "a.bin", 'a');
        insert(&mut lock, "b.bin", 'b');
        lock.entries.reverse();
        lock.entries.push(lock.entries[0].clone());
        let status = sync_from_lock(&repo, &lock, false).unwrap();
        assert_eq!(status.count, 2);
        let text = std::fs::read_to_string(tmp.path().join(".git/info/exclude")).unwrap();
        assert_eq!(
            gat_core::managed_block::extract_body(&text, BEGIN, END),
            Some("/a.bin\n/b.bin\n")
        );
        assert!(!sync_from_lock(&repo, &lock, false).unwrap().changed);
    }

    #[test]
    fn default_empty_patterns_takes_fast_path_and_still_writes_all_exact_paths() {
        let tmp = git_repo();
        let repo = crate::test_harness::repository(tmp.path());
        assert!(
            repo.load_config()
                .unwrap()
                .git
                .effective_ignore_patterns()
                .is_empty()
        );
        let mut lock = Lock::default();
        insert(&mut lock, "b.bin", 'a');
        insert(&mut lock, "a.bin", 'b');
        insert(&mut lock, "a.bin", 'b'); // duplicate insert stays deduped
        repo.publish_lock_fixture(&lock).unwrap();

        let status = sync(&repo, false).unwrap();
        assert!(status.changed);

        let text = std::fs::read_to_string(tmp.path().join(".git/info/exclude")).unwrap();
        assert!(text.contains("a.bin"));
        assert!(text.contains("b.bin"));
        assert!(!text.contains(".gat/"));
        // exact rules are sorted, so a.bin must precede b.bin
        assert!(text.find("a.bin").unwrap() < text.find("b.bin").unwrap());
    }

    #[test]
    fn custom_exclude_pattern_is_written_and_suppresses_redundant_exact_rule() {
        let tmp = git_repo();
        let repo = crate::test_harness::repository(tmp.path());
        set_ignore_patterns(&repo, &["*.safetensors"]);
        let mut lock = Lock::default();
        insert(&mut lock, "model.safetensors", 'a');
        repo.publish_lock_fixture(&lock).unwrap();

        sync(&repo, false).unwrap();

        let text = std::fs::read_to_string(tmp.path().join(".git/info/exclude")).unwrap();
        assert!(text.contains("*.safetensors"));
        // Covered by the pattern already -- must not also get an exact rule.
        assert!(!text.contains("model.safetensors"));
    }

    #[test]
    fn directory_pattern_suppresses_exact_rules_for_every_file_underneath() {
        let tmp = git_repo();
        let repo = crate::test_harness::repository(tmp.path());
        set_ignore_patterns(&repo, &["/data/"]);
        let mut lock = Lock::default();
        for i in 0..50 {
            let name = format!("data/f{i:05}.bin");
            insert(&mut lock, &name, 'a');
        }
        repo.publish_lock_fixture(&lock).unwrap();

        sync(&repo, false).unwrap();

        let text = std::fs::read_to_string(tmp.path().join(".git/info/exclude")).unwrap();
        assert!(text.contains("/data/"));
        for i in 0..50 {
            assert!(!text.contains(&format!("f{i:05}.bin")));
        }
    }

    #[test]
    fn negated_custom_pattern_is_rejected() {
        let tmp = git_repo();
        let repo = crate::test_harness::repository(tmp.path());
        write_raw_ignore_pattern(tmp.path(), "!keep.txt");

        let err = sync(&repo, false).unwrap_err();
        assert!(format!("{err:?}").contains("negated"));
    }

    /// `sync_from_store` must write exactly what
    /// `sync_from_lock` would for the same desired set -- proving the
    /// streamed-paths path is a pure optimization, not a behavior change.
    #[test]
    fn sync_from_store_matches_sync_from_lock_byte_for_byte() {
        let tmp = git_repo();
        let repo = crate::test_harness::repository(tmp.path());
        let mut lock = Lock::default();
        insert(&mut lock, "b.bin", 'a');
        insert(&mut lock, "a.bin", 'b');
        insert(&mut lock, "nested/c.bin", 'c');
        let store = store_with_lock(&repo, &lock);

        let exclude_path = tmp.path().join(".git/info/exclude");
        let original = std::fs::read_to_string(&exclude_path).unwrap();
        sync_from_lock(&repo, &lock, false).unwrap();
        let from_lock = std::fs::read_to_string(&exclude_path).unwrap();

        std::fs::write(&exclude_path, &original).unwrap();
        sync_from_store(&repo, &store, false).unwrap();
        let from_store = std::fs::read_to_string(&exclude_path).unwrap();

        assert_eq!(from_lock, from_store);
    }

    /// Same byte-for-byte guarantee, but with tracked paths that contain
    /// Git-ignore metacharacters, so both paths exercise the escaping in
    /// `exact_exclude_pattern` identically.
    #[test]
    fn sync_from_store_matches_sync_from_lock_byte_for_byte_with_metacharacters() {
        let tmp = git_repo();
        let repo = crate::test_harness::repository(tmp.path());
        let mut lock = Lock::default();
        insert(&mut lock, "data/[foo]/model.bin", 'a');
        insert(&mut lock, "data/model?.bin", 'b');
        insert(&mut lock, "data/file[1].bin", 'c');
        insert(&mut lock, "model.bin", 'd');
        let store = store_with_lock(&repo, &lock);

        let exclude_path = tmp.path().join(".git/info/exclude");
        let original = std::fs::read_to_string(&exclude_path).unwrap();
        sync_from_lock(&repo, &lock, false).unwrap();
        let from_lock = std::fs::read_to_string(&exclude_path).unwrap();

        std::fs::write(&exclude_path, &original).unwrap();
        sync_from_store(&repo, &store, false).unwrap();
        let from_store = std::fs::read_to_string(&exclude_path).unwrap();

        assert_eq!(from_lock, from_store);
        assert!(is_ignored(&from_store, "data/[foo]/model.bin"));
        assert!(is_ignored(&from_store, "data/model?.bin"));
        assert!(is_ignored(&from_store, "data/file[1].bin"));
        assert!(is_ignored(&from_store, "model.bin"));
        assert!(!is_ignored(&from_store, "nested/model.bin"));
    }

    /// Same byte-for-byte guarantee with `git.ignore_patterns` configured, so
    /// both paths exercise the pattern-compaction logic.
    #[test]
    fn sync_from_store_matches_sync_from_lock_with_ignore_patterns() {
        let tmp = git_repo();
        let repo = crate::test_harness::repository(tmp.path());
        set_ignore_patterns(&repo, &["/data/"]);
        let mut lock = Lock::default();
        for i in 0..20 {
            insert(&mut lock, &format!("data/f{i:05}.bin"), 'a');
        }
        insert(&mut lock, "keep.bin", 'b');
        let store = store_with_lock(&repo, &lock);

        let exclude_path = tmp.path().join(".git/info/exclude");
        let original = std::fs::read_to_string(&exclude_path).unwrap();
        sync_from_lock(&repo, &lock, false).unwrap();
        let from_lock = std::fs::read_to_string(&exclude_path).unwrap();

        std::fs::write(&exclude_path, &original).unwrap();
        sync_from_store(&repo, &store, false).unwrap();
        let from_store = std::fs::read_to_string(&exclude_path).unwrap();

        assert_eq!(from_lock, from_store);
        assert!(from_store.contains("/data/"));
        assert!(from_store.contains("keep.bin"));
    }

    /// User-authored lines outside the managed block must survive
    /// `sync_from_store` exactly as they do for `sync_from_lock`.
    #[test]
    fn sync_from_store_preserves_user_lines_outside_managed_block() {
        let tmp = git_repo();
        let repo = crate::test_harness::repository(tmp.path());
        let exclude_path = tmp.path().join(".git/info/exclude");
        std::fs::write(&exclude_path, "# my own rule\n*.log\n").unwrap();
        let mut lock = Lock::default();
        insert(&mut lock, "big.bin", 'a');
        let store = store_with_lock(&repo, &lock);

        sync_from_store(&repo, &store, false).unwrap();

        let text = std::fs::read_to_string(&exclude_path).unwrap();
        assert!(text.contains("# my own rule"));
        assert!(text.contains("*.log"));
        assert!(text.contains("big.bin"));
        assert!(!text.contains(".gat/"));
    }

    /// `sync`'s managed block must preserve a pre-existing `CRLF`
    /// `.git/info/exclude`'s line-ending convention: user content around
    /// the block stays `CRLF`, and the newly-written managed rules must
    /// not introduce bare `LF` lines into it.
    #[test]
    fn sync_preserves_crlf_info_exclude_without_mixing_line_endings() {
        let tmp = git_repo();
        let repo = crate::test_harness::repository(tmp.path());
        let exclude_path = tmp.path().join(".git/info/exclude");
        std::fs::write(&exclude_path, "# my own rule\r\n*.log\r\n").unwrap();
        let mut lock = Lock::default();
        insert(&mut lock, "big.bin", 'a');
        sync_from_lock(&repo, &lock, false).unwrap();

        let text = std::fs::read_to_string(&exclude_path).unwrap();
        assert!(text.contains("# my own rule"));
        assert!(text.contains("big.bin"));
        assert_eq!(
            text.matches('\n').count(),
            text.matches("\r\n").count(),
            "every line must stay CRLF, got {text:?}"
        );
    }

    /// `remove_managed_block` (the "uninstall" path `gat system clean git`
    /// drives) must preserve a pre-existing `CRLF` `.git/info/exclude`'s
    /// convention for whatever user content survives around the removed
    /// block, and delete the file entirely (not leave a stray CRLF/empty
    /// remnant) when Gat's block was the only content.
    #[test]
    fn remove_managed_block_preserves_crlf_for_surviving_content() {
        let tmp = git_repo();
        let repo = crate::test_harness::repository(tmp.path());
        let exclude_path = tmp.path().join(".git/info/exclude");
        std::fs::create_dir_all(exclude_path.parent().unwrap()).unwrap();
        std::fs::write(
            &exclude_path,
            format!("# my own rule\r\n{BEGIN}\r\nbig.bin\r\n{END}\r\nkeep-me\r\n"),
        )
        .unwrap();

        assert!(remove_managed_block(&repo).unwrap());

        let text = std::fs::read_to_string(&exclude_path).unwrap();
        assert_eq!(text, "# my own rule\r\nkeep-me\r\n");
    }

    /// Same as above, but Gat's managed block is the file's only content:
    /// `remove_managed_block` must delete `.git/info/exclude` outright,
    /// regardless of the removed block's own line-ending style.
    #[test]
    fn remove_managed_block_deletes_a_crlf_file_that_was_only_the_managed_block() {
        let tmp = git_repo();
        let repo = crate::test_harness::repository(tmp.path());
        let exclude_path = tmp.path().join(".git/info/exclude");
        std::fs::create_dir_all(exclude_path.parent().unwrap()).unwrap();
        std::fs::write(&exclude_path, format!("{BEGIN}\r\nbig.bin\r\n{END}\r\n")).unwrap();

        assert!(remove_managed_block(&repo).unwrap());

        assert!(!exclude_path.exists());
    }

    /// Local storage protection is independent of the desired-path block.
    #[test]
    fn sync_from_store_has_no_rules_for_empty_desired_state() {
        let tmp = git_repo();
        let repo = crate::test_harness::repository(tmp.path());
        let store = store_with_lock(&repo, &Lock::default());

        sync_from_store(&repo, &store, false).unwrap();

        let text = std::fs::read_to_string(tmp.path().join(".git/info/exclude")).unwrap();
        assert!(!text.contains(".gat/"));
    }

    #[test]
    fn old_exclude_fingerprint_migrates_local_directory_rule_out_of_managed_block() {
        let tmp = git_repo();
        let repo = crate::test_harness::repository(tmp.path());
        let mut store = store_with_lock(&repo, &Lock::default());
        let cfg = repo.load_config().unwrap();
        let mut old_fingerprint = blake3::Hasher::new();
        old_fingerprint.update(b"gat-excludes-v2\0");
        old_fingerprint.update(&store.desired_fingerprint().unwrap());
        let update = gat_io::mutate_info_exclude(repo.layout(), false, |_| {
            gat_io::InfoExcludeMutation::Replace(format!("user-rule\n{BEGIN}\n.gat/\n{END}\n"))
        })
        .unwrap();
        store
            .record_exclude_output(
                *old_fingerprint.finalize().as_bytes(),
                1,
                *blake3::hash(b".gat/\n").as_bytes(),
                update,
            )
            .unwrap();

        let result = sync_from_store_fast_path(&repo, &mut store, &cfg).unwrap();
        assert!(result.changed);
        assert_eq!(result.count, 0);
        let text = std::fs::read_to_string(tmp.path().join(".git/info/exclude")).unwrap();
        assert!(text.starts_with("user-rule\n"));
        assert!(!text.contains(".gat/"));
        assert!(
            !sync_from_store_fast_path(&repo, &mut store, &cfg)
                .unwrap()
                .changed
        );
    }

    /// A freshly regenerated
    /// `.git/info/exclude` output's post-write proof describes exactly
    /// the bytes just written, so it is persisted immediately and unlocks
    /// tier 1 for the very next call -- no separate settling call is
    /// needed.
    #[test]
    fn fast_path_persists_a_reusable_proof_from_the_very_first_coherent_observation() {
        let tmp = git_repo();
        let repo = crate::test_harness::repository(tmp.path());
        let cfg = repo.load_config().unwrap();
        let mut lock = Lock::default();
        insert(&mut lock, "a.bin", 'a');
        let mut store = store_with_lock(&repo, &lock);

        // First call: the managed block has never been generated, so this
        // is a tier-3 rebuild. Its post-write proof describes exactly the
        // bytes just written, so it is persisted immediately -- no
        // waiting for the file to "settle" is required under the
        // coherent-observation model.
        let status = sync_from_store_fast_path(&repo, &mut store, &cfg).unwrap();
        assert!(status.changed);
        let record = store.exclude_record().unwrap();
        assert!(
            record.has_reusable_proof(),
            "a freshly rebuilt block's proof describes exactly the bytes just \
             written and must be persisted immediately"
        );
        assert!(record.block_identity().is_some());

        // Second call: the stored proof's stat still matches exactly, so
        // this takes the tier-1 fast path and never re-reads the file.
        let reads_before = gat_io::git_info_exclude_test_support::content_read_count();
        let status = sync_from_store_fast_path(&repo, &mut store, &cfg).unwrap();
        let reads_after = gat_io::git_info_exclude_test_support::content_read_count();
        assert!(!status.changed);
        assert_eq!(
            reads_after, reads_before,
            "a warm proof hit must not read exclude contents"
        );
    }

    fn render_set(
        cfg: &gat_core::config::Config,
        paths: &std::collections::BTreeSet<gat_core::lexical_path::GatPath>,
    ) -> RenderedBlock {
        let plan = compact::IgnoreCoveragePlan::new(cfg.git.effective_ignore_patterns());
        let mut body = ExcludeBody::new(cfg);
        for path in paths.iter().filter(|path| !plan.covers(path)) {
            body.push_path(&compact::PathRules::File, path.as_str());
        }
        body.finish()
    }

    /// Editing a canonical block by any sequence of insertions and removals
    /// yields byte-for-byte the block a full render of the result produces,
    /// including escaped, CR, trailing-space, and LF paths and active
    /// pattern compaction.
    #[test]
    fn block_edit_equals_full_render() {
        let seed = std::cell::Cell::new(0x9E37_79B9_7F4A_7C15_u64);
        let next = |bound: usize| {
            seed.set(seed.get().wrapping_add(0x9E37_79B9_7F4A_7C15));
            let mut z = seed.get();
            z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
            usize::try_from((z ^ (z >> 31)) % bound as u64).unwrap()
        };
        let alphabet = [
            "a", "b", "+", "*", "?", "[", "]", "\\", " ", "\r", "\n", "é", "-", "data", "keep",
        ];
        let pattern_sets: [&[&str]; 5] = [
            &[],
            &["/data/"],
            &["*.bin", "/data/"],
            &[BEGIN, "/a/", "data/", "[ab]*"],
            &["/a b/", "*\\*", "/é/"],
        ];
        let random_path = || loop {
            let components: Vec<String> = (0..=next(3))
                .map(|_| {
                    (0..=next(4))
                        .map(|_| alphabet[next(alphabet.len())])
                        .collect()
                })
                .collect();
            let joined = components.join("/");
            let joined = if next(4) == 0 {
                format!("{joined}.bin")
            } else {
                joined
            };
            if let Ok(path) = gat_core::lexical_path::GatPath::parse_canonical(&joined) {
                return path;
            }
        };
        for round in 0..400 {
            let mut cfg = gat_core::config::Config::default();
            let patterns = pattern_sets[round % pattern_sets.len()];
            cfg.git.ignore_patterns = Some(
                patterns
                    .iter()
                    .map(|p| gat_core::git_ignore::GitIgnorePattern::parse(*p).unwrap())
                    .collect(),
            );
            let mut current: std::collections::BTreeSet<_> =
                (0..next(40)).map(|_| random_path()).collect();
            let baseline = render_set(&cfg, &current);
            let mut delta = ExcludeEdit::from_baseline([0; 32]);
            for _ in 0..=next(6) {
                let known: Vec<_> = current.iter().cloned().collect();
                let pick = || {
                    if !known.is_empty() && next(2) == 0 {
                        known[next(known.len())].clone()
                    } else {
                        random_path()
                    }
                };
                let paths: Vec<_> = (0..=next(4)).map(|_| pick()).collect();
                if next(2) == 0 {
                    current.extend(paths.iter().cloned());
                    delta.insert(paths);
                } else {
                    for path in &paths {
                        current.remove(path);
                    }
                    delta.remove(paths);
                }
            }
            let plan = compact::IgnoreCoveragePlan::new(cfg.git.effective_ignore_patterns());
            let lines = |paths: Vec<&gat_core::lexical_path::GatPath>| {
                let mut lines: Vec<String> = paths
                    .into_iter()
                    .map(|path| {
                        let mut line = String::new();
                        render_path_line(&mut line, &compact::PathRules::File, path.as_str());
                        line
                    })
                    .collect();
                lines.sort_unstable();
                lines
            };
            let inserted = lines(delta.inserted.iter().filter(|p| !plan.covers(p)).collect());
            let removed = lines(delta.removed.iter().collect());
            let (edited, changed) =
                apply_delta(&baseline.body, ExcludeBody::new(&cfg), &inserted, &removed).unwrap();
            let expected = render_set(&cfg, &current);
            assert_eq!(edited.body, expected.body, "round {round}");
            assert_eq!(edited.count, expected.count, "round {round}");
            assert_eq!(changed, baseline.body != expected.body, "round {round}");
        }
    }

    /// A body that is not a canonical block under the configured header is
    /// never edited.
    #[test]
    fn block_edit_rejects_a_foreign_header_or_unterminated_body() {
        let mut cfg = gat_core::config::Config::default();
        cfg.git.ignore_patterns = Some(vec![
            gat_core::git_ignore::GitIgnorePattern::parse("*.bin").unwrap(),
        ]);
        assert!(apply_delta("*.txt\n/a\n", ExcludeBody::new(&cfg), &[], &[]).is_none());
        assert!(apply_delta("*.bin\n/a", ExcludeBody::new(&cfg), &[], &[]).is_none());
        assert_eq!(
            apply_delta("*.bin\n/a\n", ExcludeBody::new(&cfg), &["/b".into()], &[])
                .unwrap()
                .0
                .body,
            "*.bin\n/a\n/b\n"
        );
    }

    /// An LF path's comment quotes it with escaping this crate controls.
    #[test]
    fn lf_path_comment_escapes_controls_quotes_and_backslashes() {
        let mut line = String::new();
        render_path_line(&mut line, &compact::PathRules::File, "a\n\"b\\\r\t\u{7f}é");
        assert_eq!(
            line,
            r#"# No exact Git exclusion for LF path: "a\x0a\"b\\\x0d\x09\x7fé""#
        );
    }

    /// An unreadable record or desired fingerprint only means there is no
    /// block to edit; it never fails the mutation that asked.
    #[test]
    fn unreadable_exclude_record_means_no_edit_baseline() {
        let mut cfg = gat_core::config::Config::default();
        cfg.git.exclude_granularity = Some(ExcludeGranularity::File);
        let desired = [7; 32];
        let expected = fingerprint(
            &desired,
            &compact::PathRules::File,
            cfg.git.effective_ignore_patterns(),
        );
        let identity = [9; 32];
        let recorded = || Ok::<_, ()>((Some(expected), Some(identity)));
        assert!(ExcludeEdit::recorded(&cfg, Err(()), recorded).is_none());
        assert!(ExcludeEdit::recorded(&cfg, Ok(desired), || Err(())).is_none());
        assert!(
            ExcludeEdit::recorded(&cfg, Ok([8; 32]), recorded).is_none(),
            "a record of other inputs is no baseline"
        );
        assert_eq!(
            ExcludeEdit::recorded(&cfg, Ok(desired), recorded).map(|edit| edit.baseline),
            Some(identity)
        );
        cfg.git.exclude_granularity = Some(ExcludeGranularity::Directory);
        assert!(
            ExcludeEdit::recorded(&cfg, Ok(desired), recorded).is_none(),
            "a block of directory rules has no edit"
        );
    }

    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Baseline {
        /// The recorded block is the file's block.
        Recorded,
        /// The file's block was edited after it was recorded.
        Tampered,
        /// The recorded inputs do not describe the current desired state.
        Stale,
    }

    fn path(raw: &str) -> gat_core::lexical_path::GatPath {
        gat_core::lexical_path::GatPath::parse_canonical(raw).unwrap()
    }

    fn move_path(repo: &Repo, cfg: &gat_core::config::Config, src: &str, dst: &str) {
        let mut mutation = repo.desired_mutation(cfg).unwrap();
        mutation
            .prepare_move(&path(src), &path(dst))
            .unwrap()
            .unwrap()
            .publish()
            .unwrap();
        mutation.sync_excludes().unwrap();
    }

    fn remove_exact(repo: &Repo, cfg: &gat_core::config::Config, removed: &str) {
        let mut mutation = repo.desired_mutation(cfg).unwrap();
        mutation
            .resolve_removals([DesiredScope::Exact(removed)], |_| true)
            .unwrap();
        mutation.publish_removals(&[path(removed)], &[]).unwrap();
        mutation.sync_excludes().unwrap();
    }

    #[derive(Debug)]
    struct AddError(#[expect(dead_code, reason = "shown by unwrap")] String);

    impl From<crate::RepoSnapshotError> for AddError {
        fn from(error: crate::RepoSnapshotError) -> Self {
            Self(error.to_string())
        }
    }

    impl From<crate::RepositoryStateError> for AddError {
        fn from(error: crate::RepositoryStateError) -> Self {
            Self(error.to_string())
        }
    }

    /// `gat add`'s publication sequence for worktree files at `paths`.
    fn add_files(repo: &Repo, root: &Path, paths: &[&str]) {
        for raw in paths {
            let file = root.join(raw);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, raw).unwrap();
        }
        let paths: Vec<_> = paths.iter().map(|raw| path(raw)).collect();
        repo.with_add_state(&gat_core::progress::NoopProgress, |_, desired| {
            let entries = desired
                .materialization_session()
                .ingest_materialized_entries(
                    &paths,
                    desired.ingest_strategy(),
                    &gat_core::progress::WorkProgress::default(),
                )?;
            let mut mutation = desired.into_mutation().unwrap();
            mutation.publish_upserts(entries).unwrap();
            mutation.record_published_materialized().unwrap();
            mutation.sync_excludes().unwrap();
            Ok::<_, AddError>(())
        })
        .unwrap();
    }

    /// A mutation of a seeded test repository at its worktree root.
    type Mutate = dyn Fn(&Repo, &gat_core::config::Config, &Path);

    fn edits_published() -> usize {
        EDITS_PUBLISHED.with(std::cell::Cell::get)
    }

    /// Seeds `seed` under every lock shape and a compacting pattern set, puts
    /// the recorded block in the `baseline` state, and runs `mutate`. The
    /// published block must equal both a full render of the resulting lock
    /// and the SQL-pruned tier-3 render of the refreshed store; the next sync
    /// must prove it current from a stat; and the edit path, not the full
    /// render, must have published it exactly when `edits` says so and the
    /// granularity has per-path rules.
    fn assert_mutation_renders(seed: &[&str], baseline: Baseline, edits: bool, mutate: &Mutate) {
        let shapes = [0, 1].into_iter().flat_map(|shard_levels| {
            ExcludeGranularity::ALL.map(|granularity| (shard_levels, granularity))
        });
        for (shard_levels, granularity) in shapes {
            // Only per-path rules can be edited; directory rules render.
            let edits = edits && granularity == ExcludeGranularity::File;
            for patterns in [&[][..], &["/dir/", "*.txt"][..]] {
                let case =
                    format!("{seed:?} {shard_levels} {granularity} {patterns:?} {baseline:?}");
                let tmp = git_repo();
                let repo = crate::test_harness::repository(tmp.path());
                let mut cfg = repo.load_config().unwrap();
                cfg.lock.shard_levels =
                    Some(gat_core::lock::LockShardLevels::new(shard_levels).unwrap());
                cfg.git.exclude_granularity = Some(granularity);
                repo.save_config(&cfg).unwrap();
                set_ignore_patterns(&repo, patterns);
                let cfg = repo.load_config().unwrap();
                let mut lock = Lock::default();
                for path in seed {
                    insert(&mut lock, path, 'a');
                }
                let mut store = store_with_lock(&repo, &lock);
                sync_from_store_fast_path(&repo, &mut store, &cfg).unwrap();
                let exclude_path = tmp.path().join(".git/info/exclude");
                match baseline {
                    Baseline::Recorded => {}
                    Baseline::Tampered => {
                        let text = std::fs::read_to_string(&exclude_path).unwrap();
                        std::fs::write(&exclude_path, text.replace("/z.bin\n", "")).unwrap();
                    }
                    Baseline::Stale => {
                        insert(&mut lock, "late.bin", 'b');
                        repo.publish_lock_fixture(&lock).unwrap();
                    }
                }
                drop(store);

                let edits_before = edits_published();
                mutate(&repo, &cfg, tmp.path());
                assert_eq!(
                    edits_published() - edits_before,
                    usize::from(edits),
                    "{case}: edit path taken"
                );

                let current = gat_io::LockStore::load_repository(repo.layout()).unwrap();
                assert!(
                    !sync_from_lock(&repo, &current, true).unwrap().changed,
                    "{case}: the published block must equal a full render"
                );
                let mut store = StateStore::open(repo.layout()).unwrap();
                desired_index::refresh(&repo, &mut store).unwrap();
                assert!(
                    !sync_from_store_with_config(&repo, &store, true, &cfg)
                        .unwrap()
                        .changed,
                    "{case}: the published block must equal the pruned store render"
                );
                // The record proves the current inputs, so sync never reaches
                // tier 3; it reads the block only when nothing was written
                // and so no write proof was minted.
                let record = store.exclude_record().unwrap();
                let expected = fingerprint(
                    &store.desired_fingerprint().unwrap(),
                    &path_rules(&repo, &cfg).unwrap(),
                    cfg.git.effective_ignore_patterns(),
                );
                assert_eq!(record.fingerprint(), Some(expected), "{case}: recorded");
                let reads = gat_io::git_info_exclude_test_support::content_read_count();
                let status = sync_from_store_fast_path(&repo, &mut store, &cfg).unwrap();
                assert!(!status.changed, "{case}");
                assert_eq!(
                    gat_io::git_info_exclude_test_support::content_read_count() - reads,
                    usize::from(!record.has_reusable_proof()),
                    "{case}: the next sync must not rebuild"
                );
            }
        }
    }

    const SEED: [&str; 5] = ["a[1].bin", "dir/b.bin", "dir/c.bin", "z.bin", "odd\npath"];

    /// A single-path mutation edits the recorded block when the file still
    /// holds it, and otherwise renders in full; either way it publishes the
    /// block a render produces and records it for the next sync.
    #[test]
    fn single_path_mutation_publishes_and_records_the_rendered_block() {
        let operations: [&Mutate; 3] = [
            &|repo, cfg, _| remove_exact(repo, cfg, "a[1].bin"),
            &|repo, cfg, _| move_path(repo, cfg, "dir/b.bin", "moved *.bin"),
            &|repo, cfg, _| move_path(repo, cfg, "a[1].bin", "dir/a.bin"),
        ];
        for operation in operations {
            for baseline in [Baseline::Recorded, Baseline::Tampered, Baseline::Stale] {
                let edits = baseline == Baseline::Recorded;
                assert_mutation_renders(&SEED, baseline, edits, operation);
            }
        }
    }

    #[test]
    fn add_edits_the_recorded_block() {
        assert_mutation_renders(&SEED, Baseline::Recorded, true, &|repo, _, root| {
            add_files(
                repo,
                root,
                &["new [x].bin", "dir/new.bin", "notes.txt", "z.bin"],
            );
        });
    }

    #[test]
    fn directory_move_edits_the_recorded_block() {
        let seed: Vec<String> = (0..40)
            .map(|i| format!("src/{i}.bin"))
            .chain(["src/sub/deep.bin".into(), "z.bin".into()])
            .collect();
        let seed: Vec<&str> = seed.iter().map(String::as_str).collect();
        assert_mutation_renders(&seed, Baseline::Recorded, true, &|repo, cfg, _| {
            move_path(repo, cfg, "src", "dst x");
        });
        assert_mutation_renders(&seed, Baseline::Recorded, true, &|repo, cfg, _| {
            move_path(repo, cfg, "src", "dir/src");
        });
    }

    #[test]
    fn move_onto_tracked_destinations_edits_the_recorded_block() {
        let seed = ["src/a.bin", "src/b.bin", "dst/a.bin", "dst/c.bin", "z.bin"];
        assert_mutation_renders(&seed, Baseline::Recorded, true, &|repo, cfg, _| {
            move_path(repo, cfg, "src", "dst");
        });
        assert_mutation_renders(&seed, Baseline::Recorded, true, &|repo, cfg, _| {
            move_path(repo, cfg, "src/a.bin", "dst/a.bin");
        });
    }

    #[test]
    fn move_into_own_subtree_edits_the_recorded_block() {
        let seed = ["a/x.bin", "a/y/z.bin", "a.bin", "z.bin"];
        assert_mutation_renders(&seed, Baseline::Recorded, true, &|repo, cfg, _| {
            move_path(repo, cfg, "a", "a/sub");
        });
    }

    /// Prefix removals are not enumerated by the mutation, so they render in
    /// full; so does a removal published without its resolution, and one that
    /// follows an edited publication, whose edit it must discard.
    #[test]
    fn unenumerated_removals_render_in_full() {
        assert_mutation_renders(&SEED, Baseline::Recorded, false, &|repo, cfg, _| {
            let mut mutation = repo.desired_mutation(cfg).unwrap();
            mutation
                .prepare_move(&path("z.bin"), &path("y.bin"))
                .unwrap()
                .unwrap()
                .publish()
                .unwrap();
            mutation.publish_removals(&[], &[path("dir")]).unwrap();
            mutation.sync_excludes().unwrap();
        });
        assert_mutation_renders(&SEED, Baseline::Recorded, false, &|repo, cfg, _| {
            let mut mutation = repo.desired_mutation(cfg).unwrap();
            mutation
                .resolve_removals([DesiredScope::Prefix("dir/")], |path| {
                    path.as_str().starts_with("dir/")
                })
                .unwrap();
            mutation.publish_removals(&[], &[path("dir")]).unwrap();
            mutation.sync_excludes().unwrap();
        });
        assert_mutation_renders(&SEED, Baseline::Recorded, false, &|repo, cfg, _| {
            let mut mutation = repo.desired_mutation(cfg).unwrap();
            mutation.publish_removals(&[path("z.bin")], &[]).unwrap();
            mutation.sync_excludes().unwrap();
        });
    }

    /// After a mutation syncs, its later publications edit the block it just
    /// recorded instead of rendering in full.
    #[test]
    fn later_publications_edit_the_block_the_mutation_recorded() {
        assert_mutation_renders(&SEED, Baseline::Tampered, false, &|repo, cfg, _| {
            let edits = edits_published();
            let mut mutation = repo.desired_mutation(cfg).unwrap();
            mutation
                .prepare_move(&path("z.bin"), &path("y.bin"))
                .unwrap()
                .unwrap()
                .publish()
                .unwrap();
            mutation.sync_excludes().unwrap();
            mutation
                .resolve_removals([DesiredScope::Exact("y.bin")], |_| true)
                .unwrap();
            mutation.publish_removals(&[path("y.bin")], &[]).unwrap();
            mutation.sync_excludes().unwrap();
            let editable = cfg.git.exclude_granularity() == ExcludeGranularity::File;
            assert_eq!(edits_published() - edits, usize::from(editable));
            // Leave the counter as the full render alone would.
            EDITS_PUBLISHED.with(|count| count.set(edits));
        });
    }

    /// The mutation edits the recorded block rather than re-rendering the
    /// desired state: a block whose recorded identity is forged to include a
    /// foreign line keeps that line through the edit.
    #[test]
    fn single_path_mutation_edits_the_recorded_block() {
        let tmp = git_repo();
        let repo = crate::test_harness::repository(tmp.path());
        set_granularity(&repo, ExcludeGranularity::File);
        let cfg = repo.load_config().unwrap();
        let mut lock = Lock::default();
        for path in ["a[1].bin", "dir/b.bin"] {
            insert(&mut lock, path, 'a');
        }
        let mut store = store_with_lock(&repo, &lock);
        sync_from_store_fast_path(&repo, &mut store, &cfg).unwrap();
        let forged = "/a\\[1\\].bin\n/dir/b.bin\n/forged\n";
        let update = gat_io::mutate_info_exclude(repo.layout(), false, |existing| {
            gat_io::InfoExcludeMutation::Replace(gat_core::managed_block::upsert(
                existing, BEGIN, END, forged,
            ))
        })
        .unwrap();
        let recorded = fingerprint(
            &store.desired_fingerprint().unwrap(),
            &compact::PathRules::File,
            cfg.git.effective_ignore_patterns(),
        );
        store
            .record_exclude_output(
                recorded,
                3,
                *blake3::hash(forged.as_bytes()).as_bytes(),
                update,
            )
            .unwrap();
        drop(store);

        remove_exact(&repo, &cfg, "a[1].bin");

        let text = std::fs::read_to_string(tmp.path().join(".git/info/exclude")).unwrap();
        assert_eq!(
            gat_core::managed_block::extract_body(&text, BEGIN, END),
            Some("/dir/b.bin\n/forged\n")
        );
    }

    #[test]
    fn proof_miss_reads_once_then_refreshes_the_warm_path() {
        let tmp = git_repo();
        let repo = crate::test_harness::repository(tmp.path());
        let cfg = repo.load_config().unwrap();
        let mut lock = Lock::default();
        insert(&mut lock, "a.bin", 'a');
        let mut store = store_with_lock(&repo, &lock);

        sync_from_store_fast_path(&repo, &mut store, &cfg).unwrap();
        let exclude_path = tmp.path().join(".git/info/exclude");
        let existing = std::fs::read_to_string(&exclude_path).unwrap();
        std::fs::write(&exclude_path, format!("# user rule\n{existing}")).unwrap();

        let reads_before = gat_io::git_info_exclude_test_support::content_read_count();
        let status = sync_from_store_fast_path(&repo, &mut store, &cfg).unwrap();
        let reads_after = gat_io::git_info_exclude_test_support::content_read_count();
        assert!(!status.changed);
        assert_eq!(
            reads_after - reads_before,
            1,
            "a proof miss with an unchanged managed block must read contents once"
        );

        let status = sync_from_store_fast_path(&repo, &mut store, &cfg).unwrap();
        assert!(!status.changed);
        assert_eq!(
            gat_io::git_info_exclude_test_support::content_read_count(),
            reads_after,
            "the refreshed proof must make the next verification read-free"
        );
    }

    /// A rewrite landing
    /// between the pre-read and post-read stat of tier 2's content read
    /// must fail the whole exclude sync closed -- even though the bytes
    /// read still parse into a well-formed managed block -- rather than
    /// letting an equal-looking result paper over an unstable filesystem
    /// generation. Forces the race deterministically via
    /// [`race_test_hooks`] (a real thread-timing race would make this
    /// test flaky), matching `desired_index`'s analogous regression.
    #[test]
    fn fast_path_fails_closed_on_a_mid_read_rewrite_of_info_exclude() {
        let tmp = git_repo();
        let repo = crate::test_harness::repository(tmp.path());
        let cfg = repo.load_config().unwrap();
        let mut lock = Lock::default();
        insert(&mut lock, "a.bin", 'a');
        let mut store = store_with_lock(&repo, &lock);

        // Establish a stable tier-1 proof first.
        sync_from_store_fast_path(&repo, &mut store, &cfg).unwrap();
        let exclude_path = tmp.path().join(".git/info/exclude");
        assert!(store.exclude_record().unwrap().has_reusable_proof());

        // Force a tier-2 read without touching the desired lock set (the
        // fingerprint must still match, or this would take tier 3
        // instead): rewrite the file with byte-identical managed content,
        // so tier 1's stat-only proof match misses and a tier-2 read is
        // required. The race hook then rewrites the file's content the
        // instant before that read runs -- still a well-formed managed
        // block, so only the pre/post stat mismatch can be responsible
        // for the failure this asserts.
        let existing = std::fs::read_to_string(&exclude_path).unwrap();
        std::fs::write(&exclude_path, &existing).unwrap();
        let target_path = exclude_path;
        race_test_hooks::set(move |path: &Path| {
            if path == target_path {
                let existing = std::fs::read_to_string(path).unwrap();
                std::fs::write(path, format!("{existing}# rewritten mid-read\n")).unwrap();
            }
        });
        let result = sync_from_store_fast_path(&repo, &mut store, &cfg);
        race_test_hooks::clear();

        assert!(
            result.is_err(),
            "an exclude output observed through an unstable pre-read/post-read stat pair \
             must fail the sync closed rather than trust those bytes"
        );
    }

    #[cfg(unix)]
    fn scopeguard(path: &Path) -> impl Drop + '_ {
        struct Guard<'a>(&'a Path);
        impl Drop for Guard<'_> {
            fn drop(&mut self) {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(self.0, std::fs::Permissions::from_mode(0o644));
            }
        }
        Guard(path)
    }

    /// A read error other than "the file doesn't exist yet"
    /// (e.g. permission denied) must propagate as an error, not be
    /// silently folded into the "nothing there yet" empty-document case
    /// `acquire_exclude_source` uses for a genuine `NotFound`.
    #[cfg(unix)]
    #[test]
    fn acquire_exclude_source_propagates_a_non_not_found_read_error() {
        if !test_support_git::permission_denial_is_enforced() {
            return;
        }
        let tmp = git_repo();
        let exclude_path = tmp.path().join(".git/info/exclude");
        std::fs::create_dir_all(exclude_path.parent().unwrap()).unwrap();
        std::fs::write(&exclude_path, "existing\n").unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&exclude_path, std::fs::Permissions::from_mode(0o000)).unwrap();
        let _restore = scopeguard(&exclude_path);

        let layout = gat_io::RepositoryLayout::at(tmp.path().to_path_buf());
        let result = gat_io::read_info_exclude(&layout);

        assert!(
            result.is_err(),
            "a permission-denied read must propagate as an error, not be treated as an \
             empty starting document the way a genuine NotFound is"
        );
    }

    /// The same mid-read coherence protection
    /// [`fast_path_fails_closed_on_a_mid_read_rewrite_of_info_exclude`]
    /// exercises for the fast path also applies to `acquire_exclude_source`
    /// as used by [`sync_from_lock`] -- a rewrite landing between the
    /// pre-read and post-read stat must fail the sync closed.
    #[test]
    fn sync_from_lock_fails_closed_on_a_mid_read_rewrite_of_info_exclude() {
        let tmp = git_repo();
        let repo = crate::test_harness::repository(tmp.path());
        let mut lock = Lock::default();
        insert(&mut lock, "a.bin", 'a');

        // Establish an existing exclude file to read on the next call.
        sync_from_lock(&repo, &lock, false).unwrap();
        let exclude_path = tmp.path().join(".git/info/exclude");

        // Change the desired set so the next call must actually re-read
        // and rewrite the managed block (not take an early "unchanged"
        // return), then force a rewrite mid-read via `race_test_hooks`.
        insert(&mut lock, "b.bin", 'b');
        let target_path = exclude_path;
        race_test_hooks::set(move |path: &Path| {
            if path == target_path {
                let existing = std::fs::read_to_string(path).unwrap();
                std::fs::write(path, format!("{existing}# rewritten mid-read\n")).unwrap();
            }
        });
        let result = sync_from_lock(&repo, &lock, false);
        race_test_hooks::clear();

        assert!(
            result.is_err(),
            "an exclude source observed through an unstable pre-read/post-read stat pair \
             must fail the sync closed rather than trust those bytes"
        );
    }

    /// A concurrent edit discovered only at the revalidation
    /// step (i.e. after the coherent read completed, in the window before
    /// publication) must be retried rather than either overwriting the
    /// other process's change or failing immediately -- as long as a
    /// later attempt observes a stable generation within the retry
    /// budget.
    #[test]
    fn render_with_proof_retries_once_and_succeeds_after_a_concurrent_edit_clears() {
        let tmp = git_repo();
        let repo = crate::test_harness::repository(tmp.path());
        let mut lock = Lock::default();
        insert(&mut lock, "a.bin", 'a');
        sync_from_lock(&repo, &lock, false).unwrap();
        let exclude_path = tmp.path().join(".git/info/exclude");
        insert(&mut lock, "b.bin", 'b');

        let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = calls.clone();
        let watched = exclude_path;
        race_test_hooks::set_before_revalidate(move |p: &Path| {
            if p == watched {
                let attempt = counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                if attempt == 0 {
                    // Simulate one concurrent editor landing a change
                    // right after our read but before our revalidation
                    // check -- only on the first attempt, so the retry
                    // succeeds on the second.
                    let existing = std::fs::read_to_string(p).unwrap();
                    std::fs::write(p, format!("{existing}# concurrent edit\n")).unwrap();
                }
            }
        });
        let result = sync_from_lock(&repo, &lock, false);
        race_test_hooks::clear_before_revalidate();

        assert!(
            result.is_ok(),
            "a concurrent edit that clears within the retry budget must succeed, not bail: {:?}",
            result.err()
        );
        assert_eq!(
            calls.load(std::sync::atomic::Ordering::SeqCst),
            2,
            "expected exactly one retry (two total revalidation attempts)"
        );
    }

    /// Once every attempt within the retry budget observes a
    /// concurrent edit, `render_with_proof` must surface a clear
    /// concurrent-modification error rather than retry forever or
    /// silently give up with a misleading success.
    #[test]
    fn render_with_proof_surfaces_a_clear_error_after_exhausting_retries() {
        let tmp = git_repo();
        let repo = crate::test_harness::repository(tmp.path());
        let mut lock = Lock::default();
        insert(&mut lock, "a.bin", 'a');
        sync_from_lock(&repo, &lock, false).unwrap();
        let exclude_path = tmp.path().join(".git/info/exclude");
        insert(&mut lock, "b.bin", 'b');

        let watched = exclude_path;
        race_test_hooks::set_before_revalidate(move |p: &Path| {
            if p == watched {
                let existing = std::fs::read_to_string(p).unwrap();
                std::fs::write(p, format!("{existing}# concurrent edit\n")).unwrap();
            }
        });
        let result = sync_from_lock(&repo, &lock, false);
        race_test_hooks::clear_before_revalidate();

        let err = result.expect_err("every attempt observing a concurrent edit must bail");
        let message = err.to_string();
        assert!(
            message.contains("modified concurrently")
                && message.contains("giving up after 3 attempts"),
            "unexpected error message: {message}"
        );
    }

    /// `remove_managed_block`'s independent retry loop gets the
    /// same bounded-retry treatment as `render_with_proof`'s.
    #[test]
    fn remove_managed_block_retries_once_and_succeeds_after_a_concurrent_edit_clears() {
        let tmp = git_repo();
        let repo = crate::test_harness::repository(tmp.path());
        let exclude_path = tmp.path().join(".git/info/exclude");
        std::fs::create_dir_all(exclude_path.parent().unwrap()).unwrap();
        std::fs::write(&exclude_path, format!("{BEGIN}\nbig.bin\n{END}\nkeep-me\n")).unwrap();

        let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = calls.clone();
        let watched = exclude_path.clone();
        race_test_hooks::set_before_revalidate(move |p: &Path| {
            if p == watched {
                let attempt = counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                if attempt == 0 {
                    let existing = std::fs::read_to_string(p).unwrap();
                    std::fs::write(p, format!("{existing}# concurrent edit\n")).unwrap();
                }
            }
        });
        let result = remove_managed_block(&repo);
        race_test_hooks::clear_before_revalidate();

        assert!(result.unwrap());
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 2);
        let text = std::fs::read_to_string(&exclude_path).unwrap();
        assert!(text.contains("keep-me"));
        assert!(!text.contains(BEGIN));
    }

    /// `remove_managed_block`'s retry exhaustion surfaces the
    /// same clear concurrent-modification error as `render_with_proof`'s.
    #[test]
    fn remove_managed_block_surfaces_a_clear_error_after_exhausting_retries() {
        let tmp = git_repo();
        let repo = crate::test_harness::repository(tmp.path());
        let exclude_path = tmp.path().join(".git/info/exclude");
        std::fs::create_dir_all(exclude_path.parent().unwrap()).unwrap();
        std::fs::write(&exclude_path, format!("{BEGIN}\nbig.bin\n{END}\nkeep-me\n")).unwrap();

        let watched = exclude_path;
        race_test_hooks::set_before_revalidate(move |p: &Path| {
            if p == watched {
                let existing = std::fs::read_to_string(p).unwrap();
                std::fs::write(p, format!("{existing}# concurrent edit\n")).unwrap();
            }
        });
        let result = remove_managed_block(&repo);
        race_test_hooks::clear_before_revalidate();

        let err = result.expect_err("every attempt observing a concurrent edit must bail");
        let message = err.to_string();
        assert!(
            message.contains("modified concurrently")
                && message.contains("giving up after 3 attempts"),
            "unexpected error message: {message}"
        );
    }
}
