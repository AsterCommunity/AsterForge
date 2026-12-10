//! The database section's validation through the config contract.

use aster_forge_db::{DatabaseConfigInput, DatabaseUrl};

use crate::{ConfigCoreError, ValidatableConfig};

/// The database crate's own refusal: the source of the `database` section error.
fn message(input: &DatabaseConfigInput) -> String {
    match ValidatableConfig::validate(input) {
        Err(ConfigCoreError::InvalidSection {
            section: "database",
            source,
        }) => {
            assert!(
                source
                    .downcast_ref::<aster_forge_db::DbConfigProblem>()
                    .is_some()
            );
            source.to_string()
        }
        other => panic!("expected an invalid database section, got {other:?}"),
    }
}

fn with_url(url: DatabaseUrl) -> DatabaseConfigInput {
    DatabaseConfigInput {
        url: Some(url),
        ..DatabaseConfigInput::default()
    }
}

/// The database crate's rules, each reported as an invalid value: an empty URL, credentials that
/// do not combine with the base URL, and a zero pool.
#[test]
fn the_database_rules_are_invalid_values() {
    assert!(message(&with_url(DatabaseUrl::from(" "))).contains("the database URL is empty"));
    assert!(
        message(&with_url(DatabaseUrl::credentials(
            "not a url",
            Some("user".to_owned()),
            Some("secret-password".to_owned()),
        )))
        .contains("the database base URL cannot take the credentials")
    );
    let zero_pool = DatabaseConfigInput {
        pool_size: 0,
        ..DatabaseConfigInput::default()
    };
    assert!(message(&zero_pool).contains("pool_size"));
}

/// A section without a URL (the product supplies it), a complete one and an absent optional one
/// pass.
#[test]
fn valid_and_absent_sections_pass() {
    ValidatableConfig::validate(&DatabaseConfigInput::default()).expect("no URL yet");
    ValidatableConfig::validate(&with_url(DatabaseUrl::from("sqlite::memory:"))).expect("valid");
    ValidatableConfig::validate(&None::<DatabaseConfigInput>).expect("absent");
}

/// Neither the section error nor its source carries the credentials.
#[test]
fn credentials_stay_out_of_the_message() {
    let input = with_url(DatabaseUrl::credentials(
        "not a url",
        Some("private-user".to_owned()),
        Some("private-password".to_owned()),
    ));
    let error = ValidatableConfig::validate(&input).unwrap_err();
    assert_eq!(error.to_string(), "invalid database configuration");
    for text in [message(&input), format!("{error:?}")] {
        assert!(
            !text.contains("private-user") && !text.contains("private-password"),
            "{text}"
        );
    }
}
