//! Validated server settings persisted independently of process environment.

use kvm_protocol::VideoMode;
use serde::{Deserialize, Serialize};
use std::{error::Error, fmt};

pub const SCHEMA_VERSION: u32 = 1;

const VIDEO_SIZES: &[(u16, u16)] = &[
    (1920, 1080),
    (1600, 1200),
    (1360, 768),
    (1280, 1024),
    (1280, 960),
    (1280, 720),
    (1024, 768),
    (800, 600),
    (720, 576),
    (720, 480),
    (640, 480),
];

pub fn supported_video_mode(mode: &VideoMode) -> bool {
    let Some((mjpg, yuyv)) = VIDEO_SIZES
        .iter()
        .find(|(width, height)| (*width, *height) == (mode.width, mode.height))
        .map(|size| match size {
            (1920, 1080) | (1600, 1200) => (&[10, 20, 25, 30, 50][..], &[5, 10][..]),
            (1360, 768) | (1280, 1024) | (1280, 960) | (1280, 720) | (1024, 768) => {
                (&[10, 20, 30, 50, 60][..], &[10, 20][..])
            }
            (800, 600) => (&[10, 20, 30, 50, 60][..], &[10, 20, 30][..]),
            (720, 576) => (&[10, 20, 25, 30, 50, 60][..], &[10, 20, 25, 50][..]),
            (720, 480) | (640, 480) => (&[10, 20, 30, 50, 60][..], &[10, 20, 30, 60][..]),
            _ => unreachable!(),
        })
    else {
        return false;
    };
    match mode.pixel_format.as_str() {
        "MJPG" => mjpg.contains(&mode.fps),
        "YUYV" => yuyv.contains(&mode.fps),
        _ => false,
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "ConfigurationFields", deny_unknown_fields)]
pub struct ServerConfiguration {
    pub schema_version: u32,
    pub revision: u64,
    pub session_lifetime_seconds: u64,
    pub video_write_timeout_seconds: u64,
    pub audit_retention_events: u32,
    pub video_mode: VideoMode,
    pub max_video_viewers: u32,
    pub max_control_connections: u32,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ConfigurationFields {
    schema_version: u32,
    revision: u64,
    session_lifetime_seconds: u64,
    video_write_timeout_seconds: u64,
    audit_retention_events: u32,
    video_mode: VideoModeFields,
    max_video_viewers: u32,
    max_control_connections: u32,
}

// VideoMode is shared with other protocol messages, so apply strict field
// handling locally without changing that public protocol type.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct VideoModeFields {
    pixel_format: String,
    width: u16,
    height: u16,
    fps: u16,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ConfigurationError {
    pub field: &'static str,
    pub reason: &'static str,
}

impl ConfigurationError {
    pub fn new(field: &'static str, reason: &'static str) -> Self {
        Self { field, reason }
    }
}

impl fmt::Display for ConfigurationError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{} {}", self.field, self.reason)
    }
}

impl Error for ConfigurationError {}

impl Default for ServerConfiguration {
    fn default() -> Self {
        Self {
            schema_version: SCHEMA_VERSION,
            revision: 1,
            session_lifetime_seconds: 28_800,
            video_write_timeout_seconds: 5,
            audit_retention_events: 10_000,
            video_mode: VideoMode {
                pixel_format: "MJPG".into(),
                width: crate::video::WIDTH,
                height: crate::video::HEIGHT,
                fps: crate::video::FPS as u16,
            },
            max_video_viewers: 8,
            max_control_connections: 16,
        }
    }
}

impl ServerConfiguration {
    pub fn validate(&self) -> Result<(), ConfigurationError> {
        if self.schema_version != SCHEMA_VERSION {
            return Err(ConfigurationError::new("schema_version", "must be 1"));
        }
        if !(1..=i64::MAX as u64).contains(&self.revision) {
            return Err(ConfigurationError::new("revision", "is out of range"));
        }
        if !(300..=28_800).contains(&self.session_lifetime_seconds) {
            return Err(ConfigurationError::new(
                "session_lifetime_seconds",
                "must be between 300 and 28800",
            ));
        }
        if !(1..=30).contains(&self.video_write_timeout_seconds) {
            return Err(ConfigurationError::new(
                "video_write_timeout_seconds",
                "must be between 1 and 30",
            ));
        }
        if !(100..=100_000).contains(&self.audit_retention_events) {
            return Err(ConfigurationError::new(
                "audit_retention_events",
                "must be between 100 and 100000",
            ));
        }
        let mode = &self.video_mode;
        if !supported_video_mode(mode) {
            return Err(ConfigurationError::new(
                "video_mode",
                "must use a supported capture format, resolution and frame rate",
            ));
        }
        if !(1..=8).contains(&self.max_video_viewers) {
            return Err(ConfigurationError::new(
                "max_video_viewers",
                "must be between 1 and 8",
            ));
        }
        if !(1..=16).contains(&self.max_control_connections) {
            return Err(ConfigurationError::new(
                "max_control_connections",
                "must be between 1 and 16",
            ));
        }
        Ok(())
    }
}

impl TryFrom<ConfigurationFields> for ServerConfiguration {
    type Error = ConfigurationError;

    fn try_from(fields: ConfigurationFields) -> Result<Self, Self::Error> {
        let configuration = Self {
            schema_version: fields.schema_version,
            revision: fields.revision,
            session_lifetime_seconds: fields.session_lifetime_seconds,
            video_write_timeout_seconds: fields.video_write_timeout_seconds,
            audit_retention_events: fields.audit_retention_events,
            video_mode: VideoMode {
                pixel_format: fields.video_mode.pixel_format,
                width: fields.video_mode.width,
                height: fields.video_mode.height,
                fps: fields.video_mode.fps,
            },
            max_video_viewers: fields.max_video_viewers,
            max_control_connections: fields.max_control_connections,
        };
        configuration.validate()?;
        Ok(configuration)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numeric_boundaries_are_validated_during_deserialization() {
        let defaults = serde_json::to_value(ServerConfiguration::default()).unwrap();
        for (field, minimum, maximum) in [
            ("session_lifetime_seconds", 300, 28_800),
            ("video_write_timeout_seconds", 1, 30),
            ("audit_retention_events", 100, 100_000),
            ("max_video_viewers", 1, 8),
            ("max_control_connections", 1, 16),
            ("revision", 1, i64::MAX as u64),
        ] {
            for value in [minimum, maximum] {
                let mut document = defaults.clone();
                document[field] = value.into();
                assert!(
                    serde_json::from_value::<ServerConfiguration>(document).is_ok(),
                    "{field}={value}"
                );
            }
            for value in [minimum - 1, maximum + 1] {
                let mut document = defaults.clone();
                document[field] = value.into();
                assert!(
                    serde_json::from_value::<ServerConfiguration>(document).is_err(),
                    "{field}={value}"
                );
            }
        }
    }

    #[test]
    fn schema_video_mode_and_unknown_fields_are_rejected() {
        let defaults = serde_json::to_value(ServerConfiguration::default()).unwrap();
        for value in [0, 2] {
            let mut document = defaults.clone();
            document["schema_version"] = value.into();
            assert!(serde_json::from_value::<ServerConfiguration>(document).is_err());
        }
        for (field, value) in [
            ("pixel_format", serde_json::json!("RGB")),
            ("width", serde_json::json!(1)),
            ("height", serde_json::json!(1)),
            ("fps", serde_json::json!(0)),
            ("extra", serde_json::json!(true)),
        ] {
            let mut document = defaults.clone();
            document["video_mode"][field] = value;
            assert!(serde_json::from_value::<ServerConfiguration>(document).is_err());
        }
        let mut document = defaults;
        document["extra"] = true.into();
        assert!(serde_json::from_value::<ServerConfiguration>(document).is_err());
    }

    #[test]
    fn default_round_trip_matches_the_active_simulator() {
        let configuration = ServerConfiguration::default();
        configuration.validate().unwrap();
        let document = serde_json::to_string(&configuration).unwrap();
        assert_eq!(
            serde_json::from_str::<ServerConfiguration>(&document).unwrap(),
            configuration
        );
        assert_eq!(
            (
                configuration.video_mode.width,
                configuration.video_mode.height,
                configuration.video_mode.fps
            ),
            (1280, 720, 10)
        );
    }
}
