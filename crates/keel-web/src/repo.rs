//! Repository pages.

use std::collections::HashMap;
use std::sync::Arc;

use askama::Template;
use axum::Form;
use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Redirect, Response};
use keel_core::{Access, GitPipes, GitProcess, Place, Repo, RepoChange, User};
use keel_git::{BlobInfo, CommitSummary, EntryKind, GitRepo, Oid, Resolved, TreeEntry, Whose};
use serde::Deserialize;
use tokio_util::io::ReaderStream;

use crate::changes::{self, DiffView};
use crate::confirm::Confirmed;
use crate::error::{AppResult, html};
use crate::extract::{Path, Query};
use crate::invitations::{InvitationView, to_place};
use crate::kept::Source;
use crate::lastcommit;
use crate::render::{self, datetime, human_size, relative_time, time_until};
use crate::session::{SignedIn, Viewer};
use crate::texts::Renderer;
use crate::{AppError, AppState, Page};

const COMMITS_PER_PAGE: usize = 50;
/// Files and folders on a folder's page.
const ENTRIES_PER_PAGE: usize = 1_000;
/// Branches, and tags, on the page that lists them.
const REFS_PER_PAGE: usize = 100;
/// As many of them are in the menu to switch between them, on every page
/// with code, and in the lists of forms.
const REFS_IN_MENU: usize = 100;
const REFS_IN_FORM: usize = 1_000;
/// Larger files are offered as a raw download instead of being rendered.
pub(crate) const MAX_DISPLAY_BYTES: usize = 2 * 1024 * 1024;
/// And of a file with more lines only these are shown: each is a row of a
/// table, however short it is.
const MAX_LINES: usize = 50_000;
/// How long a file waits until it can be highlighted.
const HIGHLIGHT_WAIT: std::time::Duration = std::time::Duration::from_secs(3);
/// And a list of an author's or a file's commits until it can be made.
pub(crate) const HISTORY_WAIT: std::time::Duration = std::time::Duration::from_secs(15);

/// How much of a file or archive is read at a time when it's streamed.
/// The 4 KiB `ReaderStream` reads by default make a system call, and for
/// files a turn on the blocking pool, for every 4 KiB sent.
pub(crate) const STREAM_CHUNK: usize = 64 * 1024;
/// Raw files up to this size are sent from memory; larger ones are
/// streamed from git, so a download never holds the file in memory.
const MAX_BUFFERED_RAW: usize = 1024 * 1024;
/// Git LFS pointer files are smaller than this.
const MAX_POINTER_BYTES: usize = 1024;
const README_NAMES: &[&str] = &["readme.md", "readme.markdown", "readme", "readme.txt"];
/// How many files called like that, or like a license, are considered.
const SPELLINGS: usize = 10;
const IMAGE_EXTENSIONS: &[&str] = &["png", "jpg", "jpeg", "gif", "webp", "svg", "ico", "bmp", "avif"];

// ---------------------------------------------------------------------------
// Shared helpers and view models
// ---------------------------------------------------------------------------

/// Percent-encodes a repository path or ref for use in a URL, keeping `/`
/// and `:` (valid in paths; it separates a fork from its branch in compare
/// URLs).
pub(crate) fn encode_path(p: &str) -> String {
    let mut out = String::with_capacity(p.len());
    for b in p.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' | b'/' | b':' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

pub(crate) fn extension(name: &str) -> String {
    name.rsplit_once('.')
        .map(|(_, e)| e.to_ascii_lowercase())
        .unwrap_or_default()
}

/// Looks up a repository the viewer may read. Private repositories the
/// viewer can't see are reported as missing, not forbidden.
pub(crate) async fn load(state: &AppState, viewer: Option<&User>, owner: &str, name: &str) -> AppResult<(Repo, Access)> {
    let name = name.strip_suffix(".git").unwrap_or(name);
    let repo = state.core.repo(owner, name).await?.ok_or(AppError::NotFound)?;
    match state.core.access(&repo, viewer).await? {
        Access::None => Err(AppError::NotFound),
        access => Ok((repo, access)),
    }
}

/// Runs `f` against the repository on the blocking thread pool.
pub(crate) async fn with_git<T: Send + 'static>(
    state: &AppState,
    repo: &Repo,
    f: impl FnOnce(&GitRepo) -> AppResult<T> + Send + 'static,
) -> AppResult<T> {
    let path = state.core.repo_path(repo);
    tokio::task::spawn_blocking(move || f(&GitRepo::open(&path)?)).await?
}

/// The newest commit that changed `path` as of `commit`, which never
/// changes: finding it starts a `git log`, so it's kept.
fn latest_commit(st: &AppState, g: &GitRepo, commit: Oid, path: &str) -> AppResult<Option<CommitSummary>> {
    let key = (commit, path.to_owned());
    if let Some(hit) = st.latest_commits.get(&key) {
        return Ok(Some((*hit).clone()));
    }
    let found = g.log(commit, path, 0, 1)?.into_iter().next();
    if let Some(c) = &found {
        st.latest_commits.insert(key, Arc::new(c.clone()));
    }
    Ok(found)
}

/// Lists commits up to `start`: those that changed `path` (if not empty) and
/// are by the author with the address `author`. Finding few of either takes
/// git the whole history, so only some of these lists are made at once, also
/// if whoever asked for them doesn't wait.
pub(crate) async fn history(
    state: &AppState,
    source: Source<'_>,
    (start, path, author): (Oid, String, Option<String>),
    skip: usize,
    limit: usize,
) -> AppResult<Vec<CommitSummary>> {
    // Nothing is there, and git would fail.
    if path.starts_with('/') || path.split('/').any(|part| part == "..") || path.contains('\0') || author.as_ref().is_some_and(|a| a.contains('\0')) {
        return Err(AppError::NotFound);
    }
    let turn = if path.is_empty() && author.is_none() {
        None
    } else {
        let account = state.core.account_behind(source.whose).await?;
        Some(state.history_turns.turn(Some(account)).await.map_err(|_| AppError::busy())?)
    };
    with_git(state, source.repo, move |g| {
        let _turn = turn;
        Ok(match &author {
            Some(email) => g.log_by(start, &path, email, skip, limit)?,
            None => g.log(start, &path, skip, limit)?,
        })
    })
    .await
}

/// Like [`with_git`], but `repo` can also read the objects of `other` (a
/// fork, for comparing across repositories).
pub(crate) async fn with_git_pair<T: Send + 'static>(
    state: &AppState,
    repo: &Repo,
    other: &Repo,
    f: impl FnOnce(&GitRepo) -> AppResult<T> + Send + 'static,
) -> AppResult<T> {
    if repo.id == other.id {
        return with_git(state, repo, f).await;
    }
    let (path, other) = (state.core.repo_path(repo), state.core.repo_path(other));
    tokio::task::spawn_blocking(move || f(&GitRepo::open_with(&path, &other)?)).await?
}

pub(crate) struct RepoView {
    pub owner: String,
    pub name: String,
    pub description: String,
    pub is_private: bool,
    pub can_write: bool,
    /// May change settings and collaborators (also of an archived
    /// repository).
    pub can_admin: bool,
    /// When it was archived, if it is.
    pub archived: Option<String>,
    pub http_url: String,
    pub ssh_url: Option<String>,
    /// Which tab is active: code, commits, branches or settings.
    pub tab: &'static str,
    /// Branch used for tab links; empty for an empty repository.
    pub default_rev: String,
    pub open_issues: i64,
    pub open_pulls: i64,
    /// `owner/name` of the repository this was forked from.
    pub parent: Option<String>,
    pub is_template: bool,
    /// `owner/name` of the template this was generated from.
    pub template: Option<String>,
    pub fork_count: i64,
    pub watchers: i64,
    /// Whether the viewer watches it (`None` when signed out).
    pub watching: Option<bool>,
    pub stars: i64,
    /// Whether the viewer starred it (`None` when signed out).
    pub starred: Option<bool>,
    /// The viewer's id if they're a collaborator, who can leave.
    pub leave: Option<i64>,
    pub mirror: Option<MirrorView>,
    /// Published releases.
    pub releases: i64,
    pub topics: Vec<String>,
    /// Show the wiki tab (there is a wiki, or the viewer can start one).
    pub wiki_tab: bool,
    /// Open projects, and whether to show the tab (there are projects, or
    /// the viewer can start one).
    pub open_projects: i64,
    pub projects_tab: bool,
    /// An import that's running, or ended recently with problems.
    pub import: Option<ImportView>,
    /// This is the front page, which follows an import.
    pub is_front: bool,
    /// The front page's sidebar shows the description and topics, so the
    /// header leaves them out.
    pub about_in_side: bool,
}

pub(crate) struct ImportView {
    pub url: String,
    pub service: &'static str,
    pub running: bool,
    pub progress: String,
    pub error: Option<String>,
}


/// What the header says about a mirror.
pub(crate) struct MirrorView {
    pub url: String,
    /// "synced 3 hours ago", or that the first sync is pending.
    pub status: String,
    pub failed: bool,
    /// What went wrong the last time, for people with write access.
    pub error: Option<String>,
    /// How many Git LFS files it doesn't have (yet).
    pub lfs_missing: i64,
}

impl RepoView {
    pub(crate) async fn new(
        state: &AppState,
        repo: &Repo,
        access: Access,
        viewer: Option<&User>,
        tab: &'static str,
        default_rev: &str,
    ) -> AppResult<Self> {
        let cfg = &state.core.config;
        let stats = state.core.repo_header_stats(repo.id, viewer).await?;
        let parent = match repo.forked_from {
            // A parent that's private (now) stays unnamed to those who
            // can't see it.
            Some(id) => match state.core.repo_by_id(id).await? {
                Some(p) if state.core.access(&p, viewer).await? != Access::None => Some(format!("{}/{}", p.owner, p.name)),
                _ => None,
            },
            None => None,
        };
        let mirror = state.core.mirror(repo.id).await?.map(|m| MirrorView {
            status: match m.synced_at {
                Some(t) => format!("synced {}", relative_time(t)),
                None if m.last_error.is_none() => "first sync in progress".into(),
                None => "not synced yet".into(),
            },
            failed: m.failed(),
            error: m.last_error.filter(|_| access >= Access::Write),
            lfs_missing: m.lfs_missing,
            url: m.url,
        });
        let import = state.core.import(repo.id).await?.filter(|i| i.worth_showing());
        Ok(Self {
            import: import.map(|i| ImportView {
                running: i.in_progress(),
                service: i.service().name(),
                // The error is for those who can do something about it.
                error: i.error.clone().filter(|_| access >= Access::Write),
                progress: i.progress,
                url: i.url,
            }),
            releases: stats.releases,
            topics: repo.topics().map(str::to_owned).collect(),
            wiki_tab: access >= Access::Write || state.core.has_wiki(repo.id),
            open_projects: stats.open_projects,
            projects_tab: access >= Access::Write || stats.open_projects + stats.closed_projects > 0,
            mirror,
            parent,
            is_template: repo.is_template,
            template: state.core.template_of(repo, viewer).await?.map(|t| format!("{}/{}", t.owner, t.name)),
            fork_count: stats.fork_count,
            watchers: stats.watchers,
            watching: viewer.map(|_| stats.watching),
            stars: repo.stars,
            starred: viewer.map(|_| stats.starred),
            leave: viewer.map(|v| v.id).filter(|_| stats.collaborates),
            open_issues: stats.open_issues,
            open_pulls: stats.open_pulls,
            owner: repo.owner.clone(),
            name: repo.name.clone(),
            description: repo.description.clone(),
            is_private: repo.is_private,
            can_write: access >= Access::Write,
            can_admin: access == Access::Admin
                || repo.is_archived() && state.core.granted_access(repo, viewer).await? == Access::Admin,
            archived: repo.archived_at.map(crate::render::date),
            http_url: cfg.http_clone_url(&repo.owner, &repo.name),
            ssh_url: cfg.ssh_clone_url(&repo.owner, &repo.name),
            tab,
            default_rev: encode_path(default_rev),
            is_front: false,
            about_in_side: false,
        })
    }
}

pub(crate) struct CommitView {
    pub id: String,
    pub short: String,
    pub summary: String,
    pub author: String,
    pub author_email: String,
    /// The history filtered to the author's commits (set by
    /// [`link_authors`]).
    pub author_url: Option<String>,
    /// The author's account, if their address belongs to one.
    pub author_username: Option<String>,
    pub when: String,
    pub when_full: String,
    pub url: String,
    /// The status badge (HTML), if CI reported anything.
    pub status: String,
    /// Set for signed commits by [`crate::signatures::attach`].
    pub signature: Option<crate::signatures::SignatureView>,
}

/// Makes the authors of `commits` links: their name to the history at
/// `history` filtered to their commits, and their avatar to their profile
/// if their address belongs to an account.
pub(crate) async fn link_authors(state: &AppState, history: &str, commits: &mut [&mut CommitView]) -> AppResult<()> {
    let emails: Vec<String> = commits.iter().map(|c| c.author_email.to_lowercase()).collect();
    let accounts = state.core.commit_authors(&emails.iter().map(String::as_str).collect::<Vec<_>>()).await?;
    for (c, email) in commits.iter_mut().zip(&emails) {
        if c.author_email.is_empty() {
            continue;
        }
        let encoded: String = form_urlencoded::byte_serialize(c.author_email.as_bytes()).collect();
        c.author_url = Some(format!("{history}?author={encoded}"));
        c.author_username = accounts.get(email).cloned();
    }
    Ok(())
}

impl CommitView {
    /// The author's name: their account's if they have one, since a commit
    /// can say any name.
    pub(crate) fn author_name(&self) -> &str {
        self.author_username.as_deref().unwrap_or(&self.author)
    }

    /// Who committed it, if its signature shows that and it's not the
    /// author. The badge is theirs, not the author's: anyone can name
    /// anyone as that.
    pub(crate) fn other_committer(&self) -> Option<&keel_core::Committer> {
        let by = self.signature.as_ref()?.by.as_ref()?;
        // As accounts, unless there's none any more for a commit that keel
        // made: it wrote that name itself.
        let author = self.author_username.as_deref().or((!by.account).then_some(self.author.as_str()));
        (author != Some(by.name.as_str())).then_some(by)
    }

    pub(crate) fn new(base: &str, c: &CommitSummary) -> Self {
        Self {
            id: c.id.to_string(),
            short: c.short_id(),
            summary: c.summary.clone(),
            author: c.author.name.clone(),
            author_email: c.author.email.clone(),
            author_url: None,
            author_username: None,
            when: relative_time(c.author.time),
            when_full: datetime(c.author.time),
            url: format!("{base}/commit/{}", c.id),
            status: String::new(),
            signature: None,
        }
    }
}

pub(crate) struct Crumb {
    pub name: String,
    pub url: String,
}

/// Breadcrumbs for `path`, each linking to its directory.
pub(crate) fn crumbs(base: &str, rev: &str, path: &str) -> Vec<Crumb> {
    let mut out = Vec::new();
    let mut acc = String::new();
    for seg in path.split('/').filter(|s| !s.is_empty()) {
        if !acc.is_empty() {
            acc.push('/');
        }
        acc.push_str(seg);
        out.push(Crumb {
            name: seg.to_owned(),
            url: format!("{base}/tree/{}/{}", encode_path(rev), encode_path(&acc)),
        });
    }
    out
}

pub(crate) struct RefLink {
    pub name: String,
    pub url: String,
}

/// Branches and tags for the revision switcher, linking to
/// `{base}/{mode}/<ref>`: the newest ones, if there are many.
pub(crate) struct RefNames {
    pub branches: Vec<RefLink>,
    pub tags: Vec<RefLink>,
    /// How many there are.
    pub branch_count: usize,
    pub tag_count: usize,
    /// Whether what's shown is a branch, rather than a tag or a commit.
    pub on_branch: bool,
}

impl RefNames {
    /// For a page that shows `rev`.
    pub(crate) fn load(state: &AppState, g: &GitRepo, base: &str, mode: &str, rev: &str) -> AppResult<Self> {
        let names = ref_names(state, g)?;
        let link = |name: &String| RefLink {
            url: format!("{base}/{mode}/{}", encode_path(name)),
            name: name.clone(),
        };
        let default = g.default_branch()?.unwrap_or_default();
        Ok(Self {
            branches: some_of(&names.branches, REFS_IN_MENU, &[&default, rev]).into_iter().map(link).collect(),
            tags: some_of(&names.tags, REFS_IN_MENU, &[rev]).into_iter().map(link).collect(),
            branch_count: names.branches.len(),
            tag_count: names.tags.len(),
            on_branch: names.branches.iter().any(|b| b == rev),
        })
    }
}

/// The first `max` of `names`, after those of `also` that would be missing.
fn some_of<'a>(names: &'a [String], max: usize, also: &[&str]) -> Vec<&'a String> {
    let (first, rest) = names.split_at(max.min(names.len()));
    rest.iter().filter(|name| also.contains(&name.as_str())).chain(first).collect()
}

/// The branches or tags `names` for a form to choose from: the newest ones,
/// if there are many, and what's `chosen`.
pub(crate) fn choices(names: &[String], chosen: &str) -> Vec<String> {
    some_of(names, REFS_IN_FORM, &[chosen]).into_iter().cloned().collect()
}

/// The repository's branch and tag names, newest commit first.
///
/// Ordering them reads the commit of every ref, 15 ms for a repository
/// with a thousand tags, and most pages want the list (for the switcher).
/// So it's kept, under what tells whether any of them changed: finding that
/// out takes a fraction of a millisecond, however many there are. Nothing
/// needs to say that refs changed.
pub(crate) fn ref_names(state: &AppState, g: &GitRepo) -> AppResult<Arc<keel_git::RefNames>> {
    let version = g.refs_version()?;
    let mut listed = false;
    // Everyone who asks meanwhile waits for the same list.
    let names = state.ref_names.try_get_with(version, || {
        listed = true;
        g.ref_names().map(Arc::new)
    });
    let names = names.map_err(|e| AppError::Internal(anyhow::anyhow!("listing branches and tags: {e}")))?;
    // They may have changed meanwhile, and the list with them.
    if listed && g.refs_version()? != version {
        state.ref_names.invalidate(&version);
    }
    Ok(names)
}

/// How many commits of pull requests are looked through, and how long that
/// may take: a page waits for it, once whenever a branch, tag or pull request
/// changed.
const MAX_PULL_COMMITS: usize = 100_000;
const PULL_COMMITS_WAIT: std::time::Duration = std::time::Duration::from_secs(3);

/// The pull request that `commit` comes from, if it isn't on any branch or
/// tag. Anyone can open one, and then its commits and files have addresses
/// in the repository it's for, as if they were the project's own.
pub(crate) fn only_in_pull(state: &AppState, g: &GitRepo, commit: Oid) -> AppResult<Option<i64>> {
    // Everyone who asks meanwhile waits for the same list.
    let found = state.pull_commits.get_with(g.pulls_version()?, || {
        let found = g.only_in_pulls(MAX_PULL_COMMITS, PULL_COMMITS_WAIT);
        Arc::new(found.unwrap_or_else(|e| {
            tracing::warn!("listing the commits of pull requests: {e}");
            HashMap::new()
        }))
    });
    Ok(found.get(&commit).copied())
}

// ---------------------------------------------------------------------------
// Tree (and repository home)
// ---------------------------------------------------------------------------

pub(crate) struct EntryView {
    pub name: String,
    /// The name, URL-encoded.
    pub name_url: String,
    /// `tree` or `blob`: what its page is.
    pub mode: &'static str,
    pub kind: &'static str,
    pub submodule: Option<SubmoduleView>,
    pub last: Option<CommitView>,
}

/// Another repository's commit that's an entry of a folder.
pub(crate) struct SubmoduleView {
    /// The start of the commit's id.
    pub commit: String,
    /// The repository's address, as `.gitmodules` has it.
    pub address: String,
    pub url: Option<String>,
}

/// The addresses of the submodules in `commit` by their paths.
fn submodules_of(state: &AppState, g: &GitRepo, commit: Oid) -> AppResult<Arc<HashMap<String, String>>> {
    let Some(file) = g.submodules_file(commit)? else { return Ok(Arc::default()) };
    if let Some(known) = state.submodules.get(&file) {
        return Ok(known);
    }
    match g.submodule_addresses(file) {
        Ok(found) => {
            let found = Arc::new(found);
            state.submodules.insert(file, found.clone());
            Ok(found)
        }
        // The rest of the page is still worth showing.
        Err(keel_git::Error::Other(why)) => {
            tracing::warn!("reading where the submodules of commit {commit} are: {why}");
            Ok(Arc::default())
        }
        Err(e) => Err(e.into()),
    }
}

/// The page of the submodule's `commit`, if `address` is a repository's
/// here, or the address itself, if browsers can open it.
fn submodule_url(config: &keel_core::Config, repo: &Repo, address: &str, commit: Oid) -> Option<String> {
    let address = address.trim_end_matches('/');
    let mut names: Vec<&str> = address.split(['/', ':']).collect();
    // Beside this one.
    let relative = address.starts_with("./") || address.starts_with("../");
    if relative {
        names = vec![&repo.owner, &repo.name];
        for name in address.split('/') {
            match name {
                "." => {}
                ".." => {
                    names.pop()?;
                }
                name => names.push(name),
            }
        }
        if names.len() != 2 {
            return None;
        }
    }
    if let [.., owner, name] = names[..]
        && let name = name.strip_suffix(".git").unwrap_or(name)
        // (`//example.com` would be another site.)
        && !owner.is_empty()
        && !name.is_empty()
    {
        let same = |clone_url: String| clone_url.strip_suffix(".git") == Some(address.strip_suffix(".git").unwrap_or(address));
        if relative || same(config.http_clone_url(owner, name)) || config.ssh_clone_url(owner, name).is_some_and(same) {
            return Some(format!("/{}/{}/tree/{commit}", encode_path(owner), encode_path(name)));
        }
    }
    // (Not with a password in it.)
    let for_browsers = (address.starts_with("https://") || address.starts_with("http://")) && !address.contains('@');
    for_browsers.then(|| address.to_owned())
}

#[derive(Template)]
#[template(path = "repo/tree.html")]
struct TreePage {
    page: Page,
    repo: RepoView,
    rev: String,
    rev_url: String,
    path: String,
    crumbs: Vec<Crumb>,
    entries: Vec<EntryView>,
    /// What comes before their names in links: revision and path. (They
    /// don't each have it, since it can be long.)
    dir_url: String,
    /// Which of the entries these are, if there are more of them.
    part: Option<String>,
    previous_url: Option<String>,
    next_url: Option<String>,
    latest: Option<CommitView>,
    history_url: String,
    /// Set when last commits are loaded asynchronously.
    last_commits_url: Option<String>,
    readme_name: String,
    readme: Option<Arc<str>>,
    refs: RefNames,
    /// Where to add files here, for people who can.
    new_file_url: Option<String>,
    upload_url: Option<String>,
    /// On the front page (the top of the tree).
    side: Option<crate::repo_side::RepoSide>,
    /// In a folder: the file tree beside it (HTML), as beside files.
    tree: String,
    only_in_pull: Option<i64>,
}

#[derive(Template)]
#[template(path = "repo/empty.html")]
struct EmptyPage {
    page: Page,
    repo: RepoView,
    /// The branch the first commit goes to.
    head: String,
}

async fn empty_page(state: &AppState, repo: &Repo, access: Access, viewer: Option<User>, tab: &'static str) -> AppResult {
    let head = with_git(state, repo, |g| Ok(g.head_branch().unwrap_or_else(|| "main".into()))).await?;
    let mut view = RepoView::new(state, repo, access, viewer.as_ref(), tab, "").await?;
    view.is_front = tab == "code";
    html(EmptyPage {
        repo: view,
        page: Page::new(state, viewer, format!("{}/{}", repo.owner, repo.name)),
        head: encode_path(&head),
    })
}

// Built once per request and immediately consumed; boxing buys nothing.
#[allow(clippy::large_enum_variant)]
enum TreeData {
    Empty,
    File(Resolved),
    Dir {
        resolved: Resolved,
        default_branch: String,
        /// Those on the page, and how many there are.
        entries: Vec<TreeEntry>,
        total: usize,
        latest: Option<CommitSummary>,
        /// The addresses of the submodules here, by their paths.
        submodules: Arc<HashMap<String, String>>,
        /// Its name, its path (which is another one, if it's a link) and
        /// its text.
        readme: Option<(String, String, String)>,
        refs: RefNames,
        /// At the top of the tree: which licenses there are, and their files.
        licenses: Vec<(Option<&'static str>, String)>,
        tree: String,
        only_in_pull: Option<i64>,
    },
}

#[derive(Deserialize)]
pub struct TreeQuery {
    page: Option<usize>,
}

pub async fn home(
    State(state): State<AppState>,
    Viewer(viewer): Viewer,
    Path((owner, name)): Path<(String, String)>,
    Query(q): Query<TreeQuery>,
) -> AppResult {
    let (repo, access) = load(&state, viewer.as_ref(), &owner, &name).await?;
    if repo.owner != owner || repo.name != name {
        return Ok(Redirect::permanent(&format!("/{}/{}", repo.owner, repo.name)).into_response());
    }
    render_tree(state, viewer, repo, access, None, q.page).await
}

pub async fn tree(
    State(state): State<AppState>,
    Viewer(viewer): Viewer,
    Path((owner, name, rest)): Path<(String, String, String)>,
    Query(q): Query<TreeQuery>,
) -> AppResult {
    let (repo, access) = load(&state, viewer.as_ref(), &owner, &name).await?;
    render_tree(state, viewer, repo, access, Some(rest), q.page).await
}

async fn render_tree(
    state: AppState,
    viewer: Option<User>,
    repo: Repo,
    access: Access,
    rest: Option<String>,
    page_no: Option<usize>,
) -> AppResult {
    let base = format!("/{}/{}", repo.owner, repo.name);
    let st = state.clone();
    let link_base = base.clone();
    let page_no = page_no.unwrap_or(1).max(1);
    let skipped = (page_no - 1).saturating_mul(ENTRIES_PER_PAGE);
    let data = with_git(&state, &repo, move |g| {
        let default_branch = g.default_branch()?;
        let resolved = match (rest, &default_branch) {
            (Some(rest), _) => g.resolve_rev_path(&rest).ok_or(AppError::NotFound)?,
            (None, None) => return Ok(TreeData::Empty),
            (None, Some(branch)) => Resolved {
                rev: branch.clone(),
                commit: g.resolve_rev(branch).ok_or(AppError::NotFound)?,
                path: String::new(),
            },
        };
        let Some((entries, total)) = g.list(resolved.commit, &resolved.path, skipped, ENTRIES_PER_PAGE)? else {
            return Ok(TreeData::File(resolved));
        };
        if page_no > 1 && entries.is_empty() {
            return Err(AppError::NotFound);
        }

        let latest = latest_commit(&st, g, resolved.commit, &resolved.path)?;

        let submodules = match entries.iter().any(|e| e.kind == EntryKind::Submodule) {
            true => submodules_of(&st, g, resolved.commit)?,
            false => Arc::default(),
        };

        // They can be on another page. (Links have the path of what they
        // lead to instead of their own.)
        let find = |wanted: fn(&str) -> bool| -> AppResult<Vec<(String, String)>> {
            let found = g.find_entries(resolved.commit, &resolved.path, SPELLINGS, |name, kind| {
                matches!(kind, EntryKind::File | EntryKind::Executable | EntryKind::Symlink) && wanted(name)
            })?;
            let mut files = Vec::new();
            for file in found {
                let path = join(&resolved.path, &file.name);
                let path = if file.kind == EntryKind::Symlink { g.link_target(resolved.commit, &path)? } else { Some(path) };
                files.extend(path.map(|path| (file.name, path)));
            }
            Ok(files)
        };
        let text = |path: &str, max: usize| -> AppResult<Option<String>> {
            Ok(g.blob(resolved.commit, path, max)?.filter(|b| !b.binary).map(|b| text_of(b.data)))
        };
        let readme = match find(|name| README_NAMES.contains(&name.to_ascii_lowercase().as_str()))?.into_iter().next() {
            Some((name, path)) => text(&path, MAX_DISPLAY_BYTES)?.map(|text| (name, path, text)),
            None => None,
        };
        let mut licenses = Vec::new();
        if resolved.path.is_empty() {
            for (name, path) in find(crate::repo_side::is_license_file)? {
                licenses.push((name, text(&path, 256 * 1024)?.unwrap_or_default()));
            }
        }

        let tree = if resolved.path.is_empty() {
            String::new()
        } else {
            crate::file_view::tree_html(g, &link_base, &resolved.rev, resolved.commit, &format!("{}/", resolved.path))?
        };
        Ok(TreeData::Dir {
            only_in_pull: if resolved.by_id() { only_in_pull(&st, g, resolved.commit)? } else { None },
            tree,
            licenses: crate::repo_side::licenses(licenses),
            refs: RefNames::load(&st, g, &link_base, "tree", &resolved.rev)?,
            default_branch: default_branch.unwrap_or_default(),
            resolved,
            entries,
            total,
            latest,
            submodules,
            readme,
        })
    })
    .await?;

    match data {
        TreeData::Empty => empty_page(&state, &repo, access, viewer, "code").await,
        TreeData::File(r) => Ok(Redirect::to(&format!(
            "{base}/blob/{}/{}",
            encode_path(&r.rev),
            encode_path(&r.path)
        ))
        .into_response()),
        TreeData::Dir { resolved, default_branch, entries, total, latest, submodules, readme, refs, licenses, tree, only_in_pull } => {
            // Old commits are what crawlers look at.
            let (last, more) = lastcommit::for_page(&state, &repo, resolved.commit, &resolved.path, !resolved.by_id()).await;
            let rev_url = encode_path(&resolved.rev);
            let shown = skipped + entries.len();
            let dir_url = join(&rev_url, &encode_path(&resolved.path));
            let page_url = |page: usize| match page {
                1 => format!("{base}/tree/{}", dir_url.trim_end_matches('/')),
                _ => format!("{base}/tree/{}?page={page}", dir_url.trim_end_matches('/')),
            };
            let (previous_url, next_url) = ((page_no > 1).then(|| page_url(page_no - 1)), (shown < total).then(|| page_url(page_no + 1)));
            let entries = entries
                .into_iter()
                .map(|e| {
                    let (kind, mode) = match e.kind {
                        EntryKind::Dir => ("dir", "tree"),
                        EntryKind::Submodule => ("submodule", "tree"),
                        EntryKind::Symlink => ("symlink", "blob"),
                        EntryKind::Executable => ("exec", "blob"),
                        EntryKind::File => ("file", "blob"),
                    };
                    let submodule = (e.kind == EntryKind::Submodule).then(|| {
                        let address = submodules.get(&join(&resolved.path, &e.name)).cloned().unwrap_or_default();
                        SubmoduleView { commit: e.id.to_string()[..10].to_owned(), url: submodule_url(&state.core.config, &repo, &address, e.id), address }
                    });
                    EntryView {
                        name_url: encode_path(&e.name),
                        mode,
                        kind,
                        submodule,
                        last: last.as_ref().and_then(|l| l.by_name.get(&e.name)).map(|c| CommitView::new(&base, c)),
                        name: e.name,
                    }
                })
                .collect();
            let title = if resolved.path.is_empty() {
                format!("{}/{}", repo.owner, repo.name)
            } else {
                format!("{} at {} · {}/{}", resolved.path, resolved.rev, repo.owner, repo.name)
            };
            let (readme_name, readme) = match readme {
                Some((name, path, text)) => {
                    let (blob, raw) = (format!("{base}/blob/{rev_url}"), format!("{base}/raw/{rev_url}"));
                    let (dir, file) = path.rsplit_once('/').unwrap_or(("", &path));
                    let html = Renderer::file(file, blob, raw, dir).one(&state, text).await?;
                    (name, Some(html))
                }
                None => (String::new(), None),
            };
            let mut latest = latest.as_ref().map(|c| CommitView::new(&base, c));
            let history = format!("{base}/commits/{rev_url}/{}", encode_path(&resolved.path));
            if let Some(c) = latest.as_mut() {
                crate::statuses::attach(&state, &repo, &mut [&mut *c]).await?;
                crate::signatures::attach(&state, &repo, &mut [&mut *c]).await?;
                link_authors(&state, history.trim_end_matches('/'), &mut [c]).await?;
            }
            let mut view = RepoView::new(&state, &repo, access, viewer.as_ref(), "code", &default_branch).await?;
            let side = if resolved.path.is_empty() {
                (view.is_front, view.about_in_side) = (true, true);
                let has_readme = readme.is_some();
                Some(crate::repo_side::load(&state, &repo, &view, &resolved.rev, resolved.commit, has_readme, licenses).await?)
            } else {
                None
            };
            let here = (view.can_write && view.mirror.is_none() && refs.on_branch && crate::edit::is_changeable(&resolved.path))
                .then(|| format!("{rev_url}{}", if resolved.path.is_empty() { String::new() } else { format!("/{}", encode_path(&resolved.path)) }));
            html(TreePage {
                side,
                tree,
                only_in_pull,
                dir_url: dir_url.trim_end_matches('/').to_owned(),
                part: (previous_url.is_some() || next_url.is_some()).then(|| format!("{}–{shown} of {total}", skipped + 1)),
                previous_url,
                next_url,
                new_file_url: here.as_ref().map(|h| format!("{base}/new/{h}")),
                upload_url: here.map(|h| format!("{base}/upload/{h}")),
                repo: view,
                page: Page::new(&state, viewer, title),
                crumbs: crumbs(&base, &resolved.rev, &resolved.path),
                history_url: format!("{base}/commits/{rev_url}/{}", encode_path(&resolved.path)),
                // A full commit id keeps the URL stable (and cacheable) even
                // if the branch moves while the page is open.
                last_commits_url: more.then(|| {
                    format!("{base}/last-commits/{}/{}", resolved.commit, encode_path(&resolved.path))
                }),
                latest,
                rev: resolved.rev,
                rev_url,
                path: resolved.path,
                entries,
                readme_name,
                readme,
                refs,
            })
        }
    }
}

#[derive(serde::Serialize)]
struct LastCommitJson {
    summary: String,
    url: String,
    when: String,
    when_full: String,
}

/// JSON map of entry name to its last commit, for tree pages that were
/// rendered before all of them were known.
pub async fn last_commits_json(
    State(state): State<AppState>,
    Viewer(viewer): Viewer,
    Path((owner, name, rest)): Path<(String, String, String)>,
) -> AppResult {
    let (repo, _) = load(&state, viewer.as_ref(), &owner, &name).await?;
    let base = format!("/{}/{}", repo.owner, repo.name);
    let r = with_git(&state, &repo, move |g| {
        let r = g.resolve_rev_path(&rest).ok_or(AppError::NotFound)?;
        if !r.path.is_empty() && !g.is_dir(r.commit, &r.path)? {
            return Err(AppError::NotFound);
        }
        Ok(r)
    })
    .await?;
    let found = lastcommit::all(&state, &repo, r.commit, &r.path).await?;
    let json: HashMap<&str, LastCommitJson> = found
        .by_name
        .iter()
        .map(|(name, c)| {
            let v = CommitView::new(&base, c);
            (
                name.as_str(),
                LastCommitJson { summary: v.summary, url: v.url, when: v.when, when_full: v.when_full },
            )
        })
        .collect();
    let cache = if repo.is_private { "private, max-age=300" } else { "public, max-age=300" };
    let mut res = crate::send::json(&json)?;
    res.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static(cache));
    Ok(res)
}

/// The path of `name` in the folder `dir`, which is empty for the topmost.
pub(crate) fn join(dir: &str, name: &str) -> String {
    if dir.is_empty() {
        name.to_owned()
    } else {
        format!("{dir}/{name}")
    }
}

/// A file's text; bytes that aren't UTF-8 are shown as `�`.
fn text_of(data: Vec<u8>) -> String {
    String::from_utf8(data).unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned())
}

// ---------------------------------------------------------------------------
// Blob and raw
// ---------------------------------------------------------------------------

pub(crate) enum BlobContent {
    Lines(Arc<Vec<String>>),
    Rendered(Arc<str>),
    Image,
    Binary,
    TooLarge,
    /// A Git LFS pointer: the file's size, and whether it was uploaded.
    Lfs { size: String, stored: bool },
    /// A symbolic link: the path in it, and the page of what it leads to.
    Link { to: String, url: Option<String> },
}

#[derive(Template)]
#[template(path = "repo/blob.html")]
struct BlobPage {
    page: Page,
    repo: RepoView,
    rev: String,
    rev_url: String,
    path: String,
    crumbs: Vec<Crumb>,
    content: BlobContent,
    /// All lines of the file, if not all are shown.
    cut: Option<usize>,
    raw_url: String,
    history_url: String,
    latest: Option<CommitView>,
    refs: RefNames,
    /// The bar above the content: views, raw, copy, download, edit, delete.
    bar: crate::file_view::FileBar,
    /// The file tree beside it (HTML).
    tree: String,
    only_in_pull: Option<i64>,
}

#[derive(Deserialize)]
pub struct BlobQuery {
    plain: Option<String>,
}

pub async fn blob(
    State(state): State<AppState>,
    Viewer(viewer): Viewer,
    Path((owner, name, rest)): Path<(String, String, String)>,
    Query(q): Query<BlobQuery>,
) -> AppResult {
    let (repo, access) = load(&state, viewer.as_ref(), &owner, &name).await?;
    let base = format!("/{}/{}", repo.owner, repo.name);
    let plain = q.plain.is_some_and(|p| p != "0");
    let st = state.clone();
    let link_base = base.clone();

    let result = with_git(&state, &repo, move |g| {
        let r = g.resolve_rev_path(&rest).ok_or(AppError::NotFound)?;
        if r.path.is_empty() || g.is_dir(r.commit, &r.path)? {
            return Ok(Err(r));
        }
        let file = g.blob_info(r.commit, &r.path)?.ok_or(AppError::NotFound)?;
        let filename = r.path.rsplit('/').next().unwrap_or_default().to_owned();
        let ext = extension(&filename);
        let is_markdown = matches!(ext.as_str(), "md" | "markdown");
        let size = file.size;
        // Only what can be shown is read: a file can be gigabytes.
        let blob = if size <= MAX_DISPLAY_BYTES { Some(g.read_blob(file.id)?) } else { None };

        let lfs = blob.as_ref().filter(|_| !file.is_link).and_then(|b| keel_core::parse_pointer(&b.data));
        let content = if file.is_link {
            let to = blob.as_ref().map(|b| String::from_utf8_lossy(&b.data).into_owned()).unwrap_or_default();
            let url = g.link_target(r.commit, &r.path)?.map(|path| format!("{link_base}/blob/{}", encode_path(&join(&r.rev, &path))));
            BlobContent::Link { to, url }
        } else if let Some((_, size)) = &lfs {
            // Whether it's stored is checked below.
            BlobContent::Lfs { size: human_size(*size as usize), stored: false }
        } else if IMAGE_EXTENSIONS.contains(&ext.as_str()) {
            BlobContent::Image
        } else {
            match &blob {
                None => BlobContent::TooLarge,
                Some(blob) if blob.binary => BlobContent::Binary,
                // What these show is filled in below.
                Some(_) if is_markdown && !plain => BlobContent::Rendered(Arc::default()),
                Some(_) => BlobContent::Lines(Arc::default()),
            }
        };
        let line_count = match &blob {
            Some(blob) => count_lines(&blob.data),
            // Not read, so not counted.
            None => 0,
        };
        let latest = latest_commit(&st, g, r.commit, &r.path)?;
        let image = IMAGE_EXTENSIONS.contains(&ext.as_str());
        let tree = crate::file_view::tree_html(g, &link_base, &r.rev, r.commit, &r.path)?;
        let refs = RefNames::load(&st, g, &link_base, "tree", &r.rev)?;
        let only_in_pull = if r.by_id() { only_in_pull(&st, g, r.commit)? } else { None };
        let edits = blob.as_ref().is_some_and(|blob| crate::edit::text_to_edit(blob).is_ok());
        let default_branch = g.default_branch()?.unwrap_or_default();
        Ok(Ok((r, filename, blob, default_branch, size, line_count, content, is_markdown, latest, refs, lfs, image, tree, only_in_pull, edits)))
    })
    .await?;

    let (r, filename, blob, default_branch, size, line_count, mut content, is_markdown, latest, refs, lfs, image, tree, only_in_pull, edits) = match result {
        Ok(v) => v,
        Err(r) => {
            return Ok(Redirect::to(&format!("{base}/tree/{}/{}", encode_path(&r.rev), encode_path(&r.path)))
                .into_response());
        }
    };
    let (rev_url, path_url) = (encode_path(&r.rev), encode_path(&r.path));
    let mut cut = None;
    if let Some(blob) = blob {
        match &mut content {
            BlobContent::Lines(lines) => {
                *lines = highlighted(&state, blob.id, blob.data, filename, MAX_LINES).await?;
                cut = (line_count > lines.len()).then_some(line_count);
            }
            BlobContent::Rendered(html) => {
                let (blob_base, raw_base) = (format!("{base}/blob/{rev_url}"), format!("{base}/raw/{rev_url}"));
                let dir = r.path.rsplit_once('/').map_or("", |(dir, _)| dir);
                *html = Renderer::file(&filename, blob_base, raw_base, dir).one(&state, text_of(blob.data)).await?;
            }
            _ => {}
        }
    }
    // For LFS files, the size of the file rather than of its pointer.
    let shown_size = match &lfs {
        Some((_, s)) => human_size(*s as usize),
        None => human_size(size),
    };
    let line_count = if lfs.is_some() { 0 } else { line_count };
    if let Some((oid, _)) = lfs
        && state.core.lfs_object(repo.id, &oid).await?.is_some()
    {
        content = match content {
            _ if image => BlobContent::Image,
            BlobContent::Lfs { size, .. } => BlobContent::Lfs { size, stored: true },
            other => other,
        };
    }
    let locked_by = state.core.lfs_locks(repo.id, Some(&r.path), None, 0, 1).await?.into_iter().next().map(|l| l.owner);
    let view = RepoView::new(&state, &repo, access, viewer.as_ref(), "code", &default_branch).await?;
    let changeable = view.can_write && view.mirror.is_none() && refs.on_branch && crate::edit::is_changeable(&r.path);
    let editable = changeable && edits && matches!(content, BlobContent::Lines(_) | BlobContent::Rendered(_));
    let mut latest = latest.as_ref().map(|c| CommitView::new(&base, c));
    if let Some(c) = latest.as_mut() {
        link_authors(&state, &format!("{base}/commits/{rev_url}/{path_url}"), &mut [c]).await?;
    }
    let text = matches!(content, BlobContent::Lines(_) | BlobContent::Rendered(_));
    let mode = if is_markdown && !plain && text { "preview" } else { "code" };
    let mut bar = crate::file_view::FileBar::new(&base, &rev_url, &r.path, mode, is_markdown && text, text);
    // Only text has lines to count; an image (an SVG too) or a binary file has none.
    bar.meta = match line_count {
        n if n == 0 || !text => shown_size.clone(),
        1 => format!("1 line · {shown_size}"),
        n => format!("{n} lines · {shown_size}"),
    };
    bar.edit_url = editable.then(|| format!("{base}/edit/{rev_url}/{path_url}"));
    bar.delete_url = changeable.then(|| format!("{base}/delete/{rev_url}/{path_url}"));
    bar.locked_by = locked_by;
    html(BlobPage {
        bar,
        tree,
        only_in_pull,
        repo: view,
        page: Page::new(&state, viewer, format!("{} at {} · {}/{}", r.path, r.rev, repo.owner, repo.name)),
        crumbs: crumbs(&base, &r.rev, &r.path),
        content,
        cut,
        raw_url: format!("{base}/raw/{rev_url}/{path_url}"),
        history_url: format!("{base}/commits/{rev_url}/{path_url}"),
        latest,
        rev: r.rev,
        rev_url,
        path: r.path,
        refs,
    })
}

/// The first `max` lines of a text file as highlighted HTML, cached by blob.
/// Only a few files are highlighted at a time: one that waits too long for
/// its turn is shown without colours.
pub(crate) async fn highlighted(state: &AppState, blob_id: Oid, data: Vec<u8>, filename: String, max: usize) -> AppResult<Arc<Vec<String>>> {
    // Pages differ in how many lines they show, but hardly any file has more.
    let cut = (count_lines(&data) > max).then_some(max);
    let key = (blob_id, filename, cut);
    if let Some(hit) = state.highlighted.get(&key) {
        return Ok(hit);
    }
    let turn = tokio::time::timeout(HIGHLIGHT_WAIT, state.highlight_slots.clone().acquire_owned()).await;
    let st = state.clone();
    let lines = tokio::task::spawn_blocking(move || {
        let text = String::from_utf8_lossy(&data);
        let text = first_lines(&text, max);
        let Ok(_turn) = turn else {
            return Arc::new(render::plain_lines(text));
        };
        // Another page may have had it highlighted meanwhile.
        if let Some(hit) = st.highlighted.get(&key) {
            return hit;
        }
        let lines = Arc::new(render::highlight_lines(&key.1, text));
        st.highlighted.insert(key, lines.clone());
        lines
    })
    .await?;
    Ok(lines)
}

/// How many lines a text has, with one at the end that isn't finished.
pub(crate) fn count_lines(data: &[u8]) -> usize {
    data.iter().filter(|&&b| b == b'\n').count() + usize::from(data.last().is_some_and(|&b| b != b'\n'))
}

/// The first `max` lines of `text`.
fn first_lines(text: &str, max: usize) -> &str {
    match text.match_indices('\n').nth(max.saturating_sub(1)) {
        Some((end, _)) => &text[..=end],
        None => text,
    }
}

#[derive(Deserialize)]
pub struct RawQuery {
    /// Save the file rather than show it.
    download: Option<String>,
}

/// `attachment` with the file's name, for `?download=1` (RFC 6266; the
/// UTF-8 form for names that aren't plain ASCII).
fn attachment(path: &str) -> HeaderValue {
    let name = path.rsplit('/').next().unwrap_or("download");
    let ascii: String = name.chars().map(|c| if c.is_ascii_graphic() && c != '"' && c != '\\' { c } else { '_' }).collect();
    let encoded: String = name
        .bytes()
        .map(|b| if b.is_ascii_alphanumeric() || b"-._~".contains(&b) { (b as char).to_string() } else { format!("%{b:02X}") })
        .collect();
    HeaderValue::from_str(&format!("attachment; filename=\"{ascii}\"; filename*=UTF-8''{encoded}")).expect("ASCII")
}

pub async fn raw(
    State(state): State<AppState>,
    Viewer(viewer): Viewer,
    Path((owner, name, rest)): Path<(String, String, String)>,
    Query(q): Query<RawQuery>,
    headers: HeaderMap,
) -> AppResult {
    let download = q.download.is_some_and(|d| d != "0");
    let (repo, _) = load(&state, viewer.as_ref(), &owner, &name).await?;
    // Which file and how large, not its content yet: a request that only
    // asks whether it changed is answered without it, and a large file is
    // streamed rather than read.
    let (r, file, pointer) = with_git(&state, &repo, move |g| {
        let r = g.resolve_rev_path(&rest).ok_or(AppError::NotFound)?;
        let file = g.blob_info(r.commit, &r.path)?.ok_or(AppError::NotFound)?;
        let pointer = if file.size <= MAX_POINTER_BYTES { keel_core::parse_pointer(&g.read_blob(file.id)?.data) } else { None };
        Ok((r, file, pointer))
    })
    .await?;

    // Git LFS: the file itself rather than its pointer, if it's stored.
    if let Some((oid, _)) = pointer
        && let Some(db_size) = state.core.lfs_object(repo.id, &oid).await?
    {
        let content_type = match extension(&r.path).as_str() {
            "png" => "image/png",
            "jpg" | "jpeg" => "image/jpeg",
            "gif" => "image/gif",
            "webp" => "image/webp",
            "pdf" => "application/pdf",
            _ => "application/octet-stream",
        };
        let mut res = crate::stored::send(crate::lfs::object(&state, &repo, &oid, db_size, content_type), &headers).await?;
        if download {
            res.headers_mut().insert(header::CONTENT_DISPOSITION, attachment(&r.path));
        }
        return Ok(res);
    }
    let etag = format!("\"{}\"", file.id);
    let cache = match (repo.is_private, r.rev == r.commit.to_string()) {
        // A full commit hash pins the content forever.
        (false, true) => "public, max-age=31536000, immutable",
        (false, false) => "public, no-cache",
        (true, _) => "private, no-cache",
    };
    let mut res = if headers
        .get(header::IF_NONE_MATCH)
        .is_some_and(|v| v.as_bytes() == etag.as_bytes())
    {
        StatusCode::NOT_MODIFIED.into_response()
    } else {
        file_response(state.core.repo_path(&repo), file, &r.path, viewer.as_ref()).await?
    };
    let h = res.headers_mut();
    h.insert(header::ETAG, HeaderValue::from_str(&etag).expect("hex"));
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static(cache));
    h.insert(header::CONTENT_SECURITY_POLICY, HeaderValue::from_static(RAW_CSP));
    if download {
        h.insert(header::CONTENT_DISPOSITION, attachment(&r.path));
    }
    Ok(res)
}

/// The file `file` of the repository at `git_dir`, as a response with its
/// content type (by the name in `path`) and length. Up to
/// [`MAX_BUFFERED_RAW`] it's read and sent; a larger one is streamed from
/// `git cat-file`, which stops when the client does.
pub(crate) async fn file_response(git_dir: std::path::PathBuf, file: BlobInfo, path: &str, viewer: Option<&User>) -> AppResult<Response> {
    use futures_util::StreamExt;
    use tokio::io::AsyncReadExt;
    let (body, binary) = if file.size <= MAX_BUFFERED_RAW {
        let blob = tokio::task::spawn_blocking(move || GitRepo::open(&git_dir)?.read_blob(file.id)).await??;
        (Body::from(blob.data), blob.binary)
    } else {
        let whose = viewer.map_or(Whose::Anonymous, |v| Whose::Account(v.id));
        let (git, GitPipes { mut stdout, .. }) = GitProcess::start(keel_git::cat_blob_command(&git_dir, file.id), whose)?;
        // Whether it's text shows at its start, as git tells: no NUL byte
        // in the first 8000.
        let mut start = Vec::with_capacity(8000);
        (&mut stdout).take(8000).read_to_end(&mut start).await?;
        let binary = start.contains(&0);
        // `git` lives as long as the response is read: dropping it (the
        // client went away) stops it.
        let rest = futures_util::stream::unfold((ReaderStream::with_capacity(stdout, STREAM_CHUNK), git), |(mut stream, git)| async move {
            let chunk = stream.next().await?;
            Some((chunk, (stream, git)))
        });
        let start = futures_util::stream::once(async move { Ok::<_, std::io::Error>(bytes::Bytes::from(start)) });
        (Body::from_stream(start.chain(rest)), binary)
    };
    let mut res = ([(header::CONTENT_TYPE, raw_content_type(path, binary))], body).into_response();
    res.headers_mut().insert(header::CONTENT_LENGTH, HeaderValue::from(file.size as u64));
    Ok(res)
}

/// The content type to serve a raw file as.
pub(crate) fn raw_content_type(path: &str, binary: bool) -> &'static str {
    match extension(path).as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "avif" => "image/avif",
        "bmp" => "image/bmp",
        "ico" => "image/x-icon",
        "svg" => "image/svg+xml",
        "pdf" => "application/pdf",
        // Never text/html: user content must not run on our origin.
        _ if !binary => "text/plain; charset=utf-8",
        _ => "application/octet-stream",
    }
}

/// For raw files. Sandboxing stops scripts in e.g. SVG files from running
/// as our origin.
pub(crate) const RAW_CSP: &str = "sandbox; default-src 'none'; img-src 'self'; style-src 'unsafe-inline'";

// ---------------------------------------------------------------------------
// History
// ---------------------------------------------------------------------------

#[derive(Template)]
#[template(path = "repo/commits.html")]
struct CommitsPage {
    /// Filtered to one author: their name, and the unfiltered history.
    author_filter: Option<(String, String)>,
    page: Page,
    repo: RepoView,
    rev: String,
    path: String,
    commits: Vec<CommitView>,
    newer_url: Option<String>,
    older_url: Option<String>,
    refs: RefNames,
}

#[derive(Deserialize)]
pub struct PageQuery {
    page: Option<usize>,
    /// Only commits by the author with this address.
    author: Option<String>,
}

pub async fn commits_default(
    State(state): State<AppState>,
    Viewer(viewer): Viewer,
    Path((owner, name)): Path<(String, String)>,
    axum::extract::RawQuery(query): axum::extract::RawQuery,
) -> AppResult {
    let (repo, access) = load(&state, viewer.as_ref(), &owner, &name).await?;
    let branch = with_git(&state, &repo, |g| Ok(g.default_branch()?)).await?;
    // Filters like `?author=` carry over.
    let query = query.map(|q| format!("?{q}")).unwrap_or_default();
    match branch {
        Some(b) => Ok(Redirect::to(&format!("/{}/{}/commits/{}{query}", repo.owner, repo.name, encode_path(&b))).into_response()),
        None => empty_page(&state, &repo, access, viewer, "commits").await,
    }
}

pub async fn commits(
    State(state): State<AppState>,
    Viewer(viewer): Viewer,
    Path((owner, name, rest)): Path<(String, String, String)>,
    Query(q): Query<PageQuery>,
) -> AppResult {
    let (repo, access) = load(&state, viewer.as_ref(), &owner, &name).await?;
    let base = format!("/{}/{}", repo.owner, repo.name);
    let page_no = q.page.unwrap_or(1).clamp(1, 100_000);
    let link_base = base.clone();
    let author = q.author.map(|a| a.trim().to_owned()).filter(|a| !a.is_empty() && a.len() <= 254);
    let st = state.clone();
    let (r, default_branch, refs, pull) = with_git(&state, &repo, move |g| {
        let mut r = g.resolve_rev_path(&rest).ok_or(AppError::NotFound)?;
        // With a slash too many after the branch.
        r.path = r.path.trim_start_matches('/').to_owned();
        let refs = RefNames::load(&st, g, &link_base, "commits", &r.rev)?;
        let pull = if r.by_id() { only_in_pull(&st, g, r.commit)? } else { None };
        Ok((r, g.default_branch()?.unwrap_or_default(), refs, pull))
    })
    .await?;
    let source = crate::pulls::source_of(&state, &repo, pull).await?;
    // One extra to know whether there is an older page.
    let (skip, limit) = (page_no.saturating_sub(1).saturating_mul(COMMITS_PER_PAGE), COMMITS_PER_PAGE + 1);
    let mut list = history(&state, source, (r.commit, r.path.clone(), author.clone()), skip, limit).await?;

    let has_older = list.len() > COMMITS_PER_PAGE;
    list.truncate(COMMITS_PER_PAGE);
    let here = format!("{base}/commits/{}/{}", encode_path(&r.rev), encode_path(&r.path));
    let here = here.trim_end_matches('/').to_owned();
    let mut commits: Vec<CommitView> = list.iter().map(|c| CommitView::new(&base, c)).collect();
    crate::statuses::attach(&state, &repo, &mut commits.iter_mut().collect::<Vec<_>>()).await?;
    crate::signatures::attach(&state, &repo, &mut commits.iter_mut().collect::<Vec<_>>()).await?;
    link_authors(&state, &here, &mut commits.iter_mut().collect::<Vec<_>>()).await?;
    // Who the list is filtered to: their name on these commits, or the address.
    let author_filter = author.as_ref().map(|email| {
        let name = commits.first().map_or_else(|| email.clone(), |c| c.author.clone());
        (name, here.clone())
    });
    let page_query = match &author {
        Some(a) => format!("&author={}", form_urlencoded::byte_serialize(a.as_bytes()).collect::<String>()),
        None => String::new(),
    };
    html(CommitsPage {
        author_filter,
        repo: RepoView::new(&state, &repo, access, viewer.as_ref(), "commits", &default_branch).await?,
        page: Page::new(&state, viewer, format!("Commits · {}/{}", repo.owner, repo.name)),
        commits,
        newer_url: (page_no > 1).then(|| format!("{here}?page={}{page_query}", page_no - 1)),
        older_url: has_older.then(|| format!("{here}?page={}{page_query}", page_no + 1)),
        rev: r.rev,
        path: r.path,
        refs,
    })
}

#[derive(Template)]
#[template(path = "repo/commit.html")]
struct CommitPage<'a> {
    page: Page,
    repo: RepoView,
    commit: CommitView,
    body: String,
    /// Who committed it if that's not verified, as the commit says: name and
    /// address, if they aren't the author's.
    claimed_committer: Option<(String, String)>,
    parents: Vec<(String, String)>,
    diff: Option<DiffView<'a>>,
    checks: Vec<crate::statuses::CheckView>,
    only_in_pull: Option<i64>,
}

pub async fn commit(
    State(state): State<AppState>,
    Viewer(viewer): Viewer,
    Path((owner, name, sha)): Path<(String, String, String)>,
    Query(q): Query<crate::pulls::FileQuery>,
) -> AppResult {
    let (repo, access) = load(&state, viewer.as_ref(), &owner, &name).await?;
    let base = format!("/{}/{}", repo.owner, repo.name);
    let st = state.clone();
    let (detail, default_branch, only_in_pull) = with_git(&state, &repo, move |g| {
        let id = g.resolve_rev(&sha).ok_or(AppError::NotFound)?;
        Ok((g.commit_detail(id)?, g.default_branch()?.unwrap_or_default(), only_in_pull(&st, g, id)?))
    })
    .await?;
    let (since, id) = (detail.parents.first().map_or(&[][..], std::slice::from_ref), detail.commit.id);
    let source = crate::pulls::source_of(&state, &repo, only_in_pull).await?;
    let diff = changes::asked_for(&state, source, since, id, q.file.as_deref()).await?;
    let here = format!("{base}/commit/{id}");
    let checks = state
        .core
        .statuses(repo.id, &detail.commit.id.to_string())
        .await?
        .iter()
        .map(|s| crate::statuses::CheckView::new(s, false))
        .collect();

    let mut commit = CommitView::new(&base, &detail.commit);
    crate::signatures::attach(&state, &repo, &mut [&mut commit]).await?;
    link_authors(&state, &format!("{base}/commits/{}", detail.commit.id), &mut [&mut commit]).await?;
    let (author, committer) = (&detail.commit.author, &detail.committer);
    html(CommitPage {
        checks,
        only_in_pull,
        repo: RepoView::new(&state, &repo, access, viewer.as_ref(), "commits", &default_branch).await?,
        page: Page::new(&state, viewer, format!("{} · {}/{}", detail.commit.summary, repo.owner, repo.name)),
        body: detail.body(),
        claimed_committer: (commit.signature.as_ref().is_none_or(|s| s.by.is_none()) && (&committer.name, &committer.email) != (&author.name, &author.email))
            .then(|| (committer.name.clone(), committer.email.clone())),
        commit,
        parents: detail
            .parents
            .iter()
            .map(|p: &Oid| (p.to_string()[..10].to_owned(), format!("{base}/commit/{p}")))
            .collect(),
        diff: diff.as_ref().map(|(whole, one)| DiffView::new(&base, &id.to_string(), &here, whole, one.as_deref())),
    })
}

// ---------------------------------------------------------------------------
// Branches and tags
// ---------------------------------------------------------------------------

pub(crate) struct RefView {
    pub name: String,
    /// The name, URL-encoded.
    pub name_url: String,
    pub url: String,
    pub commit: CommitView,
    pub is_default: bool,
    /// A branch protection rule applies.
    pub protected: bool,
}

/// A page of a repository's branches, or of its tags.
struct RefList {
    shown: Vec<RefView>,
    /// How many there are on all pages.
    total: usize,
    previous_url: Option<String>,
    next_url: Option<String>,
}

#[derive(Template)]
#[template(path = "repo/refs.html")]
struct RefsPage {
    page: Page,
    repo: RepoView,
    branches: RefList,
    tags: RefList,
    /// What their names have to contain, if there's a reason to look.
    filter: Option<String>,
}

#[derive(Deserialize)]
pub struct RefsQuery {
    #[serde(default)]
    q: String,
    /// The page of the list of branches, and of the one of tags.
    page: Option<usize>,
    tags: Option<usize>,
}

pub async fn refs(
    State(state): State<AppState>,
    Viewer(viewer): Viewer,
    Path((owner, name)): Path<(String, String)>,
    Query(query): Query<RefsQuery>,
) -> AppResult {
    let (repo, access) = load(&state, viewer.as_ref(), &owner, &name).await?;
    let base = format!("/{}/{}", repo.owner, repo.name);
    let q = query.q.trim().to_owned();
    let (branch_page, tag_page) = (query.page.unwrap_or(1).max(1), query.tags.unwrap_or(1).max(1));
    let (st, wanted) = (state.clone(), q.to_lowercase());
    let (branches, tags, many, default_branch) = with_git(&state, &repo, move |g| {
        let all = ref_names(&st, g)?;
        let part = |names: &[String], page: usize, tags: bool| {
            let found: Vec<&String> = names.iter().filter(|name| wanted.is_empty() || name.to_lowercase().contains(&wanted)).collect();
            let first = (page - 1).saturating_mul(REFS_PER_PAGE).min(found.len());
            let shown: Vec<String> = found[first..].iter().take(REFS_PER_PAGE).map(|name| (*name).clone()).collect();
            if page > 1 && shown.is_empty() { Err(AppError::NotFound) } else { Ok((g.refs_called(&shown, tags), found.len())) }
        };
        let many = all.branches.len().max(all.tags.len()) > REFS_PER_PAGE;
        Ok((part(&all.branches, branch_page, false)?, part(&all.tags, tag_page, true)?, many, g.default_branch()?.unwrap_or_default()))
    })
    .await?;
    let rules = state.core.branch_rules(repo.id).await?;
    let url = |branch_page: usize, tag_page: usize, list: &str| {
        let mut query = form_urlencoded::Serializer::new(String::new());
        if !q.is_empty() {
            query.append_pair("q", &q);
        }
        for (key, page) in [("page", branch_page), ("tags", tag_page)] {
            if page > 1 {
                query.append_pair(key, &page.to_string());
            }
        }
        let query = query.finish();
        format!("{base}/branches{}{query}{list}", if query.is_empty() { "" } else { "?" })
    };
    let previous = |page: usize| (page > 1).then(|| page - 1);
    let next = |page: usize, total: usize| (page.saturating_mul(REFS_PER_PAGE) < total).then(|| page + 1);
    let view = |r: &keel_git::RefInfo, branch: bool| RefView {
        url: format!("{base}/tree/{}", encode_path(&r.name)),
        name_url: encode_path(&r.name),
        commit: CommitView::new(&base, &r.commit),
        is_default: r.name == default_branch,
        protected: branch && keel_core::rule_for(&rules, &r.name).is_some(),
        name: r.name.clone(),
    };
    let mut branches = RefList {
        shown: branches.0.iter().map(|b| view(b, true)).collect(),
        previous_url: previous(branch_page).map(|page| url(page, tag_page, "")),
        next_url: next(branch_page, branches.1).map(|page| url(page, tag_page, "")),
        total: branches.1,
    };
    let tags = RefList {
        shown: tags.0.iter().map(|t| view(t, false)).collect(),
        previous_url: previous(tag_page).map(|page| url(branch_page, page, "#tags")),
        next_url: next(tag_page, tags.1).map(|page| url(branch_page, page, "#tags")),
        total: tags.1,
    };
    crate::statuses::attach(&state, &repo, &mut branches.shown.iter_mut().map(|b| &mut b.commit).collect::<Vec<_>>()).await?;
    let mut commits: Vec<&mut CommitView> = branches.shown.iter_mut().map(|r| &mut r.commit).collect();
    link_authors(&state, &format!("{base}/commits"), &mut commits).await?;
    html(RefsPage {
        repo: RepoView::new(&state, &repo, access, viewer.as_ref(), "branches", &default_branch).await?,
        page: Page::new(&state, viewer, format!("Branches · {}/{}", repo.owner, repo.name)),
        filter: (many || !q.is_empty()).then_some(q),
        branches,
        tags,
    })
}

// ---------------------------------------------------------------------------
// Settings
// ---------------------------------------------------------------------------

#[derive(Template)]
#[template(path = "repo/settings.html")]
struct SettingsPage {
    page: Page,
    repo: RepoView,
    refused: Refused,
    general: SettingsForm,
    new_name: String,
    collaborator: CollaboratorForm,
    new_push_mirror: PushMirrorForm,
    /// What came along when it was moved here a moment ago.
    moved: Option<String>,
    collaborators: Vec<(i64, String, &'static str)>,
    invitations: Vec<InvitationView>,
    /// The path that withdrawing them starts with.
    invited_to: String,
    owned_by_org: bool,
    /// Accounts the repository can be moved to: you and your organizations.
    transfer_targets: Vec<String>,
    /// The form of a mirror, and whether it has a password.
    mirror: Option<(MirrorForm, bool)>,
    /// How often it syncs.
    every: &'static str,
    intervals: &'static [(i64, &'static str)],
    /// What nothing refers to any more is being deleted, or that was tried
    /// for longer than it takes.
    deleting_unused: bool,
    deleting_failed: bool,
    /// Git LFS files and their total size, if any.
    lfs: Option<(i64, String)>,
    lfs_locks: Vec<(keel_core::LfsLock, String)>,
    push_mirrors: Vec<PushMirrorView>,
}

pub(crate) struct PushMirrorView {
    pub id: i64,
    pub url: String,
    /// "pushed 3 minutes ago", "waiting to push", ….
    pub status: String,
    pub error: Option<String>,
}

/// One of the settings page's forms that couldn't be saved: why, and what
/// was typed there.
#[derive(Default)]
struct Refused {
    general: Option<(String, SettingsForm)>,
    rename: Option<(String, RenameForm)>,
    collaborator: Option<(String, CollaboratorForm)>,
    transfer: Option<(String, TransferForm)>,
    delete: Option<String>,
    mirror: Option<(String, MirrorForm)>,
    push_mirror: Option<(String, PushMirrorForm)>,
}

/// The repository, if `user` may administer it.
async fn writable(state: &AppState, user: &User, owner: &str, name: &str) -> AppResult<Repo> {
    load_for_admin(state, user, owner, name).await
}

/// The repository, if `user` may change its settings, which archived
/// repositories still allow (to unarchive them, say).
pub(crate) async fn load_for_admin(state: &AppState, user: &User, owner: &str, name: &str) -> AppResult<Repo> {
    let (repo, _) = load(state, Some(user), owner, name).await?;
    if state.core.granted_access(&repo, Some(user)).await? != Access::Admin {
        return Err(AppError::Forbidden);
    }
    Ok(repo)
}

async fn settings_page(state: &AppState, user: User, repo: &Repo, refused: Refused) -> AppResult {
    settings_page_with(state, user, repo, refused, None).await
}

/// Commits that nothing refers to are deleted by then, also from large
/// repositories, or it failed.
const DELETING_TAKES: std::time::Duration = std::time::Duration::from_secs(2 * 3600);

async fn settings_page_with(state: &AppState, user: User, repo: &Repo, refused: Refused, moved: Option<String>) -> AppResult {
    let default_branch = with_git(state, repo, |g| Ok(g.default_branch()?.unwrap_or_default())).await?;
    let collaborators = state
        .core
        .collaborators(repo.id)
        .await?
        .into_iter()
        .map(|(u, a)| (u.id, u.username, a.role_name()))
        .collect();
    let owned_by_org = state.core.user_by_id(repo.owner_id).await?.is_some_and(|o| o.is_org());
    let mut transfer_targets = vec![user.username.clone()];
    transfer_targets.extend(state.core.orgs_of(user.id).await?.into_iter().map(|(o, _)| o.username));
    transfer_targets.retain(|t| *t != repo.owner);
    let mirror = state.core.mirror(repo.id).await?;
    let every = keel_core::MIRROR_INTERVALS.iter().find(|(secs, _)| mirror.as_ref().is_some_and(|m| m.interval_secs == *secs));
    let asked = state.core.deleting_unused(repo);
    html(SettingsPage {
        repo: RepoView::new(state, repo, Access::Admin, Some(&user), "settings", &default_branch).await?,
        page: Page::new(state, Some(user), format!("Settings · {}/{}", repo.owner, repo.name)),
        general: match &refused.general {
            Some((_, form)) => form.clone(),
            None => SettingsForm {
                description: repo.description.clone(),
                topics: repo.topics().collect::<Vec<_>>().join(" "),
                private: repo.is_private.then(String::new),
                template: repo.is_template.then(String::new),
            },
        },
        new_name: refused.rename.as_ref().map_or_else(|| repo.name.clone(), |(_, form)| form.name.clone()),
        collaborator: refused.collaborator.as_ref().map(|(_, form)| form.clone()).unwrap_or_default(),
        new_push_mirror: refused.push_mirror.as_ref().map(|(_, form)| form.clone()).unwrap_or_default(),
        mirror: mirror.map(|m| {
            let stored = MirrorForm { url: m.url, username: m.username, password: String::new(), interval: m.interval_secs };
            (refused.mirror.as_ref().map_or(stored, |(_, form)| form.clone()), m.has_password)
        }),
        every: every.map_or("", |(_, label)| label),
        refused,
        moved,
        collaborators,
        invitations: to_place(state, Place::Repo(repo.id)).await?,
        invited_to: format!("/{}/{}", repo.owner, repo.name),
        owned_by_org,
        transfer_targets,
        intervals: keel_core::MIRROR_INTERVALS,
        deleting_unused: asked.is_some_and(|ago| ago < DELETING_TAKES),
        deleting_failed: asked.is_some_and(|ago| ago >= DELETING_TAKES),
        lfs: match state.core.lfs_usage(repo.id).await? {
            (0, _) => None,
            (n, bytes) => Some((n, crate::render::human_size(bytes as usize))),
        },
        lfs_locks: state
            .core
            .lfs_locks(repo.id, None, None, 0, 200)
            .await?
            .into_iter()
            .map(|l| {
                let when = relative_time(l.created_at);
                (l, when)
            })
            .collect(),
        push_mirrors: state
            .core
            .push_mirrors(repo.id)
            .await?
            .into_iter()
            .map(|m| PushMirrorView {
                status: match (m.pending, m.pushed_at) {
                    (true, _) if m.attempts > 0 => format!("retrying {}", time_until(m.next_attempt_at)),
                    (true, _) => "pushing soon".into(),
                    (false, Some(t)) => format!("pushed {}", relative_time(t)),
                    (false, None) => "not pushed yet".into(),
                },
                id: m.id,
                url: m.url,
                error: m.last_error,
            })
            .collect(),
    })
}

#[derive(Clone, Deserialize)]
pub struct CollaboratorForm {
    username: String,
    role: String,
}

impl Default for CollaboratorForm {
    fn default() -> Self {
        Self { username: String::new(), role: "write".into() }
    }
}

pub async fn set_collaborator(
    State(state): State<AppState>,
    Path((owner, name)): Path<(String, String)>,
    Confirmed(user, Form(f)): Confirmed<Form<CollaboratorForm>>,
) -> AppResult {
    let repo = writable(&state, &user, &owner, &name).await?;
    let role = Access::parse_role(&f.role).ok_or_else(|| AppError::BadRequest("Unknown role".into()))?;
    match state.core.add_collaborator(&repo, &user, &f.username, role).await {
        Ok(_) => Ok(Redirect::to(&format!("/{}/{}/settings#collaborators", repo.owner, repo.name)).into_response()),
        Err(keel_core::Error::Invalid(msg)) => {
            settings_page(&state, user, &repo, Refused { collaborator: Some((msg, f)), ..Default::default() }).await
        }
        Err(e) => Err(e.into()),
    }
}

pub async fn withdraw_invitation(
    State(state): State<AppState>,
    SignedIn(user): SignedIn,
    Path((owner, name, id)): Path<(String, String, i64)>,
) -> AppResult {
    let repo = writable(&state, &user, &owner, &name).await?;
    match state.core.withdraw_invitation(Place::Repo(repo.id), id).await {
        Ok(()) => Ok(Redirect::to(&format!("/{}/{}/settings#collaborators", repo.owner, repo.name)).into_response()),
        Err(keel_core::Error::Conflict(why)) => {
            let refused = Refused { collaborator: Some((why, CollaboratorForm::default())), ..Default::default() };
            settings_page(&state, user, &repo, refused).await
        }
        Err(e) => Err(e.into()),
    }
}

pub async fn remove_collaborator(
    State(state): State<AppState>,
    SignedIn(user): SignedIn,
    Path((owner, name, user_id)): Path<(String, String, i64)>,
) -> AppResult {
    if user_id == user.id {
        // Anybody can leave, and may not see it any more then.
        let (repo, _) = load(&state, Some(&user), &owner, &name).await?;
        state.core.remove_collaborator(repo.id, user_id).await?;
        let to = match state.core.access(&repo, Some(&user)).await? {
            Access::None => "/".to_owned(),
            _ => format!("/{}/{}", repo.owner, repo.name),
        };
        return Ok(Redirect::to(&to).into_response());
    }
    let repo = writable(&state, &user, &owner, &name).await?;
    state.core.remove_collaborator(repo.id, user_id).await?;
    Ok(Redirect::to(&format!("/{}/{}/settings#collaborators", repo.owner, repo.name)).into_response())
}

#[derive(Deserialize)]
pub struct SettingsQuery {
    /// After moving it: `1`, or `passwords` if its mirrors lost theirs.
    moved: Option<String>,
}

pub async fn settings(
    State(state): State<AppState>,
    SignedIn(user): SignedIn,
    Path((owner, name)): Path<(String, String)>,
    Query(q): Query<SettingsQuery>,
) -> AppResult {
    let repo = writable(&state, &user, &owner, &name).await?;
    let moved = match q.moved.as_deref() {
        Some(how) => came_along(&state, &repo, how == "passwords").await?,
        None => None,
    };
    settings_page_with(&state, user, &repo, Refused::default(), moved).await
}

/// What a repository that was just moved brought to its new owner, and that
/// its mirrors are `without_passwords` now; `None` if there's nothing to say.
async fn came_along(state: &AppState, repo: &Repo, without_passwords: bool) -> AppResult<Option<String>> {
    let hooks = keel_core::HookOwner::Repo(repo.id);
    let brought: Vec<String> = [
        (state.core.deploy_keys(repo.id).await?.len(), "deploy key"),
        (state.core.webhooks_summary(hooks).await?.len(), "webhook"),
        (state.core.push_mirrors(repo.id).await?.len(), "push mirror"),
        (state.core.collaborators(repo.id).await?.len(), "collaborator"),
        (state.core.invitations_to(Place::Repo(repo.id)).await?.len(), "invitation"),
    ]
    .into_iter()
    .filter(|(n, _)| *n > 0)
    .map(|(n, what)| format!("{n} {what}{}", if n == 1 { "" } else { "s" }))
    .collect();
    let mut text = String::new();
    if !brought.is_empty() {
        text = format!("These came along: {}. Remove what shouldn’t have access here.", brought.join(", "));
    }
    if without_passwords {
        text += " The mirrors’ passwords weren’t yours, so they were removed: enter them again.";
    }
    Ok(Some(text).filter(|text| !text.is_empty()))
}

/// The repository's description, topics and switches.
#[derive(Clone, Deserialize)]
pub struct SettingsForm {
    #[serde(default)]
    description: String,
    #[serde(default)]
    topics: String,
    private: Option<String>,
    template: Option<String>,
}

pub async fn update_settings(
    State(state): State<AppState>,
    SignedIn(user): SignedIn,
    Path((owner, name)): Path<(String, String)>,
    Form(f): Form<SettingsForm>,
) -> AppResult {
    let repo = writable(&state, &user, &owner, &name).await?;
    let updated = async {
        let change = RepoChange {
            description: Some(&f.description),
            is_private: Some(f.private.is_some()),
            topics: Some(&keel_core::parse_topics(&f.topics)?),
            is_template: Some(f.template.is_some()),
            ..Default::default()
        };
        state.core.change_repo(repo.id, change, Some(user.id)).await
    };
    match updated.await {
        Ok(repo) => Ok(Redirect::to(&format!("/{}/{}/settings", repo.owner, repo.name)).into_response()),
        Err(keel_core::Error::Invalid(msg)) => {
            settings_page(&state, user, &repo, Refused { general: Some((msg, f)), ..Default::default() }).await
        }
        Err(e) => Err(e.into()),
    }
}

#[derive(Deserialize)]
pub struct DeleteForm {
    confirm: String,
}

pub async fn delete(
    State(state): State<AppState>,
    Path((owner, name)): Path<(String, String)>,
    Confirmed(user, Form(f)): Confirmed<Form<DeleteForm>>,
) -> Result<Response, AppError> {
    let repo = writable(&state, &user, &owner, &name).await?;
    let full = format!("{}/{}", repo.owner, repo.name);
    if f.confirm.trim() != full {
        let msg = format!("To delete, type “{full}” exactly.");
        return settings_page(&state, user, &repo, Refused { delete: Some(msg), ..Default::default() }).await;
    }
    state.core.delete_repo(&repo).await?;
    Ok(Redirect::to(&format!("/{}", repo.owner)).into_response())
}

/// Deletes the commits that nothing refers to any more, soon.
pub async fn delete_unused(
    State(state): State<AppState>,
    Path((owner, name)): Path<(String, String)>,
    Confirmed(user, _): Confirmed<bytes::Bytes>,
) -> AppResult {
    let repo = writable(&state, &user, &owner, &name).await?;
    state.core.delete_unused(&repo).await?;
    Ok(Redirect::to(&format!("/{}/{}/settings#removed-commits", repo.owner, repo.name)).into_response())
}

#[derive(Clone, Deserialize)]
pub struct MirrorForm {
    url: String,
    #[serde(default)]
    username: String,
    /// Empty keeps the stored one, as long as the URL stays the same.
    #[serde(default)]
    password: String,
    interval: i64,
}

pub async fn update_mirror(
    State(state): State<AppState>,
    SignedIn(user): SignedIn,
    Path((owner, name)): Path<(String, String)>,
    Form(f): Form<MirrorForm>,
) -> AppResult {
    let repo = writable(&state, &user, &owner, &name).await?;
    let password = (!f.password.is_empty()).then_some(f.password.as_str());
    match state.core.update_mirror(repo.id, &f.url, &f.username, password, f.interval).await {
        Ok(()) => Ok(Redirect::to(&format!("/{}/{}/settings#mirror", repo.owner, repo.name)).into_response()),
        Err(keel_core::Error::Invalid(msg) | keel_core::Error::Busy(msg)) => {
            settings_page(&state, user, &repo, Refused { mirror: Some((msg, f)), ..Default::default() }).await
        }
        Err(e) => Err(e.into()),
    }
}

pub async fn stop_mirroring(
    State(state): State<AppState>,
    SignedIn(user): SignedIn,
    Path((owner, name)): Path<(String, String)>,
) -> AppResult {
    let repo = writable(&state, &user, &owner, &name).await?;
    state.core.stop_mirroring(repo.id).await?;
    Ok(Redirect::to(&format!("/{}/{}/settings", repo.owner, repo.name)).into_response())
}

/// "Sync now", for anyone with write access.
pub async fn sync_mirror(
    State(state): State<AppState>,
    SignedIn(user): SignedIn,
    Path((owner, name)): Path<(String, String)>,
) -> AppResult {
    let (repo, access) = load(&state, Some(&user), &owner, &name).await?;
    if access < Access::Write {
        return Err(AppError::Forbidden);
    }
    state.core.request_mirror_sync(repo.id).await?;
    Ok(Redirect::to(&format!("/{}/{}", repo.owner, repo.name)).into_response())
}

/// "in 5 minutes", for retries.
#[derive(Clone, Default, Deserialize)]
pub struct PushMirrorForm {
    url: String,
    #[serde(default)]
    username: String,
    #[serde(default)]
    password: String,
}

pub async fn add_push_mirror(
    State(state): State<AppState>,
    Path((owner, name)): Path<(String, String)>,
    Confirmed(user, Form(f)): Confirmed<Form<PushMirrorForm>>,
) -> AppResult {
    let repo = writable(&state, &user, &owner, &name).await?;
    match state.core.add_push_mirror(repo.id, &f.url, &f.username, &f.password).await {
        Ok(_) => Ok(Redirect::to(&format!("/{}/{}/settings#push-mirrors", repo.owner, repo.name)).into_response()),
        Err(keel_core::Error::Invalid(msg) | keel_core::Error::Busy(msg)) => {
            settings_page(&state, user, &repo, Refused { push_mirror: Some((msg, f)), ..Default::default() }).await
        }
        Err(e) => Err(e.into()),
    }
}

pub async fn delete_push_mirror(
    State(state): State<AppState>,
    SignedIn(user): SignedIn,
    Path((owner, name, id)): Path<(String, String, i64)>,
) -> AppResult {
    let repo = writable(&state, &user, &owner, &name).await?;
    state.core.delete_push_mirror(repo.id, id).await?;
    Ok(Redirect::to(&format!("/{}/{}/settings#push-mirrors", repo.owner, repo.name)).into_response())
}

pub async fn push_now(
    State(state): State<AppState>,
    SignedIn(user): SignedIn,
    Path((owner, name, id)): Path<(String, String, i64)>,
) -> AppResult {
    let repo = writable(&state, &user, &owner, &name).await?;
    state.core.request_push(repo.id, id).await?;
    Ok(Redirect::to(&format!("/{}/{}/settings#push-mirrors", repo.owner, repo.name)).into_response())
}

/// Breaks a Git LFS lock (repository admins).
pub async fn unlock_file(
    State(state): State<AppState>,
    SignedIn(user): SignedIn,
    Path((owner, name, id)): Path<(String, String, i64)>,
) -> AppResult {
    let repo = writable(&state, &user, &owner, &name).await?;
    state.core.delete_lfs_lock(repo.id, id).await?;
    Ok(Redirect::to(&format!("/{}/{}/settings#lfs", repo.owner, repo.name)).into_response())
}

#[derive(Deserialize)]
pub struct RenameForm {
    name: String,
}

pub async fn rename(
    State(state): State<AppState>,
    SignedIn(user): SignedIn,
    Path((owner, name)): Path<(String, String)>,
    Form(f): Form<RenameForm>,
) -> AppResult {
    let repo = writable(&state, &user, &owner, &name).await?;
    match state.core.rename_repo(&repo, &f.name).await {
        Ok(r) => Ok(Redirect::to(&format!("/{}/{}/settings", r.owner, r.name)).into_response()),
        Err(keel_core::Error::Invalid(msg)) => {
            settings_page(&state, user, &repo, Refused { rename: Some((msg, f)), ..Default::default() }).await
        }
        Err(e) => Err(e.into()),
    }
}

#[derive(Deserialize)]
pub struct TransferForm {
    new_owner: String,
    confirm: String,
}

#[derive(Deserialize)]
pub struct ArchiveForm {
    /// `on` or `off`.
    to: String,
}

pub async fn archive(
    State(state): State<AppState>,
    SignedIn(user): SignedIn,
    Path((owner, name)): Path<(String, String)>,
    Form(f): Form<ArchiveForm>,
) -> AppResult {
    let repo = writable(&state, &user, &owner, &name).await?;
    state.core.set_archived(repo.id, f.to == "on", Some(user.id)).await?;
    Ok(Redirect::to(&format!("/{}/{}", repo.owner, repo.name)).into_response())
}

pub async fn transfer(
    State(state): State<AppState>,
    Path((owner, name)): Path<(String, String)>,
    Confirmed(user, Form(f)): Confirmed<Form<TransferForm>>,
) -> AppResult {
    let repo = writable(&state, &user, &owner, &name).await?;
    let full = format!("{}/{}", repo.owner, repo.name);
    let fail = |msg: String, f| Refused { transfer: Some((msg, f)), ..Default::default() };
    if f.confirm.trim() != full {
        return settings_page(&state, user, &repo, fail(format!("To transfer, type “{full}” exactly."), f)).await;
    }
    let Some(target) = state.core.user_by_name(&f.new_owner).await? else {
        return settings_page(&state, user, &repo, fail(format!("There's no account named “{}”.", f.new_owner), f)).await;
    };
    let moved = match state.core.transfer_repo(&repo, &user, &target).await {
        Ok(moved) => moved,
        Err(keel_core::Error::Invalid(msg)) => return settings_page(&state, user, &repo, fail(msg, f)).await,
        Err(e) => return Err(e.into()),
    };
    let repo = moved.repo;
    let mut to = format!("/{}/{}", repo.owner, repo.name);
    // Whoever may change it there should look through what came along.
    if state.core.granted_access(&repo, Some(&user)).await? == Access::Admin
        && came_along(&state, &repo, moved.without_passwords).await?.is_some()
    {
        to += if moved.without_passwords { "/settings?moved=passwords" } else { "/settings?moved=1" };
    }
    Ok(Redirect::to(&to).into_response())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::{Site, git, scratch_state, text};

    fn x() -> Path<(String, String)> {
        Path(("ada".into(), "x".into()))
    }

    /// Files that come from somebody's pull request don't look like the
    /// project's own.
    #[tokio::test]
    async fn commits_of_pull_requests() {
        let site = Site::start("pull-commits", |_| {}).await;
        let core = &site.state.core;
        let (ada, bob) = (site.user("ada").await, site.user("bob").await);
        let repo = core.create_repo(&ada, "tool", "", false).await.unwrap();
        let who = keel_git::Identity::new("Bob", "bob@example.com");
        let open = |repo: &Repo| GitRepo::open(&core.repo_path(repo)).unwrap();
        let first = open(&repo).commit_files("main", None, &[("a", Some(b"a"))], "first", &who).unwrap();
        let fork = core.fork_repo(&repo, &bob, "tool").await.unwrap();
        let theirs = open(&fork).commit_files("main", Some(first), &[("dir/install.sh", Some(b"true\n"))], "second", &who).unwrap();
        let mut browser = site.browser();
        let mut shown = async |page: &str| {
            let page = browser.get(page).await;
            assert_eq!(page.status, 200);
            let shown = page.text.contains("This commit comes from pull request");
            assert_eq!(shown, page.text.contains(r#"<a href="/ada/tool/pull/1">#1</a> and isn’t on any branch"#));
            shown
        };
        let pages = |id: &str| [format!("commit/{id}"), format!("tree/{id}"), format!("tree/{id}/dir"), format!("blob/{id}/dir/install.sh")].map(|page| format!("/ada/tool/{page}"));
        assert!(!shown(&format!("/ada/tool/commit/{first}")).await);

        core.create_pull(&repo, &bob, "Typo", "", "main", &fork, "main", false).await.unwrap();
        for id in [theirs.to_string(), theirs.to_string()[..10].to_owned(), theirs.to_string().to_uppercase()] {
            for page in pages(&id) {
                assert!(shown(&page).await, "{page}");
            }
        }
        let theirs_there = format!("/bob/tool/commit/{theirs}");
        for page in [&format!("/ada/tool/commit/{first}"), &format!("/ada/tool/tree/{first}"), "/ada/tool", "/ada/tool/tree/main", &theirs_there] {
            assert!(!shown(page).await, "{page}");
        }
        git(&core.repo_path(&repo), &["update-ref", "refs/tags/v1", &theirs.to_string()], "");
        for page in pages(&theirs.to_string()) {
            assert!(!shown(&page).await, "{page}");
        }
    }

    /// The page of a file and the one with who wrote its lines show the
    /// same, so it's highlighted once, unless one of them shows fewer lines.
    #[tokio::test]
    async fn highlighted_once() {
        let long = "x\n".repeat(20_001);
        let (state, _repo, _dir) = scratch_state("highlighted-once", &[("a.c", "int a;\n"), ("long.c", &long)]).await;
        // How many lines a page has, and how many files are kept then.
        let seen = async |page: AppResult| {
            let lines = text(page).await.matches(r#"<td class="lc">"#).count();
            state.highlighted.run_pending_tasks();
            (lines, state.highlighted.entry_count())
        };
        for (file, itself, blamed) in [("a.c", (1, 1), (1, 1)), ("long.c", (20_001, 2), (20_000, 3))] {
            let at = || Path(("ada".into(), "x".into(), format!("main/{file}")));
            let page = blob(State(state.clone()), Viewer(None), at(), Query(BlobQuery { plain: None })).await;
            assert_eq!(seen(page).await, itself, "{file}");
            let page = crate::blame::blame(State(state.clone()), Viewer(None), at()).await;
            assert_eq!(seen(page).await, blamed, "{file}");
        }
    }

    /// What's typed into a form stays there when it's refused.
    #[tokio::test]
    async fn refused_settings() {
        let site = Site::start("refused-settings", |_| {}).await;
        let core = &site.state.core;
        let bob = site.user("bob").await;
        let repo = core.create_repo(&bob, "tool", "", false).await.unwrap();
        let mut browser = site.signed_in("bob", 0).await;
        browser.on = "/bob/tool/settings".into();
        let mut form = [("description", "A <tool>"), ("topics", "no_good"), ("private", "on"), ("template", "on")];
        let page = browser.post("/bob/tool/settings", &form).await;
        page.has(&["flash-error", r#"value="A &#60;tool&#62;""#, r#"value="no_good""#, r#"name="private" checked>"#, r#"name="template" checked>"#]);
        let now = async || core.repo_by_id(repo.id).await.unwrap().unwrap();
        assert_eq!((now().await.is_private, now().await.description.as_str()), (false, ""));
        form[1].1 = "good";
        assert_eq!(browser.post("/bob/tool/settings", &form).await.to(), "/bob/tool/settings");
        assert_eq!((now().await.is_private, now().await.description.as_str()), (true, "A <tool>"));
        let page = browser.get("/bob/tool/settings").await;
        page.has(&[r#"value="good""#, r#"name="private" checked>"#, "can still be opened by their id"]);

        // It's scrolled to where that is.
        assert!(!page.text.contains(" autofocus>"));
        browser.post("/bob/tool/rename", &[("name", "no good")]).await.has(&["flash-error", r#"value="no good" aria-label="Repository name" required autofocus>"#]);
        let form = [("username", "nobody"), ("role", "admin")];
        let page = browser.post("/bob/tool/collaborators", &form).await;
        page.has(&["flash-error", r#"value="nobody""#, r#" aria-label="Username" required autofocus>"#, r#"<option value="admin" selected>"#]);
        assert_eq!(page.text.matches(" autofocus>").count(), 1);
        let form = [("url", "nonsense"), ("username", "me"), ("password", "hunter22")];
        let page = browser.post("/bob/tool/settings/push-mirrors", &form).await;
        page.has(&["flash-error", r#"value="nonsense""#, r#"value="me""#]);
        assert!(!page.text.contains("hunter22"));
    }

    /// Whoever moves a repository hears what came along.
    #[tokio::test]
    async fn moved_repositories() {
        let site = Site::start("moved-repos", |_| {}).await;
        let core = &site.state.core;
        let (ada, bob) = (site.user("ada").await, site.user("bob").await);
        core.register("eve", "eve@example.com", "password1").await.unwrap();
        core.create_org(&bob, "bobs").await.unwrap();
        let acme = core.create_org(&ada, "acme").await.unwrap();
        core.set_org_member(&acme, "bob", keel_core::OrgRole::Member).await.unwrap();
        let mut browser = site.signed_in("bob", 0).await;
        browser.on = "/bob/one/settings".into();
        for name in ["one", "two", "three"] {
            let repo = core.create_repo(&bob, name, "", false).await.unwrap();
            if name != "three" {
                core.set_collaborator(&repo, "ada", Access::Read).await.unwrap();
                core.add_collaborator(&repo, &bob, "eve", Access::Read).await.unwrap();
            }
        }
        let mut transfer = async |name: &str, to: &str| {
            let confirm = format!("bob/{name}");
            browser.post(&format!("/bob/{name}/transfer"), &[("new_owner", to), ("confirm", &confirm)]).await.to().to_owned()
        };
        assert_eq!(transfer("one", "bobs").await, "/bobs/one/settings?moved=1");
        // Where bob is only a member, nothing comes along.
        assert_eq!(transfer("two", "acme").await, "/acme/two");
        let two = core.repo("acme", "two").await.unwrap().unwrap();
        assert!(core.collaborators(two.id).await.unwrap().is_empty() && core.invitations_to(Place::Repo(two.id)).await.unwrap().is_empty());
        // Nor is there anything to say here.
        assert_eq!(transfer("three", "bobs").await, "/bobs/three");
        browser.get("/bobs/one/settings?moved=1").await.has(&["These came along: 1 collaborator, 1 invitation."]);
        browser.get("/bobs/one/settings?moved=passwords").await.has(&["1 invitation.", "enter them again"]);
        assert!(!browser.get("/bobs/three/settings?moved=1").await.text.contains("came along"));
    }

    #[tokio::test]
    async fn folders_in_pages() {
        let names: Vec<String> = (0..2 * ENTRIES_PER_PAGE).map(|i| format!("{i:04}")).collect();
        let mut files: Vec<(&str, &str)> = names.iter().map(|name| (name.as_str(), "")).collect();
        files.extend([("LICENSE", "Apache License Version 2.0"), ("README", "Read this"), ("sub/a", "")]);
        let (state, _repo, _dir) = scratch_state("folder-pages", &files).await;
        let page = async |page| home(State(state.clone()), Viewer(None), x(), Query(TreeQuery { page })).await;
        let first = text(page(None).await).await;
        assert_eq!(first.matches("<tr data-name=").count(), ENTRIES_PER_PAGE);
        // What's on another page of the folder is on its page nonetheless.
        for part in ["1–1000 of 2003", r#"href="/ada/x/tree/main?page=2">Next"#, "Read this", "Apache-2.0 license", r#"href="/ada/x/tree/main/sub">sub</a>"#] {
            assert!(first.contains(part), "{part}");
        }
        assert!(!first.contains("Previous"));
        assert!(text(page(Some(2)).await).await.contains(r#"href="/ada/x/tree/main">← Previous"#));
        let last = text(page(Some(3)).await).await;
        assert_eq!(last.matches("<tr data-name=").count(), 3);
        for part in ["2001–2003 of 2003", r#"href="/ada/x/tree/main?page=2">← Previous"#, r#"href="/ada/x/blob/main/1999">1999</a>"#] {
            assert!(last.contains(part), "{part}");
        }
        assert!(!last.contains("Next →"));
        for none in [4, usize::MAX] {
            assert!(matches!(page(Some(none)).await, Err(AppError::NotFound)), "{none}");
        }
        let sub = async |page| tree(State(state.clone()), Viewer(None), Path(("ada".into(), "x".into(), "main/sub".into())), Query(TreeQuery { page })).await;
        assert!(!text(sub(Some(1)).await).await.contains(r#"class="pager""#));
        assert!(matches!(sub(Some(2)).await, Err(AppError::NotFound)));
    }

    #[tokio::test]
    async fn submodule_addresses() {
        let (_state, repo, _dir) = scratch_state("submodule-addresses", &[("a", "a")]).await;
        let commit: Oid = "0123456789012345678901234567890123456789".parse().unwrap();
        let ssh = |public_port| Some(keel_core::SshConfig { public_host: "git.example.com".into(), public_port });
        let mut config = keel_core::Config { base_url: "https://git.example.com".into(), ssh: ssh(22), ..Default::default() };
        let here = format!("/bob/lib/tree/{commit}");
        for address in [
            "https://git.example.com/bob/lib.git",
            "https://git.example.com/bob/lib",
            "https://git.example.com/bob/lib/",
            "git@git.example.com:bob/lib.git",
            "../../bob/lib.git",
            "../../bob/./lib",
        ] {
            assert_eq!(submodule_url(&config, &repo, address, commit), Some(here.clone()), "{address}");
        }
        assert_eq!(submodule_url(&config, &repo, "../lib.git", commit), Some(format!("/ada/lib/tree/{commit}")));
        config.ssh = ssh(2222);
        assert_eq!(submodule_url(&config, &repo, "ssh://git@git.example.com:2222/bob/lib.git", commit), Some(here));
        // Without an owner, it would be a link to another site.
        for address in ["https://git.example.com//lib.git", "https://git.example.com/bob/.git"] {
            assert_eq!(submodule_url(&config, &repo, address, commit).as_deref(), Some(address));
        }
        // Elsewhere, if a browser can open it.
        for address in ["https://example.com/bob/lib.git", "http://example.com/lib", "https://git.example.com/lib.git"] {
            assert_eq!(submodule_url(&config, &repo, address, commit).as_deref(), Some(address));
        }
        for address in [
            "", ".", "..", "/", "./lib", "../../../lib", "../../../../a/b", "../..//evil.example", "../../evil/.git", "/srv/git/lib.git", "file:///srv/bob/lib.git", "git@example.com:bob/lib.git",
            "ssh://git@example.com/bob/lib.git", "javascript:alert(1)//bob/lib", "https://me:secret@example.com/bob/lib.git", "HTTPS",
        ] {
            assert_eq!(submodule_url(&config, &repo, address, commit), None, "{address}");
        }
    }

    /// Links say where they lead to, and submodules are other repositories.
    #[tokio::test]
    async fn links_and_submodules() {
        let site = Site::start("links", |_| {}).await;
        let repo = site.state.core.create_repo(&site.user("ada").await, "x", "", false).await.unwrap();
        let path = site.state.core.repo_path(&repo);
        let blob = |content: &str| git(&path, &["hash-object", "-w", "--stdin"], content);
        let tree = |entries: &str| git(&path, &["mktree", "--missing"], entries);
        let module = "0123456789012345678901234567890123456789";
        let docs = tree(&format!("100644 blob {}\tintro.md\n120000 blob {}\tself\n", blob("# Hello\n\n[more](more.md)"), blob("../docs")));
        let modules = blob("[submodule \"lib\"]\npath = lib\nurl = ../lib.git\n[submodule \"far\"]\npath = far\nurl = https://example.com/far\n");
        let top = tree(&format!(
            "040000 tree {docs}\tdocs\n120000 blob {}\tREADME.md\n120000 blob {}\tout\n100644 blob {modules}\t.gitmodules\n\
             160000 commit {module}\tlib\n160000 commit {module}\tfar\n160000 commit {module}\tunknown\n",
            blob("docs/intro.md"),
            blob("/etc/<passwd>"),
        ));
        git(&path, &["update-ref", "refs/heads/main", &git(&path, &["commit-tree", &top, "-m", "links"], "")], "");

        let mut browser = site.signed_in("ada", 0).await;
        let page = browser.get("/ada/x").await;
        page.has(&[
            // Links in a README lead to where its text is.
            r#"href="/ada/x/blob/main/docs/more.md""#,
            &format!(r#"title="A submodule: ../lib.git"><a href="/ada/lib/tree/{module}">lib</a> <span class="muted small mono">@ 0123456789</span>"#),
            r#"title="A submodule: https://example.com/far"><a href="https://example.com/far" rel="nofollow noopener noreferrer">far</a>"#,
            r#"title="A submodule">unknown <span"#,
        ]);
        // git isn't asked again where they are.
        let (kept, modules) = (&site.state.submodules, modules.parse().unwrap());
        assert_eq!(kept.get(&modules).unwrap().len(), 2);
        kept.insert(modules, Arc::new(HashMap::from([("far".to_owned(), "https://example.com/kept".to_owned())])));
        browser.get("/ada/x").await.has(&[r#"<a href="https://example.com/kept""#, r#"title="A submodule">lib <span"#]);
        browser.get("/ada/x/blob/main/README.md").await.has(&[r#"Symbolic link to <a class="mono" href="/ada/x/blob/main/docs/intro.md">docs/intro.md</a>."#]);
        let page = browser.get("/ada/x/blob/main/out").await;
        page.has(&[r#"Symbolic link to <span class="mono">/etc/&#60;passwd&#62;</span>, which isn’t in this repository."#, r#"<span class="tree-file">lib</span>"#]);
        assert!(!page.text.contains("/ada/x/edit/main/out"));
        browser.get("/ada/x/blob/main/docs/self").await.has(&[r#"href="/ada/x/blob/main/docs">../docs</a>"#]);
        assert_eq!(browser.get("/ada/x/blob/main/docs").await.to(), "/ada/x/tree/main/docs");
        browser.get("/ada/x/tree-list/main").await.has(&[r#"{"name":"lib"}"#]);

        // Their content is only a path, which nobody takes for a text.
        let tip = || git(&path, &["rev-parse", "refs/heads/main"], "");
        let before = tip();
        browser.on = "/ada/x/edit/main/README.md".into();
        let form = [("path", "README.md"), ("text", "Hello"), ("base", &before), ("branch", "main")];
        for answer in [browser.get("/ada/x/edit/main/README.md").await, browser.post("/ada/x/edit/main/README.md", &form).await] {
            assert_eq!(answer.status, 400);
            answer.has(&["README.md is a symbolic link."]);
        }
        assert_eq!(tip(), before);

        let (core, ada) = (&site.state.core, site.user("ada").await);
        let page = keel_core::WikiEdit { page: None, title: "Home", text: "Hello", message: "", base: None };
        core.save_wiki_page(&repo, &ada, page).await.unwrap();
        let wiki = core.wiki_path(repo.id);
        let link = git(&wiki, &["hash-object", "-w", "--stdin"], "Home.md");
        let top = git(&wiki, &["ls-tree", "HEAD"], "") + &format!("\n120000 blob {link}\tStart.md\n");
        let top = git(&wiki, &["mktree"], &top);
        git(&wiki, &["update-ref", "HEAD", &git(&wiki, &["commit-tree", &top, "-m", "links"], "")], "");
        browser.on = "/ada/x/wiki/Start/edit".into();
        let page = browser.post("/ada/x/wiki/Start/edit", &[("title", "Start"), ("text", "Hello")]).await;
        page.has(&["This page can&#39;t be edited in the browser: it&#39;s a symbolic link to another file."]);
        assert_eq!(git(&wiki, &["show", "HEAD:Start.md"], ""), "Home.md");
    }

    /// A commit that a forced push replaced can be opened until it's
    /// deleted, which administrators can have done soon.
    #[tokio::test]
    async fn removed_commits() {
        let site = crate::tests::Site::start("removed", |_| ()).await;
        let repo = site.state.core.create_repo(&site.user("ada").await, "x", "", false).await.unwrap();
        let path = site.state.core.repo_path(&repo);
        let commit = |content: &str| {
            let blob = git(&path, &["hash-object", "-w", "--stdin"], content);
            let tree = git(&path, &["mktree"], &format!("100644 blob {blob}\tconfig\n"));
            git(&path, &["commit-tree", &tree, "-m", "Configure"], "")
        };
        let secret = commit("password: hunter2");
        git(&path, &["update-ref", "refs/heads/main", &commit("password: read from the environment")], "");
        fn age(path: &std::path::Path, by: std::time::Duration) {
            if path.is_dir() {
                std::fs::read_dir(path).unwrap().for_each(|entry| age(&entry.unwrap().path(), by));
            } else {
                std::fs::File::open(path).unwrap().set_modified(std::time::SystemTime::now() - by).unwrap();
            }
        }
        age(&path, std::time::Duration::from_secs(3600));
        let mut anybody = site.browser();
        let mut answers = async || {
            let mut found = Vec::new();
            for page in ["ada/x/commit/", "ada/x/tree/", "api/v1/repos/ada/x/commits/"] {
                found.push(anybody.get(&format!("/{page}{secret}")).await.status);
            }
            for page in ["raw", "blob", "blame"] {
                found.push(anybody.get(&format!("/ada/x/{page}/{secret}/config")).await.status);
            }
            found
        };
        assert_eq!(answers().await, [200; 6]);

        assert_eq!(site.signed_in("bob", 0).await.post("/ada/x/settings/unused", &[]).await.status, 403);
        let mut ada = site.signed_in("ada", 0).await;
        ada.get("/ada/x/settings").await.has(&["Removed commits", "Delete them now"]);
        assert_eq!(ada.post("/ada/x/settings/unused", &[]).await.to(), "/ada/x/settings#removed-commits");
        let page = ada.get("/ada/x/settings").await;
        page.has(&["They’re being deleted"]);
        assert!(!page.text.contains("Delete them now"));
        keel_git::repack_if_due(&path).unwrap();
        assert_eq!(answers().await, [200; 6], "not at once");
        // It doesn't seem to work, and can be asked for again.
        age(&path, DELETING_TAKES);
        ada.get("/ada/x/settings").await.has(&["They couldn’t be deleted so far", "Delete them now"]);
        assert_eq!(ada.post("/ada/x/settings/unused", &[]).await.status, 303);
        ada.get("/ada/x/settings").await.has(&["They’re being deleted"]);

        // Ten minutes later.
        age(&path, keel_git::SETTLED);
        keel_git::repack_if_due(&path).unwrap();
        assert_eq!(answers().await, [404; 6]);
        assert_eq!(anybody.get("/ada/x/blob/main/config").await.status, 200);
        ada.get("/ada/x/settings").await.has(&["Delete them now"]);
    }

    #[tokio::test]
    async fn many_branches_and_tags() {
        let (state, repo, _dir) = scratch_state("many-refs", &[("a", "1\n")]).await;
        let path = state.core.repo_path(&repo);
        let tip = git(&path, &["rev-parse", "main"], "");
        let new: String = (0..250).map(|i| format!("create refs/heads/b{i:03} {tip}\n")).chain([format!("create refs/tags/v1 {tip}\n")]).collect();
        git(&path, &["update-ref", "--stdin"], &new);

        // In the menus: some, but always the default branch and what's shown.
        let menu = |rev: &str| RefNames::load(&state, &GitRepo::open(&path).unwrap(), "/ada/x", "tree", rev).unwrap();
        let names = |menu: &RefNames| menu.branches.iter().map(|b| b.name.clone()).collect::<Vec<_>>();
        let all = ref_names(&state, &GitRepo::open(&path).unwrap()).unwrap().branches.clone();
        let (first, late) = (&all[..REFS_IN_MENU], all[200].as_str());
        for rev in [late, "main", "v1"] {
            let menu = menu(rev);
            assert_eq!((menu.branch_count, menu.tag_count, menu.on_branch), (251, 1, rev != "v1"));
            let shown = names(&menu);
            assert!(shown.ends_with(first) && shown.contains(&"main".to_owned()));
            assert_eq!((shown.contains(&late.to_owned()), shown.len() <= REFS_IN_MENU + 2), (rev == late, true));
        }
        assert_eq!(choices(&all, "b007"), all);

        let list = async |query: RefsQuery| refs(State(state.clone()), Viewer(None), x(), Query(query)).await;
        let of = |q: &str, page: usize| RefsQuery { q: q.into(), page: Some(page), tags: None };
        let shown = |page: &str| page.matches(r#"class="mono" href="/ada/x/tree/"#).count();
        let first = text(list(of("", 1)).await).await;
        assert_eq!(shown(&first), 101, "with the tag");
        assert!(first.contains(r#"<span class="count">251</span>"#) && first.contains(r#"href="/ada/x/branches?page=2">Older"#), "{first}");
        let last = text(list(of("", 3)).await).await;
        assert_eq!(shown(&last), 52);
        assert!(last.contains(r#"href="/ada/x/branches?page=2">← Newer"#) && !last.contains("Older →"));
        assert!(matches!(list(of("", 4)).await, Err(AppError::NotFound)));
        let found = text(list(of(" B24", 1)).await).await;
        assert_eq!((shown(&found), found.contains("Older →")), (10, false));
        assert!(text(list(of("b", 2)).await).await.contains(r#"href="/ada/x/branches?q=b&#38;page=3">Older"#));
        assert!(text(list(of("none", 1)).await).await.contains("No branches match."));
    }

    #[test]
    fn some_names() {
        let names = ["a", "b", "c", "d"].map(str::to_owned);
        assert_eq!(some_of(&names, 2, &["d", "a", "x"]), ["d", "a", "b"]);
        assert_eq!(some_of(&names, 9, &["d"]), ["a", "b", "c", "d"]);
        assert!(some_of(&[], 9, &["d"]).is_empty());
    }

    #[test]
    fn encodes_paths() {
        assert_eq!(encode_path("src/main.rs"), "src/main.rs");
        assert_eq!(encode_path("a b/c#d?.txt"), "a%20b/c%23d%3F.txt");
        assert_eq!(encode_path("ünï"), "%C3%BCn%C3%AF");
        assert_eq!(encode_path("bob/engine:topic"), "bob/engine:topic");
    }

    #[test]
    fn breadcrumbs() {
        let c = crumbs("/ada/engine", "feature/x", "src/bin");
        assert_eq!(c.len(), 2);
        assert_eq!(c[1].url, "/ada/engine/tree/feature/x/src/bin");
    }
}
