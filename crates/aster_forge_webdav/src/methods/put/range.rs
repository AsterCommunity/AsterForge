//! The range write both partial updates run: a `Content-Range` PUT and an `X-Update-Range`
//! PATCH.

use bytes::Bytes;
use futures::{Stream, StreamExt};
use http::StatusCode;

use crate::methods::lock::write_error_response;
use crate::ports::backend::{DavRandomWriteHandle, DavWriteMode, DavWriteOptions, DavWriteSystem};
use crate::wire::response::{
    DavBodyError, DavResponse, backend_error_response, body_error_response, no_store_empty_response,
};

/// Where a range starts in the representation the write opened.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DavRangeStart {
    /// At this byte offset from the start.
    At(u64),
    /// This many bytes before the current end (sabre/dav `bytes=-N`).
    FromEnd(u64),
    /// At the current end (sabre/dav `append`).
    End,
}

/// Opens a range write of `target`, writes `body` from the range's start, and commits it.
///
/// `length` is the number of bytes the request declared for the range; a body that yields more or
/// fewer is abandoned with 400, since the declared range and the content disagree. A start placed
/// before the beginning of the representation (`bytes=-N` with `N` beyond its length) is 416, as
/// sabre/dav answers "something wrong with the bytes". Success is 204: the representation existed
/// and the response carries no content ([RFC 9110 §15.3.5](https://www.rfc-editor.org/rfc/rfc9110#section-15.3.5)).
#[expect(
    clippy::too_many_arguments,
    reason = "the parts of one planned range write, each an input the backend needs"
)]
pub(crate) async fn write_range<W, B>(
    filesystem: &W,
    target: &W::Target,
    mode: DavWriteMode<'_, W::Metadata>,
    options: DavWriteOptions,
    start: DavRangeStart,
    length: u64,
    body: B,
    prefix: &str,
) -> DavResponse
where
    W: DavWriteSystem,
    B: Stream<Item = Result<Bytes, DavBodyError>>,
{
    let mut handle = match filesystem.open_range_write(target, mode, options).await {
        Ok(handle) => handle,
        Err(error) => return write_error_response(prefix, &error),
    };
    let current = handle.current_length();
    let offset = match start {
        DavRangeStart::At(offset) => Some(offset),
        DavRangeStart::FromEnd(back) => current.checked_sub(back),
        DavRangeStart::End => Some(current),
    };
    let Some(offset) = offset else {
        #[expect(
            clippy::let_underscore_must_use,
            reason = "nothing was committed, and the handle's contract makes dropping it clean up \
                      what a failed abort left"
        )]
        let _ = handle.abort().await;
        return no_store_empty_response(StatusCode::RANGE_NOT_SATISFIABLE);
    };
    let mut written = 0_u64;
    let mut body = std::pin::pin!(body);
    while let Some(chunk) = body.next().await {
        let failure = match chunk {
            Err(error) => Some(body_error_response(error)),
            Ok(chunk) => {
                let at = offset.saturating_add(written);
                written = written.saturating_add(u64::try_from(chunk.len()).unwrap_or(u64::MAX));
                if written > length {
                    Some(mismatch())
                } else {
                    handle
                        .write_at(at, chunk)
                        .await
                        .err()
                        .map(|error| backend_error_response(&error))
                }
            }
        };
        if let Some(response) = failure {
            // Nothing was committed; dropping the handle cleans up too.
            #[expect(
                clippy::let_underscore_must_use,
                reason = "nothing was committed, and the handle's contract makes dropping it clean up \
                          what a failed abort left"
            )]
            let _ = handle.abort().await;
            return response;
        }
    }
    if written != length {
        #[expect(
            clippy::let_underscore_must_use,
            reason = "nothing was committed, and the handle's contract makes dropping it clean up \
                      what a failed abort left"
        )]
        let _ = handle.abort().await;
        return mismatch();
    }
    match handle.finish().await {
        Ok(()) => no_store_empty_response(StatusCode::NO_CONTENT),
        Err(error) => write_error_response(prefix, &error),
    }
}

/// The body's length disagrees with the range the request declared.
fn mismatch() -> DavResponse {
    crate::wire::response::protocol_error_response(
        &crate::wire::headers::DavProtocolError::bad_request(
            "The request content does not match its declared range",
        ),
    )
}
