//! Derived columns: the values of the columns legacy rows lack, in SQL or computed.

use std::collections::BTreeSet;

use sea_orm_migration::prelude::*;
use sea_orm_migration::sea_orm::{ConnectionTrait, DatabaseBackend, QueryResult};

use crate::legacy::name::ColumnName;

use super::sql::{equal_to, quote};
use super::{DerivedValue, LegacyImport};

impl LegacyImport {
    /// The legacy columns [`DerivedValue::Column`]s read and no plain column copies.
    pub(super) fn derived_sources(&self) -> impl Iterator<Item = &'static str> {
        self.derived
            .iter()
            .filter_map(|derived| match derived.value {
                DerivedValue::Column { from } => Some(from),
                DerivedValue::PrefixedText { .. } | DerivedValue::ComputedBytes { .. } => None,
            })
    }

    /// How the target column `column` is derived in SQL, when it is a [`DerivedValue::Column`] or
    /// [`DerivedValue::PrefixedText`] column (`None` for a plain or computed column). The names
    /// are compared as `ColumnName`s, as the backend compares column names.
    pub(super) fn derived_in_sql(
        &self,
        backend: DatabaseBackend,
        column: &str,
    ) -> Option<DerivedValue> {
        let column = ColumnName::compared(backend, column);
        let derived = self
            .derived
            .iter()
            .find(|derived| ColumnName::compared(backend, derived.column) == column)?;
        match derived.value {
            DerivedValue::Column { .. } | DerivedValue::PrefixedText { .. } => Some(derived.value),
            DerivedValue::ComputedBytes { .. } => None,
        }
    }

    /// The value of a key `column` (primary or unique) for the source row `s`: derived from it
    /// for a [`DerivedValue::Column`] or [`DerivedValue::PrefixedText`] column, which the legacy
    /// table lacks, read from it otherwise.
    pub(super) fn source_value(&self, backend: DatabaseBackend, column: &str) -> String {
        self.derived_in_sql(backend, column).map_or_else(
            || format!("s.{}", quote(backend, column)),
            |value| derived_value(backend, value),
        )
    }

    /// `t.<column>` equals its value derived from `s`, when `column` is a [`DerivedValue::Column`]
    /// or [`DerivedValue::PrefixedText`] column (`None` otherwise: a plain or computed column).
    pub(super) fn derived_match(
        &self,
        backend: DatabaseBackend,
        column: &str,
        null_safe: bool,
    ) -> Option<String> {
        let value = self.derived_in_sql(backend, column)?;
        Some(equal_to(
            backend,
            &format!("t.{}", quote(backend, column)),
            &derived_value(backend, value),
            null_safe,
        ))
    }

    /// The [`DerivedValue::ComputedBytes`] values of every legacy row not yet in the target, by
    /// primary key, computed before anything is written.
    pub(super) async fn compute_values<C: ConnectionTrait>(
        &self,
        db: &C,
        backend: DatabaseBackend,
    ) -> Result<Vec<ComputedRow>, DbErr> {
        let computed: Vec<(&'static str, &'static [&'static str], ComputeBytes)> = self
            .derived
            .iter()
            .filter_map(|derived| match derived.value {
                DerivedValue::ComputedBytes { from, compute } => {
                    Some((derived.column, from, compute))
                }
                DerivedValue::Column { .. } | DerivedValue::PrefixedText { .. } => None,
            })
            .collect();
        if computed.is_empty() {
            return Ok(Vec::new());
        }
        let [key] = self.key else {
            return Err(DbErr::Custom(format!(
                "importing {}: computed columns need a primary key of one integer column",
                self.target
            )));
        };
        // Not a name comparison: each computation reads its columns by the label it names, so
        // every spelling is selected (only exact repeats are merged), even where the backend
        // resolves two spellings to one column.
        let read: BTreeSet<&str> = computed
            .iter()
            .flat_map(|(_, from, _)| from.iter().copied())
            .collect();
        // The key is read as the target names it, from its legacy column when it is derived.
        let key_value = self.source_value(backend, key);
        let select = read
            .iter()
            .map(|column| format!("s.{}", quote(backend, column)))
            .chain([format!("{key_value} AS {}", quote(backend, key))])
            .collect::<Vec<_>>()
            .join(", ");
        #[expect(
            clippy::wildcard_enum_match_arm,
            reason = "`DatabaseBackend` is `#[non_exhaustive]`: the backends not named take the arm a backend sea-orm adds later takes, which `match_same_arms` keeps from being listed twice"
        )]
        let from = match backend {
            DatabaseBackend::Postgres => "$1",
            _ => "?",
        };
        let sql = format!(
            "SELECT {select} FROM {source} s \
             WHERE {key_value} >= {from} \
             AND NOT EXISTS (SELECT 1 FROM {target} t WHERE {key_match}) \
             ORDER BY {key_value} LIMIT {COMPUTE_BATCH_ROWS}",
            source = quote(backend, &self.legacy_table),
            target = quote(backend, self.target),
            key_match = self.key_match(backend),
        );
        // In key order, a batch at a time: only the computed values stay in memory, never the
        // legacy rows (mail payloads can be large).
        // The first batch starts at `i64::MIN` inclusive (a row keyed `i64::MIN` is read too); each
        // later one just after the last key read.
        let mut computed_rows = Vec::new();
        let mut from = i64::MIN;
        loop {
            let rows = db
                .query_all_raw(crate::forge::statement(backend, &sql, vec![from.into()]))
                .await?;
            let mut last = None;
            for row in &rows {
                let id: i64 = row.try_get("", key)?;
                let values = computed
                    .iter()
                    .map(|(column, _, compute)| Ok((*column, compute(row)?)))
                    .collect::<Result<Vec<_>, DbErr>>()?;
                computed_rows.push(ComputedRow { id, values });
                last = Some(id);
            }
            match last.and_then(|last| last.checked_add(1)) {
                Some(next) if rows.len() == COMPUTE_BATCH_ROWS => from = next,
                _ => return Ok(computed_rows),
            }
        }
    }

    /// Stores the values [`Self::compute_values`] computed into the rows just inserted. Returns
    /// how many rows didn't take them (`0` on success).
    pub(super) async fn store_computed<C: ConnectionTrait>(
        &self,
        db: &C,
        computed: Vec<ComputedRow>,
    ) -> Result<u64, DbErr> {
        let [key] = self.key else {
            return Ok(0);
        };
        let mut unfilled = 0;
        for ComputedRow { id, values } in computed {
            #[expect(
                clippy::disallowed_methods,
                reason = "migration time, one writer: one imported row by its key per statement"
            )]
            let mut update = Query::update();
            update.table(Alias::new(self.target));
            for (column, bytes) in values {
                update.value(Alias::new(column), bytes);
            }
            update.and_where(Expr::col(Alias::new(*key)).eq(id));
            if db.execute(&update).await?.rows_affected() != 1 {
                unfilled = u64::saturating_add(unfilled, 1);
            }
        }
        Ok(unfilled)
    }
}

/// Legacy rows read per statement while computing [`DerivedValue::ComputedBytes`] values.
pub(super) const COMPUTE_BATCH_ROWS: usize = 500;

/// A [`DerivedValue::ComputedBytes`] function.
pub(super) type ComputeBytes = fn(&QueryResult) -> Result<Vec<u8>, DbErr>;

/// The [`DerivedValue::ComputedBytes`] values of one row to insert.
pub(super) struct ComputedRow {
    /// The row's primary key.
    id: i64,
    /// Each computed column and its value.
    values: Vec<(&'static str, Vec<u8>)>,
}

/// The SQL value of a derived column over the source row `s`. A computed column gets empty bytes
/// in the insert, replaced inside the same transaction.
pub(super) fn derived_value(backend: DatabaseBackend, value: DerivedValue) -> String {
    match (value, backend) {
        (DerivedValue::Column { from }, _) => format!("s.{}", quote(backend, from)),
        (DerivedValue::PrefixedText { prefix, from }, DatabaseBackend::MySql) => {
            format!("CONCAT('{prefix}', s.{})", quote(backend, from))
        }
        (DerivedValue::PrefixedText { prefix, from }, _) => {
            format!("'{prefix}' || CAST(s.{} AS TEXT)", quote(backend, from))
        }
        (DerivedValue::ComputedBytes { .. }, DatabaseBackend::Postgres) => "''::bytea".to_owned(),
        (DerivedValue::ComputedBytes { .. }, _) => "X''".to_owned(),
    }
}
