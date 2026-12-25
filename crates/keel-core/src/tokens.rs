//! Personal access tokens, used instead of passwords for git over HTTP.
//!
//! Tokens look like `keel_<43 base64url chars>`. The prefix lets the server
//! tell a token from a password without a database lookup, and secret
//! scanners recognise leaked tokens.

use crate::auth::{hash_token, new_token};
use crate::{Core, Error, Result, User, invalid, now, one_line};

pub const TOKEN_PREFIX: &str = "keel_";

#[derive(Clone, Debug, sqlx::FromRow)]
pub struct AccessToken {
    pub id: i64,
    pub user_id: i64,
    pub name: String,
    pub hint: String,
    pub can_write: bool,
    /// Carries the owner's site administration, if they have it.
    pub site_admin: bool,
    /// May add and remove the owner's SSH and GPG keys.
    pub manage_keys: bool,
    pub created_at: i64,
    pub last_used_at: Option<i64>,
    pub expires_at: Option<i64>,
}

impl AccessToken {
    pub fn is_expired(&self) -> bool {
        self.expires_at.is_some_and(|t| t <= now())
    }
}

pub fn looks_like_token(s: &str) -> bool {
    s.starts_with(TOKEN_PREFIX)
}

/// What a token may do beyond reading as its owner.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TokenRights {
    /// Push, and change things through the API.
    pub write: bool,
    /// Add and remove its owner's SSH and GPG keys.
    pub manage_keys: bool,
}

impl Core {
    /// Creates a token and returns it together with the secret, which is
    /// shown to the user once and cannot be retrieved later. Only `site_admin`
    /// tokens of administrators act as administrators, and only
    /// `manage_keys` tokens change their owner's SSH and GPG keys.
    pub async fn create_token(
        &self,
        user_id: i64,
        name: &str,
        can_write: bool,
        site_admin: bool,
        manage_keys: bool,
        expires_in_days: Option<i64>,
    ) -> Result<(AccessToken, String)> {
        let name = one_line(name);
        if name.is_empty() || name.chars().count() > 100 {
            return invalid("Give the token a name (up to 100 characters).");
        }
        if manage_keys && !can_write {
            return invalid("A token that manages keys also needs to allow pushing: a key it adds can push.");
        }
        let secret = format!("{TOKEN_PREFIX}{}", new_token()?);
        let hint = secret[secret.len() - 4..].to_owned();
        let now = now();
        let mut tx = self.write_tx().await?;
        let flags: Option<(bool, bool)> =
            sqlx::query_as("SELECT is_admin, disabled_at IS NOT NULL FROM users WHERE id = ?1 AND kind = 'user'")
                .bind(user_id)
                .fetch_optional(&mut *tx)
                .await?;
        let Some((is_admin, disabled)) = flags else {
            return Err(Error::NotFound);
        };
        if disabled {
            return invalid("This account is disabled.");
        }
        if site_admin && !is_admin {
            return invalid("Only administrators can create tokens for site administration.");
        }
        if is_admin && manage_keys && !site_admin {
            return invalid("For administrators, a token that manages keys must also have site administration scope.");
        }
        let token = sqlx::query_as::<_, AccessToken>(
            "INSERT INTO access_tokens (user_id, name, token_hash, hint, can_write, site_admin, created_at, expires_at,
                manage_keys)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
             RETURNING id, user_id, name, hint, can_write, site_admin, manage_keys, created_at, last_used_at, expires_at",
        )
        .bind(user_id)
        .bind(name)
        .bind(hash_token(&secret))
        .bind(hint)
        .bind(can_write)
        .bind(site_admin)
        .bind(now)
        // Saturating: an expiry too far off to compute is never reached.
        .bind(expires_in_days.map(|d| now.saturating_add(d.saturating_mul(86400))))
        .bind(manage_keys)
        .fetch_one(&mut *tx)
        .await?;
        tx.commit().await?;
        let what = format!(
            "The access token “{}” was just created for your account on {}. Whoever has it can use your repositories.",
            token.name, self.config.site_name
        );
        self.tell_owner_of_access(user_id, "An access token was created for your account", &what).await;
        Ok((token, secret))
    }

    pub async fn tokens(&self, user_id: i64) -> Result<Vec<AccessToken>> {
        Ok(sqlx::query_as(
            "SELECT id, user_id, name, hint, can_write, site_admin, manage_keys, created_at, last_used_at, expires_at
             FROM access_tokens WHERE user_id = ?1 ORDER BY created_at DESC",
        )
        .bind(user_id)
        .fetch_all(&self.db)
        .await?)
    }

    pub async fn delete_token(&self, user_id: i64, token_id: i64) -> Result<()> {
        let done = sqlx::query("DELETE FROM access_tokens WHERE id = ?1 AND user_id = ?2")
            .bind(token_id)
            .bind(user_id)
            .execute(&self.db)
            .await?;
        if done.rows_affected() == 0 {
            return Err(Error::NotFound);
        }
        Ok(())
    }

    /// Resolves a token to its owner and what it may do. Unknown and
    /// expired tokens give `None`. Unless the token is for site
    /// administration, the owner comes back as a non-administrator, so the
    /// token reaches only what they could without it. This is a single indexed lookup, unlike a
    /// password check, which deliberately takes tens of milliseconds.
    pub async fn authenticate_token(&self, secret: &str) -> Result<Option<(User, TokenRights)>> {
        if !looks_like_token(secret) {
            return Ok(None);
        }
        let current = now();
        let Some(row) = self.token_row(&hash_token(secret), current).await? else {
            return Ok(None);
        };
        if row.token_last_used_at.is_none_or(|t| current - t >= 60) {
            sqlx::query("UPDATE access_tokens SET last_used_at = ?2 WHERE id = ?1")
                .bind(row.token_id)
                .bind(current)
                .execute(&self.db)
                .await?;
        }
        Ok(Some(row.grants()))
    }

    /// Like [`authenticate_token`](Self::authenticate_token), for a token
    /// that already signed in, and without recording that it's used.
    pub(crate) async fn token_owner(&self, token: &crate::TokenId) -> Result<Option<(User, TokenRights)>> {
        Ok(self.token_row(&token.0, now()).await?.map(TokenAuthRow::grants))
    }

    async fn token_row(&self, hash: &[u8], current: i64) -> Result<Option<TokenAuthRow>> {
        let row: Option<TokenAuthRow> = sqlx::query_as(concat!(
            "SELECT t.id AS token_id, t.can_write, t.site_admin, t.manage_keys, t.last_used_at AS token_last_used_at, ",
            user_columns!(u),
            " FROM access_tokens t JOIN users u ON u.id = t.user_id
              WHERE t.token_hash = ?1 AND (t.expires_at IS NULL OR t.expires_at > ?2) AND u.disabled_at IS NULL"
        ))
        .bind(hash)
        .bind(current)
        .fetch_optional(&self.db)
        .await?;
        Ok(row)
    }
}

/// A token that may be used, with its owner.
#[derive(sqlx::FromRow)]
struct TokenAuthRow {
    token_id: i64,
    can_write: bool,
    site_admin: bool,
    manage_keys: bool,
    token_last_used_at: Option<i64>,
    #[sqlx(flatten)]
    user: User,
}

impl TokenAuthRow {
    /// Who the token acts as, and what it may do.
    fn grants(mut self) -> (User, TokenRights) {
        // A key signs in with all of its owner's access. So a token that
        // doesn't have it all can't add any: one from before its owner
        // became an administrator, say.
        let everything = self.site_admin || !self.user.is_admin;
        self.user.is_admin &= self.site_admin;
        // Changing keys is a change: never for a read-only token.
        let manage_keys = self.manage_keys && self.can_write && everything;
        (self.user, TokenRights { write: self.can_write, manage_keys })
    }
}

#[cfg(test)]
mod tests {
    use super::TokenRights;
    use crate::Core;

    #[tokio::test]
    async fn token_lifecycle() {
        let (core, _dir) = Core::for_tests().await;
        let ada = core.register("ada", "ada@example.com", "password1").await.unwrap();
        let bob = core.register("bob", "bob@example.com", "password1").await.unwrap();

        assert!(core.create_token(ada.id, " ", false, false, false, None).await.is_err());
        let (token, secret) = core.create_token(ada.id, "laptop", true, false, false, Some(30)).await.unwrap();
        assert!(secret.starts_with("keel_") && secret.len() > 40);
        assert!(secret.ends_with(&token.hint));

        let (user, rights) = core.authenticate_token(&secret).await.unwrap().unwrap();
        assert_eq!((user.id, rights), (ada.id, TokenRights { write: true, manage_keys: false }));
        assert!(core.tokens(ada.id).await.unwrap()[0].last_used_at.is_some());
        assert!(core.authenticate_token("keel_wrong").await.unwrap().is_none());
        assert!(core.authenticate_token("not-a-token").await.unwrap().is_none());

        // Any number of days is fine, however far off.
        let (far, _) = core.create_token(ada.id, "far", false, false, false, Some(i64::MAX)).await.unwrap();
        assert_eq!(far.expires_at, Some(i64::MAX));

        // Expired tokens stop working.
        let (_, old) = core.create_token(ada.id, "old", false, false, false, Some(-1)).await.unwrap();
        assert!(core.authenticate_token(&old).await.unwrap().is_none());

        assert!(core.delete_token(bob.id, token.id).await.is_err());
        core.delete_token(ada.id, token.id).await.unwrap();
        assert!(core.authenticate_token(&secret).await.unwrap().is_none());

        // Changing keys takes a token made for it, which can also push; admins must grant site_admin too.
        assert!(core.create_token(bob.id, "keys", false, false, true, None).await.is_err(), "read-only");
        assert!(core.create_token(ada.id, "keys-noadmin", true, false, true, None).await.is_err(), "admin needs site_admin");
        let (keys, secret) = core.create_token(bob.id, "keys", true, false, true, None).await.unwrap();
        assert!(keys.manage_keys && core.tokens(bob.id).await.unwrap().iter().any(|t| t.manage_keys));
        assert!(core.authenticate_token(&secret).await.unwrap().unwrap().1.manage_keys);
    }

    #[tokio::test]
    async fn administration_needs_its_own_tokens() {
        let (core, _dir) = Core::for_tests().await;
        let ada = core.register("ada", "ada@example.com", "password1").await.unwrap();
        let bob = core.register("bob", "bob@example.com", "password1").await.unwrap();
        assert!(ada.is_admin);
        // An administrator's everyday token acts without administration.
        let (_, everyday) = core.create_token(ada.id, "ci", true, false, false, None).await.unwrap();
        assert!(!core.authenticate_token(&everyday).await.unwrap().unwrap().0.is_admin);
        let (t, admin) = core.create_token(ada.id, "admin", true, true, false, None).await.unwrap();
        assert!(t.site_admin);
        assert!(core.authenticate_token(&admin).await.unwrap().unwrap().0.is_admin);
        // Others can't ask for it.
        assert!(core.create_token(bob.id, "x", true, true, false, None).await.is_err());
        // A token from before somebody became an administrator doesn't get
        // them more: a key it adds would sign in as one.
        let (_, keys) = core.create_token(bob.id, "keys", true, false, true, None).await.unwrap();
        assert!(core.authenticate_token(&keys).await.unwrap().unwrap().1.manage_keys);
        core.set_site_admin(&bob, true).await.unwrap();
        let (user, rights) = core.authenticate_token(&keys).await.unwrap().unwrap();
        assert_eq!((user.is_admin, rights), (false, TokenRights { write: true, manage_keys: false }));
        core.set_site_admin(&bob, false).await.unwrap();
        assert!(core.authenticate_token(&keys).await.unwrap().unwrap().1.manage_keys);
        // A private repository is out of an everyday token's reach.
        let secret = core.create_repo(&bob, "secret", "", true).await.unwrap();
        let (u, _) = core.authenticate_token(&everyday).await.unwrap().unwrap();
        assert_eq!(core.access(&secret, Some(&u)).await.unwrap(), crate::Access::None);
        let (u, _) = core.authenticate_token(&admin).await.unwrap().unwrap();
        assert_eq!(core.access(&secret, Some(&u)).await.unwrap(), crate::Access::Admin);
    }
}
