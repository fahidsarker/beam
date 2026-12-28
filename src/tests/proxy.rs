//! What can be between two devices.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, copy, split};
use tokio::net::{TcpListener, TcpStream};

use super::requests::plain_http;

pub fn contains(traffic: &[u8], text: &str) -> bool {
    traffic
        .windows(text.len())
        .any(|part| part == text.as_bytes())
}

/// Forwards connections to `target`, keeping a copy of everything in both directions.
pub async fn record_traffic(target: String) -> (String, Arc<Mutex<Vec<u8>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap().to_string();
    let traffic = Arc::new(Mutex::new(Vec::new()));
    let recorded = traffic.clone();
    tokio::spawn(async move {
        while let Ok((from, _)) = listener.accept().await {
            let to = TcpStream::connect(&target).await.unwrap();
            tokio::spawn(forward(from, to, recorded.clone()));
        }
    });
    (address, traffic)
}

/// Passes on everything between two connections, keeping a copy of it.
pub async fn forward(
    from: impl AsyncRead + AsyncWrite + Send + 'static,
    to: TcpStream,
    recorded: Arc<Mutex<Vec<u8>>>,
) {
    let (from_read, from_write) = split(from);
    let (to_read, to_write) = to.into_split();
    tokio::spawn(pass_on(to_read, from_write, recorded.clone()));
    pass_on(from_read, to_write, recorded).await;
}

async fn pass_on(
    mut from: impl AsyncRead + Unpin,
    mut to: impl AsyncWrite + Unpin,
    recorded: Arc<Mutex<Vec<u8>>>,
) {
    let mut buffer = vec![0; 64 * 1024];
    while let Ok(count @ 1..) = from.read(&mut buffer).await {
        recorded.lock().unwrap().extend(&buffer[..count]);
        if to.write_all(&buffer[..count]).await.is_err() {
            break;
        }
    }
    let _ = to.shutdown().await;
}

/// Forwards connections to `target`, but hangs up instead of passing on the reply to the first
/// upload. Also returns whether that happened.
pub async fn lose_a_reply(target: String) -> (String, Arc<AtomicBool>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap().to_string();
    let done = Arc::new(AtomicBool::new(false));
    let lost = done.clone();
    tokio::spawn(async move {
        while let Ok((mut from, _)) = listener.accept().await {
            let mut to = TcpStream::connect(&target).await.unwrap();
            let lost = lost.clone();
            tokio::spawn(async move {
                let mut start = [0; 3];
                from.read_exact(&mut start).await.unwrap();
                to.write_all(&start).await.unwrap();
                let upload = start == *b"PUT";
                if upload && !lost.swap(true, Ordering::SeqCst) {
                    let (mut from_read, _from_write) = from.split();
                    let (mut to_read, mut to_write) = to.split();
                    // The upload goes through. Its reply is read, so it was handled.
                    tokio::select! {
                        _ = copy(&mut from_read, &mut to_write) => {}
                        _ = to_read.read_exact(&mut start) => {}
                    }
                } else {
                    let _ = tokio::io::copy_bidirectional(&mut from, &mut to).await;
                }
            });
        }
    });
    (address, done)
}

/// Forwards connections to `target`, but breaks one off once `after` bytes of a reply went through.
/// Then it calls `cut`.
pub async fn cut_off(target: String, after: u64, cut: impl Fn() + Send + Sync + 'static) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap().to_string();
    let state = Arc::new((AtomicBool::new(false), cut));
    tokio::spawn(async move {
        while let Ok((mut from, _)) = listener.accept().await {
            let mut to = TcpStream::connect(&target).await.unwrap();
            let state = state.clone();
            tokio::spawn(async move {
                let (mut from_read, mut from_write) = from.split();
                let (to_read, mut to_write) = to.split();
                let (is_done, cut) = &*state;
                let limit = if is_done.load(Ordering::SeqCst) {
                    u64::MAX
                } else {
                    after
                };
                let mut reply = to_read.take(limit);
                tokio::select! {
                    // Ends without sending anything more if the limit was reached.
                    _ = copy(&mut reply, &mut from_write) => {}
                    _ = async {
                        let _ = copy(&mut from_read, &mut to_write).await;
                        std::future::pending::<()>().await;
                    } => {}
                }
                if reply.limit() == 0 && !is_done.swap(true, Ordering::SeqCst) {
                    cut();
                }
            });
        }
    });
    address
}

/// Like nginx and Cloudflare: refuses requests with a body over `limit` bytes, whether or not it
/// says so first.
pub async fn limit_uploads(target: String, limit: u64) -> String {
    use axum::Router;
    use axum::body::Body;
    use axum::extract::Request;
    use axum::http::StatusCode;
    use axum::response::{IntoResponse, Response};
    use futures_util::StreamExt;

    let http = plain_http();
    let forward = move |request: Request| async move {
        let (parts, body) = request.into_parts();
        let mut data = Vec::new();
        let mut body = body.into_data_stream();
        while let Some(piece) = body.next().await {
            data.extend(piece.unwrap());
            if data.len() as u64 > limit {
                return StatusCode::PAYLOAD_TOO_LARGE.into_response();
            }
        }
        let url = format!("http://{target}{}", parts.uri.path());
        let request = http.request(parts.method, url).headers(parts.headers);
        let request = request.header("content-length", data.len()).body(data);
        let answer = request.send().await.unwrap();
        let status = answer.status();
        Response::builder()
            .status(status)
            .body(Body::from(answer.bytes().await.unwrap()))
            .unwrap()
    };
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap().to_string();
    let router = Router::new().fallback(forward);
    tokio::spawn(async move { axum::serve(listener, router).await });
    address
}
