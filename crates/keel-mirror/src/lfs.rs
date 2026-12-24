//! A Git LFS client (batch API, basic transfers), for mirrors.

use std::time::Duration;

use futures_util::StreamExt;
use keel_core::{Core, MirrorRemote, file_bytes};
use serde::Deserialize;
use serde_json::json;
use sha2::{Digest, Sha256};

use crate::json::{List, pairs, text};
use crate::{Clock, DELETED, IDLE, TempFile, ask, message, read_capped, save, time_for, why};

const LFS_JSON: &str = "application/vnd.git-lfs+json";
/// Objects per batch request.
const BATCH: usize = 100;
/// Most bytes a batch response may have (for 100 objects, which take a few
/// KiB each at most).
const MAX_BATCH_ANSWER: usize = 8 << 20;
/// After as many requests in a row that a server doesn't answer as it
/// should, nothing more is asked of it.
const MAX_REFUSED: usize = 3;
/// How long a server may take to store a file once it has all of it.
const STORING: Duration = Duration::from_secs(300);

/// Where the LFS server of the repository at `url` is, by the convention
/// LFS clients use.
pub fn endpoint(url: &str) -> String {
    let url = url.trim_end_matches('/');
    if url.ends_with(".git") { format!("{url}/info/lfs") } else { format!("{url}.git/info/lfs") }
}

pub(crate) use keel_hooks::check_url;

#[derive(Default, Deserialize)]
#[serde(default)]
struct BatchResponse {
    objects: List<BatchObject, BATCH>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct BatchObject {
    #[serde(deserialize_with = "text")]
    oid: String,
    actions: Option<Actions>,
    error: Option<ServerError>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Actions {
    download: Option<Action>,
    upload: Option<Action>,
    verify: Option<Action>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Action {
    #[serde(deserialize_with = "text")]
    href: String,
    #[serde(deserialize_with = "pairs")]
    header: Vec<(String, String)>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct ServerError {
    #[serde(deserialize_with = "text")]
    message: String,
}

impl ServerError {
    /// What the server said, if it isn't too much.
    fn short(&self) -> String {
        self.message.chars().take(300).collect()
    }
}

/// Whether two URLs have the same scheme, host and port, so credentials for
/// one may go to the other.
pub(crate) fn same_origin(a: &reqwest::Url, b: &reqwest::Url) -> bool {
    a.scheme() == b.scheme() && a.host_str() == b.host_str() && a.port_or_known_default() == b.port_or_known_default()
}

/// Whether a server's action may set header `name`. Not headers about the
/// connection or the body, which keel sets, nor `Host`, which would pick
/// another site at the address that was checked.
fn action_header_allowed(name: &str) -> bool {
    const KEEL_SETS: &[&str] = &[
        "host", "content-length", "transfer-encoding", "connection", "keep-alive", "upgrade", "te", "trailer",
        "expect", "cookie",
    ];
    let name = name.to_ascii_lowercase();
    !KEEL_SETS.contains(&name.as_str()) && !name.starts_with("proxy-")
}

/// A request to `url` with the action's headers, and the remote's
/// credentials if the action brings none and it's the remote's origin
/// (not, say, plain HTTP on the same host).
fn request(client: &reqwest::Client, core: &Core, method: reqwest::Method, remote: &MirrorRemote, action: &Action) -> Result<reqwest::RequestBuilder, String> {
    let url = reqwest::Url::parse(&action.href).map_err(|_| "the server sent an invalid URL".to_owned())?;
    check_url(&url, &core.config.outbound())?;
    let same_host = reqwest::Url::parse(&remote.url).is_ok_and(|r| same_origin(&r, &url));
    let mut req = client.request(method, url);
    let mut has_auth = false;
    for (k, v) in action.header.iter().filter(|(k, _)| action_header_allowed(k)) {
        has_auth |= k.eq_ignore_ascii_case("authorization");
        req = req.header(k, v);
    }
    if !has_auth && same_host && (!remote.username.is_empty() || !remote.password.is_empty()) {
        req = req.basic_auth(&remote.username, Some(&remote.password));
    }
    Ok(req)
}

async fn batch(client: &reqwest::Client, core: &Core, remote: &MirrorRemote, operation: &str, objects: &[(String, u64)]) -> Result<Vec<BatchObject>, String> {
    let url = reqwest::Url::parse(&format!("{}/objects/batch", endpoint(&remote.url))).map_err(|e| e.to_string())?;
    check_url(&url, &core.config.outbound())?;
    let body = json!({
        "operation": operation,
        "transfers": ["basic"],
        "objects": objects.iter().map(|(oid, size)| json!({ "oid": oid, "size": size })).collect::<Vec<_>>(),
    });
    let mut req = client
        .post(url)
        .header("Accept", LFS_JSON)
        .header("Content-Type", LFS_JSON)
        .body(body.to_string());
    if !remote.username.is_empty() || !remote.password.is_empty() {
        req = req.basic_auth(&remote.username, Some(&remote.password));
    }
    let res = req.send().await.map_err(|e| format!("batch request failed: {}", why(e)))?;
    let status = res.status();
    let answer = read_capped(res, MAX_BATCH_ANSWER).await.map_err(|e| format!("the batch response couldn't be read: {e}"))?;
    if !status.is_success() {
        let said = serde_json::from_slice::<ServerError>(&answer).unwrap_or_default().short();
        return Err(format!("the server said: {}", if said.is_empty() { status.to_string() } else { said }));
    }
    serde_json::from_slice::<BatchResponse>(&answer)
        .map(|r| r.objects.items)
        .map_err(|_| "the server's batch response isn't valid".to_owned())
}

/// Whether the repository was deleted, so that nothing more needs to be
/// downloaded for it.
async fn gone(core: &Core, repo_id: i64) -> bool {
    matches!(core.repo_by_id(repo_id).await, Ok(None))
}

/// How downloading files went.
#[derive(Default)]
pub(crate) struct Downloaded {
    /// The ones still missing, in the order in which to try them next: first
    /// those that weren't tried now.
    pub missing: Vec<(String, u64)>,
    /// What went wrong, if something did, as a part of a sentence.
    pub problem: Option<String>,
    /// The time was up before all of them were tried.
    pub unfinished: bool,
}

/// Why a file wasn't downloaded.
enum Refused {
    /// Something is wrong with it, or getting it.
    This(String),
    /// There's no room for it.
    NoRoom(String),
}

impl From<String> for Refused {
    fn from(why: String) -> Self {
        Self::This(why)
    }
}

/// Downloads `wanted` objects into the store for `repo_id`, until the clock
/// is up.
pub(crate) async fn download(
    core: &Core,
    client: &reqwest::Client,
    repo_id: i64,
    remote: &MirrorRemote,
    wanted: &[(String, u64)],
    clock: &Clock,
) -> Downloaded {
    let (mut failed, mut problem) = (Vec::new(), None);
    let (mut tried, mut refused, mut unfinished) = (0, 0, false);
    'files: for chunk in wanted.chunks(BATCH) {
        if clock.is_up() {
            unfinished = true;
            break;
        }
        let objects = match batch(client, core, remote, "download", chunk).await {
            Ok(objects) => objects,
            Err(e) => {
                problem.get_or_insert(e);
                failed.extend_from_slice(chunk);
                tried += chunk.len();
                refused += 1;
                if refused == MAX_REFUSED {
                    break;
                }
                continue;
            }
        };
        refused = 0;
        for (oid, size) in chunk {
            if clock.is_up() {
                unfinished = true;
                break 'files;
            }
            if gone(core, repo_id).await {
                problem = Some(DELETED.into());
                break 'files;
            }
            tried += 1;
            let result = match objects.iter().find(|o| &o.oid == oid) {
                Some(BatchObject { error: Some(e), .. }) => Err(Refused::This(format!("{oid}: {}", e.short()))),
                Some(BatchObject { actions: Some(Actions { download: Some(a), .. }), .. }) => {
                    fetch(core, client, repo_id, remote, a, oid, *size).await
                }
                _ => Err(Refused::This(format!("the server didn't offer {oid}"))),
            };
            match result {
                Ok(()) => clock.stored(*size),
                Err(Refused::This(e)) => {
                    failed.push((oid.clone(), *size));
                    problem.get_or_insert(e);
                }
                // Asking for the others would most likely be in vain; the
                // next time, they come first.
                Err(Refused::NoRoom(e)) => {
                    failed.push((oid.clone(), *size));
                    problem = Some(e);
                    break 'files;
                }
            }
        }
    }
    let untried = &wanted[tried..];
    // (Those that there was no time for aren't a problem.)
    let count = failed.len() + if unfinished { 0 } else { untried.len() };
    let problem = problem.map(|p| match count {
        _ if p == DELETED => p,
        1 => format!("a Git LFS file couldn't be downloaded: {p}"),
        _ => format!("{count} Git LFS files couldn't be downloaded; first: {p}"),
    });
    let missing = untried.iter().cloned().chain(failed).collect();
    Downloaded { missing, problem, unfinished }
}

/// Downloads one object, checking its size and content as it streams in.
async fn fetch(core: &Core, client: &reqwest::Client, repo_id: i64, remote: &MirrorRemote, action: &Action, oid: &str, size: u64) -> Result<(), Refused> {
    let max = core.config.lfs_max_bytes;
    if size > max {
        return Err(Refused::This(format!("{oid} is larger than this server's limit of {} MiB", max >> 20)));
    }
    let room = core.reserve_repo_storage(repo_id, file_bytes(size)).await.map_err(|e| Refused::NoRoom(message(e)))?;
    let failed = |e: String| format!("{oid}: {e}");
    let res = ask(request(client, core, reqwest::Method::GET, remote, action)?, size).await.map_err(failed)?;
    let (tmp, mut file) = TempFile::create(&core.lfs_tmp_dir(), "mirror").await.map_err(|e| failed(e.to_string()))?;
    let mut hasher = Sha256::new();
    let got = save(res, &mut file, |part, so_far| {
        hasher.update(part);
        if so_far > size { Err("it's larger than announced".into()) } else { Ok(()) }
    })
    .await
    .map_err(failed)?;
    if hex::encode(hasher.finalize()) != oid {
        return Err(Refused::This(format!("{oid} arrived with different content")));
    }
    core.lfs_store(repo_id, &tmp.0, oid, got, room).await.map_err(message)?;
    core.metrics().lfs_transfer("mirror_download", got);
    Ok(())
}

/// Uploads stored `files` to the LFS server of the push mirror `id`, which
/// is at `remote` (skipping those it has), until the clock is up. Returns
/// whether it has all of them now.
pub(crate) async fn upload(
    core: &Core,
    client: &reqwest::Client,
    id: i64,
    remote: &MirrorRemote,
    files: &[(String, u64)],
    clock: &Clock,
) -> Result<bool, String> {
    for chunk in files.chunks(BATCH) {
        if clock.is_up() {
            return Ok(false);
        }
        for object in batch(client, core, remote, "upload", chunk).await? {
            if clock.is_up() {
                return Ok(false);
            }
            let Some((oid, size)) = chunk.iter().find(|(oid, _)| *oid == object.oid) else { continue };
            if let Some(e) = object.error {
                return Err(format!("{oid}: {}", e.short()));
            }
            let Some(actions) = object.actions else { continue }; // the server has it already
            if core.push_mirror_remote(id).await.map_err(message)?.as_ref() != Some(remote) {
                return Err("the mirror was removed or changed meanwhile".into());
            }
            if let Some(up) = &actions.upload {
                send(core, client, remote, up, oid, *size).await.map_err(|e| format!("uploading {oid}: {e}"))?;
                core.metrics().lfs_transfer("mirror_upload", *size);
            }
            if let Some(verify) = &actions.verify {
                let res = request(client, core, reqwest::Method::POST, remote, verify)?
                    .header("Content-Type", LFS_JSON)
                    .header("Accept", LFS_JSON)
                    .body(json!({ "oid": oid, "size": size }).to_string())
                    .send()
                    .await
                    .map_err(|e| format!("verifying {oid}: {}", why(e)))?;
                if !res.status().is_success() {
                    return Err(format!("verifying {oid}: the server answered {}", res.status()));
                }
            }
            clock.stored(*size);
        }
    }
    Ok(true)
}

/// Sends one object. The request only ends once the server answers, which is
/// after all of it was sent, so it's watched meanwhile.
async fn send(core: &Core, client: &reqwest::Client, remote: &MirrorRemote, action: &Action, oid: &str, size: u64) -> Result<(), String> {
    let file = tokio::fs::File::open(core.lfs_path(oid)).await.map_err(|e| e.to_string())?;
    // Told of each part that the connection takes, and dropped after the last.
    let (taken, mut watched) = tokio::sync::watch::channel(());
    let body = tokio_util::io::ReaderStream::with_capacity(file, 64 << 10).inspect(move |_| taken.send_replace(()));
    let request = request(client, core, reqwest::Method::PUT, remote, action)?
        .header("Content-Type", "application/octet-stream")
        .header("Content-Length", size.to_string())
        .body(reqwest::Body::wrap_stream(body))
        .timeout(time_for(size));
    let stands_still = async {
        while let Ok(more) = tokio::time::timeout(IDLE, watched.changed()).await {
            if more.is_err() {
                tokio::time::sleep(STORING).await;
                return "the server didn't answer";
            }
        }
        "the server stopped taking it"
    };
    let res = tokio::select! {
        res = request.send() => res.map_err(why)?,
        problem = stands_still => return Err(problem.into()),
    };
    if res.status().is_success() { Ok(()) } else { Err(format!("the server answered {}", res.status())) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use keel_core::Outbound;

    #[test]
    fn endpoints_and_urls() {
        assert_eq!(endpoint("https://github.com/a/b.git"), "https://github.com/a/b.git/info/lfs");
        assert_eq!(endpoint("https://github.com/a/b"), "https://github.com/a/b.git/info/lfs");
        assert_eq!(endpoint("https://github.com/a/b/"), "https://github.com/a/b.git/info/lfs");
        let url = |s: &str| reqwest::Url::parse(s).unwrap();
        let (strict, open) = (Outbound::default(), Outbound { allow_private: true, ..Outbound::default() });
        assert!(check_url(&url("https://media.example.com/x"), &strict).is_ok());
        assert!(check_url(&url("http://127.0.0.1/x"), &strict).is_err());
        assert!(check_url(&url("http://[::1]/x"), &strict).is_err());
        assert!(check_url(&url("http://127.0.0.1/x"), &open).is_ok());
        assert!(check_url(&url("file:///etc/passwd"), &open).is_err());
        let blocked = Outbound { blocked: vec![keel_core::Network::parse("203.0.113.0/24").unwrap()], ..open };
        assert!(check_url(&url("http://203.0.113.7/x"), &blocked).is_err());
        assert!(check_url(&url("http://198.51.100.7/x"), &blocked).is_ok());

        assert!(action_header_allowed("Authorization") && action_header_allowed("x-amz-date"));
        for header in ["Host", "content-length", "Transfer-Encoding", "Proxy-Authorization", "Cookie"] {
            assert!(!action_header_allowed(header), "{header}");
        }

        assert!(same_origin(&url("https://git.example/a"), &url("https://git.example:443/b")));
        assert!(!same_origin(&url("https://git.example/a"), &url("http://git.example/a")), "plain HTTP");
        assert!(!same_origin(&url("https://git.example/a"), &url("https://git.example:8443/a")));
        assert!(!same_origin(&url("https://git.example/a"), &url("https://media.example/a")));
    }
}
