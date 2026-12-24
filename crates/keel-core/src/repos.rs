use std::path::PathBuf;

use keel_git::Repacked;

use crate::labels::insert_default_labels;
use crate::{Core, Error, Result, User, invalid, now, validate_repo_name};

#[derive(Clone, Debug, sqlx::FromRow)]
pub struct Repo {
    pub id: i64,
    pub owner_id: i64,
    /// The owner's username.
    pub owner: String,
    pub name: String,
    pub description: String,
    pub is_private: bool,
    pub created_at: i64,
    pub updated_at: i64,
    /// The repository this one was forked from, if it still exists.
    pub forked_from: Option<i64>,
    /// Topics, separated by spaces; see [`topics`](Self::topics).
    pub topic_names: String,
    pub stars: i64,
    /// Can be used to start new repositories.
    pub is_template: bool,
    /// The template this one was generated from, if it still exists.
    pub template_id: Option<i64>,
    /// When it was archived (made read-only), if it is.
    pub archived_at: Option<i64>,
}

impl Repo {
    pub fn is_archived(&self) -> bool {
        self.archived_at.is_some()
    }

    pub fn topics(&self) -> impl Iterator<Item = &str> {
        self.topic_names.split_whitespace()
    }
}

// A macro rather than a const so queries stay `&'static str` via `concat!`.
macro_rules! repo_select {
    () => {
        "SELECT r.id, r.owner_id, u.username AS owner, r.name, r.description,
            r.is_private, r.created_at, r.updated_at, r.forked_from,
            COALESCE((SELECT group_concat(t.topic, ' ' ORDER BY t.topic) FROM repo_topics t WHERE t.repo_id = r.id), '')
              AS topic_names,
            r.star_count AS stars, r.is_template, r.template_id, r.archived_at
         FROM repositories r JOIN users u ON u.id = r.owner_id "
    };
}

/// SQL condition: repository `r` is visible to the user with id `?2`
/// (`-1` for anonymous), who is a site admin if `?3`.
macro_rules! visible_to {
    () => {
        "(r.is_private = 0 OR ?3 OR r.owner_id = ?2
          OR EXISTS (SELECT 1 FROM collaborators c WHERE c.repo_id = r.id AND c.user_id = ?2)
          OR EXISTS (SELECT 1 FROM org_members m WHERE m.org_id = r.owner_id AND m.user_id = ?2))"
    };
}

mod issue_search;
mod pins;
mod stars;
mod templates;
mod topics;
pub use issue_search::{IssueHit, IssueQuery, IssueSort, StateFilter};
pub use pins::MAX_PINS;
pub use stars::Stargazer;
pub use topics::{ExploreQuery, ExploreSort, MAX_TOPICS, parse_topics};

#[derive(Clone, Copy, Debug, sqlx::FromRow)]
pub struct RepoHeaderStats {
    pub open_issues: i64,
    pub open_pulls: i64,
    pub open_projects: i64,
    pub closed_projects: i64,
    pub releases: i64,
    pub fork_count: i64,
    pub watchers: i64,
    pub watching: bool,
    pub starred: bool,
    /// The viewer is one of its collaborators.
    pub collaborates: bool,
}

impl Core {
    pub fn repo_path(&self, repo: &Repo) -> PathBuf {
        self.config.repo_path(repo.id)
    }

    pub async fn repo_header_stats(&self, repo_id: i64, viewer_id: Option<i64>) -> Result<RepoHeaderStats> {
        Ok(sqlx::query_as(
            "SELECT
                (SELECT COUNT(*) FROM issues WHERE repo_id = ?1 AND is_pull = 0 AND state = 'open') AS open_issues,
                (SELECT COUNT(*) FROM issues WHERE repo_id = ?1 AND is_pull = 1 AND state = 'open') AS open_pulls,
                (SELECT COUNT(*) FROM projects WHERE repo_id = ?1 AND closed_at IS NULL) AS open_projects,
                (SELECT COUNT(*) FROM projects WHERE repo_id = ?1 AND closed_at IS NOT NULL) AS closed_projects,
                (SELECT COUNT(*) FROM releases WHERE repo_id = ?1 AND draft = 0) AS releases,
                (SELECT COUNT(*) FROM repositories WHERE forked_from = ?1) AS fork_count,
                (SELECT COUNT(*) FROM watches WHERE repo_id = ?1) AS watchers,
                EXISTS (SELECT 1 FROM watches WHERE user_id = COALESCE(?2, -1) AND repo_id = ?1) AS watching,
                EXISTS (SELECT 1 FROM stars WHERE user_id = COALESCE(?2, -1) AND repo_id = ?1) AS starred,
                EXISTS (SELECT 1 FROM collaborators WHERE user_id = COALESCE(?2, -1) AND repo_id = ?1) AS collaborates",
        )
        .bind(repo_id)
        .bind(viewer_id)
        .fetch_one(&self.db)
        .await?)
    }

    pub async fn create_repo(
        &self,
        owner: &User,
        name: &str,
        description: &str,
        is_private: bool,
    ) -> Result<Repo> {
        self.insert_repo(owner, name, description, is_private, None).await
    }

    /// Forks `source` into `owner`'s account as `name`. Forks of private
    /// repositories are private.
    pub async fn fork_repo(&self, source: &Repo, owner: &User, name: &str) -> Result<Repo> {
        if owner.id == source.owner_id {
            return invalid("A repository can't be forked into the account that owns it.");
        }
        self.check_storage(owner.id, self.repo_storage(source.id).await?).await?;
        self.insert_repo(owner, name, &source.description, source.is_private, Some(source)).await
    }

    /// Makes a repository, empty or a fork of `fork_of`, in a task of its
    /// own: copying a large repository takes a while, and a caller that
    /// stops waiting (a request whose client went away) mustn't leave it
    /// half made. It's made completely, or nothing of it is left.
    async fn insert_repo(
        &self,
        owner: &User,
        name: &str,
        description: &str,
        is_private: bool,
        fork_of: Option<&Repo>,
    ) -> Result<Repo> {
        let name = name.trim();
        validate_repo_name(name)?;
        let description = description.trim();
        if description.chars().count() > 500 {
            return invalid("Descriptions can be at most 500 characters.");
        }
        // The row is added only once the repository is complete; until then
        // the reservation holds the name and a place under the limit, so
        // that a second request for either is refused before it copies.
        let Some(reservation) = Reservation::new(&self.creating, owner.id, name) else {
            return invalid(format!("{} already has a repository named “{name}”.", owner.username));
        };
        // Counted before the rows: one finished meanwhile is counted at
        // least once.
        let others = self.creating.count(owner.id) - 1;
        self.check_repo_limit_with(&self.db, owner, others).await?;
        let core = self.clone();
        let (owner, name, description) = (owner.clone(), name.to_owned(), description.to_owned());
        let fork_of = fork_of.cloned();
        tokio::spawn(async move {
            let _reservation = reservation;
            core.make_repo(&owner, &name, &description, is_private, fork_of.as_ref()).await
        })
        .await
        .map_err(anyhow::Error::from)?
    }

    /// The work of [`insert_repo`](Self::insert_repo). The repository is
    /// made on disk under a temporary name, outside the SQLite write lock,
    /// and moved into place by the transaction that adds its row: nobody (a
    /// backup, say) finds the row without the whole repository, and a
    /// failure leaves neither.
    async fn make_repo(
        &self,
        owner: &User,
        name: &str,
        description: &str,
        is_private: bool,
        fork_of: Option<&Repo>,
    ) -> Result<Repo> {
        let taken = || invalid(format!("{} already has a repository named “{name}”.", owner.username));
        // Adding the row checks again, but this saves copying a repository for
        // nothing.
        let (exists,): (bool,) =
            sqlx::query_as("SELECT EXISTS (SELECT 1 FROM repositories WHERE owner_id = ?1 AND name = ?2)")
                .bind(owner.id)
                .bind(name)
                .fetch_one(&self.db)
                .await?;
        if exists {
            return taken();
        }
        // Forks can read the large files their history points to, but not
        // others their parent has (for history only the parent has, say).
        // Most parents have none, and then the history isn't read.
        let parent_has_lfs = match fork_of {
            Some(parent) => {
                let (any,): (bool,) = sqlx::query_as("SELECT EXISTS (SELECT 1 FROM lfs_objects WHERE repo_id = ?1)")
                    .bind(parent.id)
                    .fetch_one(&self.db)
                    .await?;
                any
            }
            None => false,
        };
        let staging = Staging::new(&self.config).map_err(anyhow::Error::from)?;
        let staged = staging.0.join("repo.git");
        let (source, target) = (fork_of.map(|r| self.repo_path(r)), staged.clone());
        // The blocking task owns the staging directory until it's done, so
        // that if this task is dropped (at shutdown), the directory is
        // removed after git stops writing to it, not before.
        let (staging, made) = tokio::task::spawn_blocking(move || {
            let made = (|| -> Result<Vec<String>> {
                let Some(source) = source else {
                    keel_git::create_bare(&target, "main")?;
                    return Ok(Vec::new());
                };
                keel_git::fork(&source, &target)?;
                if !parent_has_lfs {
                    return Ok(Vec::new());
                }
                let pointers = keel_git::GitRepo::open(&target)?.lfs_pointers_in_objects()?;
                Ok(pointers.into_iter().map(|(oid, _)| oid).collect())
            })();
            (staging, made)
        })
        .await
        .map_err(anyhow::Error::from)?;
        let lfs_oids = made?;

        let mut tx = self.write_tx().await?;
        // Others may have been made while this one was.
        self.check_repo_limit_in(&mut *tx, owner).await?;
        if let Some(parent) = fork_of {
            let (still,): (bool,) = sqlx::query_as("SELECT EXISTS (SELECT 1 FROM repositories WHERE id = ?1)")
                .bind(parent.id)
                .fetch_one(&mut *tx)
                .await?;
            if !still {
                return invalid(format!("{}/{} was deleted while it was being forked.", parent.owner, parent.name));
            }
        }
        let now = now();
        let inserted = sqlx::query_as::<_, (i64,)>(
            "INSERT INTO repositories (owner_id, name, description, is_private, created_at, updated_at, forked_from)
             VALUES (?1, ?2, ?3, ?4, ?5, ?5, ?6) RETURNING id",
        )
        .bind(owner.id)
        .bind(name)
        .bind(description)
        .bind(is_private)
        .bind(now)
        .bind(fork_of.map(|r| r.id))
        .fetch_one(&mut *tx)
        .await;
        let (id,) = match inserted {
            Err(sqlx::Error::Database(e)) if e.is_unique_violation() => return taken(),
            r => r?,
        };
        // The name may have redirected to a renamed repository; not any more.
        sqlx::query("DELETE FROM repo_redirects WHERE owner_id = ?1 AND name = ?2")
            .bind(owner.id)
            .bind(name)
            .execute(&mut *tx)
            .await?;
        insert_default_labels(&mut tx, id).await?;
        if let Some(parent) = fork_of
            && !lfs_oids.is_empty()
        {
            let json = serde_json::to_string(&lfs_oids).map_err(anyhow::Error::from)?;
            sqlx::query(
                "INSERT OR IGNORE INTO lfs_objects (repo_id, oid, size, created_at)
                 SELECT ?1, oid, size, ?3 FROM lfs_objects
                 WHERE repo_id = ?2 AND oid IN (SELECT value FROM json_each(?4))",
            )
            .bind(id)
            .bind(parent.id)
            .bind(now)
            .bind(json)
            .execute(&mut *tx)
            .await?;
        }
        // People watch their own repositories.
        if !owner.is_org() {
            sqlx::query("INSERT INTO watches (user_id, repo_id, created_at) VALUES (?1, ?2, ?3)")
                .bind(owner.id)
                .bind(id)
                .bind(now)
                .execute(&mut *tx)
                .await?;
        }
        let path = self.config.repo_path(id);
        // No repository has the id, but something can be at its paths: a
        // crash after the rename below, before the commit, leaves the files
        // and gives the id out again, and so did deleting a repository before
        // migration 0031. It's moved out of the way, not left to stop every
        // repository after this one.
        if let Some(leftovers) = self.move_away(id).map_err(anyhow::Error::from)? {
            tracing::warn!(repo = id, "moved what was left at {} out of the way, to be removed", path.display());
            leftovers.remove_later(id);
        }
        std::fs::rename(&staged, &path).map_err(anyhow::Error::from)?;
        if let Err(e) = tx.commit().await {
            // Back into the staging directory, which goes with it.
            if std::fs::rename(&path, &staged).is_err() {
                let _ = std::fs::remove_dir_all(&path);
            }
            return Err(e.into());
        }
        drop(staging);
        if fork_of.is_some() {
            // Index, warm caches and write the commit-graph like after a push.
            self.after_push(id, None, Vec::new()).await?;
        }
        Ok(Repo {
            id,
            owner_id: owner.id,
            owner: owner.username.clone(),
            name: name.to_owned(),
            description: description.to_owned(),
            is_private,
            created_at: now,
            updated_at: now,
            forked_from: fork_of.map(|r| r.id),
            topic_names: String::new(),
            stars: 0,
            is_template: false,
            template_id: None,
            archived_at: None,
        })
    }

    /// Forks of `repo` visible to `viewer`, most recently pushed first.
    pub async fn forks_of(&self, repo_id: i64, viewer: Option<&User>) -> Result<Vec<Repo>> {
        Ok(sqlx::query_as(concat!(
            repo_select!(),
            "WHERE r.forked_from = ?1 AND ",
            visible_to!(),
            " ORDER BY r.updated_at DESC"
        ))
        .bind(repo_id)
        .bind(viewer.map_or(-1, |u| u.id))
        .bind(viewer.is_some_and(|u| u.is_admin))
        .fetch_all(&self.db)
        .await?)
    }

    pub async fn fork_count(&self, repo_id: i64) -> Result<i64> {
        let (n,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM repositories WHERE forked_from = ?1")
            .bind(repo_id)
            .fetch_one(&self.db)
            .await?;
        Ok(n)
    }

    /// Looks up `owner/name` (case-insensitively).
    pub async fn repo(&self, owner: &str, name: &str) -> Result<Option<Repo>> {
        Ok(sqlx::query_as(concat!(
            repo_select!(),
            "WHERE u.username = ?1 AND r.name = ?2"
        ))
        .bind(owner)
        .bind(name)
        .fetch_optional(&self.db)
        .await?)
    }

    pub async fn repo_by_id(&self, id: i64) -> Result<Option<Repo>> {
        Ok(sqlx::query_as(concat!(repo_select!(), "WHERE r.id = ?1"))
            .bind(id)
            .fetch_optional(&self.db)
            .await?)
    }

    /// An owner's repositories visible to `viewer`, most recently pushed first.
    pub async fn repos_of(&self, owner_id: i64, viewer: Option<&User>) -> Result<Vec<Repo>> {
        Ok(sqlx::query_as(concat!(
            repo_select!(),
            "WHERE r.owner_id = ?1 AND ",
            visible_to!(),
            " ORDER BY r.updated_at DESC"
        ))
        .bind(owner_id)
        .bind(viewer.map_or(-1, |u| u.id))
        .bind(viewer.is_some_and(|u| u.is_admin))
        .fetch_all(&self.db)
        .await?)
    }

    /// Repositories `user` can push to: their own, their organizations' and
    /// those they collaborate on with write access. Most recent first, and
    /// at most `limit`.
    pub async fn repos_for(&self, user: &User, limit: i64) -> Result<Vec<Repo>> {
        Ok(sqlx::query_as(concat!(
            repo_select!(),
            "WHERE r.owner_id = ?1
               OR EXISTS (SELECT 1 FROM org_members m WHERE m.org_id = r.owner_id AND m.user_id = ?1)
               OR EXISTS (SELECT 1 FROM collaborators c WHERE c.repo_id = r.id AND c.user_id = ?1
                          AND c.role != 'read')
             ORDER BY r.updated_at DESC LIMIT ?2"
        ))
        .bind(user.id)
        .bind(limit)
        .fetch_all(&self.db)
        .await?)
    }

    pub async fn all_repo_ids(&self) -> Result<Vec<i64>> {
        let rows: Vec<(i64,)> = sqlx::query_as("SELECT id FROM repositories ORDER BY updated_at DESC")
            .fetch_all(&self.db)
            .await?;
        Ok(rows.into_iter().map(|(id,)| id).collect())
    }

    /// All repositories `viewer` can read.
    pub async fn visible_repos(&self, viewer: Option<&User>) -> Result<Vec<Repo>> {
        Ok(sqlx::query_as(concat!(repo_select!(), "WHERE ?1 = ?1 AND ", visible_to!()))
            .bind(0)
            .bind(viewer.map_or(-1, |u| u.id))
            .bind(viewer.is_some_and(|u| u.is_admin))
            .fetch_all(&self.db)
            .await?)
    }

    pub async fn recent_public_repos(&self, limit: i64) -> Result<Vec<Repo>> {
        Ok(sqlx::query_as(concat!(
            repo_select!(),
            "WHERE r.is_private = 0 ORDER BY r.updated_at DESC LIMIT ?1"
        ))
        .bind(limit)
        .fetch_all(&self.db)
        .await?)
    }

    pub async fn update_repo(&self, repo_id: i64, description: &str, is_private: bool) -> Result<()> {
        let description = description.trim();
        if description.chars().count() > 500 {
            return invalid("Descriptions can be at most 500 characters.");
        }
        // Read in the transaction that writes, so that only the change that
        // makes it private revokes mail.
        let mut tx = self.write_tx().await?;
        let row: Option<(bool, bool)> = sqlx::query_as(
            "SELECT r.is_private, COALESCE((SELECT p.is_private FROM repositories p WHERE p.id = r.forked_from), 0)
             FROM repositories r WHERE r.id = ?1",
        )
        .bind(repo_id)
        .fetch_optional(&mut *tx)
        .await?;
        let Some((was_private, parent_private)) = row else {
            return Err(Error::NotFound);
        };
        if parent_private && !is_private {
            return invalid("Forks of private repositories stay private.");
        }
        sqlx::query("UPDATE repositories SET description = ?2, is_private = ?3 WHERE id = ?1")
            .bind(repo_id)
            .bind(description)
            .bind(is_private)
            .execute(&mut *tx)
            .await?;
        // Saving the settings of a private repository shuts nobody out;
        // making it private shuts out those who could only read it while it
        // was public.
        if is_private && !was_private {
            self.revoke_mail_for_lost_access(&mut *tx, None, Some(repo_id)).await?;
        }
        tx.commit().await?;
        if is_private != was_private {
            // Whose unread counts include its notifications changed.
            self.unread_cache.invalidate_all();
        }
        Ok(())
    }

    /// The repository's branches and tags, to compare them later.
    pub async fn ref_snapshot(&self, repo_id: i64) -> Result<keel_git::Refs> {
        self.git(repo_id, |g| g.refs_snapshot()).await
    }

    /// Handles that a push by `pusher`, or keel itself (a merge, say, or a
    /// mirror's sync), made `changes`: records it, then in the background
    /// runs repository maintenance, updates pull requests, sends `push`
    /// webhooks and notifies subscribers. Without `changes` (branches and
    /// tags), all but the webhooks and the activity feed.
    pub async fn after_push(&self, repo_id: i64, pusher: Option<i64>, changes: Vec<keel_git::RefChange>) -> Result<()> {
        let updated = sqlx::query("UPDATE repositories SET updated_at = ?2 WHERE id = ?1")
            .bind(repo_id)
            .bind(now())
            .execute(&self.db)
            .await?;
        if updated.rows_affected() == 0 {
            // Deleted while it was pushed to.
            self.remove_files_if_gone(repo_id).await;
            return Ok(());
        }
        self.push_mirrors_pending(repo_id).await?;
        let path = self.config.repo_path(repo_id);
        let core = self.clone();
        tokio::spawn(async move {
            let maintained = path.clone();
            let maintenance = tokio::task::spawn_blocking(move || keel_git::run_maintenance(&maintained)).await;
            if let Ok(Err(e)) = maintenance {
                tracing::warn!(repo = repo_id, "maintenance failed: {e}");
            }
            if let Err(e) = core.measure_repo(repo_id).await {
                tracing::warn!(repo = repo_id, "measuring disk usage failed: {e}");
            }
            let branches: Vec<String> =
                changes.iter().filter_map(|c| c.name.strip_prefix("refs/heads/")).map(str::to_owned).collect();
            let known = !changes.is_empty();
            if known {
                core.record(crate::Activity::Push { repo_id, pusher, changes }).await;
            }
            let synced = match known {
                true => core.sync_branches(repo_id, pusher, branches).await,
                false => core.sync_pulls(repo_id, pusher).await,
            };
            if let Err(e) = synced {
                tracing::warn!(repo = repo_id, "updating pull requests failed: {e}");
            }
            core.emit(crate::RepoEvent::Pushed { repo_id });
            // Last: it can take a while, and nothing above needs it.
            core.repack(repo_id, path).await;
            core.remove_files_if_gone(repo_id).await;
        });
        Ok(())
    }

    /// Packs the objects of repository `repo_id` (or of its wiki) at `path`
    /// if that's due (see [`keel_git::repack_if_due`]), then measures it
    /// again: packed, it's smaller. Failures are logged; the repository
    /// works as before.
    pub(crate) async fn repack(&self, repo_id: i64, path: std::path::PathBuf) {
        let _one_at_a_time = self.repack_lock.lock().await;
        let started = std::time::Instant::now();
        // `7.git`, or `7.wiki.git` for its wiki.
        let name = path.file_name().unwrap_or_default().to_string_lossy().into_owned();
        let is_repo = path == self.config.repo_path(repo_id);
        let packed = tokio::task::spawn_blocking(move || keel_git::repack_if_due(&path)).await;
        let packed = match packed.map_err(anyhow::Error::from).and_then(|packed| Ok(packed?)) {
            Ok(Repacked::Nothing) => Repacked::Nothing,
            Ok(packed) => {
                tracing::info!(repo = repo_id, "repacked {name} in {:.1?}", started.elapsed());
                packed
            }
            Err(e) => {
                tracing::warn!(repo = repo_id, "repacking {name} failed: {e:#}");
                Repacked::Loose
            }
        };
        if is_repo && let Err(e) = self.recount_copies(repo_id, packed).await {
            tracing::warn!(repo = repo_id, "measuring the commits of pull requests failed: {e}");
        }
        if packed != Repacked::Nothing
            && let Err(e) = self.measure_repo(repo_id).await
        {
            tracing::warn!(repo = repo_id, "measuring disk usage failed: {e}");
        }
    }

    /// Removes what git left in repositories when it was cut off (see
    /// [`keel_git::clean_up`]), and the files of deleted repositories that
    /// weren't removed (keel stopped at that moment, say).
    pub async fn clean_repos(&self) -> Result<()> {
        for id in self.deleted_repos_with_files().await? {
            tracing::info!(repo = id, "removing the files of a deleted repository");
            self.remove_files(id).await?;
        }
        for id in self.all_repo_ids().await? {
            let paths = [self.config.repo_path(id), self.wiki_path(id)];
            let clean = move || paths.iter().map(|path| keel_git::clean_up(path)).sum::<usize>();
            let removed = tokio::task::spawn_blocking(clean).await.map_err(anyhow::Error::from)?;
            if removed > 0 {
                tracing::info!(repo = id, "removed {removed} files that git had left behind");
                self.measure_repo(id).await?;
            }
        }
        Ok(())
    }

    /// Brings every repository's packs and refs into shape (see
    /// [`keel_git::repack_if_due`]), one after the other: those from
    /// before keel did that after pushes, and those nobody pushes to. Also
    /// their pull requests, for pushes that keel was stopped after.
    /// Returns how many there are. Meant to run in the background after
    /// starting.
    pub async fn tidy_repos(&self) -> Result<usize> {
        let ids = self.all_repo_ids().await?;
        for &id in &ids {
            if let Err(e) = self.sync_pulls(id, None).await {
                tracing::warn!(repo = id, "updating pull requests failed: {e}");
            }
        }
        for &id in &ids {
            let mut paths = vec![self.config.repo_path(id)];
            if self.has_wiki(id) {
                paths.push(self.wiki_path(id));
            }
            for path in paths {
                let refs = path.clone();
                match tokio::task::spawn_blocking(move || keel_git::pack_refs_if_due(&refs)).await {
                    Ok(Ok(())) => {}
                    Ok(Err(e)) => tracing::warn!(repo = id, "packing refs failed: {e}"),
                    Err(e) => tracing::warn!(repo = id, "packing refs failed: {e}"),
                }
                self.repack(id, path).await;
            }
        }
        Ok(ids.len())
    }

    /// The repository at `owner/name`, or the one that was there before a
    /// rename or transfer.
    pub async fn repo_or_redirect(&self, owner: &str, name: &str) -> Result<Option<Repo>> {
        if let Some(repo) = self.repo(owner, name).await? {
            return Ok(Some(repo));
        }
        self.repo_redirect(owner, name).await
    }

    /// Where `owner/name` moved to, if it was renamed or transferred.
    pub async fn repo_redirect(&self, owner: &str, name: &str) -> Result<Option<Repo>> {
        let row: Option<(i64,)> = sqlx::query_as(
            "SELECT r.repo_id FROM repo_redirects r JOIN users u ON u.id = r.owner_id
             WHERE u.username = ?1 AND r.name = ?2",
        )
        .bind(owner)
        .bind(name)
        .fetch_optional(&self.db)
        .await?;
        match row {
            Some((id,)) => self.repo_by_id(id).await,
            None => Ok(None),
        }
    }

    /// Renames a repository. The old name redirects to it.
    pub async fn rename_repo(&self, repo: &Repo, new_name: &str) -> Result<Repo> {
        let owner = self.user_by_id(repo.owner_id).await?.ok_or(Error::NotFound)?;
        self.move_repo(repo, &owner, new_name).await
    }

    /// Moves a repository to `new_owner`: only the repository owner, an
    /// owner of the owning organization, or a site administrator may transfer
    /// it, to themselves or an organization they belong to. The old name
    /// redirects to it.
    pub async fn transfer_repo(&self, repo: &Repo, actor: &User, new_owner: &User) -> Result<Repo> {
        let authorized = actor.is_admin
            || repo.owner_id == actor.id
            || matches!(self.org_role(repo.owner_id, actor.id).await?, Some(crate::OrgRole::Owner));
        if !authorized {
            return invalid("Only the repository's owner or an organization owner can transfer it.");
        }
        if new_owner.id == repo.owner_id {
            return invalid(format!("{} already owns it.", new_owner.username));
        }
        if !self.can_create_repo_in(new_owner, actor).await? {
            return invalid(format!("You can't move repositories to {}.", new_owner.username));
        }
        self.check_repo_limit(new_owner).await?;
        self.check_storage(new_owner.id, self.repo_storage(repo.id).await?).await?;
        self.move_repo(repo, new_owner, &repo.name).await
    }

    async fn move_repo(&self, repo: &Repo, owner: &User, name: &str) -> Result<Repo> {
        let name = name.trim();
        validate_repo_name(name)?;
        if owner.id == repo.owner_id && name == repo.name {
            return Ok(repo.clone());
        }
        let mut tx = self.write_tx().await?;
        let moved = sqlx::query("UPDATE repositories SET owner_id = ?2, name = ?3 WHERE id = ?1")
            .bind(repo.id)
            .bind(owner.id)
            .bind(name)
            .execute(&mut *tx)
            .await;
        match moved {
            Err(sqlx::Error::Database(e)) if e.is_unique_violation() => {
                return invalid(format!("{} already has a repository named “{name}”.", owner.username));
            }
            r => r?,
        };
        if owner.id != repo.owner_id {
            // Remove cards from the previous organization's boards, stale
            // pins on the old owner's profile, and stored secrets so they
            // do not transfer across ownership boundaries.
            sqlx::query(
                "DELETE FROM project_cards
                 WHERE project_id IN (SELECT id FROM projects WHERE owner_id = ?1)
                   AND issue_id IN (SELECT id FROM issues WHERE repo_id = ?2)",
            )
            .bind(repo.owner_id)
            .bind(repo.id)
            .execute(&mut *tx)
            .await?;
            sqlx::query("DELETE FROM pinned_repos WHERE owner_id = ?1 AND repo_id = ?2")
                .bind(repo.owner_id)
                .bind(repo.id)
                .execute(&mut *tx)
                .await?;
            sqlx::query("UPDATE webhooks SET secret = '' WHERE repo_id = ?1")
                .bind(repo.id)
                .execute(&mut *tx)
                .await?;
            sqlx::query("UPDATE mirrors SET username = '', password = '' WHERE repo_id = ?1")
                .bind(repo.id)
                .execute(&mut *tx)
                .await?;
            sqlx::query("UPDATE push_mirrors SET username = '', password = '' WHERE repo_id = ?1")
                .bind(repo.id)
                .execute(&mut *tx)
                .await?;
        }
        sqlx::query("DELETE FROM repo_redirects WHERE owner_id = ?1 AND name = ?2")
            .bind(owner.id)
            .bind(name)
            .execute(&mut *tx)
            .await?;
        // A change of case only needs no redirect (names ignore case).
        if owner.id != repo.owner_id || !name.eq_ignore_ascii_case(&repo.name) {
            sqlx::query(
                "INSERT INTO repo_redirects (owner_id, name, repo_id, created_at) VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT (owner_id, name) DO UPDATE SET repo_id = excluded.repo_id, created_at = excluded.created_at",
            )
            .bind(repo.owner_id)
            .bind(&repo.name)
            .bind(repo.id)
            .bind(now())
            .execute(&mut *tx)
            .await?;
        }
        if !owner.is_org() {
            sqlx::query("INSERT OR IGNORE INTO watches (user_id, repo_id, created_at) VALUES (?1, ?2, ?3)")
                .bind(owner.id)
                .bind(repo.id)
                .bind(now())
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        if owner.id != repo.owner_id {
            self.unread_cache.invalidate_all();
        }
        self.repo_by_id(repo.id).await?.ok_or(Error::NotFound)
    }

    pub async fn delete_repo(&self, repo: &Repo) -> Result<()> {
        // In a task of its own, so that a caller who stops waiting (a request
        // whose client went away) doesn't leave it half done.
        let (core, id) = (self.clone(), repo.id);
        tokio::spawn(async move { core.delete_repo_by_id(id).await }).await.map_err(anyhow::Error::from)?
    }

    async fn delete_repo_by_id(&self, id: i64) -> Result<()> {
        self.empty_large_repo(id).await?;
        let mut tx = self.write_tx().await?;
        let large_files: Vec<(String,)> =
            sqlx::query_as("SELECT oid FROM lfs_objects WHERE repo_id = ?1").bind(id).fetch_all(&mut *tx).await?;
        let release_files: Vec<(i64,)> = sqlx::query_as(
            "SELECT a.id FROM releases r JOIN release_assets a ON a.release_id = r.id WHERE r.repo_id = ?1",
        )
        .bind(id)
        .fetch_all(&mut *tx)
        .await?;
        let deleted = sqlx::query("DELETE FROM repositories WHERE id = ?1").bind(id).execute(&mut *tx).await?;
        if deleted.rows_affected() == 0 {
            return Err(Error::NotFound);
        }
        tx.commit().await?;
        self.unread_cache.invalidate_all();
        self.activity_cache.invalidate(&id);
        self.emit(crate::RepoEvent::Deleted { repo_id: id });
        if let Err(e) = self.remove_files(id).await {
            tracing::warn!(repo = id, "removing the deleted repository's files: {e}");
        }
        // Release files, and large files that only it used.
        let core = self.clone();
        tokio::spawn(async move {
            core.remove_release_files(release_files.into_iter().map(|(id,)| id)).await;
            if let Err(e) = core.remove_unused_lfs(large_files.into_iter().map(|(oid,)| oid).collect()).await {
                tracing::warn!(repo = id, "removing the deleted repository's large files: {e}");
            }
        });
        Ok(())
    }

    /// Deletes what a repository with a lot of issues, comments and activity
    /// has of them a part at a time, before the rest is deleted with its row.
    /// All at once, nobody else could change anything on the server meanwhile,
    /// for seconds if there are tens of thousands. If keel stops in between,
    /// the repository is still there, to be deleted again.
    async fn empty_large_repo(&self, id: i64) -> Result<()> {
        const FEW: i64 = 5000;
        let (rows,): (i64,) = sqlx::query_as(
            "SELECT (SELECT COUNT(*) FROM (SELECT 1 FROM events WHERE repo_id = ?1 LIMIT ?2))
                  + (SELECT COUNT(*) FROM (SELECT 1 FROM issues i JOIN comments c ON c.issue_id = i.id
                                           WHERE i.repo_id = ?1 LIMIT ?2))
                  + (SELECT COUNT(*) FROM (SELECT 1 FROM issues WHERE repo_id = ?1 LIMIT ?2))",
        )
        .bind(id)
        .bind(FEW)
        .fetch_one(&self.db)
        .await?;
        if rows < FEW {
            return Ok(());
        }
        for part in [
            "DELETE FROM events WHERE id IN (SELECT id FROM events WHERE repo_id = ?1 LIMIT ?2)",
            "DELETE FROM comments WHERE id IN (SELECT c.id FROM issues i JOIN comments c ON c.issue_id = i.id
                                               WHERE i.repo_id = ?1 LIMIT ?2)",
            "DELETE FROM issues WHERE id IN (SELECT id FROM issues WHERE repo_id = ?1 LIMIT ?2)",
        ] {
            self.in_parts(part, id).await?;
        }
        Ok(())
    }

    /// Removes the files of deleted repository `id`, and of its wiki.
    /// They're moved out of their paths first: unlike removing, moving can't
    /// fail half way (removing does when git still writes into them, say).
    /// What a failed removal leaves is then in `repos/tmp`, which keel empties
    /// when it next starts.
    async fn remove_files(&self, id: i64) -> Result<()> {
        if let Some(moved) = self.move_away(id).map_err(anyhow::Error::from)? {
            moved.remove(id).await;
        }
        Ok(())
    }

    /// For the end of anything that worked on the files of repository `id` for
    /// a while: if the repository was deleted meanwhile, git may have made its
    /// directory again, which nobody would remove now.
    pub(crate) async fn remove_files_if_gone(&self, id: i64) {
        let exists = sqlx::query_as::<_, (bool,)>("SELECT EXISTS (SELECT 1 FROM repositories WHERE id = ?1)")
            .bind(id)
            .fetch_one(&self.db)
            .await;
        let removed = match exists {
            Ok((true,)) => return,
            Ok((false,)) => self.remove_files(id).await,
            Err(e) => Err(e.into()),
        };
        if let Err(e) = removed {
            tracing::warn!(repo = id, "removing the deleted repository's files: {e}");
        }
    }

    /// Ids of deleted repositories that still have files.
    async fn deleted_repos_with_files(&self) -> Result<Vec<i64>> {
        let mut found: Vec<i64> = std::fs::read_dir(self.config.repos_dir())
            .map_err(anyhow::Error::from)?
            .flatten()
            .filter_map(|e| {
                // `7.git` or `7.wiki.git`.
                let name = e.file_name().into_string().ok()?;
                let name = name.strip_suffix(".git")?;
                name.strip_suffix(".wiki").unwrap_or(name).parse().ok()
            })
            .collect();
        found.sort_unstable();
        found.dedup();
        self.deleted_ids(crate::deleted_ids_sql!("repositories"), &found).await
    }

    /// Moves the directories of repository `id` and of its wiki, those that
    /// exist, into a directory of their own under `repos/tmp` (renaming
    /// them; it's on the same file system). Only for an id no repository
    /// has.
    fn move_away(&self, id: i64) -> std::io::Result<Option<Moved>> {
        let mut moved: Option<Moved> = None;
        for (path, name) in [(self.config.repo_path(id), "repo.git"), (self.wiki_path(id), "wiki.git")] {
            match std::fs::symlink_metadata(&path) {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                _ => {}
            }
            let into = match &moved {
                Some(moved) => &moved.0,
                None => &moved.insert(Moved(tmp_dir(&self.config)?)).0,
            };
            match std::fs::rename(&path, into.join(name)) {
                // Someone else just moved it.
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                r => r?,
            }
        }
        Ok(moved)
    }
}

/// Files of a repository that no longer has a row, moved by
/// [`move_away`](Core::move_away) into this directory under `repos/tmp`.
/// Nothing removes them when this is dropped: keel does when it next
/// starts.
struct Moved(PathBuf);

impl Moved {
    /// Removes them. If that fails (git still writing into them, say), it's
    /// tried once more a little later, in the background.
    async fn remove(self, repo_id: i64) {
        let dir = self.0.clone();
        if let Ok(Ok(())) = tokio::task::spawn_blocking(move || std::fs::remove_dir_all(dir)).await {
            return;
        }
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_secs(10)).await;
            let dir = self.0.clone();
            if let Ok(Err(e)) = tokio::task::spawn_blocking(move || std::fs::remove_dir_all(dir)).await {
                tracing::warn!(repo = repo_id, "removing {}: {e}; keel removes it when it next starts", self.0.display());
            }
        });
    }

    /// [`remove`](Self::remove) in a task of its own.
    fn remove_later(self, repo_id: i64) {
        tokio::spawn(self.remove(repo_id));
    }
}

/// Names of the repositories being made, by owner id (see
/// [`insert_repo`](Core::insert_repo)).
#[derive(Default)]
pub(crate) struct Creating(std::sync::Mutex<std::collections::HashMap<i64, Vec<String>>>);

impl Creating {
    /// How many repositories are being made for `owner_id`.
    pub(crate) fn count(&self, owner_id: i64) -> usize {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).get(&owner_id).map_or(0, Vec::len)
    }
}

/// A name in [`Creating`], given back when dropped.
struct Reservation {
    creating: std::sync::Arc<Creating>,
    owner_id: i64,
    name: String,
}

impl Reservation {
    /// `None` when `name` is already being made for `owner_id`. Names
    /// compare as the database's `NOCASE` does.
    fn new(creating: &std::sync::Arc<Creating>, owner_id: i64, name: &str) -> Option<Self> {
        let mut names = creating.0.lock().unwrap_or_else(|e| e.into_inner());
        let names = names.entry(owner_id).or_default();
        if names.iter().any(|n| n.eq_ignore_ascii_case(name)) {
            return None;
        }
        names.push(name.to_owned());
        Some(Self { creating: creating.clone(), owner_id, name: name.to_owned() })
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        let mut all = self.creating.0.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(names) = all.get_mut(&self.owner_id) {
            if let Some(i) = names.iter().position(|n| *n == self.name) {
                names.swap_remove(i);
            }
            if names.is_empty() {
                all.remove(&self.owner_id);
            }
        }
    }
}

/// A directory of its own under `repos/tmp` (on the same file system as
/// the repositories, so they can be moved out of it) where a repository is
/// made, or where git's hooks leave notes about a push. Removed with
/// whatever is in it when dropped; what a crash leaves there is removed when
/// keel next starts.
pub(crate) struct Staging(PathBuf);

impl Staging {
    pub(crate) fn new(config: &crate::Config) -> std::io::Result<Self> {
        Ok(Self(tmp_dir(config)?))
    }

    pub(crate) fn path(&self) -> &std::path::Path {
        &self.0
    }
}

impl Drop for Staging {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Makes a new directory under `repos/tmp`.
fn tmp_dir(config: &crate::Config) -> std::io::Result<PathBuf> {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let tmp = config.repos_dir().join("tmp");
    std::fs::create_dir_all(&tmp)?;
    let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = tmp.join(format!("{}-{}-{n}", std::process::id(), now()));
    std::fs::create_dir(&dir)?;
    Ok(dir)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn renaming_and_transferring() {
        let (core, _dir) = Core::for_tests().await;
        let ada = core.register("ada", "ada@example.com", "password1").await.unwrap();
        let bob = core.register("bob", "bob@example.com", "password1").await.unwrap();
        let acme = core.create_org(&ada, "acme").await.unwrap();
        let engine = core.create_repo(&ada, "engine", "", false).await.unwrap();
        core.create_repo(&ada, "taken", "", false).await.unwrap();

        assert!(core.rename_repo(&engine, "taken").await.is_err());
        assert!(core.rename_repo(&engine, "bad name").await.is_err());
        let motor = core.rename_repo(&engine, "motor").await.unwrap();
        assert_eq!((motor.id, motor.name.as_str()), (engine.id, "motor"));
        assert_eq!(core.repo_or_redirect("ada", "engine").await.unwrap().unwrap().name, "motor");
        assert!(core.repo("ada", "engine").await.unwrap().is_none());

        // Renaming again keeps the first redirect working.
        let turbine = core.rename_repo(&motor, "turbine").await.unwrap();
        assert_eq!(core.repo_or_redirect("ada", "engine").await.unwrap().unwrap().id, turbine.id);
        assert_eq!(core.repo_or_redirect("ada", "motor").await.unwrap().unwrap().id, turbine.id);
        let cased = core.rename_repo(&turbine, "Turbine").await.unwrap();
        assert_eq!(cased.name, "Turbine");

        // Transfers: only the owner / org owner / site admin, to themselves or
        // an organization they're in, not by collaborators with Admin rights.
        core.set_collaborator(&cased, "bob", crate::Access::Admin).await.unwrap();
        assert!(core.transfer_repo(&cased, &bob, &bob).await.is_err(), "collaborator cannot transfer");
        assert!(core.transfer_repo(&cased, &ada, &bob).await.is_err());

        core.set_pins(&ada, &[cased.id]).await.unwrap();
        core.create_webhook(crate::HookOwner::Repo(cased.id), "https://ci.example.com/h", "topsecret", &["push".into()], true)
            .await
            .unwrap();
        let long_desc = "a".repeat(501);
        assert!(core.create_repo(&ada, "toolong", &long_desc, false).await.is_err());
        assert!(core.update_repo(cased.id, &long_desc, false).await.is_err());

        let moved = core.transfer_repo(&cased, &ada, &acme).await.unwrap();
        assert_eq!((moved.owner.as_str(), moved.name.as_str()), ("acme", "Turbine"));
        assert_eq!(core.repo_or_redirect("ada", "turbine").await.unwrap().unwrap().owner, "acme");
        assert_eq!(core.repo_or_redirect("ada", "engine").await.unwrap().unwrap().owner, "acme");
        assert!(core.pinned_repos(ada.id, Some(&ada)).await.unwrap().is_empty(), "old pin removed");
        assert_eq!(core.webhooks(crate::HookOwner::Repo(moved.id)).await.unwrap()[0].secret, "", "webhook secret cleared");

        // A new repository takes the old name over.
        let fresh = core.create_repo(&ada, "engine", "", false).await.unwrap();
        assert_eq!(core.repo_or_redirect("ada", "engine").await.unwrap().unwrap().id, fresh.id);
        core.delete_repo(&fresh).await.unwrap();
        assert!(core.repo_or_redirect("ada", "engine").await.unwrap().is_none(), "the redirect is gone for good");
    }

    #[tokio::test]
    async fn repo_lifecycle_and_access() {
        let (core, _dir) = Core::for_tests().await;
        let ada = core.register("ada", "ada@example.com", "password1").await.unwrap();
        let bob = core.register("bob", "bob@example.com", "password1").await.unwrap();

        let public = core.create_repo(&ada, "engine", "Analytical", false).await.unwrap();
        let secret = core.create_repo(&ada, "notes", "", true).await.unwrap();
        assert!(core.repo_path(&public).join("HEAD").exists());
        assert!(core.create_repo(&ada, "ENGINE", "", false).await.is_err());
        assert!(core.create_repo(&ada, "bad/name", "", false).await.is_err());
        // Same name under another owner is fine.
        core.create_repo(&bob, "engine", "", false).await.unwrap();

        let found = core.repo("ADA", "Engine").await.unwrap().unwrap();
        assert_eq!((found.id, found.owner.as_str()), (public.id, "ada"));


        assert_eq!(core.repos_of(ada.id, Some(&bob)).await.unwrap().len(), 1);
        assert_eq!(core.repos_of(ada.id, Some(&ada)).await.unwrap().len(), 2);
        assert_eq!(core.recent_public_repos(10).await.unwrap().len(), 2);
        assert_eq!(core.visible_repos(None).await.unwrap().len(), 2);
        assert_eq!(core.visible_repos(Some(&ada)).await.unwrap().len(), 3);
        assert_eq!(core.all_repo_ids().await.unwrap().len(), 3);

        core.update_repo(secret.id, "now public", false).await.unwrap();
        assert_eq!(core.recent_public_repos(10).await.unwrap().len(), 3);

        core.delete_repo(&public).await.unwrap();
        assert!(!core.repo_path(&public).exists());
        assert!(core.repo("ada", "engine").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn forks() {
        let (core, _dir) = Core::for_tests().await;
        let ada = core.register("ada", "ada@example.com", "password1").await.unwrap();
        let bob = core.register("bob", "bob@example.com", "password1").await.unwrap();
        let eve = core.register("eve", "eve@example.com", "password1").await.unwrap();
        let engine = core.create_repo(&ada, "engine", "Analytical", false).await.unwrap();
        let secret = core.create_repo(&ada, "secret", "", true).await.unwrap();

        assert!(core.fork_repo(&engine, &ada, "engine2").await.is_err(), "same owner");
        let fork = core.fork_repo(&engine, &bob, "engine").await.unwrap();
        assert_eq!((fork.forked_from, fork.description.as_str()), (Some(engine.id), "Analytical"));
        assert!(core.repo_path(&fork).join("HEAD").exists());
        assert!(core.fork_repo(&engine, &bob, "engine").await.is_err(), "name taken");
        assert_eq!(core.fork_count(engine.id).await.unwrap(), 1);
        assert_eq!(core.forks_of(engine.id, None).await.unwrap().len(), 1);
        assert_eq!(core.labels(fork.id).await.unwrap().len(), 6, "default labels");

        // Forks of private repositories stay private.
        let private_fork = core.fork_repo(&secret, &bob, "secret").await.unwrap();
        assert!(private_fork.is_private);
        assert!(core.forks_of(secret.id, Some(&eve)).await.unwrap().is_empty());
        assert!(core.update_repo(private_fork.id, "", false).await.is_err());
        core.update_repo(fork.id, "", true).await.unwrap();

        // Deleting the parent detaches its forks.
        core.delete_repo(&engine).await.unwrap();
        assert_eq!(core.repo_by_id(fork.id).await.unwrap().unwrap().forked_from, None);
    }

    /// Commits a version of `model.bin`, a Git LFS pointer to `oid`, on top
    /// of `branch` of `repo` (which may not exist yet), and lets `repo`
    /// read the object. Returns the commit.
    async fn commit_model(core: &Core, repo: &Repo, branch: &str, oid: &str) -> keel_git::Oid {
        let branch = branch.to_owned();
        let pointer = format!("version https://git-lfs.github.com/spec/v1\noid sha256:{oid}\nsize 42\n");
        let commit = core
            .git(repo.id, move |g| {
                let who = keel_git::Identity::new("ada", "ada@example.com");
                g.commit_files(&branch, g.branch_tip(&branch), &[("model.bin", Some(pointer.as_bytes()))], "Model", &who)
            })
            .await
            .unwrap();
        core.lfs_link(repo.id, oid, 42).await.unwrap();
        commit
    }

    /// Resolves once forking into bob/`name` is under way: its row is
    /// there, or its copy is being made.
    async fn forking_started(core: &Core, name: &str) {
        let staging = core.config.repos_dir().join("tmp");
        loop {
            let copying = std::fs::read_dir(&staging).is_ok_and(|mut d| d.next().is_some());
            if copying || core.repo("bob", name).await.unwrap().is_some() {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(1)).await;
        }
    }

    /// Whether `done` comes true within 30 seconds.
    async fn eventually(mut done: impl AsyncFnMut() -> bool) -> bool {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while std::time::Instant::now() < deadline {
            if done().await {
                return true;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        false
    }

    #[tokio::test]
    async fn forks_read_large_files_from_their_whole_history() {
        let (core, _dir) = Core::for_tests().await;
        let ada = core.register("ada", "ada@example.com", "password1").await.unwrap();
        let bob = core.register("bob", "bob@example.com", "password1").await.unwrap();
        let parent = core.create_repo(&ada, "assets", "", false).await.unwrap();
        let [old, new, tagged, dropped, unused] = ["a", "b", "c", "d", "e"].map(|c| c.repeat(64));
        // model.bin was `old`, then `new`. Only a tag reaches `tagged`, and
        // nothing reaches `dropped` any more.
        commit_model(&core, &parent, "main", &old).await;
        let tip = commit_model(&core, &parent, "main", &new).await;
        core.git(parent.id, move |g| g.update_ref("refs/heads/side", Some(tip), None)).await.unwrap();
        let side = commit_model(&core, &parent, "side", &tagged).await;
        commit_model(&core, &parent, "gone", &dropped).await;
        core.git(parent.id, move |g| {
            g.update_ref("refs/tags/v1", Some(side), None)?;
            g.update_ref("refs/heads/side", None, None)?;
            g.update_ref("refs/heads/gone", None, None)
        })
        .await
        .unwrap();
        core.lfs_link(parent.id, &unused, 42).await.unwrap();

        let fork = core.fork_repo(&parent, &bob, "assets").await.unwrap();
        let linked: Vec<(String,)> = sqlx::query_as("SELECT oid FROM lfs_objects WHERE repo_id = ?1 ORDER BY oid")
            .bind(fork.id)
            .fetch_all(&core.db)
            .await
            .unwrap();
        assert_eq!(linked, [(old,), (new,), (tagged,)]);
    }

    #[tokio::test]
    async fn forks_are_finished_when_whoever_asked_stops_waiting() {
        let (core, _dir) = Core::for_tests().await;
        let ada = core.register("ada", "ada@example.com", "password1").await.unwrap();
        let bob = core.register("bob", "bob@example.com", "password1").await.unwrap();
        let parent = core.create_repo(&ada, "assets", "", false).await.unwrap();
        commit_model(&core, &parent, "main", &"a".repeat(64)).await;
        commit_model(&core, &parent, "main", &"b".repeat(64)).await;

        // The request is dropped (its client went away) half way.
        tokio::select! {
            _ = forking_started(&core, "assets") => {}
            fork = core.fork_repo(&parent, &bob, "assets") => { fork.unwrap(); }
        }
        // The fork is finished anyway: with its large files, and measured
        // for its owner's quota (as after a push).
        let finished = eventually(async || {
            let Some(fork) = core.repo("bob", "assets").await.unwrap() else { return false };
            let (files, bytes): (i64, i64) = sqlx::query_as(
                "SELECT (SELECT COUNT(*) FROM lfs_objects WHERE repo_id = ?1), disk_bytes FROM repositories WHERE id = ?1",
            )
            .bind(fork.id)
            .fetch_one(&core.db)
            .await
            .unwrap();
            files == 2 && bytes > 0
        })
        .await;
        assert!(finished, "the fork wasn't finished");
        let fork = core.repo("bob", "assets").await.unwrap().unwrap();
        assert!(core.git(fork.id, |g| Ok(g.branch_tip("main"))).await.unwrap().is_some());
        assert!(core.is_watching(bob.id, fork.id).await.unwrap());
    }

    #[tokio::test]
    async fn failed_forks_leave_nothing_behind() {
        let (core, _dir) = Core::for_tests().await;
        let ada = core.register("ada", "ada@example.com", "password1").await.unwrap();
        let bob = core.register("bob", "bob@example.com", "password1").await.unwrap();
        let engine = core.create_repo(&ada, "engine", "", false).await.unwrap();
        commit_model(&core, &engine, "main", &"a".repeat(64)).await;
        // Copying this one fails: its objects are gone.
        let broken = core.create_repo(&ada, "broken", "", false).await.unwrap();
        commit_model(&core, &broken, "main", &"a".repeat(64)).await;
        std::fs::remove_dir_all(core.repo_path(&broken).join("objects")).unwrap();
        // bob's repository was renamed; its old name redirects to it.
        let renamed = core.create_repo(&bob, "old", "", false).await.unwrap();
        let renamed = core.rename_repo(&renamed, "new").await.unwrap();
        let repos_dir = core.config.repos_dir();
        let on_disk = || {
            let mut names: Vec<String> = std::fs::read_dir(&repos_dir)
                .unwrap()
                .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .filter(|n| n.ends_with(".git"))
                .collect();
            names.sort();
            names
        };
        let before = on_disk();
        let nothing_left = async || {
            let staged = std::fs::read_dir(repos_dir.join("tmp")).is_ok_and(|mut d| d.next().is_some());
            let (redirects,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM repo_redirects WHERE owner_id = ?1 AND name = 'old'")
                .bind(bob.id)
                .fetch_one(&core.db)
                .await
                .unwrap();
            !staged && on_disk() == before && redirects == 1
        };
        let old = async || core.repo_or_redirect("bob", "old").await.unwrap().map(|r| r.id);

        assert!(core.fork_repo(&broken, &bob, "old").await.is_err());
        assert!(nothing_left().await);
        assert_eq!(old().await, Some(renamed.id), "the old name still redirects");

        // Likewise when the request is dropped half way.
        tokio::select! {
            _ = forking_started(&core, "old") => {}
            fork = core.fork_repo(&broken, &bob, "old") => assert!(fork.is_err()),
        }
        assert!(eventually(&nothing_left).await, "something was left behind");
        assert_eq!(old().await, Some(renamed.id), "the old name still redirects");

        // And when, after the request is dropped, the name turns out to be
        // taken: a write holding the database keeps the copy from being added
        // first.
        let mut writer = core.write_tx().await.unwrap();
        tokio::select! {
            _ = forking_started(&core, "old") => {}
            fork = core.fork_repo(&engine, &bob, "old") => panic!("forked with the database locked: {fork:?}"),
        }
        let (taken,): (i64,) = sqlx::query_as(
            "INSERT INTO repositories (owner_id, name, created_at, updated_at) VALUES (?1, 'old', 0, 0) RETURNING id",
        )
        .bind(bob.id)
        .fetch_one(&mut *writer)
        .await
        .unwrap();
        writer.commit().await.unwrap();
        assert!(eventually(&nothing_left).await, "something was left behind");
        assert_eq!(old().await, Some(taken));
    }

    #[tokio::test]
    async fn fork_and_template_only_share_reachable_lfs() {
        let (core, _dir) = Core::for_tests().await;
        let ada = core.register("ada", "ada@example.com", "password1").await.unwrap();
        let bob = core.register("bob", "bob@example.com", "password1").await.unwrap();
        let parent = core.create_repo(&ada, "assets", "", false).await.unwrap();
        let used_oid = "a".repeat(64);
        let unused_oid = "b".repeat(64);
        let ptr = format!("version https://git-lfs.github.com/spec/v1\noid sha256:{used_oid}\nsize 42\n");
        let who = keel_git::Identity::new("ada", "ada@example.com");
        core.git(parent.id, move |g| {
            g.commit_files("main", None, &[("big.bin", Some(ptr.as_bytes()))], "init", &who)?;
            Ok(())
        })
        .await
        .unwrap();
        core.lfs_link(parent.id, &used_oid, 42).await.unwrap();
        core.lfs_link(parent.id, &unused_oid, 99).await.unwrap();

        let fork = core.fork_repo(&parent, &bob, "assets-fork").await.unwrap();
        let fork_oids: Vec<(String,)> = sqlx::query_as("SELECT oid FROM lfs_objects WHERE repo_id = ?1")
            .bind(fork.id)
            .fetch_all(&core.db)
            .await
            .unwrap();
        assert_eq!(fork_oids, vec![(used_oid.clone(),)]);

        core.set_template(parent.id, true).await.unwrap();
        let parent = core.repo_by_id(parent.id).await.unwrap().unwrap();
        let from_tpl = core.generate_repo(&parent, &bob, &bob, "assets-tpl", "", false, false).await.unwrap();
        let tpl_oids: Vec<(String,)> = sqlx::query_as("SELECT oid FROM lfs_objects WHERE repo_id = ?1")
            .bind(from_tpl.id)
            .fetch_all(&core.db)
            .await
            .unwrap();
        assert_eq!(tpl_oids, vec![(used_oid,)]);
    }

    #[tokio::test]
    async fn forks_under_way_hold_their_name_and_place() {
        let dir = tempfile::tempdir().unwrap();
        let config = crate::Config { data_dir: dir.path().to_owned(), max_repos: Some(1), ..crate::Config::default() };
        let core = Core::open(config).await.unwrap();
        let ada = core.register("ada", "ada@example.com", "password1").await.unwrap();
        let bob = core.register("bob", "bob@example.com", "password1").await.unwrap();
        let parent = core.create_repo(&ada, "assets", "", false).await.unwrap();
        commit_model(&core, &parent, "main", &"a".repeat(64)).await;

        // A write holding the database keeps the first fork from being added.
        let writer = core.write_tx().await.unwrap();
        let first = tokio::spawn({
            let (core, parent, bob) = (core.clone(), parent.clone(), bob.clone());
            async move { core.fork_repo(&parent, &bob, "copy").await }
        });
        forking_started(&core, "copy").await;
        // Others for the name, or past the limit, are refused at once, without
        // copying the parent again.
        let at_once = std::time::Duration::from_secs(5);
        let again = tokio::time::timeout(at_once, core.fork_repo(&parent, &bob, "COPY")).await.expect("waited");
        assert!(matches!(&again, Err(Error::Invalid(m)) if m.contains("already has a repository named")), "{again:?}");
        let more = tokio::time::timeout(at_once, core.fork_repo(&parent, &bob, "other")).await.expect("waited");
        assert!(matches!(&more, Err(Error::Invalid(m)) if m.contains("already has 1 repositories")), "{more:?}");
        let copies = std::fs::read_dir(core.config.repos_dir().join("tmp")).unwrap().count();
        assert_eq!(copies, 1, "copied the parent more than once");

        drop(writer);
        let fork = first.await.unwrap().unwrap();
        assert!(matches!(core.fork_repo(&parent, &bob, "copy").await, Err(Error::Invalid(_))));
        assert_eq!(core.repo("bob", "copy").await.unwrap().map(|r| r.id), Some(fork.id));
        assert_eq!(core.creating.count(bob.id), 0);
    }

    #[tokio::test]
    async fn forks_of_parents_deleted_meanwhile_are_refused() {
        let (core, _dir) = Core::for_tests().await;
        let ada = core.register("ada", "ada@example.com", "password1").await.unwrap();
        let bob = core.register("bob", "bob@example.com", "password1").await.unwrap();
        let parent = core.create_repo(&ada, "assets", "", false).await.unwrap();
        commit_model(&core, &parent, "main", &"a".repeat(64)).await;

        let mut writer = core.write_tx().await.unwrap();
        let fork = tokio::spawn({
            let (core, parent, bob) = (core.clone(), parent.clone(), bob.clone());
            async move { core.fork_repo(&parent, &bob, "assets").await }
        });
        forking_started(&core, "assets").await;
        sqlx::query("DELETE FROM repositories WHERE id = ?1").bind(parent.id).execute(&mut *writer).await.unwrap();
        writer.commit().await.unwrap();
        let fork = fork.await.unwrap();
        assert!(matches!(&fork, Err(Error::Invalid(m)) if m.contains("was deleted while it was being forked")), "{fork:?}");
        assert!(core.repo("bob", "assets").await.unwrap().is_none());
    }

    /// Whether `repos/tmp` is empty (or gone).
    fn nothing_staged(core: &Core) -> bool {
        std::fs::read_dir(core.config.repos_dir().join("tmp")).map_or(true, |mut d| d.next().is_none())
    }

    #[tokio::test]
    async fn leftovers_at_the_next_id_dont_stop_new_repositories() {
        let (core, _dir) = Core::for_tests().await;
        let ada = core.register("ada", "ada@example.com", "password1").await.unwrap();
        let bob = core.register("bob", "bob@example.com", "password1").await.unwrap();
        let newest = core.create_repo(&ada, "engine", "", false).await.unwrap();
        // What a crash after a repository was moved into place, before its
        // row was added, leaves at the id the next repository gets. It isn't
        // a deleted repository's, so cleaning up doesn't touch it.
        let (path, wiki) = (core.config.repo_path(newest.id + 1), core.wiki_path(newest.id + 1));
        std::fs::create_dir_all(path.join("objects/pack")).unwrap();
        std::fs::write(path.join("objects/pack/tmp_pack_left"), "left").unwrap();
        keel_git::create_bare(&wiki, "main").unwrap();
        core.clean_repos().await.unwrap();
        assert!(path.exists() && wiki.exists());

        let next = core.create_repo(&bob, "next", "", false).await.unwrap();
        assert_eq!(next.id, newest.id + 1);
        assert!(!core.repo_path(&next).join("objects/pack/tmp_pack_left").exists());
        assert!(core.git(next.id, |g| Ok(g.branch_tip("main"))).await.unwrap().is_none());
        assert!(!core.has_wiki(next.id), "the new repository has the old one's wiki");
        assert!(eventually(async || nothing_staged(&core)).await, "the leftovers weren't removed");
        let fork = core.fork_repo(&next, &ada, "next").await.unwrap();
        assert!(core.repo_path(&fork).join("HEAD").is_file());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn deletes_that_cant_remove_everything_leave_nothing_in_the_way() {
        use std::os::unix::fs::PermissionsExt;
        let (core, _dir) = Core::for_tests().await;
        let ada = core.register("ada", "ada@example.com", "password1").await.unwrap();
        let newest = core.create_repo(&ada, "scratch", "", false).await.unwrap();
        core.ensure_wiki(newest.id).await.unwrap();
        // A directory whose files can't be removed (made by root, say).
        let stuck = core.repo_path(&newest).join("objects/stuck");
        std::fs::create_dir_all(&stuck).unwrap();
        std::fs::write(stuck.join("file"), "x").unwrap();
        std::fs::set_permissions(&stuck, std::fs::Permissions::from_mode(0o500)).unwrap();
        if std::fs::remove_file(stuck.join("file")).is_ok() {
            return; // Running as root: nothing can't be removed.
        }

        core.delete_repo(&newest).await.unwrap();
        assert!(core.repo_by_id(newest.id).await.unwrap().is_none());
        assert!(!core.repo_path(&newest).exists() && !core.has_wiki(newest.id));
        // What couldn't be removed waits in repos/tmp, which keel empties
        // when it next starts.
        assert!(!nothing_staged(&core));
        for entry in walkdir(&core.config.repos_dir().join("tmp")) {
            let _ = std::fs::set_permissions(&entry, std::fs::Permissions::from_mode(0o700));
        }
    }

    /// The directories under `dir`, `dir` included.
    #[cfg(unix)]
    fn walkdir(dir: &std::path::Path) -> Vec<PathBuf> {
        let mut found = vec![dir.to_owned()];
        let mut i = 0;
        while i < found.len() {
            if let Ok(entries) = std::fs::read_dir(&found[i]) {
                found.extend(entries.flatten().filter(|e| e.file_type().is_ok_and(|t| t.is_dir())).map(|e| e.path()));
            }
            i += 1;
        }
        found
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn forks_deleted_at_once_leave_creating_working() {
        let (core, _dir) = Core::for_tests().await;
        let ada = core.register("ada", "ada@example.com", "password1").await.unwrap();
        let engine = core.create_repo(&ada, "engine", "", false).await.unwrap();
        let who = keel_git::Identity::new("ada", "ada@example.com");
        core.git(engine.id, move |g| {
            for i in 0..20 {
                let (name, content) = (format!("d{}/f{i}.txt", i % 5), format!("{i}\n").repeat(2000));
                g.commit_files("main", g.branch_tip("main"), &[(name.as_str(), Some(content.as_bytes()))], "c", &who)?;
            }
            Ok(())
        })
        .await
        .unwrap();
        // Each fork is deleted while its maintenance (after_push) may still
        // write into it.
        let mut tasks = Vec::new();
        for w in 0..4 {
            let (core, engine) = (core.clone(), engine.clone());
            tasks.push(tokio::spawn(async move {
                let user = core.register(&format!("u{w}"), &format!("u{w}@example.com"), "password1").await.unwrap();
                for i in 0..10 {
                    let fork = core.fork_repo(&engine, &user, &format!("f{i}")).await.unwrap();
                    core.delete_repo(&fork).await.unwrap();
                }
            }));
        }
        for task in tasks {
            task.await.unwrap();
        }
        // Only the repositories that are left have directories, once the
        // maintenance is through.
        let on_disk = || -> Vec<String> {
            let names = std::fs::read_dir(core.config.repos_dir()).unwrap();
            names.map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).filter(|n| n.ends_with(".git")).collect()
        };
        let engines = [format!("{}.git", engine.id)];
        assert!(eventually(async || on_disk() == engines).await, "{:?}", on_disk());
        let next = core.create_repo(&ada, "next", "", false).await.unwrap();
        assert!(core.repo_path(&next).join("HEAD").is_file());
    }

    #[tokio::test]
    async fn ids_are_given_out_once() {
        let (core, dir) = Core::for_tests().await;
        let ada = core.register("ada", "ada@example.com", "password1").await.unwrap();
        // Files are named after them, or work goes by them for a while.
        for table in [
            "users", "repositories", "issues", "releases", "release_assets", "ssh_keys", "deploy_keys", "access_tokens",
            "webhooks", "webhook_deliveries", "mail_outbox", "push_mirrors",
        ] {
            let (sql,): (String,) = sqlx::query_as("SELECT sql FROM sqlite_schema WHERE type = 'table' AND name = ?1")
                .bind(table)
                .fetch_one(&core.db)
                .await
                .unwrap();
            assert!(sql.contains("PRIMARY KEY AUTOINCREMENT"), "{sql}");
        }
        let old = core.create_repo(&ada, "engine", "", false).await.unwrap();
        core.delete_repo(&old).await.unwrap();
        let new = core.create_repo(&ada, "engine", "", false).await.unwrap();
        assert!(new.id > old.id);

        // Work that was under way for the old one ends without a trace.
        let tmp = dir.path().join("upload");
        std::fs::write(&tmp, "content").unwrap();
        let oid = "a".repeat(64);
        assert!(matches!(core.lfs_store(old.id, &tmp, &oid, 7).await, Err(Error::NotFound)));
        assert_eq!(core.lfs_usage(new.id).await.unwrap(), (0, 0));
        assert!(matches!(core.set_import_progress(old.id, "Issues").await, Err(Error::Invalid(_))));
        core.ensure_wiki(old.id).await.unwrap();
        core.after_push(old.id, Some(ada.id), Vec::new()).await.unwrap();
        assert!(!core.has_wiki(old.id) && !core.repo_path(&old).exists());
        assert!(core.repo_path(&new).exists());
    }

    #[tokio::test]
    async fn files_of_deleted_repositories_are_removed_later_at_the_latest() {
        let (core, _dir) = Core::for_tests().await;
        let ada = core.register("ada", "ada@example.com", "password1").await.unwrap();
        let kept = core.create_repo(&ada, "kept", "", false).await.unwrap();
        core.ensure_wiki(kept.id).await.unwrap();
        let gone = core.create_repo(&ada, "gone", "", false).await.unwrap();
        core.ensure_wiki(gone.id).await.unwrap();
        // keel stopped right after the row was deleted.
        sqlx::query("DELETE FROM repositories WHERE id = ?1").bind(gone.id).execute(&core.db).await.unwrap();
        std::fs::create_dir(core.config.repos_dir().join("notes.git")).unwrap();
        core.clean_repos().await.unwrap();
        assert!(!core.repo_path(&gone).exists() && !core.has_wiki(gone.id));
        assert!(core.repo_path(&kept).join("HEAD").exists() && core.has_wiki(kept.id));
        assert!(core.config.repos_dir().join("notes.git").exists(), "not keel's");
    }

    #[tokio::test]
    async fn others_can_write_while_a_large_repository_is_deleted() {
        let (core, _dir) = Core::for_tests().await;
        let ada = core.register("ada", "ada@example.com", "password1").await.unwrap();
        let [big, other] = [core.create_repo(&ada, "big", "", false).await.unwrap(), core.create_repo(&ada, "other", "", false).await.unwrap()];
        core.create_issue(other.id, &ada, "Stays", "").await.unwrap();
        for sql in [
            "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 4000)
             INSERT INTO issues (repo_id, number, title, created_at, updated_at) SELECT ?1, i, 'Bug', 0, 0 FROM n",
            "INSERT INTO comments (issue_id, body, created_at, updated_at) SELECT id, 'Same', 0, 0 FROM issues WHERE repo_id = ?1",
            "INSERT INTO events (repo_id, kind, issue_id, created_at) SELECT ?1, 'issue', id, 0 FROM issues WHERE repo_id = ?1",
        ] {
            sqlx::query(sql).bind(big.id).execute(&core.db).await.unwrap();
        }
        let left = async || {
            let sql = "SELECT (SELECT COUNT(*) FROM issues), (SELECT COUNT(*) FROM comments), (SELECT COUNT(*) FROM events)";
            sqlx::query_as::<_, (i64, i64, i64)>(sql).fetch_one(&core.db).await.unwrap()
        };
        let before = left().await;
        assert_eq!((before.0, before.1), (4001, 4000));
        // Somebody else gets to write before all of it is gone.
        let deleting = tokio::spawn({
            let (core, big) = (core.clone(), big.clone());
            async move { core.delete_repo(&big).await }
        });
        assert!(eventually(async || left().await.2 < before.2).await);
        core.create_issue(other.id, &ada, "Meanwhile", "").await.unwrap();
        let then = left().await;
        assert!(then.0 > 2, "{then:?}");
        deleting.await.unwrap().unwrap();
        assert_eq!((left().await.0, left().await.1), (2, 0));
        assert!(core.repo_by_id(big.id).await.unwrap().is_none());
        assert!(matches!(core.delete_repo(&big).await, Err(Error::NotFound)));
    }

    #[tokio::test]
    async fn failed_generations_keep_the_redirect() {
        let (core, _dir) = Core::for_tests().await;
        let ada = core.register("ada", "ada@example.com", "password1").await.unwrap();
        let bob = core.register("bob", "bob@example.com", "password1").await.unwrap();
        let template = core.create_repo(&ada, "starter", "", false).await.unwrap();
        commit_model(&core, &template, "main", &"a".repeat(64)).await;
        core.set_template(template.id, true).await.unwrap();
        let template = core.repo_by_id(template.id).await.unwrap().unwrap();
        // Copying from it fails: its objects are gone.
        std::fs::remove_dir_all(core.repo_path(&template).join("objects")).unwrap();
        let renamed = core.create_repo(&bob, "old", "", false).await.unwrap();
        let renamed = core.rename_repo(&renamed, "new").await.unwrap();

        assert!(core.generate_repo(&template, &bob, &bob, "old", "", false, false).await.is_err());
        assert!(core.repo("bob", "old").await.unwrap().is_none());
        let old = core.repo_or_redirect("bob", "old").await.unwrap().map(|r| r.id);
        assert_eq!(old, Some(renamed.id), "the old name still redirects");
    }
}
