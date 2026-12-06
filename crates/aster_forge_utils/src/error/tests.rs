use super::OperatorDetail;
use std::error::Error;

/// A link that keeps its parse error away from `Display`, `Debug` and `source()`.
#[derive(Debug, thiserror::Error)]
#[error("loading failed")]
struct Redacting {
    hidden: Parse,
}

#[derive(Debug, thiserror::Error)]
#[error("line 3: expected a string, found `hunter2`")]
struct Parse(#[source] Io);

#[derive(Debug, thiserror::Error)]
#[error("io failed")]
struct Io;

#[derive(Debug, thiserror::Error)]
#[error("startup failed")]
struct Startup(#[source] Redacting);

fn reveal<'e>(link: &'e (dyn Error + 'static)) -> Option<&'e (dyn Error + 'static)> {
    link.downcast_ref::<Redacting>()
        .map(|redacting| &redacting.hidden as &(dyn Error + 'static))
}

fn startup() -> Startup {
    Startup(Redacting { hidden: Parse(Io) })
}

#[test]
fn the_chain_alone_reveals_nothing() {
    let error = startup();
    assert_eq!(
        OperatorDetail::new(&error).to_string(),
        "startup failed: loading failed"
    );
}

/// The hidden error follows its link, and its own sources continue the chain.
#[test]
fn a_revealed_link_shows_the_hidden_error_and_its_sources() {
    let error = startup();
    let detail = OperatorDetail::new(&error).revealing(reveal);
    assert_eq!(
        detail.to_string(),
        "startup failed: loading failed: line 3: expected a string, found `hunter2`: io failed"
    );
    // `Debug` stays the error's own.
    assert!(!format!("{detail:?}").contains("hunter2"), "{detail:?}");
}
