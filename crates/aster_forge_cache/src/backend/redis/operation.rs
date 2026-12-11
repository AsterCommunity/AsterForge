//! The Redis operations of the cache, and the command-error edge of each (#294 P3).

use aster_forge_logging::FailureEdge;

/// A Redis operation of the cache: its `operation` log field and metrics label, and the key of
/// its command-error edge.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum RedisOperation {
    HealthCheck,
    Get,
    Take,
    Set,
    SetIfAbsent,
    Increment,
    GcraAcquire,
    /// GCRA's deferred checks (`INFO server`, `INFO memory`), rerun once Redis answers.
    GcraCheck,
    Delete,
    DeleteMany,
    GroupLookup,
    GroupFill,
    GroupDelete,
}

impl RedisOperation {
    /// One past the last variant: the variants are numbered from zero in declaration order.
    const COUNT: usize = Self::GroupDelete as usize + 1;

    pub(super) const fn as_str(self) -> &'static str {
        match self {
            Self::HealthCheck => "health_check",
            Self::Get => "get",
            Self::Take => "take",
            Self::Set => "set",
            Self::SetIfAbsent => "set_if_absent",
            Self::Increment => "increment",
            Self::GcraAcquire => "gcra_acquire",
            Self::GcraCheck => "gcra_check",
            Self::Delete => "delete",
            Self::DeleteMany => "delete_many",
            Self::GroupLookup => "group_lookup",
            Self::GroupFill => "group_fill",
            Self::GroupDelete => "group_delete",
        }
    }
}

/// One [`FailureEdge`] per operation for Redis command errors (WRONGTYPE, NOPERM, OOM, a script
/// error). A command error leaves the fallback circuit closed, so the circuit's own edge does not
/// cover it; it repeats per request, and usually per operation (an out-of-memory Redis refuses
/// writes and still serves reads), so each operation warns once per run and logs its recovery.
#[derive(Debug, Default)]
pub(super) struct CommandErrorEdges([FailureEdge; RedisOperation::COUNT]);

impl CommandErrorEdges {
    #[expect(
        clippy::indexing_slicing,
        reason = "`COUNT` is one past the last variant, numbered from zero, so every operation indexes the array"
    )]
    pub(super) fn of(&self, operation: RedisOperation) -> &FailureEdge {
        &self.0[operation as usize]
    }
}

#[cfg(test)]
mod tests;
