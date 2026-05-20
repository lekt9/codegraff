use derive_more::derive::Display;
use derive_setters::Setters;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use strum_macros::EnumString;

use crate::{Effort, Verbosity};

/// Represents input modalities that a model can accept
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Hash, EnumString)]
#[serde(rename_all = "lowercase")]
#[strum(serialize_all = "lowercase", ascii_case_insensitive)]
pub enum InputModality {
    /// Text input (all models support this)
    Text,
    /// Image input (vision-capable models)
    Image,
}

/// Default input modalities when not specified (text-only)
fn default_input_modalities() -> Vec<InputModality> {
    vec![InputModality::Text]
}

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize, Setters)]
pub struct Model {
    pub id: ModelId,
    pub name: Option<String>,
    pub description: Option<String>,
    pub context_length: Option<u64>,
    // TODO: add provider information to the model
    pub tools_supported: Option<bool>,
    /// Whether the model supports parallel tool calls
    pub supports_parallel_tool_calls: Option<bool>,
    /// Whether the model supports reasoning
    pub supports_reasoning: Option<bool>,
    /// Input modalities supported by the model (defaults to text-only)
    #[serde(default = "default_input_modalities")]
    pub input_modalities: Vec<InputModality>,
    /// Whether the model honours the OpenAI Responses-API `text.verbosity`
    /// control. When `Some(false)`, the request builder must not send
    /// `text.verbosity` even if the user / agent has it set; when `Some(true)`
    /// or `None`, the field is sent. Mirrors upstream `openai/codex`'s
    /// `support_verbosity` flag.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub support_verbosity: Option<bool>,
    /// Default verbosity to send when the user / agent has not pinned a
    /// value. Mirrors upstream `openai/codex`'s `default_verbosity` per-model
    /// metadata. Most gpt-5.x models default to `low`; `gpt-5.4-mini`
    /// defaults to `medium`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_verbosity: Option<Verbosity>,
    /// Default reasoning effort to send when the user / agent has not pinned
    /// a value. Mirrors upstream `openai/codex`'s `default_reasoning_level`
    /// per-model metadata. Reasoning-capable Codex models typically default
    /// to `medium`; the larger `gpt-5.4` family defaults to `high`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_reasoning_level: Option<Effort>,
    /// When `Some(true)`, the OpenAI Responses provider prefers the
    /// WebSocket transport for this model regardless of the global config
    /// flag. When `Some(false)`, it forces HTTP/SSE for this model even
    /// when the global flag would otherwise enable WebSockets. When
    /// `None` (the default) the global `openai_responses_websocket`
    /// config flag decides. Mirrors upstream `openai/codex`'s per-model
    /// `prefer_websockets` metadata.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prefer_websockets: Option<bool>,
}

#[derive(Default, Debug, Clone, Serialize, Deserialize)]
pub struct Parameters {
    pub tool_supported: bool,
}

impl Parameters {
    pub fn new(tool_supported: bool) -> Self {
        Self { tool_supported }
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize, Hash, Eq, Display, JsonSchema)]
#[serde(transparent)]
pub struct ModelId(String);

impl ModelId {
    pub fn new<T: Into<String>>(id: T) -> Self {
        Self(id.into())
    }
}

impl From<String> for ModelId {
    fn from(value: String) -> Self {
        ModelId(value)
    }
}

impl From<&str> for ModelId {
    fn from(value: &str) -> Self {
        ModelId(value.to_string())
    }
}

impl ModelId {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::str::FromStr for ModelId {
    type Err = std::convert::Infallible;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Ok(ModelId(s.to_string()))
    }
}
