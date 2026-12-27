//! GET/HEAD download planning: conditional ranges, multi-range selection, and opening.

use aster_forge_utils::http_validators::Existence;
use std::fmt::Write as _;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::SystemTime;

use aster_forge_utils::http_range::{
    HttpByteRange, HttpRangeError, parse_byte_ranges, parse_single_byte_range,
};
use bytes::Bytes;
use http::header::{
    ACCEPT_RANGES, CONTENT_ENCODING, CONTENT_LENGTH, CONTENT_RANGE, CONTENT_TYPE, IF_RANGE, RANGE,
};
use http::{HeaderMap, HeaderValue, StatusCode};

use crate::{
    methods::conditional::{
        DavConditionalOutcome, DavConditionalPlan, DavConditionalPlanError, DavConditionalResource,
        DavRangeEvaluation, plan_http_conditionals,
    },
    ports::backend::{DavDownloadOpenError, DavEntityTag, DavOpenedDownload, DavRepresentation},
    wire::request::DavMethod,
};

use super::multipart::open_multipart_download;
use super::{
    DavDownloadBody, DavDownloadPlan, DavDownloadPlanError, DavMultiRangePolicy,
    DavMultipartDownloadPlan, DavMultipartSegmentPlan, DavPlannedDownload, DavRangeLimitBehavior,
    DavResponse, no_store_empty_response, range_not_satisfiable_response,
};

/// The method of a download: HEAD plans the same response as GET, without a body (RFC 9110 §9.3.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DavDownloadMethod {
    /// `GET`.
    Get,
    /// `HEAD`.
    Head,
}

/// Plans the GET/HEAD response for `representation`, with at most one range.
///
/// The plan keeps the representation, so the bytes it opens are those its headers describe. The
/// content type is the representation's too, or `application/octet-stream` if it has none.
///
/// # Errors
///
/// Returns [`DavDownloadPlanError`] when metadata, range input, or response headers are invalid.
pub fn plan_download_response<R: DavRepresentation>(
    headers: &HeaderMap,
    method: DavDownloadMethod,
    representation: R,
) -> Result<DavDownloadPlan<R>, DavDownloadPlanError> {
    plan_representation(
        headers,
        method,
        representation,
        DavRangePlanningMode::SingleOnly,
    )
}

/// Plans the GET/HEAD response for `representation` with a bounded multi-range policy.
///
/// Every limit and the final coalescing pass are applied before [`DavPlannedDownload::open`] opens
/// a backend stream. A request containing one raw range retains the ordinary single-part path.
///
/// # Errors
///
/// Returns an error when metadata, ranges, limits, or response headers are invalid.
pub fn plan_download_response_with_multi_range<R: DavRepresentation>(
    headers: &HeaderMap,
    method: DavDownloadMethod,
    representation: R,
    policy: DavMultiRangePolicy,
) -> Result<DavDownloadPlan<R>, DavDownloadPlanError> {
    plan_representation(
        headers,
        method,
        representation,
        DavRangePlanningMode::Multi(policy),
    )
}

fn plan_representation<R: DavRepresentation>(
    headers: &HeaderMap,
    method: DavDownloadMethod,
    representation: R,
    range_mode: DavRangePlanningMode,
) -> Result<DavDownloadPlan<R>, DavDownloadPlanError> {
    let last_modified = representation.modified();
    let ResponseShell { response, body } = plan_response_shell(
        headers,
        method,
        representation.content_length(),
        representation
            .content_type()
            .filter(|content_type| !content_type.is_empty())
            .unwrap_or("application/octet-stream"),
        representation.etag().as_ref(),
        last_modified,
        range_mode,
    )?;
    Ok(DavDownloadPlan {
        response,
        download: DavPlannedDownload {
            representation,
            body,
        },
    })
}

/// Response headers and the read that belongs to them.
struct ResponseShell {
    response: DavResponse,
    body: DavDownloadBody,
}

#[derive(Clone, Copy)]
enum DavRangePlanningMode {
    SingleOnly,
    Multi(DavMultiRangePolicy),
}

enum DavRangeSelection {
    Full,
    NotSatisfiable,
    Single(HttpByteRange),
    Multipart {
        requested_range_count: usize,
        selected_length: u64,
        ranges: Vec<HttpByteRange>,
    },
}

#[expect(
    clippy::too_many_lines,
    reason = "Conditional precedence, range selection, and response headers form one RFC planning \
              transaction."
)]
fn plan_response_shell(
    headers: &HeaderMap,
    method: DavDownloadMethod,
    content_length: u64,
    content_type: &str,
    etag: Option<&DavEntityTag>,
    last_modified: Option<SystemTime>,
    range_mode: DavRangePlanningMode,
) -> Result<ResponseShell, DavDownloadPlanError> {
    let conditional = plan_http_conditionals(
        match method {
            DavDownloadMethod::Get => DavMethod::Get,
            DavDownloadMethod::Head => DavMethod::Head,
        },
        headers,
        DavConditionalResource {
            existence: Existence::Exists,
            etag,
            last_modified,
        },
    )
    .map_err(|error| match error {
        DavConditionalPlanError::Protocol(error) => DavDownloadPlanError::Protocol(error),
        DavConditionalPlanError::InvalidRepresentation => {
            DavDownloadPlanError::InvalidRepresentation
        }
    })?;
    match conditional.outcome {
        DavConditionalOutcome::Proceed => {}
        DavConditionalOutcome::NotModified => {
            let mut response = DavResponse::empty(StatusCode::NOT_MODIFIED);
            conditional.apply_response_headers(response.status, &mut response.headers);
            return Ok(ResponseShell {
                response,
                body: DavDownloadBody::Empty,
            });
        }
        DavConditionalOutcome::PreconditionFailed => {
            let mut response = no_store_empty_response(StatusCode::PRECONDITION_FAILED);
            conditional.apply_response_headers(response.status, &mut response.headers);
            return Ok(ResponseShell {
                response,
                body: DavDownloadBody::Empty,
            });
        }
    }

    let range = if conditional.range == DavRangeEvaluation::Skip || !if_range_matches(headers, etag)
    {
        DavRangeSelection::Full
    } else {
        plan_requested_range(headers, content_length, range_mode)?
    };
    let (status, response_length, response_content_type, content_range, body) = match range {
        DavRangeSelection::Single(range) => (
            StatusCode::PARTIAL_CONTENT,
            range.length(),
            header_value(content_type)?,
            Some(range.content_range_header()),
            DavDownloadBody::Range(range),
        ),
        DavRangeSelection::Multipart {
            requested_range_count,
            selected_length,
            ranges,
        } => {
            let (plan, multipart_content_type) =
                build_multipart_plan(requested_range_count, selected_length, ranges, content_type)?;
            (
                StatusCode::PARTIAL_CONTENT,
                plan.expected_length,
                multipart_content_type,
                None,
                DavDownloadBody::Multipart(plan),
            )
        }
        DavRangeSelection::Full if method == DavDownloadMethod::Head => (
            StatusCode::OK,
            content_length,
            header_value(content_type)?,
            None,
            DavDownloadBody::Empty,
        ),
        DavRangeSelection::Full => (
            StatusCode::OK,
            content_length,
            header_value(content_type)?,
            None,
            DavDownloadBody::Full {
                expected_length: content_length,
            },
        ),
        DavRangeSelection::NotSatisfiable => {
            return Ok(range_not_satisfiable_plan(content_length, &conditional));
        }
    };
    let mut response = DavResponse::empty(status);
    response
        .headers
        .insert(CONTENT_LENGTH, header_value(&response_length.to_string())?);
    response.headers.insert(CONTENT_TYPE, response_content_type);
    response
        .headers
        .insert(ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    // RFC 9110 §8.4 reserves "identity" for `Accept-Encoding`, and a sender SHOULD NOT name it
    // here. It stays because, with their default settings, actix-web's `Compress` and tower-http's
    // `CompressionLayer` compress a full 200 of most media types unless it already has a
    // `Content-Encoding` (tower-http a multipart 206 too), and neither reads
    // `Cache-Control: no-transform` (RFC 9111 §5.2.2.6). Compressed, the response would keep the
    // strong `ETag` of bytes it no longer sends, and a later `Range` request would address bytes
    // the client never received (RFC 9110 §8.8.3.3, §14).
    response
        .headers
        .insert(CONTENT_ENCODING, HeaderValue::from_static("identity"));
    if let Some(content_range) = content_range {
        response
            .headers
            .insert(CONTENT_RANGE, header_value(&content_range)?);
    }
    conditional.apply_response_headers(response.status, &mut response.headers);

    Ok(ResponseShell { response, body })
}

impl<R: DavRepresentation> DavPlannedDownload<R> {
    /// Opens the planned bytes and verifies their declared length.
    ///
    /// Full, single-range, and every final multipart segment carry their exact selected length.
    /// Multipart segments are all opened and checked before the returned stream can emit bytes; an
    /// empty body opens nothing.
    ///
    /// # Errors
    ///
    /// Returns [`DavDownloadOpenError::RepresentationGone`] when the selected version's bytes no
    /// longer exist, and another [`DavDownloadOpenError`] when an open fails or its length is
    /// inconsistent.
    pub async fn open(self) -> Result<Option<DavOpenedDownload>, DavDownloadOpenError> {
        let Self {
            representation,
            body,
        } = self;
        match body {
            DavDownloadBody::Empty => Ok(None),
            DavDownloadBody::Full { expected_length } => {
                open_exact(&representation, None, expected_length)
                    .await
                    .map(Some)
            }
            DavDownloadBody::Range(range) => {
                open_exact(&representation, Some(range), range.length())
                    .await
                    .map(Some)
            }
            DavDownloadBody::Multipart(plan) => open_multipart_download(&representation, plan)
                .await
                .map(Some),
        }
    }
}

/// Opens one body or part and checks that it declares exactly the planned length.
pub(super) async fn open_exact<R: DavRepresentation>(
    representation: &R,
    range: Option<HttpByteRange>,
    planned: u64,
) -> Result<DavOpenedDownload, DavDownloadOpenError> {
    let opened = representation.open(range).await?;
    if opened.expected_length == planned {
        Ok(opened)
    } else {
        Err(DavDownloadOpenError::LengthMismatch {
            planned,
            opened: opened.expected_length,
        })
    }
}

fn plan_requested_range(
    headers: &HeaderMap,
    content_length: u64,
    mode: DavRangePlanningMode,
) -> Result<DavRangeSelection, DavDownloadPlanError> {
    match mode {
        DavRangePlanningMode::SingleOnly => {
            let Some(value) = headers.get(RANGE) else {
                return Ok(DavRangeSelection::Full);
            };
            let Ok(raw) = value.to_str() else {
                return Ok(DavRangeSelection::NotSatisfiable);
            };
            Ok(match parse_single_byte_range(raw, content_length) {
                Ok(range) => DavRangeSelection::Single(range),
                Err(
                    HttpRangeError::UnsupportedUnit
                    | HttpRangeError::MultipleRangesUnsupported
                    | HttpRangeError::HeaderTooLong
                    | HttpRangeError::TooManyRanges,
                ) => DavRangeSelection::Full,
                Err(
                    HttpRangeError::Malformed
                    | HttpRangeError::InvalidNumber
                    | HttpRangeError::EmptyRepresentation
                    | HttpRangeError::Unsatisfiable,
                ) => DavRangeSelection::NotSatisfiable,
            })
        }
        DavRangePlanningMode::Multi(policy) => plan_multi_range(headers, content_length, policy),
    }
}

fn plan_multi_range(
    headers: &HeaderMap,
    content_length: u64,
    policy: DavMultiRangePolicy,
) -> Result<DavRangeSelection, DavDownloadPlanError> {
    let mut values = headers.get_all(RANGE).iter();
    let Some(value) = values.next() else {
        return Ok(DavRangeSelection::Full);
    };
    if values.next().is_some() {
        return Ok(DavRangeSelection::NotSatisfiable);
    }
    if value.as_bytes().len() > policy.limits.maximum_header_bytes {
        return Ok(range_limit_selection(policy.limit_behavior));
    }
    let Ok(raw) = value.to_str() else {
        return Ok(DavRangeSelection::NotSatisfiable);
    };
    let set = match parse_byte_ranges(
        raw,
        content_length,
        policy.limits.maximum_header_bytes,
        policy.limits.maximum_raw_ranges,
    ) {
        Ok(set) => set,
        Err(HttpRangeError::UnsupportedUnit) => return Ok(DavRangeSelection::Full),
        Err(HttpRangeError::HeaderTooLong | HttpRangeError::TooManyRanges) => {
            return Ok(range_limit_selection(policy.limit_behavior));
        }
        Err(
            HttpRangeError::MultipleRangesUnsupported
            | HttpRangeError::Malformed
            | HttpRangeError::InvalidNumber
            | HttpRangeError::EmptyRepresentation
            | HttpRangeError::Unsatisfiable,
        ) => return Ok(DavRangeSelection::NotSatisfiable),
    };
    let requested_range_count = set.requested_count();
    if requested_range_count == 1 {
        return Ok(set
            .ranges()
            .first()
            .copied()
            .map_or(DavRangeSelection::NotSatisfiable, DavRangeSelection::Single));
    }

    let ranges = coalesce_ranges(set.into_ranges(), policy.coalesce_gap_bytes)?;
    if ranges.len() > policy.limits.maximum_segments
        || ranges.len() > policy.limits.maximum_backend_opens
    {
        return Ok(range_limit_selection(policy.limit_behavior));
    }
    // Coalesced ranges are non-overlapping intervals in one u64-sized representation, so the sum
    // never saturates.
    let selected_length = ranges
        .iter()
        .map(|range| range.length())
        .fold(0_u64, u64::saturating_add);
    if selected_length > policy.limits.maximum_aggregate_bytes {
        return Ok(range_limit_selection(policy.limit_behavior));
    }

    Ok(DavRangeSelection::Multipart {
        requested_range_count,
        selected_length,
        ranges,
    })
}

const fn range_limit_selection(behavior: DavRangeLimitBehavior) -> DavRangeSelection {
    match behavior {
        DavRangeLimitBehavior::IgnoreRange => DavRangeSelection::Full,
        DavRangeLimitBehavior::RangeNotSatisfiable => DavRangeSelection::NotSatisfiable,
    }
}

fn coalesce_ranges(
    ranges: Vec<HttpByteRange>,
    maximum_gap: u64,
) -> Result<Vec<HttpByteRange>, DavDownloadPlanError> {
    let mut coalesced = Vec::with_capacity(ranges.len());
    for range in ranges {
        let mut start = range.start();
        let mut end = range.end();
        let mut insertion = coalesced.len();
        // Each merge can bring the range close to one already passed, so the search restarts.
        while let Some(index) = coalesced.iter().position(|candidate: &HttpByteRange| {
            ranges_are_close(start, end, candidate.start(), candidate.end(), maximum_gap)
        }) {
            let candidate = coalesced.remove(index);
            insertion = insertion.min(index);
            start = start.min(candidate.start());
            end = end.max(candidate.end());
        }
        #[expect(
            clippy::map_err_ignore,
            reason = "the merged bounds come from valid ranges of the same representation; \
                      `HttpRangeError` would only restate that it is invalid"
        )]
        let merged = HttpByteRange::new(start, end, range.total_size())
            .map_err(|_| DavDownloadPlanError::InvalidRepresentation)?;
        if insertion == coalesced.len() {
            coalesced.push(merged);
        } else {
            coalesced.insert(insertion, merged);
        }
    }
    Ok(coalesced)
}

const fn ranges_are_close(
    left_start: u64,
    left_end: u64,
    right_start: u64,
    right_end: u64,
    maximum_gap: u64,
) -> bool {
    // Each branch's condition makes the first subtraction at least 1, so nothing saturates.
    if left_end < right_start {
        right_start.saturating_sub(left_end).saturating_sub(1) <= maximum_gap
    } else if right_end < left_start {
        left_start.saturating_sub(right_end).saturating_sub(1) <= maximum_gap
    } else {
        true
    }
}

fn build_multipart_plan(
    requested_range_count: usize,
    selected_length: u64,
    ranges: Vec<HttpByteRange>,
    content_type: &str,
) -> Result<(DavMultipartDownloadPlan, HeaderValue), DavDownloadPlanError> {
    header_value(content_type)?;
    let boundary = multipart_boundary();
    let multipart_content_type =
        header_value(&format!("multipart/byteranges; boundary={boundary}"))?;
    let estimated_frame_bytes = ranges
        .len()
        .saturating_mul(
            boundary
                .len()
                .saturating_add(content_type.len())
                .saturating_add(96),
        )
        .saturating_add(boundary.len().saturating_add(8));
    let mut framing = String::with_capacity(estimated_frame_bytes);
    let mut segments = Vec::with_capacity(ranges.len());
    for (index, range) in ranges.into_iter().enumerate() {
        let frame_start = framing.len();
        if index == 0 {
            write!(framing, "--{boundary}\r\n")
        } else {
            write!(framing, "\r\n--{boundary}\r\n")
        }
        .map_err(|std::fmt::Error| DavDownloadPlanError::InvalidRepresentation)?;
        write!(
            framing,
            "Content-Type: {content_type}\r\nContent-Range: bytes {}-{}/{}\r\n\r\n",
            range.start(),
            range.end(),
            range.total_size()
        )
        .map_err(|std::fmt::Error| DavDownloadPlanError::InvalidRepresentation)?;
        segments.push(DavMultipartSegmentPlan {
            range,
            frame_start,
            frame_end: framing.len(),
        });
    }
    let closing_start = framing.len();
    write!(framing, "\r\n--{boundary}--\r\n")
        .map_err(|std::fmt::Error| DavDownloadPlanError::InvalidRepresentation)?;
    let framing = Bytes::from(framing);
    #[expect(
        clippy::map_err_ignore,
        reason = "`TryFromIntError` only says the framing exceeds `u64`"
    )]
    let framing_length =
        u64::try_from(framing.len()).map_err(|_| DavDownloadPlanError::InvalidRepresentation)?;
    let expected_length = selected_length
        .checked_add(framing_length)
        .ok_or(DavDownloadPlanError::InvalidRepresentation)?;
    Ok((
        DavMultipartDownloadPlan {
            requested_range_count,
            selected_length,
            expected_length,
            segments,
            framing,
            closing_start,
        },
        multipart_content_type,
    ))
}

/// A boundary no part's content can be expected to contain: a random UUID and a process-wide
/// sequence, never derived from the clock.
fn multipart_boundary() -> String {
    static SEQUENCE: AtomicU64 = AtomicU64::new(0);
    let sequence = SEQUENCE.fetch_add(1, Ordering::Relaxed);
    format!(
        "aster-forge-{}-{sequence:016x}",
        aster_forge_utils::id::new_uuid()
    )
}

fn if_range_matches(headers: &HeaderMap, etag: Option<&DavEntityTag>) -> bool {
    let Some(value) = headers.get(IF_RANGE) else {
        return true;
    };
    let Ok(raw) = value.to_str() else {
        return false;
    };
    let raw = raw.trim();
    if raw.starts_with('"')
        || raw
            .get(..2)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("W/"))
    {
        return strong_if_range_etag_matches(raw, etag);
    }
    // RFC 9110 §13.1.5: an HTTP-date that is not a strong validator makes the condition false.
    // §8.8.2.2: an origin server may treat Last-Modified as strong only if it reliably knows the
    // representation did not change twice within that second. The planner has only the
    // modification time, so a date is always weak here and the full representation is sent.
    false
}

/// RFC 9110 §13.1.5: If-Range compares strongly, so a weak candidate never matches, and neither
/// does a weak current tag ([`DavEntityTag::is_weak`]).
fn strong_if_range_etag_matches(candidate: &str, current: Option<&DavEntityTag>) -> bool {
    if candidate
        .get(..2)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("W/"))
    {
        return false;
    }
    let Some(candidate) = candidate
        .strip_prefix('"')
        .and_then(|value| value.strip_suffix('"'))
        .filter(|value| !value.contains('"'))
    else {
        return false;
    };
    current.is_some_and(|current| !current.is_weak() && candidate == current.as_str())
}

fn range_not_satisfiable_plan(
    content_length: u64,
    conditional: &DavConditionalPlan,
) -> ResponseShell {
    let mut response = range_not_satisfiable_response(content_length);
    conditional.apply_response_headers(response.status, &mut response.headers);
    ResponseShell {
        response,
        body: DavDownloadBody::Empty,
    }
}

fn header_value(value: &str) -> Result<HeaderValue, DavDownloadPlanError> {
    #[expect(
        clippy::map_err_ignore,
        reason = "`InvalidHeaderValue` only says the text is no header value, which \
                  `InvalidRepresentation` states"
    )]
    HeaderValue::from_str(value).map_err(|_| DavDownloadPlanError::InvalidRepresentation)
}
