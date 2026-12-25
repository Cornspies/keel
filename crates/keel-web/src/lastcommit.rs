//! "Last commit per directory entry", the slowest thing a tree page shows,
//! served from three cache levels: memory, the database (survives
//! restarts), and incremental updates from a result for an ancestor commit,
//! which nearly always is close by. Only when all of those miss is history
//! walked from scratch.
//!
//! A page does a little for them, only as many at once as there are
//! processor cores, and shows what that finds. All of them are then looked
//! for in the background, once per directory however many ask: pages
//! meanwhile don't walk again, and the browser's request for the rest waits
//! for the result. Crawlers never send that request. Without the background
//! walk, every view of such a directory would repeat the short one and
//! never get anywhere; but for old commits, which every commit page links to
//! and people rarely open, only that request starts it.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use keel_core::{EntryCommits, Repo, RepoEvent};
use keel_git::{CommitSummary, GitRepo, LastCommits, Oid};
use tokio::sync::OwnedSemaphorePermit;

use crate::error::AppResult;
use crate::repo::with_git;
use crate::{AppError, AppState};

/// How much is done to find them.
#[derive(Clone, Copy)]
struct Budget {
    commits: usize,
    lookups: usize,
    time: Duration,
}

/// For a page, which waits for it.
const PAGE: Budget = Budget { commits: 500, lookups: 16, time: Duration::from_secs(2) };
/// In the background: enough for the largest projects.
const BACKGROUND: Budget = Budget { commits: 1_000_000, lookups: 200, time: Duration::from_secs(30) };
/// Commits an incremental update may walk before it is cheaper to start
/// over.
const INCREMENTAL_MAX_COMMITS: usize = 20_000;

/// How long a page waits for its turn.
const PAGE_WAIT: Duration = Duration::from_secs(1);
/// How long to wait after a push until the commits are counted.
const COUNT_WAIT: Duration = Duration::from_secs(60);
/// If all that can be done isn't enough, what was found is shown this long
/// before trying again.
const KEEP_INCOMPLETE: Duration = Duration::from_secs(600);
/// What took less than this to find is found again rather than stored.
const WORTH_STORING: Duration = Duration::from_millis(50);

pub type Found = Arc<LastCommits>;

/// How much of them is kept in memory, in bytes.
pub const MAX_KEPT: u64 = 32 << 20;

/// How long they're kept: for good if they're all there, since commits don't
/// change.
pub struct Keep;

impl moka::Expiry<(Oid, String), Found> for Keep {
    fn expire_after_create(&self, _key: &(Oid, String), found: &Found, _now: Instant) -> Option<Duration> {
        (!found.complete).then_some(KEEP_INCOMPLETE)
    }
}

/// About how much memory `commit` takes.
pub fn kept_bytes(commit: &CommitSummary) -> usize {
    std::mem::size_of::<CommitSummary>() + commit.summary.len() + commit.author.name.len() + commit.author.email.len()
}

/// A search in the background that's under way, and its result for everyone
/// waiting (`Err` if it failed; why is in the log).
pub type Job = futures_util::future::Shared<futures_util::future::BoxFuture<'static, Result<Found, ()>>>;

/// Directories that may wait for their turn in the background at once.
const MAX_JOBS: usize = 256;
/// Hard ceiling even for background browser requests so unbounded paths cannot OOM.
const HARD_MAX_JOBS: usize = 1024;

/// The last commits of the entries of `path` at `commit` that a page can
/// show right away, and whether there may be more of them later
/// ([`all`]). Those are then looked for in the background already if there's
/// `interest`.
pub async fn for_page(state: &AppState, repo: &Repo, commit: Oid, path: &str, interest: bool) -> (Option<Found>, bool) {
    let key = (commit, path.to_owned());
    // Already found, or being looked for: then a short walk adds nothing.
    let known = || match state.last_commits.get(&key) {
        Some(found) => Some((Some(found), false)),
        None => state.last_commit_jobs.lock().unwrap_or_else(|e| e.into_inner()).contains_key(&key).then_some((None, true)),
    };
    if let Some(known) = known() {
        return known;
    }
    let turn = tokio::time::timeout(PAGE_WAIT, state.last_commit_pages.clone().acquire_owned()).await;
    let Ok(Ok(turn)) = turn else { return (None, true) };
    if let Some(known) = known() {
        return known;
    }
    match compute(state, repo, &key, PAGE, turn).await {
        Ok(found) => {
            let more = !found.complete;
            if more && interest {
                job(state, repo, key, true);
            }
            (Some(found), more)
        }
        Err(e) => {
            tracing::warn!(repo = repo.id, path, "looking for last commits: {e:?}");
            (None, false)
        }
    }
}

/// The last commits of all entries of `path` at `commit`, or of as many as
/// can be found in the background.
pub async fn all(state: &AppState, repo: &Repo, commit: Oid, path: &str) -> AppResult<Found> {
    let key = (commit, path.to_owned());
    if let Some(found) = state.last_commits.get(&key) {
        return Ok(found);
    }
    let job = job(state, repo, key, false).ok_or_else(AppError::busy)?;
    job.await.map_err(|()| AppError::Internal(anyhow::anyhow!("computing last commits failed")))
}

/// The search in the background for `key` (a commit and a directory): the
/// one under way, or a new one, unless `limited` and [`MAX_JOBS`] (or
/// [`HARD_MAX_JOBS`]) are waiting. It runs as a task of its own, so it
/// finishes even if whoever asked first goes away.
fn job(state: &AppState, repo: &Repo, key: (Oid, String), limited: bool) -> Option<Job> {
    use futures_util::FutureExt;
    let mut jobs = state.last_commit_jobs.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(job) = jobs.get(&key) {
        return Some(job.clone());
    }
    if (limited && jobs.len() >= MAX_JOBS) || jobs.len() >= HARD_MAX_JOBS {
        return None;
    }
    let (st, repo, k) = (state.clone(), repo.clone(), key.clone());
    // The task can't take itself off the list before it's on it: that
    // needs the lock held here.
    let task = tokio::spawn(async move {
        let found = match st.last_commit_slots.clone().acquire_owned().await {
            Ok(turn) => compute(&st, &repo, &k, BACKGROUND, turn).await,
            Err(e) => Err(AppError::Internal(e.into())),
        };
        if let Ok(found) = &found {
            st.last_commits.insert(k.clone(), found.clone());
        }
        st.last_commit_jobs.lock().unwrap_or_else(|e| e.into_inner()).remove(&k);
        found.map_err(|e| tracing::warn!(repo = repo.id, path = %k.1, "computing last commits: {e:?}"))
    });
    let job: Job = async move { task.await.unwrap_or(Err(())) }.boxed().shared();
    jobs.insert(key, job.clone());
    Some(job)
}

/// The last commits for `key` (a commit and a directory) from the database,
/// from a result for an ancestor, or by walking history as far as the
/// `budget` goes; kept if they're all there. Takes a `turn`, and holds it as
/// long as git is at work, which it is also if nobody waits for it any more.
async fn compute(state: &AppState, repo: &Repo, key: &(Oid, String), budget: Budget, turn: OwnedSemaphorePermit) -> AppResult<Found> {
    let (commit, path) = (key.0, key.1.clone());
    let stored = state.core.stored_last_commits(repo.id, &path, &commit.to_string()).await?;
    let bases = match stored {
        Some(_) => Vec::new(),
        None => state.core.recent_last_commits(repo.id, &path).await?,
    };
    let st = state.clone();
    let (found, took) = with_git(state, repo, move |g| {
        let _turn = turn;
        if let Some(by_name) = stored.and_then(|stored| summaries(g, &stored)) {
            return Ok((LastCommits { by_name, complete: true }, Duration::ZERO));
        }
        let started = Instant::now();
        let bases: Vec<(Oid, EntryCommits)> = bases.into_iter().filter_map(|(base, entries)| Some((Oid::from_str(&base).ok()?, entries))).collect();
        let known = |commit: Oid| {
            st.last_commits.get(&(commit, path.clone())).filter(|found| found.complete).or_else(|| {
                let (_, entries) = bases.iter().find(|(base, _)| *base == commit)?;
                Some(Arc::new(LastCommits { by_name: summaries(g, entries)?, complete: true }))
            })
        };
        let nearby = g.last_commits_nearby(commit, &path, &known, started + budget.time / 10).unwrap_or_else(|e| {
            tracing::debug!(%commit, path, "following last commits back: {e}");
            LastCommits { by_name: HashMap::new(), complete: false }
        });
        if nearby.complete {
            return Ok((nearby, started.elapsed()));
        }
        let effort = keel_git::Effort { commits: budget.commits, lookups: budget.lookups, until: started + budget.time };
        for (base_commit, entries) in &bases {
            let ids = entries
                .iter()
                .filter_map(|(name, id)| Some((name.clone(), Oid::from_str(id).ok()?)))
                .collect();
            let effort = keel_git::Effort { commits: INCREMENTAL_MAX_COMMITS, ..effort };
            // A base that no longer exists (force push + gc) just doesn't help.
            if let Ok(Some(mut by_name)) = g.last_commits_since(commit, &path, *base_commit, &ids, effort) {
                by_name.extend(nearby.by_name);
                return Ok((LastCommits { by_name, complete: true }, started.elapsed()));
            }
        }
        let mut found = g.last_commits(commit, &path, effort)?;
        found.by_name.extend(nearby.by_name);
        Ok((found, started.elapsed()))
    })
    .await?;

    let found = Arc::new(found);
    if found.complete {
        if took >= WORTH_STORING {
            let ids: EntryCommits = found.by_name.iter().map(|(name, c)| (name.clone(), c.id.to_string())).collect();
            if let Err(e) = state.core.store_last_commits(repo.id, &key.1, &commit.to_string(), &ids).await {
                tracing::warn!(repo = repo.id, "storing last commits: {e}");
            }
        }
        state.last_commits.insert(key.clone(), found.clone());
    }
    Ok(found)
}

/// Looks up the commits of a stored result; `None` if any is missing.
fn summaries(g: &GitRepo, stored: &EntryCommits) -> Option<HashMap<String, CommitSummary>> {
    let ids = stored.iter().map(|(name, id)| Some((name.clone(), Oid::from_str(id).ok()?))).collect::<Option<Vec<_>>>()?;
    g.commit_summaries(ids).ok()
}

/// After each push, computes the default branch's root listing in the
/// background, so the first visitor gets a complete page.
pub fn warm_after_pushes(state: AppState) {
    let mut events = state.core.subscribe();
    tokio::spawn(async move {
        loop {
            let repo_id = match events.recv().await {
                Ok(RepoEvent::Pushed { repo_id }) => repo_id,
                Ok(_) => continue,
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
            };
            if let Err(e) = warm(&state, repo_id).await {
                tracing::warn!(repo = repo_id, "warming last commits: {e:?}");
            }
        }
    });
}

async fn warm(state: &AppState, repo_id: i64) -> AppResult<()> {
    let Some(repo) = state.core.repo_by_id(repo_id).await? else {
        return Ok(());
    };
    let head = with_git(state, &repo, |g| {
        Ok(g.default_branch()?.and_then(|b| g.resolve_rev(&b)))
    })
    .await?;
    if let Some(head) = head {
        let started = std::time::Instant::now();
        all(state, &repo, head, "").await?;
        // The front page's sidebar: languages and contributors.
        crate::repo_side::languages(state, &repo, head).await?;
        state.core.repo_activity(&repo, COUNT_WAIT).await?;
        tracing::debug!(repo = repo_id, "warmed the front page in {:?}", started.elapsed());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::{git, scratch_state};

    #[tokio::test]
    async fn the_rest_in_the_background() {
        let (state, repo, _dir) = scratch_state("last-commits", &[("old", "1\n"), ("folder/file", "1\n")]).await;
        let path = state.core.repo_path(&repo);
        let first = git(&path, &["rev-parse", "main"], "");
        // More commits than a page goes through.
        let commit = |i: usize| {
            let from = if i == 0 { "from refs/heads/main^0\n" } else { "" };
            let text = i.to_string();
            format!("commit refs/heads/main\ncommitter Ada <ada@example.com> {} +0000\ndata 0\n{from}M 100644 inline new\ndata {}\n{text}\n", 2_000_000_000 + i, text.len())
        };
        let commits = PAGE.commits.max(keel_git::NEARBY);
        git(&path, &["fast-import", "--quiet"], &(0..=commits).map(commit).collect::<String>());
        let tip: Oid = git(&path, &["rev-parse", "main"], "").parse().unwrap();
        let names = |found: &Found| {
            let mut names: Vec<(String, String)> = found.by_name.iter().map(|(name, c)| (name.clone(), c.id.to_string())).collect();
            names.sort();
            names
        };
        let part = [("new".to_owned(), tip.to_string())];
        let whole = [("folder", first.clone()), ("new", tip.to_string()), ("old", first)].map(|(name, id)| (name.to_owned(), id));

        // What a page finds itself. For a commit that few look at, that's it.
        let (found, more) = for_page(&state, &repo, tip, "", false).await;
        assert_eq!((names(&found.unwrap()), more), (part.to_vec(), true));
        assert!(state.last_commit_jobs.lock().unwrap().is_empty());
        // Otherwise they're all looked for, once, and pages don't wait.
        let slots = state.last_commit_slots.available_permits();
        let busy = state.last_commit_slots.clone().acquire_many_owned(slots as u32).await.unwrap();
        let (found, more) = for_page(&state, &repo, tip, "", true).await;
        assert_eq!((names(&found.unwrap()), more), (part.to_vec(), true));
        let (found, more) = for_page(&state, &repo, tip, "", true).await;
        assert!(found.is_none() && more);
        assert_eq!(state.last_commit_jobs.lock().unwrap().len(), 1);
        drop(busy);
        assert_eq!(names(&all(&state, &repo, tip, "").await.unwrap()), whole);
        let (found, more) = for_page(&state, &repo, tip, "", true).await;
        assert_eq!((names(&found.unwrap()), more), (whole.to_vec(), false));
        assert!(state.last_commit_jobs.lock().unwrap().is_empty());
        // Folders that aren't there have none, and nothing is looked for.
        let (found, more) = for_page(&state, &repo, tip, "none", true).await;
        assert_eq!((found.unwrap().by_name.len(), more), (0, false));
    }

    /// After a push, only what it changed is looked for: the rest is what it
    /// was for the commit before, from memory or the database.
    #[tokio::test]
    async fn after_a_push() {
        let (state, repo, _dir) = scratch_state("last-commits-push", &[("a", "1\n"), ("b", "1\n")]).await;
        let path = state.core.repo_path(&repo);
        let first: Oid = git(&path, &["rev-parse", "main"], "").parse().unwrap();
        let commit = |from: Oid, text: &str| -> Oid {
            let commit = "commit refs/heads/main\ncommitter Ada <ada@example.com> 2000000000 +0000\ndata 0";
            git(&path, &["fast-import", "--quiet"], &format!("{commit}\nfrom {from}\nM 100644 inline b\ndata 2\n{text}\n"));
            git(&path, &["rev-parse", "main"], "").parse().unwrap()
        };
        let before = commit(first, "2");
        let after = commit(before, "3");
        let found = async || {
            state.last_commits.invalidate(&(after, String::new()));
            let found = all(&state, &repo, after, "").await.unwrap();
            assert_eq!((found.by_name.len(), found.by_name["b"].id), (2, after));
            found.by_name["a"].id
        };
        assert_eq!(found().await, first);

        // One that isn't right, which shows that it's used.
        let ids = [("a", before), ("b", before)].map(|(name, id)| (name.to_owned(), id));
        let by_name = with_git(&state, &repo, { let ids = ids.clone(); move |g| Ok(g.commit_summaries(ids)?) }).await.unwrap();
        for complete in [false, true] {
            state.last_commits.insert((before, String::new()), Arc::new(LastCommits { by_name: by_name.clone(), complete }));
            assert_eq!(found().await, if complete { before } else { first });
        }
        state.last_commits.invalidate(&(before, String::new()));
        assert_eq!(found().await, first);
        let ids = ids.into_iter().map(|(name, id)| (name, id.to_string())).collect();
        state.core.store_last_commits(repo.id, "", &before.to_string(), &ids).await.unwrap();
        assert_eq!(found().await, before);
    }

    #[tokio::test]
    async fn many_waiting() {
        let (state, repo, _dir) = scratch_state("last-commits-many", &[("a", "1\n")]).await;
        let tip: Oid = git(&state.core.repo_path(&repo), &["rev-parse", "main"], "").parse().unwrap();
        let slots = state.last_commit_slots.available_permits();
        let busy = state.last_commit_slots.clone().acquire_many_owned(slots as u32).await.unwrap();
        let key = |i: usize| (tip, i.to_string());
        for i in 0..HARD_MAX_JOBS {
            assert_eq!(job(&state, &repo, key(i), true).is_some(), i < MAX_JOBS);
            assert!(job(&state, &repo, key(i), false).is_some());
        }
        assert!(job(&state, &repo, key(HARD_MAX_JOBS), false).is_none());
        assert!(job(&state, &repo, key(0), true).is_some(), "it's among those waiting");
        assert!(matches!(all(&state, &repo, tip, "more").await, Err(AppError::Busy(_))));
        drop(busy);
        all(&state, &repo, tip, "7").await.unwrap();
    }

    #[test]
    fn incomplete_ones_are_kept_for_a_while() {
        let found = |complete| Arc::new(LastCommits { by_name: HashMap::new(), complete });
        let kept = |complete| moka::Expiry::expire_after_create(&Keep, &(Oid::ZERO_SHA1, String::new()), &found(complete), Instant::now());
        assert_eq!((kept(true), kept(false)), (None, Some(KEEP_INCOMPLETE)));
    }
}
