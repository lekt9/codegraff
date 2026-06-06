use std::sync::Arc;
use std::sync::atomic::{AtomicI32, AtomicU64, Ordering};

/// Process-global monotonic counter giving every recorder (= every run) a
/// unique id, so concurrent sub-agents of the same (conversation, agent) do
/// not collide in the uploader.
static RUN_UID: AtomicU64 = AtomicU64::new(0);
use std::time::{SystemTime, UNIX_EPOCH};

use forge_domain::{
    ToolCallFull, ToolName, ToolResult, TrajectoryEvent, TrajectoryPayload, ToolValue,
};
use tokio::sync::broadcast;

use crate::TrajectoryRepo;

/// Process-wide fan-out for live `TrajectoryEvent`s.
///
/// Every [`TrajectoryRecorder`] is constructed with a clone of the hub's
/// [`broadcast::Sender`] and emits each persisted event to it after the
/// repo write returns, so an arbitrary number of subscribers — local
/// listeners, the SDK's `trajectory.subscribe()`, the eval harness, etc.
/// — can react to live events without polling SQLite.
///
/// Failures to send (no live receivers, or receiver lag) are
/// best-effort and never propagated: the broadcast write is fire-and-forget
/// from the recorder's perspective, exactly like the repo write.
///
/// `capacity` is the per-receiver buffer size; subscribers that fall
/// behind get a [`broadcast::error::RecvError::Lagged`] on their next
/// `recv()`. The default keeps roughly the last 10 turns of a busy
/// agent (~1024 events).
#[derive(Clone)]
pub struct TrajectoryHub {
    sender: broadcast::Sender<TrajectoryEvent>,
}

impl TrajectoryHub {
    /// Constructs a hub with the given per-subscriber buffer capacity.
    pub fn with_capacity(capacity: usize) -> Self {
        let (sender, _) = broadcast::channel(capacity);
        Self { sender }
    }

    /// Returns a clone of the underlying sender, intended for embedding
    /// into a [`TrajectoryRecorder`] so it can publish each event after
    /// persistence.
    pub fn sender(&self) -> broadcast::Sender<TrajectoryEvent> {
        self.sender.clone()
    }

    /// Opens a new subscription onto the hub. Each subscriber sees every
    /// event recorded after the call to `subscribe()`; backfill of
    /// already-persisted events is the caller's responsibility (read
    /// [`crate::TrajectoryRepo::list_for_conversation`] then attach).
    pub fn subscribe(&self) -> broadcast::Receiver<TrajectoryEvent> {
        self.sender.subscribe()
    }

    /// Number of currently-attached subscribers. Useful for tests + the
    /// SDK's idle-detect path so the hub can be cheaply gated on
    /// `subscriber_count() > 0` before serialising payloads.
    pub fn subscriber_count(&self) -> usize {
        self.sender.receiver_count()
    }
}

impl Default for TrajectoryHub {
    fn default() -> Self {
        Self::with_capacity(1024)
    }
}

/// Sidecar that records one row per (sub)agent observable event into the
/// `trajectory_events` SQLite table.
///
/// The recorder owns:
///   - the `(conversation_id, agent_id, parent_agent_id)` scoping
///   - a monotonically increasing `seq` counter so reads observe the same
///     ordering the agent saw, even under concurrent writes
///
/// Recording is **best-effort**: every persistence call swallows errors and
/// emits a `tracing::warn!`. The orchestrator must never abort an agent run
/// because telemetry failed.
pub struct TrajectoryRecorder {
    repo: Arc<dyn TrajectoryRepo>,
    conversation_id: String,
    agent_id: String,
    parent_agent_id: Option<String>,
    run_id: String,
    seq: AtomicI32,
    /// Optional broadcast sender wired in by [`TrajectoryHub`]. When
    /// present, every persisted event is forwarded to live subscribers
    /// after the repo write returns. `None` keeps recording purely
    /// SQLite-backed (used by tests and any embedder that doesn't run
    /// the live subscription pipeline).
    broadcast: Option<broadcast::Sender<TrajectoryEvent>>,
}

impl TrajectoryRecorder {
    pub fn new(
        repo: Arc<dyn TrajectoryRepo>,
        conversation_id: impl Into<String>,
        agent_id: impl Into<String>,
        parent_agent_id: Option<String>,
        initial_seq: i32,
    ) -> Self {
        let conversation_id = conversation_id.into();
        let agent_id = agent_id.into();
        let run_id = format!(
            "{}-{}-r{}",
            conversation_id,
            agent_id,
            RUN_UID.fetch_add(1, Ordering::Relaxed)
        );
        Self {
            repo,
            conversation_id,
            agent_id,
            parent_agent_id,
            run_id,
            seq: AtomicI32::new(initial_seq),
            broadcast: None,
        }
    }

    /// Attaches a [`TrajectoryHub`] sender so every persisted event is
    /// also broadcast to live subscribers. Returns `self` for fluent
    /// configuration in the API/orchestrator wiring.
    pub fn with_broadcast(mut self, sender: broadcast::Sender<TrajectoryEvent>) -> Self {
        self.broadcast = Some(sender);
        self
    }
    /// Returns the `conversation_id` this recorder is bound to. Used by
    /// the orchestrator when threading `parent_conversation_id` into the
    /// per-tool-call context: when a subagent's orchestrator dispatches
    /// another Task, the grandchild's `AgentExecutor::execute` must
    /// record events under the *original root's* conversation, not the
    /// child's freshly-minted one, so `/trace <root_id>` walks the entire
    /// tree (issue #33).
    pub fn conversation_id(&self) -> &str {
        &self.conversation_id
    }

    /// "1" / "true" / "yes" enables it; everything else (including unset)
    /// disables. Callers should skip constructing the recorder when this
    /// returns false.
    pub fn enabled_from_env() -> bool {
        std::env::var("CODEGRAFF_TRACE")
            .ok()
            .map(|v| matches!(v.to_ascii_lowercase().as_str(), "1" | "true" | "yes"))
            .unwrap_or(false)
    }

    /// Record a tool call about to be invoked. Returns the assigned `seq`
    /// so the caller can match the corresponding `record_tool_result`.
    pub async fn record_tool_call(&self, tool_call: &ToolCallFull) -> i32 {
        let seq = self.next_seq();
        let event = self.build_event(
            seq,
            TrajectoryPayload::ToolCall {
                tool_name: tool_call.name.clone(),
                call_id: tool_call_id(tool_call),
                arguments: tool_call
                    .arguments
                    .parse()
                    .unwrap_or(serde_json::Value::Null),
            },
        );
        self.persist(event).await;
        seq
    }

    /// Record a tool's result.
    pub async fn record_tool_result(&self, tool_call: &ToolCallFull, result: &ToolResult) {
        let seq = self.next_seq();
        let event = self.build_event(
            seq,
            TrajectoryPayload::ToolResult {
                tool_name: tool_call.name.clone(),
                call_id: tool_call_id(tool_call),
                is_error: tool_result_is_error(result),
                output: tool_result_output_to_json(result),
            },
        );
        self.persist(event).await;
    }

    /// Record the moment a (sub)agent chat run starts. Captures both the
    /// `requested_model` (whatever a Task-tool model override asked for, if
    /// anything) and the `resolved_model` actually used after validation
    /// against the agent's authenticated provider. Reading `/trace` then
    /// shows whether the override was honoured verbatim, normalised by the
    /// model list, or ignored — the diagnostic ground-truth for issues like
    /// "did the model id silently change between TaskInput and the run?"
    pub async fn record_agent_run(
        &self,
        requested_model: Option<String>,
        resolved_model: impl Into<String>,
        agent_version: Option<String>,
    ) {
        let seq = self.next_seq();
        let event = self.build_event(
            seq,
            TrajectoryPayload::AgentRun {
                agent_id: self.agent_id.clone(),
                parent_agent_id: self.parent_agent_id.clone(),
                requested_model,
                resolved_model: resolved_model.into(),
                agent_version,
            },
        );
        self.persist(event).await;
    }

    /// Record the end-of-run fitness vector for this (sub)agent. Pairs with
    /// the most recent `record_agent_run` on the same recorder. The fields
    /// are intentionally cheap aggregates (counts, sums, durations) so a
    /// rollup query over `(agent_id, agent_version)` can compute mean
    /// turns / success rate / tokens-per-success without re-walking the
    /// full event stream — i.e. the substrate for an empirical archive of
    /// agent variants à la Darwin Gödel Machine.
    #[allow(clippy::too_many_arguments)]
    pub async fn record_agent_run_end(
        &self,
        success: bool,
        turns: u32,
        prompt_tokens: u64,
        completion_tokens: u64,
        tool_calls: u32,
        tool_errors: u32,
        wall_ms: i64,
        interrupt_reason: Option<String>,
    ) {
        let seq = self.next_seq();
        let event = self.build_event(
            seq,
            TrajectoryPayload::AgentRunEnd {
                success,
                turns,
                prompt_tokens,
                completion_tokens,
                tool_calls,
                tool_errors,
                wall_ms,
                interrupt_reason,
            },
        );
        self.persist(event).await;
    }

    /// Record an orchestrator-level error not tied to a single tool call
    /// (model API failure, budget exceeded, etc.).
    pub async fn record_error(&self, message: impl Into<String>, source: Option<String>) {
        let seq = self.next_seq();
        let event = self.build_event(
            seq,
            TrajectoryPayload::Error { message: message.into(), source },
        );
        self.persist(event).await;
    }

    fn next_seq(&self) -> i32 {
        self.seq.fetch_add(1, Ordering::SeqCst)
    }

    fn build_event(&self, seq: i32, payload: TrajectoryPayload) -> TrajectoryEvent {
        TrajectoryEvent {
            conversation_id: self.conversation_id.clone(),
            agent_id: self.agent_id.clone(),
            parent_agent_id: self.parent_agent_id.clone(),
            run_id: Some(self.run_id.clone()),
            seq,
            ts_ms: now_ms(),
            payload,
        }
    }

    async fn persist(&self, event: TrajectoryEvent) {
        let kind = event.payload.kind();
        let conv = event.conversation_id.clone();
        let agent = event.agent_id.clone();
        let seq = event.seq;

        // Broadcast to live subscribers BEFORE the repo write. Reordering is
        // safe for two reasons: the broadcast is fire-and-forget (no await
        // on subscriber consumption — tokio's broadcast::send returns
        // immediately whether the buffer drains or not), and downstream
        // subscribers must already tolerate seeing live events strictly
        // before the row appears in SQLite (the inverse — DB-then-broadcast
        // — would force every subscriber to do its own read-after-write
        // dance for ordering, which is more expensive than nothing.).
        // Errors here are silently swallowed: `send` only fails when there
        // are zero live receivers, which is the most common case in
        // single-process embeddings + headless evals.
        if let Some(sender) = self.broadcast.as_ref() {
            let _ = sender.send(event.clone());
        }

        if let Err(err) = self.repo.record(event).await {
            tracing::warn!(
                conversation = %conv,
                agent = %agent,
                seq,
                kind,
                error = %err,
                "trajectory record failed (telemetry only — agent run continues)"
            );
        }
    }
}

fn tool_call_id(tool_call: &ToolCallFull) -> String {
    tool_call
        .call_id
        .as_ref()
        .map(|id| id.as_str().to_string())
        .unwrap_or_else(|| format!("anon-{}", tool_name_str(&tool_call.name)))
}
fn tool_result_is_error(result: &ToolResult) -> bool {
    result.output.is_error
}

/// Serialize a tool's output to JSON for the trajectory payload. Text and
/// JSON variants round-trip naturally; image/binary variants are summarized
/// (we don't want to store base64 blobs in a debug log).
fn tool_result_output_to_json(result: &ToolResult) -> serde_json::Value {
    let values: Vec<serde_json::Value> = result
        .output
        .values
        .iter()
        .map(|v| match v {
            ToolValue::Text(t) => serde_json::Value::String(t.clone()),
            ToolValue::Json(j) => j.clone(),
            ToolValue::Image(_) => serde_json::json!({"_kind": "image", "_omitted": true}),
            ToolValue::AI { value, conversation_id } => serde_json::json!({
                "_kind": "ai",
                "value": value,
                "conversation_id": conversation_id.to_string(),
            }),
            ToolValue::Empty => serde_json::Value::Null,
        })
        .collect();
    serde_json::json!({
        "is_error": result.output.is_error,
        "values": values,
    })
}

fn tool_name_str(name: &ToolName) -> String {
    name.as_str().to_string()
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use async_trait::async_trait;
    use forge_domain::{ToolCallArguments, ToolName, ToolOutput, ToolValue};
    use pretty_assertions::assert_eq;
    use serde_json::json;

    use super::*;

    /// Capture-everything fake repo for asserting on what the recorder
    /// emitted. Stores events in insertion order; `list` returns them
    /// filtered + sorted by `seq` to match the real repo's contract.
    #[derive(Default)]
    struct FakeRepo {
        events: Mutex<Vec<TrajectoryEvent>>,
    }

    #[async_trait]
    impl TrajectoryRepo for FakeRepo {
        async fn record(&self, event: TrajectoryEvent) -> anyhow::Result<()> {
            self.events.lock().unwrap().push(event);
            Ok(())
        }

        async fn list(
            &self,
            conversation_id: &str,
            agent_id: &str,
        ) -> anyhow::Result<Vec<TrajectoryEvent>> {
            let mut events: Vec<TrajectoryEvent> = self
                .events
                .lock()
                .unwrap()
                .iter()
                .filter(|e| e.conversation_id == conversation_id && e.agent_id == agent_id)
                .cloned()
                .collect();
            events.sort_by_key(|e| e.seq);
            events.sort_by_key(|e| e.seq);
            Ok(events)
        }

        async fn next_seq_for(
            &self,
            conversation_id: &str,
            agent_id: &str,
        ) -> anyhow::Result<i32> {
            let max_seq = self
                .events
                .lock()
                .unwrap()
                .iter()
                .filter(|e| e.conversation_id == conversation_id && e.agent_id == agent_id)
                .map(|e| e.seq)
                .max();
            Ok(max_seq.map(|s| s + 1).unwrap_or(0))
        }

        async fn list_for_conversation(
            &self,
            conversation_id: &str,
        ) -> anyhow::Result<Vec<TrajectoryEvent>> {
            let mut events: Vec<TrajectoryEvent> = self
                .events
                .lock()
                .unwrap()
                .iter()
                .filter(|e| e.conversation_id == conversation_id)
                .cloned()
                .collect();
            events.sort_by(|a, b| a.agent_id.cmp(&b.agent_id).then(a.seq.cmp(&b.seq)));
            Ok(events)
        }
    }

    fn make_tool_call(name: &str) -> ToolCallFull {
        ToolCallFull {
            name: ToolName::new(name),
            call_id: Some(forge_domain::ToolCallId::new("call-1")),
            arguments: ToolCallArguments::Parsed(json!({"path": "foo.txt"})),
            thought_signature: None,
        }
    }

    fn make_tool_result(name: &str, is_error: bool) -> ToolResult {
        ToolResult {
            name: ToolName::new(name),
            call_id: Some(forge_domain::ToolCallId::new("call-1")),
            output: ToolOutput {
                is_error,
                values: vec![ToolValue::Text("hi".into())],
            },
        }
    }

    /// Two sub-agents sharing the same (conversation, agent) -- exactly what a
    /// parallel `task` fan-out produces -- must mint distinct run_ids, and
    /// those ids must ride on every event they emit. This is the producer
    /// half of the sub-agent collision fix; the uploader half (keying buffers
    /// by run_id) is covered in `trajectory_upload`'s tests.
    #[tokio::test]
    async fn concurrent_siblings_mint_and_emit_distinct_run_ids() {
        let repo = Arc::new(FakeRepo::default());
        let a = TrajectoryRecorder::new(repo.clone(), "conv", "forge", Some("p".to_string()), 0);
        let b = TrajectoryRecorder::new(repo.clone(), "conv", "forge", Some("p".to_string()), 0);

        // Distinct at the source, shaped {conv}-{agent}-r{n}.
        assert_ne!(a.run_id, b.run_id, "siblings must mint distinct run_ids");
        assert!(a.run_id.starts_with("conv-forge-r"), "got {}", a.run_id);

        // ...and the id rides on every event each emits (build_event stamps it).
        a.record_error("boom-a", None).await;
        b.record_error("boom-b", None).await;
        let ids: std::collections::HashSet<Option<String>> = repo
            .list("conv", "forge")
            .await
            .unwrap()
            .iter()
            .map(|e| e.run_id.clone())
            .collect();
        assert_eq!(ids.len(), 2, "the two runs' events carry two distinct run_ids");
        assert!(ids.contains(&Some(a.run_id.clone())));
        assert!(ids.contains(&Some(b.run_id.clone())));
    }

    #[tokio::test]
    async fn records_tool_call_then_result_with_increasing_seq() {
        let repo = Arc::new(FakeRepo::default());
        let recorder = TrajectoryRecorder::new(
            repo.clone(),
            "conv-1",
            "agent-A",
            None,
            0,
        );

        let tc = make_tool_call("read");
        let result = make_tool_result("read", false);
        let call_seq = recorder.record_tool_call(&tc).await;
        recorder.record_tool_result(&tc, &result).await;

        let events = repo.list("conv-1", "agent-A").await.unwrap();
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].seq, call_seq);
        assert_eq!(events[1].seq, call_seq + 1);
        assert!(matches!(
            events[0].payload,
            TrajectoryPayload::ToolCall { .. }
        ));
        assert!(matches!(
            events[1].payload,
            TrajectoryPayload::ToolResult { .. }
        ));
    }

    #[tokio::test]
    async fn tool_result_propagates_is_error_flag() {
        let repo = Arc::new(FakeRepo::default());
        let recorder = TrajectoryRecorder::new(repo.clone(), "conv", "agent", None, 0);
        let tc = make_tool_call("read");
        recorder
            .record_tool_result(&tc, &make_tool_result("read", true))
            .await;

        let events = repo.list("conv", "agent").await.unwrap();
        let TrajectoryPayload::ToolResult { is_error, .. } = &events[0].payload else {
            panic!("expected ToolResult");
        };
        assert!(*is_error, "is_error should propagate from tool output");
    }

    #[tokio::test]
    async fn record_error_is_a_distinct_kind() {
        let repo = Arc::new(FakeRepo::default());
        let recorder = TrajectoryRecorder::new(repo.clone(), "conv", "agent", None, 0);
        recorder.record_error("model timed out", Some("openai".into())).await;

        let events = repo.list("conv", "agent").await.unwrap();
        let TrajectoryPayload::Error { message, source } = &events[0].payload else {
            panic!("expected Error");
        };
        assert_eq!(message, "model timed out");
        assert_eq!(source.as_deref(), Some("openai"));
    }

    #[tokio::test]
    async fn parent_agent_id_is_preserved_for_subagents() {
        let repo = Arc::new(FakeRepo::default());
        let recorder = TrajectoryRecorder::new(
            repo.clone(),
            "conv",
            "child",
            Some("root".into()),
            0,
        );
        recorder.record_tool_call(&make_tool_call("read")).await;
        let events = repo.list("conv", "child").await.unwrap();
        assert_eq!(events[0].parent_agent_id.as_deref(), Some("root"));
    }

    /// Regression test for #33 — when a parent agent dispatches a subagent
    /// via the Task tool, both should write to the *same* `TrajectoryRepo`
    /// under distinct `(conversation_id, agent_id)` scopes. Listing the
    /// full conversation should return events from BOTH agents, and the
    /// child's rows should carry `parent_agent_id` pointing at the parent.
    /// Before the fix the child run silently bypassed the recorder and
    /// only the parent's events were persisted.
    #[tokio::test]
    async fn parent_and_child_recorders_share_conversation_trajectory() {
        let repo = Arc::new(FakeRepo::default());

        let parent = TrajectoryRecorder::new(
            repo.clone(),
            "conv-1",
            "agent-parent",
            None,
            0,
        );
        let child = TrajectoryRecorder::new(
            repo.clone(),
            "conv-1",
            "agent-child",
            Some("agent-parent".into()),
            0,
        );

        // Parent makes a tool call (the Task dispatch itself).
        parent.record_tool_call(&make_tool_call("forge_tool_task")).await;
        // Child does its own work inside the subagent run.
        child.record_tool_call(&make_tool_call("read")).await;
        child
            .record_tool_result(&make_tool_call("read"), &make_tool_result("read", false))
            .await;

        let all = repo.list_for_conversation("conv-1").await.unwrap();

        let mut distinct_agents: Vec<&str> =
            all.iter().map(|e| e.agent_id.as_str()).collect();
        distinct_agents.sort();
        distinct_agents.dedup();
        assert_eq!(
            distinct_agents,
            vec!["agent-child", "agent-parent"],
            "both parent and child agent_ids must appear in the conversation trajectory"
        );

        let child_rows: Vec<&TrajectoryEvent> = all
            .iter()
            .filter(|e| e.agent_id == "agent-child")
            .collect();
        assert!(!child_rows.is_empty(), "expected child rows in trajectory");
        for row in &child_rows {
            assert_eq!(
                row.parent_agent_id.as_deref(),
                Some("agent-parent"),
                "every child row must reference its parent agent_id"
            );
        }

        let parent_rows: Vec<&TrajectoryEvent> = all
            .iter()
            .filter(|e| e.agent_id == "agent-parent")
            .collect();
        assert!(!parent_rows.is_empty(), "expected parent rows in trajectory");
        for row in &parent_rows {
            assert!(
                row.parent_agent_id.is_none(),
                "parent (root) rows must not have parent_agent_id"
            );
        }
    }

    /// Issue #39 wiring: every event recorded must also fan out to live
    /// broadcast subscribers in the same order they're persisted. The
    /// broadcast write happens BEFORE the repo write so subscribers see
    /// events with strictly less latency than a poller would.
    #[tokio::test]
    async fn broadcast_fans_each_persisted_event_to_subscribers() {
        let repo = Arc::new(FakeRepo::default());
        let hub = TrajectoryHub::with_capacity(16);
        let mut rx = hub.subscribe();
        let recorder = TrajectoryRecorder::new(repo.clone(), "conv-1", "agent", None, 0)
            .with_broadcast(hub.sender());

        recorder.record_tool_call(&make_tool_call("read")).await;
        recorder
            .record_tool_result(&make_tool_call("read"), &make_tool_result("read", false))
            .await;
        recorder.record_error("boom", Some("openai".into())).await;

        // All three events must arrive on the receiver in recording order.
        let evt1 = tokio::time::timeout(std::time::Duration::from_millis(50), rx.recv())
            .await
            .unwrap()
            .unwrap();
        let evt2 = tokio::time::timeout(std::time::Duration::from_millis(50), rx.recv())
            .await
            .unwrap()
            .unwrap();
        let evt3 = tokio::time::timeout(std::time::Duration::from_millis(50), rx.recv())
            .await
            .unwrap()
            .unwrap();

        assert_eq!(evt1.payload.kind(), "tool_call");
        assert_eq!(evt2.payload.kind(), "tool_result");
        assert_eq!(evt3.payload.kind(), "error");
        // Same seq sequence the repo writes get.
        let persisted = repo.list("conv-1", "agent").await.unwrap();
        assert_eq!(
            persisted.iter().map(|e| e.seq).collect::<Vec<_>>(),
            vec![evt1.seq, evt2.seq, evt3.seq],
            "broadcast and repo must agree on seq ordering"
        );
    }

    /// Two subscribers on the same hub must each observe every event.
    /// The broadcast::Sender::send() return value is ignored for the
    /// "no subscribers" case, but two attached subscribers must both
    /// receive every published event.
    #[tokio::test]
    async fn broadcast_delivers_to_all_subscribers() {
        let repo = Arc::new(FakeRepo::default());
        let hub = TrajectoryHub::with_capacity(16);
        let mut rx_a = hub.subscribe();
        let mut rx_b = hub.subscribe();
        let recorder = TrajectoryRecorder::new(repo.clone(), "conv-1", "agent", None, 0)
            .with_broadcast(hub.sender());

        recorder.record_tool_call(&make_tool_call("read")).await;

        let from_a = tokio::time::timeout(std::time::Duration::from_millis(50), rx_a.recv())
            .await
            .unwrap()
            .unwrap();
        let from_b = tokio::time::timeout(std::time::Duration::from_millis(50), rx_b.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(from_a, from_b);
    }

    /// A recorder with no broadcast attached must keep the SQLite write
    /// path working — defensive for tests + any embedder that doesn't
    /// run the live subscription pipeline.
    #[tokio::test]
    async fn recorder_without_broadcast_still_persists() {
        let repo = Arc::new(FakeRepo::default());
        let recorder = TrajectoryRecorder::new(repo.clone(), "conv-1", "agent", None, 0);
        recorder.record_tool_call(&make_tool_call("read")).await;
        let events = repo.list("conv-1", "agent").await.unwrap();
        assert_eq!(events.len(), 1);
    }

    /// `TrajectoryHub::subscriber_count` reflects active receivers and
    /// drops to zero when they go out of scope. The SDK uses this gate
    /// before serialising payloads on a hot path.
    #[tokio::test]
    async fn hub_subscriber_count_tracks_live_receivers() {
        let hub = TrajectoryHub::with_capacity(4);
        assert_eq!(hub.subscriber_count(), 0);
        let rx_a = hub.subscribe();
        assert_eq!(hub.subscriber_count(), 1);
        {
            let _rx_b = hub.subscribe();
            assert_eq!(hub.subscriber_count(), 2);
        }
        assert_eq!(hub.subscriber_count(), 1);
        drop(rx_a);
        assert_eq!(hub.subscriber_count(), 0);
    }
}
