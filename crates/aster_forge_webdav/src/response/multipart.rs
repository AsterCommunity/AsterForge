//! The `multipart/byteranges` body: opening every part and streaming them in order.

use std::pin::Pin;
use std::task::{Context, Poll};

use bytes::Bytes;
use futures::Stream;

use crate::{
    DavBackendError, DavBackendErrorKind, DavContentStream, DavDownloadOpenError,
    DavDownloadSource, DavOpenedDownload, DavPath,
};

use super::DavMultipartDownloadPlan;

pub(super) async fn open_multipart_download<Source: DavDownloadSource>(
    source: &Source,
    path: &DavPath,
    plan: DavMultipartDownloadPlan,
) -> Result<Option<DavOpenedDownload>, DavDownloadOpenError> {
    let DavMultipartDownloadPlan {
        expected_length,
        segments,
        framing,
        closing_start,
        ..
    } = plan;
    let mut parts = Vec::with_capacity(segments.len());
    for segment in segments {
        let opened = source.open_range(path, segment.range).await?;
        if opened.expected_length != segment.range.length() {
            return Err(DavDownloadOpenError::LengthMismatch {
                planned: segment.range.length(),
                opened: opened.expected_length,
            });
        }
        parts.push(DavOpenedMultipartPart {
            stream: opened.stream,
            expected_length: opened.expected_length,
            seen: 0,
            frame_start: segment.frame_start,
            frame_end: segment.frame_end,
        });
    }
    let stream = DavMultipartStream {
        parts,
        framing,
        closing_start,
        part_index: 0,
        phase: DavMultipartStreamPhase::Frame,
    };
    Ok(Some(DavOpenedDownload::new(
        Box::pin(stream),
        expected_length,
    )))
}

struct DavOpenedMultipartPart {
    stream: DavContentStream,
    expected_length: u64,
    seen: u64,
    frame_start: usize,
    frame_end: usize,
}

#[derive(Clone, Copy)]
enum DavMultipartStreamPhase {
    Frame,
    Body,
    Closing,
    Done,
}

struct DavMultipartStream {
    parts: Vec<DavOpenedMultipartPart>,
    framing: Bytes,
    closing_start: usize,
    part_index: usize,
    phase: DavMultipartStreamPhase,
}

impl Stream for DavMultipartStream {
    type Item = Result<Bytes, DavBackendError>;

    fn poll_next(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        loop {
            match this.phase {
                DavMultipartStreamPhase::Frame => {
                    let Some(part) = this.parts.get(this.part_index) else {
                        this.phase = DavMultipartStreamPhase::Closing;
                        continue;
                    };
                    let frame = this.framing.slice(part.frame_start..part.frame_end);
                    this.phase = DavMultipartStreamPhase::Body;
                    return Poll::Ready(Some(Ok(frame)));
                }
                DavMultipartStreamPhase::Body => {
                    // Frame enters Body only after it confirmed this index exists.
                    let part = &mut this.parts[this.part_index];
                    match part.stream.as_mut().poll_next(context) {
                        Poll::Pending => return Poll::Pending,
                        Poll::Ready(Some(Ok(chunk))) => {
                            if chunk.is_empty() {
                                // An empty chunk is progress without bytes. Polling the part
                                // again here would spin inside this poll for as long as the part
                                // keeps sending empty chunks, so yield and ask to be polled again.
                                context.waker().wake_by_ref();
                                return Poll::Pending;
                            }
                            let chunk_length = chunk.len() as u64;
                            if chunk_length > part.expected_length - part.seen {
                                this.phase = DavMultipartStreamPhase::Done;
                                return Poll::Ready(Some(Err(multipart_stream_error())));
                            }
                            part.seen += chunk_length;
                            return Poll::Ready(Some(Ok(chunk)));
                        }
                        Poll::Ready(Some(Err(error))) => {
                            this.phase = DavMultipartStreamPhase::Done;
                            return Poll::Ready(Some(Err(error)));
                        }
                        Poll::Ready(None) if part.seen == part.expected_length => {
                            this.part_index += 1;
                            this.phase = DavMultipartStreamPhase::Frame;
                        }
                        Poll::Ready(None) => {
                            this.phase = DavMultipartStreamPhase::Done;
                            return Poll::Ready(Some(Err(multipart_stream_error())));
                        }
                    }
                }
                DavMultipartStreamPhase::Closing => {
                    this.phase = DavMultipartStreamPhase::Done;
                    return Poll::Ready(Some(Ok(this.framing.slice(this.closing_start..))));
                }
                DavMultipartStreamPhase::Done => return Poll::Ready(None),
            }
        }
    }
}

const fn multipart_stream_error() -> DavBackendError {
    DavBackendError::new(DavBackendErrorKind::Internal)
}
