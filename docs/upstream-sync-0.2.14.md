# Upstream sync: `tailcallhq/forgecode` → codegraff 0.2.14

codegraff forks [tailcallhq/forgecode](https://github.com/tailcallhq/forgecode). Before
cutting the 0.2.14 release we surveyed upstream for fixes worth pulling in. This is the triage.

_Surveyed 2026-06-01 against `tailcallhq/main`._

## TL;DR

- Upstream had **110 commits** not in our `release/0.2.14`; we have **202** they lack
  (the codegraff rebrand + SDK work) — the trees have diverged substantially.
- Most recent upstream activity is **~80 renovate `chore(deps)` bumps** — skipped.
- **3 clean, relevant fixes were pulled in** (PR #150).
- **5 fixes that *looked* missing are already implemented** in our tree — they conflicted
  on cherry-pick only because we did them independently (different SHAs).
- **1 genuine gap remains**, and it's optional: #3207's extra schema-normalization helpers.

## Pulled into `release/0.2.14` (PR #150)

Cherry-picked with `-x` (records the upstream source). Each verified: clean apply, valid
JSON, `cargo check -p forge_repo` green (also compiles `forge_app`).

| Upstream | Change | Why |
|---|---|---|
| #3418 | apply Opus 4.7 API contract to **Claude Opus 4.8** (`model_specific_reasoning.rs`, `anthropic.rs`) | the model class the agent runs on; correct reasoning/API handling for Opus 4.8 BYOK |
| #3414 | add model entries to `provider.json` + `vertex.json` | more BYOK models; additive, leaves our `codegraff` provider entry untouched |
| #3350 | replay `reasoning_content` for Xiaomi MiMo tool calls | we ship `xiaomi_mimo` |

## Already present — no action (conflicted because we implemented equivalents)

These appeared "missing" by commit SHA and **conflicted** on cherry-pick, but the *content*
is already in our tree (applied independently).

| Upstream | What it does | Where ours lives |
|---|---|---|
| #3405 | Handle OpenAI Responses API **Codex backend** `response.completed`/`response.incomplete` events. Codex models omit required fields (e.g. `output`) on these events, breaking the generic parser; `end_turn:false` ⇒ continue the turn, `incomplete` ⇒ hard error so the orchestrator stops instead of looping on a truncated message. | `crates/forge_repo/src/provider/openai_responses/response.rs` — `ResponseCompleted`/`ResponseIncomplete` variants, payload structs, `into_response_completed_message`/`into_response_incomplete_error` (verbatim) + tests |
| #3256 | Tighten the credentials file to **owner-only `0o600`** on Unix | `crates/forge_repo/src/provider/provider_repo.rs:690-734` (sync `0o600` tightening, "mirrors #69") |
| #3308 | **Clamp Bedrock tool-schema integer bounds** to the `i32` range | `crates/forge_repo/src/provider/bedrock.rs:945` `clamp_bedrock_schema_number` + `test_sanitize_bedrock_tool_schema_numbers_clamps_out_of_range_bounds` |
| #3366 | **Strip schema `title`** fields via a schemars `SchemaSettings` transform | `crates/forge_domain/src/tools/definition/tool_definition.rs:16` `RemoveSchemaTitles` + `test_tool_schema_generator_strips_titles` |

## Genuine gap (optional)

| Upstream | What it does | Status |
|---|---|---|
| #3207 | Normalize MCP/tool JSON schemas for provider **strict mode** | **Partial.** Our `crates/forge_app/src/utils.rs` has a base normalizer (`flatten_all_of_schema`, `normalize_additional_properties`, `normalize_{named_,}schema_keyword`, required-ordering, typeless→string). We **lack** #3207's extra helpers: `normalize_one_of_keyword`, `normalize_array_items` + `is_array_schema`, `normalize_gemini_schema_subset_keywords`, `normalize_openai_schema_subset_keywords`. |

**Impact:** only matters when a tool/MCP schema uses `oneOf`, is an array schema missing
`items`, or is sent to **Gemini** strict mode. Our base covers the common OpenAI strict-mode
cases. Porting it = a careful manual reconciliation of two diverged normalizers (+ tests),
not a clean cherry-pick — do it only if MCP tools start hitting those cases.

## Skipped (deliberately)

- **~80 renovate `chore(deps)` bumps** — conflict with our pinned/diverged deps; bump on our own cadence.
- **TUI / editor refactors** — #3399 (reedline→rustyline), #3102 (fzf→nucleo-picker), reedline pins, and assorted `select`/`preview` fixes. Large, conflict-prone, not release-critical.

## How to reproduce this triage

```bash
git fetch tailcallhq
# meaningful upstream commits we lack (drop the renovate noise):
git log --oneline --no-merges origin/release/0.2.14..tailcallhq/main \
  | grep -viE 'chore\(deps\)|renovate'
# clean vs conflicting (test each independently against our base):
git checkout -b tmp origin/release/0.2.14
git reset --hard origin/release/0.2.14 && git cherry-pick -n <sha>   # CLEAN or CONFLICT
# for a CONFLICT, check partial-presence by grepping our tree for the
# symbols the upstream commit adds (functions, serde renames, test names).
```

## Bottom line

0.2.14 is in good shape against upstream: the 3 clean fixes are in (PR #150), and every
remaining "conflict" is already implemented — **except** #3207's `oneOf`/array/Gemini
schema helpers, which are an optional follow-up.
