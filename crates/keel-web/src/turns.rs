//! Turns for what keeps the server busy for as long as somebody's connection
//! takes: git for clones, fetches and pushes, archives, and files uploaded
//! in the browser. Only so many have one at a time. The others wait for
//! theirs, and requests of slow clients give way to them.
//!
//! What's worked out from a repository for a page takes turns as well (see
//! [`Limits::for_work`]): how long that takes is up to whose content it is.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard};
use std::task::Poll;
use std::time::{Duration, Instant};

use bytes::Bytes;
use futures_util::{Stream, StreamExt};
use keel_git::Whose;
use tokio::sync::{Notify, oneshot};

/// How many turns there are for one kind of request, and who keeps theirs.
#[derive(Clone, Debug)]
pub(crate) struct Limits {
    pub all: usize,
    /// How many of them anonymous requests may have together, and how many
    /// each account may have: neither a flood of anonymous requests nor one
    /// account can take them all.
    pub anonymous: usize,
    pub per_account: usize,
    /// How long a request waits for its turn before it's turned away.
    /// Meanwhile it takes nothing but its connection.
    pub wait: Duration,
    /// A client that sends its request, or takes the answer, slower than
    /// this (in bytes a second) falls behind. That's judged by how much gets
    /// through, not by how long each chunk takes. The answer waits in
    /// buffers on the way (hyper's, the socket's, a proxy's), and how big
    /// they are, not the client, decides how often keel sees some of it
    /// taken: every 64 KiB or so far away, close to a MB at a time on one
    /// machine.
    pub slow_rate: u32,
    /// A request whose client is this far behind, either way, gives its turn
    /// to a waiting request (see [`Turn::give_way`]).
    pub idle: Duration,
    /// How many turns more than others an account has to have for its slow
    /// requests to give way to theirs. With two, passing a turn on doesn't
    /// just turn the tables. With one, a few slow requests with a turn each
    /// can't keep everyone else waiting, which matters where there are few.
    pub lead: usize,
    /// How long git waits for a client that takes none of the answer, when
    /// no other request needs its turn. A client that's reading can look
    /// like that for minutes: what keel hands on waits in buffers on the way
    /// (the socket's, a proxy's: a few MB on one machine), and keel only
    /// sees it taken once they've drained by a good part (a socket's, by a
    /// third).
    pub unread: Duration,
    /// Longest that a request keeps its turn, however it's going.
    pub longest: Duration,
}

impl Limits {
    /// For work that no client can slow down: `all` at once, and at most half
    /// of them for the same account. There are always two, so that nobody has
    /// them all.
    pub(crate) fn for_work(all: usize, wait: Duration) -> Self {
        let all = all.max(2);
        Self {
            all,
            anonymous: all / 2,
            per_account: all / 2,
            wait,
            slow_rate: 1,
            idle: Duration::MAX,
            lead: 1,
            unread: Duration::MAX,
            longest: Duration::MAX,
        }
    }

    /// How many turns `who` may have.
    fn cap(&self, who: Option<i64>) -> usize {
        if who.is_some() { self.per_account } else { self.anonymous }
    }
}

/// The turns for one kind of request. One that frees up goes to the waiting
/// request whose account (or anonymous requests, together) has the fewest,
/// so several accounts can't keep everyone else waiting by taking up each
/// turn as it frees up.
#[derive(Clone)]
pub(crate) struct Turns(Arc<Shared>);

struct Shared {
    limits: Limits,
    state: Mutex<State>,
}

/// Who has the turns, and who waits for one. `None` is anonymous requests,
/// `Some` an account.
#[derive(Default)]
struct State {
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

impl State {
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

/// A request's turn; the next request gets it when it's dropped.
pub(crate) struct Turn {
    shared: Arc<Shared>,
    who: Option<i64>,
    giving_way: bool,
}

/// Why a request got no turn.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Busy {
    /// Its account has as many as it may.
    Account,
    Server,
}

/// Why a request had to end before it was done.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Stop {
    /// Nobody waits for the answer any more.
    Left,
    /// The client took none of the answer for [`Limits::unread`].
    Unread,
    /// The client was slow, and a waiting request got the turn.
    Slow,
    /// It took [`Limits::longest`].
    TooLong,
    /// There wasn't enough memory for all the git that ran.
    NoMemory,
}

impl Stop {
    /// What to tell the client.
    pub(crate) fn message(self) -> &'static str {
        match self {
            Self::Left | Self::Unread => "Nothing was read for too long, so this was stopped.",
            Self::Slow => "The connection was slow and others were waiting, so this was stopped. Try again later.",
            Self::TooLong => "This took too long, so it was stopped.",
            Self::NoMemory => "The server is short of memory, so this was stopped. Try again in a few minutes.",
        }
    }
}

/// For the log.
impl std::fmt::Display for Stop {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Left => "nobody waits for its answer any more",
            Self::Unread => "the client stopped reading",
            Self::Slow => "the client was slow, and a waiting request got its turn",
            Self::TooLong => "it took too long",
            Self::NoMemory => "all git together needed too much memory",
        })
    }
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
}

impl Turns {
    pub(crate) fn new(limits: Limits) -> Self {
        Self(Arc::new(Shared { limits, state: Mutex::default() }))
    }

    pub(crate) fn limits(&self) -> &Limits {
        &self.0.limits
    }

    /// Waits for a turn for a request by `who` (`None`: anonymous).
    pub(crate) async fn turn(&self, who: Option<i64>) -> Result<Turn, Busy> {
        let limits = &self.0.limits;
        let mut waiting = {
            let mut state = self.0.lock();
            // Turns don't stay free while someone could have one, so a
            // request that may have one takes it.
            if state.running < limits.all && state.held(who) < limits.cap(who) {
                state.start(who);
                return Ok(Turn { shared: self.0.clone(), who, giving_way: false });
            }
            let (ready, rx) = oneshot::channel();
            let id = state.next_id;
            state.next_id += 1;
            state.waiting.push_back(Waiter { id, who, ready });
            Waiting { shared: &self.0, id, who, ready: rx, done: false }
        };
        let _ = tokio::time::timeout(limits.wait, &mut waiting.ready).await;
        waiting.finish()
    }

    /// How many requests have a turn.
    #[cfg(test)]
    pub(crate) fn running(&self) -> usize {
        self.0.lock().running
    }

    /// And how many wait for one.
    #[cfg(test)]
    pub(crate) fn waiting(&self) -> usize {
        self.0.lock().waiting.len()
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
        let mut state = self.shared.lock();
        let Some(i) = state.waiting.iter().position(|w| w.id == self.id) else {
            // Off the list: it got a turn, maybe just as the wait ran out.
            return Ok(Turn { shared: self.shared.clone(), who: self.who, giving_way: false });
        };
        state.waiting.remove(i);
        let limits = &self.shared.limits;
        Err(if self.who.is_some() && state.held(self.who) >= limits.cap(self.who) { Busy::Account } else { Busy::Server })
    }
}

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        if self.done {
            return;
        }
        let mut state = self.shared.lock();
        match state.waiting.iter().position(|w| w.id == self.id) {
            Some(i) => drop(state.waiting.remove(i)),
            None => {
                state.end(self.who);
                state.hand_out(&self.shared.limits);
            }
        }
    }
}

impl Turn {
    /// The progress to keep of a request with such a turn.
    pub(crate) fn progress(&self) -> Arc<Progress> {
        Arc::new(Progress::new(self.shared.limits.slow_rate))
    }

    /// Whose git it is that runs with this turn.
    pub(crate) fn whose(&self) -> Whose {
        self.who.map_or(Whose::Anonymous, Whose::Account)
    }

    /// Whether to give this turn up for a waiting request, its own request
    /// being slow (see [`Limits::idle`]): for one from an account (or
    /// anonymous requests) with [`Limits::lead`] fewer turns, or, an
    /// anonymous request's, for another anonymous one. An account's own
    /// requests don't take each other's turns: the new one can wait. No more
    /// turns give way than there are such requests waiting, and one that has
    /// said it will keeps saying so.
    fn give_way(&mut self) -> bool {
        if !self.giving_way {
            let limits = &self.shared.limits;
            let mut state = self.shared.lock();
            let held = state.held(self.who);
            let wanting = (state.waiting.iter())
                .filter(|w| match (w.who, self.who) {
                    (None, None) => true,
                    (them, us) if them == us => false,
                    (them, _) => state.held(them) + limits.lead <= held && state.held(them) < limits.cap(them),
                })
                .count();
            if wanting > state.giving_way {
                state.giving_way += 1;
                self.giving_way = true;
            }
        }
        self.giving_way
    }

    /// Waits until the request has to end early, going by how its client
    /// keeps up, and says why.
    pub(crate) async fn over(&mut self, progress: &Progress) -> Stop {
        let limits = self.shared.limits.clone();
        let started = Instant::now();
        loop {
            tokio::select! {
                () = tokio::time::sleep(limits.idle / 30) => {}
                () = progress.left.notified() => return Stop::Left,
            }
            if progress.unread_for() > limits.unread {
                return Stop::Unread;
            }
            if progress.slow(limits.idle) && self.give_way() {
                return Stop::Slow;
            }
            if started.elapsed() > limits.longest {
                return Stop::TooLong;
            }
        }
    }
}

impl Drop for Turn {
    fn drop(&mut self) {
        let mut state = self.shared.lock();
        state.end(self.who);
        if self.giving_way {
            state.giving_way -= 1;
        }
        state.hand_out(&self.shared.limits);
    }
}

/// How long `bytes` take at `rate` bytes a second.
pub(crate) fn time_for(bytes: usize, rate: u32) -> Duration {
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

/// How a request's client keeps up: how far behind [`Limits::slow_rate`] it
/// is sending the request and taking the answer (counting only time spent
/// waiting for it, not for git), and how long a chunk of the answer has
/// waited for it.
pub(crate) struct Progress {
    rate: u32,
    request: Mutex<Pace>,
    answer: Mutex<Pace>,
    /// Told when nobody waits for the answer any more.
    left: Notify,
}

impl Progress {
    pub(crate) fn new(rate: u32) -> Self {
        Self { rate, request: Mutex::default(), answer: Mutex::default(), left: Notify::new() }
    }

    fn lock(pace: &Mutex<Pace>) -> MutexGuard<'_, Pace> {
        pace.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The request's next chunk is awaited.
    pub(crate) fn awaiting(&self, since: Instant) {
        Self::lock(&self.request).since = Some(since);
    }

    /// `n` bytes of the request came, or it `ended`.
    pub(crate) fn arrived(&self, n: usize, ended: bool) {
        let mut request = Self::lock(&self.request);
        request.went(n, self.rate);
        if ended {
            request.behind = Duration::ZERO;
        }
    }

    /// A chunk of the answer waits for the client.
    fn handed_on(&self) {
        Self::lock(&self.answer).since = Some(Instant::now());
    }

    /// The client has taken the `n` bytes of the answer that waited.
    fn taken(&self, n: usize) {
        Self::lock(&self.answer).went(n, self.rate);
    }

    /// Nobody waits for the rest of the answer: what it waited for the
    /// client with no longer counts, and if there's no `use` for the rest,
    /// the request is over.
    pub(crate) fn left(&self, still_of_use: bool) {
        *Self::lock(&self.answer) = Pace::default();
        if !still_of_use {
            self.left.notify_one();
        }
    }

    /// How long a chunk of the answer has waited.
    fn unread_for(&self) -> Duration {
        Self::lock(&self.answer).waited()
    }

    /// Whether the client has fallen `limit` behind: see [`Limits::idle`].
    fn slow(&self, limit: Duration) -> bool {
        Self::lock(&self.request).behind() >= limit || Self::lock(&self.answer).behind() >= limit
    }
}

/// `chunks` as the client takes them, keeping `progress` up to date. Hyper
/// asks for the next chunk once it has room for it, so each one handed on
/// waits for the client until then, and over a while they go as fast as
/// the client takes them. The first waits as soon as the answer does.
pub(crate) fn delivered<S>(mut chunks: S, progress: Arc<Progress>) -> impl Stream<Item = std::io::Result<Bytes>>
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

#[cfg(test)]
mod tests {
    use super::*;

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    const LIMITS: Limits = Limits {
        all: 4,
        anonymous: 2,
        per_account: 2,
        wait: Duration::from_secs(2),
        slow_rate: 16 * 1024,
        idle: Duration::from_secs(60),
        lead: 2,
        unread: Duration::from_secs(600),
        longest: Duration::from_secs(3600),
    };

    #[tokio::test]
    async fn turns_are_shared() {
        let turns = Turns::new(Limits { wait: ms(200), ..LIMITS });
        // Anonymous requests have half the turns, and so does an account here.
        let anonymous = [turns.turn(None).await.unwrap(), turns.turn(None).await.unwrap()];
        assert_eq!(turns.turn(None).await.err(), Some(Busy::Server));
        let ada = [turns.turn(Some(1)).await.unwrap(), turns.turn(Some(1)).await.unwrap()];
        assert_eq!(turns.turn(Some(1)).await.err(), Some(Busy::Account));
        // With every turn taken, others wait for the next, but not for long.
        assert_eq!(turns.turn(Some(2)).await.err(), Some(Busy::Server));
        let done = async {
            tokio::time::sleep(ms(50)).await;
            drop(ada);
        };
        let (bob, ()) = tokio::join!(turns.turn(Some(2)), done);
        assert!(bob.is_ok());
        // Accounts without requests are forgotten.
        drop((anonymous, bob));
        let carol = turns.turn(Some(3)).await.unwrap();
        assert_eq!(turns.0.lock().held.len(), 1);
        drop(carol);

        // A request that goes away while it waits leaves nothing behind,
        // even if it went just as it got its turn.
        let turns = Turns::new(Limits { all: 1, ..LIMITS });
        let only = turns.turn(None).await.unwrap();
        assert!(tokio::time::timeout(ms(20), turns.turn(Some(1))).await.is_err());
        assert!(turns.0.lock().waiting.is_empty());
        let mut waiting = Box::pin(turns.turn(Some(1)));
        assert!(tokio::time::timeout(ms(20), &mut waiting).await.is_err());
        drop(only);
        assert_eq!(turns.running(), 1, "the turn went to the one waiting");
        drop(waiting);
        let state = turns.0.lock();
        assert_eq!((state.running, state.held.len(), state.waiting.len()), (0, 0, 0));
    }

    #[tokio::test]
    async fn freed_turns_go_to_those_with_fewest() {
        let turns = Turns::new(Limits { all: 3, ..LIMITS });
        let mut ada = vec![turns.turn(Some(1)).await.unwrap(), turns.turn(Some(1)).await.unwrap()];
        let _anonymous = turns.turn(None).await.unwrap();
        // An anonymous request waits for a turn, then bob's does.
        let (a, b) = (turns.clone(), turns.clone());
        let other = tokio::spawn(async move { a.turn(None).await });
        tokio::time::sleep(ms(20)).await;
        let bob = tokio::spawn(async move { b.turn(Some(2)).await });
        tokio::time::sleep(ms(20)).await;
        // Bob has none, anonymous requests have one: the next turn is bob's,
        // whose request came later.
        ada.pop();
        let bob = bob.await.unwrap().unwrap();
        tokio::time::sleep(ms(20)).await;
        assert!(!other.is_finished());
        ada.pop();
        let other = other.await.unwrap().unwrap();
        drop((bob, other));
    }

    #[tokio::test]
    async fn requests_wait_for_turns_and_say_why_they_got_none() {
        let turns = Turns::new(Limits { all: 2, anonymous: 1, per_account: 1, wait: ms(600), ..LIMITS });
        let (ada, anonymous) = (turns.turn(Some(1)).await.unwrap(), turns.turn(None).await.unwrap());
        // Ada's next request waits for the first, an anonymous one for the
        // other, and bob's for a free turn.
        let waiter = |who: Option<i64>| {
            let turns = turns.clone();
            tokio::spawn(async move { turns.turn(who).await })
        };
        let (next, other, bob) = (waiter(Some(1)), waiter(None), waiter(Some(2)));
        tokio::time::sleep(ms(300)).await;
        assert!(!next.is_finished() && !other.is_finished() && !bob.is_finished());
        drop((ada, anonymous));
        let (next, other) = (next.await.unwrap().unwrap(), other.await.unwrap().unwrap());
        // Bob waited for longer than that, and got none.
        assert_eq!(bob.await.unwrap().err(), Some(Busy::Server));
        assert_eq!(turns.turn(Some(1)).await.err(), Some(Busy::Account));
        drop((next, other));
    }

    #[tokio::test]
    async fn slow_requests_give_way() {
        let turns = Turns::new(Limits { per_account: 3, ..LIMITS });
        let waiter = |turns: &Turns, who: Option<i64>| {
            let turns = turns.clone();
            tokio::spawn(async move { turns.turn(who).await })
        };
        let [mut ada, mut ada2] = [turns.turn(Some(1)).await.unwrap(), turns.turn(Some(1)).await.unwrap()];
        let mut bob = turns.turn(Some(2)).await.unwrap();
        let mut anonymous = turns.turn(None).await.unwrap();
        // While nobody waits, slow requests keep their turns.
        assert!(!ada.give_way());
        // Carol, with none, waits: only ada has two more...
        let carol = waiter(&turns, Some(3));
        tokio::time::sleep(ms(20)).await;
        assert!(!bob.give_way());
        assert!(!anonymous.give_way());
        assert!(ada.give_way());
        // ...and one turn is enough for carol.
        assert!(!ada2.give_way());
        drop(ada);
        let carol = carol.await.unwrap().unwrap();
        // Anonymous requests give way to each other.
        let other = waiter(&turns, None);
        tokio::time::sleep(ms(20)).await;
        assert!(!ada2.give_way());
        assert!(anonymous.give_way());
        drop(anonymous);
        let other = other.await.unwrap().unwrap();
        // An account's own requests don't take each other's turns.
        let again = waiter(&turns, Some(1));
        tokio::time::sleep(ms(20)).await;
        assert!(!ada2.give_way());
        drop((ada2, bob, carol, other));
        assert!(again.await.unwrap().is_ok());

        // Where there are few turns, one more is enough.
        let turns = Turns::new(Limits { all: 2, lead: 1, ..LIMITS });
        let [mut ada, mut bob] = [turns.turn(Some(1)).await.unwrap(), turns.turn(Some(2)).await.unwrap()];
        let carol = waiter(&turns, Some(3));
        tokio::time::sleep(ms(20)).await;
        assert!(ada.give_way());
        assert!(!bob.give_way());
        drop(ada);
        // Now everyone has as many: they wait for each other.
        let ada = waiter(&turns, Some(2));
        let carol = carol.await.unwrap().unwrap();
        assert!(!bob.give_way());
        drop((bob, carol));
        assert!(ada.await.unwrap().is_ok());
    }

    #[tokio::test]
    async fn when_a_turn_is_over() {
        let turns = Turns::new(Limits { all: 1, wait: ms(5000), idle: ms(300), unread: ms(1500), longest: ms(3000), ..LIMITS });
        let after = async |mut turn: Turn, progress: &Progress| {
            let started = Instant::now();
            (turn.over(progress).await, started.elapsed())
        };
        // Nobody waits for the answer any more: at once, but not if it's a
        // push, which goes on.
        let progress = Progress::new(1024);
        progress.left(false);
        let (why, took) = after(turns.turn(None).await.unwrap(), &progress).await;
        assert!(why == Stop::Left && took < ms(200), "{why:?} {took:?}");
        let progress = Progress::new(1024);
        progress.handed_on();
        progress.left(true);
        let (why, took) = after(turns.turn(None).await.unwrap(), &progress).await;
        assert!(why == Stop::TooLong && took >= ms(3000), "{why:?} {took:?}");
        // The client takes nothing.
        let progress = Progress::new(1024);
        progress.handed_on();
        let (why, took) = after(turns.turn(None).await.unwrap(), &progress).await;
        assert!(why == Stop::Unread && took >= ms(1500), "{why:?} {took:?}");
        // Or sends nothing, while others wait.
        let progress = Progress::new(1024);
        progress.awaiting(Instant::now());
        let turn = turns.turn(None).await.unwrap();
        let ((why, took), next) = tokio::join!(after(turn, &progress), turns.turn(None));
        assert!(why == Stop::Slow && (ms(300)..ms(1500)).contains(&took), "{why:?} {took:?}");
        assert!(next.is_ok());
    }

    #[tokio::test]
    async fn progress() {
        const RATE: u32 = 16 * 1024;
        let idle = ms(100);
        let progress = Arc::new(Progress::new(RATE));
        // A request is slow once it's been awaited for `idle`, less the time
        // what came meanwhile takes at the rate...
        progress.awaiting(Instant::now());
        tokio::time::sleep(idle).await;
        assert!(progress.slow(idle));
        progress.arrived(RATE as usize / 2, false);
        assert!(!progress.slow(idle));
        progress.awaiting(Instant::now());
        tokio::time::sleep(idle).await;
        progress.arrived(0, false);
        assert!(progress.slow(idle));
        // ...until it has caught up, or it's all there.
        progress.arrived(RATE as usize, false);
        assert_eq!(Progress::lock(&progress.request).behind(), Duration::ZERO);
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
        let progress = Arc::new(Progress::new(RATE));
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
            let progress = Arc::new(Progress::new(16 * 1024));
            let chunks = std::iter::repeat_with(move || Ok(Bytes::from(vec![b'0'; size])));
            (Box::pin(delivered(futures_util::stream::iter(chunks), progress.clone())), progress)
        };
        // Taken slower than the rate, it falls behind, though no chunk waits
        // for long...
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
}
