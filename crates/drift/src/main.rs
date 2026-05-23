//! Drift - Composable AI Agent Framework
//!
//! A composable AI agent built in pure Rust. It runs as an ACP (Agent Client Protocol)
//! agent, communicating over stdio using the official Rust ACP SDK.

pub mod acp_server;

use acp_server::AcpServer;
use clap::{Parser, Subcommand};
use drift_core::SessionManager;
use drift_provider::DriftProviderConfig;
use drift_tools::{FileReadTool, FileWriteTool, ShellExecTool, ToolRegistry, WebFetchTool};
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

    let mut tool_registry = ToolRegistry::new();
    tool_registry.register("file/read", FileReadTool);
    tool_registry.register("file/write", FileWriteTool);
    tool_registry.register("shell/exec", ShellExecTool);
    tool_registry.register("web/fetch", WebFetchTool);

    let project_name = derive_project_name();
    let session_manager = SessionManager::with_persistence(
        dirs::home_dir().ok_or("HOME directory not found")?.join(".drift"),
        project_name,
    );

    let server = AcpServer::new(config, tool_registry, session_manager)
        .map_err(|e| format!("Failed to create ACP server: {}", e))?;

    tracing::info!("ACP server created, starting stdio transport...");

    server
        .run()
        .await
        .map_err(|e| format!("Server error: {}", e))?;

    Ok(())
}

async fn run_loops(args: LoopsArgs) -> Result<(), Box<dyn Error>> {
    if args.list {
        println!("Available loops:");
        println!("  - default: Basic agent loop with configurable goal");
        println!("  - research: Research-focused loop with web browsing");
        println!("  - coding: Code generation and analysis loop");
        return Ok(());
    }

    if let Some(loop_name) = args.run {
        tracing::info!("Running loop: {}", loop_name);

        let goal = args.goal.unwrap_or_else(|| {
            "Complete the assigned task to the best of your ability.".to_string()
        });

        tracing::info!("Goal: {}", goal);
        tracing::info!("Max iterations: {}", args.max_iterations);

        let mut config = DriftProviderConfig::new(args.provider, args.model);

        if let Some(api_key) = args.api_key {
            config = config.with_api_key(api_key);
        }

        let mut tool_registry = ToolRegistry::new();
        tool_registry.register("file/read", FileReadTool);
        tool_registry.register("file/write", FileWriteTool);
        tool_registry.register("shell/exec", ShellExecTool);
        tool_registry.register("web/fetch", WebFetchTool);
        let project_name = derive_project_name();
        let session_manager = SessionManager::with_persistence(
            dirs::home_dir().ok_or("HOME directory not found")?.join(".drift"),
            project_name,
        );

        let server = AcpServer::new(config, tool_registry, session_manager)
            .map_err(|e| format!("Failed to create ACP server: {}", e))?;

        let result = acp_server::AcpServer::run_agent_loop(
            server.state().clone(),
            &loop_name,
            &goal,
            args.max_iterations,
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
    println!("  --goal <TEXT>         Goal for the loop");
    println!("  --max-iterations <N>  Maximum number of iterations");
    println!("  --provider <TYPE>     Provider type");
    println!("  --model <NAME>        Model name");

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
}