# CodeGraff TypeScript / Node SDK (`@codegraff/sdk`)

Run the CodeGraff coding agent from any TypeScript or JavaScript app — streaming
responses, multi-turn sessions, BYOK auth, MCP config, and cloud sandboxes,
all behind one `for await` loop.

Unlike most agent SDKs, this one does **not** call out to a remote runtime. The
agent runs **in-process** as a native Node addon (built with
[napi-rs](https://napi.rs)), so first-token latency is measured in
milliseconds, with no subprocess, daemon, or network hop.

- **Package:** [`@codegraff/sdk`](https://www.npmjs.com/package/@codegraff/sdk)
- **Source:** [`sdk/typescript/`](../../sdk/typescript)
- **Node:** >= 18
- **License:** MIT

---

## Install

```bash
npm install @codegraff/sdk
# or: pnpm add @codegraff/sdk   /   yarn add @codegraff/sdk   /   bun add @codegraff/sdk
```

A platform-specific native binary is pulled in automatically as an
`optionalDependency` (`@codegraff/sdk-darwin-arm64`, `…-darwin-x64`,
`…-linux-x64-gnu`, `…-linux-arm64-gnu`, `…-win32-x64-msvc`). A `postinstall`
step also installs the native `codedb` code-intelligence binary.

---

## Quickstart

The fastest path is the top-level `runAgent` — one prompt, one async iterator,
no setup. It reads provider config from the same place the `graff` CLI does
(`~/.forge/forge.toml`).

```ts
import { runAgent } from "@codegraff/sdk";

for await (const ev of runAgent({ prompt: "explain monads in 3 sentences" })) {
  if (ev.type === "TaskMessage" && ev.content.kind === "Markdown") {
    process.stdout.write(ev.content.text);
  }
}
```

---

## Two entry points

| Use | When |
|---|---|
| `runAgent(opts)` | One-shot calls. A `Graff` is created, used once, and torn down. |
| `Graff.init(opts)` | Long-lived apps. Configure BYOK once, then reuse for many chats, conversation management, and sandboxes. |

Both yield the **same** `AsyncGenerator<AgentEvent>` event stream.

---

## BYOK setup (`Graff.init`)

`Graff.init` accepts either a `cwd` string (legacy) or an options object that
also registers a bring-your-own-key credential and pins the session
provider/model in one call. When neither `provider` nor `apiKey` is set, the SDK
falls back to `~/.forge/forge.toml` (or the bundled defaults) — zero migration
if you already use the CLI.

```ts
import { Graff } from "@codegraff/sdk";

const graff = await Graff.init({
  provider: "codegraff",          // snake_case provider id: "openai" | "anthropic" | "open_router" | "xai" | "cerebras" | "github_copilot" | ...
  apiKey: process.env.CODEGRAFF_API_KEY!,
  model: "deepseek-v4-pro",
  maxTokens: 8192,                // override the default 20480 cap (some providers cap lower, e.g. gpt-4o-mini at 16384)
});
```

`GraffInitOptions`:

| Field | Type | Notes |
|---|---|---|
| `cwd` | `string` | Workspace root. Defaults to `process.cwd()`. Determines conversation history + `.forge/` state. |
| `provider` | `string` | Provider id (snake_case). |
| `apiKey` | `string` | Requires `provider`. The SDK calls `upsertCredential` after init. |
| `extraParams` | `Array<[string, string]>` | URL params for providers that need them (e.g. Vertex AI project/location). |
| `model` | `string` | Pin the session model (≡ `FORGE_SESSION__MODEL_ID`). |
| `maxTokens` | `number` | Override the default 20480 max-tokens cap. |

Credentials persist in the same auth store the CLI uses, so the next `chat()`
whose `model` belongs to this provider authenticates without further setup.

---

## Streaming chat

```ts
let conversationId: string | undefined;

for await (const ev of graff.chat({ prompt: "write a haiku about rust" })) {
  switch (ev.type) {
    case "ConversationStarted":
      conversationId = ev.conversationId;
      break;
    case "TaskMessage":
      if (ev.content.kind === "Markdown") process.stdout.write(ev.content.text);
      break;
    case "ToolCallStart":
      console.log(`\n→ ${ev.tool_call.name}`);
      break;
    case "TaskComplete":
      console.log("\n[done]");
      break;
  }
}
```

`ChatOptions`: `{ prompt, conversationId?, model?, systemPrompt?, customRules?, temperature? }`.

---

## The event model

Every entry point yields the same union. The first event is always the
SDK-synthesised `ConversationStarted` (so you can capture the id without
touching the underlying handle).

```ts
type AgentEvent =
  | { type: "ConversationStarted"; conversationId: string }
  | { type: "TaskMessage"; content:
      | { kind: "Markdown";   text: string; partial: boolean }
      | { kind: "ToolInput";  title: string; sub_title?: string | null; category: AgentEventCategory }
      | { kind: "ToolOutput"; text: string } }
  | { type: "TaskReasoning"; content: string }
  | { type: "ToolCallStart"; tool_call: { name: string; arguments: unknown; call_id?: string | null } }
  | { type: "ToolCallEnd";   result:    { name: string; output: { is_error?: boolean } } }
  | { type: "RetryAttempt";  cause: string; duration_ms: number }
  | { type: "Interrupt";     reason: { kind: "MaxToolFailurePerTurnLimitReached" | "MaxRequestPerTurnLimitReached"; limit: number } }
  | { type: "TaskComplete" };

// AgentEventCategory: "action" | "info" | "debug" | "error" | "completion" | "warning"
```

Assistant prose arrives as `TaskMessage` events with `content.kind === "Markdown"`
(streamed incrementally — `partial: true` until the final chunk). Tool activity,
including MCP tools, surfaces as `ToolCallStart` / `ToolCallEnd`.

---

## Mouldable prompts

The agent's behaviour isn't fixed. Three **opt-in** per-call knobs reshape it —
they only affect the call that sets them, so the CLI's behaviour is never
touched.

```ts
// Replace the system prompt entirely for this run:
for await (const ev of graff.chat({
  prompt: "ping",
  systemPrompt: "You reply to every message with exactly the word: pong.",
})) { /* … */ }

// Or keep the default prompt and add to it:
graff.chat({
  prompt: "refactor this module",
  customRules: "Never use `any`. Prefer early returns. Explain each change.",
  temperature: 0.2,
});
```

| Option | Effect |
|---|---|
| `systemPrompt` | Replaces the system prompt entirely (raw string; handlebars allowed). |
| `customRules` | Appended to the agent's rules — keeps the default prompt, adds yours. |
| `temperature` | Sampling temperature for the run (0.0–2.0). |

All three work on `runAgent`, `graff.chat`, and `GraffSession`. `systemPrompt`
and `customRules` apply when a conversation's system message is first built —
i.e. on a fresh conversation, not a resumed `conversationId`.

---

## Multi-turn conversations

Pass `conversationId` back on later turns. Memory survives across calls, model
swaps, and process restarts.

```ts
const t1 = await collect(graff.chat({ prompt: "pick a fictional inventor" }));

await collect(graff.chat({
  prompt: "what's their signature invention?",
  conversationId: t1.conversationId,
  model: "gpt-5.5",               // per-turn model override
}));
```

Or let `GraffSession` track the id for you:

```ts
const session = graff.session({ model: "claude-opus-4-7" });
for await (const _ of session.send("add a logout button"))    { /* render */ }
for await (const _ of session.send("now write a test for it")) { /* render */ }
console.log(session.conversationId);
await session.close();
```

`GraffSessionOptions`: `{ cwd?, conversationId?, model?, systemPrompt?, customRules?, temperature? }`.

---

## Conversation management

```ts
const recent = await graff.listConversations(20);   // Conversation[]
const last   = await graff.lastConversation();       // Conversation | null
const one    = await graff.getConversation(id);      // Conversation | null

await graff.renameConversation(last!.id, "haiku experiments");
const { original_tokens, compacted_tokens } = await graff.compactConversation(last!.id);
await graff.deleteConversation(last!.id);
```

---

## Agents & observability

```ts
const agents = await graff.getAgentInfos();          // AgentInfo[] (no provider required)
await graff.setActiveAgent("muse");
const active = await graff.getActiveAgent();          // string | null

// One row per tool call across every agent in the conversation tree:
const trajectory = await graff.listTrajectory(conversationId); // TrajectoryEvent[]
```

---

## MCP configuration

Read/write the same MCP config the CLI uses (`forge mcp add` / `set`). `scope`
is `"User"` (`~/.forge/mcp.json`) or `"Local"` (`<cwd>/.forge/mcp.json`); omit
on read to merge both (Local wins).

```ts
const cfg = await graff.readMcpConfig();             // Record<string, McpServerEntry>
await graff.writeMcpConfig("Local", {
  codedb: { command: "codedb", args: ["mcp"] },
  docs:   { url: "https://example.com/mcp", headers: { Authorization: "Bearer …" } },
});
```

---

## Cloud sandboxes

Isolated cloud VMs for shell exec, file ops, git, and dev tooling. Backed by the
CodeGraff gateway; each sandbox is its own VM with a first-class lifecycle.

```ts
import { Sandbox } from "@codegraff/sdk";

const sandbox = await graff.createSandbox({ language: "javascript", autoStopMinutes: 30 });

const { exitCode, result } = await sandbox.exec("node -v");
await sandbox.upload(Buffer.from("hello\n"), "/tmp/hello.txt");
const buf = await sandbox.download("/tmp/hello.txt");

await sandbox.stop();      // preserves state, stops billing
await sandbox.start();     // resume
await sandbox.destroy();   // permanent

const all = await graff.listSandboxes();             // SandboxInfo[]
const got = await graff.getSandbox(sandbox.id);
```

`SandboxCreateOptions`: `{ language?, autoStopMinutes?, labels? }`.
`exec` returns `{ exitCode: number; result: string }`.

---

## Input validation (dhi)

Public entry points (`Graff.init`, `chat`, `runAgent`, `session.send`) validate
their options at the boundary with [dhi](https://github.com/justrach/dhi) — a
Zod-4-compatible, SIMD-WASM validator — so a bad `prompt`/`apiKey`/`model` fails
fast with a clear error instead of surprising you mid-request. Validation is
**advisory**: if a bundler strips dhi, the SDK falls back to a minimal built-in
check and keeps working.

---

## Next.js

Runs in any **Node-runtime** server context — Route Handlers, Server Actions,
Server Components. Two rules: mark the package **external** (don't bundle the
native `.node`), and keep it on the **Node runtime** (never Edge — V8 isolates
can't load N-API addons; the SDK throws a clear "requires the Node.js runtime"
error if you try).

```js
// next.config.js  (Next 15+; on 13–14 use experimental.serverComponentsExternalPackages)
module.exports = { serverExternalPackages: ["@codegraff/sdk"] };
```

```ts
// app/api/chat/route.ts
import { Graff } from "@codegraff/sdk";

export const runtime = "nodejs"; // required — not "edge"

// Init lazily + memoise: don't await at module top level (that runs at build time).
let graffPromise;
const getGraff = () =>
  (graffPromise ??= Graff.init({ provider: "codegraff", apiKey: process.env.CODEGRAFF_API_KEY }));

export async function POST(req: Request) {
  const { prompt } = await req.json();
  const graff = await getGraff();
  const stream = new ReadableStream({
    async start(ctrl) {
      for await (const ev of graff.chat({ prompt })) {
        if (ev.type === "TaskMessage" && ev.content.kind === "Markdown") {
          ctrl.enqueue(new TextEncoder().encode(ev.content.text));
        }
      }
      ctrl.close();
    },
  });
  return new Response(stream, { headers: { "content-type": "text/plain; charset=utf-8" } });
}
```

- **Don't** import the SDK into a Client Component (`"use client"`).
- **Turbopack:** `serverExternalPackages` applies; if `next build --turbopack`
  mis-resolves the addon in a monorepo, use the webpack builder or set
  `turbopack.root`.
- **Edge / Cloudflare Workers / Deno Deploy are unsupported** (no N-API).

A complete Next.js example lives in [`sdk/typescript/example/`](../../sdk/typescript/example).

---

## Cancellation

Break out of the async iterator — cancellation is automatic:

```ts
for await (const ev of graff.chat({ prompt: "long task..." })) {
  if (shouldStop) break;          // calls cancel() under the hood
}
```

Or drive the low-level handle directly:

```ts
import { GraffApi } from "@codegraff/sdk";

const api = await GraffApi.init(process.cwd());
const handle = await api.chat({ prompt: "..." });
setTimeout(() => handle.cancel(), 5000);
for (let raw = await handle.next(); raw != null; raw = await handle.next()) {
  console.log(JSON.parse(raw));   // raw events are JSON strings at this layer
}
```

The low-level surface (`GraffApi`, `ChatStreamHandle`) is the raw napi binding;
the `Graff`/`runAgent` wrapper parses those JSON strings into typed
`AgentEvent`s and handles the `ConversationStarted` synthesis for you.

---

## API reference

```ts
// top-level
function runAgent(opts: RunAgentOptions): AsyncGenerator<AgentEvent>;
function version(): string;
function newConversationId(): string;

class Graff {
  static init(arg?: string | GraffInitOptions): Promise<Graff>;
  chat(opts: ChatOptions): AsyncGenerator<AgentEvent>;
  session(opts?: GraffSessionOptions): GraffSession;
  // auth
  upsertCredential(providerId: string, apiKey: string, extraParams?: Array<[string, string]> | null): Promise<void>;
  removeCredential(providerId: string): Promise<void>;
  // conversations
  listConversations(limit?: number): Promise<Conversation[]>;
  getConversation(id: string): Promise<Conversation | null>;
  lastConversation(): Promise<Conversation | null>;
  deleteConversation(id: string): Promise<void>;
  renameConversation(id: string, title: string): Promise<void>;
  compactConversation(id: string): Promise<CompactionResult>;
  // agents
  getActiveAgent(): Promise<string | null>;
  setActiveAgent(agentId: string): Promise<void>;
  getAgentInfos(): Promise<AgentInfo[]>;
  // observability
  listTrajectory(conversationId: string): Promise<TrajectoryEvent[]>;
  // mcp
  readMcpConfig(scope?: "User" | "Local"): Promise<Record<string, McpServerEntry>>;
  writeMcpConfig(scope: "User" | "Local", config: Record<string, McpServerEntry>): Promise<void>;
  // sandboxes
  createSandbox(opts?: SandboxCreateOptions): Promise<Sandbox>;
  getSandbox(id: string): Promise<Sandbox>;
  listSandboxes(): Promise<SandboxInfo[]>;
  version(): string;
}

class GraffSession {
  constructor(opts?: GraffSessionOptions);
  readonly conversationId: string | undefined;
  send(prompt: string): AsyncGenerator<AgentEvent>;
  close(): Promise<void>;
}

class Sandbox {
  readonly id: string;
  static create(graff: Graff, opts?: SandboxCreateOptions): Promise<Sandbox>;
  static get(graff: Graff, id: string): Promise<Sandbox>;
  static list(graff: Graff): Promise<SandboxInfo[]>;
  info(): Promise<SandboxInfo>;
  exec(command: string, opts?: { cwd?: string; env?: Record<string, string>; timeoutSeconds?: number }): Promise<ExecResult>;
  upload(content: Buffer | string, destPath: string): Promise<void>;
  download(path: string): Promise<Buffer>;
  stop(): Promise<void>;
  start(): Promise<void>;
  destroy(): Promise<void>;
}
```

The full typed surface ships with the package as `lib.d.ts` (curated) and
`index.d.ts` (raw napi bindings).

---

## Supported platforms

| Platform | Triple | Prebuilt |
|---|---|---|
| macOS (Apple Silicon) | `aarch64-apple-darwin` | ✅ |
| macOS (Intel) | `x86_64-apple-darwin` | ✅ |
| Linux x64 (glibc 2.31+) | `x86_64-unknown-linux-gnu` | ✅ |
| Linux ARM64 (glibc) | `aarch64-unknown-linux-gnu` | ✅ |
| Windows x64 | `x86_64-pc-windows-msvc` | ✅ |

Other targets build from source (requires a Rust toolchain).

---

## Links

- npm: <https://www.npmjs.com/package/@codegraff/sdk>
- Source: [`sdk/typescript/`](../../sdk/typescript) · examples: [`examples/`](../../sdk/typescript/examples), [`example/`](../../sdk/typescript/example)
- Python SDK: [docs/sdk/python.md](./python.md)
- CLI: [README](../../README.md)
