//! Bounded frame delivery with an independent backpressure deadline.
//! Multipart frames are produced only on demand. A stalled connection keeps
//! its capture subscription until it times out, without buffering any JPEGs.
use crate::video::Frame;
use axum::body::{Body, Bytes};
use std::{
    io::{self, Write},
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::sync::{OwnedSemaphorePermit, mpsc, watch};
use tokio::time::{Instant, sleep_until};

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
    source: &Arc<watch::Sender<Frame>>,
    mut ended: watch::Receiver<()>,
    slot: OwnedSemaphorePermit,
    write_timeout: Duration,
) -> Body {
    let mut frames = source.subscribe();
    // The body samples the source when Hyper polls it, without adding a
    // viewer or keeping a closed capture source alive.
    let source = Arc::downgrade(source);
    let mut body_ended = ended.clone();
    let (ready, mut available) = mpsc::channel::<Instant>(1);
    let (consumed, mut acknowledgements) = mpsc::channel::<u64>(1);
    let shared_slot = Arc::new(Mutex::new(Some(slot)));
    let body_slot = ViewerSlot(shared_slot.clone());
    let mut expires = Instant::now() + write_timeout;
    tokio::spawn(async move {
        let _slot = ViewerSlot(shared_slot);
        loop {
            if frames.borrow_and_update().jpeg.is_empty()
                || frames.is_closed()
                || ready.try_send(expires).is_err()
            {
                break;
            }
            // A pending notification covers every replacement until consumed.
            // Monitor disconnects even if the transport never polls us again.
            let delivered = loop {
                tokio::select! {
                    biased;
                    _ = ended.changed() => return,
                    ack = acknowledgements.recv() => match ack {
                        Some(seq) => break seq,
                        None => return,
                    },
                    _ = sleep_until(expires) => return,
                    change = frames.changed() => {
                        if change.is_err() || frames.borrow_and_update().jpeg.is_empty() {
                            return;
                        }
                    }
                }
            };
            // Recheck the current sequence: the body may have read a newer
            // frame than the one that triggered the notification.
            tokio::select! {
                biased;
                _ = ended.changed() => break,
                _ = ready.closed() => break,
                next = frames.wait_for(|f| f.seq != delivered || f.jpeg.is_empty()) => {
                    if next.is_err() { break; }
                }
            }
            expires = Instant::now() + write_timeout;
        }
    });
    Body::from_stream(async_stream::stream! {
        let _slot = body_slot;
        loop {
            let expires = tokio::select! {
                biased;
                _ = body_ended.changed() => break,
                signal = available.recv() => match signal {
                    Some(deadline) => deadline,
                    None => break,
                },
            };
            if Instant::now() >= expires { break; }
            let frame = {
                let Some(sender) = source.upgrade() else { break };
                sender.borrow().clone()
            };
            if frame.jpeg.is_empty() || consumed.try_send(frame.seq).is_err() {
                break;
            }
            yield Ok::<Bytes, io::Error>(multipart(frame));
        }
    })
}

fn multipart(frame: Frame) -> Bytes {
    let mut chunk = Vec::with_capacity(frame.jpeg.len() + 128);
    write!(
        chunk,
        "--frame\r\nContent-Type: image/jpeg\r\nContent-Length: {}\r\nX-Frame-Seq: {}\r\n\r\n",
        frame.jpeg.len(),
        frame.seq
    )
    .expect("writing a multipart header to a Vec cannot fail");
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

    fn stream(
        source: &Arc<watch::Sender<Frame>>,
        end: &watch::Sender<()>,
        slots: &Arc<Semaphore>,
    ) -> Body {
        mjpeg(
            source,
            end.subscribe(),
            slots.clone().try_acquire_owned().unwrap(),
            Duration::from_secs(1),
        )
    }

    #[tokio::test(start_paused = true)]
    async fn stalled_body_drops_queued_frames_and_keeps_only_latest() {
        let source = Arc::new(watch::channel(frame(0)).0);
        let (end, _) = watch::channel(());
        let slots = Arc::new(Semaphore::new(1));
        let mut body = stream(&source, &end, &slots);
        source.send_replace(frame(1));
        tokio::task::yield_now().await;
        source.send_replace(frame(2));
        source.send_replace(frame(3));
        // No yield between the burst and the next Hyper poll.
        let part = body.frame().await.unwrap().unwrap().into_data().unwrap();
        assert_eq!(
            part.as_ref(),
            b"--frame\r\nContent-Type: image/jpeg\r\nContent-Length: 4\r\nX-Frame-Seq: 3\r\n\r\njpeg\r\n"
        );
        // A late notification for frame 3 must not cause duplicate delivery.
        assert!(
            tokio::time::timeout(Duration::from_millis(1), body.frame())
                .await
                .is_err()
        );
        source.send_replace(frame(4));
        let part = body.frame().await.unwrap().unwrap().into_data().unwrap();
        assert_eq!(part, multipart(frame(4)));
        drop(body);
        assert_eq!(slots.available_permits(), 1);
        tokio::task::yield_now().await;
        assert_eq!(source.receiver_count(), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn pending_read_uses_latest_on_repoll() {
        let source = Arc::new(watch::channel(frame(0)).0);
        let (end, _) = watch::channel(());
        let slots = Arc::new(Semaphore::new(1));
        let mut body = stream(&source, &end, &slots);
        body.frame().await.unwrap().unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(1), body.frame())
                .await
                .is_err()
        );
        source.send_replace(frame(1));
        tokio::task::yield_now().await;
        source.send_replace(frame(2));
        assert_eq!(
            body.frame().await.unwrap().unwrap().into_data().unwrap(),
            multipart(frame(2))
        );
    }

    #[tokio::test(start_paused = true)]
    async fn initial_frame_zero_expires_without_body_polling() {
        let source = Arc::new(watch::channel(frame(0)).0);
        let (end, _) = watch::channel(());
        let slots = Arc::new(Semaphore::new(1));
        let mut body = stream(&source, &end, &slots);
        tokio::task::yield_now().await;
        tokio::time::advance(Duration::from_secs(2)).await;
        tokio::task::yield_now().await;
        assert_eq!(slots.available_permits(), 1);
        assert_eq!(source.receiver_count(), 0);
        assert!(body.frame().await.is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn newer_captures_do_not_extend_a_pending_read_deadline() {
        let source = Arc::new(watch::channel(frame(0)).0);
        let (end, _) = watch::channel(());
        let slots = Arc::new(Semaphore::new(1));
        let mut body = stream(&source, &end, &slots);
        body.frame().await.unwrap().unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(1), body.frame())
                .await
                .is_err()
        );
        for seq in 1..=3 {
            source.send_replace(frame(seq));
            tokio::task::yield_now().await;
            assert_eq!(source.receiver_count(), 1);
            tokio::time::advance(Duration::from_millis(400)).await;
        }
        tokio::task::yield_now().await;
        assert_eq!(slots.available_permits(), 1);
        assert_eq!(source.receiver_count(), 0);
        assert!(body.frame().await.is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn offline_after_notification_cancels_an_unpolled_read() {
        let source = Arc::new(watch::channel(frame(1)).0);
        let (end, _) = watch::channel(());
        let slots = Arc::new(Semaphore::new(1));
        let mut body = stream(&source, &end, &slots);
        body.frame().await.unwrap().unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(1), body.frame())
                .await
                .is_err()
        );
        source.send_replace(frame(2));
        tokio::task::yield_now().await;
        source.send_modify(|frame| frame.jpeg = Bytes::new());
        tokio::task::yield_now().await;
        assert_eq!(slots.available_permits(), 1);
        assert_eq!(source.receiver_count(), 0);
        assert!(body.frame().await.is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn offline_source_releases_a_stalled_viewer_before_timeout() {
        let source = Arc::new(watch::channel(frame(1)).0);
        let (end, _) = watch::channel(());
        let slots = Arc::new(Semaphore::new(1));
        let mut body = stream(&source, &end, &slots);
        body.frame().await.unwrap().unwrap();
        source.send_replace(frame(2));
        tokio::task::yield_now().await;
        source.send_modify(|frame| frame.jpeg = Bytes::new());
        tokio::task::yield_now().await;
        assert_eq!(slots.available_permits(), 1);
        assert_eq!(source.receiver_count(), 0);
        assert!(body.frame().await.is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn idle_capture_does_not_consume_the_next_write_deadline() {
        let source = Arc::new(watch::channel(frame(1)).0);
        let (end, _) = watch::channel(());
        let slots = Arc::new(Semaphore::new(1));
        let mut body = stream(&source, &end, &slots);
        body.frame().await.unwrap().unwrap();
        tokio::time::advance(Duration::from_secs(5)).await;
        tokio::task::yield_now().await;
        source.send_replace(frame(2));
        tokio::task::yield_now().await;
        tokio::time::advance(Duration::from_millis(900)).await;
        tokio::task::yield_now().await;
        assert_eq!(slots.available_permits(), 0);
        assert_eq!(
            body.frame().await.unwrap().unwrap().into_data().unwrap(),
            multipart(frame(2))
        );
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
        let source = Arc::new(watch::channel(frame(0)).0);
        let (end, _) = watch::channel(());
        let slots = Arc::new(Semaphore::new(2));
        let stalled = mjpeg(
            &source,
            end.subscribe(),
            slots.clone().acquire_owned().await.unwrap(),
            Duration::from_secs(1),
        );
        let mut healthy = mjpeg(
            &source,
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
        let source = Arc::new(watch::channel(frame(0)).0);
        let (end, ended) = watch::channel(());
        let slots = Arc::new(Semaphore::new(1));
        let body = mjpeg(
            &source,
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
        let source = Arc::new(
            watch::channel(Frame {
                seq: 1,
                jpeg: Bytes::from_static(b"old"),
            })
            .0,
        );
        let (end, _) = watch::channel(());
        let slots = Arc::new(tokio::sync::Semaphore::new(1));
        let body = mjpeg(
            &source,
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
