use base64::Engine;
use base64::engine::general_purpose::{STANDARD, STANDARD_NO_PAD};
use sha2::{Digest, Sha256};

use crate::{Core, Error, Result, User, invalid, now, one_line};

const ALLOWED_TYPES: &[&str] = &[
    "ssh-ed25519",
    "ssh-rsa",
    "ecdsa-sha2-nistp256",
    "ecdsa-sha2-nistp384",
    "ecdsa-sha2-nistp521",
    "sk-ssh-ed25519@openssh.com",
    "sk-ecdsa-sha2-nistp256@openssh.com",
];

/// The sizes of RSA keys, in bits, that sign-ins and signed commits can be
/// checked with: what the rsa crate takes (its `PublicKey::MIN_SIZE` and
/// `MAX_SIZE`). A smaller or larger key could be added but never work.
const MIN_RSA_BITS: usize = 1024;
const MAX_RSA_BITS: usize = 8192;

/// SSH keys, and GPG keys, that an account can have.
pub const MAX_KEYS: i64 = 100;
/// The longest name of a key, in characters.
const MAX_KEY_NAME: usize = 100;

#[derive(Clone, Debug, sqlx::FromRow)]
pub struct SshKey {
    pub id: i64,
    pub user_id: i64,
    pub name: String,
    pub fingerprint: String,
    pub public_key: String,
    pub created_at: i64,
    pub last_used_at: Option<i64>,
}

/// A parsed `authorized_keys`-style line.
#[derive(Debug, PartialEq, Eq)]
pub struct ParsedKey {
    /// `<type> <base64>`, without the comment.
    pub normalized: String,
    pub comment: String,
    /// `SHA256:<unpadded base64>` like `ssh-keygen -l`.
    pub fingerprint: String,
}

pub fn parse_public_key(line: &str) -> Result<ParsedKey> {
    let mut parts = line.split_whitespace();
    let (Some(kind), Some(data)) = (parts.next(), parts.next()) else {
        return invalid("That doesn’t look like an SSH public key (expected “ssh-ed25519 AAAA…”).");
    };
    if !ALLOWED_TYPES.contains(&kind) {
        return invalid(format!("Unsupported key type “{kind}”."));
    }
    let Ok(blob) = STANDARD.decode(data) else {
        return invalid("The key data is not valid base64.");
    };
    // Only a complete key of that type, encoded the way SSH clients send
    // it: with extra bytes the fingerprint would match no client's key, and
    // the same key could be added again under another fingerprint.
    let Ok(key) = ssh_key::PublicKey::from_bytes(&blob) else {
        return invalid("The key data is not a valid SSH public key.");
    };
    if key.algorithm().as_str() != kind || key.to_bytes().ok().as_deref() != Some(blob.as_slice()) {
        return invalid("The key data does not match its type.");
    }
    if let Some(rsa) = key.key_data().rsa() {
        let bits = rsa_bits(rsa);
        if bits < MIN_RSA_BITS {
            return invalid(format!(
                "RSA keys need at least {MIN_RSA_BITS} bits, and this one has {bits}. Make a new key, for example with “ssh-keygen -t ed25519”."
            ));
        }
        if bits > MAX_RSA_BITS {
            return invalid(format!("RSA keys can have at most {MAX_RSA_BITS} bits, and this one has {bits}."));
        }
    }
    Ok(ParsedKey {
        normalized: format!("{kind} {data}"),
        comment: parts.collect::<Vec<_>>().join(" "),
        fingerprint: format!("SHA256:{}", STANDARD_NO_PAD.encode(Sha256::digest(&blob))),
    })
}

/// The size of an RSA key in bits, as `ssh-keygen -l` gives it: its
/// modulus's (ssh-key's `key_size` rounds up to whole bytes).
pub(crate) fn rsa_bits(key: &ssh_key::public::RsaPublicKey) -> usize {
    let n = key.n().as_bytes();
    n.first().map_or(0, |&top| n.len() * 8 - top.leading_zeros() as usize)
}

impl Core {
    pub async fn add_ssh_key(&self, user_id: i64, name: &str, key: &str) -> Result<SshKey> {
        let parsed = parse_public_key(key)?;
        let name: String = match one_line(name).as_str() {
            "" if parsed.comment.is_empty() => "SSH key".into(),
            "" => one_line(&parsed.comment).chars().take(MAX_KEY_NAME).collect(),
            n if n.chars().count() > MAX_KEY_NAME => {
                return invalid(format!("Names of keys can be at most {MAX_KEY_NAME} characters long."));
            }
            n => n.into(),
        };
        let mut tx = self.write_tx().await?;
        let (count,): (i64,) =
            sqlx::query_as("SELECT COUNT(*) FROM ssh_keys WHERE user_id = ?1").bind(user_id).fetch_one(&mut *tx).await?;
        if count >= MAX_KEYS {
            return invalid(format!("An account can have at most {MAX_KEYS} SSH keys. Remove one that you don't use."));
        }
        let deploy: Option<(i64,)> = sqlx::query_as("SELECT id FROM deploy_keys WHERE fingerprint = ?1")
            .bind(&parsed.fingerprint)
            .fetch_optional(&mut *tx)
            .await?;
        if deploy.is_some() {
            return invalid("This key is a repository's deploy key. Use another key for your account.");
        }
        let result = sqlx::query_as::<_, SshKey>(
            "INSERT INTO ssh_keys (user_id, name, fingerprint, public_key, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5) RETURNING *",
        )
        .bind(user_id)
        .bind(name)
        .bind(&parsed.fingerprint)
        .bind(&parsed.normalized)
        .bind(now())
        .fetch_one(&mut *tx)
        .await;
        let key = match result {
            Err(sqlx::Error::Database(e)) if e.is_unique_violation() => return invalid("This key is already in use."),
            r => r?,
        };
        tx.commit().await?;
        let what = format!(
            "The SSH key “{}” ({}) was just added to your account on {}. Whoever has it can use your repositories.",
            key.name, key.fingerprint, self.config.site_name
        );
        self.tell_owner_of_access(user_id, "An SSH key was added to your account", &what).await;
        Ok(key)
    }

    pub async fn ssh_keys(&self, user_id: i64) -> Result<Vec<SshKey>> {
        Ok(
            sqlx::query_as("SELECT * FROM ssh_keys WHERE user_id = ?1 ORDER BY created_at")
                .bind(user_id)
                .fetch_all(&self.db)
                .await?,
        )
    }

    pub async fn ssh_key(&self, user_id: i64, key_id: i64) -> Result<Option<SshKey>> {
        Ok(sqlx::query_as("SELECT * FROM ssh_keys WHERE id = ?1 AND user_id = ?2")
            .bind(key_id)
            .bind(user_id)
            .fetch_optional(&self.db)
            .await?)
    }

    pub async fn delete_ssh_key(&self, user_id: i64, key_id: i64) -> Result<()> {
        let done = sqlx::query("DELETE FROM ssh_keys WHERE id = ?1 AND user_id = ?2")
            .bind(key_id)
            .bind(user_id)
            .execute(&self.db)
            .await?;
        if done.rows_affected() == 0 {
            return Err(Error::NotFound);
        }
        Ok(())
    }

    pub async fn ssh_key_exists(&self, fingerprint: &str) -> Result<bool> {
        let row: Option<(i64,)> = sqlx::query_as("SELECT id FROM ssh_keys WHERE fingerprint = ?1")
            .bind(fingerprint)
            .fetch_optional(&self.db)
            .await?;
        Ok(row.is_some())
    }

    /// Whether a key can sign its owner in (so not a disabled account's),
    /// for SSH clients asking which of their keys to sign with.
    pub async fn ssh_key_signs_in(&self, fingerprint: &str) -> Result<bool> {
        let row: Option<(i64,)> = sqlx::query_as(
            "SELECT k.id FROM ssh_keys k JOIN users u ON u.id = k.user_id WHERE k.fingerprint = ?1 AND u.disabled_at IS NULL",
        )
        .bind(fingerprint)
        .fetch_optional(&self.db)
        .await?;
        Ok(row.is_some())
    }

    /// Finds the owner of a key by fingerprint and records that it was used.
    pub async fn user_by_ssh_fingerprint(&self, fingerprint: &str) -> Result<Option<User>> {
        let Some(row) = self.ssh_key_row(fingerprint).await? else {
            return Ok(None);
        };
        let current = now();
        if row.key_last_used_at.is_none_or(|t| current - t >= 60) {
            sqlx::query("UPDATE ssh_keys SET last_used_at = ?2 WHERE id = ?1")
                .bind(row.key_id)
                .bind(current)
                .execute(&self.db)
                .await?;
        }
        Ok(Some(row.user))
    }

    /// Like [`user_by_ssh_fingerprint`](Self::user_by_ssh_fingerprint),
    /// without recording that the key is used.
    pub(crate) async fn ssh_key_owner(&self, fingerprint: &str) -> Result<Option<User>> {
        Ok(self.ssh_key_row(fingerprint).await?.map(|row| row.user))
    }

    async fn ssh_key_row(&self, fingerprint: &str) -> Result<Option<SshAuthRow>> {
        Ok(sqlx::query_as(concat!(
            "SELECT k.id AS key_id, k.last_used_at AS key_last_used_at, ",
            user_columns!(u),
            " FROM ssh_keys k JOIN users u ON u.id = k.user_id
              WHERE k.fingerprint = ?1 AND u.disabled_at IS NULL"
        ))
        .bind(fingerprint)
        .fetch_optional(&self.db)
        .await?)
    }
}

/// A key that signs in, with its owner.
#[derive(sqlx::FromRow)]
struct SshAuthRow {
    key_id: i64,
    key_last_used_at: Option<i64>,
    #[sqlx(flatten)]
    user: User,
}

#[cfg(test)]
mod tests {
    use super::*;

    // Generated with `ssh-keygen -t ed25519`; fingerprint from `ssh-keygen -l`.
    const KEY: &str = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAICJPFh5LMLXpWKF2eX226t5YJwrn6uebhJG4vjuqawds ada@laptop";
    const FINGERPRINT: &str = "SHA256:ToiPQbjHyCmXO/EZaL9k5PIVsPHQExG47zuWe2Y7hxU";

    #[test]
    fn parses_keys() {
        let k = parse_public_key(KEY).unwrap();
        assert_eq!(k.comment, "ada@laptop");
        assert!(k.normalized.ends_with("qawds"));
        assert_eq!(k.fingerprint, FINGERPRINT);

        assert!(parse_public_key(&KEY.replace("ssh-ed25519", "ssh-rsa")).is_err());
        assert!(parse_public_key("ssh-dss AAAA").is_err());
        assert!(parse_public_key("garbage").is_err());
        // The same key with more after it isn't another key.
        let blob = STANDARD.decode(KEY.split(' ').nth(1).unwrap()).unwrap();
        let padded = format!("ssh-ed25519 {}", STANDARD.encode([blob.as_slice(), b"\0\0\0\x01x"].concat()));
        assert!(parse_public_key(&padded).is_err());
    }

    /// An `ssh-rsa` line whose modulus has `bits` bits: not a real key, but
    /// parsing doesn't look further.
    fn rsa_key(bits: usize) -> String {
        let mut n = vec![0xff_u8; bits.div_ceil(8)];
        n[0] >>= n.len() * 8 - bits;
        let mut blob = Vec::new();
        for part in [b"ssh-rsa".to_vec(), vec![1, 0, 1], if n[0] >= 0x80 { [vec![0], n].concat() } else { n }] {
            blob.extend((part.len() as u32).to_be_bytes());
            blob.extend(part);
        }
        format!("ssh-rsa {}", STANDARD.encode(blob))
    }

    #[test]
    fn rsa_keys_need_a_size_that_works() {
        // `ssh-keygen -t rsa -b 1024`, the smallest it makes: 1024 bits by `ssh-keygen -l`.
        let real = "ssh-rsa AAAAB3NzaC1yc2EAAAADAQABAAAAgQC4aKw5etctvPMxjS1fIlaOJHHIuTb9OfwMxQdU5p2rdcQxywhKXczFkBgirZhf6bbqdAXpN+IZPWBhOgXRPynOng2x811O1eBGJnX5bmqlfNDX4pQ/opBm6x447fiYDsqDsm3h6FauVQMcWRWG5uBQJZGrvLRIMWgOtrz+hwxarQ== ada@old";
        assert_eq!(parse_public_key(real).unwrap().fingerprint, "SHA256:rJoJI01leAr2h08gm1FxeRwVpTmDbnRR5mA+xY70qls");
        for bits in [1024, 1025, 3072, 8191, 8192] {
            assert!(parse_public_key(&rsa_key(bits)).is_ok(), "{bits} bits");
        }
        for (bits, says) in [
            (512, "at least 1024 bits, and this one has 512."),
            (1016, "at least 1024 bits, and this one has 1016."),
            (1023, "at least 1024 bits, and this one has 1023."),
            (8193, "at most 8192 bits, and this one has 8193."),
            (16384, "at most 8192 bits, and this one has 16384."),
        ] {
            let err = parse_public_key(&rsa_key(bits)).unwrap_err().to_string();
            assert!(err.contains(says), "{bits} bits: {err}");
        }
    }

    #[tokio::test]
    async fn keys_have_limits() {
        let (core, _dir) = Core::for_tests().await;
        let ada = core.register("ada", "ada@example.com", "password1").await.unwrap();
        let bob = core.register("bob", "bob@example.com", "password1").await.unwrap();
        let long = "x".repeat(MAX_KEY_NAME + 1);
        assert!(core.add_ssh_key(ada.id, &long, KEY).await.unwrap_err().to_string().contains("at most 100 characters"));
        // A comment isn't what somebody chose as the name.
        let (kind_and_data, _) = KEY.rsplit_once(' ').unwrap();
        let key = core.add_ssh_key(ada.id, "", &format!("{kind_and_data} {}", "ä".repeat(5000))).await.unwrap();
        assert_eq!(key.name, "ä".repeat(MAX_KEY_NAME));
        assert_eq!(core.ssh_key(ada.id, key.id).await.unwrap().map(|k| k.id), Some(key.id));
        assert!(core.ssh_key(bob.id, key.id).await.unwrap().is_none());
        for n in 1..MAX_KEYS {
            sqlx::query("INSERT INTO ssh_keys (user_id, name, fingerprint, public_key, created_at) VALUES (?1, 'k', ?2, '', 0)")
                .bind(ada.id)
                .bind(format!("SHA256:{n}"))
                .execute(&core.db)
                .await
                .unwrap();
        }
        let one_more = rsa_key(2048);
        assert!(core.add_ssh_key(ada.id, "more", &one_more).await.unwrap_err().to_string().contains("at most 100 SSH keys"));
        core.add_ssh_key(bob.id, "more", &one_more).await.unwrap();
        core.delete_ssh_key(ada.id, key.id).await.unwrap();
        core.add_ssh_key(ada.id, "again", KEY).await.unwrap();
    }

    #[tokio::test]
    async fn key_lifecycle() {
        let (core, _dir) = Core::for_tests().await;
        let ada = core.register("ada", "ada@example.com", "password1").await.unwrap();
        let bob = core.register("bob", "bob@example.com", "password1").await.unwrap();
        let key = core.add_ssh_key(ada.id, "", KEY).await.unwrap();
        assert_eq!(key.name, "ada@laptop");
        assert!(core.add_ssh_key(bob.id, "dup", KEY).await.is_err());

        let found = core.user_by_ssh_fingerprint(FINGERPRINT).await.unwrap().unwrap();
        assert_eq!(found.id, ada.id);
        assert!(core.ssh_key_signs_in(FINGERPRINT).await.unwrap());
        sqlx::query("UPDATE users SET disabled_at = 1 WHERE id = ?1").bind(ada.id).execute(&core.db).await.unwrap();
        assert!(!core.ssh_key_signs_in(FINGERPRINT).await.unwrap(), "not for a disabled account");
        assert!(core.ssh_key_exists(FINGERPRINT).await.unwrap(), "still taken, for deploy keys");
        sqlx::query("UPDATE users SET disabled_at = NULL WHERE id = ?1").bind(ada.id).execute(&core.db).await.unwrap();
        assert!(core.ssh_keys(ada.id).await.unwrap()[0].last_used_at.is_some());

        assert!(core.delete_ssh_key(bob.id, key.id).await.is_err());
        core.delete_ssh_key(ada.id, key.id).await.unwrap();
        assert!(core.user_by_ssh_fingerprint(FINGERPRINT).await.unwrap().is_none());
    }
}
