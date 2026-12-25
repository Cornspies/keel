//! Finding a line of a file again in another version of it: comments and
//! suggestions are made on a line, and the file can change around it.

use std::time::Duration;

use git2::{DiffOptions, Oid, Patch};

use crate::compare::{Written, patch_lines, place};
use crate::{GitRepo, Result};

/// Larger files aren't compared for this.
const MAX_FILE: usize = 1024 * 1024;

/// Nor are those that take longer. Nearly all take a few milliseconds.
const MAX_TIME: Duration = Duration::from_secs(2);

/// What changed between two versions of a file.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LineMap(Vec<Change>);

/// `count` lines from `from` on became `now` others. If `count` is 0, those
/// are new after line `from`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Change {
    from: u32,
    count: u32,
    now: u32,
}

impl LineMap {
    /// Where line `line` (the first is 1) of the old version is in the new
    /// one. `None` if it was changed or removed.
    pub fn line(&self, line: u32) -> Option<u32> {
        let mut now = i64::from(line);
        for change in &self.0 {
            let after = if change.count == 0 { change.from } else { change.from.saturating_add(change.count) - 1 };
            if line > after {
                now += i64::from(change.now) - i64::from(change.count);
            } else if change.count > 0 && line >= change.from {
                return None;
            } else {
                break;
            }
        }
        u32::try_from(now).ok()
    }

    /// How much memory it takes, about.
    pub fn size(&self) -> usize {
        self.0.len() * size_of::<Change>()
    }
}

impl GitRepo {
    /// Which lines of file `old` are still in file `new` (their blobs), and
    /// where. `None` if they can't be compared: they aren't text, are larger
    /// than [`MAX_FILE`], take longer than [`MAX_TIME`], or one isn't here
    /// (any more).
    pub fn line_map(&self, old: Oid, new: Oid) -> Result<Option<LineMap>> {
        let mut blobs = Vec::new();
        for id in [old, new] {
            if self.blob_size(id).map_or(true, |size| size > MAX_FILE) {
                return Ok(None);
            }
            match self.repo.find_blob(id) {
                Ok(blob) if !blob.is_binary() => blobs.push(blob),
                _ => return Ok(None),
            }
        }
        if self.many_lines([Some(old), Some(new)], blobs.iter().map(|blob| blob.size() as u64).sum())? {
            let Written::Patch(patch) = self.compare_long([Some(old), Some(new)], 0, MAX_TIME)? else { return Ok(None) };
            let hunks = patch_lines(&patch).filter(|(sign, _)| *sign == b'@').filter_map(|(_, header)| place(header));
            return Ok(Some(LineMap(hunks.map(|at| Change { from: at.old.0, count: at.old.1, now: at.new.1 }).collect())));
        }
        let mut opts = DiffOptions::new();
        opts.context_lines(0).interhunk_lines(0);
        let patch = Patch::from_blobs(&blobs[0], None, &blobs[1], None, Some(&mut opts))?;
        let change = |h: usize| {
            let (hunk, _) = patch.hunk(h)?;
            Ok(Change { from: hunk.old_start(), count: hunk.old_lines(), now: hunk.new_lines() })
        };
        (0..patch.num_hunks()).map(change).collect::<Result<_>>().map(|changes| Some(LineMap(changes)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::read::tests::Scratch;

    #[test]
    fn lines_found_again() {
        let s = Scratch::new();
        s.write("a", "x");
        s.commit("x");
        let repo = s.open();
        let blob = |text: &str| repo.repo.blob(text.as_bytes()).unwrap();
        let text = |lines: &[&str]| lines.iter().map(|l| format!("{l}\n")).collect::<String>();
        let old = ["one", "two", "three", "four", "five", "six"];
        // Every line that's there once in both is found where it is now.
        for new in [
            &["one", "two", "three", "four", "five", "six"][..],
            &["zero", "one", "two", "three", "four", "five", "six"],
            &["one", "two", "TWO", "three", "four", "five", "six"],
            &["one", "three", "four", "FIVE", "six", "seven"],
            &["six"],
            &["one", "two", "3a", "3b", "3c", "four", "new", "six"],
            &["nothing", "of", "it"],
            &[],
        ] {
            let map = repo.line_map(blob(&text(&old)), blob(&text(new))).unwrap().unwrap();
            for (i, line) in old.iter().enumerate() {
                let now = new.iter().position(|l| l == line).map(|at| at as u32 + 1);
                assert_eq!(map.line(i as u32 + 1), now, "{line} in {new:?}: {map:?}");
            }
        }
        // At the end of a file without a last newline.
        let map = repo.line_map(blob("a\nb"), blob("0\na\nb\nc")).unwrap().unwrap();
        assert_eq!((map.line(1), map.line(2)), (Some(2), None), "b now has a newline");
        // What can't be compared.
        let missing = Oid::from_str(&"1".repeat(40)).unwrap();
        for other in [missing, blob("\0"), blob(&"line\n".repeat(MAX_FILE / 5 + 1))] {
            assert_eq!(repo.line_map(blob("a\n"), other).unwrap(), None);
            assert_eq!(repo.line_map(other, blob("a\n")).unwrap(), None);
        }
    }

    /// The same as git says, for random changes.
    #[test]
    fn random_changes() {
        let s = Scratch::new();
        s.write("a", "x");
        s.commit("x");
        let repo = s.open();
        let mut seed = 7u64;
        let mut random = |below: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed % below
        };
        for round in 0..200 {
            let old: Vec<String> = (0..random(40)).map(|i| format!("{i}")).collect();
            let mut new = old.clone();
            for i in 0..random(8) {
                let at = random(new.len() as u64 + 1) as usize;
                match random(3) {
                    0 if at < new.len() => drop(new.remove(at)),
                    1 if at < new.len() => new[at] = format!("changed {i}"),
                    _ => new.insert(at, format!("new {i}")),
                }
            }
            let blob = |lines: &[String]| repo.repo.blob(lines.iter().map(|l| format!("{l}\n")).collect::<String>().as_bytes()).unwrap();
            let map = repo.line_map(blob(&old), blob(&new)).unwrap().unwrap();
            for (i, line) in old.iter().enumerate() {
                let now = new.iter().position(|l| l == line).map(|at| at as u32 + 1);
                assert_eq!(map.line(i as u32 + 1), now, "round {round}, line {line}: {old:?} {new:?} {map:?}");
            }
        }
    }
}
