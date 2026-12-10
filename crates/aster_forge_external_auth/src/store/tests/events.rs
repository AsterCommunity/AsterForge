//! The DEBUG decision events of the flow and identity stores (#294), on `SQLite`: the provider,
//! the account and the outcome, never a state, a flow token, a binding, a nonce, a verifier, a
//! URI, a subject, an email or a display name.

use std::num::NonZeroU32;

use aster_forge_auth::stage::{Flow, Identity};
use aster_forge_auth::{AccountId, AuthConnection};
use aster_forge_db::transaction::with_transaction;
use aster_forge_logging::Level;
use aster_forge_logging::test_support::{CapturedEvent, CapturedLogs};

use super::super::flows::{
    BrowserBinding, FlowHash, FlowLifetime, NewLoginFlow, PendingIdentity, StateHash,
};
use super::super::identities::link::{NewIdentity, ProfileSnapshot};
use crate::store::{ExternalAuthStoreError, IdentityNamespace, IdentitySubject, ProviderId};
use crate::testing::{Backend, SecondsClock, accounts_of, hold, stores};

const T0: i64 = 1_800_000_000;
const GITHUB: ProviderId = ProviderId::new(1);
const ALICE: AccountId = AccountId::new(7);

type Outcome<T> = Result<T, ExternalAuthStoreError>;

fn named<'a>(events: &'a [CapturedEvent], message: &str) -> Vec<&'a CapturedEvent> {
    events
        .iter()
        .filter(|event| event.message == message)
        .inspect(|event| assert_eq!(event.level, Level::Debug))
        .collect()
}

fn fields<'a>(event: &'a CapturedEvent, names: &[&str]) -> Vec<Option<&'a str>> {
    names.iter().map(|name| event.field(name)).collect()
}

/// Starts a login flow of [`GITHUB`] that carries canary values in every secret column.
async fn start_login(
    db: &sea_orm::DatabaseConnection,
    flows: &super::super::flows::ExternalAuthFlowStore,
    state: &StateHash,
    binding: &BrowserBinding,
    lifetime: FlowLifetime,
) {
    with_transaction(&AuthConnection::new(db), async |auth| -> Outcome<_> {
        flows
            .insert_login_in(
                &auth.advance::<Flow>(),
                NewLoginFlow {
                    state,
                    binding,
                    provider: GITHUB,
                    nonce: Some("canary-nonce"),
                    pkce_verifier: Some("canary-verifier"),
                    redirect_uri: "https://canary.example.com/callback",
                    return_path: "/canary",
                },
                lifetime,
            )
            .await
    })
    .await
    .expect("start");
}

#[tokio::test]
async fn flow_decisions_are_debug_events_without_flow_secrets() {
    let (database, db) = Backend::Sqlite.open().await;
    let clock = SecondsClock::at(T0);
    let (_, flows) = stores(&db, clock.clone()).await;
    let lifetime = FlowLifetime::from_secs(300).expect("lifetime");
    let state = StateHash::of("canary-state");
    let binding = BrowserBinding::of("canary-browser");
    let namespace = IdentityNamespace::new("https://github.com").expect("namespace");
    let subject = IdentitySubject::new("canary-subject").expect("subject");
    let logs = CapturedLogs::new();

    logs.capture_future(async {
        start_login(&db, &flows, &state, &binding, lifetime).await;
        let origin = with_transaction(&AuthConnection::new(&db), async |auth| -> Outcome<_> {
            flows
                .consume_login_in(&auth.advance::<Flow>(), &state, &binding)
                .await
        })
        .await
        .expect("consume")
        .expect("live");
        // A second callback finds the flow consumed.
        with_transaction(&AuthConnection::new(&db), async |auth| -> Outcome<_> {
            flows
                .consume_login_in(&auth.advance::<Flow>(), &state, &binding)
                .await
        })
        .await
        .expect("consume again");
        let flow = FlowHash::of("canary-flow");
        with_transaction(&AuthConnection::new(&db), async |auth| -> Outcome<_> {
            flows
                .insert_pending_in(
                    &auth.advance::<Flow>(),
                    &origin,
                    &flow,
                    PendingIdentity {
                        namespace: &namespace,
                        subject: &subject,
                        provider_email: Some("canary@example.com"),
                        display_name: Some("Canary Person"),
                        preferred_username: Some("canary-user"),
                        claim_id: None,
                    },
                    lifetime,
                )
                .await
        })
        .await
        .expect("pending");
        with_transaction(&AuthConnection::new(&db), async |auth| -> Outcome<_> {
            flows
                .consume_pending_in(&auth.advance::<Flow>(), &flow, &binding)
                .await
        })
        .await
        .expect("consume pending")
        .expect("live");

        clock.set(T0 + 3_600);
        flows
            .delete_expired(NonZeroU32::new(10).expect("limit"))
            .await
            .expect("delete");
    })
    .await;

    let events = logs.events();
    let flow_steps: Vec<_> = named(&events, "external auth flow step finished")
        .into_iter()
        .map(|event| fields(event, &["operation", "provider_id", "outcome"]))
        .collect();
    assert_eq!(
        flow_steps,
        [
            [Some("insert_login"), Some("1"), Some("started")],
            [Some("consume_login"), Some("1"), Some("consumed")],
            [Some("consume_login"), Some("1"), Some("closed")],
            [Some("insert_pending"), Some("1"), Some("started")],
            [Some("consume_pending"), Some("1"), Some("consumed")],
        ]
    );
    let deleted = named(&events, "expired external auth flows deleted");
    assert_eq!(
        fields(deleted[0], &["deleted", "limit"]),
        [Some("2"), Some("10")]
    );
    let text = logs.text();
    assert!(!text.to_ascii_lowercase().contains("canary"), "{text}");
    db.close().await.expect("close");
    database.cleanup().await;
}

#[tokio::test]
async fn identity_decisions_are_debug_events_without_personal_data() {
    let (database, db) = Backend::Sqlite.open().await;
    let (identities, _) = stores(&db, SecondsClock::at(T0)).await;
    let accounts = accounts_of(&db).await;
    let namespace = IdentityNamespace::new("https://github.com").expect("namespace");
    let subject = IdentitySubject::new("canary-subject").expect("subject");
    let logs = CapturedLogs::new();

    logs.capture_future(async {
        let linked = with_transaction(&AuthConnection::new(&db), async |auth| -> Outcome<_> {
            identities
                .link_in(
                    hold(&accounts, auth, ALICE)
                        .await
                        .advance::<Identity>()
                        .auth(),
                    NewIdentity {
                        provider: GITHUB,
                        namespace: &namespace,
                        subject: &subject,
                        profile: ProfileSnapshot {
                            email: Some("canary@example.com"),
                            display_name: Some("Canary Person"),
                        },
                    },
                )
                .await
        })
        .await
        .expect("link");
        let super::super::identities::link::LinkOutcome::Linked(identity) = linked else {
            panic!("linked");
        };
        let signed_in = with_transaction(&AuthConnection::new(&db), async |auth| -> Outcome<_> {
            identities
                .sign_in_in(
                    &auth.advance::<Identity>(),
                    &identity,
                    ProviderId::new(2),
                    ProfileSnapshot {
                        email: None,
                        display_name: None,
                    },
                )
                .await
        })
        .await
        .expect("sign in");
        assert_eq!(signed_in.as_str(), "provider_mismatch");
        let unlinked = with_transaction(&AuthConnection::new(&db), async |auth| -> Outcome<_> {
            identities
                .unlink_in(
                    hold(&accounts, auth, ALICE)
                        .await
                        .advance::<Identity>()
                        .auth(),
                    identity.id,
                )
                .await
        })
        .await
        .expect("unlink");
        assert!(unlinked);
    })
    .await;

    let events = logs.events();
    let link = named(&events, "external identity link decided");
    assert_eq!(
        fields(link[0], &["provider_id", "account_id", "outcome"]),
        [Some("1"), Some("7"), Some("linked")]
    );
    let sign_in = named(&events, "external identity sign-in decided");
    assert_eq!(
        fields(sign_in[0], &["provider_id", "account_id", "outcome"]),
        [Some("2"), Some("7"), Some("provider_mismatch")]
    );
    let unlink = named(&events, "external identity unlink decided");
    assert_eq!(
        fields(unlink[0], &["account_id", "outcome"]),
        [Some("7"), Some("unlinked")]
    );
    let text = logs.text();
    assert!(!text.to_ascii_lowercase().contains("canary"), "{text}");
    db.close().await.expect("close");
    database.cleanup().await;
}

#[test]
fn identities_hide_the_subject_and_snapshots_in_debug() {
    let subject = IdentitySubject::new("canary-subject").expect("subject");
    assert_eq!(format!("{subject:?}"), "IdentitySubject(<redacted>)");
}
