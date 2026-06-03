use async_trait::async_trait;
use forge_domain::{
    Agent, Conversation, Environment, EventData, EventHandle, RequestPayload, ResponsePayload,
};
use tracing::{debug, info};

use crate::compact::Compactor;

/// Hook handler that performs context compaction when needed
///
/// This handler checks if the conversation context has grown too large
/// and compacts it according to the agent's compaction configuration.
/// The handler mutates the conversation's context in-place if compaction
/// is triggered.
#[derive(Clone)]
pub struct CompactionHandler {
    agent: Agent,
    environment: Environment,
}

impl CompactionHandler {
    /// Creates a new compaction handler
    ///
    /// # Arguments
    /// * `agent` - The agent configuration containing compaction settings
    /// * `environment` - The environment configuration
    pub fn new(agent: Agent, environment: Environment) -> Self {
        Self { agent, environment }
    }
}

impl CompactionHandler {
    /// Compacts the conversation context in place when the agent's thresholds
    /// are exceeded. Shared by the request and response hooks so an oversized
    /// context is caught both *before* a request is sent and after a response.
    fn compact_if_needed(&self, conversation: &mut Conversation) -> anyhow::Result<()> {
        if let Some(context) = conversation.context.take() {
            let compactor =
                Compactor::new(self.agent.compact.clone(), self.environment.clone());

            // Cheap, lossless tier: keep recent tool results full and offload
            // older, large ones to disk. Gated on real context pressure -- the
            // offload rewrites older tool-result messages in place, which breaks
            // the prefix prompt cache, so below the threshold the warm cache is
            // worth far more than the few KB offloading would reclaim.
            let token_count = context.token_count();
            let context = if self.agent.compact.should_offload(*token_count) {
                compactor.offload_stale_tool_results(context)
            } else {
                context
            };

            // Lossy tier: full summarization only once the (now-reduced) context
            // is still over threshold.
            let token_count = context.token_count();
            let context = if self.agent.compact.should_compact(&context, *token_count) {
                info!(agent_id = %self.agent.id, "Compaction triggered by hook");
                compactor.compact(context, false)?
            } else {
                debug!(agent_id = %self.agent.id, "Compaction not needed");
                context
            };

            conversation.context = Some(context);
        }
        Ok(())
    }
}

#[async_trait]
impl EventHandle<EventData<ResponsePayload>> for CompactionHandler {
    async fn handle(
        &self,
        _event: &EventData<ResponsePayload>,
        conversation: &mut Conversation,
    ) -> anyhow::Result<()> {
        self.compact_if_needed(conversation)
    }
}

#[async_trait]
impl EventHandle<EventData<RequestPayload>> for CompactionHandler {
    async fn handle(
        &self,
        _event: &EventData<RequestPayload>,
        conversation: &mut Conversation,
    ) -> anyhow::Result<()> {
        self.compact_if_needed(conversation)
    }
}
