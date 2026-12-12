use aster_forge_logging::{FailureRun, Recovery};

use super::{CommandErrorEdges, RedisOperation};

/// Every operation has its own edge: a failure run of one does not silence another.
#[test]
fn operations_have_separate_edges() {
    let edges = CommandErrorEdges::default();
    assert_eq!(edges.of(RedisOperation::Set).failed(), FailureRun::Started);
    assert_eq!(
        edges.of(RedisOperation::GroupDelete).failed(),
        FailureRun::Started
    );
    assert_eq!(
        edges.of(RedisOperation::Set).failed(),
        FailureRun::Continued
    );
    assert_eq!(
        edges.of(RedisOperation::Get).recovered(),
        Recovery::Unchanged
    );
    assert_eq!(
        edges.of(RedisOperation::Set).recovered(),
        Recovery::RunEnded
    );
}
