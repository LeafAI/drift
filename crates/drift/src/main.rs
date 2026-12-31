//! Drift - Composable AI Agent Framework
//!
//! A composable AI agent built in pure Rust. It runs as an ACP (Agent Client Protocol)
//! agent, communicating over stdio using the official Rust ACP SDK.

mod acp_attach;
pub mod acp_permission;
mod acp_resume;
pub mod acp_server;
pub mod acp_ws;
mod agent_conn;
pub mod agent_link;
pub mod agent_oauth;
pub mod agent_peers;
pub mod agents;
mod argv;
pub(crate) mod background_exec;
#[cfg(feature = "chat")]
pub mod chat;
#[cfg(feature = "chat")]
pub mod chat_color;
#[cfg(feature = "chat")]
pub mod chat_input;
#[cfg(feature = "chat")]
pub mod chat_prompt;
#[cfg(feature = "chat")]
pub mod chat_render;
#[cfg(feature = "chat")]
pub mod claude_import;
pub mod client_tool_invoker;
pub(crate) mod code_exec;
mod code_exec_hints;
pub mod config;
pub mod debug_proxy;
mod emitter;
mod followup;
mod generation_watch;
pub(crate) mod input_acp;
pub(crate) mod input_source;
#[cfg(unix)]
mod local_socket;
pub mod log_writer;
mod loop_diagnostics;
pub mod memory_tools;
mod notify;
mod peer_slash;
pub mod plugin_invoke;
pub mod plugin_manager;
pub mod projects;
pub(crate) mod prompt_mode;
mod prompt_queue;
pub mod provider_set;
#[cfg(test)]
mod quota_regression;
pub(crate) mod result_trim;
pub mod run;
mod session_history;
mod session_lanes;
pub mod shell_escape;
mod shell_hint;
pub mod slash;
mod ssh_proxy;
mod stall_detector;
#[cfg(feature = "multiuser")]
pub(crate) mod supervisor;
mod system_log;
pub mod tool_diff;
mod usage;
mod usage_diagnostics;
mod vault;
#[cfg(feature = "web")]
pub mod web_workspace;
#[cfg(feature = "multiuser")]
pub(crate) mod worker;
pub mod workspace_files;
pub mod ws_access;
pub mod ws_forward;
pub mod ws_tls;
#[cfg(feature = "zulip")]
mod zulip_bridge;

use acp_server::AcpServer;
use clap::{Parser, Subcommand};
use drift_core::{
    ExportFormat, SessionManager, SessionStore, WorkflowLoader, WorkflowSource, validate_workflow,
};
use drift_provider::DriftProviderConfig;
use drift_script_ai::MemoryBinding;
use drift_script_signing::{KeyError, SignError, generate_keypair, sign_script};
use drift_tools::{
    AgentTool, CommandTool, DirectoryCreateTool, DirectoryListTool, FileAppendTool, FileCopyTool,
    FileDeleteTool, FileEditTool, FileExistsTool, FileGlobTool, FileGrepTool, FileInfoTool,
    FileMoveTool, FileReadTool, FileSearchTool, FileWriteTool, McpClientManager, McpServersConfig,
    MediaReadTool, ReportFindingsTool, ScriptExecTool, ShellExecTool, SkillTool, ToolRegistry,
    WebCrawlTool, WebDownloadTool, WebFetchTool,
};
use std::error::Error;
use std::sync::Arc;

const VERSION: &str = concat!(
    env!("CARGO_PKG_VERSION"),
    " (",
    env!("DRIFT_GIT_SHA"),
    ", ",
    env!("DRIFT_BUILD_TIME"),
    ")"
);

#[derive(Parser, Debug)]
#[command(
    name = "drift",
    about = "Composable AI Agent Framework",
    version = VERSION,
    propagate_version = true
)]
struct Cli {
    #[arg(long, default_value = "info")]
    log_level: String,

    /// Where the log goes. As a service: journald on Linux, the unified log
    /// and files on macOS. Otherwise: files under ~/.drift.
    #[arg(long, value_enum, default_value = "auto")]
    log_to: log_writer::Target,

    #[command(subcommand)]
    command: Option<Commands>,

    /// Same options as `drift acp`/`drift chat`, available when no subcommand
    /// is given so bare `drift -p ... --session ...` works without typing a
    /// subcommand name.
    #[command(flatten)]
    common_args: AcpArgs,
}

#[derive(Subcommand, Debug)]
enum Commands {
    /// Run the ACP agent server (default when stdin is not a terminal)
    Acp(AcpArgs),

    /// Run an interactive terminal chat session (default when stdin is a terminal)
    #[cfg(feature = "chat")]
    Chat(AcpArgs),

    /// Manage and run agent loops
    Loops(LoopsArgs),

    /// Manage MCP server configurations
    Mcp(McpArgs),

    /// Manage plugins (agents/commands/skills bundles from a git URL or local path)
    Plugin(PluginArgs),

    /// Run a Drift Script file
    Run(run::RunArgs),

    /// Manage session trajectories
    Session(SessionArgs),

    /// Manage authentication credentials (e.g. ChatGPT subscription login)
    Auth(AuthArgs),

    /// Keep drift's own API keys encrypted behind a passphrase
    #[cfg(feature = "vault")]
    Vault(vault::VaultArgs),

    /// What ssh runs to reach the relay through `web.forward.proxy`
    #[command(hide = true)]
    SshProxy(ssh_proxy::ProxyArgs),

    /// Run the `notify.command` of config.yaml, to try it out
    Notify(notify::NotifyArgs),

    /// Query account-level usage limits for a configured provider
    Usage(usage::UsageArgs),

    /// Run a per-user worker for a multi-user supervisor (dials out; has no listening port)
    #[cfg(feature = "multiuser")]
    Worker(worker::WorkerArgs),

    /// Serve browsers and route each to its user's worker (runs no agent of its own)
    #[cfg(feature = "multiuser")]
    Supervisor(supervisor::args::SupervisorArgs),

    /// Manage the users who have a worker: add, rotate, remove, list
    #[cfg(feature = "multiuser")]
    Workers(supervisor::args::WorkersArgs),

    /// Generate Ed25519 key pair for script signing
    Keygen,

    /// Sign a Drift Script file
    Sign(SignArgs),
}

#[derive(Parser, Debug)]
struct SignArgs {
    /// Path to the .drift script file to sign
    pub script: std::path::PathBuf,
}

#[derive(Parser, Debug)]
struct AuthArgs {
    #[command(subcommand)]
    command: AuthCommands,
}

#[derive(Subcommand, Debug)]
enum AuthCommands {
    /// Sign in with your ChatGPT subscription (Plus/Pro/Business/Enterprise),
    /// so a `provider: openai-chatgpt` entry in config.yaml can use it
    /// instead of a pay-per-token OpenAI API key. Opens your browser for an
    /// OAuth login and saves credentials to `~/.drift/chatgpt_auth.json`.
    /// This is drift's own independent login flow -- it does not require
    /// Codex CLI to be installed.
    ChatgptLogin {
        /// Overrides where credentials are saved (defaults to
        /// `~/.drift/chatgpt_auth.json`).
        #[arg(long)]
        auth_path: Option<std::path::PathBuf>,
    },

    #[cfg(feature = "web-auth")]
    /// Print an argon2id hash of a password, for `web.auth.users` in
    /// `config.yaml`. The password is read from the terminal without echo, or
    /// from stdin when it is not a terminal (so it can be piped in a script).
    /// It is never taken from a command-line argument, which would leave it in
    /// shell history and the process list.
    HashPassword,
}

#[derive(Parser, Debug)]
struct SessionArgs {
    #[command(subcommand)]
    command: SessionCommands,
}

#[derive(Subcommand, Debug)]
enum SessionCommands {
    /// Export a session trajectory
    Export {
        /// Session ID to export
        id: String,

        /// Output format: jsonl (default) or md
        #[arg(long, default_value = "jsonl")]
        format: String,

        /// Project name (defaults to current directory)
        #[arg(long)]
        project: Option<String>,

        /// Output file path (defaults to stdout)
        #[arg(long, short)]
        output: Option<String>,
    },

    /// List persisted sessions, mirroring the ACP `session/list` method's
    /// own scoping rules: with neither `--cwd` nor `--project` given, lists
    /// every session across every project folder on disk
    /// (`~/.drift/sessions/*/`) -- the same "list everything" behavior an
    /// ACP client gets from an unfiltered `session/list`. Giving either
    /// flag narrows to one specific project's sessions: `--project` names
    /// it directly; `--cwd` alone derives it from the current directory
    /// (`derive_project_name`, the same derivation a `drift acp`/`drift
    /// chat` process launched from here would use) and additionally
    /// filters to sessions whose own persisted working directory matches
    /// `--cwd` exactly. Giving both narrows to `--project`'s sessions,
    /// filtered by `--cwd`.
    List {
        /// Filter to sessions whose own persisted cwd matches exactly.
        /// When `--project` is not also given, this additionally selects
        /// which single project to list from, via `derive_project_name`
        /// run against the current directory (not against this value).
        #[arg(long)]
        cwd: Option<String>,

        /// Scope to this one project's sessions instead of every project
        /// on disk. Combines with `--cwd` as a further filter within it.
        #[arg(long)]
        project: Option<String>,
    },
}

#[derive(Parser, Debug)]
struct McpArgs {
    /// Use global config (~/.drift/mcp.yaml) instead of project config
    #[arg(long, global = true)]
    global: bool,

    #[command(subcommand)]
    command: McpCommands,
}

#[derive(Subcommand, Debug)]
enum McpCommands {
    /// Add an MCP server configuration
    Add {
        /// Name of the MCP server
        name: String,

        /// Transport type: stdio (default) or http
        #[arg(long, default_value = "stdio")]
        transport: String,

        /// Command to execute the MCP server (stdio only)
        #[arg(long)]
        command: Option<String>,

        /// Arguments for the MCP server command (stdio only)
        #[arg(long, num_args = 0..)]
        args: Vec<String>,

        /// URL for HTTP-based MCP server (http only)
        #[arg(long)]
        url: Option<String>,
    },

    /// Remove an MCP server configuration
    Remove {
        /// Name of the MCP server to remove
        name: String,
    },

    /// List all configured MCP servers
    List,

    /// Show details for a specific MCP server
    Show {
        /// Name of the MCP server
        name: String,
    },

    /// Enable an MCP server
    Enable {
        /// Name of the MCP server
        name: String,
    },

    /// Disable an MCP server
    Disable {
        /// Name of the MCP server
        name: String,
    },

    /// List tools available from a connected MCP server
    Tools {
        /// Name of the connected MCP server
        name: String,
    },
}

#[derive(Parser, Debug)]
struct PluginArgs {
    #[command(subcommand)]
    command: PluginCommands,
}

#[derive(Subcommand, Debug)]
enum PluginCommands {
    /// Install a plugin from a git URL or local directory path, registering
    /// its agents/, commands/, and skills/ directories in ~/.drift/config.yaml
    Install {
        /// Name to register the plugin under
        name: String,

        /// Git URL (cloned via `git clone`) or a local directory path
        source: String,
    },

    /// Remove a plugin registration (and its clone, if drift owns it)
    Remove {
        /// Name of the plugin to remove
        name: String,
    },

    /// List all installed plugins
    List,

    /// Show details for a specific plugin
    Show {
        /// Name of the plugin
        name: String,
    },
}

#[derive(Parser, Debug)]
pub(crate) struct AcpArgs {
    /// Provider type (openai, anthropic, deepseek, llama). Uses config default if omitted.
    #[arg(short = 'p', long)]
    provider: Option<String>,

    /// Model name. Uses provider's configured model if omitted.
    #[arg(short = 'm', long)]
    model: Option<String>,

    /// API key. Uses provider config or env var if omitted.
    #[arg(long)]
    api_key: Option<String>,

    /// Base URL for the API. Uses provider config if omitted.
    #[arg(long)]
    base_url: Option<String>,

    /// Workflow loop name to use.
    #[arg(long)]
    r#loop: Option<String>,

    /// Disable session persistence (no sessions saved to disk).
    #[arg(long)]
    no_session_persistence: bool,

    /// Resume an existing session by ID: the client's first `session/new`
    /// gets that session, followed by its history. It fails if there is no
    /// such session.
    #[arg(long, conflicts_with = "claude")]
    session: Option<String>,

    /// Migrate a Claude Code session (by its UUID, from
    /// ~/.claude/projects/*/<uuid>.jsonl) into a new drift session and
    /// resume it. Chat mode only — the printed session id can then be
    /// resumed in ACP mode with `--session <id>`.
    #[arg(long, value_name = "UUID")]
    claude: Option<String>,

    /// Stream LLM text/reasoning to the client incrementally (default: off).
    #[arg(long)]
    stream: bool,

    /// Name of the agent (system prompt) to activate. Defaults to `default_agent`
    /// in config, else the built-in `coding` agent.
    #[arg(long)]
    agent: Option<String>,

    /// Working directory to resolve the session's project under. When resuming
    /// a session created in a different directory, pass that directory here so
    /// drift looks in the right `~/.drift/sessions/<derived-cwd>/` folder.
    #[arg(long)]
    cwd: Option<String>,

    /// Comma-separated profile names from config (~/.drift/config.yaml) to
    /// activate. Profiles supply environment-level configuration (HTTP proxy,
    /// env vars) that complements — but never overrides — the provider config.
    /// Merged left-to-right; later profiles win on field collisions.
    #[arg(long = "profiles", short = 'P', value_delimiter = ',')]
    profiles: Vec<String>,

    /// Listen address for the WebSocket transport (e.g. 127.0.0.1:8700).
    /// When set, `drift acp` serves ACP over WebSocket on this address
    /// (each JSON-RPC message is one WS text frame) *in addition to* the
    /// usual stdio transport -- both run concurrently against the same
    /// sessions, so a client on stdio and any number of WebSocket clients
    /// can all attach to the same session simultaneously. When omitted,
    /// behavior is unchanged (stdio transport only).
    #[arg(long, value_name = "ADDR")]
    listen: Option<std::net::SocketAddr>,

    /// Serve ACP on stdio from a `drift acp --listen` daemon that already runs
    /// instead of starting an agent: give its `host:port` or `ws://`/`wss://`
    /// URL, or nothing for 127.0.0.1:8765. With `--session` the daemon's session of that id
    /// is resumed. Sessions, configuration, vault,
    /// tools and `--stream` are the daemon's. A daemon's `--listen-secret` is
    /// read from DRIFT_ATTACH_SECRET.
    #[arg(
        long,
        value_name = "ADDR",
        num_args = 0..=1,
        default_missing_value = acp_attach::DEFAULT_TARGET,
        conflicts_with_all = [
            "provider", "model", "api_key", "base_url", "loop", "no_session_persistence",
            "claude", "agent", "cwd", "profiles", "listen",
        ]
    )]
    attach: Option<String>,

    /// With `--attach`: variables of this process to give the session, so that
    /// the daemon's commands for it see them. Names, or starts of names
    /// followed by `*`, such as `MULTICA_*,TMPDIR`. They are kept in the
    /// daemon's memory only, and dropped when this process ends.
    #[arg(long, value_name = "NAMES", value_delimiter = ',', requires = "attach")]
    attach_env: Vec<String>,

    /// Shared secret for the WebSocket transport. When set, clients must
    /// connect with `?token=<value>` in the URL query or the upgrade is
    /// rejected with HTTP 401. When omitted, no authentication is required.
    #[arg(long, value_name = "SECRET", requires = "listen")]
    listen_secret: Option<String>,

    /// PEM certificate chain to serve over TLS (`wss://`). Requires
    /// `--tls-key`. Without any TLS option the WebSocket transport is plain
    /// `ws://`. A plain `--listen` on a non-loopback address still starts, as
    /// it always did, but prints a warning; once any TLS, `--trust-proxy`,
    /// `--allow-origin`, login or web-UI option is in use, drift instead
    /// refuses to expose it beyond loopback without TLS (or a declared
    /// TLS-terminating proxy) and authentication.
    #[arg(long, value_name = "FILE", requires_all = ["listen", "tls_key"], conflicts_with = "tls_self_signed")]
    tls_cert: Option<std::path::PathBuf>,

    /// PEM private key matching `--tls-cert`.
    #[arg(long, value_name = "FILE", requires_all = ["listen", "tls_cert"])]
    tls_key: Option<std::path::PathBuf>,

    /// Serve TLS with a self-signed certificate that drift generates once and
    /// reuses (stored under `~/.drift/tls/`). The certificate's SHA-256
    /// fingerprint is logged at startup so clients can pin it. Intended for
    /// LAN/lab use; use `--tls-cert/--tls-key` for a real certificate.
    #[arg(long, requires = "listen")]
    tls_self_signed: bool,

    /// Extra DNS names or IPs to include in the `--tls-self-signed`
    /// certificate (`localhost`, `127.0.0.1` and `::1` are always included).
    #[arg(long, value_name = "NAME", value_delimiter = ',', requires = "tls_self_signed")]
    tls_name: Vec<String>,

    /// Comma-separated CIDRs/IPs of reverse proxies whose `X-Forwarded-For`
    /// and `X-Forwarded-Proto` headers are trusted. Declaring a proxy here is
    /// also how drift is told that TLS is terminated in front of it, which
    /// permits a non-loopback `--listen` without `--tls-*`. Forwarded headers
    /// from any other address are ignored.
    #[arg(long, value_name = "CIDR", value_delimiter = ',', requires = "listen")]
    trust_proxy: Vec<String>,

    /// Allowed `Origin` values for browser WebSocket connections
    /// (e.g. `https://drift.example.com`). When omitted, only a page served
    /// from the same host the client connected to is accepted. Requests with
    /// no `Origin` header (non-browser clients) are always accepted.
    #[arg(long, value_name = "ORIGIN", value_delimiter = ',', requires = "listen")]
    allow_origin: Vec<String>,

    /// SSH destination (`user@host` or SSH config alias) for an optional
    /// outbound reverse port forward exposing `--listen` on a trusted relay
    /// host. Requires `web-auth` login to be configured. Overrides
    /// `web.forward.host` and enables forwarding even if `web.forward.enabled`
    /// is false.
    #[arg(long, value_name = "USER@HOST", requires = "listen")]
    forward_host: Option<String>,

    /// Remote port to bind on the relay host for `--forward-host` (or
    /// `web.forward`). Overrides `web.forward.remote_port`.
    #[arg(long, value_name = "PORT", requires = "listen")]
    forward_port: Option<u16>,

    /// Bind address on the relay host for the forwarded port (default:
    /// `127.0.0.1`). Overrides `web.forward.remote_bind`.
    #[arg(long, value_name = "IP", requires = "listen")]
    forward_bind: Option<String>,

    /// Optional SSH port on the relay host. Overrides `web.forward.ssh_port`.
    #[arg(long, value_name = "PORT", requires = "listen")]
    forward_ssh_port: Option<u16>,

    /// Optional SSH private key file (`-i`) for the reverse port forward.
    /// Overrides `web.forward.identity_file`.
    #[arg(long, value_name = "FILE", requires = "listen")]
    forward_identity: Option<std::path::PathBuf>,

    /// Optional SSH agent Unix socket (`SSH_AUTH_SOCK`) for the reverse port
    /// forward so keys are signed by the agent instead of read from disk.
    /// Overrides `web.forward.agent_socket`.
    #[arg(long, value_name = "SOCK", requires = "listen")]
    forward_agent_socket: Option<std::path::PathBuf>,

    /// Proxy for the reverse port forward's SSH connection, instead of the one
    /// in the SSH config: `socks5://host:port`, `http://host:port`, or `none`
    /// to connect directly. Overrides `web.forward.proxy`.
    #[arg(long, value_name = "URL", requires = "listen")]
    forward_proxy: Option<String>,
}

#[derive(Parser, Debug)]
struct LoopsArgs {
    /// List available loops
    #[arg(long)]
    list: bool,

    /// Run a specific loop by name
    #[arg(long)]
    run: Option<String>,

    /// Custom loops directory
    #[arg(long)]
    loops_dir: Option<String>,

    /// Provider type (openai, anthropic, deepseek, llama). Uses config default if omitted.
    #[arg(short = 'p', long)]
    provider: Option<String>,

    /// Model name. Uses provider's configured model if omitted.
    #[arg(short = 'm', long)]
    model: Option<String>,

    /// API key. Uses provider config or env var if omitted.
    #[arg(long)]
    api_key: Option<String>,
}

fn main() {
    // The worker confines the whole process, which only covers threads started afterwards, so it
    // runs before the async runtime is built.
    #[cfg(feature = "multiuser")]
    if let Ok(Cli { command: Some(Commands::Worker(args)), .. }) = argv::parse(std::env::args_os())
    {
        std::process::exit(worker::run_if_requested(Some(args)).unwrap_or(0));
    }

    // Drift Script recurses on the native stack at ~125 KB per call frame, so a
    // default 2 MB worker stack overflows after ~15 levels — well before the
    // interpreter's MAX_CALL_DEPTH guard can convert runaway recursion into a
    // catchable error. Enlarge worker stacks so the guard fires first.
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .thread_stack_size(16 * 1024 * 1024)
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("Error: failed to start async runtime: {e}");
            std::process::exit(1);
        }
    };

    let result = runtime.block_on(run_main());

    // Exit immediately via `std::process::exit` rather than letting `main`
    // return normally (which would drop `runtime` here): `tokio::io::stdin()`
    // is backed by a `spawn_blocking` OS thread blocked in a real blocking
    // `read()` syscall, and a long-lived ACP client that keeps its stdio
    // pipe open (sends no EOF) leaves that thread blocked forever. Dropping
    // a `Runtime` waits for every outstanding blocking-pool thread to finish
    // first, with no timeout -- so if any *other* part of the process (e.g.
    // `--listen`'s WebSocket bind failing while stdio is still awaiting
    // input in `tokio::try_join!`) ends the run early, the process would
    // otherwise hang forever on this drop instead of actually exiting.
    // `process::exit` skips destructors entirely, so the stuck blocking
    // thread is simply abandoned (safe: it holds no state needing cleanup)
    // and the process actually terminates.
    match result {
        Ok(()) => std::process::exit(0),
        Err(e) => {
            eprintln!("Error: {e}");
            std::process::exit(1);
        }
    }
}

async fn run_main() -> Result<(), Box<dyn Error>> {
    let cli: Cli = argv::parse(std::env::args_os()).unwrap_or_else(|e| e.exit());

    // Logs go to files or the system log, never stderr —
    // stderr is part of the ACP stdio channel and any output there leaks into
    // the client's transcript.
    if let Some(home) = dirs::home_dir() {
        log_writer::set_fallback_log(home.join(".drift").join("drift.log"));
    }
    log_writer::init(&cli.log_level, cli.log_to)?;

    let common_args = cli.common_args;
    match cli.command {
        Some(Commands::Acp(args)) => run_acp(args).await,
        #[cfg(feature = "chat")]
        Some(Commands::Chat(args)) => run_chat(args).await,
        Some(Commands::Loops(args)) => run_loops(args).await,
        Some(Commands::Mcp(args)) => run_mcp(args).await,
        Some(Commands::Plugin(args)) => run_plugin(args).await,
        Some(Commands::Run(args)) => run::run_script(args).await,
        Some(Commands::Session(args)) => run_session(args).await,
        Some(Commands::Auth(args)) => run_auth(args).await,
        #[cfg(feature = "vault")]
        Some(Commands::Vault(args)) => vault::run(args),
        Some(Commands::SshProxy(args)) => Ok(ssh_proxy::run(&args).await?),
        Some(Commands::Notify(args)) => Ok(notify::run(&args)?),
        Some(Commands::Usage(args)) => usage::run(args).await,
        Some(Commands::Keygen) => run_keygen().await,
        Some(Commands::Sign(args)) => run_sign(args).await,
        #[cfg(feature = "multiuser")]
        Some(Commands::Supervisor(args)) => run_supervisor(args).await,
        #[cfg(feature = "multiuser")]
        Some(Commands::Workers(args)) => run_workers(args),
        // `main` runs the worker before the async runtime exists (confinement only covers threads
        // started after it), so reaching here means something skipped that.
        #[cfg(feature = "multiuser")]
        Some(Commands::Worker(_)) => {
            Err("`drift worker` must start before the async runtime; this is a bug".into())
        }
        None => {
            if should_use_chat_mode() {
                tracing::info!("Starting Drift AI Agent in chat mode (stdin is a terminal)...");
                run_chat(common_args).await
            } else {
                tracing::info!("Starting Drift AI Agent in acp mode...");
                run_acp(common_args).await
            }
        }
    }
}

#[cfg(feature = "multiuser")]
async fn run_supervisor(args: supervisor::args::SupervisorArgs) -> Result<(), Box<dyn Error>> {
    supervisor::run::run(args).await.map_err(Into::into)
}

#[cfg(feature = "multiuser")]
fn run_workers(args: supervisor::args::WorkersArgs) -> Result<(), Box<dyn Error>> {
    supervisor::cli::run(&args, &mut std::io::stdout().lock()).map_err(Into::into)
}

/// True when stdin is a real terminal (a human is typing) *and* this build
/// includes the `chat` feature, false otherwise (piped stdin, an ACP client
/// speaking JSON-RPC, or a build with chat mode compiled out entirely).
/// Isolated in its own function so the dispatch logic in `run_main` stays a
/// simple boolean branch.
#[cfg(feature = "chat")]
fn should_use_chat_mode() -> bool {
    use std::io::IsTerminal;
    std::io::stdin().is_terminal()
}

/// Without the `chat` feature there is no interactive REPL to fall back to
/// even on a real terminal, so bare `drift` (and a terminal-attached `drift`
/// with no subcommand) always runs ACP mode.
#[cfg(not(feature = "chat"))]
fn should_use_chat_mode() -> bool {
    false
}

fn derive_project_name() -> String {
    std::env::current_dir()
        .map(|p| p.to_string_lossy().replace('/', "-"))
        .unwrap_or_else(|_| "unknown-project".to_string())
}

/// Resolves `--claude <uuid>`: migrates the Claude Code transcript into a
/// brand-new drift session under the current project and returns the new
/// session id to resume (i.e. what `--session` would have carried). Must run
/// *after* any `--cwd` change so the session lands in the right project
/// folder. A `None` input passes `session` through untouched.
///
/// Only used by chat mode (`--claude` is rejected outright in ACP mode --
/// see `run_acp`), so this is gated with the `chat` feature.
#[cfg(feature = "chat")]
pub(crate) fn resolve_claude_migration(
    claude: Option<&str>,
    session: Option<String>,
) -> Result<Option<String>, Box<dyn Error>> {
    let Some(uuid) = claude else {
        return Ok(session);
    };
    let home = dirs::home_dir().ok_or("HOME directory not found")?;
    let report = claude_import::import_claude_session(
        &home.join(".claude"),
        &home.join(".drift"),
        &derive_project_name(),
        uuid,
    )?;
    // Report to stderr: stdout may be the ACP JSON-RPC channel.
    eprintln!(
        "Migrated Claude Code session {uuid} -> drift session {} ({} messages, {} lines skipped, {} compacted-away messages dropped, {} project memories imported, source: {})",
        report.session_id,
        report.message_count,
        report.skipped_lines,
        report.invalidated_messages,
        report.memories_imported,
        report.source.display()
    );
    Ok(Some(report.session_id))
}

pub(crate) fn build_tool_registry(
    cfg: &config::DriftConfig,
    memory_binding: Option<Arc<MemoryBinding>>,
) -> ToolRegistry {
    let block_private = cfg.security.block_private_network;
    let http_proxy = cfg.security.http_proxy.clone();
    let mut tool_registry = ToolRegistry::new();
    tool_registry.register("directory_create", DirectoryCreateTool);
    tool_registry.register("directory_list", DirectoryListTool);
    tool_registry.register("file_append", FileAppendTool);
    tool_registry.register("file_copy", FileCopyTool);
    tool_registry.register("file_delete", FileDeleteTool);
    tool_registry.register("file_edit", FileEditTool);
    tool_registry.register("file_exists", FileExistsTool);
    tool_registry.register("file_glob", FileGlobTool);
    tool_registry.register("file_grep", FileGrepTool);
    tool_registry.register("file_info", FileInfoTool);
    tool_registry.register("file_move", FileMoveTool);
    tool_registry.register("file_read", FileReadTool);
    tool_registry.register("file_search", FileSearchTool);
    tool_registry.register("file_write", FileWriteTool);
    tool_registry.register("media_read", MediaReadTool);
    tool_registry.register("script_exec", ScriptExecTool);
    tool_registry.register("shell_exec", ShellExecTool);
    tool_registry
        .register("web_download", WebDownloadTool::with_proxy(block_private, http_proxy.clone()));
    tool_registry
        .register("web_fetch", WebFetchTool::with_proxy(block_private, http_proxy.clone()));
    tool_registry.register("web_crawl", WebCrawlTool::with_proxy(block_private, http_proxy));
    tool_registry.register("report_findings", ReportFindingsTool);
    tool_registry.register("skill", SkillTool);
    tool_registry.register("command", CommandTool);
    tool_registry.register("agent", AgentTool);
    let mode = cfg.permission_mode();
    let perms = if mode.skips_permission_checks() {
        // Bypass: the registry's own static check must also never deny --
        // background/detached paths that call `execute_checked` directly
        // (bypassing the ask-aware `AskResolution` flow entirely) still go
        // through this set, so it has to be genuinely allow-everything, not
        // just "whatever the gap-classification base would resolve to".
        drift_core::permissions::PermissionSet::from_allowed_patterns(["*"])
    } else if mode.wants_interactive_prompter() {
        cfg.classify_permission_set()
    } else {
        cfg.permission_set()
    };
    tool_registry.set_permissions(perms);
    tool_registry.set_canonicalize_paths(cfg.security.canonicalize_symlinks);
    if let Some(ref mem) = memory_binding {
        tool_registry.register("memory_add", memory_tools::MemoryAddTool::new(Arc::clone(mem)));
        tool_registry.register("memory_list", memory_tools::MemoryListTool::new(Arc::clone(mem)));
        tool_registry
            .register("memory_delete", memory_tools::MemoryDeleteTool::new(Arc::clone(mem)));
        tool_registry
            .register("memory_promote", memory_tools::MemoryPromoteTool::new(Arc::clone(mem)));
    }
    #[cfg(feature = "mac")]
    drift_mac::register_tools(&mut tool_registry);
    tool_registry
}

/// Connect all enabled MCP servers from config once, for runtimes that do not
/// run the ACP config poller (e.g. the `drift run` script path).
pub async fn auto_connect_mcp_servers(mcp_client_manager: &McpClientManager) {
    match McpServersConfig::load_all() {
        Ok(entries) => {
            for entry in entries {
                let server = &entry.config;
                if !server.enabled {
                    tracing::info!("Skipping disabled MCP server '{}'", server.name);
                    continue;
                }
                let name = server.name.clone();
                let result = match server.transport {
                    drift_tools::McpTransport::Http => {
                        let url = server.url.clone().unwrap_or_default();
                        mcp_client_manager
                            .add_server_http(name.clone(), url, server.auth_header.clone())
                            .await
                    }
                    drift_tools::McpTransport::Stdio => {
                        mcp_client_manager
                            .add_server(name.clone(), server.command.clone(), server.args.clone())
                            .await
                    }
                };
                match result {
                    Ok(()) => tracing::info!("Auto-connected MCP server '{}'", name),
                    Err(e) => tracing::warn!("Failed to auto-connect MCP server '{}': {}", name, e),
                }
            }
        }
        Err(e) => tracing::warn!("Failed to load MCP server config: {}", e),
    }
}

/// Builds the ACP server: provider, tools, sessions, permissions - everything that does not depend
/// on which transport will carry it. `web_ui` says the bundled UI will be in front of it, which
/// switches on the file diffs its changes panel needs.
///
/// Shared by `drift acp` and `drift worker`, so a worker's agent is built exactly like the one a
/// single-user process runs.
async fn build_acp_server(
    args: &AcpArgs,
    cfg: &config::DriftConfig,
    web_ui: bool,
) -> Result<acp_server::AcpServer, Box<dyn Error>> {
    let resume_session = args.session.clone();
    let cwd = std::env::current_dir()?;
    let discovered = crate::agents::discover_agents(&cwd, dirs::home_dir().as_deref());
    let active_agent = crate::agents::resolve_active_agent(
        &discovered,
        args.agent.as_deref(),
        cfg.default_agent.as_deref(),
    )?;
    tracing::info!("Active agent: {}", active_agent.name);
    let stream = args.stream || cfg.stream;

    // Apply profiles before building the provider client (env vars must be set
    // before reqwest::ClientBuilder reads them). The provider's own
    // `profiles:` list applies by default; CLI `--profiles` are merged after
    // it and win on field collisions.
    let provider_name = cfg.resolve_provider(args.provider.as_deref());
    let (_profile_http_proxy, _profile_https_proxy, profile_env) =
        cfg.resolve_provider_profiles(&provider_name, &args.profiles)?;
    for (k, v) in &profile_env {
        // SAFETY: called early in startup before any threads read these vars.
        unsafe { std::env::set_var(k, v) };
    }

    tracing::info!("Starting Drift ACP server...");
    tracing::info!("Loop: {:?}", args.r#loop);

    let provider_config = cfg.build_provider_config_for_named_provider(
        &provider_name,
        args.model.as_deref(),
        args.api_key.as_deref(),
        args.base_url.as_deref(),
        &args.profiles,
    )?;
    tracing::info!("Provider: {}, Model: {}", provider_name, provider_config.model);

    let workflow_definition = match args.r#loop.as_deref() {
        Some(loop_name) => match WorkflowLoader::new().load(loop_name) {
            Ok(wf) => {
                if let Err(errors) = validate_workflow(&wf) {
                    let messages: Vec<String> = errors.iter().map(|e| e.to_string()).collect();
                    tracing::warn!(
                        "Workflow '{}' failed validation: {}. Falling back to default mode.",
                        loop_name,
                        messages.join("; ")
                    );
                    None
                } else {
                    tracing::info!("Loaded workflow: {}", wf.name);
                    Some(wf)
                }
            }
            Err(e) => {
                tracing::warn!(
                    "Failed to load workflow '{}': {}. Falling back to default mode.",
                    loop_name,
                    e
                );
                None
            }
        },
        None => None,
    };

    let cwd = std::env::current_dir()?;
    let memory_binding = MemoryBinding::new(&cwd).unwrap_or_else(MemoryBinding::empty);
    memory_binding.load().await.ok();
    let memory_arc = Arc::new(memory_binding.clone());
    let tool_registry = build_tool_registry(cfg, Some(Arc::clone(&memory_arc)));
    let mut tool_names = tool_registry.list();
    tool_names.sort();
    tracing::info!("Available tools ({}): {}", tool_names.len(), tool_names.join(", "));

    let project_name = derive_project_name();
    let session_manager = if args.no_session_persistence {
        tracing::info!("Session persistence disabled (--no-session-persistence)");
        SessionManager::new()
    } else {
        SessionManager::with_persistence(
            dirs::home_dir().ok_or("HOME directory not found")?.join(".drift"),
            project_name,
        )
    };

    let compaction = cfg.resolve_compaction(&provider_name);

    let mcp_client_manager = McpClientManager::with_path(cfg.resolve_path());
    let permission_runtime = crate::acp_permission::PermissionRuntime::new(
        cfg.permission_mode(),
        cfg.classify_permission_set(),
    );
    let turn_timeout = cfg.turn_timeout_seconds.map(std::time::Duration::from_secs);
    let hooks_config =
        drift_tools::hooks_config::HooksConfig::load_merged(&cwd).unwrap_or_else(|e| {
            tracing::warn!("Failed to load hooks.yaml: {}; continuing with no hooks", e);
            Default::default()
        });
    let server = AcpServer::new(
        provider_config,
        tool_registry,
        mcp_client_manager,
        session_manager,
        workflow_definition,
        resume_session,
        stream,
        compaction,
        permission_runtime,
        active_agent.system_prompt,
        turn_timeout,
        memory_binding,
        cfg.resolved_tool_result_max_inline_bytes(),
        hooks_config,
        std::time::Duration::from_secs(cfg.resolved_tool_timeout_secs()),
        // The UI's changes panel needs file diffs; a process that does not serve
        // the UI keeps the pre-diff behaviour unless the operator opts in.
        std::sync::Arc::new(if web_ui { cfg.with_web_ui_defaults() } else { cfg.clone() }),
    )
    .map_err(|e| format!("Failed to create ACP server: {}", e))?;

    server.start_mcp_config_polling().await;
    Ok(server)
}

async fn run_acp(args: AcpArgs) -> Result<(), Box<dyn Error>> {
    // Nothing of this process's own is set up: no configuration is read and no vault opened.
    if let Some(target) = &args.attach {
        return Ok(acp_attach::run(
            target,
            args.session.clone(),
            acp_attach::environment(&args.attach_env)?,
        )
        .await?);
    }
    // If `--cwd` is provided, switch to it before anything else so that
    // `derive_project_name()` (used to scope session storage on disk) resolves
    // to the directory the session was originally created under. This matters
    // for `--session <id>` resume when that session lives in a different
    // project folder than the one drift was launched from.
    if let Some(ref cwd) = args.cwd {
        std::env::set_current_dir(cwd)
            .map_err(|e| format!("Failed to change to --cwd '{}': {}", cwd, e))?;
        tracing::info!("Changed working directory to --cwd: {}", cwd);
    }
    // `--claude` is chat-mode only: ACP clients drive sessions via
    // `session/new`, which would create a fresh session and never resume the
    // migrated one — a confusing silent no-op. Migrate in chat mode first,
    // then resume the printed id here with `--session`.
    if args.claude.is_some() {
        return Err("--claude is supported in chat mode only. \
                    Run `drift chat --claude <uuid>` to migrate (it prints the new session id), \
                    then resume it in ACP mode with `--session <id>`."
            .into());
    }
    let cfg = vault::load_config(if args.listen.is_some() {
        vault::NoTerminal::Wait
    } else {
        vault::NoTerminal::WaitForClient
    })?;
    let server = build_acp_server(&args, &cfg, serves_web_ui(args.listen)).await?;

    // Background commands and scripts die with the process: when the server ends, however it ends
    // (its client closed the channel, SIGTERM, SIGINT), every one still running is stopped first.
    if args.listen.is_some() {
        tokio::spawn(notify::watch_memory());
    }
    let outcome = serve_until_stopped(&server, &args, &cfg).await;
    let stopped = server.stop_all_background_tasks().await;
    if stopped > 0 {
        tracing::info!("stopped {stopped} background task(s) on exit");
        // Their processes are killed by their own threads as the cancel reaches them; give that a
        // moment before the process exits, since `process::exit` skips every destructor.
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    }
    outcome
}

/// Runs the server's transports until they end or the process is asked to stop (SIGTERM, SIGINT).
async fn serve_until_stopped(
    server: &acp_server::AcpServer,
    args: &AcpArgs,
    cfg: &config::DriftConfig,
) -> Result<(), Box<dyn Error>> {
    let stop = tokio_util::sync::CancellationToken::new();
    let mut serving = std::pin::pin!(serve_transports(server, args, cfg, &stop));
    tokio::select! {
        result = &mut serving => result,
        () = wait_for_stop_signal() => {
            tracing::info!("stop signal received; shutting down");
            // An SSH tunnel is a process of its own: left behind, it would keep the remote port
            // from the next drift.
            stop.cancel();
            let _ = tokio::time::timeout(std::time::Duration::from_secs(5), serving).await;
            Ok(())
        }
    }
}

/// Resolves when the process receives SIGTERM or SIGINT. Never resolves where neither can be
/// watched, so the server then simply runs until its transports end.
async fn wait_for_stop_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let (Ok(mut term), Ok(mut int)) =
            (signal(SignalKind::terminate()), signal(SignalKind::interrupt()))
        else {
            return std::future::pending().await;
        };
        tokio::select! {
            _ = term.recv() => {}
            _ = int.recv() => {}
        }
    }
    #[cfg(not(unix))]
    {
        if tokio::signal::ctrl_c().await.is_err() {
            std::future::pending::<()>().await;
        }
    }
}

async fn serve_transports(
    server: &acp_server::AcpServer,
    args: &AcpArgs,
    cfg: &config::DriftConfig,
    stop: &tokio_util::sync::CancellationToken,
) -> Result<(), Box<dyn Error>> {
    match args.listen {
        // Dual-transport mode: `--listen` is additive, not exclusive. Both
        // transports share the same `server` (and therefore the same
        // `ServerState` -- sessions, `ConnectionRegistry`, etc.), exactly
        // like two independent stdio processes pointed at the same
        // `--session <id>` today, except now in one process. Run both
        // concurrently with `try_join!`: since the WebSocket accept loop
        // only ever returns on a fatal bind/accept error (never "no more
        // clients"), the process naturally keeps serving WS connections
        // even after its stdio peer disconnects -- the right behavior for
        // `--listen`'s usual long-running-service use case.
        Some(addr) => {
            tracing::info!(
                "ACP server created, starting stdio + WebSocket transport on {}...",
                addr
            );
            let serve_options = build_serve_options(addr, args, cfg)?;
            let forward_cli = ws_forward::ForwardCliOptions {
                host: args.forward_host.clone(),
                remote_port: args.forward_port,
                remote_bind: args.forward_bind.clone(),
                ssh_port: args.forward_ssh_port,
                identity_file: args.forward_identity.clone(),
                agent_socket: args.forward_agent_socket.clone(),
                proxy: args.forward_proxy.clone(),
            };
            let forward_spec = ws_forward::resolve_forward_spec(
                addr,
                &forward_cli,
                cfg.web.forward.as_ref(),
                serve_options.gate.is_some(),
            )?;
            let forward_stop = stop.child_token();
            let forward_task = forward_spec.map(|spec| {
                let stop = forward_stop.clone();
                tokio::spawn(ws_forward::run(spec, stop))
            });
            #[cfg(feature = "zulip")]
            let zulip_task = cfg
                .zulip
                .as_ref()
                .filter(|z| z.enabled)
                .cloned()
                .map(|z| zulip_bridge::spawn_zulip_bridge(z, server.state().clone()));
            let transports = async {
                tokio::try_join!(
                    async {
                        server.run().await.map_err(|e| format!("stdio transport error: {}", e))
                    },
                    async {
                        server
                            .run_ws(serve_options)
                            .await
                            .map_err(|e| format!("WebSocket transport error: {}", e))
                    },
                )
            };
            let result = tokio::select! {
                result = transports => result.map(|_| ()),
                () = stop.cancelled() => Ok(()),
            };
            forward_stop.cancel();
            #[cfg(feature = "zulip")]
            if let Some(task) = zulip_task {
                task.abort();
            }
            if let Some(task) = forward_task {
                let _ = task.await;
            }
            result?;
        }
        None => {
            tracing::info!("ACP server created, starting stdio transport...");
            tokio::select! {
                result = server.run() => result.map_err(|e| format!("Server error: {}", e))?,
                () = stop.cancelled() => {}
            }
        }
    }

    Ok(())
}

/// The browser-facing options shared by `drift acp --listen` and `drift supervisor`, so both are
/// held to the same exposure rules.
pub(crate) struct BrowserOptions<'a> {
    pub tls_cert: Option<&'a std::path::PathBuf>,
    pub tls_key: Option<&'a std::path::PathBuf>,
    pub tls_self_signed: bool,
    pub tls_name: &'a [String],
    pub trust_proxy: &'a [String],
    pub allow_origin: &'a [String],
    pub listen_secret: Option<&'a String>,
}

impl<'a> BrowserOptions<'a> {
    fn from_acp(args: &'a AcpArgs) -> Self {
        Self {
            tls_cert: args.tls_cert.as_ref(),
            tls_key: args.tls_key.as_ref(),
            tls_self_signed: args.tls_self_signed,
            tls_name: &args.tls_name,
            trust_proxy: &args.trust_proxy,
            allow_origin: &args.allow_origin,
            listen_secret: args.listen_secret.as_ref(),
        }
    }
}

/// Turns the `--listen`/`--tls-*`/`--trust-proxy`/`--allow-origin` flags into
/// the transport's [`acp_ws::ServeOptions`], refusing an unsafe combination
/// (see [`ws_access::check_listen_safety`]) *before* anything binds a port.
fn build_serve_options(
    addr: std::net::SocketAddr,
    args: &AcpArgs,
    cfg: &config::DriftConfig,
) -> Result<acp_ws::ServeOptions, String> {
    #[allow(unused_mut)]
    let mut options = build_browser_serve_options(addr, &BrowserOptions::from_acp(args), cfg)?;
    #[cfg(unix)]
    {
        let owner = options.gate.is_some().then(|| cfg.web.local_owner()).flatten();
        if options.gate.is_some() && owner.is_none() {
            tracing::warn!(
                "sessions of `drift acp --attach` will not be seen in the browser: name their user \
                 first in web.auth.host_owners"
            );
        }
        options.local =
            local_socket::path(addr.port()).map(|path| local_socket::LocalSocket { path, owner });
    }
    Ok(options)
}

pub(crate) fn build_browser_serve_options(
    addr: std::net::SocketAddr,
    args: &BrowserOptions<'_>,
    cfg: &config::DriftConfig,
) -> Result<acp_ws::ServeOptions, String> {
    let trust_proxy_entries =
        if args.trust_proxy.is_empty() { cfg.web.trust_proxy.as_slice() } else { args.trust_proxy };
    let trusted_proxies = ws_access::TrustedProxies::parse(trust_proxy_entries)
        .map_err(|e| format!("--trust-proxy: {e}"))?;

    let tls_source = if let (Some(cert), Some(key)) = (args.tls_cert, args.tls_key) {
        Some(ws_tls::TlsSource::Files { cert: cert.clone(), key: key.clone() })
    } else if args.tls_self_signed {
        let dir = dirs::home_dir()
            .ok_or("--tls-self-signed: could not determine the home directory")?
            .join(".drift")
            .join("tls");
        // The listen address itself is always a valid name for the cert when
        // it is a concrete IP; a wildcard bind address is not.
        let mut names = args.tls_name.to_vec();
        if !addr.ip().is_unspecified() {
            names.push(addr.ip().to_string());
        }
        Some(ws_tls::TlsSource::SelfSigned { dir, names })
    } else {
        None
    };
    let tls = tls_source
        .as_ref()
        .map(ws_tls::load)
        .transpose()
        .map_err(|e| format!("TLS setup failed: {e}"))?;

    let gate = build_gate(cfg)?;
    let web = build_web_app();

    let assessment = ws_access::check_listen_safety(&ws_access::ListenConfig {
        addr,
        tls: tls.is_some(),
        // Either kind of credential counts: the shared `--listen-secret`, or a
        // configured user table for cookie login.
        has_secret: args.listen_secret.is_some() || gate.is_some(),
        behind_trusted_proxy: !trusted_proxies.is_empty(),
        // Anything that did not exist before the web transport work switches the
        // strict rules on; a bare `--listen [--listen-secret]` keeps working as
        // it always has (with a warning if it is exposed).
        web_features: web.is_some()
            || gate.is_some()
            || tls.is_some()
            || !trusted_proxies.is_empty()
            || !args.allow_origin.is_empty(),
    })
    .map_err(|e| e.to_string())?;
    if let Some(warning) = assessment.warning(&addr) {
        tracing::warn!("{warning}");
        eprintln!("warning: {warning}");
    }

    let audit_log = dirs::home_dir().map(|h| h.join(".drift").join("audit.log"));
    Ok(acp_ws::ServeOptions {
        addr,
        secret: args.listen_secret.cloned(),
        tls,
        trusted_proxies,
        origin_policy: ws_access::OriginPolicy::new(args.allow_origin),
        keepalive: acp_ws::KeepaliveConfig::default(),
        gate,
        web,
        audit_log,
        #[cfg(unix)]
        local: None,
    })
}

/// Whether this process will serve the bundled web UI: the binary has it and a
/// WebSocket listener is requested.
fn serves_web_ui(listen: Option<std::net::SocketAddr>) -> bool {
    cfg!(feature = "web") && listen.is_some()
}

/// The bundled browser UI, when this binary was built with it.
#[cfg(feature = "web")]
fn build_web_app() -> Option<std::sync::Arc<dyn drift_core::web_app::WebApp>> {
    Some(std::sync::Arc::new(drift_web::embedded::site()))
}

/// Without the `web` feature there is no UI to serve.
#[cfg(not(feature = "web"))]
fn build_web_app() -> Option<std::sync::Arc<dyn drift_core::web_app::WebApp>> {
    None
}

/// Builds the connection gate from `web.auth`.
///
/// `Ok(None)` when no users are configured (login is simply off). With users
/// configured, a malformed entry (e.g. a plaintext password where an argon2
/// hash belongs) is a startup error, not a user who silently can never sign in.
#[cfg(feature = "web-auth")]
fn build_gate(
    cfg: &config::DriftConfig,
) -> Result<Option<std::sync::Arc<dyn drift_core::web_gate::ConnectionGate>>, String> {
    if !cfg.web.auth_users_configured() {
        return Ok(None);
    }
    let value = cfg.web.auth.clone().unwrap_or(serde_yaml::Value::Null);
    let auth: drift_web_auth::WebAuthConfig =
        serde_yaml::from_value(value).map_err(|e| format!("web.auth: {e}"))?;
    let audit_path = dirs::home_dir()
        .ok_or("web.auth: could not determine the home directory for the audit log")?
        .join(".drift")
        .join("audit.log");
    let gate = auth.build(audit_path).map_err(|e| e.to_string())?;
    Ok(gate.map(|g| {
        std::sync::Arc::new(g) as std::sync::Arc<dyn drift_core::web_gate::ConnectionGate>
    }))
}

/// Without the `web-auth` feature there is no login to provide. If the
/// operator configured users anyway, refuse to start: serving the WebSocket
/// without the protection they asked for is the one outcome that must not
/// happen quietly.
#[cfg(not(feature = "web-auth"))]
fn build_gate(
    cfg: &config::DriftConfig,
) -> Result<Option<std::sync::Arc<dyn drift_core::web_gate::ConnectionGate>>, String> {
    if cfg.web.auth_users_configured() {
        return Err("web.auth.users is configured, but this drift binary was built without \
                    the `web-auth` feature, so there is no login to enforce. Rebuild with \
                    `--features web-auth`, or remove web.auth from config.yaml."
            .to_string());
    }
    Ok(None)
}

#[cfg(feature = "chat")]
async fn run_chat(args: AcpArgs) -> Result<(), Box<dyn Error>> {
    if args.attach.is_some() {
        return Err("--attach is for `drift acp`, not for chat".into());
    }
    chat::run_chat(args).await
}

/// Stand-in for [`run_chat`] when the `chat` feature is disabled: this
/// build has no interactive REPL compiled in, so report that plainly.
/// `should_use_chat_mode` never returns true in this build, so this is only
/// reachable via the explicit `chat` subcommand -- which itself doesn't
/// exist without this feature (see `Commands::Chat`'s own `#[cfg]`) -- so in
/// practice this is unreachable, kept only so `run_main`'s single dispatch
/// match doesn't need a second `#[cfg]`-gated arm.
#[cfg(not(feature = "chat"))]
#[allow(dead_code)]
async fn run_chat(_args: AcpArgs) -> Result<(), Box<dyn Error>> {
    Err("interactive chat mode requires the 'chat' feature, which this build of drift \
         was compiled without"
        .into())
}

async fn run_loops(args: LoopsArgs) -> Result<(), Box<dyn Error>> {
    let workflow_loader = match &args.loops_dir {
        Some(dir) => WorkflowLoader::with_custom_dir(dir),
        None => WorkflowLoader::new(),
    };

    if args.list {
        let workflows = workflow_loader.load_all_with_source()?;

        if workflows.is_empty() {
            println!("No workflows found.");
            println!("  Project: {}", workflow_loader.project_loops_dir().display());
            println!("  Global: {}", workflow_loader.global_loops_dir().display());
            if let Some(custom) = workflow_loader.custom_loops_dir() {
                println!("  Custom: {}", custom.display());
            }
            return Ok(());
        }

        println!("Available workflows:");
        for (name, def, source) in workflows {
            let desc = def.description.as_deref().unwrap_or("(no description)");
            let source_tag = match source {
                WorkflowSource::Custom => "[custom]",
                WorkflowSource::Project => "[project]",
                WorkflowSource::Global => "[global]",
            };
            println!("  - {} {}: {}", name, source_tag, desc);
        }
        return Ok(());
    }

    if let Some(workflow_name) = args.run {
        tracing::info!("Running workflow: {}", workflow_name);

        let workflow_def = workflow_loader.load(&workflow_name)?;

        if let Err(errors) = validate_workflow(&workflow_def) {
            let messages: Vec<String> = errors.iter().map(|e| e.to_string()).collect();
            eprintln!("Workflow validation failed: {}", messages.join("; "));
            std::process::exit(1);
        }

        let cfg = vault::load_config(vault::NoTerminal::Fail)?;
        let provider_name = cfg.resolve_provider(args.provider.as_deref());
        let provider_type = cfg
            .providers
            .get(&provider_name)
            .map(|pc| pc.effective_type(&provider_name))
            .unwrap_or_else(|| provider_name.clone());
        let model = cfg.resolve_model(&provider_name, args.model.as_deref());
        let api_key = cfg.resolve_api_key(&provider_name, args.api_key.as_deref());
        let stream_include_usage =
            cfg.providers.get(&provider_name).map(|pc| pc.stream_include_usage).unwrap_or(false);
        let context_window = cfg.providers.get(&provider_name).and_then(|pc| pc.context_window);

        let mut provider_config = DriftProviderConfig::new(provider_type, model)
            .with_stream_include_usage(stream_include_usage)
            .with_flatten_tool_messages(
                cfg.providers
                    .get(&provider_name)
                    .map(|pc| pc.flatten_tool_messages)
                    .unwrap_or(false),
            );
        if let Some(cw) = context_window {
            provider_config = provider_config.with_context_window(cw);
        }
        if let Some(mt) = cfg.providers.get(&provider_name).and_then(|pc| pc.max_tokens) {
            provider_config = provider_config.with_max_tokens(mt);
        }

        if let Some(k) = api_key {
            provider_config = provider_config.with_api_key(k);
        }

        if let Some(auth_type) = cfg.resolve_auth_type(&provider_name) {
            provider_config = provider_config.with_auth_type(auth_type);
        }
        if let Some(rrc) =
            cfg.providers.get(&provider_name).and_then(|p| p.requires_reasoning_content)
        {
            provider_config = provider_config.with_requires_reasoning_content(rrc);
        }

        let tool_registry = build_tool_registry(&cfg, None);
        let project_name = derive_project_name();
        let session_manager = SessionManager::with_persistence(
            dirs::home_dir().ok_or("HOME directory not found")?.join(".drift"),
            project_name,
        );

        let compaction = cfg.resolve_compaction(&provider_name);

        let mcp_client_manager = McpClientManager::with_path(cfg.resolve_path());
        let permission_runtime = crate::acp_permission::PermissionRuntime::new(
            cfg.permission_mode(),
            cfg.classify_permission_set(),
        );
        let discovered =
            crate::agents::discover_agents(&std::env::current_dir()?, dirs::home_dir().as_deref());
        let active_agent =
            crate::agents::resolve_active_agent(&discovered, None, cfg.default_agent.as_deref())?;
        let hooks_config =
            drift_tools::hooks_config::HooksConfig::load_merged(&std::env::current_dir()?)
                .unwrap_or_else(|e| {
                    tracing::warn!("Failed to load hooks.yaml: {}; continuing with no hooks", e);
                    Default::default()
                });
        let server = AcpServer::new(
            provider_config,
            tool_registry,
            mcp_client_manager,
            session_manager,
            None,
            None,
            false,
            compaction,
            permission_runtime,
            active_agent.system_prompt,
            None,
            MemoryBinding::empty(),
            cfg.resolved_tool_result_max_inline_bytes(),
            hooks_config,
            std::time::Duration::from_secs(cfg.resolved_tool_timeout_secs()),
            std::sync::Arc::new(cfg.clone()),
        )
        .map_err(|e| format!("Failed to create ACP server: {}", e))?;

        server.start_mcp_config_polling().await;

        let result = acp_server::AcpServer::run_workflow(
            server.state().clone(),
            &workflow_name,
            &workflow_def,
            None,
        )
        .await
        .map_err(|e| format!("Workflow execution error: {}", e))?;

        println!("Workflow result:\n{}", result);
        return Ok(());
    }

    println!("Usage: drift loops [OPTIONS]");
    println!();
    println!("Options:");
    println!("  --list                List available workflows");
    println!("  --run <NAME>          Run a specific workflow");
    println!("  --loops-dir <PATH>    Custom workflows directory");
    println!("  --provider <TYPE>     Provider type");
    println!("  --model <NAME>        Model name");

    Ok(())
}

fn load_config_for(use_global: bool) -> Result<McpServersConfig, Box<dyn Error>> {
    load_config_at(use_global, None)
}

fn load_config_at(
    use_global: bool,
    project_base: Option<&std::path::Path>,
) -> Result<McpServersConfig, Box<dyn Error>> {
    if use_global {
        Ok(McpServersConfig::load_from_path(&McpServersConfig::global_config_path())?)
    } else if let Some(base) = project_base {
        Ok(McpServersConfig::load_from(base)?)
    } else {
        Ok(McpServersConfig::load()?)
    }
}

fn save_config_for(config: &McpServersConfig, use_global: bool) -> Result<(), Box<dyn Error>> {
    save_config_at(config, use_global, None)
}

fn save_config_at(
    config: &McpServersConfig,
    use_global: bool,
    project_base: Option<&std::path::Path>,
) -> Result<(), Box<dyn Error>> {
    if use_global {
        config.save_global()?;
    } else if let Some(base) = project_base {
        config.save_to(base)?;
    } else {
        config.save()?;
    }
    Ok(())
}

fn toggle_enabled(name: &str, use_global: bool, enabled: bool) -> Result<(), Box<dyn Error>> {
    toggle_enabled_at(name, use_global, enabled, None)
}

fn toggle_enabled_at(
    name: &str,
    use_global: bool,
    enabled: bool,
    project_base: Option<&std::path::Path>,
) -> Result<(), Box<dyn Error>> {
    let mut config = load_config_at(use_global, project_base)?;
    let server = config
        .servers
        .iter_mut()
        .find(|s| s.name == name)
        .ok_or_else(|| format!("Error: Server '{}' not found", name))?;
    server.enabled = enabled;
    save_config_at(&config, use_global, project_base)?;
    let action = if enabled { "Enabled" } else { "Disabled" };
    println!("{} MCP server '{}'", action, name);
    Ok(())
}

async fn run_session(args: SessionArgs) -> Result<(), Box<dyn Error>> {
    match args.command {
        SessionCommands::Export { id, format, project, output } => {
            let export_format = match format.as_str() {
                "jsonl" => ExportFormat::Jsonl,
                "md" | "markdown" => ExportFormat::Markdown,
                _ => {
                    eprintln!("Error: Invalid format '{}'. Use 'jsonl' or 'md'.", format);
                    std::process::exit(1);
                }
            };

            let project_name = project.unwrap_or_else(derive_project_name);
            let base_dir = dirs::home_dir().ok_or("HOME directory not found")?.join(".drift");

            // Read-only: exporting an existing session must never fabricate
            // an empty directory for an id that turns out not to exist under
            // this project (see `SessionStore::open`'s doc).
            let store = SessionStore::open(&base_dir, &project_name, &id);
            let content = store.export_trajectory(export_format)?;

            match output {
                Some(path) => {
                    std::fs::write(&path, &content)
                        .map_err(|e| format!("Failed to write output file '{}': {}", path, e))?;
                    println!("Exported session '{}' to '{}' in {} format", id, path, export_format);
                }
                None => {
                    print!("{}", content);
                }
            }
        }
        SessionCommands::List { cwd, project } => {
            let base_dir = dirs::home_dir().ok_or("HOME directory not found")?.join(".drift");
            let entries = list_sessions_for_cli(base_dir, cwd.as_deref(), project.as_deref())
                .await
                .map_err(|e| e.to_string())?;
            print!("{}", format_session_list(&entries));
        }
    }
    Ok(())
}

/// Resolves the `drift session list` entries for the given filters,
/// mirroring ACP `session/list`'s own scoping rules exactly: neither
/// `cwd` nor `project` given lists every session across every project
/// folder under `base_dir/sessions/`; either given narrows to one
/// specific project's sessions (named directly by `project`, or derived
/// from the current directory via `derive_project_name` when only `cwd`
/// is given), additionally filtered to sessions whose own persisted `cwd`
/// matches `cwd` exactly when that filter is present.
async fn list_sessions_for_cli(
    base_dir: std::path::PathBuf,
    cwd: Option<&str>,
    project: Option<&str>,
) -> Result<Vec<drift_core::SessionListEntry>, drift_core::CoreError> {
    let project_name = project.map(String::from).unwrap_or_else(derive_project_name);
    let manager = SessionManager::with_persistence(base_dir, project_name);

    let entries = if cwd.is_some() || project.is_some() {
        manager.list_persisted_session_entries().await?
    } else {
        manager.list_all_persisted_session_entries().await?
    };

    Ok(match cwd {
        Some(filter_cwd) => {
            entries.into_iter().filter(|e| e.metadata.cwd.as_deref() == Some(filter_cwd)).collect()
        }
        None => entries,
    })
}

/// Renders `drift session list`'s human-readable output for `entries`: one
/// line per session (id, project, title, cwd, message count, last
/// activity), followed by a total count -- or a single "no sessions"
/// line when `entries` is empty. A pure function of its input so it's
/// directly unit-testable without touching the filesystem.
fn format_session_list(entries: &[drift_core::SessionListEntry]) -> String {
    if entries.is_empty() {
        return "No sessions found.\n".to_string();
    }
    let mut out = String::new();
    for entry in entries {
        let updated_at = entry
            .last_activity_at
            .map(|ts| ts.to_rfc3339())
            .unwrap_or_else(|| entry.metadata.created_at.clone());
        out.push_str(&format!(
            "{}  [{}]  {}  cwd={}  messages={}  updated={}\n",
            entry.metadata.id,
            entry.metadata.project_name,
            entry.metadata.name,
            entry.metadata.cwd.as_deref().unwrap_or("(none)"),
            entry.message_count,
            updated_at,
        ));
    }
    out.push_str(&format!("\n{} session(s) total.\n", entries.len()));
    out
}

async fn run_mcp(args: McpArgs) -> Result<(), Box<dyn Error>> {
    match args.command {
        McpCommands::Add { name, transport, command, args: server_args, url } => {
            let transport_type = match transport.as_str() {
                "http" => drift_tools::McpTransport::Http,
                _ => drift_tools::McpTransport::Stdio,
            };

            if transport_type == drift_tools::McpTransport::Http && url.is_none() {
                eprintln!("Error: --url is required for HTTP transport");
                std::process::exit(1);
            }
            if transport_type == drift_tools::McpTransport::Stdio && command.is_none() {
                eprintln!("Error: --command is required for stdio transport");
                std::process::exit(1);
            }

            let mut config = load_config_for(args.global)?;
            if config.servers.iter().any(|s| s.name == name) {
                eprintln!("Error: Server '{}' already exists", name);
                std::process::exit(1);
            }
            config.servers.push(drift_tools::McpServerConfig {
                name: name.clone(),
                transport: transport_type,
                command: command.unwrap_or_default(),
                args: server_args,
                url,
                description: None,
                enabled: true,
                env: std::collections::HashMap::new(),
                ..Default::default()
            });
            save_config_for(&config, args.global)?;
            let scope = if args.global { " [global]" } else { "" };
            println!("Added MCP server '{}'{}", name, scope);
        }
        McpCommands::Remove { name } => {
            let mut config = load_config_for(args.global)?;
            let initial_len = config.servers.len();
            config.servers.retain(|s| s.name != name);
            if config.servers.len() == initial_len {
                eprintln!("Error: Server '{}' not found", name);
                std::process::exit(1);
            }
            save_config_for(&config, args.global)?;
            let scope = if args.global { " [global]" } else { "" };
            println!("Removed MCP server '{}'{}", name, scope);
        }
        McpCommands::List => {
            let all_servers = drift_tools::McpServersConfig::load_all()?;
            if all_servers.is_empty() {
                println!("No MCP servers configured.");
                return Ok(());
            }
            println!("Configured MCP servers:");
            for entry in &all_servers {
                let s = &entry.config;
                let status = if s.enabled { "" } else { " [disabled]" };
                let source = format!("{}", entry.source);
                let desc =
                    s.description.as_deref().map(|d| format!(" — {}", d)).unwrap_or_default();
                let args_str = if s.args.is_empty() {
                    String::new()
                } else {
                    format!(" {}", s.args.join(" "))
                };
                println!("  - {}: {}{}{}{}{}", s.name, s.command, args_str, status, source, desc);
            }
        }
        McpCommands::Show { name } => {
            let all_servers = drift_tools::McpServersConfig::load_all()?;
            let entry = all_servers
                .iter()
                .find(|e| e.config.name == name)
                .ok_or_else(|| format!("Error: Server '{}' not found", name))?;
            let s = &entry.config;
            println!("Name:        {}", s.name);
            println!("Transport:   {:?}", s.transport);
            if s.transport == drift_tools::McpTransport::Stdio {
                println!("Command:     {}", s.command);
            }
            if let Some(ref url) = s.url {
                println!("URL:         {}", url);
            }
            let args_display =
                if s.args.is_empty() { "(none)".to_string() } else { s.args.join(" ") };
            println!("Args:        {}", args_display);
            println!("Description: {}", s.description.as_deref().unwrap_or("(none)"));
            println!("Enabled:     {}", s.enabled);
            println!("Source:      {}", entry.source);
            if !s.env.is_empty() {
                println!("Environment:");
                for (k, v) in &s.env {
                    println!("  {}={}", k, v);
                }
            }
        }
        McpCommands::Enable { name } => {
            toggle_enabled(&name, args.global, true)?;
        }
        McpCommands::Disable { name } => {
            toggle_enabled(&name, args.global, false)?;
        }
        McpCommands::Tools { name } => {
            // Find the server config, connect via MCP SDK (rmcp), and list its tools.
            let all_servers = drift_tools::McpServersConfig::load_all()?;
            let entry = all_servers
                .iter()
                .find(|e| e.config.name == name)
                .ok_or_else(|| format!("Error: Server '{}' not found in config", name))?;
            let s = &entry.config;

            if !s.enabled {
                eprintln!("Warning: Server '{}' is disabled.", name);
            }

            let manager = McpClientManager::new();
            match s.transport {
                drift_tools::McpTransport::Http => {
                    let url = s.url.as_deref().ok_or_else(|| {
                        format!("Error: Server '{}' has HTTP transport but no URL configured", name)
                    })?;
                    manager
                        .add_server_http(name.clone(), url.to_string(), s.auth_header.clone())
                        .await
                        .map_err(|e| {
                            format!("Failed to connect to MCP server '{}': {}", name, e)
                        })?;
                }
                drift_tools::McpTransport::Stdio => {
                    manager
                        .add_server(name.clone(), s.command.clone(), s.args.clone())
                        .await
                        .map_err(|e| {
                            format!("Failed to connect to MCP server '{}': {}", name, e)
                        })?;
                }
            }

            match manager.list_server_tools(&name).await {
                Ok(tools) => {
                    if tools.is_empty() {
                        println!("Server '{}' exposes no tools.", name);
                    } else {
                        println!("Tools exposed by '{}':", name);
                        for tool in &tools {
                            println!("  - {}", tool);
                        }
                        println!("Total: {} tool(s)", tools.len());
                    }
                }
                Err(e) => {
                    eprintln!("Warning: Could not list tools from '{}': {}", name, e);
                }
            }

            manager.shutdown().await;
        }
    }
    Ok(())
}

async fn run_plugin(args: PluginArgs) -> Result<(), Box<dyn Error>> {
    match args.command {
        PluginCommands::Install { name, source } => {
            if plugin_manager::is_url_source(&source) {
                eprintln!(
                    "Warning: installing '{name}' from a remote URL — its agents/commands/skills \
                     become executable instructions (system prompts, injected turns) the model \
                     will follow. Only install plugins you trust."
                );
            }
            match plugin_manager::install(&name, &source) {
                Ok(report) => {
                    println!("Installed plugin '{}' from {}", report.name, source);
                    println!("  Root:     {}", report.root.display());
                    match &report.agents_dir {
                        Some(p) => println!("  Agents:   {}", p.display()),
                        None => println!("  Agents:   (none)"),
                    }
                    match &report.commands_dir {
                        Some(p) => println!("  Commands: {}", p.display()),
                        None => println!("  Commands: (none)"),
                    }
                    match &report.skills_dir {
                        Some(p) => println!("  Skills:   {}", p.display()),
                        None => println!("  Skills:   (none)"),
                    }
                }
                Err(e) => {
                    eprintln!("Error: {e}");
                    std::process::exit(1);
                }
            }
        }
        PluginCommands::Remove { name } => match plugin_manager::remove(&name) {
            Ok(()) => println!("Removed plugin '{}'", name),
            Err(e) => {
                eprintln!("Error: {e}");
                std::process::exit(1);
            }
        },
        PluginCommands::List => match plugin_manager::list() {
            Ok(plugins) if plugins.is_empty() => println!("No plugins installed."),
            Ok(plugins) => {
                println!("Installed plugins:");
                for (name, cfg) in &plugins {
                    let mut parts = Vec::new();
                    if cfg.agents_dir.is_some() {
                        parts.push("agents");
                    }
                    if cfg.commands_dir.is_some() {
                        parts.push("commands");
                    }
                    if cfg.skills_dir.is_some() {
                        parts.push("skills");
                    }
                    println!("  - {}: {} [{}]", name, cfg.source, parts.join(", "));
                }
            }
            Err(e) => {
                eprintln!("Error: {e}");
                std::process::exit(1);
            }
        },
        PluginCommands::Show { name } => match plugin_manager::show(&name) {
            Ok(cfg) => {
                println!("Name:     {}", name);
                println!("Source:   {}", cfg.source);
                println!("Root:     {}", cfg.root.display());
                match &cfg.agents_dir {
                    Some(p) => println!("Agents:   {}", p.display()),
                    None => println!("Agents:   (none)"),
                }
                match &cfg.commands_dir {
                    Some(p) => println!("Commands: {}", p.display()),
                    None => println!("Commands: (none)"),
                }
                match &cfg.skills_dir {
                    Some(p) => println!("Skills:   {}", p.display()),
                    None => println!("Skills:   (none)"),
                }
            }
            Err(e) => {
                eprintln!("Error: {e}");
                std::process::exit(1);
            }
        },
    }
    Ok(())
}

async fn run_keygen() -> Result<(), Box<dyn Error>> {
    match generate_keypair() {
        Ok((private_path, public_path)) => {
            println!("Generated Ed25519 key pair:");
            println!("  Private key: {}", private_path.display());
            println!("  Public key:  {}", public_path.display());
            Ok(())
        }
        Err(KeyError::KeyAlreadyExists(path)) => {
            eprintln!("Error: Key pair already exists at {}", path.display());
            eprintln!("  Remove the existing keys or use a custom location.");
            std::process::exit(1);
        }
        Err(e) => {
            eprintln!("Error generating key pair: {}", e);
            std::process::exit(1);
        }
    }
}

/// Reads a password without echoing it when stdin is a terminal (asking twice
/// to catch a typo), or one line from stdin otherwise.
#[cfg(feature = "web-auth")]
fn read_password_noecho() -> Result<String, Box<dyn Error>> {
    use std::io::{BufRead, IsTerminal};
    if !std::io::stdin().is_terminal() {
        let mut line = String::new();
        std::io::stdin().lock().read_line(&mut line)?;
        return Ok(line.trim_end_matches(['\r', '\n']).to_string());
    }
    let first = rpassword::prompt_password("Password: ")?;
    let second = rpassword::prompt_password("Repeat password: ")?;
    if first != second {
        return Err("passwords do not match".into());
    }
    Ok(first)
}

async fn run_auth(args: AuthArgs) -> Result<(), Box<dyn Error>> {
    match args.command {
        #[cfg(feature = "web-auth")]
        AuthCommands::HashPassword => {
            let password = read_password_noecho()?;
            match drift_web_auth::hash_password(&password) {
                Ok(hash) => {
                    println!("{hash}");
                    Ok(())
                }
                Err(e) => {
                    eprintln!("Error: {e}");
                    std::process::exit(1);
                }
            }
        }
        AuthCommands::ChatgptLogin { auth_path } => {
            match drift_provider::chatgpt_auth::login(auth_path.as_deref()).await {
                Ok(outcome) => {
                    println!("Signed in to ChatGPT successfully.");
                    if let Some(id) = outcome.account_id {
                        println!("  Account id: {id}");
                    }
                    println!("  Credentials saved to: {}", outcome.auth_path.display());
                    println!(
                        "\nUse it in config.yaml with:\n  providers:\n    chatgpt:\n      type: \
                         openai-chatgpt\n      model: <model-name>\n      chatgpt_auth_path: {}\
                         \n\n(Omit chatgpt_auth_path if you used the default location -- running \
                         `drift auth chatgpt-login --auth-path <file>` again for a different \
                         account lets you configure several independent ChatGPT logins at once, \
                         one provider entry per account.)",
                        outcome.auth_path.display()
                    );
                    Ok(())
                }
                Err(e) => {
                    eprintln!("ChatGPT sign-in failed: {e}");
                    std::process::exit(1);
                }
            }
        }
    }
}

async fn run_sign(args: SignArgs) -> Result<(), Box<dyn Error>> {
    if !args.script.exists() {
        eprintln!("Error: Script file '{}' not found.", args.script.display());
        std::process::exit(1);
    }

    match sign_script(&args.script) {
        Ok(()) => {
            println!("Signed script: {}", args.script.display());
            Ok(())
        }
        Err(SignError::EmptyScript) => {
            eprintln!("Error: Script has no content to sign.");
            std::process::exit(1);
        }
        Err(SignError::KeyLoadFailed(KeyError::HomeDirNotFound)) => {
            eprintln!("Error: Home directory not found.");
            std::process::exit(1);
        }
        Err(SignError::KeyLoadFailed(KeyError::ReadFailed(path, _))) => {
            eprintln!("Error: No signing key found at {}", path.display());
            eprintln!("  Run 'drift keygen' first to generate a key pair.");
            std::process::exit(1);
        }
        Err(SignError::KeyLoadFailed(KeyError::InvalidPrivateKey(_))) => {
            eprintln!("Error: Invalid signing key format.");
            eprintln!("  Run 'drift keygen' to regenerate a key pair.");
            std::process::exit(1);
        }
        Err(e) => {
            eprintln!("Error signing script: {}", e);
            std::process::exit(1);
        }
    }
}

#[cfg(test)]
mod tests {
    use clap::Parser;
    fn parsed(line: &str) -> Result<super::Cli, clap::Error> {
        super::argv::parse(line.split(' ').map(std::ffi::OsString::from))
    }

    fn acp(line: &str) -> super::AcpArgs {
        match parsed(line).unwrap_or_else(|e| panic!("{line}: {e}")).command {
            Some(super::Commands::Acp(args)) => args,
            other => panic!("{line}: {other:?}"),
        }
    }

    #[test]
    fn acp_options_mean_the_same_on_either_side_of_the_command() {
        for line in [
            "drift --attach=h:1 --attach-env A acp --attach-env B",
            "drift --attach-env A acp --attach=h:1 --attach-env B",
            "drift --attach --attach-env A,B acp --attach h:1",
            "drift acp --attach h:1 --attach-env A --attach-env B",
        ] {
            let args = acp(line);
            assert_eq!(args.attach.as_deref(), Some("h:1"), "{line}");
            assert_eq!(args.attach_env, ["A", "B"], "{line}");
        }
        let args = acp("drift -p one --log-level debug --stream -mx acp -p two");
        assert_eq!((args.provider.as_deref(), args.model.as_deref()), (Some("two"), Some("x")));
        assert!(args.stream);
        assert_eq!(acp("drift -p one acp").provider.as_deref(), Some("one"));
    }

    #[test]
    fn what_cannot_go_together_cannot_across_the_command_either() {
        for line in [
            "drift -p one acp --attach",
            "drift --attach=h:1 acp -p one",
            "drift --attach-env A acp",
            "drift acp --session a --session b",
        ] {
            assert!(parsed(line).is_err(), "{line}");
        }
    }

    #[test]
    fn test_cli_parsing() {
        let cli = super::Cli::parse_from(["drift", "--log-level", "debug"]);
        assert_eq!(cli.log_level, "debug");
    }

    #[test]
    fn test_cli_default_log_level() {
        let cli = super::Cli::parse_from(["drift"]);
        assert_eq!(cli.log_level, "info");
    }

    #[test]
    fn test_acp_provider_model_short_flags() {
        let cli = super::Cli::parse_from(["drift", "acp", "-p", "agnes", "-m", "agnes-2.0-flash"]);
        match cli.command {
            Some(super::Commands::Acp(args)) => {
                assert_eq!(args.provider.as_deref(), Some("agnes"));
                assert_eq!(args.model.as_deref(), Some("agnes-2.0-flash"));
            }
            _ => panic!("expected acp subcommand"),
        }
    }

    #[test]
    fn bare_drift_accepts_acp_options_without_subcommand() {
        let cli = super::Cli::parse_from([
            "drift",
            "-p",
            "agnes",
            "-m",
            "agnes-2.0-flash",
            "--session",
            "my-session-id",
        ]);
        assert!(cli.command.is_none());
        assert_eq!(cli.common_args.provider.as_deref(), Some("agnes"));
        assert_eq!(cli.common_args.model.as_deref(), Some("agnes-2.0-flash"));
        assert_eq!(cli.common_args.session.as_deref(), Some("my-session-id"));
    }

    #[test]
    #[cfg(feature = "chat")]
    fn parses_chat_subcommand_with_provider_and_model() {
        let cli = super::Cli::parse_from(["drift", "chat", "-p", "agnes", "-m", "agnes-2.0-flash"]);
        match cli.command {
            Some(super::Commands::Chat(args)) => {
                assert_eq!(args.provider.as_deref(), Some("agnes"));
                assert_eq!(args.model.as_deref(), Some("agnes-2.0-flash"));
            }
            _ => panic!("expected Commands::Chat"),
        }
    }

    #[test]
    fn test_build_tool_registry_has_all_tools() {
        let registry = super::build_tool_registry(&super::config::DriftConfig::default(), None);
        let tools = registry.list();

        let expected_tools = vec![
            "agent",
            "command",
            "directory_create",
            "directory_list",
            "file_append",
            "file_copy",
            "file_delete",
            "file_edit",
            "file_exists",
            "file_glob",
            "file_grep",
            "file_info",
            "file_move",
            "file_read",
            "file_search",
            "file_write",
            "media_read",
            "report_findings",
            "script_exec",
            "shell_exec",
            "skill",
            "web_crawl",
            "web_download",
            "web_fetch",
        ];

        assert_eq!(
            tools.len(),
            expected_tools.len(),
            "Expected {} tools, found {}",
            expected_tools.len(),
            tools.len()
        );

        for tool_name in expected_tools {
            assert!(tools.contains(&tool_name.to_string()), "Missing tool: {}", tool_name);
        }
    }

    #[test]
    fn test_build_tool_registry_no_duplicates() {
        let registry = super::build_tool_registry(&super::config::DriftConfig::default(), None);
        let tools = registry.list();
        let mut sorted_tools = tools.clone();
        sorted_tools.sort();
        sorted_tools.dedup();
        assert_eq!(tools.len(), sorted_tools.len(), "Found duplicate tool registrations");
    }

    /// Measures system prompt + tool body sizes for Sonnet-5 gate analysis.
    /// Run: `cargo test -p drift -- measure_body_sizes --nocapture`
    #[test]
    fn measure_body_sizes() {
        let registry = super::build_tool_registry(&super::config::DriftConfig::default(), None);
        let tool_count = registry.list().len();

        // 1. Tool documentation (markdown injected into system prompt)
        let tool_docs = registry.generate_tool_documentation();

        // 2. Raw tool schemas (Anthropic JSON format)
        let tool_schemas: Vec<serde_json::Value> = registry
            .list()
            .iter()
            .filter_map(|name| registry.get(name))
            .map(|tool| {
                serde_json::json!({
                    "name": tool.name(),
                    "description": tool.description(),
                    "input_schema": tool.parameters_schema(),
                })
            })
            .collect();
        let tool_schemas_json = serde_json::to_string(&tool_schemas).unwrap();

        // 3. System prompt — the actual coding agent built into the binary
        let coding_agent = crate::agents::builtin_agents()
            .into_iter()
            .find(|a| a.name == "coding")
            .expect("coding agent must exist");
        let system_text = coding_agent.system_prompt;

        let system_block = serde_json::json!([{
            "type": "text",
            "text": system_text,
            "cache_control": {"type": "ephemeral"}
        }]);
        let system_json = serde_json::to_string(&system_block).unwrap();

        // 4. With tool docs injected
        let system_with_docs = format!("{system_text}\n\n{tool_docs}");
        let system_block_with_docs = serde_json::json!([{
            "type": "text",
            "text": &system_with_docs,
            "cache_control": {"type": "ephemeral"}
        }]);
        let system_with_docs_json = serde_json::to_string(&system_block_with_docs).unwrap();

        // 5. Full request bodies
        let body = serde_json::json!({
            "model": "claude-sonnet-5",
            "max_tokens": 256,
            "messages": [{"role": "user", "content": [{"type": "text", "text": "hi"}]}],
            "system": system_block,
            "tools": tool_schemas,
        });
        let body_json = serde_json::to_string(&body).unwrap();

        let body_with_docs = serde_json::json!({
            "model": "claude-sonnet-5",
            "max_tokens": 256,
            "messages": [{"role": "user", "content": [{"type": "text", "text": "hi"}]}],
            "system": system_block_with_docs,
            "tools": tool_schemas,
        });
        let body_with_docs_json = serde_json::to_string(&body_with_docs).unwrap();

        // --- Output ---
        println!();
        println!("╔══════════════════════════════════════════════════════════╗");
        println!("║       DRIFT BODY SIZE ANALYSIS (Sonnet-5 Gate)         ║");
        println!("╠══════════════════════════════════════════════════════════╣");

        // Per-tool breakdown
        println!("║ Per-Tool Schema Sizes                                   ║");
        println!("╠══════════════════════════════════════════════════════════╣");
        let mut names = registry.list();
        names.sort();
        let mut total_schema: usize = 0;
        for name in &names {
            if let Some(tool) = registry.get(name) {
                let schema = serde_json::json!({
                    "name": tool.name(),
                    "description": tool.description(),
                    "input_schema": tool.parameters_schema(),
                });
                let schema_len = serde_json::to_string(&schema).unwrap().len();
                let desc_len = tool.description().len();
                total_schema += schema_len;
                println!("  {:<25} {:>6}B  (desc {:>5}B)", name, schema_len, desc_len);
            }
        }
        println!("  ─────────────────────────  ──────");
        println!(
            "  TOTAL ({tool_count} tools)                {:>6}B  ({:.1}KB)",
            total_schema,
            total_schema as f64 / 1024.0
        );

        println!("╠══════════════════════════════════════════════════════════╣");
        println!("║ Component Sizes                                         ║");
        println!("╠══════════════════════════════════════════════════════════╣");
        println!(
            "  System text (plain):       {:>7}B  ({:.1}KB)",
            system_text.len(),
            system_text.len() as f64 / 1024.0
        );
        println!(
            "  System text + tool docs:   {:>7}B  ({:.1}KB)",
            system_with_docs.len(),
            system_with_docs.len() as f64 / 1024.0
        );
        println!("  System JSON block:         {:>7}B", system_json.len());
        println!(
            "  System JSON + docs:        {:>7}B  ({:.1}KB)",
            system_with_docs_json.len(),
            system_with_docs_json.len() as f64 / 1024.0
        );
        println!(
            "  Tool schemas (JSON):       {:>7}B  ({:.1}KB)",
            tool_schemas_json.len(),
            tool_schemas_json.len() as f64 / 1024.0
        );

        println!("╠══════════════════════════════════════════════════════════╣");
        println!("║ Full Request Body                                       ║");
        println!("╠══════════════════════════════════════════════════════════╣");
        println!(
            "  Body (system only):        {:>7}B  ({:.1}KB)",
            body_json.len(),
            body_json.len() as f64 / 1024.0
        );
        println!(
            "  Body (system + tool docs): {:>7}B  ({:.1}KB)",
            body_with_docs_json.len(),
            body_with_docs_json.len() as f64 / 1024.0
        );

        let gate_kb: f64 = 71.0;
        let gap_kb = gate_kb - body_with_docs_json.len() as f64 / 1024.0;
        println!("╠══════════════════════════════════════════════════════════╣");
        println!("║ Gate Analysis                                           ║");
        println!("╠══════════════════════════════════════════════════════════╣");
        println!("  Sonnet-5 gate estimate:    {:>7.0}KB", gate_kb);
        println!(
            "  Current max body:          {:>7.1}KB",
            body_with_docs_json.len() as f64 / 1024.0
        );
        if gap_kb > 0.0 {
            println!(
                "  Gap to gate:               {:>7.1}KB (need {}B more)",
                gap_kb,
                (gap_kb * 1024.0) as usize
            );
        } else {
            println!("  ✅ Above gate threshold (by {:.1}KB)", -gap_kb);
        }
        println!("╚══════════════════════════════════════════════════════════╝");
        println!();
        println!("Note: actual body varies with conversation length.");
        println!("This measures the minimal first-request body size.");
    }

    #[test]
    fn test_cli_acp_defaults() {
        let cli = super::Cli::parse_from(["drift", "acp"]);

        match cli.command {
            Some(super::Commands::Acp(args)) => {
                assert_eq!(args.provider, None);
                assert_eq!(args.model, None);
                assert_eq!(args.api_key, None);
                assert_eq!(args.r#loop, None);
            }
            _ => panic!("Expected Acp command"),
        }
    }

    #[test]
    fn test_cli_acp_custom() {
        let cli = super::Cli::parse_from([
            "drift",
            "acp",
            "--provider",
            "anthropic",
            "--model",
            "claude-sonnet-4-6",
            "--api-key",
            "sk-test",
            "--loop",
            "coding",
        ]);

        match cli.command {
            Some(super::Commands::Acp(args)) => {
                assert_eq!(args.provider.as_deref(), Some("anthropic"));
                assert_eq!(args.model.as_deref(), Some("claude-sonnet-4-6"));
                assert_eq!(args.api_key, Some("sk-test".to_string()));
                assert_eq!(args.r#loop.as_deref(), Some("coding"));
            }
            _ => panic!("Expected Acp command"),
        }
    }

    #[test]
    fn test_cli_acp_loop_default() {
        let cli = super::Cli::parse_from(["drift", "acp"]);

        match cli.command {
            Some(super::Commands::Acp(args)) => {
                assert_eq!(args.r#loop, None);
            }
            _ => panic!("Expected Acp command"),
        }

        let cli_with_loop = super::Cli::parse_from(["drift", "acp", "--loop", "research"]);
        match cli_with_loop.command {
            Some(super::Commands::Acp(args)) => {
                assert_eq!(args.r#loop.as_deref(), Some("research"));
            }
            _ => panic!("Expected Acp command"),
        }
    }

    #[test]
    fn test_cli_acp_with_session_flag() {
        let cli = super::Cli::parse_from(["drift", "acp", "--session", "my-session-id"]);

        match cli.command {
            Some(super::Commands::Acp(args)) => {
                assert_eq!(args.session.as_deref(), Some("my-session-id"));
            }
            _ => panic!("Expected Acp command"),
        }
    }

    #[test]
    fn test_cli_acp_with_no_session_persistence() {
        let cli = super::Cli::parse_from(["drift", "acp", "--no-session-persistence"]);

        match cli.command {
            Some(super::Commands::Acp(args)) => {
                assert!(args.no_session_persistence);
            }
            _ => panic!("Expected Acp command"),
        }
    }

    #[test]
    fn test_cli_acp_all_flags_combined() {
        let cli = super::Cli::parse_from([
            "drift",
            "acp",
            "--provider",
            "anthropic",
            "--model",
            "claude-sonnet-4-6",
            "--api-key",
            "sk-test",
            "--base-url",
            "https://api.example.com",
            "--loop",
            "research",
            "--session",
            "resume-me",
            "--no-session-persistence",
        ]);

        match cli.command {
            Some(super::Commands::Acp(args)) => {
                assert_eq!(args.provider.as_deref(), Some("anthropic"));
                assert_eq!(args.model.as_deref(), Some("claude-sonnet-4-6"));
                assert_eq!(args.api_key, Some("sk-test".to_string()));
                assert_eq!(args.base_url, Some("https://api.example.com".to_string()));
                assert_eq!(args.r#loop.as_deref(), Some("research"));
                assert_eq!(args.session.as_deref(), Some("resume-me"));
                assert!(args.no_session_persistence);
            }
            _ => panic!("Expected Acp command"),
        }
    }

    #[test]
    fn test_cli_acp_stream_flag() {
        let cli = super::Cli::parse_from(["drift", "acp"]);
        match cli.command {
            Some(super::Commands::Acp(args)) => assert!(!args.stream, "stream defaults OFF"),
            _ => panic!("expected acp command"),
        }
        let cli_on = super::Cli::parse_from(["drift", "acp", "--stream"]);
        match cli_on.command {
            Some(super::Commands::Acp(args)) => assert!(args.stream, "--stream enables streaming"),
            _ => panic!("expected acp command"),
        }
    }

    #[test]
    fn test_cli_loops_list() {
        let cli = super::Cli::parse_from(["drift", "loops", "--list"]);

        match cli.command {
            Some(super::Commands::Loops(args)) => {
                assert!(args.list);
            }
            _ => panic!("Expected Loops command"),
        }
    }

    #[test]
    fn test_cli_loops_run() {
        let cli =
            super::Cli::parse_from(["drift", "loops", "--run", "example", "--provider", "openai"]);

        match cli.command {
            Some(super::Commands::Loops(args)) => {
                assert_eq!(args.run, Some("example".to_string()));
                assert_eq!(args.provider.as_deref(), Some("openai"));
            }
            _ => panic!("Expected Loops command"),
        }
    }

    #[test]
    fn test_cli_loops_custom_dir() {
        let cli = super::Cli::parse_from([
            "drift",
            "loops",
            "--loops-dir",
            "/custom/workflows",
            "--list",
        ]);

        match cli.command {
            Some(super::Commands::Loops(args)) => {
                assert!(args.list);
                assert_eq!(args.loops_dir, Some("/custom/workflows".to_string()));
            }
            _ => panic!("Expected Loops command"),
        }
    }

    #[test]
    fn test_mcp_add_subcommand() {
        let cli = super::Cli::parse_from([
            "drift",
            "mcp",
            "add",
            "my-server",
            "--command",
            "node",
            "--args",
            "app.js",
        ]);

        match cli.command {
            Some(super::Commands::Mcp(args)) => match args.command {
                super::McpCommands::Add { name, command, args, url, .. } => {
                    assert_eq!(name, "my-server");
                    assert_eq!(command, Some("node".to_string()));
                    assert_eq!(args, vec!["app.js".to_string()]);
                    assert_eq!(url, None);
                }
                _ => panic!("Expected Add command"),
            },
            _ => panic!("Expected Mcp command"),
        }
    }

    #[test]
    fn test_mcp_remove_subcommand() {
        let cli = super::Cli::parse_from(["drift", "mcp", "remove", "my-server"]);

        match cli.command {
            Some(super::Commands::Mcp(args)) => match args.command {
                super::McpCommands::Remove { name } => {
                    assert_eq!(name, "my-server");
                }
                _ => panic!("Expected Remove command"),
            },
            _ => panic!("Expected Mcp command"),
        }
    }

    #[test]
    fn test_mcp_list_subcommand() {
        let cli = super::Cli::parse_from(["drift", "mcp", "list"]);

        match cli.command {
            Some(super::Commands::Mcp(args)) => match args.command {
                super::McpCommands::List => {}
                _ => panic!("Expected List command"),
            },
            _ => panic!("Expected Mcp command"),
        }
    }

    #[test]
    fn test_mcp_show_subcommand() {
        let cli = super::Cli::parse_from(["drift", "mcp", "show", "my-server"]);

        match cli.command {
            Some(super::Commands::Mcp(args)) => match args.command {
                super::McpCommands::Show { name } => {
                    assert_eq!(name, "my-server");
                }
                _ => panic!("Expected Show command"),
            },
            _ => panic!("Expected Mcp command"),
        }
    }

    #[test]
    fn test_mcp_enable_subcommand() {
        let cli = super::Cli::parse_from(["drift", "mcp", "enable", "my-server"]);

        match cli.command {
            Some(super::Commands::Mcp(args)) => match args.command {
                super::McpCommands::Enable { name } => {
                    assert_eq!(name, "my-server");
                }
                _ => panic!("Expected Enable command"),
            },
            _ => panic!("Expected Mcp command"),
        }
    }

    #[test]
    fn test_mcp_disable_subcommand() {
        let cli = super::Cli::parse_from(["drift", "mcp", "disable", "my-server"]);

        match cli.command {
            Some(super::Commands::Mcp(args)) => match args.command {
                super::McpCommands::Disable { name } => {
                    assert_eq!(name, "my-server");
                }
                _ => panic!("Expected Disable command"),
            },
            _ => panic!("Expected Mcp command"),
        }
    }

    #[test]
    fn test_mcp_tools_subcommand() {
        let cli = super::Cli::parse_from(["drift", "mcp", "tools", "my-server"]);

        match cli.command {
            Some(super::Commands::Mcp(args)) => match args.command {
                super::McpCommands::Tools { name } => {
                    assert_eq!(name, "my-server");
                }
                _ => panic!("Expected Tools command"),
            },
            _ => panic!("Expected Mcp command"),
        }
    }

    #[test]
    fn test_mcp_global_flag() {
        let cli = super::Cli::parse_from(["drift", "mcp", "--global", "list"]);

        match cli.command {
            Some(super::Commands::Mcp(args)) => {
                assert!(args.global);
                match args.command {
                    super::McpCommands::List => {}
                    _ => panic!("Expected List command"),
                }
            }
            _ => panic!("Expected Mcp command"),
        }

        let cli_no_global = super::Cli::parse_from(["drift", "mcp", "list"]);
        match cli_no_global.command {
            Some(super::Commands::Mcp(args)) => {
                assert!(!args.global);
            }
            _ => panic!("Expected Mcp command"),
        }
    }

    #[tokio::test]
    async fn test_auto_connect_on_acp() {
        let manager = drift_tools::McpClientManager::new();
        // Verify that auto-connect doesn't panic (may load global config)
        super::auto_connect_mcp_servers(&manager).await;
        let count = manager.server_count().await;
        // count depends on whether global MCP config exists — just verify no panic
        let _ = count;
    }

    // --- Runtime integration tests for MCP subcommands ---

    fn temp_project() -> tempfile::TempDir {
        tempfile::tempdir().expect("Failed to create temp dir")
    }

    fn make_config(servers: Vec<drift_tools::McpServerConfig>) -> drift_tools::McpServersConfig {
        drift_tools::McpServersConfig { servers }
    }

    fn make_server(name: &str, command: &str) -> drift_tools::McpServerConfig {
        drift_tools::McpServerConfig {
            name: name.to_string(),
            transport: drift_tools::McpTransport::Stdio,
            command: command.to_string(),
            args: vec![],
            url: None,
            auth_header: None,
            oauth_token_url: None,
            oauth_client_id: None,
            oauth_client_secret: None,
            oauth_scopes: vec![],
            description: None,
            enabled: true,
            env: std::collections::HashMap::new(),
        }
    }

    #[test]
    fn test_load_config_at_empty_project() {
        let dir = temp_project();
        let config = super::load_config_at(false, Some(dir.path())).unwrap();
        assert!(config.servers.is_empty());
    }

    #[test]
    fn test_save_and_load_config_at() {
        let dir = temp_project();
        let config = make_config(vec![make_server("srv", "cmd")]);
        super::save_config_at(&config, false, Some(dir.path())).unwrap();
        let loaded = super::load_config_at(false, Some(dir.path())).unwrap();
        assert_eq!(loaded.servers.len(), 1);
        assert_eq!(loaded.servers[0].name, "srv");
    }

    #[test]
    fn test_add_then_list_then_remove() {
        let dir = temp_project();

        // Add
        let mut config = super::load_config_at(false, Some(dir.path())).unwrap();
        assert!(config.servers.is_empty());
        config.servers.push(make_server("one", "cmd1"));
        config.servers.push(make_server("two", "cmd2"));
        super::save_config_at(&config, false, Some(dir.path())).unwrap();

        // List (verify both exist)
        let loaded = super::load_config_at(false, Some(dir.path())).unwrap();
        assert_eq!(loaded.servers.len(), 2);
        assert!(loaded.servers.iter().any(|s| s.name == "one"));
        assert!(loaded.servers.iter().any(|s| s.name == "two"));

        // Remove "one"
        let mut config = super::load_config_at(false, Some(dir.path())).unwrap();
        let initial = config.servers.len();
        config.servers.retain(|s| s.name != "one");
        assert_eq!(config.servers.len(), initial - 1);
        super::save_config_at(&config, false, Some(dir.path())).unwrap();

        // Verify removed
        let loaded = super::load_config_at(false, Some(dir.path())).unwrap();
        assert_eq!(loaded.servers.len(), 1);
        assert_eq!(loaded.servers[0].name, "two");
    }

    #[test]
    fn test_enable_disable_cycle() {
        let dir = temp_project();

        // Add server
        let config = make_config(vec![make_server("toggle-me", "cmd")]);
        super::save_config_at(&config, false, Some(dir.path())).unwrap();

        // Initially enabled
        let loaded = super::load_config_at(false, Some(dir.path())).unwrap();
        assert!(loaded.servers[0].enabled);

        // Disable
        super::toggle_enabled_at("toggle-me", false, false, Some(dir.path())).unwrap();
        let loaded = super::load_config_at(false, Some(dir.path())).unwrap();
        assert!(!loaded.servers[0].enabled);

        // Enable
        super::toggle_enabled_at("toggle-me", false, true, Some(dir.path())).unwrap();
        let loaded = super::load_config_at(false, Some(dir.path())).unwrap();
        assert!(loaded.servers[0].enabled);
    }

    #[test]
    fn test_toggle_enabled_nonexistent_server() {
        let dir = temp_project();
        let config = make_config(vec![]);
        super::save_config_at(&config, false, Some(dir.path())).unwrap();

        let result = super::toggle_enabled_at("ghost", false, true, Some(dir.path()));
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("not found"));
    }

    #[test]
    fn test_show_server_details() {
        let dir = temp_project();
        let config = make_config(vec![drift_tools::McpServerConfig {
            name: "detailed".to_string(),
            transport: drift_tools::McpTransport::Stdio,
            command: "node".to_string(),
            args: vec!["--inspect".to_string(), "app.js".to_string()],
            url: None,
            auth_header: None,
            oauth_token_url: None,
            oauth_client_id: None,
            oauth_client_secret: None,
            oauth_scopes: vec![],
            description: Some("A test server".to_string()),
            enabled: false,
            env: {
                let mut m = std::collections::HashMap::new();
                m.insert("NODE_ENV".to_string(), "test".to_string());
                m
            },
        }]);
        super::save_config_at(&config, false, Some(dir.path())).unwrap();

        let loaded = super::load_config_at(false, Some(dir.path())).unwrap();
        let s = &loaded.servers[0];
        assert_eq!(s.name, "detailed");
        assert_eq!(s.command, "node");
        assert_eq!(s.args, vec!["--inspect", "app.js"]);
        assert_eq!(s.description, Some("A test server".to_string()));
        assert!(!s.enabled);
        assert_eq!(s.env.get("NODE_ENV").unwrap(), "test");
    }

    #[test]
    fn test_remove_nonexistent_graceful_handling() {
        let dir = temp_project();
        let config = make_config(vec![make_server("keep", "cmd")]);
        super::save_config_at(&config, false, Some(dir.path())).unwrap();

        let mut config = super::load_config_at(false, Some(dir.path())).unwrap();
        let initial = config.servers.len();
        config.servers.retain(|s| s.name != "no-such-server");
        // No error — just silently retains all
        assert_eq!(config.servers.len(), initial);
    }

    #[test]
    fn test_add_duplicate_detection() {
        let dir = temp_project();
        let config = make_config(vec![make_server("dup", "cmd")]);
        super::save_config_at(&config, false, Some(dir.path())).unwrap();

        // Simulate the duplicate check from run_mcp
        let config = super::load_config_at(false, Some(dir.path())).unwrap();
        let exists = config.servers.iter().any(|s| s.name == "dup");
        assert!(exists);
    }

    #[tokio::test]
    async fn test_auto_connect_skips_disabled() {
        let dir = temp_project();
        let config = make_config(vec![
            drift_tools::McpServerConfig {
                name: "enabled-srv".to_string(),
                transport: drift_tools::McpTransport::Stdio,
                command: "nonexistent-cmd".to_string(),
                args: vec![],
                url: None,
                auth_header: None,
                oauth_token_url: None,
                oauth_client_id: None,
                oauth_client_secret: None,
                oauth_scopes: vec![],
                description: None,
                enabled: true,
                env: std::collections::HashMap::new(),
            },
            drift_tools::McpServerConfig {
                name: "disabled-srv".to_string(),
                transport: drift_tools::McpTransport::Stdio,
                command: "valid-cmd".to_string(),
                args: vec![],
                url: None,
                auth_header: None,
                oauth_token_url: None,
                oauth_client_id: None,
                oauth_client_secret: None,
                oauth_scopes: vec![],
                description: None,
                enabled: false,
                env: std::collections::HashMap::new(),
            },
        ]);
        super::save_config_at(&config, false, Some(dir.path())).unwrap();

        // Verify config has both servers with correct enabled states
        let loaded = super::load_config_at(false, Some(dir.path())).unwrap();
        assert_eq!(loaded.servers.len(), 2);
        let enabled = loaded.servers.iter().find(|s| s.name == "enabled-srv").unwrap();
        assert!(enabled.enabled);
        let disabled = loaded.servers.iter().find(|s| s.name == "disabled-srv").unwrap();
        assert!(!disabled.enabled);
    }

    #[test]
    fn test_http_transport_config_roundtrip() {
        let dir = temp_project();
        let config = make_config(vec![drift_tools::McpServerConfig {
            name: "http-srv".to_string(),
            transport: drift_tools::McpTransport::Http,
            command: String::new(),
            args: vec![],
            url: Some("http://localhost:8080/mcp".to_string()),
            auth_header: Some("Bearer test-token".to_string()),
            description: Some("HTTP MCP server".to_string()),
            enabled: true,
            env: std::collections::HashMap::new(),
            ..Default::default()
        }]);
        super::save_config_at(&config, false, Some(dir.path())).unwrap();

        let loaded = super::load_config_at(false, Some(dir.path())).unwrap();
        let s = &loaded.servers[0];
        assert_eq!(s.name, "http-srv");
        assert_eq!(s.transport, drift_tools::McpTransport::Http);
        assert_eq!(s.url, Some("http://localhost:8080/mcp".to_string()));
        assert_eq!(s.auth_header, Some("Bearer test-token".to_string()));
        assert_eq!(s.description, Some("HTTP MCP server".to_string()));
        assert!(s.command.is_empty());
    }

    #[test]
    fn test_oauth_config_fields() {
        let dir = temp_project();
        let config = make_config(vec![drift_tools::McpServerConfig {
            name: "oauth-srv".to_string(),
            transport: drift_tools::McpTransport::Http,
            command: String::new(),
            args: vec![],
            url: Some("https://api.example.com/mcp".to_string()),
            oauth_token_url: Some("https://auth.example.com/token".to_string()),
            oauth_client_id: Some("client-123".to_string()),
            oauth_client_secret: Some("secret-456".to_string()),
            oauth_scopes: vec!["read".to_string(), "write".to_string()],
            description: None,
            enabled: true,
            env: std::collections::HashMap::new(),
            ..Default::default()
        }]);
        super::save_config_at(&config, false, Some(dir.path())).unwrap();

        let loaded = super::load_config_at(false, Some(dir.path())).unwrap();
        let s = &loaded.servers[0];
        assert_eq!(s.oauth_token_url, Some("https://auth.example.com/token".to_string()));
        assert_eq!(s.oauth_client_id, Some("client-123".to_string()));
        assert_eq!(s.oauth_client_secret, Some("secret-456".to_string()));
        assert_eq!(s.oauth_scopes, vec!["read", "write"]);
    }

    #[test]
    fn test_mcp_add_http_transport_cli() {
        let cli = super::Cli::parse_from([
            "drift",
            "mcp",
            "add",
            "http-srv",
            "--transport",
            "http",
            "--url",
            "http://localhost:8080/mcp",
        ]);

        match cli.command {
            Some(super::Commands::Mcp(args)) => match args.command {
                super::McpCommands::Add { name, transport, command, url, .. } => {
                    assert_eq!(name, "http-srv");
                    assert_eq!(transport, "http");
                    assert_eq!(command, None);
                    assert_eq!(url, Some("http://localhost:8080/mcp".to_string()));
                }
                _ => panic!("Expected Add command"),
            },
            _ => panic!("Expected Mcp command"),
        }
    }

    #[test]
    fn test_session_export_default_format() {
        let cli = super::Cli::parse_from(["drift", "session", "export", "session-123"]);

        match cli.command {
            Some(super::Commands::Session(args)) => match args.command {
                super::SessionCommands::Export { id, format, project, output } => {
                    assert_eq!(id, "session-123");
                    assert_eq!(format, "jsonl");
                    assert_eq!(project, None);
                    assert_eq!(output, None);
                }
                _ => panic!("Expected Export command"),
            },
            _ => panic!("Expected Session command"),
        }
    }

    #[test]
    fn test_session_export_markdown_format() {
        let cli =
            super::Cli::parse_from(["drift", "session", "export", "session-456", "--format", "md"]);

        match cli.command {
            Some(super::Commands::Session(args)) => match args.command {
                super::SessionCommands::Export { id, format, .. } => {
                    assert_eq!(id, "session-456");
                    assert_eq!(format, "md");
                }
                _ => panic!("Expected Export command"),
            },
            _ => panic!("Expected Session command"),
        }
    }

    #[test]
    fn test_session_export_with_output_long() {
        let cli = super::Cli::parse_from([
            "drift",
            "session",
            "export",
            "session-789",
            "--output",
            "/tmp/output.md",
        ]);

        match cli.command {
            Some(super::Commands::Session(args)) => match args.command {
                super::SessionCommands::Export { id, output, .. } => {
                    assert_eq!(id, "session-789");
                    assert_eq!(output, Some("/tmp/output.md".to_string()));
                }
                _ => panic!("Expected Export command"),
            },
            _ => panic!("Expected Session command"),
        }
    }

    #[test]
    fn test_session_export_with_output_short() {
        let cli = super::Cli::parse_from([
            "drift",
            "session",
            "export",
            "session-abc",
            "-o",
            "/tmp/out.md",
        ]);

        match cli.command {
            Some(super::Commands::Session(args)) => match args.command {
                super::SessionCommands::Export { id, output, .. } => {
                    assert_eq!(id, "session-abc");
                    assert_eq!(output, Some("/tmp/out.md".to_string()));
                }
                _ => panic!("Expected Export command"),
            },
            _ => panic!("Expected Session command"),
        }
    }

    #[test]
    fn test_session_export_with_project() {
        let cli = super::Cli::parse_from([
            "drift",
            "session",
            "export",
            "session-abc",
            "--project",
            "my-project",
        ]);

        match cli.command {
            Some(super::Commands::Session(args)) => match args.command {
                super::SessionCommands::Export { id, project, .. } => {
                    assert_eq!(id, "session-abc");
                    assert_eq!(project, Some("my-project".to_string()));
                }
                _ => panic!("Expected Export command"),
            },
            _ => panic!("Expected Session command"),
        }
    }

    #[test]
    fn test_session_export_full_options() {
        let cli = super::Cli::parse_from([
            "drift",
            "session",
            "export",
            "session-full",
            "--format",
            "jsonl",
            "--project",
            "custom-project",
            "--output",
            "output.jsonl",
        ]);

        match cli.command {
            Some(super::Commands::Session(args)) => match args.command {
                super::SessionCommands::Export { id, format, project, output } => {
                    assert_eq!(id, "session-full");
                    assert_eq!(format, "jsonl");
                    assert_eq!(project, Some("custom-project".to_string()));
                    assert_eq!(output, Some("output.jsonl".to_string()));
                }
                _ => panic!("Expected Export command"),
            },
            _ => panic!("Expected Session command"),
        }
    }

    #[test]
    fn test_session_list_bare() {
        let cli = super::Cli::parse_from(["drift", "session", "list"]);

        match cli.command {
            Some(super::Commands::Session(args)) => match args.command {
                super::SessionCommands::List { cwd, project } => {
                    assert_eq!(cwd, None);
                    assert_eq!(project, None);
                }
                _ => panic!("Expected List command"),
            },
            _ => panic!("Expected Session command"),
        }
    }

    #[test]
    fn test_session_list_with_cwd() {
        let cli = super::Cli::parse_from(["drift", "session", "list", "--cwd", "/tmp/project-a"]);

        match cli.command {
            Some(super::Commands::Session(args)) => match args.command {
                super::SessionCommands::List { cwd, project } => {
                    assert_eq!(cwd, Some("/tmp/project-a".to_string()));
                    assert_eq!(project, None);
                }
                _ => panic!("Expected List command"),
            },
            _ => panic!("Expected Session command"),
        }
    }

    #[test]
    fn test_session_list_with_project() {
        let cli = super::Cli::parse_from(["drift", "session", "list", "--project", "my-project"]);

        match cli.command {
            Some(super::Commands::Session(args)) => match args.command {
                super::SessionCommands::List { cwd, project } => {
                    assert_eq!(cwd, None);
                    assert_eq!(project, Some("my-project".to_string()));
                }
                _ => panic!("Expected List command"),
            },
            _ => panic!("Expected Session command"),
        }
    }

    #[test]
    fn test_session_list_with_cwd_and_project() {
        let cli = super::Cli::parse_from([
            "drift",
            "session",
            "list",
            "--cwd",
            "/tmp/project-a",
            "--project",
            "my-project",
        ]);

        match cli.command {
            Some(super::Commands::Session(args)) => match args.command {
                super::SessionCommands::List { cwd, project } => {
                    assert_eq!(cwd, Some("/tmp/project-a".to_string()));
                    assert_eq!(project, Some("my-project".to_string()));
                }
                _ => panic!("Expected List command"),
            },
            _ => panic!("Expected Session command"),
        }
    }

    // --- session list runtime tests (list_sessions_for_cli / format_session_list) ---

    #[tokio::test]
    async fn list_sessions_for_cli_with_neither_filter_spans_every_project() {
        let dir = tempfile::tempdir().unwrap();
        let base_dir = dir.path().to_path_buf();
        drift_core::SessionManager::with_persistence(base_dir.clone(), "project-a".to_string())
            .create_session_with_id("session-in-a", "Session A".to_string())
            .await;
        drift_core::SessionManager::with_persistence(base_dir.clone(), "project-b".to_string())
            .create_session_with_id("session-in-b", "Session B".to_string())
            .await;

        let entries = super::list_sessions_for_cli(base_dir, None, None).await.unwrap();
        assert_eq!(entries.len(), 2, "must include sessions from both projects: {entries:?}");
        assert!(entries.iter().any(|e| e.metadata.id == "session-in-a"));
        assert!(entries.iter().any(|e| e.metadata.id == "session-in-b"));
    }

    #[tokio::test]
    async fn list_sessions_for_cli_with_project_scopes_to_one_project() {
        let dir = tempfile::tempdir().unwrap();
        let base_dir = dir.path().to_path_buf();
        drift_core::SessionManager::with_persistence(base_dir.clone(), "project-a".to_string())
            .create_session_with_id("session-in-a", "Session A".to_string())
            .await;
        drift_core::SessionManager::with_persistence(base_dir.clone(), "project-b".to_string())
            .create_session_with_id("session-in-b", "Session B".to_string())
            .await;

        let entries =
            super::list_sessions_for_cli(base_dir, None, Some("project-a")).await.unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].metadata.id, "session-in-a");
    }

    #[tokio::test]
    async fn list_sessions_for_cli_with_cwd_filters_within_the_derived_project() {
        let dir = tempfile::tempdir().unwrap();
        let base_dir = dir.path().to_path_buf();
        let manager =
            drift_core::SessionManager::with_persistence(base_dir.clone(), "project-a".to_string());
        let session_x = manager.create_session_with_id("session-x", "Session X".to_string()).await;
        let session_y = manager.create_session_with_id("session-y", "Session Y".to_string()).await;
        manager
            .set_session_cwd(&session_x.id, std::path::PathBuf::from("/tmp/dir-x"))
            .await
            .unwrap();
        manager
            .set_session_cwd(&session_y.id, std::path::PathBuf::from("/tmp/dir-y"))
            .await
            .unwrap();

        let entries = super::list_sessions_for_cli(base_dir, Some("/tmp/dir-x"), Some("project-a"))
            .await
            .unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].metadata.id, "session-x");
    }

    #[test]
    fn format_session_list_reports_no_sessions_for_an_empty_slice() {
        assert_eq!(super::format_session_list(&[]), "No sessions found.\n");
    }

    #[test]
    fn format_session_list_includes_id_project_cwd_and_total_count() {
        let entry = drift_core::SessionListEntry {
            metadata: drift_core::SessionMetadata {
                id: "sess-1".to_string(),
                name: "My Session".to_string(),
                created_at: "2026-01-01T00:00:00+00:00".to_string(),
                model: None,
                status: drift_core::SessionStatus::Active,
                project_id: None,
                project_name: "proj-a".to_string(),
                mode: None,
                config: Default::default(),
                cwd: Some("/tmp/proj-a".to_string()),
                owner: None,
            },
            last_activity_at: None,
            message_count: 3,
            last_user_message_at: None,
        };
        let out = super::format_session_list(&[entry]);
        assert!(out.contains("sess-1"), "got: {out}");
        assert!(out.contains("[proj-a]"), "got: {out}");
        assert!(out.contains("cwd=/tmp/proj-a"), "got: {out}");
        assert!(out.contains("messages=3"), "got: {out}");
        assert!(out.contains("1 session(s) total."), "got: {out}");
    }

    // --- Run subcommand tests ---

    #[test]
    fn test_run_subcommand_basic() {
        let cli = super::Cli::parse_from(["drift", "run", "script.drift"]);

        match cli.command {
            Some(super::Commands::Run(args)) => {
                assert_eq!(args.script, Some(std::path::PathBuf::from("script.drift")));
                assert!(!args.check);
                assert!(!args.list);
            }
            _ => panic!("Expected Run command"),
        }
    }

    #[test]
    fn test_run_check_flag() {
        let cli = super::Cli::parse_from(["drift", "run", "script.drift", "--check"]);

        match cli.command {
            Some(super::Commands::Run(args)) => {
                assert!(args.check);
                assert_eq!(args.script, Some(std::path::PathBuf::from("script.drift")));
            }
            _ => panic!("Expected Run command"),
        }
    }

    #[test]
    fn test_run_list_flag() {
        let cli = super::Cli::parse_from(["drift", "run", "--list"]);

        match cli.command {
            Some(super::Commands::Run(args)) => {
                assert!(args.list);
                assert!(args.script.is_none());
            }
            _ => panic!("Expected Run command"),
        }
    }

    #[test]
    fn test_run_provider_and_model() {
        let cli = super::Cli::parse_from([
            "drift",
            "run",
            "script.drift",
            "--provider",
            "anthropic",
            "--model",
            "claude-sonnet-4-6",
        ]);

        match cli.command {
            Some(super::Commands::Run(args)) => {
                assert_eq!(args.provider.as_deref(), Some("anthropic"));
                assert_eq!(args.model.as_deref(), Some("claude-sonnet-4-6"));
            }
            _ => panic!("Expected Run command"),
        }
    }

    #[test]
    fn test_run_default_provider() {
        let cli = super::Cli::parse_from(["drift", "run", "script.drift"]);

        match cli.command {
            Some(super::Commands::Run(args)) => {
                assert_eq!(args.provider, None);
                assert_eq!(args.model, None);
            }
            _ => panic!("Expected Run command"),
        }
    }

    #[test]
    fn test_run_env_vars() {
        let cli = super::Cli::parse_from([
            "drift",
            "run",
            "script.drift",
            "--env",
            "KEY1=val1",
            "KEY2=val2",
        ]);

        match cli.command {
            Some(super::Commands::Run(args)) => {
                assert_eq!(args.env_vars, vec!["KEY1=val1", "KEY2=val2"]);
            }
            _ => panic!("Expected Run command"),
        }
    }

    #[test]
    fn test_run_watch_flag() {
        let cli = super::Cli::parse_from(["drift", "run", "script.drift", "--watch"]);

        match cli.command {
            Some(super::Commands::Run(args)) => {
                assert!(args.watch);
            }
            _ => panic!("Expected Run command"),
        }
    }

    #[test]
    fn test_run_inspect_flag() {
        let cli = super::Cli::parse_from(["drift", "run", "script.drift", "--inspect"]);

        match cli.command {
            Some(super::Commands::Run(args)) => {
                assert!(args.inspect);
            }
            _ => panic!("Expected Run command"),
        }
    }

    // --- Script signing subcommand tests ---

    #[test]
    fn test_keygen_subcommand() {
        let cli = super::Cli::parse_from(["drift", "keygen"]);

        match cli.command {
            Some(super::Commands::Keygen) => {}
            _ => panic!("Expected Keygen command"),
        }
    }

    #[test]
    fn test_sign_subcommand() {
        let cli = super::Cli::parse_from(["drift", "sign", "script.drift"]);

        match cli.command {
            Some(super::Commands::Sign(args)) => {
                assert_eq!(args.script, std::path::PathBuf::from("script.drift"));
            }
            _ => panic!("Expected Sign command"),
        }
    }

    #[test]
    fn test_run_allow_untrusted_flag() {
        let cli = super::Cli::parse_from(["drift", "run", "script.drift", "--allow-untrusted"]);

        match cli.command {
            Some(super::Commands::Run(args)) => {
                assert!(args.allow_untrusted);
                assert_eq!(args.script, Some(std::path::PathBuf::from("script.drift")));
            }
            _ => panic!("Expected Run command"),
        }
    }

    #[test]
    fn test_run_allow_untrusted_default_false() {
        let cli = super::Cli::parse_from(["drift", "run", "script.drift"]);

        match cli.command {
            Some(super::Commands::Run(args)) => {
                assert!(!args.allow_untrusted);
            }
            _ => panic!("Expected Run command"),
        }
    }

    #[test]
    fn test_run_allow_untrusted_with_other_flags() {
        let cli = super::Cli::parse_from([
            "drift",
            "run",
            "script.drift",
            "--check",
            "--allow-untrusted",
            "--provider",
            "anthropic",
        ]);

        match cli.command {
            Some(super::Commands::Run(args)) => {
                assert!(args.allow_untrusted);
                assert!(args.check);
                assert_eq!(args.provider.as_deref(), Some("anthropic"));
            }
            _ => panic!("Expected Run command"),
        }
    }
}
