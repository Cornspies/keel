//! Deploy keys: SSH keys that give access to one repository, for servers
//! and CI rather than people. Read-only unless allowed to push; pushes with
//! them follow branch protection like anyone's. They work for git over SSH
//! and Git LFS (not for locking files, which belongs to people).

use crate::ssh_keys::parse_public_key;
use crate::users::in_use;
use crate::{Core, Error, Repo, Result, User, invalid, now, one_line};

/// Deploy keys a repository can have.
pub const MAX_DEPLOY_KEYS: i64 = 50;

/// SQL for a deploy key `k` that works: not once the account that owns its
/// repository isn't [in use](in_use) any more.
macro_rules! works {
    () => {
        concat!("EXISTS (SELECT 1 FROM repositories r JOIN users u ON u.id = r.owner_id WHERE r.id = k.repo_id AND ", in_use!(), ")")
    };
}

#[derive(Clone, Debug, sqlx::FromRow)]
pub struct DeployKey {
    pub id: i64,
    pub repo_id: i64,
    pub title: String,
    pub fingerprint: String,
    pub public_key: String,
    pub can_write: bool,
    pub creator_id: Option<i64>,
    pub created_at: i64,
    pub last_used_at: Option<i64>,
}

impl Core {
    pub async fn add_deploy_key(&self, repo: &Repo, creator: &User, title: &str, key: &str, can_write: bool) -> Result<DeployKey> {
        let parsed = parse_public_key(key)?;
        let title = match one_line(title) {
            title if !title.is_empty() => title,
            _ if parsed.comment.is_empty() => "Deploy key".into(),
            _ => one_line(&parsed.comment),
        };
        if title.chars().count() > 100 {
            return invalid("Titles are up to 100 characters.");
        }
        let mut tx = self.write_tx().await?;
        let (count,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM deploy_keys WHERE repo_id = ?1")
            .bind(repo.id)
            .fetch_one(&mut *tx)
            .await?;
        if count >= MAX_DEPLOY_KEYS {
            return invalid(format!("A repository can have at most {MAX_DEPLOY_KEYS} deploy keys."));
        }
        // One key, one meaning: someone's key or this repository's.
        let user_key: Option<(i64,)> = sqlx::query_as("SELECT id FROM ssh_keys WHERE fingerprint = ?1")
            .bind(&parsed.fingerprint)
            .fetch_optional(&mut *tx)
            .await?;
        if user_key.is_some() {
            return invalid("This key is in use as someone's SSH key. Make a new key for deploying.");
        }
        let result = sqlx::query_as::<_, DeployKey>(
            "INSERT INTO deploy_keys (repo_id, title, fingerprint, public_key, can_write, creator_id, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7) RETURNING *",
        )
        .bind(repo.id)
        .bind(title)
        .bind(&parsed.fingerprint)
        .bind(&parsed.normalized)
        .bind(can_write)
        .bind(creator.id)
        .bind(now())
        .fetch_one(&mut *tx)
        .await;
        match result {
            Err(sqlx::Error::Database(e)) if e.is_unique_violation() => {
                invalid("This key is already a deploy key, here or of another repository.")
            }
            r => {
                let row = r?;
                tx.commit().await?;
                Ok(row)
            }
        }
    }

    pub async fn deploy_keys(&self, repo_id: i64) -> Result<Vec<DeployKey>> {
        Ok(sqlx::query_as("SELECT * FROM deploy_keys WHERE repo_id = ?1 ORDER BY id")
            .bind(repo_id)
            .fetch_all(&self.db)
            .await?)
    }

    /// Repositories (owner and name) with deploy keys that still work and
    /// were added by accounts that are disabled now: whoever that was may
    /// still have the key. At most `limit`.
    pub async fn repos_with_keys_of_disabled(&self, limit: i64) -> Result<Vec<(String, String)>> {
        Ok(sqlx::query_as(concat!(
            "SELECT DISTINCT o.username, r.name FROM users c JOIN deploy_keys k ON k.creator_id = c.id
                 JOIN repositories r ON r.id = k.repo_id JOIN users o ON o.id = r.owner_id
             WHERE c.disabled_at IS NOT NULL AND ",
            works!(),
            " ORDER BY o.username, r.name LIMIT ?1"
        ))
        .bind(limit)
        .fetch_all(&self.db)
        .await?)
    }

    pub async fn deploy_key(&self, repo_id: i64, id: i64) -> Result<Option<DeployKey>> {
        Ok(sqlx::query_as("SELECT * FROM deploy_keys WHERE repo_id = ?1 AND id = ?2")
            .bind(repo_id)
            .bind(id)
            .fetch_optional(&self.db)
            .await?)
    }

    /// [`deploy_key`](Self::deploy_key), if it gives access.
    pub(crate) async fn working_deploy_key(&self, repo_id: i64, id: i64) -> Result<Option<DeployKey>> {
        Ok(sqlx::query_as(concat!("SELECT * FROM deploy_keys k WHERE k.repo_id = ?1 AND k.id = ?2 AND ", works!()))
            .bind(repo_id)
            .bind(id)
            .fetch_optional(&self.db)
            .await?)
    }

    pub async fn delete_deploy_key(&self, repo_id: i64, id: i64) -> Result<()> {
        let done = sqlx::query("DELETE FROM deploy_keys WHERE repo_id = ?1 AND id = ?2")
            .bind(repo_id)
            .bind(id)
            .execute(&self.db)
            .await?;
        if done.rows_affected() == 0 {
            return Err(Error::NotFound);
        }
        Ok(())
    }

    /// Whether there's a deploy key with this fingerprint that gives access.
    pub async fn deploy_key_exists(&self, fingerprint: &str) -> Result<bool> {
        let row: Option<(i64,)> = sqlx::query_as(concat!("SELECT k.id FROM deploy_keys k WHERE k.fingerprint = ?1 AND ", works!()))
            .bind(fingerprint)
            .fetch_optional(&self.db)
            .await?;
        Ok(row.is_some())
    }

    /// The deploy key with this fingerprint, if it gives access, recording
    /// that it was used.
    pub async fn deploy_key_by_fingerprint(&self, fingerprint: &str) -> Result<Option<DeployKey>> {
        let key: Option<DeployKey> = sqlx::query_as(concat!("SELECT * FROM deploy_keys k WHERE k.fingerprint = ?1 AND ", works!()))
            .bind(fingerprint)
            .fetch_optional(&self.db)
            .await?;
        let Some(mut key) = key else {
            return Ok(None);
        };
        let current = now();
        if key.last_used_at.is_none_or(|t| current - t >= 60) {
            sqlx::query("UPDATE deploy_keys SET last_used_at = ?2 WHERE id = ?1")
                .bind(key.id)
                .bind(current)
                .execute(&self.db)
                .await?;
            key.last_used_at = Some(current);
        }
        Ok(Some(key))
    }
}

#[cfg(test)]
mod tests {
    use crate::Core;

    const KEY: &str = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIC6zoxk3Z5bwvcVFAgXzaj00HQ9WJq6OzV7DGgTKSwKF ci@build";
    const OTHER: &str = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAICfostx/oKp+O+xjcX255z9zQFvnoQ+vdTuFIYxBV87f";
    const THIRD: &str = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAICfostx/oKp+O+xjcX255z9zQFvnoQ+vdTuFIYxBV87g";

    #[tokio::test]
    async fn deploy_keys() {
        let (core, _dir) = Core::for_tests().await;
        let ada = core.register("ada", "ada@example.com", "password1").await.unwrap();
        let repo = core.create_repo(&ada, "engine", "", false).await.unwrap();
        let other = core.create_repo(&ada, "other", "", false).await.unwrap();
        let key = core.add_deploy_key(&repo, &ada, "", KEY, false).await.unwrap();
        assert_eq!((key.title.as_str(), key.can_write), ("ci@build", false));
        assert!(core.add_deploy_key(&other, &ada, "again", KEY, true).await.is_err(), "one repository per key");
        assert!(core.deploy_key_exists(&key.fingerprint).await.unwrap());
        let found = core.deploy_key_by_fingerprint(&key.fingerprint).await.unwrap().unwrap();
        assert_eq!(found.repo_id, repo.id);
        assert!(core.deploy_keys(repo.id).await.unwrap()[0].last_used_at.is_some());
        // A key can't be both a person's and a repository's.
        assert!(core.add_ssh_key(ada.id, "laptop", KEY).await.is_err());
        core.add_ssh_key(ada.id, "laptop", OTHER).await.unwrap();
        assert!(core.add_deploy_key(&repo, &ada, "", OTHER, false).await.is_err());
        // It works as long as the repository's owner has an account.
        assert!(core.working_deploy_key(repo.id, key.id).await.unwrap().is_some());
        for (on, works) in [(false, false), (true, true)] {
            sqlx::query("UPDATE users SET disabled_at = CASE WHEN ?2 THEN NULL ELSE 1 END WHERE id = ?1")
                .bind(ada.id)
                .bind(on)
                .execute(&core.db)
                .await
                .unwrap();
            assert_eq!(core.deploy_key_exists(&key.fingerprint).await.unwrap(), works);
            assert_eq!(core.deploy_key_by_fingerprint(&key.fingerprint).await.unwrap().is_some(), works);
            assert_eq!(core.working_deploy_key(repo.id, key.id).await.unwrap().is_some(), works);
            assert!(core.deploy_key(repo.id, key.id).await.unwrap().is_some(), "it's still listed");
        }
        // Or if it's an organization, as long as one of its owners has.
        let [root, eve] = ["root2", "eve"].map(|name| (name, format!("{name}@example.com")));
        let root = core.register(root.0, &root.1, "password1").await.unwrap();
        let eve = core.register(eve.0, &eve.1, "password1").await.unwrap();
        let org = core.create_org(&eve, "acme").await.unwrap();
        core.set_org_member(&org, "root2", crate::OrgRole::Member).await.unwrap();
        let theirs = core.create_repo(&org, "site", "", true).await.unwrap();
        let left = core.add_deploy_key(&theirs, &eve, "", THIRD, true).await.unwrap();
        let works = async || core.deploy_key_exists(&left.fingerprint).await.unwrap();
        let listed = async || core.repos_with_keys_of_disabled(9).await.unwrap();
        assert!(works().await && listed().await.is_empty());
        core.set_disabled(&ada, &eve, true).await.unwrap();
        assert!(!works().await && listed().await.is_empty());
        core.set_org_member(&org, "root2", crate::OrgRole::Owner).await.unwrap();
        assert!(works().await);
        assert_eq!(listed().await, [("acme".to_owned(), "site".to_owned())]);
        core.set_disabled(&ada, &root, true).await.unwrap();
        assert!(!works().await && listed().await.is_empty());

        assert!(core.delete_deploy_key(other.id, key.id).await.is_err(), "only from its repository");
        core.delete_deploy_key(repo.id, key.id).await.unwrap();
        assert!(core.deploy_key_by_fingerprint(&key.fingerprint).await.unwrap().is_none());
        assert!(core.add_deploy_key(&repo, &ada, "", "ssh-rsa nonsense", false).await.is_err());
    }
}
