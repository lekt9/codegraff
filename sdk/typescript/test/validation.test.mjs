// Tests the dhi-backed input validation in isolation (no native addon needed).
// Run: npm test   (from sdk/typescript)
import { test } from "node:test";
import assert from "node:assert/strict";
import { createRequire } from "node:module";

const require = createRequire(import.meta.url);
const { validate, getSchemas } = require("../validation.js");

test("dhi loads and builds schemas", async () => {
  const schemas = await getSchemas();
  for (const k of ["chat", "runAgent", "session", "init"]) {
    assert.ok(schemas[k], `missing schema: ${k}`);
  }
});

test("valid chat options pass", async () => {
  await validate("chat", { prompt: "hi", model: "gpt-4o-mini", temperature: 0.7 });
});

test("missing prompt is rejected", async () => {
  await assert.rejects(() => validate("chat", {}), /prompt/i);
});

test("wrong prompt type is rejected", async () => {
  await assert.rejects(() => validate("chat", { prompt: 123 }), /prompt/i);
});

test("out-of-range temperature is rejected", async () => {
  await assert.rejects(() => validate("chat", { prompt: "hi", temperature: 9 }), /temperature/i);
});

test("init: empty options allowed (forge.toml fallback)", async () => {
  await validate("init", {});
});

test("init: non-numeric maxTokens is rejected", async () => {
  await assert.rejects(() => validate("init", { maxTokens: "lots" }), /maxTokens/i);
});

test("session: unknown private _api key is ignored (non-strict)", async () => {
  await validate("session", { prompt: "hi", _api: {}, model: "x" });
});
