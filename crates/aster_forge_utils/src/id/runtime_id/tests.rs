use super::{RuntimeId, RuntimeIdError};

/// Every id the generator makes parses and reads back unchanged.
#[test]
fn generated_ids_parse() {
    for _ in 0..100 {
        let generated = RuntimeId::generate();
        let parsed = RuntimeId::parse(generated.as_str()).expect("a generated id");
        assert_eq!(parsed, generated);
        assert_eq!(parsed.to_string(), generated.as_str());
        assert_eq!(parsed.as_str().len(), RuntimeId::BYTES);
    }
    assert_eq!(RuntimeId::BYTES, 40);
}

/// The length on both sides, the prefix, and each character class.
#[test]
fn anything_else_is_refused() {
    let digits = "0123456789abcdef0123456789abcdef";
    assert!(RuntimeId::parse(&format!("runtime-{digits}")).is_ok());
    for invalid in [
        String::new(),
        "runtime-".to_owned(),
        format!("runtime-{}", &digits[1..]),
        format!("runtime-{digits}0"),
        format!("Runtime-{digits}"),
        format!("runtimes{digits}"),
        format!("runtime-{}A", &digits[1..]),
        format!("runtime-{}g", &digits[1..]),
        format!("runtime-{}-", &digits[1..]),
        format!("runtime-{}\u{e9}", &digits[2..]),
    ] {
        assert_eq!(
            RuntimeId::parse(&invalid),
            Err(RuntimeIdError),
            "{invalid:?}"
        );
    }
    assert_eq!(
        RuntimeIdError.to_string(),
        "a runtime id must be `runtime-` followed by 32 lowercase hex digits"
    );
}
