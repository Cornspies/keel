//! Importing a repository from GitHub or Gitea (and Forgejo): its git
//! data and Git LFS files, then optionally its labels, milestones, issues
//! and pull requests (with their numbers, comments and reviews), releases
//! and wiki.
//!
//! keel-mirror's import worker talks to the source's API and hands what it
//! finds to the functions here, which write it directly: imports don't
//! notify anyone or send webhooks. Imported authors have no account here;
//! their profile on the source is kept with what they wrote.

use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::mirrors::{Errand, FETCH_LIMIT, MirrorRemote, account, account_of_repo, fits, json_ids, parse_mirror_url};
use crate::secrets::Purpose;
use crate::users::in_use;
use crate::{Core, Release, Repo, Result, User, invalid, now, one_line};

/// Where a repository is imported from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ImportService {
    GitHub,
    /// Gitea, Forgejo (e.g. Codeberg) and their compatible API.
    Gitea,
}

impl ImportService {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::GitHub => "github",
            Self::Gitea => "gitea",
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::GitHub => "GitHub",
            Self::Gitea => "Gitea",
        }
    }
}

/// A source repository's addresses.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImportSource {
    pub service: ImportService,
    /// Its page, e.g. `https://github.com/ada/engine`.
    pub url: String,
    /// Its API, e.g. `https://api.github.com/repos/ada/engine`.
    pub api_url: String,
    /// What git clones, e.g. `https://github.com/ada/engine.git`.
    pub git_url: String,
    /// The suggested name here.
    pub name: String,
}

/// Works out the source from a repository's page or clone URL: GitHub for
/// github.com, Gitea's API otherwise.
pub fn import_source(url: &str) -> Result<ImportSource> {
    let parsed = parse_mirror_url(url)?;
    if parsed.username.is_some() {
        return invalid("Leave credentials out of the URL; give an access token instead.");
    }
    let (scheme, rest) = parsed.url.split_once("://").expect("parsed");
    let (authority, path) = rest.split_once('/').unwrap_or((rest, ""));
    let parts: Vec<&str> = path.trim_matches('/').split('/').filter(|p| !p.is_empty()).collect();
    let [owner, name] = parts.as_slice() else {
        return invalid("Enter the repository's address, like https://github.com/owner/name.");
    };
    let name = name.strip_suffix(".git").unwrap_or(name);
    let host = parsed.host.to_ascii_lowercase();
    let (service, api_url) = if host == "github.com" || host == "www.github.com" {
        (ImportService::GitHub, format!("https://api.github.com/repos/{owner}/{name}"))
    } else {
        (ImportService::Gitea, format!("{scheme}://{authority}/api/v1/repos/{owner}/{name}"))
    };
    let base = if service == ImportService::GitHub { "https://github.com".to_owned() } else { format!("{scheme}://{authority}") };
    Ok(ImportSource {
        service,
        url: format!("{base}/{owner}/{name}"),
        git_url: format!("{base}/{owner}/{name}.git"),
        api_url,
        name: name.to_owned(),
    })
}

/// What to bring along besides the git data.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ImportOptions {
    pub issues: bool,
    pub releases: bool,
    pub wiki: bool,
}

/// An import's state, for the repository's page.
#[derive(Clone, Debug, PartialEq, Eq, sqlx::FromRow)]
pub struct Import {
    pub repo_id: i64,
    pub service: String,
    pub url: String,
    pub api_url: String,
    pub with_issues: bool,
    pub with_releases: bool,
    pub with_wiki: bool,
    /// `queued`, `running`, `done` or `failed`.
    pub status: String,
    pub progress: String,
    pub error: Option<String>,
    pub created_by: Option<i64>,
    pub created_at: i64,
    pub finished_at: Option<i64>,
}

impl Import {
    pub fn service(&self) -> ImportService {
        if self.service == "github" { ImportService::GitHub } else { ImportService::Gitea }
    }

    pub fn in_progress(&self) -> bool {
        matches!(self.status.as_str(), "queued" | "running")
    }

    /// Whether the repository's page mentions it: while it runs, and for a
    /// week after it ended with problems.
    pub fn worth_showing(&self) -> bool {
        self.in_progress() || (self.error.is_some() && self.finished_at.is_some_and(|t| now() - t < 7 * 86400))
    }
}

/// A label from the source.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImportedLabel {
    pub name: String,
    /// `#rrggbb` or `rrggbb`.
    pub color: String,
    pub description: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImportedMilestone {
    pub title: String,
    pub description: String,
    pub due_on: Option<i64>,
    pub closed: bool,
    pub created_at: i64,
    pub closed_at: Option<i64>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImportedPull {
    pub base_ref: String,
    pub head_ref: String,
    /// `head_ref` is in another repository on the source, such as a fork
    /// (or it's not known to be in this one). That it's called like a branch
    /// here means nothing then.
    pub from_fork: bool,
    pub head_commit: Option<String>,
    /// What the source says about where it began, true or not: the commit
    /// it branched off from, and one that its base branch was at then.
    pub merge_base: Option<String>,
    pub base_commit: Option<String>,
    pub merge_commit: Option<String>,
    pub merged_at: Option<i64>,
    pub draft: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImportedIssue {
    pub number: i64,
    pub title: String,
    pub body: String,
    /// The author's profile on the source.
    pub author: String,
    /// `open`, `closed` or (pull requests) `merged`.
    pub state: String,
    pub created_at: i64,
    pub updated_at: i64,
    pub closed_at: Option<i64>,
    pub labels: Vec<String>,
    pub milestone: Option<String>,
    pub pull: Option<ImportedPull>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportedComment {
    pub issue_number: i64,
    /// `comment`, `approved` or `changes_requested`.
    pub kind: String,
    pub body: String,
    pub author: String,
    pub created_at: i64,
    pub updated_at: i64,
    /// Reviews: the commit reviewed.
    pub commit_id: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportedRelease {
    pub tag: String,
    pub title: String,
    pub notes: String,
    pub draft: bool,
    pub prerelease: bool,
    pub author: String,
    pub created_at: i64,
    pub published_at: Option<i64>,
}

/// How long an imported text may be, in bytes. GitHub's issues and comments
/// have at most 65,536 characters, of up to 4 bytes each. (Pages show texts
/// of that length whole: see `shown_text!`.)
const MAX_TEXT: usize = 256 * 1024;
/// And the description of a milestone, as for those made here.
const MAX_DESCRIPTION: usize = 10_000;

/// How long after the end of an import couldn't be recorded it's tried again.
const RECORD_AGAIN: Duration = if cfg!(test) { Duration::from_millis(50) } else { Duration::from_secs(30) };

/// `text` with at most `max` bytes, and a note if that's not all of it.
fn cut(text: &str, max: usize) -> String {
    if text.len() <= max {
        return text.to_owned();
    }
    format!("{}\n\n*(The rest was too long to import.)*", &text[..text.floor_char_boundary(max)])
}

/// The first `max` characters: names, addresses and the like, of which no
/// real one is longer.
pub(crate) fn first(max: usize, text: &str) -> String {
    text.chars().take(max).collect()
}

/// What went wrong with another server, for the repository's page. Some of
/// it may be what that one said, which can be anything.
pub(crate) fn short_error(error: &str) -> String {
    first(2000, error)
}

/// `id` if it can be a commit's: some servers send other things, such as an
/// empty text for a pull request that was merged without a merge commit.
fn commit_id(id: &str) -> Option<String> {
    keel_git::Oid::from_str(id).ok().filter(|_| id.len() == 40).map(|id| id.to_string())
}

/// The first `max` characters of a name, as [`one_line`].
fn first_line(max: usize, name: &str) -> String {
    one_line(&first(max, name.trim_start_matches(|c: char| c.is_whitespace() || c.is_control())))
}

/// A label's name as it's stored, which is how issues name it.
fn label_name(name: &str) -> String {
    first_line(50, name)
}

/// A milestone's title as it's stored, which is how issues name it.
fn milestone_title(title: &str) -> String {
    first_line(100, title)
}

/// The nearest of keel's label colors to an `rrggbb` color.
pub fn label_color(hex: &str) -> &'static str {
    // Another keel says it like this.
    if let Some(name) = crate::LABEL_COLORS.iter().find(|name| **name == hex) {
        return name;
    }
    let hex = hex.trim_start_matches('#');
    let Ok(v) = u32::from_str_radix(hex, 16) else { return "gray" };
    if hex.len() != 6 {
        return "gray";
    }
    let (r, g, b) = (((v >> 16) & 255) as f32 / 255.0, ((v >> 8) & 255) as f32 / 255.0, (v & 255) as f32 / 255.0);
    let (max, min) = (r.max(g).max(b), r.min(g).min(b));
    let (light, chroma) = ((max + min) / 2.0, max - min);
    if chroma < 0.12 {
        return "gray";
    }
    let hue = if max == r {
        60.0 * ((g - b) / chroma).rem_euclid(6.0)
    } else if max == g {
        60.0 * ((b - r) / chroma + 2.0)
    } else {
        60.0 * ((r - g) / chroma + 4.0)
    };
    match hue {
        h if !(15.0..345.0).contains(&h) => "red",
        h if h < 45.0 && light < 0.4 => "brown",
        h if h < 40.0 => "orange",
        h if h < 70.0 => "yellow",
        h if h < 160.0 => "green",
        h if h < 200.0 => "teal",
        h if h < 245.0 => "blue",
        h if h < 290.0 => "purple",
        _ => "pink",
    }
}

impl Core {
    pub fn import_wakeup(&self) -> Arc<tokio::sync::Notify> {
        self.import_wakeup.clone()
    }

    /// Creates `owner/name` and queues importing `source` into it.
    #[allow(clippy::too_many_arguments)]
    pub async fn create_import(
        &self,
        owner: &User,
        by: &User,
        name: &str,
        description: &str,
        is_private: bool,
        source: &ImportSource,
        token: &str,
        options: ImportOptions,
    ) -> Result<Repo> {
        let (git, api) = (parse_mirror_url(&source.git_url)?, parse_mirror_url(&source.api_url)?);
        self.check_mirror_host(&git, Some(by.id)).await?;
        if api.host != git.host {
            self.check_mirror_host(&api, Some(by.id)).await?;
        }
        self.check_storage(owner.id, 1).await?;
        let repo = self.create_repo(owner, name, description, is_private).await?;
        sqlx::query(
            "INSERT INTO imports (repo_id, service, url, api_url, token, with_issues, with_releases, with_wiki, created_by, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
        )
        .bind(repo.id)
        .bind(source.service.as_str())
        .bind(&source.url)
        .bind(&source.api_url)
        .bind(self.seal(Purpose::Import, token.trim())?)
        .bind(options.issues)
        .bind(options.releases)
        .bind(options.wiki)
        .bind(by.id)
        .bind(now())
        .execute(&self.db)
        .await?;
        self.import_wakeup.notify_one();
        Ok(repo)
    }

    pub async fn import(&self, repo_id: i64) -> Result<Option<Import>> {
        Ok(sqlx::query_as(
            "SELECT repo_id, service, url, api_url, with_issues, with_releases, with_wiki, status, progress, error,
                created_by, created_at, finished_at
             FROM imports WHERE repo_id = ?1",
        )
        .bind(repo_id)
        .fetch_optional(&self.db)
        .await?)
    }

    /// The access token of a running import.
    pub async fn import_token(&self, repo_id: i64) -> Result<String> {
        let (token,): (String,) = sqlx::query_as("SELECT token FROM imports WHERE repo_id = ?1")
            .bind(repo_id)
            .fetch_one(&self.db)
            .await?;
        self.unseal(Purpose::Import, &token)
    }

    /// Takes the next queued import, if any, except for the accounts `busy`,
    /// marking it as running: its repository, and which account it's for
    /// (see [`account!`]).
    pub async fn claim_import(&self, busy: &[i64]) -> Result<Option<(i64, i64)>> {
        Ok(sqlx::query_as(concat!(
            "UPDATE imports SET status = 'running', progress = 'Starting'
             WHERE repo_id = (SELECT i.repo_id FROM imports i JOIN repositories r ON r.id = i.repo_id
                              JOIN users u ON u.id = r.owner_id
                              WHERE i.status = 'queued' AND ",
            in_use!(),
            "                   AND ",
            account!(),
            " NOT IN (SELECT value FROM json_each(?1))
                              ORDER BY i.created_at LIMIT 1)
             RETURNING repo_id, ",
            account_of_repo!(),
        ))
        .bind(json_ids(busy)?)
        .fetch_optional(&self.db)
        .await?)
    }

    /// Imports that were running when the server stopped won't finish.
    pub async fn fail_interrupted_imports(&self) -> Result<()> {
        sqlx::query(
            "UPDATE imports SET status = 'failed', error = 'The server restarted during the import.', token = '',
                finished_at = ?1
             WHERE status = 'running'",
        )
        .bind(now())
        .execute(&self.db)
        .await?;
        Ok(())
    }

    /// Says what the import into `repo_id` is doing. An error if it must
    /// stop.
    pub async fn set_import_progress(&self, repo_id: i64, progress: &str) -> Result<()> {
        if let Err(why) = self.import_goes_on(repo_id).await? {
            return invalid(why);
        }
        sqlx::query("UPDATE imports SET progress = ?2 WHERE repo_id = ?1").bind(repo_id).bind(progress).execute(&self.db).await?;
        Ok(())
    }

    /// Whether the import into `repo_id`, which is running, is to go on, or
    /// why not.
    pub(crate) async fn import_goes_on(&self, repo_id: i64) -> Result<Result<(), &'static str>> {
        let row: Option<(bool,)> = sqlx::query_as(concat!(
            "SELECT ",
            in_use!(),
            " FROM imports i JOIN repositories r ON r.id = i.repo_id JOIN users u ON u.id = r.owner_id WHERE i.repo_id = ?1"
        ))
        .bind(repo_id)
        .fetch_optional(&self.db)
        .await?;
        Ok(match row {
            Some((true,)) => Ok(()),
            Some((false,)) => Err("The account that owns the repository was disabled."),
            None => Err("The repository was deleted."),
        })
    }

    /// [`with_remote`](Self::with_remote) for an import, which can end while
    /// it waits.
    async fn import_from<T: Send + 'static>(
        &self,
        repo_id: i64,
        remote: &MirrorRemote,
        f: impl FnOnce(&keel_git::Remote<'_>) -> keel_git::Result<T> + Send + 'static,
    ) -> Result<T> {
        match self.with_remote(repo_id, remote, Errand::Import, f).await? {
            Some(done) => Ok(done),
            None => invalid(self.import_goes_on(repo_id).await?.err().unwrap_or("The import was stopped.")),
        }
    }

    /// Records how the import ended, forgetting its token. Nobody can open
    /// issues there before that, so if it can't be done (an import can fill
    /// the disk), it's tried again until it works.
    pub async fn finish_import(&self, repo_id: i64, error: Option<&str>) {
        while let Err(e) = self.record_end(repo_id, error).await {
            tracing::warn!(repo = repo_id, "recording how an import ended: {e}");
            tokio::time::sleep(RECORD_AGAIN).await;
        }
        if let Some(e) = error {
            tracing::info!(repo = repo_id, "import failed: {e}");
        }
        self.remove_files_if_gone(repo_id).await;
    }

    async fn record_end(&self, repo_id: i64, error: Option<&str>) -> Result<()> {
        sqlx::query(
            "UPDATE imports SET status = ?2, error = ?3, progress = '', token = '', finished_at = ?4 WHERE repo_id = ?1",
        )
        .bind(repo_id)
        .bind(if error.is_some() { "failed" } else { "done" })
        .bind(error.map(short_error))
        .bind(now())
        .execute(&self.db)
        .await?;
        sqlx::query("UPDATE repositories SET updated_at = ?2 WHERE id = ?1").bind(repo_id).bind(now()).execute(&self.db).await?;
        Ok(())
    }

    /// Where to fetch git data from, with the token as credentials.
    pub async fn import_remote(&self, repo_id: i64, git_url: &str) -> Result<MirrorRemote> {
        let token = self.import_token(repo_id).await?;
        let username = if token.is_empty() { String::new() } else { "oauth2".to_owned() };
        Ok(MirrorRemote { url: git_url.to_owned(), username, password: token })
    }

    /// Fetches the branches and tags, and with `pulls` the heads of pull
    /// requests, handled like a push. Returns the Git LFS files the commits
    /// need. Fails if somebody pushed to the repository before that.
    pub async fn import_git(&self, repo_id: i64, remote: &MirrorRemote, pulls: bool) -> Result<Vec<(String, u64)>> {
        // git has no size limit for fetches (as it has for pushes), so the
        // fetch is refused, keeping nothing, if it brings more than the
        // owner may still store.
        let room = self.reserve_growing(self.owner_of(repo_id).await?, 1).await?;
        let before = self.ref_snapshot(repo_id).await?;
        let path = self.config.repo_path(repo_id);
        let fetch = move |r: &keel_git::Remote<'_>| Ok((keel_git::import_fetch(&path, r, FETCH_LIMIT, pulls, fits(&room))?, room));
        let (wanted, room) = self.import_from(repo_id, remote, fetch).await?;
        self.count_arrived(repo_id, Some(&room)).await;
        let changes = keel_git::ref_changes(&before, &self.ref_snapshot(repo_id).await?);
        self.after_push(repo_id, None, changes).await?;
        Ok(wanted)
    }

    /// Fetches the source's wiki, if it has one. Returns whether it did.
    pub async fn import_wiki(&self, repo: &Repo, remote: &MirrorRemote) -> Result<bool> {
        let wiki_url = format!("{}.wiki.git", remote.url.strip_suffix(".git").unwrap_or(&remote.url));
        let wiki = MirrorRemote { url: wiki_url, ..remote.clone() };
        let path = self.config.repo_path(repo.id);
        match self.import_from(repo.id, &wiki, move |r| keel_git::ls_remote(&path, r)).await {
            Ok(refs) if !refs.is_empty() => {}
            // No wiki (or an empty one).
            _ => return Ok(false),
        }
        self.ensure_wiki(repo.id).await?;
        let git = self.wiki_path(repo.id);
        let room = self.reserve_growing(self.owner_of(repo.id).await?, 1).await?;
        // (Wikis have no Git LFS files.)
        let fetch = move |r: &keel_git::Remote<'_>| keel_git::import_fetch(&git, r, FETCH_LIMIT, false, fits(&room)).map(|_| room);
        let room = self.import_from(repo.id, &wiki, fetch).await?;
        // Maintenance (and a HEAD pointing at an existing branch).
        self.after_wiki_change(repo, None, Vec::new(), Some(Arc::new(room))).await;
        Ok(true)
    }

    // -- Data ---------------------------------------------------------------

    /// Adds labels, or updates those with the same name, as long as there
    /// are no more than a repository can have. Returns whether there was
    /// room for all of them.
    pub async fn import_labels(&self, repo_id: i64, labels: &[ImportedLabel]) -> Result<bool> {
        let mut all = true;
        for l in labels {
            let name = label_name(&l.name);
            if name.is_empty() {
                continue;
            }
            let done = sqlx::query(
                "INSERT INTO labels (repo_id, name, color, description, created_at)
                 SELECT ?1, ?2, ?3, ?4, ?5 WHERE (SELECT COUNT(*) FROM labels WHERE repo_id = ?1) < ?6
                 ON CONFLICT DO UPDATE SET color = excluded.color, description = excluded.description",
            )
            .bind(repo_id)
            .bind(&name)
            .bind(label_color(&l.color))
            .bind(first_line(200, &l.description))
            .bind(now())
            .bind(crate::labels::MAX_LABELS)
            .execute(&self.db)
            .await?;
            all &= done.rows_affected() > 0;
        }
        Ok(all)
    }

    /// Adds milestones, except for those whose title there is already, as
    /// long as there are no more than a repository can have. Returns whether
    /// there was room for all of them.
    pub async fn import_milestones(&self, repo_id: i64, milestones: &[ImportedMilestone]) -> Result<bool> {
        let mut all = true;
        for m in milestones {
            let done = sqlx::query(
                "INSERT INTO milestones (repo_id, title, description, due_on, state, created_at, closed_at)
                 SELECT ?1, ?2, ?3, ?4, ?5, ?6, ?7 WHERE (SELECT COUNT(*) FROM milestones WHERE repo_id = ?1) < ?8
                 ON CONFLICT DO NOTHING",
            )
            .bind(repo_id)
            .bind(milestone_title(&m.title))
            .bind(cut(&m.description, MAX_DESCRIPTION))
            .bind(m.due_on)
            .bind(if m.closed { "closed" } else { "open" })
            .bind(m.created_at)
            .bind(m.closed_at)
            .bind(crate::milestones::MAX_MILESTONES)
            .execute(&self.db)
            .await?;
            all &= done.rows_affected() > 0;
        }
        if all {
            return Ok(true);
        }
        let (count,): (i64,) =
            sqlx::query_as("SELECT COUNT(*) FROM milestones WHERE repo_id = ?1").bind(repo_id).fetch_one(&self.db).await?;
        Ok(count < crate::milestones::MAX_MILESTONES)
    }

    /// Adds an issue or pull request with its number. `false` if the
    /// number is taken.
    pub async fn import_issue(&self, repo_id: i64, i: &ImportedIssue) -> Result<bool> {
        let mut tx = self.write_tx().await?;
        let state = match i.state.as_str() {
            "merged" if i.pull.is_some() => "merged",
            "closed" | "merged" => "closed",
            _ => "open",
        };
        let inserted: Option<(i64,)> = sqlx::query_as(
            "INSERT INTO issues (repo_id, number, author_id, original_author, title, body, is_pull, state, created_at,
                updated_at, closed_at, milestone_id)
             SELECT ?1, ?2, NULL, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10,
                (SELECT id FROM milestones WHERE repo_id = ?1 AND title = ?11)
             WHERE NOT EXISTS (SELECT 1 FROM deleted_pulls WHERE repo_id = ?1 AND number = ?2)
             ON CONFLICT DO NOTHING RETURNING id",
        )
        .bind(repo_id)
        .bind(i.number)
        .bind(first(500, &i.author))
        .bind(first_line(256, &i.title))
        .bind(cut(&i.body, MAX_TEXT))
        .bind(i.pull.is_some())
        .bind(state)
        .bind(i.created_at)
        .bind(i.updated_at.max(i.created_at))
        .bind(i.closed_at.filter(|_| state != "open"))
        .bind(i.milestone.as_deref().map(milestone_title))
        .fetch_optional(&mut *tx)
        .await?;
        let Some((id,)) = inserted else { return Ok(false) };
        for label in i.labels.iter().take(crate::labels::MAX_ISSUE_LABELS) {
            sqlx::query(
                "INSERT OR IGNORE INTO issue_labels (issue_id, label_id)
                 SELECT ?1, id FROM labels WHERE repo_id = ?2 AND name = ?3",
            )
            .bind(id)
            .bind(repo_id)
            .bind(label_name(label))
            .execute(&mut *tx)
            .await?;
        }
        if let Some(p) = &i.pull {
            sqlx::query(
                "INSERT INTO pull_requests (issue_id, base_ref, head_ref, head_repo_id, head_commit, merge_commit, merged_at, is_draft,
                    told_merge_base, told_base)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            )
            .bind(id)
            .bind(first(250, &p.base_ref))
            .bind(first(250, &p.head_ref))
            .bind((!p.from_fork).then_some(repo_id))
            .bind(p.head_commit.as_deref().and_then(commit_id))
            .bind(p.merge_commit.as_deref().and_then(commit_id))
            .bind(p.merged_at)
            .bind(p.draft)
            .bind(p.merge_base.as_deref().and_then(commit_id))
            .bind(p.base_commit.as_deref().and_then(commit_id))
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(true)
    }

    /// Adds comments and reviews to the issues that they name, but for those
    /// that there aren't, or that have as many as they can have. They are
    /// shown in the order in which they were added.
    pub async fn import_comments(&self, repo_id: i64, comments: &[ImportedComment]) -> Result<()> {
        let mut tx = self.write_tx().await?;
        for c in comments {
            let kind = match c.kind.as_str() {
                "approved" | "changes_requested" => c.kind.as_str(),
                _ => "comment",
            };
            let issue: Option<(i64,)> = sqlx::query_as(
                "UPDATE issues SET comment_count = comment_count + ?3
                 WHERE repo_id = ?1 AND number = ?2 AND comment_count < ?4 RETURNING id",
            )
            .bind(repo_id)
            .bind(c.issue_number)
            // As everywhere: reviews without a text don't.
            .bind(kind == "comment" || !c.body.is_empty())
            .bind(crate::issues::MAX_COMMENTS)
            .fetch_optional(&mut *tx)
            .await?;
            let Some((issue_id,)) = issue else { continue };
            sqlx::query(
                "INSERT INTO comments (issue_id, author_id, original_author, kind, body, created_at, updated_at, commit_id)
                 VALUES (?1, NULL, ?2, ?3, ?4, ?5, ?6, ?7)",
            )
            .bind(issue_id)
            .bind(first(500, &c.author))
            .bind(kind)
            .bind(cut(&c.body, MAX_TEXT))
            .bind(c.created_at)
            .bind(c.updated_at.max(c.created_at))
            .bind(c.commit_id.as_deref().and_then(commit_id))
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(())
    }

    /// Adds a release (its tag must have been imported). `None` if the
    /// repository already has one for the tag, or there can't be such a tag.
    pub async fn import_release(&self, repo_id: i64, r: &ImportedRelease) -> Result<Option<Release>> {
        if r.tag.len() > 250 || !keel_git::valid_ref_name(&format!("refs/tags/{}", r.tag)) {
            return Ok(None);
        }
        let inserted: Option<(i64,)> = sqlx::query_as(
            "INSERT INTO releases (repo_id, tag, title, notes, draft, prerelease, original_author, created_at, published_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9) ON CONFLICT DO NOTHING RETURNING id",
        )
        .bind(repo_id)
        .bind(&r.tag)
        .bind(first_line(200, &r.title))
        .bind(cut(&r.notes, MAX_TEXT))
        .bind(r.draft)
        .bind(r.prerelease)
        .bind(first(500, &r.author))
        .bind(r.created_at)
        .bind(r.published_at.filter(|_| !r.draft))
        .fetch_optional(&self.db)
        .await?;
        match inserted {
            Some((id,)) => self.release(repo_id, id).await,
            None => Ok(None),
        }
    }

    /// The numbers of the pull requests that nobody has [found the beginning
    /// of](Self::find_beginning) yet: of the `open` ones, or of the others.
    pub async fn without_beginning(&self, repo_id: i64, open: bool) -> Result<Vec<i64>> {
        let numbers: Vec<(i64,)> = sqlx::query_as(
            "SELECT i.number FROM issues i JOIN pull_requests p ON p.issue_id = i.id
             WHERE i.repo_id = ?1 AND (i.state = 'open') = ?2 AND p.base_commit IS NULL ORDER BY i.number",
        )
        .bind(repo_id)
        .bind(open)
        .fetch_all(&self.db)
        .await?;
        Ok(numbers.into_iter().map(|(number,)| number).collect())
    }
}

#[cfg(test)]
mod tests {
    use keel_git::Oid;

    use super::*;

    #[test]
    fn sources() {
        let gh = import_source("https://github.com/ada/engine.git").unwrap();
        assert_eq!(gh.service, ImportService::GitHub);
        assert_eq!(gh.api_url, "https://api.github.com/repos/ada/engine");
        assert_eq!((gh.url.as_str(), gh.name.as_str()), ("https://github.com/ada/engine", "engine"));
        let gitea = import_source("https://codeberg.org/ada/engine/").unwrap();
        assert_eq!(gitea.service, ImportService::Gitea);
        assert_eq!(gitea.api_url, "https://codeberg.org/api/v1/repos/ada/engine");
        assert_eq!(gitea.git_url, "https://codeberg.org/ada/engine.git");
        let port = import_source("http://127.0.0.1:3000/ada/engine").unwrap();
        assert_eq!(port.api_url, "http://127.0.0.1:3000/api/v1/repos/ada/engine");
        for bad in ["https://github.com/ada", "https://github.com/ada/engine/issues", "ftp://x/a/b", "https://u:p@github.com/a/b"] {
            assert!(import_source(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn colors() {
        assert_eq!(label_color("d73a4a"), "red");
        assert_eq!(label_color("#0075ca"), "blue");
        assert_eq!(label_color("a2eeef"), "teal");
        assert_eq!(label_color("7057ff"), "purple");
        assert_eq!(label_color("008672"), "teal");
        assert_eq!(label_color("e4e669"), "yellow");
        assert_eq!(label_color("ffffff"), "gray");
        assert_eq!(label_color("0e8a16"), "green");
        assert_eq!(label_color("d876e3"), "pink");
        assert_eq!(label_color("nonsense"), "gray");
        for name in crate::LABEL_COLORS {
            assert_eq!(label_color(name), *name);
        }
    }

    /// While others are imported with their numbers, nobody opens new ones.
    #[tokio::test]
    async fn numbers_stay_free() {
        use crate::fork_commits::tests::{forked, has};
        let (core, _dir, work, [_, _, eve], repo, fork) = forked(50 << 20).await;
        work.branch("topic", "main");
        let head = work.commit("b", "1");
        work.push(&core, &fork, "topic");
        for (status, with_issues, waits) in
            [("queued", true, true), ("running", true, true), ("running", false, false), ("done", true, false), ("failed", true, false)]
        {
            sqlx::query(
                "INSERT OR REPLACE INTO imports (repo_id, service, url, api_url, with_issues, status, created_at)
                 VALUES (?1, 'gitea', '', '', ?2, ?3, 0)",
            )
            .bind(repo.id)
            .bind(with_issues)
            .bind(status)
            .execute(&core.db)
            .await
            .unwrap();
            let opened = [
                core.create_issue(repo.id, &eve, "Mine", "").await,
                core.create_pull(&repo, &eve, "Mine", "", "main", &fork, "topic", false).await,
            ];
            for opened in opened {
                let refused = matches!(&opened, Err(crate::Error::Invalid(m)) if m.contains("being imported"));
                assert_eq!(refused, waits, "{status}: {opened:?}");
            }
            assert_eq!(has(&core, &repo, head).await, !waits, "nothing was copied");
        }
    }

    #[tokio::test]
    async fn ends_that_cannot_be_recorded_at_once() {
        let (core, _dir) = Core::for_tests().await;
        let ada = core.register("ada", "ada@example.com", "password1").await.unwrap();
        let repo = core.create_repo(&ada, "engine", "", false).await.unwrap();
        for sql in [
            "INSERT INTO imports (repo_id, service, url, api_url, with_issues, status, created_at)
             VALUES (1, 'gitea', '', '', 1, 'running', 0)",
            "CREATE TRIGGER full BEFORE UPDATE ON imports BEGIN SELECT RAISE(ABORT, 'the disk is full'); END",
        ] {
            sqlx::query(sql).execute(&core.db).await.unwrap();
        }
        let ending = {
            let core = core.clone();
            tokio::spawn(async move { core.finish_import(repo.id, None).await })
        };
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(core.create_issue(repo.id, &ada, "One", "").await.is_err());
        sqlx::query("DROP TRIGGER full").execute(&core.db).await.unwrap();
        ending.await.unwrap();
        assert_eq!(core.import(repo.id).await.unwrap().unwrap().status, "done");
        core.create_issue(repo.id, &ada, "One", "").await.unwrap();
    }

    #[tokio::test]
    async fn importing_data() {
        let (core, _dir) = Core::for_tests().await;
        let ada = core.register("ada", "ada@example.com", "password1").await.unwrap();
        let repo = core.create_repo(&ada, "engine", "", false).await.unwrap();
        core.import_labels(repo.id, &[
            ImportedLabel { name: "bug".into(), color: "#0075ca".into(), description: "Broken".into() },
            ImportedLabel { name: "perf".into(), color: "e4e669".into(), description: String::new() },
        ])
        .await
        .unwrap();
        let labels = core.labels(repo.id).await.unwrap();
        assert_eq!(labels.iter().find(|l| l.name == "bug").unwrap().color, "blue", "updated");
        let milestone = ImportedMilestone {
            title: "v1".into(),
            description: String::new(),
            due_on: None,
            closed: false,
            created_at: 1,
            closed_at: None,
        };
        assert!(core.import_milestones(repo.id, &[milestone]).await.unwrap());
        let issue = ImportedIssue {
            number: 7,
            title: "Crash".into(),
            body: "Boom".into(),
            author: "https://github.com/octocat".into(),
            state: "closed".into(),
            created_at: 100,
            updated_at: 200,
            closed_at: Some(200),
            labels: vec!["BUG".into(), "missing".into()],
            milestone: Some("v1".into()),
            pull: None,
        };
        assert!(core.import_issue(repo.id, &issue).await.unwrap());
        assert!(!core.import_issue(repo.id, &issue).await.unwrap(), "the number is taken");
        let comment = ImportedComment {
            issue_number: 7,
            kind: "comment".into(),
            body: "Same".into(),
            author: "https://github.com/hubot".into(),
            created_at: 150,
            updated_at: 150,
            commit_id: None,
        };
        let approved = ImportedComment { kind: "approved".into(), body: String::new(), ..comment.clone() };
        let elsewhere = ImportedComment { issue_number: 99, ..comment.clone() };
        core.import_comments(repo.id, &[comment.clone(), elsewhere, approved]).await.unwrap();

        let found = core.issue(repo.id, 7).await.unwrap().unwrap();
        assert_eq!((found.state.as_str(), found.author, found.comment_count), ("closed", None, 1));
        assert_eq!(found.original_author.as_deref(), Some("https://github.com/octocat"));
        assert_eq!(core.labels_of(&[found.id]).await.unwrap()[&found.id].len(), 1);
        let comments = core.comments(found.id).await.unwrap();
        assert_eq!(comments[0].original_author.as_deref(), Some("https://github.com/hubot"));
        assert_eq!(comments.iter().map(|c| c.kind.as_str()).collect::<Vec<_>>(), ["comment", "approved"]);
        // No more than people can write here.
        core.import_comments(repo.id, &vec![comment; 2_600]).await.unwrap();
        assert_eq!(core.issue(repo.id, 7).await.unwrap().unwrap().comment_count, crate::issues::MAX_COMMENTS);
        assert_eq!(core.comments(found.id).await.unwrap().len() as i64, crate::issues::MAX_COMMENTS + 1);
        // New issues continue after the imported numbers.
        assert_eq!(core.create_issue(repo.id, &ada, "Next", "").await.unwrap().number, 8);

        let release = ImportedRelease {
            tag: "v1.0".into(),
            title: "First".into(),
            notes: "Notes".into(),
            draft: false,
            prerelease: false,
            author: "https://github.com/octocat".into(),
            created_at: 300,
            published_at: Some(300),
        };
        let r = core.import_release(repo.id, &release).await.unwrap().unwrap();
        assert_eq!((r.author, r.imported_author.as_deref()), (None, Some("https://github.com/octocat")));
        assert!(core.import_release(repo.id, &release).await.unwrap().is_none());
        for tag in ["", "a b", "../x", &"v".repeat(300)] {
            let odd = ImportedRelease { tag: tag.into(), ..release.clone() };
            assert!(core.import_release(repo.id, &odd).await.unwrap().is_none(), "{tag}");
        }
        // It's among the repositories that were changed last.
        sqlx::query("UPDATE repositories SET updated_at = 1").execute(&core.db).await.unwrap();
        core.finish_import(repo.id, None).await;
        assert!(core.repo_by_id(repo.id).await.unwrap().unwrap().updated_at > 1);
    }

    /// The branch of an imported pull request can be in a fork that's not
    /// here. That there's one of the same name here means nothing.
    #[tokio::test]
    async fn from_a_fork_there() {
        let (core, _dir) = Core::for_tests().await;
        let ada = core.register("ada", "ada@example.com", "password1").await.unwrap();
        let repo = core.create_repo(&ada, "engine", "", false).await.unwrap();
        let work = crate::pulls::tests::Work::new();
        work.push(&core, &repo, "main");
        let main = work.tip();
        work.branch("theirs", "main");
        let theirs = work.commit("b", "1");
        let path = core.repo_path(&repo);
        work.git(&["push", "-q", path.to_str().unwrap(), "theirs:refs/heads/tmp"]);
        let there = keel_git::GitRepo::open(&path).unwrap();
        for number in [1, 2] {
            there.update_ref(&crate::pull_ref(number), Some(theirs), None).unwrap();
        }
        there.update_ref("refs/heads/tmp", None, None).unwrap();
        let pull = |number: i64, state: &str| ImportedIssue {
            number,
            title: "From a fork".into(),
            body: String::new(),
            author: "https://github.com/octocat".into(),
            state: state.into(),
            created_at: 100,
            updated_at: 200,
            closed_at: None,
            labels: Vec::new(),
            milestone: None,
            pull: Some(ImportedPull {
                base_ref: "main".into(),
                head_ref: "main".into(),
                from_fork: true,
                head_commit: Some(theirs.to_string()),
                merge_base: None,
                base_commit: None,
                merge_commit: None,
                merged_at: None,
                draft: false,
            }),
        };
        core.import_issue(repo.id, &pull(1, "open")).await.unwrap();
        core.import_issue(repo.id, &pull(2, "closed")).await.unwrap();
        core.find_beginning(repo.id, 1).await.unwrap();

        // Commits of `main` aren't theirs.
        work.git(&["checkout", "-q", "main"]);
        let more = work.commit("c", "1");
        work.push(&core, &repo, "main");
        core.after_push(repo.id, Some(ada.id), vec![keel_git::RefChange::branch("main", Some(main), Some(more))]).await.unwrap();
        core.finish().await;
        let issue = core.issue(repo.id, 1).await.unwrap().unwrap();
        let first = core.pull(issue.id).await.unwrap().unwrap();
        assert_eq!((issue.state.as_str(), first.head_commit, first.base_commit), ("open", Some(theirs.to_string()), Some(main.to_string())));
        assert_eq!(core.comments(issue.id).await.unwrap().len(), 0, "nothing happened to it");
        assert!(core.head_to_delete(&issue, &core.pull(issue.id).await.unwrap().unwrap(), &ada).await.unwrap().is_none());
        let merged = core.merge_pull(&repo, &issue, &ada, keel_git::MergeStyle::Merge, true, None).await.unwrap();
        assert!(there.is_ancestor(theirs, merged).unwrap() && there.branch_tip("main") == Some(merged));
        assert_eq!(core.issue(repo.id, 1).await.unwrap().unwrap().state, "merged");

        // When a closed one is opened again, it's looked at.
        let closed = core.issue(repo.id, 2).await.unwrap().unwrap();
        core.set_issue_open(&closed, &ada, true).await.unwrap();
        core.finish().await;
        assert_eq!(core.issue(repo.id, 2).await.unwrap().unwrap().state, "merged");
    }

    /// Where pull requests began, however they ended, and whatever the
    /// source says about it.
    #[tokio::test]
    async fn beginnings() {
        let (core, _dir) = Core::for_tests().await;
        let ada = core.register("ada", "ada@example.com", "password1").await.unwrap();
        let repo = core.create_repo(&ada, "engine", "", false).await.unwrap();
        let work = crate::pulls::tests::Work::new();
        let first = work.tip();
        work.branch("one", "main");
        let one = work.commit("b", "1");
        work.git(&["checkout", "-q", "main"]);
        work.commit("a", "2");
        work.git(&["-c", "commit.gpgsign=false", "merge", "-q", "--no-ff", "-m", "merge", "one"]);
        let merge = work.tip();
        // `main` was moved forward to this one, and went on.
        let two = work.commit("c", "1");
        work.git(&["branch", "two"]);
        // For `develop`, which was merged and deleted.
        work.branch("develop", "main");
        let develop = work.commit("d", "1");
        work.branch("three", "develop");
        let three = work.commit("e", "1");
        work.git(&["checkout", "-q", "main"]);
        work.commit("a", "3");
        work.git(&["-c", "commit.gpgsign=false", "merge", "-q", "--no-ff", "-m", "merge", "develop"]);
        let main = work.tip();
        work.branch("four", "main");
        let four = work.commit("f", "1");
        // `main` gets the first commit of this one from another.
        work.branch("part", "main");
        let part = work.commit("g", "1");
        work.branch("five", "part");
        let five = work.commit("h", "1");
        work.git(&["checkout", "-q", "main"]);
        work.git(&["-c", "commit.gpgsign=false", "merge", "-q", "--no-ff", "-m", "merge", "part"]);
        for branch in ["main", "one", "two", "three", "four", "five"] {
            work.push(&core, &repo, branch);
        }
        let there = keel_git::GitRepo::open(&core.repo_path(&repo)).unwrap();
        let tree = Oid::from_str(&work.git(&["rev-parse", "main^{tree}"])).unwrap();
        let gone = Oid::from_str(&"12".repeat(20)).unwrap();

        let id = |id: Oid| Some(id.to_string());
        let merged = ImportedPull {
            base_ref: "main".into(),
            head_ref: "topic".into(),
            from_fork: true,
            head_commit: None,
            merge_base: None,
            base_commit: None,
            merge_commit: None,
            merged_at: Some(200),
            draft: false,
        };
        let by = |commit: Oid| ImportedPull { merge_commit: id(commit), ..merged.clone() };
        let into = |branch: &str| ImportedPull { base_ref: branch.into(), merged_at: None, ..merged.clone() };
        let head = |head: Oid| ImportedPull { head_commit: id(head), ..merged.clone() };
        let told = |merge_base: Oid, base: Oid, pull: ImportedPull| ImportedPull { merge_base: id(merge_base), base_commit: id(base), ..pull };
        let unknown = Some(String::new());
        // What's kept of it, what the source says, and what's found out.
        let cases = [
            ("merged by a commit", "merged", Some(one), by(merge), (id(first), id(one))),
            ("without one", "merged", Some(one), merged.clone(), (id(first), id(one))),
            ("moved forward to it", "merged", Some(two), by(two), (unknown.clone(), id(two))),
            ("where it branched off", "merged", Some(two), told(merge, main, by(two)), (id(merge), id(two))),
            ("where the branch was", "merged", Some(two), told(gone, merge, by(two)), (id(merge), id(two))),
            ("nonsense", "merged", Some(two), told(tree, gone, by(tree)), (unknown.clone(), id(two))),
            ("only what's there anyway", "merged", Some(two), told(two, main, by(two)), (unknown.clone(), id(two))),
            ("no commits at all", "merged", Some(two), ImportedPull { merge_base: Some("12".repeat(1_000)), base_commit: Some("?".into()), ..by(two) }, (unknown.clone(), id(two))),
            ("written anew since", "merged", Some(one), by(gone), (unknown.clone(), id(one))),
            ("into a branch that's gone", "open", Some(three), into("develop"), (unknown.clone(), id(three))),
            ("that's told", "open", Some(three), told(develop, gone, into("develop")), (id(develop), id(three))),
            ("the same, but closed", "closed", Some(three), told(develop, gone, into("develop")), (id(develop), id(three))),
            ("into `main`, as it's called now", "closed", Some(four), into("master"), (id(main), id(four))),
            ("with another commit", "merged", Some(four), head(first), (id(main), id(four))),
            ("without a ref", "merged", None, head(four), (id(main), id(four))),
            ("without its commits", "closed", None, told(main, main, head(gone)), (None, id(gone))),
            ("open", "open", Some(four), told(first, first, into("main")), (id(main), id(four))),
            ("got in unnoticed", "open", Some(one), ImportedPull { head_commit: id(one), ..into("main") }, (id(first), id(one))),
            ("a part got in", "closed", Some(five), into("main"), (id(part), id(five))),
            ("after that", "closed", Some(five), told(gone, main, into("main")), (id(main), id(five))),
        ];
        let numbers = 1..=cases.len() as i64;
        for (number, (what, state, kept, pull, _)) in numbers.clone().zip(&cases) {
            if let Some(kept) = kept {
                there.update_ref(&crate::pull_ref(number), Some(*kept), None).unwrap();
            }
            let issue = ImportedIssue {
                number,
                title: what.to_string(),
                body: String::new(),
                author: "https://github.com/octocat".into(),
                state: state.to_string(),
                created_at: 100,
                updated_at: 200,
                closed_at: Some(200),
                labels: Vec::new(),
                milestone: None,
                pull: Some(pull.clone()),
            };
            assert!(core.import_issue(repo.id, &issue).await.unwrap());
        }
        let mut all = [core.without_beginning(repo.id, true).await.unwrap(), core.without_beginning(repo.id, false).await.unwrap()].concat();
        assert_eq!(all[..5], [10, 11, 17, 18, 1], "the open ones first");
        let eighth = core.issue(repo.id, 8).await.unwrap().unwrap();
        let eighth = core.pull(eighth.id).await.unwrap().unwrap();
        assert_eq!((eighth.told_merge_base, eighth.told_base), (None, None));
        for number in &all {
            let bytes = core.find_beginning(repo.id, *number).await.unwrap();
            let found = cases[*number as usize - 1].4.0.as_ref();
            assert_eq!(bytes, found.map_or(0, String::len));
        }
        all.sort_unstable();
        assert!(all.iter().copied().eq(numbers.clone()));
        for (number, (what, state, .., found)) in numbers.zip(cases) {
            let issue = core.issue(repo.id, number).await.unwrap().unwrap();
            let pull = core.pull(issue.id).await.unwrap().unwrap();
            assert_eq!((pull.base_commit, pull.head_commit), found, "{what}");
            assert_eq!(issue.state, if what == "got in unnoticed" { "merged" } else { state }, "{what}");
        }
        assert_eq!(core.without_beginning(repo.id, false).await.unwrap(), [16], "its commits may still come");
        // One that was deleted meanwhile.
        assert_eq!(core.find_beginning(repo.id, 99).await.unwrap(), 0);
    }

    /// What another server sends has the limits of what people enter here.
    #[tokio::test]
    async fn long_texts_are_cut() {
        assert_eq!(cut("short", 10), "short");
        assert_eq!(cut("äöü", 3), "ä\n\n*(The rest was too long to import.)*");
        assert_eq!([first_line(5, "\0\n a\nbcdef"), first_line(2, "ab\ncd"), first_line(3, "ä b c")], ["a bcd", "ab", "ä b"]);
        let (core, _dir) = Core::for_tests().await;
        let ada = core.register("ada", "ada@example.com", "password1").await.unwrap();
        let repo = core.create_repo(&ada, "engine", "", false).await.unwrap();
        let long = "x".repeat(1_000_000);
        let labels: Vec<ImportedLabel> = (0..crate::labels::MAX_LABELS + 50)
            .map(|n| ImportedLabel { name: format!("label {n}"), color: "e4e669".into(), description: long.clone() })
            .collect();
        assert!(core.import_labels(repo.id, &labels[..500]).await.unwrap());
        assert!(!core.import_labels(repo.id, &labels).await.unwrap(), "no room for more");
        let kept = core.labels(repo.id).await.unwrap();
        assert_eq!(kept.len() as i64, crate::labels::MAX_LABELS);
        assert_eq!(kept.iter().find(|l| l.name == "label 0").unwrap().description.len(), 200);
        let milestone = ImportedMilestone {
            title: long.clone(),
            description: long.clone(),
            due_on: None,
            closed: false,
            created_at: 1,
            closed_at: None,
        };
        core.import_milestones(repo.id, &[milestone]).await.unwrap();
        let issue = ImportedIssue {
            number: 1,
            title: long.clone(),
            body: long.clone(),
            author: long.clone(),
            state: "open".into(),
            created_at: 1,
            updated_at: 1,
            closed_at: None,
            labels: labels.iter().map(|l| l.name.clone()).collect(),
            milestone: Some(long.clone()),
            pull: None,
        };
        assert!(core.import_issue(repo.id, &issue).await.unwrap());
        let found = core.issue(repo.id, 1).await.unwrap().unwrap();
        assert!(found.body.len() < MAX_TEXT + 100 && found.body.ends_with("too long to import.)*"));
        assert_eq!(found.original_author.as_ref().map(String::len), Some(500));
        assert_eq!(core.labels_of(&[found.id]).await.unwrap()[&found.id].len(), crate::labels::MAX_ISSUE_LABELS);
        let (_, title) = core.issue_milestone(&found).await.unwrap().map(|m| (m.id, m.title)).unwrap();
        assert_eq!(title.len(), 100, "found by its shortened title");
    }
}
