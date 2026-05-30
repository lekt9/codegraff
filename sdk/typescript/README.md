# @codegraff/sdk

The agent API for Node. Run the [codegraff](https://github.com/justrach/codegraff)
coding agent from any TypeScript or JavaScript app — streaming responses,
multi-turn sessions, cloud sandboxes — all behind one for-await loop.

```bash
npm install @codegraff/sdk
```

```ts
import { runAgent } from "@codegraff/sdk";

for await (const ev of runAgent({ prompt: "explain monads in 3 sentences" })) {
  if (ev.type === "TaskMessage" && ev.content.kind === "Markdown") {
    process.stdout.write(ev.content.text);
  }
}
```

That's it. No server, no daemon, no subprocess — the agent runs in-process
as a native Node addon (built with [napi-rs](https://napi.rs)).

---

## Why

Most agent SDKs are HTTP clients pointed at someone else's runtime. This one
**embeds** the agent. You get:

- **First-token latency in milliseconds** — no network hop, no cold start.
- **Typed async iterator** for every event — `TaskMessage`, `ToolCallStart`,
  `ToolCallEnd`, `TaskComplete`, the lot.
- **Drops into Next.js, Bun, Hono, Express** — anything with a Node runtime.
  Streams cleanly through `ReadableStream` to the browser.
- **Cloud sandboxes** built in (`Sandbox.create()`) when you want isolated
  shell exec / file ops.

---

## Setup

The SDK reads its provider config from the same place the [`graff` CLI](https://github.com/justrach/codegraff)
does (`~/.forge/forge.toml`). You can also configure it inline:

```ts
import { Graff } from "@codegraff/sdk";

const graff = await Graff.init({
  provider: "codegraff",                        // or "openai" / "anthropic" / "open_router" / "xai" / ...
  apiKey: process.env.CODEGRAFF_API_KEY!,
  model: "deepseek-v4-pro",
  maxTokens: 8192,
});
```

Credentials persist via the same auth store the CLI uses — zero migration if
you already use `graff`.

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

---

## Multi-turn conversations

Pass `conversationId` back on subsequent turns. Memory survives across calls,
across model swaps, even across process restarts.

```ts
const t1 = await collect(graff.chat({ prompt: "pick a fictional inventor" }));

const t2 = await collect(graff.chat({
  prompt: "what's their signature invention?",
  conversationId: t1.conversationId,
}));

await collect(graff.chat({
  prompt: "translate that to japanese",
  conversationId: t2.conversationId,
  model: "gpt-5.5",                              // ← per-turn model override
}));
```

Or use the `GraffSession` helper that keeps the conversation ID for you:

```ts
import { GraffSession } from "@codegraff/sdk";

const session = new GraffSession({ model: "claude-opus-4-7" });
for await (const _ of session.send("add a logout button"))    { /* render */ }
for await (const _ of session.send("now write a test for it")) { /* render */ }
```

---

## Cloud sandboxes (`v0.2.2+`)

Spin up isolated cloud sandboxes for shell exec, file ops, git, dev tooling.

```ts
import { Graff, Sandbox } from "@codegraff/sdk";

const graff = await Graff.init({ /* ... */ });

const sandbox = await graff.createSandbox({ autoStopMinutes: 30 });

await sandbox.exec("git clone https://github.com/sindresorhus/is-odd /tmp/repo");
const { result } = await sandbox.exec("cat /tmp/repo/package.json");
console.log(result);

await sandbox.upload(Buffer.from("hello\n"), "/tmp/hello.txt");
const buf = await sandbox.download("/tmp/hello.txt");

await sandbox.stop();                            // preserves state, stops billing
await sandbox.start();                           // resumes
await sandbox.destroy();                         // permanent
```

Each sandbox is its own VM. Lifecycle (`stop` / `start` / `destroy`) and
resource info (`info()`) are first-class.

---

## Next.js

Use it in a Node-runtime route handler. The SDK ships native `.node` bindings,
so mark it as an external server package.

```ts
// next.config.ts
export default {
  serverExternalPackages: ["@codegraff/sdk"],
};
```

```ts
// app/api/chat/route.ts
import { Graff } from "@codegraff/sdk";

export const runtime = "nodejs";

const graff = await Graff.init({
  provider: "codegraff",
  apiKey: process.env.CODEGRAFF_API_KEY!,
});

export async function POST(req: Request) {
  const { prompt } = await req.json();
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
  return new Response(stream);
}
```

> Edge runtime is **not supported** — the SDK uses native NAPI bindings that
> require a real Node process.

---

## Conversation management

```ts
const recent = await graff.listConversations(20);
const last   = await graff.lastConversation();

await graff.renameConversation(last!.id, "haiku experiments");
const { original_tokens, compacted_tokens } = await graff.compactConversation(last!.id);
await graff.deleteConversation(last!.id);

// Inspect every tool call across the conversation tree
const trajectory = await graff.listTrajectory(last!.id);
```

---

## Cancellation

Break out of the async iterator — cancellation is automatic:

```ts
for await (const ev of graff.chat({ prompt: "long task..." })) {
  if (shouldStop) break;                         // calls cancel() under the hood
}
```

Or grab the low-level handle and cancel explicitly:

```ts
import { GraffApi } from "@codegraff/sdk";

const api = await GraffApi.init(process.cwd());
const handle = await api.chat({ prompt: "..." });
setTimeout(() => handle.cancel(), 5000);
for (let raw = await handle.next(); raw != null; raw = await handle.next()) {
  console.log(JSON.parse(raw));
}
```

---

## Event types

```ts
type AgentEvent =
  | { type: "ConversationStarted"; conversationId: string }
  | { type: "TaskMessage"; content:
      | { kind: "Markdown";   text: string; partial: boolean }
      | { kind: "ToolInput";  title: string; sub_title?: string; category: string }
      | { kind: "ToolOutput"; text: string } }
  | { type: "TaskReasoning"; content: string }
  | { type: "ToolCallStart"; tool_call: { name: string; arguments: unknown } }
  | { type: "ToolCallEnd";   result:    { name: string; output: unknown } }
  | { type: "RetryAttempt";  cause: string; duration_ms: number }
  | { type: "Interrupt";     reason: { kind: string; limit?: number } }
  | { type: "TaskComplete" };
```

Full typed surface lives in [`lib.d.ts`](https://github.com/justrach/codegraff/blob/main/sdk/typescript/lib.d.ts).

---

## Supported platforms

Prebuilt binaries ship for:

| Platform | Triple |
|---|---|
| macOS (Apple Silicon) | `aarch64-apple-darwin` |
| macOS (Intel) | `x86_64-apple-darwin` |
| Linux x64 (glibc 2.31+) | `x86_64-unknown-linux-gnu` |
| Windows x64 | `x86_64-pc-windows-msvc` |

Other platforms fall back to building from source (requires Rust toolchain).

Linux ARM64 (`aarch64-unknown-linux-gnu`) prebuilds are coming.

---

## Links

- **Source**: https://github.com/justrach/codegraff/tree/main/sdk/typescript
- **CLI**: `npm i -g @codegraff/cli` then `graff --help`
- **Issues**: https://github.com/justrach/codegraff/issues

MIT licensed.
