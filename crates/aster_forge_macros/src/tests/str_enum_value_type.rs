//! A `str_enum!` type as a sea-orm column through sea-orm's `DeriveValueType` with
//! `value_type = "String"` (#524): it stores each value exactly as the `DeriveActiveEnum` form the
//! products write today, and refuses any other string.

use sea_orm::Value;
use sea_orm::entity::prelude::*;
use sea_orm::sea_query::{ColumnType, StringLen, ValueType};

str_enum! {
    /// Test-only stored kind.
    #[derive(DeriveValueType)]
    #[sea_orm(value_type = "String", column_type = "String(StringLen::N(16))")]
    pub(crate) enum Kind {
        /// An image.
        Image => "image",
        /// Hyphenated value.
        LivePhoto => "live-photo",
        /// Unicode value.
        Rocket => "🚀",
    }
}

/// The same column in the form the products write today.
#[derive(Clone, Copy, Debug, PartialEq, Eq, EnumIter, DeriveActiveEnum)]
#[sea_orm(rs_type = "String", db_type = "String(StringLen::N(16))")]
enum HandWritten {
    #[sea_orm(string_value = "image")]
    Image,
    #[sea_orm(string_value = "live-photo")]
    LivePhoto,
    #[sea_orm(string_value = "🚀")]
    Rocket,
}

#[test]
fn every_value_is_stored_as_the_active_enum_form_stores_it() {
    let pairs = [
        (Kind::Image, HandWritten::Image),
        (Kind::LivePhoto, HandWritten::LivePhoto),
        (Kind::Rocket, HandWritten::Rocket),
    ];
    assert_eq!(pairs.len(), Kind::ALL.len());
    for (kind, hand_written) in pairs {
        let stored = Value::from(kind);
        assert_eq!(stored, Value::from(hand_written), "{kind:?}");
        assert_eq!(stored, Value::from(kind.as_str().to_owned()));
        assert_eq!(
            <Kind as ValueType>::try_from(stored.clone()).ok(),
            Some(kind)
        );
        assert_eq!(
            <HandWritten as ValueType>::try_from(stored).ok(),
            Some(hand_written)
        );
    }
}

#[test]
fn the_column_type_is_the_active_enum_forms() {
    assert_eq!(
        <Kind as ValueType>::column_type(),
        ColumnType::String(StringLen::N(16))
    );
    assert_eq!(
        &<Kind as ValueType>::column_type(),
        HandWritten::db_type().get_column_type()
    );
}

#[test]
fn any_other_stored_string_is_refused() {
    for refused in ["", "Image", "image ", "live_photo", "video"] {
        assert!(
            <Kind as ValueType>::try_from(Value::from(refused.to_owned())).is_err(),
            "{refused:?}"
        );
    }
}
