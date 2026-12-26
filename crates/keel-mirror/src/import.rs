//! Imports repositories from GitHub and Gitea: the API client, and turning
//! what it returns into what `keel_core::imports` stores.
//!
//! A source can have far more issues and comments than fit in memory, so
//! they are read and stored page by page. What's needed in another order
//! than it comes in is put aside in a file until then.

use std::collections::HashSet;
use std::marker::PhantomData;
use std::os::unix::fs::FileExt;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use keel_core::{
    Core, Import, ImportService, ImportedComment, ImportedIssue, ImportedLabel, ImportedMilestone, ImportedPull,
    ImportedRelease, MirrorRemote, Release, Repo, User, file_bytes, sentence,
};
use serde::de::{DeserializeOwned, IgnoredAny};
use serde::{Deserialize, Serialize};

use crate::json::{List, flag, number, text, time};
use crate::{Clock, DELETED, TempFile, ask, lfs, message, read_capped, save, why};

/// The most pages read of a list.
const MAX_PAGES: u64 = 4000;
/// The most items on one: more than anybody is asked for.
const MAX_ITEMS: usize = 300;
/// Most bytes one response of the source's API may have. (A page of GitHub's
/// takes some MiB if there are long texts on it.)
const MAX_ANSWER: usize = 32 << 20;
/// Most bytes of all API responses of one import together.
const MAX_ANSWERS: u64 = 2 << 30;
/// Most bytes of texts that one import stores.
const MAX_TEXTS: usize = if cfg!(test) { 1 << 20 } else { 256 << 20 };
/// The list of the comments on all issues and pull requests.
const COMMENTS: &str = "/issues/comments";
/// What each issue, comment or release counts as besides its text.
const EACH: usize = 200;

// ---------------------------------------------------------------------------
// The source's API
// ---------------------------------------------------------------------------

struct Api<'a> {
    client: &'a reqwest::Client,
    service: ImportService,
    /// The repository's API, e.g. `https://api.github.com/repos/ada/engine`.
    base: String,
    token: String,
    outbound: keel_core::Outbound,
    /// Bytes of responses read so far.
    read: AtomicU64,
}

/// Why the API didn't give what it was asked for.
#[derive(Debug, PartialEq, Eq)]
enum Trouble {
    /// There's no such thing, or it's switched off for the repository.
    NotThere,
    /// This can't be read. Something else may be.
    This(String),
    /// Nothing can be read any more.
    All(String),
}

struct Answer<T> {
    content: T,
    /// The headers that say whether a list has more pages.
    link: Option<String>,
    total: Option<u64>,
}

/// Where the reading of a list is.
struct Pages<T> {
    /// What it's called: `/issues`.
    name: String,
    /// The address of its pages, but for the number.
    address: String,
    /// The address of the next one; `None` after the last.
    next: Option<String>,
    /// How many pages and items have been read.
    pages: u64,
    items: u64,
    /// There's no such list.
    missing: bool,
    of: PhantomData<fn() -> T>,
}

impl Api<'_> {
    /// A request for `url`, which `accept`s that kind of content.
    fn request(&self, url: &str, accept: &str) -> Result<reqwest::RequestBuilder, String> {
        let parsed = reqwest::Url::parse(url).map_err(|e| e.to_string())?;
        lfs::check_url(&parsed, &self.outbound)?;
        let mut req = self.client.get(parsed.clone()).header("Accept", accept);
        if self.service == ImportService::GitHub {
            req = req.header("X-GitHub-Api-Version", "2022-11-28");
        }
        // The token only goes to the source itself, not to URLs it sends
        // (e.g. for files).
        if !self.token.is_empty() && self.is_ours(&parsed) {
            let scheme = match self.service {
                ImportService::GitHub => "Bearer",
                ImportService::Gitea => "token",
            };
            req = req.header("Authorization", format!("{scheme} {}", self.token));
        }
        Ok(req)
    }

    /// Whether `url` is on the server that the API is on.
    fn is_ours(&self, url: &reqwest::Url) -> bool {
        reqwest::Url::parse(&self.base).is_ok_and(|base| lfs::same_origin(&base, url))
    }

    /// Reads `url`, which messages call `name`.
    async fn get<T: DeserializeOwned + Send + 'static>(&self, url: &str, name: &str) -> Result<Answer<T>, Trouble> {
        let service = self.service.name();
        let accept = match self.service {
            ImportService::GitHub => "application/vnd.github+json",
            ImportService::Gitea => "application/json",
        };
        let res = self.request(url, accept).map_err(Trouble::This)?.send().await;
        let res = res.map_err(|e| Trouble::All(format!("{service} didn't answer: {}.", why(e))))?;
        let status = res.status().as_u16();
        let header = |name: &str| res.headers().get(name).and_then(|v| v.to_str().ok()).map(str::to_owned);
        let limited = status == 429 || header("x-ratelimit-remaining").as_deref() == Some("0") || header("retry-after").is_some();
        match status {
            200..=299 => {}
            401 if self.token.is_empty() => return Err(Trouble::All(format!("{service} needs an access token for this."))),
            401 => return Err(Trouble::All("The access token was refused.".into())),
            403 | 429 if limited => {
                let hint = if self.token.is_empty() { ", or with an access token" } else { "" };
                return Err(Trouble::All(format!("{service}'s rate limit was reached; try again later{hint}.")));
            }
            404 | 410 => return Err(Trouble::NotThere),
            // A keel before 0.28 takes "comments" for the number of an issue.
            400 if name == COMMENTS => return Err(Trouble::NotThere),
            _ => return Err(Trouble::This(format!("{service} answered {status} for {name}."))),
        }
        let (link, total) = (header("link"), header("x-total-count").and_then(|n| n.parse().ok()));
        let body = read_capped(res, MAX_ANSWER)
            .await
            .map_err(|e| Trouble::This(format!("{service}'s answer for {name} couldn't be read: {e}.")))?;
        let read = self.read.fetch_add(body.len() as u64, Ordering::Relaxed) + body.len() as u64;
        if read > MAX_ANSWERS {
            return Err(Trouble::All(format!("{service} sent more than {} MiB, more than keel reads for an import.", MAX_ANSWERS >> 20)));
        }
        let parsed = tokio::task::spawn_blocking(move || serde_json::from_slice(&body));
        match parsed.await {
            Ok(Ok(content)) => Ok(Answer { content, link, total }),
            Ok(Err(e)) => {
                let e: String = e.to_string().chars().take(200).collect();
                Err(Trouble::This(format!("{service} sent something unexpected for {name}: {e}.")))
            }
            Err(e) => Err(Trouble::This(e.to_string())),
        }
    }

    /// The list at `path` (which can have a query), to be read from its
    /// beginning.
    fn pages<T>(&self, path: &str) -> Pages<T> {
        // The most that each gives.
        let count = match self.service {
            ImportService::GitHub => "per_page=100",
            ImportService::Gitea => "limit=50",
        };
        let and = if path.contains('?') { '&' } else { '?' };
        let address = format!("{}{path}{and}{count}", self.base);
        Pages {
            name: path.split('?').next().unwrap_or_default().to_owned(),
            next: Some(format!("{address}&page=1")),
            address,
            pages: 0,
            items: 0,
            missing: false,
            of: PhantomData,
        }
    }

    /// The next page of a list; `None` after the last.
    async fn next<T: DeserializeOwned + Send + 'static>(&self, list: &mut Pages<T>) -> Result<Option<Vec<T>>, Trouble> {
        let Some(url) = list.next.take() else { return Ok(None) };
        let service = self.service.name();
        if list.pages == MAX_PAGES {
            return Err(Trouble::This(format!("{service} has more of {} than keel imports.", list.name)));
        }
        let answer = self.get::<List<T, MAX_ITEMS>>(&url, &list.name).await?;
        let List { items, cut } = answer.content;
        if cut {
            return Err(Trouble::This(format!("{service} sent more of {} at once than it was asked for.", list.name)));
        }
        list.pages += 1;
        list.items += items.len() as u64;
        let linked = answer.link.as_deref().map(next_link);
        let more = match (linked, answer.total) {
            _ if items.is_empty() => false,
            (Some(next), _) => next.is_some(),
            // It leaves the header out if everything is on one page.
            (None, _) if self.service == ImportService::GitHub => false,
            (None, Some(total)) => list.items < total,
            (None, None) => true,
        };
        if more {
            // GitHub's long lists can only be read by its links. Those of
            // others lead where their configuration says, which can be wrong.
            let link = linked.flatten().filter(|_| self.service == ImportService::GitHub);
            let link = link.filter(|url| reqwest::Url::parse(url).is_ok_and(|url| self.is_ours(&url)));
            list.next = Some(link.map_or_else(|| format!("{}&page={}", list.address, list.pages + 1), str::to_owned));
        }
        Ok(Some(items))
    }
}

/// The address of the next page in a `Link` header, such as
/// `<https://…?page=2>; rel="next", <https://…?page=9>; rel="last"`.
fn next_link(header: &str) -> Option<&str> {
    let mut rest = header;
    while let Some((_, link)) = rest.split_once('<') {
        let (url, after) = link.split_once('>')?;
        let about = after.split('<').next().unwrap_or_default();
        if about.split([';', ',']).any(|p| matches!(p.trim(), r#"rel="next""# | "rel=next")) {
            return Some(url);
        }
        rest = after;
    }
    None
}

// ---------------------------------------------------------------------------
// From the APIs' JSON (GitHub's and Gitea's are alike)
// ---------------------------------------------------------------------------

#[derive(Default, Deserialize)]
#[serde(default)]
struct Person {
    #[serde(deserialize_with = "text")]
    login: String,
    #[serde(deserialize_with = "text")]
    html_url: String,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Label {
    #[serde(deserialize_with = "text")]
    name: String,
    #[serde(deserialize_with = "text")]
    color: String,
    #[serde(deserialize_with = "text")]
    description: String,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Milestone {
    #[serde(deserialize_with = "text")]
    title: String,
    #[serde(deserialize_with = "text")]
    description: String,
    #[serde(deserialize_with = "text")]
    state: String,
    #[serde(deserialize_with = "time")]
    due_on: Option<i64>,
    #[serde(deserialize_with = "time")]
    created_at: Option<i64>,
    #[serde(deserialize_with = "time")]
    closed_at: Option<i64>,
}

/// A label that an issue has.
#[derive(Default, Deserialize)]
#[serde(default)]
struct Named {
    #[serde(deserialize_with = "text")]
    name: String,
}

/// The milestone that it has.
#[derive(Default, Deserialize)]
#[serde(default)]
struct Titled {
    #[serde(deserialize_with = "text")]
    title: String,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Branch {
    #[serde(rename = "ref", deserialize_with = "text")]
    name: String,
    #[serde(deserialize_with = "text")]
    sha: String,
    /// The repository it's in, unless that's gone.
    repo: Option<Place>,
    /// Gitea's other way to say it. Less than 1 if it's gone.
    #[serde(deserialize_with = "number")]
    repo_id: Option<i64>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Place {
    #[serde(deserialize_with = "number")]
    id: Option<i64>,
}

impl Branch {
    /// The id of the repository it's in, if that's known.
    fn place(&self) -> Option<i64> {
        self.repo.as_ref().and_then(|repo| repo.id).or(self.repo_id).filter(|id| *id > 0)
    }
}

/// An issue or a pull request.
#[derive(Default, Deserialize)]
#[serde(default)]
struct Conversation {
    #[serde(deserialize_with = "number")]
    number: Option<i64>,
    #[serde(deserialize_with = "text")]
    title: String,
    #[serde(deserialize_with = "text")]
    body: String,
    #[serde(deserialize_with = "text")]
    state: String,
    user: Option<Person>,
    #[serde(deserialize_with = "time")]
    created_at: Option<i64>,
    #[serde(deserialize_with = "time")]
    updated_at: Option<i64>,
    #[serde(deserialize_with = "time")]
    closed_at: Option<i64>,
    labels: List<Named, 100>,
    milestone: Option<Titled>,
    /// How many there are.
    #[serde(deserialize_with = "number")]
    comments: Option<i64>,
    /// In the list of issues: it's a pull request.
    pull_request: Option<IsPull>,
    // In the list of pull requests.
    base: Option<Branch>,
    head: Option<Branch>,
    /// Not on GitHub.
    #[serde(deserialize_with = "text")]
    merge_base: String,
    #[serde(deserialize_with = "text")]
    merge_commit_sha: String,
    #[serde(deserialize_with = "time")]
    merged_at: Option<i64>,
    #[serde(deserialize_with = "flag")]
    draft: bool,
}

/// What the list of issues says about a pull request.
#[derive(Default, Deserialize)]
#[serde(default)]
struct IsPull {
    #[serde(deserialize_with = "time")]
    merged_at: Option<i64>,
    #[serde(deserialize_with = "flag")]
    draft: bool,
}

/// A comment or a review.
#[derive(Default, Deserialize)]
#[serde(default)]
struct Remark {
    #[serde(deserialize_with = "text")]
    issue_url: String,
    #[serde(deserialize_with = "text")]
    pull_request_url: String,
    #[serde(deserialize_with = "text")]
    body: String,
    user: Option<Person>,
    #[serde(deserialize_with = "time")]
    created_at: Option<i64>,
    #[serde(deserialize_with = "time")]
    updated_at: Option<i64>,
    // Comments on lines (GitHub).
    #[serde(deserialize_with = "text")]
    path: String,
    #[serde(deserialize_with = "number")]
    line: Option<i64>,
    #[serde(deserialize_with = "number")]
    original_line: Option<i64>,
    #[serde(deserialize_with = "text")]
    diff_hunk: String,
    // Reviews.
    #[serde(deserialize_with = "text")]
    state: String,
    #[serde(deserialize_with = "time")]
    submitted_at: Option<i64>,
    #[serde(deserialize_with = "text")]
    commit_id: String,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Published {
    #[serde(deserialize_with = "text")]
    tag_name: String,
    #[serde(deserialize_with = "text")]
    name: String,
    #[serde(deserialize_with = "text")]
    body: String,
    #[serde(deserialize_with = "flag")]
    draft: bool,
    #[serde(deserialize_with = "flag")]
    prerelease: bool,
    author: Option<Person>,
    #[serde(deserialize_with = "time")]
    created_at: Option<i64>,
    #[serde(deserialize_with = "time")]
    published_at: Option<i64>,
    assets: List<Asset, 1000>,
}

/// A release's file.
#[derive(Default, Deserialize, Serialize)]
#[serde(default)]
struct Asset {
    #[serde(deserialize_with = "text")]
    name: String,
    #[serde(deserialize_with = "number")]
    size: Option<i64>,
    #[serde(deserialize_with = "text")]
    content_type: String,
    #[serde(deserialize_with = "text")]
    url: String,
    #[serde(deserialize_with = "text")]
    browser_download_url: String,
}

/// The profile of `user` on the source, whose pages are at `web`. Its host
/// is always the source's: an address elsewhere could be anybody's, also
/// that of somebody here.
fn author(user: Option<Person>, web: &str) -> String {
    let user = user.unwrap_or_default();
    let host = |url: &str| reqwest::Url::parse(url).ok().and_then(|url| url.host_str().map(str::to_owned));
    if let Ok(profile) = reqwest::Url::parse(&user.html_url)
        && matches!(profile.scheme(), "http" | "https")
        && profile.host_str().is_some_and(|there| host(web).as_deref() == Some(there))
        && (2..=200).contains(&profile.path().len())
    {
        return format!("{web}{}", profile.path());
    }
    let usual = |c: char| c.is_ascii_alphanumeric() || "-_.[]".contains(c);
    let login = Some(user.login).filter(|l| (1..=100).contains(&l.len()) && l.chars().all(usual));
    format!("{web}/{}", login.as_deref().unwrap_or("ghost"))
}

impl From<Label> for ImportedLabel {
    fn from(l: Label) -> Self {
        Self { name: l.name, color: l.color, description: l.description }
    }
}

impl From<Milestone> for ImportedMilestone {
    fn from(m: Milestone) -> Self {
        Self {
            title: m.title,
            description: m.description,
            due_on: m.due_on,
            closed: m.state == "closed",
            created_at: m.created_at.unwrap_or_default(),
            closed_at: m.closed_at,
        }
    }
}

fn some(text: String) -> Option<String> {
    Some(text).filter(|text| !text.is_empty())
}

impl Conversation {
    /// `listed`: it's from the list of pull requests.
    fn into_issue(self, listed: bool, web: &str) -> Option<ImportedIssue> {
        let number = self.number.filter(|n| (1..=i64::from(i32::MAX)).contains(n))?;
        let is_pull = listed || self.pull_request.is_some();
        let pull = is_pull.then(|| {
            let (base, head) = (self.base.unwrap_or_default(), self.head.unwrap_or_default());
            let elsewhere = self.pull_request.unwrap_or_default();
            let merged_at = self.merged_at.or(elsewhere.merged_at);
            ImportedPull {
                from_fork: base.place().is_none() || head.place() != base.place(),
                base_ref: base.name,
                head_ref: head.name,
                head_commit: some(head.sha),
                merge_base: some(self.merge_base),
                base_commit: some(base.sha),
                merge_commit: merged_at.and(some(self.merge_commit_sha)),
                merged_at,
                draft: self.draft || elsewhere.draft,
            }
        });
        let merged = pull.as_ref().is_some_and(|p| p.merged_at.is_some());
        Some(ImportedIssue {
            number,
            title: self.title,
            body: self.body,
            author: author(self.user, web),
            state: if merged { "merged".into() } else { self.state },
            created_at: self.created_at.unwrap_or_default(),
            updated_at: self.updated_at.unwrap_or_default(),
            closed_at: self.closed_at,
            labels: self.labels.items.into_iter().map(|l| l.name).collect(),
            milestone: self.milestone.and_then(|m| some(m.title)),
            pull,
        })
    }
}

/// How much is quoted of each line above a comment on a line, and shown of
/// what the import is doing, in characters: the other server says what's in
/// them, which can be megabytes.
const MAX_QUOTED: usize = 500;
const MAX_DOING: usize = 200;

/// `text`, or as much of it as `max` characters.
fn shortened(text: &str, max: usize) -> String {
    match text.char_indices().nth(max) {
        Some((end, _)) => format!("{}…", &text[..end]),
        None => text.to_owned(),
    }
}

/// The number at the end of an issue or pull request URL.
fn number_in(url: &str) -> Option<i64> {
    url.trim_end_matches('/').rsplit('/').next()?.parse().ok()
}

impl Remark {
    fn into_comment(self, web: &str) -> Option<ImportedComment> {
        let issue_number = number_in(&self.issue_url).or_else(|| number_in(&self.pull_request_url))?;
        let created_at = self.created_at.unwrap_or_default();
        Some(ImportedComment {
            issue_number,
            kind: "comment".into(),
            body: self.body,
            author: author(self.user, web),
            created_at,
            updated_at: self.updated_at.unwrap_or(created_at),
            commit_id: None,
        })
    }

    /// A comment on a line of a pull request's diff (GitHub or keel), as a
    /// comment quoting the line.
    fn into_line_comment(mut self, web: &str) -> Option<ImportedComment> {
        let mut quoted: Vec<String> = self.diff_hunk.lines().rev().take(4).map(|line| shortened(line, MAX_QUOTED)).collect();
        quoted.reverse();
        let quoted = quoted.join("\n");
        // Longer than any in it.
        let longest = quoted.split(|c| c != '`').map(str::len).max().unwrap_or(0);
        let fence = "`".repeat(longest.max(2) + 1);
        let line = self.line.or(self.original_line).map(|n| format!(" line {n}")).unwrap_or_default();
        self.body = format!("**`{}`**{line}:\n\n{fence}diff\n{quoted}\n{fence}\n\n{}", self.path, self.body);
        self.into_comment(web)
    }

    /// A review of pull request `number`, unless it's empty or unfinished.
    fn into_review(self, number: i64, web: &str) -> Option<ImportedComment> {
        let kind = match self.state.as_str() {
            "APPROVED" => "approved",
            "CHANGES_REQUESTED" | "REQUEST_CHANGES" => "changes_requested",
            "COMMENTED" | "COMMENT" if !self.body.trim().is_empty() => "comment",
            _ => return None,
        };
        let at = self.submitted_at.unwrap_or_default();
        Some(ImportedComment {
            issue_number: number,
            kind: kind.into(),
            body: self.body,
            author: author(self.user, web),
            created_at: at,
            updated_at: at,
            commit_id: some(self.commit_id),
        })
    }
}

impl Published {
    fn into_release(self, web: &str) -> (ImportedRelease, Vec<Asset>) {
        let release = ImportedRelease {
            tag: self.tag_name,
            title: self.name,
            notes: self.body,
            draft: self.draft,
            prerelease: self.prerelease,
            author: author(self.author, web),
            created_at: self.created_at.unwrap_or_default(),
            published_at: self.published_at,
        };
        (release, self.assets.items)
    }
}

// ---------------------------------------------------------------------------
// Things put aside
// ---------------------------------------------------------------------------

/// Things in a file, which are taken out in another order than they were put
/// in.
struct Aside<T> {
    file: Arc<std::fs::File>,
    /// Where each one is: what they are ordered by, the offset, the length.
    places: Vec<(i64, u64, usize)>,
    end: u64,
    /// How many were taken out.
    taken: usize,
    of: PhantomData<fn(T) -> T>,
}

impl<T: Serialize + DeserializeOwned + Send + 'static> Aside<T> {
    async fn new(core: &Core) -> std::io::Result<Self> {
        // (Without its name, the file stays as long as it's open.)
        let (_, file) = TempFile::create(&core.lfs_tmp_dir(), "import").await?;
        Ok(Self { file: Arc::new(file.into_std().await), places: Vec::new(), end: 0, taken: 0, of: PhantomData })
    }

    /// Puts things in, each with what they are ordered by.
    async fn put(&mut self, things: Vec<(i64, T)>) -> std::io::Result<()> {
        let (file, start) = (self.file.clone(), self.end);
        let write = move || -> std::io::Result<_> {
            let (mut bytes, mut places) = (Vec::new(), Vec::new());
            for (key, thing) in &things {
                let from = bytes.len();
                serde_json::to_writer(&mut bytes, thing)?;
                places.push((*key, start + from as u64, bytes.len() - from));
            }
            file.write_all_at(&bytes, start)?;
            Ok((places, bytes.len() as u64))
        };
        let (mut places, bytes) = tokio::task::spawn_blocking(write).await??;
        self.places.append(&mut places);
        self.end += bytes;
        Ok(())
    }

    /// Puts them in order (equal ones in that in which they were put in), for
    /// [`take`](Self::take).
    async fn in_order(mut self) -> std::io::Result<Self> {
        let sort = move || {
            self.places.sort_by_key(|(key, ..)| *key);
            self
        };
        Ok(tokio::task::spawn_blocking(sort).await?)
    }

    /// Takes out some more of them; none after the last.
    async fn take(&mut self) -> std::io::Result<Vec<T>> {
        let (mut some, mut bytes) = (Vec::new(), 0);
        for place in &self.places[self.taken..] {
            bytes += place.2;
            if some.len() == 100 || (bytes > 4 << 20 && !some.is_empty()) {
                break;
            }
            some.push(*place);
        }
        self.taken += some.len();
        let file = self.file.clone();
        let read = move || -> std::io::Result<Vec<T>> {
            let read_one = |(_, offset, length): (i64, u64, usize)| {
                let mut bytes = vec![0; length];
                file.read_exact_at(&mut bytes, offset)?;
                Ok(serde_json::from_slice(&bytes)?)
            };
            some.into_iter().map(read_one).collect()
        };
        tokio::task::spawn_blocking(read).await?
    }
}

// ---------------------------------------------------------------------------
// The import
// ---------------------------------------------------------------------------

/// Runs the import into `repo_id`, recording how it went.
pub(crate) async fn run(core: &Core, client: &reqwest::Client, repo_id: i64) {
    let error = import(core, client, repo_id, Clock::start()).await;
    if let Err(e) = core.finish_import(repo_id, error.as_deref()).await {
        tracing::warn!(repo = repo_id, "recording an import: {e}");
    }
}

/// Imports what was asked for. Returns what went wrong, if something did.
async fn import(core: &Core, client: &reqwest::Client, repo_id: i64, clock: Clock) -> Option<String> {
    match Importing::start(core, client, repo_id, clock).await {
        Ok(importing) => importing.run().await,
        Err(Stopped(why)) => Some(why),
    }
}

/// Why an import ended before it had everything.
struct Stopped(String);

impl From<keel_core::Error> for Stopped {
    fn from(e: keel_core::Error) -> Self {
        Self(message(e))
    }
}

impl From<std::io::Error> for Stopped {
    fn from(e: std::io::Error) -> Self {
        Self(message(keel_core::Error::Internal(e.into())))
    }
}

/// Problems that don't end the import.
#[derive(Default)]
struct Problems {
    first: Vec<String>,
    others: usize,
}

impl Problems {
    fn note(&mut self, problem: String) {
        if self.first.len() < 10 {
            self.first.push(problem);
        } else {
            self.others += 1;
        }
    }

    fn text(&self) -> String {
        let mut text = self.first.join(" ");
        if self.others > 0 {
            text.push_str(&format!(" And {} more like that.", self.others));
        }
        text
    }
}

/// An import under way.
struct Importing<'a> {
    core: &'a Core,
    api: Api<'a>,
    import: Import,
    repo: Repo,
    /// Where git finds the repository.
    remote: MirrorRemote,
    /// Where the source's pages are: `https://github.com`.
    web: String,
    clock: Clock,
    /// What it's doing.
    doing: String,
    problems: Problems,
    /// What has been kept, in bytes.
    kept: usize,
}

impl<'a> Importing<'a> {
    async fn start(core: &'a Core, client: &'a reqwest::Client, repo_id: i64, clock: Clock) -> Result<Self, Stopped> {
        let import = core.import(repo_id).await?.ok_or_else(|| Stopped(DELETED.into()))?;
        let repo = core.repo_by_id(repo_id).await?.ok_or_else(|| Stopped(DELETED.into()))?;
        let source = keel_core::import_source(&import.url)?;
        let api = Api {
            client,
            service: source.service,
            base: source.api_url,
            token: core.import_token(repo_id).await?,
            outbound: core.config.outbound(),
            read: AtomicU64::new(0),
        };
        Ok(Self {
            core,
            api,
            import,
            repo,
            remote: core.import_remote(repo_id, &source.git_url).await?,
            web: source.url.split('/').take(3).collect::<Vec<_>>().join("/"),
            clock,
            doing: String::new(),
            problems: Problems::default(),
            kept: 0,
        })
    }

    async fn run(mut self) -> Option<String> {
        let wanted = match self.git().await {
            Ok(wanted) => wanted,
            Err(Stopped(why)) => return Some(why),
        };
        let done = self.everything_else(&wanted).await;
        let problems = self.problems.text();
        match done {
            Err(Stopped(why)) if why == DELETED => Some(why),
            Err(Stopped(why)) => Some(format!("{why} What had arrived by then was kept. {problems}").trim_end().to_owned()),
            Ok(()) if problems.is_empty() => None,
            Ok(()) => Some(format!("Imported, but: {problems}")),
        }
    }

    /// Says what comes next. An error once the repository is deleted.
    async fn progress(&mut self, doing: String) -> Result<(), Stopped> {
        self.doing = shortened(&doing, MAX_DOING);
        match self.core.set_import_progress(self.repo.id, &self.doing).await {
            Err(e @ keel_core::Error::Invalid(_)) => Err(e.into()),
            Err(e) => {
                tracing::warn!(repo = self.repo.id, "import progress: {e}");
                Ok(())
            }
            Ok(()) => Ok(()),
        }
    }

    fn in_time(&self) -> Result<(), Stopped> {
        if !self.clock.is_up() {
            return Ok(());
        }
        Err(Stopped(format!("The import took too long, so it was stopped at “{}”.", self.doing)))
    }

    /// Counts texts that are kept.
    fn keep(&mut self, texts: &[&str]) -> Result<(), Stopped> {
        self.kept += EACH + texts.iter().map(|t| t.len()).sum::<usize>();
        if self.kept <= MAX_TEXTS {
            return Ok(());
        }
        let source = self.api.service.name();
        Err(Stopped(format!("{source} has more than {} MiB of texts, more than keel imports.", MAX_TEXTS >> 20)))
    }

    /// The next page of a list. If it can't be read, that's noted, and the
    /// list ends.
    async fn next<T: DeserializeOwned + Send + 'static>(&mut self, list: &mut Pages<T>) -> Result<Option<Vec<T>>, Stopped> {
        if list.next.is_some() {
            self.in_time()?;
        }
        match self.api.next(list).await {
            Ok(items) => Ok(items),
            Err(Trouble::NotThere) => {
                list.missing = true;
                Ok(None)
            }
            Err(Trouble::This(why)) => {
                self.problems.note(why);
                Ok(None)
            }
            Err(Trouble::All(why)) => Err(Stopped(why)),
        }
    }

    /// Fetches the commits, and the wiki. Returns the Git LFS files that the
    /// commits need.
    async fn git(&mut self) -> Result<Vec<(String, u64)>, Stopped> {
        self.progress("Fetching the git repository".into()).await?;
        let wanted = self.core.import_git(self.repo.id, &self.remote, self.import.with_issues).await;
        let wanted = wanted.map_err(|e| Stopped(format!("Fetching the repository failed: {}", message(e))))?;
        if self.import.with_wiki {
            self.progress("Fetching the wiki".into()).await?;
            if let Err(e) = self.core.import_wiki(&self.repo, &self.remote).await {
                self.problems.note(format!("The wiki couldn't be imported: {}.", message(e).trim_end_matches('.')));
            }
        }
        Ok(wanted)
    }

    /// What was asked for besides the commits, which need the Git LFS files
    /// `wanted`.
    async fn everything_else(&mut self, wanted: &[(String, u64)]) -> Result<(), Stopped> {
        let (issues, releases) = (self.import.with_issues, self.import.with_releases);
        let (mut comments, mut published) = (Aside::new(self.core).await?, Aside::new(self.core).await?);
        let read = if issues || releases { self.read(&mut comments, &mut published).await } else { Ok(()) };
        // Whatever ended that, what has come is kept.
        if issues {
            self.store_comments(comments).await?;
            // Some of these may have been merged meanwhile.
            self.find_beginnings(true).await?;
        }
        let large_files = self.large_files(wanted).await;
        if releases {
            self.store_releases(published, read.is_ok()).await?;
        }
        // Everything else goes before that: if there's no time left, it's done
        // when somebody looks at one.
        self.find_beginnings(false).await?;
        read.and(large_files)
    }

    async fn large_files(&mut self, wanted: &[(String, u64)]) -> Result<(), Stopped> {
        if wanted.is_empty() {
            return Ok(());
        }
        self.progress(format!("Downloading {} Git LFS files", wanted.len())).await?;
        let got = lfs::download(self.core, self.api.client, self.repo.id, &self.remote, wanted, &self.clock).await;
        if let Some(problem) = got.problem {
            self.problems.note(sentence(problem.trim_end_matches('.')));
        }
        if got.unfinished { self.in_time() } else { Ok(()) }
    }

    /// Reads the source's lists. Issues and pull requests are stored right
    /// away, and the others put aside.
    async fn read(
        &mut self,
        comments: &mut Aside<ImportedComment>,
        published: &mut Aside<(ImportedRelease, Vec<Asset>)>,
    ) -> Result<(), Stopped> {
        self.in_time()?;
        // If it's not there, nothing in it would be.
        match self.api.get::<IgnoredAny>(&self.api.base, "the repository").await {
            Ok(_) => {}
            Err(Trouble::NotThere) => {
                let source = self.api.service.name();
                return Err(Stopped(format!(
                    "{source} doesn't know the repository; if it's private, give an access token that can read it."
                )));
            }
            Err(Trouble::This(why) | Trouble::All(why)) => return Err(Stopped(why)),
        }
        let (mut pulls, mut commented) = (Vec::new(), Vec::new());
        if self.import.with_issues {
            self.labels_and_milestones().await?;
            (pulls, commented) = self.issues().await?;
            self.progress("Comments".into()).await?;
            if self.comments(COMMENTS, comments, Remark::into_comment).await? {
                commented.clear();
            }
            if self.api.service == ImportService::GitHub {
                self.comments("/pulls/comments", comments, Remark::into_line_comment).await?;
            }
        }
        if self.import.with_releases {
            self.progress("Releases".into()).await?;
            let mut list = self.api.pages::<Published>("/releases");
            // The newest come first.
            let mut place = 0;
            while let Some(page) = self.next(&mut list).await? {
                let mut releases = Vec::new();
                for item in page {
                    let (release, files) = item.into_release(&self.web);
                    self.keep(&[&release.title, &release.notes])?;
                    for file in &files {
                        self.keep(&[&file.name, &file.url, &file.browser_download_url])?;
                    }
                    place -= 1;
                    releases.push((place, (release, files)));
                }
                published.put(releases).await?;
            }
        }
        // Last, as each of them takes a request, and there may not be as
        // many left.
        for (n, number) in commented.iter().enumerate() {
            if n % 20 == 0 {
                self.progress(format!("Comments: {n} of {} issues and pull requests", commented.len())).await?;
            }
            let about = |mut comment: Remark, web: &str| {
                comment.issue_url = number.to_string();
                if comment.path.is_empty() { comment.into_comment(web) } else { comment.into_line_comment(web) }
            };
            self.comments(&format!("/issues/{number}/comments"), comments, about).await?;
            if pulls.binary_search(number).is_ok() {
                self.comments(&format!("/pulls/{number}/comments"), comments, about).await?;
            }
        }
        for (n, number) in pulls.iter().enumerate() {
            if n % 20 == 0 {
                self.progress(format!("Reviews: {n} of {} pull requests", pulls.len())).await?;
            }
            self.comments(&format!("/pulls/{number}/reviews"), comments, |r, web| r.into_review(*number, web)).await?;
        }
        Ok(())
    }

    async fn labels_and_milestones(&mut self) -> Result<(), Stopped> {
        self.progress("Labels and milestones".into()).await?;
        let mut list = self.api.pages::<Label>("/labels");
        while let Some(page) = self.next(&mut list).await? {
            let labels: Vec<ImportedLabel> = page.into_iter().map(Into::into).collect();
            if !self.core.import_labels(self.repo.id, &labels).await? {
                self.problems.note("There are more labels than a repository can have here.".into());
                break;
            }
        }
        let mut list = self.api.pages::<Milestone>("/milestones?state=all");
        while let Some(page) = self.next(&mut list).await? {
            let milestones: Vec<ImportedMilestone> = page.into_iter().map(Into::into).collect();
            if !self.core.import_milestones(self.repo.id, &milestones).await? {
                self.problems.note("There are more milestones than a repository can have here.".into());
                break;
            }
        }
        Ok(())
    }

    /// Imports pull requests, then issues. Returns the numbers of the pull
    /// requests, in order, and of what may have comments.
    async fn issues(&mut self) -> Result<(Vec<i64>, Vec<i64>), Stopped> {
        self.progress("Pull requests".into()).await?;
        // The oldest first, so that new ones don't move the others from one
        // page to the next meanwhile.
        let (oldest_pulls, oldest_issues) = match self.api.service {
            ImportService::GitHub => ("/pulls?state=all&sort=created&direction=asc", "/issues?state=all&sort=created&direction=asc"),
            ImportService::Gitea => ("/pulls?state=all&sort=oldest", "/issues?state=all&type=issues"),
        };
        let (mut pulls, mut commented) = (HashSet::new(), Vec::new());
        for (path, are_pulls) in [(oldest_pulls, true), (oldest_issues, false)] {
            let mut list = self.api.pages::<Conversation>(path);
            while let Some(page) = self.next(&mut list).await? {
                for item in page {
                    let has_comments = item.comments != Some(0);
                    let Some(issue) = item.into_issue(are_pulls, &self.web) else { continue };
                    // GitHub's list of issues has the pull requests, too.
                    if !are_pulls && pulls.contains(&issue.number) {
                        continue;
                    }
                    self.keep(&[&issue.title, &issue.body])?;
                    self.core.import_issue(self.repo.id, &issue).await?;
                    if issue.pull.is_some() {
                        pulls.insert(issue.number);
                    }
                    if has_comments {
                        commented.push(issue.number);
                    }
                }
                let what = if are_pulls { "Pull requests" } else { "Issues" };
                self.progress(format!("{what}: {}", list.items)).await?;
            }
        }
        let mut pulls: Vec<i64> = pulls.into_iter().collect();
        pulls.sort_unstable();
        Ok((pulls, commented))
    }

    /// Puts the comments in the list at `path` aside. Returns whether there
    /// is such a list.
    async fn comments(
        &mut self,
        path: &str,
        aside: &mut Aside<ImportedComment>,
        convert: impl Fn(Remark, &str) -> Option<ImportedComment>,
    ) -> Result<bool, Stopped> {
        let mut list = self.api.pages::<Remark>(path);
        while let Some(page) = self.next(&mut list).await? {
            let comments: Vec<_> =
                page.into_iter().filter_map(|c| convert(c, &self.web)).map(|c| (c.created_at, c)).collect();
            for (_, comment) in &comments {
                self.keep(&[&comment.body])?;
            }
            aside.put(comments).await?;
        }
        Ok(!list.missing)
    }

    /// Stores comments in the order they were written in, which is how
    /// they're shown.
    async fn store_comments(&mut self, aside: Aside<ImportedComment>) -> Result<(), Stopped> {
        let mut aside = aside.in_order().await?;
        for part in 0.. {
            if part % 10 == 0 {
                self.progress(format!("Storing comments: {} of {}", aside.taken, aside.places.len())).await?;
            }
            let comments = aside.take().await?;
            if comments.is_empty() {
                break;
            }
            self.core.import_comments(self.repo.id, &comments).await?;
        }
        Ok(())
    }

    /// Stores releases, and if `files`, downloads what belongs to them.
    async fn store_releases(&mut self, aside: Aside<(ImportedRelease, Vec<Asset>)>, files: bool) -> Result<(), Stopped> {
        self.progress("Releases".into()).await?;
        let mut aside = aside.in_order().await?;
        let uploader = match self.import.created_by.filter(|_| files) {
            Some(id) => self.core.user_by_id(id).await?,
            None => None,
        };
        let mut ended = Ok(());
        loop {
            let releases = aside.take().await?;
            if releases.is_empty() {
                return ended;
            }
            for (release, assets) in releases {
                let Some(release) = self.core.import_release(self.repo.id, &release).await? else { continue };
                let Some(uploader) = &uploader else { continue };
                for asset in &assets {
                    // The releases themselves are quick to store.
                    if ended.is_ok() {
                        self.progress(format!("Release {}: {}", release.tag, asset.name)).await?;
                        ended = self.in_time();
                    }
                    if ended.is_ok()
                        && let Err(e) = self.download(&release, uploader, asset).await
                    {
                        let name: String = asset.name.chars().take(100).collect();
                        self.problems.note(format!("{name} of {} couldn't be downloaded: {}.", release.tag, e.trim_end_matches('.')));
                    }
                }
            }
        }
    }

    /// Finds out where pull requests began, the `open` ones or the others, so
    /// that their changes can be shown: for as long as there's time, and
    /// room for what that adds to the texts.
    async fn find_beginnings(&mut self, open: bool) -> Result<(), Stopped> {
        let numbers = self.core.without_beginning(self.repo.id, open).await?;
        for (n, number) in numbers.iter().enumerate() {
            if n % 100 == 0 {
                self.progress(format!("Changes: {n} of {} pull requests", numbers.len())).await?;
            }
            if self.clock.is_up() || self.kept > MAX_TEXTS {
                break;
            }
            match self.core.find_beginning(self.repo.id, *number).await {
                Ok(bytes) => self.kept += bytes,
                Err(e) => tracing::warn!(repo = self.repo.id, "where pull request #{number} began: {e}"),
            }
        }
        Ok(())
    }

    /// Downloads a release's file and attaches it.
    async fn download(&self, release: &Release, uploader: &User, asset: &Asset) -> Result<(), String> {
        let max = self.core.config.lfs_max_bytes;
        let size = asset.size.and_then(|size| u64::try_from(size).ok());
        let too_big = || "it's bigger than this server allows".to_owned();
        if size.is_some_and(|size| size > max) {
            return Err(too_big());
        }
        let owner = self.core.owner_of(release.repo_id).await.map_err(message)?;
        let room = self.core.reserve_file(owner, size).await.map_err(message)?;
        // GitHub gives a private repository's files to those with a token,
        // through the API, where there's a limit on requests. The others
        // have no need for that.
        let url = if self.api.service == ImportService::GitHub && !self.api.token.is_empty() && !asset.url.is_empty() {
            &asset.url
        } else {
            &asset.browser_download_url
        };
        let res = ask(self.api.request(url, "application/octet-stream")?, size.unwrap_or(max)).await?;
        let releases = self.core.config.data_dir.join("releases");
        let (tmp, mut file) = TempFile::create(&releases, "upload-import").await.map_err(|e| e.to_string())?;
        let size = save(res, &mut file, |_, so_far| {
            if so_far > max {
                return Err(too_big());
            }
            room.hold(file_bytes(so_far)).map_err(|most| format!("it's larger than the {} MiB of storage left", most >> 20))
        })
        .await?;
        let added = self.core.add_release_asset(release, uploader, &asset.name, &asset.content_type, &tmp.0, size, room).await;
        added.map_err(message)?;
        self.clock.stored(size);
        Ok(())
    }
}

#[cfg(test)]
mod tests;
