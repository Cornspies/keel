//! Pull mirrors: repositories kept in sync with one hosted elsewhere, by a
//! background worker. Mirrors can't be pushed to, merged into or edited.
//!
//! Fetching from a URL that people enter is a way into the server's network,
//! so it gets the same protection as webhooks (see `webhooks.rs`): only
//! http(s), and unless private addresses are allowed, the host must resolve
//! to public addresses only. git is then pinned to the checked address and
//! may not follow redirects.

use std::net::IpAddr;
use std::sync::Arc;
use std::time::Duration;

use crate::secrets::Purpose;
use crate::{Core, Error, Repo, Result, User, invalid, is_private_ip, now};

/// How often a mirror can sync: (seconds, label).
pub const MIRROR_INTERVALS: &[(i64, &str)] =
    &[(3600, "every hour"), (4 * 3600, "every 4 hours"), (8 * 3600, "every 8 hours"), (86_400, "every day")];
pub(crate) const FETCH_LIMIT: Duration = Duration::from_secs(600);
const MAX_PUSH_MIRRORS: i64 = 10;
/// Delays before retrying a failed push.
const PUSH_RETRY_SECS: &[i64] = &[60, 300, 1800, 7200, 21_600];
/// After a failure, try again within this long at the latest.
const RETRY_SECS: i64 = 3600;

/// SQL for a mirror or push mirror `m` that runs: not while its repository
/// is archived, nor once the account that owns it is disabled.
macro_rules! syncs {
    () => {
        "EXISTS (SELECT 1 FROM repositories r JOIN users u ON u.id = r.owner_id
                 WHERE r.id = m.repo_id AND r.archived_at IS NULL AND u.disabled_at IS NULL)"
    };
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
    pub last_error: Option<String>,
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

pub(crate) fn origin_of(url: &str) -> Option<(String, String, u16)> {
    let parsed = url::Url::parse(url).ok()?;
    let host = parsed.host_str()?.to_ascii_lowercase();
    let port = parsed.port_or_known_default()?;
    Some((parsed.scheme().to_owned(), host, port))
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
        self.check_mirror_host(&parsed).await?;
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
    /// must be public unless private addresses are allowed).
    pub(crate) async fn check_mirror_host(&self, url: &MirrorUrl) -> Result<Vec<IpAddr>> {
        let addrs: Vec<IpAddr> = match url.host.parse::<IpAddr>() {
            Ok(ip) => vec![ip],
            Err(_) => tokio::net::lookup_host((url.host.as_str(), url.port))
                .await
                .map_err(|_| Error::Invalid(format!("{} can't be found.", url.host)))?
                .map(|a| a.ip())
                .collect(),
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
        Ok(sqlx::query_as(
            "SELECT repo_id, url, username, password != '' AS has_password, interval_secs, synced_at, next_sync_at,
                last_error
             FROM mirrors WHERE repo_id = ?1",
        )
        .bind(repo_id)
        .fetch_optional(&self.db)
        .await?)
    }

    pub async fn mirrors_by_repo_ids(&self, repo_ids: &[i64]) -> Result<std::collections::HashMap<i64, Mirror>> {
        if repo_ids.is_empty() {
            return Ok(std::collections::HashMap::new());
        }
        let rows: Vec<Mirror> = sqlx::query_as(
            "SELECT repo_id, url, username, password != '' AS has_password, interval_secs, synced_at, next_sync_at,
                last_error
             FROM mirrors WHERE repo_id IN (SELECT value FROM json_each(?1))",
        )
        .bind(serde_json::to_string(repo_ids).map_err(anyhow::Error::from)?)
        .fetch_all(&self.db)
        .await?;
        Ok(rows.into_iter().map(|m| (m.repo_id, m)).collect())
    }

    pub async fn is_mirror(&self, repo_id: i64) -> Result<bool> {
        Ok(self.mirror(repo_id).await?.is_some())
    }

    /// Changes where and how often a mirror syncs. `password` `None` keeps
    /// the stored one unless the URL's origin changed or downgraded.
    pub async fn update_mirror(&self, repo_id: i64, url: &str, username: &str, password: Option<&str>, interval_secs: i64) -> Result<()> {
        let parsed = parse_mirror_url(url)?;
        self.check_interval(interval_secs)?;
        self.check_mirror_host(&parsed).await?;
        let existing: Option<(String,)> = sqlx::query_as("SELECT url FROM mirrors WHERE repo_id = ?1")
            .bind(repo_id)
            .fetch_optional(&self.db)
            .await?;
        let origin_changed = existing
            .and_then(|(old_url,)| origin_of(&old_url))
            .is_none_or(|old| origin_of(&parsed.url).is_none_or(|new| old != new));
        let username = parsed.username.clone().unwrap_or_else(|| username.trim().to_owned());
        let effective_password = match parsed.password.as_deref().or(password) {
            Some(p) => Some(p),
            None if origin_changed => Some(""),
            None => None,
        };
        sqlx::query(
            "UPDATE mirrors SET url = ?2, username = ?3, password = COALESCE(?4, password), interval_secs = ?5,
                next_sync_at = MIN(next_sync_at, ?6 + ?5)
             WHERE repo_id = ?1",
        )
        .bind(repo_id)
        .bind(&parsed.url)
        .bind(username)
        .bind(effective_password.map(|p| self.seal(Purpose::Mirror, p)).transpose()?)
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

    /// Claims the mirror most overdue for a sync, if any.
    pub async fn claim_mirror(&self) -> Result<Option<i64>> {
        let now = now();
        let row: Option<(i64,)> = sqlx::query_as(concat!(
            "UPDATE mirrors SET next_sync_at = ?1 + 3600
             WHERE repo_id = (
                 SELECT repo_id FROM mirrors m WHERE m.next_sync_at <= ?1 AND ",
            syncs!(),
            "    ORDER BY m.next_sync_at LIMIT 1
             )
             RETURNING repo_id",
        ))
        .bind(now)
        .fetch_optional(&self.db)
        .await?;
        Ok(row.map(|(id,)| id))
    }

    /// When the next mirror is due.
    pub async fn next_mirror_due(&self) -> Result<Option<i64>> {
        let (t,): (Option<i64>,) = sqlx::query_as(concat!("SELECT MIN(next_sync_at) FROM mirrors m WHERE ", syncs!()))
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
    /// and the LFS files it needs (those the new commits point to, and
    /// earlier ones still missing); `None` if it isn't a mirror (any more).
    /// Errors are for the mirror's page; a fetch that fails changes nothing,
    /// so the next sync brings (and handles) all of it.
    pub async fn fetch_mirror(&self, repo_id: i64) -> Result<Option<(MirrorRemote, Vec<(String, u64)>)>> {
        let Some(remote) = self.mirror_remote(repo_id).await? else { return Ok(None) };
        self.check_repo_storage(repo_id, 1).await?;
        // Refused, keeping nothing, if it brings more than the owner may
        // still store.
        let room = self.repo_storage_room(repo_id).await?;
        let before = self.ref_snapshot(repo_id).await?;
        let path = self.config.repo_path(repo_id);
        self.with_remote(&remote, move |r| keel_git::mirror_fetch(&path, r, FETCH_LIMIT, room)).await?;
        let changes = keel_git::ref_changes(&before, &self.ref_snapshot(repo_id).await?);
        let mut wanted = self.lfs_pending(repo_id).await?;
        if !changes.is_empty() {
            // The refs moved: handle the push even if the LFS scan fails.
            let new: Vec<_> = changes.iter().filter_map(|c| Some((c.old, c.new?))).collect();
            let pointers = self.git(repo_id, move |g| g.lfs_pointers(&new)).await;
            self.after_push(repo_id, None, changes).await?;
            wanted.extend(pointers?);
        }
        wanted.sort();
        wanted.dedup();
        let mut missing = Vec::new();
        for (oid, size) in wanted {
            if self.lfs_object(repo_id, &oid).await?.is_none() {
                missing.push((oid, size));
            }
        }
        Ok(Some((remote, missing)))
    }

    async fn lfs_pending(&self, repo_id: i64) -> Result<Vec<(String, u64)>> {
        let (json,): (String,) = sqlx::query_as("SELECT lfs_pending FROM mirrors WHERE repo_id = ?1")
            .bind(repo_id)
            .fetch_one(&self.db)
            .await?;
        Ok(serde_json::from_str(&json).unwrap_or_default())
    }

    /// Records a sync's outcome: LFS files still missing (`None`: as
    /// before), and an error.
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
        let now = now();
        let next = if error.is_some() { now + interval.min(RETRY_SECS) } else { now + interval };
        sqlx::query(
            "UPDATE mirrors SET next_sync_at = ?2, last_error = ?3, lfs_pending = COALESCE(?5, lfs_pending),
                synced_at = CASE WHEN ?3 IS NULL THEN ?4 ELSE synced_at END
             WHERE repo_id = ?1",
        )
        .bind(repo_id)
        .bind(next)
        .bind(&error)
        .bind(now)
        .bind(match lfs_missing {
            Some(m) => Some(serde_json::to_string(m).map_err(anyhow::Error::from)?),
            None => None,
        })
        .execute(&self.db)
        .await?;
        self.metrics.mirror_run("pull", error.is_none());
        if let Some(e) = error {
            tracing::info!(repo = repo_id, "mirror sync failed: {e}");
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

    /// Runs `f` (git, blocking) against a remote after checking its host,
    /// pinned to a checked address. Errors are for people to read.
    pub(crate) async fn with_remote<T: Send + 'static>(
        &self,
        remote: &MirrorRemote,
        f: impl FnOnce(&keel_git::Remote<'_>) -> keel_git::Result<T> + Send + 'static,
    ) -> Result<T> {
        let parsed = parse_mirror_url(&remote.url)?;
        let addrs = self.check_mirror_host(&parsed).await?;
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
        result.map_err(|e| Error::Invalid(e.to_string()))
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
        self.check_mirror_host(&parsed).await?;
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
        self.mirror_wakeup.notify_one();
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
        self.mirror_wakeup.notify_one();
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
            self.mirror_wakeup.notify_one();
        }
        Ok(())
    }

    /// Claims the push mirror most overdue, if any: (id, repository).
    pub async fn claim_push_mirror(&self) -> Result<Option<(i64, i64)>> {
        let now = now();
        // Not pending while it runs, so changes meanwhile make it pending again.
        Ok(sqlx::query_as(concat!(
            "UPDATE push_mirrors SET pending = 0, next_attempt_at = ?1 + 1800
             WHERE id = (SELECT id FROM push_mirrors m WHERE m.pending = 1 AND m.next_attempt_at <= ?1 AND ",
            syncs!(),
            "            ORDER BY m.next_attempt_at LIMIT 1)
             RETURNING id, repo_id",
        ))
        .bind(now)
        .fetch_optional(&self.db)
        .await?)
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

    /// The LFS files to upload before pushing: those that commits the
    /// remote doesn't have point to, and that are stored here.
    pub async fn lfs_files_to_push(&self, repo_id: i64, remote: &MirrorRemote) -> Result<Vec<(String, u64)>> {
        let path = self.config.repo_path(repo_id);
        let theirs = self.with_remote(remote, move |r| keel_git::ls_remote(&path, r)).await?;
        let ours = self.ref_snapshot(repo_id).await?;
        let changes: Vec<_> = ours
            .iter()
            .filter(|(name, id)| theirs.get(*name) != Some(id))
            .map(|(name, id)| (theirs.get(name).copied(), *id))
            .collect();
        if changes.is_empty() {
            return Ok(Vec::new());
        }
        let pointers = self.git(repo_id, move |g| g.lfs_pointers(&changes)).await?;
        let mut out = Vec::new();
        for (oid, size) in pointers {
            if self.lfs_object(repo_id, &oid).await?.is_some() {
                out.push((oid, size));
            }
        }
        Ok(out)
    }

    /// Pushes branches and tags to push mirror `id`, if `remote` is still
    /// where it is: it may have been removed or changed since that was read,
    /// as finding out what to upload and uploading it takes a while.
    pub async fn push_to_mirror(&self, id: i64, repo_id: i64, remote: &MirrorRemote) -> Result<()> {
        if self.push_mirror_remote(id).await?.as_ref() != Some(remote) {
            return invalid("The mirror was removed or changed meanwhile.");
        }
        let path = self.config.repo_path(repo_id);
        self.with_remote(remote, move |r| keel_git::mirror_push(&path, r, FETCH_LIMIT)).await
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
                .bind(e)
                .execute(&self.db)
                .await?;
                tracing::info!(push_mirror = id, "push mirror failed: {e}");
            }
        }
        self.metrics.mirror_run("push", error.is_none());
        Ok(())
    }

    /// When the next pull or push mirror is due.
    pub async fn next_mirror_work(&self) -> Result<Option<i64>> {
        let (t,): (Option<i64>,) = sqlx::query_as(concat!(
            "SELECT MIN(t) FROM (SELECT MIN(m.next_sync_at) AS t FROM mirrors m WHERE ",
            syncs!(),
            " UNION ALL SELECT MIN(m.next_attempt_at) FROM push_mirrors m WHERE m.pending = 1 AND ",
            syncs!(),
            ")",
        ))
        .fetch_one(&self.db)
        .await?;
        Ok(t)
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
        assert_eq!((core.next_mirror_due().await.unwrap(), core.next_mirror_work().await.unwrap()), (Some(5), Some(5)));
        core.set_disabled(&ada, &bob, true).await.unwrap();
        assert_eq!((core.next_mirror_due().await.unwrap(), core.next_mirror_work().await.unwrap()), (None, None));
        assert_eq!((core.claim_mirror().await.unwrap(), core.claim_push_mirror().await.unwrap()), (None, None));
        // They go on when it's enabled again.
        core.set_disabled(&ada, &bob, false).await.unwrap();
        assert_eq!(core.next_mirror_work().await.unwrap(), Some(5));
        assert_eq!(core.claim_mirror().await.unwrap(), Some(from.id));
        assert_eq!(core.claim_push_mirror().await.unwrap().map(|(_, repo)| repo), Some(to.id));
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
    async fn origin_change_clears_mirror_password_and_enforces_push_mirror_limit() {
        let (core, _dir) = Core::for_tests().await;
        let ada = core.register("ada", "ada@example.com", "password1").await.unwrap();
        let mirror = core
            .create_mirror(&ada, "mir", "", false, "https://93.184.216.34/org/a.git", "user", "secret1", 3600)
            .await
            .unwrap();

        // Same origin with password = None preserves credentials.
        core.update_mirror(mirror.id, "https://93.184.216.34/org/b.git", "user", None, 3600)
            .await
            .unwrap();
        assert_eq!(core.mirror_remote(mirror.id).await.unwrap().unwrap().password, "secret1");

        // Downgrading https -> http with password = None clears the stored password.
        core.update_mirror(mirror.id, "http://93.184.216.34/org/b.git", "user", None, 3600)
            .await
            .unwrap();
        assert_eq!(core.mirror_remote(mirror.id).await.unwrap().unwrap().password, "");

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
        core.delete_push_mirror(src.id, id).await.unwrap();
        let e = core.push_to_mirror(id, src.id, &remote).await.unwrap_err();
        assert!(matches!(&e, Error::Invalid(m) if m.contains("was removed or changed")), "{e:?}");
    }

    /// Serves the repositories in `root` with `git http-backend` (git's
    /// smart HTTP), one request per connection. Returns the URL.
    fn serve(root: &std::path::Path) -> String {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let root = root.to_owned();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let root = root.clone();
                std::thread::spawn(move || respond(&root, stream));
            }
        });
        url
    }

    fn respond(root: &std::path::Path, mut stream: std::net::TcpStream) {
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

    #[tokio::test]
    async fn syncs_past_the_quota_change_nothing() {
        let root = tempfile::tempdir().unwrap();
        let work = root.path().join("work");
        std::fs::create_dir(&work).unwrap();
        let git = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .args(args)
                .current_dir(&work)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_AUTHOR_NAME", "Ada")
                .env("GIT_AUTHOR_EMAIL", "ada@example.com")
                .env("GIT_COMMITTER_NAME", "Ada")
                .env("GIT_COMMITTER_EMAIL", "ada@example.com")
                .output()
                .unwrap();
            assert!(out.status.success(), "{args:?}: {}", String::from_utf8_lossy(&out.stderr));
        };
        // Many small files, so the pack's index is about as large again,
        // and a Git LFS file.
        git(&["init", "-q", "-b", "main"]);
        for i in 0..400 {
            std::fs::write(work.join(format!("f{i}.txt")), format!("file {i}\n")).unwrap();
        }
        let oid = "a".repeat(64);
        let pointer = format!("version https://git-lfs.github.com/spec/v1\noid sha256:{oid}\nsize 123\n");
        std::fs::write(work.join("big.bin"), pointer).unwrap();
        git(&["add", "-A"]);
        git(&["commit", "-qm", "files"]);
        git(&["clone", "-q", "--bare", ".", root.path().join("up.git").to_str().unwrap()]);
        let url = format!("{}/up.git", serve(root.path()));
        // How much a fetch of it brings, indexes included.
        let probe = root.path().join("probe.git");
        keel_git::create_bare(&probe, "main").unwrap();
        let upstream = keel_git::Remote { url: &url, auth: None, pin: None };
        keel_git::mirror_fetch(&probe, &upstream, FETCH_LIMIT, None).unwrap();
        let packs = std::fs::read_dir(probe.join("objects/pack")).unwrap().flatten();
        let fetched: u64 = packs.map(|f| f.metadata().unwrap().len()).sum();

        let config = crate::Config {
            data_dir: root.path().join("data"),
            quota_bytes: Some(1 << 20),
            webhook_allow_private: true,
            ..crate::Config::default()
        };
        let core = Core::open(config).await.unwrap();
        core.register("ada", "ada@example.com", "password1").await.unwrap();
        let bob = core.register("bob", "bob@example.com", "password1").await.unwrap();
        // Bob has room for all of it but a byte.
        let filler = core.create_repo(&bob, "filler", "", false).await.unwrap();
        core.lfs_link(filler.id, &"f".repeat(64), (1 << 20) - (fetched - 1)).await.unwrap();
        let mirror = core.create_mirror(&bob, "m", "", false, &url, "", "", 3600).await.unwrap();
        let imported = core.create_repo(&bob, "imported", "", false).await.unwrap();
        let remote = MirrorRemote { url: url.clone(), username: String::new(), password: String::new() };
        // Refused, keeping nothing, so the next try is refused too (and the
        // mirror's page still says why).
        for _ in 0..2 {
            core.sync_mirror(mirror.id).await.unwrap();
            let error = core.mirror(mirror.id).await.unwrap().unwrap().last_error.unwrap_or_default();
            assert!(error.contains("larger than"), "{error}");
            assert!(core.ref_snapshot(mirror.id).await.unwrap().is_empty());
            assert!(core.import_git(imported.id, &remote).await.is_err());
            assert!(core.ref_snapshot(imported.id).await.unwrap().is_empty());
        }

        // With room, it arrives and is handled: the LFS file is wanted.
        core.delete_repo(&filler).await.unwrap();
        core.sync_mirror(mirror.id).await.unwrap();
        assert_eq!(core.mirror(mirror.id).await.unwrap().unwrap().last_error, None);
        assert_eq!(core.ref_snapshot(mirror.id).await.unwrap().len(), 1);
        assert_eq!(core.lfs_pending(mirror.id).await.unwrap(), [(oid.clone(), 123)]);
        assert_eq!(core.import_git(imported.id, &remote).await.unwrap(), [(oid, 123)]);
        assert_eq!(core.ref_snapshot(imported.id).await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn syncs_bringing_a_submodule_are_handled() {
        let root = tempfile::tempdir().unwrap();
        let work = root.path().join("work");
        std::fs::create_dir(&work).unwrap();
        let up = root.path().join("up.git");
        let git = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .args(args)
                .current_dir(&work)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_AUTHOR_NAME", "Ada")
                .env("GIT_AUTHOR_EMAIL", "ada@example.com")
                .env("GIT_COMMITTER_NAME", "Ada")
                .env("GIT_COMMITTER_EMAIL", "ada@example.com")
                .output()
                .unwrap();
            assert!(out.status.success(), "{args:?}: {}", String::from_utf8_lossy(&out.stderr));
        };
        git(&["init", "-q", "-b", "main"]);
        std::fs::write(work.join("a.txt"), "a").unwrap();
        git(&["add", "-A"]);
        git(&["commit", "-qm", "first"]);
        git(&["init", "-q", "--bare", "-b", "main", up.to_str().unwrap()]);
        git(&["push", "-q", "--mirror", up.to_str().unwrap()]);
        let url = format!("{}/up.git", serve(root.path()));
        let config = crate::Config {
            data_dir: root.path().join("data"),
            webhook_allow_private: true,
            ..crate::Config::default()
        };
        let core = Core::open(config).await.unwrap();
        let ada = core.register("ada", "ada@example.com", "password1").await.unwrap();
        let mirror = core.create_mirror(&ada, "m", "", false, &url, "", "", 3600).await.unwrap();
        core.sync_mirror(mirror.id).await.unwrap();
        let first = core.ref_snapshot(mirror.id).await.unwrap();

        // Upstream adds a submodule (whose commit the mirror never has) and
        // a Git LFS file in one commit.
        let oid = "d".repeat(64);
        let pointer = format!("version https://git-lfs.github.com/spec/v1\noid sha256:{oid}\nsize 9\n");
        std::fs::write(work.join("big.bin"), pointer).unwrap();
        git(&["add", "big.bin"]);
        git(&["update-index", "--add", "--cacheinfo", &format!("160000,{},sub", "1".repeat(40))]);
        git(&["commit", "-qm", "add a submodule"]);
        git(&["push", "-q", "--mirror", up.to_str().unwrap()]);
        core.sync_mirror(mirror.id).await.unwrap();
        assert_eq!(core.mirror(mirror.id).await.unwrap().unwrap().last_error, None);
        assert_ne!(core.ref_snapshot(mirror.id).await.unwrap(), first);
        assert_eq!(core.lfs_pending(mirror.id).await.unwrap(), [(oid, 9)]);
    }
}
