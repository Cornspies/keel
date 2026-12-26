//! Pull mirrors: repositories kept in sync with one hosted elsewhere, by a
//! background worker. Mirrors can't be pushed to, merged into or edited.
//!
//! Fetching from a URL that people enter is a way into the server's network,
//! so it gets the same protection as webhooks (see `webhooks.rs`): only
//! http(s), and unless private addresses are allowed, the host must resolve
//! to public addresses only. git is then pinned to the checked address and
//! may not follow redirects.

use std::collections::HashSet;
use std::net::IpAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use keel_git::Fetching;
use tokio::sync::{OwnedMutexGuard, Semaphore, SemaphorePermit};

use crate::imports::short_error;
use crate::lfs::{LFS_SEARCH, LfsFile};
use crate::lookups::{LOOKUP_TIME, look_up};
use crate::per_id::PerId;
use crate::secrets::Purpose;
use crate::users::in_use;
use crate::{Core, Error, Repo, Reservation, Result, User, invalid, is_private_ip, now};

/// How often a mirror can sync: (seconds, label).
pub const MIRROR_INTERVALS: &[(i64, &str)] =
    &[(3600, "every hour"), (4 * 3600, "every 4 hours"), (8 * 3600, "every 8 hours"), (86_400, "every day")];
pub(crate) const FETCH_LIMIT: Duration = Duration::from_secs(600);
const MAX_PUSH_MIRRORS: i64 = 10;
/// Delays before retrying a failed push.
const PUSH_RETRY_SECS: &[i64] = &[60, 300, 1800, 7200, 21_600];
/// After a failure, try again within this long at the latest.
const RETRY_SECS: i64 = 3600;
/// Why nothing is pushed to a push mirror after all.
const NOT_WANTED: &str = "The mirror was removed, changed or paused meanwhile.";
/// Until when a push that was started has to end, or it was cut off.
const PUSH_SECS: i64 = 1800;
/// The most missing Git LFS files that are written down. If a mirror lacks
/// more, each sync finds out again which ones.
const MAX_LFS_PENDING: usize = 100_000;

/// SQL for whom something is done for in a repository that `u` owns: for an
/// organization's, whoever created that, or somebody with many of them would
/// be as many accounts.
macro_rules! account {
    () => {
        "COALESCE(u.creator_id, u.id)"
    };
}
/// The same for the row's `repo_id`.
macro_rules! account_of_repo {
    () => {
        concat!("(SELECT ", crate::mirrors::account!(), " FROM repositories r JOIN users u ON u.id = r.owner_id WHERE r.id = repo_id)")
    };
}
pub(crate) use {account, account_of_repo};

/// SQL for a mirror or push mirror `m` that runs: not while its repository
/// is archived, nor once the account that owns it isn't [in use](in_use) any
/// more. And not now if it's for one of the `$busy` [accounts](account) (a
/// JSON list of ids).
macro_rules! syncs {
    ($busy:literal) => {
        concat!(
            "EXISTS (SELECT 1 FROM repositories r JOIN users u ON u.id = r.owner_id
                     WHERE r.id = m.repo_id AND r.archived_at IS NULL AND ",
            in_use!(),
            "          AND ",
            account!(),
            " NOT IN (SELECT value FROM json_each(",
            $busy,
            ")))"
        )
    };
}

/// `ids` as a JSON list.
pub(crate) fn json_ids(ids: &[i64]) -> Result<String> {
    Ok(serde_json::to_string(ids).map_err(anyhow::Error::from)?)
}

/// How many git processes talk to other servers at once: each can take a
/// good part of the memory there is for git (see [`keel_git::watch`]).
const REMOTES: usize = 3;
/// And how many of them push, or fetch for an import: they keep their turn
/// for as long as they may take, so there's one left for mirrors.
const PATIENT_REMOTES: usize = 2;
/// A mirror's fetch gives its turn to somebody who waits for one once it has
/// taken so long, if fewer bytes than that came per second.
const SLOW_AFTER: Duration = Duration::from_secs(120);
const SLOW_RATE: u64 = 256 << 10;

/// See [`REMOTES`].
pub(crate) struct RemoteTurns {
    /// Each [account] has one turn at a time, whatever it's for.
    accounts: PerId<tokio::sync::Mutex<()>>,
    all: Semaphore,
    patient: Semaphore,
    waiting: AtomicUsize,
}

impl Default for RemoteTurns {
    fn default() -> Self {
        Self {
            accounts: PerId::default(),
            all: Semaphore::new(REMOTES),
            patient: Semaphore::new(PATIENT_REMOTES),
            waiting: AtomicUsize::new(0),
        }
    }
}

/// What another server is needed for.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Errand {
    /// A mirror's fetch: it gives way if it's [slow](RemoteTurns::slow).
    Mirror,
    /// Something for the push mirror with this id.
    Push(i64),
    Import,
}

impl RemoteTurns {
    /// Waits for a turn, which lasts until what this returns is dropped.
    async fn wait(&self, account: i64, errand: Errand) -> (OwnedMutexGuard<()>, Option<SemaphorePermit<'_>>, SemaphorePermit<'_>) {
        struct Waits<'a>(&'a AtomicUsize);
        impl Drop for Waits<'_> {
            fn drop(&mut self) {
                self.0.fetch_sub(1, Ordering::Relaxed);
            }
        }
        let own = self.accounts.of(account).lock_owned().await;
        let patient = match errand {
            Errand::Mirror => None,
            Errand::Push(_) | Errand::Import => Some(self.patient.acquire().await.expect("never closed")),
        };
        self.waiting.fetch_add(1, Ordering::Relaxed);
        let _waits = Waits(&self.waiting);
        (own, patient, self.all.acquire().await.expect("never closed"))
    }

    /// Whether a fetch that has got `bytes` in the time it `took` is slow,
    /// and somebody waits for a turn.
    fn slow(&self, took: Duration, bytes: u64) -> bool {
        took > SLOW_AFTER && bytes / took.as_secs() < SLOW_RATE && self.waiting.load(Ordering::Relaxed) > 0
    }
}

/// For something that's fetched into a repository: holds the bytes that
/// came so far in `room`, if they fit.
pub(crate) fn fits(room: &Reservation) -> impl FnMut(Fetching) -> keel_git::Result<()> {
    move |fetching| match fetching {
        Fetching::Arrived(bytes) => room.hold(bytes).map_err(|most| {
            keel_git::Error::Other(format!("it's larger than the {} MiB of storage left", most >> 20))
        }),
        Fetching::MovingIn => Ok(()),
    }
}

/// Where a mirror fetches from or pushes to, with credentials.
#[derive(Clone, PartialEq, Eq)]
pub struct MirrorRemote {
    pub url: String,
    pub username: String,
    pub password: String,
}

/// A remote that gets every change pushed.
#[derive(Clone, Debug, PartialEq, Eq, sqlx::FromRow)]
pub struct PushMirror {
    pub id: i64,
    pub repo_id: i64,
    pub url: String,
    pub username: String,
    pub has_password: bool,
    /// Changes are waiting to be pushed.
    pub pending: bool,
    pub next_attempt_at: i64,
    pub attempts: i64,
    pub pushed_at: Option<i64>,
    pub last_error: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, sqlx::FromRow)]
pub struct Mirror {
    pub repo_id: i64,
    /// Without credentials.
    pub url: String,
    pub username: String,
    pub has_password: bool,
    pub interval_secs: i64,
    pub synced_at: Option<i64>,
    pub next_sync_at: i64,
    /// What went wrong the last time, if something did; see
    /// [`failed`](Self::failed).
    pub last_error: Option<String>,
    /// How many Git LFS files it still has to get.
    pub lfs_missing: i64,
}

/// What the message of a sync starts with that brought all commits, but not
/// all Git LFS files.
pub const SYNCED_BUT: &str = "Synced, but ";

impl Mirror {
    /// Whether the last sync failed.
    pub fn failed(&self) -> bool {
        self.last_error.as_ref().is_some_and(|e| !e.starts_with(SYNCED_BUT))
    }
}

macro_rules! mirror_select {
    () => {
        "SELECT repo_id, url, username, password != '' AS has_password, interval_secs, synced_at, next_sync_at,
            last_error, json_array_length(lfs_pending) AS lfs_missing
         FROM mirrors "
    };
}

/// What to do for a push mirror: see [`Core::before_push`].
pub struct ToPush {
    /// Git LFS files that the mirror has to get before the commits that
    /// need them.
    pub files: Vec<(String, u64)>,
    /// The branches and tags whose files these are. `None` if the
    /// repository has no Git LFS files.
    refs: Option<keel_git::Refs>,
}

/// An http(s) URL taken apart.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct MirrorUrl {
    /// The canonical URL without credentials.
    pub url: String,
    pub host: String,
    pub port: u16,
    pub username: Option<String>,
    pub password: Option<String>,
}

fn percent_decode(s: &str) -> Option<String> {
    let mut out = Vec::with_capacity(s.len());
    let b = s.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' {
            let hi = b.get(i + 1).and_then(|c| char::from(*c).to_digit(16))?;
            let lo = b.get(i + 2).and_then(|c| char::from(*c).to_digit(16))?;
            out.push(((hi << 4) | lo) as u8);
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

pub(crate) fn parse_mirror_url(url: &str) -> Result<MirrorUrl> {
    let url = url.trim();
    let bad = || invalid("Enter an http:// or https:// URL, like https://example.com/team/project.git.");
    let Some((_, rest)) = url.split_once("://") else {
        return bad();
    };
    if url.len() > 2000 || url.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return bad();
    }
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    let hostport = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
    let raw_host = match hostport.strip_prefix('[') {
        Some(v6) => v6.split(']').next().unwrap_or_default(),
        None => hostport.rsplit_once(':').map_or(hostport, |(h, _)| h),
    };
    if raw_host.is_empty() {
        return bad();
    }
    if crate::webhooks::ends_in_number(raw_host) && raw_host.parse::<std::net::Ipv4Addr>().is_err() {
        return invalid("Write IP addresses as four numbers, like 192.0.2.10.");
    }
    let mut parsed = url::Url::parse(url).map_err(|_| Error::Invalid("Enter an http:// or https:// URL, like https://example.com/team/project.git.".into()))?;
    if !matches!(parsed.scheme(), "http" | "https") || parsed.host().is_none() {
        return bad();
    }
    let username = (!parsed.username().is_empty()).then(|| percent_decode(parsed.username())).flatten();
    let password = parsed.password().and_then(percent_decode);
    let _ = parsed.set_username("");
    let _ = parsed.set_password(None);
    let Some(host_str) = parsed.host_str() else { return bad() };
    let host = host_str.trim_start_matches('[').trim_end_matches(']').to_owned();
    let Some(port) = parsed.port_or_known_default() else { return bad() };
    Ok(MirrorUrl { url: parsed.into(), host, port, username, password })
}

impl Core {
    pub fn mirror_wakeup(&self) -> Arc<tokio::sync::Notify> {
        self.mirror_wakeup.clone()
    }

    pub fn push_wakeup(&self) -> Arc<tokio::sync::Notify> {
        self.push_wakeup.clone()
    }

    /// Creates a repository that mirrors `url`. Credentials can be in the
    /// URL or given separately; either way they're stored apart from it.
    #[allow(clippy::too_many_arguments)]
    pub async fn create_mirror(
        &self,
        owner: &User,
        name: &str,
        description: &str,
        is_private: bool,
        url: &str,
        username: &str,
        password: &str,
        interval_secs: i64,
    ) -> Result<Repo> {
        let parsed = parse_mirror_url(url)?;
        self.check_interval(interval_secs)?;
        self.check_storage(owner.id, 1).await?;
        let account = self.account_behind(owner.id).await?;
        self.check_mirror_host(&parsed, Some(account)).await?;
        let repo = self.create_repo(owner, name, description, is_private).await?;
        let username = parsed.username.clone().unwrap_or_else(|| username.trim().to_owned());
        let password = parsed.password.clone().unwrap_or_else(|| password.to_owned());
        sqlx::query(
            "INSERT INTO mirrors (repo_id, url, username, password, interval_secs, next_sync_at, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?6)",
        )
        .bind(repo.id)
        .bind(&parsed.url)
        .bind(username)
        .bind(self.seal(Purpose::Mirror, &password)?)
        .bind(interval_secs)
        .bind(now())
        .execute(&self.db)
        .await?;
        self.mirror_wakeup.notify_one();
        Ok(repo)
    }

    fn check_interval(&self, secs: i64) -> Result<()> {
        if MIRROR_INTERVALS.iter().any(|(s, _)| *s == secs) { Ok(()) } else { invalid("Choose how often to sync.") }
    }

    /// The addresses `url` may be fetched from (all of its host's, which
    /// must be public unless private addresses are allowed). If somebody
    /// waits for them it's for their `account`, which has one name looked up
    /// at a time.
    pub(crate) async fn check_mirror_host(&self, url: &MirrorUrl, account: Option<i64>) -> Result<Vec<IpAddr>> {
        let addrs: Vec<IpAddr> = match url.host.parse::<IpAddr>() {
            Ok(ip) => vec![ip],
            Err(_) => {
                let turn = match account {
                    Some(account) => Some(self.lookups.turn(account).await?),
                    None => None,
                };
                let found = tokio::time::timeout(LOOKUP_TIME, look_up(&url.host, url.port, turn)).await;
                found.ok().and_then(Result::ok).unwrap_or_default().iter().map(|a| a.ip()).collect()
            }
        };
        if addrs.is_empty() {
            return invalid(format!("{} can't be found.", url.host));
        }
        if !self.config.webhook_allow_private && addrs.iter().any(|ip| is_private_ip(*ip)) {
            return invalid("Mirrors can't fetch from private network addresses on this server.");
        }
        let outbound = self.config.outbound();
        if addrs.iter().any(|ip| !outbound.allows(*ip)) {
            return invalid("Mirrors can't reach that address on this server.");
        }
        Ok(addrs)
    }

    pub async fn mirror(&self, repo_id: i64) -> Result<Option<Mirror>> {
        Ok(sqlx::query_as(concat!(mirror_select!(), "WHERE repo_id = ?1")).bind(repo_id).fetch_optional(&self.db).await?)
    }

    pub async fn mirrors_by_repo_ids(&self, repo_ids: &[i64]) -> Result<std::collections::HashMap<i64, Mirror>> {
        if repo_ids.is_empty() {
            return Ok(std::collections::HashMap::new());
        }
        let rows: Vec<Mirror> =
            sqlx::query_as(concat!(mirror_select!(), "WHERE repo_id IN (SELECT value FROM json_each(?1))"))
                .bind(json_ids(repo_ids)?)
                .fetch_all(&self.db)
                .await?;
        Ok(rows.into_iter().map(|m| (m.repo_id, m)).collect())
    }

    pub async fn is_mirror(&self, repo_id: i64) -> Result<bool> {
        Ok(self.mirror(repo_id).await?.is_some())
    }

    /// Changes where and how often a mirror syncs. `password` `None` keeps
    /// the stored one unless the URL changed: with another one, whoever may
    /// change the mirror could read what else the password is good for.
    pub async fn update_mirror(&self, repo_id: i64, url: &str, username: &str, password: Option<&str>, interval_secs: i64) -> Result<()> {
        let parsed = parse_mirror_url(url)?;
        self.check_interval(interval_secs)?;
        self.check_mirror_host(&parsed, Some(self.account_of(repo_id).await?)).await?;
        let username = parsed.username.clone().unwrap_or_else(|| username.trim().to_owned());
        let password = parsed.password.as_deref().or(password);
        sqlx::query(
            "UPDATE mirrors SET url = ?2, username = ?3, interval_secs = ?5, next_sync_at = MIN(next_sync_at, ?6 + ?5),
                password = CASE WHEN ?4 IS NOT NULL THEN ?4 WHEN url = ?2 THEN password ELSE '' END
             WHERE repo_id = ?1",
        )
        .bind(repo_id)
        .bind(&parsed.url)
        .bind(username)
        .bind(password.map(|p| self.seal(Purpose::Mirror, p)).transpose()?)
        .bind(interval_secs)
        .bind(now())
        .execute(&self.db)
        .await?;
        Ok(())
    }

    /// Turns a mirror into an ordinary repository.
    pub async fn stop_mirroring(&self, repo_id: i64) -> Result<()> {
        sqlx::query("DELETE FROM mirrors WHERE repo_id = ?1").bind(repo_id).execute(&self.db).await?;
        // What a sync cut off by a restart left (no sync removes it now), or
        // one under way is fetching, which then fails.
        let path = self.config.repo_path(repo_id);
        if let Ok(Err(e)) = tokio::task::spawn_blocking(move || keel_git::remove_leftover_fetch(&path)).await {
            tracing::warn!(repo = repo_id, "removing what a sync fetched: {e}");
        }
        Ok(())
    }

    /// Asks the worker to sync a mirror now.
    pub async fn request_mirror_sync(&self, repo_id: i64) -> Result<()> {
        sqlx::query("UPDATE mirrors SET next_sync_at = ?2 WHERE repo_id = ?1")
            .bind(repo_id)
            .bind(now())
            .execute(&self.db)
            .await?;
        self.mirror_wakeup.notify_one();
        Ok(())
    }

    /// Claims the mirror most overdue for a sync, if any, except for the
    /// accounts `busy`: its repository, and which account it's for (see
    /// [`account!`]).
    pub async fn claim_mirror(&self, busy: &[i64]) -> Result<Option<(i64, i64)>> {
        Ok(sqlx::query_as(concat!(
            "UPDATE mirrors SET next_sync_at = ?1 + 3600
             WHERE repo_id = (
                 SELECT repo_id FROM mirrors m WHERE m.next_sync_at <= ?1 AND ",
            syncs!("?2"),
            "    ORDER BY m.next_sync_at LIMIT 1
             )
             RETURNING repo_id, ",
            account_of_repo!(),
        ))
        .bind(now())
        .bind(json_ids(busy)?)
        .fetch_optional(&self.db)
        .await?)
    }

    /// When the next mirror is due, except for the accounts `busy`.
    pub async fn next_mirror_due(&self, busy: &[i64]) -> Result<Option<i64>> {
        let (t,): (Option<i64>,) = sqlx::query_as(concat!("SELECT MIN(next_sync_at) FROM mirrors m WHERE ", syncs!("?1")))
            .bind(json_ids(busy)?)
            .fetch_one(&self.db)
            .await?;
        Ok(t)
    }

    /// Where a mirror fetches from, if it's still a mirror.
    pub async fn mirror_remote(&self, repo_id: i64) -> Result<Option<MirrorRemote>> {
        let row: Option<(String, String, String)> =
            sqlx::query_as("SELECT url, username, password FROM mirrors WHERE repo_id = ?1")
                .bind(repo_id)
                .fetch_optional(&self.db)
                .await?;
        row.map(|(url, username, password)| Ok(MirrorRemote { url, username, password: self.unseal(Purpose::Mirror, &password)? }))
            .transpose()
    }

    /// Fetches a mirror's branches and tags, then handles what changed
    /// like a push (webhooks, search, caches). Returns where it fetched from
    /// and the LFS files it needs and doesn't have; `None` if it isn't to be
    /// synced any more, or from somewhere else. Errors are for the mirror's
    /// page; a fetch that fails changes nothing, so the next sync brings (and
    /// handles) all of it.
    pub async fn fetch_mirror(&self, repo_id: i64) -> Result<Option<(MirrorRemote, Vec<(String, u64)>)>> {
        let Some(remote) = self.mirror_remote(repo_id).await? else { return Ok(None) };
        // Refused, keeping nothing, if it brings more than the owner may
        // still store.
        let room = self.reserve_growing(self.owner_of(repo_id).await?, 1).await?;
        let before = self.ref_snapshot(repo_id).await?;
        let (unknown,): (bool,) =
            sqlx::query_as("SELECT lfs_unknown FROM mirrors WHERE repo_id = ?1").bind(repo_id).fetch_one(&self.db).await?;
        let (core, runtime) = (self.clone(), tokio::runtime::Handle::current());
        // Whatever stops this once new commits are there, the next sync
        // must not take it that their files are known. And if it's no mirror
        // any more, what's in it now is its owner's work.
        let forget = move || {
            let forget = sqlx::query("UPDATE mirrors SET lfs_unknown = 1 WHERE repo_id = ?1").bind(repo_id).execute(&core.db);
            match runtime.block_on(forget) {
                Ok(done) if done.rows_affected() == 0 => Err(keel_git::Error::Other("it isn't a mirror any more".into())),
                done => done.map(drop).map_err(|e| keel_git::Error::Io(std::io::Error::other(e))),
            }
        };
        let (path, turns) = (self.config.repo_path(repo_id), self.remote_turns.clone());
        let fetch = move |r: &keel_git::Remote<'_>| {
            let (mut fits, started) = (fits(&room), Instant::now());
            let arrived = keel_git::mirror_fetch(&path, r, FETCH_LIMIT, |fetching| {
                match fetching {
                    Fetching::Arrived(bytes) if turns.slow(started.elapsed(), bytes) => {
                        return Err(keel_git::Error::Other("the server was slow, and other mirrors were waiting".into()));
                    }
                    Fetching::Arrived(_) => {}
                    Fetching::MovingIn => forget()?,
                }
                fits(fetching)
            })?;
            drop(fits);
            Ok((arrived, room))
        };
        let Some((arrived, room)) = self.with_remote(repo_id, &remote, Errand::Mirror, fetch).await? else { return Ok(None) };
        self.count_arrived(repo_id, Some(&room)).await;
        let after = self.ref_snapshot(repo_id).await?;
        let changes = keel_git::ref_changes(&before, &after);
        if !changes.is_empty() {
            self.after_push(repo_id, None, changes).await?;
        }
        let wanted = if !unknown {
            // The ones from before first, in their order (see
            // [`finish_mirror_sync`](Self::finish_mirror_sync)).
            let mut wanted = self.lfs_pending(repo_id).await?;
            let before: HashSet<LfsFile> = wanted.iter().cloned().collect();
            wanted.extend(arrived.into_iter().filter(|file| !before.contains(file)));
            wanted
        } else if before.is_empty() {
            // Its commits need all that's there, and looking at that is
            // faster.
            self.git(repo_id, |g| g.lfs_pointers_in_objects()).await?
        } else {
            let tips: Vec<_> = after.into_values().collect();
            self.git(repo_id, move |g| g.lfs_pointers_between(&[], &tips, LFS_SEARCH)).await?
        };
        let (_, missing) = self.lfs_stored(repo_id, wanted).await?;
        self.note_lfs_missing(repo_id, &missing).await?;
        Ok(Some((remote, missing)))
    }

    async fn lfs_pending(&self, repo_id: i64) -> Result<Vec<LfsFile>> {
        let (json,): (String,) = sqlx::query_as("SELECT lfs_pending FROM mirrors WHERE repo_id = ?1")
            .bind(repo_id)
            .fetch_one(&self.db)
            .await?;
        Ok(serde_json::from_str(&json).unwrap_or_default())
    }

    /// Notes that `missing` are all the LFS files that a mirror still needs.
    async fn note_lfs_missing(&self, repo_id: i64, missing: &[LfsFile]) -> Result<()> {
        let too_many = missing.len() > MAX_LFS_PENDING;
        let some = &missing[..missing.len().min(MAX_LFS_PENDING)];
        sqlx::query("UPDATE mirrors SET lfs_pending = ?2, lfs_unknown = ?3 WHERE repo_id = ?1")
            .bind(repo_id)
            .bind(serde_json::to_string(some).map_err(anyhow::Error::from)?)
            .bind(too_many)
            .execute(&self.db)
            .await?;
        Ok(())
    }

    /// Records a sync's outcome: an error, and unless that kept it from
    /// getting the commits, the LFS files still missing, in the order in
    /// which the next one should try to get them. If another one was asked
    /// for meanwhile, it's still due: what it's for may have come too late.
    pub async fn finish_mirror_sync(&self, repo_id: i64, lfs_missing: Option<&[(String, u64)]>, error: Option<String>) -> Result<()> {
        let (interval,): (i64,) = match sqlx::query_as("SELECT interval_secs FROM mirrors WHERE repo_id = ?1")
            .bind(repo_id)
            .fetch_optional(&self.db)
            .await?
        {
            Some(row) => row,
            None => {
                self.remove_files_if_gone(repo_id).await;
                return Ok(());
            }
        };
        if let Some(missing) = lfs_missing {
            self.note_lfs_missing(repo_id, missing).await?;
        }
        let now = now();
        let next = if error.is_some() { now + interval.min(RETRY_SECS) } else { now + interval };
        sqlx::query(
            "UPDATE mirrors SET next_sync_at = IIF(next_sync_at <= ?4, next_sync_at, ?2), last_error = ?3,
                synced_at = CASE WHEN ?5 THEN ?4 ELSE synced_at END
             WHERE repo_id = ?1",
        )
        .bind(repo_id)
        .bind(next)
        .bind(error.as_deref().map(short_error))
        .bind(now)
        .bind(lfs_missing.is_some())
        .execute(&self.db)
        .await?;
        self.metrics.mirror_run("pull", error.is_none());
        if let Some(e) = error {
            tracing::info!(repo = repo_id, "mirror sync: {e}");
        }
        Ok(())
    }

    /// Fetches and records the outcome, without LFS files (for tests and
    /// callers without an HTTP client).
    pub async fn sync_mirror(&self, repo_id: i64) -> Result<()> {
        match self.fetch_mirror(repo_id).await {
            Ok(Some((_, missing))) => self.finish_mirror_sync(repo_id, Some(&missing), None).await,
            Ok(None) => Ok(()),
            Err(Error::Invalid(e)) => self.finish_mirror_sync(repo_id, None, Some(e)).await,
            Err(e) => self.finish_mirror_sync(repo_id, None, Some(e.to_string())).await,
        }
    }

    /// Runs `f` (git, blocking) for the repository `repo_id` against a remote
    /// once it's its turn, after checking its host, pinned to a checked
    /// address. Errors are for people to read. `None` if by then, which can
    /// take a while, it isn't wanted any more.
    pub(crate) async fn with_remote<T: Send + 'static>(
        &self,
        repo_id: i64,
        remote: &MirrorRemote,
        errand: Errand,
        f: impl FnOnce(&keel_git::Remote<'_>) -> keel_git::Result<T> + Send + 'static,
    ) -> Result<Option<T>> {
        let parsed = parse_mirror_url(&remote.url)?;
        let _turn = self.remote_turns.wait(self.account_of(repo_id).await?, errand).await;
        if !self.still_wanted(repo_id, remote, errand).await? {
            return Ok(None);
        }
        let addrs = self.check_mirror_host(&parsed, None).await?;
        let (user, pass) = (remote.username.clone(), remote.password.clone());
        let (host, port) = (parsed.host.clone(), parsed.port);
        let url = parsed.url.clone();
        let result = tokio::task::spawn_blocking(move || {
            let r = keel_git::Remote {
                url: &url,
                auth: (!user.is_empty() || !pass.is_empty()).then_some((user.as_str(), pass.as_str())),
                // IP literals can't resolve to anything else.
                pin: host.parse::<std::net::IpAddr>().is_err().then_some((host.as_str(), port, addrs.as_slice())),
            };
            f(&r)
        })
        .await
        .map_err(anyhow::Error::from)?;
        result.map(Some).map_err(|e| Error::Invalid(e.to_string()))
    }

    /// Which [account] something is done for in the repository.
    pub(crate) async fn account_of(&self, repo_id: i64) -> Result<i64> {
        let sql = concat!("SELECT ", account!(), " FROM repositories r JOIN users u ON u.id = r.owner_id WHERE r.id = ?1");
        let account: Option<(i64,)> = sqlx::query_as(sql).bind(repo_id).fetch_optional(&self.db).await?;
        account.map(|(id,)| id).ok_or(Error::NotFound)
    }

    /// Whether what `remote` is needed for is still to be done, and there.
    async fn still_wanted(&self, repo_id: i64, remote: &MirrorRemote, errand: Errand) -> Result<bool> {
        let (sql, id, now) = match errand {
            Errand::Mirror => {
                let sql = concat!("SELECT EXISTS (SELECT 1 FROM mirrors m WHERE m.repo_id = ?1 AND ", syncs!("'[]'"), ")");
                (sql, repo_id, self.mirror_remote(repo_id).await?)
            }
            Errand::Push(id) => {
                let sql = concat!("SELECT EXISTS (SELECT 1 FROM push_mirrors m WHERE m.id = ?1 AND ", syncs!("'[]'"), ")");
                (sql, id, self.push_mirror_remote(id).await?)
            }
            Errand::Import => return Ok(self.import_goes_on(repo_id).await?.is_ok()),
        };
        let (runs,): (bool,) = sqlx::query_as(sql).bind(id).fetch_one(&self.db).await?;
        Ok(runs && now.as_ref() == Some(remote))
    }

    // -- Push mirrors -------------------------------------------------------

    pub async fn push_mirrors(&self, repo_id: i64) -> Result<Vec<PushMirror>> {
        Ok(sqlx::query_as(
            "SELECT id, repo_id, url, username, password != '' AS has_password, pending, next_attempt_at, attempts,
                pushed_at, last_error
             FROM push_mirrors WHERE repo_id = ?1 ORDER BY id",
        )
        .bind(repo_id)
        .fetch_all(&self.db)
        .await?)
    }

    /// Adds a remote that every change is pushed to (starting now).
    pub async fn add_push_mirror(&self, repo_id: i64, url: &str, username: &str, password: &str) -> Result<i64> {
        let parsed = parse_mirror_url(url)?;
        self.check_mirror_host(&parsed, Some(self.account_of(repo_id).await?)).await?;
        let username = parsed.username.clone().unwrap_or_else(|| username.trim().to_owned());
        let password = parsed.password.clone().unwrap_or_else(|| password.to_owned());
        let sealed = self.seal(Purpose::PushMirror, &password)?;
        let mut tx = self.write_tx().await?;
        let (count,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM push_mirrors WHERE repo_id = ?1")
            .bind(repo_id)
            .fetch_one(&mut *tx)
            .await?;
        if count >= MAX_PUSH_MIRRORS {
            return invalid(format!("A repository can push to at most {MAX_PUSH_MIRRORS} mirrors."));
        }
        let (id,): (i64,) = sqlx::query_as(
            "INSERT INTO push_mirrors (repo_id, url, username, password, next_attempt_at, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?5) RETURNING id",
        )
        .bind(repo_id)
        .bind(&parsed.url)
        .bind(username)
        .bind(sealed)
        .bind(now())
        .fetch_one(&mut *tx)
        .await?;
        tx.commit().await?;
        self.push_wakeup.notify_one();
        Ok(id)
    }

    pub async fn delete_push_mirror(&self, repo_id: i64, id: i64) -> Result<()> {
        sqlx::query("DELETE FROM push_mirrors WHERE repo_id = ?1 AND id = ?2").bind(repo_id).bind(id).execute(&self.db).await?;
        Ok(())
    }

    /// Asks for a push now (also resetting the backoff after failures).
    pub async fn request_push(&self, repo_id: i64, id: i64) -> Result<()> {
        sqlx::query("UPDATE push_mirrors SET pending = 1, next_attempt_at = ?3 WHERE repo_id = ?1 AND id = ?2")
            .bind(repo_id)
            .bind(id)
            .bind(now())
            .execute(&self.db)
            .await?;
        self.push_wakeup.notify_one();
        Ok(())
    }

    /// After refs changed: the repository's push mirrors have something to
    /// push. Ones backing off after failures keep their schedule.
    pub(crate) async fn push_mirrors_pending(&self, repo_id: i64) -> Result<()> {
        let done = sqlx::query("UPDATE push_mirrors SET pending = 1, next_attempt_at = ?2 WHERE repo_id = ?1 AND pending = 0")
            .bind(repo_id)
            .bind(now())
            .execute(&self.db)
            .await?;
        if done.rows_affected() > 0 {
            self.push_wakeup.notify_one();
        }
        Ok(())
    }

    /// When keel starts: whatever was being pushed when it stopped is pushed
    /// again.
    pub async fn resume_pushes(&self) -> Result<()> {
        sqlx::query(
            "UPDATE push_mirrors SET pending = 1, next_attempt_at = ?1
             WHERE pending = 0 AND COALESCE(pushed_at, 0) < next_attempt_at - ?2",
        )
        .bind(now())
        .bind(PUSH_SECS)
        .execute(&self.db)
        .await?;
        Ok(())
    }

    /// Claims the push mirror most overdue, if any, except for the accounts
    /// `busy`: its id, its repository, and which account it's for.
    pub async fn claim_push_mirror(&self, busy: &[i64]) -> Result<Option<(i64, i64, i64)>> {
        // Not pending while it runs, so changes meanwhile make it pending again.
        Ok(sqlx::query_as(concat!(
            "UPDATE push_mirrors SET pending = 0, next_attempt_at = ?1 + ?3
             WHERE id = (SELECT id FROM push_mirrors m WHERE m.pending = 1 AND m.next_attempt_at <= ?1 AND ",
            syncs!("?2"),
            "            ORDER BY m.next_attempt_at LIMIT 1)
             RETURNING id, repo_id, ",
            account_of_repo!(),
        ))
        .bind(now())
        .bind(json_ids(busy)?)
        .bind(PUSH_SECS)
        .fetch_optional(&self.db)
        .await?)
    }

    /// When the next push mirror is due, except for the accounts `busy`.
    pub async fn next_push_due(&self, busy: &[i64]) -> Result<Option<i64>> {
        let (t,): (Option<i64>,) =
            sqlx::query_as(concat!("SELECT MIN(next_attempt_at) FROM push_mirrors m WHERE m.pending = 1 AND ", syncs!("?1")))
                .bind(json_ids(busy)?)
                .fetch_one(&self.db)
                .await?;
        Ok(t)
    }

    pub async fn push_mirror_remote(&self, id: i64) -> Result<Option<MirrorRemote>> {
        let row: Option<(String, String, String)> = sqlx::query_as("SELECT url, username, password FROM push_mirrors WHERE id = ?1")
            .bind(id)
            .fetch_optional(&self.db)
            .await?;
        row.map(|(url, username, password)| {
            Ok(MirrorRemote { url, username, password: self.unseal(Purpose::PushMirror, &password)? })
        })
        .transpose()
    }

    /// What push mirror `id` at `remote` has to get before the commits: the
    /// LFS files that those it doesn't have point to, as far as they are
    /// stored here. Or if it's not known whether it has all the other ones,
    /// those of all commits; its server says which it lacks.
    pub async fn before_push(&self, id: i64, repo_id: i64, remote: &MirrorRemote) -> Result<ToPush> {
        let state: Option<(bool, bool)> = sqlx::query_as(
            "SELECT lfs_unknown, EXISTS (SELECT 1 FROM lfs_objects WHERE repo_id = ?2) FROM push_mirrors WHERE id = ?1",
        )
        .bind(id)
        .bind(repo_id)
        .fetch_optional(&self.db)
        .await?;
        let Some((all, true)) = state else { return Ok(ToPush { files: Vec::new(), refs: None }) };
        let ours = self.ref_snapshot(repo_id).await?;
        let (new, old): (Vec<_>, Vec<_>) = if all {
            (ours.values().copied().collect(), Vec::new())
        } else {
            let path = self.config.repo_path(repo_id);
            let theirs = self.with_remote(repo_id, remote, Errand::Push(id), move |r| keel_git::ls_remote(&path, r)).await?;
            let Some(theirs) = theirs else { return invalid(NOT_WANTED) };
            let new = ours.iter().filter(|(name, id)| theirs.get(*name) != Some(id)).map(|(_, id)| *id).collect();
            (new, theirs.into_values().collect())
        };
        let files = if new.is_empty() {
            Vec::new()
        } else {
            let pointers = self.git(repo_id, move |g| g.lfs_pointers_between(&old, &new, LFS_SEARCH)).await?;
            self.lfs_stored(repo_id, pointers).await?.0
        };
        Ok(ToPush { files, refs: Some(ours) })
    }

    /// Pushes branches and tags to push mirror `id`, which has got what
    /// they need, if `remote` is still where it is: it may have been removed
    /// or changed since that was read, as finding out what to upload and
    /// uploading it takes a while.
    pub async fn push_to_mirror(&self, id: i64, repo_id: i64, remote: &MirrorRemote, pushed: &ToPush) -> Result<()> {
        if !self.still_wanted(repo_id, remote, Errand::Push(id)).await? {
            return invalid(NOT_WANTED);
        }
        let unknown = async |unknown: bool| {
            sqlx::query("UPDATE push_mirrors SET lfs_unknown = ?2 WHERE id = ?1").bind(id).bind(unknown).execute(&self.db).await
        };
        if pushed.refs.is_some() {
            unknown(true).await?;
        }
        let path = self.config.repo_path(repo_id);
        let push = move |r: &keel_git::Remote<'_>| keel_git::mirror_push(&path, r, FETCH_LIMIT);
        let result = match self.with_remote(repo_id, remote, Errand::Push(id), push).await {
            Ok(None) => invalid(NOT_WANTED),
            done => done.map(drop),
        };
        // Unless others pushed here meanwhile, and it brought their commits
        // along, without their files.
        if let Some(refs) = &pushed.refs
            && self.ref_snapshot(repo_id).await? == *refs
        {
            unknown(false).await?;
        }
        result
    }

    /// Records a push's outcome; failures are retried with growing delays.
    pub async fn finish_push(&self, id: i64, error: Option<String>) -> Result<()> {
        let now = now();
        match &error {
            None => {
                sqlx::query("UPDATE push_mirrors SET attempts = 0, pushed_at = ?2, last_error = NULL WHERE id = ?1")
                    .bind(id)
                    .bind(now)
                    .execute(&self.db)
                    .await?;
            }
            Some(e) => {
                let (attempts,): (i64,) = sqlx::query_as("SELECT attempts FROM push_mirrors WHERE id = ?1")
                    .bind(id)
                    .fetch_optional(&self.db)
                    .await?
                    .unwrap_or((0,));
                let delay = PUSH_RETRY_SECS[(attempts as usize).min(PUSH_RETRY_SECS.len() - 1)];
                sqlx::query(
                    "UPDATE push_mirrors SET pending = 1, attempts = attempts + 1, next_attempt_at = ?2, last_error = ?3
                     WHERE id = ?1",
                )
                .bind(id)
                .bind(now + delay)
                .bind(short_error(e))
                .execute(&self.db)
                .await?;
                tracing::info!(push_mirror = id, "push mirror failed: {e}");
            }
        }
        self.metrics.mirror_run("push", error.is_none());
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn what_syncs_cut_off_left_is_removed() {
        let (core, _dir) = Core::for_tests().await;
        let ada = core.register("ada", "ada@example.com", "password1").await.unwrap();
        let [once, still] = [core.create_repo(&ada, "once", "", false).await.unwrap(), core.create_repo(&ada, "still", "", false).await.unwrap()];
        // What a sync that keel stopped in the middle of left.
        let left = |repo: &crate::Repo| core.repo_path(repo).join("incoming.git");
        for repo in [&once, &still] {
            std::fs::create_dir_all(left(repo).join("objects/pack")).unwrap();
            std::fs::write(left(repo).join("objects/pack/pack-1.pack"), "PACK").unwrap();
        }
        // No longer a mirror, it gets no sync that would remove it.
        core.stop_mirroring(once.id).await.unwrap();
        assert!(!left(&once).exists());
        // Nor would a mirror whose syncs stopped; keel removes it when it
        // next starts.
        let again = Core::open(crate::Config::clone(&core.config)).await.unwrap();
        assert!(!left(&still).exists());
        assert!(again.repo_path(&still).join("HEAD").is_file());
    }

    #[test]
    fn urls() {
        let u = parse_mirror_url("https://bob:s%40cret@git.example.com/team/x.git").unwrap();
        assert_eq!(u.url, "https://git.example.com/team/x.git");
        assert_eq!((u.username.as_deref(), u.password.as_deref()), (Some("bob"), Some("s@cret")));
        assert_eq!((u.host.as_str(), u.port), ("git.example.com", 443));
        let plus = parse_mirror_url("https://bob:tok+en%2B1@git.example.com:443/team/x.git").unwrap();
        assert_eq!(plus.url, "https://git.example.com/team/x.git");
        assert_eq!(plus.password.as_deref(), Some("tok+en+1"));
        let u = parse_mirror_url("http://[::1]:8080/x").unwrap();
        assert_eq!((u.host.as_str(), u.port, u.url.as_str()), ("::1", 8080, "http://[::1]:8080/x"));
        assert_eq!(parse_mirror_url("HTTPS://h:443/a").unwrap().url, "https://h/a");
        for bad in ["git@github.com:a/b.git", "file:///etc", "/srv/repo.git", "ssh://h/x", "https://", "https://h/a b"] {
            assert!(parse_mirror_url(bad).is_err(), "{bad}");
        }
    }

    #[tokio::test]
    async fn mirrors_of_disabled_accounts_stop() {
        let (core, _dir) = Core::for_tests().await;
        let ada = core.register("ada", "ada@example.com", "password1").await.unwrap();
        let bob = core.register("bob", "bob@example.com", "password1").await.unwrap();
        let [from, to] = [core.create_repo(&bob, "from", "", false).await.unwrap(), core.create_repo(&bob, "to", "", false).await.unwrap()];
        for (sql, repo) in [
            ("INSERT INTO mirrors (repo_id, url, interval_secs, next_sync_at, created_at) VALUES (?1, 'https://x/y', 3600, 5, 5)", &from),
            ("INSERT INTO push_mirrors (repo_id, url, pending, next_attempt_at, created_at) VALUES (?1, 'https://x/y', 1, 5, 5)", &to),
        ] {
            sqlx::query(sql).bind(repo.id).execute(&core.db).await.unwrap();
        }
        let due = async |busy: &[i64]| (core.next_mirror_due(busy).await.unwrap(), core.next_push_due(busy).await.unwrap());
        let claim = async |busy: &[i64]| {
            let push = core.claim_push_mirror(busy).await.unwrap().map(|(_, repo, owner)| (repo, owner));
            (core.claim_mirror(busy).await.unwrap(), push)
        };
        assert_eq!(due(&[]).await, (Some(5), Some(5)));
        core.set_disabled(&ada, &bob, true).await.unwrap();
        assert_eq!((due(&[]).await, claim(&[]).await), ((None, None), (None, None)));
        // They go on when it's enabled again, once nothing else is done for
        // Bob.
        core.set_disabled(&ada, &bob, false).await.unwrap();
        let busy = [ada.id, bob.id];
        assert_eq!((due(&busy).await, claim(&busy).await), ((None, None), (None, None)));
        assert_eq!(due(&[ada.id]).await, (Some(5), Some(5)));
        assert_eq!(claim(&[ada.id]).await, (Some((from.id, bob.id)), Some((to.id, bob.id))));
        assert_eq!(claim(&[]).await, (None, None));
    }

    #[tokio::test]
    async fn synced_again_if_asked_meanwhile() {
        let (core, _dir) = Core::for_tests().await;
        let ada = core.register("ada", "ada@example.com", "password1").await.unwrap();
        let repo = core.create_repo(&ada, "mirror", "", false).await.unwrap().id;
        sqlx::query("INSERT INTO mirrors (repo_id, url, interval_secs, next_sync_at, created_at) VALUES (?1, 'https://x/y', 3600, 5, 5)")
            .bind(repo)
            .execute(&core.db)
            .await
            .unwrap();
        let claimed = async || core.claim_mirror(&[]).await.unwrap().is_some();
        for (missing, error) in [(Some([].as_slice()), None), (None, Some("It can't be reached.".to_owned()))] {
            // What's asked for before a sync is done by it.
            core.request_mirror_sync(repo).await.unwrap();
            assert!(claimed().await && !claimed().await);
            core.finish_mirror_sync(repo, missing, error.clone()).await.unwrap();
            assert!(!claimed().await);
            // What's asked for while it runs may be about commits that came
            // too late for it.
            core.request_mirror_sync(repo).await.unwrap();
            assert!(claimed().await);
            core.request_mirror_sync(repo).await.unwrap();
            core.finish_mirror_sync(repo, missing, error.clone()).await.unwrap();
            assert_eq!(core.mirror(repo).await.unwrap().unwrap().last_error, error);
            assert!(claimed().await && !claimed().await);
            core.finish_mirror_sync(repo, missing, error).await.unwrap();
            assert!(!claimed().await);
        }
    }

    /// So do those of organizations whose owners all are.
    #[tokio::test]
    async fn mirrors_of_organizations_left_alone_stop() {
        let (core, _dir) = Core::for_tests().await;
        let ada = core.register("ada", "ada@example.com", "password1").await.unwrap();
        let bob = core.register("bob", "bob@example.com", "password1").await.unwrap();
        let eve = core.register("eve", "eve@example.com", "password1").await.unwrap();
        let org = core.create_org(&eve, "acme").await.unwrap();
        let [from, to, new] = ["from", "to", "new"];
        let mut ids = Vec::new();
        for name in [from, to, new] {
            ids.push(core.create_repo(&org, name, "", false).await.unwrap().id);
        }
        for (sql, id) in [
            ("INSERT INTO mirrors (repo_id, url, interval_secs, next_sync_at, created_at) VALUES (?1, 'https://x/y', 3600, 5, 5)", ids[0]),
            ("INSERT INTO push_mirrors (repo_id, url, pending, next_attempt_at, created_at) VALUES (?1, 'https://x/y', 1, 5, 5)", ids[1]),
            ("INSERT INTO imports (repo_id, service, url, api_url, created_at) VALUES (?1, 'gitea', 'https://x/y', 'https://x/y', 5)", ids[2]),
        ] {
            sqlx::query(sql).bind(id).execute(&core.db).await.unwrap();
        }
        let claim = async || {
            let [pull, push, import] = [core.claim_mirror(&[]).await, core.claim_push_mirror(&[]).await.map(|p| p.map(|(_, repo, by)| (repo, by))), core.claim_import(&[]).await];
            [pull.unwrap(), push.unwrap(), import.unwrap()].map(|claimed| claimed.map(|(repo, _)| repo))
        };
        core.set_disabled(&ada, &eve, true).await.unwrap();
        assert_eq!(claim().await, [None; 3]);
        // An administrator adds somebody else.
        core.set_org_member(&org, "bob", crate::OrgRole::Member).await.unwrap();
        assert_eq!(claim().await, [None; 3]);
        core.set_org_member(&org, "bob", crate::OrgRole::Owner).await.unwrap();
        assert_eq!(claim().await, [0, 1, 2].map(|i| Some(ids[i])));
        // An import that's running then ends at its next step.
        core.set_import_progress(ids[2], "Issues").await.unwrap();
        core.set_disabled(&ada, &bob, true).await.unwrap();
        let e = core.set_import_progress(ids[2], "Releases").await.unwrap_err().to_string();
        assert_eq!((e.as_str(), core.import(ids[2]).await.unwrap().unwrap().progress.as_str()), ("The account that owns the repository was disabled.", "Issues"));
    }

    #[tokio::test]
    async fn pushes_that_were_cut_off_are_started_again() {
        let (core, _dir) = Core::for_tests().await;
        let ada = core.register("ada", "ada@example.com", "password1").await.unwrap();
        let repo = core.create_repo(&ada, "engine", "", false).await.unwrap();
        let id = core.add_push_mirror(repo.id, "https://93.184.216.34/a.git", "", "").await.unwrap();
        let claim = async || core.claim_push_mirror(&[]).await.unwrap().map(|(id, ..)| id);
        assert_eq!((claim().await, claim().await), (Some(id), None));
        core.finish_push(id, None).await.unwrap();
        core.resume_pushes().await.unwrap();
        assert_eq!(claim().await, None, "it was done");
        core.request_push(repo.id, id).await.unwrap();
        assert_eq!(claim().await, Some(id));
        // keel stops, some time after the last push that worked.
        sqlx::query("UPDATE push_mirrors SET pushed_at = pushed_at - 10").execute(&core.db).await.unwrap();
        core.resume_pushes().await.unwrap();
        assert_eq!(claim().await, Some(id));
    }

    #[tokio::test]
    async fn mirrors_and_private_addresses() {
        let (core, _dir) = Core::for_tests().await;
        let ada = core.register("ada", "ada@example.com", "password1").await.unwrap();
        let err = core.create_mirror(&ada, "m", "", false, "http://127.0.0.1:9/x.git", "", "", 3600).await.unwrap_err();
        assert!(err.to_string().contains("private network"), "{err}");
        assert!(core.create_mirror(&ada, "m", "", false, "http://10.1.2.3/x", "", "", 3600).await.is_err());
        assert!(core.create_mirror(&ada, "m", "", false, "https://192.0.2.1/x", "", "", 5).await.is_err(), "interval");
        assert!(core.repo("ada", "m").await.unwrap().is_none(), "nothing created");
    }

    #[tokio::test]
    async fn a_new_url_clears_mirror_password_and_enforces_push_mirror_limit() {
        let (core, _dir) = Core::for_tests().await;
        let ada = core.register("ada", "ada@example.com", "password1").await.unwrap();
        let mirror = core
            .create_mirror(&ada, "mir", "", false, "https://93.184.216.34/org/a.git", "user", "secret1", 3600)
            .await
            .unwrap();

        // The password stays with the URL it was entered for, and isn't
        // sent anywhere else: to another repository on that server, say.
        let update = async |url, password| {
            core.update_mirror(mirror.id, url, "user2", password, 86_400).await.unwrap();
            core.mirror_remote(mirror.id).await.unwrap().unwrap().password
        };
        assert_eq!(update("https://93.184.216.34/org/a.git", None).await, "secret1");
        for url in ["https://93.184.216.34/org/b.git", "http://93.184.216.34/org/a.git", "https://93.184.216.35/org/a.git"] {
            assert_eq!(update("https://93.184.216.34/org/a.git", Some("secret1")).await, "secret1");
            assert_eq!(update(url, None).await, "", "{url}");
        }

        // Enforces MAX_PUSH_MIRRORS (10) per repository.
        let src = core.create_repo(&ada, "src", "", false).await.unwrap();
        for i in 0..MAX_PUSH_MIRRORS {
            core.add_push_mirror(src.id, &format!("https://93.184.216.34/p/{i}.git"), "u", "p")
                .await
                .unwrap();
        }
        assert!(
            core.add_push_mirror(src.id, "https://93.184.216.34/p/overflow.git", "u", "p")
                .await
                .is_err()
        );

        // One that's removed (or moved with new credentials) while keel
        // finds out what to push gets nothing any more.
        let id = core.push_mirrors(src.id).await.unwrap()[0].id;
        let remote = core.push_mirror_remote(id).await.unwrap().unwrap();
        let to_push = core.before_push(id, src.id, &remote).await.unwrap();
        core.delete_push_mirror(src.id, id).await.unwrap();
        let e = core.push_to_mirror(id, src.id, &remote, &to_push).await.unwrap_err();
        assert!(matches!(&e, Error::Invalid(m) if m == NOT_WANTED), "{e:?}");
    }

    /// Called with what a server is asked for, before it answers.
    type Asked = Arc<dyn Fn(&str) + Send + Sync>;

    /// Serves the repositories in `root` with `git http-backend` (git's
    /// smart HTTP), one request per connection. Returns the URL.
    fn serve(root: &std::path::Path, asked: Asked) -> String {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let root = root.to_owned();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let (root, asked) = (root.clone(), asked.clone());
                std::thread::spawn(move || respond(&root, stream, &*asked));
            }
        });
        url
    }

    fn respond(root: &std::path::Path, mut stream: std::net::TcpStream, asked: &dyn Fn(&str)) {
        use std::io::{BufRead, Read, Write};
        let mut reader = std::io::BufReader::new(stream.try_clone().unwrap());
        let mut request = String::new();
        reader.read_line(&mut request).unwrap();
        let mut words = request.split_whitespace();
        let (method, target) = (words.next().unwrap_or_default(), words.next().unwrap_or_default());
        let (path, query) = target.split_once('?').unwrap_or((target, ""));
        let mut headers = std::collections::HashMap::new();
        loop {
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            let Some((name, value)) = line.trim_end().split_once(':') else { break };
            headers.insert(name.to_ascii_lowercase(), value.trim().to_owned());
        }
        let header = |name: &str| headers.get(name).cloned().unwrap_or_default();
        if header("expect").eq_ignore_ascii_case("100-continue") {
            stream.write_all(b"HTTP/1.1 100 Continue\r\n\r\n").unwrap();
        }
        let mut body = vec![0; header("content-length").parse().unwrap_or(0)];
        reader.read_exact(&mut body).unwrap();
        asked(target);
        let mut cgi = std::process::Command::new("git")
            .arg("http-backend")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_PROJECT_ROOT", root)
            .env("GIT_HTTP_EXPORT_ALL", "1")
            .env("REQUEST_METHOD", method)
            .env("PATH_INFO", path)
            .env("QUERY_STRING", query)
            .env("CONTENT_TYPE", header("content-type"))
            .env("CONTENT_LENGTH", body.len().to_string())
            .env("HTTP_CONTENT_ENCODING", header("content-encoding"))
            .env("GIT_PROTOCOL", header("git-protocol"))
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        cgi.stdin.take().unwrap().write_all(&body).unwrap();
        let out = cgi.wait_with_output().unwrap().stdout;
        // CGI headers (with the status, if not 200), then the body.
        let end = out.windows(4).position(|w| w == b"\r\n\r\n").expect("CGI headers");
        let cgi_headers = String::from_utf8_lossy(&out[..end]);
        let status = cgi_headers.lines().find_map(|l| l.strip_prefix("Status: ")).unwrap_or("200 OK");
        let rest: String =
            cgi_headers.lines().filter(|l| !l.starts_with("Status: ")).map(|l| format!("{l}\r\n")).collect();
        stream.write_all(format!("HTTP/1.1 {status}\r\n{rest}Connection: close\r\n\r\n").as_bytes()).unwrap();
        stream.write_all(&out[end + 4..]).unwrap();
    }

    /// A repository on another server, `up.git` at `url`, and a working copy
    /// to push there from.
    struct Upstream {
        root: tempfile::TempDir,
        url: String,
    }

    impl Upstream {
        fn new() -> Self {
            Self::with(Arc::new(|_| ()))
        }

        fn with(asked: Asked) -> Self {
            let root = tempfile::tempdir().unwrap();
            std::fs::create_dir(root.path().join("work")).unwrap();
            let url = format!("{}/up.git", serve(root.path(), asked));
            let upstream = Self { root, url };
            upstream.git(&["init", "-q", "-b", "main"]);
            upstream.git(&["init", "-q", "--bare", "-b", "main", "../up.git"]);
            upstream.git(&["-C", "../up.git", "config", "http.receivepack", "true"]);
            upstream
        }

        fn git(&self, args: &[&str]) -> String {
            let out = std::process::Command::new("git")
                .args(args)
                .current_dir(self.root.path().join("work"))
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_AUTHOR_NAME", "Ada")
                .env("GIT_AUTHOR_EMAIL", "ada@example.com")
                .env("GIT_COMMITTER_NAME", "Ada")
                .env("GIT_COMMITTER_EMAIL", "ada@example.com")
                .output()
                .unwrap();
            assert!(out.status.success(), "{args:?}: {}", String::from_utf8_lossy(&out.stderr));
            String::from_utf8(out.stdout).unwrap().trim().to_owned()
        }

        fn write(&self, name: &str, text: &str) {
            std::fs::write(self.root.path().join("work").join(name), text).unwrap();
        }

        /// Commits everything and pushes it.
        fn publish(&self, message: &str) {
            self.git(&["add", "-A"]);
            self.git(&["commit", "-qm", message]);
            self.git(&["push", "-q", "--mirror", "../up.git"]);
        }

        /// A keel whose data is next to it.
        async fn core(&self, quota_bytes: Option<u64>) -> Core {
            let config = crate::Config {
                data_dir: self.root.path().join("data"),
                quota_bytes,
                webhook_allow_private: true,
                ..crate::Config::default()
            };
            Core::open(config).await.unwrap()
        }
    }

    /// The id of a Git LFS file whose content is `n` (it doesn't matter
    /// here), and a pointer to it.
    fn lfs_file(n: u32) -> (LfsFile, String) {
        let oid = format!("{n:0>64}");
        let pointer = format!("version https://git-lfs.github.com/spec/v1\noid sha256:{oid}\nsize {n}\n");
        ((oid, u64::from(n)), pointer)
    }

    /// Lets `repo` read `file`, which is stored.
    async fn store(core: &Core, repo_id: i64, file: &LfsFile) {
        let path = core.lfs_path(&file.0);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, "x").unwrap();
        core.lfs_link(repo_id, &file.0, file.1).await.unwrap();
    }

    #[tokio::test]
    async fn syncs_past_the_quota_change_nothing() {
        let up = Upstream::new();
        // Many small files, so the pack's index is about as large again,
        // and a Git LFS file.
        for i in 0..400 {
            up.write(&format!("f{i}.txt"), &format!("file {i}\n"));
        }
        let (file, pointer) = lfs_file(123);
        up.write("big.bin", &pointer);
        up.publish("files");
        let url = up.url.clone();
        let root = &up.root;
        // How much a fetch of it brings, indexes included.
        let probe = root.path().join("probe.git");
        keel_git::create_bare(&probe, "main").unwrap();
        let upstream = keel_git::Remote { url: &url, auth: None, pin: None };
        keel_git::mirror_fetch(&probe, &upstream, FETCH_LIMIT, |_| Ok(())).unwrap();
        let packs = std::fs::read_dir(probe.join("objects/pack")).unwrap().flatten();
        let fetched: u64 = packs.map(|f| f.metadata().unwrap().len()).sum();

        let core = up.core(Some(2 << 20)).await;
        core.register("ada", "ada@example.com", "password1").await.unwrap();
        let bob = core.register("bob", "bob@example.com", "password1").await.unwrap();
        let mirror = core.create_mirror(&bob, "m", "", false, &url, "", "", 3600).await.unwrap();
        let imported = core.create_repo(&bob, "imported", "", false).await.unwrap();
        sqlx::query("INSERT INTO imports (repo_id, service, url, api_url, status, created_at) VALUES (?1, 'gitea', '', '', 'running', 5)")
            .bind(imported.id)
            .execute(&core.db)
            .await
            .unwrap();
        // Bob has room for all of it but a byte: something else is on its
        // way.
        for id in [mirror.id, imported.id] {
            core.measure_repo(id).await.unwrap();
        }
        core.count_again();
        let room = core.storage_room(bob.id, u64::MAX).await.unwrap().unwrap();
        let other = core.reserve_storage(bob.id, room - (fetched - 1)).await.unwrap();
        let remote = MirrorRemote { url: url.clone(), username: String::new(), password: String::new() };
        // Refused, keeping nothing, so the next try is refused too (and the
        // mirror's page still says why).
        for _ in 0..2 {
            core.sync_mirror(mirror.id).await.unwrap();
            let error = core.mirror(mirror.id).await.unwrap().unwrap().last_error.unwrap_or_default();
            assert!(error.contains("larger than"), "{error}");
            assert!(core.ref_snapshot(mirror.id).await.unwrap().is_empty());
            assert!(core.import_git(imported.id, &remote, false).await.is_err());
            assert!(core.ref_snapshot(imported.id).await.unwrap().is_empty());
        }

        // With room, it arrives and is handled: the LFS file is wanted.
        drop(other);
        core.sync_mirror(mirror.id).await.unwrap();
        assert_eq!(core.mirror(mirror.id).await.unwrap().unwrap().last_error, None);
        assert_eq!(core.ref_snapshot(mirror.id).await.unwrap().len(), 1);
        assert_eq!(core.lfs_pending(mirror.id).await.unwrap(), std::slice::from_ref(&file));
        assert_eq!(core.import_git(imported.id, &remote, false).await.unwrap(), [file]);
        assert_eq!(core.ref_snapshot(imported.id).await.unwrap().len(), 1);
        // All of it counts, and nothing twice. (What came is measured again
        // in the background, where more files are made of it.)
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let used = core.storage_used(bob.id).await.unwrap();
            assert!(used > 2 * fetched, "{used}");
            core.count_again();
            let room = core.storage_room(bob.id, u64::MAX).await.unwrap();
            if room == Some((2 << 20) - used) {
                break;
            }
            assert!(Instant::now() < deadline, "{used} used, but there's room for {room:?}");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    #[tokio::test]
    async fn every_version_of_large_files_is_wanted() {
        let up = Upstream::new();
        let files: Vec<_> = (1..=9).map(lfs_file).collect();
        let wants = |numbers: &[usize]| numbers.iter().map(|n| files[n - 1].0.clone()).collect::<Vec<_>>();
        for n in 1..=3 {
            up.write("big.bin", &files[n - 1].1);
            up.publish("another version");
        }
        let core = up.core(None).await;
        let ada = core.register("ada", "ada@example.com", "password1").await.unwrap();
        let mirror = core.create_mirror(&ada, "m", "", false, &up.url, "", "", 3600).await.unwrap().id;
        let state = async || {
            let (unknown,): (bool,) =
                sqlx::query_as("SELECT lfs_unknown FROM mirrors WHERE repo_id = ?1").bind(mirror).fetch_one(&core.db).await.unwrap();
            let m = core.mirror(mirror).await.unwrap().unwrap();
            assert_eq!(m.lfs_missing as usize, core.lfs_pending(mirror).await.unwrap().len());
            (core.lfs_pending(mirror).await.unwrap(), unknown, m.last_error)
        };
        assert_eq!(state().await, (vec![], true, None));
        core.sync_mirror(mirror).await.unwrap();
        assert_eq!(state().await, (wants(&[1, 2, 3]), false, None));

        // Two more at once, one of which is gone again. What's stored isn't
        // wanted any more, and the rest still is.
        store(&core, mirror, &files[1].0).await;
        up.write("big.bin", &files[3].1);
        up.git(&["commit", "-qam", "one"]);
        up.write("big.bin", &files[4].1);
        up.publish("and the next");
        core.sync_mirror(mirror).await.unwrap();
        assert_eq!(state().await, (wants(&[1, 3, 4, 5]), false, None));

        // Syncs that fail don't change that.
        let up_git = up.root.path().join("up.git");
        std::fs::rename(&up_git, up_git.with_extension("gone")).unwrap();
        core.sync_mirror(mirror).await.unwrap();
        let (pending, unknown, error) = state().await;
        assert_eq!((pending, unknown, error.is_some()), (wants(&[1, 3, 4, 5]), false, true));
        std::fs::rename(up_git.with_extension("gone"), &up_git).unwrap();

        // keel stops once new commits are there, before their files are
        // noted: the next sync looks at all commits.
        up.write("big.bin", &files[5].1);
        up.publish("cut off");
        let (path, core2) = (core.config.repo_path(mirror), core.clone());
        let remote = core.mirror_remote(mirror).await.unwrap().unwrap();
        let fetch = move |r: &keel_git::Remote<'_>| keel_git::mirror_fetch(&path, r, FETCH_LIMIT, |_| Ok(()));
        core2.with_remote(mirror, &remote, Errand::Mirror, fetch).await.unwrap().unwrap();
        sqlx::query("UPDATE mirrors SET lfs_unknown = 1").execute(&core.db).await.unwrap();
        core.sync_mirror(mirror).await.unwrap();
        assert_eq!(state().await, (wants(&[1, 3, 4, 5, 6]), false, None));
    }

    #[tokio::test]
    async fn push_mirrors_get_every_version_first() {
        let up = Upstream::new();
        let files: Vec<_> = (1..=9).map(lfs_file).collect();
        let core = up.core(None).await;
        let ada = core.register("ada", "ada@example.com", "password1").await.unwrap();
        let repo = core.create_repo(&ada, "engine", "", false).await.unwrap().id;
        let commit = async |n: usize| {
            let pointer = files[n - 1].1.clone();
            let who = keel_git::Identity::new("ada", "ada@example.com");
            let commit = move |g: &keel_git::GitRepo| {
                g.commit_files("main", g.branch_tip("main"), &[("big.bin", Some(pointer.as_bytes()))], "big", &who)
            };
            core.git(repo, commit).await.unwrap();
        };
        let id = core.add_push_mirror(repo, &up.url, "", "").await.unwrap();
        let remote = core.push_mirror_remote(id).await.unwrap().unwrap();
        let before = async || {
            let to_push = core.before_push(id, repo, &remote).await.unwrap();
            let mut sizes: Vec<u64> = to_push.files.iter().map(|(_, size)| *size).collect();
            sizes.sort_unstable();
            (to_push, sizes)
        };
        for n in 1..=3 {
            commit(n).await;
        }
        assert_eq!(before().await.1, [0; 0], "none are stored");
        for n in [1, 2, 3, 5] {
            store(&core, repo, &files[n - 1].0).await;
        }
        let (to_push, sizes) = before().await;
        assert_eq!(sizes, [1, 2, 3]);
        core.push_to_mirror(id, repo, &remote, &to_push).await.unwrap();
        assert_eq!(before().await.1, [0; 0], "it has them");
        // Only what's new, as far as it's stored.
        commit(4).await;
        commit(5).await;
        let (to_push, sizes) = before().await;
        assert_eq!(sizes, [5]);
        // A push here, just before git pushes, takes its file's place in the
        // next push: which others it lacks isn't known then.
        store(&core, repo, &files[5].0).await;
        commit(6).await;
        core.push_to_mirror(id, repo, &remote, &to_push).await.unwrap();
        let (to_push, sizes) = before().await;
        assert_eq!(sizes, [1, 2, 3, 5, 6]);
        core.push_to_mirror(id, repo, &remote, &to_push).await.unwrap();
        assert_eq!(before().await.1, [0; 0]);
    }

    /// Somebody's own work in what was a mirror stays, whenever it stopped
    /// being one.
    #[tokio::test]
    async fn syncs_of_what_is_no_mirror_any_more() {
        // Holds back answers to requests for lists of branches, from the
        // `n`th on.
        let hold = Arc::new((AtomicUsize::new(usize::MAX), AtomicUsize::new(0)));
        let holding = hold.clone();
        let up = Upstream::with(Arc::new(move |target| {
            let (from, asked) = &*holding;
            if target.contains("info/refs") {
                let n = asked.fetch_add(1, Ordering::SeqCst) + 1;
                while n >= from.load(Ordering::SeqCst) {
                    std::thread::sleep(Duration::from_millis(5));
                }
            }
        }));
        up.write("a.txt", "a");
        up.publish("first");
        let core = up.core(None).await;
        let ada = core.register("ada", "ada@example.com", "password1").await.unwrap();
        let own_work = async |repo: i64| {
            let who = keel_git::Identity::new("ada", "ada@example.com");
            let commit = move |g: &keel_git::GitRepo| g.commit_files("main", g.branch_tip("main"), &[("own.txt", Some(b"own".as_slice()))], "own", &who);
            core.git(repo, commit).await.unwrap();
            core.ref_snapshot(repo).await.unwrap()
        };
        let mirror = async |name: &str| {
            let id = core.create_mirror(&ada, name, "", false, &up.url, "", "", 3600).await.unwrap().id;
            core.sync_mirror(id).await.unwrap();
            id
        };
        let sync = |repo: i64| {
            let core = core.clone();
            tokio::spawn(async move { core.fetch_mirror(repo).await.map(|synced| synced.is_some()) })
        };
        let [waits, runs, archived] = [mirror("waits").await, mirror("runs").await, mirror("archived").await];
        up.write("a.txt", "b");
        up.publish("second");

        // While it waits for its turn, because of something else of hers.
        let turn = core.remote_turns.wait(ada.id, Errand::Mirror).await;
        let (first, second) = (sync(waits), sync(archived));
        tokio::time::sleep(Duration::from_millis(300)).await;
        core.stop_mirroring(waits).await.unwrap();
        let theirs = own_work(waits).await;
        sqlx::query("UPDATE repositories SET archived_at = 5 WHERE id = ?1").bind(archived).execute(&core.db).await.unwrap();
        let before = core.ref_snapshot(archived).await.unwrap();
        drop(turn);
        assert!(!first.await.unwrap().unwrap() && !second.await.unwrap().unwrap());
        assert_eq!(core.ref_snapshot(waits).await.unwrap(), theirs);
        assert_eq!(core.ref_snapshot(archived).await.unwrap(), before);

        // When everything has arrived, before it moves in: git asks for the
        // default branch last.
        hold.1.store(0, Ordering::SeqCst);
        hold.0.store(2, Ordering::SeqCst);
        let last = sync(runs);
        while hold.1.load(Ordering::SeqCst) < 2 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        sqlx::query("DELETE FROM mirrors WHERE repo_id = ?1").bind(runs).execute(&core.db).await.unwrap();
        let theirs = own_work(runs).await;
        hold.0.store(usize::MAX, Ordering::SeqCst);
        let e = last.await.unwrap().unwrap_err().to_string();
        assert_eq!(e, "it isn't a mirror any more");
        assert_eq!(core.ref_snapshot(runs).await.unwrap(), theirs);
    }

    /// Nor does anything go to a push mirror that was removed while a push
    /// to it waited, or come into an import whose owner was disabled.
    #[tokio::test]
    async fn waiting_for_nothing() {
        let up = Upstream::new();
        up.write("a.txt", "a");
        up.publish("first");
        let core = up.core(None).await;
        let ada = core.register("ada", "ada@example.com", "password1").await.unwrap();
        let bob = core.register("bob", "bob@example.com", "password1").await.unwrap();
        let repo = core.create_repo(&bob, "engine", "", false).await.unwrap().id;
        let id = core.add_push_mirror(repo, &up.url, "", "").await.unwrap();
        let remote = core.push_mirror_remote(id).await.unwrap().unwrap();
        let imported = core.create_repo(&bob, "imported", "", false).await.unwrap().id;
        sqlx::query("INSERT INTO imports (repo_id, service, url, api_url, status, created_at) VALUES (?1, 'gitea', '', '', 'running', 5)")
            .bind(imported)
            .execute(&core.db)
            .await
            .unwrap();
        let turn = core.remote_turns.wait(bob.id, Errand::Mirror).await;
        let nothing = ToPush { files: Vec::new(), refs: None };
        let push = core.push_to_mirror(id, repo, &remote, &nothing);
        let import = core.import_git(imported, &remote, false);
        let meanwhile = async {
            tokio::time::sleep(Duration::from_millis(300)).await;
            core.delete_push_mirror(repo, id).await.unwrap();
            core.set_disabled(&ada, &bob, true).await.unwrap();
            drop(turn);
        };
        let (push, import, ()) = tokio::join!(push, import, meanwhile);
        assert_eq!(push.unwrap_err().to_string(), NOT_WANTED);
        assert_eq!(import.unwrap_err().to_string(), "The account that owns the repository was disabled.");
        // (Pushing nothing would have removed its branch.)
        assert!(up.git(&["ls-remote", "../up.git"]).contains("refs/heads/main"));
        assert!(core.ref_snapshot(imported).await.unwrap().is_empty());
        // Nor into an import that somebody pushed to before it began.
        core.set_disabled(&ada, &bob, false).await.unwrap();
        let who = keel_git::Identity::new("bob", "bob@example.com");
        core.git(imported, move |g| g.commit_files("main", None, &[("own.txt", Some(b"own".as_slice()))], "own", &who)).await.unwrap();
        let theirs = core.ref_snapshot(imported).await.unwrap();
        let e = core.import_git(imported, &remote, false).await.unwrap_err().to_string();
        assert!(e.starts_with("something was added here"), "{e}");
        assert_eq!(core.ref_snapshot(imported).await.unwrap(), theirs);
    }

    #[tokio::test]
    async fn syncs_bringing_a_submodule_are_handled() {
        let up = Upstream::new();
        up.write("a.txt", "a");
        up.publish("first");
        let core = up.core(None).await;
        let ada = core.register("ada", "ada@example.com", "password1").await.unwrap();
        let mirror = core.create_mirror(&ada, "m", "", false, &up.url, "", "", 3600).await.unwrap();
        core.sync_mirror(mirror.id).await.unwrap();
        let first = core.ref_snapshot(mirror.id).await.unwrap();

        // Upstream adds a submodule (whose commit the mirror never has) and
        // a Git LFS file in one commit.
        let (file, pointer) = lfs_file(9);
        up.write("big.bin", &pointer);
        up.git(&["add", "big.bin"]);
        up.git(&["update-index", "--add", "--cacheinfo", &format!("160000,{},sub", "1".repeat(40))]);
        up.git(&["commit", "-qm", "add a submodule"]);
        up.git(&["push", "-q", "--mirror", "../up.git"]);
        core.sync_mirror(mirror.id).await.unwrap();
        assert_eq!(core.mirror(mirror.id).await.unwrap().unwrap().last_error, None);
        assert_ne!(core.ref_snapshot(mirror.id).await.unwrap(), first);
        assert_eq!(core.lfs_pending(mirror.id).await.unwrap(), [file]);
    }
}
