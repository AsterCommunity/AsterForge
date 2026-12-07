//! CSV records that spreadsheets open as data: RFC 4180 quoting plus formula neutralization.
//!
//! A CSV file exported from a server is usually opened in a spreadsheet, and a spreadsheet
//! evaluates a cell that starts with a formula character. A value an attacker controls (a user
//! name, a user-agent, a file name) then runs as a formula on the operator's machine: CSV
//! injection, also called formula injection
//! (<https://owasp.org/www-community/attacks/CSV_Injection>). [`write_record`] is the one encoder
//! for every CSV a product exports:
//!
//! - **Typed cells.** A [`CsvCell::Text`] is always neutralized; a [`CsvCell::Integer`] is
//!   written in decimal and never is, because a number such as `-5` is data, not a formula. There
//!   is no way to write unneutralized text, so a column cannot forget it.
//! - **Neutralization** follows OWASP: a text cell whose first character is `=`, `+`, `-`, `@`,
//!   tab (U+0009), carriage return (U+000D), line feed (U+000A) or one of their full-width forms
//!   `＝`, `＋`, `－`, `＠` (which some locales, such as Japanese, read as formulas) gets a
//!   leading `'`, which spreadsheets show as text. The same holds when only whitespace precedes
//!   such a character, because some importers trim it before they evaluate. Nothing else in the
//!   value changes, so it stays readable and searchable.
//! - **Quoting** follows RFC 4180 (<https://www.rfc-editor.org/rfc/rfc4180>, section 2): a field
//!   containing `,`, `"`, CR or LF is enclosed in double quotes and each `"` inside it is doubled;
//!   every record ends with CRLF. A `,` or `"` inside a value therefore never starts a new cell
//!   for an RFC 4180 reader (the separator bypass OWASP describes).
//! - **A record of one empty field** is written as `""`: an empty line would read as no record.
//!
//! The guarantee holds for a reader that parses the file as what it is, comma-separated RFC 4180.
//! A reader that splits on another separator (a spreadsheet locale that splits on `;` or tab)
//! puts its cell boundaries inside values, where no per-cell encoding can neutralize them short
//! of rewriting the value; quoting a field with `;` would not help either, because the quote is
//! then no longer at the start of that reader's field. Serve the file as `text/csv`, which
//! spreadsheets open as comma-separated. OWASP also notes that no encoding survives an operator
//! saving the file in Excel and opening it again; the neutralization protects the file as
//! exported.
//!
//! The encoding is always UTF-8. Whether a file starts with a byte order mark is the exporter's
//! choice ([`ByteOrderMark`]); [`write_record`] never writes one.

use std::borrow::Cow;

#[cfg(test)]
mod tests;

/// The UTF-8 byte order mark, `EF BB BF`.
pub const UTF8_BOM: [u8; 3] = [0xEF, 0xBB, 0xBF];

/// Whether a CSV file starts with the UTF-8 byte order mark.
///
/// Excel opens a UTF-8 CSV without one in the system's legacy code page, so non-ASCII text (a
/// Chinese user name) shows garbled; with one, some programmatic readers keep the mark as part of
/// the first header name. Products choose per export and say which in their API docs.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ByteOrderMark {
    /// The file starts with its first record.
    Omit,
    /// The file starts with [`UTF8_BOM`].
    Utf8,
}

impl ByteOrderMark {
    /// The bytes a file starts with: empty, or [`UTF8_BOM`].
    #[must_use]
    pub const fn as_bytes(self) -> &'static [u8] {
        match self {
            Self::Omit => &[],
            Self::Utf8 => &UTF8_BOM,
        }
    }
}

/// One field of a CSV record.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum CsvCell<'a> {
    /// An empty field, such as a `NULL` column.
    Empty,
    /// Text, neutralized against formulas and quoted as needed when written.
    Text(Cow<'a, str>),
    /// An integer, written in decimal.
    Integer(i64),
}

impl<'a> From<&'a str> for CsvCell<'a> {
    fn from(value: &'a str) -> Self {
        Self::Text(Cow::Borrowed(value))
    }
}

impl From<String> for CsvCell<'_> {
    fn from(value: String) -> Self {
        Self::Text(Cow::Owned(value))
    }
}

impl From<i64> for CsvCell<'_> {
    fn from(value: i64) -> Self {
        Self::Integer(value)
    }
}

/// `None` is [`CsvCell::Empty`].
impl<'a, T: Into<CsvCell<'a>>> From<Option<T>> for CsvCell<'a> {
    fn from(value: Option<T>) -> Self {
        value.map_or(Self::Empty, Into::into)
    }
}

/// Characters a spreadsheet may evaluate a cell from when they come first (OWASP CSV injection).
const FORMULA_PREFIXES: [char; 11] = [
    '=', '+', '-', '@', '\t', '\r', '\n', '\u{FF1D}', '\u{FF0B}', '\u{FF0D}', '\u{FF20}',
];

/// Characters that make a text field quoted (RFC 4180): `,`, `"`, CR and LF.
const QUOTED_CHARACTERS: [char; 4] = [',', '"', '\r', '\n'];

/// Appends one record to `out`: the fields separated by `,`, then CRLF.
///
/// Text fields are neutralized and quoted as the [module docs](self) describe. A record with no
/// fields is an empty line; a record of one empty field is `""`.
pub fn write_record<'a>(out: &mut Vec<u8>, cells: impl IntoIterator<Item = CsvCell<'a>>) {
    let start = out.len();
    let mut fields = 0_usize;
    for cell in cells {
        if fields > 0 {
            out.push(b',');
        }
        fields = fields.saturating_add(1);
        match cell {
            CsvCell::Empty => {}
            CsvCell::Integer(value) => out.extend_from_slice(value.to_string().as_bytes()),
            CsvCell::Text(value) => write_text(out, &value),
        }
    }
    // One field that wrote nothing: an empty line would read as no record.
    if fields == 1 && out.len() == start {
        out.extend_from_slice(b"\"\"");
    }
    out.extend_from_slice(b"\r\n");
}

/// Writes one text field: neutralized, then quoted when it contains a [`QUOTED_CHARACTERS`]
/// character.
fn write_text(out: &mut Vec<u8>, value: &str) {
    let neutralize = starts_formula(value);
    if !value.contains(QUOTED_CHARACTERS) {
        if neutralize {
            out.push(b'\'');
        }
        out.extend_from_slice(value.as_bytes());
        return;
    }
    out.push(b'"');
    if neutralize {
        out.push(b'\'');
    }
    for piece in value.split_inclusive('"') {
        out.extend_from_slice(piece.as_bytes());
        if piece.ends_with('"') {
            out.push(b'"');
        }
    }
    out.push(b'"');
}

/// Whether a spreadsheet could evaluate `value`: a [`FORMULA_PREFIXES`] character first, or
/// after leading whitespace.
fn starts_formula(value: &str) -> bool {
    value.starts_with(FORMULA_PREFIXES) || value.trim_start().starts_with(FORMULA_PREFIXES)
}
