use serde::{Deserialize, Serialize};

/// A durable typed key/value fact about the user, mined from session
/// digests by graff-memd or supplied directly via the SDK.
///
/// Honcho-style consumers maintain a deepening user model across sessions
/// by querying this store; the skill-selection heuristics also use it to
/// gate which agent variants are surfaced (e.g. a fact like
/// `prefers_concise_responses=true` flips a downstream prompt's tone).
///
/// Pure key/value: every write is an UPSERT keyed on `key`. The store does
/// not maintain a history table — fact mutation history is the caller's
/// responsibility (memd keeps its own digest provenance trail).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UserFact {
    /// Stable identifier for the fact; treated as the primary key.
    pub key: String,
    /// Free-form value. Callers that need typed values are expected to
    /// JSON-encode them client-side and decode on read.
    pub value: String,
    /// Optional provenance label (e.g. `"user-stated"`, `"derived"`,
    /// `"memd-digest"`); lets queries distinguish high-trust facts from
    /// inferred ones without pinning that semantic into the schema.
    pub source: Option<String>,
    /// Optional confidence in `[0.0, 1.0]`. Convention: `1.0` for
    /// user-stated facts, `< 1.0` for facts derived from a digest. Stored
    /// as `Nullable<Double>` in SQLite so callers that don't care can
    /// elide it.
    pub confidence: Option<f64>,
    /// Unix milliseconds the row was last upserted. Lets consumers expire
    /// stale facts without touching content; written by the repo on every
    /// upsert.
    pub updated_at: i64,
}

impl UserFact {
    /// Constructor for a freshly-stated fact. Sets `updated_at` to the
    /// current wall-clock millisecond; the repo overwrites it on
    /// persistence so an out-of-band write through diesel sees the
    /// canonical post-write timestamp.
    pub fn new(key: impl Into<String>, value: impl Into<String>) -> Self {
        Self {
            key: key.into(),
            value: value.into(),
            source: None,
            confidence: None,
            updated_at: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis() as i64)
                .unwrap_or(0),
        }
    }

    /// Builder-style: attach a provenance label. Returns `self` so call
    /// sites can chain.
    #[must_use]
    pub fn with_source(mut self, source: impl Into<String>) -> Self {
        self.source = Some(source.into());
        self
    }

    /// Builder-style: attach a confidence score. Caller is responsible for
    /// ensuring it falls in `[0.0, 1.0]`; the store does not validate.
    #[must_use]
    pub fn with_confidence(mut self, confidence: f64) -> Self {
        self.confidence = Some(confidence);
        self
    }
}
