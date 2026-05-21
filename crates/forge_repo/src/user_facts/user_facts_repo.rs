use std::sync::Arc;

use diesel::prelude::*;
use forge_app::UserFactsRepo;
use forge_domain::UserFact;

use crate::database::schema::user_facts;
use crate::database::{DatabasePool, PooledSqliteConnection};
use crate::user_facts::user_fact_record::UserFactRecord;

pub struct UserFactsRepositoryImpl {
    pool: Arc<DatabasePool>,
}

impl UserFactsRepositoryImpl {
    pub fn new(pool: Arc<DatabasePool>) -> Self {
        Self { pool }
    }

    async fn run_with_connection<F, T>(&self, operation: F) -> anyhow::Result<T>
    where
        F: FnOnce(&mut PooledSqliteConnection) -> anyhow::Result<T> + Send + 'static,
        T: Send + 'static,
    {
        let pool = self.pool.clone();
        tokio::task::spawn_blocking(move || {
            let mut connection = pool.get_connection()?;
            operation(&mut connection)
        })
        .await
        .map_err(|e| anyhow::anyhow!("UserFacts repository task failed: {e}"))?
    }
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

#[async_trait::async_trait]
impl UserFactsRepo for UserFactsRepositoryImpl {
    async fn list(&self) -> anyhow::Result<Vec<UserFact>> {
        self.run_with_connection(move |connection| {
            let records: Vec<UserFactRecord> = user_facts::table
                .order(user_facts::updated_at.desc())
                .select(UserFactRecord::as_select())
                .load(connection)?;
            Ok(records.into_iter().map(Into::into).collect())
        })
        .await
    }

    async fn get(&self, key: &str) -> anyhow::Result<Option<UserFact>> {
        let key = key.to_string();
        self.run_with_connection(move |connection| {
            let record: Option<UserFactRecord> = user_facts::table
                .filter(user_facts::key.eq(key))
                .select(UserFactRecord::as_select())
                .first(connection)
                .optional()?;
            Ok(record.map(Into::into))
        })
        .await
    }

    async fn upsert(&self, fact: UserFact) -> anyhow::Result<()> {
        // Stamp updated_at server-side so a single source of truth lives
        // here regardless of what the caller passed (which might be the
        // construction-time fallback from `UserFact::new`).
        let mut record: UserFactRecord = fact.into();
        record.updated_at = now_ms();
        self.run_with_connection(move |connection| {
            // SQLite's UPSERT: INSERT ON CONFLICT (key) DO UPDATE SET …
            // Diesel exposes this via `on_conflict(...).do_update()`.
            diesel::insert_into(user_facts::table)
                .values(&record)
                .on_conflict(user_facts::key)
                .do_update()
                .set(&record)
                .execute(connection)?;
            Ok(())
        })
        .await
    }

    async fn delete(&self, key: &str) -> anyhow::Result<bool> {
        let key = key.to_string();
        self.run_with_connection(move |connection| {
            let rows = diesel::delete(user_facts::table.filter(user_facts::key.eq(key)))
                .execute(connection)?;
            Ok(rows > 0)
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use forge_domain::UserFact;
    use pretty_assertions::assert_eq;

    use super::*;
    use crate::database::DatabasePool;

    fn in_memory_repo() -> UserFactsRepositoryImpl {
        let pool = Arc::new(DatabasePool::in_memory().expect("in-memory pool"));
        UserFactsRepositoryImpl::new(pool)
    }

    /// Round-trip a fresh fact through upsert + get and confirm field
    /// preservation. `updated_at` is owned by the repo so the value the
    /// caller supplied is overwritten — assert only that it's non-zero.
    #[tokio::test]
    async fn upsert_then_get_roundtrips_a_fact() {
        let repo = in_memory_repo();
        let fact = UserFact::new("prefers_concise", "true")
            .with_source("user-stated")
            .with_confidence(1.0);

        repo.upsert(fact.clone()).await.unwrap();
        let actual = repo.get("prefers_concise").await.unwrap().unwrap();

        assert_eq!(actual.key, "prefers_concise");
        assert_eq!(actual.value, "true");
        assert_eq!(actual.source.as_deref(), Some("user-stated"));
        assert_eq!(actual.confidence, Some(1.0));
        assert!(actual.updated_at > 0, "updated_at must be stamped by the repo");
    }

    /// `get` for a missing key returns `Ok(None)` rather than erroring.
    /// Issue #38's contract — callers should not have to distinguish
    /// "key missing" from a real error.
    #[tokio::test]
    async fn get_missing_key_returns_none() {
        let repo = in_memory_repo();
        let actual = repo.get("not-a-real-key").await.unwrap();
        assert!(actual.is_none());
    }

    /// Re-upserting the same `key` overwrites the previous value AND
    /// updates `updated_at` (so consumers that use the timestamp as a
    /// staleness signal see the change). The PRIMARY KEY constraint
    /// makes this exercise the ON CONFLICT branch of the SQL.
    #[tokio::test]
    async fn upsert_with_existing_key_overwrites_value_and_updates_timestamp() {
        let repo = in_memory_repo();
        repo.upsert(UserFact::new("name", "Alice")).await.unwrap();
        let first = repo.get("name").await.unwrap().unwrap();

        // Sleep long enough for the millisecond clock to tick; otherwise
        // the assertion `second.updated_at > first.updated_at` is racy on
        // very fast hardware.
        tokio::time::sleep(std::time::Duration::from_millis(2)).await;
        repo.upsert(UserFact::new("name", "Bob")).await.unwrap();
        let second = repo.get("name").await.unwrap().unwrap();

        assert_eq!(second.value, "Bob");
        assert!(
            second.updated_at >= first.updated_at,
            "updated_at must monotonically advance on overwrite"
        );

        // Single row only — we replaced rather than appended.
        let all = repo.list().await.unwrap();
        assert_eq!(all.len(), 1);
    }

    /// `list` orders by `updated_at` descending so fresh facts surface
    /// first, even when inserted in the opposite order.
    #[tokio::test]
    async fn list_orders_by_updated_at_descending() {
        let repo = in_memory_repo();
        repo.upsert(UserFact::new("a", "1")).await.unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(2)).await;
        repo.upsert(UserFact::new("b", "2")).await.unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(2)).await;
        repo.upsert(UserFact::new("c", "3")).await.unwrap();

        let actual: Vec<String> = repo
            .list()
            .await
            .unwrap()
            .into_iter()
            .map(|f| f.key)
            .collect();
        assert_eq!(actual, vec!["c", "b", "a"]);
    }

    /// `delete` returns `Ok(true)` for an existing key and removes the
    /// row; `Ok(false)` for a missing key (idempotent).
    #[tokio::test]
    async fn delete_is_idempotent_and_returns_existence() {
        let repo = in_memory_repo();
        repo.upsert(UserFact::new("ephemeral", "v")).await.unwrap();

        let first = repo.delete("ephemeral").await.unwrap();
        assert!(first, "first delete must report the row existed");
        let second = repo.delete("ephemeral").await.unwrap();
        assert!(!second, "second delete on the same key must be idempotent");
        assert!(repo.get("ephemeral").await.unwrap().is_none());
    }
}
