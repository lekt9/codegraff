use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::sync::Arc;

use anyhow::Context as _;
use async_openai::types::responses as oai;
use forge_app::domain::{ChatCompletionMessage, ResultStream};
use forge_domain::BoxStream;
use futures::{SinkExt, StreamExt};
use reqwest::header::HeaderMap;
use thiserror::Error;
use tokio::sync::{Mutex, mpsc};
use tokio_stream::wrappers::ReceiverStream;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
#[cfg(test)]
use tokio_tungstenite::tungstenite::error::UrlError;
use tokio_tungstenite::tungstenite::{Error as WsError, Message};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async};
use tracing::{debug, info, warn};
use url::Url;

use crate::provider::IntoDomain;

type WebSocket = WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>;

/// Per-conversation continuation state for the Responses WebSocket transport.
///
/// Holds the most recent response id, the input prefix that was visible to the
/// server when that response was generated, and (optionally) a still-open
/// socket carried over from the previous turn. Together these let a follow-up
/// turn send only delta input items + `previous_response_id` and skip a fresh
/// TLS handshake.
#[derive(Default)]
struct SessionState {
    previous_response_id: Option<String>,
    input_len: usize,
    input_signature: u64,
    socket: Option<WebSocket>,
    /// Sticky backend-routing token captured from the chatgpt.com Codex
    /// backend's `x-codex-turn-state` response header on the WS upgrade.
    /// Mirrors upstream `openai/codex`'s `ModelClientSession::turn_state`:
    /// the value is stored once per session (set-once semantic from the
    /// server's perspective — the chatgpt backend uses it to route
    /// subsequent requests to the same shard) and replayed on every
    /// follow-on request within the conversation.
    ///
    /// `None` when the server hasn't sent a value yet (e.g. before the
    /// first upgrade) or when the provider is non-Codex.
    turn_state: Option<String>,
}

#[derive(Clone, Default)]
pub(super) struct Session {
    state: Arc<Mutex<SessionState>>,
}

impl Session {
    /// Mutates `request` for continuation when the cached prefix is intact.
    ///
    /// On a hit, the request is rewritten to contain only the delta items
    /// (tool outputs and new user messages) plus `previous_response_id`. On a
    /// miss the cache is cleared and the request is left as a fresh turn.
    /// `store` is always set to `false` so the connection-local cache holds
    /// the response state without persisting on the server.
    pub(super) async fn prepare_request(
        &self,
        request: &mut oai::CreateResponse,
    ) -> anyhow::Result<()> {
        request.store = Some(false);

        let (prev_id, prev_len, prev_sig) = {
            let state = self.state.lock().await;
            let Some(prev_id) = state.previous_response_id.clone() else {
                return Ok(());
            };
            (prev_id, state.input_len, state.input_signature)
        };

        match input_prefix_signature(request, prev_len)? {
            Some(sig) if sig == prev_sig => {}
            _ => {
                self.clear().await;
                return Ok(());
            }
        }

        let Some(delta) = continuation_delta(request, prev_len) else {
            self.clear().await;
            return Ok(());
        };

        request.previous_response_id = Some(prev_id);
        request.input = oai::InputParam::Items(delta);
        // Keep `instructions` and `prompt_cache_key` from the original request.
        // The OpenAI docs say `instructions` doesn't *need* to be re-sent
        // when chained via `previous_response_id`, but the openai/codex
        // reference client (codex-rs/core/src/client.rs:1240) preserves
        // them on every turn via `..payload` spread, and the chatgpt.com
        // Codex backend appears to require it (stripping caused
        // EmptyCompletion errors on continuation).
        Ok(())
    }

    async fn take_socket(
        &self,
        websocket_url: &Url,
        mut headers: HeaderMap,
    ) -> anyhow::Result<(WebSocket, bool)> {
        // Snapshot the stored sticky routing token (if any) before
        // releasing the state lock — we want a copy to inject into the
        // outgoing request without holding the lock across the
        // `connect_async` await.
        let pending_turn_state = {
            let mut state = self.state.lock().await;
            if let Some(socket) = state.socket.take() {
                // Reused-socket fast path. Mirrors codex-rs's
                // `SessionTelemetry::record_websocket_connect` reuse=true event.
                info!(
                    event.kind = "codex.websocket_connect",
                    reused = true,
                    success = true,
                    "OpenAI Responses WebSocket reused warm session socket"
                );
                return Ok((socket, true));
            }
            state.turn_state.clone()
        };

        // Replay the captured `x-codex-turn-state` on this upgrade so the
        // chatgpt backend can route the new socket to the same shard.
        // Only when the value is non-empty and the caller hasn't already
        // set the header itself (allowing test/provider overrides).
        if let Some(value) = pending_turn_state
            .as_deref()
            .filter(|v| !v.is_empty())
            && !headers.contains_key("x-codex-turn-state")
            && let Ok(header_value) = reqwest::header::HeaderValue::from_str(value)
        {
            headers.insert(
                reqwest::header::HeaderName::from_static("x-codex-turn-state"),
                header_value,
            );
        }

        let start = std::time::Instant::now();
        let request = websocket_request(websocket_url, headers)?;
        let (mut socket, response) = match connect_async(request).await {
            Ok(pair) => pair,
            Err(error) => {
                let duration_ms = start.elapsed().as_millis() as u64;
                warn!(
                    event.kind = "codex.websocket_connect",
                    reused = false,
                    success = false,
                    duration_ms,
                    error.message = %error,
                    "OpenAI Responses WebSocket connect failed"
                );
                return Err(map_connect_error(error, websocket_url));
            }
        };
        let duration_ms = start.elapsed().as_millis() as u64;
        let status_code = response.status().as_u16();

        info!(
            event.kind = "codex.websocket_connect",
            reused = false,
            success = true,
            duration_ms,
            http.response.status_code = status_code,
            "OpenAI Responses WebSocket upgrade complete"
        );
        debug!(
            status = %response.status(),
            "Connected to OpenAI Responses WebSocket"
        );

        // Capture the sticky routing token from the server's response
        // headers (if present) so subsequent reconnects on this session
        // get routed to the same backend shard. Mirrors codex-rs's
        // `ModelClientSession::turn_state` capture in `spawn_response_stream`.
        // Done before the immediate-close probe below because the upgrade
        // response carries the routing token even when the server is
        // about to immediately close us — useful diagnostic context.
        if let Some(turn_state) = response
            .headers()
            .get("x-codex-turn-state")
            .and_then(|v| v.to_str().ok())
            .filter(|v| !v.is_empty())
            .map(str::to_string)
        {
            self.state.lock().await.turn_state = Some(turn_state);
        }

        // Probe for an immediate-close handshake rejection. The chatgpt.com
        // backend sometimes accepts the WS upgrade and then immediately
        // sends a Close frame with a policy reason ("rate limited",
        // "auth invalid", etc) instead of failing the upgrade outright.
        // Mirrors upstream `openai/codex`'s `probe_handshake` /
        // `ResponsesWebsocketProbe::immediate_close` diagnostic. Bounded
        // wait so a fresh server that *isn't* about to close us doesn't
        // pay any meaningful latency.
        if let Some(close) =
            wait_for_immediate_close(&mut socket, IMMEDIATE_CLOSE_PROBE_TIMEOUT).await
        {
            debug!(
                code = %close.code,
                reason = %close.reason,
                "OpenAI Responses WebSocket: server sent immediate close after upgrade"
            );
            return Err(ConnectError::with_source(
                websocket_url,
                anyhow::anyhow!(
                    "OpenAI Responses WebSocket: server sent immediate close \
                     (code={}, reason=\"{}\") after upgrade",
                    close.code,
                    close.reason,
                ),
            )
            .into());
        }

        Ok((socket, false))
    }

    async fn complete_turn(
        &self,
        response_id: String,
        input_len: usize,
        input_signature: u64,
        socket: WebSocket,
    ) {
        let mut state = self.state.lock().await;
        state.previous_response_id = Some(response_id);
        state.input_len = input_len;
        state.input_signature = input_signature;
        state.socket = Some(socket);
    }

    pub(super) async fn clear(&self) {
        let mut state = self.state.lock().await;
        *state = SessionState::default();
    }

    /// Captures `x-codex-turn-state` from an HTTP/SSE response onto the
    /// per-conversation session, mirroring the WS-upgrade capture in
    /// [`Self::take_socket`]. Cross-transport completion: if the chatgpt.com
    /// backend returns a routing token on the HTTP fallback path, a future
    /// turn that re-engages the WS transport (e.g. after the sticky
    /// `ws_disabled` flag is cleared) replays the captured value so the
    /// conversation stays pinned to the same backend shard.
    ///
    /// Set-once per session — additional calls with the same value are
    /// idempotent. Logs at `debug` and silently drops empty / invalid
    /// values; the HTTP path is the fallback transport, so a missing or
    /// malformed header is never a hard error.
    pub(super) async fn record_turn_state_from_http_response(
        &self,
        response_headers: &reqwest::header::HeaderMap,
    ) {
        let Some(turn_state) = response_headers
            .get("x-codex-turn-state")
            .and_then(|v| v.to_str().ok())
            .filter(|v| !v.is_empty())
            .map(str::to_string)
        else {
            return;
        };
        let mut state = self.state.lock().await;
        if state.turn_state.as_deref() == Some(turn_state.as_str()) {
            // Already captured — set-once semantic on the server side
            // means a re-emit is the same value; skip the noisy log.
            return;
        }
        debug!(
            transport = "http",
            "captured x-codex-turn-state from Codex HTTP response"
        );
        state.turn_state = Some(turn_state);
    }

    /// Connection-only prewarm: open a fresh Responses WebSocket
    /// connection and stash it on the session pool so the first real
    /// turn doesn't pay the TLS handshake + WS upgrade latency.
    ///
    /// Mirrors upstream `openai/codex`'s `preconnect_websocket`. We
    /// stop short of the full `prewarm_websocket` flow (which also
    /// sends a `response.create { generate: false }` stub to prime a
    /// `previous_response_id`) — the connection-only variant captures
    /// roughly 80% of the latency win without engaging the backend's
    /// generation pipeline at all, so it's safer to ship.
    ///
    /// No-op if the session already has a cached warm socket. Any
    /// error during the upgrade is swallowed (best-effort) since the
    /// first real turn will retry with normal connect / fallback
    /// semantics.
    ///
    /// `#[allow(dead_code)]`: invoked by
    /// [`super::repository::OpenAIResponsesProvider::preconnect_websocket`]
    /// (the public API), which is itself exposed for the TUI/CLI session-
    /// startup path. Until that wiring lands as a separate PR no
    /// non-test caller exists in-crate, so the `cargo check --lib`
    /// dead-code lint flags it under CI's `-D warnings`. Removing the
    /// allow once the startup path is wired is a no-op.
    #[allow(dead_code)]
    pub(super) async fn preconnect(&self, websocket_url: &Url, headers: HeaderMap) {
        if self.state.lock().await.socket.is_some() {
            debug!("Skip preconnect: session already has a warm socket");
            return;
        }

        match self.take_socket(websocket_url, headers).await {
            Ok((socket, reused)) => {
                if !reused {
                    debug!("Preconnect: WS socket opened and being stashed onto session pool");
                    self.state.lock().await.socket = Some(socket);
                }
            }
            Err(error) => {
                // Prewarm is best-effort. Log + drop. The next real
                // turn will reconnect via the regular path and surface
                // any genuine error there with full diagnostics.
                debug!(
                    error.message = %error,
                    "Preconnect failed; will reconnect on first real turn"
                );
            }
        }
    }

    #[cfg(test)]
    async fn seed_for_test(&self, response_id: String, input_len: usize, input_signature: u64) {
        let mut state = self.state.lock().await;
        state.previous_response_id = Some(response_id);
        state.input_len = input_len;
        state.input_signature = input_signature;
    }

    #[cfg(test)]
    async fn previous_response_id_for_test(&self) -> Option<String> {
        self.state.lock().await.previous_response_id.clone()
    }
}

/// Mutable state carried by the dispatcher loop while a single response is
/// streaming. After the loop exits this is consulted to decide whether to
/// stash the socket back on the session for reuse.
struct ActiveResponse {
    session: Session,
    input_len: usize,
    input_signature: u64,
    response_id: Option<String>,
    terminal_success: bool,
    terminated: bool,
}

/// Error emitted when the WebSocket cannot be opened or the initial
/// `response.create` event cannot be sent. This is the trigger for the HTTP
/// fallback path in `repository.rs` — mid-stream errors propagate as plain
/// `anyhow::Error`s instead.
#[derive(Debug, Error)]
#[error("OpenAI Responses WebSocket connect failed for {url}")]
pub(super) struct ConnectError {
    url: String,
    #[source]
    source: Option<anyhow::Error>,
}

impl ConnectError {
    fn with_source(url: &Url, source: anyhow::Error) -> Self {
        Self { url: url.to_string(), source: Some(source) }
    }
}

/// Arguments required to stream a Responses API request over WebSocket.
pub(super) struct ChatRequest {
    responses_url: Url,
    headers: HeaderMap,
    request: oai::CreateResponse,
    client_metadata: Option<std::collections::HashMap<String, String>>,
    full_input_len: usize,
    input_signature: u64,
}

impl ChatRequest {
    /// Creates WebSocket chat request arguments from an HTTP Responses request.
    pub(super) fn new(
        responses_url: Url,
        headers: HeaderMap,
        request: oai::CreateResponse,
        client_metadata: Option<std::collections::HashMap<String, String>>,
        full_input_len: usize,
        input_signature: u64,
    ) -> Self {
        Self {
            responses_url,
            headers,
            request,
            client_metadata,
            full_input_len,
            input_signature,
        }
    }
}

/// Streams a Responses API request over a WebSocket connection.
///
/// On success returns a stream of domain `ChatCompletionMessage`s emitted via
/// the same converter as the HTTP path. On any failure — connect-time *or*
/// mid-stream — flips `ws_disabled` so the caller (and every subsequent
/// turn in this process) routes through HTTP. Mirrors codex-rs's
/// `disable_websockets` AtomicBool, which is sticky for the rest of the
/// session once tripped.
pub(super) async fn chat(
    chat_request: ChatRequest,
    session: Session,
    ws_disabled: std::sync::Arc<std::sync::atomic::AtomicBool>,
) -> ResultStream<ChatCompletionMessage, anyhow::Error> {
    let ChatRequest {
        responses_url,
        headers,
        request,
        client_metadata,
        full_input_len,
        input_signature,
    } = chat_request;
    let websocket_url = websocket_url_from_responses_url(&responses_url)?;
    let create_event = response_create_event(&request, client_metadata.as_ref())?;
    let (mut socket, reused) = match session.take_socket(&websocket_url, headers).await {
        Ok(pair) => pair,
        Err(error) => {
            ws_disabled.store(true, std::sync::atomic::Ordering::Release);
            return Err(error);
        }
    };
    debug!(reused, "Using OpenAI Responses WebSocket connection");

    let send_start = std::time::Instant::now();
    let payload_bytes = create_event.len() as u64;
    if let Err(error) = socket.send(Message::Text(create_event.into())).await {
        let duration_ms = send_start.elapsed().as_millis() as u64;
        warn!(
            event.kind = "codex.websocket_request",
            success = false,
            duration_ms,
            payload_bytes,
            error.message = %error,
            "OpenAI Responses WebSocket: failed to send response.create"
        );
        session.clear().await;
        ws_disabled.store(true, std::sync::atomic::Ordering::Release);
        return Err(ConnectError::with_source(
            &websocket_url,
            anyhow::Error::from(error)
                .context("Failed to send OpenAI Responses WebSocket create event"),
        )
        .into());
    }
    info!(
        event.kind = "codex.websocket_request",
        success = true,
        duration_ms = send_start.elapsed().as_millis() as u64,
        payload_bytes,
        "OpenAI Responses WebSocket: sent response.create"
    );

    let (tx, mut rx) = mpsc::channel::<anyhow::Result<super::response::StreamItem>>(64);
    let active = ActiveResponse {
        session,
        input_len: full_input_len,
        input_signature,
        response_id: None,
        terminal_success: false,
        terminated: false,
    };
    let ws_disabled_for_task = ws_disabled.clone();
    tokio::spawn(async move {
        if let Err(error) = run_websocket(socket, tx.clone(), active).await {
            // Mid-stream failure (idle timeout, connection reset, parse
            // error, …). Disable WebSocket transport for the rest of the
            // process so the orchestrator's next attempt — whether retry or
            // a fresh user turn — uses HTTP.
            ws_disabled_for_task.store(true, std::sync::atomic::Ordering::Release);
            let _ = tx.send(Err(error)).await;
        }
    });

    // Buffer the first item before returning `Ok(stream)`. Without this,
    // a failure that lands before the first business event leaks out
    // through the channel as a stream error and bypasses the
    // synchronous-Err arm in repository.rs::chat that's supposed to fall
    // back to HTTP for the same turn. Awaiting the first item makes
    // pre-first-frame failures (idle timeout waiting for `response.created`,
    // transport reset before any event lands, server hanging up immediately)
    // surface synchronously so the HTTP fallback fires as advertised.
    let first = match rx.recv().await {
        Some(Ok(item)) => item,
        Some(Err(error)) => return Err(error),
        None => {
            return Err(ConnectError::with_source(
                &websocket_url,
                anyhow::anyhow!(
                    "OpenAI Responses WebSocket closed before any event was received"
                ),
            )
            .into());
        }
    };

    let prefix = futures::stream::once(async move { Ok(first) });
    let rest = ReceiverStream::new(rx);
    let stream: BoxStream<super::response::StreamItem, anyhow::Error> =
        Box::pin(prefix.chain(rest));
    stream.into_domain()
}

/// Per-frame idle timeout while a response is in flight.
///
/// If the server stops sending events for this long, treat the socket as
/// stale, drop it, and surface a retryable error so the orchestrator can
/// open a fresh connection on the next turn. Without this guard, a silently
/// half-closed connection (e.g. server dropped us but the FIN was lost)
/// makes `socket.next().await` block forever.
///
/// 60 seconds is generous given that even a slow `effort=high` reasoning
/// turn streams reasoning_summary_text deltas every few seconds — true idle
/// of a full minute means something is genuinely wrong on the server side.
const STREAM_IDLE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

async fn run_websocket(
    mut socket: WebSocket,
    tx: mpsc::Sender<anyhow::Result<super::response::StreamItem>>,
    mut active: ActiveResponse,
) -> anyhow::Result<()> {
    let stream_start = std::time::Instant::now();
    loop {
        let next = match tokio::time::timeout(STREAM_IDLE_TIMEOUT, socket.next()).await {
            Ok(next) => next,
            Err(_elapsed) => {
                // Drop the (now likely-stale) socket but preserve the prior
                // turn's `previous_response_id` so a subsequent attempt can
                // still chain off it. The local `socket` is dropped on
                // function exit; `take_socket` already removed it from the
                // session, so nothing to clean there.
                warn!(
                    event.kind = "codex.websocket_event",
                    event.subkind = "idle_timeout",
                    success = false,
                    duration_ms = stream_start.elapsed().as_millis() as u64,
                    "OpenAI Responses WebSocket idle timeout"
                );
                return Err(forge_domain::Error::Retryable(anyhow::anyhow!(
                    "OpenAI Responses WebSocket idle for {}s with no events; treating as stale",
                    STREAM_IDLE_TIMEOUT.as_secs()
                ))
                .into());
            }
        };
        let Some(message) = next else {
            info!(
                event.kind = "codex.websocket_event",
                event.subkind = "stream_end",
                success = active.terminal_success,
                duration_ms = stream_start.elapsed().as_millis() as u64,
                "OpenAI Responses WebSocket stream ended"
            );
            break;
        };
        let message = match message {
            Ok(message) => message,
            Err(error) => {
                warn!(
                    event.kind = "codex.websocket_event",
                    event.subkind = "transport_error",
                    success = false,
                    duration_ms = stream_start.elapsed().as_millis() as u64,
                    error.message = %error,
                    "OpenAI Responses WebSocket transport error"
                );
                // Mid-stream WS errors (e.g. "Connection reset without closing
                // handshake" when the server / proxy drops the TCP connection)
                // are surfaced as `Retryable` so the orchestrator opens a
                // fresh socket on the next attempt instead of bubbling up to
                // the user. We do NOT clear the session here — the prior
                // turn's `previous_response_id` is still a valid chain
                // anchor, and clearing it would force the next turn to send
                // the full context from scratch even though only this turn's
                // socket failed.
                return Err(forge_domain::Error::Retryable(
                    anyhow::Error::from(error).context("OpenAI Responses WebSocket receive failed"),
                )
                .into());
            }
        };

        let parsed = match message {
            Message::Text(text) => parse_text_message(text.as_ref(), &mut active)?,
            Message::Binary(bytes) => {
                let text = std::str::from_utf8(bytes.as_ref())
                    .with_context(|| "OpenAI Responses WebSocket sent invalid UTF-8 binary data")?;
                parse_text_message(text, &mut active)?
            }
            Message::Ping(payload) => {
                socket
                    .send(Message::Pong(payload))
                    .await
                    .with_context(|| "Failed to send OpenAI Responses WebSocket pong")?;
                continue;
            }
            Message::Pong(_) | Message::Frame(_) => continue,
            Message::Close(_) => break,
        };

        let Some(parsed) = parsed else { continue };

        if parsed.terminal {
            // Mirrors codex-rs `SessionTelemetry::record_websocket_event`'s
            // per-message terminal event. `event.subkind` distinguishes a
            // successful `response.completed` / `response.incomplete` from
            // a server-rejected `response.failed` / `response.error`.
            if active.terminal_success {
                info!(
                    event.kind = "codex.websocket_event",
                    event.subkind = "response_completed",
                    success = true,
                    duration_ms = stream_start.elapsed().as_millis() as u64,
                    "OpenAI Responses WebSocket: response completed"
                );
            } else {
                warn!(
                    event.kind = "codex.websocket_event",
                    event.subkind = "response_failed",
                    success = false,
                    duration_ms = stream_start.elapsed().as_millis() as u64,
                    "OpenAI Responses WebSocket: response rejected by server"
                );
            }

            // Stash the warm socket back into the session cache *before*
            // forwarding the terminal event to the caller. Without this
            // ordering, the caller's stream sees the terminal item, decides
            // to start the next turn, and races against this task to put
            // the socket back — losing the race forces a fresh handshake.
            // Doing the stash first guarantees the next `take_socket()`
            // call sees the warm connection.
            if active.terminal_success {
                if let Some(response_id) = active.response_id.take() {
                    active
                        .session
                        .complete_turn(
                            response_id,
                            active.input_len,
                            active.input_signature,
                            socket,
                        )
                        .await;
                } else {
                    // terminal_success without a response_id is a parser bug —
                    // we can't safely chain off this turn, so wipe the session.
                    active.session.clear().await;
                }
            } else {
                // Server-rejected response (response.failed / response.error).
                // The prior turn's `previous_response_id` is still a valid
                // chain anchor, so leave it in place — only this turn's
                // socket is unusable, and we drop it by not stashing it.
            }

            // Receiver dropped is fine here — we're returning anyway.
            let _ = tx.send(Ok(parsed.item)).await;
            return Ok(());
        }

        tx.send(Ok(parsed.item))
            .await
            .map_err(|_| anyhow::anyhow!("OpenAI Responses WebSocket receiver dropped"))?;
    }

    // Socket closed without a terminal event. The current turn is incomplete
    // (no finish_reason will be emitted, so the orchestrator will retry via
    // `Error::EmptyCompletion`), but the prior turn's `previous_response_id`
    // is unrelated to this anomaly — leave the session alone so the next
    // attempt can still chain off it.
    Ok(())
}

struct ParsedItem {
    item: super::response::StreamItem,
    terminal: bool,
}

fn parse_text_message(
    text: &str,
    active: &mut ActiveResponse,
) -> anyhow::Result<Option<ParsedItem>> {
    let trimmed = text.trim();
    if trimmed.is_empty() || trimmed == "[DONE]" {
        return Ok(None);
    }

    let event: super::response::ResponsesStreamEvent = serde_json::from_str(trimmed)
        .with_context(|| format!("Failed to parse WebSocket event: {trimmed}"))?;

    let (item, terminal, terminal_success, response_id) = match event {
        super::response::ResponsesStreamEvent::Keepalive { .. }
        | super::response::ResponsesStreamEvent::Unknown(_) => return Ok(None),
        super::response::ResponsesStreamEvent::Ping { cost } => {
            let usage = forge_domain::Usage { cost: Some(cost), ..Default::default() };
            let item = super::response::StreamItem::Message(Box::new(
                ChatCompletionMessage::assistant(forge_domain::Content::part("")).usage(usage),
            ));
            (item, false, false, None)
        }
        super::response::ResponsesStreamEvent::Error(error_event) => {
            // Wrapped HTTP error sent over the WebSocket transport.
            // Translate to the same typed errors the HTTP path would have
            // produced so the orchestrator's retry / refresh / fallback
            // logic doesn't depend on which transport surfaced the error.
            return Err(super::response::map_wrapped_websocket_error(error_event));
        }
        super::response::ResponsesStreamEvent::ResponseCompleted { response } => {
            // Codex backend `response.completed` over WS. Mirrors the HTTP/SSE
            // handling in repository.rs: emit a terminal Message built via
            // `into_response_completed_message`, which encodes the `end_turn`
            // continue-turn signal as an absent finish_reason on the message.
            // When the server asks the turn to continue (end_turn == Some(false)),
            // leave the session non-terminal so the WS loop keeps reading.
            let end_turn = response.end_turn;
            let item = super::response::StreamItem::Message(Box::new(
                super::response::into_response_completed_message(response),
            ));
            let terminal = end_turn != Some(false);
            (item, terminal, terminal, None)
        }
        super::response::ResponsesStreamEvent::ResponseIncomplete { response } => {
            // Codex backend `response.incomplete` over WS. Surface as a hard
            // error so the orchestrator stops the turn instead of looping on a
            // truncated assistant message — same as the HTTP/SSE path.
            return Err(super::response::into_response_incomplete_error(
                response.incomplete_details.map(|d| d.reason),
            ));
        }
        super::response::ResponsesStreamEvent::Response(event) => {
            let response_id = response_id_from_event(&event);
            let success = matches!(
                *event,
                oai::ResponseStreamEvent::ResponseCompleted(_)
                    | oai::ResponseStreamEvent::ResponseIncomplete(_)
            );
            let terminal = success
                || matches!(
                    *event,
                    oai::ResponseStreamEvent::ResponseFailed(_)
                        | oai::ResponseStreamEvent::ResponseError(_)
                );
            (
                super::response::StreamItem::Event(event),
                terminal,
                success,
                response_id,
            )
        }
    };

    if let Some(response_id) = response_id {
        active.response_id = Some(response_id);
    }
    if terminal {
        active.terminated = true;
        active.terminal_success = terminal_success;
    }

    Ok(Some(ParsedItem { item, terminal }))
}

fn response_id_from_event(event: &oai::ResponseStreamEvent) -> Option<String> {
    match event {
        oai::ResponseStreamEvent::ResponseCreated(event) => Some(event.response.id.clone()),
        oai::ResponseStreamEvent::ResponseInProgress(event) => Some(event.response.id.clone()),
        oai::ResponseStreamEvent::ResponseCompleted(event) => Some(event.response.id.clone()),
        oai::ResponseStreamEvent::ResponseIncomplete(event) => Some(event.response.id.clone()),
        _ => None,
    }
}

/// Converts an HTTP Responses endpoint into its WebSocket equivalent.
pub(super) fn websocket_url_from_responses_url(responses_url: &Url) -> anyhow::Result<Url> {
    let mut url = responses_url.clone();
    match responses_url.scheme() {
        "https" => url
            .set_scheme("wss")
            .map_err(|_| anyhow::anyhow!("failed to set WebSocket URL scheme"))?,
        "http" => url
            .set_scheme("ws")
            .map_err(|_| anyhow::anyhow!("failed to set WebSocket URL scheme"))?,
        scheme => {
            return Err(anyhow::anyhow!(
                "unsupported Responses WebSocket scheme: {scheme}"
            ));
        }
    }
    Ok(url)
}

/// Builds the `response.create` payload by serializing the request, stripping
/// transport-only fields that are implied by the WebSocket connection itself,
/// optionally injecting Codex `client_metadata`, and tagging the event with
/// `"type": "response.create"`.
pub(super) fn response_create_event(
    request: &oai::CreateResponse,
    client_metadata: Option<&std::collections::HashMap<String, String>>,
) -> anyhow::Result<String> {
    let mut value = serde_json::to_value(request)
        .with_context(|| "Failed to serialize OpenAI Responses WebSocket request")?;
    let object = value.as_object_mut().ok_or_else(|| {
        anyhow::anyhow!("OpenAI Responses WebSocket request must be a JSON object")
    })?;

    object.remove("stream_options");
    object.remove("background");
    object.remove("stream");

    if let Some(metadata) = client_metadata {
        let mut map = serde_json::Map::with_capacity(metadata.len());
        for (k, v) in metadata {
            map.insert(k.clone(), serde_json::Value::String(v.clone()));
        }
        object.insert(
            "client_metadata".to_string(),
            serde_json::Value::Object(map),
        );
    }

    object.insert(
        "type".to_string(),
        serde_json::Value::String("response.create".to_string()),
    );

    serde_json::to_string(&value)
        .with_context(|| "Failed to encode OpenAI Responses WebSocket event")
}

/// Diagnostic information captured from a WebSocket Close frame the
/// server sent immediately after the upgrade handshake. Mirrors upstream
/// `openai/codex`'s `ResponsesWebsocketClose` (`code` + `reason`).
///
/// Stored in [`ConnectError`]'s message via the
/// `wait_for_immediate_close` probe so a server that accepts the upgrade
/// and then immediately rejects the connection by policy surfaces the
/// human-readable reason instead of an opaque "stream ended"-style
/// error.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ResponsesWebsocketClose {
    /// WebSocket close status code (RFC 6455 §7.4). Stringified so it
    /// composes with arbitrary `Display` output without further work.
    code: String,
    /// Human-readable reason, when the server sends one.
    reason: String,
}

/// Bound the immediate-close probe so a healthy connection doesn't pay
/// any meaningful latency. 50ms is enough to catch a server that's
/// already decided to reject us (the close frame would already be in
/// flight by the time `connect_async` resolved); legitimate first
/// events from the server only land after we send `response.create`,
/// so this can never falsely consume a real event.
const IMMEDIATE_CLOSE_PROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(50);

/// Polls the freshly-upgraded socket briefly for an immediate-close
/// frame from the server.
///
/// Returns `Some(close)` when the server sends a Close frame within
/// `timeout`; the caller should surface the reason instead of
/// proceeding. Returns `None` for any other outcome — timeout
/// (healthy connection, normal case), an unexpected non-close frame
/// (the server jumped the gun, leave the message in the stream for the
/// regular dispatcher), a transport error, or end-of-stream.
async fn wait_for_immediate_close(
    socket: &mut WebSocket,
    timeout: std::time::Duration,
) -> Option<ResponsesWebsocketClose> {
    match tokio::time::timeout(timeout, socket.next()).await {
        Ok(Some(Ok(Message::Close(Some(frame))))) => Some(ResponsesWebsocketClose {
            code: frame.code.to_string(),
            reason: frame.reason.to_string(),
        }),
        Ok(Some(Ok(Message::Close(None)))) => Some(ResponsesWebsocketClose {
            code: "(no code)".to_string(),
            reason: "(no reason)".to_string(),
        }),
        // Any other outcome is "no immediate close" — let the regular
        // dispatcher handle it. We can't push a non-close message back
        // into the stream, but the OpenAI Responses protocol guarantees
        // the server stays silent until we send `response.create`, so
        // hitting this branch for non-close messages would itself be a
        // protocol violation; treating it as "no probe result" keeps
        // the error path simple.
        _ => None,
    }
}

fn map_connect_error(error: WsError, websocket_url: &Url) -> anyhow::Error {
    let source = match error {
        WsError::Http(response) => {
            let status = response.status();
            anyhow::anyhow!("OpenAI Responses WebSocket handshake failed with HTTP {status}")
                .context(crate::provider::utils::format_http_context(
                    Some(status),
                    "GET",
                    websocket_url,
                ))
        }
        error => anyhow::Error::from(error),
    };
    ConnectError::with_source(websocket_url, source).into()
}

/// `OpenAI-Beta` value that gates the Codex Responses WebSocket protocol.
///
/// Mirrors codex-rs's `build_websocket_headers()` in
/// `codex-rs/core/src/client.rs`. Without this header on the WebSocket
/// upgrade request the chatgpt.com Codex backend declines the upgrade and
/// the caller falls back to HTTP/SSE for the rest of the process (because
/// `OpenAIResponsesProvider::mark_ws_disabled` is sticky).
pub(super) const OPENAI_BETA_RESPONSES_WEBSOCKETS: &str = "responses_websockets=2026-02-06";

fn websocket_request(websocket_url: &Url, headers: HeaderMap) -> anyhow::Result<http::Request<()>> {
    let mut request = websocket_url
        .as_str()
        .into_client_request()
        .with_context(|| format!("Failed to build WebSocket request for {websocket_url}"))?;

    let request_headers = request.headers_mut();
    let mut last_name: Option<reqwest::header::HeaderName> = None;
    for (name, value) in headers {
        let name = match name {
            Some(name) => {
                last_name = Some(name.clone());
                name
            }
            None => match last_name.clone() {
                Some(name) => name,
                None => continue,
            },
        };
        request_headers.append(name, value);
    }

    // Mirrors codex-rs `build_websocket_headers()`. Only set when the caller
    // hasn't supplied their own `OpenAI-Beta` value so a future
    // provider-specific override (e.g. testing a newer protocol date) can
    // still take precedence.
    if !request_headers.contains_key("openai-beta") {
        request_headers.insert(
            reqwest::header::HeaderName::from_static("openai-beta"),
            reqwest::header::HeaderValue::from_static(OPENAI_BETA_RESPONSES_WEBSOCKETS),
        );
    }

    Ok(request)
}

/// Computes a stable signature for the leading `len` items of the request
/// input. The signature is used to detect whether the conversation prefix
/// the cache observed is still intact.
pub(super) fn input_signature(request: &oai::CreateResponse, len: usize) -> anyhow::Result<u64> {
    let oai::InputParam::Items(items) = &request.input else {
        return Err(anyhow::anyhow!(
            "OpenAI Responses WebSocket requires Items input, found Text"
        ));
    };
    let prefix = items.get(..len).ok_or_else(|| {
        anyhow::anyhow!(
            "input prefix length {} exceeds total items {}",
            len,
            items.len()
        )
    })?;
    let bytes = serde_json::to_vec(prefix)
        .with_context(|| "Failed to serialize OpenAI Responses input prefix")?;
    let mut hasher = DefaultHasher::new();
    bytes.hash(&mut hasher);
    Ok(hasher.finish())
}

fn input_prefix_signature(
    request: &oai::CreateResponse,
    len: usize,
) -> anyhow::Result<Option<u64>> {
    let oai::InputParam::Items(items) = &request.input else {
        return Ok(None);
    };
    let Some(prefix) = items.get(..len) else {
        return Ok(None);
    };
    let bytes = serde_json::to_vec(prefix)
        .with_context(|| "Failed to serialize OpenAI Responses input prefix")?;
    let mut hasher = DefaultHasher::new();
    bytes.hash(&mut hasher);
    Ok(Some(hasher.finish()))
}

/// Returns the items to send as continuation input.
///
/// In WebSocket continuation mode the server already has the prior turn's
/// output (text, tool calls, reasoning) attached to `previous_response_id`,
/// so the next turn must contain only items that are genuinely new from the
/// server's perspective: function-call outputs and user messages. Assistant
/// text, function-call requests, and reasoning items in the suffix are
/// dropped.
fn continuation_delta(request: &oai::CreateResponse, skip: usize) -> Option<Vec<oai::InputItem>> {
    let oai::InputParam::Items(items) = &request.input else {
        return None;
    };
    let suffix = items.get(skip..)?;

    let delta: Vec<oai::InputItem> = suffix
        .iter()
        .filter(|item| is_continuation_item(item))
        .cloned()
        .collect();
    if delta.is_empty() { None } else { Some(delta) }
}

fn is_continuation_item(item: &oai::InputItem) -> bool {
    match item {
        oai::InputItem::Item(oai::Item::FunctionCallOutput(_)) => true,
        oai::InputItem::EasyMessage(message) => message.role == oai::Role::User,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use async_openai::types::responses as oai;
    use pretty_assertions::assert_eq;
    use serde_json::json;
    use url::Url;

    use super::*;

    fn message(role: oai::Role, text: &str) -> oai::InputItem {
        oai::InputItem::EasyMessage(oai::EasyInputMessage {
            r#type: oai::MessageType::Message,
            role,
            content: oai::EasyInputContent::Text(text.to_string()),
            phase: None,
        })
    }

    fn function_call(call_id: &str) -> oai::InputItem {
        oai::InputItem::Item(oai::Item::FunctionCall(oai::FunctionToolCall {
            arguments: "{}".to_string(),
            call_id: call_id.to_string(),
            name: "noop".to_string(),
            namespace: None,
            id: None,
            status: None,
        }))
    }

    fn function_output(call_id: &str, output: &str) -> oai::InputItem {
        oai::InputItem::Item(oai::Item::FunctionCallOutput(
            oai::FunctionCallOutputItemParam {
                call_id: call_id.to_string(),
                output: oai::FunctionCallOutput::Text(output.to_string()),
                id: None,
                status: None,
            },
        ))
    }

    fn create_response(items: Vec<oai::InputItem>) -> oai::CreateResponse {
        oai::CreateResponse {
            input: oai::InputParam::Items(items),
            instructions: Some("you are helpful".to_string()),
            prompt_cache_key: Some("conv".to_string()),
            stream: Some(true),
            ..Default::default()
        }
    }

    #[test]
    fn test_websocket_url_from_https_responses_url() {
        let fixture = Url::parse("https://api.openai.com/v1/responses").unwrap();
        let actual = websocket_url_from_responses_url(&fixture).unwrap();
        let expected = Url::parse("wss://api.openai.com/v1/responses").unwrap();
        assert_eq!(actual, expected);
    }

    #[test]
    fn test_websocket_url_from_http_responses_url() {
        let fixture = Url::parse("http://localhost:1234/v1/responses").unwrap();
        let actual = websocket_url_from_responses_url(&fixture).unwrap();
        let expected = Url::parse("ws://localhost:1234/v1/responses").unwrap();
        assert_eq!(actual, expected);
    }

    #[test]
    fn test_websocket_url_rejects_unsupported_scheme() {
        let fixture = Url::parse("file:///tmp/responses").unwrap();
        let actual = websocket_url_from_responses_url(&fixture).is_err();
        assert_eq!(actual, true);
    }

    #[test]
    fn test_response_create_event_strips_transport_fields() {
        let mut fixture = create_response(vec![message(oai::Role::User, "hello")]);
        fixture.background = Some(false);
        fixture.model = Some("gpt-5.5".to_string());

        let actual: serde_json::Value =
            serde_json::from_str(&response_create_event(&fixture, None).unwrap()).unwrap();

        let expected = json!({
            "type": "response.create",
            "model": "gpt-5.5",
            "input": [{"type": "message", "role": "user", "content": "hello"}],
            "instructions": "you are helpful",
            "prompt_cache_key": "conv",
        });
        assert_eq!(actual, expected);
    }

    /// Mirrors upstream `openai/codex` `client_metadata` body field on the
    /// WebSocket transport. When provided, the field carries installation +
    /// window identity inside the `response.create` envelope.
    #[test]
    fn test_response_create_event_injects_client_metadata_when_provided() {
        let mut fixture = create_response(vec![message(oai::Role::User, "hello")]);
        fixture.model = Some("gpt-5.5".to_string());

        let mut metadata = std::collections::HashMap::new();
        metadata.insert(
            "x-codex-installation-id".to_string(),
            "install-ws-test".to_string(),
        );
        metadata.insert(
            "x-codex-window-id".to_string(),
            "win-ws-test:0".to_string(),
        );

        let actual: serde_json::Value =
            serde_json::from_str(&response_create_event(&fixture, Some(&metadata)).unwrap())
                .unwrap();

        assert_eq!(
            actual.get("type"),
            Some(&serde_json::Value::String("response.create".to_string()))
        );
        let client_metadata = actual
            .get("client_metadata")
            .expect("client_metadata field on response.create");
        assert_eq!(
            client_metadata.get("x-codex-installation-id"),
            Some(&serde_json::Value::String("install-ws-test".to_string()))
        );
        assert_eq!(
            client_metadata.get("x-codex-window-id"),
            Some(&serde_json::Value::String("win-ws-test:0".to_string()))
        );
    }

    #[test]
    fn test_map_connect_error_is_downcastable_to_connect_error() {
        let fixture_url = Url::parse("wss://api.openai.com/v1/responses").unwrap();
        let fixture = WsError::Url(UrlError::UnableToConnect("fixture".to_string()));

        let actual = map_connect_error(fixture, &fixture_url);

        let expected = true;
        assert_eq!(actual.downcast_ref::<ConnectError>().is_some(), expected);
    }

    #[test]
    fn test_websocket_request_preserves_authorization_header() {
        let fixture_url = Url::parse("wss://api.openai.com/v1/responses").unwrap();
        let mut headers = HeaderMap::new();
        headers.insert("authorization", "Bearer test-key".parse().unwrap());

        let actual = websocket_request(&fixture_url, headers).unwrap();

        let expected = "Bearer test-key";
        assert_eq!(actual.headers().get("authorization").unwrap(), expected);
    }

    #[test]
    fn test_websocket_request_sets_openai_beta_responses_websockets_header() {
        // Mirrors codex-rs `build_websocket_headers()` — the chatgpt.com
        // Codex backend declines WebSocket upgrades that don't carry this
        // beta gate.
        let fixture_url =
            Url::parse("wss://chatgpt.com/backend-api/codex/responses").unwrap();
        let fixture_headers = HeaderMap::new();

        let actual = websocket_request(&fixture_url, fixture_headers).unwrap();

        let expected = OPENAI_BETA_RESPONSES_WEBSOCKETS;
        assert_eq!(actual.headers().get("openai-beta").unwrap(), expected);
    }

    #[test]
    fn test_websocket_request_preserves_caller_supplied_openai_beta_header() {
        // If the caller has already pinned a different OpenAI-Beta value (for
        // example to test a newer protocol date), the default must not
        // overwrite it.
        let fixture_url = Url::parse("wss://api.openai.com/v1/responses").unwrap();
        let mut fixture_headers = HeaderMap::new();
        fixture_headers.insert(
            "openai-beta",
            "responses_websockets=2099-01-01".parse().unwrap(),
        );

        let actual = websocket_request(&fixture_url, fixture_headers).unwrap();

        let expected = "responses_websockets=2099-01-01";
        assert_eq!(actual.headers().get("openai-beta").unwrap(), expected);
    }

    /// End-to-end test that the OpenAI-Beta header survives the
    /// `into_client_request()` + `connect_async()` round-trip and actually
    /// shows up on the wire as part of the WebSocket upgrade request.
    ///
    /// Spins up a local `accept_hdr_async` server, lets `Session::take_socket`
    /// open a real TCP+WS handshake against it, and captures the headers
    /// from inside the server-side handshake callback. This is the only way
    /// to prove the header isn't silently stripped between
    /// `request.headers_mut().insert(...)` and what tungstenite serializes
    /// onto the socket.
    #[tokio::test]
    async fn test_websocket_upgrade_actually_transmits_openai_beta_header() {
        use std::sync::{Arc, Mutex};

        use tokio::net::TcpListener;
        use tokio_tungstenite::accept_hdr_async;
        use tokio_tungstenite::tungstenite::handshake::server::{
            ErrorResponse, Request as ServerRequest, Response as ServerResponse,
        };

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();

        let captured: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        let captured_clone = captured.clone();

        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let _ = accept_hdr_async(
                stream,
                move |req: &ServerRequest,
                      response: ServerResponse|
                      -> std::result::Result<ServerResponse, ErrorResponse> {
                    *captured_clone.lock().unwrap() = req
                        .headers()
                        .get("openai-beta")
                        .and_then(|v| v.to_str().ok())
                        .map(String::from);
                    Ok(response)
                },
            )
            .await;
        });

        let session = Session::default();
        let url = Url::parse(&format!("ws://127.0.0.1:{port}/")).unwrap();
        let headers = HeaderMap::new();
        // Result intentionally ignored — we only care that the upgrade
        // request reached the server, not whether the socket survives.
        let _ = session.take_socket(&url, headers).await;
        let _ = tokio::time::timeout(std::time::Duration::from_secs(2), server).await;

        let actual = captured.lock().unwrap().clone();
        assert_eq!(actual.as_deref(), Some(OPENAI_BETA_RESPONSES_WEBSOCKETS));
    }

    /// Server accepts the WS upgrade and then immediately sends a Close
    /// frame with a policy reason (mirrors codex's pattern when the
    /// chatgpt.com backend is rate-limited or rejecting a session). The
    /// `take_socket` probe should surface the close reason as a
    /// `ConnectError` instead of returning a usable socket, so the
    /// caller's HTTP fallback fires with diagnostic context instead of
    /// the user seeing an opaque "stream ended" error.
    #[tokio::test]
    async fn test_take_socket_surfaces_immediate_close_after_upgrade() {
        use tokio::net::TcpListener;
        use tokio_tungstenite::accept_async;
        use tokio_tungstenite::tungstenite::Message as TMessage;
        use tokio_tungstenite::tungstenite::protocol::frame::CloseFrame;
        use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();

        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut socket = accept_async(stream).await.unwrap();
            // Immediately send a Close frame with a reason — the chatgpt
            // backend's "rate limited" / "auth invalid" policy rejection
            // looks like this on the wire.
            let _ = socket
                .send(TMessage::Close(Some(CloseFrame {
                    code: CloseCode::Policy,
                    reason: "rate limit exceeded".into(),
                })))
                .await;
        });

        let session = Session::default();
        let url = Url::parse(&format!("ws://127.0.0.1:{port}/")).unwrap();
        let result = session.take_socket(&url, HeaderMap::new()).await;
        let _ = tokio::time::timeout(std::time::Duration::from_secs(2), server).await;

        let error = result.expect_err("expected ConnectError");
        let rendered = format!("{error:#}");
        assert!(
            rendered.contains("immediate close"),
            "rendered: {rendered}"
        );
        assert!(
            rendered.contains("rate limit exceeded"),
            "rendered: {rendered}"
        );
    }

    /// Server accepts the WS upgrade and stays silent. The probe must
    /// time out cleanly and return a usable socket — no false positives
    /// for healthy connections (the common case). Otherwise every fresh
    /// WS turn would pay a `ConnectError` penalty.
    #[tokio::test]
    async fn test_take_socket_proceeds_when_no_immediate_close() {
        use tokio::net::TcpListener;
        use tokio_tungstenite::accept_async;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();

        // Server accepts the upgrade and just holds the connection
        // open until the test scope ends — no close frame, no
        // pre-emptive event.
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let _socket = accept_async(stream).await.unwrap();
            // Hold the socket open for slightly longer than the probe
            // timeout so the client side definitely observes "no close".
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        });

        let session = Session::default();
        let url = Url::parse(&format!("ws://127.0.0.1:{port}/")).unwrap();
        let actual = session.take_socket(&url, HeaderMap::new()).await;
        let _ = tokio::time::timeout(std::time::Duration::from_secs(2), server).await;

        let (_socket, reused) = actual.expect("expected Ok((socket, false))");
        assert!(!reused, "fresh handshake must report reused=false");
    }

    /// Server returns `x-codex-turn-state` in the WS upgrade response.
    /// `take_socket` should capture the value onto the session so any
    /// subsequent reconnect (within the same conversation) replays it.
    /// Mirrors upstream `openai/codex`'s `ModelClientSession::turn_state`
    /// capture-then-replay pattern.
    #[tokio::test]
    async fn test_take_socket_captures_x_codex_turn_state_from_upgrade_response() {
        use tokio::net::TcpListener;
        use tokio_tungstenite::accept_hdr_async;
        use tokio_tungstenite::tungstenite::handshake::server::{
            ErrorResponse, Request as ServerRequest, Response as ServerResponse,
        };

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();

        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let _ = accept_hdr_async(
                stream,
                |_req: &ServerRequest,
                 mut response: ServerResponse|
                 -> std::result::Result<ServerResponse, ErrorResponse> {
                    response.headers_mut().insert(
                        "x-codex-turn-state",
                        "stickyshard-abc123".parse().unwrap(),
                    );
                    Ok(response)
                },
            )
            .await;
            tokio::time::sleep(std::time::Duration::from_millis(150)).await;
        });

        let session = Session::default();
        let url = Url::parse(&format!("ws://127.0.0.1:{port}/")).unwrap();
        let (_socket, _reused) = session
            .take_socket(&url, HeaderMap::new())
            .await
            .expect("expected successful upgrade");
        let _ = tokio::time::timeout(std::time::Duration::from_secs(2), server).await;

        let captured = session.state.lock().await.turn_state.clone();
        assert_eq!(captured.as_deref(), Some("stickyshard-abc123"));
    }

    /// After capturing `x-codex-turn-state`, the next fresh upgrade on
    /// the same session must replay the value as a request header.
    /// Mirrors upstream `build_websocket_headers()` replay.
    #[tokio::test]
    async fn test_take_socket_replays_captured_x_codex_turn_state_on_next_upgrade() {
        use std::sync::{Arc, Mutex};

        use tokio::net::TcpListener;
        use tokio_tungstenite::accept_hdr_async;
        use tokio_tungstenite::tungstenite::handshake::server::{
            ErrorResponse, Request as ServerRequest, Response as ServerResponse,
        };

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let captured_header: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        let captured_clone = captured_header.clone();

        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let _ = accept_hdr_async(
                stream,
                move |req: &ServerRequest,
                      response: ServerResponse|
                      -> std::result::Result<ServerResponse, ErrorResponse> {
                    *captured_clone.lock().unwrap() = req
                        .headers()
                        .get("x-codex-turn-state")
                        .and_then(|v| v.to_str().ok())
                        .map(String::from);
                    Ok(response)
                },
            )
            .await;
            tokio::time::sleep(std::time::Duration::from_millis(150)).await;
        });

        let session = Session::default();
        session.state.lock().await.turn_state = Some("preseeded-shard".to_string());

        let url = Url::parse(&format!("ws://127.0.0.1:{port}/")).unwrap();
        let _ = session.take_socket(&url, HeaderMap::new()).await;
        let _ = tokio::time::timeout(std::time::Duration::from_secs(2), server).await;

        let actual = captured_header.lock().unwrap().clone();
        assert_eq!(actual.as_deref(), Some("preseeded-shard"));
    }

    /// Caller-supplied `x-codex-turn-state` takes precedence over the
    /// session-captured value, leaving a hook open for explicit
    /// per-call overrides (e.g. tests forcing a specific shard).
    #[tokio::test]
    async fn test_take_socket_caller_supplied_x_codex_turn_state_wins_over_session() {
        use std::sync::{Arc, Mutex};

        use tokio::net::TcpListener;
        use tokio_tungstenite::accept_hdr_async;
        use tokio_tungstenite::tungstenite::handshake::server::{
            ErrorResponse, Request as ServerRequest, Response as ServerResponse,
        };

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let captured_header: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        let captured_clone = captured_header.clone();

        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let _ = accept_hdr_async(
                stream,
                move |req: &ServerRequest,
                      response: ServerResponse|
                      -> std::result::Result<ServerResponse, ErrorResponse> {
                    *captured_clone.lock().unwrap() = req
                        .headers()
                        .get("x-codex-turn-state")
                        .and_then(|v| v.to_str().ok())
                        .map(String::from);
                    Ok(response)
                },
            )
            .await;
            tokio::time::sleep(std::time::Duration::from_millis(150)).await;
        });

        let session = Session::default();
        session.state.lock().await.turn_state = Some("session-stored".to_string());

        let mut headers = HeaderMap::new();
        headers.insert("x-codex-turn-state", "caller-override".parse().unwrap());
        let url = Url::parse(&format!("ws://127.0.0.1:{port}/")).unwrap();
        let _ = session.take_socket(&url, headers).await;
        let _ = tokio::time::timeout(std::time::Duration::from_secs(2), server).await;

        let actual = captured_header.lock().unwrap().clone();
        assert_eq!(actual.as_deref(), Some("caller-override"));
    }

    /// Server doesn't send `x-codex-turn-state` in its response. The
    /// session's stored value must stay `None`.
    #[tokio::test]
    async fn test_take_socket_does_not_capture_when_server_omits_x_codex_turn_state() {
        use tokio::net::TcpListener;
        use tokio_tungstenite::accept_async;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();

        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let _socket = accept_async(stream).await.unwrap();
            tokio::time::sleep(std::time::Duration::from_millis(150)).await;
        });

        let session = Session::default();
        let url = Url::parse(&format!("ws://127.0.0.1:{port}/")).unwrap();
        let _ = session.take_socket(&url, HeaderMap::new()).await;
        let _ = tokio::time::timeout(std::time::Duration::from_secs(2), server).await;

        let captured = session.state.lock().await.turn_state.clone();
        assert_eq!(captured, None);
    }

    /// HTTP fallback path: the chatgpt.com Codex backend may return
    /// `x-codex-turn-state` on the SSE-over-HTTP response too. The
    /// per-conversation session must stash it so a future turn that
    /// re-engages the WS transport replays the value on the upgrade
    /// request — matching the cross-transport completion semantics in
    /// upstream `openai/codex`.
    #[tokio::test]
    async fn test_record_turn_state_from_http_response_captures_value() {
        let mut response_headers = reqwest::header::HeaderMap::new();
        response_headers.insert("x-codex-turn-state", "http-shard-xyz".parse().unwrap());

        let session = Session::default();
        session
            .record_turn_state_from_http_response(&response_headers)
            .await;

        let captured = session.state.lock().await.turn_state.clone();
        assert_eq!(captured.as_deref(), Some("http-shard-xyz"));
    }

    /// Empty header values must be treated as absence (the chatgpt.com
    /// backend should never emit one, but defensive parsing keeps the
    /// session untouched if it does).
    #[tokio::test]
    async fn test_record_turn_state_from_http_response_ignores_empty_value() {
        let mut response_headers = reqwest::header::HeaderMap::new();
        response_headers.insert("x-codex-turn-state", "".parse().unwrap());

        let session = Session::default();
        session
            .record_turn_state_from_http_response(&response_headers)
            .await;

        let captured = session.state.lock().await.turn_state.clone();
        assert_eq!(captured, None);
    }

    /// HTTP responses without `x-codex-turn-state` (e.g. the WS-disabled
    /// fallback hitting an older backend, or any non-Codex Responses
    /// provider that piggy-backs on this codepath) must leave the
    /// previously-captured value intact rather than clobbering it back
    /// to `None`.
    #[tokio::test]
    async fn test_record_turn_state_from_http_response_preserves_existing_when_absent() {
        let session = Session::default();
        session.state.lock().await.turn_state = Some("ws-captured".to_string());

        let response_headers = reqwest::header::HeaderMap::new();
        session
            .record_turn_state_from_http_response(&response_headers)
            .await;

        let captured = session.state.lock().await.turn_state.clone();
        assert_eq!(captured.as_deref(), Some("ws-captured"));
    }

    #[test]
    fn test_continuation_delta_keeps_user_messages_and_function_outputs() {
        let fixture = create_response(vec![
            message(oai::Role::User, "u1"),
            message(oai::Role::Assistant, "a1"),
            function_call("call_1"),
            function_output("call_1", "result"),
            message(oai::Role::User, "u2"),
        ]);

        let actual = continuation_delta(&fixture, 1).unwrap();
        let actual: Vec<serde_json::Value> = actual
            .iter()
            .map(|item| serde_json::to_value(item).unwrap())
            .collect();

        let expected = vec![
            json!({
                "type": "function_call_output",
                "call_id": "call_1",
                "output": "result",
            }),
            json!({
                "type": "message",
                "role": "user",
                "content": "u2",
            }),
        ];
        assert_eq!(actual, expected);
    }

    #[test]
    fn test_continuation_delta_returns_none_when_only_assistant_items_remain() {
        let fixture = create_response(vec![
            message(oai::Role::User, "u1"),
            message(oai::Role::Assistant, "a1"),
            function_call("call_1"),
        ]);

        let actual = continuation_delta(&fixture, 1).is_none();

        let expected = true;
        assert_eq!(actual, expected);
    }

    #[tokio::test]
    async fn test_prepare_request_uses_previous_response_id_and_delta_items() {
        let session = Session::default();
        let prefix = vec![message(oai::Role::User, "u1")];
        let prefix_sig = {
            let request = create_response(prefix.clone());
            input_signature(&request, 1).unwrap()
        };
        session
            .seed_for_test("resp_prev".to_string(), 1, prefix_sig)
            .await;

        let mut request = create_response(vec![
            message(oai::Role::User, "u1"),
            message(oai::Role::Assistant, "a1"),
            function_output("call_1", "result"),
            message(oai::Role::User, "u2"),
        ]);

        session.prepare_request(&mut request).await.unwrap();

        let actual_input: serde_json::Value = serde_json::to_value(&request.input).unwrap();
        let expected_input = json!([
            {"type": "function_call_output", "call_id": "call_1", "output": "result"},
            {"type": "message", "role": "user", "content": "u2"},
        ]);
        assert_eq!(actual_input, expected_input);
        assert_eq!(request.previous_response_id.as_deref(), Some("resp_prev"));
        // `instructions` and `prompt_cache_key` MUST be preserved from the
        // original request — the chatgpt.com Codex backend rejects continuations
        // that strip these fields with empty completions.
        assert_eq!(request.instructions.as_deref(), Some("you are helpful"));
        assert_eq!(request.prompt_cache_key.as_deref(), Some("conv"));
        assert_eq!(request.store, Some(false));
    }

    #[tokio::test]
    async fn test_prepare_request_clears_session_when_prefix_signature_differs() {
        let session = Session::default();
        session
            .seed_for_test("resp_prev".to_string(), 1, 0xdeadbeef)
            .await;

        let mut request = create_response(vec![
            message(oai::Role::User, "u1"),
            message(oai::Role::User, "u2"),
        ]);

        session.prepare_request(&mut request).await.unwrap();

        assert_eq!(request.previous_response_id, None);
        assert_eq!(session.previous_response_id_for_test().await, None);
    }

    #[tokio::test]
    async fn test_prepare_request_clears_session_when_no_continuation_items() {
        let session = Session::default();
        let prefix = vec![message(oai::Role::User, "u1")];
        let prefix_sig = input_signature(&create_response(prefix.clone()), 1).unwrap();
        session
            .seed_for_test("resp_prev".to_string(), 1, prefix_sig)
            .await;

        // Same prefix, but the only suffix is an assistant message — nothing
        // to continue with.
        let mut request = create_response(vec![
            message(oai::Role::User, "u1"),
            message(oai::Role::Assistant, "a1"),
        ]);

        session.prepare_request(&mut request).await.unwrap();

        assert_eq!(request.previous_response_id, None);
        assert_eq!(session.previous_response_id_for_test().await, None);
    }

    #[tokio::test]
    async fn test_prepare_request_without_prior_state_only_sets_store_false() {
        let session = Session::default();
        let mut request = create_response(vec![message(oai::Role::User, "u1")]);

        session.prepare_request(&mut request).await.unwrap();

        assert_eq!(request.previous_response_id, None);
        assert_eq!(request.store, Some(false));
        // Prefix and instructions are untouched on a fresh turn.
        assert_eq!(request.instructions.as_deref(), Some("you are helpful"));
    }

    /// Verifies the error produced by the WS receive path stays downcastable
    /// to `forge_domain::Error::Retryable` after the `.into()` conversion to
    /// `anyhow::Error` — that's what `forge_app::retry::should_retry` checks.
    /// If this test ever fails, the orchestrator silently stops retrying WS
    /// failures.
    #[test]
    fn test_ws_receive_error_is_retryable_after_into() {
        let ws_error = WsError::ConnectionClosed;
        let err: anyhow::Error = forge_domain::Error::Retryable(
            anyhow::Error::from(ws_error).context("OpenAI Responses WebSocket receive failed"),
        )
        .into();

        let downcast = err.downcast_ref::<forge_domain::Error>();
        assert!(
            matches!(downcast, Some(forge_domain::Error::Retryable(_))),
            "expected Error::Retryable after .into(), got {downcast:?}",
        );
    }
}
