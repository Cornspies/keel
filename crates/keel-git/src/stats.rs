//! Who committed when, for contributor and activity graphs.

use git2::Oid;

use crate::read::shorten_name;
use crate::{Error, GitRepo, Result};

/// How many files [`GitRepo::file_sizes`] looks at.
const MAX_SIZES: usize = 100_000;
/// And how much of a history's authors [`GitRepo::commit_stamps`] reads.
const MAX_STAMPS: usize = 32 * 1024 * 1024;

/// A commit's author and time, with names and addresses limited as in a
/// [`Signature`](crate::Signature).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommitStamp {
    /// Unix time the commit was authored.
    pub time: i64,
    pub name: String,
    pub email: String,
}

impl GitRepo {
    /// Passes the commits reachable from `tip` but not from `since`, without
    /// merges and newest first, to `each`. Names and emails go through
    /// `tip`'s `.mailmap`. There can be millions; [`MAX_STAMPS`] of them (in
    /// bytes) are read.
    ///
    /// Uses `git log`, which reads the commit-graph and is several times
    /// faster than walking with libgit2.
    pub fn commit_stamps(&self, tip: Oid, since: Option<Oid>, mut each: impl FnMut(CommitStamp)) -> Result<()> {
        let mut cmd = crate::command();
        cmd.arg("--git-dir")
            .arg(self.repo.path())
            .args(["-c", &self.mailmap(tip)?])
            .args(["log", "--no-merges", "--format=%at%x00%aN%x00%aE", &tip.to_string()]);
        if let Some(since) = since {
            cmd.arg(format!("^{since}"));
        }
        cmd.arg("--");
        let out = crate::run_bounded(&mut cmd, std::time::Duration::from_secs(60), MAX_STAMPS, 256 * 1024)?;
        if !out.status.success() {
            return Err(Error::Other(format!("git log: {}", String::from_utf8_lossy(&out.stderr).trim())));
        }
        for line in out.stdout.split(|b| *b == b'\n') {
            let line = String::from_utf8_lossy(line);
            let mut parts = line.splitn(3, '\0');
            if let (Some(Ok(time)), Some(name), Some(email)) = (parts.next().map(str::parse), parts.next(), parts.next()) {
                each(CommitStamp { time, name: shorten_name(name), email: shorten_name(email) });
            }
        }
        Ok(())
    }
}

impl GitRepo {
    /// Files at `commit` with their size in bytes (submodules left out),
    /// which is read without loading them: all of them, unless there are
    /// more than [`MAX_SIZES`].
    pub fn file_sizes(&self, commit: Oid) -> Result<Vec<(String, u64)>> {
        let (files, _) = self.files(commit, MAX_SIZES)?;
        files.into_iter().map(|f| Ok((f.path, self.blob_size(f.id)? as u64))).collect()
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::read::tests::Scratch;

    pub(crate) fn stamps_of(repo: &GitRepo, tip: Oid, since: Option<Oid>) -> Vec<CommitStamp> {
        let mut all = Vec::new();
        repo.commit_stamps(tip, since, |stamp| all.push(stamp)).unwrap();
        all
    }

    #[test]
    fn file_sizes() {
        let s = Scratch::new();
        s.write("src/main.rs", "fn main() {}\n");
        s.write("a b.txt", "hello");
        let tip = s.commit("files");
        let mut sizes = s.open().file_sizes(tip).unwrap();
        sizes.sort();
        assert_eq!(sizes, [("a b.txt".to_owned(), 5), ("src/main.rs".to_owned(), 13)]);
    }

    #[test]
    fn stamps() {
        let s = Scratch::new();
        let first = s.commit("one");
        s.git(&["-c", "user.name=Bob", "-c", "user.email=bob@example.com", "commit", "-q", "--allow-empty", "--author=Bob <bob@example.com>", "-m", "two"]);
        s.write(".mailmap", "Ada Lovelace <ada@example.com>\n");
        let tip = s.commit("three");
        let repo = s.open();
        let all = stamps_of(&repo, tip, None);
        assert_eq!(all.len(), 3);
        assert_eq!((all[1].name.as_str(), all[1].email.as_str()), ("Bob", "bob@example.com"));
        assert_eq!(all[2].time, 1_700_000_060);
        assert_eq!(all[0].name, "Ada Lovelace", "from .mailmap");
        let newer = stamps_of(&repo, tip, Some(first));
        assert_eq!(newer.len(), 2);
    }
}
