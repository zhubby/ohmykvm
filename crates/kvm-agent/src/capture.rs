//! Capture contracts and a finite/nonblocking JPEG reader used by offline tests.
//! Device discovery reports filesystem metadata only. It cannot establish V4L2
//! formats or a signal. A blocking `Read` must never be used on a deadline thread.
use crate::{AgentError, CaptureMetrics};
use kvm_protocol::{Capability, DeviceState, VideoCapability, VideoMode};
use std::{
    fs,
    io::{self, Read},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

pub const MAX_JPEG_BYTES: usize = 8 * 1024 * 1024;
const READ_CHUNK_BYTES: usize = 64 * 1024;
// Limit each nonblocking drain to one frame or 1 MiB of input, even if the
// producer keeps sending malformed packets or the pipe only gives short reads.
#[cfg(any(unix, test))]
const PIPE_READ_BUDGET: usize = 16;
const V4L2_HEADER_BYTES: usize = 8;
const MAX_DEVICE_NAME_BYTES: u64 = 4096;

pub struct CapturedFrame {
    pub jpeg: Vec<u8>,
    pub sequence: u64,
    pub captured_at: Instant,
}

pub trait CaptureBackend {
    /// Wake the capture worker when more bytes arrive. Other backends keep
    /// the periodic poll used for deadlines and device recovery.
    #[cfg(unix)]
    fn frame_fd(&self) -> Option<std::os::fd::BorrowedFd<'_>> {
        None
    }
    fn mode(&self) -> &VideoMode;
    fn poll_frame(&mut self, now: Instant) -> Result<Option<CapturedFrame>, AgentError>;
    fn metrics(&self) -> &CaptureMetrics;
    fn capability(&self) -> Capability<VideoCapability>;
}

pub(crate) fn valid_mode(mode: &VideoMode) -> bool {
    matches!(mode.pixel_format.as_str(), "MJPG" | "YUYV")
        && mode.width > 0
        && mode.height > 0
        && (1..=240).contains(&mode.fps)
}

pub fn select_mode(
    requested: &VideoMode,
    supported: &[VideoMode],
) -> Result<VideoMode, AgentError> {
    if !valid_mode(requested) || !supported.contains(requested) {
        return Err(AgentError::InvalidConfiguration(
            "unsupported_capture_mode".into(),
        ));
    }
    Ok(requested.clone())
}

/// `poll_frame` performs at most one bounded read. Inject a finite file or a
/// nonblocking device/pipe. The supplied Instant and the deadline use one clock.
/// A read that blocks cannot be interrupted by this synchronous abstraction.
pub struct JpegReader<R> {
    reader: R,
    mode: VideoMode,
    buffer: Vec<u8>,
    buffered_remainder: bool,
    v4l2_headers: bool,
    max_bytes: usize,
    timeout: Duration,
    origin: Instant,
    pending_since: Instant,
    last_poll: Instant,
    metrics: CaptureMetrics,
    state: DeviceState,
    reason: Option<String>,
    online: bool,
}

impl<R: Read> JpegReader<R> {
    pub fn new(
        reader: R,
        mode: VideoMode,
        supported: &[VideoMode],
        max_bytes: usize,
        timeout: Duration,
        now: Instant,
    ) -> Result<Self, AgentError> {
        let mode = select_mode(&mode, supported)?;
        if !(64..=MAX_JPEG_BYTES).contains(&max_bytes)
            || timeout.is_zero()
            || timeout > Duration::from_secs(30)
        {
            return Err(AgentError::InvalidConfiguration(
                "invalid_capture_limits".into(),
            ));
        }
        Ok(Self {
            reader,
            mode,
            buffer: Vec::new(),
            buffered_remainder: false,
            v4l2_headers: false,
            max_bytes,
            timeout,
            origin: now,
            pending_since: now,
            last_poll: now,
            metrics: CaptureMetrics::default(),
            state: DeviceState::Unknown,
            reason: Some("waiting_for_frame".into()),
            online: true,
        })
    }

    /// v4l2-ctl --stream-to-hdr adds a boundary independent of JPEG contents.
    #[cfg(any(unix, test))]
    pub(crate) fn with_v4l2_headers(mut self) -> Self {
        self.v4l2_headers = true;
        self
    }

    /// Replace the transport and discard all buffered old bytes. Metrics remain
    /// cumulative, while capability returns to unknown until a fresh frame.
    pub fn reconnect(&mut self, reader: R, now: Instant) {
        self.reader = reader;
        self.buffer.clear();
        self.buffered_remainder = false;
        self.pending_since = now;
        self.last_poll = now;
        self.state = DeviceState::Unknown;
        self.reason = Some("waiting_for_frame".into());
        self.online = true;
    }

    fn fail(&mut self, reason: &str, offline: bool) -> AgentError {
        self.buffer.clear();
        self.online = false;
        self.state = if offline {
            DeviceState::Offline
        } else {
            DeviceState::Degraded
        };
        self.reason = Some(reason.into());
        self.metrics.dropped_frames = self.metrics.dropped_frames.saturating_add(1);
        if offline {
            AgentError::Offline
        } else {
            AgentError::Fault(reason.into())
        }
    }

    fn take_v4l2_frame(&mut self) -> Result<Option<Vec<u8>>, AgentError> {
        let mut consumed = 0;
        while self.buffer.len() - consumed >= V4L2_HEADER_BYTES {
            // Single-plane MJPG. v4l2-ctl writes the Vhdr fourcc and bytesused
            // as network-order u32s. Never hunt for markers inside a bad frame.
            let start = consumed + V4L2_HEADER_BYTES;
            let header = &self.buffer[consumed..start];
            if &header[..4] != b"rdhV" {
                return Err(self.fail("invalid_v4l2_header", false));
            }
            let size = u32::from_be_bytes(header[4..].try_into().unwrap()) as usize;
            if size == 0 {
                return Err(self.fail("invalid_v4l2_length", false));
            }
            if size > self.max_bytes {
                return Err(self.fail("frame_too_large", false));
            }
            let end = start + size;
            let Some(payload) = self.buffer.get(start..end) else {
                break;
            };
            let frame = if self.mode.pixel_format == "MJPG" {
                match jpeg_length(payload, &self.mode) {
                    Ok(Some(length)) if length == size => Some(payload.to_vec()),
                    Ok(_) | Err("invalid_jpeg") => None,
                    Err(reason) => return Err(self.fail(reason, false)),
                }
            } else {
                yuyv_to_jpeg(payload, &self.mode).ok()
            };
            self.buffer.drain(..end);
            if let Some(frame) = frame {
                return Ok(Some(frame));
            }
            // The packet is complete, so a malformed frame costs only this
            // frame. Keep the last good frame deadline.
            self.metrics.dropped_frames = self.metrics.dropped_frames.saturating_add(1);
            consumed = 0;
        }
        self.buffer.drain(..consumed);
        Ok(None)
    }

    fn take_frame(&mut self, now: Instant) -> Result<Option<CapturedFrame>, AgentError> {
        let jpeg = if self.v4l2_headers {
            let Some(jpeg) = self.take_v4l2_frame()? else {
                return Ok(None);
            };
            jpeg
        } else {
            let length = match jpeg_length(&self.buffer, &self.mode) {
                Ok(Some(length)) => length,
                Ok(None) => return Ok(None),
                Err(reason) => return Err(self.fail(reason, false)),
            };
            let remainder = self.buffer.split_off(length);
            std::mem::replace(&mut self.buffer, remainder)
        };
        self.buffered_remainder = !self.buffer.is_empty();
        self.pending_since = now;
        self.metrics.frames = self.metrics.frames.saturating_add(1);
        self.metrics.last_frame_at_ms = Some(
            now.saturating_duration_since(self.origin)
                .as_millis()
                .min(u64::MAX as u128) as u64,
        );
        self.state = DeviceState::Available;
        self.reason = None;
        Ok(Some(CapturedFrame {
            jpeg,
            sequence: self.metrics.frames,
            captured_at: now,
        }))
    }

    /// Only for the nonblocking, length-prefixed v4l2-ctl stream.
    #[cfg(any(unix, test))]
    pub(crate) fn poll_pipe_frame(
        &mut self,
        now: Instant,
    ) -> Result<Option<CapturedFrame>, AgentError> {
        debug_assert!(self.v4l2_headers);
        self.poll_with_budget(now, PIPE_READ_BUDGET)
    }

    fn poll_with_budget(
        &mut self,
        now: Instant,
        reads: usize,
    ) -> Result<Option<CapturedFrame>, AgentError> {
        if !self.online {
            return Err(AgentError::Offline);
        }
        if now.checked_duration_since(self.last_poll).is_none() {
            return Err(self.fail("capture_clock_reversed", false));
        }
        self.last_poll = now;
        if now.duration_since(self.pending_since) >= self.timeout {
            return Err(self.fail("frame_timeout", false));
        }
        // Only a tail left by a completed JPEG can hold another unexamined
        // frame. Avoid scanning the same partial frame twice between reads.
        if self.buffered_remainder {
            self.buffered_remainder = false;
            if let Some(frame) = self.take_frame(now)? {
                return Ok(Some(frame));
            }
        }
        let mut bytes = [0u8; READ_CHUNK_BYTES];
        let limit = self.max_bytes
            + if self.v4l2_headers {
                V4L2_HEADER_BYTES
            } else {
                0
            };
        for _ in 0..reads {
            let capacity = bytes.len().min(limit - self.buffer.len());
            if capacity == 0 {
                return Err(self.fail("frame_too_large", false));
            }
            match self.reader.read(&mut bytes[..capacity]) {
                Ok(0) => {
                    let truncated = !self.buffer.is_empty();
                    return Err(self.fail(
                        if truncated {
                            "truncated_jpeg"
                        } else {
                            "capture_offline"
                        },
                        !truncated,
                    ));
                }
                Ok(count) => {
                    self.buffer.extend_from_slice(&bytes[..count]);
                    if let Some(frame) = self.take_frame(now)? {
                        return Ok(Some(frame));
                    }
                    if self.buffer.len() == limit {
                        return Err(self.fail("frame_too_large", false));
                    }
                }
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                    ) =>
                {
                    return Ok(None);
                }
                Err(_) => return Err(self.fail("capture_read_failed", true)),
            }
        }
        Ok(None)
    }
}

fn yuyv_to_jpeg(bytes: &[u8], mode: &VideoMode) -> Result<Vec<u8>, &'static str> {
    let expected = usize::from(mode.width)
        .checked_mul(usize::from(mode.height))
        .and_then(|pixels| pixels.checked_mul(2))
        .ok_or("invalid_yuyv_dimensions")?;
    if bytes.len() != expected || !mode.width.is_multiple_of(2) {
        return Err("invalid_yuyv_frame");
    }
    let mut ycbcr = Vec::with_capacity(expected / 2 * 3);
    let (pairs, remainder) = bytes.as_chunks::<4>();
    debug_assert!(remainder.is_empty());
    for pair in pairs {
        let u = pair[1];
        let v = pair[3];
        ycbcr.extend_from_slice(&[pair[0], u, v, pair[2], u, v]);
    }
    let mut jpeg = Vec::new();
    jpeg_encoder::Encoder::new(&mut jpeg, 80)
        .encode(
            &ycbcr,
            mode.width,
            mode.height,
            jpeg_encoder::ColorType::Ycbcr,
        )
        .map_err(|_| "yuyv_encode_failed")?;
    Ok(jpeg)
}

#[cfg(unix)]
impl<R: std::os::fd::AsFd> std::os::fd::AsFd for JpegReader<R> {
    fn as_fd(&self) -> std::os::fd::BorrowedFd<'_> {
        self.reader.as_fd()
    }
}

impl<R: Read> CaptureBackend for JpegReader<R> {
    fn mode(&self) -> &VideoMode {
        &self.mode
    }
    fn metrics(&self) -> &CaptureMetrics {
        &self.metrics
    }
    fn capability(&self) -> Capability<VideoCapability> {
        if self.state == DeviceState::Available {
            Capability::available(VideoCapability {
                transport: "jpeg_reader".into(),
                modes: vec![self.mode.clone()],
            })
        } else {
            Capability::unavailable(self.state, self.reason.as_deref().unwrap_or("unknown"))
        }
    }
    fn poll_frame(&mut self, now: Instant) -> Result<Option<CapturedFrame>, AgentError> {
        self.poll_with_budget(now, 1)
    }
}

/// Parse JPEG boundaries while honoring segment lengths and byte stuffing.
/// Embedded marker bytes inside APP/COM metadata cannot terminate a frame.
/// This validates framing and declared dimensions without decoding pixels.
pub(crate) fn jpeg_length(bytes: &[u8], mode: &VideoMode) -> Result<Option<usize>, &'static str> {
    if bytes.len() < 2 {
        return Ok(None);
    }
    if bytes[..2] != [0xff, 0xd8] {
        return Err("invalid_jpeg");
    }
    let mut offset = 2;
    let mut entropy = false;
    let mut dimensions = false;
    let mut scan = false;
    loop {
        if offset >= bytes.len() {
            return Ok(None);
        }
        if entropy {
            // Only markers and stuffed 0xff bytes matter inside scan data.
            let Some(next) = memchr::memchr(0xff, &bytes[offset..]) else {
                return Ok(None);
            };
            offset += next;
        }
        if bytes[offset] != 0xff {
            return Err("invalid_jpeg");
        }
        while offset < bytes.len() && bytes[offset] == 0xff {
            offset += 1;
        }
        if offset >= bytes.len() {
            return Ok(None);
        }
        let marker = bytes[offset];
        offset += 1;
        if entropy && (marker == 0 || (0xd0..=0xd7).contains(&marker)) {
            continue;
        }
        if marker == 0xd9 {
            return if dimensions && scan {
                Ok(Some(offset))
            } else {
                Err("invalid_jpeg")
            };
        }
        if matches!(marker, 0 | 0xd8 | 0xd0..=0xd7) {
            return Err("invalid_jpeg");
        }
        if marker == 1 {
            continue;
        }
        if offset + 2 > bytes.len() {
            return Ok(None);
        }
        let length = usize::from(u16::from_be_bytes([bytes[offset], bytes[offset + 1]]));
        if length < 2 {
            return Err("invalid_jpeg");
        }
        if offset + length > bytes.len() {
            return Ok(None);
        }
        if matches!(marker, 0xc0..=0xc3 | 0xc5..=0xc7 | 0xc9..=0xcb | 0xcd..=0xcf) {
            if length < 8 {
                return Err("invalid_jpeg");
            }
            let height = u16::from_be_bytes([bytes[offset + 3], bytes[offset + 4]]);
            let width = u16::from_be_bytes([bytes[offset + 5], bytes[offset + 6]]);
            if (width, height) != (mode.width, mode.height) {
                return Err("frame_mode_mismatch");
            }
            dimensions = true;
        }
        entropy = marker == 0xda;
        scan |= entropy;
        offset += length;
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CaptureDevice {
    pub node: PathBuf,
    pub stable_ids: Vec<PathBuf>,
    pub name: Option<String>,
}

/// Discover metadata under injectable roots without opening capture devices.
/// Actual supported modes must be queried by the Linux V4L2 backend.
pub fn discover(dev_root: &Path, sys_video_root: &Path) -> io::Result<Vec<CaptureDevice>> {
    let root = fs::canonicalize(dev_root)?;
    // The by-id directory can itself be a symlink. Its contents are trusted
    // only when the resolved directory remains under the injected device root.
    let by_id = fs::canonicalize(root.join("v4l/by-id"))
        .ok()
        .filter(|directory| directory.starts_with(&root));
    let mut devices = Vec::new();
    for (index, entry) in fs::read_dir(sys_video_root)?.take(257).enumerate() {
        if index >= 256 {
            return Err(io::Error::other("too many capture devices"));
        }
        let entry = entry?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if !name.strip_prefix("video").is_some_and(|suffix| {
            !suffix.is_empty() && suffix.bytes().all(|byte| byte.is_ascii_digit())
        }) {
            continue;
        }
        let path = root.join(name.as_ref());
        let Ok(node) = fs::canonicalize(path) else {
            continue;
        };
        if !node.starts_with(&root) {
            continue;
        }
        let mut stable_ids = Vec::new();
        if let Some(ids) = by_id
            .as_ref()
            .and_then(|directory| fs::read_dir(directory).ok())
        {
            for (index, id) in ids.take(257).enumerate() {
                if index >= 256 {
                    return Err(io::Error::other("too many stable device aliases"));
                }
                let id = id?;
                if fs::canonicalize(id.path()).is_ok_and(|target| target == node) {
                    stable_ids.push(id.path());
                }
            }
        }
        stable_ids.sort();
        let label = read_device_name(&entry.path().join("name"));
        devices.push(CaptureDevice {
            node,
            stable_ids,
            name: label,
        });
    }
    devices.sort_by(|one, two| one.node.cmp(&two.node));
    Ok(devices)
}

fn read_device_name(path: &Path) -> Option<String> {
    let mut bytes = Vec::new();
    if !fs::metadata(path).ok()?.is_file() {
        return None;
    }
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW);
    }
    let file = options.open(path).ok()?;
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    file.take(MAX_DEVICE_NAME_BYTES + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() as u64 > MAX_DEVICE_NAME_BYTES {
        return None;
    }
    String::from_utf8(bytes)
        .ok()
        .map(|name| name.trim().to_owned())
}

pub fn select_device(
    devices: &[CaptureDevice],
    stable_id: &Path,
) -> Result<CaptureDevice, AgentError> {
    if !stable_id.is_absolute() {
        return Err(AgentError::InvalidConfiguration(
            "absolute_by_id_required".into(),
        ));
    }
    let parent = stable_id
        .parent()
        .and_then(|parent| fs::canonicalize(parent).ok());
    let normalized = parent
        .zip(stable_id.file_name())
        .map(|(parent, name)| parent.join(name))
        .ok_or(AgentError::Offline)?;
    devices
        .iter()
        .find(|device| device.stable_ids.iter().any(|id| id == &normalized))
        .cloned()
        .ok_or(AgentError::Offline)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        io::Cursor,
        sync::atomic::{AtomicU64, Ordering},
    };

    static NEXT_DIRECTORY: AtomicU64 = AtomicU64::new(1);

    struct TempRoot(PathBuf);
    impl TempRoot {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "ohmykvm-capture-{}-{}",
                std::process::id(),
                NEXT_DIRECTORY.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir(&path).unwrap();
            Self(path)
        }
    }
    impl Drop for TempRoot {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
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
    fn jpeg() -> Vec<u8> {
        vec![
            0xff, 0xd8, 0xff, 0xe1, 0, 6, 0xff, 0xd9, 0, 0, 0xff, 0xc0, 0, 11, 8, 0, 2, 0, 2, 1, 1,
            0x11, 0, 0xff, 0xda, 0, 8, 1, 1, 0, 0, 63, 0, 1, 0xff, 0, 2, 0xff, 0xd9,
        ]
    }
    fn reader<R: Read>(r: R, now: Instant) -> JpegReader<R> {
        JpegReader::new(r, mode(), &[mode()], 1024, Duration::from_secs(1), now).unwrap()
    }
    fn v4l2_packet(jpeg: &[u8]) -> Vec<u8> {
        [b"rdhV".as_slice(), &(jpeg.len() as u32).to_be_bytes(), jpeg].concat()
    }
    struct Partial(Cursor<Vec<u8>>);
    impl Read for Partial {
        fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
            self.0.read(&mut bytes[..1])
        }
    }
    struct Waiting;
    impl Read for Waiting {
        fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
            Err(io::ErrorKind::WouldBlock.into())
        }
    }
    #[test]
    fn partial_reads_preserve_segments_and_do_not_terminate_at_embedded_eoi() {
        let now = Instant::now();
        let data = jpeg();
        let mut capture = reader(Partial(Cursor::new(data.clone())), now);
        assert_eq!(capture.capability().state, DeviceState::Unknown);
        for _ in 1..data.len() {
            assert!(capture.poll_frame(now).unwrap().is_none());
        }
        assert_eq!(capture.poll_frame(now).unwrap().unwrap().jpeg, data);
        assert_eq!(capture.metrics().frames, 1);
        assert_eq!(capture.capability().state, DeviceState::Available);
        assert_eq!(capture.poll_frame(now).err(), Some(AgentError::Offline));
    }
    #[test]
    fn scan_data_skips_stuffing_restart_markers_and_partial_markers() {
        let mut data = jpeg();
        data.truncate(data.len() - 2);
        data.resize(READ_CHUNK_BYTES - 1, 0x7f);
        data.extend_from_slice(&[0xff, 0, 0xd9, 0xff, 0xd4, 0x11, 0xff, 0xff]);
        assert_eq!(jpeg_length(&data, &mode()), Ok(None));
        data.push(0xd9);
        let end = data.len();
        data.extend_from_slice(&jpeg());
        assert_eq!(jpeg_length(&data, &mode()), Ok(Some(end)));
    }

    #[test]
    fn v4l2_header_and_payload_allow_single_byte_reads_at_the_size_limit() {
        let now = Instant::now();
        let mut frame = jpeg();
        frame.truncate(frame.len() - 2);
        frame.resize(1022, 1);
        frame.extend_from_slice(&[0xff, 0xd9]);
        let packet = v4l2_packet(&frame);
        let size = packet.len();
        let mut capture = reader(Partial(Cursor::new(packet)), now).with_v4l2_headers();
        for _ in 1..size {
            assert!(capture.poll_frame(now).unwrap().is_none());
        }
        assert_eq!(capture.poll_frame(now).unwrap().unwrap().jpeg, frame);
        assert_eq!(capture.metrics().dropped_frames, 0);
    }

    #[test]
    fn pipe_drains_a_large_ready_frame_in_one_poll_and_keeps_the_next_frame() {
        let now = Instant::now();
        let mut large = jpeg();
        large.truncate(large.len() - 2);
        large.resize(390_000, 1);
        large.extend_from_slice(&[0xff, 0xd9]);
        let stream = [v4l2_packet(&large), v4l2_packet(&jpeg())].concat();
        let mut capture = JpegReader::new(
            Cursor::new(stream),
            mode(),
            &[mode()],
            MAX_JPEG_BYTES,
            Duration::from_secs(2),
            now,
        )
        .unwrap()
        .with_v4l2_headers();
        assert_eq!(capture.poll_pipe_frame(now).unwrap().unwrap().jpeg, large);
        assert_eq!(capture.metrics().frames, 1);
        let next = capture.poll_pipe_frame(now).unwrap().unwrap();
        assert_eq!(next.sequence, 2);
        assert_eq!(next.jpeg, jpeg());
        assert_eq!(
            capture.poll_pipe_frame(now).err(),
            Some(AgentError::Offline)
        );
    }

    #[test]
    fn pipe_stops_on_would_block_and_limits_continuous_bad_packets() {
        struct Pipe {
            reads: usize,
            waiting: bool,
        }
        impl Read for Pipe {
            fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
                self.reads += 1;
                if self.waiting {
                    return Err(io::ErrorKind::WouldBlock.into());
                }
                let bad = v4l2_packet(b"bad");
                bytes[..bad.len()].copy_from_slice(&bad);
                Ok(bad.len())
            }
        }
        let now = Instant::now();
        let mut capture = reader(
            Pipe {
                reads: 0,
                waiting: true,
            },
            now,
        )
        .with_v4l2_headers();
        assert!(capture.poll_pipe_frame(now).unwrap().is_none());
        assert_eq!(capture.reader.reads, 1);
        capture.reader.waiting = false;
        assert!(capture.poll_pipe_frame(now).unwrap().is_none());
        assert_eq!(capture.reader.reads, 1 + PIPE_READ_BUDGET);
        assert_eq!(capture.metrics().dropped_frames, PIPE_READ_BUDGET as u64);
        assert_eq!(
            capture.poll_pipe_frame(now + Duration::from_secs(1)).err(),
            Some(AgentError::Fault("frame_timeout".into()))
        );
        assert_eq!(capture.reader.reads, 1 + PIPE_READ_BUDGET);
    }

    #[test]
    fn v4l2_only_recovers_at_packet_boundaries_and_preserves_buffered_frames() {
        let now = Instant::now();
        let frame = jpeg();
        let packet = v4l2_packet(&frame);
        let data = [
            packet.clone(),
            v4l2_packet(&frame[2..]),
            v4l2_packet(&frame[..frame.len() - 2]),
            v4l2_packet(&[b"bad".as_slice(), &packet].concat()),
            v4l2_packet(&[frame.as_slice(), &frame].concat()),
            packet,
        ]
        .concat();
        let mut capture = reader(Cursor::new(data), now).with_v4l2_headers();
        assert_eq!(capture.poll_frame(now).unwrap().unwrap().sequence, 1);
        let second = capture.poll_frame(now).unwrap().unwrap();
        assert_eq!(second.sequence, 2);
        assert_eq!(second.jpeg, frame);
        assert_eq!(capture.metrics().dropped_frames, 4);
        assert_eq!(capture.poll_frame(now).err(), Some(AgentError::Offline));
    }

    #[test]
    fn bad_v4l2_packets_do_not_extend_the_last_good_frame_deadline() {
        let now = Instant::now();
        let stream =
            Cursor::new([v4l2_packet(&jpeg()), v4l2_packet(b"bad")].concat()).chain(Waiting);
        let mut capture = reader(stream, now).with_v4l2_headers();
        let first = now + Duration::from_millis(100);
        assert!(capture.poll_frame(first).unwrap().is_some());
        assert!(
            capture
                .poll_frame(first + Duration::from_millis(999))
                .unwrap()
                .is_none()
        );
        assert_eq!(capture.metrics().dropped_frames, 1);
        assert_eq!(capture.metrics().last_frame_at_ms, Some(100));
        assert_eq!(
            capture.poll_frame(first + Duration::from_secs(1)).err(),
            Some(AgentError::Fault("frame_timeout".into()))
        );
    }

    #[test]
    fn malformed_v4l2_headers_and_wrong_dimensions_disable_capture() {
        let now = Instant::now();
        let mut wrong_size = jpeg();
        wrong_size[16] = 3;
        for (data, reason) in [
            (jpeg(), "invalid_v4l2_header"),
            (v4l2_packet(&[]), "invalid_v4l2_length"),
            (b"rdhV\xff\xff\xff\xff".to_vec(), "frame_too_large"),
            (v4l2_packet(&wrong_size), "frame_mode_mismatch"),
        ] {
            let mut capture = reader(Cursor::new(data), now).with_v4l2_headers();
            assert_eq!(
                capture.poll_frame(now).err(),
                Some(AgentError::Fault(reason.into()))
            );
            assert_eq!(capture.capability().state, DeviceState::Degraded);
            assert_eq!(capture.poll_frame(now).err(), Some(AgentError::Offline));
        }
        let packet = v4l2_packet(&jpeg());
        for len in [3, 7, 8, packet.len() - 1] {
            let mut capture = reader(&packet[..len], now).with_v4l2_headers();
            assert!(capture.poll_frame(now).unwrap().is_none());
            assert_eq!(
                capture.poll_frame(now).err(),
                Some(AgentError::Fault("truncated_jpeg".into()))
            );
        }
    }

    #[test]
    fn timeout_and_reconnect_discard_old_frame_and_keep_cumulative_metrics() {
        let now = Instant::now();
        let mut capture = reader(Waiting, now);
        assert!(capture.poll_frame(now).unwrap().is_none());
        assert_eq!(
            capture.poll_frame(now + Duration::from_secs(1)).err(),
            Some(AgentError::Fault("frame_timeout".into()))
        );
        assert_eq!(capture.capability().state, DeviceState::Degraded);
        let mut capture = reader(Cursor::new(jpeg()[..15].to_vec()), now);
        assert!(capture.poll_frame(now).unwrap().is_none());
        capture.reconnect(Cursor::new(jpeg()), now);
        assert!(capture.poll_frame(now).unwrap().is_some());
        assert_eq!(capture.metrics().frames, 1);
    }

    #[test]
    fn clock_reversal_between_partial_polls_disables_capture() {
        let now = Instant::now();
        let mut capture = reader(Waiting, now);
        assert!(
            capture
                .poll_frame(now + Duration::from_millis(900))
                .unwrap()
                .is_none()
        );
        assert_eq!(
            capture.poll_frame(now + Duration::from_millis(800)).err(),
            Some(AgentError::Fault("capture_clock_reversed".into()))
        );
        assert_eq!(capture.metrics().dropped_frames, 1);
        assert_eq!(capture.capability().state, DeviceState::Degraded);
    }

    #[test]
    fn concatenated_frames_are_delivered_once_and_finite_files_are_supported() {
        let root = TempRoot::new();
        let path = root.0.join("frames.mjpg");
        let one = jpeg();
        fs::write(&path, [one.as_slice(), one.as_slice()].concat()).unwrap();
        let now = Instant::now();
        let mut capture = reader(fs::File::open(path).unwrap(), now);
        for sequence in 1..=2 {
            let frame = capture.poll_frame(now).unwrap().unwrap();
            assert_eq!(frame.sequence, sequence);
            assert_eq!(frame.jpeg, one);
        }
        assert_eq!(capture.poll_frame(now).err(), Some(AgentError::Offline));
        assert_eq!(capture.metrics().frames, 2);
        assert_eq!(capture.metrics().last_frame_at_ms, Some(0));
        assert_eq!(capture.capability().state, DeviceState::Offline);
    }

    #[test]
    fn large_frames_fit_the_capture_poll_budget_and_keep_the_next_header() {
        let now = Instant::now();
        let mut large = jpeg();
        large.truncate(large.len() - 2);
        large.resize(390_000, 1);
        large.extend_from_slice(&[0xff, 0xd9]);
        let data = [large.as_slice(), large.as_slice()].concat();
        let mut capture = JpegReader::new(
            Cursor::new(data),
            mode(),
            &[mode()],
            MAX_JPEG_BYTES,
            Duration::from_secs(2),
            now,
        )
        .unwrap();
        let mut frames = 0;
        for tick in 0..40 {
            if let Some(frame) = capture
                .poll_frame(now + Duration::from_millis(tick * 5))
                .unwrap()
            {
                assert_eq!(frame.jpeg, large);
                frames += 1;
                if frames == 2 {
                    return;
                }
            }
        }
        panic!("expected two 720p-sized frames in 200 ms");
    }

    #[test]
    fn capture_limits_and_unadvertised_modes_are_rejected() {
        let now = Instant::now();
        for max in [0, 63, MAX_JPEG_BYTES + 1] {
            assert!(
                JpegReader::new(Waiting, mode(), &[mode()], max, Duration::from_secs(1), now)
                    .is_err()
            );
        }
        for duration in [Duration::ZERO, Duration::from_secs(31)] {
            assert!(JpegReader::new(Waiting, mode(), &[mode()], 1024, duration, now).is_err());
        }
        for candidate in [
            VideoMode { width: 0, ..mode() },
            VideoMode {
                height: 0,
                ..mode()
            },
            VideoMode { fps: 0, ..mode() },
            VideoMode { fps: 241, ..mode() },
        ] {
            assert!(select_mode(&candidate, std::slice::from_ref(&candidate)).is_err());
        }
        assert!(select_mode(&mode(), &[]).is_err());
    }

    #[test]
    fn yuyv_frames_are_converted_to_browser_jpeg() {
        let mode = VideoMode {
            pixel_format: "YUYV".into(),
            width: 2,
            height: 1,
            fps: 30,
        };
        let bytes = [100, 128, 150, 128];
        let jpeg = yuyv_to_jpeg(&bytes, &mode).unwrap();
        assert!(jpeg.starts_with(&[0xff, 0xd8]));
        assert!(jpeg.ends_with(&[0xff, 0xd9]));
    }
    #[test]
    fn truncated_oversized_invalid_and_mismatched_frames_disable_until_reconnect() {
        let now = Instant::now();
        let mut capture = reader(Cursor::new(jpeg()[..15].to_vec()), now);
        capture.poll_frame(now).unwrap();
        assert_eq!(
            capture.poll_frame(now).err(),
            Some(AgentError::Fault("truncated_jpeg".into()))
        );
        let mut data = vec![0xff, 0xd8, 0xff, 0xe1, 0xff, 0xff];
        data.resize(1025, 0);
        let mut capture = reader(Cursor::new(data), now);
        assert_eq!(
            capture.poll_frame(now).err(),
            Some(AgentError::Fault("frame_too_large".into()))
        );
        let mut data = jpeg();
        data[16] = 3;
        let mut capture = reader(Cursor::new(data), now);
        assert_eq!(
            capture.poll_frame(now).err(),
            Some(AgentError::Fault("frame_mode_mismatch".into()))
        );
        assert_eq!(capture.poll_frame(now).err(), Some(AgentError::Offline));
        assert!(select_mode(&VideoMode { fps: 30, ..mode() }, &[mode()]).is_err());
    }
    #[cfg(unix)]
    #[test]
    fn stable_discovery_ignores_escaped_nodes_and_handles_missing_metadata() {
        use std::os::unix::fs::symlink;
        let root = TempRoot::new();
        let dev = root.0.join("dev");
        let sys = root.0.join("sys");
        fs::create_dir_all(dev.join("v4l/by-id")).unwrap();
        for name in ["video0", "video1", "video2"] {
            fs::create_dir_all(sys.join(name)).unwrap();
        }
        fs::write(dev.join("video0"), []).unwrap();
        fs::write(root.0.join("outside"), []).unwrap();
        symlink(root.0.join("outside"), dev.join("video1")).unwrap();
        let id = dev.join("v4l/by-id/usb-fixture-video-index0");
        symlink("../../video0", &id).unwrap();
        let devices = discover(&dev, &sys).unwrap();
        assert_eq!(devices.len(), 1);
        assert_eq!(
            select_device(&devices, &id).unwrap().node,
            fs::canonicalize(dev.join("video0")).unwrap()
        );
        assert_eq!(devices[0].name, None);
    }

    #[cfg(unix)]
    #[test]
    fn discovery_rejects_escaped_alias_directories_and_bounds_names() {
        use std::os::unix::fs::symlink;
        let root = TempRoot::new();
        let dev = root.0.join("dev");
        let sys = root.0.join("sys");
        let outside = root.0.join("outside");
        fs::create_dir_all(dev.join("v4l")).unwrap();
        fs::create_dir_all(sys.join("video0")).unwrap();
        fs::create_dir(&outside).unwrap();
        fs::write(dev.join("video0"), []).unwrap();
        fs::write(sys.join("video0/name"), vec![b'A'; 4097]).unwrap();
        symlink(&outside, dev.join("v4l/by-id")).unwrap();
        symlink(dev.join("video0"), outside.join("usb-escape")).unwrap();
        let devices = discover(&dev, &sys).unwrap();
        assert_eq!(devices.len(), 1);
        assert!(devices[0].stable_ids.is_empty());
        assert_eq!(devices[0].name, None);
        assert!(select_device(&devices, &outside.join("usb-escape")).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn device_reenumeration_keeps_identity_and_removes_offline_nodes() {
        use std::os::unix::fs::symlink;
        let root = TempRoot::new();
        let dev = root.0.join("dev");
        let sys = root.0.join("sys");
        fs::create_dir_all(dev.join("v4l/by-id")).unwrap();
        fs::create_dir_all(sys.join("video0")).unwrap();
        fs::write(dev.join("video0"), []).unwrap();
        fs::write(sys.join("video0/name"), "fixture capture\n").unwrap();
        let stable_id = dev.join("v4l/by-id/usb-fixture-video-index0");
        symlink("../../video0", &stable_id).unwrap();
        let devices = discover(&dev, &sys).unwrap();
        assert_eq!(devices[0].name.as_deref(), Some("fixture capture"));
        assert!(select_device(&devices, Path::new("usb-fixture-video-index0")).is_err());
        fs::remove_file(dev.join("video0")).unwrap();
        assert!(discover(&dev, &sys).unwrap().is_empty());
        fs::create_dir_all(sys.join("video7")).unwrap();
        fs::write(dev.join("video7"), []).unwrap();
        fs::remove_file(&stable_id).unwrap();
        symlink("../../video7", &stable_id).unwrap();
        assert_eq!(
            select_device(&discover(&dev, &sys).unwrap(), &stable_id)
                .unwrap()
                .node,
            fs::canonicalize(dev.join("video7")).unwrap()
        );
    }
}
