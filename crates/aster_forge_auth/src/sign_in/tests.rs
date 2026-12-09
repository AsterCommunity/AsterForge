//! The second-factor tables `NoSecondFactors::connect` looks for are the MFA domain's own.

use aster_forge_db::schema::{ForgeStore as _, TableSpec};

use crate::mfa::MfaStore;

#[test]
fn the_second_factor_tables_are_the_mfa_tables() {
    assert_eq!(
        super::SECOND_FACTOR_TABLES.as_slice(),
        MfaStore::tables()
            .iter()
            .map(TableSpec::table)
            .collect::<Vec<_>>(),
        "the same tables, in the same order"
    );
}
