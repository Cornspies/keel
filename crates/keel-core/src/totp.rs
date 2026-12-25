//! Two-factor authentication with time-based one-time passwords (TOTP,
//! RFC 6238: HMAC-SHA1, 30-second steps, 6 digits, as every authenticator
//! app supports), plus single-use recovery codes.
//!
//! Signing in with a password then takes a second step: the password check
//! starts a short-lived login challenge, which a code completes.

use sha1::{Digest, Sha1};

use crate::auth::{hash_token, new_token};
use crate::secrets::Purpose;
use crate::users::{ACCOUNT_CHANGED, LoginKey};
use crate::{Core, Result, User, invalid, now};

const STEP: i64 = 30;
pub const RECOVERY_CODES: usize = 10;
/// How long the second sign-in step may take.
const CHALLENGE_SECS: i64 = 600;
/// Wrong codes allowed per challenge, and per account in `LOCK_SECS`.
const CHALLENGE_ATTEMPTS: i64 = 5;
const MAX_FAILURES: i64 = 10;
const LOCK_SECS: i64 = 900;

const BASE32: &[u8; 32] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ234567";

pub fn base32_encode(data: &[u8]) -> String {
    let mut out = String::new();
    for chunk in data.chunks(5) {
        let mut buf = [0u8; 5];
        buf[..chunk.len()].copy_from_slice(chunk);
        let bits = u64::from_be_bytes([0, 0, 0, buf[0], buf[1], buf[2], buf[3], buf[4]]);
        let chars = (chunk.len() * 8).div_ceil(5);
        for i in 0..chars {
            out.push(BASE32[((bits >> (35 - i * 5)) & 31) as usize] as char);
        }
    }
    out
}

fn base32_decode(s: &str) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let (mut acc, mut bits) = (0u64, 0u32);
    for c in s.bytes().filter(|c| !matches!(c, b'=' | b' ')) {
        let v = BASE32.iter().position(|&b| b == c.to_ascii_uppercase())? as u64;
        acc = (acc << 5) | v;
        bits += 5;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
    }
    Some(out)
}

fn hmac_sha1(key: &[u8], msg: &[u8]) -> [u8; 20] {
    const BLOCK: usize = 64;
    let mut k = [0u8; BLOCK];
    if key.len() > BLOCK {
        k[..20].copy_from_slice(&Sha1::digest(key));
    } else {
        k[..key.len()].copy_from_slice(key);
    }
    let pad = |byte: u8| k.map(|b| b ^ byte);
    let inner = Sha1::new().chain_update(pad(0x36)).chain_update(msg).finalize();
    Sha1::new().chain_update(pad(0x5c)).chain_update(inner).finalize().into()
}

/// The 6-digit code for time step `step` (Unix time / 30).
pub fn totp_code(secret: &[u8], step: i64) -> String {
    let mac = hmac_sha1(secret, &(step as u64).to_be_bytes());
    let offset = (mac[19] & 0x0f) as usize;
    let n = u32::from_be_bytes([mac[offset] & 0x7f, mac[offset + 1], mac[offset + 2], mac[offset + 3]]);
    format!("{:06}", n % 1_000_000)
}

/// What authenticator apps scan, as a QR code.
pub fn totp_uri(issuer: &str, account: &str, secret: &str) -> String {
    let enc = |s: &str| form_urlencoded::byte_serialize(s.as_bytes()).collect::<String>().replace('+', "%20");
    format!(
        "otpauth://totp/{}:{}?secret={secret}&issuer={}&algorithm=SHA1&digits=6&period=30",
        enc(issuer),
        enc(account),
        enc(issuer)
    )
}

/// Whether `a` is `b`, without telling how much of it is by the time it takes.
pub(crate) fn same(a: &str, b: &str) -> bool {
    a.len() == b.len() && a.bytes().zip(b.bytes()).fold(0, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// Recovery codes as typed: lowercase, without dashes and spaces.
fn normalize_recovery(code: &str) -> String {
    code.chars().filter(|c| c.is_ascii_alphanumeric()).collect::<String>().to_ascii_lowercase()
}

/// A code that was right. It's used up, unless it's
/// [given back](Core::give_code_back).
#[derive(Debug, PartialEq, Eq)]
pub enum UsedCode {
    /// From the authenticator: its time step.
    Authenticator(i64),
    /// A recovery code: how it's stored.
    Recovery(Vec<u8>),
}

/// The outcome of the second sign-in step.
#[derive(Debug)]
pub enum SecondStep {
    /// And when they showed at the first step that they're the owner.
    SignedIn(Box<User>, Option<i64>),
    WrongCode,
    /// The challenge is unknown, used up or too old: sign in again.
    Expired,
    /// Too many wrong codes lately.
    Locked,
}

impl Core {
    /// Starts setting up an authenticator: a new secret, which
    /// [`enable_totp`](Self::enable_totp) confirms.
    pub async fn begin_totp_setup(&self, user: &User) -> Result<String> {
        let mut secret = [0u8; 20];
        getrandom::fill(&mut secret).map_err(|e| anyhow::anyhow!("getrandom: {e}"))?;
        let secret = base32_encode(&secret);
        // Never replaces a secret in use: that's turned off first, which
        // needs a code.
        let started = sqlx::query("UPDATE users SET totp_pending = ?2 WHERE id = ?1 AND totp_secret IS NULL")
            .bind(user.id)
            .bind(self.seal(Purpose::Totp, &secret)?)
            .execute(&self.db)
            .await?;
        if started.rows_affected() == 0 {
            return invalid("Two-factor authentication is on already.");
        }
        Ok(secret)
    }

    pub async fn pending_totp(&self, user_id: i64) -> Result<Option<String>> {
        let row: Option<(Option<String>,)> = sqlx::query_as("SELECT totp_pending FROM users WHERE id = ?1")
            .bind(user_id)
            .fetch_optional(&self.db)
            .await?;
        row.and_then(|(p,)| p).map(|p| self.unseal(Purpose::Totp, &p)).transpose()
    }

    /// Turns two-factor authentication on once `code` shows the
    /// authenticator has the pending secret. Returns recovery codes.
    pub async fn enable_totp(&self, user: &User, code: &str) -> Result<Vec<String>> {
        let Some(secret) = self.pending_totp(user.id).await? else {
            return invalid("Start the setup again.");
        };
        let key = base32_decode(&secret).unwrap_or_default();
        let step = now() / STEP;
        let code = code.trim().replace(' ', "");
        let Some(matched) = (step - 1..=step + 1).find(|s| same(&totp_code(&key, *s), &code)) else {
            return invalid("That code isn't right. Check the time on your phone and try the current code.");
        };
        let enabled = sqlx::query(
            "UPDATE users SET totp_secret = totp_pending, totp_pending = NULL, totp_last_step = ?2
             WHERE id = ?1 AND totp_secret IS NULL AND totp_pending IS NOT NULL",
        )
        .bind(user.id)
        .bind(matched)
        .execute(&self.db)
        .await?;
        if enabled.rows_affected() == 0 {
            return invalid("Two-factor authentication is on already.");
        }
        self.new_recovery_codes(user.id).await
    }

    /// Checks a code (from the authenticator, or a recovery code) before a
    /// sensitive change, after the password: with that alone, someone who
    /// learned it and got at a signed-in browser could take the second
    /// factor away, say. Without two-factor authentication there's none.
    ///
    /// The `session` has tries of its own, as for the
    /// [password](Self::confirm_password).
    pub async fn confirm_second_factor(&self, user_id: i64, session: &str, code: &str) -> Result<Option<UsedCode>> {
        let enabled: Option<(bool,)> = sqlx::query_as("SELECT totp_secret IS NOT NULL FROM users WHERE id = ?1")
            .bind(user_id)
            .fetch_optional(&self.db)
            .await?;
        if !enabled.is_some_and(|(on,)| on) {
            return Ok(None);
        }
        if code.trim().is_empty() {
            return invalid("Enter a code from your authenticator app, or a recovery code.");
        }
        let attempt = self.login_try(LoginKey::known("code", session)).await?;
        let used = self.use_code(user_id, code).await?;
        attempt.checked(used.is_some());
        match used {
            None => invalid("That code isn't right. Try the current one from your app, or a recovery code."),
            used => Ok(used),
        }
    }

    /// Turns two-factor authentication off. Callers check the password and
    /// a code ([`confirm_second_factor`](Self::confirm_second_factor)), or
    /// that an administrator does it.
    pub async fn disable_totp(&self, user_id: i64) -> Result<()> {
        let mut tx = self.write_tx().await?;
        let off = sqlx::query("UPDATE users SET totp_secret = NULL, totp_last_step = 0 WHERE id = ?1 AND totp_secret IS NOT NULL")
            .bind(user_id)
            .execute(&mut *tx)
            .await?;
        sqlx::query("UPDATE users SET totp_pending = NULL WHERE id = ?1").bind(user_id).execute(&mut *tx).await?;
        sqlx::query("DELETE FROM recovery_codes WHERE user_id = ?1").bind(user_id).execute(&mut *tx).await?;
        sqlx::query("DELETE FROM login_challenges WHERE user_id = ?1").bind(user_id).execute(&mut *tx).await?;
        tx.commit().await?;
        if off.rows_affected() == 1
            && let Some(user) = self.user_by_id(user_id).await?
        {
            let what = format!(
                "Two-factor authentication was just turned off for your account on {}: its password alone signs in now.",
                self.config.site_name
            );
            let otherwise = "change your password and turn it on again";
            self.tell_owner(&user, "Two-factor authentication was turned off", &what, otherwise, "/settings/security").await;
        }
        Ok(())
    }

    /// Replaces the recovery codes, returning the new ones (shown once).
    pub async fn new_recovery_codes(&self, user_id: i64) -> Result<Vec<String>> {
        let mut codes = Vec::new();
        let mut tx = self.write_tx().await?;
        sqlx::query("DELETE FROM recovery_codes WHERE user_id = ?1").bind(user_id).execute(&mut *tx).await?;
        for _ in 0..RECOVERY_CODES {
            let mut bytes = [0u8; 7];
            getrandom::fill(&mut bytes).map_err(|e| anyhow::anyhow!("getrandom: {e}"))?;
            let raw = base32_encode(&bytes)[..10].to_ascii_lowercase();
            sqlx::query("INSERT INTO recovery_codes (user_id, code_hash) VALUES (?1, ?2)")
                .bind(user_id)
                .bind(self.stored_recovery_code(user_id, &hash_token(&raw)))
                .execute(&mut *tx)
                .await?;
            codes.push(format!("{}-{}", &raw[..5], &raw[5..]));
        }
        tx.commit().await?;
        Ok(codes)
    }

    /// How a recovery code is stored: its SHA-256 (which is what older
    /// versions stored) signed with a key that isn't in the database.
    /// There are too few of these codes for a hash alone: whoever has a copy
    /// of the database could try them all.
    fn stored_recovery_code(&self, user_id: i64, sha256: &[u8]) -> Vec<u8> {
        let signed = format!("{user_id} {}", hex::encode(sha256));
        crate::sign(&self.derived_secret("recovery codes"), signed.as_bytes()).into_bytes()
    }

    /// Signs the recovery codes stored by older versions. Returns how many.
    pub(crate) async fn sign_plain_recovery_codes(&self) -> Result<usize> {
        let plain: Vec<(i64, Vec<u8>)> = sqlx::query_as("SELECT user_id, code_hash FROM recovery_codes WHERE length(code_hash) = 32")
            .fetch_all(&self.db)
            .await?;
        for (user_id, sha256) in &plain {
            sqlx::query("UPDATE recovery_codes SET code_hash = ?3 WHERE user_id = ?1 AND code_hash = ?2")
                .bind(user_id)
                .bind(sha256)
                .bind(self.stored_recovery_code(*user_id, sha256))
                .execute(&self.db)
                .await?;
        }
        Ok(plain.len())
    }

    pub async fn recovery_codes_left(&self, user_id: i64) -> Result<i64> {
        let (n,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM recovery_codes WHERE user_id = ?1 AND used_at IS NULL")
            .bind(user_id)
            .fetch_one(&self.db)
            .await?;
        Ok(n)
    }

    /// Checks a code from the authenticator or a recovery code, and uses it
    /// up: each works once. `None` if it's wrong.
    async fn use_code(&self, user_id: i64, code: &str) -> Result<Option<UsedCode>> {
        let code = code.trim().replace(' ', "");
        if code.len() == 6 && code.bytes().all(|b| b.is_ascii_digit()) {
            let row: Option<(Option<String>,)> = sqlx::query_as("SELECT totp_secret FROM users WHERE id = ?1")
                .bind(user_id)
                .fetch_optional(&self.db)
                .await?;
            let secret = row.and_then(|(s,)| s).map(|s| self.unseal(Purpose::Totp, &s)).transpose()?;
            let Some(key) = secret.and_then(|s| base32_decode(&s)) else {
                return Ok(None);
            };
            let step = now() / STEP;
            for s in step - 1..=step + 1 {
                if same(&totp_code(&key, s), &code) {
                    // Only if no later (or this) code was used already.
                    let done = sqlx::query("UPDATE users SET totp_last_step = ?2 WHERE id = ?1 AND totp_last_step < ?2")
                        .bind(user_id)
                        .bind(s)
                        .execute(&self.db)
                        .await?;
                    return Ok((done.rows_affected() == 1).then_some(UsedCode::Authenticator(s)));
                }
            }
            return Ok(None);
        }
        let stored = self.stored_recovery_code(user_id, &hash_token(&normalize_recovery(&code)));
        let used = sqlx::query(
            "UPDATE recovery_codes SET used_at = ?3 WHERE user_id = ?1 AND code_hash = ?2 AND used_at IS NULL",
        )
        .bind(user_id)
        .bind(&stored)
        .bind(now())
        .execute(&self.db)
        .await?;
        Ok((used.rows_affected() == 1).then_some(UsedCode::Recovery(stored)))
    }

    /// Makes a code work again, when what it was for couldn't be done for
    /// another reason (a new name that's taken, say): recovery codes are
    /// few, and it takes a while until there's the next code.
    pub async fn give_code_back(&self, user_id: i64, used: UsedCode) -> Result<()> {
        match used {
            // Only that one: not those before it.
            UsedCode::Authenticator(step) => {
                sqlx::query("UPDATE users SET totp_last_step = ?2 - 1 WHERE id = ?1 AND totp_last_step = ?2").bind(user_id).bind(step)
            }
            UsedCode::Recovery(stored) => {
                sqlx::query("UPDATE recovery_codes SET used_at = NULL WHERE user_id = ?1 AND code_hash = ?2").bind(user_id).bind(stored)
            }
        }
        .execute(&self.db)
        .await?;
        Ok(())
    }

    /// After `user`'s password: a token for the second step. For
    /// `confirmed`, and when it fails, see
    /// [`create_session`](Self::create_session).
    pub async fn start_login_challenge(&self, user: &User, confirmed: Option<i64>) -> Result<String> {
        let token = new_token()?;
        let now = now();
        // Expired challenges still count towards the lockout for a while.
        sqlx::query("DELETE FROM login_challenges WHERE created_at < ?1")
            .bind(now - LOCK_SECS)
            .execute(&self.db)
            .await?;
        let started = sqlx::query(
            "INSERT INTO login_challenges (token_hash, user_id, created_at, expires_at, confirmed_at)
             SELECT ?1, id, ?4, ?5, ?6 FROM users WHERE id = ?2 AND password_hash = ?3 AND disabled_at IS NULL",
        )
        .bind(hash_token(&token))
        .bind(user.id)
        .bind(user.password_hash())
        .bind(now)
        .bind(now + CHALLENGE_SECS)
        .bind(confirmed)
        .execute(&self.db)
        .await?;
        if started.rows_affected() == 0 {
            return invalid(ACCOUNT_CHANGED);
        }
        Ok(token)
    }

    /// Whether a challenge is still open.
    pub async fn login_challenge_valid(&self, token: &str) -> Result<bool> {
        let (n,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM login_challenges WHERE token_hash = ?1 AND expires_at > ?2")
            .bind(hash_token(token))
            .bind(now())
            .fetch_one(&self.db)
            .await?;
        Ok(n > 0)
    }

    /// Completes a sign-in with the second factor.
    pub async fn complete_login_challenge(&self, token: &str, code: &str) -> Result<SecondStep> {
        let now = now();
        // Count the try before checking the code, so parallel requests
        // can't get more tries than allowed.
        let row: Option<(i64,)> = sqlx::query_as(
            "UPDATE login_challenges SET attempts = attempts + 1
             WHERE token_hash = ?1 AND expires_at > ?2 AND attempts < ?3 RETURNING user_id",
        )
        .bind(hash_token(token))
        .bind(now)
        .bind(CHALLENGE_ATTEMPTS)
        .fetch_optional(&self.db)
        .await?;
        let Some((user_id,)) = row else { return Ok(SecondStep::Expired) };
        // Tries so far (successful ones delete their challenge), this one
        // included.
        let (tries,): (i64,) =
            sqlx::query_as("SELECT COALESCE(SUM(attempts), 0) FROM login_challenges WHERE user_id = ?1 AND created_at > ?2")
                .bind(user_id)
                .bind(now - LOCK_SECS)
                .fetch_one(&self.db)
                .await?;
        if tries > MAX_FAILURES {
            // Not a try: the code wasn't checked.
            sqlx::query("UPDATE login_challenges SET attempts = attempts - 1 WHERE token_hash = ?1")
                .bind(hash_token(token))
                .execute(&self.db)
                .await?;
            return Ok(SecondStep::Locked);
        }
        if self.use_code(user_id, code).await?.is_none() {
            return Ok(SecondStep::WrongCode);
        }
        // In this order: a new password ends the challenge, and one from
        // here on keeps this user from starting a session.
        let user = self.user_by_id(user_id).await?;
        let ended: Option<(Option<i64>,)> = sqlx::query_as("DELETE FROM login_challenges WHERE token_hash = ?1 RETURNING confirmed_at")
            .bind(hash_token(token))
            .fetch_optional(&self.db)
            .await?;
        Ok(match (user.filter(|u| !u.disabled), ended) {
            (Some(user), Some((confirmed,))) => SecondStep::SignedIn(Box::new(user), confirmed),
            _ => SecondStep::Expired,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rfc_6238_vectors() {
        let key = b"12345678901234567890";
        // The RFC's 8-digit values, last six digits.
        assert_eq!(totp_code(key, 59 / 30), "287082");
        assert_eq!(totp_code(key, 1111111109 / 30), "081804");
        assert_eq!(totp_code(key, 1234567890 / 30), "005924");
        assert_eq!(base32_encode(b"foobar"), "MZXW6YTBOI");
        assert_eq!(base32_decode("MZXW6YTBOI").unwrap(), b"foobar");
        assert_eq!(base32_decode(&base32_encode(key)).unwrap(), key);
        assert_eq!(
            totp_uri("keel dev", "ada", "ABC"),
            "otpauth://totp/keel%20dev:ada?secret=ABC&issuer=keel%20dev&algorithm=SHA1&digits=6&period=30"
        );
    }

    #[tokio::test]
    async fn setup_and_sign_in() {
        let (core, _dir) = Core::for_tests().await;
        let ada = core.register("ada", "ada@example.com", "password1").await.unwrap();
        assert!(!ada.totp_enabled);
        let code_now = |secret: &str| totp_code(&base32_decode(secret).unwrap(), now() / STEP);

        let secret = core.begin_totp_setup(&ada).await.unwrap();
        assert_eq!(secret.len(), 32);
        assert!(core.enable_totp(&ada, "000000").await.is_err() || code_now(&secret) == "000000");
        let codes = core.enable_totp(&ada, &code_now(&secret)).await.unwrap();
        assert_eq!(codes.len(), RECOVERY_CODES);
        assert!(core.user_by_id(ada.id).await.unwrap().unwrap().totp_enabled);
        assert_eq!(core.pending_totp(ada.id).await.unwrap(), None);
        // Once it's on, a new setup can't replace it.
        assert!(core.begin_totp_setup(&ada).await.is_err());
        assert_eq!(core.pending_totp(ada.id).await.unwrap(), None);

        // The code used for setup can't be used again; the next one can.
        assert_eq!(core.use_code(ada.id, &code_now(&secret)).await.unwrap(), None, "replayed");
        let next = totp_code(&base32_decode(&secret).unwrap(), now() / STEP + 1);
        assert!(core.use_code(ada.id, &next).await.unwrap().is_some());

        // Recovery codes work once, typed however.
        assert!(core.use_code(ada.id, &codes[0].to_uppercase().replace('-', " ")).await.unwrap().is_some());
        assert_eq!(core.use_code(ada.id, &codes[0]).await.unwrap(), None);
        assert_eq!(core.recovery_codes_left(ada.id).await.unwrap(), 9);

        // Sign-in challenges.
        let token = core.start_login_challenge(&ada, Some(1234)).await.unwrap();
        assert!(core.login_challenge_valid(&token).await.unwrap());
        assert!(matches!(core.complete_login_challenge(&token, "12345").await.unwrap(), SecondStep::WrongCode));
        match core.complete_login_challenge(&token, &codes[1]).await.unwrap() {
            SecondStep::SignedIn(u, confirmed) => assert_eq!((u.id, confirmed), (ada.id, Some(1234))),
            other => panic!("{other:?}"),
        }
        assert!(matches!(core.complete_login_challenge(&token, &codes[2]).await.unwrap(), SecondStep::Expired), "used up");

        // Five wrong codes end a challenge; ten lock the account for a while.
        let t = core.start_login_challenge(&ada, None).await.unwrap();
        for _ in 0..5 {
            core.complete_login_challenge(&t, "000001").await.unwrap();
        }
        assert!(matches!(core.complete_login_challenge(&t, &codes[2]).await.unwrap(), SecondStep::Expired));
        let t = core.start_login_challenge(&ada, None).await.unwrap();
        for _ in 0..5 {
            core.complete_login_challenge(&t, "000001").await.unwrap();
        }
        let t = core.start_login_challenge(&ada, None).await.unwrap();
        assert!(matches!(core.complete_login_challenge(&t, &codes[2]).await.unwrap(), SecondStep::Locked));
        assert!(matches!(core.complete_login_challenge(&t, &codes[2]).await.unwrap(), SecondStep::Locked), "still");

        // Failures count for the whole lockout period, also once their
        // challenges expired.
        sqlx::query("DELETE FROM login_challenges").execute(&core.db).await.unwrap();
        for (i, created) in [now() - 870, now() - 700].into_iter().enumerate() {
            sqlx::query("INSERT INTO login_challenges (token_hash, user_id, attempts, created_at, expires_at) VALUES (?1, ?2, 5, ?3, ?4)")
                .bind(vec![i as u8])
                .bind(ada.id)
                .bind(created)
                .bind(created + CHALLENGE_SECS)
                .execute(&core.db)
                .await
                .unwrap();
        }
        let t = core.start_login_challenge(&ada, None).await.unwrap();
        assert!(matches!(core.complete_login_challenge(&t, &codes[2]).await.unwrap(), SecondStep::Locked));
        sqlx::query("DELETE FROM login_challenges").execute(&core.db).await.unwrap();

        // Parallel tries on one challenge get no more than five.
        let t = core.start_login_challenge(&ada, None).await.unwrap();
        let tries: Vec<_> = (0..10)
            .map(|_| {
                let (core, t) = (core.clone(), t.clone());
                tokio::spawn(async move { core.complete_login_challenge(&t, "000001").await.unwrap() })
            })
            .collect();
        let mut wrong = 0;
        for t in tries {
            wrong += i32::from(matches!(t.await.unwrap(), SecondStep::WrongCode));
        }
        assert_eq!(wrong, 5);

        // Changing the password ends pending challenges, and sign-ins that
        // were right with the one before don't go on.
        let t = core.start_login_challenge(&ada, None).await.unwrap();
        let changed = core.set_password(ada.id, "password2").await.unwrap();
        assert!(!core.login_challenge_valid(&t).await.unwrap());
        assert!(core.start_login_challenge(&ada, None).await.unwrap_err().to_string().contains("Sign in again"));
        core.start_login_challenge(&changed, None).await.unwrap();

        // Changes to two-factor authentication itself need a code. Each
        // session has tries of its own, apart from those for signing in.
        let confirm = async |session: &str, code: &str| match core.confirm_second_factor(ada.id, session, code).await {
            Ok(used) => Ok(used.expect("it's on")),
            Err(e) => Err(e.to_string()),
        };
        assert!(confirm("one", "").await.unwrap_err().contains("Enter a code"));
        assert!(confirm("one", "000001").await.unwrap_err().contains("isn't right"));
        let used = confirm("one", &codes[3]).await.unwrap();
        assert!(confirm("one", &codes[3]).await.unwrap_err().contains("isn't right"), "used up");
        core.give_code_back(ada.id, used).await.unwrap();
        confirm("one", &codes[3]).await.unwrap();
        for _ in 0..10 {
            assert!(confirm("one", "000001").await.unwrap_err().contains("isn't right"));
        }
        assert!(confirm("one", &codes[4]).await.unwrap_err().contains("Too many"));
        confirm("two", &codes[4]).await.unwrap();
        let t = core.start_login_challenge(&changed, None).await.unwrap();
        assert!(matches!(core.complete_login_challenge(&t, &codes[5]).await.unwrap(), SecondStep::SignedIn(_, None)));

        // A code from the authenticator that's given back works again, but
        // not the one before it.
        sqlx::query("UPDATE users SET totp_last_step = 0 WHERE id = ?1").bind(ada.id).execute(&core.db).await.unwrap();
        let key = base32_decode(&secret).unwrap();
        let (step, code) = (now() / STEP, code_now(&secret));
        let used = confirm("three", &code).await.unwrap();
        assert_eq!(used, UsedCode::Authenticator(step));
        core.give_code_back(ada.id, used).await.unwrap();
        assert_eq!(core.use_code(ada.id, &totp_code(&key, step - 1)).await.unwrap(), None);
        assert!(core.use_code(ada.id, &code).await.unwrap().is_some());

        // Codes stored by older versions are signed when keel starts.
        let old = "abcde23456";
        sqlx::query("INSERT INTO recovery_codes (user_id, code_hash) VALUES (?1, ?2)")
            .bind(ada.id)
            .bind(hash_token(old))
            .execute(&core.db)
            .await
            .unwrap();
        assert_eq!(core.use_code(ada.id, old).await.unwrap(), None);
        assert_eq!(core.sign_plain_recovery_codes().await.unwrap(), 1);
        assert_eq!(core.sign_plain_recovery_codes().await.unwrap(), 0);
        assert!(core.use_code(ada.id, "ABCDE-23456").await.unwrap().is_some());

        core.disable_totp(ada.id).await.unwrap();
        assert!(!core.user_by_id(ada.id).await.unwrap().unwrap().totp_enabled);
        assert_eq!(core.recovery_codes_left(ada.id).await.unwrap(), 0);
        assert_eq!(core.confirm_second_factor(ada.id, "one", "").await.unwrap(), None);
    }
}
