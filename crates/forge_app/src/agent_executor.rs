use std::sync::Arc;

use anyhow::Context;
use convert_case::{Case, Casing};
use forge_domain::{
    AgentId, ChatRequest, ChatResponse, ChatResponseContent, Conversation, ConversationId, Event,
    ModelId, TitleFormat, ToolCallContext, ToolDefinition, ToolName, ToolOutput,
};
use forge_template::Element;
use futures::StreamExt;
use tokio::sync::RwLock;

use crate::error::Error;
use crate::{
    AgentRegistry, ConversationService, EnvironmentInfra, Services, TrajectoryRecorder,
    TrajectoryRepo,
};
#[derive(Clone)]
pub struct AgentExecutor<S> {
    services: Arc<S>,
    pub tool_agents: Arc<RwLock<Option<Vec<ToolDefinition>>>>,
    /// Optional trajectory backend used to build a *child* recorder when a
    /// subagent is dispatched. Threaded in by `ForgeApp::with_trajectory_recorder`
    /// at the same time the parent's recorder is set, so we don't have to
    /// add a `TrajectoryRepo` trait bound to every callsite that constructs
    /// a `ToolRegistry`. `None` disables child recording (e.g. tests that
    /// don't care about telemetry).
    trajectory_repo: Option<Arc<dyn TrajectoryRepo>>,
    /// Optional live-event fan-out. When present, every child recorder
    /// constructed here is wired with a [`crate::TrajectoryHub`] sender so
    /// subagent events flow into the same broadcast the parent uses.
    /// Mirrors `trajectory_repo` for the streaming side of recording.
    trajectory_hub: Option<crate::TrajectoryHub>,
}

impl<S: Services + EnvironmentInfra<Config = forge_config::ForgeConfig>> AgentExecutor<S> {
    pub fn new(services: Arc<S>) -> Self {
        Self {
            services,
            tool_agents: Arc::new(RwLock::new(None)),
            trajectory_repo: None,
            trajectory_hub: None,
        }
    }

    /// Wires in the trajectory backend used to record child-agent runs.
    /// Mirrors the recorder construction in `ForgeAPI::chat` — the only
    /// place in the workspace that has a concrete `TrajectoryRepo` in
    /// scope. Callers that don't have a repo (e.g. unit tests of the
    /// blanket `AgentService` impl) skip this and child runs go
    /// unrecorded.
    #[must_use]
    pub fn with_trajectory_repo(mut self, repo: Option<Arc<dyn TrajectoryRepo>>) -> Self {
        self.trajectory_repo = repo;
        self
    }

    /// Wires in a live-event broadcast hub. Child recorders constructed
    /// here will fan events out to subscribers in addition to the SQLite
    /// write. Threaded from `ForgeAPI` → `ForgeApp::with_trajectory_hub`
    /// → `ToolRegistry::with_trajectory_hub` → here, mirroring the repo
    /// plumbing path.
    #[must_use]
    pub fn with_trajectory_hub(mut self, hub: Option<crate::TrajectoryHub>) -> Self {
        self.trajectory_hub = hub;
        self
    }

    /// Returns a list of tool definitions for all available agents.
    pub async fn agent_definitions(&self) -> anyhow::Result<Vec<ToolDefinition>> {
        if let Some(tool_agents) = self.tool_agents.read().await.clone() {
            return Ok(tool_agents);
        }
        let agents = self.services.get_agents().await?;
        let tools: Vec<ToolDefinition> = agents.into_iter().map(Into::into).collect();
        *self.tool_agents.write().await = Some(tools.clone());
        Ok(tools)
    }

    /// Executes an agent tool call by creating a new chat request for the
    /// specified agent. If conversation_id is provided, the agent will reuse
    /// that conversation, maintaining context across invocations. Otherwise,
    /// a new conversation is created.
    ///
    /// `parent_agent_id` is the dispatching agent's id — recorded on the
    /// child's trajectory rows so `/trace` can render the child indented
    /// under the parent's Task dispatch (issue #33). For recursive
    /// subagent dispatches (child → grandchild), the parent here is the
    /// child whose Task tool fired, so the grandchild's
    /// `parent_agent_id` is the child's id, matching the chain
    /// `/trace` walks.
    pub async fn execute(
        &self,
        agent_id: AgentId,
        parent_agent_id: AgentId,
        task: String,
        ctx: &ToolCallContext,
        conversation_id: Option<ConversationId>,
        model_override: Option<ModelId>,
    ) -> anyhow::Result<ToolOutput> {
        let header = if let Some(ref m) = model_override {
            format!(
                "{} [Agent · {}]",
                agent_id.as_str().to_case(Case::UpperSnake),
                m.as_str()
            )
        } else {
            format!("{} [Agent]", agent_id.as_str().to_case(Case::UpperSnake))
        };
        ctx.send_tool_input(TitleFormat::debug(header).sub_title(task.as_str()))
            .await?;

        // Reuse existing conversation if provided, otherwise create a new one
        let conversation = if let Some(conversation_id) = conversation_id {
            self.services
                .conversation_service()
                .find_conversation(&conversation_id)
                .await?
                .ok_or(Error::ConversationNotFound { id: conversation_id })?
        } else {
            // Create context with agent initiator since it's spawned by a parent agent
            // This is crucial for GitHub Copilot billing optimization
            let context = forge_domain::Context::default().initiator("agent".to_string());
            let conversation = Conversation::generate()
                .title(task.clone())
                .context(context.clone());
            self.services
                .conversation_service()
                .upsert_conversation(conversation.clone())
                .await?;
            conversation
        };

        // Build a child trajectory recorder so the child agent's internal
        // tool calls flow into `trajectory_events` under the **parent's**
        // `conversation_id` (read from the tool-call context, set by the
        // orchestrator) but the child's own `agent_id`, with
        // `parent_agent_id` linking back to the dispatching agent. This is
        // what makes `SELECT DISTINCT agent_id FROM trajectory_events
        // WHERE conversation_id = ?` return both the parent and every
        // dispatched child — the acceptance criterion of issue #33.
        //
        // Falling back to the child's freshly-minted conversation_id when
        // no parent is in the context (defensive: should not happen in the
        // real orchestrator path, only in direct AgentExecutor::execute
        // tests) keeps the recorder consistent rather than panicking.
        //
        // Recording is best-effort — every recorder error is swallowed
        // with a `tracing::warn!`; a telemetry failure never aborts an
        // agent run. When `trajectory_repo` is `None` (e.g. unit tests or
        // the bare `AgentService::call` path), the child run is simply
        // unrecorded.
        let trace_conv_id: String = ctx
            .parent_conversation_id_ref()
            .copied()
            .unwrap_or(conversation.id)
            .to_string();
        let child_recorder = match &self.trajectory_repo {
            Some(repo) => {
                let initial_seq = repo
                    .next_seq_for(&trace_conv_id, agent_id.as_str())
                    .await
                    .unwrap_or(0);
                let mut recorder = TrajectoryRecorder::new(
                    repo.clone(),
                    trace_conv_id,
                    agent_id.as_str().to_string(),
                    Some(parent_agent_id.as_str().to_string()),
                    initial_seq,
                );
                if let Some(hub) = self.trajectory_hub.as_ref() {
                    recorder = recorder.with_broadcast(hub.sender());
                }
                Some(Arc::new(recorder))
            }
            None => None,
        };

        // Execute the request through the ForgeApp, threading the child
        // recorder + repo + hub so the orchestrator's tool-call recording
        // for the child hangs off the child's agent id, grandchild
        // dispatches build their own recorders against the same backend,
        // and the live-event broadcast fans every event out to subscribers
        // regardless of how deep the dispatch chain runs.
        let app = crate::ForgeApp::new(self.services.clone())
            .with_trajectory_recorder(child_recorder)
            .with_trajectory_repo(self.trajectory_repo.clone())
            .with_trajectory_hub(self.trajectory_hub.clone());
        let mut chat_request = ChatRequest::new(Event::new(task.clone()), conversation.id);
        if let Some(m) = model_override {
            chat_request = chat_request.model_override(m);
        }
        let mut response_stream = app.chat(agent_id.clone(), chat_request).await?;
        // Collect responses from the agent
        let mut output = String::new();
        while let Some(message) = response_stream.next().await {
            let message = message?;
            if matches!(
                &message,
                ChatResponse::ToolCallStart { .. } | ChatResponse::ToolCallEnd(_)
            ) {
                output.clear();
            }
            match message {
                ChatResponse::TaskMessage { ref content } => match content {
                    ChatResponseContent::ToolInput(_) => ctx.send(message).await?,
                    ChatResponseContent::ToolOutput(_) => {}
                    ChatResponseContent::Markdown { text, partial } => {
                        if *partial {
                            output.push_str(text);
                        } else {
                            output = text.to_string();
                        }
                    }
                },
                ChatResponse::TaskReasoning { .. } => {}
                ChatResponse::TaskComplete => {}
                ChatResponse::ToolCallStart { .. } => ctx.send(message).await?,
                ChatResponse::ToolCallEnd(_) => ctx.send(message).await?,
                ChatResponse::RetryAttempt { .. } => ctx.send(message).await?,
                ChatResponse::Interrupt { reason } => {
                    return Err(Error::AgentToolInterrupted(reason))
                        .context(format!(
                            "Tool call to '{}' failed.\n\
                             Note: This is an AGENTIC tool (powered by an LLM), not a traditional function.\n\
                             The failure occurred because the underlying LLM did not behave as expected.\n\
                             This is typically caused by model limitations, prompt issues, or reaching safety limits.",
                            agent_id.as_str()
                        ));
                }
            }
        }
        if !output.is_empty() {
            // Create tool output
            Ok(ToolOutput::ai(
                conversation.id,
                Element::new("task_completed")
                    .attr("task", &task)
                    .append(Element::new("output").text(output)),
            ))
        } else {
            Err(Error::EmptyToolResponse.into())
        }
    }

    pub async fn contains_tool(&self, tool_name: &ToolName) -> anyhow::Result<bool> {
        let agent_tools = self.agent_definitions().await?;
        Ok(agent_tools.iter().any(|tool| tool.name == *tool_name))
    }
}
