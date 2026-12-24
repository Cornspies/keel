//! Git LFS pointers: small files that stand for large ones, which are kept
//! outside of the repository.

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read};
use std::path::Path;
use std::process::Stdio;
use std::time::{Duration, Instant};

use git2::{ObjectType, Oid};

use crate::incoming::check_object;
use crate::{Error, GitRepo, Result, Timed};

/// How large files with a pointer are. (The shortest has 125 bytes.)
const POINTER_SIZES: std::ops::RangeInclusive<usize> = 100..=1024;
/// The most large files that a repository's commits may point to, or
/// looking for them could take all the memory there is.
const MAX_FILES: usize = 500_000;

/// The object a Git LFS pointer file refers to: (oid, size).
pub fn parse_lfs_pointer(data: &[u8]) -> Option<(String, u64)> {
    if data.len() > *POINTER_SIZES.end() {
        return None;
    }
    let text = std::str::from_utf8(data).ok()?;
    if !text.starts_with("version https://git-lfs.github.com/spec/v1\n") {
        return None;
    }
    let (mut oid, mut size) = (None, None);
    for line in text.lines() {
        if let Some(o) = line.strip_prefix("oid sha256:") {
            oid = Some(o.trim().to_owned());
        } else if let Some(s) = line.strip_prefix("size ") {
            size = s.trim().parse().ok();
        }
    }
    let oid = oid.filter(|o| o.len() == 64 && o.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)))?;
    Some((oid, size?))
}

/// The large files that pointers refer to, each once, by id.
#[derive(Default)]
struct Found(BTreeMap<String, u64>);

impl Found {
    /// Adds the one that the object `id`, of that kind and size, points to,
    /// if it does.
    fn look_at(&mut self, odb: &git2::Odb<'_>, id: Oid, size: usize, kind: ObjectType) -> Result<()> {
        if kind != ObjectType::Blob || !POINTER_SIZES.contains(&size) {
            return Ok(());
        }
        if let Some((oid, size)) = parse_lfs_pointer(odb.read(id)?.data()) {
            self.0.insert(oid, size);
            if self.0.len() > MAX_FILES {
                return Err(Error::TooLarge(format!("the commits point to more than {MAX_FILES} Git LFS files")));
            }
        }
        Ok(())
    }

    fn into_vec(self) -> Vec<(String, u64)> {
        self.0.into_iter().collect()
    }
}

/// Goes through all objects of `odb`.
pub(crate) fn each_object(odb: &git2::Odb<'_>, mut look: impl FnMut(Oid, usize, ObjectType) -> Result<()>) -> Result<()> {
    let mut looked = Ok(());
    let listed = odb.foreach(|id| {
        looked = odb.read_header(*id).map_err(Error::from).and_then(|(size, kind)| look(*id, size, kind));
        looked.is_ok()
    });
    // Stopping early is an error as well.
    looked?;
    Ok(listed?)
}

/// [`check_objects`](crate::check_objects) for the folder `objects`, and the
/// Git LFS files that what's there points to: (oid, size), without
/// duplicates.
pub(crate) fn check_and_find_pointers(objects: &Path) -> Result<Vec<(String, u64)>> {
    let odb = crate::incoming::objects_in(objects)?;
    let mut found = Found::default();
    each_object(&odb, |id, size, kind| {
        check_object(id, size, kind)?;
        found.look_at(&odb, id, size, kind)
    })?;
    Ok(found.into_vec())
}

impl GitRepo {
    /// The Git LFS files that whatever the repository holds points to:
    /// (oid, size), without duplicates. A repository just cloned (a fork)
    /// holds exactly what its branches and tags reach, so for it these are
    /// the ones of all its history, found without walking that history:
    /// listing each commit's folders can cost far more than the clone did.
    pub fn lfs_pointers_in_objects(&self) -> Result<Vec<(String, u64)>> {
        let odb = self.repo.odb()?;
        let mut found = Found::default();
        each_object(&odb, |id, size, kind| found.look_at(&odb, id, size, kind))?;
        Ok(found.into_vec())
    }

    /// The Git LFS files that commits point to which `new` (commits or
    /// annotated tags) reach and none of `old` does: every version, also
    /// those that were replaced again. Ids of nothing that's here are
    /// ignored. (oid, size), without duplicates. Fails if it takes longer
    /// than `limit`.
    pub fn lfs_pointers_between(&self, old: &[Oid], new: &[Oid], limit: Duration) -> Result<Vec<(String, u64)>> {
        let mut revs = String::new();
        for id in new {
            revs.push_str(&format!("{id}\n"));
        }
        for id in old {
            revs.push_str(&format!("^{id}\n"));
        }
        let mut cmd = self.command();
        cmd.args(["rev-list", "--ignore-missing", "--use-bitmap-index", "--objects", "--no-object-names"]);
        // Without larger files than a pointer can be. `limit` is the first
        // size that's left out.
        cmd.arg("--filter=object:type=blob").arg(format!("--filter=blob:limit={}", POINTER_SIZES.end() + 1)).arg("--stdin");
        let odb = self.repo.odb()?;
        let mut found = Found::default();
        each_line(cmd, revs.into_bytes(), limit, |line| {
            let id = std::str::from_utf8(line).map_err(|e| Error::Other(e.to_string()))?;
            let id = Oid::from_str(id)?;
            // What was asked for is listed too, whatever it is.
            let (size, kind) = odb.read_header(id)?;
            found.look_at(&odb, id, size, kind)
        })?;
        Ok(found.into_vec())
    }
}

/// Runs `cmd` with `input` as its stdin, and hands each line it writes to
/// `each`. Fails if that takes longer than `limit`, or if it does.
fn each_line(mut cmd: std::process::Command, input: Vec<u8>, limit: Duration, mut each: impl FnMut(&[u8]) -> Result<()>) -> Result<()> {
    cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    let mut child = cmd.spawn()?;
    let watched = crate::watch(child.id(), crate::Whose::Keel);
    let mut stdin = child.stdin.take().expect("piped");
    let stdout = child.stdout.take().expect("piped");
    let stderr = child.stderr.take().expect("piped");
    // Stops git if anything below fails, which ends the threads.
    let mut git = crate::ChildGuard::new(child);
    // Fails if git ends before reading it all; its status says why.
    std::thread::spawn(move || drop(std::io::Write::write_all(&mut stdin, &input)));
    let errors = std::thread::spawn(move || crate::read_capped_bytes(stderr, 64 << 10));
    let mut lines = BufReader::new(Timed::new(stdout, Instant::now() + limit));
    let mut line = Vec::new();
    loop {
        line.clear();
        match (&mut lines).take(64 << 10).read_until(b'\n', &mut line) {
            Ok(0) => break,
            Ok(_) => each(line.strip_suffix(b"\n").unwrap_or(&line))?,
            Err(e) if e.kind() == std::io::ErrorKind::TimedOut => return Err(Error::TimedOut),
            Err(e) => return Err(e.into()),
        }
    }
    if git.wait()?.success() {
        return Ok(());
    }
    if watched.stopped().is() {
        return Err(Error::NoMemory);
    }
    let why = errors.join().unwrap_or_default();
    Err(Error::Other(format!("git: {}", String::from_utf8_lossy(&why).trim())))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::read::tests::Scratch;

    const MINUTE: Duration = Duration::from_secs(60);

    fn pointer(c: &str) -> String {
        format!("version https://git-lfs.github.com/spec/v1\noid sha256:{}\nsize 1\n", c.repeat(64))
    }

    /// What's found for files that `pointer(c)` made, for each `c` of `them`.
    fn files<const N: usize>(them: [&str; N]) -> [(String, u64); N] {
        them.map(|c| (c.repeat(64), 1))
    }

    #[test]
    fn parsing() {
        let oid = "a".repeat(64);
        let p = format!("version https://git-lfs.github.com/spec/v1\noid sha256:{oid}\nsize 12345\n");
        assert_eq!(parse_lfs_pointer(p.as_bytes()), Some((oid, 12345)));
        assert_eq!(parse_lfs_pointer(b"just a file"), None);
        assert_eq!(parse_lfs_pointer(p.replace("sha256:a", "sha256:Z").as_bytes()), None);
        let shortest = p.replace("12345\n", "1");
        assert!(parse_lfs_pointer(shortest.as_bytes()).is_some() && POINTER_SIZES.contains(&shortest.len()));
        let longest = format!("{p}{}", "x".repeat(1024 - p.len()));
        assert!(parse_lfs_pointer(longest.as_bytes()).is_some() && POINTER_SIZES.contains(&longest.len()));
        assert_eq!(parse_lfs_pointer(format!("{longest}x").as_bytes()), None);
    }

    #[test]
    fn every_version() {
        let s = Scratch::new();
        // model.bin was "a", then "b", next to files that never change.
        s.write("docs/readme.txt", "text");
        s.write("model.bin", &pointer("a"));
        s.commit("first");
        s.write("model.bin", &pointer("b"));
        s.commit("second");
        // Only a tag reaches "c"; nothing reaches "d" any more.
        s.git(&["checkout", "-q", "-b", "side"]);
        s.write("art/logo.bin", &pointer("c"));
        s.commit("logo");
        s.git(&["tag", "-a", "v1", "-m", "One"]);
        s.git(&["checkout", "-q", "-b", "gone", "main"]);
        s.write("model.bin", &pointer("d"));
        s.commit("dropped");
        s.git(&["checkout", "-q", "main"]);
        s.git(&["branch", "-q", "-D", "side", "gone"]);
        // Tags of a file and of a submodule's commit, which isn't here.
        let file = s.git(&["rev-parse", "HEAD:docs/readme.txt"]);
        s.git(&["tag", "-a", "file", "-m", "a file", &file]);
        s.git(&["update-index", "--add", "--cacheinfo", &format!("160000,{},lib", "1".repeat(40))]);
        s.git(&["commit", "-q", "-m", "submodule"]);

        let id = |name: &str| Oid::from_str(&s.git(&["rev-parse", name])).unwrap();
        let between = |old: &[&str], new: &[&str]| {
            let ids = |names: &[&str]| names.iter().map(|n| id(n)).collect::<Vec<_>>();
            s.open().lfs_pointers_between(&ids(old), &ids(new), MINUTE).unwrap()
        };
        let all = ["main", "v1", "file"];
        for with_bitmaps in [false, true] {
            if with_bitmaps {
                s.git(&["repack", "-q", "-a", "-d", "-b"]);
                let packs = std::fs::read_dir(s.dir.path().join(".git/objects/pack")).unwrap().flatten();
                assert!(packs.filter(|f| f.path().extension().is_some_and(|e| e == "bitmap")).count() == 1);
            }
            assert_eq!(between(&[], &all), files(["a", "b", "c"]));
            assert_eq!(between(&["main~2"], &all), files(["b", "c"]));
            assert_eq!(between(&["main"], &["v1"]), files(["c"]));
            assert!(between(&["v1"], &["main~2"]).is_empty());
            assert!(between(&[], &["file"]).is_empty());
            assert!(between(&[], &[]).is_empty());
        }
        // Versions that were replaced again.
        s.git(&["checkout", "-q", "-b", "topic", "main"]);
        for c in ["e", "f"] {
            s.write("model.bin", &pointer(c));
            s.commit(c);
        }
        assert_eq!(between(&["main"], &["topic"]), files(["e", "f"]));
        // What isn't here doesn't count.
        let unknown = Oid::from_str(&"c".repeat(40)).unwrap();
        let found = s.open().lfs_pointers_between(&[unknown, id("main")], &[id("topic"), unknown], MINUTE).unwrap();
        assert_eq!(found, files(["e", "f"]));
        assert!(matches!(s.open().lfs_pointers_between(&[], &[id("topic")], Duration::ZERO), Err(Error::TimedOut)));

        s.git(&["checkout", "-q", "main"]);
        s.git(&["branch", "-q", "-D", "topic"]);
        // A copy holds only what's reachable.
        let copy = tempfile::tempdir().unwrap();
        crate::fork(&s.dir.path().join(".git"), &copy.path().join("fork.git")).unwrap();
        let copied = crate::GitRepo::open(&copy.path().join("fork.git")).unwrap();
        assert_eq!(copied.lfs_pointers_in_objects().unwrap(), files(["a", "b", "c"]));
        // Nothing in an empty one.
        assert!(Scratch::new().open().lfs_pointers_in_objects().unwrap().is_empty());
    }
}
