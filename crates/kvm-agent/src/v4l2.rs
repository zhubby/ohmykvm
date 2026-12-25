//! Linux MJPEG capture through the established `v4l2-ctl` utility.
//!
//! Requires v4l-utils at an explicitly configured absolute executable path.
//! Device discovery remains separate. Only a configured `/dev/v4l/by-id` alias
//! is accepted by the production entry point, and its target must be a character
//! device under `/dev`. Offline tests use temporary executable fixtures.
//! Streaming flags are documented in the upstream v4l-utils source at
//! https://github.com/gjasny/v4l-utils/blob/master/utils/v4l2-ctl/v4l2-ctl-streaming.cpp
//! `--stream-to-hdr=-` preserves each buffer boundary even if a JPEG is bad.
use crate::capture::{CaptureBackend, CapturedFrame, JpegReader, MAX_JPEG_BYTES, select_mode};
use crate::{AgentError, CaptureMetrics};
use kvm_protocol::{Capability, DeviceState, VideoCapability, VideoMode};
use std::{
    ffi::OsStr,
    fs,
    io::{self, Read},
    os::fd::{AsFd, AsRawFd, BorrowedFd},
    os::unix::fs::FileTypeExt,
    path::{Path, PathBuf},
    process::{Child, ChildStdout, Command, Stdio},
    thread,
    time::{Duration, Instant},
};

const MAX_COMMAND_OUTPUT: usize = 64 * 1024;
const MAX_MODES: usize = 128;
const POLL_INTERVAL: Duration = Duration::from_millis(5);
const CLEANUP_TIMEOUT: Duration = Duration::from_secs(1);

/// Both ends of the capture socket must agree on the exact mode.
pub fn hardware_video_mode() -> io::Result<VideoMode> {
    let format = std::env::var("OHMYKVM_CAPTURE_FORMAT").unwrap_or_else(|_| "MJPG".into());
    let width = std::env::var("OHMYKVM_CAPTURE_WIDTH")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(1920);
    let height = std::env::var("OHMYKVM_CAPTURE_HEIGHT")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(1080);
    parse_hardware_video_mode(
        Some(OsStr::new(&format)),
        Some(width),
        Some(height),
        std::env::var_os("OHMYKVM_CAPTURE_FPS").as_deref(),
    )
}

/// Read the persisted server selection before falling back to environment
/// defaults. Both services use the same SQLite snapshot, so a restart cannot
/// leave the capture process on a different mode than the control plane.
pub fn configured_video_mode() -> io::Result<VideoMode> {
    let Some(path) = std::env::var_os("OHMYKVM_DATABASE") else {
        return hardware_video_mode();
    };
    let path = PathBuf::from(path);
    if !path.is_file() {
        return hardware_video_mode();
    }
    let connection =
        rusqlite::Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error.to_string()))?;
    let snapshot: String = connection
        .query_row(
            "SELECT snapshot FROM configuration WHERE id = 1",
            [],
            |row| row.get(0),
        )
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error.to_string()))?;
    #[derive(serde::Deserialize)]
    struct StoredConfiguration {
        video_mode: VideoMode,
    }
    let configuration: StoredConfiguration = serde_json::from_str(&snapshot)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error.to_string()))?;
    let mode = configuration.video_mode;
    if !matches!(mode.pixel_format.as_str(), "MJPG" | "YUYV")
        || mode.width == 0
        || mode.height == 0
        || !(1..=240).contains(&mode.fps)
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "stored capture mode is invalid",
        ));
    }
    Ok(mode)
}

fn parse_hardware_video_mode(
    format: Option<&OsStr>,
    width: Option<u16>,
    height: Option<u16>,
    fps: Option<&OsStr>,
) -> io::Result<VideoMode> {
    let format = match format.and_then(OsStr::to_str).unwrap_or("MJPG") {
        value @ ("MJPG" | "YUYV") => value.to_owned(),
        _ => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "capture format must be MJPG or YUYV",
            ));
        }
    };
    let fps = match fps.unwrap_or(OsStr::new("30")).to_str() {
        Some(value) => value
            .parse::<u16>()
            .ok()
            .filter(|value| (1..=60).contains(value))
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "OHMYKVM_CAPTURE_FPS must be between 1 and 60",
                )
            })?,
        _ => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "capture FPS must be an integer",
            ));
        }
    };
    Ok(VideoMode {
        pixel_format: format,
        width: width.filter(|value| *value > 0).unwrap_or(1920),
        height: height.filter(|value| *value > 0).unwrap_or(1080),
        fps,
    })
}

#[derive(Clone, Debug)]
pub struct V4l2Options {
    pub executable: PathBuf,
    pub stable_device: PathBuf,
    pub mode: VideoMode,
    pub max_frame_bytes: usize,
    pub frame_timeout: Duration,
    pub command_timeout: Duration,
}

impl V4l2Options {
    pub fn validate(&self) -> Result<(), AgentError> {
        if !self.executable.is_absolute()
            || !self.stable_device.is_absolute()
            || !(64..=MAX_JPEG_BYTES).contains(&self.max_frame_bytes)
            || self.frame_timeout.is_zero()
            || self.frame_timeout > Duration::from_secs(30)
            || self.command_timeout.is_zero()
            || self.command_timeout > Duration::from_secs(30)
        {
            return Err(AgentError::InvalidConfiguration(
                "invalid_v4l2_options".into(),
            ));
        }
        select_mode(&self.mode, std::slice::from_ref(&self.mode))?;
        if !fs::metadata(&self.executable).is_ok_and(|metadata| metadata.is_file()) {
            return Err(AgentError::InvalidConfiguration(
                "v4l2_executable_unavailable".into(),
            ));
        }
        Ok(())
    }
}

pub struct V4l2Capture {
    options: V4l2Options,
    node: PathBuf,
    process: Option<Child>,
    reader: Option<JpegReader<ChildStdout>>,
    metrics: CaptureMetrics,
    state: DeviceState,
    reason: Option<String>,
    origin: Instant,
    supported_modes: Vec<VideoMode>,
}

impl V4l2Capture {
    pub fn open(options: V4l2Options, now: Instant) -> Result<Self, AgentError> {
        linux_required()?;
        options.validate()?;
        let node = validated_device(&options.stable_device, Path::new("/dev"))?;
        Self::open_validated(options, node, now)
    }

    fn open_validated(
        options: V4l2Options,
        node: PathBuf,
        now: Instant,
    ) -> Result<Self, AgentError> {
        options.validate()?;
        let mut capture = Self {
            options,
            node,
            process: None,
            reader: None,
            metrics: CaptureMetrics::default(),
            state: DeviceState::Unknown,
            reason: Some("waiting_for_frame".into()),
            origin: now,
            supported_modes: Vec::new(),
        };
        capture.start(now)?;
        Ok(capture)
    }

    /// Revalidate the configured alias, negotiate again, and discard old bytes.
    /// Reconnection never replays buffered frames from the previous process.
    pub fn reconnect(&mut self, now: Instant) -> Result<(), AgentError> {
        linux_required()?;
        self.stop();
        self.node = match validated_device(&self.options.stable_device, Path::new("/dev")) {
            Ok(node) => node,
            Err(error) => {
                self.mark_failure("capture_offline", true);
                return Err(error);
            }
        };
        self.start(now)
    }

    fn start(&mut self, now: Instant) -> Result<(), AgentError> {
        self.stop();
        match self.start_process(now) {
            Ok(()) => Ok(()),
            Err(error) => {
                let reason = match &error {
                    AgentError::Fault(reason) | AgentError::InvalidConfiguration(reason) => {
                        reason.as_str()
                    }
                    _ => "capture_offline",
                };
                self.mark_failure(reason, matches!(error, AgentError::Offline));
                Err(error)
            }
        }
    }

    fn start_process(&mut self, now: Instant) -> Result<(), AgentError> {
        let supported = enumerate_validated(&self.options, &self.node)?;
        select_mode(&self.options.mode, &supported)?;
        self.supported_modes = supported.clone();
        let format = format!(
            "--set-fmt-video=width={},height={},pixelformat={}",
            self.options.mode.width, self.options.mode.height, self.options.mode.pixel_format
        );
        let rate = format!("--set-parm={}", self.options.mode.fps);
        let output = command_output(
            &self.options,
            &self.node,
            &[&format, &rate, "--get-fmt-video", "--get-parm"],
        )?;
        let negotiated = parse_negotiated_mode(&output)?;
        if negotiated != self.options.mode {
            return Err(AgentError::Fault("negotiated_mode_mismatch".into()));
        }
        // Stream the mode negotiated above. With v4l-utils 1.22.1, --set-parm
        // prints a status line to stdout even in silent mode, corrupting the
        // first JPEG. Repeating only --set-fmt-video can reset the frame rate.
        let mut child = command(&self.options, &self.node)
            .args(["--stream-mmap=3", "--stream-poll", "--stream-to-hdr=-"])
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|_| AgentError::Fault("capture_spawn_failed".into()))?;
        let stdout = match child.stdout.take() {
            Some(stdout) => stdout,
            None => {
                terminate(child);
                return Err(AgentError::Fault("capture_pipe_unavailable".into()));
            }
        };
        if nonblocking(&stdout).is_err() {
            terminate(child);
            return Err(AgentError::Fault("capture_pipe_nonblocking_failed".into()));
        }
        let now = now.max(Instant::now());
        let reader = match JpegReader::new(
            stdout,
            self.options.mode.clone(),
            &supported,
            self.options.max_frame_bytes,
            self.options.frame_timeout,
            now,
        ) {
            Ok(reader) => reader,
            Err(error) => {
                terminate(child);
                return Err(error);
            }
        };
        self.process = Some(child);
        self.reader = Some(reader.with_v4l2_headers());
        self.state = DeviceState::Unknown;
        self.reason = Some("waiting_for_frame".into());
        Ok(())
    }

    fn mark_failure(&mut self, reason: &str, offline: bool) {
        self.metrics.dropped_frames = self.metrics.dropped_frames.saturating_add(1);
        self.disable(reason, offline);
    }

    fn disable(&mut self, reason: &str, offline: bool) {
        self.stop();
        self.state = if offline {
            DeviceState::Offline
        } else {
            DeviceState::Degraded
        };
        self.reason = Some(reason.into());
    }

    fn stop(&mut self) {
        // Drop the pipe and all buffered frames before the next process starts.
        self.reader = None;
        if let Some(child) = self.process.take() {
            terminate(child);
        }
    }
}

impl Drop for V4l2Capture {
    fn drop(&mut self) {
        self.stop();
    }
}

impl CaptureBackend for V4l2Capture {
    fn frame_fd(&self) -> Option<BorrowedFd<'_>> {
        self.reader.as_ref().map(AsFd::as_fd)
    }
    fn mode(&self) -> &VideoMode {
        &self.options.mode
    }
    fn metrics(&self) -> &CaptureMetrics {
        &self.metrics
    }
    fn capability(&self) -> Capability<VideoCapability> {
        if self.state == DeviceState::Available {
            Capability::available(VideoCapability {
                transport: "v4l2-ctl".into(),
                modes: self.supported_modes.clone(),
            })
        } else {
            Capability::unavailable(self.state, self.reason.as_deref().unwrap_or("unknown"))
        }
    }
    fn poll_frame(&mut self, now: Instant) -> Result<Option<CapturedFrame>, AgentError> {
        let Some(reader) = self.reader.as_mut() else {
            return Err(AgentError::Offline);
        };
        // A single poll can discard multiple malformed packets before
        // delivering the next image. The reader also counts terminal faults.
        let before = reader.metrics().dropped_frames;
        let result = reader.poll_pipe_frame(now);
        let dropped = reader.metrics().dropped_frames - before;
        self.metrics.dropped_frames = self.metrics.dropped_frames.saturating_add(dropped);
        match result {
            Ok(Some(mut frame)) => {
                self.metrics.frames = self.metrics.frames.saturating_add(1);
                self.metrics.last_frame_at_ms = Some(
                    now.saturating_duration_since(self.origin)
                        .as_millis()
                        .min(u64::MAX as u128) as u64,
                );
                frame.sequence = self.metrics.frames;
                self.state = DeviceState::Available;
                self.reason = None;
                Ok(Some(frame))
            }
            Ok(None) => {
                // A failed utility can otherwise appear as an indefinite no-frame
                // condition if another process kept its stdout pipe open.
                if self.process.as_mut().is_some_and(|child| {
                    child
                        .try_wait()
                        .is_ok_and(|status| status.is_some_and(|status| !status.success()))
                }) {
                    self.mark_failure("capture_process_failed", true);
                    Err(AgentError::Offline)
                } else {
                    Ok(None)
                }
            }
            Err(error) => {
                let offline = matches!(error, AgentError::Offline);
                let reason = match &error {
                    AgentError::Fault(reason) => reason.as_str(),
                    _ => "capture_offline",
                };
                self.disable(reason, offline);
                Err(error)
            }
        }
    }
}

/// Enumerate discrete modes advertised by the selected Linux capture device.
pub fn enumerate(options: &V4l2Options) -> Result<Vec<VideoMode>, AgentError> {
    linux_required()?;
    options.validate()?;
    let node = validated_device(&options.stable_device, Path::new("/dev"))?;
    enumerate_validated(options, &node)
}

fn linux_required() -> Result<(), AgentError> {
    if cfg!(target_os = "linux") {
        Ok(())
    } else {
        Err(AgentError::InvalidConfiguration(
            "v4l2_requires_linux".into(),
        ))
    }
}

fn enumerate_validated(options: &V4l2Options, node: &Path) -> Result<Vec<VideoMode>, AgentError> {
    parse_discrete_modes(&command_output(options, node, &["--list-formats-ext"])?)
}

fn validated_device(stable_id: &Path, dev_root: &Path) -> Result<PathBuf, AgentError> {
    let root = fs::canonicalize(dev_root).map_err(|_| AgentError::Offline)?;
    let directory = root.join("v4l/by-id");
    let stable_parent = stable_id
        .parent()
        .and_then(|parent| fs::canonicalize(parent).ok())
        .ok_or(AgentError::Offline)?;
    let canonical_directory = fs::canonicalize(directory).map_err(|_| AgentError::Offline)?;
    if stable_parent != canonical_directory || !canonical_directory.starts_with(&root) {
        return Err(AgentError::InvalidConfiguration(
            "stable_v4l2_by_id_required".into(),
        ));
    }
    if !fs::symlink_metadata(stable_id).is_ok_and(|metadata| metadata.file_type().is_symlink()) {
        return Err(AgentError::InvalidConfiguration(
            "stable_v4l2_by_id_required".into(),
        ));
    }
    let node = fs::canonicalize(stable_id).map_err(|_| AgentError::Offline)?;
    if !node.starts_with(&root)
        || !fs::metadata(&node).is_ok_and(|metadata| metadata.file_type().is_char_device())
    {
        return Err(AgentError::InvalidConfiguration(
            "v4l2_character_device_required".into(),
        ));
    }
    Ok(node)
}

fn command(options: &V4l2Options, node: &Path) -> Command {
    #[cfg(not(test))]
    let mut command = Command::new(&options.executable);
    #[cfg(test)]
    let mut command = {
        // Inject the explicit host interpreter for offline fixture scripts.
        // Production invokes only the configured executable directly.
        let mut command = Command::new("/bin/sh");
        command.arg(&options.executable);
        command
    };
    // No shell, search path, loader injection or locale-dependent output.
    command
        .env_clear()
        .env("LC_ALL", "C")
        .arg("--device")
        .arg(node)
        .stdin(Stdio::null());
    command
}

fn command_output(
    options: &V4l2Options,
    node: &Path,
    arguments: &[&str],
) -> Result<String, AgentError> {
    let mut child = command(options, node)
        .args(arguments)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| AgentError::Fault("v4l2_command_spawn_failed".into()))?;
    let mut output = match child.stdout.take() {
        Some(stdout) => stdout,
        None => {
            terminate(child);
            return Err(AgentError::Fault("v4l2_command_pipe_failed".into()));
        }
    };
    if nonblocking(&output).is_err() {
        terminate(child);
        return Err(AgentError::Fault("v4l2_command_pipe_failed".into()));
    }
    let began = Instant::now();
    let mut bytes = Vec::new();
    let result = loop {
        if began.elapsed() >= options.command_timeout {
            break Err(AgentError::Fault("v4l2_command_timeout".into()));
        }
        let mut buffer = [0u8; 4096];
        match output.read(&mut buffer) {
            Ok(0) => match child.try_wait() {
                Ok(Some(status)) if status.success() => {
                    break String::from_utf8(bytes)
                        .map_err(|_| AgentError::Fault("invalid_v4l2_output".into()));
                }
                Ok(Some(_)) => break Err(AgentError::Fault("v4l2_command_failed".into())),
                Ok(None) => {}
                Err(_) => break Err(AgentError::Fault("v4l2_command_wait_failed".into())),
            },
            Ok(count) => {
                if bytes.len() + count > MAX_COMMAND_OUTPUT {
                    break Err(AgentError::Fault("v4l2_output_too_large".into()));
                }
                bytes.extend_from_slice(&buffer[..count]);
                continue;
            }
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                ) => {}
            Err(_) => break Err(AgentError::Fault("v4l2_command_read_failed".into())),
        }
        thread::sleep(POLL_INTERVAL);
    };
    terminate(child);
    result
}

fn nonblocking(stream: &impl AsRawFd) -> io::Result<()> {
    let fd = stream.as_raw_fd();
    // fcntl accesses an owned, live descriptor and preserves its existing flags.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn terminate(mut child: Child) {
    if child.try_wait().is_ok_and(|status| status.is_some()) {
        return;
    }
    let _ = child.kill();
    let began = Instant::now();
    while began.elapsed() < CLEANUP_TIMEOUT {
        match child.try_wait() {
            Ok(Some(_)) | Err(_) => return,
            Ok(None) => thread::sleep(POLL_INTERVAL),
        }
    }
    // Killing a process in uninterruptible kernel I/O may take longer than the
    // deadline. Reap it outside the caller's deadline thread when it exits.
    thread::spawn(move || {
        let _ = child.wait();
    });
}

fn output_error() -> AgentError {
    AgentError::Fault("invalid_v4l2_output".into())
}

fn integer_fps(value: &str) -> Option<u16> {
    let fps: f64 = value.parse().ok()?;
    if !fps.is_finite() || !(1.0..=240.0).contains(&fps) || (fps - fps.round()).abs() > 0.001 {
        return None;
    }
    Some(fps.round() as u16)
}

/// Parse bounded, discrete MJPG entries. Fractional rates and stepwise ranges
/// are intentionally unrepresentable by the current integer VideoMode schema.
pub fn parse_discrete_modes(output: &str) -> Result<Vec<VideoMode>, AgentError> {
    if output.len() > MAX_COMMAND_OUTPUT {
        return Err(output_error());
    }
    let mut pixel_format = None::<String>;
    let mut size = None;
    let mut modes = Vec::new();
    for line in output.lines().map(str::trim) {
        if let Some((_, rest)) = line.split_once("]: '") {
            pixel_format = rest.split_once('\'').and_then(|(format, _)| {
                matches!(format, "MJPG" | "YUYV").then(|| format.to_owned())
            });
            size = None;
            continue;
        }
        let Some(pixel_format) = pixel_format.as_deref() else {
            continue;
        };
        if let Some(rest) = line.strip_prefix("Size: ") {
            size = None;
            if let Some(value) = rest.strip_prefix("Discrete ") {
                if let Some((width, height)) = value.split_once('x') {
                    let width = width.parse::<u16>().map_err(|_| output_error())?;
                    let height = height.parse::<u16>().map_err(|_| output_error())?;
                    if width == 0 || height == 0 {
                        return Err(output_error());
                    }
                    size = Some((width, height));
                } else {
                    return Err(output_error());
                }
            }
            continue;
        }
        if line.starts_with("Interval: Discrete ") {
            let Some((width, height)) = size else {
                continue;
            };
            let fps_text = line
                .rsplit_once('(')
                .and_then(|(_, value)| value.strip_suffix(" fps)"));
            let Some(fps) = fps_text.and_then(integer_fps) else {
                continue;
            };
            let mode = VideoMode {
                pixel_format: pixel_format.into(),
                width,
                height,
                fps,
            };
            if !modes.contains(&mode) {
                if modes.len() >= MAX_MODES {
                    return Err(AgentError::Fault("v4l2_too_many_modes".into()));
                }
                modes.push(mode);
            }
        }
    }
    if modes.is_empty() {
        return Err(AgentError::Fault("no_supported_capture_modes".into()));
    }
    Ok(modes)
}

pub fn parse_negotiated_mode(output: &str) -> Result<VideoMode, AgentError> {
    if output.len() > MAX_COMMAND_OUTPUT {
        return Err(output_error());
    }
    let mut dimensions = None;
    let mut format = None;
    let mut fps = None;
    for line in output.lines().map(str::trim) {
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        let value = value.trim();
        match key.trim() {
            "Width/Height" => {
                if dimensions.is_some() {
                    return Err(output_error());
                }
                let (width, height) = value.split_once('/').ok_or_else(output_error)?;
                dimensions = Some((
                    width.parse::<u16>().map_err(|_| output_error())?,
                    height.parse::<u16>().map_err(|_| output_error())?,
                ));
            }
            "Pixel Format" => {
                if format.is_some() {
                    return Err(output_error());
                }
                format = value
                    .strip_prefix('\'')
                    .and_then(|value| value.split_once('\''))
                    .map(|(value, _)| value.to_owned());
            }
            "Frames per second" => {
                if fps.is_some() {
                    return Err(output_error());
                }
                fps = value.split_whitespace().next().and_then(integer_fps);
            }
            _ => {}
        }
    }
    let (width, height) = dimensions.ok_or_else(output_error)?;
    let mode = VideoMode {
        pixel_format: format.ok_or_else(output_error)?,
        width,
        height,
        fps: fps.ok_or_else(output_error)?,
    };
    select_mode(&mode, std::slice::from_ref(&mode))?;
    Ok(mode)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        os::unix::fs::{PermissionsExt, symlink},
        sync::Mutex,
        sync::atomic::{AtomicU64, Ordering},
    };
    static NEXT: AtomicU64 = AtomicU64::new(1);
    static PROCESS_TEST: Mutex<()> = Mutex::new(());
    const MODES: &str = "ioctl: VIDIOC_ENUM_FMT\n\tType: Video Capture\n\t[0]: 'MJPG' (Motion-JPEG, compressed)\n\t\tSize: Discrete 2x2\n\t\t\tInterval: Discrete 0.100s (10.000 fps)\n";
    const NEGOTIATED: &str = "Format Video Capture:\n\tWidth/Height      : 2/2\n\tPixel Format      : 'MJPG' (Motion-JPEG)\nStreaming Parameters Video Capture:\n\tFrames per second: 10.000 (10/1)\n";
    // Generated offline from a2x2 BMP through the host JPEG encoder.
    const JPEG_HEX: &str = "ffd8ffe000104a46494600010100004800480000ffe1004c4578696600004d4d002a00000008000187690004000000010000001a000000000003a00100030000000100010000a00200040000000100000002a0030004000000010000000200000000ffed003850686f746f73686f7020332e30003842494d04040000000000003842494d0425000000000010d41d8cd98f00b204e9800998ecf8427effc00011080002000203012200021101031101ffc4001f0000010501010101010100000000000000000102030405060708090a0bffc400b5100002010303020403050504040000017d01020300041105122131410613516107227114328191a1082342b1c11552d1f02433627282090a161718191a25262728292a3435363738393a434445464748494a535455565758595a636465666768696a737475767778797a838485868788898a92939495969798999aa2a3a4a5a6a7a8a9aab2b3b4b5b6b7b8b9bac2c3c4c5c6c7c8c9cad2d3d4d5d6d7d8d9dae1e2e3e4e5e6e7e8e9eaf1f2f3f4f5f6f7f8f9faffc4001f0100030101010101010101010000000000000102030405060708090a0bffc400b51100020102040403040705040400010277000102031104052131061241510761711322328108144291a1b1c109233352f0156272d10a162434e125f11718191a262728292a35363738393a434445464748494a535455565758595a636465666768696a737475767778797a82838485868788898a92939495969798999aa2a3a4a5a6a7a8a9aab2b3b4b5b6b7b8b9bac2c3c4c5c6c7c8c9cad2d3d4d5d6d7d8d9dae2e3e4e5e6e7e8e9eaf2f3f4f5f6f7f8f9faffdb004300020202020202030202030503030305060505050506080606060606080a0808080808080a0a0a0a0a0a0a0a0c0c0c0c0c0c0e0e0e0e0e0f0f0f0f0f0f0f0f0f0fffdb00430102020204040407040407100b090b1010101010101010101010101010101010101010101010101010101010101010101010101010101010101010101010101010ffdd00040001ffda000c03010002110311003f00f5ef87fe3cf1c69be02f0de9da7788b51b5b4b5d32ce28618aee648e38d21455445560155400000300702bafff008593f113fe869d57ff0003a7ff00e2ebc97c19ff00227e85ff005e16bffa296ba5a00fffd9";
    struct Fixture {
        root: PathBuf,
        executable: PathBuf,
        node: PathBuf,
    }
    impl Fixture {
        fn new() -> Self {
            let root = std::env::temp_dir().join(format!(
                "ohmykvm-v4l2-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir(&root).unwrap();
            let executable = root.join("v4l2-ctl-fixture");
            let node = root.join("video0");
            fs::write(&node, []).unwrap();
            let mut fixture = Self {
                root,
                executable,
                node,
            };
            fixture.script("frame");
            fixture
        }
        fn script(&mut self, behavior: &str) {
            let legal_root = self
                .root
                .display()
                .to_string()
                .replace('\\', "\\\\")
                .replace('"', "\\\"");
            let jpeg: Vec<_> = JPEG_HEX
                .as_bytes()
                .as_chunks::<2>()
                .0
                .iter()
                .map(|pair| u8::from_str_radix(std::str::from_utf8(pair).unwrap(), 16).unwrap())
                .collect();
            let encoded: String = (jpeg.len() as u32)
                .to_be_bytes()
                .iter()
                .chain(&jpeg)
                .map(|byte| format!("\\{byte:03o}"))
                .collect();
            let frame = format!("printf 'rdhV{encoded}'");
            let damaged = format!("{frame}\nprintf 'rdhV\\000\\000\\000\\003bad'\n{frame}");
            let stream = match behavior {
                "frame" => frame.as_str(),
                "damaged" => damaged.as_str(),
                "truncated" => {
                    "printf 'rdhV\\000\\000\\000\\160\\377\\330\\377\\300\\000\\013\\010'"
                }
                "failed" => "exit 7",
                "silent" => "exec /bin/sleep 30",
                "commands_timeout" => "exec /bin/sleep 30",
                "commands_large" => {
                    "while true; do printf 'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa'; done"
                }
                "mismatch" | "unsupported" => "exit 9",
                _ => unreachable!(),
            };
            let modes = if behavior == "unsupported" {
                MODES.replace("10.000", "30.000")
            } else {
                MODES.to_owned()
            };
            let negotiated = if behavior == "mismatch" {
                NEGOTIATED.replace("2/2", "4/4")
            } else {
                NEGOTIATED.to_owned()
            };
            let early = match behavior {
                "commands_timeout" | "commands_large" => stream,
                _ => "",
            };
            let text = format!(
                "#!/bin/sh\nset -eu\nroot=\"{legal_root}\"\nprintf '%s\\n' \"$*\" >> \"$root/args\"\n{early}\ncase \"$*\" in\n*--list-formats-ext*) cat <<'MODES'\n{modes}MODES\n;;\n*--get-fmt-video*) cat <<'MODE'\n{negotiated}MODE\n;;\n*--stream-to-hdr=-*) printf '%s' \"$$\" > \"$root/pid\"\n{stream}\n;;\n*) exit 8;;\nesac\n"
            );
            // env_clear intentionally removes PATH, so fixtures also use explicit
            // utilities instead of inheriting command-search behavior.
            let text = text.replace("cat <<", "/bin/cat <<");
            fs::write(&self.executable, text).unwrap();
            fs::set_permissions(&self.executable, fs::Permissions::from_mode(0o700)).unwrap();
        }
        fn options(&self) -> V4l2Options {
            V4l2Options {
                executable: self.executable.clone(),
                stable_device: self.node.clone(),
                mode: mode(),
                max_frame_bytes: 1024,
                frame_timeout: Duration::from_secs(3),
                command_timeout: Duration::from_secs(3),
            }
        }
        fn open(&self, now: Instant) -> Result<V4l2Capture, AgentError> {
            V4l2Capture::open_validated(self.options(), self.node.clone(), now)
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }
    fn mode() -> VideoMode {
        VideoMode {
            pixel_format: "MJPG".into(),
            width: 2,
            height: 2,
            fps: 10,
        }
    }
    fn next_frame(capture: &mut V4l2Capture) -> Result<CapturedFrame, AgentError> {
        let began = Instant::now();
        loop {
            if let Some(frame) = capture.poll_frame(Instant::now())? {
                return Ok(frame);
            }
            assert!(began.elapsed() < Duration::from_secs(5));
            thread::sleep(Duration::from_millis(5));
        }
    }
    #[test]
    fn hardware_fps_defaults_to_thirty_and_only_accepts_supported_rates() {
        let default = parse_hardware_video_mode(None, None, None, None).unwrap();
        assert_eq!(default.pixel_format, "MJPG");
        assert_eq!(
            (default.width, default.height, default.fps),
            (1920, 1080, 30)
        );
        for (value, fps) in [("10", 10), ("20", 20), ("30", 30)] {
            let mode =
                parse_hardware_video_mode(None, None, None, Some(OsStr::new(value))).unwrap();
            assert_eq!(
                mode,
                VideoMode {
                    fps,
                    ..default.clone()
                }
            );
        }
        for value in ["", "0", "61", "29.97", "invalid"] {
            let error =
                parse_hardware_video_mode(None, None, None, Some(OsStr::new(value))).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        }
        assert_eq!(
            parse_hardware_video_mode(
                Some(OsStr::new("YUYV")),
                Some(640),
                Some(480),
                Some(OsStr::new("30"))
            )
            .unwrap(),
            VideoMode {
                pixel_format: "YUYV".into(),
                width: 640,
                height: 480,
                fps: 30
            }
        );
    }

    #[test]
    fn modes_follow_format_sections_and_reject_unrepresentable_values() {
        let output = format!(
            "{}\t\t\tInterval: Discrete 0.033s (29.970 fps)\n\t[1]: 'YUYV' (YUYV)\n\t\tSize: Discrete 640x480\n\t\t\tInterval: Discrete 0.033s (30.000 fps)\n",
            MODES
        );
        assert_eq!(
            parse_discrete_modes(&output).unwrap(),
            vec![
                mode(),
                VideoMode {
                    pixel_format: "YUYV".into(),
                    width: 640,
                    height: 480,
                    fps: 30
                }
            ]
        );
        assert!(parse_discrete_modes(&MODES.replace("2x2", "0x2")).is_err());
        assert!(parse_discrete_modes("[0]: 'YUYV' (YUYV)\n").is_err());
        assert!(parse_discrete_modes(&"x".repeat(MAX_COMMAND_OUTPUT + 1)).is_err());
        let mut many = "[0]: 'MJPG' (Motion-JPEG)\n".to_owned();
        for width in 1..=129 {
            many.push_str(&format!(
                "Size: Discrete {width}x2\nInterval: Discrete 0.100s (10.000 fps)\n"
            ));
        }
        assert_eq!(
            parse_discrete_modes(&many).unwrap_err(),
            AgentError::Fault("v4l2_too_many_modes".into())
        );
    }
    #[test]
    fn negotiated_fields_are_required_unambiguous_and_exact() {
        assert_eq!(parse_negotiated_mode(NEGOTIATED).unwrap(), mode());
        assert_eq!(
            parse_negotiated_mode(&NEGOTIATED.replace("MJPG", "YUYV"))
                .unwrap()
                .pixel_format,
            "YUYV"
        );
        assert!(parse_negotiated_mode(&NEGOTIATED.replace("10.000", "29.970")).is_err());
        assert!(parse_negotiated_mode(&format!("{NEGOTIATED}Width/Height: 2/2\n")).is_err());
        assert!(parse_negotiated_mode("Width/Height: 2/2\n").is_err());
    }
    #[test]
    fn fixture_negotiates_before_capture_and_delivers_framed_jpeg() {
        let _guard = PROCESS_TEST.lock().unwrap();
        let fixture = Fixture::new();
        let mut capture = fixture.open(Instant::now()).unwrap();
        assert_eq!(capture.capability().state, DeviceState::Unknown);
        let frame = next_frame(&mut capture).unwrap();
        assert!(frame.jpeg.starts_with(&[0xff, 0xd8]));
        assert!(frame.jpeg.ends_with(&[0xff, 0xd9]));
        assert_eq!(frame.sequence, 1);
        assert_eq!(capture.capability().value.unwrap().transport, "v4l2-ctl");
        let args = fs::read_to_string(fixture.root.join("args")).unwrap();
        let lines: Vec<_> = args.lines().collect();
        assert_eq!(lines.len(), 3);
        assert!(lines[0].contains("--list-formats-ext"));
        assert!(lines[1].contains("--set-fmt-video=width=2,height=2,pixelformat=MJPG --set-parm=10 --get-fmt-video --get-parm"));
        assert!(lines[2].contains("--stream-mmap=3 --stream-poll --stream-to-hdr=-"));
        assert!(!lines[2].contains("--set-parm"));
        assert!(!lines[2].contains("--set-fmt-video"));
    }
    #[test]
    fn damaged_jpeg_does_not_restart_capture_or_reset_metrics() {
        let _guard = PROCESS_TEST.lock().unwrap();
        let mut fixture = Fixture::new();
        fixture.script("damaged");
        let mut capture = fixture.open(Instant::now()).unwrap();
        let pid = capture.process.as_ref().unwrap().id();
        assert_eq!(next_frame(&mut capture).unwrap().sequence, 1);
        assert_eq!(next_frame(&mut capture).unwrap().sequence, 2);
        assert_eq!(capture.process.as_ref().unwrap().id(), pid);
        assert_eq!(capture.capability().state, DeviceState::Available);
        assert_eq!(capture.metrics().dropped_frames, 1);
        assert_eq!(next_frame(&mut capture).err(), Some(AgentError::Offline));
        assert_eq!(capture.metrics().dropped_frames, 2);
    }
    #[test]
    fn unsupported_and_mismatched_modes_never_start_streaming() {
        let _guard = PROCESS_TEST.lock().unwrap();
        for behavior in ["unsupported", "mismatch"] {
            let mut fixture = Fixture::new();
            fixture.script(behavior);
            assert!(fixture.open(Instant::now()).is_err());
            assert!(
                !fs::read_to_string(fixture.root.join("args"))
                    .unwrap()
                    .contains("--stream-to-hdr=-")
            );
        }
    }
    #[test]
    fn command_runtime_output_and_failure_are_bounded() {
        let _guard = PROCESS_TEST.lock().unwrap();
        for (behavior, expected) in [
            ("commands_timeout", "v4l2_command_timeout"),
            ("commands_large", "v4l2_output_too_large"),
        ] {
            let mut fixture = Fixture::new();
            fixture.script(behavior);
            let began = Instant::now();
            let mut options = fixture.options();
            if behavior == "commands_timeout" {
                options.command_timeout = Duration::from_millis(300);
            }
            assert_eq!(
                V4l2Capture::open_validated(options, fixture.node.clone(), Instant::now()).err(),
                Some(AgentError::Fault(expected.into()))
            );
            assert!(began.elapsed() < Duration::from_secs(4));
        }
        let fixture = Fixture::new();
        assert_eq!(
            command_output(
                &fixture.options(),
                &fixture.node,
                &["--invalid-fixture-argument"]
            )
            .err(),
            Some(AgentError::Fault("v4l2_command_failed".into()))
        );
    }
    #[test]
    fn frame_timeout_and_failed_process_disable_capture() {
        let _guard = PROCESS_TEST.lock().unwrap();
        for behavior in ["silent", "failed", "truncated"] {
            let mut fixture = Fixture::new();
            fixture.script(behavior);
            let mut capture = fixture.open(Instant::now()).unwrap();
            let error = if behavior == "silent" {
                capture
                    .poll_frame(Instant::now() + Duration::from_secs(4))
                    .err()
                    .unwrap()
            } else {
                next_frame(&mut capture).err().unwrap()
            };
            match behavior {
                "silent" => assert_eq!(error, AgentError::Fault("frame_timeout".into())),
                "failed" => assert_eq!(error, AgentError::Offline),
                "truncated" => assert_eq!(error, AgentError::Fault("truncated_jpeg".into())),
                _ => unreachable!(),
            }
            assert_eq!(capture.metrics().dropped_frames, 1);
            assert_eq!(
                capture.poll_frame(Instant::now()).err(),
                Some(AgentError::Offline)
            );
            assert!(capture.process.is_none());
        }
    }
    #[test]
    fn restarting_discards_old_partial_bytes_and_preserves_metric_sequence() {
        let _guard = PROCESS_TEST.lock().unwrap();
        let mut fixture = Fixture::new();
        fixture.script("truncated");
        let mut capture = fixture.open(Instant::now()).unwrap();
        loop {
            if capture.poll_frame(Instant::now()).is_err() {
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }
        fixture.script("frame");
        capture.start(Instant::now()).unwrap();
        assert_eq!(next_frame(&mut capture).unwrap().sequence, 1);
        assert_eq!(capture.metrics().dropped_frames, 1);
        capture.start(Instant::now()).unwrap();
        assert_eq!(next_frame(&mut capture).unwrap().sequence, 2);
    }
    #[test]
    fn dropping_capture_reaps_the_streaming_process() {
        let _guard = PROCESS_TEST.lock().unwrap();
        let mut fixture = Fixture::new();
        fixture.script("silent");
        let capture = fixture.open(Instant::now()).unwrap();
        let pid = capture.process.as_ref().unwrap().id();
        drop(capture);
        assert_eq!(unsafe { libc::kill(pid as libc::pid_t, 0) }, -1);
        assert_eq!(io::Error::last_os_error().raw_os_error(), Some(libc::ESRCH));
    }
    #[test]
    fn stable_device_validation_rejects_regular_files_and_escapes() {
        let fixture = Fixture::new();
        let dev = fixture.root.join("dev");
        fs::create_dir_all(dev.join("v4l/by-id")).unwrap();
        fs::write(dev.join("video0"), []).unwrap();
        let alias = dev.join("v4l/by-id/usb-fixture");
        symlink("../../video0", &alias).unwrap();
        assert!(validated_device(&alias, &dev).is_err());
        fs::remove_file(&alias).unwrap();
        symlink(&fixture.node, &alias).unwrap();
        assert!(validated_device(&alias, &dev).is_err());
        assert!(validated_device(&dev.join("video0"), &dev).is_err());
    }
    #[cfg(not(target_os = "linux"))]
    #[test]
    fn production_entry_points_report_linux_requirement() {
        let fixture = Fixture::new();
        assert_eq!(
            V4l2Capture::open(fixture.options(), Instant::now()).err(),
            Some(AgentError::InvalidConfiguration(
                "v4l2_requires_linux".into()
            ))
        );
        assert!(enumerate(&fixture.options()).is_err());
    }
}
