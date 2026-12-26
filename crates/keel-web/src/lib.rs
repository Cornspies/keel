//! The web frontend: server-rendered HTML pages and the git smart HTTP
//! protocol, in one axum router.

mod admin;
mod api;
mod archive;
mod assets;
mod calendar;
mod deploy_keys;
mod blame;
mod changes;
mod confirm;
mod edit;
mod error;
mod explore;
mod extract;
mod file_view;
mod feed;
mod forks;
mod git_output;
mod githttp;
mod import;
mod insights;
mod invitations;
mod issue_search;
mod issues;
mod kept;
mod labels;
mod lastcommit;
mod lfs;
mod markdown;
mod notifications;
mod oidc;
mod orgs;
mod packets;
mod hooks;
mod html_cost;
mod images;
mod pages;
mod password;
mod profile;
mod projects;
mod protection;
mod milestones;
mod pulls;
mod releases;
mod render;
mod repo;
mod repo_side;
mod search;
mod send;
mod session;
mod stars;
mod system;
mod settings;
mod signatures;
mod statuses;
mod stored;
mod texts;
mod theme;
mod track;
mod turns;
mod twofactor;
mod unsaved;
mod wiki;

use std::collections::HashMap;
use std::ops::Deref;
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::extract::{DefaultBodyLimit, Request, State};
use axum::http::{HeaderValue, Method, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use keel_core::{Core, User};
use keel_git::{CommitSummary, Oid};
use moka::sync::Cache;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tower_http::CompressionLevel;
use tower_http::compression::CompressionLayer;
use tower_http::compression::predicate::{And, Predicate, SizeAbove};
use tower_http::trace::TraceLayer;

pub use error::AppError;
pub use oidc::secure_url;
use error::AppResult;

pub(crate) fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or_default()
}

/// How long a request's body is, if it says so.
pub(crate) fn announced(headers: &axum::http::HeaderMap) -> Option<u64> {
    headers.get(axum::http::header::CONTENT_LENGTH)?.to_str().ok()?.parse().ok()
}

pub(crate) struct TempFile(Option<std::path::PathBuf>);

impl TempFile {
    pub(crate) fn new(path: std::path::PathBuf) -> Self {
        Self(Some(path))
    }

    pub(crate) fn path(&self) -> &std::path::Path {
        self.0.as_deref().expect("temp file active")
    }

    pub(crate) fn persist(&mut self) {
        self.0 = None;
    }
}

impl Drop for TempFile {
    fn drop(&mut self) {
        if let Some(path) = self.0.take() {
            let _ = std::fs::remove_file(path);
        }
    }
}

#[derive(Clone)]
pub struct AppState(Arc<Inner>);

pub struct Inner {
    pub core: Core,
    assets: assets::Assets,
    /// `None` if the index couldn't be opened; search is then unavailable.
    search: Option<Arc<keel_search::SearchIndex>>,
    /// Git objects are immutable, so caches keyed by object ids never need
    /// invalidation; they only need a size bound.
    last_commits: Cache<(Oid, String), lastcommit::Found>,
    /// Files as highlighted HTML, by blob, file name and, if that's not all
    /// of it, how many lines.
    highlighted: Cache<(Oid, String, Option<usize>), Arc<Vec<String>>>,
    /// Limits how many files are highlighted at once.
    highlight_slots: Arc<tokio::sync::Semaphore>,
    /// Texts people write, as HTML: comments, READMEs, wiki pages.
    texts: texts::Texts,
    /// Branch and tag names in the order they're listed, by a hash of what
    /// tells whether they changed (see `repo::ref_names`).
    ref_names: Cache<[u8; 32], Arc<keel_git::RefNames>>,
    /// The commits that are only in pull requests, with the number of one,
    /// likewise (see `repo::only_in_pull`).
    pull_commits: Cache<[u8; 32], Arc<HashMap<Oid, i64>>>,
    /// Directories whose last commits are being computed in full, with
    /// the result once it's there (see `lastcommit`).
    last_commit_jobs: std::sync::Mutex<HashMap<(Oid, String), lastcommit::Job>>,
    /// Limits how many of those run at once, and how many pages look for
    /// some themselves.
    last_commit_slots: Arc<tokio::sync::Semaphore>,
    last_commit_pages: Arc<tokio::sync::Semaphore>,
    /// Limits how many searches through history (for an author's commits, or
    /// a file's) run at once, by whose it is.
    history_turns: turns::Turns,
    /// Languages per commit, for repositories' front pages.
    languages: Cache<Oid, Arc<Vec<repo_side::Language>>>,
    /// The addresses of submodules by their paths, by the file they're from.
    submodules: Cache<Oid, Arc<HashMap<String, String>>>,
    /// The newest commit that changed a path, per (commit, path).
    latest_commits: Cache<(Oid, String), Arc<CommitSummary>>,
    /// What pull requests, comparisons and commits change.
    comparisons: changes::Comparisons,
    /// Blame per (commit, path).
    blames: kept::Kept<(Oid, String), Arc<keel_git::Blame>>,
    /// Limits how many searches read files at once (see `search`).
    scan_turns: turns::Turns,
    /// The single sign-on provider, if configured.
    oidc: Option<oidc::Provider>,
    /// Fetches images for [`images`], a few at a time.
    image_client: reqwest::Client,
    image_turns: images::Turns,

    /// Unread notifications per user id, looked up with the session on each
    /// request so that page headers can show it.
    unread: Cache<i64, i64>,
    started: std::time::Instant,
    /// The data directory's size, for the System page, and when it was
    /// measured.
    storage: tokio::sync::Mutex<Option<(keel_core::StorageUsage, std::time::Instant)>>,
    /// Turns to run git for clones, fetches and pushes over HTTP.
    git_turns: turns::Turns,
    /// Turns to download an archive.
    archive_turns: turns::Turns,
    /// Turns to upload files into a repository in the browser.
    upload_turns: turns::Turns,
}

impl Deref for AppState {
    type Target = Inner;
    fn deref(&self) -> &Inner {
        &self.0
    }
}

impl AppState {
    /// Creates the state and starts background tasks (needs a Tokio
    /// runtime).
    pub fn new(core: Core) -> Self {
        render::warm_up();
        let state = Self::build(core);
        lastcommit::warm_after_pushes(state.clone());
        search::start_indexer(state.clone());
        state
    }

    fn build(core: Core) -> Self {
        let mib = |n: u64| n * 1024 * 1024;
        images::set_key(core.image_proxy_key());
        images::set_base_url(&core.config.base_url);
        Self(Arc::new(Inner {
            image_client: images::client(&core.config.outbound()),
            oidc: core.config.oidc.clone().map(oidc::Provider::new),
            image_turns: images::Turns::new(),
            search: search::open_index(&core.config.data_dir),
            core,
            assets: assets::Assets::new(),
            last_commits: Cache::builder()
                .max_capacity(lastcommit::MAX_KEPT)
                .weigher(|k: &(Oid, String), v: &lastcommit::Found| {
                    let entries: usize = v.by_name.iter().map(|(name, c)| name.len() + 32 + lastcommit::kept_bytes(c)).sum();
                    (k.1.len() + entries + 128).min(u32::MAX as usize) as u32
                })
                .expire_after(lastcommit::Keep)
                .build(),
            highlighted: Cache::builder()
                .max_capacity(mib(128))
                .weigher(|_, v: &Arc<Vec<String>>| {
                    v.iter().map(|l| l.len() + 24).sum::<usize>().min(u32::MAX as usize) as u32
                })
                .build(),
            highlight_slots: Arc::new(tokio::sync::Semaphore::new(std::thread::available_parallelism().map_or(2, |n| n.get().div_ceil(2)))),
            texts: texts::Texts::new(),
            ref_names: Cache::builder()
                .max_capacity(mib(16))
                .weigher(|_, v: &Arc<keel_git::RefNames>| {
                    let bytes: usize = v.branches.iter().chain(&v.tags).map(|n| n.len() + 24).sum();
                    (bytes + 64).min(u32::MAX as usize) as u32
                })
                .build(),
            pull_commits: Cache::builder()
                .max_capacity(mib(16))
                .weigher(|_, v: &Arc<HashMap<Oid, i64>>| (v.capacity() * 32 + 64).min(u32::MAX as usize) as u32)
                .build(),
            last_commit_jobs: std::sync::Mutex::default(),
            last_commit_slots: Arc::new(tokio::sync::Semaphore::new(std::thread::available_parallelism().map_or(2, |n| n.get().div_ceil(2)))),
            last_commit_pages: Arc::new(tokio::sync::Semaphore::new(std::thread::available_parallelism().map_or(2, |n| n.get()))),
            history_turns: turns::Turns::new(turns::Limits::for_work(
                std::thread::available_parallelism().map_or(2, |n| n.get().div_ceil(2)),
                repo::HISTORY_WAIT,
            )),
            languages: Cache::new(10_000),
            submodules: Cache::builder()
                .max_capacity(mib(4))
                .weigher(|_, v: &Arc<HashMap<String, String>>| {
                    let bytes: usize = v.iter().map(|(path, address)| path.len() + address.len() + 64).sum();
                    (bytes + 64).min(u32::MAX as usize) as u32
                })
                .build(),
            latest_commits: Cache::builder()
                .max_capacity(mib(8))
                .weigher(|k: &(Oid, String), v: &Arc<CommitSummary>| (k.1.len() + lastcommit::kept_bytes(v) + 32).min(u32::MAX as usize) as u32)
                .build(),
            comparisons: changes::Comparisons::new(),
            blames: blame::kept(),
            scan_turns: turns::Turns::new(turns::Limits::for_work(
                std::thread::available_parallelism().map_or(2, |n| n.get().div_ceil(2)),
                search::SCAN_WAIT,
            )),

            unread: Cache::new(100_000),
            started: std::time::Instant::now(),
            storage: tokio::sync::Mutex::new(None),
            git_turns: turns::Turns::new(githttp::git_turns()),
            archive_turns: turns::Turns::new(archive::ARCHIVE_TURNS),
            upload_turns: turns::Turns::new(edit::UPLOAD_TURNS),
        }))
    }

    /// Updates the number next to the bell in page headers.
    pub(crate) async fn refresh_unread(&self, user_id: i64) -> AppResult<()> {
        let (unread, invitations) = self.core.inbox_counts(user_id).await?;
        self.unread.insert(user_id, unread + invitations);
        Ok(())
    }
}

/// Values every page template needs.
pub(crate) struct Page {
    pub title: String,
    pub site_name: String,
    pub viewer: Option<User>,
    pub registration_open: bool,
    pub css_url: &'static str,
    pub js_url: &'static str,
    pub icon_url: &'static str,
    /// The viewer's unread notifications.
    pub unread: i64,
    /// Whether the server sends email (password resets).
    pub mail_enabled: bool,
    /// The administrators' notice for every page.
    pub banner: String,
    /// `auto` (follow the system), `light` or `dark`.
    pub theme: &'static str,
    /// What the single sign-on provider is called, if there's one.
    pub sso_name: Option<String>,
    /// Whether the viewer has a password to confirm changes with (not
    /// accounts made with single sign-on, until they set one).
    pub has_password: bool,
    /// Whether the viewer has two-factor authentication enabled.
    pub totp_enabled: bool,
}

impl Page {
    pub fn new(state: &AppState, viewer: Option<User>, title: impl Into<String>) -> Self {
        Self {
            unread: viewer.as_ref().and_then(|v| state.unread.get(&v.id)).unwrap_or(0),
            theme: theme::current(viewer.as_ref()),
            sso_name: state.core.config.oidc.as_ref().map(|o| o.name.clone()),
            has_password: viewer.as_ref().is_none_or(User::has_password),
            totp_enabled: viewer.as_ref().is_some_and(|u| u.totp_enabled),
            mail_enabled: state.core.mail_enabled(),
            banner: state.core.site_settings().banner,
            title: title.into(),
            site_name: state.core.config.site_name.clone(),
            viewer,
            registration_open: state.core.registration_open(),
            css_url: state.assets.css_url,
            js_url: state.assets.js_url,
            icon_url: state.assets.icon_url,
        }
    }
}

pub fn router(state: AppState) -> Router {
    let finish = middleware::from_fn_with_state((state.core.clone(), Arc::new(Semaphore::new(MAX_ABANDONED))), finish_changes);
    let web = Router::new()
        .route("/", get(pages::home))
        .route("/login", get(pages::login_form).post(pages::login))
        .route("/login/2fa", get(twofactor::second_form).post(twofactor::second))
        .route("/settings/security", get(twofactor::security))
        .route("/settings/security/setup", post(twofactor::setup))
        .route("/settings/security/enable", post(twofactor::enable))
        .route("/settings/security/disable", post(twofactor::disable))
        .route("/settings/security/recovery", post(twofactor::recovery))
        .route("/settings/security/remove-access", post(twofactor::remove_access))
        .route("/register", get(pages::register_form).post(pages::register))
        .route("/logout", post(pages::logout))
        .route("/theme", post(theme::set))
        .route("/new", get(pages::new_repo_form).post(pages::new_repo))
        .route("/org/new", get(orgs::new_form).post(orgs::create))
        .route("/org/{org}/settings", get(orgs::settings))
        .route("/org/{org}/members", post(orgs::set_member))
        .route("/org/{org}/members/{user}/remove", post(orgs::remove_member))
        .route("/org/{org}/invitations/{id}/withdraw", post(orgs::withdraw_invitation))
        .route("/org/{org}/delete", post(orgs::delete))
        .route("/org/{org}/settings/hooks", get(hooks::org_index).post(hooks::org_create))
        .route("/org/{org}/settings/hooks/{id}", get(hooks::org_show).post(hooks::org_update))
        .route("/org/{org}/settings/hooks/{id}/delete", post(hooks::org_delete))
        .route("/org/{org}/settings/hooks/{id}/test", post(hooks::org_test))
        .route("/org/{org}/settings/hooks/{id}/deliveries/{delivery}/redeliver", post(hooks::org_redeliver))
        .route("/admin", get(admin::overview))
        .route("/admin/settings", post(admin::save_settings))
        .route("/admin/users", get(admin::users).post(admin::create_user))
        .route("/admin/users/invite", post(admin::invite_user))
        .route("/admin/system", get(system::system))
        .route("/admin/users/{id}/admin", post(admin::set_admin))
        .route("/admin/users/{id}/disable", post(admin::set_disabled))
        .route("/admin/users/{id}/delete", post(admin::delete_user))
        .route("/admin/users/{id}/2fa", post(admin::disable_two_factor))
        .route("/admin/repos", get(admin::repos))
        .route("/search", get(search::global))
        .route("/explore", get(explore::index))
        .route("/new/import", get(import::form).post(import::create))
        .route("/issues", get(issue_search::issues))
        .route("/pulls", get(issue_search::pulls))
        .route("/notifications", get(notifications::inbox))
        .route("/notifications/read", post(notifications::mark_all_read))
        .route("/notifications/issues/{id}/read", post(notifications::mark_read))
        .route("/notifications/invitations/decline", post(invitations::decline_all))
        .route("/notifications/invitations/{id}/accept", post(invitations::accept))
        .route("/notifications/invitations/{id}/decline", post(invitations::decline))
        .route("/settings", get(settings::index))
        .route("/settings/profile", get(profile::edit))
        .route("/settings/profile/avatar", post(profile::upload_avatar))
        .route("/settings/profile/avatar/delete", post(profile::remove_avatar))
        .route("/settings/profile/pins", post(profile::pins))
        .route("/settings/profile/about", post(profile::save_about))
        .route("/org/{org}/settings/profile", get(profile::edit_org))
        .route("/org/{org}/settings/profile/avatar", post(profile::upload_org_avatar))
        .route("/org/{org}/settings/profile/avatar/delete", post(profile::remove_org_avatar))
        .route("/org/{org}/settings/profile/pins", post(profile::org_pins))
        .route("/org/{org}/settings/profile/about", post(profile::save_org_about))
        .route("/avatars/{name}", get(profile::avatar))
        .route("/settings/account", get(settings::account))
        .route("/settings/account/email", post(settings::change_email))
        .route("/settings/account/commits", post(settings::commits))
        .route("/settings/account/password", post(settings::change_password))
        .route("/settings/account/verify", post(settings::send_verification))
        .route("/settings/notifications", get(settings::notifications).post(settings::save_notifications))
        .route("/login/oidc", get(oidc::start))
        .route("/login/oidc/callback", get(oidc::callback))
        .route("/settings/security/sso", post(oidc::link))
        .route("/settings/security/sso/delete", post(oidc::unlink))
        .route("/password/forgot", get(password::forgot_form).post(password::forgot))
        .route("/password/reset", get(password::reset_form).post(password::reset))
        .route("/email/verify", get(password::verify_form).post(password::verify))
        .route("/settings/keys", get(settings::keys).post(settings::add_key))
        .route("/settings/keys/{id}/delete", post(settings::delete_key))
        .route("/settings/gpg-keys", post(settings::add_gpg_key))
        .route("/settings/gpg-keys/{id}/delete", post(settings::delete_gpg_key))
        .route("/settings/tokens", get(settings::tokens).post(settings::create_token))
        .route("/settings/tokens/{id}/delete", post(settings::delete_token))
        .route("/static/{file}", get(assets::serve))
        .route("/favicon.ico", get(assets::favicon))
        .route("/{owner}", get(pages::user))
        .route("/{owner}/{repo}", get(repo::home))
        .route("/{owner}/{repo}/tree/{*rest}", get(repo::tree))
        .route("/{owner}/{repo}/blob/{*rest}", get(repo::blob))
        .route("/{owner}/{repo}/raw/{*rest}", get(repo::raw))
        .route("/{owner}/{repo}/blame/{*rest}", get(blame::blame))
        .route("/{owner}/{repo}/tree-list/{*rest}", get(file_view::tree_list))
        .route("/{owner}/{repo}/archive/{*rest}", get(archive::download))
        .route("/{owner}/{repo}/last-commits/{*rest}", get(repo::last_commits_json))
        .route("/{owner}/{repo}/commits", get(repo::commits_default))
        .route("/{owner}/{repo}/commits/{*rest}", get(repo::commits))
        .route("/{owner}/{repo}/commit/{sha}", get(repo::commit))
        .route("/{owner}/{repo}/branches", get(repo::refs))
        .route("/{owner}/{repo}/settings", get(repo::settings).post(repo::update_settings))
        .route("/{owner}/{repo}/delete", post(repo::delete))
        .route("/{owner}/{repo}/settings/unused", post(repo::delete_unused))
        .route("/{owner}/{repo}/rename", post(repo::rename))
        .route("/{owner}/{repo}/settings/mirror", post(repo::update_mirror))
        .route("/{owner}/{repo}/settings/mirror/stop", post(repo::stop_mirroring))
        .route("/{owner}/{repo}/mirror/sync", post(repo::sync_mirror))
        .route("/{owner}/{repo}/settings/push-mirrors", post(repo::add_push_mirror))
        .route("/{owner}/{repo}/settings/push-mirrors/{id}/push", post(repo::push_now))
        .route("/{owner}/{repo}/settings/push-mirrors/{id}/delete", post(repo::delete_push_mirror))
        .route("/{owner}/{repo}/settings/lfs-locks/{id}/unlock", post(repo::unlock_file))
        .route("/{owner}/{repo}/transfer", post(repo::transfer))
        .route("/{owner}/{repo}/archive", post(repo::archive))
        .route("/{owner}/{repo}/search", get(search::in_repo))
        .route("/{owner}/{repo}/pulls", get(pulls::list).post(pulls::create))
        .route("/{owner}/{repo}/compare", get(pulls::compare_index))
        .route("/{owner}/{repo}/compare/{*spec}", get(pulls::compare))
        .route("/{owner}/{repo}/graphs/contributors", get(insights::contributors))
        .route("/{owner}/{repo}/graphs/commit-activity", get(insights::commit_activity))
        .route("/{owner}/{repo}/pull/{number}", get(pulls::show))
        .route("/{owner}/{repo}/pull/{number}/commits", get(pulls::commits))
        .route("/{owner}/{repo}/pull/{number}/files", get(pulls::files))
        .route("/{owner}/{repo}/pull/{number}/base", get(pulls::base_form).post(pulls::set_base))
        .route("/{owner}/{repo}/pull/{number}/merge", post(pulls::merge))
        .route("/{owner}/{repo}/pull/{number}/delete", post(pulls::delete))
        .route("/{owner}/{repo}/pull/{number}/ready", post(pulls::ready))
        .route("/{owner}/{repo}/pull/{number}/draft", post(pulls::to_draft))
        .route("/{owner}/{repo}/pull/{number}/auto-merge", post(pulls::auto_merge))
        .route("/{owner}/{repo}/pull/{number}/auto-merge/disable", post(pulls::stop_auto_merge))
        .route("/{owner}/{repo}/pull/{number}/comments", post(pulls::inline_comment))
        .route("/{owner}/{repo}/pull/{number}/comments/{id}/reply", post(pulls::reply))
        .route("/{owner}/{repo}/pull/{number}/review", post(pulls::review))
        .route("/{owner}/{repo}/pull/{number}/reviews/{id}/dismiss", post(pulls::dismiss_review))
        .route("/{owner}/{repo}/watch", post(notifications::watch))
        .route("/{owner}/{repo}/star", post(stars::star))
        .route("/{owner}/{repo}/stargazers", get(stars::stargazers))
        .route("/{owner}/{repo}/issues/{number}/subscription", post(notifications::subscribe))
        .route("/{owner}/{repo}/settings/hooks", get(hooks::repo_index).post(hooks::repo_create))
        .route("/{owner}/{repo}/settings/hooks/{id}", get(hooks::repo_show).post(hooks::repo_update))
        .route("/{owner}/{repo}/settings/hooks/{id}/delete", post(hooks::repo_delete))
        .route("/{owner}/{repo}/settings/hooks/{id}/test", post(hooks::repo_test))
        .route("/{owner}/{repo}/settings/hooks/{id}/deliveries/{delivery}/redeliver", post(hooks::repo_redeliver))
        .route("/{owner}/{repo}/settings/branches", get(protection::index).post(protection::create))
        .route("/{owner}/{repo}/settings/keys", get(deploy_keys::index).post(deploy_keys::create))
        .route("/{owner}/{repo}/settings/keys/{id}/delete", post(deploy_keys::delete))
        .route("/{owner}/{repo}/settings/branches/{id}", post(protection::update))
        .route("/{owner}/{repo}/settings/branches/{id}/delete", post(protection::delete))
        .route("/{owner}/{repo}/milestones", get(milestones::index).post(milestones::create))
        .route("/{owner}/{repo}/milestones/new", get(milestones::new_form))
        .route("/{owner}/{repo}/milestones/{id}/edit", get(milestones::edit_form).post(milestones::update))
        .route("/{owner}/{repo}/milestones/{id}/state", post(milestones::set_state))
        .route("/{owner}/{repo}/milestones/{id}/delete", post(milestones::delete))
        .route("/{owner}/{repo}/issues/{number}/milestone", post(milestones::set_issue_milestone))
        .route("/{owner}/{repo}/issues/{number}/projects", post(projects::add_issue))
        .route("/{owner}/{repo}/projects", get(projects::index).post(projects::create))
        .route("/{owner}/{repo}/projects/new", get(projects::new_form))
        .route("/{owner}/{repo}/projects/{number}", get(projects::board))
        .route("/{owner}/{repo}/projects/{number}/edit", get(projects::edit_form).post(projects::edit))
        .route("/{owner}/{repo}/projects/{number}/state", post(projects::set_state))
        .route("/{owner}/{repo}/projects/{number}/delete", post(projects::delete))
        .route("/{owner}/{repo}/projects/{number}/columns", post(projects::add_column))
        .route("/{owner}/{repo}/projects/{number}/columns/{id}", post(projects::edit_column))
        .route("/{owner}/{repo}/projects/{number}/columns/{id}/move", post(projects::move_column))
        .route("/{owner}/{repo}/projects/{number}/columns/{id}/delete", post(projects::delete_column))
        .route("/{owner}/{repo}/projects/{number}/cards", post(projects::add_card))
        .route("/{owner}/{repo}/projects/{number}/cards/{id}/move", post(projects::move_card))
        .route("/{owner}/{repo}/projects/{number}/cards/{id}/note", post(projects::edit_note))
        .route("/{owner}/{repo}/projects/{number}/cards/{id}/delete", post(projects::delete_card))
        .route("/org/{org}/projects", get(projects::index).post(projects::create))
        .route("/org/{org}/projects/new", get(projects::new_form))
        .route("/org/{org}/projects/{number}", get(projects::board))
        .route("/org/{org}/projects/{number}/edit", get(projects::edit_form).post(projects::edit))
        .route("/org/{org}/projects/{number}/state", post(projects::set_state))
        .route("/org/{org}/projects/{number}/delete", post(projects::delete))
        .route("/org/{org}/projects/{number}/columns", post(projects::add_column))
        .route("/org/{org}/projects/{number}/columns/{id}", post(projects::edit_column))
        .route("/org/{org}/projects/{number}/columns/{id}/move", post(projects::move_column))
        .route("/org/{org}/projects/{number}/columns/{id}/delete", post(projects::delete_column))
        .route("/org/{org}/projects/{number}/cards", post(projects::add_card))
        .route("/org/{org}/projects/{number}/cards/{id}/move", post(projects::move_card))
        .route("/org/{org}/projects/{number}/cards/{id}/note", post(projects::edit_note))
        .route("/org/{org}/projects/{number}/cards/{id}/delete", post(projects::delete_card))
        .route("/{owner}/{repo}/issues/{number}/reviewers", post(labels::set_reviewers))
        .route("/{owner}/{repo}/pull/{number}/comments/{id}/apply", post(pulls::apply_suggestion))
        .route("/{owner}/{repo}/releases", get(releases::list).post(releases::create))
        .route("/{owner}/{repo}/releases/new", get(releases::new_form))
        .route("/{owner}/{repo}/releases/tag/{*tag}", get(releases::show))
        .route("/{owner}/{repo}/releases/download/{*rest}", get(releases::download))
        .route("/{owner}/{repo}/releases/{id}/edit", get(releases::edit_form).post(releases::update))
        .route("/{owner}/{repo}/releases/{id}/delete", post(releases::delete))
        .route(
            "/{owner}/{repo}/releases/{id}/assets",
            post(releases::upload).layer(DefaultBodyLimit::disable()),
        )
        .route("/{owner}/{repo}/releases/{id}/assets/{asset}/delete", post(releases::delete_asset))
        .route("/{owner}/{repo}/wiki", get(wiki::index).post(wiki::create).layer(DefaultBodyLimit::max(wiki::MAX_FORM)))
        .route("/{owner}/{repo}/wiki/_pages", get(wiki::pages))
        .route("/{owner}/{repo}/wiki/_new", get(wiki::new_form))
        .route("/{owner}/{repo}/wiki/_raw/{*path}", get(wiki::raw))
        .route("/{owner}/{repo}/wiki/{page}", get(wiki::show))
        .route(
            "/{owner}/{repo}/wiki/{page}/edit",
            get(wiki::edit_form).post(wiki::update).layer(DefaultBodyLimit::max(wiki::MAX_FORM)),
        )
        .route("/{owner}/{repo}/wiki/{page}/delete", post(wiki::delete))
        .route("/{owner}/{repo}/wiki/{page}/history", get(wiki::history))
        .route(
            "/{owner}/{repo}/edit/{*rest}",
            get(edit::edit_form).post(edit::save).layer(DefaultBodyLimit::max(edit::MAX_EDIT_FORM)),
        )
        .route(
            "/{owner}/{repo}/new/{*rest}",
            get(edit::new_form).post(edit::create).layer(DefaultBodyLimit::max(edit::MAX_EDIT_FORM)),
        )
        .route("/{owner}/{repo}/delete/{*rest}", get(edit::delete_form).post(edit::delete))
        .route(
            "/{owner}/{repo}/upload/{*rest}",
            get(edit::upload_form).post(edit::upload).layer(DefaultBodyLimit::max(edit::MAX_UPLOAD + 1024 * 1024)),
        )
        .route("/{owner}/{repo}/fork", get(forks::form).post(forks::create))
        .route("/{owner}/{repo}/forks", get(forks::list))
        .route("/{owner}/{repo}/labels", get(labels::index).post(labels::create))
        .route("/{owner}/{repo}/labels/{id}", post(labels::update))
        .route("/{owner}/{repo}/labels/{id}/delete", post(labels::delete))
        .route("/{owner}/{repo}/issues/{number}/labels", post(labels::set_issue_labels))
        .route("/{owner}/{repo}/issues/{number}/assignees", post(labels::set_assignees))
        .route("/{owner}/{repo}/issues", get(issues::list).post(issues::create))
        .route("/{owner}/{repo}/issues/new", get(issues::new_form))
        .route("/{owner}/{repo}/issues/{number}", get(issues::show))
        .route("/{owner}/{repo}/issues/{number}/edit", get(issues::edit_form).post(issues::edit))
        .route("/{owner}/{repo}/issues/{number}/comments", post(issues::comment))
        .route("/{owner}/{repo}/issues/{number}/reactions", post(issues::react))
        .route(
            "/{owner}/{repo}/issues/{number}/comments/{id}/edit",
            get(issues::edit_comment_form).post(issues::edit_comment),
        )
        .route("/{owner}/{repo}/issues/{number}/comments/{id}/delete", post(issues::delete_comment))
        .route("/{owner}/{repo}/collaborators", post(repo::set_collaborator))
        .route("/{owner}/{repo}/collaborators/{user}/remove", post(repo::remove_collaborator))
        .route("/{owner}/{repo}/invitations/{id}/withdraw", post(repo::withdraw_invitation))
        .method_not_allowed_fallback(|| async { AppError::NotAPage })
        .fallback(|| async { AppError::NotFound })
        .layer(middleware::from_fn_with_state(state.clone(), web_guard))
        .layer(finish.clone())
        .layer(compression());

    // Git traffic is already compressed and must not get browser headers.
    let git = Router::new()
        .route("/{owner}/{repo}/info/refs", get(githttp::info_refs))
        .route("/{owner}/{repo}/git-upload-pack", post(githttp::upload_pack))
        .route("/{owner}/{repo}/git-receive-pack", post(githttp::receive_pack))
        .route("/{owner}/{repo}/info/lfs/objects/batch", post(lfs::batch))
        .route("/{owner}/{repo}/info/lfs/objects/{oid}", get(lfs::download).put(lfs::upload))
        .route("/{owner}/{repo}/info/lfs/locks/verify", post(lfs::verify_locks))
        .route("/{owner}/{repo}/info/lfs/locks", get(lfs::list_locks).post(lfs::create_lock))
        .route("/{owner}/{repo}/info/lfs/locks/{id}/unlock", post(lfs::unlock))
        .route("/healthz", get(health))
        .route("/_image", get(images::image))
        .route("/metrics", get(metrics))
        .route("/signing-key.pub", get(signing_key))
        .layer(middleware::from_fn(no_sniffing));

    // The API authenticates with tokens only, so needs no CSRF check.
    let api = api::routes()
        .layer(middleware::from_fn_with_state(state.clone(), api_headers))
        .layer(finish)
        .layer(compression());

    web.merge(git)
        .merge(api)
        .layer(middleware::from_fn_with_state(state.clone(), track::track))
        .with_state(state)
        .layer(TraceLayer::new_for_http())
}

/// Changes that go on at once though nobody waits for them any more. With
/// more than this somebody does it on purpose, to have the server do more
/// than they keep connections open for.
const MAX_ABANDONED: usize = 100;

/// Goes on with requests that change something if the client goes away (a
/// second click, a closed tab): hyper then drops them at whatever they wait
/// for, which would leave a merge half done, say. Not for git, which leaves
/// nothing behind when it's stopped, and mustn't go on for nobody.
async fn finish_changes(State((core, abandoned)): State<(Core, Arc<Semaphore>)>, req: Request, next: Next) -> Response {
    if req.method() == Method::GET || req.method() == Method::HEAD {
        return next.run(req).await;
    }
    let turn = Arc::new(Mutex::new(None));
    let (held, change) = (turn.clone(), next.run(req));
    let task = core.follow_up(async move {
        let _held = held;
        change.await
    });
    let mut change = Change { task, abandoned, turn };
    match (&mut change.task).await {
        Ok(res) => res,
        Err(e) => AppError::from(e).into_response(),
    }
}

/// Dropped when it's done, or its client went away.
struct Change {
    task: tokio::task::JoinHandle<Response>,
    abandoned: Arc<Semaphore>,
    /// Goes back when the task ends.
    turn: Arc<Mutex<Option<OwnedSemaphorePermit>>>,
}

impl Drop for Change {
    fn drop(&mut self) {
        if self.task.is_finished() {
            return;
        }
        match self.abandoned.clone().try_acquire_owned() {
            Ok(turn) => *self.turn.lock().unwrap_or_else(|e| e.into_inner()) = Some(turn),
            Err(_) => self.task.abort(),
        }
    }
}

/// For git, Git LFS and the other endpoints without page headers: browsers
/// must take responses for what their content type says (some hold what
/// people pushed or uploaded), never guess a script or a page in them.
async fn no_sniffing(req: Request, next: Next) -> Response {
    let mut res = next.run(req).await;
    res.headers_mut().insert(header::X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    res
}

async fn api_headers(State(state): State<AppState>, req: Request, next: Next) -> Response {
    let mut res = next.run(req).await;
    let headers = res.headers_mut();
    headers.entry(header::X_CONTENT_TYPE_OPTIONS).or_insert(HeaderValue::from_static("nosniff"));
    headers.entry(header::CACHE_CONTROL).or_insert(HeaderValue::from_static("private, no-store"));
    if state.core.config.base_url.starts_with("https://") {
        headers
            .entry(header::STRICT_TRANSPORT_SECURITY)
            .or_insert(HeaderValue::from_static("max-age=31536000"));
    }
    res
}

/// Compresses pages and API responses as they're sent. Brotli's default
/// (quality 11) is meant for compressing files ahead of time and costs more
/// than rendering most pages; quality 4 is several times faster and still
/// smaller than gzip. Static files come compressed already (`assets`).
fn compression() -> CompressionLayer<And<SizeAbove, Text>> {
    CompressionLayer::new().quality(CompressionLevel::Precise(4)).compress_when(SizeAbove::new(32).and(Text))
}

/// Whether a response is text, going by its content type: pages, JSON,
/// feeds, SVG, raw text files. Only those are compressed. Archives
/// (`.tar.gz`, `.zip`), release files and other raw files are mostly
/// compressed already: doing it again costs time, makes them no smaller,
/// and takes the `Content-Length` browsers show a download's progress by.
#[derive(Clone, Copy)]
struct Text;

impl Predicate for Text {
    fn should_compress<B>(&self, response: &axum::http::Response<B>) -> bool
    where
        B: axum::body::HttpBody,
    {
        let kind = response.headers().get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).unwrap_or_default();
        is_text(kind)
    }
}

fn is_text(content_type: &str) -> bool {
    let kind = content_type.split(';').next().unwrap_or_default().trim().to_ascii_lowercase();
    kind.starts_with("text/") || kind.ends_with("json") || kind.ends_with("xml") || kind.ends_with("javascript")
}

/// Whether the request carries the configured metrics token
/// (`Authorization: Bearer …`).
fn has_metrics_token(state: &AppState, headers: &axum::http::HeaderMap) -> bool {
    let Some(token) = state.core.config.metrics_token.as_deref() else { return false };
    let given = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .unwrap_or_default();
    // Constant-time, so the token can't be guessed byte by byte.
    given.len() == token.len() && given.bytes().zip(token.bytes()).fold(0, |a, (x, y)| a | (x ^ y)) == 0
}

/// Prometheus metrics, for requests with the configured bearer token.
async fn metrics(State(state): State<AppState>, headers: axum::http::HeaderMap) -> Response {
    if state.core.config.metrics_token.is_none() {
        return StatusCode::NOT_FOUND.into_response();
    }
    if !has_metrics_token(&state, &headers) {
        return (StatusCode::UNAUTHORIZED, [(header::WWW_AUTHENTICATE, "Bearer")], "Unauthorized\n").into_response();
    }
    match state.core.metrics_text().await {
        Ok(text) => ([(header::CONTENT_TYPE, "text/plain; version=0.0.4; charset=utf-8")], text).into_response(),
        Err(e) => {
            tracing::error!("metrics: {e}");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

/// For monitoring and load balancers: 200 if the server can use its
/// database, 503 otherwise. The version and uptime only go to requests
/// with the metrics token: to others the version would say which known
/// vulnerabilities to try.
async fn health(State(state): State<AppState>, headers: axum::http::HeaderMap) -> Response {
    let database = state.core.database_ok().await;
    let mut body = serde_json::json!({ "status": if database { "ok" } else { "unavailable" } });
    if has_metrics_token(&state, &headers) {
        body["version"] = env!("CARGO_PKG_VERSION").into();
        body["database"] = database.into();
        body["uptime_seconds"] = state.started.elapsed().as_secs().into();
    }
    let status = if database { StatusCode::OK } else { StatusCode::SERVICE_UNAVAILABLE };
    (status, [(header::CACHE_CONTROL, "no-store")], axum::Json(body)).into_response()
}

/// The public key commits keel makes are signed with, for git's
/// `gpg.ssh.allowedSignersFile`.
async fn signing_key(State(state): State<AppState>) -> Response {
    let headers = [(header::CONTENT_TYPE, "text/plain; charset=utf-8")];
    (headers, format!("{}\n", state.core.signing_public_key())).into_response()
}

/// Security headers for HTML pages, plus CSRF protection: state-changing
/// requests must come from our own origin. Session cookies are also
/// `SameSite=Lax`, so this is defence in depth.
async fn web_guard(State(state): State<AppState>, req: Request, next: Next) -> Response {
    let safe = req.method() == Method::GET || req.method() == Method::HEAD;
    if !safe && !same_origin(&req, &state.core.config.base_url) {
        return (StatusCode::FORBIDDEN, "Cross-origin request blocked").into_response();
    }
    let (path, query, session) = if safe && req.uri().path().matches('/').count() >= 2 {
        (
            Some(req.uri().path().to_owned()),
            req.uri().query().map(str::to_owned),
            session::token_from(&state, req.headers()).map(str::to_owned),
        )
    } else {
        (None, None, None)
    };
    let kept = safe && !takes_secrets(req.uri().path());
    let theme = theme::from_cookie(req.headers());
    let mut res = theme::with_cookie(theme, unsaved::run(&state, req, next)).await;
    // Pages of renamed or transferred repositories move along.
    if let Some(path) = path
        && res.status() == StatusCode::NOT_FOUND
        && let Some(to) = moved(&state, &path, query.as_deref(), session.as_deref()).await
    {
        res = axum::response::Redirect::temporary(&to).into_response();
    }
    let headers = res.headers_mut();
    let defaults = [
        (
            header::CONTENT_SECURITY_POLICY,
            "default-src 'none'; style-src 'self'; script-src 'self'; connect-src 'self'; img-src 'self' data:; \
             form-action 'self'; frame-ancestors 'none'; base-uri 'none'",
        ),
        (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        (header::REFERRER_POLICY, "same-origin"),
        (header::X_FRAME_OPTIONS, "DENY"),
    ];
    for (name, value) in defaults {
        headers.entry(name).or_insert(HeaderValue::from_static(value));
    }
    if state.core.config.base_url.starts_with("https://") {
        headers
            .entry(header::STRICT_TRANSPORT_SECURITY)
            .or_insert(HeaderValue::from_static("max-age=31536000"));
    }
    // Whatever doesn't say otherwise may be for the viewer only: a cache in
    // front of keel must not give it to others. The browser may show it
    // again on Back, at once and with what was typed there, to the same
    // viewer (`app.js` sees to pages that the browser keeps whole).
    if !headers.contains_key(header::CACHE_CONTROL) {
        let cache = if kept { "private, no-cache" } else { "private, no-store" };
        headers.insert(header::CACHE_CONTROL, HeaderValue::from_static(cache));
        headers.append(header::VARY, HeaderValue::from_static("cookie"));
    }
    // Pages say which links may be loaded ahead of a click (`assets`).
    let is_html = headers.get(header::CONTENT_TYPE).is_some_and(|v| v.as_bytes().starts_with(b"text/html"));
    if is_html && let Ok(rules) = HeaderValue::from_str(&format!("\"{}\"", state.assets.rules_url)) {
        headers.insert("speculation-rules", rules);
    }
    res
}

/// Whether the page at `path` has fields for passwords, or may show a
/// secret: browsers aren't to keep those.
fn takes_secrets(path: &str) -> bool {
    let mut parts = path.trim_start_matches('/').split('/');
    let first = parts.next().unwrap_or_default();
    // `/settings/…`, `/{owner}/{repo}/settings/…` and `/org/{org}/settings/…`
    ["admin", "email", "login", "new", "password", "register", "settings"].contains(&first) || parts.nth(1) == Some("settings")
}

/// Where `path` is now if it's under the old name of a repository the
/// viewer can see.
async fn moved(state: &AppState, path: &str, query: Option<&str>, session: Option<&str>) -> Option<String> {
    let mut parts = path.trim_start_matches('/').splitn(3, '/');
    let (owner, name, rest) = (parts.next()?, parts.next()?, parts.next());
    let repo = state.core.repo_redirect(owner, name).await.ok()??;
    let viewer = match session {
        Some(token) => state.core.session_user(token).await.ok()?,
        None => None,
    };
    if state.core.access(&repo, viewer.as_ref()).await.ok()? == keel_core::Access::None {
        return None;
    }
    let mut to = format!("/{}/{}", repo.owner, repo.name);
    if let Some(rest) = rest {
        to.push('/');
        to.push_str(rest);
    }
    if let Some(q) = query {
        to.push('?');
        to.push_str(q);
    }
    Some(to)
}

/// Whether a state-changing request comes from one of our pages, going by
/// what browsers say about where requests come from: `Sec-Fetch-Site`
/// (current browsers), `Origin` (every POST) and, from older ones,
/// `Referer`. Requests that say nothing are refused: browsers that left all
/// of these out (or were made to, by a referrer policy) would otherwise get
/// through with the session cookie. Scripts use the API instead.
fn same_origin(req: &Request, base_url: &str) -> bool {
    let headers = req.headers();
    // Set by the browser itself, which pages can't change.
    let site = headers.get("sec-fetch-site").and_then(|h| h.to_str().ok());
    if site.is_some_and(|s| s != "same-origin" && s != "none") {
        return false;
    }
    let host = headers.get(header::HOST).and_then(|h| h.to_str().ok());
    let source = headers
        .get(header::ORIGIN)
        .or_else(|| headers.get(header::REFERER))
        .and_then(|h| h.to_str().ok());
    match (source, host) {
        // Neither header: only if `Sec-Fetch-Site` says same-origin (some
        // proxies and extensions strip `Origin` and `Referer`).
        (None, _) => site == Some("same-origin"),
        // Behind a reverse proxy, Host may differ from the public URL.
        (Some(source), _) if source == base_url || source.starts_with(&format!("{base_url}/")) => {
            true
        }
        // Behind TLS, a page on plain HTTP (where anyone on the way can
        // change it) doesn't count.
        (Some(source), Some(host)) => source.split_once("://").is_some_and(|(scheme, rest)| {
            (scheme == "https" || !base_url.starts_with("https://")) && rest.split('/').next() == Some(host)
        }),
        (Some(_), None) => false,
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A directory deleted when dropped.
    pub(crate) struct Scratch(pub std::path::PathBuf);

    impl Scratch {
        /// Not there yet. Each test takes another `name`.
        pub(crate) fn new(name: &str) -> Self {
            let dir = Self(std::env::temp_dir().join(format!("keel-{name}-{}", std::process::id())));
            let _ = std::fs::remove_dir_all(&dir.0);
            dir
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// A server's state in a scratch directory, with ada's public
    /// repository holding `files` on main.
    pub(crate) async fn scratch_state(name: &str, files: &[(&str, &str)]) -> (AppState, keel_core::Repo, Scratch) {
        let dir = Scratch::new(name);
        let core = Core::open(keel_core::Config { data_dir: dir.0.clone(), ..Default::default() }).await.unwrap();
        let ada = core.register("ada", "ada@example.com", "password1").await.unwrap();
        let repo = core.create_repo(&ada, "x", "", false).await.unwrap();
        let changes: Vec<_> = files.iter().map(|(path, text)| (*path, Some(text.as_bytes()))).collect();
        let who = keel_git::Identity::new("Ada", "ada@example.com");
        keel_git::GitRepo::open(&core.repo_path(&repo)).unwrap().commit_files("main", None, &changes, "files", &who).unwrap();
        (AppState::build(core), repo, dir)
    }

    /// What git prints in the bare repository `dir`, given `input`.
    pub(crate) fn git(dir: &std::path::Path, args: &[&str], input: &str) -> String {
        use std::io::Write;
        use std::process::{Command, Stdio};
        let who = ["GIT_AUTHOR_NAME", "GIT_AUTHOR_EMAIL", "GIT_COMMITTER_NAME", "GIT_COMMITTER_EMAIL"].map(|name| (name, "ada@example.com"));
        let git = Command::new("git").arg("--git-dir").arg(dir).args(args).envs(who).stdin(Stdio::piped()).stdout(Stdio::piped()).spawn();
        let mut git = git.unwrap();
        git.stdin.take().unwrap().write_all(input.as_bytes()).unwrap();
        let out = git.wait_with_output().unwrap();
        assert!(out.status.success(), "git {args:?}");
        String::from_utf8(out.stdout).unwrap().trim_end().to_owned()
    }

    /// Makes `main` a commit whose folders, `depth` deep, each have the same
    /// folder ten times, and the lowest ones a file ten times: a few small
    /// objects, and a number of files with `depth` zeros.
    pub(crate) fn endless(dir: &std::path::Path, depth: usize, content: &str) -> keel_git::Oid {
        let mut item = format!("100644 blob {}", git(dir, &["hash-object", "-w", "--stdin"], content));
        for _ in 0..depth {
            let list: String = (0..10).map(|i| format!("{item}\tf{i}\n")).collect();
            item = format!("040000 tree {}", git(dir, &["mktree"], &list));
        }
        let commit = git(dir, &["commit-tree", "-m", "endless", item.rsplit(' ').next().unwrap()], "");
        git(dir, &["update-ref", "refs/heads/main", &commit], "");
        commit.parse().unwrap()
    }

    /// The text of a page.
    pub(crate) async fn text(page: AppResult) -> String {
        let body = axum::body::to_bytes(page.unwrap().into_body(), usize::MAX).await.unwrap();
        String::from_utf8(body.to_vec()).unwrap()
    }

    /// The whole site, served from this machine.
    pub(crate) struct Site {
        pub state: AppState,
        _dir: Scratch,
    }

    impl Site {
        /// With accounts for ada, the administrator, and bob (`password1`).
        /// `configure` changes what it's started with.
        pub(crate) async fn start(name: &str, configure: impl FnOnce(&mut keel_core::Config)) -> Self {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base_url = format!("http://{}", listener.local_addr().unwrap());
            let dir = Scratch::new(name);
            let mut config = keel_core::Config { data_dir: dir.0.clone(), base_url, ..Default::default() };
            configure(&mut config);
            let state = AppState::build(Core::open(config).await.unwrap());
            for name in ["ada", "bob"] {
                state.core.register(name, &format!("{name}@example.com"), "password1").await.unwrap();
            }
            let app = router(state.clone());
            tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            Self { state, _dir: dir }
        }

        pub(crate) async fn user(&self, name: &str) -> User {
            self.state.core.user_by_name(name).await.unwrap().unwrap()
        }

        /// Somebody's browser, signed in to nothing.
        pub(crate) fn browser(&self) -> Browser {
            let client = reqwest::Client::builder().no_proxy().redirect(reqwest::redirect::Policy::none()).build().unwrap();
            Browser { base_url: self.state.core.config.base_url.clone(), client, cookies: Default::default(), on: "/".into() }
        }

        /// A browser signed in as `name`, who gave their password `ago`
        /// seconds ago.
        pub(crate) async fn signed_in(&self, name: &str, ago: i64) -> Browser {
            let mut browser = self.browser();
            let token = self.state.core.create_session(&self.user(name).await, Some(now() - ago)).await.unwrap();
            browser.cookies.insert("keel_session".into(), token);
            browser
        }
    }

    /// Keeps cookies, and says which page its requests come from. It
    /// doesn't follow redirects.
    pub(crate) struct Browser {
        base_url: String,
        client: reqwest::Client,
        pub cookies: std::collections::BTreeMap<String, String>,
        /// The page it shows: its path, or a whole address elsewhere.
        pub on: String,
    }

    pub(crate) struct Answer {
        pub status: u16,
        pub headers: axum::http::HeaderMap,
        pub text: String,
    }

    impl Answer {
        /// Where it redirects to.
        pub(crate) fn to(&self) -> &str {
            self.headers.get(header::LOCATION).map_or("", |to| to.to_str().unwrap())
        }

        /// What the first field `name` with a `value` has.
        #[track_caller]
        pub(crate) fn field(&self, name: &str) -> &str {
            let start = format!("name=\"{name}\" value=\"");
            let Some((_, rest)) = self.text.split_once(&start) else { panic!("no field {name} in {} {}", self.status, self.text) };
            rest.split('"').next().unwrap()
        }

        /// Whether it has all these `parts`; fails naming the first that's
        /// missing.
        #[track_caller]
        pub(crate) fn has(&self, parts: &[&str]) {
            for part in parts {
                assert!(self.text.contains(part), "no {part:?} in {} {}", self.status, self.text);
            }
        }
    }

    impl Browser {
        pub(crate) async fn get(&mut self, path: &str) -> Answer {
            let req = self.client.get(format!("{}{path}", self.base_url));
            self.send(req).await
        }

        pub(crate) async fn post(&mut self, path: &str, form: &[(&str, &str)]) -> Answer {
            let req = self.client.post(format!("{}{path}", self.base_url));
            self.send(req.header(header::ORIGIN, &self.base_url).form(form)).await
        }

        /// Sends a form with a file, in its field `file`.
        pub(crate) async fn upload(&mut self, path: &str, name: &str, content: &[u8]) -> Answer {
            self.upload_all(path, "file", &[(name, content)]).await
        }

        /// Sends a form with files, all in the same `field`.
        pub(crate) async fn upload_all(&mut self, path: &str, field: &str, files: &[(&str, &[u8])]) -> Answer {
            let parts: Vec<_> = files.iter().map(|&(name, content)| (field, name, content)).collect();
            self.upload_parts(path, &parts).await
        }

        /// Sends a form with `parts`: the name of the field, that of the
        /// file (of any, for other fields), and what's in it.
        pub(crate) async fn upload_parts(&mut self, path: &str, parts: &[(&str, &str, &[u8])]) -> Answer {
            let mut body = Vec::new();
            for (field, name, content) in parts {
                let head = format!("--x\r\nContent-Disposition: form-data; name=\"{field}\"; filename=\"{name}\"\r\n\r\n");
                body.extend_from_slice(&[head.as_bytes(), content, b"\r\n"].concat());
            }
            body.extend_from_slice(b"--x--\r\n");
            let req = self.client.post(format!("{}{path}", self.base_url)).header(header::ORIGIN, &self.base_url);
            self.send(req.header(header::CONTENT_TYPE, "multipart/form-data; boundary=x").body(body)).await
        }

        /// A request to the API with a token.
        pub(crate) async fn api(&mut self, method: Method, path: &str, token: &str, body: &serde_json::Value) -> Answer {
            let req = self.client.request(method, format!("{}/api/v1{path}", self.base_url)).bearer_auth(token);
            self.send(req.body(body.to_string())).await
        }

        async fn send(&mut self, req: reqwest::RequestBuilder) -> Answer {
            let cookies: Vec<String> = self.cookies.iter().map(|(name, value)| format!("{name}={value}")).collect();
            let from = if self.on.starts_with('/') { format!("{}{}", self.base_url, self.on) } else { self.on.clone() };
            let res = req.header(header::COOKIE, cookies.join("; ")).header(header::REFERER, from).send().await.unwrap();
            let (status, headers) = (res.status().as_u16(), res.headers().clone());
            for cookie in headers.get_all(header::SET_COOKIE) {
                let (name, rest) = cookie.to_str().unwrap().split_once('=').unwrap();
                match rest.contains("Max-Age=0") {
                    true => self.cookies.remove(name),
                    false => self.cookies.insert(name.to_owned(), rest.split(';').next().unwrap().to_owned()),
                };
            }
            Answer { status, headers, text: res.text().await.unwrap() }
        }
    }

    /// Nothing that a page's address leads to is kept by a cache in front of
    /// keel unless it says so. Browsers may keep pages for Back, but none
    /// with secrets or passwords.
    #[tokio::test]
    async fn caches() {
        let site = Site::start("caches", |_| {}).await;
        let ada = site.user("ada").await;
        site.state.core.create_repo(&ada, "x", "", true).await.unwrap();
        site.state.core.create_org(&ada, "team").await.unwrap();
        let mut browser = site.signed_in("ada", 0).await;
        let sent = |answer: &Answer, name| {
            let all = answer.headers.get_all(name).iter().map(|v| v.to_str().unwrap().to_owned());
            all.collect::<Vec<_>>().join(", ")
        };
        for path in ["/", "/ada", "/ada/x", "/ada/x/issues/new", "/team", "/nobody", "/robots.txt"] {
            let page = browser.get(path).await;
            assert_eq!(sent(&page, header::CACHE_CONTROL), "private, no-cache", "{path}");
            assert!(sent(&page, header::VARY).contains("cookie"), "{path}");
        }
        let secret = [
            "/settings", "/settings/tokens", "/settings/security", "/ada/x/settings", "/ada/x/settings/hooks", "/org/team/settings",
            "/admin/users", "/new", "/new/import", "/login", "/register", "/password/forgot", "/password/reset", "/email/verify",
        ];
        for path in secret {
            assert_eq!(sent(&browser.get(path).await, header::CACHE_CONTROL), "private, no-store", "{path}");
        }
        // Answers to forms aren't kept either.
        let page = browser.post("/ada/x/issues", &[("title", " ")]).await;
        assert_eq!(sent(&page, header::CACHE_CONTROL), "private, no-store");
        // What everybody gets doesn't depend on who asks.
        let style = browser.get(site.state.assets.css_url).await;
        assert!(sent(&style, header::CACHE_CONTROL).starts_with("public") && !sent(&style, header::VARY).contains("cookie"));
        // For the browser's Back, pages say whom they're for.
        browser.get("/ada/x").await.has(&[r#"<body data-viewer="ada""#]);
        site.browser().get("/explore").await.has(&[r#"<body data-viewer="""#]);
    }

    #[test]
    fn only_text_is_compressed() {
        for text in ["text/html; charset=utf-8", "application/json", "text/plain; charset=utf-8", "image/svg+xml", "application/atom+xml", "Text/CSS"] {
            assert!(is_text(text), "{text}");
        }
        for other in ["application/gzip", "application/zip", "application/octet-stream", "image/png", "application/pdf", ""] {
            assert!(!is_text(other), "{other}");
        }
    }

    /// What changes something is finished if the client goes away, unless
    /// that's done a lot, and a page isn't.
    #[tokio::test]
    async fn clients_that_go_away() {
        use std::time::Duration;
        use tokio::io::AsyncWriteExt;
        let (begun, mut beginnings) = tokio::sync::mpsc::unbounded_channel();
        let (done, mut ends) = tokio::sync::mpsc::unbounded_channel();
        let slow = move |method: Method| async move {
            begun.send(()).unwrap();
            tokio::time::sleep(Duration::from_millis(300)).await;
            done.send(method).unwrap();
        };
        let abandoned = Arc::new(Semaphore::new(1));
        let (state, _, _files) = scratch_state("clients that go away", &[("a", "a")]).await;
        let core = state.core.clone();
        let finish = middleware::from_fn_with_state((core.clone(), abandoned.clone()), finish_changes);
        let app = Router::new().route("/", get(slow.clone()).post(slow)).layer(finish);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let mut requests = async |methods: &[&str]| {
            for method in methods {
                let mut client = tokio::net::TcpStream::connect(address).await.unwrap();
                let request = format!("{method} / HTTP/1.1\r\nhost: x\r\ncontent-length: 0\r\n\r\n");
                client.write_all(request.as_bytes()).await.unwrap();
                beginnings.recv().await.unwrap();
            }
        };
        for _ in 0..2 {
            requests(&["GET", "POST", "POST", "GET"]).await;
            assert_eq!(ends.recv().await, Some(Method::POST));
            assert!(tokio::time::timeout(Duration::from_millis(400), ends.recv()).await.is_err(), "only one");
            assert_eq!(abandoned.available_permits(), 1);
        }
    }

    /// Addresses that only take forms say so, instead of an empty page.
    #[tokio::test]
    async fn not_pages() {
        let site = Site::start("not-pages", |_| ()).await;
        site.state.core.create_repo(&site.user("ada").await, "x", "", false).await.unwrap();
        let mut browser = site.browser();
        for path in ["/logout", "/ada/x/delete", "/ada/x/collaborators"] {
            let page = browser.get(path).await;
            assert_eq!(page.status, 405, "{path}");
            assert_eq!(page.headers[header::ALLOW], "POST");
            page.has(&["Not a page"]);
        }
        assert_eq!(browser.get("/ada/x/nothing/here").await.status, 404);
        assert_eq!(browser.post("/explore", &[]).await.status, 405);
    }

    #[test]
    fn origins() {
        let req = |host: &str, origin: Option<&str>| {
            let mut r = Request::builder().header(header::HOST, host);
            if let Some(o) = origin {
                r = r.header(header::ORIGIN, o);
            }
            r.body(axum::body::Body::empty()).unwrap()
        };
        let base = "https://git.example";
        assert!(!same_origin(&req("git.example", None), base), "no Origin, Referer or Sec-Fetch-Site");
        assert!(!same_origin(&req("git.example", Some("null")), base), "Origin: null (a hidden origin)");
        assert!(same_origin(&req("git.example", Some("https://git.example")), base));
        assert!(same_origin(&req("internal:3000", Some("https://internal:3000")), base), "behind a proxy");
        assert!(!same_origin(&req("git.example", Some("http://git.example")), base), "plain HTTP");
        assert!(!same_origin(&req("git.example", Some("https://evil.example")), base));
        assert!(same_origin(&req("localhost:3000", Some("http://localhost:3000")), "http://localhost:3000"));

        // `Sec-Fetch-Site` is checked first.
        let fetched = |site: &str, origin: Option<&str>| {
            let mut r = Request::builder().header(header::HOST, "git.example").header("sec-fetch-site", site);
            if let Some(o) = origin {
                r = r.header(header::ORIGIN, o);
            }
            same_origin(&r.body(axum::body::Body::empty()).unwrap(), base)
        };
        assert!(fetched("same-origin", Some("https://git.example")));
        assert!(fetched("same-origin", None), "Origin and Referer stripped by a proxy");
        assert!(!fetched("same-site", Some("https://git.example")), "a sibling subdomain");
        assert!(!fetched("cross-site", Some("https://git.example")));
        assert!(!fetched("none", None));
    }
}
