use diesel::prelude::*;
use forge_domain::{NudgeRole, PendingNudge};

use crate::database::schema::pending_nudges;

/// Diesel-side row shape for an enqueue. `id` is auto-assigned by SQLite
/// and `consumed_at` is `None` at enqueue time, so the insertable row only
/// carries the columns the caller is responsible for.
#[derive(Debug, Clone, Insertable)]
#[diesel(table_name = pending_nudges)]
pub struct NewPendingNudgeRecord {
    pub conversation_id: String,
    pub role: String,
    pub content: String,
    pub created_at: i64,
}

/// Read-side row shape — mirrors the table schema 1:1. Translation to
/// the domain type happens via `TryFrom`; an unknown role string surfaces
/// as a `forward-compatible` error rather than silently swallowing rows.
#[derive(Debug, Clone, Queryable, Selectable)]
#[diesel(table_name = pending_nudges)]
pub struct PendingNudgeRecord {
    pub id: i32,
    pub conversation_id: String,
    pub role: String,
    pub content: String,
    pub created_at: i64,
    pub consumed_at: Option<i64>,
}

impl TryFrom<PendingNudgeRecord> for PendingNudge {
    type Error = anyhow::Error;

    fn try_from(record: PendingNudgeRecord) -> Result<Self, Self::Error> {
        let role = NudgeRole::from_str(&record.role).ok_or_else(|| {
            anyhow::anyhow!(
                "pending_nudges.role for id={} is not a known NudgeRole: {}",
                record.id,
                record.role
            )
        })?;
        Ok(Self {
            id: Some(record.id),
            conversation_id: record.conversation_id,
            role,
            content: record.content,
            created_at: record.created_at,
            consumed_at: record.consumed_at,
        })
    }
}
