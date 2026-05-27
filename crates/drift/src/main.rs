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
    FileReadTool, FileSearchTool, FileWriteTool, McpClientManager, McpServersConfig, ShellExecTool, ToolRegistry, WebDownloadTool,
    WebFetchTool,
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
    #[command(subcommand)]
    command: McpCommands,
}

#[derive(Subcommand, Debug)]
enum McpCommands {
    /// Add an MCP server configuration
    Add {
        /// Name of the MCP server
        name: String,

        /// Command to execute the MCP server
        #[arg(long)]
        command: String,

        /// Arguments for the MCP server command
        #[arg(long, num_args = 0..)]
        args: Vec<String>,
    },

    /// Remove an MCP server configuration
    Remove {
        /// Name of the MCP server to remove
        name: String,
    },

    /// List all configured MCP servers
    List,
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

async fn run_mcp(args: McpArgs) -> Result<(), Box<dyn Error>> {
    match args.command {
        McpCommands::Add { name, command, args } => {
            let mut config = McpServersConfig::load()?;
            if config.servers.iter().any(|s| s.name == name) {
                eprintln!("Error: Server '{}' already exists", name);
                std::process::exit(1);
            }
            config.servers.push(drift_tools::McpServerConfig {
                name: name.clone(),
                command,
                args,
            });
            config.save()?;
            println!("Added MCP server '{}'", name);
        }
        McpCommands::Remove { name } => {
            let mut config = McpServersConfig::load()?;
            let initial_len = config.servers.len();
            config.servers.retain(|s| s.name != name);
            if config.servers.len() == initial_len {
                eprintln!("Error: Server '{}' not found", name);
                std::process::exit(1);
            }
            config.save()?;
            println!("Removed MCP server '{}'", name);
        }
        McpCommands::List => {
            let config = McpServersConfig::load()?;
            if config.servers.is_empty() {
                println!("No MCP servers configured.");
                return Ok(());
            }
            println!("Configured MCP servers:");
            for server in &config.servers {
                let args_str = if server.args.is_empty() {
                    String::new()
                } else {
                    format!(" {}", server.args.join(" "))
                };
                println!("  - {}: {}{}", server.name, server.command, args_str);
            }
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
                super::McpCommands::Add { name, command, args } => {
                    assert_eq!(name, "my-server");
                    assert_eq!(command, "node");
                    assert_eq!(args, vec!["app.js".to_string()]);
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

}