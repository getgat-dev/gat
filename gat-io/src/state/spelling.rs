//! Temporary spelling candidates for one checkout. Folded names only
//! narrow the search. The worktree confirms each physical directory entry.

mod names;

use super::query::{DESIRED_PATHS_FROM, ExcludedRanges};
use super::{
    DesiredQuery, GatPath, MaterializedRow, Result, StateMutation, StateMutationKind, StateStore,
    StateStoreError,
};
use crate::ValidatedLock;
use crate::worktree::{spelling_key, spelling_literal, spelling_prefix};
use gat_core::lock::Entry;
use gat_core::selection::Selection;
use names::Names;
use std::borrow::Cow;
use std::cell::{OnceCell, RefCell};
use std::collections::HashMap;

const RETIRED: &str = "SELECT path FROM state
    WHERE desired_shard_id IS NULL AND materialized_oid IS NOT NULL AND path >= ?1 ORDER BY path";
const MATERIALIZED: &str = "SELECT path FROM state WHERE materialized_oid IS NOT NULL
    AND path >= ?1 ORDER BY path";
const ALL: &str = "SELECT path FROM state WHERE path >= ?1 ORDER BY path";

enum Candidate {
    Keep,
    Skip,
    Seek(String),
}

enum Counterparts<'a> {
    Desired(Option<&'a ValidatedLock>),
    Retired,
    Owner,
}

/// A folded prefix is only a candidate, even if it matches exactly.
/// Keep possible owners at each selected path and its ancestors. Only
/// scopes and glob prefixes can also select descendants.
/// Directory samples may end inside a UTF-8 character. Only the original
/// path is used to construct a seek key.
#[derive(Default)]
pub(super) struct SpellingBounds(Vec<Vec<u8>>);

impl SpellingBounds {
    fn new(selection: &Selection) -> Self {
        use super::query::CandidateBound;
        let mut keys = Vec::new();
        for bound in super::query::include_bounds(selection) {
            let key = match bound {
                CandidateBound::Any => {
                    keys.clear();
                    break;
                }
                CandidateBound::Scope(path) => spelling_literal(path.as_str()),
                CandidateBound::Exact(path) => {
                    // Unlike a scope's slash, NUL matches only the end of
                    // the name and keeps any separately selected descendants
                    // distinct in the union.
                    let mut key = spelling_key(&path);
                    key.push('\0');
                    key
                }
                CandidateBound::Prefix(prefix) => spelling_prefix(&prefix),
            };
            keys.push(key);
        }
        if keys.is_empty()
            && let Some(scope) = selection.scope_path()
        {
            keys.push(spelling_literal(scope.as_str()));
        }
        Self::from_keys(keys)
    }

    pub(super) fn from_keys<T: Into<Vec<u8>>>(keys: impl IntoIterator<Item = T>) -> Self {
        let mut keys: Vec<Vec<u8>> = keys.into_iter().map(Into::into).collect();
        keys.sort_unstable();
        // Keep only disjoint prefixes. A matching prefix must then be
        // adjacent to the lookup key in folded order.
        keys.dedup_by(|later, earlier| later.starts_with(earlier));
        Self(keys)
    }

    pub(super) const fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    #[cfg(test)]
    pub(super) fn skip_prefix(&self, path: &str) -> Option<String> {
        match self.classify(path) {
            Candidate::Seek(next) => Some(next),
            Candidate::Skip | Candidate::Keep => None,
        }
    }

    fn classify(&self, path: &str) -> Candidate {
        let Some((key, shared)) = self.mismatch(path) else {
            return Candidate::Keep;
        };
        seek_after_mismatch(path, &key, shared).map_or(Candidate::Skip, Candidate::Seek)
    }

    /// Only a database scan needs a seek key for a rejected path.
    fn mismatch<'a>(&self, path: &'a str) -> Option<(Cow<'a, str>, usize)> {
        if self.is_empty() {
            return None;
        }
        let key = folded(path).map_or(Cow::Borrowed(path), Cow::Owned);
        let mut longest = 0;
        let nearby = neighbours(&self.0, |prefix| {
            prefix
                .iter()
                .copied()
                .lt(key.bytes().map(|b| b.to_ascii_lowercase()))
        });
        for prefix in nearby {
            let shared = common_prefix(key.as_bytes(), prefix);
            if shared == prefix.len() || shared == key.len() {
                return None;
            }
            longest = longest.max(shared);
        }
        Some((key, longest))
    }
}

fn neighbours<T>(items: &[T], before: impl FnMut(&T) -> bool) -> &[T] {
    let at = items.partition_point(before);
    &items[at.saturating_sub(1)..(at + 1).min(items.len())]
}

fn folded(name: &str) -> Option<String> {
    (!name.is_ascii()).then(|| spelling_key(name))
}

fn common_prefix(a: &[u8], b: &[u8]) -> usize {
    a.iter()
        .zip(b)
        .take_while(|(a, b)| a.eq_ignore_ascii_case(b))
        .count()
}

/// Translate the first mismatch in a folded key back to a safe binary
/// seek. Normalization can change byte lengths and reorder combining
/// marks, but never crosses a slash. Resume counting ASCII bytes after
/// each complete directory, even when its spelling changed length.
fn seek_after_mismatch(path: &str, key: &str, shared: usize) -> Option<String> {
    if shared == key.len() {
        return None;
    }
    let mut raw = path;
    let mut offset = shared;
    if !path.is_ascii() {
        for (i, &byte) in key.as_bytes()[..shared].iter().enumerate() {
            if byte == b'/' {
                raw = raw.split_once('/')?.1;
                offset = shared - i - 1;
            }
        }
    }
    let end = if raw.as_bytes().get(..=offset).is_some_and(<[u8]>::is_ascii) {
        offset + 1
    } else {
        stable_mismatch_prefix(raw.split_inclusive('/').next()?, offset)?
    };
    super::query::lexical_prefix_upper(&path[..path.len() - raw.len() + end])
}

/// Find the shortest raw prefix whose normalized, stable part includes
/// the mismatch. Trailing marks can move when another mark follows. A
/// mismatch confined to those marks cannot justify a binary seek.
fn stable_mismatch_prefix(component: &str, shared: usize) -> Option<usize> {
    let mut lo = 0;
    let mut hi = component.len();
    while lo < hi {
        let mid = component.floor_char_boundary(lo.midpoint(hi));
        if spelling_prefix(&component[..mid]).len() > shared {
            hi = mid;
        } else {
            lo = component.ceil_char_boundary(mid + 1);
        }
    }
    (hi < component.len() || spelling_prefix(component).len() > shared).then_some(hi)
}

fn lookup(cell: &OnceCell<Names>, build: impl FnOnce() -> Result<Names>) -> Result<&Names> {
    if let Some(names) = cell.get() {
        return Ok(names);
    }
    let names = build()?;
    Ok(cell.get_or_init(|| names))
}

/// Shared by the ordered planner and executor, including across commit
/// boundaries. Cache only names. The ledger supplies current identities.
pub struct CheckoutSpellings<'a> {
    store: &'a StateStore,
    lock: Option<&'a ValidatedLock>,
    selection: Option<&'a Selection>,
    excluded: ExcludedRanges,
    retired: OnceCell<Names>,
    desired: OnceCell<Names>,
    // Consecutive stale children can share the same managed parent.
    parent_aliases: RefCell<Option<ParentAliases>>,
}

struct ParentAliases {
    parent: GatPath,
    ledger: Vec<GatPath>,
    preview: Vec<Entry>,
}

impl<'a> CheckoutSpellings<'a> {
    #[must_use]
    pub fn new(store: &'a StateStore, lock: Option<&'a ValidatedLock>) -> Self {
        Self {
            store,
            lock,
            selection: None,
            excluded: ExcludedRanges::default(),
            retired: OnceCell::new(),
            desired: OnceCell::new(),
            parent_aliases: RefCell::new(None),
        }
    }

    /// Keep differently spelled ancestors and descendants of this scope,
    /// including owners outside the literal selection.
    #[must_use]
    pub fn in_selection(mut self, selection: &'a Selection) -> Self {
        self.selection = (!selection.is_unrestricted()).then_some(selection);
        self.excluded = ExcludedRanges::new(selection);
        self
    }

    pub(crate) fn selected(&self, path: &str) -> bool {
        self.selection.is_none_or(|scope| scope.matches_str(path))
    }

    /// An existing owner can validate without writing any state. Only
    /// delegate retirement to a new owner that must claim the entry.
    /// Call after confirming that the two paths alias on this volume.
    pub(crate) fn delegates(&self, old: &GatPath, owner: &GatPath) -> Result<bool> {
        if !self.selected(old.as_str()) || !self.selected(owner.as_str()) {
            return Ok(false);
        }
        Ok(!self
            .store
            .conn
            .prepare_cached("SELECT 1 FROM state WHERE path = ?1 AND materialized_oid IS NOT NULL")?
            .exists([owner.as_str()])?)
    }

    /// The spelling cursor may predate a commit. Consult the writer for
    /// newly placed siblings and files settled by a previous scoped sync.
    pub(crate) fn owns_child(
        &self,
        committed: &StateStore,
        path: &str,
        directory: bool,
    ) -> Result<bool> {
        if directory {
            return Ok(committed.conn.prepare_cached(
                "SELECT 1 FROM state WHERE path >= ?1 AND path < ?2 AND desired_oid IS NOT NULL LIMIT 1",
            )?.exists(super::descendant_range(path))?);
        }
        if !self.selected(path) {
            return Ok(false);
        }
        Ok(committed
            .conn
            .prepare_cached(
                "SELECT 1 FROM state WHERE path = ?1 AND desired_oid = materialized_oid",
            )?
            .exists([path])?)
    }

    /// An excluded subtree can still own a selected file or one of its
    /// parents under another spelling. Find just the live names outside
    /// the raw exclusions that fold into them. Seek over the rest.
    fn outside_owners(&self) -> Result<Names> {
        let mut excluded = self.excluded.clone();
        let folded = SpellingBounds::from_keys(excluded.prefixes().map(spelling_key));
        if let Some(lock) = self.lock {
            // The exclusion cursor discards ranges as it advances across shards.
            return Names::from_entries(lock.ordered_entries(None), |path| {
                Ok(excluded.skip(path).is_none() && folded.mismatch(path).is_none())
            });
        }
        Names::load(self.store, DESIRED_PATHS_FROM, |path| {
            Ok(match excluded.skip(path) {
                Some(end) => Candidate::Seek(end.to_owned()),
                None => folded.classify(path),
            })
        })
    }

    fn scoped(&self, sql: &str, mut keep: impl FnMut(&str) -> bool) -> Result<Names> {
        let bounds = self.selection.map(SpellingBounds::new).unwrap_or_default();
        let mut excluded = self.excluded.clone();
        let owners = OnceCell::new();
        Names::load(self.store, sql, |path| {
            if let Some(end) = excluded.skip(path) {
                // Do no extra lookup unless a retirement actually touches
                // an excluded range. The enclosing scan resumes at its end.
                let owners = lookup(&owners, || self.outside_owners())?;
                if owners.is_empty() {
                    return Ok(Candidate::Seek(end.to_owned()));
                }
                if let Some(next) = owners.skip_prefix(path) {
                    return Ok(Candidate::Seek(next.as_str().min(end).to_owned()));
                }
            }
            Ok(match bounds.classify(path) {
                Candidate::Keep if !keep(path) => Candidate::Skip,
                candidate => candidate,
            })
        })
    }

    fn retired(&self) -> Result<&Names> {
        lookup(&self.retired, || {
            let Some(lock) = self.lock else {
                if self
                    .excluded
                    .sparse_desired(&self.store.conn, self.selection)?
                {
                    // After a large retirement, start with the few names left
                    // in the lock. A former owner matters only at a desired
                    // name or at a parent that might obstruct publication.
                    let desired = lookup(&self.desired, || {
                        Names::load(self.store, DESIRED_PATHS_FROM, |_| Ok(Candidate::Keep))
                    })?;
                    if let Some(related) = desired.with_parents() {
                        return related.matching(self.store, Counterparts::Retired);
                    }
                }
                // A seek into the existing shard index is normally empty.
                return self.scoped(RETIRED, |_| true);
            };
            // A read-only preview can have an out-of-date desired mirror.
            let mut keep = lock
                .ordered_entries(None)
                .map(|entry| entry.path)
                .peekable();
            self.scoped(MATERIALIZED, |path| {
                while keep.next_if(|name| name.as_str() < path).is_some() {}
                keep.peek().is_none_or(|name| name.as_str() != path)
            })
        })
    }

    /// The desired names that might take over a retiring file. Include
    /// clean owners outside the selection too. A scoped sync may have
    /// already published one. Only retain names that match a retirement.
    pub(crate) fn desired(&self, path: &GatPath) -> Result<Vec<GatPath>> {
        let retired = self.retired()?;
        if retired.is_empty() {
            return Ok(Vec::new());
        }
        let names = lookup(&self.desired, || {
            retired.matching(self.store, Counterparts::Desired(self.lock))
        })?;
        names.candidates(path)
    }

    /// Prior identities whose former names have left the lock. An exact
    /// hit can be a handoff already committed by an earlier window.
    pub fn previous(&self, path: &GatPath) -> Result<Vec<MaterializedRow>> {
        let candidates = self.retiring_candidates(path)?;
        self.store
            .materialized_rows_for(candidates.iter().chain([path]))
    }

    pub(crate) fn retiring_candidates(&self, path: &GatPath) -> Result<Vec<GatPath>> {
        self.retired()?.candidates(path)
    }

    /// Once the ledger has identified a possible handoff, the physical
    /// directory scan only needs names that could take part in one.
    #[cfg(unix)]
    pub(crate) fn retiring_leaves(&self, parent: &str, first: &str) -> Vec<String> {
        // This is only read-ahead for directory scans. A failed prefetch
        // still checks the requested name against every physical entry.
        self.retired
            .get()
            .and_then(|names| names.leaves(parent, first).ok())
            .unwrap_or_default()
    }

    /// A managed symlink can obstruct old children after a scoped sync.
    /// Check the exact parent first, then consider differently spelled
    /// owners only for a genuine obstruction.
    pub(crate) fn has_owner(
        &self,
        path: &GatPath,
        matches: impl Fn(&GatPath, gat_core::oid::Oid) -> bool,
    ) -> Result<bool> {
        let check = |paths: &[GatPath]| -> Result<bool> {
            if self
                .store
                .materialized_rows_for(paths)?
                .iter()
                .any(|row| matches(row.path(), row.oid()))
            {
                return Ok(true);
            }
            // A newly published link can precede its ledger write. A
            // preview must consult the lock instead of a stale mirror.
            Ok(self.lock.is_none()
                && self
                    .store
                    .desired_rows(DesiredQuery::exact(paths))?
                    .iter()
                    .any(|entry| matches(&entry.path, entry.oid)))
        };
        if check(std::slice::from_ref(path))? {
            return Ok(true);
        }
        // Look for an exact owner before loading any alternate spellings.
        if let Some(lock) = self.lock
            && let Some(entry) = lock.find(path.as_borrowed())
            && matches(path, entry.oid)
        {
            return Ok(true);
        }
        let mut cached = self.parent_aliases.borrow_mut();
        if cached.as_ref().is_none_or(|names| names.parent != *path) {
            let parent = Names::single(path);
            let owners = parent.matching(self.store, Counterparts::Owner)?;
            let mut ledger = owners.candidates(path)?;
            ledger.retain(|p| p != path);
            let preview = match self.lock {
                None => Vec::new(),
                Some(lock) => parent
                    .matching(self.store, Counterparts::Desired(Some(lock)))?
                    .candidates(path)?
                    .into_iter()
                    .filter_map(|path| {
                        let oid = lock.find(path.as_borrowed())?.oid;
                        Some(Entry { path, oid })
                    })
                    .collect(),
            };
            *cached = Some(ParentAliases {
                parent: path.clone(),
                ledger,
                preview,
            });
        }
        let names = cached.as_ref().expect("parent spellings loaded");
        Ok(names
            .preview
            .iter()
            .any(|entry| matches(&entry.path, entry.oid))
            || check(&names.ledger)?)
    }

    /// Retire the former owners of newly claimed files atomically with
    /// publication. Return the number of selected removals added to the
    /// batch. A failed physical check leaves the batch unchanged.
    pub fn retire_aliases<E>(
        &self,
        changes: &mut Vec<StateMutation>,
        mut adopt: impl FnMut(&GatPath, &GatPath) -> std::result::Result<bool, E>,
    ) -> std::result::Result<usize, E>
    where
        E: From<StateStoreError>,
    {
        let mut claims = changes
            .iter()
            .filter_map(StateMutation::claimed_path)
            .peekable();
        if claims.peek().is_none() {
            return Ok(0);
        }
        let candidates = self.retired()?;
        if candidates.is_empty() {
            return Ok(0);
        }
        let retired: HashMap<_, _> = changes
            .iter()
            .filter_map(|op| match &op.0 {
                StateMutationKind::RemoveExact(old) => Some((old, true)),
                StateMutationKind::Rename {
                    old,
                    spelling_applied,
                    ..
                } => Some((old, *spelling_applied)),
                _ => None,
            })
            .collect();
        let mut owners = Vec::new();
        let mut count = 0;
        for path in claims {
            for old in candidates.candidates(path)? {
                // A logical transfer preserves a possible local edit. Only
                // the new owner's successful claim authorizes a rename.
                let placement = retired.get(&old);
                if matches!(placement, Some(true)) {
                    continue;
                }
                if adopt(path, &old)? && placement.is_none() {
                    count += usize::from(self.delegates(&old, path)?);
                    owners.push(StateMutation::remove_exact(old));
                }
            }
        }
        changes.extend(owners);
        Ok(count)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lock::test_support::validated_lock;
    use gat_core::lock::{Entry, Lock};

    fn scoped(path: &GatPath) -> Selection {
        Selection::from_scope_patterns(
            gat_core::lexical_path::GatSubpath::Path(path.clone()),
            vec![],
            vec![],
        )
    }

    fn including(scope: Option<GatPath>, includes: &[&str]) -> Selection {
        use gat_core::globs::GatGlobPattern;
        use gat_core::lexical_path::GatSubpath;
        Selection::from_scope_patterns(
            scope.map_or(GatSubpath::Root, GatSubpath::Path),
            includes
                .iter()
                .map(|s| GatGlobPattern::parse(s).unwrap())
                .collect(),
            vec![],
        )
    }

    #[test]
    fn only_owners_outside_the_pending_batch_need_physical_checks() {
        let temp = tempfile::tempdir().unwrap();
        let layout = crate::RepositoryLayout::at(temp.path().to_owned());
        let mut store = StateStore::open(&layout).unwrap();
        let entry = |name| Entry {
            path: GatPath::parse_canonical(name).unwrap(),
            oid: gat_core::oid::Oid::from_bytes([7; 32]),
        };
        let old = [entry("Model"), entry("note")];
        let [model, note] = [entry("model"), entry("Note")];
        let claim = |file| StateMutation::upsert(MaterializedRow::from_entry(file, None));
        store.apply_batch(&old.clone().map(claim)).unwrap();
        store
            .upsert_desired_for_test(
                &[model.clone(), note.clone()],
                crate::lock::LockShardLevels::FLAT,
            )
            .unwrap();

        let mut changes = vec![
            StateMutation::renamed(old[0].path.clone(), model.path.clone()),
            claim(model),
            claim(note.clone()),
        ];
        let names = CheckoutSpellings::new(&store, None);
        let counted = names
            .retire_aliases(&mut changes, |new, prior| -> Result<_> {
                assert_eq!(new, &note.path);
                assert_eq!(prior, &old[1].path);
                Ok(true)
            })
            .unwrap();
        assert_eq!(counted, 1);
        assert_eq!(changes.len(), 4);
        let selection = scoped(&note.path);
        let limited = CheckoutSpellings::new(&store, None).in_selection(&selection);
        let mut selected = vec![claim(note)];
        let counted = limited
            .retire_aliases(&mut selected, |_, _| -> Result<_> { Ok(true) })
            .unwrap();
        assert_eq!(counted, 0);
        assert_eq!(selected.len(), 2, "retire the alias outside the count");
        let redundant = |_: &GatPath, _: &GatPath| -> Result<bool> {
            panic!("both old names are already retired")
        };
        names.retire_aliases(&mut changes, redundant).unwrap();
        changes.reverse();
        names.retire_aliases(&mut changes, redundant).unwrap();
    }

    #[test]
    fn unicode_seek_bounds_respect_reordered_marks_and_expanding_folds() {
        for (missing, owner) in [
            ("x\u{315}0", "x\u{315}\u{300}"),
            ("é0", "é\u{323}"),
            ("Straße0", "Straße1"),
            ("模型/Å0", "模型/Å1"),
        ] {
            let bounds = SpellingBounds::from_keys(vec![spelling_literal(owner)]);
            let next = bounds.skip_prefix(missing).unwrap();
            assert!(
                missing < next.as_str() && next.as_str() <= owner,
                "{missing:?} -> {next:?}"
            );
            assert_eq!(bounds.skip_prefix(owner), None);
        }
    }

    #[test]
    fn spelling_candidates_are_independent_of_content_and_unicode_context() {
        let temp = tempfile::tempdir().unwrap();
        let layout = crate::RepositoryLayout::at(temp.path().to_owned());
        let mut store = StateStore::open(&layout).unwrap();
        let pairs = [
            ("AΣ1.bin", "aσ1.bin"),
            ("οσ", "ΟΣ"),
            ("café", "CAFE\u{301}"),
            ("Straße", "STRASSE"),
            ("K.bin", "\u{212a}.bin"),
            ("Dir/File", "dir/file"),
        ];
        let path = |name| GatPath::parse_canonical(name).unwrap();
        let desired = pairs.map(|(_, name)| Entry {
            path: path(name),
            oid: gat_core::oid::Oid::from_bytes([7; 32]),
        });
        store
            .upsert_desired_for_test(&desired, crate::lock::LockShardLevels::FLAT)
            .unwrap();

        let old = pairs.map(|(old, _)| {
            MaterializedRow::from_entry(
                Entry {
                    path: path(old),
                    oid: gat_core::oid::Oid::from_bytes([1; 32]),
                },
                None,
            )
        });
        store.upsert_rows(&old).unwrap();
        let names = CheckoutSpellings::new(&store, None);
        for (old, new) in pairs {
            assert_eq!(names.desired(&path(old)).unwrap(), [path(new)]);
        }
        assert!(names.desired(&path("退")).unwrap().is_empty());
    }

    #[test]
    fn sparse_retirements_skip_unrelated_ranges_without_skipping_folded_owners() {
        let temp = tempfile::tempdir().unwrap();
        let layout = crate::RepositoryLayout::at(temp.path().to_owned());
        let mut store = StateStore::open(&layout).unwrap();
        let path = |name: &str| GatPath::parse_canonical(name).unwrap();
        let entry = |name: &str| Entry {
            path: path(name),
            oid: gat_core::oid::Oid::from_bytes([7; 32]),
        };
        let mut desired: Vec<_> = (0..4096)
            .map(|i| entry(&format!("data/model-{i:04}.bin")))
            .collect();
        desired.extend(
            [
                "DATA/model-1030.BIN",
                "data/z/\u{212a}.bin",
                "data/CAFE\u{301}",
                "data/STRASSE",
                "aΣ",
                "οσ",
            ]
            .map(entry),
        );
        store
            .upsert_desired_for_test(&desired, crate::lock::LockShardLevels::FLAT)
            .unwrap();
        // Keep one of the differently spelled owners clean, as after a scoped sync.
        store
            .upsert_rows(&[MaterializedRow::from_entry(desired[1030].clone(), None)])
            .unwrap();
        let old = [
            "data/Model-1030.bin",
            "DATA/Model-4120.bin",
            "DATA/z/k.BIN",
            "data/café",
            "Data/Straße",
            "Aς",
            "ΟΣ",
        ];
        store
            .upsert_rows(&old.map(|name| MaterializedRow::from_entry(entry(name), None)))
            .unwrap();
        let names = CheckoutSpellings::new(&store, None);
        let before = super::super::test_support::snapshot().candidate_rows;
        for retired in old {
            let mut expected = desired
                .iter()
                .filter(|entry| spelling_key(entry.path.as_str()) == spelling_key(retired))
                .map(|entry| entry.path.clone())
                .collect::<Vec<_>>();
            expected.sort_unstable();
            assert_eq!(
                names.desired(&path(retired)).unwrap(),
                expected,
                "{retired}"
            );
        }
        let visited = super::super::test_support::snapshot().candidate_rows - before;
        assert!(visited < 1024, "{visited} rows visited");
    }

    #[test]
    fn exclusions_skip_unrelated_retirements_and_keep_cross_boundary_owners() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = crate::RepositoryLayout::at(tmp.path().to_owned());
        let mut store = StateStore::open(&repo).unwrap();
        let path = |name: &str| GatPath::parse_canonical(name).unwrap();
        let entry = |name: &str| Entry {
            path: path(name),
            oid: gat_core::oid::Oid::from_bytes([7; 32]),
        };
        let old = (0..8192)
            .map(|i| entry(&format!("datasets/gone-{i:04}")))
            .chain(["datasets/File", "datasets/Parent", "other", "DATASETS/old"].map(entry))
            .map(|entry| MaterializedRow::from_entry(entry, None))
            .collect::<Vec<_>>();
        let mut active = (0..1024)
            .map(|i| entry(&format!("datasets/current-{i:04}")))
            .chain(["DATASETS/file", "DATASETS/parent/child", "datasets/OLD"].map(entry))
            .collect::<Vec<_>>();
        store.upsert_rows(&old).unwrap();
        store
            .upsert_desired_for_test(&active, crate::lock::LockShardLevels::FLAT)
            .unwrap();
        let selection = Selection::from_scope_patterns(
            gat_core::lexical_path::GatSubpath::Root,
            vec![],
            ["datasets/**", "datasets/nested/**"]
                .map(|s| gat_core::globs::GatGlobPattern::parse(s).unwrap())
                .into(),
        );
        assert!(
            ExcludedRanges::default()
                .sparse_desired(&store.conn, None)
                .unwrap()
        );
        active.sort_unstable_by(|a, b| a.path.cmp(&b.path));
        let preview = validated_lock(&Lock { entries: active });
        for lock in [None, Some(&preview)] {
            let before = super::super::test_support::snapshot().candidate_rows;
            let names = CheckoutSpellings::new(&store, lock).in_selection(&selection);
            assert!(names.desired(&path("other")).unwrap().is_empty());
            assert_eq!(
                names.desired(&path("DATASETS/old")).unwrap(),
                [path("datasets/OLD")]
            );
            assert_eq!(
                names.previous(&path("DATASETS/file")).unwrap()[0].path(),
                &path("datasets/File")
            );
            assert_eq!(
                names.previous(&path("DATASETS/parent")).unwrap()[0].path(),
                &path("datasets/Parent")
            );
            let visited = super::super::test_support::snapshot().candidate_rows - before;
            assert!(visited < 128, "{visited} rows visited");
            assert_eq!(names.retired().unwrap().len(), 4);
        }
    }

    #[test]
    fn sharded_preview_skips_excluded_owners_in_path_order() {
        let tmp = tempfile::tempdir().unwrap();
        let layout = crate::RepositoryLayout::at(tmp.path().to_owned());
        let mut store = StateStore::open(&layout).unwrap();
        let entry = |name| Entry {
            path: GatPath::parse_canonical(name).unwrap(),
            oid: gat_core::oid::Oid::from_bytes([7; 32]),
        };
        let old = ["datasets/File", "datasets/Skip"]
            .map(|name| MaterializedRow::from_entry(entry(name), None));
        store.upsert_rows(&old).unwrap();
        // In shard order, z would exhaust the exclusion before datasets/skip.
        crate::lock::test_support::write_lock_externally(
            &layout,
            &Lock {
                entries: ["DATASETS/file", "datasets/skip", "z"].map(entry).into(),
            },
            crate::lock::LockShardLevels::new(1).unwrap(),
        )
        .unwrap();
        let lock = crate::LockStore::read_repository(&layout).unwrap();
        assert_eq!(lock.entries().next().unwrap().path.as_str(), "z");
        let selection = Selection::from_scope_patterns(
            gat_core::lexical_path::GatSubpath::Root,
            vec![],
            vec![gat_core::globs::GatGlobPattern::parse("datasets/**").unwrap()],
        );
        let names = CheckoutSpellings::new(&store, Some(&lock)).in_selection(&selection);
        assert_eq!(names.retired().unwrap().len(), 1);
        assert_eq!(
            names.previous(&entry("DATASETS/file").path).unwrap()[0].path(),
            old[0].path()
        );
    }

    #[test]
    fn scoped_lookups_seek_past_both_live_and_retired_siblings() {
        let temp = tempfile::tempdir().unwrap();
        let layout = crate::RepositoryLayout::at(temp.path().to_owned());
        let mut store = StateStore::open(&layout).unwrap();
        let path = |name: &str| GatPath::parse_canonical(name).unwrap();
        let entry = |name: &str| Entry {
            path: path(name),
            oid: gat_core::oid::Oid::from_bytes([7; 32]),
        };
        let old = (0..4096)
            .map(|i| entry(&format!("old/{i:04}")))
            .chain(["Models", "Readme"].map(entry))
            .map(|entry| MaterializedRow::from_entry(entry, None))
            .collect::<Vec<_>>();
        let current = (0..4096)
            .map(|i| entry(&format!("live/{i:04}")))
            .chain(["models/one", "README"].map(entry))
            .collect::<Vec<_>>();
        store.upsert_rows(&old).unwrap();
        store
            .upsert_desired_for_test(&current, crate::lock::LockShardLevels::FLAT)
            .unwrap();
        assert!(
            !ExcludedRanges::default()
                .sparse_desired(&store.conn, None)
                .unwrap()
        );

        let before = super::super::test_support::snapshot().candidate_rows;
        let scope = path("Readme");
        let selection = scoped(&scope);
        let names = CheckoutSpellings::new(&store, None).in_selection(&selection);
        assert_eq!(names.desired(&scope).unwrap(), [path("README")]);
        assert_eq!(names.retired().unwrap().len(), 1);
        let scope = path("models/one");
        let selection = scoped(&scope);
        let names = CheckoutSpellings::new(&store, None).in_selection(&selection);
        assert_eq!(
            names.previous(&path("models")).unwrap()[0].path(),
            &path("Models")
        );
        let visited = super::super::test_support::snapshot().candidate_rows - before;
        assert!(visited < 128, "{visited} rows visited");

        for (patterns, count) in [
            (&["Readme", "absent"][..], 1),
            (&["Readme", "old"][..], 1),
            (&["Readme", "old", "OLD/2178", "models/one"][..], 3),
            (&["Models/**", "Rea*", "Readme"][..], 2),
        ] {
            let before = super::super::test_support::snapshot().candidate_rows;
            let selection = including(None, patterns);
            let names = CheckoutSpellings::new(&store, None).in_selection(&selection);
            assert_eq!(names.retired().unwrap().len(), count);
            assert_eq!(names.desired(&path("Readme")).unwrap(), [path("README")]);
            let visited = super::super::test_support::snapshot().candidate_rows - before;
            assert!(visited < 128, "{patterns:?} visited {visited} rows");
        }
    }

    #[test]
    fn a_filtered_retirement_uses_sparse_owners_across_the_selection_boundary() {
        let tmp = tempfile::tempdir().unwrap();
        let mut store =
            StateStore::open(&crate::RepositoryLayout::at(tmp.path().to_owned())).unwrap();
        let path = |name: &str| GatPath::parse_canonical(name).unwrap();
        let entry = |name: &str| Entry {
            path: path(name),
            oid: gat_core::oid::Oid::from_bytes([7; 32]),
        };
        let old = (0..4096)
            .map(|i| entry(&format!("data/batch/frame-{i:04}")))
            .chain([entry("data/Models")])
            .map(|entry| MaterializedRow::from_entry(entry, None))
            .collect::<Vec<_>>();
        store.upsert_rows(&old).unwrap();
        let current = ["DATA/batch/FRAME-4095", "DATA/models/child"].map(entry);
        store
            .upsert_desired_for_test(&current, crate::lock::LockShardLevels::FLAT)
            .unwrap();

        for selection in [
            including(None, &["data/**/frame-4095", "data/Models"]),
            scoped(&path("data")),
        ] {
            let before = super::super::test_support::snapshot().candidate_rows;
            let names = CheckoutSpellings::new(&store, None).in_selection(&selection);
            assert_eq!(
                names.desired(&path("data/batch/frame-4095")).unwrap(),
                [current[0].path.clone()]
            );
            assert_eq!(
                names.previous(&path("DATA/models")).unwrap()[0].path(),
                &path("data/Models")
            );
            assert_eq!(names.retired().unwrap().len(), 2);
            let visited = super::super::test_support::snapshot().candidate_rows - before;
            assert!(visited < 256, "{visited} rows visited");
        }
    }

    #[test]
    fn scoped_unicode_lookups_resume_seeking_after_normalized_directories() {
        let temp = tempfile::tempdir().unwrap();
        let layout = crate::RepositoryLayout::at(temp.path().to_owned());
        let mut store = StateStore::open(&layout).unwrap();
        let entry = |name: &str| Entry {
            path: GatPath::parse_canonical(&format!("Données/Straße/{name}")).unwrap(),
            oid: gat_core::oid::Oid::from_bytes([7; 32]),
        };
        let prior = entry("Model");
        let active = entry("MODEL");
        let old = (0..4096)
            .map(|i| entry(&format!("bâtiment/{i:04}")))
            .chain([prior.clone()])
            .map(|entry| MaterializedRow::from_entry(entry, None))
            .collect::<Vec<_>>();
        let current = (0..4096)
            .map(|i| entry(&format!("models/{i:04}")))
            .chain([active.clone()])
            .collect::<Vec<_>>();
        store.upsert_rows(&old).unwrap();
        store
            .upsert_desired_for_test(&current, crate::lock::LockShardLevels::FLAT)
            .unwrap();
        let before = super::super::test_support::snapshot().candidate_rows;
        let scope = GatPath::parse_canonical("donne\u{301}es/STRASSE/model").unwrap();
        let selection = scoped(&scope);
        let names = CheckoutSpellings::new(&store, None).in_selection(&selection);
        assert_eq!(
            names.desired(&prior.path).unwrap(),
            std::slice::from_ref(&active.path)
        );
        assert_eq!(names.retired().unwrap().len(), 1);
        let selected = including(
            Some(GatPath::parse_canonical("donne\u{301}es").unwrap()),
            &["STRASSE/mod*", "unknown/**"],
        );
        let names = CheckoutSpellings::new(&store, None).in_selection(&selected);
        assert_eq!(names.desired(&prior.path).unwrap(), [active.path]);
        assert_eq!(names.retired().unwrap().len(), 1);
        let visited = super::super::test_support::snapshot().candidate_rows - before;
        assert!(visited < 128, "{visited} rows visited");
    }

    #[test]
    fn combining_marks_after_a_glob_prefix_can_change_the_folded_prefix() {
        let selected = including(None, &["café*"]);
        let bounds = SpellingBounds::new(&selected);
        // The dot below sorts before the acute accent after normalization.
        // The two complete names have the same spelling key.
        assert!(selected.matches_str("café\u{323}.bin"));
        assert!(matches!(
            bounds.classify("CAFE\u{323}\u{301}.BIN"),
            Candidate::Keep
        ));
    }

    #[test]
    fn an_obstructing_parent_only_looks_up_its_own_spellings() {
        let temp = tempfile::tempdir().unwrap();
        let layout = crate::RepositoryLayout::at(temp.path().to_owned());
        let mut store = StateStore::open(&layout).unwrap();
        let entry = |name: &str| Entry {
            path: GatPath::parse_canonical(name).unwrap(),
            oid: gat_core::oid::Oid::from_bytes([7; 32]),
        };
        let entries = (0..4096)
            .map(|i| entry(&format!("other/{i:04}")))
            .chain([entry("Model")])
            .collect::<Vec<_>>();
        store
            .upsert_desired_for_test(&entries, crate::lock::LockShardLevels::FLAT)
            .unwrap();
        let before = super::super::test_support::snapshot().candidate_rows;
        let names = CheckoutSpellings::new(&store, None);
        let parent = &entry("model").path;
        let owner = |path: &GatPath, _| path.as_str() == "Model";
        let empty = ValidatedLock::default();
        let preview = CheckoutSpellings::new(&store, Some(&empty));
        assert!(!preview.has_owner(parent, owner).unwrap());
        for _ in 0..16 {
            assert!(names.has_owner(parent, owner).unwrap());
        }
        let visited = super::super::test_support::snapshot().candidate_rows - before;
        assert!(visited < 64, "{visited} rows visited");
    }

    #[test]
    fn a_preview_finds_differently_spelled_owners_in_its_lock() {
        let temp = tempfile::tempdir().unwrap();
        let layout = crate::RepositoryLayout::at(temp.path().to_owned());
        let store = StateStore::open(&layout).unwrap();
        let path = |name: &str| GatPath::parse_canonical(name).unwrap();
        let entries = [("Model", 1), ("STRASSE", 2), ("unrelated", 3)]
            .map(|(name, byte)| Entry {
                path: path(name),
                oid: gat_core::oid::Oid::from_bytes([byte; 32]),
            })
            .to_vec();
        let lock = validated_lock(&Lock { entries });
        let preview = CheckoutSpellings::new(&store, Some(&lock));
        for (parent, owner, byte) in [("model", "Model", 1), ("straße", "STRASSE", 2)] {
            let parent = path(parent);
            let matches = |found: &GatPath, oid: gat_core::oid::Oid| {
                assert_eq!(found.as_str(), owner);
                oid == gat_core::oid::Oid::from_bytes([byte; 32])
            };
            assert!(preview.has_owner(&parent, matches).unwrap());
            assert!(!preview.has_owner(&parent, |_, _| false).unwrap());
        }
        assert!(!preview.has_owner(&path("other"), |_, _| true).unwrap());
    }

    #[test]
    fn interleaved_removals_and_owners_share_a_bounded_spelling_lookup() {
        let temp = tempfile::tempdir().unwrap();
        let layout = crate::RepositoryLayout::at(temp.path().to_owned());
        let mut store = StateStore::open(&layout).unwrap();
        let entry = |name: &str| Entry {
            path: GatPath::parse_canonical(name).unwrap(),
            oid: gat_core::oid::Oid::from_bytes([7; 32]),
        };
        let mut old = Vec::new();
        let mut current = Vec::new();
        let last = 2 * names::MEMORY_LIMIT;
        for i in 0..=last {
            old.push(entry(&format!("dir/{i:05}.OLD")));
            current.push(entry(&format!("dir/{i:05}.old")));
        }
        old.extend(["straße", "É", "retired"].map(entry));
        current.extend(["STRASSE", "E\u{301}", "added"].map(entry));
        let saved: Vec<_> = old
            .iter()
            .cloned()
            .map(|entry| MaterializedRow::from_entry(entry, None))
            .collect();
        store.upsert_rows(&saved).unwrap();
        store
            .upsert_desired_for_test(&current, crate::lock::LockShardLevels::FLAT)
            .unwrap();
        // The preview must merge the shards in path order.
        crate::lock::test_support::write_lock_externally(
            &layout,
            &Lock {
                entries: current.clone(),
            },
            crate::lock::LockShardLevels::new(1).unwrap(),
        )
        .unwrap();
        let lock = crate::LockStore::read_repository(&layout).unwrap();
        assert!(!lock.entries().map(|entry| entry.path).is_sorted());
        for preview in [None, Some(&lock)] {
            let spellings = CheckoutSpellings::new(&store, preview);
            assert!(
                spellings
                    .desired(&entry("retired").path)
                    .unwrap()
                    .is_empty()
            );
            assert!(spellings.previous(&entry("added").path).unwrap().is_empty());
            assert!(matches!(spellings.retired.get(), Some(Names::Scratch(_))));
            assert!(matches!(spellings.desired.get(), Some(Names::Scratch(_))));
            for i in [0, names::MEMORY_LIMIT, last, last + 1, last + 2] {
                let (prior, next) = (&old[i].path, &current[i].path);
                assert_eq!(
                    spellings.desired(prior).unwrap(),
                    std::slice::from_ref(next)
                );
                assert_eq!(spellings.previous(next).unwrap()[0].path(), prior);
                let mut changes = vec![StateMutation::upsert(MaterializedRow::from_entry(
                    current[i].clone(),
                    None,
                ))];
                spellings
                    .retire_aliases(&mut changes, |new, old| -> Result<_> {
                        assert_eq!((new, old), (next, prior));
                        Ok(true)
                    })
                    .unwrap();
                assert!(
                    matches!(&changes[1].0, StateMutationKind::RemoveExact(path) if path == prior)
                );
            }
            #[cfg(unix)]
            {
                let leaves = spellings.retiring_leaves("DIR", "00000.old");
                assert_eq!(leaves.len(), names::MEMORY_LIMIT);
                assert_eq!(leaves[0], "00000.old");
            }
        }
    }

    #[test]
    fn large_retirements_keep_only_possible_owners_and_obstructing_parents() {
        let temp = tempfile::tempdir().unwrap();
        let layout = crate::RepositoryLayout::at(temp.path().to_owned());
        let mut store = StateStore::open(&layout).unwrap();
        let path = |name: &str| GatPath::parse_canonical(name).unwrap();
        let entry = |name: &str| Entry {
            path: path(name),
            oid: gat_core::oid::Oid::from_bytes([7; 32]),
        };
        let old = (0..4096)
            .map(|i| entry(&format!("old/{i:04}")))
            .chain(["Models", "Readme"].map(entry))
            .map(|entry| MaterializedRow::from_entry(entry, None))
            .collect::<Vec<_>>();
        let current = ["models/one", "README"].map(entry);
        store.upsert_rows(&old).unwrap();
        store
            .upsert_desired_for_test(&current, crate::lock::LockShardLevels::FLAT)
            .unwrap();
        assert!(
            ExcludedRanges::default()
                .sparse_desired(&store.conn, None)
                .unwrap()
        );
        assert_eq!(
            store.desired_rows(DesiredQuery::all()).unwrap(),
            [current[1].clone(), current[0].clone()]
        );

        let names = CheckoutSpellings::new(&store, None);
        let before = super::super::test_support::snapshot().candidate_rows;
        assert_eq!(names.desired(&path("Readme")).unwrap(), [path("README")]);
        assert_eq!(
            names.previous(&path("models")).unwrap()[0].path(),
            &path("Models")
        );
        assert_eq!(names.retired().unwrap().len(), 2);
        let visited = super::super::test_support::snapshot().candidate_rows - before;
        assert!(visited < 64, "{visited} rows visited");

        // Density determines which side to read, even across a power of two.
        let current = (0..1025)
            .map(|i| entry(&format!("current/{i:04}")))
            .collect::<Vec<_>>();
        let more = (0..8192)
            .map(|i| MaterializedRow::from_entry(entry(&format!("other/{i:04}")), None))
            .collect::<Vec<_>>();
        store.upsert_rows(&more).unwrap();
        store
            .upsert_desired_for_test(&current, crate::lock::LockShardLevels::FLAT)
            .unwrap();
        assert!(
            ExcludedRanges::default()
                .sparse_desired(&store.conn, None)
                .unwrap()
        );
    }

    #[test]
    fn preview_recognizes_retired_names_with_a_stale_mirror() {
        let temp = tempfile::tempdir().unwrap();
        let layout = crate::RepositoryLayout::at(temp.path().to_owned());
        let mut store = StateStore::open(&layout).unwrap();
        let entry = |name| Entry {
            path: GatPath::parse_canonical(name).unwrap(),
            oid: gat_core::oid::Oid::from_bytes([7; 32]),
        };
        let old = [entry("Model"), entry("Straße"), entry("StillPresent")];
        store
            .upsert_desired_for_test(&old, crate::lock::LockShardLevels::FLAT)
            .unwrap();
        let ops = old
            .iter()
            .cloned()
            .map(|old| crate::StateMutation::upsert(MaterializedRow::from_entry(old, None)))
            .collect::<Vec<_>>();
        store.apply_batch(&ops).unwrap();
        let lock = Lock {
            entries: vec![entry("model"), entry("STRASSE"), entry("StillPresent")],
        };
        let snapshot = validated_lock(&lock);
        let preview = CheckoutSpellings::new(&store, Some(&snapshot));
        for (old, new) in old[..2].iter().zip(&lock.entries) {
            let previous = preview.previous(&new.path).unwrap();
            assert_eq!(previous.len(), 1);
            assert_eq!(previous[0].path(), &old.path);
            assert_eq!(
                preview.desired(&old.path).unwrap(),
                std::slice::from_ref(&new.path)
            );
        }
        assert!(
            preview
                .previous(&entry("stillpresent").path)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn pending_additions_do_not_hide_retirements_behind_a_dirty_scan() {
        use rusqlite::StatementStatus::{Sort, VmStep};

        let temp = tempfile::tempdir().unwrap();
        let layout = crate::RepositoryLayout::at(temp.path().to_owned());
        let store = StateStore::open(&layout).unwrap();
        let conn = &store.conn;
        conn.execute_batch(
            "WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<8192)
             INSERT INTO state(path, target_oid, desired_shard_id)
             SELECT printf('file-%05d', i), zeroblob(32), 'gat.lock' FROM n",
        )
        .unwrap();
        let mut retired = conn.prepare(RETIRED).unwrap();
        assert!(!retired.exists([""]).unwrap());
        conn.execute_batch(
            "UPDATE state SET target_oid = NULL, desired_shard_id = NULL, stored_oid = zeroblob(32)
             WHERE path = 'file-08192'",
        )
        .unwrap();
        let path: String = retired.query_row([""], |row| row.get(0)).unwrap();
        assert_eq!(path, "file-08192");
        assert_eq!(retired.get_status(Sort), 0);
        assert!(retired.get_status(VmStep) < 1000);
    }

    #[test]
    fn a_clean_checkout_only_probes_the_existing_shard_index() {
        let temp = tempfile::tempdir().unwrap();
        let layout = crate::RepositoryLayout::at(temp.path().to_owned());
        let store = StateStore::open(&layout).unwrap();
        let names = CheckoutSpellings::new(&store, None);
        assert!(names.retired().unwrap().is_empty());
        assert!(names.desired.get().is_none());
        let plan: String = store
            .conn
            .query_row(&format!("EXPLAIN QUERY PLAN {RETIRED}"), [""], |row| {
                row.get(3)
            })
            .unwrap();
        assert!(
            plan.contains("SEARCH") && plan.contains("state_by_desired_shard"),
            "{plan}"
        );
    }
}
