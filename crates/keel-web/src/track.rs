//! Counts the requests for the metrics.

use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Instant;

use axum::body::Body;
use axum::extract::{MatchedPath, Request, State};
use axum::http::Method;
use axum::middleware::Next;
use axum::response::Response;
use bytes::Bytes;
use http_body::{Frame, SizeHint};

use crate::AppState;

/// Counts requests and their durations, by route pattern.
pub(crate) async fn track(State(state): State<AppState>, req: Request, next: Next) -> Response {
    let mut request = Tracked {
        method: req.method().clone(),
        route: req.extensions().get::<MatchedPath>().map_or("unmatched", |p| p.as_str()).to_owned(),
        started: Instant::now(),
        status: None,
        state,
    };
    let res = next.run(req).await;
    request.status = Some(res.status().as_u16());
    res.map(|body| Body::new(TrackedBody { body, _request: request }))
}

/// A request, which is over when this is dropped: when all of the answer was
/// sent (git's answers and downloads begin at once, and take their time), or
/// when the client went away.
struct Tracked {
    state: AppState,
    method: Method,
    route: String,
    started: Instant,
    /// Of the answer, if there was one.
    status: Option<u16>,
}

impl Drop for Tracked {
    fn drop(&mut self) {
        // As nginx logs requests that nobody waited for.
        let status = self.status.unwrap_or(if std::thread::panicking() { 500 } else { 499 });
        self.state.core.metrics().http_request(self.method.as_str(), &self.route, status, self.started.elapsed().as_secs_f64());
    }
}

struct TrackedBody {
    body: Body,
    _request: Tracked,
}

impl http_body::Body for TrackedBody {
    type Data = Bytes;
    type Error = axum::Error;

    fn poll_frame(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Result<Frame<Bytes>, axum::Error>>> {
        Pin::new(&mut self.body).poll_frame(cx)
    }

    fn is_end_stream(&self) -> bool {
        self.body.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.body.size_hint()
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use axum::middleware::from_fn_with_state;
    use axum::routing::get;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};
    use tokio_util::io::ReaderStream;

    use super::*;
    use crate::tests::Site;

    /// Answers take as long as the client does, and some clients leave.
    #[tokio::test]
    async fn requests_until_they_are_over() {
        let site = Site::start("tracked", |_| {}).await;
        let app = axum::Router::new()
            .route("/large", get(|| async { Body::from_stream(ReaderStream::new(tokio::io::repeat(b'x').take(64 << 20))) }))
            .route("/waits", get(std::future::pending::<()>))
            .layer(from_fn_with_state(site.state.clone(), track));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let ask = async |path: &str| {
            let mut client = TcpStream::connect(addr).await.unwrap();
            let request = format!("GET {path} HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n");
            client.write_all(request.as_bytes()).await.unwrap();
            client
        };
        let counted = async |line: &str| site.state.core.metrics_text().await.unwrap().contains(line);
        let until = async |line: &str| {
            tokio::time::timeout(Duration::from_secs(20), async {
                while !counted(line).await {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            })
            .await
            .unwrap_or_else(|_| panic!("no {line}"));
        };

        let mut client = ask("/large").await;
        let mut answer = vec![0; 1024];
        client.read_exact(&mut answer).await.unwrap();
        assert!(answer.starts_with(b"HTTP/1.1 200 OK\r\n"));
        assert!(!counted("/large").await, "it isn't over yet");
        client.read_to_end(&mut answer).await.unwrap();
        assert!(answer.len() > 64 << 20);
        until("keel_http_requests_total{method=\"GET\",route=\"/large\",status=\"200\"} 1").await;
        until("keel_http_request_duration_seconds_count{route=\"/large\"} 1").await;

        let client = ask("/waits").await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(!counted("/waits").await);
        drop(client);
        until("keel_http_requests_total{method=\"GET\",route=\"/waits\",status=\"499\"} 1").await;
    }
}
