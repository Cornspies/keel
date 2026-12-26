//! Labels and assignees of issues and pull requests.

use std::collections::HashMap;

use sqlx::{SqliteConnection, SqliteExecutor};

use crate::activity::{Activity, IssueAction};
use crate::issues::{ensure_issue_unarchived, insert_comment};
use crate::{Core, Issue, Repo, Result, User, invalid, now, one_line};

/// The colors a label can have. A fixed palette (styled in CSS) keeps
/// labels readable in light and dark mode.
pub const LABEL_COLORS: &[&str] = &[
    "red", "orange", "yellow", "green", "teal", "blue", "purple", "pink", "brown", "gray",
];

const DEFAULT_LABELS: &[(&str, &str, &str)] = &[
    ("bug", "red", "Something isn't working"),
    ("documentation", "blue", "Improvements or additions to documentation"),
    ("enhancement", "teal", "New feature or request"),
    ("good first issue", "purple", "Good for newcomers"),
    ("help wanted", "green", "Extra attention is needed"),
    ("question", "pink", "Further information is requested"),
];

/// People who can be assigned to an issue, as on GitHub.
pub const MAX_ASSIGNEES: usize = 10;
const TOO_MANY_ASSIGNEES: &str = "At most 10 people can be assigned.";
/// Labels a repository can have.
pub(crate) const MAX_LABELS: i64 = 1_000;
/// And an issue, as on GitHub.
pub const MAX_ISSUE_LABELS: usize = 100;
const TOO_MANY_LABELS: &str = "An issue can have at most 100 labels.";

#[derive(Clone, Debug, PartialEq, Eq, sqlx::FromRow)]
pub struct Label {
    pub id: i64,
    pub repo_id: i64,
    pub name: String,
    pub color: String,
    pub description: String,
}

/// The labels or people that somebody ticked in a list.
#[derive(Clone, Copy, Debug)]
pub struct Chosen<'a> {
    pub ids: &'a [i64],
    /// The ones that were ticked when they got the list, if that's known.
    /// Then only what they changed is changed, and what others changed in
    /// the meantime stays.
    pub before: Option<&'a [i64]>,
}

impl Chosen<'_> {
    /// Whether `id` is chosen in the end, if it `was` until now.
    pub(crate) fn includes(&self, id: i64, was: bool) -> bool {
        let ticked = self.ids.contains(&id);
        match self.before {
            Some(before) if before.contains(&id) == ticked => was,
            _ => ticked,
        }
    }
}

impl<'a> From<&'a [i64]> for Chosen<'a> {
    fn from(ids: &'a [i64]) -> Self {
        Self { ids, before: None }
    }
}

impl<'a> From<&'a Vec<i64>> for Chosen<'a> {
    fn from(ids: &'a Vec<i64>) -> Self {
        ids.as_slice().into()
    }
}

impl<'a, const N: usize> From<&'a [i64; N]> for Chosen<'a> {
    fn from(ids: &'a [i64; N]) -> Self {
        ids.as_slice().into()
    }
}

pub(crate) async fn insert_default_labels(conn: &mut SqliteConnection, repo_id: i64) -> Result<()> {
    for (name, color, description) in DEFAULT_LABELS {
        sqlx::query("INSERT INTO labels (repo_id, name, color, description, created_at) VALUES (?1, ?2, ?3, ?4, ?5)")
            .bind(repo_id)
            .bind(name)
            .bind(color)
            .bind(description)
            .bind(now())
            .execute(&mut *conn)
            .await?;
    }
    Ok(())
}

fn validate_label(name: &str, color: &str, description: &str) -> Result<()> {
    if name.is_empty() || name.chars().count() > 50 {
        return invalid("Label names are 1–50 characters.");
    }
    if name.contains(',') {
        return invalid("Label names can't contain commas.");
    }
    if !LABEL_COLORS.contains(&color) {
        return invalid("Choose one of the colors.");
    }
    if description.chars().count() > 200 {
        return invalid("Descriptions are at most 200 characters.");
    }
    Ok(())
}

/// People with write access to `repo`, those assigned to the issue
/// `assigned`, and those asked to review the pull request `asked`.
pub(crate) async fn writers_and<'c>(
    db: impl SqliteExecutor<'c>,
    repo: &Repo,
    assigned: Option<i64>,
    asked: Option<i64>,
) -> Result<Vec<User>> {
    Ok(sqlx::query_as(concat!(
        "SELECT ",
        user_columns!(),
        " FROM users WHERE kind = 'user' AND (
            disabled_at IS NULL AND (
                id = ?2
                OR id IN (SELECT user_id FROM collaborators WHERE repo_id = ?1 AND role != 'read')
                OR id IN (SELECT user_id FROM org_members WHERE org_id = ?2))
            OR id IN (SELECT user_id FROM issue_assignees WHERE issue_id = ?3)
            OR id IN (SELECT user_id FROM review_requests WHERE issue_id = ?4))
         ORDER BY username"
    ))
    .bind(repo.id)
    .bind(repo.owner_id)
    .bind(assigned)
    .bind(asked)
    .fetch_all(db)
    .await?)
}

impl Core {
    pub async fn labels(&self, repo_id: i64) -> Result<Vec<Label>> {
        Ok(sqlx::query_as(
            "SELECT id, repo_id, name, color, description FROM labels WHERE repo_id = ?1 ORDER BY name LIMIT ?2",
        )
        .bind(repo_id)
        .bind(MAX_LABELS)
        .fetch_all(&self.db)
        .await?)
    }

    pub async fn label_by_name(&self, repo_id: i64, name: &str) -> Result<Option<Label>> {
        Ok(sqlx::query_as(
            "SELECT id, repo_id, name, color, description FROM labels WHERE repo_id = ?1 AND name = ?2",
        )
        .bind(repo_id)
        .bind(name)
        .fetch_optional(&self.db)
        .await?)
    }

    /// Creates a label, or updates label `id`.
    pub async fn save_label(
        &self,
        repo_id: i64,
        id: Option<i64>,
        name: &str,
        color: &str,
        description: &str,
    ) -> Result<()> {
        let (name, description) = (one_line(name), one_line(description));
        validate_label(&name, color, &description)?;
        let result = match id {
            None => {
                let (count,): (i64,) =
                    sqlx::query_as("SELECT COUNT(*) FROM labels WHERE repo_id = ?1").bind(repo_id).fetch_one(&self.db).await?;
                if count >= MAX_LABELS {
                    return invalid(format!("A repository can have at most {MAX_LABELS} labels."));
                }
                sqlx::query(
                    "INSERT INTO labels (repo_id, name, color, description, created_at) VALUES (?1, ?2, ?3, ?4, ?5)",
                )
                .bind(repo_id)
                .bind(&name)
                .bind(color)
                .bind(&description)
                .bind(now())
                .execute(&self.db)
                .await
            }
            Some(id) => {
                sqlx::query("UPDATE labels SET name = ?3, color = ?4, description = ?5 WHERE id = ?2 AND repo_id = ?1")
                    .bind(repo_id)
                    .bind(id)
                    .bind(&name)
                    .bind(color)
                    .bind(&description)
                    .execute(&self.db)
                    .await
            }
        };
        match result {
            Err(sqlx::Error::Database(e)) if e.is_unique_violation() => {
                invalid(format!("A label named “{name}” already exists."))
            }
            r => r.map(|_| ()).map_err(Into::into),
        }
    }

    pub async fn delete_label(&self, repo_id: i64, id: i64) -> Result<()> {
        sqlx::query("DELETE FROM labels WHERE id = ?2 AND repo_id = ?1")
            .bind(repo_id)
            .bind(id)
            .execute(&self.db)
            .await?;
        Ok(())
    }

    /// How many open issues and how many open pull requests carry each
    /// label, by label id.
    pub async fn label_counts(&self, repo_id: i64) -> Result<HashMap<i64, (i64, i64)>> {
        let rows: Vec<(i64, i64, i64)> = sqlx::query_as(
            "SELECT il.label_id, COUNT(*) FILTER (WHERE NOT i.is_pull), COUNT(*) FILTER (WHERE i.is_pull)
             FROM issue_labels il
             JOIN labels l ON l.id = il.label_id JOIN issues i ON i.id = il.issue_id
             WHERE l.repo_id = ?1 AND i.state = 'open' GROUP BY il.label_id",
        )
        .bind(repo_id)
        .fetch_all(&self.db)
        .await?;
        Ok(rows.into_iter().map(|(id, issues, pulls)| (id, (issues, pulls))).collect())
    }

    /// Labels of each of `issues`, by issue id, sorted by name.
    pub async fn labels_of(&self, issues: &[i64]) -> Result<HashMap<i64, Vec<Label>>> {
        self.first_labels_of(issues, MAX_ISSUE_LABELS).await
    }

    /// The same, but at most the first `max` of each.
    pub async fn first_labels_of(&self, issues: &[i64], max: usize) -> Result<HashMap<i64, Vec<Label>>> {
        let mut out: HashMap<i64, Vec<Label>> = HashMap::new();
        if issues.is_empty() {
            return Ok(out);
        }
        // One query for the whole page via a JSON array parameter.
        let ids = serde_json::to_string(issues).map_err(anyhow::Error::from)?;
        let rows: Vec<(i64, i64, i64, String, String, String)> = sqlx::query_as(
            "SELECT issue_id, id, repo_id, name, color, description FROM (
                SELECT il.issue_id, l.id, l.repo_id, l.name, l.color, l.description,
                    ROW_NUMBER() OVER (PARTITION BY il.issue_id ORDER BY l.name) AS place
                FROM issue_labels il JOIN labels l ON l.id = il.label_id
                WHERE il.issue_id IN (SELECT value FROM json_each(?1)))
             WHERE place <= ?2 ORDER BY name",
        )
        .bind(ids)
        .bind(max as i64)
        .fetch_all(&self.db)
        .await?;
        for (issue_id, id, repo_id, name, color, description) in rows {
            out.entry(issue_id)
                .or_default()
                .push(Label { id, repo_id, name, color, description });
        }
        Ok(out)
    }

    /// The ids of the labels with these names, for
    /// [`set_issue_labels`](Self::set_issue_labels).
    pub async fn label_ids(&self, repo_id: i64, names: &[String]) -> Result<Vec<i64>> {
        if names.len() > MAX_ISSUE_LABELS {
            return invalid(TOO_MANY_LABELS);
        }
        if names.is_empty() {
            return Ok(Vec::new());
        }
        let labels = self.labels(repo_id).await?;
        let ids: HashMap<String, i64> = labels.into_iter().map(|l| (l.name.to_ascii_lowercase(), l.id)).collect();
        names
            .iter()
            .map(|name| match ids.get(&name.to_ascii_lowercase()) {
                Some(id) => Ok(*id),
                None => invalid(format!("No label named “{name}”")),
            })
            .collect()
    }

    /// Sets the labels of an issue to those `chosen` (ignoring ids of other
    /// repositories) and records what changed in the timeline.
    pub async fn set_issue_labels(&self, issue: &Issue, actor: &User, chosen: impl Into<Chosen<'_>>) -> Result<()> {
        #[derive(sqlx::FromRow)]
        struct Available {
            #[sqlx(flatten)]
            label: Label,
            was: bool,
        }
        let chosen = chosen.into();
        let mut tx = self.write_tx().await?;
        ensure_issue_unarchived(&mut *tx, issue.id).await?;
        let available: Vec<Available> = sqlx::query_as(
            "SELECT l.id, l.repo_id, l.name, l.color, l.description,
                EXISTS (SELECT 1 FROM issue_labels il WHERE il.issue_id = ?2 AND il.label_id = l.id) AS was
             FROM labels l WHERE l.repo_id = ?1 ORDER BY l.name",
        )
        .bind(issue.repo_id)
        .bind(issue.id)
        .fetch_all(&mut *tx)
        .await?;
        if available.iter().filter(|a| chosen.includes(a.label.id, a.was)).count() > MAX_ISSUE_LABELS {
            return invalid(TOO_MANY_LABELS);
        }
        let mut changed = Vec::new();
        for Available { label, was } in &available {
            let is = chosen.includes(label.id, *was);
            if *was == is {
                continue;
            }
            let sql = if is {
                "INSERT INTO issue_labels (issue_id, label_id) VALUES (?1, ?2)"
            } else {
                "DELETE FROM issue_labels WHERE issue_id = ?1 AND label_id = ?2"
            };
            sqlx::query(sql).bind(issue.id).bind(label.id).execute(&mut *tx).await?;
            let kind = if is { "labeled" } else { "unlabeled" };
            insert_comment(&mut tx, issue.id, Some(actor.id), kind, &label.name).await?;
            changed.push(if is { IssueAction::Labeled(label.clone()) } else { IssueAction::Unlabeled(label.clone()) });
        }
        tx.commit().await?;
        for action in changed {
            self.record(Activity::Issue { issue_id: issue.id, actor: Some(actor.id), action }).await;
        }
        Ok(())
    }

    // -- Assignees ----------------------------------------------------------

    /// People who can be assigned: everyone with write access.
    pub async fn assignable_users(&self, repo: &Repo) -> Result<Vec<User>> {
        writers_and(&self.db, repo, None, None).await
    }

    /// Who can be ticked as assigned to an issue: people with write access,
    /// and those who were assigned before they lost it.
    pub async fn assignee_choices(&self, repo: &Repo, issue: &Issue) -> Result<Vec<User>> {
        writers_and(&self.db, repo, Some(issue.id), None).await
    }

    /// Usernames assigned to each of `issues`, by issue id.
    pub async fn assignees_of(&self, issues: &[i64]) -> Result<HashMap<i64, Vec<String>>> {
        let mut out: HashMap<i64, Vec<String>> = HashMap::new();
        if issues.is_empty() {
            return Ok(out);
        }
        let ids = serde_json::to_string(issues).map_err(anyhow::Error::from)?;
        let rows: Vec<(i64, String)> = sqlx::query_as(
            "SELECT a.issue_id, u.username FROM issue_assignees a JOIN users u ON u.id = a.user_id
             WHERE a.issue_id IN (SELECT value FROM json_each(?1)) ORDER BY u.username",
        )
        .bind(ids)
        .fetch_all(&self.db)
        .await?;
        for (issue_id, name) in rows {
            out.entry(issue_id).or_default().push(name);
        }
        Ok(out)
    }

    /// The ids of the accounts with these names, for
    /// [`set_assignees`](Self::set_assignees).
    pub async fn assignee_ids(&self, names: &[String]) -> Result<Vec<i64>> {
        if names.len() > MAX_ASSIGNEES {
            return invalid(TOO_MANY_ASSIGNEES);
        }
        let mut ids = Vec::with_capacity(names.len());
        for name in names {
            match self.user_by_name(name).await? {
                Some(user) => ids.push(user.id),
                None => return invalid(format!("No user named “{name}”")),
            }
        }
        Ok(ids)
    }

    /// Sets who is assigned to an issue. Only people with write access can
    /// be assigned; others who are `chosen` are ignored.
    pub async fn set_assignees(&self, repo: &Repo, issue: &Issue, actor: &User, chosen: impl Into<Chosen<'_>>) -> Result<()> {
        let chosen = chosen.into();
        let mut tx = self.write_tx().await?;
        ensure_issue_unarchived(&mut *tx, issue.id).await?;
        let candidates = writers_and(&mut *tx, repo, Some(issue.id), None).await?;
        let current: Vec<(i64,)> = sqlx::query_as("SELECT user_id FROM issue_assignees WHERE issue_id = ?1")
            .bind(issue.id)
            .fetch_all(&mut *tx)
            .await?;
        let was = |user: &User| current.contains(&(user.id,));
        if candidates.iter().filter(|user| chosen.includes(user.id, was(user))).count() > MAX_ASSIGNEES {
            return invalid(TOO_MANY_ASSIGNEES);
        }
        let mut changed = Vec::new();
        for user in &candidates {
            let is = chosen.includes(user.id, was(user));
            if was(user) == is {
                continue;
            }
            let sql = if is {
                "INSERT INTO issue_assignees (issue_id, user_id) VALUES (?1, ?2)"
            } else {
                "DELETE FROM issue_assignees WHERE issue_id = ?1 AND user_id = ?2"
            };
            sqlx::query(sql).bind(issue.id).bind(user.id).execute(&mut *tx).await?;
            let kind = if is { "assigned" } else { "unassigned" };
            insert_comment(&mut tx, issue.id, Some(actor.id), kind, &user.username).await?;
            changed.push(if is { IssueAction::Assigned(user.clone()) } else { IssueAction::Unassigned(user.clone()) });
        }
        tx.commit().await?;
        for action in changed {
            self.record(Activity::Issue { issue_id: issue.id, actor: Some(actor.id), action }).await;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn labels_and_assignees() {
        let (core, _dir) = Core::for_tests().await;
        let ada = core.register("ada", "ada@example.com", "password1").await.unwrap();
        let bob = core.register("bob", "bob@example.com", "password1").await.unwrap();
        let eve = core.register("eve", "eve@example.com", "password1").await.unwrap();
        let repo = core.create_repo(&ada, "engine", "", false).await.unwrap();
        let other = core.create_repo(&ada, "other", "", false).await.unwrap();

        // Labels.
        assert!(core.save_label(repo.id, None, "Bug", "red", "").await.is_err(), "exists");
        assert!(core.save_label(repo.id, None, "x", "chartreuse", "").await.is_err());
        assert!(core.save_label(repo.id, None, "a,b", "red", "").await.is_err());
        core.save_label(repo.id, None, "perf", "orange", "Speed").await.unwrap();
        let labels = core.labels(repo.id).await.unwrap();
        assert_eq!(labels.len(), 7);
        let bug = core.label_by_name(repo.id, "BUG").await.unwrap().unwrap();
        let perf = core.label_by_name(repo.id, "perf").await.unwrap().unwrap();
        core.save_label(repo.id, Some(perf.id), "performance", "yellow", "").await.unwrap();
        let foreign = core.labels(other.id).await.unwrap()[0].id;

        let issue = core.create_issue(repo.id, &bob, "Slow", "").await.unwrap();
        core.set_issue_labels(&issue, &ada, &[bug.id, perf.id, foreign]).await.unwrap();
        let names = |m: HashMap<i64, Vec<Label>>| m[&issue.id].iter().map(|l| l.name.clone()).collect::<Vec<_>>();
        assert_eq!(names(core.labels_of(&[issue.id]).await.unwrap()), ["bug", "performance"]);
        assert_eq!(core.label_counts(repo.id).await.unwrap()[&bug.id], (1, 0));
        core.set_issue_labels(&issue, &ada, &[perf.id]).await.unwrap();
        assert_eq!(names(core.labels_of(&[issue.id]).await.unwrap()), ["performance"]);
        core.delete_label(repo.id, perf.id).await.unwrap();
        assert!(core.labels_of(&[issue.id]).await.unwrap().is_empty());

        // Assignees: only people with write access.
        core.set_collaborator(&repo, "bob", crate::Access::Write).await.unwrap();
        core.set_collaborator(&repo, "eve", crate::Access::Read).await.unwrap();
        let names: Vec<String> = core.assignable_users(&repo).await.unwrap().into_iter().map(|u| u.username).collect();
        assert_eq!(names, ["ada", "bob"]);
        core.set_assignees(&repo, &issue, &ada, &[bob.id, eve.id]).await.unwrap();
        assert_eq!(core.assignees_of(&[issue.id]).await.unwrap()[&issue.id], ["bob"]);
        core.set_assignees(&repo, &issue, &ada, &[ada.id]).await.unwrap();
        assert_eq!(core.assignees_of(&[issue.id]).await.unwrap()[&issue.id], ["ada"]);
        // Those who lose write access stay assigned until they're taken
        // off, but can't be assigned again.
        let choices = async || core.assignee_choices(&repo, &issue).await.unwrap().into_iter().map(|u| u.username).collect::<Vec<_>>();
        core.set_assignees(&repo, &issue, &ada, &[ada.id, bob.id]).await.unwrap();
        core.set_collaborator(&repo, "bob", crate::Access::Read).await.unwrap();
        assert_eq!(choices().await, ["ada", "bob"]);
        core.set_assignees(&repo, &issue, &ada, &[ada.id, bob.id]).await.unwrap();
        assert_eq!(core.assignees_of(&[issue.id]).await.unwrap()[&issue.id], ["ada", "bob"]);
        for _ in 0..2 {
            core.set_assignees(&repo, &issue, &ada, &[]).await.unwrap();
            assert!(core.assignees_of(&[issue.id]).await.unwrap().is_empty());
            assert_eq!(choices().await, ["ada"]);
            core.set_assignees(&repo, &issue, &ada, &[bob.id]).await.unwrap();
        }
        // Nor can those whose account is disabled.
        core.set_collaborator(&repo, "bob", crate::Access::Write).await.unwrap();
        assert_eq!(choices().await, ["ada", "bob"]);
        core.set_disabled(&ada, &bob, true).await.unwrap();
        assert_eq!(choices().await, ["ada"]);
        core.set_disabled(&ada, &bob, false).await.unwrap();

        let events: Vec<(String, String)> = core
            .comments(issue.id)
            .await
            .unwrap()
            .into_iter()
            .map(|c| (c.kind, c.body))
            .collect();
        assert_eq!(events, [
            ("labeled".into(), "bug".into()),
            ("labeled".into(), "performance".into()),
            ("unlabeled".into(), "bug".into()),
            ("assigned".into(), "bob".into()),
            ("assigned".into(), "ada".into()),
            ("unassigned".into(), "bob".into()),
            ("assigned".into(), "bob".into()),
            ("unassigned".into(), "ada".into()),
            ("unassigned".into(), "bob".into()),
        ]);
        assert_eq!(core.issue(repo.id, 1).await.unwrap().unwrap().comment_count, 0, "events aren't comments");
    }

    #[tokio::test]
    async fn only_what_was_ticked_changes() {
        let (core, _dir) = Core::for_tests().await;
        let ada = core.register("ada", "ada@example.com", "password1").await.unwrap();
        let bob = core.register("bob", "bob@example.com", "password1").await.unwrap();
        let repo = core.create_repo(&ada, "engine", "", false).await.unwrap();
        core.set_collaborator(&repo, "bob", crate::Access::Write).await.unwrap();
        let issue = core.create_issue(repo.id, &ada, "Slow", "").await.unwrap();
        let labels = core.labels(repo.id).await.unwrap();
        let id = |name: &str| labels.iter().find(|l| l.name == name).unwrap().id;
        let (bug, question, enhancement) = (id("bug"), id("question"), id("enhancement"));
        let on = async || -> Vec<String> {
            core.labels_of(&[issue.id]).await.unwrap().remove(&issue.id).unwrap_or_default().into_iter().map(|l| l.name).collect()
        };

        // Both got the list when only `bug` was ticked. Ada adds a label,
        // then bob takes `bug` off.
        core.set_issue_labels(&issue, &ada, &[bug]).await.unwrap();
        let before = [bug];
        core.set_issue_labels(&issue, &ada, Chosen { ids: &[bug, question], before: Some(&before) }).await.unwrap();
        core.set_issue_labels(&issue, &bob, Chosen { ids: &[], before: Some(&before) }).await.unwrap();
        assert_eq!(on().await, ["question"]);
        // Asking for what somebody else has done already.
        core.set_issue_labels(&issue, &ada, Chosen { ids: &[enhancement], before: Some(&before) }).await.unwrap();
        assert_eq!(on().await, ["enhancement", "question"]);
        // Without the earlier list, everything is as ticked.
        core.set_issue_labels(&issue, &ada, &[bug]).await.unwrap();
        assert_eq!(on().await, ["bug"]);

        // What's too many counts in the end, not what was asked for.
        for n in 0..MAX_ISSUE_LABELS {
            core.save_label(repo.id, None, &format!("l{n}"), "red", "").await.unwrap();
        }
        let many: Vec<i64> = core.labels(repo.id).await.unwrap().iter().filter(|l| l.name.starts_with('l')).map(|l| l.id).collect();
        assert_eq!(many.len(), MAX_ISSUE_LABELS);
        assert!(core.set_issue_labels(&issue, &ada, Chosen { ids: &many, before: Some(&[]) }).await.is_err());
        core.set_issue_labels(&issue, &ada, Chosen { ids: &many, before: Some(&[bug]) }).await.unwrap();
        assert!(core.set_issue_labels(&issue, &ada, Chosen { ids: &[bug], before: Some(&[]) }).await.is_err());
        assert_eq!(on().await.len(), MAX_ISSUE_LABELS);

        // Assignees are the same.
        let assigned = async || core.assignees_of(&[issue.id]).await.unwrap().remove(&issue.id).unwrap_or_default();
        core.set_assignees(&repo, &issue, &ada, Chosen { ids: &[ada.id], before: Some(&[]) }).await.unwrap();
        core.set_assignees(&repo, &issue, &bob, Chosen { ids: &[bob.id], before: Some(&[]) }).await.unwrap();
        assert_eq!(assigned().await, ["ada", "bob"]);
        core.set_assignees(&repo, &issue, &bob, Chosen { ids: &[ada.id], before: Some(&[ada.id, bob.id]) }).await.unwrap();
        assert_eq!(assigned().await, ["ada"]);
    }

    /// Changes that two or more people make at the same moment.
    #[tokio::test(flavor = "multi_thread")]
    async fn changes_at_once() {
        let (core, _dir) = Core::for_tests().await;
        let ada = core.register("ada", "ada@example.com", "password1").await.unwrap();
        let bob = core.register("bob", "bob@example.com", "password1").await.unwrap();
        let repo = core.create_repo(&ada, "engine", "", false).await.unwrap();
        core.set_collaborator(&repo, "bob", crate::Access::Write).await.unwrap();
        let labels: Vec<i64> = core.labels(repo.id).await.unwrap().iter().map(|l| l.id).collect();
        let milestone = core.create_milestone(repo.id, "v1", "", None).await.unwrap();
        let issue = core.create_issue(repo.id, &ada, "Slow", "").await.unwrap();
        for round in 0..6 {
            let set = round % 2 == 0;
            let work = (0..8).map(|_| {
                let (core, repo, issue, ada, bob) = (core.clone(), repo.clone(), issue.clone(), ada.clone(), bob.clone());
                let (labels, people) = if set { (labels.clone(), vec![ada.id, bob.id]) } else { (vec![], vec![]) };
                tokio::spawn(async move {
                    core.set_issue_labels(&issue, &ada, &labels).await.unwrap();
                    core.set_assignees(&repo, &issue, &bob, &people).await.unwrap();
                    core.set_issue_milestone(&issue, &ada, set.then_some(milestone)).await.unwrap();
                })
            });
            for task in work.collect::<Vec<_>>() {
                task.await.unwrap();
            }
        }
        // Each of the six rounds changed everything once.
        let kinds: Vec<String> = core.comments(issue.id).await.unwrap().into_iter().map(|c| c.kind).collect();
        let count = |kind: &str| kinds.iter().filter(|k| *k == kind).count();
        assert_eq!([count("labeled"), count("unlabeled")], [3 * labels.len(); 2]);
        assert_eq!([count("assigned"), count("unassigned"), count("milestoned"), count("demilestoned")], [6, 6, 3, 3]);
    }
}
