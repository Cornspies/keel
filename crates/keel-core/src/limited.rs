//! Statements that can take long, because visitors decide what they look
//! for. SQLite goes on until it's done, also when nobody waits for the
//! answer any more, so these are told when to stop.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use sqlx::SqliteConnection;

use crate::{Core, Result};

/// How many of its steps SQLite does between two looks at the clock. Most
/// take less than a microsecond, but one can search a long text.
const STEPS: i32 = 1000;

/// What's done on the connection.
pub(crate) type Work<'c, T> = Pin<Box<dyn Future<Output = sqlx::Result<T>> + Send + 'c>>;

/// Says that nobody waits any more, once it's dropped.
struct Waiting(Arc<AtomicBool>);

impl Drop for Waiting {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

fn interrupted(e: &sqlx::Error) -> bool {
    const SQLITE_INTERRUPT: &str = "9";
    e.as_database_error().and_then(|e| e.code()).is_some_and(|code| code == SQLITE_INTERRUPT)
}

impl Core {
    /// Does `work` on a connection of its own, or `None` if it isn't done
    /// after `time`. It also stops when what this returns is dropped, as
    /// when a visitor leaves.
    pub(crate) async fn within<T, W>(&self, time: Duration, work: W) -> Result<Option<T>>
    where
        T: Send + 'static,
        W: for<'c> FnOnce(&'c mut SqliteConnection) -> Work<'c, T> + Send + 'static,
    {
        let mut conn = self.db.acquire().await?;
        let gone = Arc::new(AtomicBool::new(false));
        let _waiting = Waiting(gone.clone());
        // In a task, which nothing drops halfway: the connection goes back
        // to the others, whose statements this mustn't stop. Should `work`
        // panic, `running` ends too.
        let task = tokio::spawn(async move {
            let until = Instant::now() + time;
            let running = Arc::new(());
            let over = Arc::downgrade(&running);
            conn.lock_handle().await?.set_progress_handler(STEPS, move || {
                over.strong_count() == 0 || (!gone.load(Ordering::Relaxed) && Instant::now() < until)
            });
            let result = work(&mut conn).await;
            conn.lock_handle().await?.remove_progress_handler();
            match result {
                Ok(done) => Ok(Some(done)),
                Err(e) if interrupted(&e) => Ok(None),
                Err(e) => Err(e),
            }
        });
        Ok(task.await.map_err(anyhow::Error::from)??)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ENDLESS: &str = "WITH RECURSIVE n (i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n) SELECT COUNT(*) FROM n";

    /// Asks for one number.
    fn number(sql: &'static str) -> impl for<'c> FnOnce(&'c mut SqliteConnection) -> Work<'c, i64> + Send + 'static {
        move |db| Box::pin(sqlx::query_scalar(sql).fetch_one(db))
    }

    fn panics(db: &mut SqliteConnection) -> Work<'_, i64> {
        Box::pin(async move {
            let _: i64 = sqlx::query_scalar("SELECT 1").fetch_one(db).await?;
            panic!("on purpose")
        })
    }

    /// Every connection answers, also to something that takes many steps.
    async fn all_work(core: &Core) {
        let mut taken = Vec::new();
        for _ in 0..16 {
            let mut conn = tokio::time::timeout(Duration::from_secs(20), core.db.acquire()).await.unwrap().unwrap();
            let counted: i64 = sqlx::query_scalar(
                "WITH RECURSIVE n (i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n LIMIT 20000) SELECT COUNT(*) FROM n",
            )
            .fetch_one(&mut *conn)
            .await
            .unwrap();
            assert_eq!(counted, 20_000);
            taken.push(conn);
        }
    }

    #[tokio::test]
    async fn statements_end_in_time() {
        let (core, _dir) = Core::for_tests().await;
        assert_eq!(core.within(Duration::from_millis(50), number(ENDLESS)).await.unwrap(), None);
        // What's quick isn't touched, and errors stay errors.
        assert_eq!(core.within(Duration::from_secs(60), number("SELECT 1")).await.unwrap(), Some(1));
        assert!(core.within(Duration::from_secs(60), number("SELECT nothing")).await.is_err());
        all_work(&core).await;
    }

    #[tokio::test]
    async fn statements_end_when_nobody_waits() {
        let (core, _dir) = Core::for_tests().await;
        // Many more than there are connections: each has to be free again.
        for _ in 0..40 {
            let hour = core.within(Duration::from_secs(3600), number(ENDLESS));
            assert!(tokio::time::timeout(Duration::from_millis(5), hour).await.is_err());
        }
        all_work(&core).await;
    }

    #[tokio::test]
    async fn a_panic_leaves_the_connection_usable() {
        let (core, _dir) = Core::for_tests().await;
        assert!(core.within(Duration::from_millis(1), panics).await.is_err());
        all_work(&core).await;
    }
}
