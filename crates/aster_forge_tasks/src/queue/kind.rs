//! What a product's task kind stores: its wire name, its steps, its payload and its output
//! (#695). A kind is declared once and enqueued, listed and decoded through it before any handler
//! runs it.

use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::TaskStepSpec;

/// The longest kind or lane name, in bytes: the width of the task table's `kind` column.
const NAME_MAX_BYTES: usize = 64;

/// A task kind's wire value, stored in every task row of the kind: one or more segments joined
/// by `.`, each lowercase ASCII letters, digits and `_` starting with a letter, at most 64 bytes in
/// all. A product's kinds are one segment (`texture_preview_generate`); a Forge domain's are
/// reverse-DNS (`com.astercosm.forge.auth.account_purge`), so they never collide with a product's.
/// Checked when the constant is built, so a bad name does not compile:
///
/// ```compile_fail,E0080
/// const BAD: aster_forge_tasks::TaskKindName = aster_forge_tasks::TaskKindName::new("Bad-Name");
/// ```
///
/// ```compile_fail,E0080
/// const BAD: aster_forge_tasks::TaskKindName = aster_forge_tasks::TaskKindName::new("com..forge");
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct TaskKindName(&'static str);

impl TaskKindName {
    /// The kind named `name` (see the type for the rule; a constant that breaks it does not
    /// compile).
    ///
    /// # Panics
    ///
    /// When `name` breaks the rule: at compile time for a constant, which is how kinds are
    /// declared ([`TaskKind::KIND`]).
    #[must_use]
    pub const fn new(name: &'static str) -> Self {
        assert!(
            is_kind_name(name),
            "a task kind name is segments joined by '.', each lowercase ASCII, digits and '_' starting with a letter, at most 64 bytes"
        );
        Self(name)
    }

    /// The wire value.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        self.0
    }
}

/// A dispatch lane's name: the lane row a claim locks and the unit its quotas count in, with the
/// same rule as [`TaskKindName`].
///
/// ```compile_fail,E0080
/// const BAD: aster_forge_tasks::TaskLaneName = aster_forge_tasks::TaskLaneName::new("");
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct TaskLaneName(&'static str);

impl TaskLaneName {
    /// The lane named `name` (a constant that breaks the rule does not compile).
    ///
    /// # Panics
    ///
    /// When `name` breaks the rule: at compile time for a constant, which is how lanes are
    /// declared.
    #[must_use]
    pub const fn new(name: &'static str) -> Self {
        assert!(
            is_wire_name(name),
            "a task lane name is lowercase ASCII, digits and '_', starting with a letter, at most 64 bytes"
        );
        Self(name)
    }

    /// The lane of the queue kinds Forge domains ship in their task sets (account purge after a
    /// deletion, #706). A product that registers such a set declares this lane with its limits
    /// like any of its own (`TaskLaneSettings`); a handler of a lane the consumers did not
    /// declare is refused when they start (`TaskCoreError::LaneUndeclared`).
    pub const MAINTENANCE: Self = Self::new("maintenance");

    /// The wire value.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        self.0
    }
}

/// Whether `name` is a kind name: at most [`NAME_MAX_BYTES`], one or more segments joined by `.`,
/// each a lowercase ASCII letter first, then lowercase ASCII letters, digits and `_`.
const fn is_kind_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    if bytes.len() > NAME_MAX_BYTES {
        return false;
    }
    let mut rest = bytes;
    // At a segment's first byte: a letter, never a `.` or the end.
    let mut segment_start = true;
    while let Some((byte, tail)) = rest.split_first() {
        let fits = if segment_start {
            byte.is_ascii_lowercase()
        } else {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || *byte == b'_' || *byte == b'.'
        };
        if !fits {
            return false;
        }
        segment_start = *byte == b'.';
        rest = tail;
    }
    !segment_start
}

/// Whether `name` is a wire name: non-empty, at most [`NAME_MAX_BYTES`], a lowercase ASCII letter
/// first, then lowercase ASCII letters, digits and `_`.
const fn is_wire_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    if bytes.len() > NAME_MAX_BYTES {
        return false;
    }
    let Some((first, mut rest)) = bytes.split_first() else {
        return false;
    };
    if !first.is_ascii_lowercase() {
        return false;
    }
    while let Some((byte, tail)) = rest.split_first() {
        if !(byte.is_ascii_lowercase() || byte.is_ascii_digit() || *byte == b'_') {
            return false;
        }
        rest = tail;
    }
    true
}

/// What a task kind stores: enough to enqueue, list and decode its tasks, before (and apart from)
/// any handler that runs them. Products implement it once per kind:
///
/// ```
/// use aster_forge_tasks::{TaskKind, TaskKindName};
///
/// struct TexturePreview;
/// impl TaskKind for TexturePreview {
///     const KIND: TaskKindName = TaskKindName::new("texture_preview_generate");
///     type Payload = String;
///     type Output = u64;
/// }
/// ```
pub trait TaskKind: Send + Sync + 'static {
    /// The kind's wire value, stored in its rows.
    const KIND: TaskKindName;
    /// The steps a task of the kind starts with (none by default).
    const STEPS: &'static [TaskStepSpec] = &[];
    /// What a task of the kind is asked to do, stored as JSON.
    type Payload: Serialize + DeserializeOwned + Send + Sync + 'static;
    /// What a finished task of the kind produced, stored as JSON.
    type Output: Serialize + DeserializeOwned + Send + Sync + 'static;
}

#[cfg(test)]
mod tests;
