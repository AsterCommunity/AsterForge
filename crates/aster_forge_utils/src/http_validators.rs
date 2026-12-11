//! Transport-neutral HTTP conditional request helpers.

use std::borrow::Cow;
use std::time::{SystemTime, UNIX_EPOCH};

use headers::{ETag, Header, IfMatch, IfNoneMatch};
use http::header::{IF_MATCH, IF_NONE_MATCH};
use http::{HeaderMap, HeaderValue};

const MAX_ETAG_LIST_ELEMENTS: usize = 128;
const MAX_HTTP_DATE_EPOCH_SECONDS: u64 = 253_402_300_799;

/// Whether the target resource has a current representation (RFC 9110 §13.1.1, §13.1.2): what
/// `If-Match: *` and `If-None-Match: *` test, and what a write that may create or replace it
/// reports.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Existence {
    /// The resource has a current representation.
    Exists,
    /// The resource has none: it is unmapped, or the write creates it.
    Missing,
}

/// Whether an entity-tag list matches the current representation, under the comparison its
/// header requires (strong for `If-Match`, weak for `If-None-Match`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EtagMatch {
    /// A listed tag, or `*` for an existing resource, matches.
    Matched,
    /// Nothing matches: no listed tag, `*` for a missing resource, or an empty list.
    NotMatched,
}

/// Whether an `If-Match` field names at least one strong entity-tag
/// ([`if_match_headers_have_strong_tag`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IfMatchStrength {
    /// At least one listed tag is strong.
    StrongTag,
    /// Only weak tags, `*`, or an empty list.
    NoStrongTag,
}

/// Errors produced while parsing HTTP validators.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum HttpValidatorError {
    /// An entity-tag list contained a malformed tag or mixed `*` with tags.
    #[error("invalid ETag list")]
    InvalidEtagList,
    /// A value was not a valid HTTP date.
    #[error("invalid HTTP date")]
    InvalidHttpDate,
}

/// Validates that a system time is representable as an HTTP date without formatting it.
///
/// # Errors
///
/// Returns [`HttpValidatorError::InvalidHttpDate`] for times before the Unix epoch or after the
/// maximum date supported by the HTTP-date representation.
pub fn validate_http_date(time: SystemTime) -> Result<(), HttpValidatorError> {
    #[expect(
        clippy::map_err_ignore,
        reason = "`SystemTimeError` only says the time precedes the epoch, which is one case of \
                  `InvalidHttpDate`; the error stays `Copy`"
    )]
    let duration = time
        .duration_since(UNIX_EPOCH)
        .map_err(|_| HttpValidatorError::InvalidHttpDate)?;
    if duration.as_secs() > MAX_HTTP_DATE_EPOCH_SECONDS {
        return Err(HttpValidatorError::InvalidHttpDate);
    }
    Ok(())
}

/// Formats a system time when it is representable by the HTTP-date implementation.
///
/// # Errors
///
/// Returns [`HttpValidatorError::InvalidHttpDate`] when `time` is outside the supported HTTP-date
/// range.
pub fn try_format_http_date(time: SystemTime) -> Result<String, HttpValidatorError> {
    validate_http_date(time)?;
    Ok(httpdate::fmt_http_date(time))
}

/// Trims and validates one entity-tag, quoting an opaque backend value when needed.
///
/// Already rendered strong and weak entity-tags are borrowed. The wildcard is a conditional
/// request token rather than an entity-tag and is therefore rejected.
///
/// # Errors
///
/// Returns [`HttpValidatorError::InvalidEtagList`] when `value` is a wildcard or cannot be rendered
/// as one valid entity-tag.
pub fn try_format_entity_tag(value: &str) -> Result<Cow<'_, str>, HttpValidatorError> {
    let value = value.trim();
    if value == "*" {
        return Err(HttpValidatorError::InvalidEtagList);
    }
    let rendered = if value.starts_with('"') || value.starts_with("W/\"") {
        Cow::Borrowed(value)
    } else {
        Cow::Owned(format!("\"{value}\""))
    };
    #[expect(
        clippy::map_err_ignore,
        reason = "the `ETag` parse error only says the tag is invalid, which the variant states"
    )]
    rendered
        .parse::<ETag>()
        .map_err(|_| HttpValidatorError::InvalidEtagList)?;
    Ok(rendered)
}

/// Parses an HTTP date into system time.
///
/// # Errors
///
/// Returns [`HttpValidatorError::InvalidHttpDate`] when `value` is not a valid HTTP date.
pub fn parse_http_date(value: &str) -> Result<SystemTime, HttpValidatorError> {
    #[expect(
        clippy::map_err_ignore,
        reason = "`httpdate::Error` only says the date is invalid, which the variant states"
    )]
    httpdate::parse_http_date(value).map_err(|_| HttpValidatorError::InvalidHttpDate)
}

/// Returns whole seconds relative to the Unix epoch, preserving pre-epoch ordering.
#[must_use]
pub fn http_date_epoch_seconds(time: SystemTime) -> i128 {
    match time.duration_since(UNIX_EPOCH) {
        Ok(duration) => i128::from(duration.as_secs()),
        // A `u64` negated always fits an `i128`, so this never saturates.
        Err(error) => i128::from(error.duration().as_secs()).saturating_neg(),
    }
}

/// Applies the strong comparison required by `If-Match`.
///
/// # Errors
///
/// Returns [`HttpValidatorError::InvalidEtagList`] when the condition or current entity-tag is
/// malformed or the condition exceeds the parser's element limit.
pub fn if_match_header_matches(
    raw: &str,
    resource: Existence,
    current_etag: Option<&str>,
) -> Result<EtagMatch, HttpValidatorError> {
    match parse_etag_list(raw.as_bytes())? {
        ParsedEtagList::Any => Ok(wildcard_match(resource)),
        ParsedEtagList::Tags(candidates) => {
            strong_candidates_match(&candidates, existing_etag(resource, current_etag))
        }
    }
}

/// Applies `If-Match` to all field lines in an HTTP header map; `None` when it has none.
///
/// # Errors
///
/// Returns [`HttpValidatorError::InvalidEtagList`] when the combined condition or current
/// entity-tag is malformed or the condition exceeds the parser's element limit.
pub fn if_match_headers_match(
    headers: &HeaderMap,
    resource: Existence,
    current_etag: Option<&str>,
) -> Result<Option<EtagMatch>, HttpValidatorError> {
    let Some(raw) = combined_header_bytes(headers, IF_MATCH) else {
        return Ok(None);
    };
    match parse_etag_list(&raw)? {
        ParsedEtagList::Any => Ok(Some(wildcard_match(resource))),
        ParsedEtagList::Tags(candidates) => {
            strong_candidates_match(&candidates, existing_etag(resource, current_etag)).map(Some)
        }
    }
}

/// Reports whether `If-Match` contains at least one strong entity-tag; `None` when it is absent.
///
/// The wildcard is a valid `If-Match` condition but is not itself an entity-tag, so it returns
/// `Some(IfMatchStrength::NoStrongTag)`. Malformed lists use the same parser and limits as
/// conditional evaluation.
///
/// # Errors
///
/// Returns [`HttpValidatorError::InvalidEtagList`] when the combined `If-Match` value is malformed
/// or exceeds the parser's element limit.
pub fn if_match_headers_have_strong_tag(
    headers: &HeaderMap,
) -> Result<Option<IfMatchStrength>, HttpValidatorError> {
    let Some(raw) = combined_header_bytes(headers, IF_MATCH) else {
        return Ok(None);
    };
    let strong = match parse_etag_list(&raw)? {
        ParsedEtagList::Any => false,
        ParsedEtagList::Tags(candidates) => candidates.iter().any(|candidate| !candidate.weak),
    };
    Ok(Some(if strong {
        IfMatchStrength::StrongTag
    } else {
        IfMatchStrength::NoStrongTag
    }))
}

/// `*` matches any current representation (RFC 9110 §13.1.1, §13.1.2).
const fn wildcard_match(resource: Existence) -> EtagMatch {
    match resource {
        Existence::Exists => EtagMatch::Matched,
        Existence::Missing => EtagMatch::NotMatched,
    }
}

/// The current entity-tag, which a missing resource never has.
const fn existing_etag(resource: Existence, current_etag: Option<&str>) -> Option<&str> {
    match resource {
        Existence::Exists => current_etag,
        Existence::Missing => None,
    }
}

fn strong_candidates_match(
    candidates: &[ParsedEntityTag],
    current_etag: Option<&str>,
) -> Result<EtagMatch, HttpValidatorError> {
    if candidates.is_empty() {
        return Ok(EtagMatch::NotMatched);
    }
    let Some(current_etag) = current_etag else {
        return Ok(EtagMatch::NotMatched);
    };
    let current = parse_entity_tag(current_etag)?;
    let matched = candidates
        .iter()
        .any(|candidate| IfMatch::from(candidate.tag.clone()).precondition_passes(&current));
    Ok(if matched {
        EtagMatch::Matched
    } else {
        EtagMatch::NotMatched
    })
}

/// Applies the weak comparison required by `If-None-Match`.
///
/// # Errors
///
/// Returns [`HttpValidatorError::InvalidEtagList`] when the condition or current entity-tag is
/// malformed or the condition exceeds the parser's element limit.
pub fn if_none_match_header_matches(
    raw: &str,
    resource: Existence,
    current_etag: Option<&str>,
) -> Result<EtagMatch, HttpValidatorError> {
    match parse_etag_list(raw.as_bytes())? {
        ParsedEtagList::Any => Ok(wildcard_match(resource)),
        ParsedEtagList::Tags(candidates) => {
            weak_candidates_match(&candidates, existing_etag(resource, current_etag))
        }
    }
}

/// Applies `If-None-Match` to all field lines in an HTTP header map; `None` when it has none.
///
/// # Errors
///
/// Returns [`HttpValidatorError::InvalidEtagList`] when the combined condition or current
/// entity-tag is malformed or the condition exceeds the parser's element limit.
pub fn if_none_match_headers_match(
    headers: &HeaderMap,
    resource: Existence,
    current_etag: Option<&str>,
) -> Result<Option<EtagMatch>, HttpValidatorError> {
    let Some(raw) = combined_header_bytes(headers, IF_NONE_MATCH) else {
        return Ok(None);
    };
    match parse_etag_list(&raw)? {
        ParsedEtagList::Any => Ok(Some(wildcard_match(resource))),
        ParsedEtagList::Tags(candidates) => {
            weak_candidates_match(&candidates, existing_etag(resource, current_etag)).map(Some)
        }
    }
}

fn weak_candidates_match(
    candidates: &[ParsedEntityTag],
    current_etag: Option<&str>,
) -> Result<EtagMatch, HttpValidatorError> {
    if candidates.is_empty() {
        return Ok(EtagMatch::NotMatched);
    }
    let Some(current_etag) = current_etag else {
        return Ok(EtagMatch::NotMatched);
    };
    let current = parse_entity_tag(current_etag)?;
    let matched = candidates
        .iter()
        .any(|candidate| !IfNoneMatch::from(candidate.tag.clone()).precondition_passes(&current));
    Ok(if matched {
        EtagMatch::Matched
    } else {
        EtagMatch::NotMatched
    })
}

enum ParsedEtagList {
    Any,
    Tags(Vec<ParsedEntityTag>),
}

struct ParsedEntityTag {
    tag: ETag,
    weak: bool,
}

fn parse_etag_list(raw: &[u8]) -> Result<ParsedEtagList, HttpValidatorError> {
    let trimmed = trim_ows(raw);
    if trimmed == b"*" {
        return Ok(ParsedEtagList::Any);
    }
    let mut tags = Vec::new();
    let mut remaining = raw;
    let mut elements = 0_usize;
    loop {
        remaining = trim_start_ows(remaining);
        while let Some(rest) = remaining.strip_prefix(b",") {
            elements = elements.saturating_add(1);
            if elements > MAX_ETAG_LIST_ELEMENTS {
                return Err(HttpValidatorError::InvalidEtagList);
            }
            remaining = trim_start_ows(rest);
        }
        if remaining.is_empty() {
            break;
        }
        elements = elements.saturating_add(1);
        if elements > MAX_ETAG_LIST_ELEMENTS {
            return Err(HttpValidatorError::InvalidEtagList);
        }
        let weak = remaining.starts_with(b"W/");
        let quoted = if weak {
            remaining.get(2..)
        } else {
            Some(remaining)
        }
        .and_then(|value| value.strip_prefix(b"\""))
        .ok_or(HttpValidatorError::InvalidEtagList)?;
        let closing = quoted
            .iter()
            .position(|byte| *byte == b'"')
            .ok_or(HttpValidatorError::InvalidEtagList)?;
        // The tag runs from `remaining`'s start through the closing quote: the opening quote, the
        // optional `W/` and the closing quote come on top of `closing` bytes of tag body.
        let consumed = closing
            .checked_add(if weak { 4 } else { 2 })
            .ok_or(HttpValidatorError::InvalidEtagList)?;
        let candidate = remaining
            .get(..consumed)
            .ok_or(HttpValidatorError::InvalidEtagList)?;
        tags.push(ParsedEntityTag {
            tag: parse_entity_tag_bytes(candidate)?,
            weak,
        });
        remaining = remaining
            .get(consumed..)
            .ok_or(HttpValidatorError::InvalidEtagList)?;
        let trimmed = trim_start_ows(remaining);
        if trimmed.is_empty() {
            break;
        }
        remaining = trimmed
            .strip_prefix(b",")
            .ok_or(HttpValidatorError::InvalidEtagList)?;
    }
    Ok(ParsedEtagList::Tags(tags))
}

fn parse_entity_tag(value: &str) -> Result<ETag, HttpValidatorError> {
    let rendered = try_format_entity_tag(value)?;
    #[expect(
        clippy::map_err_ignore,
        reason = "the `ETag` parse error only says the tag is invalid, which the variant states"
    )]
    rendered
        .parse()
        .map_err(|_| HttpValidatorError::InvalidEtagList)
}

fn parse_entity_tag_bytes(value: &[u8]) -> Result<ETag, HttpValidatorError> {
    #[expect(
        clippy::map_err_ignore,
        reason = "`InvalidHeaderValue` and the `ETag` decode error only say the tag is invalid, \
                  which the variant states"
    )]
    let value = HeaderValue::from_bytes(value).map_err(|_| HttpValidatorError::InvalidEtagList)?;
    #[expect(
        clippy::map_err_ignore,
        reason = "`InvalidHeaderValue` and the `ETag` decode error only say the tag is invalid, \
                  which the variant states"
    )]
    ETag::decode(&mut std::iter::once(&value)).map_err(|_| HttpValidatorError::InvalidEtagList)
}

fn combined_header_bytes(headers: &HeaderMap, name: http::header::HeaderName) -> Option<Vec<u8>> {
    let mut combined = Vec::new();
    let mut present = false;
    for value in &headers.get_all(name) {
        if present {
            combined.push(b',');
        }
        present = true;
        combined.extend_from_slice(value.as_bytes());
    }
    present.then_some(combined)
}

fn trim_ows(value: &[u8]) -> &[u8] {
    let mut value = trim_start_ows(value);
    while let [rest @ .., b' ' | b'\t'] = value {
        value = rest;
    }
    value
}

fn trim_start_ows(mut value: &[u8]) -> &[u8] {
    while let [b' ' | b'\t', rest @ ..] = value {
        value = rest;
    }
    value
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, UNIX_EPOCH};

    use super::{
        EtagMatch, Existence, HttpValidatorError, IfMatchStrength, MAX_ETAG_LIST_ELEMENTS,
        MAX_HTTP_DATE_EPOCH_SECONDS, http_date_epoch_seconds, if_match_header_matches,
        if_match_headers_have_strong_tag, if_match_headers_match, if_none_match_header_matches,
        if_none_match_headers_match, parse_http_date, try_format_entity_tag, try_format_http_date,
        validate_http_date,
    };
    use http::header::{IF_MATCH, IF_NONE_MATCH};
    use http::{HeaderMap, HeaderValue};
    use std::borrow::Cow;

    #[test]
    fn if_none_match_uses_weak_comparison() {
        assert_eq!(
            if_none_match_header_matches(
                r#"W/"etag-1", "etag-2""#,
                Existence::Exists,
                Some(r#""etag-1""#)
            ),
            Ok(EtagMatch::Matched)
        );
    }

    #[test]
    fn if_match_requires_strong_comparison() {
        assert_eq!(
            if_match_header_matches(r#"W/"etag-1""#, Existence::Exists, Some(r#""etag-1""#)),
            Ok(EtagMatch::NotMatched)
        );
        assert_eq!(
            if_match_header_matches(r#""etag-1""#, Existence::Exists, Some(r#""etag-1""#)),
            Ok(EtagMatch::Matched)
        );
        assert_eq!(
            if_match_header_matches(r#""etag-1""#, Existence::Exists, Some(r#"W/"etag-1""#)),
            Ok(EtagMatch::NotMatched)
        );
    }

    #[test]
    fn strong_if_match_detection_distinguishes_tags_wildcard_and_absence() {
        let mut headers = HeaderMap::new();
        assert_eq!(if_match_headers_have_strong_tag(&headers), Ok(None));

        for (raw, expected) in [
            ("*", IfMatchStrength::NoStrongTag),
            (" , ", IfMatchStrength::NoStrongTag),
            ("W/\"weak\"", IfMatchStrength::NoStrongTag),
            ("W/\"weak\", \"strong\"", IfMatchStrength::StrongTag),
            ("\"strong\"", IfMatchStrength::StrongTag),
        ] {
            headers.insert(IF_MATCH, HeaderValue::from_str(raw).expect("If-Match"));
            assert_eq!(
                if_match_headers_have_strong_tag(&headers),
                Ok(Some(expected))
            );
        }

        headers.insert(IF_MATCH, HeaderValue::from_static("bare-etag"));
        assert_eq!(
            if_match_headers_have_strong_tag(&headers),
            Err(HttpValidatorError::InvalidEtagList)
        );
    }

    #[test]
    fn opaque_backend_etags_that_start_with_weak_marker_text_are_quoted() {
        assert_eq!(
            if_match_header_matches(
                r#""W/backend-value""#,
                Existence::Exists,
                Some("W/backend-value")
            ),
            Ok(EtagMatch::Matched)
        );
        assert_eq!(
            if_none_match_header_matches(
                r#""W/backend-value""#,
                Existence::Exists,
                Some("W/backend-value")
            ),
            Ok(EtagMatch::Matched)
        );
    }

    #[test]
    fn wildcard_respects_resource_existence() {
        assert_eq!(
            if_match_header_matches("*", Existence::Exists, None),
            Ok(EtagMatch::Matched)
        );
        assert_eq!(
            if_match_header_matches("*", Existence::Missing, None),
            Ok(EtagMatch::NotMatched)
        );
        assert_eq!(
            if_none_match_header_matches("*", Existence::Exists, None),
            Ok(EtagMatch::Matched)
        );
        assert_eq!(
            if_none_match_header_matches("*", Existence::Missing, None),
            Ok(EtagMatch::NotMatched)
        );
    }

    #[test]
    fn empty_etag_lists_use_zero_member_rfc_semantics() {
        assert_eq!(
            if_none_match_header_matches(" , ", Existence::Exists, Some("etag")),
            Ok(EtagMatch::NotMatched)
        );
        assert_eq!(
            if_match_header_matches(" , ", Existence::Exists, Some("etag")),
            Ok(EtagMatch::NotMatched)
        );

        let mut headers = HeaderMap::new();
        headers.insert(IF_MATCH, HeaderValue::from_static(""));
        assert_eq!(
            if_match_headers_match(&headers, Existence::Exists, Some("etag")),
            Ok(Some(EtagMatch::NotMatched))
        );

        let mut headers = HeaderMap::new();
        headers.insert(IF_NONE_MATCH, HeaderValue::from_static(""));
        assert_eq!(
            if_none_match_headers_match(&headers, Existence::Exists, Some("etag")),
            Ok(Some(EtagMatch::NotMatched))
        );
    }

    #[test]
    fn explicit_etag_lists_do_not_match_without_a_current_validator() {
        assert_eq!(
            if_match_header_matches("\"etag-1\"", Existence::Exists, None),
            Ok(EtagMatch::NotMatched)
        );
        assert_eq!(
            if_none_match_header_matches("\"etag-1\"", Existence::Exists, None),
            Ok(EtagMatch::NotMatched)
        );
    }

    #[test]
    fn entity_tag_formatting_borrows_rendered_values_and_quotes_opaque_values() {
        assert_eq!(
            try_format_entity_tag("  \"strong\"  "),
            Ok(Cow::Borrowed("\"strong\""))
        );
        assert_eq!(
            try_format_entity_tag("W/\"weak\""),
            Ok(Cow::Borrowed("W/\"weak\""))
        );
        assert_eq!(
            try_format_entity_tag(" opaque "),
            Ok(Cow::Owned::<str>("\"opaque\"".to_owned()))
        );
    }

    #[test]
    fn entity_tag_formatting_rejects_wildcards_and_malformed_rendered_values() {
        for value in [
            "*",
            "\"unterminated",
            "W/\"unterminated",
            "\"tag\" trailing",
            "bad\netag",
        ] {
            assert_eq!(
                try_format_entity_tag(value),
                Err(HttpValidatorError::InvalidEtagList),
                "{value:?}"
            );
        }
    }

    #[test]
    fn conditions_that_do_not_need_a_current_tag_ignore_invalid_metadata() {
        for raw in ["", " , "] {
            assert_eq!(
                if_match_header_matches(raw, Existence::Exists, Some("bad\netag")),
                Ok(EtagMatch::NotMatched)
            );
            assert_eq!(
                if_none_match_header_matches(raw, Existence::Exists, Some("bad\netag")),
                Ok(EtagMatch::NotMatched)
            );
        }
        assert_eq!(
            if_match_header_matches("\"candidate\"", Existence::Missing, Some("bad\netag")),
            Ok(EtagMatch::NotMatched)
        );
        assert_eq!(
            if_none_match_header_matches("\"candidate\"", Existence::Missing, Some("bad\netag")),
            Ok(EtagMatch::NotMatched)
        );
    }

    #[test]
    fn malformed_etag_lists_are_invalid() {
        for raw in [r"etag-1", r#"*, "etag-1""#, r#""unterminated"#] {
            assert_eq!(
                if_none_match_header_matches(raw, Existence::Exists, Some(r#""etag-1""#)),
                Err(HttpValidatorError::InvalidEtagList),
                "{raw:?}"
            );
        }
    }

    #[test]
    fn recipient_list_parsing_ignores_empty_members_and_preserves_opaque_commas() {
        for raw in [
            r#", "etag-1""#,
            r#""etag-1","#,
            r#", , "etag-1", ,"#,
            r#""opaque,comma", "etag-1""#,
        ] {
            assert_eq!(
                if_none_match_header_matches(raw, Existence::Exists, Some(r#""etag-1""#)),
                Ok(EtagMatch::Matched),
                "{raw:?}"
            );
        }
        assert_eq!(
            if_match_header_matches(
                r#""opaque,comma", "other""#,
                Existence::Exists,
                Some(r#""opaque,comma""#),
            ),
            Ok(EtagMatch::Matched)
        );
    }

    #[test]
    fn repeated_field_lines_are_combined_as_one_rfc_list() {
        let mut headers = HeaderMap::new();
        headers.append(IF_MATCH, HeaderValue::from_static("\"other\""));
        headers.append(IF_MATCH, HeaderValue::from_static("\"etag-1\""));
        assert_eq!(
            if_match_headers_match(&headers, Existence::Exists, Some("etag-1")),
            Ok(Some(EtagMatch::Matched))
        );

        let mut headers = HeaderMap::new();
        headers.append(IF_NONE_MATCH, HeaderValue::from_static("\"other\""));
        headers.append(IF_NONE_MATCH, HeaderValue::from_static("W/\"etag-1\""));
        assert_eq!(
            if_none_match_headers_match(&headers, Existence::Exists, Some("etag-1")),
            Ok(Some(EtagMatch::Matched))
        );
    }

    #[test]
    fn obs_text_is_valid_inside_an_opaque_tag() {
        let mut headers = HeaderMap::new();
        headers.insert(
            IF_MATCH,
            HeaderValue::from_bytes(&[b'"', 0xff, b'"']).expect("obs-text header"),
        );
        assert_eq!(
            if_match_headers_match(&headers, Existence::Exists, Some("etag-1")),
            Ok(Some(EtagMatch::NotMatched))
        );
    }

    #[test]
    fn reasonable_empty_members_are_bounded() {
        let accepted = ",".repeat(MAX_ETAG_LIST_ELEMENTS - 1) + "\"etag-1\"";
        assert_eq!(
            if_match_header_matches(&accepted, Existence::Exists, Some("etag-1")),
            Ok(EtagMatch::Matched)
        );

        let rejected = ",".repeat(MAX_ETAG_LIST_ELEMENTS) + "\"etag-1\"";
        assert_eq!(
            if_match_header_matches(&rejected, Existence::Exists, Some("etag-1")),
            Err(HttpValidatorError::InvalidEtagList)
        );

        let empty_only = ",".repeat(MAX_ETAG_LIST_ELEMENTS + 1);
        assert_eq!(
            if_match_header_matches(&empty_only, Existence::Exists, Some("etag-1")),
            Err(HttpValidatorError::InvalidEtagList)
        );
    }

    #[test]
    fn http_dates_round_trip_and_reject_invalid_values() {
        let time = UNIX_EPOCH + Duration::from_secs(784_111_777);
        let formatted = try_format_http_date(time).expect("a time in the HTTP-date range");

        assert_eq!(formatted, "Sun, 06 Nov 1994 08:49:37 GMT");
        assert_eq!(parse_http_date(&formatted), Ok(time));
        assert_eq!(
            parse_http_date("not a date"),
            Err(HttpValidatorError::InvalidHttpDate)
        );
        assert_eq!(validate_http_date(time), Ok(()));
        assert_eq!(
            try_format_http_date(UNIX_EPOCH - Duration::from_secs(1)),
            Err(HttpValidatorError::InvalidHttpDate)
        );
        assert_eq!(
            validate_http_date(UNIX_EPOCH - Duration::from_secs(1)),
            Err(HttpValidatorError::InvalidHttpDate)
        );
        assert_eq!(
            try_format_http_date(UNIX_EPOCH + Duration::from_secs(MAX_HTTP_DATE_EPOCH_SECONDS + 1),),
            Err(HttpValidatorError::InvalidHttpDate)
        );
        assert_eq!(
            validate_http_date(UNIX_EPOCH + Duration::from_secs(MAX_HTTP_DATE_EPOCH_SECONDS + 1),),
            Err(HttpValidatorError::InvalidHttpDate)
        );
    }

    #[test]
    fn epoch_seconds_preserve_pre_epoch_ordering() {
        assert_eq!(http_date_epoch_seconds(UNIX_EPOCH), 0);
        assert_eq!(
            http_date_epoch_seconds(UNIX_EPOCH + Duration::from_secs(2)),
            2
        );
        assert_eq!(
            http_date_epoch_seconds(UNIX_EPOCH - Duration::from_secs(2)),
            -2
        );
    }
}
