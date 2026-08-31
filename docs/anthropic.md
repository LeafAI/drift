# Anthropic Native Provider Reference

## Auth Type: Automatic Detection

`provider_type: anthropic` (and `anthropic-compatible`) support two auth
schemes: `api-key` (`x-api-key` header, the default) and `bearer`
(`Authorization: Bearer <token>`, required for OAuth access tokens).

Setting `auth_type` explicitly in `~/.drift/config.yaml` always works and
always wins. When `auth_type` is left unset, drift auto-detects it from the
shape of `api_key`: a value prefixed `sk-ant-oat` (Anthropic's documented
OAuth access token prefix, as issued by the Claude Code login flow /
`claude setup-token`) selects `bearer` automatically; anything else (a
standard `sk-ant-api...` key, or any other value) keeps the `api-key`
default. This means:

```yaml
providers:
  anthropic:
    type: anthropic
    model: claude-sonnet-4-5
    api_key: sk-ant-oat01-...   # auth_type omitted -- auto-detected as bearer
```

works without also specifying `auth_type: bearer`. To force one scheme
regardless of the key's shape (e.g. a non-Anthropic-issued bearer token, or
to rule out detection while debugging), set `auth_type` explicitly.

## 429 Root Cause: HTTP/2 Required

Sonnet-5 via OAuth bearer token requires **HTTP/2**. Requests over HTTP/1.1 return 429.
reqwest uses HTTP/2 by default via ALPN negotiation — no code changes needed.

## Proven: NOT the cause of 429

| Suspect | Evidence |
|---------|----------|
| Body size | 457B minimal body works with Sonnet-5 |
| Missing body fields | 457B request has none of thinking/metadata/output_config/context_management/diagnostics |
| cache_control ttl/scope | 457B request has no cache_control at all |
| Tool schemas | 457B request has empty tools array |
| System prompt length | 57B works ("You are Claude Code...") |
| Headers | Drift's 6 original headers also work via curl |

## Beta Features

### Base (all models)
```
oauth-2025-04-20
interleaved-thinking-2025-05-14
redact-thinking-2026-02-12
thinking-token-count-2026-05-13
context-management-2025-06-27
prompt-caching-scope-2026-01-05
advisor-tool-2026-03-01
cache-diagnosis-2026-04-07
```

### Sonnet-5 only
```
claude-code-20250219
mid-conversation-system-2026-04-07
advanced-tool-use-2025-11-20
effort-2025-11-24
extended-cache-ttl-2025-04-11
```

### Haiku-4-5 only
```
structured-outputs-2025-12-15
```

## Claude Code Simulation Headers

```
X-Stainless-Timeout: 600
X-App: cli
User-Agent: claude-cli/2.1.217 (external, cli)
X-Stainless-Retry-Count: 0
X-Stainless-Runtime-Version: v26.3.0
Content-Type: application/json
X-Stainless-Os: MacOS
Anthropic-Dangerous-Direct-Browser-Access: true
X-Stainless-Arch: arm64
X-Stainless-Lang: js
X-Stainless-Package-Version: 0.94.0
Accept: application/json
X-Stainless-Runtime: node
```

## Implementation

- Beta features split by model: `ANTHROPIC_BETA_BASE` + model-specific, selected via `anthropic_beta_for_model()`
- All 13 Claude Code simulation headers added to `add_headers()`
- Warmup/gate-probe logic removed (body size irrelevant, simplest request works)
