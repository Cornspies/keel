//! Comparing two versions of a long file. libgit2 is fast with files of the
//! usual length, but some long ones take it minutes (lines that repeat a
//! lot, or that were made so that its hash of them is always the same), and
//! nothing can stop it. So git compares those, in a process that can be
//! stopped. It finds the same: its code for that is what libgit2 uses.

use std::time::Duration;

use git2::Oid;

use crate::diff::{DiffLine, DiffLineKind, Hunk, line_text};
use crate::{Error, GitRepo, Result};

/// Versions of a file with more lines than this, all together, are compared
/// by git. The worst with fewer take libgit2 about a third of a second.
const MANY_LINES: usize = 10_000;

/// More than git can write about two versions of the size that are compared.
const MAX_PATCH: usize = 32 << 20;

/// The differences between two versions of a file, as git writes them (a
/// "unified diff").
pub(crate) enum Written {
    Patch(Vec<u8>),
    /// They aren't text.
    Binary,
    TookTooLong,
}

impl GitRepo {
    /// Whether these versions of a file have so many lines that libgit2
    /// shouldn't compare them. `bytes` is how large they are together.
    pub(crate) fn many_lines(&self, versions: [Option<Oid>; 2], bytes: u64) -> Result<bool> {
        if bytes <= MANY_LINES as u64 {
            return Ok(false);
        }
        let mut lines = 0;
        for id in versions.into_iter().flatten() {
            lines += self.repo.find_blob(id)?.content().iter().filter(|b| **b == b'\n').count();
        }
        Ok(lines > MANY_LINES)
    }

    /// Compares two versions of a file (its blobs, `None` where there was
    /// none), with `context` lines around what changed, for at most `time`.
    pub(crate) fn compare_long(&self, [old, new]: [Option<Oid>; 2], context: u32, time: Duration) -> Result<Written> {
        for id in [old, new].into_iter().flatten() {
            if self.repo.find_blob(id)?.is_binary() {
                return Ok(Written::Binary);
            }
        }
        let (old, new) = match (old, new) {
            (Some(old), Some(new)) => (old, new),
            (None, Some(new)) => return Ok(Written::Patch(all_lines(self.repo.find_blob(new)?.content(), b'+'))),
            (Some(old), None) => return Ok(Written::Patch(all_lines(self.repo.find_blob(old)?.content(), b'-'))),
            (None, None) => return Ok(Written::Patch(Vec::new())),
        };
        let mut cmd = self.command();
        // As libgit2 does it, and whatever the repository's attributes say.
        cmd.args(["diff", "--text", "--no-ext-diff", "--no-textconv", "--no-color", "--no-indent-heuristic", "--diff-algorithm=myers"])
            .arg(format!("--unified={context}"))
            .args([old.to_string(), new.to_string()]);
        match crate::run_bounded(&mut cmd, time, MAX_PATCH, 4096) {
            Ok(out) if out.status.success() && out.stdout.len() < MAX_PATCH => Ok(Written::Patch(out.stdout)),
            Ok(out) if out.status.success() => Ok(Written::TookTooLong),
            Ok(out) => Err(Error::Other(format!("git diff: {}", String::from_utf8_lossy(&out.stderr).trim()))),
            Err(Error::TimedOut) => Ok(Written::TookTooLong),
            Err(e) => Err(e),
        }
    }
}

/// The patch for a file that has only one version: `sign` before each line.
fn all_lines(content: &[u8], sign: u8) -> Vec<u8> {
    let lines = content.split_inclusive(|b| *b == b'\n');
    let count = lines.clone().count();
    let range = if count == 1 { "1".to_owned() } else { format!("1,{count}") };
    let header = if sign == b'+' { format!("@@ -0,0 +{range} @@\n") } else { format!("@@ -{range} +0,0 @@\n") };
    let mut patch = Vec::with_capacity(header.len() + content.len() + count + 32);
    if count == 0 {
        return patch;
    }
    patch.extend(header.as_bytes());
    for line in lines {
        patch.push(sign);
        patch.extend(line);
    }
    if !content.ends_with(b"\n") {
        patch.extend(b"\n\\ No newline at end of file\n");
    }
    patch
}

/// The lines of a patch from its first hunk on: what's in front of each
/// (`@` for the header of a hunk) and the line, with its end.
pub(crate) fn patch_lines(patch: &[u8]) -> impl Iterator<Item = (u8, &[u8])> {
    let lines = patch.split_inclusive(|b| *b == b'\n').skip_while(|line| !line.starts_with(b"@@"));
    lines.filter_map(|line| Some((*line.first()?, if line[0] == b'@' { line } else { &line[1..] })))
}

/// Where a hunk is: its first line and how many it has, in the old version
/// and in the new one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Place {
    pub old: (u32, u32),
    pub new: (u32, u32),
}

/// Reads `@@ -12,3 +14 @@ ...`.
pub(crate) fn place(header: &[u8]) -> Option<Place> {
    let mut parts = std::str::from_utf8(header.split(|b| *b == b'@').nth(2)?).ok()?.split_whitespace();
    let mut range = |sign| {
        let range = parts.next()?.strip_prefix(sign)?;
        let (first, count) = range.split_once(',').unwrap_or((range, "1"));
        Some((first.parse().ok()?, count.parse().ok()?))
    };
    Some(Place { old: range('-')?, new: range('+')? })
}

/// A patch, to show it.
pub(crate) fn hunks(patch: &[u8]) -> Result<Vec<Hunk>> {
    let mut hunks: Vec<Hunk> = Vec::new();
    let (mut old, mut new) = (0, 0);
    let next = |no: &mut u32| {
        let this = *no;
        *no += 1;
        Some(this)
    };
    for (sign, line) in patch_lines(patch) {
        if sign == b'@' {
            let place = place(line).ok_or_else(|| Error::Other("git diff wrote something unexpected".into()))?;
            (old, new) = (place.old.0, place.new.0);
            hunks.push(Hunk { header: line_text(line).0.trim_end().to_owned(), lines: Vec::new() });
            continue;
        }
        let (kind, old_no, new_no) = match sign {
            b'+' => (DiffLineKind::Added, None, next(&mut new)),
            b'-' => (DiffLineKind::Removed, next(&mut old), None),
            b'\\' => (DiffLineKind::NoNewline, None, None),
            _ => (DiffLineKind::Context, next(&mut old), next(&mut new)),
        };
        let (content, cut) = match kind {
            DiffLineKind::NoNewline => ("\\ No newline at end of file".to_owned(), false),
            _ => line_text(line),
        };
        if let Some(hunk) = hunks.last_mut() {
            hunk.lines.push(DiffLine { kind, old_no, new_no, content, cut });
        }
    }
    Ok(hunks)
}

#[cfg(test)]
mod tests {
    use git2::{DiffOptions, Patch};

    use super::*;
    use crate::diff;
    use crate::read::tests::Scratch;

    /// The same as libgit2 finds, for random files and changes.
    #[test]
    fn as_libgit2_does_it() {
        let s = Scratch::new();
        s.write("a", "x");
        s.commit("x");
        let repo = s.open();
        let mut random = 1u32;
        let mut below = |n: u32| {
            random = random.wrapping_mul(1_103_515_245).wrapping_add(12_345);
            (random >> 16) % n
        };
        let mut patches = 0;
        for round in 0..80 {
            let kinds = [2, 5, 40, 1000][round % 4];
            let mut line = |changed: bool| match below(20) {
                0 => "\n".to_owned(),
                1 => format!("fn number_{}() {{ // with a name that's longer than what's shown of it at the top of a part\n", below(kinds)),
                2 => format!("\t@@ -{},3 +4 @@\r\n", below(kinds)),
                3 if changed => format!("{}\n", "long ".repeat(1000 + below(9) as usize)),
                4 => format!("- caf\u{e9} {}\n", below(kinds)),
                _ => format!("{}\n", below(kinds)),
            };
            let old: Vec<String> = (0..round * 3).map(|_| line(false)).collect();
            let mut new = Vec::new();
            for kept in &old {
                match line(true).len() % 7 {
                    0 => {}
                    1 => new.extend([kept.clone(), line(true)]),
                    2 => new.push(line(true)),
                    _ => new.push(kept.clone()),
                }
            }
            let (mut old, mut new) = (old.concat(), new.concat());
            for (text, cut) in [(&mut old, round % 3 == 1), (&mut new, round % 5 == 2)] {
                if cut && text.ends_with('\n') {
                    text.pop();
                }
            }
            for (old, new) in [(old.as_str(), new.as_str()), (&new, &old), ("", &new), (&old, "")] {
                for context in [3, 0] {
                    let mut opts = DiffOptions::new();
                    opts.context_lines(context).interhunk_lines(0);
                    let theirs = Patch::from_buffers(old.as_bytes(), None, new.as_bytes(), None, Some(&mut opts)).unwrap();
                    let blob = |text: &str| (!text.is_empty()).then(|| repo.repo.blob(text.as_bytes()).unwrap());
                    let ours = repo.compare_long([blob(old), blob(new)], context, Duration::from_secs(60)).unwrap();
                    let Written::Patch(ours) = ours else { panic!("round {round}") };
                    assert_eq!(hunks(&ours).unwrap(), diff::hunks(&theirs).unwrap(), "round {round}");
                    let count = |of| patch_lines(&ours).filter(|(sign, _)| *sign == of).count();
                    let (_, added, removed) = theirs.line_stats().unwrap();
                    assert_eq!((count(b'+'), count(b'-'), count(b'@')), (added, removed, theirs.num_hunks()));
                    for (i, (_, header)) in patch_lines(&ours).filter(|(sign, _)| *sign == b'@').enumerate() {
                        let hunk = theirs.hunk(i).unwrap().0;
                        let place = place(header).unwrap();
                        assert_eq!((place.old, place.new), ((hunk.old_start(), hunk.old_lines()), (hunk.new_start(), hunk.new_lines())));
                    }
                    patches += usize::from(theirs.num_hunks() > 0);
                }
            }
        }
        assert!(patches > 500, "{patches}");
    }

    #[test]
    fn which_files_are_long() {
        let s = Scratch::new();
        s.write("a", "x");
        s.commit("x");
        let repo = s.open();
        let blob = |text: &str| Some(repo.repo.blob(text.as_bytes()).unwrap());
        let (half, more) = (blob(&"1\n".repeat(MANY_LINES / 2)), blob(&"1\n".repeat(MANY_LINES / 2 + 1)));
        let long = |versions| repo.many_lines(versions, 1 << 20).unwrap();
        assert!(!long([half, half]) && long([half, more]) && !long([more, None]) && long([None, blob(&"\n".repeat(MANY_LINES + 1))]));
        assert!(!repo.many_lines([half, more], MANY_LINES as u64).unwrap(), "not even read");

        let time = Duration::from_secs(9);
        assert!(matches!(repo.compare_long([half, blob("\0")], 3, time).unwrap(), Written::Binary));
        assert!(matches!(repo.compare_long([half, more], 3, Duration::ZERO).unwrap(), Written::TookTooLong));
        let missing = Oid::from_str(&"1".repeat(40)).unwrap();
        assert!(repo.compare_long([half, Some(missing)], 3, time).is_err());
    }
}
