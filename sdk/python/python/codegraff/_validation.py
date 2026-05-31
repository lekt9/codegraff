"""dhi-backed input validation for the codegraff Python SDK.

Mirrors the TS SDK's ``validation.js``. dhi (https://github.com/justrach/dhi) is
a Pydantic-compatible validator. Validation is **advisory**: if dhi can't be
imported, we fall back to a minimal check so validation never becomes a *new*
hard failure. We only read the pass/fail result — the original option values
reach the native layer unchanged (no coercion, no mutation).

Known limitation: on builds where dhi uses its pure-Python implementation (e.g.
Python 3.14, where no native wheel exists yet), dhi only loosely type-checks
*optional* str fields — it accepts int/bool/list where Pydantic would reject —
and accepts a fractional float for an int field. Tracked upstream; the checks
below still catch the high-value cases (missing/!str ``prompt``, bad types on
required fields).
"""
# IMPORTANT: do NOT add `from __future__ import annotations` to this module.
# It stringizes the annotations in the models below, and dhi's pure-Python
# BaseModel then silently SKIPS validation (verified: missing/invalid fields
# stop being rejected, with no error). Keep these annotations as real objects.
import warnings
from typing import Optional

_models = None
_warned = False


def _build():
    from dhi import BaseModel  # lazy: SDK still imports if dhi is absent

    class InitOptions(BaseModel):
        cwd: Optional[str] = None
        provider: Optional[str] = None
        api_key: Optional[str] = None
        model: Optional[str] = None
        max_tokens: Optional[int] = None

    class ChatOptions(BaseModel):
        prompt: str
        conversation_id: Optional[str] = None
        model: Optional[str] = None

    return {"init": InitOptions, "chat": ChatOptions}


def _get():
    global _models
    if _models is None:
        _models = _build()
    return _models


def _fallback(kind: str, opts: dict) -> None:
    if kind == "chat" and not isinstance(opts.get("prompt"), str):
        raise TypeError("codegraff chat: `prompt` must be a string")
    if kind == "init":
        ak = opts.get("api_key")
        if ak is not None and not isinstance(ak, str):
            raise TypeError("codegraff init: `api_key` must be a string")


def validate(kind: str, opts: dict) -> None:
    """Validate public options for `kind` in ('init', 'chat').

    Raises ValueError on invalid input; returns None on success. Never mutates
    `opts`.
    """
    global _warned
    try:
        models = _get()
    except Exception as e:  # dhi missing / failed to import
        if not _warned:
            _warned = True
            warnings.warn(f"codegraff: dhi validation unavailable ({e}); using basic checks")
        return _fallback(kind, opts)
    model = models.get(kind)
    if model is None:
        return
    try:
        model(**opts)
    except Exception as e:
        raise ValueError(f"codegraff {kind}: invalid options — {e}") from None
