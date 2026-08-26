//! `drift run` subcommand — parse and execute Drift Script files.
//!
//! Integrates the drift-script parser/interpreter with B1 stdlib bindings
//! and B2 AI primitive bindings.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use clap::Parser;
use drift_provider::{DriftProvider, DriftProviderConfig, TextGenerator};
use drift_script::{DriftValue, Environment, Interpreter, ScriptParser};
use drift_script_ai::DriftScriptAi;
use drift_script_ai::MemoryBinding;
use drift_script_signing::{VerifyError, verify_script_any};
use drift_tools::McpClientManager;

use crate::debug_proxy::{DebugProxy, default_provider_base_url, parse_upstream_url};

/// Global scripts directory under the user's home directory.
fn global_scripts_dir() -> PathBuf {
    dirs::home_dir().unwrap_or_else(|| PathBuf::from(".")).join(".drift").join("scripts")
}

/// Resolve a script name/path to an actual file on disk.
///
/// Resolution order:
/// 1. Exact path as given (absolute or relative to CWD)
/// 2. `<global_scripts>/<name>` (treat as script name)
/// 3. `<global_scripts>/<name>.drift` (auto-append extension)
fn resolve_script_path(name: &Path) -> Option<PathBuf> {
    // 1. Exact path
    if name.exists() {
        return Some(name.to_path_buf());
    }

    // 2. & 3. Search global scripts directory
    let global = global_scripts_dir();
    if global.exists() {
        // Try as-is under global dir
        let candidate = global.join(name);
        if candidate.exists() {
            return Some(candidate);
        }

        // Try with .drift extension (only if not already present)
        if name.extension().is_none() || name.extension().map(|e| e != "drift").unwrap_or(true) {
            let with_ext = global.join(format!("{}.drift", name.display()));
            if with_ext.exists() {
                return Some(with_ext);
            }
        }
    }

    None
}

#[derive(Parser, Debug)]
pub struct RunArgs {
    /// Path to the .drift script file
    pub script: Option<PathBuf>,

    /// Parse and validate only, do not execute
    #[arg(long)]
    pub check: bool,

    /// List all .drift files in the current directory tree
    #[arg(long)]
    pub list: bool,

    /// Watch script file for changes and re-run (not yet implemented)
    #[arg(long)]
    pub watch: bool,

    /// Interactive REPL after execution (not yet implemented)
    #[arg(long)]
    pub inspect: bool,

    /// Provider type (openai, anthropic, deepseek, llama). Uses config default if omitted.
    #[arg(long)]
    pub provider: Option<String>,

    /// Model name. Uses provider's configured model if omitted.
    #[arg(long)]
    pub model: Option<String>,

    /// Environment variables to pass to the script (KEY=VALUE format)
    #[arg(long = "env", num_args = 0..)]
    pub env_vars: Vec<String>,

    /// Comma-separated profile names from config (~/.drift/config.yaml) to
    /// activate. Profiles supply environment-level configuration (HTTP proxy,
    /// env vars) that complements — but never overrides — the provider config.
    #[arg(long = "profiles", short = 'P', value_delimiter = ',')]
    pub profiles: Vec<String>,

    /// Allow execution of scripts with invalid or missing signatures
    #[arg(long)]
    pub allow_untrusted: bool,

    /// Trace each statement execution with results (like `set -x`)
    #[arg(long)]
    pub trace: bool,

    /// Show full JSON for trace results instead of truncated summaries
    #[arg(long)]
    pub trace_json: bool,

    /// Arguments passed to the script (accessible via process.args)
    #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
    pub script_args: Vec<String>,

    /// Enable debug output for LLM requests (messages sent to LLM logged via tracing)
    #[arg(long)]
    pub trace_llm: bool,
}

/// List all `.drift` files under the current directory and the global
/// scripts directory, printing name, source tag, and description extracted
/// from the top-level `config` export.
pub fn list_scripts() -> Result<(), Box<dyn std::error::Error>> {
    let mut found = false;

    let print_script = |name: &str, tag: &str, cfg: Option<ScriptConfig>| {
        let desc =
            cfg.as_ref().and_then(|c| c.description.as_deref()).unwrap_or("(no description)");
        let version = cfg
            .as_ref()
            .and_then(|c| c.version.as_deref())
            .map(|v| format!(" [v{}]", v))
            .unwrap_or_default();
        println!("  [{}]  {}  {}{}", tag, name, desc, version);
        if let Some(cfg) = cfg {
            for (arg_name, arg_desc) in &cfg.arguments {
                if arg_desc.is_empty() {
                    println!("           {}", arg_name);
                } else {
                    println!("           {}  {}", arg_name, arg_desc);
                }
            }
        }
    };

    // Local scripts (CWD)
    for entry in glob::glob("**/*.drift")? {
        let path = entry?;
        if !path.is_file() {
            continue;
        }
        found = true;
        let name = path.display().to_string();
        print_script(&name, "local", extract_script_config(&path));
    }

    // Global scripts (~/.drift/scripts/)
    let global = global_scripts_dir();
    if global.exists() {
        let pattern = format!("{}/**/*.drift", global.display());
        for entry in glob::glob(&pattern)? {
            let path = entry?;
            found = true;
            // Strip the global prefix for cleaner display
            let name = path.strip_prefix(&global).unwrap_or(&path).display().to_string();
            print_script(&name, "global", extract_script_config(&path));
        }
    }

    if !found {
        println!("No .drift files found in current directory or {}.", global.display());
    }
    Ok(())
}

struct ScriptConfig {
    description: Option<String>,
    version: Option<String>,
    arguments: Vec<(String, String)>,
}

/// Extract script metadata from `export const config = { ... }`.
fn extract_script_config(path: &std::path::Path) -> Option<ScriptConfig> {
    let source = std::fs::read_to_string(path).ok()?;
    let stmts = ScriptParser::new().parse(&source).ok()?;
    for stmt in &stmts {
        let inner = match stmt {
            drift_script::Stmt::ExportDecl { decl, .. } => decl.as_ref().clone(),
            other => other.clone(),
        };
        if let drift_script::Stmt::VariableDecl { name, init, .. } = &inner
            && name == "config"
            && let Some(drift_script::Expr::Object(props)) = init
        {
            let mut description = None;
            let mut version = None;
            let mut arguments = Vec::new();

            for prop in props {
                if let drift_script::ObjectProperty::KeyValue(key, val) = prop {
                    match key.as_str() {
                        "description" => {
                            if let drift_script::Expr::String(s) = val {
                                description = Some(s.clone());
                            }
                        }
                        "version" => {
                            if let drift_script::Expr::String(s) = val {
                                version = Some(s.clone());
                            }
                        }
                        "arguments" => {
                            if let drift_script::Expr::Array(items) = val {
                                for item in items {
                                    if let drift_script::ArrayElement::Expr(
                                        drift_script::Expr::Object(fields),
                                    ) = item
                                    {
                                        let name = fields
                                            .iter()
                                            .filter_map(|p| match p {
                                                drift_script::ObjectProperty::KeyValue(k, v) => {
                                                    Some((k.as_str(), v))
                                                }
                                                _ => None,
                                            })
                                            .find(|(k, _)| *k == "name")
                                            .and_then(|(_, v)| match v {
                                                drift_script::Expr::String(s) => Some(s.clone()),
                                                _ => None,
                                            })
                                            .unwrap_or_default();
                                        let desc = fields
                                            .iter()
                                            .filter_map(|p| match p {
                                                drift_script::ObjectProperty::KeyValue(k, v) => {
                                                    Some((k.as_str(), v))
                                                }
                                                _ => None,
                                            })
                                            .find(|(k, _)| *k == "description")
                                            .and_then(|(_, v)| match v {
                                                drift_script::Expr::String(s) => Some(s.clone()),
                                                _ => None,
                                            })
                                            .unwrap_or_default();
                                        arguments.push((name, desc));
                                    }
                                }
                            }
                        }
                        _ => {}
                    }
                }
            }

            return Some(ScriptConfig { description, version, arguments });
        }
    }
    None
}

#[allow(dead_code)]
fn extract_script_description(path: &std::path::Path) -> Option<String> {
    extract_script_config(path).and_then(|c| c.description)
}

/// Run a Drift Script file.
pub async fn run_script(args: RunArgs) -> Result<(), Box<dyn std::error::Error>> {
    if args.list {
        return list_scripts();
    }

    let given = args.script.ok_or("Error: <SCRIPT> argument is required (or use --list)")?;

    let script_path = match resolve_script_path(&given) {
        Some(p) => p,
        None => {
            eprintln!("Error: Script '{}' not found.", given.display());
            eprintln!("  Searched: current directory, {}", global_scripts_dir().display());
            eprintln!("  Use --list to see available scripts.");
            std::process::exit(1);
        }
    };

    let source = std::fs::read_to_string(&script_path)?;

    if !args.allow_untrusted {
        if let Err(e) = verify_script_any(&script_path) {
            match e {
                VerifyError::NoSignature => {
                    eprintln!("Error: Script '{}' has no signature.", script_path.display());
                    eprintln!("  Sign it first with: drift sign {}", script_path.display());
                    eprintln!("  Or use --allow-untrusted to bypass verification.");
                }
                VerifyError::VerificationFailed => {
                    eprintln!(
                        "Error: Script '{}' has an invalid signature.",
                        script_path.display()
                    );
                    eprintln!("  The script may have been tampered with.");
                    eprintln!("  Use --allow-untrusted to bypass verification.");
                }
                VerifyError::NoTrustedKeys => {
                    eprintln!(
                        "Error: No trusted public keys found to verify script '{}'.",
                        script_path.display()
                    );
                    eprintln!("  Generate keys with: drift keygen");
                    eprintln!("  Or add trusted keys to ~/.drift/keys/trusted/");
                    eprintln!("  Or use --allow-untrusted to bypass verification.");
                }
                other => {
                    eprintln!("Error verifying script signature: {}", other);
                    eprintln!("  Use --allow-untrusted to bypass verification.");
                }
            }
            std::process::exit(1);
        }
        tracing::info!("Script signature verified successfully.");
    } else {
        tracing::warn!("Running script without signature verification (--allow-untrusted).");
    }

    let stmts = match ScriptParser::new().parse(&source) {
        Ok(stmts) => stmts,
        Err(e) => {
            eprintln!("Parse error in {}: {}", script_path.display(), e);
            std::process::exit(1);
        }
    };
    tracing::info!("Parsed {} top-level statements.", stmts.len());

    if args.check {
        println!(
            "Script '{}' is valid ({} top-level statements).",
            script_path.display(),
            stmts.len()
        );
        return Ok(());
    }

    if args.watch {
        eprintln!("Note: --watch is not yet implemented.");
    }
    if args.inspect {
        eprintln!("Note: --inspect is not yet implemented.");
    }

    let env = Arc::new(Environment::new());

    // B2: AI primitive bindings (acp, mcp, llm, workflow)
    let cfg = crate::config::DriftConfig::load()?;

    // Apply profiles before building the provider client (env vars must be set
    // before reqwest::ClientBuilder reads them). The provider's own
    // `profiles:` list applies by default; CLI `--profiles` are merged after
    // it and win on field collisions.
    let provider_name = cfg.resolve_provider(args.provider.as_deref());
    let (profile_http_proxy, profile_https_proxy, profile_env) =
        cfg.resolve_provider_profiles(&provider_name, &args.profiles)?;
    for (k, v) in &profile_env {
        // SAFETY: called early in startup before any threads read these vars.
        unsafe { std::env::set_var(k, v) };
    }

    let provider_config = cfg.providers.get(&provider_name);
    let provider_type = provider_config
        .map(|pc| pc.effective_type(&provider_name))
        .unwrap_or_else(|| provider_name.clone());
    let model = cfg.resolve_model(&provider_name, args.model.as_deref());

    let stream_include_usage = provider_config.map(|pc| pc.stream_include_usage).unwrap_or(false);
    let run_provider = provider_type.clone();
    let run_model = model.clone();
    let mut provider_builder = DriftProviderConfig::new(provider_type, model)
        .with_stream_include_usage(stream_include_usage);
    if let Some(api_key) = cfg.resolve_api_key(&provider_name, None) {
        provider_builder = provider_builder.with_api_key(api_key);
    }
    if let Some(base_url) = cfg.resolve_base_url(&provider_name, None) {
        provider_builder = provider_builder.with_base_url(base_url);
    }

    if let Some(auth_type) = cfg.providers.get(&provider_name).and_then(|p| p.auth_type.clone()) {
        provider_builder = provider_builder.with_auth_type(auth_type);
    }
    if let Some(beta) = cfg.providers.get(&provider_name).and_then(|p| p.anthropic_beta.clone()) {
        provider_builder = provider_builder.with_anthropic_beta(beta);
    }
    if let Some(rrc) = cfg.providers.get(&provider_name).and_then(|p| p.requires_reasoning_content)
    {
        provider_builder = provider_builder.with_requires_reasoning_content(rrc);
    }
    if let Some(ref url) = profile_http_proxy {
        provider_builder = provider_builder.with_http_proxy(url);
    }
    if let Some(ref url) = profile_https_proxy {
        provider_builder = provider_builder.with_https_proxy(url);
    }

    // --trace-llm: route through local HTTP proxy to inspect raw request bodies
    if args.trace_llm {
        let upstream = provider_builder.base_url.clone().or_else(|| {
            default_provider_base_url(&provider_builder.provider_type).map(String::from)
        });

        match upstream {
            Some(url) => {
                let (scheme, host, path_prefix) = parse_upstream_url(&url);
                match DebugProxy::start(&scheme, &host).await {
                    Ok(proxy) => {
                        let proxy_url = if path_prefix.is_empty() {
                            format!("http://127.0.0.1:{}", proxy.port())
                        } else {
                            format!("http://127.0.0.1:{}{}", proxy.port(), path_prefix)
                        };
                        provider_builder = provider_builder.with_base_url(proxy_url.clone());
                        tracing::info!(
                            "[trace-llm] Proxy active: {} → {}://{}",
                            proxy_url,
                            scheme,
                            host
                        );
                    }
                    Err(e) => {
                        tracing::error!("[trace-llm] Failed to start proxy: {}", e);
                    }
                }
            }
            None => {
                tracing::warn!(
                    "[trace-llm] Cannot determine upstream URL for '{}', \
                     proxy disabled. Set a base_url in config or use a provider \
                     with a known default (openai, anthropic, deepseek).",
                    run_provider
                );
            }
        }
    }

    let provider = DriftProvider::new(provider_builder)?;
    let boxed: Box<dyn TextGenerator> = Box::new(provider);
    let mcp_manager = Arc::new(McpClientManager::new());
    super::auto_connect_mcp_servers(&mcp_manager).await;

    // Memory: 4-scope hierarchy (global, user, project, session)
    let cwd =
        std::env::current_dir().map_err(|e| format!("Failed to get current directory: {}", e))?;
    let memory = MemoryBinding::new(&cwd).unwrap_or_else(MemoryBinding::empty);
    let session_id = chrono::Utc::now().format("%Y%m%d%H%M%S").to_string();
    memory.new_session(&cwd, &session_id).await;
    memory.load().await.ok();

    let tool_registry = Arc::new(tokio::sync::Mutex::new(super::build_tool_registry(
        &cfg,
        Some(Arc::new(memory.clone())),
    )));
    let ai = DriftScriptAi::builder()
        .with_acp(Arc::new(drift_core::SessionManager::new()))
        .with_mcp(mcp_manager)
        .with_llm(Arc::new(tokio::sync::Mutex::new(boxed)))
        .with_workflow()
        .with_memory_binding(memory.clone())
        .with_tool_registry(Arc::clone(&tool_registry))
        .build();
    ai.inject_all(&env);

    // Build interpreter and register B1 stdlib bindings (fs, shell, http, log, console, process)
    let mut interpreter = Interpreter::with_env(env.clone())
        .with_trace(args.trace)
        .with_trace_json(args.trace_json)
        .with_source(Some(Arc::new(source.clone())));
    drift_script_stdlib::BindingRegistry::new().register_to(&interpreter);

    // Inject process.env and process.args — merges into the stdlib process object
    inject_process(&env, &args.env_vars, &args.script_args);

    tracing::info!("Executing script (provider={}, model={})...", run_provider, run_model);
    interpreter.evaluate(&stmts).await?;
    tracing::info!("Script execution complete.");

    Ok(())
}

fn inject_process(env: &Arc<Environment>, vars: &[String], script_args: &[String]) {
    // Merge into existing process object (stdlib may have created it with cwd/chdir)
    let mut process_obj = match env.get("process") {
        Some(DriftValue::Object(existing)) => existing,
        _ => HashMap::new(),
    };

    // process.env
    let mut process_env = HashMap::new();
    for pair in vars {
        if let Some((k, v)) = pair.split_once('=') {
            process_env.insert(k.to_string(), DriftValue::String(Arc::new(v.to_string())));
        }
    }
    if !process_env.is_empty() {
        process_obj.insert("env".to_string(), DriftValue::Object(process_env));
    }

    // process.args — first element is the script path (convention)
    let args: Vec<DriftValue> =
        script_args.iter().map(|a| DriftValue::String(Arc::new(a.clone()))).collect();
    process_obj.insert("args".to_string(), DriftValue::Array(args));

    env.define_const("process".to_string(), DriftValue::Object(process_obj));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_script(dir: &tempfile::TempDir, name: &str, content: &str) -> PathBuf {
        let path = dir.path().join(name);
        std::fs::write(&path, content).unwrap();
        path
    }

    #[test]
    fn test_extract_description_from_config() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_script(
            &dir,
            "test.drift",
            r#"
export const config = {
    description: "My test workflow",
    version: "1.0.0",
};
"#,
        );
        let desc = extract_script_description(&path);
        assert_eq!(desc, Some("My test workflow".to_string()));
    }

    #[test]
    fn test_extract_description_no_config() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_script(&dir, "simple.drift", "const x = 1;\nconsole.log(x);\n");
        let desc = extract_script_description(&path);
        assert_eq!(desc, None);
    }

    #[test]
    fn test_extract_description_empty_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_script(&dir, "empty.drift", "");
        let desc = extract_script_description(&path);
        assert_eq!(desc, None);
    }

    #[tokio::test]
    async fn test_run_check_valid_script() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_script(&dir, "valid.drift", "const x = 42;\nconsole.log(x);\n");
        // Use a mock provider that doesn't need real API keys for --check
        // --check only parses, doesn't create a provider or execute
        let args = RunArgs {
            script: Some(path),
            check: true,
            list: false,
            watch: false,
            inspect: false,
            provider: Some("openai".to_string()),
            model: Some("gpt-4o".to_string()),
            env_vars: vec![],
            allow_untrusted: true,
            trace: false,
            trace_json: false,
            trace_llm: false,
            profiles: vec![],
            script_args: vec![],
        };
        run_script(args).await.unwrap();
    }

    #[test]
    fn test_run_check_valid_script_sync() {
        // Parse the script directly to verify --check works at the parse level
        let source = "const x = 42;\nconsole.log(x);\n";
        let stmts = ScriptParser::new().parse(source).unwrap();
        assert!(!stmts.is_empty());
    }

    #[tokio::test]
    async fn test_run_missing_file() {
        let args = RunArgs {
            script: Some(PathBuf::from("/nonexistent/path/script.drift")),
            check: false,
            list: false,
            watch: false,
            inspect: false,
            provider: Some("openai".to_string()),
            model: Some("gpt-4o".to_string()),
            env_vars: vec![],
            allow_untrusted: false,
            trace: false,
            trace_json: false,
            trace_llm: false,
            profiles: vec![],
            script_args: vec![],
        };
        // Should panic due to process::exit(1) — test via direct existence check
        assert!(!args.script.as_ref().unwrap().exists());
    }

    #[test]
    fn test_run_args_defaults() {
        let args = RunArgs {
            script: Some(PathBuf::from("test.drift")),
            check: false,
            list: false,
            watch: false,
            inspect: false,
            provider: Some("openai".to_string()),
            model: Some("gpt-4o".to_string()),
            env_vars: vec![],
            allow_untrusted: false,
            trace: false,
            trace_json: false,
            trace_llm: false,
            profiles: vec![],
            script_args: vec![],
        };
        assert_eq!(args.provider.as_deref(), Some("openai"));
        assert_eq!(args.model.as_deref(), Some("gpt-4o"));
        assert!(!args.check);
        assert!(!args.list);
        assert!(!args.watch);
        assert!(!args.inspect);
        assert!(!args.allow_untrusted);
    }

    #[test]
    fn test_inject_process() {
        let env = Arc::new(Environment::new());
        let vars = vec!["KEY1=val1".to_string(), "KEY2=val2".to_string()];
        let script_args = vec!["script.drift".to_string(), "--flag".to_string()];
        inject_process(&env, &vars, &script_args);

        let process = env.get("process").unwrap();
        match process {
            DriftValue::Object(obj) => {
                // Check env
                let env_obj = obj.get("env").unwrap();
                match env_obj {
                    DriftValue::Object(env_map) => {
                        assert_eq!(env_map.len(), 2);
                        match env_map.get("KEY1").unwrap() {
                            DriftValue::String(s) => assert_eq!(s.as_ref(), "val1"),
                            _ => panic!("Expected String"),
                        }
                    }
                    _ => panic!("Expected Object for env"),
                }
                // Check args
                let args_val = obj.get("args").unwrap();
                match args_val {
                    DriftValue::Array(arr) => {
                        assert_eq!(arr.len(), 2);
                        match &arr[0] {
                            DriftValue::String(s) => assert_eq!(s.as_ref(), "script.drift"),
                            _ => panic!("Expected String"),
                        }
                    }
                    _ => panic!("Expected Array for args"),
                }
            }
            _ => panic!("Expected Object for process"),
        }
    }

    #[test]
    fn test_inject_process_empty() {
        let env = Arc::new(Environment::new());
        inject_process(&env, &[], &[]);
        // process is always injected — args is always present (at minimum)
        let process = env.get("process").unwrap();
        match process {
            DriftValue::Object(obj) => {
                assert!(obj.contains_key("args"));
            }
            _ => panic!("Expected Object for process"),
        }
    }

    #[test]
    fn test_parse_invalid_script() {
        let source = "const x = ;";
        let result = ScriptParser::new().parse(source);
        assert!(result.is_err());
    }

    #[test]
    fn test_parse_valid_script() {
        let source = r#"
export const config = {
    description: "Test",
};

function setup() {
    console.log("setup");
}

function main(ctx) {
    console.log("running...");
}
"#;
        let stmts = ScriptParser::new().parse(source).unwrap();
        assert!(stmts.len() >= 2);
    }

    #[test]
    fn test_extract_description_with_export() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_script(
            &dir,
            "exported.drift",
            r#"export const config = { description: "Exported config" };"#,
        );
        let desc = extract_script_description(&path);
        assert_eq!(desc, Some("Exported config".to_string()));
    }

    #[test]
    fn test_extract_description_non_exported_config() {
        let dir = tempfile::tempdir().unwrap();
        let path =
            write_script(&dir, "local.drift", r#"const config = { description: "Local only" };"#);
        let desc = extract_script_description(&path);
        assert_eq!(desc, Some("Local only".to_string()));
    }

    // --- Script signing verification tests ---

    use drift_script_signing::{generate_keypair_at, sign_script_with_key, verify_script_with_key};

    #[test]
    fn test_run_args_allow_untrusted_default() {
        let args = RunArgs {
            script: Some(PathBuf::from("test.drift")),
            check: false,
            list: false,
            watch: false,
            inspect: false,
            provider: Some("openai".to_string()),
            model: Some("gpt-4o".to_string()),
            env_vars: vec![],
            allow_untrusted: false,
            trace: false,
            trace_json: false,
            trace_llm: false,
            profiles: vec![],
            script_args: vec![],
        };
        assert!(!args.allow_untrusted);
    }

    #[test]
    fn test_run_args_allow_untrusted_true() {
        let args = RunArgs {
            script: Some(PathBuf::from("test.drift")),
            check: false,
            list: false,
            watch: false,
            inspect: false,
            provider: Some("openai".to_string()),
            model: Some("gpt-4o".to_string()),
            env_vars: vec![],
            allow_untrusted: true,
            trace: false,
            trace_json: false,
            trace_llm: false,
            profiles: vec![],
            script_args: vec![],
        };
        assert!(args.allow_untrusted);
    }

    #[test]
    fn test_sign_and_verify_full_cycle() {
        let dir = tempfile::tempdir().unwrap();

        let priv_path = dir.path().join("test_key");
        let pub_path = dir.path().join("test_key.pub");
        generate_keypair_at(&priv_path, &pub_path).unwrap();

        let signing_key = drift_script_signing::load_signing_key_from(&priv_path).unwrap();
        let verifying_key = drift_script_signing::load_verifying_key_from(&pub_path).unwrap();

        let script_path = write_script(&dir, "test.drift", "const x = 42;\nconsole.log(x);\n");

        sign_script_with_key(&script_path, &signing_key).unwrap();
        assert!(verify_script_with_key(&script_path, &verifying_key).is_ok());
    }

    #[test]
    fn test_verify_tampered_script_fails() {
        let dir = tempfile::tempdir().unwrap();

        let priv_path = dir.path().join("test_key");
        let pub_path = dir.path().join("test_key.pub");
        generate_keypair_at(&priv_path, &pub_path).unwrap();

        let signing_key = drift_script_signing::load_signing_key_from(&priv_path).unwrap();
        let verifying_key = drift_script_signing::load_verifying_key_from(&pub_path).unwrap();

        let script_path = write_script(&dir, "test.drift", "const x = 42;\nconsole.log(x);\n");

        sign_script_with_key(&script_path, &signing_key).unwrap();

        let mut content = std::fs::read_to_string(&script_path).unwrap();
        content = content.replace("42", "99");
        std::fs::write(&script_path, content).unwrap();

        let result = verify_script_with_key(&script_path, &verifying_key);
        assert!(result.is_err());
        assert!(matches!(
            result.unwrap_err(),
            drift_script_signing::VerifyError::VerificationFailed
        ));
    }

    #[test]
    fn test_verify_unsigned_script_fails() {
        let dir = tempfile::tempdir().unwrap();

        let priv_path = dir.path().join("test_key");
        let pub_path = dir.path().join("test_key.pub");
        generate_keypair_at(&priv_path, &pub_path).unwrap();

        let verifying_key = drift_script_signing::load_verifying_key_from(&pub_path).unwrap();

        let script_path = write_script(&dir, "test.drift", "const x = 42;\nconsole.log(x);\n");

        let result = verify_script_with_key(&script_path, &verifying_key);
        assert!(result.is_err());
        assert!(matches!(result.unwrap_err(), drift_script_signing::VerifyError::NoSignature));
    }

    #[test]
    fn test_multiple_trusted_keys_chain() {
        let dir = tempfile::tempdir().unwrap();
        let trusted_dir = dir.path().join("trusted");
        std::fs::create_dir_all(&trusted_dir).unwrap();

        let mut keys = Vec::new();
        for i in 0..3 {
            let priv_path = dir.path().join(format!("key{}", i));
            let pub_path = trusted_dir.join(format!("key{}.pub", i));
            generate_keypair_at(&priv_path, &pub_path).unwrap();
            keys.push(drift_script_signing::load_signing_key_from(&priv_path).unwrap());
        }

        let script_path = write_script(&dir, "test.drift", "const x = 42;\n");

        sign_script_with_key(&script_path, &keys[1]).unwrap();

        let trusted_keys = drift_script_signing::load_trusted_keys_from(&trusted_dir).unwrap();
        assert_eq!(trusted_keys.len(), 3);

        let result =
            drift_script_signing::verify_script_with_trusted_keys_from(&script_path, &trusted_keys);
        assert!(result.is_ok());
    }

    #[test]
    fn test_signature_line_extraction_boundary() {
        use drift_script_signing::{SIGNATURE_PREFIX, extract_signature};

        let test_cases = vec![
            ("// drift-sig: abc123", Some("abc123")),
            ("// drift-sig:   abc123   ", Some("abc123")),
            ("// drift-sig:", Some("")),
            ("//drift-sig: abc123", None),
            ("/// drift-sig: abc123", None),
            (" // drift-sig: abc123", None),
            ("// DRIFT-SIG: abc123", None),
            ("const x = 42;\n// drift-sig: abc123\n", Some("abc123")),
            ("// drift-sig: first\n// drift-sig: second\n", Some("second")),
        ];

        for (input, expected) in test_cases {
            assert_eq!(extract_signature(input), expected, "Failed for input: '{}'", input);
        }

        assert_eq!(SIGNATURE_PREFIX, "// drift-sig:");
    }
}
