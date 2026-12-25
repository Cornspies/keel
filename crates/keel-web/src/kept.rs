//! Results about commits that take a while to work out: diffs, blames,
//! whether branches merge. Commits never change, so the results don't
//! either, and are kept in memory, up to a limit on their size.
//!
//! Anybody who can read a repository can ask for them, and how long they
//! take is up to whoever made the commits. So only a few are worked out at
//! once, not all of them from the same account's content, and each of them
//! once, however many ask for it meanwhile. What fails, or takes too long,
//! isn't tried again for a while.

use std::collections::HashMap;
use std::hash::Hash;
use std::sync::Arc;
use std::time::Duration;

use keel_core::Repo;
use keel_git::GitRepo;
use moka::sync::Cache;
use tokio::sync::{Mutex, OwnedMutexGuard};
use tokio::time::{Instant, timeout_at};

use crate::error::{AppError, AppResult};
use crate::repo::with_git_pair;
use crate::turns::{Turn, Turns};
use crate::AppState;

/// How long until something that couldn't be worked out is tried again.
const RETRY_AFTER: Duration = Duration::from_secs(600);

/// Where the commits are that a result is about, and whose turn it takes to
/// work it out.
#[derive(Clone, Copy)]
pub(crate) struct Source<'a> {
    pub repo: &'a Repo,
    /// A fork whose commits are compared with its, or `repo` itself.
    pub fork: &'a Repo,
    /// The account whose content it is, or its organization.
    pub whose: i64,
}

impl<'a> Source<'a> {
    /// Commits of `repo`, which are its owner's.
    pub fn of(repo: &'a Repo) -> Self {
        Self { repo, fork: repo, whose: repo.owner_id }
    }

    /// Commits of `fork`, compared with those of `repo`.
    pub fn with(repo: &'a Repo, fork: &'a Repo) -> Self {
        Self { repo, fork, whose: fork.owner_id }
    }
}

pub(crate) struct Kept<K, V> {
    /// `None` for what couldn't be worked out.
    found: Cache<K, Option<V>>,
    /// Held by whoever works one out. The others with the same key wait for
    /// it here, without keeping a turn from those with another.
    asked: Cache<K, Arc<Mutex<()>>>,
    turns: Turns,
    max_bytes: u64,
}

struct ForgetFailures;

impl<K, V> moka::Expiry<K, Option<V>> for ForgetFailures {
    fn expire_after_create(&self, _: &K, found: &Option<V>, _: std::time::Instant) -> Option<Duration> {
        found.is_none().then_some(RETRY_AFTER)
    }
}

impl<K, V> Kept<K, V>
where
    K: Hash + Eq + Clone + Send + Sync + 'static,
    V: Clone + Send + Sync + 'static,
{
    /// Keeps results of `max_bytes` together, going by `bytes`, and works
    /// out as many at once as there are `turns`. They also say how long a
    /// request waits, for its turn or for somebody else's result.
    pub fn new(max_bytes: u64, turns: &Turns, bytes: impl Fn(&K, &V) -> usize + Send + Sync + 'static) -> Self {
        let weight = move |key: &K, found: &Option<V>| {
            (found.as_ref().map_or(0, |v| bytes(key, v)) + 128).min(u32::MAX as usize) as u32
        };
        Self {
            found: Cache::builder().max_capacity(max_bytes).weigher(weight).expire_after(ForgetFailures).build(),
            asked: Cache::builder().max_capacity(10_000).time_to_idle(RETRY_AFTER).build(),
            turns: turns.clone(),
            max_bytes,
        }
    }

    /// Waits, until then at most, while somebody else works out `key`.
    async fn alone(&self, key: &K, until: Instant) -> AppResult<OwnedMutexGuard<()>> {
        let asked = self.asked.get_with(key.clone(), Arc::default);
        timeout_at(until, asked.lock_owned()).await.map_err(|_| AppError::busy())
    }

    /// Waits for a turn for the content of `whose`, until then at most.
    async fn turn(&self, state: &AppState, whose: i64, until: Instant) -> AppResult<Turn> {
        let account = state.core.account_behind(whose).await?;
        let turn = timeout_at(until, self.turns.turn(Some(account))).await;
        turn.ok().and_then(Result::ok).ok_or_else(AppError::busy)
    }

    /// The result for `key`: kept, or worked out by `f` from `source`. `None`
    /// if that didn't work, now or lately; why is in the log.
    ///
    /// Who stops waiting while it's not begun gives up their place. Once it
    /// is, it goes on to its end, and keeps its turn until then.
    pub async fn get(
        &self,
        state: &AppState,
        source: Source<'_>,
        key: K,
        f: impl FnOnce(&GitRepo, &K) -> keel_git::Result<V> + Send + 'static,
    ) -> AppResult<Option<V>> {
        if let Some(found) = self.found.get(&key) {
            return Ok(found);
        }
        let until = Instant::now() + self.turns.limits().wait;
        let alone = self.alone(&key, until).await?;
        if let Some(found) = self.found.get(&key) {
            return Ok(found);
        }
        let turn = self.turn(state, source.whose, until).await?;
        let (kept, id) = (self.found.clone(), source.repo.id);
        with_git_pair(state, source.repo, source.fork, move |g| {
            let _held = (alone, turn);
            let found = settle(f(g, &key), id)?;
            kept.insert(key, found.clone());
            Ok(found)
        })
        .await
    }

    /// The results for several keys: those that are kept, and the others
    /// worked out by `f`, all by the same job. `f` returns `None` for those
    /// that are left for the next time. The keys of these, and of what
    /// can't be worked out, are missing in the result.
    pub async fn all(
        &self,
        state: &AppState,
        source: Source<'_>,
        keys: Vec<K>,
        mut f: impl FnMut(&GitRepo, &K) -> Option<keel_git::Result<V>> + Send + 'static,
    ) -> AppResult<HashMap<K, V>> {
        let look = || {
            let (mut found, mut missing) = (HashMap::new(), Vec::new());
            for key in &keys {
                match self.found.get(key) {
                    Some(Some(value)) => drop(found.insert(key.clone(), value)),
                    Some(None) => {}
                    None => missing.push(key.clone()),
                }
            }
            (found, missing)
        };
        let (found, missing) = look();
        let Some(first) = missing.first() else { return Ok(found) };
        let until = Instant::now() + self.turns.limits().wait;
        // Who asks for the same ones misses the same one first.
        let alone = self.alone(first, until).await?;
        let (mut found, missing) = look();
        if missing.is_empty() {
            return Ok(found);
        }
        let turn = self.turn(state, source.whose, until).await?;
        let (kept, id) = (self.found.clone(), source.repo.id);
        let new = with_git_pair(state, source.repo, source.fork, move |g| {
            let _held = (alone, turn);
            let mut new = Vec::new();
            for key in missing {
                let Some(result) = f(g, &key) else { continue };
                let result = settle(result, id)?;
                kept.insert(key.clone(), result.clone());
                new.extend(result.map(|value| (key, value)));
            }
            Ok(new)
        })
        .await?;
        found.extend(new);
        Ok(found)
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

/// What's kept of a result: `None` if it couldn't be worked out, in
/// repository `repo`.
fn settle<V>(result: keel_git::Result<V>, repo: i64) -> AppResult<Option<V>> {
    match result {
        Ok(found) => Ok(Some(found)),
        // That's not about these commits.
        Err(e @ keel_git::Error::NoMemory) => Err(e.into()),
        Err(e) => {
            tracing::warn!(repo, "not tried again for {} minutes: {e}", RETRY_AFTER.as_secs() / 60);
            Ok(None)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::turns::Limits;
    use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};

    /// Turns for one at a time.
    fn one(wait: u64) -> Turns {
        Turns::new(Limits { all: 1, ..Limits::for_work(2, Duration::from_millis(wait)) })
    }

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
        let turns = one(5000);
        let kept: Kept<&'static str, usize> = Kept::new(1000, &turns, |_, n| *n);
        let get = |key| kept.get(&state, Source::of(&repo), key, slow);

        // Asked for twice at the same time, and again afterwards.
        let (a, b) = tokio::join!(get("twice"), get("twice"));
        assert_eq!((a.unwrap(), b.unwrap(), get("twice").await.unwrap()), (Some(5), Some(5), Some(5)));
        assert_eq!(BEGUN.load(SeqCst), 1);
        assert_eq!(get("fails").await.unwrap(), None);
        assert_eq!(get("fails").await.unwrap(), None, "not tried again");
        assert_eq!(BEGUN.load(SeqCst), 2);

        // Given up on while it's worked out: it goes on, and keeps its turn.
        let little = Duration::from_millis(50);
        assert!(tokio::time::timeout(little, get("goes on")).await.is_err());
        assert_eq!(turns.running(), 1);
        // Given up on while it waits: never begun.
        assert!(tokio::time::timeout(Duration::from_millis(1), get("waits")).await.is_err());
        assert_eq!(get("goes on").await.unwrap(), Some(7));
        assert_eq!(BEGUN.load(SeqCst), 3);
        // For which it needs the turn that the other gives back.
        assert_eq!(get("waits").await.unwrap(), Some(5));

        kept.found.run_pending_tasks();
        assert_eq!((kept.count(), kept.size()), (4, (4 * 128 + 5 + 7 + 5, 1000)));
    }

    #[tokio::test]
    async fn several_at_once() {
        let (state, repo, _dir) = crate::tests::scratch_state("kept-several", &[("a", "1\n")]).await;
        let turns = one(5000);
        let kept: Kept<&'static str, usize> = Kept::new(10_000, &turns, |_, n| *n);
        let begun = Arc::new(AtomicUsize::new(0));
        let get = async |keys: &[&'static str]| {
            let begun = begun.clone();
            let mut left = 2;
            let found = kept.all(&state, Source::of(&repo), keys.to_vec(), move |_: &GitRepo, key: &&'static str| {
                begun.fetch_add(1, SeqCst);
                std::thread::sleep(Duration::from_millis(20));
                if *key == "fails" {
                    return Some(Err(keel_git::Error::TimedOut));
                }
                left -= 1;
                (left >= 0).then_some(Ok(key.len()))
            });
            let mut found: Vec<_> = found.await.unwrap().into_iter().collect();
            found.sort();
            found
        };
        assert_eq!(get(&[]).await, []);
        assert_eq!((get(&["one", "fails"]).await, begun.load(SeqCst)), (vec![("one", 3)], 2));
        // Only the others are worked out now, and by one of the two.
        let keys = ["one", "fails", "three", "eleven"];
        let all = vec![("eleven", 6), ("one", 3), ("three", 5)];
        let (a, b) = tokio::join!(get(&keys), get(&keys));
        assert_eq!((a, b, begun.load(SeqCst)), (all.clone(), all, 4));
        // What's too much for once comes the next time.
        let keys = ["a", "ab", "abc", "one"];
        assert_eq!(get(&keys).await, [("a", 1), ("ab", 2), ("one", 3)]);
        assert_eq!(get(&keys).await, [("a", 1), ("ab", 2), ("abc", 3), ("one", 3)]);
        assert_eq!(turns.running(), 0);
    }

    #[tokio::test]
    async fn nobody_holds_up_the_others() {
        let (state, repo, _dir) = crate::tests::scratch_state("kept-turns", &[("a", "1\n")]).await;
        // Two at once, but only one of each account.
        let turns = Turns::new(Limits::for_work(1, Duration::from_millis(250)));
        let kept: Kept<usize, usize> = Kept::new(10_000, &turns, |_, n| *n);
        let get = |whose, key: usize, takes| {
            let source = Source { whose, ..Source::of(&repo) };
            kept.get(&state, source, key, move |_, key| {
                std::thread::sleep(Duration::from_millis(takes));
                Ok(*key)
            })
        };
        let busy = |found: AppResult<Option<usize>>| matches!(found, Err(AppError::Busy(_)));
        // One takes long. The next of the same account waits for it, and so
        // does who wants the same. Others don't.
        let others = async {
            tokio::time::sleep(Duration::from_millis(20)).await;
            let begun = Instant::now();
            assert_eq!(get(2, 3, 0).await.unwrap(), Some(3));
            assert!(begun.elapsed() < Duration::from_millis(200));
        };
        let (first, second, same, ()) = tokio::join!(get(1, 1, 600), get(1, 2, 0), get(3, 1, 0), others);
        assert_eq!(first.unwrap(), Some(1));
        assert!(busy(second) && busy(same));
        // Being turned away isn't kept.
        assert_eq!((get(1, 2, 0).await.unwrap(), get(3, 1, 0).await.unwrap()), (Some(2), Some(1)));
        assert_eq!(turns.running(), 0);
    }
}
