// Streaming chat route — pipes the agent's markdown straight to the browser.
export const runtime = "nodejs";

import { Graff } from "@codegraff/sdk";

let graffPromise: Promise<Awaited<ReturnType<typeof Graff.init>>> | undefined;
const getGraff = () =>
  (graffPromise ??= Graff.init({
    provider: "codegraff",
    apiKey: process.env.CODEGRAFF_API_KEY,
    model: process.env.CODEGRAFF_MODEL ?? "deepseek-v4-pro",
  }));

export async function POST(req: Request) {
  const { prompt, systemPrompt } = (await req.json()) as { prompt: string; systemPrompt?: string };
  const graff = await getGraff();

  const stream = new ReadableStream({
    async start(controller) {
      const enc = new TextEncoder();
      for await (const ev of graff.chat({ prompt, systemPrompt })) {
        if (ev.type === "TaskMessage" && ev.content.kind === "Markdown") {
          controller.enqueue(enc.encode(ev.content.text));
        }
      }
      controller.close();
    },
  });

  return new Response(stream, { headers: { "content-type": "text/plain; charset=utf-8" } });
}
