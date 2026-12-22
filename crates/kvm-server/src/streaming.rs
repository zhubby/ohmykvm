//! Bounded frame delivery with an independent backpressure deadline.
//! A watch channel retains the latest capture frame. This task holds at most
//! one outgoing frame and one queued frame. Unconsumed bodies release their
//! viewer slot without waiting for Hyper to poll them again.
use crate::video::Frame;
use axum::body::{Body, Bytes};
use std::{
    io,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::sync::{OwnedSemaphorePermit, mpsc, watch};

struct ViewerSlot(Arc<Mutex<Option<OwnedSemaphorePermit>>>);
impl Drop for ViewerSlot {
    fn drop(&mut self) {
        self.0.lock().expect("viewer slot mutex poisoned").take();
    }
}

// A finite JPEG still occupies a slot until the response is consumed, dropped,
// revoked or timed out, even when the transport never polls the body.
pub fn jpeg(
    bytes: Bytes,
    mut ended: watch::Receiver<()>,
    slot: OwnedSemaphorePermit,
    write_timeout: Duration,
) -> Body {
    let slot = Arc::new(Mutex::new(Some(slot)));
    let body_slot = ViewerSlot(slot.clone());
    let (finished, dropped) = tokio::sync::oneshot::channel::<()>();
    let body_ended = ended.clone();
    tokio::spawn(async move {
        let _slot = ViewerSlot(slot);
        tokio::select! {
            _ = ended.changed() => (),
            _ = dropped => (),
            _ = tokio::time::sleep(write_timeout) => (),
        }
    });
    Body::from_stream(async_stream::stream! {
        let _slot = body_slot;
        if finished.is_closed() || !matches!(body_ended.has_changed(), Ok(false)) {
            yield Err(io::Error::new(io::ErrorKind::Interrupted, "frame cancelled"));
        } else {
            yield Ok(bytes);
        }
    })
}

pub fn mjpeg(
    mut frames: watch::Receiver<Frame>,
    mut ended: watch::Receiver<()>,
    slot: OwnedSemaphorePermit,
    write_timeout: Duration,
) -> Body {
    let mut body_ended = ended.clone();
    frames.mark_changed();
    let (sender, mut receiver) = mpsc::channel(1);
    let (cancel, mut cancelled) = watch::channel(());
    let shared_slot = Arc::new(Mutex::new(Some(slot)));
    let body_slot = ViewerSlot(shared_slot.clone());
    tokio::spawn(async move {
        let _slot = ViewerSlot(shared_slot);
        let _cancel = cancel;
        loop {
            tokio::select! {
                biased;
                _ = ended.changed() => break,
                _ = sender.closed() => break,
                result = frames.changed() => if result.is_err() { break; },
            }
            // Do not retain the watch borrow across an await.
            let frame = frames.borrow_and_update().clone();
            if frame.jpeg.is_empty() {
                break;
            }
            let chunk = multipart(frame);
            let delivered = tokio::select! {
                biased;
                _ = ended.changed() => break,
                result = tokio::time::timeout(write_timeout, sender.send(chunk)) => result,
            };
            if !matches!(delivered, Ok(Ok(()))) {
                break;
            }
        }
    });
    Body::from_stream(async_stream::stream! {
        let _slot = body_slot;
        loop {
            let chunk = tokio::select! {
                biased;
                _ = body_ended.changed() => break,
                _ = cancelled.changed() => break,
                chunk = receiver.recv() => match chunk { Some(chunk) => chunk, None => break },
            };
            yield Ok::<Bytes, io::Error>(chunk);
        }
    })
}

fn multipart(frame: Frame) -> Bytes {
    let mut chunk = Vec::with_capacity(frame.jpeg.len() + 128);
    chunk.extend_from_slice(
        format!(
            "--frame\r\nContent-Type: image/jpeg\r\nContent-Length: {}\r\nX-Frame-Seq: {}\r\n\r\n",
            frame.jpeg.len(),
            frame.seq
        )
        .as_bytes(),
    );
    chunk.extend_from_slice(&frame.jpeg);
    chunk.extend_from_slice(b"\r\n");
    Bytes::from(chunk)
}

#[cfg(test)]
mod tests {
    use super::*;
    use http_body_util::BodyExt;
    use std::sync::Arc;
    use tokio::sync::Semaphore;

    fn frame(seq: u64) -> Frame {
        Frame {
            seq,
            jpeg: Bytes::from_static(b"jpeg"),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn expired_or_revoked_single_frame_is_not_delivered() {
        let slots = Arc::new(Semaphore::new(1));
        for revoke in [true, false] {
            let (end, ended) = watch::channel(());
            let body = jpeg(
                frame(1).jpeg,
                ended,
                slots.clone().try_acquire_owned().unwrap(),
                Duration::from_secs(1),
            );
            tokio::task::yield_now().await;
            if revoke {
                drop(end);
            } else {
                tokio::time::advance(Duration::from_secs(2)).await;
            }
            tokio::task::yield_now().await;
            assert_eq!(slots.available_permits(), 1);
            assert!(body.collect().await.is_err());
        }
    }

    #[tokio::test(start_paused = true)]
    async fn stalled_body_releases_slot_while_healthy_viewer_receives_latest_frame() {
        let (source, _) = watch::channel(frame(0));
        let (end, _) = watch::channel(());
        let slots = Arc::new(Semaphore::new(2));
        let stalled = mjpeg(
            source.subscribe(),
            end.subscribe(),
            slots.clone().acquire_owned().await.unwrap(),
            Duration::from_secs(1),
        );
        let mut healthy = mjpeg(
            source.subscribe(),
            end.subscribe(),
            slots.clone().acquire_owned().await.unwrap(),
            Duration::from_secs(1),
        );
        source.send_replace(frame(1));
        tokio::task::yield_now().await;
        assert!(
            healthy
                .frame()
                .await
                .unwrap()
                .unwrap()
                .into_data()
                .unwrap()
                .windows(16)
                .any(|part| part == b"X-Frame-Seq: 1\r\n")
        );
        source.send_replace(frame(2));
        tokio::task::yield_now().await;
        healthy.frame().await.unwrap().unwrap();
        tokio::time::advance(Duration::from_secs(2)).await;
        tokio::task::yield_now().await;
        assert_eq!(slots.available_permits(), 1);
        source.send_replace(frame(3));
        assert!(healthy.frame().await.unwrap().is_ok());
        drop(stalled);
        drop(healthy);
        tokio::task::yield_now().await;
        assert_eq!(slots.available_permits(), 2);
    }

    #[tokio::test]
    async fn revoked_session_cancels_delivery_even_when_body_is_unpolled() {
        let (source, _) = watch::channel(frame(0));
        let (end, ended) = watch::channel(());
        let slots = Arc::new(Semaphore::new(1));
        let body = mjpeg(
            source.subscribe(),
            ended,
            slots.clone().acquire_owned().await.unwrap(),
            Duration::from_secs(5),
        );
        drop(end);
        tokio::task::yield_now().await;
        assert_eq!(slots.available_permits(), 1);
        assert!(body.collect().await.unwrap().to_bytes().is_empty());
        assert_eq!(source.receiver_count(), 0);
    }
}

#[cfg(test)]
mod offline_tests {
    use super::*;
    use http_body_util::BodyExt;
    #[tokio::test]
    async fn offline_frame_ends_existing_stream_without_sending_empty_jpeg() {
        let (source, _) = watch::channel(Frame {
            seq: 1,
            jpeg: Bytes::from_static(b"old"),
        });
        let (end, _) = watch::channel(());
        let slots = Arc::new(tokio::sync::Semaphore::new(1));
        let body = mjpeg(
            source.subscribe(),
            end.subscribe(),
            slots.clone().acquire_owned().await.unwrap(),
            Duration::from_secs(1),
        );
        source.send_replace(Frame {
            seq: 1,
            jpeg: Bytes::new(),
        });
        assert!(
            tokio::time::timeout(Duration::from_secs(1), body.collect())
                .await
                .unwrap()
                .unwrap()
                .to_bytes()
                .is_empty()
        );
        assert_eq!(slots.available_permits(), 1);
    }
}
