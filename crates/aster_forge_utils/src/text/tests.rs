use super::FreeText;

#[test]
fn nul_is_replaced_everywhere_and_counted_after_the_replacement() {
    assert_eq!(FreeText::chars("\0a\0", 10).as_str(), "\u{FFFD}a\u{FFFD}");
    assert_eq!(FreeText::chars("\0a\0", 2).as_str(), "\u{FFFD}a");
    // U+FFFD is three bytes: a NUL at the boundary does not fit in one.
    assert_eq!(FreeText::bytes("ab\0", 4).as_str(), "ab");
    assert_eq!(FreeText::bytes("ab\0", 5).as_str(), "ab\u{FFFD}");
    assert!(
        !FreeText::bytes(&"\0".repeat(100), 1_000)
            .as_str()
            .contains('\0')
    );
}

#[test]
fn text_is_cut_at_a_character_boundary() {
    assert_eq!(FreeText::chars("界界界界", 3).as_str(), "界界界");
    assert_eq!(FreeText::bytes("界界界界", 7).as_str(), "界界");
    assert_eq!(FreeText::bytes("界界界界", 6).as_str(), "界界");
    assert_eq!(FreeText::bytes("abc", 0).as_str(), "");
    assert_eq!(FreeText::chars("abc", 0).as_str(), "");
    // 80,000 bytes of two-byte characters into a MySQL `text`.
    let text = "é".repeat(40_000);
    let stored = FreeText::bytes(&text, 65_535).into_string();
    assert_eq!(stored.len(), 65_534);
    assert!(text.starts_with(&stored));
}

#[test]
fn text_within_the_limit_is_unchanged() {
    assert_eq!(FreeText::chars("plain", 5).as_str(), "plain");
    assert_eq!(FreeText::bytes("plain", 5).as_str(), "plain");
    assert_eq!(String::from(FreeText::chars("x", 1)), "x");
}

#[test]
fn the_change_report_counts_the_original_in_the_limits_unit() {
    assert_eq!(FreeText::chars("plain", 5).original_len(), None);
    assert_eq!(FreeText::bytes("plain", 5).original_len(), None);
    assert_eq!(FreeText::chars("界界界界", 3).original_len(), Some(4));
    assert_eq!(FreeText::bytes("界界界界", 7).original_len(), Some(12));
    // A NUL alone changes the text, though nothing was cut.
    assert_eq!(FreeText::chars("a\0b", 10).original_len(), Some(3));
    assert_eq!(FreeText::bytes("a\0b", 10).original_len(), Some(3));
    // Within the limit, a text of characters wider than one byte is unchanged.
    assert_eq!(FreeText::chars("ééé", 3).original_len(), None);
}
