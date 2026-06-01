use std::sync::Arc;

use anyhow::Result;
use chrono::Local;
use forge_config::ForgeConfig;
use forge_domain::*;
use forge_stream::MpscStream;

use crate::apply_tunable_parameters::ApplyTunableParameters;
use crate::changed_files::ChangedFiles;
use crate::dto::ToolsOverview;
use crate::hooks::{
    CompactionHandler, DoomLoopDetector, PendingTodosHandler, ReadWithoutWriteDetector,
    TitleGenerationHandler, TracingHandler,
};
use crate::init_conversation_metrics::InitConversationMetrics;
use crate::orch::Orchestrator;
use crate::services::{AgentRegistry, CustomInstructionsService, ProviderAuthService};
use crate::set_conversation_id::SetConversationId;
use crate::system_prompt::SystemPrompt;
use crate::tool_registry::ToolRegistry;
use crate::tool_resolver::ToolResolver;
use crate::user_prompt::UserPromptGenerator;
use crate::{
    AgentExt, AgentProviderResolver, ConversationService, EnvironmentInfra, FileDiscoveryService,
    ProviderService, Services,
};

/// Builds a [`TemplateConfig`] from a [`ForgeConfig`].
///
/// Converts the configuration-layer field names into the domain-layer struct
/// expected by [`SystemContext`] for tool description template rendering.
pub(crate) fn build_template_config(config: &ForgeConfig) -> forge_domain::TemplateConfig {
    forge_domain::TemplateConfig {
        max_read_size: config.max_read_lines as usize,
        max_line_length: config.max_line_chars,
        max_image_size: config.max_image_size_bytes as usize,
        stdout_max_prefix_length: config.max_stdout_prefix_lines,
        stdout_max_suffix_length: config.max_stdout_suffix_lines,
        stdout_max_line_length: config.max_stdout_line_chars,
    }
}

/// ForgeApp handles the core chat functionality by orchestrating various
/// services. It encapsulates the complex logic previously contained in the
/// ForgeAPI chat method.
pub struct ForgeApp<S> {
    services: Arc<S>,
    tool_registry: ToolRegistry<S>,
    /// Optional sidecar that records every tool call into `trajectory_events`
    /// for /trace + offline debugging. Built at the API layer (which has the
    /// concrete TrajectoryRepo in scope) and threaded through to the
    /// orchestrator so the bound doesn't have to live on `S`.
    trajectory_recorder: Option<Arc<crate::TrajectoryRecorder>>,
    /// Raw trajectory backend used by `AgentExecutor` to build *child*
    /// recorders when subagents are dispatched (issue #33). Set alongside
    /// `trajectory_recorder` by the API layer.
    trajectory_repo: Option<Arc<dyn crate::TrajectoryRepo>>,
    /// Optional live-event broadcast hub. Threaded into child recorders so
    /// subscribers see every event regardless of dispatch depth. Mirrors
    /// `trajectory_repo` for the streaming side of recording (issue #39).
    trajectory_hub: Option<crate::TrajectoryHub>,
}

impl<S: Services + EnvironmentInfra<Config = forge_config::ForgeConfig>> ForgeApp<S> {
    /// Creates a new ForgeApp instance with the provided services.
    pub fn new(services: Arc<S>) -> Self {
        Self {
            tool_registry: ToolRegistry::new(services.clone()),
            services,
            trajectory_recorder: None,
            trajectory_repo: None,
            trajectory_hub: None,
        }
    }

    /// Attach a trajectory recorder. Builder-style; returns self so the
    /// caller can chain. Pass `None` (or skip the call) to disable recording.
    #[must_use]
    pub fn with_trajectory_recorder(
        mut self,
        recorder: Option<Arc<crate::TrajectoryRecorder>>,
    ) -> Self {
        self.trajectory_recorder = recorder;
        self
    }

    /// Attach the raw trajectory backend so subagent dispatches can build
    /// their own child recorders. Builder-style. Mirrors
    /// `with_trajectory_recorder` and is typically set in the same chain.
    /// Threaded through to the embedded `ToolRegistry`'s `AgentExecutor`
    /// so the wiring happens at construction time without adding a
    /// `TrajectoryRepo` bound to `S`. See issue #33.
    #[must_use]
    pub fn with_trajectory_repo(
        mut self,
        repo: Option<Arc<dyn crate::TrajectoryRepo>>,
    ) -> Self {
        self.trajectory_repo = repo.clone();
        self.tool_registry = self.tool_registry.with_trajectory_repo(repo);
        self
    }

    /// Attach the live-event broadcast hub so child-agent dispatches share
    /// the same subscriber fan-out as the parent. Threaded through to the
    /// embedded `ToolRegistry`'s `AgentExecutor` (mirrors
    /// `with_trajectory_repo`). Issue #39.
    #[must_use]
    pub fn with_trajectory_hub(mut self, hub: Option<crate::TrajectoryHub>) -> Self {
        self.trajectory_hub = hub.clone();
        self.tool_registry = self.tool_registry.with_trajectory_hub(hub);
        self
    }

    /// Executes a chat request and returns a stream of responses.
    /// This method contains the core chat logic extracted from ForgeAPI.
    pub async fn chat(
        &self,
        agent_id: AgentId,
        chat: ChatRequest,
    ) -> Result<MpscStream<Result<ChatResponse, anyhow::Error>>> {
        let services = self.services.clone();

        // Get the conversation for the chat request
        let conversation = services
            .find_conversation(&chat.conversation_id)
            .await?
            .ok_or_else(|| forge_domain::Error::ConversationNotFound(chat.conversation_id))?;

        // Discover files using the discovery service
        let forge_config = self.services.get_config()?;
        let environment = services.get_environment();

        let files = services.list_current_directory().await?;

        let custom_instructions = services.get_custom_instructions().await;

        // Prepare agents with user configuration
        let agent_provider_resolver = AgentProviderResolver::new(services.clone());

        // Get agent and apply workflow config
        let agent = self
            .services
            .get_agent(&agent_id)
            .await?
            .ok_or(crate::Error::AgentNotFound(agent_id.clone()))?
            .apply_config(&forge_config)
            .set_compact_model_if_none();

        let agent_provider = agent_provider_resolver
            .get_provider(Some(agent.id.clone()))
            .await?;
        let agent_provider = self
            .services
            .provider_auth_service()
            .refresh_provider_credential(agent_provider)
            .await?;

        let models = services.models(agent_provider).await?;

        // Apply per-request model override (e.g. from TaskInput.model). The
        // override is only accepted when the model belongs to the agent's
        // already-authenticated provider — i.e. it appears in `models`.
        // Unknown / cross-provider models are rejected with a clear error
        // listing the authenticated alternatives.
        let agent = if let Some(override_id) = chat.model_override.clone() {
            if !models.iter().any(|m| m.id == override_id) {
                let available: Vec<String> =
                    models.iter().map(|m| m.id.as_str().to_string()).collect();
                anyhow::bail!(
                    "model '{}' is not available on the agent's authenticated provider; \
                     authenticated models for this agent: {}",
                    override_id.as_str(),
                    available.join(", ")
                );
            }
            agent.model(override_id)
        } else {
            agent
        };

        // Per-request agent overrides carried on the ChatRequest (SDK only).
        // Every field defaults to `None`, and the CLI/REPL builds its
        // ChatRequest via `ChatRequest::new`, which never sets them — so the
        // default agent behaviour is byte-for-byte unchanged. Applied after the
        // model override so an SDK caller can reshape the agent for a single
        // chat without touching on-disk config or the active agent.
        let agent = match chat.system_prompt_override.clone() {
            Some(prompt) => agent.system_prompt(Template::new(prompt)),
            None => agent,
        };
        let agent = match chat.custom_rules_override.clone() {
            Some(rules) => agent.custom_rules(rules),
            None => agent,
        };
        let agent = match chat.temperature_override {
            Some(value) => agent.temperature(
                Temperature::new(value)
                    .map_err(|e| anyhow::anyhow!("invalid temperature_override: {e}"))?,
            ),
            None => agent,
        };
        let agent = match chat.response_format.clone() {
            Some(rf) => agent.response_format(rf),
            None => agent,
        };

        let selected_model = models.iter().find(|model| model.id == agent.model);
        let agent = agent.compaction_threshold(selected_model);
        let agent = hydrate_verbosity_from_model(agent, selected_model);
        let agent = hydrate_reasoning_from_model(agent, selected_model);

        // Record the spawn diagnostic: this captures both what the caller
        // requested (Task-tool override, if any) and what the orchestrator
        // ended up using, so /trace tells the model-id-vs-display story end
        // to end. Best-effort — see TrajectoryRecorder::persist.
        //
        // `agent_version` is a stable hash of the agent's system_prompt
        // template — the actual content that determines run-time behaviour.
        // Editing forge.md produces a new hash; identical-content edits
        // produce the same hash, so a rollup query can group runs by
        // *behaviourally distinct* variants rather than by agent_id alone.
        let agent_version = agent.system_prompt.as_ref().map(|tpl| {
            use sha2::{Digest, Sha256};
            let mut hasher = Sha256::new();
            hasher.update(tpl.template.as_bytes());
            // Truncate to 16 hex chars — collision probability is negligible
            // at our scale and the short prefix is human-readable in /trace.
            let digest = hasher.finalize();
            let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
            format!("sha256:{}", &hex[..16])
        });
        if let Some(recorder) = self.trajectory_recorder.as_ref() {
            recorder
                .record_agent_run(
                    chat.model_override
                        .as_ref()
                        .map(|m| m.as_str().to_string()),
                    agent.model.as_str().to_string(),
                    agent_version,
                )
                .await;
        }

        // Get system and mcp tool definitions and resolve them for the agent
        let all_tool_definitions = self.tool_registry.list().await?;
        let tool_resolver = ToolResolver::new(all_tool_definitions);
        let tool_definitions: Vec<ToolDefinition> =
            tool_resolver.resolve(&agent).into_iter().cloned().collect();
        let max_tool_failure_per_turn = agent.max_tool_failure_per_turn.unwrap_or(3);

        let current_time = Local::now();

        // Insert system prompt
        let conversation =
            SystemPrompt::new(self.services.clone(), environment.clone(), agent.clone())
                .custom_instructions(custom_instructions.clone())
                .tool_definitions(tool_definitions.clone())
                .models(models.clone())
                .files(files.clone())
                .max_extensions(forge_config.max_extensions)
                .template_config(build_template_config(&forge_config))
                .add_system_message(conversation)
                .await?;

        // Insert user prompt
        let conversation = UserPromptGenerator::new(
            self.services.clone(),
            agent.clone(),
            chat.event.clone(),
            current_time,
        )
        .add_user_prompt(conversation)
        .await?;

        // Detect and render externally changed files notification
        let conversation = ChangedFiles::new(services.clone(), agent.clone())
            .update_file_stats(conversation)
            .await;

        let conversation = InitConversationMetrics::new(current_time).apply(conversation);
        let conversation = ApplyTunableParameters::new(agent.clone(), tool_definitions.clone())
            .apply(conversation);
        let conversation = SetConversationId.apply(conversation);

        // Create the orchestrator with all necessary dependencies
        let tracing_handler = TracingHandler::new();
        let title_handler =
            TitleGenerationHandler::with_enabled(services.clone(), forge_config.generate_titles);

        // Build the on_end hook, conditionally adding PendingTodosHandler based on
        // config. The reminder cap is wired to `max_end_hook_rearms` so a
        // single knob bounds both the orchestrator's re-arm count and the
        // number of pending-todo reminders the handler is willing to inject —
        // they describe the same loop from two ends.
        let on_end_hook = if forge_config.verify_todos {
            let pending_todos_handler = match forge_config.max_end_hook_rearms {
                Some(cap) => PendingTodosHandler::with_max_reminders(cap),
                None => PendingTodosHandler::new(),
            };
            tracing_handler
                .clone()
                .and(title_handler.clone())
                .and(pending_todos_handler)
        } else {
            tracing_handler.clone().and(title_handler.clone())
        };

        let hook = Hook::default()
            .on_start(tracing_handler.clone().and(title_handler))
            .on_request(
                tracing_handler
                    .clone()
                    .and(DoomLoopDetector::default())
                    .and(ReadWithoutWriteDetector::default())
                    .and(CompactionHandler::new(agent.clone(), environment.clone())),
            )
            .on_response(
                tracing_handler
                    .clone()
                    .and(CompactionHandler::new(agent.clone(), environment.clone())),
            )
            .on_toolcall_start(tracing_handler.clone())
            .on_toolcall_end(tracing_handler)
            .on_end(on_end_hook);

        // Pass the (optional) trajectory recorder through to the orchestrator.
        // The actual construction happens at the API layer where the concrete
        // TrajectoryRepo is in scope; ForgeApp just shuttles it.
        let orch = Orchestrator::new(
            services.clone(),
            conversation,
            agent,
            self.services.get_config()?,
        )
        .error_tracker(ToolErrorTracker::new(max_tool_failure_per_turn))
        .tool_definitions(tool_definitions)
        .models(models)
        .hook(Arc::new(hook))
        .trajectory_recorder(self.trajectory_recorder.clone());
        // Create and return the stream
        let stream = MpscStream::spawn(
            |tx: tokio::sync::mpsc::Sender<Result<ChatResponse, anyhow::Error>>| {
                async move {
                    // Execute dispatch and always save conversation afterwards
                    let mut orch = orch.sender(tx.clone());
                    let dispatch_result = orch.run().await;

                    // Always save conversation using get_conversation()
                    let conversation = orch.get_conversation().clone();
                    let save_result = services.upsert_conversation(conversation).await;

                    // Send any error to the stream (prioritize dispatch error over save error)
                    #[allow(clippy::collapsible_if)]
                    if let Some(err) = dispatch_result.err().or(save_result.err()) {
                        if let Err(e) = tx.send(Err(err)).await {
                            tracing::error!("Failed to send error to stream: {}", e);
                        }
                    }
                }
            },
        );

        Ok(stream)
    }

    /// Compacts the context of the main agent for the given conversation and
    /// persists it. Returns metrics about the compaction (original vs.
    /// compacted tokens and messages).
    pub async fn compact_conversation(
        &self,
        active_agent_id: AgentId,
        conversation_id: &ConversationId,
    ) -> Result<CompactionResult> {
        use crate::compact::Compactor;

        // Get the conversation
        let mut conversation = self
            .services
            .find_conversation(conversation_id)
            .await?
            .ok_or_else(|| forge_domain::Error::ConversationNotFound(*conversation_id))?;

        // Get the context from the conversation
        let context = match conversation.context.as_ref() {
            Some(context) => context.clone(),
            None => {
                // No context to compact, return zero metrics
                return Ok(CompactionResult::new(0, 0, 0, 0));
            }
        };

        // Calculate original metrics
        let original_messages = context.messages.len();
        let original_token_count = *context.token_count();

        let forge_config = self.services.get_config()?;

        // Get agent and apply workflow config
        let agent = self.services.get_agent(&active_agent_id).await?;

        let Some(agent) = agent else {
            return Ok(CompactionResult::new(
                original_token_count,
                0,
                original_messages,
                0,
            ));
        };

        // Get compact config from the agent
        let compact = agent
            .apply_config(&forge_config)
            .set_compact_model_if_none()
            .compact;

        // Apply compaction using the Compactor
        let environment = self.services.get_environment();
        let compacted_context = Compactor::new(compact, environment).compact(context, true)?;

        let compacted_messages = compacted_context.messages.len();
        let compacted_tokens = *compacted_context.token_count();

        // Update the conversation with the compacted context
        conversation.context = Some(compacted_context);

        // Save the updated conversation
        self.services.upsert_conversation(conversation).await?;

        Ok(CompactionResult::new(
            original_token_count,
            compacted_tokens,
            original_messages,
            compacted_messages,
        ))
    }

    pub async fn list_tools(&self) -> Result<ToolsOverview> {
        self.tool_registry.tools_overview().await
    }

    /// Gets available models for the default provider with automatic credential
    /// refresh.
    pub async fn get_models(&self) -> Result<Vec<Model>> {
        let agent_provider_resolver = AgentProviderResolver::new(self.services.clone());
        let provider = agent_provider_resolver.get_provider(None).await?;
        let provider = self
            .services
            .provider_auth_service()
            .refresh_provider_credential(provider)
            .await?;

        self.services.models(provider).await
    }

    /// Gets available models from all configured providers concurrently.
    ///
    /// Returns a list of `ProviderModels` for each configured provider that
    /// successfully returned models. If every configured provider fails (e.g.
    /// due to an invalid API key), the first error encountered is returned so
    /// the caller receives the real underlying cause rather than an empty list.
    pub async fn get_all_provider_models(&self) -> Result<Vec<ProviderModels>> {
        let all_providers = self.services.get_all_providers().await?;

        // Build one future per configured provider, preserving the error on failure.
        let futures: Vec<_> = all_providers
            .into_iter()
            .filter_map(|any_provider| any_provider.into_configured())
            .map(|provider| {
                let provider_id = provider.id.clone();
                let services = self.services.clone();
                async move {
                    let result: Result<ProviderModels> = async {
                        let refreshed = services
                            .provider_auth_service()
                            .refresh_provider_credential(provider)
                            .await?;
                        let models = services.models(refreshed).await?;
                        Ok(ProviderModels { provider_id, models })
                    }
                    .await;
                    result
                }
            })
            .collect();

        // Execute all provider fetches concurrently.
        futures::future::join_all(futures)
            .await
            .into_iter()
            .collect::<anyhow::Result<Vec<_>>>()
    }
}

/// Hydrates `agent.verbosity` from the selected model's per-model default.
///
/// Mirrors upstream `openai/codex`'s
/// `verbosity = self.state.model_verbosity.or(model_info.default_verbosity)`
/// pattern with the same `support_verbosity` gate. Precedence:
///
/// 1. `agent.verbosity` — already pinned by `ApplyConfig` if the user or
///    agent set it explicitly.
/// 2. `selected_model.default_verbosity` — applied by this function when the
///    agent left it unset.
/// 3. `None` — the request builder will omit `text.verbosity` entirely.
///
/// A model that explicitly sets `support_verbosity: false` strips any
/// pinned verbosity so we don't ship an ignored field. We log a warning so
/// users notice the discrepancy. `None` for `support_verbosity` (i.e. the
/// model didn't say either way) is treated as "supported" — this preserves
/// existing behaviour for non-Codex models that never carried this metadata.
fn hydrate_verbosity_from_model(
    mut agent: forge_domain::Agent,
    selected_model: Option<&forge_domain::Model>,
) -> forge_domain::Agent {
    if let Some(model) = selected_model {
        if model.support_verbosity == Some(false) {
            if agent.verbosity.is_some() {
                tracing::warn!(
                    model = %agent.model.as_str(),
                    "verbosity is set but ignored: model.support_verbosity = false"
                );
                agent.verbosity = None;
            }
        } else if agent.verbosity.is_none() {
            agent.verbosity = model.default_verbosity;
        }
    }
    agent
}

/// Hydrates `agent.reasoning.effort` from `selected_model.default_reasoning_level`
/// when the user / agent has not pinned a value, mirroring `hydrate_verbosity_from_model`.
///
/// Resolution order (matches upstream `openai/codex` — agent overrides model
/// default):
/// 1. `agent.reasoning.effort` — kept as-is when set explicitly.
/// 2. `selected_model.default_reasoning_level` — applied when the agent
///    leaves `effort` unset.
/// 3. `None` — request builder falls back to global config or omits the
///    field entirely.
///
/// A model whose `supports_reasoning == Some(false)` is left alone — we
/// never up-promote a non-reasoning model into a reasoning request.
fn hydrate_reasoning_from_model(
    mut agent: forge_domain::Agent,
    selected_model: Option<&forge_domain::Model>,
) -> forge_domain::Agent {
    let Some(model) = selected_model else {
        return agent;
    };
    let Some(default_effort) = model.default_reasoning_level.clone() else {
        return agent;
    };
    if model.supports_reasoning == Some(false) {
        return agent;
    }
    let mut reasoning = agent.reasoning.unwrap_or_default();
    if reasoning.effort.is_none() {
        reasoning.effort = Some(default_effort);
    }
    agent.reasoning = Some(reasoning);
    agent
}

#[cfg(test)]
mod hydrate_verbosity_tests {
    use forge_domain::{Agent, AgentId, InputModality, Model, ModelId, ProviderId, Verbosity};
    use pretty_assertions::assert_eq;

    use super::hydrate_verbosity_from_model;

    fn fixture_agent() -> Agent {
        Agent::new(
            AgentId::new("test"),
            ProviderId::CODEX,
            ModelId::new("gpt-5.4"),
        )
    }

    fn fixture_model(
        id: &str,
        support_verbosity: Option<bool>,
        default_verbosity: Option<Verbosity>,
    ) -> Model {
        Model {
            id: ModelId::new(id),
            name: None,
            description: None,
            context_length: None,
            tools_supported: None,
            supports_parallel_tool_calls: None,
            supports_reasoning: None,
            input_modalities: vec![InputModality::Text],
            support_verbosity,
            default_verbosity,
            default_reasoning_level: None,
            prefer_websockets: None,
        }
    }

    /// When the agent has no verbosity pinned and the model has a default,
    /// the default flows onto the agent.
    #[test]
    fn test_hydrate_applies_model_default_when_agent_has_none() {
        let model = fixture_model("gpt-5.4", Some(true), Some(Verbosity::Low));

        let actual = hydrate_verbosity_from_model(fixture_agent(), Some(&model)).verbosity;

        let expected = Some(Verbosity::Low);
        assert_eq!(actual, expected);
    }

    /// User / agent precedence: if the agent already has a verbosity pinned
    /// (typically from `ApplyConfig` or a per-agent override), the model's
    /// default does not overwrite it.
    #[test]
    fn test_hydrate_preserves_agent_pinned_verbosity_over_model_default() {
        let model = fixture_model("gpt-5.4-mini", Some(true), Some(Verbosity::Medium));
        let agent = fixture_agent().verbosity(Verbosity::High);

        let actual = hydrate_verbosity_from_model(agent, Some(&model)).verbosity;

        let expected = Some(Verbosity::High);
        assert_eq!(actual, expected);
    }

    /// `support_verbosity: false` strips any pinned verbosity so we don't
    /// ship a field the model would ignore.
    #[test]
    fn test_hydrate_strips_verbosity_when_model_does_not_support_it() {
        let model = fixture_model("legacy-model", Some(false), None);
        let agent = fixture_agent().verbosity(Verbosity::Low);

        let actual = hydrate_verbosity_from_model(agent, Some(&model)).verbosity;

        assert_eq!(actual, None);
    }

    /// `support_verbosity: None` is treated as "supported" — preserves prior
    /// behaviour for models that never carried this metadata.
    #[test]
    fn test_hydrate_treats_unknown_support_as_supported() {
        let model = fixture_model("indifferent-model", None, None);
        let agent = fixture_agent().verbosity(Verbosity::Low);

        let actual = hydrate_verbosity_from_model(agent, Some(&model)).verbosity;

        // No model default to fall back to, but the user-pinned value stays.
        assert_eq!(actual, Some(Verbosity::Low));
    }

    /// When the model isn't found in the provider's catalog, hydration is a
    /// no-op — whatever the agent had stays.
    #[test]
    fn test_hydrate_no_op_when_model_not_found() {
        let agent = fixture_agent().verbosity(Verbosity::Medium);

        let actual = hydrate_verbosity_from_model(agent, None).verbosity;

        assert_eq!(actual, Some(Verbosity::Medium));
    }

    /// When neither side has a verbosity, the result is `None` — the request
    /// builder will omit `text.verbosity` entirely.
    #[test]
    fn test_hydrate_remains_none_when_neither_agent_nor_model_specifies() {
        let model = fixture_model("blank-model", Some(true), None);

        let actual = hydrate_verbosity_from_model(fixture_agent(), Some(&model)).verbosity;

        assert_eq!(actual, None);
    }
}

#[cfg(test)]
mod hydrate_reasoning_tests {
    use forge_domain::{
        Agent, AgentId, Effort, InputModality, Model, ModelId, ProviderId, ReasoningConfig,
    };
    use pretty_assertions::assert_eq;

    use super::hydrate_reasoning_from_model;

    fn fixture_agent() -> Agent {
        Agent::new(
            AgentId::new("test"),
            ProviderId::CODEX,
            ModelId::new("gpt-5.4"),
        )
    }

    fn fixture_model(
        id: &str,
        supports_reasoning: Option<bool>,
        default_reasoning_level: Option<Effort>,
    ) -> Model {
        Model {
            id: ModelId::new(id),
            name: None,
            description: None,
            context_length: None,
            tools_supported: None,
            supports_parallel_tool_calls: None,
            supports_reasoning,
            input_modalities: vec![InputModality::Text],
            support_verbosity: None,
            default_verbosity: None,
            default_reasoning_level,
            prefer_websockets: None,
        }
    }

    /// Mirrors upstream codex: when the agent leaves `effort` unset and the
    /// model has a default, the default flows onto the agent's reasoning
    /// config.
    #[test]
    fn test_hydrate_applies_model_default_reasoning_when_agent_has_none() {
        let model = fixture_model("gpt-5.4", Some(true), Some(Effort::High));

        let actual = hydrate_reasoning_from_model(fixture_agent(), Some(&model))
            .reasoning
            .and_then(|r| r.effort);

        assert_eq!(actual, Some(Effort::High));
    }

    /// User / agent precedence: an explicitly-pinned reasoning effort takes
    /// priority over the model's default.
    #[test]
    fn test_hydrate_preserves_agent_pinned_reasoning_over_model_default() {
        let model = fixture_model("gpt-5.4", Some(true), Some(Effort::High));
        let agent =
            fixture_agent().reasoning(ReasoningConfig::default().effort(Effort::Minimal));

        let actual = hydrate_reasoning_from_model(agent, Some(&model))
            .reasoning
            .and_then(|r| r.effort);

        assert_eq!(actual, Some(Effort::Minimal));
    }

    /// `supports_reasoning: false` is a hard opt-out — never up-promote a
    /// non-reasoning model into a reasoning request even if metadata
    /// claims a default effort.
    #[test]
    fn test_hydrate_no_op_when_model_does_not_support_reasoning() {
        let model = fixture_model("legacy", Some(false), Some(Effort::High));

        let actual = hydrate_reasoning_from_model(fixture_agent(), Some(&model))
            .reasoning
            .and_then(|r| r.effort);

        assert_eq!(actual, None);
    }

    /// Without a model default the function is a no-op (the request builder
    /// will fall back to whatever ReasoningConfig the agent had, including
    /// `None`).
    #[test]
    fn test_hydrate_no_op_when_model_lacks_default() {
        let model = fixture_model("indifferent", Some(true), None);

        let actual = hydrate_reasoning_from_model(fixture_agent(), Some(&model))
            .reasoning
            .and_then(|r| r.effort);

        assert_eq!(actual, None);
    }

    /// When the model isn't found in the provider's catalog, hydration is a
    /// no-op — whatever the agent had stays.
    #[test]
    fn test_hydrate_reasoning_no_op_when_model_not_found() {
        let agent = fixture_agent().reasoning(ReasoningConfig::default().effort(Effort::Low));

        let actual = hydrate_reasoning_from_model(agent, None)
            .reasoning
            .and_then(|r| r.effort);

        assert_eq!(actual, Some(Effort::Low));
    }
}
