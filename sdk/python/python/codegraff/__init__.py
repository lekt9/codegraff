"""Python SDK for the codegraff agent."""

from __future__ import annotations

import json
import os
from dataclasses import dataclass, field
from typing import Any, Iterator, Optional

from codegraff._native import GraffApi, ChatStreamHandle, version as _native_version
from codegraff._validation import validate

__all__ = ["Graff", "GraffSession", "Sandbox", "version"]


def version() -> str:
    return _native_version()


@dataclass
class AgentEvent:
    type: str
    data: dict[str, Any] = field(default_factory=dict)

    def __repr__(self) -> str:
        return f"AgentEvent({self.type!r}, {self.data})"


def _parse_event(raw: str) -> AgentEvent:
    d = json.loads(raw)
    t = d.pop("type", "unknown")
    return AgentEvent(type=t, data=d)


class Graff:
    """Long-lived codegraff instance. Mirrors the TS SDK's Graff class."""

    def __init__(
        self,
        *,
        cwd: Optional[str] = None,
        provider: Optional[str] = None,
        api_key: Optional[str] = None,
        model: Optional[str] = None,
        max_tokens: Optional[int] = None,
    ):
        validate("init", {"cwd": cwd, "provider": provider, "api_key": api_key, "model": model, "max_tokens": max_tokens})
        if api_key and not provider:
            raise ValueError("provider is required when api_key is supplied")

        if provider:
            os.environ["FORGE_SESSION__PROVIDER_ID"] = provider
        if model:
            os.environ["FORGE_SESSION__MODEL_ID"] = model
        if max_tokens is not None:
            os.environ["FORGE_MAX_TOKENS"] = str(max_tokens)

        self._api = GraffApi.init(cwd or os.getcwd())

        if api_key and provider:
            # extra_params is a required positional in the native binding
            # (Option without a #[pyo3(signature)] default), so pass None.
            self._api.upsert_credential(provider, api_key, None)

    def chat(
        self,
        prompt: str,
        *,
        conversation_id: Optional[str] = None,
        model: Optional[str] = None,
        agent: Optional[str] = None,
        system_prompt: Optional[str] = None,
        custom_rules: Optional[str] = None,
        temperature: Optional[float] = None,
        json_schema: Optional[Any] = None,
    ) -> Iterator[AgentEvent]:
        """Run a chat turn. Yields AgentEvent objects.

        agent: select a built-in or custom (tool-scoped) agent for this run.
        system_prompt / custom_rules / temperature: per-call overrides.
        json_schema: a JSON Schema (dict or JSON string) for structured output —
            the model reply is constrained to it where the provider supports it.
        """
        validate("chat", {"prompt": prompt, "conversation_id": conversation_id, "model": model})
        _schema = json.dumps(json_schema) if isinstance(json_schema, dict) else json_schema
        handle = self._api.chat(
            prompt, conversation_id, model, agent, system_prompt, custom_rules, temperature, _schema
        )
        yield AgentEvent(type="ConversationStarted", data={"conversationId": handle.conversation_id})
        while True:
            raw = handle.next_event()
            if raw is None:
                break
            yield _parse_event(raw)

    def session(
        self,
        *,
        conversation_id: Optional[str] = None,
        model: Optional[str] = None,
        agent: Optional[str] = None,
        system_prompt: Optional[str] = None,
        custom_rules: Optional[str] = None,
        temperature: Optional[float] = None,
        json_schema: Optional[Any] = None,
    ) -> "GraffSession":
        return GraffSession(
            self,
            conversation_id=conversation_id,
            model=model,
            agent=agent,
            system_prompt=system_prompt,
            custom_rules=custom_rules,
            temperature=temperature,
            json_schema=json_schema,
        )

    # -- Conversation management --

    def list_conversations(self, limit: Optional[int] = None) -> list[dict]:
        return json.loads(self._api.list_conversations(limit))

    def get_conversation(self, id: str) -> Optional[dict]:
        raw = self._api.get_conversation(id)
        return json.loads(raw) if raw else None

    def last_conversation(self) -> Optional[dict]:
        raw = self._api.last_conversation()
        return json.loads(raw) if raw else None

    def delete_conversation(self, id: str) -> None:
        self._api.delete_conversation(id)

    def compact_conversation(self, id: str) -> dict:
        return json.loads(self._api.compact_conversation(id))

    # -- Agents --

    def get_agent_infos(self) -> list[dict]:
        return json.loads(self._api.get_agent_infos())

    def set_active_agent(self, agent_id: str) -> None:
        """Select the agent for subsequent chats — a built-in ('forge'/'muse'/
        'sage') or a custom, tool-scoped agent defined in
        `.forge/agents/<id>.md` (its `tools:` allowlist constrains the run)."""
        self._api.set_active_agent(agent_id)

    def get_active_agent(self) -> Optional[str]:
        return self._api.get_active_agent()

    # -- Auth --

    def upsert_credential(
        self,
        provider_id: str,
        api_key: str,
        extra_params: Optional[list[list[str]]] = None,
    ) -> None:
        self._api.upsert_credential(provider_id, api_key, extra_params)

    def remove_credential(self, provider_id: str) -> None:
        self._api.remove_credential(provider_id)

    # -- Sandboxes (gateway HTTP) --

    def create_sandbox(self, **kwargs) -> "Sandbox":
        return Sandbox.create(self, **kwargs)

    def get_sandbox(self, id: str) -> "Sandbox":
        return Sandbox.get(self, id)

    def list_sandboxes(self) -> list[dict]:
        return Sandbox.list(self)

    def version(self) -> str:
        return self._api.version()


class GraffSession:
    """Multi-turn session that preserves conversation_id across sends."""

    def __init__(
        self,
        graff: Graff,
        *,
        conversation_id: Optional[str] = None,
        model: Optional[str] = None,
        agent: Optional[str] = None,
        system_prompt: Optional[str] = None,
        custom_rules: Optional[str] = None,
        temperature: Optional[float] = None,
        json_schema: Optional[Any] = None,
    ):
        self._graff = graff
        self._conversation_id = conversation_id
        self._model = model
        self._agent = agent
        self._system_prompt = system_prompt
        self._custom_rules = custom_rules
        self._temperature = temperature
        self._json_schema = json_schema

    @property
    def conversation_id(self) -> Optional[str]:
        return self._conversation_id

    def send(self, prompt: str) -> Iterator[AgentEvent]:
        for event in self._graff.chat(
            prompt,
            conversation_id=self._conversation_id,
            model=self._model,
            agent=self._agent,
            system_prompt=self._system_prompt,
            custom_rules=self._custom_rules,
            temperature=self._temperature,
            json_schema=self._json_schema,
        ):
            if event.type == "ConversationStarted" and not self._conversation_id:
                self._conversation_id = event.data.get("conversationId")
            yield event


# -- Sandbox (thin HTTP client hitting the gateway) --

import urllib.request
import urllib.error

_GATEWAY_URL = os.environ.get("CODEGRAFF_GATEWAY_URL", "https://gateway.codegraff.com")


def _gateway_fetch(api_key: str, method: str, path: str, body: Optional[dict] = None) -> Any:
    url = f"{_GATEWAY_URL}{path}"
    data = json.dumps(body).encode() if body is not None else None
    req = urllib.request.Request(
        url,
        data=data,
        method=method,
        headers={
            "Authorization": f"Bearer {api_key}",
            "Content-Type": "application/json",
            "User-Agent": "codegraff-python-sdk/0.1.0",
        },
    )
    try:
        with urllib.request.urlopen(req) as resp:
            ct = resp.headers.get("Content-Type", "")
            raw = resp.read()
            if "application/json" in ct:
                return json.loads(raw)
            return raw.decode()
    except urllib.error.HTTPError as e:
        body_text = e.read().decode()[:300] if e.fp else ""
        raise RuntimeError(f"Gateway {method} {path} failed ({e.code}): {body_text}") from e


def _resolve_api_key() -> str:
    for var in ("CODEGRAFF_API_KEY", "CG_API_KEY"):
        val = os.environ.get(var, "")
        if val:
            return val
    return ""


class Sandbox:
    """Cloud sandbox managed through the codegraff gateway."""

    def __init__(self, graff: Graff, id: str):
        self._graff = graff
        self._api_key = _resolve_api_key()
        self.id = id

    @staticmethod
    def create(
        graff: Graff,
        *,
        language: str = "javascript",
        auto_stop_minutes: int = 30,
        labels: Optional[dict[str, str]] = None,
    ) -> "Sandbox":
        api_key = _resolve_api_key()
        data = _gateway_fetch(api_key, "POST", "/v1/sandboxes", {
            "language": language,
            "autoStopMinutes": auto_stop_minutes,
            "labels": labels or {},
        })
        return Sandbox(graff, data["id"])

    @staticmethod
    def get(graff: Graff, id: str) -> "Sandbox":
        api_key = _resolve_api_key()
        _gateway_fetch(api_key, "GET", f"/v1/sandboxes/{id}")
        return Sandbox(graff, id)

    @staticmethod
    def list(graff: Graff) -> list[dict]:
        api_key = _resolve_api_key()
        return _gateway_fetch(api_key, "GET", "/v1/sandboxes")

    def info(self) -> dict:
        return _gateway_fetch(self._api_key, "GET", f"/v1/sandboxes/{self.id}")

    def exec(self, command: str, *, cwd: Optional[str] = None, env: Optional[dict] = None, timeout_seconds: int = 300) -> dict:
        return _gateway_fetch(self._api_key, "POST", f"/v1/sandboxes/{self.id}/exec", {
            "command": command, "cwd": cwd, "env": env, "timeoutSeconds": timeout_seconds,
        })

    def upload(self, content: bytes | str, dest_path: str) -> None:
        import base64
        b = content if isinstance(content, bytes) else content.encode()
        _gateway_fetch(self._api_key, "POST", f"/v1/sandboxes/{self.id}/upload", {
            "path": dest_path, "contentBase64": base64.b64encode(b).decode(),
        })

    def download(self, path: str) -> bytes:
        import base64
        data = _gateway_fetch(self._api_key, "POST", f"/v1/sandboxes/{self.id}/download", {"path": path})
        return base64.b64decode(data["contentBase64"])

    def stop(self) -> dict:
        return _gateway_fetch(self._api_key, "POST", f"/v1/sandboxes/{self.id}/stop")

    def start(self) -> dict:
        return _gateway_fetch(self._api_key, "POST", f"/v1/sandboxes/{self.id}/start")

    def destroy(self) -> None:
        _gateway_fetch(self._api_key, "DELETE", f"/v1/sandboxes/{self.id}")
