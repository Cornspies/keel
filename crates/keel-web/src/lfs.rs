//! The Git LFS server: the batch API and basic transfers
//! (<https://github.com/git-lfs/git-lfs/blob/main/docs/api>), under
//! `/<owner>/<repo>.git/info/lfs`, where LFS clients look for it.
//!
//! Clients authenticate like git does (password or access token, HTTP
//! Basic), or with the short-lived token the batch response and
//! `git-lfs-authenticate` (over SSH) hand out. Uploads are streamed to disk
//! and their SHA-256 checked before they're stored.

use std::sync::atomic::{AtomicU64, Ordering};

use axum::body::Body;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use futures_util::StreamExt;
use keel_core::{Access, LFS_TOKEN_SECS, LfsAccess, LfsLock, Pusher, Repo, Reservation, User, file_bytes, valid_oid};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;

use crate::AppState;
use crate::githttp::{CredentialError, TWO_FACTOR, basic_credentials, signed_in_with};
use crate::stored::{self, Stored};

const LFS_JSON: &str = "application/vnd.git-lfs+json";
const MAX_BATCH: usize = 1000;

fn reply(status: StatusCode, body: Value) -> Response {
    let mut res = (status, body.to_string()).into_response();
    res.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static(LFS_JSON));
    res
}

fn fail(status: StatusCode, msg: &str) -> Response {
    let mut res = reply(status, json!({ "message": msg }));
    if status == StatusCode::UNAUTHORIZED {
        res.headers_mut().insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("Basic realm=\"keel\""));
        res.headers_mut().insert("LFS-Authenticate", HeaderValue::from_static("Basic realm=\"keel\""));
    }
    res
}

fn internal(e: impl std::fmt::Display) -> Response {
    tracing::error!("lfs: {e}");
    fail(StatusCode::INTERNAL_SERVER_ERROR, "Internal error")
}

/// How a client showed who they are.
enum With {
    Nothing,
    /// HTTP Basic credentials.
    Credentials(Pusher),
    /// An LFS token: the header it came in, and when it expires.
    LfsToken(String, i64),
}

/// Finds the repository and checks the client may read it (or, with
/// `write`, upload to it). Like git over HTTP, anonymous clients get 401
/// for what they can't see, so private names don't leak. The user is
/// `None` for anonymous readers and for deploy keys (with a token from
/// `git-lfs-authenticate`), so after a `write` check it means a deploy key.
#[allow(clippy::result_large_err)] // the error is the response to send
async fn authorize(state: &AppState, headers: &HeaderMap, owner: &str, name: &str, write: bool) -> Result<(Repo, Option<User>), Response> {
    admit(state, headers, owner, name, write, crate::now()).await.map(|(repo, user, _)| (repo, user))
}

/// [`authorize`], and how the client showed who they are. A token from here
/// has to be one that hadn't expired `since` then.
#[allow(clippy::result_large_err)]
async fn admit(
    state: &AppState,
    headers: &HeaderMap,
    owner: &str,
    name: &str,
    write: bool,
    since: i64,
) -> Result<(Repo, Option<User>, With), Response> {
    let name = name.strip_suffix(".git").unwrap_or(name);
    let repo = state.core.repo_or_redirect(owner, name).await.map_err(internal)?;
    let bearer = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer ").or_else(|| v.strip_prefix("bearer ")));
    let (user, can_write, with) = match bearer {
        Some(token) => {
            let found = match &repo {
                Some(repo) => state.core.check_lfs_token(token.trim(), repo, since).await.map_err(internal)?,
                None => None,
            };
            let Some(LfsAccess { user, write, expires_at }) = found else {
                return Err(fail(StatusCode::UNAUTHORIZED, "Authentication required"));
            };
            (user, write, With::LfsToken(format!("Bearer {}", token.trim()), expires_at))
        }
        None => match basic_credentials(state, headers).await {
            Ok(Some((user, can_write))) => {
                let with = With::Credentials(signed_in_with(headers, &user));
                (Some(user), can_write, with)
            }
            Ok(None) => (None, false, With::Nothing),
            Err(CredentialError::Wrong) => return Err(fail(StatusCode::UNAUTHORIZED, "Wrong username or password")),
            Err(CredentialError::TwoFactor) => return Err(fail(StatusCode::FORBIDDEN, TWO_FACTOR)),
            Err(CredentialError::Locked(msg)) => return Err(fail(StatusCode::TOO_MANY_REQUESTS, &msg)),
            Err(CredentialError::Internal(e)) => return Err(internal(e)),
        },
    };
    let deploy_key = user.is_none() && matches!(with, With::LfsToken(..));
    let needed = if write { Access::Write } else { Access::Read };
    let access = match &repo {
        Some(r) if deploy_key => if can_write && !r.is_archived() { Access::Write } else { Access::Read },
        Some(r) => {
            let a = state.core.access(r, user.as_ref()).await.map_err(internal)?;
            if can_write { a } else { a.min(Access::Read) }
        }
        None => Access::None,
    };
    match repo {
        Some(repo) if access >= needed => {
            if write && state.core.is_mirror(repo.id).await.map_err(internal)? {
                return Err(fail(StatusCode::FORBIDDEN, "This repository is a mirror"));
            }
            Ok((repo, user, with))
        }
        Some(_) if deploy_key => Err(fail(StatusCode::FORBIDDEN, "This deploy key can't push to this repository")),
        _ if user.is_none() => Err(fail(StatusCode::UNAUTHORIZED, "Authentication required")),
        Some(_) if access == Access::Read => {
            Err(fail(StatusCode::FORBIDDEN, if can_write { "You can't push to this repository" } else { "This access token is read-only" }))
        }
        _ => Err(fail(StatusCode::NOT_FOUND, "Repository not found")),
    }
}

fn object_url(state: &AppState, repo: &Repo, oid: &str) -> String {
    format!("{}/{}/{}.git/info/lfs/objects/{oid}", state.core.config.base_url, repo.owner, repo.name)
}

#[derive(Deserialize)]
struct BatchRequest {
    operation: String,
    #[serde(default)]
    transfers: Vec<String>,
    objects: Vec<ObjectSpec>,
}

#[derive(Deserialize)]
struct ObjectSpec {
    oid: String,
    size: i64,
}

/// `POST …/info/lfs/objects/batch`: where to download or upload objects.
pub async fn batch(
    State(state): State<AppState>,
    Path((owner, name)): Path<(String, String)>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    let Ok(req) = serde_json::from_slice::<BatchRequest>(&body) else {
        return fail(StatusCode::UNPROCESSABLE_ENTITY, "Invalid batch request");
    };
    let upload = match req.operation.as_str() {
        "download" => false,
        "upload" => true,
        _ => return fail(StatusCode::UNPROCESSABLE_ENTITY, "operation must be download or upload"),
    };
    if !req.transfers.is_empty() && !req.transfers.iter().any(|t| t == "basic") {
        return fail(StatusCode::UNPROCESSABLE_ENTITY, "Only the basic transfer is supported");
    }
    if req.objects.len() > MAX_BATCH {
        return fail(StatusCode::UNPROCESSABLE_ENTITY, "Too many objects in one request");
    }
    let (repo, _, with) = match admit(&state, &headers, &owner, &name, upload, crate::now()).await {
        Ok(r) => r,
        Err(res) => return res,
    };
    // Transfers are authorized with a token rather than the password again.
    // One that came with this request isn't renewed: whoever has it has to
    // sign in again when it expires.
    let (auth, expires_in) = match with {
        With::Nothing => (None, LFS_TOKEN_SECS),
        With::Credentials(with) => match state.core.lfs_token(&with, &repo, upload).await {
            Ok(token) => (Some(json!({ "Authorization": format!("Bearer {token}") })), LFS_TOKEN_SECS),
            Err(e) => return internal(e),
        },
        With::LfsToken(header, expires_at) => (Some(json!({ "Authorization": header })), (expires_at - crate::now()).max(1)),
    };
    let max = state.core.config.lfs_max_bytes;
    let mut room = if upload {
        let wanted = req.objects.iter().map(|o| file_bytes(o.size.max(0) as u64)).fold(0, u64::saturating_add);
        match state.core.storage_room(repo.owner_id, wanted).await {
            Ok(r) => r,
            Err(e) => return internal(e),
        }
    } else {
        None
    };
    let mut objects = Vec::new();
    for o in req.objects {
        let mut out = json!({ "oid": o.oid, "size": o.size, "authenticated": true });
        if !valid_oid(&o.oid) || o.size < 0 {
            out["error"] = json!({ "code": 422, "message": "Invalid object" });
            objects.push(out);
            continue;
        }
        let stored = match state.core.lfs_object(repo.id, &o.oid).await {
            Ok(s) => s,
            Err(e) => return internal(e),
        };
        let mut action = json!({ "href": object_url(&state, &repo, &o.oid), "expires_in": expires_in });
        if let Some(a) = &auth {
            action["header"] = a.clone();
        }
        match (upload, stored) {
            (false, Some(_)) => out["actions"] = json!({ "download": action }),
            (false, None) => out["error"] = json!({ "code": 404, "message": "Object does not exist" }),
            (true, Some(_)) => {} // already there
            (true, None) if o.size as u64 > max => {
                let msg = format!("Larger than this server's limit of {} MiB", max >> 20);
                out["error"] = json!({ "code": 422, "message": msg });
            }
            (true, None) if room.is_some_and(|r| file_bytes(o.size as u64) > r) => {
                let msg = format!("{} is out of storage on this server", repo.owner);
                out["error"] = json!({ "code": 507, "message": msg });
            }
            (true, None) => {
                if let Some(r) = room.as_mut() {
                    *r -= file_bytes(o.size as u64);
                }
                out["actions"] = json!({ "upload": action });
            }
        }
        objects.push(out);
    }
    reply(StatusCode::OK, json!({ "transfer": "basic", "objects": objects, "hash_algo": "sha256" }))
}

/// `GET …/info/lfs/objects/<oid>`.
pub async fn download(
    State(state): State<AppState>,
    Path((owner, name, oid)): Path<(String, String, String)>,
    headers: HeaderMap,
) -> Response {
    let (repo, _) = match authorize(&state, &headers, &owner, &name, false).await {
        Ok(r) => r,
        Err(res) => return res,
    };
    if !valid_oid(&oid) {
        return fail(StatusCode::NOT_FOUND, "Object does not exist");
    }
    match state.core.lfs_object(repo.id, &oid).await {
        Ok(Some(size)) => {
            state.core.metrics().lfs_transfer("download", size);
            let file = object(&state, &repo, &oid, size, "application/octet-stream");
            stored::send(file, &headers).await.unwrap_or_else(internal)
        }
        Ok(None) => fail(StatusCode::NOT_FOUND, "Object does not exist"),
        Err(e) => internal(e),
    }
}

/// A stored object of `repo`, to send.
pub(crate) fn object<'a>(state: &AppState, repo: &Repo, oid: &str, size: u64, content_type: &'a str) -> Stored<'a> {
    Stored { path: state.core.lfs_path(oid), size, etag: format!("\"{oid}\""), private: repo.is_private, content_type }
}

/// `PUT …/info/lfs/objects/<oid>`: stores an upload if its content matches.
pub async fn upload(
    State(state): State<AppState>,
    Path((owner, name, oid)): Path<(String, String, String)>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let (started, since) = (std::time::Instant::now(), crate::now());
    let (mut repo, _) = match authorize(&state, &headers, &owner, &name, true).await {
        Ok(r) => r,
        Err(res) => return res,
    };
    if !valid_oid(&oid) {
        return fail(StatusCode::UNPROCESSABLE_ENTITY, "Invalid object id");
    }
    let announced = crate::announced(&headers);
    if announced.is_some_and(|size| size > state.core.config.lfs_max_bytes) {
        return too_large(&state);
    }
    let room = match state.core.reserve_file(repo.owner_id, announced).await {
        Ok(room) => room,
        Err(keel_core::Error::Invalid(msg)) => return fail(StatusCode::INSUFFICIENT_STORAGE, &msg),
        Err(e) => return internal(e),
    };
    match receive(&state, &oid, body, &room).await {
        Ok(Ok((tmp, size))) => {
            // If receiving it took a while, the repository may have been
            // deleted, or whoever sends it may have lost their access. (That
            // their token was only good for so long doesn't matter: a large
            // file can take hours.)
            if started.elapsed() > std::time::Duration::from_secs(5) {
                repo = match admit(&state, &headers, &owner, &name, true, since).await {
                    Ok((repo, ..)) => repo,
                    Err(res) => return res,
                };
            }
            match state.core.lfs_store(repo.id, tmp.path(), &oid, size, room).await {
                Ok(()) => {
                    state.core.metrics().lfs_transfer("upload", size);
                    StatusCode::OK.into_response()
                }
                Err(keel_core::Error::Invalid(msg)) => fail(StatusCode::INSUFFICIENT_STORAGE, &msg),
                Err(e) => internal(e),
            }
        }
        Ok(Err(res)) => res,
        Err(e) => internal(e),
    }
}

/// Whether `e`, a request body's error, is the client's falling behind.
fn timed_out(e: &(dyn std::error::Error + 'static)) -> bool {
    let mut next = Some(e);
    while let Some(e) = next {
        if e.downcast_ref::<std::io::Error>().is_some_and(|e| e.kind() == std::io::ErrorKind::TimedOut) {
            return true;
        }
        next = e.source();
    }
    false
}

fn too_large(state: &AppState) -> Response {
    let max = state.core.config.lfs_max_bytes;
    fail(StatusCode::PAYLOAD_TOO_LARGE, &format!("Larger than this server's limit of {} MiB", max >> 20))
}

/// Writes an upload to a temporary file while hashing it. Returns the guarded
/// file (for `lfs_store` to move into place) and its size, or the response for
/// a bad upload. `room` was reserved for it, and grows with it if need be.
async fn receive(state: &AppState, oid: &str, body: Body, room: &Reservation) -> std::io::Result<Result<(crate::TempFile, u64), Response>> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let tmp_dir = state.core.lfs_tmp_dir();
    tokio::fs::create_dir_all(&tmp_dir).await?;
    let mut tmp = crate::TempFile::new(
        tmp_dir.join(format!("{}-{}-{}", std::process::id(), crate::now(), NEXT.fetch_add(1, Ordering::Relaxed))),
    );
    let max = state.core.config.lfs_max_bytes;
    let result: std::io::Result<Result<u64, Response>> = async {
        let mut file = tokio::fs::File::create(tmp.path()).await?;
        let mut hasher = Sha256::new();
        let mut size = 0u64;
        let mut stream = body.into_data_stream();
        while let Some(chunk) = stream.next().await {
            // The client stopped sending (see `RequestBody` in keel's
            // main.rs) or went away: its failure, not the server's.
            let chunk = match chunk {
                Ok(chunk) => chunk,
                Err(e) => {
                    tracing::debug!("lfs upload: {e}");
                    return Ok(Err(if timed_out(&e) {
                        fail(StatusCode::REQUEST_TIMEOUT, "The rest of the upload didn't arrive in time")
                    } else {
                        fail(StatusCode::BAD_REQUEST, "The upload didn't arrive")
                    }));
                }
            };
            size += chunk.len() as u64;
            if size > max {
                return Ok(Err(too_large(state)));
            }
            if room.hold(file_bytes(size)).is_err() {
                return Ok(Err(fail(StatusCode::INSUFFICIENT_STORAGE, "The repository's owner is out of storage on this server")));
            }
            hasher.update(&chunk);
            file.write_all(&chunk).await?;
        }
        file.sync_all().await?;
        if hex::encode(hasher.finalize()) != oid {
            return Ok(Err(fail(StatusCode::UNPROCESSABLE_ENTITY, "The content doesn't match the object id")));
        }
        Ok(Ok(size))
    }
    .await;
    if !matches!(result, Ok(Ok(_))) {
        let _ = tokio::fs::remove_file(tmp.path()).await;
        tmp.persist();
    }
    Ok(result?.map(|size| (tmp, size)))
}

// ---------------------------------------------------------------------------
// File locking (https://github.com/git-lfs/git-lfs/blob/main/docs/api/locking.md)
// ---------------------------------------------------------------------------

const LOCK_PAGE: i64 = 100;
const DEPLOY_KEY_LOCKS: &str = "Deploy keys can't lock files; locks belong to people";

fn lock_json(l: &LfsLock) -> Value {
    json!({
        "id": l.id.to_string(),
        "path": l.path,
        "locked_at": keel_core::json_time(l.created_at),
        "owner": { "name": l.owner },
    })
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct RefSpec {
    name: String,
}

#[derive(Deserialize)]
struct NewLock {
    path: String,
    #[serde(default, rename = "ref")]
    ref_spec: RefSpec,
}

/// `POST …/info/lfs/locks`: locks a file.
pub async fn create_lock(
    State(state): State<AppState>,
    Path((owner, name)): Path<(String, String)>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    let (repo, user) = match authorize(&state, &headers, &owner, &name, true).await {
        Ok(r) => r,
        Err(res) => return res,
    };
    let Some(user) = user else { return fail(StatusCode::FORBIDDEN, DEPLOY_KEY_LOCKS) };
    let Ok(req) = serde_json::from_slice::<NewLock>(&body) else {
        return fail(StatusCode::UNPROCESSABLE_ENTITY, "Invalid lock request");
    };
    match state.core.create_lfs_lock(repo.id, &user, &req.path, &req.ref_spec.name).await {
        Ok(Ok(lock)) => reply(StatusCode::CREATED, json!({ "lock": lock_json(&lock) })),
        Ok(Err(existing)) => reply(StatusCode::CONFLICT, json!({ "lock": lock_json(&existing), "message": "already created lock" })),
        Err(keel_core::Error::Invalid(msg)) => fail(StatusCode::UNPROCESSABLE_ENTITY, &msg),
        Err(e) => internal(e),
    }
}

#[derive(Deserialize, Default)]
#[serde(default)]
pub struct LockQuery {
    path: Option<String>,
    id: Option<String>,
    cursor: Option<String>,
    limit: Option<String>,
}

fn page_params(cursor: Option<&str>, limit: Option<&str>) -> (i64, i64) {
    let after = cursor.and_then(|c| c.parse().ok()).unwrap_or(0);
    let limit = limit.and_then(|l| l.parse().ok()).unwrap_or(LOCK_PAGE).clamp(1, LOCK_PAGE);
    (after, limit)
}

/// `GET …/info/lfs/locks`: lists locks.
pub async fn list_locks(
    State(state): State<AppState>,
    Path((owner, name)): Path<(String, String)>,
    axum::extract::Query(q): axum::extract::Query<LockQuery>,
    headers: HeaderMap,
) -> Response {
    let (repo, _) = match authorize(&state, &headers, &owner, &name, false).await {
        Ok(r) => r,
        Err(res) => return res,
    };
    let (after, limit) = page_params(q.cursor.as_deref(), q.limit.as_deref());
    let id = match q.id.as_deref().filter(|i| !i.is_empty()) {
        Some(i) => match i.parse() {
            Ok(i) => Some(i),
            Err(_) => return reply(StatusCode::OK, json!({ "locks": [] })),
        },
        None => None,
    };
    let path = q.path.as_deref().filter(|p| !p.is_empty()).map(|p| p.trim_start_matches('/'));
    match state.core.lfs_locks(repo.id, path, id, after, limit + 1).await {
        Ok(mut locks) => {
            let next = (locks.len() as i64 > limit).then(|| locks[limit as usize - 1].id.to_string());
            locks.truncate(limit as usize);
            let mut body = json!({ "locks": locks.iter().map(lock_json).collect::<Vec<_>>() });
            if let Some(n) = next {
                body["next_cursor"] = json!(n);
            }
            reply(StatusCode::OK, body)
        }
        Err(e) => internal(e),
    }
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct VerifyRequest {
    cursor: Option<String>,
    limit: Option<i64>,
}

/// `POST …/info/lfs/locks/verify`: the pusher's locks and everyone
/// else's, so the client can refuse to push changes to others' files.
pub async fn verify_locks(
    State(state): State<AppState>,
    Path((owner, name)): Path<(String, String)>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    let (repo, user) = match authorize(&state, &headers, &owner, &name, true).await {
        Ok(r) => r,
        Err(res) => return res,
    };
    // A deploy key holds no locks: every lock is someone else's.
    let req: VerifyRequest = serde_json::from_slice(&body).unwrap_or_default();
    let limit = req.limit.map(|l| l.to_string());
    let (after, limit) = page_params(req.cursor.as_deref(), limit.as_deref());
    match state.core.lfs_locks(repo.id, None, None, after, limit + 1).await {
        Ok(mut locks) => {
            let next = (locks.len() as i64 > limit).then(|| locks[limit as usize - 1].id.to_string());
            locks.truncate(limit as usize);
            let (ours, theirs): (Vec<_>, Vec<_>) = locks.iter().partition(|l| user.as_ref().is_some_and(|u| l.owner_id == u.id));
            let mut body = json!({
                "ours": ours.into_iter().map(lock_json).collect::<Vec<_>>(),
                "theirs": theirs.into_iter().map(lock_json).collect::<Vec<_>>(),
            });
            if let Some(n) = next {
                body["next_cursor"] = json!(n);
            }
            reply(StatusCode::OK, body)
        }
        Err(e) => internal(e),
    }
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct UnlockRequest {
    force: bool,
}

/// `POST …/info/lfs/locks/<id>/unlock`: your own lock, or (with `force`,
/// for repository admins) anyone's.
pub async fn unlock(
    State(state): State<AppState>,
    Path((owner, name, id)): Path<(String, String, String)>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    let (repo, user) = match authorize(&state, &headers, &owner, &name, true).await {
        Ok(r) => r,
        Err(res) => return res,
    };
    let Some(user) = user else { return fail(StatusCode::FORBIDDEN, DEPLOY_KEY_LOCKS) };
    let req: UnlockRequest = serde_json::from_slice(&body).unwrap_or_default();
    let Ok(id) = id.parse::<i64>() else { return fail(StatusCode::NOT_FOUND, "Lock not found") };
    let lock = match state.core.lfs_locks(repo.id, None, Some(id), 0, 1).await {
        Ok(l) => l.into_iter().next(),
        Err(e) => return internal(e),
    };
    let Some(lock) = lock else { return fail(StatusCode::NOT_FOUND, "Lock not found") };
    if lock.owner_id != user.id {
        if !req.force {
            return fail(StatusCode::FORBIDDEN, &format!("{} holds this lock; only they can unlock it (or an admin, with --force)", lock.owner));
        }
        match state.core.access(&repo, Some(&user)).await {
            Ok(a) if a >= Access::Admin => {}
            Ok(_) => return fail(StatusCode::FORBIDDEN, "Only repository admins can break others' locks"),
            Err(e) => return internal(e),
        }
    }
    match state.core.delete_lfs_lock(repo.id, lock.id).await {
        Ok(()) => reply(StatusCode::OK, json!({ "lock": lock_json(&lock) })),
        Err(e) => internal(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::Site;

    /// An upload whose client stops sending, or goes away, is the client's
    /// failure: `408` or `400`, not `500`.
    #[tokio::test]
    async fn uploads_that_dont_arrive_are_the_clients_failure() {
        let dir = std::env::temp_dir().join(format!("keel-web-lfs-{}", std::process::id()));
        let config = keel_core::Config { data_dir: dir.clone(), ..keel_core::Config::default() };
        let state = AppState::build(keel_core::Core::open(config).await.unwrap());
        let oid = "a".repeat(64);
        for (kind, status) in [
            (std::io::ErrorKind::TimedOut, StatusCode::REQUEST_TIMEOUT),
            (std::io::ErrorKind::ConnectionReset, StatusCode::BAD_REQUEST),
        ] {
            let chunks: Vec<std::io::Result<bytes::Bytes>> =
                vec![Ok(bytes::Bytes::from_static(b"some")), Err(std::io::Error::new(kind, "the client stopped sending"))];
            let body = Body::from_stream(futures_util::stream::iter(chunks));
            let room = state.core.reserve_file(1, None).await.unwrap();
            let res = receive(&state, &oid, body, &room).await.unwrap().err().expect("refused");
            assert_eq!(res.status(), status, "{kind:?}");
        }
        assert!(std::fs::read_dir(state.core.lfs_tmp_dir()).unwrap().next().is_none(), "nothing left behind");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Several uploads at once can't each use the same free space.
    #[tokio::test]
    async fn uploads_at_once_share_the_room() {
        const MIB: usize = 1 << 20;
        let site = Site::start("lfs-room", |config| {
            config.quota_bytes = Some(5 * MIB as u64);
            config.lfs_max_bytes = 4 * MIB as u64;
        })
        .await;
        let core = &site.state.core;
        let bob = site.user("bob").await;
        core.create_repo(&bob, "x", "", false).await.unwrap();
        let client = reqwest::Client::new();
        let put = |content: Vec<u8>, body: Option<reqwest::Body>| {
            let url = format!("{}/bob/x.git/info/lfs/objects/{}", core.config.base_url, hex::encode(Sha256::digest(&content)));
            let request = client.put(url).basic_auth("bob", Some("password1"));
            let answer = request.body(body.unwrap_or_else(|| content.into())).send();
            async { answer.await.unwrap().status().as_u16() }
        };
        let of = |n: u8, mib: usize| vec![n; mib * MIB];
        assert_eq!(put(of(1, 5), None).await, 413, "more than any file may have");

        // One that's on its way, whose size is known.
        let (first, content) = (of(2, 3), of(2, 3));
        let (go_on, waits) = tokio::sync::oneshot::channel::<()>();
        let slowly = futures_util::stream::iter([Ok::<_, std::io::Error>(first[..MIB].to_vec())])
            .chain(futures_util::stream::once(async move {
                waits.await.unwrap();
                Ok(first[MIB..].to_vec())
            }));
        let url = format!("{}/bob/x.git/info/lfs/objects/{}", core.config.base_url, hex::encode(Sha256::digest(&content)));
        let slow = client
            .put(url)
            .basic_auth("bob", Some("password1"))
            .header("Content-Length", content.len())
            .body(reqwest::Body::wrap_stream(slowly))
            .send();
        let others = async {
            while core.storage_room(bob.id, 0).await.unwrap().unwrap() > 2 * MIB as u64 {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            assert_eq!(put(of(3, 3), None).await, 507);
            // The same without saying how long it is.
            let chunks: Vec<std::io::Result<Vec<u8>>> = of(4, 3).chunks(64 << 10).map(|c| Ok(c.to_vec())).collect();
            assert_eq!(put(of(4, 3), Some(reqwest::Body::wrap_stream(futures_util::stream::iter(chunks)))).await, 507);
            assert_eq!(put(of(5, 1), None).await, 200, "there's room for a smaller one");
            go_on.send(()).unwrap();
        };
        let (slow, ()) = tokio::join!(slow, others);
        assert_eq!(slow.unwrap().status(), 200);
        assert_eq!(put(of(6, 1), None).await, 507, "now they are stored");
        let room = core.storage_room(bob.id, 0).await.unwrap().unwrap();
        assert!((0..=MIB as u64).contains(&room), "{room}");
        assert!(std::fs::read_dir(core.lfs_tmp_dir()).unwrap().next().is_none(), "nothing left behind");
    }
}
