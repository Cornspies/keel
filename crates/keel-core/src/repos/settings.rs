//! Changing a repository: its name, description and topics, who can see
//! it, whether it's a template or archived, and whose it is.

use keel_git::Refs;
use serde_json::json;

use crate::{Core, Error, OrgRole, Repo, Result, User, invalid, now, one_line, validate_repo_name};

const MAX_DESCRIPTION: usize = 500;

/// What to change about a repository. What's `None` stays as it is.
#[derive(Clone, Copy, Debug, Default)]
pub struct RepoChange<'a> {
    pub name: Option<&'a str>,
    pub description: Option<&'a str>,
    pub is_private: Option<bool>,
    pub topics: Option<&'a [String]>,
    /// Can be used to start new repositories.
    pub is_template: Option<bool>,
    /// Read-only, see [`Core::access`].
    pub archived: Option<bool>,
}

/// A repository that has a new owner.
#[derive(Debug)]
pub struct Transferred {
    pub repo: Repo,
    /// Its deploy keys, webhooks, push mirrors and collaborators were
    /// removed, as whoever moved it couldn't have added any there.
    pub alone: bool,
    /// The passwords of its mirrors were removed, as they aren't those of
    /// whoever moved it.
    pub without_passwords: bool,
}

impl Core {
    /// Changes a repository as `actor`: everything that's asked for, or
    /// nothing if some of it isn't possible. Returns it as it is then.
    pub async fn change_repo(&self, repo_id: i64, change: RepoChange<'_>, actor: Option<i64>) -> Result<Repo> {
        let before = self.repo_by_id(repo_id).await?.ok_or(Error::NotFound)?;
        let publishing = before.is_private && change.is_private == Some(false);
        let refs = if publishing { self.ref_snapshot(repo_id).await? } else { Refs::new() };

        // Read in the transaction that writes, so that only the change that
        // makes it private revokes mail.
        let mut tx = self.write_tx().await?;
        let before: Repo = sqlx::query_as(concat!(repo_select!(), "WHERE r.id = ?1"))
            .bind(repo_id)
            .fetch_optional(&mut *tx)
            .await?
            .ok_or(Error::NotFound)?;
        // (There are longer ones from when there was no limit.)
        if let Some(description) = change.description.map(one_line)
            && description != before.description
        {
            if description.chars().count() > MAX_DESCRIPTION {
                return invalid(format!("Descriptions can be at most {MAX_DESCRIPTION} characters."));
            }
            sqlx::query("UPDATE repositories SET description = ?2 WHERE id = ?1")
                .bind(repo_id)
                .bind(description)
                .execute(&mut *tx)
                .await?;
        }
        if let Some(topics) = change.topics {
            sqlx::query("DELETE FROM repo_topics WHERE repo_id = ?1").bind(repo_id).execute(&mut *tx).await?;
            for topic in topics {
                sqlx::query("INSERT OR IGNORE INTO repo_topics (repo_id, topic) VALUES (?1, ?2)")
                    .bind(repo_id)
                    .bind(topic)
                    .execute(&mut *tx)
                    .await?;
            }
        }
        if let Some(is_template) = change.is_template {
            sqlx::query("UPDATE repositories SET is_template = ?2 WHERE id = ?1")
                .bind(repo_id)
                .bind(is_template)
                .execute(&mut *tx)
                .await?;
        }
        let archiving = change.archived.filter(|archived| *archived != before.is_archived());
        if let Some(archived) = archiving {
            sqlx::query("UPDATE repositories SET archived_at = ?2 WHERE id = ?1")
                .bind(repo_id)
                .bind(archived.then(now))
                .execute(&mut *tx)
                .await?;
        }
        let visibility = change.is_private.filter(|private| *private != before.is_private);
        if let Some(is_private) = visibility {
            self.set_private_in(&mut tx, &before, is_private, &refs).await?;
        }
        if let Some(name) = change.name.map(str::trim)
            && name != before.name
        {
            self.move_repo_in(&mut tx, &before, before.owner_id, &before.owner, name).await?;
        }
        tx.commit().await?;

        if visibility.is_some() {
            // Whose unread counts include its notifications changed.
            self.unread_cache.invalidate_all();
        }
        let repo = self.repo_by_id(repo_id).await?.ok_or(Error::NotFound)?;
        if let Some(archived) = archiving {
            let action = if archived { "archived" } else { "unarchived" };
            let payload = json!({
                "action": action,
                "repository": self.repo_json(&repo),
                "sender": self.sender_json(actor).await?,
            });
            self.enqueue_webhooks(repo_id, "repository", action, &payload).await?;
            // While it was archived, its pull requests stayed as they were.
            if !archived {
                self.sync_pulls_soon(repo_id);
            }
        }
        Ok(repo)
    }

    /// Makes `repo`, which has `refs`, private or public.
    async fn set_private_in(&self, conn: &mut sqlx::SqliteConnection, repo: &Repo, is_private: bool, refs: &Refs) -> Result<()> {
        let (of_private,): (bool,) = sqlx::query_as("SELECT EXISTS (SELECT 1 FROM repositories WHERE id = ?1 AND is_private)")
            .bind(repo.forked_from)
            .fetch_one(&mut *conn)
            .await?;
        if of_private && !is_private {
            return invalid("Forks of private repositories stay private.");
        }
        sqlx::query("UPDATE repositories SET is_private = ?2 WHERE id = ?1")
            .bind(repo.id)
            .bind(is_private)
            .execute(&mut *conn)
            .await?;
        if is_private {
            // Shuts out those who could only read it while it was public.
            return self.revoke_mail_for_lost_access(&mut *conn, None, Some(repo.id)).await;
        }
        // From now on everybody sees what people did there before. Not what
        // has been removed since, perhaps as nobody else should see it:
        // commits, branches, tags and wiki pages.
        sqlx::query("UPDATE events SET data = json_remove(data, '$.commits') WHERE repo_id = ?1 AND kind IN ('push', 'create_ref')")
            .bind(repo.id)
            .execute(&mut *conn)
            .await?;
        sqlx::query(
            "DELETE FROM events WHERE repo_id = ?1 AND kind IN ('push', 'create_ref', 'delete_ref')
               AND ref_name NOT IN (SELECT value FROM json_each(?2))",
        )
        .bind(repo.id)
        .bind(json!(refs.keys().collect::<Vec<_>>()).to_string())
        .execute(&mut *conn)
        .await?;
        sqlx::query(
            "UPDATE events SET data = json_object('count', COALESCE(json_extract(data, '$.count'), json_array_length(data, '$.pages'), 1))
             WHERE repo_id = ?1 AND kind = 'wiki'",
        )
        .bind(repo.id)
        .execute(&mut *conn)
        .await?;
        Ok(())
    }

    /// Gives `repo` a new owner or name. The old name redirects to it.
    async fn move_repo_in(&self, conn: &mut sqlx::SqliteConnection, repo: &Repo, owner_id: i64, owner: &str, name: &str) -> Result<()> {
        validate_repo_name(name)?;
        let moved = sqlx::query("UPDATE repositories SET owner_id = ?2, name = ?3 WHERE id = ?1")
            .bind(repo.id)
            .bind(owner_id)
            .bind(name)
            .execute(&mut *conn)
            .await;
        match moved {
            Err(sqlx::Error::Database(e)) if e.is_unique_violation() => {
                return invalid(format!("{owner} already has a repository named “{name}”."));
            }
            r => r?,
        };
        sqlx::query("DELETE FROM repo_redirects WHERE owner_id = ?1 AND name = ?2")
            .bind(owner_id)
            .bind(name)
            .execute(&mut *conn)
            .await?;
        // A change of case only needs no redirect (names ignore case).
        if owner_id != repo.owner_id || !name.eq_ignore_ascii_case(&repo.name) {
            sqlx::query(
                "INSERT INTO repo_redirects (owner_id, name, repo_id, created_at) VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT (owner_id, name) DO UPDATE SET repo_id = excluded.repo_id, created_at = excluded.created_at",
            )
            .bind(repo.owner_id)
            .bind(&repo.name)
            .bind(repo.id)
            .bind(now())
            .execute(&mut *conn)
            .await?;
        }
        Ok(())
    }

    /// Changes the description, and who can see the repository.
    pub async fn update_repo(&self, repo_id: i64, description: &str, is_private: bool) -> Result<()> {
        let change = RepoChange { description: Some(description), is_private: Some(is_private), ..Default::default() };
        self.change_repo(repo_id, change, None).await.map(drop)
    }

    /// Renames a repository. The old name redirects to it.
    pub async fn rename_repo(&self, repo: &Repo, new_name: &str) -> Result<Repo> {
        self.change_repo(repo.id, RepoChange { name: Some(new_name), ..Default::default() }, None).await
    }

    pub async fn set_template(&self, repo_id: i64, is_template: bool) -> Result<()> {
        self.change_repo(repo_id, RepoChange { is_template: Some(is_template), ..Default::default() }, None).await.map(drop)
    }

    /// Replaces a repository's topics.
    pub async fn set_topics(&self, repo_id: i64, topics: &[String]) -> Result<()> {
        self.change_repo(repo_id, RepoChange { topics: Some(topics), ..Default::default() }, None).await.map(drop)
    }

    /// Archives `repo_id` (makes it read-only: see
    /// [`access`](Self::access)), or unarchives it, as `actor`; webhooks
    /// hear of it.
    pub async fn set_archived(&self, repo_id: i64, archived: bool, actor: Option<i64>) -> Result<()> {
        self.change_repo(repo_id, RepoChange { archived: Some(archived), ..Default::default() }, actor).await.map(drop)
    }

    /// Moves a repository to `new_owner`: only the repository owner, an
    /// owner of the owning organization, or a site administrator may transfer
    /// it, to themselves or an organization they belong to. The old name
    /// redirects to it.
    pub async fn transfer_repo(&self, repo: &Repo, actor: &User, new_owner: &User) -> Result<Transferred> {
        let owns = async |owner_id: i64| -> Result<bool> {
            Ok(owner_id == actor.id || self.org_role(owner_id, actor.id).await? == Some(OrgRole::Owner))
        };
        let its_owner = owns(repo.owner_id).await?;
        if !its_owner && !actor.is_admin {
            return invalid("Only the repository's owner or an organization owner can transfer it.");
        }
        if new_owner.id == repo.owner_id {
            return invalid(format!("{} already owns it.", new_owner.username));
        }
        if !self.can_create_repo_in(new_owner, actor).await? {
            return invalid(format!("You can't move repositories to {}.", new_owner.username));
        }
        self.check_repo_limit(new_owner).await?;
        let room = self.reserve_storage(new_owner.id, self.repo_storage(repo.id, true).await?).await?;
        // A member of an organization can't add these to its repositories,
        // so they can't bring any along, either: they'd go on working when
        // they aren't a member any more.
        let alone = !actor.is_admin && !owns(new_owner.id).await?;

        let mut tx = self.write_tx().await?;
        // Others may have been moved there meanwhile.
        self.check_repo_limit_in(&mut *tx, new_owner).await?;
        self.move_repo_in(&mut tx, repo, new_owner.id, &new_owner.username, &repo.name).await?;
        // Cards on the boards of the organization that had it, and what
        // they left in its issues, name what's only for that one's members.
        for sql in [
            "DELETE FROM project_cards
             WHERE project_id IN (SELECT id FROM projects WHERE owner_id = ?2) AND issue_id IN (SELECT id FROM issues WHERE repo_id = ?1)",
            "DELETE FROM comments
             WHERE issue_id IN (SELECT id FROM issues WHERE repo_id = ?1)
               AND kind IN ('added_to_project', 'moved_columns_in_project', 'removed_from_project')
               AND json_valid(body) AND json_extract(body, '$.org') IS NOT NULL",
            "DELETE FROM pinned_repos WHERE repo_id = ?1 AND owner_id = ?2",
        ] {
            sqlx::query(sql).bind(repo.id).bind(repo.owner_id).execute(&mut *tx).await?;
        }
        if alone {
            for sql in [
                "DELETE FROM deploy_keys WHERE repo_id = ?1",
                "DELETE FROM webhooks WHERE repo_id = ?1",
                "DELETE FROM push_mirrors WHERE repo_id = ?1",
                "DELETE FROM collaborators WHERE repo_id = ?1",
            ] {
                sqlx::query(sql).bind(repo.id).execute(&mut *tx).await?;
            }
        }
        let mut without_passwords = false;
        if !its_owner {
            for sql in [
                "UPDATE mirrors SET username = '', password = '' WHERE repo_id = ?1 AND password != ''",
                "UPDATE push_mirrors SET username = '', password = '' WHERE repo_id = ?1 AND password != ''",
            ] {
                without_passwords |= sqlx::query(sql).bind(repo.id).execute(&mut *tx).await?.rows_affected() > 0;
            }
        }
        if !new_owner.is_org() {
            sqlx::query("INSERT OR IGNORE INTO watches (user_id, repo_id, created_at) VALUES (?1, ?2, ?3)")
                .bind(new_owner.id)
                .bind(repo.id)
                .bind(now())
                .execute(&mut *tx)
                .await?;
        }
        // Those who could only read it at its old owner's.
        self.revoke_mail_for_lost_access(&mut *tx, None, Some(repo.id)).await?;
        tx.commit().await?;
        room.stored();
        self.unread_cache.invalidate_all();
        let repo = self.repo_by_id(repo.id).await?.ok_or(Error::NotFound)?;
        Ok(Transferred { repo, alone, without_passwords })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::events::EventTarget;
    use crate::{Access, HookOwner, Place, ProjectOwner};

    #[tokio::test]
    async fn everything_or_nothing() {
        let (core, _dir) = Core::for_tests().await;
        let ada = core.register("ada", "ada@example.com", "password1").await.unwrap();
        let repo = core.create_repo(&ada, "engine", "Old", true).await.unwrap();
        core.create_repo(&ada, "taken", "", false).await.unwrap();
        let topics = ["rust".to_owned()];
        let change = RepoChange {
            name: Some("taken"),
            description: Some("New"),
            is_private: Some(false),
            topics: Some(&topics),
            is_template: Some(true),
            archived: Some(true),
        };
        assert!(core.change_repo(repo.id, change, None).await.is_err());
        let now = core.repo_by_id(repo.id).await.unwrap().unwrap();
        assert_eq!((now.name.as_str(), now.description.as_str(), now.topics().count()), ("engine", "Old", 0));
        assert_eq!((now.is_private, now.is_template, now.is_archived()), (true, false, false));
        let now = core.change_repo(repo.id, RepoChange { name: Some("motor"), ..change }, None).await.unwrap();
        assert_eq!((now.name.as_str(), now.description.as_str(), now.topics().count()), ("motor", "New", 1));
        assert_eq!((now.is_private, now.is_template, now.is_archived()), (false, true, true));

        // A description from when there was no limit doesn't get in the way.
        let long = "a".repeat(MAX_DESCRIPTION + 1);
        sqlx::query("UPDATE repositories SET description = ?2 WHERE id = ?1").bind(repo.id).bind(&long).execute(&core.db).await.unwrap();
        core.update_repo(repo.id, &long, true).await.unwrap();
        assert!(core.update_repo(repo.id, &format!("{long}b"), true).await.is_err());
    }

    #[tokio::test]
    async fn publishing() {
        let (core, _dir) = Core::for_tests().await;
        let ada = core.register("ada", "ada@example.com", "password1").await.unwrap();
        let repo = core.create_repo(&ada, "engine", "", true).await.unwrap();
        core.git(repo.id, |g| {
            let who = keel_git::Identity::new("ada", "ada@example.com");
            g.commit_files("main", None, &[("a", Some(b"x"))], "A", &who)
        })
        .await
        .unwrap();
        let add = async |kind, ref_name: Option<&str>, data| {
            let target = EventTarget { ref_name: ref_name.map(str::to_owned), ..EventTarget::default() };
            core.add_event(repo.id, Some(ada.id), kind, target, data).await.unwrap();
        };
        let pushed = json!({ "count": 2, "commits": [{ "sha": "abcdef0", "summary": "Secret plan" }] });
        add("push", Some("refs/heads/main"), pushed.clone()).await;
        add("create_ref", Some("refs/heads/secret-plan"), pushed).await;
        add("delete_ref", Some("refs/heads/secret-plan"), json!({})).await;
        add("wiki", None, json!({ "count": 1, "pages": [{ "name": "Secret-plan", "action": "deleted" }] })).await;
        let entries = async || {
            let events = core.user_events(ada.id, None, None, 10).await.unwrap();
            events.into_iter().map(|e| (e.kind, e.ref_name, e.data)).collect::<Vec<_>>()
        };
        assert!(entries().await.is_empty());
        core.update_repo(repo.id, "", false).await.unwrap();
        assert_eq!(entries().await, [
            ("wiki".into(), None, r#"{"count":1}"#.into()),
            ("push".into(), Some("refs/heads/main".into()), r#"{"count":2}"#.into()),
        ]);
        // What comes later has its commits, also when it's saved again.
        add("push", Some("refs/heads/main"), json!({ "count": 1, "commits": [{ "sha": "1234567", "summary": "News" }] })).await;
        core.update_repo(repo.id, "Engine", false).await.unwrap();
        assert!(entries().await[0].2.contains("News"));
    }

    #[tokio::test]
    async fn what_comes_along() {
        let (core, _dir) = Core::for_tests().await;
        let root = core.register("sysop", "sysop@example.com", "password1").await.unwrap();
        let ada = core.register("ada", "ada@example.com", "password1").await.unwrap();
        let bob = core.register("bob", "bob@example.com", "password1").await.unwrap();
        core.register("eve", "eve@example.com", "password1").await.unwrap();
        core.register("dan", "dan@example.com", "password1").await.unwrap();
        let acme = core.create_org(&ada, "acme").await.unwrap();
        let initech = core.create_org(&ada, "initech").await.unwrap();
        core.set_org_member(&acme, "bob", OrgRole::Member).await.unwrap();
        let equipped = async |owner: &User, name: &str| {
            let repo = core.create_repo(owner, name, "", false).await.unwrap();
            // (A key can only be used once.)
            let key = format!("ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAICfostx/oKp+O+xjcX255z9zQFvnoQ+vdTuFIYxBV8{name}");
            core.add_deploy_key(&repo, owner, "ci", &key, true).await.unwrap();
            core.create_webhook(HookOwner::Repo(repo.id), "https://93.184.216.34/h", "s", &["push".into()], true).await.unwrap();
            core.add_push_mirror(repo.id, "https://93.184.216.34/m", "u", "p").await.unwrap();
            core.set_collaborator(&repo, "eve", Access::Admin).await.unwrap();
            core.add_collaborator(&repo, owner, "dan", Access::Admin).await.unwrap();
            repo
        };
        let there = async |repo: &Repo| {
            (
                core.deploy_keys(repo.id).await.unwrap().len(),
                core.webhooks(HookOwner::Repo(repo.id)).await.unwrap().len(),
                core.push_mirrors(repo.id).await.unwrap().len(),
                core.collaborators(repo.id).await.unwrap().len(),
                core.invitations_to(Place::Repo(repo.id)).await.unwrap().len(),
            )
        };
        let password = async |repo: &Repo| {
            let id = core.push_mirrors(repo.id).await.unwrap()[0].id;
            core.push_mirror_remote(id).await.unwrap().unwrap().password
        };

        // A member can't let anybody into the organization's repositories.
        let tool = equipped(&bob, "AA").await;
        let moved = core.transfer_repo(&tool, &bob, &acme).await.unwrap();
        assert!(moved.alone);
        assert_eq!((moved.repo.owner.as_str(), there(&tool).await), ("acme", (0, 0, 0, 0, 0)));

        // An owner can, and everything goes on working.
        let engine = equipped(&ada, "BB").await;
        let moved = core.transfer_repo(&engine, &ada, &acme).await.unwrap();
        assert!(!moved.alone && !moved.without_passwords);
        assert_eq!((there(&engine).await, password(&engine).await.as_str()), ((1, 1, 1, 1, 1), "p"));

        // Names of an organization's boards don't go to the next one's
        // members. The repository's own boards come along.
        let engine = moved.repo;
        let issue = core.create_issue(engine.id, &ada, "Crash", "").await.unwrap();
        for owner in [ProjectOwner::Org(acme.id), ProjectOwner::Repo(engine.id)] {
            let board = core.create_project(owner, &ada, "Before the merger", "", true).await.unwrap();
            let column = core.project_columns(board.id).await.unwrap()[0].id;
            core.add_issue_card(&board, column, &issue, &ada).await.unwrap();
        }
        let entries = async || core.comments(issue.id).await.unwrap().len();
        assert_eq!((entries().await, core.issue_cards(issue.id).await.unwrap().len()), (2, 2));
        let moved = core.transfer_repo(&engine, &ada, &initech).await.unwrap();
        assert_eq!((entries().await, core.issue_cards(issue.id).await.unwrap().len()), (1, 1));

        // An administrator who takes it doesn't get its owner's passwords.
        let moved = core.transfer_repo(&moved.repo, &root, &root).await.unwrap();
        assert!(!moved.alone && moved.without_passwords);
        assert_eq!((there(&engine).await, password(&engine).await.as_str()), ((1, 1, 1, 1, 0), ""), "ada can't invite there any more");
    }
}
