//! [`TablePlan`]: the rows of one table, folded page by page into what `check` and `fill` need.
//! Pure, so the decision is tested without a database.

use aster_forge_validation::name_key::{FoldedName, NameKey};

/// One row as read.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct StoredRow {
    pub(super) id: i64,
    pub(super) name: Option<String>,
    pub(super) scope: Vec<Option<i64>>,
    /// The stored key, when the key column was read.
    pub(super) key: Option<Vec<u8>>,
}

/// The key one row gets.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct KeyWrite {
    pub(super) id: i64,
    pub(super) key: Option<NameKey>,
}

/// Rows of one table that share a key within one scope, by id.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct Group {
    pub(super) scope: Vec<i64>,
    pub(super) ids: Vec<i64>,
}

/// One row that can conflict: it has a name and no `NULL` scope value. Its scope values sit in
/// [`TablePlan::scopes`] from `scope_at`, so a row costs no allocation of its own.
#[derive(Clone, Copy, Debug)]
struct Entry {
    key: NameKey,
    id: i64,
    scope_at: usize,
}

/// Whether a pass reads the stored key column too: the fill does (its plan collects the keys
/// that differ), the check does not (the column may not exist yet).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum StoredKeys {
    Read,
    Skipped,
}

/// What the rows of one table add up to. Keeps per row only its key, id and scope values, about
/// `32 + 8 × scope` bytes, never its name: the names of the rows in a group are read afterwards.
#[derive(Debug)]
pub(super) struct TablePlan {
    scope_len: usize,
    stored_keys: StoredKeys,
    scopes: Vec<i64>,
    entries: Vec<Entry>,
    writes: Vec<KeyWrite>,
}

impl TablePlan {
    /// A plan for rows with `scope_len` scope values; with [`StoredKeys::Read`], it also collects
    /// the keys that differ from the stored ones.
    pub(super) const fn new(scope_len: usize, stored_keys: StoredKeys) -> Self {
        Self {
            scope_len,
            stored_keys,
            scopes: Vec::new(),
            entries: Vec::new(),
            writes: Vec::new(),
        }
    }

    /// Adds one row.
    pub(super) fn add(&mut self, row: &StoredRow) {
        let key = row.name.as_deref().map(|name| FoldedName::new(name).key());
        if let Some(key) = key
            && row.scope.iter().all(Option::is_some)
        {
            let scope_at = self.scopes.len();
            self.scopes.extend(row.scope.iter().flatten());
            self.entries.push(Entry {
                key,
                id: row.id,
                scope_at,
            });
        }
        let stored = row.key.as_deref();
        if self.stored_keys == StoredKeys::Read
            && stored != key.as_ref().map(|key| key.as_bytes().as_slice())
        {
            self.writes.push(KeyWrite { id: row.id, key });
        }
    }

    /// Every group of two or more rows sharing a key within a scope, ordered by their lowest id
    /// (ids ascending within a group), and the writes.
    pub(super) fn finish(mut self) -> (Vec<Group>, Vec<KeyWrite>) {
        let (scopes, scope_len) = (&self.scopes, self.scope_len);
        let scope_of = |entry: &Entry| {
            scopes
                .get(entry.scope_at..)
                .and_then(|rest| rest.get(..scope_len))
                .unwrap_or_default()
        };
        self.entries.sort_unstable_by(|left, right| {
            scope_of(left)
                .cmp(scope_of(right))
                .then(left.key.cmp(&right.key))
                .then(left.id.cmp(&right.id))
        });
        let mut groups: Vec<Group> = self
            .entries
            .chunk_by(|left, right| left.key == right.key && scope_of(left) == scope_of(right))
            .filter(|run| run.len() > 1)
            .map(|run| Group {
                scope: run
                    .first()
                    .map(|entry| scope_of(entry).to_vec())
                    .unwrap_or_default(),
                ids: run.iter().map(|entry| entry.id).collect(),
            })
            .collect();
        groups.sort_unstable_by_key(|group| group.ids.first().copied());
        (groups, self.writes)
    }
}
