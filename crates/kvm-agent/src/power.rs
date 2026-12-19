//! Optional synchronous GPIO pulses. Nothing is registered or opened by default.
//!
//! A pulse owns the adapter exclusively through assertion, a bounded sleep and
//! deassertion. Backend calls must return promptly. Scheduling, a driver fault,
//! process termination or power loss can prevent timely physical deassertion.
//! A board-specific external pull-up/down and an isolated switching circuit
//! must establish the inactive state when the GPIO handle is released. Those
//! electrical properties require hardware validation. Drop is best effort.
//!
//! Linux ABI definitions below follow Linux v6.12 include/uapi/linux/gpio.h and
//! docs.kernel.org/userspace-api/gpio/gpio-v2-get-line-ioctl.html. They request
//! one exclusive output line, initially inactive, with active polarity handled
//! by the kernel. No subprocess, shell, environment or GPIO sysfs API is used.

use crate::{AgentError, PowerAction, PowerAgent};
use std::{
    io,
    path::{Path, PathBuf},
    sync::{Mutex, TryLockError},
    thread,
    time::{Duration, Instant},
};

#[derive(Debug, thiserror::Error)]
pub enum PulseError {
    #[error("GPIO power control is disabled")]
    Disabled,
    #[error("invalid GPIO configuration: {0}")]
    InvalidConfiguration(&'static str),
    #[error("a power pulse is already running")]
    Busy,
    #[error("power adapter is faulted and must be explicitly recreated")]
    Faulted,
    #[error(transparent)]
    Action(#[from] AgentError),
    #[error("GPIO operation failed: {0}")]
    Io(#[from] io::Error),
}

#[derive(Clone, Debug, Default)]
pub struct GpioConfig {
    pub enabled: bool,
    /// An explicitly selected direct /dev/gpiochipN character-device path.
    pub chip: PathBuf,
    pub line_offset: u32,
    pub active_low: bool,
    /// Explicit acknowledgement of the external inactive-state circuit.
    pub external_fail_safe_acknowledged: bool,
}

impl GpioConfig {
    pub fn validate(&self) -> Result<(), PulseError> {
        if !self.enabled {
            return Err(PulseError::Disabled);
        }
        if !self.external_fail_safe_acknowledged {
            return Err(PulseError::InvalidConfiguration(
                "external inactive-state protection must be verified",
            ));
        }
        let valid_name = self
            .chip
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| {
                name.strip_prefix("gpiochip").is_some_and(|number| {
                    !number.is_empty() && number.bytes().all(|byte| byte.is_ascii_digit())
                })
            });
        if self.chip.parent() != Some(Path::new("/dev")) || !valid_name {
            return Err(PulseError::InvalidConfiguration(
                "chip must be an explicit direct /dev/gpiochipN path",
            ));
        }
        Ok(())
    }
}

/// Logical assertion. Implementations apply active polarity themselves and
/// perform bounded operations. A failed assertion must never be replayed.
pub trait PulseBackend: Send {
    fn set_active(&mut self, active: bool) -> io::Result<()>;
}

struct PulseState<B> {
    backend: B,
    policy: PowerAgent,
    faulted: bool,
}

/// An allowlisted pulse owner. Calls are synchronous and may sleep up to ten
/// seconds. Run them outside network request/watchdog execution threads.
pub struct PulseAdapter<B: PulseBackend> {
    state: Mutex<PulseState<B>>,
}

impl<B: PulseBackend> PulseAdapter<B> {
    /// Takes ownership and writes an inactive state before accepting actions.
    pub fn new(mut backend: B, actions: Vec<PowerAction>) -> Result<Self, PulseError> {
        let policy = PowerAgent::new(actions)?;
        backend.set_active(false)?;
        Ok(Self {
            state: Mutex::new(PulseState {
                backend,
                policy,
                faulted: false,
            }),
        })
    }

    /// Assertion and deassertion failures disable subsequent input. Cooldown is
    /// consumed before assertion so a failed attempt cannot be rapidly retried.
    pub fn pulse(&self, action: &str) -> Result<(), PulseError> {
        self.pulse_with_wait(action, thread::sleep)
    }

    fn pulse_with_wait(&self, action: &str, wait: impl FnOnce(Duration)) -> Result<(), PulseError> {
        let mut state = match self.state.try_lock() {
            Ok(state) => state,
            Err(TryLockError::WouldBlock) => return Err(PulseError::Busy),
            Err(TryLockError::Poisoned(_)) => return Err(PulseError::Faulted),
        };
        if state.faulted {
            return Err(PulseError::Faulted);
        }
        let duration = state.policy.trigger(action, Instant::now())?;
        state.faulted = true;
        let mut active = ActivePulse::begin(&mut state.backend)?;
        wait(duration);
        active.finish()?;
        drop(active);
        state.faulted = false;
        Ok(())
    }
}

impl<B: PulseBackend> Drop for PulseAdapter<B> {
    fn drop(&mut self) {
        let state = self
            .state
            .get_mut()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let _ = state.backend.set_active(false);
    }
}

struct ActivePulse<'a, B: PulseBackend> {
    backend: &'a mut B,
    inactive: bool,
}

impl<'a, B: PulseBackend> ActivePulse<'a, B> {
    fn begin(backend: &'a mut B) -> io::Result<Self> {
        let pulse = Self {
            backend,
            inactive: false,
        };
        // Own the cleanup guard before assertion, including panic unwinding.
        pulse.backend.set_active(true)?;
        Ok(pulse)
    }

    fn finish(&mut self) -> io::Result<()> {
        self.backend.set_active(false)?;
        self.inactive = true;
        Ok(())
    }
}

impl<B: PulseBackend> Drop for ActivePulse<'_, B> {
    fn drop(&mut self) {
        if !self.inactive {
            let _ = self.backend.set_active(false);
        }
    }
}

/// A Linux-exclusive GPIO v2 output handle. Closing releases ownership, with
/// the electrical state after release determined by the board and kernel.
pub struct LinuxGpioLine {
    #[cfg(all(
        target_os = "linux",
        any(target_arch = "aarch64", target_arch = "x86_64")
    ))]
    handle: std::os::fd::OwnedFd,
}

impl LinuxGpioLine {
    pub fn open(config: &GpioConfig) -> Result<Self, PulseError> {
        config.validate()?;
        Self::open_validated(config)
    }

    #[cfg(all(
        target_os = "linux",
        any(target_arch = "aarch64", target_arch = "x86_64")
    ))]
    fn open_validated(config: &GpioConfig) -> Result<Self, PulseError> {
        use std::os::{
            fd::{AsRawFd, FromRawFd, OwnedFd},
            unix::fs::{FileTypeExt, OpenOptionsExt},
        };
        let chip = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(&config.chip)?;
        if !chip.metadata()?.file_type().is_char_device() {
            return Err(PulseError::InvalidConfiguration(
                "chip is not a character device",
            ));
        }
        let mut info = abi::ChipInfo::default();
        // Both pointers refer to initialized exact-size Linux UAPI structures.
        if unsafe { libc::ioctl(chip.as_raw_fd(), abi::GET_CHIPINFO, &mut info) } < 0 {
            return Err(io::Error::last_os_error().into());
        }
        if config.line_offset >= info.lines {
            return Err(PulseError::InvalidConfiguration(
                "line offset is outside this chip",
            ));
        }
        let mut request = abi::LineRequest::new(config.line_offset, config.active_low);
        if unsafe { libc::ioctl(chip.as_raw_fd(), abi::GET_LINE, &mut request) } < 0 {
            return Err(io::Error::last_os_error().into());
        }
        if request.fd < 0 {
            return Err(io::Error::other("kernel returned no GPIO handle").into());
        }
        // The successful ioctl transfers a new descriptor to this owner.
        let handle = unsafe { OwnedFd::from_raw_fd(request.fd) };
        if unsafe { libc::fcntl(handle.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) } < 0 {
            return Err(io::Error::last_os_error().into());
        }
        Ok(Self { handle })
    }

    #[cfg(not(all(
        target_os = "linux",
        any(target_arch = "aarch64", target_arch = "x86_64")
    )))]
    fn open_validated(_config: &GpioConfig) -> Result<Self, PulseError> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "GPIO v2 adapter requires Linux aarch64 or x86_64",
        )
        .into())
    }
}

impl PulseBackend for LinuxGpioLine {
    fn set_active(&mut self, active: bool) -> io::Result<()> {
        #[cfg(all(
            target_os = "linux",
            any(target_arch = "aarch64", target_arch = "x86_64")
        ))]
        {
            use std::os::fd::AsRawFd;
            let mut values = abi::LineValues {
                bits: u64::from(active),
                mask: 1,
            };
            if unsafe { libc::ioctl(self.handle.as_raw_fd(), abi::SET_VALUES, &mut values) } < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        }
        #[cfg(not(all(
            target_os = "linux",
            any(target_arch = "aarch64", target_arch = "x86_64")
        )))]
        {
            let _ = active;
            Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "GPIO v2 requires Linux",
            ))
        }
    }
}

impl Drop for LinuxGpioLine {
    fn drop(&mut self) {
        let _ = self.set_active(false);
    }
}

#[cfg(any(
    test,
    all(
        target_os = "linux",
        any(target_arch = "aarch64", target_arch = "x86_64")
    )
))]
mod abi {
    pub const GET_CHIPINFO: libc::c_ulong = 0x8044_b401;
    pub const GET_LINE: libc::c_ulong = 0xc250_b407;
    pub const SET_VALUES: libc::c_ulong = 0xc010_b40f;
    const ACTIVE_LOW: u64 = 1 << 1;
    const OUTPUT: u64 = 1 << 3;
    const OUTPUT_VALUES: u32 = 2;

    #[repr(C)]
    #[derive(Default)]
    pub struct ChipInfo {
        pub name: [u8; 32],
        pub label: [u8; 32],
        pub lines: u32,
    }
    #[repr(C, align(8))]
    #[derive(Clone, Copy, Default)]
    pub struct LineValues {
        pub bits: u64,
        pub mask: u64,
    }
    #[repr(C, align(8))]
    #[derive(Clone, Copy, Default)]
    pub struct LineAttribute {
        pub id: u32,
        pub padding: u32,
        pub value: u64,
    }
    #[repr(C, align(8))]
    #[derive(Clone, Copy, Default)]
    pub struct ConfigAttribute {
        pub attribute: LineAttribute,
        pub mask: u64,
    }
    #[repr(C, align(8))]
    #[derive(Default)]
    pub struct LineConfig {
        pub flags: u64,
        pub num_attrs: u32,
        pub padding: [u32; 5],
        pub attrs: [ConfigAttribute; 10],
    }
    #[repr(C, align(8))]
    pub struct LineRequest {
        pub offsets: [u32; 64],
        pub consumer: [u8; 32],
        pub config: LineConfig,
        pub num_lines: u32,
        pub event_buffer_size: u32,
        pub padding: [u32; 5],
        pub fd: i32,
    }
    impl LineRequest {
        pub fn new(offset: u32, active_low: bool) -> Self {
            let mut request = Self {
                offsets: [0; 64],
                consumer: [0; 32],
                config: LineConfig::default(),
                num_lines: 1,
                event_buffer_size: 0,
                padding: [0; 5],
                fd: -1,
            };
            request.offsets[0] = offset;
            request.consumer[..13].copy_from_slice(b"ohmykvm-power");
            request.config.flags = OUTPUT | if active_low { ACTIVE_LOW } else { 0 };
            request.config.num_attrs = 1;
            request.config.attrs[0] = ConfigAttribute {
                attribute: LineAttribute {
                    id: OUTPUT_VALUES,
                    padding: 0,
                    value: 0,
                },
                mask: 1,
            };
            request
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Barrier};

    #[derive(Default)]
    struct SinkState {
        writes: Vec<bool>,
        fail_active: bool,
        fail_inactive: bool,
    }
    #[derive(Clone, Default)]
    struct Sink(Arc<Mutex<SinkState>>);
    impl PulseBackend for Sink {
        fn set_active(&mut self, active: bool) -> io::Result<()> {
            let mut state = self.0.lock().unwrap();
            state.writes.push(active);
            if (active && state.fail_active) || (!active && state.fail_inactive) {
                return Err(io::Error::other("injected"));
            }
            Ok(())
        }
    }
    fn actions() -> Vec<PowerAction> {
        vec![PowerAction {
            name: "short_press".into(),
            pulse: Duration::from_millis(120),
            minimum_interval: Duration::from_secs(2),
        }]
    }
    fn config() -> GpioConfig {
        GpioConfig {
            enabled: true,
            chip: "/dev/gpiochip0".into(),
            line_offset: 3,
            active_low: false,
            external_fail_safe_acknowledged: true,
        }
    }

    #[test]
    fn disabled_default_and_invalid_configuration_do_not_open_devices() {
        assert!(matches!(
            LinuxGpioLine::open(&GpioConfig::default()),
            Err(PulseError::Disabled)
        ));
        for path in [
            "gpiochip0",
            "/tmp/gpiochip0",
            "/dev/../gpiochip0",
            "/dev/gpiochip",
            "/dev/gpiochip0/child",
        ] {
            assert!(
                GpioConfig {
                    chip: path.into(),
                    ..config()
                }
                .validate()
                .is_err()
            );
        }
        assert!(
            GpioConfig {
                external_fail_safe_acknowledged: false,
                ..config()
            }
            .validate()
            .is_err()
        );
        assert!(config().validate().is_ok());
    }

    #[test]
    fn allowlist_fixed_pulse_and_global_cooldown_are_enforced() {
        let sink = Sink::default();
        let adapter = PulseAdapter::new(sink.clone(), actions()).unwrap();
        assert!(matches!(
            adapter.pulse_with_wait("unknown", |_| panic!()),
            Err(PulseError::Action(AgentError::ActionNotAllowed))
        ));
        adapter
            .pulse_with_wait("short_press", |duration| {
                assert_eq!(duration, Duration::from_millis(120))
            })
            .unwrap();
        assert_eq!(sink.0.lock().unwrap().writes, [false, true, false]);
        assert!(matches!(
            adapter.pulse_with_wait("short_press", |_| panic!()),
            Err(PulseError::Action(AgentError::RateLimited))
        ));
    }

    #[test]
    fn overlapping_calls_are_rejected_while_one_pulse_is_owned() {
        let sink = Sink::default();
        let adapter = Arc::new(PulseAdapter::new(sink, actions()).unwrap());
        let started = Arc::new(Barrier::new(2));
        let finish = Arc::new(Barrier::new(2));
        let worker = {
            let adapter = adapter.clone();
            let started = started.clone();
            let finish = finish.clone();
            thread::spawn(move || {
                adapter.pulse_with_wait("short_press", |_| {
                    started.wait();
                    finish.wait();
                })
            })
        };
        started.wait();
        assert!(matches!(
            adapter.pulse("short_press"),
            Err(PulseError::Busy)
        ));
        finish.wait();
        worker.join().unwrap().unwrap();
    }

    #[test]
    fn assertion_error_attempts_cleanup_and_never_replays_input() {
        let sink = Sink::default();
        let adapter = PulseAdapter::new(sink.clone(), actions()).unwrap();
        sink.0.lock().unwrap().fail_active = true;
        assert!(matches!(
            adapter.pulse_with_wait("short_press", |_| panic!()),
            Err(PulseError::Io(_))
        ));
        sink.0.lock().unwrap().fail_active = false;
        assert!(matches!(
            adapter.pulse("short_press"),
            Err(PulseError::Faulted)
        ));
        assert_eq!(sink.0.lock().unwrap().writes, [false, true, false]);
        drop(adapter);
        assert_eq!(sink.0.lock().unwrap().writes, [false, true, false, false]);
    }

    #[test]
    fn deassertion_error_retries_only_inactive_and_faults_the_adapter() {
        let sink = Sink::default();
        let adapter = PulseAdapter::new(sink.clone(), actions()).unwrap();
        assert!(matches!(
            adapter.pulse_with_wait("short_press", |_| {
                sink.0.lock().unwrap().fail_inactive = true;
            }),
            Err(PulseError::Io(_))
        ));
        assert_eq!(sink.0.lock().unwrap().writes, [false, true, false, false]);
        assert!(matches!(
            adapter.pulse("short_press"),
            Err(PulseError::Faulted)
        ));
        sink.0.lock().unwrap().fail_inactive = false;
        drop(adapter);
        assert_eq!(sink.0.lock().unwrap().writes.last(), Some(&false));
    }

    #[test]
    fn unwind_cleanup_attempts_inactive_and_poisoned_adapter_stays_disabled() {
        let sink = Sink::default();
        let adapter = PulseAdapter::new(sink.clone(), actions()).unwrap();
        assert!(
            std::panic::catch_unwind(
                || adapter.pulse_with_wait("short_press", |_| panic!("injected"))
            )
            .is_err()
        );
        assert_eq!(sink.0.lock().unwrap().writes, [false, true, false]);
        assert!(matches!(
            adapter.pulse("short_press"),
            Err(PulseError::Faulted)
        ));
        drop(adapter);
        assert_eq!(sink.0.lock().unwrap().writes.last(), Some(&false));
    }

    #[test]
    fn initialization_and_action_limits_are_checked() {
        let sink = Sink::default();
        sink.0.lock().unwrap().fail_inactive = true;
        assert!(PulseAdapter::new(sink, actions()).is_err());
        for pulse in [
            Duration::ZERO,
            Duration::from_secs(10) + Duration::from_nanos(1),
        ] {
            let mut actions = actions();
            actions[0].pulse = pulse;
            assert!(PulseAdapter::new(Sink::default(), actions).is_err());
        }
        let mut actions = actions();
        actions[0].pulse = Duration::from_secs(10);
        let adapter = PulseAdapter::new(Sink::default(), actions).unwrap();
        adapter
            .pulse_with_wait("short_press", |pulse| {
                assert_eq!(pulse, Duration::from_secs(10))
            })
            .unwrap();
    }

    #[test]
    fn gpio_v2_abi_sizes_offsets_alignment_and_ioctl_numbers_match_linux_uapi() {
        use std::mem::{align_of, offset_of, size_of};
        assert_eq!(size_of::<abi::ChipInfo>(), 68);
        assert_eq!(size_of::<abi::LineValues>(), 16);
        assert_eq!(size_of::<abi::LineAttribute>(), 16);
        assert_eq!(size_of::<abi::ConfigAttribute>(), 24);
        assert_eq!(size_of::<abi::LineConfig>(), 272);
        assert_eq!(size_of::<abi::LineRequest>(), 592);
        assert_eq!(align_of::<abi::LineRequest>(), 8);
        assert_eq!(offset_of!(abi::LineRequest, config), 288);
        assert_eq!(offset_of!(abi::LineRequest, num_lines), 560);
        assert_eq!(offset_of!(abi::LineRequest, fd), 588);
        assert_eq!(
            abi::GET_CHIPINFO,
            0x8000_0000 | (68 << 16) | (0xb4 << 8) | 1
        );
        assert_eq!(abi::GET_LINE, 0xc000_0000 | (592 << 16) | (0xb4 << 8) | 7);
        assert_eq!(abi::SET_VALUES, 0xc000_0000 | (16 << 16) | (0xb4 << 8) | 15);
    }

    #[test]
    fn active_polarity_and_initial_inactive_are_encoded_in_line_request() {
        let high = abi::LineRequest::new(7, false);
        let low = abi::LineRequest::new(7, true);
        assert_eq!(high.config.flags, 1 << 3);
        assert_eq!(low.config.flags, (1 << 3) | (1 << 1));
        for request in [high, low] {
            assert_eq!(request.offsets[0], 7);
            assert_eq!(request.num_lines, 1);
            assert_eq!(request.config.num_attrs, 1);
            assert_eq!(request.config.attrs[0].attribute.id, 2);
            assert_eq!(request.config.attrs[0].attribute.value, 0);
            assert_eq!(request.config.attrs[0].mask, 1);
            assert_eq!(request.fd, -1);
        }
    }

    #[cfg(not(target_os = "linux"))]
    #[test]
    fn production_open_is_unsupported_without_device_access_on_macos() {
        assert!(
            matches!(LinuxGpioLine::open(&config()), Err(PulseError::Io(error)) if error.kind() == io::ErrorKind::Unsupported)
        );
    }
}
