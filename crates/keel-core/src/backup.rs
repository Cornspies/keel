//! `keel backup`: a consistent copy of a data directory, taken while the
//! server keeps running. The copy is itself a data directory: to restore,
//! point `--data-dir` at it.
//!
//! The database is copied first, with SQLite's `VACUUM INTO` (a consistent
//! snapshot, even while the server writes), and the keys with it. The
//! repositories are copied after it (with their wikis), so every commit the
//! database mentions is in them. Large files (Git LFS) are immutable and
//! copied as they are.
//!
//! One damaged repository or unreadable file doesn't keep the rest from
//! being copied: the report says what's missing.

use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, bail};
use sqlx::Connection;
use sqlx::sqlite::{SqliteConnectOptions, SqliteConnection};

/// What a backup copied.
#[derive(Debug, Default)]
pub struct BackupReport {
    pub repos: usize,
    pub wikis: usize,
    /// Repositories deleted between the database snapshot and copying.
    pub skipped: usize,
    pub lfs_objects: usize,
    pub release_files: usize,
    /// Whether the key that the database's secrets are encrypted with is in
    /// the copy: not if it's kept elsewhere.
    pub secret_key: bool,
    pub bytes: u64,
    pub took: Duration,
    /// What couldn't be copied (completely), and why.
    pub failed: Vec<String>,
}

/// Copies the data directory `data_dir` to `out`, which must not exist or
/// be empty. Fails if nothing more can be written there, or without the
/// database; see [`BackupReport::failed`] for anything else.
pub async fn backup(data_dir: &Path, out: &Path) -> anyhow::Result<BackupReport> {
    let started = Instant::now();
    let db = data_dir.join("keel.db");
    if !db.is_file() {
        bail!("{} has no keel.db; is it a keel data directory?", data_dir.display());
    }
    if out.exists() && std::fs::read_dir(out)?.next().is_some() {
        bail!("{} isn't empty", out.display());
    }
    // The database holds secrets (TOTP and webhook secrets, mirror
    // passwords, import tokens): for the server's account only.
    std::fs::create_dir_all(out)?;
    private(out, 0o700)?;
    std::fs::create_dir_all(out.join("repos"))?;

    // 1. The database.
    let snapshot = out.join("keel.db");
    let mut conn = SqliteConnection::connect_with(&SqliteConnectOptions::new().filename(&db).read_only(true))
        .await
        .context("opening the database")?;
    sqlx::query("VACUUM INTO ?1")
        .bind(snapshot.to_string_lossy().into_owned())
        .execute(&mut conn)
        .await
        .context("copying the database")?;
    conn.close().await?;
    private(&snapshot, 0o600)?;
    let mut copy = SqliteConnection::connect_with(&SqliteConnectOptions::new().filename(&snapshot).read_only(true)).await?;
    let repos: Vec<(i64, String, String)> = sqlx::query_as(
        "SELECT r.id, u.username, r.name FROM repositories r JOIN users u ON u.id = r.owner_id ORDER BY r.id",
    )
    .fetch_all(&mut copy)
    .await?;
    copy.close().await?;

    let (data_dir, out) = (data_dir.to_owned(), out.to_owned());
    let mut report = tokio::task::spawn_blocking(move || copy_rest(&data_dir, &out, repos)).await??;
    report.took = started.elapsed();
    Ok(report)
}

/// Copies everything but the database.
fn copy_rest(data_dir: &Path, out: &Path, repos: Vec<(i64, String, String)>) -> anyhow::Result<BackupReport> {
    let mut report = BackupReport::default();
    // 2. The key the database's secrets are encrypted with, if it's kept
    // here, the SSH host key (so clients don't see a changed key after a
    // restore), and the commit signing key (so commits keel signed stay
    // verified). A symlink leads to where somebody keeps a key apart.
    for name in [crate::secrets::KEY_FILE, "ssh_host_ed25519_key", crate::signing::KEY_FILE] {
        let key = data_dir.join(name);
        if std::fs::symlink_metadata(&key).is_ok_and(|meta| meta.is_file())
            && copy_file(&key, &out.join(name), &mut report.failed)?
        {
            private(&out.join(name), 0o600)?;
            report.secret_key |= name == crate::secrets::KEY_FILE;
        }
    }

    // 3. The repositories that the database knows.
    for (id, owner, name) in repos {
        if !copy_repo(data_dir, out, &format!("{id}.git"), &format!("{owner}/{name}"), &mut report.failed)? {
            report.skipped += 1;
            continue;
        }
        report.repos += 1;
        let wiki = copy_repo(data_dir, out, &format!("{id}.wiki.git"), &format!("the wiki of {owner}/{name}"), &mut report.failed)?;
        report.wikis += usize::from(wiki);
    }

    // 4. The files, but not uploads in progress, nor what the database
    // didn't know (see `Core::keep_unknown`).
    let mut copy = |name: &str, but: &dyn Fn(&str) -> bool| copy_files(&data_dir.join(name), &out.join(name), but, &mut report.failed);
    report.lfs_objects = copy("lfs", &|name| name == "tmp")?;
    report.release_files = copy("releases", &|name| name.starts_with("upload-") || name == "unknown")?;
    copy("avatars", &|name| name.ends_with(".tmp"))?;
    report.bytes = dir_size(out)?;
    Ok(report)
}

/// Copies the repository in the folder `folder`, if it's there, and returns
/// whether it was. If it's damaged, its files are copied as they are:
/// what's left of it may be all there is.
fn copy_repo(data_dir: &Path, out: &Path, folder: &str, name: &str, failed: &mut Vec<String>) -> anyhow::Result<bool> {
    let [from, to] = [data_dir, out].map(|dir| dir.join("repos").join(folder));
    if from.exists() && let Err(e) = keel_git::backup(&from, &to) {
        // Unless it was deleted meanwhile.
        if from.exists() {
            failed.push(format!("{name} (repos/{folder}) is damaged, so its files were copied as they are: {e}"));
            copy_files(&from, &to, &|_| false, failed)?;
        }
    }
    Ok(to.exists())
}

/// Restricts `path` to `mode` (Unix only).
pub(crate) fn private(path: &Path, mode: u32) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))?;
    }
    #[cfg(not(unix))]
    let _ = (path, mode);
    Ok(())
}

/// Copies what's in the folder `src`, except for what `but` names there,
/// and symlinks: keel makes none, so they'd be someone else's. Returns how
/// many files.
fn copy_files(src: &Path, dst: &Path, but: &dyn Fn(&str) -> bool, failed: &mut Vec<String>) -> anyhow::Result<usize> {
    let mut n = 0;
    let mut stack: Vec<PathBuf> = vec![src.to_owned()];
    while let Some(dir) = stack.pop() {
        let entries = match std::fs::read_dir(&dir).and_then(Iterator::collect::<std::io::Result<Vec<_>>>) {
            Ok(entries) => entries,
            // It needn't be there, or was removed meanwhile.
            Err(e) if e.kind() == ErrorKind::NotFound => continue,
            Err(e) => {
                failed.push(format!("{}: {e}", dir.display()));
                continue;
            }
        };
        let into = dst.join(dir.strip_prefix(src)?);
        std::fs::create_dir_all(&into).with_context(|| format!("making {}", into.display()))?;
        for entry in entries {
            let (path, name) = (entry.path(), entry.file_name());
            if dir == src && but(&name.to_string_lossy()) {
                continue;
            }
            match entry.file_type() {
                Ok(kind) if kind.is_dir() => stack.push(path),
                Ok(kind) if kind.is_symlink() => {}
                _ => n += usize::from(copy_file(&path, &into.join(name), failed)?),
            }
        }
    }
    Ok(n)
}

/// Copies one file, unless it's gone, or can't be read. Returns whether it
/// did.
fn copy_file(from: &Path, to: &Path, failed: &mut Vec<String>) -> anyhow::Result<bool> {
    let Err(e) = std::fs::copy(from, to) else { return Ok(true) };
    let _ = std::fs::remove_file(to);
    check_room(to, &e)?;
    if e.kind() != ErrorKind::NotFound {
        failed.push(format!("{}: {e}", from.display()));
    }
    Ok(false)
}

/// Fails if `e` says that nothing more can be written at `to`: there's no
/// point in trying the rest.
fn check_room(to: &Path, e: &std::io::Error) -> anyhow::Result<()> {
    if matches!(e.kind(), ErrorKind::StorageFull | ErrorKind::QuotaExceeded | ErrorKind::ReadOnlyFilesystem) {
        bail!("writing {}: {e}", to.display());
    }
    Ok(())
}

fn dir_size(dir: &Path) -> std::io::Result<u64> {
    let mut total = 0;
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        if kind.is_symlink() {
            continue;
        }
        total += if kind.is_dir() { dir_size(&entry.path())? } else { entry.metadata()?.len() };
    }
    Ok(total)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Core;

    #[tokio::test]
    async fn backup_and_restore() {
        let (core, dir) = Core::for_tests().await;
        let ada = core.register("ada", "ada@example.com", "password1").await.unwrap();
        let repo = core.create_repo(&ada, "engine", "", false).await.unwrap();
        let gone = core.create_repo(&ada, "gone", "", false).await.unwrap();
        core.create_issue(repo.id, &ada, "Kept", "").await.unwrap();
        let page = crate::WikiEdit { page: None, title: "Home", text: "Hi", message: "", base: None };
        core.save_wiki_page(&repo, &ada, page).await.unwrap();
        core.create_webhook(crate::HookOwner::Repo(repo.id), "https://ci.example.com/hook", "s3cret", &["push".into()], true)
            .await
            .unwrap();
        // Simulate a repository deleted after the snapshot.
        std::fs::remove_dir_all(core.repo_path(&gone)).unwrap();
        std::fs::create_dir_all(dir.path().join("lfs/ab/cd")).unwrap();
        std::fs::write(dir.path().join("lfs/ab/cd/abcd1234"), "big").unwrap();
        std::fs::create_dir_all(dir.path().join("lfs/tmp")).unwrap();
        std::fs::write(dir.path().join("lfs/tmp/upload"), "partial").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink("/etc/passwd", dir.path().join("lfs/ab/cd/elsewhere")).unwrap();

        let out = tempfile::tempdir().unwrap();
        let target = out.path().join("backup");
        let report = backup(dir.path(), &target).await.unwrap();
        assert_eq!((report.repos, report.wikis, report.skipped, report.lfs_objects), (1, 1, 1, 1));
        assert!(report.bytes > 0);
        assert!(backup(dir.path(), &target).await.is_err(), "won't overwrite");
        assert!(!target.join("lfs/tmp").exists());
        assert!(!target.join("lfs/ab/cd/elsewhere").exists(), "symlinks are skipped");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode(&target), 0o700);
            assert_eq!(mode(&target.join("keel.db")), 0o600);
        }

        // The copy is a working data directory.
        let restored = Core::open(crate::Config { data_dir: target.clone(), ..crate::Config::default() }).await.unwrap();
        let r = restored.repo("ada", "engine").await.unwrap().unwrap();
        assert_eq!(restored.issue(r.id, 1).await.unwrap().unwrap().title, "Kept");
        assert!(keel_git::GitRepo::open(&restored.repo_path(&r)).is_ok());
        assert!(restored.authenticate("ada", "password1").await.unwrap().is_some());
        assert_eq!(restored.signing_public_key(), core.signing_public_key(), "the same signing key");
        assert_eq!(restored.wiki_page(r.id, "Home", None).await.unwrap().unwrap().text, "Hi");
        let hooks = restored.webhooks(crate::HookOwner::Repo(r.id)).await.unwrap();
        assert_eq!(hooks[0].secret, "s3cret", "with the key the secrets were encrypted with");
    }

    /// What's damaged or can't be read doesn't keep the rest from being
    /// copied, and a damaged repository is copied as it is.
    #[cfg(unix)]
    #[tokio::test]
    async fn damaged_parts() {
        use std::os::unix::fs::PermissionsExt;
        let (core, dir) = Core::for_tests().await;
        let ada = core.register("ada", "ada@example.com", "password1").await.unwrap();
        let work = crate::pulls::tests::Work::new();
        let mut paths = Vec::new();
        for name in ["no-head", "no-ref", "no-object", "damaged", "fine"] {
            let repo = core.create_repo(&ada, name, "", false).await.unwrap();
            let path = core.repo_path(&repo);
            for branch in ["main", "upload-x"] {
                work.git(&["push", "-q", path.to_str().unwrap(), &format!("main:{branch}")]);
            }
            paths.push(path);
        }
        let [no_head, no_ref, no_object, damaged, _] = &paths[..] else { unreachable!() };
        let tip = work.tip().to_string();
        std::fs::write(no_head.join("HEAD"), "").unwrap();
        std::fs::write(no_ref.join("refs/heads/upload-x"), "").unwrap();
        std::fs::remove_file(no_object.join("objects").join(&tip[..2]).join(&tip[2..])).unwrap();
        keel_git::repack_if_due(damaged).unwrap();
        let object = damaged.join("objects").join(&tip[..2]).join(&tip[2..]);
        std::fs::set_permissions(&object, std::fs::Permissions::from_mode(0o600)).unwrap();
        std::fs::write(&object, "damaged").unwrap();
        for file in ["lfs/ab/cd/one", "lfs/ab/ce/two", "releases/1", "releases/upload-9", "releases/unknown/2-7", "avatars/1", "avatars/2.tmp"] {
            std::fs::create_dir_all(dir.path().join(file).parent().unwrap()).unwrap();
            std::fs::write(dir.path().join(file), file).unwrap();
        }
        let closed = [dir.path().join("lfs/ab/cd"), dir.path().join("releases/1")];
        for path in &closed {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o000)).unwrap();
        }
        if std::fs::read_dir(&closed[0]).is_ok() {
            return; // Running as root: nothing can't be read.
        }

        let out = tempfile::tempdir().unwrap();
        let report = backup(dir.path(), out.path()).await.unwrap();
        for path in &closed {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        assert_eq!((report.repos, report.skipped, report.lfs_objects, report.release_files), (5, 0, 1, 0));
        assert_eq!(report.failed.len(), 6, "{:#?}", report.failed);
        for (failed, says) in report.failed.iter().zip([
            ["ada/no-head (repos/1.git) is damaged", ""],
            ["ada/no-ref (repos/2.git) is damaged", "refs/heads/upload-x"],
            ["ada/no-object (repos/3.git) is damaged", &tip],
            ["ada/damaged (repos/4.git) is damaged", ""],
            ["lfs/ab/cd: ", "denied"],
            ["releases/1: ", "denied"],
        ]) {
            assert!(says.iter().all(|part| failed.contains(part)), "{failed}");
        }
        let copied = |path: &str| out.path().join(path);
        assert!(report.secret_key && copied("secret.key").is_file() && copied(crate::signing::KEY_FILE).is_file());
        assert_eq!(std::fs::read_to_string(copied("lfs/ab/ce/two")).unwrap(), "lfs/ab/ce/two");
        assert!(copied("avatars/1").is_file() && !copied("avatars/2.tmp").exists());
        assert!(!copied("releases/upload-9").exists() && !copied("releases/unknown").exists());
        // What's left of the damaged ones, all of it.
        assert_eq!(std::fs::read_to_string(copied("repos/1.git/refs/heads/upload-x")).unwrap().trim(), tip);
        assert_eq!(std::fs::read_to_string(copied("repos/2.git/refs/heads/main")).unwrap().trim(), tip);
        assert_eq!(std::fs::read_to_string(copied("repos/4.git/objects").join(&tip[..2]).join(&tip[2..])).unwrap(), "damaged");
        let fine = keel_git::GitRepo::open(&copied("repos/5.git")).unwrap();
        assert_eq!((fine.branch_tip("main"), fine.branch_tip("upload-x")), (Some(work.tip()), Some(work.tip())));

        // A key that somebody keeps elsewhere stays there.
        let key = dir.path().join(crate::secrets::KEY_FILE);
        std::fs::rename(&key, dir.path().join("elsewhere")).unwrap();
        std::os::unix::fs::symlink("elsewhere", &key).unwrap();
        let out = tempfile::tempdir().unwrap();
        let report = backup(dir.path(), out.path()).await.unwrap();
        assert!(!report.secret_key && !out.path().join(crate::secrets::KEY_FILE).exists());
    }
}
