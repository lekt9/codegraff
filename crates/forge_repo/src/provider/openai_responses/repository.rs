use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use anyhow::Context as _;
use async_openai::types::responses as oai;
use forge_app::domain::{
    ChatCompletionMessage, Context as ChatContext, Model, ModelId, ResultStream,
};
use forge_app::{EnvironmentInfra, HttpInfra};
use forge_domain::{BoxStream, ChatRepository, Provider};
use forge_eventsource_stream::Eventsource;
use forge_infra::sanitize_headers;
use futures::StreamExt;
use reqwest::StatusCode;
use reqwest::header::AUTHORIZATION;
use tracing::{info, warn};
use url::Url;

use crate::provider::FromDomain;
use crate::provider::retry::into_retry;
use crate::provider::utils::{create_headers, format_http_context, read_http_error_reason};
/// Type alias for the per-conversation WebSocket session cache shared by the
/// repository and its short-lived provider clients.
type WebSocketSessions = Arc<Mutex<HashMap<String, super::websocket::Session>>>;

/// Sticky kill-switch for the WebSocket transport. Once any WS attempt fails
/// (handshake or mid-stream), this flag flips to `true` for the rest of the
/// process and every subsequent turn falls back to HTTP/SSE — mirroring
/// codex-rs's `disable_websockets` AtomicBool in
/// `codex-rs/core/src/client.rs`.
type WsDisabledFlag = Arc<AtomicBool>;

#[derive(Clone)]
pub(super) struct OpenAIResponsesProvider<H> {
    provider: Provider<Url>,
    http: Arc<H>,
    api_base: Url,
    responses_url: Url,
    websocket_sessions: WebSocketSessions,
    ws_disabled: WsDisabledFlag,
}

impl<H: HttpInfra> OpenAIResponsesProvider<H> {
    /// Creates a new OpenAI Responses provider
    ///
    /// For providers whose configured URL already points at a full Responses
    /// endpoint, the configured URL is used directly (for example,
    /// `chatgpt.com/backend-api/codex/responses`).
    /// For all other providers, the path is rewritten to `{host}/v1/responses`.
    ///
    /// # Panics
    ///
    /// Panics if the provider URL cannot be converted to an API base URL
    pub fn new(provider: Provider<Url>, http: Arc<H>) -> Self {
        Self::with_websocket_state(
            provider,
            http,
            WebSocketSessions::default(),
            WsDisabledFlag::default(),
        )
    }
    /// Like [`OpenAIResponsesProvider::with_websocket_sessions`] but also
    /// reuses a sticky `ws_disabled` flag so a single mid-stream WebSocket
    /// failure can disable the WebSocket transport for the rest of the
    /// process — matching codex-rs's `disable_websockets` behaviour.
    pub fn with_websocket_state(
        provider: Provider<Url>,
        http: Arc<H>,
        websocket_sessions: WebSocketSessions,
        ws_disabled: WsDisabledFlag,
    ) -> Self {
        use forge_domain::ProviderId;

        if provider.id == ProviderId::CODEX
            || provider.id == ProviderId::OPENCODE_ZEN
            || provider.id == ProviderId::OPENAI_RESPONSES_COMPATIBLE
        {
            // These providers already configure a complete Responses endpoint,
            // so preserve the configured path exactly as-is.
            let responses_url = provider.url.clone();
            let api_base = {
                let mut base = provider.url.clone();
                let path = base.path().trim_end_matches('/');
                let trimmed = path.strip_suffix("/responses").unwrap_or(path).to_owned();
                base.set_path(&trimmed);
                base.set_query(None);
                base.set_fragment(None);
                base
            };
            Self {
                provider,
                http,
                api_base,
                responses_url,
                websocket_sessions,
                ws_disabled,
            }
        } else {
            // Standard OpenAI pattern: rewrite to /v1/responses
            let api_base = api_base_from_endpoint_url(&provider.url)
                .expect("Failed to derive API base URL from provider endpoint");
            let responses_url = responses_endpoint_from_api_base(&api_base);
            Self {
                provider,
                http,
                api_base,
                responses_url,
                websocket_sessions,
                ws_disabled,
            }
        }
    }

}

impl<T: HttpInfra + EnvironmentInfra<Config = forge_config::ForgeConfig>>
    OpenAIResponsesProvider<T>
{
    fn get_headers(&self) -> Vec<(String, String)> {
        self.get_headers_for_conversation(None)
    }

    fn get_headers_for_conversation(&self, conversation_id: Option<&str>) -> Vec<(String, String)> {
        let mut headers = Vec::new();
        if let Some(api_key) =
            self.provider
                .credential
                .as_ref()
                .and_then(|c| match &c.auth_details {
                    forge_domain::AuthDetails::ApiKey(key) => Some(key.as_str()),
                    forge_domain::AuthDetails::OAuthWithApiKey { api_key, .. } => {
                        Some(api_key.as_str())
                    }
                    forge_domain::AuthDetails::OAuth { tokens, .. } => {
                        Some(tokens.access_token.as_str())
                    }
                    forge_domain::AuthDetails::GoogleAdc(token) => Some(token.as_str()),
                    forge_domain::AuthDetails::AwsProfile(_) => None,
                })
        {
            headers.push((AUTHORIZATION.to_string(), format!("Bearer {api_key}")));
        }
        self.provider
            .auth_methods
            .iter()
            .for_each(|method| match method {
                forge_domain::AuthMethod::ApiKey => {}
                forge_domain::AuthMethod::OAuthDevice(oauth_config) => {
                    if let Some(custom_headers) = &oauth_config.custom_headers {
                        custom_headers.iter().for_each(|(k, v)| {
                            headers.push((k.clone(), v.clone()));
                        });
                    }
                }
                forge_domain::AuthMethod::OAuthCode(oauth_config) => {
                    if let Some(custom_headers) = &oauth_config.custom_headers {
                        custom_headers.iter().for_each(|(k, v)| {
                            headers.push((k.clone(), v.clone()));
                        });
                    }
                }
                forge_domain::AuthMethod::CodexDevice(oauth_config) => {
                    if let Some(custom_headers) = &oauth_config.custom_headers {
                        custom_headers.iter().for_each(|(k, v)| {
                            headers.push((k.clone(), v.clone()));
                        });
                    }
                }
                forge_domain::AuthMethod::GoogleAdc => {}
                forge_domain::AuthMethod::AwsProfile => {}
                forge_domain::AuthMethod::CodegraffDevice(_) => {}
            });

        // Codex provider requires the ChatGPT-Account-Id header extracted
        // from the JWT at login.
        //
        // Mirror codex-rs conversation continuity headers by sending:
        // - x-client-request-id:   conversation id (mirrors WebSocket handshake)
        // - session-id, thread-id: both set to the conversation id, mirroring
        //                          `build_session_headers()` in codex-api
        //                          (kebab-case, two separate headers)
        // - x-codex-installation-id, x-codex-window-id, optional timing-metrics:
        //                          set below via the identity-header helpers
        //
        // Note: `OAI-Product-Sku: codex` is **not** sent on Responses-API
        // requests by upstream codex-rs (that header lives on the separate
        // ChatGPT backend client path, `chatgpt_client.rs`). We previously
        // emitted it unconditionally on every Responses request, which the
        // backend silently accepts; removing it tightens parity without any
        // behaviour change on the wire.
        if self.provider.id == forge_domain::ProviderId::CODEX {
            if let Some(conversation_id) = conversation_id {
                headers.push((
                    "x-client-request-id".to_string(),
                    conversation_id.to_string(),
                ));
                headers.push(("session-id".to_string(), conversation_id.to_string()));
                headers.push(("thread-id".to_string(), conversation_id.to_string()));
            }

            // Add ChatGPT-Account-Id from credential's stored url_params.
            if let Some(account_id) = self.provider.credential.as_ref().and_then(|c| {
                let key: forge_domain::URLParam = "chatgpt_account_id".to_string().into();
                c.url_params.get(&key)
            }) {
                headers.push(("ChatGPT-Account-Id".to_string(), account_id.to_string()));
            }

            // Stable per-install UUID. Generated on first use and reused
            // forever; allows the backend to attribute repeated traffic to
            // a single install for rate-limit pooling and Compliance Logs.
            // Failures here are logged but never abort the request — if we
            // can't read or write the marker file the worst case is that
            // each turn looks like a different install.
            let env = self.http.get_environment();
            match read_or_generate_installation_id(&env) {
                Ok(id) => {
                    headers.push(("x-codex-installation-id".to_string(), id));
                }
                Err(error) => {
                    warn!(
                        path = %env.installation_id_path().display(),
                        error = %error,
                        "Failed to read or generate Codex installation id; sending request without x-codex-installation-id"
                    );
                }
            }

            // Process-scoped window id. Generated lazily on first request and
            // reused for the life of the process; mirrors codex-rs's
            // `x-codex-window-id` from `build_responses_identity_headers`.
            // Distinct from `x-codex-installation-id` (per-install, persisted
            // to disk) — this one differentiates concurrent windows of the
            // same install from each other for rate-limit attribution.
            headers.push((
                "x-codex-window-id".to_string(),
                process_window_id().to_string(),
            ));

            // Per-turn timing metrics opt-in. Mirrors codex-rs
            // `build_websocket_headers`'s conditional header. Off by default;
            // users opt in with `openai_responses_timing_metrics = true` in
            // `.forge.toml`.
            if matches!(
                self.http
                    .get_config()
                    .ok()
                    .and_then(|c| c.openai_responses_timing_metrics),
                Some(true)
            ) {
                headers.push((
                    "x-responsesapi-include-timing-metrics".to_string(),
                    "true".to_string(),
                ));
            }

            // Beta feature opt-ins. Mirrors codex-rs
            // `build_websocket_headers()` `x-codex-beta-features` header
            // and its HTTP companion. Empty by default; users opt in with
            // `openai_responses_beta_features = ["foo", "bar"]` in
            // `.forge.toml` and the server toggles them on for the
            // session. Only emitted when at least one feature is
            // configured so non-opted-in users don't ship a stray header.
            if let Some(features) = self
                .http
                .get_config()
                .ok()
                .and_then(|c| {
                    if c.openai_responses_beta_features.is_empty() {
                        None
                    } else {
                        Some(c.openai_responses_beta_features.join(","))
                    }
                })
            {
                headers.push(("x-codex-beta-features".to_string(), features));
            }

            // Per-turn observability metadata opt-in. Mirrors codex-rs
            // `build_websocket_headers`'s `x-codex-turn-metadata` header.
            // Empty by default; users opt in with
            // `openai_responses_turn_metadata = { repo = "...", env = "..." }`
            // in `.forge.toml`. Serialised as a single JSON object so the
            // server can persist it verbatim.
            if let Some(metadata_json) = self
                .http
                .get_config()
                .ok()
                .and_then(|c| {
                    if c.openai_responses_turn_metadata.is_empty() {
                        None
                    } else {
                        serde_json::to_string(&c.openai_responses_turn_metadata).ok()
                    }
                })
            {
                headers.push(("x-codex-turn-metadata".to_string(), metadata_json));
            }

            // Client attestation token opt-in. Mirrors codex-rs
            // `AttestationProvider::header_for_request()` —
            // `x-openai-attestation` is sent on Codex requests when a
            // token is configured. Upstream's design has the IDE host
            // rotate the token via JSON-RPC; this fork takes the simpler
            // path of letting the user configure a static (or
            // periodically refreshed) token via `.forge.toml`. We forward
            // the value verbatim; the token format ("v1.<opaque>") is
            // server-defined and opaque to us.
            if let Some(token) = self
                .http
                .get_config()
                .ok()
                .and_then(|c| c.openai_responses_attestation_token)
                .filter(|t| !t.is_empty())
            {
                headers.push(("x-openai-attestation".to_string(), token));
            }
        }

        headers
    }

    pub async fn chat(
        &self,
        model: &ModelId,
        context: ChatContext,
    ) -> ResultStream<ChatCompletionMessage, anyhow::Error> {
        let conversation_id = context.conversation_id.as_ref().map(ToString::to_string);
        let headers = create_headers(self.get_headers_for_conversation(conversation_id.as_deref()));
        let mut request = oai::CreateResponse::from_domain(context)?;
        request.model = Some(model.as_str().to_string());

        // Apply Codex-specific request adjustments via the transformer pipeline.
        if self.provider.id == forge_domain::ProviderId::CODEX {
            use forge_domain::Transformer;
            request = super::codex_transformer::CodexTransformer.transform(request);
        }
        let use_websocket = self.should_use_websocket(model)?;
        let websocket_request = if use_websocket {
            // Stash the full input length and signature *before* any delta
            // trimming so the session can record what the server has now
            // seen if the turn succeeds.
            let total_items = match &request.input {
                oai::InputParam::Items(items) => items.len(),
                oai::InputParam::Text(_) => 0,
            };
            if total_items == 0 {
                None
            } else {
                let signature = super::websocket::input_signature(&request, total_items)?;
                let session = conversation_id
                    .as_deref()
                    .map(|id| self.websocket_session(id))
                    .unwrap_or_default();
                let mut delta_request = request.clone();
                session.prepare_request(&mut delta_request).await?;
                Some((session, delta_request, total_items, signature))
            }
        } else {
            None
        };

        info!(
            url = %self.responses_url,
            base_url = %self.api_base,
            model = %model,
            headers = ?sanitize_headers(&headers),
            message_count = %request_message_count(&request),
            websocket = %use_websocket,
            "Connecting Upstream (Responses API)"
        );

        let is_codex = self.provider.id == forge_domain::ProviderId::CODEX;
        let env = self.http.get_environment();
        let client_metadata = build_codex_client_metadata(is_codex, &env);

        let json_bytes =
            serialize_request_with_codex_metadata(&request, client_metadata.as_ref())?;

        if let Some((session, ws_request, total_items, signature)) = websocket_request {
            let ws_chat_request = super::websocket::ChatRequest::new(
                self.responses_url.clone(),
                headers.clone(),
                ws_request,
                client_metadata.clone(),
                total_items,
                signature,
            );
            match super::websocket::chat(
                ws_chat_request,
                session.clone(),
                self.ws_disabled.clone(),
            )
            .await
            {
                Ok(stream) => return Ok(stream),
                Err(error) => {
                    // Codex-style fallback: any WebSocket error — handshake
                    // failure, mid-stream reset, idle timeout, you name it —
                    // permanently disables WS for this process and falls
                    // through to the HTTP/SSE path below for the same turn.
                    // The next turn will skip WS entirely.
                    session.clear().await;
                    if self.mark_ws_disabled() {
                        warn!(
                            error = %error,
                            "OpenAI Responses WebSocket failed; falling back to HTTP /responses for the rest of this session"
                        );
                    } else {
                        warn!(
                            error = %error,
                            "OpenAI Responses WebSocket failed (already disabled); using HTTP /responses"
                        );
                    }
                }
            }
        }

        // The Codex backend at chatgpt.com does not return
        // `Content-Type: text/event-stream`, which causes the
        // reqwest-eventsource library to reject the response with
        // `InvalidContentType`. We bypass it by making a direct HTTP POST
        // and parsing SSE from the raw byte stream using
        // eventsource-stream, exactly like the AI SDK does.
        if self.provider.id == forge_domain::ProviderId::CODEX {
            return self
                .chat_codex_stream(headers, json_bytes, conversation_id.as_deref())
                .await;
        }

        let source = self
            .http
            .http_eventsource(&self.responses_url, Some(headers), json_bytes.into())
            .await
            .with_context(|| format_http_context(None, "POST", &self.responses_url))?;

        // Parse SSE stream into domain messages and convert to domain type
        use forge_eventsource::Event;
        let url = self.responses_url.clone();
        let event_stream = source
            .take_while(|message| {
                let should_continue =
                    !matches!(message, Err(forge_eventsource::Error::StreamEnded));
                async move { should_continue }
            })
            .filter_map(move |event_result| {
                let url = url.clone();
                async move {
                    match event_result {
                        Ok(Event::Open) => None,
                        Ok(Event::Message(msg)) if ["[DONE]", ""].contains(&msg.data.as_str()) => {
                            None
                        }
                        Ok(Event::Message(msg)) => {
                            let result = serde_json::from_str::<
                                super::response::ResponsesStreamEvent,
                            >(&msg.data)
                            .with_context(|| format!("Failed to parse SSE event: {}", msg.data));

                            match result {
                                Ok(super::response::ResponsesStreamEvent::Keepalive { .. }) => None,
                                Ok(super::response::ResponsesStreamEvent::Ping { cost }) => {
                                    let usage = forge_domain::Usage {
                                        cost: Some(cost),
                                        ..Default::default()
                                    };
                                    Some(Ok(super::response::StreamItem::Message(Box::new(
                                        ChatCompletionMessage::assistant(
                                            forge_domain::Content::part(""),
                                        )
                                        .usage(usage),
                                    ))))
                                }
                                Ok(super::response::ResponsesStreamEvent::ResponseCompleted {
                                    response,
                                }) => Some(Ok(super::response::StreamItem::Message(Box::new(
                                    super::response::into_response_completed_message(response),
                                )))),
                                Ok(super::response::ResponsesStreamEvent::ResponseIncomplete {
                                    response,
                                }) => Some(Err(super::response::into_response_incomplete_error(
                                    response.incomplete_details.map(|d| d.reason),
                                ))),
                                Ok(super::response::ResponsesStreamEvent::Unknown(_)) => None,
                                // Wrapped error envelope on the HTTP/SSE path: the chatgpt.com
                                // server normally surfaces 4xx/5xx as actual HTTP statuses, but
                                // if it ever emits the same `type: "error"` frame the WS
                                // transport uses, route it through the shared mapper so the
                                // typed errors stay consistent across transports.
                                Ok(super::response::ResponsesStreamEvent::Error(error_event)) => {
                                    Some(Err(super::response::map_wrapped_websocket_error(
                                        error_event,
                                    )))
                                }
                                Ok(super::response::ResponsesStreamEvent::Response(inner)) => {
                                    Some(Ok(super::response::StreamItem::Event(inner)))
                                }
                                Err(e) => Some(Err(e)),
                            }
                        }
                        Err(forge_eventsource::Error::StreamEnded) => None,
                        Err(forge_eventsource::Error::InvalidStatusCode(_, response))
                        | Err(forge_eventsource::Error::InvalidContentType(_, response)) => {
                            let (_, reason) = read_http_error_reason(*response).await;
                            Some(Err(anyhow::anyhow!(reason)
                                .context(format_http_context(None, "POST", &url))))
                        }
                        Err(e) => {
                            Some(Err(anyhow::Error::from(e)
                                .context(format_http_context(None, "POST", &url))))
                        }
                    }
                }
            });

        // Convert to domain messages using the existing conversion logic
        use crate::provider::IntoDomain;
        let stream: BoxStream<super::response::StreamItem, anyhow::Error> = Box::pin(event_stream);
        stream.into_domain()
    }

    /// Streams a Codex chat response by making a direct HTTP POST and
    /// parsing SSE from the raw byte stream, bypassing Content-Type
    /// validation that `reqwest-eventsource` enforces.
    ///
    /// `conversation_id` is threaded through so the HTTP fallback path can
    /// capture the chatgpt.com backend's `x-codex-turn-state` response
    /// header onto the same per-conversation session the WS transport
    /// uses. Cross-transport completion: if a turn lands on the HTTP path
    /// and the server returns a routing token, a subsequent turn that
    /// re-engages the WS transport will replay the value so the
    /// conversation stays pinned to the same backend shard.
    async fn chat_codex_stream(
        &self,
        headers: reqwest::header::HeaderMap,
        json_bytes: Vec<u8>,
        conversation_id: Option<&str>,
    ) -> ResultStream<ChatCompletionMessage, anyhow::Error> {
        let response = self
            .http
            .http_post(
                &self.responses_url,
                Some(headers.clone()),
                json_bytes.clone().into(),
            )
            .await
            .with_context(|| format_http_context(None, "POST", &self.responses_url))?;

        let status = response.status();

        // 401 → reactive credential refresh + retry once. Mirrors upstream
        // `openai/codex` `UnauthorizedRecovery` state machine: when the
        // chatgpt.com Codex backend returns 401 on a long-running session,
        // the access token has expired mid-flight. If we hold a refresh
        // token, we exchange it for a new access token and retry the
        // request with the new bearer header instead of bubbling
        // "Unauthorized" up to the user.
        //
        // The new tokens are not persisted to disk in this PR — they live
        // in-memory for the duration of this request. Persistent token
        // refresh + proactive refresh-before-expiry is tracked in #89.
        let response = if status == StatusCode::UNAUTHORIZED
            && let Some(refreshed_access_token) = self.try_refresh_oauth_token().await
        {
            warn!(
                url = %self.responses_url,
                "Codex backend returned 401; refreshed OAuth access token and retrying once"
            );
            let refreshed_headers = swap_authorization_header(&headers, &refreshed_access_token);
            self.http
                .http_post(
                    &self.responses_url,
                    Some(refreshed_headers),
                    json_bytes.into(),
                )
                .await
                .with_context(|| format_http_context(None, "POST", &self.responses_url))?
        } else {
            response
        };

        let status = response.status();
        if !status.is_success() {
            let error_body = response
                .text()
                .await
                .unwrap_or_else(|_| "Unable to read response body".to_string());

            // 429 with a plan-usage envelope is structured: surface as
            // `Error::UsageLimitReached` so the retry layer skips generic
            // 429 retries (the limit won't reset before the next backoff).
            // Mirrors upstream `openai/codex` `UsageErrorResponse` handling.
            if status == StatusCode::TOO_MANY_REQUESTS
                && let Some(detail) =
                    forge_app::dto::openai::parse_usage_error_envelope(&error_body)
            {
                return Err(anyhow::Error::from(
                    forge_app::dto::openai::Error::UsageLimitReached(detail),
                )
                .context(error_body)
                .context(format_http_context(
                    Some(status),
                    "POST",
                    &self.responses_url,
                )));
            }

            return Err(status_code_error(status, error_body))
                .with_context(|| format_http_context(Some(status), "POST", &self.responses_url));
        }

        // Cross-transport `x-codex-turn-state` capture. When the chatgpt.com
        // Codex backend returns a routing token on the HTTP fallback path,
        // store it onto the same per-conversation `Session` the WS transport
        // uses so a future turn that re-engages the WS transport replays
        // the value on the upgrade request and stays pinned to the same
        // backend shard. Mirrors upstream `openai/codex`'s
        // `ModelClientSession::turn_state` capture pattern across both
        // transports. Best-effort — runs only when a `conversation_id` is
        // available; older callers that elide it (e.g. structured-output
        // evals) keep the legacy stateless behaviour.
        if let Some(conv_id) = conversation_id {
            self.websocket_session(conv_id)
                .record_turn_state_from_http_response(response.headers())
                .await;
        }

        // Parse the raw byte stream as SSE events using eventsource-stream.
        // This mirrors the AI SDK approach: TextDecoderStream ->
        // EventSourceParserStream -> JSON parse, without any Content-Type
        // requirement.
        let byte_stream = response.bytes_stream();
        let event_stream = byte_stream
            .eventsource()
            .filter_map(|event_result| async move {
                match event_result {
                    Ok(event) if ["[DONE]", ""].contains(&event.data.as_str()) => None,
                    Ok(event) => {
                        let result = serde_json::from_str::<super::response::ResponsesStreamEvent>(
                            &event.data,
                        )
                        .with_context(|| format!("Failed to parse SSE event: {}", event.data));
                        match result {
                            Ok(super::response::ResponsesStreamEvent::Keepalive { .. }) => None,
                            Ok(super::response::ResponsesStreamEvent::Ping { cost }) => {
                                let usage =
                                    forge_domain::Usage { cost: Some(cost), ..Default::default() };
                                Some(Ok(super::response::StreamItem::Message(Box::new(
                                    ChatCompletionMessage::assistant(forge_domain::Content::part(
                                        "",
                                    ))
                                    .usage(usage),
                                ))))
                            }
                            Ok(super::response::ResponsesStreamEvent::ResponseCompleted {
                                response,
                            }) => Some(Ok(super::response::StreamItem::Message(Box::new(
                                super::response::into_response_completed_message(response),
                            )))),
                            Ok(super::response::ResponsesStreamEvent::ResponseIncomplete {
                                response,
                            }) => Some(Err(super::response::into_response_incomplete_error(
                                response.incomplete_details.map(|d| d.reason),
                            ))),
                            Ok(super::response::ResponsesStreamEvent::Unknown(_)) => None,
                            // Same wrapped-error mapping as the SSE-mode arm above; see comment
                            // there for the cross-transport rationale.
                            Ok(super::response::ResponsesStreamEvent::Error(error_event)) => {
                                Some(Err(super::response::map_wrapped_websocket_error(
                                    error_event,
                                )))
                            }
                            Ok(super::response::ResponsesStreamEvent::Response(inner)) => {
                                Some(Ok(super::response::StreamItem::Event(inner)))
                            }
                            Err(e) => Some(Err(e)),
                        }
                    }
                    Err(e) => Some(Err(into_sse_parse_error(e))),
                }
            });

        use crate::provider::IntoDomain;
        let stream: BoxStream<super::response::StreamItem, anyhow::Error> = Box::pin(event_stream);
        stream.into_domain()
    }

    /// Returns the cached WebSocket session for `conversation_id`, creating a
    /// fresh one on first access. The map is held under a `std::sync::Mutex`
    /// because lookups are short and synchronous; per-session state lives
    /// behind a `tokio::Mutex` because it's held across `.await` points.
    fn websocket_session(&self, conversation_id: &str) -> super::websocket::Session {
        let mut sessions = self
            .websocket_sessions
            .lock()
            .expect("OpenAI Responses WebSocket session cache lock poisoned");
        sessions
            .entry(conversation_id.to_string())
            .or_default()
            .clone()
    }

    /// Eagerly open + stash a Codex Responses WebSocket connection for the
    /// given conversation so the first real turn skips the TLS handshake +
    /// WS upgrade latency. Mirrors upstream `openai/codex`'s
    /// `preconnect_websocket`.
    ///
    /// Best-effort: any failure is logged and silently dropped. The
    /// caller's next real turn will reconnect through the normal path
    /// with full diagnostic context. Returns early without doing
    /// anything when:
    ///
    /// - The provider isn't Codex (other providers have no WS endpoint).
    /// - WebSockets are disabled for this session (e.g. sticky HTTP
    ///   fallback already tripped).
    /// - `openai_responses_prewarm = false` in `.forge.toml` (default).
    ///
    /// Called from the TUI session-startup path via
    /// [`OpenAIResponsesResponseRepository::preconnect_websocket`] →
    /// [`ChatRepository::preconnect_websocket`] →
    /// [`ProviderService::preconnect_websocket`] →
    /// `API::preconnect_codex_websocket`, fired as a fire-and-forget task so
    /// nothing blocks the prompt readiness.
    pub async fn preconnect_websocket(&self, conversation_id: &str) {
        // Gate 1: config opt-in. Default off so scripted invocations
        // don't pay an eager-connect cost they may never use.
        let prewarm_enabled = self
            .http
            .get_config()
            .ok()
            .map(|c| c.openai_responses_prewarm)
            .unwrap_or(false);
        if !prewarm_enabled {
            return;
        }

        // Gate 2: provider must be Codex. Other providers don't have a
        // WS endpoint at all.
        if self.provider.id != forge_domain::ProviderId::CODEX {
            return;
        }

        // Gate 3: WS not already sticky-disabled this session.
        if self
            .ws_disabled
            .load(std::sync::atomic::Ordering::Acquire)
        {
            return;
        }

        let websocket_url =
            match super::websocket::websocket_url_from_responses_url(&self.responses_url) {
                Ok(url) => url,
                Err(_) => return,
            };
        let headers = create_headers(self.get_headers_for_conversation(Some(conversation_id)));
        let session = self.websocket_session(conversation_id);
        session.preconnect(&websocket_url, headers).await;
    }

    /// Decides whether the WebSocket transport should be used for this turn.
    ///
    /// Resolution order (matches upstream `openai/codex` `prefer_websockets`
    /// semantics):
    /// 1. The `GRAFF_OPENAI_RESPONSES_WEBSOCKET` env var (or the legacy
    ///    `FORGE_OPENAI_RESPONSES_WEBSOCKET`), if truthy, opts in.
    /// 2. Otherwise, the per-model `prefer_websockets` flag on the
    ///    selected `Model` (looked up in the provider's hardcoded model
    ///    catalog) takes precedence over the global config:
    ///    - `Some(true)`  → on
    ///    - `Some(false)` → off (forces HTTP/SSE for short-turn models
    ///      like `codex-auto-review` even when the global flag is on)
    /// 3. Otherwise, the persisted `openai_responses_websocket` config
    ///    flag decides.
    /// 4. Either way, the provider must speak the Responses-API protocol —
    ///    `OPENAI`, `OPENAI_RESPONSES_COMPATIBLE`, or `CODEX`. Codex hits
    ///    `chatgpt.com/backend-api/codex/responses`, which may or may not
    ///    accept the WebSocket upgrade; if it doesn't, the connect-time
    ///    error is mapped to `ConnectError` and `chat()` falls back to HTTP.
    fn should_use_websocket(&self, model: &ModelId) -> anyhow::Result<bool> {
        // A previous WS attempt failed in this process — never try again.
        // Mirrors codex-rs's `disable_websockets` short-circuit.
        if self.ws_disabled.load(Ordering::Acquire) {
            return Ok(false);
        }
        let provider_supported = self.provider.id == forge_domain::ProviderId::OPENAI
            || self.provider.id == forge_domain::ProviderId::OPENAI_RESPONSES_COMPATIBLE
            || self.provider.id == forge_domain::ProviderId::CODEX;
        if !provider_supported {
            return Ok(false);
        }

        let env_enabled = self
            .http
            .get_env_var("GRAFF_OPENAI_RESPONSES_WEBSOCKET")
            .or_else(|| self.http.get_env_var("FORGE_OPENAI_RESPONSES_WEBSOCKET"))
            .is_some_and(|value| is_truthy(&value));
        if env_enabled {
            return Ok(true);
        }

        // Per-model `prefer_websockets` overrides the global config flag in
        // both directions: explicit `true` opts in even if config disables,
        // explicit `false` forces HTTP even if config enables.
        if let Some(preference) = self.model_prefer_websockets(model) {
            return Ok(preference);
        }

        let config_enabled = self.http.get_config()?.openai_responses_websocket;
        Ok(config_enabled)
    }

    /// Looks up the per-model `prefer_websockets` flag from the provider's
    /// hardcoded model catalog. Returns `None` for URL-sourced model lists
    /// (which are resolved at request time, not statically) and for models
    /// the catalog doesn't recognise.
    fn model_prefer_websockets(&self, model: &ModelId) -> Option<bool> {
        let models = match self.provider.models.as_ref()? {
            forge_domain::ModelSource::Hardcoded(models) => models,
            forge_domain::ModelSource::Url(_) => return None,
        };
        models
            .iter()
            .find(|m| m.id == *model)
            .and_then(|m| m.prefer_websockets)
    }

    /// Marks the WebSocket transport as permanently disabled for the rest of
    /// the process. Subsequent `should_use_websocket()` calls will return
    /// `false` and `chat()` will go straight to HTTP/SSE. Returns `true` if
    /// this call was the one that flipped the switch — useful for emitting
    /// the warning exactly once.
    fn mark_ws_disabled(&self) -> bool {
        !self.ws_disabled.swap(true, Ordering::AcqRel)
    }

    /// Attempts to exchange the credential's refresh token for a new access
    /// token via the OAuth token endpoint configured on the credential.
    ///
    /// Returns `Some(access_token)` on success and `None` when:
    /// - The credential is not OAuth-based, or
    /// - There is no refresh token, or
    /// - The token endpoint rejects the refresh (e.g. revoked/reused).
    ///
    /// The new tokens are *not* persisted to disk by this method — the
    /// caller uses the returned access token only for the in-flight retry.
    /// Persistent refresh + proactive-before-expiry is tracked in #89.
    async fn try_refresh_oauth_token(&self) -> Option<String> {
        let credential = self.provider.credential.as_ref()?;
        let (tokens, config) = match &credential.auth_details {
            forge_domain::AuthDetails::OAuth { tokens, config } => (tokens, config),
            forge_domain::AuthDetails::OAuthWithApiKey { tokens, config, .. } => (tokens, config),
            _ => return None,
        };
        let refresh_token = tokens.refresh_token.as_ref()?.to_string();
        match forge_infra::refresh_access_token(config, &refresh_token).await {
            Ok(response) => {
                let access_token = response.access_token;
                if access_token.trim().is_empty() {
                    None
                } else {
                    Some(access_token)
                }
            }
            Err(error) => {
                warn!(
                    url = %self.responses_url,
                    error = %error,
                    "Failed to refresh Codex OAuth access token after 401"
                );
                None
            }
        }
    }
}

fn is_truthy(value: &str) -> bool {
    matches!(
        value.trim().to_ascii_lowercase().as_str(),
        "1" | "true" | "yes" | "on"
    )
}

/// Returns a clone of `headers` with the `Authorization` header replaced by
/// `Bearer <new_access_token>`. Used by the 401-recovery retry path to swap
/// in a freshly-refreshed access token without rebuilding every other
/// header (Codex identity, OpenAI-Beta, etc.).
fn swap_authorization_header(
    headers: &reqwest::header::HeaderMap,
    new_access_token: &str,
) -> reqwest::header::HeaderMap {
    let mut updated = headers.clone();
    let bearer = format!("Bearer {new_access_token}");
    if let Ok(value) = reqwest::header::HeaderValue::from_str(&bearer) {
        updated.insert(reqwest::header::AUTHORIZATION, value);
    }
    updated
}


fn status_code_error(status: StatusCode, body: String) -> anyhow::Error {
    anyhow::Error::from(forge_app::dto::openai::Error::InvalidStatusCode(
        status.as_u16(),
    ))
    .context(body)
}

fn into_sse_parse_error<E>(error: forge_eventsource_stream::EventStreamError<E>) -> anyhow::Error
where
    E: std::fmt::Debug + std::fmt::Display + Send + Sync + 'static,
{
    let is_retryable = matches!(
        &error,
        forge_eventsource_stream::EventStreamError::Transport(_)
    );
    let error = anyhow::anyhow!("SSE parse error: {}", error);

    if is_retryable {
        forge_domain::Error::Retryable(error).into()
    } else {
        error
    }
}

/// Returns the process-scoped Codex window id.
///
/// Generated lazily on first call and reused for the life of the process.
/// Mirrors codex-rs's `x-codex-window-id` from
/// `build_responses_identity_headers`. Unlike `x-codex-installation-id` —
/// which is persisted to disk and survives across process restarts — the
/// window id is intentionally per-process so concurrent invocations of
/// `graff` from the same install don't collide on a single rate-limit
/// bucket on the OpenAI side.
///
/// Format is `{thread_id}:{generation}` to match codex-rs's
/// `current_window_id()` (parsed by `split_window_id()` on the backend
/// side). `thread_id` is a stable per-process UUIDv4; `generation` is a
/// `u64` window-counter that upstream increments on UI window events. We
/// don't currently model window events so we pin it at `0` for the
/// lifetime of the process — matches the value seen in upstream tests for
/// both parent and child requests.
fn process_window_id() -> &'static str {
    static WINDOW_ID: OnceLock<String> = OnceLock::new();
    WINDOW_ID.get_or_init(|| format!("{}:0", uuid::Uuid::new_v4()))
}

/// Reads the persisted Codex installation id, or generates a fresh
/// UUIDv4 and persists it for future runs.
///
/// Mirrors the codex-rs `x-codex-installation-id` semantics: the file
/// lives at `<base_path>/.installation_id`, holds a single UTF-8
/// UUIDv4 string with no trailing newline, and is `chmod 0600` on
/// Unix so other local users can't lift the client identity. On a
/// fresh install the file doesn't exist; we generate a UUID, write
/// it, tighten permissions, and return it. On subsequent runs the
/// same value is reused.
///
/// # Errors
/// Returns an error if the parent directory cannot be created, the
/// file cannot be written, or the permission tightening fails.
fn read_or_generate_installation_id(
    env: &forge_app::domain::Environment,
) -> anyhow::Result<String> {
    let path = env.installation_id_path();

    if path.exists()
        && let Ok(content) = std::fs::read_to_string(&path)
    {
        let trimmed = content.trim();
        if !trimmed.is_empty() {
            return Ok(trimmed.to_string());
        }
    }

    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent).map_err(|e| {
            anyhow::anyhow!(
                "Failed to create installation id directory at {}: {e}",
                parent.display()
            )
        })?;
    }

    let id = uuid::Uuid::new_v4().to_string();
    std::fs::write(&path, &id).map_err(|e| {
        anyhow::anyhow!(
            "Failed to write installation id to {}: {e}",
            path.display()
        )
    })?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = std::fs::metadata(&path)
            .map_err(|e| {
                anyhow::anyhow!(
                    "Failed to read freshly-written installation id metadata at {}: {e}",
                    path.display()
                )
            })?
            .permissions();
        perms.set_mode(0o600);
        std::fs::set_permissions(&path, perms).map_err(|e| {
            anyhow::anyhow!(
                "Failed to set 0o600 permissions on installation id file at {}: {e}",
                path.display()
            )
        })?;
    }

    Ok(id)
}

/// Builds the `client_metadata` body field for Codex Responses requests.
///
/// Mirrors upstream `openai/codex` `ModelClientSession::build_ws_client_metadata()`:
/// the chatgpt.com Codex backend reads installation/window identity from a
/// top-level `client_metadata` map in addition to the `x-codex-*` HTTP
/// headers. Returns `None` for non-Codex providers — the field is a Codex
/// extension and not part of the public OpenAI Responses API.
fn build_codex_client_metadata(
    is_codex: bool,
    env: &forge_app::domain::Environment,
) -> Option<HashMap<String, String>> {
    if !is_codex {
        return None;
    }
    let mut metadata = HashMap::new();
    if let Ok(id) = read_or_generate_installation_id(env) {
        metadata.insert("x-codex-installation-id".to_string(), id);
    }
    metadata.insert(
        "x-codex-window-id".to_string(),
        process_window_id().to_string(),
    );

    // W3C Trace Context. Mirrors upstream codex's
    // `response_create_client_metadata()`, which injects `traceparent` and
    // `tracestate` so the chatgpt.com Codex backend can correlate our
    // requests with downstream logs/spans. We don't yet have an
    // OpenTelemetry SDK on our side, so we generate a fresh trace_id +
    // span_id per request — when we later wire OTel in, this is the only
    // place that needs to read from the active span context.
    let (traceparent, tracestate) = generate_trace_context();
    metadata.insert("traceparent".to_string(), traceparent);
    metadata.insert("tracestate".to_string(), tracestate);
    Some(metadata)
}

/// Generates a fresh W3C Trace Context (`traceparent`, `tracestate`) pair
/// per request.
///
/// `traceparent` follows the W3C v00 format: `00-<trace_id>-<span_id>-<flags>`.
/// `trace_id` is 16 hex bytes (32 hex chars), `span_id` is 8 hex bytes
/// (16 hex chars), `flags` is `01` (sampled). `tracestate` carries the
/// `codegraff` vendor identifier so chatgpt.com logs can attribute the
/// trace back to our client.
///
/// We reuse `uuid::Uuid::new_v4()` (already a workspace dep, used by the
/// installation/window-id helpers above) instead of pulling `rand` for the
/// 24 random bytes — UUID v4 internally uses the same getrandom-backed
/// entropy source. `trace_id` consumes one UUID's 16 bytes; `span_id`
/// uses the first 8 bytes of a second UUID.
///
/// When/if we ship an OpenTelemetry SDK on the client side, this function
/// becomes the single integration point: read the active span's context
/// instead of generating fresh values. Until then, fresh values are valid
/// W3C trace context but don't correlate across our internal requests.
fn generate_trace_context() -> (String, String) {
    let trace_id = uuid::Uuid::new_v4().as_bytes().to_owned();
    let span_uuid = uuid::Uuid::new_v4();
    let span_id: [u8; 8] = span_uuid.as_bytes()[0..8]
        .try_into()
        .expect("UUID has 16 bytes; slice of 8 always fits");
    let traceparent = format!("00-{}-{}-01", hex::encode(trace_id), hex::encode(span_id));
    let tracestate = "codegraff=1".to_string();
    (traceparent, tracestate)
}

/// Serializes a Responses API request to JSON, optionally injecting a
/// `client_metadata` top-level field for the Codex backend.
///
/// `oai::CreateResponse` (from async-openai 0.34) does not model
/// `client_metadata` because that field is specific to upstream
/// `openai/codex`'s extension of the Responses API. This helper appends the
/// field after standard serialization so we don't have to fork the request
/// struct.
///
/// # Errors
/// Returns an error if `request` cannot be serialized or if the serialized
/// form is not a JSON object.
pub(super) fn serialize_request_with_codex_metadata(
    request: &oai::CreateResponse,
    client_metadata: Option<&HashMap<String, String>>,
) -> anyhow::Result<Vec<u8>> {
    let Some(metadata) = client_metadata else {
        return serde_json::to_vec(request)
            .with_context(|| "Failed to serialize OpenAI Responses request");
    };

    let mut value = serde_json::to_value(request)
        .with_context(|| "Failed to serialize OpenAI Responses request")?;
    let object = value
        .as_object_mut()
        .ok_or_else(|| anyhow::anyhow!("OpenAI Responses request must be a JSON object"))?;

    let mut map = serde_json::Map::with_capacity(metadata.len());
    for (k, v) in metadata {
        map.insert(k.clone(), serde_json::Value::String(v.clone()));
    }
    object.insert(
        "client_metadata".to_string(),
        serde_json::Value::Object(map),
    );

    serde_json::to_vec(&value)
        .with_context(|| "Failed to serialize OpenAI Responses request with client_metadata")
}

/// Derives an API base URL suitable for OpenAI Responses API from a configured
/// endpoint URL.
///
/// For Codex/Responses usage we only need the host and the `/v1` prefix.
/// Any path on the incoming endpoint is ignored in favor of `/v1`.
fn api_base_from_endpoint_url(endpoint: &Url) -> anyhow::Result<Url> {
    let mut base = endpoint.clone();
    base.set_path("/v1");
    base.set_query(None);
    base.set_fragment(None);
    Ok(base)
}

fn responses_endpoint_from_api_base(api_base: &Url) -> Url {
    let mut url = api_base.clone();

    let mut path = api_base.path().trim_end_matches('/').to_string();
    path.push_str("/responses");

    url.set_path(&path);
    url.set_query(None);
    url.set_fragment(None);

    url
}

fn request_message_count(request: &oai::CreateResponse) -> usize {
    match &request.input {
        oai::InputParam::Text(_) => 1,
        oai::InputParam::Items(items) => items.len(),
    }
}

/// Repository for OpenAI Codex models using the Responses API
///
/// Handles OpenAI's Codex models (e.g., gpt-5.1-codex, codex-mini-latest)
/// which use the Responses API instead of the standard Chat Completions API.
pub struct OpenAIResponsesResponseRepository<F> {
    infra: Arc<F>,
    websocket_sessions: WebSocketSessions,
    /// Process-lifetime kill switch for the WebSocket transport. Shared
    /// across every per-call `OpenAIResponsesProvider` so a single failure
    /// (handshake or mid-stream) sticks for the whole session — exactly like
    /// codex-rs's `disable_websockets` AtomicBool.
    ws_disabled: WsDisabledFlag,
}

impl<F> OpenAIResponsesResponseRepository<F> {
    pub fn new(infra: Arc<F>) -> Self {
        Self {
            infra,
            websocket_sessions: WebSocketSessions::default(),
            ws_disabled: WsDisabledFlag::default(),
        }
    }
}

#[async_trait::async_trait]
impl<F: HttpInfra + EnvironmentInfra<Config = forge_config::ForgeConfig> + 'static> ChatRepository
    for OpenAIResponsesResponseRepository<F>
{
    async fn chat(
        &self,
        model_id: &ModelId,
        context: ChatContext,
        provider: Provider<Url>,
    ) -> ResultStream<ChatCompletionMessage, anyhow::Error> {
        let retry_config = self.infra.get_config()?.retry.unwrap_or_default();
        let provider_client: OpenAIResponsesProvider<F> =
            OpenAIResponsesProvider::with_websocket_state(
                provider,
                self.infra.clone(),
                self.websocket_sessions.clone(),
                self.ws_disabled.clone(),
            );
        let stream = provider_client
            .chat(model_id, context)
            .await
            .map_err(|e| into_retry(e, &retry_config))?;

        Ok(Box::pin(stream.map(move |item| {
            item.map_err(|e| into_retry(e, &retry_config))
        })))
    }

    async fn models(&self, provider: Provider<Url>) -> anyhow::Result<Vec<Model>> {
        match provider.models().cloned() {
            Some(forge_domain::ModelSource::Hardcoded(models)) => Ok(models),
            Some(forge_domain::ModelSource::Url(url)) => {
                let provider_client = OpenAIResponsesProvider::new(provider, self.infra.clone());
                let headers = create_headers(provider_client.get_headers());
                let response = self
                    .infra
                    .http_get(&url, Some(headers))
                    .await
                    .with_context(|| format_http_context(None, "GET", &url))
                    .with_context(|| "Failed to fetch models")?;

                let status = response.status();
                let ctx_message = format_http_context(Some(status), "GET", &url);
                let response_text = response
                    .text()
                    .await
                    .with_context(|| ctx_message.clone())
                    .with_context(|| "Failed to decode response into text")?;

                if !status.is_success() {
                    return Err(anyhow::anyhow!(response_text))
                        .with_context(|| ctx_message)
                        .with_context(|| "Failed to fetch models");
                }

                let data: forge_app::dto::openai::ListModelResponse =
                    serde_json::from_str(&response_text)
                        .with_context(|| format_http_context(None, "GET", &url))
                        .with_context(|| "Failed to deserialize models response")?;
                Ok(data.data.into_iter().map(Into::into).collect())
            }
            None => Ok(vec![]),
        }
    }

    /// Codex-specific override of [`ChatRepository::preconnect_websocket`]:
    /// builds an [`OpenAIResponsesProvider`] that shares this repository's
    /// per-conversation [`WebSocketSessions`] + sticky `ws_disabled` flag and
    /// delegates to its best-effort eager-connect path. Failures are logged
    /// inside the provider; nothing is propagated.
    async fn preconnect_websocket(&self, provider: Provider<Url>, conversation_id: &str) {
        let provider_client: OpenAIResponsesProvider<F> =
            OpenAIResponsesProvider::with_websocket_state(
                provider,
                self.infra.clone(),
                self.websocket_sessions.clone(),
                self.ws_disabled.clone(),
            );
        provider_client.preconnect_websocket(conversation_id).await;
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use forge_app::domain::{
        Content, Context as ChatContext, ContextMessage, FinishReason, ModelId, Provider,
        ProviderId, ProviderResponse,
    };
    use pretty_assertions::assert_eq;
    use tokio_stream::StreamExt;
    use url::Url;

    use super::*;
    use crate::provider::mock_server::MockServer;
    use crate::provider::retry;

    fn is_retryable(error: &anyhow::Error) -> bool {
        error
            .downcast_ref::<forge_domain::Error>()
            .is_some_and(|error| matches!(error, forge_domain::Error::Retryable(_)))
    }

    fn make_credential(provider_id: ProviderId, key: &str) -> Option<forge_domain::AuthCredential> {
        Some(forge_domain::AuthCredential {
            id: provider_id,
            auth_details: forge_domain::AuthDetails::ApiKey(forge_domain::ApiKey::from(
                key.to_string(),
            )),
            url_params: HashMap::new(),
        })
    }

    fn openai_responses(key: &str, url: &str) -> Provider<Url> {
        Provider {
            id: ProviderId::OPENAI,
            provider_type: forge_domain::ProviderType::Llm,
            response: Some(ProviderResponse::OpenAI),
            url: Url::parse(url).unwrap(),
            credential: make_credential(ProviderId::OPENAI, key),
            custom_headers: None,
            auth_methods: vec![forge_domain::AuthMethod::ApiKey],
            url_params: vec![],
            models: None,
        }
    }

    /// Test fixture for creating a mock HTTP client.
    #[derive(Clone)]
    struct MockHttpClient {
        client: reqwest::Client,
        /// Overrides `ForgeConfig::openai_responses_websocket` returned by
        /// `get_config`. `None` falls back to `ForgeConfig::default()`.
        config_websocket: Arc<std::sync::Mutex<Option<bool>>>,
        /// Overrides `ForgeConfig::openai_responses_beta_features`
        /// returned by `get_config`. `None` falls back to
        /// `ForgeConfig::default()` (empty `Vec`).
        config_beta_features: Arc<std::sync::Mutex<Option<Vec<String>>>>,
        /// Overrides `ForgeConfig::openai_responses_turn_metadata` returned
        /// by `get_config`. `None` falls back to `ForgeConfig::default()`
        /// (empty `BTreeMap`).
        config_turn_metadata:
            Arc<std::sync::Mutex<Option<std::collections::BTreeMap<String, String>>>>,
        /// Overrides `ForgeConfig::openai_responses_attestation_token`
        /// returned by `get_config`. `None` falls back to
        /// `ForgeConfig::default()` (no token).
        config_attestation_token: Arc<std::sync::Mutex<Option<String>>>,
    }

    impl MockHttpClient {
        /// Sets the `openai_responses_websocket` config flag visible to the
        /// provider. Used by `should_use_websocket` gate tests to flip the
        /// global flag without touching `ForgeConfig::default()` semantics.
        #[allow(dead_code)]
        fn set_config_websocket(&self, value: bool) {
            *self
                .config_websocket
                .lock()
                .expect("config_websocket lock poisoned") = Some(value);
        }

        /// Sets the `openai_responses_beta_features` list visible to the
        /// provider. Used by header-emission tests to verify the
        /// `x-codex-beta-features` opt-in.
        #[allow(dead_code)]
        fn set_config_beta_features(&self, features: Vec<String>) {
            *self
                .config_beta_features
                .lock()
                .expect("config_beta_features lock poisoned") = Some(features);
        }

        /// Sets the `openai_responses_turn_metadata` map visible to the
        /// provider. Used by header-emission tests to verify the
        /// `x-codex-turn-metadata` opt-in.
        #[allow(dead_code)]
        fn set_config_turn_metadata(
            &self,
            metadata: std::collections::BTreeMap<String, String>,
        ) {
            *self
                .config_turn_metadata
                .lock()
                .expect("config_turn_metadata lock poisoned") = Some(metadata);
        }

        /// Sets the `openai_responses_attestation_token` visible to the
        /// provider. Used by header-emission tests to verify the
        /// `x-openai-attestation` opt-in.
        #[allow(dead_code)]
        fn set_config_attestation_token(&self, token: String) {
            *self
                .config_attestation_token
                .lock()
                .expect("config_attestation_token lock poisoned") = Some(token);
        }
    }

    #[async_trait::async_trait]
    impl HttpInfra for MockHttpClient {
        async fn http_get(
            &self,
            url: &reqwest::Url,
            headers: Option<reqwest::header::HeaderMap>,
        ) -> anyhow::Result<reqwest::Response> {
            let mut request = self.client.get(url.clone());
            if let Some(headers) = headers {
                request = request.headers(headers);
            }
            Ok(request.send().await?)
        }

        async fn http_post(
            &self,
            url: &reqwest::Url,
            headers: Option<reqwest::header::HeaderMap>,
            body: bytes::Bytes,
        ) -> anyhow::Result<reqwest::Response> {
            let mut request = self.client.post(url.clone()).body(body);
            if let Some(headers) = headers {
                request = request.headers(headers);
            }
            Ok(request.send().await?)
        }

        async fn http_delete(&self, _url: &reqwest::Url) -> anyhow::Result<reqwest::Response> {
            unimplemented!()
        }

        async fn http_eventsource(
            &self,
            url: &reqwest::Url,
            headers: Option<reqwest::header::HeaderMap>,
            body: bytes::Bytes,
        ) -> anyhow::Result<forge_eventsource::EventSource> {
            let mut request = self.client.post(url.clone()).body(body);
            if let Some(headers) = headers {
                request = request.headers(headers);
            }
            Ok(forge_eventsource::EventSource::new(request)?)
        }
    }

    impl forge_app::EnvironmentInfra for MockHttpClient {
        type Config = forge_config::ForgeConfig;

        fn get_env_var(&self, _key: &str) -> Option<String> {
            None
        }

        fn get_env_vars(&self) -> std::collections::BTreeMap<String, String> {
            std::collections::BTreeMap::new()
        }

        fn get_environment(&self) -> forge_domain::Environment {
            use fake::{Fake, Faker};
            Faker.fake()
        }

        fn get_config(&self) -> anyhow::Result<forge_config::ForgeConfig> {
            let mut config = forge_config::ForgeConfig::default();
            if let Some(value) = *self
                .config_websocket
                .lock()
                .expect("config_websocket lock poisoned")
            {
                config.openai_responses_websocket = value;
            }
            if let Some(features) = self
                .config_beta_features
                .lock()
                .expect("config_beta_features lock poisoned")
                .clone()
            {
                config.openai_responses_beta_features = features;
            }
            if let Some(metadata) = self
                .config_turn_metadata
                .lock()
                .expect("config_turn_metadata lock poisoned")
                .clone()
            {
                config.openai_responses_turn_metadata = metadata;
            }
            if let Some(token) = self
                .config_attestation_token
                .lock()
                .expect("config_attestation_token lock poisoned")
                .clone()
            {
                config.openai_responses_attestation_token = Some(token);
            }
            Ok(config)
        }

        async fn update_environment(
            &self,
            _ops: Vec<forge_domain::ConfigOperation>,
        ) -> anyhow::Result<()> {
            Ok(())
        }
    }

    /// Test fixture for creating a sample OpenAI Responses API response.
    fn openai_response_fixture() -> serde_json::Value {
        serde_json::json!({
            "created_at": 0,
            "id": "resp_1",
            "model": "codex-mini-latest",
            "object": "response",
            "output": [{
                "type": "message",
                "id": "msg_1",
                "role": "assistant",
                "status": "completed",
                "content": [{
                    "type": "output_text",
                    "text": "hello",
                    "annotations": [],
                    "logprobs": null
                }]
            }],
            "status": "completed",
            "usage": {
                "input_tokens": 1,
                "output_tokens": 1,
                "total_tokens": 2,
                "input_tokens_details": {"cached_tokens": 0},
                "output_tokens_details": {"reasoning_tokens": 0}
            }
        })
    }

    #[test]
    fn test_status_code_error_preserves_retryable_status_code() {
        let fixture = StatusCode::SERVICE_UNAVAILABLE;

        let actual = status_code_error(fixture, "Connection refused".to_string());

        let expected = Some(503);
        assert_eq!(retry::get_api_status_code(&actual), expected);
    }

    #[test]
    fn test_status_code_error_preserves_body_context() {
        let fixture = "Connection refused".to_string();

        let actual = status_code_error(StatusCode::SERVICE_UNAVAILABLE, fixture.clone());

        let expected = true;
        assert_eq!(actual.to_string().contains(&fixture), expected);
    }

    #[test]
    fn test_api_base_from_endpoint_url_trims_expected_suffixes() -> anyhow::Result<()> {
        let openai_endpoint = Url::parse("https://api.openai.com/v1/chat/completions")?;
        let openai_base = api_base_from_endpoint_url(&openai_endpoint)?;
        assert_eq!(openai_base.as_str(), "https://api.openai.com/v1");

        let copilot_endpoint = Url::parse("https://api.githubcopilot.com/chat/completions")?;
        let copilot_base = api_base_from_endpoint_url(&copilot_endpoint)?;
        assert_eq!(copilot_base.as_str(), "https://api.githubcopilot.com/v1");

        Ok(())
    }

    #[test]
    fn test_api_base_from_endpoint_url_removes_query_and_fragment() -> anyhow::Result<()> {
        let url = Url::parse("https://api.openai.com/v1/path?query=1#fragment")?;
        let base = api_base_from_endpoint_url(&url)?;
        assert_eq!(base.as_str(), "https://api.openai.com/v1");
        assert!(base.query().is_none());
        assert!(base.fragment().is_none());

        Ok(())
    }

    #[test]
    fn test_responses_endpoint_from_api_base() -> anyhow::Result<()> {
        let api_base = Url::parse("https://api.openai.com/v1")?;
        let endpoint = responses_endpoint_from_api_base(&api_base);
        assert_eq!(endpoint.as_str(), "https://api.openai.com/v1/responses");

        let api_base = Url::parse("https://api.githubcopilot.com/v1/")?;
        let endpoint = responses_endpoint_from_api_base(&api_base);
        assert_eq!(
            endpoint.as_str(),
            "https://api.githubcopilot.com/v1/responses"
        );

        Ok(())
    }

    #[test]
    fn test_responses_endpoint_from_api_base_removes_query_and_fragment() -> anyhow::Result<()> {
        let api_base = Url::parse("https://api.openai.com/v1?query=1#fragment")?;
        let endpoint = responses_endpoint_from_api_base(&api_base);
        assert_eq!(endpoint.as_str(), "https://api.openai.com/v1/responses");
        assert!(endpoint.query().is_none());
        assert!(endpoint.fragment().is_none());

        Ok(())
    }

    #[test]
    fn test_request_message_count_with_text_input() {
        let request = oai::CreateResponse {
            input: oai::InputParam::Text("test".to_string()),
            ..Default::default()
        };
        assert_eq!(request_message_count(&request), 1);
    }

    #[test]
    fn test_request_message_count_with_items_input() {
        let request = oai::CreateResponse {
            input: oai::InputParam::Items(vec![
                oai::InputItem::Item(oai::Item::FunctionCall(oai::FunctionToolCall {
                    id: Some("call_1".to_string()),
                    call_id: "call_id_1".to_string(),
                    name: "tool1".to_string(),
                    arguments: "args1".to_string(),
                    namespace: None,
                    status: None,
                })),
                oai::InputItem::Item(oai::Item::FunctionCall(oai::FunctionToolCall {
                    id: Some("call_2".to_string()),
                    call_id: "call_id_2".to_string(),
                    name: "tool2".to_string(),
                    arguments: "args2".to_string(),
                    namespace: None,
                    status: None,
                })),
            ]),
            ..Default::default()
        };
        assert_eq!(request_message_count(&request), 2);
    }

    #[test]
    fn test_request_message_count_with_empty_items() {
        let request =
            oai::CreateResponse { input: oai::InputParam::Items(vec![]), ..Default::default() };
        assert_eq!(request_message_count(&request), 0);
    }

    #[test]
    fn test_openai_responses_provider_new_with_api_key() {
        let provider = openai_responses("test-key", "https://api.openai.com/v1");
        let infra = Arc::new(MockHttpClient { client: reqwest::Client::new(), config_websocket: Arc::new(std::sync::Mutex::new(None)), config_beta_features: Arc::new(std::sync::Mutex::new(None)), config_turn_metadata: Arc::new(std::sync::Mutex::new(None)), config_attestation_token: Arc::new(std::sync::Mutex::new(None)) });
        let provider_impl = OpenAIResponsesProvider::<MockHttpClient>::new(provider, infra);

        assert_eq!(provider_impl.api_base.as_str(), "https://api.openai.com/v1");
        assert_eq!(
            provider_impl.responses_url.as_str(),
            "https://api.openai.com/v1/responses"
        );
    }

    #[test]
    fn test_openai_responses_provider_new_preserves_existing_base_path_for_compatible_provider() {
        let provider = Provider {
            id: ProviderId::OPENAI_RESPONSES_COMPATIBLE,
            provider_type: forge_domain::ProviderType::Llm,
            response: Some(ProviderResponse::OpenAIResponses),
            url: Url::parse("https://provider.example/custom-prefix/v1/responses").unwrap(),
            credential: make_credential(ProviderId::OPENAI_RESPONSES_COMPATIBLE, "test-key"),
            custom_headers: None,
            auth_methods: vec![forge_domain::AuthMethod::ApiKey],
            url_params: vec![],
            models: None,
        };
        let infra = Arc::new(MockHttpClient { client: reqwest::Client::new(), config_websocket: Arc::new(std::sync::Mutex::new(None)), config_beta_features: Arc::new(std::sync::Mutex::new(None)), config_turn_metadata: Arc::new(std::sync::Mutex::new(None)), config_attestation_token: Arc::new(std::sync::Mutex::new(None)) });
        let provider_impl = OpenAIResponsesProvider::<MockHttpClient>::new(provider, infra);

        assert_eq!(
            provider_impl.api_base.as_str(),
            "https://provider.example/custom-prefix/v1"
        );
        assert_eq!(
            provider_impl.responses_url.as_str(),
            "https://provider.example/custom-prefix/v1/responses"
        );
    }

    #[test]
    fn test_openai_responses_provider_new_with_codex_url() {
        let provider = Provider {
            id: ProviderId::CODEX,
            provider_type: forge_domain::ProviderType::Llm,
            response: Some(ProviderResponse::OpenAI),
            url: Url::parse("https://chatgpt.com/backend-api/codex/responses").unwrap(),
            credential: make_credential(ProviderId::CODEX, "test-key"),
            custom_headers: None,
            auth_methods: vec![forge_domain::AuthMethod::ApiKey],
            url_params: vec![],
            models: None,
        };
        let infra = Arc::new(MockHttpClient { client: reqwest::Client::new(), config_websocket: Arc::new(std::sync::Mutex::new(None)), config_beta_features: Arc::new(std::sync::Mutex::new(None)), config_turn_metadata: Arc::new(std::sync::Mutex::new(None)), config_attestation_token: Arc::new(std::sync::Mutex::new(None)) });
        let provider_impl = OpenAIResponsesProvider::<MockHttpClient>::new(provider, infra);

        assert_eq!(
            provider_impl.responses_url.as_str(),
            "https://chatgpt.com/backend-api/codex/responses"
        );
        assert_eq!(
            provider_impl.api_base.as_str(),
            "https://chatgpt.com/backend-api/codex"
        );
    }

    #[test]
    fn test_openai_responses_provider_new_with_oauth_with_api_key() {
        let provider = Provider {
            id: ProviderId::OPENAI,
            provider_type: forge_domain::ProviderType::Llm,
            response: Some(ProviderResponse::OpenAI),
            url: Url::parse("https://api.openai.com/v1").unwrap(),
            credential: Some(forge_domain::AuthCredential {
                id: ProviderId::OPENAI,
                auth_details: forge_domain::AuthDetails::OAuthWithApiKey {
                    tokens: forge_domain::OAuthTokens::new(
                        "access-token",
                        None::<String>,
                        chrono::Utc::now() + chrono::Duration::hours(1),
                    ),
                    api_key: forge_domain::ApiKey::from("oauth-key".to_string()),
                    config: forge_domain::OAuthConfig {
                        auth_url: Url::parse("https://example.com/auth").unwrap(),
                        token_url: Url::parse("https://example.com/token").unwrap(),
                        client_id: forge_domain::ClientId::from("client-id".to_string()),
                        scopes: vec![],
                        redirect_uri: None,
                        use_pkce: false,
                        token_refresh_url: None,
                        custom_headers: None,
                        extra_auth_params: None,
                    },
                },
                url_params: HashMap::new(),
            }),
            auth_methods: vec![],
            url_params: vec![],
            models: None,
            custom_headers: None,
        };

        let infra = Arc::new(MockHttpClient { client: reqwest::Client::new(), config_websocket: Arc::new(std::sync::Mutex::new(None)), config_beta_features: Arc::new(std::sync::Mutex::new(None)), config_turn_metadata: Arc::new(std::sync::Mutex::new(None)), config_attestation_token: Arc::new(std::sync::Mutex::new(None)) });
        let provider_impl = OpenAIResponsesProvider::<MockHttpClient>::new(provider, infra);
        assert_eq!(provider_impl.api_base.as_str(), "https://api.openai.com/v1");
    }

    #[test]
    fn test_openai_responses_provider_new_with_oauth() {
        let provider = Provider {
            id: ProviderId::OPENAI,
            provider_type: forge_domain::ProviderType::Llm,
            response: Some(ProviderResponse::OpenAI),
            url: Url::parse("https://api.openai.com/v1").unwrap(),
            credential: Some(forge_domain::AuthCredential {
                id: ProviderId::OPENAI,
                auth_details: forge_domain::AuthDetails::OAuth {
                    tokens: forge_domain::OAuthTokens::new(
                        "access-token",
                        None::<String>,
                        chrono::Utc::now() + chrono::Duration::hours(1),
                    ),
                    config: forge_domain::OAuthConfig {
                        auth_url: Url::parse("https://example.com/auth").unwrap(),
                        token_url: Url::parse("https://example.com/token").unwrap(),
                        client_id: forge_domain::ClientId::from("client-id".to_string()),
                        scopes: vec![],
                        redirect_uri: None,
                        use_pkce: false,
                        token_refresh_url: None,
                        custom_headers: None,
                        extra_auth_params: None,
                    },
                },
                url_params: HashMap::new(),
            }),
            auth_methods: vec![],
            url_params: vec![],
            models: None,
            custom_headers: None,
        };

        let infra = Arc::new(MockHttpClient { client: reqwest::Client::new(), config_websocket: Arc::new(std::sync::Mutex::new(None)), config_beta_features: Arc::new(std::sync::Mutex::new(None)), config_turn_metadata: Arc::new(std::sync::Mutex::new(None)), config_attestation_token: Arc::new(std::sync::Mutex::new(None)) });
        let provider_impl = OpenAIResponsesProvider::<MockHttpClient>::new(provider, infra);
        assert_eq!(provider_impl.api_base.as_str(), "https://api.openai.com/v1");
    }

    #[test]
    fn test_openai_responses_provider_new_without_credential() {
        let provider = Provider {
            id: ProviderId::OPENAI,
            provider_type: forge_domain::ProviderType::Llm,
            response: Some(ProviderResponse::OpenAI),
            url: Url::parse("https://api.openai.com/v1").unwrap(),
            credential: None,
            custom_headers: None,
            auth_methods: vec![],
            url_params: vec![],
            models: None,
        };

        let infra = Arc::new(MockHttpClient { client: reqwest::Client::new(), config_websocket: Arc::new(std::sync::Mutex::new(None)), config_beta_features: Arc::new(std::sync::Mutex::new(None)), config_turn_metadata: Arc::new(std::sync::Mutex::new(None)), config_attestation_token: Arc::new(std::sync::Mutex::new(None)) });
        let provider_impl = OpenAIResponsesProvider::<MockHttpClient>::new(provider, infra);
        assert_eq!(provider_impl.api_base.as_str(), "https://api.openai.com/v1");
    }

    #[test]
    fn test_get_headers_with_api_key() {
        let provider = openai_responses("test-key", "https://api.openai.com/v1");
        let infra = Arc::new(MockHttpClient { client: reqwest::Client::new(), config_websocket: Arc::new(std::sync::Mutex::new(None)), config_beta_features: Arc::new(std::sync::Mutex::new(None)), config_turn_metadata: Arc::new(std::sync::Mutex::new(None)), config_attestation_token: Arc::new(std::sync::Mutex::new(None)) });
        let provider_impl = OpenAIResponsesProvider::<MockHttpClient>::new(provider, infra);

        let headers = provider_impl.get_headers();

        assert_eq!(headers.len(), 1);
        assert_eq!(headers[0].0, "authorization");
        assert_eq!(headers[0].1, "Bearer test-key");
    }

    #[test]
    fn test_get_headers_with_oauth_device_custom_headers() {
        let provider = Provider {
            id: ProviderId::OPENAI,
            provider_type: forge_domain::ProviderType::Llm,
            response: Some(ProviderResponse::OpenAI),
            url: Url::parse("https://api.openai.com/v1").unwrap(),
            credential: make_credential(ProviderId::OPENAI, "test-key"),
            custom_headers: None,
            auth_methods: vec![forge_domain::AuthMethod::OAuthDevice(
                forge_domain::OAuthConfig {
                    auth_url: Url::parse("https://example.com/auth").unwrap(),
                    token_url: Url::parse("https://example.com/token").unwrap(),
                    client_id: forge_domain::ClientId::from("client-id".to_string()),
                    scopes: vec![],
                    redirect_uri: None,
                    use_pkce: false,
                    token_refresh_url: None,
                    custom_headers: Some(
                        [("X-Custom".to_string(), "value".to_string())]
                            .into_iter()
                            .collect(),
                    ),
                    extra_auth_params: None,
                },
            )],
            url_params: vec![],
            models: None,
        };

        let infra = Arc::new(MockHttpClient { client: reqwest::Client::new(), config_websocket: Arc::new(std::sync::Mutex::new(None)), config_beta_features: Arc::new(std::sync::Mutex::new(None)), config_turn_metadata: Arc::new(std::sync::Mutex::new(None)), config_attestation_token: Arc::new(std::sync::Mutex::new(None)) });
        let provider_impl = OpenAIResponsesProvider::<MockHttpClient>::new(provider, infra);
        let headers = provider_impl.get_headers();

        assert_eq!(headers.len(), 2);
        assert_eq!(headers[0].0, "authorization");
        assert_eq!(headers[1].0, "X-Custom");
        assert_eq!(headers[1].1, "value");
    }

    #[test]
    fn test_get_headers_with_oauth_code_custom_headers() {
        let provider = Provider {
            id: ProviderId::OPENAI,
            provider_type: forge_domain::ProviderType::Llm,
            response: Some(ProviderResponse::OpenAI),
            url: Url::parse("https://api.openai.com/v1").unwrap(),
            credential: make_credential(ProviderId::OPENAI, "test-key"),
            custom_headers: None,
            auth_methods: vec![forge_domain::AuthMethod::OAuthCode(
                forge_domain::OAuthConfig {
                    auth_url: Url::parse("https://example.com/auth").unwrap(),
                    token_url: Url::parse("https://example.com/token").unwrap(),
                    client_id: forge_domain::ClientId::from("client-id".to_string()),
                    scopes: vec![],
                    redirect_uri: None,
                    use_pkce: false,
                    token_refresh_url: None,
                    custom_headers: Some(
                        [("X-Custom".to_string(), "value".to_string())]
                            .into_iter()
                            .collect(),
                    ),
                    extra_auth_params: None,
                },
            )],
            url_params: vec![],
            models: None,
        };

        let infra = Arc::new(MockHttpClient { client: reqwest::Client::new(), config_websocket: Arc::new(std::sync::Mutex::new(None)), config_beta_features: Arc::new(std::sync::Mutex::new(None)), config_turn_metadata: Arc::new(std::sync::Mutex::new(None)), config_attestation_token: Arc::new(std::sync::Mutex::new(None)) });
        let provider_impl = OpenAIResponsesProvider::<MockHttpClient>::new(provider, infra);
        let headers = provider_impl.get_headers();

        assert_eq!(headers.len(), 2);
        assert_eq!(headers[0].0, "authorization");
        assert_eq!(headers[1].0, "X-Custom");
        assert_eq!(headers[1].1, "value");
    }

    #[test]
    fn test_into_sse_parse_error_marks_transport_errors_retryable() {
        let error = into_sse_parse_error(forge_eventsource_stream::EventStreamError::Transport(
            anyhow::anyhow!("error decoding response body"),
        ));

        assert!(is_retryable(&error));
        assert_eq!(
            error.to_string(),
            "SSE parse error: Transport error: error decoding response body"
        );
    }

    #[test]
    fn test_into_sse_parse_error_keeps_utf8_errors_non_retryable() {
        let error = into_sse_parse_error(
            forge_eventsource_stream::EventStreamError::<anyhow::Error>::Utf8(
                String::from_utf8(vec![0xFF]).unwrap_err(),
            ),
        );

        assert!(!is_retryable(&error));
        assert_eq!(
            error.to_string(),
            "SSE parse error: UTF8 error: invalid utf-8 sequence of 1 bytes from index 0"
        );
    }

    #[test]
    fn test_get_headers_without_credential() {
        let provider = Provider {
            id: ProviderId::OPENAI,
            provider_type: forge_domain::ProviderType::Llm,
            response: Some(ProviderResponse::OpenAI),
            url: Url::parse("https://api.openai.com/v1").unwrap(),
            credential: None,
            custom_headers: None,
            auth_methods: vec![],
            url_params: vec![],
            models: None,
        };

        let infra = Arc::new(MockHttpClient { client: reqwest::Client::new(), config_websocket: Arc::new(std::sync::Mutex::new(None)), config_beta_features: Arc::new(std::sync::Mutex::new(None)), config_turn_metadata: Arc::new(std::sync::Mutex::new(None)), config_attestation_token: Arc::new(std::sync::Mutex::new(None)) });
        let provider_impl = OpenAIResponsesProvider::<MockHttpClient>::new(provider, infra);
        let headers = provider_impl.get_headers();

        assert!(headers.is_empty());
    }

    #[test]
    fn test_get_headers_with_multiple_custom_headers() {
        let provider = Provider {
            id: ProviderId::OPENAI,
            provider_type: forge_domain::ProviderType::Llm,
            response: Some(ProviderResponse::OpenAI),
            url: Url::parse("https://api.openai.com/v1").unwrap(),
            credential: make_credential(ProviderId::OPENAI, "test-key"),
            custom_headers: None,
            auth_methods: vec![forge_domain::AuthMethod::OAuthDevice(
                forge_domain::OAuthConfig {
                    auth_url: Url::parse("https://example.com/auth").unwrap(),
                    token_url: Url::parse("https://example.com/token").unwrap(),
                    client_id: forge_domain::ClientId::from("client-id".to_string()),
                    scopes: vec![],
                    redirect_uri: None,
                    use_pkce: false,
                    token_refresh_url: None,
                    custom_headers: Some(
                        [
                            ("X-Header1".to_string(), "value1".to_string()),
                            ("X-Header2".to_string(), "value2".to_string()),
                        ]
                        .into_iter()
                        .collect(),
                    ),
                    extra_auth_params: None,
                },
            )],
            url_params: vec![],
            models: None,
        };

        let infra = Arc::new(MockHttpClient { client: reqwest::Client::new(), config_websocket: Arc::new(std::sync::Mutex::new(None)), config_beta_features: Arc::new(std::sync::Mutex::new(None)), config_turn_metadata: Arc::new(std::sync::Mutex::new(None)), config_attestation_token: Arc::new(std::sync::Mutex::new(None)) });
        let provider_impl = OpenAIResponsesProvider::<MockHttpClient>::new(provider, infra);
        let headers = provider_impl.get_headers();

        assert_eq!(headers.len(), 3);
        let header_names: Vec<&str> = headers.iter().map(|h| h.0.as_str()).collect();
        assert!(header_names.contains(&"authorization"));
        assert!(header_names.contains(&"X-Header1"));
        assert!(header_names.contains(&"X-Header2"));
    }

    #[test]
    fn test_get_headers_with_codex_device_custom_headers() {
        let provider = Provider {
            id: ProviderId::CODEX,
            provider_type: forge_domain::ProviderType::Llm,
            response: Some(ProviderResponse::OpenAI),
            url: Url::parse("https://chatgpt.com/backend-api/codex/responses").unwrap(),
            credential: make_credential(ProviderId::CODEX, "test-token"),
            custom_headers: None,
            auth_methods: vec![forge_domain::AuthMethod::CodexDevice(
                forge_domain::OAuthConfig {
                    auth_url: Url::parse(
                        "https://auth.openai.com/api/accounts/deviceauth/usercode",
                    )
                    .unwrap(),
                    token_url: Url::parse("https://auth.openai.com/oauth/token").unwrap(),
                    client_id: forge_domain::ClientId::from(
                        "app_EMoamEEZ73f0CkXaXp7hrann".to_string(),
                    ),
                    scopes: vec![],
                    redirect_uri: None,
                    use_pkce: false,
                    token_refresh_url: None,
                    custom_headers: Some(
                        [("originator".to_string(), "forge".to_string())]
                            .into_iter()
                            .collect(),
                    ),
                    extra_auth_params: None,
                },
            )],
            url_params: vec![],
            models: None,
        };

        let infra = Arc::new(MockHttpClient { client: reqwest::Client::new(), config_websocket: Arc::new(std::sync::Mutex::new(None)), config_beta_features: Arc::new(std::sync::Mutex::new(None)), config_turn_metadata: Arc::new(std::sync::Mutex::new(None)), config_attestation_token: Arc::new(std::sync::Mutex::new(None)) });
        let provider_impl = OpenAIResponsesProvider::<MockHttpClient>::new(provider, infra);
        let actual = provider_impl.get_headers();

        let header_names: Vec<&str> = actual.iter().map(|h| h.0.as_str()).collect();
        assert!(header_names.contains(&"authorization"));
        assert!(header_names.contains(&"originator"));
    }

    #[test]
    fn test_get_headers_codex_includes_chatgpt_account_id() {
        let mut url_params = HashMap::new();
        url_params.insert(
            forge_domain::URLParam::from("chatgpt_account_id".to_string()),
            forge_domain::URLParamValue::from("acct_test_123".to_string()),
        );

        let provider = Provider {
            id: ProviderId::CODEX,
            provider_type: forge_domain::ProviderType::Llm,
            response: Some(ProviderResponse::OpenAI),
            url: Url::parse("https://chatgpt.com/backend-api/codex/responses").unwrap(),
            credential: Some(forge_domain::AuthCredential {
                id: ProviderId::CODEX,
                auth_details: forge_domain::AuthDetails::OAuth {
                    tokens: forge_domain::OAuthTokens::new(
                        "access-token",
                        None::<String>,
                        chrono::Utc::now() + chrono::Duration::hours(1),
                    ),
                    config: forge_domain::OAuthConfig {
                        auth_url: Url::parse(
                            "https://auth.openai.com/api/accounts/deviceauth/usercode",
                        )
                        .unwrap(),
                        token_url: Url::parse("https://auth.openai.com/oauth/token").unwrap(),
                        client_id: forge_domain::ClientId::from("app_test".to_string()),
                        scopes: vec![],
                        redirect_uri: None,
                        use_pkce: false,
                        token_refresh_url: None,
                        custom_headers: None,
                        extra_auth_params: None,
                    },
                },
                url_params,
            }),
            auth_methods: vec![],
            url_params: vec![],
            models: None,
            custom_headers: None,
        };

        let infra = Arc::new(MockHttpClient { client: reqwest::Client::new(), config_websocket: Arc::new(std::sync::Mutex::new(None)), config_beta_features: Arc::new(std::sync::Mutex::new(None)), config_turn_metadata: Arc::new(std::sync::Mutex::new(None)), config_attestation_token: Arc::new(std::sync::Mutex::new(None)) });
        let provider_impl = OpenAIResponsesProvider::<MockHttpClient>::new(provider, infra);
        let actual = provider_impl.get_headers();

        let account_header = actual.iter().find(|(k, _)| k == "ChatGPT-Account-Id");
        assert!(account_header.is_some());
        assert_eq!(account_header.unwrap().1, "acct_test_123");
    }

    #[test]
    fn test_get_headers_codex_omits_chatgpt_account_id_when_missing() {
        let provider = Provider {
            id: ProviderId::CODEX,
            provider_type: forge_domain::ProviderType::Llm,
            response: Some(ProviderResponse::OpenAI),
            url: Url::parse("https://chatgpt.com/backend-api/codex/responses").unwrap(),
            credential: make_credential(ProviderId::CODEX, "test-token"),
            custom_headers: None,
            auth_methods: vec![],
            url_params: vec![],
            models: None,
        };

        let infra = Arc::new(MockHttpClient { client: reqwest::Client::new(), config_websocket: Arc::new(std::sync::Mutex::new(None)), config_beta_features: Arc::new(std::sync::Mutex::new(None)), config_turn_metadata: Arc::new(std::sync::Mutex::new(None)), config_attestation_token: Arc::new(std::sync::Mutex::new(None)) });
        let provider_impl = OpenAIResponsesProvider::<MockHttpClient>::new(provider, infra);
        let actual = provider_impl.get_headers();

        let account_header = actual.iter().find(|(k, _)| k == "ChatGPT-Account-Id");
        assert!(account_header.is_none());
    }

    #[test]
    fn test_get_headers_non_codex_does_not_include_chatgpt_account_id() {
        let mut url_params = HashMap::new();
        url_params.insert(
            forge_domain::URLParam::from("chatgpt_account_id".to_string()),
            forge_domain::URLParamValue::from("acct_should_not_appear".to_string()),
        );

        let provider = Provider {
            id: ProviderId::OPENAI,
            provider_type: forge_domain::ProviderType::Llm,
            response: Some(ProviderResponse::OpenAI),
            url: Url::parse("https://api.openai.com/v1").unwrap(),
            credential: Some(forge_domain::AuthCredential {
                id: ProviderId::OPENAI,
                auth_details: forge_domain::AuthDetails::ApiKey(forge_domain::ApiKey::from(
                    "test-key".to_string(),
                )),
                url_params,
            }),
            auth_methods: vec![],
            url_params: vec![],
            models: None,
            custom_headers: None,
        };

        let infra = Arc::new(MockHttpClient { client: reqwest::Client::new(), config_websocket: Arc::new(std::sync::Mutex::new(None)), config_beta_features: Arc::new(std::sync::Mutex::new(None)), config_turn_metadata: Arc::new(std::sync::Mutex::new(None)), config_attestation_token: Arc::new(std::sync::Mutex::new(None)) });
        let provider_impl = OpenAIResponsesProvider::<MockHttpClient>::new(provider, infra);
        let actual = provider_impl.get_headers();

        let account_header = actual.iter().find(|(k, _)| k == "ChatGPT-Account-Id");
        assert!(account_header.is_none());
    }

    #[test]
    fn test_get_headers_codex_with_conversation_id_includes_conversation_headers() {
        let provider = Provider {
            id: ProviderId::CODEX,
            provider_type: forge_domain::ProviderType::Llm,
            response: Some(ProviderResponse::OpenAI),
            url: Url::parse("https://chatgpt.com/backend-api/codex/responses").unwrap(),
            credential: make_credential(ProviderId::CODEX, "test-token"),
            custom_headers: None,
            auth_methods: vec![],
            url_params: vec![],
            models: None,
        };

        let infra = Arc::new(MockHttpClient { client: reqwest::Client::new(), config_websocket: Arc::new(std::sync::Mutex::new(None)), config_beta_features: Arc::new(std::sync::Mutex::new(None)), config_turn_metadata: Arc::new(std::sync::Mutex::new(None)), config_attestation_token: Arc::new(std::sync::Mutex::new(None)) });
        let provider_impl = OpenAIResponsesProvider::<MockHttpClient>::new(provider, infra);
        let fixture = "conversation_test_123";

        let actual = provider_impl.get_headers_for_conversation(Some(fixture));

        // Mirrors codex-rs `build_session_headers()`: kebab-case
        // `session-id` AND `thread-id` are emitted as two separate headers,
        // both set to the conversation id. The earlier snake-case
        // `session_id` form was an accidental fork-style deviation that
        // upstream's parsers don't recognise.
        let x_client_request_id = actual
            .iter()
            .find(|(k, _)| k == "x-client-request-id")
            .map(|(_, v)| v.as_str());
        let session_id = actual
            .iter()
            .find(|(k, _)| k == "session-id")
            .map(|(_, v)| v.as_str());
        let thread_id = actual
            .iter()
            .find(|(k, _)| k == "thread-id")
            .map(|(_, v)| v.as_str());

        let expected = Some(fixture);
        assert_eq!(x_client_request_id, expected);
        assert_eq!(session_id, expected);
        assert_eq!(thread_id, expected);

        // Regression guard: the old snake-case form must not be present.
        let legacy_session_id = actual.iter().any(|(k, _)| k == "session_id");
        assert!(
            !legacy_session_id,
            "snake-case `session_id` is the old non-parity form and must not be emitted"
        );
    }

    #[test]
    fn test_get_headers_non_codex_with_conversation_id_omits_conversation_headers() {
        let provider = openai_responses("test-key", "https://api.openai.com/v1");
        let infra = Arc::new(MockHttpClient { client: reqwest::Client::new(), config_websocket: Arc::new(std::sync::Mutex::new(None)), config_beta_features: Arc::new(std::sync::Mutex::new(None)), config_turn_metadata: Arc::new(std::sync::Mutex::new(None)), config_attestation_token: Arc::new(std::sync::Mutex::new(None)) });
        let provider_impl = OpenAIResponsesProvider::<MockHttpClient>::new(provider, infra);

        let actual = provider_impl.get_headers_for_conversation(Some("conversation_test_123"));

        let x_client_request_id = actual.iter().find(|(k, _)| k == "x-client-request-id");
        let session_id = actual.iter().find(|(k, _)| k == "session_id");

        assert!(x_client_request_id.is_none());
        assert!(session_id.is_none());
    }

    #[test]
    fn test_get_headers_codex_without_conversation_id_omits_conversation_headers() {
        let provider = Provider {
            id: ProviderId::CODEX,
            provider_type: forge_domain::ProviderType::Llm,
            response: Some(ProviderResponse::OpenAI),
            url: Url::parse("https://chatgpt.com/backend-api/codex/responses").unwrap(),
            credential: make_credential(ProviderId::CODEX, "test-token"),
            custom_headers: None,
            auth_methods: vec![],
            url_params: vec![],
            models: None,
        };

        let infra = Arc::new(MockHttpClient { client: reqwest::Client::new(), config_websocket: Arc::new(std::sync::Mutex::new(None)), config_beta_features: Arc::new(std::sync::Mutex::new(None)), config_turn_metadata: Arc::new(std::sync::Mutex::new(None)), config_attestation_token: Arc::new(std::sync::Mutex::new(None)) });
        let provider_impl = OpenAIResponsesProvider::<MockHttpClient>::new(provider, infra);

        let actual = provider_impl.get_headers_for_conversation(None);

        let x_client_request_id = actual.iter().find(|(k, _)| k == "x-client-request-id");
        let session_id = actual.iter().find(|(k, _)| k == "session_id");

        assert!(x_client_request_id.is_none());
        assert!(session_id.is_none());
    }

    /// `OAI-Product-Sku: codex` is **not** sent by upstream codex-rs on the
    /// Responses API path (it lives on the separate ChatGPT backend client
    /// in `chatgpt_client.rs`). We previously emitted it unconditionally —
    /// this test guards against it sneaking back in. The chatgpt.com Codex
    /// endpoint silently accepts unknown headers either way, so the wire
    /// behaviour is unchanged; we just stop misleadingly labelling traffic.
    #[test]
    fn test_get_headers_codex_omits_oai_product_sku() {
        let provider = Provider {
            id: ProviderId::CODEX,
            provider_type: forge_domain::ProviderType::Llm,
            response: Some(ProviderResponse::OpenAI),
            url: Url::parse("https://chatgpt.com/backend-api/codex/responses").unwrap(),
            credential: make_credential(ProviderId::CODEX, "test-token"),
            custom_headers: None,
            auth_methods: vec![],
            url_params: vec![],
            models: None,
        };

        let infra = Arc::new(MockHttpClient { client: reqwest::Client::new(), config_websocket: Arc::new(std::sync::Mutex::new(None)), config_beta_features: Arc::new(std::sync::Mutex::new(None)), config_turn_metadata: Arc::new(std::sync::Mutex::new(None)), config_attestation_token: Arc::new(std::sync::Mutex::new(None)) });
        let provider_impl = OpenAIResponsesProvider::<MockHttpClient>::new(provider, infra);

        let actual = provider_impl.get_headers_for_conversation(Some("conv-1"));

        let oai_sku = actual
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("OAI-Product-Sku"));

        assert_eq!(oai_sku, None);
    }

    /// Non-Codex providers (e.g. plain OpenAI Responses-compatible
    /// endpoints) also must not receive `OAI-Product-Sku: codex`. Kept
    /// for symmetry with the Codex check above.
    #[test]
    fn test_get_headers_non_codex_omits_oai_product_sku() {
        let provider = Provider {
            id: ProviderId::OPENAI,
            provider_type: forge_domain::ProviderType::Llm,
            response: Some(ProviderResponse::OpenAI),
            url: Url::parse("https://api.openai.com/v1/chat/completions").unwrap(),
            credential: make_credential(ProviderId::OPENAI, "test-token"),
            custom_headers: None,
            auth_methods: vec![],
            url_params: vec![],
            models: None,
        };

        let infra = Arc::new(MockHttpClient { client: reqwest::Client::new(), config_websocket: Arc::new(std::sync::Mutex::new(None)), config_beta_features: Arc::new(std::sync::Mutex::new(None)), config_turn_metadata: Arc::new(std::sync::Mutex::new(None)), config_attestation_token: Arc::new(std::sync::Mutex::new(None)) });
        let provider_impl = OpenAIResponsesProvider::<MockHttpClient>::new(provider, infra);

        let actual = provider_impl.get_headers_for_conversation(Some("conv-1"));

        let oai_sku = actual
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("OAI-Product-Sku"));

        assert_eq!(oai_sku, None);
    }

    /// Direct test of `read_or_generate_installation_id` against a real
    /// tempdir-backed Environment. On a fresh dir the helper must
    /// generate a UUIDv4, write it, and return it.
    #[test]
    fn test_read_or_generate_installation_id_generates_on_fresh_install() {
        let dir = tempfile::tempdir().expect("create tempdir");
        let env = forge_domain::Environment {
            os: "test".into(),
            cwd: dir.path().to_path_buf(),
            home: Some(dir.path().to_path_buf()),
            shell: "/bin/sh".into(),
            base_path: dir.path().to_path_buf(),
        };

        let actual = read_or_generate_installation_id(&env).expect("generate id");

        // UUIDv4 hyphenated form is 36 chars; parsing it must succeed.
        assert_eq!(actual.len(), 36);
        let parsed = uuid::Uuid::parse_str(&actual).expect("returned id is a valid UUID");
        assert_eq!(parsed.get_version_num(), 4);

        // File on disk must exist and contain the same string.
        let on_disk = std::fs::read_to_string(env.installation_id_path()).expect("read back");
        assert_eq!(on_disk.trim(), actual);
    }

    /// Second call must return the same UUID as the first — the value
    /// is a stable per-install identifier.
    #[test]
    fn test_read_or_generate_installation_id_is_idempotent() {
        let dir = tempfile::tempdir().expect("create tempdir");
        let env = forge_domain::Environment {
            os: "test".into(),
            cwd: dir.path().to_path_buf(),
            home: Some(dir.path().to_path_buf()),
            shell: "/bin/sh".into(),
            base_path: dir.path().to_path_buf(),
        };

        let first = read_or_generate_installation_id(&env).expect("first call");
        let second = read_or_generate_installation_id(&env).expect("second call");

        assert_eq!(first, second);
    }

    /// `x-codex-window-id` is sent on every Codex request as a stable
    /// per-process value in the format `{thread_id}:{generation}` (mirrors
    /// codex-rs `current_window_id()`). Two calls from the same provider
    /// must produce the same id.
    #[test]
    fn test_get_headers_codex_includes_window_id_and_is_stable() {
        let provider = Provider {
            id: ProviderId::CODEX,
            provider_type: forge_domain::ProviderType::Llm,
            response: Some(ProviderResponse::OpenAI),
            url: Url::parse("https://chatgpt.com/backend-api/codex/responses").unwrap(),
            credential: make_credential(ProviderId::CODEX, "test-token"),
            custom_headers: None,
            auth_methods: vec![],
            url_params: vec![],
            models: None,
        };

        let infra = Arc::new(MockHttpClient { client: reqwest::Client::new(), config_websocket: Arc::new(std::sync::Mutex::new(None)), config_beta_features: Arc::new(std::sync::Mutex::new(None)), config_turn_metadata: Arc::new(std::sync::Mutex::new(None)), config_attestation_token: Arc::new(std::sync::Mutex::new(None)) });
        let provider_impl =
            OpenAIResponsesProvider::<MockHttpClient>::new(provider, infra);

        let first = provider_impl.get_headers_for_conversation(Some("conv-1"));
        let second = provider_impl.get_headers_for_conversation(Some("conv-1"));

        let first_id = first
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("x-codex-window-id"))
            .map(|(_, v)| v.clone())
            .expect("first call must include x-codex-window-id");
        let second_id = second
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("x-codex-window-id"))
            .map(|(_, v)| v.clone())
            .expect("second call must include x-codex-window-id");

        // Stable across calls for this process.
        assert_eq!(first_id, second_id);

        // Format must match codex-rs's `{thread_id}:{generation}`, parseable
        // by upstream's `split_window_id()` (thread_id is a UUIDv4, generation
        // is a u64). We pin generation at 0 since we don't model window
        // events; upstream tests show parent and child both at generation 0.
        let (thread_id, generation) = first_id
            .split_once(':')
            .expect("window id must be `{thread_id}:{generation}`");
        let parsed = uuid::Uuid::parse_str(thread_id).expect("thread_id is a valid UUID");
        assert_eq!(parsed.get_version_num(), 4);
        let _: u64 = generation.parse().expect("generation parses as u64");
        assert_eq!(generation, "0");
    }

    /// Non-Codex providers must not receive `x-codex-window-id` — it is a
    /// Codex-specific identity header.
    #[test]
    fn test_get_headers_non_codex_omits_window_id() {
        let provider = Provider {
            id: ProviderId::OPENAI,
            provider_type: forge_domain::ProviderType::Llm,
            response: Some(ProviderResponse::OpenAI),
            url: Url::parse("https://api.openai.com/v1/chat/completions").unwrap(),
            credential: make_credential(ProviderId::OPENAI, "test-token"),
            custom_headers: None,
            auth_methods: vec![],
            url_params: vec![],
            models: None,
        };

        let infra = Arc::new(MockHttpClient { client: reqwest::Client::new(), config_websocket: Arc::new(std::sync::Mutex::new(None)), config_beta_features: Arc::new(std::sync::Mutex::new(None)), config_turn_metadata: Arc::new(std::sync::Mutex::new(None)), config_attestation_token: Arc::new(std::sync::Mutex::new(None)) });
        let provider_impl =
            OpenAIResponsesProvider::<MockHttpClient>::new(provider, infra);

        let actual = provider_impl
            .get_headers_for_conversation(Some("conv-1"))
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("x-codex-window-id"))
            .cloned();

        assert_eq!(actual, None);
    }

    /// `x-responsesapi-include-timing-metrics` is opt-in. Default config
    /// (`openai_responses_timing_metrics = None`) must not send it.
    #[test]
    fn test_get_headers_codex_omits_timing_metrics_by_default() {
        let provider = Provider {
            id: ProviderId::CODEX,
            provider_type: forge_domain::ProviderType::Llm,
            response: Some(ProviderResponse::OpenAI),
            url: Url::parse("https://chatgpt.com/backend-api/codex/responses").unwrap(),
            credential: make_credential(ProviderId::CODEX, "test-token"),
            custom_headers: None,
            auth_methods: vec![],
            url_params: vec![],
            models: None,
        };

        let infra = Arc::new(MockHttpClient { client: reqwest::Client::new(), config_websocket: Arc::new(std::sync::Mutex::new(None)), config_beta_features: Arc::new(std::sync::Mutex::new(None)), config_turn_metadata: Arc::new(std::sync::Mutex::new(None)), config_attestation_token: Arc::new(std::sync::Mutex::new(None)) });
        let provider_impl =
            OpenAIResponsesProvider::<MockHttpClient>::new(provider, infra);

        let actual = provider_impl
            .get_headers_for_conversation(Some("conv-1"))
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("x-responsesapi-include-timing-metrics"))
            .cloned();

        assert_eq!(actual, None);
    }

    /// `x-codex-beta-features` is opt-in. Default config (empty
    /// `openai_responses_beta_features`) must not send it.
    #[test]
    fn test_get_headers_codex_omits_beta_features_by_default() {
        let provider = Provider {
            id: ProviderId::CODEX,
            provider_type: forge_domain::ProviderType::Llm,
            response: Some(ProviderResponse::OpenAI),
            url: Url::parse("https://chatgpt.com/backend-api/codex/responses").unwrap(),
            credential: make_credential(ProviderId::CODEX, "test-token"),
            custom_headers: None,
            auth_methods: vec![],
            url_params: vec![],
            models: None,
        };

        let infra = Arc::new(MockHttpClient {
            client: reqwest::Client::new(),
            config_websocket: Arc::new(std::sync::Mutex::new(None)),
            config_beta_features: Arc::new(std::sync::Mutex::new(None)),
            config_turn_metadata: Arc::new(std::sync::Mutex::new(None)),
            config_attestation_token: Arc::new(std::sync::Mutex::new(None)),
        });
        let provider_impl = OpenAIResponsesProvider::<MockHttpClient>::new(provider, infra);

        let actual = provider_impl
            .get_headers_for_conversation(Some("conv-1"))
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("x-codex-beta-features"))
            .cloned();

        assert_eq!(actual, None);
    }

    /// When `openai_responses_beta_features` is set, the header lands as a
    /// comma-separated list on the wire, mirroring upstream `codex-rs`'s
    /// `build_websocket_headers()`.
    #[test]
    fn test_get_headers_codex_emits_beta_features_when_configured() {
        let provider = Provider {
            id: ProviderId::CODEX,
            provider_type: forge_domain::ProviderType::Llm,
            response: Some(ProviderResponse::OpenAI),
            url: Url::parse("https://chatgpt.com/backend-api/codex/responses").unwrap(),
            credential: make_credential(ProviderId::CODEX, "test-token"),
            custom_headers: None,
            auth_methods: vec![],
            url_params: vec![],
            models: None,
        };

        let infra = Arc::new(MockHttpClient {
            client: reqwest::Client::new(),
            config_websocket: Arc::new(std::sync::Mutex::new(None)),
            config_beta_features: Arc::new(std::sync::Mutex::new(None)),
            config_turn_metadata: Arc::new(std::sync::Mutex::new(None)),
            config_attestation_token: Arc::new(std::sync::Mutex::new(None)),
        });
        infra.set_config_beta_features(vec![
            "responses_websockets_v2".to_string(),
            "memory_search".to_string(),
        ]);
        let provider_impl = OpenAIResponsesProvider::<MockHttpClient>::new(provider, infra);

        let actual = provider_impl
            .get_headers_for_conversation(Some("conv-1"))
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("x-codex-beta-features"))
            .map(|(_, v)| v.clone());

        assert_eq!(
            actual.as_deref(),
            Some("responses_websockets_v2,memory_search")
        );
    }

    /// Non-Codex providers must NOT receive `x-codex-beta-features` even
    /// when the config field is populated — it's a Codex-specific
    /// extension and would be a leak otherwise.
    #[test]
    fn test_get_headers_non_codex_omits_beta_features() {
        let provider = openai_responses("test-key", "https://api.openai.com/v1");
        let infra = Arc::new(MockHttpClient {
            client: reqwest::Client::new(),
            config_websocket: Arc::new(std::sync::Mutex::new(None)),
            config_beta_features: Arc::new(std::sync::Mutex::new(None)),
            config_turn_metadata: Arc::new(std::sync::Mutex::new(None)),
            config_attestation_token: Arc::new(std::sync::Mutex::new(None)),
        });
        infra.set_config_beta_features(vec!["should_not_leak".to_string()]);
        let provider_impl = OpenAIResponsesProvider::<MockHttpClient>::new(provider, infra);

        let actual = provider_impl
            .get_headers_for_conversation(Some("conv-1"))
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("x-codex-beta-features"))
            .cloned();

        assert_eq!(actual, None);
    }

    /// `x-codex-turn-metadata` is opt-in. Default config (empty
    /// `openai_responses_turn_metadata` BTreeMap) must not send it.
    #[test]
    fn test_get_headers_codex_omits_turn_metadata_by_default() {
        let provider = Provider {
            id: ProviderId::CODEX,
            provider_type: forge_domain::ProviderType::Llm,
            response: Some(ProviderResponse::OpenAI),
            url: Url::parse("https://chatgpt.com/backend-api/codex/responses").unwrap(),
            credential: make_credential(ProviderId::CODEX, "test-token"),
            custom_headers: None,
            auth_methods: vec![],
            url_params: vec![],
            models: None,
        };
        let infra = Arc::new(MockHttpClient {
            client: reqwest::Client::new(),
            config_websocket: Arc::new(std::sync::Mutex::new(None)),
            config_beta_features: Arc::new(std::sync::Mutex::new(None)),
            config_turn_metadata: Arc::new(std::sync::Mutex::new(None)),
            config_attestation_token: Arc::new(std::sync::Mutex::new(None)),
        });
        let provider_impl = OpenAIResponsesProvider::<MockHttpClient>::new(provider, infra);
        let actual = provider_impl
            .get_headers_for_conversation(Some("conv-1"))
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("x-codex-turn-metadata"))
            .cloned();
        assert_eq!(actual, None);
    }

    /// When `openai_responses_turn_metadata` is set, the header lands as a
    /// JSON object on the wire. `BTreeMap` is used in the config so the
    /// JSON output has stable alphabetical key ordering across runs.
    #[test]
    fn test_get_headers_codex_emits_turn_metadata_when_configured() {
        let provider = Provider {
            id: ProviderId::CODEX,
            provider_type: forge_domain::ProviderType::Llm,
            response: Some(ProviderResponse::OpenAI),
            url: Url::parse("https://chatgpt.com/backend-api/codex/responses").unwrap(),
            credential: make_credential(ProviderId::CODEX, "test-token"),
            custom_headers: None,
            auth_methods: vec![],
            url_params: vec![],
            models: None,
        };
        let infra = Arc::new(MockHttpClient {
            client: reqwest::Client::new(),
            config_websocket: Arc::new(std::sync::Mutex::new(None)),
            config_beta_features: Arc::new(std::sync::Mutex::new(None)),
            config_turn_metadata: Arc::new(std::sync::Mutex::new(None)),
            config_attestation_token: Arc::new(std::sync::Mutex::new(None)),
        });
        let mut metadata = std::collections::BTreeMap::new();
        metadata.insert("repo".to_string(), "codegraff".to_string());
        metadata.insert("environment".to_string(), "production".to_string());
        infra.set_config_turn_metadata(metadata);
        let provider_impl = OpenAIResponsesProvider::<MockHttpClient>::new(provider, infra);
        let actual = provider_impl
            .get_headers_for_conversation(Some("conv-1"))
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("x-codex-turn-metadata"))
            .map(|(_, v)| v.clone());
        assert_eq!(
            actual.as_deref(),
            Some(r#"{"environment":"production","repo":"codegraff"}"#)
        );
    }

    /// Non-Codex providers must NOT receive `x-codex-turn-metadata`.
    #[test]
    fn test_get_headers_non_codex_omits_turn_metadata() {
        let provider = openai_responses("test-key", "https://api.openai.com/v1");
        let infra = Arc::new(MockHttpClient {
            client: reqwest::Client::new(),
            config_websocket: Arc::new(std::sync::Mutex::new(None)),
            config_beta_features: Arc::new(std::sync::Mutex::new(None)),
            config_turn_metadata: Arc::new(std::sync::Mutex::new(None)),
            config_attestation_token: Arc::new(std::sync::Mutex::new(None)),
        });
        let mut metadata = std::collections::BTreeMap::new();
        metadata.insert("should_not_leak".to_string(), "yes".to_string());
        infra.set_config_turn_metadata(metadata);
        let provider_impl = OpenAIResponsesProvider::<MockHttpClient>::new(provider, infra);
        let actual = provider_impl
            .get_headers_for_conversation(Some("conv-1"))
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("x-codex-turn-metadata"))
            .cloned();
        assert_eq!(actual, None);
    }

    /// `x-openai-attestation` is opt-in. Default config
    /// (`openai_responses_attestation_token = None`) must not send it.
    #[test]
    fn test_get_headers_codex_omits_attestation_by_default() {
        let provider = Provider {
            id: ProviderId::CODEX,
            provider_type: forge_domain::ProviderType::Llm,
            response: Some(ProviderResponse::OpenAI),
            url: Url::parse("https://chatgpt.com/backend-api/codex/responses").unwrap(),
            credential: make_credential(ProviderId::CODEX, "test-token"),
            custom_headers: None,
            auth_methods: vec![],
            url_params: vec![],
            models: None,
        };
        let infra = Arc::new(MockHttpClient {
            client: reqwest::Client::new(),
            config_websocket: Arc::new(std::sync::Mutex::new(None)),
            config_beta_features: Arc::new(std::sync::Mutex::new(None)),
            config_turn_metadata: Arc::new(std::sync::Mutex::new(None)),
            config_attestation_token: Arc::new(std::sync::Mutex::new(None)),
        });
        let provider_impl = OpenAIResponsesProvider::<MockHttpClient>::new(provider, infra);
        let actual = provider_impl
            .get_headers_for_conversation(Some("conv-1"))
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("x-openai-attestation"))
            .cloned();
        assert_eq!(actual, None);
    }

    /// When configured on a Codex provider, the value is forwarded
    /// verbatim. We do NOT inspect token format ("v1.<opaque>" is
    /// upstream's convention but the field is opaque to us).
    #[test]
    fn test_get_headers_codex_emits_attestation_when_configured() {
        let provider = Provider {
            id: ProviderId::CODEX,
            provider_type: forge_domain::ProviderType::Llm,
            response: Some(ProviderResponse::OpenAI),
            url: Url::parse("https://chatgpt.com/backend-api/codex/responses").unwrap(),
            credential: make_credential(ProviderId::CODEX, "test-token"),
            custom_headers: None,
            auth_methods: vec![],
            url_params: vec![],
            models: None,
        };
        let infra = Arc::new(MockHttpClient {
            client: reqwest::Client::new(),
            config_websocket: Arc::new(std::sync::Mutex::new(None)),
            config_beta_features: Arc::new(std::sync::Mutex::new(None)),
            config_turn_metadata: Arc::new(std::sync::Mutex::new(None)),
            config_attestation_token: Arc::new(std::sync::Mutex::new(None)),
        });
        infra.set_config_attestation_token("v1.opaque-token-blob".to_string());
        let provider_impl = OpenAIResponsesProvider::<MockHttpClient>::new(provider, infra);
        let actual = provider_impl
            .get_headers_for_conversation(Some("conv-1"))
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("x-openai-attestation"))
            .map(|(_, v)| v.clone());
        assert_eq!(actual.as_deref(), Some("v1.opaque-token-blob"));
    }

    /// Non-Codex providers must NOT receive `x-openai-attestation` even
    /// when the config field is populated.
    #[test]
    fn test_get_headers_non_codex_omits_attestation() {
        let provider = openai_responses("test-key", "https://api.openai.com/v1");
        let infra = Arc::new(MockHttpClient {
            client: reqwest::Client::new(),
            config_websocket: Arc::new(std::sync::Mutex::new(None)),
            config_beta_features: Arc::new(std::sync::Mutex::new(None)),
            config_turn_metadata: Arc::new(std::sync::Mutex::new(None)),
            config_attestation_token: Arc::new(std::sync::Mutex::new(None)),
        });
        infra.set_config_attestation_token("v1.should-not-leak".to_string());
        let provider_impl = OpenAIResponsesProvider::<MockHttpClient>::new(provider, infra);
        let actual = provider_impl
            .get_headers_for_conversation(Some("conv-1"))
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("x-openai-attestation"))
            .cloned();
        assert_eq!(actual, None);
    }

    /// Empty-string token treated identically to `None` — `.filter(!is_empty)`
    /// guards against the `OPENAI_ATTESTATION_TOKEN=""` accidental-empty
    /// footgun.
    #[test]
    fn test_get_headers_codex_omits_attestation_when_token_is_empty_string() {
        let provider = Provider {
            id: ProviderId::CODEX,
            provider_type: forge_domain::ProviderType::Llm,
            response: Some(ProviderResponse::OpenAI),
            url: Url::parse("https://chatgpt.com/backend-api/codex/responses").unwrap(),
            credential: make_credential(ProviderId::CODEX, "test-token"),
            custom_headers: None,
            auth_methods: vec![],
            url_params: vec![],
            models: None,
        };
        let infra = Arc::new(MockHttpClient {
            client: reqwest::Client::new(),
            config_websocket: Arc::new(std::sync::Mutex::new(None)),
            config_beta_features: Arc::new(std::sync::Mutex::new(None)),
            config_turn_metadata: Arc::new(std::sync::Mutex::new(None)),
            config_attestation_token: Arc::new(std::sync::Mutex::new(None)),
        });
        infra.set_config_attestation_token(String::new());
        let provider_impl = OpenAIResponsesProvider::<MockHttpClient>::new(provider, infra);
        let actual = provider_impl
            .get_headers_for_conversation(Some("conv-1"))
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("x-openai-attestation"))
            .cloned();
        assert_eq!(actual, None);
    }

    /// `preconnect_websocket` is a no-op when prewarm is off (default).
    /// Best-effort by design — never panics, never errors.
    #[tokio::test]
    async fn test_preconnect_websocket_noop_when_prewarm_disabled() {
        let provider = Provider {
            id: ProviderId::CODEX,
            provider_type: forge_domain::ProviderType::Llm,
            response: Some(ProviderResponse::OpenAI),
            url: Url::parse("https://chatgpt.com/backend-api/codex/responses").unwrap(),
            credential: make_credential(ProviderId::CODEX, "test-token"),
            custom_headers: None,
            auth_methods: vec![],
            url_params: vec![],
            models: None,
        };
        let infra = Arc::new(MockHttpClient {
            client: reqwest::Client::new(),
            config_websocket: Arc::new(std::sync::Mutex::new(None)),
            config_beta_features: Arc::new(std::sync::Mutex::new(None)),
            config_turn_metadata: Arc::new(std::sync::Mutex::new(None)),
            config_attestation_token: Arc::new(std::sync::Mutex::new(None)),
        });
        let provider_impl = OpenAIResponsesProvider::<MockHttpClient>::new(provider, infra);
        provider_impl.preconnect_websocket("conv-1").await;
    }

    /// `preconnect_websocket` is a no-op for non-Codex providers — they
    /// have no Codex WS endpoint, so opening a connection would fail.
    #[tokio::test]
    async fn test_preconnect_websocket_noop_for_non_codex_provider() {
        let provider = openai_responses("test-key", "https://api.openai.com/v1");
        let infra = Arc::new(MockHttpClient {
            client: reqwest::Client::new(),
            config_websocket: Arc::new(std::sync::Mutex::new(None)),
            config_beta_features: Arc::new(std::sync::Mutex::new(None)),
            config_turn_metadata: Arc::new(std::sync::Mutex::new(None)),
            config_attestation_token: Arc::new(std::sync::Mutex::new(None)),
        });
        let provider_impl = OpenAIResponsesProvider::<MockHttpClient>::new(provider, infra);
        provider_impl.preconnect_websocket("conv-1").await;
    }

    /// `OpenAIResponsesResponseRepository::preconnect_websocket` is the
    /// production wire-path: it builds an internal provider that shares the
    /// repository's `WebSocketSessions` + `WsDisabledFlag` and delegates to
    /// the leaf preconnect. Default `openai_responses_prewarm = false` keeps
    /// it as a no-op — verifying through the trait dispatch makes sure the
    /// TUI startup wiring doesn't accidentally bypass the opt-in gate.
    #[tokio::test]
    async fn test_response_repository_preconnect_websocket_noop_when_prewarm_disabled() {
        use forge_domain::ChatRepository;
        let provider = Provider {
            id: ProviderId::CODEX,
            provider_type: forge_domain::ProviderType::Llm,
            response: Some(ProviderResponse::OpenAIResponses),
            url: Url::parse("https://chatgpt.com/backend-api/codex/responses").unwrap(),
            credential: make_credential(ProviderId::CODEX, "test-token"),
            custom_headers: None,
            auth_methods: vec![],
            url_params: vec![],
            models: None,
        };
        let infra = Arc::new(MockHttpClient {
            client: reqwest::Client::new(),
            config_websocket: Arc::new(std::sync::Mutex::new(None)),
            config_beta_features: Arc::new(std::sync::Mutex::new(None)),
            config_turn_metadata: Arc::new(std::sync::Mutex::new(None)),
            config_attestation_token: Arc::new(std::sync::Mutex::new(None)),
        });
        let repo = OpenAIResponsesResponseRepository::new(infra);
        repo.preconnect_websocket(provider, "conv-1").await;
    }

    /// On Unix the freshly-generated file must be `0o600` (owner
    /// read/write only), matching the security policy already applied
    /// to `.credentials.json` and `.mcp-credentials.json`. Other local
    /// users must not be able to lift the installation id.
    #[cfg(unix)]
    #[test]
    fn test_read_or_generate_installation_id_file_is_owner_only() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().expect("create tempdir");
        let env = forge_domain::Environment {
            os: "test".into(),
            cwd: dir.path().to_path_buf(),
            home: Some(dir.path().to_path_buf()),
            shell: "/bin/sh".into(),
            base_path: dir.path().to_path_buf(),
        };

        let _ = read_or_generate_installation_id(&env).expect("generate id");

        let mode = std::fs::metadata(env.installation_id_path())
            .expect("read metadata")
            .permissions()
            .mode()
            & 0o777;

        let expected = 0o600;
        assert_eq!(mode, expected);
    }

    /// Mirrors upstream `openai/codex` `client_metadata` body field. Codex
    /// requests must carry installation + window identity in the body in
    /// addition to the `x-codex-*` HTTP headers; non-Codex providers must
    /// NOT send the field (it is a Codex extension).
    #[test]
    fn test_build_codex_client_metadata_returns_some_for_codex() {
        let dir = tempfile::tempdir().expect("create tempdir");
        let env = forge_domain::Environment {
            os: "test".into(),
            cwd: dir.path().to_path_buf(),
            home: Some(dir.path().to_path_buf()),
            shell: "/bin/sh".into(),
            base_path: dir.path().to_path_buf(),
        };

        let actual = build_codex_client_metadata(true, &env).expect("metadata for codex");

        assert!(actual.contains_key("x-codex-installation-id"));
        assert!(actual.contains_key("x-codex-window-id"));
        assert!(actual.contains_key("traceparent"));
        assert!(actual.contains_key("tracestate"));
        let window_id = actual.get("x-codex-window-id").expect("window id");
        assert!(
            window_id.ends_with(":0"),
            "expected `<uuid>:0` window-id format, got {window_id}"
        );
    }

    /// `traceparent` follows W3C v00: `00-<32 hex>-<16 hex>-01`.
    /// Mirrors upstream codex's `response_create_client_metadata`.
    #[test]
    fn test_build_codex_client_metadata_traceparent_has_w3c_v00_shape() {
        let dir = tempfile::tempdir().expect("create tempdir");
        let env = forge_domain::Environment {
            os: "test".into(),
            cwd: dir.path().to_path_buf(),
            home: Some(dir.path().to_path_buf()),
            shell: "/bin/sh".into(),
            base_path: dir.path().to_path_buf(),
        };

        let actual = build_codex_client_metadata(true, &env).expect("metadata for codex");
        let traceparent = actual.get("traceparent").expect("traceparent");

        let parts: Vec<&str> = traceparent.split('-').collect();
        assert_eq!(parts.len(), 4, "expected 4 hyphen-separated parts: {traceparent}");
        assert_eq!(parts[0], "00", "expected version 00");
        assert_eq!(parts[1].len(), 32, "trace_id must be 32 hex chars");
        assert_eq!(parts[2].len(), 16, "span_id must be 16 hex chars");
        assert_eq!(parts[3], "01", "expected sampled flag");
        assert!(parts[1].chars().all(|c| c.is_ascii_hexdigit()));
        assert!(parts[2].chars().all(|c| c.is_ascii_hexdigit()));

        let tracestate = actual.get("tracestate").expect("tracestate");
        assert!(
            tracestate.contains("codegraff"),
            "expected vendor identifier in tracestate: {tracestate}"
        );
    }

    /// Each call must produce a fresh trace-id / span-id pair so distinct
    /// turns are distinguishable in upstream logs.
    #[test]
    fn test_build_codex_client_metadata_generates_fresh_trace_context_per_call() {
        let dir = tempfile::tempdir().expect("create tempdir");
        let env = forge_domain::Environment {
            os: "test".into(),
            cwd: dir.path().to_path_buf(),
            home: Some(dir.path().to_path_buf()),
            shell: "/bin/sh".into(),
            base_path: dir.path().to_path_buf(),
        };

        let first = build_codex_client_metadata(true, &env).expect("first metadata");
        let second = build_codex_client_metadata(true, &env).expect("second metadata");

        assert_ne!(
            first.get("traceparent"),
            second.get("traceparent"),
            "traceparent must vary per call"
        );
    }

    #[test]
    fn test_build_codex_client_metadata_returns_none_for_non_codex() {
        let dir = tempfile::tempdir().expect("create tempdir");
        let env = forge_domain::Environment {
            os: "test".into(),
            cwd: dir.path().to_path_buf(),
            home: Some(dir.path().to_path_buf()),
            shell: "/bin/sh".into(),
            base_path: dir.path().to_path_buf(),
        };

        let actual = build_codex_client_metadata(false, &env);

        assert_eq!(actual, None);
    }

    #[test]
    fn test_serialize_request_with_codex_metadata_injects_field_when_provided()
    -> anyhow::Result<()> {
        let request = oai::CreateResponse {
            model: Some("gpt-5".to_string()),
            input: oai::InputParam::Text("hi".to_string()),
            ..Default::default()
        };

        let mut metadata = HashMap::new();
        metadata.insert(
            "x-codex-installation-id".to_string(),
            "install-test".to_string(),
        );
        metadata.insert("x-codex-window-id".to_string(), "win-test:0".to_string());

        let bytes = serialize_request_with_codex_metadata(&request, Some(&metadata))?;
        let value: serde_json::Value = serde_json::from_slice(&bytes)?;

        let actual = value.get("client_metadata").expect("client_metadata field");
        assert_eq!(
            actual.get("x-codex-installation-id"),
            Some(&serde_json::Value::String("install-test".to_string()))
        );
        assert_eq!(
            actual.get("x-codex-window-id"),
            Some(&serde_json::Value::String("win-test:0".to_string()))
        );

        Ok(())
    }

    #[test]
    fn test_serialize_request_with_codex_metadata_omits_field_when_none() -> anyhow::Result<()> {
        let request = oai::CreateResponse {
            model: Some("gpt-5".to_string()),
            input: oai::InputParam::Text("hi".to_string()),
            ..Default::default()
        };

        let bytes = serialize_request_with_codex_metadata(&request, None)?;
        let value: serde_json::Value = serde_json::from_slice(&bytes)?;

        assert_eq!(value.get("client_metadata"), None);

        Ok(())
    }

    #[tokio::test]
    async fn test_openai_responses_repository_models_returns_empty() -> anyhow::Result<()> {
        let infra = Arc::new(MockHttpClient { client: reqwest::Client::new(), config_websocket: Arc::new(std::sync::Mutex::new(None)), config_beta_features: Arc::new(std::sync::Mutex::new(None)), config_turn_metadata: Arc::new(std::sync::Mutex::new(None)), config_attestation_token: Arc::new(std::sync::Mutex::new(None)) });
        let repo = OpenAIResponsesResponseRepository::new(infra);

        let provider = openai_responses("test-key", "https://api.openai.com/v1");
        let models = repo.models(provider).await?;

        assert!(models.is_empty());

        Ok(())
    }

    #[tokio::test]
    async fn test_openai_responses_provider_uses_direct_http_calls() -> anyhow::Result<()> {
        let mut fixture = MockServer::new().await;

        // Create SSE events for streaming response
        let events = vec![
            "event: response.output_text.delta".to_string(),
            format!(
                "data: {}",
                serde_json::json!({
                    "type": "response.output_text.delta",
                    "sequence_number": 1,
                    "item_id": "item_1",
                    "output_index": 0,
                    "content_index": 0,
                    "delta": "hello"
                })
            ),
            "event: response.completed".to_string(),
            format!(
                "data: {}",
                serde_json::json!({
                    "type": "response.completed",
                    "sequence_number": 2,
                    "response": openai_response_fixture()
                })
            ),
            "event: done".to_string(),
            "data: [DONE]".to_string(),
        ];

        let mock = fixture.mock_responses_stream(events, 200).await;

        let provider = openai_responses(
            "test-api-key",
            &format!("{}/v1/chat/completions", fixture.url()),
        );

        let infra = Arc::new(MockHttpClient { client: reqwest::Client::new(), config_websocket: Arc::new(std::sync::Mutex::new(None)), config_beta_features: Arc::new(std::sync::Mutex::new(None)), config_turn_metadata: Arc::new(std::sync::Mutex::new(None)), config_attestation_token: Arc::new(std::sync::Mutex::new(None)) });
        let provider_impl: OpenAIResponsesProvider<_> =
            OpenAIResponsesProvider::new(provider, infra);
        let context = ChatContext::default()
            .add_message(ContextMessage::user("Hi", None))
            .stream(true);

        let mut stream = provider_impl
            .chat(&ModelId::from("codex-mini-latest"), context)
            .await?;

        let first = stream.next().await.expect("stream should yield")?;

        mock.assert_async().await;
        assert_eq!(first.content, Some(Content::part("hello")));

        let second = stream
            .next()
            .await
            .expect("stream should yield second message")?;
        assert_eq!(second.finish_reason, Some(FinishReason::Stop));

        Ok(())
    }

    /// Tests the Codex direct streaming path (`chat_codex_stream`) which
    /// bypasses the Content-Type validation enforced by reqwest-eventsource.
    /// The mock server returns SSE data with `Content-Type:
    /// application/octet-stream` (not `text/event-stream`), verifying the
    /// bypass works correctly.
    #[tokio::test]
    async fn test_codex_provider_streams_without_text_event_stream_content_type()
    -> anyhow::Result<()> {
        let mut fixture = MockServer::new().await;

        let events = vec![
            "event: response.output_text.delta".to_string(),
            format!(
                "data: {}",
                serde_json::json!({
                    "type": "response.output_text.delta",
                    "sequence_number": 1,
                    "item_id": "item_1",
                    "output_index": 0,
                    "content_index": 0,
                    "delta": "hello from codex"
                })
            ),
            "event: response.completed".to_string(),
            format!(
                "data: {}",
                serde_json::json!({
                    "type": "response.completed",
                    "sequence_number": 2,
                    "response": openai_response_fixture()
                })
            ),
            "event: done".to_string(),
            "data: [DONE]".to_string(),
        ];

        let mock = fixture
            .mock_codex_responses_stream("/backend-api/codex/responses", events, 200)
            .await;

        let codex_url = format!("{}/backend-api/codex/responses", fixture.url());
        let provider = Provider {
            id: ProviderId::CODEX,
            provider_type: forge_domain::ProviderType::Llm,
            response: Some(ProviderResponse::OpenAI),
            url: Url::parse(&codex_url).unwrap(),
            credential: make_credential(ProviderId::CODEX, "test-codex-token"),
            custom_headers: None,
            auth_methods: vec![forge_domain::AuthMethod::ApiKey],
            url_params: vec![],
            models: None,
        };

        let infra = Arc::new(MockHttpClient { client: reqwest::Client::new(), config_websocket: Arc::new(std::sync::Mutex::new(None)), config_beta_features: Arc::new(std::sync::Mutex::new(None)), config_turn_metadata: Arc::new(std::sync::Mutex::new(None)), config_attestation_token: Arc::new(std::sync::Mutex::new(None)) });
        let provider_impl = OpenAIResponsesProvider::new(provider, infra);
        let context = ChatContext::default()
            .add_message(ContextMessage::user("Hi", None))
            .stream(true);

        let mut stream = provider_impl
            .chat(&ModelId::from("gpt-5.1-codex-mini"), context)
            .await?;

        let first = stream.next().await.expect("stream should yield")?;
        mock.assert_async().await;
        assert_eq!(first.content, Some(Content::part("hello from codex")));

        let second = stream
            .next()
            .await
            .expect("stream should yield second message")?;
        assert_eq!(second.finish_reason, Some(FinishReason::Stop));

        Ok(())
    }

    /// When the chatgpt.com Codex backend returns a 429 with a structured
    /// `usage_limit_reached` envelope, the provider must surface it as
    /// `Error::UsageLimitReached` (not the generic `InvalidStatusCode`)
    /// so the retry layer keeps it OUT of the retryable bucket. Mirrors
    /// upstream `openai/codex` `UsageErrorResponse` handling.
    #[tokio::test]
    async fn test_codex_provider_surfaces_usage_limit_reached_for_structured_429()
    -> anyhow::Result<()> {
        use forge_app::dto::openai::{Error as OpenAIError, UsageLimitErrorType};

        let mut fixture = MockServer::new().await;

        let envelope_body = serde_json::json!({
            "error": {
                "type": "usage_limit_reached",
                "plan_type": "pro",
                "resets_at": "2026-05-21T00:00:00Z"
            }
        })
        .to_string();

        let _mock = fixture
            .mock_post_error("/backend-api/codex/responses", &envelope_body, 429)
            .await;

        let codex_url = format!("{}/backend-api/codex/responses", fixture.url());
        let provider = Provider {
            id: ProviderId::CODEX,
            provider_type: forge_domain::ProviderType::Llm,
            response: Some(ProviderResponse::OpenAI),
            url: Url::parse(&codex_url).unwrap(),
            credential: make_credential(ProviderId::CODEX, "test-codex-token"),
            custom_headers: None,
            auth_methods: vec![forge_domain::AuthMethod::ApiKey],
            url_params: vec![],
            models: None,
        };

        let infra = Arc::new(MockHttpClient { client: reqwest::Client::new(), config_websocket: Arc::new(std::sync::Mutex::new(None)), config_beta_features: Arc::new(std::sync::Mutex::new(None)), config_turn_metadata: Arc::new(std::sync::Mutex::new(None)), config_attestation_token: Arc::new(std::sync::Mutex::new(None)) });
        let provider_impl = OpenAIResponsesProvider::new(provider, infra);
        let context = ChatContext::default()
            .add_message(ContextMessage::user("Hi", None))
            .stream(true);

        let actual = provider_impl
            .chat(&ModelId::from("gpt-5.1-codex-mini"), context)
            .await
            .err()
            .expect("429 envelope should produce an error");

        let detail = actual
            .chain()
            .find_map(|cause| cause.downcast_ref::<OpenAIError>())
            .and_then(|err| match err {
                OpenAIError::UsageLimitReached(detail) => Some(detail),
                _ => None,
            })
            .expect("error chain should carry UsageLimitReached");

        assert_eq!(detail.error_type, UsageLimitErrorType::UsageLimitReached);
        assert_eq!(detail.plan_type.as_deref(), Some("pro"));
        assert_eq!(detail.resets_at.as_deref(), Some("2026-05-21T00:00:00Z"));

        Ok(())
    }

    /// A 429 with an unstructured body must still fall through to the
    /// generic `InvalidStatusCode` path so the retry layer sees the 429
    /// and applies the standard backoff. Regression guard for
    /// over-eager envelope parsing.
    #[tokio::test]
    async fn test_codex_provider_falls_back_to_generic_429_when_envelope_missing()
    -> anyhow::Result<()> {
        use forge_app::dto::openai::Error as OpenAIError;

        let mut fixture = MockServer::new().await;
        let _mock = fixture
            .mock_post_error("/backend-api/codex/responses", "rate limited", 429)
            .await;

        let codex_url = format!("{}/backend-api/codex/responses", fixture.url());
        let provider = Provider {
            id: ProviderId::CODEX,
            provider_type: forge_domain::ProviderType::Llm,
            response: Some(ProviderResponse::OpenAI),
            url: Url::parse(&codex_url).unwrap(),
            credential: make_credential(ProviderId::CODEX, "test-codex-token"),
            custom_headers: None,
            auth_methods: vec![forge_domain::AuthMethod::ApiKey],
            url_params: vec![],
            models: None,
        };

        let infra = Arc::new(MockHttpClient { client: reqwest::Client::new(), config_websocket: Arc::new(std::sync::Mutex::new(None)), config_beta_features: Arc::new(std::sync::Mutex::new(None)), config_turn_metadata: Arc::new(std::sync::Mutex::new(None)), config_attestation_token: Arc::new(std::sync::Mutex::new(None)) });
        let provider_impl = OpenAIResponsesProvider::new(provider, infra);
        let context = ChatContext::default()
            .add_message(ContextMessage::user("Hi", None))
            .stream(true);

        let actual = provider_impl
            .chat(&ModelId::from("gpt-5.1-codex-mini"), context)
            .await
            .err()
            .expect("429 should produce an error");

        let is_invalid_status = actual.chain().any(|cause| {
            cause
                .downcast_ref::<OpenAIError>()
                .is_some_and(|err| matches!(err, OpenAIError::InvalidStatusCode(429)))
        });
        assert!(
            is_invalid_status,
            "expected InvalidStatusCode(429) fallback, got error chain: {actual:?}"
        );

        Ok(())
    }

    /// Tests that the Codex stream silently skips keepalive events that
    /// cannot be deserialized as `ResponseStreamEvent`.
    #[tokio::test]
    async fn test_codex_provider_skips_keepalive_events() -> anyhow::Result<()> {
        let mut fixture = MockServer::new().await;

        let events = vec![
            "event: response.output_text.delta".to_string(),
            format!(
                "data: {}",
                serde_json::json!({
                    "type": "response.output_text.delta",
                    "sequence_number": 1,
                    "item_id": "item_1",
                    "output_index": 0,
                    "content_index": 0,
                    "delta": "hello"
                })
            ),
            // Keepalive event that should be silently skipped
            "event: keepalive".to_string(),
            format!(
                "data: {}",
                serde_json::json!({
                    "type": "keepalive",
                    "sequence_number": 2
                })
            ),
            "event: response.completed".to_string(),
            format!(
                "data: {}",
                serde_json::json!({
                    "type": "response.completed",
                    "sequence_number": 3,
                    "response": openai_response_fixture()
                })
            ),
            "event: done".to_string(),
            "data: [DONE]".to_string(),
        ];

        let mock = fixture
            .mock_codex_responses_stream("/backend-api/codex/responses", events, 200)
            .await;

        let codex_url = format!("{}/backend-api/codex/responses", fixture.url());
        let provider = Provider {
            id: ProviderId::CODEX,
            provider_type: forge_domain::ProviderType::Llm,
            response: Some(ProviderResponse::OpenAI),
            url: Url::parse(&codex_url).unwrap(),
            credential: make_credential(ProviderId::CODEX, "test-codex-token"),
            custom_headers: None,
            auth_methods: vec![forge_domain::AuthMethod::ApiKey],
            url_params: vec![],
            models: None,
        };

        let infra = Arc::new(MockHttpClient { client: reqwest::Client::new(), config_websocket: Arc::new(std::sync::Mutex::new(None)), config_beta_features: Arc::new(std::sync::Mutex::new(None)), config_turn_metadata: Arc::new(std::sync::Mutex::new(None)), config_attestation_token: Arc::new(std::sync::Mutex::new(None)) });
        let provider_impl = OpenAIResponsesProvider::new(provider, infra);
        let context = ChatContext::default()
            .add_message(ContextMessage::user("Hi", None))
            .stream(true);

        let mut stream = provider_impl
            .chat(&ModelId::from("gpt-5.1-codex-mini"), context)
            .await?;

        // First message should be the text delta (keepalive was skipped)
        let first = stream.next().await.expect("stream should yield")?;
        mock.assert_async().await;
        assert_eq!(first.content, Some(Content::part("hello")));

        // Second message should be the completion event
        let second = stream
            .next()
            .await
            .expect("stream should yield second message")?;
        assert_eq!(second.finish_reason, Some(FinishReason::Stop));

        Ok(())
    }

    /// Tests that the Codex stream correctly returns an error for non-success
    /// HTTP status codes.
    #[tokio::test]
    async fn test_codex_provider_stream_returns_error_on_non_success() -> anyhow::Result<()> {
        let mut fixture = MockServer::new().await;

        let _mock = fixture
            .mock_codex_responses_stream("/backend-api/codex/responses", vec![], 400)
            .await;

        let codex_url = format!("{}/backend-api/codex/responses", fixture.url());
        let provider = Provider {
            id: ProviderId::CODEX,
            provider_type: forge_domain::ProviderType::Llm,
            response: Some(ProviderResponse::OpenAI),
            url: Url::parse(&codex_url).unwrap(),
            credential: make_credential(ProviderId::CODEX, "test-codex-token"),
            custom_headers: None,
            auth_methods: vec![forge_domain::AuthMethod::ApiKey],
            url_params: vec![],
            models: None,
        };

        let infra = Arc::new(MockHttpClient { client: reqwest::Client::new(), config_websocket: Arc::new(std::sync::Mutex::new(None)), config_beta_features: Arc::new(std::sync::Mutex::new(None)), config_turn_metadata: Arc::new(std::sync::Mutex::new(None)), config_attestation_token: Arc::new(std::sync::Mutex::new(None)) });
        let provider_impl = OpenAIResponsesProvider::new(provider, infra);
        let context = ChatContext::default()
            .add_message(ContextMessage::user("Hi", None))
            .stream(true);

        let actual = provider_impl
            .chat(&ModelId::from("gpt-5.1-codex"), context)
            .await;

        assert!(actual.is_err());

        Ok(())
    }

    /// Tests that when the SSE endpoint returns a non-2xx status the stream
    /// error includes both the response body and the URL.
    #[tokio::test]
    async fn test_stream_error_on_non_success_includes_body_and_url() -> anyhow::Result<()> {
        let mut fixture = MockServer::new().await;
        let error_body = r#"{"error":{"message":"The requested model is not supported.","code":"model_not_supported"}}"#;
        let _mock = fixture
            .mock_post_error("/v1/responses", error_body, 400)
            .await;

        let provider = openai_responses(
            "test-api-key",
            &format!("{}/v1/chat/completions", fixture.url()),
        );
        let infra = Arc::new(MockHttpClient { client: reqwest::Client::new(), config_websocket: Arc::new(std::sync::Mutex::new(None)), config_beta_features: Arc::new(std::sync::Mutex::new(None)), config_turn_metadata: Arc::new(std::sync::Mutex::new(None)), config_attestation_token: Arc::new(std::sync::Mutex::new(None)) });
        let provider_impl = OpenAIResponsesProvider::new(provider, infra);
        let context = ChatContext::default()
            .add_message(ContextMessage::user("Hi", None))
            .stream(true);

        let mut stream = provider_impl
            .chat(&ModelId::from("gpt-4o"), context)
            .await?;

        let actual = stream.next().await.expect("stream should yield one item");
        assert!(actual.is_err());
        let err_str = format!("{:#}", actual.unwrap_err());
        assert!(
            err_str.contains("400 Bad Request Reason:"),
            "missing reason: {err_str}"
        );
        assert!(
            err_str.contains("model_not_supported"),
            "missing body: {err_str}"
        );
        assert!(err_str.contains("/v1/responses"), "missing url: {err_str}");
        Ok(())
    }

    /// Tests that when the SSE endpoint returns 200 with a non-SSE content type
    /// the stream error includes the response body and the URL.
    #[tokio::test]
    async fn test_stream_error_on_wrong_content_type_includes_body_and_url() -> anyhow::Result<()> {
        let mut fixture = MockServer::new().await;
        let error_body = r#"{"error":{"message":"internal server error"}}"#;
        let _mock = fixture
            .mock_post_wrong_content_type("/v1/responses", error_body)
            .await;

        let provider = openai_responses(
            "test-api-key",
            &format!("{}/v1/chat/completions", fixture.url()),
        );
        let infra = Arc::new(MockHttpClient { client: reqwest::Client::new(), config_websocket: Arc::new(std::sync::Mutex::new(None)), config_beta_features: Arc::new(std::sync::Mutex::new(None)), config_turn_metadata: Arc::new(std::sync::Mutex::new(None)), config_attestation_token: Arc::new(std::sync::Mutex::new(None)) });
        let provider_impl = OpenAIResponsesProvider::new(provider, infra);
        let context = ChatContext::default()
            .add_message(ContextMessage::user("Hi", None))
            .stream(true);

        let mut stream = provider_impl
            .chat(&ModelId::from("gpt-4o"), context)
            .await?;

        let actual = stream.next().await.expect("stream should yield one item");
        assert!(actual.is_err());
        let err_str = format!("{:#}", actual.unwrap_err());
        assert!(
            err_str.contains("200 OK Reason:"),
            "missing reason: {err_str}"
        );
        assert!(
            err_str.contains("internal server error"),
            "missing body: {err_str}"
        );
        assert!(err_str.contains("/v1/responses"), "missing url: {err_str}");
        Ok(())
    }

    /// Helper that builds a Provider with an OAuth credential whose
    /// `token_url` points at the supplied mockito server, so the 401 retry
    /// path can be exercised without hitting a real OAuth endpoint.
    #[cfg(test)]
    fn make_codex_oauth_provider(
        codex_url: &str,
        token_url_str: &str,
        access_token: &str,
        refresh_token: Option<&str>,
    ) -> Provider<Url> {
        Provider {
            id: ProviderId::CODEX,
            provider_type: forge_domain::ProviderType::Llm,
            response: Some(ProviderResponse::OpenAI),
            url: Url::parse(codex_url).unwrap(),
            credential: Some(forge_domain::AuthCredential {
                id: ProviderId::CODEX,
                auth_details: forge_domain::AuthDetails::OAuth {
                    tokens: forge_domain::OAuthTokens::new(
                        access_token,
                        refresh_token,
                        chrono::Utc::now() + chrono::Duration::hours(1),
                    ),
                    config: forge_domain::OAuthConfig {
                        auth_url: Url::parse("https://auth.openai.com/oauth/auth").unwrap(),
                        token_url: Url::parse(token_url_str).unwrap(),
                        client_id: forge_domain::ClientId::from("test-codex-client".to_string()),
                        scopes: vec!["openid".to_string()],
                        redirect_uri: None,
                        use_pkce: false,
                        token_refresh_url: None,
                        custom_headers: None,
                        extra_auth_params: None,
                    },
                },
                url_params: HashMap::new(),
            }),
            custom_headers: None,
            auth_methods: vec![forge_domain::AuthMethod::CodexDevice(
                forge_domain::OAuthConfig {
                    auth_url: Url::parse("https://auth.openai.com/oauth/auth").unwrap(),
                    token_url: Url::parse(token_url_str).unwrap(),
                    client_id: forge_domain::ClientId::from("test-codex-client".to_string()),
                    scopes: vec!["openid".to_string()],
                    redirect_uri: None,
                    use_pkce: false,
                    token_refresh_url: None,
                    custom_headers: None,
                    extra_auth_params: None,
                },
            )],
            url_params: vec![],
            models: None,
        }
    }

    /// Mirrors upstream `openai/codex` `UnauthorizedRecovery`: when the
    /// chatgpt.com Codex backend returns 401, the provider must refresh its
    /// OAuth access token via the credential's `token_url` and retry the
    /// original request once with the new bearer header. End-to-end
    /// behavioural test using mockito.
    #[tokio::test]
    async fn test_codex_provider_refreshes_oauth_token_on_401_and_retries() -> anyhow::Result<()> {
        let mut fixture = MockServer::new().await;

        let mock_401 = fixture
            .server()
            .mock("POST", "/backend-api/codex/responses")
            .match_header("authorization", "Bearer old-access-token")
            .with_status(401)
            .with_body("{}")
            .expect(1)
            .create_async()
            .await;

        let token_response = serde_json::json!({
            "access_token": "fresh-access-token",
            "token_type": "Bearer",
            "expires_in": 3600
        })
        .to_string();
        let mock_token = fixture
            .server()
            .mock("POST", "/oauth/token")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(token_response)
            .expect(1)
            .create_async()
            .await;

        let success_events = [
            "event: response.output_text.delta".to_string(),
            format!(
                "data: {}",
                serde_json::json!({
                    "type": "response.output_text.delta",
                    "sequence_number": 1,
                    "item_id": "item_1",
                    "output_index": 0,
                    "content_index": 0,
                    "delta": "ok after refresh"
                })
            ),
            "event: response.completed".to_string(),
            format!(
                "data: {}",
                serde_json::json!({
                    "type": "response.completed",
                    "sequence_number": 2,
                    "response": openai_response_fixture()
                })
            ),
            "event: done".to_string(),
            "data: [DONE]".to_string(),
        ];
        let mock_200 = fixture
            .server()
            .mock("POST", "/backend-api/codex/responses")
            .match_header("authorization", "Bearer fresh-access-token")
            .with_status(200)
            .with_header("content-type", "application/octet-stream")
            .with_body(success_events.join("\n\n"))
            .expect(1)
            .create_async()
            .await;

        let codex_url = format!("{}/backend-api/codex/responses", fixture.url());
        let token_url = format!("{}/oauth/token", fixture.url());
        let provider = make_codex_oauth_provider(
            &codex_url,
            &token_url,
            "old-access-token",
            Some("test-refresh-token"),
        );

        let infra = Arc::new(MockHttpClient { client: reqwest::Client::new(), config_websocket: Arc::new(std::sync::Mutex::new(None)), config_beta_features: Arc::new(std::sync::Mutex::new(None)), config_turn_metadata: Arc::new(std::sync::Mutex::new(None)), config_attestation_token: Arc::new(std::sync::Mutex::new(None)) });
        let provider_impl = OpenAIResponsesProvider::new(provider, infra);
        let context = ChatContext::default()
            .add_message(ContextMessage::user("Hi", None))
            .stream(true);

        let mut stream = provider_impl
            .chat(&ModelId::from("gpt-5.1-codex-mini"), context)
            .await?;

        let first = stream.next().await.expect("stream should yield")?;
        assert_eq!(first.content, Some(Content::part("ok after refresh")));

        mock_401.assert_async().await;
        mock_token.assert_async().await;
        mock_200.assert_async().await;

        Ok(())
    }

    /// When 401 arrives but the credential has no refresh token, we cannot
    /// recover; the provider must surface the 401 as
    /// `Error::InvalidStatusCode(401)` like before so the caller sees the
    /// unauthorised state instead of a confusing "refresh failed" error.
    #[tokio::test]
    async fn test_codex_provider_surfaces_401_when_no_refresh_token_available()
    -> anyhow::Result<()> {
        let mut fixture = MockServer::new().await;
        let mock_401 = fixture
            .server()
            .mock("POST", "/backend-api/codex/responses")
            .with_status(401)
            .with_body("{\"error\":\"unauthorized\"}")
            .expect(1)
            .create_async()
            .await;

        let codex_url = format!("{}/backend-api/codex/responses", fixture.url());
        let token_url = format!("{}/oauth/token", fixture.url());
        let provider = make_codex_oauth_provider(
            &codex_url,
            &token_url,
            "no-refresh-access-token",
            None,
        );

        let infra = Arc::new(MockHttpClient { client: reqwest::Client::new(), config_websocket: Arc::new(std::sync::Mutex::new(None)), config_beta_features: Arc::new(std::sync::Mutex::new(None)), config_turn_metadata: Arc::new(std::sync::Mutex::new(None)), config_attestation_token: Arc::new(std::sync::Mutex::new(None)) });
        let provider_impl = OpenAIResponsesProvider::new(provider, infra);
        let context = ChatContext::default()
            .add_message(ContextMessage::user("Hi", None))
            .stream(true);

        let actual = provider_impl
            .chat(&ModelId::from("gpt-5.1-codex-mini"), context)
            .await
            .err()
            .expect("401 without refresh token should produce an error");

        let is_invalid_status = actual.chain().any(|cause| {
            cause
                .downcast_ref::<forge_app::dto::openai::Error>()
                .is_some_and(|err| {
                    matches!(
                        err,
                        forge_app::dto::openai::Error::InvalidStatusCode(401)
                    )
                })
        });
        assert!(is_invalid_status, "expected InvalidStatusCode(401) fallback, got: {actual:?}");

        mock_401.assert_async().await;

        Ok(())
    }

    /// Helper for `prefer_websockets` gate tests: builds a Codex provider
    /// with a hardcoded model catalog containing one entry whose
    /// `prefer_websockets` flag is set as supplied.
    #[cfg(test)]
    fn fixture_codex_provider_with_model_pref(
        model_id: &str,
        prefer_websockets: Option<bool>,
    ) -> Provider<Url> {
        let model = forge_domain::Model {
            id: ModelId::new(model_id),
            name: None,
            description: None,
            context_length: None,
            tools_supported: None,
            supports_parallel_tool_calls: None,
            supports_reasoning: None,
            input_modalities: vec![forge_domain::InputModality::Text],
            support_verbosity: None,
            default_verbosity: None,
            default_reasoning_level: None,
            prefer_websockets,
        };
        Provider {
            id: ProviderId::CODEX,
            provider_type: forge_domain::ProviderType::Llm,
            response: Some(ProviderResponse::OpenAI),
            url: Url::parse("https://chatgpt.com/backend-api/codex/responses").unwrap(),
            credential: make_credential(ProviderId::CODEX, "test-token"),
            custom_headers: None,
            auth_methods: vec![forge_domain::AuthMethod::ApiKey],
            url_params: vec![],
            models: Some(forge_domain::ModelSource::Hardcoded(vec![model])),
        }
    }

    /// Per-model `prefer_websockets: Some(true)` enables WebSockets even
    /// when the global config flag is off — mirrors upstream codex.
    #[test]
    fn test_should_use_websocket_respects_model_prefer_true_over_config_off() {
        let provider = fixture_codex_provider_with_model_pref("gpt-5.4", Some(true));
        let infra = Arc::new(MockHttpClient { client: reqwest::Client::new(), config_websocket: Arc::new(std::sync::Mutex::new(None)), config_beta_features: Arc::new(std::sync::Mutex::new(None)), config_turn_metadata: Arc::new(std::sync::Mutex::new(None)), config_attestation_token: Arc::new(std::sync::Mutex::new(None)) });
        infra.set_config_websocket(false);
        let provider_impl = OpenAIResponsesProvider::new(provider, infra);

        let actual = provider_impl
            .should_use_websocket(&ModelId::new("gpt-5.4"))
            .expect("config readable");

        assert!(actual);
    }

    /// Per-model `prefer_websockets: Some(false)` forces HTTP/SSE even
    /// when the global config flag is on — used for short-turn models
    /// like `codex-auto-review`.
    #[test]
    fn test_should_use_websocket_respects_model_prefer_false_over_config_on() {
        let provider =
            fixture_codex_provider_with_model_pref("codex-auto-review", Some(false));
        let infra = Arc::new(MockHttpClient { client: reqwest::Client::new(), config_websocket: Arc::new(std::sync::Mutex::new(None)), config_beta_features: Arc::new(std::sync::Mutex::new(None)), config_turn_metadata: Arc::new(std::sync::Mutex::new(None)), config_attestation_token: Arc::new(std::sync::Mutex::new(None)) });
        infra.set_config_websocket(true);
        let provider_impl = OpenAIResponsesProvider::new(provider, infra);

        let actual = provider_impl
            .should_use_websocket(&ModelId::new("codex-auto-review"))
            .expect("config readable");

        assert!(!actual);
    }

    /// `prefer_websockets: None` defers to the global config flag, which
    /// is the existing behaviour for any model that hasn't opted in
    /// either way.
    #[test]
    fn test_should_use_websocket_falls_back_to_config_when_model_pref_unset() {
        let provider = fixture_codex_provider_with_model_pref("gpt-5.5", None);
        let infra = Arc::new(MockHttpClient { client: reqwest::Client::new(), config_websocket: Arc::new(std::sync::Mutex::new(None)), config_beta_features: Arc::new(std::sync::Mutex::new(None)), config_turn_metadata: Arc::new(std::sync::Mutex::new(None)), config_attestation_token: Arc::new(std::sync::Mutex::new(None)) });
        infra.set_config_websocket(true);
        let provider_impl = OpenAIResponsesProvider::new(provider, infra);

        let actual = provider_impl
            .should_use_websocket(&ModelId::new("gpt-5.5"))
            .expect("config readable");

        assert!(actual);
    }

    /// When the model isn't in the catalog, fall back to the config flag —
    /// preserves prior behaviour for ad-hoc models.
    #[test]
    fn test_should_use_websocket_falls_back_to_config_when_model_not_in_catalog() {
        let provider =
            fixture_codex_provider_with_model_pref("gpt-5.5", Some(false));
        let infra = Arc::new(MockHttpClient { client: reqwest::Client::new(), config_websocket: Arc::new(std::sync::Mutex::new(None)), config_beta_features: Arc::new(std::sync::Mutex::new(None)), config_turn_metadata: Arc::new(std::sync::Mutex::new(None)), config_attestation_token: Arc::new(std::sync::Mutex::new(None)) });
        infra.set_config_websocket(true);
        let provider_impl = OpenAIResponsesProvider::new(provider, infra);

        let actual = provider_impl
            .should_use_websocket(&ModelId::new("totally-unknown-model"))
            .expect("config readable");

        assert!(actual);
    }
}
