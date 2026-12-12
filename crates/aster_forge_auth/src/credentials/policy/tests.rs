use super::{PasswordPolicy, PasswordRejected, PasswordRuleViolation};

const FLOOR_REFUSAL: PasswordRejected = PasswordRejected::Floor { min: 8, max: 128 };

fn floor(password: &str) -> Result<(), PasswordRejected> {
    PasswordPolicy::FLOOR.check(password)
}

/// A product rule asking for a digit.
fn needs_digit(password: &str) -> Result<(), PasswordRuleViolation> {
    if password.bytes().any(|byte| byte.is_ascii_digit()) {
        Ok(())
    } else {
        Err(PasswordRuleViolation::new("needs_digit"))
    }
}

/// 8 and 128 characters are the floor's bounds, on both sides.
#[test]
fn the_floor_is_8_to_128_characters() {
    assert_eq!(floor(&"a".repeat(7)), Err(FLOOR_REFUSAL));
    assert_eq!(floor(&"a".repeat(8)), Ok(()));
    assert_eq!(floor(&"a".repeat(128)), Ok(()));
    assert_eq!(floor(&"a".repeat(129)), Err(FLOOR_REFUSAL));
    assert_eq!(floor(""), Err(FLOOR_REFUSAL));
}

/// Every printable ASCII character is allowed, space included and nothing trimmed; control
/// characters and anything outside ASCII are refused, whatever the length.
#[test]
fn the_floor_allows_only_printable_ascii() {
    assert_eq!(floor("        "), Ok(()), "eight spaces");
    assert_eq!(floor(" ~!\"#$%&'()*+,-./09:;<=>?@AZ[\\]^_`az{|}"), Ok(()));
    for refused in [
        "密码好",
        "密码好密码好密码好",
        "passwörd1",
        "password\u{7}",
        "pass\tword",
        "password\u{7f}",
        "password\u{a0}",
    ] {
        assert_eq!(floor(refused), Err(FLOOR_REFUSAL), "{refused:?}");
    }
    assert_eq!(
        FLOOR_REFUSAL.to_string(),
        "the password must be 8 to 128 printable ASCII characters"
    );
}

/// The product's rule runs after the floor: it refuses with its code, it cannot loosen the
/// floor, and a password the floor refuses is the floor's answer even when the rule would refuse
/// it too.
#[test]
fn the_product_rule_adds_to_the_floor() {
    let policy = PasswordPolicy::with_rule(needs_digit);
    assert_eq!(policy.check("password1"), Ok(()));
    assert_eq!(
        policy.check("password"),
        Err(PasswordRejected::Rule(PasswordRuleViolation::new(
            "needs_digit"
        )))
    );
    assert_eq!(policy.check("密码好密码好密码好1"), Err(FLOOR_REFUSAL));
    assert_eq!(policy.check("short"), Err(FLOOR_REFUSAL));
    let Err(PasswordRejected::Rule(violation)) = policy.check("password") else {
        panic!("the rule refuses");
    };
    assert_eq!(violation.code(), "needs_digit");
    // Without a rule, the floor alone decides.
    assert_eq!(floor("password"), Ok(()));
}
