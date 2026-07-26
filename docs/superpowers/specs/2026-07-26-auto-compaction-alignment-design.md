# Auto-Compaction Policy Alignment (Claude Code parity) — Design

**Date:** 2026-07-26
**Status:** Approved
**Supersedes:** none — additive to `2026-06-19-agent-context-compaction-design.md`, which remains
the baseline reactive (post-error) recovery path. This spec adds a proactive trigger, a
global-default + per-provider-override config layer, and an optional structured summary
template, closing the gap with Claude Code's compaction behavior.

## Goal

Drift's existing compaction (see the June 19 spec) is **reactive only**: it fires after a
provider call has already failed with a context-overflow error. Claude Code additionally
compacts **proactively**, before the hard limit is hit, using a token-usage threshold, and
produces a **structured** summary (fixed sections) rather than free prose. This spec adds both,
without removing or changing the existing reactive fallback, `/compact`, `/mark`, `/unmark`.

## Locked decisions (from review)

1. **Config layering:** global default (`DriftConfig.compaction: CompactionDefaults`, concrete
   values) + per-provider sparse override (`ProviderConfig.compaction: CompactionOverride`, all
   `Option<T>`, unset = inherit global). Resolved via `DriftConfig::resolve_compaction(provider_key)
   -> CompactionConfig` (unchanged shape, still used everywhere downstream).
2. **Summary style:** both prose and structured-template modes are kept, selectable via
   `summary_style: prose | structured` (default **structured**, since drift's primary use case is
   an engineering agent — same rationale as Claude Code). Structured template includes an
   escape hatch instruction ("omit a section if not applicable") to avoid empty-field padding on
   non-engineering sessions.
3. **Proactive trigger source of truth:** trust the **last completed turn's**
   `TokenUsage::context_total()` (already computed post each turn for `UsageUpdate`) as "current
   context occupancy" — no new tokenizer estimate of the pending outgoing request. This is
   one-turn stale but free (already computed) and matches what the client's own usage gauge
   shows.
4. **No new "proactive window size" knob.** Proactive compaction reuses `keep_recent_messages`
   (the same value the reactive path uses for round 1) rather than introducing a second window
   size — avoids config surface growth not explicitly requested.

## Config shape

```yaml
# global defaults (top-level, new)
compaction:
  enabled: true                    # reactive (post-error) recovery switch
  keep_recent_messages: 8
  max_rounds: 2
  auto_compact: true               # proactive switch
  auto_compact_threshold: 0.92     # fraction of context_window that triggers compaction
  auto_compact_warn_threshold: 0.80 # fraction that triggers an early advisory notice only
  summary_style: structured        # structured | prose

providers:
  minimax:
    type: anthropic-compatible
    compaction:
      auto_compact_threshold: 0.85   # only this key overridden; rest inherit the global block
```

```rust
// crates/drift/src/config.rs

/// Global defaults. Concrete values, same default_fn pattern as today.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CompactionDefaults {
    pub enabled: bool,
    pub keep_recent_messages: usize,
    pub max_rounds: u32,
    pub auto_compact: bool,
    pub auto_compact_threshold: f32,
    pub auto_compact_warn_threshold: f32,
    pub summary_style: SummaryStyle,
}

/// Per-provider sparse override: every field `Option`, unset = inherit global.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CompactionOverride {
    pub enabled: Option<bool>,
    pub keep_recent_messages: Option<usize>,
    pub max_rounds: Option<u32>,
    pub auto_compact: Option<bool>,
    pub auto_compact_threshold: Option<f32>,
    pub auto_compact_warn_threshold: Option<f32>,
    pub summary_style: Option<SummaryStyle>,
}

/// Resolved, concrete policy — unchanged shape, still what `ServerState`,
/// `generate_with_compaction`, `compact_once` consume.
pub struct CompactionConfig { /* same 3 fields as today + the 4 new ones, all concrete */ }

impl DriftConfig {
    pub fn resolve_compaction(&self, provider_key: &str) -> CompactionConfig { /* merge */ }
}
```

`ProviderConfig.compaction` changes type from `CompactionConfig` to `CompactionOverride`.
`DriftConfig` gains `compaction: CompactionDefaults` (`#[serde(default)]`, using the same
default-value functions as today, so an entirely absent top-level `compaction:` block resolves
to today's exact defaults for every provider — zero behavior change for existing configs).

All three call sites that today do
`cfg.providers.get(&provider_name).map(|pc| pc.compaction.clone()).unwrap_or_default()`
(`chat.rs`, `main.rs` ×2) become `cfg.resolve_compaction(&provider_name)`.

## Proactive trigger

New `Session` field (drift-core), mirroring how `token_usage` is already persisted:

```rust
/// Context-window occupancy as of the most recently completed turn
/// (`TokenUsage::context_total()`), overwritten (not accumulated) each turn.
/// Used by the proactive auto-compact check. `0` until the first turn completes.
pub last_context_tokens: u64,
```

Set inside `SessionManager::add_token_usage` (same call site that updates the cumulative
`token_usage`), by overwriting rather than summing:
`session.last_context_tokens = input + cache_read + cache_creation + output;`

In `generate_with_compaction`, **before** the first provider call of a turn:

```
session = session_manager.get_session(session_id)
if compaction.auto_compact && context_window > 0:
    ratio = session.last_context_tokens / context_window
    if ratio >= compaction.auto_compact_threshold:
        compact_once(state, session_id, compaction.keep_recent_messages, usage_sink)  # best-effort
    elif ratio >= compaction.auto_compact_warn_threshold:
        emit_context_warning_notice(session_id, ratio, usage_sink)  # advisory only, no mutation
```

Notes:
- `compact_once`'s existing "nothing to compact" (`Ok(0)`) and error paths are unchanged; a
  failed proactive compaction is swallowed (logged) and the turn proceeds with the
  uncompacted history — the existing **reactive** path remains the safety net if the turn then
  overflows anyway.
- The warning notice reuses the existing `session/update` `AgentThoughtChunk` mechanism (like
  `emit_compaction_notice`); it is advisory and emitted best-effort every turn while in the warn
  band (no de-dup state) — acceptable since it's a rare, short-lived band before compaction
  itself fires and clears it.
- `context_window == 0` (unknown) disables both the proactive check and the warning, same as
  today's `UsageUpdate` denominator behavior.

## Structured summary template

`build_summary_prompt` becomes `summary_style`-aware. `structured` mode's instruction asks for a
fixed outline instead of free prose:

```
1. Primary Request and Intent
2. Key Technical Concepts
3. Files and Code Sections (with relevant snippets)
4. Errors and Fixes
5. Problem Solving (approach and reasoning so far)
6. All user messages verbatim (so explicit asks are never lost to paraphrasing)
7. Pending Tasks
8. Current Work and Next Step

Omit a section entirely if nothing in the conversation is relevant to it.
```

`prose` mode keeps today's exact instruction. Both still produce a single prose-string summary
inserted via the existing `make_summary_messages` (`User(MARKER + summary)` /
`Assistant("Understood.")` pair) — the marker/fold/persistence machinery is unchanged.

## Testing

- **drift-core:** `add_token_usage` overwrites (not accumulates) `last_context_tokens`, and
  `token_usage.total_tokens` still accumulates as before (regression guard for the two counters
  diverging correctly).
- **config.rs:** `resolve_compaction`
  - absent `compaction:` anywhere → today's exact defaults (regression).
  - global block sets non-default values, provider has no override → provider inherits global.
  - provider overrides one field → only that field differs from global, rest inherit.
  - `auto_compact_threshold`/`warn_threshold` custom values round-trip.
- **acp_server.rs:**
  - `last_context_tokens` ratio ≥ `auto_compact_threshold` triggers `compact_once` before the
    provider call (assert history is shorter / marker present on the outgoing request).
  - ratio in the warn band (below compact threshold) emits the advisory notice and does **not**
    mutate history.
  - ratio below both thresholds: no-op (today's behavior).
  - `auto_compact: false` disables the proactive check entirely while leaving reactive
    (`enabled`) untouched.
  - `summary_style: structured` vs `prose` produce prompts containing the expected marker
    instruction ("Primary Request and Intent" vs the plain-prose instruction).

## Out of scope

- A real tokenizer-based estimate of the pending outgoing request (still trusting the prior
  turn's reported usage, per locked decision #3).
- A second "proactive window size" config knob (locked decision #4).
- Changing `/compact`, `/mark`, `/unmark` semantics.
- De-duplicating the warn-band advisory notice across turns.
