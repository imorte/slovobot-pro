#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ReadLimitedError {
    #[error("response body exceeds byte limit")]
    TooLarge,
    #[error("response body read timed out: {0}")]
    Timeout(String),
    #[error("response body read failed: {0}")]
    Transport(String),
}

impl ReadLimitedError {
    pub const fn error_code(&self) -> &'static str {
        match self {
            Self::TooLarge => "response_too_large",
            Self::Timeout(_) => "timeout",
            Self::Transport(_) => "network",
        }
    }
}

/// Read an HTTP response body up to `max_bytes`, aborting early if exceeded (gzip/payload bomb defense).
pub async fn read_response_bytes_limited(
    mut resp: reqwest::Response,
    max_bytes: usize,
) -> Result<Vec<u8>, ReadLimitedError> {
    if let Some(len) = resp.content_length()
        && len > max_bytes as u64
    {
        return Err(ReadLimitedError::TooLarge);
    }
    let init_cap = resp
        .content_length()
        .map(|l| (l as usize).min(max_bytes))
        .unwrap_or(8192);
    let mut buf = Vec::with_capacity(init_cap);
    loop {
        match resp.chunk().await {
            Ok(Some(chunk)) => {
                if buf.len().saturating_add(chunk.len()) > max_bytes {
                    return Err(ReadLimitedError::TooLarge);
                }
                buf.extend_from_slice(&chunk);
            }
            Ok(None) => break,
            Err(err) => {
                let is_timeout = err.is_timeout();
                let msg = err.without_url().to_string();
                return Err(if is_timeout {
                    ReadLimitedError::Timeout(msg)
                } else {
                    ReadLimitedError::Transport(msg)
                });
            }
        }
    }
    Ok(buf)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::future::Future;
    use std::time::Duration;

    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// One-shot loopback server on `127.0.0.1:0` that reads the request head
    /// before invoking `handler`, avoiding TCP RST on unread receive buffers.
    async fn spawn_loopback_server<F, Fut>(
        handler: F,
    ) -> (std::net::SocketAddr, tokio::task::JoinHandle<()>)
    where
        F: FnOnce(tokio::net::TcpStream) -> Fut + Send + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let Ok((mut stream, _peer)) = listener.accept().await else {
                return;
            };
            let mut req_buf = [0u8; 1024];
            let mut total = 0usize;
            while total < req_buf.len() {
                match stream.read(&mut req_buf[total..]).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        total += n;
                        if req_buf[..total].windows(4).any(|w| w == b"\r\n\r\n") {
                            break;
                        }
                    }
                }
            }
            handler(stream).await;
        });
        (addr, server)
    }

    #[tokio::test]
    async fn reads_body_within_limit() {
        let (addr, server) = spawn_loopback_server(|mut stream| async move {
            let _ = stream
                .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 5\r\n\r\nhello")
                .await;
            let _ = stream.shutdown().await;
        })
        .await;
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let resp = client.get(format!("http://{addr}/")).send().await.unwrap();
        let body = read_response_bytes_limited(resp, 1024).await.unwrap();
        assert_eq!(body, b"hello");
        server.await.unwrap();
    }

    #[tokio::test]
    async fn rejects_content_length_over_limit() {
        let (addr, server) = spawn_loopback_server(|mut stream| async move {
            let _ = stream
                .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 64\r\n\r\n")
                .await;
            let _ = stream.write_all(&[b'x'; 64]).await;
            let _ = stream.shutdown().await;
        })
        .await;
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let resp = client.get(format!("http://{addr}/")).send().await.unwrap();
        let err = read_response_bytes_limited(resp, 32).await.unwrap_err();
        assert_eq!(err, ReadLimitedError::TooLarge);
        assert_eq!(err.error_code(), "response_too_large");
        server.await.unwrap();
    }

    #[tokio::test]
    async fn rejects_streamed_body_over_limit() {
        let (addr, server) = spawn_loopback_server(|mut stream| async move {
            let _ = stream
                .write_all(b"HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\n\r\n")
                .await;
            // Chunk size 0x40 = 64 bytes: the 32-byte limit must trip on the
            // stream itself, with no Content-Length header in sight.
            let _ = stream.write_all(b"40\r\n").await;
            let _ = stream.write_all(&[b'x'; 64]).await;
            let _ = stream.write_all(b"\r\n0\r\n\r\n").await;
            let _ = stream.shutdown().await;
        })
        .await;
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let resp = client.get(format!("http://{addr}/")).send().await.unwrap();
        let err = read_response_bytes_limited(resp, 32).await.unwrap_err();
        assert_eq!(err, ReadLimitedError::TooLarge);
        server.await.unwrap();
    }

    #[tokio::test]
    async fn classifies_body_timeout_separately_from_too_large() {
        let (addr, server) = spawn_loopback_server(|mut stream| async move {
            // Content-Length: 100, but only 10 bytes land and then the server
            // stays silent for 2s: the 500ms request deadline must expire
            // mid-body, which is a timeout, not a size-limit rejection.
            let _ = stream
                .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 100\r\n\r\n0123456789")
                .await;
            tokio::time::sleep(Duration::from_secs(2)).await;
            let _ = stream.write_all(&[b'y'; 90]).await;
            let _ = stream.shutdown().await;
        })
        .await;
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let resp = client
            .get(format!("http://{addr}/"))
            .timeout(Duration::from_millis(500))
            .send()
            .await
            .unwrap();
        let err = read_response_bytes_limited(resp, 1024).await.unwrap_err();
        assert!(matches!(err, ReadLimitedError::Timeout(_)));
        assert_eq!(err.error_code(), "timeout");
        server.abort();
    }

    #[tokio::test]
    async fn classifies_truncated_body_as_transport_error() {
        let (addr, server) = spawn_loopback_server(|mut stream| async move {
            // Content-Length: 100, socket closed after 5 bytes: a truncated
            // body is a transport error, not a timeout.
            let _ = stream
                .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 100\r\n\r\n01234")
                .await;
            let _ = stream.shutdown().await;
        })
        .await;
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let resp = client.get(format!("http://{addr}/")).send().await.unwrap();
        let err = read_response_bytes_limited(resp, 1024).await.unwrap_err();
        assert!(matches!(err, ReadLimitedError::Transport(_)));
        assert_eq!(err.error_code(), "network");
        server.await.unwrap();
    }
}
