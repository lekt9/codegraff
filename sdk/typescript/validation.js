// Runtime input validation for @codegraff/sdk, backed by dhi
// (https://github.com/justrach/dhi) — a Zod-4-compatible, SIMD-WASM validator.
//
// dhi is ESM-only and initialises its WASM core with top-level await, while
// this package is CommonJS — so we can't `require()` it. Instead we lazily
// `import()` it the first time a public entry point validates (init / chat /
// runAgent / send are all async), cache the module, and build the schemas once.
//
// Validation is advisory by design: if dhi can't be imported (a bundler stripped
// it, or a WASM-less edge runtime), we fall back to a minimal built-in check and
// warn once, so validation never becomes a *new* hard failure mode. We only read
// the pass/fail result — the original options object is passed through to the
// native layer unchanged (no coercion, no key stripping).

let _zPromise = null;
let _schemas = null;
let _warned = false;

function loadZ() {
  if (!_zPromise) {
    _zPromise = import("dhi")
      .then((m) => m.z)
      .catch((err) => {
        _zPromise = null; // let a later call retry
        throw err;
      });
  }
  return _zPromise;
}

function buildSchemas(z) {
  const temperature = z.number().min(0).max(2).optional();
  const common = {
    conversationId: z.string().optional(),
    model: z.string().optional(),
    systemPrompt: z.string().optional(),
    customRules: z.string().optional(),
    temperature,
  };
  // `prompt` is required + must be a string, matching the SDK's prior manual
  // check (empty strings stay allowed to avoid a behaviour change).
  const prompt = z.string();
  return {
    chat: z.object({ prompt, ...common }),
    runAgent: z.object({ prompt, cwd: z.string().optional(), ...common }),
    session: z.object({ prompt, cwd: z.string().optional(), ...common }),
    init: z.object({
      cwd: z.string().optional(),
      provider: z.string().optional(),
      apiKey: z.string().optional(),
      extraParams: z.array(z.array(z.string())).optional(),
      model: z.string().optional(),
      maxTokens: z.number().optional(),
    }),
  };
}

async function getSchemas() {
  if (!_schemas) _schemas = buildSchemas(await loadZ());
  return _schemas;
}

function formatIssues(error) {
  const issues = (error && (error.issues || error.errors)) || [];
  if (!issues.length) return String(error && error.message ? error.message : error);
  return issues
    .map((i) => {
      const path = Array.isArray(i.path) && i.path.length ? i.path.join(".") : "(root)";
      return `${path}: ${i.message}`;
    })
    .join("; ");
}

// Minimal check used only when dhi can't be loaded.
function fallback(kind, opts) {
  const o = opts || {};
  if (kind !== "init" && typeof o.prompt !== "string") {
    throw new TypeError(`@codegraff/sdk ${kind}: { prompt: string } is required`);
  }
  if (kind === "init" && o.apiKey != null && typeof o.apiKey !== "string") {
    throw new TypeError("@codegraff/sdk init: apiKey must be a string");
  }
}

/** Validate options for a public entry point. `kind` is one of
 *  "chat" | "runAgent" | "session" | "init". Throws TypeError on invalid input;
 *  resolves to undefined on success. Never mutates `opts`. */
async function validate(kind, opts) {
  let schemas;
  try {
    schemas = await getSchemas();
  } catch (err) {
    if (!_warned) {
      _warned = true;
      // eslint-disable-next-line no-console
      console.warn(
        `@codegraff/sdk: dhi validation unavailable (${err && err.message}); ` +
          "falling back to basic checks."
      );
    }
    return fallback(kind, opts);
  }
  const schema = schemas[kind];
  if (!schema) return; // unknown kind — nothing to validate
  const result = schema.safeParse(opts == null ? {} : opts);
  if (!result.success) {
    throw new TypeError(`@codegraff/sdk ${kind}: invalid options — ${formatIssues(result.error)}`);
  }
}

module.exports = { validate, getSchemas };
