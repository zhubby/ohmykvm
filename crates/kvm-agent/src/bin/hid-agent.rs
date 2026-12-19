//! Independently timed local HID helper. Device paths are always explicit.

use kvm_agent::hid_runtime::{HidRuntime, open_linux_hid};
use std::{
    env, io,
    path::PathBuf,
    sync::atomic::{AtomicBool, Ordering},
    thread,
    time::Duration,
};

static STOP: AtomicBool = AtomicBool::new(false);

extern "C" fn stop_handler(_: libc::c_int) {
    STOP.store(true, Ordering::Relaxed);
}

fn required_path(name: &str) -> io::Result<PathBuf> {
    let value = env::var_os(name)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, format!("{name} is required"))
        })?;
    let path = PathBuf::from(value);
    if !path.is_absolute() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{name} must be absolute"),
        ));
    }
    Ok(path)
}

fn run() -> io::Result<()> {
    let socket = required_path("OHMYKVM_HID_SOCKET")?;
    let keyboard = required_path("OHMYKVM_HID_KEYBOARD")?;
    let mouse = required_path("OHMYKVM_HID_MOUSE")?;
    // The handler performs only an atomic store. The main thread owns shutdown.
    unsafe {
        let handler = stop_handler as *const () as libc::sighandler_t;
        if libc::signal(libc::SIGTERM, handler) == libc::SIG_ERR
            || libc::signal(libc::SIGINT, handler) == libc::SIG_ERR
        {
            return Err(io::Error::last_os_error());
        }
    }
    let backend = open_linux_hid(&keyboard, &mouse)?;
    let runtime = HidRuntime::start(socket, backend)?;
    while !STOP.load(Ordering::Relaxed) && !runtime.is_finished() {
        thread::sleep(Duration::from_millis(25));
    }
    runtime.shutdown()
}

fn main() {
    if let Err(error) = run() {
        eprintln!("hid-agent failed: {error}");
        std::process::exit(1);
    }
}
