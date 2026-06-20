//! File read caching for tool calls in conversation.
//!
//! Tracks `(path, mtime, len, start_line, end_line)` to avoid re-reading
//! unchanged files when a requested line range is already covered.
//!
//! Validity is keyed on `(mtime, len)`: a same-second edit that restores an
//! identical mtime is still caught when the file's byte length changes. The
//! map key is the absolutized path **without** resolving symlinks (via
//! [`std::path::absolute`]), so swapping a symlink target is detected by the
//! `(mtime, len)` check rather than silently masked by `canonicalize`.
//! On hit, a synthetic JSON response is returned with a hint message instead
//! of re-reading the file.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::SystemTime;

/// Absolutizes a path without resolving symlinks or touching the filesystem,
/// falling back to the path as given when absolutization fails.
fn cache_key(path: &Path) -> PathBuf {
    std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf())
}

struct CachedEntry {
    mtime: SystemTime,
    len: u64,
    cached_start_line: usize,
    cached_end_line: usize,
    total_lines: usize,
    path_str: String,
}

/// Thread-safe file read cache for `file_read` tool calls.
///
/// Uses `std::sync::Mutex` (not tokio) because the cache is accessed
/// from synchronous `ToolFn` closures in `parse_tools`.
pub struct FileReadCache {
    inner: Mutex<HashMap<PathBuf, CachedEntry>>,
    hits: AtomicU64,
    misses: AtomicU64,
}

impl FileReadCache {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(HashMap::new()),
            hits: AtomicU64::new(0),
            misses: AtomicU64::new(0),
        }
    }

    /// Attempt to serve a file read request from cache.
    ///
    /// Returns `Some(synthetic_json)` on hit, `None` on miss (or if the
    /// file's mtime changed since the cache entry was written).
    pub fn try_serve(
        &self,
        path: &Path,
        mtime: SystemTime,
        len: u64,
        start_line: usize,
        end_line: usize,
    ) -> Option<serde_json::Value> {
        let canonical = cache_key(path);
        let mut inner = self.inner.lock().unwrap();
        if let Some(entry) = inner.get(&canonical) {
            if entry.mtime != mtime || entry.len != len {
                // File was modified (mtime or size changed) — invalidate entry
                inner.remove(&canonical);
                self.misses.fetch_add(1, Ordering::Relaxed);
                return None;
            }
            if start_line >= entry.cached_start_line && end_line <= entry.cached_end_line {
                self.hits.fetch_add(1, Ordering::Relaxed);
                return Some(serde_json::json!({
                    "path": entry.path_str,
                    "content": format!(
                        "Lines {}~{} of {} are already read and file hasn't changed. Previously read lines {}~{}.",
                        start_line, end_line, entry.path_str,
                        entry.cached_start_line, entry.cached_end_line
                    ),
                    "total_lines": entry.total_lines,
                    "start_line": start_line,
                    "end_line": end_line,
                    "cached": true
                }));
            }
        }
        self.misses.fetch_add(1, Ordering::Relaxed);
        None
    }

    /// Record a successful file read, extending or inserting a cache entry.
    #[allow(clippy::too_many_arguments)]
    pub fn update(
        &self,
        path: PathBuf,
        mtime: SystemTime,
        len: u64,
        path_str: String,
        start_line: usize,
        end_line: usize,
        total_lines: usize,
    ) {
        let canonical = cache_key(&path);
        let mut inner = self.inner.lock().unwrap();
        if let Some(entry) = inner.get_mut(&canonical) {
            // Merge ranges only when the file is unchanged (same mtime and size)
            if entry.mtime == mtime && entry.len == len {
                entry.cached_start_line = entry.cached_start_line.min(start_line);
                entry.cached_end_line = entry.cached_end_line.max(end_line);
                entry.total_lines = total_lines;
            } else {
                *entry = CachedEntry {
                    mtime,
                    len,
                    cached_start_line: start_line,
                    cached_end_line: end_line,
                    total_lines,
                    path_str,
                };
            }
        } else {
            inner.insert(
                canonical,
                CachedEntry {
                    mtime,
                    len,
                    cached_start_line: start_line,
                    cached_end_line: end_line,
                    total_lines,
                    path_str,
                },
            );
        }
    }

    /// Invalidate a specific path from the cache.
    pub fn invalidate(&self, path: &Path) {
        let canonical = cache_key(path);
        let mut inner = self.inner.lock().unwrap();
        inner.remove(&canonical);
    }

    /// Clear all cache entries.
    pub fn clear(&self) {
        let mut inner = self.inner.lock().unwrap();
        inner.clear();
    }

    /// Return (hits, misses) counters.
    pub fn stats(&self) -> (u64, u64) {
        (self.hits.load(Ordering::Relaxed), self.misses.load(Ordering::Relaxed))
    }
}

impl Default for FileReadCache {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_cache() -> FileReadCache {
        FileReadCache::new()
    }

    fn fake_mtime(secs: u64) -> SystemTime {
        std::time::UNIX_EPOCH + std::time::Duration::from_secs(secs)
    }

    /// Fixed byte length used across cache tests where size isn't the variable.
    const LEN: u64 = 1000;

    #[test]
    fn test_cache_miss_new_file() {
        let cache = make_cache();
        let path = Path::new("/nonexistent/file.rs");
        let result = cache.try_serve(path, fake_mtime(100), LEN, 1, 10);
        assert!(result.is_none());
        let (hits, misses) = cache.stats();
        assert_eq!(hits, 0);
        assert_eq!(misses, 1);
    }

    #[test]
    fn test_cache_hit_same_range() {
        let cache = make_cache();
        let path = Path::new("/tmp/test.rs");
        let mtime = fake_mtime(100);
        cache.update(path.to_path_buf(), mtime, LEN, "/tmp/test.rs".into(), 1, 50, 100);
        let result = cache.try_serve(path, mtime, LEN, 1, 50);
        assert!(result.is_some());
        let json = result.unwrap();
        assert_eq!(json["cached"], true);
        assert_eq!(json["start_line"], 1);
        assert_eq!(json["end_line"], 50);
        assert!(json["content"].as_str().unwrap().contains("already read"));
    }

    #[test]
    fn test_cache_hit_sub_range() {
        let cache = make_cache();
        let path = Path::new("/tmp/test.rs");
        let mtime = fake_mtime(100);
        cache.update(path.to_path_buf(), mtime, LEN, "/tmp/test.rs".into(), 1, 50, 100);
        let result = cache.try_serve(path, mtime, LEN, 10, 20);
        assert!(result.is_some());
        let json = result.unwrap();
        assert_eq!(json["cached"], true);
        assert_eq!(json["start_line"], 10);
        assert_eq!(json["end_line"], 20);
    }

    #[test]
    fn test_cache_miss_partial_overlap() {
        let cache = make_cache();
        let path = Path::new("/tmp/test.rs");
        let mtime = fake_mtime(100);
        cache.update(path.to_path_buf(), mtime, LEN, "/tmp/test.rs".into(), 1, 50, 100);
        // Partially overlapping range (extends beyond cached)
        let result = cache.try_serve(path, mtime, LEN, 40, 60);
        assert!(result.is_none());
    }

    #[test]
    fn test_cache_miss_different_mtime() {
        let cache = make_cache();
        let path = Path::new("/tmp/test.rs");
        cache.update(path.to_path_buf(), fake_mtime(100), LEN, "/tmp/test.rs".into(), 1, 50, 100);
        // Mtime changed → should be a miss
        let result = cache.try_serve(path, fake_mtime(200), LEN, 1, 50);
        assert!(result.is_none());
    }

    #[test]
    fn test_cache_miss_different_len_same_mtime() {
        let cache = make_cache();
        let path = Path::new("/tmp/test.rs");
        let mtime = fake_mtime(100);
        // Same-second edit that restores identical mtime but changes file size.
        cache.update(path.to_path_buf(), mtime, LEN, "/tmp/test.rs".into(), 1, 50, 100);
        let result = cache.try_serve(path, mtime, LEN + 1, 1, 50);
        assert!(result.is_none(), "a size change must invalidate even when mtime is unchanged");
    }

    #[test]
    fn test_cache_extend_range() {
        let cache = make_cache();
        let path = Path::new("/tmp/test.rs");
        let mtime = fake_mtime(100);
        cache.update(path.to_path_buf(), mtime, LEN, "/tmp/test.rs".into(), 1, 50, 100);
        // Second read extends range
        cache.update(path.to_path_buf(), mtime, LEN, "/tmp/test.rs".into(), 1, 80, 100);
        // Now 1-80 is cached, so 60-70 should hit
        let result = cache.try_serve(path, mtime, LEN, 60, 70);
        assert!(result.is_some());
    }

    #[test]
    fn test_cache_clear() {
        let cache = make_cache();
        let path = Path::new("/tmp/test.rs");
        let mtime = fake_mtime(100);
        cache.update(path.to_path_buf(), mtime, LEN, "/tmp/test.rs".into(), 1, 50, 100);
        cache.clear();
        let result = cache.try_serve(path, mtime, LEN, 1, 10);
        assert!(result.is_none());
    }

    #[test]
    fn test_cache_different_file() {
        let cache = make_cache();
        let mtime = fake_mtime(100);
        cache.update(PathBuf::from("/tmp/a.rs"), mtime, LEN, "/tmp/a.rs".into(), 1, 10, 20);
        let result = cache.try_serve(Path::new("/tmp/b.rs"), mtime, LEN, 1, 10);
        assert!(result.is_none());
    }

    #[test]
    fn test_cache_invalidate() {
        let cache = make_cache();
        let path = Path::new("/tmp/test.rs");
        let mtime = fake_mtime(100);
        cache.update(path.to_path_buf(), mtime, LEN, "/tmp/test.rs".into(), 1, 50, 100);
        cache.invalidate(path);
        let result = cache.try_serve(path, mtime, LEN, 1, 10);
        assert!(result.is_none());
    }

    #[test]
    fn test_cache_hint_message_format() {
        let cache = make_cache();
        let path = Path::new("/tmp/test.rs");
        let mtime = fake_mtime(100);
        cache.update(path.to_path_buf(), mtime, LEN, "/tmp/test.rs".into(), 1, 50, 100);
        let result = cache.try_serve(path, mtime, LEN, 10, 20).unwrap();
        let content = result["content"].as_str().unwrap();
        assert!(content.contains("already read"));
        assert!(content.contains("/tmp/test.rs"));
        assert!(content.contains("1"));
        assert!(content.contains("50"));
        assert_eq!(result["total_lines"], 100);
        assert_eq!(result["cached"], true);
    }
}
