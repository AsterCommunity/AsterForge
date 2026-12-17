//! What a [`PreflightRefusal`] writes where; the hook itself is tested on every backend in
//! `tests/product_preflight.rs`.

use super::*;
use crate::ForgeMigrationsError;

/// A refusal that breaks the `Debug` half of the contract: derived, it writes the stored name.
#[derive(Debug, thiserror::Error)]
#[error("1 player name is taken")]
struct NameTaken {
    name: &'static str,
}

impl RefusedCheck for NameTaken {
    fn report(&self) -> RefusalReport {
        RefusalReport::new(self.to_string()).list("- ", [self.name])
    }
}

#[test]
fn a_stored_value_is_only_in_the_operator_detail() {
    let taken = NameTaken { name: "Notch" };
    assert!(format!("{taken:?}").contains("Notch"), "derived `Debug`");
    let mut refusal = PreflightRefusal::new();
    refusal.push(taken);
    refusal.push(NameTaken { name: "jeb_" });
    assert_eq!(
        format!("{refusal:?}"),
        "PreflightRefusal { count: 2, refused: [\"1 player name is taken\", \"1 player name is \
         taken\"], .. }"
    );
    assert_eq!(
        refusal.to_string(),
        "1 player name is taken; 1 player name is taken"
    );

    let error = ForgeMigrationsError::PreflightRefused(refusal);
    for text in [error.to_string(), format!("{error:?}")] {
        assert!(!text.contains("Notch"), "{text}");
    }
    let detail = error.operator_detail().to_string();
    assert!(
        detail.ends_with("1 player name is taken\n- Notch\n1 player name is taken\n- jeb_"),
        "{detail}"
    );
}
