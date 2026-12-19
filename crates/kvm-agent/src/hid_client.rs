//! Bounded synchronous Unix HID client. Run on a dedicated blocking worker.
//! A failed exchange drops the connection. Recovery needs a fresh handshake.
use crate::{
    HidReport,
    hid_runtime::{HID_PROTOCOL_VERSION, HidRequest, HidResponse},
};
use std::{
    fs,
    io::{self, Read, Write},
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd},
        unix::{
            ffi::OsStrExt,
            fs::{FileTypeExt, MetadataExt},
            net::UnixStream,
        },
    },
    path::Path,
    time::{Duration, Instant},
};
const DEADLINE: Duration = Duration::from_millis(100);
const RESPONSE_LIMIT: usize = 4096;

pub struct HidClient {
    stream: Option<UnixStream>,
    session: String,
    last_exchange_duration: Option<Duration>,
}
impl HidClient {
    pub fn connect(path: &Path) -> io::Result<Self> {
        let began = Instant::now();
        validate_socket(path)?;
        let stream = connect_deadline(path, began)?;
        let mut client = Self {
            stream: Some(stream),
            session: String::new(),
            last_exchange_duration: None,
        };
        let response = client.exchange(
            HidRequest::Hello {
                version: HID_PROTOCOL_VERSION,
            },
            began,
        )?;
        client.session = response
            .session
            .filter(|session| {
                session.len() == 32 && session.bytes().all(|byte| byte.is_ascii_hexdigit())
            })
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "invalid HID handshake"))?;
        Ok(client)
    }

    /// Duration of the most recent completed request/response attempt.
    pub fn last_exchange_duration(&self) -> Option<Duration> {
        self.last_exchange_duration
    }
    /// Nonblocking liveness observation. Unexpected input invalidates the peer.
    pub fn is_connected(&mut self) -> bool {
        let Some(stream) = self.stream.as_ref() else {
            return false;
        };
        let mut byte = 0u8;
        let result = unsafe {
            libc::recv(
                stream.as_raw_fd(),
                (&mut byte as *mut u8).cast(),
                1,
                libc::MSG_PEEK | libc::MSG_DONTWAIT,
            )
        };
        if result < 0
            && matches!(
                io::Error::last_os_error().kind(),
                io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
            )
        {
            return true;
        }
        self.stream = None;
        false
    }

    pub fn grant(&mut self, generation: u64, ttl: Duration) -> io::Result<()> {
        let ttl_ms = ttl_millis(ttl)?;
        self.request(HidRequest::Grant {
            version: HID_PROTOCOL_VERSION,
            session: self.session.clone(),
            generation,
            ttl_ms,
        })
    }
    pub fn renew(&mut self, generation: u64, sequence: u64, ttl: Duration) -> io::Result<()> {
        let ttl_ms = ttl_millis(ttl)?;
        self.request(HidRequest::Renew {
            version: HID_PROTOCOL_VERSION,
            session: self.session.clone(),
            generation,
            sequence,
            ttl_ms,
        })
    }
    pub fn write(&mut self, generation: u64, sequence: u64, report: HidReport) -> io::Result<()> {
        self.request(HidRequest::Write {
            version: HID_PROTOCOL_VERSION,
            session: self.session.clone(),
            generation,
            sequence,
            keyboard: report.keyboard,
            mouse: report.mouse,
        })
    }
    pub fn revoke(&mut self, generation: u64) -> io::Result<()> {
        self.request(HidRequest::Revoke {
            version: HID_PROTOCOL_VERSION,
            session: self.session.clone(),
            generation,
        })
    }
    fn request(&mut self, request: HidRequest) -> io::Result<()> {
        let response = self.exchange(request, Instant::now())?;
        if response.session.is_some() {
            self.stream = None;
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "unexpected HID session",
            ));
        }
        Ok(())
    }
    fn exchange(&mut self, request: HidRequest, began: Instant) -> io::Result<HidResponse> {
        let result = (|| {
            let stream = self
                .stream
                .as_mut()
                .ok_or_else(|| io::Error::new(io::ErrorKind::NotConnected, "HID disconnected"))?;
            let mut bytes = serde_json::to_vec(&request).map_err(io::Error::other)?;
            bytes.push(b'\n');
            let mut offset = 0;
            while offset < bytes.len() {
                poll(stream.as_raw_fd(), libc::POLLOUT, began)?;
                match stream.write(&bytes[offset..]) {
                    Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
                    Ok(count) => offset += count,
                    Err(e)
                        if matches!(
                            e.kind(),
                            io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock
                        ) => {}
                    Err(e) => return Err(e),
                }
            }
            let mut response = Vec::new();
            loop {
                poll(stream.as_raw_fd(), libc::POLLIN, began)?;
                let mut byte = [0];
                match stream.read(&mut byte) {
                    Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
                    Ok(_) => {
                        if byte[0] == b'\n' {
                            break;
                        }
                        if response.len() >= RESPONSE_LIMIT {
                            return Err(io::Error::new(
                                io::ErrorKind::InvalidData,
                                "HID response too large",
                            ));
                        }
                        response.push(byte[0]);
                    }
                    Err(e)
                        if matches!(
                            e.kind(),
                            io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock
                        ) => {}
                    Err(e) => return Err(e),
                }
            }
            let response: HidResponse =
                serde_json::from_slice(&response).map_err(io::Error::other)?;
            if response.version != HID_PROTOCOL_VERSION || !response.ok || response.error.is_some()
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "HID request rejected",
                ));
            }
            if began.elapsed() >= DEADLINE {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "HID request timeout",
                ));
            }
            Ok(response)
        })();
        self.last_exchange_duration = Some(began.elapsed());
        if result.is_err() {
            self.stream = None;
        }
        result
    }
}
fn ttl_millis(ttl: Duration) -> io::Result<u64> {
    let millis = ttl.as_millis();
    if !(1..=2500).contains(&millis) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid HID lease duration",
        ));
    }
    Ok(millis as u64)
}
fn validate_socket(path: &Path) -> io::Result<()> {
    if !path.is_absolute() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let parent = fs::symlink_metadata(path.parent().ok_or(io::ErrorKind::InvalidInput)?)?;
    let socket = fs::symlink_metadata(path)?;
    let uid = unsafe { libc::geteuid() };
    if !parent.is_dir()
        || parent.uid() != uid
        || parent.mode() & 0o022 != 0
        || !socket.file_type().is_socket()
        || socket.uid() != uid
        || socket.mode() & 0o077 != 0
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "private owner-managed HID socket required",
        ));
    }
    Ok(())
}
fn connect_deadline(path: &Path, began: Instant) -> io::Result<UnixStream> {
    let bytes = path.as_os_str().as_bytes();
    let mut address: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    if bytes.len() >= address.sun_path.len() || bytes.contains(&0) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    address.sun_family = libc::AF_UNIX as libc::sa_family_t;
    for (target, byte) in address.sun_path.iter_mut().zip(bytes) {
        *target = *byte as libc::c_char;
    }
    let raw = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM, 0) };
    if raw < 0 {
        return Err(io::Error::last_os_error());
    }
    let fd = unsafe { OwnedFd::from_raw_fd(raw) };
    if unsafe { libc::fcntl(raw, libc::F_SETFD, libc::FD_CLOEXEC) } < 0
        || unsafe { libc::fcntl(raw, libc::F_SETFL, libc::O_NONBLOCK) } < 0
    {
        return Err(io::Error::last_os_error());
    }
    let length =
        (std::mem::offset_of!(libc::sockaddr_un, sun_path) + bytes.len() + 1) as libc::socklen_t;
    #[cfg(any(target_os = "macos", target_os = "ios", target_os = "freebsd"))]
    {
        address.sun_len = length as u8;
    }
    if unsafe { libc::connect(raw, (&address as *const libc::sockaddr_un).cast(), length) } < 0 {
        let error = io::Error::last_os_error();
        if error.raw_os_error() != Some(libc::EINPROGRESS) {
            return Err(error);
        }
        poll(raw, libc::POLLOUT, began)?;
        let mut error = 0;
        let mut length = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
        if unsafe {
            libc::getsockopt(
                raw,
                libc::SOL_SOCKET,
                libc::SO_ERROR,
                (&mut error as *mut libc::c_int).cast(),
                &mut length,
            )
        } < 0
        {
            return Err(io::Error::last_os_error());
        }
        if error != 0 {
            return Err(io::Error::from_raw_os_error(error));
        }
    }
    Ok(UnixStream::from(fd))
}
fn poll(fd: libc::c_int, event: libc::c_short, began: Instant) -> io::Result<()> {
    loop {
        let left = DEADLINE
            .checked_sub(began.elapsed())
            .filter(|left| !left.is_zero())
            .ok_or_else(|| io::Error::new(io::ErrorKind::TimedOut, "HID request timeout"))?;
        let mut descriptor = libc::pollfd {
            fd,
            events: event,
            revents: 0,
        };
        let result = unsafe { libc::poll(&mut descriptor, 1, left.as_millis().max(1) as i32) };
        if result > 0 {
            return Ok(());
        }
        if result == 0 {
            continue;
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{MemoryHid, hid_runtime::HidRuntime};
    use std::{
        io::{BufRead, BufReader},
        os::unix::fs::PermissionsExt,
        path::PathBuf,
        sync::atomic::{AtomicU64, Ordering},
        thread,
    };
    static NEXT: AtomicU64 = AtomicU64::new(1);
    struct Root(PathBuf);
    impl Root {
        fn new() -> Self {
            let path = Path::new("/tmp").join(format!(
                "kh-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir(&path).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
            Self(path)
        }
        fn socket(&self) -> PathBuf {
            self.0.join("h.sock")
        }
    }
    impl Drop for Root {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    fn report() -> HidReport {
        HidReport {
            keyboard: [0, 0, 4, 0, 0, 0, 0, 0],
            mouse: [0, 1, 0, 0],
        }
    }
    #[test]
    fn real_runtime_supports_grant_renew_write_revoke_and_fresh_connection() {
        let root = Root::new();
        let runtime = HidRuntime::start(root.socket(), MemoryHid::default()).unwrap();
        let mut client = HidClient::connect(&root.socket()).unwrap();
        client.grant(1, Duration::from_secs(1)).unwrap();
        client.write(1, 1, report()).unwrap();
        client.renew(1, 2, Duration::from_secs(1)).unwrap();
        client.revoke(1).unwrap();
        client.grant(2, Duration::from_secs(1)).unwrap();
        client.revoke(2).unwrap();
        drop(client);
        thread::sleep(Duration::from_millis(30));
        let mut client = HidClient::connect(&root.socket()).unwrap();
        client.grant(1, Duration::from_secs(1)).unwrap();
        drop(client);
        runtime.shutdown().unwrap();
    }
    #[test]
    fn stale_sequences_and_expiry_disable_client_without_replaying() {
        let root = Root::new();
        let runtime = HidRuntime::start(root.socket(), MemoryHid::default()).unwrap();
        let mut client = HidClient::connect(&root.socket()).unwrap();
        client.grant(1, Duration::from_millis(60)).unwrap();
        client.write(1, 1, report()).unwrap();
        assert!(client.write(1, 1, report()).is_err());
        assert_eq!(
            client.revoke(1).unwrap_err().kind(),
            io::ErrorKind::NotConnected
        );
        thread::sleep(Duration::from_millis(30));
        let mut client = HidClient::connect(&root.socket()).unwrap();
        client.grant(1, Duration::from_millis(25)).unwrap();
        thread::sleep(Duration::from_millis(50));
        assert!(client.write(1, 1, report()).is_err());
        drop(client);
        runtime.shutdown().unwrap();
    }
    #[test]
    fn malformed_and_oversized_handshakes_are_rejected() {
        for response in [
            b"{}\n".to_vec(),
            b"{\"version\":2,\"ok\":true}\n".to_vec(),
            vec![b'x'; RESPONSE_LIMIT + 2],
        ] {
            let root = Root::new();
            let listener = std::os::unix::net::UnixListener::bind(root.socket()).unwrap();
            fs::set_permissions(root.socket(), fs::Permissions::from_mode(0o600)).unwrap();
            let worker = thread::spawn(move || {
                let (mut stream, _) = listener.accept().unwrap();
                let mut line = String::new();
                BufReader::new(stream.try_clone().unwrap())
                    .read_line(&mut line)
                    .unwrap();
                let _ = stream.write_all(&response);
            });
            assert!(HidClient::connect(&root.socket()).is_err());
            worker.join().unwrap();
        }
    }
    #[test]
    fn entire_fragmented_handshake_has_one_deadline() {
        let root = Root::new();
        let listener = std::os::unix::net::UnixListener::bind(root.socket()).unwrap();
        fs::set_permissions(root.socket(), fs::Permissions::from_mode(0o600)).unwrap();
        let worker = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            for _ in 0..20 {
                if stream.write_all(b" ").is_err() {
                    break;
                }
                thread::sleep(Duration::from_millis(20));
            }
        });
        let began = Instant::now();
        assert_eq!(
            HidClient::connect(&root.socket()).err().unwrap().kind(),
            io::ErrorKind::TimedOut
        );
        assert!(began.elapsed() < Duration::from_millis(350));
        worker.join().unwrap();
    }
    #[test]
    fn loose_permissions_and_relative_paths_are_rejected() {
        let root = Root::new();
        assert!(HidClient::connect(Path::new("relative.sock")).is_err());
        let runtime = HidRuntime::start(root.socket(), MemoryHid::default()).unwrap();
        fs::set_permissions(root.socket(), fs::Permissions::from_mode(0o666)).unwrap();
        assert_eq!(
            HidClient::connect(&root.socket()).err().unwrap().kind(),
            io::ErrorKind::PermissionDenied
        );
        runtime.shutdown().unwrap();
    }
}
