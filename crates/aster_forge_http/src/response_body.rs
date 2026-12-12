use crate::HttpTransportError;

/// Why [`read_reqwest_body_limited`] returned no body.
///
/// `Display` is fixed text with at most the byte limit; it never shows the body.
#[derive(Debug, thiserror::Error)]
pub enum ResponseBodyError {
    /// The declared or observed body is longer than the limit (or its length overflows `usize`).
    #[error("the response body exceeds {limit} bytes")]
    TooLarge {
        /// The limit in bytes.
        limit: usize,
    },
    /// The response stream failed before the end of the body; [`HttpTransportError::kind`]
    /// says how.
    #[error("reading the response body failed")]
    Read(#[source] HttpTransportError),
}

/// Reads a reqwest response body while enforcing a strict byte limit.
///
/// A declared `Content-Length` above `max_bytes` is rejected before streaming. The same limit is
/// enforced while reading so missing or incorrect length headers cannot bypass it.
///
/// # Errors
///
/// Returns [`ResponseBodyError::TooLarge`] when the declared or observed body exceeds
/// `max_bytes` (or its size would overflow `usize`), and [`ResponseBodyError::Read`] when the
/// response stream fails.
pub async fn read_reqwest_body_limited(
    mut response: reqwest::Response,
    max_bytes: usize,
) -> Result<Vec<u8>, ResponseBodyError> {
    let too_large = ResponseBodyError::TooLarge { limit: max_bytes };
    if response.content_length().is_some_and(|content_length| {
        usize::try_from(content_length).map_or(true, |length| length > max_bytes)
    }) {
        return Err(too_large);
    }
    let mut body = Vec::with_capacity(max_bytes.min(4096));
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|error| ResponseBodyError::Read(HttpTransportError::from(error)))?
    {
        extend_body_limited(&mut body, &chunk, max_bytes)?;
    }
    Ok(body)
}

fn extend_body_limited(
    body: &mut Vec<u8>,
    chunk: &[u8],
    max_bytes: usize,
) -> Result<(), ResponseBodyError> {
    let too_large = ResponseBodyError::TooLarge { limit: max_bytes };
    let next_len = body.len().checked_add(chunk.len()).ok_or(too_large)?;
    if next_len > max_bytes {
        return Err(ResponseBodyError::TooLarge { limit: max_bytes });
    }
    body.extend_from_slice(chunk);
    Ok(())
}

#[cfg(test)]
mod tests {
    #![expect(clippy::indexing_slicing, reason = "test code: a panic fails the test")]

    use super::{ResponseBodyError, extend_body_limited, read_reqwest_body_limited};

    /// How the test server frames the body.
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Framing {
        ContentLength,
        Chunked,
    }

    async fn response_with_body(body: &'static [u8], framing: Framing) -> reqwest::Response {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("test listener should bind");
        let addr = listener
            .local_addr()
            .expect("test listener should expose address");
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener
                .accept()
                .await
                .expect("test server should accept request");
            let mut request = Vec::new();
            let mut buffer = [0_u8; 1024];
            loop {
                let read = socket
                    .read(&mut buffer)
                    .await
                    .expect("test server should read request");
                if read == 0 {
                    break;
                }
                request.extend_from_slice(&buffer[..read]);
                if request.windows(4).any(|window| window == b"\r\n\r\n") {
                    break;
                }
            }
            if framing == Framing::Chunked {
                socket
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n",
                    )
                    .await
                    .expect("test server should write chunked headers");
                socket
                    .write_all(format!("{:x}\r\n", body.len()).as_bytes())
                    .await
                    .expect("test server should write chunk size");
                socket
                    .write_all(body)
                    .await
                    .expect("test server should write chunk");
                socket
                    .write_all(b"\r\n0\r\n\r\n")
                    .await
                    .expect("test server should finish chunked body");
            } else {
                socket
                    .write_all(
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        )
                        .as_bytes(),
                    )
                    .await
                    .expect("test server should write headers");
                socket
                    .write_all(body)
                    .await
                    .expect("test server should write body");
            }
        });
        let response = crate::test_support::builder()
            .no_proxy()
            .build()
            .unwrap()
            .get(format!("http://{addr}/"))
            .send()
            .await
            .expect("test request should succeed");
        server.await.expect("test server should finish");
        response
    }

    #[test]
    fn limited_body_accumulation_accepts_exact_limit_and_rejects_one_byte_over() {
        let mut body = Vec::new();
        extend_body_limited(&mut body, b"123", 4).expect("body below limit should be accepted");
        extend_body_limited(&mut body, b"4", 4).expect("body at exact limit should be accepted");
        let error = extend_body_limited(&mut body, b"5", 4)
            .expect_err("body over limit should be rejected");

        assert_eq!(body, b"1234");
        assert!(matches!(error, ResponseBodyError::TooLarge { limit: 4 }));
    }

    #[tokio::test]
    async fn reqwest_body_reader_enforces_exact_network_boundary() {
        let exact =
            read_reqwest_body_limited(response_with_body(b"1234", Framing::ContentLength).await, 4)
                .await
                .expect("body at exact network limit should be accepted");
        assert_eq!(exact, b"1234");

        let error =
            read_reqwest_body_limited(response_with_body(b"12345", Framing::Chunked).await, 4)
                .await
                .expect_err("body over network limit should be rejected");
        assert!(matches!(error, ResponseBodyError::TooLarge { limit: 4 }));
    }

    #[tokio::test]
    async fn reqwest_body_reader_rejects_declared_length_over_limit() {
        let error = read_reqwest_body_limited(
            response_with_body(b"12345", Framing::ContentLength).await,
            4,
        )
        .await
        .expect_err("declared content length over the limit should fail");

        assert!(matches!(error, ResponseBodyError::TooLarge { limit: 4 }));
        assert_eq!(error.to_string(), "the response body exceeds 4 bytes");
    }
}
