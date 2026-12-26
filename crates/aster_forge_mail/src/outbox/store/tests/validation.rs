//! Invalid create requests on `SQLite`: each refused field and the key rules, including the
//! typed `InvalidIdempotencyKey` for the textual idempotency key.

use super::*;

/// The request carries the idempotency key as text, and the store validates it: an empty, an
/// over-long, or a non-printable-ASCII key is refused before any statement, as
/// `InvalidIdempotencyKey` carrying the key rule; nothing is written and no row is queued.
#[tokio::test]
async fn mail_outbox_store_rejects_an_invalid_idempotency_key_before_writing() {
    use aster_forge_utils::idempotency_key::IdempotencyKeyError;
    let store = sqlite_store().await;

    let empty = enqueue(
        &store,
        MailOutboxCreate {
            idempotency_key: String::new(),
            ..create_request()
        },
    )
    .await
    .expect_err("empty key");
    assert!(
        matches!(
            empty,
            MailOutboxStoreError::InvalidIdempotencyKey(IdempotencyKeyError::Empty)
        ),
        "{empty:?}"
    );
    let too_long = enqueue(
        &store,
        MailOutboxCreate {
            idempotency_key: "k".repeat(IdempotencyKey::MAX_BYTES + 1),
            ..create_request()
        },
    )
    .await
    .expect_err("over-long key");
    assert!(
        matches!(
            too_long,
            MailOutboxStoreError::InvalidIdempotencyKey(IdempotencyKeyError::TooLong { max_bytes })
                if max_bytes == IdempotencyKey::MAX_BYTES
        ),
        "{too_long:?}"
    );
    let bad_char = enqueue(
        &store,
        MailOutboxCreate {
            idempotency_key: "has a space".to_owned(),
            ..create_request()
        },
    )
    .await
    .expect_err("non-printable key");
    assert!(
        matches!(
            bad_char,
            MailOutboxStoreError::InvalidIdempotencyKey(IdempotencyKeyError::InvalidCharacter)
        ),
        "{bad_char:?}"
    );
    assert_eq!(
        bad_char.to_string(),
        "the mail outbox idempotency key is invalid"
    );
    assert!(!bad_char.to_string().contains("has a space"));
    assert_eq!(store.count_active().await.expect("count"), 0);
    // The boundary key at the limit is accepted.
    let at_limit = MailOutboxCreate {
        idempotency_key: "k".repeat(IdempotencyKey::MAX_BYTES),
        ..create_request()
    };
    let created = enqueue(&store, at_limit)
        .await
        .expect("at-limit key")
        .created();
    assert_eq!(
        created.idempotency_key.as_str(),
        "k".repeat(IdempotencyKey::MAX_BYTES)
    );
}

/// Every field and problem, at the limit and one byte past it. The template code is valid by
/// construction (`outbox::tests::mail_template_code_length_boundaries`).
#[tokio::test]
async fn mail_outbox_store_reports_each_invalid_field_exactly() {
    let store = sqlite_store().await;
    let at_limit = |length: usize| "a".repeat(length);
    let cases = [
        (
            MailOutboxCreate {
                to_address: String::new(),
                ..create_request()
            },
            MailOutboxField::RecipientAddress,
            MailOutboxFieldProblem::Empty,
        ),
        (
            MailOutboxCreate {
                to_address: at_limit(256),
                ..create_request()
            },
            MailOutboxField::RecipientAddress,
            MailOutboxFieldProblem::TooLong { max_bytes: 255 },
        ),
        (
            MailOutboxCreate {
                to_name: Some(at_limit(256)),
                ..create_request()
            },
            MailOutboxField::RecipientName,
            MailOutboxFieldProblem::TooLong { max_bytes: 255 },
        ),
    ];
    for (request, field, problem) in cases {
        let error = enqueue(&store, request).await.expect_err("invalid");
        assert!(
            matches!(
                error,
                MailOutboxStoreError::InvalidEntry { field: f, problem: p } if f == field && p == problem
            ),
            "{error:?}"
        );
    }
    assert_eq!(
        store.count_active().await.expect("count"),
        0,
        "nothing written"
    );
    for request in [
        MailOutboxCreate {
            to_address: at_limit(255),
            ..create_request()
        },
        MailOutboxCreate {
            to_name: Some(at_limit(255)),
            ..create_request()
        },
        MailOutboxCreate {
            to_name: Some(String::new()),
            ..create_request()
        },
    ] {
        enqueue(&store, request)
            .await
            .expect("at the limit")
            .created();
    }
    assert_eq!(
        MailOutboxStoreError::InvalidEntry {
            field: MailOutboxField::RecipientName,
            problem: MailOutboxFieldProblem::TooLong { max_bytes: 255 },
        }
        .to_string(),
        "mail outbox recipient name must be at most 255 bytes"
    );
}
