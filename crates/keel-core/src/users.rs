use std::collections::HashMap;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use crate::auth::{HASH_WAIT_TIMEOUT, hash_password, hash_token, new_token, verify_password};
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
/// How many names without an account have their wrong passwords
/// remembered, besides any in use right then; see [`LoginFailures`].
const MAX_UNKNOWN_LOGINS: usize = 100_000;
/// How long a sign-in waits for the others in progress for the same
/// account or name when they hold all of its tries: longer than a check
/// waits for its turn to hash, so those are normally done by then.
const LOGIN_WAIT: Duration = HASH_WAIT_TIMEOUT.saturating_add(Duration::from_secs(5));

fn login_failure_key(raw: &str) -> [u8; 32] {
    use sha2::{Digest, Sha256};
    Sha256::digest(raw.as_bytes()).into()
}

/// Whose sign-ins count together.
#[derive(Clone, Copy)]
enum LoginKey {
    /// An account, whichever of its name and email signs in: its id, and
    /// when it was made, since SQLite gives the id of the newest account,
    /// once deleted, to the next one.
    Account(i64, i64),
    /// A name or email without an account: SHA-256 of it with ASCII letters
    /// lowercased, the only ones SQLite folds when looking it up.
    Unknown([u8; 32]),
}

/// The sign-ins with a password for one account or unknown name.
#[derive(Default)]
struct Attempts {
    /// When wrong passwords were given, oldest first.
    failed: Vec<i64>,
    /// Sign-ins whose password is being checked, each holding a try.
    checking: usize,
    /// Wakes the sign-ins waiting for those; each holds a clone.
    done: Option<Arc<tokio::sync::Notify>>,
}

impl Attempts {
    /// Whether sign-ins are being checked or waiting.
    fn busy(&self) -> bool {
        self.checking > 0 || self.done.as_ref().is_some_and(|d| Arc::strong_count(d) > 1)
    }

    /// Nothing to remember: not busy, and no wrong password in the window.
    fn idle(&self, now: i64) -> bool {
        !self.busy() && self.failed.last().is_none_or(|&t| t <= now - LOGIN_WINDOW_SECS)
    }
}

/// Makes room in `map` for one more: once it has doubled since the last
/// time (so this costs little per sign-in), drops what has nothing left to
/// remember, and at `cap` all that isn't busy.
fn make_room<K>(map: &mut HashMap<K, Attempts>, next: &mut usize, cap: usize, now: i64) {
    if map.len() < *next {
        return;
    }
    if map.len() >= cap {
        map.retain(|_, a| a.busy());
    } else {
        map.retain(|_, a| !a.idle(now));
    }
    *next = if map.len() >= cap { 2 * map.len() } else { (2 * map.len()).max(1024).min(cap) };
}

/// Recent sign-ins with a password, to limit wrong ones. In memory: a
/// restart forgets them, which is fine for slowing down guessing.
///
/// A sign-in holds one of the `MAX_LOGIN_FAILURES` tries while its
/// password is checked, so parallel guesses can't get more. It counts as a
/// failure only if the password was wrong: a right one clears the
/// failures, and one that couldn't be checked (no turn to hash in time,
/// say, or the request ended) gives its try back. A sign-in finding the
/// tries left all held waits for those, rather than being refused as if
/// they were wrong: parallel clones with the right password all get in.
///
/// Accounts are kept for the whole window, whatever else arrives: there
/// are only as many as the database has. Names without an account count
/// the same way, so that the answers don't tell which accounts exist, but
/// anyone can make up any number of them: once there are
/// `MAX_UNKNOWN_LOGINS`, those no sign-in is using right then are
/// forgotten, failures and all. So made-up names can be told from
/// accounts by giving each ten wrong passwords (locking the accounts out),
/// then one each to `MAX_UNKNOWN_LOGINS` other names, then one more to
/// each, all Argon2id checks. The other names do for a whole batch at
/// once, so in a large one that's about eleven checks a name. Refusing new
/// names when full instead would tell them apart at the first try.
#[derive(Default)]
pub(crate) struct LoginFailures {
    /// By id and creation time; see [`LoginKey::Account`].
    accounts: HashMap<(i64, i64), Attempts>,
    unknown: HashMap<[u8; 32], Attempts>,
    /// Sizes at which to make room again; see [`make_room`].
    next_accounts: usize,
    next_unknown: usize,
}

/// What a sign-in found when taking a try.
enum Turn {
    /// It holds one now.
    Go,
    /// Wrong passwords used them up: seconds until one is back.
    Locked(i64),
    /// Sign-ins in progress hold all that are left; completes when one of
    /// them frees a try, or wrong passwords use up the last.
    Wait(std::pin::Pin<Box<tokio::sync::futures::OwnedNotified>>),
}

impl LoginFailures {
    fn attempts(&mut self, key: LoginKey, now: i64) -> &mut Attempts {
        match key {
            LoginKey::Account(id, made) => {
                if !self.accounts.contains_key(&(id, made)) {
                    make_room(&mut self.accounts, &mut self.next_accounts, usize::MAX, now);
                }
                self.accounts.entry((id, made)).or_default()
            }
            LoginKey::Unknown(name) => {
                if !self.unknown.contains_key(&name) {
                    make_room(&mut self.unknown, &mut self.next_unknown, MAX_UNKNOWN_LOGINS, now);
                }
                self.unknown.entry(name).or_default()
            }
        }
    }

    /// Takes one of `key`'s tries for a sign-in whose password is about to
    /// be checked.
    fn take(&mut self, key: LoginKey, now: i64) -> Turn {
        let a = self.attempts(key, now);
        a.failed.retain(|&t| t > now - LOGIN_WINDOW_SECS);
        if a.failed.len() >= MAX_LOGIN_FAILURES {
            return Turn::Locked(a.failed[0] + LOGIN_WINDOW_SECS - now);
        }
        if a.failed.len() + a.checking >= MAX_LOGIN_FAILURES {
            // In line before the lock is let go, so no try given back in
            // between is missed.
            let mut done = Box::pin(a.done.get_or_insert_default().clone().notified_owned());
            done.as_mut().enable();
            return Turn::Wait(done);
        }
        a.checking += 1;
        Turn::Go
    }

    /// Ends a sign-in holding one of `key`'s tries: `Some(right)` once its
    /// password was checked, `None` if it couldn't be.
    fn finish(&mut self, key: LoginKey, right: Option<bool>, now: i64) {
        let a = match key {
            LoginKey::Account(id, made) => self.accounts.get_mut(&(id, made)),
            LoginKey::Unknown(name) => self.unknown.get_mut(&name),
        };
        // Always there: entries are kept while busy.
        let Some(a) = a else { return };
        a.checking = a.checking.saturating_sub(1);
        a.failed.retain(|&t| t > now - LOGIN_WINDOW_SECS);
        match right {
            Some(true) => a.failed.clear(),
            Some(false) => a.failed.push(now),
            None => {}
        }
        if let Some(done) = &a.done {
            if right == Some(true) || a.failed.len() >= MAX_LOGIN_FAILURES {
                // All tries are back, or none are left: news for everyone
                // waiting.
                done.notify_waiters();
            } else if a.failed.len() + a.checking < MAX_LOGIN_FAILURES {
                // One is free, for the first in line.
                done.notify_one();
            }
        }
        if a.idle(now) {
            match key {
                LoginKey::Account(id, made) => self.accounts.remove(&(id, made)),
                LoginKey::Unknown(name) => self.unknown.remove(&name),
            };
        }
    }

    /// Forgets the wrong passwords given for a deleted account. Checks in
    /// progress keep their tries, and what they find counts for it alone.
    fn forget_account(&mut self, id: i64, made: i64, now: i64) {
        if let Some(a) = self.accounts.get_mut(&(id, made)) {
            a.failed.clear();
            if a.idle(now) {
                self.accounts.remove(&(id, made));
            }
        }
    }

    #[cfg(test)]
    fn age_by(&mut self, secs: i64) {
        for a in self.accounts.values_mut().chain(self.unknown.values_mut()) {
            a.failed.iter_mut().for_each(|t| *t -= secs);
        }
    }
}

/// A try held while a sign-in's password is checked; see
/// [`LoginFailures`]. Dropped before [`checked`](Self::checked), say
/// because the check failed or the request ended, it's given back.
struct LoginTry<'a> {
    failures: &'a std::sync::Mutex<LoginFailures>,
    key: LoginKey,
    right: Option<bool>,
}

impl<'a> LoginTry<'a> {
    /// Takes one of `key`'s tries, waiting up to `patience` while sign-ins
    /// in progress hold all that are left.
    async fn take(failures: &'a std::sync::Mutex<LoginFailures>, key: LoginKey, patience: Duration) -> Result<Self> {
        let deadline = tokio::time::Instant::now() + patience;
        loop {
            let turn = failures.lock().unwrap_or_else(|e| e.into_inner()).take(key, now());
            match turn {
                Turn::Go => return Ok(Self { failures, key, right: None }),
                Turn::Locked(wait) => {
                    let minutes = (wait + 59) / 60;
                    return invalid(format!(
                        "Too many failed attempts; try again in {minutes} minute{}.",
                        if minutes == 1 { "" } else { "s" }
                    ));
                }
                // Not the message above: their passwords may well be right.
                Turn::Wait(_) if tokio::time::Instant::now() >= deadline => {
                    return invalid("Too many sign-ins at once; try again in a moment.");
                }
                // Then looks again, also when the time is up.
                Turn::Wait(done) => {
                    let _ = tokio::time::timeout_at(deadline, done).await;
                }
            }
        }
    }

    /// Records how the check went: a wrong password counts.
    fn checked(mut self, right: bool) {
        self.right = Some(right);
    }
}

impl Drop for LoginTry<'_> {
    fn drop(&mut self) {
        self.failures.lock().unwrap_or_else(|e| e.into_inner()).finish(self.key, self.right, now());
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
        // Empty or too long to be anyone's: wrong without a lookup, and not
        // remembered, since such requests cost nothing to send.
        if trimmed.is_empty() || trimmed.len() > MAX_LOGIN_INPUT || password.len() > MAX_PASSWORD_INPUT {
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
        // Other names count together only if SQLite (NOCASE, which folds
        // ASCII only) finds the same account for them, or none: otherwise
        // locking one spelling out (say with a Kelvin sign for "k", which
        // Unicode lowercases) would tell whether another has an account.
        let key = match &user {
            Some(u) => LoginKey::Account(u.id, u.created_at),
            None => LoginKey::Unknown(login_failure_key(&trimmed.to_ascii_lowercase())),
        };
        // Taken before running Argon2id, so parallel guesses can't get past
        // MAX_LOGIN_FAILURES; given back if the check doesn't finish.
        let attempt = LoginTry::take(&self.login_failures, key, LOGIN_WAIT).await?;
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
        attempt.checked(ok);
        Ok(user.filter(|_| ok))
    }

    /// Forgets the wrong passwords given for `user`, once deleted: SQLite
    /// gives its id to the next account made, perhaps in the same second.
    pub(crate) fn forget_login_failures(&self, user: &User) {
        let mut failures = self.login_failures.lock().unwrap_or_else(|e| e.into_inner());
        failures.forget_account(user.id, user.created_at, now());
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
    use std::pin::{Pin, pin};
    use std::sync::Arc;
    use std::task::Poll;
    use std::time::Duration;

    use super::{LoginFailures, LoginKey, LoginTry, MAX_LOGIN_FAILURES, MAX_UNKNOWN_LOGINS, Turn, login_failure_key};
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

    #[tokio::test]
    async fn lockouts_dont_tell_which_accounts_exist() {
        /// What signing in with `then` says after ten wrong passwords with
        /// `first`, with or without `account`.
        async fn answer(account: Option<(&str, &str)>, first: &str, then: &str) -> String {
            let (core, _dir) = Core::for_tests().await;
            if let Some((name, email)) = account {
                core.register(name, email, "correct horse").await.unwrap();
            }
            for _ in 0..MAX_LOGIN_FAILURES {
                assert!(core.authenticate(first, "wrong").await.unwrap().is_none());
            }
            match core.authenticate(then, "wrong").await {
                Ok(None) => "wrong".into(),
                Ok(Some(_)) => panic!("signed in"),
                Err(e) => e.to_string(),
            }
        }
        // SQLite folds the case of ASCII letters only: a Kelvin sign (which
        // lowercases to "k") or an "É" doesn't find the account, so the
        // spelling mustn't count with it, whether or not there is one.
        let kate = ("kate", "kate@example.com");
        for (account, first, then) in [
            (kate, "\u{212A}ate", "kate"),
            (kate, "\u{212A}ate@example.com", "kate@example.com"),
            (("elodie", "\u{e9}lodie@example.com"), "\u{c9}lodie@example.com", "\u{e9}lodie@example.com"),
            (kate, "KATE", "kate"),
        ] {
            let with = answer(Some(account), first, then).await;
            assert_eq!(with, answer(None, first, then).await, "{first:?}, then {then:?}");
        }
    }

    #[tokio::test]
    async fn new_accounts_start_without_failures() {
        let (core, _dir) = Core::for_tests().await;
        let ada = core.register("ada", "ada@example.com", "correct horse").await.unwrap();
        // SQLite gives a deleted account's id to the next one made, but not
        // its wrong passwords: neither those counted (even within the same
        // second)...
        let bob = core.register("bob", "bob@example.com", "battery staple").await.unwrap();
        for _ in 0..MAX_LOGIN_FAILURES {
            assert!(core.authenticate("bob", "wrong").await.unwrap().is_none());
        }
        core.delete_user(&ada, &bob).await.unwrap();
        let carol = core.register("carol", "carol@example.com", "carols password").await.unwrap();
        assert_eq!(carol.id, bob.id);
        assert!(core.authenticate("carol", "carols password").await.unwrap().is_some());
        // ...nor those still being checked when it's deleted (made a while
        // before the next, as accounts that get deleted are).
        sqlx::query("UPDATE users SET created_at = created_at - 60 WHERE id = ?1")
            .bind(carol.id)
            .execute(&core.db)
            .await
            .unwrap();
        let carol = core.user_by_id(carol.id).await.unwrap().unwrap();
        let hashing = crate::auth::hold_hashing().await;
        let mut set = tokio::task::JoinSet::new();
        for _ in 0..MAX_LOGIN_FAILURES {
            let c = core.clone();
            set.spawn(async move { c.authenticate("carol", "wrong").await });
        }
        until_in_progress(&core, LoginKey::Account(carol.id, carol.created_at), MAX_LOGIN_FAILURES, 0).await;
        core.delete_user(&ada, &carol).await.unwrap();
        drop(hashing);
        while let Some(res) = set.join_next().await {
            assert!(res.unwrap().unwrap().is_none());
        }
        let dave = core.register("dave", "dave@example.com", "daves password").await.unwrap();
        assert_eq!(dave.id, carol.id);
        assert!(core.authenticate("dave", "daves password").await.unwrap().is_some());
    }

    /// Sign-ins for `key` being checked, and waiting for those.
    fn in_progress(core: &Core, key: LoginKey) -> (usize, usize) {
        let failures = core.login_failures.lock().unwrap();
        let attempts = match key {
            LoginKey::Account(id, made) => failures.accounts.get(&(id, made)),
            LoginKey::Unknown(name) => failures.unknown.get(&name),
        };
        attempts.map_or((0, 0), |a| (a.checking, a.done.as_ref().map_or(0, |d| Arc::strong_count(d) - 1)))
    }

    async fn until_in_progress(core: &Core, key: LoginKey, checking: usize, waiting: usize) {
        for _ in 0..1000 {
            if in_progress(core, key) == (checking, waiting) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("{:?} in progress, not {:?}", in_progress(core, key), (checking, waiting));
    }

    #[tokio::test]
    async fn parallel_sign_ins_wait_their_turn() {
        let (core, _dir) = Core::for_tests().await;
        let ada = core.register("ada", "ada@example.com", "correct horse").await.unwrap();
        let bob = core.register("bob", "bob@example.com", "battery staple").await.unwrap();
        // Fifteen clones at once with the right password, say from CI: while
        // ten are checked, the others wait for them...
        let hashing = crate::auth::hold_hashing().await;
        let mut set = tokio::task::JoinSet::new();
        for _ in 0..15 {
            let c = core.clone();
            set.spawn(async move { c.authenticate("ada", "correct horse").await });
        }
        until_in_progress(&core, LoginKey::Account(ada.id, ada.created_at), 10, 5).await;
        drop(hashing);
        // ...rather than being told the account is locked.
        while let Some(res) = set.join_next().await {
            assert_eq!(res.unwrap().unwrap().map(|u| u.id), Some(ada.id));
        }
        // Wrong ones still stop at ten: those waiting are told once the
        // tenth is checked.
        let hashing = crate::auth::hold_hashing().await;
        for _ in 0..15 {
            let c = core.clone();
            set.spawn(async move { c.authenticate("bob", "wrong").await });
        }
        until_in_progress(&core, LoginKey::Account(bob.id, bob.created_at), 10, 5).await;
        drop(hashing);
        let (mut wrong, mut locked) = (0, 0);
        while let Some(res) = set.join_next().await {
            match res.unwrap() {
                Ok(None) => wrong += 1,
                Err(Error::Invalid(msg)) if msg.starts_with("Too many failed attempts") => locked += 1,
                other => panic!("{other:?}"),
            }
        }
        assert_eq!((wrong, locked), (10, 5));
    }

    #[tokio::test]
    async fn unchecked_passwords_give_their_try_back() {
        let (core, _dir) = Core::for_tests().await;
        let ada = core.register("ada", "ada@example.com", "correct horse").await.unwrap();
        let key = LoginKey::Account(ada.id, ada.created_at);
        // A check that fails isn't a wrong password, whether it got no turn
        // to hash in time or the hash can't be read: retrying through it
        // doesn't lock the account.
        sqlx::query("UPDATE users SET password_hash = 'unreadable' WHERE id = ?1")
            .bind(ada.id)
            .execute(&core.db)
            .await
            .unwrap();
        for _ in 0..2 * MAX_LOGIN_FAILURES {
            let err = core.authenticate("ada", "correct horse").await.unwrap_err();
            assert!(matches!(err, Error::Internal(_)), "{err}");
        }
        assert_eq!(in_progress(&core, key), (0, 0));
        core.set_password(ada.id, "correct horse").await.unwrap();
        // Nor is a request that ends while its password waits to be checked.
        let hashing = crate::auth::hold_hashing().await;
        let c = core.clone();
        let ended = tokio::spawn(async move { c.authenticate("ada", "wrong").await });
        until_in_progress(&core, key, 1, 0).await;
        ended.abort();
        assert!(ended.await.unwrap_err().is_cancelled());
        drop(hashing);
        assert!(core.login_failures.lock().unwrap().accounts.is_empty(), "nothing to remember");
        assert!(core.authenticate("ada", "correct horse").await.unwrap().is_some());
    }

    #[tokio::test]
    async fn too_long_passwords_arent_remembered() {
        let (core, _dir) = Core::for_tests().await;
        core.register("ada", "ada@example.com", "correct horse").await.unwrap();
        // They cost nothing to send, so they mustn't fill the memory or
        // lock anyone out.
        let long = "x".repeat(super::MAX_PASSWORD_INPUT + 1);
        for i in 0..3 * MAX_LOGIN_FAILURES {
            assert!(core.authenticate("ada", &long).await.unwrap().is_none());
            assert!(core.authenticate(&format!("nobody{i}"), &long).await.unwrap().is_none());
        }
        {
            let failures = core.login_failures.lock().unwrap();
            assert!(failures.accounts.is_empty() && failures.unknown.is_empty());
        }
        assert!(core.authenticate("ada", "correct horse").await.unwrap().is_some());
    }

    #[test]
    fn made_up_names_dont_unlock_accounts() {
        let mut failures = LoginFailures::default();
        let now = crate::now();
        let ada = LoginKey::Account(1, 0);
        for _ in 0..MAX_LOGIN_FAILURES {
            assert!(matches!(failures.take(ada, now), Turn::Go));
            failures.finish(ada, Some(false), now);
        }
        let typo = login_failure_key("adaa");
        assert!(matches!(failures.take(LoginKey::Unknown(typo), now), Turn::Go));
        // Wrong passwords for far more made-up names than are kept: they
        // take bounded memory...
        for i in 0..2 * MAX_UNKNOWN_LOGINS as u64 {
            let mut junk = [0; 32];
            junk[..8].copy_from_slice(&i.to_le_bytes());
            assert!(matches!(failures.take(LoginKey::Unknown(junk), now), Turn::Go));
            failures.finish(LoginKey::Unknown(junk), Some(false), now);
            assert!(failures.unknown.len() <= MAX_UNKNOWN_LOGINS);
        }
        // ...but accounts stay locked out, and names being checked are kept.
        assert!(matches!(failures.take(ada, now), Turn::Locked(_)));
        failures.finish(LoginKey::Unknown(typo), Some(false), now);
        assert_eq!(failures.unknown[&typo].failed, [now]);
    }

    #[tokio::test]
    async fn sign_ins_wait_for_tries_in_progress() {
        let failures = std::sync::Mutex::new(LoginFailures::default());
        let key = LoginKey::Unknown(login_failure_key("nobody"));
        let mut held = Vec::new();
        for _ in 0..MAX_LOGIN_FAILURES {
            held.push(LoginTry::take(&failures, key, Duration::ZERO).await.unwrap());
        }
        // With all tries being checked, another sign-in waits, and gives up
        // in the end without saying it's locked out.
        let Err(err) = LoginTry::take(&failures, key, Duration::from_millis(50)).await else { panic!("got a try") };
        assert_eq!(err.to_string(), "Too many sign-ins at once; try again in a moment.");
        // It gets one given back by a check that didn't finish, at once...
        let mut waiting = pin!(LoginTry::take(&failures, key, Duration::from_secs(10)));
        assert!(poll_once(waiting.as_mut()).await.is_pending());
        drop(held.pop());
        let Poll::Ready(Ok(late)) = poll_once(waiting.as_mut()).await else { panic!("still waiting") };
        // ...but not by wrong passwords: once the tenth is counted, those
        // waiting are told.
        let mut waiting = pin!(LoginTry::take(&failures, key, Duration::from_secs(10)));
        assert!(poll_once(waiting.as_mut()).await.is_pending());
        held.drain(..).chain([late]).for_each(|t| t.checked(false));
        let Poll::Ready(Err(err)) = poll_once(waiting.as_mut()).await else { panic!("still waiting") };
        assert!(err.to_string().starts_with("Too many failed attempts"), "{err}");
    }

    #[tokio::test]
    async fn tries_freed_over_time_go_to_those_waiting() {
        let failures = std::sync::Mutex::new(LoginFailures::default());
        let key = LoginKey::Account(1, 0);
        for _ in 0..5 {
            LoginTry::take(&failures, key, Duration::ZERO).await.unwrap().checked(false);
        }
        let mut held = Vec::new();
        for _ in 0..5 {
            held.push(LoginTry::take(&failures, key, Duration::ZERO).await.unwrap());
        }
        let mut waiting = pin!(LoginTry::take(&failures, key, Duration::from_secs(10)));
        assert!(poll_once(waiting.as_mut()).await.is_pending());
        // Once the first wrong passwords are old, the next check to end,
        // even with a wrong one, leaves room.
        failures.lock().unwrap().age_by(super::LOGIN_WINDOW_SECS);
        held.pop().unwrap().checked(false);
        assert!(poll_once(waiting.as_mut()).await.is_ready());
    }

    async fn poll_once<F: Future>(mut fut: Pin<&mut F>) -> Poll<F::Output> {
        std::future::poll_fn(|cx| Poll::Ready(fut.as_mut().poll(cx))).await
    }
}
