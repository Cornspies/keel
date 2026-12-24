//! Git's "smart HTTP" protocol. keel only authenticates and authorizes;
//! the protocol itself is spoken by `git upload-pack` / `git receive-pack`,
//! with request and response bodies streamed straight through.

use std::collections::{HashMap, VecDeque};
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard};
use std::task::{Context, Poll, ready};
use std::time::{Duration, Instant};

use axum::body::{Body, BodyDataStream};
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use bytes::Bytes;
use futures_util::{Stream, StreamExt};
use keel_core::{Access, GitPipes, GitProcess, GitSession, GitTarget, PushRoom, Pusher, TokenId, User, looks_like_token};
use keel_git::{Service, git_command};
use serde::Deserialize;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::process::ChildStdout;
use tokio::sync::{Notify, oneshot};
use tokio_util::io::{ReaderStream, StreamReader};

use crate::AppState;
use crate::session::basic_auth;

/// Upper bound for negotiation requests (what fetches send, and what
/// clients gzip), once decompressed: they're small. Pushes' packfiles are
/// never compressed this way, and `receive.maxInputSize` limits them.
const MAX_NEGOTIATION: u64 = 64 * 1024 * 1024;
/// Most HTTP git subprocesses running at once.
const CONCURRENT_GIT_OPS: usize = 32;
/// How many of those turns anonymous requests may have together, and how
/// many each account may have: neither a flood of anonymous requests nor
/// one account can take them all.
const ANONYMOUS_GIT_OPS: usize = CONCURRENT_GIT_OPS / 2;
const GIT_OPS_PER_ACCOUNT: usize = CONCURRENT_GIT_OPS / 4;
/// How long a request waits for its turn before it's turned away (`503`).
/// Waiting holds no turn and no git, and slow requests give theirs to those
/// waiting (see [`Turn::give_way`]), while git never tries a `503` again: a
/// short wait would fail CI jobs that clone at once, more of them than
/// there are turns, or that share an account (one token).
const TURN_WAIT: Duration = Duration::from_secs(2 * 60);
/// When to try again, for git's `503`: `Retry-After`.
const RETRY_AFTER: Duration = Duration::from_secs(10);
/// How far behind a client may fall, sending its request or taking the
/// answer. A request this far behind [`MIN_REQUEST_RATE`] fails, and one
/// this far behind [`SLOW_RATE`], either way, gives its turn to a waiting
/// request (see [`Turn::give_way`]).
const IDLE_LIMIT: Duration = Duration::from_secs(60);
/// Slowest a request may arrive, in bytes a second, on average. Git, waiting
/// for the rest, would keep its turn for as long as the client keeps
/// sending a little (`git upload-pack --timeout` doesn't help: protocol v2,
/// which clients ask for, ignores it, and `receive-pack` has none). Git
/// clients send as fast as they can.
const MIN_REQUEST_RATE: u32 = 1024;
/// A client sending its request, or taking the answer, slower than this is
/// slow (see [`IDLE_LIMIT`]). That's judged by how much gets through, not
/// by how long each chunk takes. The answer waits in buffers on the way
/// (hyper's, the socket's, a proxy's), and how big they are, not the
/// client, decides how often keel sees some of it taken: every 64 KiB or
/// so far away, close to a MB at a time on one machine.
const SLOW_RATE: u32 = 16 * 1024;
/// How long git waits for a client that takes none of the answer, when no
/// other request needs its turn. That long, as a client that's reading can
/// look like this: what keel hands on waits in buffers on the way (the
/// socket's, a proxy's: a few MB on one machine), and keel only sees it
/// taken once they've drained by a good part (a socket's, by a third), which
/// takes a slow client minutes.
const UNREAD_LIMIT: Duration = Duration::from_secs(10 * 60);
/// How much of a fetch's request is read before its turn (see [`rpc`]): all
/// of nearly every one.
const READ_AHEAD: usize = 256 * 1024;
const ADVERTISE_TIMEOUT: Duration = Duration::from_secs(30);
/// Longest a request may run however it's going: a backstop for git that's
/// stuck but still sending keepalives. Large clones and pushes over slow
/// connections take a while.
const RPC_TIMEOUT: Duration = Duration::from_secs(6 * 60 * 60);
const MAX_STDERR: usize = 256 * 1024;

/// Limits on git turns; the default is the real ones, tests have their own.
#[derive(Clone, Debug)]
struct Limits {
    all: usize,
    anonymous: usize,
    per_account: usize,
    wait: Duration,
    idle: Duration,
    slow_rate: u32,
    unread: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            all: CONCURRENT_GIT_OPS,
            anonymous: ANONYMOUS_GIT_OPS,
            per_account: GIT_OPS_PER_ACCOUNT,
            wait: TURN_WAIT,
            idle: IDLE_LIMIT,
            slow_rate: SLOW_RATE,
            unread: UNREAD_LIMIT,
        }
    }
}

impl Limits {
    /// How many turns `who` may have.
    fn cap(&self, who: Option<i64>) -> usize {
        if who.is_some() { self.per_account } else { self.anonymous }
    }
}

/// Turns to run git for requests over HTTP: [`CONCURRENT_GIT_OPS`] in all,
/// of which anonymous requests may have [`ANONYMOUS_GIT_OPS`] and each
/// account [`GIT_OPS_PER_ACCOUNT`]. A turn that frees up goes to the
/// waiting request whose account (or anonymous requests, together) has the
/// fewest, so several accounts can't keep everyone else waiting by taking
/// up each turn as it frees up; requests wait for [`TURN_WAIT`] at most.
#[derive(Clone)]
pub(crate) struct GitOps(Arc<Shared>);

struct Shared {
    limits: Limits,
    turns: Mutex<Turns>,
}

/// Who has the turns, and who waits for one. `None` is anonymous requests,
/// `Some` an account.
#[derive(Default)]
struct Turns {
    running: usize,
    /// How many each has. Those with none are left out, so accounts are
    /// forgotten.
    held: HashMap<Option<i64>, usize>,
    /// In the order they came.
    waiting: VecDeque<Waiter>,
    next_id: u64,
    /// Turns about to be given up for waiting requests (see
    /// [`Turn::give_way`]).
    giving_way: usize,
}

struct Waiter {
    id: u64,
    who: Option<i64>,
    /// Told when it has its turn.
    ready: oneshot::Sender<()>,
}

impl Turns {
    fn held(&self, who: Option<i64>) -> usize {
        self.held.get(&who).copied().unwrap_or(0)
    }

    fn start(&mut self, who: Option<i64>) {
        self.running += 1;
        *self.held.entry(who).or_default() += 1;
    }

    fn end(&mut self, who: Option<i64>) {
        self.running -= 1;
        if let Some(n) = self.held.get_mut(&who) {
            *n -= 1;
            if *n == 0 {
                self.held.remove(&who);
            }
        }
    }

    /// Gives free turns to waiting requests that may have one, those with
    /// the fewest first, and in the order they came among equals.
    fn hand_out(&mut self, limits: &Limits) {
        while self.running < limits.all {
            let next = (self.waiting.iter().enumerate())
                .filter(|(_, w)| self.held(w.who) < limits.cap(w.who))
                .min_by_key(|(_, w)| (self.held(w.who), w.id))
                .map(|(i, _)| i);
            let Some(waiter) = next.and_then(|i| self.waiting.remove(i)) else { break };
            self.start(waiter.who);
            // Waiters only go away after taking themselves off the list (see
            // `Waiting`), so this is just in case.
            if waiter.ready.send(()).is_err() {
                self.end(waiter.who);
            }
        }
    }
}

/// A request's turn to run git; the next request gets it when it's dropped.
pub(crate) struct Turn {
    shared: Arc<Shared>,
    who: Option<i64>,
    giving_way: bool,
}

/// Why a request got no turn.
#[derive(Debug, PartialEq, Eq)]
enum Busy {
    /// Its account has as many git operations running as it may.
    Account,
    Server,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, Turns> {
        self.turns.lock().unwrap_or_else(|e| e.into_inner())
    }
}

impl GitOps {
    pub(crate) fn new() -> Self {
        Self::with_limits(Limits::default())
    }

    fn with_limits(limits: Limits) -> Self {
        Self(Arc::new(Shared { limits, turns: Mutex::default() }))
    }

    fn limits(&self) -> &Limits {
        &self.0.limits
    }

    /// Waits for a turn for a request by `who` (`None`: anonymous).
    async fn turn(&self, who: Option<i64>) -> Result<Turn, Busy> {
        let limits = &self.0.limits;
        let mut waiting = {
            let mut turns = self.0.lock();
            // Turns don't stay free while someone could have one, so a
            // request that may have one takes it.
            if turns.running < limits.all && turns.held(who) < limits.cap(who) {
                turns.start(who);
                return Ok(Turn { shared: self.0.clone(), who, giving_way: false });
            }
            let (ready, rx) = oneshot::channel();
            let id = turns.next_id;
            turns.next_id += 1;
            turns.waiting.push_back(Waiter { id, who, ready });
            Waiting { shared: &self.0, id, who, ready: rx, done: false }
        };
        let _ = tokio::time::timeout(limits.wait, &mut waiting.ready).await;
        waiting.finish()
    }
}

/// A request waiting for its turn. Dropped before it's over (the client
/// went away), it takes itself off the list, or gives back the turn it got.
struct Waiting<'a> {
    shared: &'a Arc<Shared>,
    id: u64,
    who: Option<i64>,
    ready: oneshot::Receiver<()>,
    done: bool,
}

impl Waiting<'_> {
    /// The turn, now the wait is over, or why there's none.
    fn finish(mut self) -> Result<Turn, Busy> {
        self.done = true;
        let mut turns = self.shared.lock();
        let Some(i) = turns.waiting.iter().position(|w| w.id == self.id) else {
            // Off the list: it got a turn, maybe just as the wait ran out.
            return Ok(Turn { shared: self.shared.clone(), who: self.who, giving_way: false });
        };
        turns.waiting.remove(i);
        let limits = &self.shared.limits;
        Err(if self.who.is_some() && turns.held(self.who) >= limits.cap(self.who) { Busy::Account } else { Busy::Server })
    }
}

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        if self.done {
            return;
        }
        let mut turns = self.shared.lock();
        match turns.waiting.iter().position(|w| w.id == self.id) {
            Some(i) => drop(turns.waiting.remove(i)),
            None => {
                turns.end(self.who);
                turns.hand_out(&self.shared.limits);
            }
        }
    }
}

impl Turn {
    /// Whether to give this turn up for a waiting request, its own request
    /// being slow (see [`IDLE_LIMIT`]): for one from an account (or
    /// anonymous requests) with at least two fewer turns, so that passing it
    /// on doesn't just turn the tables, or, an anonymous request's, for
    /// another anonymous one. An account's own requests don't take each
    /// other's turns: the new one can wait. No more turns give way than
    /// there are such requests waiting, and one that has said it will keeps
    /// saying so.
    fn give_way(&mut self) -> bool {
        if !self.giving_way {
            let limits = &self.shared.limits;
            let mut turns = self.shared.lock();
            let held = turns.held(self.who);
            let wanting = (turns.waiting.iter())
                .filter(|w| match (w.who, self.who) {
                    (None, None) => true,
                    (them, us) if them == us => false,
                    (them, _) => turns.held(them) + 2 <= held && turns.held(them) < limits.cap(them),
                })
                .count();
            if wanting > turns.giving_way {
                turns.giving_way += 1;
                self.giving_way = true;
            }
        }
        self.giving_way
    }
}

impl Drop for Turn {
    fn drop(&mut self) {
        let mut turns = self.shared.lock();
        turns.end(self.who);
        if self.giving_way {
            turns.giving_way -= 1;
        }
        turns.hand_out(&self.shared.limits);
    }
}

/// The answer to a request that got no turn in time. Git shows the message
/// when it's the first request of a clone, fetch or push (`info/refs`), and
/// `HTTP 503` for later ones.
fn busy(why: Busy) -> Response {
    let msg = match why {
        Busy::Account => "Too many git operations are running for this account; try again once some are done",
        Busy::Server => "The server is busy with other git operations; try again in a moment",
    };
    try_again(msg)
}

fn try_again(msg: &str) -> Response {
    let mut res = text(StatusCode::SERVICE_UNAVAILABLE, msg);
    res.headers_mut().insert(header::RETRY_AFTER, HeaderValue::from(RETRY_AFTER.as_secs()));
    res
}

/// How long `bytes` take at `rate` bytes a second.
fn time_for(bytes: usize, rate: u32) -> Duration {
    Duration::from_secs(bytes as u64) / rate
}

/// How far behind a rate a client is with one side of a request: the time
/// spent waiting for it, less what got through meanwhile would take at the
/// rate. Being ahead doesn't count, so it's how far behind the client is
/// now, whatever it did before.
#[derive(Default)]
struct Pace {
    /// How far behind it was when a chunk last got through.
    behind: Duration,
    /// Since when the next chunk has waited for the client, if one does.
    since: Option<Instant>,
}

impl Pace {
    /// How long the next chunk has waited.
    fn waited(&self) -> Duration {
        self.since.map_or(Duration::ZERO, |since| since.elapsed())
    }

    fn behind(&self) -> Duration {
        self.behind + self.waited()
    }

    /// `n` bytes got through at `rate`, and the wait for them is over.
    fn went(&mut self, n: usize, rate: u32) {
        self.behind = self.behind().saturating_sub(time_for(n, rate));
        self.since = None;
    }
}

/// How a request's client keeps up, for the watchdog: how far behind
/// [`SLOW_RATE`] it is sending the request and taking the answer (counting
/// only time spent waiting for it, not for git), and how long a chunk of
/// the answer has waited for it.
struct Progress {
    /// [`SLOW_RATE`], or the test's.
    rate: u32,
    request: Mutex<Pace>,
    answer: Mutex<Pace>,
    /// Told when nobody waits for the answer to a fetch any more (see
    /// [`Answer`]).
    left: Notify,
}

impl Progress {
    fn new(rate: u32) -> Self {
        Self { rate, request: Mutex::default(), answer: Mutex::default(), left: Notify::new() }
    }

    fn lock(pace: &Mutex<Pace>) -> MutexGuard<'_, Pace> {
        pace.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The request's next chunk is awaited.
    fn awaiting(&self, since: Instant) {
        Self::lock(&self.request).since = Some(since);
    }

    /// `n` bytes of the request came, or it `ended`.
    fn arrived(&self, n: usize, ended: bool) {
        let mut request = Self::lock(&self.request);
        request.went(n, self.rate);
        if ended {
            request.behind = Duration::ZERO;
        }
    }

    /// How far behind the request is.
    fn request_behind(&self) -> Duration {
        Self::lock(&self.request).behind()
    }

    /// A chunk of the answer waits for the client.
    fn handed_on(&self) {
        Self::lock(&self.answer).since = Some(Instant::now());
    }

    /// The client has taken the `n` bytes of the answer that waited.
    fn taken(&self, n: usize) {
        Self::lock(&self.answer).went(n, self.rate);
    }

    /// How long a chunk of the answer has waited.
    fn unread_for(&self) -> Duration {
        Self::lock(&self.answer).waited()
    }

    /// Whether the client has fallen `limit` behind: see [`IDLE_LIMIT`].
    fn slow(&self, limit: Duration) -> bool {
        self.request_behind() >= limit || Self::lock(&self.answer).behind() >= limit
    }
}

/// A request body as the client sends it. Once it's `idle` behind
/// [`MIN_REQUEST_RATE`], it ends with a `TimedOut` error and git gets the
/// end of its input. Only time spent waiting for the client counts, not
/// time git takes to read what came.
struct Arriving {
    data: BodyDataStream,
    /// What's been read ahead (see [`Arriving::read_ahead`]).
    ahead: VecDeque<Bytes>,
    ended: bool,
    idle: Duration,
    /// How far behind the client is.
    late: Duration,
    progress: Arc<Progress>,
}

impl Arriving {
    fn new(body: Body, idle: Duration, progress: Arc<Progress>) -> Self {
        Self { data: body.into_data_stream(), ahead: VecDeque::new(), ended: false, idle, late: Duration::ZERO, progress }
    }

    /// The next chunk the client sends.
    async fn next_sent(&mut self) -> Option<std::io::Result<Bytes>> {
        if self.ended {
            return None;
        }
        let since = Instant::now();
        self.progress.awaiting(since);
        let next = tokio::time::timeout(self.idle.saturating_sub(self.late), self.data.next()).await;
        let waited = since.elapsed();
        let (item, n) = match next {
            Ok(Some(Ok(chunk))) => {
                let n = chunk.len();
                (Some(Ok(chunk)), n)
            }
            Ok(Some(Err(e))) => (Some(Err(std::io::Error::other(e))), 0),
            Ok(None) => (None, 0),
            Err(_) => {
                let e = std::io::Error::new(std::io::ErrorKind::TimedOut, "the client fell behind sending its request");
                (Some(Err(e)), 0)
            }
        };
        self.ended = !matches!(item, Some(Ok(_)));
        self.late = (self.late + waited).saturating_sub(time_for(n, MIN_REQUEST_RATE));
        self.progress.arrived(n, self.ended);
        item
    }

    /// Reads `limit` bytes of the request ahead, or all of it if it's
    /// shorter, so git can have it at once.
    async fn read_ahead(&mut self, limit: usize) -> std::io::Result<()> {
        let mut read = 0;
        while read < limit {
            match self.next_sent().await {
                Some(Ok(chunk)) => {
                    read += chunk.len();
                    self.ahead.push_back(chunk);
                }
                Some(Err(e)) => return Err(e),
                None => break,
            }
        }
        Ok(())
    }

    /// What's been read ahead, then the rest as it comes.
    fn into_stream(self) -> impl Stream<Item = std::io::Result<Bytes>> {
        futures_util::stream::unfold(self, |mut body| async move {
            let chunk = match body.ahead.pop_front() {
                Some(chunk) => Ok(chunk),
                None => body.next_sent().await?,
            };
            Some((chunk, body))
        })
    }
}

/// Streams a request body into git's stdin, decompressing it if `gzip`.
/// Returns whether it was (or decompressed to) more than
/// [`MAX_NEGOTIATION`], in which case git only got the start. Uncompressed
/// bodies go through as they are, also capped if `negotiation` (git
/// upload-pack has no limit of its own). Fails with a `TimedOut` error if
/// the client falls behind (see [`Arriving`]), or with that of the `room` for
/// a push once it's full.
async fn write_body(
    body: Arriving,
    gzip: bool,
    negotiation: bool,
    mut stdin: impl AsyncWrite + Unpin,
    mut room: Option<PushRoom>,
) -> anyhow::Result<bool> {
    let mut stream = Box::pin(body.into_stream());
    if !gzip && !negotiation {
        while let Some(chunk) = stream.next().await {
            let chunk = chunk?;
            if let Some(room) = &mut room {
                room.more(chunk.len()).await?;
            }
            stdin.write_all(&chunk).await?;
        }
        return Ok(false);
    }
    let body = StreamReader::new(stream);
    if gzip {
        copy_capped(async_compression::tokio::bufread::GzipDecoder::new(body), stdin, room).await
    } else {
        copy_capped(body, stdin, room).await
    }
}

/// Whether [`write_body`] failed because the client fell behind.
fn stalled(e: &anyhow::Error) -> bool {
    e.downcast_ref::<std::io::Error>().is_some_and(|e| e.kind() == std::io::ErrorKind::TimedOut)
}

/// Whether it did because there's no room for all of the push.
fn no_room(e: &anyhow::Error) -> bool {
    matches!(e.downcast_ref(), Some(keel_core::Error::Invalid(_)))
}

/// What became of a request body sent to git.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Input {
    /// Git got it, or as much as it read: its answer says how that went.
    Sent,
    /// More than [`MAX_NEGOTIATION`]: git only got the start.
    TooLarge,
    /// The client fell behind sending it: git got the end of its input.
    Stalled,
    /// So it did because the owner's storage is full. (Usually git has a
    /// limit for that, and says so. But there can be several pushes.)
    NoRoom,
    /// Git was stopped before it had all of it (see `rpc`).
    Stopped,
}

/// What git answers, as it comes. If nobody waits for it any more before
/// it's all there (the client left, or got another answer), git is stopped
/// if it's a fetch, as it would go on with packing the objects for it. But
/// a push may have taken effect, with git about to say so: it can finish,
/// and what it says is read to the end, or git would die trying to.
struct Answer {
    /// `None` once it's all there.
    stdout: Option<ReaderStream<ChildStdout>>,
    push: bool,
    progress: Arc<Progress>,
}

impl Stream for Answer {
    type Item = std::io::Result<Bytes>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let Some(stdout) = &mut self.stdout else { return Poll::Ready(None) };
        let next = ready!(stdout.poll_next_unpin(cx));
        if !matches!(next, Some(Ok(_))) {
            self.stdout = None;
        }
        Poll::Ready(next)
    }
}

impl Drop for Answer {
    fn drop(&mut self) {
        let Some(mut stdout) = self.stdout.take() else { return };
        // What it was waiting for the client with no longer counts.
        *Progress::lock(&self.progress.answer) = Pace::default();
        if !self.push {
            self.progress.left.notify_one();
        } else if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(async move { while let Some(Ok(_)) = stdout.next().await {} });
        }
    }
}

/// `chunks` as the client takes them, keeping `progress` up to date. Hyper
/// asks for the next chunk once it has room for it, so each one handed on
/// waits for the client until then, and over a while they go as fast as
/// the client takes them. The first waits as soon as the answer does.
fn delivered<S>(mut chunks: S, progress: Arc<Progress>) -> impl Stream<Item = std::io::Result<Bytes>>
where
    S: Stream<Item = std::io::Result<Bytes>> + Unpin,
{
    // The size of the chunk that waits.
    let mut waiting = 0;
    progress.handed_on();
    futures_util::stream::poll_fn(move |cx| {
        progress.taken(std::mem::take(&mut waiting));
        let next = chunks.poll_next_unpin(cx);
        if let Poll::Ready(Some(Ok(chunk))) = &next {
            waiting = chunk.len();
            progress.handed_on();
        }
        next
    })
}

/// Copies `plain` to `stdin`, up to [`MAX_NEGOTIATION`] bytes; whether
/// there was more. Keeps counting if git stops reading (e.g. at garbage), so
/// oversized requests are always recognized.
async fn copy_capped(
    mut plain: impl AsyncRead + Unpin,
    mut stdin: impl AsyncWrite + Unpin,
    mut room: Option<PushRoom>,
) -> anyhow::Result<bool> {
    let mut buf = vec![0; 64 * 1024];
    let (mut total, mut git_reads) = (0, true);
    loop {
        let n = plain.read(&mut buf).await?;
        if n == 0 {
            return Ok(false);
        }
        total += n as u64;
        if total > MAX_NEGOTIATION {
            return Ok(true);
        }
        if let Some(room) = &mut room {
            room.more(n).await?;
        }
        git_reads = git_reads && stdin.write_all(&buf[..n]).await.is_ok();
    }
}

fn text(status: StatusCode, msg: &str) -> Response {
    (status, format!("{msg}\n")).into_response()
}

fn internal(e: keel_core::Error) -> Response {
    tracing::error!("git http: {e}");
    text(StatusCode::INTERNAL_SERVER_ERROR, "Internal error")
}

fn unauthorized() -> Response {
    let mut res = text(StatusCode::UNAUTHORIZED, "Authentication required");
    res.headers_mut().insert(
        header::WWW_AUTHENTICATE,
        HeaderValue::from_static("Basic realm=\"keel\", charset=\"UTF-8\""),
    );
    res
}

pub(crate) const TWO_FACTOR: &str =
    "Two-factor authentication is on for this account: use an access token instead of the password";

pub(crate) enum CredentialError {
    Wrong,
    /// A password for an account with two-factor authentication.
    TwoFactor,
    /// Too many wrong passwords, or too many sign-ins at once; the message
    /// says what to do.
    Locked(String),
    Internal(keel_core::Error),
}

/// The access token among HTTP Basic credentials: it can be in either
/// field, as some tools put it in the username.
fn token_among(headers: &HeaderMap) -> Option<String> {
    let (login, secret) = basic_auth(headers)?;
    [secret, login].into_iter().find(|s| looks_like_token(s))
}

/// What the user signed in with, whose HTTP Basic credentials are good.
pub(crate) fn signed_in_with(headers: &HeaderMap, user: &User) -> Pusher {
    match token_among(headers) {
        Some(token) => Pusher::Token(user.id, TokenId::of(&token)),
        None => Pusher::Password(user.id),
    }
}

/// The user of HTTP Basic credentials (`None` without any), and whether
/// they may write: a password, or a personal access token (recognised by
/// its prefix, in either field, as some tools put it in the username),
/// which may be limited to reading.
pub(crate) async fn basic_credentials(state: &AppState, headers: &HeaderMap) -> Result<Option<(User, bool)>, CredentialError> {
    let Some((login, secret)) = basic_auth(headers) else { return Ok(None) };
    let token = [&secret, &login].into_iter().find(|s| looks_like_token(s));
    let result = match token {
        Some(t) => state.core.authenticate_token(t).await.map(|found| found.map(|(u, rights)| (u, rights.write))),
        None => state.core.authenticate(&login, &secret).await.map(|u| u.map(|u| (u, true))),
    };
    match result {
        // A password alone isn't enough with two-factor authentication.
        Ok(Some((user, _))) if user.totp_enabled && token.is_none() => Err(CredentialError::TwoFactor),
        Ok(Some(found)) => Ok(Some(found)),
        Ok(None) => Err(CredentialError::Wrong),
        Err(keel_core::Error::Invalid(msg)) => Err(CredentialError::Locked(msg)),
        Err(e) => Err(CredentialError::Internal(e)),
    }
}

/// The user of the request's credentials (`None` without any), once a
/// first check says they may run `service` on the repository (or wiki):
/// refused requests are answered without waiting for a turn.
#[allow(clippy::result_large_err)] // the error is the response to send
async fn admit(state: &AppState, headers: &HeaderMap, owner: &str, name: &str, service: Service) -> Result<Option<User>, Response> {
    let (user, can_write) = match basic_credentials(state, headers).await {
        Ok(Some((user, can_write))) => (Some(user), can_write),
        Ok(None) => (None, false),
        Err(CredentialError::Wrong) => return Err(unauthorized()),
        Err(CredentialError::TwoFactor) => return Err(text(StatusCode::FORBIDDEN, TWO_FACTOR)),
        Err(CredentialError::Locked(msg)) => return Err(text(StatusCode::TOO_MANY_REQUESTS, &msg)),
        Err(CredentialError::Internal(e)) => return Err(internal(e)),
    };
    decide(state, user.as_ref(), can_write, owner, name, service).await?;
    Ok(user)
}

/// Waits for a turn to run git for a request [`admit`] let in, then checks
/// again that it may run `service`, and prepares running it: a lot can
/// happen while it waits, such as access taken away or the account
/// disabled. (For a push, keel looks again when it takes effect.)
#[allow(clippy::result_large_err)] // the error is the response to send
async fn authorize(
    state: &AppState,
    headers: &HeaderMap,
    owner: &str,
    name: &str,
    service: Service,
    user: Option<User>,
) -> Result<(GitTarget, GitSession, Turn), Response> {
    let turn = state.git_ops.turn(user.as_ref().map(|u| u.id)).await.map_err(busy)?;
    let (user, can_write) = match user {
        Some(user) => {
            let (user, can_write) = still_signed_in(state, headers, &user).await?;
            (Some(user), can_write)
        }
        None => (None, false),
    };
    let target = decide(state, user.as_ref(), can_write, owner, name, service).await?;
    let pusher = match user {
        Some(user) if service.is_write() => Some(signed_in_with(headers, &user)),
        _ => None,
    };
    match state.core.git_session(&target, pusher.as_ref()).await {
        Err(keel_core::Error::Invalid(msg)) => Err(text(StatusCode::FORBIDDEN, &msg)),
        Err(e) => Err(internal(e)),
        Ok(Some(session)) => Ok((target, session, turn)),
        Ok(None) => Err(text(StatusCode::NOT_FOUND, "This wiki has no pages yet; push to it or create one on the web")),
    }
}

/// `user`, whose credentials the request carries, as the account is now,
/// and whether the credentials may push: while the request waited for its
/// turn, the account may have been disabled or the token revoked. Passwords
/// aren't checked again; that's slow by design.
#[allow(clippy::result_large_err)] // the error is the response to send
async fn still_signed_in(state: &AppState, headers: &HeaderMap, user: &User) -> Result<(User, bool), Response> {
    let token = token_among(headers);
    let found = match &token {
        Some(token) => state.core.authenticate_token(token).await.map(|found| found.map(|(u, rights)| (u, rights.write))),
        None => state.core.user_by_id(user.id).await.map(|u| u.filter(|u| !u.disabled).map(|u| (u, true))),
    };
    match found.map_err(internal)? {
        Some((user, _)) if user.totp_enabled && token.is_none() => Err(text(StatusCode::FORBIDDEN, TWO_FACTOR)),
        Some(found) => Ok(found),
        None => Err(unauthorized()),
    }
}

/// Finds the repository (or wiki) and checks `user` (`None`: anonymous)
/// may run `service` on it. Anonymous clients get 401 for anything they
/// can't access, existing or not, so private repository names don't leak.
#[allow(clippy::result_large_err)] // the error is the response to send
async fn decide(
    state: &AppState,
    user: Option<&User>,
    can_write: bool,
    owner: &str,
    name: &str,
    service: Service,
) -> Result<GitTarget, Response> {
    let target = state.core.git_target(owner, name).await.map_err(internal)?;
    let needed = if service.is_write() { Access::Write } else { Access::Read };
    let access = match &target {
        Some(t) => {
            let a = state.core.access(&t.repo, user).await.map_err(internal)?;
            if can_write { a } else { a.min(Access::Read) }
        }
        None => Access::None,
    };
    match (target, user) {
        (Some(target), _) if access >= needed => {
            if service.is_write() && !target.wiki && state.core.is_mirror(target.repo.id).await.map_err(internal)? {
                return Err(text(StatusCode::FORBIDDEN, "This repository is a mirror; push to the repository it mirrors"));
            }
            Ok(target)
        }
        (_, None) => Err(unauthorized()),
        (Some(t), Some(_)) if access == Access::Read => Err(text(
            StatusCode::FORBIDDEN,
            if t.repo.is_archived() {
                "This repository is archived, so it's read-only"
            } else if can_write {
                "You don't have permission to push to this repository"
            } else {
                "This access token is read-only; create one with write access to push"
            },
        )),
        _ => Err(text(StatusCode::NOT_FOUND, "Repository not found")),
    }
}

fn git_protocol(headers: &HeaderMap) -> Option<&str> {
    headers.get("git-protocol").and_then(|v| v.to_str().ok())
}

fn pkt_line(s: &str) -> String {
    format!("{:04x}{s}", s.len() + 4)
}

#[derive(Deserialize)]
pub struct InfoRefsQuery {
    service: Option<String>,
}

pub async fn info_refs(
    State(state): State<AppState>,
    Path((owner, name)): Path<(String, String)>,
    Query(q): Query<InfoRefsQuery>,
    headers: HeaderMap,
) -> Response {
    let Some(service) = q.service.as_deref().and_then(Service::parse) else {
        return text(StatusCode::FORBIDDEN, "Only the smart HTTP protocol is supported; please update git");
    };
    let allowed = match admit(&state, &headers, &owner, &name, service).await {
        Ok(user) => authorize(&state, &headers, &owner, &name, service, user).await,
        Err(res) => Err(res),
    };
    let (_, session, _turn) = match allowed {
        Ok(r) => r,
        Err(res) => return res,
    };
    let protocol = git_protocol(&headers);
    let mut cmd = tokio::process::Command::from(git_command(service, &session.path, true, true, protocol));
    cmd.kill_on_drop(true);
    let out = match tokio::time::timeout(ADVERTISE_TIMEOUT, cmd.output()).await {
        Ok(Ok(out)) if out.status.success() => out,
        Ok(Ok(out)) => {
            tracing::error!("{} --advertise-refs failed: {}", service.name(), String::from_utf8_lossy(&out.stderr));
            return text(StatusCode::INTERNAL_SERVER_ERROR, "Internal error");
        }
        Ok(Err(e)) => {
            tracing::error!("spawning git: {e}");
            return text(StatusCode::INTERNAL_SERVER_ERROR, "Internal error");
        }
        Err(_) => {
            tracing::warn!("{} --advertise-refs timed out", service.name());
            return text(StatusCode::GATEWAY_TIMEOUT, "Timed out");
        }
    };

    // Protocol v2 responses start directly with the capability list; v0/v1
    // need the service announcement first (see git's http-backend.c).
    let v2 = protocol.is_some_and(|p| p.split(':').any(|kv| kv == "version=2"));
    let mut body = Vec::with_capacity(out.stdout.len() + 64);
    if !v2 {
        body.extend_from_slice(pkt_line(&format!("# service={}\n", service.name())).as_bytes());
        body.extend_from_slice(b"0000");
    }
    body.extend_from_slice(&out.stdout);
    (
        [
            (header::CONTENT_TYPE, format!("application/x-{}-advertisement", service.name())),
            (header::CACHE_CONTROL, "no-cache".to_owned()),
        ],
        body,
    )
        .into_response()
}

pub async fn upload_pack(
    State(state): State<AppState>,
    Path((owner, name)): Path<(String, String)>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    rpc(state, owner, name, headers, body, Service::UploadPack).await
}

pub async fn receive_pack(
    State(state): State<AppState>,
    Path((owner, name)): Path<(String, String)>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    rpc(state, owner, name, headers, body, Service::ReceivePack).await
}

async fn rpc(
    state: AppState,
    owner: String,
    name: String,
    headers: HeaderMap,
    body: Body,
    service: Service,
) -> Response {
    let user = match admit(&state, &headers, &owner, &name, service).await {
        Ok(user) => user,
        Err(res) => return res,
    };
    let limits = state.git_ops.limits().clone();
    let progress = Arc::new(Progress::new(limits.slow_rate));
    let mut body = Arriving::new(body, limits.idle, progress.clone());
    // A fetch sends its request at once, and it's small: reading it before
    // the request's turn means a client sending it slowly holds up nobody.
    if service == Service::UploadPack
        && let Err(e) = body.read_ahead(READ_AHEAD).await
    {
        tracing::debug!("git http request body: {e}");
        if e.kind() == std::io::ErrorKind::TimedOut {
            return late();
        }
        return text(StatusCode::BAD_REQUEST, "The request didn't arrive");
    }
    let (target, session, turn) = match authorize(&state, &headers, &owner, &name, service, user).await {
        Ok(r) => r,
        Err(res) => return res,
    };
    state.core.metrics().git_operation(if service.is_write() { "receive-pack" } else { "upload-pack" }, "http");
    let GitSession { path, env, push } = session;
    let mut cmd = git_command(service, &path, true, false, git_protocol(&headers));
    // For pushes: their limits, and the hooks that check them.
    cmd.envs(env);
    let (mut git, GitPipes { mut stdin, stdout, mut stderr }) = match GitProcess::start(cmd) {
        Ok(started) => started,
        Err(e) => {
            tracing::error!("starting git: {e}");
            return text(StatusCode::INTERNAL_SERVER_ERROR, "Internal error");
        }
    };
    let stdout = Some(ReaderStream::with_capacity(stdout, crate::repo::STREAM_CHUNK));
    let mut answer = Answer { stdout, push: push.is_some(), progress: progress.clone() };

    let gzip = headers
        .get(header::CONTENT_ENCODING)
        .is_some_and(|v| v.as_bytes().eq_ignore_ascii_case(b"gzip"));
    let room = push.as_ref().map(|push| push.room(&state.core));
    let mut writer = tokio::spawn(async move {
        // Dropping stdin at the end signals EOF to git.
        match write_body(body, gzip, service == Service::UploadPack, &mut stdin, room).await {
            Ok(false) => Input::Sent,
            Ok(true) => Input::TooLarge,
            Err(e) if stalled(&e) => Input::Stalled,
            Err(e) if no_room(&e) => Input::NoRoom,
            Err(e) => {
                tracing::debug!("git http request body: {e}");
                Input::Sent
            }
        }
    });
    let stop_writing = writer.abort_handle();

    let core = state.core.clone();
    let watched = progress.clone();
    tokio::spawn(async move {
        let mut turn = turn;
        let run = async {
            let mut err_buf = Vec::new();
            let mut buf = [0u8; 4096];
            loop {
                match stderr.read(&mut buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        if err_buf.len() < MAX_STDERR {
                            let take = n.min(MAX_STDERR - err_buf.len());
                            err_buf.extend_from_slice(&buf[..take]);
                        }
                    }
                }
            }
            (git.ended().await, err_buf)
        };
        // A client that falls behind sending gets git to the end of its input
        // (see `Arriving`); one that stops reading would leave git waiting to
        // write, so it's stopped. A slow one gives way to waiting requests.
        let stopped = async {
            let started = Instant::now();
            loop {
                tokio::select! {
                    () = tokio::time::sleep(limits.idle / 30) => {}
                    () = watched.left.notified() => break "nobody waits for its answer any more",
                }
                if watched.unread_for() > limits.unread {
                    break "the client stopped reading";
                }
                if watched.slow(limits.idle) && turn.give_way() {
                    break "the client was slow, and a waiting request got its turn";
                }
                if started.elapsed() > RPC_TIMEOUT {
                    break "it timed out";
                }
            }
        };
        let ended = tokio::select! {
            ended = run => Ok(ended),
            why = stopped => Err(why),
        };
        match ended {
            Ok((Ok(status), _)) if status.success() => {}
            Ok((Ok(status), err_buf)) => {
                let err = String::from_utf8_lossy(&err_buf);
                tracing::warn!(repo = target.repo.id, "{} exited with {status}: {}", service.name(), err.trim());
            }
            Ok((Err(e), _)) => tracing::error!("waiting for git: {e}"),
            Err(why) => {
                // If it's still coming, the rest of the request goes unread.
                stop_writing.abort();
                git.stop().await;
                tracing::info!(repo = target.repo.id, "{} stopped: {why}", service.name());
            }
        }
        // However git ended: it may have made the updates by then.
        if let Some(push) = push
            && let Err(e) = core.after_receive(&target, push).await
        {
            tracing::warn!(repo = target.repo.id, "after push: {e}");
        }
        drop(turn);
    });

    // Answer once git does, or refuses an oversized request (git stops
    // without output when its input is cut off), or the client stops
    // sending it, or git is stopped first.
    let sent = |r: Result<Input, tokio::task::JoinError>| r.unwrap_or_else(|e| if e.is_cancelled() { Input::Stopped } else { Input::Sent });
    let mut input = None;
    let first = tokio::select! {
        biased;
        r = &mut writer => {
            let r = sent(r);
            input = Some(r);
            if r == Input::Sent { answer.next().await } else { None }
        }
        chunk = answer.next() => chunk,
    };
    if first.is_none() && input.is_none() {
        input = Some(sent(writer.await));
    }
    match input {
        Some(Input::TooLarge) => return text(StatusCode::PAYLOAD_TOO_LARGE, "Request too large"),
        Some(Input::Stalled) => return late(),
        Some(Input::NoRoom) => {
            return text(StatusCode::INSUFFICIENT_STORAGE, "The repository's owner is out of storage on this server");
        }
        Some(Input::Stopped) => return try_again("The request came too slowly, and its turn went to another; try again"),
        _ => {}
    }
    (
        [
            (header::CONTENT_TYPE, format!("application/x-{}-result", service.name())),
            (header::CACHE_CONTROL, "no-cache".to_owned()),
        ],
        Body::from_stream(delivered(futures_util::stream::iter(first).chain(answer), progress)),
    )
        .into_response()
}

/// The answer to a request whose client fell behind sending it.
fn late() -> Response {
    text(StatusCode::REQUEST_TIMEOUT, "The rest of the request didn't arrive in time")
}

#[cfg(test)]
mod tests {
    use super::*;
    use keel_git::GitRepo;

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    /// A request body as [`write_body`] takes it.
    fn arriving(body: Body, idle: Duration) -> Arriving {
        Arriving::new(body, idle, Arc::new(Progress::new(SLOW_RATE)))
    }

    /// A body of `count` chunks of `size` bytes, one every `every`.
    fn trickle(count: usize, every: Duration, size: usize) -> Body {
        Body::from_stream(futures_util::stream::iter(0..count).then(move |_| async move {
            tokio::time::sleep(every).await;
            Ok::<_, std::io::Error>(Bytes::from(vec![b'0'; size]))
        }))
    }

    /// `start`, then `size` bytes every `every`, for ever.
    fn dribble(start: &'static [u8], every: Duration, size: usize) -> Body {
        let start = futures_util::stream::iter([Ok::<_, std::io::Error>(Bytes::from_static(start))]);
        let rest = futures_util::stream::unfold((), move |()| async move {
            tokio::time::sleep(every).await;
            Some((Ok(Bytes::from(vec![b'0'; size])), ()))
        });
        Body::from_stream(start.chain(rest))
    }

    #[tokio::test]
    async fn gzip_limit() {
        use std::io::Write;
        let gzip = |len: usize| {
            let mut e = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
            e.write_all(&vec![b'0'; len]).unwrap();
            arriving(Body::from(e.finish().unwrap()), IDLE_LIMIT)
        };
        let plain = |body: Body| arriving(body, IDLE_LIMIT);
        let mut out = Vec::new();
        assert!(!write_body(gzip(1000), true, true, &mut out, None).await.unwrap());
        assert_eq!(out, vec![b'0'; 1000]);
        // Too large, whether git reads it all or gives up early.
        let mut out = Vec::new();
        assert!(write_body(gzip(MAX_NEGOTIATION as usize + 1), true, false, &mut out, None).await.unwrap());
        assert!(out.len() as u64 <= MAX_NEGOTIATION);
        let (stdin, stopped) = tokio::io::duplex(1024);
        drop(stopped);
        assert!(write_body(gzip(MAX_NEGOTIATION as usize + 1), true, true, stdin, None).await.unwrap());
        assert!(write_body(plain(Body::from("not gzip")), true, true, Vec::new(), None).await.is_err());
        let mut out = Vec::new();
        assert!(!write_body(plain(Body::from("plain")), false, true, &mut out, None).await.unwrap());
        assert_eq!(out, b"plain");
        // Uncompressed fetch requests have the same limit; pushes don't.
        let big = || plain(Body::from(vec![b'0'; MAX_NEGOTIATION as usize + 1]));
        let mut out = Vec::new();
        assert!(write_body(big(), false, true, &mut out, None).await.unwrap());
        assert!(out.len() as u64 <= MAX_NEGOTIATION);
        let mut out = Vec::new();
        assert!(!write_body(big(), false, false, &mut out, None).await.unwrap());
        assert_eq!(out.len() as u64, MAX_NEGOTIATION + 1);
    }

    /// A push that others leave no room for ends there: git gets no more of
    /// it.
    #[tokio::test]
    async fn pushes_end_where_the_room_does() {
        const MIB: usize = 1 << 20;
        let site = crate::tests::Site::start("push-room", |config| config.quota_bytes = Some(5 * MIB as u64)).await;
        let core = &site.state.core;
        let bob = site.user("bob").await;
        let repo = core.create_repo(&bob, "x", "", false).await.unwrap();
        let target = GitTarget { repo, wiki: false };
        let push = || async { core.git_session(&target, Some(&Pusher::Password(bob.id))).await.unwrap().unwrap().push.unwrap() };
        let send = async |mib: usize, gzip: bool, room: PushRoom| {
            let body = vec![b'0'; mib * MIB];
            let body = if gzip {
                use std::io::Write;
                let mut e = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
                e.write_all(&body).unwrap();
                e.finish().unwrap()
            } else {
                body
            };
            let mut out = Vec::new();
            let sent = write_body(arriving(Body::from(body), IDLE_LIMIT), gzip, false, &mut out, Some(room)).await;
            (sent, out.len())
        };
        // Git is told the same limit for both.
        let (first, second) = (push().await, push().await);
        assert!(matches!(send(3, false, first.room(core)).await, (Ok(false), n) if n == 3 * MIB));
        // What the first one sent stays held until it's done.
        for gzip in [false, true] {
            let (sent, got) = send(3, gzip, second.room(core)).await;
            assert!(no_room(&sent.unwrap_err()) && got < 2 * MIB, "{got}");
        }
        drop(first);
        assert!(matches!(send(3, false, second.room(core)).await, (Ok(false), n) if n == 3 * MIB));
        drop(second);

        // The client is told: here the room goes after git has started.
        let before = core.storage_room(bob.id, 0).await.unwrap();
        let update = format!("{} {} refs/heads/main\0report-status", "0".repeat(40), "1".repeat(40));
        let (go_on, waits) = tokio::sync::oneshot::channel::<()>();
        let start = futures_util::stream::iter([Ok::<_, std::io::Error>(format!("{}0000", pkt_line(&update)).into_bytes())]);
        let rest = futures_util::stream::once(async move {
            waits.await.unwrap();
            Ok(vec![b'0'; MIB])
        });
        let push = reqwest::Client::new()
            .post(format!("{}/bob/x.git/git-receive-pack", core.config.base_url))
            .basic_auth("bob", Some("password1"))
            .body(reqwest::Body::wrap_stream(start.chain(rest)))
            .send();
        let others = async {
            until("git has the start", async || core.storage_room(bob.id, 0).await.unwrap() != before).await;
            let left = core.storage_room(bob.id, 0).await.unwrap().unwrap();
            let room = core.reserve_storage(bob.id, left).await.unwrap();
            go_on.send(()).unwrap();
            room
        };
        let (answer, _room) = tokio::join!(push, others);
        assert_eq!(answer.unwrap().status(), StatusCode::INSUFFICIENT_STORAGE);
    }

    #[test]
    fn pkt_lines() {
        assert_eq!(pkt_line("# service=git-upload-pack\n"), "001e# service=git-upload-pack\n");
    }

    #[tokio::test]
    async fn turns_are_shared() {
        let ops = GitOps::with_limits(Limits { all: 4, anonymous: 2, per_account: 2, wait: ms(200), ..Limits::default() });
        // Anonymous requests have half the turns, and so does an account here.
        let anonymous = [ops.turn(None).await.unwrap(), ops.turn(None).await.unwrap()];
        assert_eq!(ops.turn(None).await.err(), Some(Busy::Server));
        let ada = [ops.turn(Some(1)).await.unwrap(), ops.turn(Some(1)).await.unwrap()];
        assert_eq!(ops.turn(Some(1)).await.err(), Some(Busy::Account));
        // With every turn taken, others wait for the next, but not for long.
        assert_eq!(ops.turn(Some(2)).await.err(), Some(Busy::Server));
        let done = async {
            tokio::time::sleep(ms(50)).await;
            drop(ada);
        };
        let (bob, ()) = tokio::join!(ops.turn(Some(2)), done);
        assert!(bob.is_ok());
        // Accounts without requests are forgotten.
        drop((anonymous, bob));
        let carol = ops.turn(Some(3)).await.unwrap();
        assert_eq!(ops.0.lock().held.len(), 1);
        drop(carol);

        // A request that goes away while it waits leaves nothing behind,
        // even if it went just as it got its turn.
        let ops = GitOps::with_limits(Limits { all: 1, ..Limits::default() });
        let only = ops.turn(None).await.unwrap();
        assert!(tokio::time::timeout(ms(20), ops.turn(Some(1))).await.is_err());
        assert!(ops.0.lock().waiting.is_empty());
        let mut waiting = Box::pin(ops.turn(Some(1)));
        assert!(tokio::time::timeout(ms(20), &mut waiting).await.is_err());
        drop(only);
        assert_eq!(ops.0.lock().running, 1, "the turn went to the one waiting");
        drop(waiting);
        let turns = ops.0.lock();
        assert_eq!((turns.running, turns.held.len(), turns.waiting.len()), (0, 0, 0));
    }

    #[tokio::test]
    async fn freed_turns_go_to_those_with_fewest() {
        let ops = GitOps::with_limits(Limits { all: 3, anonymous: 2, per_account: 2, wait: ms(2000), ..Limits::default() });
        let mut ada = vec![ops.turn(Some(1)).await.unwrap(), ops.turn(Some(1)).await.unwrap()];
        let _anonymous = ops.turn(None).await.unwrap();
        // An anonymous request waits for a turn, then bob's does.
        let (o, p) = (ops.clone(), ops.clone());
        let other = tokio::spawn(async move { o.turn(None).await });
        tokio::time::sleep(ms(20)).await;
        let bob = tokio::spawn(async move { p.turn(Some(2)).await });
        tokio::time::sleep(ms(20)).await;
        // Bob has none, anonymous requests have one: the next turn is his,
        // though he came later.
        ada.pop();
        let bob = bob.await.unwrap().unwrap();
        tokio::time::sleep(ms(20)).await;
        assert!(!other.is_finished());
        ada.pop();
        let other = other.await.unwrap().unwrap();
        drop((bob, other));
    }

    /// CI jobs, more of them at once than there are turns for them, each
    /// taking a while: those that don't get a turn at once queue for one,
    /// anonymous (cloning a public repository) or not, rather than fail.
    #[tokio::test(start_paused = true)]
    async fn ci_jobs_wait_for_their_turns() {
        let ops = GitOps::new();
        let job = |who: Option<i64>| {
            let ops = ops.clone();
            tokio::spawn(async move {
                let turn = ops.turn(who).await?;
                tokio::time::sleep(Duration::from_secs(30)).await;
                drop(turn);
                Ok::<_, Busy>(())
            })
        };
        // Anonymous jobs, and with them jobs sharing one token: more than
        // either may have, and with the server full.
        let jobs: Vec<_> = (0..3 * ANONYMOUS_GIT_OPS)
            .map(|_| job(None))
            .chain((0..3 * GIT_OPS_PER_ACCOUNT).map(|_| job(Some(1))))
            .chain((0..CONCURRENT_GIT_OPS).map(|i| job(Some(2 + i as i64))))
            .collect();
        for job in jobs {
            job.await.unwrap().unwrap();
        }
        // The wait has an end, though.
        let mut held = Vec::new();
        for _ in 0..ANONYMOUS_GIT_OPS {
            held.push(ops.turn(None).await.unwrap());
        }
        let started = tokio::time::Instant::now();
        assert_eq!(ops.turn(None).await.err(), Some(Busy::Server));
        let waited = started.elapsed();
        assert!(waited >= TURN_WAIT && waited < TURN_WAIT + Duration::from_secs(1), "{waited:?}");
        drop(held);
    }

    #[tokio::test]
    async fn requests_wait_for_turns_and_say_why_they_got_none() {
        let ops = GitOps::with_limits(Limits { all: 2, anonymous: 1, per_account: 1, wait: ms(600), ..Limits::default() });
        let (ada, anonymous) = (ops.turn(Some(1)).await.unwrap(), ops.turn(None).await.unwrap());
        // Ada's next request waits for her turn, an anonymous one for theirs,
        // and bob's for a free one.
        let waiter = |who: Option<i64>| {
            let ops = ops.clone();
            tokio::spawn(async move { ops.turn(who).await })
        };
        let (next, other, bob) = (waiter(Some(1)), waiter(None), waiter(Some(2)));
        tokio::time::sleep(ms(300)).await;
        assert!(!next.is_finished() && !other.is_finished() && !bob.is_finished());
        drop((ada, anonymous));
        let (next, other) = (next.await.unwrap().unwrap(), other.await.unwrap().unwrap());
        // Bob waited for longer than that, and got none.
        assert_eq!(bob.await.unwrap().err(), Some(Busy::Server));
        assert_eq!(ops.turn(Some(1)).await.err(), Some(Busy::Account));
        drop((next, other));
    }

    #[tokio::test]
    async fn slow_requests_give_way() {
        let ops = GitOps::with_limits(Limits { all: 4, anonymous: 2, per_account: 3, wait: ms(2000), ..Limits::default() });
        let waiter = |who: Option<i64>| {
            let ops = ops.clone();
            tokio::spawn(async move { ops.turn(who).await })
        };
        let [mut ada, mut ada2] = [ops.turn(Some(1)).await.unwrap(), ops.turn(Some(1)).await.unwrap()];
        let mut bob = ops.turn(Some(2)).await.unwrap();
        let mut anonymous = ops.turn(None).await.unwrap();
        // While nobody waits, slow requests keep their turns.
        assert!(!ada.give_way());
        // Carol, with none, waits: only ada has two more...
        let carol = waiter(Some(3));
        tokio::time::sleep(ms(20)).await;
        assert!(!bob.give_way());
        assert!(!anonymous.give_way());
        assert!(ada.give_way());
        // ...and one turn is enough for her.
        assert!(!ada2.give_way());
        drop(ada);
        let carol = carol.await.unwrap().unwrap();
        // Anonymous requests give way to each other.
        let other = waiter(None);
        tokio::time::sleep(ms(20)).await;
        assert!(!ada2.give_way());
        assert!(anonymous.give_way());
        drop(anonymous);
        let other = other.await.unwrap().unwrap();
        // An account's own requests don't take each other's turns.
        let again = waiter(Some(1));
        tokio::time::sleep(ms(20)).await;
        assert!(!ada2.give_way());
        drop((ada2, bob, carol, other));
        assert!(again.await.unwrap().is_ok());
    }

    #[tokio::test]
    async fn requests_that_fall_behind() {
        use std::io::Write;
        let idle = ms(300);
        // The start of a request, then nothing: a push, a fetch, a gzipped
        // fetch.
        let mut e = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        e.write_all(&vec![b'0'; 100_000]).unwrap();
        let mut gzipped = e.finish().unwrap();
        gzipped.truncate(gzipped.len() / 2);
        for (start, gzip, negotiation) in [(b"0000".to_vec(), false, false), (b"0000".to_vec(), false, true), (gzipped, true, true)] {
            let start = futures_util::stream::iter([Ok::<_, std::io::Error>(Bytes::from(start))]);
            let body = Body::from_stream(start.chain(futures_util::stream::pending()));
            let e = write_body(arriving(body, idle), gzip, negotiation, Vec::new(), None).await.unwrap_err();
            assert!(stalled(&e), "{e:#}");
        }
        // One that keeps coming, but too slowly, fails long before it's in.
        let started = Instant::now();
        let e = write_body(arriving(trickle(100, ms(30), 16), idle), false, false, Vec::new(), None).await.unwrap_err();
        assert!(stalled(&e), "{e:#}");
        assert!(started.elapsed() < ms(1500), "{:?}", started.elapsed());
        // One that comes fast enough is fine, however long it takes...
        let mut out = Vec::new();
        assert!(!write_body(arriving(trickle(20, ms(30), 256), idle), false, false, &mut out, None).await.unwrap());
        assert_eq!(out.len(), 20 * 256);
        // ...and so is git taking its time reading it.
        let chunks = (0..3).map(|_| Ok::<_, std::io::Error>(Bytes::from(vec![b'0'; 64])));
        let (stdin, mut git) = tokio::io::duplex(64);
        let slow_git = async {
            let (mut buf, mut read) = ([0; 64], 0);
            loop {
                tokio::time::sleep(idle).await;
                match git.read(&mut buf).await {
                    Ok(0) | Err(_) => break read,
                    Ok(n) => read += n,
                }
            }
        };
        let body = arriving(Body::from_stream(futures_util::stream::iter(chunks)), idle);
        let (written, read) = tokio::join!(write_body(body, false, false, stdin, None), slow_git);
        assert!(!written.unwrap());
        assert_eq!(read, 3 * 64);
    }

    #[tokio::test]
    async fn progress() {
        let idle = ms(100);
        let progress = Arc::new(Progress::new(SLOW_RATE));
        // A request is slow once it's been awaited for `idle`, less the time
        // what came meanwhile takes at SLOW_RATE...
        progress.awaiting(Instant::now());
        tokio::time::sleep(idle).await;
        assert!(progress.slow(idle));
        progress.arrived(SLOW_RATE as usize / 2, false);
        assert!(!progress.slow(idle));
        progress.awaiting(Instant::now());
        tokio::time::sleep(idle).await;
        progress.arrived(0, false);
        assert!(progress.slow(idle));
        // ...until it has caught up, or it's all there.
        progress.arrived(SLOW_RATE as usize, false);
        assert_eq!(progress.request_behind(), Duration::ZERO);
        progress.awaiting(Instant::now());
        tokio::time::sleep(idle).await;
        progress.arrived(0, true);
        assert!(!progress.slow(idle));

        // The first chunk of an answer waits from the start; each one handed
        // out waits until the next is asked for.
        let chunk = |s: &'static str| Ok::<_, std::io::Error>(Bytes::from_static(s.as_bytes()));
        let mut chunks = Box::pin(delivered(futures_util::stream::iter([chunk("1"), chunk("2")]), progress.clone()));
        tokio::time::sleep(ms(50)).await;
        assert!(progress.unread_for() >= ms(50));
        assert_eq!(chunks.next().await.unwrap().unwrap(), "1");
        assert!(progress.unread_for() < ms(50));
        tokio::time::sleep(ms(50)).await;
        assert!(progress.unread_for() >= ms(50));
        assert_eq!(chunks.next().await.unwrap().unwrap(), "2");
        assert!(chunks.next().await.is_none());
        assert_eq!(progress.unread_for(), Duration::ZERO);
        // Waiting for git isn't waiting for the client.
        let progress = Arc::new(Progress::new(SLOW_RATE));
        let mut chunks = Box::pin(delivered(futures_util::stream::pending(), progress.clone()));
        assert!(tokio::time::timeout(idle * 2, chunks.next()).await.is_err());
        assert_eq!(progress.unread_for(), Duration::ZERO);
        assert!(!progress.slow(idle));
    }

    #[tokio::test]
    async fn answers_that_fall_behind() {
        let idle = ms(300);
        // An answer as hyper takes it far away, where little fits on the
        // way: the next chunk soon after each, as the client makes room.
        let answer = |size: usize| {
            let progress = Arc::new(Progress::new(SLOW_RATE));
            let chunks = std::iter::repeat_with(move || Ok(Bytes::from(vec![b'0'; size])));
            (Box::pin(delivered(futures_util::stream::iter(chunks), progress.clone())), progress)
        };
        // Taken slower than SLOW_RATE, it falls behind, though no chunk
        // waits for long...
        let (mut chunks, progress) = answer(512);
        let started = Instant::now();
        while !progress.slow(idle) {
            assert!(started.elapsed() < Duration::from_secs(5), "512 bytes every 80 ms isn't slow");
            chunks.next().await;
            tokio::time::sleep(ms(80)).await;
        }
        // ...and taken faster, it doesn't.
        let (mut chunks, progress) = answer(4096);
        for _ in 0..20 {
            tokio::time::sleep(ms(30)).await;
            chunks.next().await;
            assert!(!progress.slow(idle));
        }
    }

    /// A data directory for a test, deleted afterwards.
    struct TestDir(std::path::PathBuf);

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// A server with accounts `ada` (an administrator) and `others`, the
    /// password of each being `password-<name>`, and ada's public
    /// repository `engine`; git turns as in `ops`.
    async fn server(ops: GitOps, others: &[&str]) -> (AppState, keel_core::Repo, TestDir) {
        server_with(ops, others, None).await
    }

    /// The same, with `program` as keel's own (see [`keel_core::Config`]).
    async fn server_with(ops: GitOps, others: &[&str], program: Option<std::path::PathBuf>) -> (AppState, keel_core::Repo, TestDir) {
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = TestDir(std::env::temp_dir().join(format!("keel-web-githttp-{}-{n}", std::process::id())));
        let config = keel_core::Config { data_dir: dir.0.clone(), program, ..keel_core::Config::default() };
        let core = keel_core::Core::open(config).await.unwrap();
        let mut state = AppState::build(core);
        Arc::get_mut(&mut state.0).expect("not shared yet").git_ops = ops;
        let ada = state.core.register("ada", "ada@example.com", "password-ada").await.unwrap();
        for name in others {
            state.core.register(name, &format!("{name}@example.com"), &format!("password-{name}")).await.unwrap();
        }
        let repo = state.core.create_repo(&ada, "engine", "", false).await.unwrap();
        (state, repo, dir)
    }

    fn signed_in_as(name: &str) -> HeaderMap {
        use base64::Engine;
        let credentials = base64::engine::general_purpose::STANDARD.encode(format!("{name}:password-{name}"));
        let mut headers = HeaderMap::new();
        headers.insert(header::AUTHORIZATION, HeaderValue::from_str(&format!("Basic {credentials}")).unwrap());
        headers
    }

    /// `info/refs` of ada's repository: the first request of a clone,
    /// fetch (`git-upload-pack`) or push (`git-receive-pack`).
    fn info(state: &AppState, service: &str, headers: HeaderMap) -> impl Future<Output = Response> + use<> {
        let query = InfoRefsQuery { service: Some(service.to_owned()) };
        info_refs(State(state.clone()), Path(("ada".to_owned(), "engine.git".to_owned())), Query(query), headers)
    }

    fn fetch(state: &AppState, headers: HeaderMap, body: Body) -> impl Future<Output = Response> + use<> {
        rpc(state.clone(), "ada".to_owned(), "engine.git".to_owned(), headers, body, Service::UploadPack)
    }

    /// Runs git in the repository at `path` with `input`; its output.
    fn git(path: &std::path::Path, args: &[&str], input: &[u8]) -> String {
        use std::io::Write;
        let mut child = std::process::Command::new("git")
            .arg("-C")
            .arg(path)
            .args(args)
            .envs([("GIT_AUTHOR_NAME", "Ada"), ("GIT_AUTHOR_EMAIL", "ada@example.com")])
            .envs([("GIT_COMMITTER_NAME", "Ada"), ("GIT_COMMITTER_EMAIL", "ada@example.com")])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(input).unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    }

    /// Makes `main` of `repo` a commit of `size` random bytes, far more than
    /// fits on the way to a client; the request (protocol v0) to fetch it.
    fn big_commit(state: &AppState, repo: &keel_core::Repo, size: usize) -> String {
        let path = state.core.repo_path(repo);
        let mut data = vec![0; size];
        getrandom::fill(&mut data).unwrap();
        let blob = git(&path, &["hash-object", "-w", "--stdin"], &data);
        let tree = git(&path, &["mktree"], format!("100644 blob {blob}\tbig.bin\n").as_bytes());
        let commit = git(&path, &["commit-tree", &tree, "-m", "Big"], b"");
        git(&path, &["update-ref", "refs/heads/main", &commit], b"");
        format!("{}0000{}", pkt_line(&format!("want {commit} side-band-64k\n")), pkt_line("done\n"))
    }

    #[tokio::test]
    async fn fetch_requests_are_read_before_their_turn() {
        let limits = Limits { all: 2, anonymous: 1, per_account: 1, wait: ms(300), idle: ms(500), ..Limits::default() };
        let (state, _, _dir) = server(GitOps::with_limits(limits), &[]).await;
        // Fetches whose request never arrives, or trickles in, more than
        // there are turns...
        let never = || Body::from_stream(futures_util::stream::pending::<std::io::Result<Bytes>>());
        let mut silent: Vec<_> = (0..2).map(|_| tokio::spawn(fetch(&state, HeaderMap::new(), never()))).collect();
        silent.extend((0..2).map(|_| tokio::spawn(fetch(&state, signed_in_as("ada"), dribble(b"fff0", ms(50), 1)))));
        tokio::time::sleep(ms(200)).await;
        // ...have none, so others have theirs at once, anonymous ones too.
        assert_eq!(state.git_ops.0.lock().running, 0);
        assert_eq!(info(&state, "git-upload-pack", HeaderMap::new()).await.status(), StatusCode::OK);
        assert_eq!(info(&state, "git-upload-pack", signed_in_as("ada")).await.status(), StatusCode::OK);
        // They fail once they've fallen behind.
        for request in silent {
            let res = tokio::time::timeout(Duration::from_secs(10), request).await.unwrap().unwrap();
            assert_eq!(res.status(), StatusCode::REQUEST_TIMEOUT);
        }
    }

    #[tokio::test]
    async fn slow_accounts_cant_keep_everyone_waiting() {
        let limits = Limits { all: 4, anonymous: 2, per_account: 2, wait: Duration::from_secs(5), idle: ms(300), ..Limits::default() };
        let (state, _, _dir) = server(GitOps::with_limits(limits), &["mallory1", "mallory2"]).await;
        for name in ["mallory1", "mallory2"] {
            let user = state.core.user_by_name(name).await.unwrap().unwrap();
            state.core.create_repo(&user, "junk", "", false).await.unwrap();
        }
        // Two accounts take every turn with pushes to repositories of their
        // own, sending fast enough not to fail, but slowly ("fff0" starts a
        // pkt-line of 65516 bytes, so git waits for the rest).
        let push = |name: &str| {
            let body = dribble(b"fff0", ms(20), 64);
            rpc(state.clone(), name.to_owned(), "junk.git".to_owned(), signed_in_as(name), body, Service::ReceivePack)
        };
        let pushes: Vec<_> = ["mallory1", "mallory1", "mallory2", "mallory2"].map(|name| tokio::spawn(push(name))).into();
        let started = Instant::now();
        loop {
            let running = state.git_ops.0.lock().running;
            if running == 4 {
                break;
            }
            assert!(started.elapsed() < Duration::from_secs(10), "{running} pushes have a turn");
            tokio::time::sleep(ms(10)).await;
        }
        // Ada still gets one, from one of them, once it has fallen behind.
        assert_eq!(info(&state, "git-receive-pack", signed_in_as("ada")).await.status(), StatusCode::OK);
        // That push is told to try again.
        tokio::time::sleep(ms(100)).await;
        let (done, _running): (Vec<_>, Vec<_>) = pushes.into_iter().partition(|p| p.is_finished());
        assert_eq!(done.len(), 1);
        for push in done {
            assert_eq!(push.await.unwrap().status(), StatusCode::SERVICE_UNAVAILABLE);
        }
    }

    #[tokio::test]
    async fn clients_that_stop_reading_lose_their_turn() {
        let idle = ms(300);
        let limits = Limits { all: 1, anonymous: 1, per_account: 1, wait: Duration::from_secs(5), idle, ..Limits::default() };
        let (state, repo, _dir) = server(GitOps::with_limits(limits), &[]).await;
        let request = big_commit(&state, &repo, 2 << 20);
        let res = fetch(&state, HeaderMap::new(), Body::from(request)).await;
        assert_eq!(res.status(), StatusCode::OK);
        // Nobody reads the answer: once another request waits for the turn,
        // git is stopped and it gets it, once it's clear the client won't
        // read on.
        let started = Instant::now();
        assert_eq!(info(&state, "git-upload-pack", HeaderMap::new()).await.status(), StatusCode::OK);
        assert!(started.elapsed() >= idle / 2, "{:?}", started.elapsed());
        let answer = axum::body::to_bytes(res.into_body(), usize::MAX).await.unwrap_or_default();
        assert!(answer.len() < 2 << 20, "the answer was cut short");
    }

    #[tokio::test]
    async fn clients_that_read_slowly_lose_their_turn() {
        // The rates are scaled up: anything under 4 MiB/s is slow here.
        let limits = Limits {
            all: 1,
            anonymous: 1,
            per_account: 1,
            wait: Duration::from_secs(5),
            idle: ms(300),
            slow_rate: 4 << 20,
            unread: Duration::from_secs(20),
        };
        let (state, repo, _dir) = server(GitOps::with_limits(limits), &[]).await;
        let size = 8 << 20;
        let request = big_commit(&state, &repo, size);
        let app = axum::Router::new()
            .route("/{owner}/{repo}/git-upload-pack", axum::routing::post(upload_pack))
            .with_state(state.clone());
        // Small socket buffers both ways, as on the way to a client far
        // away: keel sees each chunk of the answer taken long before the
        // idle limit, though the client reads only about 1 MiB/s.
        let listening = tokio::net::TcpSocket::new_v4().unwrap();
        listening.set_send_buffer_size(16 * 1024).unwrap();
        listening.bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let listener = listening.listen(16).unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await });
        let socket = tokio::net::TcpSocket::new_v4().unwrap();
        socket.set_recv_buffer_size(16 * 1024).unwrap();
        let mut socket = socket.connect(addr).await.unwrap();
        let head = format!(
            "POST /ada/engine.git/git-upload-pack HTTP/1.1\r\nHost: keel\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            request.len()
        );
        socket.write_all(format!("{head}{request}").as_bytes()).await.unwrap();
        let reading = tokio::spawn(async move {
            let (mut answer, mut buf) = (0, vec![0; 16 * 1024]);
            loop {
                match socket.read(&mut buf).await {
                    Ok(0) | Err(_) => break answer,
                    Ok(n) => answer += n,
                }
                tokio::time::sleep(ms(16)).await;
            }
        });
        let started = Instant::now();
        while state.git_ops.0.lock().running == 0 {
            assert!(started.elapsed() < Duration::from_secs(10), "the fetch has no turn");
            tokio::time::sleep(ms(10)).await;
        }
        // Another request waits for the turn, and gets it once the client
        // is far enough behind.
        assert_eq!(info(&state, "git-upload-pack", HeaderMap::new()).await.status(), StatusCode::OK);
        let answer = reading.await.unwrap();
        assert!(answer < size, "the answer was cut short");
    }

    #[tokio::test]
    async fn unread_answers_are_given_up_on() {
        let limits = Limits { idle: ms(100), unread: ms(800), ..Limits::default() };
        let (state, repo, _dir) = server(GitOps::with_limits(limits), &[]).await;
        let request = big_commit(&state, &repo, 2 << 20);
        let res = fetch(&state, HeaderMap::new(), Body::from(request)).await;
        assert_eq!(res.status(), StatusCode::OK);
        // Nobody reads the answer, and no request waits: git keeps its turn
        // for a while...
        tokio::time::sleep(ms(400)).await;
        assert_eq!(state.git_ops.0.lock().running, 1);
        // ...then it's stopped.
        tokio::time::sleep(ms(1000)).await;
        assert_eq!(state.git_ops.0.lock().running, 0);
        drop(res);
    }

    #[tokio::test]
    async fn slow_readers_keep_going() {
        // Between the times hyper can hand on more of the answer, which come
        // once a good part of what's waiting in the socket has been read,
        // the client looks idle for far longer than this.
        let limits = Limits { idle: ms(50), unread: Duration::from_secs(20), ..Limits::default() };
        let (state, repo, _dir) = server(GitOps::with_limits(limits), &[]).await;
        let size = 6 << 20;
        let request = big_commit(&state, &repo, size);
        let app = axum::Router::new()
            .route("/{owner}/{repo}/git-upload-pack", axum::routing::post(upload_pack))
            .with_state(state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await });
        // A small receive buffer, so that most of the answer waits on keel's
        // side, as it would for a slow client far away.
        let socket = tokio::net::TcpSocket::new_v4().unwrap();
        socket.set_recv_buffer_size(64 * 1024).unwrap();
        let mut socket = socket.connect(addr).await.unwrap();
        let head = format!(
            "POST /ada/engine.git/git-upload-pack HTTP/1.1\r\nHost: keel\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            request.len()
        );
        socket.write_all(format!("{head}{request}").as_bytes()).await.unwrap();
        // The client reads steadily, but slower than keel could send.
        let (mut answer, mut buf) = (Vec::new(), vec![0; 32 * 1024]);
        loop {
            let n = socket.read(&mut buf).await.unwrap();
            if n == 0 {
                break;
            }
            answer.extend_from_slice(&buf[..n]);
            tokio::time::sleep(ms(10)).await;
        }
        assert!(answer.len() > size, "the answer was cut short at {} bytes", answer.len());
    }

    #[tokio::test]
    async fn access_is_decided_with_the_turn() {
        let limits = Limits { all: 1, anonymous: 1, per_account: 1, wait: Duration::from_secs(5), ..Limits::default() };
        let (state, repo, _dir) = server(GitOps::with_limits(limits), &["bob", "carol", "dave"]).await;
        for name in ["bob", "carol", "dave"] {
            state.core.set_collaborator(&repo, name, Access::Write).await.unwrap();
        }
        // Their pushes wait for the only turn...
        let held = state.git_ops.turn(None).await.unwrap();
        let pushes: Vec<_> = ["bob", "carol", "dave"]
            .into_iter()
            .map(|name| tokio::spawn(info(&state, "git-receive-pack", signed_in_as(name))))
            .collect();
        tokio::time::sleep(ms(300)).await;
        assert!(pushes.iter().all(|p| !p.is_finished()));
        // ...while bob is no longer a collaborator, and carol's account is
        // disabled.
        let user = async |name: &str| state.core.user_by_name(name).await.unwrap().unwrap();
        state.core.remove_collaborator(repo.id, user("bob").await.id).await.unwrap();
        state.core.set_disabled(&user("ada").await, &user("carol").await, true).await.unwrap();
        drop(held);
        let mut statuses = Vec::new();
        for push in pushes {
            statuses.push(push.await.unwrap().status());
        }
        assert_eq!(statuses, [StatusCode::FORBIDDEN, StatusCode::UNAUTHORIZED, StatusCode::OK]);
    }

    /// Waits until `done`, for a while.
    async fn until(what: &str, mut done: impl AsyncFnMut() -> bool) {
        let started = Instant::now();
        while !done().await {
            assert!(started.elapsed() < Duration::from_secs(20), "{what}");
            tokio::time::sleep(ms(10)).await;
        }
    }

    #[tokio::test]
    async fn pushes_count_though_the_client_has_left() {
        // In place of keel, the hooks run a script that takes its time.
        // (Another process writes it: see the tests of `pushes`.)
        let programs = TestDir(std::env::temp_dir().join(format!("keel-web-githttp-hook-{}", std::process::id())));
        std::fs::create_dir_all(&programs.0).unwrap();
        let program = programs.0.join("keel");
        let script = "#!/bin/sh\n[ -n \"$KEEL_PUSH\" ] || exit 0\n\
                      case $2 in\npre-receive) cat >\"$KEEL_PUSH/asked\"; >\"${0%/*}/asked\"; sleep 1 ;;\n\
                      post-receive) cat >\"$KEEL_PUSH/made\" ;;\nesac\n";
        git(&programs.0, &["-c", "alias.x=!f() { cat >keel && chmod +x keel; }; f", "x"], script.as_bytes());
        let (state, repo, _dir) = server_with(GitOps::new(), &[], Some(program)).await;
        let path = state.core.repo_path(&repo);
        let commit = git(&path, &["commit-tree", "4b825dc642cb6eb9a060e54bf8d69288fbee4904", "-m", "Empty"], b"");
        let update = format!("{} {commit} refs/heads/topic\0report-status", "0".repeat(40));
        // Pushes it, with a pack of no objects.
        let mut request = format!("{}0000PACK\0\0\0\x02\0\0\0\0", pkt_line(&update)).into_bytes();
        request.extend(hex::decode("029d08823bd8a8eab510ad6ac75c823cfd3ed31e").unwrap());
        let push = rpc(state.clone(), "ada".into(), "engine.git".into(), signed_in_as("ada"), Body::from(request), Service::ReceivePack);
        let push = tokio::spawn(push);
        until("the hook runs", async || programs.0.join("asked").exists()).await;
        // The client leaves before git has answered: the request is dropped.
        push.abort();
        assert!(push.await.unwrap_err().is_cancelled());
        assert!(GitRepo::open(&path).unwrap().branch_tip("topic").is_none(), "it hasn't taken effect");
        // It takes effect all the same, and is handled as any other.
        let ada = state.core.user_by_name("ada").await.unwrap().unwrap();
        until("the push is recorded", async || !state.core.user_events(ada.id, None, None, 9).await.unwrap().is_empty()).await;
        assert!(GitRepo::open(&path).unwrap().branch_tip("topic").is_some());
        assert_eq!(state.git_ops.0.lock().running, 0);
    }

    #[tokio::test]
    async fn fetches_stop_once_the_client_has_left() {
        let (state, repo, _dir) = server(GitOps::new(), &[]).await;
        let request = big_commit(&state, &repo, 4 << 20);
        let res = fetch(&state, HeaderMap::new(), Body::from(request)).await;
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(state.git_ops.0.lock().running, 1);
        drop(res);
        until("git is stopped", async || state.git_ops.0.lock().running == 0).await;
    }
}
