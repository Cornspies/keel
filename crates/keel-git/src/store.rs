use std::path::Path;
use std::time::Duration;

use crate::{Error, GitRepo, Result};

/// Config written into every repository keel creates.
const REPO_CONFIG: &[(&str, &str)] = &[
    // Let clients do partial clones (`--filter=blob:none`).
    ("uploadpack.allowFilter", "true"),
    ("uploadpack.allowReachableSHA1InWant", "true"),
    // Use the commit-graph written by `run_maintenance` for fast history walks.
    ("core.commitGraph", "true"),
    // Writing bitmaps on repack makes clones much cheaper to serve.
    ("repack.writeBitmaps", "true"),
    ("pack.writeBitmapHashCache", "true"),
    // The server, not a background `git gc` spawned by a push, decides when
    // to do maintenance.
    ("gc.auto", "0"),
    ("receive.autogc", "false"),
    // Refuse malformed objects, and the path and `.gitmodules` tricks behind
    // git client vulnerabilities, in pushes and in what mirrors and imports
    // fetch, so nobody can serve them to people cloning from here.
    ("receive.fsckObjects", "true"),
    ("fetch.fsckObjects", "true"),
    ("transfer.fsckObjects", "true"),
];

/// Config keys with several values, all of which every repository keel
/// creates has.
const REPO_MULTI_CONFIG: &[(&str, &str)] = &[
    // Pull request refs are maintained by the server; pushes can't touch them.
    ("receive.hideRefs", "refs/pull"),
    // Replace refs would make git commands see other commits than libgit2
    // does; keel ignores them (see `crate::command`), and nobody can push
    // or fetch them.
    ("receive.hideRefs", "refs/replace"),
    ("uploadpack.hideRefs", "refs/replace"),
];

/// Creates a bare repository whose HEAD points at `default_branch`.
pub fn create_bare(path: &Path, default_branch: &str) -> Result<()> {
    if path.exists() {
        return Err(Error::Other(format!("{} already exists", path.display())));
    }
    crate::read::configure_libgit2();
    let repo = git2::Repository::init_opts(
        path,
        git2::RepositoryInitOptions::new()
            .bare(true)
            .no_reinit(true)
            .initial_head(default_branch)?,
    )?;
    drop(repo);
    apply_config(path)?;
    // libgit2 creates sample hooks; keel never runs repository hooks.
    let _ = std::fs::remove_dir_all(path.join("hooks"));
    Ok(())
}

/// Creates `dst` as a fork of the bare repository `src`: its branches,
/// tags and HEAD, but not keel's pull request refs. Uses `--no-local` so
/// transfers run `upload-pack` and `fsckObjects` without hardlinking object
/// files across repositories.
pub fn fork(src: &Path, dst: &Path) -> Result<()> {
    if dst.exists() {
        return Err(Error::Other(format!("{} already exists", dst.display())));
    }
    let mut cmd = crate::command();
    cmd.args(["clone", "--bare", "--no-local", "--quiet", "--"])
        .arg(src)
        .arg(dst);
    let out = crate::run_bounded(&mut cmd, Duration::from_secs(600), 1024 * 1024, 256 * 1024)
        .inspect_err(|_| {
            let _ = std::fs::remove_dir_all(dst);
        })?;
    if !out.status.success() {
        let _ = std::fs::remove_dir_all(dst);
        return Err(Error::Other(format!(
            "git clone: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }
    let finish = || -> Result<()> {
        let repo = crate::read::open_bare(dst)?;
        // The fork shouldn't know where its parent lives on disk.
        repo.remote_delete("origin")?;
        // An empty source has no branch for clone to copy HEAD from.
        let source_head = crate::read::open_bare(src)?
            .find_reference("HEAD")?
            .symbolic_target()?
            .map(str::to_owned);
        if let Some(target) = source_head {
            repo.set_head(&target)?;
        }
        drop(repo);
        apply_config(dst)?;
        let _ = std::fs::remove_dir_all(dst.join("hooks"));
        Ok(())
    };
    finish().inspect_err(|_| {
        let _ = std::fs::remove_dir_all(dst);
    })
}

/// Copies the bare repository `src` to `dst` for a backup: every ref
/// (including pull request refs) and the objects they need, as real copies
/// rather than hardlinks. Safe while `src` is in use: git reads the refs
/// first and then copies what they reach, so pushes or repacks meanwhile
/// can't leave the copy inconsistent.
pub fn backup(src: &Path, dst: &Path) -> Result<()> {
    if dst.exists() {
        return Err(Error::Other(format!("{} already exists", dst.display())));
    }
    let out = crate::command()
        .args(["clone", "--mirror", "--no-hardlinks", "--quiet", "--"])
        .arg(src)
        .arg(dst)
        .output()?;
    if !out.status.success() {
        let _ = std::fs::remove_dir_all(dst);
        return Err(Error::Other(format!("git clone: {}", String::from_utf8_lossy(&out.stderr).trim())));
    }
    let finish = || -> Result<()> {
        // Only the remote's configuration: deleting the remote (libgit2's
        // `remote_delete`) would delete every ref its `refs/*` refspec
        // covers, which for a mirror is all of them.
        let out = crate::command()
            .arg("--git-dir")
            .arg(dst)
            .args(["config", "--remove-section", "remote.origin"])
            .output()?;
        if !out.status.success() {
            return Err(Error::Other(format!("git config: {}", String::from_utf8_lossy(&out.stderr).trim())));
        }
        apply_config(dst)?;
        let _ = std::fs::remove_dir_all(dst.join("hooks"));
        Ok(())
    };
    finish().inspect_err(|_| {
        let _ = std::fs::remove_dir_all(dst);
    })
}

/// More loose refs than this are packed into `packed-refs`. Each loose ref
/// is a file to open whenever refs are listed, which every clone, fetch
/// and push starts with, and git never packs them by itself here
/// (`gc.auto` is off).
const MAX_LOOSE_REFS: usize = 32;
/// More packs than this are repacked into one.
const MAX_PACKS: usize = 16;
/// More loose objects than this are packed. Small pushes, edits in the
/// browser and merges all leave loose objects: a file each, uncompressed
/// against each other, and outside the bitmap index.
const MAX_LOOSE_OBJECTS: usize = 2000;

/// Runs after every push, before anything reads what was pushed. Quick:
/// - points HEAD at an existing branch if it is unborn (first push was to a
///   branch other than the default),
/// - packs refs once many are loose,
/// - updates the commit-graph incrementally (fast `git log`/last-commit).
///
/// Lock files in the way of that (see [`remove_stale_locks`]) go first.
///
/// Packing objects takes longer and can wait: see [`repack_if_due`].
pub fn run_maintenance(path: &Path) -> Result<()> {
    remove_stale_locks(path);
    fix_unborn_head(path)?;
    apply_config(path)?;
    pack_refs_if_due(path)?;
    git(path, &[
        "commit-graph", "write", "--reachable", "--changed-paths", "--split",
    ])?;
    Ok(())
}

/// Packs the repository's refs into one file once more than
/// [`MAX_LOOSE_REFS`] are files of their own.
pub fn pack_refs_if_due(path: &Path) -> Result<()> {
    if count_files(&path.join("refs"), MAX_LOOSE_REFS + 1) > MAX_LOOSE_REFS {
        git(path, &["pack-refs", "--all"])?;
    }
    Ok(())
}

/// Lock files older than this were left behind: git holds one while it
/// moves refs or writes a file, for minutes at most.
const STALE_LOCK: Duration = Duration::from_secs(3600);

/// Removes the lock files that git left in the repository at `path` when it
/// was killed (by a crash, or because memory ran out), and returns how many
/// there were. While they exist, what they lock can't change: a branch gets
/// no pushes or merges, a pull request no new commits, or the whole
/// repository no new refs.
fn remove_stale_locks(path: &Path) -> usize {
    // One after the other: two at once could both find an old lock, and
    // the slower one remove a new one that took its place.
    static REMOVING: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _one_at_a_time = REMOVING.lock().unwrap_or_else(|e| e.into_inner());
    // `HEAD.lock`, `config.lock`, `packed-refs.lock` (and its new contents)
    // are at the top. git allows no ref names that end in `.lock`.
    let is_lock = |name: &str| name.ends_with(".lock") || name == "packed-refs.new";
    let mut removed = 0;
    let mut dirs = vec![(path.to_owned(), false)];
    dirs.extend(["refs", "objects/info", "objects/pack"].map(|d| (path.join(d), d != "objects/pack")));
    while let Some((dir, deep)) = dirs.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else { continue };
        for entry in entries.flatten() {
            let Ok(kind) = entry.file_type() else { continue };
            if kind.is_dir() {
                if deep {
                    dirs.push((entry.path(), true));
                }
            } else if is_lock(&entry.file_name().to_string_lossy())
                && unchanged_for(&entry.path()).is_some_and(|age| age > STALE_LOCK)
                && std::fs::remove_file(entry.path()).is_ok()
            {
                removed += 1;
            }
        }
    }
    removed
}

/// How long ago the file at `path` last changed; for a folder, anything in
/// it. Links aren't followed. `None` if that can't be told.
fn unchanged_for(path: &Path) -> Option<Duration> {
    let mut newest = std::time::UNIX_EPOCH;
    let mut paths = vec![path.to_owned()];
    while let Some(path) = paths.pop() {
        let meta = std::fs::symlink_metadata(&path).ok()?;
        newest = newest.max(meta.modified().ok()?);
        if meta.is_dir() {
            paths.extend(std::fs::read_dir(&path).ok()?.flatten().map(|e| e.path()));
        }
    }
    newest.elapsed().ok()
}

/// What git was receiving or writing is left behind if nothing was added
/// to it for this long: the connection a push comes over is closed after
/// minutes without anything arriving.
const STALE_OBJECTS: Duration = Duration::from_secs(24 * 3600);

/// Removes what work that was cut off left in the objects folder of the
/// repository at `path`: what a push had sent before git was killed, packs
/// repacking hadn't finished, commits being copied (see `incoming.rs`), and
/// the scratch repositories of keel's own checks (see `edit.rs`). It's of
/// no use to anyone but takes space, which
/// counts towards the owner's storage. git removes such files when it
/// collects garbage, which it never does here. Returns how many there were.
fn remove_leftovers(path: &Path) -> usize {
    let mut removed = 0;
    let objects = path.join("objects");
    let pack = objects.join("pack");
    for dir in [path, &objects, &pack] {
        let Ok(entries) = std::fs::read_dir(dir) else { continue };
        for entry in entries.flatten() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            let limit = if dir == path {
                if !name.starts_with(crate::incoming::UNIQUE_PREFIX) {
                    continue;
                }
                STALE_OBJECTS
            } else if name.starts_with(crate::edit::SCRATCH_PREFIX) {
                crate::edit::STALE_SCRATCH
            } else if name.starts_with("tmp_") || (dir == pack && (name.starts_with(".tmp-") || is_push_keep(&entry.path()))) {
                STALE_OBJECTS
            } else {
                continue;
            };
            if unchanged_for(&entry.path()).is_some_and(|age| age > limit) {
                let gone = if entry.file_type().is_ok_and(|t| t.is_dir()) {
                    std::fs::remove_dir_all(entry.path())
                } else {
                    std::fs::remove_file(entry.path())
                };
                removed += usize::from(gone.is_ok());
            }
        }
    }
    removed
}

/// Removes what git left in the repository at `path` when it was cut off,
/// for repositories that nothing changes, or can change: lock files in the
/// way of it, and files that only take space. Returns how many there were.
pub fn clean_up(path: &Path) -> usize {
    remove_stale_locks(path) + remove_leftovers(path) + remove_incoming_refs(path)
}

/// Removes the refs that keel before 0.28 copied the commits of a pull
/// request to, and left behind if the browser hung up meanwhile. Nothing
/// else has them, and they kept the commits.
fn remove_incoming_refs(path: &Path) -> usize {
    let Ok(repo) = crate::read::open_bare(path) else { return 0 };
    let Ok(refs) = repo.references_glob("refs/pull/incoming-*") else { return 0 };
    refs.flatten().collect::<Vec<_>>().into_iter().filter_map(|mut r| r.delete().ok()).count()
}

/// Whether `path` is the note that git keeps next to the pack of a push
/// until its refs have moved (`pack-….keep`: "receive-pack 4711 on host"),
/// so that nothing repacks it meanwhile. Not one an administrator made.
fn is_push_keep(path: &Path) -> bool {
    path.extension().is_some_and(|e| e == "keep")
        && std::fs::read(path).is_ok_and(|text| text.starts_with(b"receive-pack ") || text.starts_with(b"fetch-pack "))
}

/// Regular files under `dir`, counted up to `limit`.
fn count_files(dir: &Path, limit: usize) -> usize {
    let mut found = 0;
    let mut dirs = vec![dir.to_owned()];
    while let Some(dir) = dirs.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else { continue };
        for entry in entries.flatten() {
            match entry.file_type() {
                Ok(kind) if kind.is_dir() => dirs.push(entry.path()),
                Ok(_) => {
                    found += 1;
                    if found >= limit {
                        return found;
                    }
                }
                Err(_) => {}
            }
        }
    }
    found
}

/// Loose objects of the repository at `path`, counted up to `limit`.
fn loose_objects(path: &Path, limit: usize) -> usize {
    let Ok(dirs) = std::fs::read_dir(path.join("objects")) else { return 0 };
    let mut found = 0;
    for dir in dirs.flatten() {
        // `objects/3f`, not `objects/pack` or `objects/info`.
        let name = dir.file_name();
        if name.len() != 2 || !name.to_str().is_some_and(|n| n.bytes().all(|b| b.is_ascii_hexdigit())) {
            continue;
        }
        if let Ok(files) = std::fs::read_dir(dir.path()) {
            found += files.flatten().count();
            if found >= limit {
                return found;
            }
        }
    }
    found
}

/// What decides whether a repository is repacked.
struct Packs {
    packs: usize,
    /// There's a bitmap index, which lets git answer a clone or fetch
    /// without walking every object.
    bitmap: bool,
    /// A pack is also another repository's (a fork's or its parent's, by
    /// hardlink): rewriting it would end that, and take its size again.
    shared: bool,
}

impl Packs {
    fn of(path: &Path) -> Self {
        let mut found = Self { packs: 0, bitmap: false, shared: false };
        let Ok(entries) = std::fs::read_dir(path.join("objects/pack")) else { return found };
        for entry in entries.flatten() {
            match entry.path().extension().and_then(|x| x.to_str()) {
                Some("pack") => {
                    found.packs += 1;
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::MetadataExt;
                        found.shared |= entry.metadata().is_ok_and(|m| m.nlink() > 1);
                    }
                }
                Some("bitmap") => found.bitmap = true,
                _ => {}
            }
        }
        found
    }
}

/// Repositories being repacked, and those a repack left without a bitmap
/// index (nothing to index): they aren't repacked for one again.
static REPACKING: std::sync::Mutex<Option<RepackState>> = std::sync::Mutex::new(None);

#[derive(Default)]
struct RepackState {
    running: std::collections::HashSet<std::path::PathBuf>,
    no_bitmap: std::collections::HashSet<std::path::PathBuf>,
}

fn repack_state<T>(f: impl FnOnce(&mut RepackState) -> T) -> T {
    let mut state = REPACKING.lock().unwrap_or_else(|e| e.into_inner());
    f(state.get_or_insert_with(RepackState::default))
}

/// Packs the repository's objects if that's due, and returns whether it
/// did. It keeps clones and fetches cheap and the repository small:
/// - a repository whose packs have no bitmap index gets one pack with one
///   (unless a pack is shared with a fork: see [`Packs::shared`]),
/// - loose objects are packed once there are more than
///   [`MAX_LOOSE_OBJECTS`], into a pack of their own,
/// - more than [`MAX_PACKS`] packs become one again.
///
/// Objects nothing refers to any more go into a pack of their own (a
/// "cruft pack") and are deleted two weeks after they were last written,
/// as `git gc` does: what a push or an edit that's still under way just
/// wrote is never taken away from it. What interrupted pushes, repacking
/// and checks left behind is removed each time.
///
/// Takes seconds for most repositories and minutes for very large ones;
/// reading and pushing carry on meanwhile. Does nothing if the repository
/// is being repacked already.
pub fn repack_if_due(path: &Path) -> Result<Repacked> {
    let key = path.to_owned();
    let (free, no_bitmap) = repack_state(|s| (s.running.insert(key.clone()), s.no_bitmap.contains(&key)));
    if !free {
        return Ok(Repacked::Nothing);
    }
    struct Done(std::path::PathBuf);
    impl Drop for Done {
        fn drop(&mut self) {
            repack_state(|s| s.running.remove(&self.0));
        }
    }
    let _done = Done(key.clone());
    remove_leftovers(path);

    let now = Packs::of(path);
    let unindexed = now.packs > 0 && !now.bitmap && !now.shared && !no_bitmap;
    let loose = loose_objects(path, MAX_LOOSE_OBJECTS + 1) > MAX_LOOSE_OBJECTS;
    let mut all = now.packs > MAX_PACKS || unindexed || (loose && now.packs == 0);
    if !all && !loose {
        return Ok(Repacked::Nothing);
    }
    if !all {
        // Only what's loose, leaving the large pack (and its bitmap) as it
        // is. `repack.writeBitmaps` is for packing everything.
        git(path, &["repack", "-d", "-q", "--no-write-bitmap-index"])?;
        // Objects nothing refers to stay loose that way.
        all = loose_objects(path, MAX_LOOSE_OBJECTS + 1) > MAX_LOOSE_OBJECTS;
    }
    if !all {
        return Ok(Repacked::Loose);
    }
    repack_all(path)?;
    if !Packs::of(path).bitmap {
        repack_state(|s| s.no_bitmap.insert(key));
    }
    Ok(Repacked::Everything)
}

/// What [`repack_if_due`] packed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Repacked {
    Nothing,
    /// Only loose objects.
    Loose,
    /// Everything: what nothing has referred to for two weeks is gone.
    Everything,
}

/// Everything into one pack with a bitmap index (see [`repack_if_due`]).
fn repack_all(path: &Path) -> Result<()> {
    git(path, &["repack", "--cruft", "--cruft-expiration=2.weeks.ago", "-d", "--write-bitmap-index", "-q"])
}

/// Writes keel's repository config; also brings repositories created by
/// older versions up to date.
fn apply_config(path: &Path) -> Result<()> {
    let mut config = crate::read::open_bare(path)?.config()?.open_level(git2::ConfigLevel::Local)?;
    for (key, value) in REPO_CONFIG {
        if config.get_string(key).ok().as_deref() != Some(value) {
            config.set_str(key, value)?;
        }
    }
    for (key, value) in REPO_MULTI_CONFIG {
        let mut present = false;
        config.multivar(key, None)?.for_each(|e| present |= e.value_bytes() == value.as_bytes())?;
        if !present {
            // Replaces values matching the pattern (none), so adds one.
            config.set_multivar(key, "^$", value)?;
        }
    }
    Ok(())
}

fn fix_unborn_head(path: &Path) -> Result<()> {
    let repo = GitRepo::open(path)?;
    let unborn = repo.repo.head().is_err();
    if unborn && let Some(branch) = repo.default_branch()? {
        repo.repo.set_head(&format!("refs/heads/{branch}"))?;
    }
    Ok(())
}

fn git(path: &Path, args: &[&str]) -> Result<()> {
    let out = crate::command().arg("-C").arg(path).args(args).output()?;
    if !out.status.success() {
        return Err(Error::Other(format!(
            "git {}: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn backups_keep_refs() {
        let s = crate::read::tests::Scratch::new();
        s.write("a.txt", "a");
        let tip = s.commit("first");
        let out = tempfile::tempdir().unwrap();
        let dst = out.path().join("copy.git");
        super::backup(s.open().repo.path(), &dst).unwrap();
        let copy = crate::GitRepo::open(&dst).unwrap();
        assert_eq!(copy.branch_tip("main"), Some(tip));
        assert_eq!(copy.default_branch().unwrap().as_deref(), Some("main"));
        assert!(git2::Repository::open_bare(&dst).unwrap().find_remote("origin").is_err());
    }
    use super::*;
    use crate::read::tests::Scratch;

    #[test]
    fn checks_pushed_objects() {
        let root = tempfile::tempdir().unwrap();
        let bare = root.path().join("r.git");
        create_bare(&bare, "main").unwrap();
        let s = Scratch::new();
        s.write("x", "1");
        let good = s.commit("good");
        // A tree with a `.git` entry, which would write into the git
        // directory of whoever checks it out on a case-insensitive system.
        let blob = git2::Oid::from_str(&s.git(&["rev-parse", "HEAD:x"])).unwrap();
        let mut tree = b"100644 .GIT\0".to_vec();
        tree.extend_from_slice(blob.as_bytes());
        std::fs::write(s.dir.path().join("tree"), &tree).unwrap();
        let tree = s.git(&["hash-object", "-t", "tree", "--literally", "-w", "tree"]);
        let bad = s.git(&["commit-tree", &tree, "-p", &good.to_string(), "-m", "bad"]);
        let push = |rev: &str| {
            std::process::Command::new("git")
                .current_dir(s.dir.path())
                .args(["push", "-q", bare.to_str().unwrap(), &format!("{rev}:refs/heads/main")])
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .output()
                .unwrap()
        };
        let refused = push(&bad);
        assert!(!refused.status.success());
        assert!(String::from_utf8_lossy(&refused.stderr).contains("hasDotgit"), "{}", String::from_utf8_lossy(&refused.stderr));
        assert!(push(&good.to_string()).status.success());
    }

    #[test]
    fn hidden_refs() {
        let root = tempfile::tempdir().unwrap();
        let bare = root.path().join("r.git");
        create_bare(&bare, "main").unwrap();
        // An older repository with only the pull request refs hidden.
        let values = |key: &str| {
            let config = git2::Repository::open_bare(&bare).unwrap().config().unwrap();
            let mut values = Vec::new();
            config.multivar(key, None).unwrap().for_each(|e| values.push(e.value().unwrap().to_owned())).unwrap();
            values
        };
        assert_eq!(values("receive.hideRefs"), ["refs/pull", "refs/replace"]);
        let mut config = git2::Repository::open_bare(&bare).unwrap().config().unwrap();
        config.remove_multivar("receive.hideRefs", "replace").unwrap();
        config.remove_multivar("uploadpack.hideRefs", ".*").unwrap();
        drop(config);
        apply_config(&bare).unwrap();
        apply_config(&bare).unwrap();
        assert_eq!(values("receive.hideRefs"), ["refs/pull", "refs/replace"]);
        assert_eq!(values("uploadpack.hideRefs"), ["refs/replace"]);

        // Pushes to refs/replace are refused.
        let s = Scratch::new();
        s.write("x", "1");
        let a = s.commit("a");
        s.write("x", "2");
        let b = s.commit("b");
        s.git(&["replace", &a.to_string(), &b.to_string()]);
        s.git(&["push", "-q", bare.to_str().unwrap(), "main"]);
        let out = std::process::Command::new("git")
            .current_dir(s.dir.path())
            .args(["push", "-q", bare.to_str().unwrap(), "refs/replace/*:refs/replace/*"])
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .output()
            .unwrap();
        assert!(!out.status.success());
        assert!(git2::Repository::open_bare(&bare).unwrap().find_reference(&format!("refs/replace/{a}")).is_err());
    }

    #[test]
    fn packs_refs_and_objects() {
        let root = tempfile::tempdir().unwrap();
        let bare = root.path().join("r.git");
        create_bare(&bare, "main").unwrap();
        let s = Scratch::new();
        s.write("a", "1");
        let first = s.commit("first");
        s.write("a", "2");
        let gone = s.commit("on a branch that's deleted");
        s.git(&["branch", "gone"]);
        s.git(&["reset", "-q", "--hard", &first.to_string()]);
        for i in 0..40 {
            s.git(&["tag", &format!("v{i}")]);
        }
        s.git(&["push", "-q", bare.to_str().unwrap(), "main", "gone", "--tags"]);
        let loose_refs = || count_files(&bare.join("refs"), usize::MAX);
        assert_eq!(loose_refs(), 42);

        // Refs: many loose ones are packed, and still resolve.
        run_maintenance(&bare).unwrap();
        assert_eq!(loose_refs(), 0);
        assert!(bare.join("packed-refs").is_file());
        let repo = GitRepo::open(&bare).unwrap();
        assert_eq!(repo.branch_tip("main"), Some(first));
        assert_eq!(repo.resolve_rev("v39"), Some(first));
        assert_eq!(repo.ref_names().unwrap().tags.len(), 40);

        // Objects: a few loose ones are left alone.
        assert!(loose_objects(&bare, usize::MAX) > 0);
        assert_eq!(repack_if_due(&bare).unwrap(), Repacked::Nothing);
        // A pack without a bitmap index (a large push, an import) is
        // repacked with one, once.
        git(&bare, &["repack", "-a", "-d", "-q", "--no-write-bitmap-index"]).unwrap();
        let packs = Packs::of(&bare);
        assert!(packs.packs == 1 && !packs.bitmap && !packs.shared);
        assert_eq!(repack_if_due(&bare).unwrap(), Repacked::Everything);
        assert!(Packs::of(&bare).bitmap);
        assert_eq!(loose_objects(&bare, usize::MAX), 0);
        assert_eq!(repack_if_due(&bare).unwrap(), Repacked::Nothing);

        // What nothing refers to any more is kept (for two weeks).
        repo.update_ref("refs/heads/gone", None, Some(gone)).unwrap();
        repack_all(&bare).unwrap();
        let repo = GitRepo::open(&bare).unwrap();
        assert_eq!(repo.commit_summary(gone).unwrap().summary, "on a branch that's deleted");
        assert_eq!(repo.commit_summary(first).unwrap().summary, "first");

        // `--no-local` gives the fork its own unshared pack without hardlinks
        // and excludes unreachable objects such as `gone`.
        let forked = root.path().join("f.git");
        fork(&bare, &forked).unwrap();
        assert!(!Packs::of(&forked).shared);
        assert!(GitRepo::open(&forked).unwrap().commit_summary(gone).is_err());
        assert_eq!(repack_if_due(&forked).unwrap(), Repacked::Everything);
        assert!(Packs::of(&forked).bitmap);
        assert_eq!(repack_if_due(&forked).unwrap(), Repacked::Nothing);
    }

    /// Makes the file or folder at `path` (all of it) `age` seconds old.
    fn age(path: &Path, age: u64) {
        if path.is_dir() {
            for entry in std::fs::read_dir(path).unwrap() {
                self::age(&entry.unwrap().path(), age);
            }
        }
        let then = std::time::SystemTime::now() - Duration::from_secs(age);
        std::fs::File::open(path).unwrap().set_modified(then).unwrap();
    }

    #[test]
    fn removing_what_was_left_behind() {
        let root = tempfile::tempdir().unwrap();
        let bare = root.path().join("r.git");
        create_bare(&bare, "main").unwrap();
        let objects = bare.join("objects");
        const HOUR: u64 = 3600;
        // Scratch repositories of a check keel stopped during and of one
        // under way, and git's of pushes: cut off two days ago, and one
        // that started then but is still sending.
        for (name, hours) in [
            ("tmp_keel-fsck-AbC123", 2),
            ("tmp_keel-fsck-XyZ789", 0),
            ("tmp_objdir-incoming-QrS456", 48),
            ("tmp_objdir-incoming-TuV123", 48),
            ("tmp_objdir-incoming-WxY456", 2),
        ] {
            std::fs::create_dir_all(objects.join(name).join("pack")).unwrap();
            std::fs::write(objects.join(name).join("pack/tmp_pack_1"), "PACK").unwrap();
            age(&objects.join(name), hours * HOUR);
        }
        std::fs::write(objects.join("tmp_objdir-incoming-TuV123/pack/tmp_pack_1"), "PACK, and more").unwrap();
        // Packs and notes about them: old, new, and an administrator's.
        for (name, text, hours) in [
            (".tmp-77-pack-1.pack", "", 48),
            ("tmp_idx_2", "", 48),
            ("tmp_pack_3", "", 2),
            ("pack-4.keep", "receive-pack 4711 on host\n", 48),
            ("pack-5.keep", "receive-pack 4712 on host\n", 2),
            ("pack-6.keep", "keep this one, please\n", 48),
        ] {
            std::fs::write(objects.join("pack").join(name), text).unwrap();
            age(&objects.join("pack").join(name), hours * HOUR);
        }
        assert_eq!(repack_if_due(&bare).unwrap(), Repacked::Nothing);
        let left = |dir: &Path| {
            let names = std::fs::read_dir(dir).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap());
            let mut names: Vec<String> = names.filter(|n| n != "info" && n != "pack").collect();
            names.sort();
            names
        };
        assert_eq!(left(&objects), ["tmp_keel-fsck-XyZ789", "tmp_objdir-incoming-TuV123", "tmp_objdir-incoming-WxY456"]);
        assert_eq!(left(&objects.join("pack")), ["pack-5.keep", "pack-6.keep", "tmp_pack_3"]);

        // Refs of pull requests that were being opened, packed or not.
        let s = Scratch::new();
        s.write("x", "1");
        let first = s.commit("first");
        s.git(&["push", "-q", bare.to_str().unwrap(), "main"]);
        let repo = GitRepo::open(&bare).unwrap();
        let refs = ["refs/pull/1/head", "refs/pull/incoming-1/head", "refs/pull/incoming-2/head"];
        for (i, name) in refs.iter().enumerate() {
            repo.update_ref(name, Some(first), None).unwrap();
            if i == 1 {
                git(&bare, &["pack-refs", "--all"]).unwrap();
            }
        }
        assert_eq!(clean_up(&bare), 2);
        assert_eq!(refs.map(|name| repo.ref_tip(name).is_some()), [true, false, false]);
        assert_eq!(clean_up(&bare), 0);
    }

    #[test]
    fn removing_stale_locks() {
        let root = tempfile::tempdir().unwrap();
        let bare = root.path().join("r.git");
        create_bare(&bare, "main").unwrap();
        let s = Scratch::new();
        s.write("x", "1");
        let first = s.commit("first");
        let push = |refs: &str| {
            let mut cmd = std::process::Command::new("git");
            cmd.current_dir(s.dir.path()).args(["push", "-q", bare.to_str().unwrap(), refs]);
            cmd.env("GIT_CONFIG_GLOBAL", "/dev/null").output().unwrap().status.success()
        };
        assert!(push("main:main") && push("main:topic/a"));
        s.write("x", "2");
        let second = s.commit("second");
        // What git leaves when it's killed while it moves refs and writes
        // the commit-graph, two hours ago; and one lock that's in use.
        let old = ["refs/heads/main.lock", "packed-refs.lock", "packed-refs.new", "config.lock", "objects/info/commit-graphs/commit-graph-chain.lock"];
        std::fs::create_dir_all(bare.join("objects/info/commit-graphs")).unwrap();
        for name in old {
            std::fs::write(bare.join(name), "").unwrap();
            age(&bare.join(name), 7200);
        }
        std::fs::write(bare.join("refs/heads/topic/a.lock"), "").unwrap();
        assert!(!push("main:main"), "locked");
        run_maintenance(&bare).unwrap();
        assert!(old.iter().all(|name| !bare.join(name).exists()));
        assert!(push("main:main"));
        assert_eq!(GitRepo::open(&bare).unwrap().branch_tip("main"), Some(second));
        assert!(!push("main:topic/a"), "a lock that may be in use stays");
        assert_eq!(GitRepo::open(&bare).unwrap().branch_tip("topic/a"), Some(first));
        assert_eq!(remove_stale_locks(&bare), 0);
    }

    #[test]
    fn create_push_and_maintain() {
        let root = tempfile::tempdir().unwrap();
        let bare = root.path().join("r.git");
        create_bare(&bare, "main").unwrap();
        assert!(create_bare(&bare, "main").is_err());
        assert!(!GitRepo::open(&bare).unwrap().has_branches().unwrap());

        // Push only a non-default branch; maintenance should adopt it as HEAD.
        let s = Scratch::new();
        s.write("x", "1");
        s.commit("x");
        s.git(&["push", "-q", bare.to_str().unwrap(), "main:trunk"]);
        run_maintenance(&bare).unwrap();

        let repo = GitRepo::open(&bare).unwrap();
        assert_eq!(repo.default_branch().unwrap().as_deref(), Some("trunk"));
        assert!(bare.join("objects/info/commit-graphs").exists());

        // Forks get branches and HEAD, not pull refs or the parent's path.
        repo.update_ref("refs/pull/1/head", repo.branch_tip("trunk"), None).unwrap();
        let forked = root.path().join("f.git");
        fork(&bare, &forked).unwrap();
        let f = GitRepo::open(&forked).unwrap();
        assert_eq!(f.default_branch().unwrap().as_deref(), Some("trunk"));
        assert_eq!(f.branch_tip("trunk"), repo.branch_tip("trunk"));
        assert_eq!(f.ref_tip("refs/pull/1/head"), None);
        assert!(f.repo.remotes().unwrap().is_empty());
        assert!(fork(&bare, &forked).is_err(), "exists");

        // Forking an empty repository keeps its default branch name.
        let empty = root.path().join("e.git");
        create_bare(&empty, "dev").unwrap();
        fork(&empty, &root.path().join("ef.git")).unwrap();
        let ef = git2::Repository::open_bare(root.path().join("ef.git")).unwrap();
        assert_eq!(ef.find_reference("HEAD").unwrap().symbolic_target().unwrap(), Some("refs/heads/dev"));
    }
}
