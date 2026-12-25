//! The branches and tags of a repository.
//!
//! git has most of them in one file, `packed-refs`, and those that changed
//! since it was written in a file each. Going through them all takes time
//! and memory for each, and nearly every page needs them (for the menu to
//! switch between them), so there's a limit, and [`GitRepo::refs_version`].

use std::cmp::Reverse;
use std::collections::HashMap;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::time::Duration;

use git2::{Oid, Reference};

use crate::push::Refs;
use crate::trees::Room;
use crate::{Error, GitRepo, Result};

/// The most branches and tags a repository can have, together: more than
/// the largest projects do. Others that people push count too, such as
/// `refs/notes/commits`, but not the ones that pull requests have.
pub const MAX_REFS: usize = 100_000;

/// Branch and tag names, newest commit first.
#[derive(Clone, Debug, Default)]
pub struct RefNames {
    pub branches: Vec<String>,
    pub tags: Vec<String>,
}

/// Room to go through the refs of the repository at `path`: libgit2 has all
/// of them in memory for that, twice, with about as much besides.
pub(crate) fn room_for_refs(path: &Path) -> Room {
    let packed = std::fs::metadata(path.join("packed-refs")).map_or(0, |m| m.len());
    Room::for_bytes(usize::try_from(packed).unwrap_or(usize::MAX).saturating_mul(4))
}

/// Calls `found` with the files in `dir` and the folders below it (which
/// needn't be there), in the same order each time.
fn each_file(dir: PathBuf, mut found: impl FnMut(&Path)) {
    let mut next = vec![(dir, true)];
    while let Some((path, is_dir)) = next.pop() {
        if !is_dir {
            found(&path);
            continue;
        }
        // Gone, if not there.
        let Ok(entries) = std::fs::read_dir(&path) else { continue };
        let start = next.len();
        next.extend(entries.flatten().filter_map(|e| Some((e.path(), e.file_type().ok()?.is_dir()))));
        next[start..].sort_unstable_by(|a, b| b.cmp(a));
    }
}

const KINDS: [&str; 2] = ["refs/heads", "refs/tags"];
/// Where the commits of pull requests are kept: `refs/pull/<number>/head`.
const PULLS: &str = "refs/pull";

impl GitRepo {
    /// Changes whenever a branch or tag does, and costs much less than
    /// listing them: the files of those that aren't in `packed-refs` are
    /// read, and that one, which is always replaced by another, is only
    /// looked at.
    pub fn refs_version(&self) -> Result<[u8; 32]> {
        self.version_of(&KINDS)
    }

    /// Changes whenever a branch, a tag or the commits of a pull request do.
    pub fn pulls_version(&self) -> Result<[u8; 32]> {
        self.version_of(&[KINDS[0], KINDS[1], PULLS])
    }

    fn version_of(&self, kinds: &[&str]) -> Result<[u8; 32]> {
        use sha2::{Digest, Sha256};
        let path = self.repo.path();
        let mut hash = Sha256::new();
        let mut add = |bytes: &[u8]| {
            hash.update((bytes.len() as u64).to_le_bytes());
            hash.update(bytes);
        };
        add(path.as_os_str().as_encoded_bytes());
        // First, as git does: when they get packed meanwhile, they are in
        // `packed-refs` before their files go.
        for kind in kinds {
            each_file(path.join(kind), |file| {
                add(file.as_os_str().as_encoded_bytes());
                add(&std::fs::read(file).unwrap_or_default());
            });
        }
        match std::fs::metadata(path.join("packed-refs")) {
            Ok(packed) => {
                add(&packed.len().to_le_bytes());
                add(format!("{:?}", packed.modified()?).as_bytes());
                #[cfg(unix)]
                {
                    use std::os::unix::fs::MetadataExt;
                    add(format!("{} {} {}.{}", packed.dev(), packed.ino(), packed.ctime(), packed.ctime_nsec()).as_bytes());
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        Ok(hash.finalize().into())
    }

    /// How many of [`MAX_REFS`] there are, or a few more: those that changed
    /// since they were packed count twice.
    pub fn count_refs(&self) -> Result<usize> {
        let path = self.repo.path();
        let pulls = path.join(PULLS);
        let mut count = 0;
        each_file(path.join("refs"), |file| count += usize::from(!file.starts_with(&pulls)));
        let packed = match std::fs::File::open(path.join("packed-refs")) {
            Ok(file) => file,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(count),
            Err(e) => return Err(e.into()),
        };
        // `<id> <name>`; other lines start with `#` or `^`.
        let mut reader = BufReader::with_capacity(64 << 10, packed);
        let mut line = Vec::new();
        while reader.read_until(b'\n', &mut line)? > 0 {
            let name = line.iter().position(|&b| b == b' ').map_or(&[][..], |space| &line[space + 1..]);
            count += usize::from(name.starts_with(b"refs/") && !name.starts_with(b"refs/pull/"));
            line.clear();
        }
        Ok(count)
    }

    /// Whether `more` branches and tags still have room, besides those there
    /// are. Fails with why, if not.
    pub fn check_ref_limit(&self, more: usize) -> Result<()> {
        if self.count_refs()?.saturating_add(more) > MAX_REFS {
            return Err(Error::TooLarge(format!("a repository can have at most {MAX_REFS} branches and tags")));
        }
        Ok(())
    }

    /// Calls `found` with each ref that matches `glob`. libgit2 has all in
    /// memory meanwhile, so don't wait for anything in there.
    fn each_ref(&self, glob: &str, mut found: impl FnMut(&Reference<'_>)) -> Result<()> {
        let _room = room_for_refs(self.repo.path());
        for r in self.repo.references_glob(glob)? {
            found(&r?);
        }
        Ok(())
    }

    /// All branches and tags.
    pub fn refs_snapshot(&self) -> Result<Refs> {
        let mut out = Refs::new();
        for kind in KINDS {
            self.each_ref(&format!("{kind}/*"), |r| {
                if let (Ok(name), Some(target)) = (r.name(), r.target()) {
                    out.insert(name.to_owned(), target);
                }
            })?;
        }
        Ok(out)
    }

    /// Branch and tag names, newest commit first, for choosing between
    /// them. Without those that don't lead to a commit, such as a tag of a
    /// file. To order them, the commits are read (15 ms for a thousand), so
    /// keep the result until [`refs_version`](Self::refs_version) changes.
    pub fn ref_names(&self) -> Result<RefNames> {
        // Many can point at the same commit.
        let mut times: HashMap<Oid, Option<i64>> = HashMap::new();
        let mut names = |kind: &str| -> Result<Vec<String>> {
            let mut found = Vec::new();
            self.each_ref(&format!("{kind}/*"), |r| {
                let time = || Some(r.peel_to_commit().ok()?.author().when().seconds());
                let time = match r.target() {
                    Some(target) => *times.entry(target).or_insert_with(time),
                    None => time(),
                };
                found.extend(time.map(|time| (time, String::from_utf8_lossy(r.shorthand_bytes()).into_owned())));
            })?;
            found.sort_by_key(|(time, _)| Reverse(*time));
            Ok(found.into_iter().map(|(_, name)| name).collect())
        };
        let [branches, tags] = KINDS.map(&mut names);
        Ok(RefNames { branches: branches?, tags: tags? })
    }

    /// The commits that pull requests have, but no branch or tag, with the
    /// number of one that each is in: the newest `max`. That takes git most
    /// of a second if some are based on an old commit of a large project, so
    /// keep the result until [`pulls_version`](Self::pulls_version) changes.
    pub fn only_in_pulls(&self, max: usize, timeout: Duration) -> Result<HashMap<Oid, i64>> {
        /// A line has an id and the name of a ref.
        const LINE: usize = 41 + 64;
        let mut cmd = crate::command();
        cmd.arg("--git-dir")
            .arg(self.repo.path())
            .args(["-c", "log.showSignature=false", "-c", "log.mailmap=false", "log", "--no-color", "--format=%H %S"])
            .arg(format!("--max-count={max}"))
            .arg(format!("--glob={PULLS}/*/head"))
            .args(["--not", "--branches", "--tags", "--"]);
        let out = crate::run_bounded(&mut cmd, timeout, max * LINE, 64 << 10)?;
        if !out.status.success() {
            return Err(Error::Other(format!("git log: {}", String::from_utf8_lossy(&out.stderr).trim())));
        }
        let in_pull = |line: &str| {
            let (id, name) = line.split_once(' ')?;
            let number = name.strip_prefix(PULLS)?.strip_prefix('/')?.strip_suffix("/head")?;
            Some((Oid::from_str(id).ok()?, number.parse().ok()?))
        };
        Ok(String::from_utf8_lossy(&out.stdout).lines().filter_map(in_pull).collect())
    }

    /// The branches that point at `commit`, at most `max`.
    pub fn branches_at(&self, commit: Oid, max: usize) -> Result<Vec<String>> {
        let mut found = Vec::new();
        self.each_ref("refs/heads/*", |r| {
            // One that names another branch is where that one is.
            if found.len() < max && r.target().or_else(|| r.resolve().ok()?.target()) == Some(commit) {
                found.push(String::from_utf8_lossy(r.shorthand_bytes()).into_owned());
            }
        })?;
        Ok(found)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::read::tests::Scratch;

    #[test]
    fn names_and_versions() {
        let s = Scratch::new();
        s.write("a", "1");
        let first = s.commit("first");
        s.git(&["tag", "v1"]);
        s.git(&["tag", "-a", "v2", "-m", "annotated"]);
        s.write("a", "2");
        let second = s.commit("second");
        s.git(&["branch", "old", &first.to_string()]);
        let names = |branches: &[&str], tags: &[&str]| {
            let found = s.open().ref_names().unwrap();
            assert_eq!((found.branches, found.tags), (branches.iter().map(|b| b.to_string()).collect(), tags.iter().map(|t| t.to_string()).collect()));
        };
        names(&["main", "old"], &["v1", "v2"]); // newest commit first
        assert_eq!(s.open().branches_at(first, 10).unwrap(), ["old"]);

        // The version changes when a ref does, and only then.
        let mut seen = Vec::new();
        let mut changed = |what: &str| {
            let version = s.open().refs_version().unwrap();
            assert_eq!(version, s.open().refs_version().unwrap());
            assert!(!seen.contains(&version), "{what}");
            seen.push(version);
        };
        changed("at first");
        s.git(&["branch", "-f", "old", &second.to_string()]);
        changed("another commit");
        s.git(&["branch", "folder/new"]);
        changed("a branch in a folder");
        s.git(&["pack-refs", "--all"]);
        changed("packed");
        s.git(&["branch", "-D", "folder/new"]);
        changed("one less in the packed ones");
        s.git(&["branch", "-f", "old", &first.to_string()]);
        changed("another commit than in the packed ones");
        s.git(&["tag", "v3"]);
        changed("a tag");
        // A branch that names another one counts too.
        s.git(&["symbolic-ref", "refs/heads/alias", "refs/heads/old"]);
        changed("another name");
        names(&["main", "alias", "old"], &["v3", "v1", "v2"]);
        assert_eq!(s.open().branches_at(first, 10).unwrap(), ["alias", "old"]);
        assert_eq!(s.open().branches_at(first, 1).unwrap(), ["alias"]);
    }

    #[test]
    fn commits_of_pull_requests() {
        let s = Scratch::new();
        let only = |max: usize| s.open().only_in_pulls(max, Duration::from_secs(30)).unwrap();
        assert_eq!(only(10), HashMap::new(), "an empty repository");
        s.write("a", "1");
        s.commit("first");
        assert_eq!(only(10), HashMap::new());
        s.write("a", "2");
        let merged = s.commit("merged");
        s.git(&["update-ref", "refs/pull/1/head", "main"]);
        s.git(&["switch", "-q", "--detach"]);
        s.write("a", "3");
        let tagged = s.commit("tagged");
        s.write("a", "4");
        let open = s.commit("open");
        s.git(&["update-ref", "refs/pull/12/head", "HEAD"]);
        s.git(&["switch", "-q", "--detach", "main"]);
        s.write("a", "5");
        let other = s.commit("another one");
        s.git(&["update-ref", "refs/pull/7/head", "HEAD"]);
        let versions = || (s.open().refs_version().unwrap(), s.open().pulls_version().unwrap());
        let before = versions();
        assert_eq!(only(10), HashMap::from([(other, 7), (tagged, 12), (open, 12)]));
        assert_eq!(only(1), HashMap::from([(other, 7)]), "the newest");
        s.git(&["update-ref", "refs/pull/8/head", &merged.to_string()]);
        let after = versions();
        assert!(before.0 == after.0 && before.1 != after.1);
        s.git(&["tag", "v1", &tagged.to_string()]);
        s.git(&["pack-refs", "--all"]);
        assert_eq!(only(10), HashMap::from([(other, 7), (open, 12)]));
    }

    #[test]
    fn counting() {
        let s = Scratch::new();
        let repo = s.open();
        assert_eq!(repo.count_refs().unwrap(), 0);
        s.write("a", "1");
        let commit = s.commit("first");
        s.git(&["tag", "-a", "v1", "-m", "annotated"]);
        s.git(&["branch", "some/branch"]);
        s.git(&["update-ref", "refs/pull/1/head", "main"]);
        s.git(&["update-ref", "refs/notes/commits", "main"]);
        assert_eq!(repo.count_refs().unwrap(), 4);
        s.git(&["pack-refs", "--all"]);
        assert_eq!(repo.count_refs().unwrap(), 4, "without the pull request, and what the tag points at");
        s.git(&["tag", "v2"]);
        assert_eq!(repo.count_refs().unwrap(), 5);

        // Until it's full.
        repo.check_ref_limit(MAX_REFS - 5).unwrap();
        assert!(matches!(repo.check_ref_limit(MAX_REFS - 4), Err(Error::TooLarge(_))));
        let packed = repo.repo.path().join("packed-refs");
        let mut text = std::fs::read_to_string(&packed).unwrap();
        for i in 0..MAX_REFS - 6 {
            text += &format!("{commit} refs/tags/w{i:06}\n");
        }
        std::fs::write(&packed, text).unwrap();
        let repo = s.open();
        repo.update_ref("refs/heads/last", Some(commit), None).unwrap();
        let started = std::time::Instant::now();
        for name in ["refs/heads/more", "refs/tags/more"] {
            assert!(matches!(repo.update_ref(name, Some(commit), None), Err(Error::TooLarge(_))), "{name}");
        }
        // Others change, go, and there are pull requests.
        repo.update_ref("refs/heads/last", Some(commit), Some(commit)).unwrap();
        repo.update_ref("refs/pull/2/head", Some(commit), None).unwrap();
        let version = repo.refs_version().unwrap();
        assert_eq!(repo.ref_names().unwrap().tags.len(), MAX_REFS - 4);
        assert_eq!(repo.refs_version().unwrap(), version);
        assert!(started.elapsed() < std::time::Duration::from_secs(10), "took {:?}", started.elapsed());
        repo.update_ref("refs/tags/v1", None, None).unwrap();
        repo.update_ref("refs/tags/more", Some(commit), None).unwrap();
    }
}
