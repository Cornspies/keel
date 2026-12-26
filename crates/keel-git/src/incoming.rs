//! What comes into a repository from outside of a push (what a mirror
//! fetches, commits copied from a fork) goes into a quarantine first, and
//! moves in once everything is there and is known to be fine.

use std::collections::HashSet;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use git2::{ObjectType, Oid};

use crate::lfs::each_object;
use crate::read::short;
use crate::trees::MAX_FOLDER;
use crate::{Error, GitRepo, Result};

/// A repository of its own in the one that something comes into, with that
/// one's configuration (its fsck checks) and borrowing its objects, so
/// that only what's new comes in. Removed when dropped. If keel stopped
/// meanwhile, [`clean_up`](crate::clean_up) removes it.
pub(crate) struct Incoming(pub(crate) PathBuf);

impl Incoming {
    /// Makes one called `name` in the repository at `repo`. It borrows the
    /// objects of the repositories `others` too.
    pub(crate) fn create(repo: &Path, name: &str, others: &[&Path]) -> Result<Self> {
        let dir = repo.join(name);
        if dir.exists() {
            std::fs::remove_dir_all(&dir)?;
        }
        let incoming = Self(dir);
        for sub in ["objects/info", "objects/pack", "refs"] {
            std::fs::create_dir_all(incoming.0.join(sub))?;
        }
        std::fs::copy(repo.join("config"), incoming.0.join("config"))?;
        std::fs::write(incoming.0.join("HEAD"), "ref: refs/heads/main\n")?;
        // Relative to its own objects folder (git resolves alternates
        // against that, not the file's): the repository's objects.
        let mut alternates = b"../../objects\n".to_vec();
        for other in others {
            alternates.extend_from_slice(std::path::absolute(other.join("objects"))?.as_os_str().as_encoded_bytes());
            alternates.push(b'\n');
        }
        std::fs::write(incoming.0.join("objects/info/alternates"), alternates)?;
        Ok(incoming)
    }

    /// [`create`](Self::create) with a name that no other has.
    pub(crate) fn unique(repo: &Path, others: &[&Path]) -> Result<Self> {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let number = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Self::create(repo, &format!("{UNIQUE_PREFIX}{}-{number}.git", std::process::id()), others)
    }

    /// Stops borrowing objects, once git has all it needed them for: what's
    /// in there is only what came in then.
    pub(crate) fn stop_borrowing(&self) -> Result<()> {
        Ok(std::fs::remove_file(self.0.join("objects/info/alternates"))?)
    }

    /// The object files that came in (paths in `objects`) and their sizes,
    /// in the order they move: loose objects first, and pack indexes last,
    /// as git looks for packs by their index.
    pub(crate) fn objects(&self) -> Result<Vec<(PathBuf, u64)>> {
        let mut found = Vec::new();
        for dir in std::fs::read_dir(self.0.join("objects"))? {
            let dir = dir?;
            let name = dir.file_name().to_string_lossy().into_owned();
            let loose = name.len() == 2 && name.bytes().all(|b| b.is_ascii_hexdigit());
            // Not `info`, which has the alternates.
            if !loose && name != "pack" {
                continue;
            }
            for file in std::fs::read_dir(dir.path())? {
                let file = file?;
                if loose || file.file_name().to_string_lossy().starts_with("pack-") {
                    found.push((Path::new(&name).join(file.file_name()), file.metadata()?.len()));
                }
            }
        }
        found.sort_by_key(|(path, _)| (path.starts_with("pack"), path.extension().is_some_and(|e| e == "idx")));
        Ok(found)
    }

    /// The size of all that's there so far, also of what is still being
    /// written.
    pub(crate) fn bytes(&self) -> u64 {
        let (mut files, mut bytes) = (HashSet::new(), 0);
        let mut folders = vec![self.0.join("objects")];
        while let Some(dir) = folders.pop() {
            for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
                match entry.metadata() {
                    Ok(m) if m.is_dir() => folders.push(entry.path()),
                    // When it's complete, git gives a file its final name
                    // before it takes the other one away.
                    Ok(m) if files.insert(m.ino()) => bytes += m.len(),
                    // Or it was removed or renamed meanwhile.
                    _ => {}
                }
            }
        }
        bytes
    }

    /// Moves `objects` (see [`objects`](Self::objects)) into the
    /// repository at `repo`. Ones moved before an error are kept there,
    /// unused, until repacking drops them. They're new there, so that it
    /// doesn't take them for old ones before anything refers to them.
    pub(crate) fn move_objects(&self, repo: &Path, objects: &[(PathBuf, u64)]) -> Result<()> {
        for (path, _) in objects {
            let to = repo.join("objects").join(path);
            if let Some(dir) = to.parent() {
                std::fs::create_dir_all(dir)?;
            }
            let from = self.0.join("objects").join(path);
            std::fs::File::open(&from)?.set_modified(SystemTime::now())?;
            std::fs::rename(from, to)?;
        }
        Ok(())
    }
}

impl Drop for Incoming {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// The largest commits and annotated tags that may come in. Whatever reads
/// one, keel or git, has all of it in memory, for each list and each page
/// that shows it, and git has no limit: a message of a gigabyte is a few
/// megabytes to push. The same goes for the lists of files in folders
/// ([`MAX_FOLDER`]).
const MAX_COMMIT: usize = 4 << 20;

/// Checks what came into the quarantine whose objects are in the folder
/// `objects`, whether refs lead to it or not (commits can be opened by
/// their ids too). Fails with [`Error::Refused`] if a repository may not
/// have it though git has nothing against it.
pub fn check_objects(objects: &Path) -> Result<()> {
    each_object(&objects_in(objects)?, check_object)
}

/// The objects in the folder `objects`, and those it says it borrows (git's
/// own quarantine for a push doesn't).
pub(crate) fn objects_in(objects: &Path) -> Result<git2::Odb<'static>> {
    crate::read::configure_libgit2();
    let odb = git2::Odb::new()?;
    odb.add_disk_alternate(&objects.to_string_lossy())?;
    Ok(odb)
}

/// [`check_objects`] for one of them.
pub(crate) fn check_object(id: Oid, size: usize, kind: ObjectType) -> Result<()> {
    let (what, takes, most) = match kind {
        ObjectType::Commit => ("commit", "takes", MAX_COMMIT),
        ObjectType::Tag => ("tag", "takes", MAX_COMMIT),
        ObjectType::Tree => ("folder", "has too many files: listing them takes", MAX_FOLDER),
        _ => return Ok(()),
    };
    if size <= most {
        return Ok(());
    }
    let these = if kind == ObjectType::Tree { "such lists" } else { "commits and tags" };
    let (has, most) = (size.div_ceil(1 << 20), most >> 20);
    Err(Error::Refused(format!("the {what} {} {takes} {has} MiB, and {these} can have at most {most} MiB", short(id))))
}

/// What those with a [unique](Incoming::unique) name are called: this, a
/// number of their own, and `.git`.
pub(crate) const UNIQUE_PREFIX: &str = "incoming-";

/// Copies the commit `tip` of the repository at `from` (a fork, say), with
/// all of its history and files, into the repository at `into`, except for
/// what's on that one's branches and tags or part of its commits `known`.
/// Changes no refs: until one points at it, what was copied is only kept
/// for some time (see [`repack_if_due`](crate::repack_if_due)).
///
/// Fails, having changed nothing, once `fits` says that it's too much, or
/// if it takes longer than `limit`. Returns how much space it takes.
///
/// git packs the objects as they are stored in `from`, where they were
/// checked when they arrived: nothing is unpacked and checked again, as a
/// fetch would, which takes any amount of memory for files that compress
/// well.
pub fn copy_commits(
    from: &Path,
    into: &Path,
    tip: Oid,
    known: &[Oid],
    limit: Duration,
    fits: impl FnMut(u64) -> Result<()>,
) -> Result<u64> {
    let mut have: Vec<Oid> = GitRepo::open(into)?.refs_snapshot()?.into_values().chain(known.iter().copied()).collect();
    have.sort_unstable();
    have.dedup();
    let bytes = copy_objects(from, into, &[tip], &have, limit, fits)?;
    GitRepo::open(into)?.repo.find_commit(tip)?;
    Ok(bytes)
}

/// [`copy_commits`], for any objects `wanted` (commits or folders) except
/// for what's part of the commits `have`.
pub(crate) fn copy_objects(
    from: &Path,
    into: &Path,
    wanted: &[Oid],
    have: &[Oid],
    limit: Duration,
    mut fits: impl FnMut(u64) -> Result<()>,
) -> Result<u64> {
    let incoming = Incoming::unique(into, &[from])?;
    let mut revs = String::new();
    for id in wanted {
        revs.push_str(&format!("{id}\n"));
    }
    for id in have {
        revs.push_str(&format!("^{id}\n"));
    }
    let mut cmd = crate::command();
    cmd.arg("--git-dir").arg(&incoming.0);
    // Files that aren't in a pack yet are read whole, unless they are larger
    // than this: then they are streamed.
    cmd.args(["-c", "core.bigFileThreshold=1m"]);
    // As they are stored: without looking for new ways to compress them.
    cmd.args(["pack-objects", "--revs", "--quiet", "--non-empty", "--delta-base-offset", "--window=0", "--threads=1"])
        .arg(incoming.0.join("objects/pack/pack"));
    let out = crate::run_watched(&mut cmd, revs.into_bytes(), limit, 64 * 1024, 64 * 1024, || fits(incoming.bytes()))?;
    if !out.status.success() {
        return Err(Error::Other(format!("git pack-objects: {}", String::from_utf8_lossy(&out.stderr).trim())));
    }
    let objects = incoming.objects()?;
    // As file systems do, which give each file whole blocks: many small
    // copies take more than their contents.
    let bytes = objects.iter().map(|(_, len)| len.next_multiple_of(4096)).sum::<u64>();
    fits(bytes)?;
    incoming.move_objects(into, &objects)?;
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::read::tests::Scratch;

    const MINUTE: Duration = Duration::from_secs(60);

    /// For what may be `max` bytes.
    fn at_most(max: u64) -> impl FnMut(u64) -> Result<()> {
        move |bytes| if bytes <= max { Ok(()) } else { Err(Error::TooLarge(format!("they take more than {max} bytes"))) }
    }

    #[test]
    fn large_commits() {
        let s = Scratch::new();
        s.write("a.txt", "a\n");
        s.commit("base");
        // Objects of their own, as in a quarantine: loose, and in a pack.
        let check = |loose: bool| {
            let incoming = tempfile::tempdir_in(s.dir.path().join(".git")).unwrap();
            let objects = incoming.path().join("objects");
            for dir in ["pack", "info"] {
                std::fs::create_dir_all(objects.join(dir)).unwrap();
            }
            let mut pack = crate::command();
            pack.current_dir(s.dir.path()).args(["pack-objects", "--all", "--quiet", "--delta-base-offset"]).arg(objects.join("pack/pack"));
            assert!(pack.stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).status().unwrap().success());
            if loose {
                let packs = std::fs::read_dir(objects.join("pack")).unwrap().map(|e| e.unwrap().path());
                let packs: Vec<PathBuf> = packs.collect();
                let pack = packs.iter().find(|p| p.extension().is_some_and(|e| e == "pack")).unwrap();
                let moved = incoming.path().join("pack");
                std::fs::rename(pack, &moved).unwrap();
                packs.iter().filter(|p| *p != pack).for_each(|p| std::fs::remove_file(p).unwrap());
                std::fs::write(incoming.path().join("HEAD"), "ref: refs/heads/main\n").unwrap();
                std::fs::create_dir(incoming.path().join("refs")).unwrap();
                let mut unpack = crate::command();
                unpack.arg("--git-dir").arg(incoming.path()).args(["unpack-objects", "-q"]).stdin(std::fs::File::open(moved).unwrap());
                assert!(unpack.status().unwrap().success());
            }
            check_objects(&objects)
        };
        s.write(".git/message", &format!("Large\n\n{}", "x".repeat(MAX_COMMIT - 1000)));
        s.git(&["commit", "-q", "--allow-empty", "-F", ".git/message"]);
        s.git(&["tag", "-a", "large", "-F", ".git/message"]);
        // Large files are fine.
        s.write("large.txt", &"x".repeat(2 * MAX_COMMIT));
        s.commit("a file");
        for loose in [true, false] {
            check(loose).unwrap();
        }
        s.write(".git/message", &format!("Too large\n\n{}", "x".repeat(MAX_COMMIT)));
        s.git(&["tag", "-a", "too-large", "-F", ".git/message"]);
        let tag = s.git(&["rev-parse", "too-large"]);
        for loose in [true, false] {
            let refused = check(loose).unwrap_err();
            let why = format!("the tag {} takes 5 MiB, and commits and tags can have at most 4 MiB", &tag[..10]);
            assert!(matches!(&refused, Error::Refused(w) if *w == why), "{refused}");
        }
        s.git(&["tag", "-d", "too-large"]);
        s.git(&["commit", "-q", "--allow-empty", "-F", ".git/message"]);
        assert!(check(false).unwrap_err().to_string().starts_with("the commit "));
        s.git(&["reset", "-q", "--soft", "HEAD~"]);
        check(false).unwrap();
        // A folder with half a million files, where nothing else is too large.
        let s = Scratch::new();
        let mut data = Vec::new();
        for i in 0..MAX_FOLDER / 28 {
            data.extend_from_slice(format!("100644 {i:07}\0").as_bytes());
            data.extend_from_slice(&[0x12; 20]);
        }
        std::fs::write(s.dir.path().join(".git/folder"), data).unwrap();
        let folder = s.git(&["hash-object", "-t", "tree", "-w", "--literally", ".git/folder"]);
        let commit = s.git(&["commit-tree", "-m", "many", &folder]);
        let refused = check_objects(&s.dir.path().join(".git/objects")).unwrap_err().to_string();
        assert_eq!(refused, format!("the folder {} has too many files: listing them takes 20 MiB, and such lists can have at most 16 MiB", &folder[..10]));
        assert!(!commit.is_empty());
        // Nothing came in.
        check_objects(&s.dir.path().join("nothing")).unwrap();
    }

    #[test]
    fn copying_from_a_fork() {
        let s = Scratch::new();
        s.write("a.txt", "base\n");
        s.commit("base");
        let root = tempfile::tempdir().unwrap();
        // git reads alternates line by line, and `#` starts a comment.
        let (base, fork) = (root.path().join("base.git"), root.path().join("#a: \"fork\".git"));
        crate::store::fork(&s.dir.path().join(".git"), &base).unwrap();
        crate::store::fork(&base, &fork).unwrap();
        let push = |to: &Path, refs: &str| s.git(&["push", "-q", "-f", to.to_str().unwrap(), refs]);
        s.git(&["checkout", "-q", "-b", "topic"]);
        s.write("dir/b.txt", &"some text\n".repeat(1000));
        let first = s.commit("first");
        s.write("dir/b.txt", &"other text\n".repeat(1000));
        let second = s.commit("second");
        push(&fork, "topic");
        // The base has moved on meanwhile, to what the fork doesn't know.
        s.git(&["checkout", "-q", "main"]);
        s.write("c.txt", "main\n");
        s.commit("main moves");
        push(&base, "main");

        let known = |id: Oid| GitRepo::open(&base).unwrap().repo.find_commit(id).is_ok();
        let quarantines = || std::fs::read_dir(&base).unwrap().flatten().filter(|e| e.file_name().to_string_lossy().starts_with(UNIQUE_PREFIX)).count();
        let err = copy_commits(&fork, &base, second, &[], MINUTE, at_most(100)).unwrap_err();
        assert!(matches!(&err, Error::TooLarge(_)), "{err}");
        assert!(!known(first) && !known(second) && quarantines() == 0);

        let refs = GitRepo::open(&base).unwrap().refs_snapshot().unwrap();
        let bytes = copy_commits(&fork, &base, second, &[], MINUTE, at_most(1 << 20)).unwrap();
        assert!([2, 3].map(|files| files * 4096).contains(&bytes), "{bytes}: a pack, its index, and maybe the reverse one");
        assert!(known(first) && known(second) && quarantines() == 0);
        assert_eq!(GitRepo::open(&base).unwrap().refs_snapshot().unwrap(), refs);
        // It's complete: nothing is borrowed from the fork.
        let check = crate::command().arg("--git-dir").arg(&base).args(["fsck", "--strict", "--connectivity-only", "--no-dangling", &second.to_string()]).output().unwrap();
        assert!(check.status.success(), "{check:?}");

        // What takes that space, no branch has.
        let taken = |others: &[Oid]| GitRepo::open(&base).unwrap().bytes_only_for(second, others).unwrap();
        let all = taken(&[]);
        assert!((300..bytes).contains(&all), "{all} of {bytes}, which counts whole files");
        let missing = Oid::from_str(&"34".repeat(20)).unwrap();
        assert_eq!((taken(&[missing]), taken(&[missing, second])), (all, 0));
        assert!((100..all).contains(&taken(&[first])), "{} of {all}", taken(&[first]));

        // What's known isn't copied again, and nor is what's on a branch.
        assert_eq!(copy_commits(&fork, &base, first, &[second], MINUTE, |_| Ok(())).unwrap(), 0);
        s.git(&["checkout", "-q", "topic"]);
        s.write("dir/b.txt", "short\n");
        let third = s.commit("third");
        push(&fork, "topic");
        let bytes = copy_commits(&fork, &base, third, &[second], MINUTE, |_| Ok(())).unwrap();
        assert!((1..=3 * 4096).contains(&bytes), "{bytes}");
        push(&base, "topic");
        assert_eq!(copy_commits(&fork, &base, third, &[], MINUTE, |_| Ok(())).unwrap(), 0);
        assert_eq!(taken(&[]), 0, "it's on a branch now");
        assert!(copy_commits(&fork, &base, Oid::from_str(&"12".repeat(20)).unwrap(), &[], MINUTE, |_| Ok(())).is_err());
        assert_eq!(quarantines(), 0);
    }

    #[test]
    fn whatever_arrives_counts() {
        let s = Scratch::new();
        s.write("a.txt", "a\n");
        s.commit("base");
        let incoming = Incoming::unique(&s.dir.path().join(".git"), &[]).unwrap();
        let borrowed = incoming.bytes();
        assert!((10..100).contains(&borrowed), "{borrowed}: only the note of where it borrows from");
        let objects = incoming.0.join("objects");
        std::fs::create_dir(objects.join("ab")).unwrap();
        for (i, name) in ["pack/tmp_pack_AbC123", "pack/pack-12.pack.temp", "tmp_pack_12.idx", "ab/cd.temp"].iter().enumerate() {
            std::fs::write(objects.join(name), vec![0; 1000 << i]).unwrap();
        }
        assert_eq!(incoming.bytes(), borrowed + 15_000);
    }

    /// Files that compress to next to nothing are copied without being
    /// unpacked.
    #[test]
    fn copying_takes_little_memory_and_time() {
        let s = Scratch::new();
        s.write("a.txt", "base\n");
        s.commit("base");
        let root = tempfile::tempdir().unwrap();
        let (base, fork) = (root.path().join("base.git"), root.path().join("fork.git"));
        crate::store::fork(&s.dir.path().join(".git"), &base).unwrap();
        crate::store::fork(&base, &fork).unwrap();
        for i in 0..4 {
            let mut data = vec![0u8; 40 << 20];
            data[0] = i;
            std::fs::write(s.dir.path().join(format!("{i}.bin")), data).unwrap();
        }
        let tip = s.commit("large");
        s.git(&["push", "-q", fork.to_str().unwrap(), "main"]);
        let bytes = copy_commits(&fork, &base, tip, &[], MINUTE, at_most(1 << 20)).unwrap();
        assert!(bytes < 500_000, "{bytes}");
        assert!(GitRepo::open(&base).unwrap().repo.find_commit(tip).is_ok());
    }
}
