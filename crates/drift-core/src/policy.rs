//! What a supervisor allows a worker's agent to do.
//!
//! A [`WorkerPolicy`] is written by the supervisor and read, never written, by the
//! worker: it is how a deployment restricts the agent where the environment cannot
//! (see `docs/multiuser-communication-model.md`, section 8). A plain single-user
//! `drift` has no policy and behaves exactly as it always has.
//!
//! Only the fields below are enforced. The type refuses a policy that sets a field
//! this version cannot enforce yet ([`WorkerPolicy::unenforced_fields`]), so a policy can
//! never promise more than the worker delivers.

use serde::{Deserialize, Serialize};

/// The restrictions in force for one worker.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkerPolicy {
    /// Tools the agent must neither be offered nor be able to run, by name. Applies
    /// to built-in, MCP and special tools alike (for example `delegate`).
    #[serde(default)]
    pub disabled_tools: Vec<String>,

    /// Permission modes (`enforce`, `ask`, `plan`, `auto_approve`, `bypass`) a session
    /// may be in. `None` means every mode is allowed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permitted_modes: Option<Vec<String>>,

    /// Whether a `!command` prompt (which skips the permission system by design) is
    /// disabled.
    #[serde(default)]
    pub disable_shell_escape: bool,

    // ---- accepted so a probe-generated policy parses, but NOT yet enforced ---------
    /// Not yet enforced. Must be `None` or `true`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allow_always: Option<bool>,
    /// Not yet enforced. Must be empty.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub critical_patterns: Vec<String>,
    /// Not yet enforced. Must be `None`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_pending_wakeups: Option<u32>,
    /// Not yet enforced. Must be `None`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_recurring_wakeup_seconds: Option<u64>,
}

/// Why a policy was not accepted.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PolicyError {
    #[error("policy is not valid YAML for a worker policy: {0}")]
    Parse(String),
    #[error(
        "policy sets {0:?}, which this version of drift cannot enforce yet; refusing to run \
         under a policy it would not honour"
    )]
    Unenforced(Vec<&'static str>),
    #[error("permitted_modes names an unknown mode {0:?} (known: {1})")]
    UnknownMode(String, String),
    #[error("permitted_modes is empty: no session could ever be in any mode")]
    NoModes,
    #[error("the configured default permission mode is forbidden: {0}")]
    DefaultModeForbidden(String),
}

/// The five permission-mode ids, as used on the wire.
pub const KNOWN_MODES: [&str; 5] = ["enforce", "ask", "plan", "auto_approve", "bypass"];

impl WorkerPolicy {
    /// Parses and validates a policy document.
    pub fn from_yaml(text: &str) -> Result<Self, PolicyError> {
        let policy: Self =
            serde_yaml::from_str(text).map_err(|e| PolicyError::Parse(e.to_string()))?;
        policy.validate()?;
        Ok(policy)
    }

    /// Checks the policy is one this version can honour in full.
    pub fn validate(&self) -> Result<(), PolicyError> {
        let unenforced = self.unenforced_fields();
        if !unenforced.is_empty() {
            return Err(PolicyError::Unenforced(unenforced));
        }
        if let Some(modes) = &self.permitted_modes {
            if modes.is_empty() {
                return Err(PolicyError::NoModes);
            }
            if let Some(bad) = modes.iter().find(|m| !KNOWN_MODES.contains(&m.as_str())) {
                return Err(PolicyError::UnknownMode(bad.clone(), KNOWN_MODES.join(", ")));
            }
        }
        Ok(())
    }

    /// Fields that are set to something restrictive but that this version does not enforce.
    pub fn unenforced_fields(&self) -> Vec<&'static str> {
        let mut out = Vec::new();
        if self.allow_always == Some(false) {
            out.push("allow_always");
        }
        if !self.critical_patterns.is_empty() {
            out.push("critical_patterns");
        }
        if self.max_pending_wakeups.is_some() {
            out.push("max_pending_wakeups");
        }
        if self.min_recurring_wakeup_seconds.is_some() {
            out.push("min_recurring_wakeup_seconds");
        }
        out
    }

    /// True if the agent must not be offered or run `tool`.
    pub fn is_tool_disabled(&self, tool: &str) -> bool {
        self.disabled_tools.iter().any(|t| t == tool)
    }

    /// True if a session may be in `mode` (a wire id such as `bypass`).
    pub fn is_mode_permitted(&self, mode: &str) -> bool {
        self.permitted_modes.as_ref().is_none_or(|m| m.iter().any(|p| p == mode))
    }

    /// Why a session may not be in `mode`, in words suited to show a user or a model.
    pub fn mode_refusal(&self, mode: &str) -> Option<String> {
        if self.is_mode_permitted(mode) {
            return None;
        }
        let allowed = self.permitted_modes.as_deref().unwrap_or_default().join(", ");
        Some(format!(
            "the {mode} permission mode is not permitted by the policy this agent runs under \
             (permitted: {allowed})"
        ))
    }

    /// A worker's starting mode must itself be permitted, or every new session would begin in a
    /// mode the policy forbids. Checked once at startup; the worker refuses to run otherwise.
    pub fn check_default_mode(&self, mode: &str) -> Result<(), PolicyError> {
        match self.mode_refusal(mode) {
            None => Ok(()),
            Some(why) => Err(PolicyError::DefaultModeForbidden(why)),
        }
    }
}

/// Why a policy file could not be used.
#[derive(Debug, thiserror::Error)]
pub enum PolicyFileError {
    #[error("cannot read the policy file {path}: {source}")]
    Unreadable { path: String, source: std::io::Error },
    #[error("the policy file {path} is not a regular file")]
    NotAFile { path: String },
    #[error(
        "the policy file {path} is writable by this process, so the agent it restricts could \
         rewrite it; mount it read-only (or make it owned by another user)"
    )]
    WritableFile { path: String },
    #[error(
        "the directory holding the policy file {path} is writable by this process, so the file \
         could be replaced; mount the directory read-only"
    )]
    WritableDirectory { path: String },
    #[error("{path}: {source}")]
    Invalid { path: String, source: PolicyError },
}

impl WorkerPolicy {
    /// Loads the policy a supervisor wrote, **failing closed**: a worker that cannot prove it
    /// has an unmodifiable policy must not run. Refuses a missing or unparseable file, one it
    /// could itself write to, and one whose directory it could replace the file in.
    ///
    /// The writability checks are real attempts (open for writing without truncating; create
    /// and remove a uniquely named file), not mode-bit guesses, so they also see read-only
    /// mounts, ACLs and ownership. They are a safety net: the read-only mount is the
    /// protection, this makes a deployment mistake loud instead of silent.
    pub fn load_file(path: &std::path::Path) -> Result<Self, PolicyFileError> {
        let shown = path.display().to_string();
        let unreadable = |source| PolicyFileError::Unreadable { path: shown.clone(), source };
        let meta = std::fs::metadata(path).map_err(unreadable)?;
        if !meta.is_file() {
            return Err(PolicyFileError::NotAFile { path: shown });
        }
        let text = std::fs::read_to_string(path).map_err(unreadable)?;

        // Open for writing, never truncating or creating: success alone proves writability.
        if std::fs::OpenOptions::new().write(true).truncate(false).create(false).open(path).is_ok()
        {
            return Err(PolicyFileError::WritableFile { path: shown });
        }
        if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
            let probe = dir.join(format!(".drift-policy-probe-{}", std::process::id()));
            if std::fs::OpenOptions::new().write(true).create_new(true).open(&probe).is_ok() {
                let _ = std::fs::remove_file(&probe);
                return Err(PolicyFileError::WritableDirectory { path: shown });
            }
        }
        Self::from_yaml(&text).map_err(|source| PolicyFileError::Invalid { path: shown, source })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_empty_policy_restricts_nothing() {
        let p = WorkerPolicy::from_yaml("{}").unwrap();
        assert!(!p.is_tool_disabled("delegate"));
        assert!(p.is_mode_permitted("bypass"));
        assert!(!p.disable_shell_escape);
    }

    #[test]
    fn disabled_tools_and_permitted_modes_are_honoured() {
        let p = WorkerPolicy::from_yaml(
            "disabled_tools: [delegate, delegation_check]\npermitted_modes: [enforce, plan]\n\
             disable_shell_escape: true\n",
        )
        .unwrap();
        assert!(p.is_tool_disabled("delegate") && p.is_tool_disabled("delegation_check"));
        assert!(!p.is_tool_disabled("shell_exec"));
        assert!(p.is_mode_permitted("enforce") && p.is_mode_permitted("plan"));
        assert!(!p.is_mode_permitted("bypass") && !p.is_mode_permitted("auto_approve"));
        assert!(p.disable_shell_escape);
    }

    #[test]
    fn an_unknown_field_is_refused_rather_than_ignored() {
        let e = WorkerPolicy::from_yaml("disabled_tool: [delegate]\n").unwrap_err();
        assert!(
            matches!(e, PolicyError::Parse(_)),
            "a typo must not silently disable nothing: {e}"
        );
    }

    #[test]
    fn a_field_this_version_cannot_enforce_is_refused_not_accepted() {
        for yaml in [
            "allow_always: false\n",
            "critical_patterns: [\"shell:exec:rm *\"]\n",
            "max_pending_wakeups: 3\n",
            "min_recurring_wakeup_seconds: 900\n",
        ] {
            let e = WorkerPolicy::from_yaml(yaml).unwrap_err();
            assert!(matches!(e, PolicyError::Unenforced(_)), "{yaml:?} -> {e}");
        }
        // Setting them to the permissive value is not a restriction, so it is fine.
        assert!(WorkerPolicy::from_yaml("allow_always: true\n").is_ok());
    }

    #[test]
    fn modes_must_be_real_and_non_empty() {
        assert!(matches!(
            WorkerPolicy::from_yaml("permitted_modes: [bypas]\n").unwrap_err(),
            PolicyError::UnknownMode(m, _) if m == "bypas"
        ));
        assert_eq!(
            WorkerPolicy::from_yaml("permitted_modes: []\n").unwrap_err(),
            PolicyError::NoModes
        );
    }

    #[test]
    fn a_refused_mode_says_what_is_permitted_and_the_default_mode_is_checked() {
        let p = WorkerPolicy::from_yaml("permitted_modes: [enforce, plan]\n").unwrap();
        let why = p.mode_refusal("bypass").unwrap();
        assert!(why.contains("bypass") && why.contains("enforce, plan"), "{why}");
        assert!(p.mode_refusal("plan").is_none());
        assert!(p.check_default_mode("enforce").is_ok());
        assert!(matches!(
            p.check_default_mode("auto_approve"),
            Err(PolicyError::DefaultModeForbidden(_))
        ));
        // No policy on modes: nothing is refused.
        assert!(WorkerPolicy::default().mode_refusal("bypass").is_none());
    }

    #[test]
    fn the_probe_generated_policy_for_the_best_level_parses() {
        let p = WorkerPolicy::from_yaml(
            "disabled_tools: [delegate, delegation_check]\nallow_always: true\n\
             permitted_modes: [enforce, ask, plan]\ndisable_shell_escape: true\n",
        )
        .unwrap();
        assert_eq!(p.disabled_tools, ["delegate", "delegation_check"]);
    }

    // ---- loading from a file ---------------------------------------------------------------

    use std::os::unix::fs::PermissionsExt;

    /// A directory + file a non-root process cannot write to: how a read-only mount looks to it.
    /// `None` when running as root, where mode bits prove nothing (root can always write).
    fn locked_policy(yaml: &str) -> Option<(tempfile::TempDir, std::path::PathBuf)> {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("policy.yaml");
        std::fs::write(&path, yaml).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o444)).unwrap();
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o555)).unwrap();
        let can_still_write = std::fs::OpenOptions::new().write(true).open(&path).is_ok();
        if can_still_write {
            let _ = std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o755));
            return None;
        }
        Some((dir, path))
    }

    fn unlock(dir: &tempfile::TempDir) {
        let _ = std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o755));
    }

    #[test]
    fn a_missing_file_is_refused_not_treated_as_no_policy() {
        let dir = tempfile::tempdir().unwrap();
        let e = WorkerPolicy::load_file(&dir.path().join("nope.yaml")).unwrap_err();
        assert!(matches!(e, PolicyFileError::Unreadable { .. }), "{e}");
    }

    #[test]
    fn a_directory_is_not_a_policy_file() {
        let dir = tempfile::tempdir().unwrap();
        assert!(matches!(
            WorkerPolicy::load_file(dir.path()).unwrap_err(),
            PolicyFileError::NotAFile { .. }
        ));
    }

    #[test]
    fn a_file_the_process_can_write_is_refused_because_the_agent_could_rewrite_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("policy.yaml");
        std::fs::write(&path, "disabled_tools: [delegate]\n").unwrap();
        let e = WorkerPolicy::load_file(&path).unwrap_err();
        assert!(matches!(e, PolicyFileError::WritableFile { .. }), "{e}");
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "disabled_tools: [delegate]\n",
            "checking writability must not modify the file"
        );
    }

    #[test]
    fn a_read_only_file_in_a_writable_directory_is_refused_because_it_could_be_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("policy.yaml");
        std::fs::write(&path, "{}\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o444)).unwrap();
        if std::fs::OpenOptions::new().write(true).open(&path).is_ok() {
            return; // running as root: mode bits prove nothing here
        }
        let e = WorkerPolicy::load_file(&path).unwrap_err();
        assert!(matches!(e, PolicyFileError::WritableDirectory { .. }), "{e}");
        let leftovers: Vec<_> = std::fs::read_dir(dir.path()).unwrap().flatten().collect();
        assert_eq!(leftovers.len(), 1, "the directory probe must clean up after itself");
    }

    #[test]
    fn a_locked_down_valid_policy_loads() {
        let Some((dir, path)) =
            locked_policy("disabled_tools: [delegate]\npermitted_modes: [enforce]\n")
        else {
            return;
        };
        let p = WorkerPolicy::load_file(&path).unwrap();
        unlock(&dir);
        assert!(p.is_tool_disabled("delegate"));
        assert!(!p.is_mode_permitted("bypass"));
    }

    #[test]
    fn a_locked_down_but_invalid_policy_is_refused_with_the_reason() {
        for (yaml, needle) in [
            ("disabled_tool: [delegate]\n", "not valid YAML"),
            ("critical_patterns: [\"x\"]\n", "cannot enforce"),
            ("permitted_modes: [bypas]\n", "unknown mode"),
            ("[unterminated", "not valid YAML"),
        ] {
            let Some((dir, path)) = locked_policy(yaml) else { return };
            let e = WorkerPolicy::load_file(&path).unwrap_err();
            unlock(&dir);
            assert!(matches!(e, PolicyFileError::Invalid { .. }), "{yaml:?}: {e}");
            assert!(e.to_string().contains(needle), "{yaml:?} -> {e}");
        }
    }
}
