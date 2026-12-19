//! Independently owned Linux V4L2 capture process.
use kvm_agent::{
    capture::MAX_JPEG_BYTES,
    capture_transport::CaptureRuntime,
    v4l2::{V4l2Capture, V4l2Options},
};
use kvm_protocol::VideoMode;
use std::{
    env, io,
    path::PathBuf,
    sync::atomic::{AtomicBool, Ordering},
    thread,
    time::{Duration, Instant},
};

static STOP: AtomicBool = AtomicBool::new(false);
extern "C" fn stop_handler(_: libc::c_int) {
    STOP.store(true, Ordering::Relaxed);
}
fn required_path(name: &str) -> io::Result<PathBuf> {
    let path = PathBuf::from(env::var_os(name).ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidInput, format!("{name} is required"))
    })?);
    if !path.is_absolute() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{name} must be absolute"),
        ));
    }
    Ok(path)
}
fn run() -> io::Result<()> {
    let socket = required_path("OHMYKVM_CAPTURE_SOCKET")?;
    let options = V4l2Options {
        executable: required_path("OHMYKVM_V4L2_CTL")?,
        stable_device: required_path("OHMYKVM_CAPTURE_DEVICE")?,
        mode: VideoMode {
            pixel_format: "MJPG".into(),
            width: 1280,
            height: 720,
            fps: 10,
        },
        max_frame_bytes: MAX_JPEG_BYTES,
        frame_timeout: Duration::from_secs(2),
        command_timeout: Duration::from_secs(2),
    };
    unsafe {
        let handler = stop_handler as *const () as libc::sighandler_t;
        if libc::signal(libc::SIGTERM, handler) == libc::SIG_ERR
            || libc::signal(libc::SIGINT, handler) == libc::SIG_ERR
        {
            return Err(io::Error::last_os_error());
        }
    }
    let runtime = CaptureRuntime::start(socket, move || {
        V4l2Capture::open(options.clone(), Instant::now())
    })?;
    while !STOP.load(Ordering::Relaxed) && !runtime.is_finished() {
        thread::sleep(Duration::from_millis(25));
    }
    runtime.shutdown()
}
fn main() {
    if let Err(error) = run() {
        eprintln!("capture-agent failed: {error}");
        std::process::exit(1);
    }
}
