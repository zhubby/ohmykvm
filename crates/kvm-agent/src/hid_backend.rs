//! HID report sinks and a lease watchdog that can run in the device process.
//!
//! The owner must call [`HidWatchdog::tick`] from its own periodic timer, even
//! when the control process sends no requests. Writers must have bounded I/O
//! (for example, nonblocking gadget descriptors). This module does not open or
//! configure devices, spawn threads, or assume that a USB host has enumerated.

use crate::{AgentError, HidReport, MemoryHid};
use std::{
    io,
    io::Write,
    time::{Duration, Instant},
};

/// A successful write acknowledges both complete reports.
///
/// Implementations must discard failed input. Recovery may send neutral
/// reports, but must never replay the failed report or its relative motion.
pub trait HidBackend {
    fn is_ready(&self) -> bool;
    fn write(&mut self, report: HidReport) -> Result<(), AgentError>;
    fn release_all(&mut self) -> Result<(), AgentError>;
}

impl HidBackend for MemoryHid {
    fn is_ready(&self) -> bool {
        self.is_ready()
    }

    fn write(&mut self, report: HidReport) -> Result<(), AgentError> {
        MemoryHid::write(self, report)
    }

    fn release_all(&mut self) -> Result<(), AgentError> {
        MemoryHid::release_all(self)
    }
}

/// Two opened report sinks, such as nonblocking keyboard and mouse files.
///
/// Each report is one write. Short writes fail instead of writing the remaining
/// bytes as a second HID report. A failure disables input until explicit
/// recovery has written neutral reports to both interfaces.
pub struct FileHid<K: Write, M: Write> {
    keyboard: K,
    mouse: M,
    ready: bool,
    // HID gadget endpoints retain their last report. Avoid rewriting an
    // unchanged keyboard report for every relative mouse event. A missing
    // cache means the endpoint must be written before it is considered
    // synchronized. Mouse reports are never cached because equal relative
    // movement bytes still represent distinct input events.
    last_keyboard: Option<[u8; 8]>,
}

impl<K: Write, M: Write> FileHid<K, M> {
    pub fn new(keyboard: K, mouse: M) -> Result<Self, AgentError> {
        let mut backend = Self {
            keyboard,
            mouse,
            ready: false,
            last_keyboard: None,
        };
        backend.recover()?;
        Ok(backend)
    }

    pub fn is_ready(&self) -> bool {
        self.ready
    }

    /// Resume input only after both full neutral reports have succeeded.
    pub fn recover(&mut self) -> Result<(), AgentError> {
        self.ready = false;
        self.write_neutral()?;
        self.ready = true;
        Ok(())
    }

    /// Return the sinks without any buffered input to replay.
    pub fn into_inner(self) -> (K, M) {
        (self.keyboard, self.mouse)
    }

    fn write_neutral(&mut self) -> Result<(), AgentError> {
        // Always attempt both releases, even if the keyboard is unavailable.
        let keyboard = write_report(&mut self.keyboard, &[0; 8]);
        let mouse = write_report(&mut self.mouse, &[0; 4]);
        let result = keyboard.and(mouse);
        if result.is_ok() {
            self.last_keyboard = Some([0; 8]);
        } else {
            self.last_keyboard = None;
        }
        result
    }
}

impl<K: Write, M: Write> HidBackend for FileHid<K, M> {
    fn is_ready(&self) -> bool {
        self.ready
    }

    fn write(&mut self, report: HidReport) -> Result<(), AgentError> {
        if !self.ready {
            return Err(AgentError::Offline);
        }
        let result = (|| {
            // Keep replaying a non-neutral keyboard report with subsequent
            // input. If the USB host re-enumerates without an observable write
            // failure, this restores a key that is still held. Neutral reports
            // are safe to elide because a newly enumerated host starts clear.
            if report.keyboard != [0; 8] || self.last_keyboard != Some(report.keyboard) {
                write_report(&mut self.keyboard, &report.keyboard)?;
                self.last_keyboard = Some(report.keyboard);
            }
            // Mouse reports carry relative events, so an identical report is
            // still a distinct movement or wheel event and must be written.
            write_report(&mut self.mouse, &report.mouse)?;
            Ok(())
        })();
        if result.is_err() {
            self.ready = false;
            self.last_keyboard = None;
        }
        result
    }

    fn release_all(&mut self) -> Result<(), AgentError> {
        // A successful release after failure does not authorize new input.
        // Only recover() may re-enable the backend.
        let result = self.write_neutral();
        if result.is_err() {
            self.ready = false;
        }
        result
    }
}

fn write_report(writer: &mut impl Write, report: &[u8]) -> Result<(), AgentError> {
    // Linux hidg has one outstanding IN report per endpoint. Until the host
    // polls it, a second nonblocking write returns EAGAIN without consuming
    // any bytes. Bound both endpoints well inside the 100 ms IPC deadline.
    let deadline = Instant::now() + Duration::from_millis(12);
    let written = loop {
        match writer.write(report) {
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_micros(500));
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            result => break result,
        }
        if Instant::now() >= deadline {
            return Err(AgentError::Fault("hid_write_timeout".into()));
        }
    };
    match written {
        Ok(count) if count == report.len() => Ok(()),
        Ok(_) => Err(AgentError::Fault("hid_short_write".to_owned())),
        Err(_) => Err(AgentError::Fault("hid_write_failed".to_owned())),
    }
}

struct Lease {
    generation: u64,
    deadline: Instant,
    sequence: u64,
}

/// Device-local lease validation and deadline release, independent of server
/// input state. Lease generations must strictly increase for this instance.
/// Restarting an agent requires a fresh handshake and a neutral backend.
pub struct HidWatchdog<B: HidBackend> {
    backend: B,
    lease: Option<Lease>,
    last_generation: u64,
    release_pending: bool,
}

impl<B: HidBackend> HidWatchdog<B> {
    pub fn new(mut backend: B) -> Result<Self, AgentError> {
        backend.release_all()?;
        if !backend.is_ready() {
            return Err(AgentError::Offline);
        }
        Ok(Self {
            backend,
            lease: None,
            last_generation: 0,
            release_pending: false,
        })
    }

    /// Assign a fresh lease after all prior input has been released.
    pub fn grant(
        &mut self,
        generation: u64,
        deadline: Instant,
        now: Instant,
    ) -> Result<(), AgentError> {
        self.tick(now)?;
        if !self.backend.is_ready() {
            return Err(AgentError::Offline);
        }
        if generation <= self.last_generation || deadline <= now {
            return Err(AgentError::LeaseInvalid);
        }
        if self.lease.is_some() {
            return Err(AgentError::LeaseBusy);
        }
        self.release_pending = true;
        self.backend.release_all()?;
        self.release_pending = false;
        self.last_generation = generation;
        self.lease = Some(Lease {
            generation,
            deadline,
            sequence: 0,
        });
        Ok(())
    }

    /// A heartbeat must carry a fresh sequence and cannot restore an expired
    /// lease. The device deadline comes from the same monotonic clock as tick.
    pub fn renew(
        &mut self,
        generation: u64,
        sequence: u64,
        deadline: Instant,
        now: Instant,
    ) -> Result<(), AgentError> {
        self.tick(now)?;
        if deadline <= now {
            return Err(AgentError::LeaseInvalid);
        }
        let lease = self.validate(generation, sequence, now)?;
        lease.deadline = deadline;
        Ok(())
    }

    pub fn write(
        &mut self,
        generation: u64,
        sequence: u64,
        report: HidReport,
        now: Instant,
    ) -> Result<(), AgentError> {
        self.validate(generation, sequence, now)?;
        if let Err(error) = self.backend.write(report) {
            self.lease = None;
            self.release_pending = true;
            // Best effort neutralization. Keep retrying release from tick if
            // either device remains unavailable.
            if self.backend.release_all().is_ok() {
                self.release_pending = false;
            }
            return Err(error);
        }
        Ok(())
    }

    /// Revoke only the matching lease so a delayed old release is harmless.
    pub fn revoke(&mut self, generation: u64) -> Result<(), AgentError> {
        if !self
            .lease
            .as_ref()
            .is_some_and(|lease| lease.generation == generation)
        {
            return Err(AgentError::LeaseInvalid);
        }
        self.lease = None;
        self.release_pending = true;
        self.backend.release_all()?;
        self.release_pending = false;
        Ok(())
    }

    /// Run from the device timer independently of incoming requests. After a
    /// failed release, later ticks retry only neutral reports.
    pub fn tick(&mut self, now: Instant) -> Result<bool, AgentError> {
        let expired = self
            .lease
            .as_ref()
            .is_some_and(|lease| now >= lease.deadline);
        if expired {
            self.lease = None;
            self.release_pending = true;
        }
        if self.release_pending {
            self.backend.release_all()?;
            self.release_pending = false;
        }
        Ok(expired)
    }

    pub fn has_lease(&self) -> bool {
        self.lease.is_some()
    }

    /// Take ownership for device recovery. The wrapper itself never replays
    /// reports, and construction of its replacement releases both interfaces.
    pub fn into_backend(self) -> B {
        self.backend
    }

    fn validate(
        &mut self,
        generation: u64,
        sequence: u64,
        now: Instant,
    ) -> Result<&mut Lease, AgentError> {
        self.tick(now)?;
        let lease = self.lease.as_mut().ok_or(AgentError::LeaseInvalid)?;
        if lease.generation != generation {
            return Err(AgentError::LeaseInvalid);
        }
        if sequence <= lease.sequence {
            return Err(AgentError::SequenceRejected);
        }
        lease.sequence = sequence;
        Ok(lease)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{cell::RefCell, rc::Rc};

    #[derive(Clone, Default)]
    struct Sink(Rc<RefCell<SinkState>>);

    #[derive(Default)]
    struct SinkState {
        writes: Vec<Vec<u8>>,
        fail: bool,
        busy: usize,
        short: bool,
    }

    impl Write for Sink {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            let mut state = self.0.borrow_mut();
            if state.busy > 0 {
                state.busy -= 1;
                return Err(io::ErrorKind::WouldBlock.into());
            }
            if state.fail {
                return Err(io::Error::other("injected"));
            }
            let count = if state.short {
                bytes.len() - 1
            } else {
                bytes.len()
            };
            state.writes.push(bytes[..count].to_vec());
            Ok(count)
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    fn pressed() -> HidReport {
        HidReport {
            keyboard: [0, 0, 4, 0, 0, 0, 0, 0],
            mouse: [1, 7, 0, 0],
        }
    }

    #[test]
    fn file_backend_clears_both_interfaces_before_first_input() {
        let keyboard = Sink::default();
        let mouse = Sink::default();
        let mut backend = FileHid::new(keyboard.clone(), mouse.clone()).unwrap();
        assert_eq!(keyboard.0.borrow().writes, vec![vec![0; 8]]);
        assert_eq!(mouse.0.borrow().writes, vec![vec![0; 4]]);
        backend.write(pressed()).unwrap();
        assert_eq!(keyboard.0.borrow().writes[1], pressed().keyboard);
        assert_eq!(mouse.0.borrow().writes[1], pressed().mouse);
        assert!(backend.is_ready());
    }

    #[test]
    fn unchanged_neutral_keyboard_report_is_not_rewritten_for_mouse_motion() {
        let keyboard = Sink::default();
        let mouse = Sink::default();
        let mut backend = FileHid::new(keyboard.clone(), mouse.clone()).unwrap();
        backend
            .write(HidReport {
                keyboard: [0; 8],
                mouse: [1, 7, 0, 0],
            })
            .unwrap();
        backend
            .write(HidReport {
                keyboard: [0; 8],
                mouse: [1, 9, 0, 0],
            })
            .unwrap();
        assert_eq!(keyboard.0.borrow().writes, vec![vec![0; 8]]);
        assert_eq!(
            mouse.0.borrow().writes,
            vec![vec![0; 4], vec![1, 7, 0, 0], vec![1, 9, 0, 0]]
        );
    }

    #[test]
    fn held_keyboard_report_is_repeated_after_mouse_motion() {
        let keyboard = Sink::default();
        let mouse = Sink::default();
        let mut backend = FileHid::new(keyboard.clone(), mouse.clone()).unwrap();
        backend.write(pressed()).unwrap();
        backend
            .write(HidReport {
                keyboard: pressed().keyboard,
                mouse: [1, 9, 0, 0],
            })
            .unwrap();
        assert_eq!(
            keyboard.0.borrow().writes,
            vec![
                vec![0; 8],
                pressed().keyboard.to_vec(),
                pressed().keyboard.to_vec()
            ]
        );
    }

    #[test]
    fn busy_endpoint_retries_only_the_unaccepted_report() {
        let keyboard = Sink::default();
        let mouse = Sink::default();
        let mut backend = FileHid::new(keyboard.clone(), mouse.clone()).unwrap();
        keyboard.0.borrow_mut().busy = 2;
        backend.release_all().unwrap();
        mouse.0.borrow_mut().busy = 1;
        backend.write(pressed()).unwrap();
        assert_eq!(
            keyboard.0.borrow().writes,
            [vec![0; 8], vec![0; 8], pressed().keyboard.to_vec()]
        );
        assert_eq!(
            mouse.0.borrow().writes,
            [vec![0; 4], vec![0; 4], pressed().mouse.to_vec()]
        );
    }

    #[test]
    fn stalled_endpoint_times_out_without_replaying_input() {
        let keyboard = Sink::default();
        let mouse = Sink::default();
        let mut backend = FileHid::new(keyboard.clone(), mouse.clone()).unwrap();
        keyboard.0.borrow_mut().busy = usize::MAX;
        assert_eq!(
            backend.write(pressed()),
            Err(AgentError::Fault("hid_write_timeout".into()))
        );
        assert!(!backend.is_ready());
        keyboard.0.borrow_mut().busy = 0;
        backend.recover().unwrap();
        assert_eq!(keyboard.0.borrow().writes, [vec![0; 8], vec![0; 8]]);
        assert_eq!(mouse.0.borrow().writes, [vec![0; 4], vec![0; 4]]);
    }

    #[test]
    fn failed_write_requires_explicit_recovery_and_never_replays_motion() {
        let keyboard = Sink::default();
        let mouse = Sink::default();
        let mut backend = FileHid::new(keyboard.clone(), mouse.clone()).unwrap();
        mouse.0.borrow_mut().fail = true;
        assert_eq!(
            backend.write(pressed()),
            Err(AgentError::Fault("hid_write_failed".into()))
        );
        assert!(!backend.is_ready());
        mouse.0.borrow_mut().fail = false;
        backend.release_all().unwrap();
        assert_eq!(backend.write(pressed()), Err(AgentError::Offline));
        backend.recover().unwrap();
        assert!(backend.is_ready());
        assert!(mouse.0.borrow().writes.iter().all(|bytes| bytes == &[0; 4]));
        assert_eq!(keyboard.0.borrow().writes.last().unwrap(), &[0; 8]);
    }

    #[test]
    fn short_reports_fail_without_sending_a_second_fragment() {
        let keyboard = Sink::default();
        let mouse = Sink::default();
        let mut backend = FileHid::new(keyboard.clone(), mouse.clone()).unwrap();
        keyboard.0.borrow_mut().short = true;
        assert_eq!(
            backend.write(pressed()),
            Err(AgentError::Fault("hid_short_write".into()))
        );
        assert_eq!(keyboard.0.borrow().writes.len(), 2);
        assert_eq!(keyboard.0.borrow().writes[1].len(), 7);
        assert_eq!(mouse.0.borrow().writes.len(), 1);
        assert!(!backend.is_ready());
    }

    #[test]
    fn release_attempts_mouse_even_when_keyboard_fails() {
        let keyboard = Sink::default();
        let mouse = Sink::default();
        keyboard.0.borrow_mut().fail = true;
        assert!(FileHid::new(keyboard, mouse.clone()).is_err());
        assert_eq!(mouse.0.borrow().writes, vec![vec![0; 4]]);
    }

    #[test]
    fn independent_deadline_releases_input_without_more_messages() {
        let now = Instant::now();
        let mut watchdog = HidWatchdog::new(MemoryHid::default()).unwrap();
        watchdog
            .grant(1, now + Duration::from_secs(2), now)
            .unwrap();
        watchdog.write(1, 1, pressed(), now).unwrap();
        assert!(!watchdog.tick(now + Duration::from_secs(1)).unwrap());
        assert!(watchdog.tick(now + Duration::from_secs(2)).unwrap());
        assert!(!watchdog.has_lease());
        assert_eq!(
            watchdog.write(1, 2, pressed(), now),
            Err(AgentError::LeaseInvalid)
        );
        assert_eq!(
            watchdog.into_backend().reports().last().unwrap(),
            &HidReport {
                keyboard: [0; 8],
                mouse: [0; 4],
            }
        );
    }

    #[test]
    fn stale_release_replay_and_expired_heartbeat_cannot_affect_new_lease() {
        let now = Instant::now();
        let mut watchdog = HidWatchdog::new(MemoryHid::default()).unwrap();
        watchdog
            .grant(1, now + Duration::from_secs(1), now)
            .unwrap();
        watchdog
            .renew(1, 1, now + Duration::from_secs(2), now)
            .unwrap();
        assert_eq!(
            watchdog.write(1, 1, pressed(), now),
            Err(AgentError::SequenceRejected)
        );
        watchdog.tick(now + Duration::from_secs(2)).unwrap();
        assert_eq!(
            watchdog.renew(
                1,
                2,
                now + Duration::from_secs(4),
                now + Duration::from_secs(2)
            ),
            Err(AgentError::LeaseInvalid)
        );
        watchdog
            .grant(
                2,
                now + Duration::from_secs(4),
                now + Duration::from_secs(2),
            )
            .unwrap();
        assert_eq!(watchdog.revoke(1), Err(AgentError::LeaseInvalid));
        assert!(watchdog.has_lease());
        watchdog
            .write(2, 1, pressed(), now + Duration::from_secs(2))
            .unwrap();
        watchdog.revoke(2).unwrap();
        assert_eq!(
            watchdog.grant(
                1,
                now + Duration::from_secs(5),
                now + Duration::from_secs(3)
            ),
            Err(AgentError::LeaseInvalid)
        );
    }

    #[test]
    fn watchdog_retries_only_release_after_write_failure() {
        let now = Instant::now();
        let keyboard = Sink::default();
        let mouse = Sink::default();
        let backend = FileHid::new(keyboard.clone(), mouse.clone()).unwrap();
        let mut watchdog = HidWatchdog::new(backend).unwrap();
        watchdog
            .grant(1, now + Duration::from_secs(2), now)
            .unwrap();
        keyboard.0.borrow_mut().fail = true;
        assert!(watchdog.write(1, 1, pressed(), now).is_err());
        assert!(!watchdog.has_lease());
        assert!(watchdog.tick(now + Duration::from_secs(3)).is_err());
        keyboard.0.borrow_mut().fail = false;
        watchdog.tick(now + Duration::from_secs(4)).unwrap();
        assert!(
            keyboard
                .0
                .borrow()
                .writes
                .iter()
                .all(|bytes| bytes == &[0; 8])
        );
        assert!(mouse.0.borrow().writes.iter().all(|bytes| bytes == &[0; 4]));
        assert_eq!(
            watchdog.grant(
                2,
                now + Duration::from_secs(6),
                now + Duration::from_secs(4)
            ),
            Err(AgentError::Offline)
        );
        let mut backend = watchdog.into_backend();
        backend.recover().unwrap();
        let mut watchdog = HidWatchdog::new(backend).unwrap();
        watchdog
            .grant(
                1,
                now + Duration::from_secs(6),
                now + Duration::from_secs(4),
            )
            .unwrap();
        assert!(watchdog.has_lease());
    }
}
