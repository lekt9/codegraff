// Deep-research route: showcases three things at once —
//   1. a *mouldable* system prompt (the `systemPrompt` option),
//   2. an MCP tool (Exa web search) the agent calls, and
//   3. those MCP tool calls now showing up in the event stream (`ToolCallStart`).
//
// Requires the Node.js runtime — the SDK loads a native addon and cannot run on Edge.
export const runtime = "nodejs";

import { Graff } from "@codegraff/sdk";

// Initialise once and reuse across requests. Don't `await Graff.init()` at module
// top level — that would run at build time.
let graffPromise: Promise<Awaited<ReturnType<typeof Graff.init>>> | undefined;
const getGraff = () =>
  (graffPromise ??= (async () => {
    const graff = await Graff.init({
      provider: "codegraff",
      apiKey: process.env.CODEGRAFF_API_KEY,
      model: process.env.CODEGRAFF_MODEL ?? "deepseek-v4-pro",
    });
    // Register the Exa web-search MCP (network-based, works in any cloud env).
    const cfg = await graff.readMcpConfig("User");
    await graff.writeMcpConfig("User", {
      ...cfg,
      mcpServers: {
        ...(cfg.mcpServers ?? {}),
        exa: { command: "npx", args: ["-y", "mcp-remote", "https://mcp.exa.ai/mcp"] },
      },
    });
    return graff;
  })());

export async function POST(req: Request) {
  const { topic } = (await req.json()) as { topic?: string };
  if (!topic) return Response.json({ error: "missing `topic`" }, { status: 400 });

  const graff = await getGraff();
  const toolsUsed: string[] = [];
  let briefing = "";

  for await (const ev of graff.chat({
    prompt: `Research "${topic}". Use web_search_exa for current sources, then synthesise a short briefing with cited URLs.`,
    // ── mouldable: replace the agent's system prompt for this run ──
    systemPrompt:
      "You are Scout, a meticulous web-research assistant. For anything current or " +
      "factual you MUST call web_search_exa before answering. Be concise and cite URLs.",
  })) {
    // MCP tool calls now surface here (e.g. `mcp_exa_tool_web_search_exa`).
    if (ev.type === "ToolCallStart") toolsUsed.push(ev.tool_call.name);
    if (ev.type === "TaskMessage" && ev.content.kind === "Markdown") briefing += ev.content.text;
  }

  return Response.json({ topic, toolsUsed, briefing: briefing.trim() });
}
