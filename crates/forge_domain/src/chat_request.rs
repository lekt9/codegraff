use derive_setters::Setters;
use serde::{Deserialize, Serialize};

use crate::{ConversationId, Event, ModelId};

#[derive(Debug, Serialize, Deserialize, Clone, Setters)]
#[setters(into, strip_option)]
pub struct ChatRequest {
    pub event: Event,
    pub conversation_id: ConversationId,
    /// Optional per-request model override. When set, the chat run uses this
    /// model instead of the agent's configured default. Used by the Task
    /// subagent dispatcher to honour `TaskInput::model`.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub model_override: Option<ModelId>,
    /// Optional per-request system-prompt override (raw handlebars template
    /// string). When set, replaces the resolved agent's `system_prompt` for
    /// this run only. Defaults to `None`: the CLI/REPL builds its request via
    /// `ChatRequest::new` and never sets it, so default agent behaviour is
    /// unchanged — only an SDK caller that explicitly passes it is affected.
    /// Takes effect when the system message is first rendered (fresh
    /// conversation).
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub system_prompt_override: Option<String>,
    /// Optional per-request custom rules, appended to the agent's rules in the
    /// rendered system prompt. Defaults to `None`.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub custom_rules_override: Option<String>,
    /// Optional per-request sampling temperature (0.0-2.0). Defaults to `None`.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub temperature_override: Option<f32>,
    /// Optional per-request structured-output format (JSON schema). When set,
    /// the model reply is constrained to the schema where the provider supports
    /// it — the SDK's JSON / structured-output mode. Defaults to `None`.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub response_format: Option<crate::ResponseFormat>,
}

impl ChatRequest {
    pub fn new(content: Event, conversation_id: ConversationId) -> Self {
        Self {
            event: content,
            conversation_id,
            model_override: None,
            system_prompt_override: None,
            custom_rules_override: None,
            temperature_override: None,
            response_format: None,
        }
    }
}
