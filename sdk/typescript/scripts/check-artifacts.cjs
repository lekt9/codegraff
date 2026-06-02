#!/usr/bin/env node
"use strict";
// Publish guard for @codegraff/sdk.
//
// lib.js does `require("./index.js")` at module load, so a tarball without the
// napi loader (index.js / index.d.ts) is dead on arrival -- require() throws
// before any API is reached. Those files are `napi build` output and are
// gitignored, so publishing from a tree where the build has not run omits them.
// That is exactly how 0.2.4 shipped broken (see issue #156).
//
// Wired to `prepublishOnly`, this refuses to publish unless the loader is
// present and resolvable. Build it first: `npm run build`.
const fs = require("node:fs");
const path = require("node:path");

const pkgDir = path.join(__dirname, "..");
const required = ["index.js", "index.d.ts"];
const missing = required.filter((f) => !fs.existsSync(path.join(pkgDir, f)));

if (missing.length > 0) {
  console.error(
    "\n@codegraff/sdk prepublish guard FAILED: missing napi build artifact(s): " +
      missing.join(", ") +
      ".\nlib.js does require(\"./index.js\") at load, so publishing without these " +
      "ships a broken package (this is what happened to 0.2.4 -- issue #156).\n" +
      "Run `npm run build` (napi build) before publishing.\n"
  );
  process.exit(1);
}

try {
  require.resolve(path.join(pkgDir, "index.js"));
} catch (err) {
  console.error(
    "@codegraff/sdk prepublish guard FAILED: index.js present but not resolvable: " +
      err.message
  );
  process.exit(1);
}

console.log("@codegraff/sdk prepublish guard OK: napi loader present (index.js, index.d.ts).");
