use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub const MAX_ZULIP_MESSAGE_CHARS: usize = 9_000;

/// Global token bucket keeping outgoing Zulip API calls safely under the
/// configured requests-per-minute threshold (default 160 vs. Zulip's 200 limit).
#[derive(Debug)]
pub struct TokenBucket {
    capacity: f64,
    tokens: f64,
    refill_per_sec: f64,
    last_refill: Instant,
    paused_until: Option<Instant>,
}

impl TokenBucket {
    pub fn new(requests_per_min: u32, burst: u32, now: Instant) -> Self {
        let cap = burst.max(1) as f64;
        Self {
            capacity: cap,
            tokens: cap,
            refill_per_sec: requests_per_min.max(1) as f64 / 60.0,
            last_refill: now,
            paused_until: None,
        }
    }

    pub fn refill(&mut self, now: Instant) {
        if now <= self.last_refill {
            return;
        }
        let elapsed = now.duration_since(self.last_refill).as_secs_f64();
        self.tokens = (self.tokens + elapsed * self.refill_per_sec).min(self.capacity);
        self.last_refill = now;
    }

    pub fn try_acquire(&mut self, now: Instant) -> bool {
        if let Some(until) = self.paused_until
            && now < until
        {
            return false;
        }
        self.paused_until = None;
        self.refill(now);
        if self.tokens >= 1.0 {
            self.tokens -= 1.0;
            true
        } else {
            false
        }
    }

    /// Pause all outgoing requests after an HTTP 429 `retry-after`.
    pub fn pause_for(&mut self, duration: Duration, now: Instant) {
        let target = now + duration;
        self.paused_until = Some(match self.paused_until {
            Some(existing) if existing > target => existing,
            _ => target,
        });
    }
}

/// Outgoing delivery operation produced by the per-session batcher.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OutgoingOp {
    Send { topic: String, content: String },
    Update { message_id: u64, topic: String, content: String },
}

#[derive(Debug)]
struct SessionBuffer {
    text: String,
    dirty: bool,
    force_new_message: bool,
    last_message_id: Option<u64>,
    first_dirty_at: Option<Instant>,
}

impl SessionBuffer {
    fn new() -> Self {
        Self {
            text: String::new(),
            dirty: false,
            force_new_message: true,
            last_message_id: None,
            first_dirty_at: None,
        }
    }
}

/// Per-session message coalescer with edit-in-place streaming and global
/// rate-limit enforcement.
#[derive(Debug)]
pub struct SessionBatcher {
    flush_interval: Duration,
    bucket: Arc<Mutex<TokenBucket>>,
    sessions: HashMap<String, SessionBuffer>,
}

impl SessionBatcher {
    pub fn new(requests_per_min: u32, flush_interval: Duration, now: Instant) -> Self {
        Self {
            flush_interval,
            bucket: Arc::new(Mutex::new(TokenBucket::new(requests_per_min, 10, now))),
            sessions: HashMap::new(),
        }
    }

    pub(crate) fn for_account(&self) -> Self {
        Self {
            flush_interval: self.flush_interval,
            bucket: Arc::clone(&self.bucket),
            sessions: HashMap::new(),
        }
    }

    /// Append a streaming chunk to a session's buffer.
    pub fn push_chunk(&mut self, session_id: &str, chunk: &str, now: Instant) {
        let buf = self.sessions.entry(session_id.to_string()).or_insert_with(SessionBuffer::new);
        if buf.text.len() + chunk.len() > MAX_ZULIP_MESSAGE_CHARS && !buf.text.is_empty() {
            buf.force_new_message = true;
            buf.text.clear();
        }
        buf.text.push_str(chunk);
        buf.dirty = true;
        buf.first_dirty_at.get_or_insert(now);
    }

    /// Mark the end of an assistant turn so the next chunk starts a fresh message
    /// without re-sending previous turn text.
    pub fn end_turn(&mut self, session_id: &str) {
        if let Some(buf) = self.sessions.get_mut(session_id) {
            buf.text.clear();
            buf.dirty = false;
            buf.first_dirty_at = None;
            buf.last_message_id = None;
            buf.force_new_message = true;
        }
    }

    /// Record the Zulip message ID returned after sending a new message.
    pub fn record_message_id(&mut self, session_id: &str, message_id: u64) {
        if let Some(buf) = self.sessions.get_mut(session_id) {
            buf.last_message_id = Some(message_id);
            buf.force_new_message = false;
        }
    }

    /// Apply backoff after receiving HTTP 429 from Zulip.
    pub fn apply_retry_after(&mut self, retry_after: Duration, now: Instant) {
        self.bucket.lock().unwrap_or_else(|p| p.into_inner()).pause_for(retry_after, now);
    }

    /// Remove a session's buffer when unpiped.
    pub fn remove_session(&mut self, session_id: &str) {
        self.sessions.remove(session_id);
    }

    /// Drain due operations allowed by the global token bucket.
    pub fn drain_ready(&mut self, now: Instant, force: bool) -> Vec<OutgoingOp> {
        let mut ops = Vec::new();
        let keys: Vec<String> = self.sessions.keys().cloned().collect();
        for sid in keys {
            let is_due = {
                let Some(buf) = self.sessions.get(&sid) else {
                    continue;
                };
                if !buf.dirty || buf.text.is_empty() {
                    false
                } else if force {
                    true
                } else {
                    buf.first_dirty_at.is_some_and(|t| now.duration_since(t) >= self.flush_interval)
                }
            };
            if !is_due {
                continue;
            }
            if !self.bucket.lock().unwrap_or_else(|p| p.into_inner()).try_acquire(now) {
                break;
            }
            let Some(buf) = self.sessions.get_mut(&sid) else {
                continue;
            };
            let op = match (buf.last_message_id, buf.force_new_message) {
                (Some(message_id), false) => {
                    OutgoingOp::Update { message_id, topic: sid.clone(), content: buf.text.clone() }
                }
                _ => OutgoingOp::Send { topic: sid.clone(), content: buf.text.clone() },
            };
            buf.dirty = false;
            buf.first_dirty_at = None;
            ops.push(op);
        }
        ops
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accounts_share_backoff_but_keep_separate_buffers() {
        let now = Instant::now();
        let mut alice = SessionBatcher::new(160, Duration::from_secs(1), now);
        let mut bob = alice.for_account();
        alice.push_chunk("a", "first", now);
        bob.push_chunk("b", "second", now);
        alice.apply_retry_after(Duration::from_secs(2), now);
        assert!(bob.drain_ready(now, true).is_empty());
        let later = now + Duration::from_secs(3);
        assert_eq!(
            bob.drain_ready(later, true),
            vec![OutgoingOp::Send { topic: "b".into(), content: "second".into() }]
        );
        assert_eq!(alice.drain_ready(later, true).len(), 1);
    }

    #[test]
    fn coalesces_streaming_chunks_and_edits_in_place() {
        let t0 = Instant::now();
        let mut batcher = SessionBatcher::new(160, Duration::from_millis(1500), t0);
        let sid = "session-full-id-1";

        batcher.push_chunk(sid, "Hello ", t0);
        batcher.push_chunk(sid, "world", t0 + Duration::from_millis(200));

        // Not due yet
        assert!(batcher.drain_ready(t0 + Duration::from_millis(500), false).is_empty());

        // Due after 1500ms -> single Send
        let ops = batcher.drain_ready(t0 + Duration::from_millis(1600), false);
        assert_eq!(
            ops,
            vec![OutgoingOp::Send { topic: sid.to_string(), content: "Hello world".to_string() }]
        );

        batcher.record_message_id(sid, 42);
        batcher.push_chunk(sid, "!", t0 + Duration::from_millis(1700));
        let ops2 = batcher.drain_ready(t0 + Duration::from_millis(3300), false);
        assert_eq!(
            ops2,
            vec![OutgoingOp::Update {
                message_id: 42,
                topic: sid.to_string(),
                content: "Hello world!".to_string(),
            }]
        );
    }

    #[test]
    fn respects_429_retry_after_backoff() {
        let t0 = Instant::now();
        let mut batcher = SessionBatcher::new(160, Duration::from_millis(100), t0);
        batcher.push_chunk("s1", "hello", t0);
        batcher.apply_retry_after(Duration::from_secs(5), t0);

        assert!(batcher.drain_ready(t0 + Duration::from_secs(2), true).is_empty());
        let ops = batcher.drain_ready(t0 + Duration::from_secs(6), true);
        assert_eq!(ops.len(), 1);
    }
}
