//! Releases: notes and files attached to a tag. A release can start as a
//! draft (visible to people with write access); publishing it creates its
//! tag if needed.

use std::path::{Path, PathBuf};

use keel_git::RefChange;

use crate::activity::Activity;
use crate::issues::{digest, same_text, shown_text, unchanged};
use crate::{Core, Error, Repo, Reservation, Result, User, file_bytes, invalid, now, one_line};

const MAX_ASSETS: i64 = 100;

#[derive(Clone, Debug, PartialEq, Eq, sqlx::FromRow)]
pub struct Release {
    pub id: i64,
    pub repo_id: i64,
    pub tag: String,
    pub target: String,
    pub title: String,
    pub notes: String,
    pub draft: bool,
    pub prerelease: bool,
    pub author: Option<String>,
    /// For a release imported from elsewhere, whose author has no account
    /// here: their profile there.
    pub imported_author: Option<String>,
    pub created_at: i64,
    pub published_at: Option<i64>,
}

impl Release {
    /// The title, or the tag without one.
    pub fn name(&self) -> &str {
        if self.title.is_empty() { &self.tag } else { &self.title }
    }

    /// What somebody who changes it has seen of it, for
    /// [`unchanged`](crate::unchanged).
    pub fn digest(&self) -> String {
        digest(&[&self.title, &self.notes, if self.prerelease { "pre-release" } else { "" }])
    }
}

#[derive(Clone, Debug, PartialEq, Eq, sqlx::FromRow)]
pub struct ReleaseAsset {
    pub id: i64,
    pub release_id: i64,
    pub name: String,
    pub size: i64,
    pub content_type: String,
    pub downloads: i64,
    pub created_at: i64,
}

/// What happened to a release, for webhooks and the activity feed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReleaseAction {
    Published,
    Edited,
    Deleted,
}

macro_rules! release_select {
    () => {
        concat!(
            "SELECT r.id, r.repo_id, r.tag, r.target, r.title, ",
            shown_text!("r.notes"),
            " AS notes, r.draft, r.prerelease,
            u.username AS author, CASE WHEN u.username IS NULL THEN r.original_author END AS imported_author,
            r.created_at, r.published_at
         FROM releases r LEFT JOIN users u ON u.id = r.author_id "
        )
    };
}

fn validate_asset_name(name: &str) -> Result<()> {
    let ok = !name.is_empty()
        && name.len() <= 255
        && !name.contains(['/', '\\'])
        && name != "."
        && name != ".."
        && !name.chars().any(char::is_control);
    if !ok {
        return invalid("File names can't be empty or contain slashes.");
    }
    Ok(())
}

impl Core {
    pub fn release_asset_path(&self, id: i64) -> PathBuf {
        self.config.data_dir.join("releases").join(id.to_string())
    }

    /// Releases, newest first (drafts first, if included).
    pub async fn releases(&self, repo_id: i64, drafts: bool, offset: i64, limit: i64) -> Result<Vec<Release>> {
        Ok(sqlx::query_as(concat!(
            release_select!(),
            "WHERE r.repo_id = ?1 AND (?2 OR NOT r.draft)
             ORDER BY r.draft DESC, COALESCE(r.published_at, r.created_at) DESC, r.id DESC LIMIT ?3 OFFSET ?4"
        ))
        .bind(repo_id)
        .bind(drafts)
        .bind(limit)
        .bind(offset)
        .fetch_all(&self.db)
        .await?)
    }

    pub async fn release(&self, repo_id: i64, id: i64) -> Result<Option<Release>> {
        Ok(sqlx::query_as(concat!(release_select!(), "WHERE r.repo_id = ?1 AND r.id = ?2"))
            .bind(repo_id)
            .bind(id)
            .fetch_optional(&self.db)
            .await?)
    }

    pub async fn release_by_tag(&self, repo_id: i64, tag: &str) -> Result<Option<Release>> {
        Ok(sqlx::query_as(concat!(release_select!(), "WHERE r.repo_id = ?1 AND r.tag = ?2"))
            .bind(repo_id)
            .bind(tag)
            .fetch_optional(&self.db)
            .await?)
    }

    /// The newest published release that isn't a pre-release.
    pub async fn latest_release(&self, repo_id: i64) -> Result<Option<Release>> {
        Ok(sqlx::query_as(concat!(
            release_select!(),
            "WHERE r.repo_id = ?1 AND r.draft = 0 AND r.prerelease = 0 ORDER BY COALESCE(r.published_at, r.created_at) DESC, r.id DESC LIMIT 1"
        ))
        .bind(repo_id)
        .fetch_optional(&self.db)
        .await?)
    }

    pub async fn release_count(&self, repo_id: i64) -> Result<i64> {
        let (n,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM releases WHERE repo_id = ?1 AND draft = 0")
            .bind(repo_id)
            .fetch_one(&self.db)
            .await?;
        Ok(n)
    }

    /// Creates a release for `tag`. If the tag doesn't exist it's created
    /// at `target` (a branch or commit) on publishing.
    #[allow(clippy::too_many_arguments)]
    pub async fn create_release(
        &self,
        repo: &Repo,
        author: &User,
        tag: &str,
        target: &str,
        title: &str,
        notes: &str,
        draft: bool,
        prerelease: bool,
    ) -> Result<Release> {
        let tag = tag.trim();
        if !keel_git::valid_ref_name(&format!("refs/tags/{tag}")) || tag.len() > 100 {
            return invalid("Enter a valid tag name, like v1.0.0.");
        }
        Self::validate_release(title, notes)?;
        let target = target.trim();
        let (t, tg) = (tag.to_owned(), target.to_owned());
        let (exists, target_ok) = self
            .git(repo.id, move |g| Ok((g.ref_tip(&format!("refs/tags/{t}")).is_some(), g.resolve_rev(&tg).is_some())))
            .await?;
        if !exists {
            if !target_ok {
                return invalid("The tag doesn't exist yet: choose the branch or commit to create it at.");
            }
            if self.is_mirror(repo.id).await? {
                return invalid("Mirrors can only have releases for tags they already have.");
            }
        }
        let inserted = sqlx::query_as::<_, (i64,)>(
            "INSERT INTO releases (repo_id, tag, target, title, notes, draft, prerelease, author_id, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, 1, ?6, ?7, ?8) RETURNING id",
        )
        .bind(repo.id)
        .bind(tag)
        .bind(if exists { "" } else { target })
        .bind(one_line(title))
        .bind(notes.trim_end())
        .bind(prerelease)
        .bind(author.id)
        .bind(now())
        .fetch_one(&self.db)
        .await;
        let (id,) = match inserted {
            Err(sqlx::Error::Database(e)) if e.is_unique_violation() => {
                return invalid(format!("There already is a release for {tag}."));
            }
            r => r?,
        };
        let release = self.release(repo.id, id).await?.ok_or(Error::NotFound)?;
        if !draft {
            return self.publish_release(repo, &release, author).await;
        }
        Ok(release)
    }

    fn validate_release(title: &str, notes: &str) -> Result<()> {
        if one_line(title).chars().count() > 200 {
            return invalid("Titles are at most 200 characters.");
        }
        if notes.len() > 100_000 {
            return invalid("The notes are too long.");
        }
        Ok(())
    }

    /// Publishes a draft, creating its tag if needed.
    pub async fn publish_release(&self, repo: &Repo, release: &Release, actor: &User) -> Result<Release> {
        if !release.draft {
            return Ok(release.clone());
        }
        let (tag, target) = (release.tag.clone(), release.target.clone());
        let name = format!("refs/tags/{tag}");
        let tip = self.git(repo.id, {
            let name = name.clone();
            move |g| Ok(g.ref_tip(&name))
        })
        .await?;
        if tip.is_none() {
            let commit = self.git(repo.id, move |g| Ok(g.resolve_rev(&target))).await?;
            let Some(commit) = commit else {
                return invalid(format!("{} no longer exists; edit the release to choose where to tag.", release.target));
            };
            let created = RefChange { name: name.clone(), old: None, new: Some(commit) };
            self.git(repo.id, move |g| g.update_ref(&name, Some(commit), None)).await?;
            self.after_push(repo.id, Some(actor.id), vec![created]).await?;
        }
        sqlx::query("UPDATE releases SET draft = 0, target = '', published_at = ?2 WHERE id = ?1")
            .bind(release.id)
            .bind(now())
            .execute(&self.db)
            .await?;
        let published = self.release(repo.id, release.id).await?.ok_or(Error::NotFound)?;
        self.record(Activity::Release { release: published.clone(), actor: actor.id, action: ReleaseAction::Published }).await;
        Ok(published)
    }

    /// Changes a release's title, notes and pre-release flag, those that are
    /// given; `seen` is as for [`edit_issue`](Self::edit_issue).
    pub async fn edit_release(
        &self,
        release: &Release,
        actor: &User,
        title: Option<&str>,
        notes: Option<&str>,
        prerelease: Option<bool>,
        seen: Option<&str>,
    ) -> Result<Release> {
        let mut tx = self.write_tx().await?;
        let now: Release = sqlx::query_as(concat!(release_select!(), "WHERE r.id = ?1"))
            .bind(release.id)
            .fetch_optional(&mut *tx)
            .await?
            .ok_or(Error::NotFound)?;
        // What isn't different isn't touched: of very long notes, only the
        // beginning is shown.
        let title = title.map(one_line).filter(|title| *title != now.title);
        let notes = notes.map(str::trim_end).filter(|notes| !same_text(&now.notes, notes));
        let prerelease = prerelease.filter(|is| *is != now.prerelease);
        if title.is_none() && notes.is_none() && prerelease.is_none() {
            return Ok(now);
        }
        unchanged(seen, &now.digest())?;
        Self::validate_release(title.as_deref().unwrap_or_default(), notes.unwrap_or_default())?;
        sqlx::query("UPDATE releases SET title = COALESCE(?2, title), notes = COALESCE(?3, notes), prerelease = COALESCE(?4, prerelease) WHERE id = ?1")
            .bind(release.id)
            .bind(title)
            .bind(notes)
            .bind(prerelease)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        let edited = self.release(release.repo_id, release.id).await?.ok_or(Error::NotFound)?;
        if !edited.draft {
            self.record(Activity::Release { release: edited.clone(), actor: actor.id, action: ReleaseAction::Edited }).await;
        }
        Ok(edited)
    }

    /// Deletes a release and its files (the tag stays).
    pub async fn delete_release(&self, release: &Release, actor: &User) -> Result<()> {
        if !release.draft {
            self.record(Activity::Release { release: release.clone(), actor: actor.id, action: ReleaseAction::Deleted }).await;
        }
        let mut tx = self.write_tx().await?;
        let files: Vec<(i64,)> = sqlx::query_as("SELECT id FROM release_assets WHERE release_id = ?1")
            .bind(release.id)
            .fetch_all(&mut *tx)
            .await?;
        sqlx::query("DELETE FROM releases WHERE id = ?1").bind(release.id).execute(&mut *tx).await?;
        tx.commit().await?;
        self.remove_release_files(files.into_iter().map(|(id,)| id)).await;
        Ok(())
    }

    // -- Files ----------------------------------------------------------------

    pub async fn release_assets(&self, release_id: i64) -> Result<Vec<ReleaseAsset>> {
        Ok(sqlx::query_as(
            "SELECT id, release_id, name, size, content_type, downloads, created_at
             FROM release_assets WHERE release_id = ?1 ORDER BY name",
        )
        .bind(release_id)
        .fetch_all(&self.db)
        .await?)
    }

    pub async fn release_asset(&self, release_id: i64, name: &str) -> Result<Option<ReleaseAsset>> {
        Ok(sqlx::query_as(
            "SELECT id, release_id, name, size, content_type, downloads, created_at
             FROM release_assets WHERE release_id = ?1 AND name = ?2",
        )
        .bind(release_id)
        .bind(name)
        .fetch_optional(&self.db)
        .await?)
    }

    /// Attaches the file at `tmp` (moved into the store) as `name`. `room`
    /// was reserved for it (its [`file_bytes`]).
    #[allow(clippy::too_many_arguments)]
    pub async fn add_release_asset(
        &self,
        release: &Release,
        uploader: &User,
        name: &str,
        content_type: &str,
        tmp: &Path,
        size: u64,
        room: Reservation,
    ) -> Result<ReleaseAsset> {
        let name = name.trim();
        validate_asset_name(name)?;
        let content_type = if content_type.is_empty() || content_type.len() > 100 || content_type.contains(['\r', '\n']) {
            "application/octet-stream"
        } else {
            content_type
        };
        let room = self.for_owner_now(release.repo_id, room, file_bytes(size)).await?;
        // Counted in the transaction that adds it, so that concurrent
        // uploads can't go past the limit together.
        let mut tx = self.write_tx().await?;
        // Not deleted while the file was being sent?
        let (exists, count): (bool, i64) = sqlx::query_as(
            "SELECT EXISTS (SELECT 1 FROM releases WHERE id = ?1), (SELECT COUNT(*) FROM release_assets WHERE release_id = ?1)",
        )
        .bind(release.id)
        .fetch_one(&mut *tx)
        .await?;
        if !exists {
            return Err(Error::NotFound);
        }
        if count >= MAX_ASSETS {
            return invalid(format!("A release can have at most {MAX_ASSETS} files."));
        }
        let inserted = sqlx::query_as::<_, (i64,)>(
            "INSERT INTO release_assets (release_id, name, size, content_type, uploader_id, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6) RETURNING id",
        )
        .bind(release.id)
        .bind(name)
        .bind(size as i64)
        .bind(content_type)
        .bind(uploader.id)
        .bind(now())
        .fetch_one(&mut *tx)
        .await;
        let (id,) = match inserted {
            Err(sqlx::Error::Database(e)) if e.is_unique_violation() => {
                return invalid(format!("This release already has a file named {name}."));
            }
            r => r?,
        };
        // Moved in before the row is there for others, so that there's never
        // one without its file.
        let path = self.release_asset_path(id);
        tokio::fs::create_dir_all(path.parent().expect("has a parent")).await.map_err(anyhow::Error::from)?;
        if tokio::fs::try_exists(&path).await.map_err(anyhow::Error::from)? {
            crate::keep_unknown(&path)?;
        }
        tokio::fs::rename(tmp, &path).await.map_err(anyhow::Error::from)?;
        if let Err(e) = tx.commit().await {
            let _ = tokio::fs::rename(&path, tmp).await;
            return Err(e.into());
        }
        room.stored();
        self.release_asset(release.id, name).await?.ok_or(Error::NotFound)
    }

    /// The release a file belongs to.
    pub async fn release_of_asset(&self, asset_id: i64) -> Result<Option<i64>> {
        let row: Option<(i64,)> = sqlx::query_as("SELECT release_id FROM release_assets WHERE id = ?1")
            .bind(asset_id)
            .fetch_optional(&self.db)
            .await?;
        Ok(row.map(|(r,)| r))
    }

    pub async fn delete_release_asset(&self, release: &Release, asset_id: i64) -> Result<()> {
        let deleted = sqlx::query("DELETE FROM release_assets WHERE release_id = ?1 AND id = ?2")
            .bind(release.id)
            .bind(asset_id)
            .execute(&self.db)
            .await?;
        // Only the file of this release's own asset.
        if deleted.rows_affected() != 1 {
            return Err(Error::NotFound);
        }
        self.remove_release_files([asset_id]).await;
        Ok(())
    }

    /// Removes the files of deleted release assets.
    pub(crate) async fn remove_release_files(&self, ids: impl IntoIterator<Item = i64>) {
        for id in ids {
            if let Err(e) = tokio::fs::remove_file(self.release_asset_path(id)).await
                && e.kind() != std::io::ErrorKind::NotFound
            {
                tracing::warn!(asset = id, "removing the file of a deleted release asset: {e}");
            }
        }
    }

    pub async fn count_download(&self, asset_id: i64) -> Result<()> {
        sqlx::query("UPDATE release_assets SET downloads = downloads + 1 WHERE id = ?1")
            .bind(asset_id)
            .execute(&self.db)
            .await?;
        Ok(())
    }

    /// Removes the files of release assets that are gone and weren't removed
    /// with them (keel stopped at that moment, say), and uploads that were
    /// abandoned. Returns how many there were.
    pub async fn prune_release_assets(&self) -> Result<usize> {
        let dir = self.config.data_dir.join("releases");
        let listed = tokio::task::spawn_blocking(move || -> std::io::Result<(Vec<i64>, usize)> {
            let (mut ids, mut removed) = (Vec::new(), 0);
            let entries = match std::fs::read_dir(&dir) {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok((ids, removed)),
                entries => entries?,
            };
            for entry in entries {
                let entry = entry?;
                if let Ok(id) = entry.file_name().to_string_lossy().parse() {
                    ids.push(id);
                    continue;
                }
                // Uploads in progress have other names and are recent.
                let age = entry.metadata().and_then(|m| m.modified()).ok().and_then(|t| t.elapsed().ok());
                if age.is_some_and(|age| age.as_secs() > 86_400) && std::fs::remove_file(entry.path()).is_ok() {
                    removed += 1;
                }
            }
            Ok((ids, removed))
        });
        let (files, removed) = listed.await.map_err(anyhow::Error::from)?.map_err(anyhow::Error::from)?;
        let found = self.ids_without_rows(crate::ids_without_rows_sql!("release_assets"), &files).await?;
        if !found.unknown.is_empty() {
            let releases = self.config.data_dir.join("releases");
            tracing::warn!("{}", crate::newer_than_database("release files", &found.unknown, &releases));
        }
        let removed = removed + found.deleted.len();
        self.remove_release_files(found.deleted).await;
        Ok(removed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    /// Adds the `size` bytes at `tmp`, with room for them.
    async fn add(core: &Core, release: &Release, by: &User, name: &str, tmp: &Path, size: u64) -> Result<ReleaseAsset> {
        let room = core.reserve_storage(by.id, file_bytes(size)).await?;
        core.add_release_asset(release, by, name, "application/gzip", tmp, size, room).await
    }

    #[tokio::test]
    async fn releases_and_files() {
        let (core, dir) = Core::for_tests().await;
        let ada = core.register("ada", "ada@example.com", "password1").await.unwrap();
        let repo = core.create_repo(&ada, "engine", "", false).await.unwrap();
        let work = tempfile::tempdir().unwrap();
        let git = |args: &[&str]| {
            let out = Command::new("git").args(args).current_dir(work.path()).env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_AUTHOR_NAME", "Ada").env("GIT_AUTHOR_EMAIL", "a@x").env("GIT_COMMITTER_NAME", "Ada")
                .env("GIT_COMMITTER_EMAIL", "a@x").output().unwrap();
            assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        };
        git(&["init", "-q", "-b", "main"]);
        std::fs::write(work.path().join("a"), "1").unwrap();
        git(&["add", "-A"]);
        git(&["commit", "-qm", "first"]);
        git(&["tag", "v0.9"]);
        git(&["push", "-q", core.repo_path(&repo).to_str().unwrap(), "main", "v0.9"]);

        assert!(core.create_release(&repo, &ada, "bad tag", "main", "", "", false, false).await.is_err());
        assert!(core.create_release(&repo, &ada, "v1.0", "nope", "", "", false, false).await.is_err(), "no target");
        let old = core.create_release(&repo, &ada, "v0.9", "", "", "Old notes", false, false).await.unwrap();
        assert!(!old.draft && old.published_at.is_some());
        assert_eq!(old.name(), "v0.9");

        // A draft for a new tag: the tag appears on publishing.
        let draft = core.create_release(&repo, &ada, "v1.0", "main", "One", "Notes", true, false).await.unwrap();
        assert!(draft.draft);
        assert!(core.git(repo.id, |g| Ok(g.ref_tip("refs/tags/v1.0"))).await.unwrap().is_none());
        assert_eq!(core.releases(repo.id, false, 0, 10).await.unwrap().len(), 1, "drafts hidden");
        assert_eq!(core.releases(repo.id, true, 0, 10).await.unwrap()[0].tag, "v1.0", "drafts first");
        assert!(core.create_release(&repo, &ada, "v1.0", "main", "", "", true, false).await.is_err(), "one per tag");
        let one = core.publish_release(&repo, &draft, &ada).await.unwrap();
        assert!(core.git(repo.id, |g| Ok(g.ref_tip("refs/tags/v1.0"))).await.unwrap().is_some());
        assert_eq!(core.latest_release(repo.id).await.unwrap().unwrap().tag, "v1.0");
        let edited = core.edit_release(&one, &ada, Some("One!"), Some("Better"), Some(true), None).await.unwrap();
        assert!(edited.prerelease);
        assert_eq!(core.latest_release(repo.id).await.unwrap().unwrap().tag, "v0.9", "pre-releases aren't latest");
        assert_eq!(core.release_count(repo.id).await.unwrap(), 2);

        // Files.
        let tmp = dir.path().join("upload");
        std::fs::write(&tmp, "binary").unwrap();
        let asset = add(&core, &one, &ada, "engine.tar.gz", &tmp, 6).await.unwrap();
        assert_eq!(std::fs::read(core.release_asset_path(asset.id)).unwrap(), b"binary");
        std::fs::write(&tmp, "again").unwrap();
        assert!(add(&core, &one, &ada, "engine.tar.gz", &tmp, 5).await.is_err(), "same name");
        assert!(add(&core, &one, &ada, "../x", &tmp, 5).await.is_err());
        core.count_download(asset.id).await.unwrap();
        assert_eq!(core.release_assets(one.id).await.unwrap()[0].downloads, 1);

        // Deleting a release deletes its files; deleting a repository
        // leaves files for pruning.
        core.delete_release(&one, &ada).await.unwrap();
        assert!(!core.release_asset_path(asset.id).exists());
        let tmp2 = dir.path().join("upload2");
        std::fs::write(&tmp2, "x").unwrap();
        let a2 = add(&core, &old, &ada, "x.bin", &tmp2, 1).await.unwrap();
        core.delete_repo(&repo).await.unwrap();
        // They're removed in the background; pruning finds what wasn't.
        core.prune_release_assets().await.unwrap();
        assert!(!core.release_asset_path(a2.id).exists());
        std::fs::write(&tmp2, "x").unwrap();
        assert!(matches!(add(&core, &old, &ada, "y.bin", &tmp2, 1).await, Err(Error::NotFound)), "the release is gone");
        assert!(tmp2.exists());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn uploads_and_pruning_at_once() {
        let (core, dir) = Core::for_tests().await;
        let ada = core.register("ada", "ada@example.com", "password1").await.unwrap();
        let repo = core.create_repo(&ada, "engine", "", false).await.unwrap();
        let release = async |tag: &str| {
            let sql = "INSERT INTO releases (repo_id, tag, created_at) VALUES (?1, ?2, 0) RETURNING id";
            let (id,): (i64,) = sqlx::query_as(sql).bind(repo.id).bind(tag).fetch_one(&core.db).await.unwrap();
            core.release(repo.id, id).await.unwrap().unwrap()
        };
        let [kept, gone] = [release("v1").await, release("v2").await];
        let done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let pruning = tokio::spawn({
            let (core, done) = (core.clone(), done.clone());
            async move {
                while !done.load(std::sync::atomic::Ordering::Relaxed) {
                    core.prune_release_assets().await.unwrap();
                }
            }
        });
        // Files are added to one release while the other's are deleted again.
        let mut deleted = 0;
        for i in 0..60 {
            for release in [&kept, &gone] {
                let tmp = dir.path().join(format!("upload-{i}"));
                std::fs::write(&tmp, format!("{} {i}", release.tag)).unwrap();
                let asset = add(&core, release, &ada, &format!("f{i}"), &tmp, 1).await.unwrap();
                if release.id == gone.id {
                    core.delete_release_asset(release, asset.id).await.unwrap();
                    deleted = asset.id;
                }
            }
        }
        done.store(true, std::sync::atomic::Ordering::Relaxed);
        pruning.await.unwrap();
        let assets = core.release_assets(kept.id).await.unwrap();
        assert_eq!(assets.len(), 60);
        for asset in assets {
            let content = std::fs::read_to_string(core.release_asset_path(asset.id)).unwrap();
            assert_eq!(content, format!("v1 {}", asset.name.trim_start_matches('f')));
        }
        assert_eq!(std::fs::read_dir(core.config.data_dir.join("releases")).unwrap().count(), 60);
        // One whose row was deleted when keel stopped goes then; not an
        // upload, which may be under way.
        let left = core.release_asset_path(deleted);
        std::fs::write(&left, "x").unwrap();
        std::fs::write(left.with_file_name("upload-1"), "x").unwrap();
        assert_eq!(core.prune_release_assets().await.unwrap(), 1);
        assert!(!left.exists() && left.with_file_name("upload-1").exists());
    }

    #[tokio::test]
    async fn only_deletes_own_files() {
        let (core, dir) = Core::for_tests().await;
        let ada = core.register("ada", "ada@example.com", "password1").await.unwrap();
        let bob = core.register("bob", "bob@example.com", "password1").await.unwrap();
        let work = tempfile::tempdir().unwrap();
        let git = |args: &[&str]| {
            let out = Command::new("git").args(args).current_dir(work.path()).env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_AUTHOR_NAME", "Ada").env("GIT_AUTHOR_EMAIL", "a@x").env("GIT_COMMITTER_NAME", "Ada")
                .env("GIT_COMMITTER_EMAIL", "a@x").output().unwrap();
            assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        };
        git(&["init", "-q", "-b", "main"]);
        git(&["commit", "-q", "--allow-empty", "-m", "first"]);
        let mut assets = Vec::new();
        for (user, name) in [(&ada, "a"), (&bob, "b")] {
            let repo = core.create_repo(user, name, "", false).await.unwrap();
            git(&["push", "-q", core.repo_path(&repo).to_str().unwrap(), "main"]);
            let release = core.create_release(&repo, user, "v1", "main", "", "", true, false).await.unwrap();
            let tmp = dir.path().join(name);
            std::fs::write(&tmp, name).unwrap();
            let asset = add(&core, &release, user, "x.bin", &tmp, 1).await.unwrap();
            assets.push((release, asset));
        }
        let [(a_release, a_asset), (_, b_asset)] = &assets[..] else { unreachable!() };
        let err = core.delete_release_asset(a_release, b_asset.id).await.unwrap_err();
        assert!(matches!(err, Error::NotFound), "{err}");
        assert_eq!(std::fs::read(core.release_asset_path(b_asset.id)).unwrap(), b"b");
        core.delete_release_asset(a_release, a_asset.id).await.unwrap();
        assert!(!core.release_asset_path(a_asset.id).exists());
    }
}
