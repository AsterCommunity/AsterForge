use super::CredentialedUrl;
use crate::UtilsError;
use crate::url::UrlProblem;

const USER: &str = "raw-user@example.com";
const PASSWORD: &str = "raw#[]{}%2Fsecret";

fn credentials() -> CredentialedUrl {
    CredentialedUrl::Credentials {
        base_url: " postgres://db.internal:5432/app ".to_owned(),
        username: Some(USER.to_owned()),
        password: Some(PASSWORD.to_owned()),
    }
}

/// The raw and percent-encoded forms of the secrets, none of which may leak.
fn secrets() -> [&'static str; 4] {
    [USER, PASSWORD, "raw-user%40example.com", "raw%23%5B%5D"]
}

#[test]
fn resolve_percent_encodes_raw_credentials_and_trims() {
    assert_eq!(
        credentials().resolve("database.url").unwrap(),
        "postgres://raw-user%40example.com:raw%23%5B%5D%7B%7D%252Fsecret@db.internal:5432/app"
    );
    assert_eq!(
        CredentialedUrl::from("  redis://cache:6379/0\n")
            .resolve("cache.endpoint")
            .unwrap(),
        "redis://cache:6379/0"
    );
}

/// A blank URL (the `Default`, or whitespace in either variant) never resolves: the error names
/// the configuration key, so startup refuses it with something to fix.
#[test]
fn a_blank_url_is_refused_naming_the_field() {
    for blank in [
        CredentialedUrl::default(),
        CredentialedUrl::from("   "),
        CredentialedUrl::Credentials {
            base_url: " ".to_owned(),
            username: None,
            password: Some(PASSWORD.to_owned()),
        },
    ] {
        assert!(blank.is_blank());
        let error = blank.resolve("cache.endpoint").unwrap_err();
        assert!(
            matches!(
                error,
                UtilsError::InvalidUrl {
                    field: "cache.endpoint",
                    problem: UrlProblem::Empty
                }
            ),
            "{error:?}"
        );
        assert!(error.to_string().contains("cache.endpoint"), "{error}");
    }
    assert!(!credentials().is_blank());
}

/// Neither `Debug` nor a refused combination's error shows a credential, raw or encoded.
#[test]
fn debug_and_errors_never_show_credentials() {
    let complete = CredentialedUrl::from(format!("postgres://{USER}:{PASSWORD}@db/app"));
    let debug = format!("{:?} {:?}", credentials(), complete);
    assert_eq!(
        debug,
        "CredentialedUrl::Credentials(<redacted>) CredentialedUrl::Url(<redacted>)"
    );
    // A base URL that already has userinfo is refused; the error says so without the values.
    let refused = CredentialedUrl::Credentials {
        base_url: format!("postgres://{USER}@db/app"),
        username: Some(USER.to_owned()),
        password: Some(PASSWORD.to_owned()),
    }
    .resolve("database.url")
    .unwrap_err();
    let shown = format!("{refused} {refused:?}");
    for secret in secrets() {
        assert!(!debug.contains(secret), "{debug}");
        assert!(!shown.contains(secret), "{shown}");
    }
}

#[test]
fn as_url_is_the_complete_url_only() {
    assert_eq!(
        CredentialedUrl::from("sqlite::memory:").as_url(),
        Some("sqlite::memory:")
    );
    // The complete URL may carry credentials: `as_url` is documented as connection-only, and
    // `Debug` still hides it.
    let complete = CredentialedUrl::from(format!("postgres://{USER}:{PASSWORD}@db/app"));
    assert_eq!(
        complete.as_url(),
        Some(format!("postgres://{USER}:{PASSWORD}@db/app").as_str())
    );
    assert_eq!(format!("{complete:?}"), "CredentialedUrl::Url(<redacted>)");
    assert_eq!(credentials().as_url(), None);
}

/// The configuration shape: a string or an inline table; serialization keeps the base URL and
/// drops the credentials (as `DatabaseUrl`, `CacheEndpoint` and `ConfigSyncEndpoint` did).
#[cfg(feature = "serde")]
#[test]
fn serde_reads_both_forms_and_never_writes_credentials() {
    let table: CredentialedUrl = serde_json::from_str(&format!(
        r#"{{"base_url":"postgres://db.internal:5432/app","username":"{USER}","password":"raw#[]{{}}%2Fsecret"}}"#
    ))
    .unwrap();
    assert_eq!(
        table,
        CredentialedUrl::Credentials {
            base_url: "postgres://db.internal:5432/app".to_owned(),
            username: Some(USER.to_owned()),
            password: Some(PASSWORD.to_owned()),
        }
    );
    let string: CredentialedUrl = serde_json::from_str(r#""redis://cache:6379/0""#).unwrap();
    assert_eq!(string, CredentialedUrl::from("redis://cache:6379/0"));
    let password_only: CredentialedUrl =
        serde_json::from_str(r#"{"base_url":"redis://cache:6379/0","password":"p"}"#).unwrap();
    assert!(matches!(
        password_only,
        CredentialedUrl::Credentials {
            username: None,
            password: Some(_),
            ..
        }
    ));

    let written = serde_json::to_string(&table).unwrap();
    assert_eq!(written, r#"{"base_url":"postgres://db.internal:5432/app"}"#);
    for secret in secrets() {
        assert!(!written.contains(secret), "{written}");
    }
}

/// A misspelled or unknown key in the credentials table is refused naming the key, never a
/// value: `pasword` would otherwise leave the password out and connect without one (#626).
#[cfg(feature = "serde")]
#[test]
fn an_unknown_credentials_key_is_refused_naming_the_key() {
    #[derive(serde::Deserialize, Debug)]
    struct Section {
        #[expect(dead_code, reason = "only the error matters")]
        url: CredentialedUrl,
    }

    let error = serde_json::from_str::<CredentialedUrl>(
        r#"{"base_url":"postgres://db.internal/app","username":"app","pasword":"hunter2"}"#,
    )
    .unwrap_err()
    .to_string();
    assert!(error.contains("unknown field `pasword`"), "{error}");
    assert!(error.contains("`password`"), "{error}");
    assert!(!error.contains("hunter2"), "{error}");
    assert!(!error.contains("did not match any variant"), "{error}");

    // Inside a configuration section the same refusal applies.
    let error = serde_json::from_str::<Section>(
        r#"{"url":{"base_url":"postgres://db/app","pasword":"hunter2"}}"#,
    )
    .unwrap_err()
    .to_string();
    assert!(error.contains("pasword"), "{error}");
    assert!(!error.contains("hunter2"), "{error}");

    let missing = serde_json::from_str::<CredentialedUrl>(r#"{"password":"hunter2"}"#)
        .unwrap_err()
        .to_string();
    assert!(missing.contains("missing field `base_url`"), "{missing}");
    assert!(!missing.contains("hunter2"), "{missing}");
    let wrong_type = serde_json::from_str::<CredentialedUrl>("42")
        .unwrap_err()
        .to_string();
    assert!(
        wrong_type.contains("a URL string, or a table"),
        "{wrong_type}"
    );
}

/// The serialization contract, exactly: the `Credentials` form writes its base URL and never
/// its username or password; the `Url` form writes the string as given, credentials included,
/// because that is the operator's text (redacting it would make a round trip drop them).
#[cfg(feature = "serde")]
#[test]
fn a_url_serializes_as_written_and_credentials_never() {
    let url = CredentialedUrl::from("postgres://user:pass@db.internal/app");
    assert_eq!(
        serde_json::to_string(&url).unwrap(),
        r#""postgres://user:pass@db.internal/app""#
    );
    let written = serde_json::to_string(&credentials()).unwrap();
    assert_eq!(
        written,
        r#"{"base_url":" postgres://db.internal:5432/app "}"#
    );
}
