//! A `MySQL` column's definition as `SHOW CREATE TABLE` prints it, with its character set and
//! collation replaced: everything else the server printed (nullability, default, comment,
//! generated expression, `INVISIBLE`) is kept as it is, so the server reads back the same column.

/// The collation a byte-exact column gets: binary and `NO PAD`, the type of
/// [`crate::ddl::binary_key`] (`utf8mb4_bin` pads trailing spaces, so `"a"` and `"a "` would
/// collide in a unique index).
pub(super) const BYTE_EXACT: &str = "utf8mb4_0900_bin";

/// The `MODIFY COLUMN` clause giving `column` the byte-exact collation, built from `create`, the
/// table's `SHOW CREATE TABLE` text. `None` when the column's line is missing or not shaped as
/// `MySQL` prints a string column (`` `name` type [CHARACTER SET cs] [COLLATE co] rest``).
pub(super) fn modify_clause(create: &str, column: &str) -> Option<String> {
    let (name, line) = create.lines().find_map(|line| column_line(line, column))?;
    let line = line.strip_suffix(',').unwrap_or(line);
    let (column_type, rest) = line.split_once(' ').unwrap_or((line, ""));
    if column_type.is_empty() || column_type.starts_with('`') {
        return None;
    }
    let rest = skip_clause(rest, "CHARACTER SET ");
    let rest = skip_clause(rest, "COLLATE ");
    let rest = if rest.is_empty() {
        String::new()
    } else {
        format!(" {rest}")
    };
    Some(format!(
        "MODIFY COLUMN `{name}` {column_type} CHARACTER SET utf8mb4 COLLATE {BYTE_EXACT}{rest}"
    ))
}

/// The name as stored and the definition after it, when `line` is the line of `column` (names
/// compared without ASCII case, as `MySQL` compares them; a plain identifier holds no backtick).
/// The clause uses the stored name: `MODIFY` with another case would rename the column.
fn column_line<'a>(line: &'a str, column: &str) -> Option<(&'a str, &'a str)> {
    let quoted = line.trim_start().strip_prefix('`')?;
    let (name, definition) = quoted.split_once("` ")?;
    name.eq_ignore_ascii_case(column)
        .then_some((name, definition))
}

/// `rest` without a leading `<keyword><word>` clause (`CHARACTER SET utf8mb4`), if it has one.
fn skip_clause<'a>(rest: &'a str, keyword: &str) -> &'a str {
    rest.strip_prefix(keyword).map_or(rest, |clause| {
        clause.split_once(' ').map_or("", |(_, after)| after)
    })
}
