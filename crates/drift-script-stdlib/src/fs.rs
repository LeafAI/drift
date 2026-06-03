//! Filesystem module bindings for Drift Script.
//!
//! Provides: `read`, `write`, `append`, `copy`, `move`, `delete`,
//! `exists`, `info`, `glob`, `grep`, `readLines`, `join`.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

use drift_script::{DriftValue, NativeFn};

use crate::{error_object, require_string};

pub fn all_bindings() -> Vec<(&'static str, NativeFn)> {
    vec![
        ("read", native_fs_read()),
        ("write", native_fs_write()),
        ("append", native_fs_append()),
        ("copy", native_fs_copy()),
        ("move", native_fs_move()),
        ("delete", native_fs_delete()),
        ("exists", native_fs_exists()),
        ("info", native_fs_info()),
        ("glob", native_fs_glob()),
        ("grep", native_fs_grep()),
        ("readLines", native_fs_read_lines()),
        ("join", native_fs_join()),
    ]
}

fn native_fs_read() -> NativeFn {
    Arc::new(|args| {
        Box::pin(async move {
            let path = match require_string(&args, 0, "fs.read") {
                Ok(p) => p,
                Err(e) => return e,
            };

            match std::fs::read_to_string(&path) {
                Ok(content) => {
                    let mut map = HashMap::new();
                    map.insert("path".to_string(), DriftValue::String(Arc::new(path)));
                    map.insert(
                        "content".to_string(),
                        DriftValue::String(Arc::new(content)),
                    );
                    DriftValue::Object(map)
                }
                Err(e) => error_object(&format!("fs.read: failed to read '{}': {}", path, e)),
            }
        })
    })
}

fn native_fs_write() -> NativeFn {
    Arc::new(|args| {
        Box::pin(async move {
            let path = match require_string(&args, 0, "fs.write") {
                Ok(p) => p,
                Err(e) => return e,
            };
            let content = match require_string(&args, 1, "fs.write") {
                Ok(c) => c,
                Err(e) => return e,
            };

            let p = Path::new(&path);
            if let Some(parent) = p.parent()
                && let Err(e) = std::fs::create_dir_all(parent) {
                    return error_object(&format!(
                        "fs.write: failed to create parent directories for '{}': {}",
                        path, e
                    ));
            }

            match std::fs::write(&path, &content) {
                Ok(()) => {
                    let mut map = HashMap::new();
                    map.insert("path".to_string(), DriftValue::String(Arc::new(path)));
                    map.insert(
                        "bytesWritten".to_string(),
                        DriftValue::Number(content.len() as f64),
                    );
                    DriftValue::Object(map)
                }
                Err(e) => error_object(&format!("fs.write: failed to write '{}': {}", path, e)),
            }
        })
    })
}

fn native_fs_append() -> NativeFn {
    Arc::new(|args| {
        Box::pin(async move {
            let path = match require_string(&args, 0, "fs.append") {
                Ok(p) => p,
                Err(e) => return e,
            };
            let content = match require_string(&args, 1, "fs.append") {
                Ok(c) => c,
                Err(e) => return e,
            };

            let p = Path::new(&path);
            if let Some(parent) = p.parent()
                && let Err(e) = std::fs::create_dir_all(parent) {
                    return error_object(&format!(
                        "fs.append: failed to create parent directories for '{}': {}",
                        path, e
                    ));
            }

            match std::fs::OpenOptions::new().create(true).append(true).open(&path) {
                Ok(mut file) => {
                    use std::io::Write;
                    match file.write_all(content.as_bytes()) {
                        Ok(()) => {
                            let mut map = HashMap::new();
                            map.insert("path".to_string(), DriftValue::String(Arc::new(path)));
                            map.insert(
                                "bytesWritten".to_string(),
                                DriftValue::Number(content.len() as f64),
                            );
                            DriftValue::Object(map)
                        }
                        Err(e) => error_object(&format!(
                            "fs.append: failed to append to '{}': {}",
                            path, e
                        )),
                    }
                }
                Err(e) => error_object(&format!(
                    "fs.append: failed to open '{}': {}",
                    path, e
                )),
            }
        })
    })
}

fn native_fs_copy() -> NativeFn {
    Arc::new(|args| {
        Box::pin(async move {
            let src = match require_string(&args, 0, "fs.copy") {
                Ok(p) => p,
                Err(e) => return e,
            };
            let dst = match require_string(&args, 1, "fs.copy") {
                Ok(p) => p,
                Err(e) => return e,
            };

            let dst_path = Path::new(&dst);
            if let Some(parent) = dst_path.parent()
                && let Err(e) = std::fs::create_dir_all(parent) {
                    return error_object(&format!(
                        "fs.copy: failed to create parent directories for '{}': {}",
                        dst, e
                    ));
            }

            match std::fs::copy(&src, &dst) {
                Ok(bytes) => {
                    let mut map = HashMap::new();
                    map.insert("from".to_string(), DriftValue::String(Arc::new(src)));
                    map.insert("to".to_string(), DriftValue::String(Arc::new(dst)));
                    map.insert("bytesCopied".to_string(), DriftValue::Number(bytes as f64));
                    DriftValue::Object(map)
                }
                Err(e) => error_object(&format!(
                    "fs.copy: failed to copy '{}' to '{}': {}",
                    src, dst, e
                )),
            }
        })
    })
}

fn native_fs_move() -> NativeFn {
    Arc::new(|args| {
        Box::pin(async move {
            let src = match require_string(&args, 0, "fs.move") {
                Ok(p) => p,
                Err(e) => return e,
            };
            let dst = match require_string(&args, 1, "fs.move") {
                Ok(p) => p,
                Err(e) => return e,
            };

            let dst_path = Path::new(&dst);
            if let Some(parent) = dst_path.parent()
                && let Err(e) = std::fs::create_dir_all(parent) {
                    return error_object(&format!(
                        "fs.move: failed to create parent directories for '{}': {}",
                        dst, e
                    ));
            }

            match std::fs::rename(&src, &dst) {
                Ok(()) => {
                    let mut map = HashMap::new();
                    map.insert("from".to_string(), DriftValue::String(Arc::new(src)));
                    map.insert("to".to_string(), DriftValue::String(Arc::new(dst)));
                    map.insert("moved".to_string(), DriftValue::Bool(true));
                    DriftValue::Object(map)
                }
                Err(e) => error_object(&format!(
                    "fs.move: failed to move '{}' to '{}': {}",
                    src, dst, e
                )),
            }
        })
    })
}

fn native_fs_delete() -> NativeFn {
    Arc::new(|args| {
        Box::pin(async move {
            let path = match require_string(&args, 0, "fs.delete") {
                Ok(p) => p,
                Err(e) => return e,
            };

            let p = Path::new(&path);
            let result = if p.is_dir() {
                std::fs::remove_dir_all(p)
            } else {
                std::fs::remove_file(p)
            };

            match result {
                Ok(()) => {
                    let mut map = HashMap::new();
                    map.insert("path".to_string(), DriftValue::String(Arc::new(path)));
                    map.insert("deleted".to_string(), DriftValue::Bool(true));
                    DriftValue::Object(map)
                }
                Err(e) => {
                    error_object(&format!("fs.delete: failed to delete '{}': {}", path, e))
                }
            }
        })
    })
}

fn native_fs_exists() -> NativeFn {
    Arc::new(|args| {
        Box::pin(async move {
            let path = match require_string(&args, 0, "fs.exists") {
                Ok(p) => p,
                Err(e) => return e,
            };

            DriftValue::Bool(Path::new(&path).exists())
        })
    })
}

fn native_fs_info() -> NativeFn {
    Arc::new(|args| {
        Box::pin(async move {
            let path = match require_string(&args, 0, "fs.info") {
                Ok(p) => p,
                Err(e) => return e,
            };

            let p = Path::new(&path);
            let metadata = match p.metadata() {
                Ok(m) => m,
                Err(e) => {
                    return error_object(&format!(
                        "fs.info: failed to get metadata for '{}': {}",
                        path, e
                    ))
                }
            };

            let modified = metadata
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_secs());

            let mut map = HashMap::new();
            map.insert("path".to_string(), DriftValue::String(Arc::new(path)));
            map.insert("size".to_string(), DriftValue::Number(metadata.len() as f64));
            map.insert("isFile".to_string(), DriftValue::Bool(metadata.is_file()));
            map.insert("isDirectory".to_string(), DriftValue::Bool(metadata.is_dir()));
            map.insert(
                "isSymlink".to_string(),
                DriftValue::Bool(metadata.file_type().is_symlink()),
            );
            if let Some(m) = modified {
                map.insert("modified".to_string(), DriftValue::Number(m as f64));
            }
            DriftValue::Object(map)
        })
    })
}

fn native_fs_glob() -> NativeFn {
    Arc::new(|args| {
        Box::pin(async move {
            let pattern = match require_string(&args, 0, "fs.glob") {
                Ok(p) => p,
                Err(e) => return e,
            };

            let base_dir = match args.get(1) {
                Some(DriftValue::String(s)) => Some(s.to_string()),
                _ => None,
            };

            let full_pattern = match &base_dir {
                Some(dir) => {
                    let p = Path::new(dir).join(&pattern);
                    p.to_string_lossy().to_string()
                }
                None => pattern.clone(),
            };

            let mut entries = Vec::new();
            let paths: Vec<_> = glob::glob(&full_pattern)
                .unwrap_or_else(|e| {
                    eprintln!("fs.glob: invalid pattern '{}': {}", full_pattern, e);
                    glob::glob("").unwrap()
                })
                .filter_map(|r| r.ok())
                .collect();

            for entry in paths {
                let path_str = entry.to_string_lossy().to_string();
                entries.push(DriftValue::String(Arc::new(path_str)));
            }

            let mut map = HashMap::new();
            map.insert(
                "pattern".to_string(),
                DriftValue::String(Arc::new(pattern)),
            );
            map.insert("matches".to_string(), DriftValue::Array(entries.clone()));
            map.insert("count".to_string(), DriftValue::Number(entries.len() as f64));
            DriftValue::Object(map)
        })
    })
}

fn native_fs_grep() -> NativeFn {
    Arc::new(|args| {
        Box::pin(async move {
            let path = match require_string(&args, 0, "fs.grep") {
                Ok(p) => p,
                Err(e) => return e,
            };
            let pattern = match require_string(&args, 1, "fs.grep") {
                Ok(p) => p,
                Err(e) => return e,
            };

            let p = Path::new(&path);
            if !p.exists() {
                return error_object(&format!("fs.grep: path not found '{}'", path));
            }

            let matcher = match grep_regex::RegexMatcher::new(&pattern) {
                Ok(m) => m,
                Err(e) => {
                    return error_object(&format!(
                        "fs.grep: invalid pattern '{}': {}",
                        pattern, e
                    ))
                }
            };

            let mut all_file_matches: Vec<DriftValue> = Vec::new();

            let walker = ignore::WalkBuilder::new(p)
                .standard_filters(true)
                .git_global(true)
                .git_ignore(true)
                .git_exclude(true)
                .hidden(true)
                .parents(true)
                .build();

            for entry in walker.flatten() {
                if entry.file_type().map(|ft| ft.is_file()).unwrap_or(false) {
                    let file_path = entry.path();
                    let mut file_matches: Vec<DriftValue> = Vec::new();

                    let mut searcher = grep_searcher::Searcher::new();
                    let sink = grep_searcher::sinks::UTF8(|lnum, line| {
                        let mut m = HashMap::new();
                        m.insert(
                            "lineNumber".to_string(),
                            DriftValue::Number(lnum as f64),
                        );
                        m.insert(
                            "content".to_string(),
                            DriftValue::String(Arc::new(line.trim_end().to_string())),
                        );
                        file_matches.push(DriftValue::Object(m));
                        Ok(true)
                    });

                    if searcher.search_path(&matcher, file_path, sink).is_err() {
                        continue;
                    }

                    if !file_matches.is_empty() {
                        let mut file_map = HashMap::new();
                        file_map.insert(
                            "file".to_string(),
                            DriftValue::String(Arc::new(
                                file_path.to_string_lossy().to_string(),
                            )),
                        );
                        file_map.insert(
                            "matches".to_string(),
                            DriftValue::Array(file_matches),
                        );
                        all_file_matches.push(DriftValue::Object(file_map));
                    }
                }
            }

            let total_files = all_file_matches.len();
            let mut map = HashMap::new();
            map.insert("path".to_string(), DriftValue::String(Arc::new(path)));
            map.insert(
                "pattern".to_string(),
                DriftValue::String(Arc::new(pattern)),
            );
            map.insert("files".to_string(), DriftValue::Array(all_file_matches));
            map.insert(
                "totalFiles".to_string(),
                DriftValue::Number(total_files as f64),
            );
            DriftValue::Object(map)
        })
    })
}

fn native_fs_read_lines() -> NativeFn {
    Arc::new(|args| {
        Box::pin(async move {
            let path = match require_string(&args, 0, "fs.readLines") {
                Ok(p) => p,
                Err(e) => return e,
            };

            match std::fs::read_to_string(&path) {
                Ok(content) => {
                    let lines: Vec<DriftValue> = content
                        .lines()
                        .map(|line| DriftValue::String(Arc::new(line.to_string())))
                        .collect();
                    let total = lines.len() as i64;

                    // Resolve negative index to positive: -1 -> total-1, -5 -> total-5
                    let resolve = |n: i64| -> Option<usize> {
                        if n >= 0 {
                            Some((n as usize).min(total as usize))
                        } else {
                            let resolved = total + n;
                            if resolved < 0 { None } else { Some(resolved as usize) }
                        }
                    };

                    let sliced = match args.get(1).cloned() {
                        // fs.readLines(path, N) — first/last N lines
                        Some(DriftValue::Number(n)) if n.fract() == 0.0 => {
                            let n = n as i64;
                            if n >= 0 {
                                let end = resolve(n).unwrap_or(lines.len());
                                lines[..end.min(lines.len())].to_vec()
                            } else {
                                let start = resolve(n).unwrap_or(0);
                                lines[start..].to_vec()
                            }
                        }
                        // fs.readLines(path, [start, end]) — range slice
                        Some(DriftValue::Array(range)) => {
                            let parse_bound = |v: Option<&DriftValue>| -> Option<usize> {
                                match v {
                                    Some(DriftValue::Number(n)) if n.fract() == 0.0 => {
                                        resolve(*n as i64)
                                    }
                                    _ => None, // null or missing → unbound
                                }
                            };
                            let start = parse_bound(range.first()).unwrap_or(0);
                            let end = parse_bound(range.get(1));

                            match end {
                                Some(e) if e > start => lines[start..e.min(lines.len())].to_vec(),
                                None if start < lines.len() => lines[start..].to_vec(),
                                _ => vec![],
                            }
                        }
                        // fs.readLines(path) — all lines
                        _ => lines.clone(),
                    };

                    let mut map = HashMap::new();
                    map.insert("path".to_string(), DriftValue::String(Arc::new(path)));
                    map.insert("lines".to_string(), DriftValue::Array(sliced.clone()));
                    map.insert("count".to_string(), DriftValue::Number(sliced.len() as f64));
                    DriftValue::Object(map)
                }
                Err(e) => error_object(&format!(
                    "fs.readLines: failed to read '{}': {}",
                    path, e
                )),
            }
        })
    })
}

fn native_fs_join() -> NativeFn {
    Arc::new(|args| {
        Box::pin(async move {
            if args.is_empty() {
                return error_object("fs.join: expected at least 1 argument");
            }

            let mut path = std::path::PathBuf::new();
            for (i, arg) in args.iter().enumerate() {
                match arg {
                    DriftValue::String(s) => {
                        path.push(s.as_str());
                    }
                    other => {
                        return error_object(&format!(
                            "fs.join: argument {} must be a string, got {}",
                            i + 1,
                            other.type_name()
                        ));
                    }
                }
            }

            DriftValue::String(Arc::new(path.to_string_lossy().to_string()))
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use tempfile::{tempdir, NamedTempFile};

    async fn call_native(fn_: &NativeFn, args: Vec<DriftValue>) -> DriftValue {
        fn_(args).await
    }

    #[tokio::test]
    async fn test_fs_read_success() {
        let mut tmp = NamedTempFile::new().unwrap();
        write!(tmp, "hello world").unwrap();

        let result = call_native(
            &native_fs_read(),
            vec![DriftValue::String(Arc::new(tmp.path().to_str().unwrap().to_string()))],
        )
        .await;

        if let DriftValue::Object(map) = result {
            assert!(matches!(map.get("content"), Some(DriftValue::String(s)) if s.as_str() == "hello world"));
        } else {
            panic!("expected object, got {:?}", result);
        }
    }

    #[tokio::test]
    async fn test_fs_read_missing_path() {
        let result = call_native(&native_fs_read(), vec![]).await;
        if let DriftValue::Object(map) = result {
            assert!(map.get("error").is_some());
        } else {
            panic!("expected error object");
        }
    }

    #[tokio::test]
    async fn test_fs_read_nonexistent_file() {
        let result = call_native(
            &native_fs_read(),
            vec![DriftValue::String(Arc::new("/nonexistent/path.txt".to_string()))],
        )
        .await;
        if let DriftValue::Object(map) = result {
            assert!(map.get("error").is_some());
        } else {
            panic!("expected error object");
        }
    }

    #[tokio::test]
    async fn test_fs_write_success() {
        let dir = tempdir().unwrap();
        let file_path = dir.path().join("test.txt");

        let result = call_native(
            &native_fs_write(),
            vec![
                DriftValue::String(Arc::new(file_path.to_str().unwrap().to_string())),
                DriftValue::String(Arc::new("test content".to_string())),
            ],
        )
        .await;

        if let DriftValue::Object(map) = result {
            assert!(matches!(map.get("bytesWritten"), Some(DriftValue::Number(n)) if *n == 12.0));
        } else {
            panic!("expected object");
        }
        assert_eq!(std::fs::read_to_string(&file_path).unwrap(), "test content");
    }

    #[tokio::test]
    async fn test_fs_write_creates_parent_dirs() {
        let dir = tempdir().unwrap();
        let file_path = dir.path().join("sub/dir/deep/test.txt");

        let result = call_native(
            &native_fs_write(),
            vec![
                DriftValue::String(Arc::new(file_path.to_str().unwrap().to_string())),
                DriftValue::String(Arc::new("nested".to_string())),
            ],
        )
        .await;

        if let DriftValue::Object(map) = result {
            assert!(matches!(map.get("bytesWritten"), Some(DriftValue::Number(n)) if *n == 6.0));
        } else {
            panic!("expected object");
        }
        assert!(file_path.exists());
    }

    #[tokio::test]
    async fn test_fs_append_success() {
        let dir = tempdir().unwrap();
        let file_path = dir.path().join("append.txt");
        std::fs::write(&file_path, "first ").unwrap();

        let result = call_native(
            &native_fs_append(),
            vec![
                DriftValue::String(Arc::new(file_path.to_str().unwrap().to_string())),
                DriftValue::String(Arc::new("second".to_string())),
            ],
        )
        .await;

        if let DriftValue::Object(map) = result {
            assert!(matches!(map.get("bytesWritten"), Some(DriftValue::Number(n)) if *n == 6.0));
        } else {
            panic!("expected object");
        }
        assert_eq!(std::fs::read_to_string(&file_path).unwrap(), "first second");
    }

    #[tokio::test]
    async fn test_fs_copy_success() {
        let dir = tempdir().unwrap();
        let src = dir.path().join("src.txt");
        let dst = dir.path().join("dst.txt");
        std::fs::write(&src, "copy me").unwrap();

        let result = call_native(
            &native_fs_copy(),
            vec![
                DriftValue::String(Arc::new(src.to_str().unwrap().to_string())),
                DriftValue::String(Arc::new(dst.to_str().unwrap().to_string())),
            ],
        )
        .await;

        if let DriftValue::Object(map) = result {
            assert!(matches!(map.get("moved"), None));
            assert!(matches!(map.get("bytesCopied"), Some(DriftValue::Number(_))));
        } else {
            panic!("expected object");
        }
        assert_eq!(std::fs::read_to_string(&dst).unwrap(), "copy me");
    }

    #[tokio::test]
    async fn test_fs_move_success() {
        let dir = tempdir().unwrap();
        let src = dir.path().join("src.txt");
        let dst = dir.path().join("dst.txt");
        std::fs::write(&src, "move me").unwrap();

        let result = call_native(
            &native_fs_move(),
            vec![
                DriftValue::String(Arc::new(src.to_str().unwrap().to_string())),
                DriftValue::String(Arc::new(dst.to_str().unwrap().to_string())),
            ],
        )
        .await;

        if let DriftValue::Object(map) = result {
            assert!(matches!(map.get("moved"), Some(DriftValue::Bool(true))));
        } else {
            panic!("expected object");
        }
        assert!(!src.exists());
        assert_eq!(std::fs::read_to_string(&dst).unwrap(), "move me");
    }

    #[tokio::test]
    async fn test_fs_delete_file() {
        let dir = tempdir().unwrap();
        let file_path = dir.path().join("to_delete.txt");
        std::fs::write(&file_path, "delete me").unwrap();
        assert!(file_path.exists());

        let result = call_native(
            &native_fs_delete(),
            vec![DriftValue::String(Arc::new(file_path.to_str().unwrap().to_string()))],
        )
        .await;

        if let DriftValue::Object(map) = result {
            assert!(matches!(map.get("deleted"), Some(DriftValue::Bool(true))));
        } else {
            panic!("expected object");
        }
        assert!(!file_path.exists());
    }

    #[tokio::test]
    async fn test_fs_delete_directory() {
        let dir = tempdir().unwrap();
        let subdir = dir.path().join("subdir");
        std::fs::create_dir_all(&subdir).unwrap();
        std::fs::write(subdir.join("file.txt"), "content").unwrap();

        let result = call_native(
            &native_fs_delete(),
            vec![DriftValue::String(Arc::new(subdir.to_str().unwrap().to_string()))],
        )
        .await;

        if let DriftValue::Object(map) = result {
            assert!(matches!(map.get("deleted"), Some(DriftValue::Bool(true))));
        } else {
            panic!("expected object");
        }
        assert!(!subdir.exists());
    }

    #[tokio::test]
    async fn test_fs_delete_nonexistent() {
        let result = call_native(
            &native_fs_delete(),
            vec![DriftValue::String(Arc::new("/nonexistent/file.txt".to_string()))],
        )
        .await;
        if let DriftValue::Object(map) = result {
            assert!(map.get("error").is_some());
        } else {
            panic!("expected error object");
        }
    }

    #[tokio::test]
    async fn test_fs_exists_true() {
        let mut tmp = NamedTempFile::new().unwrap();
        write!(tmp, "exists").unwrap();

        let result = call_native(
            &native_fs_exists(),
            vec![DriftValue::String(Arc::new(tmp.path().to_str().unwrap().to_string()))],
        )
        .await;

        assert!(matches!(result, DriftValue::Bool(true)));
    }

    #[tokio::test]
    async fn test_fs_exists_false() {
        let result = call_native(
            &native_fs_exists(),
            vec![DriftValue::String(Arc::new("/nonexistent/path.txt".to_string()))],
        )
        .await;

        assert!(matches!(result, DriftValue::Bool(false)));
    }

    #[tokio::test]
    async fn test_fs_info_file() {
        let mut tmp = NamedTempFile::new().unwrap();
        write!(tmp, "hello world").unwrap();

        let result = call_native(
            &native_fs_info(),
            vec![DriftValue::String(Arc::new(tmp.path().to_str().unwrap().to_string()))],
        )
        .await;

        if let DriftValue::Object(map) = result {
            assert!(matches!(map.get("size"), Some(DriftValue::Number(n)) if *n == 11.0));
            assert!(matches!(map.get("isFile"), Some(DriftValue::Bool(true))));
            assert!(matches!(map.get("isDirectory"), Some(DriftValue::Bool(false))));
            assert!(map.contains_key("modified"));
        } else {
            panic!("expected object");
        }
    }

    #[tokio::test]
    async fn test_fs_info_nonexistent() {
        let result = call_native(
            &native_fs_info(),
            vec![DriftValue::String(Arc::new("/nonexistent".to_string()))],
        )
        .await;

        if let DriftValue::Object(map) = result {
            assert!(map.get("error").is_some());
        } else {
            panic!("expected error object");
        }
    }

    #[tokio::test]
    async fn test_fs_glob_success() {
        let dir = tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "a").unwrap();
        std::fs::write(dir.path().join("b.txt"), "b").unwrap();
        std::fs::write(dir.path().join("c.rs"), "c").unwrap();

        let pattern = format!("{}/*.txt", dir.path().to_str().unwrap());
        let result = call_native(
            &native_fs_glob(),
            vec![DriftValue::String(Arc::new(pattern))],
        )
        .await;

        if let DriftValue::Object(map) = result {
            assert!(matches!(map.get("count"), Some(DriftValue::Number(n)) if *n == 2.0));
        } else {
            panic!("expected object");
        }
    }

    #[tokio::test]
    async fn test_fs_read_lines_success() {
        let mut tmp = NamedTempFile::new().unwrap();
        writeln!(tmp, "first line").unwrap();
        writeln!(tmp, "second line").unwrap();
        writeln!(tmp, "third line").unwrap();

        let result = call_native(
            &native_fs_read_lines(),
            vec![DriftValue::String(Arc::new(tmp.path().to_str().unwrap().to_string()))],
        )
        .await;

        if let DriftValue::Object(map) = result {
            assert!(matches!(map.get("count"), Some(DriftValue::Number(n)) if *n == 3.0));
            if let Some(DriftValue::Array(lines)) = map.get("lines") {
                assert_eq!(lines.len(), 3);
            } else {
                panic!("expected lines array");
            }
        } else {
            panic!("expected object");
        }
    }

    #[tokio::test]
    async fn test_fs_read_lines_nonexistent() {
        let result = call_native(
            &native_fs_read_lines(),
            vec![DriftValue::String(Arc::new("/nonexistent.txt".to_string()))],
        )
        .await;

        if let DriftValue::Object(map) = result {
            assert!(map.get("error").is_some());
        } else {
            panic!("expected error object");
        }
    }

    #[tokio::test]
    async fn test_fs_read_lines_first_n() {
        let mut tmp = NamedTempFile::new().unwrap();
        for i in 1..=5 {
            writeln!(tmp, "line{}", i).unwrap();
        }

        let result = call_native(
            &native_fs_read_lines(),
            vec![
                DriftValue::String(Arc::new(tmp.path().to_str().unwrap().to_string())),
                DriftValue::Number(2.0),
            ],
        )
        .await;

        if let DriftValue::Object(map) = result {
            assert!(matches!(map.get("count"), Some(DriftValue::Number(n)) if *n == 2.0));
            if let Some(DriftValue::Array(lines)) = map.get("lines") {
                assert_eq!(lines.len(), 2);
                assert!(matches!(&lines[0], DriftValue::String(s) if s.as_str() == "line1"));
                assert!(matches!(&lines[1], DriftValue::String(s) if s.as_str() == "line2"));
            }
        }
    }

    #[tokio::test]
    async fn test_fs_read_lines_last_n() {
        let mut tmp = NamedTempFile::new().unwrap();
        for i in 1..=5 {
            writeln!(tmp, "line{}", i).unwrap();
        }

        let result = call_native(
            &native_fs_read_lines(),
            vec![
                DriftValue::String(Arc::new(tmp.path().to_str().unwrap().to_string())),
                DriftValue::Number(-2.0),
            ],
        )
        .await;

        if let DriftValue::Object(map) = result {
            assert!(matches!(map.get("count"), Some(DriftValue::Number(n)) if *n == 2.0));
            if let Some(DriftValue::Array(lines)) = map.get("lines") {
                assert_eq!(lines.len(), 2);
                assert!(matches!(&lines[0], DriftValue::String(s) if s.as_str() == "line4"));
                assert!(matches!(&lines[1], DriftValue::String(s) if s.as_str() == "line5"));
            }
        }
    }

    #[tokio::test]
    async fn test_fs_read_lines_range_array() {
        let mut tmp = NamedTempFile::new().unwrap();
        for i in 1..=5 {
            writeln!(tmp, "line{}", i).unwrap();
        }

        let result = call_native(
            &native_fs_read_lines(),
            vec![
                DriftValue::String(Arc::new(tmp.path().to_str().unwrap().to_string())),
                DriftValue::Array(vec![DriftValue::Number(1.0), DriftValue::Number(3.0)]),
            ],
        )
        .await;

        if let DriftValue::Object(map) = result {
            assert!(matches!(map.get("count"), Some(DriftValue::Number(n)) if *n == 2.0));
            if let Some(DriftValue::Array(lines)) = map.get("lines") {
                assert_eq!(lines.len(), 2);
                assert!(matches!(&lines[0], DriftValue::String(s) if s.as_str() == "line2"));
                assert!(matches!(&lines[1], DriftValue::String(s) if s.as_str() == "line3"));
            }
        }
    }

    #[tokio::test]
    async fn test_fs_read_lines_start_to_end() {
        let mut tmp = NamedTempFile::new().unwrap();
        for i in 1..=5 {
            writeln!(tmp, "line{}", i).unwrap();
        }

        let result = call_native(
            &native_fs_read_lines(),
            vec![
                DriftValue::String(Arc::new(tmp.path().to_str().unwrap().to_string())),
                DriftValue::Array(vec![DriftValue::Number(3.0), DriftValue::Null]),
            ],
        )
        .await;

        if let DriftValue::Object(map) = result {
            assert!(matches!(map.get("count"), Some(DriftValue::Number(n)) if *n == 2.0));
            if let Some(DriftValue::Array(lines)) = map.get("lines") {
                assert_eq!(lines.len(), 2);
                assert!(matches!(&lines[0], DriftValue::String(s) if s.as_str() == "line4"));
            }
        }
    }

    #[tokio::test]
    async fn test_fs_read_lines_negative_range() {
        let mut tmp = NamedTempFile::new().unwrap();
        for i in 1..=5 {
            writeln!(tmp, "line{}", i).unwrap();
        }

        // [-3, null] → last 3 lines
        let result = call_native(
            &native_fs_read_lines(),
            vec![
                DriftValue::String(Arc::new(tmp.path().to_str().unwrap().to_string())),
                DriftValue::Array(vec![DriftValue::Number(-3.0), DriftValue::Null]),
            ],
        )
        .await;

        if let DriftValue::Object(map) = result {
            assert!(matches!(map.get("count"), Some(DriftValue::Number(n)) if *n == 3.0));
            if let Some(DriftValue::Array(lines)) = map.get("lines") {
                assert_eq!(lines.len(), 3);
                assert!(matches!(&lines[0], DriftValue::String(s) if s.as_str() == "line3"));
            }
        }
    }

    #[tokio::test]
    async fn test_fs_grep_single_file() {
        let dir = tempdir().unwrap();
        let file_path = dir.path().join("test.txt");
        std::fs::write(&file_path, "hello world\nfoo bar\nhello again\n").unwrap();

        let result = call_native(
            &native_fs_grep(),
            vec![
                DriftValue::String(Arc::new(file_path.to_str().unwrap().to_string())),
                DriftValue::String(Arc::new("hello".to_string())),
            ],
        )
        .await;

        if let DriftValue::Object(map) = result {
            assert!(matches!(map.get("totalFiles"), Some(DriftValue::Number(n)) if *n >= 1.0));
        } else {
            panic!("expected object");
        }
    }

    #[tokio::test]
    async fn test_fs_grep_nonexistent_path() {
        let result = call_native(
            &native_fs_grep(),
            vec![
                DriftValue::String(Arc::new("/nonexistent/path".to_string())),
                DriftValue::String(Arc::new("pattern".to_string())),
            ],
        )
        .await;

        if let DriftValue::Object(map) = result {
            assert!(map.get("error").is_some());
        } else {
            panic!("expected error object");
        }
    }

    #[tokio::test]
    async fn test_fs_copy_nonexistent_src() {
        let dir = tempdir().unwrap();
        let dst = dir.path().join("dst.txt");

        let result = call_native(
            &native_fs_copy(),
            vec![
                DriftValue::String(Arc::new("/nonexistent/src.txt".to_string())),
                DriftValue::String(Arc::new(dst.to_str().unwrap().to_string())),
            ],
        )
        .await;

        if let DriftValue::Object(map) = result {
            assert!(map.get("error").is_some());
        } else {
            panic!("expected error object");
        }
    }

    #[tokio::test]
    async fn test_fs_move_nonexistent_src() {
        let dir = tempdir().unwrap();
        let dst = dir.path().join("dst.txt");

        let result = call_native(
            &native_fs_move(),
            vec![
                DriftValue::String(Arc::new("/nonexistent/src.txt".to_string())),
                DriftValue::String(Arc::new(dst.to_str().unwrap().to_string())),
            ],
        )
        .await;

        if let DriftValue::Object(map) = result {
            assert!(map.get("error").is_some());
        } else {
            panic!("expected error object");
        }
    }

    #[tokio::test]
    async fn test_fs_read_wrong_arg_type() {
        let result = call_native(
            &native_fs_read(),
            vec![DriftValue::Number(42.0)],
        )
        .await;

        if let DriftValue::Object(map) = result {
            assert!(map.get("error").is_some());
        } else {
            panic!("expected error object");
        }
    }

    #[tokio::test]
    async fn test_fs_write_missing_content() {
        let result = call_native(
            &native_fs_write(),
            vec![DriftValue::String(Arc::new("/tmp/test.txt".to_string()))],
        )
        .await;

        if let DriftValue::Object(map) = result {
            assert!(map.get("error").is_some());
        } else {
            panic!("expected error object");
        }
    }

    #[tokio::test]
    async fn test_fs_append_creates_new_file() {
        let dir = tempdir().unwrap();
        let file_path = dir.path().join("new_append.txt");
        assert!(!file_path.exists());

        let result = call_native(
            &native_fs_append(),
            vec![
                DriftValue::String(Arc::new(file_path.to_str().unwrap().to_string())),
                DriftValue::String(Arc::new("appended".to_string())),
            ],
        )
        .await;

        if let DriftValue::Object(map) = result {
            assert!(matches!(map.get("bytesWritten"), Some(DriftValue::Number(n)) if *n == 8.0));
        } else {
            panic!("expected object");
        }
        assert_eq!(std::fs::read_to_string(&file_path).unwrap(), "appended");
    }

    #[tokio::test]
    async fn test_fs_join_two_parts() {
        let result = call_native(
            &native_fs_join(),
            vec![
                DriftValue::String(Arc::new("/home/user".to_string())),
                DriftValue::String(Arc::new("file.txt".to_string())),
            ],
        )
        .await;

        if let DriftValue::String(s) = result {
            assert!(s.contains("file.txt"));
        } else {
            panic!("expected string, got {:?}", result);
        }
    }

    #[tokio::test]
    async fn test_fs_join_multiple_parts() {
        let result = call_native(
            &native_fs_join(),
            vec![
                DriftValue::String(Arc::new("/home".to_string())),
                DriftValue::String(Arc::new("user".to_string())),
                DriftValue::String(Arc::new("docs".to_string())),
                DriftValue::String(Arc::new("file.txt".to_string())),
            ],
        )
        .await;

        if let DriftValue::String(s) = result {
            let expected = std::path::Path::new("/home/user/docs/file.txt");
            assert_eq!(s.as_str(), expected.to_string_lossy());
        } else {
            panic!("expected string, got {:?}", result);
        }
    }

    #[tokio::test]
    async fn test_fs_join_empty_args() {
        let result = call_native(&native_fs_join(), vec![]).await;
        if let DriftValue::Object(map) = result {
            assert!(map.get("error").is_some());
        } else {
            panic!("expected error object");
        }
    }

    #[tokio::test]
    async fn test_fs_join_wrong_type() {
        let result = call_native(
            &native_fs_join(),
            vec![
                DriftValue::String(Arc::new("/tmp".to_string())),
                DriftValue::Number(42.0),
            ],
        )
        .await;
        if let DriftValue::Object(map) = result {
            assert!(map.get("error").is_some());
        } else {
            panic!("expected error object");
        }
    }
}
