# Profile Support Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Add `--profiles p1,p2,...` CLI option that merges named environment profiles (HTTP proxy, env vars) and applies them to provider connections.

**Architecture:** Two new types in config (`ProfileConfig` + `resolve_profiles`), proxy fields threaded through `DriftProviderConfig` → `AnthropicCompatClient` → `reqwest::ClientBuilder`, and a 6-line wiring block repeated across three entry points (`acp`, `chat`, `run`).

**Tech Stack:** Rust, `serde_yaml`, `reqwest 0.12`, `clap`

## Global Constraints

- Profiles MUST NOT override provider fields (`base_url`, `api_key`, `model`, `type`).
- `--profiles` absent → no profile applied (backward compatible).
- Unknown profile name → startup error (fail-fast).
- All commits use `-S -s` signing.

---

### Task 1: Config layer — ProfileConfig + resolve_profiles + tests

**Files:**
- Modify: `crates/drift/src/config.rs` (after line 130, after `ProviderConfig`; after line 376, inside `impl DriftConfig`)

**Interfaces:**
- Produces: `ProfileConfig { http_proxy, https_proxy, env }` (public, derive Clone, Default, Serialize, Deserialize)
- Produces: `DriftConfig.profiles: HashMap<String, ProfileConfig>` (serde default)
- Produces: `DriftConfig::resolve_profiles(&self, names: &[String]) -> Result<(Option<String>, Option<String>, HashMap<String, String>), String>`

- [ ] **Step 1: Add ProfileConfig struct and DriftConfig.profiles field**

After `ProviderConfig` impl block (after line 196), add:

```rust
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ProfileConfig {
    /// HTTP proxy URL passed to reqwest::Proxy::http() at client-creation time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub http_proxy: Option<String>,

    /// HTTPS proxy URL passed to reqwest::Proxy::https() at client-creation time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub https_proxy: Option<String>,

    /// Arbitrary environment variables set before the provider client is
    /// created. Subprocesses (shell_exec) inherit these naturally.
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub env: HashMap<String, String>,
}
```

Inside `DriftConfig` (after `pub providers: HashMap<String, ProviderConfig>`, around line 42), add:

```rust
    /// Named profiles for environment-level configuration (proxy, env vars).
    /// Applied via --profiles CLI flag; merged left-to-right.
    #[serde(default)]
    pub profiles: HashMap<String, ProfileConfig>,
```

- [ ] **Step 2: Add resolve_profiles method**

Inside `impl DriftConfig` (after `resolve_base_url`, after line 381), add:

```rust
    /// Resolve --profiles p1,p2,... into merged proxy URLs and env vars.
    /// Returns (http_proxy, https_proxy, merged_env).
    /// Profiles merge left-to-right: later wins on field collision.
    pub fn resolve_profiles(
        &self,
        names: &[String],
    ) -> Result<(Option<String>, Option<String>, HashMap<String, String>), String> {
        let mut http_proxy: Option<String> = None;
        let mut https_proxy: Option<String> = None;
        let mut merged_env = HashMap::new();
        for name in names {
            let p = self
                .profiles
                .get(name)
                .ok_or_else(|| format!("profile {name:?} not found in config"))?;
            if p.http_proxy.is_some() {
                http_proxy = p.http_proxy.clone();
            }
            if p.https_proxy.is_some() {
                https_proxy = p.https_proxy.clone();
            }
            merged_env.extend(p.env.clone());
        }
        Ok((http_proxy, https_proxy, merged_env))
    }
```

- [ ] **Step 3: Write unit tests**

Add to the `#[cfg(test)] mod tests` block at the bottom of `config.rs`:

```rust
    #[test]
    fn test_profile_config_parse_full() {
        let yaml = r#"
profiles:
  cn:
    http_proxy: "http://127.0.0.1:7890"
    https_proxy: "http://127.0.0.1:7890"
    env:
      NO_PROXY: "localhost"
"#;
        let cfg: DriftConfig = serde_yaml::from_str(yaml).unwrap();
        let p = cfg.profiles.get("cn").unwrap();
        assert_eq!(p.http_proxy.as_deref(), Some("http://127.0.0.1:7890"));
        assert_eq!(p.https_proxy.as_deref(), Some("http://127.0.0.1:7890"));
        assert_eq!(p.env.get("NO_PROXY").map(|s| s.as_str()), Some("localhost"));
    }

    #[test]
    fn test_profile_config_parse_empty() {
        let yaml = "profiles:\n  cn: {}\n";
        let cfg: DriftConfig = serde_yaml::from_str(yaml).unwrap();
        let p = cfg.profiles.get("cn").unwrap();
        assert!(p.http_proxy.is_none());
        assert!(p.https_proxy.is_none());
        assert!(p.env.is_empty());
    }

    #[test]
    fn test_profile_config_parse_partial() {
        let yaml = r#"
profiles:
  cn:
    http_proxy: "http://127.0.0.1:8080"
"#;
        let cfg: DriftConfig = serde_yaml::from_str(yaml).unwrap();
        let p = cfg.profiles.get("cn").unwrap();
        assert_eq!(p.http_proxy.as_deref(), Some("http://127.0.0.1:8080"));
        assert!(p.https_proxy.is_none());
    }

    #[test]
    fn test_resolve_profiles_single() {
        let yaml = r#"
profiles:
  cn:
    http_proxy: "http://127.0.0.1:7890"
    env:
      FOO: "bar"
"#;
        let cfg: DriftConfig = serde_yaml::from_str(yaml).unwrap();
        let (hp, hsp, env) = cfg
            .resolve_profiles(&["cn".into()])
            .expect("should resolve");
        assert_eq!(hp.as_deref(), Some("http://127.0.0.1:7890"));
        assert!(hsp.is_none());
        assert_eq!(env.get("FOO").map(|s| s.as_str()), Some("bar"));
    }

    #[test]
    fn test_resolve_profiles_merge_override() {
        let yaml = r#"
profiles:
  a:
    http_proxy: "http://a:1111"
    env:
      KEY: "from-a"
  b:
    http_proxy: "http://b:2222"
    env:
      KEY: "from-b"
      EXTRA: "from-b-too"
"#;
        let cfg: DriftConfig = serde_yaml::from_str(yaml).unwrap();
        let (hp, _hsp, env) = cfg
            .resolve_profiles(&["a".into(), "b".into()])
            .expect("should resolve");
        // b wins (later in list)
        assert_eq!(hp.as_deref(), Some("http://b:2222"));
        assert_eq!(env.get("KEY").map(|s| s.as_str()), Some("from-b"));
        assert_eq!(env.get("EXTRA").map(|s| s.as_str()), Some("from-b-too"));
    }

    #[test]
    fn test_resolve_profiles_unknown_error() {
        let cfg = DriftConfig::default();
        let err = cfg
            .resolve_profiles(&["nonexistent".into()])
            .expect_err("should fail");
        assert!(err.contains("nonexistent"), "got: {err}");
    }

    #[test]
    fn test_resolve_profiles_empty_input() {
        let cfg = DriftConfig::default();
        let (hp, hsp, env) = cfg.resolve_profiles(&[]).expect("empty ok");
        assert!(hp.is_none());
        assert!(hsp.is_none());
        assert!(env.is_empty());
    }

    #[test]
    fn test_no_profiles_section_defaults_to_empty_map() {
        let cfg = DriftConfig::default();
        assert!(cfg.profiles.is_empty());
    }
```

- [ ] **Step 4: Run config tests**

```bash
cd crates/drift && cargo test config::tests::test_profile --no-fail-fast
```

Expected: all profile tests FAIL (struct not yet defined if tests written first, or PASS if struct+impl added first).

- [ ] **Step 5: Compile check**

```bash
cd crates/drift && cargo check
```

Expected: PASS (no warnings).

- [ ] **Step 6: Commit**

```bash
git add crates/drift/src/config.rs
git commit -S -s -m "feat: add ProfileConfig and resolve_profiles to DriftConfig"
```

---

### Task 2: Provider crate — proxy threading through AnthropicCompatClient + DriftProviderConfig

**Files:**
- Modify: `crates/drift-provider/src/lib.rs` (near line 514: `DriftProviderConfig` struct; after line 565: builder methods)
- Modify: `crates/drift-provider/src/anthropic_compat.rs` (near line 148: struct + `new()`; lines 185, 228, 435: replace `reqwest::Client::new()`)

> **IMPORTANT:** After finishing the subagent task, call `subagentdone` with your `process_id` (`echo $PPID`) and a summary of what was completed.

**Interfaces:**
- Consumes: `ProfileConfig` (only the *concept* — no Rust-level import needed in the provider crate; the proxy URLs arrive as `Option<String>` on `DriftProviderConfig`)
- Produces: `DriftProviderConfig.with_http_proxy(url)` and `.with_https_proxy(url)` builder methods
- Produces: `AnthropicCompatClient` gains `http_proxy: Option<String>`, `https_proxy: Option<String>` fields and `with_http_proxy` / `with_https_proxy` builder methods

- [ ] **Step 1: Add proxy fields to DriftProviderConfig**

In `crates/drift-provider/src/lib.rs`, inside `pub struct DriftProviderConfig` (near line 514), after the `flatten_tool_messages` field, add:

```rust
    /// Optional HTTP proxy URL. When set, reqwest clients are configured with
    /// `Proxy::http(url)`. Applied from the active profile at startup.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub http_proxy: Option<String>,

    /// Optional HTTPS proxy URL. When set, reqwest clients are configured with
    /// `Proxy::https(url)`. Applied from the active profile at startup.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub https_proxy: Option<String>,
```

Also add them to `DriftProviderConfig::new()` (near line 565): set both to `None`.

- [ ] **Step 2: Add builder methods to DriftProviderConfig**

After `with_flatten_tool_messages` (after line 624), add:

```rust
    /// Sets an HTTP proxy URL for the reqwest client (from profile).
    pub fn with_http_proxy(mut self, url: impl Into<String>) -> Self {
        self.http_proxy = Some(url.into());
        self
    }

    /// Sets an HTTPS proxy URL for the reqwest client (from profile).
    pub fn with_https_proxy(mut self, url: impl Into<String>) -> Self {
        self.https_proxy = Some(url.into());
        self
    }
```

- [ ] **Step 3: Add proxy fields to AnthropicCompatClient**

In `crates/drift-provider/src/anthropic_compat.rs`, inside `pub(crate) struct AnthropicCompatClient` (near line 148), after `flatten_tool_messages`:

```rust
    /// Optional HTTP proxy URL for reqwest.
    pub http_proxy: Option<String>,
    /// Optional HTTPS proxy URL for reqwest.
    pub https_proxy: Option<String>,
```

In `AnthropicCompatClient::new()` (near line 165), add `http_proxy: None, https_proxy: None` to the struct literal.

After `new()`, add:

```rust
    pub fn with_http_proxy(mut self, url: String) -> Self {
        self.http_proxy = Some(url);
        self
    }

    pub fn with_https_proxy(mut self, url: String) -> Self {
        self.https_proxy = Some(url);
        self
    }
```

- [ ] **Step 4: Build a helper to construct reqwest::Client with proxy**

Add a private method on `AnthropicCompatClient`:

```rust
    /// Builds a reqwest::Client with proxy configuration from profile fields.
    fn build_http_client(&self) -> DriftProviderResult<reqwest::Client> {
        let mut builder = reqwest::Client::builder();
        if let Some(ref url) = self.http_proxy {
            let proxy = reqwest::Proxy::http(url).map_err(|e| {
                DriftProviderError::InitializationError(format!("bad http_proxy URL: {e}"))
            })?;
            builder = builder.proxy(proxy);
        }
        if let Some(ref url) = self.https_proxy {
            let proxy = reqwest::Proxy::https(url).map_err(|e| {
                DriftProviderError::InitializationError(format!("bad https_proxy URL: {e}"))
            })?;
            builder = builder.proxy(proxy);
        }
        builder.build().map_err(|e| {
            DriftProviderError::InitializationError(format!(
                "failed to build HTTP client: {e}"
            ))
        })
    }
```

- [ ] **Step 5: Replace all reqwest::Client::new() with build_http_client()**

Three sites in `anthropic_compat.rs`:

Line 185 (`generate_text`):
```rust
// BEFORE:
let client = reqwest::Client::new();
// AFTER:
let client = self.build_http_client()?;
```

Line 228 (`stream_text`):
```rust
// BEFORE:
let client = reqwest::Client::new();
// AFTER:
let client = self.build_http_client()?;
```

Line 435 (`generate_text_with_tools_streaming`):
```rust
// BEFORE:
let client = reqwest::Client::new();
// AFTER:
let client = self.build_http_client()?;
```

- [ ] **Step 6: Thread proxy from DriftProviderConfig into AnthropicCompatClient**

In `crates/drift-provider/src/lib.rs`, find `create_anthropic_compatible_provider()` (near line 815). After the `.with_flatten_tool_messages(...)` line, add:

```rust
        let mut client = AnthropicCompatClient::new(base_url, api_key, config.model.clone())
            .with_flatten_tool_messages(config.flatten_tool_messages);
        if let Some(ref url) = config.http_proxy {
            client = client.with_http_proxy(url.clone());
        }
        if let Some(ref url) = config.https_proxy {
            client = client.with_https_proxy(url.clone());
        }
        Ok(ProviderEnum::AnthropicCompatible(client))
```

- [ ] **Step 7: Write unit test for build_http_client**

Add to the tests at the bottom of `anthropic_compat.rs`:

```rust
    #[test]
    fn test_build_http_client_no_proxy() {
        let client = AnthropicCompatClient::new(
            "https://api.example.com".into(),
            "sk-test".into(),
            "model".into(),
        );
        let result = client.build_http_client();
        assert!(result.is_ok(), "client without proxy should build: {:?}", result.err());
    }

    #[test]
    fn test_build_http_client_with_http_proxy() {
        let client = AnthropicCompatClient::new(
            "https://api.example.com".into(),
            "sk-test".into(),
            "model".into(),
        )
        .with_http_proxy("http://127.0.0.1:7890".into());
        let result = client.build_http_client();
        assert!(result.is_ok(), "client with proxy should build: {:?}", result.err());
    }

    #[test]
    fn test_build_http_client_with_invalid_proxy_url() {
        let client = AnthropicCompatClient::new(
            "https://api.example.com".into(),
            "sk-test".into(),
            "model".into(),
        )
        .with_http_proxy("not-a-valid-url!!!".into());
        let err = client.build_http_client().expect_err("should fail on bad URL");
        let msg = format!("{err}");
        assert!(msg.contains("bad http_proxy") || msg.contains("builder error"),
            "expected proxy error, got: {msg}");
    }
```

- [ ] **Step 8: Run provider tests**

```bash
cd crates/drift-provider && cargo test
```

Expected: all tests PASS. Focus on `test_build_http_client_*` and existing tests must not regress.

- [ ] **Step 9: Commit**

```bash
git add crates/drift-provider/src/lib.rs crates/drift-provider/src/anthropic_compat.rs
git commit -S -s -m "feat: thread HTTP proxy from profile into AnthropicCompatClient via reqwest::ClientBuilder"
```

---

### Task 3: CLI + wiring — AcpArgs --profiles flag + apply in acp/chat/run

**Files:**
- Modify: `crates/drift/src/main.rs` (near line 182: `AcpArgs`; near line 427: acp path; near line 592: bare drift path)
- Modify: `crates/drift/src/chat.rs` (near line 42: wiring point)
- Modify: `crates/drift/src/run.rs` (near line 344: wiring point)

> **IMPORTANT:** After finishing the subagent task, call `subagentdone` with your `process_id` (`echo $PPID`) and a summary of what was completed.

**Interfaces:**
- Consumes: `DriftConfig.profiles`, `DriftConfig::resolve_profiles(&[String]) -> Result<...>`
- Consumes: `DriftProviderConfig::with_http_proxy(url)` and `::with_https_proxy(url)`
- Produces: `AcpArgs.profiles: Vec<String>` (CLI arg, short `-P`, long `--profiles`, comma-delimited)

- [ ] **Step 1: Add --profiles to AcpArgs**

In `crates/drift/src/main.rs`, inside `pub(crate) struct AcpArgs` (near line 182), after the `--cwd` field, add:

```rust
    /// Comma-separated profile names from config (~/.drift/config.yaml) to
    /// activate. Profiles supply environment-level configuration (HTTP proxy,
    /// env vars) that complements — but never overrides — the provider config.
    /// Merged left-to-right; later profiles win on field collisions.
    #[arg(long = "profiles", short = 'P', value_delimiter = ',')]
    profiles: Vec<String>,
```

- [ ] **Step 2: Wire profiles in ACP server path (main.rs, ~line 427)**

After `DriftConfig::load()?` and before the provider builder, insert this block (the exact location is after `let stream = args.stream || cfg.stream;`):

```rust
    // Apply profiles before building the provider client (env vars must be set
    // before reqwest::ClientBuilder reads them).
    let (profile_http_proxy, profile_https_proxy, profile_env) =
        cfg.resolve_profiles(&args.profiles)?;
    for (k, v) in &profile_env {
        std::env::set_var(k, v);
    }
```

Then, in the `provider_config` builder chain (after `.with_base_url(url)`), add:

```rust
    if let Some(ref url) = profile_http_proxy {
        provider_config = provider_config.with_http_proxy(url);
    }
    if let Some(ref url) = profile_https_proxy {
        provider_config = provider_config.with_https_proxy(url);
    }
```

This wiring is identical for the second ACP path (the bare `drift` entry, near line 592).

- [ ] **Step 3: Wire profiles in chat mode (chat.rs, ~line 42)**

Same pattern — after `DriftConfig::load()?`, insert:

```rust
    let (profile_http_proxy, profile_https_proxy, profile_env) =
        cfg.resolve_profiles(&args.profiles)?;
    for (k, v) in &profile_env {
        std::env::set_var(k, v);
    }
```

And add proxy builder calls on the `provider_config` chain.

- [ ] **Step 4: Wire profiles in script mode (run.rs, ~line 344)**

Same pattern — after `DriftConfig::load()?`, insert:

```rust
    let (profile_http_proxy, profile_https_proxy, profile_env) =
        cfg.resolve_profiles(&args.profiles)?;
    for (k, v) in &profile_env {
        std::env::set_var(k, v);
    }
```

And add proxy builder calls on the `provider_builder` chain.

- [ ] **Step 5: Compile check**

```bash
cargo check 2>&1
```

Expected: PASS (no errors, no warnings).

- [ ] **Step 6: Run full test suite**

```bash
cargo test --no-fail-fast 2>&1
```

Expected: all existing tests PASS (no regressions).

- [ ] **Step 7: Smoke test — valid profile**

Create a temporary config:

```bash
TEST_CFG=$(mktemp -d)/config.yaml
mkdir -p $(dirname $TEST_CFG)
cat > $TEST_CFG << 'EOF'
profiles:
  test:
    http_proxy: "http://127.0.0.1:9999"
    env:
      DRIFT_SMOKE_TEST: "1"
EOF
HOME=$(dirname $(dirname $TEST_CFG)) cargo run -- chat --profiles test --no-session-persistence -p kimi --help
```

Expected: drift starts and shows `--help` output (profile loads without error).

- [ ] **Step 8: Smoke test — unknown profile**

```bash
HOME=$(dirname $(dirname $TEST_CFG)) cargo run -- chat --profiles nonexistent --no-session-persistence -p kimi 2>&1; echo "EXIT: $?"
```

Expected: non-zero exit, error message contains "nonexistent" and "not found".

- [ ] **Step 9: Commit**

```bash
git add crates/drift/src/main.rs crates/drift/src/chat.rs crates/drift/src/run.rs
git commit -S -s -m "feat: add --profiles CLI flag and wire through acp/chat/run entry points"
```

