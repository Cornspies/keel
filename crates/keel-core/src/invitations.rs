//! Invitations: whoever is added to an organization or a repository has to
//! accept that first, and so does a member who's to be an owner. (The
//! accounts that administrators make for others are
//! [`invite_user`](Core::invite_user)'s.)
//!
//! An invitation works for 30 days, and while whoever sent it could still
//! send it. That's looked up whenever it matters (`working_invitations`), so
//! there's nothing to do when somebody loses their rights, an account is
//! disabled, or a repository is moved.
//!
//! Its row stays for those 30 days, unless it's accepted. How often somebody
//! is invited goes by the rows, so declining, withdrawing or deleting the
//! organization doesn't make room for more.

use sqlx::SqliteConnection;

use crate::{Access, Core, Error, OrgRole, Repo, Result, User, conflict, invalid, now};

/// How long an invitation works, and its row stays, in seconds. (Also in
/// `working_invitations`.)
const LASTS: i64 = 30 * 86_400;
/// Invitations of the last 30 days that weren't accepted: how many one
/// person gets from another, and how many somebody sends altogether. Site
/// administrators send as many as they want.
const TO_ONE_PERSON: i64 = 10;
const TO_ANYBODY: i64 = 100;

const GONE: &str = "This invitation doesn’t work any more: it was answered or withdrawn, it’s older than 30 days, or whoever sent it can’t invite anybody there now.";

/// SQL condition: user `b` may add people to organization `o`, or to its or
/// their repository `r`, as [`Core::granted_access`] decides.
macro_rules! may_add {
    () => {
        "(b.disabled_at IS NULL
          AND (b.is_admin OR b.id = o.id
               OR EXISTS (SELECT 1 FROM org_members m WHERE m.org_id = o.id AND m.user_id = b.id AND m.role = 'owner')
               OR EXISTS (SELECT 1 FROM collaborators c WHERE c.repo_id = r.id AND c.user_id = b.id AND c.role = 'admin')))"
    };
}

/// SQL: invitations `n` that work, those that were declined, too, and `b`,
/// who sent them. `o` is the organization, or the owner of repository `r`.
/// More conditions can follow.
macro_rules! working_invitations {
    () => {
        concat!(
            " FROM invitations n
              LEFT JOIN repositories r ON r.id = n.repo_id
              JOIN users o ON o.id = COALESCE(r.owner_id, n.org_id)
              JOIN users b ON b.id = n.inviter_id
              WHERE n.withdrawn = 0 AND n.since > unixepoch() - 30 * 86400 AND n.user_id != o.id AND ",
            $crate::invitations::may_add!()
        )
    };
}
pub(crate) use {may_add, working_invitations};

/// SQL: them as [`Invitation`]s.
macro_rules! select_invitations {
    () => {
        concat!(
            "SELECT n.id, n.org_id, n.repo_id, o.username AS owner, r.name AS repo, COALESCE(r.is_private, 0) AS is_private, n.role,
                (SELECT username FROM users WHERE id = n.user_id) AS username, b.username AS inviter, n.declined, n.since",
            working_invitations!()
        )
    };
}

/// What somebody is invited to, by its id.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Place {
    Org(i64),
    Repo(i64),
}

impl Place {
    /// `org_id` and `repo_id` of its invitations.
    fn ids(self) -> (Option<i64>, Option<i64>) {
        match self {
            Self::Org(id) => (Some(id), None),
            Self::Repo(id) => (None, Some(id)),
        }
    }
}

#[derive(Clone, Debug, sqlx::FromRow)]
pub struct Invitation {
    pub id: i64,
    org_id: Option<i64>,
    repo_id: Option<i64>,
    /// The organization, or the repository's owner.
    pub owner: String,
    pub repo: Option<String>,
    pub is_private: bool,
    /// `member` or `owner`, or `read`, `write` or `admin`.
    pub role: String,
    pub username: String,
    pub inviter: String,
    pub declined: bool,
    /// When they were invited, or declined.
    pub since: i64,
}

impl Invitation {
    /// `acme`, or `ada/tool`.
    pub fn place(&self) -> String {
        match &self.repo {
            Some(repo) => format!("{}/{repo}", self.owner),
            None => self.owner.clone(),
        }
    }
}

/// What's before and after the place in `ada invited you … acme …`.
pub fn invited_to(role: &str) -> (&'static str, &'static str) {
    match role {
        "member" => ("to be a member of", ""),
        "owner" => ("to be an owner of", ""),
        "admin" => ("to", " with admin access"),
        "write" => ("to", " with write access"),
        _ => ("to", " with read access"),
    }
}

impl Core {
    /// Invites somebody as a collaborator, on behalf of `by`, who may do so.
    /// Whoever is one already has the new role at once, and so does `by`:
    /// then it's `true`.
    pub async fn add_collaborator(&self, repo: &Repo, by: &User, username: &str, role: Access) -> Result<bool> {
        let user = self.collaborator_named(repo, username, role).await?;
        let mut tx = self.write_tx().await?;
        Self::still_may_add(&mut tx, Place::Repo(repo.id), by).await?;
        let (is_in,): (bool,) = sqlx::query_as("SELECT EXISTS (SELECT 1 FROM collaborators WHERE repo_id = ?1 AND user_id = ?2)")
            .bind(repo.id)
            .bind(user.id)
            .fetch_one(&mut *tx)
            .await?;
        let at_once = is_in || user.id == by.id;
        if at_once {
            Self::set_collaborator_in(&mut tx, repo.id, user.id, role).await?;
        } else {
            let name = format!("{}/{}", repo.owner, repo.name);
            self.invite_in(&mut tx, Place::Repo(repo.id), &name, role.role_name(), by, &user).await?;
        }
        tx.commit().await?;
        self.unread_cache.invalidate(&user.id);
        if at_once { self.auto_merge_soon(repo.id) } else { self.mail_wakeup.notify_one() }
        Ok(at_once)
    }

    /// Invites somebody as a member or an owner, on behalf of `by`, who may
    /// do so. Whoever is in has the new role at once, except a member who's
    /// to be an owner: they could be left as the only one, who can't leave.
    /// `by` has any role at once. Then it's `true`.
    pub async fn add_org_member(&self, org: &User, by: &User, username: &str, role: OrgRole) -> Result<bool> {
        let user = self.person_named(username).await?;
        let mut tx = self.write_tx().await?;
        Self::still_may_add(&mut tx, Place::Org(org.id), by).await?;
        let (is_in,): (bool,) =
            sqlx::query_as("SELECT EXISTS (SELECT 1 FROM org_members WHERE org_id = ?1 AND user_id = ?2 AND (role = 'owner' OR ?3 = 'member'))")
                .bind(org.id)
                .bind(user.id)
                .bind(role.as_str())
                .fetch_one(&mut *tx)
                .await?;
        let at_once = is_in || user.id == by.id;
        if at_once {
            self.set_org_member_in(&mut tx, org.id, user.id, role).await?;
        } else {
            self.invite_in(&mut tx, Place::Org(org.id), &org.username, role.as_str(), by, &user).await?;
        }
        tx.commit().await?;
        self.unread_cache.invalidate(&user.id);
        if at_once { self.auto_merge_soon_in(Some(org.id)) } else { self.mail_wakeup.notify_one() }
        Ok(at_once)
    }

    /// Errors if `by` can't add people to `place` any more, or if that's
    /// gone. They could when the page was loaded, but if somebody is being
    /// removed right now, they'd have themselves back in otherwise.
    async fn still_may_add(conn: &mut SqliteConnection, place: Place, by: &User) -> Result<()> {
        let (org_id, repo_id) = place.ids();
        let (may,): (bool,) = sqlx::query_as(concat!(
            "SELECT EXISTS (SELECT 1 FROM users b LEFT JOIN repositories r ON r.id = ?2
                            JOIN users o ON o.id = COALESCE(r.owner_id, ?1)
                            WHERE b.id = ?3 AND ",
            may_add!(),
            ")",
        ))
        .bind(org_id)
        .bind(repo_id)
        .bind(by.id)
        .fetch_one(conn)
        .await?;
        if may { Ok(()) } else { Err(Error::NotFound) }
    }

    /// Invites `user` to `place`, which is called `name`. If they were in
    /// the last 30 days, that one is changed, and they get no other email.
    /// If they had declined it, it stays that way (they can still accept).
    async fn invite_in(&self, conn: &mut SqliteConnection, place: Place, name: &str, role: &str, by: &User, user: &User) -> Result<()> {
        let (org_id, repo_id) = place.ids();
        let oldest = now() - LASTS;
        // One that's too old may not have been pruned yet.
        sqlx::query("DELETE FROM invitations WHERE (org_id = ?1 OR repo_id = ?2) AND user_id = ?3 AND since <= ?4")
            .bind(org_id)
            .bind(repo_id)
            .bind(user.id)
            .bind(oldest)
            .execute(&mut *conn)
            .await?;
        if !by.is_admin {
            let (to_them, all): (i64, i64) = sqlx::query_as(
                "SELECT COUNT(CASE WHEN user_id = ?4 THEN 1 END), COUNT(*) FROM invitations
                 WHERE inviter_id = ?3 AND since > ?5 AND NOT (org_id IS ?1 AND repo_id IS ?2 AND user_id = ?4)",
            )
            .bind(org_id)
            .bind(repo_id)
            .bind(by.id)
            .bind(user.id)
            .bind(oldest)
            .fetch_one(&mut *conn)
            .await?;
            if to_them >= TO_ONE_PERSON {
                return invalid(format!(
                    "{} hasn’t accepted {to_them} of your invitations from the last 30 days. You can invite them to more once they accept some, or when those are 30 days old.",
                    user.username
                ));
            }
            if all >= TO_ANYBODY {
                return invalid(format!(
                    "{all} of your invitations from the last 30 days haven’t been accepted. You can invite more people once some are, or when they’re 30 days old."
                ));
            }
        }
        let changed = sqlx::query(
            "UPDATE invitations SET role = ?4, inviter_id = ?5, withdrawn = 0, since = CASE WHEN declined THEN since ELSE ?6 END
             WHERE (org_id = ?1 OR repo_id = ?2) AND user_id = ?3",
        )
        .bind(org_id)
        .bind(repo_id)
        .bind(user.id)
        .bind(role)
        .bind(by.id)
        .bind(now())
        .execute(&mut *conn)
        .await?;
        if changed.rows_affected() > 0 {
            return Ok(());
        }
        let added = sqlx::query_as::<_, (i64,)>(
            "INSERT INTO invitations (org_id, repo_id, user_id, role, inviter_id, since) VALUES (?1, ?2, ?3, ?4, ?5, ?6) RETURNING id",
        )
        .bind(org_id)
        .bind(repo_id)
        .bind(user.id)
        .bind(role)
        .bind(by.id)
        .bind(now())
        .fetch_one(&mut *conn)
        .await;
        let (id,) = match added {
            // Their account was just deleted.
            Err(sqlx::Error::Database(e)) if e.is_foreign_key_violation() => return Err(Error::NotFound),
            r => r?,
        };
        self.email_invitation(conn, id, name, role, by, user).await
    }

    /// Withdraws the invitation that `user_id` may have to `place`: they
    /// were removed, or have a role there now. The row still counts.
    pub(crate) async fn end_invitation_in(conn: &mut SqliteConnection, place: Place, user_id: i64) -> Result<()> {
        let (org_id, repo_id) = place.ids();
        sqlx::query("UPDATE invitations SET withdrawn = 1 WHERE (org_id = ?1 OR repo_id = ?2) AND user_id = ?3")
            .bind(org_id)
            .bind(repo_id)
            .bind(user_id)
            .execute(conn)
            .await?;
        Ok(())
    }

    /// Somebody's invitations, `limit` of them from `offset` on: those that
    /// wait for their answer, newest first, and then, if `declined_too`,
    /// those they declined.
    pub async fn invitations_of(&self, user_id: i64, declined_too: bool, offset: i64, limit: i64) -> Result<Vec<Invitation>> {
        Ok(sqlx::query_as(concat!(
            select_invitations!(),
            " AND n.user_id = ?1 AND n.declined <= ?2 ORDER BY n.declined, n.since DESC, n.id DESC LIMIT ?3 OFFSET ?4"
        ))
        .bind(user_id)
        .bind(declined_too)
        .bind(limit)
        .bind(offset)
        .fetch_all(&self.db)
        .await?)
    }

    /// Who's invited to `place`, by name, for those who may invite there.
    pub async fn invitations_to(&self, place: Place) -> Result<Vec<Invitation>> {
        let (org_id, repo_id) = place.ids();
        Ok(sqlx::query_as(concat!(select_invitations!(), " AND (n.org_id = ?1 OR n.repo_id = ?2) ORDER BY username COLLATE NOCASE"))
            .bind(org_id)
            .bind(repo_id)
            .fetch_all(&self.db)
            .await?)
    }

    /// Accepts one of `user_id`'s invitations, also if they declined it.
    /// `role` is what they saw: they don't agree to another one that way.
    pub async fn accept_invitation(&self, user_id: i64, id: i64, role: &str) -> Result<Invitation> {
        let mut tx = self.write_tx().await?;
        let invitation: Option<Invitation> = sqlx::query_as(concat!(select_invitations!(), " AND n.id = ?1 AND n.user_id = ?2"))
            .bind(id)
            .bind(user_id)
            .fetch_optional(&mut *tx)
            .await?;
        let Some(invitation) = invitation else { return conflict(GONE) };
        if invitation.role != role {
            return conflict("The invitation was changed since you loaded the page. Look at it again.");
        }
        match (invitation.org_id, invitation.repo_id) {
            (Some(org_id), _) => {
                let role = OrgRole::parse(role).ok_or(Error::NotFound)?;
                self.set_org_member_in(&mut tx, org_id, user_id, role).await?;
            }
            (_, Some(repo_id)) => {
                let role = Access::parse_role(role).ok_or(Error::NotFound)?;
                Self::set_collaborator_in(&mut tx, repo_id, user_id, role).await?;
            }
            _ => return conflict(GONE),
        }
        sqlx::query("DELETE FROM invitations WHERE id = ?1").bind(id).execute(&mut *tx).await?;
        tx.commit().await?;
        self.unread_cache.invalidate(&user_id);
        match invitation.repo_id {
            Some(repo_id) => self.auto_merge_soon(repo_id),
            None => self.auto_merge_soon_in(invitation.org_id),
        }
        Ok(invitation)
    }

    /// Declines one of `user_id`'s invitations. One that was withdrawn, too:
    /// if they're invited there again, they've given their answer.
    pub async fn decline_invitation(&self, user_id: i64, id: i64) -> Result<()> {
        let declined = sqlx::query("UPDATE invitations SET declined = 1, since = ?3 WHERE id = ?1 AND user_id = ?2 AND declined = 0 AND since > ?4")
            .bind(id)
            .bind(user_id)
            .bind(now())
            // Or one that's too old would work again.
            .bind(now() - LASTS)
            .execute(&self.db)
            .await?;
        if declined.rows_affected() == 0 {
            return conflict(GONE);
        }
        self.unread_cache.invalidate(&user_id);
        Ok(())
    }

    /// Declines all that wait for `user_id`'s answer. Signing up is free, so
    /// strangers can send somebody more than they'd want to go through.
    pub async fn decline_all_invitations(&self, user_id: i64) -> Result<()> {
        // Those that don't work aren't shown: nobody has answered them.
        sqlx::query(concat!(
            "UPDATE invitations SET declined = 1, since = ?2 WHERE id IN (SELECT n.id",
            working_invitations!(),
            " AND n.user_id = ?1 AND n.declined = 0)",
        ))
        .bind(user_id)
        .bind(now())
        .execute(&self.db)
        .await?;
        self.unread_cache.invalidate(&user_id);
        Ok(())
    }

    /// Withdraws an invitation to `place`, for somebody who may invite there.
    pub async fn withdraw_invitation(&self, place: Place, id: i64) -> Result<()> {
        let (org_id, repo_id) = place.ids();
        let withdrawn: Option<(i64,)> = sqlx::query_as(
            "UPDATE invitations SET withdrawn = 1 WHERE id = ?1 AND (org_id = ?2 OR repo_id = ?3) AND withdrawn = 0 RETURNING user_id",
        )
        .bind(id)
        .bind(org_id)
        .bind(repo_id)
        .fetch_optional(&self.db)
        .await?;
        let Some((user_id,)) = withdrawn else { return conflict(GONE) };
        self.unread_cache.invalidate(&user_id);
        Ok(())
    }

    /// Forgets invitations that don't work any more as they're too old.
    pub(crate) async fn prune_invitations(&self) -> Result<()> {
        self.in_parts("DELETE FROM invitations WHERE id IN (SELECT id FROM invitations WHERE since <= ?1 LIMIT ?2)", now() - LASTS).await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn people<const N: usize>(core: &Core, names: [&str; N]) -> [User; N] {
        let mut out = Vec::new();
        for name in names {
            out.push(core.register(name, &format!("{name}@example.com"), "password1").await.unwrap());
        }
        let Ok(users) = out.try_into() else { unreachable!() };
        users
    }

    /// `place role` of the invitations that wait for `user`'s answer.
    async fn waiting(core: &Core, user: &User) -> Vec<String> {
        core.unread_cache.invalidate_all();
        let all = core.invitations_of(user.id, false, 0, 100).await.unwrap();
        assert_eq!(core.inbox_counts(user.id).await.unwrap(), (0, all.len() as i64), "the number next to the bell");
        all.iter().map(|i| format!("{} {}", i.place(), i.role)).collect()
    }

    #[tokio::test]
    async fn accepting_first() {
        let (core, _dir) = Core::for_tests().await;
        let [_, ada, bob, eve] = people(&core, ["sysop", "ada", "bob", "eve"]).await;
        let acme = core.create_org(&ada, "acme").await.unwrap();
        let tool = core.create_repo(&ada, "tool", "", true).await.unwrap();
        for (name, why) in [("nobody", "no user named"), ("acme", "no user named"), ("ada", "already has full access")] {
            let refused = core.add_collaborator(&tool, &ada, name, Access::Read).await.unwrap_err();
            assert!(refused.to_string().contains(why), "{refused}");
        }
        assert!(!core.add_org_member(&acme, &ada, "bob", OrgRole::Member).await.unwrap());
        assert!(!core.add_collaborator(&tool, &ada, " BOB ", Access::Write).await.unwrap());
        assert_eq!(waiting(&core, &bob).await, ["ada/tool write", "acme member"]);
        assert_eq!((core.org_role(acme.id, bob.id).await.unwrap(), core.access(&tool, Some(&bob)).await.unwrap()), (None, Access::None));

        // Only his, as he saw it.
        let theirs = core.invitations_of(bob.id, false, 0, 100).await.unwrap();
        assert!(core.accept_invitation(eve.id, theirs[0].id, "write").await.unwrap_err().to_string().contains("doesn’t work any more"));
        assert!(core.accept_invitation(bob.id, theirs[0].id, "read").await.unwrap_err().to_string().contains("was changed"));
        core.accept_invitation(bob.id, theirs[0].id, "write").await.unwrap();
        core.accept_invitation(bob.id, theirs[1].id, "member").await.unwrap();
        assert_eq!(core.org_role(acme.id, bob.id).await.unwrap(), Some(OrgRole::Member));
        assert_eq!(core.access(&tool, Some(&bob)).await.unwrap(), Access::Write);
        assert!(core.accept_invitation(bob.id, theirs[1].id, "member").await.is_err(), "once");
        assert!(waiting(&core, &bob).await.is_empty());
    }

    #[tokio::test]
    async fn who_is_asked() {
        let (core, _dir) = Core::for_tests().await;
        let [root, ada, bob] = people(&core, ["sysop", "ada", "bob"]).await;
        let acme = core.create_org(&ada, "acme").await.unwrap();
        let tool = core.create_repo(&acme, "tool", "", true).await.unwrap();
        // A site administrator who adds themselves isn't.
        assert!(core.add_org_member(&acme, &root, "sysop", OrgRole::Owner).await.unwrap());
        assert!(core.add_collaborator(&tool, &root, "sysop", Access::Read).await.unwrap());
        // Nor is somebody who's in, unless they're to be an owner.
        core.set_org_member(&acme, "bob", OrgRole::Member).await.unwrap();
        assert!(!core.add_collaborator(&tool, &ada, "bob", Access::Read).await.unwrap(), "a member isn't a collaborator");
        core.set_collaborator(&tool, "bob", Access::Read).await.unwrap();
        assert!(core.add_collaborator(&tool, &ada, "bob", Access::Admin).await.unwrap());
        assert!(!core.add_org_member(&acme, &ada, "bob", OrgRole::Owner).await.unwrap());
        assert_eq!(waiting(&core, &bob).await, ["acme owner"]);
        assert_eq!(core.org_role(acme.id, bob.id).await.unwrap(), Some(OrgRole::Member));
        // To leave him as a member withdraws that, and so does removing him.
        assert!(core.add_org_member(&acme, &ada, "bob", OrgRole::Member).await.unwrap());
        assert!(waiting(&core, &bob).await.is_empty());
        core.add_org_member(&acme, &ada, "bob", OrgRole::Owner).await.unwrap();
        core.remove_org_member(&acme, bob.id).await.unwrap();
        assert!(waiting(&core, &bob).await.is_empty());
        core.add_org_member(&acme, &ada, "bob", OrgRole::Owner).await.unwrap();
        let id = core.invitations_of(bob.id, false, 0, 1).await.unwrap()[0].id;
        core.accept_invitation(bob.id, id, "owner").await.unwrap();
        // The last owner stays, whoever asks.
        for name in ["sysop", "ada"] {
            assert!(core.add_org_member(&acme, &bob, name, OrgRole::Member).await.unwrap());
        }
        assert!(core.add_org_member(&acme, &bob, "bob", OrgRole::Member).await.is_err());
        // An invitation that's still open doesn't do anything to an owner.
        let refused = core.add_org_member(&acme, &ada, "ada", OrgRole::Owner).await.unwrap_err();
        assert!(matches!(refused, Error::NotFound), "she isn't an owner any more: {refused:?}");
    }

    #[tokio::test]
    async fn while_they_work() {
        let (core, _dir) = Core::for_tests().await;
        let [root, ada, bob, eve] = people(&core, ["sysop", "ada", "bob", "eve"]).await;
        let acme = core.create_org(&ada, "acme").await.unwrap();
        let tool = core.create_repo(&ada, "tool", "", true).await.unwrap();
        core.set_collaborator(&tool, "eve", Access::Admin).await.unwrap();
        core.set_org_member(&acme, "eve", OrgRole::Owner).await.unwrap();
        // What they are elsewhere doesn't matter.
        let other = core.create_repo(&ada, "other", "", true).await.unwrap();
        for name in ["bob", "eve"] {
            core.set_collaborator(&other, name, Access::Admin).await.unwrap();
        }
        core.add_collaborator(&tool, &eve, "bob", Access::Admin).await.unwrap();
        core.add_org_member(&acme, &eve, "bob", OrgRole::Member).await.unwrap();
        let ids: Vec<i64> = core.invitations_of(bob.id, false, 0, 9).await.unwrap().iter().map(|i| i.id).collect();
        // Whoever sent them lost their rights, was disabled, and is back.
        core.set_collaborator(&tool, "eve", Access::Write).await.unwrap();
        assert_eq!(waiting(&core, &bob).await, ["acme member"]);
        assert!(core.accept_invitation(bob.id, ids[1], "admin").await.is_err());
        assert!(core.invitations_to(Place::Repo(tool.id)).await.unwrap().is_empty());
        core.set_org_member(&acme, "eve", OrgRole::Member).await.unwrap();
        assert!(waiting(&core, &bob).await.is_empty());
        core.set_collaborator(&tool, "eve", Access::Admin).await.unwrap();
        core.set_org_member(&acme, "eve", OrgRole::Owner).await.unwrap();
        core.set_disabled(&root, &eve, true).await.unwrap();
        assert!(waiting(&core, &bob).await.is_empty());
        core.set_disabled(&root, &eve, false).await.unwrap();
        assert_eq!(waiting(&core, &bob).await.len(), 2);
        // A new name, archived, public.
        let engine = core.rename_repo(&tool, "engine").await.unwrap();
        core.set_archived(tool.id, true, None).await.unwrap();
        core.update_repo(tool.id, "", false).await.unwrap();
        assert_eq!(waiting(&core, &bob).await, ["acme member", "ada/engine admin"]);
        // Moved: it works if whoever sent it may invite there, too.
        core.transfer_repo(&engine, &ada, &acme).await.unwrap();
        assert_eq!(waiting(&core, &bob).await, ["acme member", "acme/engine admin"]);
        // For 30 days.
        sqlx::query("UPDATE invitations SET since = since - ?1").bind(LASTS).execute(&core.db).await.unwrap();
        assert!(waiting(&core, &bob).await.is_empty());
        assert!(core.accept_invitation(bob.id, ids[0], "member").await.is_err() && core.decline_invitation(bob.id, ids[0]).await.is_err());
        core.prune_invitations().await.unwrap();
        let rows = async || sqlx::query_as::<_, (i64,)>("SELECT COUNT(*) FROM invitations").fetch_one(&core.db).await.unwrap().0;
        assert_eq!(rows().await, 0);
        // Deleted: the repository, the organization, whoever sent it.
        core.add_collaborator(&tool, &eve, "bob", Access::Read).await.unwrap();
        core.add_org_member(&acme, &ada, "bob", OrgRole::Member).await.unwrap();
        let bell = async || core.inbox_counts(bob.id).await.unwrap().1;
        assert_eq!(bell().await, 2);
        core.delete_repo(&core.repo_by_id(tool.id).await.unwrap().unwrap()).await.unwrap();
        assert_eq!(bell().await, 1);
        core.delete_org(&acme).await.unwrap();
        assert_eq!(bell().await, 0);
        assert!(waiting(&core, &bob).await.is_empty());
        assert_eq!(rows().await, 2, "they still count");
        core.delete_user(&root, &eve).await.unwrap();
        assert_eq!(rows().await, 1);
        core.delete_user(&root, &bob).await.unwrap();
        assert_eq!(rows().await, 0);
    }

    #[tokio::test]
    async fn not_to_ones_own() {
        let (core, _dir) = Core::for_tests().await;
        let [_root, ada, bob, eve] = people(&core, ["sysop", "ada", "bob", "eve"]).await;
        let acme = core.create_org(&ada, "acme").await.unwrap();
        let tool = core.create_repo(&acme, "tool", "", false).await.unwrap();
        core.set_collaborator(&tool, "eve", Access::Admin).await.unwrap();
        core.add_collaborator(&tool, &eve, "bob", Access::Write).await.unwrap();
        core.set_org_member(&acme, "bob", OrgRole::Owner).await.unwrap();
        assert_eq!(waiting(&core, &bob).await, ["acme/tool write"]);
        core.transfer_repo(&tool, &bob, &bob).await.unwrap();
        assert!(waiting(&core, &bob).await.is_empty());
        assert!(core.invitations_to(Place::Repo(tool.id)).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn not_over_and_over() {
        let (core, _dir) = Core::for_tests().await;
        let [root, ada, bob, _eve] = people(&core, ["sysop", "ada", "bob", "eve"]).await;
        let acme = core.create_org(&ada, "acme").await.unwrap();
        core.add_org_member(&acme, &ada, "bob", OrgRole::Member).await.unwrap();
        let id = core.invitations_of(bob.id, false, 0, 1).await.unwrap()[0].id;
        // Withdrawn and sent again, it's the same one.
        core.withdraw_invitation(Place::Org(acme.id), id).await.unwrap();
        assert!(core.withdraw_invitation(Place::Org(acme.id), id).await.is_err());
        assert!(core.accept_invitation(bob.id, id, "member").await.is_err());
        core.add_org_member(&acme, &ada, "bob", OrgRole::Owner).await.unwrap();
        assert_eq!(core.invitations_of(bob.id, false, 0, 9).await.unwrap()[0].id, id);
        // Declined, it stays declined, but he can change his mind.
        core.decline_invitation(bob.id, id).await.unwrap();
        assert!(core.decline_invitation(bob.id, id).await.is_err());
        core.withdraw_invitation(Place::Org(acme.id), id).await.unwrap();
        sqlx::query("UPDATE invitations SET since = since - 864000").execute(&core.db).await.unwrap();
        core.add_org_member(&acme, &ada, "bob", OrgRole::Member).await.unwrap();
        assert!(waiting(&core, &bob).await.is_empty());
        let still = core.invitations_to(Place::Org(acme.id)).await.unwrap().remove(0);
        assert!(still.declined && still.since <= now() - 864_000, "that doesn't keep it on his page for longer");
        assert_eq!(core.invitations_of(bob.id, true, 0, 9).await.unwrap()[0].role, "member");
        // 30 days later he's asked again.
        sqlx::query("UPDATE invitations SET since = since - ?1").bind(LASTS).execute(&core.db).await.unwrap();
        core.add_org_member(&acme, &ada, "bob", OrgRole::Member).await.unwrap();
        assert_eq!(waiting(&core, &bob).await, ["acme member"]);
        // It's from whoever invited him last.
        for by in [&root, &ada] {
            core.add_org_member(&acme, by, "bob", OrgRole::Member).await.unwrap();
            assert_eq!(core.invitations_to(Place::Org(acme.id)).await.unwrap()[0].inviter, by.username);
        }

        // Deleting what somebody is invited to doesn't make room for more.
        for i in 1..TO_ONE_PERSON {
            let org = core.create_org(&ada, &format!("team{i}")).await.unwrap();
            core.add_org_member(&org, &ada, "bob", OrgRole::Member).await.unwrap();
            core.delete_org(&org).await.unwrap();
        }
        let more = core.create_org(&ada, "more").await.unwrap();
        let refused = core.add_org_member(&more, &ada, "bob", OrgRole::Member).await.unwrap_err();
        assert!(refused.to_string().starts_with("bob hasn’t accepted 10 of your"), "{refused}");
        core.add_org_member(&acme, &ada, "bob", OrgRole::Owner).await.unwrap();
        core.add_org_member(&more, &ada, "eve", OrgRole::Member).await.unwrap();
        core.set_org_member(&more, "sysop", OrgRole::Owner).await.unwrap();
        core.add_org_member(&more, &root, "bob", OrgRole::Member).await.unwrap();
        // Accepting does.
        let id = core.invitations_to(Place::Org(acme.id)).await.unwrap()[0].id;
        core.accept_invitation(bob.id, id, "owner").await.unwrap();
        let another = core.create_org(&ada, "another").await.unwrap();
        core.add_org_member(&another, &ada, "bob", OrgRole::Member).await.unwrap();
        // All in all.
        sqlx::query("WITH RECURSIVE i (n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM i WHERE n < ?2)
                     INSERT INTO invitations (user_id, role, inviter_id, since) SELECT ?1, 'read', ?1, unixepoch() FROM i")
            .bind(ada.id)
            .bind(TO_ANYBODY)
            .execute(&core.db)
            .await
            .unwrap();
        core.register("dan", "dan@example.com", "password1").await.unwrap();
        let refused = core.add_org_member(&more, &ada, "dan", OrgRole::Member).await.unwrap_err();
        assert!(refused.to_string().contains("haven’t been accepted"), "{refused}");
    }

    #[tokio::test]
    async fn declining_all() {
        let (core, _dir) = Core::for_tests().await;
        let [_, ada, eve, bob] = people(&core, ["sysop", "ada", "eve", "bob"]).await;
        let mut orgs = Vec::new();
        for name in ["one", "two", "three"] {
            let org = core.create_org(&ada, name).await.unwrap();
            for user in [&eve, &bob] {
                core.add_org_member(&org, &ada, &user.username, OrgRole::Member).await.unwrap();
            }
            let invited: Vec<String> = core.invitations_to(Place::Org(org.id)).await.unwrap().into_iter().map(|i| i.username).collect();
            assert_eq!(invited, ["bob", "eve"], "by name");
            orgs.push(org);
        }
        // Withdrawn before he saw it.
        let last = core.invitations_of(bob.id, false, 0, 1).await.unwrap()[0].id;
        core.withdraw_invitation(Place::Org(orgs[2].id), last).await.unwrap();
        core.decline_all_invitations(bob.id).await.unwrap();
        assert!(waiting(&core, &bob).await.is_empty());
        assert_eq!(waiting(&core, &eve).await.len(), 3);
        // He can change his mind about each, and is asked about the third.
        let second = async |declined_too| core.invitations_of(bob.id, declined_too, 1, 9).await.unwrap();
        assert_eq!((second(true).await.len(), second(true).await[0].place().as_str()), (1, "one"));
        core.accept_invitation(bob.id, second(true).await[0].id, "member").await.unwrap();
        core.add_org_member(&orgs[2], &ada, "bob", OrgRole::Member).await.unwrap();
        assert_eq!(waiting(&core, &bob).await, ["three member"]);
        // Withdrawn while he looks at it: he has answered if it's sent again.
        core.withdraw_invitation(Place::Org(orgs[2].id), last).await.unwrap();
        core.decline_invitation(bob.id, last).await.unwrap();
        core.add_org_member(&orgs[2], &ada, "bob", OrgRole::Member).await.unwrap();
        assert!(waiting(&core, &bob).await.is_empty());
    }

    /// The number next to the bell is remembered for a while, but each of
    /// these changes it.
    #[tokio::test]
    async fn number_next_to_the_bell() {
        let (core, _dir) = Core::for_tests().await;
        let [_, ada, bob] = people(&core, ["sysop", "ada", "bob"]).await;
        let acme = core.create_org(&ada, "acme").await.unwrap();
        let tool = core.create_repo(&ada, "tool", "", true).await.unwrap();
        let shows = async |n: i64| assert_eq!(core.inbox_counts(bob.id).await.unwrap(), (0, n));
        let newest = async || core.invitations_of(bob.id, false, 0, 1).await.unwrap()[0].id;
        shows(0).await;
        core.add_org_member(&acme, &ada, "bob", OrgRole::Member).await.unwrap();
        shows(1).await;
        core.withdraw_invitation(Place::Org(acme.id), newest().await).await.unwrap();
        shows(0).await;
        core.add_collaborator(&tool, &ada, "bob", Access::Read).await.unwrap();
        shows(1).await;
        core.accept_invitation(bob.id, newest().await, "read").await.unwrap();
        shows(0).await;
        core.add_org_member(&acme, &ada, "bob", OrgRole::Member).await.unwrap();
        shows(1).await;
        core.decline_all_invitations(bob.id).await.unwrap();
        shows(0).await;
    }

    /// The last day is one like the others, for all that goes by it.
    #[tokio::test]
    async fn for_thirty_days() {
        const HOUR: i64 = 3600;
        let (core, _dir) = Core::for_tests().await;
        let [_, ada, bob] = people(&core, ["sysop", "ada", "bob"]).await;
        let mut orgs = Vec::new();
        for name in ["one", "two", "three"] {
            orgs.push(core.create_org(&ada, name).await.unwrap());
        }
        let invite = async |org: usize| core.add_org_member(&orgs[org], &ada, "bob", OrgRole::Member).await;
        let all_since = async |secs: i64| sqlx::query("UPDATE invitations SET since = unixepoch() - ?1").bind(secs).execute(&core.db).await.unwrap();
        let ages = async || {
            let all = core.invitations_of(bob.id, true, 0, 9).await.unwrap();
            all.iter().map(|i| (i.id, i.declined, (now() - i.since) / HOUR)).collect::<Vec<_>>()
        };
        for org in [0, 1] {
            invite(org).await.unwrap();
        }
        let [(two, ..), (one, ..)] = ages().await[..] else { panic!() };
        all_since(LASTS - HOUR).await;
        core.prune_invitations().await.unwrap();
        assert_eq!(waiting(&core, &bob).await, ["two member", "one member"]);
        // Sent again, or declined, it works for another 30.
        let hours = LASTS / HOUR - 1;
        invite(1).await.unwrap();
        assert_eq!(ages().await, [(two, false, 0), (one, false, hours)]);
        all_since(LASTS - HOUR).await;
        core.decline_invitation(bob.id, two).await.unwrap();
        assert_eq!(ages().await, [(one, false, hours), (two, true, 0)], "those he declined come last");
        core.accept_invitation(bob.id, one, "member").await.unwrap();
        // Not again with all others.
        all_since(LASTS - HOUR).await;
        core.decline_all_invitations(bob.id).await.unwrap();
        assert_eq!(ages().await, [(two, true, hours)]);

        // So many count, and older ones don't, also before they're pruned.
        let sent = async |count: i64, secs: i64| {
            sqlx::query("DELETE FROM invitations").execute(&core.db).await.unwrap();
            sqlx::query("WITH RECURSIVE i (n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM i WHERE n < ?2)
                         INSERT INTO invitations (user_id, role, inviter_id, since) SELECT ?1, 'read', ?1, unixepoch() - ?3 FROM i")
                .bind(ada.id)
                .bind(count)
                .bind(secs)
                .execute(&core.db)
                .await
                .unwrap();
        };
        sent(TO_ANYBODY, LASTS + HOUR).await;
        invite(1).await.unwrap();
        sent(TO_ANYBODY - 1, LASTS - HOUR).await;
        invite(1).await.unwrap();
        assert!(invite(2).await.unwrap_err().to_string().starts_with("100 of your invitations"));
    }

    #[tokio::test]
    async fn at_the_same_moment() {
        let (core, _dir) = Core::for_tests().await;
        let [root, ada, bob, eve, _carl] = people(&core, ["sysop", "ada", "bob", "eve", "carl"]).await;
        let tool = core.create_repo(&ada, "tool", "", true).await.unwrap();
        for _ in 0..20 {
            core.remove_collaborator(tool.id, bob.id).await.unwrap();
            core.add_collaborator(&tool, &ada, "bob", Access::Read).await.unwrap();
            let id = core.invitations_of(bob.id, false, 0, 1).await.unwrap()[0].id;
            let (accepted, withdrawn) =
                tokio::join!(core.accept_invitation(bob.id, id, "read"), core.withdraw_invitation(Place::Repo(tool.id), id));
            assert_ne!(accepted.is_ok(), withdrawn.is_ok());
            assert_eq!(accepted.is_ok(), core.access(&tool, Some(&bob)).await.unwrap() == Access::Read);
        }
        // Two who invite him: it's one invitation. And there are no more
        // than allowed, however many forms are sent at once.
        core.set_collaborator(&tool, "eve", Access::Admin).await.unwrap();
        core.remove_collaborator(tool.id, bob.id).await.unwrap();
        let (one, two) = tokio::join!(core.add_collaborator(&tool, &ada, "bob", Access::Read), core.add_collaborator(&tool, &eve, "bob", Access::Read));
        assert_eq!((one.unwrap(), two.unwrap(), waiting(&core, &bob).await.len()), (false, false, 1));
        let mut repos = Vec::new();
        for i in 0..TO_ONE_PERSON + 5 {
            repos.push(core.create_repo(&ada, &format!("r{i}"), "", true).await.unwrap());
        }
        let mut invited = tokio::task::JoinSet::new();
        for repo in repos {
            let (core, ada) = (core.clone(), ada.clone());
            invited.spawn(async move { core.add_collaborator(&repo, &ada, "carl", Access::Read).await.is_ok() });
        }
        assert_eq!(invited.join_all().await.into_iter().filter(|ok| *ok).count() as i64, TO_ONE_PERSON);
        // Whoever is removed right now doesn't have themselves back in.
        core.set_collaborator(&tool, "bob", Access::Admin).await.unwrap();
        core.remove_collaborator(tool.id, bob.id).await.unwrap();
        assert!(matches!(core.add_collaborator(&tool, &bob, "bob", Access::Admin).await, Err(Error::NotFound)));
        // What's deleted right now.
        let mut tx = core.write_tx().await.unwrap();
        sqlx::query("DELETE FROM users WHERE id = ?1").bind(bob.id).execute(&mut *tx).await.unwrap();
        let invited = core.invite_in(&mut tx, Place::Repo(tool.id), "ada/tool", "read", &ada, &bob).await;
        assert!(matches!(invited, Err(Error::NotFound)), "{invited:?}");
        drop(tx);
        core.delete_repo(&tool).await.unwrap();
        assert!(matches!(core.add_collaborator(&tool, &root, "bob", Access::Read).await, Err(Error::NotFound)));
    }
}
