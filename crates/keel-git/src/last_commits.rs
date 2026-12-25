//! Which commit last changed each entry of a folder.

use std::collections::hash_map::Entry;
use std::collections::{BinaryHeap, HashMap, HashSet};
use std::io::{BufRead, BufReader, Read};
use std::process::Stdio;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Instant;

use git2::Oid;

use crate::read::{CommitSummary, EntryKind, git_log};
use crate::{Error, GitRepo, Result, Timed};

/// For the entries of folders with more than this, it isn't looked for.
const MAX_ENTRIES: usize = 10_000;
/// How long a path in a list of changed ones can be.
const MAX_RECORD: u64 = 1 << 20;
/// The memory git gets to go through commits: enough for a million of them.
/// What a commit changes is all in memory before git lists it, and folders
/// that contain the same ones over and over can have billions of files.
const MAX_MEMORY: u64 = 256 << 20;
/// Fewer folders than this are looked up one by one right away. If there are
/// more, going through as many commits as this first often finds most.
const FEW_FOLDERS: usize = 16;
const FEW_COMMITS: usize = 500;

/// How many commits [`last_commits_nearby`](GitRepo::last_commits_nearby)
/// goes back through, and how much it reads of their folders: that takes it
/// about 20 ms at most. Farther back git is faster: it knows which files a
/// commit may have changed without reading its folders.
pub const NEARBY: usize = 1_000;
const NEARBY_READ: usize = 4 << 20;

/// How much is done to find them.
#[derive(Clone, Copy, Debug)]
pub struct Effort {
    /// How many commits are gone through.
    pub commits: usize,
    /// How many entries are looked up one by one, which takes a git process
    /// each.
    pub lookups: usize,
    /// When it ends, whatever is found by then.
    pub until: Instant,
}

/// The commits that last changed the entries of a folder, by their names.
#[derive(Clone, Debug)]
pub struct LastCommits {
    pub by_name: HashMap<String, CommitSummary>,
    /// Whether the [`Effort`] was enough for all of them.
    pub complete: bool,
}

/// What's known already: for a commit, the [`LastCommits`] of a folder there.
pub type Known<'a> = dyn Fn(Oid) -> Option<Arc<LastCommits>> + 'a;

/// The entries of a folder whose commit isn't known yet.
struct Pending {
    /// Their objects, and whether they're folders.
    entries: HashMap<String, (Oid, bool)>,
    /// How many aren't folders.
    files: usize,
}

impl Pending {
    fn remove(&mut self, name: &str) {
        if let Some((_, false)) = self.entries.remove(name) {
            self.files -= 1;
        }
    }
}

/// What going through commits found.
#[derive(Default)]
struct Walk {
    found: HashMap<String, Oid>,
    /// Those of them that a merge changed, to confirm with `git log -1`.
    recheck: Vec<String>,
    /// Entries that aren't found, though some of the commits changed them.
    touched: HashSet<String>,
    complete: bool,
}

impl GitRepo {
    /// For the entries of the folder `path` at `commit`, the commits that
    /// last changed them, if that isn't long ago, or it's `known` for a
    /// commit not long ago. After a push it's known for the commit that the
    /// branch was at before, so this takes next to nothing.
    ///
    /// Each entry is followed back, always to the first parent that has it
    /// as it is, until there's none. That's what `git log -1` does, so it's
    /// the same also where one change was made on several branches.
    ///
    /// It ends at the time `until` in any case: small folders can take long
    /// to read, too, depending on how they're stored and where.
    pub fn last_commits_nearby(&self, commit: Oid, path: &str, known: &Known<'_>, until: Instant) -> Result<LastCommits> {
        self.follow_back(commit, path, known, [NEARBY, NEARBY_READ], until)
    }

    /// [`last_commits_nearby`](Self::last_commits_nearby), going back to
    /// this many commits at `most` and reading as much of their folders.
    fn follow_back(&self, commit: Oid, path: &str, known: &Known<'_>, most: [usize; 2], until: Instant) -> Result<LastCommits> {
        let mut by_name = HashMap::new();
        let (Some(pending), Some(folder)) = (self.pending(commit, path)?, self.dir(commit, path)?) else {
            return Ok(LastCommits { by_name, complete: true });
        };
        let mut found: HashMap<String, Oid> = HashMap::new();
        // The commits that some have been followed to, with the folder there.
        // The newest is next, so that those on several lines of history are
        // together again where the lines meet.
        let mut at = HashMap::from([(commit, (folder, pending.entries.into_keys().collect::<HashSet<String>>()))]);
        let mut next = BinaryHeap::from([(i64::MAX, commit)]);
        let (mut commits, mut read) = (0, 0);
        let mut complete = true;
        'back: while let Some((_, id)) = next.pop() {
            let Some((folder, mut names)) = at.remove(&id) else { continue };
            if let Some(known) = known(id) {
                names.retain(|name| match known.by_name.get(name) {
                    Some(c) => {
                        by_name.insert(name.clone(), c.clone());
                        false
                    }
                    None => true,
                });
            }
            if names.is_empty() {
                continue;
            }
            for parent in self.repo.find_commit(id)?.parent_ids() {
                let parent = self.repo.find_commit(parent)?;
                let (before, way) = self.way(parent.tree_id(), path)?;
                let before = before.filter(|item| item.kind() == EntryKind::Dir).map(|item| item.id);
                let size = match before {
                    Some(before) if before != folder => self.folder_size(before)? + self.folder_size(folder)?,
                    _ => 0,
                };
                (commits, read) = (commits + 1, read + way + size);
                if commits > most[0] || read > most[1] || Instant::now() >= until {
                    complete = false;
                    break 'back;
                }
                let Some(before) = before else { continue };
                let changed = if before == folder { HashSet::new() } else { self.take_changed(before, folder, size, &mut names)? };
                let same = std::mem::replace(&mut names, changed);
                if !same.is_empty() {
                    match at.entry(parent.id()) {
                        Entry::Occupied(mut there) => there.get_mut().1.extend(same),
                        Entry::Vacant(new) => {
                            new.insert((before, same));
                            next.push((parent.time().seconds(), parent.id()));
                        }
                    }
                }
                if names.is_empty() {
                    break;
                }
            }
            // No parent has these as they are.
            found.extend(names.into_iter().map(|name| (name, id)));
        }
        by_name.extend(self.commit_summaries(found)?);
        Ok(LastCommits { by_name, complete })
    }

    /// For each entry of the folder `path` at `commit`, finds the most
    /// recent commit that changed it, like `git log -1 -- <path>/<entry>`
    /// would, but by going through history once for the whole folder. There
    /// are none for a folder with more than [`MAX_ENTRIES`].
    ///
    /// That's `git log --name-only`, streamed and stopped as soon as every
    /// entry is resolved. For subfolders git skips unrelated commits using
    /// the commit-graph's changed-path Bloom filters. Merges count when
    /// they differ from every parent (`-c`). Each attribution is checked
    /// against the entry's current object id, so a change on a side branch
    /// that a merge discarded is not reported.
    ///
    /// That is exact for files, except that where one change was made on
    /// several branches it can be another one's. A folder, however, can
    /// differ from every parent of a merge even though each file inside it
    /// matches one of them; only git's per-path history simplification gets
    /// those right. Folders that aren't settled when all files are are
    /// therefore looked up with `git log -1 -- <folder>` (cheap thanks to
    /// the Bloom filters), a few at once. So are entries attributed to a
    /// merge: when the same change reached history through several merges
    /// (e.g. into `master` and a maintenance branch), git prefers the
    /// first-parent line, which commits in the order of their dates don't
    /// tell.
    pub fn last_commits(&self, commit: Oid, path: &str, effort: Effort) -> Result<LastCommits> {
        let Some(mut pending) = self.pending(commit, path)? else {
            return Ok(LastCommits { by_name: HashMap::new(), complete: true });
        };
        let walk = self.go_through(&[commit.to_string()], path, &mut pending, effort, false)?;
        let (mut found, mut complete) = (walk.found, walk.complete);
        if complete {
            let rest = pending.entries.into_keys().chain(walk.recheck).collect();
            let looked_up = self.look_up(commit, path, rest, effort)?;
            found.extend(looked_up.0);
            complete = looked_up.1;
        }
        Ok(LastCommits { by_name: self.commit_summaries(found)?, complete })
    }

    /// Like [`last_commits`](Self::last_commits), but starting from a known
    /// result `base` (entry name → commit) for an ancestor `base_commit`.
    /// Only the commits in `base_commit..commit` are gone through; entries
    /// they didn't touch keep their previous answer. After a push that is a
    /// handful of commits instead of the whole history.
    ///
    /// Returns `None` if `base_commit` isn't an ancestor or the `effort`
    /// isn't enough.
    pub fn last_commits_since(
        &self,
        commit: Oid,
        path: &str,
        base_commit: Oid,
        base: &HashMap<String, Oid>,
        effort: Effort,
    ) -> Result<Option<HashMap<String, CommitSummary>>> {
        if commit != base_commit && !self.repo.graph_descendant_of(commit, base_commit)? {
            return Ok(None);
        }
        let Some(mut pending) = self.pending(commit, path)? else {
            return Ok(Some(HashMap::new()));
        };
        let range = [commit.to_string(), format!("^{base_commit}")];
        let walk = self.go_through(&range, path, &mut pending, effort, true)?;
        if !walk.complete {
            return Ok(None);
        }
        let mut found = walk.found;
        let before = self.pending(base_commit, path)?.map(|pending| pending.entries).unwrap_or_default();
        let mut rest = walk.recheck;
        for (name, (id, _)) in pending.entries {
            let unchanged = !walk.touched.contains(&name) && before.get(&name).is_some_and(|(old, _)| *old == id);
            match base.get(&name) {
                Some(c) if unchanged => {
                    found.insert(name, *c);
                }
                _ => rest.push(name),
            }
        }
        let (looked_up, complete) = self.look_up(commit, path, rest, effort)?;
        found.extend(looked_up);
        if complete { self.commit_summaries(found).map(Some) } else { Ok(None) }
    }

    /// The entries of the folder `path`, if there's one and it doesn't have
    /// too many. Without those whose names aren't UTF-8, and those in folders
    /// with such names: git gives none for what they're shown as.
    fn pending(&self, commit: Oid, path: &str) -> Result<Option<Pending>> {
        if path.contains('\u{FFFD}') {
            return Ok(None);
        }
        let Some(id) = self.dir(commit, path)? else { return Ok(None) };
        let folder = self.folder(id)?;
        if folder.len() > MAX_ENTRIES {
            return Ok(None);
        }
        let entries = folder.iter().filter_map(|e| Some((e.name().ok()?.to_owned(), (e.id(), e.kind() == Some(git2::ObjectType::Tree)))));
        let entries: HashMap<String, (Oid, bool)> = entries.collect();
        Ok(Some(Pending { files: entries.values().filter(|(_, is_folder)| !is_folder).count(), entries }))
    }

    /// Streams `git log --name-only` over `revs`, attributing entries of
    /// `pending` (removing them) to the first commit that produced their
    /// current content. Stops when so few are left that looking them up is
    /// cheaper, unless it's to go `to_end`; or when there has been enough
    /// `effort`, and then it isn't `complete`.
    fn go_through(&self, revs: &[String], path: &str, pending: &mut Pending, effort: Effort, to_end: bool) -> Result<Walk> {
        let mut walk = Walk::default();
        let enough = |pending: &Pending, walk: &Walk, commits: usize| {
            let lookups = if commits < FEW_COMMITS { FEW_FOLDERS.min(effort.lookups) } else { effort.lookups };
            pending.entries.is_empty() || (!to_end && pending.files == 0 && pending.entries.len() + walk.recheck.len() <= lookups)
        };
        if enough(pending, &walk, 0) {
            walk.complete = true;
            return Ok(walk);
        }
        let mut cmd = crate::command();
        cmd.arg("--git-dir")
            .arg(self.repo.path())
            .args(["-c", "log.showSignature=false", "-c", "log.mailmap=false", "log", "--no-color", "-z"])
            .args(["--name-only", "--no-renames", "-c"])
            .arg("--format=%x01%P%x1f%H")
            .args(revs)
            .env("GIT_LITERAL_PATHSPECS", "1")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        if !path.is_empty() {
            cmd.arg("--").arg(path);
        }
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            cmd.process_group(0);
        }
        let mut child = cmd.spawn()?;
        let _watched = crate::watch(child.id(), crate::Whose::Keel);
        crate::memory::limit_memory_to(child.id(), MAX_MEMORY);
        let stdout = child.stdout.take().expect("piped");
        let mut git = crate::ChildGuard::new(child);
        let mut reader = BufReader::new(Timed::new(stdout, effort.until));
        let prefix = if path.is_empty() { String::new() } else { format!("{path}/") };

        let mut token = Vec::new();
        // The commit whose paths come next, whether it's a merge, and which
        // of the pending entries are among them.
        let mut current: Option<(Oid, bool)> = None;
        let mut changed = HashSet::new();
        let mut commits = 0;
        loop {
            token.clear();
            match (&mut reader).take(MAX_RECORD + 1).read_until(0, &mut token) {
                Ok(0) => {
                    self.attribute(current, path, &mut changed, pending, &mut walk)?;
                    // git may have ended for another reason.
                    walk.complete = git.wait()?.success();
                    break;
                }
                Ok(len) if len as u64 > MAX_RECORD => break,
                Ok(_) => {}
                Err(e) if e.kind() == std::io::ErrorKind::TimedOut => break,
                Err(e) => return Err(e.into()),
            }
            if token.last() == Some(&0) {
                token.pop();
            }
            let token = token.strip_prefix(b"\n").unwrap_or(&token);
            if let Some(header) = token.strip_prefix(b"\x01") {
                self.attribute(current, path, &mut changed, pending, &mut walk)?;
                if enough(pending, &walk, commits) {
                    walk.complete = true;
                    break;
                }
                if commits == effort.commits || Instant::now() >= effort.until {
                    break;
                }
                commits += 1;
                current = header.iter().position(|&b| b == 0x1f).and_then(|i| {
                    let is_merge = header[..i].contains(&b' ');
                    Some((Oid::from_str(std::str::from_utf8(&header[i + 1..]).ok()?).ok()?, is_merge))
                });
                continue;
            }
            let name = std::str::from_utf8(token).ok().and_then(|p| p.strip_prefix(prefix.as_str())?.split('/').next());
            if let Some(name) = name
                && pending.entries.contains_key(name)
                && !changed.contains(name)
            {
                changed.insert(name.to_owned());
            }
        }
        // Stops git early if there's what's needed, or no more time.
        git.kill();
        Ok(walk)
    }

    /// Of the entries `changed` by a commit, attributes those to it that
    /// were then what they are now.
    fn attribute(
        &self,
        commit: Option<(Oid, bool)>,
        path: &str,
        changed: &mut HashSet<String>,
        pending: &mut Pending,
        walk: &mut Walk,
    ) -> Result<()> {
        let Some((commit, is_merge)) = commit.filter(|_| !changed.is_empty()) else { return Ok(()) };
        let folder = self.dir(commit, path)?.map(|id| self.folder(id)).transpose()?;
        for name in changed.drain() {
            let then = folder.as_ref().and_then(|folder| Some(folder.get_name(&name)?.id()));
            if then.is_none() || then != pending.entries.get(&name).map(|(id, _)| *id) {
                walk.touched.insert(name);
                continue;
            }
            pending.remove(&name);
            if is_merge {
                walk.recheck.push(name.clone());
            }
            walk.found.insert(name, commit);
        }
        Ok(())
    }

    /// `git log -1 -- <path>/<name>` for each of the `names`, a few at once.
    /// Returns `false` if there wasn't enough `effort` for all.
    fn look_up(&self, commit: Oid, path: &str, mut names: Vec<String>, effort: Effort) -> Result<(Vec<(String, Oid)>, bool)> {
        let too_many = names.len() > effort.lookups;
        names.truncate(effort.lookups);
        if names.is_empty() {
            return Ok((Vec::new(), !too_many));
        }
        let git_dir = self.repo.path();
        let prefix = if path.is_empty() { String::new() } else { format!("{path}/") };
        let at_once = std::thread::available_parallelism().map_or(2, |n| n.get()).min(8).min(names.len());
        let names = Mutex::new(names.into_iter());
        let worker = || {
            let mut found = Vec::new();
            loop {
                // Not in the `match`, where it would be locked until its end.
                let next = names.lock().unwrap_or_else(PoisonError::into_inner).next();
                let Some(name) = next else { return Ok((found, true)) };
                let left = effort.until.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    return Ok((found, false));
                }
                match git_log(git_dir, commit, format!("{prefix}{name}"), None, 0, 1, left) {
                    Ok(latest) => found.extend(latest.first().map(|id| (name, *id))),
                    Err(Error::TimedOut | Error::NoMemory) => return Ok((found, false)),
                    Err(e) => return Err(e),
                }
            }
        };
        std::thread::scope(|scope| {
            let workers: Vec<_> = (0..at_once).map(|_| scope.spawn(worker)).collect();
            let (mut found, mut complete) = (Vec::new(), !too_many);
            for worker in workers {
                let (more, all) = worker.join().unwrap_or_else(|_| Err(Error::Other("a lookup panicked".into())))?;
                found.extend(more);
                complete &= all;
            }
            Ok((found, complete))
        })
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::time::Duration;

    use git2::FileMode;

    use super::*;
    use crate::read::tests::Scratch;
    use crate::trees::tests::endless;

    fn effort(commits: usize) -> Effort {
        Effort { commits, lookups: 200, until: Instant::now() + Duration::from_secs(30) }
    }

    fn all(repo: &GitRepo, commit: Oid, path: &str) -> HashMap<String, Oid> {
        let found = repo.last_commits(commit, path, effort(100)).unwrap();
        assert!(found.complete);
        found.by_name.into_iter().map(|(name, c)| (name, c.id)).collect()
    }

    /// What git itself says, one entry at a time.
    fn by_git(s: &Scratch, commit: Oid, path: &str) -> HashMap<String, Oid> {
        let prefix = if path.is_empty() { String::new() } else { format!("{path}/") };
        let names = s.git(&["ls-tree", "--name-only", &format!("{commit}:{path}")]);
        let of = |name: &str| s.git(&["log", "-1", "--format=%H", &commit.to_string(), "--", &format!("{prefix}{name}")]);
        names.lines().map(|name| (name.to_owned(), Oid::from_str(&of(name)).unwrap())).collect()
    }

    #[test]
    fn per_entry() {
        let s = Scratch::new();
        s.write("a.txt", "1");
        s.write("dir/b.txt", "1");
        let c1 = s.commit("add a and b");
        s.write("a.txt", "2");
        let c2 = s.commit("change a");
        s.write("c.txt", "1");
        let c3 = s.commit("add c");
        let repo = s.open();
        assert_eq!(all(&repo, c3, ""), [("a.txt", c2), ("dir", c1), ("c.txt", c3)].map(|(n, c)| (n.to_owned(), c)).into());
        assert_eq!(all(&repo, c3, "dir"), [("b.txt".to_owned(), c1)].into());
        assert!(all(&repo, c3, "none").is_empty() && all(&repo, c3, "a.txt").is_empty());

        // Too little effort for the first commit leaves out what's from it.
        for effort in [effort(1), Effort { until: Instant::now(), ..effort(100) }] {
            let part = repo.last_commits(c3, "", effort).unwrap();
            assert!(!part.complete && !part.by_name.contains_key("dir") && !part.by_name.contains_key("a.txt"), "{part:?}");
        }
    }

    #[test]
    fn discarded_side_of_a_merge() {
        let s = Scratch::new();
        s.write("f.txt", "base");
        s.commit("base");
        s.git(&["checkout", "-q", "-b", "side"]);
        s.write("f.txt", "side");
        s.commit("side change");
        s.git(&["checkout", "-q", "main"]);
        s.write("f.txt", "main");
        let main_change = s.commit("main change");
        // Newer side commit, but the merge keeps main's version of f.txt.
        s.git(&["checkout", "-q", "side"]);
        s.write("g.txt", "x");
        s.commit("side again");
        s.git(&["checkout", "-q", "main"]);
        s.git(&["merge", "-q", "-s", "ours", "side", "-m", "merge"]);
        let head = Oid::from_str(&s.git(&["rev-parse", "HEAD"])).unwrap();
        assert_eq!(all(&s.open(), head, "")["f.txt"], main_change);
    }

    #[test]
    fn folder_changed_on_both_sides_of_a_merge() {
        let s = Scratch::new();
        s.write("dir/a", "1");
        s.write("dir/b", "1");
        s.commit("base");
        s.git(&["checkout", "-q", "-b", "side"]);
        s.write("dir/b", "side");
        s.commit("side changes b");
        s.git(&["checkout", "-q", "main"]);
        s.write("dir/a", "main");
        s.commit("main changes a");
        s.git(&["merge", "-q", "--no-edit", "side"]);
        let head = Oid::from_str(&s.git(&["rev-parse", "HEAD"])).unwrap();
        // Neither branch's commit alone produced the current `dir`; the merge did.
        assert_eq!(all(&s.open(), head, ""), [("dir".to_owned(), head)].into());
        assert_eq!(by_git(&s, head, "")["dir"], head);
    }

    #[test]
    fn from_an_earlier_result() {
        let s = Scratch::new();
        s.write("a.txt", "1");
        s.write("b.txt", "1");
        s.write("dir/x", "1");
        s.commit("base");
        s.write("b.txt", "2");
        let base = s.commit("change b");
        let old = all(&s.open(), base, "");

        // New commits: change a file, a folder, add an entry; also a
        // change that is reverted (content equal to base, but touched).
        s.write("a.txt", "2");
        s.commit("change a");
        s.write("dir/y", "1");
        s.write("new.txt", "1");
        s.commit("add dir/y and new.txt");
        s.write("b.txt", "3");
        s.commit("change b again");
        s.write("b.txt", "2");
        let head = s.commit("revert b");
        let repo = s.open();
        let since = |from: Oid, to: Oid, effort: Effort| {
            let found = repo.last_commits_since(to, "", from, &old, effort).unwrap();
            found.map(|found| found.into_iter().map(|(name, c)| (name, c.id)).collect::<HashMap<_, _>>())
        };
        assert_eq!(since(base, head, effort(100)).unwrap(), all(&repo, head, ""));
        assert_eq!(all(&repo, head, "")["b.txt"], head);

        // Same commit: everything is reused. Unrelated base: not usable.
        assert_eq!(since(base, base, effort(100)).unwrap(), old);
        assert!(since(head, base, effort(100)).is_none());
        assert!(since(base, head, effort(2)).is_none());
        assert!(since(base, head, Effort { until: Instant::now(), ..effort(100) }).is_none());
    }

    /// A folder that's changed and changed back has the commit that did
    /// that, also if nothing else is left to look for.
    #[test]
    fn folders_changed_back() {
        for with_file in [true, false] {
            let s = Scratch::new();
            if with_file {
                s.write("top/a.txt", "0");
            }
            s.write("top/dir/f", "X");
            s.write("top/other/f", "X");
            let base = s.commit("base");
            let old = all(&s.open(), base, "top");
            s.write("top/dir/f", "Y");
            s.commit("change dir");
            s.write("top/dir/f", "X");
            let back = s.commit("change it back");
            if with_file {
                s.write("top/a.txt", "1");
            }
            let head = s.commit("a");
            let repo = s.open();
            let found = repo.last_commits_since(head, "top", base, &old, effort(100)).unwrap().unwrap();
            let found: HashMap<String, Oid> = found.into_iter().map(|(name, c)| (name, c.id)).collect();
            assert_eq!(found["dir"], back);
            assert_eq!(found, by_git(&s, head, "top"));
            assert_eq!(all(&repo, head, "top"), found);
        }
    }

    /// What's in each file of a commit, and its mode.
    type Files = BTreeMap<&'static str, (usize, FileMode)>;

    /// Random histories, with merges, the same change on several branches,
    /// changes that are taken back, and clocks that are wrong: it's what git
    /// says, whatever is known for the commits before.
    #[test]
    fn like_git() {
        let mut seed = 7u64;
        let mut random = |below: usize| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed >> 32) as usize % below
        };
        for _ in 0..5 {
            let s = Scratch::new();
            let repo = s.open();
            let nothing = repo.repo.find_tree(repo.repo.treebuilder(None).unwrap().write().unwrap()).unwrap();
            let mut commits: Vec<(git2::Commit<'_>, Files)> = Vec::new();
            for i in 0..16 {
                let mut parents: Vec<usize> = (i > 0).then(|| i - 1 - random(i.min(3))).into_iter().collect();
                let mut files = parents.first().map_or_else(Files::new, |one| commits[*one].1.clone());
                if i > 3 && random(3) == 0 {
                    let other = i - 1 - random(4);
                    parents.extend((!parents.contains(&other)).then_some(other));
                    // Each file from one of them.
                    files.extend(commits[other].1.iter().filter(|_| random(2) == 0).map(|(name, file)| (*name, *file)));
                }
                for _ in 0..random(4) {
                    let name = ["a", "b", "d", "d/a", "d/b", "e/a", "e/b", "e/c"][random(8)];
                    files.insert(name, (random(2), if random(5) == 0 { FileMode::BlobExecutable } else { FileMode::Blob }));
                    if random(4) == 0 {
                        files.remove(name);
                    }
                }
                // It can't be both a file and a folder.
                match random(2) {
                    0 => drop(files.remove("d")),
                    _ if files.contains_key("d") => files.retain(|name, _| !name.starts_with("d/")),
                    _ => {}
                }
                let mut tree = git2::build::TreeUpdateBuilder::new();
                for (name, (content, mode)) in &files {
                    tree.upsert(*name, repo.repo.blob(&[b'0' + *content as u8]).unwrap(), *mode).unwrap();
                }
                let tree = repo.repo.find_tree(tree.create_updated(&repo.repo, &nothing).unwrap()).unwrap();
                let time = git2::Time::new(1_700_000_000 + 60 * i as i64 - if random(6) == 0 { 300 } else { 0 }, 0);
                let who = git2::Signature::new("Ada", "ada@example.com", &time).unwrap();
                let parents: Vec<_> = parents.iter().map(|parent| &commits[*parent].0).collect();
                let id = repo.repo.commit(None, &who, &who, &i.to_string(), &tree, &parents).unwrap();
                commits.push((repo.repo.find_commit(id).unwrap(), files));
            }
            for path in ["", "d", "e"] {
                let mut known: HashMap<Oid, Arc<LastCommits>> = HashMap::new();
                for id in commits.iter().map(|(commit, _)| commit.id()).filter(|id| repo.dir(*id, path).unwrap().is_some()) {
                    let right = by_git(&s, id, path);
                    for of in [0, 1, 2, 4] {
                        // For none of them, all, or some.
                        let some: HashSet<Oid> = known.keys().copied().filter(|_| of > 0 && random(of) == 0).collect();
                        let found = repo.last_commits_nearby(id, path, &|id| known.get(&id).filter(|_| some.contains(&id)).cloned(), effort(0).until).unwrap();
                        assert!(found.complete);
                        assert_eq!(found.by_name.into_iter().map(|(name, c)| (name, c.id)).collect::<HashMap<_, _>>(), right, "{path:?} at {id}");
                    }
                    known.insert(id, Arc::new(LastCommits { by_name: repo.commit_summaries(right).unwrap(), complete: true }));
                }
            }
        }
    }

    /// Of the same change on both sides of a merge, it's the first parent's.
    /// What's followed along either side is together again before them.
    #[test]
    fn both_sides_of_a_merge() {
        let s = Scratch::new();
        for name in ["both", "neither", "taken back"] {
            s.write(name, "1");
        }
        let base = s.commit("base");
        s.git(&["checkout", "-q", "-b", "side"]);
        s.write("both", "2");
        s.commit("side");
        s.git(&["checkout", "-q", "main"]);
        s.write("both", "2");
        s.write("taken back", "2");
        let main = s.commit("main");
        s.git(&["merge", "-q", "--no-commit", "side"]);
        s.write("taken back", "1");
        let merge = s.commit("merge");
        let found = s.open().last_commits_nearby(merge, "", &|_| None, effort(0).until).unwrap();
        assert!(found.complete);
        let found: HashMap<String, Oid> = found.by_name.into_iter().map(|(name, c)| (name, c.id)).collect();
        assert_eq!(found, [("both", main), ("neither", base), ("taken back", base)].map(|(name, id)| (name.to_owned(), id)).into());
        assert_eq!(found, by_git(&s, merge, ""));
    }

    /// How far back it goes, and that what's known is taken as it is.
    #[test]
    fn nearby() {
        let s = Scratch::new();
        s.write("old", "1");
        s.write("dir/a", "1");
        let first = s.commit("first");
        s.write("new", "1");
        let second = s.commit("second");
        s.write("new", "2");
        let third = s.commit("third");
        s.write("new", "3");
        s.git(&["add", "-A"]);
        let tree = s.git(&["write-tree"]);
        let merge = ["commit-tree", "-m", "merge", "-p", &first.to_string(), "-p", &second.to_string(), "-p", &third.to_string(), &tree].map(str::to_owned);
        let merge = Oid::from_str(&s.git(&merge.each_ref().map(String::as_str))).unwrap();
        let repo = s.open();
        let found = |commit, known: &Known<'_>, most, time| {
            let found = repo.follow_back(commit, "", known, most, Instant::now() + time).unwrap();
            (found.by_name.into_iter().map(|(name, c)| (name, c.id)).collect::<BTreeMap<_, _>>(), found.complete)
        };
        let are = |names: &[(&str, Oid)]| names.iter().map(|(name, id)| ((*name).to_owned(), *id)).collect::<BTreeMap<_, _>>();
        let (long, none) = (Duration::from_secs(30), |_| None);
        assert_eq!(found(third, &none, [2, 1000], long), (are(&[("dir", first), ("new", third), ("old", first)]), true));
        assert_eq!(found(third, &none, [1, 1000], long), (are(&[("new", third)]), false));
        assert_eq!(found(third, &none, [2, 100], long), (are(&[]), false));
        assert_eq!(found(third, &none, [2, 1000], Duration::ZERO), (are(&[]), false));
        // Each parent counts.
        assert_eq!(found(merge, &none, [3, 1000], long), (are(&[("dir", first), ("new", merge), ("old", first)]), true));
        assert_eq!(found(merge, &none, [2, 1000], long), (are(&[]), false));

        let by_name = repo.commit_summaries([("dir".to_owned(), first), ("new".to_owned(), second), ("old".to_owned(), second)]).unwrap();
        let known = Arc::new(LastCommits { by_name, complete: true });
        let known = |id| (id == second).then(|| known.clone());
        assert_eq!(found(third, &known, [1, 1000], long), (are(&[("dir", first), ("new", third), ("old", second)]), true));
    }

    #[test]
    fn equal_timestamps() {
        let s = Scratch::new();
        s.write("a.txt", "1");
        s.commit("one");
        s.write("a.txt", "2");
        let two = s.commit_same_second("two");
        s.write("b.txt", "1");
        let three = s.commit_same_second("three");
        assert_eq!(all(&s.open(), three, "")["a.txt"], two);
    }

    /// Folders are found by going through commits, not with a process each.
    #[test]
    fn many_folders() {
        let s = Scratch::new();
        let one = |i: usize| s.write(&format!("all/{i:03}/file"), &i.to_string());
        (0..300).for_each(one);
        let first = s.commit("many");
        s.write("all/007/other", "x");
        let second = s.commit("one of them");
        let repo = s.open();
        let found = repo.last_commits(second, "all", Effort { lookups: 0, ..effort(100) }).unwrap();
        assert!(found.complete);
        assert_eq!(found.by_name.len(), 300);
        for (name, c) in &found.by_name {
            assert_eq!(c.id, if name == "007" { second } else { first });
        }
        // Not enough of either.
        let part = repo.last_commits(second, "all", Effort { lookups: 5, ..effort(1) }).unwrap();
        assert_eq!((part.by_name.len(), part.complete), (1, false));

        // Too many entries for it.
        let blob = repo.repo.blob(b"").unwrap();
        let mut tree = repo.repo.treebuilder(None).unwrap();
        for i in 0..=MAX_ENTRIES {
            tree.insert(format!("{i:05}"), blob, 0o100644).unwrap();
        }
        let who = git2::Signature::now("Ada", "ada@example.com").unwrap();
        let tree = repo.repo.find_tree(tree.write().unwrap()).unwrap();
        let huge = repo.repo.commit(None, &who, &who, "huge", &tree, &[]).unwrap();
        assert!(all(&repo, huge, "").is_empty());
    }

    /// Listing what such a commit changes would take git all memory there
    /// is, and forever.
    #[test]
    fn endless_folders() {
        let s = Scratch::new();
        let repo = s.open();
        let commit = endless(&repo, 10, 20, "x");
        let started = Instant::now();
        for time in [Duration::from_millis(500), Duration::from_secs(20)] {
            let found = repo.last_commits(commit, "", Effort { until: Instant::now() + time, ..effort(100) }).unwrap();
            assert!(!found.complete && found.by_name.is_empty(), "{found:?}");
        }
        assert!(started.elapsed() < Duration::from_secs(25), "took {:?}", started.elapsed());
        // Few of them are looked up, which ends at the first change.
        assert_eq!(all(&repo, endless(&repo, 10, 10, "x"), "").len(), 10);
    }
}
