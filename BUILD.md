# Building `drift`

This guide covers prerequisites, Cargo feature flags, build/install commands, build-time environment variables, and running tests for the `drift` workspace.

## Prerequisites

- **Rust toolchain (Edition 2024)**: `rustc` and `cargo` supporting `edition = "2024"` and `resolver = "3"`.
- **Git**: Required for fetching workspace git dependencies and for embedding `DRIFT_GIT_SHA` at build time (falls back to `unknown` if unavailable).
- **Bun** *(only for `--features web`)*: Install from [bun.sh](https://bun.sh) if you want to bundle and embed the browser UI from `crates/drift-web/ui` (not needed for default builds or if `DRIFT_WEB_PREBUILT_DIST` is set).
- **Chrome / Chromium** *(runtime, for `headless-browser`)*: Required at runtime when using `web_fetch` with `headless: true`.
- **`cargo-deb`** *(optional)*: Required only if packaging a `.deb` archive.

---

## Cargo Features

### Binary Crate (`drift` in `crates/drift/Cargo.toml`)

`default = ["chat", "headless-browser"]`

| Feature | Default | Description |
| --- | --- | --- |
| `chat` | **On** | Enables interactive terminal chat (`drift chat`, default when stdin is a TTY) via `rustyline`. Omit with `--no-default-features` for ACP-only or non-TTY deployments. |
| `headless-browser` | **On** | Enables `web_fetch`'s `headless: true` mode via `headless_chrome` (launches Chrome/Chromium over CDP to render JS-heavy pages). Can be omitted in sandboxed environments where subprocess browser launching is disallowed. |
| `web` | Off | Enables `drift-web/embed`, bundling and pre-gzipping the React UI (`crates/drift-web/ui`) into the binary and serving it at `GET /`. Requires `bun` (or `DRIFT_WEB_PREBUILT_DIST`) at build time. |
| `web-auth` | Off | Enables cookie-session authentication (`web.auth.users` in `config.yaml`, `POST /auth/login`, `POST /auth/logout`, and `drift auth hash-password`). Builds without `web-auth` refuse to start if `web.auth.users` is configured. |
| `multiuser` | Off | Enables the multi-user `drift worker` subcommand (`drift-link` and `drift-confine`). Linux self-confinement (`landlock`, `seccompiler`, `caps`) applies on `target_os = "linux"`. |

### Internal / Library Crate Features

| Crate | Feature | Description |
| --- | --- | --- |
| `drift-web` | `embed` | Runs `bun` at build time, pre-gzips assets, and embeds them. Enabled automatically by `drift`'s `web` feature; off by default so `cargo build --workspace` does not require `bun`. |
| `drift-tools` | `headless-browser` | Default-on feature enabling `headless_chrome` for `web_fetch`. |
| `drift-core` | `test-support` | Exposes the storage conformance suite and in-memory backend to other crates' tests. Not used by shipped binaries. |
| `drift-confine` | `test-layers` | Allows tests to apply confinement layers individually. Weakens confinement by design — **never** enable in production worker builds. |

---

## Common Build & Install Commands

Nightly releases on Linux, macOS and Windows (including Debian packages) enable the default features plus `web,web-auth`. The embedded UI needs Bun only during compilation. The optional `multiuser` worker feature remains a separate build choice.

Run all commands from the repository root. The workspace `[profile.release]` enables `strip = true`, `lto = true`, and `codegen-units = 1`.

- **Default release build** (`chat` + `headless-browser`):
  ```sh
  cargo build --release -p drift
  ```
- **Web UI + Web Auth release build**:
  ```sh
  cargo build --release -p drift --features web,web-auth
  ```
- **Minimal / ACP-only release build** (no `chat`, no `headless-browser`):
  ```sh
  cargo build --release -p drift --no-default-features
  ```
- **All binary features** (`chat`, `headless-browser`, `web`, `web-auth`, `multiuser`):
  ```sh
  cargo build --release -p drift --all-features
  ```
- **Full workspace debug build** (skips `drift-web/embed`, so `bun` is not required):
  ```sh
  cargo build --workspace
  ```
- **Install into `~/.cargo/bin/drift`**:
  ```sh
  cargo install --path crates/drift
  # Or with extra features:
  cargo install --path crates/drift --features web,web-auth
  ```
- **Build a Debian package** (installs `target/release/drift` to `/usr/bin/drift` with mode `755`):
  ```sh
  cargo deb -p drift
  ```

---

## macOS installer and background service

With the Xcode command line tools, Rust and Bun installed, run `make pkg` on
macOS. It builds a native release with the nightly features (`web,web-auth`
plus defaults) and writes an unsigned installer to
`target/drift-<version>-macos-<arch>.pkg`. Run `make pkg-test` as the console
user to build and test the package with Python 3, a temporary home, and a
separate loopback port. The test leaves the installed service alone.

Before opening the package, stop any manually started listener on port 8765.
Installer requires administrator privileges to install `/usr/local/bin/drift`
and `/Library/LaunchAgents/com.leafai.drift.plist`. It loads or reloads the
agent for the current GUI user. If nobody is signed in, it starts at login.

The LaunchAgent runs the following command from the user's home directory,
using their `~/.drift/config.yaml`. The installer leaves user settings intact.

```sh
/usr/local/bin/drift acp --listen 127.0.0.1:8765 --stream
```

Each GUI login loads the agent. Only one session at a time can bind the fixed
port. At logout the agent stops. While logged in, launchd restarts Drift after
both clean exits and crashes, throttling rapid starts to once per 10 seconds.

```sh
# Inspect the agent or restart it after changing configuration.
launchctl print "gui/$(id -u)/com.leafai.drift"
launchctl kickstart -k "gui/$(id -u)/com.leafai.drift"

# Stop for this login session, then start again when ready.
launchctl bootout "gui/$(id -u)/com.leafai.drift"
launchctl bootstrap "gui/$(id -u)" /Library/LaunchAgents/com.leafai.drift.plist
```

---

## Build-Time Metadata & Environment Variables

- **`DRIFT_GIT_SHA` & `DRIFT_BUILD_TIME`**: Automatically injected by `crates/drift/build.rs` using `git rev-parse --short HEAD` (or `unknown`) and the UTC build timestamp (`%Y-%m-%dT%H:%M:%SZ`).
- **`BUN`**: Overrides the `bun` executable path when building with `--features web`:
  ```sh
  BUN=/path/to/bun cargo build --release -p drift --features web
  ```
- **`DRIFT_WEB_PREBUILT_DIST`**: Points to an already-built `dist/` directory containing `index.html`. When set, `crates/drift-web/build.rs` skips `bun install --frozen-lockfile` and `bun build` and embeds the prebuilt assets directly (useful for offline or CI packaging).

---

## Running Tests

- **Standard workspace tests** (does not require `bun`):
  ```sh
  cargo test --workspace
  ```
- **Targeted unit tests** (examples):
  ```sh
  cargo test -p drift-provider --lib
  cargo test -p drift --bin drift config::tests
  ```
- **Feature-gated end-to-end tests** (in `crates/drift`):
  ```sh
  # Web Auth E2E
  cargo test -p drift --features web-auth --test acp_ws_auth_e2e --test acp_ws_approval_auth_e2e

  # Web UI E2E (requires bun or DRIFT_WEB_PREBUILT_DIST)
  cargo test -p drift --features web --test acp_ws_web_e2e --test web_ui_e2e

  # Web UI + Auth E2E
  cargo test -p drift --features web,web-auth --test web_login_ui_e2e

  # Multi-user Worker E2E
  cargo test -p drift --features multiuser --test worker_e2e

  # Supervisor E2E
  cargo test -p drift --features multiuser,web-auth --test supervisor_e2e
  ```
