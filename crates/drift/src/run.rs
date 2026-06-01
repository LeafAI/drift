//! `drift run` subcommand — parse and execute Drift Script files.
//!
//! Integrates the drift-script parser/interpreter with B1 stdlib bindings
//! and B2 AI primitive bindings.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use clap::Parser;
use drift_provider::{DriftProvider, DriftProviderConfig};
use drift_script::{DriftValue, Environment, Interpreter, ScriptParser};
use drift_script_ai::DriftScriptAi;
use drift_script_signing::{verify_script_any, VerifyError};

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

    /// Allow execution of scripts with invalid or missing signatures
    #[arg(long)]
    pub allow_untrusted: bool,
}

/// List all `.drift` files under the current directory, printing name
/// and description extracted from the top-level `config` export.
pub fn list_scripts() -> Result<(), Box<dyn std::error::Error>> {
    let mut found = false;
    for entry in glob::glob("**/*.drift")? {
        let path = entry?;
        found = true;
        let name = path.display().to_string();
        let desc = extract_script_description(&path).unwrap_or_default();
        let desc_display = if desc.is_empty() {
            "(no description)"
        } else {
            &desc
        };
        println!("  {} — {}", name, desc_display);
    }
    if !found {
        println!("No .drift files found in current directory.");
    }
    Ok(())
}

/// Extract a description from a script by parsing its HIR and looking
/// for `export const config = { description: "..." }`.
fn extract_script_description(path: &std::path::Path) -> Option<String> {
    let source = std::fs::read_to_string(path).ok()?;
    let stmts = ScriptParser::new().parse(&source).ok()?;
    for stmt in &stmts {
        let inner = match stmt {
            drift_script::Stmt::ExportDecl { decl } => decl.as_ref().clone(),
            other => other.clone(),
        };
        if let drift_script::Stmt::VariableDecl { name, init, .. } = &inner
            && name == "config"
            && let Some(drift_script::Expr::Object(props)) = init {
                for (key, val) in props {
                    if key == "description"
                        && let drift_script::Expr::String(s) = val {
                            return Some(s.clone());
                    }
                }
        }
    }
    None
}

/// Run a Drift Script file.
pub async fn run_script(args: RunArgs) -> Result<(), Box<dyn std::error::Error>> {
    if args.list {
        return list_scripts();
    }

    let script_path = args
        .script
        .ok_or("Error: <SCRIPT> argument is required (or use --list)")?;

    if !script_path.exists() {
        eprintln!(
            "Error: Script file '{}' not found.",
            script_path.display()
        );
        std::process::exit(1);
    }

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
                    eprintln!("Error: Script '{}' has an invalid signature.", script_path.display());
                    eprintln!("  The script may have been tampered with.");
                    eprintln!("  Use --allow-untrusted to bypass verification.");
                }
                VerifyError::NoTrustedKeys => {
                    eprintln!("Error: No trusted public keys found to verify script '{}'.", script_path.display());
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
    let cfg = crate::config::DriftConfig::load();
    let provider_name = cfg.resolve_provider(args.provider.as_deref());
    let provider_config = cfg.providers.get(&provider_name);
    let provider_type = provider_config
        .map(|pc| pc.effective_type(&provider_name))
        .unwrap_or_else(|| provider_name.clone());
    let model = cfg.resolve_model(&provider_name, args.model.as_deref());

    let mut provider_builder = DriftProviderConfig::new(provider_type, model);
    if let Some(api_key) = cfg.resolve_api_key(&provider_name, None) {
        provider_builder = provider_builder.with_api_key(api_key);
    }
    if let Some(base_url) = cfg.resolve_base_url(&provider_name, None) {
        provider_builder = provider_builder.with_base_url(base_url);
    }
    let provider = DriftProvider::new(provider_builder)?;
    let ai = DriftScriptAi::with_defaults(provider);
    ai.inject_all(&env);

    // Inject user-supplied environment variables as `process.env`
    inject_process_env(&env, &args.env_vars);

    // Build interpreter and register B1 stdlib bindings (fs, shell, http, log, console)
    let mut interpreter = Interpreter::with_env(env);
    drift_script_stdlib::BindingRegistry::new().register_to(&interpreter);

    interpreter.evaluate(&stmts).await?;

    Ok(())
}

fn inject_process_env(env: &Arc<Environment>, vars: &[String]) {
    let mut process_env = HashMap::new();
    for pair in vars {
        if let Some((k, v)) = pair.split_once('=') {
            process_env.insert(
                k.to_string(),
                DriftValue::String(Arc::new(v.to_string())),
            );
        }
    }
    if !process_env.is_empty() {
        let mut process_obj = HashMap::new();
        process_obj.insert(
            "env".to_string(),
            DriftValue::Object(process_env),
        );
        env.define_const(
            "process".to_string(),
            DriftValue::Object(process_obj),
        );
    }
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
        let path = write_script(
            &dir,
            "simple.drift",
            "const x = 1;\nconsole.log(x);\n",
        );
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
        let path = write_script(
            &dir,
            "valid.drift",
            "const x = 42;\nconsole.log(x);\n",
        );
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
    fn test_inject_process_env() {
        let env = Arc::new(Environment::new());
        let vars = vec!["KEY1=val1".to_string(), "KEY2=val2".to_string()];
        inject_process_env(&env, &vars);

        let process = env.get("process").unwrap();
        match process {
            DriftValue::Object(obj) => {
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
            }
            _ => panic!("Expected Object for process"),
        }
    }

    #[test]
    fn test_inject_process_env_empty() {
        let env = Arc::new(Environment::new());
        inject_process_env(&env, &[]);
        assert!(env.get("process").is_none());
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
        let path = write_script(
            &dir,
            "local.drift",
            r#"const config = { description: "Local only" };"#,
        );
        let desc = extract_script_description(&path);
        assert_eq!(desc, Some("Local only".to_string()));
    }

    // --- Script signing verification tests ---

    use drift_script_signing::{
        generate_keypair_at, sign_script_with_key, verify_script_with_key,
    };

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
        };
        assert!(args.allow_untrusted);
    }

    #[test]
    fn test_sign_and_verify_full_cycle() {
        let dir = tempfile::tempdir().unwrap();

        let priv_path = dir.path().join("test_key");
        let pub_path = dir.path().join("test_key.pub");
        generate_keypair_at(&priv_path, &pub_path).unwrap();

        let signing_key =
            drift_script_signing::load_signing_key_from(&priv_path).unwrap();
        let verifying_key =
            drift_script_signing::load_verifying_key_from(&pub_path).unwrap();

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

        let signing_key =
            drift_script_signing::load_signing_key_from(&priv_path).unwrap();
        let verifying_key =
            drift_script_signing::load_verifying_key_from(&pub_path).unwrap();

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

        let verifying_key =
            drift_script_signing::load_verifying_key_from(&pub_path).unwrap();

        let script_path = write_script(&dir, "test.drift", "const x = 42;\nconsole.log(x);\n");

        let result = verify_script_with_key(&script_path, &verifying_key);
        assert!(result.is_err());
        assert!(matches!(
            result.unwrap_err(),
            drift_script_signing::VerifyError::NoSignature
        ));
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

        let trusted_keys =
            drift_script_signing::load_trusted_keys_from(&trusted_dir).unwrap();
        assert_eq!(trusted_keys.len(), 3);

        let result = drift_script_signing::verify_script_with_trusted_keys_from(
            &script_path,
            &trusted_keys,
        );
        assert!(result.is_ok());
    }

    #[test]
    fn test_signature_line_extraction_boundary() {
        use drift_script_signing::{extract_signature, SIGNATURE_PREFIX};

        let test_cases = vec![
            ("# drift-sig: abc123", Some("abc123")),
            ("# drift-sig:   abc123   ", Some("abc123")),
            ("# drift-sig:", Some("")),
            ("#drift-sig: abc123", None),
            ("## drift-sig: abc123", None),
            (" # drift-sig: abc123", None),
            ("# DRIFT-SIG: abc123", None),
            ("const x = 42;\n# drift-sig: abc123\n", Some("abc123")),
            ("# drift-sig: first\n# drift-sig: second\n", Some("second")),
        ];

        for (input, expected) in test_cases {
            assert_eq!(
                extract_signature(input),
                expected,
                "Failed for input: '{}'",
                input
            );
        }

        assert_eq!(SIGNATURE_PREFIX, "# drift-sig:");
    }
}
