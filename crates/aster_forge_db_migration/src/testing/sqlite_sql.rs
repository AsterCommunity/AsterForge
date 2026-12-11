//! `SQLite` keeps each `CREATE` statement as it was written (it only drops `IF NOT EXISTS` and
//! normalizes the leading keywords), so its capture compares token streams with the spelling
//! removed: whitespace and comments, the case of keywords, type names and identifiers, and
//! identifier quoting (`"x"`, `` `x` ``, `[x]` and a bare `x` are one name). String literals stay
//! byte for byte, so `'prod'`, `'Prod'`, `'prod::shadow'`, `'''prod'''`, `'null'` and
//! `'AUTOINCREMENT'` stay distinct.
//!
//! A bare word that is a keyword stays the keyword, even where `SQLite` would accept it as a name
//! (a column written `key` rather than `"key"`): such a spelling difference is reported, never
//! hidden. sea-query quotes every name, so both sides of the check spell names alike.

#![expect(
    clippy::arithmetic_side_effects,
    clippy::indexing_slicing,
    reason = "test code: a panic fails the test"
)]

/// A statement's tokens, joined by single spaces (see the module docs).
pub(super) fn statement(sql: &str) -> String {
    tokens(sql).join(" ")
}

/// A `CREATE TABLE` statement as lines: each top-level definition inside the parentheses (columns
/// and table constraints) as `def …`, which the capture sorts, and the text after them (`STRICT`,
/// `WITHOUT ROWID`) as `options …`. A bare `NULL` column constraint and `DEFAULT NULL` mean what
/// no constraint means (`.null()` writes the first; `PostgreSQL` and `MySQL` store neither) and
/// are dropped; `NOT NULL` stays.
pub(super) fn table_definitions(sql: &str) -> Vec<String> {
    let tokens = tokens(sql);
    let open = tokens.iter().position(|token| token == "(");
    let close = tokens.iter().rposition(|token| token == ")");
    let (Some(open), Some(close)) = (open, close) else {
        return vec![format!("def {}", tokens.join(" "))];
    };
    let mut lines: Vec<String> = top_level(&tokens[open + 1..close])
        .into_iter()
        .map(|definition| format!("def {}", without_null_default(definition).join(" ")))
        .collect();
    lines.push(format!("options {}", tokens[close + 1..].join(" ")));
    lines
}

/// Splits `tokens` at the commas outside parentheses.
fn top_level(tokens: &[String]) -> Vec<&[String]> {
    let mut parts = Vec::new();
    let mut depth = 0_usize;
    let mut start = 0;
    for (index, token) in tokens.iter().enumerate() {
        match token.as_str() {
            "(" => depth += 1,
            ")" => depth = depth.saturating_sub(1),
            "," if depth == 0 => {
                parts.push(&tokens[start..index]);
                start = index + 1;
            }
            _ => {}
        }
    }
    parts.push(&tokens[start..]);
    parts
}

/// A definition without its top-level `NULL` and `DEFAULT NULL` constraints (outside parentheses,
/// so a check or an expression keeps its `NULL`); a `NOT NULL` stays.
fn without_null_default(definition: &[String]) -> Vec<&str> {
    let mut kept: Vec<&str> = Vec::new();
    let mut depth = 0_usize;
    for token in definition {
        match token.as_str() {
            "(" => depth += 1,
            ")" => depth = depth.saturating_sub(1),
            "NULL" if depth == 0 => match kept.last() {
                Some(&"NOT") => {}
                Some(&"DEFAULT") => {
                    kept.pop();
                    continue;
                }
                _ => continue,
            },
            _ => {}
        }
        kept.push(token.as_str());
    }
    kept
}

/// Keywords, upper-cased; any other word is an identifier or a type name, lower-cased and
/// quoted, the same as a quoted identifier.
const KEYWORDS: &[&str] = &[
    "ABORT",
    "ACTION",
    "AFTER",
    "ALWAYS",
    "AND",
    "AS",
    "ASC",
    "AUTOINCREMENT",
    "BEFORE",
    "BEGIN",
    "BETWEEN",
    "CASCADE",
    "CAST",
    "CHECK",
    "COLLATE",
    "CONFLICT",
    "CONSTRAINT",
    "CREATE",
    "CURRENT_DATE",
    "CURRENT_TIME",
    "CURRENT_TIMESTAMP",
    "DEFAULT",
    "DEFERRABLE",
    "DEFERRED",
    "DELETE",
    "DESC",
    "EACH",
    "END",
    "EXISTS",
    "FAIL",
    "FALSE",
    "FOR",
    "FOREIGN",
    "FROM",
    "GENERATED",
    "GLOB",
    "IF",
    "IGNORE",
    "IMMEDIATE",
    "IN",
    "INDEX",
    "INITIALLY",
    "INSERT",
    "INSTEAD",
    "INTO",
    "IS",
    "KEY",
    "LIKE",
    "NO",
    "NOT",
    "NULL",
    "OF",
    "ON",
    "OR",
    "PRIMARY",
    "REFERENCES",
    "REPLACE",
    "RESTRICT",
    "ROLLBACK",
    "ROW",
    "ROWID",
    "SELECT",
    "SET",
    "STORED",
    "STRICT",
    "TABLE",
    "TEMP",
    "TEMPORARY",
    "TRIGGER",
    "TRUE",
    "UNIQUE",
    "UPDATE",
    "VALUES",
    "VIRTUAL",
    "WHEN",
    "WHERE",
    "WITHOUT",
];

fn identifier(name: &str) -> String {
    // SQLite folds only ASCII case when it compares names.
    format!("\"{}\"", name.to_ascii_lowercase().replace('"', "\"\""))
}

/// The tokens of `sql` (see the module docs).
pub(super) fn tokens(sql: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut chars = sql.chars().peekable();
    while let Some(character) = chars.next() {
        match character {
            c if c.is_whitespace() => {}
            '-' if chars.peek() == Some(&'-') => {
                for inner in chars.by_ref() {
                    if inner == '\n' {
                        break;
                    }
                }
            }
            '/' if chars.peek() == Some(&'*') => {
                chars.next();
                let mut previous = ' ';
                for inner in chars.by_ref() {
                    if previous == '*' && inner == '/' {
                        break;
                    }
                    previous = inner;
                }
            }
            '\'' => {
                // Kept with its quotes and `''` escapes, exactly as written.
                let mut literal = String::from('\'');
                while let Some(inner) = chars.next() {
                    literal.push(inner);
                    if inner == '\'' {
                        if chars.peek() == Some(&'\'') {
                            literal.push('\'');
                            chars.next();
                        } else {
                            break;
                        }
                    }
                }
                tokens.push(literal);
            }
            '"' | '`' | '[' => {
                let closing = if character == '[' { ']' } else { character };
                let mut name = String::new();
                while let Some(inner) = chars.next() {
                    if inner == closing {
                        // A doubled quote is an escaped one (not inside `[…]`).
                        if closing != ']' && chars.peek() == Some(&closing) {
                            chars.next();
                        } else {
                            break;
                        }
                    }
                    name.push(inner);
                }
                tokens.push(identifier(&name));
            }
            c if c.is_alphabetic() || c == '_' => {
                let mut word = String::from(c);
                while let Some(&inner) = chars.peek() {
                    if inner.is_alphanumeric() || inner == '_' || inner == '$' {
                        word.push(inner);
                        chars.next();
                    } else {
                        break;
                    }
                }
                let upper = word.to_ascii_uppercase();
                tokens.push(if KEYWORDS.contains(&upper.as_str()) {
                    upper
                } else {
                    identifier(&word)
                });
            }
            c if c.is_ascii_digit() => {
                let mut number = String::from(c);
                while let Some(&inner) = chars.peek() {
                    if inner.is_ascii_alphanumeric() || inner == '.' {
                        number.push(inner);
                        chars.next();
                    } else {
                        break;
                    }
                }
                tokens.push(number);
            }
            other => tokens.push(other.to_string()),
        }
    }
    tokens
}

#[cfg(test)]
mod tests {
    use super::{statement, table_definitions, tokens};

    fn sorted(mut lines: Vec<String>) -> Vec<String> {
        lines.sort();
        lines
    }

    #[test]
    fn spelling_is_noise() {
        let quoted = "CREATE TABLE \"T\" ( \"ID\" integer PRIMARY KEY, `a` TEXT, [b] text )";
        let bare = "create table t (id INTEGER primary key, A text, b text) -- trailing\n";
        assert_eq!(table_definitions(quoted), table_definitions(bare));
        assert_eq!(
            statement("CREATE INDEX \"i\" ON \"t\" (\"a\")"),
            statement("create index i /* c */ on T (A)")
        );
    }

    #[test]
    fn literals_stay_byte_for_byte() {
        assert_eq!(
            tokens("DEFAULT 'prod::shadow' 'it''s' '' 'NULL' 'AUTOINCREMENT'"),
            [
                "DEFAULT",
                "'prod::shadow'",
                "'it''s'",
                "''",
                "'NULL'",
                "'AUTOINCREMENT'"
            ]
        );
        assert_ne!(tokens("DEFAULT 'prod'"), tokens("DEFAULT '''prod'''"));
        assert_ne!(tokens("DEFAULT 'prod'"), tokens("DEFAULT 'Prod'"));
        // A keyword inside a literal or quoted name is not one.
        assert_eq!(
            tokens("\"AUTOINCREMENT\" 'AUTOINCREMENT'"),
            ["\"autoincrement\"", "'AUTOINCREMENT'"]
        );
        assert_eq!(
            tokens("\"a\"\"b\" `c``d` [e]"),
            ["\"a\"\"b\"", "\"c`d\"", "\"e\""]
        );
    }

    #[test]
    fn a_null_or_null_default_is_noise_but_not_null_is_not() {
        let with_null =
            "CREATE TABLE t (id integer PRIMARY KEY, a text NULL DEFAULT NULL, b text NOT NULL)";
        let reordered = "CREATE TABLE t (b text NOT NULL, a text, id integer PRIMARY KEY)";
        assert_eq!(
            sorted(table_definitions(with_null)),
            sorted(table_definitions(reordered))
        );
        for different in [
            "CREATE TABLE t (id integer PRIMARY KEY, a text NOT NULL, b text NOT NULL)",
            "CREATE TABLE t (id integer PRIMARY KEY, a text DEFAULT 'NULL', b text NOT NULL)",
            "CREATE TABLE t (id integer PRIMARY KEY, a text, b text)",
            "CREATE TABLE t (id integer PRIMARY KEY, a text CHECK (a IS NULL), b text NOT NULL)",
        ] {
            assert_ne!(
                sorted(table_definitions(different)),
                sorted(table_definitions(reordered)),
                "{different}"
            );
        }
        // A NULL inside parentheses (a check, a default expression) is kept.
        assert_eq!(
            table_definitions("CREATE TABLE t (a text CHECK (a IS NOT NULL OR NULL))"),
            [
                "def \"a\" \"text\" CHECK ( \"a\" IS NOT NULL OR NULL )",
                "options "
            ]
        );
    }

    #[test]
    fn composite_keys_keep_their_order_and_options_stay() {
        assert_ne!(
            table_definitions("CREATE TABLE t (a text, b text, PRIMARY KEY (a, b))"),
            table_definitions("CREATE TABLE t (a text, b text, PRIMARY KEY (b, a))")
        );
        assert_ne!(
            table_definitions("CREATE TABLE t (a text)"),
            table_definitions("CREATE TABLE t (a text) STRICT")
        );
    }
}
