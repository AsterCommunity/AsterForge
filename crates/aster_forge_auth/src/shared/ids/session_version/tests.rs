use super::SessionVersion;
use crate::AuthError;

/// Runs in every feature set: the type needs no `accounts`.
#[test]
fn versions_advance_and_never_wrap() {
    assert_eq!(
        SessionVersion::new(7)
            .next()
            .map(SessionVersion::value)
            .ok(),
        Some(8)
    );
    assert_eq!(
        SessionVersion::new(u64::MAX - 1).next().ok(),
        Some(SessionVersion::new(u64::MAX))
    );
    assert!(matches!(
        SessionVersion::new(u64::MAX).next(),
        Err(AuthError::InvalidPolicy)
    ));
}

#[test]
fn versions_serialize_as_a_plain_number() {
    let version = SessionVersion::new(7);
    assert_eq!(serde_json::to_string(&version).unwrap(), "7");
    assert_eq!(
        serde_json::from_str::<SessionVersion>("7").unwrap(),
        version
    );
    assert!(serde_json::from_str::<SessionVersion>("-1").is_err());
}
