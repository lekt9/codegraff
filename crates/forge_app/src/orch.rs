use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use async_recursion::async_recursion;
use derive_setters::Setters;
use forge_domain::{Agent, *};
use forge_template::Element;
use futures::future::join_all;
use tokio::sync::Notify;
use tracing::Instrument;

use crate::agent::AgentService;
use crate::trajectory_recorder::TrajectoryRecorder;
use crate::transformers::{DropReasoningOnlyMessages, ModelSpecificReasoning};
use crate::{EnvironmentInfra, TemplateEngine};

const DEFAULT_MAX_REQUESTS_PER_TURN: usize = 100;

/// Unwrap a `call_tool` meta-invocation into the inner, real tool call so the
/// live `ChatResponse` stream surfaces the actual tool (e.g. an MCP tool such
/// as `web_search_exa`) instead of the opaque `call_tool` dispatcher. Returns
/// the original call unchanged when it isn't a `call_tool`.
fn unwrap_call_tool(tool_call: &ToolCallFull) -> ToolCallFull {
    if tool_call.name.as_str() != "call_tool" {
        return tool_call.clone();
    }
    let args = tool_call.arguments.parse().unwrap_or(serde_json::Value::Null);
    match args.get("tool_name").and_then(|v| v.as_str()) {
        Some(inner_name) => ToolCallFull {
            name: ToolName::new(inner_name),
            call_id: tool_call.call_id.clone(),
            arguments: ToolCallArguments::from(
                args.get("arguments").cloned().unwrap_or(serde_json::Value::Null),
            ),
            thought_signature: tool_call.thought_signature.clone(),
        },
        None => tool_call.clone(),
    }
}

#[derive(Clone, Setters)]
#[setters(into)]
pub struct Orchestrator<S> {
    services: Arc<S>,
    sender: Option<ArcSender>,
    conversation: Conversation,
    tool_definitions: Vec<ToolDefinition>,
    models: Vec<Model>,
    agent: Agent,
    error_tracker: ToolErrorTracker,
    hook: Arc<Hook>,
    config: forge_config::ForgeConfig,
    auto_continue_analyzer: AutoContinueAnalyzer,
    auto_continue_count: usize,
    /// Optional sidecar that records per-tool-call trajectory rows for
    /// debugging. None disables tracing entirely (zero cost). Wired in by
    /// the caller when `CODEGRAFF_TRACE=1`.
    trajectory_recorder: Option<Arc<TrajectoryRecorder>>,
}

impl<S: AgentService + EnvironmentInfra<Config = forge_config::ForgeConfig>> Orchestrator<S> {
    pub fn new(
        services: Arc<S>,
        conversation: Conversation,
        agent: Agent,
        config: forge_config::ForgeConfig,
    ) -> Self {
        Self {
            conversation,
            services,
            agent,
            config,
            sender: Default::default(),
            tool_definitions: Default::default(),
            models: Default::default(),
            error_tracker: Default::default(),
            hook: Arc::new(Hook::default()),
            auto_continue_analyzer: AutoContinueAnalyzer::new(AutoContinueConfig::default()),
            auto_continue_count: 0,
            trajectory_recorder: None,
        }
    }

    /// Get a reference to the internal conversation
    pub fn get_conversation(&self) -> &Conversation {
        &self.conversation
    }

    /// Computes the ratio of tool-result messages to assistant messages in the
    /// most recent N entries of the context. Used as one signal for the
    /// auto-continue analyzer.
    fn calculate_recent_tool_call_ratio(&self, context: &Context) -> f64 {
        const LOOKBACK_ENTRIES: usize = 10;

        let messages = &context.messages;
        let recent = messages.iter().rev().take(LOOKBACK_ENTRIES);

        let mut tool_count = 0usize;
        let mut assistant_count = 0usize;

        for entry in recent {
            match &entry.message {
                ContextMessage::Text(text_msg) if text_msg.role == Role::Assistant => {
                    assistant_count += 1;
                }
                ContextMessage::Tool(_) => {
                    tool_count += 1;
                }
                _ => {}
            }
        }

        if assistant_count == 0 {
            return 0.0;
        }

        tool_count as f64 / assistant_count as f64
    }

    // Helper function to get all tool results from a vector of tool calls
    #[async_recursion]
    async fn execute_tool_calls(
        &mut self,
        tool_calls: &[ToolCallFull],
        tool_context: &ToolCallContext,
    ) -> anyhow::Result<Vec<(ToolCallFull, ToolResult)>> {
        // When the model emits ≥2 tool calls in a single assistant turn (a
        // "parallel tool call" in OpenAI/Anthropic terminology), surface a
        // header line in the REPL so the user can see the batch as a group.
        // Reuses the existing TaskMessage/ToolInput render path so it lands
        // cleanly without protocol changes.
        if tool_calls.len() >= 2 {
            let mut counts: std::collections::BTreeMap<&str, usize> =
                std::collections::BTreeMap::new();
            for tc in tool_calls {
                *counts.entry(tc.name.as_str()).or_insert(0) += 1;
            }
            let breakdown = counts
                .iter()
                .map(|(name, count)| {
                    if *count > 1 {
                        format!("{count}× {name}")
                    } else {
                        (*name).to_string()
                    }
                })
                .collect::<Vec<_>>()
                .join(", ");
            let title = format!(
                "⇉ {} parallel tool calls ({breakdown})",
                tool_calls.len()
            );
            self.send(ChatResponse::from(TitleFormat::info(title))).await?;
        }

        let task_tool_name = ToolKind::Task.name();

        // Use a case-insensitive comparison since the model may send "Task" or "task".
        let is_task = |tc: &ToolCallFull| {
            tc.name
                .as_str()
                .eq_ignore_ascii_case(task_tool_name.as_str())
        };

        // Partition into task tool calls (run in parallel) and all others (run
        // sequentially). Use a case-insensitive comparison since the model may
        // send "Task" or "task".
        let is_task_call =
            |tc: &&ToolCallFull| tc.name.as_str().to_lowercase() == task_tool_name.as_str();
        let (task_calls, other_calls): (Vec<_>, Vec<_>) = tool_calls.iter().partition(is_task_call);

        // Execute task tool calls in parallel — mirrors how direct agent-as-tool calls
        // work. We record each subagent dispatch onto the parent's trajectory
        // (so a /trace of the parent shows "called Task: <child agent>")
        // before kicking it off; the result is recorded after join_all
        // settles. The subagent's own internal trajectory is captured under
        // its own (conversation_id, agent_id) by its own ForgeApp::chat call.
        if let Some(recorder) = &self.trajectory_recorder {
            for tc in &task_calls {
                recorder.record_tool_call(tc).await;
            }
        }
        let task_results: Vec<(ToolCallFull, ToolResult)> = join_all(
            task_calls
                .iter()
                .map(|tc| self.services.call(&self.agent, tool_context, (*tc).clone())),
        )
        .await
        .into_iter()
        .zip(task_calls.iter())
        .map(|(result, tc)| ((*tc).clone(), result))
        .collect();
        if let Some(recorder) = &self.trajectory_recorder {
            for (tc, result) in &task_results {
                recorder.record_tool_result(tc, result).await;
            }
        }

        let system_tools = self
            .tool_definitions
            .iter()
            .map(|tool| &tool.name)
            .collect::<HashSet<_>>();

        // Process non-task tool calls sequentially (preserving UI notifier handshake
        // and hooks).
        let mut other_results: Vec<(ToolCallFull, ToolResult)> =
            Vec::with_capacity(other_calls.len());
        for tool_call in &other_calls {
            // Surface tool-call events for system tools AND for `call_tool`
            // meta-invocations (tool-grammar mode). For `call_tool` we unwrap to
            // the inner real tool so the live stream shows the actual tool (incl.
            // MCP tools like `web_search_exa`) instead of the opaque dispatcher.
            // Agent-as-tool (task) calls still emit nothing (handled above).
            let is_system_tool = system_tools.contains(&tool_call.name);
            // The tool to surface in events: for `call_tool`, the inner real tool.
            let display_call = unwrap_call_tool(tool_call);
            // Emit for system tools and `call_tool` dispatches — but NOT when
            // `call_tool` wraps an agent/task dispatch: agent-as-tool calls stay
            // silent (the subagent forwards its own events), matching direct task
            // calls partitioned out above.
            let emit_tool_events = (is_system_tool
                || tool_call.name.as_str() == "call_tool")
                && !is_task(&display_call);
            if emit_tool_events {
                let notifier = Arc::new(Notify::new());
                self.send(ChatResponse::ToolCallStart {
                    tool_call: display_call.clone(),
                    notifier: notifier.clone(),
                })
                .await?;
                // Wait for the UI to acknowledge it has rendered the tool header
                // before we execute the tool. This prevents tool stdout from
                // appearing before the tool name is printed.
                notifier.notified().await;
            }

            // Fire the ToolcallStart lifecycle event
            let toolcall_start_event = LifecycleEvent::ToolcallStart(EventData::new(
                self.agent.clone(),
                self.agent.model.clone(),
                ToolcallStartPayload::new(display_call.clone()),
            ));
            self.hook
                .handle(&toolcall_start_event, &mut self.conversation)
                .await?;

            // Best-effort trajectory record: tool call about to fire. Failures
            // are swallowed inside the recorder so telemetry never aborts the
            // agent.
            if let Some(recorder) = &self.trajectory_recorder {
                recorder.record_tool_call(&display_call).await;
            }

            // Execute the tool
            let tool_result = self
                .services
                .call(&self.agent, tool_context, (*tool_call).clone())
                .await;

            // The result to surface to hooks, the trajectory and the event stream:
            // for `call_tool`, relabel with the inner tool's name + id so everything
            // attributes the result to the real tool (e.g. web_search_exa) rather
            // than the `call_tool` wrapper.
            let display_result = if tool_call.name.as_str() == "call_tool" {
                let mut r = tool_result.clone();
                r.name = display_call.name.clone();
                r.call_id = display_call.call_id.clone();
                r
            } else {
                tool_result.clone()
            };

            // Fire the ToolcallEnd lifecycle event (fires on both success and failure)
            let toolcall_end_event = LifecycleEvent::ToolcallEnd(EventData::new(
                self.agent.clone(),
                self.agent.model.clone(),
                ToolcallEndPayload::new(display_call.clone(), display_result.clone()),
            ));
            self.hook
                .handle(&toolcall_end_event, &mut self.conversation)
                .await?;

            // Best-effort trajectory record: tool result (real/inner tool).
            if let Some(recorder) = &self.trajectory_recorder {
                recorder.record_tool_result(&display_call, &display_result).await;
            }

            // Send the end event for surfaced tools (system + unwrapped call_tool).
            if emit_tool_events {
                self.send(ChatResponse::ToolCallEnd(display_result.clone()))
                    .await?;
            }
            other_results.push(((*tool_call).clone(), tool_result));
        }

        // Reconstruct results in the original order of tool_calls.
        let mut task_iter = task_results.into_iter();
        let mut other_iter = other_results.into_iter();
        let tool_call_records = tool_calls
            .iter()
            .map(|tc| {
                if is_task(tc) {
                    task_iter.next().expect("task result count mismatch")
                } else {
                    other_iter.next().expect("other result count mismatch")
                }
            })
            .collect();

        Ok(tool_call_records)
    }

    async fn send(&self, message: ChatResponse) -> anyhow::Result<()> {
        if let Some(sender) = &self.sender {
            sender.send(Ok(message)).await?
        }
        Ok(())
    }

    // Returns if agent supports tool or not.
    fn is_tool_supported(&self) -> anyhow::Result<bool> {
        let model_id = &self.agent.model;

        // Check if at agent level tool support is defined
        let tool_supported = match self.agent.tool_supported {
            Some(tool_supported) => tool_supported,
            None => {
                // If not defined at agent level, check model level

                let model = self.models.iter().find(|model| &model.id == model_id);
                model
                    .and_then(|model| model.tools_supported)
                    .unwrap_or_default()
            }
        };

        Ok(tool_supported)
    }

    async fn execute_chat_turn(
        &self,
        model_id: &ModelId,
        context: Context,
        reasoning_supported: bool,
    ) -> anyhow::Result<ChatCompletionMessageFull> {
        let tool_supported = self.is_tool_supported()?;
        let mut transformers = DefaultTransformation::default()
            .pipe(SortTools::new(self.agent.tool_order()))
            .pipe(NormalizeToolCallArguments::new())
            .pipe(TransformToolCalls::new().when(|_| !tool_supported))
            .pipe(ImageHandling::new())
            // Drop ALL reasoning (including config) when reasoning is not supported by the model
            .pipe(DropReasoningDetails.when(|_| !reasoning_supported))
            // Strip all reasoning from messages when the model has changed (signatures are
            // model-specific and invalid across models). No-op when model is unchanged.
            .pipe(ReasoningNormalizer::new(model_id.clone()))
            // Normalize Anthropic reasoning knobs per model family before provider conversion.
            .pipe(
                ModelSpecificReasoning::new(model_id.as_str())
                    .when(|_| model_id.as_str().to_lowercase().contains("claude")),
            )
            // Drop reasoning-only assistant turns; Anthropic and Bedrock both reject
            // messages whose final content block is `thinking`.
            .pipe(
                DropReasoningOnlyMessages
                    .when(|_| model_id.as_str().to_lowercase().contains("claude")),
            );
        let response = self
            .services
            .chat_agent(
                model_id,
                transformers.transform(context),
                Some(self.agent.provider.clone()),
            )
            .await?;

        // Always stream content deltas
        response
            .into_full_streaming(!tool_supported, self.sender.clone())
            .await
    }

    // Create a helper method with the core functionality
    pub async fn run(&mut self) -> anyhow::Result<()> {
        let model_id = self.get_model();

        let mut context = self.conversation.context.clone().unwrap_or_default();

        // Fire the Start lifecycle event
        let start_event = LifecycleEvent::Start(EventData::new(
            self.agent.clone(),
            model_id.clone(),
            StartPayload,
        ));
        self.hook
            .handle(&start_event, &mut self.conversation)
            .await?;

        // Signals that the loop should suspend (task may or may not be completed)
        let mut should_yield = false;

        // Signals that the task is completed
        let mut is_complete = false;

        let mut request_count = 0;
        // Counts how many times an `End`-lifecycle hook re-armed the loop
        // by injecting a follow-up message (most often the pending-todos
        // reminder). Bounded by `forge_config.max_end_hook_rearms` to stop
        // self-perpetuating "reminder + reword" loops well before
        // `max_requests_per_turn` would cap them. `None` in config disables
        // the cap entirely (legacy behavior).
        let mut end_hook_rearms: usize = 0;
        let end_hook_rearm_cap: Option<usize> = self.config.max_end_hook_rearms;
        // Per-run fitness vector accumulators. Sums what's already computed
        // turn-by-turn (token usage on each assistant message, success/error
        // flags on each tool result) so an AgentRunEnd event at the bottom
        // of run() carries the full picture without re-walking events.
        let run_started_at = std::time::Instant::now();
        let mut total_prompt_tokens: u64 = 0;
        let mut total_completion_tokens: u64 = 0;
        let mut total_tool_calls: u32 = 0;
        let mut total_tool_errors: u32 = 0;
        let mut interrupt_reason: Option<String> = None;
        // Pass the trajectory-scope conversation id through to tool calls so
        // a Task-tool dispatch can record the spawned subagent's events
        // under the SAME `conversation_id` as this orchestrator's
        // recorder. For a root orchestrator that's this conversation's id;
        // for a *child* orchestrator (running inside a Task dispatch) the
        // recorder is already scoped to the **root's** conversation id,
        // and we propagate that further so grandchildren also land in the
        // root's trajectory bucket. Without this, every subagent (and
        // every recursive Task dispatch from one) would create its own
        // conversation row and `/trace <root_id>` would only see the
        // initial dispatch event, not the descendant tree of tool calls.
        // See issue #33.
        let trace_scope_conv_id: Option<ConversationId> = self
            .trajectory_recorder
            .as_ref()
            .and_then(|r| ConversationId::parse(r.conversation_id()).ok())
            .or(Some(self.conversation.id));
        let tool_context = ToolCallContext::new(self.conversation.metrics.clone())
            .sender(self.sender.clone())
            .parent_conversation_id(trace_scope_conv_id);

        while !should_yield {
            let limit = self
                .agent
                .max_requests_per_turn
                .unwrap_or(DEFAULT_MAX_REQUESTS_PER_TURN);
            if request_count >= limit {
                interrupt_reason =
                    Some(format!("max_requests_per_turn_reached: {limit}"));
                self.send(ChatResponse::Interrupt {
                    reason: InterruptionReason::MaxRequestPerTurnLimitReached {
                        limit: limit as u64,
                    },
                })
                .await?;
                break;
            }

            // Set context for the current loop iteration
            self.conversation.context = Some(context.clone());
            self.services.update(self.conversation.clone()).await?;

            let request_event = LifecycleEvent::Request(EventData::new(
                self.agent.clone(),
                model_id.clone(),
                RequestPayload::new(request_count),
            ));
            self.hook
                .handle(&request_event, &mut self.conversation)
                .await?;

            // GenAI/OTel: a span around the model request (exported only when
            // OTLP telemetry is enabled). Usage attributes are filled in once the
            // response arrives; the span stays open until then so its duration
            // reflects request latency.
            let gen_ai_span = tracing::info_span!(
                "gen_ai.chat",
                gen_ai.operation.name = "chat",
                gen_ai.request.model = %model_id,
                gen_ai.usage.input_tokens = tracing::field::Empty,
                gen_ai.usage.output_tokens = tracing::field::Empty,
                gen_ai.usage.total_tokens = tracing::field::Empty,
                gen_ai.usage.cost = tracing::field::Empty,
                gen_ai.response.finish_reasons = tracing::field::Empty,
            );
            let gen_ai_start = std::time::Instant::now();
            let message = crate::retry::retry_with_config(
                &self.config.clone().retry.unwrap_or_default(),
                || {
                    self.execute_chat_turn(
                        &model_id,
                        context.clone(),
                        context.is_reasoning_supported(),
                    )
                },
                self.sender.as_ref().map(|sender| {
                    let sender = sender.clone();
                    let agent_id = self.agent.id.clone();
                    let model_id = model_id.clone();
                    move |error: &anyhow::Error, duration: Duration| {
                        let root_cause = error.root_cause();
                        // Log retry attempts - critical for debugging API failures
                        tracing::error!(
                            agent_id = %agent_id,
                            error = ?root_cause,
                            model = %model_id,
                            "Retry attempt due to error"
                        );
                        let retry_event =
                            ChatResponse::RetryAttempt { cause: error.into(), duration };
                        let _ = sender.try_send(Ok(retry_event));
                    }
                }),
            )
            .instrument(gen_ai_span.clone())
            .await;
            // Trajectory: capture model API failures (after all retries
            // exhausted) so /trace shows why the run halted. The recorder is
            // best-effort; failures here don't change control flow.
            let message = match message {
                Ok(m) => m,
                Err(err) => {
                    if let Some(recorder) = &self.trajectory_recorder {
                        recorder
                            .record_error(
                                format!("model turn failed: {err}"),
                                Some(format!("{:?}", err.root_cause())),
                            )
                            .await;
                        // Run terminated unsuccessfully — capture the
                        // partial fitness vector so /agent stats doesn't
                        // silently lose runs that crashed before yielding.
                        recorder
                            .record_agent_run_end(
                                false,
                                request_count as u32,
                                total_prompt_tokens,
                                total_completion_tokens,
                                total_tool_calls,
                                total_tool_errors,
                                run_started_at.elapsed().as_millis() as i64,
                                Some(format!("model_error: {}", err.root_cause())),
                            )
                            .await;
                    }
                    return Err(err);
                }
            };

            // GenAI/OTel: enrich the request span with response usage and record
            // per-response metrics (token usage, duration, cost). All no-ops
            // unless OTLP telemetry is enabled.
            let gen_ai_elapsed = gen_ai_start.elapsed();
            gen_ai_span.record("gen_ai.usage.input_tokens", *message.usage.prompt_tokens as i64);
            gen_ai_span.record(
                "gen_ai.usage.output_tokens",
                *message.usage.completion_tokens as i64,
            );
            gen_ai_span.record("gen_ai.usage.total_tokens", *message.usage.total_tokens as i64);
            if let Some(cost) = message.usage.cost {
                gen_ai_span.record("gen_ai.usage.cost", cost);
            }
            gen_ai_span.record(
                "gen_ai.response.finish_reasons",
                tracing::field::debug(&message.finish_reason),
            );
            drop(gen_ai_span);
            forge_tracker::record_chat_response(
                &model_id.to_string(),
                *message.usage.prompt_tokens as u64,
                *message.usage.completion_tokens as u64,
                message.usage.cost,
                gen_ai_elapsed,
            );

            // Fire the Response lifecycle event
            let response_event = LifecycleEvent::Response(EventData::new(
                self.agent.clone(),
                model_id.clone(),
                ResponsePayload::new(message.clone()),
            ));
            self.hook
                .handle(&response_event, &mut self.conversation)
                .await?;

            // Auto-continue analysis: detect when the model stopped mid-task
            // and decide whether to auto-resume.
            let last_event_was_tool_result = context
                .messages
                .last()
                .map(|e| matches!(&e.message, ContextMessage::Tool(_)))
                .unwrap_or(false);

            let recent_tool_call_ratio = self.calculate_recent_tool_call_ratio(&context);

            let analysis_content = if message.content.is_empty() {
                None
            } else {
                Some(message.content.clone())
            };

            let decision = self.auto_continue_analyzer.analyze(
                &analysis_content,
                &message.finish_reason,
                last_event_was_tool_result,
                recent_tool_call_ratio,
            );

            if decision.should_continue
                && self.auto_continue_count
                    < self.auto_continue_analyzer.config.max_auto_continues
            {
                tracing::warn!(
                    confidence = decision.confidence,
                    auto_continue_count = self.auto_continue_count,
                    "Auto-continue triggered: {}",
                    decision.reason
                );

                self.auto_continue_count += 1;

                is_complete = false;
            } else {
                // Turn is completed, if finish_reason is 'stop'. Gemini models
                // return stop as finish reason with tool calls.
                is_complete = message.finish_reason == Some(FinishReason::Stop)
                    && message.tool_calls.is_empty();
                if is_complete {
                    self.auto_continue_count = 0;
                }
            }

            // Should yield if a tool is asking for a follow-up
            should_yield = is_complete
                || message
                    .tool_calls
                    .iter()
                    .any(|call| ToolCatalog::should_yield(&call.name));

            // Accumulate per-turn token usage onto the run-wide fitness
            // counters. TokenCount derefs to usize; we widen to u64 so a
            // long-running agent can't overflow.
            total_prompt_tokens =
                total_prompt_tokens.saturating_add(*message.usage.prompt_tokens as u64);
            total_completion_tokens = total_completion_tokens
                .saturating_add(*message.usage.completion_tokens as u64);

            // Process tool calls and update context
            let mut tool_call_records = self
                .execute_tool_calls(&message.tool_calls, &tool_context)
                .await?;
            total_tool_calls = total_tool_calls
                .saturating_add(tool_call_records.len() as u32);
            total_tool_errors = total_tool_errors.saturating_add(
                tool_call_records
                    .iter()
                    .filter(|(_, r)| r.is_error())
                    .count() as u32,
            );

            // Update context from conversation after response / tool-call hooks run
            if let Some(updated_context) = &self.conversation.context {
                context = updated_context.clone();
            }

            self.error_tracker.adjust_record(&tool_call_records);
            let allowed_max_attempts = self.error_tracker.limit();
            for (_, result) in tool_call_records.iter_mut() {
                if result.is_error() {
                    let attempts_left = self.error_tracker.remaining_attempts(&result.name);
                    // Add attempt information to the error message so the agent can reflect on it.
                    let context = serde_json::json!({
                        "attempts_left": attempts_left,
                        "allowed_max_attempts": allowed_max_attempts,
                    });
                    let text = TemplateEngine::default()
                        .render("forge-tool-retry-message.md", &context)?;
                    let message = Element::new("retry").text(text);

                    result.output.combine_mut(ToolOutput::text(message));
                }
            }

            context = context.append_message(
                message.content.clone(),
                message.thought_signature.clone(),
                message.reasoning.clone(),
                message.reasoning_details.clone(),
                message.usage,
                tool_call_records,
                message.phase,
            );

            if self.error_tracker.limit_reached() {
                interrupt_reason = Some(format!(
                    "max_tool_failure_per_turn_reached: {}",
                    self.error_tracker.limit()
                ));
                self.send(ChatResponse::Interrupt {
                    reason: InterruptionReason::MaxToolFailurePerTurnLimitReached {
                        limit: *self.error_tracker.limit() as u64,
                        errors: self.error_tracker.errors().clone(),
                    },
                })
                .await?;
                // Should yield if too many errors are produced
                should_yield = true;
            }

            // Update context in the conversation
            context = SetModel::new(model_id.clone()).transform(context);
            self.conversation.context = Some(context.clone());
            self.services.update(self.conversation.clone()).await?;
            request_count += 1;

            // Emit live token usage after context is fully updated (LLM
            // response + tool results folded in) so the UI shows the
            // current context size before the next LLM call.
            self.emit_context_usage(&context).await?;

            // Update metrics in conversation
            tool_context.with_metrics(|metrics| {
                self.conversation.metrics = metrics.clone();
            })?;

            // If completing (should_yield is due), fire End hook and check if
            // it adds messages
            if should_yield {
                let end_count_before = self.conversation.len();
                self.hook
                    .handle(
                        &LifecycleEvent::End(EventData::new(
                            self.agent.clone(),
                            model_id.clone(),
                            EndPayload,
                        )),
                        &mut self.conversation,
                    )
                    .await?;
                self.services.update(self.conversation.clone()).await?;
                // Check if End hook added messages - if so, continue the loop
                if self.conversation.len() > end_count_before {
                    // End hook added messages, sync context and continue
                    if let Some(updated_context) = &self.conversation.context {
                        context = updated_context.clone();
                    }
                    end_hook_rearms = end_hook_rearms.saturating_add(1);

                    // Force-yield once we've re-armed past the configured cap.
                    // Prevents the "pending-todos reminder fires, agent
                    // reshuffles todos, fingerprint changes, reminder fires
                    // again" loop from running until max_requests_per_turn.
                    if let Some(cap) = end_hook_rearm_cap
                        && end_hook_rearms > cap
                    {
                        interrupt_reason = Some(format!(
                            "max_end_hook_rearms_reached: {cap}"
                        ));
                        self.send(ChatResponse::Interrupt {
                            reason: InterruptionReason::EndHookRearmLimitReached {
                                limit: cap as u64,
                            },
                        })
                        .await?;
                        // leave should_yield = true so the outer loop exits
                    } else {
                        should_yield = false;
                    }
                }
            }
        }

        self.services.update(self.conversation.clone()).await?;

        // Emit the end-of-run fitness vector. `success` mirrors what we
        // told the user via TaskComplete vs Interrupt — runs that finish
        // normally with `is_complete` set are successes; everything else
        // (interrupt-on-limit, max-failures, partial cancellation) is a
        // failure with a reason for downstream rollups to bin against.
        if let Some(recorder) = &self.trajectory_recorder {
            recorder
                .record_agent_run_end(
                    is_complete && interrupt_reason.is_none(),
                    request_count as u32,
                    total_prompt_tokens,
                    total_completion_tokens,
                    total_tool_calls,
                    total_tool_errors,
                    run_started_at.elapsed().as_millis() as i64,
                    interrupt_reason,
                )
                .await;
        }

        // Signal Task Completion
        if is_complete {
            self.send(ChatResponse::TaskComplete).await?;
        }

        Ok(())
    }

    /// Emits a debug-style context usage line to the UI showing current
    /// token count, cached tokens, and compaction threshold.
    async fn emit_context_usage(&self, context: &Context) -> anyhow::Result<()> {
        let token_count = context.token_count();
        let threshold_info = self
            .agent
            .compact
            .token_threshold
            .map(|t| format!(" / {}", Self::humanize(t)))
            .unwrap_or_default();
        let prefix = match token_count {
            TokenCount::Approx(_) => "~",
            TokenCount::Actual(_) => "",
        };
        self.send(
            TitleFormat::debug(format!(
                "Context {}{}{threshold_info}",
                prefix,
                Self::humanize(*token_count),
            ))
            .into(),
        )
        .await
    }

    /// Formats a token count into a human-readable string (e.g. 1.5k, 2.3M)
    fn humanize(n: usize) -> String {
        match n {
            n if n >= 1_000_000 => format!("{:.1}M", n as f64 / 1_000_000.0),
            n if n >= 1_000 => format!("{:.1}k", n as f64 / 1_000.0),
            _ => n.to_string(),
        }
    }

    fn get_model(&self) -> ModelId {
        self.agent.model.clone()
    }
}
