use std::borrow::Cow;
use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::ffi::OsStr;
use std::hash::Hash;
use std::path::{Path, PathBuf};
use std::time::Duration;

use git2::{Oid, Repository, Sort};

use crate::trees::{Item, MAX_DEPTH, MAX_PATH};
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
pub(crate) const MAX_NAME: usize = 200;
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

/// The result of splitting a URL tail like `feature/x/src/lib.rs` into a
/// revision and a path inside the tree.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Resolved {
    pub rev: String,
    pub commit: Oid,
    pub path: String,
}

impl Resolved {
    /// Whether it names the commit itself rather than a branch or tag.
    pub fn by_id(&self) -> bool {
        self.commit.to_string().starts_with(&self.rev.to_ascii_lowercase())
    }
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
    /// It's a symbolic link: its content is the path of something else.
    pub is_link: bool,
}

/// Folders with more entries than this are listed in git's order, in which
/// they're stored: sorting them for each page would take too long.
const MAX_SORTED: usize = 10_000;
/// How much of an entry's name is shown, in bytes. No file system has any
/// that are longer.
const MAX_ENTRY_NAME: usize = 1024;

impl TreeEntry {
    fn of(entry: &git2::TreeEntry<'_>) -> Self {
        let name = entry.name_bytes();
        let name = match name.get(..MAX_ENTRY_NAME) {
            Some(start) if name.len() > MAX_ENTRY_NAME => format!("{}…", String::from_utf8_lossy(start)),
            _ => String::from_utf8_lossy(name).into_owned(),
        };
        Self { name, kind: entry_kind(entry.filemode()), id: entry.id() }
    }

    /// Folders first, each kind without regard to case.
    fn sort(entries: &mut [Self]) {
        entries.sort_by_cached_key(|e| (e.kind != EntryKind::Dir, e.name.to_lowercase()));
    }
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
/// is, as old ones can. What isn't UTF-8 without saying so is taken for
/// Latin-1, as git does when it makes commits.
pub(crate) fn decode<'a>(commit: &git2::Commit<'_>, bytes: &'a [u8]) -> Cow<'a, str> {
    let encoding = commit.message_encoding().ok().flatten().and_then(|name| encoding_rs::Encoding::for_label(name.as_bytes()));
    if let Some(encoding) = encoding.filter(|e| e.is_ascii_compatible()) {
        return encoding.decode_without_bom_handling(bytes).0;
    }
    if let Ok(text) = std::str::from_utf8(bytes) {
        return text.into();
    }
    let mut text = String::with_capacity(bytes.len() + bytes.len() / 8);
    for chunk in bytes.utf8_chunks() {
        text.push_str(chunk.valid());
        text.push_str(&encoding_rs::WINDOWS_1252.decode_without_bom_handling(chunk.invalid()).0);
    }
    text.into()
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
pub(crate) fn beginning(commit: &git2::Commit<'_>, bytes: &[u8], max: usize) -> String {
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

/// The path that a link at `path` means by `target`, unless it's outside.
fn from_here(path: &str, target: &str) -> Option<String> {
    if target.starts_with('/') {
        return None;
    }
    let mut names: Vec<&str> = path.split('/').collect();
    names.pop();
    for name in target.split('/') {
        match name {
            "" | "." => {}
            ".." => {
                names.pop()?;
            }
            name => names.push(name),
        }
    }
    Some(names.join("/"))
}

const GIT_READ_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_LOG_STDOUT: usize = 16 * 1024 * 1024;
const MAX_LOG_STDERR: usize = 256 * 1024;

/// The commits `git log` lists from `start`, limited to `path` (if not
/// empty) and to commits whose author's address is `author` (if given, with
/// the setting for the [`mailmap`](GitRepo::mailmap)).
pub(crate) fn git_log(
    git_dir: &Path,
    start: Oid,
    path: impl AsRef<OsStr>,
    author: Option<(&str, &str)>,
    skip: usize,
    limit: usize,
    timeout: Duration,
) -> Result<Vec<Oid>> {
    let (mut cmd, path) = (crate::command(), path.as_ref());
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
    let out = crate::run_bounded(&mut cmd, timeout, MAX_LOG_STDOUT, MAX_LOG_STDERR)?;
    if !out.status.success() {
        return Err(Error::Other(format!(
            "git log: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }
    String::from_utf8_lossy(&out.stdout).lines().map(|id| Ok(Oid::from_str(id)?)).collect()
}

/// What an entry of a folder with this mode is.
pub(crate) fn entry_kind(mode: i32) -> EntryKind {
    match mode {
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
        if segments.len() > MAX_DEPTH {
            return None;
        }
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

    /// The commit with this id, of which at least 7 characters are there:
    /// fewer are prone to collisions.
    fn commit_by_id(&self, id: &str) -> Option<Oid> {
        // Only hex: rev-parse syntax (`@{-1}`, `:/foo`, ...) is not something
        // URLs should be able to trigger.
        if !(7..=40).contains(&id.len()) || !id.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        Some(self.repo.revparse_single(id).ok()?.peel_to_commit().ok()?.id())
    }

    /// Resolves a branch, tag or (abbreviated) commit hash to a commit. As in
    /// git, a whole one is that commit also if there's a branch or tag with
    /// that name, which people could take for it.
    pub fn resolve_rev(&self, rev: &str) -> Option<Oid> {
        if rev.is_empty() || rev.starts_with('-') {
            return None;
        }
        if rev.len() == 40
            && let Some(commit) = self.commit_by_id(rev)
        {
            return Some(commit);
        }
        for prefix in ["refs/heads/", "refs/tags/"] {
            if let Ok(r) = self.repo.find_reference(&format!("{prefix}{rev}"))
                && let Ok(commit) = r.peel_to_commit()
            {
                return Some(commit.id());
            }
        }
        self.commit_by_id(rev)
    }

    /// Splits `rest` (everything after `/tree/` in a URL) into the longest
    /// prefix that names a revision and the remaining path. This lets branch
    /// names contain slashes without any special URL syntax.
    pub fn resolve_rev_path(&self, rest: &str) -> Option<Resolved> {
        let rest = rest.trim_matches('/');
        let segments: Vec<&str> = rest.split('/').collect();
        if segments.len() > MAX_DEPTH {
            return None;
        }
        // Not a branch that's called like a commit and a folder in it.
        let is_commit = segments[0].len() == 40 && self.commit_by_id(segments[0]).is_some();
        let longest = if is_commit { 1 } else { segments.len() };
        (1..=longest).rev().find_map(|i| {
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
        let message = if bytes.len() > MAX_MESSAGE {
            // Without half a character at the end.
            let within = |end: &usize| bytes[*end] & 0xc0 == 0x80;
            let end = (MAX_MESSAGE - 3..=MAX_MESSAGE).rev().find(|end| !within(end)).unwrap_or(MAX_MESSAGE);
            format!("{}…", decode(&commit, &bytes[..end]).trim_end_matches('\u{fffd}'))
        } else {
            decode(&commit, bytes).into_owned()
        };
        Ok(CommitDetail {
            commit: summarize(&commit),
            message,
            committer: signature(&commit, &commit.committer()),
            parents: commit.parent_ids().collect(),
        })
    }

    /// The `.mailmap` of `commit`, unless it's too large for one: git reads
    /// all of it each time.
    fn mailmap_file(&self, commit: Oid) -> Result<Option<Oid>> {
        const MAX_MAILMAP: usize = 256 * 1024;
        Ok(self.blob_info(commit, ".mailmap")?.filter(|file| file.size <= MAX_MAILMAP).map(|file| file.id))
    }

    /// The git setting for reading names and addresses through the
    /// `.mailmap` of `commit`.
    pub(crate) fn mailmap(&self, commit: Oid) -> Result<String> {
        Ok(self.mailmap_file(commit)?.map_or_else(|| "mailmap.blob=".to_owned(), |file| format!("mailmap.blob={file}")))
    }

    /// The address that the `.mailmap` in the file `map` has instead of
    /// `email`, whatever the name beside it.
    fn mapped(&self, map: Oid, email: &str) -> Option<String> {
        let map = git2::Mailmap::from_buffer(&String::from_utf8_lossy(self.repo.find_blob(map).ok()?.content())).ok()?;
        let who = map.resolve_signature(&git2::Signature::now("-", email).ok()?).ok()?;
        Some(who.email().ok()?.to_owned())
    }

    /// The path that git has for what's shown as `path` (see
    /// [`shown_at`](Self::shown_at)), to pass on to it.
    pub(crate) fn real_path<'a>(&self, commit: Oid, path: &'a str) -> Result<Cow<'a, OsStr>> {
        if path.contains('\u{FFFD}')
            && let Some((_, real)) = self.shown_at(self.root(commit)?, path)?
        {
            #[cfg(unix)]
            return Ok(Cow::Owned(std::os::unix::ffi::OsStringExt::from_vec(real)));
        }
        Ok(Cow::Borrowed(path.as_ref()))
    }

    /// The folder at `path`, if there's one.
    pub(crate) fn dir(&self, commit: Oid, path: &str) -> Result<Option<Oid>> {
        let at = self.shown_at(self.root(commit)?, path)?;
        Ok(at.filter(|(item, _)| item.kind() == EntryKind::Dir).map(|(item, _)| item.id))
    }

    pub fn is_dir(&self, commit: Oid, path: &str) -> Result<bool> {
        Ok(self.dir(commit, path)?.is_some())
    }

    /// What's at `path`; `None` if there's nothing.
    pub fn kind_at(&self, commit: Oid, path: &str) -> Result<Option<EntryKind>> {
        Ok(self.item_at(self.root(commit)?, path)?.map(Item::kind))
    }

    /// The entries of the folder at `path`, `take` of them after the first
    /// `skip`, and how many it has: folders first, then files, sorted by
    /// their names without regard to case (in folders with more than
    /// [`MAX_SORTED`], as git sorts them). `None` if there's no folder.
    pub fn list(&self, commit: Oid, path: &str, skip: usize, take: usize) -> Result<Option<(Vec<TreeEntry>, usize)>> {
        let Some(id) = self.dir(commit, path)? else { return Ok(None) };
        let folder = self.folder(id)?;
        let all = folder.len();
        if all <= MAX_SORTED {
            let mut entries: Vec<TreeEntry> = folder.iter().map(|e| TreeEntry::of(&e)).collect();
            TreeEntry::sort(&mut entries);
            return Ok(Some((entries.into_iter().skip(skip).take(take).collect(), all)));
        }
        let is_dir = |e: &git2::TreeEntry<'_>| entry_kind(e.filemode()) == EntryKind::Dir;
        let sorted = folder.iter().filter(is_dir).chain(folder.iter().filter(|e| !is_dir(e)));
        Ok(Some((sorted.skip(skip).take(take).map(|e| TreeEntry::of(&e)).collect(), all)))
    }

    /// The entries of the folder at `path` that are `wanted`, the first `max`
    /// of them, sorted as in a [`list`](Self::list). None if there's no
    /// folder.
    pub fn find_entries(&self, commit: Oid, path: &str, max: usize, wanted: impl Fn(&str, EntryKind) -> bool) -> Result<Vec<TreeEntry>> {
        let Some(id) = self.dir(commit, path)? else { return Ok(Vec::new()) };
        let folder = self.folder(id)?;
        let is_wanted = |e: &git2::TreeEntry<'_>| wanted(&String::from_utf8_lossy(e.name_bytes()), entry_kind(e.filemode()));
        let mut entries: Vec<TreeEntry> = folder.iter().filter(is_wanted).take(max).map(|e| TreeEntry::of(&e)).collect();
        TreeEntry::sort(&mut entries);
        Ok(entries)
    }

    /// The file at `path` and its size, read from the object's header:
    /// nothing of its content is loaded. `None` if there's no file there.
    pub fn blob_info(&self, commit: Oid, path: &str) -> Result<Option<BlobInfo>> {
        let Some((item, _)) = self.shown_at(self.root(commit)?, path)?.filter(|(item, _)| item.is_file()) else { return Ok(None) };
        Ok(Some(BlobInfo { id: item.id, size: self.blob_size(item.id)?, is_link: item.kind() == EntryKind::Symlink }))
    }

    /// Where the symbolic link at `path` leads to: the path of a file or
    /// folder of this commit. `None` if there's none, or the link leads out
    /// of the repository.
    pub fn link_target(&self, commit: Oid, path: &str) -> Result<Option<String>> {
        /// Links to links that are followed.
        const MAX_LINKS: usize = 8;
        let root = self.root(commit)?;
        let mut path = path.to_owned();
        for _ in 0..=MAX_LINKS {
            let Some((item, _)) = self.shown_at(root, &path)? else { return Ok(None) };
            if item.kind() != EntryKind::Symlink {
                return Ok(Some(path));
            }
            if self.blob_size(item.id)? > MAX_PATH {
                return Ok(None);
            }
            let link = self.repo.find_blob(item.id)?;
            let Some(target) = std::str::from_utf8(link.content()).ok().and_then(|to| from_here(&path, to)) else { return Ok(None) };
            path = target;
        }
        Ok(None)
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

    /// Like [`log`](Self::log), but only commits by whoever has the address
    /// `email`: also those with another one of theirs, if `.mailmap` says so.
    pub fn log_by(&self, start: Oid, path: &str, email: &str, skip: usize, limit: usize) -> Result<Vec<CommitSummary>> {
        // git looks for the address after replacing those in commits.
        let mapped = self.mailmap_file(start)?.and_then(|map| self.mapped(map, email));
        let author = (mapped.as_deref().unwrap_or(email), &*self.mailmap(start)?);
        self.listed(git_log(self.repo.path(), start, self.real_path(start, path)?, Some(author), skip, limit, GIT_READ_TIMEOUT)?)
    }

    fn listed(&self, ids: Vec<Oid>) -> Result<Vec<CommitSummary>> {
        ids.into_iter().map(|id| self.commit_summary(id)).collect()
    }

    /// History starting at `start`, optionally limited to commits that
    /// changed `path` (with git's default history simplification).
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
            return self.listed(git_log(self.repo.path(), start, "", None, skip, limit, GIT_READ_TIMEOUT)?);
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
        self.listed(git_log(self.repo.path(), start, self.real_path(start, path)?, None, skip, limit, GIT_READ_TIMEOUT)?)
    }

    /// The branches called `names` (or, if they're `tags`, the tags) with
    /// their commits. Those that are gone are left out.
    pub fn refs_called(&self, names: &[String], tags: bool) -> Vec<RefInfo> {
        let kind = if tags { "tags" } else { "heads" };
        let commit = |name: &String| self.repo.find_reference(&format!("refs/{kind}/{name}")).ok()?.peel_to_commit().ok();
        names.iter().filter_map(|name| Some(RefInfo { name: name.clone(), commit: summarize(&commit(name)?) })).collect()
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::Identity;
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
        shown(&repo.refs_called(&["main".to_owned()], false)[0].commit);
        let effort = crate::Effort { commits: 10, lookups: 10, until: std::time::Instant::now() + GIT_READ_TIMEOUT };
        let found = repo.last_commits(id, "", effort).unwrap().by_name;
        shown(&found["a.txt"]);
        shown(&found["dir"]);
        let blame = repo.blame(id, "a.txt", GIT_READ_TIMEOUT).unwrap().unwrap();
        let of = &blame.commits[&id];
        assert_eq!((of.summary.chars().count(), of.author.chars().count(), of.email.chars().count()), (301, 201, 201));
        let stamps = crate::stats::tests::stamps_of(&repo, id, None);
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
        assert_eq!(s.open().commit_summary(id).unwrap().summary, "Grüße");
        // Only some of it.
        let tree = s.git(&["rev-parse", "HEAD^{tree}"]);
        let raw = [format!("tree {tree}\n").as_bytes(), b"author \xc4da <a@x> 1 +0000\ncommitter A <a@x> 1 +0000\n\n\x84Gr\xc3\xbc\xdfe\x93"].concat();
        let repo = s.open();
        let id = repo.repo.odb().unwrap().write(git2::ObjectType::Commit, &raw).unwrap();
        let commit = repo.commit_summary(id).unwrap();
        assert_eq!((commit.summary.as_str(), commit.author.name.as_str()), ("„Grüße“", "Äda"));
    }

    #[test]
    fn symbolic_links() {
        let s = Scratch::new();
        s.write("docs/new.md", "New");
        let links = [
            ("README.md", "docs/new.md"),
            ("docs/old.md", "./new.md"),
            ("docs/deep/x", "..//old.md"),
            ("folder", "docs/deep/.."),
            ("top", "docs/.."),
            ("out", "../docs/new.md"),
            ("root", "/docs/new.md"),
            ("nowhere", "docs/none.md"),
            ("round", "round"),
            ("within", "folder/new.md"),
        ];
        std::fs::create_dir_all(s.dir.path().join("docs/deep")).unwrap();
        for (path, target) in links {
            std::os::unix::fs::symlink(target, s.dir.path().join(path)).unwrap();
        }
        let c = s.commit("links");
        let repo = s.open();
        let info = |path| repo.blob_info(c, path).unwrap().unwrap().is_link;
        assert!(info("README.md") && info("folder") && !info("docs/new.md"));
        let leads = |path| repo.link_target(c, path).unwrap();
        for path in ["README.md", "docs/old.md", "docs/deep/x", "docs/new.md"] {
            assert_eq!(leads(path).as_deref(), Some("docs/new.md"), "{path}");
        }
        assert_eq!((leads("folder").as_deref(), leads("top").as_deref()), (Some("docs"), Some("")));
        for path in ["out", "root", "nowhere", "round", "within", "none"] {
            assert_eq!(leads(path), None, "{path}");
        }
    }

    #[test]
    fn mailmaps() {
        let s = Scratch::new();
        let first = s.commit("by ada");
        s.write(".mailmap", "Ada Lovelace <countess@example.com> <ada@example.com>\n");
        let mapped = s.commit("a mailmap");
        let repo = s.open();
        // Whose commits they are goes by the mailmap, as in the statistics.
        assert_eq!(crate::stats::tests::stamps_of(&repo, mapped, None)[1].email, "countess@example.com");
        let by = |repo: &GitRepo, tip, email| repo.log_by(tip, "", email, 0, 10).unwrap().into_iter().map(|c| c.id).collect::<Vec<_>>();
        assert_eq!(by(&repo, mapped, "countess@example.com"), [mapped, first]);
        // Links have the address that's in the commit.
        assert_eq!(by(&repo, mapped, "ada@example.com"), [mapped, first]);
        assert_eq!(by(&repo, first, "ada@example.com"), [first]);
        // A huge one isn't used.
        s.write(".mailmap", &"Ada Lovelace <countess@example.com> <ada@example.com>\n".repeat(10_000));
        let huge = s.commit("a huge mailmap");
        let repo = s.open();
        assert_eq!(crate::stats::tests::stamps_of(&repo, huge, None)[2].email, "ada@example.com");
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

    /// A branch or tag called like a commit doesn't hide it.
    #[test]
    fn ids_before_names() {
        let s = Scratch::new();
        s.write("src/a", "good");
        let good = s.commit("good");
        s.write("src/a", "bad");
        let bad = s.commit("bad");
        let id = good.to_string();
        for name in [format!("refs/heads/{id}"), format!("refs/tags/{id}")] {
            s.git(&["update-ref", &name, &bad.to_string()]);
            assert_eq!(s.open().resolve_rev(&id), Some(good), "{name}");
            s.git(&["update-ref", "-d", &name]);
        }
        s.git(&["update-ref", &format!("refs/heads/{id}/src"), &bad.to_string()]);
        let found = s.open().resolve_rev_path(&format!("{id}/src/a")).unwrap();
        assert_eq!((found.rev, found.commit, found.path.as_str()), (id, good, "src/a"));
        // Others are only names.
        let (none, short) = ("0123456789".repeat(4), &good.to_string()[..7]);
        for name in [&none, short, "feature"] {
            s.git(&["update-ref", &format!("refs/heads/{name}"), &bad.to_string()]);
            assert_eq!(s.open().resolve_rev(name), Some(bad), "{name}");
        }
    }

    /// Names that aren't UTF-8 are found by what they're shown as.
    #[test]
    fn names_in_other_encodings() {
        let s = Scratch::new();
        s.write("a", "1");
        s.commit("first");
        let repo = s.open();
        let blob = |text: &str| repo.repo.blob(text.as_bytes()).unwrap();
        let folder = |entries: &[(&[u8], Oid, i32)]| {
            let mut tree = repo.repo.treebuilder(None).unwrap();
            for (name, id, mode) in entries {
                tree.insert(*name, *id, *mode).unwrap();
            }
            tree.write().unwrap()
        };
        let commit = |text: &str, parent: Option<Oid>| {
            let inner = folder(&[(b"gr\xfc\xdfe.txt", blob(text), 0o100644), (b"plain.txt", blob("p\n"), 0o100644)]);
            let root = folder(&[(b"\xfcber", inner, 0o040000), (b"to", blob("\u{FFFD}ber/plain.txt"), 0o120000), (b"z\xff", blob("z"), 0o100644)]);
            let who = git2::Signature::now("Ada", "ada@example.com").unwrap();
            let parent = parent.map(|id| repo.repo.find_commit(id).unwrap());
            let parents: Vec<_> = parent.iter().collect();
            repo.repo.commit(None, &who, &who, text, &repo.repo.find_tree(root).unwrap(), &parents).unwrap()
        };
        let one = commit("one\n", None);
        let two = commit("one\ntwo\n", Some(one));

        let (top, _) = repo.list(two, "", 0, 10).unwrap().unwrap();
        assert_eq!(top.iter().map(|e| e.name.as_str()).collect::<Vec<_>>(), ["\u{FFFD}ber", "to", "z\u{FFFD}"]);
        let (inside, _) = repo.list(two, "\u{FFFD}ber", 0, 10).unwrap().unwrap();
        let path = format!("\u{FFFD}ber/{}", inside[0].name);
        assert_eq!(path, "\u{FFFD}ber/gr\u{FFFD}\u{FFFD}e.txt");
        assert_eq!(repo.blob(two, &path, 100).unwrap().unwrap().data, b"one\ntwo\n");
        assert_eq!(repo.link_target(two, "to").unwrap().as_deref(), Some("\u{FFFD}ber/plain.txt"));
        let history = |path: &str| repo.log(two, path, 0, 10).unwrap().iter().map(|c| c.id).collect::<Vec<_>>();
        assert_eq!((history(&path), history("\u{FFFD}ber/plain.txt")), (vec![two, one], vec![one]));
        assert_eq!(repo.log_by(two, &path, "ada@example.com", 0, 10).unwrap().len(), 2);
        let blame = repo.blame(two, &path, GIT_READ_TIMEOUT).unwrap().unwrap();
        assert_eq!(blame.hunks.len(), 2);
        let effort = crate::Effort { commits: 10, lookups: 10, until: std::time::Instant::now() + GIT_READ_TIMEOUT };
        let last = |path: &str| repo.last_commits(two, path, effort).unwrap();
        assert_eq!((last("").by_name.len(), last("\u{FFFD}ber").by_name.len(), last("\u{FFFD}ber").complete), (1, 0, true));
        for missing in ["\u{FFFD}", "\u{FFFD}ber/gr\u{FFFD}e.txt", "\u{FFFD}ber/plain.txt/x", "uber"] {
            assert!(repo.blob_info(two, missing).unwrap().is_none(), "{missing}");
        }
        // They can't be changed: that would make another file.
        s.git(&["update-ref", "refs/heads/old", &two.to_string()]);
        let who = Identity::new("Ada", "ada@example.com");
        let refused = repo.commit_file_edit("old", two, &path, "Edit", &who, |_, _| Ok(Vec::new()));
        assert!(matches!(refused, Err(Error::Refused(_))), "{refused:?}");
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
    fn folder_lists_and_default_branch() {
        let s = Scratch::new();
        s.write("Zeta.txt", "");
        s.write("alpha.txt", "");
        s.write("src/x.rs", "");
        s.write("Docs/x.md", "");
        let c = s.commit("files");
        let repo = s.open();
        let names = |entries: Vec<TreeEntry>| entries.into_iter().map(|e| e.name).collect::<Vec<_>>();
        let list = |skip, take| {
            let (entries, all) = repo.list(c, "", skip, take).unwrap().unwrap();
            assert_eq!(all, 4);
            names(entries)
        };
        assert_eq!(list(0, 100), ["Docs", "src", "alpha.txt", "Zeta.txt"]);
        assert_eq!(list(1, 2), ["src", "alpha.txt"]);
        assert!(list(4, 10).is_empty());
        assert!(repo.list(c, "alpha.txt", 0, 1).unwrap().is_none() && repo.list(c, "none", 0, 1).unwrap().is_none());
        let found = |path, max| names(repo.find_entries(c, path, max, |name, kind| name.contains('a') && kind == EntryKind::File).unwrap());
        assert_eq!(found("", 10), ["alpha.txt", "Zeta.txt"]);
        assert_eq!(found("", 1), ["Zeta.txt"], "the first in git's order");
        assert!(found("none", 1).is_empty());
        assert_eq!(repo.default_branch().unwrap().as_deref(), Some("main"));
        assert_eq!(repo.blob(c, "src/x.rs", 10).unwrap().unwrap().data, b"");
        // Sizes come from object headers; files over the limit aren't read.
        let info = repo.blob_info(c, "alpha.txt").unwrap().unwrap();
        assert_eq!((info.size, repo.read_blob(info.id).unwrap().data.len()), (0, 0));
        assert!(repo.blob_info(c, "src").unwrap().is_none() && repo.blob_info(c, "nope").unwrap().is_none());

        // Too many to sort: folders first, each kind in git's order.
        let mut tree = repo.repo.treebuilder(Some(&repo.repo.find_commit(c).unwrap().tree().unwrap())).unwrap();
        let blob = repo.repo.blob(b"").unwrap();
        for i in 0..MAX_SORTED {
            tree.insert(format!("{i:05}"), blob, 0o100644).unwrap();
        }
        tree.insert("n".repeat(5000), blob, 0o100644).unwrap();
        let tree = repo.repo.find_tree(tree.write().unwrap()).unwrap();
        let who = git2::Signature::now("Ada", "ada@example.com").unwrap();
        let many = repo.repo.commit(None, &who, &who, "many", &tree, &[]).unwrap();
        let (start, all) = repo.list(many, "", 0, 4).unwrap().unwrap();
        assert_eq!((names(start), all), (["Docs", "src", "00000", "00001"].map(str::to_owned).into(), MAX_SORTED + 5));
        let (end, _) = repo.list(many, "", MAX_SORTED + 2, 1000).unwrap().unwrap();
        assert_eq!(names(end), ["Zeta.txt", "alpha.txt", &format!("{}…", "n".repeat(MAX_ENTRY_NAME))]);
    }
}
