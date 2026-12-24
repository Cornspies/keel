use std::borrow::Cow;
use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};
use std::hash::Hash;
use std::path::{Path, PathBuf};
use std::io::{BufRead, BufReader};
use std::process::Stdio;

use git2::{ObjectType, Oid, Repository, Sort, Tree};

use crate::{Error, Result};

/// A bare repository opened for reading.
///
/// libgit2 handles are cheap to open and not `Sync`, so callers open one per
/// request inside a blocking task instead of sharing them.
pub struct GitRepo {
    pub(crate) repo: Repository,
    /// Another repository whose objects can be read too (see
    /// [`open_with`](Self::open_with)).
    pub(crate) also: Option<PathBuf>,
}

/// How much is shown of a commit's first line, and of each name and address
/// in it, in characters; what's longer ends with `…`. git sets no limits,
/// and these are copied for everything that shows them: each file of a
/// folder, each line of a blame, each entry of the activity feed.
const MAX_SUBJECT: usize = 300;
const MAX_NAME: usize = 200;
/// How much is shown of a whole message, in bytes.
pub(crate) const MAX_MESSAGE: usize = 64 * 1024;

#[derive(Clone, Debug)]
pub struct Signature {
    /// At most [`MAX_NAME`] characters, and so is `email`.
    pub name: String,
    pub email: String,
    /// Seconds since the Unix epoch.
    pub time: i64,
}

#[derive(Clone, Debug)]
pub struct CommitSummary {
    pub id: Oid,
    /// The first line of the message, at most [`MAX_SUBJECT`] characters.
    pub summary: String,
    pub author: Signature,
}

impl CommitSummary {
    pub fn short_id(&self) -> String {
        short(self.id)
    }
}

#[derive(Clone, Debug)]
pub struct CommitDetail {
    pub commit: CommitSummary,
    /// The whole message; if it's longer than [`MAX_MESSAGE`], the start of
    /// it and `…`.
    pub message: String,
    pub committer: Signature,
    pub parents: Vec<Oid>,
}

impl CommitDetail {
    /// The message after its first line. If that's too long to be shown
    /// whole as the [`summary`](CommitSummary::summary), what's missing
    /// there comes first.
    pub fn body(&self) -> String {
        let (line, rest) = self.message.split_once('\n').unwrap_or((&self.message, ""));
        let (line, rest) = (line.trim(), rest.trim());
        match line.char_indices().nth(MAX_SUBJECT) {
            None => rest.to_owned(),
            Some((end, _)) if rest.is_empty() => format!("…{}", &line[end..]),
            Some((end, _)) => format!("…{}\n\n{rest}", &line[end..]),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EntryKind {
    Dir,
    File,
    Executable,
    Symlink,
    Submodule,
}

#[derive(Clone, Debug)]
pub struct TreeEntry {
    pub name: String,
    pub kind: EntryKind,
    pub id: Oid,
}

#[derive(Clone, Debug)]
pub struct RefInfo {
    /// Short name, e.g. `main` or `v1.0`.
    pub name: String,
    pub commit: CommitSummary,
}

#[derive(Default)]
struct NameWalk {
    found: HashMap<String, Oid>,
    /// Entries attributed to merges, to confirm with `git log -1`.
    recheck: Vec<String>,
    /// Every entry name any walked commit changed.
    touched: HashSet<String>,
    complete: bool,
}

/// The result of splitting a URL tail like `feature/x/src/lib.rs` into a
/// revision and a path inside the tree.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Resolved {
    pub rev: String,
    pub commit: Oid,
    pub path: String,
}

pub struct Blob {
    pub id: Oid,
    pub data: Vec<u8>,
    pub binary: bool,
}

/// A file in a tree: which blob it is and how large, without its content.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BlobInfo {
    pub id: Oid,
    pub size: usize,
}

/// Branches and tags by name, newest commit first. See
/// [`GitRepo::ref_names`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RefNames {
    pub branches: Vec<String>,
    pub tags: Vec<String>,
}

/// History further down than this is listed by `git log`: it reads the
/// commit-graph, while libgit2 parses every commit it skips (about 8 µs
/// each, so 0.6 s for the last page of an 80,000-commit history, where git
/// takes 40 ms). Nearer the top, libgit2 is faster than starting git.
const LIBGIT2_MAX_SKIP: usize = 1000;

pub(crate) fn short(id: Oid) -> String {
    let mut s = id.to_string();
    s.truncate(10);
    s
}

/// What `commit` has in `bytes`, as text: UTF-8, or what the commit says it
/// is, as old ones can.
fn decode<'a>(commit: &git2::Commit<'_>, bytes: &'a [u8]) -> Cow<'a, str> {
    let encoding = commit.message_encoding().ok().flatten().and_then(|name| encoding_rs::Encoding::for_label(name.as_bytes()));
    match encoding.filter(|e| e.is_ascii_compatible()) {
        Some(encoding) => encoding.decode_without_bom_handling(bytes).0,
        None => String::from_utf8_lossy(bytes),
    }
}

/// `text` if it has at most `max` characters, or that many and `…`.
pub(crate) fn shorten(text: &str, max: usize) -> String {
    match text.char_indices().nth(max) {
        Some((end, _)) => format!("{}…", &text[..end]),
        None => text.to_owned(),
    }
}

/// [`shorten`]s a commit's first line, as git prints it.
pub(crate) fn shorten_subject(subject: &str) -> String {
    shorten(subject.trim(), MAX_SUBJECT)
}

/// [`shorten`]s a name or an address.
pub(crate) fn shorten_name(name: &str) -> String {
    shorten(name, MAX_NAME)
}

/// [`shorten`]s what `commit` has in `bytes`, reading no more than it takes.
fn beginning(commit: &git2::Commit<'_>, bytes: &[u8], max: usize) -> String {
    // No character has more than four bytes.
    shorten(&decode(commit, &bytes[..bytes.len().min(4 * (max + 1))]), max)
}

fn signature(commit: &git2::Commit<'_>, sig: &git2::Signature<'_>) -> Signature {
    Signature {
        name: beginning(commit, sig.name_bytes(), MAX_NAME),
        email: beginning(commit, sig.email_bytes(), MAX_NAME),
        time: sig.when().seconds(),
    }
}

pub(crate) fn summarize(commit: &git2::Commit<'_>) -> CommitSummary {
    let line = commit.message_bytes().split(|&b| b == b'\n').next().unwrap_or_default();
    CommitSummary {
        id: commit.id(),
        summary: beginning(commit, line.trim_ascii(), MAX_SUBJECT),
        author: signature(commit, &commit.author()),
    }
}

const MAX_TREE_DEPTH: usize = 64;
const GIT_READ_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);
const MAX_LOG_STDOUT: usize = 16 * 1024 * 1024;
const MAX_LOG_STDERR: usize = 256 * 1024;
const MAX_WALK_RECORD_BYTES: usize = 1024 * 1024;

/// The commits `git log` lists from `start`, limited to `path` (if not
/// empty) and to commits whose author's address is `author` (if given, with
/// the setting for the [`mailmap`](GitRepo::mailmap)).
fn git_log(git_dir: &Path, start: Oid, path: &str, author: Option<(&str, &str)>, skip: usize, limit: usize) -> Result<Vec<Oid>> {
    let mut cmd = crate::command();
    // By default git reads the mailmap for every log, and it can be large.
    let mailmap = author.map_or("log.mailmap=false", |(_, mailmap)| mailmap);
    cmd.arg("--git-dir")
        .arg(git_dir)
        .args(["-c", "log.showSignature=false", "-c", mailmap, "log", "--no-color"])
        // Only the ids: a commit's texts can be of any length.
        .arg("--format=%H")
        .arg(format!("--skip={skip}"))
        .arg(format!("--max-count={limit}"));
    if let Some((email, _)) = author {
        // A fixed string, not a pattern; the brackets make it the whole
        // address rather than part of one.
        cmd.arg("--fixed-strings").arg(format!("--author=<{email}>"));
    }
    cmd.arg(start.to_string())
        .arg("--")
        .args((!path.is_empty()).then_some(path))
        // Paths are literal, never pathspec magic like `:(glob)`.
        .env("GIT_LITERAL_PATHSPECS", "1");
    let out = crate::run_bounded(&mut cmd, GIT_READ_TIMEOUT, MAX_LOG_STDOUT, MAX_LOG_STDERR)?;
    if !out.status.success() {
        return Err(Error::Other(format!(
            "git log: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }
    String::from_utf8_lossy(&out.stdout).lines().map(|id| Ok(Oid::from_str(id)?)).collect()
}

fn entry_kind(entry: &git2::TreeEntry<'_>) -> EntryKind {
    match entry.filemode() {
        0o040000 => EntryKind::Dir,
        0o100755 => EntryKind::Executable,
        0o120000 => EntryKind::Symlink,
        0o160000 => EntryKind::Submodule,
        _ => EntryKind::File,
    }
}

/// Opens the bare repository at `path`, with [`configure_libgit2`] done.
pub(crate) fn open_bare(path: &Path) -> Result<Repository> {
    configure_libgit2();
    Ok(Repository::open_bare(path)?)
}

/// libgit2's settings for the whole process. Call it before anything that
/// opens or creates a repository: they may only be made while no other
/// thread reads objects.
pub(crate) fn configure_libgit2() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        // By default libgit2 hashes every object it reads, to compare with
        // the id it was asked for. git doesn't, and nothing is gained
        // here: objects are checked as they arrive (`receive.fsckObjects`
        // and its siblings), and damage on disk fails to decompress.
        // Without it, reading files and walking history take 20-35% less.
        // SAFETY: no thread reads objects yet. Whoever opens a repository
        // comes through here first, and waits until this is done.
        unsafe { git2::opts::strict_hash_verification(false) };
    });
}

impl GitRepo {
    pub fn open(path: &Path) -> Result<Self> {
        Ok(Self { repo: open_bare(path)?, also: None })
    }

    /// Opens the repository git runs in (`GIT_DIR`), seeing the objects of
    /// a push in progress (`GIT_QUARANTINE_PATH` alternates): for hooks.
    pub fn open_from_env() -> Result<Self> {
        configure_libgit2();
        Ok(Self { repo: Repository::open_from_env()?, also: None })
    }

    /// Opens `path` so it can also read the objects of the repository at
    /// `other` (e.g. a fork), for comparing across repositories without
    /// copying anything. Only this handle sees them; nothing is written.
    pub fn open_with(path: &Path, other: &Path) -> Result<Self> {
        let repo = open_bare(path)?;
        repo.odb()?.add_disk_alternate(&other.join("objects").to_string_lossy())?;
        Ok(Self { repo, also: Some(other.to_owned()) })
    }

    /// `git` for this repository, which sees the same objects as this
    /// handle does.
    pub(crate) fn command(&self) -> std::process::Command {
        let mut cmd = crate::command();
        cmd.arg("--git-dir").arg(self.repo.path());
        if let Some(also) = &self.also {
            // A list with `:` between the folders, unless they're quoted.
            let mut quoted = b"\"".to_vec();
            for &b in also.join("objects").as_os_str().as_encoded_bytes() {
                if matches!(b, b'"' | b'\\') {
                    quoted.push(b'\\');
                }
                quoted.push(b);
            }
            quoted.push(b'"');
            // SAFETY: what the path was encoded as, with ASCII added.
            let quoted = unsafe { std::ffi::OsString::from_encoded_bytes_unchecked(quoted) };
            cmd.env("GIT_ALTERNATE_OBJECT_DIRECTORIES", quoted);
        }
        cmd
    }

    pub fn has_branches(&self) -> Result<bool> {
        Ok(self.repo.branches(Some(git2::BranchType::Local))?.next().is_some())
    }

    /// The branch HEAD points at, falling back to any existing branch when
    /// HEAD is unborn (e.g. the first push was not to `main`).
    pub fn default_branch(&self) -> Result<Option<String>> {
        if let Ok(head) = self.repo.find_reference("HEAD")
            && let Ok(Some(target)) = head.symbolic_target()
            && let Some(name) = target.strip_prefix("refs/heads/")
            && self.repo.find_reference(target).is_ok()
        {
            return Ok(Some(name.to_owned()));
        }
        Ok(self.branch_names()?.into_iter().next())
    }

    /// The branch HEAD names, also before it has any commits.
    pub fn head_branch(&self) -> Option<String> {
        let head = self.repo.find_reference("HEAD").ok()?;
        head.symbolic_target().ok()??.strip_prefix("refs/heads/").map(str::to_owned)
    }

    /// Splits `rest` (after e.g. `/edit/` in a URL) into the longest prefix
    /// that names a branch, its tip and the remaining path.
    pub fn resolve_branch_path(&self, rest: &str) -> Option<(String, Oid, String)> {
        let segments: Vec<&str> = rest.trim_matches('/').split('/').collect();
        (1..=segments.len()).rev().find_map(|i| {
            let branch = segments[..i].join("/");
            let tip = self.branch_tip(&branch)?;
            Some((branch, tip, segments[i..].join("/")))
        })
    }

    fn branch_names(&self) -> Result<Vec<String>> {
        let mut names = Vec::new();
        for branch in self.repo.branches(Some(git2::BranchType::Local))? {
            let (branch, _) = branch?;
            // Names that aren't UTF-8 can't be shown or linked to.
            if let Ok(name) = branch.name() {
                names.push(name.to_owned());
            }
        }
        // Prefer conventional names when picking a fallback default.
        names.sort_by_key(|n| (n != "main" && n != "master", n.clone()));
        Ok(names)
    }

    /// Resolves a branch, tag or (abbreviated) commit hash to a commit.
    pub fn resolve_rev(&self, rev: &str) -> Option<Oid> {
        if rev.is_empty() || rev.starts_with('-') {
            return None;
        }
        for prefix in ["refs/heads/", "refs/tags/"] {
            if let Ok(r) = self.repo.find_reference(&format!("{prefix}{rev}"))
                && let Ok(commit) = r.peel_to_commit()
            {
                return Some(commit.id());
            }
        }
        // Only accept hex here: rev-parse syntax (`@{-1}`, `:/foo`, ...) is
        // not something URLs should be able to trigger, and fewer than 7
        // hex characters is prone to collisions.
        if (7..=40).contains(&rev.len()) && rev.bytes().all(|b| b.is_ascii_hexdigit()) {
            let obj = self.repo.revparse_single(rev).ok()?;
            return obj.peel_to_commit().ok().map(|c| c.id());
        }
        None
    }

    /// Splits `rest` (everything after `/tree/` in a URL) into the longest
    /// prefix that names a revision and the remaining path. This lets branch
    /// names contain slashes without any special URL syntax.
    pub fn resolve_rev_path(&self, rest: &str) -> Option<Resolved> {
        let rest = rest.trim_matches('/');
        let segments: Vec<&str> = rest.split('/').collect();
        if segments.len() > MAX_TREE_DEPTH {
            return None;
        }
        (1..=segments.len()).rev().find_map(|i| {
            let rev = segments[..i].join("/");
            let commit = self.resolve_rev(&rev)?;
            Some(Resolved {
                rev,
                commit,
                path: segments[i..].join("/"),
            })
        })
    }

    pub fn commit_summary(&self, id: Oid) -> Result<CommitSummary> {
        Ok(summarize(&self.repo.find_commit(id)?))
    }

    /// [`commit_summary`](Self::commit_summary) for the commits of many
    /// things, the files of a folder, say. Many can have the same one, so
    /// each is read once.
    pub fn commit_summaries<K: Eq + Hash>(&self, commits: impl IntoIterator<Item = (K, Oid)>) -> Result<HashMap<K, CommitSummary>> {
        let mut read: HashMap<Oid, CommitSummary> = HashMap::new();
        let mut summary = |id| match read.entry(id) {
            Entry::Occupied(known) => Ok(known.get().clone()),
            Entry::Vacant(new) => Ok::<_, Error>(new.insert(self.commit_summary(id)?).clone()),
        };
        commits.into_iter().map(|(of, id)| Ok((of, summary(id)?))).collect()
    }

    pub fn commit_detail(&self, id: Oid) -> Result<CommitDetail> {
        let commit = self.repo.find_commit(id)?;
        let bytes = commit.message_bytes().trim_ascii_end();
        let message = match bytes.get(..MAX_MESSAGE) {
            // Without half a character at the end.
            Some(start) if bytes.len() > MAX_MESSAGE => format!("{}…", decode(&commit, start).trim_end_matches('\u{fffd}')),
            _ => decode(&commit, bytes).into_owned(),
        };
        Ok(CommitDetail {
            commit: summarize(&commit),
            message,
            committer: signature(&commit, &commit.committer()),
            parents: commit.parent_ids().collect(),
        })
    }

    /// The git setting for reading names and addresses through the
    /// `.mailmap` of `commit`, unless it's too large for one: git reads all
    /// of it each time.
    pub(crate) fn mailmap(&self, commit: Oid) -> Result<String> {
        const MAX_MAILMAP: usize = 256 * 1024;
        Ok(match self.blob_info(commit, ".mailmap")? {
            Some(file) if file.size <= MAX_MAILMAP => format!("mailmap.blob={}", file.id),
            _ => "mailmap.blob=".to_owned(),
        })
    }

    fn subtree<'r>(&'r self, commit: Oid, path: &str) -> Result<Option<Tree<'r>>> {
        let root = self.repo.find_commit(commit)?.tree()?;
        if path.is_empty() {
            return Ok(Some(root));
        }
        if path.split('/').filter(|s| !s.is_empty()).count() > MAX_TREE_DEPTH {
            return Ok(None);
        }
        let Ok(entry) = root.get_path(Path::new(path)) else {
            return Ok(None);
        };
        if entry.kind() != Some(ObjectType::Tree) {
            return Ok(None);
        }
        Ok(Some(self.repo.find_tree(entry.id())?))
    }

    pub fn is_dir(&self, commit: Oid, path: &str) -> Result<bool> {
        Ok(self.subtree(commit, path)?.is_some())
    }

    /// Lists a directory: directories first, then files, case-insensitively.
    /// Returns `None` if `path` is not a directory.
    pub fn tree(&self, commit: Oid, path: &str) -> Result<Option<Vec<TreeEntry>>> {
        let Some(tree) = self.subtree(commit, path)? else {
            return Ok(None);
        };
        let mut entries: Vec<TreeEntry> = tree
            .iter()
            .map(|e| TreeEntry {
                name: String::from_utf8_lossy(e.name_bytes()).into_owned(),
                kind: entry_kind(&e),
                id: e.id(),
            })
            .collect();
        entries.sort_by_cached_key(|e| (e.kind != EntryKind::Dir, e.name.to_lowercase()));
        Ok(Some(entries))
    }

    /// The file at `path` and its size, read from the object's header:
    /// nothing of its content is loaded. `None` if there's no file there.
    pub fn blob_info(&self, commit: Oid, path: &str) -> Result<Option<BlobInfo>> {
        if path.split('/').filter(|s| !s.is_empty()).count() > MAX_TREE_DEPTH {
            return Ok(None);
        }
        let tree = self.repo.find_commit(commit)?.tree()?;
        let Ok(entry) = tree.get_path(Path::new(path)) else {
            return Ok(None);
        };
        if entry.kind() != Some(ObjectType::Blob) {
            return Ok(None);
        }
        let (size, _) = self.repo.odb()?.read_header(entry.id())?;
        Ok(Some(BlobInfo { id: entry.id(), size }))
    }

    /// The file at `path`, if there's one of at most `max` bytes. A larger
    /// one isn't read: files in a repository can be gigabytes, and reading
    /// one holds all of it in memory (twice, while it's copied).
    pub fn blob(&self, commit: Oid, path: &str, max: usize) -> Result<Option<Blob>> {
        match self.blob_info(commit, path)? {
            Some(info) if info.size <= max => self.read_blob(info.id).map(Some),
            _ => Ok(None),
        }
    }

    /// Reads a whole blob into memory: check its size first
    /// ([`blob_info`](Self::blob_info)).
    pub fn read_blob(&self, id: Oid) -> Result<Blob> {
        let blob = self.repo.find_blob(id)?;
        Ok(Blob {
            id: blob.id(),
            binary: blob.is_binary(),
            data: blob.content().to_vec(),
        })
    }

    /// History starting at `start`, optionally limited to commits that
    /// changed `path` (with git's default history simplification).
    /// Like [`log`](Self::log), but only commits authored by the address
    /// `email`.
    pub fn log_by(&self, start: Oid, path: &str, email: &str, skip: usize, limit: usize) -> Result<Vec<CommitSummary>> {
        let mailmap = self.mailmap(start)?;
        self.listed(git_log(self.repo.path(), start, path, Some((email, &mailmap)), skip, limit)?)
    }

    fn listed(&self, ids: Vec<Oid>) -> Result<Vec<CommitSummary>> {
        ids.into_iter().map(|id| self.commit_summary(id)).collect()
    }

    pub fn log(
        &self,
        start: Oid,
        path: &str,
        skip: usize,
        limit: usize,
    ) -> Result<Vec<CommitSummary>> {
        self.log_from(start, path, skip, limit, LIBGIT2_MAX_SKIP)
    }

    /// [`log`](Self::log), walking with libgit2 while `skip` is at most
    /// `libgit2_max_skip`.
    fn log_from(&self, start: Oid, path: &str, skip: usize, limit: usize, libgit2_max_skip: usize) -> Result<Vec<CommitSummary>> {
        if !path.is_empty() {
            return self.log_path(start, path, skip, limit);
        }
        if skip > libgit2_max_skip {
            return self.listed(git_log(self.repo.path(), start, "", None, skip, limit)?);
        }
        let mut walk = self.repo.revwalk()?;
        // Not `Sort::TIME`: any explicit sorting makes libgit2 walk the
        // entire history up front. The default order is lazy and, like
        // `git log`, never emits a parent before its children.
        walk.set_sorting(Sort::NONE)?;
        walk.push(start)?;
        walk.skip(skip)
            .take(limit)
            .map(|id| Ok(summarize(&self.repo.find_commit(id?)?)))
            .collect()
    }

    /// Path-limited history via `git log`, which uses the changed-path Bloom
    /// filters in the commit-graph to skip commits without diffing trees.
    /// On large repositories this is two orders of magnitude faster than
    /// walking with libgit2.
    fn log_path(&self, start: Oid, path: &str, skip: usize, limit: usize) -> Result<Vec<CommitSummary>> {
        self.listed(git_log(self.repo.path(), start, path, None, skip, limit)?)
    }

    /// For each entry of directory `path` at `commit`, finds the most recent
    /// commit that changed it, like `git log -1 -- <path>/<entry>` would,
    /// but with one history walk for the whole directory.
    ///
    /// The walk is `git log --name-only`, streamed and stopped as soon as
    /// every entry is resolved. For subdirectories git skips unrelated
    /// commits using the commit-graph's changed-path Bloom filters. Merges
    /// count when they differ from every parent (`-c`). Each attribution is
    /// checked against the entry's current object id, so a change on a side
    /// branch that a merge discarded is not reported.
    ///
    /// That is exact for files. A directory, however, can differ from every
    /// parent of a merge even though each file inside it matches one of
    /// them; only git's per-path history simplification gets those right.
    /// Directories the walk doesn't settle are therefore looked up with
    /// `git log -1 -- <dir>` (cheap thanks to the Bloom filters), in
    /// parallel, once all files are resolved. So are entries attributed to
    /// a merge: when the same change reached history through several merges
    /// (e.g. into `master` and a maintenance branch), git prefers the
    /// first-parent line, which a date-ordered walk can't tell.
    ///
    /// At most `max_commits` commits are read; if that is not enough, the
    /// entries found so far are returned with `false`.
    pub fn last_commits(
        &self,
        commit: Oid,
        path: &str,
        max_commits: usize,
    ) -> Result<(HashMap<String, CommitSummary>, bool)> {
        let Some(mut pending) = self.dir_entries(commit, path)? else {
            return Ok((HashMap::new(), true));
        };
        let walk = self.walk_names(&[commit.to_string()], path, &mut pending, Some(max_commits))?;
        let mut found = walk.found;
        if walk.complete {
            let mut rest: Vec<String> = pending.into_keys().collect();
            rest.extend(walk.recheck);
            found.extend(self.lookup_paths(commit, path, &rest)?);
        }
        Ok((self.commit_summaries(found)?, walk.complete))
    }

    /// Like [`last_commits`](Self::last_commits), but starting from a known
    /// result `base` (entry name → commit) for an ancestor `base_commit`.
    /// Only the commits in `base_commit..commit` are walked; entries they
    /// didn't touch keep their previous answer. After a push that is a
    /// handful of commits instead of the whole history.
    ///
    /// Returns `None` if `base_commit` isn't an ancestor or the range has
    /// more than `max_commits` commits.
    pub fn last_commits_since(
        &self,
        commit: Oid,
        path: &str,
        base_commit: Oid,
        base: &HashMap<String, Oid>,
        max_commits: usize,
    ) -> Result<Option<HashMap<String, CommitSummary>>> {
        if commit != base_commit && !self.repo.graph_descendant_of(commit, base_commit)? {
            return Ok(None);
        }
        let Some(mut pending) = self.dir_entries(commit, path)? else {
            return Ok(Some(HashMap::new()));
        };
        let range = [commit.to_string(), format!("^{base_commit}")];
        let walk = self.walk_names(&range, path, &mut pending, Some(max_commits))?;
        if !walk.complete {
            return Ok(None);
        }
        let mut found = walk.found;
        let base_entries = self.dir_entries(base_commit, path)?.unwrap_or_default();
        let mut rest = walk.recheck;
        for (name, (id, _)) in pending {
            let unchanged = !walk.touched.contains(&name)
                && base_entries.get(&name).is_some_and(|(base_id, _)| *base_id == id);
            match base.get(&name) {
                Some(c) if unchanged => {
                    found.insert(name, *c);
                }
                _ => rest.push(name),
            }
        }
        found.extend(self.lookup_paths(commit, path, &rest)?);
        self.commit_summaries(found).map(Some)
    }

    /// Entries of directory `path`: name → (object id, is a directory).
    fn dir_entries(&self, commit: Oid, path: &str) -> Result<Option<HashMap<String, (Oid, bool)>>> {
        let Some(tree) = self.subtree(commit, path)? else {
            return Ok(None);
        };
        Ok(Some(
            tree.iter()
                .map(|e| {
                    let name = String::from_utf8_lossy(e.name_bytes()).into_owned();
                    (name, (e.id(), e.kind() == Some(ObjectType::Tree)))
                })
                .collect(),
        ))
    }

    /// Streams `git log --name-only` over `revs`, attributing entries of
    /// `pending` (removing them) to the first commit that produced their
    /// current content. Stops once no files are pending, or after
    /// `max_commits` (then `complete` is false).
    fn walk_names(
        &self,
        revs: &[String],
        path: &str,
        pending: &mut HashMap<String, (Oid, bool)>,
        max_commits: Option<usize>,
    ) -> Result<NameWalk> {
        let files_pending = |p: &HashMap<String, (Oid, bool)>| p.values().any(|(_, dir)| !dir);
        let mut cmd = crate::command();
        cmd.arg("--git-dir")
            .arg(self.repo.path())
            .args(["-c", "log.showSignature=false", "-c", "log.mailmap=false", "log", "--no-color", "-z"])
            .args(["--name-only", "--no-renames", "-c"])
            .arg("--format=%x01%P%x1f%H")
            .args(revs)
            .env("GIT_LITERAL_PATHSPECS", "1")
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
        let mut guard = crate::ChildGuard::new(cmd.spawn()?);
        let stdout = guard.child_mut().expect("child").stdout.take().expect("piped");
        let prefix = if path.is_empty() { String::new() } else { format!("{path}/") };

        let mut walk = NameWalk {
            complete: true,
            ..NameWalk::default()
        };
        let deadline = std::time::Instant::now() + GIT_READ_TIMEOUT;
        let mut reader = BufReader::new(stdout);
        let mut token = Vec::new();
        // The commit whose names come next, whether it's a merge, and its
        // version of the directory, once that's needed.
        let mut current: Option<(Oid, bool)> = None;
        let mut directory: Option<Option<Tree<'_>>> = None;
        let mut read_commits = 0;
        loop {
            if std::time::Instant::now() > deadline {
                walk.complete = false;
                break;
            }
            token.clear();
            let mut limited = std::io::Read::take(&mut reader, (MAX_WALK_RECORD_BYTES + 1) as u64);
            if limited.read_until(0, &mut token)? == 0 {
                break;
            }
            if token.len() > MAX_WALK_RECORD_BYTES {
                walk.complete = false;
                break;
            }
            if token.last() == Some(&0) {
                token.pop();
            }
            let t = token.strip_prefix(b"\n").unwrap_or(&token);
            if let Some(header) = t.strip_prefix(b"\x01") {
                if !files_pending(pending) {
                    break;
                }
                if max_commits == Some(read_commits) {
                    walk.complete = false;
                    break;
                }
                read_commits += 1;
                current = header.iter().position(|&b| b == 0x1f).and_then(|i| {
                    let is_merge = header[..i].contains(&b' ');
                    Some((Oid::from_str(std::str::from_utf8(&header[i + 1..]).ok()?).ok()?, is_merge))
                });
                directory = None;
                continue;
            }
            let Some((c, is_merge)) = current else { continue };
            let changed = String::from_utf8_lossy(t);
            let Some(name) = changed
                .strip_prefix(prefix.as_str())
                .and_then(|rest| rest.split('/').next())
            else {
                continue;
            };
            if !walk.touched.contains(name) {
                walk.touched.insert(name.to_owned());
            }
            if let Some((target, _)) = pending.get(name)
                && let Some(tree) = directory.get_or_insert_with(|| self.subtree(c, path).ok().flatten())
                && tree.get_name(name).is_some_and(|e| e.id() == *target)
            {
                pending.remove(name);
                if is_merge {
                    walk.recheck.push(name.to_owned());
                }
                walk.found.insert(name.to_owned(), c);
            }
        }
        // Stop git early if we have what we need (or timed out).
        guard.kill();
        Ok(walk)
    }

    /// `git log -1 -- <path>/<name>` for each name, eight at a time.
    fn lookup_paths(&self, commit: Oid, path: &str, names: &[String]) -> Result<Vec<(String, Oid)>> {
        if names.is_empty() {
            return Ok(Vec::new());
        }
        let git_dir = self.repo.path();
        let prefix = if path.is_empty() { String::new() } else { format!("{path}/") };
        let lookups = std::thread::scope(|scope| {
            let workers: Vec<_> = names
                .chunks(names.len().div_ceil(8))
                .map(|names| {
                    let prefix = &prefix;
                    scope.spawn(move || {
                        names
                            .iter()
                            .map(|n| {
                                let latest = git_log(git_dir, commit, &format!("{prefix}{n}"), None, 0, 1)?;
                                Ok(latest.into_iter().next().map(|c| (n.clone(), c)))
                            })
                            .collect::<Result<Vec<_>>>()
                    })
                })
                .collect();
            workers
                .into_iter()
                .map(|w| w.join().unwrap_or_else(|_| Err(Error::Other("lookup thread panicked".into()))))
                .collect::<Result<Vec<_>>>()
        })?;
        Ok(lookups.into_iter().flatten().flatten().collect())
    }


    /// The names of all branches and tags with what they point at (a
    /// commit, or a tag object), read from the refs alone: no object is
    /// loaded. Cheap enough for every page, and it changes exactly when
    /// [`ref_names`](Self::ref_names) does, so it serves as the key to
    /// cache that under.
    pub fn ref_targets(&self) -> Result<Vec<(String, Oid)>> {
        let mut out = Vec::new();
        for glob in ["refs/heads/*", "refs/tags/*"] {
            for r in self.repo.references_glob(glob)? {
                let r = r?;
                // A ref that names another ref: what that one points at.
                if let Some(target) = r.target().or_else(|| r.resolve().ok()?.target()) {
                    out.push((String::from_utf8_lossy(r.name_bytes()).into_owned(), target));
                }
            }
        }
        out.sort();
        Ok(out)
    }

    /// Branch and tag names, newest commit first, for choosing between
    /// them. Reads every ref's commit to order them: 15 ms for a thousand
    /// tags, so callers showing this on every page keep it (see
    /// [`ref_targets`](Self::ref_targets)).
    pub fn ref_names(&self) -> Result<RefNames> {
        let names = |refs: Vec<RefInfo>| refs.into_iter().map(|r| r.name).collect();
        Ok(RefNames { branches: names(self.branches()?), tags: names(self.tags()?) })
    }

    pub fn branches(&self) -> Result<Vec<RefInfo>> {
        self.refs("refs/heads/*")
    }

    pub fn tags(&self) -> Result<Vec<RefInfo>> {
        self.refs("refs/tags/*")
    }

    /// References under `glob`, newest commit first.
    fn refs(&self, glob: &str) -> Result<Vec<RefInfo>> {
        let mut out = Vec::new();
        // Many can point at the same commit.
        let mut read: HashMap<Oid, Option<CommitSummary>> = HashMap::new();
        for r in self.repo.references_glob(glob)? {
            let r = r?;
            let summary = || r.peel_to_commit().ok().map(|c| summarize(&c));
            let commit = match r.target() {
                Some(target) => read.entry(target).or_insert_with(summary).clone(),
                None => summary(),
            };
            // Not e.g. a tag pointing at a tree.
            if let Some(commit) = commit {
                out.push(RefInfo { name: String::from_utf8_lossy(r.shorthand_bytes()).into_owned(), commit });
            }
        }
        out.sort_by_key(|r| std::cmp::Reverse(r.commit.author.time));
        Ok(out)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::process::Command;

    /// Creates a non-bare scratch repository and returns a helper to commit
    /// into it with deterministic timestamps.
    pub struct Scratch {
        pub dir: tempfile::TempDir,
        clock: std::cell::Cell<i64>,
    }

    impl Scratch {
        pub fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let s = Self {
                dir,
                clock: 1_700_000_000.into(),
            };
            s.git(&["init", "-q", "-b", "main"]);
            s
        }

        pub fn git(&self, args: &[&str]) -> String {
            let t = self.clock.get();
            let out = Command::new("git")
                .args(args)
                .current_dir(self.dir.path())
                .env("GIT_AUTHOR_NAME", "Ada")
                .env("GIT_AUTHOR_EMAIL", "ada@example.com")
                .env("GIT_COMMITTER_NAME", "Ada")
                .env("GIT_COMMITTER_EMAIL", "ada@example.com")
                .env("GIT_AUTHOR_DATE", format!("{t} +0000"))
                .env("GIT_COMMITTER_DATE", format!("{t} +0000"))
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
            String::from_utf8(out.stdout).unwrap().trim().to_owned()
        }

        pub fn write(&self, path: &str, content: &str) {
            let p = self.dir.path().join(path);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, content).unwrap();
        }

        pub fn commit(&self, msg: &str) -> Oid {
            self.clock.set(self.clock.get() + 60);
            self.commit_same_second(msg)
        }

        /// Commits with the previous commit's timestamp, as happens with
        /// scripted or rebased commits.
        pub fn commit_same_second(&self, msg: &str) -> Oid {
            self.git(&["add", "-A"]);
            self.git(&["commit", "-q", "--allow-empty", "-m", msg]);
            Oid::from_str(&self.git(&["rev-parse", "HEAD"])).unwrap()
        }

        pub fn open(&self) -> GitRepo {
            GitRepo {
                repo: Repository::open(self.dir.path()).unwrap(),
                also: None,
            }
        }
    }

    /// What's shown of a commit has limits, wherever it comes from.
    #[test]
    fn long_texts() {
        let s = Scratch::new();
        s.write("a.txt", "a\n");
        s.write("dir/b.txt", "b\n");
        let message = format!("  {}\n\nThe body\n{}é\n", "ä ".repeat(4000), "long ".repeat(20_000));
        s.write(".git/message", &message);
        let name = "N".repeat(5000);
        let commit = || {
            s.git(&["add", "-A"]);
            let author = format!("--author={name} <{name}@example.com>");
            s.git(&["commit", "-q", "--allow-empty", "--cleanup=verbatim", &author, "-F", ".git/message"]);
            Oid::from_str(&s.git(&["rev-parse", "HEAD"])).unwrap()
        };
        let id = commit();
        let repo = s.open();
        let shown = |c: &CommitSummary| {
            assert_eq!(c.summary, format!("{}…", "ä ".repeat(MAX_SUBJECT / 2)));
            assert_eq!(c.author.name, format!("{}…", "N".repeat(MAX_NAME)));
            assert_eq!(c.author.email, c.author.name);
        };
        shown(&repo.commit_summary(id).unwrap());
        shown(&repo.log(id, "", 0, 1).unwrap()[0]);
        shown(&repo.log(id, "a.txt", 0, 1).unwrap()[0]);
        shown(&repo.log_from(id, "", 0, 1, 0).unwrap()[0]);
        shown(&repo.branches().unwrap()[0].commit);
        let (found, complete) = repo.last_commits(id, "", 10).unwrap();
        assert!(complete);
        shown(&found["a.txt"]);
        shown(&found["dir"]);
        let blame = repo.blame(id, "a.txt", GIT_READ_TIMEOUT).unwrap().unwrap();
        let of = &blame.commits[&id];
        assert_eq!((of.summary.chars().count(), of.author.chars().count(), of.email.chars().count()), (301, 201, 201));
        let stamps = repo.commit_stamps(id, None).unwrap();
        assert_eq!((stamps[0].name.chars().count(), stamps[0].email.chars().count()), (201, 201));

        // The commit itself: what the first line was cut at, and then the
        // rest, up to a limit.
        let detail = repo.commit_detail(id).unwrap();
        shown(&detail.commit);
        assert!(detail.message.starts_with("  ä ä ") && detail.message.ends_with("lon…"), "{:?}", &detail.message[MAX_MESSAGE - 20..]);
        assert_eq!(detail.message.len(), MAX_MESSAGE + "…".len());
        let body = detail.body();
        assert!(body.starts_with("…ä ä ä"));
        assert_eq!(body.split_once("\n\n").unwrap().0.chars().filter(|&c| c == 'ä').count(), 4000 - MAX_SUBJECT / 2);
        assert!(body.contains("ä\n\nThe body\nlong long"));

        // Half a character at the limit isn't shown.
        s.write(".git/message", &format!("Subject\n\n{}", "é".repeat(MAX_MESSAGE)));
        let detail = s.open().commit_detail(commit()).unwrap();
        assert!(detail.message.ends_with("éé…"), "{:?}", detail.message.chars().rev().take(5).collect::<String>());
        // One with only a long first line, and a common one.
        s.write(".git/message", &"x".repeat(MAX_SUBJECT + 5));
        assert_eq!(s.open().commit_detail(commit()).unwrap().body(), "…xxxxx");
        s.write(".git/message", "Subject\r\n\r\n  Body\r\nmore\n\n");
        let detail = s.open().commit_detail(commit()).unwrap();
        assert_eq!((detail.commit.summary.as_str(), detail.body().as_str()), ("Subject", "Body\r\nmore"));
        assert_eq!(detail.message, "Subject\r\n\r\n  Body\r\nmore");
    }

    #[test]
    fn other_encodings() {
        let s = Scratch::new();
        let path = s.dir.path().join("message");
        std::fs::write(&path, b"Gr\xfc\xdfe\n\nF\xfcr alle\n").unwrap();
        s.git(&["-c", "i18n.commitEncoding=ISO-8859-1", "commit", "-q", "--allow-empty", "-F", path.to_str().unwrap()]);
        let id = Oid::from_str(&s.git(&["rev-parse", "HEAD"])).unwrap();
        let detail = s.open().commit_detail(id).unwrap();
        assert_eq!((detail.commit.summary.as_str(), detail.message.as_str()), ("Grüße", "Grüße\n\nFür alle"));
        // What isn't what it says it is.
        s.git(&["-c", "i18n.commitEncoding=nonsense", "commit", "-q", "--allow-empty", "-F", path.to_str().unwrap()]);
        let id = Oid::from_str(&s.git(&["rev-parse", "HEAD"])).unwrap();
        assert_eq!(s.open().commit_summary(id).unwrap().summary, "Gr\u{fffd}\u{fffd}e");
    }

    #[test]
    fn mailmaps() {
        let s = Scratch::new();
        let first = s.commit("by ada");
        s.write(".mailmap", "Ada Lovelace <countess@example.com> <ada@example.com>\n");
        let mapped = s.commit("a mailmap");
        let repo = s.open();
        // Whose commits they are goes by the mailmap, as in the statistics.
        assert_eq!(repo.commit_stamps(mapped, None).unwrap()[1].email, "countess@example.com");
        let by = |repo: &GitRepo, tip, email| repo.log_by(tip, "", email, 0, 10).unwrap().into_iter().map(|c| c.id).collect::<Vec<_>>();
        assert_eq!(by(&repo, mapped, "countess@example.com"), [mapped, first]);
        assert_eq!(by(&repo, first, "ada@example.com"), [first]);
        // A huge one isn't used.
        s.write(".mailmap", &"Ada Lovelace <countess@example.com> <ada@example.com>\n".repeat(10_000));
        let huge = s.commit("a huge mailmap");
        let repo = s.open();
        assert_eq!(repo.commit_stamps(huge, None).unwrap()[2].email, "ada@example.com");
        assert_eq!(by(&repo, huge, "ada@example.com"), [huge, mapped, first]);
    }

    #[test]
    fn log_by_author() {
        let s = Scratch::new();
        s.write("a", "1");
        let ada = s.commit("by ada");
        s.write("b", "2");
        s.git(&["-c", "user.name=Bob", "-c", "user.email=bob@example.com", "commit", "-q", "-m", "x", "--author=Bob <bob@example.com>", "--allow-empty"]);
        s.write("a", "3");
        let ada2 = s.commit("ada again");
        let repo = s.open();
        let ids = |v: Vec<CommitSummary>| v.into_iter().map(|c| c.id).collect::<Vec<_>>();
        assert_eq!(ids(repo.log_by(ada2, "", "ada@example.com", 0, 10).unwrap()), [ada2, ada]);
        assert_eq!(ids(repo.log_by(ada2, "a", "ada@example.com", 1, 10).unwrap()), [ada]);
        assert_eq!(repo.log_by(ada2, "", "bob@example.com", 0, 10).unwrap().len(), 1);
        assert!(repo.log_by(ada2, "", "da@example.com", 0, 10).unwrap().is_empty(), "the whole address");
        assert!(repo.log_by(ada2, "", ".*", 0, 10).unwrap().is_empty(), "not a pattern");
    }

    #[test]
    fn resolves_branches_with_slashes() {
        let s = Scratch::new();
        s.write("src/lib.rs", "fn a() {}");
        let c1 = s.commit("first");
        s.git(&["branch", "feature/x"]);
        let repo = s.open();

        let r = repo.resolve_rev_path("feature/x/src/lib.rs").unwrap();
        assert_eq!(r.rev, "feature/x");
        assert_eq!(r.path, "src/lib.rs");
        assert_eq!(r.commit, c1);

        let r = repo.resolve_rev_path("main").unwrap();
        assert_eq!(r.path, "");

        let short = &c1.to_string()[..7];
        assert_eq!(repo.resolve_rev_path(&format!("{short}/src")).unwrap().commit, c1);
        assert!(repo.resolve_rev(&c1.to_string()[..6]).is_none(), "shorter than 7 hex chars");
        assert!(repo.resolve_rev_path(&format!("main/{}", "a/".repeat(70))).is_none(), "deep path");
        assert!(repo.resolve_rev_path("nope/src").is_none());
        assert!(repo.resolve_rev("HEAD~0").is_none());
    }

    #[test]
    fn last_commits_per_entry() {
        let s = Scratch::new();
        s.write("a.txt", "1");
        s.write("dir/b.txt", "1");
        let c1 = s.commit("add a and b");
        s.write("a.txt", "2");
        let c2 = s.commit("change a");
        s.write("c.txt", "1");
        let c3 = s.commit("add c");

        let repo = s.open();
        let (found, complete) = repo.last_commits(c3, "", 100).unwrap();
        assert!(complete);
        assert_eq!(found["a.txt"].id, c2);
        assert_eq!(found["dir"].id, c1);
        assert_eq!(found["c.txt"].id, c3);

        let (found, _) = repo.last_commits(c3, "dir", 100).unwrap();
        assert_eq!(found["b.txt"].id, c1);
    }

    #[test]
    fn last_commits_ignores_discarded_side_of_merge() {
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

        let (found, _) = s.open().last_commits(head, "", 100).unwrap();
        assert_eq!(found["f.txt"].id, main_change);
    }

    #[test]
    fn directory_changed_on_both_sides_of_a_merge() {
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
        let expected = Oid::from_str(&s.git(&["log", "-1", "--format=%H", "--", "dir"])).unwrap();

        let (found, complete) = s.open().last_commits(head, "", 100).unwrap();
        assert!(complete);
        // Neither branch's commit alone produced the current `dir`; the merge did.
        assert_eq!(found["dir"].id, expected);
        assert_eq!(expected, head);
    }

    #[test]
    fn incremental_last_commits_match_full_computation() {
        let s = Scratch::new();
        s.write("a.txt", "1");
        s.write("b.txt", "1");
        s.write("dir/x", "1");
        s.commit("base");
        s.write("b.txt", "2");
        let base = s.commit("change b");
        let repo = s.open();
        let (old, _) = repo.last_commits(base, "", 100).unwrap();
        let old_ids: HashMap<String, Oid> = old.iter().map(|(k, v)| (k.clone(), v.id)).collect();

        // New commits: change a file, a directory, add an entry; also a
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

        let incremental = repo.last_commits_since(head, "", base, &old_ids, 100).unwrap().unwrap();
        let (full, _) = repo.last_commits(head, "", 100).unwrap();
        let ids = |m: &HashMap<String, CommitSummary>| {
            let mut v: Vec<(String, Oid)> = m.iter().map(|(k, c)| (k.clone(), c.id)).collect();
            v.sort();
            v
        };
        assert_eq!(ids(&incremental), ids(&full));
        assert_eq!(full["b.txt"].summary, "revert b");

        // Same commit: everything is reused. Unrelated base: not usable.
        assert_eq!(repo.last_commits_since(base, "", base, &old_ids, 100).unwrap().unwrap().len(), 3);
        assert!(repo.last_commits_since(base, "", head, &old_ids, 100).unwrap().is_none());
        assert!(repo.last_commits_since(head, "", base, &old_ids, 2).unwrap().is_none());
    }

    #[test]
    fn log_with_path_filter() {
        let s = Scratch::new();
        s.write("a.txt", "1");
        let c1 = s.commit("a");
        s.write("b.txt", "1");
        s.commit("b");
        s.write("a.txt", "2");
        let c3 = s.commit("a again");

        let repo = s.open();
        let all = repo.log(c3, "", 0, 10).unwrap();
        assert_eq!(all.len(), 3);
        let ids: Vec<Oid> = repo.log(c3, "a.txt", 0, 10).unwrap().iter().map(|c| c.id).collect();
        assert_eq!(ids, vec![c3, c1]);
        assert_eq!(repo.log(c3, "", 1, 1).unwrap()[0].summary, "b");
    }

    #[test]
    fn deep_history_comes_from_git() {
        let s = Scratch::new();
        for i in 0..12 {
            s.write("a.txt", &i.to_string());
            s.commit(&format!("commit {i}"));
        }
        let repo = s.open();
        let head = Oid::from_str(&s.git(&["rev-parse", "HEAD"])).unwrap();
        let ids = |v: Vec<CommitSummary>| v.into_iter().map(|c| (c.id, c.summary, c.author.time)).collect::<Vec<_>>();
        // The same commits whichever walks, also past the end.
        for (skip, limit) in [(0, 5), (4, 3), (10, 5), (20, 5)] {
            let by_libgit2 = ids(repo.log_from(head, "", skip, limit, usize::MAX).unwrap());
            let by_git = ids(repo.log_from(head, "", skip, limit, 0).unwrap());
            assert_eq!(by_libgit2, by_git, "skip {skip}");
            assert_eq!(by_git.len(), limit.min(12usize.saturating_sub(skip)));
        }
    }

    #[test]
    fn large_files_are_not_read() {
        let s = Scratch::new();
        s.write("big.bin", &"x".repeat(5000));
        s.write("small.txt", "hi");
        let c = s.commit("files");
        let repo = s.open();
        assert_eq!(repo.blob_info(c, "big.bin").unwrap().unwrap().size, 5000);
        assert!(repo.blob(c, "big.bin", 4999).unwrap().is_none());
        assert_eq!(repo.blob(c, "big.bin", 5000).unwrap().unwrap().data.len(), 5000);
        assert_eq!(repo.blob(c, "small.txt", 4999).unwrap().unwrap().data, b"hi");
    }

    #[test]
    fn ref_names_and_targets() {
        let s = Scratch::new();
        s.write("a", "1");
        let first = s.commit("first");
        s.git(&["tag", "v1"]);
        s.git(&["tag", "-a", "v2", "-m", "annotated"]);
        s.write("a", "2");
        let second = s.commit("second");
        s.git(&["branch", "old", &first.to_string()]);
        let repo = s.open();
        let names = repo.ref_names().unwrap();
        assert_eq!(names.branches, ["main", "old"], "newest commit first");
        assert_eq!(names.tags.len(), 2);
        let targets = repo.ref_targets().unwrap();
        let of = |name: &str| targets.iter().find(|(n, _)| n == name).map(|(_, id)| *id);
        assert_eq!(of("refs/heads/main"), Some(second));
        assert_eq!(of("refs/tags/v1"), Some(first));
        assert!(of("refs/tags/v2").is_some_and(|id| id != first), "the tag object, not its commit");
        // They change when a ref moves, and only then.
        assert_eq!(targets, repo.ref_targets().unwrap());
        s.git(&["branch", "-f", "old", &second.to_string()]);
        assert_ne!(targets, s.open().ref_targets().unwrap());
        // A branch that names another one counts too.
        s.git(&["symbolic-ref", "refs/heads/alias", "refs/heads/old"]);
        let with_alias = s.open().ref_targets().unwrap();
        assert!(with_alias.contains(&("refs/heads/alias".to_owned(), second)), "{with_alias:?}");
        assert_eq!(s.open().ref_names().unwrap().branches.len(), 3);
    }

    #[test]
    fn equal_timestamps_keep_children_before_parents() {
        let s = Scratch::new();
        s.write("a.txt", "1");
        let c1 = s.commit("one");
        s.write("a.txt", "2");
        let c2 = s.commit_same_second("two");
        s.write("b.txt", "1");
        let c3 = s.commit_same_second("three");

        let repo = s.open();
        let ids: Vec<Oid> = repo.log(c3, "", 0, 10).unwrap().iter().map(|c| c.id).collect();
        assert_eq!(ids, [c3, c2, c1]);
        assert_eq!(repo.log(c3, "a.txt", 0, 1).unwrap()[0].id, c2);
        assert_eq!(repo.last_commits(c3, "", 100).unwrap().0["a.txt"].id, c2);

        // A budget too small to reach the first commit leaves entries out.
        let (partial, complete) = repo.last_commits(c3, "", 1).unwrap();
        assert!(!complete);
        assert!(!partial.contains_key("a.txt"));
    }

    #[test]
    fn path_log_is_literal() {
        let s = Scratch::new();
        s.write("a b*.txt", "1");
        let c1 = s.commit("glob-looking name");
        s.write("a bc.txt", "1");
        let c2 = s.commit("would match the glob");
        let repo = s.open();
        let ids: Vec<Oid> = repo.log(c2, "a b*.txt", 0, 10).unwrap().iter().map(|c| c.id).collect();
        assert_eq!(ids, [c1]);
        assert!(repo.log(c2, "missing", 0, 10).unwrap().is_empty());
    }

    #[test]
    fn tree_sorting_and_default_branch() {
        let s = Scratch::new();
        s.write("Zeta.txt", "");
        s.write("alpha.txt", "");
        s.write("src/x.rs", "");
        let c = s.commit("files");
        let repo = s.open();
        let names: Vec<String> = repo.tree(c, "").unwrap().unwrap().into_iter().map(|e| e.name).collect();
        assert_eq!(names, ["src", "alpha.txt", "Zeta.txt"]);
        assert!(repo.tree(c, "alpha.txt").unwrap().is_none());
        assert_eq!(repo.default_branch().unwrap().as_deref(), Some("main"));
        assert_eq!(repo.blob(c, "src/x.rs", 10).unwrap().unwrap().data, b"");
        // Sizes come from object headers; files over the limit aren't read.
        let info = repo.blob_info(c, "alpha.txt").unwrap().unwrap();
        assert_eq!((info.size, repo.read_blob(info.id).unwrap().data.len()), (0, 0));
        assert!(repo.blob_info(c, "src").unwrap().is_none() && repo.blob_info(c, "nope").unwrap().is_none());
    }
}
