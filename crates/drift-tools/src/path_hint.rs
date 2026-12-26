//! What to try next when a file tool was given a path it cannot use.
//!
//! Models sometimes invent a path (`/workspace/app.js`) or read a directory
//! as a file. A bare "not found" costs further calls to recover from, so the
//! error says where a file of that name is, or which tool lists a directory.

use std::path::{Path, PathBuf};

/// Entries examined, and depth, when looking for a file of the same name: the
/// hint must stay cheap even when the working directory is huge.
const MAX_ENTRIES: usize = 5_000;
const MAX_DEPTH: usize = 6;
const MAX_SUGGESTIONS: usize = 3;

/// The sentence to add to an error about `path`, or `None` when the path is a
/// usable file. `readable` filters the suggestions, so a hint never names a
/// file the caller may not read.
pub(crate) fn hint(path: &Path, cwd: &Path, readable: impl Fn(&Path) -> bool) -> Option<String> {
    if path.is_dir() {
        return Some(" It is a directory: use `directory_list` to see what is in it.".into());
    }
    if path.exists() {
        return None;
    }
    let found = same_name_under(cwd, path.file_name()?, readable);
    Some(if found.is_empty() {
        format!(
            " No file of that name was found under the working directory `{}`; \
             use `file_glob` to search.",
            cwd.display()
        )
    } else {
        let list: Vec<String> = found.iter().map(|p| format!("`{}`", p.display())).collect();
        format!(" Did you mean {}?", list.join(" or "))
    })
}

fn same_name_under(
    cwd: &Path,
    name: &std::ffi::OsStr,
    readable: impl Fn(&Path) -> bool,
) -> Vec<PathBuf> {
    let mut found: Vec<PathBuf> = ignore::WalkBuilder::new(cwd)
        .max_depth(Some(MAX_DEPTH))
        .build()
        .take(MAX_ENTRIES)
        .filter_map(Result::ok)
        .filter(|e| e.file_name() == name && e.file_type().is_some_and(|t| t.is_file()))
        .map(ignore::DirEntry::into_path)
        .filter(|p| readable(p))
        .take(MAX_SUGGESTIONS)
        .collect();
    found.sort();
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tree() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("app/src")).unwrap();
        std::fs::create_dir_all(dir.path().join("secret")).unwrap();
        std::fs::write(dir.path().join("app/src/cart.py"), "").unwrap();
        std::fs::write(dir.path().join("secret/cart.py"), "").unwrap();
        dir
    }

    #[test]
    fn a_guessed_path_is_answered_with_the_real_one_and_only_if_readable() {
        let dir = tree();
        let said = hint(Path::new("/workspace/cart.py"), dir.path(), |p| {
            !p.starts_with(dir.path().join("secret"))
        })
        .unwrap();
        assert!(said.contains("app/src/cart.py"), "{said}");
        assert!(!said.contains("secret"), "{said}");
    }

    #[test]
    fn a_directory_points_to_directory_list_and_a_real_file_needs_no_hint() {
        let dir = tree();
        let all = |_: &Path| true;
        assert!(hint(&dir.path().join("app"), dir.path(), all).unwrap().contains("directory_list"));
        assert!(hint(&dir.path().join("app/src/cart.py"), dir.path(), all).is_none());
        let none = hint(&dir.path().join("nope.rs"), dir.path(), all).unwrap();
        assert!(none.contains("file_glob"), "{none}");
    }
}
