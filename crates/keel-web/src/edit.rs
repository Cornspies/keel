//! Changing files in the browser: editing, creating, uploading and
//! deleting them, committed to the branch or to a new one for a pull
//! request (see [`keel_core::FileEdit`]).

use std::time::{Duration, Instant};

use askama::Template;
use axum::Form;
use axum::extract::multipart::{Field, MultipartError};
use axum::extract::{Multipart, State};
use axum::http::HeaderMap;
use axum::response::{IntoResponse, Redirect};
use bytes::Bytes;
use keel_core::{Access, FileEdit, FileWrite, Repo, User};
use keel_git::Oid;
use serde::Deserialize;

use crate::error::{AppResult, html};
use crate::extract::Path;
use crate::render::human_size;
use crate::repo::{RepoView, encode_path, load, with_git};
use crate::session::{SignedIn, still_signed_in};
use crate::turns::{Busy, Limits, Progress, Stop};
use crate::{AppError, AppState, Page};

/// Bigger files aren't edited in the browser.
const MAX_EDIT: usize = 1024 * 1024;
/// The largest form with one: most characters take three times as much.
pub(crate) const MAX_EDIT_FORM: usize = 3 * MAX_EDIT + 64 * 1024;
/// Per uploaded file, and for all files of an upload.
pub(crate) const MAX_UPLOAD_FILE: usize = 25 * 1024 * 1024;
pub(crate) const MAX_UPLOAD: usize = 100 * 1024 * 1024;
const MAX_UPLOAD_FILES: usize = 100;
/// Turns to upload files. They are held in memory until they're committed
/// (up to [`MAX_UPLOAD`] each time), which anyone with a repository can ask
/// for.
pub(crate) const UPLOAD_TURNS: Limits = Limits {
    all: 2,
    anonymous: 0,
    per_account: 1,
    // Proxies wait a minute for some of the request to be read.
    wait: Duration::from_secs(45),
    slow_rate: 64 * 1024,
    idle: Duration::from_secs(30),
    lead: 1,
    unread: Duration::MAX,
    longest: Duration::from_secs(600),
};

/// Where a change happens: a branch, its tip (`None` in an empty
/// repository) and a path in it.
struct Spot {
    branch: String,
    tip: Option<Oid>,
    path: String,
    /// There's a symbolic link: its content is only a path.
    is_link: bool,
    /// Changes must go through a pull request.
    protected: bool,
    /// A free branch name for the changes, like `ada-patch-1`.
    suggested_branch: String,
}

impl Spot {
    /// The branch that the page's tabs lead to, if there are any yet.
    fn default_rev(&self) -> &str {
        if self.tip.is_some() { &self.branch } else { "" }
    }
}

async fn writer(state: &AppState, user: &User, owner: &str, name: &str) -> AppResult<(Repo, Access)> {
    let (repo, access) = load(state, Some(user), owner, name).await?;
    if access < Access::Write {
        return Err(AppError::Forbidden);
    }
    if state.core.is_mirror(repo.id).await? {
        return Err(AppError::BadRequest("This repository is a mirror; change the repository it mirrors.".into()));
    }
    Ok((repo, access))
}

async fn spot(state: &AppState, repo: &Repo, user: &User, rest: String) -> AppResult<Spot> {
    let username = user.username.clone();
    let (branch, tip, path, is_link, suggested_branch) = with_git(state, repo, move |g| {
        let (branch, tip, path) = match g.resolve_branch_path(&rest) {
            Some((b, t, p)) => (b, Some(t), p),
            // An empty repository: the first commit goes to HEAD's branch.
            None if !g.has_branches()? => {
                let head = g.head_branch().unwrap_or_else(|| "main".into());
                let rest = rest.trim_matches('/');
                let path = match rest.strip_prefix(head.as_str()) {
                    Some("") => String::new(),
                    Some(p) if p.starts_with('/') => p[1..].to_owned(),
                    _ => return Err(AppError::NotFound),
                };
                (head, None, path)
            }
            None => return Err(AppError::NotFound),
        };
        let suggested = (1..)
            .map(|n| format!("{username}-patch-{n}"))
            .find(|b| g.branch_tip(b).is_none())
            .expect("some number is free");
        let is_link = match tip {
            Some(tip) => g.blob_info(tip, &path)?.is_some_and(|file| file.is_link),
            None => false,
        };
        Ok((branch, tip, path, is_link, suggested))
    })
    .await?;
    if !has_real_name(&path) {
        return Err(AppError::BadRequest(format!("The name of {path} isn't in UTF-8, so this takes git.")));
    }
    Ok(Spot {
        protected: !state.core.may_update_branch(repo.id, &branch, false, false).await?,
        branch,
        tip,
        path,
        is_link,
        suggested_branch,
    })
}

/// The `spot` of a file whose text people change.
async fn editable(state: &AppState, repo: &Repo, user: &User, rest: String) -> AppResult<Spot> {
    let s = spot(state, repo, user, rest).await?;
    if s.path.is_empty() {
        return Err(AppError::NotFound);
    }
    if s.is_link {
        return Err(AppError::BadRequest(format!("{} is a symbolic link. To change where it leads to, use git.", s.path)));
    }
    Ok(s)
}

/// The "commit changes" part of the forms.
pub(crate) struct CommitBox {
    pub branch: String,
    /// The default message, shown as the placeholder.
    pub placeholder: String,
    pub summary: String,
    pub description: String,
    /// Direct commits are refused.
    pub protected: bool,
    /// Commit to a new branch (and start a pull request).
    pub to_new_branch: bool,
    pub new_branch: String,
    /// The commit the changes are based on.
    pub base: String,
}

impl CommitBox {
    fn new(s: &Spot, placeholder: String) -> Self {
        Self {
            branch: s.branch.clone(),
            placeholder,
            summary: String::new(),
            description: String::new(),
            protected: s.protected,
            to_new_branch: s.protected,
            new_branch: s.suggested_branch.clone(),
            base: s.tip.map(|t| t.to_string()).unwrap_or_default(),
        }
    }

    /// After a failed attempt: what the person entered.
    fn keep(mut self, f: &CommitFields) -> Self {
        self.summary = f.summary.clone();
        self.description = f.description.clone();
        self.to_new_branch = f.target == "branch" || self.protected;
        if !f.new_branch.trim().is_empty() {
            self.new_branch = f.new_branch.clone();
        }
        self.base = f.base.clone();
        self
    }
}

#[derive(Deserialize, Default)]
#[serde(default)]
pub struct CommitFields {
    summary: String,
    description: String,
    base: String,
    /// `direct` or `branch`.
    target: String,
    new_branch: String,
}

impl CommitFields {
    fn edit(&self, s: &Spot, default_message: &str, files: Vec<FileWrite>) -> FileEdit {
        let summary = self.summary.trim();
        let summary = if summary.is_empty() { default_message } else { summary };
        let description = self.description.trim();
        FileEdit {
            branch: s.branch.clone(),
            base: Oid::from_str(&self.base).ok(),
            new_branch: (self.target == "branch" || s.protected).then(|| self.new_branch.trim().to_owned()),
            message: if description.is_empty() { summary.to_owned() } else { format!("{summary}\n\n{description}") },
            files,
        }
    }
}

/// Where to go after committing: the result, or starting a pull request.
fn after_commit(repo: &Repo, s: &Spot, committed: &str, page: &str) -> axum::response::Response {
    let base = format!("/{}/{}", repo.owner, repo.name);
    let url = if committed != s.branch {
        format!("{base}/compare/{}...{}", encode_path(&s.branch), encode_path(committed))
    } else {
        format!("{base}/{page}")
    };
    Redirect::to(&url).into_response()
}

fn file_name(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

/// `tree/<branch>/<dir>`, to go after the repository's URL.
fn tree_page(branch: &str, dir: &str) -> String {
    let base = format!("tree/{}", encode_path(branch));
    if dir.is_empty() { base } else { format!("{base}/{}", encode_path(dir)) }
}

/// The page of the folder `s`: an empty repository has only the one.
fn tree_url(repo: &Repo, s: &Spot) -> String {
    let base = format!("/{}/{}", repo.owner, repo.name);
    if s.tip.is_some() { format!("{base}/{}", tree_page(&s.branch, &s.path)) } else { base }
}

// ---------------------------------------------------------------------------
// Editing and creating
// ---------------------------------------------------------------------------

#[derive(Template)]
#[template(path = "repo/edit_file.html")]
struct EditFilePage {
    page: Page,
    repo: RepoView,
    /// Editing an existing file rather than creating one.
    editing: bool,
    action: String,
    cancel_url: String,
    path: String,
    text: String,
    /// The file used Windows line endings, which are kept.
    crlf: bool,
    commit: CommitBox,
    error: Option<String>,
}

pub async fn edit_form(
    State(state): State<AppState>,
    SignedIn(user): SignedIn,
    Path((owner, name, rest)): Path<(String, String, String)>,
) -> AppResult {
    let (repo, access) = writer(&state, &user, &owner, &name).await?;
    let s = editable(&state, &repo, &user, rest).await?;
    let tip = s.tip.ok_or(AppError::NotFound)?;
    let path = s.path.clone();
    // A file too large to edit isn't read to find that out.
    let found = with_git(&state, &repo, move |g| {
        let file = g.blob_info(tip, &path)?.ok_or(AppError::NotFound)?;
        if file.size > MAX_EDIT {
            return Ok(Err(format!("it's bigger than {}", human_size(MAX_EDIT))));
        }
        Ok(text_to_edit(&g.read_blob(file.id)?).map(|(text, crlf)| (text.to_owned(), crlf)).map_err(str::to_owned))
    })
    .await?;
    let (text, crlf) = found.map_err(|why| AppError::BadRequest(format!("{} can't be edited in the browser: {why}.", s.path)))?;
    let commit = CommitBox::new(&s, format!("Update {}", file_name(&s.path)));
    html(EditFilePage {
        repo: RepoView::new(&state, &repo, access, Some(&user), "code", s.default_rev()).await?,
        page: Page::new(&state, Some(user), format!("Editing {} · {}/{}", s.path, repo.owner, repo.name)),
        editing: true,
        action: format!("/{}/{}/edit/{}/{}", repo.owner, repo.name, encode_path(&s.branch), encode_path(&s.path)),
        cancel_url: format!("/{}/{}/blob/{}/{}", repo.owner, repo.name, encode_path(&s.branch), encode_path(&s.path)),
        text: if crlf { text.replace("\r\n", "\n") } else { text },
        path: s.path,
        crlf,
        commit,
        error: None,
    })
}

/// The text of a file that can be edited in the browser, and whether its lines
/// end with `\r\n`; or why it can't be, as part of a sentence.
pub(crate) fn text_to_edit(blob: &keel_git::Blob) -> Result<(&str, bool), &'static str> {
    if blob.data.len() > MAX_EDIT {
        return Err("it's too large");
    }
    if blob.binary {
        return Err("it's a binary file");
    }
    if keel_core::parse_pointer(&blob.data).is_some() {
        return Err("it's stored with Git LFS");
    }
    let text = std::str::from_utf8(&blob.data).map_err(|_| "its text isn't in UTF-8, and would be changed")?;
    let crlf = mostly_crlf(text).ok_or("its line endings would be changed")?;
    Ok((text, crlf))
}

/// Whether what's shown as `path` is called that. What isn't UTF-8 in a name
/// is shown as `\u{FFFD}`, and a file written there would be another one.
pub(crate) fn has_real_name(path: &str) -> bool {
    !path.contains('\u{FFFD}')
}

/// Whether most lines end with `\r\n`. Browsers have one kind of line ending
/// for a whole text, so in a file with both, the lines with the other kind
/// change. `None` if there's also `\r` alone, as in very old files.
fn mostly_crlf(text: &str) -> Option<bool> {
    let count = |ending: &str| text.matches(ending).count();
    let crlf = count("\r\n");
    (count("\r") == crlf).then(|| 2 * crlf > count("\n"))
}

#[derive(Deserialize)]
pub struct FileForm {
    #[serde(default)]
    path: String,
    #[serde(default)]
    text: String,
    #[serde(default)]
    crlf: Option<String>,
    #[serde(flatten)]
    commit: CommitFields,
}

impl FileForm {
    /// The text as committed: line endings as in the file before (browsers
    /// send `\r\n`).
    fn content(&self) -> Vec<u8> {
        let text = self.text.replace("\r\n", "\n");
        if self.crlf.is_some() { text.replace('\n', "\r\n").into_bytes() } else { text.into_bytes() }
    }
}

pub async fn save(
    State(state): State<AppState>,
    SignedIn(user): SignedIn,
    Path((owner, name, rest)): Path<(String, String, String)>,
    Form(f): Form<FileForm>,
) -> AppResult {
    let (repo, access) = writer(&state, &user, &owner, &name).await?;
    let s = editable(&state, &repo, &user, rest).await?;
    let new_path = if f.path.trim().is_empty() { s.path.clone() } else { f.path.trim().trim_matches('/').to_owned() };
    let renamed = new_path != s.path;
    let default_message = if renamed {
        format!("Rename {} to {}", s.path, new_path)
    } else {
        format!("Update {}", file_name(&s.path))
    };
    let file = FileWrite { path: new_path.clone(), content: Some(f.content()), from: renamed.then(|| s.path.clone()), new: false };
    let edit = f.commit.edit(&s, &default_message, vec![file]);
    match state.core.commit_file_edit(&repo, &user, edit).await {
        Ok((branch, _)) => {
            let path = keel_core::clean_path(&new_path).unwrap_or(new_path);
            Ok(after_commit(&repo, &s, &branch, &format!("blob/{}/{}", encode_path(&branch), encode_path(&path))))
        }
        Err(keel_core::Error::Invalid(msg)) => {
            let commit = CommitBox::new(&s, format!("Update {}", file_name(&s.path))).keep(&f.commit);
            html(EditFilePage {
                repo: RepoView::new(&state, &repo, access, Some(&user), "code", s.default_rev()).await?,
                page: Page::new(&state, Some(user), format!("Editing {} · {}/{}", s.path, repo.owner, repo.name)),
                editing: true,
                action: format!("/{}/{}/edit/{}/{}", repo.owner, repo.name, encode_path(&s.branch), encode_path(&s.path)),
                cancel_url: format!("/{}/{}/blob/{}/{}", repo.owner, repo.name, encode_path(&s.branch), encode_path(&s.path)),
                path: f.path,
                text: f.text,
                crlf: f.crlf.is_some(),
                commit,
                error: Some(msg),
            })
        }
        Err(e) => Err(e.into()),
    }
}

/// The folder `s.path` names (it must not be a file).
async fn folder(state: &AppState, repo: &Repo, s: &Spot) -> AppResult<()> {
    let (Some(tip), false) = (s.tip, s.path.is_empty()) else { return Ok(()) };
    let path = s.path.clone();
    let is_file = with_git(state, repo, move |g| Ok(g.blob_info(tip, &path)?.is_some())).await?;
    if is_file {
        return Err(AppError::NotFound);
    }
    Ok(())
}

pub async fn new_form(
    State(state): State<AppState>,
    SignedIn(user): SignedIn,
    Path((owner, name, rest)): Path<(String, String, String)>,
) -> AppResult {
    let (repo, access) = writer(&state, &user, &owner, &name).await?;
    let s = spot(&state, &repo, &user, rest).await?;
    folder(&state, &repo, &s).await?;
    let commit = CommitBox::new(&s, "Create new file".into());
    html(EditFilePage {
        repo: RepoView::new(&state, &repo, access, Some(&user), "code", s.default_rev()).await?,
        page: Page::new(&state, Some(user), format!("New file · {}/{}", repo.owner, repo.name)),
        editing: false,
        action: format!("/{}/{}/new/{}", repo.owner, repo.name, encode_path(&join(&s.branch, &s.path))),
        cancel_url: tree_url(&repo, &s),
        path: if s.path.is_empty() { String::new() } else { format!("{}/", s.path) },
        text: String::new(),
        crlf: false,
        commit,
        error: None,
    })
}

fn join(a: &str, b: &str) -> String {
    if b.is_empty() { a.to_owned() } else { format!("{a}/{b}") }
}

pub async fn create(
    State(state): State<AppState>,
    SignedIn(user): SignedIn,
    Path((owner, name, rest)): Path<(String, String, String)>,
    Form(f): Form<FileForm>,
) -> AppResult {
    let (repo, access) = writer(&state, &user, &owner, &name).await?;
    let s = spot(&state, &repo, &user, rest).await?;
    folder(&state, &repo, &s).await?;
    let path = f.path.trim().trim_matches('/').to_owned();
    let file = FileWrite { path: path.clone(), content: Some(f.content()), from: None, new: true };
    let edit = f.commit.edit(&s, &format!("Create {}", file_name(&path)), vec![file]);
    match state.core.commit_file_edit(&repo, &user, edit).await {
        Ok((branch, _)) => {
            let path = keel_core::clean_path(&path).unwrap_or(path);
            Ok(after_commit(&repo, &s, &branch, &format!("blob/{}/{}", encode_path(&branch), encode_path(&path))))
        }
        Err(keel_core::Error::Invalid(msg)) => {
            let commit = CommitBox::new(&s, "Create new file".into()).keep(&f.commit);
            html(EditFilePage {
                repo: RepoView::new(&state, &repo, access, Some(&user), "code", s.default_rev()).await?,
                page: Page::new(&state, Some(user), format!("New file · {}/{}", repo.owner, repo.name)),
                editing: false,
                action: format!("/{}/{}/new/{}", repo.owner, repo.name, encode_path(&join(&s.branch, &s.path))),
                cancel_url: tree_url(&repo, &s),
                path: f.path,
                text: f.text,
                crlf: false,
                commit,
                error: Some(msg),
            })
        }
        Err(e) => Err(e.into()),
    }
}

// ---------------------------------------------------------------------------
// Deleting
// ---------------------------------------------------------------------------

#[derive(Template)]
#[template(path = "repo/delete_file.html")]
struct DeleteFilePage {
    page: Page,
    repo: RepoView,
    action: String,
    cancel_url: String,
    path: String,
    commit: CommitBox,
    error: Option<String>,
}

pub async fn delete_form(
    State(state): State<AppState>,
    SignedIn(user): SignedIn,
    Path((owner, name, rest)): Path<(String, String, String)>,
) -> AppResult {
    let (repo, access) = writer(&state, &user, &owner, &name).await?;
    let s = spot(&state, &repo, &user, rest).await?;
    let (Some(tip), false) = (s.tip, s.path.is_empty()) else { return Err(AppError::NotFound) };
    let path = s.path.clone();
    if !with_git(&state, &repo, move |g| Ok(g.blob_info(tip, &path)?.is_some())).await? {
        return Err(AppError::NotFound);
    }
    delete_page(&state, user, &repo, access, &s, CommitBox::new(&s, format!("Delete {}", file_name(&s.path))), None).await
}

async fn delete_page(state: &AppState, user: User, repo: &Repo, access: Access, s: &Spot, commit: CommitBox, error: Option<String>) -> AppResult {
    html(DeleteFilePage {
        repo: RepoView::new(state, repo, access, Some(&user), "code", s.default_rev()).await?,
        page: Page::new(state, Some(user), format!("Delete {} · {}/{}", s.path, repo.owner, repo.name)),
        action: format!("/{}/{}/delete/{}/{}", repo.owner, repo.name, encode_path(&s.branch), encode_path(&s.path)),
        cancel_url: format!("/{}/{}/blob/{}/{}", repo.owner, repo.name, encode_path(&s.branch), encode_path(&s.path)),
        path: s.path.clone(),
        commit,
        error,
    })
}

pub async fn delete(
    State(state): State<AppState>,
    SignedIn(user): SignedIn,
    Path((owner, name, rest)): Path<(String, String, String)>,
    Form(f): Form<CommitFields>,
) -> AppResult {
    let (repo, access) = writer(&state, &user, &owner, &name).await?;
    let s = spot(&state, &repo, &user, rest).await?;
    if s.path.is_empty() {
        return Err(AppError::NotFound);
    }
    let default_message = format!("Delete {}", file_name(&s.path));
    let file = FileWrite { path: s.path.clone(), content: None, from: None, new: false };
    match state.core.commit_file_edit(&repo, &user, f.edit(&s, &default_message, vec![file])).await {
        Ok((branch, _)) => {
            let dir = s.path.rsplit_once('/').map_or("", |(d, _)| d);
            Ok(after_commit(&repo, &s, &branch, &tree_page(&branch, dir)))
        }
        Err(keel_core::Error::Invalid(msg)) => {
            let commit = CommitBox::new(&s, default_message).keep(&f);
            delete_page(&state, user, &repo, access, &s, commit, Some(msg)).await
        }
        Err(e) => Err(e.into()),
    }
}

// ---------------------------------------------------------------------------
// Uploading
// ---------------------------------------------------------------------------

#[derive(Template)]
#[template(path = "repo/upload.html")]
struct UploadPage {
    page: Page,
    repo: RepoView,
    action: String,
    cancel_url: String,
    dir: String,
    /// What fits, for people, and for the script.
    limits: String,
    max_files: usize,
    max_file: usize,
    max_total: usize,
    commit: CommitBox,
    error: Option<String>,
}

async fn upload_page(state: &AppState, user: User, repo: &Repo, access: Access, s: &Spot, commit: CommitBox, error: Option<String>) -> AppResult {
    html(UploadPage {
        repo: RepoView::new(state, repo, access, Some(&user), "code", s.default_rev()).await?,
        page: Page::new(state, Some(user), format!("Upload files · {}/{}", repo.owner, repo.name)),
        action: format!("/{}/{}/upload/{}", repo.owner, repo.name, encode_path(&join(&s.branch, &s.path))),
        cancel_url: tree_url(repo, s),
        dir: s.path.clone(),
        limits: format!(
            "Up to {MAX_UPLOAD_FILES} files at a time, with at most {} each and {} in all.",
            human_size(MAX_UPLOAD_FILE),
            human_size(MAX_UPLOAD)
        ),
        max_files: MAX_UPLOAD_FILES,
        max_file: MAX_UPLOAD_FILE,
        max_total: MAX_UPLOAD,
        commit,
        error,
    })
}

pub async fn upload_form(
    State(state): State<AppState>,
    SignedIn(user): SignedIn,
    Path((owner, name, rest)): Path<(String, String, String)>,
) -> AppResult {
    let (repo, access) = writer(&state, &user, &owner, &name).await?;
    let s = spot(&state, &repo, &user, rest).await?;
    folder(&state, &repo, &s).await?;
    upload_page(&state, user, &repo, access, &s, CommitBox::new(&s, "Add files via upload".into()), None).await
}

/// What an upload's form held: the commit fields and the files, or why
/// the files can't be taken.
struct Received {
    fields: CommitFields,
    files: Vec<FileWrite>,
    problem: Option<String>,
}

/// Fields that an upload's form can have, and how long those are that aren't
/// files. With more than [`MAX_UPLOAD_FILES`] files, the browser gets an
/// answer up to here.
const MAX_FORM_FIELDS: usize = 10_000;
const MAX_TEXT_FIELD_BYTES: usize = 64 * 1024;

/// Reads an upload's form: the files (for folder `dir`) and the commit
/// fields. Files are read piece by piece: once one is too big (or they're
/// more than the limit, or than the `room` the repository's `owner` has
/// left), the rest is still received, so the browser gets its answer, but
/// nothing of the upload is kept.
async fn receive(form: &mut Multipart, dir: &str, owner: &str, room: Option<u64>, progress: &Progress) -> AppResult<Received> {
    let mut received = Received { fields: CommitFields::default(), files: Vec::new(), problem: None };
    let mut total = 0;
    let mut field_count = 0usize;
    let mut file_count = 0usize;
    let bad = |e: MultipartError| AppError::BadRequest(format!("The upload failed: {e}"));
    while let Some(mut field) = arriving(progress, form.next_field(), |_| 0).await.map_err(bad)? {
        field_count += 1;
        if field_count > MAX_FORM_FIELDS {
            return Err(AppError::BadRequest("Too many form fields.".into()));
        }
        let field_name = field.name().unwrap_or_default().to_owned();
        if field_name == "files" {
            let file = field.file_name().unwrap_or_default().to_owned();
            if !file.is_empty() {
                file_count += 1;
                if file_count > MAX_UPLOAD_FILES && received.problem.is_none() {
                    received.problem = Some(format!("Upload at most {MAX_UPLOAD_FILES} files at a time."));
                }
            }
            let mut data = Vec::new();
            let mut size = 0;
            while let Some(chunk) = next_chunk(&mut field, progress).await.map_err(bad)? {
                size += chunk.len();
                total += chunk.len();
                if received.problem.is_none() {
                    if size > MAX_UPLOAD_FILE {
                        received.problem =
                            Some(format!("{file} is bigger than {}; push big files with git (and Git LFS).", human_size(MAX_UPLOAD_FILE)));
                    } else if total > MAX_UPLOAD {
                        received.problem = Some(format!("Uploads can be at most {} in all.", human_size(MAX_UPLOAD)));
                    } else if room.is_some_and(|r| total as u64 > r) {
                        received.problem = Some(format!("{owner} is out of storage on this server."));
                    }
                }
                if received.problem.is_some() {
                    data = Vec::new();
                    received.files.clear();
                } else {
                    data.extend_from_slice(&chunk);
                }
            }
            if !file.is_empty() && received.problem.is_none() {
                received.files.push(FileWrite { path: join(dir, file_name(&file)), content: Some(data), from: None, new: false });
            }
            continue;
        }
        let mut raw = Vec::new();
        while let Some(chunk) = next_chunk(&mut field, progress).await.map_err(bad)? {
            if raw.len() + chunk.len() > MAX_TEXT_FIELD_BYTES {
                return Err(AppError::BadRequest("Form field is too large.".into()));
            }
            raw.extend_from_slice(&chunk);
        }
        let value = String::from_utf8(raw).map_err(|_| AppError::BadRequest("Form field isn't valid UTF-8.".into()))?;
        let fields = &mut received.fields;
        match field_name.as_str() {
            "summary" => fields.summary = value,
            "description" => fields.description = value,
            "base" => fields.base = value,
            "target" => fields.target = value,
            "new_branch" => fields.new_branch = value,
            _ => {}
        }
    }
    Ok(received)
}

async fn next_chunk(field: &mut Field<'_>, progress: &Progress) -> Result<Option<Bytes>, MultipartError> {
    arriving(progress, field.chunk(), |chunk| chunk.as_ref().map_or(0, Bytes::len)).await
}

/// What the client sends `next`, `size` bytes of it, noted in `progress`.
async fn arriving<T, E>(progress: &Progress, next: impl Future<Output = Result<T, E>>, size: impl FnOnce(&T) -> usize) -> Result<T, E> {
    progress.awaiting(Instant::now());
    let next = next.await;
    progress.arrived(next.as_ref().map_or(0, size), false);
    next
}

pub async fn upload(
    State(state): State<AppState>,
    SignedIn(user): SignedIn,
    Path((owner, name, rest)): Path<(String, String, String)>,
    headers: HeaderMap,
    mut form: Multipart,
) -> AppResult {
    let (repo, _) = writer(&state, &user, &owner, &name).await?;
    let s = spot(&state, &repo, &user, rest).await?;
    folder(&state, &repo, &s).await?;
    // Nothing is read before it's this upload's turn.
    let mut turn = state.upload_turns.turn(Some(user.id)).await.map_err(|why| {
        AppError::Busy(match why {
            Busy::Account => "You’re uploading other files at the moment. Try again once that’s done, or push these with git.".into(),
            Busy::Server => "Others are uploading files at the moment. Try again in a minute, or push yours with git.".into(),
        })
    })?;
    // What the owner may still store: more than that isn't kept either.
    let room = state.core.storage_room(repo.owner_id, MAX_UPLOAD as u64).await?;
    let progress = turn.progress();
    let received = tokio::select! {
        received = receive(&mut form, &s.path, &repo.owner, room, &progress) => received?,
        why = turn.over(&progress) => return Err(match why {
            Stop::Slow => AppError::Busy("Your upload was slow, and others were waiting for theirs. Try again later, or push the files with git.".into()),
            _ => AppError::BadRequest("The upload took too long; push the files with git instead.".into()),
        }),
    };
    // Meanwhile the repository may have been deleted or given to someone
    // else, or the user may have lost their access.
    let user = still_signed_in(&state, &headers, &user).await?;
    let (repo, access) = writer(&state, &user, &owner, &name).await?;
    let Received { fields, files, mut problem } = received;
    if files.is_empty() && problem.is_none() {
        problem = Some("Choose one or more files to upload.".into());
    }
    let default_message = "Add files via upload";
    let result = match problem {
        Some(p) => Err(keel_core::Error::Invalid(p)),
        None => state.core.commit_file_edit(&repo, &user, fields.edit(&s, default_message, files)).await,
    };
    match result {
        Ok((branch, _)) => {
            Ok(after_commit(&repo, &s, &branch, &tree_page(&branch, &s.path)))
        }
        Err(keel_core::Error::Invalid(msg)) => {
            let commit = CommitBox::new(&s, default_message.into()).keep(&fields);
            upload_page(&state, user, &repo, access, &s, commit, Some(msg)).await
        }
        Err(e) => Err(e.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::{Site, git};

    #[test]
    fn line_endings() {
        assert_eq!(mostly_crlf("a\r\nb\r\nc"), Some(true));
        assert_eq!(mostly_crlf("a\nb\r\nc\r\n"), Some(true));
        assert_eq!(mostly_crlf("a\nb\r\n"), Some(false));
        assert_eq!((mostly_crlf(""), mostly_crlf("a\n")), (Some(false), Some(false)));
        assert_eq!((mostly_crlf("a\rb"), mostly_crlf("a\r\r\nb")), (None, None));
    }

    /// Whatever the editor opens can be saved again.
    #[tokio::test]
    async fn texts_that_are_saved() {
        let site = Site::start("saved-texts", |_| {}).await;
        let core = &site.state.core;
        let ada = site.user("ada").await;
        let repo = core.create_repo(&ada, "x", "", false).await.unwrap();
        let path = core.repo_path(&repo);
        let text = |name: &str| git(&path, &["show", &format!("main:{name}")], "");
        let mut browser = site.signed_in("ada", 0).await;
        browser.on = "/ada/x/new/main".into();
        // Forms take three times as many bytes for most characters.
        let large = "ä".repeat(MAX_EDIT / 2);
        assert_eq!(browser.post("/ada/x/new/main", &[("path", "large"), ("text", &large)]).await.to(), "/ada/x/blob/main/large");
        assert!(text("large") == large);
        browser.on = "/ada/x/edit/main/large".into();
        assert!(browser.get("/ada/x/edit/main/large").await.text.contains(&large));
        let changed = large.replace('ä', "ö");
        assert_eq!(browser.post("/ada/x/edit/main/large", &[("path", "large"), ("text", &changed)]).await.to(), "/ada/x/blob/main/large");
        assert!(text("large") == changed);
        let page = browser.post("/ada/x/wiki", &[("title", "Large"), ("text", &changed.repeat(2))]).await;
        assert_eq!(page.to(), "/ada/x/wiki/Large");

        // Lines end as most did.
        let files: [(&str, &[u8]); 2] = [("dos", b"a\r\nb\nc\r\nd\r\n"), ("unix", b"a\nb\r\nc\n")];
        let who = keel_git::Identity::new("Ada", "ada@example.com");
        let tip = git(&path, &["rev-parse", "main"], "").parse().ok();
        let changes = files.map(|(name, content)| (name, Some(content)));
        keel_git::GitRepo::open(&path).unwrap().commit_files("main", tip, &changes, "files", &who).unwrap();
        for (name, sent, saved) in [("dos", "a\r\nb\r\nc\r\nd\r\n!", "a\r\nb\r\nc\r\nd\r\n!"), ("unix", "a\r\nb\r\nc\r\n!", "a\nb\nc\n!")] {
            let edit = format!("/ada/x/edit/main/{name}");
            browser.on = edit.clone();
            let page = browser.get(&edit).await;
            let crlf = page.text.contains(r#"name="crlf" value="1""#);
            assert_eq!(crlf, name == "dos");
            let mut form = vec![("path", name), ("text", sent)];
            form.extend(crlf.then_some(("crlf", "1")));
            assert_eq!(browser.post(&edit, &form).await.status, 303);
            assert_eq!(text(name), saved, "{name}");
        }
    }

    /// The page says what fits, and so does the answer to more than that.
    #[tokio::test]
    async fn uploads_over_the_limits() {
        let site = Site::start("uploads", |_| {}).await;
        let core = &site.state.core;
        let repo = core.create_repo(&site.user("ada").await, "x", "", false).await.unwrap();
        let mut browser = site.signed_in("ada", 0).await;
        let limits = "Up to 100 files at a time, with at most 25.0 MiB each and 100.0 MiB in all.";
        let upload = "/ada/x/upload/main";
        browser.get(upload).await.has(&[limits, "data-max-files=\"100\" data-max-file=\"26214400\" data-max-total=\"104857600\""]);
        let names: Vec<String> = (0..300).map(|i| format!("f{i}")).collect();
        let files: Vec<(&str, &[u8])> = names.iter().map(|name| (name.as_str(), name.as_bytes())).collect();
        for n in [101, 300] {
            let page = browser.upload_all(upload, "files", &files[..n]).await;
            page.has(&["flash-error\">Upload at most 100 files at a time.", limits]);
        }
        assert_eq!(browser.upload_all(upload, "files", &files[..100]).await.to(), "/ada/x/tree/main");
        let there = git(&core.repo_path(&repo), &["ls-tree", "--name-only", "main"], "");
        assert_eq!(there.lines().count(), 100);
    }

    /// Nothing leads to branches that an empty repository doesn't have.
    #[tokio::test]
    async fn empty_repositories() {
        let site = Site::start("empty-repo", |_| {}).await;
        site.state.core.create_repo(&site.user("ada").await, "x", "", false).await.unwrap();
        let mut browser = site.signed_in("ada", 0).await;
        for page in ["/ada/x/new/main", "/ada/x/upload/main"] {
            let page = browser.get(page).await;
            page.has(&["href=\"/ada/x\" data-cancel>Cancel</a>", "href=\"/ada/x/commits\""]);
            assert!(!page.text.contains("/ada/x/tree/") && !page.text.contains("/ada/x/commits/"));
        }
        browser.post("/ada/x/new/main", &[("path", "a"), ("text", "a")]).await;
        browser.get("/ada/x/new/main/dir").await.has(&["href=\"/ada/x/tree/main/dir\" data-cancel>Cancel</a>", "href=\"/ada/x/commits/main\""]);
    }

    /// What can't be edited in the browser says why, and has no pencil.
    #[tokio::test]
    async fn files_for_git() {
        let site = Site::start("files-for-git", |_| {}).await;
        let core = &site.state.core;
        let repo = core.create_repo(&site.user("ada").await, "x", "", false).await.unwrap();
        let path = core.repo_path(&repo);
        let pointer = format!("version https://git-lfs.github.com/spec/v1\noid sha256:{}\nsize 5\n", "a".repeat(64));
        let large = "a\n".repeat(MAX_EDIT / 2 + 1);
        let files: [(&str, &[u8]); 6] = [
            ("text", b"gr\xc3\xbcn\n"),
            ("latin", b"gr\xfcn\n"),
            ("binary", b"a\0b"),
            ("old", b"a\rb\r"),
            ("lfs", pointer.as_bytes()),
            ("large", large.as_bytes()),
        ];
        let who = keel_git::Identity::new("Ada", "ada@example.com");
        let changes = files.map(|(name, content)| (name, Some(content)));
        keel_git::GitRepo::open(&path).unwrap().commit_files("main", None, &changes, "files", &who).unwrap();
        let mut browser = site.signed_in("ada", 0).await;
        for (name, why) in [
            ("text", ""),
            ("latin", "its text isn&#39;t in UTF-8, and would be changed"),
            ("binary", "it&#39;s a binary file"),
            ("old", "its line endings would be changed"),
            ("lfs", "it&#39;s stored with Git LFS"),
            ("large", "it&#39;s bigger than 1.0 MiB"),
        ] {
            let edit = format!("/ada/x/edit/main/{name}");
            let page = browser.get(&format!("/ada/x/blob/main/{name}")).await;
            assert_eq!(page.text.contains(&edit), why.is_empty(), "{name}");
            page.has(&[&format!("/ada/x/delete/main/{name}")]);
            let page = browser.get(&edit).await;
            assert_eq!(page.status, if why.is_empty() { 200 } else { 400 }, "{name}");
            if !why.is_empty() {
                page.has(&[&format!("{name} can&#39;t be edited in the browser: {why}.")]);
            }
        }

        // Files whose names aren't UTF-8 are there, but not to be changed.
        let blob = git(&path, &["hash-object", "-w", "--stdin"], "hello\n");
        let folder = git(&path, &["mktree"], &format!("100644 blob {blob}\t\"gr\\374n\"\n"));
        let top = git(&path, &["mktree"], &format!("040000 tree {folder}\t\"\\374ber\"\n"));
        let commit = git(&path, &["commit-tree", "-m", "names", &top], "");
        git(&path, &["update-ref", "refs/heads/main", &commit], "");
        let (dir, file) = ("%EF%BF%BDber", "%EF%BF%BDber/gr%EF%BF%BDn");
        browser.get("/ada/x").await.has(&[&format!("/ada/x/tree/main/{dir}")]);
        let page = browser.get(&format!("/ada/x/tree/main/{dir}")).await;
        page.has(&[&format!("/ada/x/blob/main/{file}")]);
        assert!(!page.text.contains("/ada/x/new/main"));
        let page = browser.get(&format!("/ada/x/blob/main/{file}")).await;
        page.has(&["hello", "names"]);
        assert!(!page.text.contains("/ada/x/edit/") && !page.text.contains("/ada/x/delete/"));
        assert_eq!(browser.get(&format!("/ada/x/raw/main/{file}")).await.text, "hello\n");
        for page in ["edit", "delete", "new"] {
            let page = browser.get(&format!("/ada/x/{page}/main/{file}")).await;
            page.has(&["The name of \u{FFFD}ber/gr\u{FFFD}n isn&#39;t in UTF-8, so this takes git."]);
            assert_eq!(page.status, 400);
        }
    }
}
