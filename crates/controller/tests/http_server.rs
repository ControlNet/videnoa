use std::net::{Ipv4Addr, SocketAddr};
use std::time::{Duration, Instant};

use axum::extract::ConnectInfo;
use axum::routing::{get, post};
use axum::Router;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{oneshot, Notify};
use videnoa_controller::http_server::{HttpServer, CONNECTION_DRAIN_TIMEOUT, HEADER_READ_TIMEOUT};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

const TEST_HEADER_TIMEOUT: Duration = Duration::from_millis(200);
const CLOSE_BOUND: Duration = Duration::from_secs(2);

async fn bind() -> TestResult<(TcpListener, SocketAddr)> {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
    let address = listener.local_addr()?;
    Ok((listener, address))
}

async fn read_until_closed(stream: &mut TcpStream) -> TestResult<Vec<u8>> {
    let mut received = Vec::new();
    match tokio::time::timeout(CLOSE_BOUND, stream.read_to_end(&mut received)).await {
        Ok(Ok(_)) => Ok(received),
        // A reset also proves the server dropped the socket.
        Ok(Err(error)) if error.kind() == std::io::ErrorKind::ConnectionReset => Ok(received),
        Ok(Err(error)) => Err(error.into()),
        Err(_) => Err("server kept the connection open".into()),
    }
}

async fn request(stream: &mut TcpStream, head: &str) -> TestResult<String> {
    stream.write_all(head.as_bytes()).await?;
    let response = read_until_closed(stream).await?;
    Ok(String::from_utf8(response)?)
}

#[test]
fn production_header_read_timeout_is_thirty_seconds() {
    assert_eq!(HEADER_READ_TIMEOUT, Duration::from_secs(30));
}

#[tokio::test]
async fn incomplete_request_head_is_closed_after_header_timeout() -> TestResult {
    // Given: a server whose request-head deadline is short.
    let (listener, address) = bind().await?;
    let server = tokio::spawn(
        HttpServer::new(listener, Router::new().route("/", get(|| async { "ok" })))
            .header_read_timeout(TEST_HEADER_TIMEOUT)
            .serve(),
    );

    // When: a peer sends a request head that never terminates.
    let mut stream = TcpStream::connect(address).await?;
    stream.write_all(b"GET / HTTP/1.1\r\nHost: x\r\n").await?;
    let started = Instant::now();

    // Then: the server closes the socket instead of waiting forever.
    let received = read_until_closed(&mut stream).await?;
    server.abort();
    assert!(started.elapsed() >= TEST_HEADER_TIMEOUT / 2);
    assert!(!String::from_utf8_lossy(&received).starts_with("HTTP/1.1 200"));
    Ok(())
}

#[tokio::test]
async fn complete_request_is_served_with_peer_connect_info() -> TestResult {
    // Given: a route that echoes the peer address from ConnectInfo.
    let (listener, address) = bind().await?;
    let router = Router::new().route(
        "/peer",
        get(|ConnectInfo(peer): ConnectInfo<SocketAddr>| async move { peer.to_string() }),
    );
    let server = tokio::spawn(
        HttpServer::new(listener, router)
            .header_read_timeout(TEST_HEADER_TIMEOUT)
            .serve(),
    );

    // When: a peer sends a complete request.
    let mut stream = TcpStream::connect(address).await?;
    let peer = stream.local_addr()?;
    let response = request(
        &mut stream,
        "GET /peer HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n",
    )
    .await?;
    server.abort();

    // Then: it is answered and the handler saw the real peer address.
    assert!(response.starts_with("HTTP/1.1 200"), "{response}");
    assert!(response.ends_with(&peer.to_string()), "{response}");
    Ok(())
}

#[tokio::test]
async fn header_timeout_does_not_bound_slow_bodies_or_handlers() -> TestResult {
    // Given: a handler that outlives the header deadline before responding.
    let (listener, address) = bind().await?;
    let router = Router::new().route(
        "/upload",
        post(|body: String| async move {
            tokio::time::sleep(TEST_HEADER_TIMEOUT * 3).await;
            body
        }),
    );
    let server = tokio::spawn(
        HttpServer::new(listener, router)
            .header_read_timeout(TEST_HEADER_TIMEOUT)
            .serve(),
    );

    // When: the head arrives promptly but the body trickles in after the deadline.
    let mut stream = TcpStream::connect(address).await?;
    stream
        .write_all(
            b"POST /upload HTTP/1.1\r\nHost: x\r\nConnection: close\r\nContent-Length: 4\r\n\r\nab",
        )
        .await?;
    tokio::time::sleep(TEST_HEADER_TIMEOUT * 3).await;
    let response = request(&mut stream, "cd").await?;
    server.abort();

    // Then: only the request head was bounded.
    assert!(response.starts_with("HTTP/1.1 200"), "{response}");
    assert!(response.ends_with("abcd"), "{response}");
    Ok(())
}

#[tokio::test]
async fn graceful_shutdown_stops_accepting_and_drains_in_flight_requests() -> TestResult {
    // Given: one in-flight request parked in its handler and one idle connection.
    let (listener, address) = bind().await?;
    let entered = std::sync::Arc::new(Notify::new());
    let release = std::sync::Arc::new(Notify::new());
    let router = Router::new().route(
        "/slow",
        get({
            let entered = entered.clone();
            let release = release.clone();
            move || async move {
                entered.notify_one();
                release.notified().await;
                "drained"
            }
        }),
    );
    let (signal, stop) = oneshot::channel::<()>();
    let mut server = tokio::spawn(
        HttpServer::new(listener, router)
            .header_read_timeout(TEST_HEADER_TIMEOUT)
            .serve_with_graceful_shutdown(async move {
                let _ = stop.await;
            }),
    );
    let mut in_flight = TcpStream::connect(address).await?;
    in_flight
        .write_all(b"GET /slow HTTP/1.1\r\nHost: x\r\n\r\n")
        .await?;
    tokio::time::timeout(CLOSE_BOUND, entered.notified()).await?;
    let mut idle = TcpStream::connect(address).await?;

    // When: shutdown is signalled.
    signal.send(()).map_err(|()| "server dropped the signal")?;

    // Then: new connections are refused, the idle one closes, and the server waits.
    let deadline = Instant::now() + CLOSE_BOUND;
    while TcpStream::connect(address).await.is_ok() {
        assert!(Instant::now() < deadline, "listener still accepting");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    read_until_closed(&mut idle).await?;
    assert!(tokio::time::timeout(TEST_HEADER_TIMEOUT, &mut server)
        .await
        .is_err());

    // Then: the in-flight request completes and the server returns.
    release.notify_one();
    let response = String::from_utf8(read_until_closed(&mut in_flight).await?)?;
    assert!(response.starts_with("HTTP/1.1 200"), "{response}");
    assert!(response.ends_with("drained"), "{response}");
    tokio::time::timeout(CLOSE_BOUND, server).await???;
    Ok(())
}

#[test]
fn production_connection_drain_timeout_is_ten_seconds() {
    assert_eq!(CONNECTION_DRAIN_TIMEOUT, Duration::from_secs(10));
}

#[tokio::test]
async fn graceful_shutdown_abandons_a_stalled_body_after_the_drain_timeout() -> TestResult {
    // Given: a handler that waits for a request body.
    let (listener, address) = bind().await?;
    let router = Router::new().route("/upload", post(|body: String| async move { body }));
    let (signal, stop) = oneshot::channel::<()>();
    let server = tokio::spawn(
        HttpServer::new(listener, router)
            .header_read_timeout(TEST_HEADER_TIMEOUT)
            .connection_drain_timeout(TEST_HEADER_TIMEOUT)
            .serve_with_graceful_shutdown(async move {
                let _ = stop.await;
            }),
    );

    // When: a peer promises a body it never sends and shutdown is signalled.
    let mut stream = TcpStream::connect(address).await?;
    stream
        .write_all(b"POST /upload HTTP/1.1\r\nHost: x\r\nContent-Length: 100\r\n\r\na")
        .await?;
    tokio::time::sleep(TEST_HEADER_TIMEOUT).await;
    signal.send(()).map_err(|()| "server dropped the signal")?;

    // Then: the server stops waiting for that connection and returns.
    tokio::time::timeout(CLOSE_BOUND, server).await???;
    drop(stream);
    Ok(())
}

#[tokio::test]
async fn graceful_shutdown_drops_a_handler_still_running_after_the_drain_timeout() -> TestResult {
    // Given: a handler that never finishes and records when it is dropped.
    struct Dropped(std::sync::Arc<std::sync::atomic::AtomicBool>);
    impl Drop for Dropped {
        fn drop(&mut self) {
            self.0.store(true, std::sync::atomic::Ordering::SeqCst);
        }
    }
    let (listener, address) = bind().await?;
    let dropped = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let started = std::sync::Arc::new(Notify::new());
    let router = Router::new().route(
        "/stuck",
        get({
            let dropped = std::sync::Arc::clone(&dropped);
            let started = std::sync::Arc::clone(&started);
            move || async move {
                let _guard = Dropped(dropped);
                started.notify_one();
                std::future::pending::<()>().await;
            }
        }),
    );
    let (signal, stop) = oneshot::channel::<()>();
    let server = tokio::spawn(
        HttpServer::new(listener, router)
            .connection_drain_timeout(TEST_HEADER_TIMEOUT)
            .serve_with_graceful_shutdown(async move {
                let _ = stop.await;
            }),
    );
    let mut stream = TcpStream::connect(address).await?;
    stream
        .write_all(b"GET /stuck HTTP/1.1\r\nHost: x\r\n\r\n")
        .await?;
    tokio::time::timeout(CLOSE_BOUND, started.notified()).await?;

    // When: shutdown is signalled and the drain timeout passes.
    signal.send(()).map_err(|()| "server dropped the signal")?;
    tokio::time::timeout(CLOSE_BOUND, server).await???;

    // Then: the connection was closed and its handler dropped.
    assert!(dropped.load(std::sync::atomic::Ordering::SeqCst));
    let mut rest = Vec::new();
    tokio::time::timeout(CLOSE_BOUND, stream.read_to_end(&mut rest)).await??;
    Ok(())
}

#[tokio::test]
async fn http2_prior_knowledge_is_not_served() -> TestResult {
    // Given: a server; no client of ours speaks cleartext HTTP/2 (h2c).
    let (listener, address) = bind().await?;
    let server = tokio::spawn(
        HttpServer::new(listener, Router::new().route("/", get(|| async { "ok" })))
            .header_read_timeout(TEST_HEADER_TIMEOUT)
            .serve(),
    );

    // When: a peer opens with the HTTP/2 connection preface.
    let mut stream = TcpStream::connect(address).await?;
    stream
        .write_all(b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n")
        .await?;

    // Then: the server never answers with an HTTP/2 SETTINGS frame (frame
    // type 0x4 at byte 3), so h2c cannot bypass the request-head deadline.
    let received = read_until_closed(&mut stream).await?;
    server.abort();
    assert!(
        received.len() < 4 || received[3] != 0x4,
        "server spoke HTTP/2: {received:02x?}"
    );
    Ok(())
}
