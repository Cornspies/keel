//! Searching issues and pull requests with GitHub's qualifiers, in one
//! repository or across all those the viewer can read:
//!
//! `is:open|closed|merged|unmerged|issue|pr`, `state:open|closed`,
//! `label:x` (all of them), `-label:x`, `author:`, `assignee:`,
//! `review-requested:`, `involves:` (author, assignee, commenter or
//! reviewer), `milestone:"v1.0"`, `no:label|assignee|milestone`,
//! `repo:owner/name`, `user:`/`org:` (the owner), `project:owner/name/1`
//! (a repository's board) or `project:org/1` (an organization's),
//! `sort:created-desc`
//! (also `-asc`, `updated-…`, `comments-…`), and words to find in titles
//! and bodies. `@me` is the viewer. Values with spaces go in quotes.

use std::time::Duration;

use serde_json::json;
use sqlx::{AssertSqlSafe, SqliteConnection};

use crate::{Core, Error, Issue, Result, User, invalid};

/// Most words, and most labels, one search can have: each becomes a
/// condition checked for every issue, and anyone can search.
const MAX_TERMS: usize = 10;
/// Longest search, in characters.
const MAX_SEARCH_CHARS: usize = 256;
/// How long a search may take, and before that wait for its turn.
const SEARCH_TIME: Duration = Duration::from_secs(5);

/// How results are ordered.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum IssueSort {
    #[default]
    CreatedDesc,
    CreatedAsc,
    UpdatedDesc,
    UpdatedAsc,
    CommentsDesc,
    CommentsAsc,
}

impl IssueSort {
    pub const ALL: [IssueSort; 6] =
        [Self::CreatedDesc, Self::CreatedAsc, Self::UpdatedDesc, Self::UpdatedAsc, Self::CommentsDesc, Self::CommentsAsc];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::CreatedDesc => "created-desc",
            Self::CreatedAsc => "created-asc",
            Self::UpdatedDesc => "updated-desc",
            Self::UpdatedAsc => "updated-asc",
            Self::CommentsDesc => "comments-desc",
            Self::CommentsAsc => "comments-asc",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::CreatedDesc => "Newest",
            Self::CreatedAsc => "Oldest",
            Self::UpdatedDesc => "Recently updated",
            Self::UpdatedAsc => "Least recently updated",
            Self::CommentsDesc => "Most commented",
            Self::CommentsAsc => "Least commented",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        let s = match s {
            "created" => "created-desc",
            "updated" => "updated-desc",
            "comments" => "comments-desc",
            s => s,
        };
        Self::ALL.into_iter().find(|v| v.as_str() == s)
    }
}

/// Which state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StateFilter {
    Open,
    /// Closed or merged.
    Closed,
    Merged,
    /// Closed pull requests that weren't merged.
    Unmerged,
}

/// A parsed search.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct IssueQuery {
    /// `Some(true)`: pull requests only.
    pub pulls: Option<bool>,
    pub state: Option<StateFilter>,
    pub labels: Vec<String>,
    pub not_labels: Vec<String>,
    pub author: Option<String>,
    pub assignee: Option<String>,
    pub review_requested: Option<String>,
    pub involves: Option<String>,
    pub milestone: Option<String>,
    pub no_label: bool,
    pub no_assignee: bool,
    pub no_milestone: bool,
    /// `Some(true)`: draft pull requests only; `Some(false)`: no drafts.
    pub draft: Option<bool>,
    /// `owner/name`.
    pub repo: Option<String>,
    pub owner: Option<String>,
    /// A board: `owner/name/number`, or `org/number`.
    pub project: Option<String>,
    pub sort: IssueSort,
    /// Words to find in titles and bodies.
    pub text: Vec<String>,
    /// Of the search as written, in characters.
    pub length: usize,
}

impl IssueQuery {
    /// Whether the search is small enough to run.
    fn check(&self) -> Result<()> {
        let labels = self.labels.len() + self.not_labels.len();
        if self.length > MAX_SEARCH_CHARS || self.text.len() > MAX_TERMS || labels > MAX_TERMS {
            return invalid(format!(
                "Searches are at most {MAX_SEARCH_CHARS} characters, with up to {MAX_TERMS} words and {MAX_TERMS} labels."
            ));
        }
        Ok(())
    }
}

/// Splits on whitespace, keeping quoted parts together (and unquoting
/// them): `label:"good first issue" crash`.
fn tokens(q: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quoted = false;
    let mut any = false;
    for c in q.chars() {
        match c {
            '"' => {
                quoted = !quoted;
                any = true;
            }
            c if c.is_whitespace() && !quoted => {
                if any || !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                }
                any = false;
            }
            c => cur.push(c),
        }
    }
    if any || !cur.is_empty() {
        out.push(cur);
    }
    out.retain(|t| !t.is_empty());
    out
}

impl IssueQuery {
    /// Parses a search; `me` is who `@me` stands for. Unknown qualifiers are
    /// searched for as words.
    pub fn parse(q: &str, me: Option<&str>) -> Self {
        let mut out = Self { length: q.chars().count(), ..Self::default() };
        let user = |v: &str| -> String {
            match (v, me) {
                ("@me", Some(me)) => me.to_owned(),
                _ => v.trim_start_matches('@').to_owned(),
            }
        };
        for token in tokens(q) {
            let Some((key, value)) = token.split_once(':').filter(|(k, v)| !k.is_empty() && !v.is_empty()) else {
                out.text.push(token);
                continue;
            };
            match (key.to_ascii_lowercase().as_str(), value.to_ascii_lowercase().as_str()) {
                ("is", "open") | ("state", "open") => out.state = Some(StateFilter::Open),
                ("is", "closed") | ("state", "closed") => out.state = Some(StateFilter::Closed),
                ("is", "merged") => {
                    out.state = Some(StateFilter::Merged);
                    out.pulls = Some(true);
                }
                ("is", "unmerged") => {
                    out.state = Some(StateFilter::Unmerged);
                    out.pulls = Some(true);
                }
                ("is" | "type", "issue") => out.pulls = Some(false),
                ("is", "draft") | ("draft", "true") => {
                    out.draft = Some(true);
                    out.pulls = Some(true);
                }
                ("draft", "false") => {
                    out.draft = Some(false);
                    out.pulls = Some(true);
                }
                ("is" | "type", "pr" | "pull-request" | "pull") => out.pulls = Some(true),
                ("label", _) => out.labels.push(value.to_owned()),
                ("-label", _) => out.not_labels.push(value.to_owned()),
                ("author", _) => out.author = Some(user(value)),
                ("assignee", _) => out.assignee = Some(user(value)),
                ("review-requested", _) => out.review_requested = Some(user(value)),
                ("involves", _) => out.involves = Some(user(value)),
                ("milestone", _) => out.milestone = Some(value.to_owned()),
                ("no", "label") => out.no_label = true,
                ("no", "assignee") => out.no_assignee = true,
                ("no", "milestone") => out.no_milestone = true,
                ("repo", _) if value.contains('/') => out.repo = Some(value.to_owned()),
                ("user" | "org" | "owner", _) => out.owner = Some(value.to_owned()),
                ("project", _) if value.contains('/') => out.project = Some(value.to_owned()),
                ("sort", v) if IssueSort::parse(v).is_some() => out.sort = IssueSort::parse(v).unwrap_or_default(),
                _ => out.text.push(token),
            }
        }
        out
    }
}

/// An issue or pull request found, with its repository.
#[derive(Clone, Debug, sqlx::FromRow)]
pub struct IssueHit {
    #[sqlx(flatten)]
    pub issue: Issue,
    pub repo_owner: String,
    pub repo_name: String,
}

/// What a search found: a page of it, and how much there is.
#[derive(Clone, Debug, Default)]
pub struct IssuesFound {
    pub hits: Vec<IssueHit>,
    pub total: i64,
    /// How many there would be with `is:open` instead of the state asked
    /// for, and with `is:closed`.
    pub open: i64,
    pub closed: i64,
}

/// How many searches for words run at once: they read every text, which
/// anyone can ask for, and leave the other half of the processors and of
/// the connections to everybody else.
pub(crate) fn text_searches_at_once() -> usize {
    std::thread::available_parallelism().map_or(1, |n| n.get().div_ceil(2)).min(8)
}

// The parameters of a search. SQL that names one is only in the statement
// if the search has a value for it.
// ?1 the repository, ?2/?3 the viewer (see `visible_to!`), ?4 pull requests,
// ?5 author, ?6 assignee, ?7 review requested, ?8 involves, ?9 milestone
// title, ?10 labels and ?11 excluded labels (JSON arrays), ?12 owner, ?13
// words (a JSON array, in lower case), ?14 drafts, ?15 the board the issue
// must be on, ?16 limit, ?17 offset.

/// Issues (`v`) that have every word. `LIKE` would take far longer for some
/// texts and words: it starts over at every letter, for a pattern's length.
const WITH_WORDS: &str = "SELECT v.id, v.state, v.sorted_by FROM visible v JOIN issues i ON i.id = v.id
    WHERE NOT EXISTS (SELECT 1 FROM json_each(?13) j
        WHERE NOT instr(lower(i.title), j.value) AND NOT instr(lower(i.body), j.value))";

impl IssueQuery {
    /// The statement for this search, in one repository or in all: put
    /// together from the texts below only, so nothing that visitors write
    /// is ever in it.
    fn sql(&self, in_repo: bool) -> String {
        let conditions = [
            (true, visible_to!()),
            (in_repo, "i.repo_id = ?1"),
            (self.pulls.is_some(), "i.is_pull = ?4"),
            (self.author.is_some(), "i.author_id = ?5"),
            (self.assignee.is_some(), "i.id IN (SELECT issue_id FROM issue_assignees WHERE user_id = ?6)"),
            (self.review_requested.is_some(), "i.id IN (SELECT issue_id FROM review_requests WHERE user_id = ?7)"),
            (
                self.involves.is_some(),
                "i.id IN (SELECT id FROM issues WHERE author_id = ?8
                    UNION SELECT issue_id FROM issue_assignees WHERE user_id = ?8
                    UNION SELECT issue_id FROM review_requests WHERE user_id = ?8
                    UNION SELECT issue_id FROM comments WHERE author_id = ?8)",
            ),
            (self.milestone.is_some(), "i.milestone_id IN (SELECT id FROM milestones WHERE title = ?9)"),
            (
                !self.labels.is_empty(),
                "NOT EXISTS (SELECT 1 FROM json_each(?10) j WHERE NOT EXISTS (
                    SELECT 1 FROM issue_labels il JOIN labels l ON l.id = il.label_id
                    WHERE il.issue_id = i.id AND l.name = j.value))",
            ),
            (
                !self.not_labels.is_empty(),
                "NOT EXISTS (SELECT 1 FROM issue_labels il JOIN labels l ON l.id = il.label_id
                    WHERE il.issue_id = i.id AND l.name IN (SELECT value FROM json_each(?11)))",
            ),
            (self.no_label, "NOT EXISTS (SELECT 1 FROM issue_labels il WHERE il.issue_id = i.id)"),
            (self.no_assignee, "NOT EXISTS (SELECT 1 FROM issue_assignees a WHERE a.issue_id = i.id)"),
            (self.no_milestone, "i.milestone_id IS NULL"),
            (self.owner.is_some(), "r.owner_id = ?12"),
            (
                self.draft.is_some(),
                "EXISTS (SELECT 1 FROM pull_requests p WHERE p.issue_id = i.id AND p.is_draft = ?14)",
            ),
            (self.project.is_some(), "i.id IN (SELECT issue_id FROM project_cards WHERE project_id = ?15)"),
        ];
        let conditions: Vec<&str> = conditions.into_iter().filter(|(asked, _)| *asked).map(|(_, sql)| sql).collect();
        let (sorted_by, order) = match self.sort {
            IssueSort::CreatedDesc => ("i.created_at", "sorted_by DESC, id DESC"),
            IssueSort::CreatedAsc => ("i.created_at", "sorted_by, id"),
            IssueSort::UpdatedDesc => ("i.updated_at", "sorted_by DESC, id DESC"),
            IssueSort::UpdatedAsc => ("i.updated_at", "sorted_by, id"),
            IssueSort::CommentsDesc => ("i.comment_count", "sorted_by DESC, id DESC"),
            IssueSort::CommentsAsc => ("i.comment_count", "sorted_by, id"),
        };
        let state = match self.state {
            None => "true",
            Some(StateFilter::Open) => "state = 'open'",
            Some(StateFilter::Closed) => "state != 'open'",
            Some(StateFilter::Merged) => "state = 'merged'",
            Some(StateFilter::Unmerged) => "state = 'closed'",
        };
        // The texts last: they take the longest, and nobody's search should
        // look at those of issues that they can't read.
        let found = if self.text.is_empty() { "SELECT * FROM visible" } else { WITH_WORDS };
        // Looks through all issues once, for the page and for the counts.
        format!(
            "WITH visible AS MATERIALIZED (
                SELECT i.id, i.state, {sorted_by} AS sorted_by FROM issues i JOIN repositories r ON r.id = i.repo_id
                WHERE {conditions}
             ), found AS MATERIALIZED ({found})
             SELECT COUNT(*) FILTER (WHERE {state}),
                COUNT(*) FILTER (WHERE state = 'open'),
                COUNT(*) FILTER (WHERE state != 'open'),
                (SELECT json_group_array(id ORDER BY {order}) FROM
                    (SELECT id, sorted_by FROM found WHERE {state} ORDER BY {order} LIMIT ?16 OFFSET ?17))
             FROM found",
            conditions = conditions.join(" AND "),
        )
    }
}

/// The issues whose ids are in the JSON array `?1`, in its order.
const HITS: &str = "SELECT i.id, i.repo_id, i.number, i.author_id, u.username AS author, i.title, i.body,
        i.is_pull, i.state, i.comment_count, i.created_at, i.updated_at, i.closed_at, i.original_author,
        i.is_pull AND EXISTS (SELECT 1 FROM pull_requests p WHERE p.issue_id = i.id AND p.is_draft) AS is_draft,
        ru.username AS repo_owner, r.name AS repo_name
     FROM json_each(?1) j CROSS JOIN issues i ON i.id = j.value
     JOIN repositories r ON r.id = i.repo_id JOIN users ru ON ru.id = r.owner_id
     LEFT JOIN users u ON u.id = i.author_id
     ORDER BY j.key";

/// The values bound to an issue search.
struct Bound {
    repo: Option<i64>,
    viewer: i64,
    admin: bool,
    pulls: Option<bool>,
    author: Option<i64>,
    assignee: Option<i64>,
    review_requested: Option<i64>,
    involves: Option<i64>,
    milestone: Option<String>,
    labels: String,
    not_labels: String,
    owner: Option<i64>,
    text: String,
    draft: Option<bool>,
    project: Option<i64>,
    limit: i64,
    offset: i64,
}

async fn find(db: &mut SqliteConnection, sql: String, b: Bound) -> sqlx::Result<IssuesFound> {
    let (total, open, closed, ids): (i64, i64, i64, String) = sqlx::query_as(AssertSqlSafe(sql))
        .bind(b.repo)
        .bind(b.viewer)
        .bind(b.admin)
        .bind(b.pulls)
        .bind(b.author)
        .bind(b.assignee)
        .bind(b.review_requested)
        .bind(b.involves)
        .bind(b.milestone)
        .bind(b.labels)
        .bind(b.not_labels)
        .bind(b.owner)
        .bind(b.text)
        .bind(b.draft)
        .bind(b.project)
        .bind(b.limit)
        .bind(b.offset)
        .fetch_one(&mut *db)
        .await?;
    let hits = sqlx::query_as(HITS).bind(ids).fetch_all(db).await?;
    Ok(IssuesFound { hits, total, open, closed })
}

/// Unknown names match nobody.
const NOBODY: i64 = -2;

impl Core {
    /// The board `project:` names, if `viewer` can see it: `owner/name/1`
    /// or `org/1`.
    async fn project_id_for(&self, viewer: Option<&User>, project: &Option<String>) -> Result<Option<i64>> {
        let Some(spec) = project else { return Ok(None) };
        let parts: Vec<&str> = spec.split('/').collect();
        let found = match parts[..] {
            [owner, name, number] => match (self.repo_or_redirect(owner, name).await?, number.parse()) {
                (Some(repo), Ok(n)) if self.access(&repo, viewer).await? >= crate::Access::Read => {
                    self.project(crate::ProjectOwner::Repo(repo.id), n).await?
                }
                _ => None,
            },
            [org, number] => match (self.user_by_name(org).await?.filter(User::is_org), number.parse()) {
                (Some(org), Ok(n)) if self.org_board_access(&org, viewer).await? >= crate::Access::Read => {
                    self.project(crate::ProjectOwner::Org(org.id), n).await?
                }
                _ => None,
            },
            _ => None,
        };
        Ok(Some(found.map_or(NOBODY, |p| p.id)))
    }

    async fn user_id_for(&self, name: &Option<String>) -> Result<Option<i64>> {
        Ok(match name {
            Some(n) => Some(self.user_by_name(n).await?.map_or(NOBODY, |u| u.id)),
            None => None,
        })
    }

    /// Searches issues and pull requests `viewer` can read, in `repo_id`
    /// (or everywhere): `limit` of them after the first `offset`.
    pub async fn search_issues(
        &self,
        viewer: Option<&User>,
        repo_id: Option<i64>,
        q: &IssueQuery,
        offset: i64,
        limit: i64,
    ) -> Result<IssuesFound> {
        self.search_issues_within(SEARCH_TIME, viewer, repo_id, q, offset, limit).await
    }

    async fn search_issues_within(
        &self,
        time: Duration,
        viewer: Option<&User>,
        repo_id: Option<i64>,
        q: &IssueQuery,
        offset: i64,
        limit: i64,
    ) -> Result<IssuesFound> {
        q.check()?;
        let repo = match (repo_id, &q.repo) {
            (Some(id), _) => Some(id),
            (None, Some(full)) => {
                let (owner, name) = full.split_once('/').unwrap_or((full, ""));
                Some(self.repo_or_redirect(owner, name).await?.map_or(NOBODY, |r| r.id))
            }
            (None, None) => None,
        };
        let bound = Bound {
            repo,
            viewer: viewer.map_or(-1, |u| u.id),
            admin: viewer.is_some_and(|u| u.is_admin),
            pulls: q.pulls,
            author: self.user_id_for(&q.author).await?,
            assignee: self.user_id_for(&q.assignee).await?,
            review_requested: self.user_id_for(&q.review_requested).await?,
            involves: self.user_id_for(&q.involves).await?,
            milestone: q.milestone.clone(),
            labels: json!(q.labels).to_string(),
            not_labels: json!(q.not_labels).to_string(),
            owner: self.user_id_for(&q.owner).await?,
            text: json!(q.text.iter().map(|w| w.to_ascii_lowercase()).collect::<Vec<_>>()).to_string(),
            draft: q.draft,
            project: self.project_id_for(viewer, &q.project).await?,
            limit,
            offset,
        };
        let sql = q.sql(repo.is_some());
        let turn = if q.text.is_empty() {
            None
        } else {
            let turn = self.text_searches.clone().acquire_owned();
            match tokio::time::timeout(time, turn).await {
                Ok(Ok(turn)) => Some(turn),
                _ => return Err(Error::Busy("Many people are searching at the moment. Try again in a few seconds.".into())),
            }
        };
        let found = self
            .within(time, |db| {
                Box::pin(async move {
                    let _turn = turn;
                    find(db, sql, bound).await
                })
            })
            .await?;
        match found {
            Some(found) => Ok(found),
            None => invalid(
                "This search takes too long. Add something that leaves fewer issues to look through, \
                 like repo:owner/name, user:name, author:name or label:name.",
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parsing() {
        let q = IssueQuery::parse(r#"is:open is:pr label:"good first issue" -label:wontfix author:@me crash sort:updated foo:bar"#, Some("ada"));
        assert_eq!(q.state, Some(StateFilter::Open));
        assert_eq!(q.pulls, Some(true));
        assert_eq!(q.labels, ["good first issue"]);
        assert_eq!(q.not_labels, ["wontfix"]);
        assert_eq!(q.author.as_deref(), Some("ada"));
        assert_eq!(q.sort, IssueSort::UpdatedDesc);
        assert_eq!(q.text, ["crash", "foo:bar"]);
        let q = IssueQuery::parse("no:assignee repo:ada/engine is:merged milestone:\"v1.0\"", None);
        assert!(q.no_assignee && q.state == Some(StateFilter::Merged) && q.pulls == Some(true));
        assert_eq!((q.repo.as_deref(), q.milestone.as_deref()), (Some("ada/engine"), Some("v1.0")));
        assert_eq!(IssueQuery::parse("  ", None), IssueQuery { length: 2, ..IssueQuery::default() });
        let q = IssueQuery::parse("is:draft", None);
        assert_eq!((q.draft, q.pulls), (Some(true), Some(true)));
        assert_eq!(IssueQuery::parse("draft:false", None).draft, Some(false));
    }

    #[tokio::test]
    async fn searching() {
        let (core, _dir) = Core::for_tests().await;
        let ada = core.register("ada", "ada@example.com", "password1").await.unwrap();
        let bob = core.register("bob", "bob@example.com", "password1").await.unwrap();
        let engine = core.create_repo(&ada, "engine", "", false).await.unwrap();
        let secret = core.create_repo(&ada, "secret", "", true).await.unwrap();
        let crash = core.create_issue(engine.id, &bob, "Crash on start", "It crashes 100% of the time").await.unwrap();
        let slow = core.create_issue(engine.id, &ada, "Slow builds", "").await.unwrap();
        let hidden = core.create_issue(secret.id, &ada, "Secret crash", "").await.unwrap();
        let bug = core.labels(engine.id).await.unwrap().into_iter().find(|l| l.name == "bug").unwrap();
        core.set_issue_labels(&crash, &ada, &[bug.id]).await.unwrap();
        core.add_comment(&slow, &bob, "Same").await.unwrap();
        core.set_issue_open(&slow, &ada, false).await.unwrap();

        async fn find_in(core: &Core, q: &str, viewer: Option<&User>) -> (Vec<String>, i64) {
            let q = IssueQuery::parse(q, viewer.map(|v| v.username.as_str()));
            let found = core.search_issues(viewer, None, &q, 0, 10).await.unwrap();
            (found.hits.into_iter().map(|h| h.issue.title).collect(), found.total)
        }
        assert_eq!(find_in(&core, "crash", None).await, (vec!["Crash on start".into()], 1), "private repositories are hidden");
        assert_eq!(find_in(&core, "crash", Some(&ada)).await.1, 2);
        assert_eq!(find_in(&core, "100%", None).await.1, 1);
        assert_eq!(find_in(&core, "10_%", None).await.1, 0, "LIKE wildcards are literal");
        assert_eq!(find_in(&core, "is:open label:bug", None).await.0, ["Crash on start"]);
        assert_eq!(find_in(&core, "-label:bug", None).await.0, ["Slow builds"]);
        assert_eq!(find_in(&core, "no:label is:closed", None).await.0, ["Slow builds"]);
        assert_eq!(find_in(&core, "involves:@me", Some(&bob)).await.1, 2, "authored one, commented on the other");
        assert_eq!(find_in(&core, "author:nobody", None).await.1, 0);
        assert_eq!(find_in(&core, "repo:ada/secret", Some(&bob)).await.1, 0);
        assert_eq!(find_in(&core, "user:ada sort:created-asc", Some(&ada)).await.0, ["Crash on start", "Slow builds", "Secret crash"]);
        assert_eq!(find_in(&core, "is:pr", Some(&ada)).await.1, 0);
        // Big searches are refused before they reach the database.
        for q in ["crash ".repeat(11), "x".repeat(257), "label:a ".repeat(11)] {
            let err = core.search_issues(None, None, &IssueQuery::parse(&q, None), 0, 10).await.unwrap_err();
            assert!(err.to_string().contains("at most 256 characters"), "{err}");
        }
        assert_eq!(find_in(&core, &"crash ".repeat(10), None).await.1, 1, "ten words are fine");
        // Whatever state is asked for, both are counted.
        let q = IssueQuery::parse("is:closed user:ada", None);
        let found = core.search_issues(Some(&ada), None, &q, 0, 10).await.unwrap();
        assert_eq!((found.hits.len(), found.total, found.open, found.closed), (1, 1, 2, 1));
        // The page is in order and the totals are the same on each.
        let q = IssueQuery::parse("sort:created-asc", None);
        let found = core.search_issues(Some(&ada), None, &q, 1, 1).await.unwrap();
        assert_eq!((found.hits[0].issue.id, found.total, found.open, found.closed), (slow.id, 3, 2, 1));
        let beyond = core.search_issues(Some(&ada), None, &q, 10, 5).await.unwrap();
        assert_eq!((beyond.hits.len(), beyond.total), (0, 3));
        let q = IssueQuery::parse("", None);
        let found = core.search_issues(Some(&ada), Some(secret.id), &q, 0, 10).await.unwrap();
        assert_eq!((found.hits[0].issue.id, found.total, found.hits[0].repo_name.as_str()), (hidden.id, 1, "secret"));
    }
    /// Every part of the statement at once, in every order and state.
    #[tokio::test]
    async fn everything_asked_for() {
        let (core, _dir) = Core::for_tests().await;
        let ada = core.register("ada", "ada@example.com", "password1").await.unwrap();
        let repo = core.create_repo(&ada, "engine", "", false).await.unwrap();
        core.create_issue(repo.id, &ada, "Crash", "").await.unwrap();
        for sort in IssueSort::ALL {
            for state in ["", "is:open", "is:closed", "is:merged", "is:unmerged"] {
                let q = format!(
                    "crash {state} is:pr draft:true label:bug -label:docs author:ada assignee:ada review-requested:ada \
                     involves:ada milestone:v1 no:label no:assignee no:milestone user:ada project:ada/engine/1 sort:{}",
                    sort.as_str()
                );
                let q = IssueQuery { repo: Some("ada/engine".into()), ..IssueQuery::parse(&q, None) };
                let found = core.search_issues(Some(&ada), None, &q, 0, 10).await.unwrap();
                assert_eq!((found.hits.len(), found.total, found.open, found.closed), (0, 0, 0, 0));
            }
        }
    }

    #[tokio::test]
    async fn searches_have_their_time_and_their_turn() {
        let (core, _dir) = Core::for_tests().await;
        let ada = core.register("ada", "ada@example.com", "password1").await.unwrap();
        let repo = core.create_repo(&ada, "engine", "", false).await.unwrap();
        sqlx::query(
            "WITH RECURSIVE n (i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n LIMIT 1000)
             INSERT INTO issues (repo_id, number, author_id, title, created_at, updated_at) SELECT ?1, i, ?2, 'Crash', 1, 1 FROM n",
        )
        .bind(repo.id)
        .bind(ada.id)
        .execute(&core.db)
        .await
        .unwrap();
        let find = async |q: &str, time| core.search_issues_within(time, None, None, &IssueQuery::parse(q, None), 0, 10).await;
        for q in ["crash", "is:open"] {
            assert_eq!(find(q, SEARCH_TIME).await.unwrap().total, 1000);
            let err = find(q, Duration::ZERO).await.unwrap_err();
            assert!(matches!(&err, Error::Invalid(why) if why.contains("takes too long")), "{err}");
        }
        // When many search for words, others wait a while; the rest doesn't.
        let all = core.text_searches.clone().acquire_many_owned(text_searches_at_once() as u32).await.unwrap();
        assert!(matches!(find("crash", Duration::from_millis(50)).await, Err(Error::Busy(_))));
        assert_eq!(find("is:open", SEARCH_TIME).await.unwrap().total, 1000);
        drop(all);
        assert_eq!(find("crash", SEARCH_TIME).await.unwrap().total, 1000);
    }
}
