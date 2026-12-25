//! Changing files from the browser: editing, creating, uploading and
//! deleting them, committed as the person doing it, to the branch or to a
//! new branch for a pull request. Branch protection applies as for pushes.

use std::collections::HashSet;
use std::sync::Arc;

use keel_git::{EntryKind, FileChange, GitRepo, Identity, MAX_DEPTH, Oid, RefChange};

use crate::{Access, Core, Error, Repo, Result, User, invalid};

/// Longest path accepted, in bytes.
const MAX_PATH: usize = 1024;
/// Commits are tried again this often when someone pushed to the branch at
/// the same moment.
const ATTEMPTS: usize = 3;
/// So many files are named that somebody else changed.
const NAMED: usize = 5;

/// One file to write or delete.
#[derive(Clone, Debug)]
pub struct FileWrite {
    pub path: String,
    /// `None` deletes the file.
    pub content: Option<Vec<u8>>,
    /// Where the file was before (renaming it).
    pub from: Option<String>,
    /// The file must not exist yet (creating one, rather than uploading).
    pub new: bool,
}

/// A commit made from the browser.
#[derive(Clone, Debug)]
pub struct FileEdit {
    /// The branch the changes were made on.
    pub branch: String,
    /// The commit the person started from, to tell whether someone else
    /// changed the files since; `None` in an empty repository, or to not
    /// check.
    pub base: Option<Oid>,
    /// Commit to this new branch instead of `branch`.
    pub new_branch: Option<String>,
    pub message: String,
    pub files: Vec<FileWrite>,
}

/// Whether a file system would take `part` for `.git`, as git checks in
/// what's pushed (`fsck`'s `hasDotgit`): macOS ignores some invisible
/// characters in names, Windows ignores trailing dots and spaces, knows
/// `.git` as `git~1` too, and reads `name:stream` as the file `name`. A
/// tree with such an entry could write into the `.git` directory of
/// whoever checks it out there.
fn is_dot_git(part: &str) -> bool {
    let visible: String = part
        .chars()
        .filter(|c| !matches!(c, '\u{200c}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{206a}'..='\u{206f}' | '\u{feff}'))
        .collect();
    if visible.eq_ignore_ascii_case(".git") {
        return true;
    }
    let lower = part.to_ascii_lowercase();
    let rest = lower.strip_prefix(".git").or_else(|| lower.strip_prefix("git~1"));
    rest.is_some_and(|r| {
        let r = r.trim_start_matches(['.', ' ']);
        r.is_empty() || r.starts_with(':')
    })
}

/// Whether files can be made or changed at `path`: no empty, `.` or `..`
/// parts, nothing in `.git` (or what some file system takes for it), and no
/// `\u{FFFD}`: names that aren't UTF-8 are shown with it, and what's written
/// there would be another file. Nor spaces at its ends, which get lost where
/// people type it (see [`clean_path`]).
pub fn check_path(path: &str) -> Result<()> {
    if path.is_empty() {
        return invalid("Files need a name.");
    }
    if path.len() > MAX_PATH || path.split('/').count() > MAX_DEPTH {
        return invalid("That path is too long.");
    }
    if path.trim() != path {
        return invalid(format!("“{path}” begins or ends with a space."));
    }
    for part in path.split('/') {
        if part.is_empty() || part == "." || part == ".." || is_dot_git(part) {
            return invalid(format!("“{path}” isn't a valid path."));
        }
        if part.chars().any(|c| c.is_control() || matches!(c, '\\' | '\u{FFFD}')) || part.len() > 255 {
            return invalid(format!("“{part}” isn't a valid file name."));
        }
    }
    Ok(())
}

/// The path that somebody typed for a file, if there can be one (see
/// [`check_path`]).
pub fn clean_path(typed: &str) -> Result<String> {
    let path = typed.trim_matches(|c: char| c == '/' || c.is_whitespace());
    check_path(path)?;
    Ok(path.to_owned())
}

/// The text of a file with this `data` and whether its lines end with
/// `\r\n`, if it can be changed in the browser. If that would change more
/// than the person does: why it can't, as part of a sentence.
pub fn editable_text(data: &[u8]) -> std::result::Result<(&str, bool), &'static str> {
    let text = std::str::from_utf8(data).map_err(|_| "its text isn't in UTF-8, and would be changed")?;
    let crlf = mostly_crlf(text).ok_or("its line endings would be changed")?;
    Ok((text, crlf))
}

/// Whether most lines end with `\r\n`. Browsers have one kind of line ending
/// for a whole text, so in a file with both, the lines with the other kind
/// change. `None` if there's also `\r` alone, as in very old files.
fn mostly_crlf(text: &str) -> Option<bool> {
    let count = |ending: &str| text.matches(ending).count();
    let crlf = count("\r\n");
    (count("\r") == crlf).then(|| 2 * crlf > count("\n"))
}

fn called(kind: EntryKind) -> &'static str {
    match kind {
        EntryKind::Dir => "a folder",
        EntryKind::File | EntryKind::Executable => "a file",
        EntryKind::Symlink => "a symbolic link",
        EntryKind::Submodule => "a submodule",
    }
}

/// Whether the changes can be committed on top of `tip`. It's an
/// [`Error::Conflict`] if someone else changed the same files since `base`.
fn check(g: &GitRepo, base: Option<Oid>, tip: Option<Oid>, files: &[FileWrite]) -> keel_git::Result<Result<()>> {
    let kind = |path: &str| tip.map_or(Ok(None), |tip| g.kind_at(tip, path));
    let content = |commit: Oid, path: &str| Ok::<_, keel_git::Error>(g.blob_info(commit, path)?.map(|file| file.id));
    let mut paths = HashSet::new();
    if let Some(f) = files.iter().find(|f| !paths.insert(f.path.as_str())) {
        return Ok(invalid(format!("There are two files called {}.", f.path)));
    }
    let mut changed = Vec::new();
    for f in files {
        let there = kind(&f.path)?;
        if f.content.is_some() {
            for (end, _) in f.path.match_indices('/') {
                let folder = &f.path[..end];
                match kind(folder)?.or(paths.contains(folder).then_some(EntryKind::File)) {
                    Some(EntryKind::Dir) => {}
                    Some(other) => return Ok(invalid(format!("{folder} is {}, not a folder.", called(other)))),
                    None => break,
                }
            }
            match there {
                Some(there @ (EntryKind::Dir | EntryKind::Submodule)) => return Ok(invalid(format!("{} is {}.", f.path, called(there)))),
                Some(_) if f.new || f.from.is_some() => return Ok(invalid(format!("A file named {} already exists.", f.path))),
                _ => {}
            }
        } else if there.is_none_or(|there| matches!(there, EntryKind::Dir | EntryKind::Submodule)) {
            return Ok(invalid(format!("{} doesn't exist (any more).", f.path)));
        }
        // Whether somebody else changed them isn't known without a base. One
        // that isn't there any more is too old to tell.
        if let (Some(base), Some(tip)) = (base, tip)
            && base != tip
            && !f.new
        {
            let path = f.from.as_ref().unwrap_or(&f.path);
            let now = content(tip, path)?;
            if !content(base, path).is_ok_and(|before| before == now) {
                changed.push(path.as_str());
            }
        }
    }
    if changed.is_empty() {
        return Ok(Ok(()));
    }
    let more = changed.len().saturating_sub(NAMED);
    let names = changed[..changed.len() - more].join(", ");
    let and_more = if more > 0 { format!(" and {more} more") } else { String::new() };
    Ok(Err(Error::Conflict(format!("{names}{and_more} changed while you were working."))))
}

impl Core {
    /// Commits `edit` as `user`. Returns the branch committed to and the
    /// new commit.
    ///
    /// It's an [`Error::Conflict`] if someone else changed the same files
    /// since `edit.base`.
    pub async fn commit_file_edit(&self, repo: &Repo, user: &User, mut edit: FileEdit) -> Result<(String, Oid)> {
        if self.access(repo, Some(user)).await? < Access::Write {
            return Err(Error::NotFound);
        }
        if self.is_mirror(repo.id).await? {
            return invalid("This repository is a mirror; change the repository it mirrors.");
        }
        if edit.files.is_empty() {
            return invalid("There's nothing to commit.");
        }
        // Refused if the files written don't fit in what the owner may
        // still store.
        let written: u64 = edit.files.iter().filter_map(|f| f.content.as_ref()).map(|c| c.len() as u64).sum();
        let room = self.reserve_repo_storage(repo.id, written.max(1)).await?;
        for f in &mut edit.files {
            f.from.take_if(|from| *from == f.path);
            for path in std::iter::once(&f.path).chain(&f.from) {
                check_path(path)?;
            }
        }
        let message = edit.message.trim().replace("\r\n", "\n");
        if message.is_empty() {
            return invalid("Commits need a message.");
        }
        // "A new branch" named like the branch itself is that branch, and
        // its protection applies.
        let new_branch = edit.new_branch.take().filter(|name| name.trim() != edit.branch);
        edit.new_branch = new_branch;
        let to_new_branch = edit.new_branch.is_some();
        // Where a new branch starts: at commits that may be on it.
        let mut start = None;
        let target = match edit.new_branch.as_deref().map(str::trim) {
            Some(name) => {
                if !keel_git::valid_branch_name(name) {
                    return invalid(format!("“{name}” isn't a valid branch name."));
                }
                let name = name.to_owned();
                // As for a push of a new branch.
                let from = edit.branch.clone();
                start = self.git(repo.id, move |g| Ok(g.branch_tip(&from))).await?;
                if let Some(start) = start
                    && let Some(why) = self.unverified_branch(repo.id, &name, start).await?
                {
                    return invalid(format!("Can't create {name} here: {why}"));
                }
                name
            }
            None => {
                if !self.may_update_branch(repo.id, &edit.branch, false, false).await? {
                    return invalid(format!(
                        "{} is protected: commit to a new branch and open a pull request instead.",
                        edit.branch
                    ));
                }
                edit.branch.clone()
            }
        };
        let (name, email, signer) = (user.username.clone(), self.commit_email(user), self.signer());
        let to = target.clone();
        let committed = self
            .git(repo.id, move |g| {
                let who = Identity::new(&name, &email).signed_by(&*signer);
                for _ in 0..ATTEMPTS {
                    let tip = g.branch_tip(&edit.branch);
                    if tip.is_none() && (edit.base.is_some() || g.has_branches()?) {
                        return Ok(invalid(format!("The branch {} doesn't exist (any more).", edit.branch)));
                    }
                    if to_new_branch && g.branch_tip(&to).is_some() {
                        return Ok(invalid(format!("A branch named {to} already exists.")));
                    }
                    if to_new_branch && tip != start {
                        return Ok(invalid(format!("The branch {} changed just now; try again.", edit.branch)));
                    }
                    if let Err(why) = check(g, edit.base, tip, &edit.files)? {
                        return Ok(Err(why));
                    }
                    let mut changes = Vec::new();
                    for f in &edit.files {
                        // (Not if they know that it's gone.)
                        if let (Some(from), Some(tip)) = (&f.from, tip)
                            && g.blob_info(tip, from)?.is_some()
                        {
                            changes.push(FileChange { path: from, content: None, mode_of: None });
                        }
                        let mode_of = Some(f.from.as_deref().unwrap_or(&f.path));
                        changes.push(FileChange { path: &f.path, content: f.content.as_deref(), mode_of });
                    }
                    let old = if to_new_branch { None } else { tip };
                    match g.commit_changes(&to, tip, old, &changes, &message, &who) {
                        Ok(commit) => return Ok(Ok((old, commit))),
                        // Someone pushed just now, maybe other files.
                        Err(keel_git::Error::Moved) => {}
                        // E.g. a `.gitmodules` git would refuse in a push.
                        Err(keel_git::Error::Other(msg) | keel_git::Error::Refused(msg)) => return Ok(invalid(format!("Can't commit: {msg}."))),
                        Err(e) => return Err(e),
                    }
                }
                Ok(invalid(format!("The branch {} is changing too fast; try again.", edit.branch)))
            })
            .await?;
        let (old, commit) = committed?;
        let change = RefChange::branch(&target, old, Some(commit));
        self.after_arrival(repo.id, Some(user.id), vec![change], Some(Arc::new(room))).await?;
        Ok((target, commit))
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::io::Write;
    use std::path::Path;
    use std::process::{Command, Stdio};

    use super::*;

    /// What git says to `args` in the repository at `dir`.
    pub(crate) fn git(dir: &Path, args: &[&str], input: &str) -> String {
        let mut child = Command::new("git")
            .args(["-c", "user.name=Ada", "-c", "user.email=ada@example.com"])
            .args(args)
            .current_dir(dir)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(input.as_bytes()).unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success(), "{args:?}");
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    }

    fn write(path: &str, text: &str) -> FileWrite {
        FileWrite { path: path.into(), content: Some(text.as_bytes().to_vec()), from: None, new: false }
    }

    #[test]
    fn paths() {
        assert_eq!(clean_path(" /docs/a b.md/ ").unwrap(), "docs/a b.md");
        for bad in ["", "/", "a//b", "../x", "a/./b", ".git/config", "a/.GIT/x", "a\\b", "x\ny"] {
            assert!(clean_path(bad).is_err(), "{bad:?}");
        }
        // What macOS or Windows would take for `.git`.
        for bad in [".g\u{200c}it/config", "a/.Git\u{feff}/x", ".git./config", ".git /x", "GIT~1/config", "git~1. ./x", ".git::$INDEX_ALLOCATION/x", ".git. :x"] {
            assert!(clean_path(bad).is_err(), "{bad:?}");
        }
        for fine in [".gitignore", ".github/workflows/ci.yml", ".gitmodules", "git~10", ".git-blame-ignore-revs", "x.git/y", "git~1x"] {
            assert_eq!(clean_path(fine).unwrap(), fine);
        }
        // Files can be called " x", but nobody types that, or sees it.
        assert_eq!(clean_path("/ a/b\t/").unwrap(), "a/b");
        for bad in [" x", "x ", "/x", "x/", "a/b\u{a0}"] {
            assert!(check_path(bad).is_err(), "{bad:?}");
        }
        check_path("a / b").unwrap();
        assert!(check_path(&"a/".repeat(MAX_DEPTH - 1)).is_err() && check_path(&vec!["a"; MAX_DEPTH].join("/")).is_ok());
        assert!(check_path(&vec!["a"; MAX_DEPTH + 1].join("/")).is_err());
    }

    #[test]
    fn line_endings() {
        assert_eq!(mostly_crlf("a\r\nb\r\nc"), Some(true));
        assert_eq!(mostly_crlf("a\nb\r\nc\r\n"), Some(true));
        assert_eq!(mostly_crlf("a\nb\r\n"), Some(false));
        assert_eq!((mostly_crlf(""), mostly_crlf("a\n")), (Some(false), Some(false)));
        assert_eq!((mostly_crlf("a\rb"), mostly_crlf("a\r\r\nb")), (None, None));
    }

    #[tokio::test]
    async fn editing_files() {
        let (core, _dir) = Core::for_tests().await;
        let ada = core.register("ada", "ada@example.com", "password1").await.unwrap();
        let bob = core.register("bob", "bob@example.com", "password1").await.unwrap();
        let repo = core.create_repo(&ada, "engine", "", false).await.unwrap();
        let edit = |branch: &str, base, files: Vec<FileWrite>| FileEdit {
            branch: branch.into(),
            base,
            new_branch: None,
            message: "Change".into(),
            files,
        };
        let read = |rev: Oid, path: &str| {
            let g = GitRepo::open(&core.repo_path(&repo)).unwrap();
            g.blob(rev, path, usize::MAX).unwrap().map(|b| String::from_utf8(b.data).unwrap())
        };

        // The first file of an empty repository.
        let new_readme = FileWrite { new: true, ..write("README.md", "# Engine\n") };
        let (branch, first) = core.commit_file_edit(&repo, &ada, edit("main", None, vec![new_readme.clone()])).await.unwrap();
        assert_eq!(branch, "main");
        assert_eq!(read(first, "README.md").as_deref(), Some("# Engine\n"));
        assert!(core.commit_file_edit(&repo, &ada, edit("main", Some(first), vec![new_readme])).await.is_err(), "exists");
        // Readers can't.
        assert!(matches!(core.commit_file_edit(&repo, &bob, edit("main", Some(first), vec![write("a", "")])).await, Err(Error::NotFound)));

        // Edit and rename; then an edit based on the old version conflicts.
        let moved = FileWrite { from: Some("README.md".into()), ..write("docs/README.md", "# Engine!\n") };
        let (_, second) = core.commit_file_edit(&repo, &ada, edit("main", Some(first), vec![moved])).await.unwrap();
        assert_eq!(read(second, "README.md"), None);
        assert_eq!(read(second, "docs/README.md").as_deref(), Some("# Engine!\n"));
        let stale = edit("main", Some(first), vec![write("README.md", "late")]);
        let err = core.commit_file_edit(&repo, &ada, stale).await.unwrap_err();
        assert!(matches!(&err, Error::Conflict(why) if why == "README.md changed while you were working."), "{err}");
        let onto = FileWrite { from: Some("docs/README.md".into()), ..write("NOTES", "x") };
        let (_, notes) = core.commit_file_edit(&repo, &ada, edit("main", Some(second), vec![write("NOTES", "n")])).await.unwrap();
        assert!(core.commit_file_edit(&repo, &ada, edit("main", Some(notes), vec![onto])).await.is_err(), "renaming onto a file");
        // Other files may have changed meanwhile.
        let (_, third) = core.commit_file_edit(&repo, &ada, edit("main", Some(first), vec![write("LICENSE", "MIT")])).await.unwrap();

        // To a new branch; protected branches only allow that.
        core.save_branch_rule(repo.id, &crate::BranchRule {
            id: 0,
            pattern: "main".into(),
            require_pull: true,
            required_approvals: 0,
            dismiss_stale: false,
            allow_force_push: false,
            required_checks: String::new(),
            require_signed: false,
        })
            .await
            .unwrap();
        let direct = core.commit_file_edit(&repo, &ada, edit("main", Some(third), vec![write("x", "1")])).await.unwrap_err();
        assert!(direct.to_string().contains("protected"), "{direct}");
        // Also when "committing to a new branch" named like the protected one.
        for name in ["main", " main "] {
            let mut sneaky = edit("main", Some(third), vec![write("x", "1")]);
            sneaky.new_branch = Some(name.into());
            let err = core.commit_file_edit(&repo, &ada, sneaky).await.unwrap_err();
            assert!(err.to_string().contains("protected"), "{err}");
        }
        let g = GitRepo::open(&core.repo_path(&repo)).unwrap();
        assert_eq!(g.branch_tip("main"), Some(third));
        let mut branched = edit("main", Some(third), vec![write("x", "1")]);
        branched.new_branch = Some("ada-patch-1".into());
        let (branch, commit) = core.commit_file_edit(&repo, &ada, branched.clone()).await.unwrap();
        assert_eq!(branch, "ada-patch-1");
        assert_eq!(read(commit, "NOTES").as_deref(), Some("n"));
        assert!(core.commit_file_edit(&repo, &ada, branched).await.is_err(), "the branch exists now");

        // Deleting.
        let mut delete = edit("ada-patch-1", Some(commit), vec![FileWrite { content: None, ..write("x", "") }]);
        delete.message = "Delete x".into();
        let (_, deleted) = core.commit_file_edit(&repo, &ada, delete.clone()).await.unwrap();
        assert_eq!(read(deleted, "x"), None);
        delete.base = Some(deleted);
        assert!(core.commit_file_edit(&repo, &ada, delete).await.is_err(), "already gone");
    }

    /// What can't be where it's to go has a reason, and what someone else did
    /// meanwhile is told apart from it.
    #[tokio::test]
    async fn files_in_the_way() {
        let (core, _dir) = Core::for_tests().await;
        let ada = core.register("ada", "ada@example.com", "password1").await.unwrap();
        let repo = core.create_repo(&ada, "engine", "", false).await.unwrap();
        let dir = core.repo_path(&repo);
        let git = |args: &[&str], input: &str| git(&dir, args, input);
        let blob = git(&["hash-object", "-w", "--stdin"], "text\n");
        let lib = git(&["mktree"], &format!("100755 blob {blob}\tmain.rs\n100644 blob {blob}\t x\n100644 blob {blob}\tx\n"));
        let entries = [
            format!("100644 blob {blob}\ta"),
            format!("100644 blob {blob}\t a"),
            format!("040000 tree {lib}\tlib"),
            format!("120000 blob {blob}\tlink"),
            format!("160000 commit {}\tsub", "1".repeat(40)),
        ];
        let top = git(&["mktree", "--missing"], &entries.map(|e| e + "\n").concat());
        let commit = git(&["commit-tree", "-m", "first", &top], "");
        git(&["update-ref", "refs/heads/main", &commit], "");
        let first = Oid::from_str(&commit).ok();
        let commit = |base, files| {
            let edit = FileEdit { branch: "main".into(), base, new_branch: None, message: "Change".into(), files };
            core.commit_file_edit(&repo, &ada, edit)
        };
        let new = |path: &str| FileWrite { new: true, ..write(path, "x") };
        let moved = |from: &str, to: &str| FileWrite { from: Some(from.into()), ..write(to, "x") };
        let gone = |path: &str| FileWrite { content: None, ..write(path, "") };
        for (files, why) in [
            (vec![new("a/b")], "a is a file, not a folder."),
            (vec![new("lib/main.rs/b/c")], "lib/main.rs is a file, not a folder."),
            (vec![new("link/b")], "link is a symbolic link, not a folder."),
            (vec![new("sub/b")], "sub is a submodule, not a folder."),
            (vec![moved("a", "a/x")], "a is a file, not a folder."),
            (vec![new("sub")], "sub is a submodule."),
            (vec![write("sub", "x")], "sub is a submodule."),
            (vec![write("lib", "x")], "lib is a folder."),
            (vec![moved("lib/main.rs", "lib")], "lib is a folder."),
            (vec![new("link")], "A file named link already exists."),
            (vec![write("b", "1"), write("c", "2"), write("b", "3")], "There are two files called b."),
            (vec![write("b", "1"), write("b/c", "2")], "b is a file, not a folder."),
            (vec![gone("lib")], "lib doesn't exist (any more)."),
            (vec![gone("sub")], "sub doesn't exist (any more)."),
            (vec![gone("b")], "b doesn't exist (any more)."),
            // Not the file without the space.
            (vec![gone(" a")], "“ a” begins or ends with a space."),
            (vec![moved(" a", "b")], "“ a” begins or ends with a space."),
            (vec![write("a ", "x")], "“a ” begins or ends with a space."),
        ] {
            let paths: Vec<_> = files.iter().map(|f| (f.from.clone(), f.path.clone())).collect();
            let err = commit(first, files).await.unwrap_err();
            assert!(matches!(&err, Error::Invalid(is) if is == why), "{paths:?}: {err:?}");
        }
        let main = || git(&["rev-parse", "main"], "");
        assert_eq!(main(), first.unwrap().to_string());

        // Someone else changes some files, and deletes one.
        let six = |text: &str| (0..6).map(|i| write(&format!("f{i}"), text)).collect::<Vec<_>>();
        let (_, second) = commit(first, [vec![gone("a"), write("lib/x", "theirs")], six("theirs")].concat()).await.unwrap();
        for (files, why) in [
            (vec![write("lib/x", "mine")], "lib/x changed while you were working."),
            (vec![gone("lib/x")], "lib/x changed while you were working."),
            (vec![write("a", "mine")], "a changed while you were working."),
            (vec![moved("a", "b")], "a changed while you were working."),
            (six("mine"), "f0, f1, f2, f3, f4 and 1 more changed while you were working."),
        ] {
            for base in [first, Oid::from_str(&"2".repeat(40)).ok()] {
                let err = commit(base, files.clone()).await.unwrap_err();
                assert!(matches!(&err, Error::Conflict(is) if is == why), "{err:?}");
            }
        }
        // Knowing that, they can go on.
        let (_, third) = commit(Some(second), vec![write("lib/x", "mine"), moved("a", "b"), moved("lib/main.rs", "bin/main.rs")]).await.unwrap();
        let files = git(&["ls-tree", "-r", "--format=%(objectmode) %(path)", &third.to_string()], "");
        assert!(["100755 bin/main.rs", "100644 b", "100644 lib/x", "100644 lib/ x"].iter().all(|f| files.lines().any(|l| l == *f)), "{files}");
        assert!(!files.contains("lib/main.rs") && !files.lines().any(|l| l == "100644 a"), "{files}");
        assert_eq!(git(&["show", "main:lib/x"], ""), "mine");
    }

    #[tokio::test]
    async fn files_git_refuses() {
        let (core, _dir) = Core::for_tests().await;
        let ada = core.register("ada", "ada@example.com", "password1").await.unwrap();
        let repo = core.create_repo(&ada, "engine", "", false).await.unwrap();
        let edit = |base, files: Vec<FileWrite>| FileEdit { branch: "main".into(), base, new_branch: None, message: "Change".into(), files };
        let (_, first) = core.commit_file_edit(&repo, &ada, edit(None, vec![write("README.md", "# Engine\n")])).await.unwrap();

        // Git reads on after a section's `]`, and takes more than one space
        // before the name; and Windows takes these for `.gitmodules` too.
        let evil = [
            "[submodule \"x\"] url = -uext::sh #]\n\tpath = x\n",
            "[submodule  \"../../.git/modules/evil\"]\n\tpath = x\n\turl = https://example.com/x\n",
        ];
        for text in evil {
            for path in [".gitmodules", ".gitmodules.", "GITMOD~1", "lib/.GITMODULES"] {
                let err = core.commit_file_edit(&repo, &ada, edit(Some(first), vec![write(path, text)])).await.unwrap_err();
                let refused = format!("Can't commit: git refuses {path} (gitmodules");
                assert!(matches!(&err, Error::Invalid(m) if m.starts_with(&refused)), "{path}: {err}");
            }
        }
        // Renamed into place, uploaded with other files, or a folder by that name.
        let renamed = FileWrite { from: Some("README.md".into()), ..write(".gitmodules", evil[0]) };
        let err = core.commit_file_edit(&repo, &ada, edit(Some(first), vec![renamed])).await.unwrap_err();
        assert!(matches!(&err, Error::Invalid(m) if m.starts_with("Can't commit: git refuses .gitmodules (gitmodules")), "{err}");
        let upload = vec![write("a.txt", "a"), write("b/.gitmodules", evil[1])];
        let err = core.commit_file_edit(&repo, &ada, edit(Some(first), upload)).await.unwrap_err();
        assert!(matches!(&err, Error::Invalid(m) if m.starts_with("Can't commit: git refuses b/.gitmodules (gitmodules")), "{err}");
        let err = core.commit_file_edit(&repo, &ada, edit(Some(first), vec![write(".gitmodules/x", "")])).await.unwrap_err();
        assert!(err.to_string().contains("gitmodulesBlob"), "{err}");
        let g = GitRepo::open(&core.repo_path(&repo)).unwrap();
        assert_eq!(g.branch_tip("main"), Some(first));

        let fine = "[submodule \"sub\"]\n\tpath = vendor/sub\n\turl = https://example.com/sub.git\n\tupdate = checkout\n";
        core.commit_file_edit(&repo, &ada, edit(Some(first), vec![write(".gitmodules", fine)])).await.unwrap();
    }
}
