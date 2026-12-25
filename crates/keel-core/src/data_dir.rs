//! The data directory, which one keel at a time uses.

use std::fs::{File, TryLockError};
use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::{Context, bail};

/// Makes the data directory `dir`, if it isn't there. It holds secrets, so
/// it's for keel's own account only.
pub(crate) fn make(dir: &Path) -> anyhow::Result<()> {
    if !dir.exists() {
        std::fs::create_dir_all(dir).with_context(|| format!("making {}", dir.display()))?;
        crate::backup::private(dir, 0o700)?;
    }
    Ok(())
}

/// How long a keel that starts waits for another one to stop, which takes
/// less: a restart can start the new one early.
const WAIT: Duration = if cfg!(test) { Duration::from_millis(300) } else { Duration::from_secs(30) };

/// Keeps other keels from serving the data directory `dir` (which is made if
/// it isn't there) until this is dropped or keel ends, however it does. They
/// would clean up what looks left over: repositories that are just being
/// made, what mirrors are fetching, and imports, which only one of them
/// knows of. Fails if there's another one already, and doesn't stop.
pub fn lock_data_dir(dir: &Path) -> anyhow::Result<File> {
    make(dir)?;
    let path = dir.join("keel.lock");
    let file = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .with_context(|| format!("opening {}", path.display()))?;
    let started = Instant::now();
    let mut waiting = false;
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(file),
            Err(TryLockError::WouldBlock) if started.elapsed() < WAIT => {
                if !std::mem::replace(&mut waiting, true) {
                    tracing::info!("another keel uses {}: waiting for it to stop", dir.display());
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            Err(TryLockError::WouldBlock) => bail!(
                "another keel uses the data directory {}: stop that one first, or give this one a directory of its own (--data-dir)",
                dir.display()
            ),
            // Some network file systems have no locks.
            Err(TryLockError::Error(e)) => {
                tracing::warn!("{} can't be locked ({e}): make sure that only one keel uses it", path.display());
                return Ok(file);
            }
        }
    }
}

/// Moves what's at `path`, which the database doesn't know, to the folder
/// `unknown` beside it, as something new needs its place. It may be needed:
/// keel can have been started with an older database than the files are
/// from. (Or keel stopped just before it added it.)
pub(crate) fn keep_unknown(path: &Path) -> anyhow::Result<()> {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let folder = path.with_file_name("unknown");
    let to = folder.join(format!("{name}-{}", crate::now()));
    std::fs::create_dir_all(&folder)
        .and_then(|()| std::fs::rename(path, &to))
        .with_context(|| format!("moving {} to {}", path.display(), to.display()))?;
    tracing::warn!(
        "something was at {} that the database doesn't know, and the place is needed: it's at {} now. Delete it if it isn't needed",
        path.display(),
        to.display()
    );
    Ok(())
}

/// What to tell whoever runs keel if there are files in `dir` with numbers
/// (`ids`) that the database hasn't given out yet.
pub(crate) fn newer_than_database(what: &str, ids: &[i64], dir: &Path) -> String {
    let shown: Vec<String> = ids.iter().take(10).map(i64::to_string).collect();
    format!(
        "{} {what} in {} are newer than the database ({}{}): if keel.db was replaced by an older one, put the right one \
         back before new ones need their places",
        ids.len(),
        dir.display(),
        shown.join(", "),
        if ids.len() > shown.len() { ", …" } else { "" }
    )
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    use crate::{Core, Repo};

    #[test]
    fn one_at_a_time() {
        let parent = tempfile::tempdir().unwrap();
        let dir = parent.path().join("data");
        let first = lock_data_dir(&dir).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777, 0o700);
        }
        let refused = lock_data_dir(&dir).unwrap_err().to_string();
        assert!(refused.contains("another keel uses") && refused.contains(dir.to_str().unwrap()), "{refused}");
        lock_data_dir(&parent.path().join("other")).unwrap();
        // One that starts while the first stops waits for it.
        let second = std::thread::spawn({
            let dir = dir.clone();
            move || lock_data_dir(&dir).map(drop)
        });
        std::thread::sleep(WAIT / 3);
        drop(first);
        second.join().unwrap().unwrap();
    }

    /// keel is started without its database, and with an older one: it
    /// doesn't delete what those don't know, not even if people go on with
    /// it.
    #[tokio::test]
    async fn with_another_database() {
        async fn fill(core: &Core, dir: &Path, name: &str) -> (Repo, PathBuf) {
            let user = core.register(name, &format!("{name}@example.com"), "password1").await.unwrap();
            let repo = core.create_repo(&user, "engine", "", false).await.unwrap();
            std::fs::write(core.repo_path(&repo).join("mine"), name).unwrap();
            let sql = "INSERT INTO releases (repo_id, tag, created_at) VALUES (?1, 'v1', 0) RETURNING id";
            let (id,): (i64,) = sqlx::query_as(sql).bind(repo.id).fetch_one(&core.db).await.unwrap();
            let release = core.release(repo.id, id).await.unwrap().unwrap();
            let file = dir.join("file");
            std::fs::write(&file, name).unwrap();
            let room = core.reserve_storage(user.id, 1).await.unwrap();
            let asset = core.add_release_asset(&release, &user, "f", "", &file, 1, room).await.unwrap();
            let oid = format!("{:0<64}", ["ada", "eve"].iter().position(|n| *n == name).unwrap());
            std::fs::create_dir_all(core.lfs_tmp_dir()).unwrap();
            let upload = core.lfs_tmp_dir().join(name);
            std::fs::write(&upload, name).unwrap();
            let room = core.reserve_storage(user.id, 1).await.unwrap();
            core.lfs_store(repo.id, &upload, &oid, 1, room).await.unwrap();
            (repo, core.release_asset_path(asset.id))
        }
        async fn clean(core: &Core) {
            core.clean_repos().await.unwrap();
            core.prune_lfs().await.unwrap();
            core.prune_release_assets().await.unwrap();
        }
        let work = tempfile::tempdir().unwrap();
        let (core, dir) = Core::for_tests().await;
        let open = async || Core::open(core.config.as_ref().clone()).await.unwrap();
        let db = core.config.db_path();
        let older = work.path().join("older.db");
        sqlx::query("VACUUM INTO ?1").bind(older.to_str().unwrap()).execute(&core.db).await.unwrap();
        let (repo, asset) = fill(&core, work.path(), "ada").await;
        let (repo, oid) = (core.repo_path(&repo), format!("{:0<64}", 0));
        core.db.close().await;
        let right = work.path().join("right.db");
        std::fs::rename(&db, &right).unwrap();

        // Nobody does anything but look.
        for older in [None, Some(&older)] {
            if let Some(older) = older {
                std::fs::copy(older, &db).unwrap();
            }
            let other = open().await;
            clean(&other).await;
            other.db.close().await;
            std::fs::remove_file(&db).unwrap();
            assert_eq!(std::fs::read(repo.join("mine")).unwrap(), b"ada");
            assert_eq!(std::fs::read(&asset).unwrap(), b"ada");
            assert!(core.lfs_path(&oid).is_file());
        }
        // Or they go on, with the same numbers.
        std::fs::copy(&older, &db).unwrap();
        let other = open().await;
        let (its, file) = fill(&other, work.path(), "eve").await;
        assert_eq!((other.repo_path(&its), &file), (repo.clone(), &asset));
        clean(&other).await;
        other.db.close().await;
        assert_eq!((std::fs::read(repo.join("mine")).unwrap(), std::fs::read(&asset).unwrap()), (b"eve".to_vec(), b"eve".to_vec()));
        let kept = |folder: &str| {
            let mut found = std::fs::read_dir(dir.path().join(folder).join("unknown")).unwrap().map(|e| e.unwrap().path());
            (found.next().unwrap(), found.count()).0
        };
        assert_eq!(std::fs::read(kept("repos").join("mine")).unwrap(), b"ada");
        assert_eq!(std::fs::read(kept("releases")).unwrap(), b"ada");
        assert!(core.lfs_path(&oid).is_file());
        // With the right one, large files are known again.
        std::fs::copy(&right, &db).unwrap();
        let core = open().await;
        clean(&core).await;
        assert_eq!(core.lfs_object(1, &oid).await.unwrap(), Some(1));
    }
}
