//! Images from other servers, in Markdown (issues, comments, READMEs,
//! releases, wikis), are loaded through keel at `/_image`, like GitHub's
//! camo: viewers' browsers only talk to keel, so whoever posts an image
//! doesn't learn who looked at it (their address, browser, when). The
//! Content Security Policy only allows images from keel itself.
//!
//! Proxy URLs are signed, so keel only fetches images its own pages show.
//! It fetches them like webhooks (never from private or blocked addresses,
//! with a few checked redirects), only passes on images, up to 10 MiB, and
//! serves them sandboxed (an SVG opened directly can't run scripts).

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::task::{Poll, Waker};
use std::time::Duration;

use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use bytes::Bytes;
use futures_util::{Stream, StreamExt};
use serde::Deserialize;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use crate::AppState;
use crate::extract::Query;

const MAX_IMAGE_BYTES: u64 = 10 << 20;
/// Images loaded at once, and how many of them from one website: one that
/// doesn't answer can't keep those of others waiting.
const AT_ONCE: usize = 128;
const AT_ONCE_PER_SITE: usize = 16;
/// How many more may wait for their turn, and how long. Browsers ask for all
/// images of a page at once, and don't ask again for one that failed.
const WAITING: usize = 256;
const MAX_WAIT: Duration = if cfg!(test) { Duration::from_millis(200) } else { Duration::from_secs(10) };
/// How long loading one may take, whoever it is that's slow.
const MAX_TIME: Duration = Duration::from_secs(15);
const IMAGE_TYPES: &[&str] = &[
    "image/png",
    "image/jpeg",
    "image/gif",
    "image/webp",
    "image/avif",
    "image/svg+xml",
    "image/bmp",
    "image/x-icon",
    "image/vnd.microsoft.icon",
];
const IMAGE_CSP: &str = "sandbox; default-src 'none'; style-src 'unsafe-inline'";

static KEY: OnceLock<String> = OnceLock::new();
/// keel's own address (`--base-url`), whose images aren't proxied.
static OWN: OnceLock<reqwest::Url> = OnceLock::new();

/// Sets the key proxy URLs are signed with; the first call wins. Without
/// one (in tests), a random key is used.
pub(crate) fn set_key(key: String) {
    let _ = KEY.set(key);
}

/// Sets keel's own address; the first call wins.
pub(crate) fn set_base_url(base_url: &str) {
    if let Ok(url) = reqwest::Url::parse(base_url) {
        let _ = OWN.set(url);
    }
}

/// Whether `url` is on keel's own origin: its images are served to the
/// viewer directly (the CSP allows them), with the viewer's access to
/// private repositories, rather than fetched by keel from itself.
fn is_own(url: &reqwest::Url, own: Option<&reqwest::Url>) -> bool {
    own.is_some_and(|o| o.origin() == url.origin())
}

fn key() -> &'static str {
    KEY.get_or_init(|| {
        let mut bytes = [0u8; 32];
        let _ = getrandom::fill(&mut bytes);
        hex::encode(bytes)
    })
}

fn mac(url: &str) -> String {
    let full = keel_core::sign(key(), url.as_bytes());
    full.trim_start_matches("sha256=")[..32].to_owned()
}

fn image_redirects(outbound: &keel_core::Outbound, max: usize) -> reqwest::redirect::Policy {
    let checks = outbound.clone();
    reqwest::redirect::Policy::custom(move |attempt| {
        let downgrade = attempt.url().scheme() == "http" && attempt.previous().iter().any(|u| u.scheme() == "https");
        if attempt.previous().len() >= max {
            attempt.error("too many redirects")
        } else if downgrade {
            attempt.error("redirected from https to plain http")
        } else if is_own(attempt.url(), OWN.get()) {
            attempt.error("redirect to own host is disallowed")
        } else if let Err(e) = keel_hooks::check_url(attempt.url(), &checks) {
            attempt.error(e)
        } else {
            attempt.follow()
        }
    })
}

fn sanitize_cache_control(val: Option<&HeaderValue>) -> HeaderValue {
    val.filter(|v| {
        v.to_str().is_ok_and(|s| {
            let low = s.to_ascii_lowercase();
            !low.contains("private") && !low.contains("no-store")
        })
    })
    .cloned()
    .unwrap_or(HeaderValue::from_static("public, max-age=3600"))
}

/// The HTTP client for images: guarded like webhooks, following a few
/// checked redirects (image hosts and badge services use them).
pub(crate) fn client(outbound: &keel_core::Outbound) -> reqwest::Client {
    keel_hooks::safe_client_builder(outbound)
        .redirect(image_redirects(outbound, 3))
        .timeout(MAX_TIME)
        .build()
        .expect("valid HTTP client configuration")
}

/// What an `<img src>` becomes: images on other servers go through the
/// proxy, and keel's own (absolute on its origin, or without one) stay.
/// `None` for what isn't an image but a page of keel: the browser would open
/// that as whoever looks at the text, and an issue opened that way counts as
/// read. Browsers ignore tabs and line breaks in URLs and read `\` as `/`, so
/// `/\host/x.png` would be another server too.
pub(crate) fn img_src(src: &str) -> Option<String> {
    rewrite_src(src, OWN.get())
}

fn rewrite_src(src: &str, own: Option<&reqwest::Url>) -> Option<String> {
    let normalized: String = src
        .trim_start_matches(|c: char| c <= ' ')
        .chars()
        .filter(|c| !matches!(c, '\t' | '\n' | '\r'))
        .map(|c| if c == '\\' { '/' } else { c })
        .collect();
    let lower = normalized.to_ascii_lowercase();
    let absolute = if lower.starts_with("http://") || lower.starts_with("https://") {
        normalized
    } else if normalized.starts_with("//") {
        format!("https:{normalized}")
    } else {
        // Without a host it means the same whatever keel's address is.
        let here = reqwest::Url::parse("http://keel/").ok()?;
        let url = file_here(here.join(&normalized).ok().filter(|url| url.origin() == here.origin())?)?;
        return Some(url.query().map_or(url.path().to_owned(), |query| format!("{}?{query}", url.path())));
    };
    if let Ok(url) = reqwest::Url::parse(&absolute)
        && is_own(&url, own)
    {
        return file_here(url).map(Into::into);
    }
    let encoded: String = form_urlencoded::byte_serialize(absolute.as_bytes()).collect();
    Some(format!("/_image?url={encoded}&sig={}", mac(&absolute)))
}

/// An address on keel's own origin, if there's a file and not a page. The
/// page of a file in a repository becomes the file, as on GitHub.
fn file_here(mut url: reqwest::Url) -> Option<reqwest::Url> {
    let parts: Vec<&str> = url.path_segments()?.collect();
    let raw = match parts[..] {
        ["avatars" | "static", _] | ["_image"] => None,
        [_, _, "raw", _, _, ..] | [_, _, "releases", "download", _, _, ..] | [_, _, "wiki", "_raw", _, ..] => None,
        [owner, repo, "blob", rev, _, ..] => Some(format!("/{owner}/{repo}/raw/{rev}/{}", parts[4..].join("/"))),
        _ => return None,
    };
    if let Some(raw) = raw {
        url.set_path(&raw);
    }
    Some(url)
}

/// Turns for loading images from other servers.
pub(crate) struct Turns {
    /// Taken by whoever loads one or waits.
    here: Arc<Semaphore>,
    all: Arc<Semaphore>,
    sites: Mutex<HashMap<String, Weak<Semaphore>>>,
}

impl Turns {
    pub(crate) fn new() -> Self {
        Self { here: Arc::new(Semaphore::new(AT_ONCE + WAITING)), all: Arc::new(Semaphore::new(AT_ONCE)), sites: Mutex::default() }
    }

    /// Waits for a turn to load an image from `url`; `None` if there are too
    /// many before it.
    async fn next(&self, url: &reqwest::Url) -> Option<[OwnedSemaphorePermit; 3]> {
        let here = self.here.clone().try_acquire_owned().ok()?;
        let site = self.site(url);
        let turn = async { Some([here, site.acquire_owned().await.ok()?, self.all.clone().acquire_owned().await.ok()?]) };
        tokio::time::timeout(MAX_WAIT, turn).await.ok()?
    }

    fn site(&self, url: &reqwest::Url) -> Arc<Semaphore> {
        // `a.example.com` and `b.example.com` are the same website, and so
        // is everything without a name: there's no telling who has which
        // addresses.
        let name = url.domain().unwrap_or_default();
        let site = name.rsplitn(3, '.').take(2).collect::<Vec<_>>().join(".");
        let mut sites = self.sites.lock().unwrap_or_else(|e| e.into_inner());
        sites.retain(|_, turns| turns.strong_count() > 0);
        if let Some(turns) = sites.get(&site).and_then(Weak::upgrade) {
            return turns;
        }
        let turns = Arc::new(Semaphore::new(AT_ONCE_PER_SITE));
        sites.insert(site, Arc::downgrade(&turns));
        turns
    }
}

#[derive(Deserialize)]
pub struct ImageQuery {
    #[serde(default)]
    url: String,
    #[serde(default)]
    sig: String,
}

fn not_found() -> Response {
    (StatusCode::NOT_FOUND, [(header::CACHE_CONTROL, "public, max-age=300")], "Image not available\n").into_response()
}

/// `data`, which ends after `time` at the latest: then it, and what's `held`
/// for it, are let go, also if nobody reads any of it.
fn at_most(
    data: impl Stream<Item = std::io::Result<Bytes>> + Send + Unpin + 'static,
    held: impl Send + 'static,
    time: Duration,
) -> impl Stream<Item = std::io::Result<Bytes>> + Send + 'static {
    // And who waits for more of it, to tell them.
    let all = Arc::new(Mutex::new((Some((data, held)), None::<Waker>)));
    let over = Arc::downgrade(&all);
    tokio::spawn(async move {
        tokio::time::sleep(time).await;
        let Some(all) = over.upgrade() else { return };
        let (_, waits) = std::mem::take(&mut *all.lock().unwrap_or_else(|e| e.into_inner()));
        if let Some(reader) = waits {
            reader.wake();
        }
    });
    let mut done = false;
    futures_util::stream::poll_fn(move |cx| {
        if done {
            return Poll::Ready(None);
        }
        let mut all = all.lock().unwrap_or_else(|e| e.into_inner());
        let next = match &mut all.0 {
            Some((data, _)) => data.poll_next_unpin(cx),
            None => Poll::Ready(Some(Err(std::io::ErrorKind::TimedOut.into()))),
        };
        all.1 = next.is_pending().then(|| cx.waker().clone());
        if matches!(next, Poll::Ready(None | Some(Err(_)))) {
            done = true;
            all.0.take();
        }
        next
    })
}

/// `GET /_image?url=…&sig=…`.
pub async fn image(State(state): State<AppState>, Query(q): Query<ImageQuery>) -> Response {
    let want = mac(&q.url);
    let signed = q.sig.len() == want.len() && q.sig.bytes().zip(want.bytes()).fold(0, |a, (x, y)| a | (x ^ y)) == 0;
    if !signed {
        return not_found();
    }
    let Ok(url) = reqwest::Url::parse(&q.url) else { return not_found() };
    // Never keel fetching itself (e.g. its own `/_image`, over and over).
    if is_own(&url, OWN.get()) || keel_hooks::check_url(&url, &state.core.config.outbound()).is_err() {
        return not_found();
    }
    let Some(turn) = state.image_turns.next(&url).await else {
        return (StatusCode::SERVICE_UNAVAILABLE, [(header::RETRY_AFTER, "5")], "Busy\n").into_response();
    };
    let began = tokio::time::Instant::now();
    let res = match state.image_client.get(url).header(header::ACCEPT, "image/*").send().await {
        Ok(res) if res.status().is_success() => res,
        Ok(res) => {
            tracing::debug!("image {}: HTTP {}", q.url, res.status());
            return not_found();
        }
        Err(e) => {
            tracing::debug!("image {}: {e}", q.url);
            return not_found();
        }
    };
    let content_type = res
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(';').next())
        .map(|v| v.trim().to_ascii_lowercase())
        .unwrap_or_default();
    if !IMAGE_TYPES.contains(&content_type.as_str()) || res.content_length().is_some_and(|n| n > MAX_IMAGE_BYTES) {
        return not_found();
    }
    let cache = sanitize_cache_control(res.headers().get(header::CACHE_CONTROL));
    // Streamed, and cut off at the limit even if the length wasn't given.
    let mut seen = 0u64;
    let body = res.bytes_stream().map(move |chunk| {
        let chunk = chunk.map_err(std::io::Error::other)?;
        seen += chunk.len() as u64;
        if seen > MAX_IMAGE_BYTES {
            return Err(std::io::Error::other("image too large"));
        }
        Ok(chunk)
    });
    let body = at_most(body, turn, MAX_TIME.saturating_sub(began.elapsed()));
    let mut out = Body::from_stream(body).into_response();
    let h = out.headers_mut();
    h.insert(header::CONTENT_TYPE, HeaderValue::from_str(&content_type).unwrap_or(HeaderValue::from_static("image/png")));
    h.insert(header::CACHE_CONTROL, cache);
    h.insert(header::CONTENT_SECURITY_POLICY, HeaderValue::from_static(IMAGE_CSP));
    h.insert(header::X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rewrites_other_servers_images() {
        let img_src = |src: &str| super::img_src(src).unwrap();
        let proxied = img_src("https://img.shields.io/badge/x-y-green.svg");
        assert!(proxied.starts_with("/_image?url=https%3A%2F%2Fimg.shields.io%2Fbadge%2Fx-y-green.svg&sig="));
        // Ways of writing another server that browsers accept.
        for sneaky in ["//evil.example/x.png", "/\\evil.example/x.png", " HTTP://evil.example/x.png", "/\t/evil.example/x.png"] {
            assert!(img_src(sneaky).starts_with("/_image?url="), "{sneaky:?}");
        }
        assert!(img_src("//evil.example/x.png").contains("url=https%3A%2F%2Fevil.example"));
        // Signatures are for the exact URL.
        let sig = |s: &str| s.rsplit("sig=").next().unwrap().to_owned();
        assert_eq!(sig(&proxied), mac("https://img.shields.io/badge/x-y-green.svg"));
        assert_ne!(sig(&proxied), mac("https://img.shields.io/badge/x-y-red.svg"));
    }

    #[test]
    fn leaves_keels_own_images() {
        let own = reqwest::Url::parse("https://git.example.com").unwrap();
        let rewrite_src = |src: &str| super::rewrite_src(src, Some(&own)).unwrap();
        assert_eq!(rewrite_src("https://git.example.com/ada/engine/raw/main/x.png"), "https://git.example.com/ada/engine/raw/main/x.png");
        assert_eq!(rewrite_src("HTTPS://GIT.example.com:443/avatars/ada"), "https://git.example.com/avatars/ada");
        assert_eq!(rewrite_src("//git.example.com/avatars/ada"), "https://git.example.com/avatars/ada");
        // Another scheme, port or host is another origin.
        for other in ["http://git.example.com/x.png", "https://git.example.com:8443/x.png", "https://git.example.com.evil.example/x.png"] {
            assert!(rewrite_src(other).starts_with("/_image?url="), "{other}");
        }
    }

    /// The browser of whoever looks at a text opens what an image in it
    /// leads to, so that has to be a file.
    #[test]
    fn pages_are_no_images() {
        let own = reqwest::Url::parse("https://git.example.com").unwrap();
        let here = |src: &str| {
            let there = rewrite_src(&format!("https://git.example.com{src}"), Some(&own));
            let here = rewrite_src(src, Some(&own));
            assert_eq!(there, here.as_ref().map(|src| format!("https://git.example.com{src}")), "{src}");
            here
        };
        for file in [
            "/ada/engine/raw/main/logo.png",
            "/ada/engine/raw/feature/x/docs/a%20b.png?x=1",
            "/ada/engine/releases/download/v1/shot.png",
            "/ada/engine/wiki/_raw/shot.png",
            "/avatars/ada",
            "/_image?url=a&sig=b",
        ] {
            assert_eq!(here(file).as_deref(), Some(file));
        }
        assert_eq!(here("/ada/engine/blob/main/docs/logo.png?raw=true").as_deref(), Some("/ada/engine/raw/main/docs/logo.png?raw=true"));
        assert_eq!(here("/ada/engine/issues/../raw/main/x.png").as_deref(), Some("/ada/engine/raw/main/x.png"));
        for page in [
            "/",
            "/ada/engine",
            "/ada/engine/issues/3",
            "/ada/engine/pull/3/files",
            "/ada/engine/raw/main/../../issues/3",
            "/ada/engine/raw/main/%2e%2E/.%2e/issues/3",
            "/ada/engine/raw/main/..\\..\\issues/3",
            "/ada/engine/raw/main",
            "/ada/engine/blob/main",
            "/logout",
        ] {
            assert_eq!(here(page), None, "{page}");
        }
        for page in ["", "?x", "#x", "ftp://example.com/x.png", "javascript:x"] {
            assert_eq!(rewrite_src(page, Some(&own)), None, "{page}");
        }
    }

    #[tokio::test]
    async fn sites_take_turns() {
        let turns = Turns::new();
        let next = |url: &str| {
            let url = reqwest::Url::parse(url).unwrap();
            let turns = &turns;
            async move { turns.next(&url).await }
        };
        let mut held = Vec::new();
        for n in 0..AT_ONCE_PER_SITE {
            held.push(next(&format!("https://{n}.slow.example/x.png")).await.expect("a turn"));
        }
        assert!(next("https://slow.example/x.png").await.is_none(), "one website has only so many");
        let mut unnamed = Vec::new();
        for n in 0..AT_ONCE_PER_SITE {
            unnamed.push(next(&format!("http://192.0.{n}.7/x.png")).await.expect("a turn"));
        }
        assert!(next("http://[2001:db8::1]/x.png").await.is_none(), "nor do all those without a name have more");
        drop(unnamed);
        let other = next("https://other.example/x.png").await.expect("others don't wait for it");
        // The next in line goes on when one is done.
        let (waited, ()) = tokio::join!(next("https://slow.example/x.png"), async { drop(held.pop()) });
        assert!(waited.is_some());
        drop((waited, other, held));
        assert_eq!(turns.all.available_permits(), AT_ONCE);
        // More than can wait are turned away at once.
        let _all = turns.here.clone().acquire_many_owned((AT_ONCE + WAITING) as u32).await.unwrap();
        assert!(next("https://other.example/x.png").await.is_none());
    }

    /// Whoever doesn't read a picture doesn't keep its turn.
    #[tokio::test(start_paused = true)]
    async fn turns_end() {
        let turns = Arc::new(Semaphore::new(3));
        let turn = || turns.clone().try_acquire_owned().unwrap();
        let some = || futures_util::stream::iter([Ok(Bytes::from("a")), Ok(Bytes::from("b"))]);
        let endless = some().chain(futures_util::stream::pending());
        let mut unread = Box::pin(at_most(endless, turn(), MAX_TIME));
        assert_eq!(unread.next().await.unwrap().unwrap(), "a");
        let mut read = Box::pin(at_most(some(), turn(), MAX_TIME));
        let failed = futures_util::stream::iter([Err(std::io::ErrorKind::InvalidData.into())]);
        let mut failed = Box::pin(at_most(failed, turn(), MAX_TIME));
        assert_eq!((read.next().await.unwrap().unwrap(), turns.available_permits()), (Bytes::from("a"), 0));
        assert!(read.next().await.is_some() && read.next().await.is_none() && read.next().await.is_none());
        assert_eq!(turns.available_permits(), 1);
        assert_eq!(failed.next().await.unwrap().unwrap_err().kind(), std::io::ErrorKind::InvalidData);
        assert!(failed.next().await.is_none());
        assert_eq!(turns.available_permits(), 2);
        tokio::time::sleep(MAX_TIME + Duration::from_millis(1)).await;
        assert_eq!(turns.available_permits(), 3);
        assert_eq!(unread.next().await.unwrap().unwrap_err().kind(), std::io::ErrorKind::TimedOut);
        assert!(unread.next().await.is_none());
        // And who reads doesn't wait longer for a server that stopped sending
        // (a timeout looks once more before it's over).
        let began = tokio::time::Instant::now();
        let mut stopped = Box::pin(at_most(some().chain(futures_util::stream::pending()), turn(), MAX_TIME));
        assert!(stopped.next().await.unwrap().is_ok() && stopped.next().await.unwrap().is_ok());
        let last = tokio::time::timeout(2 * MAX_TIME, stopped.next()).await.expect("an end");
        assert_eq!(last.unwrap().unwrap_err().kind(), std::io::ErrorKind::TimedOut);
        assert_eq!((turns.available_permits(), began.elapsed().as_secs()), (3, MAX_TIME.as_secs()));
    }

    #[test]
    fn normalizes_cache_control() {
        assert_eq!(sanitize_cache_control(Some(&HeaderValue::from_static("PRIVATE, max-age=60"))), "public, max-age=3600");
        assert_eq!(sanitize_cache_control(Some(&HeaderValue::from_static("no-store, max-age=0"))), "public, max-age=3600");
        assert_eq!(sanitize_cache_control(Some(&HeaderValue::from_static("public, max-age=600"))), "public, max-age=600");
        assert_eq!(sanitize_cache_control(None), "public, max-age=3600");
    }
}
