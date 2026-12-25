//! Pages outside a repository: home, sign in/up, profiles, settings.

use askama::Template;
use axum::Form;
use axum::extract::State;
use axum::http::{HeaderMap, header};
use axum::response::{IntoResponse, Redirect};
use keel_core::{Repo, User};
use serde::Deserialize;

use crate::error::{AppResult, html};
use crate::extract::{Path, Query};
use crate::render::{date, relative_time};
use crate::session::{self, SignedIn, Viewer, clear_cookie, known_from, next_or_back, safe_next, token_from};
use crate::{AppError, AppState, Page};

pub(crate) struct RepoCard {
    pub owner: String,
    pub name: String,
    pub description: String,
    pub is_private: bool,
    pub is_archived: bool,
    pub updated: String,
    pub topics: Vec<String>,
    pub stars: i64,
    /// The main language and its colour, where it's been worked out
    /// (cards of pinned repositories).
    pub language: Option<(&'static str, &'static str)>,
}

impl From<&Repo> for RepoCard {
    fn from(r: &Repo) -> Self {
        Self {
            owner: r.owner.clone(),
            name: r.name.clone(),
            description: r.description.clone(),
            is_private: r.is_private,
            is_archived: r.is_archived(),
            updated: relative_time(r.updated_at),
            topics: r.topics().map(str::to_owned).collect(),
            stars: r.stars,
            language: None,
        }
    }
}

pub(crate) fn cards(repos: &[Repo]) -> Vec<RepoCard> {
    repos.iter().map(RepoCard::from).collect()
}

#[derive(Template)]
#[template(path = "home.html")]
struct HomePage {
    page: Page,
    first_run: bool,
    mine: Vec<RepoCard>,
    /// There are more than those.
    more_mine: bool,
    recent: Vec<RepoCard>,
    feed: Vec<crate::feed::EventView>,
    older_url: Option<String>,
}

const FEED_PAGE: i64 = 30;
/// How many of somebody's repositories their home page lists.
const MINE_SHOWN: usize = 100;

#[derive(Deserialize)]
pub struct FeedQuery {
    /// Show events older than this one.
    before: Option<i64>,
}

pub async fn home(State(state): State<AppState>, Viewer(viewer): Viewer, Query(q): Query<FeedQuery>) -> AppResult {
    let mut mine = match &viewer {
        Some(u) => cards(&state.core.repos_for(u, MINE_SHOWN as i64 + 1).await?),
        None => Vec::new(),
    };
    let more_mine = mine.len() > MINE_SHOWN;
    mine.truncate(MINE_SHOWN);
    let (feed, older_url) = match &viewer {
        Some(u) => {
            let mut events = state.core.feed(u, q.before, FEED_PAGE + 1).await?;
            let more = events.len() as i64 > FEED_PAGE;
            events.truncate(FEED_PAGE as usize);
            let older = more.then(|| format!("/?before={}", events.last().map_or(0, |e| e.id)));
            (events.iter().map(crate::feed::view).collect(), older)
        }
        None => (Vec::new(), None),
    };
    let recent = cards(&state.core.recent_public_repos(30).await?);
    let first_run = !state.core.has_users().await?;
    let site = state.core.config.site_name.clone();
    html(HomePage {
        page: Page::new(&state, viewer, site),
        first_run,
        mine,
        more_mine,
        recent,
        feed,
        older_url,
    })
}

#[derive(Template)]
#[template(path = "login.html")]
struct LoginPage {
    page: Page,
    error: Option<String>,
    login: String,
    next: String,
}

#[derive(Deserialize)]
pub struct NextQuery {
    next: Option<String>,
}

pub async fn login_form(
    State(state): State<AppState>,
    Viewer(viewer): Viewer,
    headers: HeaderMap,
    Query(q): Query<NextQuery>,
) -> AppResult {
    let next = next_or_back(&state, &headers, q.next.as_deref());
    if viewer.is_some() {
        return Ok(Redirect::to(&next).into_response());
    }
    html(LoginPage {
        page: Page::new(&state, None, "Sign in"),
        error: None,
        login: String::new(),
        next,
    })
}

#[derive(Deserialize)]
pub struct LoginForm {
    login: String,
    password: String,
    next: Option<String>,
}

pub async fn login(State(state): State<AppState>, headers: HeaderMap, Form(f): Form<LoginForm>) -> AppResult {
    let next = safe_next(f.next.as_deref());
    let error = match state.core.authenticate_from(known_from(&state, &headers), &f.login, &f.password).await {
        Ok(Some(user)) => return crate::twofactor::sign_in(&state, &user, Some(crate::now()), &next).await,
        Ok(None) => "Incorrect username or password.".to_owned(),
        // Too many wrong passwords, or too many sign-ins at once; the
        // message says what to do.
        Err(keel_core::Error::Invalid(msg)) => msg,
        Err(e) => return Err(e.into()),
    };
    html(LoginPage {
        page: Page::new(&state, None, "Sign in"),
        error: Some(error),
        login: f.login,
        next,
    })
}

pub async fn logout(State(state): State<AppState>, headers: HeaderMap) -> AppResult {
    if let Some(token) = token_from(&state, &headers) {
        state.core.delete_session(token).await?;
    }
    Ok(([(header::SET_COOKIE, clear_cookie(&state))], Redirect::to("/")).into_response())
}

#[derive(Template)]
#[template(path = "register.html")]
struct RegisterPage {
    page: Page,
    error: Option<String>,
    username: String,
    email: String,
    first_user: bool,
    /// The first account needs the setup code from the server's log.
    needs_code: bool,
    allowed: bool,
    next: String,
}

async fn register_page(
    state: &AppState,
    error: Option<String>,
    username: String,
    email: String,
    next: String,
) -> AppResult {
    let first_user = !state.core.has_users().await?;
    html(RegisterPage {
        page: Page::new(state, None, "Create an account"),
        error,
        username,
        email,
        first_user,
        needs_code: state.core.setup_code().await?.is_some(),
        allowed: first_user || state.core.registration_open(),
        next,
    })
}

pub async fn register_form(
    State(state): State<AppState>,
    Viewer(viewer): Viewer,
    headers: HeaderMap,
    Query(q): Query<NextQuery>,
) -> AppResult {
    let next = next_or_back(&state, &headers, q.next.as_deref());
    if viewer.is_some() {
        return Ok(Redirect::to(&next).into_response());
    }
    register_page(&state, None, String::new(), String::new(), next).await
}

#[derive(Deserialize)]
pub struct RegisterForm {
    username: String,
    email: String,
    password: String,
    /// For the first account.
    #[serde(default)]
    setup_code: String,
    next: Option<String>,
}

pub async fn register(State(state): State<AppState>, Form(f): Form<RegisterForm>) -> AppResult {
    let next = safe_next(f.next.as_deref());
    match state.core.register_with_code(f.username.trim(), &f.email, &f.password, &f.setup_code).await {
        Ok(user) => {
            state.core.send_verification(&user).await?;
            Ok(session::start(&state, &user, Some(crate::now()), &next).await?)
        }
        Err(keel_core::Error::Invalid(msg)) => {
            register_page(&state, Some(msg), f.username, f.email, next).await
        }
        Err(e) => Err(e.into()),
    }
}

#[derive(Template)]
#[template(path = "new_repo.html")]
struct NewRepoPage {
    page: Page,
    error: Option<String>,
    /// Possible owners: the user, then their organizations.
    owners: Vec<String>,
    owner: String,
    name: String,
    description: String,
    is_private: bool,
    mirror_url: String,
    mirror_username: String,
    mirror_interval: i64,
    intervals: &'static [(i64, &'static str)],
    /// Templates to start from, as `owner/name`, and the one chosen.
    templates: Vec<String>,
    template: String,
    all_branches: bool,
}

/// How often a new mirror syncs, unless another interval is chosen: every
/// eight hours.
const MIRROR_INTERVAL: i64 = 8 * 3600;

/// Templates `user` can start from, as `owner/name`.
async fn template_names(state: &AppState, user: &User) -> AppResult<Vec<String>> {
    Ok(state.core.templates(user).await?.into_iter().map(|t| format!("{}/{}", t.owner, t.name)).collect())
}

pub(crate) async fn possible_owners(state: &AppState, user: &User) -> AppResult<Vec<String>> {
    let mut owners = vec![user.username.clone()];
    owners.extend(state.core.orgs_of(user.id).await?.into_iter().map(|(o, _)| o.username));
    Ok(owners)
}

#[derive(Deserialize)]
pub struct OwnerQuery {
    owner: Option<String>,
    /// `owner/name` of a template to start from.
    template: Option<String>,
}

pub async fn new_repo_form(
    State(state): State<AppState>,
    SignedIn(user): SignedIn,
    Query(q): Query<OwnerQuery>,
) -> AppResult {
    let owners = possible_owners(&state, &user).await?;
    let owner = q
        .owner
        .and_then(|o| owners.iter().find(|x| x.eq_ignore_ascii_case(&o)).cloned())
        .unwrap_or_else(|| user.username.clone());
    let templates = template_names(&state, &user).await?;
    let template = q
        .template
        .and_then(|t| templates.iter().find(|x| x.eq_ignore_ascii_case(&t)).cloned())
        .unwrap_or_default();
    html(NewRepoPage {
        page: Page::new(&state, Some(user), "New repository"),
        error: None,
        owners,
        owner,
        name: String::new(),
        description: String::new(),
        is_private: false,
        mirror_url: String::new(),
        mirror_username: String::new(),
        mirror_interval: MIRROR_INTERVAL,
        intervals: keel_core::MIRROR_INTERVALS,
        templates,
        template,
        all_branches: false,
    })
}

#[derive(Clone, Deserialize)]
pub struct NewRepoForm {
    owner: Option<String>,
    name: String,
    #[serde(default)]
    description: String,
    private: Option<String>,
    #[serde(default)]
    mirror_url: String,
    #[serde(default)]
    mirror_username: String,
    #[serde(default)]
    mirror_password: String,
    mirror_interval: Option<i64>,
    #[serde(default)]
    template: String,
    all_branches: Option<String>,
}

pub async fn new_repo(
    State(state): State<AppState>,
    SignedIn(user): SignedIn,
    Form(f): Form<NewRepoForm>,
) -> AppResult {
    let is_private = f.private.is_some();
    let owner = match f.owner.as_deref() {
        Some(name) if !name.eq_ignore_ascii_case(&user.username) => {
            state.core.user_by_name(name).await?.ok_or(AppError::NotFound)?
        }
        _ => user.clone(),
    };
    if !state.core.can_create_repo_in(&owner, &user).await? {
        return Err(AppError::Forbidden);
    }
    let template = match f.template.split_once('/') {
        Some((o, n)) => {
            let t = state.core.repo(o, n).await?.ok_or(AppError::NotFound)?;
            if !t.is_template || state.core.access(&t, Some(&user)).await? == keel_core::Access::None {
                return Err(AppError::NotFound);
            }
            Some(t)
        }
        None => None,
    };
    let core = &state.core;
    let created = async {
        let repo = if let Some(template) = &template {
            if !f.mirror_url.trim().is_empty() {
                return Err(keel_core::Error::Invalid("Choose either a template or a repository to mirror.".into()));
            }
            let all = f.all_branches.is_some();
            core.generate_repo(template, &user, &owner, &f.name, &f.description, is_private, all).await?
        } else if f.mirror_url.trim().is_empty() {
            core.create_repo(&owner, &f.name, &f.description, is_private).await?
        } else {
            let interval = f.mirror_interval.unwrap_or(MIRROR_INTERVAL);
            let (url, username, password) = (&f.mirror_url, &f.mirror_username, &f.mirror_password);
            core.create_mirror(&owner, &f.name, &f.description, is_private, url, username, password, interval).await?
        };
        // People watch repositories they create (also in organizations).
        core.set_watching(user.id, repo.id, true).await?;
        core.repo_created_event(&repo, &user).await?;
        Ok(repo)
    };
    match created.await {
        Ok(repo) => Ok(Redirect::to(&format!("/{}/{}", repo.owner, repo.name)).into_response()),
        Err(keel_core::Error::Invalid(msg) | keel_core::Error::Busy(msg)) => html(NewRepoPage {
            owners: possible_owners(&state, &user).await?,
            templates: template_names(&state, &user).await?,
            owner: owner.username,
            page: Page::new(&state, Some(user), "New repository"),
            error: Some(msg),
            name: f.name,
            description: f.description,
            is_private,
            mirror_url: f.mirror_url,
            mirror_username: f.mirror_username,
            mirror_interval: f.mirror_interval.unwrap_or(MIRROR_INTERVAL),
            intervals: keel_core::MIRROR_INTERVALS,
            template: f.template,
            all_branches: f.all_branches.is_some(),
        }),
        Err(e) => Err(e.into()),
    }
}

#[derive(Template)]
#[template(path = "user.html")]
struct UserPage {
    page: Page,
    username: String,
    profile: keel_core::Profile,
    /// The website without its scheme, to show.
    website_label: String,
    joined: String,
    is_self: bool,
    orgs: Vec<String>,
    avatar_version: i64,
    /// `overview`, `repositories` or `stars`.
    tab: &'static str,
    repo_count: usize,
    star_count: i64,
    /// Overview: pinned repositories, or their most starred ones.
    showcase: Vec<RepoCard>,
    showcase_pinned: bool,
    calendar: String,
    contributions: i64,
    activity: Vec<crate::feed::EventView>,
    /// Repositories tab.
    repos: Vec<RepoCard>,
    filter: RepoFilter,
    /// Stars tab.
    starred: Vec<RepoCard>,
    newer_url: Option<String>,
    older_url: Option<String>,
}

/// Shown when nothing is pinned.
const POPULAR: usize = 6;

const STARRED_PAGE: i64 = 30;
/// Repositories on each page of a profile's Repositories tab.
const REPOS_PAGE: usize = 30;

#[derive(Deserialize)]
pub struct ProfileQuery {
    pub(crate) tab: Option<String>,
    page: Option<i64>,
    /// The Repositories tab: find by name or description, …
    q: Option<String>,
    /// … only some (`sources`, `forks`, `archived`, `templates`), …
    #[serde(rename = "type")]
    kind: Option<String>,
    /// … in this order (`updated`, `name`, `stars`).
    sort: Option<String>,
}

impl ProfileQuery {
    /// From 1.
    pub(crate) fn page_no(&self) -> i64 {
        self.page.unwrap_or(1).clamp(1, 100_000)
    }
}

/// The search above a profile's repositories.
pub(crate) struct RepoFilter {
    pub q: String,
    pub kind: &'static str,
    pub sort: &'static str,
    pub kinds: &'static [(&'static str, &'static str)],
    pub sorts: &'static [(&'static str, &'static str)],
}

const REPO_KINDS: &[(&str, &str)] =
    &[("all", "All"), ("sources", "Sources"), ("forks", "Forks"), ("archived", "Archived"), ("templates", "Templates")];
const REPO_SORTS: &[(&str, &str)] = &[("updated", "Last updated"), ("name", "Name"), ("stars", "Stars")];

impl RepoFilter {
    pub(crate) fn from_query(q: &ProfileQuery) -> Self {
        let pick = |options: &'static [(&'static str, &'static str)], value: Option<&str>| {
            options.iter().find(|(v, _)| Some(*v) == value).unwrap_or(&options[0]).0
        };
        Self {
            q: q.q.as_deref().unwrap_or_default().trim().to_owned(),
            kind: pick(REPO_KINDS, q.kind.as_deref()),
            sort: pick(REPO_SORTS, q.sort.as_deref()),
            kinds: REPO_KINDS,
            sorts: REPO_SORTS,
        }
    }

    /// Something narrows the list.
    pub(crate) fn narrowed(&self) -> bool {
        !self.q.is_empty() || self.kind != "all"
    }

    pub(crate) fn apply(&self, repos: &mut Vec<Repo>) {
        let q = self.q.to_lowercase();
        repos.retain(|r| {
            let kind = match self.kind {
                "sources" => r.forked_from.is_none(),
                "forks" => r.forked_from.is_some(),
                "archived" => r.is_archived(),
                "templates" => r.is_template,
                _ => true,
            };
            kind && (q.is_empty()
                || r.name.to_lowercase().contains(&q)
                || r.description.to_lowercase().contains(&q)
                || r.topics().any(|t| t == q))
        });
        match self.sort {
            "name" => repos.sort_by_key(|r| r.name.to_lowercase()),
            "stars" => repos.sort_by(|a, b| b.stars.cmp(&a.stars).then(b.updated_at.cmp(&a.updated_at))),
            _ => repos.sort_by_key(|r| std::cmp::Reverse(r.updated_at)),
        }
    }

    /// The cards on page `page_no` of those of `owner`'s `repos` that fit,
    /// and the addresses of the page before it and the one after it.
    pub(crate) async fn page(
        &self,
        state: &AppState,
        owner: &str,
        mut repos: Vec<Repo>,
        page_no: i64,
    ) -> AppResult<(Vec<RepoCard>, Option<String>, Option<String>)> {
        self.apply(&mut repos);
        let start = (page_no as usize - 1) * REPOS_PAGE;
        let more = repos.len() > start + REPOS_PAGE;
        let shown: Vec<Repo> = repos.into_iter().skip(start).take(REPOS_PAGE).collect();
        let url = |n: i64| {
            let mut query = form_urlencoded::Serializer::new(String::new());
            query.append_pair("tab", "repositories");
            for (name, value, usual) in [("q", self.q.as_str(), ""), ("type", self.kind, "all"), ("sort", self.sort, "updated")] {
                if value != usual {
                    query.append_pair(name, value);
                }
            }
            format!("/{owner}?{}", query.append_pair("page", &n.to_string()).finish())
        };
        Ok((
            crate::profile::cards_with_languages(state, &shown, crate::orgs::LANGUAGE_SAMPLE).await,
            (page_no > 1).then(|| url(page_no - 1)),
            more.then(|| url(page_no + 1)),
        ))
    }
}

pub async fn user(
    State(state): State<AppState>,
    Viewer(viewer): Viewer,
    Path(owner): Path<String>,
    Query(q): Query<ProfileQuery>,
) -> AppResult {
    // Nobody can have that name: it stands for all accounts that were deleted.
    if owner == "ghost" {
        let text = "Accounts that were deleted are called “ghost” wherever something they wrote or did is still shown.";
        return crate::password::message(&state, viewer, "Deleted accounts", text, ("/", "Home page"));
    }
    let user = state.core.user_by_name(&owner).await?.ok_or(AppError::NotFound)?;
    if user.username != owner {
        return Ok(Redirect::permanent(&format!("/{}", user.username)).into_response());
    }
    if user.is_org() {
        return crate::orgs::profile(&state, viewer, user, &q).await;
    }
    let repos = state.core.repos_of(user.id, viewer.as_ref()).await?;
    let orgs = state.core.orgs_of(user.id).await?.into_iter().map(|(o, _)| o.username).collect();
    let tab = match q.tab.as_deref() {
        Some("repositories") => "repositories",
        Some("stars") => "stars",
        _ => "overview",
    };
    let page_no = q.page_no();
    let profile = state.core.profile(user.id).await?;
    let mut page = UserPage {
        website_label: crate::orgs::website_label(&profile.website),
        profile,
        avatar_version: user.avatar_version,
        star_count: state.core.starred_count(user.id, viewer.as_ref()).await?,
        repo_count: repos.len(),
        is_self: viewer.as_ref().is_some_and(|v| v.id == user.id),
        joined: date(user.created_at),
        username: user.username.clone(),
        orgs,
        tab,
        showcase: Vec::new(),
        showcase_pinned: false,
        calendar: String::new(),
        contributions: 0,
        activity: Vec::new(),
        repos: Vec::new(),
        starred: Vec::new(),
        newer_url: None,
        older_url: None,
        filter: RepoFilter::from_query(&q),
        page: Page::new(&state, viewer.clone(), user.username.clone()),
    };
    match tab {
        "repositories" => {
            (page.repos, page.newer_url, page.older_url) = page.filter.page(&state, &user.username, repos, page_no).await?;
        }
        "stars" => {
            let mut starred = state.core.starred_repos(user.id, viewer.as_ref(), page_no.saturating_sub(1).saturating_mul(STARRED_PAGE), STARRED_PAGE + 1).await?;
            let more = starred.len() as i64 > STARRED_PAGE;
            starred.truncate(STARRED_PAGE as usize);
            page.starred = cards(&starred);
            let tab_url = format!("/{}?tab=stars", user.username);
            page.newer_url = (page_no > 1).then(|| format!("{tab_url}&page={}", page_no - 1));
            page.older_url = more.then(|| format!("{tab_url}&page={}", page_no + 1));
        }
        _ => {
            page.showcase = crate::profile::pinned_cards(&state, &user, viewer.as_ref()).await?;
            page.showcase_pinned = !page.showcase.is_empty();
            if page.showcase.is_empty() {
                let mut popular = repos;
                popular.retain(|r| !r.is_archived() && r.forked_from.is_none());
                popular.sort_by(|a, b| b.stars.cmp(&a.stars).then(b.updated_at.cmp(&a.updated_at)));
                popular.truncate(POPULAR);
                page.showcase = crate::profile::showcase(&state, &popular).await;
            }
            let counts = state.core.contributions(user.id, viewer.as_ref()).await?;
            (page.calendar, page.contributions) = crate::calendar::calendar(&counts, keel_core::day_of(crate::now()));
            page.activity = state.core.user_events(user.id, viewer.as_ref(), None, 20).await?.iter().map(crate::feed::view).collect();
        }
    }
    html(page)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn repo(name: &str, stars: i64, updated_at: i64) -> Repo {
        Repo {
            id: 0,
            owner_id: 0,
            owner: "acme".into(),
            name: name.into(),
            description: String::new(),
            is_private: false,
            created_at: 0,
            updated_at,
            forked_from: None,
            topic_names: String::new(),
            stars,
            is_template: false,
            template_id: None,
            archived_at: None,
        }
    }

    fn query(q: &str, kind: &str, sort: &str) -> ProfileQuery {
        let some = |s: &str| (!s.is_empty()).then(|| s.to_owned());
        ProfileQuery { tab: None, page: None, q: some(q), kind: some(kind), sort: some(sort) }
    }

    #[test]
    fn repository_filter() {
        let mut fork = repo("Engine-fork", 9, 1);
        fork.forked_from = Some(1);
        let mut docs = repo("docs", 2, 3);
        docs.topic_names = "engine web".into();
        let all = vec![repo("engine", 5, 2), fork, docs, repo("web", 0, 4)];
        let names = |q: ProfileQuery| {
            let filter = RepoFilter::from_query(&q);
            let mut repos = all.clone();
            filter.apply(&mut repos);
            repos.into_iter().map(|r| r.name).collect::<Vec<_>>()
        };
        assert_eq!(names(query("", "", "")), ["web", "docs", "engine", "Engine-fork"], "recently updated first");
        assert_eq!(names(query("ENGINE", "", "name")), ["docs", "engine", "Engine-fork"], "names, and topics exactly");
        assert_eq!(names(query("", "sources", "stars")), ["engine", "docs", "web"]);
        assert_eq!(names(query("", "forks", "")), ["Engine-fork"]);
        let odd = RepoFilter::from_query(&query(" ", "nonsense", "nonsense"));
        assert!(!odd.narrowed() && odd.kind == "all" && odd.sort == "updated");
    }

    /// Who can see a private repository depends on its owner, which people in
    /// an organization choose. The name has a label of its own next to that.
    #[tokio::test]
    async fn new_repositories_of_organizations() {
        let site = crate::tests::Site::start("new-repos", |_| ()).await;
        let mut browser = site.signed_in("bob", 0).await;
        browser.get("/new").await.has(&["Only you and people you add can see it.</span>"]);
        site.state.core.create_org(&site.user("bob").await, "acme").await.unwrap();
        browser.get("/new").await.has(&["Only you and people you add can see it; in an organization, all of its members.</span>"]);
        let repo = site.state.core.create_repo(&site.user("ada").await, "x", "", false).await.unwrap();
        for page in ["/new", "/new/import", &format!("/{}/{}/fork", repo.owner, repo.name)] {
            browser.get(page).await.has(&["<select name=\"owner\" aria-label=\"Owner\"", "aria-label=\"Repository name\""]);
        }
        // Links to deleted accounts say what that is.
        let page = browser.get("/ghost").await;
        assert_eq!(page.status, 200);
        page.has(&["Accounts that were deleted are called “ghost”"]);
    }

    /// Profiles and organizations show their repositories in pages, which
    /// keep the search.
    #[tokio::test]
    async fn repositories_in_pages() {
        let site = crate::tests::Site::start("repopages", |_| ()).await;
        let core = &site.state.core;
        let ada = site.user("ada").await;
        let org = core.create_org(&ada, "acme").await.unwrap();
        for owner in [&ada, &org] {
            for i in 0..=REPOS_PAGE {
                core.create_repo(owner, &format!("tool-{i:02}"), "", false).await.unwrap();
            }
            core.create_repo(owner, "a-tool", "", true).await.unwrap();
            core.create_repo(owner, "other", "", false).await.unwrap();
        }
        let mut browser = site.browser();
        for owner in ["ada", "acme"] {
            let shown = |text: &str| {
                let start = format!(r#"href="/{owner}/"#);
                let mut names: Vec<String> = text.split(&start).skip(1).map(|p| p.split('"').next().unwrap().to_owned()).collect();
                names.retain(|n| n.contains("tool") && !n.contains('/'));
                names
            };
            let all: Vec<String> = (0..=REPOS_PAGE).map(|i| format!("tool-{i:02}")).collect();
            let first = browser.get(&format!("/{owner}?tab=repositories&q=tool&type=sources&sort=name")).await;
            let link = |n| format!(r#"href="/{owner}?tab=repositories&#38;q=tool&#38;type=sources&#38;sort=name&#38;page={n}""#);
            first.has(&[&link(2), "Next →", r#"Repositories <span class="count">32</span>"#]);
            assert!(!first.text.contains("← Previous"));
            assert_eq!(shown(&first.text), all[..REPOS_PAGE]);
            let second = browser.get(&format!("/{owner}?tab=repositories&q=tool&type=sources&sort=name&page=2")).await;
            second.has(&[&link(1), "← Previous"]);
            assert!(!second.text.contains("Next →"));
            assert_eq!(shown(&second.text), all[REPOS_PAGE..]);
            // What's usual isn't in the links, and a page is no search.
            browser.get(&format!("/{owner}?tab=repositories")).await.has(&[&format!(r#"href="/{owner}?tab=repositories&#38;page=2""#)]);
            let few = browser.get(&format!("/{owner}?tab=repositories&q=other")).await;
            assert!(!few.text.contains("Next →") && !few.text.contains("← Previous"));
        }
    }
}
