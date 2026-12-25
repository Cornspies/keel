//! Folders ("trees" in git): each is an object that lists what's in it.
//!
//! What people push decides how long such a list is, and how much all of
//! them come to: a folder that holds the same folder ten times, which holds
//! the same one ten times, and so on, takes a few hundred bytes and has
//! billions of files. Whatever reads folders comes through here, where
//! there are limits.

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::sync::{Condvar, Mutex};

use git2::{ObjectType, Oid, Tree};

use crate::read::{EntryKind, entry_kind};
use crate::{Error, GitRepo, Result};

/// The largest folder that's read, and that may come in: about 350,000
/// files with names of 20 characters.
pub(crate) const MAX_FOLDER: usize = 16 << 20;
/// Of all the folders on the way to something: the largest, in one like it.
const MAX_WAY: usize = 2 * MAX_FOLDER;
/// The longest paths that are looked up, as on Linux, and how many folders
/// they can go through.
pub(crate) const MAX_PATH: usize = 4096;
pub const MAX_DEPTH: usize = 64;

/// Reading a folder of this size takes no permission.
const SMALL: usize = 256 << 10;

/// What larger folders may take at once, whoever reads them. libgit2 needs
/// about twice as much for them: hundreds of requests for a large folder
/// would need more memory than there is.
const ROOM: usize = 64 << 20;

static TAKEN: Mutex<usize> = Mutex::new(0);
static GIVEN_BACK: Condvar = Condvar::new();

/// Room for large folders while they're read. Whoever holds some doesn't
/// ask for more and waits for nobody, so everyone gets their turn.
pub(crate) struct Room(usize);

impl Room {
    /// Waits until there's room for `bytes`, or for more than [`ROOM`]
    /// until nobody else has any.
    pub(crate) fn for_bytes(bytes: usize) -> Self {
        if bytes <= SMALL {
            return Self(0);
        }
        let mut taken = TAKEN.lock().unwrap_or_else(|e| e.into_inner());
        while *taken > 0 && *taken + bytes > ROOM {
            taken = GIVEN_BACK.wait(taken).unwrap_or_else(|e| e.into_inner());
        }
        *taken += bytes;
        Self(bytes)
    }
}

impl Drop for Room {
    fn drop(&mut self) {
        if self.0 > 0 {
            *TAKEN.lock().unwrap_or_else(|e| e.into_inner()) -= self.0;
            GIVEN_BACK.notify_all();
        }
    }
}

/// A folder, with room for it. Don't read another while holding it.
pub(crate) struct Folder<'r> {
    tree: Tree<'r>,
    size: usize,
    _room: Room,
}

impl<'r> std::ops::Deref for Folder<'r> {
    type Target = Tree<'r>;

    fn deref(&self) -> &Tree<'r> {
        &self.tree
    }
}

/// What an entry of a folder is: its object and mode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Item {
    pub id: Oid,
    pub mode: i32,
}

impl Item {
    fn of(entry: &git2::TreeEntry<'_>) -> Self {
        Self { id: entry.id(), mode: entry.filemode() }
    }

    fn folder(id: Oid) -> Self {
        Self { id, mode: git2::FileMode::Tree.into() }
    }

    pub(crate) fn kind(self) -> EntryKind {
        entry_kind(self.mode)
    }

    /// Whether it's a file or a link, which have contents here.
    pub(crate) fn is_file(self) -> bool {
        !matches!(self.kind(), EntryKind::Dir | EntryKind::Submodule)
    }
}

/// How much of all the folders of a commit is looked at.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Limits {
    /// The size of the folders that are read; small ones count as
    /// [`SMALLEST`].
    pub read: usize,
    /// How many files (and folders, when all are listed).
    pub entries: usize,
    /// The length of all their paths together.
    pub paths: usize,
}

/// Reading one folder takes at least as long as this many bytes of one.
const SMALLEST: usize = 1024;

/// More than the largest projects have (Chromium has 480,000 files).
pub(crate) const WHOLE_COMMIT: Limits = Limits { read: 256 << 20, entries: 800_000, paths: 64 << 20 };

/// A file, link or submodule that isn't the same in two folders. One that
/// became a folder, or was one, is a file on one side and others below it on
/// the other.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Difference<'a> {
    pub path: &'a [u8],
    pub old: Option<Item>,
    pub new: Option<Item>,
}

/// How a comparison ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Compared {
    /// Whether everything was compared. If not, the differences found are
    /// the first ones.
    pub complete: bool,
    /// The size of the folders that comparing holds at once: with each
    /// folder, those it's in.
    pub held: usize,
}

/// An entry that isn't the same in two folders. In both it's either a folder
/// or not.
struct Pair {
    name: Vec<u8>,
    old: Option<Item>,
    new: Option<Item>,
}

impl Pair {
    fn is_folder(&self) -> bool {
        self.old.or(self.new).is_some_and(|i| i.kind() == EntryKind::Dir)
    }
}

/// How git sorts the entries of a folder: a folder's name counts as if it
/// ended with a slash.
fn order(a: &git2::TreeEntry<'_>, b: &git2::TreeEntry<'_>) -> Ordering {
    let key = |e: &git2::TreeEntry<'_>| (e.name_bytes().len(), e.kind() == Some(ObjectType::Tree));
    let ((a_len, a_folder), (b_len, b_folder)) = (key(a), key(b));
    let shared = a_len.min(b_len);
    a.name_bytes()[..shared].cmp(&b.name_bytes()[..shared]).then_with(|| {
        let next = |e: &git2::TreeEntry<'_>, folder: bool| match e.name_bytes().get(shared) {
            Some(&byte) => Some(byte),
            None => folder.then_some(b'/'),
        };
        next(a, a_folder).cmp(&next(b, b_folder))
    })
}

fn too_large() -> Error {
    Error::TooLarge("there's a folder with more files than keel can handle".into())
}

impl GitRepo {
    /// The size of the folder `id`, unless it's too large to be read.
    pub(crate) fn folder_size(&self, id: Oid) -> Result<usize> {
        let (size, kind) = self.repo.odb()?.read_header(id)?;
        if kind != ObjectType::Tree {
            return Err(Error::Other(format!("{id} isn't a folder")));
        }
        if size > MAX_FOLDER {
            return Err(too_large());
        }
        Ok(size)
    }

    /// The folder `id`.
    pub(crate) fn folder(&self, id: Oid) -> Result<Folder<'_>> {
        let size = self.folder_size(id)?;
        let room = Room::for_bytes(size);
        Ok(Folder { tree: self.repo.find_tree(id)?, size, _room: room })
    }

    /// The topmost folder of `commit`.
    pub(crate) fn root(&self, commit: Oid) -> Result<Oid> {
        Ok(self.repo.find_commit(commit)?.tree_id())
    }

    /// What's at `path` (names with slashes between them) below the folder
    /// `root`, which it is itself if `path` is empty. `None` if there's
    /// nothing.
    pub(crate) fn item_at(&self, root: Oid, path: &str) -> Result<Option<Item>> {
        Ok(self.way(root, path)?.0)
    }

    /// Like [`item_at`](Self::item_at), with the size of the folders that
    /// lead there, as far as there are any.
    pub(crate) fn way(&self, root: Oid, path: &str) -> Result<(Option<Item>, usize)> {
        self.follow(root, path, |folder, name| folder.get_name_bytes(name.as_bytes()).map(|e| Item::of(&e)))
    }

    /// What's shown as `path`, and the path that git has for it: what isn't
    /// UTF-8 in a name is shown as `\u{FFFD}`, also in links. Only to read
    /// it, as several names can look the same.
    pub(crate) fn shown_at(&self, root: Oid, path: &str) -> Result<Option<(Item, Vec<u8>)>> {
        let mut real = Vec::new();
        let (item, _) = self.follow(root, path, |folder, name| {
            let mut entry = folder.get_name_bytes(name.as_bytes());
            if entry.is_none() && name.contains('\u{FFFD}') {
                entry = folder.iter().find(|e| String::from_utf8_lossy(e.name_bytes()) == name);
            }
            let entry = entry?;
            if !real.is_empty() {
                real.push(b'/');
            }
            real.extend_from_slice(entry.name_bytes());
            Some(Item::of(&entry))
        })?;
        Ok(item.map(|item| (item, real)))
    }

    /// Goes from the folder `root` to `path`: `next` finds the names on the
    /// way in their folders. Returns what's there, and the size of the
    /// folders.
    fn follow(&self, root: Oid, path: &str, mut next: impl FnMut(&Folder<'_>, &str) -> Option<Item>) -> Result<(Option<Item>, usize)> {
        let (mut at, mut size) = (Item::folder(root), 0);
        if path.is_empty() {
            return Ok((Some(at), size));
        }
        let names = path.split('/');
        if path.len() > MAX_PATH || names.clone().count() > MAX_DEPTH || names.clone().any(str::is_empty) {
            return Ok((None, size));
        }
        for name in names {
            if at.kind() != EntryKind::Dir {
                return Ok((None, size));
            }
            let folder = self.folder(at.id)?;
            size += folder.size;
            if size > MAX_WAY {
                return Err(too_large());
            }
            match next(&folder, name) {
                Some(item) => at = item,
                None => return Ok((None, size)),
            }
        }
        Ok((Some(at), size))
    }

    /// Goes through the files, links and submodules in the folder `root` and
    /// all those below it, in no particular order. Stops, and returns
    /// `false`, when that's more than `limits`.
    pub(crate) fn each_file(&self, root: Oid, limits: Limits, mut visit: impl FnMut(&[u8], Item)) -> Result<bool> {
        let (mut read, mut entries, mut paths) = (0, 0, 0);
        let mut next = vec![(Vec::new(), root)];
        while let Some((mut path, id)) = next.pop() {
            let folder = self.folder(id)?;
            read += folder.size.max(SMALLEST);
            if read > limits.read {
                return Ok(false);
            }
            let start = path.len();
            for entry in folder.iter() {
                path.truncate(start);
                path.extend_from_slice(entry.name_bytes());
                (entries, paths) = (entries + 1, paths + path.len());
                if entries > limits.entries || paths > limits.paths {
                    return Ok(false);
                }
                let item = Item::of(&entry);
                if item.kind() == EntryKind::Dir {
                    next.push(([&path[..], b"/"].concat(), item.id));
                } else {
                    visit(&path, item);
                }
            }
        }
        Ok(true)
    }

    /// Finds what isn't the same in the folders `old` and `new` (`None` for
    /// one that isn't there) and those below them, sorted by path. Folders
    /// that are the same aren't looked into. Only files are visited that are
    /// `wanted`, which gets the path of their folder (ending with a slash,
    /// or empty) and their name.
    pub(crate) fn compare(
        &self,
        old: Option<Oid>,
        new: Option<Oid>,
        limits: Limits,
        wanted: impl Fn(&[u8], &[u8]) -> bool,
        mut visit: impl FnMut(Difference<'_>),
    ) -> Result<Compared> {
        /// A pair to look at, whose name starts at `start` in its path.
        struct Next {
            pair: Pair,
            start: usize,
            depth: usize,
        }
        let mut done = Compared { complete: true, held: 0 };
        if old == new {
            return Ok(done);
        }
        let (mut read, mut entries, mut paths) = (0, 0, 0);
        let mut path = Vec::new();
        // The largest folders at each depth.
        let mut sizes = Vec::new();
        // The next one is the last.
        let top = Pair { name: Vec::new(), old: old.map(Item::folder), new: new.map(Item::folder) };
        let mut next = vec![Next { pair: top, start: 0, depth: 0 }];
        while let Some(Next { pair, start, depth }) = next.pop() {
            path.truncate(start);
            path.extend_from_slice(&pair.name);
            if !pair.is_folder() {
                (entries, paths) = (entries + 1, paths + path.len());
                if entries > limits.entries || paths > limits.paths {
                    done.complete = false;
                    break;
                }
                visit(Difference { path: &path, old: pair.old, new: pair.new });
                continue;
            }
            if depth > 0 {
                path.push(b'/');
            }
            let sides = [pair.old, pair.new].map(|side| side.map(|i| i.id));
            let mut size = 0;
            for id in sides.into_iter().flatten() {
                size += self.folder_size(id)?;
            }
            read += size.max(SMALLEST);
            if read > limits.read {
                done.complete = false;
                break;
            }
            match sizes.get_mut(depth) {
                Some(most) => *most = size.max(*most),
                None => sizes.push(size),
            }
            let room = Room::for_bytes(size);
            let (pairs, all) = self.different(sides, limits.entries, |pair| pair.is_folder() || wanted(&path, &pair.name))?;
            drop(room);
            let start = path.len();
            next.extend(pairs.into_iter().rev().map(|pair| Next { pair, start, depth: depth + 1 }));
            // Each stands for at least one difference: what's last won't be
            // reached.
            let too_many = next.len().saturating_sub(limits.entries);
            next.drain(..too_many);
            done.complete &= all && too_many == 0;
        }
        done.held = sizes.iter().sum();
        Ok(done)
    }

    /// The objects that the folder `root` needs, itself included, and that
    /// the folders `known` don't have. They may have some of those too, in
    /// other places.
    pub(crate) fn new_in(&self, root: Oid, known: &[Oid]) -> Result<Vec<Oid>> {
        let (mut new, mut old, mut seen) = (Vec::new(), HashSet::new(), HashSet::new());
        let known: Vec<Option<Oid>> = if known.is_empty() { vec![None] } else { known.iter().copied().map(Some).collect() };
        let mut next = vec![(root, known)];
        while let Some((id, known)) = next.pop() {
            // Once each, however often it's there.
            if known.contains(&Some(id)) || !seen.insert(id) {
                continue;
            }
            new.push(id);
            // What isn't the same in the others, and what each has there.
            let mut entries: HashMap<Vec<u8>, (Item, Vec<Option<Oid>>)> = HashMap::new();
            for other in &known {
                let size = self.folder_size(id)? + other.map_or(Ok(0), |id| self.folder_size(id))?;
                let room = Room::for_bytes(size);
                let (pairs, _) = self.different([*other, Some(id)], usize::MAX, |_| true)?;
                drop(room);
                for pair in pairs {
                    let was = pair.old.map(|item| item.id);
                    old.extend(was);
                    if let Some(item) = pair.new {
                        entries.entry(pair.name).or_insert((item, Vec::new())).1.push(was);
                    }
                }
            }
            for (item, was) in entries.into_values().filter(|(_, was)| was.len() >= known.len()) {
                match item.kind() {
                    EntryKind::Dir => next.push((item.id, was)),
                    EntryKind::Submodule => {}
                    _ => new.push(item.id),
                }
            }
        }
        new.retain(|id| !old.contains(id));
        Ok(new)
    }

    /// Takes those of the `names` out that aren't the same in the folders
    /// `old` and `new`, which are of the size `size` together.
    pub(crate) fn take_changed(&self, old: Oid, new: Oid, size: usize, names: &mut HashSet<String>) -> Result<HashSet<String>> {
        let _room = Room::for_bytes(size);
        let mut changed = HashSet::new();
        self.different([Some(old), Some(new)], usize::MAX, |pair| {
            changed.extend(std::str::from_utf8(&pair.name).ok().and_then(|name| names.take(name)));
            false
        })?;
        Ok(changed)
    }

    /// The first `max` entries that aren't the same in two folders, sorted
    /// as git does, without those that aren't `wanted`; and whether that's
    /// all. Take [`Room`] for them first.
    fn different(&self, sides: [Option<Oid>; 2], max: usize, mut wanted: impl FnMut(&Pair) -> bool) -> Result<(Vec<Pair>, bool)> {
        let [old, new] = sides.map(|id| id.map(|id| self.repo.find_tree(id)).transpose());
        let (old, new) = (old?, new?);
        let mut olds = old.iter().flat_map(Tree::iter).peekable();
        let mut news = new.iter().flat_map(Tree::iter).peekable();
        let mut out = Vec::new();
        loop {
            let which = match (olds.peek(), news.peek()) {
                (Some(a), Some(b)) => order(a, b),
                (Some(_), None) => Ordering::Less,
                (None, Some(_)) => Ordering::Greater,
                (None, None) => return Ok((out, true)),
            };
            let a = if which.is_le() { olds.next() } else { None };
            let b = if which.is_ge() { news.next() } else { None };
            let (was, is) = (a.as_ref().map(Item::of), b.as_ref().map(Item::of));
            let Some(name) = a.as_ref().or(b.as_ref()).map(git2::TreeEntry::name_bytes) else { continue };
            if was == is {
                continue;
            }
            // git takes no such folders; looking for what's in them would
            // find something else.
            if name.contains(&b'/') {
                return Err(Error::Other(format!("a folder with a slash in the name {:?}", String::from_utf8_lossy(name))));
            }
            let pair = Pair { name: name.to_vec(), old: was, new: is };
            if !wanted(&pair) {
                continue;
            }
            if out.len() == max {
                return Ok((out, false));
            }
            out.push(pair);
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::read::tests::Scratch;

    /// A commit whose folders, `depth` deep, each have the same folder
    /// `wide` times, and the lowest one a file: a few objects, and a number
    /// of paths with `depth` digits (for ten times).
    pub(crate) fn endless(repo: &GitRepo, depth: u32, wide: u32, content: &str) -> Oid {
        let mut id = repo.repo.blob(content.as_bytes()).unwrap();
        let mut mode = git2::FileMode::Blob;
        for _ in 0..depth {
            let mut tree = repo.repo.treebuilder(None).unwrap();
            for i in 0..wide {
                tree.insert(format!("f{i}"), id, mode.into()).unwrap();
            }
            id = tree.write().unwrap();
            mode = git2::FileMode::Tree;
        }
        let who = git2::Signature::now("Ada", "ada@example.com").unwrap();
        repo.repo.commit(None, &who, &who, "endless", &repo.repo.find_tree(id).unwrap(), &[]).unwrap()
    }

    fn first_differences(repo: &GitRepo, old: Option<Oid>, new: Oid, limits: Limits) -> (Vec<String>, bool) {
        let root = |c: Oid| repo.root(c).unwrap();
        let mut out = Vec::new();
        let done = repo
            .compare(old.map(root), Some(root(new)), limits, |_, _| true, |d| {
                let what = match (d.old, d.new) {
                    (Some(_), Some(_)) => "~",
                    (Some(_), None) => "-",
                    _ => "+",
                };
                out.push(format!("{what}{}", String::from_utf8_lossy(d.path)));
            })
            .unwrap();
        (out, done.complete)
    }

    fn differences(repo: &GitRepo, old: Option<Oid>, new: Oid) -> Vec<String> {
        let (found, complete) = first_differences(repo, old, new, WHOLE_COMMIT);
        assert!(complete);
        found
    }

    #[test]
    fn comparing() {
        let s = Scratch::new();
        for path in ["a.txt", "a/x", "a/y", "a-b", "b/c/d/e", "same/deep/file", "z"] {
            s.write(path, path);
        }
        let one = s.commit("one");
        std::fs::remove_dir_all(s.dir.path().join("a")).unwrap();
        std::fs::remove_file(s.dir.path().join("a-b")).unwrap();
        s.write("a", "a file now");
        s.write("a-b/c", "a folder now");
        s.write("b/c/d/e", "changed");
        s.write("b/c/new", "new");
        s.git(&["update-index", "--chmod=+x", "z"]);
        s.git(&["config", "core.fileMode", "false"]);
        let two = s.commit("two");
        let repo = s.open();
        // In the order of the paths, as in git's own list.
        assert_eq!(differences(&repo, Some(one), two), ["+a", "-a-b", "+a-b/c", "-a/x", "-a/y", "~b/c/d/e", "+b/c/new", "~z"]);
        assert_eq!(differences(&repo, Some(two), two), Vec::<String>::new());
        assert_eq!(differences(&repo, None, one), ["+a-b", "+a.txt", "+a/x", "+a/y", "+b/c/d/e", "+same/deep/file", "+z"]);
        let named = s.git(&["diff", "--name-only", "--no-renames", &one.to_string(), &two.to_string()]);
        let listed: Vec<String> = differences(&repo, Some(one), two).iter().map(|d| d[1..].to_owned()).collect();
        assert_eq!(listed, named.lines().collect::<Vec<_>>());
        // With limits, the first ones.
        let all = differences(&repo, Some(one), two);
        for most in 0..10 {
            let (first, complete) = first_differences(&repo, Some(one), two, Limits { entries: most, ..WHOLE_COMMIT });
            assert_eq!((&first[..], complete), (&all[..most.min(all.len())], most >= all.len()));
        }
        let (first, complete) = first_differences(&repo, Some(one), two, Limits { paths: 8, ..WHOLE_COMMIT });
        assert_eq!((first.len(), complete), (2, false), "a, a-b and a-b/c have 9 characters");
        let (first, complete) = first_differences(&repo, Some(one), two, Limits { read: 3 * SMALLEST, ..WHOLE_COMMIT });
        assert_eq!((first.last().unwrap().as_str(), complete), ("-a/y", false), "the top, a-b/ and a/");
        // Only some of them.
        let mut found = Vec::new();
        let only = |folder: &[u8], name: &[u8]| folder == b"b/c/" || name == b"z";
        repo.compare(Some(repo.root(one).unwrap()), Some(repo.root(two).unwrap()), WHOLE_COMMIT, only, |d| {
            found.push(String::from_utf8_lossy(d.path).into_owned());
        })
        .unwrap();
        assert_eq!(found, ["b/c/new", "z"]);

        let item = |path| repo.item_at(repo.root(two).unwrap(), path).unwrap();
        assert_eq!(item("b/c/d").unwrap().kind(), EntryKind::Dir);
        assert_eq!(item("z").unwrap().kind(), EntryKind::Executable);
        assert_eq!(item("").unwrap().kind(), EntryKind::Dir);
        for missing in ["a/x", "z/z", "b/c/d/f", "b\0/c"] {
            assert_eq!(item(missing), None, "{missing:?}");
        }
        let deep = vec!["d"; MAX_DEPTH].join("/");
        s.write(&format!("{deep}/file"), "");
        let too_deep = s.commit("deep");
        let root = repo.root(too_deep).unwrap();
        assert!(repo.item_at(root, &deep).unwrap().is_some());
        for missing in [format!("{deep}/file"), "b//c".into(), "b/".into(), "/b".into()] {
            assert_eq!(repo.item_at(root, &missing).unwrap(), None, "{missing}");
        }
        let (first, size) = repo.way(root, "b/c/none/file").unwrap();
        let sizes = ["", "b", "b/c"].map(|p| repo.folder(repo.item_at(root, p).unwrap().unwrap().id).unwrap().size);
        assert_eq!((first, size), (None, sizes.iter().sum()));
    }

    #[test]
    fn endless_folders() {
        let s = Scratch::new();
        let repo = s.open();
        // Ten billion files, twice.
        let (one, two) = (endless(&repo, 10, 10, "one"), endless(&repo, 10, 10, "two"));
        let new = repo.root(two).unwrap();
        let started = std::time::Instant::now();
        let mut files = 0;
        assert!(!repo.each_file(new, WHOLE_COMMIT, |_, _| files += 1).unwrap());
        assert!((600_000..=WHOLE_COMMIT.entries).contains(&files), "{files}");
        assert!(!repo.can_list(two).unwrap());
        let (first, complete) = first_differences(&repo, Some(one), two, Limits { entries: 12, ..WHOLE_COMMIT });
        assert!(!complete);
        assert_eq!((first[0].as_str(), first[11].as_str()), ("~f0/f0/f0/f0/f0/f0/f0/f0/f0/f0", "~f0/f0/f0/f0/f0/f0/f0/f0/f1/f1"));
        for limits in [Limits { paths: 1 << 20, ..WHOLE_COMMIT }, Limits { read: 1 << 20, ..WHOLE_COMMIT }] {
            let (first, complete) = first_differences(&repo, None, two, limits);
            assert!(!complete && (9_000..40_000).contains(&first.len()), "{} with {limits:?}", first.len());
        }
        assert!(started.elapsed() < std::time::Duration::from_secs(20), "took {:?}", started.elapsed());
    }

    #[test]
    fn huge_folders() {
        let s = Scratch::new();
        let repo = s.open();
        // As git stores it, which takes libgit2 far longer to put together.
        let with_files = |files: usize| {
            let blob = repo.repo.blob(b"x").unwrap();
            let mut data = Vec::new();
            for i in 0..files {
                data.extend_from_slice(format!("100644 file-{i:015}\0").as_bytes());
                data.extend_from_slice(blob.as_bytes());
            }
            repo.repo.odb().unwrap().write(ObjectType::Tree, &data).unwrap()
        };
        let most = MAX_FOLDER / 48;
        let (large, larger) = (with_files(most), with_files(most + 1));
        assert_eq!(repo.folder(large).unwrap().len(), most);
        for refused in [repo.folder(larger).err(), repo.each_file(larger, WHOLE_COMMIT, |_, _| {}).err(), repo.item_at(larger, "x").err()] {
            assert!(matches!(refused, Some(Error::TooLarge(_))), "{refused:?}");
        }
        // Three of them, each in the one before.
        let nested = (0..2).fold(large, |inner, _| {
            let odb = repo.repo.odb().unwrap();
            let mut data = odb.read(large).unwrap().data()[..(most - 1) * 48].to_vec();
            data.extend_from_slice(b"40000 z\0");
            data.extend_from_slice(inner.as_bytes());
            odb.write(ObjectType::Tree, &data).unwrap()
        });
        assert_eq!(repo.item_at(nested, "z").unwrap().unwrap().kind(), EntryKind::Dir);
        assert!(repo.item_at(nested, "z/z").unwrap().is_some());
        assert!(matches!(repo.item_at(nested, "z/z/file-000000000000000"), Err(Error::TooLarge(_))));
    }

    #[test]
    fn large_folders_take_turns() {
        // Not more than there's room for, but one that's larger alone.
        let threads: Vec<_> = (0..40)
            .map(|i| {
                std::thread::spawn(move || {
                    let bytes = if i % 8 == 0 { ROOM + 1 } else { ROOM / 3 };
                    let _room = Room::for_bytes(bytes);
                    let taken = *TAKEN.lock().unwrap();
                    std::thread::sleep(std::time::Duration::from_millis(2));
                    // Other tests may have some as well.
                    (bytes, taken)
                })
            })
            .collect();
        for t in threads {
            let (bytes, taken) = t.join().unwrap();
            assert!(taken >= bytes && taken <= ROOM.max(bytes), "{bytes} {taken}");
        }
    }
}
