//! Email: an outbox that a background worker (the `keel-mail` crate)
//! sends through SMTP, address verification, password resets, and
//! notification emails.
//!
//! Notification emails only go to verified addresses, so nobody can sign up
//! with someone else's address and have keel mail them. What does go there
//! are links to verify the address or to reset the password, and only a few:
//! see [`Core::email_token`].

use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

use crate::auth::{hash_password, hash_token, new_token};
use crate::users::validate_password;
use crate::{Core, Error, Issue, Repo, Result, User, invalid, now};

/// Higher priority ensures password reset, verification, and invite mail isn't
/// starved behind bulk notification mail.
const PRIORITY_TRANSACTIONAL: i64 = 10;

/// How long to wait after each failed attempt; then the mail is given up,
/// after two days: that's enough for somebody to notice that the server's
/// password has expired, say.
const RETRY_DELAYS: &[i64] = &[60, 300, 1800, 7200, 6 * HOUR, 6 * HOUR, 6 * HOUR, 6 * HOUR, 6 * HOUR, 6 * HOUR, 6 * HOUR, 6 * HOUR];
const LEASE_SECS: i64 = 300;
const HOUR: i64 = 3600;
const DAY: i64 = 86_400;
const WEEK: i64 = 7 * DAY;
/// An account gets this many links of a kind at an address, this many
/// seconds apart, and more only every so often ([`Link::apart`]).
const LINKS_AT_FIRST: i64 = 3;
const RESEND_AFTER: i64 = 60;
/// Links that accounts whose address isn't verified get in a day: each of
/// them, whatever the address, and all of them together at one mailbox.
const UNVERIFIED_PER_DAY: i64 = 10;
/// And at any address in an hour, so that mail servers don't take this one
/// for a spammer's.
const UNVERIFIED_PER_HOUR: i64 = 200;
/// Notification emails in an hour that somebody causes, and that somebody
/// gets.
const CAUSED_PER_HOUR: u32 = 200;
const NOTIFIED_PER_HOUR: u32 = 30;
/// Emails in an hour that somebody gets about changes to their account.
const WARNED_PER_HOUR: u32 = 20;
/// Longest answer of a mail server that's kept, in characters.
const MAX_REASON: usize = 500;
/// Longest comment quoted in a notification email.
const MAX_QUOTE: usize = 4000;

/// What a link by email does.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Link {
    Verify,
    Reset,
    /// A reset link too, for an account that an administrator just made.
    Invite,
}

impl Link {
    fn purpose(self) -> &'static str {
        match self {
            Self::Verify => "verify",
            Self::Reset | Self::Invite => "reset",
        }
    }

    /// How long it works.
    fn ttl(self) -> i64 {
        match self {
            Self::Reset => HOUR,
            Self::Verify | Self::Invite => 7 * DAY,
        }
    }

    /// What the mail with it is about.
    fn about(self) -> About<'static> {
        About::Account { expires_at: Some(now() + self.ttl()) }
    }

    /// How long after the first few until the next one: never longer than
    /// it works, so its owner always has one that does, whoever keeps
    /// asking for more.
    fn apart(self) -> i64 {
        match self {
            Self::Reset | Self::Invite => HOUR,
            Self::Verify => DAY,
        }
    }
}

const BAD_RESET_LINK: &str = "This link is invalid or has expired. Request a new one.";
const BAD_VERIFY_LINK: &str =
    "This link is invalid or has expired. You can request a new one in your account settings.";

/// What [`Core::count_mail`] counts.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Counted {
    /// Notifications that an account caused.
    CausedBy,
    /// Notifications to an account.
    NotifiedOf,
    /// Emails about changes to an account.
    Warned,
    /// Links that weren't sent as there were too many on this server.
    LinksRefused,
}

/// The mailbox that mail to `email` probably arrives in, to count what it
/// gets: at many providers, `ada+keel@` and `a.d.a@` are `ada@` too.
fn mailbox(email: &str) -> String {
    let email = email.to_lowercase();
    match email.split_once('@') {
        Some((name, host)) => format!("{}@{host}", name.split('+').next().unwrap_or_default().replace('.', "")),
        None => email,
    }
}

/// What an email is about.
enum About<'a> {
    Notification {
        repo_id: i64,
        /// Who caused it: it isn't sent any more once their account is
        /// disabled.
        actor_id: Option<i64>,
        /// The conversation's Message-ID.
        thread: &'a str,
    },
    /// An invitation: it isn't sent any more once that ended.
    Invitation { id: i64, inviter_id: i64 },
    /// The account itself: these go before notifications. If they have a
    /// link, there's no use for them after it expires.
    Account { expires_at: Option<i64> },
}

#[derive(Clone, Debug, sqlx::FromRow)]
pub struct Mail {
    pub id: i64,
    pub to_addr: String,
    pub subject: String,
    pub body: String,
    pub thread: Option<String>,
    pub attempts: i64,
    /// There's no use for it after this, as the link in it doesn't work.
    pub expires_at: Option<i64>,
    /// The invitation to an organization or a repository that it's about.
    pub invitation_id: Option<i64>,
}

/// Why someone gets a notification, for the email footer.
/// What a notification email begins with. `what` is like `pull request #3 in
/// ada/engine`; `activity` is as [`Core::notify`] gets it.
fn what_happened(who: Option<&str>, activity: &str, what: &str) -> String {
    let who = who.unwrap_or("Someone");
    match activity {
        crate::activity::AUTO_MERGE_STOPPED => format!("{activity} for {what}"),
        "turned off auto-merge" => format!("{who} {activity} for {what}"),
        "commented" => format!("{who} commented on {what}"),
        "requested changes" => format!("{who} requested changes to {what}"),
        "assigned you" => format!("{who} assigned you to {what}"),
        "requested your review" => format!("{who} asked you to review {what}"),
        "dismissed your review" => format!("{who} dismissed your review of {what}"),
        "changed the title" | "changed your description" | "changed the title and your description" | "changed the base branch" => {
            format!("{who} {activity} of {what}")
        }
        "changed your comment" | "deleted your comment" => format!("{who} {activity} on {what}"),
        "marked ready for review" => format!("{who} marked {what} as ready for review"),
        _ => format!("{who} {activity} {what}"),
    }
}

fn reason_phrase(reason: &str, repo: &str) -> String {
    match reason {
        "assigned" => "you were assigned".into(),
        "review_requested" => "your review was requested".into(),
        "mentioned" => "you were mentioned".into(),
        "author" => "you opened it".into(),
        "participating" => "you commented on it".into(),
        "auto_merge" => "you turned on auto-merge".into(),
        "subscribed" => "you subscribed to it".into(),
        _ => format!("you watch {repo}"),
    }
}

impl Core {
    pub fn mail_enabled(&self) -> bool {
        self.config.mail.is_some()
    }

    /// The host part for Message-IDs, and for addresses that stand for
    /// accounts.
    pub(crate) fn mail_domain(&self) -> String {
        let rest = self.config.base_url.split_once("://").map_or(&*self.config.base_url, |(_, r)| r);
        rest.split(['/', ':']).next().filter(|h| !h.is_empty()).unwrap_or("keel").to_owned()
    }

    /// Queues a message to `to` (dropped if mail isn't configured). Once
    /// it's committed, the worker hears of it with `mail_wakeup`.
    async fn insert_mail<'c>(
        &self,
        db: impl sqlx::SqliteExecutor<'c>,
        to: &User,
        subject: &str,
        body: &str,
        about: About<'_>,
    ) -> Result<()> {
        if !self.mail_enabled() || to.email.is_empty() {
            return Ok(());
        }
        let (priority, repo_id, actor_id, thread, expires_at, invitation_id) = match about {
            About::Notification { repo_id, actor_id, thread } => (0, Some(repo_id), actor_id, Some(thread), None, None),
            About::Invitation { id, inviter_id } => (0, None, Some(inviter_id), None, None, Some(id)),
            About::Account { expires_at } => (PRIORITY_TRANSACTIONAL, None, None, None, expires_at, None),
        };
        sqlx::query(
            "INSERT INTO mail_outbox (to_addr, subject, body, thread, priority, user_id, repo_id, actor_id, next_attempt_at,
                created_at, expires_at, invitation_id)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?9, ?10, ?11)",
        )
        .bind(&to.email)
        .bind(subject)
        .bind(body)
        .bind(thread)
        .bind(priority)
        .bind(to.id)
        .bind(repo_id)
        .bind(actor_id)
        .bind(now())
        .bind(expires_at)
        .bind(invitation_id)
        .execute(db)
        .await?;
        Ok(())
    }

    /// Counts another mail of a kind, for an account. Returns how many that
    /// makes in this hour, which starts with the first of them.
    fn count_mail(&self, what: Counted, user_id: i64) -> u32 {
        let count: Arc<AtomicU32> = self.mail_counts.get_with((what, user_id), Arc::default);
        count.fetch_add(1, Ordering::Relaxed).saturating_add(1)
    }

    /// Emails an account's owner about a change to who can use it, in case
    /// it wasn't them: `what` happened, and what to do `otherwise` at
    /// `path`. Only at an address that's known to be theirs, and not
    /// endlessly, as whoever has the account can do such things all day.
    ///
    /// The change is made already, so if this fails, it's only logged.
    pub(crate) async fn tell_owner(&self, user: &User, subject: &str, what: &str, otherwise: &str, path: &str) {
        if !self.mail_enabled() || !user.email_verified || self.count_mail(Counted::Warned, user.id) > WARNED_PER_HOUR {
            return;
        }
        let (site, base) = (&self.config.site_name, &self.config.base_url);
        let body = format!("Hi {},\n\n{what}\n\nIf this wasn't you, {otherwise}:\n\n{base}{path}\n", user.username);
        let about = About::Account { expires_at: None };
        match self.insert_mail(&self.db, user, &format!("[{site}] {subject}"), &body, about).await {
            Ok(()) => self.mail_wakeup.notify_one(),
            Err(e) => tracing::warn!("telling {} about their account: {e}", user.username),
        }
    }

    /// [`tell_owner`](Self::tell_owner) of a key or an access token that
    /// was added.
    pub(crate) async fn tell_owner_of_access(&self, user_id: i64, subject: &str, what: &str) {
        let user = match self.user_by_id(user_id).await {
            Ok(Some(user)) => user,
            Ok(None) => return,
            Err(e) => return tracing::warn!("telling somebody about their account: {e}"),
        };
        let otherwise = "change your password, and remove the keys, access tokens and connected sign-ins that aren't yours";
        self.tell_owner(&user, subject, what, otherwise, "/settings/security").await;
    }

    /// Drops notification mail still waiting to go to someone who can no
    /// longer read the repository it's about, as
    /// [`granted_access`](Self::granted_access) decides: after it was made
    /// private, or they were removed from it. Everyone who can still read it
    /// (its owner, a collaborator, a member of its organization, a site
    /// administrator, or anyone if it's public) keeps theirs. `user_id` and
    /// `repo_id` narrow which mail is looked at.
    pub(crate) async fn revoke_mail_for_lost_access<'c>(
        &self,
        db: impl sqlx::SqliteExecutor<'c>,
        user_id: Option<i64>,
        repo_id: Option<i64>,
    ) -> Result<()> {
        sqlx::query(
            "DELETE FROM mail_outbox
             WHERE status = 'pending' AND priority = 0 AND invitation_id IS NULL
               AND (?1 IS NULL OR user_id = ?1)
               AND (?2 IS NULL OR repo_id = ?2)
               AND NOT EXISTS (
                   SELECT 1 FROM repositories r JOIN users u ON u.id = mail_outbox.user_id
                   WHERE r.id = mail_outbox.repo_id
                     AND (r.is_private = 0
                          OR (u.disabled_at IS NULL
                              AND (u.is_admin OR u.id = r.owner_id
                                   OR EXISTS (SELECT 1 FROM collaborators c WHERE c.repo_id = r.id AND c.user_id = u.id)
                                   OR EXISTS (SELECT 1 FROM org_members m WHERE m.org_id = r.owner_id AND m.user_id = u.id)))))",
        )
        .bind(user_id)
        .bind(repo_id)
        .execute(db)
        .await?;
        Ok(())
    }

    // -- For the mail worker ----------------------------------------------

    pub fn mail_wakeup(&self) -> std::sync::Arc<tokio::sync::Notify> {
        self.mail_wakeup.clone()
    }

    /// A Message-ID for one message (`<…@host>`).
    pub fn new_message_id(&self) -> String {
        format!("<{}@{}>", crate::webhooks::new_guid(), self.mail_domain())
    }

    /// Lets all waiting mail be sent at once: when keel starts, nobody else
    /// is sending any, and perhaps the mail server's settings were wrong
    /// until now.
    pub async fn retry_mail(&self) -> Result<()> {
        sqlx::query("UPDATE mail_outbox SET next_attempt_at = ?1 WHERE status = 'pending' AND next_attempt_at > ?1")
            .bind(now())
            .execute(&self.db)
            .await?;
        Ok(())
    }

    /// Up to `limit` of the mail that is due, for whoever sends it now. None
    /// if nothing is.
    pub async fn claim_mail(&self, limit: i64) -> Result<Vec<Mail>> {
        loop {
            let now = now();
            let claimed: Vec<Mail> = sqlx::query_as(
                "UPDATE mail_outbox SET next_attempt_at = ?1 + ?3
                 WHERE id IN (SELECT id FROM mail_outbox WHERE status = 'pending' AND next_attempt_at <= ?1
                              ORDER BY priority DESC, next_attempt_at ASC, id ASC LIMIT ?2)
                 RETURNING id, to_addr, subject, body, thread, attempts, expires_at, invitation_id",
            )
            .bind(now)
            .bind(limit)
            .bind(LEASE_SECS)
            .fetch_all(&self.db)
            .await?;
            if claimed.is_empty() {
                return Ok(claimed);
            }
            let ended = self.forget_ended_invitations(&claimed).await?;
            let claimed = claimed.into_iter().filter(|m| !ended.contains(&(m.id,)));
            let (late, mail): (Vec<_>, Vec<_>) = claimed.partition(|m| m.expires_at.is_some_and(|t| t <= now));
            for m in late {
                self.finish_mail(&m, Err("the link in it expired before it could be sent".into()), true).await?;
            }
            if !mail.is_empty() {
                return Ok(mail);
            }
        }
    }

    /// Deletes those of `mail` that are about invitations that were answered
    /// or withdrawn, or that don't work any more. Returns their ids.
    async fn forget_ended_invitations(&self, mail: &[Mail]) -> Result<Vec<(i64,)>> {
        let about: Vec<i64> = mail.iter().filter(|m| m.invitation_id.is_some()).map(|m| m.id).collect();
        if about.is_empty() {
            return Ok(Vec::new());
        }
        Ok(sqlx::query_as(concat!(
            "DELETE FROM mail_outbox WHERE id IN (SELECT value FROM json_each(?1)) AND NOT EXISTS (SELECT 1",
            crate::invitations::working_invitations!(),
            " AND n.declined = 0 AND n.id = mail_outbox.invitation_id) RETURNING id",
        ))
        .bind(serde_json::to_string(&about).map_err(anyhow::Error::from)?)
        .fetch_all(&self.db)
        .await?)
    }

    pub async fn next_mail_due(&self) -> Result<Option<i64>> {
        let (due,): (Option<i64>,) = sqlx::query_as("SELECT MIN(next_attempt_at) FROM mail_outbox WHERE status = 'pending'")
            .fetch_one(&self.db)
            .await?;
        Ok(due)
    }

    /// Records an attempt to send `mail`: `Ok` if the server accepted it.
    /// A permanent failure (e.g. an unknown address) isn't retried.
    pub async fn finish_mail(&self, mail: &Mail, result: std::result::Result<(), String>, permanent: bool) -> Result<()> {
        let retry = RETRY_DELAYS.get(mail.attempts as usize).filter(|_| !permanent).map(|delay| now() + delay);
        let (status, next) = match (&result, retry) {
            (Ok(()), _) => ("sent", 0),
            (Err(_), Some(at)) if mail.expires_at.is_none_or(|t| at < t) => ("pending", at),
            (Err(_), _) => ("failed", 0),
        };
        sqlx::query(
            "UPDATE mail_outbox SET status = ?2, attempts = attempts + 1, next_attempt_at = ?3, error = ?4,
                sent_at = CASE WHEN ?2 = 'sent' THEN ?5 END,
                body = CASE WHEN ?2 != 'pending' THEN '' ELSE body END
             WHERE id = ?1",
        )
        .bind(mail.id)
        .bind(status)
        .bind(next)
        .bind(result.err().map(|e| e.chars().take(MAX_REASON).collect::<String>()))
        .bind(now())
        .execute(&self.db)
        .await?;
        Ok(())
    }

    /// Forgets mail sent or given up on more than a week ago, and expired
    /// email links.
    pub(crate) async fn prune_mail(&self) -> Result<()> {
        self.in_parts(
            "DELETE FROM mail_outbox
             WHERE id IN (SELECT id FROM mail_outbox WHERE status != 'pending' AND created_at < ?1 LIMIT ?2)",
            now() - 7 * 86_400,
        )
        .await?;
        // Not on their first day: they count for how many are sent.
        sqlx::query("DELETE FROM email_tokens WHERE expires_at < ?1 AND created_at < ?2")
            .bind(now())
            .bind(now() - DAY)
            .execute(&self.db)
            .await?;
        Ok(())
    }

    // -- Links by email -----------------------------------------------------

    /// Makes a token for a link to `user`, which works once, or `None` if
    /// they, or others at that mailbox, were sent enough of them. Anybody
    /// can ask for these: by signing up with somebody else's address, or by
    /// knowing an address that has an account.
    async fn email_token(&self, conn: &mut sqlx::SqliteConnection, user: &User, link: Link) -> Result<Option<String>> {
        let current = now();
        let (sent, last): (i64, Option<i64>) = sqlx::query_as(
            "SELECT COUNT(*), MAX(created_at) FROM email_tokens
             WHERE user_id = ?1 AND purpose = ?2 AND created_at > ?3 AND lower(email) = lower(?4)",
        )
        .bind(user.id)
        .bind(link.purpose())
        .bind(current - DAY)
        .bind(&user.email)
        .fetch_one(&mut *conn)
        .await?;
        let apart = if sent < LINKS_AT_FIRST { RESEND_AFTER } else { link.apart() };
        if last.is_some_and(|t| t > current - apart) {
            return Ok(None);
        }
        // Whoever verified their address keeps getting reset links there.
        let mailbox = if user.email_verified || link == Link::Invite { String::new() } else { mailbox(&user.email) };
        if !mailbox.is_empty() {
            let (account, address, all): (i64, i64, i64) = sqlx::query_as(
                "SELECT (SELECT COUNT(*) FROM email_tokens WHERE user_id = ?1 AND created_at > ?3),
                        (SELECT COUNT(*) FROM email_tokens WHERE mailbox = ?2 AND created_at > ?3),
                        (SELECT COUNT(*) FROM email_tokens WHERE mailbox != '' AND created_at > ?4)",
            )
            .bind(user.id)
            .bind(&mailbox)
            .bind(current - DAY)
            .bind(current - HOUR)
            .fetch_one(&mut *conn)
            .await?;
            // Somebody who has been here for a while gets a link even if
            // strangers signed up only to use them all up.
            let times = if sent == 0 && user.created_at < current - WEEK { 2 } else { 1 };
            if account >= times * UNVERIFIED_PER_DAY || address >= times * UNVERIFIED_PER_DAY {
                return Ok(None);
            }
            if all >= times * UNVERIFIED_PER_HOUR {
                if self.count_mail(Counted::LinksRefused, 0) == 1 {
                    tracing::warn!(
                        "{all} links were emailed to addresses that aren't verified in the last hour, the most keel sends: \
                         are strangers signing up in large numbers?"
                    );
                }
                return Ok(None);
            }
        }
        let token = new_token()?;
        sqlx::query(
            "INSERT INTO email_tokens (token_hash, user_id, purpose, email, mailbox, created_at, expires_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        )
        .bind(hash_token(&token))
        .bind(user.id)
        .bind(link.purpose())
        .bind(&user.email)
        .bind(mailbox)
        .bind(current)
        .bind(current + link.ttl())
        .execute(&mut *conn)
        .await?;
        Ok(Some(token))
    }

    /// The user an unexpired token of `purpose` belongs to, if it was sent
    /// to their current address and the account is active.
    async fn token_user(&self, token: &str, purpose: &str) -> Result<Option<User>> {
        let row: Option<(i64, String)> = sqlx::query_as(
            "SELECT user_id, email FROM email_tokens
             WHERE token_hash = ?1 AND purpose = ?2 AND used_at IS NULL AND expires_at > ?3",
        )
        .bind(hash_token(token))
        .bind(purpose)
        .bind(now())
        .fetch_optional(&self.db)
        .await?;
        let Some((user_id, email)) = row else { return Ok(None) };
        Ok(self.user_by_id(user_id).await?.filter(|u| !u.disabled && u.email.eq_ignore_ascii_case(&email)))
    }

    /// Emails a link that verifies the user's address. Returns whether one
    /// was sent (not if mail is off, or enough were sent lately).
    pub async fn send_verification(&self, user: &User) -> Result<bool> {
        if !self.mail_enabled() || user.email_verified || user.is_org() || user.disabled {
            return Ok(false);
        }
        let mut tx = self.write_tx().await?;
        let Some(token) = self.email_token(&mut tx, user, Link::Verify).await? else {
            return Ok(false);
        };
        let site = &self.config.site_name;
        let body = format!(
            "Hi {name},\n\nVerify your email address on {site}:\n\n\
             {base}/email/verify#token={token}\n\n\
             Valid for 7 days, for the account {name}. Ignore this if that isn't yours.\n",
            name = user.username,
            base = self.config.base_url,
        );
        self.insert_mail(&mut *tx, user, &format!("[{site}] Verify your email address"), &body, Link::Verify.about()).await?;
        tx.commit().await?;
        self.mail_wakeup.notify_one();
        Ok(true)
    }

    /// Marks `user`'s address as verified, with the link that was sent
    /// there. They're signed in: somebody may have signed up with an address
    /// that isn't theirs, and its owner's click mustn't make it so.
    pub async fn verify_email(&self, user: &User, token: &str) -> Result<User> {
        let current = now();
        let mut tx = self.write_tx().await?;
        let row: Option<(i64, String)> = sqlx::query_as(
            "SELECT user_id, email FROM email_tokens
             WHERE token_hash = ?1 AND purpose = 'verify' AND used_at IS NULL AND expires_at > ?2",
        )
        .bind(hash_token(token))
        .bind(current)
        .fetch_optional(&mut *tx)
        .await?;
        let Some((user_id, email)) = row else { return invalid(BAD_VERIFY_LINK) };
        if user_id != user.id {
            return invalid(format!("This link is for another account, not for {}. Sign in to that one to use it.", user.username));
        }
        let verified = sqlx::query(
            "UPDATE users SET email_verified_at = COALESCE(email_verified_at, ?2)
             WHERE id = ?1 AND lower(email) = lower(?3) AND disabled_at IS NULL",
        )
        .bind(user_id)
        .bind(current)
        .bind(&email)
        .execute(&mut *tx)
        .await?;
        if verified.rows_affected() == 0 {
            return invalid(BAD_VERIFY_LINK);
        }
        Self::use_email_token(&mut tx, token).await?;
        tx.commit().await?;
        self.user_by_id(user_id).await?.ok_or(Error::NotFound)
    }

    /// Ends a link, which is kept for a while as it counts for how many are
    /// sent.
    async fn use_email_token(conn: &mut sqlx::SqliteConnection, token: &str) -> Result<()> {
        sqlx::query("UPDATE email_tokens SET used_at = ?2 WHERE token_hash = ?1")
            .bind(hash_token(token))
            .bind(now())
            .execute(conn)
            .await?;
        Ok(())
    }

    /// Emails a password reset link to the account with this address, if
    /// there is one. Says nothing about whether there is, so this can't be
    /// used to find out who has an account.
    pub async fn request_password_reset(&self, email: &str) -> Result<()> {
        if !self.mail_enabled() {
            return invalid("Password resets need email, which isn't set up on this server. Ask an administrator.");
        }
        let user: Option<User> = sqlx::query_as(concat!(
            "SELECT ",
            user_columns!(),
            " FROM users WHERE kind = 'user' AND disabled_at IS NULL AND email = ?1"
        ))
        .bind(email.trim())
        .fetch_optional(&self.db)
        .await?;
        let Some(user) = user else { return Ok(()) };
        let mut tx = self.write_tx().await?;
        let Some(token) = self.email_token(&mut tx, &user, Link::Reset).await? else {
            return Ok(());
        };
        let site = &self.config.site_name;
        let body = format!(
            "Hi {name},\n\nReset your password on {site} (valid for 1 hour):\n\n\
             {base}/password/reset#token={token}\n\n\
             Ignore this if you didn't request a reset.\n",
            name = user.username,
            base = self.config.base_url,
        );
        self.insert_mail(&mut *tx, &user, &format!("[{site}] Reset your password"), &body, Link::Reset.about()).await?;
        tx.commit().await?;
        self.mail_wakeup.notify_one();
        Ok(())
    }

    /// Creates an account for someone else and emails them a link to choose
    /// their password (works for a week), so the administrator never knows
    /// it. The account gets a long random password in the meantime. The
    /// link, not a password, goes in the email: a password would stay in
    /// their mailbox, and in the outbox here until it's pruned.
    pub async fn invite_user(&self, inviter: &User, username: &str, email: &str) -> Result<User> {
        if !self.mail_enabled() {
            return invalid("Invitations are sent by email, which isn't set up on this server (--smtp-url).");
        }
        let new = self.new_account(username, email, &new_token()?).await?;
        // The account and its link, or neither: without one, nobody could
        // use the other.
        let mut tx = self.write_tx().await?;
        let user = self.insert_user_in(&mut tx, &new, true).await?;
        let token = self
            .email_token(&mut tx, &user, Link::Invite)
            .await?
            .ok_or_else(|| Error::Invalid("The invitation couldn't be made; try again in a minute.".into()))?;
        let site = &self.config.site_name;
        let body = format!(
            "Hi {name},\n\n{inviter} made you an account on {site} (username: {name}).\n\
             Set your password within 7 days:\n\n\
             {base}/password/reset#token={token}\n",
            name = user.username,
            inviter = inviter.username,
            base = self.config.base_url,
        );
        self.insert_mail(&mut *tx, &user, &format!("[{site}] You're invited"), &body, Link::Invite.about()).await?;
        tx.commit().await?;
        self.mail_wakeup.notify_one();
        Ok(user)
    }

    /// Whether a reset link is still good (to show the form).
    pub async fn reset_token_valid(&self, token: &str) -> Result<bool> {
        Ok(self.token_user(token, "reset").await?.is_some())
    }

    /// Sets a new password with a reset link and signs out all sessions.
    /// Returns the user (who also proved they receive mail there), and
    /// whether everything else that gave access to the account was removed.
    ///
    /// It is if nobody had shown before that the address is theirs: then it
    /// may be a stranger who signed up with it, added a key or an access
    /// token, and waited for its owner to come and take the account over.
    /// Otherwise they'd be the owner's own. So they are on an
    /// administrator's account, which no stranger can make. And if somebody
    /// with two-factor authentication changed a verified address, the link
    /// may have gone to a mistyped one: whoever reads that can't sign in
    /// without a code, nor undo anything.
    pub async fn reset_password(&self, token: &str, new: &str) -> Result<(User, bool)> {
        validate_password(new)?;
        if self.token_user(token, "reset").await?.is_none() {
            return invalid(BAD_RESET_LINK);
        }
        let hash = hash_password(new.to_owned()).await?;
        let current = now();
        let mut tx = self.write_tx().await?;
        let row: Option<(i64, bool, bool)> = sqlx::query_as(
            "SELECT u.id, u.email_verified_at IS NOT NULL,
                u.email_verified_at IS NOT NULL OR u.is_admin OR (u.had_verified_email AND u.totp_secret IS NOT NULL)
             FROM email_tokens t JOIN users u ON u.id = t.user_id
             WHERE t.token_hash = ?1 AND t.purpose = 'reset' AND t.used_at IS NULL AND t.expires_at > ?2
               AND lower(u.email) = lower(t.email) AND u.disabled_at IS NULL",
        )
        .bind(hash_token(token))
        .bind(current)
        .fetch_optional(&mut *tx)
        .await?;
        let Some((user_id, verified, owners)) = row else { return invalid(BAD_RESET_LINK) };
        sqlx::query("UPDATE users SET password_hash = ?2, email_verified_at = COALESCE(email_verified_at, ?3) WHERE id = ?1")
            .bind(user_id)
            .bind(hash)
            .bind(current)
            .execute(&mut *tx)
            .await?;
        let mut removed = 0;
        if !owners {
            removed += Self::remove_other_access_in(&mut tx, user_id).await?;
            for sql in [
                "UPDATE users SET totp_secret = NULL, totp_pending = NULL, totp_last_step = 0
                 WHERE id = ?1 AND (totp_secret IS NOT NULL OR totp_pending IS NOT NULL)",
                "DELETE FROM recovery_codes WHERE user_id = ?1",
            ] {
                removed += sqlx::query(sql).bind(user_id).execute(&mut *tx).await?.rows_affected();
            }
        }
        // This link too.
        Self::end_sign_ins(&mut tx, user_id).await?;
        tx.commit().await?;
        self.forget_login_failures(user_id);
        let user = self.user_by_id(user_id).await?.ok_or(Error::NotFound)?;
        if verified {
            self.tell_of_new_password(&user).await;
        }
        Ok((user, removed > 0))
    }

    pub(crate) async fn tell_of_new_password(&self, user: &User) {
        let what = format!("The password of your account on {} was just changed.", self.config.site_name);
        let otherwise = "choose another one with a link by email, and then remove the keys, access tokens and connected sign-ins that aren't yours";
        self.tell_owner(user, "Your password was changed", &what, otherwise, "/password/forgot").await;
    }

    pub async fn set_email_notifications(&self, user_id: i64, setting: &str) -> Result<()> {
        if !["all", "participating", "off"].contains(&setting) {
            return invalid("Unknown setting.");
        }
        sqlx::query("UPDATE users SET email_notifications = ?2 WHERE id = ?1")
            .bind(user_id)
            .bind(setting)
            .execute(&self.db)
            .await?;
        Ok(())
    }

    // -- Notification emails ----------------------------------------------

    /// Counts another email to `to` because of what `by` did. If there's
    /// room for it, returns how it ends: with a line that says so, if it's
    /// the last one for now.
    ///
    /// Signing up is free, and so are comments that mention others: what
    /// comes of them must neither fill their mailboxes nor have mail servers
    /// take this one for a spammer's.
    fn room_for_mail(&self, to: &User, by: Option<&User>) -> Option<String> {
        if let Some(by) = by {
            let caused = self.count_mail(Counted::CausedBy, by.id);
            if caused == CAUSED_PER_HOUR + 1 {
                tracing::warn!("{} caused {CAUSED_PER_HOUR} notification emails; no more are sent for an hour", by.username);
            }
            if caused > CAUSED_PER_HOUR {
                return None;
            }
        }
        match self.count_mail(Counted::NotifiedOf, to.id) {
            ..NOTIFIED_PER_HOUR => Some(String::new()),
            NOTIFIED_PER_HOUR => Some(format!(
                "There were many in the last hour. What else comes is only in your inbox for now: {}/notifications\n",
                self.config.base_url
            )),
            _ => None,
        }
    }

    /// Emails `to` the invitation `id` to `place` (`acme` or `ada/tool`)
    /// that `by` just made, under the rules for notifications.
    pub(crate) async fn email_invitation(
        &self,
        conn: &mut sqlx::SqliteConnection,
        id: i64,
        place: &str,
        role: &str,
        by: &User,
        to: &User,
    ) -> Result<()> {
        if !self.mail_enabled() || !to.email_verified || to.disabled || to.email_notifications == "off" {
            return Ok(());
        }
        let Some(last) = self.room_for_mail(to, Some(by)) else { return Ok(()) };
        let (site, base) = (&self.config.site_name, &self.config.base_url);
        let (as_what, with) = crate::invited_to(role);
        let body = format!(
            "{by} invited you {as_what} {place}{with}.\n\n\
             To accept or decline, within 30 days:\n{base}/notifications\n\n-- \n\
             You're receiving this because {by} entered your username.\n\
             Change your email settings: {base}/settings/notifications\n{last}",
            by = by.username,
        );
        let subject = format!("[{site}] {} invited you to {place}", by.username);
        self.insert_mail(conn, to, &subject, &body, About::Invitation { id, inviter_id: by.id }).await
    }

    /// Emails a notification to `user`, if they want it.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn email_notification(
        &self,
        user: &User,
        repo: &Repo,
        issue: &Issue,
        reason: &str,
        actor: Option<&User>,
        activity: &str,
        text: &str,
    ) -> Result<()> {
        let wanted = match user.email_notifications.as_str() {
            "all" => true,
            "participating" => reason != "watching",
            _ => false,
        };
        if !wanted || !user.email_verified || !self.mail_enabled() {
            return Ok(());
        }
        let Some(last) = self.room_for_mail(user, actor) else { return Ok(()) };
        let full = format!("{}/{}", repo.owner, repo.name);
        let kind = if issue.is_pull { "pull" } else { "issues" };
        let url = format!("{}/{full}/{kind}/{}", self.config.base_url, issue.number);
        let what = if issue.is_pull { "pull request" } else { "issue" };
        let mut quote: String = text.trim().chars().take(MAX_QUOTE).collect();
        if text.trim().chars().count() > MAX_QUOTE {
            quote.push_str("\n[…]");
        }
        // What was deleted has no page any more.
        let (view, unsubscribe) = if activity == "deleted" {
            (String::new(), "You can".into())
        } else {
            (format!("View it: {url}\n"), format!("Unsubscribe from this {what} on its page,\nor"))
        };
        let body = format!(
            "{happened}: {title}\n{quote}\n\n-- \n{view}\
             You're receiving this because {why}. {unsubscribe} change your email settings: {base}/settings/notifications\n{last}",
            happened = what_happened(actor.map(|a| a.username.as_str()), activity, &format!("{what} #{} in {full}", issue.number)),
            title = issue.title,
            quote = if quote.is_empty() { String::new() } else { format!("\n{quote}") },
            why = reason_phrase(reason, &full),
            base = self.config.base_url,
        );
        let subject = format!("[{full}] {} (#{})", issue.title, issue.number);
        let thread = format!("<{full}/{kind}/{}@{}>", issue.number, self.mail_domain());
        let about = About::Notification { repo_id: repo.id, actor_id: actor.map(|a| a.id), thread: &thread };
        self.insert_mail(&self.db, user, &subject, &body, about).await?;
        self.mail_wakeup.notify_one();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Access, Config, MailConfig, OrgRole, Place};

    async fn mail_core() -> (Core, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let config = Config {
            data_dir: dir.path().to_owned(),
            mail: Some(MailConfig { smtp_url: "smtp://localhost:25".into(), from: "keel <git@example.com>".into() }),
            oidc: Some(crate::OidcConfig {
                issuer: "id".into(),
                client_id: String::new(),
                client_secret: String::new(),
                name: "single sign-on".into(),
                allow_signup: false,
                link_by_email: false,
            }),
            ..Config::default()
        };
        (Core::open(config).await.unwrap(), dir)
    }

    fn token_in(body: &str) -> String {
        body.split("token=").nth(1).unwrap().split_whitespace().next().unwrap().to_owned()
    }

    /// Accounts with verified addresses (the first is the site administrator).
    async fn verified<const N: usize>(core: &Core, names: [&str; N]) -> [User; N] {
        let mut out = Vec::new();
        for name in names {
            let user = core.register(name, &format!("{name}@example.com"), "password1").await.unwrap();
            sqlx::query("UPDATE users SET email_verified_at = 1 WHERE id = ?1").bind(user.id).execute(&core.db).await.unwrap();
            out.push(core.user_by_id(user.id).await.unwrap().unwrap());
        }
        let Ok(users) = out.try_into() else { unreachable!() };
        users
    }

    /// Notification mail waiting to be sent, as `recipient:repository`.
    async fn pending(core: &Core) -> Vec<String> {
        let rows: Vec<(String,)> = sqlx::query_as(
            "SELECT u.username || ':' || r.name FROM mail_outbox m
             JOIN users u ON u.id = m.user_id JOIN repositories r ON r.id = m.repo_id
             WHERE m.status = 'pending' AND m.priority = 0 ORDER BY 1",
        )
        .fetch_all(&core.db)
        .await
        .unwrap();
        rows.into_iter().map(|(s,)| s).collect()
    }

    #[tokio::test]
    async fn verification_and_reset() {
        let (core, _dir) = mail_core().await;
        let ada = core.register("ada", "ada@example.com", "password1").await.unwrap();
        assert!(!ada.email_verified);
        assert!(core.send_verification(&ada).await.unwrap());
        assert!(!core.send_verification(&ada).await.unwrap(), "not again right away");
        let mail = core.claim_mail(10).await.unwrap();
        assert_eq!(mail.len(), 1);
        assert_eq!(mail[0].to_addr, "ada@example.com");
        let token = token_in(&mail[0].body);
        core.finish_mail(&mail[0], Ok(()), false).await.unwrap();
        // Only signed in to the account it's for: Bob mustn't make an address
        // of his somebody else's.
        let bob = core.register("bob", "bob@example.com", "password1").await.unwrap();
        assert!(core.verify_email(&bob, &token).await.unwrap_err().to_string().contains("for another account"));
        assert!(core.verify_email(&ada, "nonsense").await.is_err());
        assert!(core.verify_email(&ada, &token).await.unwrap().email_verified);
        assert!(core.verify_email(&ada, &token).await.is_err(), "single use");

        // Changing the address needs verifying again. The owner hears of it
        // at the old one.
        core.set_email(&ada, "lovelace@example.com").await.unwrap();
        assert!(!core.user_by_id(ada.id).await.unwrap().unwrap().email_verified);
        let mail = core.claim_mail(10).await.unwrap();
        assert_eq!((mail.len(), mail[0].to_addr.as_str()), (1, "ada@example.com"));
        assert!(mail[0].body.contains("changed to lovelace@example.com"), "{}", mail[0].body);
        core.finish_mail(&mail[0], Ok(()), false).await.unwrap();

        // Resets: nothing is revealed about unknown addresses.
        core.request_password_reset("nobody@example.com").await.unwrap();
        core.request_password_reset("lovelace@example.com").await.unwrap();
        let mail = core.claim_mail(10).await.unwrap();
        assert_eq!(mail.len(), 1);
        let token = token_in(&mail[0].body);
        let session = core.create_session(&ada, None).await.unwrap();
        assert!(core.reset_token_valid(&token).await.unwrap());
        assert!(core.reset_password(&token, "short").await.is_err());
        let (user, removed) = core.reset_password(&token, "a new password").await.unwrap();
        assert!(user.email_verified, "the reset proved the address");
        assert!(!removed, "there was nothing to remove");
        assert!(core.session_user(&session).await.unwrap().is_none(), "signed out");
        assert!(core.authenticate("ada", "a new password").await.unwrap().is_some());
        assert!(!core.reset_token_valid(&token).await.unwrap());

        // Retries, then giving up.
        let m = mail[0].clone();
        core.finish_mail(&m, Err("421 try later".into()), false).await.unwrap();
        assert!(core.next_mail_due().await.unwrap().unwrap() > now());
        core.finish_mail(&m, Err("550 no such user".into()), true).await.unwrap();
        assert_eq!(core.next_mail_due().await.unwrap(), None);

        // Changing the password ends reset links sent before it, but they
        // still count for how many are sent.
        core.request_password_reset("lovelace@example.com").await.unwrap();
        assert!(core.claim_mail(10).await.unwrap().is_empty(), "not again right away");
        an_hour_passes(&core).await;
        core.request_password_reset("lovelace@example.com").await.unwrap();
        let earlier = token_in(&core.claim_mail(10).await.unwrap()[0].body);
        assert!(core.reset_token_valid(&earlier).await.unwrap());
        core.set_password(user.id, "another password").await.unwrap();
        assert!(!core.reset_token_valid(&earlier).await.unwrap());
        assert!(core.reset_password(&earlier, "one more password").await.is_err());
        let mail = core.claim_mail(10).await.unwrap();
        assert_eq!(mail.len(), 1);
        assert!(mail[0].subject.contains("Your password was changed"), "{}", mail[0].subject);
        core.request_password_reset("lovelace@example.com").await.unwrap();
        assert!(core.claim_mail(10).await.unwrap().is_empty(), "the one that doesn't work any more counts");
    }

    /// Makes the links sent an hour older.
    async fn an_hour_passes(core: &Core) {
        sqlx::query("UPDATE email_tokens SET created_at = created_at - 3601").execute(&core.db).await.unwrap();
    }

    /// How many links are waiting to be sent, which this takes.
    async fn links(core: &Core) -> usize {
        core.claim_mail(1000).await.unwrap().iter().filter(|m| m.body.contains("#token=")).count()
    }

    #[tokio::test]
    async fn links_to_one_address() {
        let (core, _dir) = mail_core().await;
        let ada = core.register("ada", "ada@example.com", "password1").await.unwrap();
        let a_minute = || async {
            sqlx::query("UPDATE email_tokens SET created_at = created_at - 61").execute(&core.db).await.unwrap();
        };
        // A few verification links a minute apart, and then one a day: they
        // work for a week.
        for _ in 0..3 {
            assert!(core.send_verification(&ada).await.unwrap());
            assert!(!core.send_verification(&ada).await.unwrap());
            a_minute().await;
        }
        for _ in 0..20 {
            assert!(!core.send_verification(&ada).await.unwrap());
            an_hour_passes(&core).await;
        }
        for _ in 0..4 {
            an_hour_passes(&core).await;
        }
        assert!(core.send_verification(&ada).await.unwrap());
        assert_eq!(links(&core).await, 4);

        // An address that was entered instead of a mistyped one gets its
        // link at once...
        core.set_email(&ada, "lovelace@example.com").await.unwrap();
        let ada = core.user_by_id(ada.id).await.unwrap().unwrap();
        assert!(core.send_verification(&ada).await.unwrap());
        // ...but not endlessly, whatever the addresses are.
        let mut sent = 0;
        for n in 0..30 {
            core.set_email(&ada, &format!("ada{n}@example.com")).await.unwrap();
            let ada = core.user_by_id(ada.id).await.unwrap().unwrap();
            sent += i64::from(core.send_verification(&ada).await.unwrap());
        }
        assert_eq!(sent, UNVERIFIED_PER_DAY - 2);

        // Somebody who verified their address always gets a link that works,
        // once an hour, whoever asks for them.
        let [bob] = verified(&core, ["bob"]).await;
        links(&core).await;
        for n in 0..40 {
            core.request_password_reset(&bob.email).await.unwrap();
            assert_eq!(links(&core).await, 1, "the {n}th hour");
            core.request_password_reset(&bob.email).await.unwrap();
            a_minute().await;
            core.request_password_reset(&bob.email).await.unwrap();
            // While there are few of them, a minute later.
            assert_eq!(links(&core).await, usize::from(n == 0));
            an_hour_passes(&core).await;
        }
    }

    #[tokio::test]
    async fn links_to_strangers() {
        let (core, _dir) = mail_core().await;
        let [_, bob] = verified(&core, ["ada", "bob"]).await;
        // Somebody signs up with one mailbox again and again.
        let mut sent = 0;
        for n in 0..15 {
            let user = core.register(&format!("s{n}"), &format!("Victim+{n}@example.com"), "password1").await.unwrap();
            sent += i64::from(core.send_verification(&user).await.unwrap());
            core.request_password_reset(&user.email).await.unwrap();
        }
        assert_eq!(links(&core).await as i64, UNVERIFIED_PER_DAY);
        assert_eq!(sent, UNVERIFIED_PER_DAY / 2);
        // A site can't be made to mail hundreds of strangers either.
        sqlx::query(
            "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < ?2)
             INSERT INTO email_tokens (token_hash, user_id, purpose, email, mailbox, created_at, expires_at)
             SELECT CAST(i AS BLOB), 1, 'verify', 'x' || i, 'x' || i, ?1, ?1 + 999999 FROM n",
        )
        .bind(now())
        .bind(UNVERIFIED_PER_HOUR - UNVERIFIED_PER_DAY)
        .execute(&core.db)
        .await
        .unwrap();
        let eve = core.register("eve", "eve@example.com", "password1").await.unwrap();
        assert!(!core.send_verification(&eve).await.unwrap());
        // Its own people get theirs, and so do those who are invited.
        core.request_password_reset(&bob.email).await.unwrap();
        core.invite_user(&bob, "sam", "sam@example.com").await.unwrap();
        assert_eq!(links(&core).await, 2);
        an_hour_passes(&core).await;
        assert!(core.send_verification(&eve).await.unwrap());

        // Pruning keeps those that count.
        let count = async || sqlx::query_as::<_, (i64,)>("SELECT COUNT(*) FROM email_tokens").fetch_one(&core.db).await.unwrap().0;
        let before = count().await;
        sqlx::query("UPDATE email_tokens SET expires_at = 1").execute(&core.db).await.unwrap();
        core.prune_mail().await.unwrap();
        assert_eq!(count().await, before);
        sqlx::query("UPDATE email_tokens SET created_at = created_at - 90000").execute(&core.db).await.unwrap();
        core.prune_mail().await.unwrap();
        assert_eq!(count().await, 0);
    }

    #[test]
    fn mailboxes() {
        for same in ["ada@example.com", "Ada@Example.com", "ada+keel@example.com", "a.da+x+y@example.com"] {
            assert_eq!(mailbox(same), "ada@example.com");
        }
        assert_eq!(mailbox("ada@mail.example.com"), "ada@mail.example.com");
    }

    #[tokio::test]
    async fn accounts_made_with_someone_elses_address() {
        let (core, _dir) = mail_core().await;
        core.register("sysop", "sysop@example.com", "password1").await.unwrap();
        let key = |last: &str| format!("ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAICfostx/oKp+O+xjcX255z9zQFvnoQ+vdTuFIYxBV8{last}");
        let access = async |user: &User| -> (usize, usize, usize, bool) {
            let user = core.user_by_id(user.id).await.unwrap().unwrap();
            let keys = core.ssh_keys(user.id).await.unwrap().len();
            (core.tokens(user.id).await.unwrap().len(), keys, core.identities(user.id).await.unwrap().len(), user.totp_enabled)
        };
        let claims = |subject: &str| crate::Claims { issuer: "id".into(), subject: subject.into(), ..Default::default() };
        let give = async |user: &User, last: &str| {
            core.create_token(user.id, "ci", true, false, false, None).await.unwrap();
            core.add_ssh_key(user.id, "laptop", &key(last)).await.unwrap();
            core.link_identity(user, &claims(last)).await.unwrap();
            sqlx::query("UPDATE users SET totp_secret = 'x' WHERE id = ?1").bind(user.id).execute(&core.db).await.unwrap();
        };
        let reset = async |user: &User| {
            core.request_password_reset(&user.email).await.unwrap();
            let mail = core.claim_mail(100).await.unwrap();
            let token = token_in(&mail.iter().find(|m| m.body.contains("/password/reset#")).unwrap().body);
            core.reset_password(&token, "a new password").await.unwrap()
        };
        // Whoever got the mail has the account now, and only they: a
        // stranger may have made it and waited for them.
        let ada = core.register("ada", "ada@example.com", "password1").await.unwrap();
        give(&ada, "7f").await;
        assert_eq!(access(&ada).await, (1, 1, 1, true));
        assert!(core.claim_mail(100).await.unwrap().is_empty(), "nothing goes to an address that may be somebody else's");
        let (user, removed) = reset(&ada).await;
        assert!(removed && user.email_verified && !user.totp_enabled);
        assert_eq!(access(&ada).await, (0, 0, 0, false));
        assert!(core.claim_mail(100).await.unwrap().is_empty());

        // What somebody added to an account that's surely theirs stays, but
        // they hear of all of it.
        let [bob] = verified(&core, ["bob"]).await;
        give(&bob, "7f").await;
        let mail: Vec<String> = core.claim_mail(100).await.unwrap().into_iter().map(|m| m.subject).collect();
        assert_eq!(mail.len(), 3, "{mail:?}");
        for what in ["An access token was created", "An SSH key was added", "single sign-on was connected"] {
            assert!(mail.iter().any(|m| m.contains(what)), "{mail:?}");
        }
        let (user, removed) = reset(&bob).await;
        assert!(!removed && user.totp_enabled);
        assert_eq!(access(&bob).await, (1, 1, 1, true));
        core.disable_totp(bob.id).await.unwrap();
        core.disable_totp(bob.id).await.unwrap();
        let mail: Vec<String> = core.claim_mail(100).await.unwrap().into_iter().map(|m| m.subject).collect();
        assert!(matches!(&mail[..], [a, b] if a.contains("password was changed") && b.contains("Two-factor")), "{mail:?}");
        // They can remove what they don't know.
        core.create_token(ada.id, "hers", false, false, false, None).await.unwrap();
        assert_eq!(core.other_access(bob.id).await.unwrap(), crate::OtherAccess { tokens: 1, ssh_keys: 1, gpg_keys: 0, sign_ins: 1 });
        core.remove_other_access(bob.id).await.unwrap();
        assert_eq!(access(&bob).await, (0, 0, 0, false));
        assert_eq!(core.other_access(bob.id).await.unwrap(), crate::OtherAccess::default());
        assert_eq!(core.other_access(ada.id).await.unwrap(), crate::OtherAccess { tokens: 1, ..Default::default() });
        // Without a password, they couldn't sign in any more.
        core.link_identity(&bob, &claims("7f")).await.unwrap();
        sqlx::query("UPDATE users SET password_hash = '' WHERE id = ?1").bind(bob.id).execute(&core.db).await.unwrap();
        core.remove_other_access(bob.id).await.unwrap();
        assert_eq!(access(&bob).await, (0, 0, 1, false));
        core.claim_mail(100).await.unwrap();
        core.add_ssh_key(bob.id, "laptop", &key("7f")).await.unwrap();
        // Not all day, if somebody adds and removes them over and over.
        for _ in 0..2 * WARNED_PER_HOUR {
            let id = core.ssh_keys(bob.id).await.unwrap()[0].id;
            core.delete_ssh_key(bob.id, id).await.unwrap();
            core.add_ssh_key(bob.id, "laptop", &key("7f")).await.unwrap();
        }
        assert!(core.claim_mail(100).await.unwrap().len() < WARNED_PER_HOUR as usize);
    }

    /// Accounts whose address isn't verified, but that no stranger can have
    /// made for its owner.
    #[tokio::test]
    async fn resets_at_addresses_that_were_changed() {
        let (core, _dir) = mail_core().await;
        // The administrator may be from before keel could send mail.
        let sysop = core.register("sysop", "sysop@example.com", "password1").await.unwrap();
        let [ada, bob] = verified(&core, ["ada", "bob"]).await;
        let eve = core.register("eve", "eve@example.com", "password1").await.unwrap();
        for user in [&ada, &bob, &eve] {
            core.set_email(user, &format!("{}@example.org", user.username)).await.unwrap();
            // Only once more; that one hadn't been verified.
            core.set_email(user, &format!("{}@example.net", user.username)).await.unwrap();
        }
        for user in [&sysop, &ada, &bob, &eve] {
            core.create_token(user.id, "ci", true, false, false, None).await.unwrap();
            if user.id != bob.id {
                sqlx::query("UPDATE users SET totp_secret = 'x' WHERE id = ?1").bind(user.id).execute(&core.db).await.unwrap();
            }
        }
        // Whoever reads what goes to Ada's new address still needs a code.
        // Bob's account could be a stranger's who had shown an address of
        // their own before, as he has none; and Eve's all the more.
        for (user, theirs) in [(&sysop, true), (&ada, true), (&bob, false), (&eve, false)] {
            let user = core.user_by_id(user.id).await.unwrap().unwrap();
            assert!(!user.email_verified);
            core.claim_mail(100).await.unwrap();
            core.request_password_reset(&user.email).await.unwrap();
            let token = token_in(&core.claim_mail(100).await.unwrap()[0].body);
            let (after, removed) = core.reset_password(&token, "a new password").await.unwrap();
            assert_eq!((removed, after.totp_enabled), (!theirs, theirs), "{}", user.username);
            assert_eq!(core.tokens(user.id).await.unwrap().is_empty(), !theirs, "{}", user.username);
            assert!(after.email_verified);
        }
    }

    /// Strangers can't use up all the links of somebody who has been here
    /// for longer.
    #[tokio::test]
    async fn links_that_strangers_leave() {
        let (core, _dir) = mail_core().await;
        core.register("sysop", "sysop@example.com", "password1").await.unwrap();
        let ada = core.register("ada", "ada@example.com", "password1").await.unwrap();
        links(&core).await;
        let mut strangers = Vec::new();
        for n in 0..3 * UNVERIFIED_PER_DAY {
            strangers.push(core.register(&format!("s{n}"), &format!("ada+{n}@example.com"), "password1").await.unwrap());
        }
        let ask = async |user: &User| {
            core.request_password_reset(&user.email).await.unwrap();
            links(&core).await as i64
        };
        let ask_all = async || {
            let mut sent = 0;
            for user in &strangers {
                sent += ask(user).await;
            }
            sent
        };
        assert_eq!((ask_all().await, ask(&ada).await), (UNVERIFIED_PER_DAY, 0), "she's as new as they are");
        sqlx::query("UPDATE users SET created_at = created_at - ?1 WHERE id = ?2").bind(WEEK + 1).bind(ada.id).execute(&core.db).await.unwrap();
        assert_eq!((ask(&ada).await, ask(&ada).await), (1, 0));
        // Those who waited get no more than twice as many, all together.
        sqlx::query("UPDATE users SET created_at = created_at - ?1").bind(WEEK + 1).execute(&core.db).await.unwrap();
        assert_eq!(ask_all().await, UNVERIFIED_PER_DAY - 1);
        // The same goes for what all addresses get.
        sqlx::query("DELETE FROM email_tokens").execute(&core.db).await.unwrap();
        sqlx::query(
            "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < ?2)
             INSERT INTO email_tokens (token_hash, user_id, purpose, email, mailbox, created_at, expires_at)
             SELECT CAST(i AS BLOB), 1, 'verify', 'x' || i, 'x' || i, ?1, ?1 + 999999 FROM n",
        )
        .bind(now())
        .bind(UNVERIFIED_PER_HOUR)
        .execute(&core.db)
        .await
        .unwrap();
        let new = core.register("sam", "sam@example.com", "password1").await.unwrap();
        assert_eq!((ask(&new).await, ask(&ada).await), (0, 1));
    }

    /// Commits made here for somebody who didn't show that the address of
    /// their account is theirs, or who doesn't want it seen.
    #[tokio::test]
    async fn commits_without_a_verified_address() {
        let (core, _dir) = mail_core().await;
        core.register("ada", "ada@example.com", "password1").await.unwrap();
        let user = async || core.user_by_name("ada").await.unwrap().unwrap();
        assert!(!user().await.show_email, "nobody's address is published unasked");
        let repo = core.create_repo(&user().await, "x", "", false).await.unwrap();
        let commit = async |user: &User, text: &str| {
            let file = crate::FileWrite { path: "a".into(), content: Some(text.into()), from: None, new: false };
            let edit = crate::FileEdit { branch: "main".into(), base: None, new_branch: None, message: "Change".into(), files: vec![file] };
            core.commit_file_edit(&repo, user, edit).await.unwrap().1
        };
        sqlx::query("UPDATE users SET email_verified_at = 1").execute(&core.db).await.unwrap();
        let hidden = commit(&user().await, "0").await;
        core.set_show_email(user().await.id, true).await.unwrap();
        sqlx::query("UPDATE users SET email_verified_at = NULL").execute(&core.db).await.unwrap();
        let first = commit(&user().await, "1").await;
        sqlx::query("UPDATE users SET email_verified_at = 1").execute(&core.db).await.unwrap();
        let ada = user().await;
        let second = commit(&ada, "2").await;
        let g = keel_git::GitRepo::open(&core.repo_path(&repo)).unwrap();
        let made_up = core.given_email(&ada);
        assert_eq!(made_up, format!("{}+ada@users.noreply.localhost", ada.id));
        for (id, email) in [(hidden, made_up.as_str()), (first, made_up.as_str()), (second, "ada@example.com")] {
            let c = g.commit_summary(id).unwrap();
            assert_eq!((c.author.name.as_str(), c.author.email.as_str()), ("ada", email));
            assert_eq!(core.commit_authors(&[email]).await.unwrap()[email], "ada");
        }
        // Both are surely ada's, also once the address changed.
        core.set_email(&ada, "lovelace@example.com").await.unwrap();
        let found = core.verify_commits(repo.id, vec![first, second]).await.unwrap();
        for id in [first, second] {
            let by = found[&id].by.as_ref().unwrap();
            assert!(found[&id].verified && by.name == "ada", "{:?}", found[&id]);
        }
        assert!(found[&first].by.as_ref().unwrap().account);
        assert!(core.commit_authors(&["ada@example.com", "lovelace@example.com"]).await.unwrap().is_empty(), "nobody showed that they're theirs");
    }

    #[tokio::test]
    async fn invitations() {
        let (plain, _d) = Core::for_tests().await;
        let ada = plain.register("ada", "ada@example.com", "password1").await.unwrap();
        assert!(plain.invite_user(&ada, "bob", "bob@example.com").await.is_err(), "needs email");

        let (core, _dir) = mail_core().await;
        let ada = core.register("ada", "ada@example.com", "password1").await.unwrap();
        let bob = core.invite_user(&ada, "bob", "bob@example.com").await.unwrap();
        assert!(!bob.is_admin && !bob.email_verified);
        assert!(core.invite_user(&ada, "bob", "other@example.com").await.is_err(), "name taken");
        let mail = core.claim_mail(10).await.unwrap();
        assert_eq!(mail.len(), 1);
        assert_eq!(mail[0].to_addr, "bob@example.com");
        assert!(mail[0].body.contains("ada made you an account") && mail[0].body.contains("/password/reset#token="));
        let token = token_in(&mail[0].body);
        let (bob, _) = core.reset_password(&token, "bobs own password").await.unwrap();
        assert!(bob.email_verified, "choosing the password proved the address");
        assert!(core.authenticate("bob", "bobs own password").await.unwrap().is_some());
    }

    #[tokio::test]
    async fn invited_by_mail() {
        let (core, _dir) = mail_core().await;
        let [root, ada, bob, eve] = verified(&core, ["sysop", "ada", "bob", "eve"]).await;
        let acme = core.create_org(&ada, "acme").await.unwrap();
        let team = core.create_org(&ada, "team").await.unwrap();
        let tool = core.create_repo(&ada, "tool", "", true).await.unwrap();
        // What the mail server gets now.
        let sent = async || {
            let mail = core.claim_mail(1000).await.unwrap();
            for m in &mail {
                core.finish_mail(m, Ok(()), false).await.unwrap();
            }
            mail
        };
        let theirs = async |user: &User| core.invitations_of(user.id, true, 0, 1).await.unwrap()[0].id;
        // Whether whoever sends it was told since the last time.
        let told = async || tokio::time::timeout(std::time::Duration::ZERO, core.mail_wakeup().notified()).await.is_ok();
        told().await;
        core.add_collaborator(&tool, &ada, "bob", Access::Write).await.unwrap();
        assert!(told().await);
        // Strangers' invitations don't hold up what people wait for.
        core.request_password_reset("bob@example.com").await.unwrap();
        let first = core.claim_mail(1).await.unwrap().remove(0);
        assert!(first.body.contains("/reset#token="), "{}", first.body);
        core.finish_mail(&first, Ok(()), false).await.unwrap();
        let mail = sent().await;
        assert_eq!((mail.len(), mail[0].to_addr.as_str(), mail[0].thread.as_ref()), (1, "bob@example.com", None));
        assert_eq!(mail[0].subject, "[keel] ada invited you to ada/tool");
        assert!(mail[0].body.starts_with("ada invited you to ada/tool with write access.\n\nTo accept or decline, within 30 days:\n"), "{}", mail[0].body);

        // Once, however often they're invited there.
        let id = theirs(&bob).await;
        core.withdraw_invitation(Place::Repo(tool.id), id).await.unwrap();
        core.add_collaborator(&tool, &ada, "bob", Access::Admin).await.unwrap();
        core.decline_invitation(bob.id, id).await.unwrap();
        core.add_collaborator(&tool, &ada, "bob", Access::Read).await.unwrap();
        assert!(sent().await.is_empty());

        // Not if it ended before it was sent, which isn't a failure.
        told().await;
        core.add_org_member(&acme, &ada, "bob", OrgRole::Member).await.unwrap();
        assert!(told().await);
        core.withdraw_invitation(Place::Org(acme.id), theirs(&bob).await).await.unwrap();
        core.add_org_member(&acme, &ada, "eve", OrgRole::Member).await.unwrap();
        core.decline_invitation(eve.id, theirs(&eve).await).await.unwrap();
        core.add_org_member(&acme, &ada, "sysop", OrgRole::Member).await.unwrap();
        assert_eq!(sent().await.iter().map(|m| m.to_addr.as_str()).collect::<Vec<_>>(), ["sysop@example.com"]);
        core.add_org_member(&team, &ada, "bob", OrgRole::Member).await.unwrap();
        core.set_org_member(&team, "eve", OrgRole::Owner).await.unwrap();
        core.set_org_member(&team, "ada", OrgRole::Member).await.unwrap();
        assert!(sent().await.is_empty(), "ada couldn't invite him any more");
        let stats = core.site_stats().await.unwrap();
        assert_eq!((stats.pending_mail, stats.failed_mail), (0, 0));

        // They don't keep whoever is invited after them waiting.
        for name in ["one", "two", "three"] {
            let org = core.create_org(&ada, name).await.unwrap();
            core.add_org_member(&org, &ada, "eve", OrgRole::Member).await.unwrap();
            if name != "three" {
                core.withdraw_invitation(Place::Org(org.id), theirs(&eve).await).await.unwrap();
            }
        }
        let next = core.claim_mail(1).await.unwrap();
        assert!(next.len() == 1 && next[0].subject.ends_with("invited you to three"), "{next:?}");
        assert!(core.claim_mail(1).await.unwrap().is_empty(), "it's being sent");
        core.finish_mail(&next[0], Ok(()), false).await.unwrap();
        assert_eq!(core.site_stats().await.unwrap().pending_mail, 0);

        // But if they lose access to something else, it's sent.
        let other = core.create_org(&ada, "other").await.unwrap();
        core.set_collaborator(&tool, "bob", Access::Read).await.unwrap();
        core.set_org_member(&team, "bob", OrgRole::Member).await.unwrap();
        core.add_org_member(&other, &ada, "bob", OrgRole::Member).await.unwrap();
        core.remove_collaborator(tool.id, bob.id).await.unwrap();
        core.remove_org_member(&team, bob.id).await.unwrap();
        assert_eq!(sent().await.len(), 1);

        // Not to those who don't want any, or can't be told.
        core.set_email_notifications(eve.id, "off").await.unwrap();
        core.add_org_member(&other, &ada, "eve", OrgRole::Member).await.unwrap();
        core.register("sam", "sam@example.com", "password1").await.unwrap();
        core.add_org_member(&other, &ada, "sam", OrgRole::Member).await.unwrap();
        let [dan] = verified(&core, ["dan"]).await;
        core.set_disabled(&root, &dan, true).await.unwrap();
        core.add_org_member(&other, &ada, "dan", OrgRole::Member).await.unwrap();
        assert!(sent().await.is_empty());

        // And not too many.
        core.set_disabled(&root, &dan, false).await.unwrap();
        for i in 0..=NOTIFIED_PER_HOUR {
            let org = core.create_org(&root, &format!("org{i}")).await.unwrap();
            core.add_org_member(&org, &root, "dan", OrgRole::Member).await.unwrap();
        }
        let mail = sent().await;
        assert_eq!(mail.len(), NOTIFIED_PER_HOUR as usize);
        assert_eq!(mail.iter().filter(|m| m.body.contains("What else comes is only in your inbox for now")).count(), 1);
    }

    #[tokio::test]
    async fn notification_emails() {
        let (core, _dir) = mail_core().await;
        let ada = core.register("ada", "ada@example.com", "password1").await.unwrap();
        let bob = core.register("bob", "bob@example.com", "password1").await.unwrap();
        let eve = core.register("eve", "eve@example.com", "password1").await.unwrap();
        for u in [&ada, &bob, &eve] {
            sqlx::query("UPDATE users SET email_verified_at = 1 WHERE id = ?1").bind(u.id).execute(&core.db).await.unwrap();
        }
        let repo = core.create_repo(&ada, "engine", "", false).await.unwrap();
        core.set_watching(eve.id, repo.id, true).await.unwrap();

        // Ada watches (participating by default: no mail); eve wants all.
        core.set_email_notifications(eve.id, "all").await.unwrap();
        let issue = core.create_issue(repo.id, &bob, "It crashes", "Steps").await.unwrap();
        let mail = core.claim_mail(10).await.unwrap();
        assert_eq!(mail.iter().map(|m| m.to_addr.as_str()).collect::<Vec<_>>(), ["eve@example.com"]);
        assert_eq!(mail[0].subject, "[ada/engine] It crashes (#1)");
        assert!(mail[0].body.starts_with("bob opened issue #1 in ada/engine: It crashes\n\nSteps"));
        assert_eq!(mail[0].thread.as_deref(), Some("<ada/engine/issues/1@localhost>"));

        // Bob (the author) is participating; eve turned mail off.
        core.set_email_notifications(eve.id, "off").await.unwrap();
        core.add_comment(&issue, &ada, "Thanks @bob").await.unwrap();
        let mail = core.claim_mail(10).await.unwrap();
        assert_eq!(mail.iter().map(|m| m.to_addr.as_str()).collect::<Vec<_>>(), ["bob@example.com"]);
        assert!(mail[0].body.contains("Thanks @bob"));
        assert!(mail[0].body.contains("because you were mentioned"), "the strongest reason");
    }

    /// Whose approval or auto-merge another base branch undoes hears why.
    #[tokio::test]
    async fn about_another_base_branch() {
        let (core, _dir) = mail_core().await;
        let [ada, bob] = verified(&core, ["ada", "bob"]).await;
        let repo = core.create_repo(&ada, "engine", "", false).await.unwrap();
        core.set_collaborator(&repo, "bob", crate::Access::Write).await.unwrap();
        let work = crate::pulls::tests::Work::new();
        work.push(&core, &repo, "main");
        work.push(&core, &repo, "main:next");
        work.branch("topic", "main");
        work.commit("topic", "1");
        work.push(&core, &repo, "topic");
        let issue = core.create_pull(&repo, &ada, "Topic", "", "main", &repo, "topic", false).await.unwrap();
        core.add_review(&issue, &bob, crate::Verdict::Approved, "", None).await.unwrap();
        core.finish().await;
        // As if it waited for a check, say.
        sqlx::query("UPDATE pull_requests SET auto_merge_by = ?1").bind(bob.id).execute(&core.db).await.unwrap();
        core.claim_mail(10).await.unwrap();

        let sent = async || core.claim_mail(10).await.unwrap().into_iter().map(|m| (m.to_addr, m.body)).collect::<Vec<_>>();
        core.set_base(&repo, &issue, &ada, "next").await.unwrap();
        let to_bob = sent().await;
        assert_eq!(to_bob.len(), 2);
        for (happened, (to, body)) in ["dismissed your review of", "turned off auto-merge for"].iter().zip(&to_bob) {
            let begins = format!("ada {happened} pull request #1 in ada/engine: Topic\n\nThe base branch was changed from main to next.\n\n-- \n");
            assert!(to == "bob@example.com" && body.starts_with(&begins), "{to}: {body}");
        }
        core.set_base(&repo, &issue, &bob, "main").await.unwrap();
        let to_ada = sent().await;
        let begins = "bob changed the base branch of pull request #1 in ada/engine: Topic\n\nThe base branch was changed from next to main.\n\n-- \n";
        assert!(to_ada.len() == 1 && to_ada[0].0 == "ada@example.com" && to_ada[0].1.starts_with(begins), "{to_ada:?}");
    }

    /// Its author hears of it, and gets back what they wrote.
    #[tokio::test]
    async fn deleted_pull_requests() {
        let (core, _dir) = mail_core().await;
        let [ada, bob, eve] = verified(&core, ["ada", "bob", "eve"]).await;
        let repo = core.create_repo(&ada, "engine", "", false).await.unwrap();
        let work = crate::pulls::tests::Work::new();
        work.push(&core, &repo, "main");
        let fork = core.fork_repo(&repo, &bob, "engine").await.unwrap();
        for name in ["one", "two", "three", "four"] {
            work.branch(name, "main");
            work.commit(name, "1");
            work.push(&core, &fork, name);
        }
        core.set_watching(eve.id, repo.id, true).await.unwrap();
        core.set_email_notifications(eve.id, "all").await.unwrap();
        core.create_issue(repo.id, &bob, "Slower", "").await.unwrap();
        let closed = async |name: &str| {
            let issue = core.create_pull(&repo, &bob, "Faster", "By far", "main", &fork, name, false).await.unwrap();
            core.set_issue_open(&issue, &bob, false).await.unwrap();
            issue
        };
        let one = closed("one").await;
        sqlx::query("INSERT INTO deleted_pulls (repo_id, number, deleted_at, bytes) VALUES (?1, 20, 0, 0)").bind(repo.id).execute(&core.db).await.unwrap();
        let two = closed("two").await;
        core.delete_pull(&repo, &one, &ada).await.unwrap();
        let (about_21,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM mail_outbox WHERE thread LIKE '%/pull/21@%'").fetch_one(&core.db).await.unwrap();
        assert!(two.number == 21 && about_21 > 0, "that's not about #2");
        core.delete_pull(&repo, &two, &bob).await.unwrap();
        // The mail that they were opened and closed hadn't been sent.
        let mail = core.claim_mail(10).await.unwrap();
        let sent: Vec<_> = mail.iter().map(|m| (m.to_addr.as_str(), m.subject.as_str())).collect();
        assert_eq!(sent, [("eve@example.com", "[ada/engine] Slower (#1)"), ("bob@example.com", "[ada/engine] Faster (#2)")]);
        let body = "ada deleted pull request #2 in ada/engine: Faster\n\nBy far\n\n-- \n\
                    You're receiving this because you opened it. You can change your email settings: http://";
        assert!(mail[1].body.starts_with(body), "{}", mail[1].body);

        // Not if they're disabled, or can't see the repository any more.
        let (three, issue) = (closed("three").await, closed("four").await);
        core.set_disabled(&ada, &bob, true).await.unwrap();
        core.delete_pull(&repo, &three, &ada).await.unwrap();
        core.set_disabled(&ada, &bob, false).await.unwrap();
        let change = crate::RepoChange { is_private: Some(true), ..Default::default() };
        core.change_repo(repo.id, change, None).await.unwrap();
        let repo = core.repo_by_id(repo.id).await.unwrap().unwrap();
        core.delete_pull(&repo, &issue, &ada).await.unwrap();
        assert_eq!(pending(&core).await, Vec::<String>::new());
    }

    /// Only what's about it is dropped, and hasn't been sent yet.
    #[tokio::test]
    async fn mail_about_others() {
        let (core, _dir) = mail_core().await;
        let [ada, bob] = verified(&core, ["ada", "bob"]).await;
        let repo = core.create_repo(&ada, "engine", "", false).await.unwrap();
        let other = core.create_repo(&ada, "other", "", false).await.unwrap();
        let work = crate::pulls::tests::Work::new();
        work.push(&core, &repo, "main");
        work.commit("b", "1");
        work.push(&core, &repo, "main:one");
        let issue = core.create_pull(&repo, &ada, "One", "", "main", &repo, "one", false).await.unwrap();
        core.set_issue_open(&issue, &ada, false).await.unwrap();
        let mail = async |repo: &Repo, kind: &str, number: i64| {
            let about = Issue { number, is_pull: kind == "pull", ..issue.clone() };
            core.email_notification(&bob, repo, &about, "author", None, "closed", "").await.unwrap();
        };
        mail(&repo, "pull", 1).await;
        sqlx::query("UPDATE mail_outbox SET status = 'sent'").execute(&core.db).await.unwrap();
        for (repo, kind, number) in [(&repo, "pull", 1), (&repo, "pull", 11), (&repo, "pull", 12), (&repo, "issues", 1), (&other, "pull", 1)] {
            mail(repo, kind, number).await;
        }
        core.delete_pull(&repo, &issue, &ada).await.unwrap();
        let left: Vec<(String,)> = sqlx::query_as("SELECT status || ' ' || thread FROM mail_outbox ORDER BY id").fetch_all(&core.db).await.unwrap();
        let left: Vec<&str> = left.iter().map(|(mail,)| mail.split('@').next().unwrap()).collect();
        let others = ["pending <ada/engine/pull/11", "pending <ada/engine/pull/12", "pending <ada/engine/issues/1", "pending <ada/other/pull/1"];
        assert_eq!((left[0], &left[1..]), ("sent <ada/engine/pull/1", &others[..]));
    }

    #[tokio::test]
    async fn notification_emails_have_limits() {
        let (core, _dir) = mail_core().await;
        let [ada, bob, eve] = verified(&core, ["ada", "bob", "eve"]).await;
        let repo = core.create_repo(&eve, "spam", "", false).await.unwrap();
        let issue = core.create_issue(repo.id, &eve, "Buy", "@bob").await.unwrap();
        for _ in 0..2 * NOTIFIED_PER_HOUR {
            core.add_comment(&issue, &eve, "Now, @bob").await.unwrap();
        }
        // The last one says so, and the inbox still has it all.
        let mail = core.claim_mail(1000).await.unwrap();
        assert_eq!(mail.len(), NOTIFIED_PER_HOUR as usize);
        let says = |m: &Mail| m.body.contains("only in your inbox for now: http");
        assert!(says(mail.last().unwrap()) && mail.iter().filter(|m| says(m)).count() == 1);
        assert_eq!(core.unread_notifications(bob.id).await.unwrap(), 1);

        // Whoever causes a lot of it reaches fewer and fewer people.
        for n in 0..CAUSED_PER_HOUR {
            sqlx::query("INSERT INTO users (username, email, created_at, email_verified_at) VALUES (?1, ?1 || '@example.com', 0, 1)")
                .bind(format!("u{n}"))
                .execute(&core.db)
                .await
                .unwrap();
        }
        let all: Vec<String> = (0..CAUSED_PER_HOUR).map(|n| format!("@u{n}")).collect();
        for some in all.chunks(40) {
            core.add_comment(&issue, &eve, &some.join(" ")).await.unwrap();
        }
        let waiting = || async {
            let (n,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM mail_outbox WHERE status = 'pending' AND to_addr LIKE 'u%'")
                .fetch_one(&core.db)
                .await
                .unwrap();
            n
        };
        // Those that Bob didn't get any more counted too.
        let left = i64::from(CAUSED_PER_HOUR - 2 * NOTIFIED_PER_HOUR - 1);
        assert_eq!(waiting().await, left);
        // Nor does she with invitations.
        assert!(!core.add_collaborator(&repo, &eve, "u0", crate::Access::Read).await.unwrap());
        assert_eq!(waiting().await, left);
        // Others aren't affected, and an administrator can stop it.
        let other = core.create_issue(repo.id, &bob, "Stop", "@u0").await.unwrap();
        assert_eq!(waiting().await, left + 1);
        core.set_disabled(&ada, &eve, true).await.unwrap();
        assert_eq!(waiting().await, 1);
        assert_eq!(other.author_id, Some(bob.id));
    }

    #[tokio::test]
    async fn saving_settings_keeps_queued_mail() {
        let (core, _dir) = mail_core().await;
        let [ada, _bob] = verified(&core, ["ada", "bob"]).await;
        let app = core.create_repo(&ada, "app", "", true).await.unwrap();
        core.set_collaborator(&app, "bob", crate::Access::Read).await.unwrap();
        core.create_issue(app.id, &ada, "Plans", "cc @bob").await.unwrap();
        assert_eq!(pending(&core).await, ["bob:app"]);

        // Saved unchanged or with a new description, it stays private, and
        // bob can still read it.
        core.update_repo(app.id, "", true).await.unwrap();
        core.update_repo(app.id, "The app", true).await.unwrap();
        core.set_archived(app.id, true, Some(ada.id)).await.unwrap();
        assert_eq!(pending(&core).await, ["bob:app"]);
    }

    #[tokio::test]
    async fn making_a_repository_private_revokes_mail_to_outsiders() {
        let (core, _dir) = mail_core().await;
        let [_sysop, ada, _bob, eve, sam] = verified(&core, ["sysop", "ada", "bob", "eve", "sam"]).await;
        let engine = core.create_repo(&ada, "engine", "", false).await.unwrap();
        core.set_collaborator(&engine, "bob", crate::Access::Read).await.unwrap();
        core.create_issue(engine.id, &eve, "Crash", "cc @ada @bob @sysop @sam").await.unwrap();
        assert_eq!(pending(&core).await, ["ada:engine", "bob:engine", "sam:engine", "sysop:engine"]);
        assert_eq!(core.unread_notifications(sam.id).await.unwrap(), 1);

        // The owner, a collaborator and the site administrator can still
        // read it; sam could only while it was public.
        core.update_repo(engine.id, "", true).await.unwrap();
        assert_eq!(pending(&core).await, ["ada:engine", "bob:engine", "sysop:engine"]);
        assert_eq!(core.unread_notifications(sam.id).await.unwrap(), 0);

        // Public again, it's in sam's inbox again.
        core.update_repo(engine.id, "", false).await.unwrap();
        assert_eq!(core.unread_notifications(sam.id).await.unwrap(), 1);
    }

    #[tokio::test]
    async fn removing_someone_revokes_only_mail_they_lost_access_to() {
        let (core, _dir) = mail_core().await;
        let [ada, bob] = verified(&core, ["ada", "bob"]).await;
        let acme = core.create_org(&ada, "acme").await.unwrap();
        core.set_org_member(&acme, "bob", crate::OrgRole::Member).await.unwrap();
        let app = core.create_repo(&acme, "app", "", true).await.unwrap();
        let tool = core.create_repo(&acme, "tool", "", true).await.unwrap();
        let site = core.create_repo(&acme, "site", "", false).await.unwrap();
        core.set_collaborator(&app, "bob", crate::Access::Write).await.unwrap();
        core.set_collaborator(&tool, "bob", crate::Access::Read).await.unwrap();
        for repo in [&app, &tool, &site] {
            core.create_issue(repo.id, &ada, "Plans", "cc @bob").await.unwrap();
        }
        assert_eq!(pending(&core).await, ["bob:app", "bob:site", "bob:tool"]);

        // Bob is still a member of acme.
        core.remove_collaborator(app.id, bob.id).await.unwrap();
        assert_eq!(pending(&core).await, ["bob:app", "bob:site", "bob:tool"]);
        assert_eq!(core.unread_notifications(bob.id).await.unwrap(), 3);

        // Leaving it, he can still read tool (a collaborator) and site (public).
        core.remove_org_member(&acme, bob.id).await.unwrap();
        assert_eq!(pending(&core).await, ["bob:site", "bob:tool"]);
        assert_eq!(core.unread_notifications(bob.id).await.unwrap(), 2);
        core.remove_collaborator(tool.id, bob.id).await.unwrap();
        assert_eq!(pending(&core).await, ["bob:site"]);
        assert_eq!(core.unread_notifications(bob.id).await.unwrap(), 1);
    }
}
