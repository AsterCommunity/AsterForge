use super::{has_control, has_whitespace, is_blank, is_trimmed};

/// Every scalar value, alone and around other text, checked against the `std` rules the const
/// checks stand for.
#[test]
fn the_const_checks_agree_with_std_for_every_character() {
    for scalar in 0..=0x10_ffff_u32 {
        let Some(character) = char::from_u32(scalar) else {
            continue;
        };
        for text in [
            character.to_string(),
            format!("a{character}"),
            format!("{character}a"),
            format!("a{character}b"),
            format!("{character}{character}"),
        ] {
            assert_eq!(is_trimmed(&text), text.trim() == text, "{scalar:#x}");
            assert_eq!(is_blank(&text), text.trim().is_empty(), "{scalar:#x}");
            assert_eq!(
                has_whitespace(&text),
                text.chars().any(char::is_whitespace),
                "{scalar:#x}"
            );
            assert_eq!(
                has_control(&text),
                text.chars().any(char::is_control),
                "{scalar:#x}"
            );
        }
    }
}

#[test]
fn the_empty_text_is_trimmed_and_blank() {
    assert!(is_trimmed(""));
    assert!(is_blank(""));
    assert!(!has_whitespace(""));
    assert!(!has_control(""));
}

#[test]
fn the_checks_run_in_const() {
    const {
        assert!(!is_trimmed(" \u{3000}Aster\u{2003}"));
        assert!(is_trimmed("Aster Drive"));
        assert!(is_blank(" \u{85}\t"));
        assert!(has_whitespace("a\u{2003}b"));
        assert!(has_control("a\u{9f}b"));
    }
}
