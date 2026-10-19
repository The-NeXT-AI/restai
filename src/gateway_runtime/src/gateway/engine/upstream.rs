//! Bounded HTTP/1 + HTTP/2 tail consumption, with no queue or foreground wait.
use super::limits::Resources;
use bytes::Bytes;
use futures_util::{Stream, StreamExt};
use std::{
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
    time::Duration,
};

pub(super) fn recycle(
    resources: &Arc<Resources>,
    mut stream: impl Stream<Item = std::result::Result<Bytes, reqwest::Error>> + Send + Unpin + 'static,
    version: http::Version,
    timeout_ms: u64,
    max_bytes: usize,
) {
    if resources.tasks.stop.is_cancelled() {
        return;
    }
    if !matches!(version, http::Version::HTTP_11 | http::Version::HTTP_2) {
        return;
    }
    let mut bytes = 0usize;
    if version == http::Version::HTTP_2 {
        // Protocol completion can precede HTTP END_STREAM. Dropping immediately
        // causes avoidable CANCEL resets and leaves tiny tail frames unconsumed.
        // Consume only already-ready tail frames; never wait in the foreground.
        // Bound polls as well as bytes (zero-length frames must not spin forever).
        let mut context = Context::from_waker(futures_util::task::noop_waker_ref());
        for _ in 0..8 {
            match Pin::new(&mut stream).poll_next(&mut context) {
                Poll::Ready(Some(Ok(chunk))) => {
                    bytes = bytes.saturating_add(chunk.len());
                    if bytes > max_bytes {
                        return;
                    }
                }
                Poll::Ready(None | Some(Err(_))) => return,
                Poll::Pending => break,
            }
        }
    }
    let Ok(permit) = resources.drains.clone().try_acquire_owned() else {
        return;
    };
    let activity = resources
        .tasks
        .enter(crate::integrations::tasks::Kind::Drain);
    let stop = resources.tasks.stop.clone();
    tokio::spawn(async move {
        let _activity = activity;
        let _permit = permit;
        tokio::select! {
        _ = stop.cancelled() => {},
        _ = tokio::time::timeout(Duration::from_millis(timeout_ms), async move {
            futures_util::pin_mut!(stream);
            let mut frames = 0usize;
            while let Some(chunk) = stream.next().await {
                frames += 1;
                if frames > 1024 { return; }
                let Ok(chunk) = chunk else {
                    return;
                };
                bytes = bytes.saturating_add(chunk.len());
                if bytes > max_bytes {
                    return;
                }
            }
        })
        => {},
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    #[tokio::test]
    async fn drain_timeout_and_saturation_are_bounded_for_both_versions() {
        let resources = crate::native::resources(&Config {
            max_inflight: 1,
            ..Config::default()
        });
        recycle(
            &resources,
            futures_util::stream::pending(),
            http::Version::HTTP_11,
            20,
            100,
        );
        assert_eq!(resources.drains.available_permits(), 0);
        // Full capacity must not create a queued task.
        recycle(
            &resources,
            futures_util::stream::pending(),
            http::Version::HTTP_11,
            1000,
            100,
        );
        tokio::time::sleep(Duration::from_millis(60)).await;
        assert_eq!(resources.drains.available_permits(), 1);
        recycle(
            &resources,
            futures_util::stream::pending(),
            http::Version::HTTP_2,
            20,
            100,
        );
        assert_eq!(resources.drains.available_permits(), 0);
        tokio::time::sleep(Duration::from_millis(60)).await;
        assert_eq!(resources.drains.available_permits(), 1);
    }
    #[tokio::test]
    async fn ready_h2_tail_finishes_without_a_background_task_even_at_capacity() {
        let resources = crate::native::resources(&Config {
            max_inflight: 1,
            ..Config::default()
        });
        let _permit = resources.drains.clone().acquire_owned().await.unwrap();
        let polled = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let seen = polled.clone();
        let stream = futures_util::stream::iter([Ok(Bytes::new())]).inspect(move |_| {
            seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        });
        recycle(&resources, stream, http::Version::HTTP_2, 1000, 100);
        assert_eq!(polled.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(resources.tasks.status().upstream_drains, 0);
    }

    #[tokio::test]
    async fn empty_h2_tail_has_a_foreground_poll_limit() {
        let resources = crate::native::resources(&Config {
            max_inflight: 1,
            ..Config::default()
        });
        let _permit = resources.drains.clone().acquire_owned().await.unwrap();
        let polled = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let seen = polled.clone();
        let stream = futures_util::stream::repeat_with(move || {
            seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(Bytes::new())
        });
        recycle(&resources, stream, http::Version::HTTP_2, 1000, 100);
        assert_eq!(polled.load(std::sync::atomic::Ordering::SeqCst), 8);
    }

    #[tokio::test]
    async fn empty_tail_background_work_has_a_frame_bound() {
        let resources = crate::native::resources(&Config {
            max_inflight: 1,
            ..Config::default()
        });
        let polled = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let seen = polled.clone();
        let stream = futures_util::stream::repeat_with(move || {
            seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(Bytes::new())
        });
        recycle(&resources, stream, http::Version::HTTP_2, 1000, 100);
        tokio::time::timeout(Duration::from_secs(2), async {
            while resources.drains.available_permits() == 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert_eq!(polled.load(std::sync::atomic::Ordering::SeqCst), 8 + 1025);
    }

    #[tokio::test]
    async fn oversized_tail_is_dropped_instead_of_read_forever() {
        let resources = crate::native::resources(&Config {
            max_inflight: 1,
            ..Config::default()
        });
        let stream = futures_util::stream::iter([Ok(Bytes::from_static(b"too big"))])
            .chain(futures_util::stream::pending());
        recycle(&resources, stream, http::Version::HTTP_11, 1000, 1);
        tokio::time::timeout(Duration::from_millis(200), async {
            while resources.drains.available_permits() == 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
    }
}
