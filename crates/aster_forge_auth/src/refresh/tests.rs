//! The refresh decision's DEBUG event and the redacting `Debug` of the client evidence (#294).

use aster_forge_logging::Level;
use aster_forge_logging::test_support::CapturedLogs;

use super::*;
use crate::SessionVersion;

const NOW: i64 = 1_800_000_000;

fn client() -> ClientContext {
    ClientContext {
        ip_address: Some("198.51.100.77".into()),
        user_agent: Some("canary-agent/1.0".into()),
    }
}

fn session() -> RefreshSession {
    RefreshSession {
        subject: "5f0c3b1e-8a2d-4c7e-9b1f-2d3e4f5a6b7c".parse().unwrap(),
        session_id: SessionId::new("canary-session").unwrap(),
        current_refresh_jti: RefreshJti::new("canary-current").unwrap(),
        previous_refresh_jti: Some(RefreshJti::new("canary-previous").unwrap()),
        last_seen_at: NOW,
        refresh_expires_at: NOW + 600,
        revoked: false,
        client: client(),
    }
}

fn request(jti: &str) -> RefreshRotationRequest {
    let session = session();
    RefreshRotationRequest {
        subject: session.subject,
        session_id: session.session_id,
        session_version: SessionVersion::new(1),
        restriction: Restriction::None,
        current_refresh_jti: RefreshJti::new(jti).unwrap(),
        current_refresh_valid_until: i128::from(NOW + 600),
        next_refresh_jti: RefreshJti::new("canary-next").unwrap(),
        next_refresh_expires_at: NOW + 600,
        client: client(),
        now: NOW,
        policy: RefreshPolicy::Strict,
    }
}

#[test]
fn each_classification_is_one_debug_event_without_identifiers() {
    let logs = CapturedLogs::new();
    let session = session();
    let decisions = logs.capture(|| {
        [
            classify_refresh(&request("canary-current"), Some(&session)),
            classify_refresh(&request("canary-previous"), Some(&session)),
            classify_refresh(&request("canary-current"), None),
        ]
    });
    assert_eq!(
        decisions,
        [
            RefreshDecision::Rotate,
            RefreshDecision::Reject(RefreshRejection::ReuseDetected),
            RefreshDecision::Reject(RefreshRejection::Unavailable),
        ]
    );

    let events = logs.events();
    let fields: Vec<_> = events
        .iter()
        .map(|event| {
            assert_eq!(event.level, Level::Debug);
            assert_eq!(event.message, "refresh classified");
            (event.field("decision"), event.field("rejection"))
        })
        .collect();
    assert_eq!(
        fields,
        [
            (Some("rotate"), None),
            (Some("reject"), Some("reuse_detected")),
            (Some("reject"), Some("unavailable")),
        ]
    );
    let text = logs.text();
    assert!(!text.contains("canary"), "{text}");
    assert!(!text.contains("198.51.100.77"), "{text}");
    assert!(!text.contains("5f0c3b1e"), "{text}");
}

#[test]
fn every_rejection_has_a_distinct_name() {
    let names = [
        RefreshRejection::Unavailable,
        RefreshRejection::Expired,
        RefreshRejection::AccountDisabled,
        RefreshRejection::Restricted,
        RefreshRejection::Stale,
        RefreshRejection::ReuseDetected,
    ]
    .map(RefreshRejection::as_str);
    let unique: std::collections::BTreeSet<_> = names.iter().collect();
    assert_eq!(unique.len(), names.len());
}

#[test]
fn client_context_debug_shows_only_presence() {
    let debug = format!("{:?}", client());
    assert!(!debug.contains("198.51.100.77"), "{debug}");
    assert!(!debug.contains("canary"), "{debug}");
    assert_eq!(
        debug,
        "ClientContext { ip_address: Some(\"<redacted>\"), user_agent: Some(\"<redacted>\") }"
    );
    assert_eq!(
        format!("{:?}", ClientContext::default()),
        "ClientContext { ip_address: None, user_agent: None }"
    );
}
