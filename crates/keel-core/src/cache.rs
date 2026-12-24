//! Storage for computed "last commit per entry" results.

use std::collections::HashMap;

use crate::{Core, Result, now};

/// Results kept per (repository, directory): a few recent ones are enough to
/// find an ancestor of whatever is pushed next.
const KEEP_PER_PATH: i64 = 4;
/// Results kept per repository, and how large they are together, in bytes:
/// a large project has thousands of folders, but few are looked at.
const KEEP_PER_REPO: i64 = 1_000;
const KEEP_BYTES: i64 = 8 << 20;

/// Entry name → commit id (hex).
pub type EntryCommits = HashMap<String, String>;

impl Core {
    pub async fn stored_last_commits(&self, repo_id: i64, path: &str, commit: &str) -> Result<Option<EntryCommits>> {
        let row: Option<(String,)> = sqlx::query_as(
            "SELECT entries FROM last_commit_cache WHERE repo_id = ?1 AND path = ?2 AND commit_id = ?3",
        )
        .bind(repo_id)
        .bind(path)
        .bind(commit)
        .fetch_optional(&self.db)
        .await?;
        Ok(row.and_then(|(json,)| serde_json::from_str(&json).ok()))
    }

    /// The most recent stored results for a directory, newest first, as
    /// candidates for an incremental update.
    pub async fn recent_last_commits(&self, repo_id: i64, path: &str) -> Result<Vec<(String, EntryCommits)>> {
        let rows: Vec<(String, String)> = sqlx::query_as(
            "SELECT commit_id, entries FROM last_commit_cache
             WHERE repo_id = ?1 AND path = ?2 ORDER BY id DESC LIMIT ?3",
        )
        .bind(repo_id)
        .bind(path)
        .bind(KEEP_PER_PATH)
        .fetch_all(&self.db)
        .await?;
        Ok(rows
            .into_iter()
            .filter_map(|(c, json)| Some((c, serde_json::from_str(&json).ok()?)))
            .collect())
    }

    pub async fn store_last_commits(&self, repo_id: i64, path: &str, commit: &str, entries: &EntryCommits) -> Result<()> {
        let json = serde_json::to_string(entries).map_err(anyhow::Error::from)?;
        let mut tx = self.write_tx().await?;
        sqlx::query(
            "INSERT OR REPLACE INTO last_commit_cache (repo_id, path, commit_id, entries, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5)",
        )
        .bind(repo_id)
        .bind(path)
        .bind(commit)
        .bind(json)
        .bind(now())
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "DELETE FROM last_commit_cache WHERE repo_id = ?1 AND path = ?2 AND commit_id NOT IN (
                SELECT commit_id FROM last_commit_cache WHERE repo_id = ?1 AND path = ?2
                ORDER BY id DESC LIMIT ?3)",
        )
        .bind(repo_id)
        .bind(path)
        .bind(KEEP_PER_PATH)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "DELETE FROM last_commit_cache WHERE id IN (
                SELECT id FROM (
                    SELECT id, row_number() OVER newest AS n, sum(octet_length(entries)) OVER newest AS size
                    FROM last_commit_cache WHERE repo_id = ?1 WINDOW newest AS (ORDER BY id DESC)
                ) WHERE n > ?2 OR size > ?3)",
        )
        .bind(repo_id)
        .bind(KEEP_PER_REPO)
        .bind(KEEP_BYTES)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }
}

/// What the search index holds of a repository.
#[derive(Clone, Debug, Default, PartialEq, Eq, sqlx::FromRow)]
pub struct SearchState {
    /// The commit whose files these are, or what the indexer put there
    /// instead; empty if there are none.
    pub commit_id: String,
    /// How much text it was given for them: at least as much as they have.
    pub text_bytes: i64,
    /// The space the repository takes on disk.
    pub disk_bytes: i64,
}

impl Core {
    pub async fn search_state(&self, repo_id: i64) -> Result<SearchState> {
        let state = sqlx::query_as(
            "SELECT COALESCE(s.commit_id, '') AS commit_id, COALESCE(s.text_bytes, 0) AS text_bytes, r.disk_bytes
             FROM repositories r LEFT JOIN search_index_state s ON s.repo_id = r.id WHERE r.id = ?1",
        );
        Ok(state.bind(repo_id).fetch_optional(&self.db).await?.unwrap_or_default())
    }

    /// Forgets what the search index holds: nothing, as it's new.
    pub async fn forget_search_states(&self) -> Result<()> {
        sqlx::query("DELETE FROM search_index_state").execute(&self.db).await?;
        Ok(())
    }

    pub async fn set_search_state(&self, repo_id: i64, commit: &str, text_bytes: u64) -> Result<()> {
        sqlx::query(
            "INSERT INTO search_index_state (repo_id, commit_id, text_bytes, indexed_at) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT (repo_id) DO UPDATE
             SET commit_id = excluded.commit_id, text_bytes = excluded.text_bytes, indexed_at = excluded.indexed_at",
        )
        .bind(repo_id)
        .bind(commit)
        .bind(text_bytes.min(i64::MAX as u64) as i64)
        .bind(now())
        .execute(&self.db)
        .await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn stores_and_prunes() {
        let (core, _dir) = Core::for_tests().await;
        let ada = core.register("ada", "ada@example.com", "password1").await.unwrap();
        let repo = core.create_repo(&ada, "r", "", false).await.unwrap();
        let entries: EntryCommits = [("README.md".to_owned(), "abc".to_owned())].into();

        for i in 0..6 {
            core.store_last_commits(repo.id, "", &format!("c{i}"), &entries).await.unwrap();
        }
        assert_eq!(core.stored_last_commits(repo.id, "", "c5").await.unwrap(), Some(entries.clone()));
        assert_eq!(core.stored_last_commits(repo.id, "", "c0").await.unwrap(), None, "pruned");
        assert_eq!(core.recent_last_commits(repo.id, "").await.unwrap().len(), KEEP_PER_PATH as usize);
        assert!(core.recent_last_commits(repo.id, "src").await.unwrap().is_empty());

        // All folders together: at most so many, and so large.
        let other = core.create_repo(&ada, "other", "", false).await.unwrap();
        core.store_last_commits(other.id, "", "c1", &entries).await.unwrap();
        let count = async |repo_id: i64| -> i64 {
            let count = "SELECT count(*) FROM last_commit_cache WHERE repo_id = ?1";
            sqlx::query_scalar(count).bind(repo_id).fetch_one(&core.db).await.unwrap()
        };
        sqlx::query(
            "WITH RECURSIVE n (i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 2000)
             INSERT INTO last_commit_cache (repo_id, path, commit_id, entries, created_at)
             SELECT ?1, 'dir' || i, 'c', '{}', 0 FROM n",
        )
        .bind(repo.id)
        .execute(&core.db)
        .await
        .unwrap();
        core.store_last_commits(repo.id, "src", "c1", &entries).await.unwrap();
        assert_eq!(count(repo.id).await, KEEP_PER_REPO);
        let large: EntryCommits = (0..KEEP_BYTES / 1000 / 3).map(|i| (format!("{i:0>950}"), "a".repeat(40))).collect();
        for path in ["a", "b", "c", "d"] {
            core.store_last_commits(repo.id, path, "c1", &large).await.unwrap();
        }
        assert_eq!(count(repo.id).await, 3, "what's oldest goes first");
        assert_eq!(core.stored_last_commits(repo.id, "d", "c1").await.unwrap(), Some(large));
        assert_eq!(count(other.id).await, 1);

        core.delete_repo(&repo).await.unwrap();
        assert!(core.recent_last_commits(repo.id, "").await.unwrap().is_empty(), "cascade");
    }
}
