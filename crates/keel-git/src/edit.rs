//! Committing small edits without a working tree, e.g. applying a
//! suggested change from code review.

use std::path::Path;
use std::time::Duration;

use git2::Oid;

use crate::incoming::{Incoming, copy_objects};
use crate::read::EntryKind;
use crate::trees::{Item, Limits, Room, WHOLE_COMMIT};
use crate::{Error, GitRepo, Identity, Result};

/// Replaces line `line` (1-based) of `text` with the lines `new` (none:
/// deletes it), keeping the file's line endings. `None` if there is no such
/// line.
pub fn replace_line(text: &str, line: usize, new: &[impl AsRef<str>]) -> Option<String> {
    let ending = |line: &str| match line {
        l if l.ends_with("\r\n") => "\r\n",
        l if l.ends_with('\n') => "\n",
        _ => "",
    };
    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    let at = line.checked_sub(1)?;
    let last = ending(lines.get(at)?);
    // The last line of a file can have none, but those before it do.
    let newline = [last, at.checked_sub(1).map_or("", |before| ending(lines[before]))].into_iter().find(|e| !e.is_empty()).unwrap_or("\n");
    let mut out: String = lines[..at].concat();
    for (i, l) in new.iter().enumerate() {
        out.push_str(l.as_ref());
        out.push_str(if i + 1 == new.len() { last } else { newline });
    }
    out.extend(lines[line..].iter().copied());
    Some(out)
}

/// The largest file [`GitRepo::commit_file_edit`] changes: larger ones aren't
/// shown line by line anywhere, so nothing asks for it.
const MAX_EDITED_BYTES: usize = 16 * 1024 * 1024;

/// How long git may take to check a file keel is about to commit.
const FSCK_TIMEOUT: Duration = Duration::from_secs(60);
/// What the scratch repositories of such checks are called.
pub(crate) const SCRATCH_PREFIX: &str = "tmp_keel-fsck-";
/// Scratch repositories older than this were left behind: a check takes
/// [`FSCK_TIMEOUT`] at most, and seconds to copy in what it checks.
pub(crate) const STALE_SCRATCH: Duration = Duration::from_secs(3600);
/// Most of what git says about a refused file that's passed on (it quotes
/// the values it refuses, which can be long).
const MAX_REFUSAL: usize = 500;

/// Whether git's fsck may take a tree entry named `name` (its bytes, which
/// needn't be UTF-8) for `.gitmodules` or `.gitattributes` and check what
/// it is and holds. Errs towards yes: fsck also knows them by the names
/// file systems take for them, which this follows only roughly. macOS
/// ignores some invisible characters, and to git such a name ends where
/// its UTF-8 is malformed (here: all non-ASCII bytes are skipped); Windows
/// ignores trailing dots and spaces and anything from a `:`, has short
/// names like `GITMOD~1` (a `~` and a digit from 1 in the first eight
/// bytes), and takes `\` for a folder separator.
fn fsck_may_check(name: &[u8]) -> bool {
    let ascii: Vec<u8> = name.iter().filter(|b| b.is_ascii()).map(u8::to_ascii_lowercase).collect();
    [".gitmodules", ".gitattributes"].iter().any(|n| ascii.starts_with(n.as_bytes()))
        || name.windows(2).take(7).any(|w| w[0] == b'~' && (b'1'..=b'9').contains(&w[1]))
        || name.contains(&b'\\')
}

/// `.gitmodules` as git reads it from a checked-out file, if fsck reads the
/// blob differently. Parsing a blob, git's config parser takes a 0xff byte
/// for the end, and doesn't skip a byte order mark at the start (so nothing
/// parses): what follows goes unchecked, in pushes too. Parsing a file, it
/// reads on, and reads all bytes above 0x7f alike.
fn as_checked_out(content: &[u8]) -> Option<Vec<u8>> {
    let body = content.strip_prefix(b"\xef\xbb\xbf");
    if body.is_none() && !content.contains(&0xff) {
        return None;
    }
    Some(body.unwrap_or(content).iter().map(|&b| if b == 0xff { 0xfe } else { b }).collect())
}

/// Fails with [`Error::Refused`] if git would refuse a commit writing
/// `content` to `path`, as `receive.fsckObjects` refuses such pushes: a
/// `.gitmodules` whose submodule URLs or paths could be taken for options
/// or whose names lead out of `.git/modules`, say, or a folder by that
/// name. libgit2 commits whatever it's given, and which names and contents
/// git refuses is for git to tell, so its fsck checks the file (also as
/// [checked out](as_checked_out)) at the same path, byte for byte, in a
/// scratch repository. Paths fsck doesn't look at need no git.
///
/// The scratch repository goes in the objects folder of `git_dir`, the
/// repository the file is for, as git keeps a push's objects there while
/// it checks them: keel can write there (it may not elsewhere). One that
/// keel stopping mid-check leaves behind is removed later, see
/// [`repack_if_due`](crate::repack_if_due).
fn fsck_file(git_dir: &Path, path: &[u8], content: &[u8]) -> Result<()> {
    let names: Vec<&[u8]> = path.split(|&b| b == b'/').collect();
    if !names.iter().any(|n| fsck_may_check(n)) {
        return Ok(());
    }
    // Of a folder, fsck checks only the name.
    let content = if names.last().is_some_and(|n| fsck_may_check(n)) { content } else { b"" };
    let mut scratch = tempfile::Builder::new();
    scratch.prefix(SCRATCH_PREFIX);
    // What's checked may be from a private repository.
    #[cfg(unix)]
    scratch.permissions(std::os::unix::fs::PermissionsExt::from_mode(0o700));
    let scratch = scratch.tempdir_in(git_dir.join("objects"))?;
    let mut init = git2::RepositoryInitOptions::new();
    crate::read::configure_libgit2();
    let repo = git2::Repository::init_opts(scratch.path(), init.bare(true).external_template(false))?;
    let checked_out = as_checked_out(content);
    for data in std::iter::once(content).chain(checked_out.as_deref()) {
        let mut id = repo.blob(data)?;
        let mut mode = git2::FileMode::Blob;
        for &name in names.iter().rev() {
            let mut tree = repo.treebuilder(None)?;
            tree.insert(name, id, mode.into())?;
            id = tree.write()?;
            mode = git2::FileMode::Tree;
        }
    }
    drop(repo);
    let mut cmd = crate::command();
    // In English: what it says is read below.
    cmd.env("LC_ALL", "C").arg("--git-dir").arg(scratch.path());
    cmd.args(["fsck", "--strict", "--no-dangling", "--no-progress"]);
    let out = crate::run_bounded(&mut cmd, FSCK_TIMEOUT, 64 * 1024, 64 * 1024)?;
    if out.status.success() {
        return Ok(());
    }
    // "error in blob <id>: gitmodulesUrl: disallowed submodule url: -x",
    // for a bad name once per setting in its section.
    let stderr = String::from_utf8_lossy(&out.stderr);
    let mut why: Vec<&str> = Vec::new();
    for msg in stderr.lines().filter_map(|l| Some(l.strip_prefix("error in ")?.split_once(": ")?.1)) {
        if !why.contains(&msg) {
            why.push(msg);
        }
    }
    if why.is_empty() {
        return Err(Error::Other(format!("git fsck: {}", stderr.trim())));
    }
    let mut why = why.join("; ");
    if why.len() > MAX_REFUSAL {
        let end = (0..=MAX_REFUSAL).rev().find(|&i| why.is_char_boundary(i)).unwrap_or(0);
        why.truncate(end);
        why.push('…');
    }
    Err(Error::Refused(format!("git refuses {} ({why})", String::from_utf8_lossy(path))))
}

/// How much is compared to find the files a merge makes: a few times more
/// than there is in the largest projects.
const MERGED: Limits = Limits { read: 512 << 20, ..WHOLE_COMMIT };

impl GitRepo {
    /// Fails with [`Error::Refused`] if git would refuse a file in `tree`
    /// that differs from the one at the same path in each of `sides`
    /// (trees), such as the two a merge is of: merging lines can make a
    /// `.gitmodules` git refuses of two it doesn't. A file that's the same
    /// as on a side came with that side, so a repository holding bad files
    /// from before is still mergeable.
    pub(crate) fn fsck_new_files(&self, tree: Oid, sides: &[Oid]) -> Result<()> {
        if sides.contains(&tree) {
            return Ok(());
        }
        // Names as bytes: git takes `.gitmodules` followed by malformed
        // UTF-8 for `.gitmodules`, but not what a lossy conversion makes of
        // it.
        let may_check = |folder: &[u8], name: &[u8]| fsck_may_check(name) || folder.split(|&b| b == b'/').any(fsck_may_check);
        // Only another mode makes no difference, unless it's a link now.
        let same = |a: Item, b: Item| a.id == b.id && (a.kind() == EntryKind::Symlink) == (b.kind() == EntryKind::Symlink);
        let mut new: Option<Vec<(Vec<u8>, Item)>> = None;
        for side in sides {
            let mut changed = Vec::new();
            let compared = self.compare(Some(*side), Some(tree), MERGED, may_check, |d| {
                if let Some(item) = d.new
                    && !d.old.is_some_and(|old| same(old, item))
                {
                    changed.push((d.path.to_vec(), item));
                }
            })?;
            if !compared.complete {
                return Err(Error::Refused("the merge changes more files than keel can check".into()));
            }
            new = Some(match new {
                None => changed,
                Some(before) => before.into_iter().filter(|e| changed.iter().any(|c| c.0 == e.0)).collect(),
            });
        }
        let mut folders: Vec<&[u8]> = Vec::new();
        let new = new.unwrap_or_default();
        for (path, item) in &new {
            let (folder, leaf) = match path.iter().rposition(|&b| b == b'/') {
                Some(slash) => (&path[..slash], &path[slash + 1..]),
                None => (&path[..0], &path[..]),
            };
            if !fsck_may_check(leaf) {
                // Only the folders' names are checked: one file per folder.
                if !folders.contains(&folder) {
                    folders.push(folder);
                    fsck_file(self.repo.path(), path, b"")?;
                }
                continue;
            }
            // Submodules have no content here.
            let blob = item.is_file().then(|| self.repo.find_blob(item.id)).transpose()?;
            fsck_file(self.repo.path(), path, blob.as_ref().map_or(&[][..], |b| b.content()))?;
        }
        Ok(())
    }
}

impl GitRepo {
    /// Has what the folder `tree` needs stay until a branch has it, except
    /// for what the folders `known` have, which stays anyway.
    ///
    /// What nothing refers to is deleted some day (see
    /// [`repack_if_due`](crate::repack_if_due)), by its age. If the same is
    /// written again just then, a text that somebody took back, say, git
    /// doesn't look a second time whether something needs it. What was
    /// written by then is only safe in a file of its own, a new one. git
    /// makes one if the object was set aside. But libgit2 leaves it at what
    /// is there, and so does git for other packs.
    pub(crate) fn write_anew(&self, tree: Oid, known: &[Oid]) -> Result<()> {
        let repo = self.repo.path();
        let mut packed = self.new_in(tree, known)?;
        packed.retain(|id| {
            let id = id.to_string();
            !repo.join("objects").join(&id[..2]).join(&id[2..]).exists()
        });
        if packed.is_empty() {
            return Ok(());
        }
        let anew = Incoming::unique(repo, &[])?;
        // Or they'd be there too.
        anew.stop_borrowing()?;
        let to = crate::read::open_bare(&anew.0)?;
        let (from, to) = (self.repo.odb()?, to.odb()?);
        for id in packed {
            let object = from.read(id)?;
            to.write(object.kind(), object.data())?;
        }
        anew.move_objects(repo, &anew.objects()?)
    }

    /// Commits a new version of `path` on top of `branch`, which must still
    /// point at `tip`, and moves the branch. `edit` gets the file's current
    /// contents and blob id and returns the new contents, or an error to
    /// abort. Returns the new commit, or [`Error::Refused`] if git would
    /// refuse the new contents in a push.
    pub fn commit_file_edit(
        &self,
        branch: &str,
        tip: Oid,
        path: &str,
        message: &str,
        who: &Identity<'_>,
        edit: impl FnOnce(&[u8], Oid) -> Result<Vec<u8>>,
    ) -> Result<Oid> {
        // It would become another file, called what this one is shown as.
        if path.contains('\u{FFFD}') {
            return Err(Error::Refused(format!("the name of {path} isn't UTF-8")));
        }
        let parent = self.repo.find_commit(tip)?;
        let file = self.item_at(parent.tree_id(), path)?.filter(|item| item.is_file());
        let Some(file) = file else { return Err(Error::Other(format!("{path} is not a file"))) };
        let mode = match file.kind() {
            EntryKind::Executable => git2::FileMode::BlobExecutable,
            EntryKind::File => git2::FileMode::Blob,
            _ => return Err(Error::Other(format!("{path} is not a regular file"))),
        };
        // Edited in memory: not something for a file that large.
        if self.blob_size(file.id)? > MAX_EDITED_BYTES {
            return Err(Error::Other(format!("{path} is too large to change here")));
        }
        let blob = self.repo.find_blob(file.id)?;
        let content = edit(blob.content(), file.id)?;
        fsck_file(self.repo.path(), path.as_bytes(), &content)?;
        let mut update = git2::build::TreeUpdateBuilder::new();
        update.upsert(path, self.repo.blob(&content)?, mode)?;
        let new_tree = self.updated(Some(parent.tree_id()), update, [path])?;
        self.write_anew(new_tree, &[parent.tree_id()])?;
        let sig = git2::Signature::now(who.name, who.email)?;
        let commit = self.create_commit(&sig, &sig, message, new_tree, &[&parent], who)?;
        // Compare-and-swap, so a concurrent push isn't overwritten.
        self.update_ref(&format!("refs/heads/{branch}"), Some(commit), Some(tip))?;
        Ok(commit)
    }

    /// The folder `root` (or an empty one) with an `update` of the files at
    /// `paths`.
    fn updated<'a>(
        &self,
        root: Option<Oid>,
        mut update: git2::build::TreeUpdateBuilder,
        paths: impl IntoIterator<Item = &'a str>,
    ) -> Result<Oid> {
        let Some(root) = root else {
            let empty = self.repo.find_tree(self.repo.treebuilder(None)?.write()?)?;
            return Ok(update.create_updated(&self.repo, &empty)?);
        };
        // While a folder changes, libgit2 has a list of its entries, and of
        // those of the folders it's in.
        let mut size = 0;
        for path in paths {
            size = self.way(root, path)?.1.max(size);
        }
        let _room = Room::for_bytes(4 * size);
        Ok(update.create_updated(&self.repo, &self.repo.find_tree(root)?)?)
    }
}

/// A file to write or delete in a commit.
#[derive(Clone, Copy, Debug)]
pub struct FileChange<'a> {
    pub path: &'a str,
    /// The new contents; `None` deletes the file.
    pub content: Option<&'a [u8]>,
    /// Keep the mode (e.g. executable) of this file in the parent: the
    /// path itself, or where a renamed file was.
    pub mode_of: Option<&'a str>,
}

impl GitRepo {
    /// Commits `changes` (`Some(contents)` writes a file, `None` deletes
    /// it) on top of `branch`, which must still point at `tip`, or not
    /// exist yet if `tip` is `None`. Returns the new commit.
    pub fn commit_files(
        &self,
        branch: &str,
        tip: Option<Oid>,
        changes: &[(&str, Option<&[u8]>)],
        message: &str,
        who: &Identity<'_>,
    ) -> Result<Oid> {
        let changes: Vec<FileChange<'_>> =
            changes.iter().map(|(path, content)| FileChange { path, content: *content, mode_of: Some(path) }).collect();
        self.commit_changes(branch, tip, tip, &changes, message, who)
    }

    /// Commits `changes` on top of `parent` (none: a first commit) as the
    /// new tip of `branch`, which must still point at `old_tip`, or not
    /// exist yet if that's `None`. Returns the new commit, or
    /// [`Error::Refused`] for files git would refuse in a push.
    pub fn commit_changes(
        &self,
        branch: &str,
        parent: Option<Oid>,
        old_tip: Option<Oid>,
        changes: &[FileChange<'_>],
        message: &str,
        who: &Identity<'_>,
    ) -> Result<Oid> {
        for c in changes {
            if let Some(data) = c.content {
                fsck_file(self.repo.path(), c.path.as_bytes(), data)?;
            }
        }
        let parent = parent.map(|t| self.repo.find_commit(t)).transpose()?;
        let base = parent.as_ref().map(git2::Commit::tree_id);
        let mut update = git2::build::TreeUpdateBuilder::new();
        for c in changes {
            let Some(data) = c.content else {
                update.remove(c.path)?;
                continue;
            };
            let before = match (base, c.mode_of) {
                (Some(base), Some(path)) => self.item_at(base, path)?,
                _ => None,
            };
            let mode = match before.map(Item::kind) {
                Some(EntryKind::Executable) => git2::FileMode::BlobExecutable,
                _ => git2::FileMode::Blob,
            };
            update.upsert(c.path, self.repo.blob(data)?, mode)?;
        }
        let tree = self.updated(base, update, changes.iter().map(|c| c.path))?;
        // A file can't also be a directory: libgit2 would quietly keep both
        // entries, or replace one with the other.
        for c in changes.iter().filter(|c| c.content.is_some()) {
            if !self.item_at(tree, c.path)?.is_some_and(Item::is_file) {
                return Err(Error::Other(format!("{} can't be both a file and a folder", c.path)));
            }
        }
        self.write_anew(tree, base.as_slice())?;
        let sig = git2::Signature::now(who.name, who.email)?;
        let parents: Vec<&git2::Commit<'_>> = parent.iter().collect();
        let commit = self.create_commit(&sig, &sig, message, tree, &parents, who)?;
        // Compare-and-swap; the zero id means "must not exist yet".
        self.update_ref(&format!("refs/heads/{branch}"), Some(commit), Some(old_tip.unwrap_or(Oid::ZERO_SHA1)))?;
        Ok(commit)
    }
}

/// How long copying a template's files may take.
const TEMPLATE_TIMEOUT: Duration = Duration::from_secs(600);

impl GitRepo {
    /// Starts this empty repository from `template`'s files: for each of
    /// its `branches`, a branch here with a single commit holding the same
    /// files, without the template's history. HEAD points at `head`.
    pub fn start_from_template(&self, template: &GitRepo, branches: &[String], head: &str, message: &str, who: &Identity<'_>) -> Result<()> {
        let mut trees = Vec::new();
        for branch in branches {
            let tip = template.repo.find_reference(&format!("refs/heads/{branch}"))?.peel_to_commit()?;
            trees.push((branch, tip.tree_id()));
        }
        if trees.is_empty() {
            return Ok(());
        }
        // Every folder and file once, however often it's there.
        let mut ids: Vec<Oid> = trees.iter().map(|(_, tree)| *tree).collect();
        ids.sort_unstable();
        ids.dedup();
        copy_objects(template.repo.path(), self.repo.path(), &ids, &[], TEMPLATE_TIMEOUT, |_| Ok(()))?;
        self.repo.odb()?.refresh()?;
        let sig = git2::Signature::now(who.name, who.email)?;
        for (branch, tree) in trees {
            let commit = self.create_commit(&sig, &sig, message, tree, &[], who)?;
            self.update_ref(&format!("refs/heads/{branch}"), Some(commit), Some(Oid::ZERO_SHA1))?;
        }
        self.repo.set_head(&format!("refs/heads/{head}"))?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::read::tests::Scratch;

    #[test]
    fn replacing_lines() {
        let replaced = |text: &str, line: usize, new: &[&str]| replace_line(text, line, new);
        assert_eq!(replaced("a\nb\nc\n", 2, &["B"]).as_deref(), Some("a\nB\nc\n"));
        assert_eq!(replaced("a\nb\nc\n", 2, &["B1", "B2"]).as_deref(), Some("a\nB1\nB2\nc\n"));
        assert_eq!(replaced("a\nb\nc\n", 2, &[]).as_deref(), Some("a\nc\n"));
        assert_eq!(replaced("a\nb\nc\n", 2, &[""]).as_deref(), Some("a\n\nc\n"), "a blank line");
        assert_eq!(replaced("a\nb\nc\n", 2, &["B", ""]).as_deref(), Some("a\nB\n\nc\n"));
        assert_eq!(replaced("a\r\nb\r\n", 1, &["x", "y"]).as_deref(), Some("x\r\ny\r\nb\r\n"));
        assert_eq!(replaced("a\nb", 2, &["x", "y"]).as_deref(), Some("a\nx\ny"), "no final newline");
        assert_eq!(replaced("a\r\nb", 2, &["x", "y"]).as_deref(), Some("a\r\nx\r\ny"));
        assert_eq!(replaced("a\n", 2, &["x"]), None);
        assert_eq!(replaced("a\n", 0, &["x"]), None);
    }

    #[test]
    fn committing_files() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("wiki.git");
        crate::create_bare(&path, "main").unwrap();
        let repo = GitRepo::open(&path).unwrap();
        let who = Identity::new("Ada", "ada@example.com");
        let first = repo.commit_files("main", None, &[("Home.md", Some(b"# Hi"))], "Create Home", &who).unwrap();
        assert!(repo.commit_files("main", None, &[("x.md", Some(b""))], "Again", &who).is_err(), "exists now");
        let second = repo
            .commit_files("main", Some(first), &[("Home.md", None), ("Start.md", Some(b"go"))], "Rename", &who)
            .unwrap();
        assert_eq!(repo.branch_tip("main"), Some(second));
        assert!(repo.blob(second, "Home.md", usize::MAX).unwrap().is_none());
        assert_eq!(repo.blob(second, "Start.md", usize::MAX).unwrap().unwrap().data, b"go");

        // Executable files stay executable, also when renamed; a new branch
        // starts from another one's commit.
        let tree = repo.repo.find_commit(second).unwrap().tree().unwrap();
        let mut b = repo.repo.treebuilder(Some(&tree)).unwrap();
        b.insert("run.sh", repo.repo.blob(b"echo").unwrap(), 0o100755).unwrap();
        let tree = repo.repo.find_tree(b.write().unwrap()).unwrap();
        let sig = git2::Signature::now("Ada", "ada@example.com").unwrap();
        let parent = repo.repo.find_commit(second).unwrap();
        let third = repo.repo.commit(Some("refs/heads/main"), &sig, &sig, "Script", &tree, &[&parent]).unwrap();
        let rename = [
            FileChange { path: "run.sh", content: None, mode_of: None },
            FileChange { path: "bin/run.sh", content: Some(b"echo hi"), mode_of: Some("run.sh") },
        ];
        let fourth = repo.commit_changes("topic", Some(third), None, &rename, "Move", &who).unwrap();
        assert_eq!(repo.branch_tip("topic"), Some(fourth));
        assert_eq!(repo.branch_tip("main"), Some(third));
        let tree = repo.repo.find_commit(fourth).unwrap().tree().unwrap();
        assert_eq!(tree.get_path(std::path::Path::new("bin/run.sh")).unwrap().filemode(), 0o100755);
        // Files and folders don't mix.
        let clash = [FileChange { path: "bin/run.sh/x", content: Some(b""), mode_of: None }];
        assert!(repo.commit_changes("topic", Some(fourth), Some(fourth), &clash, "Clash", &who).is_err());
        let clash = [FileChange { path: "bin", content: Some(b""), mode_of: None }];
        assert!(repo.commit_changes("topic", Some(fourth), Some(fourth), &clash, "Clash", &who).is_err());
        assert!(repo.commit_files("main", Some(first), &[("y.md", Some(b""))], "Stale", &who).is_err());
    }

    /// A `.gitmodules` git refuses: the URL would be taken for an option.
    const EVIL: &[u8] = b"[submodule \"x\"]\n\tpath = x\n\turl = -uext::sh\n";

    #[test]
    fn refusing_what_git_refuses() {
        let s = Scratch::new();
        s.write("a.txt", "a\n");
        let tip = s.commit("first");
        let repo = s.open();
        let who = Identity::new("Ada", "ada@example.com");
        let long_line = format!("*.txt {}\n", "x".repeat(4096));
        let bad: &[(&str, &[u8])] = &[
            // A line reader sees a header line; git reads on after the `]`.
            (".gitmodules", b"[submodule \"x\"] url = -uext::sh #]\n\tpath = x\n"),
            // More than one space before the name.
            (".gitmodules", b"[submodule  \"../../.git/modules/evil\"]\n\tpath = x\n\turl = https://example.com/x\n"),
            (".gitmodules", b"[submodule \"a/../../b\"]\n\tpath = x\n\turl = https://example.com/x\n"),
            (".gitmodules", b"[submodule \"x\"]\n\tpath = -x\n\turl = https://example.com/x\n"),
            (".gitmodules", b"[submodule \"x\"]\n\tpath = x\n\turl = https://example.com/x\n\tupdate = !sh -c id\n"),
            // fsck reads nothing past these; git reading the checked-out file does.
            (".gitmodules", b"\xef\xbb\xbf[submodule \"../../.git/modules/evil\"]\n\tpath = x\n\turl = https://example.com/x\n"),
            (".gitmodules", b"[submodule \"x\"]\n\tpath = x\n# \xff\n\turl = -uext::sh\n"),
            // What Windows and macOS take for `.gitmodules`, anywhere.
            (".gitmodules.", EVIL),
            (".GITMODULES", EVIL),
            (".gitmodules  ", EVIL),
            (".gitmodules:x", EVIL),
            ("GITMOD~1", EVIL),
            ("gi7eba~1", EVIL),
            ("\u{200c}.git\u{200c}modules", EVIL),
            ("vendor/.gitmodules", EVIL),
            // A folder by that name.
            (".gitmodules/x", b""),
            ("GITMOD~1/x", b""),
            (".gitattributes", long_line.as_bytes()),
        ];
        for (path, content) in bad {
            match repo.commit_files("main", Some(tip), &[(path, Some(content))], "Bad", &who) {
                Err(Error::Refused(why)) => assert!(why.starts_with(&format!("git refuses {path} (")), "{why}"),
                other => panic!("{path:?}: {other:?}"),
            }
        }
        let renamed = [
            FileChange { path: "a.txt", content: None, mode_of: None },
            FileChange { path: ".gitmodules", content: Some(EVIL), mode_of: Some("a.txt") },
        ];
        assert!(matches!(repo.commit_changes("main", Some(tip), Some(tip), &renamed, "Rename", &who), Err(Error::Refused(_))));
        let err = repo.commit_files("main", Some(tip), &[(".gitmodules", Some(b"[submodule \"x\"]\n\tpath = -x\n"))], "Bad", &who);
        assert_eq!(err.unwrap_err().to_string(), "git refuses .gitmodules (gitmodulesPath: disallowed submodule path: -x)");
        assert_eq!(repo.branch_tip("main"), Some(tip));
        // Names in trees needn't be UTF-8 (as in merges): git takes these
        // for `.gitmodules` up to the malformed bytes, not so the names a
        // lossy conversion makes of them.
        for path in [&b".gitmodules\xff"[..], b"lib/.GITMODULES\xe2\x80", b".gitmodules\xe2\x80\x8c\x80"] {
            let err = fsck_file(repo.repo.path(), path, EVIL).unwrap_err().to_string();
            let name = String::from_utf8_lossy(path);
            assert_eq!(err, format!("git refuses {name} (gitmodulesUrl: disallowed submodule url: -uext::sh)"));
            fsck_file(repo.repo.path(), name.as_bytes(), EVIL).unwrap();
        }

        // Whatever git takes.
        let fine: &[(&str, &[u8])] = &[
            (".gitmodules", b"[submodule \"sub\"]\n\tpath = vendor/sub\n\turl = ../sub.git\n\tupdate = rebase\n\tbranch = main\n"),
            ("docs/.gitmodules.md", EVIL),
            ("x.gitmodules", EVIL),
            ("notes.txt~", EVIL),
            (".gitattributes", b"*.txt text eol=lf\n"),
        ];
        let mut tip = tip;
        for (path, content) in fine {
            tip = repo.commit_files("main", Some(tip), &[(path, Some(content))], "Fine", &who).unwrap();
        }
        // Edits too, as when applying a suggestion.
        assert!(matches!(repo.commit_file_edit("main", tip, ".gitmodules", "Edit", &who, |_, _| Ok(EVIL.to_vec())), Err(Error::Refused(_))));
        let ssh = |text: &[u8], _: Oid| Ok(String::from_utf8_lossy(text).replace("../sub.git", "git@example.com:sub.git").into_bytes());
        repo.commit_file_edit("main", tip, ".gitmodules", "Edit", &who, ssh).unwrap();
        s.git(&["fsck", "--strict"]);
    }

    #[test]
    fn names_fsck_checks() {
        let checked = [".gitmodules", ".GitModules", ".gitmodules . .", "gitmod~4", "~1234567", "GI7D29~1", "\u{feff}.gitattributes", "a\\.gitmodules"];
        for name in checked.map(str::as_bytes).into_iter().chain([&b".gitmodules\xff"[..], b".GITATTRIBUTES\xe2\x80", b".gitmodules\xe2\x80\x8c\xff"]) {
            assert!(fsck_may_check(name), "{:?}", String::from_utf8_lossy(name));
        }
        let unchecked = ["README.md", ".gitignore", ".github", "x.gitmodules", "notes.txt~", "gitmodules", "~$Report.docx", "~0", "abcdefg~1"];
        for name in unchecked.map(str::as_bytes).into_iter().chain([&b"x\xff.gitmodules"[..], b"README\xff"]) {
            assert!(!fsck_may_check(name), "{:?}", String::from_utf8_lossy(name));
        }
        assert_eq!(as_checked_out(EVIL), None);
        assert_eq!(as_checked_out(b"\xef\xbb\xbfa\xff").as_deref(), Some(&b"a\xfe"[..]));
    }

    #[test]
    fn committing_an_edit() {
        let s = Scratch::new();
        s.write("src/lib.rs", "one\ntwo\n");
        let tip = s.commit("first");
        let repo = s.open();
        let who = Identity::new("Ada", "ada@example.com");
        let edit = |text: &[u8], _: Oid| Ok(replace_line(std::str::from_utf8(text).unwrap(), 2, &["2"]).unwrap().into_bytes());
        let commit = repo.commit_file_edit("main", tip, "src/lib.rs", "Apply", &who, edit).unwrap();
        assert_eq!(repo.branch_tip("main"), Some(commit));
        assert_eq!(repo.blob(commit, "src/lib.rs", usize::MAX).unwrap().unwrap().data, b"one\n2\n");
        assert_eq!(repo.commit_summary(commit).unwrap().summary, "Apply");

        // The branch moved meanwhile: nothing is overwritten.
        assert!(repo.commit_file_edit("main", tip, "src/lib.rs", "Again", &who, edit).is_err());
        assert_eq!(repo.branch_tip("main"), Some(commit));
        assert!(repo.commit_file_edit("main", commit, "src", "Dir", &who, edit).is_err());
    }

    /// Signs with a made-up signature that says what it signed.
    struct Fake;

    impl crate::Signer for Fake {
        fn sign(&self, commit: &[u8]) -> std::result::Result<String, String> {
            let hex: String = commit.iter().take(8).map(|b| format!("{b:02x}")).collect();
            Ok(format!("-----BEGIN SSH SIGNATURE-----\n{hex}\n-----END SSH SIGNATURE-----"))
        }
    }

    #[test]
    fn signed_commits() {
        let s = Scratch::new();
        s.write("a.txt", "a\n");
        let tip = s.commit("first");
        let repo = s.open();
        let who = Identity::new("Ada", "ada@example.com").signed_by(&Fake);
        let commit = repo.commit_files("main", Some(tip), &[("b.txt", Some(b"b"))], "Add b", &who).unwrap();
        let (found, _) = repo.signed_commits(&[commit]).unwrap();
        assert_eq!(found.len(), 1);
        // The signature covers the commit as git checks it: without itself.
        assert_eq!(found[0].signature, crate::Signer::sign(&Fake, &found[0].payload).unwrap().into_bytes());
        assert_eq!(s.git(&["show", "-s", "--format=%s %an", &commit.to_string()]), "Add b Ada");
        s.git(&["fsck", "--strict"]);
    }

    #[test]
    fn starting_from_a_template() {
        let s = Scratch::new();
        s.write("README.md", "# Template");
        s.write("src/main.rs", "fn main() {}");
        s.commit("one");
        s.write("README.md", "# Template v2");
        s.commit("two");
        s.git(&["checkout", "-qb", "docs"]);
        s.write("docs/index.md", "docs");
        s.commit("docs");
        let template = s.open();

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("new.git");
        crate::create_bare(&path, "main").unwrap();
        let repo = GitRepo::open(&path).unwrap();
        let who = Identity::new("Bob", "bob@example.com");
        let branches = ["main".to_owned(), "docs".to_owned()];
        repo.start_from_template(&template, &branches, "docs", "Initial commit", &who).unwrap();
        let main = repo.branch_tip("main").unwrap();
        assert_eq!(repo.repo.find_commit(main).unwrap().parent_count(), 0);
        let c = repo.commit_summary(main).unwrap();
        assert_eq!((c.summary.as_str(), c.author.name.as_str()), ("Initial commit", "Bob"));
        assert_eq!(repo.blob(main, "README.md", usize::MAX).unwrap().unwrap().data, b"# Template v2");
        assert_eq!(repo.blob(main, "src/main.rs", usize::MAX).unwrap().unwrap().data, b"fn main() {}");
        let docs = repo.branch_tip("docs").unwrap();
        assert_eq!(repo.blob(docs, "docs/index.md", usize::MAX).unwrap().unwrap().data, b"docs");
        assert_eq!(repo.default_branch().unwrap().as_deref(), Some("docs"));
        assert!(repo.repo.revparse_single("HEAD~1").is_err(), "no history");
    }
}
