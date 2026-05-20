#!/usr/bin/env node
/**
 * @codegraff/sdk postinstall — fetches the codedb binary for the host
 * platform and stores it next to the package. lib.js then auto-registers
 * it as an MCP server on Graff.init() so the forge agent natively has
 * codedb's symbol-aware search tools.
 *
 * Disabled with CODEGRAFF_SKIP_POSTINSTALL=1 or npm --ignore-scripts.
 */
const fs = require("node:fs");
const path = require("node:path");
const https = require("node:https");
const crypto = require("node:crypto");

if (process.env.CODEGRAFF_SKIP_POSTINSTALL === "1") {
  console.log("[codegraff postinstall] skipped (CODEGRAFF_SKIP_POSTINSTALL=1)");
  process.exit(0);
}

const PLATFORM_MAP = {
  "darwin-arm64": "codedb-darwin-arm64",
  "darwin-x64":   "codedb-darwin-x86_64",
  "linux-x64":    "codedb-linux-x86_64",
};

const key = `${process.platform}-${process.arch}`;
const asset = PLATFORM_MAP[key];
if (!asset) {
  console.log(`[codegraff postinstall] no codedb release for ${key} — skipping. ` +
    `Agent will fall back to standard tools (Read/Grep/Bash).`);
  process.exit(0);
}

const pkgRoot = path.resolve(__dirname, "..");
const binDir  = path.join(pkgRoot, "bin");
const binPath = path.join(binDir, "codedb");

function get(url, redirects = 5) {
  return new Promise((resolve, reject) => {
    https.get(url, { headers: { "User-Agent": "codegraff-sdk-postinstall" } }, (res) => {
      if ((res.statusCode === 301 || res.statusCode === 302) && redirects > 0 && res.headers.location) {
        res.resume();
        return resolve(get(res.headers.location, redirects - 1));
      }
      if (res.statusCode !== 200) {
        return reject(new Error(`HTTP ${res.statusCode} for ${url}`));
      }
      const chunks = [];
      res.on("data", c => chunks.push(c));
      res.on("end", () => resolve(Buffer.concat(chunks)));
      res.on("error", reject);
    }).on("error", reject);
  });
}

(async () => {
  console.log(`[codegraff postinstall] fetching ${asset} for ${key}`);
  const releaseUrl = `https://github.com/justrach/codedb/releases/latest/download/${asset}`;
  const binary = await get(releaseUrl);
  const checksumsText = (await get("https://github.com/justrach/codedb/releases/latest/download/checksums.sha256")).toString("utf8");
  const expectedHash = checksumsText.split("\n").map(l => l.trim().split(/\s+/)).find(([, name]) => name === asset)?.[0];
  if (expectedHash) {
    const actualHash = crypto.createHash("sha256").update(binary).digest("hex");
    if (actualHash !== expectedHash) {
      throw new Error(`checksum mismatch for ${asset}: expected ${expectedHash}, got ${actualHash}`);
    }
    console.log(`[codegraff postinstall] sha256 verified`);
  } else {
    console.log(`[codegraff postinstall] no checksum for ${asset} (continuing)`);
  }
  fs.mkdirSync(binDir, { recursive: true });
  fs.writeFileSync(binPath, binary, { mode: 0o755 });
  console.log(`[codegraff postinstall] wrote ${binPath} (${binary.length} bytes)`);
})().catch((e) => {
  console.warn(`[codegraff postinstall] ${e.message} — agent will fall back to standard tools.`);
  // Postinstall failures must NOT block npm install. Continue silently.
  process.exit(0);
});
