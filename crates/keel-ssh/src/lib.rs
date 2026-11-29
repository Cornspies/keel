//! Built-in SSH server for `git clone/fetch/push` over SSH.
//!
//! No system sshd or `authorized_keys` setup is needed: users upload public
//! keys in the web UI, and this server maps a key to its owner and runs
//! `git-upload-pack` / `git-receive-pack` for permitted repositories.

use std::collections::{HashMap, HashSet};
use std::hash::Hash;
use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::Context;
use bytes::Bytes;
use keel_core::{Access, Core, User};
use keel_git::{Service, git_command};
use russh::keys::ssh_key::LineEnding;
use russh::keys::ssh_key::private::Ed25519Keypair;
use russh::keys::{HashAlg, PrivateKey};
use russh::server::{Auth, ChannelOpenHandle, Handle, Msg, PublicKeyOffer, Session, VerifiedPublicKey};
use russh::{Channel, ChannelId, ChannelOpenFailure, Disconnect, MethodKind, MethodSet, SshId};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::sync::{Semaphore, mpsc, oneshot};

/// Most simultaneous SSH connections accepted by the server.
const MAX_SSH_CONNECTIONS: usize = 128;
/// Most git processes spawned at once across all SSH connections.
const MAX_SSH_GIT: usize = 32;
/// How long an SSH connection has to authenticate before disconnection.
const PRE_AUTH_TIMEOUT: Duration = Duration::from_secs(30);
/// Most sessions (channels) one connection may have open at once.
const MAX_CHANNELS: usize = 10;
/// Longest `GIT_PROTOCOL` value accepted (`git_command` drops invalid ones
/// anyway).
const MAX_PROTOCOL: usize = 256;

/// Runs the SSH server until the listener fails.
pub async fn serve(core: Core, addr: SocketAddr) -> anyhow::Result<()> {
    let key = load_or_create_host_key(&core.config.ssh_host_key_path())?;
    let config = Arc::new(russh::server::Config {
        server_id: SshId::Standard("SSH-2.0-keel".into()),
        methods: MethodSet::from(&[MethodKind::PublicKey][..]),
        keys: vec![key],
        auth_rejection_time: Duration::from_millis(500),
        // OpenSSH probes with "none" first; don't make every login slow.
        auth_rejection_time_initial: Some(Duration::ZERO),
        inactivity_timeout: Some(Duration::from_secs(600)),
        keepalive_interval: Some(Duration::from_secs(30)),
        nodelay: true,
        ..Default::default()
    });
    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .with_context(|| format!("SSH server on {addr}"))?;
    let conn_limit = Arc::new(Semaphore::new(MAX_SSH_CONNECTIONS));
    let git_limit = Arc::new(Semaphore::new(MAX_SSH_GIT));
    tracing::info!("SSH server listening on {addr}");
    loop {
        let (stream, peer) = listener.accept().await.with_context(|| format!("accepting SSH on {addr}"))?;
        let Ok(permit) = conn_limit.clone().try_acquire_owned() else {
            tracing::debug!(%peer, "SSH connection limit reached");
            drop(stream);
            continue;
        };
        let (authed_tx, authed_rx) = oneshot::channel();
        let handler = Connection {
            core: core.clone(),
            peer: Some(peer),
            user: None,
            deploy_key: None,
            fingerprint: None,
            protocol: HashMap::new(),
            stdin: HashMap::new(),
            channels: Channels::default(),
            running: HashMap::new(),
            git_limit: git_limit.clone(),
            authed: Some(authed_tx),
            revoked: Arc::new(AtomicBool::new(false)),
        };
        let config = config.clone();
        tokio::spawn(async move {
            let _permit = permit;
            let session = match russh::server::run_stream(config, stream, handler).await {
                Ok(s) => s,
                Err(e) => {
                    tracing::debug!(%peer, "ssh session error: {e:#}");
                    return;
                }
            };
            let session_handle = session.handle();
            let timer = tokio::spawn(async move {
                if tokio::time::timeout(PRE_AUTH_TIMEOUT, authed_rx).await.is_err() {
                    let _ = session_handle
                        .disconnect(Disconnect::ByApplication, "Authentication timeout".into(), "en".into())
                        .await;
                }
            });
            if let Err(e) = session.await {
                tracing::debug!(%peer, "ssh session error: {e:#}");
            }
            timer.abort();
        });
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
    git_limit: Arc<Semaphore>,
    authed: Option<oneshot::Sender<()>>,
    revoked: Arc<AtomicBool>,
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

#[derive(Clone)]
struct ExecSession {
    core: Core,
    user: Option<User>,
    deploy_key: Option<keel_core::DeployKey>,
    fingerprint: Option<String>,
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

    async fn lfs_authenticate(&self, channel: ChannelId, (owner, name, upload): (String, String, bool), handle: &Handle) -> anyhow::Result<()> {
        if self.user.is_none() && self.deploy_key.is_none() {
            Connection::fail(handle, channel, "keel: authentication required").await;
            return Ok(());
        }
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
        let token = match (&self.user, &self.deploy_key) {
            (Some(user), _) => self.core.lfs_token(user, &repo, upload),
            (None, Some(key)) => self.core.lfs_deploy_token(key, upload),
            (None, None) => unreachable!("checked above"),
        };
        let answer = serde_json::json!({
            "href": format!("{}/{}/{}.git/info/lfs", self.core.config.base_url, repo.owner, repo.name),
            "header": { "Authorization": format!("Bearer {token}") },
            "expires_in": keel_core::LFS_TOKEN_SECS,
        });
        let _ = handle.data(channel, format!("{answer}\n").into_bytes()).await;
        finish(handle, channel, 0).await;
        Ok(())
    }

    async fn start_git(
        &self,
        channel: ChannelId,
        request: GitRequest,
        protocol: Option<&str>,
        handle: &Handle,
        mut stdin_rx: mpsc::Receiver<Bytes>,
        mut stop: oneshot::Receiver<()>,
        git_limit: Arc<Semaphore>,
    ) -> anyhow::Result<()> {
        // russh only opens sessions after signing in; this checks anyway.
        if self.user.is_none() && self.deploy_key.is_none() {
            Connection::fail(handle, channel, "keel: authentication required").await;
            return Ok(());
        }
        let target = self.core.git_target(&request.owner, &request.repo).await?;
        let needed = if request.service.is_write() { Access::Write } else { Access::Read };
        let access = match &target {
            Some(t) => self.access(&t.repo, t.wiki).await?,
            None => Access::None,
        };
        let target = match target {
            Some(t) if access >= needed => t,
            Some(t) if access == Access::Read => {
                Connection::fail(handle, channel, self.refusal(&t.repo)).await;
                return Ok(());
            }
            _ => {
                Connection::fail(handle, channel, "keel: repository not found").await;
                return Ok(());
            }
        };

        if request.service == Service::ReceivePack && !target.wiki && self.core.is_mirror(target.repo.id).await? {
            Connection::fail(handle, channel, "keel: this repository is a mirror; push to the repository it mirrors").await;
            return Ok(());
        }

        let _git_permit = tokio::select! {
            p = git_limit.acquire_owned() => match p {
                Ok(p) => p,
                Err(_) => return Ok(()),
            },
            _ = &mut stop => return Ok(()),
        };

        let kind = if request.service.is_write() { "receive-pack" } else { "upload-pack" };
        self.core.metrics().git_operation(kind, "ssh");

        let session = match self.core.git_session(&target, request.service.is_write()).await {
            Ok(Some(session)) => session,
            Ok(None) => {
                Connection::fail(handle, channel, "keel: this wiki has no pages yet; push to it or create one on the web").await;
                return Ok(());
            }
            Err(keel_core::Error::Invalid(msg)) => {
                Connection::fail(handle, channel, &format!("keel: {msg}")).await;
                return Ok(());
            }
            Err(e) => return Err(e.into()),
        };
        let mut cmd = tokio::process::Command::from(git_command(request.service, &session.path, false, false, protocol));
        // Branch protection, enforced by a pre-receive hook.
        cmd.envs(session.env);
        let before = session.before;
        let mut child = cmd.kill_on_drop(true).spawn().context("spawning git")?;
        let (Some(mut stdin), Some(stdout), Some(stderr)) =
            (child.stdin.take(), child.stdout.take(), child.stderr.take())
        else {
            anyhow::bail!("git stdio not captured");
        };

        tokio::spawn(async move {
            while let Some(chunk) = stdin_rx.recv().await {
                if stdin.write_all(&chunk).await.is_err() {
                    break;
                }
            }
            // Dropping stdin sends EOF to git.
        });

        let pusher = self.user.as_ref().map(|u| u.id);
        let service = request.service;
        let out = pump(stdout, handle.clone(), channel, None);
        let err = pump(stderr, handle.clone(), channel, Some(1));
        let done = async {
            let _ = tokio::join!(out, err);
            child.wait().await
        };
        let status = tokio::select! {
            status = done => status,
            // Nobody to talk to any more: dropping `child` kills git.
            _ = &mut stop => return Ok(()),
        };
        let code = match status {
            Ok(status) => status.code().unwrap_or(1) as u32,
            Err(e) => {
                tracing::error!("waiting for git: {e}");
                1
            }
        };
        if code == 0
            && service == Service::ReceivePack
            && let Err(e) = self.core.after_receive(&target, pusher, before).await
        {
            tracing::warn!("after push: {e}");
        }
        finish(handle, channel, code).await;
        Ok(())
    }
}

impl Connection {
    fn snapshot(&self) -> ExecSession {
        ExecSession {
            core: self.core.clone(),
            user: self.user.clone(),
            deploy_key: self.deploy_key.clone(),
            fingerprint: self.fingerprint.clone(),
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
/// `ext` is `Some(1)`).
async fn pump(mut from: impl AsyncRead + Unpin, handle: Handle, channel: ChannelId, ext: Option<u32>) {
    let mut buf = vec![0u8; 32 * 1024];
    loop {
        let n = match from.read(&mut buf).await {
            Ok(0) | Err(_) => return,
            Ok(n) => n,
        };
        let chunk = buf[..n].to_vec();
        let sent = match ext {
            Some(code) => handle.extended_data(channel, code, chunk).await,
            None => handle.data(channel, chunk).await,
        };
        if sent.is_err() {
            return;
        }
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
        Ok(if self.core.ssh_key_signs_in(&fingerprint).await? || self.core.deploy_key_exists(&fingerprint).await? {
            Auth::Accept
        } else {
            Auth::reject()
        })
    }

    async fn auth_publickey(&mut self, _user: &str, key: VerifiedPublicKey<'_>) -> Result<Auth, Self::Error> {
        let fingerprint = key.public_key.fingerprint(HashAlg::Sha256).to_string();
        if let Some(user) = self.core.user_by_ssh_fingerprint(&fingerprint).await? {
            tracing::info!(user = %user.username, peer = ?self.peer, "ssh login");
            self.user = Some(user);
            self.fingerprint = Some(fingerprint);
            if let Some(tx) = self.authed.take() {
                let _ = tx.send(());
            }
            return Ok(Auth::Accept);
        }
        if let Some(key) = self.core.deploy_key_by_fingerprint(&fingerprint).await? {
            tracing::info!(repo = key.repo_id, key = key.id, peer = ?self.peer, "ssh login with a deploy key");
            self.deploy_key = Some(key);
            self.fingerprint = Some(fingerprint);
            if let Some(tx) = self.authed.take() {
                let _ = tx.send(());
            }
            return Ok(Auth::Accept);
        }
        Ok(Auth::reject())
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
        tokio::spawn(async move {
            let _ = handle.extended_data(channel, 1, message.into_bytes()).await;
            finish(&handle, channel, 1).await;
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
        session.channel_success(channel)?;
        let handle = session.handle();
        let command = String::from_utf8_lossy(data).into_owned();
        let protocol = self.protocol.get(&channel).cloned();
        let (stdin_tx, stdin_rx) = mpsc::channel::<Bytes>(16);
        let (running_tx, stop_rx) = oneshot::channel();
        self.stdin.insert(channel, stdin_tx);
        self.running.insert(channel, running_tx);
        let mut auth = self.snapshot();
        let git_limit = self.git_limit.clone();
        let revoked = self.revoked.clone();
        tokio::spawn(async move {
            match auth.still_signed_in().await {
                Ok(true) => {}
                Ok(false) => {
                    Self::fail_and_disconnect(&handle, channel, &revoked, stop_rx).await;
                    return;
                }
                Err(e) => {
                    tracing::error!("ssh auth check: {e:#}");
                    Self::fail(&handle, channel, "keel: internal error").await;
                    return;
                }
            }
            if let Some(lfs) = parse_lfs_command(&command) {
                if let Err(e) = auth.lfs_authenticate(channel, lfs, &handle).await {
                    tracing::error!("ssh lfs auth: {e:#}");
                    Self::fail(&handle, channel, "keel: internal error").await;
                }
                return;
            }
            let Some(request) = parse_command(&command) else {
                Self::fail(&handle, channel, "keel: only git-upload-pack and git-receive-pack are supported").await;
                return;
            };
            if let Err(e) = auth
                .start_git(channel, request, protocol.as_deref(), &handle, stdin_rx, stop_rx, git_limit)
                .await
            {
                tracing::error!("ssh exec: {e:#}");
                Self::fail(&handle, channel, "keel: internal error").await;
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
}
