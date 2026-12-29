//! `drift vault`, and `vault:<name>` references in `config.yaml`.
//!
//! Nothing here acts until a vault exists. From then on every drift process asks for the
//! passphrase when it starts, and moves secrets that are still plaintext in `config.yaml`
//! into the vault. The encryption lives in the optional `drift-vault` crate; a build
//! without it refuses a config with references instead of sending one as a key.

use crate::config::{ConfigError, DriftConfig};
use serde_yaml::Value;

const PREFIX: &str = "vault:";

/// How a command gets the passphrase when it has no terminal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum NoTerminal {
    /// Fail: the command is run by a script that expects it to end.
    Fail,
    /// Wait for `drift vault unlock`.
    Wait,
    /// The same, until the client on standard input goes away.
    WaitForClient,
}

/// Every place in the config that holds a secret, whether or not it is set.
fn secret_paths(root: &Value) -> Vec<Vec<String>> {
    let children = |path: &[&str]| -> Vec<String> {
        path.iter()
            .try_fold(root, |node, key| node.get(*key))
            .and_then(Value::as_mapping)
            .map(|m| m.keys().filter_map(|k| k.as_str().map(String::from)).collect())
            .unwrap_or_default()
    };
    let mut paths = Vec::new();
    for section in ["credentials", "providers"] {
        for name in children(&[section]) {
            paths.push(vec![section.into(), name, "api_key".into()]);
        }
    }
    paths.push(vec!["zulip".into(), "api_key".into()]);
    for name in children(&["web", "auth", "oauth"]) {
        paths.push(vec!["web".into(), "auth".into(), "oauth".into(), name, "client_secret".into()]);
    }
    paths
}

fn at<'a>(root: &'a Value, path: &[String]) -> Option<&'a str> {
    path.iter().try_fold(root, |node, key| node.get(key.as_str()))?.as_str()
}

fn references(root: &Value) -> Vec<(Vec<String>, String)> {
    secret_paths(root)
        .into_iter()
        .filter_map(|path| {
            let name = at(root, &path)?.strip_prefix(PREFIX)?.to_string();
            Some((path, name))
        })
        .collect()
}

/// `contents` with its references replaced by the secrets, or `None` if it has none.
pub(crate) fn resolve(contents: &str) -> Result<Option<Value>, String> {
    if !contents.contains(PREFIX) {
        return Ok(None);
    }
    let mut root: Value = serde_yaml::from_str(contents).map_err(|e| e.to_string())?;
    let references = references(&root);
    if references.is_empty() {
        return Ok(None);
    }
    let secrets = open_secrets()?;
    for (path, name) in references {
        let secret = secrets.get(&name).ok_or_else(|| {
            format!("{} refers to `{PREFIX}{name}`, which is not in the vault", path.join("."))
        })?;
        let slot = path.iter().try_fold(&mut root, |node, key| node.get_mut(key.as_str()));
        if let Some(slot) = slot {
            *slot = Value::String(secret.to_string());
        }
    }
    Ok(Some(root))
}

#[cfg(not(feature = "vault"))]
fn open_secrets() -> Result<std::collections::BTreeMap<String, String>, String> {
    Err("it refers to secrets in the vault, but this drift binary was built without the \
         `vault` feature"
        .into())
}

/// Loads the config for a command that needs its secrets, unlocking the vault first.
#[cfg(not(feature = "vault"))]
pub(crate) fn load_config(_: NoTerminal) -> Result<DriftConfig, ConfigError> {
    DriftConfig::load()
}

#[cfg(feature = "vault")]
use enabled::open_secrets;
#[cfg(feature = "vault")]
pub(crate) use enabled::{VaultArgs, load_config, run};

#[cfg(feature = "vault")]
mod enabled {
    use super::*;
    use crate::config::config_path;
    use clap::{Parser, Subcommand};
    use drift_vault::config_edit::{Moved, Plaintext, move_secrets};
    use drift_vault::{MIN_PASSPHRASE_CHARS, Secrets, Vault, VaultError, Zeroizing};
    use std::error::Error;
    use std::io::IsTerminal;
    use std::path::{Path, PathBuf};
    use std::sync::OnceLock;

    /// The vault this process has unlocked. It stays open until the process ends.
    static OPEN: OnceLock<Vault> = OnceLock::new();

    #[derive(Parser, Debug)]
    pub(crate) struct VaultArgs {
        #[command(subcommand)]
        command: VaultCommands,
    }

    #[derive(Subcommand, Debug)]
    enum VaultCommands {
        /// Create the vault and move the secrets in config.yaml into it
        Init,
        /// Unlock every drift process that is waiting for the passphrase
        Unlock,
        /// Show whether there is a vault, what is waiting, and what is still plaintext
        Status,
        /// Change the passphrase
        Passwd,
        /// Store a secret, typed at the terminal; config.yaml refers to it as `vault:<name>`
        Set { name: String },
        /// List the names of the stored secrets
        List,
        /// Remove a secret that config.yaml no longer refers to
        Rm { name: String },
    }

    fn dir() -> PathBuf {
        config_path().parent().map(Path::to_path_buf).unwrap_or_default()
    }

    fn vault_path() -> PathBuf {
        dir().join("vault.json")
    }

    #[cfg(unix)]
    fn socket_dir() -> PathBuf {
        dir().join("unlock")
    }

    pub(super) fn open_secrets() -> Result<Secrets, String> {
        let vault = OPEN.get().ok_or("it refers to secrets in the vault, which is locked")?;
        vault.secrets().map_err(|e| e.to_string())
    }

    fn plaintext(root: &Value) -> Vec<Plaintext> {
        secret_paths(root)
            .into_iter()
            .filter_map(|path| {
                let value = at(root, &path).filter(|v| !v.is_empty() && !v.starts_with(PREFIX))?;
                let name = path[..path.len() - 1].join("/");
                Some(Plaintext { value: value.to_string().into(), name, path })
            })
            .collect()
    }

    pub(crate) fn load_config(no_terminal: NoTerminal) -> Result<DriftConfig, ConfigError> {
        let path = config_path();
        if vault_path().exists() && OPEN.get().is_none() && uses_secrets(&path) {
            let failed = |message| ConfigError::Validation { path: path.clone(), message };
            let vault = unlock(no_terminal).map_err(|e| failed(e.to_string()))?;
            let vault = OPEN.get_or_init(|| vault);
            // A config that cannot be changed still works; it only stays readable.
            match move_secrets(vault, &path, plaintext) {
                Ok(moved) => report(&moved),
                Err(e) => warn(&format!("secrets in config.yaml were not moved: {e}")),
            }
        }
        DriftConfig::load_from(&path)
    }

    /// Whether the config has a secret or a reference. One that does not parse has neither
    /// here; loading it then says what is wrong.
    fn uses_secrets(config: &Path) -> bool {
        let root = std::fs::read_to_string(config)
            .ok()
            .and_then(|text| serde_yaml::from_str::<Value>(&text).ok());
        root.is_some_and(|root| !references(&root).is_empty() || !plaintext(&root).is_empty())
    }

    fn unlock(no_terminal: NoTerminal) -> Result<Vault, VaultError> {
        if std::io::stdin().is_terminal() && std::io::stderr().is_terminal() {
            return prompt_unlock();
        }
        let no_way = "the vault is locked and there is no terminal to ask for the passphrase";
        if no_terminal == NoTerminal::Fail {
            return Err(VaultError::Invalid(no_way.into()));
        }
        #[cfg(unix)]
        {
            use drift_vault::unlock::{stdin_closed, wait};
            warn(&format!(
                "process {} is locked; run `drift vault unlock` in a terminal to continue",
                std::process::id()
            ));
            // The daemon; the client of any other process sees that it waits.
            if no_terminal == NoTerminal::Wait {
                crate::notify::tell(
                    crate::notify::Event::Locked,
                    "it has started and waits for `drift vault unlock`".to_string(),
                );
            }
            let give_up = || no_terminal == NoTerminal::WaitForClient && stdin_closed();
            wait(&vault_path(), &socket_dir(), give_up)?
                .ok_or_else(|| VaultError::Invalid("the client left before the unlock".into()))
        }
        #[cfg(not(unix))]
        Err(VaultError::Invalid(no_way.into()))
    }

    fn prompt_unlock() -> Result<Vault, VaultError> {
        for _ in 0..2 {
            match Vault::unlock(&vault_path(), &ask("Vault passphrase: ")?) {
                Err(VaultError::Unlock) => eprintln!("{}", VaultError::Unlock),
                other => return other,
            }
        }
        Vault::unlock(&vault_path(), &ask("Vault passphrase: ")?)
    }

    fn ask(prompt: &str) -> Result<Zeroizing<String>, VaultError> {
        rpassword::prompt_password(prompt)
            .map(Zeroizing::new)
            .map_err(|e| VaultError::Invalid(format!("cannot read from the terminal: {e}")))
    }

    fn ask_new() -> Result<Zeroizing<String>, VaultError> {
        eprintln!(
            "Choose a passphrase of at least {MIN_PASSPHRASE_CHARS} characters; several random \
             words work well.\nIt cannot be recovered: without it the stored secrets are lost."
        );
        let first = ask("New passphrase: ")?;
        drift_vault::check_passphrase(&first)?;
        if first != ask("Repeat it: ")? {
            return Err(VaultError::Invalid("the passphrases do not match".into()));
        }
        Ok(first)
    }

    fn warn(message: &str) {
        eprintln!("drift: {message}");
        tracing::warn!("vault: {message}");
    }

    fn report(result: &Moved) {
        if !result.moved.is_empty() {
            let names = result.moved.join(", ");
            eprintln!("drift: moved into the vault from config.yaml: {names}");
            tracing::info!("vault: moved from config.yaml: {names}");
        }
        if !result.skipped.is_empty() {
            warn(&format!(
                "still plaintext in config.yaml, because of how it is written there: {}. Write \
                 each as a simple `key: value` line",
                result.skipped.join(", ")
            ));
        }
    }

    pub(crate) fn run(args: VaultArgs) -> Result<(), Box<dyn Error>> {
        match args.command {
            VaultCommands::Init => init(),
            VaultCommands::Unlock => unlock_waiting(),
            VaultCommands::Status => status(),
            VaultCommands::Passwd => {
                prompt_unlock()?.change_passphrase(&ask_new()?)?;
                println!("Passphrase changed. Restart running drift processes.");
                Ok(())
            }
            VaultCommands::Set { name } => {
                let vault = prompt_unlock()?;
                let value = ask(&format!("Value of {name}: "))?;
                if value.is_empty() {
                    return Err("nothing was typed".into());
                }
                vault.update(|secrets| {
                    secrets.insert(name.clone(), value);
                    Ok(())
                })?;
                println!("Stored. Refer to it in config.yaml as `{PREFIX}{name}`.");
                Ok(())
            }
            VaultCommands::List => {
                prompt_unlock()?.secrets()?.keys().for_each(|name| println!("{name}"));
                Ok(())
            }
            VaultCommands::Rm { name } => {
                let root = read_config()?;
                if let Some((path, _)) = references(&root).into_iter().find(|(_, n)| *n == name) {
                    return Err(format!("config.yaml still uses it at {}", path.join(".")).into());
                }
                prompt_unlock()?.update(|secrets| {
                    secrets.remove(&name).map(drop).ok_or(VaultError::NoEntry(name.clone()))
                })?;
                println!("Removed {name}.");
                Ok(())
            }
        }
    }

    fn read_config() -> Result<Value, Box<dyn Error>> {
        match std::fs::read_to_string(config_path()) {
            Ok(text) => Ok(serde_yaml::from_str(&text)?),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Value::Null),
            Err(e) => Err(e.into()),
        }
    }

    fn init() -> Result<(), Box<dyn Error>> {
        let path = vault_path();
        if path.exists() {
            return Err(VaultError::Exists(path).into());
        }
        let vault = Vault::create(&path, &ask_new()?)?;
        println!("Created {}.", path.display());
        report(&move_secrets(&vault, &config_path(), plaintext)?);
        println!("drift now asks for the passphrase each time it starts. Restart running ones.");
        let copies = config_copies();
        if !copies.is_empty() {
            println!("Older copies of config.yaml may still hold the same secrets:");
            copies.iter().for_each(|p| println!("  {}", p.display()));
        }
        Ok(())
    }

    fn config_copies() -> Vec<PathBuf> {
        let mut copies: Vec<PathBuf> = std::fs::read_dir(dir())
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                let name = p.file_name().and_then(|n| n.to_str()).unwrap_or_default();
                name.starts_with("config.yaml") && name != "config.yaml"
            })
            .collect();
        copies.sort();
        copies
    }

    #[cfg(unix)]
    fn unlock_waiting() -> Result<(), Box<dyn Error>> {
        let waiting = drift_vault::unlock::waiting(&socket_dir());
        if waiting.is_empty() {
            println!("No drift process is waiting for the passphrase.");
            return Ok(());
        }
        let passphrase = ask("Vault passphrase: ")?;
        // Checked here first, so that a typo does not make every process slow down.
        Vault::unlock(&vault_path(), &passphrase)?;
        let mut failed = false;
        for (pid, socket) in waiting {
            match drift_vault::unlock::send(&socket, &passphrase) {
                Ok(()) => println!("Unlocked process {pid}."),
                Err(e) => {
                    failed = true;
                    eprintln!("Process {pid}: {e}");
                }
            }
        }
        if failed { Err("not every process was unlocked".into()) } else { Ok(()) }
    }

    #[cfg(not(unix))]
    fn unlock_waiting() -> Result<(), Box<dyn Error>> {
        Err("on this system drift asks for the passphrase in its own terminal".into())
    }

    fn status() -> Result<(), Box<dyn Error>> {
        if !vault_path().exists() {
            println!("No vault. `drift vault init` creates one.");
            return Ok(());
        }
        let root = read_config()?;
        println!("Vault: {}", vault_path().display());
        println!("Secrets config.yaml takes from it: {}", references(&root).len());
        for secret in plaintext(&root) {
            println!("Still plaintext: {}", secret.path.join("."));
        }
        #[cfg(unix)]
        for (pid, _) in drift_vault::unlock::waiting(&socket_dir()) {
            println!("Waiting for `drift vault unlock`: process {pid}");
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CONFIG: &str = "\
credentials: {c: {api_key: 'vault:credentials/c'}}
providers: {p: {model: 'vault:not-a-secret-field'}, q: {api_key: plain}}
zulip: {api_key: 'vault:zulip'}
web: {auth: {oauth: {public_url: 'https://x', github: {client_secret: 'vault:gh'}}}}
";

    #[test]
    fn references_are_found_only_where_secrets_belong() {
        let root: Value = serde_yaml::from_str(CONFIG).unwrap();
        let names: Vec<String> = references(&root).into_iter().map(|(_, n)| n).collect();
        assert_eq!(names, ["credentials/c", "zulip", "gh"]);
    }

    #[test]
    fn a_config_without_references_is_not_touched() {
        assert!(resolve("providers: {q: {api_key: plain}}").unwrap().is_none());
        assert!(resolve("providers: {q: {model: 'vault:x'}}").unwrap().is_none());
    }

    #[test]
    fn a_reference_that_cannot_be_resolved_is_an_error_and_never_a_key() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.yaml");
        std::fs::write(&path, "providers:\n  p:\n    api_key: vault:providers/p\n").unwrap();
        let error = DriftConfig::load_from(&path).unwrap_err().to_string();
        assert!(error.contains("vault"), "{error}");
    }
}
