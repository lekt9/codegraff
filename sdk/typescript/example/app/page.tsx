"use client";

import { useState } from "react";

export default function Home() {
  const [topic, setTopic] = useState("Recursive Language Models");
  const [loading, setLoading] = useState(false);
  const [result, setResult] = useState<{ toolsUsed: string[]; briefing: string } | null>(null);

  async function run() {
    setLoading(true);
    setResult(null);
    const res = await fetch("/api/research", {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ topic }),
    });
    setResult(await res.json());
    setLoading(false);
  }

  return (
    <main>
      <h1>@codegraff/sdk — deep research</h1>
      <p>
        Runs the agent with a custom <code>systemPrompt</code> and the Exa web-search MCP,
        in a Next.js route handler. Tool calls below come from the live event stream.
      </p>
      <div style={{ display: "flex", gap: 8 }}>
        <input value={topic} onChange={(e) => setTopic(e.target.value)} style={{ flex: 1, padding: 8 }} />
        <button onClick={run} disabled={loading} style={{ padding: "8px 16px" }}>
          {loading ? "Researching…" : "Research"}
        </button>
      </div>
      {result && (
        <section style={{ marginTop: 24 }}>
          <p style={{ color: "#666" }}>
            tools used: {result.toolsUsed.length ? result.toolsUsed.join(", ") : "(none)"}
          </p>
          <pre style={{ whiteSpace: "pre-wrap", background: "#f6f6f6", padding: 16, borderRadius: 8 }}>
            {result.briefing}
          </pre>
        </section>
      )}
    </main>
  );
}
