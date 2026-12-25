//! The activity feed: what happened in repositories, for the home page
//! (repositories you watch, and what you did) and profiles (what someone
//! did). Only repositories the viewer can read are included.

use serde_json::Value;

use crate::{Core, Repo, Result, User, now};

/// Events older than this are deleted at startup.
const KEEP_DAYS: i64 = 365;

#[derive(Clone, Debug, sqlx::FromRow)]
pub struct Event {
    pub id: i64,
    pub owner: String,
    pub repo: String,
    pub actor: Option<String>,
    /// `push`, `create_ref`, `delete_ref`, `refs` (a push of more of them
    /// than have an entry each), `issue`, `comment`, `release`, `wiki`,
    /// `star`, `repo_created` or `fork`.
    pub kind: String,
    pub ref_name: Option<String>,
    pub issue_number: Option<i64>,
    pub issue_title: Option<String>,
    pub is_pull: Option<bool>,
    pub release_tag: Option<String>,
    pub release_title: Option<String>,
    /// How a comment starts, as it is now.
    pub excerpt: Option<String>,
    /// What a fork was made of, if the viewer can read it.
    pub parent: Option<String>,
    /// Details as JSON, see [`details`](Self::details).
    pub data: String,
    pub created_at: i64,
}

impl Event {
    /// Details, e.g. `{"action": "opened"}` or a push's commits.
    pub fn details(&self) -> Value {
        serde_json::from_str(&self.data).unwrap_or(Value::Null)
    }
}

/// SQL condition: repository `$r` is readable by user `?1` (-1: nobody
/// signed in), who is a site admin if `?2`.
macro_rules! readable {
    ($r:literal) => {
        concat!(
            "(", $r, ".is_private = 0 OR ?2 OR ", $r, ".owner_id = ?1
              OR EXISTS (SELECT 1 FROM collaborators c WHERE c.repo_id = ", $r, ".id AND c.user_id = ?1)
              OR EXISTS (SELECT 1 FROM org_members m WHERE m.org_id = ", $r, ".owner_id AND m.user_id = ?1))"
        )
    };
}

/// Entries that `?1` can read, up to further conditions. What's been
/// deleted since isn't there: comments (whose id could once be given to
/// another one, hence the comparison of issue and author).
macro_rules! event_select {
    () => {
        concat!(
            "SELECT e.id, o.username AS owner, r.name AS repo, a.username AS actor, e.kind, e.ref_name,
                i.number AS issue_number, i.title AS issue_title, i.is_pull, rl.tag AS release_tag,
                rl.title AS release_title,
                -- Not under the name of its author if somebody else wrote it.
                IIF(c.edited_by IS NULL OR c.edited_by IS c.author_id, substr(c.body, 1, 200), NULL) AS excerpt,
                (SELECT po.username || '/' || p.name FROM repositories p JOIN users po ON po.id = p.owner_id
                 WHERE e.kind = 'fork' AND p.id = r.forked_from AND ", readable!("p"), ") AS parent,
                e.data, e.created_at
             FROM events e
             JOIN repositories r ON r.id = e.repo_id
             JOIN users o ON o.id = r.owner_id
             LEFT JOIN users a ON a.id = e.actor_id
             LEFT JOIN issues i ON i.id = e.issue_id
             LEFT JOIN releases rl ON rl.id = e.release_id
             LEFT JOIN comments c ON e.kind = 'comment' AND c.id = json_extract(e.data, '$.comment_id')
                AND c.issue_id = e.issue_id AND c.author_id IS e.actor_id
             WHERE (e.kind != 'comment' OR c.id IS NOT NULL) AND ", readable!("r"), " AND "
        )
    };
}

/// SQL condition: the comment that entry `e` is about, if it's about one, is
/// still there (see [`event_select!`]).
macro_rules! still_there {
    () => {
        "(e.kind != 'comment' OR EXISTS (SELECT 1 FROM comments c WHERE c.id = json_extract(e.data, '$.comment_id')
            AND c.issue_id = e.issue_id AND c.author_id IS e.actor_id))"
    };
}

/// What to attach an event to.
#[derive(Default)]
pub(crate) struct EventTarget {
    pub ref_name: Option<String>,
    pub issue_id: Option<i64>,
    pub release_id: Option<i64>,
}

impl Core {
    pub(crate) async fn add_event(&self, repo_id: i64, actor: Option<i64>, kind: &str, target: EventTarget, data: Value) -> Result<()> {
        sqlx::query(
            "INSERT INTO events (repo_id, actor_id, kind, ref_name, issue_id, release_id, data, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        )
        .bind(repo_id)
        .bind(actor)
        .bind(kind)
        .bind(target.ref_name)
        .bind(target.issue_id)
        .bind(target.release_id)
        .bind(data.to_string())
        .bind(now())
        .execute(&self.db)
        .await?;
        Ok(())
    }

    /// The home page feed: events in repositories `viewer` watches, and
    /// their own, newest first, older than event `before` (for paging).
    ///
    /// The newest of each kind are found by themselves, so that a page takes
    /// as long as it's long, not as long as the feed is.
    pub async fn feed(&self, viewer: &User, before: Option<i64>, limit: i64) -> Result<Vec<Event>> {
        Ok(sqlx::query_as(concat!(
            event_select!(),
            "e.id IN (
                SELECT id FROM (
                    SELECT e.id FROM events e INDEXED BY events_actor JOIN repositories r ON r.id = e.repo_id
                    WHERE e.actor_id = ?1 AND e.id < ?3 AND ", still_there!(), " AND ", readable!("r"), "
                    ORDER BY e.id DESC LIMIT ?4)
                UNION
                SELECT id FROM (
                    SELECT e.id FROM events e INDEXED BY events_repo
                    WHERE e.repo_id IN (SELECT w.repo_id FROM watches w JOIN repositories r ON r.id = w.repo_id
                                        WHERE w.user_id = ?1 AND ", readable!("r"), ")
                        AND e.id < ?3 AND ", still_there!(), "
                    ORDER BY e.id DESC LIMIT ?4))
             ORDER BY e.id DESC LIMIT ?4"
        ))
        .bind(viewer.id)
        .bind(viewer.is_admin)
        .bind(before.unwrap_or(i64::MAX))
        .bind(limit)
        .fetch_all(&self.db)
        .await?)
    }

    /// What `actor` did, in repositories `viewer` can read.
    pub async fn user_events(&self, actor: i64, viewer: Option<&User>, before: Option<i64>, limit: i64) -> Result<Vec<Event>> {
        Ok(sqlx::query_as(concat!(
            event_select!(),
            "e.actor_id = ?5 AND e.id < ?3 ORDER BY e.id DESC LIMIT ?4"
        ))
        .bind(viewer.map_or(-1, |v| v.id))
        .bind(viewer.is_some_and(|v| v.is_admin))
        .bind(before.unwrap_or(i64::MAX))
        .bind(limit)
        .bind(actor)
        .fetch_all(&self.db)
        .await?)
    }

    pub(crate) async fn prune_events(&self) -> Result<()> {
        self.in_parts(
            "DELETE FROM events WHERE id IN (SELECT id FROM events WHERE created_at < ?1 LIMIT ?2)",
            now() - KEEP_DAYS * 86_400,
        )
        .await?;
        Ok(())
    }

    /// Records that `actor` created `repo`, perhaps as a fork.
    pub async fn repo_created_event(&self, repo: &Repo, actor: &User) -> Result<()> {
        let kind = if repo.forked_from.is_some() { "fork" } else { "repo_created" };
        self.add_event(repo.id, Some(actor.id), kind, EventTarget::default(), serde_json::json!({})).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn feeds() {
        let (core, _dir) = Core::for_tests().await;
        let ada = core.register("ada", "ada@example.com", "password1").await.unwrap();
        let bob = core.register("bob", "bob@example.com", "password1").await.unwrap();
        let eve = core.register("eve", "eve@example.com", "password1").await.unwrap();
        let public = core.create_repo(&ada, "engine", "", false).await.unwrap();
        let secret = core.create_repo(&ada, "secret", "", true).await.unwrap();
        core.repo_created_event(&public, &ada).await.unwrap();
        core.repo_created_event(&secret, &ada).await.unwrap();
        let issue = core.create_issue(public.id, &bob, "Crash", "").await.unwrap();
        let comment = core.add_comment(&issue, &bob, "Details").await.unwrap();

        // Ada watches her repositories: she sees everything there.
        let kinds = |events: Vec<Event>| events.into_iter().map(|e| e.kind).collect::<Vec<_>>();
        assert_eq!(kinds(core.feed(&ada, None, 10).await.unwrap()), ["comment", "issue", "repo_created", "repo_created"]);
        let feed = core.feed(&ada, None, 10).await.unwrap();
        assert_eq!((feed[1].issue_title.as_deref(), feed[1].details()["action"].as_str()), (Some("Crash"), Some("opened")));
        // Paging.
        assert_eq!(core.feed(&ada, Some(feed[1].id), 10).await.unwrap().len(), 2);
        // Bob sees his own activity; eve sees nothing until she watches.
        assert_eq!(kinds(core.feed(&bob, None, 10).await.unwrap()), ["comment", "issue"]);
        assert!(core.feed(&eve, None, 10).await.unwrap().is_empty());
        core.set_watching(eve.id, public.id, true).await.unwrap();
        assert_eq!(core.feed(&eve, None, 10).await.unwrap().len(), 3);

        // Profiles only show what the viewer may read.
        assert_eq!(core.user_events(ada.id, None, None, 10).await.unwrap().len(), 1);
        assert_eq!(core.user_events(ada.id, Some(&ada), None, 10).await.unwrap().len(), 2);

        // Comments are shown as they are now, and not when they're deleted.
        let excerpt = async || core.feed(&bob, None, 1).await.unwrap()[0].excerpt.clone();
        assert_eq!(excerpt().await.as_deref(), Some("Details"));
        let comment = core.comment(issue.id, comment).await.unwrap().unwrap();
        core.edit_comment(&comment, &bob, "No details", None).await.unwrap();
        assert_eq!(excerpt().await.as_deref(), Some("No details"));
        core.edit_comment(&comment, &ada, "I love ada", None).await.unwrap();
        assert_eq!(excerpt().await, None, "bob didn't write that");
        core.delete_comment(&comment, &ada).await.unwrap();
        assert_eq!(kinds(core.feed(&bob, None, 10).await.unwrap()), ["issue"]);

        // What was forked is only named to those who can read it.
        let fork = core.fork_repo(&public, &bob, "engine").await.unwrap();
        core.repo_created_event(&fork, &bob).await.unwrap();
        let parent = async |viewer| core.user_events(bob.id, Some(viewer), None, 1).await.unwrap()[0].parent.clone();
        assert_eq!(parent(&eve).await.as_deref(), Some("ada/engine"));
        core.update_repo(public.id, "", true).await.unwrap();
        assert_eq!(parent(&eve).await, None);
        assert_eq!(parent(&ada).await.as_deref(), Some("ada/engine"));
    }
}
