//! The payload codec keeps stored payload values out of every rendered form.

use std::collections::BTreeMap;
use std::error::Error as _;

use super::{BackgroundTaskSpec, TaskProcessFuture, decode_payload_as, decode_result_as};
use crate::{TaskCodecStep, TaskCoreError, TaskRecord, TaskStepSpec};

const CANARY: &str = "SECRET-payload-canary";

struct Record {
    kind: &'static str,
    payload: String,
    result: Option<String>,
}

impl TaskRecord<&'static str> for Record {
    fn id(&self) -> i64 {
        7
    }
    fn kind(&self) -> &'static str {
        self.kind
    }
    fn payload_json(&self) -> &str {
        &self.payload
    }
    fn result_json(&self) -> Option<&str> {
        self.result.as_deref()
    }
}

/// A spec whose payload and result are maps of counts, so a string value is refused.
struct Thumbnail;

impl BackgroundTaskSpec<(), Record, (), (), TaskCoreError> for Thumbnail {
    type Kind = &'static str;
    type Lane = ();
    type Payload = BTreeMap<String, u64>;
    type Result = BTreeMap<String, u64>;
    type PayloadEnvelope = ();
    type ResultEnvelope = ();

    const KIND: &'static str = "thumbnail";

    fn step_specs() -> &'static [TaskStepSpec] {
        &[]
    }
    fn lane() {}
    fn wrap_payload(_: Self::Payload) {}
    fn wrap_result(_: Self::Result) {}
    fn process<'a>(&(): &'a (), _: &'a Record, (): ()) -> TaskProcessFuture<'a, TaskCoreError> {
        Box::pin(async { Ok(()) })
    }
}

fn record(payload: String, result: Option<String>) -> Record {
    Record {
        kind: Thumbnail::KIND,
        payload,
        result,
    }
}

/// Every rendered form of the error and its whole `source()` chain.
fn rendered(error: &TaskCoreError) -> Vec<String> {
    let mut texts = vec![error.to_string(), format!("{error:?}")];
    let mut source = error.source();
    while let Some(cause) = source {
        texts.push(cause.to_string());
        texts.push(format!("{cause:?}"));
        source = cause.source();
    }
    texts
}

fn assert_redacted(error: &TaskCoreError, step: TaskCodecStep) {
    let TaskCoreError::Codec {
        step: actual,
        kind,
        task_id,
        source,
    } = error
    else {
        panic!("expected a codec error, got {error:?}");
    };
    assert_eq!(*actual, step);
    assert_eq!(kind, "thumbnail");
    assert_eq!(*task_id, Some(7));
    for text in rendered(error) {
        assert!(!text.contains(CANARY), "{text}");
    }
    assert!(source.serde_error().to_string().contains(CANARY));
}

#[test]
fn a_refused_payload_never_shows_its_values() {
    let task = record(format!(r#"{{"width": "{CANARY}"}}"#), None);
    let error = decode_payload_as::<Thumbnail, (), Record, (), (), TaskCoreError>(&task)
        .expect_err("a string is not a count");
    assert_redacted(&error, TaskCodecStep::ParsePayload);
    assert_eq!(
        error.to_string(),
        "parsing the stored payload of a thumbnail task failed"
    );
    assert!(error.source().is_some_and(|source| {
        source
            .to_string()
            .starts_with("JSON decoding failed (data error")
    }));
}

#[test]
fn a_refused_result_never_shows_its_values() {
    let task = record("{}".to_owned(), Some(format!(r#"{{"bytes": "{CANARY}"}}"#)));
    let error = decode_result_as::<Thumbnail, (), Record, (), (), TaskCoreError>(&task)
        .expect_err("a string is not a count");
    assert_redacted(&error, TaskCodecStep::ParseResult);
}
