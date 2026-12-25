//! Listing files for indexing.

use std::collections::HashMap;
use std::time::Duration;

use git2::Oid;

use crate::trees::{Item, Limits, WHOLE_COMMIT};
use crate::{Error, GitRepo, Result};

/// The most files that are ever listed: more than there are in the largest
/// projects.
pub const MAX_FILES: usize = WHOLE_COMMIT.entries;

/// A `.gitmodules` larger than this isn't read.
const MAX_SUBMODULES_FILE: usize = 1 << 20;

/// A file or link in a commit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileRef {
    pub path: String,
    pub id: Oid,
}

/// The command that writes the file `blob` to stdout, for sending one too
/// large to hold in memory: git reads it from the repository at `path`
/// piece by piece (unless it's stored as a difference to another version,
/// which git has to put together first).
pub fn cat_blob_command(path: &std::path::Path, blob: Oid) -> std::process::Command {
    let mut cmd = crate::git();
    cmd.arg("--git-dir")
        .arg(path)
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default());
    crate::standard_env(&mut cmd)
        // Below `core.bigFileThreshold` (512 MiB by default) git loads a
        // file before writing it.
        .args(["-c", "core.bigFileThreshold=1m", "cat-file", "blob"])
        .arg(blob.to_string());
    cmd
}

/// Files that differ between two commits.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct FileChanges {
    /// Added or modified, with their new contents.
    pub changed: Vec<FileRef>,
    pub deleted: Vec<String>,
}

impl GitRepo {
    /// The files and links in `commit`, sorted by path; and whether these
    /// are all of them. If there are more than `max`, folders included, some
    /// are left out.
    pub fn files(&self, commit: Oid, max: usize) -> Result<(Vec<FileRef>, bool)> {
        let mut files = Vec::new();
        let complete = self.each_file(self.root(commit)?, Limits { entries: max, ..WHOLE_COMMIT }, |path, item| {
            if item.is_file() {
                files.push(FileRef { path: String::from_utf8_lossy(path).into_owned(), id: item.id });
            }
        })?;
        files.sort_unstable_by(|a, b| a.path.cmp(&b.path));
        Ok((files, complete))
    }

    /// Whether `commit` has no more files than can be listed. A few small
    /// folders can have billions of them, by containing each other.
    pub fn can_list(&self, commit: Oid) -> Result<bool> {
        match self.each_file(self.root(commit)?, WHOLE_COMMIT, |_, _| {}) {
            Err(Error::TooLarge(_)) => Ok(false),
            listed => listed,
        }
    }

    /// Files and links changed between `old` and `new` (renames as delete +
    /// add), sorted by path. `None` if there are more than `max`.
    pub fn changed_files(&self, old: Oid, new: Oid, max: usize) -> Result<Option<FileChanges>> {
        let mut out = FileChanges::default();
        let compared = self.compare(
            Some(self.root(old)?),
            Some(self.root(new)?),
            Limits { entries: max, ..WHOLE_COMMIT },
            |_, _| true,
            |changed| {
                let path = || String::from_utf8_lossy(changed.path).into_owned();
                match (changed.old.filter(|&i| Item::is_file(i)), changed.new.filter(|&i| Item::is_file(i))) {
                    (_, Some(new)) => out.changed.push(FileRef { path: path(), id: new.id }),
                    (Some(_), None) => out.deleted.push(path()),
                    // Submodules.
                    (None, None) => {}
                }
            },
        )?;
        Ok(compared.complete.then_some(out))
    }

    /// The `.gitmodules` of `commit`, which says where its submodules are,
    /// unless it's too large for that.
    pub fn submodules_file(&self, commit: Oid) -> Result<Option<Oid>> {
        let file = self.blob_info(commit, ".gitmodules")?;
        Ok(file.filter(|file| file.size <= MAX_SUBMODULES_FILE && !file.is_link).map(|file| file.id))
    }

    /// The addresses of submodules by their paths, from the file `modules`
    /// (see [`submodules_file`](Self::submodules_file)): as somebody wrote
    /// them there.
    pub fn submodule_addresses(&self, modules: Oid) -> Result<HashMap<String, String>> {
        const TIMEOUT: Duration = Duration::from_secs(10);
        let mut cmd = self.command();
        cmd.args(["config", "--no-includes", "-z", &format!("--blob={modules}")]);
        cmd.args(["--get-regexp", r"^submodule\..*\.(path|url)$"]);
        let out = crate::run_bounded(&mut cmd, TIMEOUT, 4 * MAX_SUBMODULES_FILE, 64 * 1024)?;
        // 1 if there are none, or it's damaged.
        if !matches!(out.status.code(), Some(0 | 1)) {
            return Err(Error::Other(format!("git config: {}", String::from_utf8_lossy(&out.stderr).trim())));
        }
        let mut found: HashMap<&str, (Option<&str>, Option<&str>)> = HashMap::new();
        let settings = std::str::from_utf8(&out.stdout).unwrap_or_default();
        for (key, value) in settings.split('\0').filter_map(|setting| setting.split_once('\n')) {
            if let Some(name) = key.strip_suffix(".path") {
                found.entry(name).or_default().0 = Some(value);
            } else if let Some(name) = key.strip_suffix(".url") {
                found.entry(name).or_default().1 = Some(value);
            }
        }
        Ok(found.into_values().filter_map(|(path, address)| Some((path?.to_owned(), address?.to_owned()))).collect())
    }

    /// Size of a blob without loading it.
    pub fn blob_size(&self, id: Oid) -> Result<usize> {
        let (size, _) = self.repo.odb()?.read_header(id)?;
        Ok(size)
    }

    /// A blob's content and whether it looks binary.
    pub fn blob_by_id(&self, id: Oid) -> Result<Option<(Vec<u8>, bool)>> {
        match self.repo.find_blob(id) {
            Ok(b) => Ok(Some((b.content().to_vec(), b.is_binary()))),
            Err(e) if e.code() == git2::ErrorCode::NotFound => Ok(None),
            Err(e) => Err(e.into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::read::tests::Scratch;

    #[test]
    fn submodules() {
        let s = Scratch::new();
        s.write("a", "1");
        let none = s.commit("no submodules");
        s.write(
            ".gitmodules",
            "[submodule \"lib.x\"]\n\tpath = libs/x\n\turl = https://example.com/x.git\n[Submodule \"b\"]\nPATH = \"libs/b \\\"c\\\"\"\nurl = ../b\n\
             [submodule \"no path\"]\n\turl = https://example.com/none\n[submodule \"flag\"]\n\tpath\n\turl = x\n[other \"o\"]\n\tpath = o\n\turl = o\n",
        );
        let some = s.commit("submodules");
        s.write(".gitmodules", "[submodule \"x\"\n");
        let damaged = s.commit("damaged");
        let repo = s.open();
        let file = |commit| repo.submodules_file(commit).unwrap();
        assert_eq!(file(none), None);
        assert!(repo.submodule_addresses(file(damaged).unwrap()).unwrap().is_empty());
        let mut found: Vec<_> = repo.submodule_addresses(file(some).unwrap()).unwrap().into_iter().collect();
        found.sort();
        let is = |path: &str, address: &str| (path.to_owned(), address.to_owned());
        assert_eq!(found, [is("libs/b \"c\"", "../b"), is("libs/x", "https://example.com/x.git")]);
        // That git fails doesn't mean that there are none.
        std::fs::write(repo.repo.path().join("config"), "[").unwrap();
        assert!(repo.submodule_addresses(file(some).unwrap()).is_err());
    }

    #[test]
    fn lists_and_diffs_files() {
        let s = Scratch::new();
        s.write("a.txt", "1");
        s.write("dir/b.txt", "1");
        let c1 = s.commit("one");
        s.write("a.txt", "2");
        std::fs::remove_file(s.dir.path().join("dir/b.txt")).unwrap();
        s.write("c.txt", "x");
        let c2 = s.commit("two");
        let repo = s.open();

        let (files, complete) = repo.files(c1, MAX_FILES).unwrap();
        assert!(complete);
        assert_eq!(files.iter().map(|f| f.path.as_str()).collect::<Vec<_>>(), ["a.txt", "dir/b.txt"]);
        let (first, complete) = repo.files(c1, 2).unwrap();
        assert_eq!((first.len(), complete), (1, false), "the folder counts as well");
        assert!(repo.can_list(c1).unwrap());
        assert!(repo.changed_files(c1, c2, 2).unwrap().is_none());
        assert_eq!(repo.changed_files(c1, c1, 0).unwrap().unwrap(), FileChanges::default());
        let changes = repo.changed_files(c1, c2, MAX_FILES).unwrap().unwrap();
        let changed: Vec<&str> = changes.changed.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(changed, ["a.txt", "c.txt"]);
        assert_eq!(changes.deleted, ["dir/b.txt"]);
        let id = changes.changed[1].id;
        assert_eq!(repo.blob_size(id).unwrap(), 1);
        assert_eq!(repo.blob_by_id(id).unwrap().unwrap(), (b"x".to_vec(), false));
        let out = super::cat_blob_command(repo.repo.path(), id).output().unwrap();
        assert!(out.status.success());
        assert_eq!(out.stdout, b"x");

        // Submodules aren't files, also where one was; links are.
        s.git(&["rm", "-q", "--cached", "a.txt"]);
        s.git(&["update-index", "--add", "--cacheinfo", &format!("160000,{c1},a.txt")]);
        s.git(&["update-index", "--add", "--cacheinfo", &format!("160000,{c1},lib")]);
        s.git(&["update-index", "--cacheinfo", &format!("120000,{id},c.txt")]);
        s.git(&["commit", "-q", "-m", "three"]);
        let c3 = git2::Oid::from_str(&s.git(&["rev-parse", "HEAD"])).unwrap();
        let repo = s.open();
        let changes = repo.changed_files(c2, c3, MAX_FILES).unwrap().unwrap();
        let link = FileRef { path: "c.txt".into(), id };
        assert_eq!((&changes.changed[..], &changes.deleted[..]), (&[link.clone()][..], &["a.txt".to_owned()][..]));
        assert_eq!(repo.files(c3, MAX_FILES).unwrap(), (vec![link], true));
        let changes = repo.changed_files(c3, c2, MAX_FILES).unwrap().unwrap();
        assert_eq!((changes.changed.len(), changes.deleted.len()), (2, 0));
    }
}
