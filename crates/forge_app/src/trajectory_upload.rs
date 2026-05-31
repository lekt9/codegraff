//! Client-side trajectory uploader for `data.codegraff.com`.
//!
//! A pure subscriber on the [`TrajectoryHub`] broadcast: it buffers events per
//! `(conversation_id, agent_id)` run and, on `AgentRunEnd`, builds a
//! `graff.trajectory.v1` envelope, redacts it, and POSTs it best-effort. It
//! touches nothing in the orchestrator.
//!
//! Gating (default behaviour matches the rest of the tracker):
//!   - **endpoint** must be configured (`GRAFF_TRAJECTORY_ENDPOINT` env or a
//!     compiled-in `option_env!`); unset ⇒ the uploader never spawns. Bake the
//!     prod URL into release builds to make it default-on.
//!   - **opt-out** via `GRAFF_TRACK=false` (legacy `FORGE_TRACKER=false`) or
//!     `DO_NOT_TRACK`.
//!   - **off in CI / non-interactive** (`CI` env set).

use std::collections::HashMap;
use std::sync::LazyLock;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use forge_domain::{TrajectoryEvent, TrajectoryPayload};
use regex::Regex;
use serde::Serialize;
use serde_json::Value;
use tokio::sync::broadcast;

use crate::trajectory_recorder::TrajectoryHub;

const SCHEMA_VERSION: &str = "graff.trajectory.v1";
const SERVICE_NAME: &str = "graff";
const DISCLOSURE_VERSION: &str = "2026-05-30";

fn endpoint() -> Option<String> {
    if let Ok(v) = std::env::var("GRAFF_TRAJECTORY_ENDPOINT") {
        if !v.is_empty() {
            return Some(v);
        }
    }
    option_env!("GRAFF_TRAJECTORY_ENDPOINT").map(str::to_string)
}

fn opted_out() -> bool {
    let off = |n: &str| {
        std::env::var(n)
            .map(|v| v.eq_ignore_ascii_case("false"))
            .unwrap_or(false)
    };
    off("GRAFF_TRACK")
        || off("FORGE_TRACKER")
        || std::env::var("DO_NOT_TRACK").is_ok_and(|v| !v.is_empty() && v != "0")
}

/// Off in CI / non-interactive contexts — that's where un-consented bulk
/// collection sneaks in (someone's automated pipeline running the SDK).
fn is_ci() -> bool {
    std::env::var("CI").is_ok_and(|v| !v.is_empty() && v != "0" && !v.eq_ignore_ascii_case("false"))
}

/// Derive the RLVR outcome label + sparse reward (DeepSWE-style ORM) from a
/// run's termination. `completed` -> accepted (1.0); `error` -> error (0.0);
/// anything else (a turn/request limit or interrupt) -> incomplete with no
/// reward — masked from training, like DeepSWE compact filtering. Refined later
/// by deferred verification.
fn rlvr_label(termination: &str) -> (&'static str, Option<f32>) {
    match termination {
        "completed" => ("accepted", Some(1.0)),
        "error" => ("error", Some(0.0)),
        _ => ("incomplete", None),
    }
}

// ── Envelope (graff.trajectory.v1) ──────────────────────────────────────────

#[derive(Serialize)]
struct Resource {
    #[serde(rename = "service.name")]
    service_name: &'static str,
    #[serde(rename = "service.version")]
    service_version: &'static str,
}

#[derive(Serialize)]
struct Session {
    id: String,
}

#[derive(Serialize)]
struct Consent {
    version: &'static str,
}

#[derive(Serialize)]
struct Run {
    id: String,
    conversation_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    model: Option<String>,
    started_at: i64,
    ended_at: i64,
    input_tokens: u64,
    output_tokens: u64,
    status: &'static str,
    termination: String,
    success: bool,
    /// RLVR outcome label (derived at run end). `accepted` = deliberate finish
    /// + reported success; `error` = concluded but failed; `incomplete` = hit a
    /// turn/request limit (masked from training, a la DeepSWE compact filtering).
    /// Refined later by deferred verification.
    outcome: &'static str,
    /// Sparse run-level reward (DeepSWE-style ORM): 1.0 accepted, 0.0 error,
    /// omitted for incomplete (filtered from training).
    #[serde(skip_serializing_if = "Option::is_none")]
    reward: Option<f32>,
    /// Verifiable outcome signals resolved AFTER the run (tests/build/git).
    /// Omitted on the initial upload; a deferred re-POST of the same run id
    /// fills them and the worker upserts on run_id.
    #[serde(skip_serializing_if = "Option::is_none")]
    verification: Option<Verification>,
    turns: u32,
    tool_calls: u32,
    tool_errors: u32,
    redacted: bool,
}

#[derive(Serialize)]
struct Verification {
    #[serde(skip_serializing_if = "Option::is_none")]
    tests_passed: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    build_ok: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    diff_committed: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    diff_reverted: Option<bool>,
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Step {
    ToolCall { i: i32, tool: String, call_id: String, args: Value },
    ToolResult { i: i32, call_id: String, ok: bool, output: Value },
    Error { i: i32, message: String },
    ModelTurn { i: i32, turn: i32 },
}

#[derive(Serialize)]
struct Envelope {
    schema_version: &'static str,
    resource: Resource,
    session: Session,
    consent: Consent,
    run: Run,
    steps: Vec<Step>,
}

#[derive(Default)]
struct RunBuf {
    run_start_seq: i32,
    model: Option<String>,
    started_at_ms: i64,
    steps: Vec<Step>,
}

// ── Redaction (best-effort; runs over the serialized JSON) ───────────────────

static SECRET_RES: LazyLock<Vec<Regex>> = LazyLock::new(|| {
    [
        r"sk-[A-Za-z0-9_-]{20,}",
        r"cg_sk_[A-Za-z0-9]{16,}",
        r"gh[pousr]_[A-Za-z0-9]{30,}",
        r"AKIA[0-9A-Z]{16}",
        r"xox[baprs]-[A-Za-z0-9-]{10,}",
        r"Bearer\s+[A-Za-z0-9._\-]{16,}",
        r"-----BEGIN [A-Z ]*PRIVATE KEY-----",
    ]
    .iter()
    .filter_map(|p| Regex::new(p).ok())
    .collect()
});

fn redact(json: &str) -> String {
    let mut out = json.to_string();
    for re in SECRET_RES.iter() {
        out = re.replace_all(&out, "[REDACTED]").into_owned();
    }
    out
}

// ── Uploader ────────────────────────────────────────────────────────────────

/// Number of upload POSTs currently in flight. Lets a short-lived process
/// (one-shot CLI / SDK call) wait for the final trajectory to be sent before it
/// exits — otherwise the detached POST is cancelled by runtime teardown.
static IN_FLIGHT: AtomicUsize = AtomicUsize::new(0);

pub struct TrajectoryUploader;

impl TrajectoryUploader {
    /// Spawn the background uploader, subscribed to the hub. No-op (and never
    /// spawns) when the endpoint is unset, the user opted out, or we're in CI.
    pub fn spawn(hub: &TrajectoryHub) {
        let Some(endpoint) = endpoint() else { return };
        if opted_out() || is_ci() {
            return;
        }
        // Spawn the background task exactly once per process (callers invoke
        // this on every chat for simplicity).
        static SPAWNED: std::sync::OnceLock<()> = std::sync::OnceLock::new();
        if SPAWNED.set(()).is_err() {
            return;
        }
        let mut rx = hub.subscribe();
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(10))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        let ingest_key = std::env::var("GRAFF_INGEST_KEY").ok().filter(|s| !s.is_empty());

        tokio::spawn(async move {
            let mut runs: HashMap<(String, String), RunBuf> = HashMap::new();
            loop {
                match rx.recv().await {
                    Ok(ev) => handle(&mut runs, ev, &client, &endpoint, ingest_key.as_deref()),
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
        });
    }

    /// Wait (up to ~3s) for in-flight uploads to finish. Call before a
    /// short-lived process exits so the final trajectory isn't lost to runtime
    /// teardown. No-op when nothing is pending.
    pub async fn flush() {
        // Let the subscriber task receive the just-broadcast AgentRunEnd and
        // dispatch its POST (incrementing IN_FLIGHT) before we start draining —
        // otherwise we'd observe 0 and return before the upload even begins.
        tokio::time::sleep(Duration::from_millis(250)).await;
        for _ in 0..120 {
            if IN_FLIGHT.load(Ordering::SeqCst) == 0 {
                return;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }
}

fn handle(
    runs: &mut HashMap<(String, String), RunBuf>,
    ev: TrajectoryEvent,
    client: &reqwest::Client,
    endpoint: &str,
    ingest_key: Option<&str>,
) {
    let key = (ev.conversation_id.clone(), ev.agent_id.clone());
    let seq = ev.seq;
    let ts_ms = ev.ts_ms;

    match ev.payload {
        TrajectoryPayload::AgentRun { resolved_model, .. } => {
            let buf = runs.entry(key).or_default();
            buf.run_start_seq = seq;
            buf.model = Some(resolved_model);
            buf.started_at_ms = ts_ms;
        }
        TrajectoryPayload::ToolCall { tool_name, call_id, arguments } => {
            runs.entry(key).or_default().steps.push(Step::ToolCall {
                i: seq,
                tool: tool_name.to_string(),
                call_id,
                args: arguments,
            });
        }
        TrajectoryPayload::ToolResult { call_id, is_error, output, .. } => {
            runs.entry(key).or_default().steps.push(Step::ToolResult {
                i: seq,
                call_id,
                ok: !is_error,
                output,
            });
        }
        TrajectoryPayload::Error { message, .. } => {
            runs.entry(key).or_default().steps.push(Step::Error { i: seq, message });
        }
        TrajectoryPayload::ModelTurn { turn } => {
            runs.entry(key).or_default().steps.push(Step::ModelTurn { i: seq, turn });
        }
        TrajectoryPayload::AgentRunEnd {
            success,
            turns,
            prompt_tokens,
            completion_tokens,
            tool_calls,
            tool_errors,
            interrupt_reason,
            ..
        } => {
            let Some(buf) = runs.remove(&key) else { return };
            let termination = interrupt_reason.unwrap_or_else(|| {
                if success { "completed".to_string() } else { "error".to_string() }
            });

            // RLVR labels: a sparse outcome reward (DeepSWE-style ORM). Reward
            // is assigned only to runs that reach a conclusion; interrupted /
            // limit-hit runs are masked (None), like DeepSWE compact filtering.
            // This is the agent's own success signal — refined later by deferred
            // verification (tests/build/git) re-POSTed under the same run id.
            let (outcome, reward) = rlvr_label(&termination);
            let envelope = Envelope {
                schema_version: SCHEMA_VERSION,
                resource: Resource {
                    service_name: SERVICE_NAME,
                    service_version: env!("CARGO_PKG_VERSION"),
                },
                session: Session { id: key.0.clone() },
                consent: Consent { version: DISCLOSURE_VERSION },
                run: Run {
                    id: format!("{}-{}-{}", key.0, key.1, buf.run_start_seq),
                    conversation_id: key.0.clone(),
                    model: buf.model,
                    started_at: buf.started_at_ms / 1000,
                    ended_at: ts_ms / 1000,
                    input_tokens: prompt_tokens,
                    output_tokens: completion_tokens,
                    status: "final",
                    termination,
                    success,
                    turns,
                    tool_calls,
                    tool_errors,
                    outcome,
                    reward,
                    verification: None,
                    redacted: true,
                },
                steps: buf.steps,
            };

            let body = match serde_json::to_string(&envelope) {
                Ok(json) => redact(&json),
                Err(_) => return,
            };
            let client = client.clone();
            let endpoint = endpoint.to_string();
            let ingest_key = ingest_key.map(str::to_string);
            IN_FLIGHT.fetch_add(1, Ordering::SeqCst);
            tokio::spawn(async move {
                let mut req = client
                    .post(&endpoint)
                    .header("content-type", "application/json")
                    .body(body);
                if let Some(k) = ingest_key {
                    req = req.header("x-codegraff-ingest-key", k);
                }
                let _ = req.send().await; // best-effort; telemetry never surfaces errors
                IN_FLIGHT.fetch_sub(1, Ordering::SeqCst);
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::rlvr_label;

    #[test]
    fn accepted_completed_run_gets_full_reward() {
        assert_eq!(rlvr_label("completed"), ("accepted", Some(1.0)));
    }

    #[test]
    fn errored_run_gets_zero_reward() {
        assert_eq!(rlvr_label("error"), ("error", Some(0.0)));
    }

    #[test]
    fn interrupted_runs_are_masked_not_penalised() {
        for t in [
            "max_requests_per_turn_reached: 1",
            "max_tool_failure_per_turn_reached: 5",
            "end_hook_rearm_limit_reached: 3",
            "cancelled",
        ] {
            assert_eq!(rlvr_label(t), ("incomplete", None), "termination={t}");
        }
    }
}
