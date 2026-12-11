//! A server reply injected after `STARTTLS` (lettre 0.11.24): the client never sends a plaintext
//! command or starts the handshake after it. Needs a TLS backend, for the TLS parameters.

#![expect(
    clippy::arithmetic_side_effects,
    clippy::indexing_slicing,
    reason = "test code: a panic fails the test"
)]
use lettre::transport::smtp::{
    client::{AsyncSmtpConnection, AsyncTokioStream},
    extension::ClientId,
};
use std::{
    io,
    pin::Pin,
    sync::{Arc, Mutex},
    task::{Context, Poll},
};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

#[derive(Debug)]
struct ScriptedSmtp {
    response: usize,
    transcript: Arc<Mutex<Vec<u8>>>,
}

impl AsyncRead for ScriptedSmtp {
    fn poll_read(
        mut self: Pin<&mut Self>,
        _: &mut Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let responses: &[&[u8]] = &[
            b"220 localhost\r\n",
            b"250-localhost\r\n250 STARTTLS\r\n",
            b"220 Ready to start TLS\r\n250 injected reply\r\n",
        ];
        if let Some(response) = responses.get(self.response) {
            // The attack response and its injected line are deliberately returned by
            // one read, independent of TCP segmentation or thread scheduling.
            assert!(buffer.remaining() >= response.len());
            buffer.put_slice(response);
            self.response += 1;
        }
        Poll::Ready(Ok(()))
    }
}

impl AsyncWrite for ScriptedSmtp {
    fn poll_write(
        self: Pin<&mut Self>,
        _: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        self.transcript.lock().unwrap().extend_from_slice(bytes);
        Poll::Ready(Ok(bytes.len()))
    }
    fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }
    fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

impl AsyncTokioStream for ScriptedSmtp {
    fn peer_addr(&self) -> io::Result<std::net::SocketAddr> {
        Ok(([127, 0, 0, 1], 25).into())
    }
}

#[tokio::test]
async fn starttls_rejects_extra_plaintext_response_before_any_tls_handshake() {
    let transcript = Arc::new(Mutex::new(Vec::new()));
    let stream = ScriptedSmtp {
        response: 0,
        transcript: transcript.clone(),
    };
    let mut connection =
        AsyncSmtpConnection::connect_with_transport(Box::new(stream), &ClientId::default())
            .await
            .unwrap();
    let result = connection
        .starttls(
            crate::sender::tls_parameters("localhost").unwrap(),
            &ClientId::default(),
        )
        .await;
    assert!(
        format!("{:?}", result.unwrap_err()).contains("unexpected data after the STARTTLS reply")
    );
    let sent = transcript.lock().unwrap();
    assert!(sent.starts_with(b"EHLO "));
    let first_end = sent.windows(2).position(|bytes| bytes == b"\r\n").unwrap() + 2;
    assert_eq!(
        &sent[first_end..],
        b"STARTTLS\r\n",
        "no plaintext command or TLS handshake may follow the injected response"
    );
}
