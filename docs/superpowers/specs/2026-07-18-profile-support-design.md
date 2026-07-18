# Profile Support — Design Spec

## Goal

Add `--profiles p1,p2,...` CLI option so users can bundle environment-level
configuration (HTTP proxy settings, custom env vars) into named profiles and
apply them to provider connections at startup — without touching provider configs.

## Motivation

- **HTTP proxy is the primary driver.** Users behind firewalls or using mirror
  proxies (e.g. `http://127.0.0.1:7890`) need a way to route LLM API traffic
  through a proxy. Setting env vars before launch is fragile and implicit.
- **Future extensibility.** Profiles may grow new fields (CA cert paths, custom
  DNS resolvers, concurrency limits) — but they must **never** override
  provider-level fields (`base_url`, `api_key`, `model`, `type`). Profile ↔
  provider is a strict complement relationship.
- **Precedent.** `--provider kimi` picks a named provider block; `--profiles
  cn` should work the same way for environment config.

## Non-Goals

- Profiles do NOT modify provider configuration (no `base_url` / `api_key` /
  `model` override).
- Profiles are per-**process**, not per-session (drift's ACP server uses one
  provider per process; if per-session profiles are ever needed, that's a
  separate design).
- No subtractive/unset semantics — adding a profile only adds, never removes.

## Config Shape

```yaml
# ~/.drift/config.yaml
profiles:
  cn:
    http_proxy: "http://127.0.0.1:7890"
    https_proxy: "http://127.0.0.1:7890"
    env:
      NO_PROXY: "localhost,127.0.0.1,.internal"

  work:
    http_proxy: "http://proxy.corp.com:8080"
    env:
      CURL_CA_BUNDLE: /etc/corp-ca.pem
```

### ProfileConfig struct

```rust
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ProfileConfig {
    /// HTTP proxy URL passed to reqwest::Proxy::http().
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub http_proxy: Option<String>,

    /// HTTPS proxy URL passed to reqwest::Proxy::https().
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub https_proxy: Option<String>,

    /// Arbitrary environment variables set before the provider client is
    /// created. Subprocesses (shell_exec) inherit these naturally.
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub env: HashMap<String, String>,
}
```

### DriftConfig additions

```rust
/// Named profiles for environment-level configuration.
#[serde(default)]
pub profiles: HashMap<String, ProfileConfig>,

/// Resolves --profiles p1,p2 into merged proxy URLs and env vars.
/// Returns (http_proxy, https_proxy, merged_env).
pub fn resolve_profiles(
    &self,
    cli_profiles: &[String],
) -> Result<(Option<String>, Option<String>, HashMap<String, String>), String> {
    let mut http_proxy = None;
    let mut https_proxy = None;
    let mut merged_env = HashMap::new();
    for name in cli_profiles {
        let p = self.profiles.get(name)
            .ok_or_else(|| format!("profile {:?} not found in config", name))?;
        if p.http_proxy.is_some() { http_proxy = p.http_proxy.clone(); }
        if p.https_proxy.is_some() { https_proxy = p.https_proxy.clone(); }
        merged_env.extend(p.env.clone());
    }
    Ok((http_proxy, https_proxy, merged_env))
}
```

## CLI

```rust
// In AcpArgs (shared by acp / chat / run / bare drift):
#[arg(long = "profiles", short = 'P', value_delimiter = ',')]
profiles: Vec<String>,
```

Examples:
```
drift chat --profiles cn
drift chat --profiles cn,extra
drift acp -p kimi --profiles cn
```

## Merge Semantics

- Profiles are enumerated in `--profiles` order.
- Merged left-to-right — later profile wins when a field is set in both.
- Unknown profile name → startup error; drift refuses to start (fail-fast:
  a typo in `--profiles cn` should not silently bypass the proxy).
- `--profiles` absent → no profile applied (backward compatible).

## Data Flow: Proxy → reqwest

The critical problem: `reqwest::Client::new()` does **not** auto-detect proxy
env vars. If we only set `HTTP_PROXY` via `std::env::set_var`, the LLM API
traffic ignores it.

**Solution:** Thread proxy URLs into `AnthropicCompatClient` and configure
`reqwest::ClientBuilder` explicitly.

### AnthropicCompatClient changes

```rust
pub(crate) struct AnthropicCompatClient {
    // ... existing fields ...
    pub http_proxy: Option<String>,
    pub https_proxy: Option<String>,
}

impl AnthropicCompatClient {
    pub fn with_http_proxy(mut self, url: String) -> Self {
        self.http_proxy = Some(url);
        self
    }
    pub fn with_https_proxy(mut self, url: String) -> Self {
        self.https_proxy = Some(url);
        self
    }
}
```

Each `reqwest::Client::new()` site (3 in `anthropic_compat.rs`) becomes:

```rust
let mut builder = reqwest::Client::builder();
if let Some(ref url) = self.http_proxy {
    let proxy = reqwest::Proxy::http(url).map_err(|e|
        DriftProviderError::InitializationError(format!("bad http_proxy: {e}")))?;
    builder = builder.proxy(proxy);
}
if let Some(ref url) = self.https_proxy {
    let proxy = reqwest::Proxy::https(url).map_err(|e|
        DriftProviderError::InitializationError(format!("bad https_proxy: {e}")))?;
    builder = builder.proxy(proxy);
}
let client = builder.build().map_err(|e|
    DriftProviderError::InitializationError(format!("client build: {e}")))?;
```

### DriftProviderConfig builder additions

```rust
pub fn with_http_proxy(mut self, url: impl Into<String>) -> Self {
    self.http_proxy = Some(url.into());
    self
}
pub fn with_https_proxy(mut self, url: impl Into<String>) -> Self {
    self.https_proxy = Some(url.into());
    self
}
```

## Data Flow: env → Process

For the `env` map, `std::env::set_var` is called at startup before any
provider client is created. This is safe because:

1. Drift is single-threaded at startup (tokio runtime hasn't started).
2. `shell_exec` subprocesses inherit the process env, so tools see the vars.
3. `aisdk` providers (OpenAI, Anthropic, Deepseek via aisdk.rs) also pick up
   proxy from env if aisdk's internal reqwest client respects them — but that
   path is NOT explicitly configured; the profile `env` map is primarily for
   child-process use cases.

## Application Sites

All three entry points apply profiles identically:

| Entry | File | Location |
|-------|------|----------|
| ACP server | `main.rs` (acp path) | After `DriftConfig::load()`, before `DriftProviderConfig` builder |
| Chat mode | `chat.rs` | Same pattern |
| Script run | `run.rs` | Same pattern |

Each does:
```rust
let (http_proxy, https_proxy, env) = cfg.resolve_profiles(&args.profiles)?;
for (k, v) in &env {
    std::env::set_var(k, v);
}
// Then pass http_proxy / https_proxy to DriftProviderConfig builder
```

## Error Handling

| Scenario | Behavior |
|----------|----------|
| Unknown profile name | `Err("profile 'x' not found in config")` at startup |
| Invalid proxy URL | `DriftProviderError::InitializationError` when building reqwest client |
| Profile present but empty fields | No-op (no proxy configured, no env set) |
| env key collides with existing var | Overwrites (user intent wins) |

## Tests

### Unit (config.rs)

- `ProfileConfig` parse: all fields populated
- `ProfileConfig` parse: empty profile (no fields)
- `ProfileConfig` parse: partial profile (only http_proxy, no env)
- `resolve_profiles`: single profile → single result
- `resolve_profiles`: two profiles, left→right override (http_proxy from second wins)
- `resolve_profiles`: two profiles, env merge (both keys present)
- `resolve_profiles`: unknown profile → error

### Unit (anthropic_compat.rs)

- Client configured with http_proxy creates reqwest::Client successfully
- Client with invalid proxy URL → InitializationError
- Client without proxy → no proxy on ClientBuilder (smoke test)

### Integration

- `drift chat --profiles test-proxy` with a valid config → starts without error
- `drift chat --profiles nonexistent` → prints clear error message
