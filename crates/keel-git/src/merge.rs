//! Merging, for pull requests. Everything runs against the bare repository
//! with git's plumbing: `merge-tree --write-tree` computes the merge result
//! without a working tree, `commit-tree` records it, and `update-ref` moves
//! the branch only if it still points where we expect (compare-and-swap),
//! so a concurrent push can't be overwritten.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

use git2::Oid;

use crate::incoming::Incoming;
use crate::read::decode;
use crate::{CommitDiff, CommitSummary, Error, GitRepo, Result};

/// Name and email recorded on the commits keel makes, and what signs them.
#[derive(Clone, Copy)]
pub struct Identity<'a> {
    pub name: &'a str,
    pub email: &'a str,
    pub signer: Option<&'a dyn Signer>,
    /// Who wrote what's committed, as `Name <address>`, if somebody else.
    pub author: Option<&'a str>,
}

impl<'a> Identity<'a> {
    /// Unsigned commits by `name <email>`.
    pub fn new(name: &'a str, email: &'a str) -> Self {
        Self { name, email, signer: None, author: None }
    }

    /// The same, signed by `signer`.
    pub fn signed_by(self, signer: &'a dyn Signer) -> Self {
        Self { signer: Some(signer), ..self }
    }

    /// The same, of what `author` wrote (see [`Squashed::authors`]).
    pub fn for_author(self, author: Option<&'a str>) -> Self {
        Self { author, ..self }
    }
}

/// Signs the commits keel makes (merges, squashes, rebases, edits in the
/// browser) with the server's key.
pub trait Signer: Send + Sync {
    /// The ASCII-armored signature of `commit` (the commit object without
    /// a signature), for its `gpgsig` header.
    fn sign(&self, commit: &[u8]) -> std::result::Result<String, String>;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MergeStyle {
    /// A merge commit with both tips as parents.
    Merge,
    /// One new commit on top of the base with the combined changes.
    Squash,
    /// The head's commits, replayed one by one on top of the base.
    Rebase,
}

/// Most commits a rebase replays (each takes a `git merge-tree`).
pub const REBASE_LIMIT: usize = 1000;

/// How long all of a rebase may take. Whoever asked for it is waiting.
const REBASE_TIME: Duration = Duration::from_secs(120);

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Mergeability {
    /// Merges cleanly, into this tree (which [`GitRepo::mergeability`]
    /// doesn't keep).
    Clean(Oid),
    Conflicts(Conflicts),
    /// The two have no commit in common, so git won't merge them.
    Unrelated,
}

/// Files with conflicts.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Conflicts {
    /// The first [`MAX_CONFLICTS`] of them.
    pub files: Vec<String>,
    /// How many there are besides.
    pub more: usize,
}

/// Files with conflicts that are named.
const MAX_CONFLICTS: usize = 100;

/// The commits that a branch has and another hasn't.
#[derive(Clone, Debug, Default)]
pub struct Range {
    /// The newest of them, oldest first.
    pub newest: Vec<CommitSummary>,
    /// How many there are.
    pub total: usize,
    /// There are even more: not all were counted.
    pub more: bool,
}

/// How far they are counted, beyond the newest.
const COUNTED: usize = 100_000;

/// What the commits say that are squashed into one.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Squashed {
    /// The first lines of the newest commits' messages, oldest first.
    pub summaries: Vec<String>,
    /// How many commits there are before those.
    pub earlier: usize,
    /// Who wrote them, as `Name <address>`: whoever wrote the oldest commit
    /// that isn't a merge comes first, and those that messages name as
    /// co-authors after the authors. Everybody once, going by the address.
    pub authors: Vec<String>,
}

/// Commits that are read to find out who wrote them: the newest.
const AUTHORS_OF: usize = 20_000;
/// How much of the end of a message is searched for co-authors.
const TRAILERS: usize = 8 * 1024;

/// Most merge bases that are merged into one (see [`GitRepo::joined`]). Two
/// branches that both get the same topic branches, each for itself, have one
/// for each of those since they were last merged with each other.
pub const MAX_MERGE_BASES: usize = 1000;
/// How long that may take before something is compared, all of them together:
/// a page waits for it.
const JOIN_TIME: Duration = Duration::from_secs(20);

fn few_enough(bases: &[Oid]) -> Result<()> {
    if bases.len() > MAX_MERGE_BASES {
        let why = format!("more than {MAX_MERGE_BASES} branches were merged into both since they were merged with each other");
        return Err(Error::Refused(why));
    }
    Ok(())
}

fn short(id: Oid) -> String {
    id.to_string()[..10].to_owned()
}

const GIT_MERGE_TIMEOUT: Duration = Duration::from_secs(60);
/// How long [`GitRepo::branched_off`] may take: a page waits for it, or an
/// import with thousands of them.
const LOOK_BACK_TIME: Duration = Duration::from_secs(20);
const MAX_MERGE_STDOUT: usize = 8 * 1024 * 1024;
const MAX_MERGE_STDERR: usize = 256 * 1024;

/// How git ends if it doesn't know an option, e.g. as it's too old for that.
const UNKNOWN_OPTION: i32 = 129;

/// A folder without files, which git knows in every repository.
const EMPTY_TREE: &str = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";

/// So few commits aren't worth asking git which of them it is (see
/// [`GitRepo::touched`]).
const FEW: usize = 3;

/// How many commits that nothing has git lists at most, for
/// [`GitRepo::used`].
const MAX_UNUSED: usize = 100_000;

fn left(until: Instant) -> Duration {
    until.saturating_duration_since(Instant::now())
}

/// The author of `commit` as it's written there, with the time: libgit2
/// leaves out quotes at the end of a name, and takes none that's empty.
fn author_line<'c>(commit: &'c git2::Commit<'_>) -> Option<Cow<'c, str>> {
    let line = commit.raw_header_bytes().split(|&b| b == b'\n').find_map(|line| line.strip_prefix(b"author "))?;
    Some(decode(commit, line))
}

/// `content`, a commit, with another author: a name and an address, with
/// the time that's there unless `author` has its own.
fn with_author(content: &str, author: &str) -> Option<String> {
    let (start, rest) = content.split_once("\nauthor ")?;
    let (line, rest) = rest.split_once('\n')?;
    let time = if author.ends_with('>') { &line[line.rfind('>')? + 1..] } else { "" };
    Some(format!("{start}\nauthor {author}{time}\n{rest}"))
}

/// The name and address in `line` (`Name <address>`, and what follows), if
/// it has both, and its address in lowercase.
fn name_and_address(line: &str) -> Option<(String, String)> {
    let (name, rest) = line.split_once('<')?;
    let (address, _) = rest.split_once('>')?;
    let (name, address) = (name.trim(), address.trim());
    // Otherwise git would refuse the commit in a push.
    let fits = |s: &str| !s.is_empty() && s.len() <= 300 && !s.contains(|c: char| c.is_control() || "<>".contains(c));
    (fits(name) && fits(address)).then(|| (format!("{name} <{address}>"), address.to_lowercase()))
}

fn run(cmd: &mut Command) -> Result<String> {
    let out = crate::run_bounded(cmd, GIT_MERGE_TIMEOUT, MAX_MERGE_STDOUT, MAX_MERGE_STDERR)?;
    if !out.status.success() {
        return Err(Error::Other(format!(
            "git failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

/// See [`GitRepo::scratch`].
struct Scratch {
    repo: GitRepo,
    _folder: Incoming,
}

impl std::ops::Deref for Scratch {
    type Target = GitRepo;
    fn deref(&self) -> &GitRepo {
        &self.repo
    }
}

impl GitRepo {
    /// The best common ancestors of two commits: the newest commits both
    /// have, usually one. None if their histories have nothing in common.
    pub fn merge_bases(&self, a: Oid, b: Oid) -> Result<Vec<Oid>> {
        if a == b {
            return Ok(vec![a]);
        }
        self.shared(a, &[b], GIT_MERGE_TIMEOUT)
    }

    /// The newest commits that `a` has and any of `with`, in at most `time`.
    fn shared(&self, a: Oid, with: &[Oid], time: Duration) -> Result<Vec<Oid>> {
        if with.is_empty() {
            return Ok(Vec::new());
        }
        // git rather than libgit2, which doesn't read the commit-graph as
        // keel writes it: for a branch thousands of commits behind, that
        // takes it most of a second.
        let mut cmd = self.command();
        cmd.args(["merge-base", "--all"]).args([a].iter().chain(with).map(Oid::to_string));
        let out = crate::run_bounded(&mut cmd, time, MAX_MERGE_STDOUT, MAX_MERGE_STDERR)?;
        match out.status.code() {
            Some(0) => String::from_utf8_lossy(&out.stdout).lines().map(|l| Ok(Oid::from_str(l.trim())?)).collect(),
            Some(1) => Ok(Vec::new()),
            _ => Err(Error::Other(format!("git merge-base: {}", String::from_utf8_lossy(&out.stderr).trim()))),
        }
    }

    /// What `head` branched off from, also if the branch it was for has it by
    /// now: its [`merge_bases`](Self::merge_bases) with that branch as it was
    /// before. `was` are commits that the branch had at some time. The first
    /// that tells counts.
    ///
    /// None if nothing tells: if the branch was just moved forward to
    /// `head`, say, it doesn't show which of the commits were whose.
    pub fn branched_off(&self, head: Oid, was: &[Oid]) -> Result<Vec<Oid>> {
        let until = Instant::now() + LOOK_BACK_TIME;
        for tip in was {
            let mut bases = self.shared(head, &[*tip], left(until))?;
            if bases == [head] {
                bases = self.shared(head, &self.before(*tip, head, left(until))?, left(until))?;
            }
            // It still is if there were too many commits to go back that far.
            if !bases.is_empty() && bases != [head] {
                return Ok(bases);
            }
        }
        Ok(Vec::new())
    }

    /// The branch that ends at `tip` as it was before it got `commit`: what
    /// that was merged into, going back from `tip`. That can be several, and
    /// nothing tells which of them was the branch: it can have come with
    /// another branch, or somebody ran `git pull` and pushed what came of
    /// it, a merge of the branch into their copy. None if it was never
    /// merged: then the branch was moved forward to it.
    fn before(&self, tip: Oid, commit: Oid, time: Duration) -> Result<Vec<Oid>> {
        let mut cmd = self.command();
        cmd.args(["rev-list", "--ancestry-path", "--parents"]).arg(format!("{commit}..{tip}"));
        let out = crate::run_bounded(&mut cmd, time, MAX_MERGE_STDOUT, MAX_MERGE_STDERR)?;
        if !out.status.success() {
            return Err(Error::Other(format!("git rev-list: {}", String::from_utf8_lossy(&out.stderr).trim())));
        }
        let lines = String::from_utf8_lossy(&out.stdout);
        merged_into(&lines, &tip.to_string(), &commit.to_string()).into_iter().map(|id| Ok(Oid::from_str(id)?)).collect()
    }

    /// Which of `heads` have commits that a branch got or lost when it moved
    /// `from` one commit `to` another. With all others it has the same
    /// [`merge_bases`](Self::merge_bases) as before, and as many of their
    /// commits. (Some of these can be among those named, if finding that out
    /// takes longer than it takes to look at each.)
    pub fn touched(&self, from: Oid, to: Oid, heads: &[Oid]) -> Result<HashSet<Oid>> {
        // git would leave it out, and count nothing.
        if let Some(gone) = [from, to].into_iter().find(|id| !self.has_commit(*id)) {
            return Err(Error::Other(format!("commit {gone} is gone")));
        }
        let moved = self.count_moved(from, to, &[])?;
        let (mut touched, mut parts, mut asked) = (HashSet::new(), vec![heads], 0);
        while let Some(part) = parts.pop() {
            if part.len() <= FEW || asked > 32 + heads.len() / 8 {
                touched.extend(part);
                continue;
            }
            asked += 1;
            if self.count_moved(from, to, part)? != moved {
                let (one, other) = part.split_at(part.len() / 2);
                parts.extend([one, other]);
            }
        }
        Ok(touched)
    }

    /// How many commits only one of `a` and `b` has, without those that one
    /// of `others` has too.
    fn count_moved(&self, a: Oid, b: Oid, others: &[Oid]) -> Result<u64> {
        let mut cmd = self.command();
        cmd.args(["rev-list", "--count", "--ignore-missing", "--stdin"]).arg(format!("{a}...{b}"));
        let others: String = others.iter().map(|id| format!("^{id}\n")).collect();
        let out = crate::run_watched(&mut cmd, others.into_bytes(), GIT_MERGE_TIMEOUT, 100, MAX_MERGE_STDERR, || Ok(()))?;
        let count = String::from_utf8_lossy(&out.stdout).trim().parse();
        match (out.status.success(), count) {
            (true, Ok(count)) => Ok(count),
            _ => Err(Error::Other(format!("git rev-list: {}", String::from_utf8_lossy(&out.stderr).trim()))),
        }
    }

    /// What `head` changes, compared with `bases`, its
    /// [`merge_bases`](Self::merge_bases) with a branch (or with nothing if
    /// they have none), with the bounds of [`diff_range`](Self::diff_range).
    /// Writes nothing to the repository.
    pub fn diff_since(&self, bases: &[Oid], head: Oid, max_files: usize, max_lines: usize) -> Result<CommitDiff> {
        self.changes(bases, head, max_files, max_lines, None)
    }

    /// The same, but of the files that [`diff_since`](Self::diff_since)
    /// finds, only those that it shows as `path`: one, or two if a file was
    /// replaced by a link, say. None if there's no such change.
    pub fn file_diff_since(&self, bases: &[Oid], head: Oid, path: &str, max_lines: usize) -> Result<CommitDiff> {
        self.changes(bases, head, 2, max_lines, Some(path))
    }

    fn changes(&self, bases: &[Oid], head: Oid, max_files: usize, max_lines: usize, only: Option<&str>) -> Result<CommitDiff> {
        if bases.len() < 2 {
            return self.diff(bases.first().copied(), head, max_files, max_lines, only);
        }
        let scratch = self.scratch()?;
        let joined = scratch.joined(bases, true, Instant::now() + JOIN_TIME)?;
        scratch.diff(joined, head, max_files, max_lines, only)
    }

    /// What changes since `bases` (see [`merge_bases`](Self::merge_bases))
    /// are compared with. `None` if there are none.
    ///
    /// Where branches were merged both ways there can be several. git then
    /// merges those first, and what it merges is the difference to that:
    /// so the same happens here, or keel would show other changes than it
    /// merges (undoing a fix that's in only one of them, say). The commit
    /// returned is then one made for this, with the others as its parents.
    ///
    /// Where they conflict with each other it has both versions, with
    /// conflict markers, or, to be `shown`, the first: a merge without
    /// conflicts changes nothing there.
    fn joined(&self, bases: &[Oid], shown: bool, until: Instant) -> Result<Option<Oid>> {
        few_enough(bases)?;
        let Some((&first, others)) = bases.split_first() else { return Ok(None) };
        others.iter().try_fold(first, |a, &b| self.join(a, b, shown, until)).map(Some)
    }

    /// `a` and `b` merged, conflicts included, as git merges several merge
    /// bases. The same two always make the same commit.
    fn join(&self, a: Oid, b: Oid, shown: bool, until: Instant) -> Result<Oid> {
        let merge = |options: &[&str]| {
            let mut cmd = self.merge_command();
            cmd.arg("--allow-unrelated-histories").args(options).arg(a.to_string()).arg(b.to_string());
            crate::run_bounded(&mut cmd, left(until), MAX_MERGE_STDOUT, MAX_MERGE_STDERR)
        };
        let mut out = merge(if shown { &["-Xours"] } else { &[] })?;
        if shown && out.status.code() == Some(UNKNOWN_OPTION) {
            out = merge(&[])?;
        }
        let tree = String::from_utf8_lossy(&out.stdout).lines().next().and_then(|l| Oid::from_str(l.trim()).ok());
        let (Some(0 | 1), Some(tree)) = (out.status.code(), tree) else {
            return Err(Error::Other(format!("git merge-tree: {}", String::from_utf8_lossy(&out.stderr).trim())));
        };
        // Written meanwhile, by another process.
        self.repo.odb()?.refresh()?;
        let who = git2::Signature::new("keel", "keel@localhost", &git2::Time::new(0, 0))?;
        let parents = [self.repo.find_commit(a)?, self.repo.find_commit(b)?];
        let tree = self.repo.find_tree(tree)?;
        Ok(self.repo.commit(None, &who, &who, "Merged common ancestors\n", &tree, &parents.each_ref())?)
    }

    /// This repository for commands that write objects which are only of
    /// use until they're done: it has the same ones (but no refs), and what
    /// is written to it is gone when it's dropped. People can look at
    /// repositories they can't write to, which must not make them grow.
    fn scratch(&self) -> Result<Scratch> {
        let others: Vec<&Path> = self.also.as_deref().into_iter().collect();
        let folder = Incoming::unique(self.repo.path(), &others)?;
        Ok(Scratch { repo: Self::open(&folder.0)?, _folder: folder })
    }

    /// How much space the objects take that the commit `tip` needs, but no
    /// branch and no tag does, and none of the commits `others`.
    pub fn bytes_only_for(&self, tip: Oid, others: &[Oid]) -> Result<u64> {
        let mut cmd = self.command();
        cmd.args(["rev-list", "--objects", "--disk-usage", &tip.to_string(), "--not", "--branches", "--tags"]);
        cmd.args(others.iter().filter(|id| self.has_commit(**id)).map(Oid::to_string));
        run(&mut cmd)?.parse().map_err(|_| Error::Other("git rev-list printed no size".into()))
    }

    /// Whether the commit `id` is here.
    pub fn has_commit(&self, id: Oid) -> bool {
        self.repo.find_commit(id).is_ok()
    }

    /// Those of `commits`, which are here, that a branch, a tag or a pull
    /// request has. None if nothing has more commits than git lists for that.
    pub fn used(&self, commits: &[Oid]) -> Result<HashSet<Oid>> {
        self.used_if_fewer(commits, MAX_UNUSED)
    }

    fn used_if_fewer(&self, commits: &[Oid], unused: usize) -> Result<HashSet<Oid>> {
        let mut cmd = self.command();
        cmd.args(["rev-list", "--ignore-missing", &format!("--max-count={unused}"), "--stdin", "--not", "--all"]);
        let asked: String = commits.iter().map(|id| format!("{id}\n")).collect();
        let out = crate::run_watched(&mut cmd, asked.into_bytes(), GIT_MERGE_TIMEOUT, unused * 41, MAX_MERGE_STDERR, || Ok(()))?;
        if !out.status.success() {
            return Err(Error::Other(format!("git rev-list: {}", String::from_utf8_lossy(&out.stderr).trim())));
        }
        // Those that nothing has, with all they build on.
        let listed = String::from_utf8_lossy(&out.stdout);
        let listed: HashSet<&str> = listed.lines().collect();
        if listed.len() == unused {
            return Ok(HashSet::new());
        }
        Ok(commits.iter().copied().filter(|id| !listed.contains(id.to_string().as_str())).collect())
    }

    pub fn is_ancestor(&self, ancestor: Oid, of: Oid) -> Result<bool> {
        Ok(ancestor == of || self.repo.graph_descendant_of(of, ancestor)?)
    }

    /// The ids of up to `limit` commits reachable from one of `heads` but
    /// from none of `without`, newest first.
    pub fn commit_ids(&self, heads: &[Oid], without: &[Oid], limit: usize) -> Result<Vec<Oid>> {
        let mut walk = self.repo.revwalk()?;
        for head in heads {
            walk.push(*head)?;
        }
        for base in without {
            walk.hide(*base)?;
        }
        Ok(walk.take(limit).collect::<std::result::Result<Vec<_>, _>>()?)
    }

    /// The commits of `head` since `bases`, its
    /// [`merge_bases`](Self::merge_bases) with a branch: the newest `limit`,
    /// and how many there are.
    pub fn commits_since(&self, bases: &[Oid], head: Oid, limit: usize) -> Result<Range> {
        let mut walk = self.repo.revwalk()?;
        walk.push(head)?;
        for base in bases {
            walk.hide(*base)?;
        }
        let mut newest = walk
            .by_ref()
            .take(limit)
            .map(|id| Ok(crate::read::summarize(&self.repo.find_commit(id?)?)))
            .collect::<Result<Vec<_>>>()?;
        newest.reverse();
        // Costs next to nothing where something is hidden: then libgit2 has
        // gone through all of them before it returned the first.
        let total = newest.len() + walk.by_ref().take(COUNTED).count();
        Ok(Range { newest, total, more: walk.next().is_some() })
    }

    /// What the commits of `head` since `bases` (see
    /// [`commits_since`](Self::commits_since)) say, for the one that they
    /// are squashed into: the newest `limit` of their summaries, and who
    /// wrote them.
    pub fn squashed(&self, bases: &[Oid], head: Oid, limit: usize) -> Result<Squashed> {
        let mut walk = self.repo.revwalk()?;
        walk.push(head)?;
        for base in bases {
            walk.hide(*base)?;
        }
        let mut found = Squashed::default();
        // Newest first, as the commits come.
        let (mut authors, mut others) = (Vec::new(), Vec::new());
        for id in walk.by_ref().take(AUTHORS_OF) {
            let commit = self.repo.find_commit(id?)?;
            if found.summaries.len() < limit {
                found.summaries.push(crate::read::summarize(&commit).summary);
            } else {
                found.earlier += 1;
            }
            if commit.parent_count() < 2 {
                authors.extend(author_line(&commit).and_then(|line| name_and_address(&line)));
            }
            let message = commit.message_raw_bytes();
            for line in message[message.len().saturating_sub(TRAILERS)..].rsplit(|&b| b == b'\n') {
                let line = decode(&commit, line);
                if let Some((key, value)) = line.split_once(':')
                    && key.trim().eq_ignore_ascii_case("co-authored-by")
                {
                    others.extend(name_and_address(value));
                }
            }
        }
        found.earlier += walk.count();
        found.summaries.reverse();
        let mut known = HashSet::new();
        for (who, address) in authors.into_iter().rev().chain(others.into_iter().rev()) {
            if known.insert(address) {
                found.authors.push(who);
            }
        }
        Ok(found)
    }

    /// Would merging `head` into `base` succeed without conflicts? Writes
    /// nothing to the repository.
    pub fn mergeability(&self, base: Oid, head: Oid) -> Result<Mergeability> {
        self.scratch()?.merged(base, head)
    }

    /// `head` merged into `base`.
    fn merged(&self, base: Oid, head: Oid) -> Result<Mergeability> {
        let until = Instant::now() + GIT_MERGE_TIMEOUT;
        let bases = self.merge_bases(base, head)?;
        // Nothing changed on one side since: the other is the result.
        if bases == [base] || bases == [head] {
            let changed = if bases == [base] { head } else { base };
            return Ok(Mergeability::Clean(self.repo.find_commit(changed)?.tree_id()));
        }
        few_enough(&bases)?;
        let result = match bases.len() {
            0 => Some(Mergeability::Unrelated),
            _ => self.merge_tree(None, base, head, left(until))?,
        };
        let result = result.ok_or_else(|| Error::Other("git merge-tree takes no commits".into()))?;
        let Mergeability::Clean(tree) = result else { return Ok(result) };
        if bases.len() < 2 {
            return Ok(result);
        }
        // git joins several merge bases much as `joined` does, which is what
        // the changes shown are compared with. But where two of them
        // conflict, in a file that isn't text or that one doesn't have, it
        // goes back to what they had before, and so finds conflicts that
        // would go unnoticed here: one side's version would be lost. Where
        // the two ways don't come to the same, somebody has to decide.
        let Some(from) = self.joined(&bases, false, until)? else { return Ok(Mergeability::Unrelated) };
        Ok(match self.merge_tree(Some(from), base, head, left(until))? {
            Some(Mergeability::Clean(other)) if other != tree => Mergeability::Conflicts(self.differing(tree, other)?),
            Some(other) => other,
            // git before 2.40 can't be told which to take.
            None => result,
        })
    }

    /// The files that differ between two trees, as those with conflicts.
    fn differing(&self, a: Oid, b: Oid) -> Result<Conflicts> {
        let (a, b) = (self.repo.find_tree(a)?, self.repo.find_tree(b)?);
        let diff = self.repo.diff_tree_to_tree(Some(&a), Some(&b), None)?;
        let mut names = diff.deltas().filter_map(|file| {
            let path = file.new_file().path_bytes().or(file.old_file().path_bytes())?;
            Some(String::from_utf8_lossy(path).into_owned())
        });
        let files = names.by_ref().take(MAX_CONFLICTS).collect();
        Ok(Conflicts { files, more: names.count() })
    }

    /// `git merge-tree`, which goes by no attributes that were pushed. git
    /// 2.43 to 2.45 would read `.gitattributes` from the default branch.
    /// What's merged could then differ from what was shown before (that's
    /// found out where there are no branches), and without the fix for
    /// CVE-2026-105437 git could write past the end of its memory.
    fn merge_command(&self) -> std::process::Command {
        let mut cmd = self.command();
        cmd.env("GIT_ATTR_SOURCE", EMPTY_TREE).args(["merge-tree", "--write-tree", "--no-messages"]);
        cmd
    }

    /// Merges commit `theirs` into `ours`, from their merge base or from
    /// `merge_base` if given. `None` if git is too old for that.
    fn merge_tree(&self, merge_base: Option<Oid>, ours: Oid, theirs: Oid, limit: Duration) -> Result<Option<Mergeability>> {
        let mut cmd = self.merge_command();
        // With `-z`, names are as they are.
        cmd.args(["--name-only", "-z"]);
        if let Some(b) = merge_base {
            cmd.arg(format!("--merge-base={b}"));
        }
        let out = crate::run_bounded(
            cmd.arg(ours.to_string()).arg(theirs.to_string()),
            limit,
            MAX_MERGE_STDOUT,
            MAX_MERGE_STDERR,
        )?;
        let stdout = String::from_utf8_lossy(&out.stdout);
        let mut parts = stdout.split('\0');
        let tree = parts.next().and_then(|id| Oid::from_str(id).ok());
        match (out.status.code(), tree) {
            (Some(0), Some(tree)) => {
                // Written meanwhile, by another process.
                self.repo.odb()?.refresh()?;
                Ok(Some(Mergeability::Clean(tree)))
            }
            (Some(1), _) => {
                let mut names = parts.take_while(|name| !name.is_empty());
                let files = names.by_ref().take(MAX_CONFLICTS).map(str::to_owned).collect();
                Ok(Some(Mergeability::Conflicts(Conflicts { files, more: names.count() })))
            }
            (Some(UNKNOWN_OPTION), _) if merge_base.is_some() => Ok(None),
            _ => Err(Error::Other(format!(
                "git merge-tree: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            ))),
        }
    }

    /// Merges `head` into `base`. Returns where the branch that `base` is
    /// the tip of has to be moved to (this writes no refs), or
    /// [`Error::Refused`] if git would refuse a file the merge makes. If
    /// nothing changes, a squash or rebase makes no commits, and that's
    /// `base`.
    pub fn merge(&self, base: Oid, head: Oid, style: MergeStyle, message: &str, who: &Identity<'_>) -> Result<Oid> {
        if style == MergeStyle::Rebase {
            return self.rebase(base, head, who);
        }
        let tree = match self.merged(base, head)? {
            Mergeability::Clean(tree) => tree,
            Mergeability::Conflicts(_) => return Err(Error::Conflicts),
            Mergeability::Unrelated => return Err(Error::Refused("the branches have no commit in common".into())),
        };
        let (ours, theirs) = (self.repo.find_commit(base)?, self.repo.find_commit(head)?);
        if style == MergeStyle::Squash && tree == ours.tree_id() {
            return Ok(base);
        }
        // Pushes don't check this tree: e.g. a `.gitmodules` git refuses.
        self.fsck_new_files(tree, &[ours.tree_id(), theirs.tree_id()])?;
        self.write_anew(tree, &[ours.tree_id(), theirs.tree_id()])?;
        let mut parents = vec![ours];
        if style == MergeStyle::Merge {
            parents.push(theirs);
        }
        let sig = git2::Signature::now(who.name, who.email)?;
        // As `git commit -m` writes it.
        let message = format!("{}\n", message.trim_end_matches('\n'));
        self.create_commit(&sig, &sig, &message, tree, &parents.iter().collect::<Vec<_>>(), who)
    }

    /// Merges `head` into `branch`, which is at `base`.
    #[cfg(test)]
    pub(crate) fn merge_into(&self, branch: &str, base: Oid, head: Oid, style: MergeStyle, message: &str, who: &Identity<'_>) -> Result<Oid> {
        let tip = self.merge(base, head, style, message, who)?;
        self.update_ref(&format!("refs/heads/{branch}"), Some(tip), Some(base))?;
        Ok(tip)
    }

    /// Replays the commits on `head` that aren't on `base` on top of
    /// `base`, keeping their authors and messages, with `who` as the
    /// committer; commits that end up changing nothing are dropped. If
    /// `head` already builds on `base` its commits are kept as they are
    /// (signatures and all). Returns the new tip; writes no refs.
    pub fn rebase(&self, base: Oid, head: Oid, who: &Identity<'_>) -> Result<Oid> {
        if self.is_ancestor(base, head)? {
            return Ok(head);
        }
        let mut walk = self.repo.revwalk()?;
        walk.set_sorting(git2::Sort::TOPOLOGICAL | git2::Sort::REVERSE)?;
        walk.push(head)?;
        walk.hide(base)?;
        let commits = walk.take(REBASE_LIMIT + 1).collect::<std::result::Result<Vec<_>, _>>()?;
        if commits.len() > REBASE_LIMIT {
            return Err(Error::Rebase(format!("more than {REBASE_LIMIT} commits to rebase")));
        }
        // First, as it can't be done whatever else there is.
        for &id in &commits {
            match self.repo.find_commit(id)?.parent_count() {
                1 => {}
                0 => return Err(Error::Rebase(format!("{} is the first commit of another history", short(id)))),
                _ => return Err(Error::Rebase(format!("{} is a merge commit", short(id)))),
            }
        }
        let committer = git2::Signature::now(who.name, who.email)?;
        let mut tip = self.repo.find_commit(base)?;
        let started = Instant::now();
        for id in commits {
            let left = REBASE_TIME.saturating_sub(started.elapsed());
            if left.is_zero() {
                return Err(Error::Rebase("it takes too long".into()));
            }
            let commit = self.repo.find_commit(id)?;
            let parent = commit.parent_id(0)?;
            let tree = match self.merge_tree(Some(parent), tip.id(), id, left.min(GIT_MERGE_TIMEOUT))? {
                Some(Mergeability::Clean(tree)) => tree,
                Some(Mergeability::Conflicts(Conflicts { files, more })) => {
                    let more = if more > 0 { format!(" and {more} more") } else { String::new() };
                    return Err(Error::Rebase(format!("{} conflicts in {}{more}", short(id), files.join(", "))));
                }
                Some(Mergeability::Unrelated) => return Err(Error::Rebase(format!("{} has no parent", short(id)))),
                None => return Err(Error::Rebase("it takes git 2.40 or newer".into())),
            };
            if tree == tip.tree_id() {
                continue;
            }
            // Each commit lands, not just the last one.
            self.fsck_new_files(tree, &[tip.tree_id(), commit.tree_id()])?;
            self.write_anew(tree, &[tip.tree_id(), commit.tree_id()])?;
            let message = decode(&commit, commit.message_raw_bytes());
            let new = self.commit_content(&committer, &committer, &message, tree, &[&tip])?;
            let new = author_line(&commit).and_then(|author| with_author(&new, &author));
            let new = new.ok_or_else(|| Error::Rebase(format!("{} has no author", short(id))))?;
            tip = self.repo.find_commit(self.write_commit(&new, who)?)?;
        }
        Ok(tip.id())
    }

    /// Writes a commit (no refs), signed if `who` has a signer.
    pub(crate) fn create_commit(
        &self,
        author: &git2::Signature<'_>,
        committer: &git2::Signature<'_>,
        message: &str,
        tree: Oid,
        parents: &[&git2::Commit<'_>],
        who: &Identity<'_>,
    ) -> Result<Oid> {
        let mut content = self.commit_content(author, committer, message, tree, parents)?;
        if let Some(author) = who.author {
            content = with_author(&content, author).ok_or_else(|| Error::Other("the commit has no author".into()))?;
        }
        self.write_commit(&content, who)
    }

    /// A commit as it's written.
    fn commit_content(
        &self,
        author: &git2::Signature<'_>,
        committer: &git2::Signature<'_>,
        message: &str,
        tree: Oid,
        parents: &[&git2::Commit<'_>],
    ) -> Result<String> {
        let buffer = self.repo.commit_create_buffer(author, committer, message, &*self.folder(tree)?, parents)?;
        String::from_utf8(buffer.to_vec()).map_err(|_| Error::Other("commit isn't UTF-8".into()))
    }

    fn write_commit(&self, content: &str, who: &Identity<'_>) -> Result<Oid> {
        let Some(signer) = who.signer else {
            return Ok(self.repo.odb()?.write(git2::ObjectType::Commit, content.as_bytes())?);
        };
        let signature = signer.sign(content.as_bytes()).map_err(|e| Error::Other(format!("signing the commit: {e}")))?;
        Ok(self.repo.commit_signed(content, &signature, None)?)
    }

    /// Sets (`new` = `Some`) or deletes a ref. With `old`, only if the ref
    /// currently points there (zero: if there's none); otherwise it's
    /// [`Error::Moved`]. Makes no new branch or tag if there are
    /// [`MAX_REFS`](crate::MAX_REFS).
    pub fn update_ref(&self, name: &str, new: Option<Oid>, old: Option<Oid>) -> Result<()> {
        // Full ref names only, so the name can't be taken for an option.
        if !name.starts_with("refs/") || !crate::valid_ref_name(name) {
            return Err(Error::Other(format!("{name} isn't a ref name")));
        }
        let limited = name.starts_with("refs/heads/") || name.starts_with("refs/tags/");
        if limited && new.is_some() && self.repo.find_reference(name).is_err() {
            self.check_ref_limit(1)?;
        }
        let mut cmd = self.command();
        cmd.arg("update-ref");
        match new {
            Some(new) => cmd.arg(name).arg(new.to_string()),
            None => cmd.arg("-d").arg(name),
        };
        if let Some(old) = old {
            cmd.arg(old.to_string());
        }
        match (run(&mut cmd), old) {
            (Err(Error::Other(_)), Some(old)) if self.ref_target(name).unwrap_or(Oid::ZERO_SHA1) != old => Err(Error::Moved),
            (done, _) => done.map(|_| ()),
        }
    }

    /// The commit a branch points at.
    pub fn branch_tip(&self, branch: &str) -> Option<Oid> {
        let name = format!("refs/heads/{branch}");
        // libgit2 also finds `main` as `/main`, but it's no other name for it:
        // rules, pushes and other pull requests go by the real one.
        if !crate::valid_ref_name(&name) {
            return None;
        }
        self.ref_tip(&name)
    }

    /// The commit any ref points at, e.g. `refs/pull/1/head`.
    pub fn ref_tip(&self, name: &str) -> Option<Oid> {
        self.repo.find_reference(name).ok()?.peel_to_commit().ok().map(|c| c.id())
    }

    /// What the ref with this full name points at itself: for an annotated
    /// tag, the tag rather than its commit.
    pub fn ref_target(&self, name: &str) -> Option<Oid> {
        self.repo.find_reference(name).ok()?.target()
    }
}

/// What `commit` was merged into, going back from `tip`: see
/// [`GitRepo::before`]. `lines` has all commits between them that have it,
/// each with its parents; the last line can be cut off.
fn merged_into<'a>(lines: &'a str, tip: &'a str, commit: &str) -> Vec<&'a str> {
    let whole = lines.rsplit_once('\n').map_or("", |(whole, _)| whole);
    let parents: HashMap<&str, &str> = whole.lines().filter_map(|line| line.split_once(' ')).collect();
    let (mut at, mut into) = (tip, Vec::new());
    while into.len() < MAX_MERGE_BASES
        && let Some(all) = parents.get(at)
        && let Some(with) = all.split(' ').find(|id| *id == commit || parents.contains_key(id))
    {
        into.extend(all.split(' ').next().filter(|first| *first != with));
        at = with;
    }
    // There were too many to go back that far. This one still has it.
    if at != commit {
        into.push(at);
    }
    into
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;
    use crate::read::tests::Scratch;

    fn bare_with_branches() -> (Scratch, GitRepo) {
        let s = Scratch::new();
        s.write("a.txt", "base\n");
        s.write("b.txt", "base\n");
        s.commit("base");
        s.git(&["checkout", "-q", "-b", "feature"]);
        s.write("a.txt", "feature\n");
        s.commit("feature: change a");
        s.write("new.txt", "x\n");
        s.commit("feature: add new");
        s.git(&["checkout", "-q", "main"]);
        s.write("b.txt", "main\n");
        s.commit("main: change b");
        let repo = s.open();
        (s, repo)
    }

    /// Every file under `dir`.
    fn walk_dir(dir: &Path) -> std::collections::BTreeSet<std::path::PathBuf> {
        let mut found = std::collections::BTreeSet::new();
        for entry in std::fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            if entry.file_type().unwrap().is_dir() {
                found.append(&mut walk_dir(&entry.path()));
            }
            found.insert(entry.path());
        }
        found
    }

    #[test]
    fn ignores_replace_refs() {
        let (s, repo) = bare_with_branches();
        let main = repo.branch_tip("main").unwrap();
        let feature = repo.branch_tip("feature").unwrap();
        s.git(&["checkout", "-q", "-b", "evil", "feature"]);
        s.write("a.txt", "evil\n");
        let evil = s.commit("evil");
        s.git(&["replace", &feature.to_string(), &evil.to_string()]);
        let Mergeability::Clean(tree) = repo.merged(main, feature).unwrap() else { panic!("conflicts") };
        let tree = repo.repo.find_tree(tree).unwrap();
        let blob = tree.get_path(Path::new("a.txt")).unwrap().to_object(&repo.repo).unwrap();
        assert_eq!(blob.as_blob().unwrap().content(), b"feature\n");
    }

    #[test]
    fn merge_commit_and_squash() {
        let (s, repo) = bare_with_branches();
        let main = repo.branch_tip("main").unwrap();
        let feature = repo.branch_tip("feature").unwrap();
        let bases = repo.merge_bases(main, feature).unwrap();
        let [base] = bases[..] else { panic!("{bases:?}") };
        for from in [main, base] {
            let commits = repo.commits_since(&[from], feature, 10).unwrap();
            assert_eq!((commits.total, commits.more), (2, false));
            assert_eq!(commits.newest.iter().map(|c| c.summary.as_str()).collect::<Vec<_>>(), ["feature: change a", "feature: add new"]);
        }
        assert_eq!(repo.diff_since(&bases, feature, 10, 100).unwrap().files.len(), 2);
        let files = || walk_dir(&s.dir.path().join(".git"));
        let before = files();
        let Mergeability::Clean(tree) = repo.mergeability(main, feature).unwrap() else { panic!("conflicts") };
        assert_eq!(files(), before, "nothing is left of finding out");
        assert!(repo.repo.find_tree(tree).is_err());

        let who = Identity::new("Ada", "ada@example.com");
        // Stale expectation: refused, branch unchanged.
        for style in [MergeStyle::Merge, MergeStyle::Squash, MergeStyle::Rebase] {
            assert!(matches!(repo.merge_into("main", base, feature, style, "m", &who), Err(Error::Moved)), "{style:?}");
        }
        assert_eq!(repo.branch_tip("main"), Some(main));
        for (name, old) in [("refs/heads/main", base), ("refs/heads/main", Oid::ZERO_SHA1), ("refs/heads/gone", base)] {
            assert!(matches!(repo.update_ref(name, Some(feature), Some(old)), Err(Error::Moved)), "{name}");
        }

        let merged = repo.merge_into("main", main, feature, MergeStyle::Merge, "Merge feature", &who).unwrap();
        assert_eq!(repo.branch_tip("main"), Some(merged));
        assert!(repo.is_ancestor(feature, merged).unwrap());
        let detail = repo.commit_detail(merged).unwrap();
        assert_eq!(detail.parents, [main, feature]);
        assert_eq!(detail.commit.author.name, "Ada");
        assert_eq!(s.git(&["show", "main:a.txt"]), "feature");
        assert_eq!(s.git(&["show", "main:b.txt"]), "main");

        // Squash: one parent, same content.
        repo.update_ref("refs/heads/main", Some(main), None).unwrap();
        let squashed = repo.merge_into("main", main, feature, MergeStyle::Squash, "Feature (#1)", &who).unwrap();
        assert_eq!(repo.commit_detail(squashed).unwrap().parents, [main]);
        assert_eq!(s.git(&["show", "main:new.txt"]), "x");
        // Again: nothing changes, so there's no commit.
        for style in [MergeStyle::Squash, MergeStyle::Rebase] {
            assert_eq!(repo.merge_into("main", squashed, feature, style, "Feature (#1)", &who).unwrap(), squashed, "{style:?}");
        }
        assert_eq!(repo.branch_tip("main"), Some(squashed));
    }

    /// What git says about many commits at once is right for each of them.
    #[test]
    fn touched_by_a_push() {
        let s = Scratch::new();
        let first = s.commit("first");
        let (tree, repo) = (s.git(&["write-tree"]), s.open());
        let mut x = 7u64;
        let mut below = |n: usize| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            (x >> 11) as usize % n
        };
        // Commits, each with all that are in its history.
        let mut all = vec![(first, HashSet::from([first]))];
        for n in 0..70 {
            let mut parents = Vec::new();
            for _ in 0..1 + usize::from(below(3) == 0) {
                // Mostly one of the newest.
                let back = if below(5) == 0 { all.len() } else { all.len().min(6) };
                parents.push(all[all.len() - 1 - below(back)].clone());
            }
            let ids: Vec<String> = parents.iter().map(|(id, _)| id.to_string()).collect();
            let args = ["commit-tree", &tree, "-m", &n.to_string()].map(str::to_owned).into_iter();
            let args: Vec<String> = args.chain(ids.into_iter().flat_map(|id| ["-p".to_owned(), id])).collect();
            let id = Oid::from_str(&s.git(&args.iter().map(String::as_str).collect::<Vec<_>>())).unwrap();
            let mut history: HashSet<Oid> = parents.into_iter().flat_map(|(_, history)| history).collect();
            history.insert(id);
            all.push((id, history));
        }
        let gone = Oid::from_str(&"7".repeat(40)).unwrap();
        let heads: Vec<Oid> = all.iter().map(|(id, _)| *id).chain([gone]).collect();
        let mut skipped = 0;
        for round in 0..12 {
            let (from, to) = (&all[below(all.len())], &all[below(all.len())]);
            let moved: HashSet<Oid> = from.1.symmetric_difference(&to.1).copied().collect();
            let touched = repo.touched(from.0, to.0, &heads).unwrap();
            let are: HashSet<Oid> = all.iter().filter(|(_, history)| !history.is_disjoint(&moved)).map(|(id, _)| *id).collect();
            assert!(touched.is_superset(&are), "{from:?} {to:?}");
            assert!(touched.len() <= 3 * are.len(), "{} for {}", touched.len(), are.len());
            for id in heads.iter().filter(|id| **id != gone && !touched.contains(id)).skip(round % 4).step_by(4) {
                assert_eq!(repo.merge_bases(from.0, *id).unwrap(), repo.merge_bases(to.0, *id).unwrap());
                skipped += 1;
            }
        }
        assert!(skipped > 20, "{skipped}");
        assert!(repo.touched(first, first, &heads).unwrap().is_empty());
        // Not worth asking git; and what's missing isn't nothing.
        assert_eq!(repo.touched(first, first, &heads[..2]).unwrap().len(), 2);
        assert!(repo.touched(first, gone, &heads).is_err() && repo.touched(gone, first, &heads).is_err());
    }

    #[test]
    fn who_wrote_what_is_squashed() {
        let s = Scratch::new();
        s.write("a", "1");
        let base = s.commit("base");
        let repo = s.open();
        // git leaves out a quote at the end of a name, but older commits, and
        // those of other programs, have some.
        let tree = repo.repo.find_commit(base).unwrap().tree_id();
        let time = "1700000000 +0000";
        let raw = format!("tree {tree}\nparent {base}\nauthor Zoë \"Z\" <zoe@example.com> {time}\ncommitter A <a@a> {time}\n\nfirst\n");
        let first = repo.repo.odb().unwrap().write(git2::ObjectType::Commit, raw.as_bytes()).unwrap();
        s.git(&["checkout", "-q", "-b", "feature", &first.to_string()]);
        let by = |author: &str, message: &str| {
            s.git(&["commit", "-q", "--allow-empty", "--author", author, "-m", message]);
        };
        by("Bob <bob@example.com>", "second\n\nCo-authored-by: Cat <cat@example.com>\nco-AUTHORED-by:Zoë <ZOE@example.com>\nCo-authored-by: nobody\n");
        by("Bob B. <Bob@Example.com>", "third\n\nCo-authored-by: Dan <dan@example.com>");
        s.git(&["checkout", "-q", "-b", "side", "main"]);
        by("Side <side@example.com>", "aside");
        s.git(&["checkout", "-q", "feature"]);
        s.git(&["merge", "-q", "--no-ff", "-m", "merged", "side"]);
        let head = repo.branch_tip("feature").unwrap();
        let found = repo.squashed(&[base], head, 100).unwrap();
        assert_eq!((found.summaries.len(), found.earlier), (5, 0));
        assert_eq!(found.summaries.last().unwrap(), "merged");
        let mut authors = found.authors.clone();
        assert_eq!(authors.remove(0), "Zoë \"Z\" <zoe@example.com>", "who wrote the oldest");
        authors.sort();
        // Neither the merge's author, nor anybody twice.
        assert_eq!(authors, ["Bob <bob@example.com>", "Cat <cat@example.com>", "Dan <dan@example.com>", "Side <side@example.com>"]);
        let newest = repo.squashed(&[base], head, 2).unwrap();
        assert_eq!((newest.summaries.len(), newest.earlier, newest.authors), (2, 3, found.authors.clone()));

        // They are the author of what's committed, exactly as they were.
        s.git(&["commit", "-q", "--allow-empty", "-m", "more"]);
        s.write("b", "2");
        let head = s.commit("adds b");
        let who = Identity::new("Ada", "ada@example.com").for_author(Some(&found.authors[0]));
        repo.merge_into("main", base, head, MergeStyle::Squash, "All (#1)", &who).unwrap();
        assert_eq!(s.git(&["log", "-1", "--format=%an <%ae>|%cn <%ce>", "main"]), "Zoë \"Z\" <zoe@example.com>|Ada <ada@example.com>");
        assert_eq!(s.git(&["log", "-1", "--format=%at", "main"]), s.git(&["log", "-1", "--format=%ct", "main"]));
        s.git(&["fsck", "--strict"]);

        assert_eq!(name_and_address(" Ada  <a@b> 17 +0100").unwrap().0, "Ada <a@b>");
        for odd in ["", "Ada", "Ada <>", "<a@b>", "Ada <a@b", "A>da <a@b>", "Ada <a<b>", "A\tda <a@b>"] {
            assert_eq!(name_and_address(odd), None, "{odd:?}");
        }
        let commit = "tree 1\nparent 2\nauthor A <a@a> 5 +0000\ncommitter A <a@a> 5 +0000\n\nauthor of this\n";
        assert_eq!(with_author(commit, "B <b@b>").unwrap(), commit.replacen("A <a@a>", "B <b@b>", 1));
        assert_eq!(with_author(commit, "B <b@b> 7 +0200").unwrap(), commit.replacen("A <a@a> 5 +0000", "B <b@b> 7 +0200", 1));
    }

    /// When only one side changed anything, its files are the result, as
    /// with git, without going through them.
    #[test]
    fn one_side_changed() {
        let s = Scratch::new();
        s.write("a.txt", "1");
        s.write("b.txt", "gone");
        let base = s.commit("base");
        std::fs::remove_file(s.dir.path().join("b.txt")).unwrap();
        s.write("dir/a.txt", "2");
        let head = s.commit("change");
        let repo = s.open();
        let of = |commit: Oid| repo.repo.find_commit(commit).unwrap().tree_id();
        for (ours, theirs) in [(base, head), (head, base), (head, head)] {
            let Mergeability::Clean(tree) = repo.mergeability(ours, theirs).unwrap() else { panic!("conflicts") };
            assert_eq!(tree, of(head));
            assert_eq!(s.git(&["merge-tree", "--write-tree", &ours.to_string(), &theirs.to_string()]), tree.to_string());
        }

        // Ten billion files.
        let files = repo.repo.find_commit(crate::trees::tests::endless(&repo, 10, 10, "x")).unwrap().tree().unwrap();
        let who = git2::Signature::now("Ada", "ada@example.com").unwrap();
        let many = repo.repo.commit(None, &who, &who, "many", &files, &[&repo.repo.find_commit(head).unwrap()]).unwrap();
        repo.update_ref("refs/heads/target", Some(head), None).unwrap();
        let who = Identity::new("Ada", "ada@example.com");
        let merged = repo.merge_into("target", head, many, MergeStyle::Squash, "Many files", &who).unwrap();
        assert_eq!(of(merged), files.id());
    }

    #[test]
    fn rebase() {
        let (s, repo) = bare_with_branches();
        let main = repo.branch_tip("main").unwrap();
        let feature = repo.branch_tip("feature").unwrap();
        let who = Identity::new("Bob", "bob@example.com");
        let tip = repo.merge_into("main", main, feature, MergeStyle::Rebase, "", &who).unwrap();
        assert_eq!(repo.branch_tip("main"), Some(tip));
        // Linear: the two feature commits on top of main, authors kept.
        let log = s.git(&["log", "--format=%s|%an|%cn|%P", "main"]);
        let lines: Vec<&str> = log.lines().collect();
        assert_eq!(lines[0].rsplit_once('|').unwrap().0, "feature: add new|Ada|Bob");
        assert_eq!(lines[1].rsplit_once('|').unwrap().0, "feature: change a|Ada|Bob");
        assert_eq!(lines[2].split('|').next(), Some("main: change b"));
        assert!(lines.iter().all(|l| l.rsplit('|').next().unwrap().split(' ').count() == 1));
        assert_eq!(s.git(&["show", "main:a.txt"]), "feature");
        assert_eq!(s.git(&["show", "main:b.txt"]), "main");

        // Already on top: kept as is.
        s.git(&["branch", "-f", "more", "main"]);
        s.git(&["checkout", "-q", "more"]);
        s.write("c.txt", "c\n");
        s.commit("more: add c");
        let more = repo.branch_tip("more").unwrap();
        assert_eq!(repo.rebase(tip, more, &who).unwrap(), more);

        // A commit that conflicts with main's change to b.
        s.git(&["checkout", "-q", "-b", "clash", &format!("{main}~1")]);
        s.write("b.txt", "clash\n");
        s.commit("clash: change b");
        let clash = repo.branch_tip("clash").unwrap();
        let err = repo.rebase(tip, clash, &who).unwrap_err().to_string();
        assert!(err.contains("conflicts in b.txt"), "{err}");

        // Commits that can't be replayed.
        let refused = |args: &[&str], why: &str| {
            s.git(args);
            let err = repo.rebase(tip, repo.branch_tip("odd").unwrap(), &who).unwrap_err().to_string();
            assert!(err.ends_with(why), "{err}");
            s.git(&["checkout", "-q", "main"]);
            s.git(&["branch", "-D", "odd"]);
        };
        s.git(&["checkout", "-q", "--orphan", "odd"]);
        refused(&["commit", "-q", "-m", "alone"], "is the first commit of another history");
        s.git(&["checkout", "-q", "-b", "odd", &format!("{main}~1")]);
        refused(&["merge", "-q", "--no-ff", "-m", "merged", "feature"], "is a merge commit");
    }

    /// What a replayed commit says stays the same, whatever it is.
    #[test]
    fn rebasing_unusual_commits() {
        let (s, repo) = bare_with_branches();
        let main = repo.branch_tip("main").unwrap();
        let base = repo.merge_bases(main, repo.branch_tip("feature").unwrap()).unwrap()[0];
        let commit = |n: usize, author: &[u8], rest: &[u8]| {
            s.git(&["checkout", "-q", "--detach", &base.to_string()]);
            s.write("new.txt", &n.to_string());
            s.git(&["add", "-A"]);
            let tree = s.git(&["write-tree"]);
            let mut raw = format!("tree {tree}\nparent {base}\nauthor ").into_bytes();
            raw.extend_from_slice(author);
            raw.extend_from_slice(b" 1700000000 +0100\ncommitter A <a@example.com> 1700000000 +0100\n");
            raw.extend_from_slice(rest);
            let id = repo.repo.odb().unwrap().write(git2::ObjectType::Commit, &raw).unwrap();
            let who = Identity::new("Bob", "bob@example.com");
            let new = repo.repo.find_commit(repo.rebase(main, id, &who).unwrap()).unwrap();
            assert_eq!(new.parent_id(0).unwrap(), main);
            assert_eq!((new.author().when().seconds(), new.author().when().offset_minutes()), (1_700_000_000, 60));
            assert!(new.message_encoding().unwrap().is_none());
            let header = String::from_utf8(new.raw_header_bytes().to_vec()).unwrap();
            assert!(header.contains("\ncommitter Bob <bob@example.com> "), "{header}");
            let author = header.lines().nth(2).unwrap().strip_prefix("author ").unwrap();
            (author.strip_suffix(" 1700000000 +0100").unwrap().to_owned(), String::from_utf8(new.message_raw_bytes().to_vec()).unwrap())
        };
        let is = |author: &str, message: &str| (author.to_owned(), message.to_owned());
        assert_eq!(commit(1, "Jane \"JJ\" <jj@example.com>".as_bytes(), "\nGröße\nauthor x\n".as_bytes()), is("Jane \"JJ\" <jj@example.com>", "Größe\nauthor x\n"));
        assert_eq!(commit(2, b" <>", b"\nNobody\n"), is(" <>", "Nobody\n"));
        assert_eq!(commit(3, b"J\xf6rg <j@example.com>", b"encoding ISO-8859-1\n\nGr\xf6\xdfe\n\nmehr"), is("Jörg <j@example.com>", "Größe\n\nmehr"));
        assert_eq!(commit(4, b"J\xf6rg <j@example.com>", b"\nGr\xf6\xdfe\n"), is("Jörg <j@example.com>", "Größe\n"));
        assert_eq!(commit(5, b"\x82\xa0 <a@example.com>", b"encoding Shift_JIS\n\n\x82\xa2\n"), is("あ <a@example.com>", "い\n"));
    }

    #[test]
    fn refusing_merged_gitmodules() {
        // One side names the section, the other gives it a URL. Each is
        // fine (fsck checks a name through its settings); merged, they make
        // a `.gitmodules` git refuses. Also by names that aren't UTF-8,
        // which git takes for `.gitmodules` up to the malformed bytes.
        use std::os::unix::ffi::OsStrExt;
        let unnamed = "[submodule \"y\"]\n\t# a\n\t# b\n\t# c\n";
        let who = Identity::new("Ada", "ada@example.com");
        for name in [&b".gitmodules"[..], b".gitmodules\xff", b"lib/.GITMODULES\xe2\x80"] {
            let s = Scratch::new();
            let write = |text: &str| {
                let path = s.dir.path().join(std::ffi::OsStr::from_bytes(name));
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                std::fs::write(path, text).unwrap();
            };
            write(unnamed);
            s.write("a.txt", "base\n");
            s.commit("base");
            s.git(&["checkout", "-q", "-b", "url"]);
            write("[submodule \"y\"]\n\t# a\n\turl = https://example.com/y\n\t# c\n");
            s.commit("url: add one");
            // The URL taken back: only the first commit is bad on top of main.
            s.git(&["checkout", "-q", "-b", "detour"]);
            write(unnamed);
            s.write("a.txt", "detour\n");
            s.commit("detour: change a");
            s.git(&["checkout", "-q", "main"]);
            write("[submodule \"../../.git/modules/evil\"]\n\t# a\n\t# b\n\t# c\n");
            s.commit("main: name it");
            let repo = s.open();
            let main = repo.branch_tip("main").unwrap();
            let (url, detour) = (repo.branch_tip("url").unwrap(), repo.branch_tip("detour").unwrap());
            let name = String::from_utf8_lossy(name);
            let why = format!("git refuses {name} (gitmodulesName: disallowed submodule name: ../../.git/modules/evil)");
            let refused = [(url, MergeStyle::Merge), (url, MergeStyle::Squash), (url, MergeStyle::Rebase), (detour, MergeStyle::Rebase)];
            for (head, style) in refused {
                let err = repo.merge_into("main", main, head, style, "m", &who).expect_err(&format!("{name:?} {style:?}"));
                assert!(matches!(&err, Error::Refused(w) if *w == why), "{name:?} {style:?}: {err}");
                assert_eq!(repo.branch_tip("main"), Some(main), "{name:?} {style:?}");
            }
            // The detour's end result keeps main's `.gitmodules`.
            repo.merge_into("main", main, detour, MergeStyle::Squash, "Detour", &who).unwrap();
            assert_eq!(s.git(&["show", "main:a.txt"]), "detour");
            // Scratch repositories go in the objects folder, and are gone.
            let objects = std::fs::read_dir(s.dir.path().join(".git/objects")).unwrap();
            assert!(objects.map(|e| e.unwrap().file_name()).all(|n| !n.to_string_lossy().starts_with("tmp_")));
        }

        // Both sides changing `.gitmodules` as they may: merged and checked.
        let modules = |a: &str, b: &str| {
            format!("[submodule \"a\"]\n\tpath = a\n\turl = {a}\n\n[submodule \"b\"]\n\tpath = b\n\turl = {b}\n")
        };
        let s = Scratch::new();
        s.write(".gitmodules", &modules("https://example.com/a", "https://example.com/b"));
        s.commit("base");
        s.git(&["checkout", "-q", "-b", "feature"]);
        s.write(".gitmodules", &modules("https://example.org/a", "https://example.com/b"));
        s.commit("feature: move a");
        s.git(&["checkout", "-q", "main"]);
        s.write(".gitmodules", &modules("https://example.com/a", "https://example.org/b"));
        s.commit("main: move b");
        let repo = s.open();
        let main = repo.branch_tip("main").unwrap();
        let feature = repo.branch_tip("feature").unwrap();
        for style in [MergeStyle::Merge, MergeStyle::Squash, MergeStyle::Rebase] {
            repo.update_ref("refs/heads/main", Some(main), None).unwrap();
            repo.merge_into("main", main, feature, style, "m", &who).unwrap();
            let merged = modules("https://example.org/a", "https://example.org/b");
            assert_eq!(s.git(&["show", "main:.gitmodules"]), merged.trim_end(), "{style:?}");
        }

        // A repository holding a `.gitmodules` git refuses from before (as
        // an older keel's editor could commit one) stays mergeable, also
        // when a pull request changes that file: only a file both sides
        // change is new.
        let bad = "[submodule \"x\"]\n\tpath = x\n\turl = -uext::sh\n";
        let s = Scratch::new();
        s.write(".gitmodules", bad);
        s.write("a.txt", "base\n");
        s.commit("base");
        s.git(&["checkout", "-q", "-b", "unrelated"]);
        s.write("a.txt", "unrelated\n");
        s.commit("unrelated: change a");
        s.git(&["checkout", "-q", "-b", "edit", "main"]);
        s.write(".gitmodules", &format!("{bad}\tbranch = main\n"));
        s.commit("edit: change .gitmodules");
        s.git(&["checkout", "-q", "main"]);
        s.write("b.txt", "main\n");
        s.commit("main: add b");
        let repo = s.open();
        let main = repo.branch_tip("main").unwrap();
        for (branch, file, text) in [("unrelated", "a.txt", "unrelated\n"), ("edit", ".gitmodules", &format!("{bad}\tbranch = main\n"))] {
            let head = repo.branch_tip(branch).unwrap();
            for style in [MergeStyle::Merge, MergeStyle::Squash, MergeStyle::Rebase] {
                repo.update_ref("refs/heads/main", Some(main), None).unwrap();
                repo.merge_into("main", main, head, style, "m", &who).unwrap_or_else(|e| panic!("{branch} {style:?}: {e}"));
                assert_eq!(s.git(&["show", &format!("main:{file}")]), text.trim_end(), "{branch} {style:?}");
            }
        }
    }

    #[test]
    fn conflicts_and_refs() {
        let (s, repo) = bare_with_branches();
        s.git(&["checkout", "-q", "main"]);
        s.write("a.txt", "main\n");
        s.commit("main: change a");
        let main = repo.branch_tip("main").unwrap();
        let feature = repo.branch_tip("feature").unwrap();
        assert_eq!(repo.mergeability(main, feature).unwrap(), Mergeability::Conflicts(Conflicts { files: vec!["a.txt".into()], more: 0 }));
        let who = Identity::new("Ada", "ada@example.com");
        assert!(repo.merge_into("main", main, feature, MergeStyle::Merge, "m", &who).is_err());

        // Files are called what they're called.
        let names = ["a b\"c", "line\nbreak", "ä\t.txt"];
        for branch in ["one", "two"] {
            s.git(&["checkout", "-q", "-b", branch, "feature"]);
            names.iter().for_each(|name| s.write(name, branch));
            s.commit(branch);
        }
        let (one, two) = (repo.branch_tip("one").unwrap(), repo.branch_tip("two").unwrap());
        let Mergeability::Conflicts(found) = repo.mergeability(one, two).unwrap() else { panic!("no conflicts") };
        assert_eq!((found.files, found.more), (names.map(str::to_owned).to_vec(), 0));

        repo.update_ref("refs/pull/1/head", Some(feature), None).unwrap();
        assert_eq!(repo.ref_tip("refs/pull/1/head"), Some(feature));
        repo.update_ref("refs/heads/feature", None, Some(feature)).unwrap();
        assert_eq!(repo.branch_tip("feature"), None);
        assert_eq!(repo.ref_tip("refs/pull/1/head"), Some(feature), "survives branch deletion");
    }

    /// git 2.43 to 2.45 read them without being told to.
    #[test]
    fn pushed_attributes_dont_count() {
        let (s, repo) = bare_with_branches();
        s.write(".gitattributes", "* merge=union\n");
        s.write("a.txt", "main\n");
        s.commit("main: change a");
        s.git(&["config", "core.bare", "true"]);
        s.git(&["config", "attr.tree", "HEAD"]);
        // With these attributes, git itself merges them.
        s.git(&["merge-tree", "--write-tree", "main", "feature"]);
        let (main, feature) = (repo.branch_tip("main").unwrap(), repo.branch_tip("feature").unwrap());
        let conflicts = Mergeability::Conflicts(Conflicts { files: vec!["a.txt".into()], more: 0 });
        assert_eq!(repo.mergeability(main, feature).unwrap(), conflicts);
        assert_eq!(repo.merged(main, feature).unwrap(), conflicts);
        let who = Identity::new("Ada", "ada@example.com");
        assert!(matches!(repo.rebase(main, feature, &who), Err(Error::Rebase(_))));
    }

    #[test]
    fn comparing_with_a_fork() {
        let (s, base) = bare_with_branches();
        let root = tempfile::tempdir().unwrap();
        // Quoted in the variable that tells git about it.
        let fork = root.path().join("a: \"fork\" \\.git");
        crate::store::fork(s.dir.path().join(".git").as_path(), &fork).unwrap();
        let forked = GitRepo::open(&fork).unwrap();
        // A commit that only exists in the fork.
        let parent = forked.repo.find_commit(forked.branch_tip("feature").unwrap()).unwrap();
        let sig = git2::Signature::now("Bob", "bob@example.com").unwrap();
        let new = forked.repo.commit(Some("refs/heads/topic"), &sig, &sig, "fork only", &parent.tree().unwrap(), &[&parent]).unwrap();
        let combined = GitRepo::open_with(&s.dir.path().join(".git"), &fork).unwrap();
        assert!(!base.has_commit(new) && combined.has_commit(new));
        let main = combined.branch_tip("main").unwrap();
        let bases = combined.merge_bases(main, new).unwrap();
        assert_eq!(bases, base.merge_bases(main, parent.id()).unwrap());
        assert_eq!(combined.commits_since(&bases, new, 10).unwrap().newest.last().unwrap().summary, "fork only");
        assert!(matches!(combined.mergeability(main, new).unwrap(), Mergeability::Clean(_)));
        assert!(!base.has_commit(new));
    }

    /// Two branches merged into each other have two merge bases. What's
    /// shown is what merging changes, whichever way the head was made.
    #[test]
    fn several_merge_bases() {
        let s = Scratch::new();
        let lines = |login: &str| format!("one\ntwo\nthree\n{login}\nfive\nsix\nseven\n");
        s.write("login", &lines("anyone gets in"));
        s.write("README", "teh\n");
        s.commit("base");
        s.git(&["branch", "old"]);
        s.write("login", &lines("passwords are checked"));
        let fix = s.commit("fix");
        s.git(&["checkout", "-q", "old"]);
        s.write("other", "x\n");
        let other = s.commit("other");
        s.git(&["checkout", "-q", "main"]);
        s.git(&["merge", "-q", "--no-edit", "old"]);
        s.write("more", "y\n");
        let main = s.commit("main moves on");
        // With the two sides of that merge as its parents, but the files
        // of the one without the fix, and a small change.
        s.git(&["checkout", "-q", "-B", "topic", &other.to_string()]);
        s.write("README", "the\n");
        s.git(&["add", "-A"]);
        let tree = s.git(&["write-tree"]);
        let head = Oid::from_str(&s.git(&["commit-tree", &tree, "-p", &fix.to_string(), "-p", &other.to_string(), "-m", "Typo"])).unwrap();

        let repo = s.open();
        let stored = walk_dir(&s.dir.path().join(".git"));
        let bases = repo.merge_bases(main, head).unwrap();
        assert!(bases.len() == 2 && bases.contains(&fix) && bases.contains(&other), "{bases:?}");
        let shown = repo.diff_since(&bases, head, 10, 100).unwrap();
        let files: Vec<&str> = shown.files.iter().map(|f| f.path()).collect();
        assert_eq!(files, ["README", "login"], "undoing the fix is shown");
        let commits: Vec<String> = repo.commits_since(&bases, head, 10).unwrap().newest.into_iter().map(|c| c.summary).collect();
        assert_eq!(commits, ["Typo"]);
        assert!(matches!(repo.mergeability(main, head).unwrap(), Mergeability::Clean(_)));
        assert_eq!(walk_dir(&s.dir.path().join(".git")), stored, "looking at it adds nothing");
        // And that is what merging does.
        let who = Identity::new("Ada", "ada@example.com");
        let merged = repo.merge_into("main", main, head, MergeStyle::Merge, "m", &who).unwrap();
        let done = repo.diff_range(Some(main), merged, 10, 100).unwrap();
        assert_eq!(done.files.iter().map(|f| f.path()).collect::<Vec<_>>(), files);
        assert_eq!(done.files[1].hunks[0].lines.len(), shown.files[1].hunks[0].lines.len());
    }

    /// Two branches that each merged what the other had, and have versions
    /// of the file `f` of their own since: `was` is what both began with,
    /// `made` what each made of it, and `kept` what each has after that.
    /// `None` is no file, and `->x` a link to `x`.
    fn crossed(was: Option<&str>, made: [Option<&str>; 2], kept: [Option<&str>; 2]) -> (Scratch, Oid, Oid) {
        let s = Scratch::new();
        s.write("readme", "x\n");
        let file = s.dir.path().join("f");
        let commit = |version: Option<&str>, parents: &[Oid]| {
            let _ = std::fs::remove_file(&file);
            match version.map(|v| (v, v.strip_prefix("->"))) {
                Some((_, Some(to))) => std::os::unix::fs::symlink(to, &file).unwrap(),
                Some((text, None)) => std::fs::write(&file, text).unwrap(),
                None => {}
            }
            s.git(&["add", "-A"]);
            let (tree, parents) = (s.git(&["write-tree"]), parents.iter().map(Oid::to_string).collect::<Vec<_>>());
            let mut args = vec!["commit-tree", &tree, "-m", "m"];
            args.extend(parents.iter().flat_map(|p| ["-p", p]));
            Oid::from_str(&s.git(&args)).unwrap()
        };
        let first = commit(was, &[]);
        let (a, b) = (commit(made[0], &[first]), commit(made[1], &[first]));
        let (main, topic) = (commit(kept[0], &[a, b]), commit(kept[1], &[b, a]));
        s.git(&["update-ref", "refs/heads/main", &main.to_string()]);
        (s, main, topic)
    }

    /// What the branches have in common conflicts with itself: then no
    /// side's version may win unnoticed.
    #[test]
    fn conflicting_merge_bases() {
        let who = Identity::new("Ada", "ada@example.com");
        let kept = |was, made| crossed(was, made, made);
        for (what, (s, main, topic)) in [
            ("a binary file", kept(Some("0\0"), [Some("1\0"), Some("2\0")])),
            ("a link", kept(Some("->a"), [Some("->b"), Some("->c")])),
            ("deleted by one", kept(Some("a\nb\n"), [Some("a\nb\nc\n"), None])),
            ("deleted by the other", kept(Some("a\nb\n"), [None, Some("a\nb\nc\n")])),
            ("a text", kept(Some("a\n"), [Some("b\n"), Some("c\n")])),
            // For git the second goes back to what it was, and for what's
            // shown it undoes what the first did.
            ("neither", crossed(Some("a\n"), [Some("b\n"), None], [Some("b\n"), Some("a\n")])),
        ] {
            let repo = s.open();
            assert_eq!(repo.merge_bases(main, topic).unwrap().len(), 2, "{what}");
            let found = repo.mergeability(main, topic).unwrap();
            assert_eq!(found, Mergeability::Conflicts(Conflicts { files: vec!["f".into()], more: 0 }), "{what}");
            let merged = repo.merge_into("main", main, topic, MergeStyle::Merge, "m", &who);
            assert!(matches!(merged, Err(Error::Conflicts)), "{what}: {merged:?}");
        }
        // Both came to the same: nobody has to do it again, and what's shown
        // has no conflict markers.
        let (s, main, topic) = crossed(Some("a\n"), [Some("b\n"), Some("c\n")], [Some("d\n"), Some("d\n")]);
        let repo = s.open();
        let tree = repo.repo.find_commit(main).unwrap().tree_id();
        assert_eq!(repo.mergeability(main, topic).unwrap(), Mergeability::Clean(tree));
        let shown = repo.diff_since(&repo.merge_bases(main, topic).unwrap(), topic, 10, 100).unwrap();
        let lines: Vec<&str> = shown.files[0].hunks[0].lines.iter().map(|l| l.content.trim_end()).collect();
        assert!(matches!(lines[..], ["b" | "c", "d"]), "{lines:?}");
    }

    /// Two branches that both get the same topic branches, each for itself.
    #[test]
    fn many_merge_bases() {
        let s = Scratch::new();
        s.write("readme", "x\n");
        let first = s.commit("first");
        let blob = s.git(&["hash-object", "-w", "readme"]);
        let repo = s.open();
        let who = git2::Signature::now("Ada", "ada@example.com").unwrap();
        let commit = |files: &[String], parents: &[Oid], message: &str| {
            let mut tree = repo.repo.treebuilder(None).unwrap();
            for name in files {
                tree.insert(name, Oid::from_str(&blob).unwrap(), 0o100644).unwrap();
            }
            let tree = repo.repo.find_tree(tree.write().unwrap()).unwrap();
            let parents: Vec<_> = parents.iter().map(|id| repo.repo.find_commit(*id).unwrap()).collect();
            repo.repo.commit(None, &who, &who, message, &tree, &parents.iter().collect::<Vec<_>>()).unwrap()
        };
        let both = |topics: usize| {
            let names: Vec<String> = (0..topics).map(|i| format!("topic {i}")).collect();
            let commits: Vec<Oid> = names.iter().map(|name| commit(std::slice::from_ref(name), &[first], name)).collect();
            let more = [&names[..], &["more".to_owned()]].concat();
            (commit(&names, &commits, "main"), commit(&more, &commits, "staging"))
        };
        let (main, staging) = both(20);
        let bases = repo.merge_bases(main, staging).unwrap();
        assert_eq!(bases.len(), 20);
        let shown = repo.diff_since(&bases, staging, 10, 100).unwrap();
        assert_eq!(shown.files.iter().map(|f| f.path()).collect::<Vec<_>>(), ["more"]);
        let tree = repo.repo.find_commit(staging).unwrap().tree_id();
        assert_eq!(repo.mergeability(main, staging).unwrap(), Mergeability::Clean(tree));

        let (main, staging) = both(MAX_MERGE_BASES + 1);
        let bases = repo.merge_bases(main, staging).unwrap();
        assert!(matches!(repo.diff_since(&bases, staging, 10, 100), Err(Error::Refused(_))));
        assert!(matches!(repo.mergeability(main, staging), Err(Error::Refused(_))));
    }

    #[test]
    fn what_it_was_merged_into() {
        let lines = "f e x\ne d\nd b c\nc a\n";
        assert_eq!(merged_into(lines, "f", "a"), ["b"]);
        assert_eq!(merged_into(lines, "d", "a"), ["b"]);
        assert_eq!(merged_into(lines, "a", "a"), [""; 0]);
        // Merged twice, the second time as part of another branch.
        assert_eq!(merged_into("h f g\ng e d\nd a b\n", "h", "b"), ["f", "e", "a"]);
        // The last line is cut off: `g` is the last that surely has it.
        assert_eq!(merged_into("h f g\ng e d\nd a", "h", "b"), ["f", "g"]);
        assert_eq!(merged_into("", "h", "b"), ["h"]);
        let many: String = (0..MAX_MERGE_BASES + 5).map(|n| format!("m{n} other m{}\n", n + 1)).collect();
        let into = merged_into(&many, "m0", "gone");
        assert_eq!((into.len(), into.last()), (MAX_MERGE_BASES + 1, Some(&&*format!("m{MAX_MERGE_BASES}"))));
    }

    /// Each way to bring a pull request's commits into a branch, seen from
    /// afterwards: by the commit that did it, and by the branch as it is.
    #[test]
    fn what_it_branched_off_from() {
        let s = Scratch::new();
        let on = |branch: &str, name: &str| {
            s.git(&["checkout", "-q", branch]);
            s.write(name, name);
            s.commit(name)
        };
        let new = |branch: &str, from: &str| s.git(&["branch", branch, from]);
        let merge = |into: &str, what: &str| {
            s.git(&["checkout", "-q", into]);
            s.git(&["merge", "-q", "--no-ff", "-m", "merged", what]);
            Oid::from_str(&s.git(&["rev-parse", "HEAD"])).unwrap()
        };
        s.write("a", "a");
        let first = s.commit("first");
        let repo = s.open();
        let off = |head: Oid, was: &[Oid]| repo.branched_off(head, was).unwrap();

        // With a merge commit, after others came.
        new("one", "main");
        on("one", "one 1");
        let one = on("one", "one 2");
        on("main", "main 1");
        let merged = merge("main", "one");
        let base = on("main", "main 2");
        assert_eq!([off(one, &[merged]), off(one, &[base]), off(one, &[first])], [[first], [first], [first]]);

        // Squashed, and rebased: the branch never got these commits.
        new("two", "main");
        on("two", "two 1");
        let two = on("two", "two 2");
        on("main", "main 3");
        s.git(&["merge", "-q", "--squash", "two"]);
        let squashed = s.commit("squashed");
        s.git(&["checkout", "-q", "-b", "rebased", "two"]);
        s.git(&["rebase", "-q", "main~1"]);
        let rebased = Oid::from_str(&s.git(&["rev-parse", "HEAD"])).unwrap();
        let tip = on("main", "main 4");
        assert_eq!([off(two, &[squashed]), off(two, &[rebased]), off(two, &[tip])], [[base], [base], [base]]);

        // The branch was moved forward: nothing tells, but somebody can.
        new("three", "main");
        on("three", "three 1");
        let three = on("three", "three 2");
        s.git(&["checkout", "-q", "main"]);
        s.git(&["merge", "-q", "--ff-only", "three"]);
        let later = on("main", "main 5");
        assert_eq!(off(three, &[three, later]), []);
        assert_eq!(off(three, &[three, later, tip]), [tip]);
        // Also if something else was merged after that.
        new("other", "main~3");
        on("other", "other 1");
        let later = merge("main", "other");
        assert_eq!(off(three, &[later]), []);

        // The branch was merged into it before.
        new("four", "main");
        on("four", "four 1");
        let newer = on("main", "main 6");
        merge("four", "main");
        let four = on("four", "four 2");
        let merged = merge("main", "four");
        assert_eq!([off(four, &[merged]), off(four, &[newer])], [[newer], [newer]]);

        // Closed, and its commits came with those of another one, which
        // went on from there.
        let tip = on("main", "main 7");
        new("five", "main");
        let five = on("five", "five 1");
        new("six", "five");
        on("six", "six 1");
        on("main", "main 8");
        merge("main", "six");
        let later = on("main", "main 9");
        assert_eq!(off(five, &[later]), [tip]);

        // Somebody pulled that into their old copy, with something of their
        // own in it, and pushed what came of it.
        new("copy", "main~4");
        on("copy", "theirs");
        merge("copy", "main");
        s.git(&["checkout", "-q", "main"]);
        s.git(&["merge", "-q", "--ff-only", "copy"]);
        let pulled = on("main", "main 10");
        assert_eq!(off(five, &[pulled]), [tip]);

        // They came with an older branch that they were merged into.
        new("eight", "main");
        let eight = on("eight", "eight 1");
        new("older", "main~5");
        on("older", "older 1");
        merge("older", "eight");
        on("main", "main 11");
        let merged = merge("main", "older");
        assert_eq!(off(eight, &[merged]), [pulled]);

        // Merged both ways: with all merge bases.
        new("seven", "main");
        let seven = on("seven", "seven 1");
        let main = on("main", "main 12");
        merge("main", "seven");
        s.git(&["checkout", "-q", "seven"]);
        s.git(&["merge", "-q", "--no-ff", "-m", "both ways", &main.to_string()]);
        let head = on("seven", "seven 2");
        let merged = merge("main", "seven");
        let bases = off(head, &[merged]);
        assert!(bases.len() == 2 && bases.contains(&seven) && bases.contains(&main), "{bases:?}");

        // A commit since claims to be older than its parent.
        let tip = on("main", "main 13");
        new("nine", "main");
        let nine = on("nine", "nine 1");
        let parent = merge("main", "nine");
        new("ten", "main");
        on("ten", "ten 1");
        let (tree, who) = (s.git(&["rev-parse", "main^{tree}"]), "Ada <ada@example.com> 0 +0000");
        s.write(".git/old", &format!("tree {tree}\nparent {parent}\nauthor {who}\ncommitter {who}\n\nold\n"));
        s.git(&["update-ref", "refs/heads/main", &s.git(&["hash-object", "-w", "-t", "commit", ".git/old"])]);
        let later = merge("main", "ten");
        assert_eq!(off(nine, &[later]), [tip]);

        // Whoever tells can be wrong, or tell something else.
        s.git(&["checkout", "-q", "--orphan", "elsewhere"]);
        let elsewhere = s.commit("elsewhere");
        assert_eq!(off(two, &[elsewhere, two, squashed]), [base]);
        assert_eq!(off(two, &[elsewhere, two]), []);

        // The first counts, also if another one knows better.
        assert_eq!([off(four, &[tip, first]), off(four, &[elsewhere, first, tip])], [[newer], [first]]);
    }

    #[test]
    fn branches_by_name() {
        let (_scratch, repo) = bare_with_branches();
        assert!(repo.branch_tip("main").is_some());
        for name in ["/main", "main/", "./main", "", "gone"] {
            assert_eq!(repo.branch_tip(name), None, "{name}");
        }
    }

    #[test]
    fn commits_that_something_has() {
        let (s, repo) = bare_with_branches();
        s.git(&["checkout", "-q", "--detach", "feature"]);
        let mut commit = |name: &str| {
            s.write(name, "x\n");
            s.commit(name)
        };
        // Nothing has the last two.
        let [tagged, one, two] = ["tagged", "one", "two"].map(&mut commit);
        s.git(&["tag", "-a", "-m", "v1", "v1", &tagged.to_string()]);
        s.git(&["checkout", "-q", "main"]);
        let feature = repo.branch_tip("feature").unwrap();
        let of = |commits: &[Oid], unused: usize| {
            let mut used: Vec<Oid> = repo.used_if_fewer(commits, unused).unwrap().into_iter().collect();
            used.sort_by_key(|id| [feature, tagged].iter().position(|used| used == id));
            used
        };
        assert_eq!(of(&[two, one, feature, tagged], 100), [feature, tagged]);
        assert_eq!(of(&[one, feature], 100), [feature]);
        assert_eq!(of(&[two], 100), []);
        // There may be more that git didn't list.
        assert_eq!(of(&[two, feature], 3), [feature]);
        assert_eq!(of(&[two, feature], 2), []);
        s.git(&["update-ref", "refs/pull/1/head", &one.to_string()]);
        assert_eq!(repo.used(&[one, two]).unwrap(), HashSet::from([one]));
        // One that is gone in this moment.
        let gone = Oid::from_str(&"12".repeat(20)).unwrap();
        assert!(!repo.used(&[gone, two]).unwrap().contains(&two));
    }

    #[test]
    fn nothing_in_common() {
        let (s, repo) = bare_with_branches();
        s.git(&["checkout", "-q", "--orphan", "pages"]);
        let pages = s.commit("pages");
        let main = repo.branch_tip("main").unwrap();
        assert_eq!(repo.merge_bases(main, pages).unwrap(), []);
        assert_eq!(repo.diff_since(&[], pages, 10, 100).unwrap().files.len(), 2, "all of it is new");
        assert_eq!(repo.commits_since(&[], pages, 10).unwrap().total, 1);
        assert_eq!(repo.mergeability(main, pages).unwrap(), Mergeability::Unrelated);
        let who = Identity::new("Ada", "ada@example.com");
        for style in [MergeStyle::Merge, MergeStyle::Squash] {
            let err = repo.merge_into("main", main, pages, style, "m", &who).unwrap_err().to_string();
            assert!(err.contains("no commit in common"), "{err}");
        }
        assert!(repo.has_commit(main) && !repo.has_commit(Oid::from_str(&"12".repeat(20)).unwrap()));
    }

    #[test]
    fn many_conflicts() {
        let s = Scratch::new();
        for branch in ["main", "topic"] {
            if branch == "topic" {
                s.git(&["checkout", "-q", "--detach", "main~1"]);
                s.git(&["checkout", "-q", "-b", "topic"]);
            } else {
                s.write("first", "x");
                s.commit("base");
            }
            for i in 0..MAX_CONFLICTS + 20 {
                s.write(&format!("{i:03}"), branch);
            }
            s.commit(branch);
        }
        let repo = s.open();
        let found = repo.mergeability(repo.branch_tip("main").unwrap(), repo.branch_tip("topic").unwrap()).unwrap();
        let Mergeability::Conflicts(found) = found else { panic!("{found:?}") };
        assert_eq!((found.files.len(), found.more), (MAX_CONFLICTS, 20));
        assert_eq!(found.files[0], "000");
    }
}
