//! The full diagnostic of a failed startup migration, for the operator (#305).

use std::error::Error;

use aster_forge_db::{DbError, DriverError};

/// The full diagnostic of a failed migration step: every error of the chain and, where a driver
/// failed, the driver's own message (the failed statement's error, a product migration's `DbErr`,
/// a refused legacy import such as colliding keys). Returned by
/// [`crate::ForgeMigrationsError::operator_detail`] and
/// [`crate::MigrationLockError::operator_detail`]; it renders through `Display`.
///
/// **For the operator at startup only (the console or the startup log). Never return it to a
/// client, an HTTP response, an API error body or any user-facing surface: it may contain SQL
/// fragments, values and connection details.** The errors' own `Display` and `Debug` never
/// contain any of that.
pub struct OperatorDetail<'a> {
    error: &'a (dyn Error + 'static),
}

impl<'a> OperatorDetail<'a> {
    pub(crate) fn new(error: &'a (dyn Error + 'static)) -> Self {
        Self { error }
    }
}

impl std::fmt::Display for OperatorDetail<'_> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut next = Some(self.error);
        let mut first = true;
        while let Some(error) = next {
            if !first {
                formatter.write_str(": ")?;
            }
            first = false;
            write!(formatter, "{error}")?;
            if let Some(driver) = driver_error(error) {
                write!(formatter, ": {}", driver.driver())?;
            }
            next = error.source();
        }
        Ok(())
    }
}

impl std::fmt::Debug for OperatorDetail<'_> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "OperatorDetail({self})")
    }
}

/// The driver failure an error of the chain holds. `DbError::Driver` passes the `DriverError`
/// through transparently, so it is not a separate link of the chain; every other `DriverError`
/// is its own link.
fn driver_error<'a>(error: &'a (dyn Error + 'static)) -> Option<&'a DriverError> {
    error
        .downcast_ref::<DriverError>()
        .or_else(|| match error.downcast_ref::<DbError>() {
            Some(DbError::Driver(driver)) => Some(driver),
            _ => None,
        })
}

#[cfg(test)]
mod tests;
