use super::PasswordPolicy;

fn accepted(password: &str) -> bool {
    PasswordPolicy::default().check(password).is_ok()
}

/// 8 and 128 code points are the bounds, on both sides, whatever the bytes.
#[test]
fn the_bounds_are_code_points_not_bytes() {
    for (character, bytes) in [("a", 1), ("é", 2), ("密", 3), ("🔑", 4)] {
        assert_eq!(character.len(), bytes);
        assert!(!accepted(&character.repeat(7)), "{character} × 7");
        assert!(accepted(&character.repeat(8)), "{character} × 8");
        assert!(accepted(&character.repeat(128)), "{character} × 128");
        assert!(!accepted(&character.repeat(129)), "{character} × 129");
    }
    assert!(!accepted(""));
    // Three CJK characters are nine bytes, which a byte count would have let through.
    assert!(!accepted("密码好"));
    // Whitespace counts and nothing is trimmed.
    assert!(accepted("       a"));
}

/// The count is of the NFC form: a decomposed letter counts once, and a character whose NFC
/// form is two code points counts twice.
#[test]
fn the_count_is_of_the_nfc_form() {
    // `e` + combining acute composes to one code point: 8 raw code points are 4.
    let decomposed = "e\u{301}";
    assert!(!accepted(&decomposed.repeat(4)));
    assert!(accepted(&decomposed.repeat(8)));
    assert!(!accepted(&decomposed.repeat(129)));
    // DEVANAGARI LETTER QA is excluded from composition: one raw code point, two in NFC.
    let qa = "\u{958}";
    assert!(accepted(&qa.repeat(4)));
    assert!(!accepted(&qa.repeat(65)));
}

/// One answer for both sides, carrying the bounds for the product's message.
#[test]
fn a_rejection_carries_the_bounds() {
    let policy = PasswordPolicy::default();
    let short = policy.check("short").unwrap_err();
    let long = policy.check(&"a".repeat(129)).unwrap_err();
    assert_eq!(short, long);
    assert_eq!(short, policy.rejected());
    assert_eq!((short.min(), short.max()), (8, 128));
    assert_eq!((policy.min(), policy.max()), (8, 128));
    assert_eq!(
        short.to_string(),
        "the password must be 8 to 128 characters long"
    );
}
