//! Pull requests: issues that propose merging one branch into another.

use std::collections::{HashMap, HashSet};
use std::sync::Mutex;
use std::time::Duration;

use keel_git::{GitRepo, Identity, MergeStyle, Oid, RefChange, Squashed};

use crate::activity::{Activity, IssueAction};
use crate::auto_merge::{Stopped, still_waits, stop_waiting};
use crate::issues::{ARCHIVED, ensure_takes_new, ensure_unarchived, insert_comment, insert_issue, touch};
use crate::reviews::Verdict;
use crate::{Access, Core, Error, Issue, Repo, Reservation, Result, User, conflict, invalid, now, one_line};

#[derive(Clone, Debug, sqlx::FromRow)]
pub struct PullRequest {
    pub issue_id: i64,
    pub base_ref: String,
    pub head_ref: String,
    /// The repository `head_ref` is in: the base repository or a fork of
    /// it (or its parent). `None` if that repository was deleted, or if it
    /// isn't here: see [`left_behind`](Self::left_behind).
    pub head_repo_id: Option<i64>,
    /// `owner/name` of the head repository.
    pub head_repo: Option<String>,
    /// The merge base, or several with spaces between them (see
    /// [`merge_bases`](Self::merge_bases)). If it's `head_commit` itself,
    /// the base branch has all of its commits. `None` if there's none, or if
    /// nobody has looked: before 0.28, that wasn't done for closed ones that
    /// were imported. Empty if nothing tells: see
    /// [`traces_of`](Core::traces_of).
    pub base_commit: Option<String>,
    /// The newest commit of the head. While it's open, that's announced
    /// when it changes; until then the head can be ahead of it.
    pub head_commit: Option<String>,
    /// Of an imported one, until `base_commit` is known: what the source
    /// said about where it began, true or not. That's the commit it branched
    /// off from, and one that its base branch was at then.
    pub told_merge_base: Option<String>,
    pub told_base: Option<String>,
    pub merge_commit: Option<String>,
    pub merged_by: Option<String>,
    pub merged_at: Option<i64>,
    /// Drafts can't be merged until they're marked ready for review.
    pub is_draft: bool,
    /// Who turned auto-merge on, if it is: it merges as them, the way
    /// below, once nothing blocks it.
    pub auto_merge_by: Option<String>,
    /// `merge` or `squash`.
    pub auto_merge_style: String,
    /// Delete the head branch after auto-merging.
    pub auto_merge_delete: bool,
    /// Head commit SHA when auto-merge was enabled.
    pub auto_merge_head: Option<String>,
}

impl PullRequest {
    /// The newest commits that its branches share, which its changes are
    /// compared with: usually one, but more if they were merged both ways.
    /// Kept up to date while it's open, and frozen when it's merged, so that
    /// it goes on showing what was merged.
    pub fn merge_bases(&self) -> Vec<Oid> {
        let ids = self.base_commit.as_deref().unwrap_or_default().split(' ');
        ids.filter_map(|id| Oid::from_str(id).ok().filter(|_| !id.is_empty())).collect()
    }

    /// The newest commit that was written down: what it stays at once it's
    /// merged or closed.
    pub fn head(&self) -> Option<Oid> {
        Oid::from_str(self.head_commit.as_deref()?).ok()
    }

    /// Whether the base branch, which has all commits up to `head` now, got
    /// them from this pull request: if it was at that commit before, when
    /// the base branch didn't have all of them. One whose branch is reset
    /// to something that the base branch had anyway brought nothing.
    pub fn was_merged(&self, head: Oid) -> bool {
        let head = Some(head.to_string());
        self.head_commit == head && self.base_commit != head
    }

    /// Whether the head branch is in another repository than `issue`'s.
    pub fn is_cross_repo(&self, issue: &Issue) -> bool {
        self.head_repo_id != Some(issue.repo_id)
    }

    /// Whether it was imported, but not the repository its branch is in (a
    /// fork, say). Then it stays as it was: with the commits it had.
    pub(crate) fn left_behind(&self, issue: &Issue) -> bool {
        self.head_repo_id.is_none() && issue.original_author.is_some()
    }

    /// How to refer to the head branch from the base repository: `topic`,
    /// or `owner:topic` for a branch in a fork.
    pub fn head_label(&self, issue: &Issue) -> String {
        if !self.is_cross_repo(issue) {
            return self.head_ref.clone();
        }
        let owner = self.head_repo.as_deref().and_then(|r| r.split('/').next()).unwrap_or("unknown");
        format!("{owner}:{}", self.head_ref)
    }

    /// The same for somebody who can't see the fork unless it's `visible`.
    /// Then its owner is only named if that's the author, as it may have
    /// been given to somebody else since.
    pub fn head_label_for(&self, issue: &Issue, visible: bool) -> String {
        let owner = self.head_repo.as_deref().and_then(|r| r.split('/').next());
        if visible || !self.is_cross_repo(issue) || (owner.is_some() && owner == issue.author.as_deref()) {
            return self.head_label(issue);
        }
        format!("unknown:{}", self.head_ref)
    }
}

/// Where a pull request's head commit is kept.
pub fn pull_ref(number: i64) -> String {
    format!("refs/pull/{number}/head")
}

/// Moves the ref `name` from `old` to `new`. `false` if it's elsewhere by now.
fn move_ref(g: &GitRepo, name: &str, new: Oid, old: Oid) -> keel_git::Result<bool> {
    match g.update_ref(name, Some(new), Some(old)) {
        Err(keel_git::Error::Moved) => Ok(false),
        moved => moved.map(|()| true),
    }
}

/// How merge bases are stored; see [`PullRequest::merge_bases`]. If there are
/// too many to be compared with, one more than that.
fn base_commit(bases: &[Oid]) -> Option<String> {
    let ids: Vec<String> = bases.iter().take(keel_git::MAX_MERGE_BASES + 1).map(Oid::to_string).collect();
    (!ids.is_empty()).then(|| ids.join(" "))
}

/// The newest commit of a pull request, and commits that its base branch had
/// at some time: what [`GitRepo::branched_off`] goes by. All of them are
/// here.
pub type Traces = (Oid, Vec<Oid>);

/// Whether pull requests from `head` into `base` are allowed: within one
/// repository, or between a repository and a fork of it.
pub fn related(base: &Repo, head: &Repo) -> bool {
    base.id == head.id || head.forked_from == Some(base.id) || base.forked_from == Some(head.id)
}

/// Whether a pull request from `head` into `base` would take a private
/// repository's commits into a public one: those are refused.
pub(crate) fn private_into_public(base: &Repo, head: &Repo) -> bool {
    base.id != head.id && head.is_private && !base.is_private
}

/// How long a push may take from when its commits can be seen until it
/// updates pull requests itself.
const PUSH_GOES_FIRST: Duration = Duration::from_secs(30);

/// How long merging waits for other merges in the same repository.
const MERGE_WAITS: Duration = Duration::from_secs(30);

/// With more open pull requests than this to look at after a push, it's done
/// for one repository of an account at a time.
const MANY: usize = 50;

/// After more moves of a branch than this, all pull requests into it are gone
/// through instead of asking git which of them each move changed.
const MAX_MOVES: usize = 10;

/// Updating the pull requests of a repository after pushes to it.
#[derive(Default)]
pub(crate) struct PullSync {
    /// One pass at a time.
    pass: tokio::sync::Mutex<()>,
    /// What was pushed since the last pass began.
    pushed: Mutex<Pushed>,
    /// Held from when a pull request is merged in git until that's written
    /// down, and by whoever finds that one was merged: it would be taken for
    /// a merge by somebody else. Also while one gets another base branch, is
    /// deleted, or while other commits are kept for it. Whoever holds it
    /// waits for no other lock, except for what an account stores to be added
    /// up.
    pub(crate) merging: tokio::sync::Mutex<()>,
}

impl PullSync {
    /// Holds [`merging`](Self::merging), unless that takes long.
    pub(crate) async fn turn_to_merge(&self) -> Result<tokio::sync::MutexGuard<'_, ()>> {
        let turn = tokio::time::timeout(MERGE_WAITS, self.merging.lock()).await;
        turn.map_err(|_| Error::Busy("Other pull requests are being merged here. Try again in a minute.".into()))
    }
}

/// The branches that were pushed to.
#[derive(Debug, Default)]
struct Pushed {
    /// By name, with the pushes in their order. Without any if it can have
    /// moved unnoticed.
    branches: HashMap<String, Vec<Moved>>,
    /// It can have been any branch, by whom.
    any: Option<Option<i64>>,
    /// Those that a pull request is to be merged into that couldn't be
    /// brought up to date (see [`Core::pull_bases`]).
    failed: HashSet<String>,
}

/// A push to a branch.
#[derive(Clone, Copy, Debug)]
struct Moved {
    /// Who pushed (`None` for keel itself).
    by: Option<i64>,
    /// Where the branch was before. `None` if it's new.
    from: Option<Oid>,
    /// Where it was afterwards. `None` if it was deleted.
    to: Option<Oid>,
}

/// An open pull request, and what was written down about its branch.
#[derive(sqlx::FromRow)]
struct OpenPull {
    repo_id: i64,
    number: i64,
    base_ref: String,
    head_ref: String,
    head_repo_id: Option<i64>,
    head_commit: Option<String>,
    auto_merge_by: Option<i64>,
    auto_merge_head: Option<String>,
}

impl OpenPull {
    /// Whether everybody knows already that its branch is at `head`, with
    /// the ref that keeps its commits at `kept`: see [`Core::record_head`].
    fn knows(&self, head: Oid, kept: Option<Oid>) -> bool {
        let id = Some(head.to_string());
        kept == Some(head) && self.head_commit == id && (self.auto_merge_by.is_none() || self.auto_merge_head == id)
    }
}

/// Where the base branches of pull requests are, by name.
type Tips = HashMap<String, Oid>;

/// Those of the `open` pull requests into repository `repo_id` about which
/// something may have changed: their own branch, or what of it the base
/// branch has. For the latter, `bases` has the branches that can have moved:
/// where each was when all pull requests into it were up to date, if that's
/// known, and its moves. Returns where they are after these, too.
fn changed(
    git: &GitRepo,
    repo_id: i64,
    open: Vec<OpenPull>,
    bases: HashMap<String, (Option<Oid>, Vec<Moved>)>,
) -> (Vec<OpenPull>, Tips) {
    let mut changed = Vec::new();
    let mut into: HashMap<String, Vec<(Oid, OpenPull)>> = HashMap::new();
    for pull in open {
        let kept = git.ref_tip(&pull_ref(pull.number));
        let head = if pull.head_repo_id == Some(repo_id) { git.branch_tip(&pull.head_ref) } else { kept };
        if head.is_some_and(|head| !pull.knows(head, kept)) {
            changed.push(pull);
        } else if let Some(head) = head.or(kept)
            && bases.contains_key(&pull.base_ref)
        {
            into.entry(pull.base_ref.clone()).or_default().push((head, pull));
        }
        // Without either, it was imported without its commits.
    }
    let mut tips = Tips::new();
    for (branch, (known, moves)) in bases {
        // Without it, there's nothing to compare with.
        let Some(tip) = git.branch_tip(&branch) else { continue };
        let tip = moves.iter().rev().find_map(|moved| moved.to).unwrap_or(tip);
        let pulls = into.remove(&branch).unwrap_or_default();
        let mut seen = HashSet::new();
        let heads: Vec<Oid> = pulls.iter().map(|(head, _)| *head).filter(|head| seen.insert(*head)).collect();
        let touched = way(known, &moves, tip).and_then(|way| {
            let mut touched = HashSet::new();
            for step in way.windows(2) {
                match git.touched(step[0], step[1], &heads) {
                    Ok(some) => touched.extend(some),
                    Err(e) => {
                        tracing::debug!(repo = repo_id, "which pull requests into {branch} changed: {e}");
                        return None;
                    }
                }
            }
            Some(touched)
        });
        let pulls = pulls.into_iter().filter(|(head, _)| touched.as_ref().is_none_or(|touched| touched.contains(head)));
        changed.extend(pulls.map(|(_, pull)| pull));
        tips.insert(branch, tip);
    }
    changed.sort_by_key(|pull| pull.number);
    (changed, tips)
}

/// Where a branch was one after the other: where it's `known` to have been,
/// before and after each of its `moves`, and at `tip`. `None` if that isn't
/// enough to tell what changed, as it was deleted in between or is new, or
/// if it takes too long.
fn way(known: Option<Oid>, moves: &[Moved], tip: Oid) -> Option<Vec<Oid>> {
    let mut way = vec![known?];
    for moved in moves.iter().take(MAX_MOVES + 1) {
        way.extend([moved.from?, moved.to?]);
    }
    way.push(tip);
    way.dedup();
    (moves.len() <= MAX_MOVES).then_some(way)
}

impl Pushed {
    fn is_empty(&self) -> bool {
        self.branches.is_empty() && self.any.is_none()
    }

    /// The pushes to `branch` that are known.
    fn to(&self, branch: &str) -> &[Moved] {
        self.branches.get(branch).map_or(&[], Vec::as_slice)
    }

    /// Who pushed to `branch` last.
    fn by(&self, branch: &str) -> Option<i64> {
        self.to(branch).last().map_or(self.any.flatten(), |m| m.by)
    }
}

impl Core {
    pub(crate) async fn git<T: Send + 'static>(
        &self,
        repo_id: i64,
        f: impl FnOnce(&GitRepo) -> keel_git::Result<T> + Send + 'static,
    ) -> Result<T> {
        let path = self.config.repo_path(repo_id);
        let result = tokio::task::spawn_blocking(move || f(&GitRepo::open(&path)?))
            .await
            .map_err(anyhow::Error::from)?;
        Ok(result?)
    }

    /// Why `user` can't open a pull request from branch `head_ref` of `head`
    /// into `base`, if so. Without `user`, whether anybody could.
    pub async fn why_no_pull(&self, base: &Repo, head: &Repo, head_ref: &str, user: Option<&User>) -> Result<Option<String>> {
        if base.is_archived() {
            return Ok(Some(ARCHIVED.into()));
        }
        if self.is_mirror(base.id).await? {
            return Ok(Some("This repository is a mirror; open pull requests where it's mirrored from.".into()));
        }
        let [into, from] = [base, head].map(|r| format!("{}/{}", r.owner, r.name));
        // Opening it copies the head's commits into the base, where
        // everyone who reads the base can fetch them (see `may_copy_head`
        // for afterwards).
        if private_into_public(base, head) {
            return Ok(Some(format!(
                "{from} is private and {into} isn’t, so a pull request can’t be opened: it would make these commits public."
            )));
        }
        // It takes write access to either. Whoever opens one is its author
        // from then on, and nobody else can open one for the same branches,
        // so it's not for everybody who can read them. An archived fork's
        // commits can still be merged elsewhere.
        let Some(user) = user else { return Ok(None) };
        if self.granted_access(head, Some(user)).await? >= Access::Write || self.access(base, Some(user)).await? >= Access::Write {
            return Ok(None);
        }
        Ok(Some(if base.id == head.id {
            format!(
                "Only people who can push to {into} can open a pull request for {head_ref}. \
                 To propose changes of your own, push them to a fork."
            )
        } else {
            format!("Only people who can push to {from} or {into} can open a pull request for {head_ref}.")
        }))
    }

    /// Opens a pull request to merge branch `head_ref` of `head_repo` (the
    /// same repository or a fork) into `base_ref` of `repo`.
    #[allow(clippy::too_many_arguments)]
    pub async fn create_pull(
        &self,
        repo: &Repo,
        author: &User,
        title: &str,
        body: &str,
        base_ref: &str,
        head_repo: &Repo,
        head_ref: &str,
        draft: bool,
    ) -> Result<Issue> {
        crate::issues::validate_issue(Some(title), Some(body))?;
        if !related(repo, head_repo) || self.access(head_repo, Some(author)).await? == Access::None {
            return Err(Error::NotFound);
        }
        // All that can speak against it, before anything is copied.
        ensure_takes_new(&self.db, repo.id).await?;
        if let Some(why) = self.why_no_pull(repo, head_repo, head_ref, Some(author)).await? {
            return invalid(why);
        }
        let in_fork = repo.id != head_repo.id;
        if !in_fork && base_ref == head_ref {
            return invalid("Choose two different branches.");
        }
        if let Some(n) = self.open_pull_between(repo.id, base_ref, head_repo.id, head_ref).await? {
            return invalid(already_open(n));
        }
        let paths = (self.config.repo_path(repo.id), self.config.repo_path(head_repo.id));
        let names = (base_ref.to_owned(), head_ref.to_owned());
        let tips = tokio::task::spawn_blocking(move || -> keel_git::Result<_> {
            let theirs = GitRepo::open(&paths.1)?;
            let both = if in_fork { GitRepo::open_with(&paths.0, &paths.1)? } else { GitRepo::open(&paths.0)? };
            let (Some(base), Some(head)) = (both.branch_tip(&names.0), theirs.branch_tip(&names.1)) else {
                return Ok(None);
            };
            Ok(Some((base, head, both.merge_bases(base, head)?)))
        });
        let Some((base, head, bases)) = tips.await.map_err(anyhow::Error::from)?? else {
            return invalid("Both branches must exist.");
        };
        ensure_mergeable(base_ref, head_ref, &bases, head)?;

        let copied = if in_fork {
            // It lasts until it's open, so that sending the same twice copies
            // them once.
            let turn = self.fork_copies.turn_to_open(author.id).await?;
            if let Some(n) = self.open_pull_between(repo.id, base_ref, head_repo.id, head_ref).await? {
                return invalid(already_open(n));
            }
            match self.copy_from_fork(head_repo.id, repo.id, Some(author.id), head, None, turn).await {
                Err(Error::Invalid(why)) => return invalid(format!("The commits of {head_ref} can’t be copied: {why}.")),
                copied => Some(copied?),
            }
        } else {
            None
        };
        let mut tx = self.write_tx().await?;
        // Somebody else can have been faster.
        if let Some(n) = open_pull(&mut *tx, repo.id, base_ref, head_repo.id, head_ref).await? {
            return invalid(already_open(n));
        }
        let (issue_id, number) = insert_issue(&mut tx, repo.id, author, title, body, true).await?;
        sqlx::query(
            "INSERT INTO pull_requests (issue_id, base_ref, head_ref, head_repo_id, base_commit, head_commit, is_draft)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        )
        .bind(issue_id)
        .bind(base_ref)
        .bind(head_ref)
        .bind(head_repo.id)
        .bind(base_commit(&bases))
        .bind(head.to_string())
        .bind(draft)
        .execute(&mut *tx)
        .await?;
        if let Some(copied) = &copied {
            self.count_copy(&mut *tx, issue_id, copied).await?;
        }
        // An import that was cut off can have left the commits of another one
        // with this number.
        let left = self.git(repo.id, move |g| Ok(g.ref_tip(&pull_ref(number)))).await?;
        tx.commit().await?;

        // It's open now: what fails from here on is made up for by the next
        // push, or when somebody looks at it.
        if let Some(copied) = copied {
            copied.counted();
        }
        // Unless a push has brought newer ones since.
        self.keep_commits(repo.id, number, left, head).await;
        let issue = self.issue(repo.id, number).await?.ok_or(Error::NotFound)?;
        self.record(Activity::Issue { issue_id: issue.id, actor: Some(author.id), action: IssueAction::Opened })
            .await;
        // Pushes that came meanwhile didn't know about it. The fork can be
        // gone, too.
        let is_at = async |id: i64, branch: &str, tip: Oid| self.branch_tip(id, branch).await.is_ok_and(|now| now == Some(tip));
        if !(is_at(head_repo.id, head_ref, head).await && is_at(repo.id, base_ref, base).await) {
            self.sync_pull_soon(&issue, base_ref, head_repo.id);
        }
        Ok(issue)
    }

    /// From now on, an open pull request is to be merged into `base_ref`,
    /// another branch of its repository. Its author and people with write
    /// access may choose any that one could be opened for (see
    /// [`create_pull`](Self::create_pull)).
    /// What was approved was to get into the branch before: otherwise,
    /// somebody could have a harmless change approved and then aim it at a
    /// protected branch. So approvals don't count any more, and auto-merge
    /// is turned off.
    pub async fn set_base(&self, repo: &Repo, issue: &Issue, user: &User, base_ref: &str) -> Result<()> {
        let pull = self.pull(issue.id).await?.ok_or(Error::NotFound)?;
        self.ensure_author_or_writer(repo, issue, user).await?;
        if pull.base_ref == base_ref {
            return Ok(());
        }
        ensure_open(issue)?;
        ensure_unarchived(&self.db, repo.id).await?;
        if !pull.is_cross_repo(issue) && pull.head_ref == base_ref {
            return invalid(format!("{base_ref} is this pull request’s own branch. Choose another one."));
        }
        let tips = self.pull_tips(issue, &pull).await?;
        let Some(head) = tips.head else {
            return invalid("The branch of this pull request no longer exists.");
        };
        let (name, known) = (base_ref.to_owned(), pull.head());
        let found = self.git(repo.id, move |g| {
            let Some(base) = g.branch_tip(&name) else { return Ok(None) };
            let bases = g.merge_bases(base, head)?;
            // Those written down are always the ones of the commit that is:
            // a push that isn't yet brings its own.
            let recorded = known.filter(|known| *known != head).and_then(|known| g.merge_bases(base, known).ok());
            Ok(Some((base, recorded.unwrap_or_else(|| bases.clone()), bases)))
        });
        let Some((base, recorded, bases)) = found.await? else {
            return invalid("That branch doesn’t exist.");
        };
        ensure_mergeable(base_ref, &pull.head_ref, &bases, head)?;

        // Not between merging it in git and writing that down, nor while
        // somebody finds that it was merged: both are about one base branch.
        let sync = self.pull_sync.of(repo.id);
        let turn = sync.turn_to_merge().await?;
        let (repo, user) = &self.as_of_now(repo, user).await?;
        self.ensure_author_or_writer(repo, issue, user).await?;
        let mut approvals = self.review_states(repo, issue).await?;
        approvals.retain(|review| review.counts && review.verdict == Verdict::Approved);
        let mut tx = self.write_tx().await?;
        // An imported one from a fork doesn't say which that was.
        if let Some(head_repo) = pull.head_repo_id
            && let Some(n) = open_pull(&mut *tx, repo.id, base_ref, head_repo, &pull.head_ref).await?
        {
            // If it's this one, the same was asked for twice, and done.
            return if n == issue.number { Ok(()) } else { invalid(already_open(n)) };
        }
        let changed = sqlx::query(
            "UPDATE pull_requests SET base_ref = ?2, base_commit = ?3
             WHERE issue_id = ?1 AND base_ref = ?4 AND head_commit IS ?5
               AND EXISTS (SELECT 1 FROM issues i WHERE i.id = issue_id AND i.state = 'open')",
        )
        .bind(issue.id)
        .bind(base_ref)
        .bind(base_commit(&recorded))
        .bind(&pull.base_ref)
        .bind(&pull.head_commit)
        .execute(&mut *tx)
        .await?;
        if changed.rows_affected() == 0 {
            return conflict("This pull request changed at the same moment. Reload and try again.");
        }
        // Also older ones and those that don't count, or they'd look as if
        // they did.
        let dismissed: Vec<(i64,)> = sqlx::query_as(
            "UPDATE comments SET dismissed_at = ?2
             WHERE issue_id = ?1 AND kind = 'approved' AND dismissed_at IS NULL RETURNING id",
        )
        .bind(issue.id)
        .bind(now())
        .fetch_all(&mut *tx)
        .await?;
        let both = serde_json::json!({ "from": pull.base_ref, "to": base_ref }).to_string();
        insert_comment(&mut tx, issue.id, Some(user.id), "base_changed", &both).await?;
        let stopped = stop_waiting(&mut tx, issue.id, Some(user.id), "").await?;
        tx.commit().await?;
        drop(turn);

        let record = async |action| self.record(Activity::Issue { issue_id: issue.id, actor: Some(user.id), action }).await;
        let from = pull.base_ref.clone();
        record(IssueAction::BaseChanged { from, to: base_ref.to_owned(), sha: tips.base }).await;
        // These hear why: it's not what somebody set out to do.
        let why = crate::activity::base_changed(&pull.base_ref, base_ref);
        for review in approvals.iter().filter(|review| dismissed.contains(&(review.id,))) {
            let why = why.clone();
            self.record(Activity::ReviewDismissed { issue_id: issue.id, comment_id: review.id, actor: user.id, why }).await;
        }
        if let Some(stopped) = stopped {
            record(IssueAction::AutoMergeDisabled(Stopped { why, ..stopped })).await;
        }
        // Pushes to that branch that came meanwhile didn't know about it.
        if !matches!(self.branch_tip(repo.id, base_ref).await, Ok(tip) if tip == Some(base)) {
            self.sync_pull_soon(issue, base_ref, pull.head_repo_id.unwrap_or(repo.id));
        }
        Ok(())
    }

    /// `repo` and `user` for whoever waited for their turn, as they are now:
    /// meanwhile, the repository can have been archived or given away, and
    /// the account disabled.
    pub(crate) async fn as_of_now(&self, repo: &Repo, user: &User) -> Result<(Repo, User)> {
        let repo = self.repo_by_id(repo.id).await?.ok_or(Error::NotFound)?;
        if repo.is_archived() {
            return invalid(ARCHIVED);
        }
        match self.user_by_id(user.id).await? {
            // An access token can have fewer rights than its account.
            Some(mut now) if !now.disabled => {
                now.is_admin &= user.is_admin;
                Ok((repo, now))
            }
            _ => invalid("This account is disabled."),
        }
    }

    /// An error unless `user` is the author of `issue`, or has write access.
    pub(crate) async fn ensure_author_or_writer(&self, repo: &Repo, issue: &Issue, user: &User) -> Result<()> {
        if !issue.is_author(user) && self.access(repo, Some(user)).await? < Access::Write {
            return invalid("Only the author and people with write access can do that.");
        }
        Ok(())
    }

    /// An error unless `user` may merge pull requests into `repo`.
    pub(crate) async fn ensure_may_merge(&self, repo: &Repo, user: &User) -> Result<()> {
        if self.access(repo, Some(user)).await? < Access::Write {
            return invalid("Only people with write access can merge.");
        }
        Ok(())
    }

    /// [`ensure_may_merge`](Self::ensure_may_merge) with both
    /// [`as_of_now`](Self::as_of_now), which it returns.
    async fn still_may_merge(&self, repo: &Repo, user: &User) -> Result<(Repo, User)> {
        let (repo, user) = self.as_of_now(repo, user).await?;
        self.ensure_may_merge(&repo, &user).await?;
        Ok((repo, user))
    }

    /// The number of the open pull request for these branches, if any.
    pub async fn open_pull_between(
        &self,
        repo_id: i64,
        base_ref: &str,
        head_repo_id: i64,
        head_ref: &str,
    ) -> Result<Option<i64>> {
        open_pull(&self.db, repo_id, base_ref, head_repo_id, head_ref).await
    }

    pub async fn pull(&self, issue_id: i64) -> Result<Option<PullRequest>> {
        Ok(self.pulls_of(&[issue_id]).await?.remove(&issue_id))
    }

    /// What tells where a pull request began, if nobody recorded that.
    /// `None` if its commits aren't here.
    pub async fn traces_of(&self, issue: &Issue, pull: &PullRequest) -> Result<Option<Traces>> {
        let (number, base_ref) = (issue.number, pull.base_ref.clone());
        let ids = [&pull.head_commit, &pull.merge_commit, &pull.told_merge_base, &pull.told_base];
        let [head, merged, began, base] = ids.map(|id| Oid::from_str(id.as_deref()?).ok());
        self.git(issue.repo_id, move |g| {
            // What the source said can be where its branch was later.
            let head = g.ref_tip(&pull_ref(number)).or(head).filter(|head| g.has_commit(*head));
            let now = match merged {
                // If the merge commit doesn't tell, the branch doesn't
                // either: it was just moved forward to it, or written anew
                // since.
                Some(_) => None,
                // Many a `master` is called `main` by now. Of others that
                // are gone, nobody knows where their commits went.
                None => g.branch_tip(&base_ref).or_else(|| g.branch_tip("main").filter(|_| base_ref == "master")),
            };
            // GitHub's `base` is from when somebody pushed to it last. Since
            // then, the branch can have got some of its commits.
            let was = [merged, began, base, now].into_iter().flatten().filter(|tip| g.has_commit(*tip)).collect();
            Ok(head.map(|head| (head, was)))
        })
        .await
    }

    /// Records where a pull request began, going by its [`Traces`], so that
    /// nobody has to look for it again: also if they don't tell (`bases` is
    /// empty then). Not if somebody else has recorded something meanwhile,
    /// or if it was deleted.
    pub async fn record_beginning(&self, issue: &Issue, pull: &mut PullRequest, head: Oid, bases: &[Oid]) {
        let before = pull.head_commit.clone();
        // While it's open, `record_head` does that, and announces it.
        if !issue.is_open() {
            pull.head_commit = Some(head.to_string());
        }
        pull.base_commit = Some(base_commit(bases).unwrap_or_default());
        let recorded = sqlx::query(
            "UPDATE pull_requests SET base_commit = ?2, head_commit = ?3, told_merge_base = NULL, told_base = NULL
             WHERE issue_id = ?1 AND base_commit IS NULL AND head_commit IS ?4",
        )
        .bind(pull.issue_id)
        .bind(&pull.base_commit)
        .bind(&pull.head_commit)
        .bind(before)
        .execute(&self.db)
        .await;
        if let Err(e) = recorded {
            tracing::warn!(issue = pull.issue_id, "recording where a pull request began: {e}");
        }
    }

    /// Finds out where an imported pull request began, unless somebody who
    /// looked at it did. An open one that was merged meanwhile is marked so.
    /// Returns how many bytes that takes in the database.
    pub async fn find_beginning(&self, repo_id: i64, number: i64) -> Result<usize> {
        let load = async || -> Result<Option<(Issue, PullRequest)>> {
            let Some(issue) = self.issue(repo_id, number).await? else { return Ok(None) };
            Ok(self.pull(issue.id).await?.map(|pull| (issue, pull)))
        };
        let Some((mut issue, mut pull)) = load().await? else { return Ok(0) };
        if issue.is_open() {
            self.sync_pull(repo_id, number, &pull.base_ref, repo_id, &Pushed::default()).await;
            let Some(now) = load().await? else { return Ok(0) };
            (issue, pull) = now;
        }
        if pull.base_commit.is_none()
            && let Some((head, was)) = self.traces_of(&issue, &pull).await?
        {
            let bases = self.git(repo_id, move |g| g.branched_off(head, &was)).await?;
            self.record_beginning(&issue, &mut pull, head, &bases).await;
        }
        Ok(pull.base_commit.map_or(0, |ids| ids.len()))
    }

    /// The pull requests among `issues`, by issue id.
    pub(crate) async fn pulls_of(&self, issues: &[i64]) -> Result<HashMap<i64, PullRequest>> {
        let pulls: Vec<PullRequest> = sqlx::query_as(
            "SELECT p.issue_id, p.base_ref, p.head_ref, p.head_repo_id,
                hu.username || '/' || hr.name AS head_repo,
                p.base_commit, p.head_commit, p.told_merge_base, p.told_base, p.merge_commit, u.username AS merged_by, p.merged_at,
                p.is_draft, au.username AS auto_merge_by, p.auto_merge_style, p.auto_merge_delete, p.auto_merge_head
             FROM pull_requests p
             LEFT JOIN users u ON u.id = p.merged_by
             LEFT JOIN users au ON au.id = p.auto_merge_by
             LEFT JOIN repositories hr ON hr.id = p.head_repo_id
             LEFT JOIN users hu ON hu.id = hr.owner_id
             WHERE p.issue_id IN (SELECT value FROM json_each(?1))",
        )
        .bind(serde_json::to_string(issues).map_err(anyhow::Error::from)?)
        .fetch_all(&self.db)
        .await?;
        Ok(pulls.into_iter().map(|pull| (pull.issue_id, pull)).collect())
    }

    /// Records a merge: by `actor` through the web UI (with the merge
    /// commit), or detected after a push. `bases` are the merge bases from
    /// before it; if they aren't known, those recorded last are kept. With a
    /// merge commit also if somebody closed it meanwhile, as it's in the
    /// branch by now.
    pub(crate) async fn mark_merged(
        &self,
        issue: &Issue,
        actor: Option<i64>,
        bases: &[Oid],
        head_commit: Oid,
        merge_commit: Option<Oid>,
    ) -> Result<()> {
        let now = now();
        let mut tx = self.write_tx().await?;
        let done = sqlx::query(
            "UPDATE issues SET state = 'merged', closed_at = ?2
             WHERE id = ?1 AND (state = 'open' OR (state = 'closed' AND ?3))",
        )
        .bind(issue.id)
        .bind(now)
        .bind(merge_commit.is_some())
        .execute(&mut *tx)
        .await?;
        if done.rows_affected() == 0 {
            return invalid("This pull request is not open.");
        }
        sqlx::query(
            "UPDATE pull_requests SET base_commit = COALESCE(?2, NULLIF(base_commit, '')), head_commit = ?3,
                merge_commit = ?4, merged_by = ?5, merged_at = ?6,
                auto_merge_by = NULL, auto_merge_head = NULL
             WHERE issue_id = ?1",
        )
        .bind(issue.id)
        .bind(base_commit(bases))
        .bind(head_commit.to_string())
        .bind(merge_commit.map(|c| c.to_string()))
        .bind(actor)
        .bind(now)
        .execute(&mut *tx)
        .await?;
        // From now on they are the repository's own.
        sqlx::query("DELETE FROM pull_copies WHERE issue_id = ?1").bind(issue.id).execute(&mut *tx).await?;
        insert_comment(&mut tx, issue.id, actor, "merged", "").await?;
        tx.commit().await?;
        self.record(Activity::Issue { issue_id: issue.id, actor, action: IssueAction::Merged }).await;
        self.move_cards_of(issue.id, false, actor).await
    }

    /// Brings the open pull requests into or out of repository `repo_id` up
    /// to date, after `pusher` pushed something to it: see
    /// [`sync_pull`](Self::sync_pull).
    pub async fn sync_pulls(&self, repo_id: i64, pusher: Option<i64>) -> Result<()> {
        self.sync_pushed(repo_id, |pushed| pushed.any = Some(pusher)).await
    }

    /// [`sync_pulls`](Self::sync_pulls) for those with one of the branches
    /// that `pusher` changed.
    pub(crate) async fn sync_branches(&self, repo_id: i64, pusher: Option<i64>, changes: &[RefChange]) -> Result<()> {
        self.sync_pushed(repo_id, |pushed| {
            for change in changes {
                let Some(branch) = change.name.strip_prefix("refs/heads/") else { continue };
                let moved = Moved { by: pusher, from: change.old, to: change.new };
                pushed.branches.entry(branch.to_owned()).or_default().push(moved);
            }
        })
        .await
    }

    /// [`sync_pulls`](Self::sync_pulls) in the background. Nobody pushed just
    /// now, but any branch can have moved unnoticed.
    pub(crate) fn sync_pulls_soon(&self, repo_id: i64) {
        let core = self.clone();
        self.follow_up(async move {
            let any = |pushed: &mut Pushed| {
                pushed.any.get_or_insert(None);
            };
            core.sync_logged(repo_id, any).await;
        });
    }

    /// Brings one pull request into `base_ref` up to date in the background,
    /// with its branch in repository `head_repo_id`: pushes passed it by
    /// before it was open, or into that branch.
    pub(crate) fn sync_pull_soon(&self, issue: &Issue, base_ref: &str, head_repo_id: i64) {
        let (core, repo_id, number, base_ref) = (self.clone(), issue.repo_id, issue.number, base_ref.to_owned());
        self.follow_up(async move {
            core.sync_pull(repo_id, number, &base_ref, head_repo_id, &Pushed::default()).await;
            core.auto_merge_soon(repo_id);
        });
    }

    /// After new commits of a fork were copied because somebody looked at a
    /// pull request: announces them, in the background, if the push they
    /// came with doesn't. That one knows whose they are, so it goes first.
    pub(crate) fn sync_unless_pushed(&self, fork: i64, branch: String) {
        let core = self.clone();
        tokio::spawn(async move {
            tokio::time::sleep(PUSH_GOES_FIRST).await;
            core.sync_logged(fork, move |pushed| {
                pushed.branches.entry(branch).or_default();
            })
            .await;
        });
    }

    async fn sync_logged(&self, repo_id: i64, add: impl FnOnce(&mut Pushed)) {
        if let Err(e) = self.sync_pushed(repo_id, add).await {
            tracing::warn!(repo = repo_id, "updating pull requests failed: {e}");
        }
    }

    /// Goes through the pull requests with the branches that `add` adds.
    /// One pass at a time: those who come meanwhile leave what was pushed to
    /// the next one, which takes all of it. When this returns, a pass with
    /// what was added is done.
    async fn sync_pushed(&self, repo_id: i64, add: impl FnOnce(&mut Pushed)) -> Result<()> {
        let sync = self.pull_sync.of(repo_id);
        add(&mut sync.pushed.lock().unwrap_or_else(|e| e.into_inner()));
        let _pass = sync.pass.lock().await;
        let pushed = std::mem::take(&mut *sync.pushed.lock().unwrap_or_else(|e| e.into_inner()));
        if pushed.is_empty() {
            return Ok(());
        }
        let branches = match pushed.any {
            Some(_) => None,
            None => Some(serde_json::to_string(&pushed.branches.keys().collect::<Vec<_>>()).map_err(anyhow::Error::from)?),
        };
        macro_rules! open_pulls {
            ($which:literal) => {
                concat!(
                    "SELECT i.repo_id, i.number, p.base_ref, p.head_ref, p.head_repo_id, p.head_commit,
                        p.auto_merge_by, p.auto_merge_head
                     FROM issues i
                     JOIN pull_requests p ON p.issue_id = i.id
                     JOIN repositories r ON r.id = i.repo_id
                     WHERE i.state = 'open' AND r.archived_at IS NULL AND ",
                    $which,
                    " ORDER BY i.repo_id, i.number"
                )
            };
        }
        let here: Vec<OpenPull> = sqlx::query_as(open_pulls!(
            "i.repo_id = ?1 AND (?2 IS NULL OR p.base_ref IN (SELECT value FROM json_each(?2))
                    OR (p.head_repo_id = ?1 AND p.head_ref IN (SELECT value FROM json_each(?2))))"
        ))
        .bind(repo_id)
        .bind(&branches)
        .fetch_all(&self.db)
        .await?;
        // This is their fork.
        let elsewhere: Vec<OpenPull> = sqlx::query_as(open_pulls!(
            "p.head_repo_id = ?1 AND i.repo_id != ?1 AND (?2 IS NULL OR p.head_ref IN (SELECT value FROM json_each(?2)))"
        ))
        .bind(repo_id)
        .bind(&branches)
        .fetch_all(&self.db)
        .await?;
        let _turn = match here.len() + elsewhere.len() > MANY {
            true => Some(self.many_pulls.of(self.account_of(repo_id).await?).lock_owned().await),
            false => None,
        };
        let repos: HashSet<i64> = here.iter().chain(&elsewhere).map(|pull| pull.repo_id).collect();
        let (here, tips) = self.changed_pulls(repo_id, here, &pushed).await?;
        for pull in here.iter().chain(&elsewhere) {
            self.sync_pull(pull.repo_id, pull.number, &pull.base_ref, repo_id, &pushed).await;
        }
        {
            let since = sync.pushed.lock().unwrap_or_else(|e| e.into_inner());
            for (branch, tip) in tips {
                if !since.failed.contains(&branch) {
                    self.pull_bases.insert((repo_id, branch), tip);
                }
            }
        }
        // New commits may have been what auto-merge waited for (a stale
        // review dismissed, conflicts resolved).
        for repo in repos {
            self.auto_merge_soon(repo);
        }
        Ok(())
    }

    /// Those of the `open` pull requests into repository `repo_id` that
    /// something changed about with what was `pushed`, and where their base
    /// branches are after that: see [`changed`]. The branches are forgotten
    /// until all of these are up to date.
    async fn changed_pulls(&self, repo_id: i64, open: Vec<OpenPull>, pushed: &Pushed) -> Result<(Vec<OpenPull>, Tips)> {
        if open.is_empty() {
            return Ok(Default::default());
        }
        let mut bases = HashMap::new();
        for branch in open.iter().map(|pull| &pull.base_ref) {
            if (pushed.any.is_some() || pushed.branches.contains_key(branch)) && !bases.contains_key(branch) {
                let known = self.pull_bases.remove(&(repo_id, branch.clone()));
                // Going through all makes up for whatever went wrong.
                let known = known.filter(|_| pushed.any.is_none());
                bases.insert(branch.clone(), (known, pushed.to(branch).to_vec()));
            }
        }
        self.git(repo_id, move |g| Ok(changed(g, repo_id, open, bases))).await
    }

    /// Where a branch of a repository is.
    async fn branch_tip(&self, repo_id: i64, branch: &str) -> Result<Option<Oid>> {
        let branch = branch.to_owned();
        self.git(repo_id, move |g| Ok(g.branch_tip(&branch))).await
    }

    /// Brings an open pull request into `base_ref` up to date after a push to
    /// `pushed_to` (the repository it's for, or the fork its head is in): has
    /// the new commits copied from the fork, announces them, and marks it
    /// merged if the base branch got them (outside keel, e.g. with `git
    /// push`). One that can't be read doesn't keep others from it, so this
    /// only logs what went wrong.
    async fn sync_pull(&self, repo_id: i64, number: i64, base_ref: &str, pushed_to: i64, pushed: &Pushed) {
        for _ in 0..5 {
            match self.sync_pull_once(repo_id, number, pushed_to, pushed).await {
                Ok(true) => return,
                // Again, as its branches are now.
                Ok(false) => {}
                Err(e) => {
                    tracing::warn!(repo = repo_id, "updating pull request #{number} failed: {e}");
                    break;
                }
            }
        }
        // The next push to its base branch goes through all of them.
        let sync = self.pull_sync.of(repo_id);
        let mut since = sync.pushed.lock().unwrap_or_else(|e| e.into_inner());
        since.failed.insert(base_ref.to_owned());
        self.pull_bases.invalidate(&(repo_id, base_ref.to_owned()));
    }

    /// See [`sync_pull`](Self::sync_pull). `false` if a branch moved
    /// meanwhile, so that something else may be right now.
    async fn sync_pull_once(&self, repo_id: i64, number: i64, pushed_to: i64, pushed: &Pushed) -> Result<bool> {
        let open = async || -> Result<Option<(Issue, PullRequest)>> {
            let Some(issue) = self.issue(repo_id, number).await?.filter(Issue::is_open) else { return Ok(None) };
            Ok(self.pull(issue.id).await?.map(|pull| (issue, pull)))
        };
        let Some((mut issue, mut pull)) = open().await? else { return Ok(true) };
        // A push to the base needn't wait for what a fork has.
        if pushed_to != repo_id {
            self.pull_tips_by(&issue, &pull, None).await?;
            // Others may have written down something else since.
            let Some(now) = open().await? else { return Ok(true) };
            (issue, pull) = now;
        }
        // First this: whoever keeps other commits later may know of newer
        // ones.
        let kept = self.git(repo_id, move |g| Ok(g.ref_tip(&pull_ref(number)))).await?;
        let tips = self.known_tips(&issue, &pull).await?;
        // If its branch was deleted, those it had can still be merged.
        let bases = match (tips.base, tips.head.or(kept)) {
            (Some(base), Some(head)) => Some((head, self.git(repo_id, move |g| g.merge_bases(base, head)).await?)),
            _ => None,
        };
        if let Some(head) = tips.head {
            // Those of a fork are kept since they were copied.
            if kept != Some(head) && !pull.is_cross_repo(&issue) {
                // If it's merged meanwhile, what was merged is kept.
                let sync = self.pull_sync.of(repo_id);
                let _turn = sync.merging.lock().await;
                if open().await?.is_none() {
                    return Ok(true);
                }
                if !self.keep_commits(repo_id, number, kept, head).await {
                    return Ok(false);
                }
            }
            // The base's branch can have the same name as the fork's.
            let pusher = if pull.head_repo_id == Some(pushed_to) { pushed.by(&pull.head_ref) } else { None };
            if !self.record_head(&issue, &pull, kept, head, bases.as_ref().map(|(_, b)| b.as_slice()), pusher).await? {
                return Ok(false);
            }
        }
        if let Some((head, bases)) = bases {
            if bases == [head] {
                // Somebody may be merging it here at the moment.
                let sync = self.pull_sync.of(repo_id);
                let _turn = sync.merging.lock().await;
                let Some((issue, now)) = open().await? else { return Ok(true) };
                // Newer commits of a fork may have been copied while this
                // waited.
                let copied = pull.is_cross_repo(&issue) && self.known_tips(&issue, &now).await?.head != Some(head);
                if copied || now.base_ref != pull.base_ref {
                    return Ok(false);
                }
                // The fork can have a branch of the same name.
                let pushes = if pushed_to == repo_id { pushed.to(&pull.base_ref).to_vec() } else { Vec::new() };
                let (push, before) = self
                    .git(repo_id, move |g| {
                        let push = brought(g, &pushes, head);
                        let from = push.and_then(|p| p.from);
                        Ok((push, from.map_or(Ok(Vec::new()), |from| g.merge_bases(from, head))?))
                    })
                    .await?;
                if push.is_some_and(|p| p.from.is_some()) || pull.was_merged(head) {
                    let unknown = pushed.any.flatten().filter(|_| pushed_to == repo_id);
                    self.mark_merged(&issue, push.map_or(unknown, |p| p.by), &before, head, None).await?;
                    return Ok(true);
                }
            }
            self.record_bases(&issue, &pull, head, &bases).await?;
        }
        if pushed_to == repo_id && !pushed.is_empty() && !pull.is_cross_repo(&issue) {
            // What was pushed here meanwhile comes next.
            return Ok(true);
        }
        // Others may have dealt with that already, with this one as it was.
        let now = self.known_tips(&issue, &pull).await?;
        Ok(now.base == tips.base && (tips.head.is_none() || now.head == tips.head))
    }

    /// Keeps commit `head` of a pull request, whatever becomes of its
    /// branch, instead of `kept`. `false` if there's something else by now.
    async fn keep_commits(&self, repo_id: i64, number: i64, kept: Option<Oid>, head: Oid) -> bool {
        let set = move |g: &GitRepo| move_ref(g, &pull_ref(number), head, kept.unwrap_or(Oid::ZERO_SHA1));
        self.git(repo_id, set).await.unwrap_or_else(|e| {
            tracing::warn!(repo = repo_id, "keeping the commits of pull request #{number}: {e}");
            true
        })
    }

    /// Records the `bases` of `head`, unless somebody else recorded another
    /// head or base branch meanwhile, with its own.
    async fn record_bases(&self, issue: &Issue, pull: &PullRequest, head: Oid, bases: &[Oid]) -> Result<()> {
        let bases = base_commit(bases);
        if bases != pull.base_commit {
            sqlx::query(
                "UPDATE pull_requests SET base_commit = ?2
                 WHERE issue_id = ?1 AND merged_at IS NULL AND (head_commit = ?3 OR head_commit IS NULL)
                   AND base_ref = ?4",
            )
            .bind(issue.id)
            .bind(bases)
            .bind(head.to_string())
            .bind(&pull.base_ref)
            .execute(&self.db)
            .await?;
        }
        Ok(())
    }

    /// Records that the head of an open pull request is at `head` now, by
    /// `pusher`, and `bases` with it if the base branch exists: see
    /// [`PullRequest::was_merged`]. If it was elsewhere before, that is
    /// announced: once, however many notice it at the same time, as only one
    /// of them can change what was recorded. For the others it's `false`:
    /// that may have been another commit, and an older one. New commits turn
    /// auto-merge off.
    async fn record_head(
        &self,
        issue: &Issue,
        pull: &PullRequest,
        kept: Option<Oid>,
        head: Oid,
        bases: Option<&[Oid]>,
        pusher: Option<i64>,
    ) -> Result<bool> {
        let new = head.to_string();
        let unexpected = pull.auto_merge_by.is_some() && pull.auto_merge_head.as_ref() != Some(&new);
        let known = pull.head_commit.as_ref() == Some(&new);
        if known && !unexpected {
            return Ok(true);
        }
        // Before 0.28 only the ref said where it was.
        let before = pull.head().or(kept);
        let kind = match before.filter(|b| *b != head) {
            None => None,
            Some(before) => {
                // Not if the old commits are gone.
                let builds_on = self.git(issue.repo_id, move |g| Ok(g.is_ancestor(before, head).unwrap_or(false))).await?;
                Some(if builds_on { "pushed" } else { "force_pushed" })
            }
        };
        let mut tx = self.write_tx().await?;
        let recorded = sqlx::query(
            "UPDATE pull_requests SET head_commit = ?2, base_commit = CASE WHEN ?4 THEN ?5 ELSE base_commit END
             WHERE issue_id = ?1 AND head_commit IS ?3 AND head_commit IS NOT ?2 AND merged_at IS NULL
               AND base_ref = ?6",
        )
        .bind(issue.id)
        .bind(&new)
        .bind(&pull.head_commit)
        .bind(bases.is_some())
        .bind(bases.and_then(base_commit))
        .bind(&pull.base_ref)
        .execute(&mut *tx)
        .await?;
        if recorded.rows_affected() == 0 && !known {
            return Ok(false);
        }
        if let Some(kind) = kind {
            insert_push(&mut tx, issue.id, pusher, kind, &new).await?;
        }
        // Not if somebody turned it on for these meanwhile.
        let stopped = match unexpected && still_waits(&mut tx, pull).await? {
            true => stop_waiting(&mut tx, issue.id, None, Stopped::NEW_COMMITS).await?,
            false => None,
        };
        tx.commit().await?;
        if kind.is_some() {
            self.record(Activity::Issue { issue_id: issue.id, actor: pusher, action: IssueAction::Synchronized }).await;
        }
        if let Some(stopped) = stopped {
            self.record(Activity::Issue { issue_id: issue.id, actor: None, action: IssueAction::AutoMergeDisabled(stopped) }).await;
        }
        Ok(true)
    }
}

/// The first of the `pushes` to a branch that brought `head` into it. If the
/// branch was new, it can have been there before.
fn brought(git: &GitRepo, pushes: &[Moved], head: Oid) -> Option<Moved> {
    // If where the branch was is gone by now, it can have been there as well.
    let had = |push: &Moved| push.from.is_some_and(|from| git.is_ancestor(head, from).unwrap_or(true));
    let has = |push: &Moved| push.to.is_some_and(|to| git.is_ancestor(head, to).unwrap_or(false));
    pushes.iter().copied().find(|push| has(push) && !had(push))
}

/// [`Core::open_pull_between`], also in a transaction.
async fn open_pull<'c>(
    db: impl sqlx::SqliteExecutor<'c>,
    repo_id: i64,
    base_ref: &str,
    head_repo_id: i64,
    head_ref: &str,
) -> Result<Option<i64>> {
    let row: Option<(i64,)> = sqlx::query_as(
        "SELECT i.number FROM issues i JOIN pull_requests p ON p.issue_id = i.id
         WHERE i.repo_id = ?1 AND i.state = 'open' AND p.base_ref = ?2 AND p.head_repo_id = ?3
           AND p.head_ref = ?4",
    )
    .bind(repo_id)
    .bind(base_ref)
    .bind(head_repo_id)
    .bind(head_ref)
    .fetch_optional(db)
    .await?;
    Ok(row.map(|(n,)| n))
}

/// Adds the timeline entry for new commits, `kind` (`pushed` or
/// `force_pushed`) by `pusher`, of which `head` is the newest. Several in a
/// row by the same person are one entry.
async fn insert_push(conn: &mut sqlx::SqliteConnection, issue_id: i64, pusher: Option<i64>, kind: &str, head: &str) -> Result<()> {
    let last = sqlx::query(
        "UPDATE comments SET commit_id = ?2, created_at = ?3, updated_at = ?3,
            kind = CASE WHEN ?4 = 'pushed' THEN kind ELSE ?4 END
         WHERE id = (SELECT MAX(id) FROM comments WHERE issue_id = ?1)
           AND kind IN ('pushed', 'force_pushed') AND author_id IS ?5",
    )
    .bind(issue_id)
    .bind(head)
    .bind(now())
    .bind(kind)
    .bind(pusher)
    .execute(&mut *conn)
    .await?;
    if last.rows_affected() > 0 {
        return touch(conn, issue_id).await;
    }
    let id = insert_comment(conn, issue_id, pusher, kind, "").await?;
    sqlx::query("UPDATE comments SET commit_id = ?2 WHERE id = ?1").bind(id).bind(head).execute(conn).await?;
    Ok(())
}

fn already_open(number: i64) -> String {
    format!("Pull request #{number} for these branches is already open.")
}

/// An error unless there's something to merge into `base_ref` from commit
/// `head` of `head_ref`, with the merge bases `bases`.
fn ensure_mergeable(base_ref: &str, head_ref: &str, bases: &[Oid], head: Oid) -> Result<()> {
    if bases.is_empty() {
        return invalid(format!("{base_ref} and {head_ref} have no commit in common, so they can’t be merged."));
    }
    if bases == [head] {
        return invalid(format!("{base_ref} already contains all commits of {head_ref}."));
    }
    Ok(())
}

/// What somebody saw of a pull request that they merge or review: if it's
/// something else by now, that's refused.
#[derive(Clone, Copy, Debug, Default)]
pub struct Seen<'a> {
    /// Its newest commit.
    pub head: Option<&'a str>,
    /// The branch it's to be merged into. Without it, that's what it is when
    /// they ask.
    pub base: Option<&'a str>,
}

impl<'a> From<Option<&'a str>> for Seen<'a> {
    fn from(head: Option<&'a str>) -> Self {
        Self { head, base: None }
    }
}

/// What whoever merges or reviews a pull request is told if it's to be
/// merged into another branch by now, `base_ref`.
pub(crate) fn other_base(base_ref: &str) -> String {
    format!("The base branch was changed to {base_ref} since you loaded this pull request.")
}

/// Also if the fork is gone that it was in, with its large files.
pub(crate) const NO_BRANCH: &str = "A branch is missing.";
const NEW_COMMITS: &str = "New commits were pushed to this pull request. Reload and try again.";

/// An error unless the pull request `issue` is open.
pub(crate) fn ensure_open(issue: &Issue) -> Result<()> {
    match issue.state.as_str() {
        "open" => Ok(()),
        "merged" => invalid("This pull request is merged already."),
        _ => invalid("This pull request is not open."),
    }
}

/// Why a pull request can't be merged that brings nothing (see
/// [`PullRequest::was_merged`]).
fn nothing_to_merge(pull: &PullRequest) -> String {
    format!("{} already contains all commits of {}, so there’s nothing to merge.", pull.base_ref, pull.head_ref)
}

/// Commits listed in a squash commit's message.
const SQUASH_LIST: usize = 250;
/// Co-authors named in a squash commit's message.
const SQUASH_AUTHORS: usize = 100;

/// The message of the commit that all of a pull request's are squashed into.
fn squash_message(title: &str, number: i64, commits: &Squashed) -> String {
    let mut message = format!("{} (#{number})\n", one_line(title));
    match commits.earlier {
        0 => {}
        1 => message.push_str("\n* 1 earlier commit"),
        n => message.push_str(&format!("\n* {n} earlier commits")),
    }
    for summary in &commits.summaries {
        message.push_str("\n* ");
        message.push_str(summary);
    }
    // The first one is the author of the commit. These are read by git and
    // shown on commit pages.
    let others: Vec<_> = commits.authors.iter().skip(1).take(SQUASH_AUTHORS).collect();
    if !others.is_empty() {
        message.push('\n');
    }
    for author in others {
        message.push_str("\nCo-authored-by: ");
        message.push_str(author);
    }
    message
}

/// How a pull request is to be merged.
pub(crate) struct Merging<'a> {
    pub style: MergeStyle,
    /// Whether its branch is deleted afterwards.
    pub delete_branch: bool,
    /// How it has to be.
    pub seen: Seen<'a>,
    /// Only if auto-merge, turned on by whoever merges it, is still on.
    pub auto: bool,
}

/// What merging a pull request did.
struct MergedPull {
    pull: PullRequest,
    /// Where the base branch was before and is now.
    base: Oid,
    tip: Oid,
    head: Oid,
    /// Whether it could be written down.
    recorded: Result<()>,
}

impl Core {
    /// Merges an open pull request as `user` (who needs write access), if
    /// the base branch's rules allow it, and optionally deletes the head
    /// branch (see [`head_to_delete`](Self::head_to_delete)). Rejects with
    /// Conflict if it isn't as they have `seen` it any more. Returns the
    /// merge commit, or where the base branch is if it had all of it
    /// already.
    pub async fn merge_pull(
        &self,
        repo: &Repo,
        issue: &Issue,
        user: &User,
        style: MergeStyle,
        delete_branch: bool,
        seen: impl Into<Seen<'_>>,
    ) -> Result<Oid> {
        self.merge_as(repo, issue, user, Merging { style, delete_branch, seen: seen.into(), auto: false }).await
    }

    pub(crate) async fn merge_as(&self, repo: &Repo, issue: &Issue, user: &User, how: Merging<'_>) -> Result<Oid> {
        self.ensure_may_merge(repo, user).await?;
        ensure_open(issue)?;
        if self.is_mirror(repo.id).await? {
            return invalid("This repository is a mirror and can't be changed here.");
        }
        let pull = self.pull(issue.id).await?.ok_or(Error::NotFound)?;
        let tips = self.pull_tips(issue, &pull).await?;
        if let Some(behind) = &tips.behind {
            return conflict(behind.message());
        }
        let Some(head) = tips.head else {
            return invalid(NO_BRANCH);
        };
        if how.seen.head.is_some_and(|expected| expected != head.to_string()) {
            return conflict(NEW_COMMITS);
        }
        let merged = {
            let sync = self.pull_sync.of(repo.id);
            let _turn = sync.turn_to_merge().await?;
            // Into the branch they saw, or else what it was when they asked.
            let seen = Seen { base: how.seen.base.or(Some(&pull.base_ref)), ..how.seen };
            self.merge_now(repo, issue.number, user, &Merging { seen, ..how }, head).await?
        };
        let MergedPull { pull, base, tip, head, recorded } = merged;
        let mut changes = Vec::new();
        if tip != base {
            changes.push(RefChange::branch(&pull.base_ref, Some(base), Some(tip)));
        }
        if how.delete_branch {
            // It can be deleted by hand if that fails, but what follows from
            // merging can't.
            match self.delete_head(issue, &pull, user, head).await {
                Ok(Some((id, deletion))) if id == repo.id => changes.push(deletion),
                Ok(Some((id, deletion))) => {
                    if let Err(e) = self.after_push(id, Some(user.id), vec![deletion]).await {
                        tracing::warn!(repo = id, "after deleting the branch of a pull request: {e}");
                    }
                }
                Ok(None) => {}
                Err(e) => tracing::warn!(repo = repo.id, "deleting the branch of pull request #{}: {e}", issue.number),
            }
        }
        if !changes.is_empty() {
            self.after_push(repo.id, Some(user.id), changes).await?;
        }
        recorded?;
        Ok(tip)
    }

    /// Merges pull request `number`, which has to be at `head`, and writes
    /// that down, but nothing of what follows from it. For whoever holds
    /// [`PullSync::merging`]: everything is looked at again, as others may
    /// have changed it before.
    async fn merge_now(&self, repo: &Repo, number: i64, user: &User, how: &Merging<'_>, head: Oid) -> Result<MergedPull> {
        let style = how.style;
        let (repo, user) = &self.still_may_merge(repo, user).await?;
        let issue = self.issue(repo.id, number).await?.ok_or(Error::NotFound)?;
        ensure_open(&issue)?;
        let pull = self.pull(issue.id).await?.ok_or(Error::NotFound)?;
        let waits = |pull: &PullRequest| {
            pull.auto_merge_by.as_ref() == Some(&user.username) && crate::parse_style(&pull.auto_merge_style) == Some(style)
        };
        let same_base = how.seen.base.is_none_or(|base| base == pull.base_ref);
        if how.auto && !(same_base && waits(&pull)) {
            return Err(Error::Busy("Auto-merge was turned off or changed at this moment.".into()));
        }
        if !same_base {
            return conflict(other_base(&pull.base_ref));
        }
        if pull.is_draft {
            return invalid("This pull request is still a draft.");
        }
        let tips = self.known_tips(&issue, &pull).await?;
        // The fork of an imported one never was here, and isn't needed.
        let Some(base) = tips.base.filter(|_| pull.head_repo_id.is_some() || pull.left_behind(&issue)) else {
            return invalid(NO_BRANCH);
        };
        if tips.head != Some(head) {
            return conflict(NEW_COMMITS);
        }
        let check = self.merge_check(repo, &issue, &pull, Some(&head.to_string())).await?;
        if let Some(blocked) = check.blocked() {
            return invalid(format!("{} is protected: {blocked}", pull.base_ref));
        }
        let bases = self.git(repo.id, move |g| g.merge_bases(base, head)).await?;
        if bases.is_empty() {
            return invalid("The branches have no commit in common, so they can’t be merged.");
        }
        if bases == [head] {
            // Merged already, by a request that was cut off before it was
            // recorded.
            if !pull.was_merged(head) {
                return invalid(nothing_to_merge(&pull));
            }
            self.mark_merged(&issue, Some(user.id), &[], head, None).await?;
            return Ok(MergedPull { pull, base, tip: base, head, recorded: Ok(()) });
        }
        // keel signs the commits it makes. But only a squash is one of
        // whoever merges: a merge brings the pull request's own, and
        // rebased, each still says who wrote it, which nobody verified.
        if check.rule.as_ref().is_some_and(|r| r.require_signed)
            && style != MergeStyle::Squash
            && let Some(why) = self.unverified(repo.id, &pull.base_ref, base, head).await?
        {
            return invalid(format!("{why} Squash and merge instead, which makes one new, signed commit."));
        }
        // The commit stays, and everybody can read it.
        let public = match pull.head_repo_id {
            Some(id) => self.repo_by_id(id).await?.is_some_and(|head| !head.is_private),
            None => false,
        };
        let head_label = pull.head_label_for(&issue, public);
        let (message, author) = match style {
            MergeStyle::Merge => {
                (format!("Merge pull request #{number} from {head_label}\n\n{}", one_line(&issue.title)), None)
            }
            MergeStyle::Squash => {
                let since = bases.clone();
                let commits = self.git(repo.id, move |g| g.squashed(&since, head, SQUASH_LIST)).await?;
                (squash_message(&issue.title, number, &commits), commits.authors.into_iter().next())
            }
            // Each commit keeps its own.
            MergeStyle::Rebase => (String::new(), None),
        };
        // Those of a fork become the repository's own.
        let fork = pull.head_repo_id.filter(|id| *id != repo.id);
        let (files, room) = match fork {
            Some(fork) => self.room_for(fork, repo, &issue, base, head).await.map(|(files, room)| (files, Some(room)))?,
            None => (Vec::new(), None),
        };
        let (name, email, signer) = (user.username.clone(), self.commit_email(user), self.signer());
        let merged = self.git(repo.id, move |g| {
            let who = Identity::new(&name, &email).signed_by(&*signer).for_author(author.as_deref());
            Ok(g.merge(base, head, style, &message, &who))
        });
        let tip = match merged.await? {
            Err(keel_git::Error::Rebase(why)) => return invalid(format!("Couldn’t rebase: {why}. Merge or squash it instead.")),
            // E.g. a `.gitmodules` git would refuse in a push.
            Err(keel_git::Error::Refused(why)) => return invalid(format!("Can't merge: {why}.")),
            Err(keel_git::Error::Conflicts) => {
                return conflict(format!("There are conflicts with {}, which have to be resolved first.", pull.base_ref));
            }
            merged => merged?,
        };
        // That can have taken a while.
        self.still_may_merge(repo, user).await?;
        let moved = || conflict(format!("Somebody pushed to {} at the same moment. Reload and try again.", pull.base_ref));
        if self.branch_tip(repo.id, &pull.base_ref).await? != Some(base) {
            return moved();
        }
        // First, so that nothing that goes wrong can leave the branch with
        // commits whose large files the repository can't read. If somebody
        // else is faster now, it can still read them: whoever pushes the same
        // ones may have been told that it has them.
        if let Some(fork) = fork
            && !self.link_lfs_from(fork, repo.id, &files).await?
        {
            return invalid(NO_BRANCH);
        }
        let branch = format!("refs/heads/{}", pull.base_ref);
        if !self.git(repo.id, move |g| move_ref(g, &branch, tip, base)).await? {
            return moved();
        }
        // It's merged: whatever fails now must not say otherwise, or the
        // next try would merge it once more.
        if let Err(e) = self.git(repo.id, move |g| g.update_ref(&pull_ref(number), Some(head), None)).await {
            tracing::warn!(repo = repo.id, "keeping the commits of pull request #{number}: {e}");
        }
        // Squashed, it can turn out to change nothing.
        let commit = (tip != base).then_some(tip);
        let recorded = self.mark_merged(&issue, Some(user.id), &bases, head, commit).await;
        if let Some(room) = room {
            room.stored();
        }
        Ok(MergedPull { pull, base, tip, head, recorded })
    }

    /// Before the commits of a pull request from `fork` are merged, those of
    /// `head` that `base` doesn't have: makes sure that the repository's
    /// owner has room for them and for the large files that they point to, as
    /// all of it counts towards their storage from then on. Returns the ids
    /// of these files, and that room.
    async fn room_for(&self, fork: i64, repo: &Repo, issue: &Issue, base: Oid, head: Oid) -> Result<(Vec<String>, Reservation)> {
        let files = self.lfs_files_between(fork, repo.id, base, head).await?;
        let owner = self.owner_of(repo.id).await?;
        // What the owner opened counts already.
        let (copied,): (i64,) =
            sqlx::query_as("SELECT COALESCE(SUM(bytes), 0) FROM pull_copies WHERE issue_id = ?1 AND user_id IS NOT ?2")
                .bind(issue.id)
                .bind(owner)
                .fetch_one(&self.db)
                .await?;
        let bytes = copied.max(0) as u64 + self.lfs_files_new_to(owner, fork, &files).await?;
        let room = self.reserve_storage(owner, bytes.max(1)).await?;
        Ok((files, room))
    }

    /// Deletes the head branch of a merged pull request, if `user` may do
    /// that and nobody pushed to it since it was at `head`. Returns the
    /// repository it was in and what changed there.
    async fn delete_head(&self, issue: &Issue, pull: &PullRequest, user: &User, head: Oid) -> Result<Option<(i64, RefChange)>> {
        let Some(repo) = self.head_to_delete(issue, pull, user).await? else { return Ok(None) };
        let deletion = RefChange::branch(&pull.head_ref, Some(head), None);
        let branch = deletion.name.clone();
        let deleted = self.git(repo.id, move |g| Ok(g.update_ref(&branch, None, Some(head)).is_ok())).await?;
        Ok(deleted.then_some((repo.id, deletion)))
    }

    /// The repository to delete a pull request's head branch from once it's
    /// merged, if `user` may do that. Not if it's the branch that
    /// repository shows, or if another open pull request needs it. In
    /// somebody else's fork it takes rights that `user` was given there, not
    /// just those an administrator has everywhere.
    pub async fn head_to_delete(&self, issue: &Issue, pull: &PullRequest, user: &User) -> Result<Option<Repo>> {
        let Some(id) = pull.head_repo_id else { return Ok(None) };
        let Some(repo) = self.repo_by_id(id).await? else { return Ok(None) };
        let mut user = user.clone();
        user.is_admin &= !pull.is_cross_repo(issue);
        if self.access(&repo, Some(&user)).await? < Access::Write
            || self.is_mirror(id).await?
            || !self.may_update_branch(id, &pull.head_ref, true, true).await?
        {
            return Ok(None);
        }
        let (needed,): (bool,) = sqlx::query_as(
            "SELECT EXISTS (
                SELECT 1 FROM pull_requests p JOIN issues i ON i.id = p.issue_id
                WHERE p.head_repo_id = ?1 AND p.head_ref = ?2 AND i.state = 'open' AND i.id != ?3
             ) OR EXISTS (
                SELECT 1 FROM issues i JOIN pull_requests p ON p.issue_id = i.id
                WHERE i.repo_id = ?1 AND i.state = 'open' AND p.base_ref = ?2 AND i.id != ?3
             )",
        )
        .bind(id)
        .bind(&pull.head_ref)
        .bind(issue.id)
        .fetch_one(&self.db)
        .await?;
        let shown = self.git(id, |g| Ok(g.head_branch())).await?;
        Ok(if needed || shown.as_deref() == Some(pull.head_ref.as_str()) { None } else { Some(repo) })
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::process::Command;

    /// A working copy to commit in and push from.
    pub(crate) struct Work(tempfile::TempDir);

    impl Work {
        /// With a commit on `main` that adds the file `a`.
        pub(crate) fn new() -> Self {
            let work = Self(tempfile::tempdir().unwrap());
            work.git(&["init", "-q", "-b", "main"]);
            work.commit("a", "1");
            work
        }

        pub(crate) fn git(&self, args: &[&str]) -> String {
            let out = Command::new("git")
                .args(["-c", "user.name=Ada", "-c", "user.email=ada@example.com"])
                .args(args)
                .current_dir(self.0.path())
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .output()
                .unwrap();
            assert!(out.status.success(), "{args:?}: {}", String::from_utf8_lossy(&out.stderr));
            String::from_utf8(out.stdout).unwrap().trim().to_owned()
        }

        /// The newest commit of the current branch.
        pub(crate) fn tip(&self) -> Oid {
            Oid::from_str(&self.git(&["rev-parse", "HEAD"])).unwrap()
        }

        /// Commits `file` with `content` on the current branch.
        pub(crate) fn commit(&self, file: &str, content: impl AsRef<[u8]>) -> Oid {
            std::fs::write(self.0.path().join(file), content).unwrap();
            self.git(&["add", "-A"]);
            self.git(&["commit", "-q", "-m", file]);
            self.tip()
        }

        /// Switches to a new branch at `start`.
        pub(crate) fn branch(&self, name: &str, start: &str) {
            self.git(&["checkout", "-q", "-B", name, start]);
        }

        pub(crate) fn push(&self, core: &Core, repo: &Repo, refs: &str) {
            self.git(&["push", "-q", "-f", core.repo_path(repo).to_str().unwrap(), refs]);
        }
    }

    /// Bytes that can't be compressed, others for each `seed`.
    pub(crate) fn noise(seed: u64, len: usize) -> Vec<u8> {
        let mut x = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
        let next = || {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            (x >> 32) as u8
        };
        std::iter::repeat_with(next).take(len).collect()
    }

    pub(crate) async fn with_branches(names: &[&str]) -> (Core, tempfile::TempDir, Work, User, Repo) {
        let (core, dir) = Core::for_tests().await;
        let ada = core.register("ada", "ada@example.com", "password1").await.unwrap();
        let repo = core.create_repo(&ada, "engine", "", false).await.unwrap();
        let work = Work::new();
        work.push(&core, &repo, "main");
        for name in names {
            work.branch(name, "main");
            work.commit(name, "1");
            work.push(&core, &repo, name);
        }
        (core, dir, work, ada, repo)
    }

    /// A closed pull request that nobody recorded the beginning of, its
    /// newest commit, and that of `main`.
    async fn without_beginning() -> (Core, tempfile::TempDir, Work, Repo, Issue, Oid, Oid) {
        let (core, dir, work, ada, repo) = with_branches(&["topic"]).await;
        let main = Oid::from_str(&work.git(&["rev-parse", "main"])).unwrap();
        let issue = core.create_pull(&repo, &ada, "Topic", "", "main", &repo, "topic", false).await.unwrap();
        core.set_issue_open(&issue, &ada, false).await.unwrap();
        core.finish().await;
        sqlx::query("UPDATE pull_requests SET base_commit = NULL, head_commit = 'later'").execute(&core.db).await.unwrap();
        let (issue, head) = (core.issue(repo.id, 1).await.unwrap().unwrap(), work.tip());
        (core, dir, work, repo, issue, head, main)
    }

    #[tokio::test]
    async fn what_tells_where_it_began() {
        let (core, _dir, work, repo, issue, head, main) = without_beginning().await;
        let [merge, began, base] = ["merge", "began", "base"].map(|file| work.commit(file, "1"));
        work.push(&core, &repo, "HEAD:elsewhere");
        let tree = Oid::from_str(&work.git(&["rev-parse", "HEAD^{tree}"])).unwrap();
        let gone = Oid::from_str(&"12".repeat(20)).unwrap();
        let nothing = core.pull(issue.id).await.unwrap().unwrap();
        let told = |merge_base: Oid, base: Oid| {
            PullRequest { told_merge_base: Some(merge_base.to_string()), told_base: Some(base.to_string()), ..nothing.clone() }
        };
        let something = told(began, base);
        let was = async |pull: &PullRequest| {
            let (tip, was) = core.traces_of(&issue, pull).await.unwrap().unwrap();
            assert_eq!(tip, head, "not where its branch was later");
            was
        };
        assert_eq!(was(&nothing).await, [main]);
        assert_eq!(was(&something).await, [began, base, main]);
        // The source can say anything.
        assert_eq!(was(&told(tree, gone)).await, [main]);
        // `master` is `main` by now, but others aren't.
        let into = |branch: &str, pull: &PullRequest| PullRequest { base_ref: branch.into(), ..pull.clone() };
        assert_eq!(was(&into("master", &nothing)).await, [main]);
        assert_eq!(was(&into("develop", &nothing)).await, []);
        assert_eq!(was(&into("develop", &something)).await, [began, base]);
        // If the merge doesn't tell, the branch would mislead.
        let merged = |by: Oid, pull: &PullRequest| PullRequest { merge_commit: Some(by.to_string()), ..pull.clone() };
        assert_eq!(was(&merged(merge, &something)).await, [merge, began, base]);
        assert_eq!(was(&merged(gone, &nothing)).await, []);

        // Until it's known, the API doesn't say that it ended where its
        // branch was later.
        for (beginning, says) in [(None, head), (Some(""), base)] {
            let set = sqlx::query("UPDATE pull_requests SET base_commit = ?1, head_commit = ?2").bind(beginning).bind(base.to_string());
            set.execute(&core.db).await.unwrap();
            assert_eq!(core.pull_json(&repo, &issue, None).await.unwrap()["head"]["sha"], says.to_string(), "{beginning:?}");
        }

        // Without its commits, nobody can say.
        core.git(repo.id, |g| g.update_ref(&pull_ref(1), None, None)).await.unwrap();
        assert_eq!(core.traces_of(&issue, &something).await.unwrap(), None);
    }

    #[tokio::test]
    async fn beginnings_are_recorded_once() {
        let (core, _dir, _, repo, issue, head, main) = without_beginning().await;
        let load = async || core.pull(issue.id).await.unwrap().unwrap();
        let recorded = async || {
            let (pull, json) = (load().await, core.pull_json(&repo, &issue, None).await.unwrap());
            assert_eq!(pull.head_commit, Some(head.to_string()));
            (pull.base_commit, json["merge_base"].as_str().map(str::to_owned))
        };
        let main_id = Some(main.to_string());
        let forget = async || sqlx::query("UPDATE pull_requests SET base_commit = NULL, told_merge_base = 'a', told_base = 'b'").execute(&core.db).await.unwrap();
        forget().await;
        let (mut first, mut second) = (load().await, load().await);
        assert_eq!((first.told_merge_base.as_deref(), first.told_base.as_deref()), (Some("a"), Some("b")));
        core.record_beginning(&issue, &mut first, head, &[main]).await;
        assert_eq!((recorded().await, first.merge_bases()), ((main_id.clone(), main_id.clone()), vec![main]));
        let now = load().await;
        assert_eq!((now.told_merge_base, now.told_base), (None, None), "nobody needs that any more");
        // Whoever comes later goes on with what they found.
        second.head_commit = Some(head.to_string());
        core.record_beginning(&issue, &mut second, head, &[main, head]).await;
        assert_eq!((recorded().await, second.merge_bases()), ((main_id.clone(), main_id), vec![main, head]));
        // Also that nothing tells.
        forget().await;
        core.record_beginning(&issue, &mut second, head, &[]).await;
        assert_eq!((recorded().await, second.merge_bases()), ((Some(String::new()), None), vec![]));
        core.record_beginning(&issue, &mut load().await, head, &[main]).await;
        assert_eq!(recorded().await, (Some(String::new()), None));

        // Somebody opened it again meanwhile, and pushed to it.
        forget().await;
        let mut late = PullRequest { head_commit: Some("before".into()), ..load().await };
        core.record_beginning(&issue, &mut late, head, &[main]).await;
        assert_eq!(recorded().await, (None, None));
        // What's pushed then is announced by whoever records it.
        let open = Issue { state: "open".into(), ..issue.clone() };
        let mut now = load().await;
        core.record_beginning(&open, &mut now, main, &[main, head]).await;
        assert_eq!(now.head_commit, Some(head.to_string()));
        assert_eq!(recorded().await, (Some(format!("{main} {head}")), None), "there's only room for one");
    }

    /// Its base branch was gone when somebody looked at it. Then that came
    /// back, with its commits.
    #[tokio::test]
    async fn merged_into_a_branch_that_was_gone() {
        let (core, _dir, work, ada, repo) = with_branches(&["topic"]).await;
        let main = work.git(&["rev-parse", "main"]);
        let issue = core.create_pull(&repo, &ada, "Topic", "", "main", &repo, "topic", false).await.unwrap();
        core.finish().await;
        sqlx::query("UPDATE pull_requests SET base_ref = 'develop', base_commit = ''").execute(&core.db).await.unwrap();
        work.branch("develop", "main");
        work.git(&["-c", "commit.gpgsign=false", "merge", "-q", "--no-ff", "-m", "merge", "topic"]);
        work.push(&core, &repo, "develop");
        core.sync_pulls(repo.id, Some(ada.id)).await.unwrap();
        assert_eq!(core.issue(repo.id, 1).await.unwrap().unwrap().state, "merged");
        let bytes = core.find_beginning(repo.id, 1).await.unwrap();
        assert_eq!((core.pull(issue.id).await.unwrap().unwrap().base_commit, bytes), (Some(main), 40));
    }

    pub(crate) async fn pull_head(core: &Core, repo: &Repo, number: i64) -> Option<Oid> {
        core.git(repo.id, move |g| Ok(g.ref_tip(&pull_ref(number)))).await.unwrap()
    }

    #[tokio::test]
    async fn who_may_open_them() {
        let (core, _dir, work, ada, repo) = with_branches(&["feature"]).await;
        let bob = core.register("bob", "bob@example.com", "password1").await.unwrap();
        let eve = core.register("eve", "eve@example.com", "password1").await.unwrap();
        let fork = core.fork_repo(&repo, &bob, "engine").await.unwrap();
        work.branch("topic", "main");
        let topic = work.commit("topic", "1");
        work.push(&core, &fork, "topic");
        // Whoever can push to neither can't, for a branch here or in a fork.
        for (by, from, branch) in [(&bob, &repo, "feature"), (&eve, &repo, "feature"), (&eve, &fork, "topic")] {
            let e = core.create_pull(&repo, by, "Mine", "", "main", from, branch, false).await.unwrap_err();
            assert!(matches!(&e, Error::Invalid(m) if m.starts_with("Only people who can push to ")), "{e:?}");
        }
        assert!(core.git(repo.id, move |g| Ok(g.commit_summary(topic).is_err())).await.unwrap(), "not copied");
        core.create_pull(&repo, &ada, "Theirs", "", "main", &fork, "topic", false).await.unwrap();
        core.set_collaborator(&repo, "eve", Access::Write).await.unwrap();
        core.create_pull(&repo, &eve, "Ours", "", "main", &repo, "feature", false).await.unwrap();
    }

    #[tokio::test]
    async fn nothing_in_common() {
        let (core, _dir, work, ada, repo) = with_branches(&["feature"]).await;
        work.git(&["checkout", "-q", "--orphan", "pages"]);
        work.commit("index.html", "1");
        work.push(&core, &repo, "pages");
        let e = core.create_pull(&repo, &ada, "Pages", "", "main", &repo, "pages", false).await.unwrap_err();
        assert!(matches!(&e, Error::Invalid(m) if m.contains("no commit in common")), "{e:?}");
        // The branch of an open one can still be replaced with such a one.
        let issue = core.create_pull(&repo, &ada, "Feature", "", "main", &repo, "feature", false).await.unwrap();
        work.push(&core, &repo, "pages:feature");
        core.sync_pulls(repo.id, Some(ada.id)).await.unwrap();
        assert_eq!(core.pull(issue.id).await.unwrap().unwrap().base_commit, None);
        for style in [MergeStyle::Merge, MergeStyle::Squash, MergeStyle::Rebase] {
            let e = core.merge_pull(&repo, &issue, &ada, style, false, None).await.unwrap_err();
            assert!(matches!(&e, Error::Invalid(m) if m.contains("no commit in common")), "{e:?}");
        }
        work.push(&core, &repo, "main:feature");
        work.branch("feature", "main");
        work.commit("b", "1");
        work.push(&core, &repo, "feature");
        core.sync_pulls(repo.id, Some(ada.id)).await.unwrap();
        core.merge_pull(&repo, &issue, &ada, MergeStyle::Merge, false, None).await.unwrap();
    }

    #[tokio::test]
    async fn merged_both_ways() {
        let (core, _dir, work, ada, repo) = with_branches(&["feature"]).await;
        let feature = work.tip();
        work.branch("main", "main");
        let main = work.commit("c", "1");
        // Both now have the other's commit, each with a merge of its own.
        work.git(&["merge", "-q", "--no-edit", "feature"]);
        work.push(&core, &repo, "main");
        work.branch("feature", "feature");
        work.git(&["merge", "-q", "--no-edit", &main.to_string()]);
        let head = work.commit("d", "1");
        work.push(&core, &repo, "feature");
        let issue = core.create_pull(&repo, &ada, "Feature", "", "main", &repo, "feature", false).await.unwrap();
        let bases = async || {
            let mut bases = core.pull(issue.id).await.unwrap().unwrap().merge_bases();
            bases.sort();
            bases
        };
        let mut both = [feature, main];
        both.sort();
        assert_eq!(bases().await, both);
        core.sync_pulls(repo.id, None).await.unwrap();
        assert_eq!(bases().await, both);
        core.merge_pull(&repo, &issue, &ada, MergeStyle::Merge, false, None).await.unwrap();
        assert_eq!(bases().await, both, "as it was before");
        let diff = core.git(repo.id, move |g| g.diff_since(&both, head, 10, 100)).await.unwrap();
        assert_eq!(diff.files.iter().map(|f| f.path()).collect::<Vec<_>>(), ["d"]);
    }

    #[tokio::test]
    async fn new_commits_are_announced_once() {
        let (core, _dir, work, ada, repo) = with_branches(&[]).await;
        let bob = core.register("bob", "bob@example.com", "password1").await.unwrap();
        let hook = core
            .create_webhook(crate::HookOwner::Repo(repo.id), "https://ci.example.com/x", "", &["pull_request".to_owned()], true)
            .await
            .unwrap();
        let fork = core.fork_repo(&repo, &bob, "engine").await.unwrap();
        // Otherwise, what follows could be who finds the new commits.
        core.finish().await;
        work.branch("topic", "main");
        work.commit("b", "1");
        work.push(&core, &fork, "topic");
        let issue = core.create_pull(&repo, &bob, "Add b", "", "main", &fork, "topic", false).await.unwrap();
        let pull = core.pull(issue.id).await.unwrap().unwrap();
        let sent = async || -> Vec<String> {
            let mut all = core.deliveries(hook.id, 50).await.unwrap();
            all.reverse();
            let new = all.iter().filter(|d| d.action == "synchronize");
            new.map(|d| {
                let payload: serde_json::Value = serde_json::from_str(&d.payload).unwrap();
                format!("{} by {}", payload["pull_request"]["head"]["sha"].as_str().unwrap(), payload["sender"]["login"].as_str().unwrap())
            })
            .collect()
        };
        let entries = async || -> Vec<(String, Option<String>, Option<String>)> {
            core.comments(issue.id).await.unwrap().into_iter().map(|c| (c.kind, c.author, c.commit_id)).collect()
        };
        let entry = |kind: &str, commit: Oid| (kind.to_owned(), Some("bob".to_owned()), Some(commit.to_string()));

        // Somebody looks at it before the push gets to it.
        let first = work.commit("b", "2");
        work.push(&core, &fork, "topic");
        assert_eq!(core.pull_tips(&issue, &pull).await.unwrap().head, Some(first));
        assert!(sent().await.is_empty() && entries().await.is_empty());
        let pass = || core.sync_pulls(fork.id, Some(bob.id));
        let (a, b, c) = tokio::join!(pass(), pass(), pass());
        a.and(b).and(c).unwrap();
        assert_eq!(sent().await, [format!("{first} by bob")]);
        assert_eq!(entries().await, [entry("pushed", first)]);

        // Several in a row are one entry, but each is announced.
        let to_topic = async |from: Oid, to: Oid| {
            core.sync_branches(fork.id, Some(bob.id), &[RefChange::branch("topic", Some(from), Some(to))]).await.unwrap();
        };
        let second = work.commit("b", "3");
        work.push(&core, &fork, "topic");
        to_topic(first, second).await;
        assert_eq!(entries().await, [entry("pushed", second)]);
        work.git(&["commit", "-q", "--amend", "-m", "Another"]);
        let third = work.tip();
        work.push(&core, &fork, "topic");
        to_topic(second, third).await;
        assert_eq!(entries().await, [entry("force_pushed", third)]);
        core.add_comment(&issue, &ada, "Thanks").await.unwrap();
        let fourth = work.commit("b", "4");
        work.push(&core, &fork, "topic");
        to_topic(third, fourth).await;
        assert_eq!(entries().await[2], entry("pushed", fourth));
        assert_eq!(sent().await, [first, second, third, fourth].map(|c| format!("{c} by bob")));

        // A push to the base's branch of the same name isn't one to it.
        work.branch("main", "main");
        let other = work.commit("c", "1");
        work.push(&core, &repo, "main:topic");
        core.sync_branches(repo.id, Some(ada.id), &[RefChange::branch("topic", None, Some(other))]).await.unwrap();
        assert_eq!((sent().await.len(), entries().await.len()), (4, 3));
        assert_eq!(pull_head(&core, &repo, 1).await, Some(fourth));
    }

    #[tokio::test]
    async fn each_is_updated_by_itself() {
        let (core, _dir, work, ada, repo) = with_branches(&["one", "two", "three"]).await;
        let (mut old, mut new) = (Vec::new(), Vec::new());
        for name in ["one", "two", "three"] {
            core.create_pull(&repo, &ada, name, "", "main", &repo, name, false).await.unwrap();
            work.git(&["checkout", "-q", name]);
            old.push(Some(work.tip()));
            new.push(Some(work.commit(name, "2")));
            work.push(&core, &repo, name);
        }
        let heads = async || {
            let mut heads = Vec::new();
            for number in 1..=3 {
                heads.push(pull_head(&core, &repo, number).await);
            }
            heads
        };
        // Only those whose branches were pushed to are looked at.
        let to_two = RefChange::branch("two", old[1], new[1]);
        core.sync_branches(repo.id, Some(ada.id), &[to_two, RefChange::branch("other", None, new[1])]).await.unwrap();
        assert_eq!(heads().await, [old[0], new[1], old[2]]);
        // A lock file that a killed git left is in the way of one of them.
        let lock = core.repo_path(&repo).join("refs/pull/1/head.lock");
        std::fs::write(&lock, "").unwrap();
        core.sync_pulls(repo.id, Some(ada.id)).await.unwrap();
        assert_eq!(heads().await, [old[0], new[1], new[2]]);
        std::fs::remove_file(&lock).unwrap();
        core.sync_pulls(repo.id, None).await.unwrap();
        assert_eq!(heads().await, new);
        // Opened from the same branch they were changed on: `ada` pushed.
        let issue = core.issue(repo.id, 1).await.unwrap().unwrap();
        let entries: Vec<_> = core.comments(issue.id).await.unwrap().into_iter().map(|c| (c.kind, c.author)).collect();
        assert_eq!(entries, [("pushed".to_owned(), Some("ada".to_owned()))]);
    }

    #[tokio::test]
    async fn branches_that_are_kept() {
        let (core, _dir, work, ada, repo) = with_branches(&["release", "feature", "next"]).await;
        let main = core.git(repo.id, |g| Ok(g.head_branch())).await.unwrap();
        assert_eq!(main.as_deref(), Some("main"));
        let bob = core.register("bob", "bob@example.com", "password1").await.unwrap();
        let eve = core.register("eve", "eve@example.com", "password1").await.unwrap();
        let open = async |by: &User, base: &str, from: &Repo, head: &str| {
            let issue = core.create_pull(&repo, by, head, "", base, from, head, false).await.unwrap();
            let pull = core.pull(issue.id).await.unwrap().unwrap();
            (issue, pull)
        };
        let deletes = async |(issue, pull): &(Issue, PullRequest), user: &User| {
            core.head_to_delete(issue, pull, user).await.unwrap().map(|r| r.id)
        };
        // The branch that's shown.
        work.git(&["checkout", "-q", "main"]);
        work.commit("c", "1");
        work.push(&core, &repo, "main");
        let release = open(&ada, "release", &repo, "main").await;
        assert_eq!(deletes(&release, &ada).await, None);
        core.merge_pull(&repo, &release.0, &ada, MergeStyle::Merge, true, None).await.unwrap();
        assert!(core.git(repo.id, |g| Ok(g.branch_tip("main").is_some())).await.unwrap());

        // One that another pull request goes into, or comes from as well.
        let feature = open(&ada, "main", &repo, "feature").await;
        assert_eq!(deletes(&feature, &ada).await, Some(repo.id));
        assert_eq!(deletes(&feature, &bob).await, None, "can't push");
        let stacked = open(&ada, "feature", &repo, "next").await;
        assert_eq!(deletes(&feature, &ada).await, None);
        core.set_issue_open(&stacked.0, &ada, false).await.unwrap();
        assert_eq!(deletes(&feature, &ada).await, Some(repo.id));
        let same = open(&ada, "release", &repo, "feature").await;
        assert_eq!(deletes(&feature, &ada).await, None);
        core.set_issue_open(&same.0, &ada, false).await.unwrap();

        // One in a fork takes rights there, which administrators don't get
        // from being one.
        let fork = core.fork_repo(&repo, &eve, "engine").await.unwrap();
        work.branch("topic", "main");
        work.commit("topic", "1");
        work.push(&core, &fork, "topic");
        let topic = open(&eve, "main", &fork, "topic").await;
        assert!(ada.is_admin);
        assert_eq!(deletes(&topic, &ada).await, None);
        assert_eq!(deletes(&topic, &eve).await, Some(fork.id));
        core.set_collaborator(&fork, "ada", Access::Write).await.unwrap();
        assert_eq!(deletes(&topic, &ada).await, Some(fork.id));
        // One in a mirror comes back with the next sync.
        sqlx::query("INSERT INTO mirrors (repo_id, url, next_sync_at, created_at) VALUES (?1, 'https://example.com/x', ?2, 0)")
            .bind(fork.id)
            .bind(i64::MAX)
            .execute(&core.db)
            .await
            .unwrap();
        assert_eq!(deletes(&topic, &eve).await, None);
        sqlx::query("DELETE FROM mirrors").execute(&core.db).await.unwrap();
        core.merge_pull(&repo, &topic.0, &ada, MergeStyle::Merge, true, None).await.unwrap();
        assert_eq!(core.git(fork.id, |g| Ok(g.branch_tip("topic"))).await.unwrap(), None);
    }

    #[tokio::test]
    async fn large_files_of_every_commit() {
        let (core, _dir, work, ada, repo) = with_branches(&[]).await;
        let bob = core.register("bob", "bob@example.com", "password1").await.unwrap();
        let fork = core.fork_repo(&repo, &bob, "engine").await.unwrap();
        let [first, second, unused] = ["a", "b", "c"].map(|c| c.repeat(64));
        for oid in [&first, &second, &unused] {
            std::fs::create_dir_all(core.lfs_path(oid).parent().unwrap()).unwrap();
            std::fs::write(core.lfs_path(oid), "large").unwrap();
            core.lfs_link(fork.id, oid, 5).await.unwrap();
        }
        let pointer = |oid: &str| format!("version https://git-lfs.github.com/spec/v1\noid sha256:{oid}\nsize 5\n");
        work.branch("big", "main");
        work.commit("a", pointer(&first));
        work.commit("a", pointer(&second));
        work.push(&core, &fork, "big");
        let issue = core.create_pull(&repo, &bob, "Big", "", "main", &fork, "big", false).await.unwrap();
        let readable = async || {
            let mut found = Vec::new();
            for oid in [&first, &second, &unused] {
                found.push(core.lfs_object(repo.id, oid).await.unwrap().is_some());
            }
            found
        };
        // If it can't be merged, it can't read them either. Not even while
        // that's found out: whoever pushes them just then has to send them.
        work.git(&["checkout", "-q", "main"]);
        work.commit("a", "another");
        work.push(&core, &repo, "main");
        let never_readable = async {
            loop {
                assert_eq!(readable().await, [false, false, false]);
            }
        };
        let e = tokio::select! {
            merged = core.merge_pull(&repo, &issue, &ada, MergeStyle::Merge, false, None) => merged.unwrap_err(),
            () = never_readable => unreachable!(),
        };
        assert!(matches!(e, Error::Conflict(_)), "{e:?}");
        assert_eq!(readable().await, [false, false, false]);
        // The older version can be checked out from the history, so it's
        // needed as well. If somebody else pushes to the branch at the last
        // moment, they may have been told that it has them already.
        work.git(&["checkout", "-q", "big"]);
        work.git(&["merge", "-q", "-s", "ours", "main"]);
        work.push(&core, &fork, "big");
        core.pull_tips(&issue, &core.pull(issue.id).await.unwrap().unwrap()).await.unwrap();
        let commits = || {
            let list = ["cat-file", "--batch-all-objects", "--batch-check=%(objecttype)"];
            let out = std::process::Command::new("git").arg("--git-dir").arg(core.repo_path(&repo)).args(list).output().unwrap();
            String::from_utf8(out.stdout).unwrap().lines().filter(|kind| *kind == "commit").count()
        };
        let before = commits();
        let nothing_is_written = core.write_tx().await.unwrap();
        let merging = {
            let (core, repo, issue, ada) = (core.clone(), repo.clone(), issue.clone(), ada.clone());
            tokio::spawn(async move { core.merge_pull(&repo, &issue, &ada, MergeStyle::Merge, false, None).await })
        };
        while commits() == before {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
        work.git(&["checkout", "-q", "main"]);
        let faster = work.commit("b", "faster");
        work.push(&core, &repo, "main");
        drop(nothing_is_written);
        let e = merging.await.unwrap().unwrap_err();
        assert!(matches!(&e, Error::Conflict(m) if m.starts_with("Somebody pushed to main")), "{e:?}");
        assert_eq!(core.git(repo.id, |g| Ok(g.branch_tip("main"))).await.unwrap(), Some(faster));
        assert_eq!(readable().await, [true, true, false]);
        core.merge_pull(&repo, &issue, &ada, MergeStyle::Merge, false, None).await.unwrap();
        assert_eq!(readable().await, [true, true, false]);
    }

    #[tokio::test]
    async fn merged_already() {
        let (core, _dir, work, ada, repo) = with_branches(&["feature"]).await;
        let issue = core.create_pull(&repo, &ada, "Feature", "", "main", &repo, "feature", false).await.unwrap();
        // As if keel was stopped after merging it, before it was recorded.
        work.git(&["checkout", "-q", "main"]);
        work.git(&["merge", "-q", "--no-ff", "feature"]);
        work.push(&core, &repo, "main");
        let main = Some(work.tip());
        let tip = core.merge_pull(&repo, &issue, &ada, MergeStyle::Merge, false, None).await.unwrap();
        assert_eq!(Some(tip), main);
        assert_eq!(core.git(repo.id, |g| Ok(g.branch_tip("main"))).await.unwrap(), main, "not once more");
        assert_eq!(core.issue(repo.id, 1).await.unwrap().unwrap().state, "merged");
        assert_eq!(core.pull(issue.id).await.unwrap().unwrap().merged_by.as_deref(), Some("ada"));
    }

    async fn state(core: &Core, repo: &Repo, number: i64) -> (String, PullRequest) {
        let issue = core.issue(repo.id, number).await.unwrap().unwrap();
        (issue.state, core.pull(issue.id).await.unwrap().unwrap())
    }

    /// Somebody looks which pull requests were merged while others merge:
    /// they're merged by whoever did it, and nothing that follows is lost.
    #[tokio::test(flavor = "multi_thread")]
    async fn merging_while_others_push() {
        let names: Vec<String> = (1..=12).map(|n| format!("b{n}")).collect();
        let (core, _dir, _work, ada, repo) = with_branches(&names.iter().map(String::as_str).collect::<Vec<_>>()).await;
        let bob = core.register("bob", "bob@example.com", "password1").await.unwrap();
        core.set_collaborator(&repo, "bob", Access::Write).await.unwrap();
        let mut issues = Vec::new();
        for name in &names {
            issues.push(core.create_pull(&repo, &ada, name, "", "main", &repo, name, false).await.unwrap());
        }
        let looking = {
            let (core, id) = (core.clone(), repo.id);
            tokio::spawn(async move {
                loop {
                    core.sync_pulls(id, None).await.unwrap();
                }
            })
        };
        // Both at the same time, and each their own.
        let merge = async |user: &User, which: usize| {
            for issue in issues.iter().skip(which).step_by(2) {
                core.merge_pull(&repo, issue, user, MergeStyle::Merge, true, None).await.unwrap();
            }
        };
        tokio::join!(merge(&ada, 0), merge(&bob, 1));
        looking.abort();
        for number in 1..=12 {
            let (state, pull) = state(&core, &repo, number).await;
            let by = if number % 2 == 1 { "ada" } else { "bob" };
            assert_eq!((state.as_str(), pull.merged_by.as_deref()), ("merged", Some(by)), "#{number}");
            assert!(pull.merge_commit.is_some(), "#{number}");
        }
        let branches = core.git(repo.id, move |g| Ok(names.iter().filter(|name| g.branch_tip(name).is_some()).count())).await;
        assert_eq!(branches.unwrap(), 0, "they are deleted");
    }

    /// The same at the worst moment: merged in git, but not written down.
    #[tokio::test]
    async fn found_while_merging() {
        let (core, _dir, work, ada, repo) = with_branches(&["feature"]).await;
        let bob = core.register("bob", "bob@example.com", "password1").await.unwrap();
        let issue = core.create_pull(&repo, &ada, "Feature", "", "main", &repo, "feature", false).await.unwrap();
        let sync = core.pull_sync.of(repo.id);
        let turn = sync.merging.lock().await;
        let head = work.tip();
        work.git(&["checkout", "-q", "main"]);
        let start = work.tip();
        work.git(&["merge", "-q", "--no-ff", "feature"]);
        work.push(&core, &repo, "main");
        let pass = {
            let (core, id, by) = (core.clone(), repo.id, bob.id);
            tokio::spawn(async move { core.sync_pulls(id, Some(by)).await })
        };
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(!pass.is_finished());
        core.mark_merged(&issue, Some(ada.id), &[start], head, Some(work.tip())).await.unwrap();
        drop(turn);
        pass.await.unwrap().unwrap();
        let (state, pull) = state(&core, &repo, 1).await;
        assert_eq!((state.as_str(), pull.merged_by.as_deref()), ("merged", Some("ada")));
        assert_eq!(pull.merge_commit, Some(work.tip().to_string()));
        let kinds: Vec<_> = core.comments(issue.id).await.unwrap().into_iter().map(|c| c.kind).collect();
        assert_eq!(kinds, ["merged"]);
    }

    /// Somebody pushes to it while it's merged: that comes too late.
    #[tokio::test]
    async fn pushed_to_while_merging() {
        let (core, _dir, work, ada, repo) = with_branches(&["merged", "closed"]).await;
        for (number, name) in [(1, "merged"), (2, "closed")] {
            let issue = core.create_pull(&repo, &ada, name, "", "main", &repo, name, false).await.unwrap();
            work.git(&["checkout", "-q", name]);
            let head = work.tip();
            let sync = core.pull_sync.of(repo.id);
            let turn = sync.merging.lock().await;
            let newer = work.commit(name, "2");
            work.push(&core, &repo, name);
            let pass = {
                let (core, id) = (core.clone(), repo.id);
                tokio::spawn(async move { core.sync_pulls(id, None).await })
            };
            tokio::time::sleep(Duration::from_millis(300)).await;
            assert!(!pass.is_finished());
            if name == "merged" {
                core.mark_merged(&issue, Some(ada.id), &[], head, Some(head)).await.unwrap();
            } else {
                core.set_issue_open(&issue, &ada, false).await.unwrap();
            }
            drop(turn);
            pass.await.unwrap().unwrap();
            assert_eq!(state(&core, &repo, number).await.0, name);
            assert_eq!(pull_head(&core, &repo, number).await, Some(head), "{name}");
            // Before 0.28, it could be moved.
            core.git(repo.id, move |g| g.update_ref(&pull_ref(number), Some(newer), None)).await.unwrap();
            let issue = core.issue(repo.id, number).await.unwrap().unwrap();
            assert_eq!(core.pull_json(&repo, &issue, None).await.unwrap()["head"]["sha"], head.to_string(), "{name}");
        }
        // Open again, it has what was pushed.
        let issue = core.issue(repo.id, 2).await.unwrap().unwrap();
        core.set_issue_open(&issue, &ada, true).await.unwrap();
        core.finish().await;
        assert_eq!(pull_head(&core, &repo, 2).await, Some(work.tip()));
        let issue = core.issue(repo.id, 2).await.unwrap().unwrap();
        assert_eq!(core.pull_json(&repo, &issue, None).await.unwrap()["head"]["sha"], work.tip().to_string());
    }

    #[tokio::test]
    async fn resetting_a_branch_merges_nothing() {
        let (core, _dir, work, ada, repo) = with_branches(&["feature"]).await;
        let eve = core.register("eve", "eve@example.com", "password1").await.unwrap();
        let fork = core.fork_repo(&repo, &eve, "engine").await.unwrap();
        let feature = work.tip();
        work.push(&core, &fork, "feature");
        let own = core.create_pull(&repo, &ada, "Mine", "", "main", &repo, "feature", false).await.unwrap();
        core.create_pull(&repo, &eve, "Bounty", "", "main", &fork, "feature", false).await.unwrap();
        // Both start over from what the project has.
        let main = Oid::from_str(&work.git(&["rev-parse", "main"])).unwrap();
        let reset = RefChange::branch("feature", Some(feature), Some(main));
        for (repo, by) in [(&repo, &ada), (&fork, &eve)] {
            work.push(&core, repo, "main:feature");
            core.sync_branches(repo.id, Some(by.id), std::slice::from_ref(&reset)).await.unwrap();
        }
        let both_open = async |when: &str| {
            for number in [1, 2] {
                let (state, pull) = state(&core, &repo, number).await;
                assert_eq!((state.as_str(), pull.merged_by), ("open", None), "#{number} {when}");
                assert_eq!((pull.head_commit, pull.base_commit), (Some(main.to_string()), Some(main.to_string())), "#{number} {when}");
            }
        };
        both_open("after the reset").await;
        let err = core.merge_pull(&repo, &own, &ada, MergeStyle::Merge, false, None).await.unwrap_err();
        assert_eq!(err.to_string(), "main already contains all commits of feature, so there’s nothing to merge.");
        // Neither when the next one pushes something else, nor when keel
        // looks at all of them.
        work.git(&["checkout", "-q", "main"]);
        let next = work.commit("c", "1");
        work.push(&core, &repo, "main");
        core.sync_branches(repo.id, Some(ada.id), &[RefChange::branch("main", Some(main), Some(next))]).await.unwrap();
        both_open("after a push").await;
        core.sync_pulls(repo.id, Some(ada.id)).await.unwrap();
        core.sync_pulls(fork.id, Some(eve.id)).await.unwrap();
        both_open("after more").await;
        // With new commits it can be merged.
        work.branch("feature", "main");
        let again = work.commit("feature", "2");
        work.push(&core, &repo, "feature");
        core.sync_branches(repo.id, Some(ada.id), &[RefChange::branch("feature", Some(main), Some(again))]).await.unwrap();
        core.merge_pull(&repo, &own, &ada, MergeStyle::Merge, false, None).await.unwrap();
        assert_eq!(state(&core, &repo, 1).await.0, "merged");
    }

    #[tokio::test]
    async fn merged_with_git() {
        let (core, _dir, work, ada, repo) = with_branches(&["one", "two", "three"]).await;
        let bob = core.register("bob", "bob@example.com", "password1").await.unwrap();
        for name in ["one", "two"] {
            core.create_pull(&repo, &ada, name, "", "main", &repo, name, false).await.unwrap();
        }
        let start = Oid::from_str(&work.git(&["rev-parse", "main"])).unwrap();
        // Bob merges the first, with one more commit that comes along; then
        // Ada pushes something else. Both are looked at together.
        work.git(&["checkout", "-q", "one"]);
        let old = work.tip();
        let one = work.commit("one", "2");
        work.git(&["checkout", "-q", "main"]);
        work.git(&["merge", "-q", "--no-ff", "one"]);
        let merged = work.tip();
        work.push(&core, &repo, "main");
        work.push(&core, &repo, "one");
        let bobs = [RefChange::branch("main", Some(start), Some(merged)), RefChange::branch("one", Some(old), Some(one))];
        let next = work.commit("c", "1");
        work.push(&core, &repo, "main");
        let adas = [RefChange::branch("main", Some(merged), Some(next))];
        let sync = core.pull_sync.of(repo.id);
        let pass = sync.pass.lock().await;
        let (a, b, ()) = tokio::join!(
            core.sync_branches(repo.id, Some(bob.id), &bobs),
            core.sync_branches(repo.id, Some(ada.id), &adas),
            async { drop(pass) }
        );
        a.and(b).unwrap();
        let (now, pull) = state(&core, &repo, 1).await;
        assert_eq!((now.as_str(), pull.merged_by.as_deref()), ("merged", Some("bob")));
        assert_eq!((pull.merge_bases(), pull.head_commit), (vec![start], Some(one.to_string())), "all of it shows");
        assert_eq!(state(&core, &repo, 2).await.0, "open");

        // One that nobody noticed: whoever comes next didn't do it.
        work.git(&["merge", "-q", "--no-ff", "two"]);
        let merged = work.tip();
        let last = work.commit("c", "2");
        work.push(&core, &repo, "main");
        core.sync_branches(repo.id, Some(ada.id), &[RefChange::branch("main", Some(merged), Some(last))]).await.unwrap();
        let (now, pull) = state(&core, &repo, 2).await;
        assert_eq!((now.as_str(), &pull.merged_by), ("merged", &None));
        assert_eq!(pull.merge_bases(), [start], "as it was before");

        // Into a branch that was deleted and is there again.
        work.push(&core, &repo, "main:release");
        core.create_pull(&repo, &ada, "Three", "", "release", &repo, "three", false).await.unwrap();
        work.git(&["merge", "-q", "--no-ff", "three"]);
        let tip = work.tip();
        work.push(&core, &repo, "main:release");
        core.sync_branches(repo.id, Some(bob.id), &[RefChange::branch("release", None, Some(tip))]).await.unwrap();
        let (now, pull) = state(&core, &repo, 3).await;
        assert_eq!((now.as_str(), pull.merged_by.as_deref()), ("merged", Some("bob")));
    }

    /// Twelve pull requests from branches `b1` to `b12` into `main`, which is
    /// checked out.
    async fn twelve() -> (Core, tempfile::TempDir, Work, User, Repo) {
        let names: Vec<String> = (1..=12).map(|n| format!("b{n}")).collect();
        let names: Vec<&str> = names.iter().map(String::as_str).collect();
        let (core, dir, work, ada, repo) = with_branches(&names).await;
        for name in names {
            core.create_pull(&repo, &ada, name, "", "main", &repo, name, false).await.unwrap();
        }
        looked_at(&core).await;
        work.git(&["checkout", "-q", "main"]);
        (core, dir, work, ada, repo)
    }

    /// The numbers of the pull requests whose base was looked at since this
    /// was asked last.
    async fn looked_at(core: &Core) -> Vec<i64> {
        let numbers: Vec<(i64,)> = sqlx::query_as(
            "SELECT i.number FROM issues i JOIN pull_requests p ON p.issue_id = i.id
             WHERE p.base_commit IS NOT 'nobody' ORDER BY i.number",
        )
        .fetch_all(&core.db)
        .await
        .unwrap();
        sqlx::query("UPDATE pull_requests SET base_commit = 'nobody'").execute(&core.db).await.unwrap();
        numbers.into_iter().map(|(number,)| number).collect()
    }

    /// Those that were after `main` made these `moves`, by `by`.
    async fn after_moves(core: &Core, repo: &Repo, by: &User, moves: &[(Option<Oid>, Option<Oid>)]) -> Vec<i64> {
        let moves: Vec<_> = moves.iter().map(|(from, to)| RefChange::branch("main", *from, *to)).collect();
        core.sync_branches(repo.id, Some(by.id), &moves).await.unwrap();
        looked_at(core).await
    }

    #[tokio::test]
    async fn only_what_a_push_changes() {
        let (core, _dir, work, ada, repo) = twelve().await;
        let bob = core.register("bob", "bob@example.com", "password1").await.unwrap();
        // Bob pushes `main`, which was at `from`.
        let push = async |from: Oid| {
            work.push(&core, &repo, "main");
            after_moves(&core, &repo, &bob, &[(Some(from), Some(work.tip()))]).await
        };
        let start = work.tip();
        let one = work.commit("c", "1");
        assert_eq!(push(start).await.len(), 12, "nobody knows how it was before");
        let two = work.commit("c", "2");
        assert!(push(one).await.is_empty());

        // With those it's asked about together.
        work.git(&["merge", "-q", "--no-ff", "b3"]);
        let three = work.tip();
        assert_eq!(push(two).await, [1, 2, 3, 4, 5, 6]);
        let (now, pull) = state(&core, &repo, 3).await;
        assert_eq!((now.as_str(), pull.merged_by.as_deref()), ("merged", Some("bob")));
        // Nobody noticed the push before this one: then its base stays what
        // was written down.
        work.git(&["merge", "-q", "--no-ff", "b2"]);
        let unnoticed = work.tip();
        let four = work.commit("c", "4");
        assert_eq!(push(unnoticed).await, [1, 4, 5, 6]);
        let (now, pull) = state(&core, &repo, 2).await;
        assert_eq!((now.as_str(), pull.merged_by), ("merged", None));
        // What's taken out again changes it as well.
        work.git(&["merge", "-q", "--no-ff", "b8"]);
        let merged = work.tip();
        work.push(&core, &repo, "main");
        work.git(&["reset", "-q", "--hard", "HEAD^"]);
        work.push(&core, &repo, "main");
        let moves = [(Some(four), Some(merged)), (Some(merged), Some(four))];
        assert_eq!(after_moves(&core, &repo, &bob, &moves).await, [8, 9, 10, 11, 12]);
        // With very many it isn't asked.
        let all = [1, 4, 5, 6, 7, 8, 9, 10, 11, 12];
        assert_eq!(after_moves(&core, &repo, &bob, &[(Some(three), Some(four)); 11]).await, all);
        // It may have moved, nobody knows how.
        let unnoticed = async || {
            let some = |pushed: &mut Pushed| {
                pushed.branches.entry("main".to_owned()).or_default();
            };
            core.sync_pushed(repo.id, some).await.unwrap();
            looked_at(&core).await
        };
        assert!(unnoticed().await.is_empty());
        work.git(&["merge", "-q", "--no-ff", "b11"]);
        work.push(&core, &repo, "main");
        assert_eq!(unnoticed().await, [8, 9, 10, 12]);
        assert_eq!(state(&core, &repo, 11).await.0, "merged");

        // Its own branch, and auto-merge that was turned on before that.
        let main = Some(work.tip());
        work.git(&["checkout", "-q", "b7"]);
        let old = work.tip();
        let new = work.commit("b7", "2");
        work.push(&core, &repo, "b7");
        core.sync_branches(repo.id, Some(ada.id), &[RefChange::branch("b7", Some(old), Some(new))]).await.unwrap();
        assert_eq!(looked_at(&core).await, [7]);
        assert_eq!(state(&core, &repo, 7).await.1.head_commit, Some(new.to_string()));
        sqlx::query("UPDATE pull_requests SET auto_merge_by = ?1, auto_merge_head = ?2 WHERE head_ref = 'b7'")
            .bind(ada.id)
            .bind(old.to_string())
            .execute(&core.db)
            .await
            .unwrap();
        assert_eq!(after_moves(&core, &repo, &bob, &[(main, main)]).await, [7]);
        assert_eq!(state(&core, &repo, 7).await.1.auto_merge_by, None);

        // One that's opened again was passed by while it was closed.
        for open in [false, true] {
            let issue = core.issue(repo.id, 4).await.unwrap().unwrap();
            core.set_issue_open(&issue, &ada, open).await.unwrap();
        }
        core.finish().await;
        assert_eq!(looked_at(&core).await, [4]);
    }

    #[tokio::test]
    async fn looking_at_all_makes_up_for_it() {
        let (core, _dir, work, ada, repo) = twelve().await;
        let all: Vec<i64> = (1..=12).collect();
        let tip = Some(work.tip());
        let moved = async |moves: &[(Option<Oid>, Option<Oid>)]| after_moves(&core, &repo, &ada, moves).await;
        assert_eq!(moved(&[(tip, tip)]).await, all);
        assert!(moved(&[(tip, tip)]).await.is_empty());

        // While a branch is gone, nothing is written down about it, and what
        // happens then goes unnoticed.
        core.git(repo.id, |g| g.update_ref("refs/heads/main", None, None)).await.unwrap();
        assert!(moved(&[(tip, None)]).await.is_empty());
        core.git(repo.id, move |g| g.update_ref("refs/heads/main", tip, None)).await.unwrap();
        assert_eq!(moved(&[(None, tip)]).await, all);
        assert!(moved(&[(tip, tip)]).await.is_empty());
        assert_eq!(moved(&[(tip, None), (None, tip)]).await, all);
        assert!(moved(&[(tip, tip)]).await.is_empty());
        core.sync_pulls(repo.id, None).await.unwrap();
        assert_eq!(looked_at(&core).await, all);
        assert!(moved(&[(tip, tip)]).await.is_empty());

        // If one couldn't be brought up to date, whatever was looked at.
        let but_five: Vec<i64> = all.iter().copied().filter(|n| *n != 5).collect();
        for alone in [false, true] {
            sqlx::raw_sql(
                "CREATE TRIGGER broken BEFORE UPDATE OF base_commit ON pull_requests
                 WHEN OLD.head_ref = 'b5' BEGIN SELECT RAISE(ABORT, 'broken'); END",
            )
            .execute(&core.db)
            .await
            .unwrap();
            if alone {
                core.sync_pull_soon(&core.issue(repo.id, 5).await.unwrap().unwrap(), "main", repo.id);
                core.finish().await;
            } else {
                core.sync_pulls(repo.id, None).await.unwrap();
            }
            sqlx::raw_sql("DROP TRIGGER broken").execute(&core.db).await.unwrap();
            assert_eq!(looked_at(&core).await, if alone { Vec::new() } else { but_five.clone() });
            assert_eq!(moved(&[(tip, tip)]).await, all);
            assert!(moved(&[(tip, tip)]).await.is_empty());
        }
        // Also one that others looked at while this was going on.
        let sync = core.pull_sync.of(repo.id);
        let turn = sync.merging.lock().await;
        work.git(&["merge", "-q", "--no-ff", "b9"]);
        work.push(&core, &repo, "main");
        let merged = Some(work.tip());
        let moves = [(tip, merged)];
        let (looked, ()) = tokio::join!(moved(&moves), async {
            while core.pull_bases.contains_key(&(repo.id, "main".to_owned())) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            sync.pushed.lock().unwrap().failed.insert("main".to_owned());
            drop(turn);
        });
        assert_eq!(looked, [7, 8, 9, 10, 11, 12]);
        assert_eq!(moved(&[(merged, merged)]).await.len(), 11);
        assert!(moved(&[(merged, merged)]).await.is_empty());
    }

    /// Going through many keeps those of the same account waiting that have
    /// many as well.
    #[tokio::test]
    async fn one_with_many_at_a_time() {
        let (core, _dir, _work, ada, repo) = with_branches(&["feature"]).await;
        core.create_pull(&repo, &ada, "Feature", "", "main", &repo, "feature", false).await.unwrap();
        let turns = core.many_pulls.of(ada.id);
        let turn = turns.lock().await;
        core.sync_pulls(repo.id, None).await.unwrap();
        assert_eq!(looked_at(&core).await, [1]);
        // As if they were imported, without their commits.
        sqlx::raw_sql(
            "WITH RECURSIVE n (i) AS (SELECT 2 UNION ALL SELECT i + 1 FROM n WHERE i < 60)
             INSERT INTO issues (repo_id, number, author_id, title, body, is_pull, created_at, updated_at)
             SELECT repo_id, i, author_id, title, body, is_pull, created_at, updated_at FROM issues, n;
             INSERT INTO pull_requests (issue_id, base_ref, head_ref) SELECT id, 'main', 'x' FROM issues WHERE number > 1",
        )
        .execute(&core.db)
        .await
        .unwrap();
        looked_at(&core).await;
        let pass = {
            let (core, id) = (core.clone(), repo.id);
            tokio::spawn(async move { core.sync_pulls(id, None).await })
        };
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(!pass.is_finished() && looked_at(&core).await.is_empty());
        drop(turn);
        pass.await.unwrap().unwrap();
        assert_eq!(looked_at(&core).await, [1], "there's nothing to look at with the others");
    }

    /// Numbers below what it's asked for, others for each `seed`.
    fn random(seed: u64) -> impl FnMut(usize) -> usize {
        let mut x = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
        move |n| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            (x >> 32) as usize % n
        }
    }

    /// `n` commits on some lines of history, in all `repos`. Half of them are
    /// on the first two, which mostly merge others; those do so now and then.
    fn tangled(core: &Core, repos: &[&Repo], lines: usize, n: usize, below: &mut impl FnMut(usize) -> usize) -> Vec<Vec<Oid>> {
        let work = Work::new();
        let tree = work.git(&["rev-parse", "HEAD^{tree}"]);
        let mut all = vec![vec![work.tip()]; lines];
        for n in 0..n {
            let line = match below(2) {
                _ if n < lines => n,
                0 => below(2),
                _ => below(lines),
            };
            let other = below(if line < 2 { lines } else { lines * 4 });
            let (n, last) = (n.to_string(), all[line].last().unwrap().to_string());
            let mut args = vec!["commit-tree", &tree, "-m", &n, "-p", &last];
            let merged = all.get(other).filter(|_| other != line).map(|line| line.last().unwrap().to_string());
            if let Some(merged) = &merged {
                args.extend(["-p", merged]);
            }
            let id = Oid::from_str(&work.git(&args)).unwrap();
            all[line].push(id);
        }
        // One ref for all of them: with many, git packs them now and then,
        // which can take a branch away that's deleted and made again just
        // then.
        let last: Vec<String> = all.iter().flat_map(|line| ["-p".to_owned(), line.last().unwrap().to_string()]).collect();
        let args = ["commit-tree", &tree, "-m", "all"].into_iter().chain(last.iter().map(String::as_str));
        let keep = work.git(&args.collect::<Vec<_>>());
        for repo in repos {
            work.push(core, repo, &format!("{keep}:refs/keep/all"));
        }
        all
    }

    /// Where a branch goes from `at`, mostly on along its `line`.
    fn next(lines: &[Vec<Oid>], line: usize, at: Option<Oid>, below: &mut impl FnMut(usize) -> usize) -> Option<Oid> {
        let own = &lines[line];
        let index = at.and_then(|at| own.iter().position(|id| *id == at)).unwrap_or(own.len() / 3);
        match below(10) {
            _ if at.is_none() => Some(own[index]),
            0 => None,
            1 => Some(own[index.saturating_sub(1 + below(3))]),
            2 => {
                let line = &lines[below(lines.len())];
                Some(line[below(line.len())])
            }
            _ => Some(own[(index + 1 + below(3)).min(own.len() - 1)]),
        }
    }

    /// Passing pull requests by makes no difference: with the same pushes,
    /// they're the same in a repository where each time all are looked at.
    #[tokio::test]
    async fn as_if_all_were_looked_at() {
        let rounds = 30;
        let (core, _dir, _work, ada, repo) = with_branches(&[]).await;
        let bob = core.register("bob", "bob@example.com", "password1").await.unwrap();
        let twin = core.create_repo(&ada, "twin", "", false).await.unwrap();
        for repo in [&repo, &twin] {
            core.set_collaborator(repo, "bob", Access::Write).await.unwrap();
        }
        let below = &mut random(110);
        let lines = tangled(&core, &[&repo, &twin], 14, 60 + rounds, below);
        // The first two are what the others are to be merged into.
        let names: Vec<String> = ["main".to_owned(), "release".to_owned()].into_iter().chain((2..14).map(|n| format!("b{n}"))).collect();
        let set = async |branch: usize, to: Option<Oid>| {
            for id in [repo.id, twin.id] {
                let name = format!("refs/heads/{}", names[branch]);
                core.git(id, move |g| g.update_ref(&name, to, None)).await.unwrap();
            }
        };
        let open = async |branch: usize, base: usize| {
            let mut opened = Vec::new();
            for repo in [&repo, &twin] {
                let pull = core.create_pull(repo, &ada, "x", "", &names[base], repo, &names[branch], false).await;
                opened.push(pull.map(|issue| issue.number).map_err(|e| e.to_string()));
            }
            assert_eq!(opened[0], opened[1]);
        };
        // Pushes that are looked at together, or all branches.
        let deliver = async |moves: &[RefChange], by: i64, all: bool| {
            let mut remembered = 0;
            for id in [repo.id, twin.id] {
                for base in &names[..2] {
                    let base = (id, base.clone());
                    remembered += usize::from(core.pull_bases.contains_key(&base));
                    if id == twin.id {
                        core.pull_bases.invalidate(&base);
                    }
                }
                match all {
                    true => core.sync_pulls(id, Some(by)).await.unwrap(),
                    false => core.sync_branches(id, Some(by), moves).await.unwrap(),
                }
            }
            remembered
        };
        let as_they_are = async |repo: &Repo| {
            let mut all = Vec::new();
            for number in 1.. {
                let Some(issue) = core.issue(repo.id, number).await.unwrap() else { break };
                let pull = core.pull(issue.id).await.unwrap().unwrap();
                let mut bases = pull.merge_bases();
                bases.sort();
                let entries = core.comments(issue.id).await.unwrap().into_iter().map(|c| (c.kind, c.author, c.commit_id));
                all.push((number, issue.state, bases, pull.head_commit, pull.merged_by, entries.collect::<Vec<_>>()));
            }
            all
        };
        let mut at: Vec<Option<Oid>> = lines.iter().map(|line| Some(line[line.len() / 3])).collect();
        for (branch, at) in at.iter().enumerate() {
            set(branch, *at).await;
        }
        for branch in 2..names.len() {
            open(branch, branch % 2).await;
        }
        let (mut merged, mut remembered, mut switched) = (0, 0, 0);
        for round in 0..rounds {
            let by = if round % 2 == 0 { ada.id } else { bob.id };
            let together = below(4) > 0;
            let mut moves = Vec::new();
            for _ in 0..1 + below(3) {
                // Half of the time one of the first two.
                let branch = if below(2) == 0 { below(2) } else { below(names.len()) };
                let mut to = next(&lines, branch, at[branch], below);
                // One that nobody notices before the next one.
                if below(8) == 0 && to.is_some() && at[branch].is_some() {
                    set(branch, to).await;
                    at[branch] = to;
                    to = next(&lines, branch, to, below);
                }
                set(branch, to).await;
                let push = RefChange::branch(&names[branch], at[branch], to);
                if !together {
                    remembered += deliver(std::slice::from_ref(&push), by, false).await;
                }
                moves.push(push);
                at[branch] = to;
            }
            // They can be written down in another order.
            if below(6) == 0 {
                moves.reverse();
            }
            if together {
                remembered += deliver(&moves, by, below(12) == 0).await;
            }
            // Some are closed, opened again, or new.
            if below(3) == 0 {
                let branch = 2 + below(names.len() - 2);
                open(branch, below(2)).await;
            }
            if below(3) == 0 {
                let number = 1 + below(names.len() - 2) as i64;
                for id in [repo.id, twin.id] {
                    if let Some(issue) = core.issue(id, number).await.unwrap() {
                        core.set_issue_open(&issue, &ada, !issue.is_open()).await.unwrap();
                    }
                }
                core.finish().await;
            }
            // Or are for the other branch from now on.
            if below(2) == 0 {
                let (number, base) = (1 + below(names.len() - 2) as i64, below(2));
                let mut said = Vec::new();
                for repo in [&repo, &twin] {
                    if let Some(issue) = core.issue(repo.id, number).await.unwrap() {
                        said.push(core.set_base(repo, &issue, &ada, &names[base]).await.map_err(|e| e.to_string()));
                    }
                }
                assert_eq!(said.first(), said.last());
                switched += usize::from(said.first().is_some_and(|said| said.is_ok()));
                core.finish().await;
            }
            let (all, expected) = (as_they_are(&repo).await, as_they_are(&twin).await);
            merged = all.iter().filter(|pull| pull.1 == "merged").count();
            assert_eq!(all, expected, "round {round} with {moves:?}");
        }
        assert!(merged > 3 && remembered > rounds && switched > 3, "{merged} {remembered} {switched}");
    }

    /// Of those who bring a pull request up to date at the same time, nobody
    /// undoes what another one knew already.
    #[tokio::test]
    async fn whoever_is_late_changes_nothing() {
        let (core, _dir, work, ada, repo) = with_branches(&["feature"]).await;
        let issue = core.create_pull(&repo, &ada, "Feature", "", "main", &repo, "feature", false).await.unwrap();
        let old = pull_head(&core, &repo, 1).await.unwrap();
        let before = state(&core, &repo, 1).await.1;
        work.git(&["checkout", "-q", "feature"]);
        let new = work.commit("feature", "2");
        work.push(&core, &repo, "feature");
        core.sync_branches(repo.id, None, &[RefChange::branch("feature", Some(old), Some(new))]).await.unwrap();
        let late = work.commit("feature", "3");
        work.push(&core, &repo, "feature");
        assert!(!core.keep_commits(repo.id, 1, Some(old), late).await);
        assert!(!core.record_head(&issue, &before, Some(old), late, Some(&[late]), None).await.unwrap());
        core.record_bases(&issue, &before, old, &[late]).await.unwrap();
        let now = state(&core, &repo, 1).await.1;
        assert_eq!((now.head_commit, now.base_commit), (Some(new.to_string()), before.base_commit));
        assert_eq!(pull_head(&core, &repo, 1).await, Some(new));
        assert_eq!(core.comments(issue.id).await.unwrap().len(), 1);

        // What's pushed while the last one writes something down.
        let writing = core.write_tx().await.unwrap();
        core.sync_pull_soon(&issue, "main", repo.id);
        tokio::time::sleep(Duration::from_millis(200)).await;
        let newest = work.commit("feature", "4");
        work.push(&core, &repo, "feature");
        drop(writing);
        core.finish().await;
        assert_eq!(state(&core, &repo, 1).await.1.head_commit, Some(newest.to_string()));
        assert_eq!(pull_head(&core, &repo, 1).await, Some(newest));
    }

    /// While both of its branches are pushed to, a pull request is closed and
    /// opened again, gets another base branch, or another one is opened: after
    /// that, it's up to date, and nobody hears of an older commit after a newer
    /// one.
    #[tokio::test(flavor = "multi_thread")]
    async fn everything_at_the_same_moment() {
        let (core, _dir, work, ada, repo) = with_branches(&[]).await;
        let bob = core.register("bob", "bob@example.com", "password1").await.unwrap();
        let fork = core.fork_repo(&repo, &bob, "engine").await.unwrap();
        // `main` always has some of what's on the other branch.
        let tree = work.git(&["rev-parse", "HEAD^{tree}"]);
        let commit = |parents: &[Oid]| {
            let parents: Vec<String> = parents.iter().flat_map(|id| ["-p".to_owned(), id.to_string()]).collect();
            let args = ["commit-tree", &tree, "-m", "x"].into_iter().chain(parents.iter().map(String::as_str));
            Oid::from_str(&work.git(&args.collect::<Vec<_>>())).unwrap()
        };
        let (mut topic, mut main) = (vec![work.tip()], vec![work.tip()]);
        for n in 0..24 {
            topic.push(commit(&[topic[n]]));
            main.push(commit(&[main[n], topic[n + 1]]));
        }
        let keep = commit(&[topic[24], main[24]]);
        for repo in [&repo, &fork] {
            work.push(&core, repo, &format!("{keep}:refs/keep/all"));
        }
        work.push(&core, &repo, &format!("{}:refs/heads/other", topic[2]));
        let below = Mutex::new(random(1));
        let below = |n: usize| below.lock().unwrap()(n);
        // Where they were. It has what `main` doesn't.
        let pushed = [Mutex::new(vec![5]), Mutex::new(vec![18])];
        let go = async |to_main: bool, from: &Repo| {
            let (name, id, commits, pushed, by) = match to_main {
                true => ("main", repo.id, &main, &pushed[0], ada.id),
                false => ("topic", from.id, &topic, &pushed[1], bob.id),
            };
            let new = if to_main { below(12) } else { 13 + below(12) };
            let old = {
                let mut pushed = pushed.lock().unwrap();
                pushed.push(new);
                pushed[pushed.len() - 2]
            };
            let change = RefChange::branch(name, Some(commits[old]), Some(commits[new]));
            let (branch, new) = (change.name.clone(), change.new);
            core.git(id, move |g| g.update_ref(&branch, new, None)).await.unwrap();
            let pass = core.clone();
            core.follow_up(async move { pass.sync_branches(id, Some(by), &[change]).await });
        };
        for from in [&repo, &fork] {
            go(true, from).await;
            go(false, from).await;
            let open = async || {
                let since = pushed[1].lock().unwrap().len() - 1;
                (core.create_pull(&repo, &ada, "x", "", "main", from, "topic", false).await.unwrap().number, since)
            };
            let (mut number, mut since) = open().await;
            for round in 0..18 {
                let pushes = async |to_main: bool| {
                    for _ in 0..2 {
                        tokio::time::sleep(Duration::from_millis(below(20) as u64)).await;
                        go(to_main, from).await;
                    }
                };
                let aim = async |number: i64, base: &str| {
                    // Once more if it changed at the same moment.
                    loop {
                        let issue = core.issue(repo.id, number).await.unwrap().unwrap();
                        match core.set_base(&repo, &issue, &ada, base).await {
                            Err(Error::Conflict(_)) => {}
                            done => break done.unwrap(),
                        }
                    }
                };
                let opening = async {
                    let issue = core.issue(repo.id, number).await.unwrap().unwrap();
                    core.set_issue_open(&issue, &ada, false).await.unwrap();
                    tokio::time::sleep(Duration::from_millis(below(20) as u64)).await;
                    if round % 2 == 0 {
                        let issue = core.issue(repo.id, number).await.unwrap().unwrap();
                        core.set_issue_open(&issue, &ada, true).await.unwrap();
                        return (number, since);
                    }
                    open().await
                };
                if round % 3 == 0 {
                    // To a branch that isn't pushed to, or back from there.
                    let (before, after) = if round % 2 == 0 { ("main", "other") } else { ("other", "main") };
                    aim(number, before).await;
                    let aiming = async {
                        tokio::time::sleep(Duration::from_millis(below(30) as u64)).await;
                        aim(number, after).await;
                    };
                    tokio::join!(pushes(true), pushes(false), aiming);
                } else {
                    (_, _, (number, since)) = tokio::join!(pushes(true), pushes(false), opening);
                }
                core.finish().await;
                let [main, head] = [0, 1].map(|which| *pushed[which].lock().unwrap().last().unwrap());
                let (now, pull) = state(&core, &repo, number).await;
                let base = if pull.base_ref == "other" { 2 } else { main };
                let kept = pull_head(&core, &repo, number).await;
                let when = format!("round {round} from {}", from.owner);
                assert_eq!((now.as_str(), kept, pull.head_commit), ("open", Some(topic[head]), Some(topic[head].to_string())), "{when}");
                assert_eq!(pull.base_commit, Some(topic[base].to_string()), "{when}");
                let pushed = pushed[1].lock().unwrap()[since..].to_vec();
                let mut pushed = pushed.into_iter().map(|n| Some(topic[n].to_string()));
                for entry in core.comments(pull.issue_id).await.unwrap().into_iter().filter(|c| c.kind.ends_with("pushed")) {
                    assert!(pushed.any(|commit| commit == entry.commit_id), "{when}: {} {:?}", entry.kind, entry.commit_id);
                }
            }
            let last = core.issue(repo.id, number).await.unwrap().unwrap();
            core.set_issue_open(&last, &ada, false).await.unwrap();
        }
    }

    #[tokio::test]
    async fn closed_while_merging() {
        let (core, _dir, work, ada, repo) = with_branches(&["feature"]).await;
        let issue = core.create_pull(&repo, &ada, "Feature", "", "main", &repo, "feature", false).await.unwrap();
        let head = work.tip();
        core.set_issue_open(&issue, &ada, false).await.unwrap();
        assert!(core.mark_merged(&issue, Some(ada.id), &[], head, None).await.is_err(), "nothing was merged");
        // git was faster than whoever closed it.
        core.mark_merged(&issue, Some(ada.id), &[], head, Some(head)).await.unwrap();
        assert_eq!(state(&core, &repo, 1).await.0, "merged");
        assert!(core.mark_merged(&issue, Some(ada.id), &[], head, Some(head)).await.is_err(), "not twice");
    }

    #[tokio::test]
    async fn squashing() {
        let (core, _dir, work, ada, repo) = with_branches(&["feature"]).await;
        let eve = core.register("eve", "eve@example.com", "password1").await.unwrap();
        core.set_collaborator(&repo, "eve", Access::Write).await.unwrap();
        let by = |name: &str, file: &str, message: &str| {
            std::fs::write(work.0.path().join(file), message).unwrap();
            work.git(&["add", "-A"]);
            let author = format!("{name} <{}@example.com>", name.to_lowercase());
            work.git(&["commit", "-q", "--author", &author, "-m", message]);
        };
        work.branch("feature", "main");
        by("Bob", "b", "Add b");
        by("Ada", "c", "Add c\n\nCo-authored-by: Carol <carol@example.com>");
        by("Bob", "b", "Fix b");
        work.push(&core, &repo, "feature");
        let issue = core.create_pull(&repo, &ada, "Add things", "", "main", &repo, "feature", false).await.unwrap();
        // Titles could have line breaks once.
        sqlx::query("UPDATE issues SET title = 'Add\n\nthings'").execute(&core.db).await.unwrap();
        let tip = core.merge_pull(&repo, &issue, &eve, MergeStyle::Squash, false, None).await.unwrap();
        let commit = core.git(repo.id, move |g| g.commit_detail(tip)).await.unwrap();
        assert_eq!(commit.commit.summary, "Add  things (#1)");
        assert_eq!(
            commit.body().trim(),
            "* Add b\n* Add c\n* Fix b\n\nCo-authored-by: Ada <ada@example.com>\nCo-authored-by: Carol <carol@example.com>"
        );
        assert_eq!((commit.commit.author.name.as_str(), commit.parents.len()), ("Bob", 1));
        assert_eq!(core.verify_commits(repo.id, vec![tip]).await.unwrap()[&tip].by.as_ref().unwrap().name, "eve");
        assert_eq!(state(&core, &repo, 1).await.1.merged_by.as_deref(), Some("eve"));

        // Many commits are counted.
        let many = Squashed { summaries: vec!["Last".into()], earlier: 1200, authors: vec!["Bob <bob@example.com>".into()] };
        assert_eq!(squash_message("All", 7, &many), "All (#7)\n\n* 1200 earlier commits\n* Last");

        // One whose changes are there already makes no commit, and tells
        // nobody about a push.
        work.git(&["fetch", "-q", core.repo_path(&repo).to_str().unwrap(), "main"]);
        work.branch("again", "main");
        work.git(&["checkout", "-q", "FETCH_HEAD", "--", "b"]);
        work.commit("other", "1");
        work.git(&["rm", "-q", "other"]);
        work.git(&["commit", "-q", "-m", "Remove other"]);
        work.push(&core, &repo, "again");
        core.finish().await;
        let hook = crate::HookOwner::Repo(repo.id);
        let hook = core.create_webhook(hook, "https://ci.example.com/x", "", &["push".to_owned()], true).await.unwrap();
        let issue = core.create_pull(&repo, &ada, "Again", "", "main", &repo, "again", false).await.unwrap();
        assert_eq!(core.merge_pull(&repo, &issue, &eve, MergeStyle::Squash, false, None).await.unwrap(), tip);
        assert_eq!(core.git(repo.id, |g| Ok(g.branch_tip("main"))).await.unwrap(), Some(tip));
        let (now, pull) = state(&core, &repo, 2).await;
        assert_eq!((now.as_str(), pull.merge_commit, pull.merged_by.as_deref()), ("merged", None, Some("eve")));
        core.finish().await;
        let sent = core.deliveries(hook.id, 10).await.unwrap();
        assert!(sent.iter().all(|d| d.event != "push"), "{sent:?}");
    }

    #[tokio::test]
    async fn why_it_cant_be_merged() {
        let (core, _dir, work, ada, repo) = with_branches(&["feature"]).await;
        let issue = core.create_pull(&repo, &ada, "Feature", "", "main", &repo, "feature", false).await.unwrap();
        work.git(&["checkout", "-q", "main"]);
        work.commit("feature", "another");
        work.push(&core, &repo, "main");
        for style in [MergeStyle::Merge, MergeStyle::Squash] {
            let err = core.merge_pull(&repo, &issue, &ada, style, false, None).await.unwrap_err();
            let why = "There are conflicts with main, which have to be resolved first.";
            assert!(matches!(&err, Error::Conflict(m) if m == why), "{style:?}: {err:?}");
        }
        let err = core.merge_pull(&repo, &issue, &ada, MergeStyle::Rebase, false, None).await.unwrap_err();
        assert!(matches!(&err, Error::Invalid(m) if m.starts_with("Couldn’t rebase: ")), "{err:?}");
        let stale = "0".repeat(40);
        let err = core.merge_pull(&repo, &issue, &ada, MergeStyle::Merge, false, Some(stale.as_str())).await.unwrap_err();
        assert!(matches!(&err, Error::Conflict(m) if m == NEW_COMMITS), "{err:?}");
        // What isn't about the branches is no conflict: a file is in the
        // way of git's lock, say.
        work.git(&["reset", "-q", "--hard", "HEAD~1"]);
        work.push(&core, &repo, "main");
        let lock = core.repo_path(&repo).join("refs/heads/main.lock");
        std::fs::write(&lock, "").unwrap();
        let err = core.merge_pull(&repo, &issue, &ada, MergeStyle::Merge, false, None).await.unwrap_err();
        assert!(matches!(&err, Error::Internal(_)), "{err:?}");
        assert_eq!(state(&core, &repo, 1).await.0, "open");
        std::fs::remove_file(&lock).unwrap();
        core.merge_pull(&repo, &issue, &ada, MergeStyle::Merge, false, None).await.unwrap();
        let err = core.merge_pull(&repo, &issue, &ada, MergeStyle::Merge, false, None).await.unwrap_err();
        assert_eq!(err.to_string(), "This pull request is merged already.");
    }

    /// Pushes branches `main` and `feature` (one extra commit) to `repo`.
    fn push_branches(core: &Core, repo: &Repo) -> tempfile::TempDir {
        let work = tempfile::tempdir().unwrap();
        let git = |args: &[&str]| {
            let out = Command::new("git")
                .args(args)
                .current_dir(work.path())
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_AUTHOR_NAME", "Ada")
                .env("GIT_AUTHOR_EMAIL", "ada@example.com")
                .env("GIT_COMMITTER_NAME", "Ada")
                .env("GIT_COMMITTER_EMAIL", "ada@example.com")
                .output()
                .unwrap();
            assert!(out.status.success(), "{args:?}: {}", String::from_utf8_lossy(&out.stderr));
        };
        let remote = core.repo_path(repo);
        git(&["init", "-q", "-b", "main"]);
        std::fs::write(work.path().join("a"), "1").unwrap();
        git(&["add", "-A"]);
        git(&["commit", "-qm", "base"]);
        git(&["checkout", "-qb", "feature"]);
        std::fs::write(work.path().join("b"), "1").unwrap();
        git(&["add", "-A"]);
        git(&["commit", "-qm", "feature"]);
        git(&["push", "-q", remote.to_str().unwrap(), "main", "feature"]);
        work
    }

    #[tokio::test]
    async fn pull_lifecycle() {
        let (core, _dir) = Core::for_tests().await;
        let ada = core.register("ada", "ada@example.com", "password1").await.unwrap();
        let repo = core.create_repo(&ada, "engine", "", false).await.unwrap();
        let _work = push_branches(&core, &repo);

        assert!(core.create_pull(&repo, &ada, "Same", "", "main", &repo, "main", false).await.is_err());
        for (base, head) in [("main", "nope"), ("main", "/feature"), ("/main", "feature")] {
            let e = core.create_pull(&repo, &ada, "Nope", "", base, &repo, head, false).await.unwrap_err();
            assert_eq!(e.to_string(), "Both branches must exist.");
        }
        assert!(core.create_pull(&repo, &ada, "Behind", "", "feature", &repo, "main", false).await.is_err(), "nothing to merge");
        let issue = core.create_pull(&repo, &ada, "Add b", "", "main", &repo, "feature", false).await.unwrap();
        assert!(issue.is_pull);
        assert!(core.create_pull(&repo, &ada, "Again", "", "main", &repo, "feature", false).await.is_err(), "duplicate");
        let pull = core.pull(issue.id).await.unwrap().unwrap();
        assert_eq!((pull.base_ref.as_str(), pull.head_ref.as_str()), ("main", "feature"));
        assert_eq!(pull.head_label(&issue), "feature");
        let head = core.git(repo.id, |g| Ok(g.ref_tip("refs/pull/1/head"))).await.unwrap();
        assert!(head.is_some());

        // Merging outside keel (fast-forward main to feature) is detected.
        core.git(repo.id, move |g| g.update_ref("refs/heads/main", head, None)).await.unwrap();
        core.sync_pulls(repo.id, Some(ada.id)).await.unwrap();
        let issue = core.issue(repo.id, 1).await.unwrap().unwrap();
        assert_eq!(issue.state, "merged");
        let pull = core.pull(issue.id).await.unwrap().unwrap();
        assert_eq!(pull.merged_by.as_deref(), Some("ada"));
        assert_eq!(pull.head_commit, head.map(|h| h.to_string()));
        assert_ne!(pull.base_commit, pull.head_commit, "merge base from before the merge");
        assert!(core.set_issue_open(&issue, &ada, true).await.is_ok());
        assert_eq!(core.issue(repo.id, 1).await.unwrap().unwrap().state, "merged", "can't reopen");
    }

    #[tokio::test]
    async fn rebase_merge() {
        let (core, _dir) = Core::for_tests().await;
        let ada = core.register("ada", "ada@example.com", "password1").await.unwrap();
        let bob = core.register("bob", "bob@example.com", "password1").await.unwrap();
        let repo = core.create_repo(&ada, "engine", "", false).await.unwrap();
        let work = push_branches(&core, &repo);
        // Main moves on, so the feature commit has to be replayed.
        let git = |args: &[&str]| {
            let out = Command::new("git").args(args).current_dir(work.path()).output().unwrap();
            assert!(out.status.success(), "{args:?}: {}", String::from_utf8_lossy(&out.stderr));
        };
        git(&["checkout", "-q", "main"]);
        std::fs::write(work.path().join("c"), "1").unwrap();
        git(&["add", "-A"]);
        git(&["-c", "user.name=Ada", "-c", "user.email=ada@example.com", "commit", "-qm", "main moves"]);
        git(&["push", "-q", core.repo_path(&repo).to_str().unwrap(), "main"]);
        let main = core.git(repo.id, |g| Ok(g.branch_tip("main"))).await.unwrap().unwrap();
        let feature = core.git(repo.id, |g| Ok(g.branch_tip("feature"))).await.unwrap().unwrap();

        core.set_collaborator(&repo, "bob", Access::Write).await.unwrap();
        let issue = core.create_pull(&repo, &bob, "Add b", "", "main", &repo, "feature", false).await.unwrap();
        let tip = core.merge_pull(&repo, &issue, &ada, MergeStyle::Rebase, true, None).await.unwrap();
        let detail = core.git(repo.id, move |g| g.commit_detail(tip)).await.unwrap();
        assert_eq!(detail.parents, [main], "linear");
        assert_eq!(detail.commit.summary, "feature");
        assert_ne!(tip, feature);
        let pull = core.pull(issue.id).await.unwrap().unwrap();
        assert_eq!(pull.merge_commit, Some(tip.to_string()));
        assert_eq!(core.issue(repo.id, 1).await.unwrap().unwrap().state, "merged");
        assert_eq!(core.git(repo.id, |g| Ok(g.branch_tip("feature"))).await.unwrap(), None, "deleted");
    }

    #[tokio::test]
    async fn merging_what_git_refuses() {
        use std::os::unix::ffi::OsStrExt;
        let (core, _dir) = Core::for_tests().await;
        let ada = core.register("ada", "ada@example.com", "password1").await.unwrap();
        // Each side passes a push (fsck checks a section's name through its
        // settings); merged, one names the section the other gives a URL.
        // Also by names that aren't UTF-8, which git takes for
        // `.gitmodules` up to the malformed bytes.
        for (i, name) in [&b".gitmodules"[..], b".gitmodules\xff", b"lib/.gitmodules\x80"].into_iter().enumerate() {
            let repo = core.create_repo(&ada, &format!("engine{i}"), "", false).await.unwrap();
            let work = tempfile::tempdir().unwrap();
            let git = |args: &[&str]| {
                let out = Command::new("git")
                    .args(["-c", "user.name=Ada", "-c", "user.email=ada@example.com"])
                    .args(args)
                    .current_dir(work.path())
                    .env("GIT_CONFIG_GLOBAL", "/dev/null")
                    .output()
                    .unwrap();
                assert!(out.status.success(), "{args:?}: {}", String::from_utf8_lossy(&out.stderr));
            };
            let write = |text: &str| {
                let path = work.path().join(std::ffi::OsStr::from_bytes(name));
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                std::fs::write(path, text).unwrap();
            };
            git(&["init", "-q", "-b", "main"]);
            write("[submodule \"y\"]\n\t# a\n\t# b\n\t# c\n");
            git(&["add", "-A"]);
            git(&["commit", "-qm", "base"]);
            git(&["checkout", "-qb", "feature"]);
            write("[submodule \"y\"]\n\t# a\n\turl = https://example.com/y\n\t# c\n");
            git(&["commit", "-qam", "feature"]);
            git(&["checkout", "-q", "main"]);
            write("[submodule \"../../.git/modules/evil\"]\n\t# a\n\t# b\n\t# c\n");
            git(&["commit", "-qam", "main"]);
            git(&["push", "-q", core.repo_path(&repo).to_str().unwrap(), "main", "feature"]);
            let main = core.git(repo.id, |g| Ok(g.branch_tip("main"))).await.unwrap();

            let issue = core.create_pull(&repo, &ada, "Add a URL", "", "main", &repo, "feature", false).await.unwrap();
            let name = String::from_utf8_lossy(name);
            let why = format!("Can't merge: git refuses {name} (gitmodulesName: disallowed submodule name: ../../.git/modules/evil).");
            for style in [MergeStyle::Merge, MergeStyle::Squash, MergeStyle::Rebase] {
                let err = core.merge_pull(&repo, &issue, &ada, style, false, None).await.expect_err(&format!("{name:?} {style:?}"));
                assert!(matches!(&err, Error::Invalid(w) if *w == why), "{name:?} {style:?}: {err}");
                assert_eq!(core.git(repo.id, |g| Ok(g.branch_tip("main"))).await.unwrap(), main, "{name:?} {style:?}");
            }
            assert_eq!(core.issue(repo.id, 1).await.unwrap().unwrap().state, "open");
        }
    }

    #[tokio::test]
    async fn applying_suggestions() {
        let (core, _dir) = Core::for_tests().await;
        let ada = core.register("ada", "ada@example.com", "password1").await.unwrap();
        let bob = core.register("bob", "bob@example.com", "password1").await.unwrap();
        let repo = core.create_repo(&ada, "engine", "", false).await.unwrap();
        let _work = push_branches(&core, &repo);
        let issue = core.create_pull(&repo, &ada, "Add b", "", "main", &repo, "feature", false).await.unwrap();
        let tip = core.git(repo.id, |g| Ok(g.branch_tip("feature"))).await.unwrap().unwrap();
        let blob = core.git(repo.id, move |g| Ok(g.blob_info(tip, "b")?.unwrap().id)).await.unwrap();
        let anchor = crate::InlineAnchor {
            path: "b".into(),
            new_side: true,
            line: 1,
            commit_id: tip,
            blob_id: blob,
            hunk: "@@ -0,0 +1 @@\n+1".into(),
        };
        let plain = core.add_inline_comment(&issue, &bob, &anchor, "Hmm").await.unwrap();
        let plain = core.comment(issue.id, plain).await.unwrap().unwrap();
        assert!(core.apply_suggestion(&issue, &plain, &ada, None).await.is_err(), "no suggestion");
        let id = core.add_inline_comment(&issue, &bob, &anchor, "```suggestion\ntwo\n```").await.unwrap();
        let c = core.comment(issue.id, id).await.unwrap().unwrap();
        let (digest, version) = (crate::suggestion_digest(&c.body).unwrap(), blob.to_string());
        let seen = Some((digest.as_str(), version.as_str()));
        for (other, why) in [
            (("wrong-digest", version.as_str()), "The suggestion was edited since you loaded the page."),
            ((digest.as_str(), "other"), "The file changed since you loaded the page. Look again where this belongs now."),
        ] {
            let err = core.apply_suggestion(&issue, &c, &ada, Some(other)).await.unwrap_err();
            assert!(matches!(&err, Error::Conflict(m) if m == why), "{err}");
        }
        assert!(core.apply_suggestion(&issue, &c, &bob, seen).await.is_err(), "bob can't push");

        core.save_branch_rule(repo.id, &crate::BranchRule {
            id: 0,
            pattern: "feat*".into(),
            require_pull: true,
            required_approvals: 0,
            dismiss_stale: false,
            allow_force_push: false,
            required_checks: String::new(),
            require_signed: false,
        })
        .await
        .unwrap();
        let err = core.apply_suggestion(&issue, &c, &ada, seen).await.unwrap_err();
        assert!(err.to_string().contains("protected"), "{err}");
        let rule = core.branch_rules(repo.id).await.unwrap()[0].id;
        core.delete_branch_rule(repo.id, rule).await.unwrap();

        let commit = core.apply_suggestion(&issue, &c, &ada, seen).await.unwrap();
        let (new_tip, text) = core
            .git(repo.id, move |g| Ok((g.branch_tip("feature"), g.blob(commit, "b", usize::MAX)?.unwrap().data)))
            .await
            .unwrap();
        assert_eq!((new_tip, text.as_slice()), (Some(commit), &b"two"[..]));
        core.sync_pulls(repo.id, None).await.unwrap(); // after_push does this in the background
        assert_eq!(core.git(repo.id, |g| Ok(g.ref_tip("refs/pull/1/head"))).await.unwrap(), Some(commit));
        let err = core.apply_suggestion(&issue, &c, &ada, None).await.unwrap_err();
        assert!(err.to_string().contains("changed"), "{err}");
    }

    #[tokio::test]
    async fn verified_commits() {
        let (core, _dir) = Core::for_tests().await;
        let ada = core.register("ada", "ada@example.com", "password1").await.unwrap();
        let repo = core.create_repo(&ada, "engine", "", false).await.unwrap();
        let _work = push_branches(&core, &repo);
        let tip = |b: &'static str| core.git(repo.id, move |g| Ok(g.branch_tip(b).unwrap()));
        let verification = |id: Oid| {
            let core = core.clone();
            async move { core.verify_commits(repo.id, vec![id]).await.unwrap().remove(&id) }
        };
        assert!(verification(tip("feature").await.unwrap()).await.is_none(), "pushed unsigned");

        // Commits keel makes are signed with its key.
        core.set_show_email(ada.id, true).await.unwrap();
        let ada = core.user_by_id(ada.id).await.unwrap().unwrap();
        let write = crate::FileWrite { path: "c".into(), content: Some(b"c".to_vec()), from: None, new: true };
        let edit = crate::FileEdit { branch: "main".into(), base: None, new_branch: None, message: "Add c".into(), files: vec![write] };
        let (_, edited) = core.commit_file_edit(&repo, &ada, edit).await.unwrap();
        let v = verification(edited).await.unwrap();
        assert!(v.verified, "{v:?}");
        assert_eq!(v.made_on.as_deref(), Some("keel"));
        assert_eq!(v.describe(), format!("Made on keel and signed with its key {}.", v.key));
        assert_eq!(v.by, Some(crate::Committer { name: "ada".into(), account: true }));
        // With another address since, the commit still says who made it.
        core.set_email(&ada, "lovelace@example.com").await.unwrap();
        let v = verification(edited).await.unwrap();
        assert_eq!(v.by, Some(crate::Committer { name: "ada".into(), account: false }));
        core.set_email(&ada, "ada@example.com").await.unwrap();

        // A rule requiring verified commits: a merge commit would bring the
        // pull request's unsigned ones; a squash is one new, signed commit.
        core.save_branch_rule(repo.id, &crate::BranchRule {
            id: 0,
            pattern: "main".into(),
            require_pull: false,
            required_approvals: 0,
            dismiss_stale: false,
            allow_force_push: false,
            required_checks: String::new(),
            require_signed: true,
        })
        .await
        .unwrap();
        let issue = core.create_pull(&repo, &ada, "Feature", "", "main", &repo, "feature", false).await.unwrap();
        for style in [MergeStyle::Merge, MergeStyle::Rebase] {
            let err = core.merge_pull(&repo, &issue, &ada, style, false, None).await.unwrap_err().to_string();
            assert!(err.contains("main requires verified commits; not verified: "), "{style:?}: {err}");
            assert!(err.contains("(unsigned)"), "{style:?}: {err}");
        }
        assert_eq!(tip("main").await.unwrap(), edited);
        let squashed = core.merge_pull(&repo, &issue, &ada, MergeStyle::Squash, false, None).await.unwrap();
        assert!(verification(squashed).await.unwrap().verified);
        assert_eq!(core.unverified(repo.id, "main", edited, squashed).await.unwrap(), None);
    }

    #[tokio::test]
    async fn pull_from_private_parent() {
        let (core, _dir) = Core::for_tests().await;
        let ada = core.register("ada", "ada@example.com", "password1").await.unwrap();
        let bob = core.register("bob", "bob@example.com", "password1").await.unwrap();
        let secret = core.create_repo(&ada, "secret", "", true).await.unwrap();
        let work = push_branches(&core, &secret);
        core.set_collaborator(&secret, "bob", Access::Read).await.unwrap();
        let fork = core.fork_repo(&secret, &bob, "secret").await.unwrap();
        assert!(fork.is_private);
        // Upstream changes into Bob's fork.
        let issue = core.create_pull(&fork, &bob, "Sync", "", "main", &secret, "feature", false).await.unwrap();
        let pull = core.pull(issue.id).await.unwrap().unwrap();
        let pinned = || core.git(fork.id, |g| Ok(g.ref_tip("refs/pull/1/head")));
        let feature = core.git(secret.id, |g| Ok(g.branch_tip("feature"))).await.unwrap();
        assert_eq!(pinned().await.unwrap(), feature);

        // Bob loses access; Ada's new commits stay out of his fork.
        core.remove_collaborator(secret.id, bob.id).await.unwrap();
        let git = |args: &[&str]| {
            let out = Command::new("git").args(args).current_dir(work.path()).env("GIT_CONFIG_GLOBAL", "/dev/null").output().unwrap();
            assert!(out.status.success(), "{args:?}: {}", String::from_utf8_lossy(&out.stderr));
        };
        std::fs::write(work.path().join("b"), "private").unwrap();
        git(&["-c", "user.name=Ada", "-c", "user.email=ada@example.com", "commit", "-qam", "private"]);
        git(&["push", "-q", core.repo_path(&secret).to_str().unwrap(), "feature"]);
        core.sync_pulls(secret.id, Some(ada.id)).await.unwrap();
        assert_eq!(pinned().await.unwrap(), feature);
        assert_eq!(core.pull_tips(&issue, &pull).await.unwrap().head, None);
        let merged = core.merge_pull(&fork, &issue, &bob, keel_git::MergeStyle::Merge, false, None).await;
        assert!(merged.is_err());
        assert_eq!(pinned().await.unwrap(), feature);
    }

    #[tokio::test]
    async fn pull_from_fork() {
        let (core, _dir) = Core::for_tests().await;
        let ada = core.register("ada", "ada@example.com", "password1").await.unwrap();
        let bob = core.register("bob", "bob@example.com", "password1").await.unwrap();
        let eve = core.register("eve", "eve@example.com", "password1").await.unwrap();
        let repo = core.create_repo(&ada, "engine", "", false).await.unwrap();
        let unrelated = core.create_repo(&eve, "engine", "", false).await.unwrap();
        let work = push_branches(&core, &repo);
        let fork = core.fork_repo(&repo, &bob, "engine").await.unwrap();

        // Bob adds a commit on a new branch in his fork.
        let git = |args: &[&str]| {
            let out = Command::new("git").args(args).current_dir(work.path()).output().unwrap();
            assert!(out.status.success(), "{args:?}: {}", String::from_utf8_lossy(&out.stderr));
        };
        git(&["checkout", "-qb", "topic", "main"]);
        std::fs::write(work.path().join("c"), "1").unwrap();
        git(&["add", "-A"]);
        git(&["-c", "user.name=Bob", "-c", "user.email=bob@example.com", "commit", "-qm", "topic"]);
        git(&["push", "-q", core.repo_path(&fork).to_str().unwrap(), "topic"]);
        let topic = core.git(fork.id, |g| Ok(g.branch_tip("topic"))).await.unwrap().unwrap();

        assert!(core.create_pull(&repo, &bob, "x", "", "main", &unrelated, "main", false).await.is_err(), "not a fork");
        let issue = core.create_pull(&repo, &bob, "Add c", "", "main", &fork, "topic", false).await.unwrap();
        let pull = core.pull(issue.id).await.unwrap().unwrap();
        assert!(pull.is_cross_repo(&issue));
        assert_eq!(pull.head_label(&issue), "bob:topic");
        assert_eq!(pull.head_repo.as_deref(), Some("bob/engine"));
        assert_eq!(core.git(repo.id, |g| Ok(g.ref_tip("refs/pull/1/head"))).await.unwrap(), Some(topic));
        let refs = Command::new("git").arg("-C").arg(core.repo_path(&repo)).arg("for-each-ref").output().unwrap();
        let refs = String::from_utf8_lossy(&refs.stdout);
        assert!(!refs.contains("incoming"), "temporary ref removed: {refs}");
        assert_eq!(core.git(repo.id, |g| Ok(g.branch_tip("topic"))).await.unwrap(), None);
        assert!(core.create_pull(&repo, &bob, "Again", "", "main", &fork, "topic", false).await.is_err(), "duplicate");

        // A push to the fork moves the pull request.
        std::fs::write(work.path().join("c"), "2").unwrap();
        git(&["-c", "user.name=Bob", "-c", "user.email=bob@example.com", "commit", "-qam", "more"]);
        git(&["push", "-q", core.repo_path(&fork).to_str().unwrap(), "topic"]);
        let topic2 = core.git(fork.id, |g| Ok(g.branch_tip("topic"))).await.unwrap().unwrap();
        core.sync_pulls(fork.id, Some(bob.id)).await.unwrap();
        assert_eq!(core.git(repo.id, |g| Ok(g.ref_tip("refs/pull/1/head"))).await.unwrap(), Some(topic2));
        assert_eq!(core.pull_tips(&issue, &pull).await.unwrap().head, Some(topic2));

        // Pushing those commits to the base marks it merged.
        git(&["push", "-q", core.repo_path(&repo).to_str().unwrap(), "topic:main"]);
        core.sync_pulls(repo.id, Some(ada.id)).await.unwrap();
        assert_eq!(core.issue(repo.id, 1).await.unwrap().unwrap().state, "merged");

        // Merging it lets the base read the fork's large files.
        let oid = "e".repeat(64);
        std::fs::create_dir_all(core.lfs_path(&oid).parent().unwrap()).unwrap();
        std::fs::write(core.lfs_path(&oid), "big").unwrap();
        core.lfs_link(fork.id, &oid, 3).await.unwrap();
        git(&["checkout", "-qb", "lfs", "topic"]);
        std::fs::write(work.path().join("big.bin"), format!("version https://git-lfs.github.com/spec/v1\noid sha256:{oid}\nsize 3\n")).unwrap();
        git(&["add", "-A"]);
        git(&["-c", "user.name=Bob", "-c", "user.email=bob@example.com", "commit", "-qm", "big"]);
        git(&["push", "-q", core.repo_path(&fork).to_str().unwrap(), "lfs"]);
        let lfs_pull = core.create_pull(&repo, &bob, "Big", "", "main", &fork, "lfs", false).await.unwrap();
        assert_eq!(core.lfs_object(repo.id, &oid).await.unwrap(), None);
        core.merge_pull(&repo, &lfs_pull, &ada, keel_git::MergeStyle::Merge, false, None).await.unwrap();
        assert_eq!(core.lfs_object(repo.id, &oid).await.unwrap(), Some(3));

        // Making the fork private keeps its new commits out of the public
        // base.
        std::fs::write(work.path().join("c"), "3").unwrap();
        git(&["checkout", "-q", "topic"]);
        git(&["-c", "user.name=Bob", "-c", "user.email=bob@example.com", "commit", "-qam", "public"]);
        git(&["push", "-q", core.repo_path(&fork).to_str().unwrap(), "topic"]);
        let open = core.create_pull(&repo, &bob, "Later", "", "main", &fork, "topic", false).await.unwrap();
        let open_pull = core.pull(open.id).await.unwrap().unwrap();
        let pinned = |n: i64| core.git(repo.id, move |g| Ok(g.ref_tip(&pull_ref(n))));
        let before = pinned(open.number).await.unwrap();
        assert!(before.is_some());
        assert_eq!(core.pull_json(&repo, &open, None).await.unwrap()["head"]["repo"]["full_name"], "bob/engine");
        core.update_repo(fork.id, "", true).await.unwrap();
        let anon_json = core.pull_json(&repo, &open, None).await.unwrap();
        assert!(anon_json["head"]["repo"].is_null(), "private now");
        assert_eq!(anon_json["head"]["label"], "unknown:topic", "private fork owner hidden");
        // Everybody knows the author, but not whoever has the fork now.
        assert_eq!(open_pull.head_label_for(&open, false), "bob:topic");
        let given_away = PullRequest { head_repo: Some("eve/engine".into()), ..open_pull.clone() };
        assert_eq!(given_away.head_label_for(&open, false), "unknown:topic");
        assert_eq!(given_away.head_label_for(&open, true), "eve:topic");
        assert_eq!(core.pull_json(&repo, &open, Some(&bob)).await.unwrap()["head"]["repo"]["full_name"], "bob/engine");
        let eve_json = core.pull_json(&repo, &open, Some(&eve)).await.unwrap();
        assert!(eve_json["head"]["repo"].is_null(), "eve has no access to bob's private fork");
        assert_eq!(eve_json["head"]["label"], "unknown:topic");
        // In a list each keeps its own: two merged ones, and this one.
        let list = core.issues(repo.id, true, None, crate::IssueFilter::default(), 0, 10).await.unwrap();
        let list = core.pulls_json(&repo, &list.iter().collect::<Vec<_>>(), Some(&eve)).await.unwrap();
        assert_eq!(list.len(), 3);
        assert_eq!(list[0], core.pull_json(&repo, &core.issue(repo.id, open.number).await.unwrap().unwrap(), Some(&eve)).await.unwrap());
        assert_eq!((list[0]["merged"].as_bool(), list[1]["merged"].as_bool()), (Some(false), Some(true)));
        assert_eq!((list[1]["head"]["ref"].as_str(), list[2]["head"]["ref"].as_str()), (Some("lfs"), Some("topic")));
        assert_ne!(list[1]["head"]["sha"], list[2]["head"]["sha"]);
        std::fs::write(work.path().join("c"), "4").unwrap();
        git(&["-c", "user.name=Bob", "-c", "user.email=bob@example.com", "commit", "-qam", "secret"]);
        git(&["push", "-q", core.repo_path(&fork).to_str().unwrap(), "topic"]);
        core.sync_pulls(fork.id, Some(bob.id)).await.unwrap();
        assert_eq!(core.pull_tips(&open, &open_pull).await.unwrap().head, None);
        assert_eq!(pinned(open.number).await.unwrap(), before);
        // Nor can a new pull request bring them: opening one would copy
        // the private branch into the public repository.
        git(&["push", "-q", core.repo_path(&fork).to_str().unwrap(), "topic:hidden"]);
        let fork_now = core.repo_by_id(fork.id).await.unwrap().unwrap();
        let hidden = core.git(fork.id, |g| Ok(g.branch_tip("hidden"))).await.unwrap().unwrap();
        let e = core.create_pull(&repo, &bob, "Oops", "", "main", &fork_now, "hidden", false).await.unwrap_err();
        assert!(matches!(&e, Error::Invalid(m) if m.contains("bob/engine is private")), "{e:?}");
        assert!(core.git(repo.id, move |g| Ok(g.commit_summary(hidden).is_err())).await.unwrap(), "not copied");

        // Deleting the fork keeps the pull request.
        core.delete_repo(&fork).await.unwrap();
        let pull = core.pull(issue.id).await.unwrap().unwrap();
        assert_eq!((pull.head_repo_id, pull.head_label(&issue).as_str()), (None, "unknown:topic"));
    }

    #[tokio::test]
    async fn head_checks_and_sync_disarm_automerge() {
        let (core, _dir) = Core::for_tests().await;
        let ada = core.register("ada", "ada@example.com", "password1").await.unwrap();
        let bob = core.register("bob", "bob@example.com", "password1").await.unwrap();
        let repo = core.create_repo(&ada, "engine", "", false).await.unwrap();
        core.set_collaborator(&repo, "bob", Access::Write).await.unwrap();
        let work = push_branches(&core, &repo);
        let issue = core.create_pull(&repo, &ada, "Add b", "", "main", &repo, "feature", false).await.unwrap();
        let head1 = core.git(repo.id, |g| Ok(g.branch_tip("feature"))).await.unwrap().unwrap().to_string();

        assert!(matches!(core.add_review(&issue, &bob, crate::Verdict::Approved, "", Some("stale")).await, Err(Error::Conflict(_))));
        assert!(matches!(core.merge_pull(&repo, &issue, &ada, MergeStyle::Merge, false, Some("stale")).await, Err(Error::Conflict(_))));
        assert!(matches!(core.enable_auto_merge(&repo, &issue, &ada, MergeStyle::Merge, false, Some("stale")).await, Err(Error::Conflict(_))));

        core.save_branch_rule(repo.id, &crate::BranchRule {
            id: 0,
            pattern: "main".into(),
            require_pull: true,
            required_approvals: 0,
            dismiss_stale: false,
            allow_force_push: false,
            required_checks: "ci".into(),
            require_signed: false,
        })
        .await
        .unwrap();
        core.enable_auto_merge(&repo, &issue, &ada, MergeStyle::Merge, false, Some(head1.as_str())).await.unwrap();
        let pull = core.pull(issue.id).await.unwrap().unwrap();
        assert_eq!(pull.auto_merge_head.as_deref(), Some(head1.as_str()));
        // Not by whoever saw that it was on for other commits before.
        let before = PullRequest { auto_merge_head: Some("1".repeat(40)), ..pull };
        core.record_head(&issue, &before, None, Oid::from_str(&head1).unwrap(), None, None).await.unwrap();
        assert!(core.pull(issue.id).await.unwrap().unwrap().auto_merge_by.is_some());

        // Pushing a new commit disarms auto-merge on sync.
        std::fs::write(work.path().join("b"), "2").unwrap();
        for args in [
            vec!["checkout", "-q", "feature"],
            vec!["-c", "user.name=Ada", "-c", "user.email=ada@example.com", "commit", "-qam", "second"],
            vec!["push", "-q", core.repo_path(&repo).to_str().unwrap(), "feature"],
        ] {
            let out = Command::new("git").args(&args).current_dir(work.path()).env("GIT_CONFIG_GLOBAL", "/dev/null").output().unwrap();
            assert!(out.status.success(), "{args:?}");
        }
        core.sync_pulls(repo.id, Some(ada.id)).await.unwrap();
        let pull = core.pull(issue.id).await.unwrap().unwrap();
        assert_eq!((pull.auto_merge_by, pull.auto_merge_head), (None, None));
    }

    /// The kinds of entries in a conversation.
    async fn entries(core: &Core, issue: &Issue) -> Vec<String> {
        core.comments(issue.id).await.unwrap().into_iter().map(|c| c.kind).collect()
    }

    /// Who may choose another base branch, which one, and what's written down.
    #[tokio::test]
    async fn another_base() {
        let (core, _dir, work, ada, repo) = with_branches(&["next"]).await;
        let bob = core.register("bob", "bob@example.com", "password1").await.unwrap();
        let eve = core.register("eve", "eve@example.com", "password1").await.unwrap();
        core.set_collaborator(&repo, "bob", Access::Write).await.unwrap();
        let [main, next] = ["main", "next"].map(|name| Some(work.git(&["rev-parse", name])));
        work.branch("topic", "next");
        let head = Some(work.commit("topic", "1").to_string());
        for refs in ["topic", "topic:all", "main:release"] {
            work.push(&core, &repo, refs);
        }
        work.git(&["checkout", "-q", "--orphan", "pages"]);
        work.commit("index.html", "1");
        work.push(&core, &repo, "pages");
        let issue = core.create_pull(&repo, &ada, "Topic", "", "main", &repo, "topic", false).await.unwrap();
        core.create_pull(&repo, &ada, "Backport", "", "release", &repo, "topic", false).await.unwrap();
        for (user, base, why) in [
            (&eve, "next", "Only the author and people with write access can do that."),
            (&ada, "topic", "topic is this pull request’s own branch. Choose another one."),
            (&ada, "gone", "That branch doesn’t exist."),
            (&ada, "", "That branch doesn’t exist."),
            (&ada, "/next", "That branch doesn’t exist."),
            (&bob, "pages", "pages and topic have no commit in common, so they can’t be merged."),
            (&bob, "all", "all already contains all commits of topic."),
            (&bob, "release", "Pull request #2 for these branches is already open."),
        ] {
            let refused = core.set_base(&repo, &issue, user, base).await.unwrap_err();
            assert!(matches!(&refused, Error::Invalid(m) if m == why), "{base}: {refused:?}");
        }
        core.set_base(&repo, &issue, &bob, "main").await.unwrap();
        assert!(entries(&core, &issue).await.is_empty(), "it was that one already");
        let now = async || {
            let (state, pull) = state(&core, &repo, 1).await;
            (state, pull.base_ref, pull.base_commit, pull.head_commit)
        };
        assert_eq!(now().await, ("open".into(), "main".into(), main, head.clone()));
        core.set_base(&repo, &issue, &ada, "next").await.unwrap();
        assert_eq!(now().await, ("open".into(), "next".into(), next, head));
        let entry = core.comments(issue.id).await.unwrap().pop().unwrap();
        assert_eq!((entry.kind.as_str(), entry.author.as_deref()), ("base_changed", Some("ada")));
        assert_eq!(entry.from_to(), Some(("main".into(), "next".into())));
        // Before 0.28 nobody wrote down which commits it has.
        sqlx::query("UPDATE pull_requests SET head_commit = NULL").execute(&core.db).await.unwrap();
        for base in ["main", "next"] {
            core.set_base(&repo, &issue, &ada, base).await.unwrap();
        }
        // Another one for the branches it had can be opened now.
        core.create_pull(&repo, &ada, "Topic", "", "main", &repo, "topic", false).await.unwrap();
        assert_eq!(core.set_base(&repo, &issue, &ada, "main").await.unwrap_err().to_string(), "Pull request #3 for these branches is already open.");

        // Not in an archived repository, nor once it's closed: also if that
        // wasn't so yet when they asked.
        core.set_archived(repo.id, true, None).await.unwrap();
        assert_eq!(core.set_base(&repo, &issue, &ada, "pages").await.unwrap_err().to_string(), ARCHIVED);
        core.set_archived(repo.id, false, None).await.unwrap();
        core.create_pull(&repo, &ada, "Next", "", "main", &repo, "next", false).await.unwrap();
        let issue = core.issue(repo.id, 4).await.unwrap().unwrap();
        core.set_issue_open(&issue, &ada, false).await.unwrap();
        let refused = core.set_base(&repo, &issue, &ada, "release").await.unwrap_err();
        assert!(matches!(&refused, Error::Conflict(m) if m.contains("at the same moment")), "{refused:?}");
        let issue = core.issue(repo.id, 4).await.unwrap().unwrap();
        let refused = core.set_base(&repo, &issue, &ada, "release").await.unwrap_err();
        assert!(matches!(&refused, Error::Invalid(m) if m == "This pull request is not open."), "{refused:?}");
        assert_eq!(entries(&core, &issue).await, ["closed"]);
        let bug = core.create_issue(repo.id, &ada, "Bug", "").await.unwrap();
        assert!(matches!(core.set_base(&repo, &bug, &ada, "next").await, Err(Error::NotFound)));
    }

    /// What was approved, or to be merged on its own, was to get into the
    /// branch before.
    #[tokio::test]
    async fn approved_for_another_base() {
        let (core, _dir, work, ada, repo) = with_branches(&["next", "topic"]).await;
        let mut people = Vec::new();
        for (name, access) in [("bob", Access::Write), ("carol", Access::Write), ("eve", Access::Read)] {
            people.push(core.register(name, &format!("{name}@example.com"), "password1").await.unwrap());
            core.set_collaborator(&repo, name, access).await.unwrap();
        }
        let [bob, carol, eve] = <[User; 3]>::try_from(people).unwrap();
        let issue = core.create_pull(&repo, &ada, "Topic", "", "main", &repo, "topic", false).await.unwrap();
        for (user, verdict) in [
            (&eve, Verdict::Approved),
            (&bob, Verdict::Approved),
            (&bob, Verdict::Approved),
            (&carol, Verdict::ChangesRequested),
        ] {
            core.add_review(&issue, user, verdict, "", None).await.unwrap();
        }
        let other = core.create_pull(&repo, &ada, "Next", "", "main", &repo, "next", false).await.unwrap();
        core.add_review(&other, &bob, Verdict::Approved, "", None).await.unwrap();
        // It waits, as nothing says that this passed.
        let rule = crate::BranchRule {
            id: 0,
            pattern: "main".into(),
            require_pull: false,
            required_approvals: 0,
            dismiss_stale: false,
            allow_force_push: false,
            required_checks: "ci".into(),
            require_signed: false,
        };
        core.save_branch_rule(repo.id, &rule).await.unwrap();
        core.enable_auto_merge(&repo, &issue, &carol, MergeStyle::Merge, false, None).await.unwrap();
        core.finish().await;
        let told = async || {
            let mut told = Vec::new();
            for user in [&ada, &bob, &carol, &eve] {
                for news in core.notifications(user.id, true, 0, 10).await.unwrap() {
                    told.push(format!("{}: {} {}", user.username, news.actor.unwrap(), news.activity));
                }
                core.mark_all_read(user.id).await.unwrap();
            }
            told
        };
        told().await;
        let hook = core
            .create_webhook(
                crate::HookOwner::Repo(repo.id),
                "https://ci.example.com/x",
                "",
                &["pull_request".into(), "pull_request_review".into()],
                true,
            )
            .await
            .unwrap();

        core.set_base(&repo, &issue, &ada, "next").await.unwrap();
        let all = core.comments(issue.id).await.unwrap();
        assert_eq!(
            all.iter().map(|c| (c.kind.as_str(), c.author.as_deref().unwrap(), c.dismissed_at.is_some())).collect::<Vec<_>>(),
            [
                ("approved", "eve", true),
                ("approved", "bob", true),
                ("approved", "bob", true),
                ("changes_requested", "carol", false),
                ("auto_merge_enabled", "carol", false),
                ("base_changed", "ada", false),
                ("auto_merge_disabled", "ada", false),
            ]
        );
        assert_eq!(state(&core, &repo, 1).await.1.auto_merge_by, None);
        let counts = async || {
            let states = core.review_states(&repo, &issue).await.unwrap();
            states.into_iter().map(|review| (review.by, review.verdict)).collect::<Vec<_>>()
        };
        assert_eq!(counts().await, [("carol".to_owned(), Verdict::ChangesRequested)]);
        assert_eq!(core.review_states(&repo, &other).await.unwrap().len(), 1, "another one's approval stays");
        // Not eve, whose approval never counted.
        assert_eq!(told().await, ["bob: ada dismissed your review", "carol: ada turned off auto-merge"]);
        let sent: Vec<(String, serde_json::Value)> = core
            .deliveries(hook.id, 10)
            .await
            .unwrap()
            .into_iter()
            .rev()
            .map(|d| (format!("{} {}", d.event, d.action), serde_json::from_str(&d.payload).unwrap()))
            .collect();
        let events: Vec<&str> = sent.iter().map(|(event, _)| event.as_str()).collect();
        assert_eq!(events[1..], ["pull_request edited", "pull_request_review dismissed", "pull_request auto_merge_disabled"], "after the ping");
        let changes = serde_json::json!({ "base": { "ref": { "from": "main" }, "sha": { "from": work.git(&["rev-parse", "main"]) } } });
        assert_eq!((&sent[1].1["changes"], &sent[1].1["pull_request"]["base"]["ref"]), (&changes, &"next".into()));
        assert_eq!(sent[2].1["review"]["user"]["login"], "bob");

        // They don't come back with the branch.
        core.set_base(&repo, &issue, &bob, "main").await.unwrap();
        assert_eq!(counts().await, [("carol".to_owned(), Verdict::ChangesRequested)]);
        assert_eq!(told().await, ["ada: bob changed the base branch"]);
        core.add_review(&issue, &bob, Verdict::Approved, "", None).await.unwrap();
        assert_eq!(counts().await.len(), 2);

        // Whoever approves while the change waits for its turn hears of it, too.
        let sync = core.pull_sync.of(repo.id);
        let turn = sync.merging.lock().await;
        let changing = {
            let (core, repo, issue, ada) = (core.clone(), repo.clone(), issue.clone(), ada.clone());
            tokio::spawn(async move { core.set_base(&repo, &issue, &ada, "next").await })
        };
        tokio::time::sleep(Duration::from_millis(300)).await;
        core.add_review(&issue, &eve, Verdict::Approved, "", None).await.unwrap();
        core.add_review(&issue, &carol, Verdict::Approved, "", None).await.unwrap();
        told().await;
        drop(turn);
        changing.await.unwrap().unwrap();
        assert!(counts().await.is_empty());
        assert_eq!(told().await, ["bob: ada dismissed your review", "carol: ada dismissed your review"]);

        // Not twice, if somebody dismisses it before the change is written.
        let id = core.add_review(&issue, &bob, Verdict::Approved, "", None).await.unwrap();
        told().await;
        let mut writing = core.write_tx().await.unwrap();
        let changing = {
            let (core, repo, issue, ada) = (core.clone(), repo.clone(), issue.clone(), ada.clone());
            tokio::spawn(async move { core.set_base(&repo, &issue, &ada, "main").await })
        };
        tokio::time::sleep(Duration::from_millis(300)).await;
        sqlx::query("UPDATE comments SET dismissed_at = 1 WHERE id = ?1").bind(id).execute(&mut *writing).await.unwrap();
        writing.commit().await.unwrap();
        changing.await.unwrap().unwrap();
        assert!(told().await.is_empty());
    }

    /// While one is merged, or found to be, its base branch stays. Of those
    /// who change it at the same time, one does.
    #[tokio::test]
    async fn another_base_while_merging() {
        let (core, _dir, work, ada, repo) = with_branches(&["feature", "next", "release"]).await;
        let issue = core.create_pull(&repo, &ada, "Feature", "", "main", &repo, "feature", false).await.unwrap();
        let head = Oid::from_str(&work.git(&["rev-parse", "feature"])).unwrap();
        let sync = core.pull_sync.of(repo.id);
        let change = |to: &'static str| {
            let (core, repo, issue, ada) = (core.clone(), repo.clone(), issue.clone(), ada.clone());
            tokio::spawn(async move { core.set_base(&repo, &issue, &ada, to).await })
        };
        let turn = sync.merging.lock().await;
        let (one, other) = (change("next"), change("release"));
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(!one.is_finished() && !other.is_finished());
        drop(turn);
        let done = [one.await.unwrap(), other.await.unwrap()];
        let now = state(&core, &repo, 1).await.1.base_ref;
        for (done, to) in done.iter().zip(["next", "release"]) {
            assert!(matches!((done, to == now), (Ok(()), true) | (Err(Error::Conflict(_)), false)), "{now}: {done:?}");
        }
        // Both want the same.
        let turn = sync.merging.lock().await;
        let (one, again) = (change("main"), change("main"));
        tokio::time::sleep(Duration::from_millis(300)).await;
        drop(turn);
        one.await.unwrap().unwrap();
        again.await.unwrap().unwrap();

        let turn = sync.merging.lock().await;
        let changing = change("next");
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(!changing.is_finished());
        core.mark_merged(&issue, Some(ada.id), &[], head, Some(head)).await.unwrap();
        drop(turn);
        let refused = changing.await.unwrap().unwrap_err();
        assert!(matches!(&refused, Error::Conflict(_)), "{refused:?}");
        let (merged, pull) = state(&core, &repo, 1).await;
        assert_eq!((merged.as_str(), pull.base_ref.as_str()), ("merged", "main"));
        assert_eq!(entries(&core, &issue).await, ["base_changed", "base_changed", "merged"]);
    }

    /// Nobody merges one, changes its base or deletes it who may not any more
    /// when it's their turn.
    #[tokio::test]
    async fn removed_while_waiting() {
        let (core, _dir) = Core::for_tests().await;
        let ada = core.register("ada", "ada@example.com", "password1").await.unwrap();
        let bob = core.register("bob", "bob@example.com", "password1").await.unwrap();
        let eve = core.register("eve", "eve@example.com", "password1").await.unwrap();
        // Bob administers the server, but not with the access token used here.
        core.set_site_admin(&bob, true).await.unwrap();
        let team = core.create_org(&eve, "team").await.unwrap();
        let work = Work::new();
        for name in ["one", "two", "next"] {
            work.branch(name, "main");
            work.commit(name, "1");
        }
        for (what, why) in [
            ("removed", ["Only people with write access", "Only the author and people", "Only administrators"]),
            ("disabled", ["This account is disabled"; 3]),
            ("archived", [ARCHIVED; 3]),
            ("moved", ["Only people with write access", "Only the author and people", "Only administrators"]),
        ] {
            core.set_org_member(&team, "bob", crate::OrgRole::Owner).await.unwrap();
            let repo = core.create_repo(&team, what, "", false).await.unwrap();
            for name in ["main", "one", "two", "next"] {
                work.push(&core, &repo, name);
            }
            let open = core.create_pull(&repo, &eve, "One", "", "main", &repo, "one", false).await.unwrap();
            let closed = core.create_pull(&repo, &eve, "Two", "", "main", &repo, "two", false).await.unwrap();
            core.set_issue_open(&closed, &eve, false).await.unwrap();
            let sync = core.pull_sync.of(repo.id);
            let turn = sync.merging.lock().await;
            let start = |which: usize| {
                let (core, repo, bob) = (core.clone(), repo.clone(), bob.clone());
                let issue = if which == 2 { closed.clone() } else { open.clone() };
                tokio::spawn(async move {
                    match which {
                        0 => core.merge_pull(&repo, &issue, &bob, MergeStyle::Merge, false, None).await.map(|_| ()),
                        1 => core.set_base(&repo, &issue, &bob, "next").await,
                        _ => core.delete_pull(&repo, &issue, &bob).await,
                    }
                })
            };
            let all = [start(0), start(1), start(2)];
            tokio::time::sleep(Duration::from_millis(300)).await;
            assert!(all.iter().all(|waiting| !waiting.is_finished()));
            match what {
                "removed" => core.remove_org_member(&team, bob.id).await.unwrap(),
                "disabled" => core.set_disabled(&ada, &bob, true).await.unwrap(),
                "archived" => core.set_archived(repo.id, true, Some(eve.id)).await.unwrap(),
                _ => drop(core.transfer_repo(&repo, &eve, &eve).await.unwrap()),
            }
            drop(turn);
            for (waiting, why) in all.into_iter().zip(why) {
                let refused = waiting.await.unwrap();
                assert!(matches!(&refused, Err(Error::Invalid(m)) if m.starts_with(why)), "{what}: {refused:?}");
            }
            let main = core.git(repo.id, |g| Ok(g.branch_tip("main"))).await.unwrap().unwrap();
            assert_eq!(main.to_string(), work.git(&["rev-parse", "main"]), "{what}");
            let (one, two) = (state(&core, &repo, 1).await, state(&core, &repo, 2).await);
            assert_eq!((one.0.as_str(), one.1.base_ref.as_str(), two.0.as_str()), ("open", "main", "closed"), "{what}");
            core.set_disabled(&ada, &bob, false).await.unwrap();
        }
    }

    /// While it's opened, the base is pushed to, or its own branch.
    #[tokio::test]
    async fn opened_while_pushing() {
        let (core, _dir, work, ada, repo) = with_branches(&["feature", "next"]).await;
        for (number, head, pushed, args, becomes) in [
            (1, "feature", "main", ["merge", "-q", "--no-ff", "feature"], "merged"),
            (2, "next", "next", ["commit", "-q", "--allow-empty", "-mmore"], "open"),
        ] {
            let tx = core.write_tx().await.unwrap();
            let opening = {
                let (core, repo, ada) = (core.clone(), repo.clone(), ada.clone());
                tokio::spawn(async move { core.create_pull(&repo, &ada, head, "", "main", &repo, head, false).await })
            };
            tokio::time::sleep(Duration::from_millis(300)).await;
            work.git(&["checkout", "-q", pushed]);
            let start = work.tip();
            work.git(&args);
            work.push(&core, &repo, pushed);
            core.sync_branches(repo.id, Some(ada.id), &[RefChange::branch(pushed, Some(start), Some(work.tip()))]).await.unwrap();
            drop(tx);
            opening.await.unwrap().unwrap();
            core.finish().await;
            let (state, pull) = state(&core, &repo, number).await;
            assert_eq!((state.as_str(), pull.head_commit), (becomes, Some(work.git(&["rev-parse", head]))));
        }
    }

    /// While it's changed, its own branch is pushed to, or the new base.
    #[tokio::test]
    async fn another_base_while_pushing() {
        let (core, _dir, work, ada, repo) = with_branches(&["feature", "next"]).await;
        let issue = core.create_pull(&repo, &ada, "Feature", "", "main", &repo, "feature", false).await.unwrap();
        let sync = core.pull_sync.of(repo.id);
        let change = || {
            let (core, repo, issue, ada) = (core.clone(), repo.clone(), issue.clone(), ada.clone());
            tokio::spawn(async move { core.set_base(&repo, &issue, &ada, "next").await })
        };
        // Its new commits are written down first.
        let turn = sync.merging.lock().await;
        let changing = change();
        tokio::time::sleep(Duration::from_millis(300)).await;
        sqlx::query("UPDATE pull_requests SET head_commit = 'newer'").execute(&core.db).await.unwrap();
        drop(turn);
        let refused = changing.await.unwrap();
        assert!(matches!(&refused, Err(Error::Conflict(m)) if m.contains("at the same moment")), "{refused:?}");
        core.sync_pulls(repo.id, None).await.unwrap();
        // Or afterwards.
        for (branch, args, becomes) in [
            ("feature", ["commit", "-q", "--allow-empty", "-mmore"], "open"),
            ("next", ["merge", "-q", "--no-ff", "feature"], "merged"),
        ] {
            core.set_base(&repo, &issue, &ada, "main").await.unwrap();
            let turn = sync.merging.lock().await;
            let changing = change();
            tokio::time::sleep(Duration::from_millis(300)).await;
            work.git(&["checkout", "-q", branch]);
            let start = work.tip();
            work.git(&args);
            work.push(&core, &repo, branch);
            let push = RefChange::branch(branch, Some(start), Some(work.tip()));
            let pushed = {
                let (core, id, by) = (core.clone(), repo.id, ada.id);
                tokio::spawn(async move { core.sync_branches(id, Some(by), &[push]).await })
            };
            tokio::time::sleep(Duration::from_millis(300)).await;
            drop(turn);
            changing.await.unwrap().unwrap();
            pushed.await.unwrap().unwrap();
            core.finish().await;
            let (state, pull) = state(&core, &repo, 1).await;
            assert_eq!((state.as_str(), pull.base_ref.as_str()), (becomes, "next"));
            assert_eq!(pull.head_commit, Some(work.git(&["rev-parse", "feature"])));
        }
    }

    /// Somebody finds that `main` has all of it, but it's for another branch
    /// by now.
    #[tokio::test]
    async fn found_for_the_base_before() {
        let (core, _dir, work, ada, repo) = with_branches(&["feature", "release"]).await;
        let issue = core.create_pull(&repo, &ada, "Feature", "", "main", &repo, "feature", false).await.unwrap();
        let sync = core.pull_sync.of(repo.id);
        let turn = sync.merging.lock().await;
        work.git(&["checkout", "-q", "main"]);
        let start = work.tip();
        work.git(&["merge", "-q", "--no-ff", "feature"]);
        work.push(&core, &repo, "main");
        let push = RefChange::branch("main", Some(start), Some(work.tip()));
        let pass = {
            let (core, id, by) = (core.clone(), repo.id, ada.id);
            tokio::spawn(async move { core.sync_branches(id, Some(by), &[push]).await })
        };
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(!pass.is_finished());
        sqlx::query("UPDATE pull_requests SET base_ref = 'release'").execute(&core.db).await.unwrap();
        drop(turn);
        pass.await.unwrap().unwrap();
        let (now, pull) = state(&core, &repo, 1).await;
        assert_eq!((now.as_str(), pull.base_ref.as_str(), pull.base_commit), ("open", "release", Some(start.to_string())));
        // And those who write something down late.
        let head = Oid::from_str(&work.git(&["rev-parse", "feature"])).unwrap();
        let before = PullRequest { base_ref: "main".into(), base_commit: None, ..state(&core, &repo, 1).await.1 };
        core.record_bases(&issue, &before, head, &[head]).await.unwrap();
        assert_eq!(state(&core, &repo, 1).await.1.base_commit, Some(start.to_string()));
        assert!(!core.record_head(&issue, &before, Some(head), work.tip(), Some(&[head]), None).await.unwrap());
        assert_eq!(state(&core, &repo, 1).await.1.head_commit, Some(head.to_string()));
    }

    /// Nobody merges or approves it for a branch that they didn't see.
    #[tokio::test]
    async fn seen_with_another_base() {
        let (core, _dir, _work, ada, repo) = with_branches(&["feature", "release"]).await;
        let bob = core.register("bob", "bob@example.com", "password1").await.unwrap();
        core.set_collaborator(&repo, "bob", Access::Write).await.unwrap();
        let issue = core.create_pull(&repo, &ada, "Feature", "", "main", &repo, "feature", false).await.unwrap();
        core.set_base(&repo, &issue, &ada, "release").await.unwrap();
        let seen = |base| Seen { head: None, base: Some(base) };
        for refused in [
            core.merge_pull(&repo, &issue, &bob, MergeStyle::Merge, false, seen("main")).await.map(drop),
            core.enable_auto_merge(&repo, &issue, &bob, MergeStyle::Merge, false, seen("main")).await,
            core.add_review(&issue, &bob, Verdict::Approved, "Fine", seen("main")).await.map(drop),
        ] {
            let why = "The base branch was changed to release since you loaded this pull request.";
            assert!(matches!(&refused, Err(Error::Conflict(m)) if m == why), "{refused:?}");
        }
        assert_eq!(entries(&core, &issue).await, ["base_changed"]);
        // Auto-merge that was turned on again for the other one tries that
        // next: these commits aren't at fault.
        sqlx::query("UPDATE pull_requests SET auto_merge_by = ?1").bind(bob.id).execute(&core.db).await.unwrap();
        let how = Merging { style: MergeStyle::Merge, delete_branch: false, seen: seen("main"), auto: true };
        assert!(matches!(core.merge_as(&repo, &issue, &bob, how).await, Err(Error::Busy(_))));
        // Nor does what was found about the one before turn it off.
        let mut tx = core.write_tx().await.unwrap();
        let now = core.pull(issue.id).await.unwrap().unwrap();
        assert!(still_waits(&mut tx, &now).await.unwrap());
        assert!(!still_waits(&mut tx, &PullRequest { base_ref: "main".into(), ..now }).await.unwrap());
        drop(tx);

        // It's changed while something is on its way that doesn't say which.
        let other_one = "UPDATE pull_requests SET base_ref = CASE base_ref WHEN 'main' THEN 'release' ELSE 'main' END";
        let start = |what: &'static str| {
            let (core, repo, issue, bob) = (core.clone(), repo.clone(), issue.clone(), bob.clone());
            tokio::spawn(async move {
                match what {
                    "approve" => core.add_review(&issue, &bob, Verdict::Approved, "", None).await.map(drop),
                    "request changes" => core.add_review(&issue, &bob, Verdict::ChangesRequested, "", None).await.map(drop),
                    "auto-merge" => core.enable_auto_merge(&repo, &issue, &bob, MergeStyle::Merge, false, None).await,
                    _ => core.merge_pull(&repo, &issue, &bob, MergeStyle::Merge, false, None).await.map(drop),
                }
            })
        };
        for what in ["approve", "request changes", "auto-merge"] {
            let mut writing = core.write_tx().await.unwrap();
            let doing = start(what);
            tokio::time::sleep(Duration::from_millis(300)).await;
            assert!(!doing.is_finished());
            sqlx::query(other_one).execute(&mut *writing).await.unwrap();
            writing.commit().await.unwrap();
            let refused = doing.await.unwrap().unwrap_err();
            assert!(matches!(&refused, Error::Conflict(m) if m.contains("base branch")), "{what}: {refused:?}");
        }
        let sync = core.pull_sync.of(repo.id);
        let others = sync.merging.lock().await;
        let merging = start("merge");
        tokio::time::sleep(Duration::from_millis(300)).await;
        sqlx::query(other_one).execute(&core.db).await.unwrap();
        drop(others);
        let refused = merging.await.unwrap().unwrap_err();
        assert!(matches!(&refused, Error::Conflict(m) if *m == other_base("release")), "{refused:?}");
        core.add_review(&issue, &bob, Verdict::Approved, "", seen("release")).await.unwrap();
        core.merge_pull(&repo, &issue, &bob, MergeStyle::Merge, false, seen("release")).await.unwrap();
    }

    /// Those with a branch that's gone, or that came from elsewhere.
    #[tokio::test]
    async fn another_base_for_odd_ones() {
        let (core, _dir, work, ada, repo) = with_branches(&["feature", "release", "old"]).await;
        let bob = core.register("bob", "bob@example.com", "password1").await.unwrap();
        let fork = core.fork_repo(&repo, &bob, "engine").await.unwrap();
        let [main, release] = ["main", "release"].map(|name| Some(work.git(&["rev-parse", name])));
        work.branch("topic", "main");
        let topic = work.commit("topic", "1");
        work.push(&core, &fork, "topic");
        let set = async |number: i64, by: &User, to: &str| {
            let issue = core.issue(repo.id, number).await.unwrap().unwrap();
            core.set_base(&repo, &issue, by, to).await.map_err(|e| e.to_string())
        };
        let commits = async |number: i64| {
            let pull = state(&core, &repo, number).await.1;
            (pull.head_commit, pull.base_commit)
        };
        core.create_pull(&repo, &ada, "Own", "", "old", &repo, "feature", false).await.unwrap();
        let theirs = core.create_pull(&repo, &bob, "Theirs", "", "old", &fork, "topic", false).await.unwrap();

        // The base branch was deleted.
        core.git(repo.id, |g| g.update_ref("refs/heads/old", None, None)).await.unwrap();
        let hook = crate::HookOwner::Repo(repo.id);
        let hook = core.create_webhook(hook, "https://ci.example.com/x", "", &["pull_request".into()], true).await.unwrap();
        set(1, &ada, "main").await.unwrap();
        let sent = core.deliveries(hook.id, 1).await.unwrap().remove(0).payload;
        let sent: serde_json::Value = serde_json::from_str(&sent).unwrap();
        assert_eq!(sent["changes"], serde_json::json!({ "base": { "ref": { "from": "old" }, "sha": { "from": null } } }));
        set(2, &bob, "main").await.unwrap();
        // One with the same name as the one in the fork is another branch.
        work.push(&core, &repo, "main:topic");
        set(2, &bob, "topic").await.unwrap();

        // The fork has newer commits, with all of `release`. Until the push
        // is announced, everybody goes by the ones before.
        work.git(&["merge", "-q", "--no-edit", "release"]);
        let newer = work.tip();
        work.push(&core, &fork, "topic");
        set(2, &bob, "release").await.unwrap();
        assert_eq!(commits(2).await, (Some(topic.to_string()), main));
        core.sync_branches(fork.id, Some(bob.id), &[RefChange::branch("topic", Some(topic), Some(newer))]).await.unwrap();
        assert_eq!(commits(2).await, (Some(newer.to_string()), release));
        let last = core.comments(theirs.id).await.unwrap().pop().unwrap();
        assert_eq!((last.kind.as_str(), last.author.as_deref()), ("pushed", Some("bob")));

        // Its own branch is gone, or can't be read any more.
        let gone = || Err("The branch of this pull request no longer exists.".to_owned());
        core.git(repo.id, |g| g.update_ref("refs/heads/feature", None, None)).await.unwrap();
        assert_eq!(set(1, &ada, "release").await, gone());
        core.update_repo(fork.id, "", true).await.unwrap();
        assert_eq!(set(2, &bob, "main").await, gone());
        core.delete_repo(&fork).await.unwrap();
        assert_eq!(set(2, &bob, "main").await, gone());
        // Imported from a fork, its commits are all there is.
        sqlx::query("UPDATE issues SET author_id = NULL, original_author = 'octo@github.com' WHERE id = ?1")
            .bind(theirs.id)
            .execute(&core.db)
            .await
            .unwrap();
        set(2, &ada, "main").await.unwrap();
        assert_eq!(state(&core, &repo, 2).await.1.base_ref, "main");
    }
}
