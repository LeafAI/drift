//! The environment a worker, and so everything the agent starts, runs with.
//!
//! The launcher's environment is not the user's business: it may carry the supervisor's own
//! credentials, `LD_PRELOAD`, proxy settings, anything. A worker therefore re-executes itself with
//! an environment built from an allow-list, so what the agent's shell sees is exactly this and
//! nothing inherited by accident.

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};

/// Used when the launcher gave no `PATH`.
const DEFAULT_PATH: &str = "/usr/local/bin:/usr/bin:/bin";

/// Variables that describe the locale or terminal and cannot carry a secret that matters.
pub(crate) fn passes_through(name: &OsStr) -> bool {
    let Some(name) = name.to_str() else { return false };
    matches!(name, "PATH" | "LANG" | "LANGUAGE" | "TZ" | "TERM") || name.starts_with("LC_")
}

/// Variables the operating system adds to a process after `exec`, whatever the launcher passed.
/// They are not the launcher's doing and carry nothing the agent could use.
pub(crate) fn added_by_the_os(name: &OsStr) -> bool {
    cfg!(target_os = "macos") && name == "__CF_USER_TEXT_ENCODING"
}

/// Where temporary files go: inside the volume, because it is the only writable place.
pub(crate) fn tmp_dir(volume: &Path) -> PathBuf {
    volume.join(".tmp")
}

/// The complete environment for a worker serving `volume`, from the environment it was started
/// with.
pub(crate) fn clean_env(
    inherited: impl IntoIterator<Item = (OsString, OsString)>,
    volume: &Path,
) -> Vec<(OsString, OsString)> {
    let mut out: Vec<(OsString, OsString)> =
        inherited.into_iter().filter(|(k, _)| passes_through(k)).collect();
    if !out.iter().any(|(k, _)| k == "PATH") {
        out.push(("PATH".into(), DEFAULT_PATH.into()));
    }
    out.push(("HOME".into(), volume.as_os_str().to_owned()));
    out.push(("TMPDIR".into(), tmp_dir(volume).into_os_string()));
    out.sort();
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(pairs: &[(&str, &str)]) -> Vec<(OsString, OsString)> {
        pairs.iter().map(|(k, v)| ((*k).into(), (*v).into())).collect()
    }

    fn get<'a>(out: &'a [(OsString, OsString)], key: &str) -> Option<&'a OsString> {
        out.iter().find(|(k, _)| k == key).map(|(_, v)| v)
    }

    #[test]
    fn only_allow_listed_variables_survive() {
        let out = clean_env(
            env(&[
                ("PATH", "/bin"),
                ("LANG", "C.UTF-8"),
                ("LC_ALL", "C"),
                ("TZ", "UTC"),
                ("TERM", "dumb"),
                ("ANTHROPIC_API_KEY", "sk-secret"),
                ("OPENAI_API_KEY", "sk-secret"),
                ("DRIFT_WORKER_SECRET", "x"),
                ("LD_PRELOAD", "/tmp/evil.so"),
                ("LD_LIBRARY_PATH", "/tmp"),
                ("HTTPS_PROXY", "http://p"),
                ("SSH_AUTH_SOCK", "/s"),
                ("AWS_SECRET_ACCESS_KEY", "k"),
                ("HOME", "/root"),
                ("TMPDIR", "/tmp"),
            ]),
            Path::new("/vol/alice"),
        );
        let names: Vec<&str> = out.iter().filter_map(|(k, _)| k.to_str()).collect();
        assert_eq!(names, ["HOME", "LANG", "LC_ALL", "PATH", "TERM", "TMPDIR", "TZ"]);
        for secret in ["sk-secret", "/tmp/evil.so", "/s", "/root"] {
            assert!(!out.iter().any(|(_, v)| v == secret), "{secret} leaked");
        }
    }

    #[test]
    fn home_and_tmpdir_are_always_inside_the_volume() {
        let out = clean_env(env(&[("HOME", "/root"), ("TMPDIR", "/tmp")]), Path::new("/vol/alice"));
        assert_eq!(get(&out, "HOME").unwrap(), "/vol/alice");
        assert_eq!(get(&out, "TMPDIR").unwrap(), "/vol/alice/.tmp");
    }

    #[test]
    fn a_missing_path_gets_a_safe_default_and_a_given_one_is_kept() {
        assert_eq!(get(&clean_env(env(&[]), Path::new("/v")), "PATH").unwrap(), DEFAULT_PATH);
        assert_eq!(
            get(&clean_env(env(&[("PATH", "/opt/x")]), Path::new("/v")), "PATH").unwrap(),
            "/opt/x"
        );
    }

    #[test]
    fn only_the_one_variable_macos_adds_itself_is_excused() {
        assert_eq!(
            added_by_the_os(OsStr::new("__CF_USER_TEXT_ENCODING")),
            cfg!(target_os = "macos")
        );
        for other in ["__CF_OTHER", "OPENAI_API_KEY", "LD_PRELOAD", "HOME"] {
            assert!(!added_by_the_os(OsStr::new(other)), "{other}");
        }
    }

    #[test]
    fn a_non_utf8_name_is_dropped_not_passed_on() {
        use std::os::unix::ffi::OsStringExt;
        let bad = OsString::from_vec(vec![b'L', b'C', b'_', 0xff]);
        let out = clean_env(vec![(bad.clone(), "x".into())], Path::new("/v"));
        assert!(!out.iter().any(|(k, _)| *k == bad));
    }
}
