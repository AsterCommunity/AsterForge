//! `aster_forge_scheduled_task_events`: the edges of each scheduled task's run status and its
//! runs that did work, append-only.

use sea_orm::entity::prelude::*;

/// `SeaORM` model for `aster_forge_scheduled_task_events`.
#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
#[sea_orm(table_name = "aster_forge_scheduled_task_events")]
pub(crate) struct Model {
    /// The event id: events are listed by it, newest first.
    #[sea_orm(primary_key)]
    pub(crate) id: i64,
    /// The task's product namespace.
    #[sea_orm(column_type = "String(StringLen::N(128))")]
    pub(crate) namespace: String,
    /// The task's name.
    #[sea_orm(column_type = "String(StringLen::N(62))")]
    pub(crate) task_name: String,
    /// `worked`, `degraded`, `failed` or `recovered`.
    #[sea_orm(column_type = "String(StringLen::N(16))")]
    pub(crate) event: String,
    /// When the run started.
    pub(crate) started_at: DateTimeUtc,
    /// When the run finished.
    pub(crate) finished_at: DateTimeUtc,
    /// What a `worked` run did.
    #[sea_orm(column_type = "String(StringLen::N(512))")]
    pub(crate) summary: Option<String>,
    /// A `degraded` or `failed` run's stable code.
    #[sea_orm(column_type = "String(StringLen::N(64))")]
    pub(crate) error_code: Option<String>,
    /// A `degraded` or `failed` run's operator text.
    #[sea_orm(column_type = "String(StringLen::N(512))")]
    pub(crate) error: Option<String>,
    /// How many runs a `recovered` failure run lasted.
    pub(crate) failures: Option<i32>,
}

/// `SeaORM` relation marker; the entity defines no relations.
#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub(crate) enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
