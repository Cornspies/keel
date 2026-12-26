//! Keeps mirrors in sync: pulls into pull mirrors on their schedule, and
//! pushes to push mirrors after changes, with their Git LFS files both ways.
//! Also imports repositories from GitHub and Gitea.
//!
//! git does the fetching and pushing (see `keel_core::mirrors`); this crate
//! schedules the work and is the LFS client, through the same guarded HTTP
//! client as webhooks.
//!
//! The other servers can be anybody's, and as slow as they like. So each kind
//! of work has workers of its own, an account has at most one of them at a
//! time and gets the next one after the others, and nothing goes on for longer
//! than it needs.

mod import;
mod json;
mod lfs;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use keel_core::{Core, SYNCED_BUT};
use tokio::io::AsyncWriteExt;
use tokio::task::JoinSet;

pub use lfs::endpoint;

/// How long an answer may take, except for files (see [`time_for`]).
const ANSWER_TIME: Duration = Duration::from_secs(120);
/// How long a transfer may stand still.
const IDLE: Duration = if cfg!(test) { Duration::from_secs(2) } else { Duration::from_secs(60) };
/// The fewest bytes per second that a file has to come or go with.
const SLOWEST: u64 = 256 << 10;

/// How long the transfer of a file of `size` bytes may take.
fn time_for(size: u64) -> Duration {
    Duration::from_secs(300 + size / SLOWEST)
}

/// The HTTP client for the work here: no proxies, no private addresses
/// (unless allowed), a few checked redirects (storage services use them).
/// Requests for files need a time limit of their own ([`time_for`]).
pub fn client(outbound: &keel_core::Outbound) -> reqwest::Client {
    keel_hooks::safe_client_builder(outbound)
        .redirect(keel_hooks::checked_redirects(outbound, 5))
        .connect_timeout(Duration::from_secs(10))
        .timeout(ANSWER_TIME)
        .build()
        .expect("valid HTTP client configuration")
}

/// What went wrong with a request, without its address: that of a file can
/// be a secret, as whoever has it can get the file.
fn why(e: reqwest::Error) -> String {
    keel_hooks::describe(&e.without_url())
}

/// A response's body, if it's at most `max` bytes, so a server someone
/// points keel at can't make it hold more.
async fn read_capped(mut res: reqwest::Response, max: usize) -> Result<Vec<u8>, String> {
    let too_large = || format!("it's larger than {} MiB", max >> 20);
    if res.content_length().is_some_and(|n| n > max as u64) {
        return Err(too_large());
    }
    let mut body = Vec::new();
    while let Some(chunk) = res.chunk().await.map_err(why)? {
        if body.len() + chunk.len() > max {
            return Err(too_large());
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

/// Sends a request for a file.
async fn ask(request: reqwest::RequestBuilder, size: u64) -> Result<reqwest::Response, String> {
    let answer = tokio::time::timeout(IDLE, request.timeout(time_for(size)).send());
    let res = answer.await.map_err(|_| "the server didn't answer".to_owned())?.map_err(why)?;
    if res.status().is_success() { Ok(res) } else { Err(format!("the server answered {}", res.status())) }
}

/// Writes the body of `res` to `file`, each part if `fits` agrees to it (and
/// how many bytes there are with it). Returns how many there were.
async fn save(
    mut res: reqwest::Response,
    file: &mut tokio::fs::File,
    mut fits: impl FnMut(&[u8], u64) -> Result<(), String>,
) -> Result<u64, String> {
    let mut size = 0;
    loop {
        let part = tokio::time::timeout(IDLE, res.chunk()).await.map_err(|_| "the server stopped sending".to_owned())?;
        let Some(part) = part.map_err(why)? else { break };
        size += part.len() as u64;
        fits(&part, size)?;
        file.write_all(&part).await.map_err(|e| e.to_string())?;
    }
    file.sync_all().await.map_err(|e| e.to_string())?;
    Ok(size)
}

/// A file for something that isn't complete yet, removed when this is
/// dropped (unless it was moved to its place).
struct TempFile(PathBuf);

impl TempFile {
    /// Makes one in `dir`, whose name starts with `name`.
    async fn create(dir: &Path, name: &str) -> std::io::Result<(Self, tokio::fs::File)> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        tokio::fs::create_dir_all(dir).await?;
        let path = dir.join(format!("{name}-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
        let file = tokio::fs::File::options().read(true).write(true).create(true).truncate(true).open(&path).await?;
        Ok((Self(path), file))
    }
}

impl Drop for TempFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// When a job has to come to its end: other servers can have more to send,
/// and more slowly, than anybody else should have to wait for.
struct Clock {
    ends: Instant,
    /// Bytes of files that have been stored since it started. They are worth
    /// their time, so each MiB is another second.
    stored: AtomicU64,
}

impl Clock {
    fn start() -> Self {
        Self::of(Duration::from_secs(3600))
    }

    fn of(time: Duration) -> Self {
        Self { ends: Instant::now() + time, stored: AtomicU64::new(0) }
    }

    /// Whether nothing new may be started.
    fn is_up(&self) -> bool {
        Instant::now() >= self.ends + Duration::from_secs(self.stored.load(Ordering::Relaxed) >> 20)
    }

    fn stored(&self, bytes: u64) {
        self.stored.fetch_add(bytes, Ordering::Relaxed);
    }
}

const DELETED: &str = "The repository was deleted.";
const WENT_WRONG: &str = "Something went wrong here; the server's log says what.";

/// `e` for the repository's page.
fn message(e: keel_core::Error) -> String {
    match e {
        keel_core::Error::Invalid(m) | keel_core::Error::Conflict(m) | keel_core::Error::Busy(m) => m,
        keel_core::Error::NotFound => DELETED.into(),
        keel_core::Error::Internal(e) => {
            tracing::error!("mirrors and imports: {e:#}");
            WENT_WRONG.into()
        }
    }
}

/// The kinds of work.
#[derive(Clone, Copy, Debug)]
enum Queue {
    Pulls,
    Pushes,
    Imports,
}

#[derive(Clone, Copy, Debug)]
enum Job {
    Pull(i64),
    /// A push mirror, and its repository.
    Push(i64, i64),
    Import(i64),
}

impl Queue {
    /// How many of its jobs run at once.
    fn workers(self) -> usize {
        match self {
            Self::Pulls | Self::Pushes => 4,
            Self::Imports => 3,
        }
    }

    /// Rings when there's something new to do.
    fn wakeup(self, core: &Core) -> Arc<tokio::sync::Notify> {
        match self {
            Self::Pulls => core.mirror_wakeup(),
            Self::Pushes => core.push_wakeup(),
            Self::Imports => core.import_wakeup(),
        }
    }

    /// Takes the job that has waited longest, except for those of the
    /// accounts `busy`. Also returns which account it's for.
    async fn claim(self, core: &Core, busy: &[i64]) -> keel_core::Result<Option<(i64, Job)>> {
        Ok(match self {
            Self::Pulls => core.claim_mirror(busy).await?.map(|(repo, account)| (account, Job::Pull(repo))),
            Self::Pushes => core.claim_push_mirror(busy).await?.map(|(id, repo, account)| (account, Job::Push(id, repo))),
            Self::Imports => core.claim_import(busy).await?.map(|(repo, account)| (account, Job::Import(repo))),
        })
    }

    /// When the next job is due, if that's known.
    async fn next_due(self, core: &Core, busy: &[i64]) -> keel_core::Result<Option<i64>> {
        match self {
            Self::Pulls => core.next_mirror_due(busy).await,
            Self::Pushes => core.next_push_due(busy).await,
            Self::Imports => Ok(None),
        }
    }
}

impl Job {
    async fn run(self, core: Core, client: reqwest::Client) {
        match self {
            Self::Pull(repo_id) => pull(&core, &client, repo_id).await,
            Self::Push(id, repo_id) => push(&core, &client, id, repo_id).await,
            Self::Import(repo_id) => import::run(&core, &client, repo_id).await,
        }
    }

    /// Records that it ended without saying how.
    async fn broke_off(self, core: &Core) {
        let error = Some(WENT_WRONG.to_owned());
        let recorded = match self {
            Self::Pull(repo_id) => core.finish_mirror_sync(repo_id, None, error).await,
            Self::Push(id, _) => core.finish_push(id, error).await,
            Self::Import(repo_id) => {
                core.finish_import(repo_id, error.as_deref()).await;
                Ok(())
            }
        };
        if let Err(e) = recorded {
            tracing::warn!("{self:?}: {e}");
        }
    }
}

/// Starts the workers (needs a Tokio runtime).
pub fn start(core: Core) {
    let client = client(&core.config.outbound());
    tokio::spawn(async move {
        // What was going on when keel stopped.
        for result in [core.fail_interrupted_imports().await, core.resume_pushes().await] {
            if let Err(e) = result {
                tracing::warn!("mirrors and imports: {e}");
            }
        }
        for queue in [Queue::Pulls, Queue::Pushes, Queue::Imports] {
            tokio::spawn(work(queue, core.clone(), client.clone()));
        }
    });
}

/// Does what's in the queue, for ever.
async fn work(queue: Queue, core: Core, client: reqwest::Client) {
    let wakeup = queue.wakeup(&core);
    let mut tasks = JoinSet::new();
    // The jobs by their tasks, with whom they are for.
    let mut running: HashMap<tokio::task::Id, (i64, Job)> = HashMap::new();
    let mut served = Vec::new();
    loop {
        let mut wait = Duration::from_secs(300);
        while running.len() < queue.workers() {
            let busy: Vec<i64> = running.values().map(|(account, _)| *account).collect();
            match next_job(queue, &core, &busy, &mut served).await {
                Ok(Some((account, job))) => {
                    let task = tasks.spawn(job.run(core.clone(), client.clone()));
                    running.insert(task.id(), (account, job));
                }
                Ok(None) => {
                    if let Ok(Some(due)) = queue.next_due(&core, &busy).await {
                        wait = Duration::from_secs((due - now()).clamp(1, 300) as u64);
                    }
                    break;
                }
                Err(e) => {
                    tracing::warn!("{queue:?}: {e}");
                    break;
                }
            }
        }
        tokio::select! {
            Some(ended) = tasks.join_next_with_id() => {
                let (task, error) = match ended {
                    Ok((task, ())) => (task, None),
                    Err(e) => (e.id(), Some(e)),
                };
                if let (Some((_, job)), Some(e)) = (running.remove(&task), error) {
                    tracing::error!("{job:?}: {e}");
                    job.broke_off(&core).await;
                }
            }
            () = wakeup.notified() => {}
            () = tokio::time::sleep(wait) => {}
        }
    }
}

/// Takes the next job, except for those of the accounts `busy`. An account
/// that was `served` gets another one after everybody else who waits: if
/// only the time counted, somebody with many jobs that are overdue would
/// always be first.
async fn next_job(queue: Queue, core: &Core, busy: &[i64], served: &mut Vec<i64>) -> keel_core::Result<Option<(i64, Job)>> {
    let mut next = None;
    if !served.is_empty() {
        next = queue.claim(core, &[busy, served].concat()).await?;
    }
    if next.is_none() {
        served.clear();
        next = queue.claim(core, busy).await?;
    }
    served.extend(next.map(|(account, _)| account));
    Ok(next)
}

fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or_default()
}

/// Syncs a pull mirror: git, then the LFS files the new commits need.
pub async fn pull(core: &Core, client: &reqwest::Client, repo_id: i64) {
    pull_within(core, client, repo_id, &Clock::start()).await;
}

async fn pull_within(core: &Core, client: &reqwest::Client, repo_id: i64, clock: &Clock) {
    let mut more = false;
    let mut result = match core.fetch_mirror(repo_id).await {
        Ok(None) => return,
        Ok(Some((remote, wanted))) => {
            let got = lfs::download(core, client, repo_id, &remote, &wanted, clock).await;
            more = got.unfinished && got.problem.is_none();
            core.finish_mirror_sync(repo_id, Some(&got.missing), got.problem.map(|e| format!("{SYNCED_BUT}{e}"))).await
        }
        Err(e) => core.finish_mirror_sync(repo_id, None, Some(message(e))).await,
    };
    // The others' turn, then the rest.
    if more && result.is_ok() {
        result = core.request_mirror_sync(repo_id).await;
    }
    if let Err(e) = result {
        tracing::warn!(repo = repo_id, "recording mirror sync: {e}");
    }
}

/// Pushes to a push mirror: LFS files first (so the commits pointing to
/// them never arrive without them), then git.
pub async fn push(core: &Core, client: &reqwest::Client, id: i64, repo_id: i64) {
    push_within(core, client, id, repo_id, &Clock::start()).await;
}

async fn push_within(core: &Core, client: &reqwest::Client, id: i64, repo_id: i64, clock: &Clock) {
    // Whether all of it is there now.
    let pushed: Result<bool, String> = async {
        // Or it was removed.
        let Some(remote) = core.push_mirror_remote(id).await.map_err(message)? else { return Ok(true) };
        let to_push = core.before_push(id, repo_id, &remote).await.map_err(message)?;
        if !lfs::upload(core, client, id, &remote, &to_push.files, clock).await.map_err(|e| format!("Git LFS: {e}"))? {
            return Ok(false);
        }
        core.push_to_mirror(id, repo_id, &remote, &to_push).await.map_err(message)?;
        Ok(true)
    }
    .await;
    let recorded = match pushed {
        // The others' turn, then the rest.
        Ok(false) => core.request_push(repo_id, id).await,
        pushed => core.finish_push(id, pushed.err()).await,
    };
    if let Err(e) = recorded {
        tracing::warn!(push_mirror = id, "recording push: {e}");
    }
}

#[cfg(test)]
mod tests;
