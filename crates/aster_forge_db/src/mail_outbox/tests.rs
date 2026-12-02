use std::sync::{
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering},
};
use std::time::Duration as StdDuration;

use chrono::{DateTime, Duration as ChronoDuration, TimeZone, Utc};

use sea_orm::{ActiveModelTrait, ConnectionTrait, Database, DatabaseConnection, EntityTrait, Set};

use super::store::{ActiveModel, Entity, Model};
use super::{MailOutboxClaimFence, MailOutboxCreate, MailOutboxDbStore, enqueue_mail_in};
use crate::interleave::Scenario;
use crate::schema::mail_outbox as names;
use crate::{DbError, SchemaGap};
use aster_forge_mail::{
    DEFAULT_ERROR_MAX_LEN, MAIL_SEND_DELAY_MAX, MailOutboxClaim, MailOutboxDispatchConfig,
    MailOutboxDispatchContext, MailOutboxRetryPolicy, MailOutboxStatus, MailSendPolicy,
    MailSupersede, MailSupersedeKey, MailTemplateCode, StoredMailPayload,
};
use aster_forge_metrics::{DbMetricsRecorder, DbQueryMetric, MailOutboxEvent, MetricsRecorder};
use aster_forge_utils::correlation::CorrelationId;

const DELAY: StdDuration = StdDuration::from_mins(1);

/// A claim outcome without its fence, for assertions.
#[derive(Debug, PartialEq, Eq)]
enum Kind {
    Claimed,
    Skipped,
    Superseded,
}

fn kind(claim: &MailOutboxClaim<MailOutboxClaimFence>) -> Kind {
    match claim {
        MailOutboxClaim::Claimed(_) => Kind::Claimed,
        MailOutboxClaim::Skipped => Kind::Skipped,
        MailOutboxClaim::Superseded => Kind::Superseded,
    }
}

fn t0() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 6, 26, 1, 0, 0).unwrap()
}

async fn memory_db() -> DatabaseConnection {
    Database::connect("sqlite::memory:")
        .await
        .expect("sqlite memory database should connect")
}

/// Current schema: the entity, plus the supersede index the queries rely on.
async fn sqlite_store() -> MailOutboxDbStore {
    let db = memory_db().await;
    crate::schema::create_test_table(
        &db,
        Entity,
        &[(
            names::SUPERSEDE_INDEX,
            &[names::SUPERSEDE_KEY, names::ID],
            false,
        )],
    )
    .await;
    MailOutboxDbStore::new(db)
}

fn request(now: DateTime<Utc>) -> MailOutboxCreate {
    MailOutboxCreate::new(
        MailTemplateCode::LoginEmailCode,
        "operator@example.com".to_string(),
        Some("Operator".to_string()),
        StoredMailPayload::from("{\"code\":\"123456\"}".to_string()),
        now,
    )
}

fn superseding(now: DateTime<Utc>, to: &str) -> MailOutboxCreate {
    MailOutboxCreate {
        to_address: to.to_string(),
        ..request(now)
    }
    .with_policy(MailSendPolicy::superseding(DELAY).expect("delay within the cap"))
}

async fn row(store: &MailOutboxDbStore, id: i64) -> Model {
    Entity::find_by_id(id)
        .one(store.db())
        .await
        .expect("row should query")
        .expect("row should exist")
}

fn config() -> MailOutboxDispatchConfig {
    MailOutboxDispatchConfig::new(
        20,
        60,
        4,
        MailOutboxRetryPolicy::new(3, DEFAULT_ERROR_MAX_LEN),
    )
}

/// Dispatches one pass that succeeds for every row and returns the delivered row ids.
async fn dispatch_ok(store: &MailOutboxDbStore) -> (aster_forge_mail::DispatchStats, Vec<i64>) {
    let delivered = Arc::new(Mutex::new(Vec::new()));
    let sink = delivered.clone();
    let stats = store
        .dispatch_due(
            &config(),
            move |row| {
                let sink = sink.clone();
                async move {
                    sink.lock().unwrap().push(row.id);
                    Ok::<_, DbError>("subject".to_string())
                }
            },
            |_, _, _| async {},
            |_, _, _| async {},
        )
        .await
        .expect("dispatch should succeed");
    let delivered = delivered.lock().unwrap().clone();
    (stats, delivered)
}

#[test]
fn the_entity_uses_the_schema_names() {
    crate::schema::assert_entity_names(Entity, names::TABLE, names::COLUMNS);
}

#[tokio::test]
async fn immediate_enqueue_is_due_now_without_key_and_keeps_correlation_id() {
    let store = sqlite_store().await;
    let correlation = CorrelationId::parse("req-42").unwrap();
    let enqueued = store
        .enqueue(request(t0()).with_correlation_id(Some(correlation.clone())))
        .await
        .expect("enqueue");

    assert_eq!(enqueued.superseded, 0);
    assert!(!enqueued.superseded_older());
    let stored = row(&store, enqueued.row.id).await;
    assert_eq!(stored.status, MailOutboxStatus::Pending);
    assert_eq!(stored.next_attempt_at, t0());
    assert_eq!(stored.supersede_key, None);
    assert_eq!(stored.correlation_id.as_deref(), Some("req-42"));
    assert_eq!(store.count_active().await.unwrap(), 1);
}

#[tokio::test]
async fn delay_is_honoured_exactly_at_the_boundary() {
    let store = sqlite_store().await;
    let enqueued = store
        .enqueue(request(t0()).with_policy(
            MailSendPolicy::new(DELAY, MailSupersede::Never).expect("delay within the cap"),
        ))
        .await
        .unwrap();
    let due = t0() + ChronoDuration::seconds(60);
    assert_eq!(enqueued.row.next_attempt_at, due);
    let stale = t0() - ChronoDuration::minutes(5);

    let before = store
        .list_claimable(due - ChronoDuration::microseconds(1), stale, 10)
        .await
        .unwrap();
    assert!(before.is_empty(), "one microsecond before the delay");
    assert_eq!(store.list_claimable(due, stale, 10).await.unwrap().len(), 1);
    assert_eq!(
        store
            .list_claimable(due + ChronoDuration::seconds(1), stale, 10)
            .await
            .unwrap()
            .len(),
        1
    );
    // A claim attempted before the delay is fenced out as well.
    assert_eq!(
        kind(
            &store
                .claim(
                    enqueued.row.id,
                    due - ChronoDuration::microseconds(1),
                    stale
                )
                .await
                .unwrap()
        ),
        Kind::Skipped
    );
    assert_eq!(
        kind(&store.claim(enqueued.row.id, due, stale).await.unwrap()),
        Kind::Claimed
    );
}

#[tokio::test]
async fn delay_cap_is_inclusive_and_zero_is_immediate() {
    let store = sqlite_store().await;
    let at_cap = store
        .enqueue(request(t0()).with_policy(
            MailSendPolicy::superseding(MAIL_SEND_DELAY_MAX).expect("delay within the cap"),
        ))
        .await
        .expect("the maximum delay is accepted");
    assert_eq!(at_cap.row.next_attempt_at, t0() + ChronoDuration::days(1));
    // A delay above the cap cannot be expressed: the policy constructor refuses it.
    assert_eq!(
        MailSendPolicy::superseding(MAIL_SEND_DELAY_MAX + StdDuration::from_nanos(1)),
        Err(aster_forge_mail::MailSendDelayTooLong)
    );

    let zero = store
        .enqueue(
            MailOutboxCreate {
                to_address: "zero@example.com".to_string(),
                ..request(t0())
            }
            .with_policy(
                MailSendPolicy::superseding(StdDuration::ZERO).expect("delay within the cap"),
            ),
        )
        .await
        .unwrap();
    assert_eq!(zero.row.next_attempt_at, t0());
}

#[tokio::test]
async fn invalid_create_values_are_rejected() {
    let store = sqlite_store().await;
    let error = store
        .enqueue(MailOutboxCreate {
            to_address: " ".to_string(),
            ..request(t0())
        })
        .await
        .expect_err("blank recipient should be rejected");
    assert!(error.to_string().contains("must not be empty"));

    // A superseding policy needs a valid address to derive its key.
    let error = store
        .enqueue(superseding(t0(), "not-an-address"))
        .await
        .expect_err("invalid superseding recipient");
    assert!(
        error.to_string().contains("not a valid email address"),
        "{error}"
    );
    assert_eq!(store.count_active().await.unwrap(), 0);
}

#[tokio::test]
async fn newer_mail_supersedes_pending_and_inherits_the_earlier_due_time() {
    let store = sqlite_store().await;
    let first = store
        .enqueue(
            superseding(t0(), "alice@example.com")
                .with_correlation_id(Some(CorrelationId::parse("req-1").unwrap())),
        )
        .await
        .unwrap();
    let second = store
        .enqueue(
            superseding(t0() + ChronoDuration::seconds(10), "  Alice@Example.COM ")
                .with_correlation_id(Some(CorrelationId::parse("req-2").unwrap())),
        )
        .await
        .unwrap();

    assert_eq!(second.superseded, 1);
    let old = row(&store, first.row.id).await;
    assert_eq!(old.status, MailOutboxStatus::Superseded);
    assert_eq!(old.payload_json.as_ref(), StoredMailPayload::CLEARED_JSON);
    assert_eq!(old.correlation_id.as_deref(), Some("req-1"));
    // The burst is bounded by the first request: due at t0 + 60s, not t0 + 70s.
    assert_eq!(
        second.row.next_attempt_at,
        t0() + ChronoDuration::seconds(60)
    );
    assert_eq!(second.row.correlation_id.as_deref(), Some("req-2"));
    assert_eq!(
        second.row.supersede_key.as_deref(),
        Some(
            MailSupersedeKey::new("login_email_code", "alice@example.com")
                .unwrap()
                .as_str()
        )
    );
    assert_eq!(store.count_active().await.unwrap(), 1);
}

#[tokio::test]
async fn a_stream_of_requests_cannot_postpone_the_mail_past_the_first_delay() {
    let store = sqlite_store().await;
    let mut last = None;
    for step in 0..10 {
        let now = t0() + ChronoDuration::seconds(step * 50);
        let enqueued = store
            .enqueue(superseding(now, "alice@example.com"))
            .await
            .unwrap();
        // Rows that already became due are still pending; the newest inherits "due now".
        let expected = std::cmp::max(t0() + ChronoDuration::seconds(60), now);
        assert_eq!(
            enqueued.row.next_attempt_at,
            std::cmp::min(expected, now + ChronoDuration::seconds(60))
        );
        last = Some(enqueued.row.id);
    }
    assert_eq!(store.count_active().await.unwrap(), 1);
    let pending = store
        .list_claimable(t0() + ChronoDuration::hours(1), t0(), 10)
        .await
        .unwrap();
    assert_eq!(
        pending.iter().map(|row| row.id).collect::<Vec<_>>(),
        vec![last.unwrap()]
    );
}

#[tokio::test]
async fn supersession_is_isolated_by_template_recipient_and_policy() {
    let store = sqlite_store().await;
    let base = store
        .enqueue(superseding(t0(), "alice@example.com"))
        .await
        .unwrap();
    let other_template = store
        .enqueue(MailOutboxCreate {
            template_code: MailTemplateCode::PasswordReset,
            ..superseding(t0(), "alice@example.com")
        })
        .await
        .unwrap();
    let other_recipient = store
        .enqueue(superseding(t0(), "bob@example.com"))
        .await
        .unwrap();
    // A non-superseding row neither supersedes nor is superseded.
    let plain = store
        .enqueue(MailOutboxCreate {
            to_address: "alice@example.com".to_string(),
            ..request(t0())
        })
        .await
        .unwrap();
    assert_eq!(other_template.superseded, 0);
    assert_eq!(other_recipient.superseded, 0);
    assert_eq!(plain.superseded, 0);

    let newer = store
        .enqueue(superseding(t0(), "alice@example.com"))
        .await
        .unwrap();
    assert_eq!(newer.superseded, 1);
    assert_eq!(
        row(&store, base.row.id).await.status,
        MailOutboxStatus::Superseded
    );
    for untouched in [other_template.row.id, other_recipient.row.id, plain.row.id] {
        assert_eq!(
            row(&store, untouched).await.status,
            MailOutboxStatus::Pending
        );
    }
}

#[tokio::test]
async fn only_unclaimed_rows_are_superseded() {
    let store = sqlite_store().await;
    let key = MailSupersedeKey::new("login_email_code", "alice@example.com")
        .unwrap()
        .into_string();
    let mut ids = Vec::new();
    for status in [
        MailOutboxStatus::Pending,
        MailOutboxStatus::Retry,
        MailOutboxStatus::Processing,
        MailOutboxStatus::Sent,
        MailOutboxStatus::Failed,
        MailOutboxStatus::Superseded,
    ] {
        let enqueued = store
            .enqueue(MailOutboxCreate {
                to_address: "alice@example.com".to_string(),
                ..request(t0())
            })
            .await
            .unwrap();
        // Give every row the key and pin the state the superseding enqueue will find.
        ActiveModel {
            id: Set(enqueued.row.id),
            status: Set(status),
            supersede_key: Set(Some(key.clone())),
            ..Default::default()
        }
        .update(store.db())
        .await
        .unwrap();
        ids.push((enqueued.row.id, status));
    }
    let newer = store
        .enqueue(superseding(t0(), "alice@example.com"))
        .await
        .unwrap();
    assert_eq!(newer.superseded, 2, "pending and retry only");
    for (id, status) in ids {
        let expected = match status {
            MailOutboxStatus::Pending | MailOutboxStatus::Retry => MailOutboxStatus::Superseded,
            other => other,
        };
        assert_eq!(row(&store, id).await.status, expected, "{status:?}");
    }
}

#[tokio::test]
async fn enqueue_runs_in_the_caller_transaction_and_rolls_back_with_it() {
    let store = sqlite_store().await;
    let first = store
        .enqueue(superseding(t0(), "alice@example.com"))
        .await
        .unwrap();
    let result = crate::transaction::with_transaction(store.db(), async |txn| {
        let enqueued = enqueue_mail_in(txn, superseding(t0(), "alice@example.com")).await?;
        assert_eq!(enqueued.superseded, 1);
        Err::<(), _>(DbError::non_retryable("product failure after enqueue"))
    })
    .await;
    assert!(result.is_err());
    assert_eq!(
        row(&store, first.row.id).await.status,
        MailOutboxStatus::Pending
    );
    assert_eq!(store.count_active().await.unwrap(), 1);
}

/// Two rows for one key that could not see each other at enqueue (simulated by inserting the
/// older one without supersession): the dispatcher re-check sends only the newest.
#[tokio::test]
async fn dispatcher_supersedes_an_older_sibling_it_lists() {
    let store = sqlite_store().await;
    let older = store
        .enqueue(superseding(t0(), "alice@example.com"))
        .await
        .unwrap();
    let newer = store
        .enqueue(superseding(t0(), "alice@example.com"))
        .await
        .unwrap();
    // Undo the enqueue-time supersession to model a concurrent commit.
    ActiveModel {
        id: Set(older.row.id),
        status: Set(MailOutboxStatus::Pending),
        ..Default::default()
    }
    .update(store.db())
    .await
    .unwrap();

    let (stats, delivered) = dispatch_ok(&store).await;
    assert_eq!(delivered, vec![newer.row.id]);
    assert_eq!(stats.superseded, 1);
    assert_eq!(stats.sent, 1);
    assert_eq!(
        row(&store, older.row.id).await.status,
        MailOutboxStatus::Superseded
    );
}

/// A processing row whose claim went stale never recorded a send, and a newer row with its key
/// replaces it: reclaiming it would deliver outdated mail (an old code after the new one), so it
/// is superseded. A fresh (non-stale) processing row is in flight and is left alone.
#[tokio::test]
async fn stale_processing_row_with_a_newer_sibling_is_superseded_not_reclaimed() {
    let store = sqlite_store().await;
    let older = store
        .enqueue(superseding(t0(), "alice@example.com"))
        .await
        .unwrap();
    let stale = t0() - ChronoDuration::minutes(5);
    let MailOutboxClaim::Claimed(lost) = store
        .claim(older.row.id, t0() + ChronoDuration::minutes(1), stale)
        .await
        .unwrap()
    else {
        panic!("the older row is claimed, then its instance crashes before SMTP");
    };
    let newer = store
        .enqueue(superseding(
            t0() + ChronoDuration::minutes(2),
            "alice@example.com",
        ))
        .await
        .unwrap();
    assert_eq!(
        newer.superseded, 0,
        "a processing row is not superseded at enqueue"
    );
    assert_eq!(
        row(&store, older.row.id).await.status,
        MailOutboxStatus::Processing
    );

    // While the claim is fresh, the row is in flight and is not touched.
    let fresh = t0() + ChronoDuration::minutes(3);
    assert_eq!(
        kind(
            &store
                .claim(older.row.id, fresh, fresh - ChronoDuration::minutes(5))
                .await
                .unwrap()
        ),
        Kind::Skipped
    );
    assert_eq!(
        row(&store, older.row.id).await.status,
        MailOutboxStatus::Processing
    );

    // Once stale, it is superseded, not reclaimed, and the lost claim can no longer finish it.
    let later = t0() + ChronoDuration::minutes(30);
    assert_eq!(
        kind(
            &store
                .claim(older.row.id, later, later - ChronoDuration::minutes(5))
                .await
                .unwrap()
        ),
        Kind::Superseded
    );
    let superseded = row(&store, older.row.id).await;
    assert_eq!(superseded.status, MailOutboxStatus::Superseded);
    assert_eq!(
        superseded.payload_json.as_ref(),
        StoredMailPayload::CLEARED_JSON
    );
    assert!(!store.mark_sent(&lost, later).await.unwrap());
    let (_, delivered) = dispatch_ok(&store).await;
    assert_eq!(delivered, vec![newer.row.id]);
}

/// A stale processing row without a newer sibling is still reclaimed (crash recovery).
#[tokio::test]
async fn stale_processing_row_without_a_newer_sibling_is_reclaimed() {
    let store = sqlite_store().await;
    let row_id = store
        .enqueue(superseding(t0(), "alice@example.com"))
        .await
        .unwrap()
        .row
        .id;
    let MailOutboxClaim::Claimed(first) = store
        .claim(row_id, t0() + ChronoDuration::minutes(1), t0())
        .await
        .unwrap()
    else {
        panic!("first claim");
    };
    let later = t0() + ChronoDuration::minutes(30);
    let MailOutboxClaim::Claimed(second) = store
        .claim(row_id, later, later - ChronoDuration::minutes(5))
        .await
        .unwrap()
    else {
        panic!("a stale row without a newer sibling is reclaimed");
    };
    assert_ne!(first, second);
}

/// The dispatcher lists a row; before it claims, a newer mail commits and supersedes the row at
/// enqueue. The fenced claim then skips it and only the newer row is ever sent.
#[tokio::test]
async fn enqueue_between_listing_and_claim_is_never_sent_twice() {
    let store = sqlite_store().await;
    let older = store
        .enqueue(superseding(
            Utc::now() - ChronoDuration::minutes(2),
            "alice@example.com",
        ))
        .await
        .unwrap();
    let scenario = Scenario::new();
    let after_check = scenario.arm("mail_outbox.before_claim").unwrap();
    let dispatcher = {
        let store = store.clone();
        scenario.spawn("dispatcher", async move { dispatch_ok(&store).await })
    };
    let paused = after_check.reached().await.unwrap();
    let newer = store
        .enqueue(superseding(
            Utc::now() - ChronoDuration::minutes(1),
            "alice@example.com",
        ))
        .await
        .unwrap();
    assert_eq!(newer.superseded, 1);
    after_check.disarm();
    paused.release();
    let (first_stats, first_delivered) = dispatcher.join().await.unwrap();
    assert!(
        !first_delivered.contains(&older.row.id),
        "the superseded row must not be delivered"
    );
    let (_, second_delivered) = dispatch_ok(&store).await;
    let mut all = first_delivered;
    all.extend(second_delivered);
    assert_eq!(all, vec![newer.row.id], "exactly one send: {first_stats:?}");
}

/// Two overlapping enqueues could not see each other, so the older row is still pending when
/// the newer one commits, and the newer commit lands after the dispatcher listed the older row.
/// The claim statement itself must refuse the older row.
#[tokio::test]
async fn newer_row_committed_after_listing_blocks_the_claim() {
    let store = sqlite_store().await;
    let older = store
        .enqueue(superseding(
            Utc::now() - ChronoDuration::minutes(2),
            "alice@example.com",
        ))
        .await
        .unwrap();
    let scenario = Scenario::new();
    let before_claim = scenario.arm("mail_outbox.before_claim").unwrap();
    let dispatcher = {
        let store = store.clone();
        scenario.spawn("dispatcher", async move { dispatch_ok(&store).await })
    };
    let paused = before_claim.reached().await.unwrap();
    let newer = store
        .enqueue(superseding(
            Utc::now() - ChronoDuration::minutes(1),
            "alice@example.com",
        ))
        .await
        .unwrap();
    // Model the newer enqueue not seeing the older, then uncommitted, row.
    ActiveModel {
        id: Set(older.row.id),
        status: Set(MailOutboxStatus::Pending),
        ..Default::default()
    }
    .update(store.db())
    .await
    .unwrap();
    before_claim.disarm();
    paused.release();
    let (stats, delivered) = dispatcher.join().await.unwrap();
    assert_eq!(stats.superseded, 1, "{stats:?}");
    assert!(!delivered.contains(&older.row.id));
    assert_eq!(
        row(&store, older.row.id).await.status,
        MailOutboxStatus::Superseded
    );
    let (_, second) = dispatch_ok(&store).await;
    let mut all = delivered;
    all.extend(second);
    assert_eq!(all, vec![newer.row.id]);
}

#[test]
fn newer_row_check_reads_the_target_table_through_a_derived_table() {
    use sea_orm::{QueryFilter, QueryTrait};
    let sql = Entity::update_many()
        .col_expr(
            super::store::Column::UpdatedAt,
            sea_orm::sea_query::Expr::value(t0()),
        )
        .filter(super::store::newer_row_exists("k", 7))
        .build(sea_orm::DatabaseBackend::MySql)
        .to_string();
    assert!(
        sql.contains("EXISTS(SELECT 1 FROM (SELECT `id` FROM `aster_forge_mail_outbox` WHERE `supersede_key` = 'k' AND `id` > 7 LIMIT 1) AS `newer_mail_outbox`)"),
        "{sql}"
    );
}

#[tokio::test]
async fn concurrent_claims_of_one_row_have_exactly_one_winner() {
    let store = sqlite_store().await;
    let enqueued = store.enqueue(request(t0())).await.unwrap();
    let stale = t0() - ChronoDuration::minutes(5);
    let claims = (0..8).map(|_| {
        let store = store.clone();
        async move { kind(&store.claim(enqueued.row.id, t0(), stale).await.unwrap()) }
    });
    let outcomes = futures::future::join_all(claims).await;
    assert_eq!(
        outcomes
            .iter()
            .filter(|outcome| **outcome == Kind::Claimed)
            .count(),
        1
    );
    assert!(
        outcomes
            .iter()
            .all(|outcome| matches!(outcome, Kind::Claimed | Kind::Skipped))
    );
}

#[tokio::test]
async fn correlation_id_round_trips_and_survives_retries() {
    let store = sqlite_store().await;
    let now = Utc::now();
    let correlated = store
        .enqueue(
            request(now - ChronoDuration::seconds(5))
                .with_correlation_id(Some(CorrelationId::parse("req-7").unwrap())),
        )
        .await
        .unwrap();
    // A legacy row written before the column existed has no id.
    let legacy = store
        .enqueue(MailOutboxCreate {
            to_address: "legacy@example.com".to_string(),
            ..request(now - ChronoDuration::seconds(5))
        })
        .await
        .unwrap();

    let failed_contexts = Arc::new(Mutex::new(Vec::<MailOutboxDispatchContext>::new()));
    let attempts = Arc::new(AtomicUsize::new(0));
    for _ in 0..3 {
        let attempts = attempts.clone();
        let failed_contexts = failed_contexts.clone();
        store
            .dispatch_due(
                &config(),
                move |_row| {
                    attempts.fetch_add(1, Ordering::SeqCst);
                    async { Err::<String, _>(DbError::non_retryable("smtp down")) }
                },
                |_, _, _| async {},
                move |context, _, _| {
                    let failed_contexts = failed_contexts.clone();
                    async move { failed_contexts.lock().unwrap().push(context) }
                },
            )
            .await
            .unwrap();
        // Make the retry due again without waiting for the backoff.
        for id in [correlated.row.id, legacy.row.id] {
            let current = row(&store, id).await;
            if current.status == MailOutboxStatus::Retry {
                ActiveModel {
                    id: Set(id),
                    next_attempt_at: Set(Utc::now() - ChronoDuration::seconds(1)),
                    ..Default::default()
                }
                .update(store.db())
                .await
                .unwrap();
            }
        }
    }
    assert_eq!(attempts.load(Ordering::SeqCst), 6);
    let contexts = failed_contexts.lock().unwrap().clone();
    assert_eq!(
        contexts.len(),
        2,
        "both rows fail permanently on the third attempt"
    );
    let by_id = |id: i64| contexts.iter().find(|context| context.id == id).unwrap();
    assert_eq!(
        by_id(correlated.row.id)
            .correlation_id
            .as_ref()
            .map(CorrelationId::as_str),
        Some("req-7")
    );
    assert_eq!(by_id(legacy.row.id).correlation_id, None);
}

#[tokio::test]
async fn an_invalid_stored_correlation_id_is_ignored_not_fatal() {
    let store = sqlite_store().await;
    let enqueued = store.enqueue(request(t0())).await.unwrap();
    ActiveModel {
        id: Set(enqueued.row.id),
        correlation_id: Set(Some("not valid, has spaces".to_string())),
        ..Default::default()
    }
    .update(store.db())
    .await
    .unwrap();
    let message = super::MailOutboxMessage::from(row(&store, enqueued.row.id).await);
    assert_eq!(message.correlation_id, None);
    assert_eq!(
        aster_forge_mail::MailOutboxDispatchRow::dispatch_context(&message).correlation_id,
        None
    );
}

#[tokio::test]
async fn next_due_in_reports_only_future_unclaimed_rows() {
    let store = sqlite_store().await;
    assert_eq!(store.next_due_in(t0(), 60).await.unwrap(), None);

    let due_now = store.enqueue(request(t0())).await.unwrap();
    assert_eq!(
        store.next_due_in(t0(), 60).await.unwrap(),
        Some(StdDuration::ZERO),
        "a row that is already due reports zero so the scheduler polls at its base interval"
    );
    ActiveModel {
        id: Set(due_now.row.id),
        status: Set(MailOutboxStatus::Sent),
        ..Default::default()
    }
    .update(store.db())
    .await
    .unwrap();

    let delayed = store
        .enqueue(superseding(t0(), "alice@example.com"))
        .await
        .unwrap();
    assert_eq!(
        store.next_due_in(t0(), 60).await.unwrap(),
        Some(StdDuration::from_mins(1))
    );
    assert_eq!(
        store
            .next_due_in(t0() + ChronoDuration::seconds(59), 60)
            .await
            .unwrap(),
        Some(StdDuration::from_secs(1))
    );
    assert_eq!(
        store
            .next_due_in(t0() + ChronoDuration::seconds(60), 60)
            .await
            .unwrap(),
        Some(StdDuration::ZERO),
        "exactly at the due time"
    );
    assert_eq!(
        store
            .next_due_in(t0() + ChronoDuration::seconds(61), 60)
            .await
            .unwrap(),
        Some(StdDuration::ZERO),
        "overdue rows also report zero"
    );
    // Terminal rows are ignored.
    ActiveModel {
        id: Set(delayed.row.id),
        status: Set(MailOutboxStatus::Superseded),
        ..Default::default()
    }
    .update(store.db())
    .await
    .unwrap();
    assert_eq!(store.next_due_in(t0(), 60).await.unwrap(), None);
}

#[tokio::test]
async fn dispatch_reports_the_next_due_row() {
    let store = sqlite_store().await;
    let enqueued_at = Utc::now();
    store
        .enqueue(
            MailOutboxCreate {
                to_address: "later@example.com".to_string(),
                ..request(enqueued_at)
            }
            .with_policy(
                MailSendPolicy::superseding(StdDuration::from_mins(10))
                    .expect("delay within the cap"),
            ),
        )
        .await
        .unwrap();
    let before = tokio::time::Instant::now();
    let (stats, delivered) = dispatch_ok(&store).await;
    let after = tokio::time::Instant::now();
    let elapsed = (Utc::now() - enqueued_at).to_std().unwrap();
    assert_eq!(delivered, Vec::<i64>::new());
    assert!(stats.is_empty());
    let due_at = stats.next_due_at.expect("delayed row is reported");
    // Exact bounds from the measured clocks: the row is due 10 min after `enqueued_at`, and the
    // store converts it to an instant somewhere between `before` and `after`.
    assert!(due_at <= after + StdDuration::from_mins(10), "{due_at:?}");
    assert!(
        due_at >= before + StdDuration::from_mins(10) - elapsed,
        "{due_at:?}"
    );
}

/// The next-due hint is optional: when reading it fails after mail was delivered, the pass still
/// reports its work, leaves the hint empty and logs the failure.
#[tokio::test]
async fn a_failed_next_due_read_keeps_the_pass_result() {
    use tracing::instrument::WithSubscriber;

    let store = sqlite_store().await;
    let id = store.enqueue(request(Utc::now())).await.unwrap().row.id;
    let logs = aster_forge_test::logs::CapturedLogs::default();
    let (stats, delivered) = logs
        .capture_future(async {
            let scenario = Scenario::new();
            let before_next_due = scenario.arm("mail_outbox.before_next_due").unwrap();
            let dispatcher = {
                let store = store.clone();
                scenario.spawn(
                    "dispatcher",
                    async move { dispatch_ok(&store).await }.with_current_subscriber(),
                )
            };
            let paused = before_next_due.reached().await.unwrap();
            // The pass has delivered and recorded its row; break the hint query only.
            store
                .db()
                // A renamed column would not do: SQLite reads an unknown double-quoted
                // identifier as a string literal.
                .execute_unprepared(
                    "ALTER TABLE aster_forge_mail_outbox RENAME TO mail_outbox_moved",
                )
                .await
                .unwrap();
            before_next_due.disarm();
            paused.release();
            dispatcher.join().await.unwrap()
        })
        .await;
    assert_eq!(delivered, vec![id]);
    assert_eq!((stats.claimed, stats.sent), (1, 1), "{stats:?}");
    assert_eq!(stats.next_due_at, None);
    let text = logs.text();
    assert!(
        text.contains("WARN") && text.contains("failed to read the next mail outbox due time"),
        "{text}"
    );
}

#[tokio::test]
async fn existing_state_machine_is_unchanged() {
    let store = sqlite_store().await;
    let enqueued = store.enqueue(request(t0())).await.unwrap();
    let id = enqueued.row.id;
    let stale = t0() - ChronoDuration::minutes(5);
    let MailOutboxClaim::Claimed(first) = store.claim(id, t0(), stale).await.unwrap() else {
        panic!("due row is claimed");
    };
    assert_eq!(first.id(), id);
    assert_eq!(
        kind(
            &store
                .claim(id, t0() + ChronoDuration::seconds(1), stale)
                .await
                .unwrap()
        ),
        Kind::Skipped,
        "a fresh claim is not reclaimed"
    );
    assert!(
        store
            .mark_retry(&first, 1, t0() + ChronoDuration::seconds(5), "smtp down")
            .await
            .unwrap()
    );
    assert!(
        !store
            .mark_retry(&first, 1, t0() + ChronoDuration::seconds(5), "again")
            .await
            .unwrap(),
        "retry requires the row to still be processing under this claim"
    );
    let MailOutboxClaim::Claimed(second_claim) = store
        .claim(id, t0() + ChronoDuration::seconds(6), t0())
        .await
        .unwrap()
    else {
        panic!("retry row is claimed when due");
    };
    assert!(
        store
            .mark_failed(
                &second_claim,
                2,
                t0() + ChronoDuration::seconds(7),
                "permanent"
            )
            .await
            .unwrap()
    );
    let failed = row(&store, id).await;
    assert_eq!(failed.status, MailOutboxStatus::Failed);
    assert_eq!(
        failed.payload_json.as_ref(),
        StoredMailPayload::CLEARED_JSON
    );

    let second = store
        .enqueue(MailOutboxCreate {
            to_address: "second@example.com".to_string(),
            ..request(t0())
        })
        .await
        .unwrap();
    let MailOutboxClaim::Claimed(fence) = store.claim(second.row.id, t0(), stale).await.unwrap()
    else {
        panic!("second row is claimed");
    };
    // A stale processing row is listed for reclaim.
    assert_eq!(
        store
            .list_claimable(
                t0() + ChronoDuration::minutes(10),
                t0() + ChronoDuration::minutes(1),
                10
            )
            .await
            .unwrap()
            .len(),
        1
    );
    assert!(store.mark_sent(&fence, t0()).await.unwrap());
    let sent = row(&store, second.row.id).await;
    assert_eq!(sent.status, MailOutboxStatus::Sent);
    assert_eq!(sent.payload_json.as_ref(), StoredMailPayload::CLEARED_JSON);
    assert_eq!(store.count_active().await.unwrap(), 0);
}

/// A claim that went stale and was taken over cannot change the new owner's row: every outcome
/// transition of the old claim matches zero rows.
#[tokio::test]
async fn outcome_transitions_are_fenced_to_their_claim() {
    let store = sqlite_store().await;
    let enqueued = store.enqueue(request(t0())).await.unwrap();
    let id = enqueued.row.id;
    let MailOutboxClaim::Claimed(old) = store
        .claim(id, t0(), t0() - ChronoDuration::minutes(5))
        .await
        .unwrap()
    else {
        panic!("first claim");
    };
    // Exactly at the stale boundary the row is reclaimed with a later timestamp.
    let takeover_at = t0() + ChronoDuration::minutes(5);
    let MailOutboxClaim::Claimed(new) = store.claim(id, takeover_at, t0()).await.unwrap() else {
        panic!("stale row is reclaimed");
    };
    assert_ne!(old, new);
    let before = row(&store, id).await;
    assert!(!store.mark_sent(&old, takeover_at).await.unwrap());
    assert!(
        !store
            .mark_retry(&old, 1, takeover_at, "late")
            .await
            .unwrap()
    );
    assert!(
        !store
            .mark_failed(&old, 9, takeover_at, "late")
            .await
            .unwrap()
    );
    assert_eq!(
        row(&store, id).await,
        before,
        "the old claim changed nothing"
    );
    assert!(store.mark_sent(&new, takeover_at).await.unwrap());
    assert_eq!(row(&store, id).await.status, MailOutboxStatus::Sent);
}

/// Two claims at the same instant (a retry due immediately) still get different fences: the
/// fence is a random token, not a timestamp.
#[tokio::test]
async fn claims_at_the_same_instant_have_distinct_fences() {
    let store = sqlite_store().await;
    let id = store.enqueue(request(t0())).await.unwrap().row.id;
    let MailOutboxClaim::Claimed(first) = store.claim(id, t0(), t0()).await.unwrap() else {
        panic!("first claim");
    };
    assert!(
        store
            .mark_retry(&first, 1, t0(), "smtp down")
            .await
            .unwrap()
    );
    let MailOutboxClaim::Claimed(second) = store.claim(id, t0(), t0()).await.unwrap() else {
        panic!("the retry is due at the same instant");
    };
    assert_ne!(first, second);
    assert!(!store.mark_sent(&first, t0()).await.unwrap());
    assert!(!store.mark_retry(&first, 2, t0(), "late").await.unwrap());
    assert!(!store.mark_failed(&first, 2, t0(), "late").await.unwrap());
    assert!(store.mark_sent(&second, t0()).await.unwrap());
}

/// Finished rows (sent, failed, superseded) are deleted by their terminal `updated_at`; unsent
/// and in-flight rows never are.
#[tokio::test]
async fn retention_deletes_finished_rows_by_their_terminal_time() {
    let store = sqlite_store().await;
    let mut ids = Vec::new();
    for status in [
        MailOutboxStatus::Pending,
        MailOutboxStatus::Retry,
        MailOutboxStatus::Processing,
        MailOutboxStatus::Sent,
        MailOutboxStatus::Failed,
        MailOutboxStatus::Superseded,
    ] {
        let id = store
            .enqueue(MailOutboxCreate {
                to_address: format!("{}@example.com", status.as_str()),
                ..request(t0())
            })
            .await
            .unwrap()
            .row
            .id;
        ActiveModel {
            id: Set(id),
            status: Set(status),
            ..Default::default()
        }
        .update(store.db())
        .await
        .unwrap();
        ids.push((id, status));
    }
    // `updated_at` is t0 for every row: a cutoff exactly at t0 keeps them all.
    assert_eq!(store.delete_finished_before(t0()).await.unwrap(), 0);
    let cutoff = t0() + ChronoDuration::microseconds(1);
    assert_eq!(store.delete_finished_before(cutoff).await.unwrap(), 3);
    for (id, status) in ids {
        let kept = Entity::find_by_id(id)
            .one(store.db())
            .await
            .unwrap()
            .is_some();
        assert_eq!(kept, !status.is_terminal(), "{status:?}");
    }
}

/// A processing row becomes claimable again when it goes stale, so the next-due hint includes it.
#[tokio::test]
async fn next_due_in_includes_stale_processing_rows() {
    let store = sqlite_store().await;
    let id = store.enqueue(request(t0())).await.unwrap().row.id;
    assert!(matches!(
        store.claim(id, t0(), t0()).await.unwrap(),
        MailOutboxClaim::Claimed(_)
    ));
    assert_eq!(
        store.next_due_in(t0(), 60).await.unwrap(),
        Some(StdDuration::from_mins(1)),
        "stale 60 s after its claim"
    );
    assert_eq!(
        store
            .next_due_in(t0() + ChronoDuration::seconds(60), 60)
            .await
            .unwrap(),
        Some(StdDuration::ZERO)
    );
}

/// The public claim reads the supersede key from the row, so a caller cannot skip the
/// newer-row check.
#[tokio::test]
async fn public_claim_uses_the_rows_own_supersede_key() {
    let store = sqlite_store().await;
    let older = store
        .enqueue(superseding(t0(), "alice@example.com"))
        .await
        .unwrap();
    store
        .enqueue(superseding(t0(), "alice@example.com"))
        .await
        .unwrap();
    ActiveModel {
        id: Set(older.row.id),
        status: Set(MailOutboxStatus::Pending),
        ..Default::default()
    }
    .update(store.db())
    .await
    .unwrap();
    let due = t0() + ChronoDuration::minutes(2);
    assert_eq!(
        store.claim(older.row.id, due, t0()).await.unwrap(),
        MailOutboxClaim::Superseded
    );
    assert_eq!(
        store.claim(i64::MAX, due, t0()).await.unwrap(),
        MailOutboxClaim::Skipped,
        "a missing row is skipped"
    );
}

#[tokio::test]
async fn schema_check_names_the_missing_table_and_columns() {
    // Missing table.
    let store = MailOutboxDbStore::new(memory_db().await);
    let error = store.verify_schema().await.expect_err("no table");
    assert!(matches!(
        error,
        DbError::SchemaOutdated(SchemaGap::Table(names::TABLE))
    ));

    // A table without the later columns.
    let db = memory_db().await;
    db.execute_unprepared(
        "CREATE TABLE aster_forge_mail_outbox (id integer PRIMARY KEY, template_code varchar(64), \
         to_address varchar(255), to_name varchar(255), payload_json text, status varchar(16), \
         attempt_count integer, next_attempt_at timestamp, processing_started_at timestamp, \
         sent_at timestamp, last_error text, created_at timestamp, updated_at timestamp)",
    )
    .await
    .unwrap();
    let store = MailOutboxDbStore::new(db);
    let error = store
        .list_claimable(t0(), t0(), 10)
        .await
        .expect_err("an incomplete schema must not be used");
    assert!(error.is_schema_outdated());
    let DbError::SchemaOutdated(gap) = &error else {
        panic!("{error}");
    };
    assert_eq!(
        gap,
        &SchemaGap::Columns {
            table: names::TABLE,
            columns: vec![
                names::SUPERSEDE_KEY,
                names::CORRELATION_ID,
                names::CLAIM_TOKEN
            ],
        }
    );
    assert!(!error.is_retryable());

    // The current schema passes, and the result is remembered.
    let store = sqlite_store().await;
    store.verify_schema().await.unwrap();
    store.verify_schema().await.unwrap();
}

#[derive(Default)]
struct CapturedMetrics(Mutex<Vec<(&'static str, &'static str, u64)>>);

impl DbMetricsRecorder for CapturedMetrics {
    fn enabled(&self) -> bool {
        true
    }

    fn record_db_query(&self, _metric: &DbQueryMetric) {}
}

impl MetricsRecorder for CapturedMetrics {
    fn record_mail_outbox_event(&self, event: MailOutboxEvent, template: &'static str, count: u64) {
        self.0
            .lock()
            .unwrap()
            .push((event.as_label(), template, count));
    }
}

#[tokio::test]
async fn metrics_label_events_by_template_only() {
    let metrics = Arc::new(CapturedMetrics::default());
    let store = sqlite_store().await.with_metrics(metrics.clone());
    let now = Utc::now() - ChronoDuration::minutes(5);
    store
        .enqueue(
            MailOutboxCreate {
                template_code: MailTemplateCode::PasswordReset,
                ..superseding(now, "alice@example.com")
            }
            .with_policy(
                MailSendPolicy::superseding(StdDuration::ZERO).expect("delay within the cap"),
            ),
        )
        .await
        .unwrap();
    store
        .enqueue(
            MailOutboxCreate {
                template_code: MailTemplateCode::PasswordReset,
                ..superseding(now, "alice@example.com")
            }
            .with_policy(
                MailSendPolicy::superseding(StdDuration::ZERO).expect("delay within the cap"),
            ),
        )
        .await
        .unwrap();
    store
        .enqueue(MailOutboxCreate {
            to_address: "fail@example.com".to_string(),
            // Later than the other rows, so the dispatch order is fixed by `created_at`.
            ..request(now + ChronoDuration::seconds(1))
        })
        .await
        .unwrap();

    store
        .dispatch_due(
            &config(),
            |row| async move {
                if row.to_address == "fail@example.com" {
                    Err(DbError::non_retryable("smtp down"))
                } else {
                    Ok("subject".to_string())
                }
            },
            |_, _, _| async {},
            |_, _, _| async {},
        )
        .await
        .unwrap();

    let events = metrics.0.lock().unwrap().clone();
    assert_eq!(
        events,
        vec![
            ("enqueued", "password_reset", 1),
            ("enqueued", "password_reset", 1),
            ("superseded", "password_reset", 1),
            ("enqueued", "login_email_code", 1),
            ("sent", "password_reset", 1),
            ("retried", "login_email_code", 1),
        ]
    );
}
