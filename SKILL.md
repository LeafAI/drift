---
name: drift
description: Install, configure, run, and troubleshoot Drift — the pure-Rust composable AI agent framework (terminal chat, ACP server, Web UI, workflows, MCP servers, and Drift Script). Use when a user asks how to install drift, set up LLM providers or MCP servers, launch the website, configure HTTPS and Google/GitHub/GitLab OAuth 2.0 sign-in, run chat/ACP/web/scripts, or get help with drift.
---

# 🌊 Drift

Drift is a composable AI agent framework built in pure Rust. It runs as an ACP (Agent Client Protocol) agent over stdio or WebSocket, supports 70+ LLM providers (including API keys as well as Claude and ChatGPT subscriptions), and includes an interactive terminal chat, a bundled React Web UI, YAML workflow loops, MCP server integration, and Drift Script (`.drift`).

## 1. Install Drift

Choose the installation method that fits your environment:

### Option A: Prebuilt Nightly Binaries (Fastest)
Download `.tar.gz` + `.sha256` archives (Linux `x86_64`/`aarch64`, macOS `arm64`/`x86_64`) or `.zip` + `.sha256` archives (Windows x86_64), or `.deb` packages (Debian/Ubuntu) from the nightly release:
- https://github.com/LeafAI/drift/releases/tag/nightly-latest

### Option B: Install with Cargo
Requires a Rust toolchain supporting Edition 2024:
```bash
cargo install --git https://github.com/LeafAI/drift drift
```

### Option C: Build from Source (Including Web UI)
```bash
git clone https://github.com/LeafAI/drift.git
cd drift

# Default build (interactive terminal chat + headless browser fetch)
cargo build --release -p drift

# With bundled browser Web UI & cookie authentication (requires Bun: https://bun.sh)
cargo build --release -p drift --features web,web-auth
```
Nightly binaries include the embedded website and browser authentication (`web,web-auth`) along with the default features. Plain Cargo builds do not enable these optional features. Bun is needed only when building the website from source, not when running a prebuilt nightly binary. Older nightlies may lack these features; verify using the endpoint checks in section 3.

See `BUILD.md` for all Cargo feature flags (`chat`, `headless-browser`, `web`, `web-auth`, `multiuser`) and minimal builds.

### Installing This Skill
Agents that support `~/.agents/skills/` can link or install this repository skill directly:
```bash
ln -s /path/to/drift ~/.agents/skills/drift
```

## 2. Configure Providers (`~/.drift/config.yaml`)

Create `~/.drift/config.yaml` to define reusable `credentials`, `providers`, and a `default_provider`:

### Anthropic (Claude Subscription via `claude setup-token`)
1. Generate a setup token:
   ```bash
   claude setup-token
   ```
2. Add the token under `credentials` with `auth_type: bearer` and reference it in a custom provider:
   ```yaml
   default_provider: claude

   credentials:
     anthropic:
       api_key: <TOKEN_FROM_CLAUDE_SETUP_TOKEN>
       auth_type: bearer

   providers:
     claude:
       type: anthropic
       model: claude-sonnet-4-6
       credential: anthropic
       context_window: 1000000
       max_tokens: 100000
   ```

### ChatGPT (Subscription via `drift auth chatgpt-login`)
1. Generate the ChatGPT auth file (saved to `~/.drift/chatgpt_auth.json` by default):
   ```bash
   drift auth chatgpt-login
   ```
2. Reference the auth file in a custom `openai-chatgpt` provider:
   ```yaml
   providers:
     chatgpt:
       type: openai-chatgpt
       model: gpt-5
       chatgpt_auth_path: ~/.drift/chatgpt_auth.json
       context_window: 500000
       compaction:
         auto_compact_threshold: 0.85
         max_context_tokens: 250000
   ```

### API Key, Compatible Endpoints, Local Models & Optional Proxy Profiles
```yaml
profiles:
  proxy:
    https_proxy: http://127.0.0.1:1080

providers:
  deepseek:
    type: deepseek
    model: deepseek-chat
    api_key: <DEEPSEEK_API_KEY>
    base_url: https://api.deepseek.com/v1
    context_window: 1048576

  custom_openai:
    type: openai-compatible
    model: <MODEL_NAME>
    api_key: <API_KEY>
    base_url: https://api.example.com/v1
    stream_include_usage: true
    profiles: [proxy] # optional: apply a named proxy profile

  custom_anthropic:
    type: anthropic-compatible
    model: <MODEL_NAME>
    api_key: <API_KEY>
    base_url: https://api.example.com/anthropic/v1

  local_llama:
    model: llama-3.1-70b
    base_url: http://localhost:11434/v1 # local endpoint, no api_key needed
```

Select a configured provider by name at runtime:
```bash
drift --provider claude
drift --provider chatgpt
```

## 3. Quick Start & Common Workflows

### Interactive Terminal Chat
Running `drift` in a terminal starts interactive chat by default (same as `drift chat`):
```bash
drift
drift --provider anthropic --model claude-sonnet-4-6
drift chat --session <ID> --cwd /path/to/project --stream
```
Useful in-chat commands:
- `/help` — list available slash commands
- `/compact` — summarize older messages to free context
- `/recent [n]` — list recent messages
- `/mark n[,n..]` / `/unmark n[,n..]` — protect or unprotect messages from compaction
- `!<command>` — run a shell command directly in an isolated process group

### ACP Server & Browser Web UI

When stdin is piped (or invoked explicitly with `drift acp` without a listener), Drift speaks ACP JSON-RPC over stdio. A WebSocket listener also serves the browser UI if the binary has the `web` feature.

**Install a website-enabled binary first.** Use the current nightly package, or build from source with both features (install Bun from https://bun.sh before building):

```bash
cargo install --git https://github.com/LeafAI/drift drift --features web,web-auth
```

Alternatively, use the source build in section 1 and run `./target/release/drift` (Windows: `target\\release\\drift.exe`). Configure at least one working LLM provider as in section 2. Web authentication and LLM provider authentication are separate: signing into the website does not supply a model API key.

**Local testing without browser account sign-in:**

```bash
drift acp --listen 127.0.0.1:8700 --stream
```

Keep the listener on loopback when authentication is disabled. Open http://127.0.0.1:8700/app in a browser. To require a shared listen secret instead, add `--listen-secret <LONG_RANDOM_SECRET>`, replacing the placeholder with a securely generated value. Open `http://127.0.0.1:8700/#token=<SECRET>` for the browser or connect a machine client to `ws://127.0.0.1:8700/acp?token=<SECRET>`. Do not publish token URLs or paste credentials into an agent prompt.

Useful routes on the same origin:

- `/` — public landing page; `/app` — browser workspace; `/privacy` — privacy policy.
- `/status` — health endpoint; `/auth/methods` — enabled login methods with web authentication enabled.
- `/acp` — WebSocket ACP endpoint (one JSON-RPC message per text frame).

### Publish the Website over HTTPS

For remote access, use a public DNS name (for example, `drift.example.com`), a valid TLS certificate, and authentication before exposing the service. Keep the backend bound to loopback; use an HTTPS reverse proxy that forwards both HTTP and WebSocket upgrades on the same public origin.

For example, with Caddy installed on the same machine, point the DNS record at that host, allow inbound TCP 80/443 for Caddy, and use this Caddyfile:

```caddyfile
drift.example.com {
    reverse_proxy 127.0.0.1:8700
}
```

Start Drift after configuring OAuth below:

```bash
drift acp --listen 127.0.0.1:8700 --trust-proxy 127.0.0.1 --stream
```

Trust only the actual reverse-proxy IP/CIDR. The proxy must preserve the public Host and supply trusted X-Forwarded-Proto / X-Forwarded-For headers; never trust forwarded headers from arbitrary clients. Keep `--allow-origin` unset for a same-origin deployment. If using a separate UI origin, explicitly allow that HTTPS origin, not a wildcard. A reverse tunnel can also terminate HTTPS at a trusted relay; keep the backend inaccessible directly.

Alternatively, serve HTTPS directly using a trusted certificate and matching private key:

```bash
drift acp --listen 0.0.0.0:443 --tls-cert /path/to/fullchain.pem --tls-key /path/to/privkey.pem --stream
```

Use an appropriate port and OS permissions; configure authentication first. `--tls-self-signed` is intended for LAN/lab use, not a public OAuth website.

### Add OAuth 2.0 Website Authentication

Drift supports Google, GitHub and GitLab authorization-code sign-in with PKCE S256. This requires a binary built with `web,web-auth`. These are inbound website logins, not `drift auth chatgpt-login`, Claude setup tokens, or MCP server authorization.

1. Choose the final public HTTPS origin (scheme + hostname, optional port, **no path or trailing slash**).
2. Create an OAuth application with each desired identity provider. Choose a server-side/web application that provides a client ID and client secret. Register the **exact** redirect URI for each enabled provider:

   | Provider | Where to register | Redirect URI | Subject for allowlist |
   | --- | --- | --- | --- |
   | Google | Google Cloud / Google Auth Platform: create a Web application OAuth client, configure consent and test users if needed | `https://drift.example.com/auth/oauth/google/callback` | OpenID Connect `sub` (not email) |
   | GitHub | Settings → Developer settings → OAuth Apps → New OAuth App; set homepage and authorization callback | `https://drift.example.com/auth/oauth/github/callback` | Numeric GitHub user ID (not login name) |
   | GitLab | User settings → Applications; create a confidential application, enable `read_user` scope | `https://drift.example.com/auth/oauth/gitlab/callback` | Numeric GitLab user ID (not username) |

   Drift requests `openid email` from Google, `read:user` from GitHub and `read_user` from GitLab. For Google, configure the app's audience and consent screen appropriately; testing-mode apps must permit the intended test users. For self-managed GitLab, register the application on that instance.

3. Obtain the authorized users' **stable provider subject IDs** using authenticated provider APIs, not guessed email addresses or account names. For Google, use the verified OpenID Connect subject from your own authorized ID token or `https://openidconnect.googleapis.com/v1/userinfo`; for GitHub, `gh api user --jq .id` after authenticating as the intended user; for GitLab, the authenticated `GET /api/v4/user` response's `id`. Never ask the model to handle raw access/refresh tokens or client secrets. An administrator must verify the identity before adding its subject to the allowlist.

4. Merge the following block into `~/.drift/config.yaml` without overwriting existing provider settings. Replace placeholders locally; omit providers you do not intend to enable. At least one subject mapping is required per enabled OAuth provider.

   ```yaml
   web:
     auth:
       users: {} # no password login; this is a map, never []
       oauth:
         public_url: https://drift.example.com
         google:
           client_id: "<GOOGLE_CLIENT_ID>"
           client_secret: "<GOOGLE_CLIENT_SECRET>"
           users:
             "<GOOGLE_SUB>": alice
         github:
           client_id: "<GITHUB_CLIENT_ID>"
           client_secret: "<GITHUB_CLIENT_SECRET>"
           users:
             "<GITHUB_NUMERIC_ID>": alice
         gitlab:
           client_id: "<GITLAB_CLIENT_ID>"
           client_secret: "<GITLAB_CLIENT_SECRET>"
           # base_url: https://gitlab.example.com # optional, defaults to gitlab.com
           users:
             "<GITLAB_NUMERIC_ID>": alice
   ```

   Each `users` map binds provider subject → logical Drift username. Quote numeric IDs as strings. Map multiple providers to the same username only when they should share the same Drift identity. Unmapped accounts are denied; there is no automatic account registration. Protect this configuration (e.g. `chmod 600 ~/.drift/config.yaml` on Unix); never commit it or include secrets in logs.

5. Restart the listener with the HTTPS reverse-proxy or direct TLS command above. For OAuth-only access, omit `--listen-secret` and leave `web.auth.users: {}`. A configured listen secret is an independent machine-client authentication mechanism; it does not log into the browser's OAuth routes. For optional password login alongside OAuth, run `drift auth hash-password` and map each username to its generated Argon2id PHC hash under `web.auth.users` (never plaintext).

6. Verify the public endpoint before testing sign-in:

   ```bash
   curl -fsS https://drift.example.com/status
   curl -fsS https://drift.example.com/auth/methods
   ```

   With all three OAuth providers and no password accounts, the second endpoint should report `{"password":false,"oauth":["google","github","gitlab"]}`. Open https://drift.example.com/app and select a configured provider. A successful callback creates a Drift session cookie, which also authenticates the WebSocket upgrade. Confirm that a permitted account can enter the workspace and an unmapped account cannot. This health check alone does not prove a successful OAuth exchange.

**Troubleshooting OAuth:**

- `redirect_uri_mismatch`: verify the exact HTTPS callback URI, port and provider name in both provider settings and `public_url`.
- `{"error":"sign-in failed"}`: restart sign-in in a fresh tab. Pending state and PKCE verifiers live in memory for ten minutes and are lost when Drift restarts; a reused or missing state cookie also fails. If a fresh attempt fails, check client credentials, provider consent/test-user access, outbound token/userinfo endpoint connectivity, and HTTPS proxy/cookie configuration. The generic error alone does not identify which step failed.
- `{"error":"unknown account"}`: verify the authenticated provider subject and its mapping under that provider's `users`, not under the password table.
- No OAuth buttons: check `/auth/methods`, confirm both Cargo features are enabled and the configured listener is running. An empty password map by itself does not enable authentication.
- WebSocket 401 after sign-in: check that the browser sends the Drift session cookie to the same public origin, and that the proxy forwards the WebSocket upgrade.

For exact admission rules, outbound peer OAuth and refresh behavior, see `docs/agent-peers.md`. For build options see `BUILD.md`.

### MCP Server Management
```bash
drift mcp list [--global]
drift mcp add <NAME> ... [--global]
drift mcp show <NAME> [--global]
drift mcp enable <NAME> | disable <NAME> [--global]
drift mcp tools <NAME>
```
Use `--global` to manage `~/.drift/mcp.yaml` instead of the project-level config.

### Workflow Loops & Drift Scripts
```bash
drift loops --list
drift loops --run <NAME> --goal "Review recent changes" --max-iterations 10

drift run agent.drift --provider anthropic --model claude-sonnet-4-6
drift run --check agent.drift   # Validate syntax without executing
drift run --trace agent.drift   # Trace execution
drift keygen && drift sign agent.drift
```

## 4. Configuration & Data Locations

Drift stores persistent state under `~/.drift/`:
- `~/.drift/config.yaml` — LLM provider, model, credentials, and web/auth configuration
- `~/.drift/chatgpt_auth.json` — ChatGPT OAuth auth file generated by `drift auth chatgpt-login`
- `~/.drift/mcp.yaml` — global MCP server configuration
- `~/.drift/sessions/` — saved sessions and message history
- `~/.drift/memories.yaml` — user-level persistent memories
- `~/.drift/projects/<cwd>/memories.yaml` — project-level memories

## 5. Getting Help & Troubleshooting

1. **CLI & In-App Help**:
   - Run `drift --help` or `drift <subcommand> --help` (e.g., `drift chat --help`, `drift acp --help`, `drift run --help`).
   - Inside `drift chat`, run `/help` to see active slash commands.
2. **Repository Documentation**:
   - `README.md` — overview, quick start, and architecture
   - `USAGE.md` — detailed CLI, ACP, session, and configuration guide
   - `BUILD.md` — Cargo features, build recipes, and test commands
   - `API.md` — ACP JSON-RPC and HTTP/WebSocket API reference
   - `DRIFT-SCRIPT.md` — Drift Script language and AI bindings
   - `SECURITY.md` — private vulnerability reporting
3. **Common Quick Checks**:
   - **Web UI won't start / `web.auth.users` rejected**: rebuild with `--features web,web-auth` (requires `bun` at build time). Use a map (`{}` for no password users), not a list; follow the website OAuth steps in section 3.
   - **Untrusted `.drift` script error**: sign with `drift sign <script.drift>` or pass `--allow-untrusted` for local testing.
   - **Provider or auth issues**: verify `~/.drift/config.yaml` (`auth_type: bearer` for `claude setup-token`, or `chatgpt_auth_path` for `drift auth chatgpt-login`) or pass `-p/--provider` and `-m/--model` explicitly.
4. **Ask for Help / Report Issues**:
   - Open an issue at https://github.com/LeafAI/drift/issues with `drift --version`, your OS/architecture, exact command, and redacted config/logs.
