//! What pull requests, comparisons of branches and commits change: the
//! commits, the diff and whether it can be merged, and how diffs are shown.

use std::sync::Arc;
use std::time::Duration;

use keel_core::Repo;
use keel_git::{CommitDiff, CommitSummary, DiffLineKind, DiffStatus, EntryKind, FileDiff, Mergeability, Oid};
use tokio::sync::Semaphore;

use crate::AppState;
use crate::error::AppResult;
use crate::kept::Kept;
use crate::pulls::{InlineCtx, ThreadView};
use crate::repo::encode_path;

const DIFF_MAX_FILES: usize = 300;
const DIFF_MAX_LINES: usize = 10_000;
/// Commits listed for a pull request or comparison: the newest.
const MAX_COMMITS: usize = 250;
/// Merges tried at once, to see if there are conflicts. git reads the files
/// that both sides changed whole, so it can take much memory.
const MERGES_AT_ONCE: usize = 2;
/// How long a page waits to learn whether a pull request can be merged.
/// Nearly always it takes a fraction of a second.
const MERGE_WAITS: Duration = Duration::from_secs(5);

/// Commits, by what they are compared with (their merge bases, or a
/// commit's first parent) and the newest of them.
type Range = (Vec<Oid>, Oid);

pub(crate) struct Comparisons {
    merge_bases: Kept<(Oid, Oid), Arc<Vec<Oid>>>,
    commits: Kept<Range, Arc<Commits>>,
    pub diffs: Kept<Range, Arc<CommitDiff>>,
    pub merges: Kept<(Oid, Oid), Mergeability>,
}

impl Comparisons {
    pub fn new() -> Self {
        let mib = |n: u64| n * 1024 * 1024;
        let cores = std::thread::available_parallelism().map_or(2, |n| n.get());
        let (reading, merging) = (Arc::new(Semaphore::new(cores.div_ceil(2))), Arc::new(Semaphore::new(MERGES_AT_ONCE)));
        Self {
            merge_bases: Kept::new(mib(8), &reading, |_: &(Oid, Oid), bases: &Arc<Vec<Oid>>| 32 * bases.len()),
            commits: Kept::new(mib(16), &reading, |range: &Range, commits: &Arc<Commits>| {
                32 * range.0.len() + commits.newest.iter().map(|c| c.summary.len() + 200).sum::<usize>()
            }),
            diffs: Kept::new(mib(64), &reading, |range: &Range, diff: &Arc<CommitDiff>| {
                let lines = diff.files.iter().flat_map(|f| &f.hunks).flat_map(|h| &h.lines);
                32 * range.0.len() + diff.files.len() * 256 + lines.map(|l| l.content.len() + 64).sum::<usize>()
            }),
            merges: Kept::new(mib(16), &merging, |_: &(Oid, Oid), found: &Mergeability| match found {
                Mergeability::Conflicts(c) => c.files.iter().map(|f| f.len() + 32).sum(),
                _ => 0,
            }),
        }
    }
}

/// The commits of a pull request or comparison.
pub(crate) struct Commits {
    /// The newest [`MAX_COMMITS`], oldest first.
    pub newest: Vec<CommitSummary>,
    /// There are more.
    pub more: bool,
}

impl Commits {
    /// How many there are, as far as they were counted: `12` or `250+`.
    pub fn count(&self) -> String {
        format!("{}{}", self.newest.len(), if self.more { "+" } else { "" })
    }
}

/// The newest commits that `head` (of `head_repo`: a fork, or `repo` itself)
/// shares with `base`. None in it if they have nothing in common; `None` if
/// it couldn't be found out.
pub(crate) async fn merge_bases(state: &AppState, repo: &Repo, head_repo: &Repo, base: Oid, head: Oid) -> AppResult<Option<Arc<Vec<Oid>>>> {
    let find = |g: &keel_git::GitRepo, &(base, head): &(Oid, Oid)| Ok(Arc::new(g.merge_bases(base, head)?));
    state.comparisons.merge_bases.get(state, repo, head_repo, (base, head), find).await
}

/// The commits of `head` since `bases`, its merge bases with a branch.
pub(crate) async fn commits(state: &AppState, repo: &Repo, head_repo: &Repo, bases: &[Oid], head: Oid) -> AppResult<Option<Arc<Commits>>> {
    let list = |g: &keel_git::GitRepo, (bases, head): &Range| {
        let mut newest = g.commits_since(bases, *head, MAX_COMMITS + 1)?;
        let more = newest.len() > MAX_COMMITS;
        if more {
            newest.remove(0);
        }
        Ok(Arc::new(Commits { newest, more }))
    };
    state.comparisons.commits.get(state, repo, head_repo, (bases.to_vec(), head), list).await
}

/// What `head` changes since `bases`: its merge bases with a branch, or the
/// parent of a commit.
pub(crate) async fn diff(state: &AppState, repo: &Repo, head_repo: &Repo, bases: &[Oid], head: Oid) -> AppResult<Option<Arc<CommitDiff>>> {
    let compare =
        |g: &keel_git::GitRepo, (bases, head): &Range| Ok(Arc::new(g.diff_since(bases, *head, DIFF_MAX_FILES, DIFF_MAX_LINES)?));
    state.comparisons.diffs.get(state, repo, head_repo, (bases.to_vec(), head), compare).await
}

/// Whether `head` can be merged into `base`: `Ok(None)` if that couldn't be
/// worked out, and `Err` if it isn't known yet. Then it may be by the next
/// time somebody looks.
pub(crate) async fn mergeability(state: &AppState, repo: &Repo, base: Oid, head: Oid) -> AppResult<Result<Option<Mergeability>, NotYet>> {
    let merge = |g: &keel_git::GitRepo, &(base, head): &(Oid, Oid)| g.mergeability(base, head);
    match tokio::time::timeout(MERGE_WAITS, state.comparisons.merges.get(state, repo, repo, (base, head), merge)).await {
        Ok(found) => Ok(Ok(found?)),
        Err(_) => Ok(Err(NotYet)),
    }
}

pub(crate) struct NotYet;

/// Where line `line` of file `file` of a diff is, in its new version or, not
/// `new`, the old one: the indexes of the hunk, and of the line in that.
/// These are the lines that can be commented on: added ones and those around
/// them are in the new version, and only removed ones in the old.
pub(crate) fn find_line(file: &FileDiff, new: bool, line: u32) -> Option<(usize, usize)> {
    file.hunks.iter().enumerate().find_map(|(hi, h)| {
        let li = h.lines.iter().position(|l| match l.kind {
            DiffLineKind::Added | DiffLineKind::Context => new && l.new_no == Some(line),
            DiffLineKind::Removed => !new && l.old_no == Some(line),
            DiffLineKind::NoNewline => false,
        })?;
        Some((hi, li))
    })
}

// ---------------------------------------------------------------------------
// How a diff is shown
// ---------------------------------------------------------------------------

/// A diff for the template `repo/diff.html`.
pub(crate) struct DiffView<'a> {
    pub files: Vec<FileView<'a>>,
    pub additions: usize,
    pub deletions: usize,
    /// Files were left out.
    pub truncated: bool,
    /// Files weren't compared, so their lines aren't counted.
    pub uncounted: bool,
    /// For comments on lines (pull requests only).
    pub inline: Option<InlineCtx>,
}

pub(crate) struct FileView<'a> {
    pub anchor: String,
    pub path: &'a str,
    pub old_path: Option<&'a str>,
    pub status: &'static str,
    pub status_class: &'static str,
    /// What kind of file it is or has become, unless it's an ordinary one.
    pub kind: Option<&'static str>,
    pub additions: usize,
    pub deletions: usize,
    pub binary: bool,
    pub collapsed: bool,
    pub uncounted: bool,
    pub hunks: Vec<HunkView<'a>>,
    pub view_url: Option<String>,
}

pub(crate) struct HunkView<'a> {
    pub header: &'a str,
    pub lines: Vec<LineView<'a>>,
}

pub(crate) struct LineView<'a> {
    pub class: &'static str,
    pub old: Option<u32>,
    pub new: Option<u32>,
    pub content: &'a str,
    /// Not all of the line.
    pub cut: bool,
    /// Row id, e.g. `file-2-n14` (new line 14) or `file-2-o9` (old line 9).
    pub anchor: String,
    /// Where a comment on this line attaches (see [`find_line`]): the side
    /// (`new` or `old`) and the line number there.
    pub side: &'static str,
    pub line: u32,
    /// Inline review comments shown below the line (pull requests only).
    pub threads: Vec<ThreadView>,
}

impl<'a> DiffView<'a> {
    /// "View file" links point at commit `rev` of the repository at `base`.
    pub fn new(base: &str, rev: &str, diff: &'a CommitDiff) -> Self {
        Self {
            files: diff.files.iter().enumerate().map(|(i, f)| file_view(base, rev, i, f)).collect(),
            additions: diff.additions,
            deletions: diff.deletions,
            truncated: diff.truncated,
            uncounted: diff.files.iter().any(|f| f.uncounted),
            inline: None,
        }
    }
}

fn file_view<'a>(base: &str, rev: &str, index: usize, f: &'a FileDiff) -> FileView<'a> {
    FileView {
        anchor: format!("file-{index}"),
        path: f.path(),
        old_path: f.old_path.as_deref().filter(|_| f.status == DiffStatus::Renamed),
        status: match f.status {
            DiffStatus::Added => "added",
            DiffStatus::Deleted => "deleted",
            DiffStatus::Modified => "modified",
            DiffStatus::Renamed => "renamed",
            DiffStatus::Copied => "copied",
            DiffStatus::TypeChange => "type changed",
        },
        status_class: match f.status {
            DiffStatus::Added | DiffStatus::Copied => "added",
            DiffStatus::Deleted => "deleted",
            DiffStatus::Renamed => "renamed",
            _ => "modified",
        },
        kind: kind_note(f.old_kind, f.new_kind),
        additions: f.additions,
        deletions: f.deletions,
        binary: f.binary,
        collapsed: f.collapsed,
        uncounted: f.uncounted,
        // A submodule's files are in another repository.
        view_url: (f.status != DiffStatus::Deleted && !f.is_submodule())
            .then(|| format!("{base}/blob/{rev}/{}", encode_path(f.path()))),
        hunks: f
            .hunks
            .iter()
            .map(|h| HunkView { header: &h.header, lines: h.lines.iter().map(|l| line_view(index, l)).collect() })
            .collect(),
    }
}

/// What to say about the kind of a file, by what it was and what it is.
fn kind_note(old: Option<EntryKind>, new: Option<EntryKind>) -> Option<&'static str> {
    match (old, new) {
        (Some(EntryKind::File), Some(EntryKind::Executable)) => Some("now executable"),
        (Some(EntryKind::Executable), Some(EntryKind::File)) => Some("no longer executable"),
        (None, Some(EntryKind::Executable)) => Some("executable"),
        (_, Some(EntryKind::Symlink)) | (Some(EntryKind::Symlink), None) => Some("symbolic link"),
        (_, Some(EntryKind::Submodule)) | (Some(EntryKind::Submodule), None) => Some("submodule"),
        _ => None,
    }
}

fn line_view(file: usize, l: &keel_git::DiffLine) -> LineView<'_> {
    let (side, line) = match (l.kind, l.old_no, l.new_no) {
        (DiffLineKind::Removed, Some(old), _) => ("old", old),
        (DiffLineKind::Added | DiffLineKind::Context, _, Some(new)) => ("new", new),
        _ => ("", 0),
    };
    LineView {
        class: match l.kind {
            DiffLineKind::Added => "add",
            DiffLineKind::Removed => "del",
            DiffLineKind::Context => "ctx",
            DiffLineKind::NoNewline => "meta",
        },
        old: l.old_no,
        new: l.new_no,
        content: &l.content,
        cut: l.cut,
        anchor: if side.is_empty() { String::new() } else { format!("file-{file}-{}{line}", &side[..1]) },
        side,
        line,
        threads: Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use EntryKind::{Executable, File, Submodule, Symlink};

    #[test]
    fn kinds_of_files() {
        for (old, new, note) in [
            (Some(File), Some(File), None),
            (Some(Executable), Some(Executable), None),
            (None, Some(File), None),
            (Some(Executable), None, None),
            (None, Some(Executable), Some("executable")),
            (Some(File), Some(Executable), Some("now executable")),
            (Some(Executable), Some(File), Some("no longer executable")),
            (None, Some(Symlink), Some("symbolic link")),
            (Some(Symlink), None, Some("symbolic link")),
            (Some(Submodule), Some(Submodule), Some("submodule")),
            (Some(Submodule), None, Some("submodule")),
        ] {
            assert_eq!(kind_note(old, new), note, "{old:?} -> {new:?}");
        }
    }
}
