//! What keeps the server busy for seconds or minutes takes turns: copying
//! repositories, and keeping them in order after pushes.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use keel_git::Repacked;
use tokio::sync::{Mutex, OwnedMutexGuard, OwnedSemaphorePermit, Semaphore};

use crate::per_id::PerId;
use crate::{Core, Error, Result};

/// How many repositories are copied at once (forks, and new ones from
/// templates): each can take a processor and a few hundred MiB of memory.
const COPIES: usize = 2;
/// How long somebody waits for their turn: they're looking at the page.
const COPY_WAIT: Duration = Duration::from_secs(30);

/// Turns for something that takes a while, and that somebody waits for.
pub(crate) struct Turns {
    /// Each account has one at a time.
    accounts: PerId<Mutex<()>>,
    all: Arc<Semaphore>,
    wait: Duration,
    /// What they're told if it isn't their turn by then.
    busy: &'static str,
}

/// Lasts until it's dropped.
pub(crate) type Turn = (OwnedMutexGuard<()>, OwnedSemaphorePermit);

impl Turns {
    pub(crate) fn new(all: usize, wait: Duration, busy: &'static str) -> Self {
        Self { accounts: PerId::default(), all: Arc::new(Semaphore::new(all)), wait, busy }
    }

    /// To copy a repository.
    pub(crate) fn to_copy() -> Self {
        Self::new(COPIES, COPY_WAIT, "Many repositories are being copied at the moment. Try again in a few minutes.")
    }

    pub(crate) async fn turn(&self, account: i64) -> Result<Turn> {
        let turn = async {
            let own = self.accounts.of(account).lock_owned().await;
            (own, self.all.clone().acquire_owned().await.expect("never closed"))
        };
        tokio::time::timeout(self.wait, turn).await.map_err(|_| Error::Busy(self.busy.into()))
    }
}

/// How long packing a repository may keep others waiting for theirs. After
/// that it goes on beside them, unless another one does already.
const LONG: Duration = Duration::from_secs(300);

/// Turns to pack a repository's objects: one at a time, as it takes several
/// processors and plenty of disk.
pub(crate) struct Packing {
    one: Mutex<()>,
    long_one: Mutex<()>,
    long: Duration,
}

impl Default for Packing {
    fn default() -> Self {
        Self { one: Mutex::default(), long_one: Mutex::default(), long: LONG }
    }
}

impl Packing {
    async fn run<T>(&self, work: impl Future<Output = T>) -> T {
        let turn = self.one.lock().await;
        let mut work = std::pin::pin!(work);
        let long = async {
            tokio::time::sleep(self.long).await;
            self.long_one.lock().await
        };
        tokio::select! {
            done = &mut work => done,
            _long = long => {
                drop(turn);
                work.await
            }
        }
    }
}

/// How many repositories get their upkeep after a push at once.
pub(crate) fn upkeep_at_once() -> usize {
    std::thread::available_parallelism().map_or(2, |n| n.get() / 2).max(2)
}

impl Core {
    /// Waits for a turn to copy a repository into the account `owner_id`.
    /// Organizations count as whoever created them.
    pub(crate) async fn copy_turn(&self, owner_id: i64) -> Result<Turn> {
        self.copies.turn(self.account_behind(owner_id).await?).await
    }

    /// What a repository (or wiki) at `path` needs right after a push (see
    /// [`keel_git::run_maintenance`]). Failures are logged: it works without.
    pub(crate) async fn maintain(&self, repo_id: i64, path: PathBuf) {
        let _turn = self.upkeep.acquire().await;
        let done = tokio::task::spawn_blocking(move || keel_git::run_maintenance(&path)).await;
        if let Ok(Err(e)) = done {
            tracing::warn!(repo = repo_id, "maintenance failed: {e}");
        }
    }

    /// Packs the objects of repository `repo_id` (or of its wiki) at `path`
    /// if that's due (see [`keel_git::repack_if_due`]), then measures it
    /// again: packed, it's smaller. Failures are logged; the repository
    /// works as before.
    pub(crate) async fn repack(&self, repo_id: i64, path: PathBuf) {
        self.packing.run(self.repack_now(repo_id, path)).await;
    }

    async fn repack_now(&self, repo_id: i64, path: PathBuf) {
        let started = std::time::Instant::now();
        // `7.git`, or `7.wiki.git` for its wiki.
        let name = path.file_name().unwrap_or_default().to_string_lossy().into_owned();
        let is_repo = path == self.config.repo_path(repo_id);
        let packed = tokio::task::spawn_blocking(move || keel_git::repack_if_due(&path)).await;
        let packed = match packed.map_err(anyhow::Error::from).and_then(|packed| Ok(packed?)) {
            Ok(Repacked::Nothing) => Repacked::Nothing,
            Ok(packed) => {
                tracing::info!(repo = repo_id, "repacked {name} in {:.1?}", started.elapsed());
                packed
            }
            Err(e) => {
                tracing::warn!(repo = repo_id, "repacking {name} failed: {e:#}");
                Repacked::Loose
            }
        };
        if is_repo && let Err(e) = self.recount_copies(repo_id, packed).await {
            tracing::warn!(repo = repo_id, "measuring the commits of pull requests failed: {e}");
        }
        if packed != Repacked::Nothing {
            self.count_arrived(repo_id, None).await;
        }
        // After that: what git has deleted would count for the repository's
        // owner until it was measured again.
        if is_repo && let Err(e) = self.finish_deleted_pulls(repo_id).await {
            tracing::warn!(repo = repo_id, "looking for the commits of deleted pull requests: {e}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn copies_take_turns() {
        let copies = Turns { wait: Duration::from_millis(100), ..Turns::to_copy() };
        let ada = copies.turn(1).await.unwrap();
        let busy = copies.turn(1).await;
        assert!(matches!(&busy, Err(Error::Busy(why)) if why.contains("being copied")), "one for each account");
        let bob = copies.turn(2).await.unwrap();
        assert!(copies.turn(3).await.is_err(), "two in all");
        let done = async {
            tokio::time::sleep(Duration::from_millis(20)).await;
            drop(ada);
        };
        let (carol, ()) = tokio::join!(copies.turn(3), done);
        assert!(carol.is_ok());
        assert!(copies.turn(1).await.is_err());
        drop((bob, carol));
        assert!(copies.turn(1).await.is_ok());
    }

    #[tokio::test]
    async fn organizations_count_as_who_created_them() {
        let (core, _dir) = Core::for_tests().await;
        let ada = core.register("ada", "ada@example.com", "password1").await.unwrap();
        let bob = core.register("bob", "bob@example.com", "password1").await.unwrap();
        let org = core.create_org(&ada, "engines").await.unwrap();
        let _turn = core.copy_turn(org.id).await.unwrap();
        assert!(tokio::time::timeout(Duration::from_millis(100), core.copy_turn(ada.id)).await.is_err());
        assert!(core.copy_turn(bob.id).await.is_ok());
    }

    #[tokio::test]
    async fn long_packing_lets_others_go_on() {
        let packing = Packing { long: Duration::from_millis(100), ..Packing::default() };
        let running = std::sync::atomic::AtomicUsize::new(0);
        let most = std::sync::atomic::AtomicUsize::new(0);
        let pack = |millis: u64| {
            let (packing, running, most) = (&packing, &running, &most);
            async move {
                let work = async {
                    use std::sync::atomic::Ordering::SeqCst;
                    most.fetch_max(running.fetch_add(1, SeqCst) + 1, SeqCst);
                    tokio::time::sleep(Duration::from_millis(millis)).await;
                    running.fetch_sub(1, SeqCst);
                };
                packing.run(work).await;
                tokio::time::Instant::now()
            }
        };
        // Short ones go one after the other.
        tokio::join!(pack(20), pack(20), pack(20));
        assert_eq!(most.load(std::sync::atomic::Ordering::SeqCst), 1);
        // A long one doesn't hold up the others, but a second long one does.
        let (first, second, short) = tokio::join!(pack(1000), pack(700), pack(20));
        assert!(second < short && short < first);
        assert_eq!(most.load(std::sync::atomic::Ordering::SeqCst), 2);
    }
}
