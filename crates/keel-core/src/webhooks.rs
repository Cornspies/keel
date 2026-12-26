//! Webhooks: repository events POSTed as JSON to other services.
//!
//! When something happens, a delivery with the finished payload is queued
//! in the database for every interested hook (see `activity.rs`); a
//! background worker (the `keel-hooks` crate) sends due deliveries and
//! records the outcome, retrying failures with backoff. Queued deliveries
//! survive restarts.

use std::net::IpAddr;

use sha2::{Digest, Sha256};

use crate::mirrors::{account, json_ids};
use crate::secrets::Purpose;
use crate::{Core, Error, Result, conflict, invalid, now};

/// Events a hook can subscribe to, with what they cover.
pub const WEBHOOK_EVENTS: &[(&str, &str)] = &[
    ("push", "Pushes to branches and tags, including their creation and deletion"),
    ("issues", "Issues opened, closed, reopened, edited, labeled or assigned"),
    ("issue_comment", "Comments on issues and pull requests"),
    ("pull_request", "Pull requests opened, closed, merged, reopened, edited, labeled, assigned, updated or deleted"),
    ("pull_request_review", "Pull request approvals and change requests"),
    ("pull_request_review_comment", "Comments on lines of a pull request's diff"),
    ("status", "Commit statuses set by CI and other services"),
    ("release", "Releases published, edited or deleted"),
    ("gollum", "Wiki pages created or edited"),
    ("star", "Repositories starred or unstarred"),
    ("repository", "Repositories archived or unarchived"),
    ("project", "Project boards created, edited, closed, reopened or deleted"),
    ("project_column", "Board columns created, renamed, moved or deleted"),
    ("project_card", "Cards added to, moved on, edited on or removed from boards"),
];

/// Retry delays after each failed attempt; after the last one the delivery
/// is given up.
const RETRY_DELAYS: &[i64] = &[30, 120, 600, 3600];
/// Deliveries kept per hook for the log, and how much they may say (each
/// has the whole text of an issue and a comment, say).
const KEEP_DELIVERIES: i64 = 100;
const KEEP_BYTES: i64 = 8 << 20;
/// The same for those that wait for one hook. What comes on top isn't sent.
const MAX_PENDING_DELIVERIES: i64 = 500;
const MAX_PENDING_BYTES: i64 = 16 << 20;
/// Why a delivery wasn't sent, or not again.
const TOO_MANY_WAITED: &str = "Too many deliveries were waiting for this webhook already.";
const SWITCHED_OFF: &str = "The webhook was switched off.";
/// Maximum webhooks allowed per repository or organization.
const MAX_WEBHOOKS: i64 = 20;
/// How long a claimed delivery is reserved for its attempt.
const LEASE_SECS: i64 = 120;

/// What a hook belongs to: a repository, or an organization (whose hooks
/// get the events of all its repositories).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HookOwner {
    Repo(i64),
    Org(i64),
}

#[derive(Clone, Debug, sqlx::FromRow)]
pub struct Webhook {
    pub id: i64,
    pub repo_id: Option<i64>,
    pub org_id: Option<i64>,
    pub url: String,
    pub secret: String,
    /// Comma-separated event names, or `*`.
    pub events: String,
    pub active: bool,
    pub created_at: i64,
}

impl Webhook {
    pub fn owner(&self) -> HookOwner {
        match (self.repo_id, self.org_id) {
            (Some(repo), _) => HookOwner::Repo(repo),
            (None, org) => HookOwner::Org(org.unwrap_or_default()),
        }
    }

    pub fn wants(&self, event: &str) -> bool {
        event == "ping" || self.events == "*" || self.events.split(',').any(|e| e == event)
    }

    pub fn event_list(&self) -> Vec<String> {
        event_list_of(&self.events)
    }
}

/// Summary row for webhook listings, omitting encrypted secrets.
#[derive(Clone, Debug, sqlx::FromRow)]
pub struct WebhookSummary {
    pub id: i64,
    pub url: String,
    pub events: String,
    pub active: bool,
    pub last_status: Option<String>,
    pub last_attempts: Option<i64>,
}

impl WebhookSummary {
    pub fn event_list(&self) -> Vec<String> {
        event_list_of(&self.events)
    }
}

fn event_list_of(events: &str) -> Vec<String> {
    if events == "*" {
        return WEBHOOK_EVENTS.iter().map(|(e, _)| (*e).to_owned()).collect();
    }
    events.split(',').filter(|e| !e.is_empty()).map(str::to_owned).collect()
}

#[derive(Clone, Debug, sqlx::FromRow)]
pub struct Delivery {
    pub id: i64,
    pub hook_id: i64,
    pub guid: String,
    pub event: String,
    pub action: String,
    pub payload: String,
    /// `pending`, `ok` or `failed`.
    pub status: String,
    pub attempts: i64,
    pub next_attempt_at: i64,
    pub response_status: Option<i64>,
    pub response_body: Option<String>,
    /// Why there was no answer, or no attempt.
    pub error: Option<String>,
    pub duration_ms: Option<i64>,
    pub created_at: i64,
    pub delivered_at: Option<i64>,
}

/// What happened when a delivery was attempted.
#[derive(Clone, Debug)]
pub struct Attempt {
    /// HTTP status, if a response arrived.
    pub status: Option<u16>,
    /// The start of the response body.
    pub body: String,
    /// Why there was no (successful) response.
    pub error: Option<String>,
    pub duration_ms: i64,
}

impl Attempt {
    pub fn succeeded(&self) -> bool {
        self.error.is_none() && self.status.is_some_and(|s| (200..300).contains(&s))
    }
}

/// `sha256=<hex HMAC-SHA256 of body>`, the `X-Hub-Signature-256` format.
pub fn sign(secret: &str, body: &[u8]) -> String {
    const BLOCK: usize = 64;
    let mut key = [0u8; BLOCK];
    if secret.len() > BLOCK {
        key[..32].copy_from_slice(&Sha256::digest(secret.as_bytes()));
    } else {
        key[..secret.len()].copy_from_slice(secret.as_bytes());
    }
    let pad = |byte: u8| key.map(|k| k ^ byte);
    let inner = Sha256::new().chain_update(pad(0x36)).chain_update(body).finalize();
    let outer = Sha256::new().chain_update(pad(0x5c)).chain_update(inner).finalize();
    format!("sha256={}", hex::encode(outer))
}

/// Which addresses webhooks, mirrors and imports may connect to.
#[derive(Clone, Debug, Default)]
pub struct Outbound {
    /// Private addresses too (`--webhook-allow-private`).
    pub allow_private: bool,
    /// Never these (`--block-outbound`), e.g. the server's own addresses.
    pub blocked: Vec<crate::Network>,
}

impl Outbound {
    pub fn allows(&self, ip: IpAddr) -> bool {
        (self.allow_private || !is_private_ip(ip)) && !self.blocked.iter().any(|n| n.contains(ip))
    }
}

impl crate::Config {
    pub fn outbound(&self) -> Outbound {
        Outbound { allow_private: self.webhook_allow_private, blocked: self.blocked_networks.clone() }
    }
}

/// Whether an address is one webhooks may not reach unless private targets
/// are allowed: loopback, private networks, link-local, and the like.
pub fn is_private_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let [a, b, c, _] = v4.octets();
            v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_broadcast()
                || v4.is_documentation()
                || a == 0
                || (a == 100 && (64..128).contains(&b)) // carrier-grade NAT
                || (a, b, c) == (192, 0, 0) // IETF protocol assignments
                || (a, b, c) == (192, 88, 99) // 6to4 relays (deprecated)
                || (a == 198 && (18..20).contains(&b)) // benchmarking
                || v4.octets() == [168, 63, 129, 16] // what manages virtual machines on Azure, for those only
                || a >= 224 // multicast and reserved
        }
        IpAddr::V6(v6) => {
            let s = v6.segments();
            let [.., a, b, c, d] = v6.octets();
            let embedded = |a, b, c, d| is_private_ip(IpAddr::V4(std::net::Ipv4Addr::new(a, b, c, d)));
            if let Some(v4) = v6.to_ipv4_mapped() {
                return is_private_ip(IpAddr::V4(v4));
            }
            v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || (s[0] & 0xfe00) == 0xfc00 // unique local
                || (s[0] & 0xffc0) == 0xfe80 // link-local
                || (s[0] & 0xffc0) == 0xfec0 // site-local (deprecated)
                || s[..6] == [0; 6] && embedded(a, b, c, d) // IPv4-compatible
                || s[..6] == [0x64, 0xff9b, 0, 0, 0, 0] && embedded(a, b, c, d) // NAT64
                || s[..3] == [0x64, 0xff9b, 1] // local-use NAT64
                || s[0] == 0x2002 && embedded((s[1] >> 8) as u8, s[1] as u8, (s[2] >> 8) as u8, s[2] as u8) // 6to4
                || s[..2] == [0x2001, 0] // Teredo
                || s[..2] == [0x2001, 0xdb8] // documentation
                || s[0] == 0x3fff && s[1] < 0x1000 // documentation (3fff::/20)
                || s[..3] == [0x2001, 2, 0] // benchmarking
                || s[0] == 0x2001 && matches!(s[1] & 0xfff0, 0x10 | 0x20) // ORCHID
                || s[..4] == [0x100, 0, 0, 0] // discard-only
        }
    }
}

/// Whether URL parsers take `host` for an IPv4 address (the URL standard's
/// "ends in a number"). They accept more forms than `IpAddr` does: `127.1`,
/// `0x7f.0.0.1`, `2130706433`.
pub(crate) fn ends_in_number(host: &str) -> bool {
    let last = host.strip_suffix('.').unwrap_or(host).rsplit('.').next().unwrap_or_default();
    let hex = last.strip_prefix("0x").or_else(|| last.strip_prefix("0X"));
    (!last.is_empty() && last.bytes().all(|b| b.is_ascii_digit())) || hex.is_some_and(|h| h.bytes().all(|b| b.is_ascii_hexdigit()))
}

fn raw_authority_host(url: &str) -> Option<&str> {
    let (_, rest) = url.split_once("://")?;
    let authority = rest.split(['/', '?', '#']).next()?;
    let hostport = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
    Some(match hostport.strip_prefix('[') {
        Some(v6) => v6.split(']').next().unwrap_or_default(),
        None => hostport.rsplit_once(':').map_or(hostport, |(h, _)| h),
    })
}

fn origin_tuple(url: &str) -> Option<(String, String, u16)> {
    let parsed = url::Url::parse(url).ok()?;
    let host = parsed.host_str()?.to_ascii_lowercase();
    let port = parsed.port_or_known_default()?;
    Some((parsed.scheme().to_owned(), host, port))
}

/// Whether two addresses lead to the same server, or the `new` one there by
/// https instead of http.
fn same_server(old: &str, new: &str) -> bool {
    let (Some(old), Some(new)) = (origin_tuple(old), origin_tuple(new)) else { return false };
    let secured = ((old.0.as_str(), old.2), (new.0.as_str(), new.2)) == (("http", 80), ("https", 443));
    old == new || (secured && old.1 == new.1)
}

/// Checks a hook URL as far as possible without resolving it (delivery
/// checks resolved addresses again), and returns its canonical URL string.
fn validate_url(url: &str, outbound: &Outbound) -> Result<String> {
    let allow_private = outbound.allow_private;
    let url = url.trim();
    if url.len() > 2048 || url.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return invalid("That doesn't look like a valid URL.");
    }
    let Some(raw_host) = raw_authority_host(url) else {
        return invalid("Webhook URLs start with http:// or https://.");
    };
    if raw_host.is_empty() {
        return invalid("That doesn't look like a valid URL.");
    }
    // Reject non-canonical IPv4 spellings before `url::Url` normalizes them.
    if ends_in_number(raw_host) && raw_host.parse::<std::net::Ipv4Addr>().is_err() {
        return invalid("Write IP addresses as four numbers, like 192.0.2.10.");
    }
    let parsed = url::Url::parse(url).map_err(|_| Error::Invalid("That doesn't look like a valid URL.".into()))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return invalid("Webhook URLs start with http:// or https://.");
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return invalid("Leave credentials out of the webhook URL.");
    }
    match parsed.host() {
        Some(url::Host::Ipv4(v4)) => {
            let ip = IpAddr::V4(v4);
            if !allow_private && is_private_ip(ip) {
                return invalid(
                    "Webhooks can't reach private or local addresses on this server \
                     (the administrator can allow it with --webhook-allow-private).",
                );
            }
            if !outbound.allows(ip) {
                return invalid("Webhooks can't reach that address on this server.");
            }
        }
        Some(url::Host::Ipv6(v6)) => {
            let ip = IpAddr::V6(v6);
            if !allow_private && is_private_ip(ip) {
                return invalid(
                    "Webhooks can't reach private or local addresses on this server \
                     (the administrator can allow it with --webhook-allow-private).",
                );
            }
            if !outbound.allows(ip) {
                return invalid("Webhooks can't reach that address on this server.");
            }
        }
        Some(url::Host::Domain(host)) => {
            let lower = host.to_ascii_lowercase();
            if !allow_private && (lower == "localhost" || lower.ends_with(".localhost")) {
                return invalid(
                    "Webhooks can't reach private or local addresses on this server \
                     (the administrator can allow it with --webhook-allow-private).",
                );
            }
        }
        None => return invalid("That doesn't look like a valid URL."),
    }
    Ok(parsed.into())
}

fn validate_events(events: &[String]) -> Result<String> {
    if events.is_empty() {
        return invalid("Choose at least one event.");
    }
    if events.iter().any(|e| !WEBHOOK_EVENTS.iter().any(|(name, _)| name == e)) {
        return invalid("Unknown event.");
    }
    if events.len() == WEBHOOK_EVENTS.len() {
        return Ok("*".into());
    }
    Ok(events.join(","))
}

pub(crate) fn new_guid() -> String {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).expect("system randomness");
    bytes[6] = (bytes[6] & 0x0f) | 0x40; // UUID version 4
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let h = hex::encode(bytes);
    format!("{}-{}-{}-{}-{}", &h[..8], &h[8..12], &h[12..16], &h[16..20], &h[20..])
}

macro_rules! delivery_columns {
    () => {
        "id, hook_id, guid, event, action, payload, status, attempts, next_attempt_at, response_status,
         response_body, error, duration_ms, created_at, delivered_at"
    };
}

/// SQL for the ids of the hooks that are for one of the `$busy`
/// [accounts](account) (a JSON list of ids).
macro_rules! hooks_of {
    ($busy:literal) => {
        concat!(
            "(SELECT w.id FROM webhooks w LEFT JOIN repositories r ON r.id = w.repo_id
                  JOIN users u ON u.id = COALESCE(w.org_id, r.owner_id)
              WHERE ",
            account!(),
            " IN (SELECT value FROM json_each(",
            $busy,
            ")))"
        )
    };
}

impl Core {
    /// The hooks of a repository or an organization.
    pub async fn webhooks(&self, owner: HookOwner) -> Result<Vec<Webhook>> {
        let (repo, org) = match owner {
            HookOwner::Repo(id) => (Some(id), None),
            HookOwner::Org(id) => (None, Some(id)),
        };
        let hooks: Vec<Webhook> = sqlx::query_as("SELECT * FROM webhooks WHERE repo_id IS ?1 AND org_id IS ?2 ORDER BY id")
            .bind(repo)
            .bind(org)
            .fetch_all(&self.db)
            .await?;
        hooks.into_iter().map(|h| self.reveal_hook(h)).collect()
    }

    /// Lightweight summary list for webhook settings UI (omits secrets and
    /// fetches latest delivery status without N+1 queries).
    pub async fn webhooks_summary(&self, owner: HookOwner) -> Result<Vec<WebhookSummary>> {
        let (repo, org) = match owner {
            HookOwner::Repo(id) => (Some(id), None),
            HookOwner::Org(id) => (None, Some(id)),
        };
        Ok(sqlx::query_as(
            "SELECT w.id, w.url, w.events, w.active,
                    (SELECT d.status FROM webhook_deliveries d WHERE d.hook_id = w.id ORDER BY d.id DESC LIMIT 1) AS last_status,
                    (SELECT d.attempts FROM webhook_deliveries d WHERE d.hook_id = w.id ORDER BY d.id DESC LIMIT 1) AS last_attempts
             FROM webhooks w
             WHERE w.repo_id IS ?1 AND w.org_id IS ?2
             ORDER BY w.id",
        )
        .bind(repo)
        .bind(org)
        .fetch_all(&self.db)
        .await?)
    }

    /// Decrypts a hook's secret, as loaded from the database.
    fn reveal_hook(&self, mut hook: Webhook) -> Result<Webhook> {
        hook.secret = self.unseal(Purpose::Webhook, &hook.secret)?;
        Ok(hook)
    }

    /// The active hooks that want `event` when it happens in a repository:
    /// its own and its organization's. Asked before anything is put
    /// together for them, as most repositories have none.
    pub(crate) async fn hooks_wanting(&self, repo_id: i64, event: &str) -> Result<Vec<Webhook>> {
        let hooks: Vec<Webhook> = sqlx::query_as(
            "SELECT * FROM webhooks WHERE repo_id = ?1
                OR org_id = (SELECT owner_id FROM repositories WHERE id = ?1)
             ORDER BY id",
        )
        .bind(repo_id)
        .fetch_all(&self.db)
        .await?;
        hooks.into_iter().filter(|h| h.active && h.wants(event)).map(|h| self.reveal_hook(h)).collect()
    }

    pub async fn webhook(&self, owner: HookOwner, id: i64) -> Result<Option<Webhook>> {
        Ok(self.webhooks(owner).await?.into_iter().find(|h| h.id == id))
    }

    /// Creates a hook and queues a `ping` delivery to it.
    pub async fn create_webhook(
        &self,
        owner: HookOwner,
        url: &str,
        secret: &str,
        events: &[String],
        active: bool,
    ) -> Result<Webhook> {
        let canonical = validate_url(url, &self.config.outbound())?;
        let events = validate_events(events)?;
        let (repo, org) = match owner {
            HookOwner::Repo(id) => (Some(id), None),
            HookOwner::Org(id) => (None, Some(id)),
        };
        let sealed = self.seal(Purpose::Webhook, secret.trim())?;
        let mut tx = self.write_tx().await?;
        let (count,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM webhooks WHERE repo_id IS ?1 AND org_id IS ?2")
            .bind(repo)
            .bind(org)
            .fetch_one(&mut *tx)
            .await?;
        if count >= MAX_WEBHOOKS {
            return invalid(format!("At most {MAX_WEBHOOKS} webhooks can be added."));
        }
        let (id,): (i64,) = sqlx::query_as(
            "INSERT INTO webhooks (repo_id, org_id, url, secret, events, active, created_at)
             VALUES (?1, ?7, ?2, ?3, ?4, ?5, ?6) RETURNING id",
        )
        .bind(repo)
        .bind(&canonical)
        .bind(sealed)
        .bind(events)
        .bind(active)
        .bind(now())
        .bind(org)
        .fetch_one(&mut *tx)
        .await?;
        tx.commit().await?;
        let hook = self.webhook(owner, id).await?.ok_or(Error::NotFound)?;
        self.enqueue_ping(&hook).await?;
        Ok(hook)
    }

    /// Changes a hook. Without a `secret` it keeps the one that it has. If
    /// its address leads to another server from now on, that has to be given
    /// again, or removed (with an empty one): signed with it, deliveries say
    /// something about it. What waits for a hook that's switched off isn't
    /// sent any more.
    pub async fn update_webhook(
        &self,
        hook: &Webhook,
        url: &str,
        secret: Option<&str>,
        events: &[String],
        active: bool,
    ) -> Result<()> {
        let canonical = validate_url(url, &self.config.outbound())?;
        let events = validate_events(events)?;
        if secret.is_none() && !hook.secret.is_empty() && !same_server(&hook.url, &canonical) {
            return invalid("That address leads to another server, so enter the secret again, or remove it.");
        }
        let secret = secret.map(|s| self.seal(Purpose::Webhook, s.trim())).transpose()?;
        let mut tx = self.write_tx().await?;
        sqlx::query(
            "UPDATE webhooks SET url = ?2, secret = COALESCE(?3, secret), events = ?4, active = ?5 WHERE id = ?1",
        )
        .bind(hook.id)
        .bind(&canonical)
        .bind(secret)
        .bind(events)
        .bind(active)
        .execute(&mut *tx)
        .await?;
        if !active {
            sqlx::query("UPDATE webhook_deliveries SET status = 'failed', error = ?2 WHERE hook_id = ?1 AND status = 'pending'")
                .bind(hook.id)
                .bind(SWITCHED_OFF)
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        Ok(())
    }

    pub async fn delete_webhook(&self, hook: &Webhook) -> Result<()> {
        sqlx::query("DELETE FROM webhooks WHERE id = ?1").bind(hook.id).execute(&self.db).await?;
        Ok(())
    }

    fn check_throttle(&self, kind: u8, id: i64) -> Result<()> {
        if self.webhook_throttle.contains_key(&(kind, id)) {
            return invalid("Please wait a few seconds before trying again.");
        }
        self.webhook_throttle.insert((kind, id), ());
        Ok(())
    }

    /// Queues a `ping` to check that a hook is reachable (rate-limited).
    pub async fn ping_webhook(&self, hook: &Webhook) -> Result<()> {
        self.ensure_room(hook.id).await?;
        self.check_throttle(0, hook.id)?;
        self.enqueue_ping(hook).await
    }

    async fn enqueue_ping(&self, hook: &Webhook) -> Result<()> {
        let kind = match hook.owner() {
            HookOwner::Repo(_) => "Repository",
            HookOwner::Org(_) => "Organization",
        };
        let mut payload = serde_json::json!({
            "zen": "Keep it simple.",
            "hook_id": hook.id,
            "hook": { "id": hook.id, "type": kind, "active": hook.active, "events": hook.event_list(),
                      "config": { "url": hook.url, "content_type": "json" } },
        });
        match hook.owner() {
            HookOwner::Repo(id) => payload["repository"] = serde_json::json!(self.repo_by_id(id).await?.map(|r| self.repo_json(&r))),
            HookOwner::Org(id) => payload["organization"] = serde_json::json!(self.user_by_id(id).await?.map(|o| self.user_json(&o))),
        }
        self.insert_delivery(hook.id, "ping", "", &payload.to_string()).await
    }

    /// Queues `payload` for every active hook of the repository (or its
    /// organization) that wants `event`.
    pub(crate) async fn enqueue_webhooks(&self, repo_id: i64, event: &str, action: &str, payload: &serde_json::Value) -> Result<()> {
        let hooks = self.hooks_wanting(repo_id, event).await?;
        self.enqueue_for(&hooks, event, action, payload).await
    }

    /// For events of an organization itself (its boards), not of one of
    /// its repositories: its own hooks only.
    pub(crate) async fn enqueue_org_webhooks(&self, org_id: i64, event: &str, action: &str, payload: &serde_json::Value) -> Result<()> {
        let hooks = self.webhooks(HookOwner::Org(org_id)).await?;
        self.enqueue_for(&hooks, event, action, payload).await
    }

    pub(crate) async fn enqueue_for(&self, hooks: &[Webhook], event: &str, action: &str, payload: &serde_json::Value) -> Result<()> {
        let hooks: Vec<_> = hooks.iter().filter(|h| h.active && h.wants(event)).collect();
        if hooks.is_empty() {
            return Ok(());
        }
        let body = payload.to_string();
        for hook in hooks {
            self.insert_delivery(hook.id, event, action, &body).await?;
        }
        Ok(())
    }

    /// Whether as many deliveries wait for a hook as may.
    async fn is_queue_full(&self, hook_id: i64) -> Result<bool> {
        let (pending, bytes): (i64, i64) = sqlx::query_as(
            "SELECT COUNT(*), COALESCE(SUM(octet_length(payload)), 0) FROM webhook_deliveries
             WHERE hook_id = ?1 AND status = 'pending'",
        )
        .bind(hook_id)
        .fetch_one(&self.db)
        .await?;
        Ok(pending >= MAX_PENDING_DELIVERIES || bytes >= MAX_PENDING_BYTES)
    }

    /// For deliveries that somebody asks for.
    async fn ensure_room(&self, hook_id: i64) -> Result<()> {
        if self.is_queue_full(hook_id).await? {
            return conflict("Too many deliveries are waiting for this webhook already. Try again once its server answers.");
        }
        Ok(())
    }

    /// Queues a delivery. If too many wait already, it's only written down,
    /// so that people see that it's missing and can have it sent later.
    async fn insert_delivery(&self, hook_id: i64, event: &str, action: &str, payload: &str) -> Result<()> {
        let missed = self.is_queue_full(hook_id).await?;
        let now = now();
        sqlx::query(
            "INSERT INTO webhook_deliveries (hook_id, guid, event, action, payload, next_attempt_at, created_at, status, error)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?6, ?7, ?8)",
        )
        .bind(hook_id)
        .bind(new_guid())
        .bind(event)
        .bind(action)
        .bind(payload)
        .bind(now)
        .bind(if missed { "failed" } else { "pending" })
        .bind(missed.then_some(TOO_MANY_WAITED))
        .execute(&self.db)
        .await?;
        // Keep the log bounded (but never drop what's still queued).
        sqlx::query(
            "DELETE FROM webhook_deliveries WHERE hook_id = ?1 AND status != 'pending' AND id <= (
                SELECT id FROM (
                    SELECT id, row_number() OVER newest AS n, SUM(octet_length(payload)) OVER newest AS bytes
                    FROM webhook_deliveries WHERE hook_id = ?1 WINDOW newest AS (ORDER BY id DESC))
                WHERE n > ?2 OR bytes > ?3 ORDER BY id DESC LIMIT 1)",
        )
        .bind(hook_id)
        .bind(KEEP_DELIVERIES)
        .bind(KEEP_BYTES)
        .execute(&self.db)
        .await?;
        self.hook_wakeup.notify_one();
        Ok(())
    }

    pub async fn deliveries(&self, hook_id: i64, limit: i64) -> Result<Vec<Delivery>> {
        Ok(sqlx::query_as(concat!(
            "SELECT ",
            delivery_columns!(),
            " FROM webhook_deliveries WHERE hook_id = ?1 ORDER BY id DESC LIMIT ?2"
        ))
        .bind(hook_id)
        .bind(limit)
        .fetch_all(&self.db)
        .await?)
    }

    pub async fn delivery(&self, hook_id: i64, id: i64) -> Result<Option<Delivery>> {
        Ok(sqlx::query_as(concat!(
            "SELECT ",
            delivery_columns!(),
            " FROM webhook_deliveries WHERE hook_id = ?1 AND id = ?2"
        ))
        .bind(hook_id)
        .bind(id)
        .fetch_optional(&self.db)
        .await?)
    }

    /// Queues a delivery again, as a new delivery with the same payload
    /// (rate-limited).
    pub async fn redeliver(&self, delivery: &Delivery) -> Result<()> {
        self.ensure_room(delivery.hook_id).await?;
        self.check_throttle(1, delivery.id)?;
        self.insert_delivery(delivery.hook_id, &delivery.event, &delivery.action, &delivery.payload).await
    }

    // -- For the delivery worker ------------------------------------------

    /// Wakes the delivery worker when something is queued.
    pub fn hook_wakeup(&self) -> std::sync::Arc<tokio::sync::Notify> {
        self.hook_wakeup.clone()
    }

    /// Reserves the due delivery that has waited longest for sending, except
    /// those for the accounts `busy`: with its hook, and which account it's
    /// for (see [`account!`]).
    pub async fn claim_delivery(&self, busy: &[i64]) -> Result<Option<(Delivery, Webhook, i64)>> {
        #[derive(sqlx::FromRow)]
        struct For {
            #[sqlx(flatten)]
            hook: Webhook,
            account: i64,
        }
        let busy = json_ids(busy)?;
        loop {
            let next: Option<(i64,)> = sqlx::query_as(concat!(
                "SELECT id FROM webhook_deliveries WHERE status = 'pending' AND next_attempt_at <= ?1 AND hook_id NOT IN ",
                hooks_of!("?2"),
                " ORDER BY next_attempt_at LIMIT 1"
            ))
            .bind(now())
            .bind(&busy)
            .fetch_optional(&self.db)
            .await?;
            let Some((id,)) = next else { return Ok(None) };
            let claimed: Option<Delivery> = sqlx::query_as(concat!(
                "UPDATE webhook_deliveries SET next_attempt_at = ?2 + ?3 WHERE id = ?1 AND status = 'pending' AND next_attempt_at <= ?2
                 RETURNING ",
                delivery_columns!()
            ))
            .bind(id)
            .bind(now())
            .bind(LEASE_SECS)
            .fetch_optional(&self.db)
            .await?;
            // Unless its hook was switched off or deleted just now.
            let Some(delivery) = claimed else { continue };
            let hook: Option<For> = sqlx::query_as(concat!(
                "SELECT w.*, ",
                account!(),
                " AS account FROM webhooks w LEFT JOIN repositories r ON r.id = w.repo_id
                      JOIN users u ON u.id = COALESCE(w.org_id, r.owner_id)
                 WHERE w.id = ?1"
            ))
            .bind(delivery.hook_id)
            .fetch_optional(&self.db)
            .await?;
            if let Some(For { hook, account }) = hook {
                return Ok(Some((delivery, self.reveal_hook(hook)?, account)));
            }
        }
    }

    /// When the next queued delivery is due, if any, except those for the
    /// accounts `busy`.
    pub async fn next_delivery_due(&self, busy: &[i64]) -> Result<Option<i64>> {
        let (due,): (Option<i64>,) = sqlx::query_as(concat!(
            "SELECT MIN(next_attempt_at) FROM webhook_deliveries WHERE status = 'pending' AND hook_id NOT IN ",
            hooks_of!("?1")
        ))
        .bind(json_ids(busy)?)
        .fetch_one(&self.db)
        .await?;
        Ok(due)
    }

    /// Records an attempt. What failed is tried again later, a few times,
    /// unless the hook is switched off.
    pub async fn finish_delivery(&self, delivery: &Delivery, attempt: &Attempt) -> Result<()> {
        let attempts = delivery.attempts + 1;
        let ok = attempt.succeeded();
        let retry = RETRY_DELAYS.get(delivery.attempts as usize).filter(|_| !ok);
        let status = match (ok, retry) {
            (true, _) => "ok",
            (false, Some(_)) => "pending",
            (false, None) => "failed",
        };
        let now = now();
        let body: String = attempt.body.chars().take(4096).collect();
        sqlx::query(
            "UPDATE webhook_deliveries SET attempts = ?3, next_attempt_at = ?4, response_status = ?5,
                response_body = ?6, error = ?7, duration_ms = ?8, delivered_at = ?9,
                status = IIF(?2 = 'pending' AND NOT (SELECT active FROM webhooks WHERE id = hook_id), 'failed', ?2)
             WHERE id = ?1",
        )
        .bind(delivery.id)
        .bind(status)
        .bind(attempts)
        .bind(now + retry.copied().unwrap_or(0))
        .bind(attempt.status.map(i64::from))
        .bind(body)
        .bind(&attempt.error)
        .bind(attempt.duration_ms)
        .bind(now)
        .execute(&self.db)
        .await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signatures_match_hmac_sha256() {
        // RFC 4231 test case 2.
        assert_eq!(
            sign("Jefe", b"what do ya want for nothing?"),
            "sha256=5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );
        // Keys longer than a block are hashed first.
        let key = "k".repeat(100);
        assert_eq!(sign(&key, b"x").len(), "sha256=".len() + 64);
        assert_ne!(sign(&key, b"x"), sign("k", b"x"));
    }

    #[test]
    fn private_addresses() {
        for ip in ["127.0.0.1", "10.1.2.3", "192.168.0.1", "172.16.0.1", "169.254.169.254", "0.0.0.0", "100.64.0.1", "::1", "fd00::1", "fe80::1", "::ffff:127.0.0.1", "168.63.129.16"] {
            assert!(is_private_ip(ip.parse().unwrap()), "{ip}");
        }
        for ip in [
            "::7f00:1", "::a01:203", "64:ff9b::7f00:1", "64:ff9b::a9fe:a9fe", "64:ff9b:1::1", "2002:7f00:1::1",
            "2002:a00:1::", "2001::1", "2001:0:4136:e378::1", "2001:db8::1", "fec0::1",
            // Other special-purpose networks that aren't on the internet.
            "192.0.0.8", "192.88.99.1", "198.18.0.1", "198.19.255.254", "100::1", "2001:2::1", "2001:10::1",
            "2001:20::1", "3fff:fff::1", "::ffff:198.18.0.1",
        ] {
            assert!(is_private_ip(ip.parse().unwrap()), "{ip}");
        }
        for ip in [
            "1.1.1.1", "93.184.216.34", "2606:4700::1111", "64:ff9b::101:101", "2002:101:101::1", "2001:4860::8888",
            "192.0.1.1", "198.17.0.1", "198.20.0.1", "2001:30::1", "2001:2:1::1", "100:0:0:1::1", "3fff:1000::1",
        ] {
            assert!(!is_private_ip(ip.parse().unwrap()), "{ip}");
        }
        let strict = Outbound::default();
        let open = Outbound { allow_private: true, ..Outbound::default() };
        assert!(validate_url("https://ci.example.com/hook", &strict).is_ok());
        assert!(validate_url("http://localhost:8080/x", &strict).is_err());
        assert!(validate_url("http://127.0.0.1/x", &strict).is_err());
        assert!(validate_url("http://[::1]:80/x", &strict).is_err());
        for other_forms in ["http://127.1/x", "http://0x7f.0.0.1/x", "http://2130706433/x", "http://0177.0.0.1/x", "http://127.0.0.1./x"] {
            assert!(validate_url(other_forms, &strict).is_err(), "{other_forms}");
            assert!(validate_url(other_forms, &open).is_err(), "{other_forms}");
        }
        assert!(validate_url("https://1password.example/hook", &strict).is_ok(), "names may start with digits");
        assert!(validate_url("http://127.0.0.1/x", &open).is_ok());
        assert!(validate_url("ftp://example.com", &open).is_err());
        assert!(validate_url("https://user:pw@example.com", &open).is_err());
        // Networks the administrator blocked (--block-outbound).
        let blocked = Outbound { blocked: vec![crate::Network::parse("93.184.216.0/24").unwrap()], ..strict };
        assert!(validate_url("http://93.184.216.9/x", &blocked).is_err());
        assert!(validate_url("http://[::ffff:93.184.216.9]/x", &blocked).is_err());
        assert!(validate_url("http://93.184.217.9/x", &blocked).is_ok());
    }

    /// Claims everything that's due.
    async fn claim_all(core: &Core) -> Vec<(Delivery, Webhook)> {
        let mut all = Vec::new();
        while let Some((delivery, hook, _)) = core.claim_delivery(&[]).await.unwrap() {
            all.push((delivery, hook));
        }
        all
    }

    /// What waits for one account's servers doesn't hold up the others'.
    #[tokio::test]
    async fn busy_accounts() {
        let (core, _dir) = Core::for_tests().await;
        let ada = core.register("ada", "ada@example.com", "password1").await.unwrap();
        let bob = core.register("bob", "bob@example.com", "password1").await.unwrap();
        let org = core.create_org(&ada, "acme").await.unwrap();
        let mut hooks = Vec::new();
        for owner in [&ada, &org, &bob] {
            let of = if owner.is_org() { HookOwner::Org(org.id) } else { HookOwner::Repo(core.create_repo(owner, "x", "", false).await.unwrap().id) };
            hooks.push(core.create_webhook(of, "https://ci.example.com", "s3cret", &["push".into()], true).await.unwrap().id);
        }
        // An organization's are for whoever created it.
        let claim = async |busy: &[i64]| core.claim_delivery(busy).await.unwrap().map(|(d, hook, account)| (d.hook_id, hook.secret, account));
        assert_eq!(core.next_delivery_due(&[ada.id, bob.id]).await.unwrap(), None);
        assert_eq!(claim(&[ada.id, bob.id]).await, None);
        assert!(core.next_delivery_due(&[ada.id]).await.unwrap().is_some());
        assert_eq!(claim(&[ada.id]).await, Some((hooks[2], "s3cret".into(), bob.id)));
        assert_eq!(claim(&[]).await, Some((hooks[0], "s3cret".into(), ada.id)));
        assert_eq!(claim(&[bob.id]).await, Some((hooks[1], "s3cret".into(), ada.id)));
        assert_eq!(claim(&[]).await, None);
    }

    #[tokio::test]
    async fn queue_retry_and_give_up() {
        let (core, _dir) = Core::for_tests().await;
        let ada = core.register("ada", "ada@example.com", "password1").await.unwrap();
        let repo = core.create_repo(&ada, "engine", "", false).await.unwrap();
        assert!(core.create_webhook(HookOwner::Repo(repo.id), "https://ci.example.com", "", &[], true).await.is_err());
        let hook = core
            .create_webhook(HookOwner::Repo(repo.id), "https://ci.example.com/hook", "s3cret", &["push".into()], true)
            .await
            .unwrap();
        assert!(hook.wants("push") && !hook.wants("issues"));

        // Creating a hook pings it.
        let claimed = claim_all(&core).await;
        assert_eq!(claimed.len(), 1);
        assert_eq!(claimed[0].0.event, "ping");
        assert!(claim_all(&core).await.is_empty(), "leased");

        let failed = Attempt { status: Some(500), body: "oops".into(), error: None, duration_ms: 3 };
        core.finish_delivery(&claimed[0].0, &failed).await.unwrap();
        let d = core.delivery(hook.id, claimed[0].0.id).await.unwrap().unwrap();
        assert_eq!((d.status.as_str(), d.attempts, d.response_status), ("pending", 1, Some(500)));
        assert!(d.next_attempt_at > now());

        // Out of retries: failed.
        let mut d = d;
        d.attempts = RETRY_DELAYS.len() as i64;
        core.finish_delivery(&d, &failed).await.unwrap();
        assert_eq!(core.delivery(hook.id, d.id).await.unwrap().unwrap().status, "failed");

        // Events only reach hooks that want them; redelivery copies.
        core.enqueue_webhooks(repo.id, "issues", "opened", &serde_json::json!({})).await.unwrap();
        core.enqueue_webhooks(repo.id, "push", "", &serde_json::json!({"ref": "x"})).await.unwrap();
        let all = core.deliveries(hook.id, 10).await.unwrap();
        assert_eq!(all.len(), 2);
        core.redeliver(&all[0]).await.unwrap();
        let all = core.deliveries(hook.id, 10).await.unwrap();
        assert_eq!((all[0].payload.as_str(), all.len()), (r#"{"ref":"x"}"#, 3));
        assert_ne!(all[0].guid, all[1].guid);

        let ok = Attempt { status: Some(204), body: String::new(), error: None, duration_ms: 1 };
        let claimed = claim_all(&core).await;
        assert_eq!(claimed.len(), 2);
        for (d, _) in &claimed {
            core.finish_delivery(d, &ok).await.unwrap();
        }
        assert_eq!(core.next_delivery_due(&[]).await.unwrap(), None);
    }

    /// What waits for a webhook that's switched off isn't sent any more.
    #[tokio::test]
    async fn switching_off() {
        let (core, _dir) = Core::for_tests().await;
        let ada = core.register("ada", "ada@example.com", "password1").await.unwrap();
        let repo = core.create_repo(&ada, "engine", "", false).await.unwrap();
        let (url, events) = ("https://ci.example.com/hook", ["push".to_owned()]);
        let hook = core.create_webhook(HookOwner::Repo(repo.id), url, "", &events, true).await.unwrap();
        core.enqueue_webhooks(repo.id, "push", "", &serde_json::json!({"n": 1})).await.unwrap();
        let under_way = core.claim_delivery(&[]).await.unwrap().unwrap().0;
        core.update_webhook(&hook, url, None, &events, false).await.unwrap();
        assert!(claim_all(&core).await.is_empty());
        assert_eq!(core.next_delivery_due(&[]).await.unwrap(), None);
        let all = core.deliveries(hook.id, 10).await.unwrap();
        assert!(all.iter().all(|d| (d.status.as_str(), d.error.as_deref()) == ("failed", Some(SWITCHED_OFF))), "{all:?}");

        // One that was being sent isn't tried again, nor are those that
        // somebody asks for.
        let failed = Attempt { status: Some(500), body: String::new(), error: None, duration_ms: 3 };
        core.finish_delivery(&under_way, &failed).await.unwrap();
        let hook = core.webhook(HookOwner::Repo(repo.id), hook.id).await.unwrap().unwrap();
        core.ping_webhook(&hook).await.unwrap();
        let (ping, ..) = core.claim_delivery(&[]).await.unwrap().unwrap();
        core.finish_delivery(&ping, &failed).await.unwrap();
        for id in [under_way.id, ping.id] {
            let d = core.delivery(hook.id, id).await.unwrap().unwrap();
            assert_eq!((d.status.as_str(), d.attempts, d.response_status, d.error), ("failed", 1, Some(500), None));
        }
    }

    /// What isn't sent because too much is waiting can be seen, and sent
    /// later.
    #[tokio::test]
    async fn more_than_can_wait() {
        let (core, _dir) = Core::for_tests().await;
        let ada = core.register("ada", "ada@example.com", "password1").await.unwrap();
        let repo = core.create_repo(&ada, "engine", "", false).await.unwrap();
        let events = ["push".to_owned()];
        let hook = core.create_webhook(HookOwner::Repo(repo.id), "https://ci.example.com", "", &events, true).await.unwrap();
        for n in 1..MAX_PENDING_DELIVERIES + 2 {
            core.enqueue_webhooks(repo.id, "push", "", &serde_json::json!({ "n": n })).await.unwrap();
        }
        let last = core.deliveries(hook.id, 3).await.unwrap();
        let said: Vec<_> = last.iter().map(|d| (d.status.as_str(), d.error.as_deref())).collect();
        assert_eq!(said, [("failed", Some(TOO_MANY_WAITED)), ("failed", Some(TOO_MANY_WAITED)), ("pending", None)]);
        for refused in [core.redeliver(&last[0]).await, core.ping_webhook(&hook).await] {
            assert!(matches!(refused, Err(Error::Conflict(why)) if why.starts_with("Too many deliveries")));
        }
        let ok = Attempt { status: Some(200), body: String::new(), error: None, duration_ms: 3 };
        let (first, ..) = core.claim_delivery(&[]).await.unwrap().unwrap();
        core.finish_delivery(&first, &ok).await.unwrap();
        core.redeliver(&last[0]).await.unwrap();
        let again = core.deliveries(hook.id, 1).await.unwrap().remove(0);
        assert_eq!((again.status.as_str(), &again.payload), ("pending", &last[0].payload));
    }

    /// Nor may they say too much, which takes fewer long ones.
    #[tokio::test]
    async fn long_ones_that_wait() {
        let (core, _dir) = Core::for_tests().await;
        let ada = core.register("ada", "ada@example.com", "password1").await.unwrap();
        let repo = core.create_repo(&ada, "engine", "", false).await.unwrap();
        let events = ["push".to_owned()];
        let hook = core.create_webhook(HookOwner::Repo(repo.id), "https://ci.example.com", "", &events, true).await.unwrap();
        let bytes = async |status: &str| {
            let sql = "SELECT COUNT(*), COALESCE(SUM(octet_length(payload)), 0) FROM webhook_deliveries WHERE (status = 'pending') = ?1";
            sqlx::query_as::<_, (i64, i64)>(sql).bind(status == "pending").fetch_one(&core.db).await.unwrap()
        };
        let long = "\u{e9}".repeat(256 << 10);
        for n in 0..50 {
            core.enqueue_webhooks(repo.id, "push", "", &serde_json::json!({ "n": n, "text": &long })).await.unwrap();
        }
        // The first is the ping that each new one gets.
        let (waiting, size) = bytes("pending").await;
        assert!(waiting == 1 + 32 && size < MAX_PENDING_BYTES + (1 << 20), "{waiting}: {size}");
        // Of what's written down only, the newest stay.
        let (noted, size) = bytes("failed").await;
        assert!(noted == 15 && size <= KEEP_BYTES, "{noted}: {size}");
        let kept = core.deliveries(hook.id, 100).await.unwrap();
        assert!(kept[0].payload.starts_with(r#"{"n":49,"#) && kept[0].error.as_deref() == Some(TOO_MANY_WAITED));
        assert!(matches!(core.ping_webhook(&hook).await, Err(Error::Conflict(_))));
        // It goes on once some are through.
        let ok = Attempt { status: Some(200), body: String::new(), error: None, duration_ms: 3 };
        for _ in 0..2 {
            let (first, ..) = core.claim_delivery(&[]).await.unwrap().unwrap();
            core.finish_delivery(&first, &ok).await.unwrap();
        }
        core.ping_webhook(&hook).await.unwrap();
    }

    #[tokio::test]
    async fn organization_hooks() {
        let (core, _dir) = Core::for_tests().await;
        let ada = core.register("ada", "ada@example.com", "password1").await.unwrap();
        let org = core.create_org(&ada, "acme").await.unwrap();
        let tool = core.create_repo(&org, "tool", "", false).await.unwrap();
        let own = core.create_repo(&ada, "own", "", false).await.unwrap();
        let hook = core
            .create_webhook(HookOwner::Org(org.id), "https://ci.example.com/acme", "", &["issues".into()], true)
            .await
            .unwrap();
        assert_eq!(hook.owner(), HookOwner::Org(org.id));
        assert!(core.webhooks(HookOwner::Repo(tool.id)).await.unwrap().is_empty());
        assert!(core.webhook(HookOwner::Repo(tool.id), hook.id).await.unwrap().is_none());
        let ping: serde_json::Value = serde_json::from_str(&core.deliveries(hook.id, 1).await.unwrap()[0].payload).unwrap();
        assert_eq!(ping["organization"]["login"], "acme");

        // Issues in the organization's repositories reach it; others don't.
        core.create_issue(tool.id, &ada, "In acme", "").await.unwrap();
        core.create_issue(own.id, &ada, "Elsewhere", "").await.unwrap();
        let events: Vec<String> = core.deliveries(hook.id, 10).await.unwrap().into_iter().map(|d| d.payload).collect();
        assert_eq!(events.len(), 2);
        assert!(events[0].contains("In acme"));
    }

    #[tokio::test]
    async fn url_canonicalization_limits_secret_clear_and_throttle() {
        let (core, _dir) = Core::for_tests().await;
        let ada = core.register("ada", "ada@example.com", "password1").await.unwrap();
        let repo = core.create_repo(&ada, "app", "", false).await.unwrap();

        let hook = core
            .create_webhook(
                HookOwner::Repo(repo.id),
                "HTTPS://CI.EXAMPLE.COM:443/hook",
                "topsecret",
                &["push".into()],
                true,
            )
            .await
            .unwrap();
        assert_eq!(hook.url, "https://ci.example.com/hook");

        // Same-origin update with secret = None keeps the secret.
        core.update_webhook(&hook, "https://ci.example.com/v2", None, &["push".into()], true)
            .await
            .unwrap();
        let kept = core.webhook(HookOwner::Repo(repo.id), hook.id).await.unwrap().unwrap();
        assert_eq!(kept.secret, "topsecret");
        assert_eq!(kept.url, "https://ci.example.com/v2");

        // It has to be given again, or removed, for another server, and for
        // sending it in the clear.
        let events = ["push".to_owned()];
        for elsewhere in ["http://ci.example.com/v2", "https://ci.example.com:8443/v2", "https://ci.example.org/v2"] {
            let refused = core.update_webhook(&kept, elsewhere, None, &events, true).await;
            assert!(matches!(refused, Err(Error::Invalid(why)) if why.contains("secret")), "{elsewhere}");
        }
        core.update_webhook(&kept, "http://ci.example.com/v2", Some("other"), &events, true).await.unwrap();
        let kept = core.webhook(HookOwner::Repo(repo.id), hook.id).await.unwrap().unwrap();
        assert_eq!((kept.url.as_str(), kept.secret.as_str()), ("http://ci.example.com/v2", "other"));
        core.update_webhook(&kept, "https://ci.example.com/v3", None, &events, true).await.unwrap();
        let kept = core.webhook(HookOwner::Repo(repo.id), hook.id).await.unwrap().unwrap();
        assert_eq!((kept.url.as_str(), kept.secret.as_str()), ("https://ci.example.com/v3", "other"));
        core.update_webhook(&kept, "http://ci.example.com/v2", Some(""), &events, true).await.unwrap();
        let cleared = core.webhook(HookOwner::Repo(repo.id), hook.id).await.unwrap().unwrap();
        assert_eq!(cleared.secret, "");
        core.update_webhook(&cleared, "http://ci.example.com/v2", None, &events, true).await.unwrap();

        let summary = core.webhooks_summary(HookOwner::Repo(repo.id)).await.unwrap();
        assert_eq!(summary.len(), 1);
        assert_eq!(summary[0].id, hook.id);
        assert_eq!(summary[0].url, "http://ci.example.com/v2");

        // Immediate repeat ping and redeliver are throttled.
        core.ping_webhook(&cleared).await.unwrap();
        assert!(core.ping_webhook(&cleared).await.is_err(), "second immediate ping throttled");
        let deliveries = core.deliveries(hook.id, 10).await.unwrap();
        core.redeliver(&deliveries[0]).await.unwrap();
        assert!(core.redeliver(&deliveries[0]).await.is_err(), "second immediate redeliver throttled");

        // Enforces MAX_WEBHOOKS (20) per owner.
        for i in 1..MAX_WEBHOOKS {
            core.create_webhook(
                HookOwner::Repo(repo.id),
                &format!("https://ci.example.com/hook/{i}"),
                "",
                &["push".into()],
                true,
            )
            .await
            .unwrap();
        }
        assert!(
            core.create_webhook(HookOwner::Repo(repo.id), "https://ci.example.com/overflow", "", &["push".into()], true)
                .await
                .is_err()
        );
    }
}
