//! Parser for the `WebDAV` `If` header ([RFC 4918 §10.4.2](https://www.rfc-editor.org/rfc/rfc4918#section-10.4.2)).

use super::{
    DavProtocolError, IfConditionSense, IfHeader, IfResourceGroup, IfStateCondition, IfStateList,
};

/// Parses the combined `If` field value.
pub(super) fn parse_if_value(raw: &str) -> Result<IfHeader, DavProtocolError> {
    IfHeaderParser::new(raw).parse()
}

fn normalize_lock_token(value: &str) -> String {
    value
        .trim()
        .trim_matches(|character| character == '<' || character == '>')
        .to_string()
}

/// Maximum tagged resource groups accepted in one `If` header. Transport header limits already
/// bound the bytes; this bounds the group count before evaluation allocates a per-resource entry
/// for each group.
const MAX_IF_GROUPS: usize = 1_024;

struct IfHeaderParser<'a> {
    /// The input not consumed yet.
    rest: &'a str,
}

impl<'a> IfHeaderParser<'a> {
    fn new(input: &'a str) -> Self {
        Self { rest: input }
    }

    fn parse(&mut self) -> Result<IfHeader, DavProtocolError> {
        self.skip_linear_whitespace();
        if self.is_eof() {
            return Err(DavProtocolError::bad_request("Invalid If header"));
        }

        let tagged = self.peek_char() == Some('<');
        let mut groups = Vec::new();
        if tagged {
            while !self.is_eof() {
                if groups.len() >= MAX_IF_GROUPS {
                    return Err(DavProtocolError::bad_request("Invalid If header"));
                }
                let tagged_path = self.parse_angle_value()?;
                let mut lists = Vec::new();
                loop {
                    self.skip_linear_whitespace();
                    if self.peek_char() != Some('(') {
                        break;
                    }
                    lists.push(self.parse_state_list()?);
                }
                if lists.is_empty() {
                    return Err(DavProtocolError::bad_request("Invalid If header"));
                }
                groups.push(IfResourceGroup {
                    tagged_path: Some(tagged_path),
                    lists,
                });
                self.skip_linear_whitespace();
                if self.is_eof() {
                    break;
                }
                if self.peek_char() != Some('<') {
                    return Err(DavProtocolError::bad_request("Invalid If header"));
                }
            }
        } else {
            let mut lists = Vec::new();
            while !self.is_eof() {
                lists.push(self.parse_state_list()?);
                self.skip_linear_whitespace();
                if self.peek_char() == Some('<') {
                    return Err(DavProtocolError::bad_request("Invalid If header"));
                }
            }
            groups.push(IfResourceGroup {
                tagged_path: None,
                lists,
            });
        }
        Ok(IfHeader { groups })
    }

    fn parse_state_list(&mut self) -> Result<IfStateList, DavProtocolError> {
        self.expect_char('(')?;
        let mut conditions = Vec::new();
        loop {
            self.skip_linear_whitespace();
            if let Some(after) = self.rest.strip_prefix(')') {
                self.rest = after;
                break;
            }
            if self.is_eof() {
                return Err(DavProtocolError::bad_request("Invalid If header"));
            }

            let sense = self.consume_not();
            self.skip_linear_whitespace();
            let condition = match self.peek_char() {
                Some('<') => IfStateCondition::Token {
                    value: normalize_lock_token(&self.parse_angle_value()?),
                    sense,
                },
                Some('[') => IfStateCondition::Etag {
                    value: self.parse_bracket_value()?,
                    sense,
                },
                _ => return Err(DavProtocolError::bad_request("Invalid If header")),
            };
            conditions.push(condition);
        }

        if conditions.is_empty() {
            return Err(DavProtocolError::bad_request("Invalid If header"));
        }
        Ok(IfStateList { conditions })
    }

    /// A coded-URL token: `<` + URI + `>` (RFC 4918 §10.4.2). `>` is not a URI character, so
    /// the first `>` is the token's end and a plain split is exact.
    fn parse_angle_value(&mut self) -> Result<String, DavProtocolError> {
        self.expect_char('<')?;
        let (value, after) = self
            .rest
            .split_once('>')
            .ok_or_else(|| DavProtocolError::bad_request("Invalid If header"))?;
        self.rest = after;
        let value = value.trim();
        if value.is_empty() {
            return Err(DavProtocolError::bad_request("Invalid If header"));
        }
        Ok(value.to_string())
    }

    /// An entity-tag condition: `[` entity-tag `]` (RFC 4918 §10.4.1). Linear whitespace
    /// between a bracket and the tag is accepted (the parser skips it), a deliberate relaxation
    /// of the grammar. The tag is `[ weak ] DQUOTE *etagc DQUOTE` (RFC 9110 §8.8.3), so a `]`
    /// inside the quotes is a value character: scanning to the closing DQUOTE is what keeps
    /// `["abc]def"]` one condition instead of a truncated, always-failing one (#907), and the
    /// weak `W/` prefix is accepted and kept (`%s"W/"`, case-sensitive). The value keeps the
    /// prefix and the quotes — that is the name the evaluation compares, through the weak
    /// comparison function (RFC 9110 §8.8.1), which is what RFC 4918 §10.4.4 leaves to the server
    /// (#917).
    fn parse_bracket_value(&mut self) -> Result<String, DavProtocolError> {
        self.expect_char('[')?;
        self.skip_linear_whitespace();
        let weak = self.rest.strip_prefix("W/").is_some();
        if weak && let Some((_, after_weak)) = self.rest.split_at_checked(2) {
            self.rest = after_weak;
        }
        let quoted = self.parse_quoted_etag()?;
        self.skip_linear_whitespace();
        self.expect_char(']')?;
        if weak {
            Ok(format!("W/{quoted}"))
        } else {
            Ok(quoted)
        }
    }

    /// A DQUOTE, the value up to the next DQUOTE, and the closing DQUOTE, returned with the
    /// quotes. Only an unterminated value is rejected here: the value is opaque, and an
    /// `etagc` violation can only ever fail to match, the same as any other name.
    fn parse_quoted_etag(&mut self) -> Result<String, DavProtocolError> {
        self.expect_char('"')?;
        let Some(end) = self.rest.find('"') else {
            return Err(DavProtocolError::bad_request("Invalid If header"));
        };
        let (value, after) = self
            .rest
            .split_at_checked(end)
            .ok_or_else(|| DavProtocolError::bad_request("Invalid If header"))?;
        let after = after
            .strip_prefix('"')
            .ok_or_else(|| DavProtocolError::bad_request("Invalid If header"))?;
        self.rest = after;
        Ok(format!("\"{value}\""))
    }

    fn consume_not(&mut self) -> IfConditionSense {
        let Some((candidate, after_not)) = self.rest.split_at_checked(3) else {
            return IfConditionSense::Matches;
        };
        if !candidate.eq_ignore_ascii_case("not") {
            return IfConditionSense::Matches;
        }
        if after_not.chars().next().is_some_and(|character| {
            !character.is_ascii_whitespace() && character != '<' && character != '['
        }) {
            return IfConditionSense::Matches;
        }
        self.rest = after_not;
        IfConditionSense::Not
    }

    fn expect_char(&mut self, expected: char) -> Result<(), DavProtocolError> {
        let after = self
            .rest
            .strip_prefix(expected)
            .ok_or_else(|| DavProtocolError::bad_request("Invalid If header"))?;
        self.rest = after;
        Ok(())
    }

    fn skip_linear_whitespace(&mut self) {
        self.rest = self.rest.trim_start_matches([' ', '\t', '\r', '\n']);
    }

    fn peek_char(&self) -> Option<char> {
        self.rest.chars().next()
    }

    fn is_eof(&self) -> bool {
        self.rest.is_empty()
    }
}
