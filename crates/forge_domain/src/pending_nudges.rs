use serde::{Deserialize, Serialize};

/// A queued message to inject into an active conversation at the start of
/// the next user turn. graff-memd uses this queue to ask the agent to
/// (e.g.) "review whether this turn warrants a skill update" without
/// living in the same process as the orchestrator.
///
/// The orchestrator's drain hook reads every unconsumed nudge for a
/// conversation in FIFO order, prepends them as messages with the role
/// indicated by [`NudgeRole`], then stamps `consumed_at` so the same
/// nudge isn't replayed.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PendingNudge {
    /// Auto-incrementing primary key. `None` before the row is persisted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<i32>,
    /// Conversation this nudge is targeting. The drain query is scoped by
    /// `(conversation_id, consumed_at IS NULL)`.
    pub conversation_id: String,
    /// Wire-stable role discriminator. See [`NudgeRole`].
    pub role: NudgeRole,
    /// Body of the nudge. Free-form string — callers that need structure
    /// (JSON, markdown, …) embed it client-side.
    pub content: String,
    /// Unix milliseconds the row was enqueued. Stamped server-side on
    /// every enqueue (single source of truth).
    pub created_at: i64,
    /// Unix milliseconds the orchestrator consumed the nudge. `None` for
    /// rows still pending; transitions to `Some(now_ms)` on drain.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub consumed_at: Option<i64>,
}

/// Wire-stable nudge-role discriminator. Determines how the orchestrator
/// surfaces the nudge to the model + the user:
///
/// - [`NudgeRole::System`] — injected as a system message; not rendered
///   in the TUI. Used for "internal" prompts like graff-memd's review
///   trigger.
/// - [`NudgeRole::UserVisible`] — injected as a user message and shown
///   in the TUI. Used when the nudge is something the human should see
///   (e.g. an SDK call mid-session).
/// - [`NudgeRole::UserHidden`] — injected as a system message **and**
///   never rendered in the TUI. Lets memd push context the agent needs
///   without polluting the user's transcript.
///
/// Stored as a lower_snake_case string in SQLite; the serde `rename_all`
/// keeps JSON wire format identical to the SQL value.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NudgeRole {
    System,
    UserVisible,
    UserHidden,
}

impl NudgeRole {
    /// Wire-stable string form written to the SQLite `role` column. Must
    /// match the serde `rename_all = "snake_case"` so JSON `role` and SQL
    /// `role` agree.
    pub fn as_str(&self) -> &'static str {
        match self {
            NudgeRole::System => "system",
            NudgeRole::UserVisible => "user_visible",
            NudgeRole::UserHidden => "user_hidden",
        }
    }

    /// Parses the wire-stable string form. Returns `None` for unknown
    /// values rather than erroring so callers can decide how to react to
    /// a forward-compatible role they don't recognise.
    pub fn from_str(s: &str) -> Option<Self> {
        match s {
            "system" => Some(NudgeRole::System),
            "user_visible" => Some(NudgeRole::UserVisible),
            "user_hidden" => Some(NudgeRole::UserHidden),
            _ => None,
        }
    }

    /// Whether the orchestrator should treat this role as user-visible
    /// (rendered in the TUI). `system` and `user_hidden` are model-only.
    pub fn is_user_visible(&self) -> bool {
        matches!(self, NudgeRole::UserVisible)
    }

    /// Whether the orchestrator should inject this nudge as a system
    /// message. `system` + `user_hidden` both inject as system; only
    /// `user_visible` injects as user.
    pub fn injects_as_system(&self) -> bool {
        matches!(self, NudgeRole::System | NudgeRole::UserHidden)
    }
}

impl PendingNudge {
    /// Constructor for a freshly enqueued nudge. `id` is `None` and
    /// `consumed_at` is `None`; both are populated by the repo on
    /// persistence and drain respectively. `created_at` defaults to the
    /// current wall-clock millisecond and is overwritten by the repo on
    /// enqueue (single source of truth).
    pub fn new(
        conversation_id: impl Into<String>,
        role: NudgeRole,
        content: impl Into<String>,
    ) -> Self {
        Self {
            id: None,
            conversation_id: conversation_id.into(),
            role,
            content: content.into(),
            created_at: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis() as i64)
                .unwrap_or(0),
            consumed_at: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use pretty_assertions::assert_eq;

    use super::*;

    #[test]
    fn role_wire_strings_round_trip() {
        // Lock in the invariant that as_str / from_str are inverses for
        // every variant. If the serde rename diverges from these, JSON
        // wire format silently breaks.
        for role in [
            NudgeRole::System,
            NudgeRole::UserVisible,
            NudgeRole::UserHidden,
        ] {
            let s = role.as_str();
            assert_eq!(NudgeRole::from_str(s), Some(role));
            // serde rename matches as_str so SQL ↔ JSON agree.
            let json = serde_json::to_string(&role).unwrap();
            assert_eq!(json, format!("\"{s}\""));
        }
    }

    #[test]
    fn role_from_str_returns_none_for_unknown() {
        assert_eq!(NudgeRole::from_str("nonexistent_role"), None);
    }

    #[test]
    fn role_visibility_helpers_match_spec() {
        assert!(NudgeRole::UserVisible.is_user_visible());
        assert!(!NudgeRole::System.is_user_visible());
        assert!(!NudgeRole::UserHidden.is_user_visible());

        assert!(NudgeRole::System.injects_as_system());
        assert!(NudgeRole::UserHidden.injects_as_system());
        assert!(!NudgeRole::UserVisible.injects_as_system());
    }
}
