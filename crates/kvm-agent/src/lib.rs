//! Hardware-independent device-agent contracts and deterministic fake backends.
//!
//! The server can use these contracts without knowing whether a board is using
//! V4L2, ConfigFS HID, or an isolated GPIO controller.  The fake backends are
//! intentionally useful in CI.  They model absence and write failures instead
//! of silently pretending that a device is present.

use kvm_protocol::{
    Capability, DeviceCapabilities, DeviceState, HidCapability, VideoCapability, VideoMode,
};
use serde::{Deserialize, Serialize};
use std::time::{Duration, Instant};
use thiserror::Error;

mod hid_backend;
pub use hid_backend::{FileHid, HidBackend, HidWatchdog};

#[derive(Clone, Debug, Eq, PartialEq, Error)]
pub enum AgentError {
    #[error("device is offline")]
    Offline,
    #[error("device fault: {0}")]
    Fault(String),
    #[error("invalid configuration: {0}")]
    InvalidConfiguration(String),
    #[error("action is not allowlisted")]
    ActionNotAllowed,
    #[error("action is rate limited")]
    RateLimited,
    #[error("lease is invalid or expired")]
    LeaseInvalid,
    #[error("a control lease is already active")]
    LeaseBusy,
    #[error("input sequence is not increasing")]
    SequenceRejected,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DeviceFault {
    Offline,
    WriteFailed,
    NoFrame,
}

impl DeviceFault {
    fn error(self) -> AgentError {
        match self {
            Self::Offline => AgentError::Offline,
            Self::WriteFailed => AgentError::Fault("write_failed".to_owned()),
            Self::NoFrame => AgentError::Fault("no_frame".to_owned()),
        }
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct CaptureMetrics {
    pub frames: u64,
    pub dropped_frames: u64,
    pub last_frame_at_ms: Option<u64>,
}

/// A V4L2-like capture boundary. A real adapter can implement the same
/// operations while the fake backend gives tests deterministic fault injection.
#[derive(Clone, Debug)]
pub struct FakeCapture {
    mode: VideoMode,
    fault: Option<DeviceFault>,
    next_frame: u64,
    metrics: CaptureMetrics,
}

impl FakeCapture {
    pub fn new(mode: VideoMode) -> Result<Self, AgentError> {
        if mode.width == 0 || mode.height == 0 || mode.fps == 0 || mode.pixel_format.is_empty() {
            return Err(AgentError::InvalidConfiguration(
                "video mode is incomplete".to_owned(),
            ));
        }
        Ok(Self {
            mode,
            fault: None,
            next_frame: 0,
            metrics: CaptureMetrics::default(),
        })
    }

    pub fn mode(&self) -> &VideoMode {
        &self.mode
    }

    pub fn inject_fault(&mut self, fault: Option<DeviceFault>) {
        self.fault = fault;
    }

    pub fn metrics(&self) -> &CaptureMetrics {
        &self.metrics
    }

    pub fn next_frame(&mut self, now_ms: u64) -> Result<Vec<u8>, AgentError> {
        if let Some(fault) = self.fault {
            self.metrics.dropped_frames = self.metrics.dropped_frames.saturating_add(1);
            return Err(fault.error());
        }
        let sequence = self.next_frame;
        self.next_frame = self.next_frame.wrapping_add(1);
        self.metrics.frames = self.metrics.frames.saturating_add(1);
        self.metrics.last_frame_at_ms = Some(now_ms);
        // A tiny deterministic payload is enough for transport and reconnect
        // tests. Real adapters replace this with an MJPEG frame.
        Ok(format!(
            "FAKE-MJPEG frame={sequence} mode={}x{}",
            self.mode.width, self.mode.height
        )
        .into_bytes())
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HidReport {
    pub keyboard: [u8; 8],
    pub mouse: [u8; 4],
}

#[derive(Clone, Debug)]
pub struct MemoryHid {
    online: bool,
    fault: Option<DeviceFault>,
    reports: Vec<HidReport>,
}

impl Default for MemoryHid {
    fn default() -> Self {
        Self {
            online: true,
            fault: None,
            reports: Vec::new(),
        }
    }
}

impl MemoryHid {
    pub fn is_ready(&self) -> bool {
        self.online && self.fault.is_none()
    }

    pub fn set_online(&mut self, online: bool) {
        self.online = online;
    }

    pub fn inject_fault(&mut self, fault: Option<DeviceFault>) {
        self.fault = fault;
    }

    pub fn reports(&self) -> &[HidReport] {
        &self.reports
    }

    pub fn write(&mut self, report: HidReport) -> Result<(), AgentError> {
        if !self.online {
            return Err(AgentError::Offline);
        }
        if let Some(fault) = self.fault {
            return Err(fault.error());
        }
        self.reports.push(report);
        Ok(())
    }

    /// Clear both interfaces before accepting input again. This is also used
    /// after re-enumeration to prevent replaying stale reports.
    pub fn release_all(&mut self) -> Result<(), AgentError> {
        self.write(HidReport {
            keyboard: [0; 8],
            mouse: [0; 4],
        })
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct DeviceSnapshot {
    pub capabilities: DeviceCapabilities,
    pub capture: CaptureMetrics,
    pub hid_reports: usize,
}

/// Stable device discovery state. A real implementation can populate this
/// from UVC, HID, temperature, and UDC probes without changing the API.
#[derive(Clone, Debug)]
pub struct FakeDeviceAgent {
    capture: FakeCapture,
    hid: MemoryHid,
    offline: bool,
}

impl FakeDeviceAgent {
    pub fn new(mode: VideoMode) -> Result<Self, AgentError> {
        Ok(Self {
            capture: FakeCapture::new(mode)?,
            hid: MemoryHid::default(),
            offline: false,
        })
    }

    pub fn capture_mut(&mut self) -> &mut FakeCapture {
        &mut self.capture
    }

    pub fn hid_mut(&mut self) -> &mut MemoryHid {
        &mut self.hid
    }

    pub fn set_offline(&mut self, offline: bool) {
        self.offline = offline;
        self.hid.set_online(!offline);
    }

    pub fn capabilities(&self) -> DeviceCapabilities {
        if self.offline {
            return DeviceCapabilities {
                video: Capability::unavailable(DeviceState::Offline, "device_offline"),
                audio: Capability::unavailable(DeviceState::Offline, "device_offline"),
                hid: Capability::unavailable(DeviceState::Offline, "device_offline"),
                power: Capability::unavailable(DeviceState::Offline, "device_offline"),
            };
        }
        DeviceCapabilities {
            video: Capability::available(VideoCapability {
                transport: "fake-v4l2".to_owned(),
                modes: vec![self.capture.mode().clone()],
            }),
            audio: Capability::unavailable(DeviceState::Unknown, "not_probed"),
            hid: Capability::available(HidCapability {
                keyboard: true,
                relative_mouse: true,
                transport: "fake-hid".to_owned(),
            }),
            power: Capability::unavailable(DeviceState::Unknown, "disabled_by_default"),
        }
    }

    pub fn snapshot(&self) -> DeviceSnapshot {
        DeviceSnapshot {
            capabilities: self.capabilities(),
            capture: self.capture.metrics().clone(),
            hid_reports: self.hid.reports().len(),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PowerAction {
    pub name: String,
    pub pulse: Duration,
    pub minimum_interval: Duration,
}

#[derive(Clone, Debug)]
pub struct PowerAgent {
    actions: Vec<PowerAction>,
    last_action: Option<(Instant, Duration)>,
}

impl PowerAgent {
    pub fn new(actions: Vec<PowerAction>) -> Result<Self, AgentError> {
        let mut names = std::collections::HashSet::new();
        for action in &actions {
            if action.name.trim().is_empty()
                || action.name.trim() != action.name
                || !names.insert(action.name.as_str())
                || action.pulse.is_zero()
                || action.pulse > Duration::from_secs(10)
            {
                return Err(AgentError::InvalidConfiguration(
                    "power action is outside bounds".to_owned(),
                ));
            }
        }
        Ok(Self {
            actions,
            last_action: None,
        })
    }

    pub fn trigger(&mut self, name: &str, now: Instant) -> Result<Duration, AgentError> {
        let action = self
            .actions
            .iter()
            .find(|action| action.name == name)
            .ok_or(AgentError::ActionNotAllowed)?;
        if let Some((at, cooldown)) = self.last_action {
            let minimum_interval = cooldown.max(action.minimum_interval);
            if now
                .checked_duration_since(at)
                .is_none_or(|elapsed| elapsed < minimum_interval)
            {
                return Err(AgentError::RateLimited);
            }
        }
        // Apply the cooldown to every action and keep pulses from overlapping.
        self.last_action = Some((now, action.minimum_interval.max(action.pulse)));
        Ok(action.pulse)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mode() -> VideoMode {
        VideoMode {
            pixel_format: "MJPG".to_owned(),
            width: 1280,
            height: 720,
            fps: 30,
        }
    }

    #[test]
    fn capture_faults_are_visible_and_recovery_is_deterministic() {
        let mut capture = FakeCapture::new(mode()).unwrap();
        assert!(capture.next_frame(10).unwrap().starts_with(b"FAKE-MJPEG"));
        capture.inject_fault(Some(DeviceFault::NoFrame));
        assert_eq!(
            capture.next_frame(20),
            Err(AgentError::Fault("no_frame".to_owned()))
        );
        capture.inject_fault(None);
        capture.next_frame(30).unwrap();
        assert_eq!(capture.metrics().frames, 2);
        assert_eq!(capture.metrics().dropped_frames, 1);
    }

    #[test]
    fn hid_offline_and_release_clear_stale_state() {
        let mut hid = MemoryHid::default();
        hid.write(HidReport {
            keyboard: [1; 8],
            mouse: [2; 4],
        })
        .unwrap();
        hid.release_all().unwrap();
        assert_eq!(
            hid.reports().last().unwrap(),
            &HidReport {
                keyboard: [0; 8],
                mouse: [0; 4]
            }
        );
        hid.set_online(false);
        assert_eq!(hid.release_all(), Err(AgentError::Offline));
    }

    #[test]
    fn capabilities_distinguish_available_unknown_and_offline() {
        let mut agent = FakeDeviceAgent::new(mode()).unwrap();
        assert_eq!(agent.capabilities().video.state, DeviceState::Available);
        assert_eq!(agent.capabilities().audio.state, DeviceState::Unknown);
        agent.set_offline(true);
        assert_eq!(agent.capabilities().video.state, DeviceState::Offline);
        assert_eq!(agent.capabilities().video.value, None);
    }

    #[test]
    fn power_actions_are_allowlisted_and_rate_limited() {
        let start = Instant::now();
        let mut power = PowerAgent::new(vec![PowerAction {
            name: "short_press".to_owned(),
            pulse: Duration::from_millis(120),
            minimum_interval: Duration::from_secs(2),
        }])
        .unwrap();
        assert_eq!(
            power.trigger("short_press", start).unwrap(),
            Duration::from_millis(120)
        );
        assert_eq!(
            power.trigger("short_press", start + Duration::from_secs(1)),
            Err(AgentError::RateLimited)
        );
        assert_eq!(
            power.trigger("unknown", start + Duration::from_secs(3)),
            Err(AgentError::ActionNotAllowed)
        );
        assert!(
            PowerAgent::new(vec![PowerAction {
                name: "bad".into(),
                pulse: Duration::ZERO,
                minimum_interval: Duration::ZERO
            }])
            .is_err()
        );
    }

    #[test]
    fn alternating_power_actions_cannot_bypass_cooldown_or_overlap_pulses() {
        let start = Instant::now();
        let mut power = PowerAgent::new(vec![
            PowerAction {
                name: "short_press".into(),
                pulse: Duration::from_millis(120),
                minimum_interval: Duration::from_secs(2),
            },
            PowerAction {
                name: "reset".into(),
                pulse: Duration::from_secs(3),
                minimum_interval: Duration::ZERO,
            },
        ])
        .unwrap();
        power.trigger("short_press", start).unwrap();
        assert_eq!(
            power.trigger("reset", start + Duration::from_secs(1)),
            Err(AgentError::RateLimited)
        );
        power
            .trigger("reset", start + Duration::from_secs(2))
            .unwrap();
        assert_eq!(
            power.trigger("short_press", start + Duration::from_secs(4)),
            Err(AgentError::RateLimited)
        );
        power
            .trigger("short_press", start + Duration::from_secs(5))
            .unwrap();
        assert_eq!(power.trigger("reset", start), Err(AgentError::RateLimited));
    }

    #[test]
    fn duplicate_and_blank_power_action_names_are_rejected() {
        let action = PowerAction {
            name: "short_press".into(),
            pulse: Duration::from_millis(120),
            minimum_interval: Duration::from_secs(2),
        };
        assert!(PowerAgent::new(vec![action.clone(), action.clone()]).is_err());
        assert!(
            PowerAgent::new(vec![PowerAction {
                name: " ".into(),
                ..action
            }])
            .is_err()
        );
        assert!(
            PowerAgent::new(vec![])
                .unwrap()
                .trigger("short_press", Instant::now())
                .is_err()
        );
    }
}

#[cfg(unix)]
pub mod hid_runtime;

pub mod capture;

#[cfg(unix)]
pub mod v4l2;

#[cfg(unix)]
pub mod capture_transport;

#[cfg(unix)]
pub mod device;

#[cfg(unix)]
pub mod hid_client;

pub mod power;
