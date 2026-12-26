//! Who may do what: access levels, repository collaborators and
//! organizations.
//!
//! A viewer's access to a repository is the highest of:
//! - Admin for the owner, site administrators and organization owners,
//! - Write for organization members,
//! - the role of a collaborator,
//! - Read for anyone if the repository is public.

use crate::{Core, Error, Place, Repo, Result, User, invalid, now, validate_username};

const LAST_OWNER: &str = "An organization needs at least one owner (whose account isn’t disabled).";

/// What a viewer may do with a repository. Ordered: each level includes the
/// ones below it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Access {
    None,
    /// See, clone, open issues and pull requests, comment.
    Read,
    /// Push, merge pull requests, manage issues.
    Write,
    /// Settings, collaborators, deletion.
    Admin,
}

impl Access {
    fn from_role(role: &str) -> Self {
        match role {
            "admin" | "owner" => Self::Admin,
            "write" | "member" => Self::Write,
            "read" => Self::Read,
            _ => Self::None,
        }
    }

    pub fn role_name(self) -> &'static str {
        match self {
            Self::Admin => "admin",
            Self::Write => "write",
            Self::Read => "read",
            Self::None => "none",
        }
    }

    /// Parses a collaborator role from a form.
    pub fn parse_role(s: &str) -> Option<Self> {
        match s {
            "read" => Some(Self::Read),
            "write" => Some(Self::Write),
            "admin" => Some(Self::Admin),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OrgRole {
    Owner,
    Member,
}

impl OrgRole {
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "owner" => Some(Self::Owner),
            "member" => Some(Self::Member),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Owner => "owner",
            Self::Member => "member",
        }
    }
}

/// Somebody in an organization, as its page shows them.
#[derive(Clone, Debug, sqlx::FromRow)]
pub struct Person {
    pub id: i64,
    pub username: String,
    pub full_name: String,
    pub is_owner: bool,
}

/// A member with their role, or an organization with somebody's in it.
#[derive(sqlx::FromRow)]
struct Membership {
    role: String,
    #[sqlx(flatten)]
    user: User,
}

impl Membership {
    fn all(rows: Vec<Self>) -> Vec<(User, OrgRole)> {
        rows.into_iter().filter_map(|m| Some((m.user, OrgRole::parse(&m.role)?))).collect()
    }
}

impl Core {
    /// What `viewer` may do in `repo`. Archived repositories are read-only
    /// for everyone.
    pub async fn access(&self, repo: &Repo, viewer: Option<&User>) -> Result<Access> {
        let access = self.granted_access(repo, viewer).await?;
        Ok(if repo.is_archived() { access.min(Access::Read) } else { access })
    }

    /// [`access`](Self::access) as if `repo` weren't archived: settings
    /// (to unarchive it, say) go by this.
    pub async fn granted_access(&self, repo: &Repo, viewer: Option<&User>) -> Result<Access> {
        let public = if repo.is_private { Access::None } else { Access::Read };
        let Some(user) = viewer.filter(|u| !u.disabled) else {
            return Ok(public);
        };
        if user.is_admin || user.id == repo.owner_id {
            return Ok(Access::Admin);
        }
        let (collaborator, member): (Option<String>, Option<String>) = sqlx::query_as(
            "SELECT (SELECT role FROM collaborators WHERE repo_id = ?1 AND user_id = ?2),
                    (SELECT role FROM org_members WHERE org_id = ?3 AND user_id = ?2)",
        )
        .bind(repo.id)
        .bind(user.id)
        .bind(repo.owner_id)
        .fetch_one(&self.db)
        .await?;
        Ok([collaborator, member]
            .iter()
            .flatten()
            .map(|r| Access::from_role(r))
            .fold(public, Access::max))
    }

    /// The person that somebody entered the name of, to add them somewhere.
    pub(crate) async fn person_named(&self, username: &str) -> Result<User> {
        let username = username.trim();
        match self.user_by_name(username).await?.filter(|u| !u.is_org()) {
            Some(user) => Ok(user),
            None => invalid(format!("There is no user named “{username}”.")),
        }
    }

    // -- Collaborators ------------------------------------------------------

    pub async fn collaborators(&self, repo_id: i64) -> Result<Vec<(User, Access)>> {
        let rows: Vec<(String, i64)> = sqlx::query_as(
            "SELECT role, user_id FROM collaborators WHERE repo_id = ?1 ORDER BY created_at",
        )
        .bind(repo_id)
        .fetch_all(&self.db)
        .await?;
        let mut out = Vec::with_capacity(rows.len());
        for (role, user_id) in rows {
            if let Some(user) = self.user_by_id(user_id).await? {
                out.push((user, Access::from_role(&role)));
            }
        }
        out.sort_by_key(|(u, _)| u.username.to_lowercase());
        Ok(out)
    }

    /// Whoever was entered as a collaborator with that role.
    pub(crate) async fn collaborator_named(&self, repo: &Repo, username: &str, role: Access) -> Result<User> {
        if role == Access::None {
            return invalid("Choose a role.");
        }
        let user = self.person_named(username).await?;
        if user.id == repo.owner_id {
            return invalid("The owner already has full access.");
        }
        Ok(user)
    }

    /// Makes somebody a collaborator, or changes their role, without asking
    /// them. That's for tests: pages use
    /// [`add_collaborator`](Self::add_collaborator).
    pub async fn set_collaborator(&self, repo: &Repo, username: &str, role: Access) -> Result<()> {
        let user = self.collaborator_named(repo, username, role).await?;
        let mut tx = self.write_tx().await?;
        Self::set_collaborator_in(&mut tx, repo.id, user.id, role).await?;
        tx.commit().await?;
        self.unread_cache.invalidate(&user.id);
        self.auto_merge_soon(repo.id);
        Ok(())
    }

    /// Once it's committed: their reviews may count from now on, or not any
    /// more ([`auto_merge_soon`](Self::auto_merge_soon)).
    pub(crate) async fn set_collaborator_in(conn: &mut sqlx::SqliteConnection, repo_id: i64, user_id: i64, role: Access) -> Result<()> {
        sqlx::query(
            "INSERT INTO collaborators (repo_id, user_id, role, created_at) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT (repo_id, user_id) DO UPDATE SET role = excluded.role",
        )
        .bind(repo_id)
        .bind(user_id)
        .bind(role.role_name())
        .bind(now())
        .execute(&mut *conn)
        .await?;
        Self::end_invitation_in(conn, Place::Repo(repo_id), user_id).await
    }

    pub async fn remove_collaborator(&self, repo_id: i64, user_id: i64) -> Result<()> {
        let mut tx = self.write_tx().await?;
        sqlx::query("DELETE FROM collaborators WHERE repo_id = ?1 AND user_id = ?2")
            .bind(repo_id)
            .bind(user_id)
            .execute(&mut *tx)
            .await?;
        // Their mail about it, unless they can still read it: it's public,
        // say, or they're a member of its organization.
        self.revoke_mail_for_lost_access(&mut *tx, Some(user_id), Some(repo_id)).await?;
        tx.commit().await?;
        self.unread_cache.invalidate(&user_id);
        self.auto_merge_soon(repo_id);
        Ok(())
    }

    // -- Organizations ------------------------------------------------------

    /// Creates an organization with `creator` as its owner.
    pub async fn create_org(&self, creator: &User, name: &str) -> Result<User> {
        let name = name.trim();
        validate_username(name)?;
        let mut tx = self.write_tx().await?;
        self.check_org_limit_in(&mut *tx, creator).await?;
        let inserted = sqlx::query_as::<_, (i64,)>(
            "INSERT INTO users (username, kind, created_at, creator_id) VALUES (?1, 'org', ?2, ?3) RETURNING id",
        )
        .bind(name)
        .bind(now())
        .bind(creator.id)
        .fetch_one(&mut *tx)
        .await;
        let (org_id,) = match inserted {
            Err(sqlx::Error::Database(e)) if e.is_unique_violation() => {
                return invalid(format!("The name “{name}” is taken."));
            }
            r => r?,
        };
        sqlx::query("INSERT INTO org_members (org_id, user_id, role, created_at) VALUES (?1, ?2, 'owner', ?3)")
            .bind(org_id)
            .bind(creator.id)
            .bind(now())
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        self.user_by_id(org_id).await?.ok_or(Error::NotFound)
    }

    pub async fn org_role(&self, org_id: i64, user_id: i64) -> Result<Option<OrgRole>> {
        let row: Option<(String,)> = sqlx::query_as("SELECT role FROM org_members WHERE org_id = ?1 AND user_id = ?2")
            .bind(org_id)
            .bind(user_id)
            .fetch_optional(&self.db)
            .await?;
        Ok(row.and_then(|(r,)| OrgRole::parse(&r)))
    }

    pub async fn org_members(&self, org_id: i64) -> Result<Vec<(User, OrgRole)>> {
        let rows: Vec<Membership> = sqlx::query_as(concat!(
            "SELECT m.role, ",
            user_columns!(u),
            " FROM org_members m JOIN users u ON u.id = m.user_id WHERE m.org_id = ?1"
        ))
        .bind(org_id)
        .fetch_all(&self.db)
        .await?;
        let mut out = Membership::all(rows);
        out.sort_by_key(|(u, r)| (*r != OrgRole::Owner, u.username.to_lowercase()));
        Ok(out)
    }

    /// The people of an organization for its page, owners first, then by
    /// name: `limit` of them from `offset` on.
    pub async fn org_people(&self, org_id: i64, offset: i64, limit: i64) -> Result<Vec<Person>> {
        Ok(sqlx::query_as(
            "SELECT u.id, u.username, u.full_name, m.role = 'owner' AS is_owner
             FROM org_members m JOIN users u ON u.id = m.user_id
             WHERE m.org_id = ?1 ORDER BY is_owner DESC, u.username COLLATE NOCASE LIMIT ?2 OFFSET ?3",
        )
        .bind(org_id)
        .bind(limit)
        .bind(offset)
        .fetch_all(&self.db)
        .await?)
    }

    pub async fn org_people_count(&self, org_id: i64) -> Result<i64> {
        let (n,): (i64,) =
            sqlx::query_as("SELECT COUNT(*) FROM org_members WHERE org_id = ?1").bind(org_id).fetch_one(&self.db).await?;
        Ok(n)
    }

    /// Organizations `user_id` belongs to.
    pub async fn orgs_of(&self, user_id: i64) -> Result<Vec<(User, OrgRole)>> {
        let rows: Vec<Membership> = sqlx::query_as(concat!(
            "SELECT m.role, ",
            user_columns!(u),
            " FROM org_members m JOIN users u ON u.id = m.org_id WHERE m.user_id = ?1"
        ))
        .bind(user_id)
        .fetch_all(&self.db)
        .await?;
        let mut out = Membership::all(rows);
        out.sort_by_key(|(o, _)| o.username.to_lowercase());
        Ok(out)
    }

    /// Makes somebody a member, or changes their role, without asking them.
    /// That's for tests: pages use [`add_org_member`](Self::add_org_member).
    pub async fn set_org_member(&self, org: &User, username: &str, role: OrgRole) -> Result<()> {
        let user = self.person_named(username).await?;
        let mut tx = self.write_tx().await?;
        self.set_org_member_in(&mut tx, org.id, user.id, role).await?;
        tx.commit().await?;
        self.unread_cache.invalidate(&user.id);
        self.auto_merge_soon_in(Some(org.id));
        Ok(())
    }

    /// An organization always keeps at least one owner.
    pub(crate) async fn set_org_member_in(&self, conn: &mut sqlx::SqliteConnection, org_id: i64, user_id: i64, role: OrgRole) -> Result<()> {
        if role == OrgRole::Member && self.is_last_owner_in(&mut *conn, org_id, user_id).await? {
            return invalid(LAST_OWNER);
        }
        sqlx::query(
            "INSERT INTO org_members (org_id, user_id, role, created_at) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT (org_id, user_id) DO UPDATE SET role = excluded.role",
        )
        .bind(org_id)
        .bind(user_id)
        .bind(role.as_str())
        .bind(now())
        .execute(&mut *conn)
        .await?;
        Self::end_invitation_in(conn, Place::Org(org_id), user_id).await
    }

    pub async fn remove_org_member(&self, org: &User, user_id: i64) -> Result<()> {
        let mut tx = self.write_tx().await?;
        if self.is_last_owner_in(&mut *tx, org.id, user_id).await? {
            return invalid(LAST_OWNER);
        }
        sqlx::query("DELETE FROM org_members WHERE org_id = ?1 AND user_id = ?2")
            .bind(org.id)
            .bind(user_id)
            .execute(&mut *tx)
            .await?;
        // Their mail about repositories they can no longer read: the
        // organization's private ones they don't collaborate on.
        self.revoke_mail_for_lost_access(&mut *tx, Some(user_id), None).await?;
        Self::end_invitation_in(&mut tx, Place::Org(org.id), user_id).await?;
        tx.commit().await?;
        self.unread_cache.invalidate(&user_id);
        self.auto_merge_soon_in(Some(org.id));
        Ok(())
    }

    /// Whether an organization would be without an owner without `user_id`.
    /// Those whose accounts are disabled can't manage it.
    async fn is_last_owner_in<'c>(&self, db: impl sqlx::SqliteExecutor<'c>, org_id: i64, user_id: i64) -> Result<bool> {
        let (is_last,): (bool,) = sqlx::query_as(
            "SELECT EXISTS (SELECT 1 FROM org_members WHERE org_id = ?1 AND user_id = ?2 AND role = 'owner')
                AND NOT EXISTS (SELECT 1 FROM org_members m JOIN users u ON u.id = m.user_id
                                WHERE m.org_id = ?1 AND m.user_id != ?2 AND m.role = 'owner' AND u.disabled_at IS NULL)",
        )
        .bind(org_id)
        .bind(user_id)
        .fetch_one(db)
        .await?;
        Ok(is_last)
    }

    /// Organizations that nobody can manage, except site administrators:
    /// the accounts of their owners are disabled. At most `limit`.
    pub async fn orgs_without_owner(&self, limit: i64) -> Result<Vec<String>> {
        let rows: Vec<(String,)> = sqlx::query_as(concat!(
            "SELECT u.username FROM users u WHERE u.kind = 'org' AND NOT ",
            crate::users::in_use!(),
            " ORDER BY u.username LIMIT ?1"
        ))
        .bind(limit)
        .fetch_all(&self.db)
        .await?;
        Ok(rows.into_iter().map(|(name,)| name).collect())
    }

    /// Deletes an organization. Its repositories must be deleted first.
    pub async fn delete_org(&self, org: &User) -> Result<()> {
        if !org.is_org() {
            return Err(Error::NotFound);
        }
        let mut tx = self.write_tx().await?;
        let (repos,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM repositories WHERE owner_id = ?1")
            .bind(org.id)
            .fetch_one(&mut *tx)
            .await?;
        if repos > 0 {
            return invalid("Delete or move the organization’s repositories first.");
        }
        sqlx::query("DELETE FROM users WHERE id = ?1 AND kind = 'org'")
            .bind(org.id)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        self.unread_cache.invalidate_all();
        self.remove_avatar_file(org.id).await
    }

    /// Whether `user` may create repositories owned by `owner` (themselves
    /// or an organization they belong to).
    pub async fn can_create_repo_in(&self, owner: &User, user: &User) -> Result<bool> {
        if owner.id == user.id {
            return Ok(true);
        }
        Ok(owner.is_org() && self.org_role(owner.id, user.id).await?.is_some())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn access_levels() {
        let (core, _dir) = Core::for_tests().await;
        let root = core.register("sysop", "sysop@example.com", "password1").await.unwrap();
        let ada = core.register("ada", "ada@example.com", "password1").await.unwrap();
        let bob = core.register("bob", "bob@example.com", "password1").await.unwrap();
        let eve = core.register("eve", "eve@example.com", "password1").await.unwrap();
        assert!(root.is_admin && !ada.is_admin);

        let public = core.create_repo(&ada, "engine", "", false).await.unwrap();
        let secret = core.create_repo(&ada, "notes", "", true).await.unwrap();
        let a = |repo, user| {
            let core = core.clone();
            async move { core.access(repo, user).await.unwrap() }
        };
        assert_eq!(a(&public, None).await, Access::Read);
        assert_eq!(a(&public, Some(&bob)).await, Access::Read);
        assert_eq!(a(&public, Some(&ada)).await, Access::Admin);
        assert_eq!(a(&secret, None).await, Access::None);
        assert_eq!(a(&secret, Some(&bob)).await, Access::None);
        assert_eq!(a(&secret, Some(&root)).await, Access::Admin, "site admin");

        // Collaborators.
        assert!(core.set_collaborator(&secret, "nobody", Access::Read).await.is_err());
        assert!(core.set_collaborator(&secret, "ada", Access::Read).await.is_err(), "owner");
        core.set_collaborator(&secret, "bob", Access::Read).await.unwrap();
        assert_eq!(a(&secret, Some(&bob)).await, Access::Read);
        core.set_collaborator(&secret, "BOB", Access::Write).await.unwrap();
        assert_eq!(a(&secret, Some(&bob)).await, Access::Write);
        assert_eq!(core.collaborators(secret.id).await.unwrap().len(), 1);
        assert_eq!(core.repos_of(ada.id, Some(&bob)).await.unwrap().len(), 2);
        assert_eq!(core.repos_of(ada.id, Some(&eve)).await.unwrap().len(), 1);
        assert_eq!(core.repos_for(&bob, 10).await.unwrap().len(), 1);
        for (viewer, n) in [(None, 1), (Some(&eve), 1), (Some(&bob), 2), (Some(&ada), 2), (Some(&root), 2)] {
            assert_eq!(core.repo_count_of(ada.id, viewer).await.unwrap(), n);
        }
        core.remove_collaborator(secret.id, bob.id).await.unwrap();
        assert_eq!(core.repo_count_of(ada.id, Some(&bob)).await.unwrap(), 1);
        assert_eq!(a(&secret, Some(&bob)).await, Access::None);

        // Organizations.
        let org = core.create_org(&ada, "acme").await.unwrap();
        assert!(org.is_org());
        assert!(core.create_org(&bob, "Acme").await.is_err(), "name taken");
        assert!(core.create_org(&bob, "ada").await.is_err(), "user names too");
        assert!(core.authenticate("acme", "").await.unwrap().is_none());
        let tool = core.create_repo(&org, "tool", "", true).await.unwrap();
        assert_eq!(a(&tool, Some(&ada)).await, Access::Admin);
        assert_eq!(a(&tool, Some(&bob)).await, Access::None);
        core.set_org_member(&org, "bob", OrgRole::Member).await.unwrap();
        assert_eq!(a(&tool, Some(&bob)).await, Access::Write);
        assert!(core.can_create_repo_in(&org, &bob).await.unwrap());
        assert!(!core.can_create_repo_in(&org, &eve).await.unwrap());
        assert!(!core.can_create_repo_in(&ada, &bob).await.unwrap());
        assert_eq!(core.orgs_of(bob.id).await.unwrap()[0].0.username, "acme");

        // The last owner can't leave or be demoted.
        assert!(core.remove_org_member(&org, ada.id).await.is_err());
        assert!(core.set_org_member(&org, "ada", OrgRole::Member).await.is_err());
        core.set_org_member(&org, "bob", OrgRole::Owner).await.unwrap();
        core.set_org_member(&org, "ada", OrgRole::Member).await.unwrap();
        assert_eq!(core.org_members(org.id).await.unwrap()[0].0.username, "bob");
        let people = async |offset, limit| {
            let people = core.org_people(org.id, offset, limit).await.unwrap();
            people.into_iter().map(|p| (p.username, p.is_owner)).collect::<Vec<_>>()
        };
        assert_eq!(people(0, 10).await, [("bob".into(), true), ("ada".into(), false)], "owners first");
        assert_eq!((people(0, 1).await, people(1, 1).await), (vec![("bob".into(), true)], vec![("ada".into(), false)]));
        assert_eq!((people(2, 1).await.len(), core.org_people_count(org.id).await.unwrap()), (0, 2));
        assert_eq!(core.org_people(org.id, 0, 1).await.unwrap()[0].id, bob.id);
        // One whose account is disabled doesn't count.
        core.set_org_member(&org, "eve", OrgRole::Owner).await.unwrap();
        core.set_disabled(&root, &eve, true).await.unwrap();
        assert!(core.remove_org_member(&org, bob.id).await.is_err());
        assert!(core.set_org_member(&org, "bob", OrgRole::Member).await.is_err());
        assert!(core.delete_user(&root, &bob).await.unwrap_err().to_string().contains("only owner"));
        assert!(core.orgs_without_owner(10).await.unwrap().is_empty());
        core.set_disabled(&root, &bob, true).await.unwrap();
        assert_eq!(core.orgs_without_owner(10).await.unwrap(), ["acme"]);
        core.set_disabled(&root, &bob, false).await.unwrap();
        core.remove_org_member(&org, eve.id).await.unwrap();

        assert!(core.delete_org(&org).await.is_err(), "has repositories");
        core.delete_repo(&tool).await.unwrap();
        core.delete_org(&org).await.unwrap();
        assert!(core.user_by_name("acme").await.unwrap().is_none());
        assert!(core.orgs_of(bob.id).await.unwrap().is_empty());
    }
}
