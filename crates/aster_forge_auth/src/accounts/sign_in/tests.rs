//! The catalog probe names the MFA domain's own tables and columns.

use aster_forge_db::schema::{ForgeStore as _, TableSpec};

use crate::mfa::MfaStore;

#[test]
fn the_probe_names_the_mfa_tables() {
    let mfa = MfaStore::tables();
    let probe = super::probe::tables();
    assert_eq!(
        probe.iter().map(TableSpec::table).collect::<Vec<_>>(),
        mfa.iter().map(TableSpec::table).collect::<Vec<_>>(),
        "the same tables, in the same order"
    );
    for (probe, mfa) in probe.iter().zip(&mfa) {
        for column in probe.columns() {
            assert!(
                mfa.columns().contains(column),
                "{} has {column}",
                mfa.table()
            );
        }
    }
}
