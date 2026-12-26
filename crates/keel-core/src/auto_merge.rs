//! Draft pull requests, and merging automatically once nothing blocks it.

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use keel_git::MergeStyle;

use crate::activity::{Activity, IssueAction};
use crate::issues::insert_comment;
use crate::pulls::{Merging, NO_BRANCH, PullRequest, Seen, ensure_open, other_base};
use crate::{Access, Core, Error, Issue, Repo, Result, User, conflict, invalid};

/// Merging the pull requests of a repository automatically.
#[derive(Default)]
pub(crate) struct AutoMerge {
    /// One pass at a time.
    pass: tokio::sync::Mutex<()>,
    /// A pass is wanted that hasn't begun yet.
    wanted: AtomicBool,
}

/// How often all pull requests with auto-merge on are looked at, for what
/// nothing else notices.
const LOOK_AGAIN: Duration = Duration::from_secs(300);

/// Auto-merge that was on until somebody, or keel, turned it off.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Stopped {
    /// Who had turned it on.
    pub by: i64,
    /// Why, in a sentence or two. Empty if somebody just turned it off.
    pub why: String,
}

impl Stopped {
    pub(crate) const NEW_COMMITS: &str = "New commits were pushed.";
}

pub fn style_name(style: MergeStyle) -> &'static str {
    match style {
        MergeStyle::Merge => "merge",
        MergeStyle::Squash => "squash",
        MergeStyle::Rebase => "rebase",
    }
}

/// The opposite of [`style_name`].
pub fn parse_style(name: &str) -> Option<MergeStyle> {
    [MergeStyle::Merge, MergeStyle::Squash, MergeStyle::Rebase].into_iter().find(|s| style_name(*s) == name)
}

impl Core {
    /// Marks an open pull request as a draft, or ready for review. Its
    /// author and people with write access may. Turning it into a draft
    /// also turns auto-merge off. So does the other way, in case it was
    /// turned on at the same moment as that.
    pub async fn set_draft(&self, repo: &Repo, issue: &Issue, user: &User, draft: bool) -> Result<()> {
        if !issue.is_pull {
            return Err(Error::NotFound);
        }
        self.ensure_author_or_writer(repo, issue, user).await?;
        ensure_open(issue)?;
        let mut tx = self.write_tx().await?;
        let changed = sqlx::query("UPDATE pull_requests SET is_draft = ?2 WHERE issue_id = ?1 AND is_draft != ?2")
            .bind(issue.id)
            .bind(draft)
            .execute(&mut *tx)
            .await?;
        if changed.rows_affected() == 0 {
            return Ok(());
        }
        let kind = if draft { "converted_to_draft" } else { "ready_for_review" };
        insert_comment(&mut tx, issue.id, Some(user.id), kind, "").await?;
        let stopped = stop_waiting(&mut tx, issue.id, Some(user.id), "").await?;
        tx.commit().await?;
        let action = if draft { IssueAction::ConvertedToDraft } else { IssueAction::ReadyForReview };
        self.record(Activity::Issue { issue_id: issue.id, actor: Some(user.id), action }).await;
        if let Some(stopped) = stopped {
            let action = IssueAction::AutoMergeDisabled(stopped);
            self.record(Activity::Issue { issue_id: issue.id, actor: Some(user.id), action }).await;
        }
        Ok(())
    }

    /// Turns auto-merge on for an open pull request: once its base
    /// branch's rules are met it is merged as `user` (who needs write
    /// access), triggered right away in the background if already ready.
    /// Rejects with Conflict if it isn't as they have `seen` it any more.
    pub async fn enable_auto_merge(
        &self,
        repo: &Repo,
        issue: &Issue,
        user: &User,
        style: MergeStyle,
        delete_branch: bool,
        seen: impl Into<Seen<'_>>,
    ) -> Result<()> {
        let seen = seen.into();
        self.ensure_may_merge(repo, user).await?;
        ensure_open(issue)?;
        if self.is_mirror(repo.id).await? {
            return invalid("This repository is a mirror and can't be changed here.");
        }
        let pull = self.pull(issue.id).await?.ok_or(Error::NotFound)?;
        if seen.base.is_some_and(|base| base != pull.base_ref) {
            return conflict(other_base(&pull.base_ref));
        }
        if pull.is_draft {
            return invalid("Drafts can't be merged automatically; mark it ready for review first.");
        }
        let tips = self.pull_tips(issue, &pull).await?;
        if let Some(behind) = &tips.behind {
            return conflict(behind.message());
        }
        let (Some(_), Some(head)) = (tips.base, tips.head) else {
            return invalid(NO_BRANCH);
        };
        let head_str = head.to_string();
        if let Some(expected) = seen.head
            && expected != head_str
        {
            return conflict("New commits were pushed to this pull request. Reload and try again.");
        }
        let mut tx = self.write_tx().await?;
        let was_on = pull.auto_merge_by.is_some();
        // Not if it was closed, became a draft or got another base branch
        // meanwhile, which would have turned it off.
        let done = sqlx::query(
            "UPDATE pull_requests
             SET auto_merge_by = ?2, auto_merge_style = ?3, auto_merge_delete = ?4, auto_merge_head = ?5
             WHERE issue_id = ?1 AND NOT is_draft AND base_ref = ?6
               AND EXISTS (SELECT 1 FROM issues i WHERE i.id = issue_id AND i.state = 'open')",
        )
        .bind(issue.id)
        .bind(user.id)
        .bind(style_name(style))
        .bind(delete_branch)
        .bind(&head_str)
        .bind(&pull.base_ref)
        .execute(&mut *tx)
        .await?;
        if done.rows_affected() == 0 {
            return conflict("Somebody closed this pull request, made it a draft, or changed its base branch. Reload and try again.");
        }
        if !was_on {
            insert_comment(&mut tx, issue.id, Some(user.id), "auto_merge_enabled", "").await?;
        }
        tx.commit().await?;
        if !was_on {
            let action = IssueAction::AutoMergeEnabled;
            self.record(Activity::Issue { issue_id: issue.id, actor: Some(user.id), action }).await;
        }
        self.auto_merge_soon(repo.id);
        Ok(())
    }

    /// Turns auto-merge off, as `user` (the author, who turned it on, or
    /// someone with write access).
    pub async fn disable_auto_merge(&self, repo: &Repo, issue: &Issue, user: &User) -> Result<()> {
        let pull = self.pull(issue.id).await?.ok_or(Error::NotFound)?;
        let Some(by) = &pull.auto_merge_by else { return Ok(()) };
        if !issue.is_author(user) && by != &user.username && self.access(repo, Some(user)).await? < Access::Write {
            return invalid("Only the author and people with write access can do that.");
        }
        self.stop_auto_merge(issue, Some(user.id), "", None).await
    }

    /// Turns it off as `actor`, or as keel because of `why`; with `seen`,
    /// only if it's still on as it was then ([`still_waits`]).
    async fn stop_auto_merge(&self, issue: &Issue, actor: Option<i64>, why: &str, seen: Option<&PullRequest>) -> Result<()> {
        let mut tx = self.write_tx().await?;
        if let Some(seen) = seen
            && !still_waits(&mut tx, seen).await?
        {
            return Ok(());
        }
        if let Some(stopped) = stop_waiting(&mut tx, issue.id, actor, why).await? {
            tx.commit().await?;
            let action = IssueAction::AutoMergeDisabled(stopped);
            self.record(Activity::Issue { issue_id: issue.id, actor, action }).await;
        }
        Ok(())
    }

    /// Checks the auto-merge pull requests into `repo_id` again soon, in
    /// the background. However often it's asked meanwhile, that's once.
    pub(crate) fn auto_merge_soon(&self, repo_id: i64) {
        let merging = self.auto_merge.of(repo_id);
        if merging.wanted.swap(true, Ordering::SeqCst) {
            return;
        }
        let core = self.clone();
        self.follow_up(async move {
            let _pass = merging.pass.lock().await;
            // From now on, what changes may come too late for this pass.
            merging.wanted.store(false, Ordering::SeqCst);
            if let Err(e) = core.auto_merge_pass(repo_id).await {
                tracing::warn!(repo = repo_id, "auto-merge failed: {e}");
            }
        });
    }

    /// [`auto_merge_soon`](Self::auto_merge_soon) for all repositories of
    /// `owner` with such pull requests, or of everybody: when what decides
    /// about merging changed for all of them, say who counts as a reviewer.
    pub(crate) fn auto_merge_soon_in(&self, owner: Option<i64>) {
        let core = self.clone();
        self.follow_up(async move {
            let waiting: std::result::Result<Vec<(i64,)>, _> = sqlx::query_as(
                "SELECT DISTINCT i.repo_id FROM pull_requests p JOIN issues i ON i.id = p.issue_id
                 JOIN repositories r ON r.id = i.repo_id
                 WHERE p.auto_merge_by IS NOT NULL AND i.state = 'open' AND (?1 IS NULL OR r.owner_id = ?1)",
            )
            .bind(owner)
            .fetch_all(&core.db)
            .await;
            match waiting {
                Ok(repos) => repos.into_iter().for_each(|(repo,)| core.auto_merge_soon(repo)),
                Err(e) => tracing::warn!("looking for pull requests to merge automatically: {e}"),
            }
        });
    }

    /// Looks at all pull requests with auto-merge on every few minutes, in
    /// the background. What they wait for has them merged at once; this is
    /// for what doesn't, and for what went wrong then.
    pub(crate) fn auto_merge_regularly(&self) {
        let core = self.clone();
        tokio::spawn(async move {
            let mut interval = tokio::time::interval_at(tokio::time::Instant::now() + LOOK_AGAIN, LOOK_AGAIN);
            loop {
                interval.tick().await;
                core.auto_merge_soon_in(None);
            }
        });
    }

    /// Merges the pull requests into `repo_id` with auto-merge on whose
    /// base branch's rules are now met. Those that still wait (on checks,
    /// reviews or conflicts) stay as they are. Auto-merge turns off if
    /// whoever turned it on can't merge any more, if the head changed, or
    /// if merging is refused although nothing is left to wait for.
    pub async fn run_auto_merge(&self, repo_id: i64) -> Result<()> {
        let merging = self.auto_merge.of(repo_id);
        let _pass = merging.pass.lock().await;
        self.auto_merge_pass(repo_id).await
    }

    async fn auto_merge_pass(&self, repo_id: i64) -> Result<()> {
        let waiting: Vec<(i64, i64)> = sqlx::query_as(
            "SELECT i.number, p.auto_merge_by FROM pull_requests p JOIN issues i ON i.id = p.issue_id
             WHERE i.repo_id = ?1 AND i.state = 'open' AND p.auto_merge_by IS NOT NULL AND NOT p.is_draft
             ORDER BY i.number",
        )
        .bind(repo_id)
        .fetch_all(&self.db)
        .await?;
        for (number, by) in waiting {
            // One that fails doesn't keep the others from it.
            if let Err(e) = self.try_auto_merge(repo_id, number, by).await {
                tracing::warn!(repo = repo_id, "merging pull request #{number} automatically failed: {e}");
            }
        }
        Ok(())
    }

    /// Merges pull request `number` as the user `by`, who turned auto-merge
    /// on, if nothing speaks against it any more.
    async fn try_auto_merge(&self, repo_id: i64, number: i64, by: i64) -> Result<()> {
        // In an archived one it waits until that's over.
        let Some(repo) = self.repo_by_id(repo_id).await?.filter(|repo| !repo.is_archived()) else { return Ok(()) };
        let Some(issue) = self.issue(repo_id, number).await? else { return Ok(()) };
        let Some(user) = self.user_by_id(by).await? else { return Ok(()) };
        let Some(pull) = self.pull(issue.id).await? else { return Ok(()) };
        // It was turned off meanwhile, or on by somebody else. If that
        // happens from here on, what this finds out isn't about it.
        if pull.auto_merge_by.as_ref() != Some(&user.username) {
            return Ok(());
        }
        let stop = async |why: &str| self.stop_auto_merge(&issue, None, why, Some(&pull)).await;
        if user.disabled || self.access(&repo, Some(&user)).await? < Access::Write {
            return stop(&format!("{} can’t merge here any more.", user.username)).await;
        }
        let tips = self.pull_tips(&issue, &pull).await?;
        // With newer commits than were copied, it's stopped once those are.
        let (Some(base), Some(head), None) = (tips.base, tips.head, &tips.behind) else { return Ok(()) };
        let head_str = head.to_string();
        if pull.auto_merge_head.as_ref() != Some(&head_str) {
            return stop(Stopped::NEW_COMMITS).await;
        }
        if self.unmergeable.contains_key(&(base, head))
            || self.merge_check(&repo, &issue, &pull, Some(&head_str)).await?.blocked().is_some()
        {
            return Ok(());
        }
        let style = parse_style(&pull.auto_merge_style).unwrap_or(MergeStyle::Merge);
        let seen = Seen { head: Some(&head_str), base: Some(&pull.base_ref) };
        let how = Merging { style, delete_branch: pull.auto_merge_delete, seen, auto: true };
        match self.merge_as(&repo, &issue, &user, how).await {
            Ok(_) => tracing::info!("auto-merged {}/{}#{number}", repo.owner, repo.name),
            Err(Error::Invalid(why)) => {
                tracing::debug!("{}/{}#{number} not auto-merged: {why}", repo.owner, repo.name);
                // If the rules changed at this moment, it goes on waiting.
                // Otherwise that wouldn't help.
                let open = self.issue(repo_id, number).await?.is_some_and(|i| i.is_open());
                if open && self.merge_check(&repo, &issue, &pull, Some(&head_str)).await?.blocked().is_none() {
                    return stop(&why).await;
                }
            }
            // Conflicts, or the branches moved meanwhile: a push tries
            // again, but not every check and review until then.
            Err(Error::Conflict(why)) => {
                tracing::debug!("{}/{}#{number} not auto-merged: {why}", repo.owner, repo.name);
                self.unmergeable.insert((base, head), ());
            }
            Err(Error::Busy(why)) => tracing::debug!("{}/{}#{number} not auto-merged yet: {why}", repo.owner, repo.name),
            Err(e) => return Err(e),
        }
        Ok(())
    }
}

/// Turns auto-merge off without a word. Returns who had turned it on, if it
/// was.
pub(crate) async fn clear_auto_merge(conn: &mut sqlx::SqliteConnection, issue_id: i64) -> Result<Option<i64>> {
    let on: Option<(i64,)> =
        sqlx::query_as("SELECT auto_merge_by FROM pull_requests WHERE issue_id = ?1 AND auto_merge_by IS NOT NULL")
            .bind(issue_id)
            .fetch_optional(&mut *conn)
            .await?;
    if on.is_some() {
        sqlx::query("UPDATE pull_requests SET auto_merge_by = NULL, auto_merge_head = NULL WHERE issue_id = ?1")
            .bind(issue_id)
            .execute(conn)
            .await?;
    }
    Ok(on.map(|(by,)| by))
}

/// Whether auto-merge is still on as it was in `pull`: turned on by the same
/// person for the same commits, to merge the same way into the same branch.
/// Somebody may have turned it off and on again since.
pub(crate) async fn still_waits(conn: &mut sqlx::SqliteConnection, pull: &PullRequest) -> Result<bool> {
    let (same,): (bool,) = sqlx::query_as(
        "SELECT EXISTS (SELECT 1 FROM pull_requests p JOIN users u ON u.id = p.auto_merge_by
         WHERE p.issue_id = ?1 AND u.username = ?2 AND p.auto_merge_style = ?3 AND p.auto_merge_head IS ?4
           AND p.base_ref = ?5)",
    )
    .bind(pull.issue_id)
    .bind(&pull.auto_merge_by)
    .bind(&pull.auto_merge_style)
    .bind(&pull.auto_merge_head)
    .bind(&pull.base_ref)
    .fetch_one(conn)
    .await?;
    Ok(same)
}

/// Turns auto-merge off as `actor`, or as keel because of `why`, and says so
/// in the timeline. `None` if it wasn't on.
pub(crate) async fn stop_waiting(
    conn: &mut sqlx::SqliteConnection,
    issue_id: i64,
    actor: Option<i64>,
    why: &str,
) -> Result<Option<Stopped>> {
    let Some(by) = clear_auto_merge(conn, issue_id).await? else { return Ok(None) };
    insert_comment(conn, issue_id, actor, "auto_merge_disabled", why).await?;
    Ok(Some(Stopped { by, why: why.to_owned() }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    #[tokio::test]
    async fn drafts_and_auto_merge() {
        let (core, _dir) = Core::for_tests().await;
        let ada = core.register("ada", "ada@example.com", "password1").await.unwrap();
        let bob = core.register("bob", "bob@example.com", "password1").await.unwrap();
        let repo = core.create_repo(&ada, "engine", "", false).await.unwrap();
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
        git(&["init", "-q", "-b", "main"]);
        std::fs::write(work.path().join("a"), "1").unwrap();
        git(&["add", "-A"]);
        git(&["commit", "-qm", "base"]);
        git(&["checkout", "-qb", "feature"]);
        std::fs::write(work.path().join("b"), "1").unwrap();
        git(&["add", "-A"]);
        git(&["commit", "-qm", "feature"]);
        git(&["push", "-q", core.repo_path(&repo).to_str().unwrap(), "main", "feature"]);

        let issue = core.create_pull(&repo, &ada, "Add b", "", "main", &repo, "feature", true).await.unwrap();
        assert!(issue.is_draft);
        let err = core.merge_pull(&repo, &issue, &ada, MergeStyle::Merge, false, None).await.unwrap_err();
        assert!(err.to_string().contains("draft"), "{err}");
        assert!(core.enable_auto_merge(&repo, &issue, &ada, MergeStyle::Squash, true, None).await.is_err(), "drafts can't");
        assert!(core.set_draft(&repo, &issue, &bob, false).await.is_err(), "bob is neither author nor writer");
        core.set_draft(&repo, &issue, &ada, false).await.unwrap();
        let issue = core.issue(repo.id, 1).await.unwrap().unwrap();
        assert!(!issue.is_draft);

        // A rule needs a check to pass; auto-merge waits for it.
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
        assert!(core.enable_auto_merge(&repo, &issue, &bob, MergeStyle::Squash, true, None).await.is_err(), "bob can't merge");
        core.enable_auto_merge(&repo, &issue, &ada, MergeStyle::Squash, true, None).await.unwrap();
        let pull = core.pull(issue.id).await.unwrap().unwrap();
        assert_eq!((pull.auto_merge_by.as_deref(), pull.auto_merge_style.as_str()), (Some("ada"), "squash"));
        assert_eq!(core.issue(repo.id, 1).await.unwrap().unwrap().state, "open");

        // Converting to a draft turns it off; turning it on again works.
        core.set_draft(&repo, &issue, &ada, true).await.unwrap();
        assert_eq!(core.pull(issue.id).await.unwrap().unwrap().auto_merge_by, None);
        core.set_draft(&repo, &issue, &ada, false).await.unwrap();
        core.enable_auto_merge(&repo, &issue, &ada, MergeStyle::Squash, true, None).await.unwrap();

        let head = core.git(repo.id, |g| Ok(g.branch_tip("feature"))).await.unwrap().unwrap().to_string();
        core.set_status(&repo, &bob, &head, "pending", "ci", "", "").await.unwrap();
        core.run_auto_merge(repo.id).await.unwrap();
        assert_eq!(core.issue(repo.id, 1).await.unwrap().unwrap().state, "open", "still pending");
        core.set_status(&repo, &bob, &head, "success", "ci", "", "").await.unwrap();
        core.run_auto_merge(repo.id).await.unwrap();
        let merged = core.issue(repo.id, 1).await.unwrap().unwrap();
        assert_eq!(merged.state, "merged");
        let pull = core.pull(issue.id).await.unwrap().unwrap();
        assert_eq!(pull.merged_by.as_deref(), Some("ada"), "merged as whoever turned it on");
        assert_eq!(core.git(repo.id, |g| Ok(g.branch_tip("feature"))).await.unwrap(), None, "branch deleted");
        let kinds: Vec<String> = core.comments(issue.id).await.unwrap().into_iter().map(|c| c.kind).collect();
        assert_eq!(
            kinds,
            [
                "ready_for_review",
                "auto_merge_enabled",
                "converted_to_draft",
                "auto_merge_disabled",
                "ready_for_review",
                "auto_merge_enabled",
                "merged"
            ]
        );
    }

    use crate::pulls::tests::Work;

    fn rule(approvals: i64, checks: &str) -> crate::BranchRule {
        crate::BranchRule {
            id: 0,
            pattern: "main".into(),
            require_pull: false,
            required_approvals: approvals,
            dismiss_stale: false,
            allow_force_push: false,
            required_checks: checks.into(),
            require_signed: false,
        }
    }

    /// Opens a pull request of `branch`, which gets a file of that name.
    async fn open(core: &Core, work: &Work, repo: &Repo, by: &User, branch: &str) -> Issue {
        work.branch(branch, "main");
        work.commit(branch, "1");
        work.push(core, repo, branch);
        core.create_pull(repo, by, branch, "", "main", repo, branch, false).await.unwrap()
    }

    async fn state(core: &Core, issue: &Issue) -> (String, Option<String>) {
        core.finish().await;
        let state = core.issue(issue.repo_id, issue.number).await.unwrap().unwrap().state;
        (state, core.pull(issue.id).await.unwrap().unwrap().auto_merge_by)
    }

    /// What was found out about it doesn't turn it off if somebody turned it
    /// off and on again since.
    #[tokio::test]
    async fn on_again_meanwhile() {
        let (core, _dir) = Core::for_tests().await;
        let ada = core.register("ada", "ada@example.com", "password1").await.unwrap();
        let repo = core.create_repo(&ada, "engine", "", false).await.unwrap();
        let work = Work::new();
        work.push(&core, &repo, "main");
        core.save_branch_rule(repo.id, &rule(0, "ci")).await.unwrap();
        let issue = open(&core, &work, &repo, &ada, "b").await;
        let seen = async || core.pull(issue.id).await.unwrap().unwrap();
        let off = seen().await;
        core.enable_auto_merge(&repo, &issue, &ada, MergeStyle::Merge, false, None).await.unwrap();
        let merging = seen().await;
        core.disable_auto_merge(&repo, &issue, &ada).await.unwrap();
        core.enable_auto_merge(&repo, &issue, &ada, MergeStyle::Squash, false, None).await.unwrap();
        let squashing = seen().await;
        for before in [off, merging] {
            core.stop_auto_merge(&issue, None, "It can't.", Some(&before)).await.unwrap();
            assert_eq!(state(&core, &issue).await.1.as_deref(), Some("ada"), "{before:?}");
        }
        core.stop_auto_merge(&issue, None, "It can't.", Some(&squashing)).await.unwrap();
        assert_eq!(state(&core, &issue).await.1, None);
    }

    #[tokio::test]
    async fn says_why_it_stopped() {
        let (core, _dir) = Core::for_tests().await;
        let ada = core.register("ada", "ada@example.com", "password1").await.unwrap();
        let bob = core.register("bob", "bob@example.com", "password1").await.unwrap();
        let repo = core.create_repo(&ada, "engine", "", false).await.unwrap();
        core.set_collaborator(&repo, "bob", Access::Write).await.unwrap();
        core.save_branch_rule(repo.id, &rule(0, "ci")).await.unwrap();
        let work = Work::new();
        work.push(&core, &repo, "main");
        let issue = open(&core, &work, &repo, &ada, "topic").await;
        let enable = async |user, style| {
            core.enable_auto_merge(&repo, &issue, user, style, false, None).await.unwrap();
            core.finish().await;
        };
        let last = async || {
            let last = core.comments(issue.id).await.unwrap().pop().unwrap();
            (last.kind, last.author, last.body)
        };
        let stopped = |why: &str| ("auto_merge_disabled".to_owned(), None, why.to_owned());
        let told = async || {
            let all = core.notifications(bob.id, true, 0, 10).await.unwrap();
            core.mark_all_read(bob.id).await.unwrap();
            all.into_iter().map(|n| (n.activity, n.actor, n.reason)).collect::<Vec<_>>()
        };

        // New commits.
        enable(&bob, MergeStyle::Merge).await;
        told().await;
        work.commit("topic", "2");
        work.push(&core, &repo, "topic");
        core.sync_pulls(repo.id, Some(ada.id)).await.unwrap();
        assert_eq!(state(&core, &issue).await, ("open".into(), None));
        assert_eq!(last().await, stopped("New commits were pushed."));
        let off = |activity: &str, by: Option<&str>| (activity.to_owned(), by.map(str::to_owned), "auto_merge".to_owned());
        assert_eq!(told().await, [off("Auto-merge was turned off", None)]);

        // Somebody else, and whoever turned it on.
        enable(&bob, MergeStyle::Merge).await;
        core.disable_auto_merge(&repo, &issue, &ada).await.unwrap();
        assert_eq!(last().await, ("auto_merge_disabled".into(), Some("ada".into()), String::new()));
        assert_eq!(told().await, [off("turned off auto-merge", Some("ada"))]);
        enable(&bob, MergeStyle::Merge).await;
        core.disable_auto_merge(&repo, &issue, &bob).await.unwrap();
        assert!(told().await.is_empty());

        // They can't merge any more: that's noticed at once.
        enable(&bob, MergeStyle::Merge).await;
        core.set_collaborator(&repo, "bob", Access::Read).await.unwrap();
        assert_eq!(state(&core, &issue).await, ("open".into(), None));
        assert_eq!(last().await, stopped("bob can’t merge here any more."));
        assert_eq!(told().await, [off("Auto-merge was turned off", None)]);

        // With everything green, but in a way that can't work.
        work.git(&["checkout", "-q", "main"]);
        work.commit("other", "1");
        work.push(&core, &repo, "main");
        work.git(&["checkout", "-q", "topic"]);
        work.git(&["merge", "-q", "--no-edit", "main"]);
        let merge = work.tip().to_string();
        work.push(&core, &repo, "topic");
        work.git(&["checkout", "-q", "main"]);
        work.commit("other", "2");
        work.push(&core, &repo, "main");
        core.sync_pulls(repo.id, Some(ada.id)).await.unwrap();
        core.set_collaborator(&repo, "bob", Access::Write).await.unwrap();
        enable(&bob, MergeStyle::Rebase).await;
        assert_eq!(state(&core, &issue).await, ("open".into(), Some("bob".into())), "waits for the check");
        core.set_status(&repo, &ada, &merge, "success", "ci", "", "").await.unwrap();
        assert_eq!(state(&core, &issue).await, ("open".into(), None));
        assert_eq!(last().await, stopped(&format!("Couldn’t rebase: {} is a merge commit. Merge or squash it instead.", &merge[..10])));

        // Conflicts can be resolved, so it waits for that.
        work.git(&["checkout", "-q", "topic"]);
        work.commit("other", "3");
        work.push(&core, &repo, "topic");
        core.sync_pulls(repo.id, Some(ada.id)).await.unwrap();
        core.set_status(&repo, &ada, &work.tip().to_string(), "success", "ci", "", "").await.unwrap();
        enable(&bob, MergeStyle::Merge).await;
        core.run_auto_merge(repo.id).await.unwrap();
        assert_eq!(state(&core, &issue).await, ("open".into(), Some("bob".into())));
    }

    /// What was waited for can also change without a push, review or check.
    #[tokio::test]
    async fn merges_when_the_rules_change() {
        let (core, _dir) = Core::for_tests().await;
        let ada = core.register("ada", "ada@example.com", "password1").await.unwrap();
        let bob = core.register("bob", "bob@example.com", "password1").await.unwrap();
        let eve = core.register("eve", "eve@example.com", "password1").await.unwrap();
        let guild = core.create_org(&ada, "guild").await.unwrap();
        let repo = core.create_repo(&guild, "engine", "", false).await.unwrap();
        core.save_branch_rule(repo.id, &rule(1, "")).await.unwrap();
        let work = Work::new();
        work.push(&core, &repo, "main");
        let approve = async |issue: &Issue, by: &User| core.add_review(issue, by, crate::Verdict::Approved, "", None).await.unwrap();
        let enable = async |issue: &Issue| core.enable_auto_merge(&repo, issue, &ada, MergeStyle::Merge, false, None).await.unwrap();
        let waits = ("open".to_owned(), Some("ada".to_owned()));
        let merged = ("merged".to_owned(), None);

        let one = open(&core, &work, &repo, &ada, "one").await;
        approve(&one, &bob).await;
        enable(&one).await;
        assert_eq!(state(&core, &one).await, waits, "bob's approval doesn't count");
        core.set_collaborator(&repo, "bob", Access::Write).await.unwrap();
        assert_eq!(state(&core, &one).await, merged);

        let two = open(&core, &work, &repo, &ada, "two").await;
        approve(&two, &eve).await;
        enable(&two).await;
        assert_eq!(state(&core, &two).await, waits);
        core.set_org_member(&guild, "eve", crate::OrgRole::Member).await.unwrap();
        assert_eq!(state(&core, &two).await, merged);

        // An objection is in the way until whoever made it can't write any
        // more, or it's dismissed.
        core.save_branch_rule(repo.id, &crate::BranchRule { pattern: "ma*".into(), ..rule(1, "") }).await.unwrap();
        for (name, leaves) in [("three", true), ("four", false)] {
            let issue = open(&core, &work, &repo, &ada, name).await;
            approve(&issue, &bob).await;
            core.set_org_member(&guild, "eve", crate::OrgRole::Member).await.unwrap();
            let id = core.add_review(&issue, &eve, crate::Verdict::ChangesRequested, "", None).await.unwrap();
            enable(&issue).await;
            assert_eq!(state(&core, &issue).await, waits, "{name}");
            match leaves {
                true => core.remove_org_member(&guild, eve.id).await.unwrap(),
                false => core.dismiss_review(&repo, &issue, &ada, id).await.unwrap(),
            }
            assert_eq!(state(&core, &issue).await, merged, "{name}");
        }

        // Without a rule.
        let five = open(&core, &work, &repo, &ada, "five").await;
        enable(&five).await;
        assert_eq!(state(&core, &five).await, waits);
        for rule in core.branch_rules(repo.id).await.unwrap() {
            core.delete_branch_rule(repo.id, rule.id).await.unwrap();
        }
        assert_eq!(state(&core, &five).await, merged);

        // What nothing notices is found by looking at all of them.
        core.save_branch_rule(repo.id, &rule(1, "")).await.unwrap();
        let six = open(&core, &work, &repo, &ada, "six").await;
        enable(&six).await;
        assert_eq!(state(&core, &six).await, waits);
        sqlx::query("DELETE FROM branch_protections").execute(&core.db).await.unwrap();
        core.auto_merge_soon_in(Some(bob.id));
        assert_eq!(state(&core, &six).await, waits, "it's in none of bob's");
        core.set_archived(repo.id, true, None).await.unwrap();
        core.try_auto_merge(repo.id, six.number, ada.id).await.unwrap();
        assert_eq!(state(&core, &six).await, waits, "it's archived");
        core.set_archived(repo.id, false, None).await.unwrap();
        core.auto_merge_soon_in(None);
        assert_eq!(state(&core, &six).await, merged);
    }

    /// Approvals begin to count once whoever gave them has accepted that
    /// they may write.
    #[tokio::test]
    async fn merges_when_somebody_accepts() {
        let (core, _dir) = Core::for_tests().await;
        let ada = core.register("ada", "ada@example.com", "password1").await.unwrap();
        let bob = core.register("bob", "bob@example.com", "password1").await.unwrap();
        let eve = core.register("eve", "eve@example.com", "password1").await.unwrap();
        let guild = core.create_org(&ada, "guild").await.unwrap();
        let repo = core.create_repo(&guild, "engine", "", false).await.unwrap();
        core.save_branch_rule(repo.id, &rule(1, "")).await.unwrap();
        let work = Work::new();
        work.push(&core, &repo, "main");
        let approved = async |name: &str, by: &User| {
            let issue = open(&core, &work, &repo, &ada, name).await;
            core.add_review(&issue, by, crate::Verdict::Approved, "", None).await.unwrap();
            core.enable_auto_merge(&repo, &issue, &ada, MergeStyle::Merge, false, None).await.unwrap();
            assert_eq!(state(&core, &issue).await.0, "open", "{name}");
            issue
        };
        let accept = async |user: &User| {
            let invitation = core.invitations_of(user.id, false, 0, 1).await.unwrap().remove(0);
            core.accept_invitation(user.id, invitation.id, &invitation.role).await.unwrap();
        };
        let one = approved("one", &bob).await;
        core.add_collaborator(&repo, &ada, "bob", Access::Write).await.unwrap();
        assert_eq!(state(&core, &one).await.0, "open", "he's only invited");
        accept(&bob).await;
        assert_eq!(state(&core, &one).await.0, "merged");
        let two = approved("two", &eve).await;
        core.add_org_member(&guild, &ada, "eve", crate::OrgRole::Member).await.unwrap();
        accept(&eve).await;
        assert_eq!(state(&core, &two).await.0, "merged");
        // Whoever is in has another role at once.
        core.set_collaborator(&repo, "bob", Access::Read).await.unwrap();
        let three = approved("three", &bob).await;
        core.add_collaborator(&repo, &ada, "bob", Access::Write).await.unwrap();
        assert_eq!(state(&core, &three).await.0, "merged");
        // So has a site administrator. With a token that isn't for that, they
        // had approved it like anybody else.
        let sysop = core.register("sysop", "sysop@example.com", "password1").await.unwrap();
        sqlx::query("UPDATE users SET is_admin = 1 WHERE id = ?1").bind(sysop.id).execute(&core.db).await.unwrap();
        let four = approved("four", &sysop).await;
        let sysop = core.user_by_id(sysop.id).await.unwrap().unwrap();
        core.add_org_member(&guild, &sysop, "sysop", crate::OrgRole::Member).await.unwrap();
        assert_eq!(state(&core, &four).await.0, "merged");
    }

    /// Somebody can turn it off, or pick another way, while another pull
    /// request is merged.
    #[tokio::test]
    async fn turned_off_while_it_waits() {
        let (core, _dir) = Core::for_tests().await;
        let ada = core.register("ada", "ada@example.com", "password1").await.unwrap();
        let repo = core.create_repo(&ada, "engine", "", false).await.unwrap();
        let work = Work::new();
        work.push(&core, &repo, "main");
        let issue = open(&core, &work, &repo, &ada, "topic").await;
        let head = work.tip();
        core.finish().await;
        let enable = async |style| core.enable_auto_merge(&repo, &issue, &ada, style, false, None).await.unwrap();
        for (again, becomes) in [(false, "open"), (true, "merged")] {
            let sync = core.pull_sync.of(repo.id);
            let others = sync.merging.lock().await;
            // Nothing else is in the way.
            enable(MergeStyle::Merge).await;
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
            core.disable_auto_merge(&repo, &issue, &ada).await.unwrap();
            if again {
                enable(MergeStyle::Squash).await;
            }
            drop(others);
            assert_eq!(state(&core, &issue).await, (becomes.into(), None));
        }
        let merged = core.pull(issue.id).await.unwrap().unwrap().merge_commit.unwrap();
        let merged = keel_git::Oid::from_str(&merged).unwrap();
        assert!(!core.git(repo.id, move |g| g.is_ancestor(head, merged)).await.unwrap(), "squashed");
    }

    /// Whoever turns it on can be a moment later than whoever closes it.
    #[tokio::test]
    async fn turned_on_too_late() {
        let (core, _dir) = Core::for_tests().await;
        let ada = core.register("ada", "ada@example.com", "password1").await.unwrap();
        let repo = core.create_repo(&ada, "engine", "", false).await.unwrap();
        core.save_branch_rule(repo.id, &rule(1, "")).await.unwrap();
        let work = Work::new();
        work.push(&core, &repo, "main");
        let issue = open(&core, &work, &repo, &ada, "topic").await;
        core.set_issue_open(&issue, &ada, false).await.unwrap();
        let err = core.enable_auto_merge(&repo, &issue, &ada, MergeStyle::Merge, false, None).await.unwrap_err();
        assert!(matches!(err, Error::Conflict(_)), "{err:?}");
        // However it got there, it doesn't survive that.
        let on = async || {
            sqlx::query("UPDATE pull_requests SET auto_merge_by = ?1").bind(ada.id).execute(&core.db).await.unwrap();
            core.issue(repo.id, 1).await.unwrap().unwrap()
        };
        core.set_issue_open(&on().await, &ada, true).await.unwrap();
        assert_eq!(state(&core, &issue).await, ("open".into(), None));
        core.set_draft(&repo, &issue, &ada, true).await.unwrap();
        core.set_draft(&repo, &on().await, &ada, false).await.unwrap();
        assert_eq!(state(&core, &issue).await, ("open".into(), None));
    }
}
