//! Per-account limits for servers with open sign-ups: how many repositories
//! an account may own (`--max-repos`) and how many bytes they may store
//! (`--quota`). Site administrators' accounts have no limits.
//!
//! Whatever is about to be stored gets a [`Reservation`] first, which holds
//! the room for it until it's recorded in the database.

use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use crate::{Core, Error, Result, User, invalid};

/// File systems give files whole blocks, usually of this many bytes. By
/// their length alone, many small files would fill the disk with the quota
/// hardly used.
const BLOCK: u64 = 4096;

/// How much a stored file (of Git LFS, or of a release) of `size` bytes
/// counts.
pub fn file_bytes(size: u64) -> u64 {
    size.max(1).div_ceil(BLOCK).saturating_mul(BLOCK)
}

/// [`file_bytes`] of a column, in SQL.
macro_rules! file_bytes {
    ($size:literal) => {
        concat!("(MAX(", $size, ", 1) + 4095) / 4096 * 4096")
    };
}

/// How long what an account stores isn't added up again. That takes a while
/// for one with many files, and would be done for each of them.
const COUNTED_FOR: Duration = Duration::from_secs(60);
/// Before anything is refused, it's added up again, unless that was done so
/// recently: something may have been deleted.
const JUST_NOW: Duration = Duration::from_secs(1);

/// What accounts store, by their ids: as added up last, what was stored
/// since, and what's on its way, so that several uploads, say, can't each
/// use the same free space.
#[derive(Default)]
pub(crate) struct Storage(Mutex<HashMap<i64, Account>>);

#[derive(Default)]
struct Account {
    /// What the database said, and when.
    counted: Option<(u64, Instant)>,
    since: u64,
    on_its_way: u64,
    /// Held by whoever is adding it up.
    counting: Arc<tokio::sync::Mutex<()>>,
}

impl Account {
    fn total(&self) -> u64 {
        self.counted.map_or(0, |(bytes, _)| bytes) + self.since + self.on_its_way
    }
}

impl Storage {
    fn accounts(&self) -> MutexGuard<'_, HashMap<i64, Account>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// All that counts for the account, if it was added up less than `age`
    /// ago.
    fn known(&self, owner_id: i64, age: Duration) -> Option<u64> {
        let accounts = self.accounts();
        let account = accounts.get(&owner_id)?;
        account.counted.filter(|(_, at)| at.elapsed() < age).map(|_| account.total())
    }
}

/// Room in an account's storage for something that's on its way, which
/// nobody else can use until this is dropped.
pub struct Reservation {
    owner_id: i64,
    /// The account's quota; `None` if it has no limit.
    limit: Option<(Arc<Storage>, u64)>,
    /// Only changes while [`Storage`] is locked.
    bytes: AtomicU64,
}

impl Reservation {
    /// Makes it `bytes`, if it's less. If the account doesn't have so much
    /// room, it stays what it was, and the error is what it could be. As far
    /// as that's known: [`Core::hold_storage`] adds it up if need be.
    pub fn hold(&self, bytes: u64) -> std::result::Result<(), u64> {
        let Some((storage, quota)) = &self.limit else { return Ok(()) };
        if bytes <= self.bytes.load(Ordering::Relaxed) {
            return Ok(());
        }
        let mut accounts = storage.accounts();
        let account = accounts.entry(self.owner_id).or_default();
        let has = self.bytes.load(Ordering::Relaxed);
        let most = has + quota.saturating_sub(account.total());
        if bytes > most {
            return Err(most);
        }
        account.on_its_way += bytes.saturating_sub(has);
        self.bytes.fetch_max(bytes, Ordering::Relaxed);
        Ok(())
    }

    /// What it's for has been recorded, so that counts from now on, and
    /// this holds nothing any more.
    pub fn stored(&self) {
        self.release(true);
    }

    fn release(&self, stored: bool) {
        let Some((storage, _)) = &self.limit else { return };
        let mut accounts = storage.accounts();
        let bytes = self.bytes.swap(0, Ordering::Relaxed);
        let account = accounts.entry(self.owner_id).or_default();
        account.on_its_way = account.on_its_way.saturating_sub(bytes);
        if stored {
            account.since += bytes;
        }
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        self.release(false);
    }
}

/// The space that repository `r` takes, without the commits of pull
/// requests from forks that weren't merged: those count towards the storage
/// of whoever opened them (see `fork_commits`). They can take less space
/// than when they were copied, so it's never below 0.
macro_rules! own_bytes {
    () => {
        "MAX(r.disk_bytes - COALESCE((SELECT SUM(c.bytes) FROM pull_copies c WHERE c.repo_id = r.id), 0)
            - COALESCE((SELECT SUM(d.bytes) FROM deleted_pulls d WHERE d.repo_id = r.id), 0), 0)"
    };
}

/// Bytes stored for an account; see [`Core::storage_used`].
async fn used_by<'c>(db: impl sqlx::SqliteExecutor<'c>, owner_id: i64) -> Result<u64> {
    let (used,): (i64,) = sqlx::query_as(concat!(
        "SELECT
            (SELECT COALESCE(SUM(",
        own_bytes!(),
        "), 0) FROM repositories r WHERE r.owner_id = ?1)
          + (SELECT COALESCE(SUM(bytes), 0) FROM pull_copies WHERE user_id = ?1)
          + (SELECT COALESCE(SUM(bytes), 0) FROM deleted_pulls WHERE user_id = ?1)
          + (SELECT COALESCE(SUM(",
        file_bytes!("size"),
        "), 0) FROM (
                SELECT DISTINCT l.oid, l.size FROM lfs_objects l
                JOIN repositories r ON r.id = l.repo_id WHERE r.owner_id = ?1))
          + (SELECT COALESCE(SUM(",
        file_bytes!("a.size"),
        "), 0) FROM release_assets a
                JOIN releases rel ON rel.id = a.release_id
                JOIN repositories r ON r.id = rel.repo_id WHERE r.owner_id = ?1)",
    ))
    .bind(owner_id)
    .fetch_one(db)
    .await?;
    Ok(used.max(0) as u64)
}

impl Core {
    /// Errors when `owner` may not have another repository, counting the
    /// ones being made for it.
    pub(crate) async fn check_repo_limit(&self, owner: &User) -> Result<()> {
        self.check_repo_limit_with(&self.db, owner, self.creating.count(owner.id)).await
    }

    /// [`check_repo_limit`](Self::check_repo_limit) in the write
    /// transaction that adds the repository, so that repositories made at
    /// the same time can't each take the last place.
    pub(crate) async fn check_repo_limit_in<'c>(&self, db: impl sqlx::SqliteExecutor<'c>, owner: &User) -> Result<()> {
        self.check_repo_limit_with(db, owner, 0).await
    }

    /// Errors when `owner`'s repositories and `pending` more would reach
    /// the limit.
    pub(crate) async fn check_repo_limit_with<'c>(
        &self,
        db: impl sqlx::SqliteExecutor<'c>,
        owner: &User,
        pending: usize,
    ) -> Result<()> {
        let Some(max) = self.config.max_repos.filter(|_| !owner.is_admin) else { return Ok(()) };
        let (count,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM repositories WHERE owner_id = ?1")
            .bind(owner.id)
            .fetch_one(db)
            .await?;
        if count.max(0) as u64 + pending as u64 >= max {
            return invalid(format!("{} already has {max} repositories, the most this server allows.", owner.username));
        }
        Ok(())
    }

    /// Errors when `creator` may not create another organization. With a
    /// repository limit, organizations would otherwise multiply it. Those
    /// they created count, whoever owns them now: they could make anyone
    /// the owner and go on using them.
    pub(crate) async fn check_org_limit_in<'c>(&self, db: impl sqlx::SqliteExecutor<'c>, creator: &User) -> Result<()> {
        let Some(max) = self.config.max_repos.filter(|_| !creator.is_admin) else { return Ok(()) };
        let (count,): (i64,) =
            sqlx::query_as("SELECT COUNT(*) FROM users WHERE creator_id = ?1").bind(creator.id).fetch_one(db).await?;
        if count as u64 >= max {
            return invalid(format!("You already created {max} organizations, the most this server allows."));
        }
        Ok(())
    }

    /// Bytes stored for an account: its repositories' git data and wikis (as
    /// last measured), Git LFS files and release files, and what its pull
    /// requests brought into other repositories and wasn't merged.
    pub async fn storage_used(&self, owner_id: i64) -> Result<u64> {
        used_by(&self.db, owner_id).await
    }

    /// The account's quota, if it has a limit.
    async fn quota_of(&self, owner_id: i64) -> Result<Option<u64>> {
        let Some(quota) = self.config.quota_bytes else { return Ok(None) };
        let owner: Option<(bool,)> =
            sqlx::query_as("SELECT is_admin FROM users WHERE id = ?1").bind(owner_id).fetch_optional(&self.db).await?;
        Ok(owner.filter(|(is_admin,)| !is_admin).map(|_| quota))
    }

    /// All that counts for the account `owner_id`, also what's on its way,
    /// added up less than `age` ago.
    async fn storage_counted(&self, owner_id: i64, age: Duration) -> Result<u64> {
        if let Some(total) = self.storage.known(owner_id, age) {
            return Ok(total);
        }
        let counting = self.storage.accounts().entry(owner_id).or_default().counting.clone();
        let _one_at_a_time = counting.lock().await;
        if let Some(total) = self.storage.known(owner_id, age) {
            return Ok(total);
        }
        let seen = self.storage.accounts().entry(owner_id).or_default().since;
        let bytes = used_by(&self.db, owner_id).await?;
        let mut accounts = self.storage.accounts();
        let account = accounts.entry(owner_id).or_default();
        account.counted = Some((bytes, Instant::now()));
        // What came while it was added up may not be in there.
        account.since -= seen;
        Ok(account.total())
    }

    /// How many more bytes the account `owner_id` may store; `None` without
    /// a limit. If it's less than `wanted`, that's added up just now.
    pub async fn storage_room(&self, owner_id: i64, wanted: u64) -> Result<Option<u64>> {
        let Some(quota) = self.quota_of(owner_id).await? else { return Ok(None) };
        let room = quota.saturating_sub(self.storage_counted(owner_id, COUNTED_FOR).await?);
        if room >= wanted {
            return Ok(Some(room));
        }
        Ok(Some(quota.saturating_sub(self.storage_counted(owner_id, JUST_NOW).await?)))
    }

    /// Holds room for `bytes` in the storage of the account `owner_id`, for
    /// something that's about to be stored; an error if it doesn't have so
    /// much. If its size isn't known yet, that's 1, so that it's refused
    /// once the account is full, and more as it comes
    /// ([`hold_storage`](Self::hold_storage)).
    pub async fn reserve_storage(&self, owner_id: i64, bytes: u64) -> Result<Reservation> {
        let limit = self.quota_of(owner_id).await?.map(|quota| (self.storage.clone(), quota));
        let room = Reservation { owner_id, limit, bytes: AtomicU64::new(0) };
        self.hold_storage(&room, bytes).await?;
        Ok(room)
    }

    /// [`reserve_storage`](Self::reserve_storage) for the account that owns
    /// `repo_id`.
    pub async fn reserve_repo_storage(&self, repo_id: i64, bytes: u64) -> Result<Reservation> {
        self.reserve_storage(self.owner_of(repo_id).await?, bytes).await
    }

    /// [`reserve_storage`](Self::reserve_storage), for something that will
    /// be held with [`Reservation::hold`] as it comes. That can't add up
    /// what the account stores, so it's done now.
    pub(crate) async fn reserve_growing(&self, owner_id: i64, bytes: u64) -> Result<Reservation> {
        if self.quota_of(owner_id).await?.is_some() {
            self.storage_counted(owner_id, JUST_NOW).await?;
        }
        self.reserve_storage(owner_id, bytes).await
    }

    /// Holds room in the storage of the account `owner_id` for a file (see
    /// [`file_bytes`]) of `size` bytes, if that's known yet. If it isn't, or
    /// more of it comes, that's to be held as it does
    /// ([`Reservation::hold`]).
    pub async fn reserve_file(&self, owner_id: i64, size: Option<u64>) -> Result<Reservation> {
        match size {
            Some(size) => self.reserve_storage(owner_id, file_bytes(size)).await,
            None => self.reserve_growing(owner_id, 1).await,
        }
    }

    pub async fn owner_of(&self, repo_id: i64) -> Result<i64> {
        let owner: Option<(i64,)> =
            sqlx::query_as("SELECT owner_id FROM repositories WHERE id = ?1").bind(repo_id).fetch_optional(&self.db).await?;
        owner.map(|(id,)| id).ok_or(Error::NotFound)
    }

    /// Makes `room` `bytes`, if it's less; an error if the account doesn't
    /// have so much.
    pub async fn hold_storage(&self, room: &Reservation, bytes: u64) -> Result<()> {
        if room.limit.is_none() || bytes <= room.bytes.load(Ordering::Relaxed) {
            return Ok(());
        }
        let mut left = 0;
        for age in [COUNTED_FOR, JUST_NOW] {
            self.storage_counted(room.owner_id, age).await?;
            match room.hold(bytes) {
                Ok(()) => return Ok(()),
                Err(most) => left = most.saturating_mul(10) >> 20,
            }
        }
        let owner = self.user_by_id(room.owner_id).await?.map(|u| u.username).unwrap_or_default();
        // How much this takes in the end isn't always known yet.
        invalid(format!(
            "{owner} is out of storage: this takes more than the {}.{} of {} MiB that are left. \
             Delete repositories, release files or closed pull requests to make room. (Commits of pull requests that \
             were deleted, or replaced by a forced push, count for two to four more weeks.)",
            left / 10,
            left % 10,
            self.config.quota_bytes.unwrap_or(0) >> 20
        ))
    }

    /// Makes `room` as large as a copy of the repository `from` turned out:
    /// `bytes`, and its large files `oids`. What's reserved for it is what
    /// `from` counts for its owner, and that can be less: commits that
    /// several pull requests brought count for each of those, say.
    pub(crate) async fn hold_copy(&self, room: &Reservation, from: i64, bytes: u64, oids: &[String]) -> Result<()> {
        let files = self.lfs_files_new_to(room.owner_id, from, oids).await?;
        self.hold_storage(room, bytes + files).await
    }

    /// `room` for `bytes` that `repo_id` gets, or if it belongs to somebody
    /// else by now, as much in that account's storage. Not found if it's
    /// gone.
    pub(crate) async fn for_owner_now(&self, repo_id: i64, room: Reservation, bytes: u64) -> Result<Reservation> {
        let owner: Option<(i64,)> =
            sqlx::query_as("SELECT owner_id FROM repositories WHERE id = ?1").bind(repo_id).fetch_optional(&self.db).await?;
        match owner {
            None => Err(crate::Error::NotFound),
            Some((owner,)) if owner == room.owner_id => Ok(room),
            Some(_) => self.reserve_repo_storage(repo_id, bytes).await,
        }
    }

    /// Has what accounts store added up again before it's needed next, as
    /// if some time had passed: tests store things past the reservations.
    #[cfg(test)]
    pub(crate) fn count_again(&self) {
        self.storage.accounts().values_mut().for_each(|account| account.counted = None);
    }

    /// Errors when the account `owner_id` can't store `bytes` more.
    pub async fn check_storage(&self, owner_id: i64, bytes: u64) -> Result<()> {
        self.reserve_storage(owner_id, bytes).await.map(drop)
    }

    /// Bytes stored for one repository, counted like
    /// [`storage_used`](Self::storage_used), with its release files or
    /// without them: copies of a repository don't get those.
    pub(crate) async fn repo_storage(&self, repo_id: i64, releases: bool) -> Result<u64> {
        let (used,): (i64,) = sqlx::query_as(concat!(
            "SELECT
                (SELECT ",
            own_bytes!(),
            " FROM repositories r WHERE r.id = ?1)
              + (SELECT COALESCE(SUM(",
            file_bytes!("size"),
            "), 0) FROM lfs_objects WHERE repo_id = ?1)
              + (SELECT COALESCE(SUM(",
            file_bytes!("a.size"),
            "), 0) FROM release_assets a
                    JOIN releases rel ON rel.id = a.release_id WHERE rel.repo_id = ?1 AND ?2)",
        ))
        .bind(repo_id)
        .bind(releases)
        .fetch_one(&self.db)
        .await?;
        Ok(used.max(0) as u64)
    }

    /// Measures the repository `repo_id` (and its wiki) after something
    /// changed. `room` was held for what came, if something did, and counts
    /// by itself from then on. Failures are logged.
    pub(crate) async fn count_arrived(&self, repo_id: i64, room: Option<&Reservation>) {
        if let Err(e) = self.measure_repo(repo_id).await {
            tracing::warn!(repo = repo_id, "measuring disk usage failed: {e}");
        }
        if let Some(room) = room {
            room.stored();
        }
    }

    /// How much the Git LFS files `oids` that the repository `from` has
    /// would add to what the account `owner_id` stores.
    pub(crate) async fn lfs_files_new_to(&self, owner_id: i64, from: i64, oids: &[String]) -> Result<u64> {
        if oids.is_empty() {
            return Ok(0);
        }
        let (bytes,): (i64,) = sqlx::query_as(concat!(
            "SELECT COALESCE(SUM(",
            file_bytes!("l.size"),
            "), 0) FROM lfs_objects l
             WHERE l.repo_id = ?1 AND l.oid IN (SELECT value FROM json_each(?2))
               AND NOT EXISTS (SELECT 1 FROM lfs_objects o JOIN repositories r ON r.id = o.repo_id
                               WHERE o.oid = l.oid AND r.owner_id = ?3)",
        ))
        .bind(from)
        .bind(serde_json::to_string(oids).map_err(anyhow::Error::from)?)
        .bind(owner_id)
        .fetch_one(&self.db)
        .await?;
        Ok(bytes.max(0) as u64)
    }

    /// Records how much space a repository and its wiki take on disk, one
    /// at a time: what's recorded last mustn't have been measured before
    /// something came that the others saw.
    pub(crate) async fn measure_repo(&self, repo_id: i64) -> Result<()> {
        let _turn = self.measuring.of(repo_id).lock_owned().await;
        let paths = [self.config.repo_path(repo_id), self.wiki_path(repo_id)];
        let bytes = tokio::task::spawn_blocking(move || paths.iter().map(|p| repo_size(p)).sum::<u64>())
            .await
            .map_err(anyhow::Error::from)?;
        sqlx::query("UPDATE repositories SET disk_bytes = ?2 WHERE id = ?1")
            .bind(repo_id)
            .bind(bytes.min(i64::MAX as u64) as i64)
            .execute(&self.db)
            .await?;
        Ok(())
    }
}

/// The space that the repository at `path` takes (0 if it doesn't exist), as
/// the System page counts it. A fork's objects shared with its original
/// count for both: each account pays for what it stores. What's still
/// arriving doesn't count: it can be refused yet, and somebody else may
/// have to pay for it, whose storage has room held for it.
pub(crate) fn repo_size(path: &Path) -> u64 {
    let unfinished = |inner: &Path| inner.strip_prefix(path).is_ok_and(keel_git::is_unfinished);
    crate::system::disk_usage_without(path, &mut std::collections::HashSet::new(), &unfinished)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::{Config, Repo};

    /// As if what the account `owner_id` stores were being added up, until
    /// it's dropped.
    pub(crate) async fn adding_up(core: &Core, owner_id: i64) -> impl Sized + use<> {
        let counting = {
            let mut accounts = core.storage.accounts();
            let account = accounts.entry(owner_id).or_default();
            account.counted = None;
            account.counting.clone()
        };
        counting.lock_owned().await
    }

    async fn limited(quota: u64, max_repos: u64) -> (Core, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let config = Config {
            data_dir: dir.path().to_owned(),
            quota_bytes: Some(quota),
            max_repos: Some(max_repos),
            ..Config::default()
        };
        (Core::open(config).await.unwrap(), dir)
    }

    #[tokio::test]
    async fn repository_limit() {
        let (core, _dir) = limited(1 << 30, 2).await;
        let ada = core.register("ada", "ada@example.com", "password1").await.unwrap();
        let bob = core.register("bob", "bob@example.com", "password1").await.unwrap();
        assert!(ada.is_admin && !bob.is_admin);
        for name in ["a", "b", "c"] {
            core.create_repo(&ada, name, "", false).await.unwrap();
        }
        let source = core.create_repo(&bob, "a", "", false).await.unwrap();
        core.create_repo(&bob, "b", "", false).await.unwrap();
        let e = core.create_repo(&bob, "c", "", false).await.unwrap_err();
        assert!(matches!(&e, Error::Invalid(m) if m.contains("already has 2 repositories")), "{e:?}");
        let theirs = core.repo("ada", "a").await.unwrap().unwrap();
        assert!(core.fork_repo(&theirs, &bob, "fork").await.is_err());
        // Organizations have their own limit, and don't multiply it.
        let org = core.create_org(&bob, "team").await.unwrap();
        core.create_org(&bob, "team2").await.unwrap();
        assert!(core.create_org(&bob, "team3").await.is_err());
        // They count for whoever created them, not for somebody who was
        // made an owner.
        let eve = core.register("eve", "eve@example.com", "password1").await.unwrap();
        core.set_org_member(&org, "eve", crate::OrgRole::Owner).await.unwrap();
        core.remove_org_member(&org, bob.id).await.unwrap();
        assert!(core.create_org(&bob, "team3").await.is_err());
        core.create_org(&eve, "eves").await.unwrap();
        core.create_org(&eve, "eves2").await.unwrap();
        assert!(core.create_org(&eve, "eves3").await.is_err());
        core.set_org_member(&org, "bob", crate::OrgRole::Owner).await.unwrap();
        core.create_repo(&org, "one", "", false).await.unwrap();
        core.create_repo(&org, "two", "", false).await.unwrap();
        assert!(core.transfer_repo(&source, &bob, &org).await.is_err());
        core.delete_repo(&source).await.unwrap();
        core.create_repo(&bob, "c", "", false).await.unwrap();
    }

    #[tokio::test]
    async fn repository_limit_for_repositories_made_at_once() {
        let (core, _dir) = limited(1 << 30, 1).await;
        core.register("ada", "ada@example.com", "password1").await.unwrap();
        let bob = core.register("bob", "bob@example.com", "password1").await.unwrap();
        // Each can pass the first check before the other is added.
        let (a, b) = tokio::join!(core.create_repo(&bob, "a", "", false), core.create_repo(&bob, "b", "", false));
        assert!(a.is_ok() != b.is_ok(), "{a:?} {b:?}");
        assert_eq!(core.repos_of(bob.id, Some(&bob)).await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn storage_quota() {
        let (core, _dir) = limited(1 << 20, 10).await;
        let ada = core.register("ada", "ada@example.com", "password1").await.unwrap();
        let bob = core.register("bob", "bob@example.com", "password1").await.unwrap();
        let repo = core.create_repo(&bob, "engine", "", false).await.unwrap();
        let other = core.create_repo(&bob, "other", "", false).await.unwrap();
        let git = core.storage_used(bob.id).await.unwrap();
        assert!(git > 0, "they count from the start");
        core.check_storage(bob.id, 1).await.unwrap();
        // Large files count once, however many repositories have them.
        let oid = "b".repeat(64);
        core.lfs_link(repo.id, &oid, 600 << 10).await.unwrap();
        core.lfs_link(other.id, &oid, 600 << 10).await.unwrap();
        assert_eq!(core.storage_used(bob.id).await.unwrap(), git + (600 << 10));
        core.count_again();
        let e = core.check_storage(bob.id, 500 << 10).await.unwrap_err();
        assert!(matches!(&e, Error::Invalid(m) if m.contains("bob is out of storage")), "{e:?}");
        core.lfs_link(other.id, &"c".repeat(64), 500 << 10).await.unwrap();
        core.count_again();
        assert_eq!(core.storage_room(bob.id, 1).await.unwrap(), Some(0));
        // Pushes are refused once the account is full.
        let target = core.git_target("bob", "engine").await.unwrap().unwrap();
        let pusher = crate::Pusher::Password(bob.id);
        assert!(matches!(core.git_session(&target, Some(&pusher)).await, Err(Error::Invalid(_))));
        assert!(core.git_session(&target, None).await.unwrap().is_some(), "reading still works");
        // Administrators have no limit.
        assert_eq!(core.storage_room(ada.id, 1).await.unwrap(), None);
        core.check_storage(ada.id, 1 << 40).await.unwrap();
    }

    /// Bob, who isn't an administrator, with a repository.
    async fn bob(core: &Core) -> (User, Repo) {
        core.register("ada", "ada@example.com", "password1").await.unwrap();
        let bob = core.register("bob", "bob@example.com", "password1").await.unwrap();
        let repo = core.create_repo(&bob, "engine", "", false).await.unwrap();
        (bob, repo)
    }

    /// How much room Bob has, added up now.
    async fn left(core: &Core, bob: &User) -> u64 {
        core.storage_room(bob.id, u64::MAX).await.unwrap().unwrap()
    }

    #[test]
    fn small_files_take_a_block() {
        for (size, bytes) in [(0, 4096), (1, 4096), (4096, 4096), (4097, 8192), (1 << 30, 1 << 30)] {
            assert_eq!(file_bytes(size), bytes);
        }
        assert!(file_bytes(u64::MAX) > 1 << 63);
    }

    #[tokio::test]
    async fn small_files_count_as_blocks() {
        let (core, _dir) = limited(1 << 20, 10).await;
        let (bob, repo) = bob(&core).await;
        let before = core.storage_used(bob.id).await.unwrap();
        for n in 0..10 {
            core.lfs_link(repo.id, &format!("{n:064}"), n * 1000).await.unwrap();
        }
        // The ones with 5000 to 8000 bytes take two, and that with 9000
        // three.
        let blocks = 5 + 4 * 2 + 3;
        assert_eq!(core.storage_used(bob.id).await.unwrap(), before + blocks * 4096);
        sqlx::query("INSERT INTO releases (repo_id, tag, created_at) VALUES (?1, 'v1', 0)").bind(repo.id).execute(&core.db).await.unwrap();
        for (name, size) in [("a", 0), ("b", 5000)] {
            sqlx::query("INSERT INTO release_assets (release_id, name, size, content_type, created_at) SELECT id, ?1, ?2, '', 0 FROM releases")
                .bind(name)
                .bind(size)
                .execute(&core.db)
                .await
                .unwrap();
        }
        assert_eq!(core.storage_used(bob.id).await.unwrap(), before + (blocks + 3) * 4096);
        assert_eq!(core.repo_storage(repo.id, true).await.unwrap(), core.repo_storage(repo.id, false).await.unwrap() + 3 * 4096);
    }

    /// So what's recorded last was measured last, too.
    #[tokio::test]
    async fn measured_one_at_a_time() {
        let (core, _dir) = limited(1 << 20, 10).await;
        let (_, repo) = bob(&core).await;
        let path = core.config.repo_path(repo.id);
        // Somebody measures it, and then something comes.
        let turn = core.measuring.of(repo.id).lock_owned().await;
        let next = tokio::spawn({
            let core = core.clone();
            async move { core.measure_repo(repo.id).await }
        });
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        std::fs::write(path.join("objects/new"), vec![b'x'; 9000]).unwrap();
        drop(turn);
        next.await.unwrap().unwrap();
        let (recorded,): (i64,) =
            sqlx::query_as("SELECT disk_bytes FROM repositories WHERE id = ?1").bind(repo.id).fetch_one(&core.db).await.unwrap();
        assert_eq!(recorded as u64, repo_size(&path) + repo_size(&core.wiki_path(repo.id)));
    }

    /// keel was stopped after something came, and before that was measured.
    #[tokio::test]
    async fn measured_when_it_starts() {
        let (core, _dir) = limited(1 << 20, 10).await;
        let (_, repo) = bob(&core).await;
        sqlx::query("UPDATE repositories SET disk_bytes = 7").execute(&core.db).await.unwrap();
        core.tidy_repos().await.unwrap();
        let (recorded,): (i64,) = sqlx::query_as("SELECT disk_bytes FROM repositories").fetch_one(&core.db).await.unwrap();
        assert_eq!(recorded as u64, repo_size(&core.repo_path(&repo)));
    }

    /// It has room held for it, maybe in somebody else's storage, and can be
    /// refused.
    #[tokio::test]
    async fn what_is_still_arriving_isnt_measured() {
        let (core, _dir) = limited(1 << 20, 10).await;
        let (_, repo) = bob(&core).await;
        let path = core.config.repo_path(repo.id);
        let before = repo_size(&path);
        let put = |name: &str| {
            let file = path.join(name);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, vec![b'x'; 100_000]).unwrap();
        };
        for name in [
            "incoming.git/objects/pack/pack-1.pack",
            "incoming-abc/objects/pack/tmp_pack_abc",
            "objects/tmp_object_git2_abc",
            "objects/pack/tmp_pack_abc",
            "objects/pack/.tmp-1-pack-1.pack",
        ] {
            put(name);
            assert_eq!(repo_size(&path), before, "{name}");
        }
        // A push that's stopped leaves its own there, for whoever pushed.
        let pushed = "objects/tmp_objdir-incoming-abc/pack/tmp_pack_abc";
        let arrived = [pushed, "objects/pack/pack-1.pack", "objects/pack/pack-1.idx", "objects/ab/c", "incoming"];
        for (n, name) in arrived.into_iter().enumerate() {
            put(name);
            let bytes = repo_size(&path);
            assert!(bytes >= before + (n as u64 + 1) * 100_000, "{name}: {before} {bytes}");
        }
    }

    #[tokio::test]
    async fn what_is_on_its_way_takes_room() {
        let (core, _dir) = limited(1 << 20, 10).await;
        let (bob, repo) = bob(&core).await;
        let all = left(&core, &bob).await;
        let most = all * 2 / 3;
        let one = core.reserve_storage(bob.id, most).await.unwrap();
        assert!(core.reserve_repo_storage(repo.id, most).await.is_err());
        assert_eq!(left(&core, &bob).await, all - most);
        // It can grow into what's left, and not further.
        let two = core.reserve_storage(bob.id, 1).await.unwrap();
        core.hold_storage(&two, 1000).await.unwrap();
        core.hold_storage(&two, 10).await.unwrap();
        assert_eq!(left(&core, &bob).await, all - most - 1000);
        assert!(core.hold_storage(&two, most).await.is_err());
        assert_eq!(two.hold(all), Err(all - most));
        two.hold(all - most).unwrap();
        assert_eq!(left(&core, &bob).await, 0);
        // Whatever doesn't come leaves its room to others.
        drop(two);
        assert_eq!(left(&core, &bob).await, all - most);

        // What came counts at once, and once it's added up, not twice.
        core.lfs_link(repo.id, &"a".repeat(64), most / 4096 * 4096).await.unwrap();
        one.stored();
        assert_eq!(core.storage_counted(bob.id, COUNTED_FOR).await.unwrap(), (1 << 20) - (all - most));
        assert!(core.reserve_storage(bob.id, most).await.is_err());
        core.count_again();
        assert_eq!(left(&core, &bob).await, all - most / 4096 * 4096);
        drop(one);
        assert_eq!(left(&core, &bob).await, all - most / 4096 * 4096);

        // Before something is refused, it's added up again: there may be
        // room by now.
        sqlx::query("DELETE FROM lfs_objects").execute(&core.db).await.unwrap();
        for account in core.storage.accounts().values_mut() {
            account.counted = account.counted.map(|(bytes, at)| (bytes, at.checked_sub(2 * JUST_NOW).unwrap()));
        }
        let again = core.reserve_storage(bob.id, most).await.unwrap();
        // If the repository went to somebody else, it's their storage that
        // it needs.
        let team = core.create_org(&bob, "team").await.unwrap();
        sqlx::query("UPDATE repositories SET owner_id = ?1").bind(team.id).execute(&core.db).await.unwrap();
        let theirs = core.for_owner_now(repo.id, again, 4096).await.unwrap();
        assert_eq!((theirs.owner_id, theirs.bytes.load(Ordering::Relaxed)), (team.id, 4096));
        core.count_again();
        assert_eq!(left(&core, &bob).await, 1 << 20);
    }

    /// What's copied is what has to fit, not what the source counts for its
    /// owner.
    #[tokio::test]
    async fn copies_need_the_room_they_take() {
        let (core, _dir) = limited(1 << 20, 10).await;
        let (bob, source) = bob(&core).await;
        let eve = core.register("eve", "eve@example.com", "password1").await.unwrap();
        let oid = "a".repeat(64);
        let pointer = format!("version https://git-lfs.github.com/spec/v1\noid sha256:{oid}\nsize 500000\n");
        let files = move |g: &keel_git::GitRepo| {
            let (noise, who) = (crate::pulls::tests::noise(1, 600_000), keel_git::Identity::new("bob", "bob@example.com"));
            g.commit_files("main", None, &[("big.bin", Some(pointer.as_bytes())), ("noise", Some(&noise))], "big", &who)
        };
        core.git(source.id, files).await.unwrap();
        core.lfs_link(source.id, &oid, 500_000).await.unwrap();
        core.set_template(source.id, true).await.unwrap();
        let source = core.repo_by_id(source.id).await.unwrap().unwrap();
        core.measure_repo(source.id).await.unwrap();
        // As if there were pull requests with the same commits.
        let issue = core.create_issue(source.id, &bob, "Big", "").await.unwrap();
        sqlx::query("INSERT INTO pull_copies (issue_id, repo_id, bytes) VALUES (?1, ?2, 1 << 20)")
            .bind(issue.id)
            .bind(source.id)
            .execute(&core.db)
            .await
            .unwrap();
        assert_eq!(core.repo_storage(source.id, false).await.unwrap(), file_bytes(500_000));

        let refused = async |left: &str| {
            let forked = core.fork_repo(&source, &eve, "copy").await;
            for copied in [forked, core.generate_repo(&source, &eve, &eve, "copy", "", false, false).await] {
                let why = copied.unwrap_err().to_string();
                let expected = format!("eve is out of storage: this takes more than the {left} of 1 MiB that are left");
                assert!(why.starts_with(&expected), "{why}");
            }
        };
        refused("1.0").await;
        assert!(core.repos_of(eve.id, Some(&eve)).await.unwrap().is_empty());
        assert_eq!(left(&core, &eve).await, 1 << 20, "nothing is held any more");
        // Without the large file there's room for one.
        sqlx::query("DELETE FROM lfs_objects").execute(&core.db).await.unwrap();
        core.fork_repo(&source, &eve, "one").await.unwrap();
        refused("0.3").await;
    }

    #[tokio::test]
    async fn copies_made_at_once() {
        let (core, _dir) = limited(1 << 20, 10).await;
        let (bob, _) = bob(&core).await;
        let eve = core.register("eve", "eve@example.com", "password1").await.unwrap();
        // Of repositories of which two don't fit. (A Git LFS file counts
        // once, so each has another.)
        let mut theirs = Vec::new();
        for n in 1..=2 {
            let repo = core.create_repo(&eve, &format!("engine{n}"), "", false).await.unwrap();
            let (oid, size) = (format!("{n:064}"), 400_000);
            let pointer = format!("version https://git-lfs.github.com/spec/v1\noid sha256:{oid}\nsize {size}\n");
            let who = keel_git::Identity::new("eve", "eve@example.com");
            let files = move |g: &keel_git::GitRepo| g.commit_files("main", None, &[("big.bin", Some(pointer.as_bytes()))], "big", &who);
            core.git(repo.id, files).await.unwrap();
            core.lfs_link(repo.id, &oid, size).await.unwrap();
            theirs.push(repo);
        }
        let [a, b] = &theirs[..] else { unreachable!() };
        let filler = core.reserve_storage(bob.id, left(&core, &bob).await - 600_000).await.unwrap();
        let (one, two) = tokio::join!(core.fork_repo(a, &bob, "one"), core.fork_repo(b, &bob, "two"));
        let full = |e: Option<Error>| matches!(e, Some(Error::Invalid(m)) if m.contains("out of storage"));
        assert!(one.is_ok() != two.is_ok(), "{one:?} {two:?}");
        assert!(full(one.err()) || full(two.err()));

        // Nor when they are handed over.
        let team = core.create_org(&eve, "team").await.unwrap();
        let other = core.reserve_storage(team.id, left(&core, &team).await - 600_000).await.unwrap();
        let (one, two) = tokio::join!(core.transfer_repo(a, &eve, &team), core.transfer_repo(b, &eve, &team));
        let (one, two) = (one.map(drop), two.map(drop));
        assert!(one.is_ok() != two.is_ok(), "{one:?} {two:?}");
        assert!(full(one.err()) || full(two.err()));
        drop((filler, other));
    }
}
