//! `str_enum!` with `#[sea_orm(..)]` (feature `sea-orm`): the column values are the declared
//! values, and the column refuses any other string.

use sea_orm::Iterable;
use sea_orm::entity::prelude::*;
use sea_orm::sea_query::{ColumnType, StringLen};

str_enum! {
    #[sea_orm(rs_type = "String", db_type = "String(StringLen::N(16))")]
    /// Test-only stored kind.
    pub(crate) enum Kind {
        /// An image.
        Image => "image",
        /// Hyphenated value.
        LivePhoto => "live-photo",
        /// Unicode value.
        Rocket => "🚀",
    }
}

#[test]
fn the_column_value_is_the_declared_value_and_reads_back() {
    let all: Vec<Kind> = Kind::iter().collect();
    assert_eq!(
        all,
        Kind::ALL,
        "EnumIter lists the variants in declaration order"
    );
    for kind in Kind::ALL.iter().copied() {
        assert_eq!(kind.to_value(), kind.as_str());
        assert_eq!(Kind::try_from_value(&kind.as_str().to_owned()), Ok(kind));
    }
}

#[test]
fn the_column_refuses_any_other_string() {
    for refused in ["", "Image", "image ", "live_photo", "video"] {
        assert!(
            Kind::try_from_value(&refused.to_owned()).is_err(),
            "{refused:?}"
        );
    }
}

#[test]
fn the_column_is_declared_as_the_caller_wrote_it() {
    assert_eq!(
        Kind::db_type().get_column_type(),
        &ColumnType::String(StringLen::N(16))
    );
    assert_eq!(Kind::name().to_string(), "Kind");
}

#[test]
fn the_rest_of_str_enum_is_unchanged() {
    assert_eq!("live-photo".parse::<Kind>(), Ok(Kind::LivePhoto));
    assert_eq!(Kind::Rocket.to_string(), "🚀");
    assert_eq!(
        serde_json::to_value(Kind::Image).unwrap(),
        serde_json::json!("image")
    );
    assert!("video".parse::<Kind>().is_err());
}

/// The same column written by hand, as the products write it today.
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
fn the_column_is_the_hand_written_one() {
    assert_eq!(Kind::db_type(), HandWritten::db_type());
    let generated: Vec<String> = Kind::iter().map(|kind| kind.to_value()).collect();
    let hand_written: Vec<String> = HandWritten::iter().map(|kind| kind.to_value()).collect();
    assert_eq!(generated, hand_written);
}
