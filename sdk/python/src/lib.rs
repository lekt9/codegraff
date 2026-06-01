use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};

use forge_api::{API, ChatRequest, ForgeAPI};
use forge_config::ForgeConfig;
use forge_domain::{
    AgentId, ApiKey, ApiKeyResponse, AuthContext, AuthContextRequest, AuthContextResponse,
    AuthMethod, ChatResponse, Conversation, ConversationId, Event, ModelId,
    ProviderId, ResponseFormat, URLParam, URLParamValue,
};
use forge_stream::MpscStream;
use futures::StreamExt;
use pyo3::exceptions::PyRuntimeError;
use pyo3::prelude::*;
use tokio::sync::Mutex as AsyncMutex;

mod wire;
use wire::WireEvent;

static CRYPTO_INIT: OnceLock<()> = OnceLock::new();

fn ensure_crypto() {
    CRYPTO_INIT.get_or_init(|| {
        let _ = rustls::crypto::ring::default_provider().install_default();
    });
}

fn py_err(msg: impl Into<String>) -> PyErr {
    PyRuntimeError::new_err(msg.into())
}

fn map_err<E: std::fmt::Debug>(e: E) -> PyErr {
    py_err(format!("{e:?}"))
}

fn to_json<T: serde::Serialize>(v: &T) -> PyResult<String> {
    serde_json::to_string(v).map_err(|e| py_err(format!("serialize: {e}")))
}

fn parse_conv_id(s: &str) -> PyResult<ConversationId> {
    use std::str::FromStr;
    ConversationId::from_str(s).map_err(|e| py_err(format!("invalid conversation id `{s}`: {e:?}")))
}

fn runtime() -> &'static tokio::runtime::Runtime {
    static RT: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    RT.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .expect("failed to create tokio runtime")
    })
}

#[pyclass]
struct GraffApi {
    inner: Arc<dyn API>,
}

#[pymethods]
impl GraffApi {
    #[staticmethod]
    fn init(cwd: String) -> PyResult<GraffApi> {
        ensure_crypto();
        let cwd = PathBuf::from(cwd);
        let config = ForgeConfig::read().map_err(map_err)?;
        let api: Arc<dyn API> = Arc::new(ForgeAPI::init(cwd, config));
        Ok(GraffApi { inner: api })
    }

    fn upsert_credential(
        &self,
        py: Python<'_>,
        provider_id: String,
        api_key: String,
        extra_params: Option<Vec<Vec<String>>>,
    ) -> PyResult<()> {
        let inner = self.inner.clone();
        py.detach(|| {
            runtime().block_on(async {
                let id: ProviderId = provider_id.into();
                let init = inner
                    .init_provider_auth(id.clone(), AuthMethod::ApiKey)
                    .await
                    .map_err(map_err)?;
                let request = match init {
                    AuthContextRequest::ApiKey(req) => req,
                    _ => return Err(py_err(format!("provider {id} does not use ApiKey auth"))),
                };
                let mut url_params: HashMap<URLParam, URLParamValue> = HashMap::new();
                if let Some(pairs) = extra_params {
                    for pair in pairs {
                        if pair.len() != 2 {
                            return Err(py_err("extra_params entries must be [name, value] pairs"));
                        }
                        url_params.insert(URLParam::from(pair[0].clone()), URLParamValue::from(pair[1].clone()));
                    }
                }
                let response = ApiKeyResponse { api_key: ApiKey::from(api_key), url_params };
                let context = AuthContextResponse::ApiKey(AuthContext { request, response });
                inner
                    .complete_provider_auth(id, context, std::time::Duration::from_secs(30))
                    .await
                    .map_err(map_err)?;
                Ok(())
            })
        })
    }

    fn remove_credential(&self, py: Python<'_>, provider_id: String) -> PyResult<()> {
        let inner = self.inner.clone();
        py.detach(|| {
            runtime().block_on(async {
                let id: ProviderId = provider_id.into();
                inner.remove_provider(&id).await.map_err(map_err)?;
                Ok(())
            })
        })
    }

    #[pyo3(signature = (prompt, conversation_id=None, model=None, agent=None, system_prompt=None, custom_rules=None, temperature=None, json_schema=None))]
    fn chat(
        &self,
        py: Python<'_>,
        prompt: String,
        conversation_id: Option<String>,
        model: Option<String>,
        agent: Option<String>,
        system_prompt: Option<String>,
        custom_rules: Option<String>,
        temperature: Option<f64>,
        json_schema: Option<String>,
    ) -> PyResult<ChatStreamHandle> {
        let inner = self.inner.clone();
        py.detach(|| {
            runtime().block_on(async {
                // Optional per-call agent selection — e.g. a tool-scoped custom
                // agent from `.forge/agents/<id>.md`. Sets the active agent for
                // this and subsequent chats (mirrors set_active_agent).
                if let Some(agent_id) = agent {
                    inner
                        .set_active_agent(AgentId::new(agent_id))
                        .await
                        .map_err(map_err)?;
                }

                let conv_id = match conversation_id {
                    Some(s) => parse_conv_id(&s)?,
                    None => {
                        let conv = Conversation::generate();
                        let id = conv.id;
                        inner.upsert_conversation(conv).await.map_err(map_err)?;
                        id
                    }
                };

                let event = Event::new(prompt);
                let mut chat_req = ChatRequest::new(event, conv_id);
                if let Some(model_str) = model {
                    chat_req.model_override = Some(ModelId::new(model_str));
                }
                if let Some(sp) = system_prompt {
                    chat_req.system_prompt_override = Some(sp);
                }
                if let Some(rules) = custom_rules {
                    chat_req.custom_rules_override = Some(rules);
                }
                if let Some(temp) = temperature {
                    chat_req.temperature_override = Some(temp as f32);
                }
                if let Some(schema_str) = json_schema {
                    let schema: schemars::Schema = serde_json::from_str(&schema_str)
                        .map_err(|e| py_err(format!("invalid json_schema: {e}")))?;
                    chat_req.response_format =
                        Some(ResponseFormat::JsonSchema(Box::new(schema)));
                }

                let stream = inner.chat(chat_req).await.map_err(map_err)?;
                Ok(ChatStreamHandle {
                    inner: Arc::new(AsyncMutex::new(Some(stream))),
                    conversation_id: conv_id.into_string(),
                })
            })
        })
    }

    fn list_conversations(&self, py: Python<'_>, limit: Option<u32>) -> PyResult<String> {
        let inner = self.inner.clone();
        py.detach(|| {
            runtime().block_on(async {
                let convs = inner.get_conversations(limit.map(|n| n as usize)).await.map_err(map_err)?;
                to_json(&convs)
            })
        })
    }

    fn get_conversation(&self, py: Python<'_>, id: String) -> PyResult<Option<String>> {
        let inner = self.inner.clone();
        py.detach(|| {
            runtime().block_on(async {
                let conv_id = parse_conv_id(&id)?;
                let conv = inner.conversation(&conv_id).await.map_err(map_err)?;
                match conv {
                    None => Ok(None),
                    Some(c) => Ok(Some(to_json(&c)?)),
                }
            })
        })
    }

    fn last_conversation(&self, py: Python<'_>) -> PyResult<Option<String>> {
        let inner = self.inner.clone();
        py.detach(|| {
            runtime().block_on(async {
                let conv = inner.last_conversation().await.map_err(map_err)?;
                match conv {
                    None => Ok(None),
                    Some(c) => Ok(Some(to_json(&c)?)),
                }
            })
        })
    }

    fn delete_conversation(&self, py: Python<'_>, id: String) -> PyResult<()> {
        let inner = self.inner.clone();
        py.detach(|| {
            runtime().block_on(async {
                let conv_id = parse_conv_id(&id)?;
                inner.delete_conversation(&conv_id).await.map_err(map_err)
            })
        })
    }

    fn compact_conversation(&self, py: Python<'_>, id: String) -> PyResult<String> {
        let inner = self.inner.clone();
        py.detach(|| {
            runtime().block_on(async {
                let conv_id = parse_conv_id(&id)?;
                let result = inner.compact_conversation(&conv_id).await.map_err(map_err)?;
                to_json(&result)
            })
        })
    }

    fn get_agent_infos(&self, py: Python<'_>) -> PyResult<String> {
        let inner = self.inner.clone();
        py.detach(|| {
            runtime().block_on(async {
                let agents = inner.get_agent_infos().await.map_err(map_err)?;
                to_json(&agents)
            })
        })
    }

    fn set_active_agent(&self, py: Python<'_>, agent_id: String) -> PyResult<()> {
        let inner = self.inner.clone();
        py.detach(|| {
            runtime().block_on(async {
                inner
                    .set_active_agent(AgentId::new(agent_id))
                    .await
                    .map_err(map_err)
            })
        })
    }

    fn get_active_agent(&self, py: Python<'_>) -> PyResult<Option<String>> {
        let inner = self.inner.clone();
        py.detach(|| {
            runtime().block_on(async {
                Ok(inner.get_active_agent().await.map(|a| a.as_str().to_string()))
            })
        })
    }

    fn version(&self) -> String {
        env!("CARGO_PKG_VERSION").to_string()
    }
}

#[pyclass]
struct ChatStreamHandle {
    inner: Arc<AsyncMutex<Option<MpscStream<anyhow::Result<ChatResponse>>>>>,
    #[pyo3(get)]
    conversation_id: String,
}

#[pymethods]
impl ChatStreamHandle {
    fn next_event(&self, py: Python<'_>) -> PyResult<Option<String>> {
        let inner = self.inner.clone();
        py.detach(|| {
            runtime().block_on(async {
                let mut guard = inner.lock().await;
                let stream = match guard.as_mut() {
                    None => return Ok(None),
                    Some(s) => s,
                };
                match stream.next().await {
                    None => { *guard = None; Ok(None) }
                    Some(Err(e)) => Err(py_err(format!("agent error: {e:?}"))),
                    Some(Ok(resp)) => {
                        let wire = WireEvent::from(resp);
                        Ok(Some(to_json(&wire)?))
                    }
                }
            })
        })
    }

    fn cancel(&self, py: Python<'_>) {
        let inner = self.inner.clone();
        py.detach(|| {
            runtime().block_on(async {
                let mut guard = inner.lock().await;
                guard.take();
            })
        });
    }
}

#[pymodule]
fn _native(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_class::<GraffApi>()?;
    m.add_class::<ChatStreamHandle>()?;
    m.add_function(wrap_pyfunction!(version, m)?)?;
    Ok(())
}

#[pyfunction]
fn version() -> String {
    env!("CARGO_PKG_VERSION").to_string()
}
