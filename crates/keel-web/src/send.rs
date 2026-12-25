//! Pages and lists on their way to whoever asked for them. Most take a few
//! dozen kilobytes, but the page of a long file takes megabytes, and many
//! of those can be on their way at once, for as long as it takes to read
//! them. So they're made in parts, each of which is let go once it's sent,
//! and the large ones share a limited amount of memory. Whoever doesn't read
//! what they asked for has none of it for long, if others need it.

use std::collections::VecDeque;
use std::pin::Pin;
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, Weak};
use std::task::{Context, Poll};
use std::time::Duration;

use askama::Template;
use axum::http::{HeaderValue, header};
use axum::response::{IntoResponse, Response};
use bytes::Bytes;
use http_body::{Frame, SizeHint};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio::time::Instant;

use crate::error::{AppError, AppResult};

/// How large a part is, in bytes.
const PART: usize = 64 * 1024;
/// So many parts can always be made: the others are what's limited.
const FREE_PARTS: usize = 16;
/// If there's no memory left for somebody's answer, others that get nowhere
/// are cut off: nothing of them was taken for so long, or so few bytes a
/// second all in all.
const STUCK_AFTER: Duration = Duration::from_secs(5);
const SLOW_RATE: u64 = 64 << 10;

/// The memory that large answers share, for so many more parts of everything
/// together.
struct Memory {
    parts: Arc<Semaphore>,
    /// The answers on their way that have some of it.
    sending: Mutex<Vec<Weak<Sending>>>,
}

/// An eighth of what there is.
static MEMORY: LazyLock<Memory> = LazyLock::new(|| {
    let bytes = keel_git::total_memory().map_or(256 << 20, |all| (all / 8).clamp(64 << 20, 1 << 30));
    Memory::new(bytes as usize / PART)
});

impl Memory {
    fn new(parts: usize) -> Self {
        Self { parts: Arc::new(Semaphore::new(parts)), sending: Mutex::default() }
    }

    /// Room for another part, if need be that of an answer that gets nowhere.
    fn part(&self) -> Option<OwnedSemaphorePermit> {
        loop {
            if let Ok(turn) = self.parts.clone().try_acquire_owned() {
                return Some(turn);
            }
            if !self.cut_off_slowest() {
                return None;
            }
        }
    }

    /// Lets go of the answer that's taken the slowest, if there's one that
    /// gets nowhere.
    fn cut_off_slowest(&self) -> bool {
        let mut sending = lock(&self.sending);
        let slowest = sending
            .iter()
            .enumerate()
            .filter_map(|(n, answer)| Some((answer.upgrade()?.rate()?, n)))
            .min();
        let Some((rate, n)) = slowest else { return false };
        if let Some(answer) = sending.swap_remove(n).upgrade() {
            tracing::debug!("cutting off an answer whose reader takes {rate} bytes a second, for others");
            answer.cut_off();
        }
        true
    }
}

fn lock<T>(what: &Mutex<T>) -> MutexGuard<'_, T> {
    what.lock().unwrap_or_else(|e| e.into_inner())
}

struct Part {
    data: Vec<u8>,
    /// Given back once the part is sent.
    turn: Option<OwnedSemaphorePermit>,
}

impl AsRef<[u8]> for Part {
    fn as_ref(&self) -> &[u8] {
        &self.data
    }
}

/// What's being made.
struct Parts<'a> {
    done: VecDeque<Bytes>,
    last: Part,
    memory: &'a Memory,
    /// There was no memory left for it.
    refused: bool,
}

impl<'a> Parts<'a> {
    fn new(memory: &'a Memory) -> Self {
        Self { done: VecDeque::new(), last: Part { data: Vec::with_capacity(PART), turn: None }, memory, refused: false }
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
        } else if let Some(turn) = self.memory.part() {
            Some(turn)
        } else {
            self.refused = true;
            return false;
        };
        let part = std::mem::replace(&mut self.last, Part { data: Vec::with_capacity(PART), turn });
        self.done.push_back(Bytes::from_owner(part));
        true
    }

    fn response(mut self, content_type: &'static str) -> Response {
        let large = self.last.turn.is_some();
        self.done.push_back(Bytes::from_owner(self.last));
        let left = self.done.iter().map(|part| part.len() as u64).sum();
        let now = Instant::now();
        let state = State { parts: self.done, left, taken: 0, last: now, cut_off: false };
        let answer = Arc::new(Sending { began: now, state: Mutex::new(state) });
        if large {
            let mut sending = lock(&self.memory.sending);
            sending.retain(|other| other.strong_count() > 0);
            sending.push(Arc::downgrade(&answer));
        }
        ([(header::CONTENT_TYPE, HeaderValue::from_static(content_type))], axum::body::Body::new(Body(answer))).into_response()
    }
}

impl std::fmt::Write for Parts<'_> {
    fn write_str(&mut self, text: &str) -> std::fmt::Result {
        if self.push(text.as_bytes()) { Ok(()) } else { Err(std::fmt::Error) }
    }
}

impl std::io::Write for Parts<'_> {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        if self.push(data) { Ok(data.len()) } else { Err(std::io::ErrorKind::OutOfMemory.into()) }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// What's being sent.
struct Sending {
    began: Instant,
    state: Mutex<State>,
}

struct State {
    parts: VecDeque<Bytes>,
    /// The bytes in them, and those that were taken.
    left: u64,
    taken: u64,
    /// When the last part was.
    last: Instant,
    cut_off: bool,
}

impl Sending {
    /// How many bytes a second are taken, if it gets nowhere.
    fn rate(&self) -> Option<u64> {
        let (state, now) = (lock(&self.state), Instant::now());
        let rate = state.taken / (now - self.began).as_secs().max(1);
        let stuck = now - state.last >= STUCK_AFTER || (now - self.began >= STUCK_AFTER && rate < SLOW_RATE);
        stuck.then_some(rate)
    }

    fn cut_off(&self) {
        let mut state = lock(&self.state);
        state.cut_off = true;
        state.parts.clear();
    }
}

/// [`Sending`], as an answer's body.
struct Body(Arc<Sending>);

impl http_body::Body for Body {
    type Data = Bytes;
    type Error = std::io::Error;

    fn poll_frame(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Option<std::io::Result<Frame<Bytes>>>> {
        let mut state = lock(&self.0.state);
        if state.cut_off {
            return Poll::Ready(Some(Err(std::io::Error::new(std::io::ErrorKind::TimedOut, "its reader hardly took any of it"))));
        }
        let part = state.parts.pop_front();
        let len = part.as_ref().map_or(0, |part| part.len() as u64);
        state.left -= len;
        state.taken += len;
        state.last = Instant::now();
        Poll::Ready(part.map(|part| Ok(Frame::data(part))))
    }

    fn is_end_stream(&self) -> bool {
        let state = lock(&self.0.state);
        !state.cut_off && state.parts.is_empty()
    }

    fn size_hint(&self) -> SizeHint {
        SizeHint::with_exact(lock(&self.0.state).left)
    }
}

/// Renders a template into an HTML response.
pub fn html(page: impl Template) -> AppResult {
    html_within(&page, &MEMORY)
}

fn html_within(page: &impl Template, memory: &Memory) -> AppResult {
    let mut parts = Parts::new(memory);
    match page.render_into(&mut parts) {
        Ok(()) => Ok(parts.response("text/html; charset=utf-8")),
        Err(_) if parts.refused => Err(AppError::busy()),
        Err(e) => Err(e.into()),
    }
}

/// Writes `value` into a JSON response.
pub fn json(value: &impl serde::Serialize) -> AppResult {
    let mut parts = Parts::new(&MEMORY);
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
        let memory = Memory::new(100);
        for lines in [0, 1, 10_000, 100_000] {
            let page = Lines { lines };
            let response = html_within(&page, &memory).unwrap();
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
        let memory = Memory::new(8);
        assert!(matches!(html_within(&large, &memory), Err(AppError::Busy(_))));
        assert_eq!(memory.parts.available_permits(), 8, "given back");
        let memory = Memory::new(9 + 5);
        let mut first = html_within(&large, &memory).unwrap().into_body();
        assert_eq!(memory.parts.available_permits(), 5);
        assert!(matches!(html_within(&large, &memory), Err(AppError::Busy(_))));
        // A common page doesn't need any.
        html_within(&Lines { lines: 50_000 }, &memory).unwrap();
        // Each part makes room once it's sent.
        for sent in 1..=parts {
            let len = next(&mut first).await.unwrap().unwrap().len();
            assert_eq!(len, if sent < parts { PART } else { size - (parts - 1) * PART });
            assert_eq!(memory.parts.available_permits(), 5 + sent.saturating_sub(FREE_PARTS), "{sent} sent");
        }
        assert!(first.is_end_stream());
        html_within(&large, &memory).unwrap();
    }

    async fn next(body: &mut axum::body::Body) -> Option<Result<Bytes, axum::Error>> {
        let frame = std::future::poll_fn(|cx| Pin::new(&mut *body).poll_frame(cx)).await?;
        Some(frame.map(|frame| frame.into_data().unwrap()))
    }

    /// Somebody who doesn't read, or hardly, makes room for the others.
    #[tokio::test(start_paused = true)]
    async fn answers_that_get_nowhere() {
        // Each takes 9 parts besides the free ones.
        let large = Lines { lines: 100_000 };
        let memory = Memory::new(4 * 9);
        let send = || html_within(&large, &memory).map(Response::into_body);
        let [mut quick, mut steady, mut slow, mut silent] = [(); 4].map(|()| send().unwrap());
        // As long as everybody may still get on with it, nobody makes room.
        let second = async |quick: &mut axum::body::Body, steady: &mut axum::body::Body| {
            tokio::time::advance(Duration::from_secs(1)).await;
            next(steady).await.unwrap().unwrap();
            next(quick).await.unwrap().unwrap();
            next(quick).await.unwrap().unwrap();
        };
        for n in 0..4 {
            assert!(matches!(send(), Err(AppError::Busy(_))), "{n}");
            second(&mut quick, &mut steady).await;
        }
        next(&mut slow).await.unwrap().unwrap();
        second(&mut quick, &mut steady).await;
        // First the one that takes nothing, then the slow one.
        let [_fifth, mut sixth] = [(); 2].map(|()| send().unwrap());
        assert!(matches!(send(), Err(AppError::Busy(_))));
        for cut_off in [&mut silent, &mut slow] {
            assert!(!cut_off.is_end_stream());
            next(cut_off).await.unwrap().unwrap_err();
        }
        for going_on in [&mut quick, &mut steady, &mut sixth] {
            next(going_on).await.unwrap().unwrap();
        }
        // One that's done has nothing left to give.
        while let Some(part) = next(&mut quick).await {
            part.unwrap();
        }
        assert_eq!(memory.parts.available_permits(), 9);
    }
}
