//! File read caching for tool calls in conversation.
//!
//! Tracks `(path, mtime, start_line, end_line)` to avoid re-reading
//! unchanged files when a requested line range is already covered.
//!
//! Cache key is `(canonicalized_path, file_mtime)`. Cache value is the
//! merged line range. On hit, a synthetic JSON response is returned
//! with a hint message instead of re-reading the file.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::SystemTime;

struct CachedEntry {
    mtime: SystemTime,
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
        start_line: usize,
        end_line: usize,
    ) -> Option<serde_json::Value> {
        let canonical = path
            .canonicalize()
            .unwrap_or_else(|_| path.to_path_buf());
        let mut inner = self.inner.lock().unwrap();
        if let Some(entry) = inner.get(&canonical) {
            if entry.mtime != mtime {
                // File was modified — invalidate entry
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
    pub fn update(
        &self,
        path: PathBuf,
        mtime: SystemTime,
        path_str: String,
        start_line: usize,
        end_line: usize,
        total_lines: usize,
    ) {
        let canonical = path
            .canonicalize()
            .unwrap_or_else(|_| path);
        let mut inner = self.inner.lock().unwrap();
        if let Some(entry) = inner.get_mut(&canonical) {
            // Merge ranges if same mtime
            if entry.mtime == mtime {
                entry.cached_start_line = entry.cached_start_line.min(start_line);
                entry.cached_end_line = entry.cached_end_line.max(end_line);
                entry.total_lines = total_lines;
            } else {
                *entry = CachedEntry {
                    mtime,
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
        let canonical = path
            .canonicalize()
            .unwrap_or_else(|_| path.to_path_buf());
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
        (
            self.hits.load(Ordering::Relaxed),
            self.misses.load(Ordering::Relaxed),
        )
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

    #[test]
    fn test_cache_miss_new_file() {
        let cache = make_cache();
        let path = Path::new("/nonexistent/file.rs");
        let result = cache.try_serve(path, fake_mtime(100), 1, 10);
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
        cache.update(path.to_path_buf(), mtime, "/tmp/test.rs".into(), 1, 50, 100);
        let result = cache.try_serve(path, mtime, 1, 50);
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
        cache.update(path.to_path_buf(), mtime, "/tmp/test.rs".into(), 1, 50, 100);
        let result = cache.try_serve(path, mtime, 10, 20);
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
        cache.update(path.to_path_buf(), mtime, "/tmp/test.rs".into(), 1, 50, 100);
        // Partially overlapping range (extends beyond cached)
        let result = cache.try_serve(path, mtime, 40, 60);
        assert!(result.is_none());
    }

    #[test]
    fn test_cache_miss_different_mtime() {
        let cache = make_cache();
        let path = Path::new("/tmp/test.rs");
        cache.update(path.to_path_buf(), fake_mtime(100), "/tmp/test.rs".into(), 1, 50, 100);
        // Mtime changed → should be a miss
        let result = cache.try_serve(path, fake_mtime(200), 1, 50);
        assert!(result.is_none());
    }

    #[test]
    fn test_cache_extend_range() {
        let cache = make_cache();
        let path = Path::new("/tmp/test.rs");
        let mtime = fake_mtime(100);
        cache.update(path.to_path_buf(), mtime, "/tmp/test.rs".into(), 1, 50, 100);
        // Second read extends range
        cache.update(path.to_path_buf(), mtime, "/tmp/test.rs".into(), 1, 80, 100);
        // Now 1-80 is cached, so 60-70 should hit
        let result = cache.try_serve(path, mtime, 60, 70);
        assert!(result.is_some());
    }

    #[test]
    fn test_cache_clear() {
        let cache = make_cache();
        let path = Path::new("/tmp/test.rs");
        let mtime = fake_mtime(100);
        cache.update(path.to_path_buf(), mtime, "/tmp/test.rs".into(), 1, 50, 100);
        cache.clear();
        let result = cache.try_serve(path, mtime, 1, 10);
        assert!(result.is_none());
    }

    #[test]
    fn test_cache_different_file() {
        let cache = make_cache();
        let mtime = fake_mtime(100);
        cache.update(
            PathBuf::from("/tmp/a.rs"),
            mtime,
            "/tmp/a.rs".into(),
            1,
            10,
            20,
        );
        let result = cache.try_serve(Path::new("/tmp/b.rs"), mtime, 1, 10);
        assert!(result.is_none());
    }

    #[test]
    fn test_cache_invalidate() {
        let cache = make_cache();
        let path = Path::new("/tmp/test.rs");
        let mtime = fake_mtime(100);
        cache.update(path.to_path_buf(), mtime, "/tmp/test.rs".into(), 1, 50, 100);
        cache.invalidate(path);
        let result = cache.try_serve(path, mtime, 1, 10);
        assert!(result.is_none());
    }

    #[test]
    fn test_cache_hint_message_format() {
        let cache = make_cache();
        let path = Path::new("/tmp/test.rs");
        let mtime = fake_mtime(100);
        cache.update(path.to_path_buf(), mtime, "/tmp/test.rs".into(), 1, 50, 100);
        let result = cache.try_serve(path, mtime, 10, 20).unwrap();
        let content = result["content"].as_str().unwrap();
        assert!(content.contains("already read"));
        assert!(content.contains("/tmp/test.rs"));
        assert!(content.contains("1"));
        assert!(content.contains("50"));
        assert_eq!(result["total_lines"], 100);
        assert_eq!(result["cached"], true);
    }
}
