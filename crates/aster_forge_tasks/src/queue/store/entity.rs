//! The `SeaORM` entities of `aster_forge_tasks` and `aster_forge_task_lanes`: current state,
//! crate-private. Products use [`super::TaskStore`] through the queue; the migration entries
//! carry the frozen DDL.

pub(crate) mod lane;
pub(crate) mod task;
