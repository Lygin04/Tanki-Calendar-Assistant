use reqwest::{StatusCode, Url};
use std::time::Duration;
use tanki_calendar::http::{ReadClient, ReadError};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
    task::JoinHandle,
};
use tokio_util::sync::CancellationToken;

async fn server<const N: usize>(responses: [&'static str; N]) -> (Url, JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap())
        .parse()
        .unwrap();
    let server = tokio::spawn(async move {
        for response in responses {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            loop {
                request.push(stream.read_u8().await.unwrap());
                if request.ends_with(b"\r\n\r\n") {
                    break;
                }
            }
            assert!(request.starts_with(b"GET / HTTP/1.1\r\n"));
            stream.write_all(response.as_bytes()).await.unwrap();
            stream.shutdown().await.unwrap();
        }
    });
    (url, server)
}

#[tokio::test]
async fn honors_retry_after_and_recovers_on_a_successful_read() {
    let (url, server) = server([
        "HTTP/1.1 429 Too Many Requests\r\nRetry-After: 2\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        "HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
    ]).await;
    let client = ReadClient::new(Duration::from_secs(5), 3).unwrap();
    let start = tokio::time::Instant::now();
    let response = client.get(&url, &CancellationToken::new()).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert!(start.elapsed() >= Duration::from_secs(2));
    server.await.unwrap();
}

#[tokio::test]
async fn authorization_failure_and_excessive_retry_after_are_terminal() {
    let client = ReadClient::new(Duration::from_secs(2), 3).unwrap();
    let cancel = CancellationToken::new();
    for (response, failure) in [
        (
            "HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            ReadError::AuthenticationRequired,
        ),
        (
            "HTTP/1.1 429 Too Many Requests\r\nRetry-After: 3600\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            ReadError::Http(StatusCode::TOO_MANY_REQUESTS),
        ),
    ] {
        let (url, server) = server([response]).await;
        assert_eq!(
            client.get(&url, &cancel).await.unwrap_err().to_string(),
            failure.to_string()
        );
        server.await.unwrap();
    }
}

#[tokio::test]
async fn cancellation_interrupts_a_pending_network_read() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap())
        .parse()
        .unwrap();
    let token = CancellationToken::new();
    let cancel = token.clone();
    let incoming = tokio::spawn(async move {
        let (_socket, _) = listener.accept().await.unwrap();
        cancel.cancel();
    });
    let client = ReadClient::new(Duration::from_secs(5), 3).unwrap();
    assert!(matches!(
        client.get(&url, &token).await,
        Err(ReadError::Cancelled)
    ));
    incoming.await.unwrap();
}

#[tokio::test]
async fn retries_a_transient_timeout() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap())
        .parse()
        .unwrap();
    let incoming = tokio::spawn(async move {
        let (_first, _) = listener.accept().await.unwrap();
        let (mut second, _) = listener.accept().await.unwrap();
        let mut request = Vec::new();
        while !request.ends_with(b"\r\n\r\n") {
            request.push(second.read_u8().await.unwrap());
        }
        second
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
            .await
            .unwrap();
        second.shutdown().await.unwrap();
    });
    let client = ReadClient::new(Duration::from_millis(500), 2).unwrap();
    let response = client.get(&url, &CancellationToken::new()).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    incoming.await.unwrap();
}
