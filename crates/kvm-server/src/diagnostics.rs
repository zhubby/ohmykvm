//! Bounded, best-effort service observations. Unknown hardware values stay null.
use serde_json::{Value, json};
use std::{
    collections::VecDeque,
    sync::Mutex,
    time::{Duration, Instant},
};

const SAMPLE_WINDOW: Duration = Duration::from_secs(2);
const MIN_RATE_WINDOW: Duration = Duration::from_secs(1);
const MAX_SAMPLES: usize = 64;

pub struct Diagnostics {
    started: Instant,
    observations: Mutex<Observations>,
}
#[derive(Default)]
struct Observations {
    watchdog_at: Option<Instant>,
    frame_at: Option<Instant>,
    sequence: Option<u64>,
    samples: VecDeque<(Instant, u64)>,
}
impl Diagnostics {
    pub fn new(started: Instant) -> Self {
        Self {
            started,
            observations: Mutex::new(Observations::default()),
        }
    }

    pub fn uptime_ms(&self) -> u128 {
        self.started.elapsed().as_millis()
    }

    /// Called after the independent lease watchdog finishes its work. Polling
    /// the latest frame avoids adding a video subscriber or changing idle work.
    pub fn observe(&self, now: Instant, sequence: u64, available: bool) {
        let mut observation = self
            .observations
            .lock()
            .expect("diagnostics mutex poisoned");
        observation.watchdog_at = Some(now);
        if !available {
            observation.frame_at = None;
            observation.sequence = None;
            observation.samples.clear();
            return;
        }
        if observation.sequence != Some(sequence) {
            if observation
                .sequence
                .is_some_and(|previous| sequence < previous)
            {
                observation.samples.clear();
            }
            observation.frame_at = Some(now);
            observation.sequence = Some(sequence);
        }
        observation.samples.push_back((now, sequence));
        while observation.samples.len() > MAX_SAMPLES
            || observation
                .samples
                .front()
                .is_some_and(|(at, _)| now.saturating_duration_since(*at) > SAMPLE_WINDOW)
        {
            observation.samples.pop_front();
        }
    }

    pub fn snapshot(&self) -> Value {
        self.snapshot_at(Instant::now(), resident_bytes())
    }

    fn snapshot_at(&self, now: Instant, rss: Option<u64>) -> Value {
        let observation = self
            .observations
            .lock()
            .expect("diagnostics mutex poisoned");
        let watchdog_age = observation
            .watchdog_at
            .map(|at| now.saturating_duration_since(at));
        let frame_age = observation
            .frame_at
            .map(|at| now.saturating_duration_since(at));
        // A stalled observer cannot provide a current rate. The age fields
        // expose its last observation without claiming an acquisition time.
        let observed_fps = if watchdog_age.is_some_and(|age| age <= Duration::from_secs(1)) {
            observation
                .samples
                .front()
                .zip(observation.samples.back())
                .and_then(|((first_at, first_sequence), (last_at, last_sequence))| {
                    let elapsed = last_at.saturating_duration_since(*first_at);
                    (elapsed >= MIN_RATE_WINDOW && last_sequence >= first_sequence)
                        .then(|| (last_sequence - first_sequence) as f64 / elapsed.as_secs_f64())
                })
        } else {
            None
        };
        json!({
            "uptime_ms": now.saturating_duration_since(self.started).as_millis(),
            "process": {"resident_bytes":rss, "resident_source":if rss.is_some() {"linux_proc_self_status"} else {"unavailable"}},
            "watchdog": {"last_completed_tick_age_ms":watchdog_age.map(|age| age.as_millis()), "interval_ms":50},
            "video_observation": {
                "source":"server_watchdog_sampling", "sample_window_ms":2000,
                "last_frame_observed_age_ms":frame_age.map(|age| age.as_millis()),
                "observed_fps":observed_fps,
                "capture_timestamp_age_ms":Value::Null,
            },
            "agent_latency_ms":Value::Null,
            "usb_errors":Value::Null,
        })
    }
}

#[cfg(target_os = "linux")]
fn resident_bytes() -> Option<u64> {
    use std::io::Read;
    let mut text = String::new();
    std::fs::File::open("/proc/self/status")
        .ok()?
        .take(65_537)
        .read_to_string(&mut text)
        .ok()?;
    if text.len() > 65_536 {
        return None;
    }
    parse_resident_bytes(&text)
}
#[cfg(not(target_os = "linux"))]
fn resident_bytes() -> Option<u64> {
    None
}

#[cfg(any(target_os = "linux", test))]
fn parse_resident_bytes(text: &str) -> Option<u64> {
    let mut lines = text.lines().filter_map(|line| line.strip_prefix("VmRSS:"));
    let mut fields = lines.next()?.split_whitespace();
    let value: u64 = fields.next()?.parse().ok()?;
    if fields.next()? != "kB" || fields.next().is_some() || lines.next().is_some() {
        return None;
    }
    value.checked_mul(1024)
}

pub enum Event {
    Started,
    ShutdownRequested,
    Stopped,
    ConsoleUnavailable,
    Failed,
    StorageUnavailable,
    CaptureStateChanged,
}

pub fn log_event(event: Event) {
    // Storage failures can recur per request. Restrict their output to one line
    // per second independently of any client-supplied identifier or message.
    if matches!(event, Event::StorageUnavailable) {
        static LAST_STORAGE_LOG: Mutex<Option<Instant>> = Mutex::new(None);
        let mut last = LAST_STORAGE_LOG.lock().expect("log limiter mutex poisoned");
        if last.is_some_and(|at| at.elapsed() < Duration::from_secs(1)) {
            return;
        }
        *last = Some(Instant::now());
    }
    eprintln!("{}", event_value(event));
}
fn event_value(event: Event) -> Value {
    let (name, level) = match event {
        Event::Started => ("service_started", "info"),
        Event::ShutdownRequested => ("shutdown_requested", "info"),
        Event::Stopped => ("service_stopped", "info"),
        Event::ConsoleUnavailable => ("console_unavailable", "warn"),
        Event::Failed => ("service_failed", "error"),
        Event::StorageUnavailable => ("storage_unavailable", "error"),
        Event::CaptureStateChanged => ("capture_state_changed", "info"),
    };
    json!({"event":name, "level":level, "version":env!("CARGO_PKG_VERSION"), "unix_seconds":crate::now_seconds()})
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn health_is_public_and_does_not_wait_for_auth_control_or_device_locks() {
        use axum::{
            body::Body,
            http::{Request, StatusCode, header},
        };
        use http_body_util::BodyExt;
        use std::path::PathBuf;
        use tower::ServiceExt;
        let state = crate::new_state(true, b"diagnostics-test-session-key").unwrap();
        let app = crate::build_router(state.clone(), PathBuf::from("/tmp/no-console"));
        let _auth = state.auth.lock().await;
        let _control = state.control.lock().await;
        let _device = state.device.lock().await;
        let response = tokio::time::timeout(
            Duration::from_millis(250),
            app.oneshot(
                Request::builder()
                    .uri("/healthz")
                    .header(header::HOST, "127.0.0.1:8787")
                    .body(Body::empty())
                    .unwrap(),
            ),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let value: Value =
            serde_json::from_slice(&response.into_body().collect().await.unwrap().to_bytes())
                .unwrap();
        assert_eq!(value["ok"], true);
        assert_eq!(value["mode"], "simulator");
        assert_eq!(value["version"], env!("CARGO_PKG_VERSION"));
        assert_eq!(value["protocol_version"], kvm_protocol::PROTOCOL_VERSION);
        assert_eq!(
            value["configuration_schema_version"],
            crate::configuration::SCHEMA_VERSION
        );
        assert!(value["uptime_ms"].is_u64());
        assert_eq!(value.as_object().unwrap().len(), 6);
    }

    #[tokio::test]
    async fn offline_hardware_status_preserves_unknown_observations() {
        use axum::{extract::State, response::IntoResponse};
        use http_body_util::BodyExt;
        use kvm_protocol::{Capability, DeviceState};
        use std::sync::Arc;
        let mut state = crate::new_state(true, b"diagnostics-test-session-key").unwrap();
        state.hardware_capture = Some(Arc::new(Mutex::new(crate::hardware::CaptureState {
            capability: Capability::unavailable(DeviceState::Offline, "capture_agent_unavailable"),
            metrics: kvm_agent::CaptureMetrics::default(),
            mode: state.configuration.video_mode.clone(),
            last_failure: None,
        })));
        let response = crate::status(State(state)).await.into_response();
        let value: Value =
            serde_json::from_slice(&response.into_body().collect().await.unwrap().to_bytes())
                .unwrap();
        assert_eq!(value["mode"], "hardware");
        assert_eq!(value["video"]["state"], "offline");
        assert_eq!(value["video"]["fps"], 10);
        assert!(value["diagnostics"]["video_observation"]["observed_fps"].is_null());
        assert!(value["diagnostics"]["video_observation"]["capture_timestamp_age_ms"].is_null());
        assert!(value["diagnostics"]["agent_latency_ms"].is_null());
        assert!(value["diagnostics"]["usb_errors"].is_null());
    }

    #[test]
    fn rss_requires_one_valid_kernel_value_and_checked_units() {
        assert_eq!(
            parse_resident_bytes("Name: kvm\nVmRSS:\t1234 kB\n"),
            Some(1234 * 1024)
        );
        for text in [
            "",
            "VmRSS: -1 kB",
            "VmRSS: 4 MB",
            "VmRSS: 1 kB extra",
            "VmRSS: 1 kB\nVmRSS: 2 kB",
            "VmRSS: 18446744073709551615 kB",
        ] {
            assert_eq!(parse_resident_bytes(text), None, "{text}");
        }
    }

    #[test]
    fn unobserved_and_offline_metrics_are_explicitly_unknown() {
        let now = Instant::now();
        let diagnostics = Diagnostics::new(now);
        let initial = diagnostics.snapshot_at(now, None);
        assert!(initial["watchdog"]["last_completed_tick_age_ms"].is_null());
        assert!(initial["process"]["resident_bytes"].is_null());
        assert!(initial["video_observation"]["observed_fps"].is_null());
        diagnostics.observe(now, 10, true);
        diagnostics.observe(now + Duration::from_millis(50), 10, false);
        let offline = diagnostics.snapshot_at(now + Duration::from_millis(100), None);
        assert_eq!(offline["watchdog"]["last_completed_tick_age_ms"], 50);
        assert!(offline["video_observation"]["last_frame_observed_age_ms"].is_null());
        assert!(offline["video_observation"]["observed_fps"].is_null());
        assert!(offline["agent_latency_ms"].is_null());
        assert!(offline["usb_errors"].is_null());
    }

    #[test]
    fn observed_rate_uses_sequence_progress_and_elapsed_monotonic_time() {
        let now = Instant::now();
        let diagnostics = Diagnostics::new(now);
        diagnostics.observe(now, 100, true);
        diagnostics.observe(now + Duration::from_secs(1), 107, true);
        let active = diagnostics.snapshot_at(now + Duration::from_millis(1100), Some(4096));
        assert_eq!(active["video_observation"]["observed_fps"], 7.0);
        assert_eq!(
            active["video_observation"]["last_frame_observed_age_ms"],
            100
        );
        assert_eq!(active["process"]["resident_bytes"], 4096);
        assert_eq!(active["uptime_ms"], 1100);
        diagnostics.observe(now + Duration::from_secs(2), 107, true);
        diagnostics.observe(now + Duration::from_secs(3), 107, true);
        let stalled_frames = diagnostics.snapshot_at(now + Duration::from_secs(3), None);
        assert_eq!(stalled_frames["video_observation"]["observed_fps"], 0.0);
        let stalled_observer = diagnostics.snapshot_at(now + Duration::from_secs(5), None);
        assert!(stalled_observer["video_observation"]["observed_fps"].is_null());
        assert_eq!(
            stalled_observer["watchdog"]["last_completed_tick_age_ms"],
            2000
        );
    }

    #[test]
    fn reversed_sequences_restart_the_rate_window_and_sampling_is_bounded() {
        let now = Instant::now();
        let diagnostics = Diagnostics::new(now);
        for sequence in 1..=100 {
            diagnostics.observe(now + Duration::from_millis(sequence), sequence, true);
        }
        assert_eq!(
            diagnostics.observations.lock().unwrap().samples.len(),
            MAX_SAMPLES
        );
        diagnostics.observe(now + Duration::from_secs(1), 1, true);
        assert!(diagnostics.snapshot_at(now + Duration::from_secs(1), None)["video_observation"]["observed_fps"].is_null());
    }

    #[test]
    fn lifecycle_events_contain_only_fixed_metadata() {
        for event in [
            Event::Started,
            Event::ShutdownRequested,
            Event::Stopped,
            Event::ConsoleUnavailable,
            Event::Failed,
            Event::StorageUnavailable,
            Event::CaptureStateChanged,
        ] {
            let value = event_value(event);
            assert_eq!(value.as_object().unwrap().len(), 4);
            assert_eq!(value["version"], env!("CARGO_PKG_VERSION"));
            assert!(value["event"].as_str().unwrap().contains('_'));
            assert!(value["unix_seconds"].is_u64());
        }
    }
}
