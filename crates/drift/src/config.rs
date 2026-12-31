//! Global config (~/.drift/config.yaml) — multiple named providers, one default.

use drift_core::permissions::PermissionSet;
use drift_provider::DriftProviderConfig;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};

const CONFIG_DIR: &str = ".drift";
const CONFIG_FILE: &str = "config.yaml";

/// Default byte budget for a tool result kept inline in the conversation.
/// Results whose serialized content exceeds this are spilled to a file under
/// the session's `outputs/` directory and replaced by a metadata pointer.
pub const DEFAULT_TOOL_RESULT_MAX_INLINE_BYTES: usize = 16 * 1024;

/// Default wall-clock timeout, in seconds, for a single tool/MCP call —
/// used when neither `tool_timeout_seconds` (this config) nor the call's own
/// `timeout_secs` argument (e.g. `shell_exec`'s) is set. Applied as a floor,
/// not a hard cap: a tool that requests a longer timeout of its own (via a
/// `timeout_secs`-shaped argument) gets that longer duration instead of
/// being truncated to this default -- see `AcpServer::effective_tool_timeout`.
pub const DEFAULT_TOOL_TIMEOUT_SECS: u64 = 30;

/// Result of merging one or more `--profiles`: `(http_proxy, https_proxy, merged_env)`.
pub type ResolvedProfiles = (Option<String>, Option<String>, HashMap<String, String>);

/// Error loading the global config. A malformed config is fatal (fail-closed)
/// so a broken policy never silently degrades to allow-all.
#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("failed to read config {path:?}: {source}")]
    Read { path: PathBuf, source: std::io::Error },

    #[error(
        "failed to parse config {path:?}: {source} \
         (refusing to start with an unparseable config rather than silently \
         falling back to allow-all permissions)"
    )]
    Parse { path: PathBuf, source: serde_yaml::Error },

    #[error("invalid config {path:?}: {message}")]
    Validation { path: PathBuf, message: String },
}

/// Where a [`DriftConfig`] came from, and the newest copy of it that parsed.
#[derive(Debug)]
pub(crate) struct ConfigSource {
    path: PathBuf,
    last_good: std::sync::Mutex<Option<std::sync::Arc<DriftConfig>>>,
}

/// The most characters of a provider's `use_for` that a model is shown.
const MAX_USE_FOR: usize = 200;

/// `tools:` in config.yaml.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ToolsConfig {
    #[serde(default)]
    pub mode: ToolsMode,
    /// With `compact`: more tools to keep in the list, by name.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub always: Vec<String>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ToolsMode {
    /// Every tool with its definition.
    #[default]
    Full,
    /// The tools most work needs, and `use_tool`, which reaches the others.
    Compact,
}

impl ToolsConfig {
    pub fn is_compact(&self) -> bool {
        self.mode == ToolsMode::Compact
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DriftConfig {
    /// The file this was loaded from, so [`Self::latest`] can read it again. `None` for a
    /// config built in memory.
    #[serde(skip)]
    pub(crate) source: Option<std::sync::Arc<ConfigSource>>,

    /// Which provider to use when CLI doesn't specify one
    #[serde(default)]
    pub default_provider: Option<String>,

    /// Name of the agent to activate when CLI `--agent` is omitted.
    #[serde(default)]
    pub default_agent: Option<String>,

    /// Named provider configurations
    #[serde(default)]
    pub providers: HashMap<String, ProviderConfig>,

    /// Named credentials, referenced from `providers:` entries via
    /// `credential: <name>`. Splitting the credential (api key, auth type,
    /// concurrency policy) out from the provider entry (type, model,
    /// everything else) lets several provider entries that are actually
    /// the same underlying account/token -- e.g. different model aliases
    /// against one Claude subscription OAuth token -- share one
    /// `max_concurrency` setting by construction, instead of each entry
    /// having to repeat and keep in sync its own copy of the same
    /// `concurrency_key` string. See [`CredentialConfig`].
    #[serde(default)]
    pub credentials: HashMap<String, CredentialConfig>,

    /// Named profiles for environment-level configuration (proxy, env vars).
    /// Applied via --profiles CLI flag; merged left-to-right.
    #[serde(default)]
    pub profiles: HashMap<String, ProfileConfig>,

    /// Custom `PATH` entries applied to spawned subprocesses (`shell_exec`,
    /// hooks, stdio MCP servers, and `!command` shell escapes).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<PathConfig>,

    /// How the daemon tells its user that it needs them. See [`crate::notify`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notify: Option<crate::notify::NotifyConfig>,

    /// Tool permission policy. Absent → allow everything (backward compatible).
    #[serde(default)]
    pub permissions: Option<PermissionsConfig>,

    /// Network/filesystem safety policy for built-in tools.
    #[serde(default)]
    pub security: SecurityConfig,

    /// Browser-facing transport settings (`drift acp --listen`): login users,
    /// session lifetimes and login throttling. Absent -> no cookie login; the
    /// transport behaves exactly as before (optional `--listen-secret` only).
    #[serde(default)]
    pub web: WebConfig,

    /// Zulip bot bridge settings (`zulip:`). Presence in config.yaml enables it automatically;
    /// set `enabled: false` explicitly to disable without removing the block.
    #[cfg(feature = "zulip")]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub zulip: Option<drift_zulip::ZulipConfig>,

    /// Stream ACP output incrementally. Default false (CLI `--stream` overrides).
    #[serde(default)]
    pub stream: bool,

    /// Maximum wall-clock seconds a single LLM generation may run before drift
    /// aborts it as a *timeout* (distinct from a client `session/cancel`). On
    /// timeout, if the session still has open plan items, drift re-queries the
    /// model to keep working; otherwise it ends the turn with what it has.
    /// `None` (default) disables the timeout entirely — generations run
    /// unbounded, preserving historical behavior.
    #[serde(default)]
    pub turn_timeout_seconds: Option<u64>,

    /// Memory management configuration.
    #[serde(default)]
    pub memory: MemoryConfig,

    /// Serialized byte budget for a tool result kept inline in the
    /// conversation. Results larger than this are written to a file under the
    /// session's `outputs/` directory and replaced by a metadata pointer
    /// naming the byte count and path, so a single huge output can't blow up
    /// the context window (the agent reads the file on demand with
    /// `file_read`/`file_grep`). `None` (default) uses
    /// [`DEFAULT_TOOL_RESULT_MAX_INLINE_BYTES`].
    #[serde(default)]
    pub tool_result_max_inline_bytes: Option<usize>,

    /// Whether the model is offered the `code_exec` tool, which runs a script that calls other
    /// tools and returns only what the script prints. Unset means on; `false` removes the tool
    /// from the model's tool list. Calls a script makes are checked like direct ones either way.
    #[serde(default)]
    pub code_mode: Option<bool>,

    /// Which tools the model's tool list holds. See [`ToolsConfig`].
    #[serde(default)]
    pub tools: ToolsConfig,

    /// How many background tasks (`shell_exec`, `script_exec` or `code_exec` called with
    /// `background: true`) one session may have running at once. Unset means
    /// [`crate::background_exec::DEFAULT_MAX_BACKGROUND_TASKS`] (8); `0` turns background runs off,
    /// and a call that asks for one is refused with a message saying so. A call over the limit is
    /// refused, not queued.
    #[serde(default)]
    pub max_background_tasks: Option<usize>,

    /// Whether a completed `file_write` / `file_edit` / `file_append` call
    /// carries the file's before-and-after text (ACP `diff` content) so a
    /// client can render what changed.
    ///
    /// Unset means **off**, so a build without the web UI -- and every client
    /// written before diffs existed -- sees exactly the stream it always did:
    /// nothing is read ahead of the write and no `changes.jsonl` is kept. A
    /// build that serves the bundled web UI turns it on for itself (the UI's
    /// changes panel needs it) via [`DriftConfig::with_web_ui_defaults`]; an
    /// explicit `true` or `false` here always wins, in every build.
    #[serde(default)]
    pub emit_file_diffs: Option<bool>,

    /// Restrictions a supervisor imposes on this process's agent, if any. Never read
    /// from `config.yaml` (the user's volume is writable by the agent): a worker
    /// loads it from a separate, read-only file the supervisor wrote. `None` for a
    /// plain `drift`, which then behaves exactly as it always has.
    #[serde(skip)]
    pub worker_policy: Option<std::sync::Arc<drift_core::WorkerPolicy>>,

    /// Wall-clock timeout, in seconds, applied to every tool/MCP call in the
    /// ACP tool-calling loop. `None` (default) uses
    /// [`DEFAULT_TOOL_TIMEOUT_SECS`] (30s).
    ///
    /// This is a *floor*, not a hard cap: if the call itself requests a
    /// longer timeout via its own `timeout_secs`-shaped argument (e.g.
    /// `shell_exec`'s `timeout_secs`, default 120s), the larger of the two
    /// values is used, so a tool's own timeout is never silently truncated
    /// by this outer wrapper. Raise this only when a call needs longer than
    /// 30s *and* has no `timeout_secs` argument of its own to ask for it
    /// directly (e.g. an MCP tool, or a built-in with no such parameter).
    #[serde(default)]
    pub tool_timeout_seconds: Option<u64>,

    /// Global default compaction policy. Each provider may sparsely override
    /// any subset of these fields via its own `compaction:` block
    /// (`ProviderConfig.compaction: CompactionOverride`); unset fields there
    /// inherit the value here. See [`DriftConfig::resolve_compaction`].
    #[serde(default)]
    pub compaction: CompactionDefaults,
}

/// Permission enforcement mode. `Enforce` (default) preserves historical
/// behavior: a permission matching neither allow nor deny is denied. `Ask`
/// turns such gaps into an interactive `session/request_permission` on the ACP
/// path (gaps deny when no interactive client is available).
///
/// `Bypass`, `Plan`, and `AutoApprove` are three further modes, distinct from
/// each other in whether a permission check runs at all and whether the
/// client ever sees a request:
/// - `Bypass`: skips permission classification entirely (not even `allow`/
///   `deny` patterns are consulted) -- every call is silently allowed, no
///   `session/request_permission` is ever sent. Highest risk; intended for
///   fully-trusted sandboxes/CI, mirroring tools like Claude Code's "bypass
///   permissions" mode.
/// - `Plan`: the model reads/inspects with **zero interruption** -- a
///   non-mutating gap ([`drift_core::permissions::Permission::is_mutating`]
///   is `false`) auto-allows without ever prompting -- while any mutating
///   permission is denied outright, also without prompting. An explicit
///   `allow`/`deny` pattern is still honored either way; only a genuine gap
///   (matches neither list) auto-resolves this way. No
///   `session/request_permission` is ever sent under `Plan` -- mirrors
///   tools like Claude Code's Plan Mode, where nothing gates the model
///   until it tries to actually change something.
/// - `AutoApprove`: like `Ask` -- a real `session/request_permission` is
///   sent so the client can show/log it -- but the tool call does not block
///   on the client's actual answer; drift auto-resolves the gap as allowed
///   itself. Distinguishes "hidden" (`Bypass`) from "shown but not gating"
///   (`AutoApprove`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PermissionMode {
    #[default]
    Enforce,
    Ask,
    Bypass,
    Plan,
    AutoApprove,
}

impl PermissionMode {
    /// True for `Bypass`: permission classification is skipped entirely (not
    /// even `allow`/`deny` patterns are consulted) -- every call is silently
    /// allowed, and `session/request_permission` is never sent. Callers must
    /// check this *before* doing any other permission-mode-based branching,
    /// since a `Bypass` session should never even build a prompter.
    pub fn skips_permission_checks(self) -> bool {
        self == Self::Bypass
    }

    /// True for `Ask`, `Plan`, and `AutoApprove`: a permission gap resolves
    /// through the `AskResolution`/overlay machinery rather than collapsing
    /// straight to deny (`Enforce`'s behavior). Despite the name, this does
    /// *not* mean the client is necessarily shown a prompt for every gap --
    /// `Plan` routes through this same machinery but auto-resolves every
    /// gap itself (see [`Self::blocks_mutations`]) without ever actually
    /// prompting. `Bypass` is deliberately excluded -- it never reaches gap
    /// resolution at all, see [`Self::skips_permission_checks`].
    pub fn wants_interactive_prompter(self) -> bool {
        matches!(self, Self::Ask | Self::Plan | Self::AutoApprove)
    }

    /// True for `Plan`: a mutating permission
    /// ([`drift_core::permissions::Permission::is_mutating`]) is denied
    /// before ever reaching the overlay/base policy/prompter, and a
    /// non-mutating gap auto-allows without ever reaching the prompter
    /// either -- see [`Self`]'s doc for `Plan`'s full behavior.
    pub fn blocks_mutations(self) -> bool {
        self == Self::Plan
    }

    /// True for `AutoApprove`: the real prompter is still invoked (so the
    /// client sees/logs the request), but the tool call does not block on
    /// its answer -- see `drift_tools::AutoApprovingPrompter`.
    pub fn auto_approves(self) -> bool {
        self == Self::AutoApprove
    }

    /// The stable identifier this mode is exchanged as over ACP
    /// (`session/set_mode`'s `modeId`, and the `id` field of each
    /// `SessionMode` this build advertises in `SessionModeState`). Matches
    /// the same snake_case spelling `config.yaml`'s `permissions.mode`
    /// already uses, so a client and a config file agree on one vocabulary.
    pub fn wire_id(self) -> &'static str {
        match self {
            Self::Enforce => "enforce",
            Self::Ask => "ask",
            Self::Bypass => "bypass",
            Self::Plan => "plan",
            Self::AutoApprove => "auto_approve",
        }
    }

    /// Parses a `session/set_mode` `modeId` string back into a
    /// [`PermissionMode`]. `None` for anything outside the five ids
    /// [`Self::wire_id`] produces -- callers reject an unknown id rather
    /// than silently falling back to a default, so a client typo doesn't
    /// masquerade as a real mode switch.
    pub fn from_wire_id(id: &str) -> Option<Self> {
        match id {
            "enforce" => Some(Self::Enforce),
            "ask" => Some(Self::Ask),
            "bypass" => Some(Self::Bypass),
            "plan" => Some(Self::Plan),
            "auto_approve" => Some(Self::AutoApprove),
            _ => None,
        }
    }

    /// Human-readable name for this mode, for the `name` field of the
    /// `SessionMode` this build advertises in `SessionModeState`.
    pub fn display_name(self) -> &'static str {
        match self {
            Self::Enforce => "Enforce",
            Self::Ask => "Ask",
            Self::Bypass => "Bypass",
            Self::Plan => "Plan",
            Self::AutoApprove => "Auto-approve",
        }
    }

    /// One-sentence description for the `SessionMode` this build advertises
    /// in `SessionModeState`, shown by clients that render mode pickers.
    pub fn description(self) -> &'static str {
        match self {
            Self::Enforce => "A permission matching neither allow nor deny is denied outright.",
            Self::Ask => {
                "A permission gap prompts the client interactively via \
                 session/request_permission."
            }
            Self::Bypass => {
                "Every permission check is skipped entirely; nothing is ever denied \
                 or prompted."
            }
            Self::Plan => {
                "Read/inspect proceeds uninterrupted; any mutating action is denied \
                 outright, never prompted."
            }
            Self::AutoApprove => {
                "A permission gap still notifies the client via \
                 session/request_permission, but the call proceeds without waiting \
                 for a reply."
            }
        }
    }

    /// All five modes, in the fixed order they are advertised in
    /// `SessionModeState.available_modes` -- least to most permissive by
    /// intent, not alphabetical, so a client rendering them in this order
    /// presents a sensible progression.
    pub const ALL: [PermissionMode; 5] =
        [Self::Enforce, Self::Ask, Self::Plan, Self::AutoApprove, Self::Bypass];
}

/// Allow/deny rules for the tool permission system. Patterns use the same
/// syntax as [`drift_core::permissions`] (e.g. `fs:read:*`, `shell:exec:git*`,
/// `http:fetch:https://api.example.com/*`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PermissionsConfig {
    /// Enforcement mode. Default `enforce` (gaps deny). `ask` prompts the
    /// client on gaps via ACP.
    #[serde(default)]
    pub mode: PermissionMode,

    /// Allowed permission patterns. Empty → allow everything not explicitly denied.
    #[serde(default)]
    pub allow: Vec<String>,

    /// Denied permission patterns. Deny takes priority over allow.
    #[serde(default)]
    pub deny: Vec<String>,

    /// How long, in seconds, a permission prompt that nobody can currently
    /// answer waits for one of the session owner's connections to (re)attach
    /// -- a browser reload, a dropped network -- before it is denied. The
    /// reattaching connection is shown the prompt again. `0` denies at once,
    /// which is how a single dropped connection behaved before prompts were
    /// broadcast.
    #[serde(default = "default_approval_grace_seconds")]
    pub approval_grace_seconds: u64,
}

fn default_approval_grace_seconds() -> u64 {
    60
}

impl Default for PermissionsConfig {
    fn default() -> Self {
        Self {
            mode: PermissionMode::default(),
            allow: Vec::new(),
            deny: Vec::new(),
            approval_grace_seconds: default_approval_grace_seconds(),
        }
    }
}

/// Settings for the browser-facing WebSocket/HTTP transport.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct WebConfig {
    /// Cookie-login settings. Deliberately untyped here: the schema belongs to
    /// the optional `drift-web-auth` crate (see [`WebConfig::auth_users_configured`]),
    /// so a build without the `web-auth` feature carries none of it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth: Option<serde_yaml::Value>,

    /// Optional outbound SSH reverse tunnel exposing `--listen` on a trusted
    /// relay host (only permitted when `web-auth` login is active).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub forward: Option<WebForwardConfig>,

    /// Reverse-proxy IPs/CIDRs whose `X-Forwarded-For` and `X-Forwarded-Proto`
    /// headers are trusted (same syntax as `--trust-proxy`). Used when
    /// `--trust-proxy` is not passed on the command line.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub trust_proxy: Vec<String>,
}

fn default_forward_remote_bind() -> String {
    "127.0.0.1".to_string()
}

/// Configuration for `web.forward`: an outbound SSH reverse tunnel exposing
/// `drift acp --listen` on a trusted relay host.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WebForwardConfig {
    /// Enable the reverse tunnel when `drift acp --listen` starts.
    #[serde(default)]
    pub enabled: bool,

    /// SSH destination (`user@host` or an SSH config host alias).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,

    /// Remote port to bind on the relay host.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_port: Option<u16>,

    /// Bind address on the relay host (default: `127.0.0.1`).
    #[serde(default = "default_forward_remote_bind")]
    pub remote_bind: String,

    /// Optional SSH port on the relay host.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ssh_port: Option<u16>,

    /// Optional path to an SSH private key file (`-i`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identity_file: Option<std::path::PathBuf>,

    /// Optional path to an SSH agent Unix socket (`SSH_AUTH_SOCK`) used to
    /// sign the tunnel connection instead of reading a private key file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_socket: Option<std::path::PathBuf>,

    /// Proxy for the SSH connection, instead of the one in the SSH config:
    /// `socks5://host:port`, `http://host:port`, or `none` for no proxy.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proxy: Option<String>,
}

impl WebConfig {
    /// True when `web.auth.users` names at least one user -- i.e. the operator
    /// has asked for login. A build that cannot provide login must treat this
    /// as a startup error: quietly serving without it would expose a server
    /// the operator believes is protected.
    pub fn auth_users_configured(&self) -> bool {
        let Some(auth) = &self.auth else {
            return false;
        };
        let users = auth
            .get("users")
            .and_then(serde_yaml::Value::as_mapping)
            .is_some_and(|m| !m.is_empty());
        let oauth = auth
            .get("oauth")
            .and_then(serde_yaml::Value::as_mapping)
            .is_some_and(|m| !m.is_empty());
        users || oauth
    }

    /// The web user that the programs of this machine's user act for: the first of
    /// `web.auth.host_owners`, or else the only user there is.
    pub fn local_owner(&self) -> Option<String> {
        let auth = self.auth.as_ref()?;
        let name = |v: &serde_yaml::Value| {
            v.as_str().map(str::trim).filter(|n| !n.is_empty()).map(str::to_string)
        };
        let owners = auth.get("host_owners").and_then(serde_yaml::Value::as_sequence);
        if let Some(first) = owners.and_then(|list| list.iter().find_map(name)) {
            return Some(first);
        }
        let mapping = |v: Option<&serde_yaml::Value>| {
            v.and_then(serde_yaml::Value::as_mapping).cloned().unwrap_or_default()
        };
        let mut users: std::collections::BTreeSet<String> =
            mapping(auth.get("users")).keys().filter_map(name).collect();
        for (_, provider) in mapping(auth.get("oauth")) {
            users.extend(mapping(provider.get("users")).values().filter_map(name));
        }
        users.pop_first().filter(|_| users.is_empty())
    }

    /// True when the caller is allowed to view host-global resources such as
    /// `~/.drift/mcp.yaml`, `~/.claude/skills/`, `~/.agents/skills/`, and host
    /// peers. Unauthenticated local callers (`None`) are always host owners;
    /// authenticated callers must be explicitly listed in
    /// `web.auth.host_owners`.
    pub fn is_host_owner(&self, owner: Option<&str>) -> bool {
        let Some(owner) = owner else {
            return true;
        };
        let Some(auth) = &self.auth else {
            return false;
        };
        let needle = owner.trim();
        if needle.is_empty() {
            return false;
        }
        auth.get("host_owners").and_then(serde_yaml::Value::as_sequence).is_some_and(|list| {
            list.iter().filter_map(serde_yaml::Value::as_str).any(|entry| entry.trim() == needle)
        })
    }
}

/// Opt-in safety policy. Defaults preserve historical permissive behavior.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SecurityConfig {
    /// When true, `web_fetch`/`web_download` reject URLs that resolve to
    /// private, loopback, or link-local addresses (SSRF / metadata protection).
    /// Ignored (no-op) when `http_proxy` is set -- see that field's doc.
    #[serde(default)]
    pub block_private_network: bool,

    /// When true, filesystem permission checks additionally canonicalize an
    /// existing target (resolving symlinks) and re-check the resolved path
    /// against the policy, closing the symlink-escape gap. Default false keeps
    /// the lexical-normalization contract unchanged.
    #[serde(default)]
    pub canonicalize_symlinks: bool,

    /// Optional HTTP/SOCKS proxy URL (e.g. `http://user:pass@host:port`,
    /// `socks5://host:port`) used by `web_fetch`/`web_download`/`web_crawl`
    /// for all outbound requests. `None` (default) makes no proxied
    /// requests -- this is independent of the LLM provider's own
    /// `http_proxy`/`https_proxy` profile settings, which only affect the
    /// provider client, not these tools. Not read from `HTTP_PROXY`/
    /// `HTTPS_PROXY` env vars automatically; must be set explicitly here.
    ///
    /// When set, `block_private_network`'s DNS-resolution SSRF check is
    /// skipped for these tools: that check resolves and validates the
    /// *target* URL's own address directly, which is meaningless once a
    /// proxy does its own resolution, and would incorrectly reject
    /// legitimate requests to an internal target the proxy is specifically
    /// set up to reach.
    #[serde(default)]
    pub http_proxy: Option<String>,
}

/// A named credential, referenced from one or more `providers:` entries
/// via `credential: <name>`. Holds exactly the fields that identify and
/// authenticate against one underlying account/token -- `api_key` and
/// `auth_type` moved here from [`ProviderConfig`] -- plus the concurrency
/// policy for that account (`max_concurrency`), so any number of provider
/// entries pointing at the same credential automatically share the same
/// serialization behavior with no risk of their copies drifting out of
/// sync.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CredentialConfig {
    /// The credential itself, e.g. an API key or OAuth access token.
    #[serde(default)]
    pub api_key: Option<String>,

    /// Authentication type for this credential.
    /// - "api-key" (default): sends `x-api-key` header
    /// - "bearer": sends `Authorization: Bearer <token>` header (OAuth tokens)
    ///
    /// When omitted for an `anthropic`/`anthropic-compatible` provider,
    /// this is auto-detected from `api_key`'s shape: a value prefixed
    /// `sk-ant-oat` (Anthropic's OAuth access token prefix) selects
    /// "bearer" automatically; any other value keeps "api-key". Set this
    /// explicitly to override the detection in either direction.
    #[serde(default)]
    pub auth_type: Option<String>,

    /// Maximum number of requests against this credential that may be in
    /// flight at once, across every `drift` process on this machine (see
    /// [`drift_provider::DriftProviderConfig::max_concurrency`]). Enforced
    /// via a cross-process OS-level advisory lock keyed by this
    /// credential's own name -- every provider entry referencing this
    /// credential automatically serializes against every other one that
    /// does, with no separate key to keep in sync. `None` (the default)
    /// disables serialization entirely: requests against this credential
    /// are never held back regardless of how many run concurrently.
    #[serde(default)]
    pub max_concurrency: Option<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProviderConfig {
    /// Provider type (openai, anthropic, anthropic_compatible, etc.).
    /// Defaults to the provider key name if not set.
    #[serde(default)]
    pub r#type: Option<String>,

    /// Model name
    #[serde(default)]
    pub model: Option<String>,

    /// API key (optional — falls back to env var). Ignored when
    /// `credential` is set (the named credential's own `api_key` is used
    /// instead) -- kept for providers that don't need to share a
    /// credential with any other provider entry.
    #[serde(default)]
    pub api_key: Option<String>,

    /// Authentication type for this provider.
    /// - "api-key" (default): sends `x-api-key` header
    /// - "bearer": sends `Authorization: Bearer <token>` header (OAuth tokens)
    ///
    /// When omitted for an `anthropic`/`anthropic-compatible` provider, this
    /// is auto-detected from `api_key`'s shape: a value prefixed
    /// `sk-ant-oat` (Anthropic's OAuth access token prefix) selects
    /// "bearer" automatically; any other value keeps "api-key". Set this
    /// explicitly to override the detection in either direction. Ignored
    /// when `credential` is set (the named credential's own `auth_type`
    /// is used instead).
    #[serde(default)]
    pub auth_type: Option<String>,

    /// Optional reference to a named entry in the top-level `credentials:`
    /// map. When set, that credential's `api_key`/`auth_type`/
    /// `max_concurrency` are used for this provider instead of this
    /// struct's own `api_key`/`auth_type` fields (which are then ignored)
    /// -- see [`CredentialConfig`]. Two or more provider entries
    /// referencing the *same* credential name automatically share that
    /// credential's concurrency serialization; unset (the default) means
    /// this provider entry supplies its own `api_key`/`auth_type` directly
    /// and is never serialized against any other provider entry.
    #[serde(default)]
    pub credential: Option<String>,

    /// Custom base URL
    #[serde(default)]
    pub base_url: Option<String>,

    /// When true, streaming requests to this (OpenAI chat-completions style)
    /// provider include `stream_options: { include_usage: true }` so the
    /// terminal SSE chunk carries token usage. Default false: some
    /// OpenAI-compatible endpoints reject the field, so it stays opt-in.
    #[serde(default)]
    pub stream_include_usage: bool,

    /// Total context-window size of the model (input side), in tokens.
    /// Reported to ACP clients as the usage denominator (`UsageUpdate.size`)
    /// so they can show a "tokens used / context window" budget, and used to
    /// derive a default `max_tokens` when that field is unset. Unset (`None`)
    /// means unknown — clients then receive `0` and display no budget.
    #[serde(default)]
    pub context_window: Option<u32>,

    /// Maximum number of tokens the model may generate per response (output
    /// side). Unset (`None`) derives a default from `context_window` (1/8 of
    /// the window, clamped to [4096, 32768]); when neither is set the
    /// provider's own default applies.
    #[serde(default)]
    pub max_tokens: Option<u32>,

    /// Anthropic-compatible providers only: when true, assistant tool calls
    /// and tool results are flattened into plain-text messages (the legacy
    /// wire format) instead of native `tool_use` / `tool_result` content
    /// blocks. Default false (native blocks); enable only for endpoints that
    /// reject block-structured message content.
    #[serde(default)]
    pub flatten_tool_messages: bool,

    /// Anthropic native (bearer) only: custom Anthropic-Beta header value.
    /// When unset, the built-in default (current Claude Code beta flags) is used.
    #[serde(default)]
    pub anthropic_beta: Option<String>,

    /// Anthropic native (bearer) only: Claude Code version advertised in
    /// `User-Agent` and `x-anthropic-billing-header` (`cc_version=<version>`).
    /// When unset, uses the built-in default.
    #[serde(default)]
    pub cc_version: Option<String>,

    /// Anthropic native (bearer) only: Claude Code entrypoint advertised in
    /// `x-anthropic-billing-header` (`cc_entrypoint=<entrypoint>`), `X-App`,
    /// and `User-Agent`. Defaults to `"cli"`.
    #[serde(default)]
    pub cc_entrypoint: Option<String>,

    /// Named profiles applied by default whenever this provider is selected.
    /// Merged left-to-right before any CLI `--profiles` (which are appended
    /// after these and therefore win on field collisions). Each name must
    /// exist in the top-level `profiles:` map — an unknown name is a startup
    /// error, same as an unknown `--profiles` name.
    #[serde(default)]
    pub profiles: Vec<String>,

    /// Per-provider compaction policy overrides. Any field left unset here
    /// inherits the corresponding value from the global `compaction:` block
    /// (see [`DriftConfig::resolve_compaction`]).
    #[serde(default)]
    pub compaction: CompactionOverride,

    /// `type: aliyun` (also `dashscope`, `qwen`) only: the region whose endpoint to use
    /// (`cn-beijing`, `us-virginia`, `ap-southeast-1`, `ap-northeast-1`). Empty or unset is
    /// mainland China. Ignored when `base_url` is set.
    #[serde(default)]
    pub region: Option<String>,

    /// `type: aliyun` only: the workspace id the international regions put in the host name (shown
    /// on the workspace's details page in the Model Studio console). Required by every named
    /// region except `us-virginia`.
    #[serde(default)]
    pub workspace_id: Option<String>,

    /// Extra JSON fields added to the top level of every request body this provider
    /// makes, for settings drift does not model (for Qwen: `enable_thinking`, `top_k`, ...). Applies
    /// to `openai`, `openai-compatible`, `aliyun`, `deepseek` and `llama`/`ollama` (not the Anthropic
    /// or ChatGPT clients); fields drift sets itself (`model`, `messages`, `tools`, `stream`, ...)
    /// are refused.
    #[serde(default)]
    pub extra_body: serde_json::Map<String, serde_json::Value>,

    /// A second model on the same endpoint and credential, asked once when this provider's main
    /// model rejects a request for lack of capacity (HTTP 429, 408 or 5xx). Not used for requests
    /// the main model rejected as wrong (400, 401, 403, 404). Per request: the next request tries
    /// the main model again.
    #[serde(default)]
    pub fallback_model: Option<String>,

    /// What work this provider is meant for, in a few words. The `delegate` tool lists the
    /// providers that say so, which is how a model learns that it can hand work to another one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub use_for: Option<String>,

    /// Whether this provider's "thinking mode" requires every replayed
    /// assistant message to carry a `reasoning_content` field, even an empty
    /// one, rather than omitting it on a turn that produced no reasoning.
    /// `None` (the default) uses the built-in default -- true only for
    /// DeepSeek -- via
    /// `DriftProviderConfig::default_requires_reasoning_content`. Set
    /// explicitly to override that default for a specific provider entry,
    /// e.g. a DeepSeek-compatible proxy configured with a different `type`,
    /// or to disable it if a future DeepSeek API relaxes the requirement.
    #[serde(default)]
    pub requires_reasoning_content: Option<bool>,

    /// `type: "openai-chatgpt"` only: overrides the path to drift's own
    /// ChatGPT-subscription credential file (written by `drift auth
    /// chatgpt-login`). When unset, defaults to `~/.drift/chatgpt_auth.json`
    /// -- see [`drift_provider::DriftProviderConfig::chatgpt_auth_path`].
    #[serde(default)]
    pub chatgpt_auth_path: Option<String>,

    /// Default native reasoning effort sent with supported model requests (for example
    /// `low`). See [`drift_provider::DriftProviderConfig::reasoning_effort`].
    #[serde(default)]
    pub reasoning_effort: Option<String>,
    /// Native control dialect for custom gateways; absent uses model auto-detection.
    #[serde(default)]
    pub thinking_control: Option<drift_provider::ThinkingControl>,

    /// Model calls one user turn may make before drift pauses; `0` is unlimited. See
    /// [`drift_provider::DriftProviderConfig::max_generations_per_turn`].
    #[serde(default)]
    pub max_generations_per_turn: Option<u32>,
}

impl ProviderConfig {
    /// Returns the effective provider type: explicit `type` field, or the key name.
    pub fn effective_type(&self, key_name: &str) -> String {
        self.r#type.clone().unwrap_or_else(|| key_name.to_string())
    }
}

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

/// Custom `PATH` configuration in `~/.drift/config.yaml`.
///
/// Accepts either a shorthand list of directories (prepended to `PATH`) or a
/// structured mapping with `prepend`, `append`, and `replace`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum PathConfig {
    /// Shorthand list: treated as `prepend`.
    Prepend(Vec<String>),
    /// Explicit `prepend` / `append` / `replace` controls.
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

impl PathConfig {
    pub fn validate(&self) -> Result<(), String> {
        if let Self::Structured(s) = self
            && s.replace.is_some()
            && (!s.prepend.is_empty() || !s.append.is_empty())
        {
            return Err("`path.replace` cannot be combined with `path.prepend` or `path.append`"
                .to_string());
        }
        Ok(())
    }
}

/// Prose vs. fixed-outline compaction summary. `Structured` asks the model for
/// a fixed set of sections (primary intent, files/code touched, errors/fixes,
/// pending tasks, etc.) so a compacted session stays actionable for
/// continuing engineering work; `Prose` is a free-form summary instruction.
/// Default `Structured`, matching drift's primary use case as an engineering
/// agent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SummaryStyle {
    #[default]
    Structured,
    Prose,
}

/// Global default compaction policy (`DriftConfig.compaction`). Concrete
/// values; each field falls back to its own hardcoded default when the
/// top-level `compaction:` block (or the field within it) is absent, so an
/// entirely absent block reproduces today's exact behavior.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CompactionDefaults {
    /// Master switch for reactive (post-error) compaction. Default true.
    #[serde(default = "default_compaction_enabled")]
    pub enabled: bool,
    /// Number of most-recent messages kept verbatim on the first round.
    /// Halved each subsequent round (floored at 2). Default 8.
    #[serde(default = "default_keep_recent_messages")]
    pub keep_recent_messages: usize,
    /// Maximum compaction+retry rounds before surfacing the original error.
    /// Default 2.
    #[serde(default = "default_max_rounds")]
    pub max_rounds: u32,
    /// Master switch for proactive (pre-emptive, threshold-based) compaction.
    /// Default true.
    #[serde(default = "default_auto_compact")]
    pub auto_compact: bool,
    /// Fraction of `context_window` occupied (by the prior turn's reported
    /// usage) at or above which drift proactively compacts before the next
    /// provider call. Default 0.92.
    #[serde(default = "default_auto_compact_threshold")]
    pub auto_compact_threshold: f32,
    /// Fraction of `context_window` at or above which drift emits an
    /// advisory (non-mutating) notice that the context is filling up.
    /// Default 0.80.
    #[serde(default = "default_auto_compact_warn_threshold")]
    pub auto_compact_warn_threshold: f32,
    /// Compaction summary shape. Default `structured`.
    #[serde(default)]
    pub summary_style: SummaryStyle,
    /// Working-context ceiling in tokens. When set below the model's `context_window`, the
    /// thresholds above are measured against this instead, so a very large window is not filled
    /// before compaction runs. Every model call resends the whole context, so each token kept in
    /// it is billed again on every later call. Unset measures against the full window.
    #[serde(default)]
    pub max_context_tokens: Option<u64>,
}

fn default_compaction_enabled() -> bool {
    true
}
fn default_keep_recent_messages() -> usize {
    8
}
fn default_max_rounds() -> u32 {
    2
}
fn default_auto_compact() -> bool {
    true
}
fn default_auto_compact_threshold() -> f32 {
    0.92
}
fn default_auto_compact_warn_threshold() -> f32 {
    0.80
}

impl Default for CompactionDefaults {
    fn default() -> Self {
        Self {
            enabled: default_compaction_enabled(),
            keep_recent_messages: default_keep_recent_messages(),
            max_rounds: default_max_rounds(),
            auto_compact: default_auto_compact(),
            auto_compact_threshold: default_auto_compact_threshold(),
            auto_compact_warn_threshold: default_auto_compact_warn_threshold(),
            summary_style: SummaryStyle::default(),
            max_context_tokens: None,
        }
    }
}

/// Per-provider sparse override of [`CompactionDefaults`]: every field is
/// `Option`, and an unset field inherits the global default (see
/// [`DriftConfig::resolve_compaction`]). An entirely absent `compaction:`
/// block on a provider is equivalent to all-`None`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CompactionOverride {
    #[serde(default)]
    pub enabled: Option<bool>,
    #[serde(default)]
    pub keep_recent_messages: Option<usize>,
    #[serde(default)]
    pub max_rounds: Option<u32>,
    #[serde(default)]
    pub auto_compact: Option<bool>,
    #[serde(default)]
    pub auto_compact_threshold: Option<f32>,
    #[serde(default)]
    pub auto_compact_warn_threshold: Option<f32>,
    #[serde(default)]
    pub summary_style: Option<SummaryStyle>,
    #[serde(default)]
    pub max_context_tokens: Option<u64>,
}

/// Resolved, concrete compaction policy for one provider — the merge of the
/// global defaults and that provider's overrides. This is the shape consumed
/// by `ServerState` and the compaction orchestration in `acp_server.rs`.
/// Built via [`DriftConfig::resolve_compaction`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CompactionConfig {
    pub enabled: bool,
    pub keep_recent_messages: usize,
    pub max_rounds: u32,
    pub auto_compact: bool,
    pub auto_compact_threshold: f32,
    pub auto_compact_warn_threshold: f32,
    pub summary_style: SummaryStyle,
    pub max_context_tokens: Option<u64>,
}

impl CompactionConfig {
    /// The token count the compaction thresholds are measured against: the working budget when it
    /// is smaller than the model's window, otherwise the window. `0` when neither is known.
    pub fn effective_context_window(&self, context_window: u64) -> u64 {
        match self.max_context_tokens {
            Some(budget) if budget > 0 && (context_window == 0 || budget < context_window) => {
                budget
            }
            _ => context_window,
        }
    }
}

impl Default for CompactionConfig {
    fn default() -> Self {
        let d = CompactionDefaults::default();
        Self {
            enabled: d.enabled,
            keep_recent_messages: d.keep_recent_messages,
            max_rounds: d.max_rounds,
            auto_compact: d.auto_compact,
            auto_compact_threshold: d.auto_compact_threshold,
            auto_compact_warn_threshold: d.auto_compact_warn_threshold,
            summary_style: d.summary_style,
            max_context_tokens: d.max_context_tokens,
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct MemoryConfig {
    /// Soft capacity limit for the global scope (default 50).
    #[serde(default = "MemoryConfig::default_global_capacity")]
    pub global_capacity: usize,
    /// Soft capacity limit for the user scope (default 200).
    #[serde(default = "MemoryConfig::default_user_capacity")]
    pub user_capacity: usize,
    /// Soft capacity limit for the project scope (default 500).
    #[serde(default = "MemoryConfig::default_project_capacity")]
    pub project_capacity: usize,
    /// Soft capacity limit for the session scope (default 100).
    #[serde(default = "MemoryConfig::default_session_capacity")]
    pub session_capacity: usize,
    /// If true, delete the session memories.yml on clean exit.
    #[serde(default)]
    pub cleanup_session_on_exit: bool,
}

impl MemoryConfig {
    fn default_global_capacity() -> usize {
        50
    }
    fn default_user_capacity() -> usize {
        200
    }
    fn default_project_capacity() -> usize {
        500
    }
    fn default_session_capacity() -> usize {
        100
    }
}

impl Default for MemoryConfig {
    fn default() -> Self {
        Self {
            global_capacity: 50,
            user_capacity: 200,
            project_capacity: 500,
            session_capacity: 100,
            cleanup_session_on_exit: false,
        }
    }
}

impl DriftConfig {
    /// Loads `~/.drift/config.yaml`.
    ///
    /// An absent config file is **not** an error: it yields the default
    /// (allow-everything) config, the intended backward-compatible behavior for
    /// users who have never written a policy. But a config file that *exists*
    /// yet cannot be read or parsed is **fatal** — we refuse to start rather
    /// than silently discarding the operator's policy and falling back to
    /// allow-all. Previously a YAML typo in a `permissions.deny` list would make
    /// `serde_yaml::from_str(..).unwrap_or_default()` return the permissive
    /// default, silently disabling every deny rule (a fail-open regression).
    pub fn load() -> Result<Self, ConfigError> {
        Self::load_from(&config_path())
    }

    /// Loads from a specific path. An absent file yields the default config; an
    /// existing-but-unreadable/unparseable file is a fatal [`ConfigError`].
    pub fn load_from(path: &std::path::Path) -> Result<Self, ConfigError> {
        if !path.exists() {
            return Ok(Self::default().with_source(path));
        }
        let contents = std::fs::read_to_string(path)
            .map_err(|source| ConfigError::Read { path: path.to_path_buf(), source })?;
        let parse_error = |source| ConfigError::Parse { path: path.to_path_buf(), source };
        let mut cfg: Self = serde_yaml::from_str(&contents).map_err(parse_error)?;
        let resolved = crate::vault::resolve(&contents)
            .map_err(|message| ConfigError::Validation { path: path.to_path_buf(), message })?;
        if let Some(resolved) = resolved {
            cfg = serde_yaml::from_value(resolved).map_err(parse_error)?;
        }
        if let Some(ref p) = cfg.path {
            p.validate()
                .map_err(|message| ConfigError::Validation { path: path.to_path_buf(), message })?;
        }
        Ok(cfg.with_source(path))
    }

    fn with_source(mut self, path: &std::path::Path) -> Self {
        self.source = Some(std::sync::Arc::new(ConfigSource {
            path: path.to_path_buf(),
            last_good: Default::default(),
        }));
        self
    }

    /// The config as it is on disk now, read on every call, so that edits to `providers:`
    /// apply without a restart. A file that is missing or does not parse (for example, half
    /// written) leaves the last copy that did in effect.
    ///
    /// Meant for resolving providers only: settings such as permissions stay as they were at
    /// startup.
    pub(crate) fn latest(self: &std::sync::Arc<Self>) -> std::sync::Arc<Self> {
        let Some(source) = &self.source else {
            return self.clone();
        };
        let mut last_good = source.last_good.lock().unwrap_or_else(|e| e.into_inner());
        if source.path.exists() {
            match Self::load_from(&source.path) {
                Ok(config) => *last_good = Some(std::sync::Arc::new(config)),
                Err(e) => tracing::warn!("keeping the previous provider config: {e}"),
            }
        }
        last_good.clone().unwrap_or_else(|| self.clone())
    }

    /// The providers that say what they are for: name, model and purpose, by name. The order is
    /// fixed because the list is part of every request, and a change would cost its cached prefix.
    pub(crate) fn providers_with_a_use(&self) -> Vec<(&str, &str, String)> {
        let mut found: Vec<_> = self
            .providers
            .iter()
            .filter_map(|(name, provider)| {
                let purpose = provider.use_for.as_deref()?;
                let purpose = purpose.split_whitespace().collect::<Vec<_>>().join(" ");
                let purpose: String = purpose.chars().take(MAX_USE_FOR).collect();
                (!purpose.is_empty())
                    .then(|| (name.as_str(), provider.model.as_deref().unwrap_or(name), purpose))
            })
            .collect();
        found.sort();
        found
    }

    /// Resolves `config.yaml`'s `path` setting against the current process
    /// `PATH` and `HOME`. Returns `None` when no `path` customization is
    /// configured.
    pub fn resolve_path(&self) -> Option<OsString> {
        let base = std::env::var_os("PATH");
        let home = home_dir();
        self.resolve_path_with(base.as_deref(), home.as_deref())
    }

    /// Pure/testable helper for [`Self::resolve_path`].
    pub fn resolve_path_with(
        &self,
        base_path: Option<&OsStr>,
        home: Option<&Path>,
    ) -> Option<OsString> {
        let cfg = self.path.as_ref()?;
        let (prepend, append, replace): (&[String], &[String], Option<&[String]>) = match cfg {
            PathConfig::Prepend(list) => (list.as_slice(), &[], None),
            PathConfig::Structured(s) => {
                (s.prepend.as_slice(), s.append.as_slice(), s.replace.as_deref())
            }
        };

        let mut seen = HashSet::<PathBuf>::new();
        let mut out = Vec::<PathBuf>::new();

        let mut push_unique = |p: PathBuf, warn_if_missing: bool| {
            if p.as_os_str().is_empty() {
                return;
            }
            if warn_if_missing {
                if p.is_relative() {
                    tracing::warn!(path = %p.display(), "Configured PATH entry is relative");
                } else if !p.exists() {
                    tracing::warn!(path = %p.display(), "Configured PATH entry does not exist");
                }
            }
            if seen.insert(p.clone()) {
                out.push(p);
            }
        };

        if let Some(replace_entries) = replace {
            for entry in replace_entries {
                if let Some(expanded) = expand_path_entry(entry, home) {
                    push_unique(expanded, true);
                }
            }
        } else {
            for entry in prepend {
                if let Some(expanded) = expand_path_entry(entry, home) {
                    push_unique(expanded, true);
                }
            }
            if let Some(base) = base_path {
                for p in std::env::split_paths(base) {
                    push_unique(p, false);
                }
            }
            for entry in append {
                if let Some(expanded) = expand_path_entry(entry, home) {
                    push_unique(expanded, true);
                }
            }
        }

        match std::env::join_paths(out) {
            Ok(joined) => Some(joined),
            Err(err) => {
                tracing::warn!("Failed to join configured PATH entries: {err}");
                None
            }
        }
    }

    /// Builds the [`PermissionSet`] enforced on tool execution.
    ///
    /// - No `permissions` section → allow everything (`*`), backward compatible.
    /// - Section present with empty `allow` → allow everything except `deny`
    ///   patterns (deny-list mode).
    /// - Section present with non-empty `allow` → only those patterns are
    ///   permitted, minus any `deny` patterns (deny wins).
    pub fn permission_set(&self) -> PermissionSet {
        match &self.permissions {
            None => PermissionSet::from_allowed_patterns(["*"]),
            Some(p) => {
                let mut set = PermissionSet::new();
                if p.allow.is_empty() {
                    set.allow("*");
                } else {
                    for pattern in &p.allow {
                        set.allow(pattern.clone());
                    }
                }
                for pattern in &p.deny {
                    set.deny(pattern.clone());
                }
                set
            }
        }
    }

    /// The configured [`PermissionMode`]; `Enforce` when no `permissions`
    /// section is present.
    pub fn permission_mode(&self) -> PermissionMode {
        self.permissions.as_ref().map(|p| p.mode).unwrap_or_default()
    }

    /// Whether file-modifying tools report their changes. See
    /// [`DriftConfig::emit_file_diffs`]; off unless set (or switched on for
    /// the web UI by [`DriftConfig::with_web_ui_defaults`]).
    /// The most background tasks one session may have running; see [`Self::max_background_tasks`].
    pub fn resolved_max_background_tasks(&self) -> usize {
        self.max_background_tasks.unwrap_or(crate::background_exec::DEFAULT_MAX_BACKGROUND_TASKS)
    }

    pub fn code_mode_enabled(&self) -> bool {
        self.code_mode.unwrap_or(true)
    }

    pub fn emits_file_diffs(&self) -> bool {
        self.emit_file_diffs.unwrap_or(false)
    }

    /// The configuration to run with when the bundled web UI is being served:
    /// the UI's changes panel needs file diffs, so they default to on --
    /// unless the operator chose either way explicitly.
    pub fn with_web_ui_defaults(&self) -> DriftConfig {
        DriftConfig { emit_file_diffs: self.emit_file_diffs.or(Some(true)), ..self.clone() }
    }

    /// How long a permission prompt nobody can currently answer waits for the
    /// session owner to reconnect before it is denied. See
    /// [`PermissionsConfig::approval_grace_seconds`].
    pub fn approval_grace(&self) -> std::time::Duration {
        std::time::Duration::from_secs(
            self.permissions
                .as_ref()
                .map_or_else(default_approval_grace_seconds, |p| p.approval_grace_seconds),
        )
    }

    /// The effective inline byte budget for tool results, applying
    /// [`DEFAULT_TOOL_RESULT_MAX_INLINE_BYTES`] when unconfigured.
    pub fn resolved_tool_result_max_inline_bytes(&self) -> usize {
        self.tool_result_max_inline_bytes.unwrap_or(DEFAULT_TOOL_RESULT_MAX_INLINE_BYTES)
    }

    /// The effective default tool-call timeout in seconds, applying
    /// [`DEFAULT_TOOL_TIMEOUT_SECS`] when unconfigured.
    pub fn resolved_tool_timeout_secs(&self) -> u64 {
        self.tool_timeout_seconds.unwrap_or(DEFAULT_TOOL_TIMEOUT_SECS)
    }

    /// Resolves the effective compaction policy for `provider_key`: the
    /// global `compaction:` defaults, with any field the provider's own
    /// `compaction:` block sets explicitly taking priority. A provider with
    /// no `compaction:` block, or no config for `provider_key` at all,
    /// resolves to the global defaults unchanged.
    pub fn resolve_compaction(&self, provider_key: &str) -> CompactionConfig {
        let global = &self.compaction;
        let over = self.providers.get(provider_key).map(|p| &p.compaction);
        CompactionConfig {
            enabled: over.and_then(|o| o.enabled).unwrap_or(global.enabled),
            keep_recent_messages: over
                .and_then(|o| o.keep_recent_messages)
                .unwrap_or(global.keep_recent_messages),
            max_rounds: over.and_then(|o| o.max_rounds).unwrap_or(global.max_rounds),
            auto_compact: over.and_then(|o| o.auto_compact).unwrap_or(global.auto_compact),
            auto_compact_threshold: over
                .and_then(|o| o.auto_compact_threshold)
                .unwrap_or(global.auto_compact_threshold),
            auto_compact_warn_threshold: over
                .and_then(|o| o.auto_compact_warn_threshold)
                .unwrap_or(global.auto_compact_warn_threshold),
            summary_style: over.and_then(|o| o.summary_style).unwrap_or(global.summary_style),
            max_context_tokens: over
                .and_then(|o| o.max_context_tokens)
                .or(global.max_context_tokens),
        }
    }

    /// Builds the strict policy used in `ask` mode for both registry
    /// enforcement and gap classification: allow/deny patterns are taken
    /// verbatim with **no** `*` injection, so a permission matching neither
    /// list stays a gap (and, on the streaming path, denies — fail safe).
    pub fn classify_permission_set(&self) -> PermissionSet {
        let mut set = PermissionSet::new();
        if let Some(p) = &self.permissions {
            for pattern in &p.allow {
                set.allow(pattern.clone());
            }
            for pattern in &p.deny {
                set.deny(pattern.clone());
            }
        }
        set
    }

    /// Resolve provider name: CLI arg > config default_provider > "openai"
    pub fn resolve_provider(&self, cli_provider: Option<&str>) -> String {
        cli_provider
            .map(String::from)
            .or_else(|| self.default_provider.clone())
            .unwrap_or_else(|| "openai".to_string())
    }

    /// Resolve model for a given provider and optional CLI override.
    pub fn resolve_model(&self, provider: &str, cli_model: Option<&str>) -> String {
        cli_model
            .map(String::from)
            .or_else(|| self.providers.get(provider).and_then(|p| p.model.clone()))
            .unwrap_or_else(|| "gpt-4o".to_string())
    }

    /// Returns the named credential a provider entry references via
    /// `credential: <name>`, if any and if that name actually exists in
    /// the top-level `credentials:` map. `None` when the provider entry
    /// has no `credential:` reference, references an unknown name (a
    /// startup validation concern, not silently ignored -- see
    /// `resolve_api_key`'s doc for how callers should react), or the
    /// provider itself is unknown.
    fn resolve_credential(&self, provider: &str) -> Option<&CredentialConfig> {
        let name = self.providers.get(provider)?.credential.as_ref()?;
        self.credentials.get(name)
    }

    /// Resolve API key: CLI > credential (if `credential:` is set) >
    /// provider config's own `api_key` > env var. Returns None if nothing
    /// is configured (provider-specific env var is checked by caller).
    pub fn resolve_api_key(&self, provider: &str, cli_key: Option<&str>) -> Option<String> {
        if let Some(k) = cli_key {
            return Some(k.to_string());
        }
        if let Some(cred) = self.resolve_credential(provider) {
            return cred.api_key.clone();
        }
        self.providers.get(provider).and_then(|p| p.api_key.clone())
    }

    /// Resolve auth type: credential (if `credential:` is set) > provider
    /// config's own `auth_type`. Unlike `resolve_api_key`, there is no CLI
    /// override for auth type.
    pub fn resolve_auth_type(&self, provider: &str) -> Option<String> {
        if let Some(cred) = self.resolve_credential(provider) {
            return cred.auth_type.clone();
        }
        self.providers.get(provider).and_then(|p| p.auth_type.clone())
    }

    /// Resolve this provider's concurrency serialization: `(key,
    /// max_concurrency)`, derived entirely from its `credential:`
    /// reference (a provider with no `credential:` set, or one whose
    /// credential has no `max_concurrency`, is never serialized) -- the
    /// key is simply the credential's own name, so every provider entry
    /// referencing the same credential automatically shares it. `None`
    /// when this provider should not be serialized at all.
    pub fn resolve_concurrency(&self, provider: &str) -> Option<(String, u32)> {
        let name = self.providers.get(provider)?.credential.as_ref()?;
        let cred = self.credentials.get(name)?;
        let max_concurrency = cred.max_concurrency?;
        Some((name.clone(), max_concurrency))
    }

    /// Resolve base URL: CLI > provider config.
    pub fn resolve_base_url(&self, provider: &str, cli_url: Option<&str>) -> Option<String> {
        cli_url
            .map(String::from)
            .or_else(|| self.providers.get(provider).and_then(|p| p.base_url.clone()))
    }

    /// Resolve --profiles p1,p2,... into merged proxy URLs and env vars.
    /// Returns (http_proxy, https_proxy, merged_env).
    /// Profiles merge left-to-right: later wins on field collision.
    pub fn resolve_profiles(&self, names: &[String]) -> Result<ResolvedProfiles, String> {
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

    /// Resolves the profiles to apply for `provider`: the provider's own
    /// `profiles:` list (its defaults, applied first) followed by any CLI
    /// `--profiles` names. Since [`resolve_profiles`](Self::resolve_profiles)
    /// merges left-to-right with later entries winning on field collisions,
    /// an explicit `--profiles` flag always overrides the provider's
    /// defaults. Validation of the names themselves happens in
    /// `resolve_profiles` (unknown name → startup error).
    pub fn resolve_provider_profiles(
        &self,
        provider: &str,
        cli_profiles: &[String],
    ) -> Result<ResolvedProfiles, String> {
        let mut names: Vec<String> =
            self.providers.get(provider).map(|p| p.profiles.clone()).unwrap_or_default();
        names.extend(cli_profiles.iter().cloned());
        self.resolve_profiles(&names)
    }

    /// Builds a [`DriftProviderConfig`] for a named `providers:` entry,
    /// applying every field this config supports (model, api key, base URL,
    /// auth type, Anthropic beta header, reasoning-content requirement,
    /// stream/flatten-tool-message flags, context window, max tokens, and
    /// the provider's own `profiles:` defaults merged with `cli_profiles`)
    /// -- the single source of truth for "what does provider X actually
    /// resolve to", shared by every call site that needs to construct a
    /// [`drift_provider::DriftProvider`] from `config.yaml` alone: process
    /// startup (`main.rs`, `chat.rs`, `run.rs`) and the `delegate` tool's
    /// own provider selection (which reuses this instead of duplicating
    /// the resolution logic a fourth time).
    ///
    /// CLI overrides (`cli_model`/`cli_api_key`/`cli_base_url`) are `None`
    /// for the `delegate` tool's use (there is no CLI at that point) but
    /// kept as parameters so this one function still serves startup's own
    /// CLI-override needs identically to the previous per-call-site code.
    ///
    /// Also applies `cli_profiles`' resolved `http_proxy`/`https_proxy`
    /// (merged with the provider's own `profiles:` defaults) but -- unlike
    /// process startup -- does **not** set process-wide environment
    /// variables from a profile's `env:` map; a caller building a
    /// provider after startup (e.g. `delegate`) must not mutate the
    /// process environment out from under already-running turns using a
    /// different provider. Startup call sites that still need `env:`
    /// applied continue to do that themselves before calling this.
    #[allow(clippy::too_many_arguments)]
    pub fn build_provider_config_for_named_provider(
        &self,
        provider_name: &str,
        cli_model: Option<&str>,
        cli_api_key: Option<&str>,
        cli_base_url: Option<&str>,
        cli_profiles: &[String],
    ) -> Result<DriftProviderConfig, String> {
        let provider_entry = self.providers.get(provider_name);
        let provider_type = provider_entry
            .map(|pc| pc.effective_type(provider_name))
            .unwrap_or_else(|| provider_name.to_string());
        let model = self.resolve_model(provider_name, cli_model);
        let api_key = self.resolve_api_key(provider_name, cli_api_key);
        let base_url = self.resolve_base_url(provider_name, cli_base_url);
        let stream_include_usage =
            provider_entry.map(|pc| pc.stream_include_usage).unwrap_or(false);
        let (profile_http_proxy, profile_https_proxy, _profile_env) =
            self.resolve_provider_profiles(provider_name, cli_profiles)?;

        let mut config = DriftProviderConfig::new(provider_type, model)
            .with_stream_include_usage(stream_include_usage)
            .with_flatten_tool_messages(
                provider_entry.map(|pc| pc.flatten_tool_messages).unwrap_or(false),
            );
        if let Some(cw) = provider_entry.and_then(|pc| pc.context_window) {
            config = config.with_context_window(cw);
        }
        if let Some(mt) = provider_entry.and_then(|pc| pc.max_tokens) {
            config = config.with_max_tokens(mt);
        }
        if let Some(k) = api_key {
            config = config.with_api_key(k);
        }
        if let Some(url) = base_url {
            config = config.with_base_url(url);
        }
        if let Some(auth_type) = self.resolve_auth_type(provider_name) {
            config = config.with_auth_type(auth_type);
        }
        if let Some(beta) = provider_entry.and_then(|p| p.anthropic_beta.clone()) {
            config = config.with_anthropic_beta(beta);
        }
        if let Some(version) = provider_entry.and_then(|p| p.cc_version.clone()) {
            config = config.with_cc_version(version);
        }
        if let Some(entrypoint) = provider_entry.and_then(|p| p.cc_entrypoint.clone()) {
            config = config.with_cc_entrypoint(entrypoint);
        }
        if let Some(rrc) = provider_entry.and_then(|p| p.requires_reasoning_content) {
            config = config.with_requires_reasoning_content(rrc);
        }
        if let Some(path) = provider_entry.and_then(|p| p.chatgpt_auth_path.clone()) {
            config = config.with_chatgpt_auth_path(path);
        }
        config.thinking_control = provider_entry.and_then(|p| p.thinking_control);
        if let Some(effort) = provider_entry.and_then(|p| p.reasoning_effort.clone()) {
            drift_provider::DriftProviderConfig::validate_reasoning_effort(&effort)
                .map_err(|e| format!("provider {provider_name:?}: {e}"))?;
            config = config.with_reasoning_effort(effort);
        }
        if let Some(limit) = provider_entry.and_then(|p| p.max_generations_per_turn) {
            config = config.with_max_generations_per_turn(limit);
        }
        if let Some(region) = provider_entry.and_then(|p| p.region.clone()) {
            config = config.with_region(region);
        }
        if let Some(workspace) = provider_entry.and_then(|p| p.workspace_id.clone()) {
            config = config.with_workspace_id(workspace);
        }
        if let Some(extra) = provider_entry.map(|p| p.extra_body.clone()).filter(|e| !e.is_empty())
        {
            config = config.with_extra_body(extra);
        }
        if let Some(fallback) = provider_entry.and_then(|p| p.fallback_model.clone()) {
            config = config.with_fallback_model(fallback);
        }
        if let Some((key, max_concurrency)) = self.resolve_concurrency(provider_name) {
            config = config.with_concurrency(key, max_concurrency);
        }
        if let Some(url) = profile_http_proxy {
            config = config.with_http_proxy(url);
        }
        if let Some(url) = profile_https_proxy {
            config = config.with_https_proxy(url);
        }
        Ok(config)
    }
}

pub(crate) fn config_path() -> PathBuf {
    let home = home_dir().unwrap_or_else(|| PathBuf::from("."));
    home.join(CONFIG_DIR).join(CONFIG_FILE)
}

fn expand_path_entry(entry: &str, home: Option<&Path>) -> Option<PathBuf> {
    let trimmed = entry.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed == "~" || trimmed == "$HOME" || trimmed == "${HOME}" {
        return Some(home.map(Path::to_path_buf).unwrap_or_else(|| PathBuf::from(trimmed)));
    }
    for prefix in ["~/", "~\\", "$HOME/", "$HOME\\", "${HOME}/", "${HOME}\\"] {
        if let Some(rest) = trimmed.strip_prefix(prefix) {
            return Some(match home {
                Some(h) => h.join(rest),
                None => PathBuf::from(trimmed),
            });
        }
    }
    Some(PathBuf::from(trimmed))
}

fn home_dir() -> Option<PathBuf> {
    std::env::var("HOME")
        .ok()
        .map(PathBuf::from)
        .or_else(|| std::env::var("USERPROFILE").ok().map(PathBuf::from))
}

#[cfg(test)]
mod tests {
    #[test]
    fn latest_follows_provider_edits_and_keeps_the_last_good_copy() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("config.yaml");
        let startup = std::sync::Arc::new(super::DriftConfig::load_from(&path).expect("absent"));
        assert!(startup.latest().providers.is_empty());

        std::fs::write(&path, "providers:\n  a:\n    model: one\n").expect("write");
        assert_eq!(startup.latest().resolve_model("a", None), "one");

        std::fs::write(&path, "providers:\n  a:\n    model: two\n").expect("write");
        assert_eq!(startup.latest().resolve_model("a", None), "two");

        std::fs::write(&path, "providers: [").expect("write");
        assert_eq!(startup.latest().resolve_model("a", None), "two");

        std::fs::remove_file(&path).expect("remove");
        assert_eq!(startup.latest().resolve_model("a", None), "two");
    }

    use super::*;

    #[test]
    fn only_providers_with_a_purpose_are_listed_in_a_fixed_order() {
        let yaml = "providers:\n  z: {model: big, use_for: 'design,  security review'}\n  \
                    a: {use_for: logs}\n  plain: {model: m}\n  blank: {model: m, use_for: ' '}\n";
        let config: DriftConfig = serde_yaml::from_str(yaml).unwrap();
        assert_eq!(
            config.providers_with_a_use(),
            [("a", "a", "logs".to_string()), ("z", "big", "design, security review".to_string())]
        );
    }

    fn parse(yaml: &str) -> DriftConfig {
        serde_yaml::from_str(yaml).unwrap()
    }

    #[test]
    fn web_auth_is_absent_by_default_and_means_no_login() {
        let cfg: DriftConfig = serde_yaml::from_str("{}").unwrap();
        assert!(cfg.web.auth.is_none());
        assert!(!cfg.web.auth_users_configured());
    }

    #[test]
    fn a_configured_user_is_detected_without_knowing_the_auth_schema() {
        let cfg: DriftConfig =
            serde_yaml::from_str("web:\n  auth:\n    users:\n      alice: \"$argon2id$x\"\n")
                .unwrap();
        assert!(cfg.web.auth_users_configured());
    }

    #[test]
    fn local_programs_act_for_the_host_owner_or_the_only_user() {
        let owner = |yaml: &str| serde_yaml::from_str::<WebConfig>(yaml).unwrap().local_owner();
        assert_eq!(owner("{}"), None);
        assert_eq!(owner("auth: {users: {a: x, b: y}, host_owners: [b, a]}").as_deref(), Some("b"));
        assert_eq!(owner("auth: {users: {a: x}}").as_deref(), Some("a"));
        assert_eq!(owner("auth: {oauth: {github: {users: {'7': rick}}}}").as_deref(), Some("rick"));
        assert_eq!(owner("auth: {users: {a: x}, oauth: {github: {users: {'7': b}}}}"), None);
    }

    #[test]
    fn web_config_is_host_owner_defaults_closed_and_matches_exact_entries() {
        let empty: WebConfig = serde_yaml::from_str("{}").unwrap();
        assert!(empty.is_host_owner(None));
        assert!(!empty.is_host_owner(Some("alice")));

        let configured: WebConfig =
            serde_yaml::from_str("auth:\n  host_owners:\n    - alice\n    - \" bob \"\n").unwrap();
        assert!(configured.is_host_owner(None));
        assert!(configured.is_host_owner(Some("alice")));
        assert!(configured.is_host_owner(Some("bob")));
        assert!(!configured.is_host_owner(Some("charlie")));
        assert!(!configured.is_host_owner(Some("")));
    }

    #[test]
    fn empty_or_userless_auth_blocks_do_not_count_as_login_requested() {
        for yaml in [
            "web:\n  auth: {}\n",
            "web:\n  auth:\n    users: {}\n",
            "web:\n  auth:\n    session_ttl_seconds: 60\n",
            "web:\n  auth: null\n",
        ] {
            let cfg: DriftConfig = serde_yaml::from_str(yaml).unwrap();
            assert!(!cfg.web.auth_users_configured(), "{yaml}");
        }
    }

    /// The policy restricts the agent, and the agent can write `config.yaml`. If the config file could
    /// carry a policy, a user (or the model) could set one that restricts nothing - or, worse for a
    /// supervisor, appear to have one that was never applied. So the file is not a source: a
    /// `worker_policy` key in it is ignored, and `DriftConfig` has no policy unless the worker role
    /// installs one from its own read-only file.
    #[test]
    fn a_policy_cannot_come_from_config_yaml() {
        let cfg: DriftConfig = serde_yaml::from_str(
            "worker_policy:\n  disabled_tools: [delegate]\npermitted_modes: [enforce]\n",
        )
        .unwrap();
        assert!(cfg.worker_policy.is_none(), "config.yaml must not be able to install a policy");
        assert!(DriftConfig::default().worker_policy.is_none());
        // And it never round-trips out either (it is not part of the file format).
        let written = serde_yaml::to_string(&DriftConfig {
            worker_policy: Some(std::sync::Arc::new(drift_core::WorkerPolicy::default())),
            ..Default::default()
        })
        .unwrap();
        assert!(!written.contains("worker_policy"), "{written}");
    }

    #[test]
    fn file_diffs_are_off_unless_asked_for() {
        let unset: DriftConfig = serde_yaml::from_str("{}").unwrap();
        assert!(!unset.emits_file_diffs(), "an unset config must not change the wire");
        assert!(!DriftConfig::default().emits_file_diffs());
        let off: DriftConfig = serde_yaml::from_str("emit_file_diffs: false\n").unwrap();
        assert!(!off.emits_file_diffs());
        let on: DriftConfig = serde_yaml::from_str("emit_file_diffs: true\n").unwrap();
        assert!(on.emits_file_diffs());
    }

    #[test]
    fn serving_the_web_ui_turns_diffs_on_unless_the_operator_chose() {
        let unset: DriftConfig = serde_yaml::from_str("{}").unwrap();
        assert!(unset.with_web_ui_defaults().emits_file_diffs());
        let off: DriftConfig = serde_yaml::from_str("emit_file_diffs: false\n").unwrap();
        assert!(!off.with_web_ui_defaults().emits_file_diffs(), "an explicit false wins");
        let on: DriftConfig = serde_yaml::from_str("emit_file_diffs: true\n").unwrap();
        assert!(on.with_web_ui_defaults().emits_file_diffs());
        // It is a derived copy: the original is not changed.
        assert!(!unset.emits_file_diffs());
    }

    #[test]
    fn parses_default_agent_field() {
        let yaml = "default_agent: general\n";
        let cfg: DriftConfig = serde_yaml::from_str(yaml).unwrap();
        assert_eq!(cfg.default_agent.as_deref(), Some("general"));
    }

    #[test]
    fn default_agent_absent_is_none() {
        let cfg: DriftConfig = serde_yaml::from_str("{}").unwrap();
        assert_eq!(cfg.default_agent, None);
    }

    #[test]
    fn provider_context_window_and_max_tokens_parse() {
        let yaml = r#"
providers:
  p:
    model: m
    context_window: 200000
    max_tokens: 8192
"#;
        let cfg = parse(yaml);
        let p = cfg.providers.get("p").unwrap();
        assert_eq!(p.context_window, Some(200_000));
        assert_eq!(p.max_tokens, Some(8_192));
    }

    #[test]
    fn provider_context_fields_default_to_none() {
        let cfg = parse("providers:\n  p:\n    model: m\n");
        let p = cfg.providers.get("p").unwrap();
        assert_eq!(p.context_window, None);
        assert_eq!(p.max_tokens, None);
    }

    #[test]
    fn build_provider_config_for_named_provider_applies_every_field() {
        let yaml = r#"
default_provider: p
providers:
  p:
    type: anthropic
    model: claude-x
    api_key: sk-test
    base_url: https://example.com/v1
    auth_type: bearer
    anthropic_beta: some-beta
    context_window: 200000
    max_tokens: 8192
    stream_include_usage: true
    flatten_tool_messages: true
    requires_reasoning_content: true
"#;
        let cfg = parse(yaml);
        let config = cfg
            .build_provider_config_for_named_provider("p", None, None, None, &[])
            .expect("should build");
        assert_eq!(config.provider_type, "anthropic");
        assert_eq!(config.model, "claude-x");
        assert_eq!(config.api_key.as_deref(), Some("sk-test"));
        assert_eq!(config.base_url.as_deref(), Some("https://example.com/v1"));
        assert_eq!(config.auth_type.as_deref(), Some("bearer"));
        assert_eq!(config.anthropic_beta.as_deref(), Some("some-beta"));
        assert_eq!(config.context_window, Some(200_000));
        assert_eq!(config.max_tokens, Some(8_192));
        assert!(config.stream_include_usage);
        assert!(config.flatten_tool_messages);
        assert_eq!(config.requires_reasoning_content, Some(true));
    }

    #[test]
    fn an_aliyun_provider_carries_region_workspace_extra_body_and_fallback() {
        let yaml = r#"
default_provider: q
providers:
  q:
    type: aliyun
    model: qwen3.7-plus
    api_key: sk-test
    region: ap-southeast-1
    workspace_id: llm-abc
    fallback_model: qwen3.8-flash
    extra_body:
      enable_thinking: false
      top_k: 20
"#;
        let config = parse(yaml)
            .build_provider_config_for_named_provider("q", None, None, None, &[])
            .expect("should build");
        assert_eq!(config.provider_type, "aliyun");
        assert_eq!(config.region.as_deref(), Some("ap-southeast-1"));
        assert_eq!(config.workspace_id.as_deref(), Some("llm-abc"));
        assert_eq!(config.fallback_model.as_deref(), Some("qwen3.8-flash"));
        assert_eq!(config.extra_body.get("enable_thinking"), Some(&serde_json::json!(false)));
        assert_eq!(config.extra_body.get("top_k"), Some(&serde_json::json!(20)));
        // And the provider it describes can actually be built, with no explicit base_url.
        drift_provider::DriftProvider::new(config).expect("region + workspace build a provider");
    }

    #[test]
    fn the_names_qwen_and_dashscope_are_aliyun_providers_without_a_type_line() {
        for name in ["qwen", "dashscope", "aliyun"] {
            let yaml = format!("providers:\n  {name}:\n    model: qwen-plus\n    api_key: k\n");
            let config = parse(&yaml)
                .build_provider_config_for_named_provider(name, None, None, None, &[])
                .expect("builds");
            assert_eq!(config.provider_type, name);
            drift_provider::DriftProvider::new(config)
                .unwrap_or_else(|e| panic!("{name} should be a working provider type: {e}"));
        }
    }

    #[test]
    fn a_provider_with_none_of_the_new_fields_builds_exactly_as_before() {
        let yaml = "providers:\n  p:\n    type: openai-compatible\n    model: m\n    api_key: k\n    base_url: http://x/v1\n";
        let config = parse(yaml)
            .build_provider_config_for_named_provider("p", None, None, None, &[])
            .unwrap();
        assert!(config.region.is_none() && config.workspace_id.is_none());
        assert!(config.extra_body.is_empty() && config.fallback_model.is_none());
    }

    #[test]
    fn an_unknown_key_next_to_the_new_fields_is_still_accepted_as_before() {
        // The provider block has never rejected unknown keys; adding fields must not start.
        let yaml = "providers:\n  p:\n    type: aliyun\n    model: m\n    api_key: k\n    not_a_field: 1\n";
        assert!(serde_yaml::from_str::<DriftConfig>(yaml).is_ok());
    }

    #[test]
    fn extra_body_that_is_not_a_map_is_rejected_when_the_config_is_read() {
        let yaml = "providers:\n  p:\n    type: aliyun\n    model: m\n    extra_body: [1, 2]\n";
        assert!(serde_yaml::from_str::<DriftConfig>(yaml).is_err());
    }

    #[test]
    fn quota_controls_parse_and_apply_for_a_chatgpt_provider() {
        let yaml = r#"
compaction:
  max_context_tokens: 400000
providers:
  cg:
    type: openai-chatgpt
    model: gpt-5
    reasoning_effort: low
    max_generations_per_turn: 40
  plain:
    type: openai-chatgpt
    model: gpt-5
    compaction:
      max_context_tokens: 250000
  off:
    type: openai-chatgpt
    model: gpt-5
    max_generations_per_turn: 0
"#;
        let cfg = parse(yaml);
        let build = |n: &str| {
            cfg.build_provider_config_for_named_provider(n, None, None, None, &[]).unwrap()
        };
        assert_eq!(build("cg").reasoning_effort.as_deref(), Some("low"));
        assert_eq!(build("cg").effective_max_generations_per_turn(), Some(40));
        assert_eq!(build("plain").reasoning_effort, None);
        assert_eq!(
            build("plain").effective_max_generations_per_turn(),
            Some(drift_provider::DriftProviderConfig::DEFAULT_CHATGPT_GENERATIONS_PER_TURN),
            "a subscription is capped unless the user says otherwise"
        );
        assert_eq!(build("off").effective_max_generations_per_turn(), None);
        assert_eq!(cfg.resolve_compaction("cg").max_context_tokens, Some(400_000));
        assert_eq!(cfg.resolve_compaction("plain").max_context_tokens, Some(250_000));
    }

    #[test]
    fn only_a_chatgpt_provider_gets_a_default_generation_budget() {
        let cfg = parse("providers:\n  a:\n    type: anthropic\n    model: m\n");
        let config =
            cfg.build_provider_config_for_named_provider("a", None, None, None, &[]).unwrap();
        assert_eq!(config.effective_max_generations_per_turn(), None);
    }

    #[test]
    fn a_malformed_reasoning_effort_is_rejected_at_startup_with_the_provider_named() {
        let cfg = parse(
            "providers:\n  cg:\n    type: openai-chatgpt\n    model: m\n    reasoning_effort: \"low\\nx\"\n",
        );
        let err =
            cfg.build_provider_config_for_named_provider("cg", None, None, None, &[]).unwrap_err();
        assert!(err.contains("cg") && err.contains("reasoning_effort"), "{err}");
    }

    #[test]
    fn the_effective_window_is_the_smaller_of_budget_and_model_window() {
        let with = |m| CompactionConfig { max_context_tokens: m, ..CompactionConfig::default() };
        assert_eq!(with(None).effective_context_window(1_000), 1_000);
        assert_eq!(with(Some(400)).effective_context_window(1_000), 400);
        assert_eq!(with(Some(5_000)).effective_context_window(1_000), 1_000);
        assert_eq!(with(Some(400)).effective_context_window(0), 400);
        assert_eq!(with(Some(0)).effective_context_window(1_000), 1_000);
        assert_eq!(with(None).effective_context_window(0), 0);
    }

    #[test]
    fn build_provider_config_for_named_provider_applies_chatgpt_auth_path() {
        let yaml = r#"
providers:
  cg:
    type: openai-chatgpt
    model: gpt-5
    chatgpt_auth_path: /custom/path/auth.json
"#;
        let cfg = parse(yaml);
        let config = cfg
            .build_provider_config_for_named_provider("cg", None, None, None, &[])
            .expect("should build");
        assert_eq!(config.provider_type, "openai-chatgpt");
        assert_eq!(config.chatgpt_auth_path.as_deref(), Some("/custom/path/auth.json"));
        // No api_key is required for this provider type.
        assert_eq!(config.api_key, None);
    }

    #[test]
    fn build_provider_config_for_named_provider_concurrency_key_defaults_to_none() {
        let cfg = parse("providers:\n  p:\n    model: m\n");
        let config = cfg
            .build_provider_config_for_named_provider("p", None, None, None, &[])
            .expect("should build");
        assert_eq!(config.concurrency_key, None);
    }

    #[test]
    fn build_provider_config_for_named_provider_applies_credential_api_key_and_auth_type() {
        let yaml = r#"
credentials:
  claude-max:
    api_key: sk-ant-oat01-shared-token
    auth_type: bearer
providers:
  p:
    type: anthropic
    model: claude-x
    credential: claude-max
"#;
        let cfg = parse(yaml);
        let config = cfg
            .build_provider_config_for_named_provider("p", None, None, None, &[])
            .expect("should build");
        assert_eq!(config.api_key.as_deref(), Some("sk-ant-oat01-shared-token"));
        assert_eq!(config.auth_type.as_deref(), Some("bearer"));
    }

    #[test]
    fn build_provider_config_for_named_provider_credential_max_concurrency_becomes_concurrency_key()
    {
        let yaml = r#"
credentials:
  claude-max:
    api_key: sk-test
    max_concurrency: 2
providers:
  a:
    model: m1
    credential: claude-max
  b:
    model: m2
    credential: claude-max
"#;
        let cfg = parse(yaml);
        let config_a = cfg
            .build_provider_config_for_named_provider("a", None, None, None, &[])
            .expect("should build");
        let config_b = cfg
            .build_provider_config_for_named_provider("b", None, None, None, &[])
            .expect("should build");
        // Both provider entries reference the same credential, so they must
        // resolve to the exact same concurrency_key -- this is the whole
        // point of moving max_concurrency onto the credential instead of
        // each provider entry repeating its own copy of the same string.
        assert_eq!(config_a.concurrency_key.as_deref(), Some("claude-max"));
        assert_eq!(config_a.concurrency_key, config_b.concurrency_key);
        assert_eq!(config_a.max_concurrency, 2);
        assert_eq!(config_b.max_concurrency, 2);
    }

    #[test]
    fn build_provider_config_for_named_provider_credential_without_max_concurrency_is_not_serialized()
     {
        let yaml = r#"
credentials:
  claude-max:
    api_key: sk-test
providers:
  p:
    model: m
    credential: claude-max
"#;
        let cfg = parse(yaml);
        let config = cfg
            .build_provider_config_for_named_provider("p", None, None, None, &[])
            .expect("should build");
        assert_eq!(config.concurrency_key, None);
    }

    #[test]
    fn provider_without_credential_is_unaffected_by_unrelated_credentials() {
        let yaml = r#"
credentials:
  claude-max:
    api_key: sk-shared
    max_concurrency: 1
providers:
  p:
    model: m
    api_key: sk-own-key
"#;
        let cfg = parse(yaml);
        let config = cfg
            .build_provider_config_for_named_provider("p", None, None, None, &[])
            .expect("should build");
        assert_eq!(config.api_key.as_deref(), Some("sk-own-key"));
        assert_eq!(config.concurrency_key, None);
    }

    #[test]
    fn build_provider_config_for_named_provider_cli_overrides_win() {
        let cfg = parse("providers:\n  p:\n    model: default-model\n    api_key: default-key\n");
        let config = cfg
            .build_provider_config_for_named_provider(
                "p",
                Some("cli-model"),
                Some("cli-key"),
                Some("https://cli.example.com"),
                &[],
            )
            .expect("should build");
        assert_eq!(config.model, "cli-model");
        assert_eq!(config.api_key.as_deref(), Some("cli-key"));
        assert_eq!(config.base_url.as_deref(), Some("https://cli.example.com"));
    }

    #[test]
    fn build_provider_config_for_named_provider_unknown_provider_falls_back_to_key_as_type() {
        let cfg = DriftConfig::default();
        let config = cfg
            .build_provider_config_for_named_provider("openai", None, None, None, &[])
            .expect("should build");
        assert_eq!(config.provider_type, "openai");
        assert_eq!(config.model, "gpt-4o");
    }

    #[test]
    fn build_provider_config_for_named_provider_errors_for_unknown_profile() {
        let cfg = parse("providers:\n  p:\n    model: m\n");
        let result = cfg.build_provider_config_for_named_provider(
            "p",
            None,
            None,
            None,
            &["does-not-exist".to_string()],
        );
        assert!(result.is_err());
    }

    #[test]
    fn turn_timeout_defaults_to_disabled() {
        // No explicit timeout: drift never aborts a generation on its own —
        // cancelling a turn is the user's explicit action (/cancel, Ctrl-C in
        // chat mode, or ACP session/cancel).
        assert_eq!(DriftConfig::default().turn_timeout_seconds, None);
        assert_eq!(parse("{}").turn_timeout_seconds, None);
        assert_eq!(parse("turn_timeout_seconds: 120").turn_timeout_seconds, Some(120));
    }

    #[test]
    fn max_background_tasks_defaults_to_eight_and_can_be_set_or_zeroed() {
        assert_eq!(DriftConfig::default().resolved_max_background_tasks(), 8);
        let set: DriftConfig = serde_yaml::from_str("max_background_tasks: 3\n").unwrap();
        assert_eq!(set.resolved_max_background_tasks(), 3);
        let off: DriftConfig = serde_yaml::from_str("max_background_tasks: 0\n").unwrap();
        assert_eq!(
            off.resolved_max_background_tasks(),
            0,
            "zero is kept, not replaced by the default"
        );
        assert!(serde_yaml::from_str::<DriftConfig>("max_background_tasks: -1\n").is_err());
        assert!(serde_yaml::from_str::<DriftConfig>("max_background_tasks: many\n").is_err());
    }

    #[test]
    fn tool_result_max_inline_bytes_defaults_to_16kib() {
        assert_eq!(DriftConfig::default().tool_result_max_inline_bytes, None);
        assert_eq!(
            DriftConfig::default().resolved_tool_result_max_inline_bytes(),
            DEFAULT_TOOL_RESULT_MAX_INLINE_BYTES
        );
        assert_eq!(parse("{}").resolved_tool_result_max_inline_bytes(), 16 * 1024);
        assert_eq!(
            parse("tool_result_max_inline_bytes: 100").resolved_tool_result_max_inline_bytes(),
            100
        );
    }

    #[test]
    fn tool_timeout_seconds_defaults_to_30() {
        assert_eq!(DriftConfig::default().tool_timeout_seconds, None);
        assert_eq!(DriftConfig::default().resolved_tool_timeout_secs(), DEFAULT_TOOL_TIMEOUT_SECS);
        assert_eq!(parse("{}").resolved_tool_timeout_secs(), 30);
        assert_eq!(parse("tool_timeout_seconds: 90").resolved_tool_timeout_secs(), 90);
    }

    #[test]
    fn compaction_defaults_on_when_absent() {
        let yaml = r#"
providers:
  p:
    model: m
"#;
        let cfg = parse(yaml);
        let c = cfg.resolve_compaction("p");
        assert!(c.enabled);
        assert_eq!(c.keep_recent_messages, 8);
        assert_eq!(c.max_rounds, 2);
        assert!(c.auto_compact);
        assert_eq!(c.auto_compact_threshold, 0.92);
        assert_eq!(c.auto_compact_warn_threshold, 0.80);
        assert_eq!(c.summary_style, SummaryStyle::Structured);
    }

    #[test]
    fn compaction_partial_block_fills_defaults() {
        let yaml = r#"
providers:
  p:
    model: m
    compaction:
      keep_recent_messages: 4
"#;
        let cfg = parse(yaml);
        let c = cfg.resolve_compaction("p");
        assert!(c.enabled); // default
        assert_eq!(c.keep_recent_messages, 4); // overridden
        assert_eq!(c.max_rounds, 2); // default
    }

    #[test]
    fn compaction_can_be_disabled() {
        let yaml = r#"
providers:
  p:
    model: m
    compaction:
      enabled: false
"#;
        let cfg = parse(yaml);
        assert!(!cfg.resolve_compaction("p").enabled);
    }

    #[test]
    fn compaction_provider_override_inherits_unset_fields_from_global() {
        let yaml = r#"
compaction:
  auto_compact_threshold: 0.5
  keep_recent_messages: 6
providers:
  p:
    model: m
    compaction:
      auto_compact_threshold: 0.75
"#;
        let cfg = parse(yaml);
        let c = cfg.resolve_compaction("p");
        // Provider override wins for the field it sets...
        assert_eq!(c.auto_compact_threshold, 0.75);
        // ...but inherits the global default for fields it doesn't set.
        assert_eq!(c.keep_recent_messages, 6);
    }

    #[test]
    fn compaction_provider_with_no_config_inherits_global_defaults() {
        let yaml = r#"
compaction:
  auto_compact: false
  summary_style: prose
"#;
        let cfg = parse(yaml);
        let c = cfg.resolve_compaction("nonexistent");
        assert!(!c.auto_compact);
        assert_eq!(c.summary_style, SummaryStyle::Prose);
    }

    #[test]
    fn test_empty_config_defaults() {
        let cfg = DriftConfig::default();
        assert_eq!(cfg.resolve_provider(None), "openai");
        assert_eq!(cfg.resolve_model("openai", None), "gpt-4o");
    }

    #[test]
    fn test_default_provider_from_config() {
        let cfg = parse("default_provider: anthropic");
        assert_eq!(cfg.resolve_provider(None), "anthropic");
    }

    #[test]
    fn test_cli_overrides_config() {
        let cfg = parse("default_provider: openai");
        assert_eq!(cfg.resolve_provider(Some("deepseek")), "deepseek");
    }

    #[test]
    fn test_provider_model_and_key() {
        let yaml = r#"
default_provider: anthropic
providers:
  anthropic:
    model: claude-sonnet-4-6
    api_key: sk-ant-xxx
  deepseek:
    model: deepseek-chat
    base_url: https://api.deepseek.com
"#;
        let cfg = parse(yaml);
        assert_eq!(cfg.resolve_provider(None), "anthropic");
        assert_eq!(cfg.resolve_model("anthropic", None), "claude-sonnet-4-6");
        assert_eq!(cfg.resolve_api_key("anthropic", None).as_deref(), Some("sk-ant-xxx"));
        assert_eq!(cfg.resolve_model("deepseek", None), "deepseek-chat");
        assert_eq!(
            cfg.resolve_base_url("deepseek", None).as_deref(),
            Some("https://api.deepseek.com")
        );
    }

    #[test]
    fn test_requires_reasoning_content_unset_by_default() {
        let yaml = r#"
providers:
  deepseek:
    model: deepseek-chat
"#;
        let cfg = parse(yaml);
        assert_eq!(cfg.providers["deepseek"].requires_reasoning_content, None);
    }

    #[test]
    fn test_requires_reasoning_content_parses_explicit_override() {
        let yaml = r#"
providers:
  openai:
    model: gpt-4o
    requires_reasoning_content: true
  deepseek:
    model: deepseek-chat
    requires_reasoning_content: false
"#;
        let cfg = parse(yaml);
        assert_eq!(cfg.providers["openai"].requires_reasoning_content, Some(true));
        assert_eq!(cfg.providers["deepseek"].requires_reasoning_content, Some(false));
    }

    #[test]
    fn test_cli_model_overrides_provider_model() {
        let yaml = r#"
providers:
  openai:
    model: gpt-4o
"#;
        let cfg = parse(yaml);
        assert_eq!(cfg.resolve_model("openai", Some("gpt-4o-mini")), "gpt-4o-mini");
    }

    #[test]
    fn test_api_key_cli_priority() {
        let yaml = r#"
providers:
  openai:
    api_key: sk-from-config
"#;
        let cfg = parse(yaml);
        assert_eq!(
            cfg.resolve_api_key("openai", Some("sk-from-cli")).as_deref(),
            Some("sk-from-cli")
        );
    }

    #[test]
    fn test_permission_set_default_allows_all() {
        use drift_core::permissions::Permission;
        let cfg = DriftConfig::default();
        let set = cfg.permission_set();
        assert!(set.check(&Permission::FsRead("/etc/passwd".into())).is_ok());
        assert!(set.check(&Permission::ShellExec("rm -rf /".into())).is_ok());
    }

    #[test]
    fn test_permission_set_deny_list_mode() {
        use drift_core::permissions::Permission;
        let cfg = parse(
            r#"
permissions:
  deny:
    - "fs:read:/etc/*"
"#,
        );
        let set = cfg.permission_set();
        assert!(set.check(&Permission::FsRead("/home/user/file".into())).is_ok());
        assert!(set.check(&Permission::FsRead("/etc/passwd".into())).is_err());
    }

    #[test]
    fn test_permission_set_allow_list_mode() {
        use drift_core::permissions::Permission;
        let cfg = parse(
            r#"
permissions:
  allow:
    - "fs:read:*"
    - "shell:exec:git*"
"#,
        );
        let set = cfg.permission_set();
        assert!(set.check(&Permission::FsRead("/tmp/x".into())).is_ok());
        assert!(set.check(&Permission::ShellExec("git status".into())).is_ok());
        assert!(set.check(&Permission::ShellExec("rm -rf /".into())).is_err());
        assert!(set.check(&Permission::FsWrite("/tmp/x".into())).is_err());
    }

    #[test]
    fn test_security_block_private_network_default_false() {
        let cfg = DriftConfig::default();
        assert!(!cfg.security.block_private_network);
        let cfg = parse("security:\n  block_private_network: true");
        assert!(cfg.security.block_private_network);
    }

    #[test]
    fn test_security_http_proxy_default_none() {
        let cfg = DriftConfig::default();
        assert!(cfg.security.http_proxy.is_none());
        let cfg = parse("security:\n  http_proxy: \"http://127.0.0.1:8080\"");
        assert_eq!(cfg.security.http_proxy.as_deref(), Some("http://127.0.0.1:8080"));
    }

    #[test]
    fn test_unknown_provider_falls_back() {
        let cfg = DriftConfig::default();
        assert_eq!(cfg.resolve_model("nonexistent", None), "gpt-4o");
        assert_eq!(cfg.resolve_api_key("nonexistent", None), None);
    }

    #[test]
    fn test_load_from_absent_file_is_default_allow_all() {
        // No config file → default (allow-all) config, the intended
        // backward-compatible behavior for users who never wrote a policy.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.yaml");
        let cfg = DriftConfig::load_from(&path).expect("absent file must not error");
        use drift_core::permissions::Permission;
        assert!(cfg.permission_set().check(&Permission::FsRead("/etc/passwd".into())).is_ok());
    }

    #[test]
    fn test_load_from_valid_file_applies_deny_policy() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.yaml");
        std::fs::write(&path, "permissions:\n  deny:\n    - \"fs:read:/etc/*\"\n").unwrap();
        let cfg = DriftConfig::load_from(&path).expect("valid file must load");
        use drift_core::permissions::Permission;
        assert!(cfg.permission_set().check(&Permission::FsRead("/etc/passwd".into())).is_err());
    }

    #[test]
    fn test_load_from_malformed_file_fails_closed_not_allow_all() {
        // A present-but-unparseable config must be fatal, NOT silently degrade
        // to the permissive default — otherwise a YAML typo in a deny policy
        // would re-open every tool (fail-open regression). Regression guard.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.yaml");
        // Valid YAML scalar but the wrong shape for DriftConfig (a string where
        // a mapping is required) → serde_yaml parse error.
        std::fs::write(&path, "permissions: \"this should be a mapping, not a string\"\n").unwrap();
        let err = DriftConfig::load_from(&path).expect_err("malformed config must fail closed");
        assert!(matches!(err, ConfigError::Parse { .. }), "got {err:?}");
    }

    #[test]
    fn test_permission_mode_defaults_to_enforce() {
        let cfg = DriftConfig::default();
        assert_eq!(cfg.permission_mode(), PermissionMode::Enforce);

        let cfg: DriftConfig =
            serde_yaml::from_str("permissions:\n  allow:\n    - \"fs:read:*\"\n").unwrap();
        assert_eq!(cfg.permission_mode(), PermissionMode::Enforce);
    }

    #[test]
    fn test_permission_mode_ask_parses() {
        let cfg: DriftConfig =
            serde_yaml::from_str("permissions:\n  mode: ask\n  allow:\n    - \"fs:read:/p/*\"\n")
                .unwrap();
        assert_eq!(cfg.permission_mode(), PermissionMode::Ask);
    }

    #[test]
    fn test_permission_mode_bypass_plan_auto_approve_parse() {
        let cfg: DriftConfig = serde_yaml::from_str("permissions:\n  mode: bypass\n").unwrap();
        assert_eq!(cfg.permission_mode(), PermissionMode::Bypass);

        let cfg: DriftConfig = serde_yaml::from_str("permissions:\n  mode: plan\n").unwrap();
        assert_eq!(cfg.permission_mode(), PermissionMode::Plan);

        // snake_case on the wire, not camelCase or PascalCase.
        let cfg: DriftConfig =
            serde_yaml::from_str("permissions:\n  mode: auto_approve\n").unwrap();
        assert_eq!(cfg.permission_mode(), PermissionMode::AutoApprove);
    }

    #[test]
    fn test_permission_mode_predicate_methods() {
        use PermissionMode::*;

        // skips_permission_checks: true only for Bypass.
        assert!(Bypass.skips_permission_checks());
        for m in [Enforce, Ask, Plan, AutoApprove] {
            assert!(!m.skips_permission_checks(), "{m:?} must not skip checks");
        }

        // wants_interactive_prompter: Ask, Plan, AutoApprove -- not Enforce
        // or Bypass.
        for m in [Ask, Plan, AutoApprove] {
            assert!(m.wants_interactive_prompter(), "{m:?} must want a prompter");
        }
        for m in [Enforce, Bypass] {
            assert!(!m.wants_interactive_prompter(), "{m:?} must not want a prompter");
        }

        // blocks_mutations: true only for Plan.
        assert!(Plan.blocks_mutations());
        for m in [Enforce, Ask, Bypass, AutoApprove] {
            assert!(!m.blocks_mutations(), "{m:?} must not block mutations");
        }

        // auto_approves: true only for AutoApprove.
        assert!(AutoApprove.auto_approves());
        for m in [Enforce, Ask, Bypass, Plan] {
            assert!(!m.auto_approves(), "{m:?} must not auto-approve");
        }
    }

    #[test]
    fn test_permission_mode_wire_id_roundtrips_for_every_variant() {
        for mode in PermissionMode::ALL {
            let id = mode.wire_id();
            assert_eq!(
                PermissionMode::from_wire_id(id),
                Some(mode),
                "wire_id/from_wire_id must round-trip for {mode:?}"
            );
        }
    }

    #[test]
    fn test_permission_mode_wire_id_matches_config_yaml_spelling() {
        // wire_id must be the exact string config.yaml's `permissions.mode`
        // already accepts (snake_case), so a client and a config file agree
        // on one vocabulary -- verified by actually parsing each wire_id as
        // a config value, not just eyeballing the match arms.
        for mode in PermissionMode::ALL {
            let yaml = format!("permissions:\n  mode: {}\n", mode.wire_id());
            let cfg: DriftConfig = serde_yaml::from_str(&yaml).unwrap();
            assert_eq!(cfg.permission_mode(), mode, "wire_id {:?} must parse back", mode.wire_id());
        }
    }

    #[test]
    fn test_permission_mode_from_wire_id_rejects_unknown_ids() {
        assert_eq!(PermissionMode::from_wire_id("bogus"), None);
        assert_eq!(PermissionMode::from_wire_id(""), None);
        assert_eq!(PermissionMode::from_wire_id("Enforce"), None, "must be case-sensitive");
    }

    #[test]
    fn test_permission_mode_all_lists_every_variant_exactly_once() {
        let mut seen = std::collections::HashSet::new();
        for mode in PermissionMode::ALL {
            assert!(seen.insert(mode), "{mode:?} appears more than once in PermissionMode::ALL");
        }
        assert_eq!(seen.len(), 5, "PermissionMode::ALL must list all five variants");
    }

    #[test]
    fn test_classify_permission_set_does_not_inject_wildcard() {
        // ask mode with an empty allow list: every permission must be a gap (Ask),
        // not silently allowed.
        let cfg: DriftConfig =
            serde_yaml::from_str("permissions:\n  mode: ask\n  deny:\n    - \"fs:read:/etc/*\"\n")
                .unwrap();
        let set = cfg.classify_permission_set();
        use drift_core::permissions::Decision;
        use drift_core::permissions::Permission;
        assert_eq!(set.classify(&Permission::FsRead("/anything".into())), Decision::Ask);
        assert_eq!(set.classify(&Permission::FsRead("/etc/passwd".into())), Decision::Deny);
    }

    #[test]
    fn test_memory_config_defaults() {
        let cfg: DriftConfig = serde_yaml::from_str("{}").unwrap();
        assert_eq!(cfg.memory.global_capacity, 50);
        assert_eq!(cfg.memory.user_capacity, 200);
        assert_eq!(cfg.memory.project_capacity, 500);
        assert_eq!(cfg.memory.session_capacity, 100);
        assert!(!cfg.memory.cleanup_session_on_exit);
    }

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
        let (hp, hsp, env) = cfg.resolve_profiles(&["cn".into()]).expect("should resolve");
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
        let (hp, _hsp, env) =
            cfg.resolve_profiles(&["a".into(), "b".into()]).expect("should resolve");
        // b wins (later in list)
        assert_eq!(hp.as_deref(), Some("http://b:2222"));
        assert_eq!(env.get("KEY").map(|s| s.as_str()), Some("from-b"));
        assert_eq!(env.get("EXTRA").map(|s| s.as_str()), Some("from-b-too"));
    }

    #[test]
    fn test_resolve_profiles_unknown_error() {
        let cfg = DriftConfig::default();
        let err = cfg.resolve_profiles(&["nonexistent".into()]).expect_err("should fail");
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

    #[test]
    fn test_provider_config_parses_profiles_list() {
        let yaml = r#"
providers:
  deepseek:
    model: "deepseek-chat"
    profiles: [cn]
profiles:
  cn:
    http_proxy: "http://127.0.0.1:7890"
"#;
        let cfg: DriftConfig = serde_yaml::from_str(yaml).unwrap();
        assert_eq!(cfg.providers["deepseek"].profiles, vec!["cn".to_string()]);
    }

    #[test]
    fn test_provider_config_profiles_defaults_to_empty() {
        let yaml = "providers:\n  openai:\n    model: \"gpt-4\"\n";
        let cfg: DriftConfig = serde_yaml::from_str(yaml).unwrap();
        assert!(cfg.providers["openai"].profiles.is_empty());
    }

    #[test]
    fn test_resolve_provider_profiles_applies_provider_default() {
        let yaml = r#"
providers:
  deepseek:
    profiles: [cn]
profiles:
  cn:
    http_proxy: "http://127.0.0.1:7890"
    env:
      NO_PROXY: "localhost"
"#;
        let cfg: DriftConfig = serde_yaml::from_str(yaml).unwrap();
        let (hp, hsp, env) =
            cfg.resolve_provider_profiles("deepseek", &[]).expect("should resolve");
        assert_eq!(hp.as_deref(), Some("http://127.0.0.1:7890"));
        assert!(hsp.is_none());
        assert_eq!(env.get("NO_PROXY").map(|s| s.as_str()), Some("localhost"));
    }

    #[test]
    fn test_resolve_provider_profiles_cli_overrides_provider_default() {
        // CLI --profiles are merged after the provider's own list, so they
        // win on field collisions (left-to-right merge semantics).
        let yaml = r#"
providers:
  deepseek:
    profiles: [cn]
profiles:
  cn:
    http_proxy: "http://cn:1111"
    env:
      KEY: "from-cn"
      CN_ONLY: "kept"
  direct:
    http_proxy: "http://direct:2222"
    env:
      KEY: "from-direct"
"#;
        let cfg: DriftConfig = serde_yaml::from_str(yaml).unwrap();
        let (hp, _hsp, env) =
            cfg.resolve_provider_profiles("deepseek", &["direct".into()]).expect("should resolve");
        assert_eq!(hp.as_deref(), Some("http://direct:2222"));
        assert_eq!(env.get("KEY").map(|s| s.as_str()), Some("from-direct"));
        // Non-colliding fields from the provider's default profile survive.
        assert_eq!(env.get("CN_ONLY").map(|s| s.as_str()), Some("kept"));
    }

    #[test]
    fn test_resolve_provider_profiles_unknown_provider_default_errors() {
        let yaml = "providers:\n  broken:\n    profiles: [missing]\n";
        let cfg: DriftConfig = serde_yaml::from_str(yaml).unwrap();
        let err = cfg.resolve_provider_profiles("broken", &[]).expect_err("should fail");
        assert!(err.contains("missing"), "got: {err}");
    }

    #[test]
    fn test_resolve_provider_profiles_unknown_provider_has_no_defaults() {
        // A provider absent from the config (e.g. a bare type name like
        // `openai` passed via --provider) contributes no default profiles;
        // CLI --profiles still apply.
        let yaml = "profiles:\n  cn:\n    http_proxy: \"http://127.0.0.1:7890\"\n";
        let cfg: DriftConfig = serde_yaml::from_str(yaml).unwrap();
        let (hp, _hsp, _env) =
            cfg.resolve_provider_profiles("openai", &["cn".into()]).expect("should resolve");
        assert_eq!(hp.as_deref(), Some("http://127.0.0.1:7890"));
    }

    #[test]
    fn test_path_config_shorthand_prepend_and_home_expansion() {
        let yaml = r#"
path:
  - ~/.cargo/bin
  - $HOME/.local/bin
  - ${HOME}/.bun/bin
  - /usr/bin
"#;
        let cfg: DriftConfig = serde_yaml::from_str(yaml).unwrap();
        let base = std::env::join_paths(["/usr/bin", "/bin"]).unwrap();
        let resolved = cfg.resolve_path_with(Some(&base), Some(Path::new("/Users/alice"))).unwrap();
        let parts: Vec<PathBuf> = std::env::split_paths(&resolved).collect();
        assert_eq!(
            parts,
            vec![
                PathBuf::from("/Users/alice/.cargo/bin"),
                PathBuf::from("/Users/alice/.local/bin"),
                PathBuf::from("/Users/alice/.bun/bin"),
                PathBuf::from("/usr/bin"),
                PathBuf::from("/bin"),
            ]
        );
    }

    #[test]
    fn test_path_config_structured_prepend_and_append() {
        let yaml = r#"
path:
  prepend:
    - /opt/first/bin
  append:
    - /opt/last/bin
"#;
        let cfg: DriftConfig = serde_yaml::from_str(yaml).unwrap();
        let base = std::env::join_paths(["/usr/bin", "/bin"]).unwrap();
        let resolved = cfg.resolve_path_with(Some(&base), None).unwrap();
        let parts: Vec<PathBuf> = std::env::split_paths(&resolved).collect();
        assert_eq!(
            parts,
            vec![
                PathBuf::from("/opt/first/bin"),
                PathBuf::from("/usr/bin"),
                PathBuf::from("/bin"),
                PathBuf::from("/opt/last/bin"),
            ]
        );
    }

    #[test]
    fn test_path_config_replace_ignores_base_path() {
        let yaml = r#"
path:
  replace:
    - ~/.local/bin
    - /usr/bin
"#;
        let cfg: DriftConfig = serde_yaml::from_str(yaml).unwrap();
        let base = std::env::join_paths(["/should/not/appear"]).unwrap();
        let resolved = cfg.resolve_path_with(Some(&base), Some(Path::new("/home/bob"))).unwrap();
        let parts: Vec<PathBuf> = std::env::split_paths(&resolved).collect();
        assert_eq!(parts, vec![PathBuf::from("/home/bob/.local/bin"), PathBuf::from("/usr/bin")]);
    }

    #[test]
    fn test_path_config_rejects_replace_with_prepend_or_append() {
        let tmp = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(tmp.path(), "path:\n  replace: [/usr/bin]\n  prepend: [/opt/bin]\n")
            .unwrap();
        let err = DriftConfig::load_from(tmp.path()).unwrap_err();
        assert!(matches!(err, ConfigError::Validation { .. }), "got: {err}");
    }
}
