//! Versioned wire and agent contracts shared by the control plane and device agents.
use serde::{Deserialize, Serialize};
use thiserror::Error;

pub const PROTOCOL_VERSION: u8 = 1;

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DeviceState {
    Unknown,
    Available,
    Offline,
    Degraded,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Capability<T> {
    pub state: DeviceState,
    pub value: Option<T>,
    pub reason: Option<String>,
}

impl<T> Capability<T> {
    pub fn available(value: T) -> Self {
        Self {
            state: DeviceState::Available,
            value: Some(value),
            reason: None,
        }
    }
    pub fn unavailable(state: DeviceState, reason: impl Into<String>) -> Self {
        Self {
            state,
            value: None,
            reason: Some(reason.into()),
        }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct VideoMode {
    pub pixel_format: String,
    pub width: u16,
    pub height: u16,
    pub fps: u16,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct VideoCapability {
    pub transport: String,
    pub modes: Vec<VideoMode>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct HidCapability {
    pub keyboard: bool,
    pub relative_mouse: bool,
    pub transport: String,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct DeviceCapabilities {
    pub video: Capability<VideoCapability>,
    pub audio: Capability<bool>,
    pub hid: Capability<HidCapability>,
    pub power: Capability<Vec<String>>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct InputMessage {
    pub version: u8,
    #[serde(rename = "type")]
    pub kind: String,
    pub seq: u64,
    pub sent_at: u64,
    pub request_id: String,
    pub lease_id: String,
    #[serde(default)]
    pub payload: serde_json::Value,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct InputReply {
    #[serde(rename = "type")]
    pub kind: String,
    pub request_id: Option<String>,
    pub seq: Option<u64>,
    pub error: Option<ErrorCode>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    InvalidJson,
    InvalidMessage,
    InvalidPayload,
    LeaseInvalid,
    NoLease,
    ControlBusy,
    SequenceRejected,
    KeyRollover,
    InvalidUsage,
    InvalidDelta,
    InvalidButton,
    RateLimited,
    DeviceOffline,
    HidUnavailable,
    Unknown,
}

#[derive(Clone, Debug, Error, Eq, PartialEq)]
pub enum ValidationError {
    #[error("unsupported protocol version")]
    Version,
    #[error("request_id is empty")]
    RequestId,
    #[error("lease_id is empty")]
    LeaseId,
    #[error("sequence must be non-zero")]
    Sequence,
}

impl InputMessage {
    pub fn validate(&self) -> Result<(), ValidationError> {
        if self.version != PROTOCOL_VERSION {
            return Err(ValidationError::Version);
        }
        if self.request_id.trim().is_empty() {
            return Err(ValidationError::RequestId);
        }
        if self.lease_id.trim().is_empty() {
            return Err(ValidationError::LeaseId);
        }
        if self.seq == 0 {
            return Err(ValidationError::Sequence);
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct HealthSnapshot {
    pub state: DeviceState,
    pub last_frame_at_ms: Option<u64>,
    pub dropped_frames: u64,
    pub error: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn input_roundtrip_and_validation_are_versioned() {
        let input = InputMessage {
            version: 1,
            kind: "key_down".into(),
            seq: 4,
            sent_at: 99,
            request_id: "r-4".into(),
            lease_id: "l-1".into(),
            payload: serde_json::json!({"usage": 4}),
        };
        let encoded = serde_json::to_string(&input).unwrap();
        assert_eq!(
            serde_json::from_str::<InputMessage>(&encoded).unwrap(),
            input
        );
        assert!(input.validate().is_ok());
        let mut invalid = input.clone();
        invalid.version = 2;
        assert_eq!(invalid.validate(), Err(ValidationError::Version));
    }
    #[test]
    fn unavailable_capability_never_fakes_a_value() {
        let cap = Capability::<VideoCapability>::unavailable(DeviceState::Offline, "not detected");
        assert_eq!(cap.value, None);
        assert_eq!(cap.state, DeviceState::Offline);
        assert_eq!(serde_json::to_value(cap).unwrap()["reason"], "not detected");
    }
}
