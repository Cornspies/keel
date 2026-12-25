use std::time::{Duration, Instant};

use git2::{Delta, DiffFindOptions, DiffOptions, Oid, Patch};

use crate::compare::{Written, hunks as written_hunks, patch_lines};
use crate::trees::{Limits, Room};
use crate::{EntryKind, GitRepo, Result};

/// git's default `diff.renameLimit`: once added × deleted files are more
/// than its square, renames are only found where the content is the same.
const RENAME_LIMIT: usize = 1000;
/// Files larger than this are only named: diffing one means holding both
/// versions in memory, and a diff that long isn't read anyway.
const MAX_DIFF_FILE_BYTES: usize = 4 * 1024 * 1024;
/// A diff compares this much, both versions of each file counted, beginning
/// with the smallest files. It only names those that are left. Comparing
/// takes memory and time also where little of it is shown (a file that's one
/// long line, say).
const MAX_COMPARED_BYTES: u64 = 64 * 1024 * 1024;
/// Renamed files are only found by similar content if there's no more than
/// this to read for it.
const MAX_RENAME_BYTES: u64 = 32 * 1024 * 1024;
/// Comparing goes on for this long, beginning with the smallest files, and
/// the rest is only named. It nearly always takes a fraction of a second.
const COMPARED_FOR: Duration = Duration::from_secs(4);
/// The longest that one file may take.
const FILE_TIME: Duration = Duration::from_secs(3);
/// Lines shown around those that changed.
const CONTEXT: u32 = 3;
/// Text a diff shows, beside its limit on lines.
const MAX_TEXT_BYTES: usize = 4 * 1024 * 1024;
/// Longer lines are cut off: they're generated files or data.
const MAX_LINE_BYTES: usize = 4000;
/// Files that a diff leaves out are named, up to this many.
const MAX_OTHERS: usize = 1000;
/// How much is gone through to find which files changed. It's far more than
/// a diff shows, but renames are only found among those.
const LOOKED_AT: Limits = Limits { read: 64 << 20, entries: 10_000, paths: 8 << 20 };

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DiffStatus {
    Added,
    Deleted,
    Modified,
    Renamed,
    Copied,
    TypeChange,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DiffLineKind {
    Context,
    Added,
    Removed,
    /// "\ No newline at end of file"
    NoNewline,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiffLine {
    pub kind: DiffLineKind,
    pub old_no: Option<u32>,
    pub new_no: Option<u32>,
    pub content: String,
    /// It's longer than that; `content` ends with how much.
    pub cut: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Hunk {
    pub header: String,
    pub lines: Vec<DiffLine>,
}

#[derive(Clone, Debug)]
pub struct FileDiff {
    pub old_path: Option<String>,
    pub new_path: Option<String>,
    pub status: DiffStatus,
    /// Blob ids of the two sides (`None` for an added or deleted side);
    /// for a submodule, the commit it's at.
    pub old_id: Option<Oid>,
    pub new_id: Option<Oid>,
    /// What each side is: a file, an executable one, a link, a submodule.
    pub old_kind: Option<EntryKind>,
    pub new_kind: Option<EntryKind>,
    pub additions: usize,
    pub deletions: usize,
    pub binary: bool,
    /// The patch was too large to include; only stats are available.
    pub collapsed: bool,
    /// Not even those are: there's too much to compare.
    pub uncounted: bool,
    /// Nor would they be if it was the only one: one version is too large.
    pub large: bool,
    /// Or comparing them takes too long.
    pub slow: bool,
    pub hunks: Vec<Hunk>,
}

impl FileDiff {
    /// The path to show for this file (the new one, unless it was deleted).
    pub fn path(&self) -> &str {
        self.new_path
            .as_deref()
            .or(self.old_path.as_deref())
            .unwrap_or_default()
    }

    /// The new version (or, not `new`, the old one) of a file, if there is
    /// one.
    pub fn side(&self, new: bool) -> Option<Oid> {
        if new { self.new_id } else { self.old_id }
    }

    pub fn is_submodule(&self) -> bool {
        self.new_kind.or(self.old_kind) == Some(EntryKind::Submodule)
    }
}

/// What the lines of a file take of a diff's limits, or what's left of them.
#[derive(Clone, Copy)]
struct Lines {
    count: usize,
    text: usize,
}

impl Lines {
    fn fit(self, left: Self) -> bool {
        self.count <= left.count && self.text <= left.text
    }

    fn minus(self, taken: Self) -> Self {
        Self { count: self.count - taken.count, text: self.text - taken.text }
    }

    /// Which part of `all` it is, to compare it with others.
    fn share(self, all: Self) -> u128 {
        let part = |n: usize, of: usize| (n as u128 * (1 << 32)) / of.max(1) as u128;
        part(self.count, all.count).max(part(self.text, all.text))
    }
}

#[derive(Clone, Debug, Default)]
pub struct CommitDiff {
    pub files: Vec<FileDiff>,
    /// Lines of those files.
    pub additions: usize,
    pub deletions: usize,
    /// How many files changed, with those that aren't in `files`.
    pub total: usize,
    /// There may be even more: there was too much to go through.
    pub incomplete: bool,
    /// The paths of files that aren't in `files`: the first [`MAX_OTHERS`].
    pub others: Vec<String>,
}

impl CommitDiff {
    /// Which of the files is shown as `path` and has a new version (or an
    /// old one, not `new`): one that became a link is there twice, deleted
    /// and added.
    pub fn position(&self, path: &str, new: bool) -> Option<usize> {
        self.files.iter().position(|f| f.path() == path && f.side(new).is_some())
    }

    /// Whether the file shown as `path` is in `files` or didn't change.
    /// Otherwise it's one of those that aren't in it, or could be.
    pub fn covers(&self, path: &str) -> bool {
        let all_named = !self.incomplete && self.files.len() + self.others.len() == self.total;
        !self.others.iter().any(|other| other == path) && (all_named || self.files.iter().any(|f| f.path() == path))
    }
}

impl GitRepo {
    /// Diff between two commits (`old` = `None` for the empty tree).
    /// Rendering huge diffs is what makes code hosts slow, so the work is
    /// bounded: it has the first `max_files` files and names the others. It
    /// shows at most `max_lines` lines of them (and [`MAX_TEXT_BYTES`]),
    /// those of the smallest changes first, so that a long file doesn't hide
    /// the short ones after it. The other files are reported with stats only,
    /// or not even with those ([`MAX_COMPARED_BYTES`]).
    pub fn diff_range(&self, old: Option<Oid>, new: Oid, max_files: usize, max_lines: usize) -> Result<CommitDiff> {
        self.diff(old, new, max_files, max_lines, None)
    }

    /// [`diff_range`](Self::diff_range), of all changed files or `only` of
    /// the one that's shown with this path.
    pub(crate) fn diff(&self, old: Option<Oid>, new: Oid, max_files: usize, max_lines: usize, only: Option<&str>) -> Result<CommitDiff> {
        self.diff_within(COMPARED_FOR, old, new, max_files, max_lines, only)
    }

    /// [`diff`](Self::diff), comparing for so much `time`.
    fn diff_within(&self, time: Duration, old: Option<Oid>, new: Oid, max_files: usize, max_lines: usize, only: Option<&str>) -> Result<CommitDiff> {
        let (old, new) = (old.map(|c| self.root(c)).transpose()?, self.root(new)?);
        // libgit2 goes through all files of both sides, changed or not, of
        // which there can be billions, unless it's told which ones matter.
        let mut changed: Vec<Vec<u8>> = Vec::new();
        let compared = self.compare(old, Some(new), LOOKED_AT, |_, _| true, |d| changed.push(d.path.to_vec()))?;
        let mut out = CommitDiff { incomplete: !compared.complete, ..CommitDiff::default() };
        if !compared.complete {
            // To libgit2, the name of a file is also that of a folder that
            // took its place, with everything in it. If that comes after
            // the last change found, it wasn't looked into.
            let last = changed.last().cloned().unwrap_or_default();
            changed.retain(|path| !last.starts_with(path));
        }
        if changed.is_empty() {
            return Ok(out);
        }
        let mut opts = DiffOptions::new();
        opts.context_lines(CONTEXT).max_size(MAX_DIFF_FILE_BYTES as i64).disable_pathspec_match(true);
        for path in changed {
            opts.pathspec(path)?;
        }
        let mut diff = {
            let _room = Room::for_bytes(compared.held);
            let old = old.map(|id| self.repo.find_tree(id)).transpose()?;
            self.repo.diff_tree_to_tree(old.as_ref(), Some(&self.repo.find_tree(new)?), Some(&mut opts))?
        };
        // Finding renames compares every added file with every deleted
        // one: past git's limit (`diff.renameLimit`), only exact renames,
        // as git does. It reads the files whole, so also if that's a lot.
        let odb = self.repo.odb()?;
        let size = |f: git2::DiffFile<'_>| if f.mode() == git2::FileMode::Commit { 0 } else { odb.read_header(f.id()).map_or(0, |(size, _)| size as u64) };
        let (mut added, mut deleted) = (0usize, 0usize);
        for delta in diff.deltas() {
            match delta.status() {
                Delta::Added => added += 1,
                Delta::Deleted => deleted += 1,
                _ => {}
            }
        }
        let much = added > 0 && deleted > 0 && (added.saturating_mul(deleted) > RENAME_LIMIT * RENAME_LIMIT || {
            let mut total = 0u64;
            diff.deltas().any(|delta| {
                let size = match delta.status() {
                    Delta::Added => size(delta.new_file()),
                    Delta::Deleted => size(delta.old_file()),
                    _ => 0,
                };
                total += size;
                size > MAX_DIFF_FILE_BYTES as u64 || total > MAX_RENAME_BYTES
            })
        });
        let mut find = DiffFindOptions::new();
        find.renames(true).exact_match_only(much);
        diff.find_similar(Some(&mut find))?;

        // Which of them are in `files`, and what comparing each takes.
        let mut shown: Vec<(usize, u64)> = Vec::new();
        for (idx, delta) in diff.deltas().enumerate() {
            let file = named_only(&delta);
            out.total += 1;
            if only.is_some_and(|only| only != file.path()) {
                continue;
            }
            if shown.len() == max_files {
                if out.others.len() < MAX_OTHERS {
                    out.others.push(file.path().to_owned());
                }
                continue;
            }
            let sizes = [size(delta.old_file()), size(delta.new_file())];
            let large = sizes.iter().any(|s| *s > MAX_DIFF_FILE_BYTES as u64);
            shown.push((idx, sizes.iter().sum()));
            out.files.push(FileDiff { large, ..file });
        }
        let mut order: Vec<usize> = (0..shown.len()).filter(|&i| !out.files[i].large).collect();
        order.sort_by_key(|&i| shown[i].1);
        let mut left = MAX_COMPARED_BYTES;
        order.retain(|&i| {
            let fits = shown[i].1 <= left;
            left -= if fits { shown[i].1 } else { left };
            fits
        });

        // Usually all of their lines are shown. Otherwise those of the
        // smallest changes are: which ones is only known at the end, so some
        // are then read again, rather than keeping all until then.
        let all = Lines { count: max_lines, text: MAX_TEXT_BYTES };
        let (mut left, mut enough) = (all, true);
        let mut taken: Vec<(usize, Lines)> = Vec::new();
        let until = Instant::now() + time;
        for i in order {
            let file = &mut out.files[i];
            let change = self.change(&diff, shown[i], file, until)?;
            let Some(lines) = change.count(file, all)? else { continue };
            taken.push((i, lines));
            enough &= lines.fit(left);
            if enough {
                left = left.minus(lines);
                file.hunks = change.hunks()?;
                file.collapsed = false;
            }
        }
        if !enough {
            taken.sort_by_key(|(i, lines)| (lines.share(all), *i));
            left = all;
            let until = Instant::now() + time / 2;
            for (i, lines) in taken {
                let file = &mut out.files[i];
                let mut shows = lines.fit(left);
                if shows && file.collapsed {
                    let change = self.change(&diff, shown[i], file, until)?;
                    shows = matches!(change, Change::Here(_) | Change::Written(_));
                    file.hunks = change.hunks()?;
                }
                if shows {
                    left = left.minus(lines);
                } else {
                    file.hunks.clear();
                }
                file.collapsed = !shows;
            }
        }
        out.additions = out.files.iter().map(|f| f.additions).sum();
        out.deletions = out.files.iter().map(|f| f.deletions).sum();
        Ok(out)
    }

    /// Compares the versions of `file`, which is number `idx` in `diff`;
    /// they have `bytes` together. If it's over by `until`, that is.
    fn change<'a>(&self, diff: &git2::Diff<'a>, (idx, bytes): (usize, u64), file: &FileDiff, until: Instant) -> Result<Change<'a>> {
        let left = until.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Ok(Change::NotNow);
        }
        let versions = [file.old_id, file.new_id];
        if file.is_submodule() || file.old_id == file.new_id || !self.many_lines(versions, bytes)? {
            return Ok(Patch::from_diff(diff, idx)?.map_or(Change::Nothing, Change::Here));
        }
        Ok(match self.compare_long(versions, CONTEXT, left.min(FILE_TIME))? {
            Written::Patch(patch) => Change::Written(patch),
            Written::Binary => Change::Binary,
            Written::TookTooLong if left >= FILE_TIME => Change::TakesTooLong,
            Written::TookTooLong => Change::NotNow,
        })
    }
}

/// What comparing the versions of a file found.
enum Change<'a> {
    /// Nothing to show.
    Nothing,
    Here(Patch<'a>),
    /// By git (see [`GitRepo::compare_long`]).
    Written(Vec<u8>),
    Binary,
    TakesTooLong,
    /// There was no time left for it.
    NotNow,
}

impl Change<'_> {
    /// Fills in what it says about `file`, except for its lines. Returns
    /// what those take, if it has any and that's not more than `all`.
    fn count(&self, file: &mut FileDiff, all: Lines) -> Result<Option<Lines>> {
        match self {
            Self::Here(patch) => return count_lines(patch, file, all),
            Self::Nothing => (file.collapsed, file.uncounted) = (false, false),
            Self::Binary => (file.binary, file.collapsed, file.uncounted) = (true, false, false),
            Self::TakesTooLong => file.slow = true,
            Self::NotNow => {}
            Self::Written(patch) => {
                let mut lines = Lines { count: 0, text: 0 };
                for (sign, line) in patch_lines(patch) {
                    match sign {
                        b'@' => continue,
                        b'+' => file.additions += 1,
                        b'-' => file.deletions += 1,
                        _ => {}
                    }
                    lines.count += 1;
                    lines.text += line.len().min(MAX_LINE_BYTES);
                }
                file.uncounted = false;
                return Ok(Some(lines).filter(|lines| lines.fit(all)));
            }
        }
        Ok(None)
    }

    fn hunks(&self) -> Result<Vec<Hunk>> {
        match self {
            Self::Here(patch) => hunks(patch),
            Self::Written(patch) => written_hunks(patch),
            _ => Ok(Vec::new()),
        }
    }
}

fn path_of(file: git2::DiffFile<'_>) -> Option<String> {
    file.path_bytes()
        .map(|p| String::from_utf8_lossy(p).into_owned())
}

/// What a side of a change is.
fn kind(file: &git2::DiffFile<'_>) -> EntryKind {
    match file.mode() {
        git2::FileMode::BlobExecutable => EntryKind::Executable,
        git2::FileMode::Link => EntryKind::Symlink,
        git2::FileMode::Commit => EntryKind::Submodule,
        _ => EntryKind::File,
    }
}

/// A changed file without its lines or how many changed.
fn named_only(delta: &git2::DiffDelta<'_>) -> FileDiff {
    let status = match delta.status() {
        Delta::Added | Delta::Untracked => DiffStatus::Added,
        Delta::Deleted => DiffStatus::Deleted,
        Delta::Renamed => DiffStatus::Renamed,
        Delta::Copied => DiffStatus::Copied,
        Delta::Typechange => DiffStatus::TypeChange,
        _ => DiffStatus::Modified,
    };
    let old = (status != DiffStatus::Added).then(|| delta.old_file());
    let new = (status != DiffStatus::Deleted).then(|| delta.new_file());
    let id = |f: &git2::DiffFile<'_>| Some(f.id()).filter(|id| !id.is_zero());
    FileDiff {
        old_id: old.as_ref().and_then(id),
        new_id: new.as_ref().and_then(id),
        old_kind: old.as_ref().map(kind),
        new_kind: new.as_ref().map(kind),
        old_path: old.and_then(path_of),
        new_path: new.and_then(path_of),
        status,
        additions: 0,
        deletions: 0,
        binary: false,
        collapsed: true,
        uncounted: true,
        large: false,
        slow: false,
        hunks: Vec::new(),
    }
}

/// Fills in what `patch`, the change of `file`, says about it, except for
/// its lines. Returns what those take, if it has any and that's not more than
/// `all`.
fn count_lines(patch: &Patch<'_>, file: &mut FileDiff, all: Lines) -> Result<Option<Lines>> {
    (_, file.additions, file.deletions) = patch.line_stats()?;
    file.binary = patch.delta().flags().is_binary();
    file.uncounted = false;
    file.collapsed = !file.binary;
    if file.binary {
        return Ok(None);
    }
    let mut lines = Lines { count: 0, text: 0 };
    for h in 0..patch.num_hunks() {
        let n = patch.num_lines_in_hunk(h).unwrap_or(0);
        lines.count += n;
        // Not worth counting any further.
        if !lines.fit(all) {
            return Ok(None);
        }
        for l in 0..n {
            lines.text += patch.line_in_hunk(h, l)?.content().len().min(MAX_LINE_BYTES);
        }
    }
    Ok(Some(lines).filter(|lines| lines.fit(all)))
}

pub(crate) fn hunks(patch: &Patch<'_>) -> Result<Vec<Hunk>> {
    let mut hunks = Vec::with_capacity(patch.num_hunks());
    for h in 0..patch.num_hunks() {
        let (hunk, n) = patch.hunk(h)?;
        let mut lines = Vec::with_capacity(n);
        for l in 0..n {
            let line = patch.line_in_hunk(h, l)?;
            let kind = match line.origin() {
                '+' => DiffLineKind::Added,
                '-' => DiffLineKind::Removed,
                ' ' => DiffLineKind::Context,
                _ => DiffLineKind::NoNewline,
            };
            let (content, cut) = if kind == DiffLineKind::NoNewline {
                ("\\ No newline at end of file".to_owned(), false)
            } else {
                line_text(line.content())
            };
            let numbered = kind != DiffLineKind::NoNewline;
            lines.push(DiffLine {
                kind,
                old_no: line.old_lineno().filter(|_| numbered),
                new_no: line.new_lineno().filter(|_| numbered),
                content,
                cut,
            });
        }
        hunks.push(Hunk {
            header: line_text(hunk.header()).0.trim_end().to_owned(),
            lines,
        });
    }
    Ok(hunks)
}

/// A line as it's shown: without its end, and cut off if it's very long.
/// Also returns whether it is.
pub(crate) fn line_text(line: &[u8]) -> (String, bool) {
    let line = line.strip_suffix(b"\n").unwrap_or(line);
    if line.len() <= MAX_LINE_BYTES {
        return (String::from_utf8_lossy(line).into_owned(), false);
    }
    // Not in the middle of a character.
    let end = (MAX_LINE_BYTES - 3..=MAX_LINE_BYTES).rev().find(|&at| line[at] & 0xc0 != 0x80).unwrap_or(MAX_LINE_BYTES);
    (format!("{} … ({} more bytes)", String::from_utf8_lossy(&line[..end]), line.len() - end), true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::read::tests::Scratch;
    use crate::trees::tests::endless;

    impl GitRepo {
        /// The diff of `commit` with its first parent.
        fn diff_commit(&self, commit: Oid, max_files: usize, max_lines: usize) -> Result<CommitDiff> {
            let parent = self.repo.find_commit(commit)?.parent_ids().next();
            self.diff_range(parent, commit, max_files, max_lines)
        }
    }

    #[test]
    fn diff_of_commit() {
        let s = Scratch::new();
        s.write("a.txt", "one\ntwo\nthree\n");
        s.write("old.txt", "some content that is long enough to be detected as a rename\n");
        let root = s.commit("root");
        s.write("a.txt", "one\n2\nthree\n");
        std::fs::rename(s.dir.path().join("old.txt"), s.dir.path().join("new.txt")).unwrap();
        s.write("bin.dat", "\0\x01\x02");
        let c = s.commit("change");
        let repo = s.open();

        let d = repo.diff_commit(root, 100, 1000).unwrap();
        assert_eq!(d.files.len(), 2);
        assert!(d.files.iter().all(|f| f.status == DiffStatus::Added));

        let d = repo.diff_commit(c, 100, 1000).unwrap();
        assert_eq!((d.additions, d.deletions), (1, 1));
        let a = d.files.iter().find(|f| f.path() == "a.txt").unwrap();
        let changed: Vec<_> = a.hunks[0]
            .lines
            .iter()
            .filter(|l| l.kind != DiffLineKind::Context)
            .map(|l| (l.kind, l.content.as_str()))
            .collect();
        assert_eq!(changed, [(DiffLineKind::Removed, "two"), (DiffLineKind::Added, "2")]);
        let renamed = d.files.iter().find(|f| f.path() == "new.txt").unwrap();
        assert_eq!(renamed.status, DiffStatus::Renamed);
        assert_eq!(renamed.old_path.as_deref(), Some("old.txt"));
        assert!(d.files.iter().find(|f| f.path() == "bin.dat").unwrap().binary);

        assert!(renamed.old_id.is_some() && renamed.new_id.is_some());

        for new in [true, false] {
            assert_eq!(d.files[d.position("new.txt", new).unwrap()].status, DiffStatus::Renamed);
            assert!(d.position("old.txt", new).is_none());
        }
        assert!(d.position("bin.dat", true).is_some() && d.position("bin.dat", false).is_none());

        let d = repo.diff_commit(c, 1, 1000).unwrap();
        assert_eq!((d.files.len(), d.total, d.incomplete), (1, 3, false));
        assert_eq!(d.others, ["bin.dat", "new.txt"]);

        // A very large file is reported as changed, without its lines
        // (and without being read).
        s.write("big.txt", &"line\n".repeat(MAX_DIFF_FILE_BYTES / 5 + 1));
        s.write("old.txt", "back again\n");
        std::fs::remove_file(s.dir.path().join("new.txt")).unwrap();
        let big = s.commit("a large file");
        let d = s.open().diff_commit(big, 100, 1000).unwrap();
        let file = d.files.iter().find(|f| f.path() == "big.txt").unwrap();
        assert!(file.large && file.uncounted && !file.binary && file.hunks.is_empty() && file.status == DiffStatus::Added);
        assert_eq!(d.files.len(), 3, "the others are still shown");
        let d = repo.diff_commit(c, 100, 2).unwrap();
        assert!(d.files.iter().find(|f| f.path() == "a.txt").unwrap().collapsed);
    }

    /// Files that take long to compare don't keep the others from it, nor
    /// a page waiting for all of them.
    #[test]
    fn slow_files() {
        let s = Scratch::new();
        let mut random = 7u32;
        let mut digits = |lines: usize| {
            let digits = std::iter::repeat_with(|| {
                random = random.wrapping_mul(1_103_515_245).wrapping_add(12_345);
                [b'0' + (random >> 16) as u8 % 10, b'\n']
            });
            String::from_utf8(digits.take(lines).flatten().collect()).unwrap()
        };
        let mut commit = |readme: &str| {
            s.write("README.md", readme);
            (1..=3).for_each(|i| s.write(&format!("data/{i}"), &digits(700_000 + 1000 * i)));
            // Long, but quick to compare.
            s.write("long", &(0..20_000).map(|i| format!("line {i}\n")).collect::<String>().replace("line 7000\n", readme));
            s.commit(readme)
        };
        let (old, new) = (commit("one\n"), commit("two\n"));
        let repo = s.open();
        let begun = Instant::now();
        let d = repo.diff_range(Some(old), new, 100, 1000).unwrap();
        assert!(begun.elapsed() < COMPARED_FOR * 2, "{:?}", begun.elapsed());
        let counts = |f: &FileDiff| (f.additions, f.deletions, f.hunks.len(), f.uncounted, f.collapsed, f.slow);
        let files: Vec<_> = d.files.iter().map(|f| (f.path(), counts(f))).collect();
        let (shown, slow, no_time) = ((1, 1, 1, false, false, false), (0, 0, 0, true, true, true), (0, 0, 0, true, true, false));
        assert_eq!(files, [("README.md", shown), ("data/1", slow), ("data/2", no_time), ("data/3", no_time), ("long", shown)]);
        let line = |kind, no: u32, content: &str| DiffLine {
            kind,
            old_no: (kind != DiffLineKind::Added).then_some(no),
            new_no: (kind != DiffLineKind::Removed).then_some(no),
            content: content.into(),
            cut: false,
        };
        let hunk = &d.files[4].hunks[0];
        assert_eq!(hunk.header, "@@ -6998,7 +6998,7 @@ line 6996");
        assert_eq!(hunk.lines[3..5], [line(DiffLineKind::Removed, 7001, "one"), line(DiffLineKind::Added, 7001, "two")]);
        // One that had no time has it on a page of its own.
        let d = repo.diff(Some(old), new, 100, 1000, Some("data/3")).unwrap();
        assert_eq!(counts(&d.files[0]), slow);
    }

    /// Whatever comes first, the smallest changes are shown.
    #[test]
    fn smallest_changes_first() {
        let s = Scratch::new();
        for i in 0..20 {
            s.write(&format!("same/{i}"), "line\n");
        }
        s.write("moved", &"some content that is long enough to be found again\n".repeat(20));
        let old = s.commit("old");
        s.write("a-data", &"1\n".repeat(999));
        s.write("b-data", &"2\n".repeat(700));
        s.write("c-script", "x\ny\n");
        s.write("d-data", &"3\n".repeat(250));
        s.write("e-data", &"4\n".repeat(2000));
        s.write("f-long", &"5".repeat(MAX_TEXT_BYTES / 2));
        std::fs::rename(s.dir.path().join("moved"), s.dir.path().join("new-name")).unwrap();
        for i in 0..20 {
            s.write(&format!("same/{i}"), "other\n");
        }
        let new = s.commit("new");
        let repo = s.open();
        let diff = |files, lines| repo.diff_range(Some(old), new, files, lines).unwrap();
        let shown = |d: &CommitDiff| d.files.iter().filter(|f| !f.collapsed).map(|f| f.path().to_owned()).collect::<Vec<_>>();
        let named = |d: &CommitDiff| d.files.iter().map(|f| f.path().to_owned()).collect::<Vec<_>>();
        // As if there was no limit.
        let all = diff(100, 1_000_000);
        assert_eq!((all.files.len(), all.total, shown(&all).len()), (27, 27, 27));
        // The same but for the lines of the longest.
        let d = diff(100, 1000);
        assert_eq!(named(&d), named(&all), "in the same order");
        let collapsed: Vec<&str> = d.files.iter().filter(|f| f.collapsed).map(|f| f.path()).collect();
        assert_eq!(collapsed, ["a-data", "e-data"], "700 + 250 + 2 + 20 × 2 + the long line fit");
        for (some, whole) in d.files.iter().zip(&all.files) {
            assert_eq!((some.additions, some.deletions, some.uncounted), (whole.additions, whole.deletions, false));
            assert_eq!((some.old_path.as_deref(), some.new_id), (whole.old_path.as_deref(), whole.new_id));
            if !some.collapsed {
                assert_eq!(format!("{:?}", some.hunks), format!("{:?}", whole.hunks), "{}", some.path());
            } else {
                assert!(some.hunks.is_empty());
            }
        }
        assert_eq!((d.additions, d.deletions), (all.additions, all.deletions));
        // Also those that weren't kept at first.
        assert_eq!(shown(&diff(100, 60)).len(), 23, "script, long line, rename, 20 small ones");
        assert_eq!(shown(&diff(100, 0)), ["new-name"], "nothing has no lines");
        // Those that are left out are named, and each can be asked for.
        let d = diff(3, 1000);
        assert_eq!((d.files.len(), d.total, d.others.len()), (3, 27, 24));
        assert!(d.covers("a-data") && !d.covers("e-data") && d.covers("nothing"), "{:?}", d.others);
        let unsure = CommitDiff { incomplete: true, ..d.clone() };
        assert!(unsure.covers("a-data") && !unsure.covers("nothing"));
        assert_eq!([named(&d), d.others].concat(), named(&all));
        let one = |path: &str| repo.file_diff_since(&[old], new, path, 5000).unwrap();
        let d = one("e-data");
        assert_eq!((named(&d), d.additions, d.total, d.others.len(), d.files[0].collapsed), (vec!["e-data".to_owned()], 2000, 27, 0, false));
        let renamed = &one("new-name").files[0];
        assert_eq!((renamed.status, renamed.old_path.as_deref()), (DiffStatus::Renamed, Some("moved")));
        assert!(one("moved").files.is_empty() && one("nothing").files.is_empty());
    }

    /// What git itself says has changed.
    fn by_git(s: &Scratch, old: Oid, new: Oid) -> Vec<String> {
        s.git(&["diff", "--name-status", "--no-renames", &old.to_string(), &new.to_string()]).lines().map(|l| l.replace('\t', " ")).collect()
    }

    fn names(d: &CommitDiff) -> Vec<String> {
        let status = |f: &FileDiff| match f.status {
            DiffStatus::Added => 'A',
            DiffStatus::Deleted => 'D',
            _ => 'M',
        };
        d.files.iter().map(|f| format!("{} {}", status(f), f.path())).collect()
    }

    /// Files that become folders and the other way round, with others that
    /// come between the two in git's order.
    #[test]
    fn files_and_folders_of_the_same_name() {
        let s = Scratch::new();
        for path in ["a", "a-b", "a.c", "b/x", "b/y/z", "b-", "same/x", "*", "[a]", ":(glob)*"] {
            s.write(path, &format!("the file {path}, with enough in it\n"));
        }
        let one = s.commit("one");
        for path in ["a", "a-b", "b-"] {
            std::fs::remove_file(s.dir.path().join(path)).unwrap();
        }
        std::fs::remove_dir_all(s.dir.path().join("b")).unwrap();
        for path in ["a/1", "a/2/3", "a-b/1", "b", "b-/1"] {
            s.write(path, &format!("now it's {path}, and different\n"));
        }
        s.write("*", "a star\n");
        s.write(":(glob)*", "not a pattern\n");
        let two = s.commit("two");
        let repo = s.open();
        for (old, new) in [(one, two), (two, one)] {
            let d = repo.diff_range(Some(old), new, 100, 1000).unwrap();
            assert!(!d.incomplete && d.others.is_empty());
            assert_eq!(names(&d), by_git(&s, old, new));
        }
        assert_eq!(repo.diff_range(Some(two), two, 100, 1000).unwrap().files.len(), 0);
        assert_eq!(repo.diff_range(None, two, 100, 1000).unwrap().files.len(), 10);
    }

    #[test]
    fn endless_folders() {
        let s = Scratch::new();
        s.write("file", "one\n");
        s.write("other/file", "one\n");
        s.write("f0", "a file\n");
        s.write("f0-", "another\n");
        let base = s.commit("base");
        let repo = s.open();
        let endless = repo.root(endless(&repo, 9, 10, "x\n")).unwrap();
        let who = git2::Signature::now("Ada", "ada@example.com").unwrap();
        // `base` with `endless` in the place of something.
        let with = |name: &str, file: &str| {
            let mut root = repo.repo.treebuilder(Some(&repo.repo.find_tree(repo.root(base).unwrap()).unwrap())).unwrap();
            root.insert(name, endless, 0o040000).unwrap();
            root.insert("file", repo.repo.blob(file.as_bytes()).unwrap(), 0o100644).unwrap();
            let root = repo.repo.find_tree(root.write().unwrap()).unwrap();
            repo.repo.commit(None, &who, &who, name, &root, &[]).unwrap()
        };
        let started = std::time::Instant::now();
        // Beside what changes, it doesn't matter.
        let d = repo.diff_range(Some(with("more", "one\n")), with("more", "two\n"), 100, 1000).unwrap();
        assert_eq!((names(&d), d.incomplete), (vec!["M file".to_owned()], false));
        // Where it's what changes, the first ones are shown.
        for (old, new) in [(base, with("more", "two\n")), (with("more", "two\n"), base)] {
            let d = repo.diff_range(Some(old), new, 100, 1000).unwrap();
            assert_eq!((d.files.len(), d.others.len(), d.incomplete), (100, MAX_OTHERS, true));
            assert_eq!(names(&d)[0], "M file");
        }
        // Also in the place of a file, where another change comes between.
        for (old, new) in [(base, with("f0", "two\n")), (with("f0", "two\n"), base)] {
            let d = repo.diff_range(Some(old), new, 100, 1000).unwrap();
            assert_eq!((d.files.len(), d.others.len(), d.incomplete), (100, MAX_OTHERS, true));
            assert!(d.files.iter().all(|f| f.path().starts_with("f0/")), "not the file, which has the same name: {:?}", names(&d));
        }
        assert!(started.elapsed() < std::time::Duration::from_secs(20), "took {:?}", started.elapsed());
    }

    #[test]
    fn long_lines() {
        let s = Scratch::new();
        s.write("a", "x");
        let root = s.commit("root");
        s.write("short.js", &format!("{}\nend\n", "é".repeat(MAX_LINE_BYTES)));
        // Together more than is shown, or even compared.
        let long = "z".repeat(MAX_DIFF_FILE_BYTES - 1);
        for i in 0..40 {
            s.write(&format!("long/{i:02}"), &format!("{i:02}{long}")[..MAX_DIFF_FILE_BYTES - 1]);
        }
        for i in 0..3 {
            s.write(&format!("text/{i}"), &"a line of a hundred bytes or so, with some words in it, to make it that long, as they often are.\n".repeat(20_000));
        }
        let c = s.commit("much");
        let repo = s.open();
        let d = repo.diff_within(Duration::from_secs(60), Some(root), c, 300, 1_000_000, None).unwrap();
        assert_eq!(d.files.len(), 44);
        let text: usize = d.files.iter().flat_map(|f| &f.hunks).flat_map(|h| &h.lines).map(|l| l.content.len()).sum();
        assert!(text <= MAX_TEXT_BYTES + 44 * 100, "{text}");
        let long: Vec<_> = d.files.iter().filter(|f| f.path().starts_with("long/")).collect();
        assert!(long[0].hunks[0].lines[0].content.ends_with(" more bytes)") && long[0].additions == 1);
        let compared: usize = d.files.iter().filter(|f| !f.uncounted).map(|f| std::fs::metadata(s.dir.path().join(f.path())).unwrap().len() as usize).sum();
        assert!((60 << 20..=64 << 20).contains(&compared), "{compared}");
        for small in ["short.js", "text/0", "text/2"] {
            assert!(!d.files.iter().find(|f| f.path() == small).unwrap().uncounted, "{small} comes before larger ones");
        }

        s.write("other.js", &format!("{}\nend\n", "é".repeat(MAX_LINE_BYTES)));
        let d = repo.diff_commit(s.commit("one more"), 300, 100).unwrap();
        let lines = &d.files[0].hunks[0].lines;
        let line = &lines[0].content;
        assert_eq!(line.strip_suffix(&format!(" … ({MAX_LINE_BYTES} more bytes)")).map(|l| l.chars().all(|c| c == 'é')), Some(true), "{}", &line[line.len() - 40..]);
        assert_eq!(lines[1].content, "end");
        assert!(lines[0].cut && !lines[1].cut);
        assert_eq!(line_text("ab\n".as_bytes()), ("ab".into(), false));
        assert_eq!(line_text(&vec![b'a'; MAX_LINE_BYTES]).0.len(), MAX_LINE_BYTES);
        let odd = format!("{}é!", "a".repeat(MAX_LINE_BYTES - 1));
        assert_eq!(line_text(odd.as_bytes()), (format!("{} … (3 more bytes)", "a".repeat(MAX_LINE_BYTES - 1)), true));
    }

    #[test]
    fn kinds_of_files() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let s = Scratch::new();
        let path = |name: &str| s.dir.path().join(name);
        let submodule = |commit: &str| {
            s.git(&["add", "-A"]);
            s.git(&["update-index", "--add", "--cacheinfo", &format!("160000,{commit},vendor/lib")]);
            s.git(&["commit", "-q", "-m", "x"]);
            Oid::from_str(&s.git(&["rev-parse", "HEAD"])).unwrap()
        };
        s.write("run.sh", "echo hi\n");
        s.write("file", "text\n");
        let old = submodule(&"1".repeat(40));
        std::fs::set_permissions(path("run.sh"), std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::remove_file(path("file")).unwrap();
        symlink("/etc/passwd", path("file")).unwrap();
        let new = submodule(&"2".repeat(40));
        let repo = s.open();
        let d = repo.diff_range(Some(old), new, 100, 1000).unwrap();
        let of = |name: &str| d.files.iter().filter(|f| f.path() == name).collect::<Vec<_>>();
        let lib = of("vendor/lib")[0];
        assert!(lib.is_submodule() && lib.status == DiffStatus::Modified);
        let lines: Vec<&str> = lib.hunks[0].lines.iter().map(|l| l.content.as_str()).collect();
        assert_eq!(lines, [format!("Subproject commit {}", "1".repeat(40)), format!("Subproject commit {}", "2".repeat(40))]);
        let run = of("run.sh")[0];
        assert_eq!((run.old_kind, run.new_kind), (Some(EntryKind::File), Some(EntryKind::Executable)));
        assert!(run.hunks.is_empty() && run.old_id == run.new_id);
        // One deleted and one added, with the same name.
        assert_eq!(of("file").len(), 2);
        let link = &d.files[d.position("file", true).unwrap()];
        assert_eq!((link.status, link.new_kind), (DiffStatus::Added, Some(EntryKind::Symlink)));
        let file = &d.files[d.position("file", false).unwrap()];
        assert_eq!((file.status, file.old_kind, file.side(true)), (DiffStatus::Deleted, Some(EntryKind::File), None));
    }
}
