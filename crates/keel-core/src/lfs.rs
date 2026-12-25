//! Git LFS storage: large files kept outside the repositories, under
//! `data/lfs/<aa>/<bb>/<sha256>`, once however many repositories use them.
//! Which repository may read which object is recorded in `lfs_objects`.
//!
//! LFS clients get short-lived tokens (for object transfers, and over SSH
//! from `git-lfs-authenticate`), signed with a server secret rather than
//! stored.

use std::path::PathBuf;
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;

use crate::{Core, Error, Pusher, Repo, Reservation, Result, User, file_bytes, invalid, now, sign};

/// A stored file: its id (the SHA-256 of its content) and its size.
pub(crate) type LfsFile = (String, u64);

/// A file locked with `git lfs lock`.
#[derive(Clone, Debug, PartialEq, Eq, sqlx::FromRow)]
pub struct LfsLock {
    pub id: i64,
    pub path: String,
    pub ref_name: String,
    pub owner_id: i64,
    pub owner: String,
    pub created_at: i64,
}

macro_rules! lock_select {
    () => {
        "SELECT l.id, l.path, l.ref_name, l.owner_id, u.username AS owner, l.created_at
         FROM lfs_locks l JOIN users u ON u.id = l.owner_id "
    };
}

/// Most files that can be locked in a repository.
const MAX_LOCKS: i64 = 10_000;

/// How long, in seconds, stored files are kept that no repository has (see
/// [`Core::prune_lfs`]).
const UNKNOWN_KEPT: i64 = 14 * 86_400;

/// How long looking for the files that some commits point to may take.
pub(crate) const LFS_SEARCH: Duration = Duration::from_secs(600);
/// And while somebody waits for their pull request to be merged.
const MERGE_SEARCH: Duration = Duration::from_secs(120);

/// How long LFS tokens are valid.
pub const LFS_TOKEN_SECS: i64 = 3600;

/// What an LFS token gives.
#[derive(Debug)]
pub struct LfsAccess {
    /// Whose access it is; `None` for a deploy key.
    pub user: Option<User>,
    /// Whether it allows uploads.
    pub write: bool,
    pub expires_at: i64,
}

/// Whether `oid` is a SHA-256 in lowercase hex, as LFS uses.
pub fn valid_oid(oid: &str) -> bool {
    oid.len() == 64 && oid.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// The object a Git LFS pointer file refers to: (oid, size).
pub fn parse_pointer(data: &[u8]) -> Option<(String, u64)> {
    keel_git::parse_lfs_pointer(data)
}

impl Core {
    /// Where an object is stored.
    pub fn lfs_path(&self, oid: &str) -> PathBuf {
        // Callers check (`valid_oid`, `parse_lfs_pointer`).
        debug_assert!(valid_oid(oid), "{oid}");
        self.config.data_dir.join("lfs").join(&oid[..2]).join(&oid[2..4]).join(oid)
    }

    /// Where uploads are written before they're checked.
    pub fn lfs_tmp_dir(&self) -> PathBuf {
        self.config.data_dir.join("lfs").join("tmp")
    }

    /// The size of an object `repo` may read, if it may and it's stored.
    pub async fn lfs_object(&self, repo_id: i64, oid: &str) -> Result<Option<u64>> {
        let row: Option<(i64,)> = sqlx::query_as("SELECT size FROM lfs_objects WHERE repo_id = ?1 AND oid = ?2")
            .bind(repo_id)
            .bind(oid)
            .fetch_optional(&self.db)
            .await?;
        Ok(row.map(|(s,)| s as u64).filter(|_| self.lfs_path(oid).is_file()))
    }

    /// Of `files` (id and size), those that `repo_id` may read and that are
    /// stored, and the others.
    pub(crate) async fn lfs_stored(&self, repo_id: i64, files: Vec<LfsFile>) -> Result<(Vec<LfsFile>, Vec<LfsFile>)> {
        let mut listed = std::collections::HashSet::new();
        for some in files.chunks(10_000) {
            let oids: Vec<&str> = some.iter().map(|(oid, _)| oid.as_str()).collect();
            let found: Vec<(String,)> = sqlx::query_as(
                "SELECT oid FROM lfs_objects WHERE repo_id = ?1 AND oid IN (SELECT value FROM json_each(?2))",
            )
            .bind(repo_id)
            .bind(serde_json::to_string(&oids).map_err(anyhow::Error::from)?)
            .fetch_all(&self.db)
            .await?;
            listed.extend(found.into_iter().map(|(oid,)| oid));
        }
        let core = self.clone();
        let look = move || files.into_iter().partition(|(oid, _)| listed.contains(oid) && core.lfs_path(oid).is_file());
        Ok(tokio::task::spawn_blocking(look).await.map_err(anyhow::Error::from)?)
    }

    /// Moves a file, whose SHA-256 the caller checked is `oid`, into the
    /// store and lets `repo_id` read it. `room` was reserved for it (its
    /// [`file_bytes`]).
    pub async fn lfs_store(&self, repo_id: i64, tmp: &std::path::Path, oid: &str, size: u64, room: Reservation) -> Result<()> {
        let room = self.for_owner_now(repo_id, room, file_bytes(size)).await?;
        let storing = self.lfs_gc.read().await;
        let path = self.lfs_path(oid);
        if let Some(parent) = path.parent() {
            tokio::fs::create_dir_all(parent).await.map_err(anyhow::Error::from)?;
        }
        let mut tx = self.write_tx().await?;
        // Files count once, however many of the owner's repositories have
        // them.
        let (exists, counted): (bool, bool) = sqlx::query_as(
            "SELECT EXISTS (SELECT 1 FROM repositories WHERE id = ?1),
                    EXISTS (SELECT 1 FROM lfs_objects l JOIN repositories r ON r.id = l.repo_id
                            WHERE r.owner_id = (SELECT owner_id FROM repositories WHERE id = ?1) AND l.oid = ?2)",
        )
        .bind(repo_id)
        .bind(oid)
        .fetch_one(&mut *tx)
        .await?;
        if !exists {
            // Deleted while the file was being sent. Nobody would have it,
            // so it doesn't get into the store at all.
            return Err(Error::NotFound);
        }
        sqlx::query("INSERT OR IGNORE INTO lfs_objects (repo_id, oid, size, created_at) VALUES (?1, ?2, ?3, ?4)")
            .bind(repo_id)
            .bind(oid)
            .bind(size as i64)
            .bind(now())
            .execute(&mut *tx)
            .await?;
        // Moved in before the row is there for others, so that there's never
        // one without its file.
        tokio::fs::rename(tmp, &path).await.map_err(anyhow::Error::from)?;
        if let Err(e) = tx.commit().await {
            drop(storing);
            // Unless others have it.
            self.remove_unused_lfs(vec![oid.to_owned()]).await?;
            return Err(e.into());
        }
        if !counted {
            room.stored();
        }
        Ok(())
    }

    /// Records that `repo_id` has an object (after it was uploaded and its
    /// content checked).
    pub async fn lfs_link(&self, repo_id: i64, oid: &str, size: u64) -> Result<()> {
        sqlx::query("INSERT OR IGNORE INTO lfs_objects (repo_id, oid, size, created_at) VALUES (?1, ?2, ?3, ?4)")
            .bind(repo_id)
            .bind(oid)
            .bind(size as i64)
            .bind(now())
            .execute(&self.db)
            .await?;
        Ok(())
    }

    /// The ids of the objects that commits copied from `fork` to `repo_id`
    /// point to: those of `head` that `base` doesn't have, every one of
    /// them, as each can be checked out later. Without looking if `fork`
    /// has no objects.
    pub(crate) async fn lfs_files_between(
        &self,
        fork: i64,
        repo_id: i64,
        base: keel_git::Oid,
        head: keel_git::Oid,
    ) -> Result<Vec<String>> {
        let (any,): (bool,) = sqlx::query_as("SELECT EXISTS (SELECT 1 FROM lfs_objects WHERE repo_id = ?1)")
            .bind(fork)
            .fetch_one(&self.db)
            .await?;
        if !any {
            return Ok(Vec::new());
        }
        let found = self.git(repo_id, move |g| g.lfs_pointers_between(&[base], &[head], MERGE_SEARCH)).await?;
        Ok(found.into_iter().map(|(oid, _)| oid).collect())
    }

    /// Takes the objects `oids` from repository `repo_id` again, after
    /// [`link_from`].
    pub(crate) async fn unlink_lfs(&self, repo_id: i64, oids: &[String]) -> Result<()> {
        if oids.is_empty() {
            return Ok(());
        }
        sqlx::query("DELETE FROM lfs_objects WHERE repo_id = ?1 AND oid IN (SELECT value FROM json_each(?2))")
            .bind(repo_id)
            .bind(serde_json::to_string(oids).map_err(anyhow::Error::from)?)
            .execute(&self.db)
            .await?;
        Ok(())
    }

    // -- Locks ----------------------------------------------------------------

    /// Locks of a repository, oldest first, after lock id `after` (for
    /// paging), optionally only for `path` or lock `id`.
    pub async fn lfs_locks(&self, repo_id: i64, path: Option<&str>, id: Option<i64>, after: i64, limit: i64) -> Result<Vec<LfsLock>> {
        Ok(sqlx::query_as(concat!(
            lock_select!(),
            "WHERE l.repo_id = ?1 AND (?2 IS NULL OR l.path = ?2) AND (?3 IS NULL OR l.id = ?3) AND l.id > ?4
             ORDER BY l.id LIMIT ?5"
        ))
        .bind(repo_id)
        .bind(path)
        .bind(id)
        .bind(after)
        .bind(limit)
        .fetch_all(&self.db)
        .await?)
    }

    /// Locks `path` for `user`. If someone (maybe the user) holds it
    /// already, returns that lock as the error value.
    pub async fn create_lfs_lock(&self, repo_id: i64, user: &User, path: &str, ref_name: &str) -> Result<Result<LfsLock, LfsLock>> {
        let path = path.trim().trim_start_matches('/');
        let good = |text: &str| text.len() <= 1024 && !text.chars().any(char::is_control);
        if path.is_empty() || !good(path) {
            return invalid("Invalid path.");
        }
        if !good(ref_name) {
            return invalid("Invalid ref.");
        }
        let (locks,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM lfs_locks WHERE repo_id = ?1 AND path != ?2")
            .bind(repo_id)
            .bind(path)
            .fetch_one(&self.db)
            .await?;
        if locks >= MAX_LOCKS && self.lfs_locks(repo_id, Some(path), None, 0, 1).await?.is_empty() {
            return invalid(format!("This repository has {MAX_LOCKS} locks, the most it can have: unlock files that nobody works on."));
        }
        let inserted: Option<(i64,)> = sqlx::query_as(
            "INSERT INTO lfs_locks (repo_id, path, ref_name, owner_id, created_at) VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT (repo_id, path) DO NOTHING RETURNING id",
        )
        .bind(repo_id)
        .bind(path)
        .bind(ref_name)
        .bind(user.id)
        .bind(now())
        .fetch_optional(&self.db)
        .await?;
        let lock = match inserted {
            Some((id,)) => self.lfs_locks(repo_id, None, Some(id), 0, 1).await?,
            None => self.lfs_locks(repo_id, Some(path), None, 0, 1).await?,
        };
        let lock = lock.into_iter().next().ok_or(crate::Error::NotFound)?;
        Ok(if inserted.is_some() { Ok(lock) } else { Err(lock) })
    }

    pub async fn delete_lfs_lock(&self, repo_id: i64, id: i64) -> Result<()> {
        sqlx::query("DELETE FROM lfs_locks WHERE repo_id = ?1 AND id = ?2").bind(repo_id).bind(id).execute(&self.db).await?;
        Ok(())
    }

    /// How many objects a repository has, and their total size.
    pub async fn lfs_usage(&self, repo_id: i64) -> Result<(i64, i64)> {
        Ok(sqlx::query_as("SELECT COUNT(*), COALESCE(SUM(size), 0) FROM lfs_objects WHERE repo_id = ?1")
            .bind(repo_id)
            .fetch_one(&self.db)
            .await?)
    }

    /// Removes the stored files of those of `oids` that no repository uses
    /// any more, and folders that are empty then. Returns how many files.
    pub(crate) async fn remove_unused_lfs(&self, oids: Vec<String>) -> Result<usize> {
        let mut removed = 0;
        for some in oids.chunks(500) {
            let unused = self.unused_lfs(some).await?;
            if unused.is_empty() {
                continue;
            }
            // New files wait meanwhile (see `lfs_store`), so that none is
            // removed between being moved in and recorded. One that was
            // before that isn't unused any more.
            let _pruning = self.lfs_gc.write().await;
            let unused = self.unused_lfs(&unused).await?;
            let paths: Vec<PathBuf> = unused.iter().map(|oid| self.lfs_path(oid)).collect();
            let remove = move || {
                let mut removed = 0;
                for path in &paths {
                    removed += usize::from(std::fs::remove_file(path).is_ok());
                    remove_empty_folders(path);
                }
                removed
            };
            removed += tokio::task::spawn_blocking(remove).await.map_err(anyhow::Error::from)?;
        }
        Ok(removed)
    }

    /// Which of `oids` no repository uses.
    async fn unused_lfs(&self, oids: &[String]) -> Result<Vec<String>> {
        let unused: Vec<(String,)> = sqlx::query_as(
            "SELECT value FROM json_each(?1) WHERE NOT EXISTS (SELECT 1 FROM lfs_objects WHERE oid = value)",
        )
        .bind(serde_json::to_string(oids).map_err(anyhow::Error::from)?)
        .fetch_all(&self.db)
        .await?;
        Ok(unused.into_iter().map(|(oid,)| oid).collect())
    }

    /// Deletes stored objects that no repository has used for
    /// [`UNKNOWN_KEPT`], and uploads that were abandoned. Returns how many
    /// files were removed.
    ///
    /// Deleting a repository removes what only it used, so these are few:
    /// keel stopped at a bad moment. Unless it was started with another
    /// database, such as an older one or a new one. Then they're needed as
    /// soon as the right one is back.
    pub async fn prune_lfs(&self) -> Result<usize> {
        let tmp = self.lfs_tmp_dir();
        let abandoned = tokio::task::spawn_blocking(move || {
            let Ok(entries) = std::fs::read_dir(&tmp) else { return 0 };
            let old = |e: &std::fs::DirEntry| {
                // Uploads in progress are recent.
                let modified = e.metadata().and_then(|m| m.modified()).ok();
                modified.and_then(|t| t.elapsed().ok()).is_some_and(|age| age.as_secs() > 86_400)
            };
            entries.flatten().filter(|e| old(e) && std::fs::remove_file(e.path()).is_ok()).count()
        });
        let mut removed = abandoned.await.map_err(anyhow::Error::from)?;
        // One of the 256 folders after the other, without keeping anybody
        // from storing files until some have to go.
        let (files, mut unknown) = (self.config.data_dir.join("lfs"), 0);
        for first in 0..=u8::MAX {
            let first = format!("{first:02x}");
            let folder = files.join(&first);
            let found = {
                let folder = folder.clone();
                tokio::task::spawn_blocking(move || objects_in(&folder)).await.map_err(anyhow::Error::from)?
            };
            let (oids, empty) = match found {
                Ok(found) => found,
                Err(e) => {
                    tracing::warn!("looking for unused large files in {}: {e}", folder.display());
                    continue;
                }
            };
            let (long, others) = self.unknown_lfs(&first, &oids).await?;
            removed += self.remove_unused_lfs(long).await?;
            unknown += others;
            if !empty.is_empty() {
                let _pruning = self.lfs_gc.write().await;
                let remove = move || empty.iter().for_each(|dir| remove_empty_folders(&dir.join("object")));
                tokio::task::spawn_blocking(remove).await.map_err(anyhow::Error::from)?;
            }
        }
        if unknown > 0 {
            tracing::warn!(
                "the database doesn't know {unknown} of the large files in {}: they're deleted two weeks after keel \
                 found that. If keel.db was replaced, put the right one back before that",
                files.display()
            );
        }
        Ok(removed)
    }

    /// Of `oids`, all that's stored in the folder `first`: what no
    /// repository has used for [`UNKNOWN_KEPT`], and how many others that
    /// none uses.
    async fn unknown_lfs(&self, first: &str, oids: &[String]) -> Result<(Vec<String>, usize)> {
        let mut unused = Vec::new();
        for some in oids.chunks(10_000) {
            unused.extend(self.unused_lfs(some).await?);
        }
        // Ids that begin with it: `g` comes after all digits.
        let end = format!("{first}g");
        let (known,): (bool,) = sqlx::query_as("SELECT EXISTS (SELECT 1 FROM lfs_unknown WHERE oid >= ?1 AND oid < ?2)")
            .bind(first)
            .bind(&end)
            .fetch_one(&self.db)
            .await?;
        if unused.is_empty() && !known {
            return Ok((unused, 0));
        }
        let list = serde_json::to_string(&unused).map_err(anyhow::Error::from)?;
        let mut tx = self.write_tx().await?;
        // Those that are gone or used again.
        sqlx::query("DELETE FROM lfs_unknown WHERE oid >= ?1 AND oid < ?2 AND oid NOT IN (SELECT value FROM json_each(?3))")
            .bind(first)
            .bind(&end)
            .bind(&list)
            .execute(&mut *tx)
            .await?;
        sqlx::query("INSERT OR IGNORE INTO lfs_unknown (oid, since) SELECT value, ?2 FROM json_each(?1)")
            .bind(&list)
            .bind(now())
            .execute(&mut *tx)
            .await?;
        let long: Vec<(String,)> = sqlx::query_as("SELECT oid FROM lfs_unknown WHERE oid >= ?1 AND oid < ?2 AND since < ?3")
            .bind(first)
            .bind(&end)
            .bind(now() - UNKNOWN_KEPT)
            .fetch_all(&mut *tx)
            .await?;
        tx.commit().await?;
        let others = unused.len() - long.len();
        Ok((long.into_iter().map(|(oid,)| oid).collect(), others))
    }

    /// A token allowing whoever signed in as `with` to download (or, with
    /// `write`, also upload) the LFS objects of `repo` for an hour, and as
    /// long as what they signed in with works.
    pub async fn lfs_token(&self, with: &Pusher, repo: &Repo, write: bool) -> Result<String> {
        let proof = match with {
            Pusher::Password(id) => {
                let user = self.user_by_id(*id).await?.ok_or(Error::NotFound)?;
                self.password_proof(&user)
            }
            // These are looked up.
            Pusher::Token(..) | Pusher::SshKey(..) | Pusher::DeployKey(_) => String::new(),
        };
        let with = URL_SAFE_NO_PAD.encode(format!("{}\n{proof}", with.to_env()));
        let payload = format!("lfs2.{with}.{}.{}.{}", repo.id, u8::from(write), now() + LFS_TOKEN_SECS);
        let mac = sign(&self.token_secret, payload.as_bytes());
        Ok(format!("{payload}.{}", mac.trim_start_matches("sha256=")))
    }

    /// Changes with the user's password.
    fn password_proof(&self, user: &User) -> String {
        let proof = self.derived_secret(&format!("password {} {}", user.id, user.password_hash()));
        proof.trim_start_matches("sha256=")[..32].to_owned()
    }

    /// Checks an LFS token for `repo`, for something that began `since` then:
    /// it may expire while that goes on.
    pub async fn check_lfs_token(&self, token: &str, repo: &Repo, since: i64) -> Result<Option<LfsAccess>> {
        let Some((with, proof, write, expires_at)) = self.lfs_token_claims(token, repo).filter(|(.., until)| *until > since) else {
            return Ok(None);
        };
        let found = match &with {
            Pusher::Password(id) => {
                let user = self.user_by_id(*id).await?;
                user.filter(|u| !u.disabled && !u.totp_enabled && self.password_proof(u) == proof).map(|u| (Some(u), true))
            }
            Pusher::Token(id, token) => {
                let owner = self.token_owner(token).await?.filter(|(user, _)| user.id == *id);
                owner.map(|(user, rights)| (Some(user), rights.write))
            }
            Pusher::SshKey(id, fingerprint) => {
                self.ssh_key_owner(fingerprint).await?.filter(|user| user.id == *id).map(|user| (Some(user), true))
            }
            Pusher::DeployKey(id) => self.working_deploy_key(repo.id, *id).await?.map(|key| (None, key.can_write)),
        };
        Ok(found.map(|(user, may_write)| LfsAccess { user, write: write && may_write, expires_at }))
    }

    /// Who a token for `repo` that was made here is for (with the proof of
    /// their password), whether it allows uploads, and until when it works.
    fn lfs_token_claims(&self, token: &str, repo: &Repo) -> Option<(Pusher, String, bool, i64)> {
        let (payload, mac) = token.rsplit_once('.')?;
        let expected = sign(&self.token_secret, payload.as_bytes());
        let expected = expected.trim_start_matches("sha256=");
        if expected.len() != mac.len() || expected.bytes().zip(mac.bytes()).fold(0, |a, (x, y)| a | (x ^ y)) != 0 {
            return None;
        }
        let parts: Vec<&str> = payload.split('.').collect();
        let ["lfs2", with, repo_id, write, expires] = parts[..] else { return None };
        let with = String::from_utf8(URL_SAFE_NO_PAD.decode(with).ok()?).ok()?;
        let (with, proof) = with.split_once('\n')?;
        let expires: i64 = expires.parse().ok()?;
        let good = repo_id.parse::<i64>().ok()? == repo.id;
        good.then_some((Pusher::from_env(with)?, proof.to_owned(), write == "1", expires))
    }

    /// A stable key for signing image proxy URLs (derived from the token
    /// secret, so it survives restarts).
    pub fn image_proxy_key(&self) -> String {
        self.derived_secret("image proxy")
    }

    /// A stable secret for `purpose`, derived from the token secret.
    pub fn derived_secret(&self, purpose: &str) -> String {
        sign(&self.token_secret, purpose.as_bytes())
    }

    /// The database's part of the secret that signs tokens (the key in
    /// `secret.key` is the other, see `SecretBox::bind`), created on first
    /// start.
    pub(crate) async fn load_token_secret(db: &sqlx::SqlitePool) -> Result<String> {
        let row: Option<(String,)> = sqlx::query_as("SELECT value FROM site_settings WHERE key = 'token_secret'")
            .fetch_optional(db)
            .await?;
        if let Some((s,)) = row {
            return Ok(s);
        }
        let secret = crate::auth::new_token()?;
        sqlx::query("INSERT OR IGNORE INTO site_settings (key, value) VALUES ('token_secret', ?1)")
            .bind(&secret)
            .execute(db)
            .await?;
        let (s,): (String,) = sqlx::query_as("SELECT value FROM site_settings WHERE key = 'token_secret'").fetch_one(db).await?;
        Ok(s)
    }
}

/// Lets repository `to` read those of the objects `oids` that `from` has.
/// Returns the ids of the ones it couldn't read before.
pub(crate) async fn link_from(conn: &mut sqlx::SqliteConnection, from: i64, to: i64, oids: &[String]) -> Result<Vec<String>> {
    if oids.is_empty() {
        return Ok(Vec::new());
    }
    let linked: Vec<(String,)> = sqlx::query_as(
        "INSERT INTO lfs_objects (repo_id, oid, size, created_at)
         SELECT ?2, oid, size, ?4 FROM lfs_objects
         WHERE repo_id = ?1 AND oid IN (SELECT value FROM json_each(?3))
         ON CONFLICT DO NOTHING RETURNING oid",
    )
    .bind(from)
    .bind(to)
    .bind(serde_json::to_string(oids).map_err(anyhow::Error::from)?)
    .bind(now())
    .fetch_all(conn)
    .await?;
    Ok(linked.into_iter().map(|(oid,)| oid).collect())
}

/// The objects stored in one of the top folders (`<aa>`), and those of its
/// folders that are empty.
fn objects_in(folder: &std::path::Path) -> std::io::Result<(Vec<String>, Vec<PathBuf>)> {
    let (mut oids, mut empty) = (Vec::new(), Vec::new());
    let folders = match std::fs::read_dir(folder) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok((oids, empty)),
        folders => folders?,
    };
    for entry in folders {
        let path = entry?.path();
        let mut entries = match std::fs::read_dir(&path) {
            // Removed meanwhile, or not a folder.
            Err(_) => continue,
            Ok(entries) => entries.peekable(),
        };
        if entries.peek().is_none() {
            empty.push(path);
            continue;
        }
        oids.extend(entries.flatten().filter_map(|e| e.file_name().into_string().ok()).filter(|name| valid_oid(name)));
    }
    Ok((oids, empty))
}

/// Removes the two folders an object at `path` is in, if they're empty. Only
/// while nobody stores one (see [`Core::lfs_store`]).
fn remove_empty_folders(path: &std::path::Path) {
    for folder in path.ancestors().skip(1).take(2) {
        if std::fs::remove_dir(folder).is_err() {
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::TokenId;

    #[test]
    fn pointers() {
        let oid = "a".repeat(64);
        let p = format!("version https://git-lfs.github.com/spec/v1\noid sha256:{oid}\nsize 12345\n");
        assert_eq!(parse_pointer(p.as_bytes()), Some((oid.clone(), 12345)));
        assert_eq!(parse_pointer(b"just a file"), None);
        assert_eq!(parse_pointer(p.replace("sha256:a", "sha256:Z").as_bytes()), None);
        assert!(valid_oid(&oid) && !valid_oid("abc") && !valid_oid(&"A".repeat(64)));
    }

    #[tokio::test]
    async fn objects_and_tokens() {
        let (core, _dir) = Core::for_tests().await;
        let ada = core.register("ada", "ada@example.com", "password1").await.unwrap();
        let repo = core.create_repo(&ada, "engine", "", false).await.unwrap();
        let other = core.create_repo(&ada, "other", "", false).await.unwrap();
        let oid = "b".repeat(64);
        std::fs::create_dir_all(core.lfs_path(&oid).parent().unwrap()).unwrap();
        std::fs::write(core.lfs_path(&oid), "content").unwrap();
        assert_eq!(core.lfs_object(repo.id, &oid).await.unwrap(), None, "not linked");
        core.lfs_link(repo.id, &oid, 7).await.unwrap();
        assert_eq!(core.lfs_object(repo.id, &oid).await.unwrap(), Some(7));
        assert_eq!(core.lfs_object(other.id, &oid).await.unwrap(), None);
        assert_eq!(core.lfs_usage(repo.id).await.unwrap(), (1, 7));

        // Forks can read their parent's reachable objects.
        let ptr = format!("version https://git-lfs.github.com/spec/v1\noid sha256:{oid}\nsize 7\n");
        let who = keel_git::Identity::new("ada", "ada@example.com");
        core.git(repo.id, move |g| {
            g.commit_files("main", None, &[("data.bin", Some(ptr.as_bytes()))], "add lfs", &who)?;
            Ok(())
        })
        .await
        .unwrap();
        let bob = core.register("bob", "bob@example.com", "password1").await.unwrap();
        let fork = core.fork_repo(&repo, &bob, "engine").await.unwrap();
        assert_eq!(core.lfs_object(fork.id, &oid).await.unwrap(), Some(7));

        // Deploy keys get tokens, too.
        let key = core
            .add_deploy_key(&repo, &ada, "ci", "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIC6zoxk3Z5bwvcVFAgXzaj00HQ9WJq6OzV7DGgTKSwKF", false)
            .await
            .unwrap();
        let deploy = core.lfs_token(&Pusher::DeployKey(key.id), &repo, true).await.unwrap();
        let access = core.check_lfs_token(&deploy, &repo, now()).await.unwrap().unwrap();
        assert_eq!((access.user.is_none(), access.write), (true, false), "the key may only read");
        assert!(core.check_lfs_token(&deploy, &other, now()).await.unwrap().is_none());
        core.delete_deploy_key(repo.id, key.id).await.unwrap();
        assert!(core.check_lfs_token(&deploy, &repo, now()).await.unwrap().is_none(), "the key is gone");

        // Locks.
        let mine = core.create_lfs_lock(repo.id, &ada, "/art/logo.psd", "refs/heads/main").await.unwrap().unwrap();
        assert_eq!((mine.path.as_str(), mine.owner.as_str()), ("art/logo.psd", "ada"));
        let taken = core.create_lfs_lock(repo.id, &bob, "art/logo.psd", "").await.unwrap().unwrap_err();
        assert_eq!(taken.id, mine.id);
        assert!(core.create_lfs_lock(repo.id, &bob, " ", "").await.is_err());
        for bad in ["refs/heads/a\nb".to_owned(), "x".repeat(1025)] {
            assert!(core.create_lfs_lock(repo.id, &bob, "c.bin", &bad).await.is_err());
        }
        core.create_lfs_lock(repo.id, &bob, "b.bin", "").await.unwrap().unwrap();
        assert_eq!(core.lfs_locks(repo.id, None, None, 0, 10).await.unwrap().len(), 2);
        assert_eq!(core.lfs_locks(repo.id, None, None, mine.id, 10).await.unwrap()[0].path, "b.bin", "paged");
        assert_eq!(core.lfs_locks(repo.id, Some("b.bin"), None, 0, 10).await.unwrap().len(), 1);
        core.delete_lfs_lock(repo.id, mine.id).await.unwrap();
        assert_eq!(core.lfs_locks(repo.id, None, None, 0, 10).await.unwrap().len(), 1);
        sqlx::query(
            "WITH RECURSIVE n(i) AS (SELECT 2 UNION ALL SELECT i + 1 FROM n WHERE i < ?2)
             INSERT INTO lfs_locks (repo_id, path, owner_id, created_at) SELECT ?1, 'f' || i, 1, 0 FROM n",
        )
        .bind(repo.id)
        .bind(MAX_LOCKS)
        .execute(&core.db)
        .await
        .unwrap();
        let refused = core.create_lfs_lock(repo.id, &bob, "one-more", "").await.unwrap_err();
        assert!(refused.to_string().contains("10000 locks"), "{refused}");
        assert!(core.create_lfs_lock(repo.id, &ada, "b.bin", "").await.unwrap().is_err(), "still says who has it");

        // Objects that nobody uses are pruned, after a while.
        let orphan = "c".repeat(64);
        std::fs::create_dir_all(core.lfs_path(&orphan).parent().unwrap()).unwrap();
        std::fs::write(core.lfs_path(&orphan), "x").unwrap();
        assert_eq!(prune_later(&core).await, 1);
        assert!(core.lfs_path(&oid).is_file());
        core.delete_repo(&fork).await.unwrap();
        core.delete_repo(&repo).await.unwrap();
        // They're removed in the background; pruning finds what wasn't.
        prune_later(&core).await;
        assert!(!core.lfs_path(&oid).exists());
    }

    /// Prunes, and again two weeks later.
    async fn prune_later(core: &Core) -> usize {
        assert_eq!(core.prune_lfs().await.unwrap(), 0, "not at once");
        sqlx::query("UPDATE lfs_unknown SET since = since - ?1").bind(UNKNOWN_KEPT + 1).execute(&core.db).await.unwrap();
        core.prune_lfs().await.unwrap()
    }

    /// What no repository has is kept for two weeks, from when that was
    /// first so.
    #[tokio::test]
    async fn unknown_objects() {
        let (core, _dir) = Core::for_tests().await;
        let ada = core.register("ada", "ada@example.com", "password1").await.unwrap();
        let repo = core.create_repo(&ada, "engine", "", false).await.unwrap();
        let [one, two, used] = ["ab1", "ab2", "ac"].map(|start| format!("{start:0<64}"));
        for oid in [&one, &two, &used] {
            store(&core, &repo, oid).await;
        }
        let known = async |oid: &str, known| {
            let sql = match known {
                true => "INSERT INTO lfs_objects (repo_id, oid, size, created_at) VALUES (1, ?1, 1, 0)",
                false => "DELETE FROM lfs_objects WHERE oid = ?1",
            };
            sqlx::query(sql).bind(oid).execute(&core.db).await.unwrap();
        };
        let later = async |days: i64| {
            sqlx::query("UPDATE lfs_unknown SET since = since - ?1").bind(days * 86_400).execute(&core.db).await.unwrap();
            core.prune_lfs().await.unwrap()
        };
        let unknown = async || {
            let found: Vec<(String,)> = sqlx::query_as("SELECT oid FROM lfs_unknown ORDER BY oid").fetch_all(&core.db).await.unwrap();
            found.into_iter().map(|(oid,)| oid).collect::<Vec<_>>()
        };
        assert_eq!((later(0).await, unknown().await), (0, vec![]));
        known(&one, false).await;
        known(&two, false).await;
        assert_eq!((later(0).await, unknown().await), (0, vec![one.clone(), two.clone()]));
        // One is needed again for a while.
        known(&one, true).await;
        assert_eq!((later(10).await, unknown().await), (0, vec![two.clone()]));
        known(&one, false).await;
        assert_eq!(later(0).await, 0);
        assert_eq!(later(5).await, 1);
        assert!(core.lfs_path(&one).exists() && !core.lfs_path(&two).exists() && core.lfs_path(&used).exists());
        assert_eq!((later(8).await, unknown().await), (0, vec![one.clone()]));
        assert_eq!(later(2).await, 1);
        assert_eq!((later(0).await, unknown().await), (0, vec![]));
        assert!(!core.lfs_path(&one).exists() && core.lfs_path(&used).exists());
        // A folder that can't be read (`lost+found`, or a file instead of
        // it) doesn't keep the others from being looked at.
        std::fs::create_dir(core.config.data_dir.join("lfs/lost+found")).unwrap();
        std::fs::write(core.config.data_dir.join("lfs/00"), "").unwrap();
        known(&used, false).await;
        assert_eq!((later(0).await, later(15).await), (0, 1));
    }

    /// Stores an object named `oid` (its content doesn't matter here).
    async fn store(core: &Core, repo: &Repo, oid: &str) {
        let tmp = core.lfs_tmp_dir().join(oid);
        std::fs::create_dir_all(core.lfs_tmp_dir()).unwrap();
        std::fs::write(&tmp, "x").unwrap();
        let room = core.reserve_repo_storage(repo.id, file_bytes(1)).await.unwrap();
        core.lfs_store(repo.id, &tmp, oid, 1, room).await.unwrap();
    }

    #[tokio::test]
    async fn deleting_removes_only_its_own_objects() {
        let (core, _dir) = Core::for_tests().await;
        let ada = core.register("ada", "ada@example.com", "password1").await.unwrap();
        let [one, two] = [core.create_repo(&ada, "one", "", false).await.unwrap(), core.create_repo(&ada, "two", "", false).await.unwrap()];
        let [own, shared, other] = ["a", "b", "c"].map(|c| c.repeat(64));
        store(&core, &one, &own).await;
        for repo in [&one, &two] {
            store(&core, repo, &shared).await;
        }
        store(&core, &two, &other).await;
        // Left over from before; deleting something else doesn't look for it.
        let left = "d".repeat(64);
        std::fs::create_dir_all(core.lfs_path(&left).parent().unwrap()).unwrap();
        std::fs::write(core.lfs_path(&left), "x").unwrap();
        let empty = core.config.data_dir.join("lfs/ee/ee");
        std::fs::create_dir_all(&empty).unwrap();

        core.delete_repo(&one).await.unwrap();
        // With its folders.
        let gone = core.config.data_dir.join("lfs/aa");
        for _ in 0..500 {
            if !gone.exists() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(!gone.exists() && !core.lfs_path(&own).exists());
        assert!(core.lfs_path(&shared).is_file() && core.lfs_path(&other).is_file() && core.lfs_path(&left).is_file());

        assert_eq!(prune_later(&core).await, 1);
        assert!(!core.config.data_dir.join("lfs/dd").exists() && !core.config.data_dir.join("lfs/ee").exists());
        assert!(core.lfs_path(&shared).is_file() && core.lfs_path(&other).is_file());
        assert!(core.lfs_tmp_dir().is_dir());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn storing_and_pruning_at_once() {
        let (core, _dir) = Core::for_tests().await;
        let ada = core.register("ada", "ada@example.com", "password1").await.unwrap();
        let repo = core.create_repo(&ada, "engine", "", false).await.unwrap();
        let done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let pruning = tokio::spawn({
            let (core, done) = (core.clone(), done.clone());
            async move {
                while !done.load(std::sync::atomic::Ordering::Relaxed) {
                    core.prune_lfs().await.unwrap();
                }
            }
        });
        // All in the same two folders, which are empty again and again.
        for i in 0..60 {
            let oid = format!("{:0>64x}", i);
            store(&core, &repo, &oid).await;
            assert!(core.lfs_path(&oid).is_file());
            if i % 2 == 0 {
                sqlx::query("DELETE FROM lfs_objects WHERE oid = ?1").bind(&oid).execute(&core.db).await.unwrap();
                core.remove_unused_lfs(vec![oid.clone()]).await.unwrap();
                assert!(!core.lfs_path(&oid).exists());
            }
        }
        done.store(true, std::sync::atomic::Ordering::Relaxed);
        pruning.await.unwrap();
        for i in 0..60 {
            assert_eq!(core.lfs_path(&format!("{:0>64x}", i)).is_file(), i % 2 == 1, "{i}");
        }
    }

    /// Access with an LFS token ends with that of what it came from, and is
    /// never more.
    #[tokio::test]
    async fn tokens_for_large_files() {
        let (core, _dir) = Core::for_tests().await;
        let ada = core.register("ada", "ada@example.com", "password1").await.unwrap();
        let bob = core.register("bob", "bob@example.com", "password1").await.unwrap();
        let repo = core.create_repo(&bob, "engine", "", true).await.unwrap();
        let other = core.create_repo(&bob, "other", "", true).await.unwrap();
        let (_, writes) = core.create_token(bob.id, "ci", true, false, false, None).await.unwrap();
        let (read, reads) = core.create_token(bob.id, "reader", false, false, false, None).await.unwrap();
        let ssh = core
            .add_ssh_key(bob.id, "", "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIC6zoxk3Z5bwvcVFAgXzaj00HQ9WJq6OzV7DGgTKSwKF")
            .await
            .unwrap();
        let access = async |token: &str| core.check_lfs_token(token, &repo, now()).await.unwrap().map(|a| (a.user.unwrap().id, a.write));

        let password = core.lfs_token(&Pusher::Password(bob.id), &repo, true).await.unwrap();
        let write = core.lfs_token(&Pusher::Token(bob.id, TokenId::of(&writes)), &repo, true).await.unwrap();
        let limited = core.lfs_token(&Pusher::Token(bob.id, TokenId::of(&reads)), &repo, true).await.unwrap();
        let key = core.lfs_token(&Pusher::SshKey(bob.id, ssh.fingerprint.clone()), &repo, true).await.unwrap();
        let download = core.lfs_token(&Pusher::Password(bob.id), &repo, false).await.unwrap();
        for good in [&password, &write, &key] {
            assert_eq!(access(good).await, Some((bob.id, true)));
        }
        assert_eq!((access(&limited).await, access(&download).await), (Some((bob.id, false)), Some((bob.id, false))));
        let expires = core.check_lfs_token(&key, &repo, now()).await.unwrap().unwrap().expires_at;
        assert!((expires - now() - LFS_TOKEN_SECS).abs() <= 2);
        // Uploads that began in time may take longer than that.
        for (since, good) in [(expires - 1, true), (expires, false)] {
            assert_eq!(core.check_lfs_token(&key, &repo, since).await.unwrap().is_some(), good);
        }

        // For another repository, forged, or none at all.
        assert!(core.check_lfs_token(&password, &other, now()).await.unwrap().is_none());
        let with = password.split('.').nth(1).unwrap();
        let text = String::from_utf8(URL_SAFE_NO_PAD.decode(with).unwrap()).unwrap();
        let as_ada = password.replace(with, &URL_SAFE_NO_PAD.encode(text.replacen("password 2", "password 1", 1)));
        assert_ne!(as_ada, password);
        for bad in [as_ada.as_str(), "", "lfs2", "lfs2.a.b.c.d.e", "nonsense"] {
            assert_eq!(access(bad).await, None, "{bad}");
        }

        // An everyday token of somebody who became an administrator stays
        // that, as does what came from it.
        core.set_site_admin(&bob, true).await.unwrap();
        let admin = async |token: &str| core.check_lfs_token(token, &repo, now()).await.unwrap().unwrap().user.unwrap().is_admin;
        assert_eq!((admin(&write).await, admin(&key).await), (false, true));

        // Taking away what it came from ends it.
        core.delete_token(bob.id, read.id).await.unwrap();
        core.delete_ssh_key(bob.id, ssh.id).await.unwrap();
        assert_eq!((access(&limited).await, access(&key).await), (None, None));
        assert_eq!(access(&password).await, Some((bob.id, true)));
        core.set_password(bob.id, "password2").await.unwrap();
        assert_eq!((access(&password).await, access(&write).await), (None, Some((bob.id, true))));
        core.set_disabled(&ada, &bob, true).await.unwrap();
        assert_eq!(access(&write).await, None);
    }
}
