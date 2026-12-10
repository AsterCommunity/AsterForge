//! The `sea-orm` value traits: a [`NameKey`] is an entity field of column type `Binary(16)`
//! (`binary(16)` on `MySQL`, `bytea` on `PostgreSQL`, `blob(16)` on `SQLite`), written as bytes
//! and read back only when exactly 16 bytes long.

use sea_orm::sea_query::{ArrayType, ColumnType, Nullable, ValueType, ValueTypeErr};
use sea_orm::{
    ActiveValue, ColIdx, DbErr, IntoActiveValue, QueryResult, TryGetError, TryGetable, Value,
};

use super::NameKey;

impl From<NameKey> for Value {
    fn from(key: NameKey) -> Self {
        Self::Bytes(Some(key.0.to_vec()))
    }
}

impl TryGetable for NameKey {
    fn try_get_by<I: ColIdx>(res: &QueryResult, index: I) -> Result<Self, TryGetError> {
        let bytes = Vec::<u8>::try_get_by(res, index)?;
        Self::from_stored(&bytes).ok_or_else(|| {
            TryGetError::DbErr(DbErr::Type(
                "a stored name key is not 16 bytes long".to_owned(),
            ))
        })
    }
}

impl ValueType for NameKey {
    #[expect(
        clippy::wildcard_enum_match_arm,
        reason = "`sea_orm::Value`'s variants follow the sea-query features a product's build \
                  unifies, so no list compiles in every build; every value but bytes is refused"
    )]
    fn try_from(value: Value) -> Result<Self, ValueTypeErr> {
        match value {
            Value::Bytes(Some(bytes)) => Self::from_stored(&bytes).ok_or(ValueTypeErr),
            _ => Err(ValueTypeErr),
        }
    }

    fn type_name() -> String {
        "NameKey".to_owned()
    }

    fn array_type() -> ArrayType {
        ArrayType::Bytes
    }

    fn column_type() -> ColumnType {
        // NameKey::LEN, as the column's declared length.
        ColumnType::Binary(16)
    }
}

impl Nullable for NameKey {
    fn null() -> Value {
        Value::Bytes(None)
    }
}

impl IntoActiveValue<Self> for NameKey {
    fn into_active_value(self) -> ActiveValue<Self> {
        ActiveValue::Set(self)
    }
}
