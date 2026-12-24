//! What there's one of for each repository while somebody uses it, like the
//! lock that lets one pass at a time go through its pull requests.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, Weak};

/// One `T` for each repository, for as long as somebody holds it.
#[derive(Default)]
pub(crate) struct PerRepo<T>(Mutex<HashMap<i64, Weak<T>>>);

impl<T: Default> PerRepo<T> {
    /// The one for repository `repo_id`.
    pub(crate) fn of(&self, repo_id: i64) -> Arc<T> {
        let mut all = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(existing) = all.get(&repo_id).and_then(Weak::upgrade) {
            return existing;
        }
        if all.len() > 64 {
            all.retain(|_, one| one.strong_count() > 0);
        }
        let new = Arc::new(T::default());
        all.insert(repo_id, Arc::downgrade(&new));
        new
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_for_each_while_its_used() {
        let all = PerRepo::<Mutex<i32>>::default();
        let first = all.of(1);
        *first.lock().unwrap() = 5;
        assert_eq!(*all.of(1).lock().unwrap(), 5);
        assert_eq!(*all.of(2).lock().unwrap(), 0);
        drop(first);
        assert_eq!(*all.of(1).lock().unwrap(), 0, "nobody held it");
        (0..1000).for_each(|id| drop(all.of(id)));
        assert!(all.0.lock().unwrap().len() < 100);
    }
}
