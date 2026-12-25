use std::collections::HashMap;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use crate::auth::{HASH_WAIT_TIMEOUT, TOO_MANY_SIGN_INS, hash_password, hash_token, new_token, verify_password};
use crate::{Core, Error, Result, invalid, now, validate_email, validate_username};

pub const SESSION_TTL_SECS: i64 = 30 * 24 * 3600;
/// Why a sign-in ends that was right when it began.
pub(crate) const ACCOUNT_CHANGED: &str = "This account was just changed. Sign in again.";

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

/// Whose tries count together.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum LoginKey {
    /// An account, whichever of its name and email signs in: its id.
    Account(i64),
    /// A name or email without an account: SHA-256 of it with ASCII letters
    /// lowercased, the only ones SQLite folds when looking it up.
    Unknown([u8; 32]),
    /// A browser that signed in to the account before, or is signed in to
    /// it. Everybody can give wrong passwords for an account, as names are
    /// public; that way it doesn't keep its owner out.
    Known([u8; 32]),
}

impl LoginKey {
    /// For the browser that has `secret`, trying `what` (a password, say:
    /// getting one right mustn't give tries at the other back).
    pub(crate) fn known(what: &str, secret: &str) -> Self {
        Self::Known(login_failure_key(&format!("{what} {secret}")))
    }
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
///
/// Browsers known to an account are kept with the accounts: it takes the
/// account's password to become one.
#[derive(Default)]
pub(crate) struct LoginFailures {
    accounts: HashMap<LoginKey, Attempts>,
    unknown: HashMap<LoginKey, Attempts>,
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
    /// The map that `key` is in, and when to make room there.
    fn map(&mut self, key: LoginKey) -> (&mut HashMap<LoginKey, Attempts>, &mut usize) {
        match key {
            LoginKey::Account(_) | LoginKey::Known(_) => (&mut self.accounts, &mut self.next_accounts),
            LoginKey::Unknown(_) => (&mut self.unknown, &mut self.next_unknown),
        }
    }

    fn attempts(&mut self, key: LoginKey, now: i64) -> &mut Attempts {
        let cap = if matches!(key, LoginKey::Unknown(_)) { MAX_UNKNOWN_LOGINS } else { usize::MAX };
        let (map, next) = self.map(key);
        if !map.contains_key(&key) {
            make_room(map, next, cap, now);
        }
        map.entry(key).or_default()
    }

    /// Gives `key` all tries back, for a password that's new.
    fn forget(&mut self, key: LoginKey) {
        let (map, _) = self.map(key);
        if let Some(a) = map.get_mut(&key) {
            a.failed.clear();
            if let Some(done) = &a.done {
                done.notify_waiters();
            }
            if !a.busy() {
                map.remove(&key);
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
        let (map, _) = self.map(key);
        // Always there: entries are kept while busy.
        let Some(a) = map.get_mut(&key) else { return };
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
            map.remove(&key);
        }
    }

    #[cfg(test)]
    fn age_by(&mut self, secs: i64) {
        for a in self.accounts.values_mut().chain(self.unknown.values_mut()) {
            a.failed.iter_mut().for_each(|t| *t -= secs);
        }
    }
}

/// A try held while a password or code is checked; see [`LoginFailures`].
/// Dropped before [`checked`](Self::checked), say because the check failed
/// or the request ended, it's given back.
pub(crate) struct LoginTry<'a> {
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
                    return invalid(TOO_MANY_SIGN_INS);
                }
                // Then looks again, also when the time is up.
                Turn::Wait(done) => {
                    let _ = tokio::time::timeout_at(deadline, done).await;
                }
            }
        }
    }

    /// Records how the check went: a wrong password or code counts.
    pub(crate) fn checked(mut self, right: bool) {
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
    /// Commits they make here may carry `email` (see
    /// [`Core::commit_email`]).
    pub show_email: bool,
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

    /// The hash of the password `self` was read with, to see whether it's
    /// still that one.
    pub(crate) fn password_hash(&self) -> &str {
        &self.password_hash
    }
}

/// SQL for an account `u` that somebody uses: it isn't disabled, and if it's
/// an organization, not all of its owners are.
macro_rules! in_use {
    () => {
        "(u.disabled_at IS NULL
          AND (u.kind != 'org' OR EXISTS (SELECT 1 FROM org_members om JOIN users owner ON owner.id = om.user_id
                                          WHERE om.org_id = u.id AND om.role = 'owner' AND owner.disabled_at IS NULL)))"
    };
}
pub(crate) use in_use;

/// How many keys, tokens and connected sign-ins there are that sign in to an
/// account, or sign in its name, whatever its password is.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, sqlx::FromRow)]
pub struct OtherAccess {
    pub tokens: i64,
    pub ssh_keys: i64,
    pub gpg_keys: i64,
    /// Accounts at the single sign-on provider: one, or none.
    pub sign_ins: i64,
}

/// Whether `new` can be a password.
pub(crate) fn validate_password(new: &str) -> Result<()> {
    if new.chars().count() < 8 {
        return invalid("Passwords must be at least 8 characters long.");
    }
    if new.len() > MAX_PASSWORD_INPUT {
        return invalid("Passwords must be at most 1024 bytes long.");
    }
    Ok(())
}

/// What an account is created with, checked; see [`Core::new_account`].
pub(crate) struct NewAccount<'a> {
    username: &'a str,
    email: &'a str,
    password_hash: String,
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

    /// Sets whether commits the user makes here carry their address.
    pub async fn set_show_email(&self, user_id: i64, show: bool) -> Result<()> {
        sqlx::query("UPDATE users SET show_email = ?2 WHERE id = ?1").bind(user_id).bind(show).execute(&self.db).await?;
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
        let new = self.new_account(username, email, password).await?;
        let mut tx = self.write_tx().await?;
        let user = self.insert_user_in(&mut tx, &new, by_admin).await?;
        tx.commit().await?;
        Ok(user)
    }

    /// Checks what an account is to be created with, before the transaction
    /// that does it: hashing takes a while.
    pub(crate) async fn new_account<'a>(&self, username: &'a str, email: &'a str, password: &str) -> Result<NewAccount<'a>> {
        validate_username(username)?;
        let email = validate_email(email)?;
        validate_password(password)?;
        Ok(NewAccount { username, email, password_hash: hash_password(password.to_owned()).await? })
    }

    pub(crate) async fn insert_user_in(&self, conn: &mut sqlx::SqliteConnection, new: &NewAccount<'_>, by_admin: bool) -> Result<User> {
        let (count,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM users WHERE kind = 'user'")
            .fetch_one(&mut *conn)
            .await?;
        if count > 0 && !by_admin && !self.registration_open() {
            return invalid("Registration is closed.");
        }
        let taken: Option<(String,)> =
            sqlx::query_as("SELECT username FROM users WHERE username = ?1 OR email = ?2")
                .bind(new.username)
                .bind(new.email)
                .fetch_optional(&mut *conn)
                .await?;
        if let Some((existing,)) = taken {
            return invalid(if existing.eq_ignore_ascii_case(new.username) {
                "That username is taken."
            } else {
                "An account with that email already exists."
            });
        }
        Ok(sqlx::query_as::<_, User>(concat!(
            "INSERT INTO users (username, email, password_hash, is_admin, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5) RETURNING ",
            user_columns!()
        ))
        .bind(new.username)
        .bind(new.email)
        .bind(&new.password_hash)
        .bind(count == 0)
        .bind(now())
        .fetch_one(&mut *conn)
        .await?)
    }

    /// Checks a username (or email) and password.
    pub async fn authenticate(&self, login: &str, password: &str) -> Result<Option<User>> {
        self.authenticate_from(None, login, password).await
    }

    /// [`authenticate`](Self::authenticate) for a browser that may have
    /// signed in before: `device` is what it got from
    /// [`device_token`](Self::device_token) then.
    pub async fn authenticate_from(&self, device: Option<&str>, login: &str, password: &str) -> Result<Option<User>> {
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
            Some(u) => device.and_then(|d| self.known_device(u, d)).unwrap_or(LoginKey::Account(u.id)),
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

    /// For a browser that just signed in to `user`'s account, to keep for
    /// the next time: with it, it has tries of its own
    /// ([`LoginKey::Known`]). It doesn't sign in, and works until the
    /// password changes.
    pub fn device_token(&self, user: &User) -> Result<String> {
        let nonce = new_token()?;
        Ok(format!("{}.{nonce}.{}", user.id, self.device_signature(user, &nonce)))
    }

    fn device_signature(&self, user: &User, nonce: &str) -> String {
        let signed = format!("{} {nonce} {}", user.id, user.password_hash);
        crate::sign(&self.derived_secret("browsers that signed in"), signed.as_bytes()).trim_start_matches("sha256=").to_owned()
    }

    /// Whose tries count for a browser with `token`, if it got that from
    /// signing in to `user`'s account.
    fn known_device(&self, user: &User, token: &str) -> Option<LoginKey> {
        let (id, rest) = token.split_once('.')?;
        let (nonce, signature) = rest.split_once('.')?;
        let made = id == user.id.to_string() && crate::totp::same(signature, &self.device_signature(user, nonce));
        made.then(|| LoginKey::known("sign-in", nonce))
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

    /// Whether `password` is a signed-in user's, before a sensitive change.
    /// Their `session` has tries of its own ([`LoginKey::Known`]), so a
    /// stolen one can't be used to guess it.
    pub async fn confirm_password(&self, user: &User, session: &str, password: &str) -> Result<bool> {
        // As it is now, not when the request began.
        let user = self.user_by_id(user.id).await?.filter(|u| u.has_password() && !u.disabled);
        let Some(user) = user.filter(|_| password.len() <= MAX_PASSWORD_INPUT) else { return Ok(false) };
        let attempt = self.login_try(LoginKey::known("password", session)).await?;
        let right = verify_password(password.to_owned(), user.password_hash).await?;
        attempt.checked(right);
        Ok(right)
    }

    /// Takes one of `key`'s tries, or fails with what to tell the person.
    pub(crate) async fn login_try(&self, key: LoginKey) -> Result<LoginTry<'_>> {
        LoginTry::take(&self.login_failures, key, LOGIN_WAIT).await
    }

    /// Gives an account whose password was changed all its tries back:
    /// those wrong ones were for another.
    pub(crate) fn forget_login_failures(&self, user_id: i64) {
        self.login_failures.lock().unwrap_or_else(|e| e.into_inner()).forget(LoginKey::Account(user_id));
    }

    /// Sets a password, the first for an account made with single sign-on,
    /// signs out all sessions, and ends pending second sign-in steps and
    /// reset links. Callers confirm that it's the owner, and start a new
    /// session for their browser with the user that this returns.
    pub async fn set_password(&self, user_id: i64, new: &str) -> Result<User> {
        validate_password(new)?;
        let hash = hash_password(new.to_owned()).await?;
        let mut tx = self.write_tx().await?;
        let user = sqlx::query_as::<_, User>(concat!(
            "UPDATE users SET password_hash = ?2 WHERE id = ?1 AND kind = 'user' RETURNING ",
            user_columns!()
        ))
        .bind(user_id)
        .bind(hash)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(user) = user else { return Err(Error::NotFound) };
        Self::end_sign_ins(&mut tx, user_id).await?;
        tx.commit().await?;
        self.forget_login_failures(user_id);
        self.tell_of_new_password(&user).await;
        Ok(user)
    }

    /// Signs an account out everywhere, and ends what a sign-in or a new
    /// password could still come of.
    pub(crate) async fn end_sign_ins(conn: &mut sqlx::SqliteConnection, user_id: i64) -> Result<()> {
        for sql in [
            "DELETE FROM sessions WHERE user_id = ?1",
            "DELETE FROM login_challenges WHERE user_id = ?1",
            // Kept for a while, as they count for how many are sent.
            "UPDATE email_tokens SET used_at = unixepoch() WHERE user_id = ?1 AND purpose = 'reset' AND used_at IS NULL",
        ] {
            sqlx::query(sql).bind(user_id).execute(&mut *conn).await?;
        }
        Ok(())
    }

    pub async fn other_access(&self, user_id: i64) -> Result<OtherAccess> {
        Ok(sqlx::query_as(
            "SELECT (SELECT COUNT(*) FROM access_tokens WHERE user_id = ?1) AS tokens,
                    (SELECT COUNT(*) FROM ssh_keys WHERE user_id = ?1) AS ssh_keys,
                    (SELECT COUNT(*) FROM gpg_keys WHERE user_id = ?1) AS gpg_keys,
                    (SELECT COUNT(*) FROM external_identities WHERE user_id = ?1 AND issuer = ?2) AS sign_ins",
        )
        .bind(user_id)
        .bind(self.config.oidc.as_ref().map(|o| o.issuer.as_str()))
        .fetch_one(&self.db)
        .await?)
    }

    /// Removes them all, for an owner who doesn't know whose they are. (If
    /// the account has no password, its connected sign-in stays, or nobody
    /// could sign in any more.)
    pub async fn remove_other_access(&self, user_id: i64) -> Result<()> {
        let mut tx = self.write_tx().await?;
        Self::remove_other_access_in(&mut tx, user_id).await?;
        Ok(tx.commit().await?)
    }

    /// Returns how many there were.
    pub(crate) async fn remove_other_access_in(conn: &mut sqlx::SqliteConnection, user_id: i64) -> Result<u64> {
        let mut removed = 0;
        for sql in [
            "DELETE FROM access_tokens WHERE user_id = ?1",
            "DELETE FROM ssh_keys WHERE user_id = ?1",
            "DELETE FROM gpg_keys WHERE user_id = ?1",
            "DELETE FROM external_identities WHERE user_id IN (SELECT id FROM users WHERE id = ?1 AND password_hash != '')",
        ] {
            removed += sqlx::query(sql).bind(user_id).execute(&mut *conn).await?.rows_affected();
        }
        Ok(removed)
    }

    /// When whoever has the session `token` last showed that they're the
    /// account's owner, if it's valid and they did.
    pub async fn confirmed_at(&self, token: &str) -> Result<Option<i64>> {
        let row: Option<(Option<i64>,)> = sqlx::query_as("SELECT confirmed_at FROM sessions WHERE token_hash = ?1 AND expires_at > ?2")
            .bind(hash_token(token))
            .bind(now())
            .fetch_optional(&self.db)
            .await?;
        Ok(row.and_then(|(t,)| t))
    }

    /// Records that whoever has the session `token` just showed that.
    pub async fn session_confirmed(&self, token: &str) -> Result<()> {
        sqlx::query("UPDATE sessions SET confirmed_at = ?2 WHERE token_hash = ?1")
            .bind(hash_token(token))
            .bind(now())
            .execute(&self.db)
            .await?;
        Ok(())
    }

    /// Changes the email address, which then needs verifying again. Callers
    /// confirm that it's the owner: password resets go to the new address.
    /// If it isn't, the owner hears of it at the old one.
    pub async fn set_email(&self, user: &User, email: &str) -> Result<()> {
        let email = validate_email(email)?;
        let mut tx = self.write_tx().await?;
        let before: Option<User> = sqlx::query_as(concat!("SELECT ", user_columns!(), " FROM users WHERE id = ?1 AND kind = 'user'"))
            .bind(user.id)
            .fetch_optional(&mut *tx)
            .await?;
        let Some(before) = before else { return Err(Error::NotFound) };
        let result = sqlx::query(
            "UPDATE users SET email = ?2,
                email_verified_at = CASE WHEN email = ?2 THEN email_verified_at END,
                had_verified_email = had_verified_email OR email_verified_at IS NOT NULL
             WHERE id = ?1",
        )
        .bind(user.id)
        .bind(email)
        .execute(&mut *tx)
        .await;
        match result {
            Err(sqlx::Error::Database(e)) if e.is_unique_violation() => {
                return invalid("An account with that email already exists.");
            }
            r => r?,
        };
        tx.commit().await?;
        if !before.email.eq_ignore_ascii_case(email) {
            let what = format!(
                "The email address of your account on {} was just changed to {email}. Links to choose a new password go there now.",
                self.config.site_name
            );
            let otherwise = "sign in, change it back and change your password. If you can't sign in any more, ask an administrator for help";
            self.tell_owner(&before, "Your email address was changed", &what, otherwise, "/settings/account").await;
        }
        Ok(())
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
    /// `confirmed` is when they showed that they're the account's owner.
    ///
    /// Fails if the password was changed or the account disabled since
    /// `user` was read, with the password that was checked: that signed out
    /// all sessions, so this one mustn't outlast it.
    pub async fn create_session(&self, user: &User, confirmed: Option<i64>) -> Result<String> {
        let token = new_token()?;
        let now = now();
        let started = sqlx::query(
            "INSERT INTO sessions (token_hash, user_id, created_at, expires_at, confirmed_at)
             SELECT ?1, id, ?4, ?5, ?6 FROM users WHERE id = ?2 AND password_hash = ?3 AND disabled_at IS NULL",
        )
        .bind(hash_token(&token))
        .bind(user.id)
        .bind(&user.password_hash)
        .bind(now)
        .bind(now + SESSION_TTL_SECS)
        .bind(confirmed)
        .execute(&self.db)
        .await?;
        if started.rows_affected() == 0 {
            return invalid(ACCOUNT_CHANGED);
        }
        Ok(token)
    }

    pub async fn session_user(&self, token: &str) -> Result<Option<User>> {
        Ok(sqlx::query_as::<_, User>(concat!(
            "SELECT ",
            user_columns!(u),
            " FROM sessions s JOIN users u ON u.id = s.user_id
             WHERE s.token_hash = ?1 AND s.expires_at > ?2 AND u.disabled_at IS NULL"
        ))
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

        let token = core.create_session(&ada, None).await.unwrap();
        assert_eq!(core.session_user(&token).await.unwrap().unwrap().id, ada.id);
        core.delete_session(&token).await.unwrap();
        assert!(core.session_user(&token).await.unwrap().is_none());

        let token = core.create_session(&ada, None).await.unwrap();
        assert!(core.set_password(ada.id, "short").await.is_err());
        let changed = core.set_password(ada.id, "new password").await.unwrap();
        assert!(core.session_user(&token).await.unwrap().is_none(), "sessions revoked");
        assert!(core.authenticate("ada", "new password").await.unwrap().is_some());
        // Nor does a sign-in go on that was right with the password before,
        // or before the account was disabled.
        let err = core.create_session(&ada, None).await.unwrap_err();
        assert!(err.to_string().contains("Sign in again"), "{err}");
        core.create_session(&changed, None).await.unwrap();
        sqlx::query("UPDATE users SET disabled_at = 1 WHERE id = ?1").bind(bob.id).execute(&core.db).await.unwrap();
        assert!(core.create_session(&bob, None).await.is_err());

        assert!(core.set_email(&ada, "bob@example.com").await.is_err());
        core.set_email(&ada, "lovelace@example.com").await.unwrap();
        assert!(core.authenticate("lovelace@example.com", "new password").await.unwrap().is_some());
    }

    #[tokio::test]
    async fn confirming_with_the_password() {
        let (core, _dir) = Core::for_tests().await;
        let ada = core.register("ada", "ada@example.com", "correct horse").await.unwrap();
        // When a session was last confirmed is remembered with it.
        let one = core.create_session(&ada, None).await.unwrap();
        let two = core.create_session(&ada, Some(5)).await.unwrap();
        assert_eq!((core.confirmed_at(&one).await.unwrap(), core.confirmed_at(&two).await.unwrap()), (None, Some(5)));
        core.session_confirmed(&one).await.unwrap();
        assert!(core.confirmed_at(&one).await.unwrap().is_some_and(|t| t >= crate::now() - 60));
        assert_eq!(core.confirmed_at(&two).await.unwrap(), Some(5));
        assert_eq!(core.confirmed_at("nonsense").await.unwrap(), None);

        // Wrong passwords for the account, which anyone can give, don't
        // keep whoever is signed in from confirming.
        for _ in 0..MAX_LOGIN_FAILURES {
            assert!(core.authenticate("ada", "wrong").await.unwrap().is_none());
        }
        assert!(core.authenticate("ada", "correct horse").await.is_err());
        assert!(core.confirm_password(&ada, &one, "correct horse").await.unwrap());
        // But a stolen session can't be used to guess the password either.
        for _ in 0..MAX_LOGIN_FAILURES {
            assert!(!core.confirm_password(&ada, &one, "wrong").await.unwrap());
        }
        assert!(core.confirm_password(&ada, &one, "correct horse").await.is_err());
        assert!(core.confirm_password(&ada, &two, "correct horse").await.unwrap());
        // As it is now, not when the user was read.
        core.set_password(ada.id, "new password").await.unwrap();
        assert!(!core.confirm_password(&ada, &two, "correct horse").await.unwrap());
        assert!(core.confirm_password(&ada, &two, "new password").await.unwrap());
    }

    #[tokio::test]
    async fn browsers_known_to_an_account_have_their_own_tries() {
        let (core, _dir) = Core::for_tests().await;
        let ada = core.register("ada", "ada@example.com", "correct horse").await.unwrap();
        let bob = core.register("bob", "bob@example.com", "battery staple").await.unwrap();
        let known = core.device_token(&ada).unwrap();
        let sign_in = async |device: &str, password: &str| match core.authenticate_from(Some(device), "ada", password).await {
            Ok(user) => user.map_or("wrong", |_| "right").to_owned(),
            Err(e) => e.to_string(),
        };
        // Somebody gives ten wrong passwords...
        for _ in 0..MAX_LOGIN_FAILURES {
            assert!(core.authenticate("ada", "wrong").await.unwrap().is_none());
        }
        assert!(sign_in("", "correct horse").await.contains("Too many failed attempts"));
        // ...which keeps out who has never signed in, or only says so.
        let (theirs, (rest, _)) = (core.device_token(&bob).unwrap(), known.rsplit_once('.').unwrap());
        for made_up in [&theirs, &format!("{rest}.{}", "0".repeat(64)), &format!("{}{known}", bob.id), rest, "1", ".."] {
            assert!(sign_in(made_up, "correct horse").await.contains("Too many failed attempts"), "{made_up}");
        }
        // Not a browser that did.
        assert_eq!(sign_in(&known, "correct horse").await, "right");
        for _ in 0..MAX_LOGIN_FAILURES {
            assert_eq!(sign_in(&known, "wrong").await, "wrong");
        }
        assert!(sign_in(&known, "correct horse").await.contains("Too many failed attempts"));
        assert_eq!(sign_in(&core.device_token(&ada).unwrap(), "correct horse").await, "right");
        // A new password gives the account its tries back, and browsers
        // have to sign in with it to be known.
        let ada = core.set_password(ada.id, "new password").await.unwrap();
        assert!(core.authenticate("ada", "new password").await.unwrap().is_some());
        assert_eq!(core.known_device(&ada, &known), None);
        assert!(core.known_device(&ada, &core.device_token(&ada).unwrap()).is_some());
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
        // Not even with those of the last account that was deleted.
        let bob = core.register("bob", "bob@example.com", "battery staple").await.unwrap();
        for _ in 0..MAX_LOGIN_FAILURES {
            assert!(core.authenticate("bob", "wrong").await.unwrap().is_none());
        }
        core.delete_user(&ada, &bob).await.unwrap();
        let carol = core.register("carol", "carol@example.com", "carols password").await.unwrap();
        assert!(carol.id > bob.id);
        assert!(core.authenticate("carol", "carols password").await.unwrap().is_some());
    }

    /// Sign-ins for `key` being checked, and waiting for those.
    fn in_progress(core: &Core, key: LoginKey) -> (usize, usize) {
        let failures = core.login_failures.lock().unwrap();
        let attempts = match key {
            LoginKey::Unknown(_) => failures.unknown.get(&key),
            _ => failures.accounts.get(&key),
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
        until_in_progress(&core, LoginKey::Account(ada.id), 10, 5).await;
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
        until_in_progress(&core, LoginKey::Account(bob.id), 10, 5).await;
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
        let key = LoginKey::Account(ada.id);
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
        let ada = LoginKey::Account(1);
        for _ in 0..MAX_LOGIN_FAILURES {
            assert!(matches!(failures.take(ada, now), Turn::Go));
            failures.finish(ada, Some(false), now);
        }
        let typo = LoginKey::Unknown(login_failure_key("adaa"));
        assert!(matches!(failures.take(typo, now), Turn::Go));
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
        failures.finish(typo, Some(false), now);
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
        let key = LoginKey::Account(1);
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
