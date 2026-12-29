# Building `drift`

This guide covers prerequisites, Cargo feature flags, build/install commands, build-time environment variables, and running tests for the `drift` workspace.

## Prerequisites

- **Rust toolchain (Edition 2024)**: `rustc` and `cargo` supporting `edition = "2024"` and `resolver = "3"`.
- **Git**: Required for fetching workspace git dependencies and for embedding `DRIFT_GIT_SHA` at build time (falls back to `unknown` if unavailable).
- **Bun** *(only for `--features web`)*: Install from [bun.sh](https://bun.sh) if you want to bundle and embed the browser UI from `crates/drift-web/ui` (not needed for default builds or if `DRIFT_WEB_PREBUILT_DIST` is set).
- **Chrome / Chromium** *(runtime, for `headless-browser`)*: Required at runtime when using `web_fetch` with `headless: true`.
- **`cargo-deb`** *(optional)*: Only needed for the CLI-only `cargo deb` package.

---

## Cargo Features

### Binary Crate (`drift` in `crates/drift/Cargo.toml`)

`default = ["chat"]` -- a plain build is the lean CLI/ACP agent: no embedded UI, no web database (`turso`), no login stack, no Zulip bridge, no headless Chrome. Everything else is opt-in.

| Feature | Default | Description |
| --- | --- | --- |
| `chat` | **On** | Enables interactive terminal chat (`drift chat`, default when stdin is a TTY) via `rustyline`. Omit with `--no-default-features` for ACP-only or non-TTY deployments. |
| `headless-browser` | Off | Enables `web_fetch`'s `headless: true` mode via `headless_chrome` (launches Chrome/Chromium over CDP to render JS-heavy pages). Can be omitted in sandboxed environments where subprocess browser launching is disallowed. |
| `web` | Off | Enables `drift-web/embed`, bundling and pre-gzipping the React UI (`crates/drift-web/ui`) into the binary and serving it at `GET /`. Requires `bun` (or `DRIFT_WEB_PREBUILT_DIST`) at build time. |
| `web-auth` | Off | Enables cookie-session authentication (`web.auth.users` in `config.yaml`, `POST /auth/login`, `POST /auth/logout`, and `drift auth hash-password`). Builds without `web-auth` refuse to start if `web.auth.users` is configured. |
| `vault` | Off | Adds `drift vault`: the API keys and login secrets of `config.yaml` in `~/.drift/vault.json`, encrypted with X25519 + ML-KEM-768 and a passphrase asked for at every start. Nothing changes until `drift vault init`. Builds without `vault` refuse to start if `config.yaml` refers to the vault. |
| `multiuser` | Off | Enables the multi-user `drift worker` subcommand (`drift-link` and `drift-confine`). Linux self-confinement (`landlock`, `seccompiler`, `caps`) applies on `target_os = "linux"`. |
| `zulip` | Off | Enables the Zulip bot bridge (`zulip:` in `config.yaml`) via `drift-zulip`. |

### Internal / Library Crate Features

| Crate | Feature | Description |
| --- | --- | --- |
| `drift-web` | `embed` | Runs `bun` at build time, pre-gzips assets, and embeds them. Enabled automatically by `drift`'s `web` feature; off by default so `cargo build --workspace` does not require `bun`. |
| `drift-tools` | `headless-browser` | Feature enabling `headless_chrome` for `web_fetch`. |
| `drift-core` | `test-support` | Exposes the storage conformance suite and in-memory backend to other crates' tests. Not used by shipped binaries. |
| `drift-confine` | `test-layers` | Allows tests to apply confinement layers individually. Weakens confinement by design — **never** enable in production worker builds. |

---

## Common Build & Install Commands

Nightly releases on Linux, macOS and Windows (including Debian packages) enable `chat,headless-browser,web,web-auth,zulip,vault` (spelled out in the Makefile and `build-target.yml`, not inherited from defaults). The embedded UI needs Bun only during compilation. The optional `multiuser` worker feature remains a separate build choice.

To build one platform instead of all of them, run the **Build one target** workflow and pick the target. It uses the same steps as nightly, signs macOS builds with the repository's certificate, and keeps the files as an artifact of the run for 2 days. It publishes nothing:

```bash
gh workflow run build-target.yml --ref master -f target=aarch64-apple-darwin
gh run download <run-id> -n drift-release-aarch64-apple-darwin   # .pkg and .tar.gz
```

Run all commands from the repository root. The workspace `[profile.release]` enables `strip = true`, `lto = true`, and `codegen-units = 1`.

- **Default release build** (`chat` only: the lean CLI):
  ```sh
  cargo build --release -p drift
  ```
- **Web UI + Web Auth release build**:
  ```sh
  cargo build --release -p drift --features web,web-auth
  ```
- **Minimal / ACP-only release build** (no `chat`):
  ```sh
  cargo build --release -p drift --no-default-features
  ```
- **All binary features** (`chat`, `headless-browser`, `web`, `web-auth`, `zulip`, `multiuser`):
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

## Linux and Windows installers

Build from the repository root on Linux. All targets use the release features
`chat,headless-browser,web,web-auth,zulip,vault` (see `RELEASE_FEATURES` in the Makefile). Outputs go to `target/` or `OUT_DIR`.
The installers start `drift acp --listen 127.0.0.1:8765 --stream` in the user's
home directory and restart it after clean exits or crashes. Stop any previous
listener before installing. Only one session at a time can own port 8765.

### Debian and Red Hat

Install Rust, Bun, musl development tools, make, file, binutils and the relevant
packager (`dpkg-deb` or `rpmbuild`). On Debian/Ubuntu, the following builds both
formats for the host architecture (x86-64 or ARM64) and checks the contents.

```sh
sudo apt-get install make file binutils musl-tools pkg-config dpkg-dev rpm cpio
rustup target add "$(uname -m)-unknown-linux-musl"
make deb rpm
make linux-test
```

To reuse a static release executable, pass `LINUX_BIN=/path/to/drift`.
The packages install `/usr/bin/drift` and a systemd user unit, enabled at login.
On hosts supporting `systemctl --user --machine=user@.host`, the package also
tries to start the service in active user sessions immediately. An upgrade never
restarts a daemon that is running, since that would interrupt its sessions: it
keeps the previous version until you restart it. To do that or check logs, run
these commands as the signed-in user.

```sh
systemctl --user daemon-reload
systemctl --user restart drift.service
journalctl --user -u drift.service
```

See [Logs](#logs) for what is in there.

Use `systemctl --user mask --now drift.service` to opt out for one user.
Use `systemctl --user unmask drift.service` to restore login startup.
The packages leave `~/.drift` intact on removal.

### Windows x64

`make exe` and `make msi` produce all three files in one pass. The portable
`drift-<version>-windows-x64.exe` runs the CLI directly. The `-setup.exe` embeds
the same MSI as the standalone `.msi`. Choose one installer. Both install to
`%LOCALAPPDATA%\Drift` for the current user and register a windowless .NET
Framework supervisor in the user's Windows Run key. It restarts Drift after
10 seconds. Uninstall through Installed apps to stop the supervisor and remove
the login entry. The installers are unsigned.

The nightly workflow builds Drift with MSVC on Windows, then packages it on
Debian 13 using the following commands.

```sh
sudo apt-get install make file mono-mcs wixl msitools nsis
make exe WINDOWS_BIN=/path/to/drift.exe
```

To cross-compile instead, install Rust, Bun, clang, lld, `cargo-xwin` and the
`x86_64-pc-windows-msvc` Rust target, then run `make msi` without `WINDOWS_BIN`.
The Windows runner tests both installers, login registration, process restart
and removal. Pull requests use a small test executable. Nightlies use Drift.

---

## macOS installer and background service

With the Xcode command line tools, stable Rust and Bun installed, run `make pkg` on
macOS. For rustup users, this target selects stable Rust even in a checkout with
a nightly directory override. Install it with `rustup toolchain install stable`
if needed. An explicit `RUSTUP_TOOLCHAIN` still takes precedence.

The package uses the full release feature set (`chat,headless-browser,web,web-auth,zulip,vault,mac`).
The unsigned installer is written to
`target/drift-<version>-macos-<arch>.pkg`. Run `make pkg-test` as the console
user to build and test the package with Python 3, a temporary home, and a
separate loopback port. The test leaves the installed service alone.

Before opening the package, stop any manually started listener on port 8765.
Installer requires administrator privileges to install `/usr/local/bin/drift`
and `/Library/LaunchAgents/com.leafai.drift.plist`. It loads the agent
for the current GUI user. If nobody is signed in, it starts at login. An upgrade
never restarts an agent that is running, since that would interrupt its sessions:
it keeps the previous version, and the previous LaunchAgent definition, until you
restart it.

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
- **macOS note:** `$TMPDIR` is a symlink (`/var` -> `/private/var`), which makes `acp_e2e` and `default_wire_golden` compare non-canonical cwds and fail. Run them with `TMPDIR="$(cd "$TMPDIR" && pwd -P)" cargo test -p drift`.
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

---

## Dependency isolation rules

(Agents: the same rules, plus the pre-merge checklist, are in [`AGENTS.md`](AGENTS.md).)

A plain `cargo build -p drift` is the lean CLI/ACP agent. These rules keep it that way
(enforced by `scripts/check-lean-default.sh` and the `binary-size` job in CI):

- **`drift-core` is feature-free.** No web, UI, database or auth code, and no optional
  dependencies. It may hold *seams*: small, dependency-free traits such as
  `web_app::WebApp` and `web_gate::ConnectionGate`, which the generic transport
  (`acp_ws.rs`) consumes as `Option<Arc<dyn ...>>`. The implementations live elsewhere.
  Do not move a seam into the crate that implements it: that would make `drift` depend
  on that crate unconditionally.
- **The web UI and its persistence belong to `drift-web`** (static site, plus `store`, the
  owner-scoped SQLite workspace store built on `turso`). **Login belongs to
  `drift-web-auth`.** `drift` reaches them only through the optional `web` and `web-auth`
  features.
- **Code that needs `ServerState` stays in the `drift` crate but is feature-gated**
  (for example `web_workspace.rs` under `web`).
- **New heavy dependencies go behind an opt-in feature**, never into `default`.
  Release packaging lists its features explicitly (`Makefile`, `build-target.yml`).
- Agent tools such as `web_fetch`, `web_download` and `web_crawl` are not the web UI and
  are independent of the `web` feature.

## Logs

`--log-to` says where the log goes. The default, `auto`, uses the log of the operating system when drift runs as a service and
files otherwise. An agent that an editor started always uses files: its stderr belongs to the editor.

| | Service on Linux | Service on macOS | Anything else |
|---|---|---|---|
| journald | everything | | |
| Unified log | | everything, long messages cut | |
| `~/.drift/drift.log` | only what journald did not take | about no session | about no session |
| `drift.log` in the session directory | only what journald did not take | about that session | about that session |
| `~/Library/Logs/Drift/drift.log` | | everything | |

```sh
# Linux
journalctl --user -u drift -f
journalctl --user -u drift -p warning --since today
journalctl --user DRIFT_SESSION=<session id>

# macOS; Console.app lists the file under Log Reports. Of the unified log it shows only new messages, once streaming is started.
tail -f ~/Library/Logs/Drift/drift.log
log stream --predicate 'subsystem == "com.leafai.drift"'
log show --last 1h --predicate 'subsystem == "com.leafai.drift" AND eventMessage CONTAINS "<session id>"'
```

A log file is for its owner only. At 10 MB it is set aside as `drift.log.1`, and two of those are kept. On macOS
`~/.drift/drift.stderr.log` has what drift says before its log is open, and crashes. The audit logs are separate files and are
never moved or removed. `--log-to file` and `--log-to system` choose without looking at how drift was started.
