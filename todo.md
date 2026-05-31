# codegraff — TODO / Status

Two workstreams below:

1. **0.2.14 SDK line** — the active stream; recent work (telemetry, mouldable SDK,
   MCP visibility, RLVR, dhi validation, turboAPI example) landed here.
2. **Provider gateway** — the longer-running Cloudflare-Worker plan. The Worker
   itself lives in a separate repo; only the bits visible in this monorepo are
   tracked for status here.

_Last updated: 2026-05-31._

---

# 1. 0.2.14 SDK line  (branch: `release/0.2.14`)

The 0.2.14 release line: telemetry → mouldable SDK / Next.js → MCP tool-call
visibility → example apps → RLVR labels → dhi validation in the TS SDK.

## ✅ Done

### Release plumbing
- [x] **PR #147 merged** into `release/0.2.14` (merge commit `57d6c42d9`). Branch is
      now **36 commits ahead of `main`, 0 behind**. Bundles: mouldable prompts +
      Next.js packaging, MCP tool-call visibility, trajectory/OTLP telemetry, the
      Next.js example app, `@codegraff/sdk` 0.2.3 bump, RLVR outcome+reward labels
      and their tests.
- [x] **Publish workflows exist, tag-gated:**
  - `.github/workflows/sdk-typescript-publish.yml` — npm, trigger `sdk/typescript-v*`.
    `NPM_TOKEN` secret + `npm-publish` environment are both configured → fully wired.
  - `.github/workflows/sdk-python-publish.yml` — PyPI, trigger `sdk/python-v*`
    (workflow written but **not yet usable** — see Pending).

### Python SDK + turboAPI example  _(new this session)_
- [x] `sdk/python/example/` — the codegraff agent served over **turboAPI** (mirror
      of the Next.js example), with request bodies validated by `dhi.BaseModel`.
  - `app.py` — `GET /` · `POST /chat` · `POST /chat/stream` (SSE) · `GET /conversations`.
  - `README.md` — run steps, curl examples, and the honest 3.14t / build-from-source caveats.
  - `requirements.txt` (turboapi + dhi) and `.gitignore`.
  - `app.py` compiles clean (`py_compile`). **Not yet run** in a real Python 3.14t env.

### dhi validation in the TS SDK  _(new this session)_
- [x] `sdk/typescript/validation.js` **(new file)** — dhi-backed schemas for
      chat/runAgent/session/init. SDK is CommonJS, dhi is ESM-only with top-level-await
      WASM init, so it bridges via a **cached dynamic `import("dhi")`**. Advisory: warns
      once + falls back to a basic check if dhi can't load. Never mutates `opts`.
- [x] `sdk/typescript/lib.js` — the four hand-rolled `typeof prompt` checks replaced
      with `await validate(...)` in `runAgent`, `Graff.init`, `Graff.chat`,
      `GraffSession.send`. Behaviour preserved (empty `init({})` still falls back to
      `forge.toml`; private `_api` key ignored via non-strict object).
- [x] `sdk/typescript/package.json` — added `dhi@^1.2.1` to `dependencies`, added
      `validation.js` to `files`, added `"test": "node --test"`. `package-lock.json` updated.
- [x] `sdk/typescript/test/validation.test.mjs` **(new)** — 8 tests, **8/8 pass** (`npm test`).
- [x] `sdk/typescript/example/next.config.js` — `serverExternalPackages` now includes `"dhi"`.
- [x] **Benchmark** (zod 4.4.3 vs dhi 1.2.1, Node 24): object-valid **12×**,
      object-invalid **38×**, email+uuid-invalid **65×**. Claims hold up; speed is
      irrelevant to the SDK's LLM-bound hot path but real for throughput validation.

### Fixes found this session
- [x] **root `.gitignore`** — added `!sdk/typescript/validation.js` and
      `!sdk/typescript/example/next.config.js`. The blanket `*.js` rule was silently
      excluding both from git/npm; `next.config.js` had in fact **never been committed**
      by the original example PR.
- [x] **dhi cross-language feature request filed:** https://github.com/justrach/dhi/issues/55
      (Standard Schema `~standard` + JSON-Schema-import for define-once schemas).

## ⏳ Pending / not done
- [ ] **Commit** the current working-tree changes to `release/0.2.14` (dhi integration,
      gitignore fix, Python example — all currently uncommitted).
- [ ] **`release/0.2.14` → `main`** — clean fast-forward (36 ahead, 0 behind) when ready.
- [ ] **Publish `@codegraff/sdk` to npm** — tag **`sdk/typescript-v0.2.3`** (NOT
      `v0.2.14`; the `verify-tag` job rejects any tag whose version ≠ package.json = 0.2.3).
      Latest published is `sdk/typescript-v0.2.2`.
- [ ] **Python SDK publish is NOT wired** — no `PYPI_API_TOKEN` secret, no `pypi-publish`
      environment; `sdk/python/pyproject.toml` is still `0.1.0` and has never been published.
- [ ] **Verify** the turboAPI example end-to-end in a real Python 3.14t (free-threaded) env,
      building `codegraff` from source (published wheels are cp313; no abi3 / free-thread opt-in yet).
- [ ] _(optional)_ Adopt dhi across the rest of the TS SDK / consume dhi's `~standard`
      once it ships (tracked in dhi#55).

## 📁 File map — current work
| Path | What |
|---|---|
| `sdk/python/example/app.py` | turboAPI server exposing the agent (chat, SSE stream, conversations) |
| `sdk/python/example/README.md` | run steps, curl, 3.14t / source-build caveats |
| `sdk/python/example/requirements.txt` | `turboapi` + `dhi` |
| `sdk/python/example/.gitignore` | venv/pycache/build ignores |
| `sdk/typescript/validation.js` | **new** — dhi-backed input validation (CJS→ESM dynamic import) |
| `sdk/typescript/lib.js` | wired `validate()` into the 4 entry points |
| `sdk/typescript/package.json` | `dhi` dep + `files` + `test` script |
| `sdk/typescript/test/validation.test.mjs` | **new** — 8 validation tests (all green) |
| `sdk/typescript/example/next.config.js` | externalizes `@codegraff/sdk` + `dhi` |
| `.gitignore` (repo root) | `!`-negations so the two `.js` files above are tracked |
| `sdk/python/python/codegraff/__init__.py` | the Python SDK surface (reference, unchanged) |

---

# 2. codegraff provider gateway — TODO

Adding `codegraff` as a first-class provider tier. Routes through a Cloudflare Worker
that speaks an OpenAI-compatible API, aliases model names, meters tokens, and preserves
prompt caching.

> **Status note (2026-05-31):** the provider is **wired into the Rust client**
> (`crates/forge_repo/src/provider/provider.json:3656`) — but it diverged from the
> original plan below: `response_type` is **`"OpenAI"`** (chat-completions), not
> `OpenAIResponses`; the host is **`gateway.codegraff.com`**, not `.dev`; and auth grew a
> **`codegraff_device`** method beyond plain api-key. The **Worker implementation itself
> is not in this monorepo** (no `wrangler.toml` / `codegraff-gateway/` here), so §1–6 and
> §8–10 are tracked in the gateway repo and their status is **unknown from here**.

## 0. Decisions
- [x] First upstream / model name: **`deepseek-v4-pro`** (the SDKs' default model).
- [x] Domain: **`gateway.codegraff.com`** (resolved as `.com`, not the `.dev` first proposed).
- [x] Repo layout: gateway lives in a **separate repo** (not this monorepo).
- [ ] Router lib on Worker: **Hono** vs raw `fetch` handler _(decide in gateway repo)_
- [ ] Database: **Cloudflare D1** vs external Postgres _(decide in gateway repo)_

## 1. Gateway Worker — scaffold  _(gateway repo — status unknown here)_
- [ ] `wrangler init codegraff-gateway` (TypeScript, Workers)
- [ ] Routes: `POST /v1/chat/completions` (live per provider.json), `GET /v1/models`, `GET /v1/health`
- [ ] `wrangler.toml`: D1 (`DB`), KV (`CACHE`), Queue (`USAGE_Q`), secrets
- [ ] Local dev end-to-end against staging D1

## 2. Auth + key management  _(gateway repo — status unknown here)_
- [ ] D1 schema: `users`, `api_keys`, `usage_events`, `model_aliases`
- [ ] Middleware: parse `Authorization: Bearer cg_sk_…`, hash, lookup, attach tier/limits
- [ ] Rate limit per key (KV sliding window to start)
- [ ] 401/403 return OpenAI-shaped error envelopes
- [~] Device auth flow exists in provider.json (`codegraff_device`) — confirm coverage

## 3. Model aliasing  _(gateway repo — status unknown here)_
- [ ] `resolve(modelName) -> { upstreamProvider, upstreamModel, capabilities }`
- [x] `deepseek-v4-pro` is the live branded model name
- [ ] `/v1/models` returns only codegraff-branded names

## 4. Upstream adapters  _(gateway repo — status unknown here)_
- [ ] DeepSeek adapter: Responses/Chat request → DeepSeek chat-completions and back
- [ ] Streaming via `TransformStream` with token metering
- [ ] Error mapping (429/5xx → OpenAI error envelope, preserve retry-after)

## 5. Token metering  _(gateway repo — status unknown here)_
- [ ] Enqueue usage on completion → Cloudflare Queue
- [ ] Consumer batch-inserts into D1 `usage_events` + Analytics Engine
- [ ] Aborted-stream edge case still records best-effort usage

## 6. Prompt-cache passthrough  _(gateway repo — status unknown here)_
- [ ] Forward `prompt_cache_key` to upstream when supported
- [ ] KV exact-match dedupe fallback (behind a flag, low priority)

## 7. Wire to existing Rust client  _(this monorepo)_
- [x] **`crates/forge_repo/src/provider/provider.json` has the `codegraff` entry**
      (`id`, `CODEGRAFF_API_KEY`, `gateway.codegraff.com` url + models, `codegraff_device` auth).
      NOTE: `response_type` shipped as `"OpenAI"`, not the planned `"OpenAIResponses"`.
- [ ] Confirm the OpenAI provider path works end-to-end against the Worker (streaming + tool call)
- [ ] Ensure the codegraff model(s) feed the UI model catalog
- [ ] Smoke test: `forge` CLI → codegraff provider → DeepSeek upstream

## 8–10. Frontend / observability / launch  _(gateway repo — status unknown here)_
- [ ] Dashboard reads `api_keys` / `usage_events`; issue/revoke key actions; usage charts
- [ ] Structured logs → Logpush, tail sampling, budget alerts, CORS, secrets via `wrangler secret`
- [ ] Load test (100 concurrent streams), cold-start <50ms, status page, public docs page
