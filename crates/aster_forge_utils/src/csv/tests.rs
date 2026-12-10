#![expect(clippy::indexing_slicing, reason = "test code: a panic fails the test")]

use std::borrow::Cow;

use super::{ByteOrderMark, CsvCell, UTF8_BOM, write_record};

/// One record, encoded.
fn record<'a>(cells: impl IntoIterator<Item = CsvCell<'a>>) -> String {
    let mut out = Vec::new();
    write_record(&mut out, cells);
    String::from_utf8(out).expect("the encoder writes UTF-8")
}

fn text(value: &str) -> String {
    record([CsvCell::from(value)])
}

/// The records an independent RFC 4180 reader (the `csv` crate) reads back from `bytes`.
fn read_back(bytes: &[u8]) -> Vec<Vec<String>> {
    csv::ReaderBuilder::new()
        .has_headers(false)
        .flexible(true)
        .from_reader(bytes)
        .records()
        .map(|record| {
            record
                .expect("an RFC 4180 record")
                .iter()
                .map(str::to_owned)
                .collect()
        })
        .collect()
}

/// Every OWASP formula prefix, as the first character, gets a leading `'`; without quoting
/// characters the field stays unquoted.
#[test]
fn every_formula_prefix_is_neutralized() {
    for prefix in [
        '=', '+', '-', '@', '\u{FF1D}', '\u{FF0B}', '\u{FF0D}', '\u{FF20}',
    ] {
        let value = format!("{prefix}SUM(A1)");
        assert_eq!(text(&value), format!("'{value}\r\n"), "prefix {prefix:?}");
    }
    // CR and LF are formula prefixes and quoting characters: neutralized inside the quotes.
    assert_eq!(text("\t=1"), "'\t=1\r\n");
    assert_eq!(text("\r=1"), "\"'\r=1\"\r\n");
    assert_eq!(text("\n=1"), "\"'\n=1\"\r\n");
    assert_eq!(text("\tplain"), "'\tplain\r\n");
}

/// A formula character after leading whitespace is neutralized too; one later in the value, or
/// after another character, is not.
#[test]
fn formula_prefixes_after_leading_whitespace() {
    assert_eq!(text(" =1+2"), "' =1+2\r\n");
    assert_eq!(text("\u{3000}@cmd"), "'\u{3000}@cmd\r\n");
    assert_eq!(text("a=1"), "a=1\r\n");
    assert_eq!(text("1-2"), "1-2\r\n");
    assert_eq!(
        text("'=1"),
        "'=1\r\n",
        "already a text marker: no second one"
    );
    assert_eq!(text(" "), " \r\n");
    assert_eq!(text("ordinary"), "ordinary\r\n");
    assert_eq!(
        text("ｘ＝1"),
        "ｘ＝1\r\n",
        "a full-width sign later is data"
    );
}

/// RFC 4180 quoting: `,`, `"`, CR and LF quote the field and `"` is doubled; nothing else does.
/// The OWASP separator-bypass examples encode as OWASP shows.
#[test]
fn quoting_follows_rfc_4180_and_the_locale_separators() {
    assert_eq!(text("a,b"), "\"a,b\"\r\n");
    assert_eq!(text("say \"hi\""), "\"say \"\"hi\"\"\"\r\n");
    assert_eq!(text("\""), "\"\"\"\"\r\n");
    assert_eq!(text("line 1\nline 2"), "\"line 1\nline 2\"\r\n");
    assert_eq!(text("line 1\r\nline 2"), "\"line 1\r\nline 2\"\r\n");
    assert_eq!(text("bare\rcr"), "\"bare\rcr\"\r\n");
    assert_eq!(text("a;b"), "a;b\r\n");
    assert_eq!(text("a\tb"), "a\tb\r\n");
    assert_eq!(
        text("Mozilla/5.0 (Windows NT 10.0; Win64; x64)"),
        "Mozilla/5.0 (Windows NT 10.0; Win64; x64)\r\n"
    );
    assert_eq!(text("=1+2\";=1+2"), "\"'=1+2\"\";=1+2\"\r\n");
    assert_eq!(text("=1+2'\" ;,=1+2"), "\"'=1+2'\"\" ;,=1+2\"\r\n");
}

/// Unicode passes through as UTF-8, untouched.
#[test]
fn unicode_is_written_as_utf8() {
    assert_eq!(text("猫猫 🐱 Ünïcödé"), "猫猫 🐱 Ünïcödé\r\n");
    assert_eq!(text("名前,\"引用\""), "\"名前,\"\"引用\"\"\"\r\n");
}

/// Integers are written in decimal and never neutralized; `None` and empty text are empty fields.
#[test]
fn integers_and_empty_cells() {
    assert_eq!(
        record([
            CsvCell::from(-5_i64),
            CsvCell::from(i64::MIN),
            CsvCell::from(i64::MAX),
            CsvCell::from(None::<i64>),
            CsvCell::from(Some("x")),
            CsvCell::from(None::<&str>),
            CsvCell::from(""),
            CsvCell::Empty,
        ]),
        "-5,-9223372036854775808,9223372036854775807,,x,,,\r\n"
    );
    assert_eq!(
        record([CsvCell::from(String::from("=owned"))]),
        "'=owned\r\n"
    );
    assert_eq!(
        record([CsvCell::Text(Cow::Borrowed("+b"))]),
        "'+b\r\n",
        "a Text cell built directly is neutralized as well"
    );
}

/// A record of one empty field is `""`, so it reads as one record; no fields is an empty line.
#[test]
fn a_single_empty_field_is_quoted() {
    assert_eq!(record([CsvCell::Empty]), "\"\"\r\n");
    assert_eq!(record([CsvCell::from("")]), "\"\"\r\n");
    assert_eq!(record([CsvCell::Empty, CsvCell::Empty]), ",\r\n");
    assert_eq!(record(Vec::<CsvCell<'_>>::new()), "\r\n");
    assert_eq!(read_back(record([CsvCell::Empty]).as_bytes()), [[""]]);
}

/// Records append: the encoder never rewrites what `out` already holds.
#[test]
fn records_append_to_the_buffer() {
    let mut out = b"prefix".to_vec();
    write_record(&mut out, [CsvCell::Empty]);
    write_record(&mut out, [CsvCell::from("a")]);
    assert_eq!(out, b"prefix\"\"\r\na\r\n");
}

/// What an independent RFC 4180 reader reads back is the value, plus the `'` marker exactly on
/// the neutralized ones.
#[test]
fn an_independent_reader_reads_the_values_back() {
    let values = [
        "plain",
        "a,b",
        "say \"hi\"",
        "line 1\r\nline 2",
        "a;b",
        "a\tb",
        "=HYPERLINK(\"http://x\")",
        "-1",
        " @x",
        "\u{FF1D}1",
        "猫,\"admin\"\nname",
        "",
    ];
    let mut bytes = Vec::new();
    write_record(&mut bytes, values.iter().map(|value| CsvCell::from(*value)));
    write_record(&mut bytes, [CsvCell::from(7_i64), CsvCell::Empty]);
    let records = read_back(&bytes);
    assert_eq!(records.len(), 2);
    let expected: Vec<String> = values
        .iter()
        .map(|value| {
            let neutralized = matches!(
                value.trim_start().chars().next(),
                Some('=' | '-' | '@' | '\u{FF1D}')
            );
            if neutralized {
                format!("'{value}")
            } else {
                (*value).to_owned()
            }
        })
        .collect();
    assert_eq!(records[0], expected);
    assert_eq!(records[1], ["7", ""]);
}

#[test]
fn byte_order_marks() {
    assert_eq!(ByteOrderMark::Omit.as_bytes(), b"");
    assert_eq!(ByteOrderMark::Utf8.as_bytes(), &UTF8_BOM);
    assert_eq!(UTF8_BOM, *"\u{FEFF}".as_bytes());
}
