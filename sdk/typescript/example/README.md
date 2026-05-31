# @codegraff/sdk — Next.js example

A minimal [Next.js](https://nextjs.org) App-Router app that runs the codegraff
agent **in-process** (no server, no HTTP hop) and shows three things:

- **Mouldable system prompts** — each `chat()` can pass a `systemPrompt` that
  replaces the agent's default prompt for that run.
- **MCP tools** — the agent calls the [Exa](https://exa.ai) web-search MCP for
  live research, and those calls surface in the event stream as
  `ToolCallStart`/`ToolCallEnd` (`mcp_exa_tool_web_search_exa`).
- **Next.js compatibility** — the native SDK loads in a Node-runtime Route
  Handler; `serverExternalPackages` keeps the bundler from packing the `.node`.

## Run

```bash
npm install
export CODEGRAFF_API_KEY="cg_sk_..."     # your codegraff gateway key
# optional: export CODEGRAFF_MODEL="deepseek-v4-pro"
npm run dev                              # http://localhost:3000
```

Then enter a topic and hit **Research** — or hit the API directly:

```bash
curl -s localhost:3000/api/research \
  -H 'content-type: application/json' \
  -d '{"topic":"Recursive Language Models"}' | jq
# => { "topic": "...", "toolsUsed": ["mcp_exa_tool_web_search_exa"], "briefing": "..." }
```

## What's where

| File | Shows |
|---|---|
| `app/api/research/route.ts` | `systemPrompt` override + Exa MCP + tool tracking |
| `app/api/chat/route.ts` | streaming the agent's markdown to the browser |
| `next.config.js` | `serverExternalPackages: ["@codegraff/sdk"]` |
| `app/page.tsx` | tiny UI calling the research route |

> Requires `@codegraff/sdk >= 0.2.14` (mouldable prompts + MCP tool-call events).
> Edge runtime is **not** supported — the SDK uses native N-API bindings.
