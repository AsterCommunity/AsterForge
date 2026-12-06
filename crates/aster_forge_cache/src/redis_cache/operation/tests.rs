use super::{CommandErrorEdges, RedisOperation};

/// Every operation has its own edge: a failure run of one does not silence another.
#[test]
fn operations_have_separate_edges() {
    let edges = CommandErrorEdges::default();
    assert!(edges.of(RedisOperation::Set).failed());
    assert!(edges.of(RedisOperation::InvalidatePrefixDelete).failed());
    assert!(!edges.of(RedisOperation::Set).failed());
    assert!(!edges.of(RedisOperation::Get).recovered());
    assert!(edges.of(RedisOperation::Set).recovered());
}
