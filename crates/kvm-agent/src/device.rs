//! Read-only Linux device metadata with injectable filesystem roots.
//!
//! A present node does not establish a usable video signal, HID write access or
//! GPIO support. Snapshots retain those distinctions and never fabricate sensor
//! values. The roots must be controlled by the service administrator. They must
//! not be replaced concurrently while a discovery pass is running.

use crate::{AgentError, capture};
use kvm_protocol::{Capability, DeviceState};
use serde::{Deserialize, Serialize};
use std::{
    collections::VecDeque,
    fs,
    io::Read,
    path::{Component, Path, PathBuf},
    time::Instant,
};

pub const SNAPSHOT_VERSION: u8 = 1;
pub const MAX_ATTRIBUTE_BYTES: usize = 4096;
const MAX_CLASS_ENTRIES: usize = 256;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DevicePaths {
    pub sys_root: PathBuf,
    pub dev_root: PathBuf,
    /// A relative path beneath dev_root, or an absolute path inside dev_root.
    pub keyboard_node: PathBuf,
    pub mouse_node: PathBuf,
    /// None enumerates all entries. Some selects one validated class name.
    pub udc: Option<String>,
    pub network_interface: Option<String>,
    pub thermal_zone: Option<String>,
}

impl DevicePaths {
    pub fn new(sys_root: impl Into<PathBuf>, dev_root: impl Into<PathBuf>) -> Self {
        Self {
            sys_root: sys_root.into(),
            dev_root: dev_root.into(),
            keyboard_node: "hidg0".into(),
            mouse_node: "hidg1".into(),
            udc: None,
            network_interface: None,
            thermal_zone: None,
        }
    }

    pub fn validate(&self) -> Result<(), AgentError> {
        if !valid_root(&self.sys_root) || !valid_root(&self.dev_root) {
            return Err(invalid("device_roots_require_absolute_normal_paths"));
        }
        let keyboard = configured_node(&self.dev_root, &self.keyboard_node)?;
        let mouse = configured_node(&self.dev_root, &self.mouse_node)?;
        if keyboard == mouse {
            return Err(invalid("hid_nodes_must_be_distinct"));
        }
        if self.udc.as_deref().is_some_and(|name| !valid_name(name))
            || self
                .network_interface
                .as_deref()
                .is_some_and(|name| !valid_name(name))
            || self
                .thermal_zone
                .as_deref()
                .is_some_and(|name| !numbered_name(name, "thermal_zone"))
        {
            return Err(invalid("invalid_device_class_name"));
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UdcHealth {
    pub name: String,
    pub state: DeviceState,
    pub usb_state: Option<String>,
    pub reason: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NetworkHealth {
    pub interface: String,
    pub state: DeviceState,
    pub operstate: Option<String>,
    pub reason: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ThermalHealth {
    pub zone: String,
    pub state: DeviceState,
    pub millidegrees_celsius: Option<i32>,
    pub reason: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NodePresence {
    pub path: PathBuf,
    pub character_device: bool,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HidHealth {
    pub keyboard: Capability<NodePresence>,
    pub mouse: Capability<NodePresence>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VideoDeviceHealth {
    pub node: PathBuf,
    pub stable_ids: Vec<PathBuf>,
    pub name: Option<String>,
    pub state: DeviceState,
    pub reason: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeviceSnapshot {
    #[serde(deserialize_with = "read_version")]
    pub version: u8,
    /// Elapsed time from this discoverer's monotonic origin. An instant before
    /// the origin has no timestamp. There is no invented wall-clock timestamp.
    pub observed_after_ms: Option<u64>,
    pub udc: Capability<Vec<UdcHealth>>,
    pub video: Capability<Vec<VideoDeviceHealth>>,
    pub hid: Capability<HidHealth>,
    pub network: Capability<Vec<NetworkHealth>>,
    pub thermal: Capability<Vec<ThermalHealth>>,
    pub gpio: Capability<bool>,
}

fn read_version<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<u8, D::Error> {
    let version = u8::deserialize(deserializer)?;
    if version != SNAPSHOT_VERSION {
        return Err(serde::de::Error::custom(
            "unsupported device snapshot version",
        ));
    }
    Ok(version)
}

pub struct DeviceDiscovery {
    paths: DevicePaths,
    origin: Instant,
}

impl DeviceDiscovery {
    pub fn new(paths: DevicePaths, origin: Instant) -> Result<Self, AgentError> {
        paths.validate()?;
        Ok(Self { paths, origin })
    }

    /// Re-read the filesystem every time, retaining no stale sensor values or
    /// device identities between unplugging and re-enumeration.
    pub fn snapshot(&self, now: Instant) -> DeviceSnapshot {
        let sys = resolved_root(&self.paths.sys_root, "sys_root_unavailable");
        let dev = resolved_root(&self.paths.dev_root, "dev_root_unavailable");
        let udc = match &sys {
            Ok(root) => self.udc(root),
            Err(error) => error.capability(),
        };
        let network = match &sys {
            Ok(root) => self.network(root),
            Err(error) => error.capability(),
        };
        let thermal = match &sys {
            Ok(root) => self.thermal(root),
            Err(error) => error.capability(),
        };
        let video = match (&sys, &dev) {
            (Ok(sys), Ok(dev)) => self.video(sys, dev),
            (Err(error), _) | (_, Err(error)) => error.capability(),
        };
        let hid = match &dev {
            Ok(root) => self.hid(root),
            Err(error) => error.capability(),
        };
        DeviceSnapshot {
            version: SNAPSHOT_VERSION,
            observed_after_ms: now
                .checked_duration_since(self.origin)
                .map(|elapsed| elapsed.as_millis().min(u64::MAX as u128) as u64),
            udc,
            video,
            hid,
            network,
            thermal,
            gpio: Capability::unavailable(DeviceState::Unknown, "gpio_disabled"),
        }
    }

    fn udc(&self, root: &Path) -> Capability<Vec<UdcHealth>> {
        let entries = class_entries(root, "class/udc", self.paths.udc.as_deref(), valid_name);
        let entries = match entries {
            Ok(entries) => entries,
            Err(error) => return error.capability(),
        };
        if entries.is_empty() {
            return Capability::unavailable(DeviceState::Offline, "no_udc");
        }
        let records: Vec<_> = entries
            .into_iter()
            .map(|(name, path)| {
                let (state, usb_state, reason) = match read_attribute(root, &path.join("state")) {
                    Ok(value) => {
                        let (state, reason) = match value.as_str() {
                            "configured" => (DeviceState::Available, None),
                            "not attached" => (DeviceState::Offline, Some("usb_disconnected")),
                            "attached" | "powered" | "default" | "addressed" | "suspended" => {
                                (DeviceState::Degraded, Some("usb_not_configured"))
                            }
                            _ => (DeviceState::Degraded, Some("invalid_udc_state")),
                        };
                        (state, Some(value), reason.map(str::to_owned))
                    }
                    Err(error) => (error.state, None, Some(error.reason.into())),
                };
                UdcHealth {
                    name,
                    state,
                    usb_state,
                    reason,
                }
            })
            .collect();
        summarized(
            records.iter().map(|record| record.state),
            "udc_state_incomplete",
            records.clone(),
        )
    }

    fn network(&self, root: &Path) -> Capability<Vec<NetworkHealth>> {
        let entries = class_entries(
            root,
            "class/net",
            self.paths.network_interface.as_deref(),
            valid_name,
        );
        let entries = match entries {
            Ok(entries) => entries,
            Err(error) => return error.capability(),
        };
        if entries.is_empty() {
            return Capability::unavailable(DeviceState::Unknown, "no_network_interfaces");
        }
        let records: Vec<_> = entries
            .into_iter()
            .map(|(interface, path)| {
                let (state, operstate, reason) = match read_attribute(root, &path.join("operstate"))
                {
                    Ok(value) => {
                        let (state, reason) = match value.as_str() {
                            "up" => (DeviceState::Available, None),
                            "down" | "lowerlayerdown" | "notpresent" => {
                                (DeviceState::Offline, Some("network_down"))
                            }
                            "unknown" => (DeviceState::Unknown, Some("network_state_unknown")),
                            "dormant" | "testing" => {
                                (DeviceState::Degraded, Some("network_not_operational"))
                            }
                            _ => (DeviceState::Degraded, Some("invalid_network_state")),
                        };
                        (state, Some(value), reason.map(str::to_owned))
                    }
                    Err(error) => (error.state, None, Some(error.reason.into())),
                };
                NetworkHealth {
                    interface,
                    state,
                    operstate,
                    reason,
                }
            })
            .collect();
        summarized(
            records.iter().map(|record| record.state),
            "network_state_incomplete",
            records.clone(),
        )
    }

    fn thermal(&self, root: &Path) -> Capability<Vec<ThermalHealth>> {
        let entries = class_entries(
            root,
            "class/thermal",
            self.paths.thermal_zone.as_deref(),
            |name| numbered_name(name, "thermal_zone"),
        );
        let entries = match entries {
            Ok(entries) => entries,
            Err(error) => return error.capability(),
        };
        if entries.is_empty() {
            return Capability::unavailable(DeviceState::Unknown, "no_thermal_sensors");
        }
        let records: Vec<_> = entries
            .into_iter()
            .map(|(zone, path)| {
                let reading = read_attribute(root, &path.join("temp"));
                let (state, millidegrees_celsius, reason) = match reading {
                    Ok(value) => match value.parse::<i32>() {
                        Ok(value) if (-40_000..=150_000).contains(&value) => {
                            (DeviceState::Available, Some(value), None)
                        }
                        _ => (
                            DeviceState::Degraded,
                            None,
                            Some("invalid_thermal_reading".into()),
                        ),
                    },
                    Err(error) => (error.state, None, Some(error.reason.into())),
                };
                ThermalHealth {
                    zone,
                    state,
                    millidegrees_celsius,
                    reason,
                }
            })
            .collect();
        summarized(
            records.iter().map(|record| record.state),
            "thermal_state_incomplete",
            records.clone(),
        )
    }

    fn hid(&self, root: &Path) -> Capability<HidHealth> {
        let keyboard = configured_node(&self.paths.dev_root, &self.paths.keyboard_node)
            .expect("paths validated at construction");
        let mouse = configured_node(&self.paths.dev_root, &self.paths.mouse_node)
            .expect("paths validated at construction");
        // Resolve the configured root once per pass. A relative path remains
        // relative to that root even when an administrator supplied a root alias.
        let keyboard = root.join(keyboard.strip_prefix(&self.paths.dev_root).unwrap());
        let mouse = root.join(mouse.strip_prefix(&self.paths.dev_root).unwrap());
        let mut keyboard_health = node_presence(root, &keyboard);
        let mut mouse_health = node_presence(root, &mouse);
        #[cfg(unix)]
        if let (Some(keyboard), Some(mouse)) = (&keyboard_health.value, &mouse_health.value)
            && keyboard.character_device
            && mouse.character_device
            && let (Ok(one), Ok(two)) = (
                fs::symlink_metadata(&keyboard.path),
                fs::symlink_metadata(&mouse.path),
            )
        {
            use std::os::unix::fs::{FileTypeExt, MetadataExt};
            if one.file_type().is_char_device()
                && two.file_type().is_char_device()
                && one.rdev() == two.rdev()
            {
                keyboard_health =
                    Capability::unavailable(DeviceState::Degraded, "hid_nodes_not_distinct");
                mouse_health =
                    Capability::unavailable(DeviceState::Degraded, "hid_nodes_not_distinct");
            }
        }
        let state = combined_state([keyboard_health.state, mouse_health.state]);
        Capability {
            state,
            value: Some(HidHealth {
                keyboard: keyboard_health,
                mouse: mouse_health,
            }),
            reason: Some("hid_node_presence_only".into()),
        }
    }

    fn video(&self, sys: &Path, dev: &Path) -> Capability<Vec<VideoDeviceHealth>> {
        let class = match confined(sys, &sys.join("class/video4linux")) {
            Ok(class) => class,
            Err(error) => return error.capability(),
        };
        let entries = match class_entries(sys, "class/video4linux", None, |name| {
            name.strip_prefix("video").is_some_and(|suffix| {
                !suffix.is_empty() && suffix.bytes().all(|byte| byte.is_ascii_digit())
            })
        }) {
            Ok(entries) => entries,
            Err(error) => return error.capability(),
        };
        // capture::discover reads name attributes. Validate every relevant path
        // first, including normal class symlinks into /sys/devices. Reject any
        // escaping link before delegating discovery. Its name reads then see
        // the already-checked, shorter-than-4-KiB attributes.
        for (_, path) in &entries {
            match read_attribute(sys, &path.join("name")) {
                Ok(_) => {}
                Err(error) if error.reason == "attribute_missing" => {}
                Err(error) => return error.capability(),
            }
        }
        if let Err(error) = validate_video_nodes(dev, &entries) {
            return error.capability();
        }
        let devices = match capture::discover(dev, &class) {
            Ok(devices) => devices,
            Err(_) => {
                return Capability::unavailable(DeviceState::Unknown, "video_discovery_failed");
            }
        };
        if devices.is_empty() {
            return Capability::unavailable(DeviceState::Offline, "no_video_nodes");
        }
        let records: Vec<_> = devices
            .into_iter()
            .map(|device| {
                let node = node_presence(dev, &device.node);
                let (state, reason) = if node.state == DeviceState::Available {
                    (
                        DeviceState::Unknown,
                        Some("capture_signal_not_probed".into()),
                    )
                } else {
                    (node.state, node.reason)
                };
                VideoDeviceHealth {
                    node: device.node,
                    stable_ids: device.stable_ids,
                    name: device.name,
                    state,
                    reason,
                }
            })
            .collect();
        summarized(
            records.iter().map(|record| record.state),
            "capture_signal_not_probed",
            records.clone(),
        )
    }
}

fn invalid(reason: &str) -> AgentError {
    AgentError::InvalidConfiguration(reason.into())
}

fn valid_root(path: &Path) -> bool {
    path.is_absolute()
        && path
            .components()
            .all(|part| matches!(part, Component::RootDir | Component::Normal(_)))
}

fn configured_node(root: &Path, path: &Path) -> Result<PathBuf, AgentError> {
    let relative = if path.is_absolute() {
        path.strip_prefix(root)
            .map_err(|_| invalid("hid_node_outside_dev_root"))?
    } else {
        path
    };
    if relative.as_os_str().is_empty()
        || !relative
            .components()
            .all(|part| matches!(part, Component::Normal(_)))
    {
        return Err(invalid("invalid_hid_node_path"));
    }
    Ok(root.join(relative))
}

fn valid_name(name: &str) -> bool {
    (1..=128).contains(&name.len())
        && name != "."
        && name != ".."
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.' | b':'))
}

fn numbered_name(name: &str, prefix: &str) -> bool {
    name.strip_prefix(prefix).is_some_and(|suffix| {
        !suffix.is_empty() && suffix.len() <= 16 && suffix.bytes().all(|byte| byte.is_ascii_digit())
    })
}

#[derive(Clone, Copy)]
struct ProbeError {
    state: DeviceState,
    reason: &'static str,
}

impl ProbeError {
    fn capability<T>(self) -> Capability<T> {
        Capability::unavailable(self.state, self.reason)
    }
}

fn resolved_root(path: &Path, reason: &'static str) -> Result<PathBuf, ProbeError> {
    let root = fs::canonicalize(path).map_err(|_| ProbeError {
        state: DeviceState::Unknown,
        reason,
    })?;
    if !root.is_dir() {
        return Err(ProbeError {
            state: DeviceState::Unknown,
            reason,
        });
    }
    Ok(root)
}

fn confined(root: &Path, path: &Path) -> Result<PathBuf, ProbeError> {
    let outside = ProbeError {
        state: DeviceState::Degraded,
        reason: "path_outside_root",
    };
    let relative = path.strip_prefix(root).map_err(|_| outside)?;
    let mut pending: VecDeque<_> = relative
        .components()
        .map(|component| component.as_os_str().to_owned())
        .collect();
    let mut current = root.to_path_buf();
    let mut followed = 0;
    while let Some(component) = pending.pop_front() {
        if component == "." {
            continue;
        }
        if component == ".." {
            if current == root {
                return Err(outside);
            }
            current.pop();
            continue;
        }
        let candidate = current.join(&component);
        let metadata = fs::symlink_metadata(&candidate).map_err(|error| ProbeError {
            state: DeviceState::Unknown,
            reason: if error.kind() == std::io::ErrorKind::NotFound {
                "attribute_missing"
            } else {
                "attribute_unavailable"
            },
        })?;
        if !metadata.file_type().is_symlink() {
            current = candidate;
            continue;
        }
        followed += 1;
        if followed > 40 {
            return Err(ProbeError {
                state: DeviceState::Degraded,
                reason: "symlink_limit_exceeded",
            });
        }
        let target = fs::read_link(candidate).map_err(|_| ProbeError {
            state: DeviceState::Unknown,
            reason: "attribute_unavailable",
        })?;
        let target = if target.is_absolute() {
            target
        } else {
            current.join(target)
        };
        let relative = target.strip_prefix(root).map_err(|_| outside)?;
        let components: Vec<_> = relative
            .components()
            .map(|component| component.as_os_str().to_owned())
            .collect();
        for component in components.into_iter().rev() {
            pending.push_front(component);
        }
        current = root.to_path_buf();
    }
    Ok(current)
}

fn validate_video_nodes(dev: &Path, entries: &[(String, PathBuf)]) -> Result<(), ProbeError> {
    for (name, _) in entries {
        match confined(dev, &dev.join(name)) {
            Ok(_) => {}
            Err(error) if error.reason == "attribute_missing" => {}
            Err(error) => return Err(error),
        }
    }
    let by_id = match confined(dev, &dev.join("v4l/by-id")) {
        Ok(path) => path,
        Err(error) if error.reason == "attribute_missing" => return Ok(()),
        Err(error) => return Err(error),
    };
    let aliases = fs::read_dir(by_id).map_err(|_| ProbeError {
        state: DeviceState::Unknown,
        reason: "video_aliases_unavailable",
    })?;
    for (index, alias) in aliases.enumerate() {
        if index >= MAX_CLASS_ENTRIES {
            return Err(ProbeError {
                state: DeviceState::Degraded,
                reason: "video_alias_limit_exceeded",
            });
        }
        let alias = alias.map_err(|_| ProbeError {
            state: DeviceState::Unknown,
            reason: "video_aliases_unavailable",
        })?;
        match confined(dev, &alias.path()) {
            Ok(_) => {}
            Err(error) if error.reason == "attribute_missing" => {}
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

fn read_attribute(root: &Path, path: &Path) -> Result<String, ProbeError> {
    let path = confined(root, path)?;
    if !fs::metadata(&path).is_ok_and(|metadata| metadata.is_file()) {
        return Err(ProbeError {
            state: DeviceState::Degraded,
            reason: "attribute_not_regular_file",
        });
    }
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW | libc::O_CLOEXEC);
    }
    let mut file = options.open(&path).map_err(|_| ProbeError {
        state: DeviceState::Unknown,
        reason: "attribute_unavailable",
    })?;
    if !file.metadata().is_ok_and(|metadata| metadata.is_file()) {
        return Err(ProbeError {
            state: DeviceState::Degraded,
            reason: "attribute_not_regular_file",
        });
    }
    let mut bytes = Vec::new();
    (&mut file)
        .take(MAX_ATTRIBUTE_BYTES as u64)
        .read_to_end(&mut bytes)
        .map_err(|_| ProbeError {
            state: DeviceState::Unknown,
            reason: "attribute_read_failed",
        })?;
    // Reject a completely filled buffer, avoiding even a one-byte overread.
    if bytes.len() == MAX_ATTRIBUTE_BYTES {
        return Err(ProbeError {
            state: DeviceState::Degraded,
            reason: "attribute_too_large",
        });
    }
    let text = String::from_utf8(bytes).map_err(|_| ProbeError {
        state: DeviceState::Degraded,
        reason: "invalid_attribute_encoding",
    })?;
    let text = text.trim();
    if text.is_empty() || text.chars().any(char::is_control) {
        return Err(ProbeError {
            state: DeviceState::Degraded,
            reason: "invalid_attribute_value",
        });
    }
    Ok(text.to_owned())
}

fn class_entries(
    root: &Path,
    class: &str,
    selected: Option<&str>,
    filter: impl Fn(&str) -> bool,
) -> Result<Vec<(String, PathBuf)>, ProbeError> {
    let class = confined(root, &root.join(class))?;
    if let Some(name) = selected {
        let path = class.join(name);
        // Missing configured entries must remain visible as unknown records.
        match confined(root, &path) {
            Ok(path) => return Ok(vec![(name.to_owned(), path)]),
            Err(error) if error.reason == "attribute_missing" => {
                return Ok(vec![(name.to_owned(), path)]);
            }
            Err(error) => return Err(error),
        }
    }
    let entries = fs::read_dir(class).map_err(|_| ProbeError {
        state: DeviceState::Unknown,
        reason: "class_unavailable",
    })?;
    let mut result = Vec::new();
    for (index, entry) in entries.enumerate() {
        if index >= MAX_CLASS_ENTRIES {
            return Err(ProbeError {
                state: DeviceState::Degraded,
                reason: "device_class_limit_exceeded",
            });
        }
        let entry = entry.map_err(|_| ProbeError {
            state: DeviceState::Unknown,
            reason: "class_unavailable",
        })?;
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if filter(&name) {
            result.push((name, confined(root, &entry.path())?));
        }
    }
    result.sort_by(|one, two| one.0.cmp(&two.0));
    Ok(result)
}

fn node_presence(root: &Path, path: &Path) -> Capability<NodePresence> {
    let Some(parent) = path.parent() else {
        return Capability::unavailable(DeviceState::Degraded, "invalid_node_path");
    };
    let parent = match confined(root, parent) {
        Ok(parent) => parent,
        Err(error) => return error.capability(),
    };
    let Some(name) = path.file_name() else {
        return Capability::unavailable(DeviceState::Degraded, "invalid_node_path");
    };
    let path = parent.join(name);
    let metadata = match fs::symlink_metadata(&path) {
        Ok(metadata) => metadata,
        Err(error) => {
            return Capability::unavailable(
                if error.kind() == std::io::ErrorKind::NotFound {
                    DeviceState::Offline
                } else {
                    DeviceState::Unknown
                },
                if error.kind() == std::io::ErrorKind::NotFound {
                    "node_missing"
                } else {
                    "node_metadata_unavailable"
                },
            );
        }
    };
    if metadata.file_type().is_symlink() {
        return Capability::unavailable(DeviceState::Degraded, "node_symlink_not_allowed");
    }
    #[cfg(unix)]
    let character_device = {
        use std::os::unix::fs::FileTypeExt;
        metadata.file_type().is_char_device()
    };
    #[cfg(not(unix))]
    let character_device = false;
    Capability {
        state: if character_device {
            DeviceState::Available
        } else {
            DeviceState::Degraded
        },
        value: Some(NodePresence {
            path,
            character_device,
        }),
        reason: Some(
            if character_device {
                "node_presence_only"
            } else {
                "node_not_character_device"
            }
            .into(),
        ),
    }
}

fn combined_state(states: impl IntoIterator<Item = DeviceState>) -> DeviceState {
    let mut state = DeviceState::Available;
    for next in states {
        state = match (state, next) {
            (DeviceState::Degraded, _) | (_, DeviceState::Degraded) => DeviceState::Degraded,
            (DeviceState::Unknown, _) | (_, DeviceState::Unknown) => DeviceState::Unknown,
            (DeviceState::Offline, _) | (_, DeviceState::Offline) => DeviceState::Offline,
            _ => DeviceState::Available,
        };
    }
    state
}

fn summarized<T>(
    states: impl IntoIterator<Item = DeviceState>,
    reason: &str,
    records: T,
) -> Capability<T> {
    let state = combined_state(states);
    Capability {
        state,
        value: Some(records),
        reason: (state != DeviceState::Available).then(|| reason.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        sync::atomic::{AtomicU64, Ordering},
        time::Duration,
    };

    static NEXT_FIXTURE: AtomicU64 = AtomicU64::new(0);

    struct Fixture(PathBuf);

    impl Fixture {
        fn new() -> Self {
            let root = std::env::temp_dir().join(format!(
                "ohmykvm-device-{}-{}",
                std::process::id(),
                NEXT_FIXTURE.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir(&root).unwrap();
            fs::create_dir(root.join("sys")).unwrap();
            fs::create_dir(root.join("dev")).unwrap();
            Self(root)
        }

        fn paths(&self) -> DevicePaths {
            DevicePaths::new(self.0.join("sys"), self.0.join("dev"))
        }

        fn write(&self, path: &str, contents: impl AsRef<[u8]>) {
            let path = self.0.join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, contents).unwrap();
        }

        fn directory(&self, path: &str) {
            fs::create_dir_all(self.0.join(path)).unwrap();
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn missing_nodes_report_unknown_and_offline_without_sensor_values() {
        let fixture = Fixture::new();
        let now = Instant::now();
        let discovery = DeviceDiscovery::new(fixture.paths(), now).unwrap();
        let snapshot = discovery.snapshot(now);
        assert_eq!(snapshot.version, 1);
        assert_eq!(snapshot.observed_after_ms, Some(0));
        for state in [
            snapshot.udc.state,
            snapshot.video.state,
            snapshot.network.state,
            snapshot.thermal.state,
        ] {
            assert_eq!(state, DeviceState::Unknown);
        }
        let hid = snapshot.hid.value.unwrap();
        assert_eq!(hid.keyboard.state, DeviceState::Offline);
        assert_eq!(hid.mouse.state, DeviceState::Offline);
        assert!(hid.keyboard.value.is_none());
        assert!(hid.mouse.value.is_none());
        assert_eq!(snapshot.gpio.state, DeviceState::Unknown);
        assert_eq!(snapshot.gpio.reason.as_deref(), Some("gpio_disabled"));
        assert!(snapshot.gpio.value.is_none());

        fixture.directory("sys/class/udc");
        fixture.directory("sys/class/video4linux");
        fixture.directory("sys/class/net");
        fixture.directory("sys/class/thermal");
        let snapshot = discovery.snapshot(now + Duration::from_secs(1));
        assert_eq!(snapshot.udc.state, DeviceState::Offline);
        assert_eq!(snapshot.video.state, DeviceState::Offline);
        assert_eq!(snapshot.network.state, DeviceState::Unknown);
        assert_eq!(snapshot.thermal.state, DeviceState::Unknown);
        assert_eq!(snapshot.observed_after_ms, Some(1000));
        assert!(snapshot.thermal.value.is_none());
    }

    #[test]
    fn thermal_boundaries_corruption_and_recovery_never_keep_stale_values() {
        let fixture = Fixture::new();
        let now = Instant::now();
        fixture.write("sys/class/thermal/thermal_zone0/temp", "45000\n");
        let discovery = DeviceDiscovery::new(fixture.paths(), now).unwrap();
        for value in [-40_000, 0, 45_000, 150_000] {
            fixture.write("sys/class/thermal/thermal_zone0/temp", format!("{value}\n"));
            let snapshot = discovery.snapshot(now);
            assert_eq!(snapshot.thermal.state, DeviceState::Available);
            assert_eq!(
                snapshot.thermal.value.unwrap()[0].millidegrees_celsius,
                Some(value)
            );
        }
        for value in [
            "-40001",
            "150001",
            "NaN",
            "45000 junk",
            "",
            "999999999999999999999999999999999999",
        ] {
            fixture.write("sys/class/thermal/thermal_zone0/temp", value);
            let snapshot = discovery.snapshot(now);
            assert_eq!(snapshot.thermal.state, DeviceState::Degraded, "{value}");
            assert_eq!(
                snapshot.thermal.value.unwrap()[0].millidegrees_celsius,
                None
            );
        }
        fixture.write("sys/class/thermal/thermal_zone0/temp", [0xff]);
        assert_eq!(discovery.snapshot(now).thermal.state, DeviceState::Degraded);
        fs::remove_file(fixture.0.join("sys/class/thermal/thermal_zone0/temp")).unwrap();
        let snapshot = discovery.snapshot(now);
        assert_eq!(snapshot.thermal.state, DeviceState::Unknown);
        assert!(
            snapshot.thermal.value.unwrap()[0]
                .millidegrees_celsius
                .is_none()
        );
    }

    #[test]
    fn networks_distinguish_kernel_unknown_down_and_invalid_states() {
        let fixture = Fixture::new();
        let now = Instant::now();
        fixture.write("sys/class/net/eth0/operstate", "unknown\n");
        let mut paths = fixture.paths();
        paths.network_interface = Some("eth0".into());
        let discovery = DeviceDiscovery::new(paths, now).unwrap();
        for (value, state, reason) in [
            (
                "unknown",
                DeviceState::Unknown,
                Some("network_state_unknown"),
            ),
            ("down", DeviceState::Offline, Some("network_down")),
            ("lowerlayerdown", DeviceState::Offline, Some("network_down")),
            ("up", DeviceState::Available, None),
            (
                "dormant",
                DeviceState::Degraded,
                Some("network_not_operational"),
            ),
            (
                "unexpected",
                DeviceState::Degraded,
                Some("invalid_network_state"),
            ),
        ] {
            fixture.write("sys/class/net/eth0/operstate", value);
            let snapshot = discovery.snapshot(now);
            assert_eq!(snapshot.network.state, state);
            let record = &snapshot.network.value.as_ref().unwrap()[0];
            assert_eq!(record.interface, "eth0");
            assert_eq!(record.operstate.as_deref(), Some(value));
            assert_eq!(record.reason.as_deref(), reason);
        }
        fs::remove_file(fixture.0.join("sys/class/net/eth0/operstate")).unwrap();
        let snapshot = discovery.snapshot(now);
        assert_eq!(snapshot.network.state, DeviceState::Unknown);
        assert!(snapshot.network.value.unwrap()[0].operstate.is_none());
    }

    #[test]
    fn udc_configuration_and_disconnect_are_reported_from_kernel_state() {
        let fixture = Fixture::new();
        let now = Instant::now();
        fixture.write("sys/class/udc/fe980000.usb/state", "configured\n");
        let discovery = DeviceDiscovery::new(fixture.paths(), now).unwrap();
        assert_eq!(discovery.snapshot(now).udc.state, DeviceState::Available);
        fixture.write("sys/class/udc/fe980000.usb/state", "not attached\n");
        let snapshot = discovery.snapshot(now);
        assert_eq!(snapshot.udc.state, DeviceState::Offline);
        assert_eq!(
            snapshot.udc.value.unwrap()[0].usb_state.as_deref(),
            Some("not attached")
        );
        fixture.write("sys/class/udc/fe980000.usb/state", "suspended\n");
        assert_eq!(discovery.snapshot(now).udc.state, DeviceState::Degraded);
    }

    #[cfg(unix)]
    #[test]
    fn internal_sysfs_links_are_allowed_and_escaping_attribute_links_are_rejected() {
        use std::os::unix::fs::symlink;
        let fixture = Fixture::new();
        let now = Instant::now();
        fixture.directory("sys/class/thermal");
        fixture.write("sys/devices/virtual/thermal/thermal_zone0/temp", "51000\n");
        symlink(
            "../../devices/virtual/thermal/thermal_zone0",
            fixture.0.join("sys/class/thermal/thermal_zone0"),
        )
        .unwrap();
        let discovery = DeviceDiscovery::new(fixture.paths(), now).unwrap();
        let snapshot = discovery.snapshot(now);
        assert_eq!(
            snapshot.thermal.value.unwrap()[0].millidegrees_celsius,
            Some(51_000)
        );
        let sensor = fixture
            .0
            .join("sys/devices/virtual/thermal/thermal_zone0/temp");
        fs::remove_file(&sensor).unwrap();
        fixture.write("outside-temp", "65000\n");
        symlink(fixture.0.join("outside-temp"), &sensor).unwrap();
        let snapshot = discovery.snapshot(now);
        assert_eq!(snapshot.thermal.state, DeviceState::Degraded);
        let record = &snapshot.thermal.value.as_ref().unwrap()[0];
        assert_eq!(record.reason.as_deref(), Some("path_outside_root"));
        assert!(record.millidegrees_celsius.is_none());
        assert_eq!(
            fs::read_to_string(fixture.0.join("outside-temp")).unwrap(),
            "65000\n"
        );
    }

    #[cfg(unix)]
    #[test]
    fn class_directory_symlink_escapes_are_rejected() {
        use std::os::unix::fs::symlink;
        let fixture = Fixture::new();
        fixture.directory("sys/class");
        fixture.write("outside/eth0/operstate", "up\n");
        symlink(fixture.0.join("outside"), fixture.0.join("sys/class/net")).unwrap();
        let now = Instant::now();
        let snapshot = DeviceDiscovery::new(fixture.paths(), now)
            .unwrap()
            .snapshot(now);
        assert_eq!(snapshot.network.state, DeviceState::Degraded);
        assert_eq!(
            snapshot.network.reason.as_deref(),
            Some("path_outside_root")
        );
        assert!(snapshot.network.value.is_none());
    }

    #[cfg(unix)]
    #[test]
    fn hid_requires_real_character_nodes_and_rejects_final_and_parent_symlinks() {
        use std::os::unix::fs::symlink;
        let fixture = Fixture::new();
        let now = Instant::now();
        fixture.write("dev/hidg0", "ordinary file");
        fixture.write("outside/hidg1", "outside file");
        symlink(fixture.0.join("outside/hidg1"), fixture.0.join("dev/hidg1")).unwrap();
        let snapshot = DeviceDiscovery::new(fixture.paths(), now)
            .unwrap()
            .snapshot(now);
        let hid = snapshot.hid.value.unwrap();
        assert_eq!(hid.keyboard.state, DeviceState::Degraded);
        assert_eq!(
            hid.keyboard.reason.as_deref(),
            Some("node_not_character_device")
        );
        assert!(!hid.keyboard.value.unwrap().character_device);
        assert_eq!(hid.mouse.state, DeviceState::Degraded);
        assert_eq!(
            hid.mouse.reason.as_deref(),
            Some("node_symlink_not_allowed")
        );
        let mut paths = fixture.paths();
        paths.mouse_node = "escaped/hidg1".into();
        symlink(fixture.0.join("outside"), fixture.0.join("dev/escaped")).unwrap();
        let snapshot = DeviceDiscovery::new(paths, now).unwrap().snapshot(now);
        assert_eq!(
            snapshot.hid.value.unwrap().mouse.reason.as_deref(),
            Some("path_outside_root")
        );
    }

    #[cfg(unix)]
    #[test]
    fn video_reenumeration_retains_stable_identity_and_discards_removed_nodes() {
        use std::os::unix::fs::symlink;
        let fixture = Fixture::new();
        fixture.directory("dev/v4l/by-id");
        fixture.write("dev/video0", []);
        fixture.write("sys/class/video4linux/video0/name", "fixture capture\n");
        let stable = fixture.0.join("dev/v4l/by-id/usb-fixture-video-index0");
        symlink("../../video0", &stable).unwrap();
        let stable_normalized = fs::canonicalize(stable.parent().unwrap())
            .unwrap()
            .join(stable.file_name().unwrap());
        let now = Instant::now();
        let discovery = DeviceDiscovery::new(fixture.paths(), now).unwrap();
        let snapshot = discovery.snapshot(now);
        let devices = snapshot.video.value.unwrap();
        assert_eq!(devices.len(), 1);
        assert_eq!(devices[0].name.as_deref(), Some("fixture capture"));
        assert_eq!(devices[0].stable_ids, vec![stable_normalized.clone()]);
        assert_eq!(devices[0].state, DeviceState::Degraded);
        assert_eq!(
            devices[0].reason.as_deref(),
            Some("node_not_character_device")
        );
        fs::remove_file(fixture.0.join("dev/video0")).unwrap();
        assert_eq!(discovery.snapshot(now).video.state, DeviceState::Offline);
        fixture.write("dev/video7", []);
        fixture.write("sys/class/video4linux/video7/name", "renumerated capture\n");
        fs::remove_file(&stable).unwrap();
        symlink("../../video7", &stable).unwrap();
        let devices = discovery.snapshot(now).video.value.unwrap();
        assert_eq!(devices.len(), 1);
        assert_eq!(
            devices[0].node,
            fs::canonicalize(fixture.0.join("dev/video7")).unwrap()
        );
        assert_eq!(devices[0].stable_ids, vec![stable_normalized]);
        assert_eq!(devices[0].name.as_deref(), Some("renumerated capture"));
    }

    #[cfg(unix)]
    #[test]
    fn video_name_and_class_links_cannot_escape_sys_root() {
        use std::os::unix::fs::symlink;
        let fixture = Fixture::new();
        fixture.write("dev/video0", []);
        fixture.directory("sys/class/video4linux/video0");
        fixture.write("outside-name", "hidden outside name\n");
        let name = fixture.0.join("sys/class/video4linux/video0/name");
        symlink(fixture.0.join("outside-name"), &name).unwrap();
        let now = Instant::now();
        let discovery = DeviceDiscovery::new(fixture.paths(), now).unwrap();
        let snapshot = discovery.snapshot(now);
        assert_eq!(snapshot.video.state, DeviceState::Degraded);
        assert_eq!(snapshot.video.reason.as_deref(), Some("path_outside_root"));
        assert!(snapshot.video.value.is_none());
        fs::remove_file(name).unwrap();
        fs::remove_dir(fixture.0.join("sys/class/video4linux/video0")).unwrap();
        fixture.directory("outside-video");
        symlink(
            fixture.0.join("outside-video"),
            fixture.0.join("sys/class/video4linux/video0"),
        )
        .unwrap();
        assert_eq!(
            discovery.snapshot(now).video.reason.as_deref(),
            Some("path_outside_root")
        );
    }

    #[test]
    fn attributes_are_bounded_and_non_regular_attributes_are_rejected() {
        let fixture = Fixture::new();
        let now = Instant::now();
        fixture.write(
            "sys/class/thermal/thermal_zone0/temp",
            vec![b'1'; MAX_ATTRIBUTE_BYTES],
        );
        let discovery = DeviceDiscovery::new(fixture.paths(), now).unwrap();
        let snapshot = discovery.snapshot(now);
        assert_eq!(
            snapshot.thermal.value.unwrap()[0].reason.as_deref(),
            Some("attribute_too_large")
        );
        fs::remove_file(fixture.0.join("sys/class/thermal/thermal_zone0/temp")).unwrap();
        fixture.directory("sys/class/thermal/thermal_zone0/temp");
        let snapshot = discovery.snapshot(now);
        assert_eq!(
            snapshot.thermal.value.unwrap()[0].reason.as_deref(),
            Some("attribute_not_regular_file")
        );
    }

    #[test]
    fn configured_paths_reject_traversal_and_device_aliases() {
        let fixture = Fixture::new();
        for (keyboard, mouse) in [
            ("../outside", "hidg1"),
            ("hidg0", "hidg0"),
            ("/outside/hidg0", "hidg1"),
            (".", "hidg1"),
        ] {
            let mut paths = fixture.paths();
            paths.keyboard_node = keyboard.into();
            paths.mouse_node = mouse.into();
            assert!(DeviceDiscovery::new(paths, Instant::now()).is_err());
        }
        for name in ["../net", ".", "..", "a/b", "space name", "é"] {
            let mut paths = fixture.paths();
            paths.network_interface = Some(name.into());
            assert!(paths.validate().is_err());
        }
        let mut paths = fixture.paths();
        paths.thermal_zone = Some("thermal_zone-1".into());
        assert!(paths.validate().is_err());
        let mut paths = fixture.paths();
        paths.sys_root = "relative".into();
        assert!(paths.validate().is_err());
        let mut paths = fixture.paths();
        paths.keyboard_node = paths.dev_root.join("hidg0");
        assert!(paths.validate().is_ok());
    }

    #[test]
    fn snapshots_have_versioned_round_trips_and_monotonic_optional_time() {
        let fixture = Fixture::new();
        let origin = Instant::now();
        let discovery = DeviceDiscovery::new(fixture.paths(), origin).unwrap();
        let snapshot = discovery.snapshot(origin + Duration::from_millis(1234));
        assert_eq!(snapshot.observed_after_ms, Some(1234));
        let mut document = serde_json::to_value(&snapshot).unwrap();
        assert_eq!(
            serde_json::from_value::<DeviceSnapshot>(document.clone()).unwrap(),
            snapshot
        );
        document["version"] = 2.into();
        assert!(serde_json::from_value::<DeviceSnapshot>(document).is_err());
        assert_eq!(
            discovery
                .snapshot(origin - Duration::from_millis(1))
                .observed_after_ms,
            None
        );
    }

    #[cfg(unix)]
    #[test]
    fn intermediate_symlink_escape_is_rejected_even_when_target_reenters_root() {
        use std::os::unix::fs::symlink;
        let fixture = Fixture::new();
        fixture.directory("sys/class/net");
        fixture.write("sys/devices/eth0/operstate", "up\n");
        fixture.directory("outside");
        symlink(
            fixture.0.join("sys/devices/eth0"),
            fixture.0.join("outside/reenter"),
        )
        .unwrap();
        symlink(
            fixture.0.join("outside/reenter"),
            fixture.0.join("sys/class/net/eth0"),
        )
        .unwrap();
        let now = Instant::now();
        let snapshot = DeviceDiscovery::new(fixture.paths(), now)
            .unwrap()
            .snapshot(now);
        assert_eq!(snapshot.network.state, DeviceState::Degraded);
        assert_eq!(
            snapshot.network.reason.as_deref(),
            Some("path_outside_root")
        );
        assert!(snapshot.network.value.is_none());
    }

    #[cfg(unix)]
    #[test]
    fn fifo_attributes_are_rejected_without_waiting_for_a_writer() {
        use std::{ffi::CString, os::unix::ffi::OsStrExt};
        let fixture = Fixture::new();
        fixture.directory("sys/class/thermal/thermal_zone0");
        let path = fixture.0.join("sys/class/thermal/thermal_zone0/temp");
        let path = CString::new(path.as_os_str().as_bytes()).unwrap();
        // The FIFO exists only under the temporary injected sysroot.
        assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
        let now = Instant::now();
        let snapshot = DeviceDiscovery::new(fixture.paths(), now)
            .unwrap()
            .snapshot(now);
        assert_eq!(snapshot.thermal.state, DeviceState::Degraded);
        assert_eq!(
            snapshot.thermal.value.unwrap()[0].reason.as_deref(),
            Some("attribute_not_regular_file")
        );
    }

    #[cfg(unix)]
    #[test]
    fn video_alias_count_and_escaping_device_nodes_are_rejected_before_discovery() {
        use std::os::unix::fs::symlink;
        let fixture = Fixture::new();
        fixture.directory("dev/v4l/by-id");
        fixture.write("dev/video0", []);
        fixture.write("sys/class/video4linux/video0/name", "capture\n");
        for index in 0..=MAX_CLASS_ENTRIES {
            symlink(
                "../../video0",
                fixture.0.join(format!("dev/v4l/by-id/capture-{index}")),
            )
            .unwrap();
        }
        let now = Instant::now();
        let discovery = DeviceDiscovery::new(fixture.paths(), now).unwrap();
        assert_eq!(
            discovery.snapshot(now).video.reason.as_deref(),
            Some("video_alias_limit_exceeded")
        );
        fs::remove_dir_all(fixture.0.join("dev/v4l/by-id")).unwrap();
        fs::remove_file(fixture.0.join("dev/video0")).unwrap();
        fixture.write("outside-video0", []);
        symlink(
            fixture.0.join("outside-video0"),
            fixture.0.join("dev/video0"),
        )
        .unwrap();
        assert_eq!(
            discovery.snapshot(now).video.reason.as_deref(),
            Some("path_outside_root")
        );
    }
}
