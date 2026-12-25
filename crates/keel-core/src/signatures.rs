//! Verified commits: SSH signatures are checked against the SSH keys people
//! added, OpenPGP signatures against their GPG keys. A commit is verified
//! when its signature is good, made with someone's key, and its committer
//! email is that person's (verified) email.

use std::collections::HashMap;
use std::sync::Arc;

use keel_git::{MAX_SIGNATURE_BYTES, Oid, SignedCommit};
use pgp::composed::{Deserializable, DetachedSignature, SignedPublicKey, SignedPublicSubKey};
use pgp::crypto::hash::HashAlgorithm;
use pgp::packet::{Signature, SignatureType, SubpacketData};
use pgp::types::KeyDetails;
use sha2::{Digest, Sha256};

use crate::ssh_keys::MAX_KEYS;
use crate::{Core, Error, Result, invalid, now};

/// Largest GPG key accepted, armored.
const MAX_GPG_KEY: usize = 64 * 1024;
/// Issuer IDs/fingerprints accepted per GPG signature packet.
const MAX_ISSUER_IDS: usize = 4;

#[derive(Clone, Debug, sqlx::FromRow)]
pub struct GpgKey {
    pub id: i64,
    pub user_id: i64,
    /// Of the primary key, upper-case hex.
    pub fingerprint: String,
    /// The key's user ID emails, one per line.
    pub emails: String,
    pub public_key: String,
    pub expires_at: Option<i64>,
    pub created_at: i64,
}

impl GpgKey {
    /// The long key ID, as `gpg` shows it.
    pub fn key_id(&self) -> &str {
        &self.fingerprint[self.fingerprint.len().saturating_sub(16)..]
    }

    pub fn emails(&self) -> impl Iterator<Item = &str> {
        self.emails.lines()
    }
}

/// What an uploaded GPG key holds.
#[derive(Debug, PartialEq, Eq)]
pub struct ParsedGpgKey {
    pub fingerprint: String,
    /// Long key IDs and fingerprints of the primary key and its subkeys.
    pub ids: Vec<String>,
    pub emails: Vec<String>,
    pub expires_at: Option<i64>,
}

/// Parses an ASCII-armored OpenPGP public key, checking its
/// self-signatures (so nobody can tack on someone else's email).
pub fn parse_gpg_key(armored: &str) -> Result<ParsedGpgKey> {
    if armored.len() > MAX_GPG_KEY {
        return invalid("That key is too large.");
    }
    let Ok((key, _)) = SignedPublicKey::from_string(armored.trim()) else {
        return invalid("That doesn’t look like a GPG public key (expected “-----BEGIN PGP PUBLIC KEY BLOCK-----”).");
    };
    if key.verify_bindings().is_err() {
        return invalid("The key’s self-signatures don’t verify.");
    }
    if !key.details.revocation_signatures.is_empty() {
        return invalid("This key has been revoked.");
    }
    let fingerprint = format!("{:X}", key.primary_key.fingerprint());
    let mut ids = vec![hex::encode_upper(key.primary_key.legacy_key_id()), fingerprint.clone()];
    // Signatures from other subkeys are then from an unknown key.
    for sub in key.public_subkeys.iter().filter(|s| subkey_state(s, now()) == SubkeyState::Usable) {
        ids.push(hex::encode_upper(sub.key.legacy_key_id()));
        ids.push(format!("{:X}", sub.key.fingerprint()));
    }
    ids.sort_unstable();
    ids.dedup();
    let mut emails: Vec<String> = key
        .details
        .users
        .iter()
        // An address the key's owner revoked isn't theirs any more.
        .filter(|u| !revoked(&u.signatures))
        .filter_map(|u| {
            let id = String::from_utf8_lossy(u.id.id()).into_owned();
            let email = match (id.rfind('<'), id.rfind('>')) {
                (Some(a), Some(b)) if a < b => id[a + 1..b].to_owned(),
                _ if id.contains('@') && !id.contains(' ') => id,
                _ => return None,
            };
            Some(email.trim().to_lowercase())
        })
        .collect();
    emails.sort_unstable();
    emails.dedup();
    let expires_at = primary_expiry(&key);
    Ok(ParsedGpgKey { fingerprint, ids, emails, expires_at })
}

fn created_at(s: &Signature) -> u64 {
    s.created().map_or(0, |t| u64::from(t.as_secs()))
}

/// Whether the latest of a user ID's self-signatures revokes it.
fn revoked(signatures: &[Signature]) -> bool {
    signatures.iter().max_by_key(|s| created_at(s)).is_some_and(|s| s.typ() == Some(SignatureType::CertRevocation))
}

/// The primary key's latest self-signature (all of them are verified, see
/// `verify_bindings`): it sets the key's current expiry and uses, which
/// replace those of older ones.
fn latest_self_signature(key: &SignedPublicKey) -> Option<&Signature> {
    key.details
        .users
        .iter()
        .flat_map(|u| &u.signatures)
        .filter(|s| s.typ() != Some(SignatureType::CertRevocation))
        .chain(&key.details.direct_signatures)
        .max_by_key(|s| created_at(s))
}

/// When the primary key expires, if it does.
fn primary_expiry(key: &SignedPublicKey) -> Option<i64> {
    let after = latest_self_signature(key)?.key_expiration_time()?.as_secs()?;
    Some(i64::from(key.primary_key.created_at().as_secs()) + i64::from(after))
}

/// Whether the primary key may make signatures: yes, unless its latest
/// self-signature has key flags without signing (a key only for
/// certifying, whose subkeys sign).
fn primary_signs(key: &SignedPublicKey) -> bool {
    let Some(sig) = latest_self_signature(key) else { return true };
    let says = sig.config().is_some_and(|c| c.hashed_subpackets().any(|p| matches!(p.data, SubpacketData::KeyFlags(_))));
    !says || sig.key_flags().sign()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SubkeyState {
    Usable,
    Expired,
    /// Revoked, or not for signing.
    Unusable,
}

/// Whether `sub` can make signatures at time `at`, going by its latest
/// binding signature.
fn subkey_state(sub: &SignedPublicSubKey, at: i64) -> SubkeyState {
    if sub.signatures.iter().any(|s| s.typ() == Some(SignatureType::SubkeyRevocation)) {
        return SubkeyState::Unusable;
    }
    let binding = sub
        .signatures
        .iter()
        .filter(|s| s.typ() == Some(SignatureType::SubkeyBinding))
        .max_by_key(|s| s.created().map(|t| t.as_secs()));
    let Some(binding) = binding else { return SubkeyState::Unusable };
    if !binding.key_flags().sign() {
        return SubkeyState::Unusable;
    }
    let created = i64::from(sub.key.created_at().as_secs());
    match binding.key_expiration_time().and_then(|d| d.as_secs()) {
        Some(d) if at > created + i64::from(d) => SubkeyState::Expired,
        _ => SubkeyState::Usable,
    }
}

/// Whether a signed commit is verified, and if not, why.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Verification {
    pub verified: bool,
    /// GitHub's reason codes: `valid`, `unknown_key`, `invalid`,
    /// `bad_email`, `expired_key`, `unknown_signature_type` or
    /// `malformed_signature`.
    pub reason: &'static str,
    /// `SSH`, `GPG` or `X.509`.
    pub kind: &'static str,
    /// The SSH key's fingerprint or the GPG key's ID.
    pub key: String,
    /// Whose key it is, if keel knows the key.
    pub signer: Option<String>,
    /// Signed with the server's own key, as commits keel makes are: the
    /// site's name.
    pub made_on: Option<String>,
    /// Who committed it, if it's verified. That can be someone else than
    /// its author, whom a commit only names: anyone can write anything there.
    pub by: Option<Committer>,
}

/// Who a signature shows to have made a commit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Committer {
    /// The name of their account: the one that the key belongs to, or that
    /// keel made the commit for.
    pub name: String,
    /// Whether they still have it: keel's commits only have its name and
    /// address from then.
    pub account: bool,
}

impl Verification {
    /// One sentence for people.
    pub fn describe(&self) -> String {
        let signer = self.signer.as_deref().unwrap_or("someone");
        let kind = self.kind;
        let key = &self.key;
        if let Some(site) = self.made_on.as_ref().filter(|_| self.verified) {
            return format!("Made on {site} and signed with its key {key}.");
        }
        match self.reason {
            "valid" => format!("Signed with {signer}’s {kind} key {key}."),
            "unknown_key" => format!("Signed with {kind} key {key}, which nobody here has added."),
            "invalid" => format!("The {kind} signature doesn’t match the commit."),
            "bad_email" if kind == "GPG" => format!(
                "Signed with {signer}’s {kind} key {key}, but the committer email isn’t their verified email, or isn’t on the key."
            ),
            "bad_email" => format!("Signed with {signer}’s {kind} key {key}, but the committer email isn’t their verified email."),
            "expired_key" => format!("Signed with {signer}’s {kind} key {key} after it expired."),
            "expired_signature" => format!("Signed with {signer}’s {kind} key {key}, but the signature has expired since."),
            "unknown_signature_type" => format!("Signed with an {kind} signature, which keel doesn’t check."),
            _ => "The signature can’t be read.".to_owned(),
        }
    }
}

/// Whether signatures check out against keys, by commit and key (SSH: the
/// fingerprint; GPG: the stored key's version, see
/// [`SignatureCache::parsed_gpg_key`]): which can't change, and the
/// cryptography is the slow part (RSA especially). `Some` holds the key ID
/// that made a good signature. Who owns a key, and their email, are looked
/// up each time.
pub(crate) struct SignatureCache {
    verifications: moka::sync::Cache<(Oid, String), Option<String>>,
    /// Parsed GPG keys, by version.
    gpg_keys: moka::sync::Cache<String, Option<Arc<SignedPublicKey>>>,
}

/// Entries kept before Moka evicts oldest/least-used items.
const SIGNATURE_CACHE_SIZE: u64 = 50_000;
const GPG_KEY_CACHE_SIZE: u64 = 10_000;

impl Default for SignatureCache {
    fn default() -> Self {
        Self {
            verifications: moka::sync::Cache::new(SIGNATURE_CACHE_SIZE),
            gpg_keys: moka::sync::Cache::new(GPG_KEY_CACHE_SIZE),
        }
    }
}

impl SignatureCache {
    fn get_or(&self, commit: Oid, key: &str, check: impl FnOnce() -> Option<String>) -> Option<String> {
        let id = (commit, key.to_owned());
        if let Some(found) = self.verifications.get(&id) {
            return found;
        }
        let result = check();
        self.verifications.insert(id, result.clone());
        result
    }

    /// A stored GPG key's version, which it and the results checked with it
    /// are cached by, and the key parsed. The version is a digest of the key
    /// as stored, not its fingerprint: people update a key by deleting it
    /// and adding its new export, with the same fingerprint but a new
    /// expiry, new subkeys or revoked ones.
    fn parsed_gpg_key(&self, armored: &str) -> (String, Option<Arc<SignedPublicKey>>) {
        let version = hex::encode(Sha256::digest(armored.as_bytes()));
        if let Some(cached) = self.gpg_keys.get(&version) {
            return (version, cached);
        }
        let parsed = SignedPublicKey::from_string(armored).ok().map(|(k, _)| Arc::new(k));
        self.gpg_keys.insert(version.clone(), parsed.clone());
        (version, parsed)
    }
}

/// A signature, parsed enough to know which key to look for.
enum Parsed {
    Ssh { sig: ssh_key::SshSig, fingerprint: String },
    Gpg { sig: DetachedSignature, ids: Vec<String> },
    X509,
    Malformed(&'static str),
}

fn is_strong_pgp_hash(alg: Option<HashAlgorithm>) -> bool {
    matches!(
        alg,
        Some(
            HashAlgorithm::Sha256
                | HashAlgorithm::Sha384
                | HashAlgorithm::Sha512
                | HashAlgorithm::Sha224
                | HashAlgorithm::Sha3_256
                | HashAlgorithm::Sha3_512
        )
    )
}

fn parse_signature(signature: &[u8]) -> Parsed {
    if signature.len() > MAX_SIGNATURE_BYTES {
        return Parsed::Malformed("GPG");
    }
    if signature.starts_with(b"-----BEGIN SSH SIGNATURE-----") {
        let Ok(sig) = ssh_key::SshSig::from_pem(signature) else { return Parsed::Malformed("SSH") };
        let fingerprint = sig.public_key().fingerprint(ssh_key::HashAlg::Sha256).to_string();
        Parsed::Ssh { sig: padded_rsa(sig), fingerprint }
    } else if signature.starts_with(b"-----BEGIN PGP SIGNATURE-----") {
        let Ok((sig, _)) = DetachedSignature::from_armor_single(signature) else { return Parsed::Malformed("GPG") };
        if sig.signature.typ() != Some(SignatureType::Binary) || !is_strong_pgp_hash(sig.signature.hash_alg()) {
            return Parsed::Malformed("GPG");
        }
        let mut ids: Vec<String> = Vec::new();
        for f in sig.signature.issuer_fingerprint() {
            if ids.len() >= MAX_ISSUER_IDS {
                break;
            }
            let s = format!("{f:X}");
            if !ids.contains(&s) {
                ids.push(s);
            }
        }
        for id in sig.signature.issuer_key_id() {
            if ids.len() >= MAX_ISSUER_IDS {
                break;
            }
            let s = hex::encode_upper(id);
            if !ids.contains(&s) {
                ids.push(s);
            }
        }
        Parsed::Gpg { sig, ids }
    } else if signature.starts_with(b"-----BEGIN SIGNED MESSAGE-----") {
        Parsed::X509
    } else {
        Parsed::Malformed("GPG")
    }
}

/// An RSA signature shorter than its key, padded with leading zeros to the
/// key's length. The rsa crate checks only signatures of exactly that
/// length, but some signers leave out leading zero bytes, which one
/// signature in 128 to 256 has (depending on the key): gpg-agent as SSH
/// agent does, in GnuPG 2.4 and older.
/// OpenSSH pads them the same way, so git's own check (`ssh-keygen -Y
/// verify`) finds them good.
fn padded_rsa(sig: ssh_key::SshSig) -> ssh_key::SshSig {
    let Some(key) = sig.public_key().rsa() else { return sig };
    let len = crate::ssh_keys::rsa_bits(key).div_ceil(8);
    let data = sig.signature().as_bytes();
    // `SshSig::new` can't keep a reserved field; OpenSSH leaves it empty.
    if !matches!(sig.algorithm(), ssh_key::Algorithm::Rsa { .. }) || data.len() >= len || !sig.reserved().is_empty() {
        return sig;
    }
    let data = [vec![0; len - data.len()], data.to_vec()].concat();
    ssh_key::Signature::new(sig.algorithm(), data)
        .and_then(|s| ssh_key::SshSig::new(sig.public_key().clone(), sig.namespace(), sig.hash_alg(), s))
        .unwrap_or(sig)
}

/// Checks a GPG signature against a stored key; the long key ID of the
/// (sub)key that made it if it's good.
fn check_gpg(sig: &DetachedSignature, ids: &[String], key: &SignedPublicKey, payload: &[u8]) -> Option<String> {
    let matches = |id: pgp::types::KeyId, fp: pgp::types::Fingerprint| {
        ids.iter().any(|i| *i == hex::encode_upper(id) || *i == format!("{fp:X}"))
    };
    if matches(key.primary_key.legacy_key_id(), key.primary_key.fingerprint()) {
        return sig.verify(&key.primary_key, payload).ok().map(|()| hex::encode_upper(key.primary_key.legacy_key_id()));
    }
    let sub = key.public_subkeys.iter().find(|s| matches(s.key.legacy_key_id(), s.key.fingerprint()))?;
    sig.verify(&sub.key, payload).ok().map(|()| hex::encode_upper(sub.key.legacy_key_id()))
}

impl Core {
    pub async fn add_gpg_key(&self, user_id: i64, armored: &str) -> Result<GpgKey> {
        let owned = armored.to_owned();
        let parsed = tokio::task::spawn_blocking(move || parse_gpg_key(&owned))
            .await
            .map_err(anyhow::Error::from)??;
        let mut tx = self.write_tx().await?;
        let (count,): (i64,) =
            sqlx::query_as("SELECT COUNT(*) FROM gpg_keys WHERE user_id = ?1").bind(user_id).fetch_one(&mut *tx).await?;
        if count >= MAX_KEYS {
            return invalid(format!("An account can have at most {MAX_KEYS} GPG keys. Remove one that you don't use."));
        }
        let key = sqlx::query_as::<_, GpgKey>(
            "INSERT INTO gpg_keys (user_id, fingerprint, emails, public_key, expires_at, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6) RETURNING *",
        )
        .bind(user_id)
        .bind(&parsed.fingerprint)
        .bind(parsed.emails.join("\n"))
        .bind(armored.trim())
        .bind(parsed.expires_at)
        .bind(now())
        .fetch_one(&mut *tx)
        .await;
        let key = match key {
            Err(sqlx::Error::Database(e)) if e.is_unique_violation() => return invalid("This key is already in use."),
            k => k?,
        };
        for id in &parsed.ids {
            let added = sqlx::query("INSERT INTO gpg_key_ids (key_id, gpg_key_id) VALUES (?1, ?2)")
                .bind(id)
                .bind(key.id)
                .execute(&mut *tx)
                .await;
            match added {
                Err(sqlx::Error::Database(e)) if e.is_unique_violation() => {
                    return invalid("A subkey of this key is already in use.");
                }
                r => r?,
            };
        }
        tx.commit().await?;
        let what = format!(
            "The GPG key {} was just added to your account on {}. Commits signed with it show as yours.",
            key.key_id(),
            self.config.site_name
        );
        self.tell_owner_of_access(user_id, "A GPG key was added to your account", &what).await;
        Ok(key)
    }

    pub async fn gpg_keys(&self, user_id: i64) -> Result<Vec<GpgKey>> {
        Ok(sqlx::query_as("SELECT * FROM gpg_keys WHERE user_id = ?1 ORDER BY created_at, id")
            .bind(user_id)
            .fetch_all(&self.db)
            .await?)
    }

    pub async fn gpg_key(&self, user_id: i64, key_id: i64) -> Result<Option<GpgKey>> {
        Ok(sqlx::query_as("SELECT * FROM gpg_keys WHERE id = ?1 AND user_id = ?2")
            .bind(key_id)
            .bind(user_id)
            .fetch_optional(&self.db)
            .await?)
    }

    pub async fn delete_gpg_key(&self, user_id: i64, key_id: i64) -> Result<()> {
        let done = sqlx::query("DELETE FROM gpg_keys WHERE id = ?1 AND user_id = ?2")
            .bind(key_id)
            .bind(user_id)
            .execute(&self.db)
            .await?;
        if done.rows_affected() == 0 {
            return Err(Error::NotFound);
        }
        Ok(())
    }

    /// Checks the signatures of those of `ids` (commits of `repo_id`) that
    /// are signed.
    pub async fn verify_commits(&self, repo_id: i64, ids: Vec<Oid>) -> Result<HashMap<Oid, Verification>> {
        let (mut found, mut left) = (HashMap::new(), ids);
        while !left.is_empty() {
            let (signed, more) = self
                .git(repo_id, move |g| {
                    let (signed, read) = g.signed_commits(&left)?;
                    Ok((signed, left.split_off(read)))
                })
                .await?;
            left = more;
            found.extend(self.verify_signed(signed).await?);
        }
        Ok(found)
    }

    /// Checks signatures read from a repository.
    pub(crate) async fn verify_signed(&self, signed: Vec<SignedCommit>) -> Result<HashMap<Oid, Verification>> {
        if signed.is_empty() {
            return Ok(HashMap::new());
        }
        // Parse armored/PEM signatures off the async executor threads.
        let parsed: Vec<(SignedCommit, Parsed)> = tokio::task::spawn_blocking(move || {
            signed
                .into_iter()
                .map(|s| {
                    let p = parse_signature(&s.signature);
                    (s, p)
                })
                .collect()
        })
        .await
        .map_err(anyhow::Error::from)?;

        let mut unique_fps: Vec<&str> = Vec::new();
        let mut unique_ids: Vec<&str> = Vec::new();
        for (_, p) in &parsed {
            match p {
                Parsed::Ssh { fingerprint, .. } if fingerprint != &self.signing_key.fingerprint => {
                    if !unique_fps.contains(&fingerprint.as_str()) {
                        unique_fps.push(fingerprint.as_str());
                    }
                }
                Parsed::Gpg { ids, .. } => {
                    for id in ids {
                        if !unique_ids.contains(&id.as_str()) {
                            unique_ids.push(id.as_str());
                        }
                    }
                }
                _ => {}
            }
        }
        let mut ssh_owners: HashMap<String, String> = HashMap::new();
        if !unique_fps.is_empty() {
            let fps_json = serde_json::to_string(&unique_fps).map_err(anyhow::Error::from)?;
            let rows: Vec<(String, String)> = sqlx::query_as(
                "SELECT DISTINCT k.fingerprint, u.username
                 FROM json_each(?1) j
                 JOIN ssh_keys k ON k.fingerprint = j.value
                 JOIN users u ON u.id = k.user_id
                 WHERE u.disabled_at IS NULL",
            )
            .bind(&fps_json)
            .fetch_all(&self.db)
            .await?;
            for (fp, owner) in rows {
                ssh_owners.insert(fp, owner);
            }
        }
        let mut gpg_keys: HashMap<String, GpgKeyRow> = HashMap::new();
        if !unique_ids.is_empty() {
            let ids_json = serde_json::to_string(&unique_ids).map_err(anyhow::Error::from)?;
            let rows: Vec<(String, String, String, String, Option<i64>, String)> = sqlx::query_as(
                "SELECT i.key_id, u.username, k.fingerprint, k.public_key, k.expires_at, k.emails
                 FROM json_each(?1) j
                 JOIN gpg_key_ids i ON i.key_id = j.value
                 JOIN gpg_keys k ON k.id = i.gpg_key_id
                 JOIN users u ON u.id = k.user_id
                 WHERE u.disabled_at IS NULL",
            )
            .bind(&ids_json)
            .fetch_all(&self.db)
            .await?;
            for (kid, owner, fp, pk, exp, emails) in rows {
                gpg_keys.entry(kid).or_insert((owner, fp, pk, exp, emails));
            }
        }
        // The cryptography, off the async threads.
        let cache = self.signature_cache.clone();
        let server = (self.signing_key.fingerprint.clone(), self.config.site_name.clone());
        let checked: Vec<(Oid, String, String, Verification)> = tokio::task::spawn_blocking(move || {
            // By fingerprint, as the keys were all read at once (one stored
            // key each): each is parsed once, however many commits it signed.
            let mut keys = HashMap::new();
            parsed
                .into_iter()
                .map(|(s, p)| {
                    let v = check(&s, p, &server, &ssh_owners, &gpg_keys, &mut keys, &cache);
                    (s.id, s.committer_name, s.committer_email.to_lowercase(), v)
                })
                .collect()
        })
        .await
        .map_err(anyhow::Error::from)?;
        // Good signatures also need the committer to be the key's owner
        // (keel vouches for the commits it made itself).
        let emails: Vec<&str> = checked.iter().filter(|(_, _, _, v)| v.verified).map(|(_, _, e, _)| e.as_str()).collect();
        let owners = self.commit_authors(&emails).await?;
        Ok(checked
            .into_iter()
            .map(|(id, name, email, mut v)| {
                let owner = owners.get(&email);
                if v.verified && v.made_on.is_none() && owner != v.signer.as_ref() {
                    v.verified = false;
                    v.reason = "bad_email";
                }
                if v.verified {
                    // Keel writes the account's name into commits it makes.
                    let name = v.signer.clone().unwrap_or(name);
                    v.by = Some(Committer { account: owner == Some(&name), name });
                }
                (id, v)
            })
            .collect())
    }
}

/// A stored GPG key: owner, fingerprint, the key, when it expires, and its
/// emails (one per line).
type GpgKeyRow = (String, String, String, Option<i64>, String);

fn check(
    s: &SignedCommit,
    parsed: Parsed,
    (server_key, site): &(String, String),
    ssh_owners: &HashMap<String, String>,
    gpg_keys: &HashMap<String, GpgKeyRow>,
    parsed_keys: &mut HashMap<String, (String, Option<Arc<SignedPublicKey>>)>,
    cache: &SignatureCache,
) -> Verification {
    let unverified = |reason, kind, key: String, signer: Option<&String>| Verification {
        verified: false,
        reason,
        kind,
        key,
        signer: signer.cloned(),
        made_on: None,
        by: None,
    };
    match parsed {
        Parsed::Malformed(kind) => unverified("malformed_signature", kind, String::new(), None),
        Parsed::X509 => unverified("unknown_signature_type", "X.509", String::new(), None),
        Parsed::Ssh { sig, fingerprint } if fingerprint == *server_key => {
            let good = cache.get_or(s.id, &fingerprint, || {
                let key = ssh_key::PublicKey::from(sig.public_key().clone());
                key.verify("git", &s.payload, &sig).ok().map(|()| String::new())
            });
            match good {
                Some(_) => Verification {
                    verified: true,
                    reason: "valid",
                    kind: "SSH",
                    key: fingerprint,
                    signer: None,
                    made_on: Some(site.clone()),
                    by: None,
                },
                None => unverified("invalid", "SSH", fingerprint, None),
            }
        }
        Parsed::Ssh { sig, fingerprint } => {
            let Some(owner) = ssh_owners.get(&fingerprint) else {
                return unverified("unknown_key", "SSH", fingerprint, None);
            };
            let good = cache.get_or(s.id, &fingerprint, || {
                let key = ssh_key::PublicKey::from(sig.public_key().clone());
                key.verify("git", &s.payload, &sig).ok().map(|()| String::new())
            });
            match good {
                Some(_) => Verification {
                    verified: true,
                    reason: "valid",
                    kind: "SSH",
                    key: fingerprint,
                    signer: Some(owner.clone()),
                    made_on: None,
                    by: None,
                },
                None => unverified("invalid", "SSH", fingerprint, Some(owner)),
            }
        }
        Parsed::Gpg { sig, ids } => {
            let shown = ids.iter().find(|i| i.len() == 16).or(ids.first()).cloned().unwrap_or_default();
            let Some((owner, fingerprint, armored, expires_at, emails)) = ids.iter().find_map(|i| gpg_keys.get(i)) else {
                return unverified("unknown_key", "GPG", shown, None);
            };
            let (version, key) =
                parsed_keys.entry(fingerprint.clone()).or_insert_with(|| cache.parsed_gpg_key(armored));
            let key = key.as_deref();
            let checked = cache.get_or(s.id, version, || key.and_then(|k| check_gpg(&sig, &ids, k, &s.payload)));
            let Some(key_id) = checked else {
                return unverified("invalid", "GPG", shown, Some(owner));
            };
            let current = now();
            let Some(created) = sig.signature.created() else {
                return unverified("invalid", "GPG", key_id, Some(owner));
            };
            let at = i64::from(created.as_secs());
            if let Some(secs) = sig.signature.signature_expiration_time().and_then(|d| d.as_secs())
                && at.saturating_add(i64::from(secs)) < current
            {
                return unverified("expired_signature", "GPG", key_id, Some(owner));
            }
            // By the key as it is now (keys stored by older versions have
            // an expiry taken from any self-signature, not the latest).
            if key.map_or(*expires_at, primary_expiry).is_some_and(|expires| at > expires) {
                return unverified("expired_key", "GPG", key_id, Some(owner));
            }
            let Some(key) = key else { return unverified("invalid", "GPG", key_id, Some(owner)) };
            let subkey = key.public_subkeys.iter().find(|sub| hex::encode_upper(sub.key.legacy_key_id()) == key_id);
            let signer_created = match subkey {
                // Subkeys stored before keel checked them, or that expired
                // or were revoked since.
                Some(sub) => match subkey_state(sub, at) {
                    SubkeyState::Unusable => return unverified("invalid", "GPG", key_id, Some(owner)),
                    SubkeyState::Expired => return unverified("expired_key", "GPG", key_id, Some(owner)),
                    SubkeyState::Usable => i64::from(sub.key.created_at().as_secs()),
                },
                None if hex::encode_upper(key.primary_key.legacy_key_id()) == key_id && primary_signs(key) => {
                    i64::from(key.primary_key.created_at().as_secs())
                }
                // A primary key only for certifying, or a key that's no
                // longer part of this one.
                None => return unverified("invalid", "GPG", key_id, Some(owner)),
            };
            // A signature dated before its key was created has a false date.
            if at < signer_created {
                return unverified("invalid", "GPG", key_id, Some(owner));
            }
            // As GitHub: the key must be for the committer's email.
            if !emails.lines().any(|e| e == s.committer_email.to_lowercase()) {
                return unverified("bad_email", "GPG", key_id, Some(owner));
            }
            Verification {
                verified: true,
                reason: "valid",
                kind: "GPG",
                key: key_id,
                signer: Some(owner.clone()),
                made_on: None,
                by: None,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;
    use std::process::Command;

    fn run(dir: &Path, env: &[(&str, &Path)], args: &[&str]) -> String {
        let out = Command::new(args[0])
            .args(&args[1..])
            .current_dir(dir)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_COMMITTER_NAME", "Ada")
            .env("GIT_AUTHOR_NAME", "Ada")
            .envs(env.iter().map(|(k, v)| (*k, *v)))
            .output()
            .unwrap();
        assert!(out.status.success(), "{args:?}: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    }

    #[tokio::test]
    async fn verifying() {
        let (core, _dir) = Core::for_tests().await;
        let ada = core.register("ada", "ada@example.com", "password1").await.unwrap();
        let bob = core.register("bob", "bob@example.com", "password1").await.unwrap();
        let repo = core.create_repo(&ada, "engine", "", false).await.unwrap();
        let work = tempfile::tempdir().unwrap();
        let w = work.path();
        let as_ada = [("GIT_COMMITTER_EMAIL", Path::new("ada@example.com"))];
        let as_bob = [("GIT_COMMITTER_EMAIL", Path::new("bob@example.com"))];
        run(w, &[], &["git", "init", "-q", "-b", "main"]);
        run(w, &[], &["git", "config", "user.email", "ada@example.com"]);
        run(w, &[], &["ssh-keygen", "-q", "-t", "ed25519", "-N", "", "-C", "ada", "-f", "key"]);
        run(w, &[], &["git", "config", "gpg.format", "ssh"]);
        run(w, &[], &["git", "config", "user.signingkey", w.join("key.pub").to_str().unwrap()]);
        // `extra`: `git -c` options, and whether to sign.
        let commit = |env: &[(&str, &Path)], extra: &[&str], msg: &str| {
            let (config, sign) = extra.split_at(extra.len().saturating_sub(1));
            let mut args = vec!["git"];
            args.extend(config);
            args.extend(["commit", "-q", "--allow-empty", "-m", msg]);
            args.extend(sign);
            run(w, env, &args);
            Oid::from_str(&run(w, &[], &["git", "rev-parse", "HEAD"])).unwrap()
        };
        let unsigned = commit(&as_ada, &[], "unsigned");
        let ssh = commit(&as_ada, &["-S"], "ssh");
        let ssh_bob = commit(&as_bob, &["-S"], "ssh, committed as bob");
        // Same signature, different message.
        let raw = run(w, &[], &["git", "cat-file", "commit", &ssh.to_string()]);
        std::fs::write(w.join("forged"), raw.replace("\n\nssh", "\n\nforged") + "\n").unwrap();
        let forged = Oid::from_str(&run(w, &[], &["git", "hash-object", "-t", "commit", "-w", "forged"])).unwrap();
        run(w, &[], &["git", "branch", "forged", &forged.to_string()]);

        // GPG, if it's installed.
        let gnupg = tempfile::tempdir_in("/tmp").unwrap();
        let home = [("GNUPGHOME", gnupg.path())];
        let gpg = Command::new("gpg").arg("--version").output().is_ok();
        let mut gpg_commit = None;
        let mut gpg_key = String::new();
        // Signed with a subkey revoked since, and with a key for another
        // email.
        let mut more = Vec::new();
        let (mut sub_key, mut sub_id, mut work_key) = (String::new(), String::new(), String::new());
        if gpg {
            let gen_key = |uid: &str, usage: &str| {
                run(w, &home, &["gpg", "--batch", "--quiet", "--passphrase", "", "--quick-gen-key", uid, "ed25519", usage, "never"]);
            };
            gen_key("Ada <ada@example.com>", "sign");
            gpg_key = run(w, &home, &["gpg", "--armor", "--export", "ada@example.com"]);
            let env = [as_ada[0], home[0]];
            let sign_with = |key: &str, msg: &str| {
                let key = format!("user.signingkey={key}");
                commit(&env, &["-c", "gpg.format=openpgp", "-c", &key, "-S"], msg)
            };
            gpg_commit = Some(sign_with("ada@example.com", "gpg"));

            gen_key("Sub <sub@example.com>", "cert");
            let colons = run(w, &home, &["gpg", "--list-keys", "--with-colons", "sub@example.com"]);
            let field = |kind: &str, n: usize| {
                colons.lines().find(|l| l.starts_with(kind)).unwrap().split(':').nth(n).unwrap().to_owned()
            };
            let fpr = field("fpr", 9);
            run(w, &home, &["gpg", "--batch", "--quiet", "--passphrase", "", "--quick-add-key", &fpr, "ed25519", "sign", "never"]);
            let colons = run(w, &home, &["gpg", "--list-keys", "--with-colons", "sub@example.com"]);
            sub_id = colons.lines().find(|l| l.starts_with("sub")).unwrap().split(':').nth(4).unwrap().to_owned();
            more.push(sign_with(&format!("{sub_id}!"), "revoked subkey"));
            let mut revoke = Command::new("gpg")
                .args(["--batch", "--yes", "--command-fd", "0", "--pinentry-mode", "loopback", "--passphrase", ""])
                .args(["--edit-key", &fpr])
                .env("GNUPGHOME", gnupg.path())
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .unwrap();
            std::io::Write::write_all(&mut revoke.stdin.take().unwrap(), b"key 1\nrevkey\ny\n0\n\ny\nsave\n").unwrap();
            assert!(revoke.wait().unwrap().success());
            sub_key = run(w, &home, &["gpg", "--armor", "--export", "sub@example.com"]);

            gen_key("Ada <ada@work.example>", "sign");
            work_key = run(w, &home, &["gpg", "--armor", "--export", "ada@work.example"]);
            more.push(sign_with("ada@work.example", "work key"));
        }
        let remote = core.repo_path(&repo);
        run(w, &[], &["git", "push", "-q", remote.to_str().unwrap(), "main", "forged"]);

        let mut ids = vec![unsigned, ssh, ssh_bob, forged];
        ids.extend(gpg_commit);
        ids.extend(&more);
        let reasons = |found: &HashMap<Oid, Verification>| -> Vec<&'static str> {
            ids.iter().map(|id| found.get(id).map_or("unsigned", |v| v.reason)).collect()
        };
        let found = core.verify_commits(repo.id, ids.clone()).await.unwrap();
        let mut want = vec!["unsigned", "unknown_key", "unknown_key", "unknown_key"];
        if gpg {
            want.extend(["unknown_key"; 3]);
        }
        assert_eq!(reasons(&found), want);

        core.add_ssh_key(ada.id, "laptop", &std::fs::read_to_string(w.join("key.pub")).unwrap()).await.unwrap();
        if gpg {
            let key = core.add_gpg_key(ada.id, &gpg_key).await.unwrap();
            assert_eq!(key.emails().collect::<Vec<_>>(), ["ada@example.com"]);
            assert_eq!(key.expires_at, None);
            assert!(core.add_gpg_key(bob.id, &gpg_key).await.is_err(), "taken");
            // The revoked subkey isn't recorded.
            assert!(!parse_gpg_key(&sub_key).unwrap().ids.contains(&sub_id));
            core.add_gpg_key(ada.id, &sub_key).await.unwrap();
            core.add_gpg_key(ada.id, &work_key).await.unwrap();
        }
        let found = core.verify_commits(repo.id, ids.clone()).await.unwrap();
        let mut want = vec!["unsigned", "valid", "bad_email", "invalid"];
        if gpg {
            want.extend(["valid", "unknown_key", "bad_email"]);
        }
        assert_eq!(reasons(&found), want);
        if gpg {
            // As keys stored by older versions have it.
            let (key,): (i64,) = sqlx::query_as("SELECT id FROM gpg_keys WHERE emails = 'sub@example.com'")
                .fetch_one(&core.db)
                .await
                .unwrap();
            sqlx::query("INSERT INTO gpg_key_ids (key_id, gpg_key_id) VALUES (?1, ?2)")
                .bind(&sub_id)
                .bind(key)
                .execute(&core.db)
                .await
                .unwrap();
            let found = core.verify_commits(repo.id, more.clone()).await.unwrap();
            assert_eq!(found[&more[0]].reason, "invalid");
        }
        let v = &found[&ssh];
        assert!(v.verified);
        assert_eq!((v.kind, v.signer.as_deref()), ("SSH", Some("ada")));
        assert_eq!(v.by, Some(Committer { name: "ada".into(), account: true }));
        assert!(found.values().all(|v| v.verified == v.by.is_some()));
        assert!(v.describe().starts_with("Signed with ada’s SSH key SHA256:"), "{}", v.describe());
        if let Some(id) = gpg_commit {
            assert_eq!((found[&id].kind, found[&id].key.len()), ("GPG", 16));
            let _ = Command::new("gpgconf").args(["--kill", "gpg-agent"]).env("GNUPGHOME", gnupg.path()).status();
        }

        // Disabled accounts' keys don't verify.
        sqlx::query("UPDATE users SET disabled_at = 1 WHERE id = ?1").bind(ada.id).execute(&core.db).await.unwrap();
        let found = core.verify_commits(repo.id, vec![ssh]).await.unwrap();
        assert_eq!(found[&ssh].reason, "unknown_key");
        sqlx::query("UPDATE users SET disabled_at = NULL WHERE id = ?1").bind(ada.id).execute(&core.db).await.unwrap();

        // Removing the key unverifies.
        let gpg_keys = core.gpg_keys(ada.id).await.unwrap();
        for k in gpg_keys {
            core.delete_gpg_key(ada.id, k.id).await.unwrap();
        }
        assert!(parse_gpg_key("nonsense").is_err());
    }

    /// Made by gpg-agent 2.4.9 as SSH agent, with `ssh-keygen -Y sign -n git`
    /// and a 1024-bit RSA key: 127 bytes, its leading zero byte left out.
    const AGENT_KEY: &str = "ssh-rsa AAAAB3NzaC1yc2EAAAADAQABAAAAgQCrSOmzcl008EcQSuF5iQK9TPES3l6aw7iL60N7t+U3VkhII1r6t5fQy7tnc8AfZSMgcsWBKEN0XHhv1zT7V1TYSKnpMZOmpbIiRg74Drw4+7lN71q172WWwVgf1dIDlbdQcOwXJRv3DN2eAPM7Ri2CwQSJgn+2oxOvQJjslHNSVQ==";
    const AGENT_SIGNED: &str = "tree 0000\nmessage 23\n";
    const AGENT_SIGNATURE: &str = concat!(
        "-----BEGIN SSH SIGNATURE-----\n",
        "U1NIU0lHAAAAAQAAAJcAAAAHc3NoLXJzYQAAAAMBAAEAAACBAKtI6bNyXTTwRxBK4XmJAr\n",
        "1M8RLeXprDuIvrQ3u35TdWSEgjWvq3l9DLu2dzwB9lIyByxYEoQ3RceG/XNPtXVNhIqekx\n",
        "k6alsiJGDvgOvDj7uU3vWrXvZZbBWB/V0gOVt1Bw7BclG/cM3Z4A8ztGLYLBBImCf7ajE6\n",
        "9AmOyUc1JVAAAAA2dpdAAAAAAAAAAGc2hhNTEyAAAAkwAAAAxyc2Etc2hhMi01MTIAAAB/\n",
        "MZgMOEc64huBSm0GLjfuRu9z/Po5isGz+/2GQOU+hoD2TN0Exu7zEYiql2PTFeLfmfcb0E\n",
        "sSOlpVWZTY3wmzy/2YtmhOm1ch/C0PoOfPgyu5/fVrF8eCXMarq2igs29axgdlhBUQ+tnK\n",
        "rdHZuJ+oOQNbDTIlJIgZpl+/sockfA==\n",
        "-----END SSH SIGNATURE-----\n",
    );

    #[test]
    fn short_rsa_signatures_are_padded() {
        let good = |sig: &ssh_key::SshSig, signed: &str| {
            ssh_key::PublicKey::from(sig.public_key().clone()).verify("git", signed.as_bytes(), sig).is_ok()
        };
        let as_made = ssh_key::SshSig::from_pem(AGENT_SIGNATURE).unwrap();
        assert_eq!(as_made.signature().as_bytes().len(), 127);
        assert!(!good(&as_made, AGENT_SIGNED), "the rsa crate takes only signatures as long as the key");

        let Parsed::Ssh { sig, fingerprint } = parse_signature(AGENT_SIGNATURE.as_bytes()) else { panic!("not SSH") };
        assert_eq!(fingerprint, crate::parse_public_key(AGENT_KEY).unwrap().fingerprint);
        assert_eq!(sig.signature().as_bytes().len(), 128);
        assert!(good(&sig, AGENT_SIGNED));
        assert!(!good(&sig, "tree 0000\nmessage 24\n"));
    }

    /// A key's expiry, addresses and uses come from its latest
    /// self-signatures.
    #[test]
    fn gpg_keys_as_they_are_now() {
        if Command::new("gpg").arg("--version").output().is_err() {
            return;
        }
        let gnupg = tempfile::tempdir().unwrap();
        let home = [("GNUPGHOME", gnupg.path())];
        const T0: i64 = 1_700_000_000;
        let gpg = |at: i64, args: &[&str]| {
            let time = format!("{at}!");
            let mut all = vec!["gpg", "--batch", "--quiet", "--passphrase", "", "--pinentry-mode", "loopback"];
            all.extend(["--faked-system-time", &time]);
            all.extend_from_slice(args);
            run(gnupg.path(), &home, &all)
        };
        gpg(T0, &["--quick-gen-key", "Ada <ada@example.com>", "ed25519", "sign", "2y"]);
        let colons = gpg(T0, &["--list-keys", "--with-colons", "ada@example.com"]);
        let fpr = colons.lines().find(|l| l.starts_with("fpr")).unwrap().split(':').nth(9).unwrap().to_owned();
        gpg(T0 + 10, &["--quick-add-uid", &fpr, "Ada <ada@old.example>"]);
        // Later the expiry was brought forward, and the old address revoked.
        gpg(T0 + 20, &["--quick-set-expire", &fpr, "1y"]);
        gpg(T0 + 30, &["--quick-revoke-uid", &fpr, "Ada <ada@old.example>"]);
        let armored = gpg(T0 + 40, &["--armor", "--export", &fpr]);
        let parsed = parse_gpg_key(&armored).unwrap();
        assert_eq!(parsed.emails, ["ada@example.com"]);
        assert_eq!(parsed.expires_at, Some(T0 + 20 + 365 * 86400));
        let (key, _) = SignedPublicKey::from_string(&armored).unwrap();
        assert!(primary_signs(&key));

        // A primary key only for certifying doesn't sign.
        gpg(T0, &["--quick-gen-key", "Cert <cert@example.com>", "ed25519", "cert", "never"]);
        let (key, _) = SignedPublicKey::from_string(&gpg(T0, &["--armor", "--export", "cert@example.com"])).unwrap();
        assert!(!primary_signs(&key));
        assert_eq!(primary_expiry(&key), None);
        let _ = Command::new("gpgconf").args(["--kill", "gpg-agent"]).env("GNUPGHOME", gnupg.path()).status();
    }

    /// People update a GPG key by deleting it and adding its new export,
    /// with the same fingerprint: its new expiry and subkeys count at once.
    #[tokio::test]
    async fn updated_gpg_keys() {
        if Command::new("gpg").arg("--version").output().is_err() {
            return;
        }
        let (core, _dir) = Core::for_tests().await;
        let ada = core.register("ada", "ada@example.com", "password1").await.unwrap();
        let bea = core.register("bea", "bea@example.com", "password1").await.unwrap();
        let repo = core.create_repo(&ada, "engine", "", false).await.unwrap();
        let work = tempfile::tempdir().unwrap();
        let w = work.path();
        let gnupg = tempfile::tempdir_in("/tmp").unwrap();
        let home = [("GNUPGHOME", gnupg.path())];
        run(w, &[], &["git", "init", "-q", "-b", "main"]);
        run(w, &[], &["git", "config", "user.email", "ada@example.com"]);
        // The keys change in the past, at `t0` and a day later; the commits
        // are signed now.
        let t0 = now() - 10 * 86400;
        let gpg_at = |at: i64, args: &[&str]| {
            let time = format!("{at}!");
            let mut all = vec!["gpg", "--batch", "--quiet", "--passphrase", "", "--pinentry-mode", "loopback"];
            all.extend(["--faked-system-time", &time]);
            all.extend_from_slice(args);
            run(w, &home, &all)
        };
        let gpg = |args: &[&str]| {
            let mut all = vec!["gpg"];
            all.extend_from_slice(args);
            run(w, &home, &all)
        };
        let fingerprint = |uid: &str| {
            let colons = gpg(&["--list-keys", "--with-colons", uid]);
            colons.lines().find(|l| l.starts_with("fpr")).unwrap().split(':').nth(9).unwrap().to_owned()
        };
        let sign = |email: &str, key: &str, msg: &str| {
            let env = [("GIT_COMMITTER_EMAIL", Path::new(email)), home[0]];
            let key = format!("user.signingkey={key}");
            let args =
                ["git", "-c", "gpg.format=openpgp", "-c", &key, "commit", "-q", "--allow-empty", "-m", msg, "-S"];
            run(w, &env, &args);
            Oid::from_str(&run(w, &[], &["git", "rev-parse", "HEAD"])).unwrap()
        };

        // Ada's primary key only certifies, a subkey signs, and the key
        // expired after two days. A day in, she extended it and added a
        // second signing subkey.
        gpg_at(t0, &["--quick-gen-key", "Ada <ada@example.com>", "ed25519", "cert", "2d"]);
        let fpr = fingerprint("ada@example.com");
        gpg_at(t0, &["--quick-add-key", &fpr, "ed25519", "sign", "never"]);
        let expiring = gpg(&["--armor", "--export", &fpr]);
        gpg_at(t0 + 86400, &["--quick-set-expire", &fpr, "1y"]);
        gpg_at(t0 + 86400, &["--quick-add-key", &fpr, "ed25519", "sign", "never"]);
        let extended = gpg(&["--armor", "--export", &fpr]);
        let colons = gpg(&["--list-keys", "--with-colons", &fpr]);
        let subkeys: Vec<&str> =
            colons.lines().filter(|l| l.starts_with("sub:")).map(|l| l.split(':').nth(4).unwrap()).collect();
        let by_first = sign("ada@example.com", &format!("{}!", subkeys[0]), "first subkey");
        let by_second = sign("ada@example.com", &format!("{}!", subkeys[1]), "second subkey");
        // The same signature also naming the second subkey as its issuer:
        // that part isn't signed, so anyone can add it.
        let raw = run(w, &[], &["git", "cat-file", "commit", &by_first.to_string()]);
        let end = "-----END PGP SIGNATURE-----";
        let (headers, rest) = raw.split_once("gpgsig ").unwrap();
        let (armored, message) = rest.split_once(end).unwrap();
        let armored = format!("{armored}{end}").replace("\n ", "\n");
        let (mut sig, _) = DetachedSignature::from_armor_single(armored.as_bytes()).unwrap();
        let second: [u8; 8] = hex::decode(subkeys[1]).unwrap().try_into().unwrap();
        let issuer = pgp::packet::Subpacket::regular(SubpacketData::IssuerKeyId(second.into())).unwrap();
        sig.signature.unhashed_subpacket_push(issuer).unwrap();
        let armored = sig.to_armored_string(pgp::composed::ArmorOptions::default()).unwrap();
        let crafted = format!("{headers}gpgsig {}{message}\n", armored.trim_end().replace('\n', "\n "));
        std::fs::write(w.join("crafted"), crafted).unwrap();
        let naming_second =
            Oid::from_str(&run(w, &[], &["git", "hash-object", "-t", "commit", "-w", "crafted"])).unwrap();
        run(w, &[], &["git", "branch", "crafted", &naming_second.to_string()]);
        // Then she revoked the first subkey.
        let mut revoke = Command::new("gpg")
            .args(["--batch", "--yes", "--command-fd", "0", "--pinentry-mode", "loopback", "--passphrase", ""])
            .args(["--edit-key", &fpr])
            .env("GNUPGHOME", gnupg.path())
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        std::io::Write::write_all(&mut revoke.stdin.take().unwrap(), b"key 1\nrevkey\ny\n0\n\ny\nsave\n").unwrap();
        assert!(revoke.wait().unwrap().success());
        let revoked = gpg(&["--armor", "--export", &fpr]);

        // Bea's key never expired, until a day in she made it expire the
        // day after.
        gpg_at(t0, &["--quick-gen-key", "Bea <bea@example.com>", "ed25519", "sign", "never"]);
        let unexpiring = gpg(&["--armor", "--export", "bea@example.com"]);
        let by_bea = sign("bea@example.com", "bea@example.com", "bea");
        gpg_at(t0 + 86400, &["--quick-set-expire", &fingerprint("bea@example.com"), "1d"]);
        let shortened = gpg(&["--armor", "--export", "bea@example.com"]);
        let _ = Command::new("gpgconf").args(["--kill", "gpg-agent"]).env("GNUPGHOME", gnupg.path()).status();
        run(w, &[], &["git", "push", "-q", core.repo_path(&repo).to_str().unwrap(), "main", "crafted"]);

        async fn update(core: &Core, user_id: i64, armored: &str) {
            for key in core.gpg_keys(user_id).await.unwrap() {
                core.delete_gpg_key(user_id, key.id).await.unwrap();
            }
            core.add_gpg_key(user_id, armored).await.unwrap();
        }
        let ids = [by_first, naming_second, by_second, by_bea];
        let reasons = async || {
            let found = core.verify_commits(repo.id, ids.to_vec()).await.unwrap();
            ids.iter().map(|id| found[id].reason).collect::<Vec<_>>()
        };
        update(&core, ada.id, &expiring).await;
        update(&core, bea.id, &unexpiring).await;
        assert_eq!(reasons().await, ["expired_key", "expired_key", "unknown_key", "valid"]);
        update(&core, ada.id, &extended).await;
        update(&core, bea.id, &shortened).await;
        assert_eq!(reasons().await, ["valid", "valid", "valid", "expired_key"]);
        // The revoked subkey's signatures don't verify, even naming the
        // other one.
        update(&core, ada.id, &revoked).await;
        assert_eq!(reasons().await, ["unknown_key", "invalid", "valid", "expired_key"]);
    }
}
