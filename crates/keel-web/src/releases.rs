//! Release pages: the list, a release, creating and editing releases, and
//! their files.

use std::sync::atomic::{AtomicU64, Ordering};

use askama::Template;
use axum::Form;
use axum::extract::{Multipart, State};
use axum::http::{HeaderMap, HeaderValue, header};
use axum::response::{IntoResponse, Redirect};
use futures_util::StreamExt;
use keel_core::{Access, Release, Repo, Reservation, User, file_bytes};
use serde::Deserialize;
use tokio::io::AsyncWriteExt;

use crate::error::{AppResult, html};
use crate::extract::{Path, Query};
use crate::render::{datetime, human_size, relative_time};
use crate::repo::{RepoView, choices, encode_path, load, ref_names, with_git};
use crate::session::{SignedIn, Viewer, still_signed_in};
use crate::stored::{self, Stored};
use crate::texts::{Listed, Renderer};
use crate::unsaved::{Editing, Written};
use crate::{AppError, AppState, Page};

const PER_PAGE: i64 = 10;

pub(crate) struct AssetView {
    pub id: i64,
    pub name: String,
    pub size: String,
    pub downloads: i64,
    pub url: String,
}

pub(crate) struct ReleaseView {
    pub id: i64,
    pub tag: String,
    pub name: String,
    pub notes: Listed,
    pub draft: bool,
    pub prerelease: bool,
    pub latest: bool,
    pub author: crate::issues::Person,
    pub when: String,
    pub when_full: String,
    pub url: String,
    pub edit_url: String,
    pub zip_url: String,
    pub tgz_url: String,
    pub assets: Vec<AssetView>,
}

fn base(repo: &Repo) -> String {
    format!("/{}/{}", repo.owner, repo.name)
}

async fn view(state: &AppState, repo: &Repo, r: &Release, latest: Option<i64>, notes: Listed) -> AppResult<ReleaseView> {
    let b = base(repo);
    let tag = encode_path(&r.tag);
    let assets = state
        .core
        .release_assets(r.id)
        .await?
        .into_iter()
        .map(|a| AssetView {
            url: format!("{b}/releases/download/{tag}/{}", encode_path(&a.name).replace('/', "%2F")),
            id: a.id,
            name: a.name,
            size: human_size(a.size as usize),
            downloads: a.downloads,
        })
        .collect();
    let when = r.published_at.unwrap_or(r.created_at);
    Ok(ReleaseView {
        id: r.id,
        name: r.name().to_owned(),
        notes,
        draft: r.draft,
        prerelease: r.prerelease,
        latest: latest == Some(r.id),
        author: crate::issues::person(&r.author, &r.imported_author),
        when: relative_time(when),
        when_full: datetime(when),
        url: format!("{b}/releases/tag/{tag}"),
        edit_url: format!("{b}/releases/{}/edit", r.id),
        zip_url: format!("{b}/archive/{tag}.zip"),
        tgz_url: format!("{b}/archive/{tag}.tar.gz"),
        tag: r.tag.clone(),
        assets,
    })
}

// ---------------------------------------------------------------------------
// List and single release
// ---------------------------------------------------------------------------

#[derive(Template)]
#[template(path = "releases/list.html")]
struct ListPage {
    page: Page,
    repo: RepoView,
    releases: Vec<ReleaseView>,
    can_edit: bool,
    newer_url: Option<String>,
    older_url: Option<String>,
    /// Showing one release (its page), rather than the list.
    single: bool,
}

#[derive(Deserialize)]
pub struct PageQuery {
    page: Option<i64>,
}

pub async fn list(
    State(state): State<AppState>,
    Viewer(viewer): Viewer,
    Path((owner, name)): Path<(String, String)>,
    Query(q): Query<PageQuery>,
) -> AppResult {
    let (repo, access) = load(&state, viewer.as_ref(), &owner, &name).await?;
    let can_edit = access >= Access::Write;
    let page_no = q.page.unwrap_or(1).clamp(1, 100_000);
    let mut releases = state.core.releases(repo.id, can_edit, page_no.saturating_sub(1).saturating_mul(PER_PAGE), PER_PAGE + 1).await?;
    let more = releases.len() as i64 > PER_PAGE;
    releases.truncate(PER_PAGE as usize);
    let latest = state.core.latest_release(repo.id).await?.map(|r| r.id);
    let notes = releases.iter().map(|r| (r.id, r.notes.clone())).collect();
    let notes = Renderer::new(&state, &repo).await?.list(&state, notes).await?;
    let mut views = Vec::new();
    for (r, notes) in releases.iter().zip(notes) {
        views.push(view(&state, &repo, r, latest, notes).await?);
    }
    let b = base(&repo);
    html(ListPage {
        repo: RepoView::new(&state, &repo, access, viewer.as_ref(), "releases", "").await?,
        page: Page::new(&state, viewer, format!("Releases · {}/{}", repo.owner, repo.name)),
        releases: views,
        can_edit,
        newer_url: (page_no > 1).then(|| format!("{b}/releases?page={}", page_no - 1)),
        older_url: more.then(|| format!("{b}/releases?page={}", page_no + 1)),
        single: false,
    })
}

pub async fn show(
    State(state): State<AppState>,
    Viewer(viewer): Viewer,
    Path((owner, name, tag)): Path<(String, String, String)>,
) -> AppResult {
    let (repo, access) = load(&state, viewer.as_ref(), &owner, &name).await?;
    let can_edit = access >= Access::Write;
    let release = state.core.release_by_tag(repo.id, &tag).await?.filter(|r| can_edit || !r.draft);
    let Some(release) = release else {
        // Most tags have none, and feeds link here for all of them.
        let code = format!("{}/tree/{}", base(&repo), encode_path(&tag));
        let exists = with_git(&state, &repo, move |g| Ok(!g.refs_called(&[tag], true).is_empty())).await?;
        return if exists { Ok(Redirect::to(&code).into_response()) } else { Err(AppError::NotFound) };
    };
    let latest = state.core.latest_release(repo.id).await?.map(|r| r.id);
    let notes = Renderer::new(&state, &repo).await?.list(&state, vec![(0, release.notes.clone())]).await?;
    let v = view(&state, &repo, &release, latest, notes.into_iter().next().unwrap_or_default()).await?;
    html(ListPage {
        repo: RepoView::new(&state, &repo, access, viewer.as_ref(), "releases", "").await?,
        page: Page::new(&state, viewer, format!("{} · {}/{}", release.name(), repo.owner, repo.name)),
        releases: vec![v],
        can_edit,
        newer_url: None,
        older_url: None,
        single: true,
    })
}

/// `/releases/download/<tag>/<file>`.
pub async fn download(
    State(state): State<AppState>,
    Viewer(viewer): Viewer,
    Path((owner, name, rest)): Path<(String, String, String)>,
    method: axum::http::Method,
    headers: HeaderMap,
) -> AppResult {
    let viewer = match viewer {
        Some(viewer) => Some(viewer),
        None => crate::api::Caller::known(&headers, &state).await,
    };
    let (repo, access) = load(&state, viewer.as_ref(), &owner, &name).await?;
    let (tag, file) = rest.rsplit_once('/').ok_or(AppError::NotFound)?;
    let release = state
        .core
        .release_by_tag(repo.id, tag)
        .await?
        .filter(|r| access >= Access::Write || !r.draft)
        .ok_or(AppError::NotFound)?;
    let asset = state.core.release_asset(release.id, file).await?.ok_or(AppError::NotFound)?;
    let stored = Stored {
        path: state.core.release_asset_path(asset.id),
        size: asset.size as u64,
        etag: format!("\"release-file-{}\"", asset.id),
        private: repo.is_private || release.draft,
        content_type: "application/octet-stream",
    };
    let mut res = stored::send(stored, &headers).await?;
    if stored::begins(&method, &headers) {
        state.core.count_download(asset.id).await?;
    }
    // Never shown inline: user content mustn't run on our origin.
    let disposition = format!("attachment; filename*=UTF-8''{}", encode_path(&asset.name).replace('/', "%2F"));
    if let Ok(v) = HeaderValue::from_str(&disposition) {
        res.headers_mut().insert(header::CONTENT_DISPOSITION, v);
    }
    Ok(res)
}

// ---------------------------------------------------------------------------
// Creating and editing
// ---------------------------------------------------------------------------

#[derive(Template)]
#[template(path = "releases/form.html")]
struct FormPage {
    page: Page,
    repo: RepoView,
    /// `None` when creating.
    release: Option<ReleaseView>,
    is_draft: bool,
    tags: Vec<String>,
    branches: Vec<String>,
    tag: String,
    target: String,
    title: String,
    notes: String,
    prerelease: bool,
    edit: Editing,
    max_size: String,
}

async fn writer_repo(state: &AppState, user: &User, owner: &str, name: &str) -> AppResult<(Repo, Access)> {
    let (repo, access) = load(state, Some(user), owner, name).await?;
    if access < Access::Write {
        return Err(AppError::Forbidden);
    }
    Ok((repo, access))
}

#[derive(Default)]
struct Draft {
    tag: String,
    target: String,
    title: String,
    notes: String,
    prerelease: bool,
}

/// The form for a new release or for changing one, which says what `d` does.
/// After a `refused` change: see [`Editing::new`].
async fn form_page(
    state: &AppState,
    user: User,
    repo: &Repo,
    release: Option<&Release>,
    d: Draft,
    refused: Option<(String, keel_core::Error)>,
) -> AppResult {
    let edit = Editing::new(release.map(Release::digest).unwrap_or_default(), refused, || {
        let Some(r) = release else { return Vec::new() };
        let kind = if r.prerelease { "Pre-release" } else { "Release" };
        vec![Written::new("Title", &r.title), Written::new("Notes", &r.notes), Written::new("Kind", kind)]
    })?;
    let (st, chosen) = (state.clone(), d.target.clone());
    let (tags, branches, target) = with_git(state, repo, move |g| {
        let names = ref_names(&st, g)?;
        let target = if chosen.is_empty() { g.default_branch()?.unwrap_or_default() } else { chosen };
        Ok((choices(&names.tags, ""), choices(&names.branches, &target), target))
    })
    .await?;
    let view = match release {
        // The form shows the notes as they're written.
        Some(r) => Some(view(state, repo, r, None, Listed::Empty).await?),
        None => None,
    };
    let title = match release {
        Some(r) => format!("Edit {} · {}/{}", r.name(), repo.owner, repo.name),
        None => format!("New release · {}/{}", repo.owner, repo.name),
    };
    html(FormPage {
        repo: RepoView::new(state, repo, state.core.access(repo, Some(&user)).await?, Some(&user), "releases", "").await?,
        page: Page::new(state, Some(user), title),
        is_draft: release.is_some_and(|r| r.draft),
        release: view,
        tags,
        branches,
        target,
        tag: d.tag,
        title: d.title,
        notes: d.notes,
        prerelease: d.prerelease,
        edit,
        max_size: human_size(state.core.config.lfs_max_bytes as usize),
    })
}

pub async fn new_form(
    State(state): State<AppState>,
    SignedIn(user): SignedIn,
    Path((owner, name)): Path<(String, String)>,
) -> AppResult {
    let (repo, _) = writer_repo(&state, &user, &owner, &name).await?;
    form_page(&state, user, &repo, None, Draft::default(), None).await
}

#[derive(Deserialize)]
pub struct ReleaseForm {
    #[serde(default)]
    tag: String,
    #[serde(default)]
    target: String,
    #[serde(default)]
    title: String,
    #[serde(default)]
    notes: String,
    prerelease: Option<String>,
    /// `publish`, or `draft` (save without publishing).
    #[serde(default)]
    action: String,
    /// See [`Editing::was`].
    #[serde(default)]
    was: String,
}

pub async fn create(
    State(state): State<AppState>,
    SignedIn(user): SignedIn,
    Path((owner, name)): Path<(String, String)>,
    Form(f): Form<ReleaseForm>,
) -> AppResult {
    let (repo, _) = writer_repo(&state, &user, &owner, &name).await?;
    let draft = f.action == "draft";
    let result = state
        .core
        .create_release(&repo, &user, &f.tag, &f.target, &f.title, &f.notes, draft, f.prerelease.is_some())
        .await;
    match result {
        Ok(r) if r.draft => Ok(Redirect::to(&format!("{}/releases/{}/edit", base(&repo), r.id)).into_response()),
        Ok(r) => Ok(Redirect::to(&format!("{}/releases/tag/{}", base(&repo), encode_path(&r.tag))).into_response()),
        Err(e) => {
            let d = Draft { tag: f.tag, target: f.target, title: f.title, notes: f.notes, prerelease: f.prerelease.is_some() };
            form_page(&state, user, &repo, None, d, Some((f.was, e))).await
        }
    }
}

async fn writable_release(state: &AppState, user: &User, owner: &str, name: &str, id: i64) -> AppResult<(Repo, Release)> {
    let (repo, _) = writer_repo(state, user, owner, name).await?;
    let release = state.core.release(repo.id, id).await?.ok_or(AppError::NotFound)?;
    Ok((repo, release))
}

pub async fn edit_form(
    State(state): State<AppState>,
    SignedIn(user): SignedIn,
    Path((owner, name, id)): Path<(String, String, i64)>,
) -> AppResult {
    let (repo, release) = writable_release(&state, &user, &owner, &name, id).await?;
    let d = Draft {
        tag: release.tag.clone(),
        target: release.target.clone(),
        title: release.title.clone(),
        notes: release.notes.clone(),
        prerelease: release.prerelease,
    };
    form_page(&state, user, &repo, Some(&release), d, None).await
}

pub async fn update(
    State(state): State<AppState>,
    SignedIn(user): SignedIn,
    Path((owner, name, id)): Path<(String, String, i64)>,
    Form(f): Form<ReleaseForm>,
) -> AppResult {
    let (repo, mut release) = writable_release(&state, &user, &owner, &name, id).await?;
    let mut was = f.was;
    let result = async {
        let prerelease = Some(f.prerelease.is_some());
        release = state.core.edit_release(&release, &user, Some(&f.title), Some(&f.notes), prerelease, Some(&was)).await?;
        was = release.digest();
        if f.action == "publish" {
            return state.core.publish_release(&repo, &release, &user).await;
        }
        Ok(release.clone())
    }
    .await;
    match result {
        Ok(r) if r.draft => Ok(Redirect::to(&format!("{}/releases/{}/edit", base(&repo), r.id)).into_response()),
        Ok(r) => Ok(Redirect::to(&format!("{}/releases/tag/{}", base(&repo), encode_path(&r.tag))).into_response()),
        Err(e) => {
            // It may have been changed just now.
            let release = state.core.release(repo.id, id).await?.ok_or(AppError::NotFound)?;
            let d = Draft { tag: release.tag.clone(), target: release.target.clone(), title: f.title, notes: f.notes, prerelease: f.prerelease.is_some() };
            form_page(&state, user, &repo, Some(&release), d, Some((was, e))).await
        }
    }
}

pub async fn delete(
    State(state): State<AppState>,
    SignedIn(user): SignedIn,
    Path((owner, name, id)): Path<(String, String, i64)>,
) -> AppResult {
    let (repo, release) = writable_release(&state, &user, &owner, &name, id).await?;
    state.core.delete_release(&release, &user).await?;
    Ok(Redirect::to(&format!("{}/releases", base(&repo))).into_response())
}

/// Streams an upload to a temporary file next to the release files,
/// refusing it past the size limit. Returns its guarded temp file and size.
/// `room` was reserved for it, and grows with it if need be.
pub(crate) async fn receive_upload<S, E>(state: &AppState, room: &Reservation, mut chunks: S) -> AppResult<Result<(crate::TempFile, u64), String>>
where
    S: futures_util::Stream<Item = Result<axum::body::Bytes, E>> + Unpin,
    E: std::fmt::Display,
{
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let dir = state.core.config.data_dir.join("releases");
    tokio::fs::create_dir_all(&dir).await?;
    let tmp = crate::TempFile::new(dir.join(format!("upload-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed))));
    let max = state.core.config.lfs_max_bytes;
    let mut file = tokio::fs::File::create(tmp.path()).await?;
    let mut size = 0u64;
    while let Some(chunk) = chunks.next().await {
        let chunk = match chunk {
            Ok(c) => c,
            Err(e) => {
                return Ok(Err(format!("The upload failed: {e}")));
            }
        };
        size += chunk.len() as u64;
        if size > max {
            drop(file);
            return Ok(Err(format!("Files can be at most {}.", human_size(max as usize))));
        }
        // Stop as soon as it can't fit, rather than after receiving it all.
        if room.hold(file_bytes(size)).is_err() {
            drop(file);
            return Ok(Err("The repository's owner is out of storage on this server.".into()));
        }
        file.write_all(&chunk).await?;
    }
    file.sync_all().await?;
    Ok(Ok((tmp, size)))
}

/// Attaches the uploaded files (`file` fields of a multipart form).
pub async fn upload(
    State(state): State<AppState>,
    SignedIn(user): SignedIn,
    Path((owner, name, id)): Path<(String, String, i64)>,
    headers: HeaderMap,
    mut multipart: Multipart,
) -> AppResult {
    let (mut repo, mut release) = writable_release(&state, &user, &owner, &name, id).await?;
    let mut error = None;
    while let Some(field) = multipart.next_field().await.map_err(|e| AppError::BadRequest(e.body_text()))? {
        if field.name() != Some("file") {
            continue;
        }
        let file_name = field.file_name().unwrap_or_default().to_owned();
        if file_name.is_empty() {
            continue; // no file chosen
        }
        let content_type = field.content_type().unwrap_or("application/octet-stream").to_owned();
        let stream = field.map(|c| c.map_err(|e| e.body_text()));
        let room = match state.core.reserve_file(repo.owner_id, None).await {
            Ok(room) => room,
            Err(keel_core::Error::Invalid(msg)) => {
                error = Some(msg);
                break;
            }
            Err(e) => return Err(e.into()),
        };
        let (mut tmp, size) = match receive_upload(&state, &room, Box::pin(stream)).await? {
            Ok(v) => v,
            Err(msg) => {
                error = Some(msg);
                break;
            }
        };
        // Receiving a large file takes a while. Meanwhile the release may
        // have been deleted, or the user may have lost their access.
        let user = still_signed_in(&state, &headers, &user).await?;
        (repo, release) = writable_release(&state, &user, &owner, &name, id).await?;
        match state.core.add_release_asset(&release, &user, &file_name, &content_type, tmp.path(), size, room).await {
            Ok(_) => tmp.persist(),
            Err(keel_core::Error::Invalid(msg)) => {
                error = Some(msg);
                break;
            }
            Err(e) => return Err(e.into()),
        }
    }
    match error {
        None => Ok(Redirect::to(&format!("{}/releases/{}/edit", base(&repo), release.id)).into_response()),
        Some(msg) => {
            let d = Draft {
                tag: release.tag.clone(),
                target: release.target.clone(),
                title: release.title.clone(),
                notes: release.notes.clone(),
                prerelease: release.prerelease,
            };
            form_page(&state, user, &repo, Some(&release), d, Some((release.digest(), keel_core::Error::Invalid(msg)))).await
        }
    }
}

pub async fn delete_asset(
    State(state): State<AppState>,
    SignedIn(user): SignedIn,
    Path((owner, name, id, asset)): Path<(String, String, i64, i64)>,
) -> AppResult {
    let (repo, release) = writable_release(&state, &user, &owner, &name, id).await?;
    state.core.delete_release_asset(&release, asset).await?;
    Ok(Redirect::to(&format!("{}/releases/{}/edit", base(&repo), release.id)).into_response())
}

#[cfg(test)]
mod tests {
    use axum::http::{Method, StatusCode};

    use super::*;
    use crate::tests::{Site, scratch_state};

    /// Files that come at the same time can't each use the same free space,
    /// whether their size is known (from the API) or not (from the form).
    #[tokio::test]
    async fn uploads_at_once_share_the_room() {
        const MIB: usize = 1 << 20;
        let site = Site::start("release-room", |config| config.quota_bytes = Some(5 * MIB as u64)).await;
        let core = &site.state.core;
        let bob = site.user("bob").await;
        let repo = core.create_repo(&bob, "x", "", false).await.unwrap();
        let who = keel_git::Identity::new("Bob", "bob@example.com");
        let git = keel_git::GitRepo::open(&core.repo_path(&repo)).unwrap();
        git.commit_files("main", None, &[("a", Some(b"a"))], "a", &who).unwrap();
        let release = core.create_release(&repo, &bob, "v1", "main", "", "", true, false).await.unwrap();
        let files = async || {
            let files = core.release_assets(release.id).await.unwrap();
            files.into_iter().map(|a| (a.name, a.size as usize / MIB)).collect::<Vec<_>>()
        };

        let (client, token) = (reqwest::Client::new(), core.create_token(bob.id, "t", true, false, false, None).await.unwrap().1);
        let with_api = async |name: &str, mib: usize| {
            let url = format!("{}/api/v1/repos/bob/x/releases/{}/assets?name={name}", core.config.base_url, release.id);
            let answer = client.post(url).bearer_auth(&token).body(vec![0u8; mib * MIB]).send().await.unwrap();
            (answer.status().as_u16(), answer.text().await.unwrap())
        };
        let mut browser = site.signed_in("bob", 0).await;
        let mut with_form = async |name: &str, mib: usize| {
            browser.upload(&format!("/bob/x/releases/{}/assets", release.id), name, &vec![0u8; mib * MIB]).await
        };

        // Something else that's on its way.
        let other = core.reserve_storage(bob.id, 3 * MIB as u64).await.unwrap();
        let (status, text) = with_api("big.bin", 3).await;
        assert!(status == 422 && text.contains("bob is out of storage"), "{status} {text}");
        with_form("big.bin", 3).await.has(&["out of storage on this server"]);
        assert_eq!(files().await, []);
        assert_eq!(with_form("form.bin", 1).await.status, 303);
        drop(other);
        assert_eq!(with_api("api.bin", 3).await.0, 201);
        assert_eq!(files().await, [("api.bin".to_owned(), 3), ("form.bin".to_owned(), 1)]);
        assert_eq!(with_api("more.bin", 1).await.0, 422, "now they are stored");
        let stored = std::fs::read_dir(core.config.data_dir.join("releases")).unwrap().count();
        assert_eq!(stored, 2, "nothing left behind");
    }

    /// A download that goes on where it stopped counts once, and no cache on
    /// the way keeps a private file for others.
    #[tokio::test]
    async fn downloads() {
        let (state, repo, dir) = scratch_state("downloads", &[("a", "a")]).await;
        let core = &state.core;
        let ada = core.user_by_name("ada").await.unwrap().unwrap();
        let release = core.create_release(&repo, &ada, "v1", "main", "One", "", false, false).await.unwrap();
        let upload = dir.0.join("upload");
        std::fs::write(&upload, "0123456789").unwrap();
        let room = core.reserve_file(ada.id, Some(10)).await.unwrap();
        let asset = core.add_release_asset(&release, &ada, "app.zip", "application/zip", &upload, 10, room).await.unwrap();
        let get = async |method: Method, asked: &[(header::HeaderName, &str)]| {
            let headers = asked.iter().map(|(name, value)| (name.clone(), value.parse().unwrap())).collect();
            let path = ("ada".into(), "x".into(), "v1/app.zip".into());
            let res = download(State(state.clone()), Viewer(Some(ada.clone())), Path(path), method, headers).await.unwrap();
            let cached = res.headers()[header::CACHE_CONTROL].to_str().unwrap().to_owned();
            let status = res.status();
            let body = axum::body::to_bytes(res.into_body(), usize::MAX).await.unwrap();
            (status, cached, String::from_utf8(body.to_vec()).unwrap())
        };
        let downloads = async || core.release_asset(release.id, "app.zip").await.unwrap().unwrap().downloads;
        let etag = format!("\"release-file-{}\"", asset.id);
        assert_eq!(get(Method::GET, &[]).await, (StatusCode::OK, "public, no-cache".into(), "0123456789".into()));
        assert_eq!(downloads().await, 1);
        let rest = [(header::RANGE, "bytes=4-"), (header::IF_RANGE, etag.as_str())];
        assert_eq!(get(Method::GET, &rest).await, (StatusCode::PARTIAL_CONTENT, "public, no-cache".into(), "456789".into()));
        assert_eq!(get(Method::GET, &[(header::IF_NONE_MATCH, &etag)]).await.0, StatusCode::NOT_MODIFIED);
        assert_eq!(get(Method::HEAD, &[]).await.0, StatusCode::OK);
        assert_eq!(downloads().await, 1);
        core.update_repo(repo.id, "", true).await.unwrap();
        assert_eq!(get(Method::GET, &[]).await.1, "private, no-cache");
        assert_eq!(downloads().await, 2);
    }
}
