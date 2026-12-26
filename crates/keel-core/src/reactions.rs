//! Reactions (👍 ❤️ 🚀 …) to issues, pull requests and their comments, with
//! GitHub's eight kinds.

use std::collections::HashMap;

use serde_json::{Value, json};
use sqlx::SqliteConnection;

use crate::{Core, Error, Issue, Result, User, invalid, now};

/// The kinds of reaction (GitHub's names) and how they're shown.
pub const REACTIONS: [(&str, &str); 8] = [
    ("+1", "👍"),
    ("-1", "👎"),
    ("laugh", "😄"),
    ("hooray", "🎉"),
    ("confused", "😕"),
    ("heart", "❤️"),
    ("rocket", "🚀"),
    ("eyes", "👀"),
];

/// Names shown for who reacted, beyond which it says "and N more".
const NAMES_SHOWN: usize = 10;

#[derive(Clone, Debug, sqlx::FromRow)]
pub struct Reaction {
    pub id: i64,
    /// `None`: a reaction to the issue or pull request itself.
    pub comment_id: Option<i64>,
    pub user_id: i64,
    pub username: String,
    pub content: String,
    pub created_at: i64,
}

/// One kind of reaction to one thing: how many, and by whom.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReactionGroup {
    pub content: &'static str,
    pub emoji: &'static str,
    pub count: usize,
    /// The first few people (in the order they reacted).
    pub names: Vec<String>,
    /// Whether the viewer is among them.
    pub mine: bool,
}

impl ReactionGroup {
    /// "ada, bob and 3 more reacted with 👍".
    pub fn describe(&self) -> String {
        let shown = self.names.join(", ");
        let more = self.count.saturating_sub(self.names.len());
        if more > 0 { format!("{shown} and {more} more reacted with {}", self.emoji) } else { format!("{shown} reacted with {}", self.emoji) }
    }
}

/// Whether `content` is a kind of reaction, in its canonical form.
pub fn reaction_kind(content: &str) -> Option<&'static str> {
    REACTIONS.iter().map(|(k, _)| *k).find(|k| *k == content)
}

fn reactions_value(rows: &[(String, i64)]) -> Value {
    let mut v = json!({ "total_count": rows.iter().map(|(_, n)| n).sum::<i64>() });
    for (kind, _) in REACTIONS {
        v[kind] = json!(rows.iter().find(|(k, _)| k == kind).map_or(0, |(_, n)| *n));
    }
    v
}

/// [`reactions_value`] for each of `ids`, from how many of each kind there
/// are for each (`rows`).
fn by_id(ids: &[i64], rows: Vec<(i64, String, i64)>) -> HashMap<i64, Value> {
    let mut grouped: HashMap<i64, Vec<(String, i64)>> = HashMap::new();
    for (id, content, count) in rows {
        grouped.entry(id).or_default().push((content, count));
    }
    ids.iter().map(|id| (*id, reactions_value(grouped.get(id).map_or(&[], Vec::as_slice)))).collect()
}

impl Core {
    /// `limit` reactions to the issue or one of its comments from `offset`
    /// on, oldest first; only those of the kind `content`, if it's given.
    pub async fn reactions(
        &self,
        issue_id: i64,
        comment_id: Option<i64>,
        content: Option<&str>,
        offset: i64,
        limit: i64,
    ) -> Result<Vec<Reaction>> {
        Ok(sqlx::query_as(
            "SELECT r.id, r.comment_id, r.user_id, u.username, r.content, r.created_at
             FROM reactions r JOIN users u ON u.id = r.user_id
             WHERE r.issue_id = ?1 AND IFNULL(r.comment_id, 0) = IFNULL(?2, 0) AND (?3 IS NULL OR r.content = ?3)
             ORDER BY r.id LIMIT ?5 OFFSET ?4",
        )
        .bind(issue_id)
        .bind(comment_id)
        .bind(content)
        .bind(offset)
        .bind(limit)
        .fetch_all(&self.db)
        .await?)
    }

    /// The reactions to the issue (`None`) and to these of its comments,
    /// each in [`REACTIONS`] order.
    pub async fn reaction_groups(
        &self,
        issue_id: i64,
        comments: &[i64],
        viewer: Option<i64>,
    ) -> Result<HashMap<Option<i64>, Vec<ReactionGroup>>> {
        #[derive(sqlx::FromRow)]
        struct Row {
            comment_id: Option<i64>,
            content: String,
            count: i64,
            mine: bool,
            names: String,
        }
        let rows: Vec<Row> = sqlx::query_as(
            "SELECT comment_id, content, COUNT(*) AS count, MAX(user_id IS ?3) AS mine,
                json_group_array((SELECT username FROM users WHERE users.id = user_id) ORDER BY id)
                    FILTER (WHERE place <= ?4) AS names
             FROM (SELECT id, comment_id, content, user_id,
                       ROW_NUMBER() OVER (PARTITION BY comment_id, content ORDER BY id) AS place
                   FROM reactions
                   WHERE issue_id = ?1 AND IFNULL(comment_id, 0) IN (SELECT value FROM json_each(?2)))
             GROUP BY comment_id, content",
        )
        .bind(issue_id)
        // 0: the issue itself.
        .bind(json!([&[0], comments].concat()).to_string())
        .bind(viewer)
        .bind(NAMES_SHOWN as i64)
        .fetch_all(&self.db)
        .await?;
        let mut out: HashMap<Option<i64>, Vec<ReactionGroup>> = HashMap::new();
        for row in rows {
            let Some((content, emoji)) = REACTIONS.iter().find(|(kind, _)| *kind == row.content) else { continue };
            out.entry(row.comment_id).or_default().push(ReactionGroup {
                content,
                emoji,
                count: row.count as usize,
                names: serde_json::from_str(&row.names).unwrap_or_default(),
                mine: row.mine,
            });
        }
        for groups in out.values_mut() {
            groups.sort_by_key(|g| REACTIONS.iter().position(|(kind, _)| *kind == g.content));
        }
        Ok(out)
    }

    /// Checks that `comment_id` is a comment of `issue` that can have
    /// reactions (not an event like "closed").
    async fn check_reactable(conn: &mut SqliteConnection, issue: &Issue, comment_id: Option<i64>) -> Result<()> {
        let Some(id) = comment_id else { return Ok(()) };
        let (n,): (i64,) = sqlx::query_as(
            "SELECT COUNT(*) FROM comments WHERE id = ?1 AND issue_id = ?2
               AND kind IN ('comment', 'inline', 'approved', 'changes_requested')",
        )
        .bind(id)
        .bind(issue.id)
        .fetch_one(conn)
        .await?;
        if n == 0 {
            return Err(Error::NotFound);
        }
        Ok(())
    }

    /// Adds `user`'s reaction. Returns it, and whether it is new (rather
    /// than already there).
    pub async fn add_reaction(&self, issue: &Issue, comment_id: Option<i64>, user: &User, content: &str) -> Result<(Reaction, bool)> {
        let Some(content) = reaction_kind(content) else {
            return invalid(format!("Unknown reaction “{content}”."));
        };
        // At once: what it's for can be deleted at any moment.
        let mut tx = self.write_tx().await?;
        Self::check_reactable(&mut tx, issue, comment_id).await?;
        crate::issues::ensure_issue_unarchived(&mut *tx, issue.id).await?;
        let inserted = sqlx::query(
            "INSERT OR IGNORE INTO reactions (issue_id, comment_id, user_id, content, created_at) VALUES (?1, ?2, ?3, ?4, ?5)",
        )
        .bind(issue.id)
        .bind(comment_id)
        .bind(user.id)
        .bind(content)
        .bind(now())
        .execute(&mut *tx)
        .await?
        .rows_affected()
            > 0;
        let reaction = sqlx::query_as(
            "SELECT r.id, r.comment_id, r.user_id, u.username, r.content, r.created_at
             FROM reactions r JOIN users u ON u.id = r.user_id
             WHERE r.issue_id = ?1 AND IFNULL(r.comment_id, 0) = IFNULL(?2, 0) AND r.user_id = ?3 AND r.content = ?4",
        )
        .bind(issue.id)
        .bind(comment_id)
        .bind(user.id)
        .bind(content)
        .fetch_one(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok((reaction, inserted))
    }

    /// Adds `user`'s reaction, or takes it back if it's there. Returns
    /// whether it's there now.
    pub async fn toggle_reaction(&self, issue: &Issue, comment_id: Option<i64>, user: &User, content: &str) -> Result<bool> {
        crate::issues::ensure_issue_unarchived(&self.db, issue.id).await?;
        let removed = sqlx::query(
            "DELETE FROM reactions WHERE issue_id = ?1 AND IFNULL(comment_id, 0) = IFNULL(?2, 0) AND user_id = ?3 AND content = ?4",
        )
        .bind(issue.id)
        .bind(comment_id)
        .bind(user.id)
        .bind(content)
        .execute(&self.db)
        .await?
        .rows_affected()
            > 0;
        if removed {
            return Ok(false);
        }
        self.add_reaction(issue, comment_id, user, content).await?;
        Ok(true)
    }

    /// Deletes reaction `id` to the issue or comment, if it's `user`'s.
    pub async fn delete_reaction(&self, issue: &Issue, comment_id: Option<i64>, user: &User, id: i64) -> Result<()> {
        crate::issues::ensure_issue_unarchived(&self.db, issue.id).await?;
        let deleted = sqlx::query(
            "DELETE FROM reactions WHERE id = ?1 AND issue_id = ?2 AND IFNULL(comment_id, 0) = IFNULL(?3, 0) AND user_id = ?4",
        )
        .bind(id)
        .bind(issue.id)
        .bind(comment_id)
        .bind(user.id)
        .execute(&self.db)
        .await?
        .rows_affected();
        if deleted == 0 {
            return Err(Error::NotFound);
        }
        Ok(())
    }

    /// The number of the issue or pull request that comment `comment_id` of
    /// the repository belongs to.
    pub async fn comment_issue_number(&self, repo_id: i64, comment_id: i64) -> Result<Option<i64>> {
        Ok(sqlx::query_as::<_, (i64,)>(
            "SELECT i.number FROM comments c JOIN issues i ON i.id = c.issue_id WHERE c.id = ?1 AND i.repo_id = ?2",
        )
        .bind(comment_id)
        .bind(repo_id)
        .fetch_optional(&self.db)
        .await?
        .map(|(n,)| n))
    }

    /// Reaction counts in GitHub's format for each of `issues`, by issue
    /// id: without those to its comments.
    pub(crate) async fn issue_reactions_json(&self, issues: &[i64]) -> Result<HashMap<i64, Value>> {
        let rows: Vec<(i64, String, i64)> = sqlx::query_as(
            "SELECT issue_id, content, COUNT(*) FROM reactions
             WHERE issue_id IN (SELECT value FROM json_each(?1)) AND comment_id IS NULL
             GROUP BY issue_id, content",
        )
        .bind(serde_json::to_string(issues).map_err(anyhow::Error::from)?)
        .fetch_all(&self.db)
        .await?;
        Ok(by_id(issues, rows))
    }

    /// The same for comments on `issue_id`, by comment id.
    pub async fn comment_reactions_json(&self, issue_id: i64, comment_ids: &[i64]) -> Result<HashMap<i64, Value>> {
        if comment_ids.is_empty() {
            return Ok(HashMap::new());
        }
        let rows: Vec<(i64, String, i64)> = sqlx::query_as(
            "SELECT comment_id, content, COUNT(*)
             FROM reactions
             WHERE issue_id = ?1 AND comment_id IN (SELECT value FROM json_each(?2))
             GROUP BY comment_id, content",
        )
        .bind(issue_id)
        .bind(serde_json::to_string(comment_ids).map_err(anyhow::Error::from)?)
        .fetch_all(&self.db)
        .await?;
        Ok(by_id(comment_ids, rows))
    }

    pub fn reaction_json(&self, r: &Reaction) -> Value {
        json!({
            "id": r.id,
            "content": r.content,
            "user": { "id": r.user_id, "login": r.username, "html_url": format!("{}/{}", self.config.base_url, r.username) },
            "created_at": crate::activity::time(r.created_at),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn reacting() {
        let (core, _dir) = Core::for_tests().await;
        let ada = core.register("ada", "ada@example.com", "password1").await.unwrap();
        let bob = core.register("bob", "bob@example.com", "password1").await.unwrap();
        let repo = core.create_repo(&ada, "engine", "", false).await.unwrap();
        let issue = core.create_issue(repo.id, &ada, "Crash", "On start").await.unwrap();
        let comment = core.add_comment(&issue, &bob, "Same here").await.unwrap();

        assert!(core.toggle_reaction(&issue, None, &bob, "+1").await.unwrap());
        assert!(core.toggle_reaction(&issue, None, &ada, "+1").await.unwrap());
        assert!(core.toggle_reaction(&issue, None, &ada, "rocket").await.unwrap());
        assert!(core.toggle_reaction(&issue, Some(comment), &ada, "heart").await.unwrap());
        let (_, new) = core.add_reaction(&issue, Some(comment), &ada, "heart").await.unwrap();
        assert!(!new, "adding twice keeps one");
        assert!(core.add_reaction(&issue, None, &ada, "party").await.is_err());
        assert!(matches!(core.add_reaction(&issue, Some(comment + 100), &ada, "eyes").await, Err(Error::NotFound)));

        let groups = core.reaction_groups(issue.id, &[comment], Some(bob.id)).await.unwrap();
        let on_issue = &groups[&None];
        assert_eq!(on_issue.iter().map(|g| (g.content, g.count, g.mine)).collect::<Vec<_>>(), [("+1", 2, true), ("rocket", 1, false)]);
        assert_eq!(on_issue[0].describe(), "bob, ada reacted with 👍");
        assert_eq!(groups[&Some(comment)][0].content, "heart");
        let groups = core.reaction_groups(issue.id, &[], None).await.unwrap();
        assert!(!groups.contains_key(&Some(comment)) && !groups[&None][0].mine, "only what's asked for, and nobody's");
        let rollup = &core.issue_reactions_json(&[issue.id]).await.unwrap()[&issue.id];
        assert_eq!((rollup["total_count"].as_i64(), rollup["+1"].as_i64(), rollup["eyes"].as_i64()), (Some(3), Some(2), Some(0)));

        assert!(!core.toggle_reaction(&issue, None, &bob, "+1").await.unwrap());
        let hearts = core.reactions(issue.id, Some(comment), Some("heart"), 0, 10).await.unwrap();
        assert_eq!(hearts.len(), 1);
        assert!(core.delete_reaction(&issue, Some(comment), &bob, hearts[0].id).await.is_err(), "only your own");
        core.delete_reaction(&issue, Some(comment), &ada, hearts[0].id).await.unwrap();
        assert!(core.reactions(issue.id, Some(comment), None, 0, 10).await.unwrap().is_empty());
        assert_eq!(core.reactions(issue.id, None, None, 0, 10).await.unwrap().len(), 2);
        assert_eq!(core.reactions(issue.id, None, None, 1, 10).await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn names_of_the_first_few() {
        let (core, _dir) = Core::for_tests().await;
        let ada = core.register("ada", "ada@example.com", "password1").await.unwrap();
        let repo = core.create_repo(&ada, "engine", "", false).await.unwrap();
        let issue = core.create_issue(repo.id, &ada, "Crash", "On start").await.unwrap();
        // Not in the order they signed up.
        for n in (1..=12).rev() {
            let user = core.register(&format!("u{n}"), &format!("u{n}@example.com"), "password1").await.unwrap();
            core.add_reaction(&issue, None, &user, "eyes").await.unwrap();
        }
        let groups = core.reaction_groups(issue.id, &[], Some(ada.id)).await.unwrap();
        let eyes = &groups[&None][0];
        assert_eq!((eyes.count, eyes.mine), (12, false));
        assert_eq!(eyes.describe(), "u12, u11, u10, u9, u8, u7, u6, u5, u4, u3 and 2 more reacted with 👀");
    }
}
