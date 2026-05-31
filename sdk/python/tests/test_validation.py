"""Tests the dhi-backed validation in isolation (no native addon required).

Loads `_validation.py` directly by path so importing it does not trigger the
package's `from codegraff._native import ...` (which needs the compiled addon).
Run: python sdk/python/tests/test_validation.py
"""
import importlib.util
from pathlib import Path

_VAL = Path(__file__).resolve().parent.parent / "python" / "codegraff" / "_validation.py"
_spec = importlib.util.spec_from_file_location("cg_validation", _VAL)
_mod = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(_mod)
validate = _mod.validate


def _ok(kind, opts):
    validate(kind, opts)  # must not raise


def _err(kind, opts):
    try:
        validate(kind, opts)
    except (ValueError, TypeError):
        return
    raise AssertionError(f"expected rejection for {kind} {opts!r}")


def main():
    # Accepted
    _ok("chat", {"prompt": "hi", "model": "m", "conversation_id": "c"})
    _ok("chat", {"prompt": ""})
    _ok("init", {})
    _ok("init", {"provider": "openai", "api_key": "k", "model": "m", "max_tokens": 8000})

    # Rejected (the high-value cases dhi reliably catches)
    _err("chat", {})                 # missing prompt
    _err("chat", {"prompt": 123})    # prompt not a string
    _err("chat", {"prompt": None})   # prompt None

    print("OK: codegraff python validation tests passed")


if __name__ == "__main__":
    main()
