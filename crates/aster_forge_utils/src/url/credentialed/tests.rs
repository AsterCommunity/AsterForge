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
