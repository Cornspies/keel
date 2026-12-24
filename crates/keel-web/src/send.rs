//! Pages and lists on their way to whoever asked for them. Most take a few
//! dozen kilobytes, but the page of a long file takes megabytes, and many
//! of those can be on their way at once, for as long as it takes to read
//! them. So they're made in parts, each of which is let go once it's sent,
//! and the large ones share a limited amount of memory.

use std::collections::VecDeque;
use std::convert::Infallible;
use std::pin::Pin;
use std::sync::{Arc, LazyLock};
use std::task::{Context, Poll};

use askama::Template;
use axum::http::{HeaderValue, header};
use axum::response::{IntoResponse, Response};
use bytes::Bytes;
use http_body::{Frame, SizeHint};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use crate::error::{AppError, AppResult};

/// How large a part is, in bytes.
const PART: usize = 64 * 1024;
/// So many parts can always be made: the others are what's limited.
const FREE_PARTS: usize = 16;

/// How many more there can be of everything together: an eighth of the
/// memory.
static MORE_PARTS: LazyLock<Arc<Semaphore>> = LazyLock::new(|| {
    let bytes = keel_git::total_memory().map_or(256 << 20, |all| (all / 8).clamp(64 << 20, 1 << 30));
    Arc::new(Semaphore::new(bytes as usize / PART))
});

struct Part {
    data: Vec<u8>,
    /// Given back once the part is sent.
    _turn: Option<OwnedSemaphorePermit>,
}

impl AsRef<[u8]> for Part {
    fn as_ref(&self) -> &[u8] {
        &self.data
    }
}

/// What's being made.
struct Parts {
    done: VecDeque<Bytes>,
    last: Part,
    more: Arc<Semaphore>,
    /// There was no memory left for it.
    refused: bool,
}

impl Parts {
    fn new(more: Arc<Semaphore>) -> Self {
        Self { done: VecDeque::new(), last: Part { data: Vec::with_capacity(PART), _turn: None }, more, refused: false }
    }

    /// Adds `data`, unless there's no memory left for it.
    fn push(&mut self, mut data: &[u8]) -> bool {
        while !data.is_empty() {
            if self.last.data.len() == PART && !self.start_part() {
                return false;
            }
            let (fits, rest) = data.split_at(data.len().min(PART - self.last.data.len()));
            self.last.data.extend_from_slice(fits);
            data = rest;
        }
        true
    }

    fn start_part(&mut self) -> bool {
        let turn = if self.done.len() + 1 < FREE_PARTS {
            None
        } else if let Ok(turn) = self.more.clone().try_acquire_owned() {
            Some(turn)
        } else {
            self.refused = true;
            return false;
        };
        let part = std::mem::replace(&mut self.last, Part { data: Vec::with_capacity(PART), _turn: turn });
        self.done.push_back(Bytes::from_owner(part));
        true
    }

    fn response(mut self, content_type: &'static str) -> Response {
        self.done.push_back(Bytes::from_owner(self.last));
        let body = Body { left: self.done.iter().map(|part| part.len() as u64).sum(), parts: self.done };
        ([(header::CONTENT_TYPE, HeaderValue::from_static(content_type))], axum::body::Body::new(body)).into_response()
    }
}

impl std::fmt::Write for Parts {
    fn write_str(&mut self, text: &str) -> std::fmt::Result {
        if self.push(text.as_bytes()) { Ok(()) } else { Err(std::fmt::Error) }
    }
}

impl std::io::Write for Parts {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        if self.push(data) { Ok(data.len()) } else { Err(std::io::ErrorKind::OutOfMemory.into()) }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// What's being sent.
struct Body {
    parts: VecDeque<Bytes>,
    /// The bytes in them.
    left: u64,
}

impl http_body::Body for Body {
    type Data = Bytes;
    type Error = Infallible;

    fn poll_frame(mut self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Option<Result<Frame<Bytes>, Infallible>>> {
        let part = self.parts.pop_front();
        self.left -= part.as_ref().map_or(0, |part| part.len() as u64);
        Poll::Ready(part.map(|part| Ok(Frame::data(part))))
    }

    fn is_end_stream(&self) -> bool {
        self.parts.is_empty()
    }

    fn size_hint(&self) -> SizeHint {
        SizeHint::with_exact(self.left)
    }
}

/// Renders a template into an HTML response.
pub fn html(page: impl Template) -> AppResult {
    html_within(&page, MORE_PARTS.clone())
}

fn html_within(page: &impl Template, more: Arc<Semaphore>) -> AppResult {
    let mut parts = Parts::new(more);
    match page.render_into(&mut parts) {
        Ok(()) => Ok(parts.response("text/html; charset=utf-8")),
        Err(_) if parts.refused => Err(AppError::busy()),
        Err(e) => Err(e.into()),
    }
}

/// Writes `value` into a JSON response.
pub fn json(value: &impl serde::Serialize) -> AppResult {
    let mut parts = Parts::new(MORE_PARTS.clone());
    match serde_json::to_writer(&mut parts, value) {
        Ok(()) => Ok(parts.response("application/json")),
        Err(_) if parts.refused => Err(AppError::busy()),
        Err(e) => Err(AppError::Internal(e.into())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::HttpBody;

    #[derive(Template)]
    #[template(source = "{% for i in 0..lines %}<p>{{ i }} ü</p>\n{% endfor %}", ext = "html")]
    struct Lines {
        lines: usize,
    }

    async fn read(response: Response) -> Vec<u8> {
        let size = response.body().size_hint().exact().unwrap();
        let data = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
        assert_eq!(data.len() as u64, size);
        data.into()
    }

    #[tokio::test]
    async fn pages_in_parts() {
        let more = Arc::new(Semaphore::new(100));
        for lines in [0, 1, 10_000, 100_000] {
            let page = Lines { lines };
            let response = html_within(&page, more.clone()).unwrap();
            assert_eq!(response.headers()[header::CONTENT_TYPE], "text/html; charset=utf-8");
            assert_eq!(read(response).await, page.render().unwrap().into_bytes(), "{lines} lines");
        }
        let list: Vec<String> = (0..50_000).map(|i| format!("item \"{i}\"")).collect();
        let response = json(&list).unwrap();
        assert_eq!(response.headers()[header::CONTENT_TYPE], "application/json");
        assert_eq!(read(response).await, serde_json::to_vec(&list).unwrap());
    }

    #[tokio::test]
    async fn large_pages_share_memory() {
        let large = Lines { lines: 100_000 };
        let size = large.render().unwrap().len();
        let parts = size.div_ceil(PART);
        assert_eq!(parts, FREE_PARTS + 9);
        let more = Arc::new(Semaphore::new(8));
        assert!(matches!(html_within(&large, more.clone()), Err(AppError::Busy(_))));
        assert_eq!(more.available_permits(), 8, "given back");
        let more = Arc::new(Semaphore::new(9 + 5));
        let mut first = html_within(&large, more.clone()).unwrap().into_body();
        assert_eq!(more.available_permits(), 5);
        assert!(matches!(html_within(&large, more.clone()), Err(AppError::Busy(_))));
        // A common page doesn't need any.
        html_within(&Lines { lines: 50_000 }, more.clone()).unwrap();
        // Each part makes room once it's sent.
        for sent in 1..=parts {
            let part = std::future::poll_fn(|cx| Pin::new(&mut first).poll_frame(cx)).await.unwrap().unwrap();
            assert_eq!(part.into_data().unwrap().len(), if sent < parts { PART } else { size - (parts - 1) * PART });
            assert_eq!(more.available_permits(), 5 + sent.saturating_sub(FREE_PARTS), "{sent} sent");
        }
        assert!(first.is_end_stream());
        html_within(&large, more.clone()).unwrap();
    }
}
