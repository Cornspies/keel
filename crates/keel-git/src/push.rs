//! What a push changed, for the activity feed and webhooks: ref snapshots
//! and the commits a ref update added.

use std::collections::{BTreeMap, BinaryHeap, HashMap, HashSet};

use git2::Oid;

use crate::read::MAX_MESSAGE;
use crate::{CommitDetail, GitRepo, Result};

/// Branches and tags (full ref names) and what they point at.
pub type Refs = BTreeMap<String, Oid>;

/// One ref a push created, moved or deleted.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RefChange {
    /// Full name, e.g. `refs/heads/main`.
    pub name: String,
    pub old: Option<Oid>,
    pub new: Option<Oid>,
}

impl RefChange {
    /// A change of the branch `name`.
    pub fn branch(name: &str, old: Option<Oid>, new: Option<Oid>) -> Self {
        Self { name: format!("refs/heads/{name}"), old, new }
    }
}

/// The refs that differ between two snapshots, by name.
pub fn ref_changes(before: &Refs, after: &Refs) -> Vec<RefChange> {
    let mut names: Vec<&String> = before.keys().chain(after.keys()).collect();
    names.sort();
    names.dedup();
    names
        .into_iter()
        .filter_map(|name| {
            let (old, new) = (before.get(name).copied(), after.get(name).copied());
            (old != new).then(|| RefChange { name: name.clone(), old, new })
        })
        .collect()
}

/// What one ref update brought, see [`GitRepo::pushed_commits`].
#[derive(Clone, Debug, Default)]
pub struct Pushed {
    /// The newest of them, oldest first. If their messages are longer than
    /// [`MAX_MESSAGE`] together, some have only their first line.
    pub commits: Vec<CommitDetail>,
    /// How many there are.
    pub total: usize,
    /// There are even more: not all were counted.
    pub more: bool,
    /// The old tip is no longer contained.
    pub forced: bool,
}

/// Commits no ref had before a push: when each was made, and its parents.
type Fresh = HashMap<Oid, (i64, Vec<Oid>)>;

impl GitRepo {
    /// All branches and tags as they were before `changes`.
    pub fn refs_before(&self, changes: &[RefChange]) -> Result<Refs> {
        let mut refs = self.refs_snapshot()?;
        for change in changes {
            match change.old {
                Some(old) => refs.insert(change.name.clone(), old),
                None => refs.remove(&change.name),
            };
        }
        Ok(refs)
    }

    /// For each of `changes`, the commits it brought: at most `limit` of
    /// them, and how many there are in total (for a new ref, counting stops
    /// at `count_to`).
    /// `before` are all refs before the push, as for a new ref it's what
    /// none of those had.
    ///
    /// A tag can point at a file or a folder rather than a commit (git.git
    /// has one): that adds no commits.
    pub fn pushed_commits(&self, changes: &[RefChange], before: &Refs, limit: usize, count_to: usize) -> Result<Vec<Pushed>> {
        let commit = |id: Oid| Some(self.repo.find_object(id, None).ok()?.peel_to_commit().ok()?.id());
        let had: HashSet<Oid> = before.values().copied().collect();
        // New refs to something that was there already bring nothing: many
        // can be created at once that way, with a tiny push.
        let created: Vec<Oid> =
            changes.iter().filter(|c| c.old.is_none()).filter_map(|c| c.new).filter(|new| !had.contains(new)).filter_map(commit).collect();
        let fresh = self.fresh_commits(&created, &had, count_to.saturating_mul(created.len()))?;
        changes
            .iter()
            .map(|change| {
                let Some(new) = change.new.filter(|new| change.old.is_some() || !had.contains(new)).and_then(commit) else {
                    return Ok(Pushed::default());
                };
                let old = change.old.and_then(commit);
                let walk = |most: usize| -> Result<(Vec<Oid>, usize)> {
                    let mut walk = self.repo.revwalk()?;
                    walk.push(new)?;
                    if let Some(old) = old {
                        walk.hide(old)?;
                    }
                    let ids = walk.by_ref().take(most).collect::<std::result::Result<Vec<_>, _>>()?;
                    // Counting the others costs next to nothing where
                    // something is hidden: libgit2 has gone through all of
                    // them before it returned the first.
                    let rest = if old.is_some() { walk.count() } else { 0 };
                    Ok((ids, rest))
                };
                let (ids, rest) = match (old, &fresh) {
                    (None, Some(fresh)) if change.old.is_none() => (reached(new, fresh, count_to + 1), 0),
                    (None, _) => walk(count_to + 1)?,
                    (Some(_), _) => walk(limit)?,
                };
                let more = old.is_none() && ids.len() > count_to;
                let forced = match old {
                    Some(old) => !self.is_ancestor(old, new)?,
                    None => false,
                };
                let mut room = MAX_MESSAGE;
                let mut commits = Vec::with_capacity(ids.len().min(limit));
                for &id in ids.iter().take(limit.min(count_to)) {
                    let mut commit = self.commit_detail(id)?;
                    if commit.message.len() > room {
                        commit.message = commit.commit.summary.clone();
                    }
                    room = room.saturating_sub(commit.message.len());
                    commits.push(commit);
                }
                commits.reverse();
                Ok(Pushed { commits, total: ids.len() + rest - usize::from(more), more, forced })
            })
            .collect()
    }

    /// The commits `tips` have and none of `had` does: walked once for all
    /// new refs of a push, however many refs there were before. `None` if
    /// there are `most` or more, or if nothing was there before: then it's
    /// (nearly) all of the history that's new.
    fn fresh_commits(&self, tips: &[Oid], had: &HashSet<Oid>, most: usize) -> Result<Option<Fresh>> {
        let mut fresh = Fresh::new();
        if tips.is_empty() {
            return Ok(Some(fresh));
        }
        if had.is_empty() {
            return Ok(None);
        }
        let mut walk = self.repo.revwalk()?;
        for tip in tips {
            walk.push(*tip)?;
        }
        for tip in had {
            // Tags may point at non-commits; those can't be hidden.
            let _ = walk.hide(*tip);
        }
        for id in walk {
            if fresh.len() >= most {
                return Ok(None);
            }
            let commit = self.repo.find_commit(id?)?;
            fresh.insert(commit.id(), (commit.time().seconds(), commit.parent_ids().collect()));
        }
        Ok(Some(fresh))
    }
}

/// The commits among `fresh` that `tip` reaches, newest first, at most
/// `most` of them.
fn reached(tip: Oid, fresh: &Fresh, most: usize) -> Vec<Oid> {
    let mut found = Vec::new();
    let mut seen = HashSet::from([tip]);
    let mut next = BinaryHeap::new();
    next.extend(fresh.get(&tip).map(|(time, _)| (*time, tip)));
    while let Some((_, id)) = next.pop()
        && found.len() < most
    {
        found.push(id);
        for parent in &fresh[&id].1 {
            if let Some((time, _)) = fresh.get(parent)
                && seen.insert(*parent)
            {
                next.push((*time, *parent));
            }
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::read::tests::Scratch;

    #[test]
    fn push_changes() {
        let s = Scratch::new();
        s.write("a", "1");
        let first = s.commit("first");
        let repo = s.open();
        let before = repo.refs_snapshot().unwrap();
        assert_eq!(before.get("refs/heads/main"), Some(&first));

        s.write("a", "2");
        let second = s.commit("second");
        s.git(&["tag", "v1"]);
        s.git(&["branch", "topic"]);
        let after = repo.refs_snapshot().unwrap();
        let changes = ref_changes(&before, &after);
        let names: Vec<&str> = changes.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, ["refs/heads/main", "refs/heads/topic", "refs/tags/v1"]);
        assert_eq!(repo.refs_before(&changes).unwrap(), before);

        let pushed = repo.pushed_commits(&changes, &before, 10, 10_000).unwrap();
        assert_eq!((pushed[0].commits.len(), pushed[0].total, pushed[0].forced), (1, 1, false));
        assert_eq!(pushed[0].commits[0].commit.id, second);
        // New refs only bring what none had before.
        for new in &pushed[1..] {
            assert_eq!((new.commits.len(), new.total, new.forced), (1, 1, false));
            assert_eq!(new.commits[0].commit.id, second);
        }

        // Rewinding is a forced update with no new commits.
        s.git(&["reset", "-q", "--hard", &first.to_string()]);
        let rewound = ref_changes(&after, &repo.refs_snapshot().unwrap());
        let pushed = repo.pushed_commits(&rewound, &after, 10, 10_000).unwrap();
        assert!(pushed[0].commits.is_empty() && pushed[0].forced);

        s.git(&["branch", "-D", "topic"]);
        let deleted = ref_changes(&after, &repo.refs_snapshot().unwrap());
        let topic = deleted.iter().find(|c| c.name == "refs/heads/topic").unwrap();
        assert!(topic.new.is_none());
        assert_eq!(repo.refs_before(&deleted).unwrap(), after);
        assert_eq!(repo.pushed_commits(std::slice::from_ref(topic), &after, 10, 10_000).unwrap()[0].total, 0);
    }

    #[test]
    fn new_refs_share_a_walk() {
        let s = Scratch::new();
        s.write("a", "1");
        let first = s.commit("first");
        s.git(&["tag", "old"]);
        let repo = s.open();
        let before = repo.refs_snapshot().unwrap();
        // main: first - b - c, side: b - d, and a merge of both.
        let commit = |name: &str| {
            s.write(name, name);
            s.commit(name)
        };
        let b = commit("b");
        let c = commit("c");
        s.git(&["checkout", "-q", "-b", "side", &b.to_string()]);
        let d = commit("d");
        s.git(&["checkout", "-q", "-b", "both"]);
        s.git(&["merge", "-q", "--no-ff", "-m", "merge", &c.to_string()]);
        let merge = Oid::from_str(&s.git(&["rev-parse", "HEAD"])).unwrap();
        s.git(&["tag", "-a", "v1", "-m", "v1", &c.to_string()]);
        s.git(&["branch", "same", &first.to_string()]);
        s.git(&["tag", "-a", "same", "-m", "same", &first.to_string()]);
        s.git(&["branch", "-f", "main", &first.to_string()]);
        let changes = ref_changes(&before, &repo.refs_snapshot().unwrap());
        let brought = |limit, count_to| -> BTreeMap<String, (Vec<Oid>, usize)> {
            let pushed = repo.pushed_commits(&changes, &before, limit, count_to).unwrap();
            let named = changes.iter().map(|c| c.name.clone()).zip(pushed);
            named.map(|(name, p)| (name, (p.commits.iter().map(|c| c.commit.id).collect(), p.total))).collect()
        };
        let all = brought(10, 10_000);
        assert_eq!(all["refs/heads/side"], (vec![b, d], 2));
        assert_eq!(all["refs/tags/v1"], (vec![b, c], 2));
        let (both, total) = &all["refs/heads/both"];
        assert_eq!((both[0], both[3], *total), (b, merge, 4));
        assert_eq!((all["refs/heads/same"].1, all["refs/tags/same"].1), (0, 0), "nothing new");
        // Limited: the newest, and counting stops where it's told to.
        assert_eq!(brought(1, 10_000)["refs/heads/side"], (vec![d], 2));
        assert_eq!(brought(1, 1)["refs/heads/side"], (vec![d], 1));
        // Into an empty repository, all is new.
        let first_push = repo.pushed_commits(&changes, &Refs::new(), 10, 10_000).unwrap();
        let of = |name: &str| changes.iter().position(|c| c.name == name).map(|i| first_push[i].total);
        assert_eq!((of("refs/heads/side"), of("refs/heads/same"), of("refs/heads/both")), (Some(3), Some(1), Some(5)));
    }

    #[test]
    fn tags_of_files_add_no_commits() {
        let s = Scratch::new();
        s.write("key.pub", "a public key");
        s.commit("first");
        let repo = s.open();
        let before = repo.refs_snapshot().unwrap();
        // As git.git's `junio-gpg-pub`: a tag whose object is a file.
        let blob = s.git(&["rev-parse", "HEAD:key.pub"]);
        s.git(&["tag", "-a", "key", "-m", "the key", &blob]);
        s.git(&["tag", "plain", &blob]);
        s.write("a", "1");
        let second = s.commit("second");
        let after = repo.refs_snapshot().unwrap();
        let changes = ref_changes(&before, &after);
        let names: Vec<&str> = changes.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, ["refs/heads/main", "refs/tags/key", "refs/tags/plain"]);
        // Neither breaks the push they came in.
        let pushed = repo.pushed_commits(&changes, &before, 10, 10_000).unwrap();
        assert_eq!((pushed[0].commits[0].commit.id, pushed[0].total), (second, 1));
        for tag in &pushed[1..] {
            assert!(tag.commits.is_empty() && tag.total == 0 && !tag.forced);
        }
        // Counting stops where it's told to.
        let all = [RefChange::branch("new", None, Some(second))];
        let pushed = repo.pushed_commits(&all, &Refs::new(), 10, 1).unwrap();
        assert_eq!((pushed[0].commits.len(), pushed[0].total), (1, 1));
    }
}
