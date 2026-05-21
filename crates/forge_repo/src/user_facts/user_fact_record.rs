use diesel::prelude::*;
use forge_domain::UserFact;

use crate::database::schema::user_facts;

/// Diesel-side row shape for `user_facts`. Mirrors the table schema 1:1.
/// Used for both inserts and reads — the table is small enough that a
/// separate `New*` row type would only add boilerplate.
#[derive(Debug, Clone, Insertable, Queryable, Selectable, AsChangeset)]
#[diesel(table_name = user_facts)]
pub struct UserFactRecord {
    pub key: String,
    pub value: String,
    pub source: Option<String>,
    pub confidence: Option<f64>,
    pub updated_at: i64,
}

impl From<UserFact> for UserFactRecord {
    fn from(fact: UserFact) -> Self {
        Self {
            key: fact.key,
            value: fact.value,
            source: fact.source,
            confidence: fact.confidence,
            updated_at: fact.updated_at,
        }
    }
}

impl From<UserFactRecord> for UserFact {
    fn from(record: UserFactRecord) -> Self {
        Self {
            key: record.key,
            value: record.value,
            source: record.source,
            confidence: record.confidence,
            updated_at: record.updated_at,
        }
    }
}
