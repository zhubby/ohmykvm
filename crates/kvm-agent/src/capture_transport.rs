//! Versioned, bounded local frame transport. Only complete JPEGs cross IPC.
//! One control-plane connection is accepted at a time. Slow readers disconnect
//! and cannot block capture indefinitely. Device ownership remains in the agent.
use crate::{
    AgentError, CaptureMetrics,
    capture::{CaptureBackend, MAX_JPEG_BYTES, select_mode},
};
use kvm_protocol::{Capability, DeviceState, VideoCapability, VideoMode};
use serde::{Deserialize, Serialize};
use std::{
    fs,
    io::{self, Read, Write},
    os::fd::{AsRawFd, BorrowedFd, FromRawFd, OwnedFd},
    os::unix::{
        ffi::OsStrExt,
        fs::{FileTypeExt, MetadataExt, PermissionsExt},
        net::{UnixListener, UnixStream},
    },
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, SyncSender},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
// Hardware capture devices can advertise every discrete pixel format,
// resolution, and frame rate combination. Keep the bound finite while
// allowing the complete capability list to cross the local socket.
const HEADER_LIMIT: usize = 16 * 1024;
const POLL_INTERVAL: Duration = Duration::from_millis(5);
const WRITE_TIMEOUT: Duration = Duration::from_millis(250);
const STATUS_INTERVAL: Duration = Duration::from_millis(250);
const PACKET_TIMEOUT: Duration = Duration::from_secs(1);

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CaptureHeader {
    pub version: u8,
    pub sequence: u64,
    pub jpeg_bytes: usize,
    pub mode: VideoMode,
    pub metrics: CaptureMetrics,
    pub capability: Capability<VideoCapability>,
}

pub struct CaptureRuntime {
    stop: Arc<AtomicBool>,
    worker: Option<JoinHandle<io::Result<()>>>,
}
impl CaptureRuntime {
    /// Factory retries execute on a separate worker so offline status continues
    /// during setup. Factories must bound setup to permit bounded shutdown.
    pub fn start<B, F>(path: impl AsRef<Path>, mut factory: F) -> io::Result<Self>
    where
        B: CaptureBackend + Send + 'static,
        F: FnMut() -> Result<B, AgentError> + Send + 'static,
    {
        let path = path.as_ref();
        validate_parent(path)?;
        let listener = UnixListener::bind(path)?;
        let metadata = fs::symlink_metadata(path)?;
        let cleanup = SocketCleanup {
            path: path.to_owned(),
            dev: metadata.dev(),
            ino: metadata.ino(),
        };
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
        listener.set_nonblocking(true)?;
        // Fail initial startup clearly. Later failures can retry with backoff.
        let initial = factory().map_err(io::Error::other)?;
        let mut factory = BackendFactory::start(factory)?;
        let stop = Arc::new(AtomicBool::new(false));
        let stopping = stop.clone();
        let worker = thread::Builder::new()
            .name("ohmykvm-capture".into())
            .spawn(move || {
                let _cleanup = cleanup;
                let mut backend = Some(initial);
                let mut retry = Instant::now();
                let mut opening = false;
                let mut client: Option<UnixStream> = None;
                let mut pending = Vec::new();
                let mut offset = 0;
                let mut began = Instant::now();
                let mut last_status = Instant::now() - STATUS_INTERVAL;
                let mut sequence = 0u64;
                let mut status = CaptureHeader {
                    version: 1,
                    sequence,
                    jpeg_bytes: 0,
                    mode: backend.as_ref().unwrap().mode().clone(),
                    metrics: backend.as_ref().unwrap().metrics().clone(),
                    capability: backend.as_ref().unwrap().capability(),
                };
                while !stopping.load(Ordering::Acquire) {
                    match listener.accept() {
                        Ok((stream, _)) if client.is_none() => {
                            stream.set_nonblocking(true)?;
                            client = Some(stream);
                            pending.clear();
                            offset = 0;
                            last_status = Instant::now() - STATUS_INTERVAL;
                        }
                        Ok((stream, _)) => drop(stream),
                        Err(error)
                            if matches!(
                                error.kind(),
                                io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                            ) => {}
                        Err(error) => return Err(error),
                    }
                    if opening {
                        match factory.result.try_recv() {
                            Ok(result) => {
                                backend = result.ok();
                                opening = false;
                                retry = Instant::now() + Duration::from_secs(1);
                            }
                            Err(mpsc::TryRecvError::Empty) => {}
                            Err(mpsc::TryRecvError::Disconnected) => {
                                return Err(io::Error::other("capture factory disconnected"));
                            }
                        }
                    }
                    if backend.is_none() && !opening && Instant::now() >= retry {
                        factory.request()?;
                        opening = true;
                    }
                    if let Some(capture) = backend.as_mut() {
                        let now = Instant::now();
                        let frame = capture.poll_frame(now);
                        if pending.is_empty()
                            && client.is_some()
                            && frame.is_ok()
                            && (matches!(&frame, Ok(Some(_)))
                                || now.duration_since(last_status) >= STATUS_INTERVAL)
                        {
                            let jpeg = match &frame {
                                Ok(Some(frame)) => frame.jpeg.as_slice(),
                                _ => &[],
                            };
                            if !jpeg.is_empty() {
                                sequence = sequence.saturating_add(1);
                            }
                            status = CaptureHeader {
                                version: 1,
                                sequence,
                                jpeg_bytes: jpeg.len(),
                                mode: capture.mode().clone(),
                                metrics: capture.metrics().clone(),
                                capability: capture.capability(),
                            };
                            pending = packet(&status, jpeg)?;
                            offset = 0;
                            began = now;
                            last_status = now;
                        }
                        if let Err(error) = frame {
                            // Never retain a partially written frame from a
                            // failed device. A new connection starts with status.
                            if !pending.is_empty() && offset > 0 {
                                client = None;
                            }
                            pending.clear();
                            let reported = capture.capability();
                            let state = if matches!(
                                reported.state,
                                DeviceState::Offline | DeviceState::Degraded
                            ) {
                                reported.state
                            } else if error == AgentError::Offline {
                                DeviceState::Offline
                            } else {
                                DeviceState::Degraded
                            };
                            status = CaptureHeader {
                                version: 1,
                                sequence,
                                jpeg_bytes: 0,
                                mode: capture.mode().clone(),
                                metrics: capture.metrics().clone(),
                                capability: Capability::unavailable(state, error.to_string()),
                            };
                            backend = None;
                            retry = Instant::now() + Duration::from_secs(1);
                            last_status = Instant::now() - STATUS_INTERVAL;
                        }
                    }
                    if backend.is_none()
                        && pending.is_empty()
                        && client.is_some()
                        && last_status.elapsed() >= STATUS_INTERVAL
                    {
                        pending = packet(&status, &[])?;
                        offset = 0;
                        began = Instant::now();
                        last_status = began;
                    }
                    if let Some(stream) = client.as_mut() {
                        // A control-plane peer sends no bytes. Reject unexpected
                        // input and detect clean disconnect even while capture stalls.
                        let mut byte = [0];
                        let closed = match stream.read(&mut byte) {
                            Ok(_) => true,
                            Err(error) => !matches!(
                                error.kind(),
                                io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                            ),
                        };
                        if closed {
                            client = None;
                            pending.clear();
                        } else if !pending.is_empty() {
                            let count = match stream.write(&pending[offset..]) {
                                Ok(0) => None,
                                Ok(count) => Some(count),
                                Err(error)
                                    if matches!(
                                        error.kind(),
                                        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                                    ) =>
                                {
                                    Some(0)
                                }
                                Err(_) => None,
                            };
                            match count {
                                Some(count) => {
                                    offset += count;
                                    if offset == pending.len() {
                                        pending.clear();
                                        offset = 0;
                                    }
                                }
                                None => {
                                    client = None;
                                    pending.clear();
                                }
                            }
                            if !pending.is_empty() && began.elapsed() >= WRITE_TIMEOUT {
                                client = None;
                                pending.clear();
                            }
                        }
                    }
                    wait_for_activity(
                        &listener,
                        backend.as_ref().and_then(CaptureBackend::frame_fd),
                        client.as_ref(),
                        !pending.is_empty(),
                    )?;
                }
                Ok(())
            })?;
        Ok(Self {
            stop,
            worker: Some(worker),
        })
    }
    pub fn shutdown(mut self) -> io::Result<()> {
        self.stop.store(true, Ordering::Release);
        self.join()
    }
    pub fn is_finished(&self) -> bool {
        self.worker.as_ref().is_none_or(JoinHandle::is_finished)
    }
    fn join(&mut self) -> io::Result<()> {
        self.worker.take().map_or(Ok(()), |worker| {
            worker
                .join()
                .map_err(|_| io::Error::other("capture worker panicked"))?
        })
    }
}

/// A frame can span several pipe refills and socket writes. Wake as soon as
/// either can progress, keeping the periodic tick for timeouts and retries.
fn wait_for_activity(
    listener: &UnixListener,
    source: Option<BorrowedFd<'_>>,
    client: Option<&UnixStream>,
    pending: bool,
) -> io::Result<bool> {
    let mut fds = [
        libc::pollfd {
            fd: listener.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        },
        libc::pollfd {
            fd: source.map_or(-1, |fd| fd.as_raw_fd()),
            events: libc::POLLIN,
            revents: 0,
        },
        libc::pollfd {
            fd: client.map_or(-1, AsRawFd::as_raw_fd),
            events: libc::POLLIN | if pending { libc::POLLOUT } else { 0 },
            revents: 0,
        },
    ];
    // SAFETY: the descriptors are borrowed through poll. Missing descriptors
    // have fd -1 and are ignored.
    let ready = unsafe {
        libc::poll(
            fds.as_mut_ptr(),
            fds.len() as libc::nfds_t,
            POLL_INTERVAL.as_millis() as i32,
        )
    };
    if ready < 0 {
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
    Ok(ready > 0)
}

struct BackendFactory<B> {
    request: Option<SyncSender<()>>,
    result: Receiver<Result<B, AgentError>>,
    worker: Option<JoinHandle<()>>,
}
impl<B: Send + 'static> BackendFactory<B> {
    fn start<F>(mut factory: F) -> io::Result<Self>
    where
        F: FnMut() -> Result<B, AgentError> + Send + 'static,
    {
        let (request, requests) = mpsc::sync_channel(1);
        let (results, result) = mpsc::sync_channel(1);
        let worker = thread::Builder::new()
            .name("ohmykvm-capture-open".into())
            .spawn(move || {
                while requests.recv().is_ok() {
                    if results.send(factory()).is_err() {
                        break;
                    }
                }
            })?;
        Ok(Self {
            request: Some(request),
            result,
            worker: Some(worker),
        })
    }
    fn request(&mut self) -> io::Result<()> {
        self.request
            .as_ref()
            .unwrap()
            .send(())
            .map_err(|_| io::Error::other("capture factory disconnected"))
    }
}
impl<B> Drop for BackendFactory<B> {
    fn drop(&mut self) {
        self.request.take();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}
impl Drop for CaptureRuntime {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        let _ = self.join();
    }
}
struct SocketCleanup {
    path: PathBuf,
    dev: u64,
    ino: u64,
}
impl Drop for SocketCleanup {
    fn drop(&mut self) {
        if fs::symlink_metadata(&self.path)
            .is_ok_and(|m| m.file_type().is_socket() && m.dev() == self.dev && m.ino() == self.ino)
        {
            let _ = fs::remove_file(&self.path);
        }
    }
}
fn validate_parent(path: &Path) -> io::Result<()> {
    if !path.is_absolute() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "absolute socket required",
        ));
    }
    let parent = fs::symlink_metadata(
        path.parent()
            .ok_or_else(|| io::Error::other("socket parent missing"))?,
    )?;
    if !parent.is_dir() || parent.uid() != unsafe { libc::geteuid() } || parent.mode() & 0o022 != 0
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "private owner-managed directory required",
        ));
    }
    Ok(())
}
fn packet(header: &CaptureHeader, jpeg: &[u8]) -> io::Result<Vec<u8>> {
    if jpeg.len() > MAX_JPEG_BYTES || header.jpeg_bytes != jpeg.len() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "capture frame too large",
        ));
    }
    let encoded = serde_json::to_vec(header).map_err(io::Error::other)?;
    if encoded.len() > HEADER_LIMIT {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "capture header too large",
        ));
    }
    let mut packet = Vec::with_capacity(4 + encoded.len() + jpeg.len());
    packet.extend_from_slice(&(encoded.len() as u32).to_be_bytes());
    packet.extend_from_slice(&encoded);
    packet.extend_from_slice(jpeg);
    Ok(packet)
}

/// Synchronous bounded client. Read on a dedicated thread or blocking pool.
/// Transport errors disable this instance. Reconnect requires a fresh instance.
pub struct CaptureClient {
    stream: Option<UnixStream>,
    last_sequence: u64,
}
impl CaptureClient {
    pub fn connect(path: &Path) -> io::Result<Self> {
        validate_parent(path)?;
        let m = fs::symlink_metadata(path)?;
        if !m.file_type().is_socket()
            || m.uid() != unsafe { libc::geteuid() }
            || m.mode() & 0o077 != 0
        {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "private capture socket required",
            ));
        }
        let stream = connect_deadline(path)?;
        stream.set_nonblocking(true)?;
        Ok(Self {
            stream: Some(stream),
            last_sequence: 0,
        })
    }
    pub fn read_frame(&mut self) -> io::Result<(CaptureHeader, Vec<u8>)> {
        let result = self.read_packet();
        if result.is_err() {
            self.stream = None;
        }
        result
    }
    fn read_packet(&mut self) -> io::Result<(CaptureHeader, Vec<u8>)> {
        let stream = self
            .stream
            .as_mut()
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotConnected, "capture disconnected"))?;
        let began = Instant::now();
        let mut size = [0; 4];
        read_deadline(stream, &mut size, began)?;
        let length = u32::from_be_bytes(size) as usize;
        if length == 0 || length > HEADER_LIMIT {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid capture header length",
            ));
        }
        let mut bytes = vec![0; length];
        read_deadline(stream, &mut bytes, began)?;
        let header: CaptureHeader = serde_json::from_slice(&bytes)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        if header.version != 1
            || header.jpeg_bytes > MAX_JPEG_BYTES
            || header.sequence < self.last_sequence
            || (header.jpeg_bytes > 0 && header.sequence <= self.last_sequence)
            || select_mode(&header.mode, std::slice::from_ref(&header.mode)).is_err()
            || !valid_capability(&header)
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid capture frame metadata",
            ));
        }
        let mut jpeg = vec![0; header.jpeg_bytes];
        read_deadline(stream, &mut jpeg, began)?;
        if !jpeg.is_empty() {
            validate_jpeg(&jpeg, &header.mode)?;
        }
        if began.elapsed() >= PACKET_TIMEOUT {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "capture packet timeout",
            ));
        }
        self.last_sequence = header.sequence;
        Ok((header, jpeg))
    }
}
fn valid_capability(header: &CaptureHeader) -> bool {
    match header.capability.state {
        DeviceState::Available => {
            header.capability.reason.is_none()
                && header.capability.value.as_ref().is_some_and(|video| {
                    !video.transport.is_empty()
                        && video.transport.len() <= 64
                        && video.modes.len() <= 128
                        && video.modes.contains(&header.mode)
                        && video
                            .modes
                            .iter()
                            .all(|mode| select_mode(mode, std::slice::from_ref(mode)).is_ok())
                })
                && (header.jpeg_bytes == 0
                    || (header.metrics.frames > 0 && header.metrics.last_frame_at_ms.is_some()))
        }
        _ => {
            header.jpeg_bytes == 0
                && header.capability.value.is_none()
                && header
                    .capability
                    .reason
                    .as_ref()
                    .is_some_and(|reason| !reason.is_empty() && reason.len() <= 512)
        }
    }
}

fn read_deadline(stream: &mut UnixStream, mut bytes: &mut [u8], began: Instant) -> io::Result<()> {
    while !bytes.is_empty() {
        let remaining = PACKET_TIMEOUT
            .checked_sub(began.elapsed())
            .filter(|duration| !duration.is_zero())
            .ok_or_else(|| io::Error::new(io::ErrorKind::TimedOut, "capture packet timeout"))?;
        match stream.read(bytes) {
            Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
            Ok(count) => {
                bytes = &mut bytes[count..];
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                let mut descriptor = libc::pollfd {
                    fd: stream.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                };
                let milliseconds = remaining
                    .as_millis()
                    .saturating_add(1)
                    .min(i32::MAX as u128) as i32;
                let result = unsafe { libc::poll(&mut descriptor, 1, milliseconds) };
                if result == 0 {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "capture packet timeout",
                    ));
                }
                if result == -1 {
                    let error = io::Error::last_os_error();
                    if error.kind() != io::ErrorKind::Interrupted {
                        return Err(error);
                    }
                }
            }
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

/// A Unix connect can block when the listener's backlog is full. Create the
/// descriptor nonblocking before connecting, and retry or poll within one budget.
fn connect_deadline(path: &Path) -> io::Result<UnixStream> {
    let began = Instant::now();
    let mut address: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    address.sun_family = libc::AF_UNIX as libc::sa_family_t;
    let bytes = path.as_os_str().as_bytes();
    if bytes.len() >= address.sun_path.len() || bytes.contains(&0) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid socket path",
        ));
    }
    for (destination, byte) in address.sun_path.iter_mut().zip(bytes) {
        *destination = *byte as libc::c_char;
    }
    let length =
        (std::mem::offset_of!(libc::sockaddr_un, sun_path) + bytes.len() + 1) as libc::socklen_t;
    #[cfg(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly"
    ))]
    {
        address.sun_len = length as u8;
    }
    loop {
        remaining_connect(began)?;
        let raw = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM, 0) };
        if raw == -1 {
            return Err(io::Error::last_os_error());
        }
        let socket = unsafe { OwnedFd::from_raw_fd(raw) };
        for (get, set, value) in [
            (libc::F_GETFL, libc::F_SETFL, libc::O_NONBLOCK),
            (libc::F_GETFD, libc::F_SETFD, libc::FD_CLOEXEC),
        ] {
            let flags = unsafe { libc::fcntl(socket.as_raw_fd(), get) };
            if flags == -1 || unsafe { libc::fcntl(socket.as_raw_fd(), set, flags | value) } == -1 {
                return Err(io::Error::last_os_error());
            }
        }
        let result = unsafe {
            libc::connect(
                socket.as_raw_fd(),
                (&address as *const libc::sockaddr_un).cast(),
                length,
            )
        };
        if result == 0 {
            let stream = UnixStream::from(socket);
            stream.set_nonblocking(false)?;
            return Ok(stream);
        }
        let error = io::Error::last_os_error();
        if error.raw_os_error() == Some(libc::EAGAIN) {
            // Linux's AF_UNIX EAGAIN leaves no pending connection to poll.
            let remaining = remaining_connect(began)?;
            thread::sleep(remaining.min(Duration::from_millis(5)));
            continue;
        }
        if !matches!(
            error.raw_os_error(),
            Some(libc::EINPROGRESS | libc::EALREADY | libc::EINTR)
        ) {
            return Err(error);
        }
        loop {
            let remaining = remaining_connect(began)?;
            let mut descriptor = libc::pollfd {
                fd: socket.as_raw_fd(),
                events: libc::POLLOUT,
                revents: 0,
            };
            let milliseconds = remaining
                .as_millis()
                .saturating_add(1)
                .min(i32::MAX as u128) as i32;
            let result = unsafe { libc::poll(&mut descriptor, 1, milliseconds) };
            if result == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "capture connect timeout",
                ));
            }
            if result == -1 {
                let error = io::Error::last_os_error();
                if error.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(error);
            }
            let mut error = 0 as libc::c_int;
            let mut length = std::mem::size_of_val(&error) as libc::socklen_t;
            if unsafe {
                libc::getsockopt(
                    socket.as_raw_fd(),
                    libc::SOL_SOCKET,
                    libc::SO_ERROR,
                    (&mut error as *mut libc::c_int).cast(),
                    &mut length,
                )
            } == -1
            {
                return Err(io::Error::last_os_error());
            }
            if error != 0 {
                return Err(io::Error::from_raw_os_error(error));
            }
            let stream = UnixStream::from(socket);
            stream.set_nonblocking(false)?;
            return Ok(stream);
        }
    }
}

fn remaining_connect(began: Instant) -> io::Result<Duration> {
    PACKET_TIMEOUT
        .checked_sub(began.elapsed())
        .filter(|remaining| !remaining.is_zero())
        .ok_or_else(|| io::Error::new(io::ErrorKind::TimedOut, "capture connect timeout"))
}

/// Validate marker boundaries and declared dimensions in one pass. Pixel
/// decoding remains the viewer's responsibility.
fn validate_jpeg(bytes: &[u8], mode: &VideoMode) -> io::Result<()> {
    let invalid = || io::Error::new(io::ErrorKind::InvalidData, "invalid capture JPEG");
    if mode.pixel_format == "YUYV" {
        return if bytes.starts_with(&[0xff, 0xd8]) && bytes.ends_with(&[0xff, 0xd9]) {
            Ok(())
        } else {
            Err(invalid())
        };
    }
    if !bytes.starts_with(&[0xff, 0xd8]) {
        return Err(invalid());
    }
    let mut offset = 2;
    let mut entropy = false;
    let mut dimensions = false;
    let mut scan = false;
    while offset < bytes.len() {
        if entropy && bytes[offset] != 0xff {
            offset += 1;
            continue;
        }
        if bytes[offset] != 0xff {
            return Err(invalid());
        }
        while offset < bytes.len() && bytes[offset] == 0xff {
            offset += 1;
        }
        let marker = *bytes.get(offset).ok_or_else(invalid)?;
        offset += 1;
        if entropy && (marker == 0 || (0xd0..=0xd7).contains(&marker)) {
            continue;
        }
        if marker == 0xd9 {
            return if dimensions && scan && offset == bytes.len() {
                Ok(())
            } else {
                Err(invalid())
            };
        }
        if matches!(marker, 0 | 0xd8 | 0xd0..=0xd7) {
            return Err(invalid());
        }
        if marker == 1 {
            continue;
        }
        let length_bytes = bytes.get(offset..offset + 2).ok_or_else(invalid)?;
        let length = usize::from(u16::from_be_bytes([length_bytes[0], length_bytes[1]]));
        if length < 2 || offset + length > bytes.len() {
            return Err(invalid());
        }
        if matches!(marker, 0xc0..=0xc3 | 0xc5..=0xc7 | 0xc9..=0xcb | 0xcd..=0xcf) {
            if length < 8 {
                return Err(invalid());
            }
            let height = u16::from_be_bytes([bytes[offset + 3], bytes[offset + 4]]);
            let width = u16::from_be_bytes([bytes[offset + 5], bytes[offset + 6]]);
            if (width, height) != (mode.width, mode.height) {
                return Err(invalid());
            }
            dimensions = true;
        }
        entropy = marker == 0xda;
        scan |= entropy;
        offset += length;
    }
    Err(invalid())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capture::CapturedFrame;
    use std::{
        net::Shutdown,
        os::unix::fs::symlink,
        sync::{
            Mutex,
            atomic::{AtomicU64, AtomicUsize},
        },
    };

    static NEXT: AtomicU64 = AtomicU64::new(1);
    struct Directory(PathBuf);
    impl Directory {
        fn new() -> Self {
            // Keep macOS's 104-byte Unix socket path limit in view.
            let root = std::env::temp_dir().join(format!(
                "ocap-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir(&root).unwrap();
            fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
            Self(root)
        }
        fn socket(&self) -> PathBuf {
            self.0.join("c.sock")
        }
        fn listen(&self) -> UnixListener {
            let listener = UnixListener::bind(self.socket()).unwrap();
            fs::set_permissions(self.socket(), fs::Permissions::from_mode(0o600)).unwrap();
            listener
        }
    }
    impl Drop for Directory {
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
    fn header(sequence: u64, length: usize) -> CaptureHeader {
        CaptureHeader {
            version: 1,
            sequence,
            jpeg_bytes: length,
            mode: mode(),
            metrics: CaptureMetrics {
                frames: sequence,
                dropped_frames: 0,
                last_frame_at_ms: Some(0),
            },
            capability: Capability::available(VideoCapability {
                transport: "fixture".into(),
                modes: vec![mode()],
            }),
        }
    }
    fn raw_packet(value: &serde_json::Value, body: &[u8]) -> Vec<u8> {
        let bytes = serde_json::to_vec(value).unwrap();
        [&(bytes.len() as u32).to_be_bytes()[..], &bytes, body].concat()
    }
    fn bad_packet(bytes: Vec<u8>) -> io::Error {
        let directory = Directory::new();
        let listener = directory.listen();
        let writer = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let _ = stream.write_all(&bytes);
        });
        let mut client = CaptureClient::connect(&directory.socket()).unwrap();
        let error = client.read_frame().unwrap_err();
        assert_eq!(
            client.read_frame().unwrap_err().kind(),
            io::ErrorKind::NotConnected
        );
        writer.join().unwrap();
        error
    }
    fn wait_until(mut condition: impl FnMut() -> bool) {
        let began = Instant::now();
        while !condition() {
            assert!(
                began.elapsed() < Duration::from_secs(3),
                "condition did not become true"
            );
            thread::sleep(Duration::from_millis(5));
        }
    }

    #[derive(Clone)]
    struct Source {
        data: Arc<Mutex<Option<Vec<u8>>>>,
        failed: Arc<AtomicBool>,
        polls: Arc<AtomicUsize>,
    }
    impl Source {
        fn new(data: Option<Vec<u8>>) -> Self {
            Self {
                data: Arc::new(Mutex::new(data)),
                failed: Arc::new(AtomicBool::new(false)),
                polls: Arc::new(AtomicUsize::new(0)),
            }
        }
        fn backend(&self) -> MockCapture {
            MockCapture {
                source: self.clone(),
                mode: mode(),
                metrics: CaptureMetrics::default(),
            }
        }
    }
    struct MockCapture {
        source: Source,
        mode: VideoMode,
        metrics: CaptureMetrics,
    }
    impl CaptureBackend for MockCapture {
        fn mode(&self) -> &VideoMode {
            &self.mode
        }
        fn metrics(&self) -> &CaptureMetrics {
            &self.metrics
        }
        fn capability(&self) -> Capability<VideoCapability> {
            if self.source.failed.load(Ordering::Acquire) {
                Capability::unavailable(DeviceState::Offline, "fixture_offline")
            } else if self.metrics.frames == 0 {
                Capability::unavailable(DeviceState::Unknown, "waiting_for_frame")
            } else {
                Capability::available(VideoCapability {
                    transport: "fixture".into(),
                    modes: vec![self.mode.clone()],
                })
            }
        }
        fn poll_frame(&mut self, now: Instant) -> Result<Option<CapturedFrame>, AgentError> {
            self.source.polls.fetch_add(1, Ordering::Relaxed);
            if self.source.failed.load(Ordering::Acquire) {
                return Err(AgentError::Offline);
            }
            let Some(jpeg) = self.source.data.lock().unwrap().clone() else {
                return Ok(None);
            };
            self.metrics.frames += 1;
            self.metrics.last_frame_at_ms = Some(self.metrics.frames);
            Ok(Some(CapturedFrame {
                jpeg,
                sequence: self.metrics.frames,
                captured_at: now,
            }))
        }
    }

    #[test]
    fn capture_wakes_on_pipe_input_and_only_watches_writes_for_pending_packets() {
        use std::os::fd::AsFd;

        let directory = Directory::new();
        let listener = directory.listen();
        let (mut source, mut producer) = UnixStream::pair().unwrap();
        let (client, _peer) = UnixStream::pair().unwrap();
        assert!(!wait_for_activity(&listener, Some(source.as_fd()), Some(&client), false).unwrap());
        producer.write_all(&[1]).unwrap();
        assert!(wait_for_activity(&listener, Some(source.as_fd()), Some(&client), false).unwrap());
        source.read_exact(&mut [0]).unwrap();
        assert!(wait_for_activity(&listener, Some(source.as_fd()), Some(&client), true).unwrap());
    }

    #[test]
    fn runtime_sends_complete_frames_and_status_with_private_socket() {
        let directory = Directory::new();
        let source = Source::new(None);
        let factory = source.clone();
        let runtime =
            CaptureRuntime::start(directory.socket(), move || Ok(factory.backend())).unwrap();
        assert_eq!(
            fs::metadata(directory.socket()).unwrap().mode() & 0o777,
            0o600
        );
        let mut client = CaptureClient::connect(&directory.socket()).unwrap();
        let (status, bytes) = client.read_frame().unwrap();
        assert_eq!(status.capability.state, DeviceState::Unknown);
        assert_eq!(status.sequence, 0);
        assert!(bytes.is_empty());
        *source.data.lock().unwrap() = Some(jpeg());
        for sequence in 1..=2 {
            let (status, bytes) = client.read_frame().unwrap();
            assert_eq!(status.sequence, sequence);
            assert_eq!(status.jpeg_bytes, bytes.len());
            assert_eq!(status.mode, mode());
            assert_eq!(status.capability.state, DeviceState::Available);
            assert_eq!(bytes, jpeg());
        }
        runtime.shutdown().unwrap();
        assert!(!directory.socket().exists());
    }

    #[test]
    fn packet_allows_complete_hardware_capability_list() {
        let mut modes = Vec::new();
        for index in 0..128u16 {
            modes.push(VideoMode {
                pixel_format: if index % 2 == 0 { "MJPG" } else { "YUYV" }.into(),
                width: 640 + index,
                height: 480 + index,
                fps: 10 + index % 50,
            });
        }
        let mut value = header(1, 0);
        value.capability = Capability::available(VideoCapability {
            transport: "v4l2-ctl".into(),
            modes,
        });
        let encoded = serde_json::to_vec(&value).unwrap();
        assert!(encoded.len() > 4096);
        assert!(encoded.len() <= HEADER_LIMIT);
        packet(&value, &[]).unwrap();
    }

    #[test]
    fn client_accepts_partial_reads_and_same_sequence_status() {
        let directory = Directory::new();
        let listener = directory.listen();
        let writer = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            for byte in packet(&header(7, jpeg().len()), &jpeg()).unwrap() {
                stream.write_all(&[byte]).unwrap();
            }
            stream
                .write_all(&packet(&header(7, 0), &[]).unwrap())
                .unwrap();
        });
        let mut client = CaptureClient::connect(&directory.socket()).unwrap();
        assert_eq!(client.read_frame().unwrap().1, jpeg());
        let (status, body) = client.read_frame().unwrap();
        assert_eq!(status.sequence, 7);
        assert!(body.is_empty());
        writer.join().unwrap();
    }

    #[test]
    fn malformed_headers_lengths_versions_and_modes_disable_client() {
        for bytes in [
            0u32.to_be_bytes().to_vec(),
            ((HEADER_LIMIT + 1) as u32).to_be_bytes().to_vec(),
            vec![0, 0, 0, 1, b'{'],
        ] {
            assert_eq!(bad_packet(bytes).kind(), io::ErrorKind::InvalidData);
        }
        let valid = serde_json::to_value(header(1, 0)).unwrap();
        for (field, value) in [
            ("version", serde_json::json!(2)),
            ("jpeg_bytes", serde_json::json!(MAX_JPEG_BYTES + 1)),
            ("unexpected", serde_json::json!(true)),
            (
                "mode",
                serde_json::json!({"pixel_format":"MJPG", "width":0, "height":2, "fps":10}),
            ),
        ] {
            let mut malformed = valid.clone();
            malformed[field] = value;
            assert_eq!(
                bad_packet(raw_packet(&malformed, &[])).kind(),
                io::ErrorKind::InvalidData
            );
        }
    }

    #[test]
    fn malformed_jpegs_dimensions_and_trailing_frames_are_rejected() {
        let mut mismatch = jpeg();
        mismatch[18] = 3;
        let mut trailing = jpeg();
        trailing.extend_from_slice(&jpeg());
        for body in [
            vec![0xff, 0xd8, 0xff, 0xd9],
            jpeg()[..20].to_vec(),
            mismatch,
            trailing,
        ] {
            let bytes = packet(&header(1, body.len()), &body).unwrap();
            assert_eq!(bad_packet(bytes).kind(), io::ErrorKind::InvalidData);
        }
    }

    #[test]
    fn repeated_and_reversed_sequences_are_rejected_without_replay() {
        for (sequence, body) in [(8, jpeg()), (7, jpeg()), (7, Vec::new())] {
            let directory = Directory::new();
            let listener = directory.listen();
            let writer = thread::spawn(move || {
                let (mut stream, _) = listener.accept().unwrap();
                stream
                    .write_all(&packet(&header(8, jpeg().len()), &jpeg()).unwrap())
                    .unwrap();
                stream
                    .write_all(&packet(&header(sequence, body.len()), &body).unwrap())
                    .unwrap();
            });
            let mut client = CaptureClient::connect(&directory.socket()).unwrap();
            client.read_frame().unwrap();
            assert_eq!(
                client.read_frame().unwrap_err().kind(),
                io::ErrorKind::InvalidData
            );
            assert_eq!(
                client.read_frame().unwrap_err().kind(),
                io::ErrorKind::NotConnected
            );
            writer.join().unwrap();
        }
        let directory = Directory::new();
        let listener = directory.listen();
        let writer = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .write_all(&packet(&header(8, 0), &[]).unwrap())
                .unwrap();
            stream
                .write_all(&packet(&header(7, 0), &[]).unwrap())
                .unwrap();
        });
        let mut client = CaptureClient::connect(&directory.socket()).unwrap();
        assert!(client.read_frame().unwrap().1.is_empty());
        assert_eq!(
            client.read_frame().unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        writer.join().unwrap();
    }

    #[test]
    fn truncated_packet_disables_client_until_new_connection() {
        let bytes = packet(&header(1, jpeg().len()), &jpeg()).unwrap();
        assert_eq!(
            bad_packet(bytes[..bytes.len() - 1].to_vec()).kind(),
            io::ErrorKind::UnexpectedEof
        );
        let directory = Directory::new();
        let listener = directory.listen();
        let writer = thread::spawn(move || {
            for body in [jpeg()[..10].to_vec(), jpeg()] {
                let (mut stream, _) = listener.accept().unwrap();
                let wire = raw_packet(
                    &serde_json::to_value(header(1, jpeg().len())).unwrap(),
                    &body,
                );
                stream.write_all(&wire).unwrap();
            }
        });
        let mut old = CaptureClient::connect(&directory.socket()).unwrap();
        assert!(old.read_frame().is_err());
        assert_eq!(
            old.read_frame().unwrap_err().kind(),
            io::ErrorKind::NotConnected
        );
        let mut fresh = CaptureClient::connect(&directory.socket()).unwrap();
        assert_eq!(fresh.read_frame().unwrap().1, jpeg());
        writer.join().unwrap();
    }

    #[test]
    fn packet_deadline_covers_header_and_body_together() {
        let directory = Directory::new();
        let listener = directory.listen();
        let writer = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let bytes = serde_json::to_vec(&header(1, jpeg().len())).unwrap();
            thread::sleep(Duration::from_millis(400));
            stream
                .write_all(&(bytes.len() as u32).to_be_bytes())
                .unwrap();
            thread::sleep(Duration::from_millis(400));
            stream.write_all(&bytes).unwrap();
            thread::sleep(Duration::from_millis(400));
            let _ = stream.write_all(&jpeg());
        });
        let mut client = CaptureClient::connect(&directory.socket()).unwrap();
        let began = Instant::now();
        let error = client.read_frame().unwrap_err();
        assert!(matches!(
            error.kind(),
            io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
        ));
        assert!(began.elapsed() >= Duration::from_millis(900));
        assert!(began.elapsed() < Duration::from_millis(1500));
        assert_eq!(
            client.read_frame().unwrap_err().kind(),
            io::ErrorKind::NotConnected
        );
        writer.join().unwrap();
    }

    #[test]
    fn unavailable_status_continues_while_factory_setup_is_running() {
        let directory = Directory::new();
        let source = Source::new(None);
        source.failed.store(true, Ordering::Release);
        let calls = Arc::new(AtomicUsize::new(0));
        let count = calls.clone();
        let runtime = CaptureRuntime::start(directory.socket(), move || {
            if count.fetch_add(1, Ordering::AcqRel) == 0 {
                return Ok(source.backend());
            }
            thread::sleep(Duration::from_millis(700));
            Err(AgentError::Offline)
        })
        .unwrap();
        let mut client = CaptureClient::connect(&directory.socket()).unwrap();
        wait_until(|| calls.load(Ordering::Acquire) >= 2);
        let began = Instant::now();
        let mut count = 0;
        while began.elapsed() < Duration::from_millis(550) {
            let (status, body) = client.read_frame().unwrap();
            assert_eq!(status.capability.state, DeviceState::Offline);
            assert!(status.capability.value.is_none());
            assert!(body.is_empty());
            count += 1;
        }
        assert!(count >= 2);
        runtime.shutdown().unwrap();
    }

    #[test]
    fn failed_setup_and_shutdown_preserve_other_socket_paths() {
        let directory = Directory::new();
        assert!(
            CaptureRuntime::start::<MockCapture, _>(directory.socket(), || Err(
                AgentError::Offline
            ))
            .is_err()
        );
        assert!(!directory.socket().exists());
        let source = Source::new(None);
        let runtime =
            CaptureRuntime::start(directory.socket(), move || Ok(source.backend())).unwrap();
        fs::remove_file(directory.socket()).unwrap();
        let replacement = directory.listen();
        runtime.shutdown().unwrap();
        assert!(
            fs::symlink_metadata(directory.socket())
                .unwrap()
                .file_type()
                .is_socket()
        );
        drop(replacement);
    }

    #[test]
    fn private_parent_and_socket_permissions_are_required() {
        let directory = Directory::new();
        assert_eq!(
            validate_parent(Path::new("relative.sock"))
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidInput
        );
        fs::set_permissions(&directory.0, fs::Permissions::from_mode(0o770)).unwrap();
        assert_eq!(
            validate_parent(&directory.socket()).unwrap_err().kind(),
            io::ErrorKind::PermissionDenied
        );
        fs::set_permissions(&directory.0, fs::Permissions::from_mode(0o700)).unwrap();
        fs::write(directory.socket(), []).unwrap();
        assert_eq!(
            CaptureClient::connect(&directory.socket())
                .err()
                .unwrap()
                .kind(),
            io::ErrorKind::PermissionDenied
        );
        fs::remove_file(directory.socket()).unwrap();
        let listener = directory.listen();
        fs::set_permissions(directory.socket(), fs::Permissions::from_mode(0o660)).unwrap();
        assert_eq!(
            CaptureClient::connect(&directory.socket())
                .err()
                .unwrap()
                .kind(),
            io::ErrorKind::PermissionDenied
        );
        fs::set_permissions(directory.socket(), fs::Permissions::from_mode(0o600)).unwrap();
        let alias = directory.0.join("alias");
        symlink(directory.socket(), &alias).unwrap();
        assert_eq!(
            CaptureClient::connect(&alias).err().unwrap().kind(),
            io::ErrorKind::PermissionDenied
        );
        drop(listener);
    }

    #[test]
    fn unexpected_peer_input_is_disconnected_and_capture_keeps_polling() {
        let directory = Directory::new();
        let source = Source::new(None);
        let factory = source.clone();
        let runtime =
            CaptureRuntime::start(directory.socket(), move || Ok(factory.backend())).unwrap();
        let mut stream = UnixStream::connect(directory.socket()).unwrap();
        stream.write_all(b"unexpected").unwrap();
        stream.shutdown(Shutdown::Write).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(1)))
            .unwrap();
        let mut sink = Vec::new();
        // Linux may reset a socket closed with unread peer input. Both EOF
        // and ECONNRESET prove disconnection. A timeout still fails the test.
        match stream.read_to_end(&mut sink) {
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::ConnectionReset => {}
            Err(error) => panic!("unexpected disconnect result: {error}"),
        }
        let before = source.polls.load(Ordering::Relaxed);
        wait_until(|| source.polls.load(Ordering::Relaxed) > before + 2);
        let mut client = CaptureClient::connect(&directory.socket()).unwrap();
        assert!(client.read_frame().unwrap().1.is_empty());
        runtime.shutdown().unwrap();
    }

    #[test]
    fn slow_reader_is_evicted_and_reconnect_discards_pending_frame() {
        let directory = Directory::new();
        let mut large = jpeg();
        let eoi = large.split_off(large.len() - 2);
        large.resize(MAX_JPEG_BYTES - 2, 1);
        large.extend_from_slice(&eoi);
        let source = Source::new(Some(large));
        let factory = source.clone();
        let runtime =
            CaptureRuntime::start(directory.socket(), move || Ok(factory.backend())).unwrap();
        let mut slow = UnixStream::connect(directory.socket()).unwrap();
        slow.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
        let began = Instant::now();
        thread::sleep(Duration::from_millis(450));
        *source.data.lock().unwrap() = Some(jpeg());
        let mut stale = Vec::new();
        slow.read_to_end(&mut stale).unwrap();
        assert!(!stale.is_empty());
        assert!(stale.len() < MAX_JPEG_BYTES);
        assert!(began.elapsed() < Duration::from_secs(2));
        let mut fresh = CaptureClient::connect(&directory.socket()).unwrap();
        assert_eq!(fresh.read_frame().unwrap().1, jpeg());
        assert!(source.polls.load(Ordering::Relaxed) > 20);
        runtime.shutdown().unwrap();
    }

    #[test]
    fn restarted_backend_preserves_transport_sequence_and_discards_old_device() {
        let directory = Directory::new();
        let old = Source::new(Some(jpeg()));
        let replacement = Source::new(Some(jpeg()));
        let mut fresh_jpeg = jpeg();
        fresh_jpeg[33] = 9;
        *replacement.data.lock().unwrap() = Some(fresh_jpeg.clone());
        let previous = old.clone();
        let current = replacement.clone();
        let mut initial = true;
        let runtime = CaptureRuntime::start(directory.socket(), move || {
            if initial {
                initial = false;
                Ok(previous.backend())
            } else {
                Ok(current.backend())
            }
        })
        .unwrap();
        let mut client = CaptureClient::connect(&directory.socket()).unwrap();
        let (first, body) = client.read_frame().unwrap();
        assert_eq!(body, jpeg());
        old.failed.store(true, Ordering::Release);
        let mut last = first.sequence;
        let mut saw_offline = false;
        let began = Instant::now();
        loop {
            let (status, body) = client.read_frame().unwrap();
            assert!(status.sequence >= last);
            last = status.sequence;
            saw_offline |= status.capability.state == DeviceState::Offline;
            if !body.is_empty() {
                if body == fresh_jpeg {
                    assert!(status.sequence > first.sequence);
                    break;
                }
                assert_eq!(body, jpeg());
            }
            assert!(began.elapsed() < Duration::from_secs(3));
        }
        assert!(saw_offline);
        assert!(replacement.polls.load(Ordering::Relaxed) > 0);
        runtime.shutdown().unwrap();
    }

    #[test]
    fn client_connect_is_bounded_when_listener_backlog_is_full() {
        let directory = Directory::new();
        let listener = directory.listen();
        assert_eq!(unsafe { libc::listen(listener.as_raw_fd(), 1) }, 0);
        let mut address: libc::sockaddr_un = unsafe { std::mem::zeroed() };
        address.sun_family = libc::AF_UNIX as libc::sa_family_t;
        let path = directory.socket();
        let bytes = path.as_os_str().as_bytes();
        for (target, byte) in address.sun_path.iter_mut().zip(bytes) {
            *target = *byte as libc::c_char;
        }
        let length = (std::mem::offset_of!(libc::sockaddr_un, sun_path) + bytes.len() + 1)
            as libc::socklen_t;
        #[cfg(any(
            target_os = "macos",
            target_os = "ios",
            target_os = "freebsd",
            target_os = "openbsd",
            target_os = "netbsd",
            target_os = "dragonfly"
        ))]
        {
            address.sun_len = length as u8;
        }
        let mut queued = Vec::new();
        let mut connected = 0;
        for _ in 0..32 {
            let raw = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM, 0) };
            assert!(raw >= 0);
            let socket = unsafe { OwnedFd::from_raw_fd(raw) };
            assert_eq!(
                unsafe { libc::fcntl(raw, libc::F_SETFL, libc::O_NONBLOCK) },
                0
            );
            if unsafe { libc::connect(raw, (&address as *const libc::sockaddr_un).cast(), length) }
                == 0
            {
                connected += 1;
            }
            queued.push(socket);
        }
        assert!(connected > 0 && connected < 32);
        let began = Instant::now();
        assert!(CaptureClient::connect(&path).is_err());
        assert!(began.elapsed() < Duration::from_millis(1500));
        drop(queued);
    }
}
