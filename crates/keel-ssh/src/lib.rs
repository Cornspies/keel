//! Built-in SSH server for `git clone/fetch/push` over SSH.
//!
//! No system sshd or `authorized_keys` setup is needed: users upload public
//! keys in the web UI, and this server maps a key to its owner and runs
//! `git-upload-pack` / `git-receive-pack` for permitted repositories.

use std::collections::{HashMap, HashSet};
use std::hash::Hash;
use std::io;
use std::net::{IpAddr, Ipv6Addr, SocketAddr};
use std::path::Path;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::task::{Context, Poll};
use std::time::Duration;

use anyhow::Context as _;
use bytes::Bytes;
use keel_core::{Access, Core, GitPipes, GitProcess, Pusher, User};
use keel_git::{Service, Whose, git_command};
use russh::keys::ssh_key::LineEnding;
use russh::keys::ssh_key::private::Ed25519Keypair;
use russh::keys::{HashAlg, PrivateKey};
use russh::server::{Auth, ChannelOpenHandle, Handle, Msg, PublicKeyOffer, Session, VerifiedPublicKey};
use russh::{Channel, ChannelId, ChannelOpenFailure, Disconnect, MethodKind, MethodSet, SshId};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc, oneshot, watch};
use tokio::time::Instant;

/// Most simultaneous SSH connections accepted by the server.
const MAX_SSH_CONNECTIONS: usize = 512;
/// Most connections one address (see [`counted_as`]) may have open at once,
/// signing in or signed in, and most one account (see [`Account`]) may
/// have signed in: plenty for a CI host starting a few dozen jobs together,
/// while taking every connection takes several addresses. An address may
/// have more than an account, so that one account can't keep out everyone
/// else behind the same address (an office's, a NAT's, a shared CI host's).
const MAX_CONNECTIONS_PER_ADDRESS: usize = 128;
const MAX_CONNECTIONS_PER_ACCOUNT: usize = 64;
/// How long a connection has to sign in, from when it's accepted.
const PRE_AUTH_TIMEOUT: Duration = Duration::from_secs(30);
/// A connection that started no command for this long, and has no git
/// running or waiting, is closed, however it answers keepalives.
const CONNECTION_IDLE_TIMEOUT: Duration = Duration::from_secs(10 * 60);
/// How often a connection checks that its key still signs in, so that
/// removing the key or disabling its account also ends connections that
/// only run git (which is checked before every command).
const SIGNED_IN_CHECK: Duration = Duration::from_secs(60);
/// Most git processes spawned at once across all SSH connections, if
/// there's enough memory (see [`Limits::by_memory`]).
const MAX_SSH_GIT: usize = 32;
/// Most of those one account (see [`Account`]) may have, and most one
/// address may have (with however many accounts): taking them all takes
/// several accounts from several addresses. As with connections, an
/// address may have more than one account.
const MAX_GIT_PER_ACCOUNT: usize = 8;
const MAX_GIT_PER_ADDRESS: usize = 16;
const _: () = assert!(MAX_CONNECTIONS_PER_ADDRESS > MAX_CONNECTIONS_PER_ACCOUNT && MAX_GIT_PER_ADDRESS > MAX_GIT_PER_ACCOUNT);
/// How long a git command waits for its turn before it's refused. Waiting
/// takes no slot, and a burst of one account's commands (CI starting many
/// jobs) takes turns within the account's share, so this is generous.
const GIT_SLOT_TIMEOUT: Duration = Duration::from_secs(5 * 60);
/// A git command that sends and receives nothing for this long is stopped,
/// freeing its slot.
const GIT_IDLE_TIMEOUT: Duration = Duration::from_secs(10 * 60);
/// How long receive-pack may go without data until the client's pack
/// starts, instead: once receive-pack advertised its refs, the client runs
/// its pre-push hook (Git LFS's uploads the push's large files), says what
/// to update, and then compresses what it sends, each of which can take a
/// while.
const PRE_PUSH_TIMEOUT: Duration = Duration::from_secs(60 * 60);
/// When keel stops, how long a connection stays open after its last command:
/// the client still gets how that ended, and usually closes it itself then.
const LAST_WORDS: Duration = Duration::from_secs(1);
/// Most sessions (channels) one connection may have open at once.
const MAX_CHANNELS: usize = 10;
/// Longest `GIT_PROTOCOL` value accepted (`git_command` drops invalid ones
/// anyway).
const MAX_PROTOCOL: usize = 256;

/// The limits above, which tests shorten.
#[derive(Clone, Copy)]
struct Limits {
    connections: usize,
    connections_per_address: usize,
    connections_per_account: usize,
    pre_auth: Duration,
    connection_idle: Duration,
    signed_in_check: Duration,
    git: usize,
    git_per_account: usize,
    git_per_address: usize,
    git_wait: Duration,
    git_idle: Duration,
    pre_push: Duration,
}

const LIMITS: Limits = Limits {
    connections: MAX_SSH_CONNECTIONS,
    connections_per_address: MAX_CONNECTIONS_PER_ADDRESS,
    connections_per_account: MAX_CONNECTIONS_PER_ACCOUNT,
    pre_auth: PRE_AUTH_TIMEOUT,
    connection_idle: CONNECTION_IDLE_TIMEOUT,
    signed_in_check: SIGNED_IN_CHECK,
    git: MAX_SSH_GIT,
    git_per_account: MAX_GIT_PER_ACCOUNT,
    git_per_address: MAX_GIT_PER_ADDRESS,
    git_wait: GIT_SLOT_TIMEOUT,
    git_idle: GIT_IDLE_TIMEOUT,
    pre_push: PRE_PUSH_TIMEOUT,
};

impl Limits {
    /// With fewer git processes at once if there's little memory: for each
    /// address and account too, so that none can have all of them.
    fn by_memory(self) -> Self {
        let git = keel_git::at_once(self.git);
        let part = |most: usize| (most * git).div_ceil(self.git);
        Self { git, git_per_account: part(self.git_per_account), git_per_address: part(self.git_per_address), ..self }
    }
}

/// Runs the SSH server until `stopping` says so and the git commands under
/// way are done. From then on it takes no more connections or commands.
pub async fn serve(core: Core, addr: SocketAddr, stopping: watch::Receiver<bool>) -> anyhow::Result<()> {
    let key = load_or_create_host_key(&core.config.ssh_host_key_path())?;
    let listener = TcpListener::bind(addr)
        .await
        .with_context(|| format!("SSH server on {addr}"))?;
    tracing::info!("SSH server listening on {addr}");
    run(core, key, listener, LIMITS.by_memory(), stopping).await;
    Ok(())
}

/// Resolves once keel is to stop.
async fn told(mut stopping: watch::Receiver<bool>) {
    let _ = stopping.wait_for(|stop| *stop).await;
}

/// Serves the connections `listener` accepts, until it's to stop.
async fn run(core: Core, key: PrivateKey, listener: TcpListener, limits: Limits, stopping: watch::Receiver<bool>) {
    let mut config = russh::server::Config::default();
    config.server_id = SshId::Standard("SSH-2.0-keel".into());
    config.methods = MethodSet::from(&[MethodKind::PublicKey][..]);
    config.keys = vec![key];
    config.auth_rejection_time = Duration::from_millis(500);
    // OpenSSH probes with "none" first; don't make every login slow.
    config.auth_rejection_time_initial = Some(Duration::ZERO);
    config.inactivity_timeout = Some(Duration::from_secs(600));
    config.keepalive_interval = Some(Duration::from_secs(30));
    config.nodelay = true;
    let config = Arc::new(config);
    let connections = Arc::new(Semaphore::new(limits.connections));
    let addresses = Shares::new(limits.connections_per_address);
    let accounts = Shares::new(limits.connections_per_account);
    let git = GitLimits::new(&limits, stopping.clone());
    let (mut full, mut crowded) = (Warning::default(), Warning::default());
    let mut stop = std::pin::pin!(told(stopping.clone()));
    loop {
        let accepted = tokio::select! {
            accepted = listener.accept() => accepted,
            () = &mut stop => break,
        };
        let (stream, peer) = match accepted {
            Ok(accepted) => accepted,
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::ConnectionRefused | io::ErrorKind::ConnectionAborted | io::ErrorKind::ConnectionReset
                ) =>
            {
                continue;
            }
            Err(e) => {
                // Out of file descriptors, say: wait for some to close
                // rather than stop serving SSH (like axum does).
                tracing::error!("accepting SSH connections: {e}");
                tokio::time::sleep(Duration::from_secs(1)).await;
                continue;
            }
        };
        // Refused before the SSH greeting: the client only sees the
        // connection close, so the log says why.
        let Ok(permit) = connections.clone().try_acquire_owned() else {
            if full.due() {
                tracing::warn!("all {} SSH connections are in use: new ones are refused until some close", limits.connections);
            }
            drop(stream);
            continue;
        };
        let address = counted_as(peer.ip());
        let Ok(place) = addresses.of(address).try_acquire_owned() else {
            if crowded.due() {
                let from = match address {
                    IpAddr::V6(network) => format!("{network}/64"),
                    v4 => v4.to_string(),
                };
                tracing::warn!(
                    "{} SSH connections are open from {from}, as many as one address may have: new ones from there are refused until some close",
                    limits.connections_per_address
                );
            }
            drop(stream);
            continue;
        };
        // russh only sets this on connections it accepts itself.
        let _ = stream.set_nodelay(true);
        let (close, closed) = oneshot::channel();
        let stream = Guarded { socket: Some(Socket { _permit: permit, _place: place, stream }), close: closed };
        let (signed_in, signs_in) = oneshot::channel();
        let usage = Usage::new();
        tokio::spawn(watch(usage.clone(), signs_in, close, limits, peer, stopping.clone()));
        let handler = Connection {
            core: core.clone(),
            peer: Some(peer),
            address,
            user: None,
            deploy_key: None,
            fingerprint: None,
            protocol: HashMap::new(),
            stdin: HashMap::new(),
            channels: Channels::default(),
            running: HashMap::new(),
            git: git.clone(),
            accounts: accounts.clone(),
            place: None,
            usage,
            signed_in: Some(signed_in),
            revoked: Arc::new(AtomicBool::new(false)),
            offered_rsa: OfferedRsa::default(),
        };
        let config = config.clone();
        tokio::spawn(async move {
            let session = match russh::server::run_stream(config, stream, handler).await {
                Ok(s) => s,
                Err(e) => {
                    tracing::debug!(%peer, "ssh session error: {e:#}");
                    return;
                }
            };
            if let Err(e) = session.await {
                tracing::debug!(%peer, "ssh session error: {e:#}");
            }
        });
    }
    drop(listener);
    // Each connection has one until it's closed.
    let _ = connections.acquire_many(u32::try_from(limits.connections).unwrap_or(u32::MAX)).await;
}

/// When a kind of refusal was last logged: at most once a minute, as they
/// come in floods.
#[derive(Default)]
struct Warning(Option<Instant>);

impl Warning {
    /// Whether to log one now.
    fn due(&mut self) -> bool {
        if self.0.is_some_and(|at| at.elapsed() < Duration::from_secs(60)) {
            return false;
        }
        self.0 = Some(Instant::now());
        true
    }
}

/// A connection's socket, which keel closes itself when [`watch`] says so.
/// Asking russh to disconnect isn't enough: it reads the client's version
/// line before handing out anything to ask with (waiting up to its
/// inactivity timeout), doesn't act on `Handle::disconnect` during a key
/// exchange (which a client can keep from finishing, resetting that timeout
/// with `SSH_MSG_IGNORE`) or while output for any channel waits for the
/// client to make room for it (which it may never do), and after
/// disconnecting still waits for the client to close the connection. A
/// closed socket ends all of that: russh's next read or write fails.
struct Guarded {
    /// `None` once closed.
    socket: Option<Socket>,
    /// Resolves (or fails, once [`watch`] is done with it) when the socket
    /// is to close.
    close: oneshot::Receiver<()>,
}

struct Socket {
    /// The connection's slot, and its place among its address's; dropped
    /// first, so they're free by the time the client sees the connection
    /// close.
    _permit: OwnedSemaphorePermit,
    _place: OwnedSemaphorePermit,
    stream: TcpStream,
}

impl Guarded {
    /// The socket, unless it's to close, which closes it (and frees its
    /// slots).
    fn socket(&mut self, cx: &mut Context<'_>) -> io::Result<Pin<&mut TcpStream>> {
        // (`close` can't be polled again once it resolved.)
        if self.socket.is_some() && Pin::new(&mut self.close).poll(cx).is_ready() {
            self.socket = None;
        }
        match &mut self.socket {
            Some(socket) => Ok(Pin::new(&mut socket.stream)),
            None => Err(io::Error::new(io::ErrorKind::ConnectionAborted, "closed by keel")),
        }
    }

    fn with_socket<T>(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        f: impl FnOnce(Pin<&mut TcpStream>, &mut Context<'_>) -> Poll<io::Result<T>>,
    ) -> Poll<io::Result<T>> {
        match self.get_mut().socket(cx) {
            Ok(socket) => f(socket, cx),
            Err(e) => Poll::Ready(Err(e)),
        }
    }
}

impl AsyncRead for Guarded {
    fn poll_read(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        self.with_socket(cx, |socket, cx| socket.poll_read(cx, buf))
    }
}

impl AsyncWrite for Guarded {
    fn poll_write(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        self.with_socket(cx, |socket, cx| socket.poll_write(cx, buf))
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.with_socket(cx, |socket, cx| socket.poll_flush(cx))
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.with_socket(cx, |socket, cx| socket.poll_shutdown(cx))
    }
}

/// Closes a connection (see [`Guarded`]) by returning, which drops `close`:
/// when it hasn't signed in by its deadline, when it started no command
/// for a while and has no git running or waiting, when its key no longer
/// signs in, or when keel is to stop and its commands are done. Returns by
/// itself once the connection is gone.
async fn watch(
    usage: Arc<Usage>,
    signs_in: oneshot::Receiver<ExecSession>,
    mut close: oneshot::Sender<()>,
    limits: Limits,
    peer: SocketAddr,
    stopping: watch::Receiver<bool>,
) {
    let deadline = usage.accepted + limits.pre_auth;
    let mut auth = tokio::select! {
        () = close.closed() => return,
        () = told(stopping.clone()) => return,
        () = tokio::time::sleep_until(deadline) => {
            tracing::debug!(%peer, "SSH connection didn't sign in in time");
            return;
        }
        auth = signs_in => match auth {
            Ok(auth) => auth,
            Err(_) => return,
        },
    };
    let mut check = Instant::now() + limits.signed_in_check;
    let mut done = std::pin::pin!(async {
        told(stopping).await;
        while usage.idle_since().is_none_or(|since| since.elapsed() < LAST_WORDS) {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    });
    loop {
        let wake = match usage.idle_since() {
            Some(since) => check.min(since + limits.connection_idle),
            None => check,
        };
        tokio::select! {
            () = close.closed() => return,
            () = &mut done => return,
            () = tokio::time::sleep_until(wake) => {}
        }
        if usage.idle_since().is_some_and(|since| since.elapsed() >= limits.connection_idle) {
            tracing::debug!(%peer, "closing an idle SSH connection");
            return;
        }
        if Instant::now() >= check {
            match auth.still_signed_in().await {
                Ok(true) => {}
                Ok(false) => {
                    tracing::info!(%peer, "closing an SSH connection whose key no longer signs in");
                    return;
                }
                Err(e) => tracing::warn!("ssh auth check: {e:#}"),
            }
            check = Instant::now() + limits.signed_in_check;
        }
    }
}

/// How busy a connection is: how many of its git commands are running or
/// waiting for their turn, and when it last started or finished a command.
struct Usage {
    accepted: Instant,
    busy: AtomicUsize,
    /// Milliseconds after `accepted`.
    last: AtomicU64,
}

/// One of a connection's git commands, running or waiting, which keeps the
/// connection open until dropped.
struct Busy(Arc<Usage>);

impl Usage {
    fn new() -> Arc<Self> {
        Arc::new(Self { accepted: Instant::now(), busy: AtomicUsize::new(0), last: AtomicU64::new(0) })
    }

    fn touch(&self) {
        let ms = u64::try_from(self.accepted.elapsed().as_millis()).unwrap_or(u64::MAX);
        self.last.store(ms, Ordering::Relaxed);
    }

    fn busy(self: &Arc<Self>) -> Busy {
        self.touch();
        self.busy.fetch_add(1, Ordering::AcqRel);
        Busy(self.clone())
    }

    /// Since when the connection has had nothing to do, if it has nothing.
    fn idle_since(&self) -> Option<Instant> {
        let idle = self.busy.load(Ordering::Acquire) == 0;
        idle.then(|| self.accepted + Duration::from_millis(self.last.load(Ordering::Relaxed)))
    }
}

impl Drop for Busy {
    fn drop(&mut self) {
        self.0.touch();
        self.0.busy.fetch_sub(1, Ordering::Release);
    }
}

/// The address connections from `ip` count against: `ip` itself, or for
/// IPv6, its /64 network, any address of which one host can usually use.
fn counted_as(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => IpAddr::V4(v4),
            None => IpAddr::V6(Ipv6Addr::from(u128::from(v6) & !u128::from(u64::MAX))),
        },
        v4 => v4,
    }
}

/// Whose share of connections and git slots a connection uses: a person's,
/// which covers the deploy keys they added too (so adding keys doesn't add
/// shares), or, for a deploy key whose creator's account is gone, its
/// repository's.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Account {
    User(i64),
    Repo(i64),
}

/// What a git command is told when its account's slots stayed taken while
/// it waited.
const TOO_MANY_GIT: &str = "keel: you have too many git commands running at once; try again when some have finished";
/// When its address's did.
const TOO_MANY_GIT_HERE: &str =
    "keel: too many git commands are running from your address at once; try again when some have finished";
/// When everyone's did.
const GIT_BUSY: &str = "keel: the server is busy; try again in a moment";
/// When it was stopped for being idle.
const GIT_IDLE: &str = "keel: nothing was sent or received for too long, so git was stopped";
/// When keel is to stop.
const STOPPING: &str = "keel: the server is being restarted; try again in a moment";
const NO_MEMORY: &str = "keel: the server is short of memory, so git was stopped; try again in a few minutes";

/// How many of something each key (an account, an address) may have at
/// once.
#[derive(Clone)]
struct Shares<K> {
    each: usize,
    /// Each key's share, while anything holds or waits for some of it.
    shares: Arc<Mutex<HashMap<K, Weak<Semaphore>>>>,
}

impl<K: Copy + Eq + Hash> Shares<K> {
    fn new(each: usize) -> Self {
        Self { each, shares: Arc::default() }
    }

    /// `key`'s share.
    fn of(&self, key: K) -> Arc<Semaphore> {
        let mut shares = self.shares.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(share) = shares.get(&key).and_then(Weak::upgrade) {
            return share;
        }
        // Forget keys with nothing held or waited for any more.
        shares.retain(|_, share| share.strong_count() > 0);
        let share = Arc::new(Semaphore::new(self.each));
        shares.insert(key, Arc::downgrade(&share));
        share
    }
}

/// The limits on git commands, shared by all connections.
#[derive(Clone)]
struct GitLimits {
    all: Arc<Semaphore>,
    accounts: Shares<Account>,
    addresses: Shares<IpAddr>,
    wait: Duration,
    idle: Duration,
    pre_push: Duration,
    /// Whether keel is to stop.
    stopping: watch::Receiver<bool>,
}

/// A git command's slot, freed when dropped.
struct GitSlot {
    _account: OwnedSemaphorePermit,
    _address: OwnedSemaphorePermit,
    _any: OwnedSemaphorePermit,
    _busy: Busy,
    /// How long the command may go without data before it's stopped.
    idle: Duration,
    /// How long receive-pack may go without data until the client's pack
    /// starts.
    pre_push: Duration,
    /// Whether keel is to stop, which stops the command after a while.
    stopping: watch::Receiver<bool>,
}

impl GitLimits {
    fn new(limits: &Limits, stopping: watch::Receiver<bool>) -> Self {
        Self {
            all: Arc::new(Semaphore::new(limits.git)),
            accounts: Shares::new(limits.git_per_account),
            addresses: Shares::new(limits.git_per_address),
            wait: limits.git_wait,
            idle: limits.git_idle,
            pre_push: limits.pre_push,
            stopping,
        }
    }

    /// Waits for a slot for a command of `account`'s from `address` (see
    /// [`counted_as`]), which keeps its connection `busy` meanwhile too:
    /// one of the account's share, one of the address's, then one of all,
    /// so that commands queueing behind their own share don't hold slots
    /// others could use. After [`GitLimits::wait`], or when keel is to stop,
    /// what to tell the client instead.
    async fn slot(&self, account: Account, address: IpAddr, busy: Busy) -> Result<GitSlot, &'static str> {
        tokio::select! {
            biased;
            () = told(self.stopping.clone()) => Err(STOPPING),
            slot = self.take_slot(account, address, busy) => slot,
        }
    }

    async fn take_slot(&self, account: Account, address: IpAddr, busy: Busy) -> Result<GitSlot, &'static str> {
        let deadline = Instant::now() + self.wait;
        let take = |slots: Arc<Semaphore>| tokio::time::timeout_at(deadline, slots.acquire_owned());
        let Ok(Ok(account)) = take(self.accounts.of(account)).await else { return Err(TOO_MANY_GIT) };
        let Ok(Ok(address)) = take(self.addresses.of(address)).await else { return Err(TOO_MANY_GIT_HERE) };
        let Ok(Ok(any)) = take(self.all.clone()).await else { return Err(GIT_BUSY) };
        Ok(GitSlot {
            _account: account,
            _address: address,
            _any: any,
            _busy: busy,
            idle: self.idle,
            pre_push: self.pre_push,
            stopping: self.stopping.clone(),
        })
    }
}

/// When data last went through a git command's channel, either way, and
/// whether the client started sending (for a push, its pack: see
/// [`PackStart`]).
#[derive(Clone)]
struct Activity {
    start: Instant,
    /// Milliseconds after `start`.
    last: Arc<AtomicU64>,
    heard: Arc<AtomicBool>,
}

impl Activity {
    fn new() -> Self {
        Self { start: Instant::now(), last: Arc::default(), heard: Arc::default() }
    }

    fn touch(&self) {
        let ms = u64::try_from(self.start.elapsed().as_millis()).unwrap_or(u64::MAX);
        self.last.store(ms, Ordering::Relaxed);
    }

    /// Notes data from the client, which started sending.
    fn heard(&self) {
        self.heard.store(true, Ordering::Relaxed);
        self.touch();
    }

    /// Resolves once nothing went through for `limit`, or before the client
    /// started sending, for `first`.
    async fn idle_for(&self, limit: Duration, first: Duration) {
        loop {
            let now = if self.heard.load(Ordering::Relaxed) { limit } else { first };
            let last = self.start + Duration::from_millis(self.last.load(Ordering::Relaxed));
            if last.elapsed() >= now {
                return;
            }
            // Looks again at least every `limit`: once the client sends
            // something, that's the limit.
            tokio::time::sleep_until((last + now).min(Instant::now() + limit)).await;
        }
    }
}

/// Tells where the pack starts in what a client sends `git receive-pack`:
/// after the pkt-lines saying what to update (with any push options,
/// shallow lines or push certificate), which a client sends before it
/// compresses the objects it pushes.
#[derive(Default)]
struct PackStart {
    /// What's left of the current pkt-line.
    rest: usize,
    /// The next pkt-line's length, while it's incomplete.
    length: Vec<u8>,
    started: bool,
}

impl PackStart {
    /// Reads `chunk`, the next of what the client sends: whether the pack
    /// (or anything else that isn't a pkt-line) has started, in it or
    /// before.
    fn started(&mut self, mut chunk: &[u8]) -> bool {
        while !self.started && !chunk.is_empty() {
            if self.rest > 0 {
                let n = self.rest.min(chunk.len());
                self.rest -= n;
                chunk = &chunk[n..];
                continue;
            }
            let n = (4 - self.length.len()).min(chunk.len());
            self.length.extend_from_slice(&chunk[..n]);
            chunk = &chunk[n..];
            // Four hex digits, which count themselves (a flush packet is
            // `0000`); a pack starts with `PACK`.
            if !self.length.iter().all(u8::is_ascii_hexdigit) {
                self.started = true;
            } else if self.length.len() == 4 {
                let length = self.length.iter().fold(0, |n, &digit| n * 16 + (digit as char).to_digit(16).unwrap_or(0));
                self.rest = (length as usize).saturating_sub(4);
                self.length.clear();
            }
        }
        self.started
    }
}

fn load_or_create_host_key(path: &Path) -> anyhow::Result<PrivateKey> {
    if path.exists() {
        return PrivateKey::read_openssh_file(path)
            .with_context(|| format!("reading SSH host key {}", path.display()));
    }
    let mut seed = [0u8; 32];
    getrandom::fill(&mut seed).map_err(|e| anyhow::anyhow!("getrandom: {e}"))?;
    let key = PrivateKey::from(Ed25519Keypair::from_seed(&seed));
    key.write_openssh_file(path, LineEnding::LF)
        .with_context(|| format!("writing SSH host key {}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    }
    tracing::info!(
        "generated SSH host key {} ({})",
        path.display(),
        key.public_key().fingerprint(HashAlg::Sha256)
    );
    Ok(key)
}

/// One SSH connection.
struct Connection {
    core: Core,
    peer: Option<SocketAddr>,
    /// `peer`'s address, as counted for limits (see [`counted_as`]).
    address: IpAddr,
    user: Option<User>,
    /// Signed in with a repository's deploy key instead of a person's key.
    deploy_key: Option<keel_core::DeployKey>,
    /// The key that signed in, to check before every command that it
    /// still does (see [`Connection::still_signed_in`]).
    fingerprint: Option<String>,
    /// `GIT_PROTOCOL` sent via `SetEnv`, per channel.
    protocol: HashMap<ChannelId, String>,
    /// Feeds client data to the running git process, per channel.
    stdin: HashMap<ChannelId, mpsc::Sender<Bytes>>,
    channels: Channels<ChannelId>,
    /// Dropped when the channel closes (or the connection does), which
    /// stops its git process.
    running: HashMap<ChannelId, oneshot::Sender<()>>,
    git: GitLimits,
    /// Each account's places among signed-in connections.
    accounts: Shares<Account>,
    /// This connection's, once it signed in.
    place: Option<OwnedSemaphorePermit>,
    usage: Arc<Usage>,
    /// Tells the connection's [`watch`] that it signed in.
    signed_in: Option<oneshot::Sender<ExecSession>>,
    revoked: Arc<AtomicBool>,
    offered_rsa: OfferedRsa,
}

/// An RSA key that may sign in, which the client offered, while no
/// signature made with it has verified. russh checks signatures itself and
/// says nothing of one that doesn't verify, and RSA keys in gpg-agent (as
/// SSH agent, before GnuPG 2.5.19) make one in 128 to 256 that it can't
/// check: with a leading zero byte left out, which OpenSSH pads back but the
/// rsa crate refuses. That looks random to whoever gets `Permission
/// denied`, so keel logs it (see [`unverified`]).
#[derive(Default)]
struct OfferedRsa(Option<String>);

impl OfferedRsa {
    /// The key with `fingerprint` is offered, an RSA key if `rsa`, which may
    /// sign in if `accepted`. Returns the one offered before it, if no
    /// signature made with that verified.
    fn offered(&mut self, fingerprint: &str, rsa: bool, accepted: bool) -> Option<String> {
        let before = self.0.take().filter(|before| before != fingerprint);
        if rsa && accepted {
            self.0 = Some(fingerprint.to_owned());
        }
        before
    }

    /// A signature verified.
    fn verified(&mut self) {
        self.0 = None;
    }

    /// The connection ends: the key offered last, if no signature made with
    /// it verified.
    fn ended(&mut self) -> Option<String> {
        self.0.take()
    }
}

/// Logs that the client offered the RSA key with `fingerprint`, which may
/// sign in, and no signature made with it verified (see [`OfferedRsa`]).
fn unverified(peer: Option<SocketAddr>, fingerprint: &str) {
    tracing::info!(
        ?peer,
        key = %fingerprint,
        "an RSA key that may sign in was offered, but no signature made with it verified: if gpg-agent holds it \
         (GnuPG before 2.5.19), one sign-in in 128 to 256 fails like this, and trying again works"
    );
}

impl Drop for Connection {
    fn drop(&mut self) {
        if let Some(fingerprint) = self.offered_rsa.ended() {
            unverified(self.peer, &fingerprint);
        }
    }
}

/// Which channels a connection has open, and which of them already ran a
/// command (each may run one).
struct Channels<K> {
    open: HashSet<K>,
    started: HashSet<K>,
}

impl<K> Default for Channels<K> {
    fn default() -> Self {
        Self { open: HashSet::new(), started: HashSet::new() }
    }
}

impl<K: Eq + Hash + Copy> Channels<K> {
    /// Whether `id` may open, staying within [`MAX_CHANNELS`].
    fn open(&mut self, id: K) -> bool {
        self.open.len() < MAX_CHANNELS && self.open.insert(id)
    }

    /// Whether `id` may run a command: once per open channel.
    fn start(&mut self, id: K) -> bool {
        self.open.contains(&id) && self.started.insert(id)
    }

    fn close(&mut self, id: K) {
        self.open.remove(&id);
        self.started.remove(&id);
    }
}

/// A parsed `git-upload-pack 'owner/repo.git'` command.
#[derive(Debug, PartialEq, Eq)]
struct GitRequest {
    service: Service,
    owner: String,
    repo: String,
}

fn parse_command(cmd: &str) -> Option<GitRequest> {
    let cmd = cmd.trim();
    let (program, arg) = cmd
        .split_once(" '")
        .map(|(p, a)| (p, a.strip_suffix('\'')))
        .or_else(|| cmd.rsplit_once(' ').map(|(p, a)| (p, Some(a))))?;
    let service = Service::parse(program.trim())?;
    let path = arg?.trim_start_matches('/');
    let path = path.strip_suffix(".git").unwrap_or(path);
    let (owner, repo) = path.split_once('/')?;
    if owner.is_empty() || repo.is_empty() || repo.contains(['/', '\'']) {
        return None;
    }
    Some(GitRequest {
        service,
        owner: owner.to_owned(),
        repo: repo.to_owned(),
    })
}

/// A parsed `git-lfs-authenticate 'owner/repo.git' download|upload`:
/// (owner, repo, upload).
fn parse_lfs_command(cmd: &str) -> Option<(String, String, bool)> {
    let rest = cmd.trim().strip_prefix("git-lfs-authenticate ")?;
    let parts: Vec<&str> = rest.split_whitespace().map(|p| p.trim_matches('\'')).collect();
    let [path, op] = parts[..] else { return None };
    let upload = match op {
        "download" => false,
        "upload" => true,
        _ => return None,
    };
    let path = path.trim_start_matches('/');
    let path = path.strip_suffix(".git").unwrap_or(path);
    let (owner, repo) = path.split_once('/')?;
    if owner.is_empty() || repo.is_empty() || repo.contains('/') {
        return None;
    }
    Some((owner.to_owned(), repo.to_owned(), upload))
}

/// What a connection whose key was removed (or whose account was disabled)
/// since it signed in is told.
const SIGNED_OUT: &str = "keel: this key is no longer accepted; it was removed, or its account was disabled";

/// What a connection is told when its account already has as many as it
/// may have.
const TOO_MANY_CONNECTIONS: &str = "keel: you have too many SSH connections open; close some and try again";

/// The key a command came with no longer signs in: the connection ends.
struct SignedOut;

/// Why a git command may not run.
enum Refusal {
    SignedOut,
    /// What to tell the client.
    Say(String),
}

#[derive(Clone)]
struct ExecSession {
    core: Core,
    user: Option<User>,
    deploy_key: Option<keel_core::DeployKey>,
    fingerprint: Option<String>,
    /// Where the connection comes from, as counted for limits.
    address: IpAddr,
    usage: Arc<Usage>,
}

impl ExecSession {
    async fn still_signed_in(&mut self) -> anyhow::Result<bool> {
        let Some(fingerprint) = self.fingerprint.clone() else { return Ok(false) };
        if let Some(user) = &self.user {
            let now = self.core.user_by_ssh_fingerprint(&fingerprint).await?;
            self.user = now.filter(|u| u.id == user.id);
            return Ok(self.user.is_some());
        }
        if let Some(key) = &self.deploy_key {
            let now = self.core.deploy_key_by_fingerprint(&fingerprint).await?;
            self.deploy_key = now.filter(|k| k.id == key.id);
            return Ok(self.deploy_key.is_some());
        }
        Ok(false)
    }

    async fn access(&self, repo: &keel_core::Repo, wiki: bool) -> anyhow::Result<Access> {
        if let Some(key) = &self.deploy_key {
            return Ok(match () {
                _ if key.repo_id != repo.id || wiki => Access::None,
                _ if key.can_write && !repo.is_archived() => Access::Write,
                _ => Access::Read,
            });
        }
        Ok(self.core.access(repo, self.user.as_ref()).await?)
    }

    fn refusal(&self, repo: &keel_core::Repo) -> &'static str {
        if self.deploy_key.is_some() && !repo.is_archived() {
            "keel: this deploy key is read-only"
        } else {
            push_refusal(repo)
        }
    }

    /// The key this connection signed in with.
    fn signed_in_with(&self) -> Option<Pusher> {
        match (&self.user, &self.fingerprint, &self.deploy_key) {
            (Some(user), Some(fingerprint), _) => Some(Pusher::SshKey(user.id, fingerprint.clone())),
            (None, _, Some(key)) => Some(Pusher::DeployKey(key.id)),
            _ => None,
        }
    }

    /// Whose share of connections and git slots this connection uses.
    fn account(&self) -> Option<Account> {
        match (&self.user, &self.deploy_key) {
            (Some(user), _) => Some(Account::User(user.id)),
            (None, Some(key)) => Some(key.creator_id.map_or(Account::Repo(key.repo_id), Account::User)),
            (None, None) => None,
        }
    }

    async fn lfs_authenticate(&self, channel: ChannelId, (owner, name, upload): (String, String, bool), handle: &Handle) -> anyhow::Result<()> {
        let Some(with) = self.signed_in_with() else {
            Connection::fail(handle, channel, "keel: authentication required").await;
            return Ok(());
        };
        let repo = self.core.repo_or_redirect(&owner, &name).await?;
        let access = match &repo {
            Some(r) => self.access(r, false).await?,
            None => Access::None,
        };
        let needed = if upload { Access::Write } else { Access::Read };
        let repo = match repo {
            Some(r) if access >= needed => r,
            Some(r) if access == Access::Read => {
                Connection::fail(handle, channel, self.refusal(&r)).await;
                return Ok(());
            }
            _ => {
                Connection::fail(handle, channel, "keel: repository not found").await;
                return Ok(());
            }
        };
        let token = self.core.lfs_token(&with, &repo, upload).await?;
        let answer = serde_json::json!({
            "href": format!("{}/{}/{}.git/info/lfs", self.core.config.base_url, repo.owner, repo.name),
            "header": { "Authorization": format!("Bearer {token}") },
            "expires_in": keel_core::LFS_TOKEN_SECS,
        });
        let _ = handle.data(channel, format!("{answer}\n").into_bytes()).await;
        finish(handle, channel, 0).await;
        Ok(())
    }

    /// Runs `command` on `channel`, unless its key turns out to no longer
    /// sign in. Dropping this stops it, git included.
    async fn run(
        &mut self,
        command: &str,
        protocol: Option<&str>,
        git: &GitLimits,
        handle: &Handle,
        channel: ChannelId,
        stdin: mpsc::Receiver<Bytes>,
    ) -> Result<(), SignedOut> {
        let Some(request) = parse_command(command) else {
            // Nothing to wait for: decide at once.
            match self.still_signed_in().await {
                Ok(true) => {}
                Ok(false) => return Err(SignedOut),
                Err(e) => {
                    tracing::error!("ssh auth check: {e:#}");
                    Connection::fail(handle, channel, "keel: internal error").await;
                    return Ok(());
                }
            }
            match parse_lfs_command(command) {
                Some(lfs) => {
                    if let Err(e) = self.lfs_authenticate(channel, lfs, handle).await {
                        tracing::error!("ssh lfs auth: {e:#}");
                        Connection::fail(handle, channel, "keel: internal error").await;
                    }
                }
                None => {
                    Connection::fail(handle, channel, "keel: only git-upload-pack and git-receive-pack are supported").await;
                }
            }
            return Ok(());
        };
        // What wouldn't be allowed anyway is refused at once, without waiting:
        // refusals never hold a slot, as telling them takes as long as the
        // client likes.
        if let Err(refusal) = self.authorize(&request).await {
            return refuse(handle, channel, refusal).await;
        }
        let Some(account) = self.account() else { return Err(SignedOut) };
        let slot = match git.slot(account, self.address, self.usage.busy()).await {
            Ok(slot) => slot,
            Err(refusal) => {
                tracing::info!(?account, address = %self.address, "refused an SSH git command: {refusal}");
                Connection::fail(handle, channel, refusal).await;
                return Ok(());
            }
        };
        // Its turn came, maybe after a while: whether the key still signs in
        // and what it may do are decided again, just before git starts.
        let target = match self.authorize(&request).await {
            Ok(target) => target,
            Err(refusal) => {
                drop(slot);
                return refuse(handle, channel, refusal).await;
            }
        };
        if let Err(e) = self.start_git(channel, request.service, target, protocol, handle, stdin, slot).await {
            tracing::error!("ssh exec: {e:#}");
            Connection::fail(handle, channel, "keel: internal error").await;
        }
        Ok(())
    }

    /// Whether the key still signs in and may run `request`: the repository
    /// (or wiki) to run git for, or why not.
    async fn authorize(&mut self, request: &GitRequest) -> Result<keel_core::GitTarget, Refusal> {
        let decided = async {
            // russh only opens sessions after signing in; this checks anyway.
            if self.user.is_none() && self.deploy_key.is_none() {
                return Ok(Err(Refusal::Say("keel: authentication required".into())));
            }
            if !self.still_signed_in().await? {
                return Ok(Err(Refusal::SignedOut));
            }
            let target = self.core.git_target(&request.owner, &request.repo).await?;
            let needed = if request.service.is_write() { Access::Write } else { Access::Read };
            let access = match &target {
                Some(t) => self.access(&t.repo, t.wiki).await?,
                None => Access::None,
            };
            let target = match target {
                Some(t) if access >= needed => t,
                Some(t) if access == Access::Read => return Ok(Err(Refusal::Say(self.refusal(&t.repo).into()))),
                _ => return Ok(Err(Refusal::Say("keel: repository not found".into()))),
            };
            if request.service == Service::ReceivePack && !target.wiki && self.core.is_mirror(target.repo.id).await? {
                return Ok(Err(Refusal::Say("keel: this repository is a mirror; push to the repository it mirrors".into())));
            }
            anyhow::Ok(Ok(target))
        };
        decided.await.unwrap_or_else(|e| {
            tracing::error!("ssh exec: {e:#}");
            Err(Refusal::Say("keel: internal error".into()))
        })
    }

    /// Runs git for `target`, which the key may do (see
    /// [`ExecSession::authorize`]), with the slot it waited for.
    async fn start_git(
        &self,
        channel: ChannelId,
        service: Service,
        target: keel_core::GitTarget,
        protocol: Option<&str>,
        handle: &Handle,
        mut stdin_rx: mpsc::Receiver<Bytes>,
        slot: GitSlot,
    ) -> anyhow::Result<()> {
        let kind = if service.is_write() { "receive-pack" } else { "upload-pack" };
        self.core.metrics().git_operation(kind, "ssh");

        let pusher = match service.is_write() {
            true => Some(self.signed_in_with().context("a push from nobody")?),
            false => None,
        };
        let session = match self.core.git_session(&target, pusher.as_ref()).await {
            Ok(Some(session)) => session,
            Ok(None) => {
                drop(slot);
                Connection::fail(handle, channel, "keel: this wiki has no pages yet; push to it or create one on the web").await;
                return Ok(());
            }
            Err(keel_core::Error::Invalid(msg)) => {
                drop(slot);
                Connection::fail(handle, channel, &format!("keel: {msg}")).await;
                return Ok(());
            }
            Err(e) => return Err(e.into()),
        };
        let mut cmd = git_command(service, &session.path, false, false, protocol);
        if service == Service::UploadPack {
            // git stops by itself when idle too, but only in protocols v0
            // and v1 (v2 ignores `--timeout`), hence the watchdog below.
            cmd.arg(format!("--timeout={}", slot.idle.as_secs().max(1)));
        }
        // For pushes: their limits, and the hooks that check them.
        cmd.envs(session.env);
        let push = session.push;
        let whose = match self.account().context("git for nobody")? {
            Account::User(id) => Whose::Account(id),
            Account::Repo(id) => Whose::Repo(id),
        };
        let (mut git, GitPipes { mut stdin, stdout, stderr }) = GitProcess::start(cmd, whose).context("starting git")?;

        let activity = Activity::new();
        let input = activity.clone();
        // A push says what to update before it compresses what it sends, so
        // it may be quiet until its pack starts, not just until it sends
        // something.
        let mut pack = (service == Service::ReceivePack).then(PackStart::default);
        let mut room = push.as_ref().map(|push| push.room(&self.core));
        let client = handle.clone();
        tokio::spawn(async move {
            while let Some(chunk) = stdin_rx.recv().await {
                // Usually git has a limit for the owner's storage, and says
                // so. But there can be several pushes.
                if let Some(room) = &mut room
                    && let Err(e) = room.more(chunk.len()).await
                {
                    let why = match e {
                        keel_core::Error::Invalid(why) => why,
                        e => {
                            tracing::error!("counting a push: {e:#}");
                            "internal error".into()
                        }
                    };
                    let _ = client.extended_data(channel, 1, format!("keel: {why}\n").into_bytes()).await;
                    break;
                }
                if stdin.write_all(&chunk).await.is_err() {
                    break;
                }
                if pack.as_mut().is_none_or(|pack| pack.started(&chunk)) {
                    input.heard();
                } else {
                    input.touch();
                }
            }
            // Dropping stdin sends EOF to git.
        });

        // A push is quiet while the client runs its pre-push hook, and while
        // it compresses what it sends.
        let first = if service == Service::ReceivePack { slot.pre_push } else { slot.idle };
        let (core, handle) = (self.core.clone(), handle.clone());
        let is_push = push.is_some();
        let stopping = slot.stopping.clone();
        let run = async move {
            let done = async {
                tokio::join!(
                    pump(stdout, &handle, channel, None, &activity, is_push),
                    pump(stderr, &handle, channel, Some(1), &activity, is_push),
                );
                git.ended().await
            };
            let ended = tokio::select! {
                status = done => Some(status),
                // Nothing went either way for too long (git's `--timeout`
                // doesn't cover pushes, nor fetches in protocol v2): stop
                // git, freeing its slot for someone else.
                () = activity.idle_for(slot.idle, first) => None,
            };
            if ended.is_none() {
                git.stop().await;
            }
            // However git ended: it may have made the updates by then.
            if let Some(push) = push
                && let Err(e) = core.after_receive(&target, push).await
            {
                tracing::warn!(repo = target.repo.id, "after push: {e}");
            }
            drop(slot);
            let code = match ended {
                Some(Ok(status)) if git.ran_out_of_memory() && !status.success() => {
                    return Connection::fail(&handle, channel, NO_MEMORY).await;
                }
                Some(Ok(status)) if status.code().is_none() && *stopping.borrow() => {
                    return Connection::fail(&handle, channel, STOPPING).await;
                }
                Some(Ok(status)) => status.code().unwrap_or(1) as u32,
                Some(Err(e)) => {
                    tracing::error!("waiting for git: {e}");
                    1
                }
                None => return Connection::fail(&handle, channel, GIT_IDLE).await,
            };
            finish(&handle, channel, code).await;
        };
        // Once the channel closes, this is dropped, and a fetch with it,
        // which stops git. A push may have taken effect by then, so git can
        // finish: if the push isn't all there, it gives up at the end of its
        // input.
        if is_push {
            let _ = self.core.follow_up(run).await;
        } else {
            run.await;
        }
        Ok(())
    }
}

/// Tells the client why its git command may not run (unless it's signed
/// out: the caller then ends the connection).
async fn refuse(handle: &Handle, channel: ChannelId, refusal: Refusal) -> Result<(), SignedOut> {
    match refusal {
        Refusal::SignedOut => Err(SignedOut),
        Refusal::Say(message) => {
            Connection::fail(handle, channel, &message).await;
            Ok(())
        }
    }
}

impl Connection {
    fn snapshot(&self) -> ExecSession {
        ExecSession {
            core: self.core.clone(),
            user: self.user.clone(),
            deploy_key: self.deploy_key.clone(),
            fingerprint: self.fingerprint.clone(),
            address: self.address,
            usage: self.usage.clone(),
        }
    }

    async fn still_signed_in(&mut self) -> anyhow::Result<bool> {
        let mut snap = self.snapshot();
        let ok = snap.still_signed_in().await?;
        self.user = snap.user;
        self.deploy_key = snap.deploy_key;
        Ok(ok)
    }

    /// Tells the client its key is no longer accepted, and ends the
    /// connection.
    fn sign_out(&mut self, channel: ChannelId, session: &mut Session) -> anyhow::Result<()> {
        session.channel_success(channel)?;
        let handle = session.handle();
        let revoked = self.revoked.clone();
        let (running_tx, stop_rx) = oneshot::channel();
        self.running.insert(channel, running_tx);
        tokio::spawn(async move {
            Self::fail_and_disconnect(&handle, channel, &revoked, stop_rx).await;
        });
        Ok(())
    }

    async fn fail_and_disconnect(
        handle: &Handle,
        channel: ChannelId,
        revoked: &AtomicBool,
        stop: oneshot::Receiver<()>,
    ) {
        revoked.store(true, Ordering::Release);
        Self::fail(handle, channel, SIGNED_OUT).await;
        // Wait briefly for the client to acknowledge channel close (e.g. OpenSSH
        // ControlMaster flushing stderr to mux clients) before tearing down the
        // transport with SSH_MSG_DISCONNECT.
        let _ = tokio::time::timeout(Duration::from_millis(200), stop).await;
        let _ = handle
            .disconnect(Disconnect::ByApplication, SIGNED_OUT.into(), "en".into())
            .await;
    }

    /// Writes a message to the client's stderr and ends the channel.
    async fn fail(handle: &Handle, channel: ChannelId, message: &str) {
        let _ = handle
            .extended_data(channel, 1, format!("{message}\n").into_bytes())
            .await;
        finish(handle, channel, 1).await;
    }
}

/// Copies a git output stream to the SSH channel (stdout, or stderr when
/// `ext` is `Some(1)`), noting in `activity` what went through. If the
/// client is gone, it reads the rest of a push's all the same: git would die
/// writing it, maybe in the middle of its work.
async fn pump(mut from: impl AsyncRead + Unpin, handle: &Handle, channel: ChannelId, ext: Option<u32>, activity: &Activity, push: bool) {
    let mut buf = vec![0u8; 32 * 1024];
    let mut gone = false;
    loop {
        let n = match from.read(&mut buf).await {
            Ok(0) | Err(_) => return,
            Ok(n) => n,
        };
        if !gone {
            let chunk = buf[..n].to_vec();
            let sent = match ext {
                Some(code) => handle.extended_data(channel, code, chunk).await,
                None => handle.data(channel, chunk).await,
            };
            gone = sent.is_err();
        }
        if gone && !push {
            return;
        }
        activity.touch();
    }
}

async fn finish(handle: &Handle, channel: ChannelId, code: u32) {
    let _ = handle.exit_status_request(channel, code).await;
    let _ = handle.eof(channel).await;
    let _ = handle.close(channel).await;
}

impl russh::server::Handler for Connection {
    type Error = anyhow::Error;

    async fn auth_publickey_offered(&mut self, _user: &str, offer: PublicKeyOffer<'_>) -> Result<Auth, Self::Error> {
        // Skip the signature round-trip for keys we don't know.
        let fingerprint = offer.public_key.fingerprint(HashAlg::Sha256).to_string();
        let accepted = self.core.ssh_key_signs_in(&fingerprint).await? || self.core.deploy_key_exists(&fingerprint).await?;
        let rsa = matches!(offer.public_key.algorithm(), russh::keys::Algorithm::Rsa { .. });
        if let Some(before) = self.offered_rsa.offered(&fingerprint, rsa, accepted) {
            unverified(self.peer, &before);
        }
        Ok(if accepted { Auth::Accept } else { Auth::reject() })
    }

    async fn auth_publickey(&mut self, _user: &str, key: VerifiedPublicKey<'_>) -> Result<Auth, Self::Error> {
        self.offered_rsa.verified();
        let fingerprint = key.public_key.fingerprint(HashAlg::Sha256).to_string();
        if let Some(user) = self.core.user_by_ssh_fingerprint(&fingerprint).await? {
            tracing::info!(user = %user.username, peer = ?self.peer, "ssh login");
            self.user = Some(user);
            self.fingerprint = Some(fingerprint);
            return Ok(Auth::Accept);
        }
        if let Some(key) = self.core.deploy_key_by_fingerprint(&fingerprint).await? {
            tracing::info!(repo = key.repo_id, key = key.id, peer = ?self.peer, "ssh login with a deploy key");
            self.deploy_key = Some(key);
            self.fingerprint = Some(fingerprint);
            return Ok(Auth::Accept);
        }
        Ok(Auth::reject())
    }

    async fn auth_succeeded(&mut self, session: &mut Session) -> Result<(), Self::Error> {
        let auth = self.snapshot();
        let Some(account) = auth.account() else { return Ok(()) };
        let Ok(place) = self.accounts.of(account).try_acquire_owned() else {
            tracing::info!(?account, peer = ?self.peer, "too many SSH connections for this account");
            // Not signed in as far as `watch` knows, so it's closed at its
            // deadline if the client doesn't leave.
            session.disconnect(Disconnect::TooManyConnections, TOO_MANY_CONNECTIONS, "en")?;
            return Ok(());
        };
        self.place = Some(place);
        // It's idle from now on until it runs something, and no longer has a
        // deadline to sign in by.
        self.usage.touch();
        if let Some(signed_in) = self.signed_in.take() {
            let _ = signed_in.send(auth);
        }
        Ok(())
    }

    async fn channel_open_session(
        &mut self,
        channel: Channel<Msg>,
        reply: ChannelOpenHandle,
        _session: &mut Session,
    ) -> Result<(), Self::Error> {
        if self.revoked.load(Ordering::Acquire) {
            reply.reject(ChannelOpenFailure::AdministrativelyProhibited).await;
        } else if self.channels.open(channel.id()) {
            reply.accept().await;
        } else {
            reply.reject(ChannelOpenFailure::ResourceShortage).await;
        }
        Ok(())
    }

    async fn env_request(
        &mut self,
        channel: ChannelId,
        name: &str,
        value: &str,
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        if name == "GIT_PROTOCOL" && value.len() < MAX_PROTOCOL {
            self.protocol.insert(channel, value.to_owned());
            session.channel_success(channel)?;
        } else {
            session.channel_failure(channel)?;
        }
        Ok(())
    }

    async fn shell_request(&mut self, channel: ChannelId, session: &mut Session) -> Result<(), Self::Error> {
        if self.revoked.load(Ordering::Acquire) || !self.channels.start(channel) {
            session.channel_failure(channel)?;
            return Ok(());
        }
        self.usage.touch();
        if !self.still_signed_in().await? {
            return self.sign_out(channel, session);
        }
        session.channel_success(channel)?;
        let name = match (&self.user, &self.deploy_key) {
            (Some(u), _) => u.username.clone(),
            (None, Some(k)) => format!("deploy key “{}”", k.title),
            (None, None) => "there".to_owned(),
        };
        let handle = session.handle();
        let message = format!("Hi {name}! You've successfully authenticated, but keel does not provide shell access.\r\n");
        let (running_tx, mut stop_rx) = oneshot::channel();
        self.running.insert(channel, running_tx);
        tokio::spawn(async move {
            let greet = async {
                let _ = handle.extended_data(channel, 1, message.into_bytes()).await;
                finish(&handle, channel, 1).await;
            };
            // Or until the channel closes, if the client doesn't read it.
            tokio::select! {
                () = greet => {}
                _ = &mut stop_rx => {}
            }
        });
        Ok(())
    }

    async fn exec_request(
        &mut self,
        channel: ChannelId,
        data: &[u8],
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        // A second command on a channel would start another git.
        if self.revoked.load(Ordering::Acquire) || !self.channels.start(channel) {
            session.channel_failure(channel)?;
            return Ok(());
        }
        // The connection is in use (see `watch`).
        self.usage.touch();
        session.channel_success(channel)?;
        let handle = session.handle();
        let command = String::from_utf8_lossy(data).into_owned();
        let protocol = self.protocol.get(&channel).cloned();
        let (stdin_tx, stdin_rx) = mpsc::channel::<Bytes>(16);
        let (running_tx, mut stop_rx) = oneshot::channel();
        self.stdin.insert(channel, stdin_tx);
        self.running.insert(channel, running_tx);
        let mut auth = self.snapshot();
        let git = self.git.clone();
        let revoked = self.revoked.clone();
        tokio::spawn(async move {
            // Once the channel closes there's nobody to answer: dropping the
            // command then also stops what it waits for (its turn, git, or
            // the client reading what it's told), and frees its slot.
            let ran = tokio::select! {
                ran = auth.run(&command, protocol.as_deref(), &git, &handle, channel, stdin_rx) => ran,
                _ = &mut stop_rx => return,
            };
            if let Err(SignedOut) = ran {
                Self::fail_and_disconnect(&handle, channel, &revoked, stop_rx).await;
            }
        });
        Ok(())
    }

    async fn data(&mut self, channel: ChannelId, data: &[u8], _session: &mut Session) -> Result<(), Self::Error> {
        if let Some(tx) = self.stdin.get(&channel)
            && tx.send(Bytes::copy_from_slice(data)).await.is_err()
        {
            self.stdin.remove(&channel);
        }
        Ok(())
    }

    async fn channel_eof(&mut self, channel: ChannelId, _session: &mut Session) -> Result<(), Self::Error> {
        // Closing our sender ends the writer task, which closes git's stdin.
        self.stdin.remove(&channel);
        Ok(())
    }

    async fn channel_close(&mut self, channel: ChannelId, _session: &mut Session) -> Result<(), Self::Error> {
        self.stdin.remove(&channel);
        self.protocol.remove(&channel);
        self.running.remove(&channel);
        self.channels.close(channel);
        Ok(())
    }
}

/// Why someone who can read `repo` can't push to it.
fn push_refusal(repo: &keel_core::Repo) -> &'static str {
    if repo.is_archived() {
        "keel: this repository is archived, so it's read-only"
    } else {
        "keel: you don't have permission to push to this repository"
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::time::timeout;

    #[test]
    fn parses_git_commands() {
        let expect = |service| {
            Some(GitRequest {
                service,
                owner: "ada".into(),
                repo: "engine".into(),
            })
        };
        assert_eq!(parse_command("git-upload-pack 'ada/engine.git'"), expect(Service::UploadPack));
        assert_eq!(parse_command("git-upload-pack '/ada/engine.git'"), expect(Service::UploadPack));
        assert_eq!(parse_command("git-receive-pack 'ada/engine'"), expect(Service::ReceivePack));
        assert_eq!(parse_command("git upload-pack 'ada/engine.git'"), expect(Service::UploadPack));
        assert_eq!(parse_command("git-upload-pack ada/engine.git"), expect(Service::UploadPack));
        assert_eq!(parse_command("git-upload-archive 'ada/engine.git'"), None);
        assert_eq!(parse_command("git-upload-pack 'ada/x/y'"), None);
        assert_eq!(parse_command("git-upload-pack '/engine'"), None);
        assert_eq!(parse_command("rm -rf /"), None);
        assert_eq!(parse_lfs_command("git-lfs-authenticate 'ada/engine.git' upload"), Some(("ada".into(), "engine".into(), true)));
        assert_eq!(parse_lfs_command("git-lfs-authenticate /ada/engine download"), Some(("ada".into(), "engine".into(), false)));
        assert_eq!(parse_lfs_command("git-lfs-authenticate ada/engine.git delete"), None);
    }

    #[test]
    fn channel_limits() {
        let mut channels = Channels::default();
        for id in 0..MAX_CHANNELS as u32 {
            assert!(channels.open(id));
        }
        assert!(!channels.open(99), "too many");
        assert!(channels.start(0));
        assert!(!channels.start(0), "one command per channel");
        assert!(!channels.start(98), "not open");
        channels.close(0);
        assert!(channels.open(99));
    }

    #[test]
    fn addresses_are_counted_per_host() {
        let ip = |s: &str| s.parse::<IpAddr>().unwrap();
        assert_eq!(counted_as(ip("203.0.113.7")), ip("203.0.113.7"));
        assert_eq!(counted_as(ip("::ffff:203.0.113.7")), ip("203.0.113.7"));
        assert_eq!(counted_as(ip("2001:db8:1:2:aaaa::1")), ip("2001:db8:1:2::"));

        let addresses = Shares::new(2);
        let enter = |s: &str| addresses.of(counted_as(ip(s))).try_acquire_owned().ok();
        let first = enter("2001:db8::1").unwrap();
        let _second = enter("2001:db8::ffff:2").unwrap();
        assert!(enter("2001:db8::3").is_none(), "the same /64");
        let other = enter("2001:db8:0:1::1").expect("another /64");
        drop(first);
        let _third = enter("2001:db8::3").unwrap();
        drop(other);
        let _fourth = enter("2001:db8:0:2::1").unwrap();
        assert_eq!(addresses.shares.lock().unwrap().len(), 2, "the /64 nobody uses any more is forgotten");
    }

    #[tokio::test]
    async fn git_slots_are_counted_per_account_and_address() {
        let ip = |s: &str| s.parse::<IpAddr>().unwrap();
        let limits = Limits { git: 3, git_per_account: 1, git_per_address: 2, git_wait: Duration::from_millis(100), ..RELAXED };
        let (_stop, stopping) = watch::channel(false);
        let git = GitLimits::new(&limits, stopping);
        let usage = Usage::new();
        let slot = |account, address| git.slot(account, ip(address), usage.busy());
        let ada = slot(Account::User(1), "192.0.2.1").await.unwrap();
        assert_eq!(slot(Account::User(1), "192.0.2.2").await.err(), Some(TOO_MANY_GIT), "from anywhere");
        let bob = slot(Account::User(2), "192.0.2.1").await.unwrap();
        assert_eq!(slot(Account::Repo(1), "192.0.2.1").await.err(), Some(TOO_MANY_GIT_HERE));
        let carol = slot(Account::Repo(1), "192.0.2.2").await.unwrap();
        assert_eq!(slot(Account::User(3), "192.0.2.3").await.err(), Some(GIT_BUSY));
        assert!(usage.idle_since().is_none(), "busy while git runs");
        drop((ada, bob, carol));
        assert!(usage.idle_since().is_some(), "refusals don't keep it busy");
        let _dan = slot(Account::User(4), "192.0.2.4").await.unwrap();
        assert_eq!(git.accounts.shares.lock().unwrap().len(), 1, "accounts with nothing running are forgotten");
        assert_eq!(git.addresses.shares.lock().unwrap().len(), 1, "so are addresses");
    }

    #[test]
    fn rsa_keys_whose_signatures_dont_verify_are_noticed() {
        let mut offered = OfferedRsa::default();
        // Offered, then signed in with.
        assert_eq!(offered.offered("rsa", true, true), None);
        offered.verified();
        assert_eq!(offered.ended(), None);
        // Offered (again, before its signature came), then another key: no
        // signature made with the first verified.
        assert_eq!(offered.offered("rsa", true, true), None);
        assert_eq!(offered.offered("rsa", true, true), None);
        assert_eq!(offered.offered("ed25519", false, true).as_deref(), Some("rsa"));
        assert_eq!(offered.ended(), None);
        // Offered, then the client gave up.
        offered.offered("rsa", true, true);
        assert_eq!(offered.ended().as_deref(), Some("rsa"));
        // Only RSA keys that may sign in count.
        assert_eq!(offered.offered("unknown", true, false), None);
        assert_eq!(offered.offered("ed25519", false, true), None);
        assert_eq!(offered.ended(), None);
    }

    /// RSA keys sign in too (with SHA-2 signatures).
    #[tokio::test]
    async fn rsa_keys_sign_in() {
        let keel = keel(RELAXED).await;
        let ada = keel.core.register("ada", "ada@example.com", "password-ada").await.unwrap();
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("id_rsa");
        let made = std::process::Command::new("ssh-keygen")
            .args(["-q", "-t", "rsa", "-b", "2048", "-N", "", "-f"])
            .arg(&file)
            .status()
            .unwrap();
        assert!(made.success());
        let key = Arc::new(PrivateKey::read_openssh_file(&file).unwrap());
        keel.core.add_ssh_key(ada.id, "rsa", &key.public_key().to_openssh().unwrap()).await.unwrap();
        keel.core.create_repo(&ada, "engine", "", false).await.unwrap();
        let config = Arc::new(russh::client::Config::default());
        let mut ssh = russh::client::connect(config, keel.addr, Client).await.unwrap();
        let hash = ssh.best_supported_rsa_hash().await.unwrap().flatten();
        let signed = russh::keys::PrivateKeyWithHashAlg::new(key, hash);
        assert!(ssh.authenticate_publickey("git", signed).await.unwrap().success());
        let mut fetch = exec(&ssh, "git-upload-pack 'ada/engine.git'").await;
        timeout(PATIENCE, git_started(&mut fetch)).await.expect("git runs");
    }

    #[test]
    fn refusals_are_logged_once_a_minute() {
        let mut warning = Warning::default();
        assert!(warning.due());
        assert!(!warning.due(), "not again at once");
        warning.0 = Some(Instant::now() - Duration::from_secs(61));
        assert!(warning.due(), "again a minute later");
    }

    /// Limits that stay out of a test's way; each test shortens what it's
    /// about.
    const RELAXED: Limits = Limits {
        connections: 16,
        connections_per_address: 16,
        connections_per_account: 16,
        pre_auth: Duration::from_secs(30),
        connection_idle: Duration::from_secs(30),
        signed_in_check: Duration::from_secs(30),
        git: 8,
        git_per_account: 8,
        git_per_address: 8,
        git_wait: Duration::from_secs(30),
        git_idle: Duration::from_secs(30),
        pre_push: Duration::from_secs(30),
    };
    /// Longer than anything a test waits for.
    const PATIENCE: Duration = Duration::from_secs(10);

    struct Keel {
        core: Core,
        addr: SocketAddr,
        stop: watch::Sender<bool>,
        stopped: tokio::task::JoinHandle<()>,
        _dir: tempfile::TempDir,
    }

    /// A keel with its SSH server on 127.0.0.1.
    async fn keel(limits: Limits) -> Keel {
        keel_with_quota(limits, None).await
    }

    async fn keel_with_quota(limits: Limits, quota_bytes: Option<u64>) -> Keel {
        let dir = tempfile::tempdir().unwrap();
        let config = keel_core::Config { data_dir: dir.path().to_owned(), quota_bytes, ..Default::default() };
        let core = Core::open(config).await.unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let key = PrivateKey::from(Ed25519Keypair::from_seed(&[7; 32]));
        let (stop, stopping) = watch::channel(false);
        let stopped = tokio::spawn(run(core.clone(), key, listener, limits, stopping));
        Keel { core, addr, stop, stopped, _dir: dir }
    }

    /// Signs `name` up, with an SSH key (the first account is the
    /// administrator).
    async fn account(core: &Core, name: &str) -> (User, Arc<PrivateKey>) {
        let user = core.register(name, &format!("{name}@example.com"), &format!("password-{name}")).await.unwrap();
        let mut seed = [0; 32];
        seed[..name.len()].copy_from_slice(name.as_bytes());
        let key = PrivateKey::from(Ed25519Keypair::from_seed(&seed));
        core.add_ssh_key(user.id, name, &key.public_key().to_openssh().unwrap()).await.unwrap();
        (user, Arc::new(key))
    }

    struct Client;

    impl russh::client::Handler for Client {
        type Error = russh::Error;

        async fn check_server_key(&mut self, _: &russh::keys::PublicKeyOrCertificate) -> Result<bool, Self::Error> {
            Ok(true)
        }
    }

    /// A client that notes why the server disconnected it.
    struct Told(Arc<Mutex<Option<String>>>);

    impl russh::client::Handler for Told {
        type Error = russh::Error;

        async fn check_server_key(&mut self, _: &russh::keys::PublicKeyOrCertificate) -> Result<bool, Self::Error> {
            Ok(true)
        }

        async fn disconnected(&mut self, reason: russh::client::DisconnectReason<Self::Error>) -> Result<(), Self::Error> {
            match reason {
                russh::client::DisconnectReason::ReceivedDisconnect(info) => {
                    *self.0.lock().unwrap() = Some(info.message);
                    Ok(())
                }
                russh::client::DisconnectReason::Error(e) => Err(e),
            }
        }
    }

    /// Waits until the server closed `ssh`.
    async fn closed<H: russh::client::Handler>(ssh: &russh::client::Handle<H>) {
        while !ssh.is_closed() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    async fn sign_in(addr: SocketAddr, key: &Arc<PrivateKey>) -> russh::client::Handle<Client> {
        let config = Arc::new(russh::client::Config::default());
        let mut ssh = russh::client::connect(config, addr, Client).await.unwrap();
        let key = russh::keys::PrivateKeyWithHashAlg::new(key.clone(), None);
        assert!(ssh.authenticate_publickey("git", key).await.unwrap().success());
        ssh
    }

    /// Signs in with a client that never makes room for anything the server
    /// sends on its channels (a zero window), so nothing it's told arrives.
    async fn sign_in_not_reading(addr: SocketAddr, key: &Arc<PrivateKey>) -> russh::client::Handle<Client> {
        let mut config = russh::client::Config::default();
        config.window_size = 0;
        let mut ssh = russh::client::connect(Arc::new(config), addr, Client).await.unwrap();
        let key = russh::keys::PrivateKeyWithHashAlg::new(key.clone(), None);
        assert!(ssh.authenticate_publickey("git", key).await.unwrap().success());
        ssh
    }

    async fn exec(ssh: &russh::client::Handle<Client>, command: &str) -> Channel<russh::client::Msg> {
        let channel = ssh.channel_open_session().await.unwrap();
        channel.exec(true, command).await.unwrap();
        channel
    }

    /// Signs in over a connection from `local` (an address on the loopback
    /// network).
    async fn sign_in_from(local: [u8; 4], addr: SocketAddr, key: &Arc<PrivateKey>) -> russh::client::Handle<Client> {
        let config = Arc::new(russh::client::Config::default());
        let stream = connect_from(local, addr).await;
        let mut ssh = russh::client::connect_stream(config, stream, Client).await.unwrap();
        let key = russh::keys::PrivateKeyWithHashAlg::new(key.clone(), None);
        assert!(ssh.authenticate_publickey("git", key).await.unwrap().success());
        ssh
    }

    /// Waits for git's first output on `channel`.
    async fn git_started(channel: &mut Channel<russh::client::Msg>) {
        loop {
            match channel.wait().await {
                Some(russh::ChannelMsg::Data { .. }) => return,
                Some(russh::ChannelMsg::ExtendedData { data, .. }) => panic!("{}", String::from_utf8_lossy(&data)),
                Some(russh::ChannelMsg::ExitStatus { exit_status }) => panic!("exited with {exit_status}"),
                Some(_) => {}
                None => panic!("closed"),
            }
        }
    }

    /// What a command wrote (from now on), and its exit status.
    #[derive(Debug, Default)]
    struct Outcome {
        stdout: Vec<u8>,
        stderr: String,
        status: Option<u32>,
    }

    async fn outcome(channel: &mut Channel<russh::client::Msg>) -> Outcome {
        let mut outcome = Outcome::default();
        while let Some(msg) = channel.wait().await {
            match msg {
                russh::ChannelMsg::Data { data } => outcome.stdout.extend_from_slice(&data),
                russh::ChannelMsg::ExtendedData { data, .. } => outcome.stderr.push_str(&String::from_utf8_lossy(&data)),
                russh::ChannelMsg::ExitStatus { exit_status } => outcome.status = Some(exit_status),
                russh::ChannelMsg::Close => break,
                _ => {}
            }
        }
        outcome
    }

    /// Reads until the server closes the connection: what it sent.
    async fn read_to_close(from: &mut (impl AsyncRead + Unpin)) -> Vec<u8> {
        let mut sent = Vec::new();
        // A reset (closing with what we sent unread) ends it too.
        let _ = from.read_to_end(&mut sent).await;
        sent
    }

    async fn connect_from(local: [u8; 4], addr: SocketAddr) -> tokio::net::TcpStream {
        let socket = tokio::net::TcpSocket::new_v4().unwrap();
        socket.bind(SocketAddr::from((local, 0))).unwrap();
        socket.connect(addr).await.unwrap()
    }

    /// A connection that never signs in is closed at its deadline, which
    /// counts from when it was accepted (russh would wait ten minutes for
    /// the client's version line first), and its slot is free again.
    #[tokio::test]
    async fn silent_connections_are_closed_at_the_deadline() {
        let keel = keel(Limits { connections: 1, pre_auth: Duration::from_millis(500), ..RELAXED }).await;
        let connected = tokio::time::Instant::now();
        let mut silent = tokio::net::TcpStream::connect(keel.addr).await.unwrap();
        let mut hello = [0; 8];
        silent.read_exact(&mut hello).await.unwrap();
        assert_eq!(&hello, b"SSH-2.0-");
        let mut refused = tokio::net::TcpStream::connect(keel.addr).await.unwrap();
        assert_eq!(timeout(PATIENCE, read_to_close(&mut refused)).await.unwrap(), b"", "only one slot");

        timeout(PATIENCE, read_to_close(&mut silent)).await.expect("closed at the deadline");
        assert!(connected.elapsed() >= Duration::from_millis(500));
        let mut next = tokio::net::TcpStream::connect(keel.addr).await.unwrap();
        timeout(PATIENCE, next.read_exact(&mut hello)).await.unwrap().unwrap();
        assert_eq!(&hello, b"SSH-2.0-", "the slot is free again");
    }

    /// A client that says hello and then stalls the key exchange (sending
    /// SSH_MSG_IGNORE, which also resets russh's inactivity timer, and
    /// during which russh doesn't act on `Handle::disconnect`) is cut off
    /// at the deadline too.
    #[tokio::test]
    async fn stalled_handshakes_are_closed_at_the_deadline() {
        let keel = keel(Limits { pre_auth: Duration::from_millis(500), ..RELAXED }).await;
        let connected = tokio::time::Instant::now();
        let (mut from, mut to) = tokio::net::TcpStream::connect(keel.addr).await.unwrap().into_split();
        to.write_all(b"SSH-2.0-stalling\r\n").await.unwrap();
        let stall = tokio::spawn(async move {
            // SSH_MSG_IGNORE with an empty string, unencrypted.
            const IGNORE: [u8; 16] = [0, 0, 0, 12, 6, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
            while to.write_all(&IGNORE).await.is_ok() {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        });
        let sent = timeout(PATIENCE, read_to_close(&mut from)).await.expect("closed at the deadline");
        assert!(connected.elapsed() >= Duration::from_millis(500));
        assert!(sent.starts_with(b"SSH-2.0-keel\r\n"));
        stall.abort();
    }

    /// Waiting for a git slot ends: with a clear refusal if none frees up.
    #[tokio::test]
    async fn waiting_for_git_is_bounded() {
        let keel = keel(Limits { git: 1, git_wait: Duration::from_millis(500), ..RELAXED }).await;
        let (ada, ada_key) = account(&keel.core, "ada").await;
        let (_, bob_key) = account(&keel.core, "bob").await;
        keel.core.create_repo(&ada, "engine", "", false).await.unwrap();
        let ada_ssh = sign_in(keel.addr, &ada_key).await;
        let mut holding = exec(&ada_ssh, "git-upload-pack 'ada/engine.git'").await;
        git_started(&mut holding).await;

        let bob_ssh = sign_in(keel.addr, &bob_key).await;
        let asked = tokio::time::Instant::now();
        let mut waiting = exec(&bob_ssh, "git-upload-pack 'ada/engine.git'").await;
        let refused = timeout(PATIENCE, outcome(&mut waiting)).await.expect("not waiting forever");
        assert!(asked.elapsed() >= Duration::from_millis(500));
        assert!(refused.stdout.is_empty());
        assert_eq!(refused.status, Some(1));
        assert!(refused.stderr.contains("the server is busy"), "{}", refused.stderr);
    }

    /// When keel is to stop, git that runs goes on, and nothing new starts.
    #[tokio::test]
    async fn stopping_lets_git_finish() {
        let keel = keel(Limits { git: 1, ..RELAXED }).await;
        let (ada, ada_key) = account(&keel.core, "ada").await;
        keel.core.create_repo(&ada, "engine", "", false).await.unwrap();
        let mut silent = tokio::net::TcpStream::connect(keel.addr).await.unwrap();
        let idle = sign_in(keel.addr, &ada_key).await;
        let ssh = sign_in(keel.addr, &ada_key).await;
        let mut running = exec(&ssh, "git-receive-pack 'ada/engine.git'").await;
        git_started(&mut running).await;
        let waiting = exec(&ssh, "git-upload-pack 'ada/engine.git'").await;
        tokio::time::sleep(LAST_WORDS).await;

        let told = Instant::now();
        keel.stop.send(true).unwrap();
        timeout(PATIENCE, read_to_close(&mut silent)).await.expect("closed: it isn't signed in");
        timeout(PATIENCE, closed(&idle)).await.expect("closed: it has nothing to do");
        assert!(told.elapsed() < LAST_WORDS);
        for mut late in [waiting, exec(&ssh, "git-upload-pack 'ada/engine.git'").await] {
            let refused = timeout(PATIENCE, outcome(&mut late)).await.unwrap();
            assert_eq!((refused.stderr.trim(), refused.status), (STOPPING, Some(1)));
        }
        assert!(tokio::net::TcpStream::connect(keel.addr).await.is_err());
        assert!(!ssh.is_closed() && !keel.stopped.is_finished());
        // It's told that there's nothing to push after all.
        running.data(&b"0000"[..]).await.unwrap();
        running.eof().await.unwrap();
        assert_eq!(timeout(PATIENCE, outcome(&mut running)).await.unwrap().status, Some(0));
        timeout(PATIENCE, keel.stopped).await.expect("all closed").unwrap();
        timeout(PATIENCE, closed(&ssh)).await.expect("closed");
    }

    /// One account can't take every git slot.
    #[tokio::test]
    async fn git_slots_are_limited_per_account() {
        let keel = keel(Limits { git: 4, git_per_account: 1, git_wait: Duration::from_millis(500), ..RELAXED }).await;
        let (ada, ada_key) = account(&keel.core, "ada").await;
        let (_, bob_key) = account(&keel.core, "bob").await;
        keel.core.create_repo(&ada, "engine", "", false).await.unwrap();
        let ada_ssh = sign_in(keel.addr, &ada_key).await;
        let mut holding = exec(&ada_ssh, "git-upload-pack 'ada/engine.git'").await;
        git_started(&mut holding).await;

        let mut another = exec(&ada_ssh, "git-upload-pack 'ada/engine.git'").await;
        let refused = timeout(PATIENCE, outcome(&mut another)).await.expect("not waiting forever");
        assert!(refused.stdout.is_empty());
        assert_eq!(refused.status, Some(1));
        assert!(refused.stderr.contains("too many git commands"), "{}", refused.stderr);

        let bob_ssh = sign_in(keel.addr, &bob_key).await;
        let mut others = exec(&bob_ssh, "git-upload-pack 'ada/engine.git'").await;
        timeout(PATIENCE, git_started(&mut others)).await.expect("others still get in");
    }

    /// A deploy key's git commands count as those of the person who added
    /// it, so adding keys doesn't add slots.
    #[tokio::test]
    async fn deploy_keys_share_their_creators_git_slots() {
        let keel = keel(Limits { git_per_account: 1, git_wait: Duration::from_millis(500), ..RELAXED }).await;
        let (ada, ada_key) = account(&keel.core, "ada").await;
        let (_, bob_key) = account(&keel.core, "bob").await;
        let engine = keel.core.create_repo(&ada, "engine", "", false).await.unwrap();
        let deploy = Arc::new(PrivateKey::from(Ed25519Keypair::from_seed(&[42; 32])));
        let openssh = deploy.public_key().to_openssh().unwrap();
        keel.core.add_deploy_key(&engine, &ada, "ci", &openssh, false).await.unwrap();
        let ada_ssh = sign_in(keel.addr, &ada_key).await;
        let mut holding = exec(&ada_ssh, "git-upload-pack 'ada/engine.git'").await;
        git_started(&mut holding).await;

        let ci = sign_in(keel.addr, &deploy).await;
        let mut fetch = exec(&ci, "git-upload-pack 'ada/engine.git'").await;
        let refused = timeout(PATIENCE, outcome(&mut fetch)).await.expect("not waiting forever");
        assert!(refused.stdout.is_empty());
        assert_eq!(refused.status, Some(1));
        assert!(refused.stderr.contains("too many git commands"), "{}", refused.stderr);

        let bob_ssh = sign_in(keel.addr, &bob_key).await;
        let mut others = exec(&bob_ssh, "git-upload-pack 'ada/engine.git'").await;
        timeout(PATIENCE, git_started(&mut others)).await.expect("others still get in");
    }

    /// Nor can one host take every git slot, with however many accounts.
    #[tokio::test]
    async fn git_slots_are_limited_per_address() {
        let keel = keel(Limits { git_per_address: 1, git_wait: Duration::from_millis(500), ..RELAXED }).await;
        let (ada, ada_key) = account(&keel.core, "ada").await;
        let (_, bob_key) = account(&keel.core, "bob").await;
        let (_, carol_key) = account(&keel.core, "carol").await;
        keel.core.create_repo(&ada, "engine", "", false).await.unwrap();
        let ada_ssh = sign_in_from([127, 0, 0, 1], keel.addr, &ada_key).await;
        let mut holding = exec(&ada_ssh, "git-upload-pack 'ada/engine.git'").await;
        git_started(&mut holding).await;

        let bob_ssh = sign_in_from([127, 0, 0, 1], keel.addr, &bob_key).await;
        let mut fetch = exec(&bob_ssh, "git-upload-pack 'ada/engine.git'").await;
        let refused = timeout(PATIENCE, outcome(&mut fetch)).await.expect("not waiting forever");
        assert!(refused.stdout.is_empty());
        assert_eq!(refused.status, Some(1));
        assert!(refused.stderr.contains("from your address"), "{}", refused.stderr);

        let carol_ssh = sign_in_from([127, 0, 0, 2], keel.addr, &carol_key).await;
        let mut elsewhere = exec(&carol_ssh, "git-upload-pack 'ada/engine.git'").await;
        timeout(PATIENCE, git_started(&mut elsewhere)).await.expect("other hosts still get in");
    }

    /// With the real shares, one person with a deploy key, or one host with
    /// several accounts, gets only so far: others still get in. And one
    /// account doesn't take its address's whole share: others behind the
    /// same address (an office's) still get in too.
    #[tokio::test]
    async fn one_person_or_host_takes_only_a_share_of_git_slots() {
        let shares = Limits { git: MAX_SSH_GIT, git_per_account: MAX_GIT_PER_ACCOUNT, git_per_address: MAX_GIT_PER_ADDRESS, ..RELAXED };
        let keel = keel(Limits { git_wait: Duration::from_millis(500), ..shares }).await;
        let (ada, ada_key) = account(&keel.core, "ada").await;
        let (_, bob_key) = account(&keel.core, "bob").await;
        let (_, carol_key) = account(&keel.core, "carol").await;
        let engine = keel.core.create_repo(&ada, "engine", "", false).await.unwrap();
        let deploy = Arc::new(PrivateKey::from(Ed25519Keypair::from_seed(&[42; 32])));
        let openssh = deploy.public_key().to_openssh().unwrap();
        keel.core.add_deploy_key(&engine, &ada, "ci", &openssh, false).await.unwrap();
        let mut holding = Vec::new();
        let ada_ssh = sign_in_from([127, 0, 0, 1], keel.addr, &ada_key).await;
        for _ in 0..MAX_GIT_PER_ACCOUNT {
            let mut fetch = exec(&ada_ssh, "git-upload-pack 'ada/engine.git'").await;
            git_started(&mut fetch).await;
            holding.push(fetch);
        }

        let ci = sign_in_from([127, 0, 0, 2], keel.addr, &deploy).await;
        let mut fetch = exec(&ci, "git-upload-pack 'ada/engine.git'").await;
        let ci = timeout(PATIENCE, outcome(&mut fetch)).await.expect("not waiting forever");
        assert!(ci.stderr.contains("too many git commands"), "{}", ci.stderr);
        // Bob, at ada's address, gets in, and gets the rest of its share...
        let bob_here = sign_in_from([127, 0, 0, 1], keel.addr, &bob_key).await;
        let mut fetch = exec(&bob_here, "git-upload-pack 'ada/engine.git'").await;
        timeout(PATIENCE, git_started(&mut fetch)).await.expect("others at the address still get in");
        holding.push(fetch);
        for _ in MAX_GIT_PER_ACCOUNT + 1..MAX_GIT_PER_ADDRESS {
            let mut fetch = exec(&bob_here, "git-upload-pack 'ada/engine.git'").await;
            timeout(PATIENCE, git_started(&mut fetch)).await.expect("others at the address still get in");
            holding.push(fetch);
        }
        // ...and then nobody else there gets in.
        let carol_here = sign_in_from([127, 0, 0, 1], keel.addr, &carol_key).await;
        let mut fetch = exec(&carol_here, "git-upload-pack 'ada/engine.git'").await;
        let here = timeout(PATIENCE, outcome(&mut fetch)).await.expect("not waiting forever");
        assert!(here.stderr.contains("from your address"), "{}", here.stderr);

        let carol_there = sign_in_from([127, 0, 0, 3], keel.addr, &carol_key).await;
        let mut fetch = exec(&carol_there, "git-upload-pack 'ada/engine.git'").await;
        timeout(PATIENCE, git_started(&mut fetch)).await.expect("others still get in");
    }

    /// Likewise for connections: one account's take only part of its
    /// address's share.
    #[tokio::test]
    async fn one_account_takes_only_part_of_its_addresss_connections() {
        let shares = Limits {
            connections: MAX_SSH_CONNECTIONS,
            connections_per_address: MAX_CONNECTIONS_PER_ADDRESS,
            connections_per_account: MAX_CONNECTIONS_PER_ACCOUNT,
            ..RELAXED
        };
        let keel = keel(shares).await;
        let (_, ada_key) = account(&keel.core, "ada").await;
        let (_, bob_key) = account(&keel.core, "bob").await;
        let mut open = Vec::new();
        for _ in 0..MAX_CONNECTIONS_PER_ACCOUNT {
            open.push(sign_in_from([127, 0, 0, 1], keel.addr, &ada_key).await);
        }
        let (more, told) = try_sign_in(keel.addr, &ada_key).await;
        assert!(more.is_closed(), "turned away");
        let told = told.lock().unwrap().clone().unwrap_or_default();
        assert!(told.contains("too many SSH connections"), "{told}");
        let _bob = sign_in_from([127, 0, 0, 1], keel.addr, &bob_key).await;
    }

    /// A git command that sends and receives nothing for too long is
    /// stopped, which frees its slot. (In protocol v2, which git's own
    /// `--timeout` doesn't cover.)
    #[tokio::test]
    async fn idle_git_commands_are_stopped() {
        let keel = keel(Limits { git: 1, git_idle: Duration::from_millis(500), ..RELAXED }).await;
        let (ada, ada_key) = account(&keel.core, "ada").await;
        let (_, bob_key) = account(&keel.core, "bob").await;
        keel.core.create_repo(&ada, "engine", "", false).await.unwrap();
        let ada_ssh = sign_in(keel.addr, &ada_key).await;
        let started = tokio::time::Instant::now();
        let mut idle = ada_ssh.channel_open_session().await.unwrap();
        idle.set_env(true, "GIT_PROTOCOL", "version=2").await.unwrap();
        idle.exec(true, "git-upload-pack 'ada/engine.git'").await.unwrap();
        git_started(&mut idle).await;
        let bob_ssh = sign_in(keel.addr, &bob_key).await;
        let mut next = exec(&bob_ssh, "git-upload-pack 'ada/engine.git'").await;

        let stopped = timeout(PATIENCE, outcome(&mut idle)).await.expect("stopped");
        assert!(started.elapsed() >= Duration::from_millis(500));
        assert_eq!(stopped.status, Some(1));
        assert!(stopped.stderr.contains("nothing was sent or received"), "{}", stopped.stderr);
        timeout(PATIENCE, git_started(&mut next)).await.expect("the next one gets the slot");
    }

    /// What `git push` sends receive-pack to create `branch` at a new
    /// commit: the commands saying so, then the pack. And the commit.
    fn push_request(branch: &str) -> (Vec<u8>, Vec<u8>, String) {
        use std::io::Write as _;
        let dir = tempfile::tempdir().unwrap();
        let git = |args: &[&str], input: &[u8]| -> Vec<u8> {
            let mut child = std::process::Command::new("git")
                .arg("-C")
                .arg(dir.path())
                .args(["-c", "user.name=ada", "-c", "user.email=ada@example.com"])
                .args(args)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .spawn()
                .unwrap();
            child.stdin.take().unwrap().write_all(input).unwrap();
            let out = child.wait_with_output().unwrap();
            assert!(out.status.success(), "git {args:?}");
            out.stdout
        };
        git(&["init", "-q"], b"");
        git(&["commit", "-q", "--allow-empty", "-m", branch], b"");
        let commit = String::from_utf8(git(&["rev-parse", "HEAD"], b"")).unwrap().trim().to_owned();
        let pack = git(&["pack-objects", "-q", "--stdout", "--revs"], b"HEAD\n");
        let command = format!("{} {commit} refs/heads/{branch}\0report-status\n", "0".repeat(40));
        (format!("{:04x}{command}0000", command.len() + 4).into_bytes(), pack, commit)
    }

    #[test]
    fn packs_are_told_from_what_comes_before() {
        let (commands, pack, _) = push_request("main");
        let options = b"0010push-option\n0000";
        let pushed = [&commands[..], options, &pack].concat();
        let before = commands.len() + options.len();
        // However it's split up.
        for size in [1, 3, 4, 5, 64, pushed.len()] {
            let mut start = PackStart::default();
            let mut seen = 0;
            for chunk in pushed.chunks(size) {
                seen += chunk.len();
                assert_eq!(start.started(chunk), seen > before, "chunks of {size}, {seen} bytes in");
            }
        }
        // Only deleting a branch sends no pack.
        assert!(!PackStart::default().started(&commands));
    }

    /// A push may be quiet for a while: before the client sends anything,
    /// as it runs its pre-push hook (Git LFS's uploads the large files) once
    /// receive-pack advertised its refs, and after it said what to update,
    /// as it compresses what it sends. That's allowed, up to a point; once
    /// the pack started, the usual idle limit applies.
    #[tokio::test]
    async fn pushes_may_take_a_while_to_start() {
        let keel = keel(Limits { git_idle: Duration::from_millis(300), pre_push: Duration::from_secs(3), ..RELAXED }).await;
        let (ada, ada_key) = account(&keel.core, "ada").await;
        let engine = keel.core.create_repo(&ada, "engine", "", false).await.unwrap();
        let ada_ssh = sign_in(keel.addr, &ada_key).await;
        let mut push = exec(&ada_ssh, "git-receive-pack 'ada/engine.git'").await;
        git_started(&mut push).await;
        // A slow hook, then nothing to push after all.
        tokio::time::sleep(Duration::from_secs(1)).await;
        push.data(&b"0000"[..]).await.unwrap();
        push.eof().await.unwrap();
        let pushed = timeout(PATIENCE, outcome(&mut push)).await.expect("done");
        assert_eq!(pushed.status, Some(0), "{}", pushed.stderr);

        // A slow hook, the commands, slow compression, then the pack.
        let (commands, pack, commit) = push_request("main");
        let mut push = exec(&ada_ssh, "git-receive-pack 'ada/engine.git'").await;
        git_started(&mut push).await;
        tokio::time::sleep(Duration::from_secs(1)).await;
        push.data(&commands[..]).await.unwrap();
        tokio::time::sleep(Duration::from_secs(1)).await;
        push.data(&pack[..]).await.unwrap();
        push.eof().await.unwrap();
        let pushed = timeout(PATIENCE, outcome(&mut push)).await.expect("done");
        assert_eq!(pushed.status, Some(0), "{}", pushed.stderr);
        let main = keel_git::GitRepo::open(&keel.core.repo_path(&engine)).unwrap().branch_tip("main");
        assert_eq!(main.map(|c| c.to_string()), Some(commit));

        let mut stalled = exec(&ada_ssh, "git-receive-pack 'ada/engine.git'").await;
        git_started(&mut stalled).await;
        let advertised = tokio::time::Instant::now();
        let stopped = timeout(PATIENCE, outcome(&mut stalled)).await.expect("stopped");
        assert!(advertised.elapsed() >= Duration::from_secs(2), "{:?}", advertised.elapsed());
        assert!(stopped.stderr.contains("nothing was sent or received"), "{}", stopped.stderr);

        // The commands, then nothing: the client may still be compressing.
        let (commands, pack, _) = push_request("other");
        let mut stalled = exec(&ada_ssh, "git-receive-pack 'ada/engine.git'").await;
        git_started(&mut stalled).await;
        stalled.data(&commands[..]).await.unwrap();
        let sent = tokio::time::Instant::now();
        let stopped = timeout(PATIENCE, outcome(&mut stalled)).await.expect("stopped");
        assert!(sent.elapsed() >= Duration::from_secs(2), "{:?}", sent.elapsed());
        assert!(stopped.stderr.contains("nothing was sent or received"), "{}", stopped.stderr);

        // The start of the pack, then nothing.
        let mut stalled = exec(&ada_ssh, "git-receive-pack 'ada/engine.git'").await;
        git_started(&mut stalled).await;
        stalled.data(&[&commands[..], &pack[..pack.len() / 2]].concat()[..]).await.unwrap();
        let sent = tokio::time::Instant::now();
        let stopped = timeout(PATIENCE, outcome(&mut stalled)).await.expect("stopped");
        assert!(sent.elapsed() < Duration::from_secs(2), "{:?}", sent.elapsed());
        assert!(stopped.stderr.contains("nothing was sent or received"), "{}", stopped.stderr);
    }

    /// A push takes effect, and is recorded, though its client left as soon
    /// as it had sent it: closing its channel, or the whole connection.
    #[tokio::test]
    async fn pushes_count_though_the_client_has_left() {
        let keel = keel(Limits { git: 1, ..RELAXED }).await;
        let (ada, key) = account(&keel.core, "ada").await;
        let engine = keel.core.create_repo(&ada, "engine", "", false).await.unwrap();
        for (i, branch) in ["one", "two"].into_iter().enumerate() {
            let (commands, pack, _) = push_request(branch);
            let ssh = sign_in(keel.addr, &key).await;
            let mut push = exec(&ssh, "git-receive-pack 'ada/engine.git'").await;
            timeout(PATIENCE, git_started(&mut push)).await.expect("the slot is free, and git runs");
            push.data(&[commands, pack].concat()[..]).await.unwrap();
            if i == 0 {
                push.close().await.unwrap();
            } else {
                ssh.disconnect(Disconnect::ByApplication, "", "en").await.unwrap();
            }
            let recorded = async {
                while keel.core.user_events(ada.id, None, None, 9).await.unwrap().len() <= i {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            };
            timeout(PATIENCE, recorded).await.expect("recorded");
            assert!(keel_git::GitRepo::open(&keel.core.repo_path(&engine)).unwrap().branch_tip(branch).is_some());
        }
    }

    /// Git gets no more of a push than there's room for, also if others took
    /// it since git was told how much there is.
    #[tokio::test]
    async fn pushes_end_where_the_room_does() {
        let keel = keel_with_quota(RELAXED, Some(1 << 20)).await;
        account(&keel.core, "ada").await;
        let (bob, key) = account(&keel.core, "bob").await;
        let engine = keel.core.create_repo(&bob, "engine", "", false).await.unwrap();
        let ssh = sign_in(keel.addr, &key).await;
        let (commands, pack, _) = push_request("main");
        let request = [commands, pack].concat();
        let mut push = exec(&ssh, "git-receive-pack 'bob/engine.git'").await;
        timeout(PATIENCE, git_started(&mut push)).await.expect("git runs");
        let left = keel.core.storage_room(bob.id, 0).await.unwrap().unwrap();
        let others = keel.core.reserve_storage(bob.id, left).await.unwrap();
        push.data(&request[..]).await.unwrap();
        let refused = timeout(PATIENCE, outcome(&mut push)).await.expect("done");
        assert!(refused.stderr.starts_with("keel: bob is out of storage"), "{}", refused.stderr);
        assert_ne!(refused.status, Some(0));
        let main = || keel_git::GitRepo::open(&keel.core.repo_path(&engine)).unwrap().branch_tip("main");
        assert!(main().is_none());

        drop(others);
        let mut push = exec(&ssh, "git-receive-pack 'bob/engine.git'").await;
        push.data(&request[..]).await.unwrap();
        push.eof().await.unwrap();
        assert_eq!(timeout(PATIENCE, outcome(&mut push)).await.expect("done").status, Some(0));
        assert!(main().is_some());
    }

    /// Git commands that keep going (here protocol v2 requests, which git's
    /// own `--timeout` doesn't cover) run as long as they like.
    #[tokio::test]
    async fn active_git_commands_keep_running() {
        let keel = keel(Limits { git_idle: Duration::from_secs(1), ..RELAXED }).await;
        let (ada, ada_key) = account(&keel.core, "ada").await;
        keel.core.create_repo(&ada, "engine", "", false).await.unwrap();
        let ada_ssh = sign_in(keel.addr, &ada_key).await;
        let mut channel = ada_ssh.channel_open_session().await.unwrap();
        channel.set_env(true, "GIT_PROTOCOL", "version=2").await.unwrap();
        channel.exec(true, "git-upload-pack 'ada/engine.git'").await.unwrap();
        let mut requests = channel.make_writer();
        let started = tokio::time::Instant::now();
        let client = tokio::spawn(async move {
            // For three times the idle limit, then the end of the session.
            for _ in 0..30 {
                requests.write_all(b"0014command=ls-refs\n0000").await.unwrap();
                requests.flush().await.unwrap();
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            requests.write_all(b"0000").await.unwrap();
            requests.flush().await.unwrap();
        });
        let done = timeout(PATIENCE, outcome(&mut channel)).await.expect("done");
        assert!(started.elapsed() >= Duration::from_secs(3));
        assert_eq!(done.status, Some(0), "{}", done.stderr);
        client.await.unwrap();
    }

    /// Whether a git command may run is decided when it gets its slot, not
    /// when it starts waiting for one: meanwhile, its access may be gone or
    /// its account disabled.
    #[tokio::test]
    async fn git_commands_are_authorized_when_they_get_their_slot() {
        let keel = keel(Limits { git: 1, ..RELAXED }).await;
        let (ada, ada_key) = account(&keel.core, "ada").await;
        let (bob, bob_key) = account(&keel.core, "bob").await;
        let (carol, carol_key) = account(&keel.core, "carol").await;
        let engine = keel.core.create_repo(&ada, "engine", "", false).await.unwrap();
        keel.core.set_collaborator(&engine, "bob", Access::Write).await.unwrap();
        let ada_ssh = sign_in(keel.addr, &ada_key).await;
        let mut holding = exec(&ada_ssh, "git-upload-pack 'ada/engine.git'").await;
        git_started(&mut holding).await;

        let bob_ssh = sign_in(keel.addr, &bob_key).await;
        let mut push = exec(&bob_ssh, "git-receive-pack 'ada/engine.git'").await;
        let carol_ssh = sign_in(keel.addr, &carol_key).await;
        let mut fetch = exec(&carol_ssh, "git-upload-pack 'ada/engine.git'").await;
        // Both wait for the slot (there's no telling when they started to).
        tokio::time::sleep(Duration::from_millis(500)).await;
        keel.core.remove_collaborator(engine.id, bob.id).await.unwrap();
        keel.core.set_disabled(&ada, &carol, true).await.unwrap();
        holding.close().await.unwrap();

        let push = timeout(PATIENCE, outcome(&mut push)).await.expect("push answered");
        assert!(push.stdout.is_empty(), "git ran");
        assert_eq!(push.status, Some(1));
        assert!(push.stderr.contains("permission to push"), "{}", push.stderr);
        let fetch = timeout(PATIENCE, outcome(&mut fetch)).await.expect("fetch answered");
        assert!(fetch.stdout.is_empty(), "git ran");
        assert!(fetch.stderr.contains("no longer accepted"), "{}", fetch.stderr);
    }

    /// Refusals hold no git slot while they're being told, so a client that
    /// never reads them can't keep slots that way: neither with refusals
    /// decided before waiting (a repository that doesn't exist), nor with
    /// ones decided when the command's turn came (access lost meanwhile).
    #[tokio::test]
    async fn refusals_hold_no_git_slot() {
        let keel = keel(Limits { git: 1, ..RELAXED }).await;
        let (ada, ada_key) = account(&keel.core, "ada").await;
        let (_, mallory_key) = account(&keel.core, "mallory").await;
        let engine = keel.core.create_repo(&ada, "engine", "", false).await.unwrap();
        let mallory = sign_in_not_reading(keel.addr, &mallory_key).await;
        let mut unread = Vec::new();
        for _ in 0..3 {
            unread.push(exec(&mallory, "git-upload-pack 'nobody/nothing.git'").await);
        }
        let ada_ssh = sign_in(keel.addr, &ada_key).await;
        let mut holding = exec(&ada_ssh, "git-upload-pack 'ada/engine.git'").await;
        timeout(PATIENCE, git_started(&mut holding)).await.expect("a slot is free");

        unread.push(exec(&mallory, "git-upload-pack 'ada/engine.git'").await);
        // Mallory's fetch waits for the slot (there's no telling when it
        // started to), then the repository goes private.
        tokio::time::sleep(Duration::from_millis(500)).await;
        keel.core.update_repo(engine.id, "", true).await.unwrap();
        holding.close().await.unwrap();
        let mut next = exec(&ada_ssh, "git-upload-pack 'ada/engine.git'").await;
        timeout(PATIENCE, git_started(&mut next)).await.expect("the slot is free again");
    }

    /// One address can only have so many connections at once, signing in or
    /// signed in; other addresses still get in.
    #[tokio::test]
    async fn connections_are_limited_per_address() {
        let keel = keel(Limits { connections_per_address: 2, ..RELAXED }).await;
        let (_, ada_key) = account(&keel.core, "ada").await;
        let mut hello = [0; 8];
        let mut first = connect_from([127, 0, 0, 1], keel.addr).await;
        first.read_exact(&mut hello).await.unwrap();
        let _ada = sign_in_from([127, 0, 0, 1], keel.addr, &ada_key).await;

        let mut third = connect_from([127, 0, 0, 1], keel.addr).await;
        assert_eq!(timeout(PATIENCE, read_to_close(&mut third)).await.unwrap(), b"", "refused");
        let mut elsewhere = connect_from([127, 0, 0, 2], keel.addr).await;
        timeout(PATIENCE, elsewhere.read_exact(&mut hello)).await.unwrap().unwrap();
        assert_eq!(&hello, b"SSH-2.0-");
    }

    /// Signs in as `key` with a client that notes why it's turned away, if
    /// it is: then once the server closed the connection.
    async fn try_sign_in(addr: SocketAddr, key: &Arc<PrivateKey>) -> (russh::client::Handle<Told>, Arc<Mutex<Option<String>>>) {
        let told = Arc::new(Mutex::new(None));
        let config = Arc::new(russh::client::Config::default());
        let mut ssh = russh::client::connect(config, addr, Told(told.clone())).await.unwrap();
        let key = russh::keys::PrivateKeyWithHashAlg::new(key.clone(), None);
        let signed_in = ssh.authenticate_publickey("git", key).await.is_ok_and(|a| a.success());
        if signed_in && ssh.channel_open_session().await.is_ok() {
            return (ssh, told);
        }
        timeout(PATIENCE, closed(&ssh)).await.expect("closed");
        (ssh, told)
    }

    /// One account can only have so many connections signed in at once,
    /// those of the deploy keys it added included; others still get in.
    #[tokio::test]
    async fn connections_are_limited_per_account() {
        let keel = keel(Limits { connections_per_account: 2, ..RELAXED }).await;
        let (ada, ada_key) = account(&keel.core, "ada").await;
        let (_, bob_key) = account(&keel.core, "bob").await;
        let engine = keel.core.create_repo(&ada, "engine", "", false).await.unwrap();
        let deploy = Arc::new(PrivateKey::from(Ed25519Keypair::from_seed(&[42; 32])));
        let openssh = deploy.public_key().to_openssh().unwrap();
        keel.core.add_deploy_key(&engine, &ada, "ci", &openssh, false).await.unwrap();
        let first = sign_in(keel.addr, &ada_key).await;
        let _second = sign_in(keel.addr, &deploy).await;

        let (third, told) = try_sign_in(keel.addr, &ada_key).await;
        assert!(third.is_closed(), "turned away");
        let told = told.lock().unwrap().clone().unwrap_or_default();
        assert!(told.contains("too many SSH connections"), "{told}");
        let _bob = sign_in(keel.addr, &bob_key).await;

        first.disconnect(Disconnect::ByApplication, "", "en").await.unwrap();
        timeout(PATIENCE, async {
            while try_sign_in(keel.addr, &ada_key).await.0.is_closed() {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .expect("in again once one closed");
    }

    /// A connection that runs no command for a while is closed, however it
    /// answers keepalives (also when all it does is not read what it was
    /// told); one that runs git isn't, until it's done.
    #[tokio::test]
    async fn idle_connections_are_closed() {
        let idle = Duration::from_millis(500);
        let keel = keel(Limits { connection_idle: idle, ..RELAXED }).await;
        let (ada, ada_key) = account(&keel.core, "ada").await;
        let (_, mallory_key) = account(&keel.core, "mallory").await;
        keel.core.create_repo(&ada, "engine", "", false).await.unwrap();
        let signed_in = tokio::time::Instant::now();
        let quiet = sign_in(keel.addr, &ada_key).await;
        let unread = sign_in_not_reading(keel.addr, &mallory_key).await;
        let _refused = exec(&unread, "git-upload-pack 'nobody/nothing.git'").await;
        let busy = sign_in(keel.addr, &ada_key).await;
        let mut fetch = exec(&busy, "git-upload-pack 'ada/engine.git'").await;
        git_started(&mut fetch).await;

        timeout(PATIENCE, closed(&quiet)).await.expect("closed");
        assert!(signed_in.elapsed() >= idle);
        timeout(PATIENCE, closed(&unread)).await.expect("closed too");
        assert!(!busy.is_closed(), "closed while git ran");
        fetch.close().await.unwrap();
        timeout(PATIENCE, closed(&busy)).await.expect("closed once done");
    }

    /// Disabling an account (or removing its key) ends its connections too,
    /// also ones that are just running git.
    #[tokio::test]
    async fn connections_of_signed_out_keys_are_closed() {
        let keel = keel(Limits { signed_in_check: Duration::from_millis(300), ..RELAXED }).await;
        let (ada, _) = account(&keel.core, "ada").await;
        let (mallory, mallory_key) = account(&keel.core, "mallory").await;
        keel.core.create_repo(&mallory, "own", "", false).await.unwrap();
        let quiet = sign_in(keel.addr, &mallory_key).await;
        let busy = sign_in(keel.addr, &mallory_key).await;
        let mut fetch = exec(&busy, "git-upload-pack 'mallory/own.git'").await;
        git_started(&mut fetch).await;
        keel.core.set_disabled(&ada, &mallory, true).await.unwrap();
        timeout(PATIENCE, closed(&quiet)).await.expect("closed");
        timeout(PATIENCE, closed(&busy)).await.expect("closed, git and all");
    }
}
