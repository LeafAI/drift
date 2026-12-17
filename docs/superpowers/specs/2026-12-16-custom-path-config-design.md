# Custom PATH Configuration — Design Spec

## Goal

Allow users to customize `PATH` in `~/.drift/config.yaml` (`DriftConfig`) so `drift` subprocesses—`shell_exec`, `script_exec`, hooks, stdio MCP servers, and `!command` shell escapes—find user-installed toolchains (e.g. `~/.cargo/bin`, `~/.local/bin`, `~/.bun/bin`, Homebrew, `nvm`/`mise`/`go/bin`) even when `drift` runs under a stripped service environment (`launchd`, `systemd`, or `drift worker`).

## Motivation

- **Service environments strip `PATH`.** `packaging/macos/com.leafai.drift.plist` hardcodes `/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin`, and `drift worker` (`crates/drift/src/worker/env.rs`) falls back to `DEFAULT_PATH` (`/usr/local/bin:/usr/bin:/bin`).
- **`ProfileConfig.env` is insufficient.** `profiles.<name>.env` only supports full key-value replacement, requires selecting a profile, is not applied in `worker/serve.rs`, and mutates global process state via `unsafe { std::env::set_var(...) }`.
- **Rust 2024 safety.** Avoid `std::env::set_var` in new code; pass resolved `PATH` explicitly to spawned child processes.

## Non-Goals

- Arbitrary global `env:` map in `DriftConfig` (profiles already cover proxy/env overrides).
- Changing `worker/env.rs`'s `clean_env` allow-list or `DEFAULT_PATH`.
- Subtractive/filter semantics on inherited `PATH` entries.

## Config Shape

```yaml
# ~/.drift/config.yaml

# Shorthand: list of directories prepended to inherited PATH
path:
  - ~/.cargo/bin
  - ~/.local/bin
  - /opt/homebrew/opt/llvm/bin
```

```yaml
# Structured form: prepend, append, or replace
path:
  prepend:
    - ~/.cargo/bin
    - ~/.local/bin
  append:
    - /usr/local/go/bin
```

```yaml
# Full replacement (ignores inherited PATH)
path:
  replace:
    - ~/.cargo/bin
    - /usr/local/bin
    - /usr/bin
    - /bin
```

### Rust Types (`crates/drift/src/config.rs`)

```rust
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum PathConfig {
    /// Shorthand list: treated as `prepend`.
    Prepend(Vec<String>),
    /// Explicit prepend / append / replace controls.
    Structured(PathConfigStructured),
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PathConfigStructured {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub prepend: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub append: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replace: Option<Vec<String>>,
}
```

### Validation & Expansion

1. **Mutually exclusive `replace`**: In `DriftConfig::load_from` (or `PathConfig::validate`), reject a `Structured` config that sets both `replace` and `prepend`/`append`? Or log a clear error on parse/validation? Wait: `replace` + `prepend`/`append` is ambiguous, so rejecting `replace` combined with non-empty `prepend`/`append` at config load time prevents silent surprises.
2. **Tilde & `$HOME` expansion**:
   - Leading `~/` or `~` expands using `std::env::var_os("HOME")` (falling back to `dirs::home_dir()`). Using `HOME` first ensures `drift worker` (which sets `HOME` to the user's volume) resolves `~/` inside the volume.
   - Leading `$HOME/` or `${HOME}/` expands identically.
3. **Deduplication & joining**:
   - Split inherited `PATH` with `std::env::split_paths`.
   - Assemble `[prepend..., base..., append...]` (or `[replace...]`), drop empty entries, and deduplicate preserving first-occurrence order so `prepend` entries always win.
   - Join with `std::env::join_paths` (using `:` on Unix and `;` on Windows).
4. **Non-fatal missing directory warnings**: Log `tracing::warn!` if a configured directory does not exist on disk or is relative, without failing startup.

## Precedence

1. Base `PATH` from the process environment (or empty if `replace` is set).
2. `DriftConfig.path` (`prepend` / `append` / `replace`).
3. If an active `ProfileConfig.env` sets `PATH`, it overrides `DriftConfig.path`? Wait: if `ProfileConfig` is applied via `std::env::set_var("PATH", ...)` before `resolve_path`, then `DriftConfig.path` would prepend/append on top of profile `PATH`, OR if `DriftConfig::resolve_path` is called with the profile-adjusted `PATH`, `prepend`/`append` still work cleanly. If a profile sets `PATH`, `DriftConfig.path` prepending/appending around it (or `replace` overriding) is predictable and consistent.

## Subprocess Propagation

Pass `path_override: Option<OsString>` (or `Option<String>`) via `SessionContext` (`crates/drift-core/src/lib.rs`) and `AcpServer` / `McpClientManager`:

1. **`ShellExecTool`** (`crates/drift-tools/src/tools/shell.rs`): set `cmd.env("PATH", path)` when `ctx.path_override` is `Some`.
2. **`ScriptExecTool`** (`crates/drift-tools/src/tools/script.rs`): pass `ctx.path_override` into the script execution environment if supported, or check `drift-script-stdlib`.
3. **`HooksEngine`** (`crates/drift-tools/src/hooks_engine.rs`): pass `path_override` into `HooksEngine` / `run_one_hook` and set `cmd.env("PATH", path)`.
4. **`McpClientManager`** (`crates/drift-tools/src/mcp_client.rs`): set `cmd.env("PATH", path)` before applying per-server `McpServerConfig.env` (so server-level `env.PATH` still wins).
5. **Shell escapes** (`crates/drift/src/shell_escape.rs`, `crates/drift/src/chat.rs`): set `cmd.env("PATH", path)` for `!command` escapes.

## Multi-User Worker Compatibility

In `drift worker` (`crates/drift/src/worker/mod.rs`), `ready.config` is loaded in `prepare_everything()` (stage 2, after `clean_env` re-exec) and passed to `build_acp_server(&cli, &ready.config, true)` in `worker/serve.rs`. Threading `path_override` from `DriftConfig` into `SessionContext`, `McpClientManager`, `HooksEngine`, and `run_shell_escape_acp` works automatically in worker mode without modifying `clean_env`.
