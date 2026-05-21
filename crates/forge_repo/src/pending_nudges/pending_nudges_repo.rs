use std::sync::Arc;

use diesel::prelude::*;
use forge_app::NudgeRepo;
use forge_domain::PendingNudge;

use crate::database::schema::pending_nudges;
use crate::database::{DatabasePool, PooledSqliteConnection};
use crate::pending_nudges::pending_nudge_record::{
    NewPendingNudgeRecord, PendingNudgeRecord,
};

pub struct NudgeRepositoryImpl {
    pool: Arc<DatabasePool>,
}

impl NudgeRepositoryImpl {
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
        .map_err(|e| anyhow::anyhow!("Nudge repository task failed: {e}"))?
    }
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

#[async_trait::async_trait]
impl NudgeRepo for NudgeRepositoryImpl {
    async fn enqueue(&self, nudge: PendingNudge) -> anyhow::Result<i32> {
        let new_record = NewPendingNudgeRecord {
            conversation_id: nudge.conversation_id,
            role: nudge.role.as_str().to_string(),
            content: nudge.content,
            created_at: now_ms(),
        };
        self.run_with_connection(move |connection| {
            // Insert + read back the assigned id in a single transaction so
            // a concurrent enqueue can't slot a row between the INSERT and
            // the last_insert_rowid() probe.
            connection.transaction::<_, anyhow::Error, _>(|conn| {
                diesel::insert_into(pending_nudges::table)
                    .values(&new_record)
                    .execute(conn)?;
                use diesel::sql_types::Integer;
                let id: i32 = diesel::dsl::sql::<Integer>("SELECT last_insert_rowid()")
                    .get_result(conn)?;
                Ok(id)
            })
        })
        .await
    }

    async fn next_unconsumed(
        &self,
        conversation_id: &str,
    ) -> anyhow::Result<Vec<PendingNudge>> {
        let conv_id = conversation_id.to_string();
        self.run_with_connection(move |connection| {
            let records: Vec<PendingNudgeRecord> = pending_nudges::table
                .filter(pending_nudges::conversation_id.eq(conv_id))
                .filter(pending_nudges::consumed_at.is_null())
                .order((
                    pending_nudges::created_at.asc(),
                    pending_nudges::id.asc(),
                ))
                .select(PendingNudgeRecord::as_select())
                .load(connection)?;
            records
                .into_iter()
                .map(PendingNudge::try_from)
                .collect::<Result<Vec<_>, _>>()
        })
        .await
    }

    async fn mark_consumed(&self, id: i32) -> anyhow::Result<bool> {
        let consumed = now_ms();
        self.run_with_connection(move |connection| {
            // Only flip the flag for rows that are still unconsumed —
            // re-marking an already-consumed row is a no-op rather than
            // resetting `consumed_at` to a fresh timestamp.
            let rows = diesel::update(
                pending_nudges::table
                    .filter(pending_nudges::id.eq(id))
                    .filter(pending_nudges::consumed_at.is_null()),
            )
            .set(pending_nudges::consumed_at.eq(Some(consumed)))
            .execute(connection)?;
            Ok(rows > 0)
        })
        .await
    }

    async fn list_for_conversation(
        &self,
        conversation_id: &str,
    ) -> anyhow::Result<Vec<PendingNudge>> {
        let conv_id = conversation_id.to_string();
        self.run_with_connection(move |connection| {
            let records: Vec<PendingNudgeRecord> = pending_nudges::table
                .filter(pending_nudges::conversation_id.eq(conv_id))
                .order((
                    pending_nudges::created_at.desc(),
                    pending_nudges::id.desc(),
                ))
                .select(PendingNudgeRecord::as_select())
                .load(connection)?;
            records
                .into_iter()
                .map(PendingNudge::try_from)
                .collect::<Result<Vec<_>, _>>()
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use forge_domain::{NudgeRole, PendingNudge};
    use pretty_assertions::assert_eq;

    use super::*;
    use crate::database::DatabasePool;

    fn in_memory_repo() -> NudgeRepositoryImpl {
        let pool = Arc::new(DatabasePool::in_memory().expect("in-memory pool"));
        NudgeRepositoryImpl::new(pool)
    }

    /// Round-trip an enqueue + drain. The drain order must be FIFO
    /// (created_at asc, id asc), even when enqueues happen in the same
    /// millisecond — `id` breaks the tie.
    #[tokio::test]
    async fn enqueue_then_next_unconsumed_returns_in_fifo_order() {
        let repo = in_memory_repo();
        let conv = "conv-1";

        let id_a = repo
            .enqueue(PendingNudge::new(conv, NudgeRole::System, "first"))
            .await
            .unwrap();
        let id_b = repo
            .enqueue(PendingNudge::new(conv, NudgeRole::UserVisible, "second"))
            .await
            .unwrap();

        assert!(id_a < id_b, "ids must be monotonically increasing");

        let pending = repo.next_unconsumed(conv).await.unwrap();
        assert_eq!(pending.len(), 2);
        assert_eq!(pending[0].content, "first");
        assert_eq!(pending[1].content, "second");
        // Both rows are still unconsumed.
        assert!(pending.iter().all(|n| n.consumed_at.is_none()));
        assert_eq!(pending[0].role, NudgeRole::System);
        assert_eq!(pending[1].role, NudgeRole::UserVisible);
    }

    /// `mark_consumed` flips the flag, removes the row from
    /// `next_unconsumed`, and is idempotent on re-call.
    #[tokio::test]
    async fn mark_consumed_is_idempotent_and_drops_from_unconsumed_set() {
        let repo = in_memory_repo();
        let conv = "conv-1";
        let id = repo
            .enqueue(PendingNudge::new(conv, NudgeRole::UserHidden, "memo"))
            .await
            .unwrap();

        let first = repo.mark_consumed(id).await.unwrap();
        assert!(first, "first mark_consumed must report success");
        let second = repo.mark_consumed(id).await.unwrap();
        assert!(!second, "second mark_consumed must be idempotent");

        let pending = repo.next_unconsumed(conv).await.unwrap();
        assert!(pending.is_empty(), "consumed nudge must drop from unconsumed set");
    }

    /// Two conversations' queues are isolated — `next_unconsumed` for
    /// `conv-A` must not see `conv-B`'s nudges.
    #[tokio::test]
    async fn next_unconsumed_is_scoped_by_conversation() {
        let repo = in_memory_repo();
        repo.enqueue(PendingNudge::new("conv-A", NudgeRole::System, "for A"))
            .await
            .unwrap();
        repo.enqueue(PendingNudge::new("conv-B", NudgeRole::System, "for B"))
            .await
            .unwrap();

        let a = repo.next_unconsumed("conv-A").await.unwrap();
        let b = repo.next_unconsumed("conv-B").await.unwrap();
        assert_eq!(a.len(), 1);
        assert_eq!(b.len(), 1);
        assert_eq!(a[0].content, "for A");
        assert_eq!(b[0].content, "for B");
    }

    /// `list_for_conversation` returns BOTH consumed and unconsumed rows
    /// (debug / inspection use-case), in reverse-chronological order so
    /// the freshest activity surfaces first.
    #[tokio::test]
    async fn list_for_conversation_returns_consumed_and_unconsumed() {
        let repo = in_memory_repo();
        let conv = "conv-1";
        let id_a = repo
            .enqueue(PendingNudge::new(conv, NudgeRole::System, "old"))
            .await
            .unwrap();
        // Sleep so the second nudge has a strictly larger created_at.
        tokio::time::sleep(std::time::Duration::from_millis(2)).await;
        repo.enqueue(PendingNudge::new(conv, NudgeRole::System, "fresh"))
            .await
            .unwrap();
        repo.mark_consumed(id_a).await.unwrap();

        let all = repo.list_for_conversation(conv).await.unwrap();
        assert_eq!(all.len(), 2);
        // Fresh first.
        assert_eq!(all[0].content, "fresh");
        assert_eq!(all[1].content, "old");
        assert!(all[0].consumed_at.is_none());
        assert!(all[1].consumed_at.is_some());
    }

    /// `mark_consumed` for an unknown id returns `Ok(false)` rather than
    /// erroring — callers shouldn't have to distinguish "row missing"
    /// from a real error.
    #[tokio::test]
    async fn mark_consumed_for_missing_id_returns_false() {
        let repo = in_memory_repo();
        let actual = repo.mark_consumed(999_999).await.unwrap();
        assert!(!actual);
    }
}
