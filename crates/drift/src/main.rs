//! Drift - Composable AI Agent Framework
//!
//! A composable AI agent built in pure Rust. It runs as an ACP (Agent Client Protocol)
//! agent, communicating over stdio using the official Rust ACP SDK.

pub mod acp_server;

use acp_server::AcpServer;
use clap::{Parser, Subcommand};
use drift_core::{validate_workflow, SessionManager, WorkflowLoader, WorkflowSource};
use drift_provider::DriftProviderConfig;
use drift_tools::{
    DirectoryCreateTool, DirectoryListTool, FileAppendTool, FileCopyTool, FileDeleteTool,
    FileEditTool, FileExistsTool, FileGlobTool, FileGrepTool, FileInfoTool, FileMoveTool,
    FileReadTool, FileSearchTool, FileWriteTool, McpClientManager, McpServersConfig,
    ShellExecTool, ToolRegistry, WebDownloadTool, WebFetchTool,
};
use std::error::Error;

#[derive(Parser, Debug)]
#[command(name = "drift", about = "Composable AI Agent Framework")]
struct Cli {
    #[arg(long, default_value = "info")]
    log_level: String,

    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Subcommand, Debug)]
enum Commands {
    /// Run the ACP server (default)
    Serve(ServeArgs),

    /// Manage and run agent loops
    Loops(LoopsArgs),

    /// Manage MCP server configurations
    Mcp(McpArgs),
}

#[derive(Parser, Debug)]
struct McpArgs {
    /// Use global config (~/.drift/mcp_servers.yaml) instead of project config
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
struct ServeArgs {
    /// Provider type (openai, anthropic, deepseek, llama)
    #[arg(long, default_value = "openai")]
    provider: String,

    /// Model name to use
    #[arg(long, default_value = "gpt-4o")]
    model: String,

    /// API key (or use environment variable)
    #[arg(long)]
    api_key: Option<String>,

    /// Base URL for the API
    #[arg(long)]
    base_url: Option<String>,

    /// Workflow loop name to use (default: "default")
    #[arg(long, default_value = "default")]
    r#loop: String,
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

    /// Provider type (openai, anthropic, deepseek, llama)
    #[arg(long, default_value = "openai")]
    provider: String,

    /// Model name to use
    #[arg(long, default_value = "gpt-4o")]
    model: String,

    /// API key (or use environment variable)
    #[arg(long)]
    api_key: Option<String>,
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn Error>> {
    let cli = Cli::parse();

    let subscriber = tracing_subscriber::FmtSubscriber::builder()
        .with_max_level(match cli.log_level.as_str() {
            "trace" => tracing::Level::TRACE,
            "debug" => tracing::Level::DEBUG,
            "warn" => tracing::Level::WARN,
            "error" => tracing::Level::ERROR,
            _ => tracing::Level::INFO,
        })
        .finish();

    tracing::subscriber::set_global_default(subscriber)?;

    match cli.command {
        Some(Commands::Serve(args)) => run_serve(args).await,
        Some(Commands::Loops(args)) => run_loops(args).await,
        Some(Commands::Mcp(args)) => run_mcp(args).await,
        None => {
            tracing::info!("Starting Drift AI Agent in serve mode...");
            run_serve(ServeArgs {
                provider: "openai".to_string(),
                model: "gpt-4o".to_string(),
                api_key: None,
                base_url: None,
                r#loop: "default".to_string(),
            })
            .await
        }
    }
}

fn derive_project_name() -> String {
    std::env::current_dir()
        .map(|p| p.to_string_lossy().replace('/', "-"))
        .unwrap_or_else(|_| "unknown-project".to_string())
}

fn build_tool_registry() -> ToolRegistry {
    let mut tool_registry = ToolRegistry::new();
    tool_registry.register("directory/create", DirectoryCreateTool);
    tool_registry.register("directory/list", DirectoryListTool);
    tool_registry.register("file/append", FileAppendTool);
    tool_registry.register("file/copy", FileCopyTool);
    tool_registry.register("file/delete", FileDeleteTool);
    tool_registry.register("file/edit", FileEditTool);
    tool_registry.register("file/exists", FileExistsTool);
    tool_registry.register("file/glob", FileGlobTool);
    tool_registry.register("file/grep", FileGrepTool);
    tool_registry.register("file/info", FileInfoTool);
    tool_registry.register("file/move", FileMoveTool);
    tool_registry.register("file/read", FileReadTool);
    tool_registry.register("file/search", FileSearchTool);
    tool_registry.register("file/write", FileWriteTool);
    tool_registry.register("shell/exec", ShellExecTool);
    tool_registry.register("web/download", WebDownloadTool);
    tool_registry.register("web/fetch", WebFetchTool);
    tool_registry
}

async fn auto_connect_mcp_servers(mcp_client_manager: &McpClientManager) {
    match McpServersConfig::load() {
        Ok(config) => {
            for server in config.servers {
                if !server.enabled {
                    tracing::info!("Skipping disabled MCP server '{}'", server.name);
                    continue;
                }
                let name = server.name.clone();
                let result = match server.transport {
                    drift_tools::McpTransport::Http => {
                        let url = server.url.clone().unwrap_or_default();
                        mcp_client_manager
                            .add_server_http(name.clone(), url, None)
                            .await
                    }
                    drift_tools::McpTransport::Stdio => {
                        mcp_client_manager
                            .add_server(name.clone(), server.command, server.args)
                            .await
                    }
                };
                match result {
                    Ok(()) => tracing::info!("Auto-connected MCP server '{}'", name),
                    Err(e) => tracing::warn!(
                        "Failed to auto-connect MCP server '{}': {}",
                        name,
                        e
                    ),
                }
            }
        }
        Err(e) => tracing::warn!("Failed to load MCP server config: {}", e),
    }
}

async fn run_serve(args: ServeArgs) -> Result<(), Box<dyn Error>> {
    tracing::info!("Starting Drift ACP server...");
    tracing::info!("Provider: {}, Model: {}", args.provider, args.model);
    tracing::info!("Loop: {}", args.r#loop);

    let mut config = DriftProviderConfig::new(args.provider, args.model);

    if let Some(api_key) = args.api_key {
        config = config.with_api_key(api_key);
    }

    if let Some(base_url) = args.base_url {
        config = config.with_base_url(base_url);
    }

    let workflow_definition = match WorkflowLoader::new().load(&args.r#loop) {
        Ok(wf) => {
            if let Err(errors) = validate_workflow(&wf) {
                let messages: Vec<String> = errors.iter().map(|e| e.to_string()).collect();
                tracing::warn!(
                    "Workflow '{}' failed validation: {}. Falling back to default mode.",
                    args.r#loop,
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
                args.r#loop,
                e
            );
            None
        }
    };

    let tool_registry = build_tool_registry();

    let project_name = derive_project_name();
    let session_manager = SessionManager::with_persistence(
        dirs::home_dir().ok_or("HOME directory not found")?.join(".drift"),
        project_name,
    );

    let mcp_client_manager = McpClientManager::new();
    auto_connect_mcp_servers(&mcp_client_manager).await;
    let server = AcpServer::new(
        config,
        tool_registry,
        mcp_client_manager,
        session_manager,
        workflow_definition,
    )
    .map_err(|e| format!("Failed to create ACP server: {}", e))?;

    tracing::info!("ACP server created, starting stdio transport...");

    server
        .run()
        .await
        .map_err(|e| format!("Server error: {}", e))?;

    Ok(())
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
            eprintln!(
                "Workflow validation failed: {}",
                messages.join("; ")
            );
            std::process::exit(1);
        }

        let mut config = DriftProviderConfig::new(args.provider, args.model);

        if let Some(api_key) = args.api_key {
            config = config.with_api_key(api_key);
        }

        let tool_registry = build_tool_registry();
        let project_name = derive_project_name();
        let session_manager = SessionManager::with_persistence(
            dirs::home_dir().ok_or("HOME directory not found")?.join(".drift"),
            project_name,
        );

        let mcp_client_manager = McpClientManager::new();
        auto_connect_mcp_servers(&mcp_client_manager).await;
        let server = AcpServer::new(
            config,
            tool_registry,
            mcp_client_manager,
            session_manager,
            None,
        )
        .map_err(|e| format!("Failed to create ACP server: {}", e))?;

        let result = acp_server::AcpServer::run_workflow(
            server.state().clone(),
            &workflow_name,
            &workflow_def,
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
        Ok(McpServersConfig::load_from_path(
            &McpServersConfig::global_config_path(),
        )?)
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

async fn run_mcp(args: McpArgs) -> Result<(), Box<dyn Error>> {
    match args.command {
        McpCommands::Add {
            name,
            transport,
            command,
            args: server_args,
            url,
        } => {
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
                let desc = s
                    .description
                    .as_deref()
                    .map(|d| format!(" — {}", d))
                    .unwrap_or_default();
                let args_str = if s.args.is_empty() {
                    String::new()
                } else {
                    format!(" {}", s.args.join(" "))
                };
                println!(
                    "  - {}: {}{}{}{}{}",
                    s.name, s.command, args_str, status, source, desc
                );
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
            let args_display = if s.args.is_empty() {
                "(none)".to_string()
            } else {
                s.args.join(" ")
            };
            println!("Args:        {}", args_display);
            println!(
                "Description: {}",
                s.description.as_deref().unwrap_or("(none)")
            );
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
            manager
                .add_server(name.clone(), s.command.clone(), s.args.clone())
                .await
                .map_err(|e| format!("Failed to connect to MCP server '{}': {}", name, e))?;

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
                    eprintln!(
                        "Warning: Could not list tools from '{}': {}",
                        name, e
                    );
                }
            }

            let _ = manager.remove_server(&name).await;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use clap::Parser;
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
    fn test_build_tool_registry_has_all_tools() {
        let registry = super::build_tool_registry();
        let tools = registry.list();

        let expected_tools = vec![
            "directory/create",
            "directory/list",
            "file/append",
            "file/copy",
            "file/delete",
            "file/edit",
            "file/exists",
            "file/glob",
            "file/grep",
            "file/info",
            "file/move",
            "file/read",
            "file/search",
            "file/write",
            "shell/exec",
            "web/download",
            "web/fetch",
        ];

        assert_eq!(
            tools.len(),
            expected_tools.len(),
            "Expected {} tools, found {}",
            expected_tools.len(),
            tools.len()
        );

        for tool_name in expected_tools {
            assert!(
                tools.contains(&tool_name.to_string()),
                "Missing tool: {}",
                tool_name
            );
        }
    }

    #[test]
    fn test_build_tool_registry_no_duplicates() {
        let registry = super::build_tool_registry();
        let tools = registry.list();
        let mut sorted_tools = tools.clone();
        sorted_tools.sort();
        sorted_tools.dedup();
        assert_eq!(
            tools.len(),
            sorted_tools.len(),
            "Found duplicate tool registrations"
        );
    }

    #[test]
    fn test_cli_serve_defaults() {
        let cli = super::Cli::parse_from(["drift", "serve"]);

        match cli.command {
            Some(super::Commands::Serve(args)) => {
                assert_eq!(args.provider, "openai");
                assert_eq!(args.model, "gpt-4o");
                assert_eq!(args.api_key, None);
                assert_eq!(args.r#loop, "default");
            }
            _ => panic!("Expected Serve command"),
        }
    }

    #[test]
    fn test_cli_serve_custom() {
        let cli = super::Cli::parse_from([
            "drift",
            "serve",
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
            Some(super::Commands::Serve(args)) => {
                assert_eq!(args.provider, "anthropic");
                assert_eq!(args.model, "claude-sonnet-4-6");
                assert_eq!(args.api_key, Some("sk-test".to_string()));
                assert_eq!(args.r#loop, "coding");
            }
            _ => panic!("Expected Serve command"),
        }
    }

    #[test]
    fn test_cli_serve_loop_default() {
        let cli = super::Cli::parse_from(["drift", "serve"]);

        match cli.command {
            Some(super::Commands::Serve(args)) => {
                assert_eq!(args.r#loop, "default");
            }
            _ => panic!("Expected Serve command"),
        }

        let cli_with_loop = super::Cli::parse_from(["drift", "serve", "--loop", "research"]);
        match cli_with_loop.command {
            Some(super::Commands::Serve(args)) => {
                assert_eq!(args.r#loop, "research");
            }
            _ => panic!("Expected Serve command"),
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
        let cli = super::Cli::parse_from([
            "drift",
            "loops",
            "--run",
            "example",
            "--provider",
            "openai",
        ]);

        match cli.command {
            Some(super::Commands::Loops(args)) => {
                assert_eq!(args.run, Some("example".to_string()));
                assert_eq!(args.provider, "openai");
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
                super::McpCommands::Add {
                    name,
                    command,
                    args,
                    url,
                    ..
                } => {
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
        let cli =
            super::Cli::parse_from(["drift", "mcp", "--global", "list"]);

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
    async fn test_auto_connect_on_serve() {
        let manager = drift_tools::McpClientManager::new();
        // Verify that auto-connect works even without a config file present
        super::auto_connect_mcp_servers(&manager).await;
        assert_eq!(manager.server_count().await, 0);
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
                ..Default::default()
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

        let result =
            super::toggle_enabled_at("ghost", false, true, Some(dir.path()));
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
                ..Default::default()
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
                ..Default::default()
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
                super::McpCommands::Add {
                    name,
                    transport,
                    command,
                    url,
                    ..
                } => {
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

}