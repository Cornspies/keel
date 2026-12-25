//! Code search: keeping the index current, and the search pages.
//!
//! The index (see `keel-search`) holds each repository's default branch.
//! After a push only the files that changed since the indexed commit are
//! reindexed. A query asks the index for candidate files, then scans their
//! content to confirm matches and build snippets.

use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use askama::Template;
use axum::extract::State;
use keel_core::{Repo, RepoEvent};
use keel_git::{FileRef, GitRepo, MAX_FILES, Oid};
use keel_search::{FileDoc, MAX_CANDIDATES, MIN_QUERY_CHARS, SearchIndex};
use serde::Deserialize;
use tokio::sync::broadcast::error::RecvError;

use crate::error::{AppResult, html};
use crate::extract::{Path, Query};
use crate::markdown::is_markdown;
use crate::render::{code_into, thread_time};
use crate::repo::{RepoView, choices, encode_path, load, ref_names, with_git};
use crate::session::Viewer;
use crate::{AppError, AppState, Page};

/// Larger files (minified bundles, data dumps) aren't worth indexing.
const MAX_FILE_BYTES: usize = 1024 * 1024;
/// Files are read and indexed so many at a time, or fewer if they're large.
const BATCH_FILES: usize = 256;
const BATCH_BYTES: usize = 16 * 1024 * 1024;
const MAX_RESULTS: usize = 50;
const LINES_PER_FILE: usize = 3;
/// A branch differing from the indexed commit in more files than this is
/// searched by reading all its files.
const MAX_DIFF_FILES: usize = 5_000;
/// How many files a search without the index looks at, and how much of
/// their content it reads at most.
const MAX_SCAN_FILES: usize = 200_000;
const MAX_SCAN_BYTES: usize = 256 * 1024 * 1024;
/// How long that goes on: processor time, and altogether (the disk can be
/// slow).
const SCAN_TIME: Duration = Duration::from_secs(5);
const SCAN_ELAPSED: Duration = Duration::from_secs(20);
/// How long a search waits until it's its turn to read files.
pub(crate) const SCAN_WAIT: Duration = Duration::from_secs(10);
/// How often a scan looks how long it has taken.
const LOOK_EVERY: Duration = Duration::from_millis(10);
/// How much of a line a regular expression is matched against. For some of
/// them that takes microseconds a byte, and can't be interrupted.
const MAX_REGEX_LINE: usize = 64 * 1024;
const MAX_LINE_CHARS: usize = 240;
/// Longest query: each distinct trigram is a clause of the index query,
/// and anyone can search public repositories.
const MAX_QUERY_CHARS: usize = 256;

pub fn open_index(state_dir: &std::path::Path) -> Option<Arc<SearchIndex>> {
    match SearchIndex::open(&state_dir.join("search")) {
        Ok(index) => Some(Arc::new(index)),
        Err(e) => {
            tracing::error!("code search disabled: {e:#}");
            None
        }
    }
}

// ---------------------------------------------------------------------------
// Indexing
// ---------------------------------------------------------------------------

/// Indexes all repositories that changed since they were last indexed,
/// then follows pushes and deletions.
pub fn start_indexer(state: AppState) {
    let Some(index) = state.search.clone() else { return };
    let mut events = state.core.subscribe();
    tokio::spawn(async move {
        catch_up(&state, &index).await;
        loop {
            let result = match events.recv().await {
                Ok(RepoEvent::Pushed { repo_id }) => index_repo(&state, &index, repo_id).await,
                Ok(RepoEvent::Deleted { repo_id }) => {
                    let index = index.clone();
                    tokio::task::spawn_blocking(move || index.delete_repo(repo_id as u64))
                        .await
                        .map_err(AppError::from)
                        .and_then(|r| r.map_err(AppError::Internal))
                }
                Err(RecvError::Lagged(missed)) => {
                    tracing::warn!(missed, "search indexer lagged; rescanning repositories");
                    index_all(&state, &index).await;
                    continue;
                }
                Err(RecvError::Closed) => return,
            };
            if let Err(e) = result {
                tracing::warn!("indexing failed: {e:?}");
            }
        }
    });
}

/// Indexes what changed while keel didn't run, or everything.
async fn catch_up(state: &AppState, index: &Arc<SearchIndex>) {
    // An empty index (its folder was deleted, or a backup restored, which
    // has none) means that nothing is indexed, whatever the database says.
    // It has to forget that at once: if keel stops before every repository
    // is indexed again, the next start goes on with the others.
    if index.is_empty()
        && let Err(e) = state.core.forget_search_states().await
    {
        tracing::error!("building a new search index: {e}");
    }
    index_all(state, index).await;
}

/// Indexes the repositories that changed since they were last indexed.
async fn index_all(state: &AppState, index: &Arc<SearchIndex>) {
    match state.core.all_repo_ids().await {
        Ok(ids) => {
            for id in ids {
                if let Err(e) = index_repo(state, index, id).await {
                    tracing::warn!(repo = id, "indexing failed: {e:?}");
                }
            }
        }
        Err(e) => tracing::error!("listing repositories for indexing: {e}"),
    }
}

/// What to do to index a commit.
struct Plan {
    changed: Vec<FileRef>,
    deleted: Vec<String>,
    /// Whether these are all files, and what the index has goes first.
    full: bool,
    /// How much text the index has been given then.
    text: u64,
}

/// How much text the index takes of a repository that takes `disk` bytes.
/// (git stores text in a fifth of its size or less, and the same text only
/// once. Without a limit, a small push that repeats some a million times
/// would fill the disk.)
fn allowed_text(disk: u64) -> u64 {
    disk.saturating_mul(20).saturating_add(64 << 20)
}

/// About how much the index has to store for `files`.
fn text_size(g: &GitRepo, files: &[FileRef]) -> u64 {
    /// For each file, besides its text and path.
    const FILE: usize = 256;
    let text = |f: &FileRef| g.blob_size(f.id).ok().filter(|size| *size <= MAX_FILE_BYTES).unwrap_or(0);
    files.iter().map(|f| (FILE + 2 * f.path.len() + text(f)) as u64).sum()
}

/// Stored as the indexed commit of a repository that's too large, whose
/// default branch was at `head`.
fn too_large(head: Oid) -> String {
    format!("{head} is too large")
}

async fn index_repo(state: &AppState, index: &Arc<SearchIndex>, repo_id: i64) -> AppResult<()> {
    let Some(repo) = state.core.repo_by_id(repo_id).await? else {
        return Ok(());
    };
    let known = state.core.search_state(repo_id).await?;
    let allowed = allowed_text(known.disk_bytes.max(0) as u64);
    let started = std::time::Instant::now();
    let planned = with_git(state, &repo, move |g| {
        let Some(head) = g.default_branch()?.and_then(|b| g.resolve_rev(&b)) else {
            return Ok(None);
        };
        if known.commit_id == head.to_string() || known.commit_id == too_large(head) {
            return Ok(None);
        }
        // Incremental if the old commit still exists, otherwise everything.
        let old = Oid::from_str(&known.commit_id).ok();
        let changes = old.and_then(|old| g.changed_files(old, head, MAX_FILES).ok().flatten());
        if let Some(c) = changes.as_ref() {
            let text = known.text_bytes.max(0) as u64 + text_size(g, &c.changed);
            if text <= allowed {
                return Ok(Some((head, changes.map(|c| Plan { changed: c.changed, deleted: c.deleted, full: false, text }))));
            }
        }
        // Text that was replaced since was counted as well.
        let (files, all) = match g.files(head, MAX_FILES) {
            Err(keel_git::Error::TooLarge(_)) => (Vec::new(), false),
            files => files?,
        };
        let text = text_size(g, &files);
        if !all || text > allowed {
            return Ok(Some((head, None)));
        }
        Ok(Some((head, Some(match changes {
            Some(c) => Plan { changed: c.changed, deleted: c.deleted, full: false, text },
            None => Plan { changed: files, deleted: Vec::new(), full: true, text },
        }))))
    })
    .await?;
    let Some((head, plan)) = planned else {
        return Ok(());
    };
    if plan.as_ref().is_none_or(|plan| plan.full) {
        // First: with only some of them, the index doesn't have a commit.
        state.core.set_search_state(repo_id, "", 0).await?;
        let idx = index.clone();
        tokio::task::spawn_blocking(move || idx.delete_repo(repo_id as u64))
            .await
            .map_err(AppError::from)?
            .map_err(AppError::Internal)?;
    }
    let Some(Plan { changed, mut deleted, full, text }) = plan else {
        tracing::warn!(repo = repo_id, "the repository has too many files, or too much text for its size, to be indexed for search");
        state.core.set_search_state(repo_id, &too_large(head), 0).await?;
        return Ok(());
    };
    let (files, mut done, mut added) = (Arc::new(changed), 0, 0);
    while done < files.len() {
        let batch = files.clone();
        let (docs, mut without) = with_git(state, &repo, move |g| {
            let (mut docs, mut without, mut read) = (Vec::new(), Vec::new(), 0);
            for f in batch[done..].iter().take(BATCH_FILES) {
                if read >= BATCH_BYTES {
                    break;
                }
                let content = (g.blob_size(f.id).ok().is_some_and(|s| s <= MAX_FILE_BYTES))
                    .then(|| g.blob_by_id(f.id).ok().flatten())
                    .flatten()
                    .filter(|(_, binary)| !binary);
                match content {
                    Some((data, _)) => {
                        read += data.len();
                        let content = String::from_utf8(data).unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned());
                        docs.push(FileDoc { path: f.path.clone(), blob: f.id.to_string(), content });
                    }
                    None => without.push(f.path.clone()),
                }
            }
            Ok((docs, without))
        })
        .await?;
        done += docs.len() + without.len();
        if !full {
            deleted.append(&mut without);
        }
        if !docs.is_empty() {
            let idx = index.clone();
            added += tokio::task::spawn_blocking(move || idx.update(repo_id as u64, &[], docs))
                .await
                .map_err(AppError::from)?
                .map_err(AppError::Internal)?;
        }
    }
    if !deleted.is_empty() {
        let idx = index.clone();
        tokio::task::spawn_blocking(move || idx.update(repo_id as u64, &deleted, []))
            .await
            .map_err(AppError::from)?
            .map_err(AppError::Internal)?;
    }
    state.core.set_search_state(repo_id, &head.to_string(), text).await?;
    tracing::info!(repo = repo_id, files = added, "indexed for search in {:?}", started.elapsed());
    Ok(())
}

// ---------------------------------------------------------------------------
// Searching
// ---------------------------------------------------------------------------

#[derive(Clone)]
pub(crate) struct LineMatch {
    pub number: usize,
    /// Escaped, with matches in `<mark>`.
    pub html: String,
}

pub(crate) struct FileResult {
    pub repo: String,
    pub repo_url: String,
    pub path: String,
    pub url: String,
    /// The page with its lines, which isn't the first one for files that are
    /// shown formatted.
    pub lines_url: String,
    pub lines: Vec<LineMatch>,
    pub more: usize,
}

/// Text to find ignoring case, prepared once per search: every line read
/// is matched, and building a regular expression for each line took up to
/// half a millisecond.
#[derive(Clone, Debug)]
pub(crate) struct Text {
    needle: String,
    /// The needle in ASCII lowercase, if it's ASCII: an ASCII line
    /// lowercased the same way keeps its byte positions.
    ascii: Option<String>,
    /// The needle ignoring case by Unicode's rules, for other lines, where
    /// lowercasing can change byte lengths (`İ`, `ẞ`, the Kelvin sign):
    /// `regex` reports positions in the line itself. Without it (too
    /// complex), matching is exact.
    caseless: Option<regex::Regex>,
}

impl Text {
    fn new(needle: &str) -> Self {
        Self {
            needle: needle.to_owned(),
            ascii: needle.is_ascii().then(|| needle.to_ascii_lowercase()),
            caseless: regex::RegexBuilder::new(&regex::escape(needle))
                .case_insensitive(true)
                .size_limit(1 << 18)
                .build()
                .ok(),
        }
    }

    /// Whether a line of `text` may have the needle: far faster than
    /// looking at each of them, and most files offered by the index don't.
    fn may_be_in(&self, text: &str) -> bool {
        match &self.caseless {
            Some(re) => re.is_match(text),
            None => true,
        }
    }

    /// Byte ranges where the needle occurs in `line`, ignoring case.
    fn find(&self, line: &str) -> Vec<(usize, usize)> {
        if self.needle.is_empty() {
            return Vec::new();
        }
        if let Some(pat) = &self.ascii
            && line.is_ascii()
        {
            return line.to_ascii_lowercase().match_indices(pat.as_str()).map(|(i, m)| (i, i + m.len())).collect();
        }
        match &self.caseless {
            Some(re) => re.find_iter(line).filter(|m| !m.is_empty()).map(|m| (m.start(), m.end())).collect(),
            None => line.match_indices(self.needle.as_str()).map(|(i, m)| (i, i + m.len())).collect(),
        }
    }
}

/// Escapes `line` and marks the ranges, shortening very long lines around
/// the first match.
fn highlight(line: &str, ranges: &[(usize, usize)]) -> String {
    let (mut start, mut end) = (0, line.len());
    if line.chars().count() > MAX_LINE_CHARS {
        let first = ranges.first().map_or(0, |r| r.0);
        start = line.floor_char_boundary(first.saturating_sub(MAX_LINE_CHARS / 3));
        end = line.floor_char_boundary((start + MAX_LINE_CHARS).min(line.len()));
    }
    let mut out = String::new();
    if start > 0 {
        out.push('…');
    }
    let mut pos = start;
    for &(a, b) in ranges.iter() {
        if a < pos || a >= b || b > end || !line.is_char_boundary(a) || !line.is_char_boundary(b) {
            continue;
        }
        code_into(&mut out, line, pos..a);
        out.push_str("<mark>");
        code_into(&mut out, line, a..b);
        out.push_str("</mark>");
        pos = b;
    }
    code_into(&mut out, line, pos..end);
    if end < line.len() {
        out.push('…');
    }
    out
}

/// What to look for.
#[derive(Clone, Debug)]
pub(crate) enum Matcher {
    /// A substring, ignoring case.
    Text(Text),
    /// A regular expression, matched line by line.
    Regex(regex::Regex),
}

impl Matcher {
    /// A regular expression if `regex` is set or the query is written
    /// `/like this/`, otherwise text. Errors explain unusable queries.
    fn parse(q: &str, regex: bool) -> Result<Self, String> {
        if q.chars().count() > MAX_QUERY_CHARS {
            return Err(format!("Searches are at most {MAX_QUERY_CHARS} characters long."));
        }
        let slashed = q.len() > 2 && q.starts_with('/') && q.ends_with('/');
        if !(regex || slashed) {
            let n = q.chars().count();
            if n < MIN_QUERY_CHARS {
                return Err(format!("Search for at least {MIN_QUERY_CHARS} characters."));
            }
            return Ok(Self::Text(Text::new(q)));
        }
        let pattern = if slashed && !regex { &q[1..q.len() - 1] } else { q };
        regex::RegexBuilder::new(pattern)
            .size_limit(1 << 20)
            .dfa_size_limit(1 << 22)
            .build()
            .map(Self::Regex)
            .map_err(|e| match e {
                regex::Error::CompiledTooBig(_) => "That regular expression is too complex.".to_owned(),
                e => format!("That isn't a valid regular expression: {}", e.to_string().lines().last().unwrap_or_default().trim()),
            })
    }

    /// Byte ranges of the (non-empty) matches in `line`: the first, and
    /// those that begin up to `near` bytes later. Finding the next can take
    /// as long as the line is, so this ends early when it's `over`.
    fn find(&self, line: &str, near: usize, mut over: impl FnMut() -> bool) -> Vec<(usize, usize)> {
        let mut last = None;
        let shown = |m: &(usize, usize)| m.0 <= *last.get_or_insert(m.0.saturating_add(near));
        match self {
            Self::Text(t) => t.find(line).into_iter().take_while(shown).collect(),
            Self::Regex(r) => {
                let line = &line[..line.floor_char_boundary(MAX_REGEX_LINE)];
                let found = r.find_iter(line).take_while(|_| !over()).filter(|m| !m.is_empty());
                found.map(|m| (m.start(), m.end())).take_while(shown).collect()
            }
        }
    }

    /// Whether a line of `text` may match.
    fn may_be_in(&self, text: &str) -> bool {
        match self {
            Self::Text(t) => t.may_be_in(text),
            Self::Regex(_) => true,
        }
    }

    /// Trigrams every matching file contains; empty if the index can't
    /// help.
    fn grams(&self) -> BTreeSet<String> {
        match self {
            Self::Text(t) => keel_search::trigrams(&t.needle),
            Self::Regex(r) => keel_search::regex_trigrams(r.as_str()).unwrap_or_default(),
        }
    }
}

/// Where results link to.
struct Target {
    repo: String,
    base: String,
    /// The branch or commit searched, URL-encoded.
    rev: String,
}

/// Cancels scans when dropped, as happens with the request when its client
/// goes away: scans run on blocking threads, which would otherwise read
/// on, up to MAX_SCAN_BYTES, for nobody.
#[derive(Default)]
struct CancelOnDrop(Arc<AtomicBool>);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

/// What a search may still take. Its files are read by one job after the
/// other, each on a thread of its own.
struct Budget {
    bytes: usize,
    /// Of the processor.
    time: Duration,
    /// When it's over in any case.
    until: Instant,
    /// Set when nobody waits for the results any more.
    cancelled: Arc<AtomicBool>,
}

impl Budget {
    fn new(cancel: &CancelOnDrop) -> Self {
        Self { bytes: MAX_SCAN_BYTES, time: SCAN_TIME, until: Instant::now() + SCAN_ELAPSED, cancelled: cancel.0.clone() }
    }
}

/// How much of that a job takes.
struct Clock<'a> {
    budget: &'a mut Budget,
    /// The processor time that its thread had taken before.
    before: Duration,
    looked: Instant,
    over: bool,
}

impl<'a> Clock<'a> {
    fn start(budget: &'a mut Budget) -> Self {
        Self { budget, before: thread_time(), looked: Instant::now(), over: false }
    }

    fn cancelled(&self) -> bool {
        self.budget.cancelled.load(Ordering::Relaxed)
    }

    /// Whether it has to stop. That's asked for each line and match, so it
    /// only looks every now and then.
    fn over(&mut self) -> bool {
        if !self.over && self.looked.elapsed() >= LOOK_EVERY {
            self.looked = Instant::now();
            self.over = self.cancelled() || self.looked >= self.budget.until || self.taken() >= self.budget.time;
        }
        self.over
    }

    fn taken(&self) -> Duration {
        thread_time().saturating_sub(self.before)
    }
}

impl Drop for Clock<'_> {
    fn drop(&mut self) {
        self.budget.time = self.budget.time.saturating_sub(self.taken());
    }
}

/// Looks for `matcher` in `files` (path and blob), up to `limit` matching
/// files and as long as the `budget` allows. Returns whether it stopped
/// early.
fn scan(
    g: &GitRepo,
    matcher: &Matcher,
    files: impl IntoIterator<Item = (String, Oid)>,
    t: &Target,
    limit: usize,
    budget: &mut Budget,
    out: &mut Vec<FileResult>,
) -> bool {
    let mut clock = Clock::start(budget);
    let mut cached: HashMap<Oid, Option<(usize, Vec<LineMatch>)>> = HashMap::new();
    for (path, blob) in files {
        if out.len() >= limit || clock.budget.bytes == 0 || clock.cancelled() || clock.over() {
            return true;
        }
        let (total, lines) = match cached.get(&blob) {
            Some(Some((total, lines))) => (*total, lines.clone()),
            Some(None) => (0, Vec::new()),
            None => {
                let Ok(size) = g.blob_size(blob) else {
                    cached.insert(blob, None);
                    continue;
                };
                if size > MAX_FILE_BYTES {
                    cached.insert(blob, None);
                    continue;
                }
                let Some((data, binary)) = g.blob_by_id(blob).ok().flatten() else {
                    cached.insert(blob, None);
                    continue;
                };
                clock.budget.bytes = clock.budget.bytes.saturating_sub(size);
                if binary {
                    cached.insert(blob, None);
                    continue;
                }
                let text = String::from_utf8_lossy(&data);
                let mut lines = Vec::new();
                let mut total = 0usize;
                let to_read = if matcher.may_be_in(&text) { &*text } else { "" };
                for (i, line) in to_read.lines().enumerate() {
                    if clock.over() {
                        break;
                    }
                    // The others are only counted.
                    let shown = lines.len() < LINES_PER_FILE;
                    let ranges = matcher.find(line, if shown { 4 * MAX_LINE_CHARS } else { 0 }, || clock.over());
                    if ranges.is_empty() {
                        continue;
                    }
                    total += 1;
                    if shown {
                        lines.push(LineMatch { number: i + 1, html: highlight(line, &ranges) });
                    }
                }
                let stored = (total > 0).then(|| (total, lines.clone()));
                cached.insert(blob, stored);
                (total, lines)
            }
        };
        if total == 0 && matcher.find(&path, 0, || false).is_empty() {
            continue; // all trigrams present, but no match
        }
        let url = format!("{}/blob/{}/{}", t.base, t.rev, encode_path(&path));
        out.push(FileResult {
            repo: t.repo.clone(),
            repo_url: t.base.clone(),
            lines_url: if is_markdown(&path) { format!("{url}?plain=1") } else { url.clone() },
            url,
            more: total.saturating_sub(lines.len()),
            path,
            lines,
        });
    }
    clock.over
}

/// What a search found.
#[derive(Default)]
struct Found {
    files: Vec<FileResult>,
    /// There are more than these.
    more: bool,
    /// Not every file that may match was looked at.
    partial: bool,
}

/// Runs a query of `who` (`None`: anonymous) over the default branches of
/// `repos`, using the index.
async fn run_search(state: &AppState, who: Option<i64>, matcher: &Matcher, repos: Vec<Repo>) -> AppResult<Found> {
    let Some(index) = state.search.clone() else {
        return Ok(Found::default());
    };
    let ids: Vec<u64> = repos.iter().map(|r| r.id as u64).collect();
    let grams = matcher.grams();
    let (candidates, mut partial) = tokio::task::spawn_blocking(move || index.candidates_with(&grams, &ids, MAX_CANDIDATES))
        .await?
        .map_err(AppError::Internal)?;

    let by_id: HashMap<i64, Repo> = repos.into_iter().map(|r| (r.id, r)).collect();
    let mut grouped: HashMap<i64, Vec<(String, Oid)>> = HashMap::new();
    for c in candidates {
        if let Ok(blob) = Oid::from_str(&c.blob) {
            grouped.entry(c.repo_id as i64).or_default().push((c.path, blob));
        }
    }
    // Read in the order results are shown (by repository, then path), so
    // reading can stop once there are enough: one more than is shown tells
    // whether there are more. Reading every candidate first took six times
    // as long for a common word.
    let mut repos: Vec<_> = grouped
        .into_iter()
        .filter_map(|(id, files)| {
            let repo = by_id.get(&id)?.clone();
            Some((format!("{}/{}", repo.owner, repo.name), repo, files))
        })
        .collect();
    repos.sort_by(|a, b| a.0.cmp(&b.0));
    if repos.is_empty() {
        return Ok(Found { partial, ..Found::default() }); // nothing to read: no turn to wait for
    }
    // Reading the candidates (up to MAX_SCAN_BYTES) is costly, and anyone
    // can search public repositories: only a few searches read at a time.
    // The scans hold the turn too: one whose request is dropped (its client
    // went away) goes on for a moment.
    let turn = Arc::new(state.scan_turns.turn(who).await.map_err(|_| AppError::busy())?);
    let cancel = CancelOnDrop::default();
    let mut results: Vec<FileResult> = Vec::new();
    let mut budget = Budget::new(&cancel);
    for (full_name, repo, mut files) in repos {
        let wanted = (MAX_RESULTS + 1).saturating_sub(results.len());
        if wanted == 0 {
            break;
        }
        files.sort();
        let (m, turn) = (matcher.clone(), turn.clone());
        let base = format!("/{full_name}");
        let (found, left, stopped) = with_git(state, &repo, move |g: &GitRepo| {
            let _turn = turn; // held until the scan is done
            let rev = encode_path(&g.default_branch()?.unwrap_or_default());
            let t = Target { repo: full_name, base, rev };
            let mut out = Vec::new();
            let stopped = scan(g, &m, files, &t, wanted, &mut budget, &mut out);
            Ok((out, budget, stopped))
        })
        .await?;
        budget = left;
        results.extend(found);
        if stopped {
            partial = true;
            break;
        }
    }
    let more = results.len() > MAX_RESULTS;
    results.truncate(MAX_RESULTS);
    Ok(Found { files: results, more, partial })
}

/// Searches one revision of a repository, for `who`: files unchanged since
/// the indexed commit come from the index, the rest (all of them, for a
/// regular expression without literal text or without an index) is read.
async fn search_rev(state: &AppState, who: Option<i64>, matcher: &Matcher, repo: &Repo, rev: String) -> AppResult<Option<Found>> {
    let indexed = match &state.search {
        Some(_) => Oid::from_str(&state.core.search_state(repo.id).await?.commit_id).ok(),
        None => None,
    };
    let index = state.search.clone();
    let grams = matcher.grams();
    let repo_id = repo.id as u64;
    let target_rev = encode_path(&rev);
    let planned = with_git(state, repo, move |g: &GitRepo| {
        let Some(tip) = g.resolve_rev(&rev) else { return Ok(None) };
        // Files to read, and whether there are more that may match; without
        // the index, all of them.
        let plan = match (&index, indexed) {
            (Some(index), Some(base)) if !grams.is_empty() => {
                let changes = if base == tip { Some(Default::default()) } else { g.changed_files(base, tip, MAX_DIFF_FILES).ok().flatten() };
                match changes {
                    Some(c) => {
                        let skip: std::collections::HashSet<&str> =
                            c.changed.iter().map(|f| f.path.as_str()).chain(c.deleted.iter().map(String::as_str)).collect();
                        let (candidates, more) = index.candidates_with(&grams, &[repo_id], MAX_CANDIDATES)?;
                        let mut files: Vec<(String, Oid)> = candidates
                            .into_iter()
                            .filter(|c| !skip.contains(c.path.as_str()))
                            .filter_map(|c| Some((c.path, Oid::from_str(&c.blob).ok()?)))
                            .collect();
                        files.extend(c.changed.into_iter().map(|f| (f.path, f.id)));
                        files.sort();
                        Some((files, more))
                    }
                    None => None,
                }
            }
            _ => None,
        };
        Ok(Some((tip, plan)))
    })
    .await?;
    let Some((tip, plan)) = planned else { return Ok(None) };
    if let Some((files, more)) = &plan
        && files.is_empty()
    {
        return Ok(Some(Found { partial: *more, ..Found::default() })); // nothing to read: no turn to wait for
    }
    // Reading files (up to MAX_SCAN_BYTES, and every one without the index)
    // is costly, and anyone can ask for it in a public repository: only a
    // few searches read at a time, until their scans are done (see
    // `run_search`).
    let turn = state.scan_turns.turn(who).await.map_err(|_| AppError::busy())?;
    let cancel = CancelOnDrop::default();
    let (m, mut budget) = (matcher.clone(), Budget::new(&cancel));
    let t = Target { repo: format!("{}/{}", repo.owner, repo.name), base: format!("/{}/{}", repo.owner, repo.name), rev: target_rev };
    with_git(state, repo, move |g: &GitRepo| {
        let _turn = turn; // held until the scan is done
        let (files, others) = match plan {
            Some(plan) => plan,
            None => {
                let (files, all) = g.files(tip, MAX_SCAN_FILES)?;
                (files.into_iter().map(|f| (f.path, f.id)).collect(), !all)
            }
        };
        let mut out = Vec::new();
        let stopped = scan(g, &m, files, &t, MAX_RESULTS + 1, &mut budget, &mut out);
        let more = out.len() > MAX_RESULTS;
        out.truncate(MAX_RESULTS);
        Ok(Some(Found { files: out, more, partial: stopped || others }))
    })
    .await
}

#[derive(Deserialize)]
pub struct SearchQuery {
    #[serde(default)]
    q: String,
    /// Set (to anything) for a regular expression.
    regex: Option<String>,
    /// The branch, tag or commit to search (repository search only).
    #[serde(rename = "ref")]
    rev: Option<String>,
}

#[derive(Template)]
#[template(path = "search.html")]
struct SearchPage {
    page: Page,
    q: String,
    regex: bool,
    problem: Option<String>,
    found: Found,
    searched: bool,
    enabled: bool,
    scope: String,
}

/// `/search`: the default branches of all repositories the viewer can read.
pub async fn global(State(state): State<AppState>, Viewer(viewer): Viewer, Query(sq): Query<SearchQuery>) -> AppResult {
    let q = sq.q.trim().to_owned();
    let regex = sq.regex.is_some();
    let matcher = if q.is_empty() { None } else { Some(Matcher::parse(&q, regex)) };
    let mut problem = matcher.as_ref().and_then(|m| m.as_ref().err().cloned());
    if let Some(Ok(m)) = &matcher
        && m.grams().is_empty()
    {
        problem = Some(format!(
            "To search all repositories, a regular expression needs some literal text ({MIN_QUERY_CHARS} or more characters in a row, like fn \\w+). Within one repository, any expression works."
        ));
    }
    let searched = matcher.is_some() && problem.is_none();
    let found = match (&matcher, searched) {
        (Some(Ok(m)), true) => {
            let repos = state.core.visible_repos(viewer.as_ref()).await?;
            run_search(&state, viewer.as_ref().map(|v| v.id), m, repos).await?
        }
        _ => Found::default(),
    };
    let title = if q.is_empty() { "Search".to_owned() } else { format!("{q} · Search") };
    html(SearchPage {
        enabled: state.search.is_some(),
        page: Page::new(&state, viewer, title),
        q,
        regex,
        problem,
        found,
        searched,
        scope: "on default branches".into(),
    })
}

#[derive(Template)]
#[template(path = "repo/search.html")]
struct RepoSearchPage {
    page: Page,
    repo: RepoView,
    q: String,
    regex: bool,
    problem: Option<String>,
    found: Found,
    searched: bool,
    enabled: bool,
    scope: String,
    /// Branches to choose from, and the one searched.
    branches: Vec<String>,
    rev: String,
}

/// `/<owner>/<repo>/search`: one repository, any branch.
pub async fn in_repo(
    State(state): State<AppState>,
    Viewer(viewer): Viewer,
    Path((owner, name)): Path<(String, String)>,
    Query(sq): Query<SearchQuery>,
) -> AppResult {
    let (repo, access) = load(&state, viewer.as_ref(), &owner, &name).await?;
    let q = sq.q.trim().to_owned();
    let regex = sq.regex.is_some();
    let (st, chosen) = (state.clone(), sq.rev.filter(|r| !r.trim().is_empty()));
    let (rev, branches) = with_git(&state, &repo, move |g| {
        let rev = chosen.map_or_else(|| Ok(g.default_branch()?.unwrap_or_default()), AppResult::Ok)?;
        Ok((rev.clone(), choices(&ref_names(&st, g)?.branches, &rev)))
    })
    .await?;
    let matcher = if q.is_empty() { None } else { Some(Matcher::parse(&q, regex)) };
    let mut problem = matcher.as_ref().and_then(|m| m.as_ref().err().cloned());
    let found = match &matcher {
        Some(Ok(m)) => match search_rev(&state, viewer.as_ref().map(|v| v.id), m, &repo, rev.clone()).await? {
            Some(found) => found,
            None => {
                problem = Some(format!("There's no branch, tag or commit “{rev}”."));
                Found::default()
            }
        },
        _ => Found::default(),
    };
    let searched = matcher.is_some() && problem.is_none();
    html(RepoSearchPage {
        // With an index, searching works even while it's unavailable.
        enabled: true,
        repo: RepoView::new(&state, &repo, access, viewer.as_ref(), "code", &rev).await?,
        page: Page::new(&state, viewer, format!("Search · {}/{}", repo.owner, repo.name)),
        scope: format!("in {rev}"),
        q,
        regex,
        problem,
        found,
        searched,
        branches,
        rev,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::{Scratch, git, scratch_state};
    use crate::turns::{Turn, Turns};

    fn find_all(line: &str, needle: &str) -> Vec<(usize, usize)> {
        Text::new(needle).find(line)
    }

    #[test]
    fn matching_and_highlighting() {
        assert_eq!(find_all("Foo foo FOO", "foo"), [(0, 3), (4, 7), (8, 11)]);
        assert_eq!(highlight("let <a> = 1;", &find_all("let <a> = 1;", "<a>")), "let <mark>&lt;a&gt;</mark> = 1;");
        let long = format!("{}needle{}", "x".repeat(500), "y".repeat(500));
        let h = highlight(&long, &find_all(&long, "needle"));
        assert!(h.starts_with('…') && h.ends_with('…') && h.contains("<mark>needle</mark>"));
        assert!(h.chars().count() < 300);
        // Case changes that alter byte lengths (and cancelling length changes) stay valid.
        assert_eq!(find_all("İstanbul", "stan"), [(2, 6)]);
        assert_eq!(find_all("İabcẞ", "ABC"), [(2, 5)]);
        assert_eq!(highlight("İabcẞ", &find_all("İabcẞ", "ABC")), "İ<mark>abc</mark>ẞ");
        // Whole files are looked at first.
        for (text, has) in [("a\nmy NEEDLE\n", true), ("a need\nle", false), ("300 \u{212A}needle", true), ("", false)] {
            assert_eq!(Text::new("Needle").may_be_in(text), has, "{text}");
        }
    }

    #[test]
    fn unicode_case() {
        // Case pairs of different lengths in UTF-8: ranges are the line's own.
        assert_eq!(find_all("Weg zur STRAẞE", "straße"), [(8, 16)]);
        assert_eq!(highlight("Weg zur STRAẞE", &find_all("Weg zur STRAẞE", "straße")), "Weg zur <mark>STRAẞE</mark>");
        assert_eq!(find_all("die straße", "STRAẞE"), [(4, 11)]);
        assert_eq!(find_all("at 300 \u{212A}", "300 k"), [(3, 10)], "Kelvin sign in the line");
        assert_eq!(find_all("at 300 k", "300 \u{212A}"), [(3, 8)], "Kelvin sign in the needle");
        assert_eq!(find_all("İZMİR", "İzmİr"), [(0, 7)]);
        assert_eq!(find_all("CAFÉ café", "Café"), [(0, 5), (6, 11)]);
        assert_eq!(find_all("ΣΊΣΥΦΟΣ σίσυφος", "Σίσυφος"), [(0, 14), (15, 29)]);
        assert!(find_all("ééé", "ÉÉÉÉ").is_empty());
    }

    #[test]
    fn matchers() {
        let all = |m: &Matcher, line: &str| m.find(line, usize::MAX, || false);
        let text = Matcher::parse("Main(", false).unwrap();
        assert_eq!(all(&text, "fn main() {}"), [(3, 8)]);
        assert!(Matcher::parse("ab", false).is_err(), "too short");
        assert!(Matcher::parse(&"é".repeat(MAX_QUERY_CHARS), false).is_ok());
        let long = "abc".repeat(100);
        for regex in [false, true] {
            assert!(Matcher::parse(&long, regex).unwrap_err().contains("at most 256 characters"));
        }

        let re = Matcher::parse(r"fn\s+\w+\(", true).unwrap();
        assert_eq!(all(&re, "pub fn  run(x)"), [(4, 12)]);
        assert!(all(&re, "FN RUN(").is_empty(), "case-sensitive unless (?i)");
        assert_eq!(re.grams(), keel_search::trigrams("fn"), "too short for trigrams: scan everything");
        let slashed = Matcher::parse("/(?i)hello/", false).unwrap();
        assert_eq!(all(&slashed, "say HELLO"), [(4, 9)]);
        assert_eq!(slashed.grams(), keel_search::trigrams("hello"));
        assert!(all(&Matcher::parse("x*", true).unwrap(), "abc").is_empty(), "empty matches don't count");
        // Only those near the first one, and none once it's over.
        for m in [Matcher::parse("abc", false).unwrap(), Matcher::parse("a.c", true).unwrap()] {
            let line = "- abcabc abc";
            assert_eq!((all(&m, line).len(), m.find(line, 3, || false).len(), m.find(line, 0, || false)), (3, 2, vec![(2, 5)]));
        }
        assert!(Matcher::parse("a.c", true).unwrap().find("abc", 0, || true).is_empty());
        // The end of a very long line is left out, between two characters.
        let long = format!("{}é1", "x".repeat(MAX_REGEX_LINE - 1));
        assert_eq!(all(&Matcher::parse("[é1]", true).unwrap(), &long), []);
        assert!(Matcher::parse("(", true).unwrap_err().contains("valid regular expression"));
        assert!(Matcher::parse("a{1000}{1000}", true).unwrap_err().contains("too complex"));
    }

    #[test]
    fn text_is_prepared_once_per_search() {
        // Every line read is matched: building the expression for each
        // (up to half a millisecond) made this take seconds.
        let m = Matcher::parse(&"é".repeat(MAX_QUERY_CHARS), false).unwrap();
        let text = "ééé\n".repeat(20_000);
        let started = std::time::Instant::now();
        assert!(text.lines().all(|l| m.find(l, 0, || false).is_empty()));
        assert!(started.elapsed() < std::time::Duration::from_secs(1), "took {:?}", started.elapsed());
    }


    #[test]
    fn scans_stop_when_cancelled() {
        let dir = Scratch::new("search-test");
        keel_git::create_bare(&dir.0, "main").unwrap();
        let g = GitRepo::open(&dir.0).unwrap();
        let who = keel_git::Identity::new("Ada", "ada@example.com");
        let changes = [("a.txt", Some("needle\n".as_bytes())), ("b.txt", Some("no needle here\n".as_bytes()))];
        let tip = g.commit_files("main", None, &changes, "two files", &who).unwrap();
        let files: Vec<(String, Oid)> = g.files(tip, MAX_FILES).unwrap().0.into_iter().map(|f| (f.path, f.id)).collect();
        let m = Matcher::parse("needle", false).unwrap();
        let t = Target { repo: "ada/x".into(), base: "/ada/x".into(), rev: "main".into() };
        // (stopped early, files found, bytes read)
        let run = |budget: &mut Budget| {
            let mut out = Vec::new();
            let stopped = scan(&g, &m, files.clone(), &t, MAX_RESULTS, budget, &mut out);
            (stopped, out.len(), MAX_SCAN_BYTES - budget.bytes)
        };
        let cancel = CancelOnDrop::default();
        let mut later = Budget::new(&cancel);
        assert_eq!(run(&mut Budget::new(&cancel)), (false, 2, 22));
        drop(cancel); // with the request, when the client goes away
        assert_eq!(run(&mut later), (true, 0, 0), "nothing more is read");
    }

    /// Some expressions take as long for each match as the line is.
    #[test]
    fn scans_that_take_long() {
        let dir = Scratch::new("search-long");
        keel_git::create_bare(&dir.0, "main").unwrap();
        let g = GitRepo::open(&dir.0).unwrap();
        let who = keel_git::Identity::new("Ada", "ada@example.com");
        let text = format!("{}\n", "A".repeat(MAX_REGEX_LINE)).repeat(12);
        let texts: Vec<_> = (0..20).map(|i| (format!("{i:02}.txt"), format!("{i}\n{text}"))).collect();
        let changes: Vec<_> = texts.iter().map(|(path, text)| (path.as_str(), Some(text.as_bytes()))).collect();
        let tip = g.commit_files("main", None, &changes, "long lines", &who).unwrap();
        let files: Vec<(String, Oid)> = g.files(tip, MAX_FILES).unwrap().0.into_iter().map(|f| (f.path, f.id)).collect();
        let t = Target { repo: "ada/x".into(), base: "/ada/x".into(), rev: "main".into() };
        let m = Matcher::parse(".*[^A-Z]|[A-Z]", true).unwrap();

        let cancel = CancelOnDrop::default();
        let mut budget = Budget { time: Duration::from_millis(300), ..Budget::new(&cancel) };
        let (began, mut out) = (Instant::now(), Vec::new());
        assert!(scan(&g, &m, files.clone(), &t, MAX_RESULTS, &mut budget, &mut out));
        // What it had found until then is there.
        assert!((1..files.len()).contains(&out.len()), "{}", out.len());
        assert!(began.elapsed() < Duration::from_secs(20), "{:?}", began.elapsed());
        // The next job of the same search has no time left.
        assert_eq!(budget.time, Duration::ZERO);
        out.clear();
        assert!(scan(&g, &m, files[..2].to_vec(), &t, MAX_RESULTS, &mut budget, &mut out));
        // Nor has one that waits too long for the disk.
        let mut late = Budget { until: Instant::now(), ..Budget::new(&cancel) };
        assert!(scan(&g, &m, files, &t, MAX_RESULTS, &mut late, &mut out));
        assert!(out.len() < 3);
    }


    /// Polls `f` once, without waiting for it.
    async fn poll_once<F: Future>(f: &mut std::pin::Pin<Box<F>>) -> std::task::Poll<F::Output> {
        std::future::poll_fn(|cx| std::task::Poll::Ready(f.as_mut().poll(cx))).await
    }

    fn pause() -> tokio::time::Sleep {
        tokio::time::sleep(std::time::Duration::from_millis(1))
    }

    /// Takes all turns, each for another account.
    async fn all_turns(turns: &Turns) -> Vec<Turn> {
        let mut taken = Vec::new();
        while turns.running() < turns.limits().all {
            taken.push(turns.turn(Some(1_000 + taken.len() as i64)).await.unwrap());
        }
        taken
    }

    /// Polls `search`, with every turn taken, until it's done or it waits for
    /// one (`None`).
    async fn until_waiting<F: Future>(turns: &Turns, search: &mut std::pin::Pin<Box<F>>) -> Option<F::Output> {
        for _ in 0..10_000 {
            if let std::task::Poll::Ready(out) = poll_once(search).await {
                return Some(out);
            }
            if turns.waiting() > 0 {
                return None;
            }
            pause().await;
        }
        panic!("neither done nor waiting for a turn");
    }

    /// Runs `search` until it has its turn and has handed its scan to the
    /// only blocking thread, kept busy meanwhile, then drops it, as when its
    /// client goes away. Returns how many turns it had then, and once the
    /// scan was done.
    async fn abandon(turns: &Turns, search: impl Future) -> (usize, usize) {
        let mut others = all_turns(turns).await;
        let mut search = Box::pin(search);
        assert!(until_waiting(turns, &mut search).await.is_none(), "it has files to read");
        others.pop();
        // The pool runs blocking work in order: the scan waits for this.
        let (go, busy) = std::sync::mpsc::channel::<()>();
        let busy = tokio::task::spawn_blocking(move || busy.recv());
        assert!(poll_once(&mut search).await.is_pending(), "takes the turn, then waits for the scan");
        drop(search);
        let held = turns.running() - others.len();
        go.send(()).unwrap();
        busy.await.unwrap().unwrap();
        for _ in 0..10_000 {
            if turns.running() == others.len() {
                break; // the scan is done
            }
            pause().await;
        }
        (held, turns.running() - others.len())
    }

    #[test]
    fn abandoned_scans_keep_their_turn() {
        // With one blocking thread, kept busy, an abandoned search's scan
        // goes on after the request is gone, as one reading a large file
        // does: it must keep its turn, or abandoning searches over and
        // over would read many files at once.
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().max_blocking_threads(1).build().unwrap();
        runtime.block_on(async {
            let (state, repo, _dir) = scratch_state("search-slots", &[("a.txt", "needle\n")]).await;
            let m = Matcher::parse("needle", false).unwrap();
            // In the repository, reading every file (it isn't indexed yet).
            let rev = search_rev(&state, None, &m, &repo, "main".into());
            assert_eq!(abandon(&state.scan_turns, rev).await, (1, 0), "the scan holds the turn until it's done");
            // In all repositories, through the index.
            index_repo(&state, state.search.as_ref().unwrap(), repo.id).await.unwrap();
            let all = run_search(&state, Some(1), &m, vec![repo.clone()]);
            assert_eq!(abandon(&state.scan_turns, all).await, (1, 0), "the scan holds the turn until it's done");
        });
    }

    #[tokio::test]
    async fn repositories_that_are_too_large() {
        let (state, repo, _dir) = scratch_state("search-limits", &[("a.txt", "needle\n"), ("b.bin", "\0")]).await;
        let path = state.core.repo_path(&repo);
        let index = state.search.as_ref().unwrap();
        // The commit it has, how much text it was given, and what it finds.
        let indexed = async || {
            index_repo(&state, index, repo.id).await.unwrap();
            let known = state.core.search_state(repo.id).await.unwrap();
            let mut found: Vec<String> = index.candidates("needle", &[repo.id as u64], 10).unwrap().into_iter().map(|c| c.path).collect();
            found.sort();
            (known.commit_id, known.text_bytes, found)
        };
        let commit = |tip: Oid, path_: &str, text: Option<&str>| {
            let who = keel_git::Identity::new("Ada", "ada@example.com");
            GitRepo::open(&path).unwrap().commit_files("main", Some(tip), &[(path_, text.map(str::as_bytes))], "change", &who).unwrap()
        };
        let first: Oid = git(&path, &["rev-parse", "main"], "").parse().unwrap();
        let of_file = |text: usize| (256 + 2 * "a.txt".len() + text) as i64;
        assert_eq!(indexed().await, (first.to_string(), of_file(7) + of_file(1), vec!["a.txt".to_owned()]));

        // Only what changed is read again. What it had before counts, until
        // there would be too much.
        let second = commit(first, "c.txt", Some("needle 2"));
        let all = 2 * of_file(7) + of_file(1) + 1;
        assert_eq!(indexed().await, (second.to_string(), all, vec!["a.txt".to_owned(), "c.txt".to_owned()]));
        state.core.set_search_state(repo.id, &second.to_string(), allowed_text(1 << 20)).await.unwrap();
        let third = commit(second, "a.txt", Some("none"));
        assert_eq!(indexed().await, (third.to_string(), all - 3, vec!["c.txt".to_owned()]));

        // Too many files, or too much text: none of it is in there, until
        // that's over.
        let many = crate::tests::endless(&path, 9, "needle");
        let nothing = |head: Oid| (too_large(head), 0, Vec::new());
        assert_eq!(indexed().await, nothing(many));
        assert_eq!(indexed().await, nothing(many), "also the next time");
        let long = crate::tests::endless(&path, 2, &"needle\n".repeat(MAX_FILE_BYTES / 8));
        assert_eq!(indexed().await, nothing(long));
        git(&path, &["update-ref", "refs/heads/main", &third.to_string()], "");
        assert_eq!(indexed().await, (third.to_string(), all - 3, vec!["c.txt".to_owned()]));
        // Searching such a branch looks at as many files as there's time for.
        let many = crate::tests::endless(&path, 6, "needle");
        let m = Matcher::parse("needle", false).unwrap();
        let found = search_rev(&state, None, &m, &repo, many.to_string()).await.unwrap().unwrap();
        assert_eq!((found.files.len(), found.more), (MAX_RESULTS, true));
    }

    #[tokio::test]
    async fn searches_without_candidates_wait_for_no_turn() {
        let (state, repo, _dir) = scratch_state("search-none", &[("a.txt", "needle\n")]).await;
        index_repo(&state, state.search.as_ref().unwrap(), repo.id).await.unwrap();
        let m = Matcher::parse("haystack", false).unwrap();
        // Every turn taken by long scans: a search the index says has nothing
        // to read doesn't wait for them.
        let _others = all_turns(&state.scan_turns).await;
        let mut rev = Box::pin(search_rev(&state, None, &m, &repo, "main".into()));
        let found = until_waiting(&state.scan_turns, &mut rev).await.expect("waited for a turn").unwrap();
        assert_eq!(found.map(|f| (f.files.len(), f.more, f.partial)), Some((0, false, false)));
        let mut all = Box::pin(run_search(&state, None, &m, vec![repo.clone()]));
        let found = until_waiting(&state.scan_turns, &mut all).await.expect("waited for a turn").unwrap();
        assert_eq!((found.files.len(), found.more, found.partial), (0, false, false));
    }

    /// Commits `files` to the default branch, on top of what's there;
    /// `None` deletes one.
    fn commit(state: &AppState, repo: &Repo, files: &[(String, Option<String>)]) -> Oid {
        let changes: Vec<_> = files.iter().map(|(path, text)| (path.as_str(), text.as_ref().map(|t| t.as_bytes()))).collect();
        let git = GitRepo::open(&state.core.repo_path(repo)).unwrap();
        let who = keel_git::Identity::new("Ada", "ada@example.com");
        git.commit_files("main", git.resolve_rev("main"), &changes, "change", &who).unwrap()
    }

    /// A line's number leads to that line, also in files that are shown
    /// formatted at first.
    #[tokio::test]
    async fn results_lead_to_their_lines() {
        let site = crate::tests::Site::start("search-lines", |_| {}).await;
        let ada = site.user("ada").await;
        let repo = site.state.core.create_repo(&ada, "x", "", false).await.unwrap();
        let files = [("a b.txt", "1\nneedle\n3\n4\n5\nneedle\n"), ("README.md", "# Title\n\nneedle\n")];
        commit(&site.state, &repo, &files.map(|(path, text)| (path.to_owned(), Some(text.to_owned()))));
        index_repo(&site.state, site.state.search.as_ref().unwrap(), repo.id).await.unwrap();
        let mut browser = site.browser();
        for page in ["/ada/x/search?q=needle", "/search?q=needle"] {
            let page = browser.get(page).await;
            page.has(&["a%20b.txt#L2\">2</a>", "a%20b.txt#L6\">6</a>", "README.md?plain=1#L3\">3</a>"]);
            page.has(&["/blob/main/a%20b.txt\"", "/blob/main/README.md\""]);
        }
        browser.get("/ada/x/blob/main/README.md?plain=1").await.has(&["id=\"L3\""]);
    }

    /// More files have the parts of what's looked for than a search looks
    /// at, so it can't say that there's nothing.
    #[tokio::test]
    async fn searches_that_did_not_look_everywhere() {
        let (state, repo, _dir) = scratch_state("search-partial", &[("a.txt", "needle\n")]).await;
        let m = Matcher::parse("abcd", false).unwrap();
        let both = async || {
            index_repo(&state, state.search.as_ref().unwrap(), repo.id).await.unwrap();
            let rev = search_rev(&state, None, &m, &repo, "main".into()).await.unwrap().unwrap();
            let all = run_search(&state, None, &m, vec![repo.clone()]).await.unwrap();
            [rev, all].map(|f| (f.files.len(), f.more, f.partial))
        };
        // Only the longest has it: the index offers that one last.
        let long = ("long".to_owned(), Some(format!("abcd {}", "and more ".repeat(500))));
        let others = (0..MAX_CANDIDATES).map(|i| (format!("f{i}"), Some(format!("abc bcd {i}"))));
        let mut files: Vec<_> = others.chain([long]).collect();
        commit(&state, &repo, &files);
        assert_eq!(both().await, [(0, false, true); 2]);
        // With one less, all of them are looked at.
        files[0].1 = None;
        commit(&state, &repo, &files[..1]);
        assert_eq!(both().await, [(1, false, false); 2]);
    }

    /// keel stops while it builds a new index, as after a restored backup.
    #[tokio::test]
    async fn a_new_index_that_was_not_finished() {
        let (state, repo, _dir) = scratch_state("search-again", &[("a.txt", "needle\n")]).await;
        let index = state.search.clone().unwrap();
        let ada = state.core.user_by_id(repo.owner_id).await.unwrap().unwrap();
        let other = state.core.create_repo(&ada, "other", "", false).await.unwrap();
        commit(&state, &other, &[("b.txt".into(), Some("needle\n".into()))]);
        let found = || {
            let files = index.candidates("needle", &[repo.id as u64, other.id as u64], 10).unwrap();
            files.into_iter().map(|c| c.path).collect::<BTreeSet<_>>().into_iter().collect::<Vec<_>>().join(" ")
        };
        catch_up(&state, &index).await;
        assert_eq!(found(), "a.txt b.txt");
        // Only the first of them is back when keel starts again.
        index.delete_repo(repo.id as u64).unwrap();
        index.delete_repo(other.id as u64).unwrap();
        assert!(index.is_empty());
        state.core.forget_search_states().await.unwrap();
        index_repo(&state, &index, repo.id).await.unwrap();
        assert_eq!(found(), "a.txt");
        catch_up(&state, &index).await;
        assert_eq!(found(), "a.txt b.txt");
        // Gone altogether, though the database has notes of it.
        index.delete_repo(repo.id as u64).unwrap();
        index.delete_repo(other.id as u64).unwrap();
        catch_up(&state, &index).await;
        assert_eq!(found(), "a.txt b.txt");
    }
}
