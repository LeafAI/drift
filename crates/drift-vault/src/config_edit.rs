//! Moves plaintext secrets out of a YAML config file, leaving everything else as it was,
//! comments and layout included.

use crate::store::write_atomic;
use crate::{Result, Vault, VaultError};
use serde_yaml::Value;
use std::path::Path;
use zeroize::Zeroizing;

/// A plaintext secret in the config: where it is, and the vault name it gets.
pub struct Plaintext {
    pub path: Vec<String>,
    pub name: String,
    pub value: Zeroizing<String>,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Moved {
    /// Vault names of the secrets that were moved.
    pub moved: Vec<String>,
    /// Config paths written in a way that cannot be edited safely (YAML flow style,
    /// anchors, multi-line text). They stay in the file.
    pub skipped: Vec<String>,
}

/// Moves the secrets that `find` reports in the file at `config` into `vault`. The vault is
/// saved and read back before the config changes, so no step can lose a secret.
pub fn move_secrets(
    vault: &Vault,
    config: &Path,
    find: impl FnOnce(&Value) -> Vec<Plaintext>,
) -> Result<Moved> {
    let io = |action| {
        let path = config.to_path_buf();
        move |source| VaultError::Io { action, path, source }
    };
    if !config.exists() {
        return Ok(Moved::default());
    }
    // Follow a symlink (dotfiles), so the rename below replaces the file and not the link.
    let target = config.canonicalize().map_err(io("cannot resolve"))?;
    let original = Zeroizing::new(std::fs::read_to_string(&target).map_err(io("cannot read"))?);
    let parsed: Value = serde_yaml::from_str(&original)
        .map_err(|e| VaultError::Invalid(format!("cannot parse {}: {e}", config.display())))?;

    let mut text = original.clone();
    let mut done = Vec::new();
    let mut result = Moved::default();
    for secret in find(&parsed) {
        match replace(&text, &secret.path, &format!("vault:{}", secret.name)) {
            Some(next) => {
                text = Zeroizing::new(next);
                result.moved.push(secret.name.clone());
                done.push(secret);
            }
            None => result.skipped.push(secret.path.join(".")),
        }
    }
    if done.is_empty() {
        return Ok(result);
    }

    vault.update(|secrets| {
        for s in &done {
            secrets.insert(s.name.clone(), s.value.clone());
        }
        Ok(())
    })?;
    let saved = vault.secrets()?;
    if done.iter().any(|s| saved.get(&s.name) != Some(&s.value)) {
        return Err(VaultError::Invalid("the vault did not keep every secret".into()));
    }
    let now = Zeroizing::new(std::fs::read_to_string(&target).map_err(io("cannot read"))?);
    if now != original {
        return Err(VaultError::Invalid(format!(
            "{} was edited meanwhile, so it was left alone; try again",
            config.display()
        )));
    }
    let permissions = std::fs::metadata(&target).map_err(io("cannot read"))?.permissions();
    write_atomic(&target, text.as_bytes(), Some(permissions))?;
    Ok(result)
}

/// `text` with the scalar at `path` replaced, or `None` if that cannot be done without
/// changing anything else. The result is parsed and compared, so a wrong guess about the
/// layout is caught and never written.
fn replace(text: &str, path: &[String], new: &str) -> Option<String> {
    let mut expected: Value = serde_yaml::from_str(text).ok()?;
    let slot = path.iter().try_fold(&mut expected, |node, key| node.get_mut(key.as_str()))?;
    *slot = Value::String(new.to_string());

    let mut open: Vec<(usize, String)> = Vec::new();
    let mut start = 0;
    for line in text.split_inclusive('\n') {
        let at = start;
        start += line.len();
        let indent = line.len() - line.trim_start_matches(' ').len();
        let Some((key, value_at)) = key_of(&line[indent..]) else { continue };
        open.retain(|(i, _)| *i < indent);
        open.push((indent, key));
        if !open.iter().map(|(_, k)| k).eq(path) {
            continue;
        }
        let from = at + indent + value_at;
        let to = from + scalar_len(&text[from..at + line.len()]);
        let scalar = serde_yaml::to_string(new).ok()?;
        let edited = format!("{}{}{}", &text[..from], scalar.trim_end(), &text[to..]);
        let same = serde_yaml::from_str::<Value>(&edited).is_ok_and(|v| v == expected);
        return same.then_some(edited);
    }
    None
}

/// The key a `key: value` line starts with, and where its value starts.
fn key_of(line: &str) -> Option<(String, usize)> {
    if line.starts_with(['#', '-']) {
        return None;
    }
    let colon = line
        .match_indices(':')
        .map(|(i, _)| i)
        .find(|i| line[i + 1..].chars().next().is_none_or(char::is_whitespace))?;
    let key: Value = serde_yaml::from_str(&line[..colon]).ok()?;
    let key = match key {
        Value::String(s) => s,
        Value::Number(n) => n.to_string(),
        _ => return None,
    };
    let rest = &line[colon + 1..];
    Some((key, colon + 1 + rest.len() - rest.trim_start_matches([' ', '\t']).len()))
}

/// Length of the scalar at the start of `rest`, without a trailing comment.
fn scalar_len(rest: &str) -> usize {
    let line = rest.trim_end();
    match line.chars().next() {
        Some(quote @ ('"' | '\'')) => {
            let mut escaped = false;
            for (i, c) in line.char_indices().skip(1) {
                match c {
                    _ if escaped => escaped = false,
                    '\\' if quote == '"' => escaped = true,
                    c if c == quote => return i + 1,
                    _ => {}
                }
            }
            line.len()
        }
        _ => line.find(" #").map_or(line.len(), |i| line[..i].trim_end().len()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::tests::vault;

    fn find(root: &Value) -> Vec<Plaintext> {
        let mut out = Vec::new();
        for (name, provider) in root["providers"].as_mapping().into_iter().flatten() {
            let name = name.as_str().unwrap();
            if let Some(key) = provider["api_key"].as_str().filter(|k| !k.starts_with("vault:")) {
                out.push(Plaintext {
                    path: vec!["providers".into(), name.into(), "api_key".into()],
                    name: format!("providers/{name}"),
                    value: key.to_string().into(),
                });
            }
        }
        out
    }

    const CONFIG: &str = "\
# my settings
default_provider: a

providers:
  a:   # main
    model: m   # keep me
    api_key: sk-plain  # work account
  \"b.2\":
      api_key: \"sk \\\" # quoted\"
      note: 'api_key: not this one'
  c:
    api_key: 'sk-single'
  d: { api_key: sk-flow }
  e:
    api_key: vault:providers/e
permissions:
  deny:
    - api_key: sk-plain
";

    #[test]
    fn secrets_move_and_everything_else_stays() {
        let dir = tempfile::tempdir().unwrap();
        let v = vault(dir.path(), "v");
        let config = dir.path().join("config.yaml");
        std::fs::write(&config, CONFIG).unwrap();
        let moved = move_secrets(&v, &config, find).unwrap();
        assert_eq!(moved.moved, ["providers/a", "providers/b.2", "providers/c"]);
        assert_eq!(moved.skipped, ["providers.d.api_key"]);
        assert_eq!(v.get("providers/a").unwrap().as_str(), "sk-plain");
        assert_eq!(v.get("providers/b.2").unwrap().as_str(), "sk \" # quoted");
        let expected = CONFIG
            .replacen("api_key: sk-plain", "api_key: vault:providers/a", 1)
            .replace("\"sk \\\" # quoted\"", "vault:providers/b.2")
            .replace("'sk-single'", "vault:providers/c");
        assert_eq!(std::fs::read_to_string(&config).unwrap(), expected);

        let again = move_secrets(&v, &config, find).unwrap();
        assert!(again.moved.is_empty(), "nothing left to move");
    }

    #[test]
    fn a_key_other_parts_of_the_file_point_to_is_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let v = vault(dir.path(), "v");
        let config = dir.path().join("config.yaml");
        let text =
            "providers:\n  a:\n    api_key: &k sk-1\n  b:\n    api_key: |\n      sk-2\nx: *k\n";
        std::fs::write(&config, text).unwrap();
        let moved = move_secrets(&v, &config, find).unwrap();
        assert_eq!(moved.skipped, ["providers.a.api_key", "providers.b.api_key"]);
        assert_eq!(std::fs::read_to_string(&config).unwrap(), text);
        assert!(v.secrets().unwrap().is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn a_symlink_and_the_file_mode_survive() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let v = vault(dir.path(), "v");
        let (real, link) = (dir.path().join("real.yaml"), dir.path().join("config.yaml"));
        std::fs::write(&real, "providers:\n  a:\n    api_key: sk\n").unwrap();
        std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o640)).unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();
        move_secrets(&v, &link, find).unwrap();
        assert!(link.is_symlink());
        assert!(std::fs::read_to_string(&real).unwrap().contains("vault:providers/a"));
        assert_eq!(std::fs::metadata(&real).unwrap().permissions().mode() & 0o777, 0o640);
    }

    #[test]
    fn a_failing_vault_leaves_the_config_alone() {
        let dir = tempfile::tempdir().unwrap();
        let v = vault(dir.path(), "v");
        let config = dir.path().join("config.yaml");
        std::fs::write(&config, CONFIG).unwrap();
        std::fs::write(v.path(), "{}").unwrap();
        assert!(move_secrets(&v, &config, find).is_err());
        assert_eq!(std::fs::read_to_string(&config).unwrap(), CONFIG);
    }
}
