//! What pull requests, comparisons of branches and commits change: the
//! commits, the diff and whether it can be merged, and how diffs are shown.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use keel_core::Traces;
use keel_git::{CommitDiff, DiffLineKind, DiffStatus, EntryKind, FileDiff, GitRepo, LineMap, Mergeability, Oid, Range};

use crate::error::AppResult;
use crate::{AppError, AppState};
use crate::kept::{Kept, Source};
use crate::pulls::{InlineCtx, ThreadView};
use crate::render::number;
use crate::repo::encode_path;
use crate::turns::{Limits, Turns};

const DIFF_MAX_FILES: usize = 300;
const DIFF_MAX_LINES: usize = 10_000;
/// Lines shown of a single file, on a page of its own.
const FILE_MAX_LINES: usize = 20_000;
/// Commits listed for a pull request or comparison: the newest.
const MAX_COMMITS: usize = 250;
/// Merges tried at once, to see if there are conflicts. git reads the files
/// that both sides changed whole, so it can take much memory.
const MERGES_AT_ONCE: usize = 2;
/// How long a page waits to learn whether a pull request can be merged.
/// Nearly always it takes a fraction of a second.
const MERGE_WAITS: Duration = Duration::from_secs(5);
/// How long a page waits until it's its turn to have something compared, or
/// for what another one has compared. A diff takes less.
const COMPARE_WAITS: Duration = Duration::from_secs(8);

/// Files that are read at most to find the lines of a page's comments again,
/// and how long that goes on.
const MAX_FOLLOWED: usize = 64 * 1024 * 1024;
const FOLLOWED_FOR: Duration = Duration::from_secs(3);

/// Commits, by what they are compared with (their merge bases, or a
/// commit's first parent) and the newest of them.
type Since = (Vec<Oid>, Oid);

pub(crate) struct Comparisons {
    merge_bases: Kept<(Oid, Oid), Arc<Vec<Oid>>>,
    /// See [`branched_off`].
    beginnings: Kept<Traces, Arc<Vec<Oid>>>,
    commits: Kept<Since, Arc<Range>>,
    /// What changed in all files, or in one.
    pub diffs: Kept<(Since, Option<String>), Arc<CommitDiff>>,
    pub merges: Kept<(Oid, Oid), Mergeability>,
    /// Which lines of a file are still in another version of it, by both
    /// (their blobs). `None` if they can't be compared.
    lines: Kept<(Oid, Oid), Option<Arc<LineMap>>>,
}

impl Comparisons {
    pub fn new() -> Self {
        let mib = |n: u64| n * 1024 * 1024;
        let cores = std::thread::available_parallelism().map_or(2, |n| n.get());
        let turns = |all| Turns::new(Limits::for_work(all, COMPARE_WAITS));
        let (reading, merging) = (turns(cores.div_ceil(2)), turns(MERGES_AT_ONCE));
        Self {
            merge_bases: Kept::new(mib(8), &reading, |_: &(Oid, Oid), bases: &Arc<Vec<Oid>>| 32 * bases.len()),
            // What's found is also recorded, so few are needed again.
            beginnings: Kept::new(mib(1), &reading, |_: &Traces, bases: &Arc<Vec<Oid>>| 200 + 32 * bases.len()),
            commits: Kept::new(mib(16), &reading, |since: &Since, commits: &Arc<Range>| {
                32 * since.0.len() + commits.newest.iter().map(|c| c.summary.len() + 200).sum::<usize>()
            }),
            diffs: Kept::new(mib(64), &reading, |(since, path): &(Since, Option<String>), diff: &Arc<CommitDiff>| {
                let lines = diff.files.iter().flat_map(|f| &f.hunks).flat_map(|h| &h.lines);
                let names = path.iter().chain(&diff.others).map(|name| name.len() + 32).sum::<usize>();
                32 * since.0.len() + names + diff.files.len() * 256 + lines.map(|l| l.content.len() + 64).sum::<usize>()
            }),
            merges: Kept::new(mib(16), &merging, |_: &(Oid, Oid), found: &Mergeability| match found {
                Mergeability::Conflicts(c) => c.files.iter().map(|f| f.len() + 32).sum(),
                _ => 0,
            }),
            lines: Kept::new(mib(8), &reading, |_: &(Oid, Oid), map: &Option<Arc<LineMap>>| map.as_ref().map_or(0, |m| m.size())),
        }
    }
}

/// How many commits or files there are: `13,791`, or `100,250+` if not all
/// were counted.
pub(crate) fn count(total: usize, more: bool) -> String {
    format!("{}{}", number(total), if more { "+" } else { "" })
}

/// The newest commits that `head` shares with `base`. None in it if they have
/// nothing in common; `None` if it couldn't be found out.
pub(crate) async fn merge_bases(state: &AppState, source: Source<'_>, base: Oid, head: Oid) -> AppResult<Option<Arc<Vec<Oid>>>> {
    let find = |g: &GitRepo, &(base, head): &(Oid, Oid)| Ok(Arc::new(g.merge_bases(base, head)?));
    state.comparisons.merge_bases.get(state, source, (base, head), find).await
}

/// What a pull request's newest commit branched off from: see
/// [`GitRepo::branched_off`]. None in it if nothing tells; `None` if it
/// couldn't be found out.
pub(crate) async fn branched_off(state: &AppState, source: Source<'_>, traces: Traces) -> AppResult<Option<Arc<Vec<Oid>>>> {
    let find = |g: &GitRepo, (head, was): &Traces| Ok(Arc::new(g.branched_off(*head, was)?));
    state.comparisons.beginnings.get(state, source, traces, find).await
}

/// The commits of `head` since `bases`, its merge bases with a branch: the
/// newest [`MAX_COMMITS`], and how many there are.
pub(crate) async fn commits(state: &AppState, source: Source<'_>, bases: &[Oid], head: Oid) -> AppResult<Option<Arc<Range>>> {
    let list = |g: &GitRepo, (bases, head): &Since| Ok(Arc::new(g.commits_since(bases, *head, MAX_COMMITS)?));
    state.comparisons.commits.get(state, source, (bases.to_vec(), head), list).await
}

/// What `head` changes since `bases`: its merge bases with a branch, or the
/// parent of a commit.
pub(crate) async fn diff(state: &AppState, source: Source<'_>, bases: &[Oid], head: Oid) -> AppResult<Option<Arc<CommitDiff>>> {
    let compare = |g: &GitRepo, ((bases, head), _): &(Since, Option<String>)| {
        Ok(Arc::new(g.diff_since(bases, *head, DIFF_MAX_FILES, DIFF_MAX_LINES)?))
    };
    state.comparisons.diffs.get(state, source, ((bases.to_vec(), head), None), compare).await
}

/// What of that is in the file shown as `path`, with more of its lines.
/// `whole` is what [`diff`] found. Not found if that file didn't change.
pub(crate) async fn file_diff(
    state: &AppState,
    source: Source<'_>,
    bases: &[Oid],
    head: Oid,
    path: &str,
    whole: &CommitDiff,
) -> AppResult<Option<Arc<CommitDiff>>> {
    if whole.covers(path) && !whole.files.iter().any(|f| f.path() == path) {
        return Err(AppError::NotFound);
    }
    let compare = |g: &GitRepo, ((bases, head), path): &(Since, Option<String>)| {
        Ok(Arc::new(g.file_diff_since(bases, *head, path.as_deref().unwrap_or_default(), FILE_MAX_LINES)?))
    };
    let key = ((bases.to_vec(), head), Some(path.to_owned()));
    let found = state.comparisons.diffs.get(state, source, key, compare).await?;
    if found.as_ref().is_some_and(|diff| diff.files.is_empty()) {
        return Err(AppError::NotFound);
    }
    Ok(found)
}

/// All changes, and those of one file if a page is about that.
pub(crate) type WholeAndOne = (Arc<CommitDiff>, Option<Arc<CommitDiff>>);

/// What a page shows: what [`diff`] finds or, if there's a `file`, only that
/// file's changes. `None` if that couldn't be worked out.
pub(crate) async fn asked_for(
    state: &AppState,
    source: Source<'_>,
    bases: &[Oid],
    head: Oid,
    file: Option<&str>,
) -> AppResult<Option<WholeAndOne>> {
    let whole = diff(state, source, bases, head).await?;
    let (Some(whole), Some(file)) = (&whole, file) else { return Ok(whole.map(|whole| (whole, None))) };
    let one = file_diff(state, source, bases, head, file, whole).await?;
    Ok(one.map(|one| (whole.clone(), Some(one))))
}

/// Which lines of files are still in other versions of them, and where, by
/// both versions (their blobs). Where that isn't known it's missing: they
/// can't be compared, or together it was too much for one page. Then the
/// next page may know more.
pub(crate) async fn line_maps(state: &AppState, source: Source<'_>, versions: Vec<(Oid, Oid)>) -> AppResult<HashMap<(Oid, Oid), Arc<LineMap>>> {
    let (mut left, mut begun) = (MAX_FOLLOWED, None);
    let compare = move |g: &GitRepo, &(old, new): &(Oid, Oid)| {
        if begun.get_or_insert_with(Instant::now).elapsed() > FOLLOWED_FOR {
            return None;
        }
        let size = [old, new].iter().map(|id| g.blob_size(*id).unwrap_or(0)).sum::<usize>();
        left = left.checked_sub(size)?;
        Some(g.line_map(old, new).map(|map| map.map(Arc::new)))
    };
    let found = state.comparisons.lines.all(state, source, versions, compare).await?;
    Ok(found.into_iter().filter_map(|(versions, map)| Some((versions, map?))).collect())
}

/// Whether `head` can be merged into `base`: `Ok(None)` if that couldn't be
/// worked out, and `Err` if it isn't known yet. Then it may be by the next
/// time somebody looks.
pub(crate) async fn mergeability(state: &AppState, source: Source<'_>, base: Oid, head: Oid) -> AppResult<Result<Option<Mergeability>, NotYet>> {
    let merge = |g: &GitRepo, &(base, head): &(Oid, Oid)| g.mergeability(base, head);
    match tokio::time::timeout(MERGE_WAITS, state.comparisons.merges.get(state, source, (base, head), merge)).await {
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
    /// Lines of those files.
    pub additions: usize,
    pub deletions: usize,
    /// How many files changed, if not all are shown.
    pub of: Option<String>,
    /// Files weren't compared, so their lines aren't counted.
    pub uncounted: bool,
    /// Other files that changed: their paths, and where their changes are.
    pub others: Vec<(&'a str, String)>,
    /// There are even more.
    pub unnamed: bool,
    /// Where all changes are, if this is about one file.
    pub all_url: Option<String>,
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
    /// It's too large to be compared.
    pub large: bool,
    /// Or that takes too long.
    pub slow: bool,
    pub hunks: Vec<HunkView<'a>>,
    pub view_url: Option<String>,
    /// Where its changes are shown, if there wasn't room for them here.
    pub changes_url: Option<String>,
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
    /// For the page at `here`: all of `diff`, or what `one` says about one
    /// of its files. "View file" links point at commit `rev` of the
    /// repository at `base`.
    pub fn new(base: &str, rev: &str, here: &str, diff: &'a CommitDiff, one: Option<&'a CommitDiff>) -> Self {
        let shown = one.unwrap_or(diff);
        let changes_url = |path: &str| format!("{here}?{}", file_query(path));
        let file = |(i, f): (usize, &'a FileDiff)| {
            let fits = !f.large && !f.slow && (f.uncounted || f.additions + f.deletions <= FILE_MAX_LINES);
            let elsewhere = f.collapsed && one.is_none() && fits;
            FileView { changes_url: elsewhere.then(|| changes_url(f.path())), ..file_view(base, rev, i, f) }
        };
        let others = if one.is_some() { &[][..] } else { &diff.others };
        Self {
            files: shown.files.iter().enumerate().map(file).collect(),
            additions: shown.additions,
            deletions: shown.deletions,
            of: (diff.incomplete || diff.total > shown.files.len()).then(|| count(diff.total, diff.incomplete)),
            uncounted: shown.files.iter().any(|f| f.uncounted),
            others: others.iter().map(|path| (path.as_str(), changes_url(path))).collect(),
            unnamed: diff.incomplete || diff.total > diff.files.len() + diff.others.len(),
            all_url: one.map(|_| here.to_owned()),
            inline: None,
        }
    }
}

/// What asks for the changes of the file `path` alone.
pub(crate) fn file_query(path: &str) -> String {
    format!("file={}", form_urlencoded::byte_serialize(path.as_bytes()).collect::<String>())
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
        large: f.large,
        slow: f.slow,
        // A submodule's files are in another repository.
        view_url: (f.status != DiffStatus::Deleted && !f.is_submodule())
            .then(|| format!("{base}/blob/{rev}/{}", encode_path(f.path()))),
        changes_url: None,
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

    /// The tabs of a pull request say so if they have nothing to show, once.
    #[tokio::test]
    async fn what_cant_be_shown() {
        let site = crate::tests::Site::start("cant-be-shown", |_| ()).await;
        let (state, kept) = (&site.state, &site.state.comparisons);
        let pull = async |name: &str| {
            let (repo, _) = crate::pulls::tests::pull_with(&site, name, &[(format!("{name}.txt"), "b\n".into()), ("c.txt".into(), "c\n".into())]).await;
            let g = GitRepo::open(&state.core.repo_path(&repo)).unwrap();
            let since = (vec![g.branch_tip("main").unwrap()], g.branch_tip("topic").unwrap());
            (repo, since)
        };
        let mut ada = site.signed_in("ada", 0).await;
        // One file, the list of commits, or everything takes too long.
        let (one, since) = pull("one").await;
        kept.diffs.get(state, Source::of(&one), (since, Some("one.txt".into())), |_, _| Err(keel_git::Error::TimedOut)).await.unwrap();
        let sentence = "The changes can’t be shown. They may be too much to compare.";
        ada.get("/ada/one/pull/1/files?file=one.txt").await.has(&[sentence, "Files changed <span class=\"count\">2</span>"]);
        assert!(!ada.get("/ada/one/pull/1/files?file=c.txt").await.text.contains("can’t be"));
        let (list, since) = pull("list").await;
        kept.commits.get(state, Source::of(&list), since, |_, _| Err(keel_git::Error::TimedOut)).await.unwrap();
        let page = ada.get("/ada/list/pull/1/commits").await;
        page.has(&["The commits can’t be listed."]);
        assert!(!page.text.contains("No commits."));
        let (all, since) = pull("all").await;
        kept.commits.get(state, Source::of(&all), since.clone(), |_, _| Err(keel_git::Error::TimedOut)).await.unwrap();
        kept.diffs.get(state, Source::of(&all), (since, None), |_, _| Err(keel_git::Error::TimedOut)).await.unwrap();
        for tab in ["/commits", "/files"] {
            let page = ada.get(&format!("/ada/all/pull/1{tab}")).await;
            page.has(&["or comparing them failed.</p>"]);
            assert!(!page.text.contains("listed") && !page.text.contains(sentence));
        }
    }
}
