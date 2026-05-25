# codegraff provider — TODO

Adding `codegraff` as a first-class provider tier. Routes through a Cloudflare Worker that
speaks the **OpenAI Responses API** on both sides, aliases model names, meters tokens, and
preserves prompt caching. Frontend already exists — only the backend Worker + wiring is new.

---

## 0. Decisions to confirm before coding

- [ ] Router lib on Worker: **Hono** (recommended) vs raw `fetch` handler
- [ ] Database: **Cloudflare D1** vs external Postgres (Neon/Turso) via HTTP
- [ ] Repo layout: standalone `codegraff-gateway` repo vs sibling folder `services/codegraff-gateway/` in this monorepo
- [ ] Domain plan: `gateway.codegraff.dev` for Worker, frontend keeps its existing host
- [ ] First upstream: **deepseek-v4-pro → deepseek/deepseek-chat** (or whichever DeepSeek model is the real target)

---

## 1. Gateway Worker — scaffold

- [ ] `wrangler init codegraff-gateway` (TypeScript, Workers, no Pages)
- [ ] Add Hono + Zod; set up `src/index.ts` with routes:
  - [ ] `POST /v1/responses` — main inference path (OpenAI Responses shape)
  - [ ] `GET  /v1/models` — list aliased models (`deepseek-v4-pro`, …)
  - [ ] `GET  /v1/health`
- [ ] `wrangler.toml`: bindings for D1 (`DB`), KV (`CACHE`), Queue (`USAGE_Q`), secrets (`DEEPSEEK_API_KEY`, …)
- [ ] Local dev: `wrangler dev --remote` working end-to-end against staging D1

## 2. Auth + key management

- [ ] D1 schema: `users`, `api_keys (cg_sk_…, hash, user_id, tier, created_at, last_used_at, revoked_at)`, `usage_events`, `model_aliases`
- [ ] Middleware: parse `Authorization: Bearer cg_sk_…`, hash, lookup, attach `{ userId, tier, limits }` to context
- [ ] Rate limit per key (Durable Object or KV counter — start with KV + sliding window)
- [ ] 401/403 paths return OpenAI-shaped error envelopes (so the Rust client treats them identically to other providers)

## 3. Model aliasing

- [ ] `src/alias.ts` — pure function `resolve(modelName) -> { upstreamProvider, upstreamModel, capabilities }`
- [ ] First entries (hardcoded, move to D1 later):
  - [ ] `deepseek-v4-pro` → `{ upstream: "deepseek", model: "deepseek-chat", supports_tools: true, supports_streaming: true }`
- [ ] `/v1/models` returns only the codegraff-branded names; never leak upstream model IDs

## 4. Upstream adapters (Responses-API in, native out, Responses-API back)

- [ ] `src/upstream/deepseek.ts`
  - [ ] Translate Responses request → DeepSeek chat-completions (messages, tools, tool_choice, stream)
  - [ ] Map DeepSeek response → Responses-API `output[]`, `usage`, `finish_reason`
  - [ ] Pass through `prompt_cache_key` (if DeepSeek supports it, otherwise no-op)
- [ ] Streaming via `TransformStream`:
  - [ ] Tee chunks for token metering (no buffering — count as bytes flow)
  - [ ] Emit Responses-API event shapes: `response.created`, `response.output_text.delta`, `response.function_call_arguments.delta`, `response.completed`
- [ ] Error mapping: upstream 429/5xx → Responses-API error envelope; preserve retry-after

## 5. Token metering

- [ ] On `response.completed`: enqueue `{ key_id, model, input_tokens, output_tokens, cached_tokens, ts }` to Cloudflare Queue
- [ ] Consumer Worker: batch-insert into D1 `usage_events` and Workers Analytics Engine (for fast dashboards)
- [ ] Edge cases: stream aborted mid-flight → still emit a `usage_events` row with `aborted=true` and best-effort token count

## 6. Prompt-cache passthrough

- [ ] Forward `prompt_cache_key` (Codex/Responses) to upstream when supported
- [ ] For upstreams without native caching: KV-backed exact-match dedupe on `(key_id, hash(system+tools))` returning a `cached_tokens` count — only enable behind a flag, low priority

## 7. Wire to existing Rust client

- [ ] Add entry to `crates/forge_repo/src/provider/provider.json`:
  ```json
  {
    "id": "codegraff",
    "api_key_vars": "CODEGRAFF_API_KEY",
    "url_param_vars": [],
    "response_type": "OpenAIResponses",
    "url": "https://gateway.codegraff.dev/v1/responses",
    "models": "https://gateway.codegraff.dev/v1/models",
    "auth_methods": ["api_key"]
  }
  ```
- [ ] Verify `openai_responses::OpenAIResponsesProvider` works as-is against the Worker (it should — same wire format)
- [ ] Add the codegraff model(s) to whatever model-catalog feeds the UI
- [ ] Smoke test: `forge` CLI → codegraff provider → DeepSeek upstream, streaming + tool call

## 8. Wire to existing frontend

- [ ] Frontend already exists — only need to:
  - [ ] Bind the same D1 database to the frontend Worker so dashboard reads `api_keys` / `usage_events` directly (no extra API)
  - [ ] OR expose `GET /v1/admin/keys`, `GET /v1/admin/usage` on the gateway behind an admin auth scheme, and have frontend call those
  - [ ] Decide which (D1-direct is faster, gateway-API is cleaner) — see decision in §0
- [ ] Add "Issue key" + "Revoke key" actions from the dashboard
- [ ] Usage chart: query Analytics Engine from frontend Worker

## 9. Observability + hardening

- [ ] Structured logs (request_id, key_id, model, upstream, latency, status) → Logpush
- [ ] Tail sampling for prod
- [ ] Budget alerts per key (soft + hard cap)
- [ ] CORS policy (gateway is server-to-server only by default; restrict origins if browsers ever call it)
- [ ] Secrets in `wrangler secret`, never in `wrangler.toml`

## 10. Launch checklist

- [ ] Load test: 100 concurrent streaming sessions through Worker → DeepSeek
- [ ] Verify cold-start <50ms (keep bundle <1MB)
- [ ] Status page / health check wired to uptime monitor
- [ ] Public docs page: model name (`deepseek-v4-pro`), base URL, example curl, example with the Rust client
