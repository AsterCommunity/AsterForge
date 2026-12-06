use super::{ResponseBodyError, read_reqwest_body_limited};

/// Errors produced while adapting a buffered `http` request to reqwest.
#[derive(Debug, thiserror::Error)]
pub enum BufferedHttpError {
    /// The request could not be converted or sent.
    #[error("outbound HTTP transport failed")]
    Transport(#[source] reqwest::Error),
    /// The declared or observed response body is longer than the configured limit.
    #[error("outbound HTTP response body exceeds {limit} bytes")]
    ResponseTooLarge {
        /// The limit in bytes.
        limit: usize,
    },
    /// The response stream failed before the end of the body. The source is reqwest's error with
    /// the request URL removed.
    #[error("outbound HTTP response body could not be read")]
    ResponseBody(#[source] reqwest::Error),
    /// The buffered response could not be assembled.
    #[error("outbound HTTP response could not be assembled")]
    ResponseBuild(#[source] http::Error),
}

impl From<ResponseBodyError> for BufferedHttpError {
    fn from(error: ResponseBodyError) -> Self {
        match error {
            ResponseBodyError::TooLarge { limit } => Self::ResponseTooLarge { limit },
            ResponseBodyError::Read(error) => Self::ResponseBody(error),
        }
    }
}

/// Executes an in-memory HTTP request with reqwest and buffers a strictly bounded response body.
///
/// Redirect and timeout behavior come from the supplied reqwest client. Callers retain ownership of
/// endpoint policy, user agent, status handling, and product error mapping.
///
/// # Errors
///
/// Returns a transport error when the request cannot be converted or sent, a response-body error
/// when the configured limit is exceeded or streaming fails, or a response-build error when the
/// buffered response cannot be reconstructed.
pub async fn execute_reqwest_buffered_limited(
    client: &super::HttpClient,
    request: http::Request<Vec<u8>>,
    max_response_bytes: usize,
) -> Result<http::Response<Vec<u8>>, BufferedHttpError> {
    let request = reqwest::Request::try_from(request).map_err(BufferedHttpError::Transport)?;
    let response = client
        .execute(request)
        .await
        .map_err(BufferedHttpError::Transport)?;
    let status = response.status();
    let version = response.version();
    let headers = response.headers().clone();
    let body = read_reqwest_body_limited(response, max_response_bytes)
        .await
        .map_err(BufferedHttpError::from)?;

    let mut builder = http::Response::builder().status(status).version(version);
    for (name, value) in &headers {
        builder = builder.header(name, value);
    }
    builder.body(body).map_err(BufferedHttpError::ResponseBuild)
}

#[cfg(test)]
mod tests {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    use super::{BufferedHttpError, execute_reqwest_buffered_limited};

    async fn spawn_response(response: &'static [u8]) -> std::net::SocketAddr {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("test listener should bind");
        let address = listener
            .local_addr()
            .expect("test listener should expose address");
        tokio::spawn(async move {
            let (mut socket, _) = listener
                .accept()
                .await
                .expect("test server should accept request");
            let mut buffer = [0_u8; 1024];
            let _ = socket
                .read(&mut buffer)
                .await
                .expect("test server should read request");
            socket
                .write_all(response)
                .await
                .expect("test server should write response");
        });
        address
    }

    #[tokio::test]
    async fn buffered_client_preserves_status_headers_and_body() {
        let address = spawn_response(
            b"HTTP/1.1 202 Accepted\r\nContent-Length: 4\r\nX-Test: yes\r\nConnection: close\r\n\r\nbody",
        )
        .await;
        let request = http::Request::get(format!("http://{address}/token"))
            .body(Vec::new())
            .expect("test request should build");

        let response = execute_reqwest_buffered_limited(
            &crate::test_support::builder().build().unwrap(),
            request,
            4,
        )
        .await
        .expect("bounded request should succeed");

        assert_eq!(response.status(), http::StatusCode::ACCEPTED);
        assert_eq!(response.headers()["x-test"], "yes");
        assert_eq!(response.body(), b"body");
    }

    #[tokio::test]
    async fn buffered_client_rejects_chunked_body_over_limit() {
        let address = spawn_response(
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n14\r\nsecret-response-body\r\n0\r\n\r\n",
        )
        .await;
        let request = http::Request::get(format!("http://{address}/discovery"))
            .body(Vec::new())
            .expect("test request should build");

        let error = execute_reqwest_buffered_limited(
            &crate::test_support::builder().build().unwrap(),
            request,
            4,
        )
        .await
        .expect_err("oversized body should fail");

        assert!(matches!(
            error,
            BufferedHttpError::ResponseTooLarge { limit: 4 }
        ));
        assert_eq!(
            error.to_string(),
            "outbound HTTP response body exceeds 4 bytes"
        );
        assert!(!error.to_string().contains("secret-response-body"));
        assert!(!format!("{error:?}").contains("secret-response-body"));
    }

    /// A stream that ends before its declared length is a read failure, not an oversized body.
    #[tokio::test]
    async fn buffered_client_reports_an_interrupted_body_as_a_read_failure() {
        let address = spawn_response(
            b"HTTP/1.1 200 OK\r\nContent-Length: 64\r\nConnection: close\r\n\r\npartial",
        )
        .await;
        let request = http::Request::get(format!("http://{address}/discovery?token=canary"))
            .body(Vec::new())
            .expect("test request should build");

        let error = execute_reqwest_buffered_limited(
            &crate::test_support::builder().build().unwrap(),
            request,
            1024,
        )
        .await
        .expect_err("an interrupted body should fail");

        assert!(
            matches!(error, BufferedHttpError::ResponseBody(_)),
            "{error:?}"
        );
        assert_eq!(
            error.to_string(),
            "outbound HTTP response body could not be read"
        );
        // The source is reqwest's error without the request URL.
        let source = std::error::Error::source(&error).expect("the read error is the source");
        assert!(!source.to_string().contains("canary"), "{source}");
    }
}
