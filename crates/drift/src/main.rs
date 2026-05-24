//! Drift - Composable AI Agent Framework
//!
//! A composable AI agent built in pure Rust. It runs as an ACP (Agent Client Protocol)
//! agent, communicating over stdio using the official Rust ACP SDK.

pub mod acp_server;

use acp_server::AcpServer;
use clap::{Parser, Subcommand};
use drift_core::{LoopLoader, SessionManager};
use drift_provider::DriftProviderConfig;
use drift_tools::{
    DirectoryCreateTool, DirectoryListTool, FileAppendTool, FileCopyTool, FileDeleteTool,
    FileEditTool, FileExistsTool, FileGlobTool, FileGrepTool, FileInfoTool, FileMoveTool,
    FileReadTool, FileSearchTool, FileWriteTool, McpClientManager, ShellExecTool, ToolRegistry, WebDownloadTool,
    WebFetchTool,
};
use std::error::Error;
use tracing_subscriber;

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
}

#[derive(Parser, Debug)]
struct LoopsArgs {
    /// List available loops
    #[arg(long)]
    list: bool,

    /// Run a specific loop by name
    #[arg(long)]
    run: Option<String>,

    /// Provider type (openai, anthropic, deepseek, llama)
    #[arg(long, default_value = "openai")]
    provider: String,

    /// Model name to use
    #[arg(long, default_value = "gpt-4o")]
    model: String,

    /// API key (or use environment variable)
    #[arg(long)]
    api_key: Option<String>,

    /// Goal for the loop
    #[arg(long)]
    goal: Option<String>,

    /// Maximum iterations
    #[arg(long, default_value_t = 10)]
    max_iterations: u32,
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
        None => {
            tracing::info!("Starting Drift AI Agent in serve mode...");
            run_serve(ServeArgs {
                provider: "openai".to_string(),
                model: "gpt-4o".to_string(),
                api_key: None,
                base_url: None,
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

    let mut config = DriftProviderConfig::new(args.provider, args.model);

    if let Some(api_key) = args.api_key {
        config = config.with_api_key(api_key);
    }

    if let Some(base_url) = args.base_url {
        config = config.with_base_url(base_url);
    }

    let tool_registry = build_tool_registry();

    let project_name = derive_project_name();
    let session_manager = SessionManager::with_persistence(
        dirs::home_dir().ok_or("HOME directory not found")?.join(".drift"),
        project_name,
    );

    let mcp_client_manager = McpClientManager::new();
    let server = AcpServer::new(config, tool_registry, mcp_client_manager, session_manager)
        .map_err(|e| format!("Failed to create ACP server: {}", e))?;

    tracing::info!("ACP server created, starting stdio transport...");

    server
        .run()
        .await
        .map_err(|e| format!("Server error: {}", e))?;

    Ok(())
}

async fn run_loops(args: LoopsArgs) -> Result<(), Box<dyn Error>> {
    let loops_dir = std::env::current_dir()?.join("loops");
    let loop_loader = LoopLoader::new(&loops_dir);

    if args.list {
        let loops = loop_loader.load_all()?;

        if loops.is_empty() {
            println!("No loops found in: {}", loops_dir.display());
            return Ok(());
        }

        println!("Available loops:");
        let mut names: Vec<_> = loops.keys().collect();
        names.sort();

        for name in names {
            let def = loops.get(name).unwrap();
            println!("  - {}: {}", name, def.description);
        }
        return Ok(());
    }

    if let Some(loop_name) = args.run {
        tracing::info!("Running loop: {}", loop_name);

        let mut loop_def = loop_loader.load(&loop_name)?;

        if let Some(custom_goal) = args.goal {
            tracing::info!("Overriding goal with: {}", custom_goal);
            loop_def.goal = custom_goal;
        }

        if args.max_iterations != 10 {
            tracing::info!("Overriding max iterations to: {}", args.max_iterations);
            if let Some(term) = loop_def
                .termination
                .iter_mut()
                .find(|t| matches!(t, drift_core::TerminationConfig::MaxIterations { .. }))
            {
                *term = drift_core::TerminationConfig::MaxIterations {
                    max: args.max_iterations,
                };
            }
        }

        tracing::info!("Goal: {}", loop_def.goal);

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
        let server = AcpServer::new(config, tool_registry, mcp_client_manager, session_manager)
            .map_err(|e| format!("Failed to create ACP server: {}", e))?;

        let result = acp_server::AcpServer::run_agent_loop_with_definition(
            server.state().clone(),
            &loop_name,
            loop_def,
        )
        .await
        .map_err(|e| format!("Loop execution error: {}", e))?;

        println!("Loop result:\n{}", result);
        return Ok(());
    }

    println!("Usage: drift loops [OPTIONS]");
    println!();
    println!("Options:");
    println!("  --list                List available loops");
    println!("  --run <NAME>          Run a specific loop");
    println!("  --goal <TEXT>         Goal for the loop (overrides config)");
    println!("  --max-iterations <N>  Maximum number of iterations (overrides config)");
    println!("  --provider <TYPE>     Provider type");
    println!("  --model <NAME>        Model name");

    Ok(())
}

#[cfg(test)]
mod tests {
    use clap::Parser;
    use drift_core::LoopLoader;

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
        ]);

        match cli.command {
            Some(super::Commands::Serve(args)) => {
                assert_eq!(args.provider, "anthropic");
                assert_eq!(args.model, "claude-sonnet-4-6");
                assert_eq!(args.api_key, Some("sk-test".to_string()));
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
            "--max-iterations",
            "5",
        ]);

        match cli.command {
            Some(super::Commands::Loops(args)) => {
                assert_eq!(args.run, Some("example".to_string()));
                assert_eq!(args.max_iterations, 5);
                assert_eq!(args.provider, "openai");
            }
            _ => panic!("Expected Loops command"),
        }
    }

    #[test]
    fn test_run_loops_list_empty() {
        let temp_dir = std::env::temp_dir().join(format!("drift_test_empty_{}", std::process::id()));
        std::fs::create_dir_all(&temp_dir).expect("Failed to create temp directory");

        let loader = LoopLoader::new(&temp_dir);
        let result = loader.load_all();

        assert!(result.is_ok(), "load_all() should not panic");
        let loops = result.unwrap();
        assert!(loops.is_empty(), "Expected empty map for directory without yaml files");

        std::fs::remove_dir_all(&temp_dir).ok();
    }
}