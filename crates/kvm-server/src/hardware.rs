//! Production capture bridge. Offline state never falls back to generated video.
use crate::video::Frame;
use axum::body::Bytes;
use kvm_agent::{CaptureMetrics, capture_transport::CaptureClient};
use kvm_protocol::{Capability, DeviceState, VideoCapability, VideoMode};
use std::{
    path::PathBuf,
    sync::{Arc, Mutex},
    thread,
    time::{Duration, Instant},
};
use tokio::sync::watch;

#[derive(Clone)]
pub struct CaptureState {
    pub capability: Capability<VideoCapability>,
    pub metrics: CaptureMetrics,
    pub mode: VideoMode,
    pub last_failure: Option<(String, Instant)>,
}
impl CaptureState {
    fn offline(mode: VideoMode) -> Self {
        Self {
            capability: Capability::unavailable(DeviceState::Offline, "capture_agent_unavailable"),
            metrics: CaptureMetrics::default(),
            mode,
            last_failure: Some(("capture_agent_unavailable".into(), Instant::now())),
        }
    }

    fn update_capability(&mut self, capability: Capability<VideoCapability>) {
        if self.capability.state != capability.state || self.capability.reason != capability.reason
        {
            // Waiting for a new first frame is part of recovery. Keep the
            // failure that triggered it and its original timestamp.
            if matches!(
                capability.state,
                DeviceState::Offline | DeviceState::Degraded
            ) {
                self.last_failure = Some((
                    capability
                        .reason
                        .clone()
                        .unwrap_or_else(|| "capture_unavailable".into()),
                    Instant::now(),
                ));
            }
            crate::diagnostics::log_event(crate::diagnostics::Event::CaptureStateChanged);
        }
        self.capability = capability;
    }
}

pub fn start(path: PathBuf, mode: VideoMode) -> (watch::Sender<Frame>, Arc<Mutex<CaptureState>>) {
    let expected_mode = mode.clone();
    let state = Arc::new(Mutex::new(CaptureState::offline(mode)));
    let shared = state.clone();
    let (sender, receiver) = watch::channel(Frame {
        jpeg: Bytes::new(),
        seq: 0,
    });
    drop(receiver);
    let frames = sender.clone();
    thread::Builder::new()
        .name("ohmykvm-capture-client".into())
        .spawn(move || {
            let mut client = None;
            let mut sequence = 0u64;
            let mut last_frame = None::<Instant>;
            let mut connected_at = Instant::now();
            while frames.sender_count() > 1 || frames.receiver_count() > 0 {
                if client.is_none() {
                    client = CaptureClient::connect(&path).ok();
                    if client.is_some() {
                        connected_at = Instant::now();
                    }
                }
                if let Some(connection) = client.as_mut() {
                    match connection.read_frame() {
                        Ok((header, jpeg)) => {
                            if header.mode != expected_mode {
                                client = None;
                                last_frame = None;
                                shared
                                    .lock()
                                    .expect("capture state mutex poisoned")
                                    .update_capability(Capability::unavailable(
                                        DeviceState::Degraded,
                                        "capture_mode_mismatch",
                                    ));
                                clear(&frames, sequence);
                                thread::sleep(Duration::from_millis(250));
                                continue;
                            }
                            let now = Instant::now();
                            let available = header.capability.state == DeviceState::Available;
                            let capability = effective_capability(
                                header.capability,
                                !jpeg.is_empty(),
                                last_frame,
                                connected_at,
                                now,
                            );
                            let usable = capability.state == DeviceState::Available;
                            {
                                let mut state =
                                    shared.lock().expect("capture state mutex poisoned");
                                state.update_capability(capability);
                                state.metrics = header.metrics;
                                state.mode = header.mode;
                            }
                            if !jpeg.is_empty() && usable {
                                // Server sequence stays monotonic across agent reconnects.
                                last_frame = Some(now);
                                sequence = sequence.saturating_add(1);
                                frames.send_replace(Frame {
                                    jpeg: Bytes::from(jpeg),
                                    seq: sequence,
                                });
                            } else if !usable {
                                if !available {
                                    last_frame = None;
                                }
                                clear(&frames, sequence);
                            }
                            continue;
                        }
                        Err(_) => {
                            client = None;
                            last_frame = None;
                        }
                    }
                }
                shared
                    .lock()
                    .expect("capture state mutex poisoned")
                    .update_capability(Capability::unavailable(
                        DeviceState::Offline,
                        "capture_agent_unavailable",
                    ));
                clear(&frames, sequence);
                thread::sleep(Duration::from_millis(250));
            }
        })
        .expect("capture bridge thread must start");
    (sender, state)
}
fn effective_capability(
    advertised: Capability<VideoCapability>,
    has_frame: bool,
    last_frame: Option<Instant>,
    connected_at: Instant,
    now: Instant,
) -> Capability<VideoCapability> {
    if advertised.state != DeviceState::Available || has_frame {
        return advertised;
    }
    if now.saturating_duration_since(last_frame.unwrap_or(connected_at)) >= Duration::from_secs(2) {
        Capability::unavailable(DeviceState::Degraded, "frame_timeout")
    } else if last_frame.is_none() {
        Capability::unavailable(DeviceState::Unknown, "awaiting_first_frame")
    } else {
        advertised
    }
}

fn clear(frames: &watch::Sender<Frame>, sequence: u64) {
    if !frames.borrow().jpeg.is_empty() {
        frames.send_replace(Frame {
            jpeg: Bytes::new(),
            seq: sequence,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kvm_agent::{
        AgentError,
        capture::{CaptureBackend, CapturedFrame},
        capture_transport::CaptureRuntime,
    };
    use std::{
        fs,
        os::unix::fs::PermissionsExt,
        sync::atomic::{AtomicBool, Ordering},
    };
    #[test]
    fn empty_status_packets_wait_for_first_frame_and_preserve_failure_age() {
        let mode = VideoMode {
            pixel_format: "MJPG".into(),
            width: 2,
            height: 2,
            fps: 10,
        };
        let advertised = || {
            Capability::available(VideoCapability {
                transport: "fixture".into(),
                modes: vec![mode.clone()],
            })
        };
        let start = Instant::now();
        let mut state = CaptureState::offline(mode.clone());
        for millis in [0, 250, 1000, 1999] {
            let capability = effective_capability(
                advertised(),
                false,
                None,
                start,
                start + Duration::from_millis(millis),
            );
            assert_eq!(capability.reason.as_deref(), Some("awaiting_first_frame"));
            state.update_capability(capability);
        }
        state.update_capability(effective_capability(
            advertised(),
            false,
            None,
            start,
            start + Duration::from_secs(2),
        ));
        assert_eq!(state.capability.reason.as_deref(), Some("frame_timeout"));
        let failure = state.last_failure.clone().unwrap();
        for seconds in 3..8 {
            state.update_capability(effective_capability(
                advertised(),
                false,
                None,
                start,
                start + Duration::from_secs(seconds),
            ));
            assert_eq!(state.last_failure.as_ref().unwrap().1, failure.1);
        }
        state.update_capability(effective_capability(
            advertised(),
            true,
            None,
            start,
            start + Duration::from_secs(8),
        ));
        assert_eq!(state.capability.state, DeviceState::Available);
        assert_eq!(state.last_failure.unwrap().1, failure.1);
        assert_eq!(
            effective_capability(
                advertised(),
                false,
                Some(start),
                start,
                start + Duration::from_secs(1)
            )
            .state,
            DeviceState::Available
        );
        assert_eq!(
            effective_capability(
                advertised(),
                false,
                Some(start),
                start,
                start + Duration::from_secs(2)
            )
            .reason
            .as_deref(),
            Some("frame_timeout")
        );
    }

    #[test]
    fn waiting_for_first_frame_during_recovery_preserves_last_failure() {
        let mode = VideoMode {
            pixel_format: "MJPG".into(),
            width: 2,
            height: 2,
            fps: 10,
        };
        let mut state = CaptureState::offline(mode.clone());
        for (kind, reason) in [
            (DeviceState::Offline, "unplugged"),
            (DeviceState::Degraded, "frame_timeout"),
        ] {
            state.update_capability(Capability::unavailable(kind, reason));
            let failure = state.last_failure.clone();
            assert_eq!(failure.as_ref().unwrap().0, reason);

            state.update_capability(Capability::unavailable(
                DeviceState::Unknown,
                "awaiting_first_frame",
            ));
            assert_eq!(state.capability.state, DeviceState::Unknown);
            assert_eq!(state.last_failure, failure);
            state.update_capability(Capability::available(VideoCapability {
                transport: "fixture".into(),
                modes: vec![mode.clone()],
            }));
            assert_eq!(state.last_failure, failure);
        }
    }

    struct Backend {
        offline: Arc<AtomicBool>,
        mode: VideoMode,
        metrics: CaptureMetrics,
    }
    impl CaptureBackend for Backend {
        fn mode(&self) -> &VideoMode {
            &self.mode
        }
        fn metrics(&self) -> &CaptureMetrics {
            &self.metrics
        }
        fn capability(&self) -> Capability<VideoCapability> {
            if self.offline.load(Ordering::Relaxed) {
                Capability::unavailable(DeviceState::Offline, "unplugged")
            } else {
                Capability::available(VideoCapability {
                    transport: "fixture".into(),
                    modes: vec![self.mode.clone()],
                })
            }
        }
        fn poll_frame(&mut self, now: Instant) -> Result<Option<CapturedFrame>, AgentError> {
            if self.offline.load(Ordering::Relaxed) {
                return Err(AgentError::Offline);
            }
            self.metrics.frames += 1;
            self.metrics.last_frame_at_ms = Some(self.metrics.frames);
            Ok(Some(CapturedFrame {
                jpeg: vec![
                    0xff, 0xd8, 0xff, 0xc0, 0, 11, 8, 0, 2, 0, 2, 1, 1, 0x11, 0, 0xff, 0xda, 0, 8,
                    1, 1, 0, 0, 63, 0, 1, 0xff, 0xd9,
                ],
                sequence: self.metrics.frames,
                captured_at: now,
            }))
        }
    }
    #[test]
    fn bridge_clears_stale_video_on_agent_failure_and_recovers_with_new_sequence() {
        let root = std::path::Path::new("/tmp").join(format!("kb-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&root).unwrap();
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
        let socket = root.join("video.sock");
        let offline = Arc::new(AtomicBool::new(false));
        let flag = offline.clone();
        let mode = VideoMode {
            pixel_format: "MJPG".into(),
            width: 2,
            height: 2,
            fps: 10,
        };
        let backend_mode = mode.clone();
        let runtime = CaptureRuntime::start(&socket, move || {
            if flag.load(Ordering::Relaxed) {
                Err(AgentError::Offline)
            } else {
                Ok(Backend {
                    offline: flag.clone(),
                    mode: backend_mode.clone(),
                    metrics: CaptureMetrics::default(),
                })
            }
        })
        .unwrap();
        let (frames, state) = start(socket, mode);
        let wait_for = |condition: &dyn Fn() -> bool| {
            let began = Instant::now();
            while !condition() {
                assert!(
                    began.elapsed() < Duration::from_secs(5),
                    "bridge state stalled"
                );
                thread::sleep(Duration::from_millis(10));
            }
        };
        wait_for(&|| !frames.borrow().jpeg.is_empty());
        let first = frames.borrow().seq;
        offline.store(true, Ordering::Relaxed);
        wait_for(&|| frames.borrow().jpeg.is_empty());
        assert_ne!(
            state.lock().unwrap().capability.state,
            DeviceState::Available
        );
        offline.store(false, Ordering::Relaxed);
        wait_for(&|| !frames.borrow().jpeg.is_empty());
        assert!(frames.borrow().seq > first);
        assert!(state.lock().unwrap().last_failure.is_some());
        runtime.shutdown().unwrap();
        wait_for(&|| frames.borrow().jpeg.is_empty());
        drop(frames);
        drop(state);
        fs::remove_dir_all(root).unwrap();
    }
}
