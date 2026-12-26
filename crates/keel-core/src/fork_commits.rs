//! The commits of pull requests from forks. Reviewing and merging need them
//! in the repository the pull request is for, so they are copied there:
//! when it's opened, and in the background when there are new ones. That
//! happens once, however many people look at the pull request, and for a few
//! pull requests at a time. Until it's done, or if it can't be done, pages
//! show what was copied before.
//!
//! What was copied counts towards the storage of whoever opened the pull
//! request, until it's merged (the table `pull_copies`). Commits that it
//! doesn't have any more, and all of them if it's deleted, count until git
//! has deleted them (see `deleted_pulls`).

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use keel_git::{GitRepo, Oid, Repacked};
use tokio::sync::{OwnedMutexGuard, OwnedSemaphorePermit, Semaphore, watch};
use tokio::time::Instant;

use crate::deleted_pulls::leave_behind;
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

/// Replaced commits that take less space than this go on counting with the
/// rest of their pull request.
const FEW_BYTES: i64 = 1 << 20;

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
    slots: Arc<Semaphore>,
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
            slots: Arc::new(Semaphore::new(AT_ONCE)),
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
    async fn turn(&self, author: i64) -> CopyTurn {
        let own = self.authors.of(author).lock_owned().await;
        (own, self.slots.clone().acquire_owned().await.expect("never closed"))
    }

    /// [`turn`](Self::turn) for a pull request that `author` is opening.
    pub(crate) async fn turn_to_open(&self, author: i64) -> Result<CopyTurn> {
        let turn = tokio::time::timeout(OPENING_WAITS, self.turn(author)).await;
        turn.map_err(|_| Error::Busy("Too many commits are being copied at the moment. Try again in a minute.".into()))
    }
}

/// Lasts until it's dropped.
type CopyTurn = (OwnedMutexGuard<()>, OwnedSemaphorePermit);

/// Commits that were copied into a repository for a pull request. Once
/// they're counted for that, say so ([`counted`](Self::counted)): otherwise
/// they were copied for nothing, and count for its author all the same,
/// until git has deleted them. Whoever asked for them may even have hung up
/// while they were copied.
pub(crate) struct Copied {
    core: Core,
    repo_id: i64,
    /// Whoever opened the pull request, or is about to.
    author: i64,
    /// The newest of them.
    tip: Oid,
    bytes: u64,
    /// Held for them in the author's storage until they count.
    room: Option<Reservation>,
    turn: Option<CopyTurn>,
}

impl Copied {
    /// Others can be copied from now on, although these don't count yet.
    fn end_turn(&mut self) {
        self.turn = None;
    }

    /// They count for the pull request now, which `count_copy` has written
    /// down.
    pub(crate) fn counted(mut self) {
        if let Some(room) = self.room.take() {
            room.stored();
            self.core.copied_into(self.repo_id);
        }
    }
}

impl Drop for Copied {
    fn drop(&mut self) {
        let Some(room) = self.room.take() else { return };
        let (core, repo_id, author, tip, bytes) = (self.core.clone(), self.repo_id, self.author, self.tip, self.bytes);
        self.core.follow_up(async move {
            core.count_left_behind(repo_id, author, tip, bytes).await;
            room.stored();
            core.copied_into(repo_id);
        });
    }
}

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
            let turn = core.fork_copies.turn(author.unwrap_or_default()).await;
            held.begins();
            if let Err(e) = core.copy_newest(repo_id, number, turn).await {
                tracing::warn!(repo = repo_id, "copying the commits of pull request #{number}: {e}");
            }
        });
        copying
    }

    /// Copies the newest commits of an open pull request's fork.
    async fn copy_newest(&self, repo_id: i64, number: i64, turn: CopyTurn) -> Result<()> {
        // As things are now: it may have waited for its turn.
        let Some(issue) = self.issue(repo_id, number).await?.filter(Issue::is_open) else { return Ok(()) };
        let Some(pull) = self.pull(issue.id).await? else { return Ok(()) };
        let (Some(fork), Some(tip)) = (pull.head_repo_id, self.fork_tip(&issue, &pull).await?) else { return Ok(()) };
        let known = self.known_tips(&issue, &pull).await?.head;
        if known == Some(tip) {
            return Ok(());
        }
        let copied = async {
            let mut copied = self.copy_from_fork(fork, repo_id, issue.author_id, tip, known, turn).await?;
            let replaced = self.replaced_by(&issue, known, tip).await.unwrap_or_else(|e| {
                tracing::warn!(repo = repo_id, "measuring what's left of pull request #{number}: {e}");
                None
            });
            // Merging another one can take a while, and nobody else has to
            // wait for that.
            copied.end_turn();
            let sync = self.pull_sync.of(repo_id);
            let _turn = sync.merging.lock().await;
            // If it was merged meanwhile, what was merged is kept.
            if self.issue(repo_id, number).await?.is_some_and(|issue| issue.state != "merged") {
                self.git(repo_id, move |g| g.update_ref(&pull_ref(number), Some(tip), None)).await?;
                // Whoever asked for them may have been a visitor: that there
                // are new commits is still to be announced.
                self.sync_unless_pushed(fork, pull.head_ref.clone());
            }
            // Before others can merge it: what counts for it then becomes the
            // owner's.
            self.count_newest(&issue, copied, replaced).await
        };
        match copied.await {
            Err(Error::Invalid(why)) => {
                self.fork_copies.failed.insert((issue.id, tip), why.into());
                Ok(())
            }
            Err(e) => {
                let why = "something went wrong, which the server’s log says more about";
                self.fork_copies.failed.insert((issue.id, tip), why.into());
                Err(e)
            }
            done => done,
        }
    }

    /// Before `tip` takes the place of `known` as the newest commit of the
    /// pull request `issue`: that one, if others would go with it, and how
    /// many bytes the pull request takes afterwards. `None` if nothing goes,
    /// or nothing large.
    async fn replaced_by(&self, issue: &Issue, known: Option<Oid>, tip: Oid) -> Result<Option<(Oid, u64)>> {
        let Some(known) = known else { return Ok(None) };
        let (large,): (bool,) = sqlx::query_as("SELECT EXISTS (SELECT 1 FROM pull_copies WHERE issue_id = ?1 AND bytes > ?2)")
            .bind(issue.id)
            .bind(FEW_BYTES)
            .fetch_one(&self.db)
            .await?;
        if !large {
            return Ok(None);
        }
        self.git(issue.repo_id, move |g| Ok(if g.is_ancestor(known, tip)? { None } else { Some((known, g.bytes_only_for(tip, &[])?)) }))
            .await
    }

    /// Counts commits that were `copied` for the pull request `issue`. Those
    /// that it doesn't have any more (see [`replaced_by`](Self::replaced_by))
    /// count by themselves from now on, or whoever merges it would take them
    /// over as well.
    async fn count_newest(&self, issue: &Issue, copied: Copied, replaced: Option<(Oid, u64)>) -> Result<()> {
        let mut tx = self.write_tx().await?;
        if !self.count_copy(&mut *tx, issue.id, &copied).await? {
            // It was merged meanwhile, with those that it had before.
            return Ok(());
        }
        if let Some((known, has)) = replaced {
            let more: Option<(i64, i64)> = sqlx::query_as(
                "SELECT user_id, bytes - ?2 FROM pull_copies WHERE issue_id = ?1 AND bytes - ?2 > ?3 AND user_id IS NOT NULL",
            )
            .bind(issue.id)
            .bind(has.min(i64::MAX as u64) as i64)
            .bind(FEW_BYTES)
            .fetch_optional(&mut *tx)
            .await?;
            if let Some((author, more)) = more {
                leave_behind(&mut *tx, issue.repo_id, author, known, more).await?;
                sqlx::query("UPDATE pull_copies SET bytes = bytes - ?2 WHERE issue_id = ?1")
                    .bind(issue.id)
                    .bind(more)
                    .execute(&mut *tx)
                    .await?;
            }
        }
        tx.commit().await?;
        copied.counted();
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
    /// they are. If it can't be done, [`Error::Invalid`] says why, as part of
    /// a sentence. The `turn` ends then, or with what's returned.
    pub(crate) async fn copy_from_fork(
        &self,
        fork: i64,
        repo_id: i64,
        author: Option<i64>,
        tip: Oid,
        known: Option<Oid>,
        turn: CopyTurn,
    ) -> Result<Copied> {
        let Some(author) = author else {
            return invalid("whoever opened the pull request has no account any more");
        };
        let room = self.reserve_growing(author, 0).await?;
        let (from, into) = (self.config.repo_path(fork), self.config.repo_path(repo_id));
        let core = self.clone();
        // This goes on if nobody waits for it any more.
        let copy = move || {
            let fits = |bytes| room.hold(bytes).map_err(|most| keel_git::Error::TooLarge(format!("they take more than {most} bytes")));
            let bytes = keel_git::copy_commits(&from, &into, tip, known.as_slice(), COPY_TIME, fits)?;
            Ok(Copied { core, repo_id, author, tip, bytes, room: Some(room), turn: Some(turn) })
        };
        match tokio::task::spawn_blocking(copy).await.map_err(anyhow::Error::from)? {
            Err(keel_git::Error::TooLarge(_)) => {
                let name = self.user_by_id(author).await?.map(|u| u.username).unwrap_or_default();
                let quota = self.config.quota_bytes.unwrap_or(0) >> 20;
                invalid(format!("they take more storage than {name} has left (each account has {quota} MiB)"))
            }
            Err(keel_git::Error::TimedOut) => invalid("it takes too long"),
            Err(e @ keel_git::Error::NoMemory) => invalid(e.to_string()),
            copied => Ok(copied?),
        }
    }

    /// Counts commits that were `copied` towards the storage of whoever
    /// opened the pull request `issue_id`. `false` if it was merged, or is
    /// gone.
    pub(crate) async fn count_copy<'c>(&self, db: impl sqlx::SqliteExecutor<'c>, issue_id: i64, copied: &Copied) -> Result<bool> {
        if copied.bytes == 0 {
            return Ok(true);
        }
        let counted = sqlx::query(
            "INSERT INTO pull_copies (issue_id, repo_id, user_id, bytes, copied_at)
             SELECT id, repo_id, author_id, ?2, ?3 FROM issues WHERE id = ?1 AND state != 'merged'
             ON CONFLICT (issue_id) DO UPDATE SET bytes = bytes + excluded.bytes, copied_at = excluded.copied_at",
        )
        .bind(issue_id)
        .bind(copied.bytes.min(i64::MAX as u64) as i64)
        .bind(now())
        .execute(db)
        .await?;
        Ok(counted.rows_affected() > 0)
    }

    /// Measures again how much space the commits of pull requests from
    /// forks take in `repo_id`, where that can have changed: when
    /// everything was packed again, those that were replaced long ago are
    /// gone. Also measures those that never were.
    ///
    /// Nobody pays for more than they brought. If the base branch got
    /// another history, only pull requests may still have the old one, and
    /// that would look like theirs.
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
            // How much was copied before 0.28 isn't known, only where most of
            // them began: what came after that is theirs.
            let old = copied_at == 0;
            let began = if old { self.pull(issue_id).await?.map(|pull| pull.merge_bases()).unwrap_or_default() } else { Vec::new() };
            let bytes = self.git(repo_id, move |g| {
                let tip = g.ref_tip(&pull_ref(number)).filter(|_| !old || !began.is_empty());
                tip.map_or(Ok(0), |tip| g.bytes_only_for(tip, &began))
            });
            // Unless more were copied meanwhile.
            sqlx::query(
                "UPDATE pull_copies SET bytes = CASE copied_at WHEN 0 THEN ?2 ELSE MIN(bytes, ?2) END, copied_at = ?3
                 WHERE issue_id = ?1 AND copied_at = ?4",
            )
            .bind(issue_id)
            .bind(bytes.await?.min(i64::MAX as u64) as i64)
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
    use crate::issues::ARCHIVED;
    use crate::pulls::tests::{Work, noise, pull_head};
    use crate::quotas::{repo_size, tests::adding_up};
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
        // What follows would look for pull requests from it, and have their
        // new commits copied at some moment.
        core.finish().await;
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
    /// they are counted, nor merged once it has them.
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
        while pull_head(&core, &repo, 1).await != Some(newer) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(core.fork_copies.is_copying(issue.id));
        assert!(core.pull_sync.of(repo.id).merging.try_lock().is_err());
        drop(nothing_is_written);
        assert!(copying.changed().await.is_err() && !core.fork_copies.is_copying(issue.id));
    }

    /// If it's merged meanwhile, they come too late.
    #[tokio::test]
    async fn merged_while_they_are_copied() {
        let (core, _dir, work, [_, _, eve], repo, fork) = forked(50 << 20).await;
        for (number, name) in [(1, "merged"), (2, "closed")] {
            work.branch(name, "main");
            let head = work.commit(name, "1");
            work.push(&core, &fork, name);
            let issue = core.create_pull(&repo, &eve, name, "", "main", &fork, name, false).await.unwrap();
            let newer = work.commit(name, "2");
            work.push(&core, &fork, name);
            let sync = core.pull_sync.of(repo.id);
            let turn = sync.merging.lock().await;
            let mut copying = core.copy_soon(&issue);
            while !has(&core, &repo, newer).await {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            // Others can go on.
            let others = tokio::time::timeout(Duration::from_secs(10), core.fork_copies.turn(eve.id)).await;
            assert!(others.is_ok(), "{name}");
            tokio::time::sleep(Duration::from_millis(100)).await;
            assert_eq!(pull_head(&core, &repo, number).await, Some(head), "{name}");
            if name == "merged" {
                core.mark_merged(&issue, None, &[], head, Some(head)).await.unwrap();
            } else {
                core.set_issue_open(&issue, &eve, false).await.unwrap();
            }
            drop(turn);
            assert!(copying.changed().await.is_err());
            // Those of a closed one count, and are kept for when it's opened
            // again.
            let (kept, counts) = if name == "merged" { (head, false) } else { (newer, true) };
            assert_eq!(pull_head(&core, &repo, number).await, Some(kept), "{name}");
            assert_eq!(counted(&core, &issue).await.is_some(), counts, "{name}");
            // Eve pays for those that came too late as well.
            let late = left_behind(&core, &repo).await;
            assert!(matches!(late[..], [(-1, by, 1..)] if by == eve.id), "{name}: {late:?}");
            let issue = core.issue(repo.id, number).await.unwrap().unwrap();
            assert_eq!(core.pull_json(&repo, &issue, None).await.unwrap()["head"]["sha"], head.to_string(), "{name}");
        }
    }

    /// Somebody merges it on their computer and pushes that meanwhile: what's
    /// kept is what's written down, whoever comes first.
    #[tokio::test]
    async fn merged_by_a_push_while_they_are_copied() {
        let (core, _dir, work, [_, bob, eve], repo, fork) = forked(50 << 20).await;
        for (number, name, becomes) in [(1, "copied-first", "open"), (2, "merged-first", "merged")] {
            work.branch(name, "main");
            let head = work.commit(name, "1");
            work.push(&core, &fork, name);
            let issue = core.create_pull(&repo, &eve, name, "", "main", &fork, name, false).await.unwrap();
            let newer = work.commit(name, "2");
            work.push(&core, &fork, name);
            work.git(&["checkout", "-q", "main"]);
            work.git(&["merge", "-q", "--no-ff", "-m", "by hand", &head.to_string()]);
            work.push(&core, &repo, "main");

            let sync = core.pull_sync.of(repo.id);
            let turn = sync.merging.lock().await;
            let pushed = || {
                let (core, id, by) = (core.clone(), repo.id, bob.id);
                tokio::spawn(async move { core.sync_pulls(id, Some(by)).await })
            };
            let copied = async || {
                let copying = core.copy_soon(&issue);
                while !has(&core, &repo, newer).await {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
                copying
            };
            let (mut copying, after) = if becomes == "open" {
                (copied().await, pushed())
            } else {
                let after = pushed();
                tokio::time::sleep(Duration::from_millis(300)).await;
                (copied().await, after)
            };
            tokio::time::sleep(Duration::from_millis(300)).await;
            assert!(!after.is_finished(), "{name}");
            drop(turn);
            after.await.unwrap().unwrap();
            assert!(copying.changed().await.is_err());
            let issue = core.issue(repo.id, number).await.unwrap().unwrap();
            let kept = if becomes == "open" { newer } else { head };
            assert_eq!((issue.state.as_str(), pull_head(&core, &repo, number).await), (becomes, Some(kept)), "{name}");
            assert_eq!(core.pull(issue.id).await.unwrap().unwrap().head(), Some(kept), "{name}");
        }
    }

    /// What was copied into `repo` for pull requests that didn't get it:
    /// their number, whom it counts towards, and how much.
    async fn left_behind(core: &Core, repo: &Repo) -> Vec<(i64, i64, i64)> {
        // That's written down in the background.
        core.finish().await;
        sqlx::query_as("SELECT number, user_id, bytes FROM deleted_pulls WHERE repo_id = ?1").bind(repo.id).fetch_all(&core.db).await.unwrap()
    }

    /// Waits until `repo` was measured after commits were copied into it,
    /// which follows in the background.
    async fn measured(core: &Core, repo: &Repo) {
        let recorded = async || -> i64 {
            let row: (i64,) =
                sqlx::query_as("SELECT disk_bytes FROM repositories WHERE id = ?1").bind(repo.id).fetch_one(&core.db).await.unwrap();
            row.0
        };
        for _ in 0..500 {
            if recorded().await as u64 == repo_size(&core.repo_path(repo)) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("{} was never measured", repo.name);
    }

    /// Sent twice, or by two people.
    #[tokio::test]
    async fn opened_twice_at_once() {
        let (core, _dir, work, [_, bob, eve], repo, fork) = forked(50 << 20).await;
        core.set_collaborator(&fork, "bob", crate::Access::Write).await.unwrap();
        for (number, name, others) in [(1, "one", &eve), (2, "two", &bob)] {
            work.branch(name, "main");
            let head = work.commit(name, "1");
            work.push(&core, &fork, name);
            let nothing_is_written = core.write_tx().await.unwrap();
            let open = |by: &User| {
                let (core, repo, fork, by) = (core.clone(), repo.clone(), fork.clone(), by.clone());
                tokio::spawn(async move { core.create_pull(&repo, &by, name, "", "main", &fork, name, false).await })
            };
            let both = [open(&eve), open(others)];
            while !has(&core, &repo, head).await {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
            drop(nothing_is_written);
            let mut refused = Vec::new();
            for opening in both {
                match opening.await.unwrap() {
                    Ok(issue) => assert_eq!(issue.number, number),
                    Err(e) => refused.push(e.to_string()),
                }
            }
            assert_eq!(refused, [format!("Pull request #{number} for these branches is already open.")]);
            // The other one has copied them as well, if it's somebody else's.
            let left = left_behind(&core, &repo).await;
            assert!(if number == 1 { left.is_empty() } else { matches!(left[..], [(-1, _, 1..)]) }, "{name}: {left:?}");
            measured(&core, &repo).await;
        }
    }

    /// Whoever opens one can hang up at any moment: commits that are here
    /// count for them all the same, and it's the next one's turn.
    #[tokio::test]
    async fn opened_and_hung_up() {
        let (core, _dir, work, [_, _, eve], repo, fork) = forked(50 << 20).await;
        for wait in 0..16 {
            let name = format!("topic{wait}");
            work.branch(&name, "main");
            let head = work.commit(&name, "1");
            work.push(&core, &fork, &name);
            let opening = {
                let (core, repo, fork, eve) = (core.clone(), repo.clone(), fork.clone(), eve.clone());
                tokio::spawn(async move { core.create_pull(&repo, &eve, &name, "", "main", &fork, &name, false).await })
            };
            tokio::time::sleep(Duration::from_millis(4 * wait)).await;
            opening.abort();
            let _ = opening.await;
            drop(core.fork_copies.turn_to_open(eve.id).await.unwrap());
            core.finish().await;
            let (counted,): (bool,) = sqlx::query_as(
                "SELECT EXISTS (SELECT 1 FROM pull_requests p JOIN pull_copies c ON c.issue_id = p.issue_id
                                WHERE p.head_commit = ?1 AND c.user_id = ?2 AND c.bytes > 0)
                     OR EXISTS (SELECT 1 FROM deleted_pulls WHERE head_commit = ?1 AND user_id = ?2 AND bytes > 0)",
            )
            .bind(head.to_string())
            .bind(eve.id)
            .fetch_one(&core.db)
            .await
            .unwrap();
            assert_eq!(counted, has(&core, &repo, head).await, "after {} ms", 4 * wait);
        }
    }

    /// An import that was cut off has fetched the commits of others, whose
    /// numbers come next.
    #[tokio::test]
    async fn numbers_that_have_commits() {
        let (core, _dir, work, [_, bob, eve], repo, fork) = forked(50 << 20).await;
        let old = work.tip();
        for (number, from, by) in [(1, &fork, &eve), (2, &repo, &bob)] {
            core.git(repo.id, move |g| g.update_ref(&pull_ref(number), Some(old), None)).await.unwrap();
            let name = format!("topic{number}");
            work.branch(&name, "main");
            let head = work.commit(&name, noise(number as u64, 100 << 10));
            work.push(&core, from, &name);
            let issue = core.create_pull(&repo, by, &name, "", "main", from, &name, false).await.unwrap();
            assert_eq!(core.pull_json(&repo, &issue, None).await.unwrap()["head"]["sha"], head.to_string());
            core.finish().await;
            assert_eq!(pull_head(&core, &repo, number).await, Some(head));
            assert!(core.comments(issue.id).await.unwrap().is_empty(), "nobody pushed");
            let bytes = counted(&core, &issue).await;
            assert!(bytes.is_none_or(|bytes| bytes < 150 << 10), "copied once: {bytes:?}");
        }
    }

    /// The fork goes away right after one from it was opened, or before.
    #[tokio::test]
    async fn opened_from_a_fork_that_goes() {
        let (core, _dir, work, [ada, _, eve], repo, first) = forked(50 << 20).await;
        let second = core.fork_repo(&repo, &ada, "engine").await.unwrap();
        for (fork, by, branch, in_time) in [(&first, &eve, "one", true), (&second, &ada, "two", false)] {
            measured(&core, &repo).await;
            work.branch(branch, "main");
            let head = work.commit(branch, "1");
            work.push(&core, fork, branch);
            let mut tx = core.write_tx().await.unwrap();
            let opening = {
                let (core, repo, fork, by) = (core.clone(), repo.clone(), fork.clone(), by.clone());
                tokio::spawn(async move { core.create_pull(&repo, &by, branch, "", "main", &fork, branch, false).await })
            };
            while !has(&core, &repo, head).await {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            if in_time {
                std::fs::remove_dir_all(core.repo_path(fork)).unwrap();
            } else {
                sqlx::query("DELETE FROM repositories WHERE id = ?1").bind(fork.id).execute(&mut *tx).await.unwrap();
            }
            tx.commit().await.unwrap();
            match opening.await.unwrap() {
                Ok(issue) => {
                    core.finish().await;
                    let pull = core.pull(issue.id).await.unwrap().unwrap();
                    assert!(in_time && pull.head() == Some(head) && pull_head(&core, &repo, 1).await == Some(head));
                }
                Err(e) => assert!(!in_time && matches!(&e, Error::Conflict(m) if m.contains("was deleted")), "{branch}: {e:?}"),
            }
        }
        assert!(core.issue(repo.id, 2).await.unwrap().is_none());
        // Its commits are here, but not for free. Nobody gets to know a
        // number.
        let left = left_behind(&core, &repo).await;
        assert!(matches!(left[..], [(-1, by, 1..)] if by == ada.id), "{left:?}");
        measured(&core, &repo).await;
        assert!(!core.pull_deleted(repo.id, -1).await.unwrap());
        assert_eq!(core.create_issue(repo.id, &ada, "Next", "").await.unwrap().number, 2);
    }

    /// One is merged at the moment at which that isn't possible any more: its
    /// fork goes, and with it the large files that only it had, somebody
    /// pushes something else, or the repository is archived.
    #[tokio::test]
    async fn too_late_to_merge() {
        let (core, _dir, work, [ada, bob, _], repo, _) = forked(50 << 20).await;
        let mut main = core.git(repo.id, |g| Ok(g.branch_tip("main"))).await.unwrap();
        for (name, waits, large, what, why) in [
            ("one", true, true, "no fork", "A branch is missing."),
            ("two", false, true, "no fork", "A branch is missing."),
            ("three", false, false, "no fork", "A branch is missing."),
            ("four", false, true, "a push", "Somebody pushed to main at the same moment. Reload and try again."),
            ("five", false, true, "archived", ARCHIVED),
        ] {
            let by = core.register(name, &format!("{name}@example.com"), "password1").await.unwrap();
            let fork = core.fork_repo(&repo, &by, "engine").await.unwrap();
            let oid = "a".repeat(64);
            work.branch(name, "main");
            work.commit(name, format!("version https://git-lfs.github.com/spec/v1\noid sha256:{oid}\nsize 5\n"));
            work.push(&core, &fork, name);
            if large {
                core.lfs_link(fork.id, &oid, 5).await.unwrap();
            }
            let issue = core.create_pull(&repo, &by, name, "", "main", &fork, name, false).await.unwrap();
            let sync = core.pull_sync.of(repo.id);
            let turn = sync.merging.lock().await;
            let merging = {
                let (core, repo, issue, bob) = (core.clone(), repo.clone(), issue.clone(), bob.clone());
                tokio::spawn(async move { core.merge_pull(&repo, &issue, &bob, keel_git::MergeStyle::Merge, false, None).await })
            };
            tokio::time::sleep(Duration::from_millis(300)).await;
            assert!(!merging.is_finished(), "{name}");
            // It has looked at everything, but not made the commit.
            let adding_up = adding_up(&core, bob.id).await;
            let turn = waits.then_some(turn);
            tokio::time::sleep(Duration::from_millis(300)).await;
            assert!(!merging.is_finished(), "{name}");
            match what {
                "no fork" => core.delete_repo(&fork).await.unwrap(),
                "a push" => {
                    work.git(&["checkout", "-q", "main"]);
                    main = Some(work.commit("faster", "1"));
                    work.push(&core, &repo, "main");
                }
                _ => core.set_archived(repo.id, true, Some(ada.id)).await.unwrap(),
            }
            drop((turn, adding_up));
            assert_eq!(merging.await.unwrap().unwrap_err().to_string(), why, "{name}");
            assert_eq!(core.git(repo.id, |g| Ok(g.branch_tip("main"))).await.unwrap(), main, "{name}");
            assert!(core.issue(repo.id, issue.number).await.unwrap().unwrap().is_open(), "{name}");
            let (linked,): (bool,) = sqlx::query_as("SELECT EXISTS (SELECT 1 FROM lfs_objects WHERE repo_id = ?1)")
                .bind(repo.id)
                .fetch_one(&core.db)
                .await
                .unwrap();
            assert!(!linked, "{name}");
        }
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
        sqlx::query("DELETE FROM lfs_objects WHERE oid = ?1").bind(filler).execute(&core.db).await.unwrap();
        core.count_again();
        core.merge_pull(&repo, &issue, &bob, keel_git::MergeStyle::Merge, false, None).await.unwrap();
        assert_eq!(counted(&core, &issue).await, None);
        settles_at(eves, bobs + copied).await;
    }

    /// What others took the place of isn't taken over by whoever merges it.
    #[tokio::test]
    async fn replaced_ones_count_by_themselves() {
        let (core, _dir, work, [_, bob, eve], repo, fork) = forked(12 << 20).await;
        work.branch("one", "main");
        work.commit("big.bin", noise(1, 3 << 20));
        let first = work.commit("b", "1");
        work.push(&core, &fork, "one");
        let issue = core.create_pull(&repo, &eve, "One", "", "main", &fork, "one", false).await.unwrap();
        let big = counted(&core, &issue).await.unwrap();
        assert!(big > 3 << 20, "{big}");
        let newest = async |tip: Oid| {
            let pull = core.pull(issue.id).await.unwrap().unwrap();
            assert_eq!(core.pull_tips_by(&issue, &pull, None).await.unwrap().head, Some(tip));
        };

        // One more, and then the large one stays, with others around it.
        let second = work.commit("b", "2");
        work.push(&core, &fork, "one");
        newest(second).await;
        work.git(&["reset", "-q", "--hard", "HEAD~2"]);
        let third = work.commit("b", "3");
        work.push(&core, &fork, "one");
        newest(third).await;
        let more = counted(&core, &issue).await.unwrap();
        assert!((big + 1..big + (1 << 20)).contains(&more), "{big} {more}");
        assert_eq!(left_behind(&core, &repo).await, []);

        // It's replaced.
        work.branch("small", "main");
        let small = work.commit("b", "4");
        work.push(&core, &fork, "small:one");
        newest(small).await;
        let few = counted(&core, &issue).await.unwrap();
        assert!((1..100 << 10).contains(&few), "{few}");
        let left = left_behind(&core, &repo).await;
        assert!(matches!(left[..], [(-1, by, bytes)] if by == eve.id && bytes > 3 << 20 && bytes + few > more), "{more}: {left:?}");

        // Bob has no room for that, and doesn't need it.
        core.lfs_link(repo.id, &"a".repeat(64), 10 << 20).await.unwrap();
        core.measure_repo(repo.id).await.unwrap();
        core.count_again();
        let (bobs, eves) = (core.storage_used(bob.id).await.unwrap(), core.storage_used(eve.id).await.unwrap());
        core.merge_pull(&repo, &issue, &bob, keel_git::MergeStyle::Merge, false, None).await.unwrap();
        core.finish().await;
        core.measure_repo(repo.id).await.unwrap();
        core.count_again();
        let (bobs_now, eves_now) = (core.storage_used(bob.id).await.unwrap(), core.storage_used(eve.id).await.unwrap());
        assert!(bobs_now < bobs + (100 << 10), "{bobs} {bobs_now}");
        assert_eq!(eves_now, eves - few as u64);
        assert!(has(&core, &repo, first).await, "git keeps it for some weeks");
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

        let new = work.commit("c.bin", noise(3, 700 << 10));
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
        assert!((700 << 10..FEW_BYTES).contains(&more), "{more}");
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

    /// If the base branch gets another history, only pull requests have the
    /// old one. Their authors don't pay for that.
    #[tokio::test]
    async fn whose_the_old_history_is() {
        let (core, _dir, work, [_, _, eve], repo, fork) = forked(50 << 20).await;
        work.commit("big.bin", noise(5, 3 << 20));
        work.push(&core, &repo, "main");
        work.branch("one", "main");
        work.commit("b", "1");
        work.push(&core, &fork, "one");
        let issue = core.create_pull(&repo, &eve, "One", "", "main", &fork, "one", false).await.unwrap();
        core.set_issue_open(&issue, &eve, false).await.unwrap();
        let copied = counted(&core, &issue).await.unwrap();
        assert!((1..100 << 10).contains(&copied), "{copied}");
        work.branch("main", "main~1");
        work.commit("c", "1");
        work.push(&core, &repo, "main");
        core.sync_pulls(repo.id, None).await.unwrap();

        let recount = async |set: &str, repacked| {
            sqlx::query(sqlx::AssertSqlSafe(format!("UPDATE pull_copies SET {set}"))).execute(&core.db).await.unwrap();
            core.recount_copies(repo.id, repacked).await.unwrap();
            counted(&core, &issue).await.unwrap()
        };
        assert_eq!(recount("copied_at = 1", Repacked::Everything).await, copied);
        // From before they were counted, where it's known where it began and
        // where it isn't.
        let old = recount("bytes = 0, copied_at = 0", Repacked::Nothing).await;
        assert!((1..=copied).contains(&old), "{old} of {copied}");
        sqlx::query("UPDATE pull_requests SET base_commit = NULL").execute(&core.db).await.unwrap();
        assert_eq!(recount("bytes = 0, copied_at = 0", Repacked::Nothing).await, 0);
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
