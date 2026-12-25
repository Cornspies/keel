//! Milestones: groups of issues and pull requests with an optional due
//! date, and their progress.

use std::collections::{BTreeSet, HashMap};

use crate::activity::{Activity, IssueAction};
use crate::issues::{digest, insert_comment, same_text, shown_text, unchanged};
use crate::{Core, Error, Issue, Result, User, invalid, now, one_line};

/// Milestones a repository can have.
pub(crate) const MAX_MILESTONES: i64 = 1_000;

#[derive(Clone, Debug, PartialEq, Eq, sqlx::FromRow)]
pub struct Milestone {
    pub id: i64,
    pub repo_id: i64,
    pub title: String,
    pub description: String,
    /// Unix time of the due date (midnight UTC).
    pub due_on: Option<i64>,
    /// `open` or `closed`.
    pub state: String,
    pub created_at: i64,
    pub closed_at: Option<i64>,
    /// Issues and pull requests in it, by state.
    pub open_items: i64,
    pub closed_items: i64,
}

impl Milestone {
    /// What somebody who changes it has seen of it, for
    /// [`unchanged`](crate::unchanged).
    pub fn digest(&self) -> String {
        digest(&[&self.title, &self.description, &self.due_on.unwrap_or_default().to_string()])
    }

    pub fn is_open(&self) -> bool {
        self.state == "open"
    }

    /// Done, in percent.
    pub fn progress(&self) -> i64 {
        let total = self.open_items + self.closed_items;
        if total == 0 { 0 } else { self.closed_items * 100 / total }
    }

    pub fn is_overdue(&self, now: i64) -> bool {
        self.is_open() && self.due_on.is_some_and(|d| d + 86_400 <= now)
    }
}

macro_rules! milestone_select {
    () => {
        concat!(
            "SELECT m.id, m.repo_id, substr(m.title, 1, 100) AS title, ",
            shown_text!("m.description"),
            " AS description, m.due_on, m.state, m.created_at, m.closed_at,
            (SELECT COUNT(*) FROM issues i WHERE i.milestone_id = m.id AND i.state = 'open') AS open_items,
            (SELECT COUNT(*) FROM issues i WHERE i.milestone_id = m.id AND i.state != 'open') AS closed_items
         FROM milestones m "
        )
    };
}

/// Parses a due date as `YYYY-MM-DD` (empty: none) to midnight UTC.
pub fn parse_due_date(s: &str) -> Result<Option<i64>> {
    let s = s.trim();
    if s.is_empty() {
        return Ok(None);
    }
    let format = time::macros::format_description!("[year]-[month]-[day]");
    match time::Date::parse(s, &format) {
        Ok(d) => Ok(Some(d.midnight().assume_utc().unix_timestamp())),
        Err(_) => invalid("Enter the due date as YYYY-MM-DD."),
    }
}

fn validate(title: &str, description: &str) -> Result<()> {
    if title.is_empty() || title.chars().count() > 100 {
        return invalid("Milestone titles are 1–100 characters.");
    }
    if description.len() > 10_000 {
        return invalid("That description is too long.");
    }
    Ok(())
}

/// Titles are unique in a repository.
fn title_taken<T>(e: sqlx::Error, title: &str) -> Result<T> {
    match e {
        sqlx::Error::Database(e) if e.is_unique_violation() => invalid(format!("A milestone named “{title}” already exists.")),
        e => Err(e.into()),
    }
}

impl Core {
    /// `limit` milestones from `offset` on, open (`open`), closed or both:
    /// first the open ones by due date, then the closed ones, most recently
    /// closed first.
    pub async fn milestones(&self, repo_id: i64, open: Option<bool>, offset: i64, limit: i64) -> Result<Vec<Milestone>> {
        Ok(sqlx::query_as(concat!(
            milestone_select!(),
            "WHERE m.repo_id = ?1 AND (?2 IS NULL OR (m.state = 'open') = ?2)
             ORDER BY m.state != 'open', IIF(m.state = 'open', m.due_on IS NULL, 0), IIF(m.state = 'open', m.due_on, 0),
                m.closed_at DESC, m.title, m.id LIMIT ?4 OFFSET ?3"
        ))
        .bind(repo_id)
        .bind(open)
        .bind(offset)
        .bind(limit)
        .fetch_all(&self.db)
        .await?)
    }

    /// How many open and how many closed pull requests are in each of these
    /// milestones that has any, by its id.
    pub async fn milestone_pulls(&self, milestones: &[i64]) -> Result<HashMap<i64, (i64, i64)>> {
        let ids = serde_json::to_string(milestones).map_err(anyhow::Error::from)?;
        let rows: Vec<(i64, i64, i64)> = sqlx::query_as(
            "SELECT milestone_id, COUNT(*) FILTER (WHERE state = 'open'), COUNT(*) FILTER (WHERE state != 'open')
             FROM issues WHERE milestone_id IN (SELECT value FROM json_each(?1)) AND is_pull GROUP BY milestone_id",
        )
        .bind(ids)
        .fetch_all(&self.db)
        .await?;
        Ok(rows.into_iter().map(|(id, open, closed)| (id, (open, closed))).collect())
    }

    /// Ids and titles of the open milestones, in the same order.
    pub async fn open_milestones(&self, repo_id: i64) -> Result<Vec<(i64, String)>> {
        Ok(sqlx::query_as(
            "SELECT id, substr(title, 1, 100) FROM milestones WHERE repo_id = ?1 AND state = 'open'
             ORDER BY due_on IS NULL, due_on, title, id LIMIT ?2",
        )
        .bind(repo_id)
        .bind(MAX_MILESTONES)
        .fetch_all(&self.db)
        .await?)
    }

    pub async fn milestone(&self, repo_id: i64, id: i64) -> Result<Option<Milestone>> {
        Ok(sqlx::query_as(concat!(milestone_select!(), "WHERE m.repo_id = ?1 AND m.id = ?2"))
            .bind(repo_id)
            .bind(id)
            .fetch_optional(&self.db)
            .await?)
    }

    pub async fn milestone_by_title(&self, repo_id: i64, title: &str) -> Result<Option<Milestone>> {
        Ok(sqlx::query_as(concat!(milestone_select!(), "WHERE m.repo_id = ?1 AND m.title = ?2"))
            .bind(repo_id)
            .bind(title)
            .fetch_optional(&self.db)
            .await?)
    }

    pub async fn milestone_counts(&self, repo_id: i64) -> Result<(i64, i64)> {
        Ok(sqlx::query_as(
            "SELECT COALESCE(SUM(state = 'open'), 0), COALESCE(SUM(state = 'closed'), 0)
             FROM milestones WHERE repo_id = ?1",
        )
        .bind(repo_id)
        .fetch_one(&self.db)
        .await?)
    }

    /// Creates a milestone. Returns its id.
    pub async fn create_milestone(&self, repo_id: i64, title: &str, description: &str, due_on: Option<i64>) -> Result<i64> {
        let title = one_line(title);
        validate(&title, description)?;
        let (open, closed) = self.milestone_counts(repo_id).await?;
        if open + closed >= MAX_MILESTONES {
            return invalid(format!("A repository can have at most {MAX_MILESTONES} milestones."));
        }
        let (id,): (i64,) = sqlx::query_as(
            "INSERT INTO milestones (repo_id, title, description, due_on, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5) RETURNING id",
        )
        .bind(repo_id)
        .bind(&title)
        .bind(description.trim_end())
        .bind(due_on)
        .bind(now())
        .fetch_one(&self.db)
        .await
        .or_else(|e| title_taken(e, &title))?;
        Ok(id)
    }

    /// Changes a milestone; `seen` is as for [`edit_issue`](Self::edit_issue).
    pub async fn edit_milestone(
        &self,
        repo_id: i64,
        id: i64,
        title: &str,
        description: &str,
        due_on: Option<i64>,
        seen: Option<&str>,
    ) -> Result<()> {
        let mut tx = self.write_tx().await?;
        let now: Milestone = sqlx::query_as(concat!(milestone_select!(), "WHERE m.repo_id = ?1 AND m.id = ?2"))
            .bind(repo_id)
            .bind(id)
            .fetch_optional(&mut *tx)
            .await?
            .ok_or(Error::NotFound)?;
        // What isn't different isn't touched.
        let title = Some(one_line(title)).filter(|title| *title != now.title);
        let description = Some(description.trim_end()).filter(|text| !same_text(&now.description, text));
        if title.is_none() && description.is_none() && due_on == now.due_on {
            return Ok(());
        }
        unchanged(seen, &now.digest())?;
        validate(title.as_deref().unwrap_or(&now.title), description.unwrap_or_default())?;
        sqlx::query(
            "UPDATE milestones SET title = COALESCE(?3, title), description = COALESCE(?4, description), due_on = ?5
             WHERE repo_id = ?1 AND id = ?2",
        )
        .bind(repo_id)
        .bind(id)
        .bind(&title)
        .bind(description)
        .bind(due_on)
        .execute(&mut *tx)
        .await
        .or_else(|e| title_taken(e, title.as_deref().unwrap_or_default()))?;
        tx.commit().await?;
        Ok(())
    }

    pub async fn set_milestone_open(&self, repo_id: i64, id: i64, open: bool) -> Result<()> {
        sqlx::query("UPDATE milestones SET state = ?3, closed_at = ?4 WHERE repo_id = ?1 AND id = ?2")
            .bind(repo_id)
            .bind(id)
            .bind(if open { "open" } else { "closed" })
            .bind((!open).then(now))
            .execute(&self.db)
            .await?;
        Ok(())
    }

    /// Deletes a milestone; its issues stay, without a milestone.
    pub async fn delete_milestone(&self, repo_id: i64, id: i64) -> Result<()> {
        sqlx::query("DELETE FROM milestones WHERE repo_id = ?1 AND id = ?2")
            .bind(repo_id)
            .bind(id)
            .execute(&self.db)
            .await?;
        Ok(())
    }

    /// The milestone of an issue.
    pub async fn issue_milestone(&self, issue: &Issue) -> Result<Option<Milestone>> {
        Ok(sqlx::query_as(concat!(
            milestone_select!(),
            "WHERE m.id = (SELECT milestone_id FROM issues WHERE id = ?1)"
        ))
        .bind(issue.id)
        .fetch_optional(&self.db)
        .await?)
    }

    /// The milestones of `issues`, by issue id.
    pub(crate) async fn milestones_of(&self, issues: &[i64]) -> Result<HashMap<i64, Milestone>> {
        let ids = serde_json::to_string(issues).map_err(anyhow::Error::from)?;
        let of: Vec<(i64, i64)> = sqlx::query_as(
            "SELECT id, milestone_id FROM issues WHERE id IN (SELECT value FROM json_each(?1)) AND milestone_id IS NOT NULL",
        )
        .bind(ids)
        .fetch_all(&self.db)
        .await?;
        let ids: BTreeSet<i64> = of.iter().map(|(_, id)| *id).collect();
        let milestones: Vec<Milestone> = sqlx::query_as(concat!(milestone_select!(), "WHERE m.id IN (SELECT value FROM json_each(?1))"))
            .bind(serde_json::to_string(&ids).map_err(anyhow::Error::from)?)
            .fetch_all(&self.db)
            .await?;
        let milestones: HashMap<i64, Milestone> = milestones.into_iter().map(|m| (m.id, m)).collect();
        Ok(of.into_iter().filter_map(|(issue, id)| Some((issue, milestones.get(&id)?.clone()))).collect())
    }

    /// Puts an issue in milestone `id` of its repository, or none, and
    /// records the change.
    pub async fn set_issue_milestone(&self, issue: &Issue, actor: &User, id: Option<i64>) -> Result<()> {
        let mut tx = self.write_tx().await?;
        let current: Option<Milestone> =
            sqlx::query_as(concat!(milestone_select!(), "WHERE m.id = (SELECT milestone_id FROM issues WHERE id = ?1)"))
                .bind(issue.id)
                .fetch_optional(&mut *tx)
                .await?;
        let target: Option<Milestone> = match id {
            Some(id) => {
                let found = sqlx::query_as(concat!(milestone_select!(), "WHERE m.repo_id = ?1 AND m.id = ?2"))
                    .bind(issue.repo_id)
                    .bind(id)
                    .fetch_optional(&mut *tx)
                    .await?;
                match found {
                    Some(m) => Some(m),
                    None => return invalid("That milestone doesn't exist."),
                }
            }
            None => None,
        };
        if current.as_ref().map(|m| m.id) == target.as_ref().map(|m| m.id) {
            return Ok(());
        }
        sqlx::query("UPDATE issues SET milestone_id = ?2 WHERE id = ?1")
            .bind(issue.id)
            .bind(target.as_ref().map(|m| m.id))
            .execute(&mut *tx)
            .await?;
        let mut actions = Vec::new();
        if let Some(old) = current {
            insert_comment(&mut tx, issue.id, Some(actor.id), "demilestoned", &old.title).await?;
            actions.push(IssueAction::Demilestoned(old));
        }
        if let Some(new) = target {
            insert_comment(&mut tx, issue.id, Some(actor.id), "milestoned", &new.title).await?;
            actions.push(IssueAction::Milestoned(new));
        }
        tx.commit().await?;
        for action in actions {
            self.record(Activity::Issue { issue_id: issue.id, actor: Some(actor.id), action }).await;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::IssueFilter;

    #[tokio::test]
    async fn milestones() {
        let (core, _dir) = Core::for_tests().await;
        let ada = core.register("ada", "ada@example.com", "password1").await.unwrap();
        let repo = core.create_repo(&ada, "engine", "", false).await.unwrap();
        let other = core.create_repo(&ada, "other", "", false).await.unwrap();

        assert_eq!(parse_due_date("2026-11-01").unwrap(), Some(1_793_491_200));
        assert_eq!(parse_due_date(" ").unwrap(), None);
        assert!(parse_due_date("1 Nov").is_err());
        assert!(core.create_milestone(repo.id, " ", "", None).await.is_err());
        let v1 = core.create_milestone(repo.id, "v1.0", "First", Some(1_793_491_200)).await.unwrap();
        let v2 = core.create_milestone(repo.id, "v2.0", "", None).await.unwrap();
        assert!(core.create_milestone(repo.id, "V1.0", "", None).await.is_err(), "names are unique");
        let foreign = core.create_milestone(other.id, "v1.0", "", None).await.unwrap();
        let titles = |ms: Vec<Milestone>| ms.into_iter().map(|m| m.title).collect::<Vec<_>>();
        assert_eq!(titles(core.milestones(repo.id, Some(true), 0, 10).await.unwrap()), ["v1.0", "v2.0"], "due first");
        assert_eq!(titles(core.milestones(repo.id, Some(true), 1, 10).await.unwrap()), ["v2.0"]);

        let a = core.create_issue(repo.id, &ada, "A", "").await.unwrap();
        let b = core.create_issue(repo.id, &ada, "B", "").await.unwrap();
        assert!(core.set_issue_milestone(&a, &ada, Some(foreign)).await.is_err());
        core.set_issue_milestone(&a, &ada, Some(v1)).await.unwrap();
        core.set_issue_milestone(&b, &ada, Some(v1)).await.unwrap();
        core.set_issue_open(&b, &ada, false).await.unwrap();
        let m = core.milestone(repo.id, v1).await.unwrap().unwrap();
        assert_eq!((m.open_items, m.closed_items, m.progress()), (1, 1, 50));
        assert!(m.is_overdue(1_793_491_200 + 86_400));
        assert!(!m.is_overdue(1_793_491_200 + 3_600));
        let filter = IssueFilter { milestone: Some(v1), ..IssueFilter::default() };
        assert_eq!(core.filtered_counts(repo.id, false, filter).await.unwrap(), (1, 1));

        core.set_issue_milestone(&a, &ada, Some(v2)).await.unwrap();
        core.set_issue_milestone(&a, &ada, Some(v2)).await.unwrap();
        let events: Vec<(String, String)> =
            core.comments(a.id).await.unwrap().into_iter().map(|c| (c.kind, c.body)).collect();
        assert_eq!(events, [
            ("milestoned".into(), "v1.0".into()),
            ("demilestoned".into(), "v1.0".into()),
            ("milestoned".into(), "v2.0".into()),
        ]);

        core.set_milestone_open(repo.id, v1, false).await.unwrap();
        assert_eq!(titles(core.milestones(repo.id, Some(false), 0, 10).await.unwrap()), ["v1.0"]);
        assert_eq!(titles(core.milestones(repo.id, None, 0, 10).await.unwrap()), ["v2.0", "v1.0"], "open first");
        assert_eq!(core.open_milestones(repo.id).await.unwrap(), [(v2, "v2.0".to_owned())]);
        assert_eq!(core.milestone_counts(repo.id).await.unwrap(), (1, 1));
        core.delete_milestone(repo.id, v2).await.unwrap();
        assert_eq!(core.issue_milestone(&a).await.unwrap(), None);
    }
}
