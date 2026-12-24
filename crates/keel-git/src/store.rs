use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::mirror::{RawRefs, matching_refs};
use crate::transport::sparing;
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

/// Longest that copying a repository for a fork may take.
const FORK_TIME: Duration = Duration::from_secs(600);

/// Creates `dst` as a fork of the bare repository `src`: its branches,
/// tags and HEAD, with what they reach. keel's refs of pull requests, and
/// what only those reach, stay behind.
///
/// git packs the objects as they are stored in `src`, where they were
/// checked when they arrived. A clone would unpack and check all of them
/// again, which takes about twenty times as long, and any amount of memory
/// for files that compress well. The copy has no bitmap index, which would
/// take longer than the rest: it gets one from [`repack_if_due`].
pub fn fork(src: &Path, dst: &Path) -> Result<()> {
    let from = crate::read::open_bare(src)?;
    let head = from.find_reference("HEAD")?.symbolic_target()?.map(str::to_owned);
    // The refs first, then what they reach: that stays, whatever is pushed
    // meanwhile.
    let refs = matching_refs(src, &["refs/heads/*", "refs/tags/*"])?;
    create_bare(dst, "main")?;
    let copy = || -> Result<()> {
        if !refs.is_empty() {
            let mut cmd = crate::command();
            cmd.arg("--git-dir").arg(src);
            for setting in sparing(PACKING_THREADS) {
                cmd.args(["-c", &setting]);
            }
            cmd.args(["pack-objects", "--revs", "--quiet", "--delta-base-offset", "--use-bitmap-index"])
                .arg(dst.join("objects/pack/pack"));
            let tips: String = refs.values().map(|id| format!("{id}\n")).collect();
            let out = crate::run_watched(&mut cmd, tips.into_bytes(), FORK_TIME, 64 << 10, 64 << 10, || Ok(()))?;
            if !out.status.success() {
                return Err(Error::Other(format!("git pack-objects: {}", String::from_utf8_lossy(&out.stderr).trim())));
            }
            pack_new_refs(dst, &refs)?;
        }
        if let Some(head) = head {
            crate::read::open_bare(dst)?.set_head(&head)?;
        }
        Ok(())
    };
    copy().inspect_err(|_| {
        let _ = std::fs::remove_dir_all(dst);
    })
}

/// Writes `refs` as the `packed-refs` of the repository at `path`, which has
/// no refs yet: a file for each, as git makes them first, takes a while for
/// many.
fn pack_new_refs(path: &Path, refs: &RawRefs) -> Result<()> {
    let repo = crate::read::open_bare(path)?;
    let odb = repo.odb()?;
    // For annotated tags, the line after says what they point at.
    let mut packed = b"# pack-refs with: peeled fully-peeled sorted \n".to_vec();
    for (name, id) in refs {
        packed.extend_from_slice(format!("{id} ").as_bytes());
        packed.extend_from_slice(name);
        packed.push(b'\n');
        if odb.read_header(*id)?.1 == git2::ObjectType::Tag {
            let target = repo.find_object(*id, None)?.peel(git2::ObjectType::Any)?.id();
            packed.extend_from_slice(format!("^{target}\n").as_bytes());
        }
    }
    let mut file = std::fs::File::create(path.join("packed-refs"))?;
    std::io::Write::write_all(&mut file, &packed)?;
    Ok(file.sync_all()?)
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
/// More loose objects than this are packed, or larger ones than this
/// together. Small pushes, edits in the browser and merges all leave loose
/// objects: a file each, uncompressed against each other, and outside the
/// bitmap index. git also compresses each again for every clone, which
/// takes about a second for this many bytes.
const MAX_LOOSE_OBJECTS: usize = 2000;
const MAX_LOOSE_BYTES: u64 = 32 << 20;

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
    git(path, &["commit-graph", "write", "--reachable", "--changed-paths", MAX_FILTERS, "--split"], STEP_TIME)
}

/// Longest that git may take for one of these steps, and for packing all of
/// a repository's objects.
const STEP_TIME: Duration = Duration::from_secs(600);
const REPACK_TIME: Duration = Duration::from_secs(3600);

/// For how many new commits the commit-graph gets what they change (a
/// "Bloom filter" each) at once: ten seconds' worth. The histories of single
/// files take longer without.
const MAX_FILTERS: &str = "--max-new-filters=100000";

/// Threads that look for differences between files when a repository is
/// packed, if there are as many processors.
const PACKING_THREADS: usize = 4;

/// Packs the repository's refs into one file once more than
/// [`MAX_LOOSE_REFS`] are files of their own.
pub fn pack_refs_if_due(path: &Path) -> Result<()> {
    if count_files(&path.join("refs"), MAX_LOOSE_REFS + 1) > MAX_LOOSE_REFS {
        git(path, &["pack-refs", "--all"], STEP_TIME)?;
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

/// Whether the repository at `path` has more loose objects than it should.
fn too_loose(path: &Path) -> bool {
    let (objects, bytes) = loose_objects(path);
    objects > MAX_LOOSE_OBJECTS || bytes > MAX_LOOSE_BYTES
}

/// How many loose objects the repository at `path` has, and their size,
/// counted until there are too many.
fn loose_objects(path: &Path) -> (usize, u64) {
    let (mut objects, mut bytes) = (0, 0);
    let Ok(dirs) = std::fs::read_dir(path.join("objects")) else { return (0, 0) };
    for dir in dirs.flatten() {
        // `objects/3f`, not `objects/pack` or `objects/info`.
        let name = dir.file_name();
        if name.len() != 2 || !name.to_str().is_some_and(|n| n.bytes().all(|b| b.is_ascii_hexdigit())) {
            continue;
        }
        for file in std::fs::read_dir(dir.path()).into_iter().flatten().flatten() {
            objects += 1;
            bytes += file.metadata().map_or(0, |m| m.len());
        }
        if objects > MAX_LOOSE_OBJECTS || bytes > MAX_LOOSE_BYTES {
            break;
        }
    }
    (objects, bytes)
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

static REPACKING: std::sync::Mutex<Option<RepackState>> = std::sync::Mutex::new(None);

#[derive(Default)]
struct RepackState {
    /// Repositories being repacked.
    running: HashSet<PathBuf>,
    /// Those that a repack left without a bitmap index (nothing to index):
    /// they aren't repacked for one again.
    no_bitmap: HashSet<PathBuf>,
    /// When packing failed for others, by itself or by taking too long.
    failed: HashMap<PathBuf, Instant>,
}

/// How long until packing a repository is tried again after it failed.
const RETRY_PACKING: Duration = Duration::from_secs(24 * 3600);

fn repack_state<T>(f: impl FnOnce(&mut RepackState) -> T) -> T {
    let mut state = REPACKING.lock().unwrap_or_else(|e| e.into_inner());
    f(state.get_or_insert_with(RepackState::default))
}

/// Packs the repository's objects if that's due, and returns whether it
/// did. It keeps clones and fetches cheap and the repository small:
/// - a repository whose packs have no bitmap index gets one pack with one
///   (unless a pack is shared with a fork: see [`Packs::shared`]),
/// - loose objects are packed once there are more than
///   [`MAX_LOOSE_OBJECTS`], or [`MAX_LOOSE_BYTES`] of them, into a pack of
///   their own,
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
/// is being repacked already, or for a day after that failed.
pub fn repack_if_due(path: &Path) -> Result<Repacked> {
    let key = path.to_owned();
    if !repack_state(|s| s.running.insert(key.clone())) {
        return Ok(Repacked::Nothing);
    }
    struct Done(PathBuf);
    impl Drop for Done {
        fn drop(&mut self) {
            repack_state(|s| s.running.remove(&self.0));
        }
    }
    let _done = Done(key.clone());
    remove_leftovers(path);

    let (no_bitmap, failed) = repack_state(|s| {
        s.failed.retain(|_, at| at.elapsed() < RETRY_PACKING);
        (s.no_bitmap.contains(&key), s.failed.contains_key(&key))
    });
    if failed {
        return Ok(Repacked::Nothing);
    }
    let packed = pack_objects_if_due(path, no_bitmap);
    match &packed {
        Ok(Repacked::Everything) if !Packs::of(path).bitmap => {
            repack_state(|s| s.no_bitmap.insert(key));
        }
        // Not because of what's in it.
        Ok(_) | Err(Error::NoMemory) => {}
        Err(_) => {
            repack_state(|s| s.failed.insert(key, Instant::now()));
        }
    }
    packed
}

fn pack_objects_if_due(path: &Path, no_bitmap: bool) -> Result<Repacked> {
    let now = Packs::of(path);
    let unindexed = now.packs > 0 && !now.bitmap && !now.shared && !no_bitmap;
    let loose = too_loose(path);
    let mut all = now.packs > MAX_PACKS || unindexed || (loose && now.packs == 0);
    if !all && !loose {
        return Ok(Repacked::Nothing);
    }
    if !all {
        // Only what's loose, leaving the large pack (and its bitmap) as it
        // is. `repack.writeBitmaps` is for packing everything.
        repack(path, &["-d", "-q", "--no-write-bitmap-index"])?;
        // Objects nothing refers to stay loose that way.
        all = too_loose(path);
    }
    if !all {
        return Ok(Repacked::Loose);
    }
    repack_all(path)?;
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
    repack(path, &["--cruft", "--cruft-expiration=2.weeks.ago", "-d", "--write-bitmap-index", "-q"])
}

fn repack(path: &Path, args: &[&str]) -> Result<()> {
    let settings = sparing(PACKING_THREADS);
    let settings = settings.iter().flat_map(|setting| ["-c", setting]);
    git(path, &settings.chain(["repack"]).chain(args.iter().copied()).collect::<Vec<_>>(), REPACK_TIME)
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

/// Runs git in the repository at `path`, for as long as `limit` at most.
fn git(path: &Path, args: &[&str], limit: Duration) -> Result<()> {
    let out = crate::run_bounded(crate::command().arg("-C").arg(path).args(args), limit, 64 << 10, 64 << 10)?;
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
        assert!(loose_objects(&bare).0 > 0 && !too_loose(&bare));
        assert_eq!(repack_if_due(&bare).unwrap(), Repacked::Nothing);
        // A pack without a bitmap index (a large push, an import) is
        // repacked with one, once.
        repack(&bare, &["-a", "-d", "-q", "--no-write-bitmap-index"]).unwrap();
        let packs = Packs::of(&bare);
        assert!(packs.packs == 1 && !packs.bitmap && !packs.shared);
        assert_eq!(repack_if_due(&bare).unwrap(), Repacked::Everything);
        assert!(Packs::of(&bare).bitmap);
        assert_eq!(loose_objects(&bare), (0, 0));
        // Large ones count for more.
        let large = bare.join("objects/ab/cdef");
        std::fs::create_dir_all(large.parent().unwrap()).unwrap();
        std::fs::File::create(&large).unwrap().set_len(MAX_LOOSE_BYTES + 1).unwrap();
        assert!(too_loose(&bare));
        std::fs::remove_file(&large).unwrap();
        assert_eq!(repack_if_due(&bare).unwrap(), Repacked::Nothing);

        // What nothing refers to any more is kept (for two weeks).
        repo.update_ref("refs/heads/gone", None, Some(gone)).unwrap();
        repack_all(&bare).unwrap();
        let repo = GitRepo::open(&bare).unwrap();
        assert_eq!(repo.commit_summary(gone).unwrap().summary, "on a branch that's deleted");
        assert_eq!(repo.commit_summary(first).unwrap().summary, "first");

        // A fork has a pack of its own, which gets its index later, and
        // nothing that's unreachable, such as `gone`.
        let forked = root.path().join("f.git");
        fork(&bare, &forked).unwrap();
        let packs = Packs::of(&forked);
        assert!(packs.packs == 1 && !packs.bitmap && !packs.shared);
        assert!(GitRepo::open(&forked).unwrap().commit_summary(gone).is_err());
        assert_eq!(repack_if_due(&forked).unwrap(), Repacked::Everything);
        assert!(Packs::of(&forked).bitmap);
        assert_eq!(repack_if_due(&forked).unwrap(), Repacked::Nothing);
    }

    #[test]
    fn failed_packing_waits() {
        let root = tempfile::tempdir().unwrap();
        let bare = root.path().join("r.git");
        create_bare(&bare, "main").unwrap();
        let s = Scratch::new();
        s.write("a", "1");
        let first = s.commit("first");
        s.git(&["push", "-q", bare.to_str().unwrap(), "main"]);
        repack(&bare, &["-a", "-d", "-q", "--no-write-bitmap-index"]).unwrap();
        // A branch whose commit isn't there stops git.
        let missing = bare.join("refs/heads/missing");
        std::fs::write(&missing, format!("{}\n", "1".repeat(40))).unwrap();
        assert!(repack_if_due(&bare).is_err());
        std::fs::remove_file(&missing).unwrap();
        assert_eq!(repack_if_due(&bare).unwrap(), Repacked::Nothing, "it isn't tried again so soon");
        let key = bare.clone();
        repack_state(|s| s.failed.insert(key, Instant::now().checked_sub(RETRY_PACKING).unwrap()));
        assert_eq!(repack_if_due(&bare).unwrap(), Repacked::Everything);
        assert_eq!(GitRepo::open(&bare).unwrap().branch_tip("main"), Some(first));
    }

    #[test]
    fn forks_look_the_same() {
        let root = tempfile::tempdir().unwrap();
        let (bare, forked) = (root.path().join("r.git"), root.path().join("f.git"));
        create_bare(&bare, "main").unwrap();
        let s = Scratch::new();
        s.write("src/a", "1");
        s.commit("first");
        s.git(&["tag", "v1"]);
        s.git(&["tag", "-a", "v2", "-m", "two"]);
        // Tags of a tag, a folder and a file.
        s.git(&["tag", "-a", "of-a-tag", "-m", "of a tag", "v2"]);
        s.git(&["tag", "-a", "of-a-folder", "-m", "of a folder", "HEAD:src"]);
        s.git(&["tag", "of-a-file", "HEAD:src/a"]);
        s.git(&["branch", "topic/a"]);
        let push = |refs: &[&str]| s.git(&[&["push", "-q", bare.to_str().unwrap()], refs].concat());
        push(&["main", "topic/a", "--tags"]);
        run_maintenance(&bare).unwrap();
        repack(&bare, &["-a", "-d", "-q"]).unwrap();
        // More, which isn't in the pack, and a pull request's.
        s.write("src/a", "2");
        s.commit("second");
        push(&["main", "main:topic-b"]);
        s.write("src/a", "3");
        let pulled = s.commit("of a pull request");
        push(&["main:refs/heads/temporary"]);
        let repo = GitRepo::open(&bare).unwrap();
        repo.update_ref("refs/pull/1/head", Some(pulled), None).unwrap();
        repo.update_ref("refs/heads/temporary", None, Some(pulled)).unwrap();

        fork(&bare, &forked).unwrap();
        let run = |path: &Path, args: &[&str]| {
            let out = crate::command().arg("-C").arg(path).args(args).output().unwrap();
            assert!(out.status.success(), "{args:?}: {}", String::from_utf8_lossy(&out.stderr));
            String::from_utf8(out.stdout).unwrap()
        };
        let list = |path: &Path| run(path, &["ls-remote", path.to_str().unwrap(), "HEAD", "refs/heads/*", "refs/tags/*"]);
        assert_eq!(list(&forked), list(&bare));
        assert!(list(&forked).contains("refs/tags/of-a-tag^{}"));
        run(&forked, &["fsck", "--full", "--strict"]);
        assert!(GitRepo::open(&forked).unwrap().commit_summary(pulled).is_err());
        // And it goes on from there.
        s.git(&["push", "-q", forked.to_str().unwrap(), "main", "HEAD:refs/tags/v3", ":refs/tags/v1", ":refs/tags/v2"]);
        let repo = GitRepo::open(&forked).unwrap();
        assert_eq!(repo.branch_tip("main"), Some(pulled));
        run_maintenance(&forked).unwrap();
        run(&forked, &["pack-refs", "--all"]);
        assert_eq!(repo.ref_names().unwrap().tags, ["v3", "of-a-tag"]);
        run(&forked, &["fsck", "--full", "--strict"]);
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
                git(&bare, &["pack-refs", "--all"], STEP_TIME).unwrap();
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
