//! The commits of pull requests from forks. Reviewing and merging need them
//! in the repository the pull request is for, so they are copied there:
//! when it's opened, and in the background when there are new ones. That
//! happens once, however many people look at the pull request, and for a few
//! pull requests at a time. Until it's done, or if it can't be done, pages
//! show what was copied before.
//!
//! What was copied counts towards the storage of whoever opened the pull
//! request, until it's merged (the table `pull_copies`) or, if it's deleted,
//! until git has deleted the commits (see `deleted_pulls`).

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use keel_git::{GitRepo, Oid, Repacked};
use tokio::sync::{OwnedMutexGuard, Semaphore, SemaphorePermit, watch};
use tokio::time::Instant;

use crate::issues::ensure_unarchived;
use crate::per_id::PerId;
use crate::pulls::{PullRequest, private_into_public, pull_ref};
use crate::{Access, Core, Error, Issue, Reservation, Result, invalid, now};

/// How many pull requests' commits are copied at once. Each takes a core
/// and the disk.
const AT_ONCE: usize = 2;

/// Longest that copying those of one may take.
const COPY_TIME: Duration = Duration::from_secs(120);

/// How long a page waits for commits that are being copied. Most take less.
const PAGE_WAITS: Duration = Duration::from_secs(2);

/// How long opening a pull request waits for its turn.
const OPENING_WAITS: Duration = Duration::from_secs(30);

/// How long after commits couldn't be copied it's tried again.
const RETRY_AFTER: Duration = Duration::from_secs(600);

/// Commits that nothing refers to any more are gone this many seconds
/// after they were copied, once everything was packed again: they're found
/// within a week, set aside for two, and deleted within another one (see
/// [`keel_git::repack_if_due`]).
pub(crate) const LEFTOVERS_KEPT: i64 = 29 * 86_400;

/// Where the branches of an open pull request are, as far as the repository
/// it's for has their commits.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PullTips {
    /// `None` if the branch was deleted.
    pub base: Option<Oid>,
    /// `None` if the branch was deleted, or if its commits may not be
    /// copied any more (its repository was made private, say).
    pub head: Option<Oid>,
    /// Why `head` isn't the newest commit of the fork it's in, if so.
    pub behind: Option<Behind>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Behind {
    /// The newer commits are being copied.
    Copying,
    /// They couldn't be copied; why, as part of a sentence.
    Failed(Arc<str>),
}

impl Behind {
    /// For people who look at the pull request.
    pub fn message(&self) -> String {
        match self {
            Self::Copying => "New commits are being copied from the fork. Reload the page in a moment.".into(),
            Self::Failed(why) => format!("The fork has new commits that couldn’t be copied: {why}."),
        }
    }
}

pub(crate) struct ForkCopies {
    /// Whoever opened several pull requests has the commits of one copied
    /// at a time, so that nobody takes all turns.
    authors: PerId<tokio::sync::Mutex<()>>,
    slots: Semaphore,
    /// The pull requests (ids of their issues) whose commits are being
    /// copied, or wait for their turn.
    under_way: Mutex<HashMap<i64, Copying>>,
    /// Why a commit of a pull request couldn't be copied lately.
    failed: moka::sync::Cache<(i64, Oid), Arc<str>>,
}

struct Copying {
    /// It doesn't wait any more.
    has_turn: bool,
    /// What's received ends when it's over.
    over: watch::Receiver<()>,
}

impl Default for ForkCopies {
    fn default() -> Self {
        Self {
            authors: PerId::default(),
            slots: Semaphore::new(AT_ONCE),
            under_way: Mutex::default(),
            failed: moka::sync::Cache::builder().max_capacity(10_000).time_to_live(RETRY_AFTER).build(),
        }
    }
}

impl ForkCopies {
    fn under_way(&self) -> MutexGuard<'_, HashMap<i64, Copying>> {
        self.under_way.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Whether a pull request's commits are being copied. Whoever still waits
    /// for their turn doesn't count: they look at it again then.
    pub(crate) fn is_copying(&self, issue_id: i64) -> bool {
        self.under_way().get(&issue_id).is_some_and(|copying| copying.has_turn)
    }

    /// Waits until fewer than [`AT_ONCE`] others are copied, and none of
    /// `author`'s.
    async fn turn(&self, author: i64) -> CopyTurn<'_> {
        let own = self.authors.of(author).lock_owned().await;
        (own, self.slots.acquire().await.expect("never closed"))
    }

    /// [`turn`](Self::turn) for a pull request that `author` is opening.
    pub(crate) async fn turn_to_open(&self, author: i64) -> Result<CopyTurn<'_>> {
        let turn = tokio::time::timeout(OPENING_WAITS, self.turn(author)).await;
        turn.map_err(|_| Error::Busy("Too many commits are being copied at the moment. Try again in a minute.".into()))
    }
}

/// Lasts until it's dropped.
type CopyTurn<'a> = (OwnedMutexGuard<()>, SemaphorePermit<'a>);

/// Held while a pull request's commits are copied. When it's dropped, also
/// after a panic, those who wait for it go on.
struct UnderWay {
    copies: Arc<ForkCopies>,
    issue_id: i64,
    _over: watch::Sender<()>,
}

impl UnderWay {
    fn begins(&self) {
        if let Some(copying) = self.copies.under_way().get_mut(&self.issue_id) {
            copying.has_turn = true;
        }
    }
}

impl Drop for UnderWay {
    fn drop(&mut self) {
        self.copies.under_way().remove(&self.issue_id);
    }
}

impl Core {
    /// Where the branches of an open pull request are. If the head is in a
    /// fork that has newer commits than were copied, has them copied and
    /// waits for it a moment.
    pub async fn pull_tips(&self, issue: &Issue, pull: &PullRequest) -> Result<PullTips> {
        self.pull_tips_by(issue, pull, Some(Instant::now() + PAGE_WAITS)).await
    }

    /// [`pull_tips`](Self::pull_tips), waiting for new commits until
    /// `deadline`, or without one until they are copied or can't be.
    pub(crate) async fn pull_tips_by(&self, issue: &Issue, pull: &PullRequest, deadline: Option<Instant>) -> Result<PullTips> {
        let mut tips = self.known_tips(issue, pull).await?;
        if !pull.is_cross_repo(issue) || pull.left_behind(issue) {
            return Ok(tips);
        }
        // Again if there were more commits when it was over.
        for _ in 0..4 {
            let Some(newest) = self.fork_tip(issue, pull).await? else {
                return Ok(PullTips { head: None, ..tips });
            };
            if tips.head == Some(newest) {
                return Ok(tips);
            }
            if let Some(why) = self.why_not_copied(issue, newest).await? {
                return Ok(PullTips { behind: Some(Behind::Failed(why)), ..tips });
            }
            if deadline.is_some_and(|d| d <= Instant::now()) {
                break;
            }
            // What's received never changes, but fails when it's over.
            let mut copying = self.copy_soon(issue);
            let _ = match deadline {
                Some(deadline) => tokio::time::timeout_at(deadline, copying.changed()).await.is_ok(),
                None => copying.changed().await.is_ok(),
            };
            tips = self.known_tips(issue, pull).await?;
        }
        Ok(PullTips { behind: Some(Behind::Copying), ..tips })
    }

    /// Where the branches are, without looking for new commits in a fork.
    pub(crate) async fn known_tips(&self, issue: &Issue, pull: &PullRequest) -> Result<PullTips> {
        let (base, head, number) = (pull.base_ref.clone(), pull.head_ref.clone(), issue.number);
        let in_fork = pull.is_cross_repo(issue);
        self.git(issue.repo_id, move |g| {
            let head = if in_fork { g.ref_tip(&pull_ref(number)) } else { g.branch_tip(&head) };
            Ok(PullTips { base: g.branch_tip(&base), head, behind: None })
        })
        .await
    }

    /// Why commit `newest` of a pull request's fork isn't copied, if there's
    /// no use in trying.
    async fn why_not_copied(&self, issue: &Issue, newest: Oid) -> Result<Option<Arc<str>>> {
        match ensure_unarchived(&self.db, issue.repo_id).await {
            Err(Error::Invalid(_)) => Ok(Some("this repository is archived".into())),
            Err(e) => Err(e),
            Ok(()) => Ok(self.fork_copies.failed.get(&(issue.id, newest))),
        }
    }

    /// The commit that the head branch of a pull request from a fork is at.
    /// `None` if it's gone, or if its commits may not be copied any more.
    async fn fork_tip(&self, issue: &Issue, pull: &PullRequest) -> Result<Option<Oid>> {
        let Some(fork) = pull.head_repo_id else { return Ok(None) };
        if !self.may_copy_head(issue, fork).await? {
            return Ok(None);
        }
        let (path, branch) = (self.config.repo_path(fork), pull.head_ref.clone());
        // A fork whose folder is gone counts as a deleted branch.
        let read = tokio::task::spawn_blocking(move || GitRepo::open(&path).ok()?.branch_tip(&branch));
        Ok(read.await.map_err(anyhow::Error::from)?)
    }

    /// Whether commits may still be copied from the fork of a pull request.
    /// Access was checked when it was opened, but may be gone since: a
    /// private fork's commits only go into a private repository, and only
    /// while the author can still read the fork. Otherwise it counts as
    /// deleted.
    async fn may_copy_head(&self, issue: &Issue, fork: i64) -> Result<bool> {
        let Some(head) = self.repo_by_id(fork).await? else { return Ok(false) };
        if !head.is_private {
            return Ok(true);
        }
        let Some(base) = self.repo_by_id(issue.repo_id).await? else { return Ok(false) };
        if private_into_public(&base, &head) {
            return Ok(false);
        }
        let author = match issue.author_id {
            Some(id) => self.user_by_id(id).await?.filter(|u| !u.disabled),
            None => None,
        };
        Ok(self.access(&head, author.as_ref()).await? >= Access::Read)
    }

    /// Has the newest commits of a pull request's fork copied, unless that's
    /// under way. What's returned ends when it's over.
    fn copy_soon(&self, issue: &Issue) -> watch::Receiver<()> {
        let mut under_way = self.fork_copies.under_way();
        if let Some(copying) = under_way.get(&issue.id) {
            return copying.over.clone();
        }
        let (over, copying) = watch::channel(());
        under_way.insert(issue.id, Copying { has_turn: false, over: copying.clone() });
        drop(under_way);
        let held = UnderWay { copies: self.fork_copies.clone(), issue_id: issue.id, _over: over };
        let (core, repo_id, number, author) = (self.clone(), issue.repo_id, issue.number, issue.author_id);
        tokio::spawn(async move {
            let _turn = core.fork_copies.turn(author.unwrap_or_default()).await;
            held.begins();
            if let Err(e) = core.copy_newest(repo_id, number).await {
                tracing::warn!(repo = repo_id, "copying the commits of pull request #{number}: {e}");
            }
        });
        copying
    }

    /// Copies the newest commits of an open pull request's fork.
    async fn copy_newest(&self, repo_id: i64, number: i64) -> Result<()> {
        // As things are now: it may have waited for its turn.
        let Some(issue) = self.issue(repo_id, number).await?.filter(Issue::is_open) else { return Ok(()) };
        let Some(pull) = self.pull(issue.id).await? else { return Ok(()) };
        let (Some(fork), Some(tip)) = (pull.head_repo_id, self.fork_tip(&issue, &pull).await?) else { return Ok(()) };
        let known = self.known_tips(&issue, &pull).await?.head;
        if known == Some(tip) {
            return Ok(());
        }
        let copied = async {
            let copied = self.copy_from_fork(fork, repo_id, issue.author_id, tip, known).await?;
            self.git(repo_id, move |g| g.update_ref(&pull_ref(number), Some(tip), None)).await?;
            Ok(copied)
        };
        let (bytes, room) = match copied.await {
            Ok(copied) => copied,
            Err(Error::Invalid(why)) => {
                self.fork_copies.failed.insert((issue.id, tip), why.into());
                return Ok(());
            }
            Err(e) => {
                let why = "something went wrong, which the server’s log says more about";
                self.fork_copies.failed.insert((issue.id, tip), why.into());
                return Err(e);
            }
        };
        // Whoever asked for them may have been a visitor: that there are new
        // commits is still to be announced.
        self.sync_unless_pushed(fork, pull.head_ref);
        self.count_copy(&self.db, issue.id, bytes).await?;
        room.stored();
        self.copied_into(repo_id);
        Ok(())
    }

    /// Once commits were copied into `repo_id`: measures it again and packs
    /// it if that's due, in the background. Each copy is a pack of its own.
    pub(crate) fn copied_into(&self, repo_id: i64) {
        let core = self.clone();
        tokio::spawn(async move {
            core.count_arrived(repo_id, None).await;
            core.repack(repo_id, core.config.repo_path(repo_id)).await;
            core.remove_files_if_gone(repo_id).await;
        });
    }

    /// Copies commit `tip` of the repository `fork`, with all that
    /// `repo_id` doesn't have of it yet, into that one: for a pull request
    /// that `author` opened, whose head was at `known` before. Refs stay as
    /// they are. Returns how many bytes it takes, and the room held for them
    /// in the author's storage until they are [counted](Self::count_copy);
    /// if it can't be done, [`Error::Invalid`] says why, as part of a
    /// sentence.
    pub(crate) async fn copy_from_fork(
        &self,
        fork: i64,
        repo_id: i64,
        author: Option<i64>,
        tip: Oid,
        known: Option<Oid>,
    ) -> Result<(u64, Reservation)> {
        let Some(author) = author else {
            return invalid("whoever opened the pull request has no account any more");
        };
        let room = self.reserve_growing(author, 0).await?;
        let (from, into) = (self.config.repo_path(fork), self.config.repo_path(repo_id));
        let copy = move || {
            let fits = |bytes| room.hold(bytes).map_err(|most| keel_git::Error::TooLarge(format!("they take more than {most} bytes")));
            let bytes = keel_git::copy_commits(&from, &into, tip, known.as_slice(), COPY_TIME, fits)?;
            Ok((bytes, room))
        };
        match tokio::task::spawn_blocking(copy).await.map_err(anyhow::Error::from)? {
            Err(keel_git::Error::TooLarge(_)) => {
                let name = self.user_by_id(author).await?.map(|u| u.username).unwrap_or_default();
                invalid(format!("they take more storage than {name} has left"))
            }
            Err(keel_git::Error::TimedOut) => invalid("it takes too long"),
            Err(e @ keel_git::Error::NoMemory) => invalid(e.to_string()),
            copied => Ok(copied?),
        }
    }

    /// Counts `bytes` of copied commits towards the storage of whoever
    /// opened the pull request `issue_id`.
    pub(crate) async fn count_copy<'c>(&self, db: impl sqlx::SqliteExecutor<'c>, issue_id: i64, bytes: u64) -> Result<()> {
        if bytes == 0 {
            return Ok(());
        }
        sqlx::query(
            "INSERT INTO pull_copies (issue_id, repo_id, user_id, bytes, copied_at)
             SELECT id, repo_id, author_id, ?2, ?3 FROM issues WHERE id = ?1 AND state != 'merged'
             ON CONFLICT (issue_id) DO UPDATE SET bytes = bytes + excluded.bytes, copied_at = excluded.copied_at",
        )
        .bind(issue_id)
        .bind(bytes.min(i64::MAX as u64) as i64)
        .bind(now())
        .execute(db)
        .await?;
        Ok(())
    }

    /// Measures again how much space the commits of pull requests from
    /// forks take in `repo_id`, where that can have changed: when
    /// everything was packed again, those that were replaced long ago are
    /// gone. Also measures those that never were.
    pub(crate) async fn recount_copies(&self, repo_id: i64, repacked: Repacked) -> Result<()> {
        let cleaned = repacked == Repacked::Everything;
        let until = if cleaned { now() - LEFTOVERS_KEPT } else { 0 };
        let due: Vec<(i64, i64, i64)> = sqlx::query_as(
            "SELECT c.issue_id, c.copied_at, i.number FROM pull_copies c JOIN issues i ON i.id = c.issue_id
             WHERE c.repo_id = ?1 AND c.copied_at <= ?2",
        )
        .bind(repo_id)
        .bind(until)
        .fetch_all(&self.db)
        .await?;
        for (issue_id, copied_at, number) in due {
            let bytes = self.git(repo_id, move |g| g.bytes_only_in(&pull_ref(number))).await?;
            // Unless more were copied meanwhile.
            sqlx::query("UPDATE pull_copies SET bytes = ?2, copied_at = ?3 WHERE issue_id = ?1 AND copied_at = ?4")
                .bind(issue_id)
                .bind(bytes.min(i64::MAX as u64) as i64)
                .bind((!cleaned).then(now))
                .bind(copied_at)
                .execute(&self.db)
                .await?;
        }
        Ok(())
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::pulls::tests::{Work, noise};
    use crate::{Config, Repo, User};

    /// Bob's repository with the file `a`, Eve's fork of it, and Ada, who
    /// administers the server. Accounts have `quota` bytes.
    pub(crate) async fn forked(quota: u64) -> (Core, tempfile::TempDir, Work, [User; 3], Repo, Repo) {
        let dir = tempfile::tempdir().unwrap();
        let config = Config { data_dir: dir.path().to_owned(), quota_bytes: Some(quota), ..Config::default() };
        let core = Core::open(config).await.unwrap();
        let ada = core.register("ada", "ada@example.com", "password1").await.unwrap();
        let bob = core.register("bob", "bob@example.com", "password1").await.unwrap();
        let eve = core.register("eve", "eve@example.com", "password1").await.unwrap();
        let repo = core.create_repo(&bob, "engine", "", false).await.unwrap();
        let work = Work::new();
        work.push(&core, &repo, "main");
        let fork = core.fork_repo(&repo, &eve, "engine").await.unwrap();
        for id in [repo.id, fork.id] {
            core.measure_repo(id).await.unwrap();
        }
        (core, dir, work, [ada, bob, eve], repo, fork)
    }

    /// As if the newest commits of the pull request `issue` were being
    /// copied, until it's dropped.
    pub(crate) fn copying(core: &Core, issue: &Issue) -> impl Sized + use<> {
        let (sender, over) = watch::channel(());
        core.fork_copies.under_way().insert(issue.id, Copying { has_turn: false, over });
        let held = UnderWay { copies: core.fork_copies.clone(), issue_id: issue.id, _over: sender };
        assert!(!core.fork_copies.is_copying(issue.id), "it waits");
        held.begins();
        held
    }

    pub(crate) async fn has(core: &Core, repo: &Repo, commit: Oid) -> bool {
        core.git(repo.id, move |g| Ok(g.commit_summary(commit).is_ok())).await.unwrap()
    }

    /// Bytes counted for the pull request `issue`.
    async fn counted(core: &Core, issue: &Issue) -> Option<i64> {
        let row: Option<(i64,)> =
            sqlx::query_as("SELECT bytes FROM pull_copies WHERE issue_id = ?1").bind(issue.id).fetch_optional(&core.db).await.unwrap();
        row.map(|(bytes,)| bytes)
    }

    /// A pull request can't be deleted from when they have their turn until
    /// they are counted.
    #[tokio::test]
    async fn when_they_are_being_copied() {
        let (core, _dir, work, [_, _, eve], repo, fork) = forked(50 << 20).await;
        work.branch("one", "main");
        work.commit("b", "1");
        work.push(&core, &fork, "one");
        let issue = core.create_pull(&repo, &eve, "One", "", "main", &fork, "one", false).await.unwrap();
        let newer = work.commit("c", "1");
        work.push(&core, &fork, "one");
        let nothing_is_written = core.write_tx().await.unwrap();
        let mut copying = core.copy_soon(&issue);
        while !has(&core, &repo, newer).await {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(core.fork_copies.is_copying(issue.id));
        drop(nothing_is_written);
        assert!(copying.changed().await.is_err() && !core.fork_copies.is_copying(issue.id));
    }

    #[tokio::test]
    async fn they_count_towards_who_opened_it() {
        let (core, _dir, work, [_, bob, eve], repo, fork) = forked(2 << 20).await;
        work.branch("big", "main");
        let big = work.commit("big.bin", noise(1, 300 << 10));
        work.branch("huge", "main");
        let huge = work.commit("huge.bin", noise(2, 1200 << 10));
        work.push(&core, &fork, "big");
        work.push(&core, &fork, "huge");
        let used = async |who: &User| core.storage_used(who.id).await.unwrap() as i64;
        // Refs, folders and indexes take some space.
        let near = |a: i64, b: i64| (a - b).abs() < 40 << 10;
        // While they're packed in the background, which can still be under
        // way for the fork, they take up to twice the space.
        let started = std::time::Instant::now();
        let (bobs, eves) = loop {
            for r in [&repo, &fork] {
                core.repack(r.id, core.repo_path(r)).await;
                core.measure_repo(r.id).await.unwrap();
            }
            core.count_again();
            let (bobs, eves) = (used(&bob).await, used(&eve).await);
            if near(eves, bobs + (1500 << 10)) {
                break (bobs, eves);
            }
            assert!(started.elapsed() < Duration::from_secs(20), "{bobs} {eves}");
            // If that was done before the pushes, theirs isn't packed yet.
            work.git(&["-C", core.repo_path(&fork).to_str().unwrap(), "repack", "-q", "-a", "-d"]);
            tokio::time::sleep(Duration::from_millis(50)).await;
        };
        let settles_at = async |eves: i64, bobs: i64| {
            for _ in 0..200 {
                core.measure_repo(repo.id).await.unwrap();
                if near(used(&eve).await, eves) && near(used(&bob).await, bobs) {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            panic!("{} and {} instead of {eves} and {bobs}", used(&eve).await, used(&bob).await);
        };

        let issue = core.create_pull(&repo, &eve, "Big", "", "main", &fork, "big", false).await.unwrap();
        assert!(has(&core, &repo, big).await);
        let copied = counted(&core, &issue).await.unwrap();
        assert!(near(copied, 300 << 10), "{copied}");
        settles_at(eves + copied, bobs).await;

        // What Eve has no room for isn't copied: not for another one,
        let e = core.create_pull(&repo, &eve, "Huge", "", "main", &fork, "huge", false).await.unwrap_err();
        assert!(matches!(&e, Error::Invalid(m) if m.contains("more storage than eve has left")), "{e:?}");
        assert!(!has(&core, &repo, huge).await);
        // nor for the open one, which stays as it was.
        work.push(&core, &fork, "huge:big");
        let pull = core.pull(issue.id).await.unwrap().unwrap();
        for _ in 0..2 {
            let tips = core.pull_tips(&issue, &pull).await.unwrap();
            assert_eq!(tips.head, Some(big));
            assert!(matches!(&tips.behind, Some(Behind::Failed(why)) if why.contains("more storage")), "{tips:?}");
        }
        assert!(!has(&core, &repo, huge).await);
        let e = core.merge_pull(&repo, &issue, &bob, keel_git::MergeStyle::Merge, false, None).await.unwrap_err();
        assert!(matches!(&e, Error::Conflict(m) if m.contains("couldn’t be copied")), "{e:?}");

        // Whoever merges it takes it over, and needs the room.
        work.push(&core, &fork, "big");
        let filler = "a".repeat(64);
        core.lfs_link(repo.id, &filler, 1900 << 10).await.unwrap();
        core.count_again();
        let e = core.merge_pull(&repo, &issue, &bob, keel_git::MergeStyle::Merge, false, None).await.unwrap_err();
        assert!(matches!(&e, Error::Invalid(m) if m.contains("bob is out of storage")), "{e:?}");
        assert!(core.issue(repo.id, issue.number).await.unwrap().unwrap().is_open());
        core.unlink_lfs(repo.id, &[filler]).await.unwrap();
        core.count_again();
        core.merge_pull(&repo, &issue, &bob, keel_git::MergeStyle::Merge, false, None).await.unwrap();
        assert_eq!(counted(&core, &issue).await, None);
        settles_at(eves, bobs + copied).await;
    }

    #[tokio::test]
    async fn nobody_takes_all_turns() {
        let copies = ForkCopies::default();
        let waits = async |author| tokio::time::timeout(Duration::from_millis(50), copies.turn(author)).await.is_err();
        let first = copies.turn(1).await;
        assert!(waits(1).await, "their second one");
        let second = copies.turn(2).await;
        assert!(waits(3).await, "there are two at once");
        drop(first);
        assert!(!waits(3).await);
        assert!(!waits(1).await);
        drop(second);
    }

    #[tokio::test]
    async fn copied_once() {
        let (core, _dir, work, [_, _, eve], repo, fork) = forked(50 << 20).await;
        work.branch("topic", "main");
        work.commit("b", "1");
        work.push(&core, &fork, "topic");
        let issue = core.create_pull(&repo, &eve, "Add b", "", "main", &fork, "topic", false).await.unwrap();
        let pull = core.pull(issue.id).await.unwrap().unwrap();
        let before = counted(&core, &issue).await.unwrap();

        let new = work.commit("c.bin", noise(3, 2 << 20));
        work.push(&core, &fork, "topic");
        let views = (0..12).map(|_| {
            let (core, issue, pull) = (core.clone(), issue.clone(), pull.clone());
            tokio::spawn(async move { core.pull_tips_by(&issue, &pull, None).await.unwrap() })
        });
        for view in views.collect::<Vec<_>>() {
            let tips = view.await.unwrap();
            assert_eq!((tips.head, tips.behind), (Some(new), None));
        }
        let more = counted(&core, &issue).await.unwrap() - before;
        assert!((2 << 20..3 << 20).contains(&more), "{more}");
        assert!(core.fork_copies.under_way().is_empty());

        // Commits that were already there cost nothing.
        work.git(&["reset", "-q", "--hard", "HEAD~1"]);
        work.push(&core, &fork, "topic");
        let tips = core.pull_tips(&issue, &pull).await.unwrap();
        assert_eq!((tips.head, tips.behind), (Some(work.tip()), None));
        assert_eq!(counted(&core, &issue).await, Some(before + more), "the others are still there");

        // They are gone some time after everything was packed; until then
        // it's not worth measuring.
        core.recount_copies(repo.id, Repacked::Everything).await.unwrap();
        assert_eq!(counted(&core, &issue).await, Some(before + more));
        let long_ago = now() - LEFTOVERS_KEPT - 1;
        sqlx::query("UPDATE pull_copies SET copied_at = ?1").bind(long_ago).execute(&core.db).await.unwrap();
        core.recount_copies(repo.id, Repacked::Loose).await.unwrap();
        assert_eq!(counted(&core, &issue).await, Some(before + more));
        core.recount_copies(repo.id, Repacked::Everything).await.unwrap();
        let left = counted(&core, &issue).await.unwrap();
        assert!((1..=before).contains(&left), "{left}, {before} before");
        // That's exact, so it isn't measured again.
        sqlx::query("UPDATE pull_copies SET bytes = 7").execute(&core.db).await.unwrap();
        core.recount_copies(repo.id, Repacked::Everything).await.unwrap();
        assert_eq!(counted(&core, &issue).await, Some(7));
        // Those from before they were counted are, at the first opportunity.
        sqlx::query("UPDATE pull_copies SET bytes = 0, copied_at = 0").execute(&core.db).await.unwrap();
        core.recount_copies(repo.id, Repacked::Nothing).await.unwrap();
        assert_eq!(counted(&core, &issue).await, Some(left));
    }

    #[tokio::test]
    async fn archived_repositories_stay_as_they_are() {
        let (core, _dir, work, [_, bob, eve], repo, fork) = forked(50 << 20).await;
        work.branch("topic", "main");
        let old = work.commit("b", "1");
        work.push(&core, &fork, "topic");
        let issue = core.create_pull(&repo, &eve, "Add b", "", "main", &fork, "topic", false).await.unwrap();
        let pull = core.pull(issue.id).await.unwrap().unwrap();
        core.set_archived(repo.id, true, Some(bob.id)).await.unwrap();
        let new = work.commit("c", "1");
        work.push(&core, &fork, "topic");
        let tips = core.pull_tips(&issue, &pull).await.unwrap();
        assert_eq!((tips.head, tips.behind), (Some(old), Some(Behind::Failed("this repository is archived".into()))));
        assert!(!has(&core, &repo, new).await);
        work.branch("other", "main");
        let other = work.commit("d", "1");
        work.push(&core, &fork, "other");
        let e = core.create_pull(&repo, &eve, "Add d", "", "main", &fork, "other", false).await.unwrap_err();
        assert!(matches!(&e, Error::Invalid(m) if m.contains("archived")), "{e:?}");
        assert!(!has(&core, &repo, other).await);

        // What was pushed meanwhile comes in when it's in use again.
        core.set_archived(repo.id, false, Some(bob.id)).await.unwrap();
        let tips = core.pull_tips(&issue, &pull).await.unwrap();
        assert_eq!((tips.head, tips.behind), (Some(new), None));
    }
}
