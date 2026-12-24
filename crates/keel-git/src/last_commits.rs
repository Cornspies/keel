//! Which commit last changed each entry of a folder.

use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader, Read};
use std::process::Stdio;
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::sync::{Mutex, PoisonError};
use std::time::Instant;

use git2::Oid;

use crate::read::{CommitSummary, git_log};
use crate::{Error, GitRepo, Result};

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

/// What a command writes, for as long as there's time: after that, reading
/// fails, also if the command writes nothing.
struct Timed {
    parts: Receiver<std::io::Result<Vec<u8>>>,
    part: std::io::Cursor<Vec<u8>>,
    until: Instant,
}

impl Timed {
    fn new(mut from: impl Read + Send + 'static, until: Instant) -> Self {
        let (send, parts) = std::sync::mpsc::sync_channel(4);
        // Ends with the command, or once nobody reads what it writes.
        std::thread::spawn(move || {
            loop {
                let mut part = vec![0; 64 << 10];
                let read = from.read(&mut part).map(|len| {
                    part.truncate(len);
                    part
                });
                let last = !matches!(&read, Ok(part) if !part.is_empty());
                if send.send(read).is_err() || last {
                    return;
                }
            }
        });
        Self { parts, part: std::io::Cursor::default(), until }
    }
}

impl Read for Timed {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let len = self.part.read(buf)?;
        if len > 0 {
            return Ok(len);
        }
        let left = self.until.saturating_duration_since(Instant::now());
        self.part = match self.parts.recv_timeout(left) {
            Ok(part) if !left.is_zero() => std::io::Cursor::new(part?),
            Ok(_) | Err(RecvTimeoutError::Timeout) => return Err(std::io::ErrorKind::TimedOut.into()),
            Err(RecvTimeoutError::Disconnected) => return Ok(0),
        };
        self.part.read(buf)
    }
}

impl GitRepo {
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
    /// That is exact for files. A folder, however, can differ from every
    /// parent of a merge even though each file inside it matches one of
    /// them; only git's per-path history simplification gets those right.
    /// Folders that aren't settled when all files are are therefore looked
    /// up with `git log -1 -- <folder>` (cheap thanks to the Bloom
    /// filters), a few at once. So are entries attributed to a merge: when
    /// the same change reached history through several merges (e.g. into
    /// `master` and a maintenance branch), git prefers the first-parent
    /// line, which commits in the order of their dates don't tell.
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
    /// too many. Without those whose names aren't UTF-8: git gives none for
    /// what they're shown as.
    fn pending(&self, commit: Oid, path: &str) -> Result<Option<Pending>> {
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
                match git_log(git_dir, commit, &format!("{prefix}{name}"), None, 0, 1, left) {
                    Ok(latest) => found.extend(latest.first().map(|id| (name, *id))),
                    Err(Error::TimedOut) => return Ok((found, false)),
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
    use std::time::Duration;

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
