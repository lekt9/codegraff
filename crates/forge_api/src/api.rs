use std::path::PathBuf;

use anyhow::Result;
use forge_app::dto::ToolsOverview;
use forge_app::{User, UserUsage};
use forge_domain::{
    AgentId, Effort, ModelId, PendingNudge, ProviderModels, TrajectoryEvent,
    TrajectorySubscribeError, UserFact,
};
use forge_stream::MpscStream;
use futures::stream::BoxStream;
use url::Url;

use crate::*;

#[async_trait::async_trait]
pub trait API: Sync + Send {
    /// Provides a list of files in the current working directory for auto
    /// completion
    async fn discover(&self) -> Result<Vec<crate::File>>;

    /// Provides information about the tools available in the current
    /// environment
    async fn get_tools(&self) -> anyhow::Result<ToolsOverview>;

    /// Provides a list of models available in the current environment
    async fn get_models(&self) -> Result<Vec<Model>>;

    /// Provides models from all configured providers. Providers that
    /// successfully return models are included in the result. If every
    /// configured provider fails (e.g. due to an invalid API key), the
    /// first error is returned so the caller sees the real underlying cause
    /// rather than an empty list.
    async fn get_all_provider_models(&self) -> Result<Vec<ProviderModels>>;

    /// Provides a list of agents available in the current environment
    async fn get_agents(&self) -> Result<Vec<Agent>>;

    /// Provides lightweight metadata for all agents without requiring a
    /// configured provider or model
    async fn get_agent_infos(&self) -> Result<Vec<AgentInfo>>;

    /// Provides a list of providers available in the current environment
    async fn get_providers(&self) -> Result<Vec<AnyProvider>>;

    /// Gets a provider by ID
    async fn get_provider(&self, id: &ProviderId) -> Result<AnyProvider>;

    /// Executes a chat request and returns a stream of responses
    async fn chat(&self, chat: ChatRequest) -> Result<MpscStream<Result<ChatResponse>>>;

    /// Commits changes with an AI-generated commit message
    async fn commit(
        &self,
        preview: bool,
        max_diff_size: Option<usize>,
        diff: Option<String>,
        additional_context: Option<String>,
    ) -> Result<forge_app::CommitResult>;

    /// Returns the current environment
    fn environment(&self) -> Environment;

    /// Adds a new conversation to the conversation store
    async fn upsert_conversation(&self, conversation: Conversation) -> Result<()>;

    /// Returns the conversation with the given ID
    async fn conversation(&self, conversation_id: &ConversationId) -> Result<Option<Conversation>>;

    /// Lists all conversations for the active workspace
    async fn get_conversations(&self, limit: Option<usize>) -> Result<Vec<Conversation>>;

    /// Finds the last active conversation for the current workspace
    async fn last_conversation(&self) -> Result<Option<Conversation>>;

    /// Lists trajectory events for a conversation, ordered by `seq` ascending.
    /// Returns an empty Vec when nothing has been recorded yet — recording is
    /// always on but only writes when a tool call fires.
    async fn list_trajectory(
        &self,
        conversation_id: &ConversationId,
    ) -> Result<Vec<TrajectoryEvent>>;

    /// Subscribes to live trajectory events.
    ///
    /// Returns a stream that yields each [`TrajectoryEvent`] persisted by
    /// the active session's recorders, including events from any subagent
    /// dispatches. When `conversation_id` is `Some`, only events tagged
    /// with that conversation pass through; otherwise every event flows
    /// (useful for telemetry sinks observing the whole process).
    ///
    /// Subscribers that fall behind receive a [`Result::Err`] carrying
    /// [`forge_domain::TrajectorySubscribeError::Lagged`] and then
    /// continue from the head — they never silently miss events without
    /// being told. Dropping the stream cancels the underlying broadcast
    /// receiver cleanly with no leaked tokio tasks.
    ///
    /// Implementation note: backed by a `tokio::sync::broadcast` channel
    /// whose sender lives on the `ForgeAPI` for the process lifetime, so
    /// this API never returns `Err` for "no live recorder" — it just
    /// blocks until the first event lands.
    async fn subscribe_trajectory(
        &self,
        conversation_id: Option<ConversationId>,
    ) -> Result<BoxStream<'static, Result<TrajectoryEvent, TrajectorySubscribeError>>>;

    /// Returns every persisted user-profile fact ordered by `updated_at`
    /// descending. Backed by the `user_facts` SQLite table; empty vec
    /// when nothing has been recorded yet (issue #38).
    async fn list_user_facts(&self) -> Result<Vec<UserFact>>;

    /// Looks up the fact for `key`. `None` when no fact is persisted —
    /// callers should not have to distinguish missing keys from errors.
    async fn get_user_fact(&self, key: &str) -> Result<Option<UserFact>>;

    /// Inserts or replaces the fact keyed on `fact.key`. The repo stamps
    /// `updated_at` with the current wall-clock millisecond, so the value
    /// passed in via [`forge_domain::UserFact::new`] is overwritten with
    /// the canonical post-write timestamp.
    async fn upsert_user_fact(&self, fact: UserFact) -> Result<()>;

    /// Removes the fact keyed on `key`. Returns `Ok(true)` when a row was
    /// deleted, `Ok(false)` when nothing matched (idempotent).
    async fn delete_user_fact(&self, key: &str) -> Result<bool>;

    /// Enqueues a pending nudge to be drained at the start of the next
    /// user turn for `nudge.conversation_id`. Returns the assigned row
    /// id. Issue #37.
    async fn enqueue_nudge(&self, nudge: PendingNudge) -> Result<i32>;

    /// Lists every nudge for `conversation_id`, consumed or not, in
    /// reverse-chronological order. Used for inspection / debug — the
    /// hot drain path is internal to the orchestrator (`next_unconsumed`).
    async fn list_nudges(&self, conversation_id: &ConversationId) -> Result<Vec<PendingNudge>>;

    /// Permanently deletes a conversation
    ///
    /// # Arguments
    /// * `conversation_id` - The ID of the conversation to delete
    ///
    /// # Errors
    /// Returns an error if the operation fails
    async fn delete_conversation(&self, conversation_id: &ConversationId) -> Result<()>;

    /// Renames a conversation by setting its title
    ///
    /// # Arguments
    /// * `conversation_id` - The ID of the conversation to rename
    /// * `title` - The new title for the conversation
    ///
    /// # Errors
    /// Returns an error if the conversation is not found or the operation fails
    async fn rename_conversation(
        &self,
        conversation_id: &ConversationId,
        title: String,
    ) -> Result<()>;

    /// Compacts the context of the main agent for the given conversation and
    /// persists it. Returns metrics about the compaction (original vs.
    /// compacted tokens and messages).
    async fn compact_conversation(
        &self,
        conversation_id: &ConversationId,
    ) -> Result<CompactionResult>;

    /// Executes a shell command using the shell tool infrastructure
    async fn execute_shell_command(
        &self,
        command: &str,
        working_dir: PathBuf,
    ) -> Result<CommandOutput>;

    /// Executes the shell command on present stdio.
    async fn execute_shell_command_raw(&self, command: &str) -> Result<std::process::ExitStatus>;

    /// Reads and merges MCP configurations from all available configuration
    /// files This combines both user-level and local configurations with
    /// local taking precedence. If scope is provided, only loads from that
    /// specific scope.
    async fn read_mcp_config(&self, scope: Option<&Scope>) -> Result<McpConfig>;

    /// Writes the provided MCP configuration to disk at the specified scope
    /// The scope determines whether the configuration is written to user-level
    /// or local configuration User-level configuration is stored in the
    /// user's home directory Local configuration is stored in the current
    /// project directory
    async fn write_mcp_config(&self, scope: &Scope, config: &McpConfig) -> Result<()>;

    /// Retrieves the provider configuration for the specified agent
    async fn get_agent_provider(&self, agent_id: AgentId) -> anyhow::Result<Provider<Url>>;

    /// Gets the current session configuration (provider and model pair).
    ///
    /// Returns `None` when no session has been configured yet, allowing callers
    /// to distinguish between "not configured" and an actual error.
    async fn get_session_config(&self) -> Option<forge_domain::ModelConfig>;

    /// Retrieves the provider configuration for the default agent.
    ///
    /// Delegates to [`Self::get_session_config`] and resolves the provider.
    async fn get_default_provider(&self) -> anyhow::Result<Provider<Url>>;

    /// Best-effort eager Codex Responses WebSocket preconnect.
    ///
    /// Mirrors upstream `openai/codex`'s `preconnect_websocket`: when the
    /// active session is configured for the Codex provider AND the user has
    /// opted into `openai_responses_prewarm`, opens the WebSocket transport
    /// in advance so the first real turn skips the TLS handshake + WS
    /// upgrade latency. For any other provider / configuration this is a
    /// no-op that resolves immediately.
    ///
    /// Intended to be called from the TUI startup path as a fire-and-forget
    /// `tokio::spawn` right after `init_conversation` returns. The method
    /// itself never panics; any failure is logged inside the repository
    /// layer.
    ///
    /// # Errors
    /// Returns the error from default-provider resolution if no session is
    /// configured yet. Callers should silently drop this — preconnect is
    /// purely an optimization.
    async fn preconnect_codex_websocket(
        &self,
        conversation_id: &ConversationId,
    ) -> anyhow::Result<()>;

    /// Applies one or more configuration mutations atomically.
    ///
    /// Each operation in `ops` is applied in order and persisted as a single
    /// atomic write. Use [`forge_domain::ConfigOperation`] variants to describe
    /// each mutation. Provider and model changes also invalidate the agent
    /// cache so the next request picks up the updated configuration.
    async fn update_config(&self, ops: Vec<forge_domain::ConfigOperation>) -> anyhow::Result<()>;

    /// Retrieves information about the currently authenticated user
    async fn user_info(&self) -> anyhow::Result<Option<User>>;

    /// Retrieves usage statistics for the currently authenticated user
    async fn user_usage(&self) -> anyhow::Result<Option<UserUsage>>;

    /// Gets the currently operating agent
    async fn get_active_agent(&self) -> Option<AgentId>;

    /// Sets the active agent
    async fn set_active_agent(&self, agent_id: AgentId) -> anyhow::Result<()>;

    /// Gets the model for the specified agent
    async fn get_agent_model(&self, agent_id: AgentId) -> Option<ModelId>;

    /// Gets the commit configuration (provider and model for commit message
    /// generation).
    async fn get_commit_config(&self) -> anyhow::Result<Option<forge_domain::ModelConfig>>;

    /// Gets the suggest configuration (provider and model for command
    /// suggestion generation).
    async fn get_suggest_config(&self) -> anyhow::Result<Option<forge_domain::ModelConfig>>;

    /// Gets the current reasoning effort setting.
    async fn get_reasoning_effort(&self) -> anyhow::Result<Option<Effort>>;

    /// Gets the current fast-mode flag (`/fast` Priority Processing toggle).
    async fn get_fast_mode(&self) -> anyhow::Result<Option<bool>>;

    /// Refresh MCP caches by fetching fresh data
    async fn reload_mcp(&self) -> Result<()>;

    /// Applies the interactive trust gate for any project-local MCP config.
    /// Servers are NOT connected here — connections remain lazy and happen on
    /// first tool use. Must be called once at startup.
    async fn init_mcp(&self) -> Result<()>;

    /// List of commands defined in .md file(s)
    async fn get_commands(&self) -> Result<Vec<Command>>;

    /// List of available skills
    async fn get_skills(&self) -> Result<Vec<Skill>>;

    /// Generate a shell command from natural language prompt
    async fn generate_command(&self, prompt: UserPrompt) -> Result<String>;

    /// Initiate provider auth flow
    async fn init_provider_auth(
        &self,
        provider_id: ProviderId,
        method: AuthMethod,
    ) -> Result<AuthContextRequest>;

    /// Complete provider authentication and save credentials
    async fn complete_provider_auth(
        &self,
        provider_id: ProviderId,
        context: AuthContextResponse,
        timeout: std::time::Duration,
    ) -> Result<()>;

    /// Remove provider credentials (logout)
    async fn remove_provider(&self, provider_id: &ProviderId) -> Result<()>;

    /// Sync a workspace directory for semantic search
    async fn sync_workspace(
        &self,
        path: PathBuf,
    ) -> Result<MpscStream<Result<forge_domain::SyncProgress>>>;

    /// Query the indexed workspace
    async fn query_workspace(
        &self,
        path: PathBuf,
        params: forge_domain::SearchParams<'_>,
    ) -> Result<Vec<forge_domain::Node>>;

    /// List all workspaces
    async fn list_workspaces(&self) -> Result<Vec<forge_domain::WorkspaceInfo>>;

    /// Get workspace information for a specific path
    async fn get_workspace_info(
        &self,
        path: PathBuf,
    ) -> Result<Option<forge_domain::WorkspaceInfo>>;

    /// Delete one or more workspaces in parallel
    async fn delete_workspaces(&self, workspace_ids: Vec<forge_domain::WorkspaceId>) -> Result<()>;

    /// Get sync status for all files in workspace
    async fn get_workspace_status(&self, path: PathBuf) -> Result<Vec<forge_domain::FileStatus>>;

    /// Hydrates the gRPC channel
    fn hydrate_channel(&self) -> Result<()>;

    /// Check if authentication credentials exist
    async fn is_authenticated(&self) -> Result<bool>;

    /// Create new authentication credentials
    async fn create_auth_credentials(&self) -> Result<forge_domain::WorkspaceAuth>;

    /// Initialize a new empty workspace
    async fn init_workspace(&self, path: PathBuf) -> Result<forge_domain::WorkspaceId>;

    /// Migrate environment variable-based credentials to file-based
    /// credentials. This is a one-time migration that runs only if the
    /// credentials file doesn't exist.
    async fn migrate_env_credentials(&self) -> Result<Option<forge_domain::MigrationResult>>;

    async fn generate_data(
        &self,
        data_parameters: DataGenerationParameters,
    ) -> Result<BoxStream<'static, Result<serde_json::Value, anyhow::Error>>>;

    /// Authenticate with an MCP server via OAuth flow
    async fn mcp_auth(&self, server_url: &str) -> Result<()>;

    /// Remove stored OAuth credentials for an MCP server (or all servers)
    async fn mcp_logout(&self, server_url: Option<&str>) -> Result<()>;

    /// Check the OAuth authentication status of an MCP server
    async fn mcp_auth_status(&self, server_url: &str) -> Result<String>;
}
