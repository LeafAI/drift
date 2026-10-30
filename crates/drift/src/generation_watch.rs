//! A generation timeout measures silence, not the time a model takes to finish.

use std::future::Future;
use std::time::Duration;

use drift_provider::StreamDelta;
use tokio::sync::mpsc;

pub(crate) async fn until_idle<T, F, Fut>(
    window: Duration,
    downstream: Option<&mpsc::UnboundedSender<StreamDelta>>,
    generate: F,
) -> Option<T>
where
    F: FnOnce(mpsc::UnboundedSender<StreamDelta>) -> Fut,
    Fut: Future<Output = T>,
{
    let (tx, mut rx) = mpsc::unbounded_channel();
    let generation = generate(tx);
    tokio::pin!(generation);
    let timer = tokio::time::sleep(window);
    tokio::pin!(timer);
    let mut channel_open = true;
    loop {
        tokio::select! {
            biased;
            result = &mut generation => {
                while let Ok(delta) = rx.try_recv() {
                    forward(downstream, delta);
                }
                return Some(result);
            }
            delta = rx.recv(), if channel_open => match delta {
                Some(delta) => {
                    timer.as_mut().reset(tokio::time::Instant::now() + window);
                    forward(downstream, delta);
                }
                None => channel_open = false,
            },
            () = &mut timer => return None,
        }
    }
}

fn forward(sink: Option<&mpsc::UnboundedSender<StreamDelta>>, delta: StreamDelta) {
    if let Some(sink) = sink
        && let Err(e) = sink.send(delta)
    {
        tracing::debug!("generation progress receiver disconnected: {e}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn progress_keeps_a_long_generation_alive_and_is_forwarded() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let result = until_idle(Duration::from_secs(3), Some(&tx), |progress| async move {
            for _ in 0..5 {
                tokio::time::sleep(Duration::from_secs(2)).await;
                progress.send(StreamDelta::Text("x".into())).unwrap();
            }
            42
        })
        .await;
        assert_eq!(result, Some(42));
        assert_eq!((0..5).filter_map(|_| rx.try_recv().ok()).count(), 5);
    }

    #[tokio::test(start_paused = true)]
    async fn tool_argument_activity_alone_keeps_a_long_generation_alive() {
        let result = until_idle(Duration::from_secs(3), None, |progress| async move {
            for _ in 0..10 {
                tokio::time::sleep(Duration::from_secs(2)).await;
                progress.send(StreamDelta::Activity).unwrap();
            }
            7
        })
        .await;
        assert_eq!(result, Some(7));
    }

    #[tokio::test(start_paused = true)]
    async fn silence_is_cancelled_even_after_some_progress() {
        let result = until_idle(Duration::from_secs(3), None, |progress| async move {
            progress.send(StreamDelta::Text("x".into())).unwrap();
            tokio::time::sleep(Duration::from_secs(10)).await;
            42
        })
        .await;
        assert_eq!(result, None);
    }

    #[tokio::test(start_paused = true)]
    async fn closing_the_progress_channel_does_not_disable_the_timeout() {
        let result = until_idle(Duration::from_secs(3), None, |progress| async move {
            drop(progress);
            tokio::time::sleep(Duration::from_secs(10)).await;
            42
        })
        .await;
        assert_eq!(result, None);
    }
}
