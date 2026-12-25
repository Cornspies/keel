//! Merging, for pull requests. Everything runs against the bare repository
//! with git's plumbing: `merge-tree --write-tree` computes the merge result
//! without a working tree, `commit-tree` records it, and `update-ref` moves
//! the branch only if it still points where we expect (compare-and-swap),
//! so a concurrent push can't be overwritten.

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
}

impl<'a> Identity<'a> {
    /// Unsigned commits by `name <email>`.
    pub fn new(name: &'a str, email: &'a str) -> Self {
        Self { name, email, signer: None }
    }

    /// The same, signed by `signer`.
    pub fn signed_by(self, signer: &'a dyn Signer) -> Self {
        Self { signer: Some(signer), ..self }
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

/// Most merge bases that are merged into one (see [`GitRepo::joined`]). Two
/// are common in histories where branches are merged both ways, and more
/// than a few aren't.
const MAX_MERGE_BASES: usize = 16;

fn short(id: Oid) -> String {
    id.to_string()[..10].to_owned()
}

const GIT_MERGE_TIMEOUT: Duration = Duration::from_secs(60);
const MAX_MERGE_STDOUT: usize = 8 * 1024 * 1024;
const MAX_MERGE_STDERR: usize = 256 * 1024;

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
        // git rather than libgit2, which doesn't read the commit-graph as
        // keel writes it: for a branch thousands of commits behind, that
        // takes it most of a second.
        let mut cmd = self.command();
        cmd.args(["merge-base", "--all"]).arg(a.to_string()).arg(b.to_string());
        let out = crate::run_bounded(&mut cmd, GIT_MERGE_TIMEOUT, MAX_MERGE_STDOUT, MAX_MERGE_STDERR)?;
        match out.status.code() {
            Some(0) => String::from_utf8_lossy(&out.stdout).lines().map(|l| Ok(Oid::from_str(l.trim())?)).collect(),
            Some(1) => Ok(Vec::new()),
            _ => Err(Error::Other(format!("git merge-base: {}", String::from_utf8_lossy(&out.stderr).trim()))),
        }
    }

    /// What `head` changes, compared with `bases`, its
    /// [`merge_bases`](Self::merge_bases) with a branch (or with nothing if
    /// they have none), with the bounds of [`diff_range`](Self::diff_range).
    /// Writes nothing to the repository.
    pub fn diff_since(&self, bases: &[Oid], head: Oid, max_files: usize, max_lines: usize) -> Result<CommitDiff> {
        if bases.len() < 2 {
            return self.diff_range(bases.first().copied(), head, max_files, max_lines);
        }
        let scratch = self.scratch()?;
        scratch.diff_range(scratch.joined(bases)?, head, max_files, max_lines)
    }

    /// What changes since `bases` (see [`merge_bases`](Self::merge_bases))
    /// are compared with. `None` if there are none.
    ///
    /// Where branches were merged both ways there can be several. git then
    /// merges those first, and what it merges is the difference to that:
    /// so the same happens here, or keel would show other changes than it
    /// merges (undoing a fix that's in only one of them, say). The commit
    /// returned is then one made for this, with the others as its parents.
    fn joined(&self, bases: &[Oid]) -> Result<Option<Oid>> {
        if bases.len() > MAX_MERGE_BASES {
            return Err(Error::Other(format!("{} commits are the newest that both have", bases.len())));
        }
        let Some((&first, others)) = bases.split_first() else { return Ok(None) };
        others.iter().try_fold(first, |a, &b| self.join(a, b)).map(Some)
    }

    /// `a` and `b` merged, conflicts included, as git merges several merge
    /// bases. The same two always make the same commit.
    fn join(&self, a: Oid, b: Oid) -> Result<Oid> {
        let mut cmd = self.command();
        cmd.args(["merge-tree", "--write-tree", "--no-messages", "--allow-unrelated-histories"]);
        cmd.arg(a.to_string()).arg(b.to_string());
        let out = crate::run_bounded(&mut cmd, GIT_MERGE_TIMEOUT, MAX_MERGE_STDOUT, MAX_MERGE_STDERR)?;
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

    /// How much space the objects take that the ref `name` needs, but no
    /// branch and no tag does.
    pub fn bytes_only_in(&self, name: &str) -> Result<u64> {
        if self.ref_tip(name).is_none() {
            return Ok(0);
        }
        let mut cmd = self.command();
        cmd.args(["rev-list", "--objects", "--disk-usage", name, "--not", "--branches", "--tags"]);
        run(&mut cmd)?.parse().map_err(|_| Error::Other("git rev-list printed no size".into()))
    }

    /// Whether the commit `id` is here.
    pub fn has_commit(&self, id: Oid) -> bool {
        self.repo.find_commit(id).is_ok()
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
    /// oldest first.
    pub fn commits_since(&self, bases: &[Oid], head: Oid, limit: usize) -> Result<Vec<CommitSummary>> {
        let mut walk = self.repo.revwalk()?;
        walk.push(head)?;
        for base in bases {
            walk.hide(*base)?;
        }
        let mut out = walk
            .take(limit)
            .map(|id| Ok(crate::read::summarize(&self.repo.find_commit(id?)?)))
            .collect::<Result<Vec<_>>>()?;
        out.reverse();
        Ok(out)
    }

    /// Would merging `head` into `base` succeed without conflicts? Writes
    /// nothing to the repository.
    pub fn mergeability(&self, base: Oid, head: Oid) -> Result<Mergeability> {
        self.scratch()?.merged(base, head)
    }

    /// `head` merged into `base`.
    fn merged(&self, base: Oid, head: Oid) -> Result<Mergeability> {
        let bases = self.merge_bases(base, head)?;
        // Nothing changed on one side since: the other is the result.
        if bases == [base] || bases == [head] {
            let changed = if bases == [base] { head } else { base };
            return Ok(Mergeability::Clean(self.repo.find_commit(changed)?.tree_id()));
        }
        let Some(from) = self.joined(&bases)? else { return Ok(Mergeability::Unrelated) };
        // git finds a single one itself, and before 2.40 can't be told
        // which to take. It then joins several itself, much as here.
        if bases.len() > 1 && let Some(result) = self.merge_tree(Some(from), base, head, GIT_MERGE_TIMEOUT)? {
            return Ok(result);
        }
        self.merge_tree(None, base, head, GIT_MERGE_TIMEOUT)?
            .ok_or_else(|| Error::Other("git merge-tree takes no commits".into()))
    }

    /// Merges commit `theirs` into `ours`, from their merge base or from
    /// `merge_base` if given. `None` if git is too old for that.
    fn merge_tree(&self, merge_base: Option<Oid>, ours: Oid, theirs: Oid, limit: Duration) -> Result<Option<Mergeability>> {
        let mut cmd = self.command();
        // With `-z`, names are as they are.
        cmd.args(["merge-tree", "--write-tree", "--name-only", "--no-messages", "-z"]);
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
            // How git says that it doesn't know an option.
            (Some(129), _) if merge_base.is_some() => Ok(None),
            _ => Err(Error::Other(format!(
                "git merge-tree: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            ))),
        }
    }

    /// Merges `head` into branch `base_branch`, which must still point at
    /// `base`. Returns the new tip of the base branch, or
    /// [`Error::Refused`] if git would refuse a file the merge makes.
    pub fn merge(
        &self,
        base_branch: &str,
        base: Oid,
        head: Oid,
        style: MergeStyle,
        message: &str,
        who: &Identity<'_>,
    ) -> Result<Oid> {
        if style == MergeStyle::Rebase {
            let tip = self.rebase(base, head, who)?;
            self.update_ref(&format!("refs/heads/{base_branch}"), Some(tip), Some(base))?;
            return Ok(tip);
        }
        let tree = match self.merged(base, head)? {
            Mergeability::Clean(tree) => tree,
            Mergeability::Conflicts(_) => return Err(Error::Other("the branches have conflicts".into())),
            Mergeability::Unrelated => return Err(Error::Other("the branches have no commit in common".into())),
        };
        let (ours, theirs) = (self.repo.find_commit(base)?, self.repo.find_commit(head)?);
        // Pushes don't check this tree: e.g. a `.gitmodules` git refuses.
        self.fsck_new_files(tree, &[ours.tree_id(), theirs.tree_id()])?;
        let mut parents = vec![ours];
        if style == MergeStyle::Merge {
            parents.push(theirs);
        }
        let sig = git2::Signature::now(who.name, who.email)?;
        // As `git commit -m` writes it.
        let message = format!("{}\n", message.trim_end_matches('\n'));
        let commit = self.create_commit(&sig, &sig, &message, tree, &parents.iter().collect::<Vec<_>>(), who)?;
        self.update_ref(&format!("refs/heads/{base_branch}"), Some(commit), Some(base))?;
        Ok(commit)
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
        let committer = git2::Signature::now(who.name, who.email)?;
        let mut tip = self.repo.find_commit(base)?;
        let started = Instant::now();
        for id in commits {
            let left = REBASE_TIME.saturating_sub(started.elapsed());
            if left.is_zero() {
                return Err(Error::Rebase("it takes too long".into()));
            }
            let commit = self.repo.find_commit(id)?;
            let parent = match commit.parent_count() {
                1 => commit.parent_id(0)?,
                0 => return Err(Error::Rebase(format!("{} is the first commit of another history", short(id)))),
                _ => return Err(Error::Rebase(format!("{} is a merge commit", short(id)))),
            };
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
            let message = decode(&commit, commit.message_raw_bytes());
            let new = self.commit_content(&committer, &committer, &message, tree, &[&tip])?;
            // The line with the author stays as it is: libgit2 leaves out
            // quotes at the end of a name, and takes none that's empty.
            let author = commit.raw_header_bytes().split(|&b| b == b'\n').find(|line| line.starts_with(b"author "));
            let new = author.zip(new.split_once("\nauthor ")).and_then(|(author, (start, rest))| {
                let (_, rest) = rest.split_once('\n')?;
                Some(format!("{start}\n{}\n{rest}", decode(&commit, author)))
            });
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
        self.write_commit(&self.commit_content(author, committer, message, tree, parents)?, who)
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
    /// currently points there. Makes no new branch or tag if there are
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
        run(&mut cmd).map(|_| ())
    }

    /// The commit a branch points at.
    pub fn branch_tip(&self, branch: &str) -> Option<Oid> {
        self.repo
            .find_reference(&format!("refs/heads/{branch}"))
            .ok()?
            .peel_to_commit()
            .ok()
            .map(|c| c.id())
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
            assert_eq!(commits.iter().map(|c| c.summary.as_str()).collect::<Vec<_>>(), ["feature: change a", "feature: add new"]);
        }
        assert_eq!(repo.diff_since(&bases, feature, 10, 100).unwrap().files.len(), 2);
        let files = || walk_dir(&s.dir.path().join(".git"));
        let before = files();
        let Mergeability::Clean(tree) = repo.mergeability(main, feature).unwrap() else { panic!("conflicts") };
        assert_eq!(files(), before, "nothing is left of finding out");
        assert!(repo.repo.find_tree(tree).is_err());

        let who = Identity::new("Ada", "ada@example.com");
        // Stale expectation: refused, branch unchanged.
        assert!(repo.merge("main", base, feature, MergeStyle::Merge, "m", &who).is_err());
        assert_eq!(repo.branch_tip("main"), Some(main));

        let merged = repo.merge("main", main, feature, MergeStyle::Merge, "Merge feature", &who).unwrap();
        assert_eq!(repo.branch_tip("main"), Some(merged));
        assert!(repo.is_ancestor(feature, merged).unwrap());
        let detail = repo.commit_detail(merged).unwrap();
        assert_eq!(detail.parents, [main, feature]);
        assert_eq!(detail.commit.author.name, "Ada");
        assert_eq!(s.git(&["show", "main:a.txt"]), "feature");
        assert_eq!(s.git(&["show", "main:b.txt"]), "main");

        // Squash: one parent, same content.
        repo.update_ref("refs/heads/main", Some(main), None).unwrap();
        let squashed = repo.merge("main", main, feature, MergeStyle::Squash, "Feature (#1)", &who).unwrap();
        assert_eq!(repo.commit_detail(squashed).unwrap().parents, [main]);
        assert_eq!(s.git(&["show", "main:new.txt"]), "x");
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
        let merged = repo.merge("target", head, many, MergeStyle::Squash, "Many files", &who).unwrap();
        assert_eq!(of(merged), files.id());
    }

    #[test]
    fn rebase() {
        let (s, repo) = bare_with_branches();
        let main = repo.branch_tip("main").unwrap();
        let feature = repo.branch_tip("feature").unwrap();
        let who = Identity::new("Bob", "bob@example.com");
        let tip = repo.merge("main", main, feature, MergeStyle::Rebase, "", &who).unwrap();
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
                let err = repo.merge("main", main, head, style, "m", &who).expect_err(&format!("{name:?} {style:?}"));
                assert!(matches!(&err, Error::Refused(w) if *w == why), "{name:?} {style:?}: {err}");
                assert_eq!(repo.branch_tip("main"), Some(main), "{name:?} {style:?}");
            }
            // The detour's end result keeps main's `.gitmodules`.
            repo.merge("main", main, detour, MergeStyle::Squash, "Detour", &who).unwrap();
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
            repo.merge("main", main, feature, style, "m", &who).unwrap();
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
                repo.merge("main", main, head, style, "m", &who).unwrap_or_else(|e| panic!("{branch} {style:?}: {e}"));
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
        assert!(repo.merge("main", main, feature, MergeStyle::Merge, "m", &who).is_err());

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
        assert_eq!(combined.commits_since(&bases, new, 10).unwrap().last().unwrap().summary, "fork only");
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
        let commits: Vec<String> = repo.commits_since(&bases, head, 10).unwrap().into_iter().map(|c| c.summary).collect();
        assert_eq!(commits, ["Typo"]);
        assert!(matches!(repo.mergeability(main, head).unwrap(), Mergeability::Clean(_)));
        assert_eq!(walk_dir(&s.dir.path().join(".git")), stored, "looking at it adds nothing");
        // And that is what merging does.
        let who = Identity::new("Ada", "ada@example.com");
        let merged = repo.merge("main", main, head, MergeStyle::Merge, "m", &who).unwrap();
        let done = repo.diff_range(Some(main), merged, 10, 100).unwrap();
        assert_eq!(done.files.iter().map(|f| f.path()).collect::<Vec<_>>(), files);
        assert_eq!(done.files[1].hunks[0].lines.len(), shown.files[1].hunks[0].lines.len());
    }

    #[test]
    fn nothing_in_common() {
        let (s, repo) = bare_with_branches();
        s.git(&["checkout", "-q", "--orphan", "pages"]);
        let pages = s.commit("pages");
        let main = repo.branch_tip("main").unwrap();
        assert_eq!(repo.merge_bases(main, pages).unwrap(), []);
        assert_eq!(repo.diff_since(&[], pages, 10, 100).unwrap().files.len(), 2, "all of it is new");
        assert_eq!(repo.commits_since(&[], pages, 10).unwrap().len(), 1);
        assert_eq!(repo.mergeability(main, pages).unwrap(), Mergeability::Unrelated);
        let who = Identity::new("Ada", "ada@example.com");
        for style in [MergeStyle::Merge, MergeStyle::Squash] {
            let err = repo.merge("main", main, pages, style, "m", &who).unwrap_err().to_string();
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
