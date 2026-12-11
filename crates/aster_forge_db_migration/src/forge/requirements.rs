//! The order the migration sets run in: by domain, each set after the ones it requires.

use std::collections::{BTreeMap, BTreeSet};

use aster_forge_utils::reverse_dns::ReverseDns;

use super::{ForgeMigrationSet, ForgeMigrationsAssemblyError};

/// `sets` in domain order, except that a set's required domains run right before it when their
/// names sort after it. Without requirements this is domain order, so adding one never moves an
/// unrelated set.
///
/// # Errors
///
/// A domain twice, a required domain that is not in `sets`, or a cycle.
pub(crate) fn run_order<'a>(
    sets: impl IntoIterator<Item = &'a ForgeMigrationSet>,
) -> Result<Vec<&'a ForgeMigrationSet>, ForgeMigrationsAssemblyError> {
    let mut by_domain = BTreeMap::new();
    for set in sets {
        if by_domain.insert(&set.domain, set).is_some() {
            return Err(ForgeMigrationsAssemblyError::DuplicateDomain(
                set.domain.clone(),
            ));
        }
    }
    let mut order = Order {
        by_domain: &by_domain,
        placed: BTreeSet::new(),
        path: Vec::new(),
        sets: Vec::with_capacity(by_domain.len()),
    };
    for set in by_domain.values() {
        order.place(set)?;
    }
    Ok(order.sets)
}

/// `a -> b -> a`, for the error.
pub(super) fn circle(domains: &[ReverseDns]) -> String {
    domains
        .iter()
        .chain(domains.first())
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(" -> ")
}

struct Order<'a, 'm> {
    by_domain: &'m BTreeMap<&'a ReverseDns, &'a ForgeMigrationSet>,
    placed: BTreeSet<&'a ReverseDns>,
    /// The sets being placed, each required by the one before it.
    path: Vec<&'a ReverseDns>,
    sets: Vec<&'a ForgeMigrationSet>,
}

impl<'a> Order<'a, '_> {
    fn place(&mut self, set: &'a ForgeMigrationSet) -> Result<(), ForgeMigrationsAssemblyError> {
        if self.placed.contains(&set.domain) {
            return Ok(());
        }
        if let Some(start) = self.path.iter().position(|domain| **domain == set.domain) {
            return Err(ForgeMigrationsAssemblyError::RequirementCycle(
                self.path
                    .iter()
                    .skip(start)
                    .map(|domain| (*domain).clone())
                    .collect(),
            ));
        }
        self.path.push(&set.domain);
        for required in &set.requires {
            let Some(required_set) = self.by_domain.get(required) else {
                return Err(ForgeMigrationsAssemblyError::MissingRequiredDomain {
                    domain: set.domain.clone(),
                    required: required.clone(),
                });
            };
            self.place(required_set)?;
        }
        self.path.pop();
        self.placed.insert(&set.domain);
        self.sets.push(set);
        Ok(())
    }
}

#[cfg(test)]
mod tests;
