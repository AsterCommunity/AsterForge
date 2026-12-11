//! `Sensitive` never prints its value.
#![expect(clippy::indexing_slicing, reason = "test code: a panic fails the test")]

use crate::Sensitive;
use crate::test_support::CapturedLogs;

#[derive(Debug)]
struct Credentials {
    #[expect(dead_code, reason = "only printed through the derived Debug")]
    user_id: i64,
    #[expect(dead_code, reason = "only printed through the derived Debug")]
    password: Sensitive<String>,
}

/// `Debug` redacts, alone and inside a derived `Debug`; `expose` and `into_inner` reach the
/// value.
#[test]
fn debug_redacts_and_accessors_reach_the_value() {
    let secret = Sensitive::new("hunter2".to_owned());
    assert_eq!(format!("{secret:?}"), "<redacted>");
    assert_eq!(format!("{secret:#?}"), "<redacted>");
    let credentials = Credentials {
        user_id: 7,
        password: secret.clone(),
    };
    let printed = format!("{credentials:?}");
    assert!(!printed.contains("hunter2"), "{printed}");
    assert!(printed.contains("user_id: 7"), "{printed}");
    assert_eq!(secret.expose(), "hunter2");
    assert_eq!(Sensitive::from(3_u8).into_inner(), 3);
    assert_eq!(secret.into_inner(), "hunter2");
}

/// `?value` in an event or span prints `<redacted>`, at TRACE too.
#[test]
fn debug_fields_are_redacted_in_events_and_spans() {
    let logs = CapturedLogs::new();
    let api_key = Sensitive::new("tok_live_123");
    logs.capture(|| {
        let span = crate::span!(TRACE, "provider_call", ?api_key);
        let _entered = span.enter();
        crate::trace!(?api_key, "calling provider");
    });
    let text = logs.text();
    assert!(!text.contains("tok_live_123"), "{text}");
    assert_eq!(logs.events()[0].field("api_key"), Some("<redacted>"));
    assert_eq!(
        logs.events()[0].spans[0].fields,
        [("api_key", "<redacted>".to_owned())]
    );
}
