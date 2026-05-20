use async_trait::async_trait;
use derive_setters::Setters;
use forge_domain::{
    ContextMessage, Conversation, EventData, EventHandle, RequestPayload, Role, TextMessage,
    ToolName,
};
use forge_template::Element;
use tracing::warn;

use crate::TemplateEngine;

/// Detects the analysis-paralysis pattern from issue #27: K consecutive
/// `read`-class tool calls without an intervening `write`/`edit`/`patch`.
///
/// When the pattern is detected on a request-phase hook, the detector
/// injects a `<system_reminder>` into the conversation context asking the
/// agent to either commit a code change or explicitly state what's
/// blocking it. Mirrors the `DoomLoopDetector` registration shape so it
/// composes via `EventHandleExt::and`.
///
/// Tool classification:
/// - **read-class** (counted): `read`, `notebook_read`. Other information-
///   gathering tools (grep / glob / shell / web fetches) are intentionally
///   *neutral* — they don't increment the counter and don't reset it. The
///   point is to catch the specific failure mode where the agent re-reads
///   files instead of writing code, not to penalise legitimate exploration.
/// - **write-class** (resets): `write`, `edit`, `patch`, `notebook_edit`.
///   Any of these in the recent history clears the counter — once the
///   agent commits a change, fresh exploration after that change is fine.
#[derive(Debug, Clone, Setters)]
pub struct ReadWithoutWriteDetector {
    /// Number of consecutive `read`-class tool calls without an
    /// intervening write that triggers the reminder.
    threshold: usize,
}

impl Default for ReadWithoutWriteDetector {
    fn default() -> Self {
        Self::new()
    }
}

impl ReadWithoutWriteDetector {
    /// Default threshold — eight consecutive reads without a write is
    /// firmly past the point where the agent has all the context it needs
    /// for a typical change. Issue #27's worst case ran 30+ reads with
    /// zero writes.
    const DEFAULT_THRESHOLD: usize = 8;

    /// Tools whose calls increment the counter.
    const READ_TOOLS: &'static [&'static str] = &["read", "notebook_read"];

    /// Tools whose calls reset the counter — a write-class call shows the
    /// agent is actually producing artifacts.
    const WRITE_TOOLS: &'static [&'static str] = &["write", "edit", "patch", "notebook_edit"];

    /// Creates a new detector with the default threshold.
    pub fn new() -> Self {
        Self { threshold: Self::DEFAULT_THRESHOLD }
    }

    /// Walks the conversation's tool-call history from end to start, counting
    /// consecutive read-class calls until either a write-class call is found
    /// (returning `None` — no analysis paralysis, recent write present) or
    /// the history is exhausted (returning `Some(count)` if `count >=
    /// threshold`, else `None`).
    pub fn detect_from_conversation(&self, conversation: &Conversation) -> Option<usize> {
        let names = self.extract_tool_names(conversation);
        let mut read_count: usize = 0;
        for name in names.iter().rev() {
            let s = name.as_str();
            if Self::WRITE_TOOLS.contains(&s) {
                return None;
            }
            if Self::READ_TOOLS.contains(&s) {
                read_count = read_count.saturating_add(1);
            }
        }
        (read_count >= self.threshold).then_some(read_count)
    }

    fn extract_tool_names(&self, conversation: &Conversation) -> Vec<ToolName> {
        conversation
            .context
            .as_ref()
            .map(|ctx| {
                let assistants =
                    extract_assistant_messages(ctx.messages.iter().map(|entry| &entry.message));
                assistants
                    .iter()
                    .filter_map(|msg| msg.tool_calls.as_ref())
                    .flat_map(|calls| calls.iter())
                    .map(|call| call.name.clone())
                    .collect()
            })
            .unwrap_or_default()
    }
}

fn extract_assistant_messages<'a>(
    messages: impl Iterator<Item = &'a ContextMessage> + 'a,
) -> Vec<&'a TextMessage> {
    messages
        .filter_map(|msg| {
            if let ContextMessage::Text(text_msg) = msg
                && text_msg.role == Role::Assistant
            {
                return Some(text_msg);
            }
            None
        })
        .collect()
}

#[async_trait]
impl EventHandle<EventData<RequestPayload>> for ReadWithoutWriteDetector {
    async fn handle(
        &self,
        event: &EventData<RequestPayload>,
        conversation: &mut Conversation,
    ) -> anyhow::Result<()> {
        if let Some(read_count) = self.detect_from_conversation(conversation) {
            warn!(
                agent_id = %event.agent.id,
                request_count = event.payload.request_count,
                read_count,
                "Read-without-write analysis-paralysis pattern detected; injecting reminder"
            );

            if let Some(context) = conversation.context.as_mut() {
                let reminder = TemplateEngine::default().render(
                    "forge-read-without-write-reminder.md",
                    &serde_json::json!({"read_count": read_count}),
                )?;
                let content = Element::new("system_reminder").cdata(reminder);
                context
                    .messages
                    .push(ContextMessage::user(content, None).into());
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use forge_domain::{
        Context, ContextMessage, ConversationId, MessageEntry, ToolCallArguments, ToolCallFull,
    };
    use pretty_assertions::assert_eq;

    use super::*;

    fn assistant_with_call(tool: &str, args: &str) -> TextMessage {
        TextMessage {
            role: Role::Assistant,
            content: String::new(),
            raw_content: None,
            tool_calls: Some(vec![
                ToolCallFull::new(tool).arguments(ToolCallArguments::from_json(args)),
            ]),
            thought_signature: None,
            model: None,
            reasoning_details: None,
            droppable: false,
            phase: None,
        }
    }

    fn conversation_with(messages: Vec<TextMessage>) -> Conversation {
        let entries: Vec<MessageEntry> = messages
            .into_iter()
            .map(|m| MessageEntry::from(ContextMessage::Text(m)))
            .collect();
        Conversation {
            id: ConversationId::generate(),
            title: None,
            context: Some(Context::default().messages(entries)),
            metrics: Default::default(),
            metadata: forge_domain::MetaData::new(chrono::Utc::now()),
        }
    }

    /// Mirrors issue #27 fingerprint #2 — the agent re-reads the same
    /// files repeatedly. With 8 consecutive reads at the default
    /// threshold, the detector fires.
    #[test]
    fn test_fires_after_threshold_consecutive_reads() {
        let detector = ReadWithoutWriteDetector::new();
        let messages: Vec<TextMessage> = (0..8)
            .map(|i| assistant_with_call("read", &format!(r#"{{"path": "f{i}.rs"}}"#)))
            .collect();

        let actual = detector.detect_from_conversation(&conversation_with(messages));

        assert_eq!(actual, Some(8));
    }

    /// One short of the threshold — still legitimate exploration, no
    /// reminder.
    #[test]
    fn test_silent_below_threshold() {
        let detector = ReadWithoutWriteDetector::new();
        let messages: Vec<TextMessage> = (0..7)
            .map(|i| assistant_with_call("read", &format!(r#"{{"path": "f{i}.rs"}}"#)))
            .collect();

        let actual = detector.detect_from_conversation(&conversation_with(messages));

        assert_eq!(actual, None);
    }

    /// A `write` call resets the counter — the agent shipped something,
    /// fresh reading after that is fine even if it crosses the threshold.
    #[test]
    fn test_recent_write_resets_counter() {
        let detector = ReadWithoutWriteDetector::new();
        // 8 reads, then a write, then 3 more reads. Walking from end:
        // 3 reads, then a write (reset). Counter never exceeds 3.
        let mut messages: Vec<TextMessage> = (0..8)
            .map(|i| assistant_with_call("read", &format!(r#"{{"path": "f{i}.rs"}}"#)))
            .collect();
        messages.push(assistant_with_call(
            "write",
            r#"{"path": "out.rs", "content": "ok"}"#,
        ));
        messages.extend(
            (0..3).map(|i| assistant_with_call("read", &format!(r#"{{"path": "g{i}.rs"}}"#))),
        );

        let actual = detector.detect_from_conversation(&conversation_with(messages));

        assert_eq!(actual, None);
    }

    /// `edit` and `patch` and `notebook_edit` count as writes too.
    #[test]
    fn test_edit_patch_notebook_edit_all_reset() {
        let detector = ReadWithoutWriteDetector::new();
        for write_tool in ["edit", "patch", "notebook_edit"] {
            let mut messages: Vec<TextMessage> = (0..8)
                .map(|i| assistant_with_call("read", &format!(r#"{{"path": "f{i}.rs"}}"#)))
                .collect();
            messages.push(assistant_with_call(write_tool, r#"{"path": "x.rs"}"#));

            let actual = detector.detect_from_conversation(&conversation_with(messages));

            assert_eq!(
                actual, None,
                "{write_tool} should reset the counter"
            );
        }
    }

    /// Neutral tools (grep, shell, web search) don't increment or reset —
    /// they sit in the gap between reads. The detector still fires when
    /// the underlying read-count crosses the threshold.
    #[test]
    fn test_neutral_tools_dont_reset_or_increment() {
        let detector = ReadWithoutWriteDetector::new();
        let mut messages: Vec<TextMessage> = Vec::new();
        for i in 0..8 {
            messages.push(assistant_with_call(
                "read",
                &format!(r#"{{"path": "f{i}.rs"}}"#),
            ));
            messages.push(assistant_with_call("grep", r#"{"pattern": "fn"}"#));
        }

        let actual = detector.detect_from_conversation(&conversation_with(messages));

        // 8 reads, interleaved with 8 greps. Greps are neutral; the read
        // count is still 8.
        assert_eq!(actual, Some(8));
    }

    /// Empty conversation — no signal, no reminder.
    #[test]
    fn test_empty_conversation_is_silent() {
        let detector = ReadWithoutWriteDetector::new();
        let actual = detector.detect_from_conversation(&conversation_with(vec![]));
        assert_eq!(actual, None);
    }

    /// `notebook_read` counts as a read too.
    #[test]
    fn test_notebook_read_counts_as_read() {
        let detector = ReadWithoutWriteDetector::new();
        let messages: Vec<TextMessage> = (0..8)
            .map(|i| assistant_with_call("notebook_read", &format!(r#"{{"path": "f{i}.ipynb"}}"#)))
            .collect();

        let actual = detector.detect_from_conversation(&conversation_with(messages));

        assert_eq!(actual, Some(8));
    }

    /// Custom threshold via the setter — fires earlier when the user
    /// wants a tighter leash.
    #[test]
    fn test_custom_threshold() {
        let detector = ReadWithoutWriteDetector::new().threshold(3);
        let messages: Vec<TextMessage> = (0..3)
            .map(|i| assistant_with_call("read", &format!(r#"{{"path": "f{i}.rs"}}"#)))
            .collect();

        let actual = detector.detect_from_conversation(&conversation_with(messages));

        assert_eq!(actual, Some(3));
    }
}
