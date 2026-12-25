//! Sends queued webhook deliveries (see `keel_core::webhooks`).
//!
//! One background task claims due deliveries, POSTs them (a few at a time)
//! and records each outcome; core schedules retries. Requests don't follow
//! redirects or use proxies, and unless the server allows it, hosts that
//! resolve to loopback or private addresses are refused, checked on the
//! addresses actually connected to so DNS tricks can't get around it.

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::{Duration, Instant};

use keel_core::{Attempt, Core, Delivery, Outbound, Webhook, sign};
use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use tokio::sync::Semaphore;
use tokio::task::JoinSet;

/// Deliveries sent at the same time, and those of them for one account: a
/// server that doesn't answer keeps each of its own for [`TIMEOUT`].
const AT_ONCE: usize = 8;
const PER_ACCOUNT: usize = 2;
const TIMEOUT: Duration = Duration::from_secs(10);
/// Response bytes kept for the delivery log.
const MAX_RESPONSE: usize = 4096;

/// How many names a client has looked up at once (see
/// [`keel_core::look_up`]).
const LOOKUPS: usize = 32;

/// Resolves names, dropping addresses `Outbound` doesn't allow (private
/// ones, unless they are allowed, and blocked networks).
struct Allowed {
    outbound: Outbound,
    lookups: Arc<Semaphore>,
}

impl Allowed {
    fn new(outbound: &Outbound) -> Self {
        Self { outbound: outbound.clone(), lookups: Arc::new(Semaphore::new(LOOKUPS)) }
    }
}

impl Resolve for Allowed {
    fn resolve(&self, name: Name) -> Resolving {
        let (outbound, lookups) = (self.outbound.clone(), self.lookups.clone());
        Box::pin(async move {
            let turn = lookups.acquire_owned().await?;
            let addrs = keel_core::look_up(name.as_str(), 0, turn).await?;
            let public: Vec<SocketAddr> = addrs.into_iter().filter(|a| outbound.allows(a.ip())).collect();
            if public.is_empty() {
                return Err(format!("{} resolves only to private or blocked addresses", name.as_str()).into());
            }
            Ok(Box::new(public.into_iter()) as Addrs)
        })
    }
}

/// An HTTP client builder for requests to addresses people enter: no
/// redirects, no proxies, and only addresses `outbound` allows (checked on
/// the addresses actually connected to). Literal IP addresses in URLs don't
/// go through the resolver; callers check those.
pub fn safe_client_builder(outbound: &Outbound) -> reqwest::ClientBuilder {
    reqwest::Client::builder()
        .user_agent(concat!("keel/", env!("CARGO_PKG_VERSION")))
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .connect_timeout(Duration::from_secs(5))
        .dns_resolver(Arc::new(Allowed::new(outbound)))
}

/// Whether `url` may be requested by a [`safe_client_builder`] client:
/// http(s) only, and a literal address only if `outbound` allows it (names
/// are checked by the client's resolver).
pub fn check_url(url: &reqwest::Url, outbound: &Outbound) -> Result<(), String> {
    if !matches!(url.scheme(), "http" | "https") {
        return Err(format!("{} isn't an http(s) URL", url.scheme()));
    }
    let host = url.host_str().unwrap_or_default().trim_start_matches('[').trim_end_matches(']');
    if host.parse::<IpAddr>().is_ok_and(|ip| !outbound.allows(ip)) {
        return Err("that address may not be reached".into());
    }
    Ok(())
}

/// Follows up to `max` redirects, each checked with [`check_url`], for
/// services that redirect (storage services, image hosts). Never from
/// https to plain http: what the request carries (credentials, for a
/// redirect on the same host and port) would go unencrypted.
pub fn checked_redirects(outbound: &Outbound, max: usize) -> reqwest::redirect::Policy {
    let checks = outbound.clone();
    reqwest::redirect::Policy::custom(move |attempt| {
        let downgrade = attempt.url().scheme() == "http" && attempt.previous().iter().any(|u| u.scheme() == "https");
        if attempt.previous().len() >= max {
            attempt.error("too many redirects")
        } else if downgrade {
            attempt.error("redirected from https to plain http")
        } else if let Err(e) = check_url(attempt.url(), &checks) {
            attempt.error(e)
        } else {
            attempt.follow()
        }
    })
}

pub fn client(outbound: &Outbound) -> reqwest::Client {
    safe_client_builder(outbound).timeout(TIMEOUT).build().expect("valid HTTP client configuration")
}

/// Starts the delivery worker (needs a Tokio runtime).
pub fn start(core: Core) {
    let outbound = Arc::new(core.config.outbound());
    let client = client(&outbound);
    tokio::spawn(work(core, client, outbound));
}

/// Sends what's due, for ever.
async fn work(core: Core, client: reqwest::Client, outbound: Arc<Outbound>) {
    let wakeup = core.hook_wakeup();
    let mut tasks = JoinSet::new();
    // Which accounts those under way are for, by their tasks.
    let mut under_way: HashMap<tokio::task::Id, i64> = HashMap::new();
    let mut served = Vec::new();
    loop {
        let mut wait = Duration::from_secs(60);
        while under_way.len() < AT_ONCE {
            let mut busy: Vec<i64> = under_way.values().copied().collect();
            busy.retain(|account| under_way.values().filter(|a| *a == account).count() >= PER_ACCOUNT);
            match next(&core, &busy, &mut served).await {
                Ok(Some((delivery, hook, account))) => {
                    let task = tasks.spawn(send(core.clone(), client.clone(), outbound.clone(), delivery, hook));
                    under_way.insert(task.id(), account);
                }
                Ok(None) => {
                    if let Ok(Some(due)) = core.next_delivery_due(&busy).await {
                        wait = Duration::from_secs((due - now()).clamp(1, 60) as u64);
                    }
                    break;
                }
                Err(e) => {
                    tracing::warn!("claiming webhook deliveries: {e}");
                    break;
                }
            }
        }
        tokio::select! {
            Some(ended) = tasks.join_next_with_id() => {
                let task = match ended {
                    Ok((task, ())) => task,
                    Err(e) => {
                        tracing::warn!("webhook task failed: {e}");
                        e.id()
                    }
                };
                under_way.remove(&task);
            }
            () = wakeup.notified() => {}
            () = tokio::time::sleep(wait) => {}
        }
    }
}

/// Takes the next delivery, except for the accounts `busy`. An account that
/// was `served` gets another one after everybody else who waits, or somebody
/// with many of them that are overdue would always be first.
async fn next(core: &Core, busy: &[i64], served: &mut Vec<i64>) -> keel_core::Result<Option<(Delivery, Webhook, i64)>> {
    let mut next = None;
    if !served.is_empty() {
        next = core.claim_delivery(&[busy, served].concat()).await?;
    }
    if next.is_none() {
        served.clear();
        next = core.claim_delivery(busy).await?;
    }
    served.extend(next.iter().map(|(.., account)| *account));
    Ok(next)
}

async fn send(core: Core, client: reqwest::Client, outbound: Arc<Outbound>, delivery: Delivery, hook: Webhook) {
    let attempt = deliver(&client, &delivery, &hook, &outbound).await;
    if !attempt.succeeded() {
        let why = attempt.error.clone().unwrap_or_else(|| format!("HTTP {}", attempt.status.unwrap_or(0)));
        tracing::info!(hook = hook.id, delivery = delivery.id, "webhook delivery failed: {why}");
    }
    if let Err(e) = core.finish_delivery(&delivery, &attempt).await {
        tracing::warn!("recording webhook delivery: {e}");
    }
}

fn now() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64)
}

/// The error and its causes, e.g. "error sending request: dns error: ...".
pub fn describe(e: &dyn std::error::Error) -> String {
    let mut out = e.to_string();
    let mut source = e.source();
    while let Some(s) = source {
        let text = s.to_string();
        if !out.contains(&text) {
            out.push_str(": ");
            out.push_str(&text);
        }
        source = s.source();
    }
    out
}

/// POSTs one delivery.
pub async fn deliver(client: &reqwest::Client, d: &Delivery, hook: &Webhook, outbound: &Outbound) -> Attempt {
    let started = Instant::now();
    let failed = |error: String| Attempt {
        status: None,
        body: String::new(),
        error: Some(error),
        duration_ms: started.elapsed().as_millis() as i64,
    };
    let url = match reqwest::Url::parse(&hook.url) {
        Ok(u) => u,
        Err(e) => return failed(format!("invalid URL: {e}")),
    };
    // Literal addresses don't go through the resolver.
    let literal = url.host_str().map(|h| h.trim_start_matches('[').trim_end_matches(']'));
    if literal.and_then(|h| h.parse::<IpAddr>().ok()).is_some_and(|ip| !outbound.allows(ip)) {
        return failed("webhooks may not reach private or blocked addresses".into());
    }

    let mut request = client
        .post(url)
        .header("Content-Type", "application/json")
        .header("X-Keel-Event", &d.event)
        .header("X-Keel-Delivery", &d.guid)
        .header("X-Keel-Hook-ID", hook.id.to_string())
        // The names GitHub uses, so receivers written for it work.
        .header("X-GitHub-Event", &d.event)
        .header("X-GitHub-Delivery", &d.guid)
        .header("X-GitHub-Hook-ID", hook.id.to_string());
    if !hook.secret.is_empty() {
        let signature = sign(&hook.secret, d.payload.as_bytes());
        request = request
            .header("X-Keel-Signature-256", &signature)
            .header("X-Hub-Signature-256", &signature);
    }
    let mut response = match request.body(d.payload.clone()).send().await {
        Ok(r) => r,
        Err(e) => return failed(describe(&e)),
    };
    let status = response.status().as_u16();
    let mut body = Vec::new();
    while body.len() < MAX_RESPONSE {
        match response.chunk().await {
            Ok(Some(chunk)) => {
                let take = chunk.len().min(MAX_RESPONSE - body.len());
                body.extend_from_slice(&chunk[..take]);
            }
            _ => break,
        }
    }
    body.truncate(MAX_RESPONSE);
    Attempt {
        status: Some(status),
        body: String::from_utf8_lossy(&body).into_owned(),
        error: None,
        duration_ms: started.elapsed().as_millis() as i64,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn names_take_turns() {
        let allowed = Allowed::new(&Outbound { allow_private: true, blocked: Vec::new() });
        let find = || tokio::time::timeout(Duration::from_millis(200), allowed.resolve("localhost".parse().unwrap()));
        assert!(find().await.unwrap().unwrap().all(|a| a.ip().is_loopback()));
        // Slow ones are waited for.
        let mut slow: Vec<_> = (0..LOOKUPS).map(|_| allowed.lookups.clone().try_acquire_owned().unwrap()).collect();
        assert!(find().await.is_err());
        slow.pop();
        assert!(find().await.unwrap().is_ok());
        assert_eq!(allowed.lookups.available_permits(), 1);
    }
}
