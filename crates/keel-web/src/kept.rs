//! Results about commits that take a while to work out: diffs, blames,
//! whether branches merge. Commits never change, so the results don't
//! either, and are kept in memory, up to a limit on their size.
//!
//! Anybody who can read a repository can ask for them. So only a few are
//! worked out at once, and each of them once, however many ask for it
//! meanwhile. What fails, or takes too long, isn't tried again for a while.

use std::hash::Hash;
use std::sync::Arc;
use std::time::{Duration, Instant};

use keel_core::Repo;
use keel_git::GitRepo;
use moka::sync::Cache;
use tokio::sync::{Mutex, Semaphore};

use crate::error::{AppError, AppResult};
use crate::repo::with_git_pair;
use crate::AppState;

/// How long until something that couldn't be worked out is tried again.
const RETRY_AFTER: Duration = Duration::from_secs(600);

pub(crate) struct Kept<K, V> {
    /// `None` for what couldn't be worked out.
    found: Cache<K, Option<V>>,
    /// Held by whoever works one out. The others with the same key wait for
    /// it here, without keeping a slot from those with another.
    turns: Cache<K, Arc<Mutex<()>>>,
    slots: Arc<Semaphore>,
    max_bytes: u64,
}

struct ForgetFailures;

impl<K, V> moka::Expiry<K, Option<V>> for ForgetFailures {
    fn expire_after_create(&self, _: &K, found: &Option<V>, _: Instant) -> Option<Duration> {
        found.is_none().then_some(RETRY_AFTER)
    }
}

impl<K, V> Kept<K, V>
where
    K: Hash + Eq + Clone + Send + Sync + 'static,
    V: Clone + Send + Sync + 'static,
{
    /// Keeps results of `max_bytes` together, going by `bytes`, and works
    /// out as many at once as there are `slots`.
    pub fn new(max_bytes: u64, slots: &Arc<Semaphore>, bytes: impl Fn(&K, &V) -> usize + Send + Sync + 'static) -> Self {
        let weight = move |key: &K, found: &Option<V>| {
            (found.as_ref().map_or(0, |v| bytes(key, v)) + 128).min(u32::MAX as usize) as u32
        };
        Self {
            found: Cache::builder().max_capacity(max_bytes).weigher(weight).expire_after(ForgetFailures).build(),
            turns: Cache::builder().max_capacity(10_000).time_to_idle(RETRY_AFTER).build(),
            slots: slots.clone(),
            max_bytes,
        }
    }

    /// The result for `key`: kept, or worked out by `f` in `repo`, which can
    /// also read what's in `other`. `None` if that didn't work, now or
    /// lately; why is in the log.
    ///
    /// Who stops waiting while it's not begun gives up their place. Once it
    /// is, it goes on to its end, and takes a slot until then.
    pub async fn get(
        &self,
        state: &AppState,
        repo: &Repo,
        other: &Repo,
        key: K,
        f: impl FnOnce(&GitRepo, &K) -> keel_git::Result<V> + Send + 'static,
    ) -> AppResult<Option<V>> {
        if let Some(found) = self.found.get(&key) {
            return Ok(found);
        }
        let turn = self.turns.get_with(key.clone(), Arc::default).lock_owned().await;
        if let Some(found) = self.found.get(&key) {
            return Ok(found);
        }
        let slot = self.slots.clone().acquire_owned().await.map_err(|e| AppError::Internal(e.into()))?;
        let (kept, id) = (self.found.clone(), repo.id);
        with_git_pair(state, repo, other, move |g| {
            let _held = (turn, slot);
            let found = match f(g, &key) {
                Ok(found) => Some(found),
                // That's not about these commits.
                Err(e @ keel_git::Error::NoMemory) => return Err(e.into()),
                Err(e) => {
                    tracing::warn!(repo = id, "not tried again for {} minutes: {e}", RETRY_AFTER.as_secs() / 60);
                    None
                }
            };
            kept.insert(key, found.clone());
            Ok(found)
        })
        .await
    }

    /// How many are kept.
    pub fn count(&self) -> u64 {
        self.found.entry_count()
    }

    /// How many bytes they take, and may take.
    pub fn size(&self) -> (u64, u64) {
        (self.found.weighted_size(), self.max_bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};

    /// How often something was worked out for a key.
    static BEGUN: AtomicUsize = AtomicUsize::new(0);

    fn slow(_: &GitRepo, key: &&'static str) -> keel_git::Result<usize> {
        BEGUN.fetch_add(1, SeqCst);
        std::thread::sleep(Duration::from_millis(100));
        if *key == "fails" { Err(keel_git::Error::TimedOut) } else { Ok(key.len()) }
    }

    #[tokio::test]
    async fn worked_out_once() {
        let (state, repo, _dir) = crate::tests::scratch_state("kept", &[("a", "1\n")]).await;
        let slots = Arc::new(Semaphore::new(1));
        let kept: Kept<&'static str, usize> = Kept::new(1000, &slots, |_, n| *n);
        let get = |key| kept.get(&state, &repo, &repo, key, slow);

        // Asked for twice at the same time, and again afterwards.
        let (a, b) = tokio::join!(get("twice"), get("twice"));
        assert_eq!((a.unwrap(), b.unwrap(), get("twice").await.unwrap()), (Some(5), Some(5), Some(5)));
        assert_eq!(BEGUN.load(SeqCst), 1);
        assert_eq!(get("fails").await.unwrap(), None);
        assert_eq!(get("fails").await.unwrap(), None, "not tried again");
        assert_eq!(BEGUN.load(SeqCst), 2);

        // Given up on while it's worked out: it goes on, and keeps its slot.
        let little = Duration::from_millis(50);
        assert!(tokio::time::timeout(little, get("goes on")).await.is_err());
        assert_eq!(slots.available_permits(), 0);
        // Given up on while it waits: never begun.
        assert!(tokio::time::timeout(Duration::from_millis(1), get("waits")).await.is_err());
        assert_eq!(get("goes on").await.unwrap(), Some(7));
        assert_eq!(BEGUN.load(SeqCst), 3);
        // For which it needs the slot that the other gives back.
        assert_eq!(get("waits").await.unwrap(), Some(5));

        kept.found.run_pending_tasks();
        assert_eq!((kept.count(), kept.size()), (4, (4 * 128 + 5 + 7 + 5, 1000)));
    }
}
