# Token Usage & Prompt-Cache Accounting Across Providers

This documents how `drift-provider` maps each provider's wire-level usage
fields into drift's `TokenUsage { input_tokens, output_tokens,
cache_read_tokens, cache_creation_tokens }`, why the mapping differs by
provider family, and a known gap in the OpenAI-chat-completions family
(DeepSeek, OpenAI-compatible) that callers should be aware of.

## The three-segment model

The correct mental model for a single turn's prompt is **three segments**,
not two:

```
total prompt tokens = fresh_input (never cached) + cache_creation (newly written to cache this turn) + cache_read (served from cache)
```

- `cache_read_tokens` — tokens served from an existing cache entry (cheap).
- `cache_creation_tokens` — tokens newly written into the cache this turn
  (usually billed at a premium over a normal token, but cheaper than
  repeating the write forever).
- `input_tokens` (drift's field) — the **fresh, uncached** remainder: content
  that was neither read from cache nor written to it this turn (e.g. the
  latest user message, which hasn't been given a cache breakpoint yet).

A common simplification collapses this to a two-segment model
(`input == cache_creation`, i.e. "everything not read from cache must have
been newly cached"). That equivalence holds only when the provider's API
*forces* every non-cache-read token to also be a cache write. Anthropic does
not work this way — you explicitly choose which blocks get a
`cache_control` breakpoint, so drift's own system-prompt/tool-docs blocks are
cached while the latest user turn is not (yet). The three-segment model is
therefore the accurate one, and the two-segment simplification silently
loses the "genuinely fresh, not cached at all" bucket.

## Provider-by-provider comparison

| Provider | Wire fields used | `input_tokens` | `cache_read_tokens` | `cache_creation_tokens` | Segments on the wire |
|---|---|---|---|---|---|
| **anthropic** (native, `anthropic_native.rs`) | `usage.input_tokens`, `usage.cache_read_input_tokens`, `usage.cache_creation_input_tokens` | direct passthrough | direct passthrough | direct passthrough | **3** — Anthropic's Messages API reports all three as independent, additive counters. `input_tokens` is genuinely the fresh/uncached remainder. |
| **anthropic-compatible** (`anthropic_compat.rs`; MiniMax, Kimi, etc.) | same three fields, same wire shape | direct passthrough | direct passthrough | direct passthrough | **3** — these endpoints implement the same Anthropic Messages API response shape, so the same 3-segment accounting applies unchanged. |
| **deepseek** (via aisdk's generic `openai_chat_completions` conversion) | `prompt_tokens`, `prompt_tokens_details.cached_tokens`, `prompt_cache_miss_tokens` | `token_usage_from_aisdk(..., input_includes_cached=true)` → `prompt_tokens − cached_tokens` | `prompt_tokens_details.cached_tokens` | **hardcoded `0`** | **2** — the API only exposes "hit" and "total"; there is no field confirming how many of the miss tokens were actually written to cache this turn. DeepSeek's caching is fully automatic and best-effort, so this information is never surfaced to the client. |
| **openai-compatible** (via the same aisdk conversion) | same fields, same shape | same derivation | same | **hardcoded `0`** | **2** — identical structural limitation to DeepSeek; any OpenAI-chat-completions-shaped endpoint (including OpenAI's own API) reports `prompt_tokens` as the *total* (hit + miss), with `cached_tokens` a subset of it, not an additive count. |

## Why `cache_creation_tokens` is always 0 for the OpenAI-compatible family

For DeepSeek and OpenAI-compatible endpoints, `input_tokens` after the fix
(`prompt_tokens − cached_tokens`, i.e. `prompt_cache_miss_tokens`) is the
best available proxy for "fresh, uncached input" — but there is no wire
signal distinguishing "written to cache this turn" from "not cached at all
and never will be." Setting `cache_creation_tokens = 0` unconditionally is a
deliberate, honest choice: it avoids fabricating a cache-write number the
API never actually reported, at the cost of `cache_creation_tokens` never
being populated for these providers. Downstream consumers (session totals,
the `📊 Tokens:` chat-mode summary, ACP `UsageUpdate._meta`) should treat a
`cache_creation_tokens: 0` from these providers as "unknown/not reported,"
not "no cache was written."

## The double-counting bug this replaced

Before this fix, `input_tokens` was passed straight through from aisdk's
generic `Usage.input_tokens` for every provider, including DeepSeek/Llama/
OpenAICompatible. For those providers `Usage.input_tokens` is
`prompt_tokens` — the *total* prompt size, with `cached_tokens` already a
*subset* of it, not an addition on top. Treating it as if it were "fresh
input" (Anthropic's semantics) double-counted the cached portion: a fully
cached 20.4K-token prompt reported `input: 20.4K, cache_new: 20.4K` — the
same 20.4K tokens counted under two different labels — instead of the
correct `input: 0, cache_read: 20.4K`.

The fix lives in `token_usage_from_aisdk()` (`crates/drift-provider/src/lib.rs`):
an `input_includes_cached` flag, set per `ProviderEnum` variant at each call
site (`generate_text`, `generate_text_with_tools`, and the streaming
`stream_arm!` macro), selects whether to subtract `cached_tokens` from the
raw `input_tokens` before storing it. `false` for `ProviderEnum::Anthropic`
(aisdk's own Anthropic wrapper); `true` for `OpenAI`, `Deepseek`, `Llama`,
and `OpenAICompatible`. The two Anthropic paths that bypass aisdk entirely
(`anthropic_native.rs`, `anthropic_compat.rs` — drift's own hand-written
Messages-API clients) were never affected, since they map the wire's
already-exclusive `input_tokens` directly with no aisdk `Usage` struct in
between.

See `token_usage_from_aisdk`'s doc comment and the
`token_usage_from_aisdk_*` tests in `crates/drift-provider/src/lib.rs` for
the exact behavior and regression coverage.
