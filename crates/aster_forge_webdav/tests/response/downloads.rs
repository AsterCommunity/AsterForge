//! Planned downloads and multipart streaming against a backend.

use super::*;

struct CountingWaker(AtomicUsize);

impl futures::task::ArcWake for CountingWaker {
    fn wake_by_ref(arc_self: &Arc<Self>) {
        arc_self.0.fetch_add(1, Ordering::SeqCst);
    }
}

/// An empty chunk carries no bytes, so the multipart stream must not answer it by polling the
/// part again inside the same `poll_next`: a part that keeps yielding empty chunks would spin
/// forever and starve the executor. Each empty chunk costs one inner poll, then the stream
/// yields `Pending` after asking to be woken.
#[test]
fn multipart_stream_yields_on_empty_chunks_instead_of_spinning() {
    const EMPTY_CHUNKS: usize = 64;
    let mut headers = HeaderMap::new();
    headers.insert(RANGE, HeaderValue::from_static("bytes=0-2,10-11"));
    let plan = plan_download_response_with_multi_range(
        &headers,
        false,
        20,
        "text/plain",
        None,
        representation_time(),
        generous_multi_range_policy(),
    )
    .expect("multipart plan");
    let mut first = vec![b"".as_slice(); EMPTY_CHUNKS];
    first.push(b"abc");
    let source = MultipartDownloadSource::new(vec![
        Ok(MultipartStreamSpec::bytes(3, &first)),
        Ok(MultipartStreamSpec::bytes(2, &[b"", b"de"])),
    ]);
    let path = DavPath::new("/video.mp4").expect("path");
    let mut stream = futures::executor::block_on(open_download(&source, &path, plan.body))
        .expect("backend opens")
        .expect("stream body")
        .stream;

    let wake_count = Arc::new(CountingWaker(AtomicUsize::new(0)));
    let waker = futures::task::waker(Arc::clone(&wake_count));
    let mut context = Context::from_waker(&waker);
    assert!(matches!(
        stream.as_mut().poll_next(&mut context),
        Poll::Ready(Some(Ok(_)))
    ));
    for empty in 1..=EMPTY_CHUNKS {
        let polls = source.polls.load(Ordering::SeqCst);
        assert!(stream.as_mut().poll_next(&mut context).is_pending());
        assert_eq!(source.polls.load(Ordering::SeqCst) - polls, 1);
        assert_eq!(wake_count.0.load(Ordering::SeqCst), empty);
    }

    let body = futures::executor::block_on(stream.collect::<Vec<_>>())
        .into_iter()
        .map(|chunk| chunk.expect("no stream error"))
        .flat_map(|chunk| chunk.to_vec())
        .collect::<Vec<_>>();
    let body = String::from_utf8(body).expect("UTF-8 body");
    assert!(body.starts_with("abc"), "{body}");
    assert!(body.contains("de\r\n--"), "{body}");
}

#[test]
fn planned_download_opens_full_and_range_sources_with_exact_lengths() {
    futures::executor::block_on(async {
        let path = DavPath::new("/video.mp4").expect("path");
        let source = TestDownloadSource {
            full: Ok(20),
            range: Ok(15),
            calls: AtomicUsize::new(0),
        };
        assert!(matches!(
            source.metadata(&path).await,
            Err(DavBackendError {
                kind: DavBackendErrorKind::Internal,
            })
        ));
        let full = open_download(&source, &path, full_download_body(20))
            .await
            .expect("full source should open")
            .expect("full response has a body");
        assert_eq!(full.expected_length, 20);

        let range = aster_forge_utils::http_range::HttpByteRange::new(5, 19, 20).expect("range");
        let ranged = open_download(&source, &path, DavDownloadBody::Range(range))
            .await
            .expect("range source should open")
            .expect("range response has a body");
        assert_eq!(ranged.expected_length, 15);
        assert_eq!(source.calls.load(Ordering::SeqCst), 2);
    });
}

#[test]
fn planned_download_rejects_backend_failures_and_length_drift_without_opening_empty_body() {
    futures::executor::block_on(async {
        let path = DavPath::new("/video.mp4").expect("path");
        let backend = TestDownloadSource {
            full: Err(DavBackendErrorKind::Forbidden),
            range: Ok(15),
            calls: AtomicUsize::new(0),
        };
        assert!(matches!(
            open_download(&backend, &path, full_download_body(20)).await,
            Err(DavDownloadOpenError::Backend(DavBackendError {
                kind: DavBackendErrorKind::Forbidden,
            }))
        ));

        let mismatch = TestDownloadSource {
            full: Ok(19),
            range: Ok(14),
            calls: AtomicUsize::new(0),
        };
        assert!(matches!(
            open_download(&mismatch, &path, full_download_body(20)).await,
            Err(DavDownloadOpenError::LengthMismatch {
                planned: 20,
                opened: 19,
            })
        ));
        let range = aster_forge_utils::http_range::HttpByteRange::new(5, 19, 20).expect("range");
        assert!(matches!(
            open_download(&mismatch, &path, DavDownloadBody::Range(range)).await,
            Err(DavDownloadOpenError::LengthMismatch {
                planned: 15,
                opened: 14,
            })
        ));

        let empty = TestDownloadSource {
            full: Err(DavBackendErrorKind::Internal),
            range: Err(DavBackendErrorKind::Internal),
            calls: AtomicUsize::new(0),
        };
        assert!(
            open_download(&empty, &path, DavDownloadBody::Empty)
                .await
                .expect("empty response should not open a source")
                .is_none()
        );
        assert_eq!(empty.calls.load(Ordering::SeqCst), 0);
    });
}

#[test]
fn multipart_download_opens_each_final_segment_once_and_streams_only_framing_and_bytes() {
    futures::executor::block_on(async {
        let mut headers = HeaderMap::new();
        headers.insert(RANGE, HeaderValue::from_static("bytes=0-2,10-11"));
        let plan = plan_download_response_with_multi_range(
            &headers,
            false,
            20,
            "text/plain",
            None,
            representation_time(),
            generous_multi_range_policy(),
        )
        .expect("multipart plan");
        let content_type = plan
            .response
            .headers
            .get(CONTENT_TYPE)
            .expect("multipart content type")
            .to_str()
            .expect("content type text");
        let boundary = content_type
            .strip_prefix("multipart/byteranges; boundary=")
            .expect("boundary parameter");
        assert_ne!(boundary, "");

        let source = MultipartDownloadSource::new(vec![
            Ok(MultipartStreamSpec::pending_then_bytes(
                3,
                &[b"", b"a", b"", b"bc"],
            )),
            Ok(MultipartStreamSpec::bytes(2, &[b"de"])),
        ]);
        let path = DavPath::new("/video.mp4").expect("path");
        let opened = open_download(&source, &path, plan.body)
            .await
            .expect("multipart backend opens")
            .expect("multipart body");
        assert_eq!(
            opened.expected_length,
            plan.response
                .headers
                .get(CONTENT_LENGTH)
                .unwrap()
                .to_str()
                .unwrap()
                .parse::<u64>()
                .unwrap()
        );
        assert_eq!(
            source.opened_ranges(),
            vec![
                aster_forge_utils::http_range::HttpByteRange::new(0, 2, 20).unwrap(),
                aster_forge_utils::http_range::HttpByteRange::new(10, 11, 20).unwrap(),
            ]
        );

        let body = opened
            .stream
            .map(|item| item.expect("multipart stream should complete"))
            .collect::<Vec<_>>()
            .await;
        assert!(body.iter().all(|chunk| !chunk.is_empty()));
        let mut expected = Vec::new();
        expected.extend_from_slice(
            format!(
                "--{boundary}\r\nContent-Type: text/plain\r\nContent-Range: bytes 0-2/20\r\n\r\n"
            )
            .as_bytes(),
        );
        expected.extend_from_slice(b"abc");
        expected.extend_from_slice(format!(
            "\r\n--{boundary}\r\nContent-Type: text/plain\r\nContent-Range: bytes 10-11/20\r\n\r\n"
        )
        .as_bytes());
        expected.extend_from_slice(b"de");
        expected.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
        let actual = body
            .into_iter()
            .flat_map(|chunk| chunk.to_vec())
            .collect::<Vec<_>>();
        assert_eq!(actual, expected);
    });
}

#[test]
fn multipart_backend_open_failures_happen_before_a_response_stream_is_returned() {
    futures::executor::block_on(async {
        let mut headers = HeaderMap::new();
        headers.insert(RANGE, HeaderValue::from_static("bytes=0-1,10-11"));
        let plan = plan_download_response_with_multi_range(
            &headers,
            false,
            20,
            "application/octet-stream",
            None,
            representation_time(),
            generous_multi_range_policy(),
        )
        .expect("multipart plan");
        let source = MultipartDownloadSource::new(vec![
            Ok(MultipartStreamSpec::bytes(2, &[b"ab"])),
            Err(DavBackendErrorKind::Forbidden),
        ]);
        let path = DavPath::new("/video.mp4").expect("path");
        assert!(matches!(
            open_download(&source, &path, plan.body).await,
            Err(DavDownloadOpenError::Backend(DavBackendError {
                kind: DavBackendErrorKind::Forbidden,
            }))
        ));
        assert_eq!(source.opened_ranges().len(), 2);
        assert_eq!(source.dropped_streams.load(Ordering::SeqCst), 1);
    });
}

#[test]
fn multipart_length_drift_and_stream_failures_never_pad_or_emit_a_closing_boundary() {
    futures::executor::block_on(async {
        let path = DavPath::new("/video.mp4").expect("path");
        let mut headers = HeaderMap::new();
        headers.insert(RANGE, HeaderValue::from_static("bytes=0-2,10-11"));

        let mismatch_plan = plan_download_response_with_multi_range(
            &headers,
            false,
            20,
            "text/plain",
            None,
            representation_time(),
            generous_multi_range_policy(),
        )
        .expect("multipart plan");
        let mismatch_source = MultipartDownloadSource::new(vec![
            Ok(MultipartStreamSpec::bytes(3, &[b"abc"])),
            Ok(MultipartStreamSpec::bytes(1, &[b"d"])),
        ]);
        assert!(matches!(
            open_download(&mismatch_source, &path, mismatch_plan.body).await,
            Err(DavDownloadOpenError::LengthMismatch {
                planned: 2,
                opened: 1,
            })
        ));
        assert_eq!(mismatch_source.dropped_streams.load(Ordering::SeqCst), 2);

        for spec in [
            MultipartStreamSpec::bytes(3, &[b"ab"]),
            MultipartStreamSpec::with_error(
                3,
                vec![
                    Ok(Bytes::from_static(b"ab")),
                    Err(DavBackendErrorKind::Forbidden),
                ],
            ),
            MultipartStreamSpec::with_error(3, vec![Ok(Bytes::from_static(b"abcd"))]),
        ] {
            let plan = plan_download_response_with_multi_range(
                &headers,
                false,
                20,
                "text/plain",
                None,
                representation_time(),
                generous_multi_range_policy(),
            )
            .expect("multipart plan");
            let source = MultipartDownloadSource::new(vec![
                Ok(spec),
                Ok(MultipartStreamSpec::bytes(2, &[b"de"])),
            ]);
            let opened = open_download(&source, &path, plan.body)
                .await
                .expect("backend opens")
                .expect("stream body");
            let chunks = opened.stream.collect::<Vec<_>>().await;
            assert!(chunks.iter().any(Result::is_err));
            let body = chunks
                .into_iter()
                .filter_map(Result::ok)
                .flat_map(|chunk| chunk.to_vec())
                .collect::<Vec<_>>();
            assert!(!body.windows(4).any(|window| window == b"\r\n--"));
        }
    });
}

#[test]
fn multipart_stream_drop_cancels_remaining_backend_streams_without_more_reads() {
    futures::executor::block_on(async {
        let mut headers = HeaderMap::new();
        headers.insert(RANGE, HeaderValue::from_static("bytes=0-2,10-11"));
        let plan = plan_download_response_with_multi_range(
            &headers,
            false,
            20,
            "text/plain",
            None,
            representation_time(),
            generous_multi_range_policy(),
        )
        .expect("multipart plan");
        let source = MultipartDownloadSource::new(vec![
            Ok(MultipartStreamSpec::bytes(3, &[b"abc"])),
            Ok(MultipartStreamSpec::bytes(2, &[b"de"])),
        ]);
        let path = DavPath::new("/video.mp4").expect("path");
        let opened = open_download(&source, &path, plan.body)
            .await
            .expect("backend opens")
            .expect("body");
        let mut stream = opened.stream;
        let _ = stream.next().await.expect("first framing");
        let _ = stream.next().await.expect("first body");
        drop(stream);
        assert_eq!(source.dropped_streams.load(Ordering::SeqCst), 2);
    });
}
