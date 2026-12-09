use super::{REFUSAL_REPORT_LINES, RefusalReport};

#[test]
fn a_short_list_is_written_whole() {
    let report = RefusalReport::new("2 refused")
        .list("  ", ["first", "second"])
        .into_string();
    assert_eq!(report, "2 refused\n  first\n  second");
}

#[test]
fn an_empty_list_leaves_the_summary() {
    let report = RefusalReport::new("nothing listed")
        .list("- ", std::iter::empty::<&str>())
        .into_string();
    assert_eq!(report, "nothing listed");
}

#[test]
fn the_list_is_capped_and_counts_the_rest() {
    let exactly = RefusalReport::new("s")
        .list("- ", (0..REFUSAL_REPORT_LINES).map(|n| n.to_string()))
        .into_string();
    assert_eq!(exactly.lines().count(), 1 + REFUSAL_REPORT_LINES);
    assert!(!exactly.contains("more"), "{exactly}");

    let over = RefusalReport::new("s")
        .list("- ", (0..REFUSAL_REPORT_LINES + 3).map(|n| n.to_string()))
        .into_string();
    assert_eq!(over.lines().count(), 1 + REFUSAL_REPORT_LINES + 1);
    assert!(over.contains(&format!("\n- {last}\n", last = REFUSAL_REPORT_LINES - 1)));
    assert!(!over.contains(&format!("\n- {REFUSAL_REPORT_LINES}\n")));
    assert!(over.ends_with("\n- and 3 more"), "{over}");
}

#[test]
fn an_item_cannot_forge_a_line() {
    let report = RefusalReport::new("1 refused")
        .list("- ", ["name\nforged line\r\u{1b}[2J\u{7}"])
        .into_string();
    assert_eq!(report.lines().count(), 2, "{report}");
    assert_eq!(report, "1 refused\n- name\\nforged line\\r\\u{1b}[2J\\u{7}");
}
