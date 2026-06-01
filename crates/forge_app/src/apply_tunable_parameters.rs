use forge_domain::{Agent, Conversation, ToolCatalog, ToolDefinition};

/// Applies tunable parameters from agent to conversation context
///
/// Instead of sending ALL tool definitions (with their full JSON schemas) to
/// the LLM provider — which burns significant tokens — we send only the three
/// meta-tool definitions (`tools_list`, `tools_info`, `call_tool`). The LLM
/// uses these meta-tools to discover, inspect, and invoke the actual tools
/// dynamically.
#[derive(Debug, Clone)]
pub struct ApplyTunableParameters {
    agent: Agent,
}

impl ApplyTunableParameters {
    pub fn new(agent: Agent, _tool_definitions: Vec<ToolDefinition>) -> Self {
        Self { agent }
    }

    pub fn apply(self, mut conversation: Conversation) -> Conversation {
        let mut ctx = conversation.context.take().unwrap_or_default();

        if let Some(temperature) = self.agent.temperature {
            ctx = ctx.temperature(temperature);
        }
        if let Some(top_p) = self.agent.top_p {
            ctx = ctx.top_p(top_p);
        }
        if let Some(top_k) = self.agent.top_k {
            ctx = ctx.top_k(top_k);
        }
        if let Some(max_tokens) = self.agent.max_tokens {
            ctx = ctx.max_tokens(max_tokens.value() as usize);
        }
        if let Some(ref reasoning) = self.agent.reasoning {
            ctx = ctx.reasoning(reasoning.clone());
        }
        if let Some(fast_mode) = self.agent.fast_mode {
            ctx = ctx.fast_mode(fast_mode);
        }
        if let Some(verbosity) = self.agent.verbosity {
            ctx = ctx.verbosity(verbosity);
        }
        if let Some(ref response_format) = self.agent.response_format {
            ctx = ctx.response_format(response_format.clone());
        }

        // Send only meta-tool definitions to the provider instead of all tool definitions.
        // Meta-tools (tools_list, tools_info, call_tool) allow the LLM to dynamically
        // discover, inspect, and invoke the actual tools, saving significant tokens
        // that would otherwise be spent on full tool JSON schemas.
        conversation.context(ctx.tools(ToolCatalog::meta_tool_definitions()))
    }
}

#[cfg(test)]
mod tests {
    use forge_domain::{
        Agent, AgentId, Context, Conversation, ConversationId, MaxTokens, ModelId, ProviderId,
        ReasoningConfig, Temperature, ToolDefinition, ToolName, TopK, TopP, Verbosity,
    };
    use pretty_assertions::assert_eq;

    use crate::apply_tunable_parameters::ApplyTunableParameters;

    #[derive(schemars::JsonSchema)]
    struct TestToolInput;

    #[test]
    fn test_apply_sets_parameters() {
        let reasoning = ReasoningConfig::default().max_tokens(2000);

        let agent = Agent::new(
            AgentId::new("test"),
            ProviderId::ANTHROPIC,
            ModelId::new("claude-3-5-sonnet-20241022"),
        )
        .temperature(Temperature::new(0.7).unwrap())
        .max_tokens(MaxTokens::new(1000).unwrap())
        .top_k(TopK::new(50).unwrap())
        .top_p(TopP::new(0.9).unwrap())
        .reasoning(reasoning.clone())
        .verbosity(Verbosity::Low);

        let tool_def = ToolDefinition::new("test_tool")
            .description("A test tool")
            .input_schema(schemars::schema_for!(TestToolInput));

        let conversation =
            Conversation::new(ConversationId::generate()).context(Context::default());

        let actual = ApplyTunableParameters::new(agent, vec![tool_def.clone()]).apply(conversation);

        let ctx = actual.context.unwrap();
        assert_eq!(ctx.temperature, Some(Temperature::new(0.7).unwrap()));
        assert_eq!(ctx.max_tokens, Some(1000));
        assert_eq!(ctx.top_k, Some(TopK::new(50).unwrap()));
        assert_eq!(ctx.top_p, Some(TopP::new(0.9).unwrap()));
        assert_eq!(ctx.reasoning, Some(reasoning));
        assert_eq!(ctx.verbosity, Some(Verbosity::Low));
        // Only meta-tool definitions are sent to the provider
        assert!(ctx
            .tools
            .iter()
            .all(|t| t.name.as_str().starts_with("tools_") || t.name == ToolName::new("call_tool")));
        assert!(ctx.tools.len() >= 3);
    }

    /// When the agent doesn't pin a verbosity, the context's existing
    /// (None) verbosity must be preserved.
    #[test]
    fn test_apply_preserves_unset_verbosity() {
        let agent = Agent::new(
            AgentId::new("test"),
            ProviderId::ANTHROPIC,
            ModelId::new("claude-3-5-sonnet-20241022"),
        );

        let conversation =
            Conversation::new(ConversationId::generate()).context(Context::default());

        let actual = ApplyTunableParameters::new(agent, vec![]).apply(conversation);

        let ctx = actual.context.unwrap();
        assert_eq!(ctx.verbosity, None);
    }
}
