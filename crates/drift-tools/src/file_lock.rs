//! One change of a file at a time.
//!
//! The calls of one reply run in parallel, and so do sessions. An edit reads a file, changes the
//! text and writes it back: two at once would both read the old text, and the one that writes last
//! would undo the other, although both report success.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

type Locks = Mutex<HashMap<PathBuf, Arc<Mutex<()>>>>;

fn locks() -> &'static Locks {
    static LOCKS: OnceLock<Locks> = OnceLock::new();
    LOCKS.get_or_init(Default::default)
}

/// Two names of one file, such as a link and its target, are one key. A file that is not there yet
/// goes by its directory.
fn key(path: &Path) -> PathBuf {
    path.canonicalize().unwrap_or_else(|_| match (path.parent(), path.file_name()) {
        (Some(dir), Some(name)) => {
            dir.canonicalize().map_or_else(|_| path.to_path_buf(), |dir| dir.join(name))
        }
        _ => path.to_path_buf(),
    })
}

/// Runs `change` while no other tool changes the file at `path`. Not to be nested.
pub(crate) fn exclusively<T>(path: &Path, change: impl FnOnce() -> T) -> T {
    let key = key(path);
    let lock = {
        let mut all = locks().lock().unwrap_or_else(|p| p.into_inner());
        // Those nobody holds are of no more use.
        all.retain(|_, lock| Arc::strong_count(lock) > 1);
        Arc::clone(all.entry(key).or_default())
    };
    let _held = lock.lock().unwrap_or_else(|p| p.into_inner());
    change()
}

#[cfg(test)]
mod tests {
    use crate::Tool;
    use crate::tools::file::FileWriteTool;
    use crate::tools::file_ops::{FileAppendTool, FileEditTool};
    use drift_core::SessionContext;
    use serde_json::json;

    fn ctx(dir: &std::path::Path) -> SessionContext {
        SessionContext {
            session_id: drift_core::SessionId("test".into()),
            session_dir: dir.to_path_buf(),
            cwd: dir.to_path_buf(),
            session_manager: None,
            path_override: None,
        }
    }

    #[test]
    fn edits_of_one_file_at_the_same_time_all_stay() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.txt");
        let lines: Vec<String> = (0..40).map(|n| format!("line-{n}.")).collect();
        let other = "x".repeat(200_000);
        std::fs::write(&file, format!("{}\n{other}\n", lines.join("\n"))).unwrap();
        let ctx = ctx(dir.path());
        std::thread::scope(|s| {
            for line in &lines {
                let ctx = &ctx;
                s.spawn(move || {
                    let edit = json!({"path":"a.txt","old_string":line,"new_string":format!("{line} done")});
                    FileEditTool.execute(&edit, ctx).unwrap();
                });
            }
            s.spawn(|| {
                FileAppendTool
                    .execute(&json!({"path":"a.txt","content":"the end\n"}), &ctx)
                    .unwrap()
            });
        });
        let text = std::fs::read_to_string(&file).unwrap();
        for line in &lines {
            assert!(text.contains(&format!("{line} done\n")), "the edit of {line} is lost");
        }
        assert!(text.ends_with("the end\n"));
    }

    #[cfg(unix)]
    #[test]
    fn a_link_and_a_file_that_is_not_there_yet_have_one_key() {
        let dir = tempfile::tempdir().unwrap();
        let (file, link) = (dir.path().join("a"), dir.path().join("b"));
        let before = super::key(&file);
        let ctx = ctx(dir.path());
        FileWriteTool.execute(&json!({"path":"a","content":"x"}), &ctx).unwrap();
        std::os::unix::fs::symlink(&file, &link).unwrap();
        assert_eq!(before, super::key(&file));
        assert_eq!(super::key(&link), super::key(&file));
    }
}
