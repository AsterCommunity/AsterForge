//! The macros' grammar, levels and zero cost at a disabled level.
#![expect(
    clippy::arithmetic_side_effects,
    clippy::indexing_slicing,
    clippy::string_slice,
    reason = "test code: a panic fails the test"
)]

use std::sync::atomic::{AtomicUsize, Ordering};

use crate::Level;
use crate::test_support::CapturedLogs;

/// A subscriber that enables WARN and above, like a product running at `warn`.
struct WarnOnly;

impl tracing::Subscriber for WarnOnly {
    fn enabled(&self, metadata: &tracing::Metadata<'_>) -> bool {
        *metadata.level() <= tracing::Level::WARN
    }
    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }
    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
    fn event(&self, _: &tracing::Event<'_>) {}
    fn enter(&self, _: &tracing::span::Id) {}
    fn exit(&self, _: &tracing::span::Id) {}
}

fn counted(counter: &AtomicUsize, value: i64) -> i64 {
    counter.fetch_add(1, Ordering::Relaxed);
    value
}

/// A disabled level evaluates no field expression, for events, spans and records alike, exactly
/// as a direct `tracing` call; an enabled one evaluates each field once.
#[test]
fn a_disabled_level_evaluates_no_field() {
    let evaluated = AtomicUsize::new(0);
    tracing::subscriber::with_default(WarnOnly, || {
        for _ in 0..1000 {
            crate::info!(account_id = counted(&evaluated, 7), "account signed in");
            crate::debug!(attempt = %counted(&evaluated, 2), "retry scheduled");
            crate::trace!(detail = ?counted(&evaluated, 3), "polled");
            let span = crate::span!(
                DEBUG,
                "db_transaction",
                attempt = counted(&evaluated, 1),
                outcome = _
            );
            assert!(span.is_disabled());
            crate::record!(span, outcome = counted(&evaluated, 4));
            assert!(!crate::enabled!(INFO));
        }
        assert_eq!(evaluated.load(Ordering::Relaxed), 0);

        crate::warn!(attempt = counted(&evaluated, 1), "lease lost");
        crate::error!(attempt = counted(&evaluated, 1), "mail not marked sent");
        assert!(crate::enabled!(WARN));
    });
    assert_eq!(evaluated.load(Ordering::Relaxed), 2);
}

/// Each macro emits at its level, with the calling module as target.
#[test]
fn each_macro_emits_at_its_level_from_the_calling_module() {
    let logs = CapturedLogs::new();
    logs.capture(|| {
        crate::error!("e");
        crate::warn!("w");
        crate::info!("i");
        crate::debug!("d");
        crate::trace!("t");
    });
    let events = logs.events();
    let levels: Vec<_> = events.iter().map(|event| event.level).collect();
    assert_eq!(
        levels,
        [
            Level::Error,
            Level::Warn,
            Level::Info,
            Level::Debug,
            Level::Trace
        ]
    );
    assert!(events.iter().all(|event| event.target == module_path!()));
    let messages: Vec<_> = events.iter().map(|event| event.message.as_str()).collect();
    assert_eq!(messages, ["e", "w", "i", "d", "t"]);
}

#[derive(Debug)]
struct Kind;

impl std::fmt::Display for Kind {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("display-kind")
    }
}

/// Every field form records the value the way its sigil says, in order.
#[test]
fn every_field_form_records_its_value() {
    let logs = CapturedLogs::new();
    let (attempt, task_kind, detail) = (3_u32, Kind, Some("x"));
    logs.capture(|| {
        crate::info!(
            account_id = 7_i64,
            ratio = 0.5_f64,
            ready = true,
            backend = "sqlite",
            shown = %task_kind,
            debugged = ?task_kind,
            attempt,
            %task_kind,
            ?detail,
            "every form"
        );
    });
    let event = &logs.events()[0];
    assert_eq!(
        event.fields,
        [
            ("account_id", "7".to_owned()),
            ("ratio", "0.5".to_owned()),
            ("ready", "true".to_owned()),
            ("backend", "sqlite".to_owned()),
            ("shown", "display-kind".to_owned()),
            ("debugged", "Kind".to_owned()),
            ("attempt", "3".to_owned()),
            ("task_kind", "display-kind".to_owned()),
            ("detail", "Some(\"x\")".to_owned()),
        ]
    );
    assert_eq!(event.message, "every form");
}

/// A value expression may be any expression, including calls and blocks with commas inside.
#[test]
fn values_are_arbitrary_expressions() {
    let logs = CapturedLogs::new();
    let items = [1, 2, 3];
    logs.capture(|| {
        crate::debug!(
            total = items.iter().map(|item| item * 2).sum::<i32>(),
            first = %items.first().map_or(0, |item| *item),
            "summed"
        );
    });
    assert_eq!(logs.events()[0].field("total"), Some("12"));
    assert_eq!(logs.events()[0].field("first"), Some("1"));
}

/// The denylist check sees through a raw identifier's `r#` and refuses `message`; precise names
/// pass in either spelling.
#[test]
fn raw_identifiers_and_message_meet_the_denylist() {
    use crate::__private::name_is_allowed;
    for denied in ["token", "r#token", "message", "r#message", "path", "r#path"] {
        assert!(!name_is_allowed(denied), "{denied}");
    }
    for allowed in [
        "template_code",
        "r#template_code",
        "r#",
        "r",
        "rtoken",
        "r_token",
        "messages",
    ] {
        assert!(name_is_allowed(allowed), "{allowed}");
    }
}

/// An event's string literal is its body, and spans carry their fields as before.
#[test]
fn the_message_literal_stays_the_event_body() {
    let logs = CapturedLogs::new();
    logs.capture(|| {
        let span = crate::span!(INFO, "startup", attempt = 1_u32);
        let _entered = span.enter();
        crate::info!(attempt = 2_u32, "service started");
    });
    let event = &logs.events()[0];
    assert_eq!(event.message, "service started");
    assert_eq!(event.fields, [("attempt", "2".to_owned())]);
    assert_eq!(event.spans[0].fields, [("attempt", "1".to_owned())]);
}

/// The source of every module a macro expansion reaches: the macros, `__private`, and what they
/// name. [`no_test_support_reaches_a_callsite`] scans each, and fails when an expansion reaches a
/// module missing here.
const REACHED: [(&str, &str); 4] = [
    ("macros", include_str!("../macros.rs")),
    ("__private", include_str!("../__private.rs")),
    ("span", include_str!("../span.rs")),
    ("fields", include_str!("../fields.rs")),
];

/// The module an expansion reaches through `$crate::item` or `crate::item`: a module by its
/// name, one of the macros by `macros`, a re-exported type by its module. An item not known here
/// fails the test, so a new reach is listed in [`REACHED`] before it is trusted.
fn module_of(item: &str, macros: &str) -> &'static str {
    match item {
        "__private" => "__private",
        "span" | "Span" => "span",
        "fields" => "fields",
        _ if macros.contains(&format!("macro_rules! {item} ")) => "macros",
        _ => panic!("a macro expansion reaches `{item}`: add its module to REACHED"),
    }
}

/// The code of `source`, without comments (doc links name items the code does not reach) and
/// without the module's own `#[cfg(test)] mod tests;`.
fn code(source: &str) -> String {
    source
        .replace("#[cfg(test)]\nmod tests;", "")
        .lines()
        .map(|line| line.split("//").next().unwrap_or_default())
        .collect::<Vec<_>>()
        .join("\n")
}

/// The macros expand to the same code in every build: no `cfg` and no test-support call in the
/// macro definitions or in any module their expansions reach, so a production callsite carries
/// no test hook (#490).
#[test]
fn no_test_support_reaches_a_callsite() {
    let macros = REACHED[0].1;
    let listed: Vec<&str> = REACHED.iter().map(|(module, _)| *module).collect();
    for (module, source) in REACHED {
        let code = code(source);
        // Every module this one names through `$crate::` or `crate::` is scanned too.
        for (index, _) in code.match_indices("crate::") {
            let item: String = code[index + "crate::".len()..]
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                .collect();
            if !item.is_empty() {
                let reached = module_of(&item, macros);
                assert!(
                    listed.contains(&reached),
                    "{module} reaches unlisted {reached}"
                );
            }
        }
        for needle in ["cfg(", "test_support", "test-support"] {
            assert!(!code.contains(needle), "{module}.rs contains `{needle}`");
        }
    }
}
