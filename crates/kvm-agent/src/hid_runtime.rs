//! A private local HID transport with a device-owned monotonic lease timer.
//!
//! Each JSON request occupies one newline-terminated line of at most 4096
//! bytes, excluding the newline. A connection must send `hello` and use its
//! returned session for subsequent requests. Only a single client is accepted.
//! The caller owns the socket's parent directory and supplies bounded backend
//! operations. Production gadget descriptors are opened nonblocking.

use crate::{AgentError, FileHid, HidBackend, HidReport, HidWatchdog};
use serde::{Deserialize, Serialize};
#[cfg(target_os = "linux")]
use std::{fs::OpenOptions, os::unix::fs::OpenOptionsExt};
use std::{
    fs::{self, File},
    io::{self, Read, Write},
    os::fd::AsRawFd,
    os::unix::{
        fs::{FileTypeExt, MetadataExt, PermissionsExt},
        net::{UnixListener, UnixStream},
    },
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

pub const HID_PROTOCOL_VERSION: u8 = 1;
pub const MAX_REQUEST_BYTES: usize = 4096;
pub const MAX_LEASE_TTL_MS: u64 = 2500;
const TICK_INTERVAL: Duration = Duration::from_millis(5);
const MAX_RESPONSE_BYTES: usize = 256;

#[derive(Debug, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum HidRequest {
    Hello {
        version: u8,
    },
    Grant {
        version: u8,
        session: String,
        generation: u64,
        ttl_ms: u64,
    },
    Renew {
        version: u8,
        session: String,
        generation: u64,
        sequence: u64,
        ttl_ms: u64,
    },
    Write {
        version: u8,
        session: String,
        generation: u64,
        sequence: u64,
        keyboard: [u8; 8],
        mouse: [u8; 4],
    },
    Revoke {
        version: u8,
        session: String,
        generation: u64,
    },
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct HidResponse {
    pub version: u8,
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl HidResponse {
    fn success(session: Option<String>) -> Self {
        Self {
            version: HID_PROTOCOL_VERSION,
            ok: true,
            session,
            error: None,
        }
    }

    fn error(error: &str) -> Self {
        Self {
            version: HID_PROTOCOL_VERSION,
            ok: false,
            session: None,
            error: Some(error.to_owned()),
        }
    }
}

/// A running device timer. Dropping or shutting down the handle releases input
/// and waits for the worker. Backend calls must have bounded execution time.
pub struct HidRuntime {
    stop: Arc<AtomicBool>,
    worker: Option<JoinHandle<io::Result<()>>>,
}

impl HidRuntime {
    pub fn start<B: HidBackend + Send + 'static>(
        socket_path: impl AsRef<Path>,
        mut backend: B,
    ) -> io::Result<Self> {
        let socket_path = socket_path.as_ref();
        let parent = socket_path.parent().ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "socket parent is required")
        })?;
        let directory = fs::symlink_metadata(parent)?;
        // A writable parent would allow another user to replace the socket.
        if !directory.is_dir()
            || directory.uid() != unsafe { libc::geteuid() }
            || directory.mode() & 0o022 != 0
        {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "socket parent must be an owner-managed directory",
            ));
        }
        // bind() refuses all pre-existing paths. Never unlink one to start.
        let listener = UnixListener::bind(socket_path)?;
        let metadata = fs::symlink_metadata(socket_path)?;
        let cleanup = SocketCleanup {
            path: socket_path.to_path_buf(),
            device: metadata.dev(),
            inode: metadata.ino(),
        };
        fs::set_permissions(socket_path, fs::Permissions::from_mode(0o600))?;
        listener.set_nonblocking(true)?;
        backend.release_all().map_err(backend_io_error)?;
        if !backend.is_ready() {
            return Err(backend_io_error(AgentError::Offline));
        }
        let stop = Arc::new(AtomicBool::new(false));
        let worker_stop = Arc::clone(&stop);
        let worker = thread::Builder::new()
            .name("ohmykvm-hid".to_owned())
            .spawn(move || {
                let _cleanup = cleanup;
                let result = run_loop(&listener, &mut backend, &worker_stop);
                let release = backend.release_all().map_err(backend_io_error);
                result.and(release)
            })?;
        Ok(Self {
            stop,
            worker: Some(worker),
        })
    }

    pub fn request_stop(&self) {
        self.stop.store(true, Ordering::Release);
    }

    pub fn is_finished(&self) -> bool {
        self.worker.as_ref().is_none_or(JoinHandle::is_finished)
    }

    pub fn shutdown(mut self) -> io::Result<()> {
        self.request_stop();
        self.join()
    }

    fn join(&mut self) -> io::Result<()> {
        match self.worker.take() {
            Some(worker) => worker
                .join()
                .map_err(|_| io::Error::other("HID worker panicked"))?,
            None => Ok(()),
        }
    }
}

impl Drop for HidRuntime {
    fn drop(&mut self) {
        self.request_stop();
        let _ = self.join();
    }
}

struct SocketCleanup {
    path: PathBuf,
    device: u64,
    inode: u64,
}

impl Drop for SocketCleanup {
    fn drop(&mut self) {
        if fs::symlink_metadata(&self.path).is_ok_and(|metadata| {
            metadata.file_type().is_socket()
                && metadata.dev() == self.device
                && metadata.ino() == self.inode
        }) {
            let _ = fs::remove_file(&self.path);
        }
    }
}

struct BorrowedBackend<'a, B>(&'a mut B);

impl<B: HidBackend> HidBackend for BorrowedBackend<'_, B> {
    fn is_ready(&self) -> bool {
        self.0.is_ready()
    }

    fn write(&mut self, report: HidReport) -> Result<(), AgentError> {
        self.0.write(report)
    }

    fn release_all(&mut self) -> Result<(), AgentError> {
        self.0.release_all()
    }
}

struct Client {
    stream: UnixStream,
    session: String,
    handshake: bool,
    accepted: Instant,
    input: Vec<u8>,
    output: Vec<u8>,
    output_offset: usize,
    close_after_write: bool,
}

impl Client {
    fn new(stream: UnixStream) -> io::Result<Self> {
        stream.set_nonblocking(true)?;
        Ok(Self {
            stream,
            session: fresh_session()?,
            handshake: false,
            accepted: Instant::now(),
            input: Vec::with_capacity(MAX_REQUEST_BYTES + 1),
            output: Vec::new(),
            output_offset: 0,
            close_after_write: false,
        })
    }

    fn queue_response(&mut self, response: HidResponse) -> io::Result<()> {
        self.output = serde_json::to_vec(&response).map_err(io::Error::other)?;
        if self.output.len() >= MAX_RESPONSE_BYTES {
            return Err(io::Error::other("HID response exceeded its limit"));
        }
        self.output.push(b'\n');
        self.output_offset = 0;
        Ok(())
    }

    fn flush_response(&mut self) -> bool {
        match self.stream.write(&self.output[self.output_offset..]) {
            Ok(0) => return false,
            Ok(count) => self.output_offset += count,
            Err(error) => {
                return matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                );
            }
        }
        if self.output_offset < self.output.len() {
            return true;
        }
        self.output.clear();
        self.output_offset = 0;
        !self.close_after_write
    }

    /// At most one small read, one response write and one request per tick.
    fn step<B: HidBackend>(&mut self, watchdog: &mut HidWatchdog<B>) -> io::Result<bool> {
        if !self.handshake && self.accepted.elapsed() >= Duration::from_millis(MAX_LEASE_TTL_MS) {
            return Ok(false);
        }
        if !self.output.is_empty() {
            return Ok(self.flush_response());
        }
        if !self.input.contains(&b'\n') {
            let mut bytes = [0; 512];
            let capacity = bytes.len().min(MAX_REQUEST_BYTES + 1 - self.input.len());
            match self.stream.read(&mut bytes[..capacity]) {
                Ok(0) => return Ok(false),
                Ok(count) => self.input.extend_from_slice(&bytes[..count]),
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Ok(true),
                Err(error) if error.kind() == io::ErrorKind::Interrupted => return Ok(true),
                Err(_) => return Ok(false),
            }
        }
        let Some(newline) = self.input.iter().position(|byte| *byte == b'\n') else {
            return Ok(self.input.len() <= MAX_REQUEST_BYTES);
        };
        if newline > MAX_REQUEST_BYTES {
            return Ok(false);
        }
        let request = serde_json::from_slice::<HidRequest>(&self.input[..newline]);
        self.input.drain(..=newline);
        let response = match request {
            Ok(request) => self.handle(request, watchdog),
            Err(_) => {
                self.close_after_write = true;
                HidResponse::error("invalid_request")
            }
        };
        self.queue_response(response)?;
        Ok(self.flush_response())
    }

    fn handle<B: HidBackend>(
        &mut self,
        request: HidRequest,
        watchdog: &mut HidWatchdog<B>,
    ) -> HidResponse {
        let (version, session) = match &request {
            HidRequest::Hello { version } => (*version, None),
            HidRequest::Grant {
                version, session, ..
            }
            | HidRequest::Renew {
                version, session, ..
            }
            | HidRequest::Write {
                version, session, ..
            }
            | HidRequest::Revoke {
                version, session, ..
            } => (*version, Some(session)),
        };
        if version != HID_PROTOCOL_VERSION {
            return HidResponse::error("unsupported_version");
        }
        if let HidRequest::Hello { .. } = request {
            if self.handshake {
                return HidResponse::error("handshake_complete");
            }
            self.handshake = true;
            return HidResponse::success(Some(self.session.clone()));
        }
        if !self.handshake {
            return HidResponse::error("handshake_required");
        }
        if session.is_none_or(|session| *session != self.session) {
            return HidResponse::error("session_invalid");
        }
        let now = Instant::now();
        let result = match request {
            HidRequest::Grant {
                generation, ttl_ms, ..
            } => deadline(ttl_ms, now).and_then(|end| watchdog.grant(generation, end, now)),
            HidRequest::Renew {
                generation,
                sequence,
                ttl_ms,
                ..
            } => {
                deadline(ttl_ms, now).and_then(|end| watchdog.renew(generation, sequence, end, now))
            }
            HidRequest::Write {
                generation,
                sequence,
                keyboard,
                mouse,
                ..
            } => {
                let report = HidReport { keyboard, mouse };
                if !valid_report(&report) {
                    return HidResponse::error("invalid_report");
                }
                watchdog.write(generation, sequence, report, now)
            }
            HidRequest::Revoke { generation, .. } => watchdog.revoke(generation),
            HidRequest::Hello { .. } => unreachable!(),
        };
        match result {
            Ok(()) => HidResponse::success(None),
            Err(error) => HidResponse::error(match error {
                AgentError::LeaseInvalid => "lease_invalid",
                AgentError::LeaseBusy => "lease_busy",
                AgentError::SequenceRejected => "sequence_rejected",
                AgentError::Offline => "offline",
                _ => "hid_fault",
            }),
        }
    }
}

fn deadline(ttl_ms: u64, now: Instant) -> Result<Instant, AgentError> {
    if !(1..=MAX_LEASE_TTL_MS).contains(&ttl_ms) {
        return Err(AgentError::LeaseInvalid);
    }
    Ok(now + Duration::from_millis(ttl_ms))
}

fn valid_report(report: &HidReport) -> bool {
    if report.keyboard[1] != 0 || report.mouse[0] & !0x07 != 0 {
        return false;
    }
    let keys = &report.keyboard[2..];
    for (index, key) in keys.iter().enumerate() {
        if *key != 0 && (!matches!(*key, 0x04..=0xa4 | 0xb0..=0xdd) || keys[..index].contains(key))
        {
            return false;
        }
    }
    report.mouse[1..].iter().all(|axis| *axis != 0x80)
}

fn run_loop<B: HidBackend>(
    listener: &UnixListener,
    backend: &mut B,
    stop: &AtomicBool,
) -> io::Result<()> {
    let mut watchdog = HidWatchdog::new(BorrowedBackend(backend)).map_err(backend_io_error)?;
    let mut client: Option<Client> = None;
    while !stop.load(Ordering::Acquire) {
        // Neither socket backpressure nor an absent client pauses this timer.
        let _ = watchdog.tick(Instant::now());
        match listener.accept() {
            Ok((stream, _)) if client.is_none() => {
                watchdog = HidWatchdog::new(watchdog.into_backend()).map_err(backend_io_error)?;
                client = Some(Client::new(stream)?);
            }
            Ok((stream, _)) => drop(stream),
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
        if let Some(active) = client.as_mut()
            && !active.step(&mut watchdog)?
        {
            client = None;
            // A new watchdog always neutralizes and resets generation state.
            watchdog = HidWatchdog::new(watchdog.into_backend()).map_err(backend_io_error)?;
        }
        wait_for_activity(listener, client.as_ref())?;
    }
    Ok(())
}

/// Wake on the next request or writable response. The watchdog interval caps
/// idle waits but does not limit the throughput of a busy control connection.
fn wait_for_activity(listener: &UnixListener, client: Option<&Client>) -> io::Result<()> {
    let mut fds = [
        libc::pollfd {
            fd: listener.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        },
        libc::pollfd {
            fd: -1,
            events: libc::POLLIN,
            revents: 0,
        },
    ];
    if let Some(client) = client {
        fds[1].fd = client.stream.as_raw_fd();
        if !client.output.is_empty() {
            // Stop reading while the previous response is backpressured.
            fds[1].events = libc::POLLOUT;
        } else if client.input.contains(&b'\n') {
            // A previous read already buffered another complete request.
            return Ok(());
        }
    }
    // SAFETY: both descriptors are borrowed for the duration of poll. A
    // negative client descriptor is ignored when no client is connected.
    let result = unsafe {
        libc::poll(
            fds.as_mut_ptr(),
            fds.len() as libc::nfds_t,
            TICK_INTERVAL.as_millis() as i32,
        )
    };
    if result < 0 {
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
    Ok(())
}

fn backend_io_error(error: AgentError) -> io::Error {
    io::Error::other(error)
}

fn fresh_session() -> io::Result<String> {
    let mut bytes = [0u8; 16];
    loop {
        // getentropy fills the whole small buffer from the operating system.
        if unsafe { libc::getentropy(bytes.as_mut_ptr().cast(), bytes.len()) } == 0 {
            break;
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
    Ok(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
}

/// Open distinct Linux HID character devices without following symlinks or
/// creating files. Initialization writes neutral reports before returning.
#[cfg(target_os = "linux")]
pub fn open_linux_hid(keyboard: &Path, mouse: &Path) -> io::Result<FileHid<File, File>> {
    if keyboard == mouse || !keyboard.is_absolute() || !mouse.is_absolute() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "keyboard and mouse require distinct absolute device paths",
        ));
    }
    let open = |path| {
        OpenOptions::new()
            .write(true)
            .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(path)
    };
    let keyboard = open(keyboard)?;
    let mouse = open(mouse)?;
    let keyboard_metadata = keyboard.metadata()?;
    let mouse_metadata = mouse.metadata()?;
    if !keyboard_metadata.file_type().is_char_device()
        || !mouse_metadata.file_type().is_char_device()
        || keyboard_metadata.rdev() == mouse_metadata.rdev()
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "keyboard and mouse must be distinct character devices",
        ));
    }
    FileHid::new(keyboard, mouse).map_err(backend_io_error)
}

#[cfg(not(target_os = "linux"))]
pub fn open_linux_hid(_keyboard: &Path, _mouse: &Path) -> io::Result<FileHid<File, File>> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "production HID gadget devices require Linux",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::MemoryHid;
    use serde_json::{Value, json};
    use std::{
        io::{BufRead, BufReader},
        net::Shutdown,
        sync::Mutex,
    };

    #[derive(Clone, Default)]
    struct SharedMemory(Arc<Mutex<MemoryHid>>);

    impl SharedMemory {
        fn last(&self) -> HidReport {
            self.0.lock().unwrap().reports().last().unwrap().clone()
        }

        fn reports(&self) -> Vec<HidReport> {
            self.0.lock().unwrap().reports().to_vec()
        }
    }

    impl HidBackend for SharedMemory {
        fn is_ready(&self) -> bool {
            self.0.lock().unwrap().is_ready()
        }

        fn write(&mut self, report: HidReport) -> Result<(), AgentError> {
            self.0.lock().unwrap().write(report)
        }

        fn release_all(&mut self) -> Result<(), AgentError> {
            self.0.lock().unwrap().release_all()
        }
    }

    struct TestDirectory(PathBuf);

    impl TestDirectory {
        fn new() -> Self {
            // Keep the Unix socket path below macOS's 104-byte limit.
            let path = std::env::temp_dir().join(format!(
                "ohid-{}-{}",
                std::process::id(),
                &fresh_session().unwrap()[..12]
            ));
            fs::create_dir(&path).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
            Self(path)
        }

        fn socket(&self) -> PathBuf {
            self.0.join("hid.sock")
        }
    }

    impl Drop for TestDirectory {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    struct Peer {
        reader: BufReader<UnixStream>,
        writer: UnixStream,
        session: String,
    }

    impl Peer {
        fn connect(path: &Path) -> Self {
            let stream = UnixStream::connect(path).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            stream
                .set_write_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            let mut peer = Self {
                reader: BufReader::new(stream.try_clone().unwrap()),
                writer: stream,
                session: String::new(),
            };
            let response = peer.send(json!({"type":"hello","version":1}));
            assert!(response.ok);
            peer.session = response.session.unwrap();
            peer
        }

        fn send(&mut self, request: Value) -> HidResponse {
            serde_json::to_writer(&mut self.writer, &request).unwrap();
            self.writer.write_all(b"\n").unwrap();
            self.receive()
        }

        fn receive(&mut self) -> HidResponse {
            let mut line = String::new();
            assert_ne!(self.reader.read_line(&mut line).unwrap(), 0);
            assert!(line.len() <= MAX_RESPONSE_BYTES);
            serde_json::from_str(&line).unwrap()
        }

        fn grant(&mut self, generation: u64, ttl_ms: u64) -> HidResponse {
            self.send(json!({"type":"grant","version":1,"session":self.session,
                "generation":generation,"ttl_ms":ttl_ms}))
        }

        fn press(&mut self, generation: u64, sequence: u64) -> HidResponse {
            self.send(json!({"type":"write","version":1,"session":self.session,
                "generation":generation,"sequence":sequence,
                "keyboard":[0,0,4,0,0,0,0,0],"mouse":[1,7,0,0]}))
        }
    }

    fn neutral() -> HidReport {
        HidReport {
            keyboard: [0; 8],
            mouse: [0; 4],
        }
    }

    fn pressed() -> HidReport {
        HidReport {
            keyboard: [0, 0, 4, 0, 0, 0, 0, 0],
            mouse: [1, 7, 0, 0],
        }
    }

    fn wait_until(mut condition: impl FnMut() -> bool) {
        let end = Instant::now() + Duration::from_secs(2);
        while !condition() {
            assert!(Instant::now() < end, "condition did not become true");
            thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn sequential_input_does_not_wait_for_each_watchdog_tick() {
        let directory = TestDirectory::new();
        let backend = SharedMemory::default();
        let runtime = HidRuntime::start(directory.socket(), backend.clone()).unwrap();
        let mut client = crate::hid_client::HidClient::connect(&directory.socket()).unwrap();
        client
            .grant(1, Duration::from_millis(MAX_LEASE_TTL_MS))
            .unwrap();
        // A 125 Hz mouse and simultaneous keys must not accumulate a queue.
        // Use a whole burst to tolerate scheduler jitter on individual replies.
        let start = Instant::now();
        for sequence in 1..=100 {
            client.write(1, sequence, pressed()).unwrap();
        }
        let elapsed = start.elapsed();
        eprintln!("100 serial HID socket exchanges with a memory backend took {elapsed:?}");
        client.revoke(1).unwrap();
        assert_eq!(backend.last(), neutral());
        assert_eq!(
            backend
                .reports()
                .iter()
                .filter(|r| **r == pressed())
                .count(),
            100
        );
        runtime.shutdown().unwrap();
        assert!(
            elapsed < Duration::from_millis(400),
            "100 exchanges took {elapsed:?}"
        );
    }

    #[test]
    fn buffered_requests_are_answered_in_order_before_another_socket_read() {
        let (stream, peer) = UnixStream::pair().unwrap();
        let mut client = Client::new(stream).unwrap();
        let mut watchdog = HidWatchdog::new(SharedMemory::default()).unwrap();
        let mut reader = BufReader::new(peer);
        reader.get_ref().set_nonblocking(true).unwrap();
        client.input = br#"{"type":"hello","version":1}
{"type":"hello","version":1}
"#
        .to_vec();
        let mut line = String::new();
        assert!(client.step(&mut watchdog).unwrap());
        reader.read_line(&mut line).unwrap();
        assert!(serde_json::from_str::<HidResponse>(&line).unwrap().ok);
        line.clear();
        assert!(client.step(&mut watchdog).unwrap());
        reader.read_line(&mut line).unwrap();
        assert_eq!(
            serde_json::from_str::<HidResponse>(&line)
                .unwrap()
                .error
                .as_deref(),
            Some("handshake_complete")
        );
    }

    #[test]
    fn lease_expires_without_further_messages() {
        let directory = TestDirectory::new();
        let backend = SharedMemory::default();
        let runtime = HidRuntime::start(directory.socket(), backend.clone()).unwrap();
        assert_eq!(
            fs::metadata(directory.socket()).unwrap().mode() & 0o777,
            0o600
        );
        let mut peer = Peer::connect(&directory.socket());
        assert!(peer.grant(1, 100).ok);
        assert!(peer.press(1, 1).ok);
        assert_eq!(backend.last(), pressed());
        wait_until(|| backend.last() == neutral());
        assert_eq!(peer.press(1, 2).error.as_deref(), Some("lease_invalid"));
        assert_eq!(
            peer.send(json!({"type":"renew","version":1,"session":peer.session,
                "generation":1,"sequence":3,"ttl_ms":500}))
                .error
                .as_deref(),
            Some("lease_invalid")
        );
        runtime.shutdown().unwrap();
        assert!(!directory.socket().exists());
    }

    #[test]
    fn stale_sequence_generation_and_ttl_are_rejected() {
        let directory = TestDirectory::new();
        let backend = SharedMemory::default();
        let runtime = HidRuntime::start(directory.socket(), backend.clone()).unwrap();
        let mut peer = Peer::connect(&directory.socket());
        for ttl in [0, MAX_LEASE_TTL_MS + 1] {
            assert_eq!(peer.grant(1, ttl).error.as_deref(), Some("lease_invalid"));
        }
        assert!(peer.grant(1, MAX_LEASE_TTL_MS).ok);
        assert!(peer.press(1, 1).ok);
        assert_eq!(peer.press(1, 1).error.as_deref(), Some("sequence_rejected"));
        assert_eq!(
            peer.send(json!({"type":"renew","version":1,"session":peer.session,
                "generation":1,"sequence":1,"ttl_ms":200}))
                .error
                .as_deref(),
            Some("sequence_rejected")
        );
        assert!(
            peer.send(json!({"type":"renew","version":1,"session":peer.session,
            "generation":1,"sequence":2,"ttl_ms":200}))
                .ok
        );
        assert!(
            peer.send(json!({"type":"revoke","version":1,"session":peer.session,
            "generation":1}))
                .ok
        );
        assert_eq!(backend.last(), neutral());
        assert_eq!(peer.grant(1, 200).error.as_deref(), Some("lease_invalid"));
        assert!(peer.grant(2, 200).ok);
        assert_eq!(
            peer.send(json!({"type":"revoke","version":1,"session":peer.session,
            "generation":1}))
                .error
                .as_deref(),
            Some("lease_invalid")
        );
        runtime.shutdown().unwrap();
    }

    #[test]
    fn disconnect_and_stop_release_input() {
        let directory = TestDirectory::new();
        let backend = SharedMemory::default();
        let runtime = HidRuntime::start(directory.socket(), backend.clone()).unwrap();
        let mut peer = Peer::connect(&directory.socket());
        assert!(peer.grant(1, MAX_LEASE_TTL_MS).ok);
        assert!(peer.press(1, 1).ok);
        drop(peer);
        wait_until(|| backend.last() == neutral());
        let mut peer = Peer::connect(&directory.socket());
        assert!(peer.grant(1, MAX_LEASE_TTL_MS).ok);
        assert!(peer.press(1, 1).ok);
        runtime.shutdown().unwrap();
        assert_eq!(backend.last(), neutral());
    }

    #[test]
    fn fresh_handshake_rejects_replay_from_an_old_connection() {
        let directory = TestDirectory::new();
        let backend = SharedMemory::default();
        let runtime = HidRuntime::start(directory.socket(), backend.clone()).unwrap();
        let mut old = Peer::connect(&directory.socket());
        let old_session = old.session.clone();
        assert!(old.grant(20, 500).ok);
        assert!(old.press(20, 1).ok);
        drop(old);
        wait_until(|| backend.last() == neutral());
        let mut new = Peer::connect(&directory.socket());
        assert_ne!(old_session, new.session);
        assert_eq!(
            new.send(json!({"type":"grant","version":1,"session":old_session,
            "generation":21,"ttl_ms":500}))
                .error
                .as_deref(),
            Some("session_invalid")
        );
        assert!(new.grant(1, 500).ok);
        runtime.shutdown().unwrap();
    }

    #[test]
    fn truncated_oversized_and_invalid_requests_release_input() {
        for bytes in [
            b"{\"type\":\"write\"".to_vec(),
            vec![b'x'; MAX_REQUEST_BYTES + 1],
            b"{\"type\":\"unknown\",\"version\":1}\n".to_vec(),
        ] {
            let directory = TestDirectory::new();
            let backend = SharedMemory::default();
            let runtime = HidRuntime::start(directory.socket(), backend.clone()).unwrap();
            let mut peer = Peer::connect(&directory.socket());
            assert!(peer.grant(1, MAX_LEASE_TTL_MS).ok);
            assert!(peer.press(1, 1).ok);
            peer.writer.write_all(&bytes).unwrap();
            peer.writer.shutdown(Shutdown::Write).unwrap();
            wait_until(|| backend.last() == neutral());
            runtime.shutdown().unwrap();
        }
    }

    #[test]
    fn flood_and_response_backpressure_cannot_pause_the_timer() {
        let directory = TestDirectory::new();
        let backend = SharedMemory::default();
        let runtime = HidRuntime::start(directory.socket(), backend.clone()).unwrap();
        let mut peer = Peer::connect(&directory.socket());
        assert!(peer.grant(1, 100).ok);
        assert!(peer.press(1, 1).ok);
        peer.writer.set_nonblocking(true).unwrap();
        let request = format!(
            "{{\"type\":\"write\",\"version\":1,\"session\":\"{}\",\"generation\":1,\"sequence\":1,\"keyboard\":[0,0,4,0,0,0,0,0],\"mouse\":[1,7,0,0]}}\n",
            peer.session
        );
        let end = Instant::now() + Duration::from_millis(300);
        while Instant::now() < end {
            match peer.writer.write(request.as_bytes()) {
                Ok(_) => {}
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(1));
                }
                Err(_) => break,
            }
        }
        assert_eq!(backend.last(), neutral());
        runtime.shutdown().unwrap();
        assert_eq!(
            backend
                .reports()
                .iter()
                .filter(|report| **report == pressed())
                .count(),
            1
        );
    }

    #[test]
    fn failed_input_is_discarded_and_only_neutral_reports_are_retried() {
        let directory = TestDirectory::new();
        let backend = SharedMemory::default();
        let runtime = HidRuntime::start(directory.socket(), backend.clone()).unwrap();
        let mut peer = Peer::connect(&directory.socket());
        assert!(peer.grant(1, 500).ok);
        backend
            .0
            .lock()
            .unwrap()
            .inject_fault(Some(crate::DeviceFault::WriteFailed));
        assert_eq!(peer.press(1, 1).error.as_deref(), Some("hid_fault"));
        backend.0.lock().unwrap().inject_fault(None);
        assert!(peer.grant(2, 500).ok);
        assert!(backend.reports().iter().all(|report| *report == neutral()));
        runtime.shutdown().unwrap();
    }

    #[test]
    fn report_shapes_key_usages_and_motion_bounds_are_checked() {
        let directory = TestDirectory::new();
        let backend = SharedMemory::default();
        let runtime = HidRuntime::start(directory.socket(), backend.clone()).unwrap();
        let mut peer = Peer::connect(&directory.socket());
        assert!(peer.grant(1, 1000).ok);
        for (keyboard, mouse) in [
            ([0, 1, 4, 0, 0, 0, 0, 0], [0; 4]),
            ([0, 0, 3, 0, 0, 0, 0, 0], [0; 4]),
            ([0, 0, 0xA5, 0, 0, 0, 0, 0], [0; 4]),
            ([0, 0, 4, 4, 0, 0, 0, 0], [0; 4]),
            ([0; 8], [8, 0, 0, 0]),
            ([0; 8], [0, 128, 0, 0]),
        ] {
            assert_eq!(
                peer.send(json!({"type":"write","version":1,"session":peer.session,
                "generation":1,"sequence":1,"keyboard":keyboard,"mouse":mouse}))
                    .error
                    .as_deref(),
                Some("invalid_report")
            );
        }
        assert!(
            peer.send(json!({"type":"write","version":1,"session":peer.session,
            "generation":1,"sequence":1,"keyboard":[255,0,221,0,0,0,0,0],
            "mouse":[7,127,129,0]}))
                .ok
        );
        assert_eq!(
            backend
                .reports()
                .iter()
                .filter(|report| **report != neutral())
                .count(),
            1
        );
        runtime.shutdown().unwrap();
        assert!(
            serde_json::from_value::<HidRequest>(json!({"type":"write","version":1,
            "session":"x","generation":1,"sequence":1,"keyboard":[0,0,0,0,0,0,0],"mouse":[0,0,0,0]}))
            .is_err()
        );
    }

    #[test]
    fn only_one_client_is_accepted_and_hello_is_required() {
        let directory = TestDirectory::new();
        let backend = SharedMemory::default();
        let runtime = HidRuntime::start(directory.socket(), backend.clone()).unwrap();
        let mut first = Peer::connect(&directory.socket());
        let mut second = UnixStream::connect(directory.socket()).unwrap();
        second
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let mut byte = [0];
        assert_eq!(second.read(&mut byte).unwrap(), 0);
        assert!(first.grant(1, 500).ok);
        assert!(first.press(1, 1).ok);
        runtime.shutdown().unwrap();
        let runtime = HidRuntime::start(directory.socket(), backend).unwrap();
        let stream = UnixStream::connect(directory.socket()).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let mut peer = Peer {
            writer: stream.try_clone().unwrap(),
            reader: BufReader::new(stream),
            session: "old".to_owned(),
        };
        assert_eq!(
            peer.grant(1, 500).error.as_deref(),
            Some("handshake_required")
        );
        runtime.shutdown().unwrap();
    }

    #[test]
    fn restart_starts_neutral_and_preserves_occupied_paths() {
        let directory = TestDirectory::new();
        let backend = SharedMemory::default();
        let runtime = HidRuntime::start(directory.socket(), backend.clone()).unwrap();
        let inode = fs::symlink_metadata(directory.socket()).unwrap().ino();
        assert!(HidRuntime::start(directory.socket(), SharedMemory::default()).is_err());
        assert_eq!(
            fs::symlink_metadata(directory.socket()).unwrap().ino(),
            inode
        );
        let mut peer = Peer::connect(&directory.socket());
        assert!(peer.grant(1, MAX_LEASE_TTL_MS).ok);
        assert!(peer.press(1, 1).ok);
        runtime.shutdown().unwrap();
        let runtime = HidRuntime::start(directory.socket(), backend.clone()).unwrap();
        assert_eq!(backend.last(), neutral());
        runtime.shutdown().unwrap();
        fs::write(directory.socket(), b"do not unlink").unwrap();
        assert!(HidRuntime::start(directory.socket(), backend).is_err());
        assert_eq!(fs::read(directory.socket()).unwrap(), b"do not unlink");
    }

    #[cfg(not(target_os = "linux"))]
    #[test]
    fn production_device_open_is_explicitly_unsupported() {
        let directory = TestDirectory::new();
        let error = open_linux_hid(&directory.0.join("keyboard"), &directory.0.join("mouse"))
            .err()
            .unwrap();
        assert_eq!(error.kind(), io::ErrorKind::Unsupported);
        assert!(!directory.0.join("keyboard").exists());
    }
}
