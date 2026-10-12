//! Moving lines between two line endpoints through a bounded queue.
//!
//! This is where "a stalled peer must not make us buffer without limit" is enforced, without
//! punishing a peer that is merely slower than the source.
//!
//! A reader task pushes each line into a queue of [`QUEUE_FRAMES`] and WAITS when it is full
//! (backpressure: the source is simply read more slowly, so memory is bounded by the queue). A
//! writer task drains the queue into the destination, each write bounded by a timeout. A burst -
//! a session replay, a large tool result - therefore passes through intact however fast the source
//! is, as long as the destination keeps making progress.
//!
//! The destination is cut off only when it makes no progress: one write that does not complete
//! within the write timeout ([`PumpEnd::Stalled`]), or no room appearing in a full queue for that
//! long ([`PumpEnd::Overflow`]). Either way the connection is dropped, not buffered.

use std::time::Duration;

use drift_core::agent_link::{LineSink, LineStream};
use futures::{SinkExt, StreamExt};
use tokio::sync::mpsc;
use tokio::time::timeout;

use crate::protocol::{LinkTimings, QUEUE_FRAMES};

/// How a pump ended.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum PumpEnd {
    /// The source finished and everything it sent was delivered.
    Closed,
    /// The destination made no progress while the queue stayed full.
    Overflow,
    /// A single write to the destination did not complete in time.
    Stalled,
    /// Reading from the source failed (the peer that feeds this pump went away or broke).
    SourceFailed(String),
    /// Writing to the destination failed (the peer this pump feeds went away or broke).
    SinkFailed(String),
}

impl PumpEnd {
    pub(crate) fn into_result(self, what: &str) -> Result<(), String> {
        match self {
            Self::Closed => Ok(()),
            Self::Overflow => Err(format!(
                "{what}: the receiver stopped draining a full queue of {QUEUE_FRAMES} frames"
            )),
            Self::Stalled => Err(format!("{what}: the receiver stopped accepting data")),
            Self::SourceFailed(e) | Self::SinkFailed(e) => Err(format!("{what}: {e}")),
        }
    }
}

/// Copies every line from `from` to `to`. Closes `to` politely once `from` ends and the queue has
/// drained; on any other ending `to` is dropped as is.
pub(crate) async fn pump(mut from: LineStream, mut to: LineSink, t: LinkTimings) -> PumpEnd {
    let (tx, mut rx) = mpsc::channel::<String>(QUEUE_FRAMES);
    let write_timeout = t.write_timeout;
    let mut writer = tokio::spawn(async move {
        while let Some(line) = rx.recv().await {
            match timeout(write_timeout, to.send(line)).await {
                Ok(Ok(())) => {}
                Ok(Err(e)) => return PumpEnd::SinkFailed(e.to_string()),
                Err(_) => return PumpEnd::Stalled,
            }
        }
        // The source ended and everything queued has been written: say goodbye properly, so the
        // peer can tell a finished conversation from a broken connection.
        let _ = timeout(write_timeout, to.close()).await;
        PumpEnd::Closed
    });

    loop {
        tokio::select! {
            biased;
            // The writer ended first (stalled or failed): nothing more can be delivered.
            ended = &mut writer => return ended.unwrap_or_else(|e| PumpEnd::SinkFailed(e.to_string())),
            item = from.next() => match item {
                None => break,
                Some(Err(e)) => {
                    writer.abort();
                    return PumpEnd::SourceFailed(e.to_string());
                }
                Some(Ok(line)) => {
                    // Wait for room - but not forever: a queue that stays full means the
                    // destination is not draining it.
                    match timeout(write_timeout, tx.send(line)).await {
                        Ok(Ok(())) => {}
                        Ok(Err(_)) => {
                            // The writer is gone; its own result says why.
                            return writer.await.unwrap_or_else(|e| PumpEnd::SinkFailed(e.to_string()));
                        }
                        Err(_) => {
                            writer.abort();
                            return PumpEnd::Overflow;
                        }
                    }
                }
            },
        }
    }
    drop(tx);
    // Let the writer finish what was queued, but not forever.
    let drain_budget = write_timeout.saturating_mul(2).max(Duration::from_millis(50));
    match timeout(drain_budget, &mut writer).await {
        Ok(ended) => ended.unwrap_or_else(|e| PumpEnd::SinkFailed(e.to_string())),
        Err(_) => {
            writer.abort();
            PumpEnd::Stalled
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::stream;
    use std::sync::{Arc, Mutex};

    fn timings(write_ms: u64) -> LinkTimings {
        LinkTimings { write_timeout: Duration::from_millis(write_ms), ..Default::default() }
    }

    fn lines(items: Vec<String>) -> LineStream {
        Box::pin(stream::iter(items.into_iter().map(Ok)))
    }

    type Recorded = (LineSink, Arc<Mutex<Vec<String>>>, Arc<Mutex<bool>>);

    /// A sink that records what it is given and whether it was closed.
    fn recording() -> Recorded {
        let got = Arc::new(Mutex::new(Vec::new()));
        let closed = Arc::new(Mutex::new(false));
        let g = got.clone();
        let sink = futures::sink::unfold((), move |(), line: String| {
            let g = g.clone();
            async move {
                g.lock().unwrap().push(line);
                Ok::<_, std::io::Error>(())
            }
        });
        // `unfold` has no close hook, so wrap it to observe close.
        struct Watch<S>(S, Arc<Mutex<bool>>);
        impl<S: futures::Sink<String, Error = std::io::Error> + Unpin> futures::Sink<String> for Watch<S> {
            type Error = std::io::Error;
            fn poll_ready(
                mut self: std::pin::Pin<&mut Self>,
                cx: &mut std::task::Context<'_>,
            ) -> std::task::Poll<Result<(), Self::Error>> {
                std::pin::Pin::new(&mut self.0).poll_ready(cx)
            }
            fn start_send(
                mut self: std::pin::Pin<&mut Self>,
                item: String,
            ) -> Result<(), Self::Error> {
                std::pin::Pin::new(&mut self.0).start_send(item)
            }
            fn poll_flush(
                mut self: std::pin::Pin<&mut Self>,
                cx: &mut std::task::Context<'_>,
            ) -> std::task::Poll<Result<(), Self::Error>> {
                std::pin::Pin::new(&mut self.0).poll_flush(cx)
            }
            fn poll_close(
                mut self: std::pin::Pin<&mut Self>,
                cx: &mut std::task::Context<'_>,
            ) -> std::task::Poll<Result<(), Self::Error>> {
                *self.1.lock().unwrap() = true;
                std::pin::Pin::new(&mut self.0).poll_close(cx)
            }
        }
        (Box::pin(Watch(Box::pin(sink), closed.clone())), got, closed)
    }

    /// A sink whose every write waits forever: a peer that stopped reading.
    fn stalled() -> LineSink {
        Box::pin(futures::sink::unfold((), |(), _line: String| async {
            futures::future::pending::<()>().await;
            Ok::<_, std::io::Error>(())
        }))
    }

    #[tokio::test]
    async fn every_line_arrives_in_order_and_the_destination_is_closed_politely() {
        let (sink, got, closed) = recording();
        let input: Vec<String> = (0..1000).map(|i| format!("line {i}")).collect();
        assert_eq!(pump(lines(input.clone()), sink, timings(1000)).await, PumpEnd::Closed);
        assert_eq!(*got.lock().unwrap(), input);
        assert!(*closed.lock().unwrap(), "the destination must be closed once the source ends");
    }

    #[tokio::test]
    async fn a_slow_destination_that_still_makes_progress_loses_nothing() {
        // Slower than the source but within the write timeout: queueing absorbs it, no frame is lost.
        let got = Arc::new(Mutex::new(Vec::new()));
        let g = got.clone();
        let sink: LineSink = Box::pin(futures::sink::unfold((), move |(), line: String| {
            let g = g.clone();
            async move {
                tokio::time::sleep(Duration::from_millis(2)).await;
                g.lock().unwrap().push(line);
                Ok::<_, std::io::Error>(())
            }
        }));
        let input: Vec<String> = (0..200).map(|i| i.to_string()).collect();
        assert_eq!(pump(lines(input.clone()), sink, timings(1000)).await, PumpEnd::Closed);
        assert_eq!(*got.lock().unwrap(), input);
    }

    #[tokio::test]
    async fn a_burst_far_larger_than_the_queue_passes_intact_to_a_destination_that_keeps_up() {
        // The case the first version got wrong: an instant source of many times the queue size
        // (a session replay) must not be mistaken for a slow receiver.
        let input: Vec<String> = (0..QUEUE_FRAMES * 40).map(|i| format!("frame {i}")).collect();
        let (sink, got, _) = recording();
        assert_eq!(pump(lines(input.clone()), sink, timings(2000)).await, PumpEnd::Closed);
        assert_eq!(got.lock().unwrap().len(), input.len());
        assert_eq!(*got.lock().unwrap(), input, "in order, none lost");
    }

    #[tokio::test]
    async fn a_destination_that_makes_no_progress_is_cut_off_with_a_full_queue() {
        // The destination accepts nothing; the queue fills; no room appears within the timeout.
        let input: Vec<String> = (0..QUEUE_FRAMES * 4).map(|i| i.to_string()).collect();
        let end = pump(lines(input), stalled(), timings(120)).await;
        assert!(matches!(end, PumpEnd::Overflow | PumpEnd::Stalled), "{end:?}");
    }

    #[tokio::test]
    async fn memory_stays_bounded_while_a_stalled_destination_is_being_cut_off() {
        // The source counts how many lines were pulled from it. With a stalled destination the
        // pump may pull at most one in flight plus a full queue plus the one it is waiting to
        // enqueue - never the whole (huge) input.
        let pulled = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let p = pulled.clone();
        let src: LineStream = Box::pin(stream::iter(0..10_000usize).map(move |i| {
            p.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(i.to_string())
        }));
        let end = pump(src, stalled(), timings(100)).await;
        assert!(matches!(end, PumpEnd::Overflow | PumpEnd::Stalled), "{end:?}");
        let n = pulled.load(std::sync::atomic::Ordering::SeqCst);
        assert!(
            n <= QUEUE_FRAMES + 3,
            "pulled {n} lines from the source; the bound is {QUEUE_FRAMES} + a few"
        );
    }

    #[tokio::test]
    async fn one_write_that_takes_too_long_counts_as_a_stall() {
        let end = pump(lines(vec!["only one".into()]), stalled(), timings(80)).await;
        assert_eq!(end, PumpEnd::Stalled);
    }

    #[tokio::test]
    async fn a_failing_source_aborts_with_its_error_and_does_not_pretend_to_finish() {
        let src: LineStream = Box::pin(stream::iter(vec![
            Ok("a".to_string()),
            Err(std::io::Error::other("connection reset")),
        ]));
        let (sink, _, closed) = recording();
        let end = pump(src, sink, timings(1000)).await;
        assert!(
            matches!(&end, PumpEnd::SourceFailed(m) if m.contains("connection reset")),
            "{end:?}"
        );
        assert!(
            !*closed.lock().unwrap(),
            "an errored connection is not closed as if it had finished"
        );
    }

    #[tokio::test]
    async fn a_failing_destination_is_reported() {
        let sink: LineSink = Box::pin(futures::sink::unfold((), |(), _l: String| async {
            Err::<(), _>(std::io::Error::other("broken pipe"))
        }));
        let end = pump(lines((0..10).map(|i| i.to_string()).collect()), sink, timings(1000)).await;
        assert!(matches!(&end, PumpEnd::SinkFailed(m) if m.contains("broken pipe")), "{end:?}");
    }
}
