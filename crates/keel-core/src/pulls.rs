//! Pull requests: issues that propose merging one branch into another.

use std::collections::{HashMap, HashSet};
use std::sync::Mutex;
use std::time::Duration;

use keel_git::{GitRepo, Identity, MergeStyle, Oid, RefChange, Squashed};

use crate::activity::{Activity, IssueAction};
use crate::auto_merge::{Stopped, stop_waiting};
use crate::issues::{ARCHIVED, ensure_unarchived, insert_comment, insert_issue, touch};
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
    /// [`merge_bases`](Self::merge_bases)). `None` if there's none. If it's
    /// `head_commit` itself, the base branch has all of its commits.
    pub base_commit: Option<String>,
    /// The newest commit of the head. While it's open, that's announced
    /// when it changes; until then the head can be ahead of it.
    pub head_commit: Option<String>,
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

/// How merge bases are stored; see [`PullRequest::merge_bases`]. If there are
/// too many to be compared with, one more than that.
fn base_commit(bases: &[Oid]) -> Option<String> {
    let ids: Vec<String> = bases.iter().take(keel_git::MAX_MERGE_BASES + 1).map(Oid::to_string).collect();
    (!ids.is_empty()).then(|| ids.join(" "))
}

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

/// Updating the pull requests of a repository after pushes to it.
#[derive(Default)]
pub(crate) struct PullSync {
    /// One pass at a time.
    pass: tokio::sync::Mutex<()>,
    /// What was pushed since the last pass began.
    pushed: Mutex<Pushed>,
    /// Held from when a pull request is merged in git until that's written
    /// down, and by whoever finds that one was merged: it would be taken for
    /// a merge by somebody else. Whoever holds it waits for no other lock.
    pub(crate) merging: tokio::sync::Mutex<()>,
}

/// The branches that were pushed to.
#[derive(Debug, Default)]
struct Pushed {
    /// By name, with the pushes in their order. Without any if it can have
    /// moved unnoticed.
    branches: HashMap<String, Vec<Moved>>,
    /// It can have been any branch, by whom.
    any: Option<Option<i64>>,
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
        ensure_unarchived(&self.db, repo.id).await?;
        if let Some(why) = self.why_no_pull(repo, head_repo, head_ref, Some(author)).await? {
            return invalid(why);
        }
        let in_fork = repo.id != head_repo.id;
        if !in_fork && base_ref == head_ref {
            return invalid("Choose two different branches.");
        }
        let taken = |n: i64| format!("Pull request #{n} for these branches is already open.");
        if let Some(n) = self.open_pull_between(repo.id, base_ref, head_repo.id, head_ref).await? {
            return invalid(taken(n));
        }
        let paths = (self.config.repo_path(repo.id), self.config.repo_path(head_repo.id));
        let names = (base_ref.to_owned(), head_ref.to_owned());
        let tips = tokio::task::spawn_blocking(move || -> keel_git::Result<_> {
            let theirs = GitRepo::open(&paths.1)?;
            let both = if in_fork { GitRepo::open_with(&paths.0, &paths.1)? } else { GitRepo::open(&paths.0)? };
            let (Some(base), Some(head)) = (both.branch_tip(&names.0), theirs.branch_tip(&names.1)) else {
                return Ok(None);
            };
            Ok(Some((head, both.merge_bases(base, head)?)))
        });
        let Some((head, bases)) = tips.await.map_err(anyhow::Error::from)?? else {
            return invalid("Both branches must exist.");
        };
        if bases.is_empty() {
            return invalid(format!("{base_ref} and {head_ref} have no commit in common, so they can’t be merged."));
        }
        if bases == [head] {
            return invalid(format!("{base_ref} already contains all commits of {head_ref}."));
        }

        let copied = if in_fork {
            let _turn = self.fork_copies.turn_to_open(author.id).await?;
            match self.copy_from_fork(head_repo.id, repo.id, Some(author.id), head, None).await {
                Err(Error::Invalid(why)) => return invalid(format!("The commits of {head_ref} can’t be copied: {why}.")),
                copied => Some(copied?),
            }
        } else {
            None
        };
        let mut tx = self.write_tx().await?;
        // Another request for the same can have been faster.
        if let Some(n) = open_pull(&mut *tx, repo.id, base_ref, head_repo.id, head_ref).await? {
            return invalid(taken(n));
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
        if let Some((bytes, _)) = copied {
            self.count_copy(&mut *tx, issue_id, bytes).await?;
        }
        tx.commit().await?;

        // It's open now: what fails from here on is made up for by the next
        // push, or when somebody looks at it.
        if let Err(e) = self.git(repo.id, move |g| g.update_ref(&pull_ref(number), Some(head), None)).await {
            tracing::warn!(repo = repo.id, "keeping the commits of pull request #{number}: {e}");
        }
        if let Some((_, room)) = copied {
            room.stored();
            self.copied_into(repo.id);
        }
        let issue = self.issue(repo.id, number).await?.ok_or(Error::NotFound)?;
        self.record(Activity::Issue { issue_id: issue.id, actor: Some(author.id), action: IssueAction::Opened })
            .await;
        // A push that came meanwhile didn't know about it.
        let branch = head_ref.to_owned();
        if self.git(head_repo.id, move |g| Ok(g.branch_tip(&branch))).await? != Some(head) {
            self.sync_branch_soon(head_repo.id, head_ref.to_owned());
        }
        Ok(issue)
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

    /// The pull requests among `issues`, by issue id.
    pub(crate) async fn pulls_of(&self, issues: &[i64]) -> Result<HashMap<i64, PullRequest>> {
        let pulls: Vec<PullRequest> = sqlx::query_as(
            "SELECT p.issue_id, p.base_ref, p.head_ref, p.head_repo_id,
                hu.username || '/' || hr.name AS head_repo,
                p.base_commit, p.head_commit, p.merge_commit, u.username AS merged_by, p.merged_at,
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
    async fn mark_merged(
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
            "UPDATE pull_requests SET base_commit = COALESCE(?2, base_commit), head_commit = ?3,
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

    /// [`sync_branches`](Self::sync_branches) for one, in the background.
    /// Nobody pushed to it just now, but it can have moved unnoticed.
    pub(crate) fn sync_branch_soon(&self, repo_id: i64, branch: String) {
        self.sync_soon(repo_id, move |pushed| {
            pushed.branches.entry(branch).or_default();
        });
    }

    /// [`sync_branch_soon`](Self::sync_branch_soon) for all of them.
    pub(crate) fn sync_pulls_soon(&self, repo_id: i64) {
        self.sync_soon(repo_id, |pushed| {
            pushed.any.get_or_insert(None);
        });
    }

    fn sync_soon(&self, repo_id: i64, add: impl FnOnce(&mut Pushed) + Send + 'static) {
        let core = self.clone();
        self.follow_up(async move { core.sync_logged(repo_id, add).await });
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
        let open: Vec<(i64, i64)> = sqlx::query_as(
            "SELECT i.repo_id, i.number FROM issues i
             JOIN pull_requests p ON p.issue_id = i.id
             JOIN repositories r ON r.id = i.repo_id
             WHERE i.state = 'open' AND i.repo_id = ?1 AND r.archived_at IS NULL
               AND (?2 IS NULL OR p.base_ref IN (SELECT value FROM json_each(?2))
                    OR (p.head_repo_id = ?1 AND p.head_ref IN (SELECT value FROM json_each(?2))))
             UNION
             SELECT i.repo_id, i.number FROM issues i
             JOIN pull_requests p ON p.issue_id = i.id
             JOIN repositories r ON r.id = i.repo_id
             WHERE i.state = 'open' AND p.head_repo_id = ?1 AND r.archived_at IS NULL
               AND (?2 IS NULL OR p.head_ref IN (SELECT value FROM json_each(?2)))",
        )
        .bind(repo_id)
        .bind(branches)
        .fetch_all(&self.db)
        .await?;
        for &(base_repo, number) in &open {
            // One that can't be read doesn't keep the others from it.
            if let Err(e) = self.sync_pull(base_repo, number, repo_id, &pushed).await {
                tracing::warn!(repo = base_repo, "updating pull request #{number} failed: {e}");
            }
        }
        // New commits may have been what auto-merge waited for (a stale
        // review dismissed, conflicts resolved).
        let bases: HashSet<i64> = open.into_iter().map(|(repo, _)| repo).collect();
        for repo in bases {
            self.auto_merge_soon(repo);
        }
        Ok(())
    }

    /// Brings an open pull request up to date after a push to `pushed_to`
    /// (the repository it's for, or the fork its head is in): has the new
    /// commits copied from the fork, announces them, and marks it merged if
    /// the base branch got them (outside keel, e.g. with `git push`).
    async fn sync_pull(&self, repo_id: i64, number: i64, pushed_to: i64, pushed: &Pushed) -> Result<()> {
        let Some(issue) = self.issue(repo_id, number).await?.filter(Issue::is_open) else { return Ok(()) };
        let Some(pull) = self.pull(issue.id).await? else { return Ok(()) };
        // A push to the base needn't wait for what a fork has.
        let tips = if pushed_to == repo_id {
            self.known_tips(&issue, &pull).await?
        } else {
            self.pull_tips_by(&issue, &pull, None).await?
        };
        let kept = self.git(repo_id, move |g| Ok(g.ref_tip(&pull_ref(number)))).await?;
        // If its branch was deleted, those it had can still be merged.
        let bases = match (tips.base, tips.head.or(kept)) {
            (Some(base), Some(head)) => Some((head, self.git(repo_id, move |g| g.merge_bases(base, head)).await?)),
            _ => None,
        };
        if let Some(head) = tips.head {
            if kept != Some(head)
                && let Err(e) = self.git(repo_id, move |g| g.update_ref(&pull_ref(number), Some(head), None)).await
            {
                tracing::warn!(repo = repo_id, "keeping the commits of pull request #{number}: {e}");
            }
            // The base's branch can have the same name as the fork's.
            let pusher = if pull.head_repo_id == Some(pushed_to) { pushed.by(&pull.head_ref) } else { None };
            self.record_head(&issue, &pull, kept, head, bases.as_ref().map(|(_, b)| b.as_slice()), pusher).await?;
        }
        let Some((head, bases)) = bases else { return Ok(()) };
        if bases == [head] {
            // Somebody may be merging it here at the moment.
            let sync = self.pull_sync.of(repo_id);
            let _turn = sync.merging.lock().await;
            let Some(issue) = self.issue(repo_id, number).await?.filter(Issue::is_open) else { return Ok(()) };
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
                return self.mark_merged(&issue, push.map_or(unknown, |p| p.by), &before, head, None).await;
            }
        }
        self.record_bases(&issue, &pull, &bases).await
    }

    async fn record_bases(&self, issue: &Issue, pull: &PullRequest, bases: &[Oid]) -> Result<()> {
        let bases = base_commit(bases);
        if bases != pull.base_commit {
            sqlx::query("UPDATE pull_requests SET base_commit = ?2 WHERE issue_id = ?1 AND merged_at IS NULL")
                .bind(issue.id)
                .bind(bases)
                .execute(&self.db)
                .await?;
        }
        Ok(())
    }

    /// Records that the head of an open pull request is at `head` now, by
    /// `pusher`, and `bases` with it if the base branch exists: see
    /// [`PullRequest::was_merged`]. If it was elsewhere before, that is
    /// announced: once, however many notice it at the same time, as only one
    /// of them can change what was recorded. New commits turn auto-merge
    /// off.
    async fn record_head(
        &self,
        issue: &Issue,
        pull: &PullRequest,
        kept: Option<Oid>,
        head: Oid,
        bases: Option<&[Oid]>,
        pusher: Option<i64>,
    ) -> Result<()> {
        let new = head.to_string();
        let unexpected = pull.auto_merge_by.is_some() && pull.auto_merge_head.as_ref() != Some(&new);
        if pull.head_commit.as_ref() == Some(&new) && !unexpected {
            return Ok(());
        }
        // Before 0.28 only the ref said where it was.
        let before = pull.head_commit.as_deref().and_then(|c| Oid::from_str(c).ok()).or(kept);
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
             WHERE issue_id = ?1 AND head_commit IS ?3 AND head_commit IS NOT ?2 AND merged_at IS NULL",
        )
        .bind(issue.id)
        .bind(&new)
        .bind(&pull.head_commit)
        .bind(bases.is_some())
        .bind(bases.and_then(base_commit))
        .execute(&mut *tx)
        .await?;
        let kind = kind.filter(|_| recorded.rows_affected() == 1);
        if let Some(kind) = kind {
            insert_push(&mut tx, issue.id, pusher, kind, &new).await?;
        }
        let stopped = match unexpected {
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
        Ok(())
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
    /// The commit it has to be at, if given.
    pub head: Option<&'a str>,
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
    /// branch (see [`head_to_delete`](Self::head_to_delete)). When
    /// `expected_head` is given, rejects with Conflict if new commits were
    /// pushed meanwhile. Returns the merge commit, or where the base branch
    /// is if it had all of it already.
    pub async fn merge_pull(
        &self,
        repo: &Repo,
        issue: &Issue,
        user: &User,
        style: MergeStyle,
        delete_branch: bool,
        expected_head: Option<&str>,
    ) -> Result<Oid> {
        self.merge_as(repo, issue, user, Merging { style, delete_branch, head: expected_head, auto: false }).await
    }

    pub(crate) async fn merge_as(&self, repo: &Repo, issue: &Issue, user: &User, how: Merging<'_>) -> Result<Oid> {
        if self.access(repo, Some(user)).await? < Access::Write {
            return invalid("Only people with write access can merge.");
        }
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
            return invalid("A branch is missing.");
        };
        if how.head.is_some_and(|expected| expected != head.to_string()) {
            return conflict(NEW_COMMITS);
        }
        let merged = {
            let sync = self.pull_sync.of(repo.id);
            let Ok(_turn) = tokio::time::timeout(MERGE_WAITS, sync.merging.lock()).await else {
                return Err(Error::Busy("Other pull requests are being merged here. Try again in a minute.".into()));
            };
            self.merge_now(repo, issue.number, user, &how, head).await?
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
        let issue = self.issue(repo.id, number).await?.ok_or(Error::NotFound)?;
        ensure_open(&issue)?;
        let pull = self.pull(issue.id).await?.ok_or(Error::NotFound)?;
        let waits = |pull: &PullRequest| {
            pull.auto_merge_by.as_ref() == Some(&user.username) && crate::parse_style(&pull.auto_merge_style) == Some(style)
        };
        if how.auto && !waits(&pull) {
            return Err(Error::Busy("Auto-merge was turned off or changed at this moment.".into()));
        }
        if pull.is_draft {
            return invalid("This pull request is still a draft.");
        }
        let tips = self.known_tips(&issue, &pull).await?;
        let Some(base) = tips.base else {
            return invalid("A branch is missing.");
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
        // First, so that nothing that goes wrong can leave the branch with
        // commits whose large files the repository can't read.
        let (linked, room) = match pull.head_repo_id {
            Some(fork) if fork != repo.id => self.take_over(fork, repo, &issue, base, head).await.map(|(l, r)| (l, Some(r)))?,
            _ => (Vec::new(), None),
        };
        let base_ref = pull.base_ref.clone();
        let (name, email, signer) = (user.username.clone(), self.commit_email(user), self.signer());
        let merged = self
            .git(repo.id, move |g| {
                let who = Identity::new(&name, &email).signed_by(&*signer).for_author(author.as_deref());
                Ok(match g.merge(&base_ref, base, head, style, &message, &who) {
                    Err(keel_git::Error::Rebase(why)) => invalid(format!("Couldn’t rebase: {why}. Merge or squash it instead.")),
                    // E.g. a `.gitmodules` git would refuse in a push.
                    Err(keel_git::Error::Refused(why)) => invalid(format!("Can't merge: {why}.")),
                    Err(keel_git::Error::Conflicts) => {
                        conflict(format!("There are conflicts with {base_ref}, which have to be resolved first."))
                    }
                    Err(keel_git::Error::Moved) => {
                        conflict(format!("Somebody pushed to {base_ref} at the same moment. Reload and try again."))
                    }
                    merged => merged.map_err(Error::from),
                })
            })
            .await
            .flatten();
        let tip = match merged {
            Ok(tip) => tip,
            Err(e) => {
                self.unlink_lfs(repo.id, &linked).await?;
                return Err(e);
            }
        };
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
    /// `head` that `base` doesn't have: lets the repository read the large
    /// files they point to, and makes sure that its owner has room for all of
    /// it, as it counts towards their storage from then on. Returns the ids
    /// of the large files that the repository didn't have, and that room.
    async fn take_over(&self, fork: i64, repo: &Repo, issue: &Issue, base: Oid, head: Oid) -> Result<(Vec<String>, Reservation)> {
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
        let mut tx = self.write_tx().await?;
        let linked = crate::lfs::link_from(&mut tx, fork, repo.id, &files).await?;
        tx.commit().await?;
        Ok((linked, room))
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

    async fn with_branches(names: &[&str]) -> (Core, tempfile::TempDir, Work, User, Repo) {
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

    async fn pull_head(core: &Core, repo: &Repo, number: i64) -> Option<Oid> {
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
        // If it can't be merged, it can't read them either.
        work.git(&["checkout", "-q", "main"]);
        work.commit("a", "another");
        work.push(&core, &repo, "main");
        let e = core.merge_pull(&repo, &issue, &ada, MergeStyle::Merge, false, None).await.unwrap_err();
        assert!(matches!(e, Error::Conflict(_)), "{e:?}");
        assert_eq!(readable().await, [false, false, false]);
        // The older version can be checked out from the history, so it's
        // needed as well.
        work.git(&["checkout", "-q", "big"]);
        work.git(&["merge", "-q", "-s", "ours", "main"]);
        work.push(&core, &fork, "big");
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
        let err = core.merge_pull(&repo, &issue, &ada, MergeStyle::Merge, false, Some(&stale)).await.unwrap_err();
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
        assert!(core.create_pull(&repo, &ada, "Nope", "", "main", &repo, "nope", false).await.is_err());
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
        core.enable_auto_merge(&repo, &issue, &ada, MergeStyle::Merge, false, Some(&head1)).await.unwrap();
        assert_eq!(core.pull(issue.id).await.unwrap().unwrap().auto_merge_head.as_deref(), Some(head1.as_str()));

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
}
