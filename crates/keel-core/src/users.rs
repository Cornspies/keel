use std::sync::OnceLock;

use crate::auth::{hash_password, hash_token, new_token, verify_password};
use crate::{Core, Result, invalid, now, validate_email, validate_username};

pub const SESSION_TTL_SECS: i64 = 30 * 24 * 3600;
/// 80 random bits in four groups from an alphabet without look-alikes, e.g.
/// `K7QM-2XDR-9WFA-HC3P`.
fn new_setup_code() -> Result<String> {
    const ALPHABET: &[u8; 32] = b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789";
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).map_err(|e| anyhow::anyhow!("getrandom: {e}"))?;
    let chars: Vec<char> = bytes.iter().map(|b| ALPHABET[usize::from(b % 32)] as char).collect();
    Ok(chars.chunks(4).map(|c| c.iter().collect::<String>()).collect::<Vec<_>>().join("-"))
}

/// Wrong passwords allowed per account (or unknown name) in
/// `LOGIN_WINDOW_SECS`; then signing in with a password is refused for a
/// while.
const MAX_LOGIN_FAILURES: usize = 10;
const LOGIN_WINDOW_SECS: i64 = 15 * 60;
const MAX_LOGIN_INPUT: usize = 254;
pub(crate) const MAX_PASSWORD_INPUT: usize = 1024;

fn login_failure_key(raw: &str) -> [u8; 32] {
    use sha2::{Digest, Sha256};
    Sha256::digest(raw.as_bytes()).into()
}

/// Times of recent wrong passwords, keyed by SHA-256 of the lowercased
/// account name in a bounded TTL cache.
pub(crate) struct LoginFailures(moka::sync::Cache<[u8; 32], Vec<i64>>);

impl Default for LoginFailures {
    fn default() -> Self {
        Self(
            moka::sync::Cache::builder()
                .max_capacity(100_000)
                .time_to_live(std::time::Duration::from_secs(LOGIN_WINDOW_SECS as u64))
                .build(),
        )
    }
}

impl LoginFailures {
    /// Checks whether `key` is locked out; if not, atomically reserves a slot
    /// for the in-flight attempt so concurrent bursts cannot slip past the cap.
    fn reserve_or_locked(&self, key: &[u8; 32], now: i64) -> Option<i64> {
        let mut times = self.0.get(key).unwrap_or_default();
        times.retain(|&t| t > now - LOGIN_WINDOW_SECS);
        if times.len() >= MAX_LOGIN_FAILURES {
            self.0.insert(*key, times.clone());
            return Some(times[0] + LOGIN_WINDOW_SECS - now);
        }
        times.push(now);
        self.0.insert(*key, times);
        None
    }

    fn clear(&self, key: &[u8; 32]) {
        self.0.invalidate(key);
    }

    #[cfg(test)]
    fn age_by(&self, secs: i64) {
        let entries: Vec<([u8; 32], Vec<i64>)> = self.0.iter().map(|(k, v)| (*k, v)).collect();
        for (k, mut times) in entries {
            for t in &mut times {
                *t -= secs;
            }
            self.0.insert(k, times);
        }
    }
}

/// A user account or an organization (`kind == "org"`), which share one
/// namespace.
#[derive(Clone, sqlx::FromRow)]
pub struct User {
    pub id: i64,
    pub username: String,
    /// Empty for organizations.
    pub email: String,
    password_hash: String,
    pub is_admin: bool,
    pub kind: String,
    pub created_at: i64,
    /// Whether the user proved they receive mail at `email`.
    pub email_verified: bool,
    /// Which notifications are emailed: `all`, `participating` or `off`.
    pub email_notifications: String,
    /// Disabled by an administrator: can't sign in or use git.
    pub disabled: bool,
    /// Signing in needs a code from an authenticator app too.
    pub totp_enabled: bool,
    /// The uploaded avatar's content type; `None` for a generated one.
    pub avatar_type: Option<String>,
    /// Changes with every new avatar, to bust caches.
    pub avatar_version: i64,
    /// `auto` (follow the system), `light` or `dark`.
    #[sqlx(default)]
    pub theme: String,
}

impl User {
    pub fn is_org(&self) -> bool {
        self.kind == "org"
    }

    /// Accounts made by signing in with single sign-on have none until
    /// their owner sets one.
    pub fn has_password(&self) -> bool {
        !self.password_hash.is_empty()
    }
}

/// The theme choices: follow the system, or always light or dark.
pub const THEMES: [&str; 3] = ["auto", "light", "dark"];

// Hand-written so the password hash never ends up in logs.
impl std::fmt::Debug for User {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("User")
            .field("id", &self.id)
            .field("username", &self.username)
            .field("is_admin", &self.is_admin)
            .finish_non_exhaustive()
    }
}


impl Core {
    pub async fn set_theme(&self, user_id: i64, theme: &str) -> Result<()> {
        if !THEMES.contains(&theme) {
            return invalid("Unknown theme.");
        }
        sqlx::query("UPDATE users SET theme = ?2 WHERE id = ?1").bind(user_id).bind(theme).execute(&self.db).await?;
        Ok(())
    }

    /// Creates an account. The very first account becomes the administrator
    /// and is allowed even when registration is closed.
    pub async fn register(&self, username: &str, email: &str, password: &str) -> Result<User> {
        self.register_with_code(username, email, password, "").await
    }

    /// Signs up; the first account (the administrator) needs the setup
    /// code if the server requires one (see [`setup_code`](Self::setup_code)).
    pub async fn register_with_code(&self, username: &str, email: &str, password: &str, code: &str) -> Result<User> {
        if self.config.require_setup_code && !self.has_users().await? && !self.setup_code_matches(code) {
            // Whoever starts keel can read it; nobody else can guess it.
            return invalid(
                "The first account is the administrator, so it needs the setup code that keel printed when it started.",
            );
        }
        let user = self.insert_user(username, email, password, false).await?;
        if user.is_admin {
            *self.setup_code.lock().unwrap_or_else(|e| e.into_inner()) = None;
        }
        Ok(user)
    }

    /// The one-time code for creating the first account, while there are
    /// no accounts: random, kept in memory, and new at every start.
    pub async fn setup_code(&self) -> Result<Option<String>> {
        if !self.config.require_setup_code || self.has_users().await? {
            return Ok(None);
        }
        let mut code = self.setup_code.lock().unwrap_or_else(|e| e.into_inner());
        if code.is_none() {
            *code = Some(new_setup_code()?);
        }
        Ok(code.clone())
    }

    /// Logs the setup code, if one is needed: at startup, so whoever runs
    /// keel sees it in the terminal or the service's log.
    pub(crate) async fn announce_setup_code(&self) -> Result<()> {
        if let Some(code) = self.setup_code().await? {
            tracing::warn!(
                "no accounts yet: sign up at {}/register with the setup code {code} to become the administrator",
                self.config.base_url
            );
        }
        Ok(())
    }

    fn setup_code_matches(&self, given: &str) -> bool {
        let normalize = |s: &str| -> Vec<u8> {
            s.bytes().filter(|b| b.is_ascii_alphanumeric()).map(|b| b.to_ascii_uppercase()).collect()
        };
        let code = self.setup_code.lock().unwrap_or_else(|e| e.into_inner());
        let Some(code) = code.as_deref() else { return false };
        let (want, got) = (normalize(code), normalize(given));
        // Constant time, for codes of the right length.
        want.len() == got.len() && want.iter().zip(&got).fold(0u8, |acc, (a, b)| acc | (a ^ b)) == 0
    }

    /// Creates an account; `by_admin` even when registration is closed.
    pub(crate) async fn insert_user(&self, username: &str, email: &str, password: &str, by_admin: bool) -> Result<User> {
        validate_username(username)?;
        let email = validate_email(email)?;
        if password.chars().count() < 8 {
            return invalid("Passwords must be at least 8 characters long.");
        }
        if password.len() > MAX_PASSWORD_INPUT {
            return invalid("Passwords must be at most 1024 bytes long.");
        }

        let hash = hash_password(password.to_owned()).await?;
        let mut tx = self.write_tx().await?;
        let (count,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM users WHERE kind = 'user'")
            .fetch_one(&mut *tx)
            .await?;
        if count > 0 && !by_admin && !self.registration_open() {
            return invalid("Registration is closed.");
        }
        let taken: Option<(String,)> =
            sqlx::query_as("SELECT username FROM users WHERE username = ?1 OR email = ?2")
                .bind(username)
                .bind(email)
                .fetch_optional(&mut *tx)
                .await?;
        if let Some((existing,)) = taken {
            return invalid(if existing.eq_ignore_ascii_case(username) {
                "That username is taken."
            } else {
                "An account with that email already exists."
            });
        }
        let user = sqlx::query_as::<_, User>(concat!(
            "INSERT INTO users (username, email, password_hash, is_admin, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5) RETURNING ",
            user_columns!()
        ))
        .bind(username)
        .bind(email)
        .bind(hash)
        .bind(count == 0)
        .bind(now())
        .fetch_one(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(user)
    }

    /// Checks a username (or email) and password.
    pub async fn authenticate(&self, login: &str, password: &str) -> Result<Option<User>> {
        let trimmed = login.trim();
        if trimmed.is_empty() || trimmed.len() > MAX_LOGIN_INPUT {
            return Ok(None);
        }
        let user = sqlx::query_as::<_, User>(concat!(
            "SELECT ",
            user_columns!(),
            " FROM users WHERE kind = 'user' AND disabled_at IS NULL AND (username = ?1 OR email = ?1)"
        ))
        .bind(trimmed)
        .fetch_optional(&self.db)
        .await?;
        // Counted by account, whichever name or email is used to sign in.
        let key = login_failure_key(&user.as_ref().map_or(trimmed, |u| u.username.as_str()).to_lowercase());
        // Reserve the slot before running Argon2id so concurrent bursts cannot bypass MAX_LOGIN_FAILURES.
        let wait = self.login_failures.lock().unwrap_or_else(|e| e.into_inner()).reserve_or_locked(&key, now());
        if let Some(wait) = wait {
            let minutes = (wait + 59) / 60;
            return invalid(format!(
                "Too many failed attempts; try again in {minutes} minute{}.",
                if minutes == 1 { "" } else { "s" }
            ));
        }
        if password.len() > MAX_PASSWORD_INPUT {
            return Ok(None);
        }
        // Verify against a dummy hash for unknown users so response times
        // don't reveal which accounts exist.
        static DUMMY: OnceLock<String> = OnceLock::new();
        // Accounts without a password take as long, and never match.
        let hash = match user.as_ref().filter(|u| u.has_password()) {
            Some(u) => u.password_hash.clone(),
            None => match DUMMY.get() {
                Some(h) => h.clone(),
                None => {
                    let h = hash_password("dummy password".into()).await?;
                    DUMMY.get_or_init(|| h).clone()
                }
            },
        };
        let ok = verify_password(password.to_owned(), hash).await? && user.as_ref().is_some_and(User::has_password);
        if ok && user.is_some() {
            self.login_failures.lock().unwrap_or_else(|e| e.into_inner()).clear(&key);
        }
        Ok(user.filter(|_| ok))
    }

    pub async fn user_by_name(&self, username: &str) -> Result<Option<User>> {
        Ok(sqlx::query_as::<_, User>(concat!(
            "SELECT ",
            user_columns!(),
            " FROM users WHERE username = ?1"
        ))
        .bind(username)
        .fetch_optional(&self.db)
        .await?)
    }

    /// Changes a password after checking the current one, and signs out all
    /// sessions; the caller should start a new one for the current browser.
    pub async fn change_password(&self, user: &User, current: &str, new: &str) -> Result<()> {
        if !self.confirm_password(user, current).await? {
            return invalid("Your current password is incorrect.");
        }
        self.set_password(user.id, new).await
    }

    /// Whether `password` is a signed-in user's, before a sensitive change.
    /// Wrong ones count like failed sign-ins, so a stolen session can't be
    /// used to guess it.
    pub async fn confirm_password(&self, user: &User, password: &str) -> Result<bool> {
        Ok(self.authenticate(&user.username, password).await?.is_some_and(|u| u.id == user.id))
    }

    /// Sets a password, signs out all sessions, and ends pending second
    /// sign-in steps and reset links.
    pub(crate) async fn set_password(&self, user_id: i64, new: &str) -> Result<()> {
        if new.chars().count() < 8 {
            return invalid("Passwords must be at least 8 characters long.");
        }
        if new.len() > MAX_PASSWORD_INPUT {
            return invalid("Passwords must be at most 1024 bytes long.");
        }
        let hash = hash_password(new.to_owned()).await?;
        let mut tx = self.write_tx().await?;
        sqlx::query("UPDATE users SET password_hash = ?2 WHERE id = ?1")
            .bind(user_id)
            .bind(hash)
            .execute(&mut *tx)
            .await?;
        sqlx::query("DELETE FROM sessions WHERE user_id = ?1")
            .bind(user_id)
            .execute(&mut *tx)
            .await?;
        // A second sign-in step started with the old password.
        sqlx::query("DELETE FROM login_challenges WHERE user_id = ?1")
            .bind(user_id)
            .execute(&mut *tx)
            .await?;
        // Reset links sent earlier stop working.
        sqlx::query("DELETE FROM email_tokens WHERE user_id = ?1 AND purpose = 'reset'")
            .bind(user_id)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(())
    }

    /// Sets the first password of an account made with single sign-on
    /// (callers confirm it's its owner), and signs out all sessions.
    pub async fn set_first_password(&self, user: &User, new: &str) -> Result<()> {
        if user.has_password() {
            return invalid("This account has a password already; change it with the current one.");
        }
        self.set_password(user.id, new).await
    }

    /// When the session `token` started, if it's valid: signing in again
    /// is how accounts without a password confirm sensitive changes.
    pub async fn session_started(&self, token: &str) -> Result<Option<i64>> {
        let row: Option<(i64,)> = sqlx::query_as("SELECT created_at FROM sessions WHERE token_hash = ?1 AND expires_at > ?2")
            .bind(hash_token(token))
            .bind(now())
            .fetch_optional(&self.db)
            .await?;
        Ok(row.map(|(t,)| t))
    }

    /// Changes the email address, which then needs verifying again, after
    /// checking the password: password resets go to the new address.
    pub async fn change_email(&self, user: &User, password: &str, email: &str) -> Result<()> {
        if !self.confirm_password(user, password).await? {
            return invalid("Your password is incorrect.");
        }
        self.set_email(user, email).await
    }

    /// [`change_email`](Self::change_email) without the password, for
    /// callers that confirmed the owner another way.
    pub async fn set_email(&self, user: &User, email: &str) -> Result<()> {
        let user_id = user.id;
        let email = validate_email(email)?;
        let result = sqlx::query(
            "UPDATE users SET email = ?2,
                email_verified_at = CASE WHEN email = ?2 THEN email_verified_at END
             WHERE id = ?1",
        )
            .bind(user_id)
            .bind(email)
            .execute(&self.db)
            .await;
        match result {
            Err(sqlx::Error::Database(e)) if e.is_unique_violation() => {
                invalid("An account with that email already exists.")
            }
            r => r.map(|_| ()).map_err(Into::into),
        }
    }

    pub async fn has_users(&self) -> Result<bool> {
        let row: Option<(i64,)> = sqlx::query_as("SELECT id FROM users WHERE kind = 'user' LIMIT 1")
            .fetch_optional(&self.db)
            .await?;
        Ok(row.is_some())
    }

    pub async fn user_by_id(&self, id: i64) -> Result<Option<User>> {
        Ok(sqlx::query_as::<_, User>(concat!(
            "SELECT ",
            user_columns!(),
            " FROM users WHERE id = ?1"
        ))
        .bind(id)
        .fetch_optional(&self.db)
        .await?)
    }

    /// Starts a session and returns the token to put in the cookie.
    pub async fn create_session(&self, user_id: i64) -> Result<String> {
        let token = new_token()?;
        let now = now();
        sqlx::query(
            "INSERT INTO sessions (token_hash, user_id, created_at, expires_at)
             VALUES (?1, ?2, ?3, ?4)",
        )
        .bind(hash_token(&token))
        .bind(user_id)
        .bind(now)
        .bind(now + SESSION_TTL_SECS)
        .execute(&self.db)
        .await?;
        Ok(token)
    }

    pub async fn session_user(&self, token: &str) -> Result<Option<User>> {
        Ok(sqlx::query_as::<_, User>(
            "SELECT u.id, u.username, COALESCE(u.email, '') AS email, u.password_hash, u.is_admin,
                u.kind, u.created_at, u.email_verified_at IS NOT NULL AS email_verified, u.email_notifications,
                u.disabled_at IS NOT NULL AS disabled, u.totp_secret IS NOT NULL AS totp_enabled,
                u.avatar_type, u.avatar_version, u.theme
             FROM sessions s JOIN users u ON u.id = s.user_id
             WHERE s.token_hash = ?1 AND s.expires_at > ?2 AND u.disabled_at IS NULL",
        )
        .bind(hash_token(token))
        .bind(now())
        .fetch_optional(&self.db)
        .await?)
    }

    pub async fn delete_session(&self, token: &str) -> Result<()> {
        sqlx::query("DELETE FROM sessions WHERE token_hash = ?1")
            .bind(hash_token(token))
            .execute(&self.db)
            .await?;
        Ok(())
    }

    pub(crate) async fn delete_expired_sessions(&self) -> Result<()> {
        sqlx::query("DELETE FROM sessions WHERE expires_at <= ?1")
            .bind(now())
            .execute(&self.db)
            .await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use crate::{Core, Error};

    #[tokio::test]
    async fn register_login_session() {
        let (core, _dir) = Core::for_tests().await;
        let ada = core.register("ada", "ada@example.com", "correct horse").await.unwrap();
        assert!(ada.is_admin, "first user is admin");
        let bob = core.register("bob", "bob@example.com", "battery staple").await.unwrap();
        assert!(!bob.is_admin);

        for (name, email) in [("ADA", "x@example.com"), ("carol", "Ada@Example.com")] {
            let err = core.register(name, email, "long enough").await.unwrap_err();
            assert!(matches!(err, Error::Invalid(_)));
        }
        assert!(core.register("carol", "c@example.com", "short").await.is_err());

        assert!(core.authenticate("ada", "wrong password").await.unwrap().is_none());
        assert!(core.authenticate("nobody", "correct horse").await.unwrap().is_none());
        let user = core.authenticate("ada@example.com", "correct horse").await.unwrap().unwrap();
        assert_eq!(user.id, ada.id);

        let token = core.create_session(ada.id).await.unwrap();
        assert_eq!(core.session_user(&token).await.unwrap().unwrap().id, ada.id);
        core.delete_session(&token).await.unwrap();
        assert!(core.session_user(&token).await.unwrap().is_none());

        let token = core.create_session(ada.id).await.unwrap();
        assert!(core.change_password(&ada, "wrong", "new password").await.is_err());
        assert!(core.change_password(&ada, "correct horse", "short").await.is_err());
        core.change_password(&ada, "correct horse", "new password").await.unwrap();
        assert!(core.session_user(&token).await.unwrap().is_none(), "sessions revoked");
        assert!(core.authenticate("ada", "new password").await.unwrap().is_some());

        let err = core.change_email(&ada, "wrong", "lovelace@example.com").await.unwrap_err();
        assert!(err.to_string().contains("password is incorrect"), "{err}");
        assert_eq!(core.user_by_id(ada.id).await.unwrap().unwrap().email, "ada@example.com");
        assert!(core.change_email(&ada, "new password", "bob@example.com").await.is_err());
        core.change_email(&ada, "new password", "lovelace@example.com").await.unwrap();
        assert!(core.authenticate("lovelace@example.com", "new password").await.unwrap().is_some());
    }

    #[tokio::test]
    async fn limits_wrong_passwords() {
        let (core, _dir) = Core::for_tests().await;
        core.register("ada", "ada@example.com", "correct horse").await.unwrap();
        core.register("bob", "bob@example.com", "battery staple").await.unwrap();
        // A success clears earlier failures.
        for _ in 0..9 {
            assert!(core.authenticate("ada", "wrong").await.unwrap().is_none());
        }
        assert!(core.authenticate("ada", "correct horse").await.unwrap().is_some());
        // Ten in a row, by name or email, lock the account out.
        for i in 0..10 {
            let login = if i % 2 == 0 { "Ada" } else { "ada@example.com" };
            assert!(core.authenticate(login, "wrong").await.unwrap().is_none());
        }
        for password in ["wrong", "correct horse"] {
            let err = core.authenticate("ada", password).await.unwrap_err();
            assert!(err.to_string().contains("Too many failed attempts; try again in 15 minutes"), "{err}");
        }
        assert!(core.authenticate("bob", "battery staple").await.unwrap().is_some(), "others aren't");
        // Unknown names are limited too.
        for _ in 0..10 {
            assert!(core.authenticate("nobody", "x").await.unwrap().is_none());
        }
        assert!(core.authenticate("NOBODY", "x").await.is_err());
        // Until the failures are old enough.
        core.login_failures.lock().unwrap().age_by(super::LOGIN_WINDOW_SECS);
        assert!(core.authenticate("ada", "correct horse").await.unwrap().is_some());

        // Concurrent wrong attempts cannot bypass the lockout window.
        let mut set = tokio::task::JoinSet::new();
        for _ in 0..15 {
            let c = core.clone();
            set.spawn(async move { c.authenticate("bob", "wrong").await });
        }
        let mut errs = 0usize;
        while let Some(res) = set.join_next().await {
            if res.unwrap().is_err() {
                errs += 1;
            }
        }
        assert_eq!(errs, 5, "only 10 attempts admitted before lockout");
    }
}
