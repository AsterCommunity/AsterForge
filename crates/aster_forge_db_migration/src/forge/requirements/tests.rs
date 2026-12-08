use super::*;

const A: ReverseDns = ReverseDns::new("com.example.a");
const B: ReverseDns = ReverseDns::new("com.example.b");
const C: ReverseDns = ReverseDns::new("com.example.c");
const D: ReverseDns = ReverseDns::new("com.example.d");

fn set(domain: ReverseDns, requires: &[ReverseDns]) -> ForgeMigrationSet {
    requires
        .iter()
        .fold(ForgeMigrationSet::new(domain, Vec::new()), |set, domain| {
            set.requires(domain.clone())
        })
}

fn order(sets: &[ForgeMigrationSet]) -> Result<Vec<ReverseDns>, ForgeMigrationsAssemblyError> {
    run_order(sets).map(|sets| sets.into_iter().map(|set| set.domain.clone()).collect())
}

/// Every order of `extend` calls gives the same run order.
#[test]
fn required_domains_run_first_and_nothing_else_moves() {
    for (requires, expected) in [
        (vec![], [A, B, C, D]),
        // Already in order: nothing changes.
        (vec![(D, A), (C, B)], [A, B, C, D]),
        // D is pulled in front of B; A and C keep their places.
        (vec![(B, D)], [A, D, B, C]),
        // Several required domains run by name, whatever the order of the calls.
        (vec![(A, D), (A, C)], [C, D, A, B]),
        // Through another domain, and required twice.
        (vec![(A, C), (C, D), (B, D)], [D, C, A, B]),
    ] {
        let sets = |domains: [ReverseDns; 4]| {
            domains.map(|domain| {
                let required: Vec<ReverseDns> = requires
                    .iter()
                    .filter(|(dependent, _)| *dependent == domain)
                    .map(|(_, required)| required.clone())
                    .collect();
                set(domain, &required)
            })
        };
        for domains in [[A, B, C, D], [D, C, B, A], [C, A, D, B]] {
            assert_eq!(
                order(&sets(domains)).as_deref(),
                Ok(&expected[..]),
                "{requires:?}"
            );
        }
    }
}

#[test]
fn a_missing_required_domain_is_named() {
    let error = order(&[set(A, &[B]), set(B, &[D])]).expect_err("D is not extended");
    assert_eq!(
        error,
        ForgeMigrationsAssemblyError::MissingRequiredDomain {
            domain: B,
            required: D
        }
    );
    assert_eq!(
        error.to_string(),
        "the Forge migration domain `com.example.b` requires `com.example.d`, which is not \
         extended; extend its migrations too"
    );
}

#[test]
fn a_cycle_is_refused_with_its_domains() {
    let error = order(&[set(A, &[B]), set(B, &[C]), set(C, &[B])]).expect_err("B and C");
    assert_eq!(
        error,
        ForgeMigrationsAssemblyError::RequirementCycle(vec![B, C]),
        "only the domains of the cycle"
    );
    assert_eq!(
        error.to_string(),
        "Forge migration domains require each other in a circle (com.example.b -> com.example.c \
         -> com.example.b); remove one `requires`"
    );
    assert_eq!(
        order(&[set(A, &[A])]),
        Err(ForgeMigrationsAssemblyError::RequirementCycle(vec![A]))
    );
}

#[test]
fn a_domain_extended_twice_is_refused() {
    assert_eq!(
        order(&[set(A, &[]), set(B, &[]), set(A, &[B])]),
        Err(ForgeMigrationsAssemblyError::DuplicateDomain(A))
    );
}
