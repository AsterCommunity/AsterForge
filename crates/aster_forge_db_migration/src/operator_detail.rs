//! How a failed startup migration reveals its driver failures to the operator (#305).

use std::error::Error;

use aster_forge_db::{DbError, DriverError};
use aster_forge_utils::error::OperatorDetail;

use crate::ForgeMigrationsError;

/// The detail of a failed migration step: the chain, with the driver's own message after every
/// driver failure in it (the failed statement's error, a product migration's `DbErr`, a refused
/// legacy import), and the reports of a refusing preflight.
pub(crate) fn operator_detail<'e>(error: &'e (dyn Error + 'static)) -> OperatorDetail<'e> {
    OperatorDetail::new(error).revealing(reveal)
}

/// The hidden part of a link: a preflight refusal's reports, or the driver error (below).
fn reveal<'e>(link: &'e (dyn Error + 'static)) -> Option<&'e (dyn Error + 'static)> {
    if let Some(ForgeMigrationsError::PreflightRefused(refusal)) =
        link.downcast_ref::<ForgeMigrationsError>()
    {
        return Some(refusal.reports());
    }
    reveal_driver(link)
}

/// The raw driver error a link holds. `DbError::Driver` passes the `DriverError` through
/// transparently, so it is not a link of its own. A `DbErr` that wraps a runtime error already
/// writes that error's text into its own message, so the runtime error is revealed instead of
/// printing the text twice.
fn reveal_driver<'e>(link: &'e (dyn Error + 'static)) -> Option<&'e (dyn Error + 'static)> {
    let driver =
        link.downcast_ref::<DriverError>()
            .or_else(|| match link.downcast_ref::<DbError>() {
                Some(DbError::Driver(driver)) => Some(driver),
                _ => None,
            })?;
    let raw: &(dyn Error + 'static) = driver.driver();
    Some(raw.source().unwrap_or(raw))
}

#[cfg(test)]
mod tests;
