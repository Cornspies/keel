use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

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
/// The copy has no bitmap index, which would take longer than the rest: it
/// gets one from [`repack_if_due`].
pub fn fork(src: &Path, dst: &Path) -> Result<()> {
    // The refs first, then what they reach: that stays, whatever is pushed
    // meanwhile.
    let refs = matching_refs(src, &["refs/heads/*", "refs/tags/*"])?;
    copy(src, dst, &refs, FORK_TIME)
}

/// Copies `refs`, HEAD, and the objects that they reach from the repository
/// at `from` to a new one at `to`. Nothing is written into `from`.
///
/// git packs the objects as they are stored in `from`, where they were
/// checked when they arrived. A clone would unpack and check all of them
/// again, which takes about twenty times as long, and any amount of memory
/// for files that compress well.
fn copy(from: &Path, to: &Path, refs: &RawRefs, limit: Duration) -> Result<()> {
    let head = crate::read::open_bare(from)?.find_reference("HEAD")?.symbolic_target()?.map(str::to_owned);
    create_bare(to, "main")?;
    let copy = || -> Result<()> {
        if !refs.is_empty() {
            // It borrows the objects meanwhile: git makes its files where it
            // finds its own, and `to` can be on another file system.
            let borrowing = to.join("objects/info/alternates");
            let mut objects = std::path::absolute(from.join("objects"))?.into_os_string().into_encoded_bytes();
            objects.push(b'\n');
            std::fs::create_dir_all(to.join("objects/info"))?;
            std::fs::write(&borrowing, objects)?;
            let mut cmd = crate::command();
            cmd.arg("--git-dir").arg(to);
            for setting in sparing(PACKING_THREADS) {
                cmd.args(["-c", &setting]);
            }
            cmd.args(["pack-objects", "--revs", "--quiet", "--delta-base-offset", "--use-bitmap-index"])
                .arg(to.join("objects/pack/pack"));
            let tips: String = refs.values().map(|id| format!("{id}\n")).collect();
            let out = crate::run_watched(&mut cmd, tips.into_bytes(), limit, 64 << 10, 64 << 10, || Ok(()))?;
            if !out.status.success() {
                return Err(Error::Other(format!("git pack-objects: {}", String::from_utf8_lossy(&out.stderr).trim())));
            }
            std::fs::remove_file(borrowing)?;
            pack_new_refs(to, refs)?;
        }
        if let Some(head) = head {
            crate::read::open_bare(to)?.set_head(&head)?;
        }
        Ok(())
    };
    copy().inspect_err(|_| {
        let _ = std::fs::remove_dir_all(to);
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
/// (including those of pull requests), HEAD, and the objects they reach.
/// Safe while `src` is in use: the refs are read first, and what they reach
/// stays, whatever is pushed or repacked meanwhile. Fails if something is
/// damaged: git compares the checksums of what it copies.
///
/// `src` can belong to another account (if root makes the backup, say).
pub fn backup(src: &Path, dst: &Path) -> Result<()> {
    let mut list = crate::command();
    list.arg("--git-dir").arg(src).args(["for-each-ref", "--format=%(objectname) %(refname)"]);
    let out = crate::run_bounded(&mut list, STEP_TIME, usize::MAX, 64 << 10)?;
    // It goes on after refs that can't be read or whose commits are missing,
    // and only says so.
    if !out.status.success() || !out.stderr.is_empty() {
        return Err(Error::Other(format!("git for-each-ref: {}", String::from_utf8_lossy(&out.stderr).trim())));
    }
    let mut refs = RawRefs::new();
    for line in out.stdout.split(|&b| b == b'\n') {
        if let Some(space) = line.iter().position(|&b| b == b' ') {
            let id = git2::Oid::from_str(&String::from_utf8_lossy(&line[..space]))?;
            refs.insert(line[space + 1..].to_owned(), id);
        }
    }
    copy(src, dst, &refs, REPACK_TIME)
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
    write_commit_graph(path, "--split")
}

/// Longest that git may take for one of these steps, and for packing all of
/// a repository's objects.
const STEP_TIME: Duration = Duration::from_secs(600);
const REPACK_TIME: Duration = Duration::from_secs(3600);

/// For how many new commits the commit-graph gets what they change (a
/// "Bloom filter" each) at once: ten seconds' worth. The histories of single
/// files take longer without.
const MAX_FILTERS: &str = "--max-new-filters=100000";

/// Writes the commit-graph for the commits that branches and tags have. Not
/// for those that only pull requests have: anybody can open those, and it can
/// take several times the space of their commits, which would count for the
/// repository's owner.
fn write_commit_graph(path: &Path, how: &str) -> Result<()> {
    let tips = matching_refs(path, &["refs/heads/*", "refs/tags/*"])?;
    let tips: String = tips.values().map(|id| format!("{id}\n")).collect();
    let args = ["commit-graph", "write", "--stdin-commits", "--changed-paths", MAX_FILTERS, how];
    run(path, &args, tips.into_bytes(), STEP_TIME, 0).map(drop)
}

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
    let mut newest = UNIX_EPOCH;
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

/// Whether `path`, from a repository's folder on, is something that git or
/// keel is still writing there: what a fetch or a copy brings before it's
/// accepted, the packs that repacking makes, and scratch repositories. Once
/// it's complete it gets another name, or it's removed.
///
/// Not what a push brings. If that's stopped, git leaves it there for
/// [`clean_up`], a day later: many could fill the disk without anybody
/// noticing.
pub fn is_unfinished(path: &Path) -> bool {
    let parts: Vec<_> = path.iter().take(4).map(|part| part.to_string_lossy()).collect();
    match parts.iter().map(|part| part.as_ref()).collect::<Vec<&str>>()[..] {
        [name] => name == crate::mirror::INCOMING || name.starts_with(crate::incoming::UNIQUE_PREFIX),
        ["objects", name] => name.starts_with("tmp_") && !name.starts_with(PUSHED_PREFIX),
        ["objects", "pack", name] => name.starts_with("tmp_") || name.starts_with(".tmp-"),
        _ => false,
    }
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

/// The repository's loose objects: what's in `objects/3f`, say, not
/// `objects/pack` or `objects/info`.
fn loose_files(path: &Path) -> impl Iterator<Item = PathBuf> {
    let list = |dir: PathBuf| std::fs::read_dir(dir).into_iter().flatten().flatten();
    list(path.join("objects"))
        .filter(|dir| dir.file_name().to_str().is_some_and(|n| n.len() == 2 && n.bytes().all(|b| b.is_ascii_hexdigit())))
        .flat_map(move |dir| list(dir.path()))
        .map(|file| file.path())
}

/// How many loose objects the repository at `path` has, and their size,
/// counted until there are too many.
fn loose_objects(path: &Path) -> (usize, u64) {
    let (mut objects, mut bytes) = (0, 0);
    for file in loose_files(path) {
        objects += 1;
        bytes += std::fs::metadata(file).map_or(0, |m| m.len());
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
/// Objects that nothing refers to any more (the commits that a forced push
/// replaced, say) are looked for once a week. They're set aside in a pack
/// of their own (a "cruft pack") whenever everything is packed, and deleted
/// two weeks after that, or soon if somebody asks for it (see
/// [`delete_unused_soon`]). What interrupted pushes, repacking and checks
/// left behind is removed each time.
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
    if let Some(asked) = deleting_unused_since(path)
        && asked.elapsed().is_ok_and(|ago| ago >= SETTLED)
        && !arriving_since_before(path, asked)
    {
        delete_unused(path, asked)?;
        return Ok(Repacked::Everything);
    }
    let now = Packs::of(path);
    let unindexed = now.packs > 0 && !now.bitmap && !now.shared && !no_bitmap;
    let loose = too_loose(path);
    let mut all = now.packs > MAX_PACKS || unindexed || (loose && now.packs == 0);
    if !all && !loose {
        let searched = unchanged_for(&path.join(SEARCHED));
        if searched.is_some_and(|ago| ago < SEARCH_EVERY) || (now.packs == 0 && loose_objects(path).0 == 0) {
            return Ok(Repacked::Nothing);
        }
        if !has_unused(path)? {
            std::fs::write(path.join(SEARCHED), "")?;
            return Ok(Repacked::Nothing);
        }
        all = true;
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

/// How often a repository is searched for objects that nothing refers to,
/// and how long they're kept once they were found and set aside.
const SEARCH_EVERY: Duration = Duration::from_secs(7 * 24 * 3600);
const UNUSED_KEPT: Duration = Duration::from_secs(14 * 24 * 3600);

/// This file in the repository's folder is as old as the last search.
const SEARCHED: &str = "keel-searched";

/// And this one says since when somebody wants them deleted.
const UNWANTED: &str = "keel-delete-unused";

/// How long that waits. What pushes and edits wrote before somebody asked
/// is referred to by then, or never will be.
pub const SETTLED: Duration = Duration::from_secs(600);

/// Has the objects of the repository at `path` that nothing refers to
/// any more deleted by the first [`repack_if_due`] after [`SETTLED`], also
/// if packing failed lately.
pub fn delete_unused_soon(path: &Path) -> Result<()> {
    repack_state(|s| s.failed.remove(path));
    Ok(std::fs::write(path.join(UNWANTED), "")?)
}

/// Since when that's to happen, if it is.
pub fn deleting_unused_since(path: &Path) -> Option<SystemTime> {
    std::fs::metadata(path.join(UNWANTED)).ok()?.modified().ok()
}

/// The folder in `objects` that git puts into what a push brings, until it's
/// accepted, begins with this.
const PUSHED_PREFIX: &str = "tmp_objdir-";

/// Whether a push is still under way that began before `asked`: what it
/// wrote first is as old as what's to be deleted, and nothing refers to it
/// yet.
fn arriving_since_before(path: &Path, asked: SystemTime) -> bool {
    std::fs::read_dir(path.join("objects")).into_iter().flatten().flatten().any(|entry| {
        entry.file_name().to_string_lossy().starts_with(PUSHED_PREFIX)
            && entry.metadata().and_then(|m| m.created().or(m.modified())).is_ok_and(|began| began < asked)
    })
}

/// Whether nothing refers to some objects that aren't set aside yet, or
/// that were long enough.
fn has_unused(path: &Path) -> Result<bool> {
    let (set_aside, since) = set_aside(path);
    if since.is_some_and(|since| since.elapsed().is_ok_and(|ago| ago > UNUSED_KEPT)) {
        return Ok(true);
    }
    // First: what a push adds in between is in use.
    let all = git_output(path, &["cat-file", "--batch-all-objects", "--batch-check=."])?;
    let all = all.iter().filter(|&&b| b == b'\n').count();
    let used = git_output(path, &["rev-list", "--count", "--objects", "--all", "--use-bitmap-index"])?;
    let used: usize = String::from_utf8_lossy(&used).trim().parse().map_err(|_| Error::Other("git rev-list: no number".into()))?;
    Ok(all > used + set_aside)
}

/// How many objects are set aside, and since when the first of them.
fn set_aside(path: &Path) -> (usize, Option<SystemTime>) {
    let (mut objects, mut first) = (0, None);
    for entry in std::fs::read_dir(path.join("objects/pack")).into_iter().flatten().flatten() {
        // A header of 12 bytes, a time for each object, and two checksums.
        if entry.path().extension().is_some_and(|x| x == "mtimes")
            && let Ok(file) = std::fs::read(entry.path())
            && let Some(times) = file.get(12..file.len().saturating_sub(40))
        {
            let times = times.as_chunks().0.iter().map(|t| u32::from_be_bytes(*t));
            objects += times.len();
            first = first.into_iter().chain(times.min()).min();
        }
    }
    (objects, first.map(|secs| UNIX_EPOCH + Duration::from_secs(secs.into())))
}

/// Deletes what nothing refers to and was written before `asked`. That's
/// told by its time, so what was set aside is deleted as well.
fn delete_unused(path: &Path, asked: SystemTime) -> Result<()> {
    let secs = asked.duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
    let before = format!("@{secs} +0000");
    repack(path, &["--cruft", &format!("--cruft-expiration={before}"), "-d", "--write-bitmap-index", "-q"])?;
    // Packing leaves loose objects alone that are to be deleted.
    git(path, &["prune", &format!("--expire={before}")], REPACK_TIME)?;
    // Unless somebody asked again.
    if deleting_unused_since(path) == Some(asked) {
        std::fs::remove_file(path.join(UNWANTED))?;
    }
    rewrite_commit_graph(path);
    Ok(std::fs::write(path.join(SEARCHED), "")?)
}

/// Writes the commit-graph anew once everything is packed. After a push it's
/// only extended, and git says that a repository is damaged if there are
/// commits in it that were deleted. Older versions also put those in that
/// only pull requests have.
fn rewrite_commit_graph(path: &Path) {
    let until = Instant::now() + Duration::from_secs(10);
    // A push may be extending it just now. If it can't be written at all,
    // that's said after each push; the repository works without.
    while write_commit_graph(path, "--split=replace").is_err() && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(500));
    }
}

/// Makes all objects new that aren't set aside. git deletes what nothing
/// refers to by its age: that begins when it's set aside this way, not when
/// it was written, which can be long before a push replaced it.
fn renew(path: &Path) {
    let renew = |file: &Path| {
        let now = SystemTime::now();
        // It may just have been packed or deleted.
        let _ = std::fs::File::open(file).and_then(|f| f.set_modified(now));
    };
    for entry in std::fs::read_dir(path.join("objects/pack")).into_iter().flatten().flatten() {
        let file = entry.path();
        if file.extension().is_some_and(|x| x == "pack") && !file.with_extension("mtimes").exists() {
            renew(&file);
        }
    }
    loose_files(path).for_each(|file| renew(&file));
}

/// What [`repack_if_due`] packed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Repacked {
    Nothing,
    /// Only loose objects.
    Loose,
    /// Everything: what was set aside two weeks ago is gone.
    Everything,
}

/// Everything into one pack with a bitmap index (see [`repack_if_due`]).
fn repack_all(path: &Path) -> Result<()> {
    // Not what's to be deleted soon: only new objects are kept then.
    if deleting_unused_since(path).is_none() {
        renew(path);
    }
    let before = (SystemTime::now() - UNUSED_KEPT).duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
    repack(path, &["--cruft", &format!("--cruft-expiration=@{before} +0000"), "-d", "--write-bitmap-index", "-q"])?;
    rewrite_commit_graph(path);
    Ok(std::fs::write(path.join(SEARCHED), "")?)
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
    run(path, args, Vec::new(), limit, 0).map(drop)
}

/// What git writes about the repository at `path`, up to 32 MiB of it.
fn git_output(path: &Path, args: &[&str]) -> Result<Vec<u8>> {
    run(path, args, Vec::new(), STEP_TIME, 32 << 20)
}

fn run(path: &Path, args: &[&str], input: Vec<u8>, limit: Duration, max: usize) -> Result<Vec<u8>> {
    let out = crate::run_watched(crate::command().arg("-C").arg(path).args(args), input, limit, max, 64 << 10, || Ok(()))?;
    if !out.status.success() {
        return Err(Error::Other(format!(
            "git {}: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }
    Ok(out.stdout)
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
        let then = SystemTime::now() - Duration::from_secs(age);
        std::fs::File::open(path).unwrap().set_modified(then).unwrap();
    }

    /// Pushes a commit to a branch of its own in `bare`, and deletes the
    /// branch after `then`.
    fn dropped(s: &Scratch, bare: &Path, name: &str, then: impl FnOnce()) -> git2::Oid {
        s.write("secret", name);
        let commit = s.commit(name);
        s.git(&["push", "-q", bare.to_str().unwrap(), "HEAD:refs/heads/gone"]);
        s.git(&["reset", "-q", "--hard", "HEAD~1"]);
        then();
        GitRepo::open(bare).unwrap().update_ref("refs/heads/gone", None, Some(commit)).unwrap();
        commit
    }

    fn exists(bare: &Path, commit: git2::Oid) -> bool {
        GitRepo::open(bare).unwrap().commit_summary(commit).is_ok()
    }

    /// What nothing refers to any more is found within a week, whether it's
    /// loose or packed, and deleted two weeks after that.
    #[test]
    fn what_nothing_refers_to_goes() {
        const DAY: u64 = 24 * 3600;
        let root = tempfile::tempdir().unwrap();
        let bare = root.path().join("r.git");
        create_bare(&bare, "main").unwrap();
        let s = Scratch::new();
        s.write("a", "1");
        let kept = s.commit("kept");
        s.git(&["push", "-q", bare.to_str().unwrap(), "main"]);

        // Objects may be older than two weeks already: that doesn't count.
        let one = dropped(&s, &bare, "one", || ());
        age(&bare.join("objects"), 20 * DAY);
        assert_eq!(repack_if_due(&bare).unwrap(), Repacked::Everything);
        assert!(exists(&bare, one) && loose_objects(&bare).0 == 0);
        let (objects, since) = set_aside(&bare);
        assert!(objects == 3 && since.unwrap().elapsed().unwrap() < Duration::from_secs(60), "{objects} {since:?}");
        assert_eq!(repack_if_due(&bare).unwrap(), Repacked::Nothing);

        // A week later there's nothing else. That objects are there twice
        // doesn't matter.
        age(&bare.join(SEARCHED), 8 * DAY);
        s.write("a", "2");
        s.commit("kept too");
        s.git(&["push", "-q", bare.to_str().unwrap(), "main"]);
        repack(&bare, &["-a", "-q"]).unwrap();
        assert_eq!((loose_objects(&bare).0, Packs::of(&bare).packs), (3, 3));
        assert_eq!(repack_if_due(&bare).unwrap(), Repacked::Nothing);
        assert!(unchanged_for(&bare.join(SEARCHED)).unwrap() < Duration::from_secs(60), "it was searched");

        // What comes later has to wait for the next search.
        let two = dropped(&s, &bare, "two", || repack(&bare, &["-d", "-q", "--no-write-bitmap-index"]).unwrap());
        assert_eq!(repack_if_due(&bare).unwrap(), Repacked::Nothing);
        age(&bare.join(SEARCHED), 8 * DAY);
        assert_eq!(repack_if_due(&bare).unwrap(), Repacked::Everything);
        assert!(exists(&bare, one) && exists(&bare, two) && set_aside(&bare).0 == 6);

        // The time of each is kept: the older ones go before the others.
        let bare = root.path().join("s.git");
        create_bare(&bare, "main").unwrap();
        s.git(&["push", "-q", bare.to_str().unwrap(), "main"]);
        let one = dropped(&s, &bare, "one", || ());
        age(&bare.join("objects"), 15 * DAY);
        repack(&bare, &["--cruft", "--cruft-expiration=never", "-d", "-q", "--write-bitmap-index"]).unwrap();
        assert!(set_aside(&bare).1.unwrap().elapsed().unwrap() > UNUSED_KEPT);
        std::fs::write(bare.join(SEARCHED), "").unwrap();
        let two = dropped(&s, &bare, "two", || ());
        assert_eq!(repack_if_due(&bare).unwrap(), Repacked::Nothing);
        age(&bare.join(SEARCHED), 7 * DAY);
        assert_eq!(repack_if_due(&bare).unwrap(), Repacked::Everything);
        assert!(!exists(&bare, one) && exists(&bare, two) && exists(&bare, kept));
        assert_eq!(set_aside(&bare).0, 3);
        git(&bare, &["fsck", "--full", "--strict"], STEP_TIME).unwrap();
    }

    /// The commit-graph has no commits that strangers brought, until they're
    /// merged. Those that older versions put there go.
    #[test]
    fn whose_commits_are_indexed() {
        let s = Scratch::new();
        s.write("a", "1");
        let ours = s.commit("ours");
        s.write("a", "2");
        let theirs = s.commit("theirs");
        let root = tempfile::tempdir().unwrap();
        let bare = root.path().join("r.git");
        create_bare(&bare, "main").unwrap();
        let fetch = |id: git2::Oid, name: &str| {
            git(&bare, &["fetch", "-q", s.dir.path().to_str().unwrap(), &format!("{id}:{name}")], STEP_TIME).unwrap();
            run_maintenance(&bare).unwrap();
        };
        let indexed = || {
            let files: Vec<_> = std::fs::read_dir(bare.join("objects/info/commit-graphs")).unwrap().flatten().collect();
            let has = |id: git2::Oid| {
                files.iter().any(|file| std::fs::read(file.path()).unwrap().windows(20).any(|bytes| bytes == id.as_bytes()))
            };
            (has(ours), has(theirs))
        };
        fetch(ours, "refs/heads/main");
        fetch(theirs, "refs/pull/1/head");
        assert_eq!(indexed(), (true, false));
        git(&bare, &["commit-graph", "write", "--reachable", "--split=replace"], STEP_TIME).unwrap();
        assert_eq!(indexed(), (true, true));
        repack_all(&bare).unwrap();
        assert_eq!(indexed(), (true, false));
        fetch(theirs, "refs/heads/main");
        assert_eq!(indexed(), (true, true));
        git(&bare, &["commit-graph", "verify"], STEP_TIME).unwrap();
    }

    /// The commit-graph has no commits that aren't there, or git would say
    /// that the repository is damaged.
    #[test]
    fn deleted_commits_are_forgotten() {
        let s = Scratch::new();
        s.write("a", "1");
        s.commit("kept");
        for asked in [true, false] {
            let root = tempfile::tempdir().unwrap();
            let bare = root.path().join("r.git");
            create_bare(&bare, "main").unwrap();
            s.git(&["push", "-q", bare.to_str().unwrap(), "main"]);
            let gone = dropped(&s, &bare, "gone", || run_maintenance(&bare).unwrap());
            let new = dropped(&s, &bare, "new", || run_maintenance(&bare).unwrap());
            let verify = || git(&bare, &["commit-graph", "verify"], STEP_TIME);
            verify().unwrap();
            if asked {
                delete_unused(&bare, SystemTime::now() + SETTLED).unwrap();
                assert!(!exists(&bare, gone) && !exists(&bare, new));
            } else {
                age(&bare.join("objects"), 15 * 24 * 3600);
                repack(&bare, &["--cruft", "--cruft-expiration=never", "-d", "-q", "--write-bitmap-index"]).unwrap();
                repack_all(&bare).unwrap();
                assert!(!exists(&bare, gone));
            }
            verify().unwrap();
            git(&bare, &["fsck", "--full", "--strict"], STEP_TIME).unwrap();
            // It's extended again after the next push, also from nothing.
            let last = dropped(&s, &bare, "last", || run_maintenance(&bare).unwrap());
            GitRepo::open(&bare).unwrap().update_ref("refs/heads/main", None, None).unwrap();
            delete_unused(&bare, SystemTime::now() + SETTLED).unwrap();
            assert!(!exists(&bare, last) && loose_objects(&bare).0 == 0 && Packs::of(&bare).packs == 0);
            verify().unwrap();
            s.git(&["push", "-q", bare.to_str().unwrap(), "main"]);
            run_maintenance(&bare).unwrap();
            verify().unwrap();
            git(&bare, &["fsck", "--full", "--strict"], STEP_TIME).unwrap();
        }
    }

    /// What's committed or merged while old objects are being deleted is
    /// whole, also if some of it was to go.
    #[test]
    fn written_again_while_old_ones_go() {
        let who = crate::Identity::new("Ada", "ada@example.com");
        let s = Scratch::new();
        s.write("a.txt", "1\n2\n3\n4\n5\n");
        s.write("b/c.txt", "1\n2\n3\n4\n5\n");
        let large = "x".repeat(100_000);
        let renamed = git2::Oid::hash_object(git2::ObjectType::Blob, large.as_bytes()).unwrap();
        s.write("b/large.bin", &large);
        let first = s.commit("first");
        s.git(&["checkout", "-q", "-b", "topic"]);
        s.write("a.txt", "1\n2\n3\n4\nfive\n");
        s.write("b/c.txt", "1\n2\n3\n4\nfive\n");
        let topic = s.commit("topic");
        s.git(&["checkout", "-q", "main"]);
        s.write("a.txt", "one\n2\n3\n4\n5\n");
        s.write("b/c.txt", "one\n2\n3\n4\n5\n");
        let main = s.commit("main");
        type Change<'a> = &'a dyn Fn(&GitRepo, &str) -> Result<git2::Oid>;
        let files = [("notes/new.txt", Some(&b"new\n"[..])), ("a.txt", None)];
        let moved = [("b/large.bin", None), ("b/moved.bin", Some(large.as_bytes()))];
        let changes: [(&str, Change<'_>); 7] = [
            ("files", &|g, why| g.commit_files("main", Some(main), &files, why, &who)),
            ("a file", &|g, why| g.commit_file_edit("main", main, "b/c.txt", why, &who, |_, _| Ok(b"edited\n".to_vec()))),
            ("a new name", &|g, why| g.commit_files("main", Some(main), &moved, why, &who)),
            ("a first commit", &|g, why| g.commit_files("start", None, &files[..1], why, &who)),
            ("a merge", &|g, why| g.merge_into("main", main, topic, crate::MergeStyle::Merge, why, &who)),
            ("a squash", &|g, why| g.merge_into("main", main, topic, crate::MergeStyle::Squash, why, &who)),
            // Its message stays, so it's by somebody else.
            ("a rebase", &|g, why| {
                g.merge_into("main", main, topic, crate::MergeStyle::Rebase, "", &crate::Identity::new(why, "bob@example.com"))
            }),
        ];
        for aside in [false, true] {
            for (what, change) in &changes {
                let root = tempfile::tempdir().unwrap();
                let bare = root.path().join("r.git");
                create_bare(&bare, "main").unwrap();
                s.git(&["push", "-q", bare.to_str().unwrap(), "main", "topic"]);
                let repo = GitRepo::open(&bare).unwrap();
                // It was done before, taken back, and packed.
                let before = change(&repo, "Before").unwrap();
                if !aside {
                    repack(&bare, &["-a", "-d", "-q"]).unwrap();
                }
                repo.update_ref("refs/heads/main", Some(main), None).unwrap();
                let _ = repo.update_ref("refs/heads/start", None, None);
                if aside {
                    repack(&bare, &["--cruft", "--cruft-expiration=never", "-d", "-q"]).unwrap();
                }
                let tree = |commit| repo.root(commit).unwrap();
                let loose = |id: git2::Oid| loose_files(&bare).any(|f| f.ends_with(&id.to_string()[2..]));
                assert!(!loose(tree(before)), "{what}");
                // What git keeps if it looks now.
                let packs = |dir: &Path| std::fs::read_dir(dir).unwrap().map(|e| e.unwrap().path()).collect::<Vec<_>>();
                let old = packs(&bare.join("objects/pack"));
                let kept = root.path().join("kept");
                std::fs::create_dir(&kept).unwrap();
                git(&bare, &["pack-objects", "--all", "-q", kept.join("pack").to_str().unwrap()], STEP_TIME).unwrap();
                // Then it's done again, and git deletes the rest.
                let again = change(&GitRepo::open(&bare).unwrap(), "Again").unwrap();
                assert!(tree(before) == tree(again) && before != again, "{what}: the same as before");
                old.iter().for_each(|file| std::fs::remove_file(file).unwrap());
                for file in packs(&kept) {
                    std::fs::rename(&file, bare.join("objects/pack").join(file.file_name().unwrap())).unwrap();
                }
                git(&bare, &["fsck", "--full", "--strict"], STEP_TIME).unwrap_or_else(|e| panic!("{what}, set aside: {aside}: {e}"));
                assert!(exists(&bare, again) && exists(&bare, first));
                // What stays anyway isn't written again.
                assert!(loose(tree(again)) && !loose(renamed), "{what}");
                assert_eq!(remove_leftovers(&bare), 0);
                assert!(std::fs::read_dir(&bare).unwrap().all(|e| !e.unwrap().file_name().to_string_lossy().starts_with("incoming")));
            }
        }
    }

    /// Or as soon as somebody asks for it, except for what's new.
    #[test]
    fn deleting_what_nothing_refers_to() {
        let root = tempfile::tempdir().unwrap();
        let bare = root.path().join("r.git");
        create_bare(&bare, "main").unwrap();
        let s = Scratch::new();
        s.write("a", "1");
        let kept = s.commit("kept");
        s.git(&["push", "-q", bare.to_str().unwrap(), "main"]);
        // One is set aside already, one is in a pack, and one is loose.
        let aside = dropped(&s, &bare, "aside", || ());
        repack_all(&bare).unwrap();
        let packed = dropped(&s, &bare, "packed", || repack(&bare, &["-d", "-q", "--no-write-bitmap-index"]).unwrap());
        let loose = dropped(&s, &bare, "loose", || ());
        let before: HashSet<PathBuf> = loose_files(&bare).collect();
        let new = dropped(&s, &bare, "new", || ());

        assert!(deleting_unused_since(&bare).is_none());
        delete_unused_soon(&bare).unwrap();
        assert!(deleting_unused_since(&bare).is_some());
        // Pushes that began before are waited for.
        let minute = Duration::from_secs(60);
        assert!(!arriving_since_before(&bare, SystemTime::now() + minute));
        let arriving = bare.join("objects/tmp_objdir-incoming-AbC123");
        std::fs::create_dir(&arriving).unwrap();
        assert!(arriving_since_before(&bare, SystemTime::now() + minute));
        assert!(!arriving_since_before(&bare, SystemTime::now() - minute), "only for those");
        std::fs::remove_dir(&arriving).unwrap();
        assert_eq!(repack_if_due(&bare).unwrap(), Repacked::Nothing, "not at once");
        assert!([aside, packed, loose, new].iter().all(|c| exists(&bare, *c)));

        // Somebody asked a moment after those, and before the last one.
        let asked = SystemTime::now() + Duration::from_secs(60);
        let set = |file: &Path, time| std::fs::File::open(file).unwrap().set_modified(time).unwrap();
        set(&bare.join(UNWANTED), asked);
        for file in loose_files(&bare).filter(|f| !before.contains(f)) {
            set(&file, asked + Duration::from_secs(60));
        }
        delete_unused(&bare, deleting_unused_since(&bare).unwrap()).unwrap();
        for (commit, there) in [(aside, false), (packed, false), (loose, false), (new, true), (kept, true)] {
            assert_eq!(exists(&bare, commit), there);
        }
        assert_eq!(GitRepo::open(&bare).unwrap().branch_tip("main"), Some(kept));
        assert!(deleting_unused_since(&bare).is_none());
        git(&bare, &["fsck", "--full", "--strict"], STEP_TIME).unwrap();

        // It's done by itself ten minutes later, also if everything was
        // packed meanwhile.
        let last = dropped(&s, &bare, "last", || ());
        delete_unused_soon(&bare).unwrap();
        age(&bare.join("objects"), SETTLED.as_secs() + 2);
        repack_all(&bare).unwrap();
        assert!(exists(&bare, last) && loose_objects(&bare).0 == 0);
        age(&bare.join("objects"), SETTLED.as_secs() + 2);
        age(&bare.join(UNWANTED), SETTLED.as_secs() + 1);
        assert_eq!(repack_if_due(&bare).unwrap(), Repacked::Everything);
        assert!(!exists(&bare, last) && exists(&bare, kept) && deleting_unused_since(&bare).is_none());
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
