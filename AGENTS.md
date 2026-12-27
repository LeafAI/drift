# Instructions for AI coding agents

Read this before changing anything. Humans: see `BUILD.md` and `CONTRIBUTING.md`.

## The one rule that matters most

**A plain `cargo build -p drift` must stay the lean CLI/ACP agent.** No web UI, no web
database (`turso`), no login stack, no Zulip bridge, no headless Chrome. Those are opt-in
Cargo features. If your change makes the default build heavier, it is wrong, even if every
test passes.

## Where code belongs

| Code | Home | Never |
| --- | --- | --- |
| Agent runtime, sessions, tools, providers, permissions, generic domain models | `drift-core` and the other shared crates | Web, UI, database or auth code in `drift-core`. No optional deps or feature gates there either. |
| Browser UI, static site, **web persistence** (`store`, SQLite via `turso`) | `drift-web` | Anything that makes `drift-core` depend on it. |
| Login, OAuth, cookies, connection admission | `drift-web-auth` | Pulling it into a build without the `web-auth` feature. |
| Code that needs `ServerState` / `ConnectionEpoch` (for example `web_workspace.rs`) | `drift` crate, behind `#[cfg(feature = "web")]` | Leaving it ungated. |
| Agent tools `web_fetch`, `web_download`, `web_crawl` | tools crates | Tying them to the `web` feature. They are not the web UI. |

**Seams stay in core.** `drift_core::web_app::WebApp` and `drift_core::web_gate::ConnectionGate`
are small dependency-free traits consumed by the generic transport (`acp_ws.rs`) as
`Option<Arc<dyn ...>>`. `drift-web` and `drift-web-auth` implement them. Do not move a
seam into the crate that implements it: that would make `drift` depend on that crate
unconditionally. `config.rs` must keep parsing `web.*` so a build without `web-auth`
refuses to start when `web.auth.users` is set.

## Adding dependencies and features

- New heavy dependency: put it behind an opt-in feature, never in `default`.
  `default = ["chat"]` is the only default feature; keep it that way.
- Release packaging lists its features explicitly (`Makefile`, `.github/workflows/build-target.yml`:
  `chat,headless-browser,web,web-auth,zulip,vault`). If you add a feature that releases should
  ship, add it there too.
- If you gate a function behind a feature, make sure the default build does not warn about
  dead code (CI runs clippy with `-D warnings`).

## Protocol names

ACP reserves every method name for itself except those that start with an underscore, and
every top-level field of its types. So:

- A method or notification drift adds is called `_cc.leafai/<group>/<name>`.
- Extra data on a protocol message goes in `_meta`, under a `cc.leafai/<name>` key, and is
  opt-in: a client that does not send it sees no change.
- Advertise it in `initialize` (`agentCapabilities._meta`), and let clients check before they
  use it. A request for a method the server does not know is answered with `-32601`; servers
  from before that rule never answer it.

## Before you say you are done

Run these from the repo root, on the **stable** toolchain (nightly fails on `branches`, a
`turso` dependency):

```sh
./scripts/check-lean-default.sh                                   # default build and drift-core stay lean
cargo +stable fmt --all -- --check
cargo +stable clippy --workspace -- -D warnings                   # default features, as CI does
cargo +stable clippy -p drift --features chat,headless-browser,web,web-auth,zulip -- -D warnings
cargo +stable test --workspace
cargo +stable check -p drift --no-default-features --features web   # and web-auth, web,web-auth, multiuser
```

CI also builds the default release binary and fails above a size ceiling (`binary-size`
job in `.github/workflows/ci.yml`). If the guard script fails, fix the cause; do not raise
the crate or size ceilings to make it pass unless the change genuinely needs the room and
the PR says so.

## Gotchas

- **macOS:** `$TMPDIR` is a symlink (`/var` -> `/private/var`), so `acp_e2e` and
  `default_wire_golden` fail on cwd comparisons. Run them with
  `TMPDIR="$(cd "$TMPDIR" && pwd -P)" cargo test -p drift`. They do not fail on Linux.
- The `web` feature runs `bun` at build time (embeds `crates/drift-web/ui`). Plain
  `cargo build --workspace` does not need it.
- `default_wire_golden` pins the default build's wire protocol. Changing it needs a
  deliberate, documented edit to the golden file, not a quiet re-record.
- Do not commit unrelated working-tree files (other agents' in-flight work). Stage by path.
