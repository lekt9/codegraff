// Public surface for @codegraff/sdk.
//
// `index.js` and the platform .node addon are produced by napi-rs at build
// time and expose the raw building blocks (GraffApi, ChatStreamHandle,
// version(), newConversationId()). This module wraps them in three ergonomic
// shapes:
//
//   - runAgent(opts)         => AsyncIterable<AgentEvent>   (one-shot)
//   - new GraffSession(opts) => session.send() returns AsyncIterable
//                               (multi-turn, persists conversationId)
//   - Graff.init(cwd)        => long-lived instance with the conversation
//                               management surface (list / get / delete /
//                               rename / compact / agents / trajectory).

// Fail fast with a clear message on runtimes that cannot load native addons
// (Next.js / Vercel Edge, Cloudflare Workers, Deno Deploy). They run V8
// isolates without N-API, so the native require below would throw an opaque
// error. Pin the Node.js runtime instead — in Next.js add `export const
// runtime = "nodejs"` to the route/page that imports the SDK (and keep it out
// of Edge middleware).
if (
  (typeof process !== "undefined" && process.env && process.env.NEXT_RUNTIME === "edge") ||
  typeof globalThis.EdgeRuntime !== "undefined"
) {
  throw new Error(
    "@codegraff/sdk requires the Node.js runtime: it loads a native N-API addon " +
      "that the Edge runtime cannot run. Set `export const runtime = \"nodejs\"` in the " +
      "Next.js route/page that imports it (Edge middleware is not supported).",
  );
}
const native = require("./index.js");
const fs = require("node:fs");
const path = require("node:path");

const { GraffApi, ChatStreamHandle, version, newConversationId } = native;

/** Path to a bundled codedb binary the postinstall script downloaded (or
 *  undefined if not present — e.g. when --ignore-scripts was used or no
 *  codedb release exists for this triple). */
function bundledCodedbPath() {
  const candidate = path.join(__dirname, "bin", process.platform === "win32" ? "codedb.exe" : "codedb");
  try {
    fs.accessSync(candidate, fs.constants.X_OK);
    return candidate;
  } catch {
    return undefined;
  }
}

/** If codedb is bundled, make sure it's registered as a User-scope MCP server
 *  so the forge agent picks it up natively. Idempotent: writes the entry only
 *  if missing or pointing at a different path. Non-fatal on failure (we still
 *  want Graff.init to succeed even if MCP config write barfs). */
async function autoRegisterCodedb(api) {
  if (process.env.CODEGRAFF_SKIP_AUTO_MCP === "1") return;
  const codedb = bundledCodedbPath();
  if (!codedb) return;
  try {
    const currentJson = await api.readMcpConfig("User");
    const current = JSON.parse(currentJson) || {};
    const servers = current.mcpServers || {};
    const existing = servers.codedb;
    const matches = existing && existing.command === codedb && Array.isArray(existing.args)
      && existing.args.length === 1 && existing.args[0] === "mcp";
    if (matches) return;
    const next = {
      ...current,
      mcpServers: { ...servers, codedb: { command: codedb, args: ["mcp"] } },
    };
    await api.writeMcpConfig("User", JSON.stringify(next));
  } catch (e) {
    // Don't block init on registration trouble.
    if (process.env.CODEGRAFF_DEBUG === "1") {
      console.warn("[codegraff] autoRegisterCodedb failed:", e?.message ?? e);
    }
  }
}

/** Pull events off a ChatStreamHandle and yield decoded objects. Calls
 *  cancel() on `return()` (e.g. when the caller breaks out of `for await`)
 *  so the underlying tokio task is aborted. */
async function* iterateHandle(handle) {
  try {
    while (true) {
      const raw = await handle.next();
      if (raw == null) return;
      yield JSON.parse(raw);
    }
  } finally {
    await handle.cancel();
  }
}

/** Run a single chat turn against the codegraff agent. Spins up a fresh
 *  GraffApi rooted at `opts.cwd` per call. To preserve state across calls,
 *  reuse a Graff or GraffSession instance instead. */
async function* runAgent(opts) {
  if (!opts || typeof opts.prompt !== "string") {
    throw new TypeError("runAgent: { prompt: string } is required");
  }
  const api = await GraffApi.init(opts.cwd ?? process.cwd());
  const handle = await api.chat({
    prompt: opts.prompt,
    conversationId: opts.conversationId,
    model: opts.model,
    systemPromptOverride: opts.systemPrompt,
    customRulesOverride: opts.customRules,
    temperature: opts.temperature,
  });
  yield { type: "ConversationStarted", conversationId: handle.conversationId };
  yield* iterateHandle(handle);
}

/** Multi-turn session. Reuses one GraffApi instance and the same
 *  conversationId across `.send()` calls so the agent retains memory. */
class GraffSession {
  constructor(opts = {}) {
    this._opts = opts;
    this._cwd = opts.cwd ?? process.cwd();
    this._conversationId = opts.conversationId;
    // Internal: when the session is created via `Graff.session()`, the
    // existing GraffApi is passed in to avoid double-initialising the
    // workspace. Treat as private; not part of the public TS type.
    this._apiPromise = opts._api ? Promise.resolve(opts._api) : null;
  }

  get conversationId() {
    return this._conversationId;
  }

  _api() {
    if (!this._apiPromise) {
      this._apiPromise = GraffApi.init(this._cwd);
    }
    return this._apiPromise;
  }

  async *send(prompt) {
    if (typeof prompt !== "string") {
      throw new TypeError("GraffSession.send: prompt must be a string");
    }
    const api = await this._api();
    const handle = await api.chat({
      prompt,
      conversationId: this._conversationId,
      model: this._opts.model,
      systemPromptOverride: this._opts.systemPrompt,
      customRulesOverride: this._opts.customRules,
      temperature: this._opts.temperature,
    });
    if (!this._conversationId) {
      this._conversationId = handle.conversationId;
    }
    yield* iterateHandle(handle);
  }

  async close() {
    this._apiPromise = null;
  }
}

/** Long-lived Graff instance. Wraps a single GraffApi and exposes the
 *  conversation / agent management surface with parsed return values. */
class Graff {
  constructor(api) {
    this._api = api;
  }

  /** Initialise a long-lived Graff. Accepts either a string `cwd` (legacy)
   *  or an options object:
   *
   *    Graff.init({
   *      cwd:       "/path/to/workspace",   // default: process.cwd()
   *      provider:  "openai",                // optional — sets session provider
   *      apiKey:    process.env.OPENAI_API_KEY,  // optional — calls upsertCredential
   *      model:     "gpt-4o-mini",           // optional — sets session model
   *      maxTokens: 8000,                     // optional — overrides 20480 default
   *    })
   *
   *  When `apiKey` is supplied without `provider`, init throws — there's no way
   *  to know which provider to bind the key to. When neither is supplied, the
   *  SDK falls back to whatever `~/.forge/forge.toml` provides (or the bundled
   *  defaults), so existing call sites keep working.
   *
   *  Each option that's set translates to the equivalent FORGE_* env var BEFORE
   *  the Rust init reads config, so they win over file-level config without
   *  needing a Rust patch. */
  static async init(arg) {
    const opts = typeof arg === "string" ? { cwd: arg } : (arg || {});
    if (opts.apiKey && !opts.provider) {
      throw new TypeError("Graff.init: `provider` is required when `apiKey` is supplied");
    }
    // Translate options → env-var overrides. These are consumed by ForgeConfig
    // when GraffApi.init runs below. Setting them on process.env is safe: they
    // describe this Graff's session config, and any later Graff.init in the
    // same process can override them again.
    if (opts.provider) process.env.FORGE_SESSION__PROVIDER_ID = opts.provider;
    if (opts.model) process.env.FORGE_SESSION__MODEL_ID = opts.model;
    if (opts.maxTokens != null) process.env.FORGE_MAX_TOKENS = String(opts.maxTokens);
    const cwd = opts.cwd ?? process.cwd();
    const graff = new Graff(await GraffApi.init(cwd));
    if (opts.apiKey) {
      await graff.upsertCredential(opts.provider, opts.apiKey, opts.extraParams);
    }
    // Auto-register bundled codedb as an MCP server so the agent has its
    // symbol-aware tools available natively (1:1 with what the Rust CLI
    // gets when `forge mcp add codedb -- codedb mcp` is run by hand).
    await autoRegisterCodedb(graff._api);
    return graff;
  }

  /** Run a chat turn. Mirrors `runAgent` but reuses this Graff's GraffApi. */
  async *chat(opts) {
    if (!opts || typeof opts.prompt !== "string") {
      throw new TypeError("Graff.chat: { prompt: string } is required");
    }
    const handle = await this._api.chat({
      prompt: opts.prompt,
      conversationId: opts.conversationId,
      model: opts.model,
      systemPromptOverride: opts.systemPrompt,
      customRulesOverride: opts.customRules,
      temperature: opts.temperature,
    });
    yield { type: "ConversationStarted", conversationId: handle.conversationId };
    yield* iterateHandle(handle);
  }

  /** Build a multi-turn session that shares this Graff's underlying GraffApi. */
  session(opts = {}) {
    return new GraffSession({ ...opts, _api: this._api });
  }

  // ── MCP server config ───────────────────────────────────────────────────

  /** Read merged MCP server config from disk. Returns a `{name: serverConfig}`
   *  object. `scope` is "User", "Local", or undefined for merged-both. Same
   *  shape forge's CLI reads. */
  async readMcpConfig(scope) {
    const raw = await this._api.readMcpConfig(scope ?? null);
    return JSON.parse(raw);
  }

  /** Write MCP server config to disk at `scope` ("User" or "Local"). `config`
   *  is a `{name: {command, args?, env?} | {url, headers?}}` map. Persists
   *  through the same code path as `forge mcp add/set` so CLI + SDK share
   *  one configuration file. */
  async writeMcpConfig(scope, config) {
    await this._api.writeMcpConfig(scope, JSON.stringify(config ?? {}));
  }

  // ── Auth (BYOK) ──────────────────────────────────────────────────────────

  /** Upsert an API key credential for a provider. After this returns, any
   *  subsequent `chat()` whose model belongs to this provider authenticates
   *  with the supplied key. `extraParams` is an optional list of [name,
   *  value] pairs for providers that need URL parameters alongside the
   *  key (e.g. Vertex AI's project + location). */
  upsertCredential(providerId, apiKey, extraParams) {
    return this._api.upsertCredential(providerId, apiKey, extraParams);
  }

  /** Remove a provider's credential. Mirrors `graff provider logout`. */
  removeCredential(providerId) {
    return this._api.removeCredential(providerId);
  }

  // ── Conversation management ─────────────────────────────────────────────

  async listConversations(limit) {
    return JSON.parse(await this._api.listConversations(limit));
  }

  async getConversation(id) {
    const j = await this._api.getConversation(id);
    return j == null ? null : JSON.parse(j);
  }

  async lastConversation() {
    const j = await this._api.lastConversation();
    return j == null ? null : JSON.parse(j);
  }

  deleteConversation(id) {
    return this._api.deleteConversation(id);
  }

  renameConversation(id, title) {
    return this._api.renameConversation(id, title);
  }

  async compactConversation(id) {
    return JSON.parse(await this._api.compactConversation(id));
  }

  // ── Agents ──────────────────────────────────────────────────────────────

  getActiveAgent() {
    return this._api.getActiveAgent();
  }

  setActiveAgent(agentId) {
    return this._api.setActiveAgent(agentId);
  }

  async getAgentInfos() {
    return JSON.parse(await this._api.getAgentInfos());
  }

  // ── Trajectory ──────────────────────────────────────────────────────────

  async listTrajectory(conversationId) {
    return JSON.parse(await this._api.listTrajectory(conversationId));
  }

  version() {
    return this._api.version();
  }

  // ── Sandboxes ──────────────────────────────────────────────────────────

  async createSandbox(opts = {}) {
    return Sandbox.create(this, opts);
  }

  async getSandbox(id) {
    return Sandbox.get(this, id);
  }

  async listSandboxes() {
    return Sandbox.list(this);
  }
}

// ── Sandbox ────────────────────────────────────────────────────────────────

const GATEWAY_URL = process.env.CODEGRAFF_GATEWAY_URL || "https://gateway.codegraff.com";

async function gatewayFetch(apiKey, method, path, body) {
  const res = await fetch(`${GATEWAY_URL}${path}`, {
    method,
    headers: {
      "Authorization": `Bearer ${apiKey}`,
      "Content-Type": "application/json",
    },
    body: body != null ? JSON.stringify(body) : undefined,
  });
  if (!res.ok) {
    const text = await res.text().catch(() => "");
    throw new Error(`Gateway ${method} ${path} failed (${res.status}): ${text}`);
  }
  const ct = res.headers.get("content-type") || "";
  if (ct.includes("application/json")) return res.json();
  return res.text();
}

class Sandbox {
  constructor(graff, id) {
    this._graff = graff;
    this._apiKey = process.env.CODEGRAFF_API_KEY || process.env.CG_API_KEY || "";
    this.id = id;
  }

  static async create(graff, opts = {}) {
    const apiKey = process.env.CODEGRAFF_API_KEY || process.env.CG_API_KEY || "";
    const data = await gatewayFetch(apiKey, "POST", "/v1/sandboxes", {
      language: opts.language || "javascript",
      autoStopMinutes: opts.autoStopMinutes ?? 30,
      labels: opts.labels,
    });
    return new Sandbox(graff, data.id);
  }

  static async get(graff, id) {
    const apiKey = process.env.CODEGRAFF_API_KEY || process.env.CG_API_KEY || "";
    await gatewayFetch(apiKey, "GET", `/v1/sandboxes/${encodeURIComponent(id)}`);
    return new Sandbox(graff, id);
  }

  static async list(graff) {
    const apiKey = process.env.CODEGRAFF_API_KEY || process.env.CG_API_KEY || "";
    return gatewayFetch(apiKey, "GET", "/v1/sandboxes");
  }

  async info() {
    return gatewayFetch(this._apiKey, "GET", `/v1/sandboxes/${encodeURIComponent(this.id)}`);
  }

  async exec(command, opts = {}) {
    return gatewayFetch(this._apiKey, "POST", `/v1/sandboxes/${encodeURIComponent(this.id)}/exec`, {
      command,
      cwd: opts.cwd,
      env: opts.env,
      timeoutSeconds: opts.timeoutSeconds,
    });
  }

  async upload(content, destPath) {
    const b64 = Buffer.isBuffer(content) ? content.toString("base64") : Buffer.from(content).toString("base64");
    await gatewayFetch(this._apiKey, "POST", `/v1/sandboxes/${encodeURIComponent(this.id)}/upload`, {
      path: destPath,
      contentBase64: b64,
    });
  }

  async download(filePath) {
    const data = await gatewayFetch(this._apiKey, "POST", `/v1/sandboxes/${encodeURIComponent(this.id)}/download`, {
      path: filePath,
    });
    return Buffer.from(data.contentBase64, "base64");
  }

  async stop() {
    await gatewayFetch(this._apiKey, "POST", `/v1/sandboxes/${encodeURIComponent(this.id)}/stop`);
  }

  async start() {
    await gatewayFetch(this._apiKey, "POST", `/v1/sandboxes/${encodeURIComponent(this.id)}/start`);
  }

  async destroy() {
    await gatewayFetch(this._apiKey, "DELETE", `/v1/sandboxes/${encodeURIComponent(this.id)}`);
  }
}


module.exports = {
  // High-level
  Graff,
  GraffSession,
  Sandbox,
  runAgent,
  // Helpers
  newConversationId,
  version,
  // Low-level passthroughs (rarely needed)
  GraffApi,
  ChatStreamHandle,
};
