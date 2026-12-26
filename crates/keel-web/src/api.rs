//! The JSON API under `/api/v1`, for scripts and integrations.
//!
//! It follows GitHub's REST API where that's easy (paths, field names,
//! `page`/`per_page` with `Link` headers, `{"message": …}` errors), so
//! existing clients and habits mostly carry over. Callers authenticate
//! with a personal access token (`Authorization: Bearer <token>`, `token
//! <token>` or Basic with the token as password); read-only tokens can only
//! read, and only tokens created for it change their owner's SSH and GPG
//! keys. Without a token, public repositories are readable. Cookies are
//! ignored, so there is nothing to forge cross-site.

use std::collections::HashMap;

use axum::extract::{FromRequest, FromRequestParts, OriginalUri, Query, State};
use axum::http::request::Parts;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, put};
use axum::{Json, Router};
use base64::Engine;
use keel_core::{
    Access, BranchRule, Issue, IssueFilter, Repo, RepoChange, Seen, User, Verdict, Verification, json_time, label_json,
    looks_like_token, rule_for,
};
use keel_git::{CommitDetail, EntryKind, Oid};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::session::basic_auth;
use crate::{AppError, AppState};

/// Files larger than this aren't returned by `contents`.
const MAX_CONTENT: usize = 10 * 1024 * 1024;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/v1", get(index))
        .route("/api/v1/version", get(version))
        .route("/api/v1/user", get(me))
        .route("/api/v1/user/repos", get(my_repos).post(create_my_repo))
        .route("/api/v1/user/starred", get(my_starred))
        .route("/api/v1/user/keys", get(my_ssh_keys).post(add_ssh_key))
        .route("/api/v1/user/keys/{id}", get(my_ssh_key).delete(delete_ssh_key))
        .route("/api/v1/user/gpg_keys", get(my_gpg_keys).post(add_gpg_key))
        .route("/api/v1/user/gpg_keys/{id}", get(my_gpg_key).delete(delete_gpg_key))
        .route("/api/v1/user/starred/{owner}/{repo}", get(is_starred).put(star).delete(unstar))
        .route("/api/v1/users/{name}/starred", get(user_starred))
        .route("/api/v1/repos/{owner}/{repo}/stargazers", get(stargazers))
        .route("/api/v1/repos/{owner}/{repo}/keys", get(deploy_keys).post(add_deploy_key))
        .route("/api/v1/repos/{owner}/{repo}/keys/{id}", get(deploy_key).delete(delete_deploy_key))
        .route("/api/v1/repos/{owner}/{repo}/issues/{number}/reactions", get(issue_reactions).post(add_issue_reaction))
        .route("/api/v1/repos/{owner}/{repo}/issues/{number}/reactions/{id}", axum::routing::delete(delete_issue_reaction))
        .route("/api/v1/repos/{owner}/{repo}/issues/comments/{comment}/reactions", get(comment_reactions).post(add_comment_reaction))
        .route("/api/v1/repos/{owner}/{repo}/issues/comments/{comment}/reactions/{id}", axum::routing::delete(delete_comment_reaction))
        .route("/api/v1/repos/{owner}/{repo}/pulls/comments/{comment}/reactions", get(comment_reactions).post(add_comment_reaction))
        .route("/api/v1/repos/{owner}/{repo}/pulls/comments/{comment}/reactions/{id}", axum::routing::delete(delete_comment_reaction))
        .route("/api/v1/users/{name}", get(user))
        .route("/api/v1/users/{name}/repos", get(user_repos))
        .route("/api/v1/orgs/{org}", get(org))
        .route("/api/v1/orgs/{org}/repos", get(user_repos).post(create_org_repo))
        .route("/api/v1/repos/{owner}/{repo}", get(repo).patch(update_repo).delete(delete_repo))
        .route("/api/v1/repos/{owner}/{repo}/generate", post(generate))
        .route("/api/v1/repos/{owner}/{repo}/branches", get(branches))
        .route("/api/v1/repos/{owner}/{repo}/branches/{*branch}", get(branch))
        .route("/api/v1/repos/{owner}/{repo}/tags", get(tags))
        .route("/api/v1/repos/{owner}/{repo}/commits", get(commits))
        .route("/api/v1/repos/{owner}/{repo}/commits/{sha}", get(commit))
        .route("/api/v1/repos/{owner}/{repo}/commits/{sha}/statuses", get(statuses))
        .route("/api/v1/repos/{owner}/{repo}/commits/{sha}/status", get(combined_status))
        .route("/api/v1/repos/{owner}/{repo}/statuses/{sha}", get(statuses).post(create_status))
        .route("/api/v1/repos/{owner}/{repo}/transfer", post(transfer))
        .route("/api/v1/repos/{owner}/{repo}/topics", get(topics).put(set_topics))
        .route("/api/v1/repos/migrate", post(migrate))
        .route("/api/v1/repos/{owner}/{repo}/import", get(import_status))
        .route("/api/v1/search/repositories", get(search_repos))
        .route("/api/v1/search/issues", get(search_issues))
        .route("/api/v1/repos/{owner}/{repo}/releases", get(list_releases).post(create_release))
        .route("/api/v1/repos/{owner}/{repo}/releases/latest", get(latest_release))
        .route("/api/v1/repos/{owner}/{repo}/releases/tags/{*tag}", get(release_by_tag))
        .route("/api/v1/repos/{owner}/{repo}/releases/{id}", get(get_release).patch(update_release).delete(delete_release))
        .route(
            "/api/v1/repos/{owner}/{repo}/releases/{id}/assets",
            get(list_assets).post(upload_asset).layer(axum::extract::DefaultBodyLimit::disable()),
        )
        .route("/api/v1/repos/{owner}/{repo}/releases/assets/{asset}", axum::routing::delete(delete_asset))
        .route("/api/v1/repos/{owner}/{repo}/contents", get(contents_root))
        .route("/api/v1/repos/{owner}/{repo}/contents/{*path}", get(contents))
        .route("/api/v1/repos/{owner}/{repo}/labels", get(labels))
        .route("/api/v1/repos/{owner}/{repo}/milestones", get(milestones))
        .route("/api/v1/repos/{owner}/{repo}/projects", get(projects))
        .route("/api/v1/repos/{owner}/{repo}/projects/{number}", get(project))
        .route("/api/v1/repos/{owner}/{repo}/projects/{number}/cards", post(add_card))
        .route("/api/v1/repos/{owner}/{repo}/projects/{number}/cards/{id}/moves", post(move_card))
        .route("/api/v1/orgs/{org}/projects", get(projects))
        .route("/api/v1/orgs/{org}/projects/{number}", get(project))
        .route("/api/v1/orgs/{org}/projects/{number}/cards", post(add_card))
        .route("/api/v1/orgs/{org}/projects/{number}/cards/{id}/moves", post(move_card))
        .route("/api/v1/repos/{owner}/{repo}/issues", get(list_issues).post(create_issue))
        .route("/api/v1/repos/{owner}/{repo}/issues/{number}", get(issue).patch(update_issue))
        .route("/api/v1/repos/{owner}/{repo}/issues/{number}/comments", get(comments).post(create_comment))
        .route("/api/v1/repos/{owner}/{repo}/pulls", get(list_pulls).post(create_pull))
        .route("/api/v1/repos/{owner}/{repo}/pulls/{number}", get(pull).patch(update_pull).delete(delete_pull))
        .route("/api/v1/repos/{owner}/{repo}/pulls/{number}/comments", get(line_comments))
        .route("/api/v1/repos/{owner}/{repo}/pulls/{number}/reviews", get(reviews).post(review))
        .route("/api/v1/repos/{owner}/{repo}/pulls/{number}/reviews/{id}/dismissals", put(dismiss_review))
        .route("/api/v1/repos/{owner}/{repo}/pulls/{number}/merge", put(merge))
        .route("/api/v1/{*rest}", get(not_found).post(not_found).patch(not_found).put(not_found).delete(not_found))
        .method_not_allowed_fallback(|| async { error(StatusCode::METHOD_NOT_ALLOWED, "Method Not Allowed") })
}

// ---------------------------------------------------------------------------
// Errors, authentication, access
// ---------------------------------------------------------------------------

#[derive(Debug)]
pub struct ApiError(StatusCode, String);

type ApiResult<T = Response> = Result<T, ApiError>;

fn error(status: StatusCode, msg: impl Into<String>) -> ApiError {
    ApiError(status, msg.into())
}

fn not_found_error() -> ApiError {
    error(StatusCode::NOT_FOUND, "Not Found")
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let mut response = (self.0, Json(json!({ "message": self.1 }))).into_response();
        if self.0 == StatusCode::SERVICE_UNAVAILABLE {
            response.headers_mut().insert(header::RETRY_AFTER, crate::error::RETRY_AFTER);
        }
        response
    }
}

impl From<keel_core::Error> for ApiError {
    fn from(e: keel_core::Error) -> Self {
        match e {
            keel_core::Error::NotFound => not_found_error(),
            keel_core::Error::Invalid(msg) => error(StatusCode::UNPROCESSABLE_ENTITY, msg),
            keel_core::Error::Conflict(msg) => error(StatusCode::CONFLICT, msg),
            keel_core::Error::Busy(msg) => error(StatusCode::SERVICE_UNAVAILABLE, msg),
            keel_core::Error::Internal(e) => AppError::Internal(e).into(),
        }
    }
}

impl From<AppError> for ApiError {
    fn from(e: AppError) -> Self {
        match e {
            AppError::NotFound | AppError::NotAPage => not_found_error(),
            AppError::Gone(msg) => error(StatusCode::GONE, msg),
            AppError::Forbidden => error(StatusCode::FORBIDDEN, "Forbidden"),
            AppError::BadRequest(msg) | AppError::TooLarge(msg) => error(StatusCode::UNPROCESSABLE_ENTITY, msg),
            AppError::Conflict(msg) => error(StatusCode::CONFLICT, msg),
            AppError::Busy(msg) => error(StatusCode::SERVICE_UNAVAILABLE, msg),
            AppError::Internal(e) => {
                tracing::error!("api: {e:#}");
                error(StatusCode::INTERNAL_SERVER_ERROR, "Internal error")
            }
        }
    }
}

impl From<keel_git::Error> for ApiError {
    fn from(e: keel_git::Error) -> Self {
        AppError::from(e).into()
    }
}

/// A JSON request body, with errors as JSON. Like GitHub, any content
/// type is accepted, so `curl -d '{…}'` works without a header.
pub struct Body<T>(T);

impl<T: serde::de::DeserializeOwned, S: Send + Sync> FromRequest<S> for Body<T> {
    type Rejection = ApiError;

    async fn from_request(req: axum::extract::Request, state: &S) -> Result<Self, ApiError> {
        let bytes = axum::body::Bytes::from_request(req, state)
            .await
            .map_err(|e| error(e.status(), e.body_text()))?;
        serde_json::from_slice(&bytes)
            .map(Self)
            .map_err(|e| error(StatusCode::UNPROCESSABLE_ENTITY, format!("Invalid JSON: {e}")))
    }
}

/// axum's `Path`, with errors as JSON. If there's a word where a number
/// goes, there's no such thing.
pub struct Path<T>(T);

impl<T: serde::de::DeserializeOwned + Send, S: Send + Sync> FromRequestParts<S> for Path<T> {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, ApiError> {
        let crate::extract::Path(found) = crate::extract::Path::from_request_parts(parts, state).await?;
        Ok(Self(found))
    }
}

/// `Query`, with errors as JSON.
pub struct Q<T>(T);

impl<T: serde::de::DeserializeOwned, S: Send + Sync> FromRequestParts<S> for Q<T> {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, ApiError> {
        match Query::<T>::from_request_parts(parts, state).await {
            Ok(Query(v)) => Ok(Self(v)),
            Err(e) => Err(error(StatusCode::BAD_REQUEST, e.body_text())),
        }
    }
}

async fn not_found() -> ApiError {
    not_found_error()
}

/// Who is calling: the token's owner (if any), whether it may write, and
/// whether it may change its owner's SSH and GPG keys.
pub struct Caller {
    user: Option<User>,
    can_write: bool,
    can_manage_keys: bool,
}

impl FromRequestParts<AppState> for Caller {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, state: &AppState) -> Result<Self, ApiError> {
        Self::of(&parts.headers, state).await
    }
}

impl Caller {
    async fn of(headers: &axum::http::HeaderMap, state: &AppState) -> Result<Self, ApiError> {
        let token = match headers.get(header::AUTHORIZATION).and_then(|v| v.to_str().ok()) {
            None => return Ok(Self { user: None, can_write: false, can_manage_keys: false }),
            Some(value) => match value.split_once(' ') {
                Some((scheme, t)) if scheme.eq_ignore_ascii_case("bearer") || scheme.eq_ignore_ascii_case("token") => {
                    Some(t.trim().to_owned())
                }
                Some((scheme, _)) if scheme.eq_ignore_ascii_case("basic") => basic_auth(headers)
                    .map(|(login, secret)| if looks_like_token(&secret) { secret } else { login }),
                _ => None,
            },
        };
        let found = match token {
            Some(t) => state.core.authenticate_token(&t).await?,
            None => None,
        };
        match found {
            Some((user, rights)) => Ok(Self { user: Some(user), can_write: rights.write, can_manage_keys: rights.manage_keys }),
            None => Err(error(
                StatusCode::UNAUTHORIZED,
                "Bad credentials: use a personal access token (passwords don't work here)",
            )),
        }
    }

    fn user(&self) -> ApiResult<&User> {
        self.user.as_ref().ok_or_else(|| error(StatusCode::UNAUTHORIZED, "Requires authentication"))
    }

    /// Whose token the request has, if it has one that's good: for files
    /// that the API gives the addresses of.
    pub(crate) async fn known(headers: &axum::http::HeaderMap, state: &AppState) -> Option<User> {
        Self::of(headers, state).await.ok()?.user
    }

    /// The user, if their token may make changes.
    fn writer(&self) -> ApiResult<&User> {
        let user = self.user()?;
        if !self.can_write {
            return Err(error(StatusCode::FORBIDDEN, "This access token is read-only"));
        }
        Ok(user)
    }

    /// The user, if their token may add and remove their SSH and GPG keys.
    /// A key is lasting access (and over SSH, all of an administrator's),
    /// so only tokens created for it may: on the web it takes the password.
    fn key_manager(&self) -> ApiResult<&User> {
        let user = self.writer()?;
        if !self.can_manage_keys {
            return Err(error(
                StatusCode::FORBIDDEN,
                "This access token can't change SSH or GPG keys; create one that manages keys (Settings → Access tokens)",
            ));
        }
        Ok(user)
    }
}

/// A repository the caller can see, and their access to it (read-only
/// tokens get at most read access).
async fn find_repo(state: &AppState, caller: &Caller, owner: &str, name: &str) -> ApiResult<(Repo, Access)> {
    // Renamed and transferred repositories are found under their old names.
    let repo = state.core.repo_or_redirect(owner, name).await?.ok_or_else(not_found_error)?;
    let access = state.core.access(&repo, caller.user.as_ref()).await?;
    if access == Access::None {
        return Err(not_found_error());
    }
    Ok((repo, if caller.can_write { access } else { access.min(Access::Read) }))
}

/// [`find_repo`] for changing settings, which archived repositories
/// still allow (to unarchive them, say).
async fn find_repo_for_admin(state: &AppState, caller: &Caller, owner: &str, name: &str) -> ApiResult<(Repo, Access)> {
    let (repo, _) = find_repo(state, caller, owner, name).await?;
    let access = state.core.granted_access(&repo, caller.user.as_ref()).await?;
    Ok((repo, if caller.can_write { access } else { access.min(Access::Read) }))
}

fn need(caller: &Caller, repo: &Repo, access: Access, level: Access) -> ApiResult<()> {
    if access >= level {
        return Ok(());
    }
    caller.writer()?;
    if repo.is_archived() {
        return Err(error(StatusCode::FORBIDDEN, "This repository is archived, so it’s read-only"));
    }
    Err(error(StatusCode::FORBIDDEN, format!("This needs {} access to the repository", level.role_name())))
}

async fn find_issue(state: &AppState, repo: &Repo, number: i64) -> ApiResult<Issue> {
    Ok(crate::issues::load_issue(state, repo, number).await?)
}

// ---------------------------------------------------------------------------
// Pagination
// ---------------------------------------------------------------------------

#[derive(Deserialize, Default)]
#[serde(default)]
pub struct Paging {
    #[serde(deserialize_with = "number")]
    page: Option<i64>,
    #[serde(deserialize_with = "number")]
    per_page: Option<i64>,
}

/// A number, also written as a string: query strings only have strings,
/// and `#[serde(flatten)]` loses the hint to parse them.
fn number<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<i64>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum N {
        Int(i64),
        Text(String),
    }
    match Option::<N>::deserialize(d)? {
        None => Ok(None),
        Some(N::Int(n)) => Ok(Some(n)),
        Some(N::Text(t)) if t.trim().is_empty() => Ok(None),
        Some(N::Text(t)) => t.trim().parse().map(Some).map_err(serde::de::Error::custom),
    }
}

const MAX_PAGE: i64 = 100_000;

impl Paging {
    fn page(&self) -> i64 {
        self.page.unwrap_or(1).clamp(1, MAX_PAGE)
    }

    fn per_page(&self) -> i64 {
        self.per_page.unwrap_or(30).clamp(1, 100)
    }

    fn offset(&self) -> i64 {
        self.page().saturating_sub(1).saturating_mul(self.per_page())
    }
}

/// A list response. `more`: there's a next page, linked in `Link`.
fn paged(state: &AppState, uri: &axum::http::Uri, paging: &Paging, items: Vec<Value>, more: bool) -> Response {
    linked(state, uri, paging.page(), items, more)
}

/// [`paged`], for the page with the number `page`.
fn linked(state: &AppState, uri: &axum::http::Uri, page: i64, items: Vec<Value>, more: bool) -> Response {
    let mut res = match crate::send::json(&items) {
        Ok(res) => res,
        Err(e) => return ApiError::from(e).into_response(),
    };
    let link = |page: i64, rel: &str| {
        let mut q = form_urlencoded::Serializer::new(String::new());
        for (k, v) in form_urlencoded::parse(uri.query().unwrap_or("").as_bytes()) {
            if k != "page" {
                q.append_pair(&k, &v);
            }
        }
        q.append_pair("page", &page.to_string());
        format!("<{}{}?{}>; rel=\"{rel}\"", state.core.config.base_url, uri.path(), q.finish())
    };
    let mut links = Vec::new();
    if more {
        links.push(link(page.saturating_add(1), "next"));
    }
    if page > 1 {
        links.push(link(page.saturating_sub(1), "prev"));
    }
    if !links.is_empty()
        && let Ok(v) = HeaderValue::from_str(&links.join(", "))
    {
        res.headers_mut().insert(header::LINK, v);
    }
    res
}

/// Pages a fully loaded list.
fn page_of<T>(items: Vec<T>, paging: &Paging) -> (Vec<T>, bool) {
    let total = items.len();
    let start = usize::try_from(paging.offset()).unwrap_or(usize::MAX).min(total);
    let end = start.saturating_add(paging.per_page() as usize).min(total);
    let more = end < total;
    let mut items = items;
    (items.drain(start..end).collect(), more)
}

/// A page that was read with one item more than fits on it, to see whether
/// there are more.
fn whole_page<T>(mut items: Vec<T>, paging: &Paging) -> (Vec<T>, bool) {
    let more = items.len() as i64 > paging.per_page();
    items.truncate(paging.per_page() as usize);
    (items, more)
}

// ---------------------------------------------------------------------------
// Meta, users
// ---------------------------------------------------------------------------

async fn index(State(state): State<AppState>) -> Json<Value> {
    let base = format!("{}/api/v1", state.core.config.base_url);
    Json(json!({
        "current_user_url": format!("{base}/user"),
        "repository_url": format!("{base}/repos/{{owner}}/{{repo}}"),
        "issues_url": format!("{base}/repos/{{owner}}/{{repo}}/issues"),
        "pulls_url": format!("{base}/repos/{{owner}}/{{repo}}/pulls"),
        "user_url": format!("{base}/users/{{user}}"),
    }))
}

async fn version(caller: Caller) -> ApiResult<Json<Value>> {
    caller.user()?;
    Ok(Json(json!({ "version": env!("CARGO_PKG_VERSION") })))
}

fn user_value(state: &AppState, u: &User) -> Value {
    let mut v = state.core.user_json(u);
    v["site_admin"] = json!(u.is_admin);
    v["created_at"] = json_time(u.created_at);
    v
}

async fn me(State(state): State<AppState>, caller: Caller) -> ApiResult<Json<Value>> {
    let user = caller.user()?;
    let mut v = user_value(&state, user);
    v["email"] = json!(user.email);
    add_profile(&state, user, &mut v).await?;
    Ok(Json(v))
}

// -- Keys -------------------------------------------------------------------

fn ssh_key_value(k: &keel_core::SshKey) -> Value {
    json!({ "id": k.id, "title": k.name, "key": k.public_key, "fingerprint": k.fingerprint, "created_at": json_time(k.created_at) })
}

async fn my_ssh_keys(State(state): State<AppState>, caller: Caller) -> ApiResult<Json<Value>> {
    let keys = state.core.ssh_keys(caller.user()?.id).await?;
    Ok(Json(json!(keys.iter().map(ssh_key_value).collect::<Vec<_>>())))
}

async fn my_ssh_key(State(state): State<AppState>, caller: Caller, Path(id): Path<i64>) -> ApiResult<Json<Value>> {
    let key = state.core.ssh_key(caller.user()?.id, id).await?.ok_or_else(not_found_error)?;
    Ok(Json(ssh_key_value(&key)))
}

#[derive(Deserialize)]
pub struct NewSshKey {
    #[serde(default)]
    title: String,
    key: String,
}

async fn add_ssh_key(State(state): State<AppState>, caller: Caller, Body(body): Body<NewSshKey>) -> ApiResult {
    let key = state.core.add_ssh_key(caller.key_manager()?.id, &body.title, &body.key).await?;
    Ok((StatusCode::CREATED, Json(ssh_key_value(&key))).into_response())
}

async fn delete_ssh_key(State(state): State<AppState>, caller: Caller, Path(id): Path<i64>) -> ApiResult<StatusCode> {
    state.core.delete_ssh_key(caller.key_manager()?.id, id).await?;
    Ok(StatusCode::NO_CONTENT)
}

// -- Deploy keys (GitHub's /repos/{owner}/{repo}/keys), for repository admins.

fn deploy_key_value(state: &AppState, repo: &Repo, k: &keel_core::DeployKey) -> Value {
    json!({
        "id": k.id,
        "key": k.public_key,
        "url": format!("{}/api/v1/repos/{}/{}/keys/{}", state.core.config.base_url, repo.owner, repo.name, k.id),
        "title": k.title,
        "verified": true,
        "created_at": json_time(k.created_at),
        "last_used": k.last_used_at.map(json_time),
        "read_only": !k.can_write,
    })
}

async fn admin_of(state: &AppState, caller: &Caller, owner: &str, name: &str) -> ApiResult<Repo> {
    let (repo, access) = find_repo_for_admin(state, caller, owner, name).await?;
    need(caller, &repo, access, Access::Admin)?;
    Ok(repo)
}

async fn deploy_keys(
    State(state): State<AppState>,
    caller: Caller,
    Path((owner, name)): Path<(String, String)>,
) -> ApiResult<Json<Value>> {
    let repo = admin_of(&state, &caller, &owner, &name).await?;
    let keys = state.core.deploy_keys(repo.id).await?;
    Ok(Json(json!(keys.iter().map(|k| deploy_key_value(&state, &repo, k)).collect::<Vec<_>>())))
}

async fn deploy_key(
    State(state): State<AppState>,
    caller: Caller,
    Path((owner, name, id)): Path<(String, String, i64)>,
) -> ApiResult<Json<Value>> {
    let repo = admin_of(&state, &caller, &owner, &name).await?;
    let key = state.core.deploy_key(repo.id, id).await?.ok_or_else(not_found_error)?;
    Ok(Json(deploy_key_value(&state, &repo, &key)))
}

#[derive(Deserialize)]
pub struct NewDeployKey {
    #[serde(default)]
    title: String,
    key: String,
    /// Unlike on GitHub, keys are read-only unless this is `false`.
    read_only: Option<bool>,
}

async fn add_deploy_key(
    State(state): State<AppState>,
    caller: Caller,
    Path((owner, name)): Path<(String, String)>,
    Body(body): Body<NewDeployKey>,
) -> ApiResult {
    let repo = admin_of(&state, &caller, &owner, &name).await?;
    let user = caller.key_manager()?;
    let key = state.core.add_deploy_key(&repo, user, &body.title, &body.key, body.read_only == Some(false)).await?;
    Ok((StatusCode::CREATED, Json(deploy_key_value(&state, &repo, &key))).into_response())
}

async fn delete_deploy_key(
    State(state): State<AppState>,
    caller: Caller,
    Path((owner, name, id)): Path<(String, String, i64)>,
) -> ApiResult<StatusCode> {
    let repo = admin_of(&state, &caller, &owner, &name).await?;
    caller.key_manager()?;
    state.core.delete_deploy_key(repo.id, id).await?;
    Ok(StatusCode::NO_CONTENT)
}

fn gpg_key_value(k: &keel_core::GpgKey) -> Value {
    json!({
        "id": k.id,
        "key_id": k.key_id(),
        "fingerprint": k.fingerprint,
        "emails": k.emails().map(|e| json!({ "email": e })).collect::<Vec<_>>(),
        "raw_key": k.public_key,
        "created_at": json_time(k.created_at),
        "expires_at": k.expires_at.map(json_time),
    })
}

async fn my_gpg_keys(State(state): State<AppState>, caller: Caller) -> ApiResult<Json<Value>> {
    let keys = state.core.gpg_keys(caller.user()?.id).await?;
    Ok(Json(json!(keys.iter().map(gpg_key_value).collect::<Vec<_>>())))
}

async fn my_gpg_key(State(state): State<AppState>, caller: Caller, Path(id): Path<i64>) -> ApiResult<Json<Value>> {
    let key = state.core.gpg_key(caller.user()?.id, id).await?.ok_or_else(not_found_error)?;
    Ok(Json(gpg_key_value(&key)))
}

#[derive(Deserialize)]
pub struct NewGpgKey {
    armored_public_key: String,
}

async fn add_gpg_key(State(state): State<AppState>, caller: Caller, Body(body): Body<NewGpgKey>) -> ApiResult {
    let key = state.core.add_gpg_key(caller.key_manager()?.id, &body.armored_public_key).await?;
    Ok((StatusCode::CREATED, Json(gpg_key_value(&key))).into_response())
}

async fn delete_gpg_key(State(state): State<AppState>, caller: Caller, Path(id): Path<i64>) -> ApiResult<StatusCode> {
    state.core.delete_gpg_key(caller.key_manager()?.id, id).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn user(State(state): State<AppState>, Path(name): Path<String>) -> ApiResult<Json<Value>> {
    let u = state.core.user_by_name(&name).await?.ok_or_else(not_found_error)?;
    let mut v = user_value(&state, &u);
    add_profile(&state, &u, &mut v).await?;
    Ok(Json(v))
}

/// `GET /orgs/{org}`: as GitHub, with a `description` rather than a bio.
async fn org(State(state): State<AppState>, Path(name): Path<String>) -> ApiResult<Json<Value>> {
    let org = state.core.user_by_name(&name).await?.filter(User::is_org).ok_or_else(not_found_error)?;
    let mut v = user_value(&state, &org);
    add_profile(&state, &org, &mut v).await?;
    if let Some(map) = v.as_object_mut()
        && let Some(bio) = map.remove("bio")
    {
        map.insert("description".into(), bio);
    }
    v["public_repos"] = json!(state.core.repo_count_of(org.id, None).await?);
    Ok(Json(v))
}

/// What people say about themselves, under GitHub's names.
async fn add_profile(state: &AppState, u: &User, v: &mut Value) -> ApiResult<()> {
    let p = state.core.profile(u.id).await?;
    let or_null = |s: &str| if s.is_empty() { Value::Null } else { json!(s) };
    v["name"] = or_null(&p.full_name);
    v["bio"] = or_null(&p.bio);
    v["location"] = or_null(&p.location);
    v["blog"] = json!(p.website);
    Ok(())
}

// ---------------------------------------------------------------------------
// Repositories
// ---------------------------------------------------------------------------

async fn repo_value_with_mirror(state: &AppState, r: &Repo, mirror: Option<&keel_core::Mirror>) -> ApiResult<Value> {
    let mut v = state.core.repo_json(r);
    let default = crate::repo::with_git(state, r, |g| Ok(g.default_branch()?)).await?;
    v["default_branch"] = json!(default);
    v["mirror_url"] = json!(mirror.map(|m| &m.url));
    v["mirror_synced_at"] = mirror.and_then(|m| m.synced_at).map_or(Value::Null, json_time);
    Ok(v)
}

async fn repo_value(state: &AppState, r: &Repo) -> ApiResult<Value> {
    let mirror = state.core.mirror(r.id).await?;
    repo_value_with_mirror(state, r, mirror.as_ref()).await
}

async fn repo_values(state: &AppState, repos: &[Repo]) -> ApiResult<Vec<Value>> {
    let ids: Vec<i64> = repos.iter().map(|r| r.id).collect();
    let mirrors = state.core.mirrors_by_repo_ids(&ids).await?;
    let mut out = Vec::with_capacity(repos.len());
    for r in repos {
        out.push(repo_value_with_mirror(state, r, mirrors.get(&r.id)).await?);
    }
    Ok(out)
}

async fn repo_list(state: &AppState, repos: Vec<Repo>, paging: &Paging, uri: &axum::http::Uri) -> ApiResult {
    let (repos, more) = page_of(repos, paging);
    let out = repo_values(state, &repos).await?;
    Ok(paged(state, uri, paging, out, more))
}

async fn my_repos(
    State(state): State<AppState>,
    caller: Caller,
    Q(paging): Q<Paging>,
    OriginalUri(uri): OriginalUri,
) -> ApiResult {
    // One more than up to the end of this page, to see whether there are more.
    let needed = paging.offset().saturating_add(paging.per_page()).saturating_add(1);
    let repos = state.core.repos_for(caller.user()?, needed).await?;
    repo_list(&state, repos, &paging, &uri).await
}

async fn user_repos(
    State(state): State<AppState>,
    caller: Caller,
    Path(name): Path<String>,
    Q(paging): Q<Paging>,
    OriginalUri(uri): OriginalUri,
) -> ApiResult {
    let owner = state.core.user_by_name(&name).await?.ok_or_else(not_found_error)?;
    let repos = state.core.repos_of(owner.id, caller.user.as_ref()).await?;
    repo_list(&state, repos, &paging, &uri).await
}

#[derive(Deserialize)]
pub struct NewRepo {
    name: String,
    #[serde(default)]
    description: String,
    #[serde(default)]
    private: bool,
    /// Mirror the repository at this http(s) URL.
    mirror_url: Option<String>,
    #[serde(default)]
    mirror_username: String,
    #[serde(default)]
    mirror_password: String,
    /// Seconds between syncs: 3600, 14400, 28800 (default) or 86400.
    mirror_interval: Option<i64>,
}

async fn create_repo_in(state: &AppState, user: &User, owner: &User, body: NewRepo) -> ApiResult {
    if !state.core.can_create_repo_in(owner, user).await? {
        return Err(error(StatusCode::FORBIDDEN, format!("You can't create repositories in {}", owner.username)));
    }
    let r = match body.mirror_url.as_deref().filter(|u| !u.trim().is_empty()) {
        Some(url) => {
            let interval = body.mirror_interval.unwrap_or(28_800);
            let (name, pass) = (&body.mirror_username, &body.mirror_password);
            state.core.create_mirror(owner, &body.name, &body.description, body.private, url, name, pass, interval).await?
        }
        None => state.core.create_repo(owner, &body.name, &body.description, body.private).await?,
    };
    state.core.set_watching(user.id, r.id, true).await?;
    state.core.repo_created_event(&r, user).await?;
    Ok((StatusCode::CREATED, Json(repo_value(state, &r).await?)).into_response())
}

/// Like GitHub's `POST /repos/{template}/generate`.
#[derive(Deserialize)]
pub struct Generate {
    /// Who gets it (the caller by default, or one of their organizations).
    owner: Option<String>,
    name: String,
    #[serde(default)]
    description: String,
    #[serde(default)]
    private: bool,
    #[serde(default)]
    include_all_branches: bool,
}

async fn generate(
    State(state): State<AppState>,
    caller: Caller,
    Path((owner, name)): Path<(String, String)>,
    Body(body): Body<Generate>,
) -> ApiResult {
    let user = caller.writer()?;
    let (template, _) = find_repo(&state, &caller, &owner, &name).await?;
    let target = match body.owner.as_deref() {
        Some(o) if !o.eq_ignore_ascii_case(&user.username) => state.core.user_by_name(o).await?.ok_or_else(not_found_error)?,
        _ => user.clone(),
    };
    if !state.core.can_create_repo_in(&target, user).await? {
        return Err(error(StatusCode::FORBIDDEN, format!("You can't create repositories in {}", target.username)));
    }
    if !template.is_template {
        return Err(error(StatusCode::UNPROCESSABLE_ENTITY, format!("{owner}/{name} is not a template repository")));
    }
    let (all, private) = (body.include_all_branches, body.private);
    let r = state.core.generate_repo(&template, user, &target, &body.name, &body.description, private, all).await?;
    state.core.set_watching(user.id, r.id, true).await?;
    state.core.repo_created_event(&r, user).await?;
    Ok((StatusCode::CREATED, Json(repo_value(&state, &r).await?)).into_response())
}

async fn create_my_repo(State(state): State<AppState>, caller: Caller, Body(body): Body<NewRepo>) -> ApiResult {
    let user = caller.writer()?;
    create_repo_in(&state, user, user, body).await
}

async fn create_org_repo(
    State(state): State<AppState>,
    caller: Caller,
    Path(org): Path<String>,
    Body(body): Body<NewRepo>,
) -> ApiResult {
    let user = caller.writer()?;
    let org = state.core.user_by_name(&org).await?.filter(User::is_org).ok_or_else(not_found_error)?;
    create_repo_in(&state, user, &org, body).await
}

/// Like Gitea's `POST /repos/migrate`: imports a repository from GitHub or
/// Gitea in the background.
#[derive(Deserialize)]
pub struct Migrate {
    clone_addr: String,
    #[serde(default)]
    auth_token: String,
    /// You (the default) or an organization you can create repositories in.
    repo_owner: Option<String>,
    repo_name: Option<String>,
    #[serde(default)]
    description: String,
    #[serde(default)]
    private: bool,
    #[serde(default = "yes")]
    issues: bool,
    #[serde(default = "yes")]
    releases: bool,
    #[serde(default = "yes")]
    wiki: bool,
}

fn yes() -> bool {
    true
}

async fn migrate(State(state): State<AppState>, caller: Caller, Body(body): Body<Migrate>) -> ApiResult {
    let user = caller.writer()?;
    let owner = match body.repo_owner.as_deref() {
        Some(name) if !name.eq_ignore_ascii_case(&user.username) => state.core.user_by_name(name).await?.ok_or_else(not_found_error)?,
        _ => user.clone(),
    };
    if !state.core.can_create_repo_in(&owner, user).await? {
        return Err(error(StatusCode::FORBIDDEN, format!("You can't create repositories in {}", owner.username)));
    }
    let source = keel_core::import_source(&body.clone_addr)?;
    let name = body.repo_name.clone().unwrap_or_else(|| source.name.clone());
    let options = keel_core::ImportOptions { issues: body.issues, releases: body.releases, wiki: body.wiki };
    // As in create_repo_in.
    let (core, actor) = (state.core.clone(), user.clone());
    let r = tokio::spawn(async move {
        let r = core.create_import(&owner, &actor, &name, &body.description, body.private, &source, &body.auth_token, options).await?;
        core.set_watching(actor.id, r.id, true).await?;
        core.repo_created_event(&r, &actor).await?;
        Ok::<_, keel_core::Error>(r)
    })
    .await
    .map_err(AppError::from)??;
    Ok((StatusCode::CREATED, Json(repo_value(&state, &r).await?)).into_response())
}

/// How an import is going: `queued`, `running`, `done` or `failed`.
async fn import_status(State(state): State<AppState>, caller: Caller, Path((owner, name)): Path<(String, String)>) -> ApiResult<Json<Value>> {
    let (r, access) = find_repo(&state, &caller, &owner, &name).await?;
    let i = state.core.import(r.id).await?.ok_or_else(not_found_error)?;
    Ok(Json(json!({
        "status": i.status,
        "progress": i.progress,
        "source": i.url,
        "error": i.error.filter(|_| access >= Access::Write),
        "started_at": json_time(i.created_at),
        "finished_at": i.finished_at.map_or(Value::Null, json_time),
    })))
}

async fn repo(
    State(state): State<AppState>,
    caller: Caller,
    Path((owner, name)): Path<(String, String)>,
) -> ApiResult<Json<Value>> {
    let (r, access) = find_repo(&state, &caller, &owner, &name).await?;
    let mut v = repo_value(&state, &r).await?;
    v["permissions"] = json!({
        "admin": access >= Access::Admin,
        "push": access >= Access::Write,
        "pull": access >= Access::Read,
    });
    Ok(Json(v))
}

#[derive(Deserialize)]
pub struct RepoUpdate {
    /// A new name (renames it; the old one redirects).
    name: Option<String>,
    description: Option<String>,
    private: Option<bool>,
    is_template: Option<bool>,
    archived: Option<bool>,
}

async fn update_repo(
    State(state): State<AppState>,
    caller: Caller,
    Path((owner, name)): Path<(String, String)>,
    Body(body): Body<RepoUpdate>,
) -> ApiResult<Json<Value>> {
    let (r, access) = find_repo_for_admin(&state, &caller, &owner, &name).await?;
    need(&caller, &r, access, Access::Admin)?;
    let change = RepoChange {
        name: body.name.as_deref(),
        description: body.description.as_deref(),
        is_private: body.private,
        is_template: body.is_template,
        archived: body.archived,
        topics: None,
    };
    let r = state.core.change_repo(r.id, change, caller.user.as_ref().map(|u| u.id)).await?;
    Ok(Json(repo_value(&state, &r).await?))
}

#[derive(Deserialize)]
pub struct Topics {
    names: Vec<String>,
}

async fn topics(
    State(state): State<AppState>,
    caller: Caller,
    Path((owner, name)): Path<(String, String)>,
) -> ApiResult<Json<Value>> {
    let (r, _) = find_repo(&state, &caller, &owner, &name).await?;
    Ok(Json(json!({ "names": r.topics().collect::<Vec<_>>() })))
}

async fn set_topics(
    State(state): State<AppState>,
    caller: Caller,
    Path((owner, name)): Path<(String, String)>,
    Body(body): Body<Topics>,
) -> ApiResult<Json<Value>> {
    let (r, access) = find_repo_for_admin(&state, &caller, &owner, &name).await?;
    need(&caller, &r, access, Access::Admin)?;
    if body.names.iter().any(|n| n.contains([' ', ','])) {
        return Err(error(StatusCode::UNPROCESSABLE_ENTITY, "Topics can't contain spaces or commas"));
    }
    let names = keel_core::parse_topics(&body.names.join(" "))?;
    state.core.set_topics(r.id, &names).await?;
    Ok(Json(json!({ "names": names })))
}

#[derive(Deserialize)]
pub struct RepoSearch {
    /// Words to find in `owner/name` and descriptions, and `topic:x`.
    #[serde(default)]
    q: String,
    /// `updated` (default), `created`, `watchers` or `name`.
    sort: Option<String>,
    #[serde(flatten)]
    paging: Paging,
}

/// Like GitHub's `GET /search/repositories`, for the repositories the
/// caller can read.
async fn search_repos(State(state): State<AppState>, caller: Caller, Q(q): Q<RepoSearch>) -> ApiResult<Json<Value>> {
    let mut words = Vec::new();
    let mut topic = None;
    // Like GitHub, archived repositories are found unless `archived:false`.
    let mut archived = true;
    for w in q.q.split_whitespace() {
        if let Some(t) = w.strip_prefix("topic:") {
            topic = Some(t.to_lowercase());
        } else if let Some(a) = w.strip_prefix("archived:") {
            archived = a != "false";
        } else {
            words.push(w);
        }
    }
    let sort = match q.sort.as_deref() {
        None | Some("" | "updated" | "best-match") => keel_core::ExploreSort::Updated,
        Some(s) => keel_core::ExploreSort::parse(s)
            .ok_or_else(|| error(StatusCode::UNPROCESSABLE_ENTITY, "sort is updated, created, watchers or name"))?,
    };
    let query = keel_core::ExploreQuery { text: words.join(" "), topic, sort, archived };
    let (repos, total) =
        state.core.explore(caller.user.as_ref(), &query, q.paging.offset(), q.paging.per_page()).await?;
    let items = repo_values(&state, &repos).await?;
    Ok(Json(json!({ "total_count": total, "incomplete_results": false, "items": items })))
}

#[derive(Deserialize)]
pub struct Transfer {
    /// You, or an organization you're a member of.
    new_owner: String,
}

async fn transfer(
    State(state): State<AppState>,
    caller: Caller,
    Path((owner, name)): Path<(String, String)>,
    Body(body): Body<Transfer>,
) -> ApiResult {
    let user = caller.writer()?;
    let (r, access) = find_repo_for_admin(&state, &caller, &owner, &name).await?;
    need(&caller, &r, access, Access::Admin)?;
    let new_owner = state
        .core
        .user_by_name(&body.new_owner)
        .await?
        .ok_or_else(|| error(StatusCode::UNPROCESSABLE_ENTITY, format!("No user or organization named “{}”", body.new_owner)))?;
    let moved = state.core.transfer_repo(&r, user, &new_owner).await?.repo;
    Ok((StatusCode::ACCEPTED, Json(repo_value(&state, &moved).await?)).into_response())
}

async fn delete_repo(
    State(state): State<AppState>,
    caller: Caller,
    Path((owner, name)): Path<(String, String)>,
) -> ApiResult {
    let (r, access) = find_repo_for_admin(&state, &caller, &owner, &name).await?;
    need(&caller, &r, access, Access::Admin)?;
    state.core.delete_repo(&r).await?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

// ---------------------------------------------------------------------------
// Git data
// ---------------------------------------------------------------------------

fn ref_value(repo_url: &str, name: &str, sha: &str, rules: Option<&[BranchRule]>) -> Value {
    let mut v = json!({
        "name": name,
        "commit": { "sha": sha, "url": format!("{repo_url}/commit/{sha}") },
    });
    if let Some(rules) = rules {
        v["protected"] = json!(rule_for(rules, name).is_some());
    }
    v
}

fn repo_url(state: &AppState, r: &Repo) -> String {
    format!("{}/{}/{}", state.core.config.base_url, r.owner, r.name)
}

/// The page of a repository's branches (or with `tags`, its tags) that
/// `paging` asks for, and whether there are more.
async fn refs_page(state: &AppState, r: &Repo, tags: bool, paging: &Paging) -> Result<(Vec<keel_git::RefInfo>, bool), AppError> {
    let (st, skip, take) = (state.clone(), paging.offset() as usize, paging.per_page() as usize);
    crate::repo::with_git(state, r, move |g| {
        let names = crate::repo::ref_names(&st, g)?;
        let names = if tags { &names.tags } else { &names.branches };
        let page: Vec<String> = names.iter().skip(skip).take(take).cloned().collect();
        Ok((g.refs_called(&page, tags), skip.saturating_add(take) < names.len()))
    })
    .await
}

async fn branches(
    State(state): State<AppState>,
    caller: Caller,
    Path((owner, name)): Path<(String, String)>,
    Q(paging): Q<Paging>,
    OriginalUri(uri): OriginalUri,
) -> ApiResult {
    let (r, _) = find_repo(&state, &caller, &owner, &name).await?;
    let rules = state.core.branch_rules(r.id).await?;
    let (list, more) = refs_page(&state, &r, false, &paging).await?;
    let url = repo_url(&state, &r);
    let items = list.iter().map(|b| ref_value(&url, &b.name, &b.commit.id.to_string(), Some(&rules))).collect();
    Ok(paged(&state, &uri, &paging, items, more))
}

async fn branch(
    State(state): State<AppState>,
    caller: Caller,
    Path((owner, name, branch)): Path<(String, String, String)>,
) -> ApiResult<Json<Value>> {
    let (r, _) = find_repo(&state, &caller, &owner, &name).await?;
    let rules = state.core.branch_rules(r.id).await?;
    let b = branch.clone();
    let tip = crate::repo::with_git(&state, &r, move |g| Ok(g.branch_tip(&b))).await?.ok_or_else(not_found_error)?;
    Ok(Json(ref_value(&repo_url(&state, &r), &branch, &tip.to_string(), Some(&rules))))
}

async fn tags(
    State(state): State<AppState>,
    caller: Caller,
    Path((owner, name)): Path<(String, String)>,
    Q(paging): Q<Paging>,
    OriginalUri(uri): OriginalUri,
) -> ApiResult {
    let (r, _) = find_repo(&state, &caller, &owner, &name).await?;
    let (list, more) = refs_page(&state, &r, true, &paging).await?;
    let url = repo_url(&state, &r);
    let items = list.iter().map(|t| ref_value(&url, &t.name, &t.commit.id.to_string(), None)).collect();
    Ok(paged(&state, &uri, &paging, items, more))
}

fn commit_value(repo_url: &str, c: &CommitDetail, signed: &HashMap<Oid, Verification>) -> Value {
    let sha = c.commit.id.to_string();
    let verification = match signed.get(&c.commit.id) {
        Some(v) => json!({ "verified": v.verified, "reason": v.reason, "key": v.key, "signer": v.signer }),
        None => json!({ "verified": false, "reason": "unsigned", "key": null, "signer": null }),
    };
    json!({
        "sha": sha,
        "html_url": format!("{repo_url}/commit/{sha}"),
        "commit": {
            "message": c.message,
            "author": { "name": c.commit.author.name, "email": c.commit.author.email, "date": json_time(c.commit.author.time) },
            "committer": { "name": c.committer.name, "email": c.committer.email, "date": json_time(c.committer.time) },
            "verification": verification,
        },
        "parents": c.parents.iter().map(|p| json!({ "sha": p.to_string() })).collect::<Vec<_>>(),
    })
}

#[derive(Deserialize)]
pub struct CommitsQuery {
    /// A branch, tag or commit; the default branch if missing.
    sha: Option<String>,
    #[serde(default)]
    path: String,
    #[serde(flatten)]
    paging: Paging,
}

async fn commits(
    State(state): State<AppState>,
    caller: Caller,
    Path((owner, name)): Path<(String, String)>,
    Q(q): Q<CommitsQuery>,
    OriginalUri(uri): OriginalUri,
) -> ApiResult {
    let (r, _) = find_repo(&state, &caller, &owner, &name).await?;
    let (skip, limit) = (q.paging.offset() as usize, q.paging.per_page() as usize);
    let (rev, path) = (q.sha.clone(), q.path.trim_matches('/').to_owned());
    let st = state.clone();
    let (start, pull) = crate::repo::with_git(&state, &r, move |g| {
        let Some(rev) = (match rev {
            Some(rev) => Some(rev),
            None => g.default_branch()?,
        }) else {
            return Ok(None);
        };
        let Some(start) = g.resolve_rev(&rev) else { return Ok(None) };
        let by_id = start.to_string().starts_with(&rev.to_ascii_lowercase());
        Ok(Some((start, if by_id { crate::repo::only_in_pull(&st, g, start)? } else { None })))
    })
    .await?
    .ok_or_else(not_found_error)?;
    let source = crate::pulls::source_of(&state, &r, pull).await?;
    let mut found = crate::repo::history(&state, source, (start, path, None), skip, limit + 1).await?;
    let more = found.len() > limit;
    found.truncate(limit);
    let list = crate::repo::with_git(&state, &r, move |g| Ok(found.iter().map(|c| g.commit_detail(c.id)).collect::<keel_git::Result<Vec<_>>>()?)).await?;
    let url = repo_url(&state, &r);
    let signed = state.core.verify_commits(r.id, list.iter().map(|c| c.commit.id).collect()).await?;
    Ok(paged(&state, &uri, &q.paging, list.iter().map(|c| commit_value(&url, c, &signed)).collect(), more))
}

async fn commit(
    State(state): State<AppState>,
    caller: Caller,
    Path((owner, name, sha)): Path<(String, String, String)>,
) -> ApiResult<Json<Value>> {
    let (r, _) = find_repo(&state, &caller, &owner, &name).await?;
    let detail = crate::repo::with_git(&state, &r, move |g| match g.resolve_rev(&sha) {
        Some(id) => Ok(Some(g.commit_detail(id)?)),
        None => Ok(None),
    })
    .await?
    .ok_or_else(not_found_error)?;
    let signed = state.core.verify_commits(r.id, vec![detail.commit.id]).await?;
    Ok(Json(commit_value(&repo_url(&state, &r), &detail, &signed)))
}

/// The full id of the commit `rev` names, if it exists.
async fn commit_id(state: &AppState, r: &Repo, rev: String) -> ApiResult<String> {
    crate::repo::with_git(state, r, move |g| Ok(g.resolve_rev(&rev)))
        .await?
        .map(|id| id.to_string())
        .ok_or_else(|| error(StatusCode::UNPROCESSABLE_ENTITY, "No such commit"))
}

#[derive(Deserialize)]
pub struct NewStatus {
    /// `pending`, `success`, `failure` or `error`.
    state: String,
    #[serde(default)]
    target_url: Option<String>,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    context: Option<String>,
}

async fn create_status(
    State(state): State<AppState>,
    caller: Caller,
    Path((owner, name, sha)): Path<(String, String, String)>,
    Body(body): Body<NewStatus>,
) -> ApiResult {
    let user = caller.writer()?;
    let (r, access) = find_repo(&state, &caller, &owner, &name).await?;
    need(&caller, &r, access, Access::Write)?;
    let sha = commit_id(&state, &r, sha).await?;
    let s = state
        .core
        .set_status(
            &r,
            user,
            &sha,
            &body.state,
            body.context.as_deref().unwrap_or("default"),
            body.description.as_deref().unwrap_or(""),
            body.target_url.as_deref().unwrap_or(""),
        )
        .await?;
    Ok((StatusCode::CREATED, Json(state.core.status_json(&r, &s))).into_response())
}

async fn statuses(
    State(state): State<AppState>,
    caller: Caller,
    Path((owner, name, rev)): Path<(String, String, String)>,
    Q(paging): Q<Paging>,
    OriginalUri(uri): OriginalUri,
) -> ApiResult {
    let (r, _) = find_repo(&state, &caller, &owner, &name).await?;
    let sha = commit_id(&state, &r, rev).await?;
    let mut list = state.core.statuses(r.id, &sha).await?;
    list.sort_by_key(|s| std::cmp::Reverse(s.updated_at));
    let (list, more) = page_of(list, &paging);
    Ok(paged(&state, &uri, &paging, list.iter().map(|s| state.core.status_json(&r, s)).collect(), more))
}

/// One state for the commit, and its statuses.
async fn combined_status(
    State(state): State<AppState>,
    caller: Caller,
    Path((owner, name, rev)): Path<(String, String, String)>,
) -> ApiResult<Json<Value>> {
    let (r, _) = find_repo(&state, &caller, &owner, &name).await?;
    let sha = commit_id(&state, &r, rev).await?;
    let list = state.core.statuses(r.id, &sha).await?;
    Ok(Json(json!({
        // GitHub reports a commit without statuses as pending.
        "state": keel_core::combined_state(&list).unwrap_or("pending"),
        "sha": sha,
        "total_count": list.len(),
        "statuses": list.iter().map(|s| state.core.status_json(&r, s)).collect::<Vec<_>>(),
        "repository": state.core.repo_json(&r),
    })))
}

#[derive(Deserialize)]
pub struct ContentsQuery {
    #[serde(rename = "ref")]
    rev: Option<String>,
    #[serde(default, deserialize_with = "number")]
    page: Option<i64>,
    #[serde(default, deserialize_with = "number")]
    per_page: Option<i64>,
}

/// How many entries of a directory there are on a page, unless fewer are
/// asked for.
const ENTRIES_PER_PAGE: i64 = 1_000;

async fn contents_root(
    state: State<AppState>,
    caller: Caller,
    Path((owner, name)): Path<(String, String)>,
    q: Q<ContentsQuery>,
    uri: OriginalUri,
) -> ApiResult {
    contents(state, caller, Path((owner, name, String::new())), q, uri).await
}

/// A file (with its content, base64-encoded) or a directory listing.
async fn contents(
    State(state): State<AppState>,
    caller: Caller,
    Path((owner, name, path)): Path<(String, String, String)>,
    Q(q): Q<ContentsQuery>,
    OriginalUri(uri): OriginalUri,
) -> ApiResult {
    let page = q.page.unwrap_or(1).clamp(1, MAX_PAGE);
    let per_page = q.per_page.unwrap_or(ENTRIES_PER_PAGE).clamp(1, ENTRIES_PER_PAGE);
    let (skip, take) = (((page - 1) * per_page) as usize, per_page as usize);
    let (r, _) = find_repo(&state, &caller, &owner, &name).await?;
    let path = path.trim_matches('/').to_owned();
    let p = path.clone();
    let found = crate::repo::with_git(&state, &r, move |g| {
        let rev = match q.rev {
            Some(rev) => rev,
            None => match g.default_branch()? {
                Some(b) => b,
                None => return Ok(None),
            },
        };
        let Some(commit) = g.resolve_rev(&rev) else { return Ok(None) };
        if let Some((entries, total)) = g.list(commit, &p, skip, take)? {
            let more = skip + entries.len() < total && !entries.is_empty();
            let list = entries
                .into_iter()
                .map(|e| {
                    let size = match e.kind {
                        EntryKind::File | EntryKind::Executable | EntryKind::Symlink => g.blob_size(e.id).ok(),
                        _ => None,
                    };
                    (e, size)
                })
                .collect::<Vec<_>>();
            return Ok(Some(Err((list, more))));
        }
        // A file too large for the API isn't read to say so.
        Ok(match g.blob_info(commit, &p)? {
            Some(file) if file.size <= MAX_CONTENT => Some(Ok(Some(g.read_blob(file.id)?))),
            Some(_) => Some(Ok(None)),
            None => None,
        })
    })
    .await?
    .ok_or_else(not_found_error)?;
    let join = |n: &str| if path.is_empty() { n.to_owned() } else { format!("{path}/{n}") };
    match found {
        Ok(blob) => {
            let Some(blob) = blob else {
                return Err(error(StatusCode::FORBIDDEN, "This file is too large for the API; clone the repository"));
            };
            let file = path.rsplit('/').next().unwrap_or(&path).to_owned();
            Ok(Json(json!({
                "type": "file",
                "name": file,
                "path": path,
                "sha": blob.id.to_string(),
                "size": blob.data.len(),
                "encoding": "base64",
                "content": base64::engine::general_purpose::STANDARD.encode(&blob.data),
            }))
            .into_response())
        }
        Err((entries, more)) => {
            let items = entries
                .into_iter()
                .map(|(e, size)| {
                    let kind = match e.kind {
                        EntryKind::Dir => "dir",
                        EntryKind::Symlink => "symlink",
                        EntryKind::Submodule => "submodule",
                        EntryKind::File | EntryKind::Executable => "file",
                    };
                    json!({ "type": kind, "name": e.name, "path": join(&e.name), "sha": e.id.to_string(), "size": size })
                })
                .collect();
            Ok(linked(&state, &uri, page, items, more))
        }
    }
}

// ---------------------------------------------------------------------------
// Labels and milestones
// ---------------------------------------------------------------------------

async fn labels(
    State(state): State<AppState>,
    caller: Caller,
    Path((owner, name)): Path<(String, String)>,
    Q(paging): Q<Paging>,
    OriginalUri(uri): OriginalUri,
) -> ApiResult {
    let (r, _) = find_repo(&state, &caller, &owner, &name).await?;
    let (list, more) = page_of(state.core.labels(r.id).await?, &paging);
    Ok(paged(&state, &uri, &paging, list.iter().map(label_json).collect(), more))
}

#[derive(Deserialize)]
pub struct StateQuery {
    state: Option<String>,
    #[serde(flatten)]
    paging: Paging,
}

/// `open` (default), `closed` or `all`.
fn parse_state(s: Option<&str>) -> ApiResult<Option<bool>> {
    match s.unwrap_or("open") {
        "open" => Ok(Some(true)),
        "closed" => Ok(Some(false)),
        "all" => Ok(None),
        other => Err(error(StatusCode::UNPROCESSABLE_ENTITY, format!("Unknown state “{other}”: use open, closed or all"))),
    }
}

// -- Projects ---------------------------------------------------------------

/// Whose boards an API request is about: a repository's
/// (`/repos/{owner}/{repo}/projects`) or an organization's
/// (`/orgs/{org}/projects`, for its members).
#[derive(Deserialize)]
pub struct BoardPath {
    owner: Option<String>,
    repo: Option<String>,
    org: Option<String>,
    number: Option<i64>,
    id: Option<i64>,
}

/// The boards of a [`BoardPath`]: their owner, their web address, and the
/// repository for repository boards.
struct Boards {
    owner: keel_core::ProjectOwner,
    url: String,
    repo: Option<Repo>,
    org: Option<User>,
}

async fn boards(state: &AppState, caller: &Caller, w: &BoardPath, write: bool) -> ApiResult<Boards> {
    if let Some(name) = &w.org {
        let org = state.core.user_by_name(name).await?.filter(User::is_org).ok_or_else(not_found_error)?;
        let access = state.core.org_board_access(&org, caller.user.as_ref()).await?;
        if access == Access::None {
            return Err(not_found_error());
        }
        if write {
            caller.writer()?;
        }
        let url = format!("{}/org/{}/projects", state.core.config.base_url, org.username);
        return Ok(Boards { owner: keel_core::ProjectOwner::Org(org.id), url, repo: None, org: Some(org) });
    }
    let (Some(owner), Some(name)) = (&w.owner, &w.repo) else { return Err(not_found_error()) };
    let (r, access) = find_repo(state, caller, owner, name).await?;
    if write {
        caller.writer()?;
        need(caller, &r, access, Access::Write)?;
    }
    Ok(Boards { owner: keel_core::ProjectOwner::Repo(r.id), url: format!("{}/projects", repo_url(state, &r)), repo: Some(r), org: None })
}

fn project_value(boards: &Boards, p: &keel_core::Project) -> Value {
    json!({
        "id": p.id,
        "number": p.number,
        "name": p.title,
        "body": p.description,
        "state": if p.is_open() { "open" } else { "closed" },
        "open_items": p.open_items,
        "closed_items": p.closed_items,
        "html_url": format!("{}/{}", boards.url, p.number),
        "creator": p.creator.as_ref().map(|c| json!({ "login": c })),
        "created_at": json_time(p.created_at),
        "updated_at": json_time(p.updated_at),
    })
}

fn card_value(c: &keel_core::ProjectCard) -> Value {
    let issue = c.issue_number.map(|n| {
        let repo = match (&c.issue_owner, &c.issue_repo) {
            (Some(o), Some(r)) => json!(format!("{o}/{r}")),
            _ => Value::Null,
        };
        json!({ "number": n, "title": c.issue_title, "state": c.issue_state, "pull_request": c.issue_is_pull, "repository": repo })
    });
    json!({ "id": c.id, "column_id": c.column_id, "position": c.position, "note": c.note, "issue": issue })
}

async fn projects(
    State(state): State<AppState>,
    caller: Caller,
    Path(w): Path<BoardPath>,
    Q(q): Q<StateQuery>,
    OriginalUri(uri): OriginalUri,
) -> ApiResult {
    let b = boards(&state, &caller, &w, false).await?;
    let open = parse_state(q.state.as_deref())?;
    let list = state.core.projects(b.owner, open, q.paging.offset(), q.paging.per_page() + 1).await?;
    let (list, more) = whole_page(list, &q.paging);
    let items = list.iter().map(|p| project_value(&b, p)).collect();
    Ok(paged(&state, &uri, &q.paging, items, more))
}

async fn find_project(state: &AppState, b: &Boards, w: &BoardPath) -> ApiResult<keel_core::Project> {
    let number = w.number.ok_or_else(not_found_error)?;
    state.core.project(b.owner, number).await?.ok_or_else(not_found_error)
}

/// A project with its columns and their cards.
async fn project(State(state): State<AppState>, caller: Caller, Path(w): Path<BoardPath>) -> ApiResult<Json<Value>> {
    let b = boards(&state, &caller, &w, false).await?;
    let p = find_project(&state, &b, &w).await?;
    let mut cards = state.core.project_cards(p.id).await?;
    if b.org.is_some() {
        crate::projects::readable_cards(&state, caller.user.as_ref(), &mut cards).await?;
    }
    let columns: Vec<Value> = state
        .core
        .project_columns(p.id)
        .await?
        .iter()
        .map(|col| {
            let cards: Vec<Value> = cards.iter().filter(|c| c.column_id == col.id).map(card_value).collect();
            json!({ "id": col.id, "name": col.name, "done": col.is_done, "cards": cards })
        })
        .collect();
    let mut v = project_value(&b, &p);
    v["columns"] = json!(columns);
    Ok(Json(v))
}

#[derive(Deserialize)]
pub struct NewCard {
    column_id: i64,
    /// An issue or pull request: of the repository, or of `repository`
    /// (`name` or `org/name`) for organization boards…
    issue_number: Option<i64>,
    repository: Option<String>,
    /// …or a note.
    note: Option<String>,
}

async fn add_card(
    State(state): State<AppState>,
    caller: Caller,
    Path(w): Path<BoardPath>,
    Body(body): Body<NewCard>,
) -> ApiResult {
    let b = boards(&state, &caller, &w, true).await?;
    let user = caller.writer()?;
    let p = find_project(&state, &b, &w).await?;
    let id = match (body.issue_number, body.note.as_deref()) {
        (Some(n), None) => {
            let repo = match (&b.repo, &b.org, body.repository.as_deref()) {
                (Some(r), _, _) => r.clone(),
                (_, Some(org), Some(name)) => {
                    let name = name.strip_prefix(&format!("{}/", org.username)).unwrap_or(name);
                    find_repo(&state, &caller, &org.username, name).await?.0
                }
                _ => return Err(error(StatusCode::UNPROCESSABLE_ENTITY, "Give the issue's repository")),
            };
            let issue = find_issue(&state, &repo, n).await?;
            state.core.add_issue_card(&p, body.column_id, &issue, user).await?
        }
        (None, Some(note)) => state.core.add_note_card(&p, body.column_id, note, user).await?,
        _ => return Err(error(StatusCode::UNPROCESSABLE_ENTITY, "Give either issue_number or note")),
    };
    let cards = state.core.project_cards(p.id).await?;
    let card = cards.iter().find(|c| c.id == id).ok_or_else(not_found_error)?;
    Ok((StatusCode::CREATED, Json(card_value(card))).into_response())
}

#[derive(Deserialize)]
pub struct CardMove {
    column_id: i64,
    /// From 0, the top; past the end means the bottom.
    #[serde(default)]
    position: i64,
}

async fn move_card(
    State(state): State<AppState>,
    caller: Caller,
    Path(w): Path<BoardPath>,
    Body(body): Body<CardMove>,
) -> ApiResult<StatusCode> {
    let b = boards(&state, &caller, &w, true).await?;
    let user = caller.writer()?;
    let p = find_project(&state, &b, &w).await?;
    let id = w.id.ok_or_else(not_found_error)?;
    state.core.move_card(&p, id, body.column_id, body.position, user).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn milestones(
    State(state): State<AppState>,
    caller: Caller,
    Path((owner, name)): Path<(String, String)>,
    Q(q): Q<StateQuery>,
    OriginalUri(uri): OriginalUri,
) -> ApiResult {
    let (r, _) = find_repo(&state, &caller, &owner, &name).await?;
    let open = parse_state(q.state.as_deref())?;
    let list = state.core.milestones(r.id, open, q.paging.offset(), q.paging.per_page() + 1).await?;
    let (list, more) = whole_page(list, &q.paging);
    let items = list.iter().map(|m| state.core.milestone_json(m)).collect();
    Ok(paged(&state, &uri, &q.paging, items, more))
}

// ---------------------------------------------------------------------------
// Issues and comments
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
pub struct IssuesQuery {
    state: Option<String>,
    /// A label name.
    labels: Option<String>,
    /// A username.
    assignee: Option<String>,
    /// A milestone number (id).
    #[serde(default, deserialize_with = "number")]
    milestone: Option<i64>,
    #[serde(flatten)]
    paging: Paging,
}

async fn issue_list(state: &AppState, caller: &Caller, owner: &str, name: &str, q: IssuesQuery, pulls: bool, uri: &axum::http::Uri) -> ApiResult {
    let (r, _) = find_repo(state, caller, owner, name).await?;
    let open = parse_state(q.state.as_deref())?;
    let label = match q.labels.as_deref().filter(|l| !l.is_empty()) {
        Some(l) => Some(state.core.label_by_name(r.id, l).await?.map_or(-1, |l| l.id)),
        None => None,
    };
    let assignee = match q.assignee.as_deref().filter(|a| !a.is_empty()) {
        Some(a) => Some(state.core.user_by_name(a).await?.map_or(-1, |u| u.id)),
        None => None,
    };
    let filter = IssueFilter { label, assignee, milestone: q.milestone, review_requested: None };
    let (offset, limit) = (q.paging.offset(), q.paging.per_page());
    let mut list = state.core.issues(r.id, pulls, open, filter, offset, limit + 1).await?;
    let more = list.len() as i64 > limit;
    list.truncate(limit as usize);
    let items = if pulls {
        state.core.pulls_json(&r, &list.iter().collect::<Vec<_>>(), caller.user.as_ref()).await?
    } else {
        state.core.issues_json(&list.iter().map(|i| (&r, i)).collect::<Vec<_>>()).await?
    };
    Ok(paged(state, uri, &q.paging, items, more))
}

async fn list_issues(
    State(state): State<AppState>,
    caller: Caller,
    Path((owner, name)): Path<(String, String)>,
    Q(q): Q<IssuesQuery>,
    OriginalUri(uri): OriginalUri,
) -> ApiResult {
    issue_list(&state, &caller, &owner, &name, q, false, &uri).await
}

async fn issue(
    State(state): State<AppState>,
    caller: Caller,
    Path((owner, name, number)): Path<(String, String, i64)>,
) -> ApiResult<Json<Value>> {
    let (r, _) = find_repo(&state, &caller, &owner, &name).await?;
    let i = find_issue(&state, &r, number).await?;
    Ok(Json(state.core.issue_json(&r, &i).await?))
}

/// Labels, assignees and milestone, which only people with write access
/// may set (for others they're ignored, as on GitHub).
#[derive(Deserialize, Default)]
pub struct Triage {
    labels: Option<Vec<String>>,
    assignees: Option<Vec<String>>,
    /// A milestone number, or `null` to remove it.
    #[serde(default, deserialize_with = "double_option")]
    milestone: Option<Option<i64>>,
}

/// Tells a missing field (`None`) from an explicit `null` (`Some(None)`).
fn double_option<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<Option<i64>>, D::Error> {
    Option::<i64>::deserialize(d).map(Some)
}

/// A [`Triage`] with everything looked up: what isn't there is refused
/// before anything is changed.
#[derive(Default)]
struct Known {
    labels: Option<Vec<i64>>,
    assignees: Option<Vec<i64>>,
    milestone: Option<Option<i64>>,
}

impl Triage {
    async fn look_up(self, state: &AppState, r: &Repo, access: Access) -> ApiResult<Known> {
        if access < Access::Write {
            return Ok(Known::default());
        }
        let labels = match self.labels {
            Some(names) => Some(state.core.label_ids(r.id, &names).await?),
            None => None,
        };
        let assignees = match self.assignees {
            Some(names) => Some(state.core.assignee_ids(&names).await?),
            None => None,
        };
        if let Some(Some(m)) = self.milestone
            && state.core.milestone(r.id, m).await?.is_none()
        {
            return Err(error(StatusCode::UNPROCESSABLE_ENTITY, "That milestone doesn't exist."));
        }
        Ok(Known { labels, assignees, milestone: self.milestone })
    }
}

impl Known {
    async fn apply(self, state: &AppState, r: &Repo, issue: &Issue, user: &User) -> ApiResult<()> {
        if let Some(ids) = self.labels {
            state.core.set_issue_labels(issue, user, &ids).await?;
        }
        if let Some(ids) = self.assignees {
            state.core.set_assignees(r, issue, user, &ids).await?;
        }
        if let Some(m) = self.milestone {
            state.core.set_issue_milestone(issue, user, m).await?;
        }
        Ok(())
    }
}

#[derive(Deserialize)]
pub struct NewIssue {
    title: String,
    #[serde(default)]
    body: String,
    #[serde(flatten)]
    triage: Triage,
}

async fn create_issue(
    State(state): State<AppState>,
    caller: Caller,
    Path((owner, name)): Path<(String, String)>,
    Body(body): Body<NewIssue>,
) -> ApiResult {
    let user = caller.writer()?;
    let (r, access) = find_repo(&state, &caller, &owner, &name).await?;
    let triage = body.triage.look_up(&state, &r, access).await?;
    let i = state.core.create_issue(r.id, user, &body.title, &body.body).await?;
    triage.apply(&state, &r, &i, user).await?;
    Ok((StatusCode::CREATED, Json(state.core.issue_json(&r, &i).await?)).into_response())
}

/// What the author of an issue or pull request can change about it, and
/// people with write access.
#[derive(Deserialize)]
struct Edits {
    title: Option<String>,
    body: Option<String>,
    /// `open` or `closed`.
    state: Option<String>,
}

impl Edits {
    /// Whether it's to be open, if all of this can be done.
    fn check(&self) -> ApiResult<Option<bool>> {
        keel_core::validate_issue(self.title.as_deref(), self.body.as_deref())?;
        match self.state.as_deref() {
            None => Ok(None),
            Some("open") => Ok(Some(true)),
            Some("closed") => Ok(Some(false)),
            Some(other) => Err(error(StatusCode::UNPROCESSABLE_ENTITY, format!("Unknown state “{other}”: use open or closed"))),
        }
    }

    /// Opens or closes it first: only that can still be refused, as not
    /// everybody can reopen a pull request.
    async fn apply(&self, state: &AppState, i: &Issue, user: &User, open: Option<bool>) -> ApiResult<()> {
        if let Some(open) = open {
            state.core.set_issue_open(i, user, open).await?;
        }
        if self.title.is_some() || self.body.is_some() {
            state.core.edit_issue(i, user, self.title.as_deref(), self.body.as_deref(), None).await?;
        }
        Ok(())
    }
}

/// An error for those who can't change what's in [`Edits`].
fn may_edit(i: &Issue, user: &User, access: Access) -> ApiResult<()> {
    match i.is_author(user) || access >= Access::Write {
        true => Ok(()),
        false => Err(error(StatusCode::FORBIDDEN, "Only the author and people with write access can change this")),
    }
}

#[derive(Deserialize)]
pub struct IssueUpdate {
    #[serde(flatten)]
    edits: Edits,
    #[serde(flatten)]
    triage: Triage,
}

async fn update_issue(
    State(state): State<AppState>,
    caller: Caller,
    Path((owner, name, number)): Path<(String, String, i64)>,
    Body(body): Body<IssueUpdate>,
) -> ApiResult<Json<Value>> {
    let user = caller.writer()?;
    let (r, access) = find_repo(&state, &caller, &owner, &name).await?;
    let i = find_issue(&state, &r, number).await?;
    let edits = &body.edits;
    if edits.title.is_some() || edits.body.is_some() || edits.state.is_some() {
        may_edit(&i, user, access)?;
    }
    // All of it is checked first, so that a refusal means nothing changed.
    let open = edits.check()?;
    let triage = body.triage.look_up(&state, &r, access).await?;
    edits.apply(&state, &i, user, open).await?;
    triage.apply(&state, &r, &i, user).await?;
    let i = find_issue(&state, &r, number).await?;
    Ok(Json(if i.is_pull {
        state.core.pull_json(&r, &i, caller.user.as_ref()).await?
    } else {
        state.core.issue_json(&r, &i).await?
    }))
}

async fn comments(
    State(state): State<AppState>,
    caller: Caller,
    Path((owner, name, number)): Path<(String, String, i64)>,
    Q(paging): Q<Paging>,
    OriginalUri(uri): OriginalUri,
) -> ApiResult {
    let (r, _) = find_repo(&state, &caller, &owner, &name).await?;
    let i = find_issue(&state, &r, number).await?;
    list_comments(&state, &r, &i, &["comment"], &paging, &uri).await
}

/// Those on lines of a pull request's changes.
async fn line_comments(
    State(state): State<AppState>,
    caller: Caller,
    Path((owner, name, number)): Path<(String, String, i64)>,
    Q(paging): Q<Paging>,
    OriginalUri(uri): OriginalUri,
) -> ApiResult {
    let (r, _) = find_repo(&state, &caller, &owner, &name).await?;
    let i = find_pull(&state, &r, number).await?;
    list_comments(&state, &r, &i, &["inline"], &paging, &uri).await
}

async fn list_comments(state: &AppState, r: &Repo, i: &Issue, kinds: &[&str], paging: &Paging, uri: &axum::http::Uri) -> ApiResult {
    let list = state.core.comments_of(i.id, kinds, paging.offset(), paging.per_page() + 1).await?;
    let (list, more) = whole_page(list, paging);
    let ids: Vec<i64> = list.iter().map(|c| c.id).collect();
    let reactions = state.core.comment_reactions_json(i.id, &ids).await?;
    let mut items = Vec::with_capacity(list.len());
    for c in &list {
        let mut v = state.core.comment_json(r, i, c);
        if let Some(rx) = reactions.get(&c.id) {
            v["reactions"] = rx.clone();
        }
        items.push(v);
    }
    Ok(paged(state, uri, paging, items, more))
}

#[derive(Deserialize)]
pub struct NewComment {
    body: String,
}

async fn create_comment(
    State(state): State<AppState>,
    caller: Caller,
    Path((owner, name, number)): Path<(String, String, i64)>,
    Body(body): Body<NewComment>,
) -> ApiResult {
    let user = caller.writer()?;
    let (r, _) = find_repo(&state, &caller, &owner, &name).await?;
    let i = find_issue(&state, &r, number).await?;
    let id = state.core.add_comment(&i, user, &body.body).await?;
    let c = state.core.comment(i.id, id).await?.ok_or_else(not_found_error)?;
    Ok((StatusCode::CREATED, Json(state.core.comment_json(&r, &i, &c))).into_response())
}

#[derive(Deserialize, Default)]
#[serde(default)]
pub struct IssueSearch {
    /// Qualifiers and words, as on the web.
    q: String,
    /// `created` (default), `updated` or `comments`.
    sort: Option<String>,
    /// `desc` (default) or `asc`.
    order: Option<String>,
    #[serde(flatten)]
    paging: Paging,
}

/// Like GitHub's `GET /search/issues`, over everything the caller can read.
async fn search_issues(State(state): State<AppState>, caller: Caller, Q(s): Q<IssueSearch>) -> ApiResult<Json<Value>> {
    let viewer = caller.user.as_ref();
    let mut q = keel_core::IssueQuery::parse(&s.q, viewer.map(|v| v.username.as_str()));
    if let Some(sort) = &s.sort {
        let order = s.order.as_deref().unwrap_or("desc");
        q.sort = keel_core::IssueSort::parse(&format!("{sort}-{order}"))
            .ok_or_else(|| error(StatusCode::UNPROCESSABLE_ENTITY, "sort is created, updated or comments; order asc or desc"))?;
    }
    let found = state.core.search_issues(viewer, None, &q, s.paging.offset(), s.paging.per_page()).await?;
    let mut repos: std::collections::HashMap<i64, Repo> = Default::default();
    for h in &found.hits {
        if !repos.contains_key(&h.issue.repo_id)
            && let Some(r) = state.core.repo_by_id(h.issue.repo_id).await?
        {
            repos.insert(r.id, r);
        }
    }
    let issues: Vec<_> = found.hits.iter().filter_map(|h| Some((repos.get(&h.issue.repo_id)?, &h.issue))).collect();
    let mut items = state.core.issues_json(&issues).await?;
    for ((r, _), v) in issues.iter().zip(&mut items) {
        v["repository_url"] = json!(format!("{}/api/v1/repos/{}/{}", state.core.config.base_url, r.owner, r.name));
    }
    Ok(Json(json!({ "total_count": found.total, "incomplete_results": false, "items": items })))
}

// ---------------------------------------------------------------------------
// Reactions
// ---------------------------------------------------------------------------

/// The issue (and comment) reactions are about.
async fn reaction_subject(
    state: &AppState,
    caller: &Caller,
    owner: &str,
    name: &str,
    number: Option<i64>,
    comment: Option<i64>,
) -> ApiResult<Issue> {
    let (r, _) = find_repo(state, caller, owner, name).await?;
    let number = match (number, comment) {
        (Some(n), _) => n,
        (None, Some(c)) => state.core.comment_issue_number(r.id, c).await?.ok_or_else(not_found_error)?,
        (None, None) => return Err(not_found_error()),
    };
    find_issue(state, &r, number).await
}

#[derive(Deserialize, Default)]
#[serde(default)]
pub struct ReactionQuery {
    /// Only this kind of reaction.
    content: Option<String>,
    #[serde(flatten)]
    paging: Paging,
}

async fn list_reactions(state: &AppState, issue: &Issue, comment: Option<i64>, q: &ReactionQuery, uri: &axum::http::Uri) -> ApiResult {
    let content = q.content.as_deref();
    let list = state.core.reactions(issue.id, comment, content, q.paging.offset(), q.paging.per_page() + 1).await?;
    let (list, more) = whole_page(list, &q.paging);
    let items = list.iter().map(|r| state.core.reaction_json(r)).collect();
    Ok(paged(state, uri, &q.paging, items, more))
}

#[derive(Deserialize)]
pub struct NewReaction {
    content: String,
}

async fn add_reaction(state: &AppState, caller: &Caller, issue: &Issue, comment: Option<i64>, body: NewReaction) -> ApiResult {
    let user = caller.writer()?;
    let (reaction, created) = state.core.add_reaction(issue, comment, user, &body.content).await?;
    let status = if created { StatusCode::CREATED } else { StatusCode::OK };
    Ok((status, Json(state.core.reaction_json(&reaction))).into_response())
}

async fn issue_reactions(
    State(state): State<AppState>,
    caller: Caller,
    Path((owner, name, number)): Path<(String, String, i64)>,
    Q(q): Q<ReactionQuery>,
    OriginalUri(uri): OriginalUri,
) -> ApiResult {
    let issue = reaction_subject(&state, &caller, &owner, &name, Some(number), None).await?;
    list_reactions(&state, &issue, None, &q, &uri).await
}

async fn add_issue_reaction(
    State(state): State<AppState>,
    caller: Caller,
    Path((owner, name, number)): Path<(String, String, i64)>,
    Body(body): Body<NewReaction>,
) -> ApiResult {
    let issue = reaction_subject(&state, &caller, &owner, &name, Some(number), None).await?;
    add_reaction(&state, &caller, &issue, None, body).await
}

async fn delete_issue_reaction(
    State(state): State<AppState>,
    caller: Caller,
    Path((owner, name, number, id)): Path<(String, String, i64, i64)>,
) -> ApiResult<StatusCode> {
    let issue = reaction_subject(&state, &caller, &owner, &name, Some(number), None).await?;
    state.core.delete_reaction(&issue, None, caller.writer()?, id).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn comment_reactions(
    State(state): State<AppState>,
    caller: Caller,
    Path((owner, name, comment)): Path<(String, String, i64)>,
    Q(q): Q<ReactionQuery>,
    OriginalUri(uri): OriginalUri,
) -> ApiResult {
    let issue = reaction_subject(&state, &caller, &owner, &name, None, Some(comment)).await?;
    list_reactions(&state, &issue, Some(comment), &q, &uri).await
}

async fn add_comment_reaction(
    State(state): State<AppState>,
    caller: Caller,
    Path((owner, name, comment)): Path<(String, String, i64)>,
    Body(body): Body<NewReaction>,
) -> ApiResult {
    let issue = reaction_subject(&state, &caller, &owner, &name, None, Some(comment)).await?;
    add_reaction(&state, &caller, &issue, Some(comment), body).await
}

async fn delete_comment_reaction(
    State(state): State<AppState>,
    caller: Caller,
    Path((owner, name, comment, id)): Path<(String, String, i64, i64)>,
) -> ApiResult<StatusCode> {
    let issue = reaction_subject(&state, &caller, &owner, &name, None, Some(comment)).await?;
    state.core.delete_reaction(&issue, Some(comment), caller.writer()?, id).await?;
    Ok(StatusCode::NO_CONTENT)
}

// ---------------------------------------------------------------------------
// Stars
// ---------------------------------------------------------------------------

async fn starred_list(state: &AppState, user_id: i64, viewer: Option<&User>, paging: &Paging, uri: &axum::http::Uri) -> ApiResult {
    let mut repos = state.core.starred_repos(user_id, viewer, paging.offset(), paging.per_page() + 1).await?;
    let more = repos.len() as i64 > paging.per_page();
    repos.truncate(paging.per_page() as usize);
    let mut out = Vec::with_capacity(repos.len());
    for r in &repos {
        out.push(repo_value(state, r).await?);
    }
    Ok(paged(state, uri, paging, out, more))
}

async fn my_starred(State(state): State<AppState>, caller: Caller, Q(paging): Q<Paging>, OriginalUri(uri): OriginalUri) -> ApiResult {
    let user = caller.user()?;
    starred_list(&state, user.id, Some(user), &paging, &uri).await
}

async fn user_starred(
    State(state): State<AppState>,
    caller: Caller,
    Path(name): Path<String>,
    Q(paging): Q<Paging>,
    OriginalUri(uri): OriginalUri,
) -> ApiResult {
    let user = state.core.user_by_name(&name).await?.ok_or_else(not_found_error)?;
    starred_list(&state, user.id, caller.user.as_ref(), &paging, &uri).await
}

/// `204` if the caller starred the repository, `404` if not.
async fn is_starred(State(state): State<AppState>, caller: Caller, Path((owner, name)): Path<(String, String)>) -> ApiResult<StatusCode> {
    let (r, _) = find_repo(&state, &caller, &owner, &name).await?;
    match state.core.is_starred(caller.user()?.id, r.id).await? {
        true => Ok(StatusCode::NO_CONTENT),
        false => Err(not_found_error()),
    }
}

async fn star(State(state): State<AppState>, caller: Caller, Path((owner, name)): Path<(String, String)>) -> ApiResult<StatusCode> {
    let (r, _) = find_repo(&state, &caller, &owner, &name).await?;
    state.core.set_star(caller.writer()?, &r, true).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn unstar(State(state): State<AppState>, caller: Caller, Path((owner, name)): Path<(String, String)>) -> ApiResult<StatusCode> {
    let (r, _) = find_repo(&state, &caller, &owner, &name).await?;
    state.core.set_star(caller.writer()?, &r, false).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn stargazers(
    State(state): State<AppState>,
    caller: Caller,
    Path((owner, name)): Path<(String, String)>,
    Q(paging): Q<Paging>,
    OriginalUri(uri): OriginalUri,
) -> ApiResult {
    let (r, _) = find_repo(&state, &caller, &owner, &name).await?;
    let mut gazers = state.core.stargazers(r.id, paging.offset(), paging.per_page() + 1).await?;
    let more = gazers.len() as i64 > paging.per_page();
    gazers.truncate(paging.per_page() as usize);
    let items = gazers.iter().map(|g| state.core.user_json(&g.user)).collect();
    Ok(paged(&state, &uri, &paging, items, more))
}

// ---------------------------------------------------------------------------
// Pull requests
// ---------------------------------------------------------------------------

async fn list_pulls(
    State(state): State<AppState>,
    caller: Caller,
    Path((owner, name)): Path<(String, String)>,
    Q(q): Q<IssuesQuery>,
    OriginalUri(uri): OriginalUri,
) -> ApiResult {
    issue_list(&state, &caller, &owner, &name, q, true, &uri).await
}

async fn find_pull(state: &AppState, r: &Repo, number: i64) -> ApiResult<Issue> {
    Some(find_issue(state, r, number).await?).filter(|i| i.is_pull).ok_or_else(not_found_error)
}

async fn pull(
    State(state): State<AppState>,
    caller: Caller,
    Path((owner, name, number)): Path<(String, String, i64)>,
) -> ApiResult<Json<Value>> {
    let (r, _) = find_repo(&state, &caller, &owner, &name).await?;
    pull_value(&state, &caller, &r, number).await
}

async fn pull_value(state: &AppState, caller: &Caller, r: &Repo, number: i64) -> ApiResult<Json<Value>> {
    let i = find_pull(state, r, number).await?;
    let mut v = state.core.pull_json(r, &i, caller.user.as_ref()).await?;
    if i.is_open()
        && let Some(p) = state.core.pull(i.id).await?
    {
        let head = state.core.pull_tips(&i, &p).await?.head.map(|h| h.to_string());
        let check = state.core.merge_check(r, &i, &p, head.as_deref()).await?;
        // What `sha` and `commit_id` of a merge or review are compared with.
        if let Some(head) = &head {
            v["head"]["sha"] = json!(head);
        }
        v["approvals"] = json!(check.approvals);
        v["required_approvals"] = json!(check.required());
        v["merge_blocked_by"] = json!(check.blocked());
    }
    Ok(Json(v))
}

async fn delete_pull(
    State(state): State<AppState>,
    caller: Caller,
    Path((owner, name, number)): Path<(String, String, i64)>,
) -> ApiResult {
    let user = caller.writer()?;
    let (r, access) = find_repo(&state, &caller, &owner, &name).await?;
    let i = find_pull(&state, &r, number).await?;
    // Its author may as well, sometimes.
    if !i.is_author(user) {
        need(&caller, &r, access, Access::Admin)?;
    }
    state.core.delete_pull(&r, &i, user).await?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

#[derive(Deserialize)]
pub struct PullUpdate {
    #[serde(flatten)]
    edits: Edits,
    /// The branch to merge into.
    base: Option<String>,
}

async fn update_pull(
    State(state): State<AppState>,
    caller: Caller,
    Path((owner, name, number)): Path<(String, String, i64)>,
    Body(body): Body<PullUpdate>,
) -> ApiResult<Json<Value>> {
    let user = caller.writer()?;
    let (r, access) = find_repo(&state, &caller, &owner, &name).await?;
    let i = find_pull(&state, &r, number).await?;
    may_edit(&i, user, access)?;
    // As for issues: if something is refused, nothing changed.
    let open = body.edits.check()?;
    if let Some(base) = &body.base {
        state.core.set_base(&r, &i, user, base).await?;
    }
    body.edits.apply(&state, &i, user, open).await?;
    pull_value(&state, &caller, &r, number).await
}

#[derive(Deserialize)]
pub struct NewPull {
    title: String,
    #[serde(default)]
    body: String,
    /// The branch to merge: `branch`, `owner:branch` or
    /// `owner/repo:branch` (in a fork).
    head: String,
    /// The branch to merge into.
    base: String,
    #[serde(default)]
    draft: bool,
}

async fn create_pull(
    State(state): State<AppState>,
    caller: Caller,
    Path((owner, name)): Path<(String, String)>,
    Body(body): Body<NewPull>,
) -> ApiResult {
    let user = caller.writer()?;
    let (r, _) = find_repo(&state, &caller, &owner, &name).await?;
    let related = crate::pulls::related_repos(&state, &r, Some(user)).await?;
    let (head_repo, head) = crate::pulls::resolve_head(&related, &body.head)
        .ok_or_else(|| error(StatusCode::UNPROCESSABLE_ENTITY, format!("Unknown head “{}”", body.head)))?;
    let i = state.core.create_pull(&r, user, &body.title, &body.body, &body.base, &head_repo, &head, body.draft).await?;
    Ok((StatusCode::CREATED, Json(state.core.pull_json(&r, &i, Some(user)).await?)).into_response())
}

#[derive(Deserialize)]
pub struct NewReview {
    /// `APPROVE`, `REQUEST_CHANGES` or `COMMENT`.
    event: String,
    #[serde(default)]
    body: String,
    /// Commit SHA the review was submitted against (rejected if the head moved).
    commit_id: Option<String>,
    /// The base branch it was submitted for (rejected if it's another one).
    base: Option<String>,
}

async fn review(
    State(state): State<AppState>,
    caller: Caller,
    Path((owner, name, number)): Path<(String, String, i64)>,
    Body(body): Body<NewReview>,
) -> ApiResult {
    let user = caller.writer()?;
    let (r, _) = find_repo(&state, &caller, &owner, &name).await?;
    let i = find_pull(&state, &r, number).await?;
    let seen = Seen { head: body.commit_id.as_deref(), base: body.base.as_deref() };
    let id = match body.event.to_ascii_uppercase().as_str() {
        "APPROVE" => state.core.add_review(&i, user, Verdict::Approved, &body.body, seen).await?,
        "REQUEST_CHANGES" => state.core.add_review(&i, user, Verdict::ChangesRequested, &body.body, seen).await?,
        "COMMENT" => state.core.add_comment(&i, user, &body.body).await?,
        other => {
            return Err(error(
                StatusCode::UNPROCESSABLE_ENTITY,
                format!("Unknown event “{other}”: use APPROVE, REQUEST_CHANGES or COMMENT"),
            ));
        }
    };
    Ok((StatusCode::CREATED, review_json(&state, &r, &i, id).await?).into_response())
}

/// The approvals of a pull request and the changes that were requested, the
/// oldest first.
async fn reviews(
    State(state): State<AppState>,
    caller: Caller,
    Path((owner, name, number)): Path<(String, String, i64)>,
    Q(paging): Q<Paging>,
    OriginalUri(uri): OriginalUri,
) -> ApiResult {
    let (r, _) = find_repo(&state, &caller, &owner, &name).await?;
    let i = find_pull(&state, &r, number).await?;
    let kinds = ["approved", "changes_requested"];
    let list = state.core.comments_of(i.id, &kinds, paging.offset(), paging.per_page() + 1).await?;
    let (list, more) = whole_page(list, &paging);
    Ok(paged(&state, &uri, &paging, list.iter().map(|c| review_value(&state, &r, &i, c)).collect(), more))
}

async fn review_json(state: &AppState, r: &Repo, i: &Issue, id: i64) -> ApiResult<Json<Value>> {
    let c = state.core.comment(i.id, id).await?.ok_or_else(not_found_error)?;
    Ok(Json(review_value(state, r, i, &c)))
}

fn review_value(state: &AppState, r: &Repo, i: &Issue, c: &keel_core::Comment) -> Value {
    let mut v = state.core.comment_json(r, i, c);
    v["state"] = json!(match c.kind.as_str() {
        _ if c.dismissed_at.is_some() => "DISMISSED",
        "approved" => "APPROVED",
        "changes_requested" => "CHANGES_REQUESTED",
        _ => "COMMENTED",
    });
    v["commit_id"] = json!(c.commit_id);
    v["submitted_at"] = v["created_at"].clone();
    v
}

/// Takes a review's verdict back.
async fn dismiss_review(
    State(state): State<AppState>,
    caller: Caller,
    Path((owner, name, number, id)): Path<(String, String, i64, i64)>,
) -> ApiResult<Json<Value>> {
    let user = caller.writer()?;
    let (r, _) = find_repo(&state, &caller, &owner, &name).await?;
    let i = find_pull(&state, &r, number).await?;
    state.core.dismiss_review(&r, &i, user, id).await?;
    review_json(&state, &r, &i, id).await
}

#[derive(Deserialize, Default)]
#[serde(default)]
pub struct MergeRequest {
    /// `merge` (default), `squash` or `rebase`.
    merge_method: Option<String>,
    /// Delete the head branch afterwards (if the caller may).
    delete_branch: bool,
    /// SHA that pull request head must match to allow merge.
    sha: Option<String>,
    /// The base branch it must have.
    base: Option<String>,
}

async fn merge(
    State(state): State<AppState>,
    caller: Caller,
    Path((owner, name, number)): Path<(String, String, i64)>,
    body: axum::body::Bytes,
) -> ApiResult<Json<Value>> {
    let user = caller.writer()?;
    let (r, access) = find_repo(&state, &caller, &owner, &name).await?;
    need(&caller, &r, access, Access::Write)?;
    let i = find_pull(&state, &r, number).await?;
    // The body is optional.
    let body: MergeRequest = if body.iter().all(u8::is_ascii_whitespace) {
        MergeRequest::default()
    } else {
        serde_json::from_slice(&body).map_err(|e| error(StatusCode::UNPROCESSABLE_ENTITY, format!("Invalid JSON: {e}")))?
    };
    let method = body.merge_method.as_deref().unwrap_or("merge");
    let Some(style) = keel_core::parse_style(method) else {
        return Err(error(StatusCode::UNPROCESSABLE_ENTITY, format!("Unknown merge_method “{method}”: use merge, squash or rebase")));
    };
    let seen = Seen { head: body.sha.as_deref(), base: body.base.as_deref() };
    match state.core.merge_pull(&r, &i, user, style, body.delete_branch, seen).await {
        Ok(sha) => Ok(Json(json!({ "sha": sha.to_string(), "merged": true, "message": "Pull request merged" }))),
        // GitHub answers 405 for pull requests that can't be merged.
        Err(keel_core::Error::Invalid(msg)) => Err(error(StatusCode::METHOD_NOT_ALLOWED, msg)),
        Err(e) => Err(e.into()),
    }
}

// ---------------------------------------------------------------------------
// Releases
// ---------------------------------------------------------------------------

/// A release the caller may see (drafts need write access).
async fn find_release(state: &AppState, r: &Repo, access: Access, id: i64) -> ApiResult<keel_core::Release> {
    state
        .core
        .release(r.id, id)
        .await?
        .filter(|rel| !rel.draft || access >= Access::Write)
        .ok_or_else(not_found_error)
}

async fn list_releases(
    State(state): State<AppState>,
    caller: Caller,
    Path((owner, name)): Path<(String, String)>,
    Q(paging): Q<Paging>,
    OriginalUri(uri): OriginalUri,
) -> ApiResult {
    let (r, access) = find_repo(&state, &caller, &owner, &name).await?;
    let mut list = state.core.releases(r.id, access >= Access::Write, paging.offset(), paging.per_page() + 1).await?;
    let more = list.len() as i64 > paging.per_page();
    list.truncate(paging.per_page() as usize);
    let mut items = Vec::new();
    for rel in &list {
        items.push(state.core.release_json(&r, rel).await?);
    }
    Ok(paged(&state, &uri, &paging, items, more))
}

async fn latest_release(
    State(state): State<AppState>,
    caller: Caller,
    Path((owner, name)): Path<(String, String)>,
) -> ApiResult<Json<Value>> {
    let (r, _) = find_repo(&state, &caller, &owner, &name).await?;
    let rel = state.core.latest_release(r.id).await?.ok_or_else(not_found_error)?;
    Ok(Json(state.core.release_json(&r, &rel).await?))
}

async fn release_by_tag(
    State(state): State<AppState>,
    caller: Caller,
    Path((owner, name, tag)): Path<(String, String, String)>,
) -> ApiResult<Json<Value>> {
    let (r, access) = find_repo(&state, &caller, &owner, &name).await?;
    let rel = state
        .core
        .release_by_tag(r.id, &tag)
        .await?
        .filter(|rel| !rel.draft || access >= Access::Write)
        .ok_or_else(not_found_error)?;
    Ok(Json(state.core.release_json(&r, &rel).await?))
}

async fn get_release(
    State(state): State<AppState>,
    caller: Caller,
    Path((owner, name, id)): Path<(String, String, i64)>,
) -> ApiResult<Json<Value>> {
    let (r, access) = find_repo(&state, &caller, &owner, &name).await?;
    let rel = find_release(&state, &r, access, id).await?;
    Ok(Json(state.core.release_json(&r, &rel).await?))
}

#[derive(Deserialize)]
pub struct NewRelease {
    tag_name: String,
    /// Where to create the tag if it doesn't exist: a branch or commit
    /// (default: the default branch).
    target_commitish: Option<String>,
    #[serde(default)]
    name: String,
    #[serde(default)]
    body: String,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
}

async fn create_release(
    State(state): State<AppState>,
    caller: Caller,
    Path((owner, name)): Path<(String, String)>,
    Body(body): Body<NewRelease>,
) -> ApiResult {
    let user = caller.writer()?;
    let (r, access) = find_repo(&state, &caller, &owner, &name).await?;
    need(&caller, &r, access, Access::Write)?;
    let target = match body.target_commitish {
        Some(t) => t,
        None => crate::repo::with_git(&state, &r, |g| Ok(g.default_branch()?.unwrap_or_default())).await?,
    };
    let rel = state
        .core
        .create_release(&r, user, &body.tag_name, &target, &body.name, &body.body, body.draft, body.prerelease)
        .await?;
    Ok((StatusCode::CREATED, Json(state.core.release_json(&r, &rel).await?)).into_response())
}

#[derive(Deserialize)]
pub struct ReleaseUpdate {
    name: Option<String>,
    body: Option<String>,
    prerelease: Option<bool>,
    /// `false` publishes a draft.
    draft: Option<bool>,
}

async fn update_release(
    State(state): State<AppState>,
    caller: Caller,
    Path((owner, name, id)): Path<(String, String, i64)>,
    Body(body): Body<ReleaseUpdate>,
) -> ApiResult<Json<Value>> {
    let user = caller.writer()?;
    let (r, access) = find_repo(&state, &caller, &owner, &name).await?;
    need(&caller, &r, access, Access::Write)?;
    let rel = find_release(&state, &r, access, id).await?;
    let mut rel = state.core.edit_release(&rel, user, body.name.as_deref(), body.body.as_deref(), body.prerelease, None).await?;
    if body.draft == Some(false) {
        rel = state.core.publish_release(&r, &rel, user).await?;
    } else if body.draft == Some(true) && !rel.draft {
        return Err(error(StatusCode::UNPROCESSABLE_ENTITY, "Published releases can't become drafts again"));
    }
    Ok(Json(state.core.release_json(&r, &rel).await?))
}

async fn delete_release(
    State(state): State<AppState>,
    caller: Caller,
    Path((owner, name, id)): Path<(String, String, i64)>,
) -> ApiResult {
    let user = caller.writer()?;
    let (r, access) = find_repo(&state, &caller, &owner, &name).await?;
    need(&caller, &r, access, Access::Write)?;
    let rel = find_release(&state, &r, access, id).await?;
    state.core.delete_release(&rel, user).await?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

async fn list_assets(
    State(state): State<AppState>,
    caller: Caller,
    Path((owner, name, id)): Path<(String, String, i64)>,
) -> ApiResult<Json<Value>> {
    let (r, access) = find_repo(&state, &caller, &owner, &name).await?;
    let rel = find_release(&state, &r, access, id).await?;
    Ok(Json(state.core.release_json(&r, &rel).await?["assets"].clone()))
}

#[derive(Deserialize)]
pub struct AssetQuery {
    name: String,
}

/// `POST …/releases/<id>/assets?name=<file>` with the file as the body.
async fn upload_asset(
    State(state): State<AppState>,
    caller: Caller,
    Path((owner, name, id)): Path<(String, String, i64)>,
    Q(q): Q<AssetQuery>,
    headers: axum::http::HeaderMap,
    body: axum::body::Body,
) -> ApiResult {
    let writable = async |caller: &Caller| -> ApiResult<(Repo, keel_core::Release)> {
        caller.writer()?;
        let (r, access) = find_repo(&state, caller, &owner, &name).await?;
        need(caller, &r, access, Access::Write)?;
        let rel = find_release(&state, &r, access, id).await?;
        Ok((r, rel))
    };
    let (r, _) = writable(&caller).await?;
    let content_type = headers.get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).unwrap_or("application/octet-stream");
    let stream = futures_util::StreamExt::map(body.into_data_stream(), |c| c.map_err(|e| e.to_string()));
    let announced = crate::announced(&headers).filter(|size| *size <= state.core.config.lfs_max_bytes);
    let room = state.core.reserve_file(r.owner_id, announced).await?;
    let (mut tmp, size) = crate::releases::receive_upload(&state, &room, Box::pin(stream))
        .await?
        .map_err(|msg| error(StatusCode::PAYLOAD_TOO_LARGE, msg))?;
    // Receiving a large file takes a while. Meanwhile the release or the
    // token may have been deleted, or the user may have lost their access.
    let caller = Caller::of(&headers, &state).await?;
    let user = caller.writer()?;
    let (r, rel) = writable(&caller).await?;
    state.core.add_release_asset(&rel, user, &q.name, content_type, tmp.path(), size, room).await?;
    tmp.persist();
    let rel_json = state.core.release_json(&r, &rel).await?;
    let asset = rel_json["assets"].as_array().and_then(|a| a.iter().find(|x| x["name"] == q.name.trim()).cloned());
    Ok((StatusCode::CREATED, Json(asset.unwrap_or(Value::Null))).into_response())
}

async fn delete_asset(
    State(state): State<AppState>,
    caller: Caller,
    Path((owner, name, asset)): Path<(String, String, i64)>,
) -> ApiResult {
    caller.writer()?;
    let (r, access) = find_repo(&state, &caller, &owner, &name).await?;
    need(&caller, &r, access, Access::Write)?;
    let release_id = state.core.release_of_asset(asset).await?.ok_or_else(not_found_error)?;
    let rel = find_release(&state, &r, access, release_id).await?;
    state.core.delete_release_asset(&rel, asset).await?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

#[cfg(test)]
mod tests {
    use axum::http::Method;

    use super::*;

    #[test]
    fn paging_never_overflows() {
        let p = Paging { page: Some(i64::MAX), per_page: Some(i64::MAX) };
        assert_eq!(p.page(), MAX_PAGE);
        assert_eq!(p.per_page(), 100);
        assert_eq!(p.offset(), (MAX_PAGE - 1) * 100);
        let (sliced, more) = page_of(vec![1, 2, 3], &p);
        assert!(sliced.is_empty());
        assert!(!more);
        let p2 = Paging { page: Some(-5), per_page: Some(0) };
        assert_eq!((p2.page(), p2.per_page(), p2.offset()), (1, 1, 0));
    }

    #[tokio::test]
    async fn deleting_pull_requests() {
        let site = crate::tests::Site::start("api-delete", |_| {}).await;
        let core = &site.state.core;
        let (repo, _) = crate::pulls::tests::pull_with(&site, "x", &[("b.txt".into(), "b\n".into())]).await;
        core.set_collaborator(&repo, "bob", Access::Write).await.unwrap();
        let mut tokens = Vec::new();
        for (name, write) in [("ada", true), ("ada", false), ("bob", true)] {
            tokens.push(core.create_token(site.user(name).await.id, "t", write, false, false, None).await.unwrap().1);
        }
        let api = async |method, path: &str, token: &str| site.browser().api(method, path, token, &json!({ "state": "closed" })).await;
        let (issue, pull) = ("/repos/ada/x/issues/1", "/repos/ada/x/pulls/1");
        let answer = api(Method::DELETE, pull, &tokens[0]).await;
        assert!(answer.status == 422 && answer.text.contains("Only closed pull requests"), "{}", answer.text);
        assert_eq!(api(Method::PATCH, issue, &tokens[0]).await.status, 200);
        for (token, status) in [(&*tokens[1], 403), (&tokens[2], 403), ("wrong", 401), (&tokens[0], 204), (&tokens[0], 410)] {
            let answer = api(Method::DELETE, pull, token).await;
            assert_eq!(answer.status, status, "{}", answer.text);
        }
        for path in [issue, pull] {
            let answer = api(Method::GET, path, &tokens[2]).await;
            assert_eq!((answer.status, answer.text.as_str()), (410.try_into().unwrap(), r#"{"message":"Pull request #1 was deleted."}"#));
        }
        assert_eq!(api(Method::GET, "/repos/ada/x/pulls/2", &tokens[2]).await.status, 404);
    }

    /// Somebody without write access can change their own, but nothing of
    /// anybody else's, whatever they send.
    #[tokio::test]
    async fn changing_ones_own_issues() {
        let site = crate::tests::Site::start("api-own", |_| {}).await;
        let core = &site.state.core;
        let (ada, bob) = (site.user("ada").await, site.user("bob").await);
        let repo = core.create_repo(&ada, "x", "", false).await.unwrap();
        for by in [&ada, &bob] {
            core.create_issue(repo.id, by, "Crash", "It does.").await.unwrap();
        }
        let (_, token) = core.create_token(bob.id, "t", true, false, false, None).await.unwrap();
        let now = async |number: i64| {
            let issue = core.issue(repo.id, number).await.unwrap().unwrap();
            [issue.title, issue.body, issue.state]
        };
        let mut his = ["Crash", "It does.", "open"];
        for (i, (field, value)) in [("title", "Fixed"), ("body", "It did."), ("state", "closed")].into_iter().enumerate() {
            his[i] = value;
            for (number, status) in [(1, 403), (2, 200)] {
                let path = format!("/repos/ada/x/issues/{number}");
                assert_eq!(site.browser().api(Method::PATCH, &path, &token, &json!({ field: value })).await.status, status, "{field}");
            }
            assert_eq!((now(1).await, now(2).await), (["Crash", "It does.", "open"].map(String::from), his.map(String::from)));
        }
    }

    /// An answer that says no means that nothing happened.
    #[tokio::test]
    async fn refused_changes_leave_issues_alone() {
        let site = crate::tests::Site::start("api-issues", |_| {}).await;
        let core = &site.state.core;
        let ada = site.user("ada").await;
        let repo = core.create_repo(&ada, "x", "", false).await.unwrap();
        let (_, token) = core.create_token(ada.id, "t", true, false, false, None).await.unwrap();
        let api = async |method, path: &str, body: &Value| site.browser().api(method, path, &token, body).await;

        let wrong = [
            (json!({ "labels": ["bug", "nope"] }), "No label named “nope”"),
            (json!({ "labels": vec!["bug"; 101] }), "at most 100 labels"),
            (json!({ "assignees": ["ada", "nobody"] }), "No user named “nobody”"),
            (json!({ "assignees": vec!["ada"; 11] }), "At most 10 people"),
            (json!({ "milestone": 99 }), "That milestone doesn't exist."),
            (json!({ "title": " " }), "Titles are"),
        ];
        for (part, why) in &wrong {
            let mut body = json!({ "title": "Crash", "body": "It does." });
            body.as_object_mut().unwrap().extend(part.as_object().unwrap().clone());
            let answer = api(Method::POST, "/repos/ada/x/issues", &body).await;
            assert!(answer.status == 422 && answer.text.contains(why), "{}: {}", answer.status, answer.text);
        }
        assert!(core.issue(repo.id, 1).await.unwrap().is_none());

        let body = json!({ "title": "Crash", "labels": ["BUG", "question"], "assignees": ["ada"] });
        assert_eq!(api(Method::POST, "/repos/ada/x/issues", &body).await.status, 201);
        let now = async || {
            let issue = core.issue(repo.id, 1).await.unwrap().unwrap();
            let labels: Vec<String> = core.labels_of(&[issue.id]).await.unwrap()[&issue.id].iter().map(|l| l.name.clone()).collect();
            (issue.title, issue.state, labels.join(" "), core.timeline(issue.id, None).await.unwrap().entries.len())
        };
        let before = now().await;
        assert_eq!((before.0.as_str(), before.1.as_str(), before.2.as_str()), ("Crash", "open", "bug question"));
        for (part, why) in wrong.iter().chain(&[(json!({ "state": "gone" }), "Unknown state “gone”")]) {
            let mut body = json!({ "title": "Other", "body": "Other", "state": "closed", "labels": [], "assignees": [] });
            body.as_object_mut().unwrap().extend(part.as_object().unwrap().clone());
            let answer = api(Method::PATCH, "/repos/ada/x/issues/1", &body).await;
            assert!(answer.status == 422 && answer.text.contains(why), "{}: {}", answer.status, answer.text);
            assert_eq!(now().await, before);
        }

        let body = json!({ "title": "Fixed", "state": "closed", "labels": ["enhancement"], "assignees": [] });
        assert_eq!(api(Method::PATCH, "/repos/ada/x/issues/1", &body).await.status, 200);
        let after = now().await;
        assert_eq!((after.0.as_str(), after.1.as_str(), after.2.as_str()), ("Fixed", "closed", "enhancement"));
    }

    /// The same for a pull request, whose base branch can be changed too.
    #[tokio::test]
    async fn changing_pull_requests() {
        let site = crate::tests::Site::start("api-pulls", |_| {}).await;
        let core = &site.state.core;
        let (ada, bob) = (site.user("ada").await, site.user("bob").await);
        let repo = core.create_repo(&ada, "x", "", false).await.unwrap();
        let path = core.repo_path(&repo);
        crate::repo::with_git(&site.state, &repo, move |g| {
            let who = keel_git::Identity::new("Ada", "ada@example.com");
            let first = g.commit_files("main", None, &[("a.txt", Some(b"a\n"))], "first", &who)?;
            for branch in ["topic", "next"] {
                crate::tests::git(&path, &["branch", branch, "main"], "");
                g.commit_files(branch, Some(first), &[(branch, Some(b"b\n"))], branch, &who)?;
            }
            Ok(())
        })
        .await
        .unwrap();
        core.create_pull(&repo, &ada, "Topic", "", "main", &repo, "topic", false).await.unwrap();
        let (_, adas) = core.create_token(ada.id, "t", true, false, false, None).await.unwrap();
        let (_, bobs) = core.create_token(bob.id, "t", true, false, false, None).await.unwrap();
        let (_, reads) = core.create_token(ada.id, "r", false, false, false, None).await.unwrap();
        let api = async |method, path: &str, token: &str, body: &Value| {
            let answer = site.browser().api(method, &format!("/repos/ada/x/pulls/1{path}"), token, body).await;
            (answer.status, serde_json::from_str::<Value>(&answer.text).unwrap())
        };
        let patch = async |token: &str, body: Value| api(Method::PATCH, "", token, &body).await;
        for (token, body, status, why) in [
            (&bobs, json!({ "base": "next" }), 403, "Only the author and people with write access can change this"),
            (&reads, json!({ "base": "next" }), 403, "This access token is read-only"),
            (&adas, json!({ "title": "Other", "state": "closed", "base": "gone" }), 422, "That branch doesn’t exist."),
            (&adas, json!({ "title": " ", "base": "next" }), 422, "Titles are"),
            (&adas, json!({ "state": "merged", "base": "next" }), 422, "Unknown state “merged”"),
        ] {
            let (got, answer) = patch(token, body).await;
            assert!(got == status && answer["message"].as_str().unwrap().starts_with(why), "{got} {answer}");
        }
        let (_, before) = api(Method::GET, "", &adas, &json!({})).await;
        assert_eq!((&before["title"], &before["state"], &before["base"]["ref"]), (&json!("Topic"), &json!("open"), &json!("main")));
        let (status, now) = patch(&adas, json!({ "title": "Better", "base": "next" })).await;
        assert_eq!((status, &now["title"], &now["base"]["ref"]), (200, &json!("Better"), &json!("next")));
        assert_eq!(now, api(Method::GET, "", &adas, &json!({})).await.1);

        // Whoever saw it with the one before hears of the change.
        for (method, path, token, body) in [
            (Method::POST, "/reviews", &bobs, json!({ "event": "APPROVE", "base": "main" })),
            (Method::PUT, "/merge", &adas, json!({ "base": "main" })),
        ] {
            let (status, answer) = api(method, path, token, &body).await;
            let why = "The base branch was changed to next since you loaded this pull request.";
            assert_eq!((status, &answer["message"]), (409, &json!(why)));
        }
        // So does whoever saw other commits.
        let other = &now["base"]["sha"];
        for (method, path, token, body) in [
            (Method::POST, "/reviews", &bobs, json!({ "event": "APPROVE", "commit_id": other })),
            (Method::PUT, "/merge", &adas, json!({ "sha": other })),
        ] {
            let (status, answer) = api(method, path, token, &body).await;
            assert!(status == 409 && answer["message"].as_str().unwrap().starts_with("New commits were pushed"), "{status} {answer}");
        }
        // A closed one keeps its base branch; sending the same is no change.
        let (status, now) = patch(&adas, json!({ "base": "next", "state": "closed" })).await;
        assert_eq!((status, &now["state"]), (200, &json!("closed")));
        assert_eq!(patch(&adas, json!({ "base": "main", "state": "open" })).await.0, 422);
        assert_eq!(patch(&adas, json!({ "base": "next", "body": "More" })).await.0, 200);
        assert_eq!(patch(&adas, json!({ "base": null, "state": "open" })).await.0, 200);
        assert_eq!(api(Method::PUT, "/merge", &adas, &json!({ "base": "next" })).await.0, 200);
        core.create_issue(repo.id, &ada, "Bug", "").await.unwrap();
        let answer = site.browser().api(Method::PATCH, "/repos/ada/x/pulls/2", &adas, &json!({ "title": "x" })).await;
        assert_eq!(answer.status, 404);
        // What somebody else closed can't be reopened by its author, and
        // then the rest of it doesn't change either.
        let fork = core.fork_repo(&repo, &bob, "x").await.unwrap();
        let his = core.create_pull(&repo, &bob, "His", "", "main", &fork, "topic", false).await.unwrap();
        core.set_issue_open(&his, &ada, false).await.unwrap();
        let answer = site.browser().api(Method::PATCH, "/repos/ada/x/pulls/3", &bobs, &json!({ "title": "Worse", "state": "open" })).await;
        assert_eq!((answer.status, core.issue(repo.id, 3).await.unwrap().unwrap().title.as_str()), (422, "His"));
    }
}
