use super::*;
use tokio::time::advance;

fn message(id: Uuid, seq: u64, kind: &str, payload: Value) -> String {
    json!({"version":1,"type":kind,"lease_id":id,"seq":seq,"request_id":"test",
           "sent_at":0,"payload":payload})
    .to_string()
}

fn hold(control: &mut Control, conn: Uuid, lease: Uuid) {
    let key = message(lease, 1, "key_down", json!({"usage":4}));
    let button = message(lease, 2, "mouse_button", json!({"button":0, "down":true}));
    let key_ack = control.input(conn, &key);
    assert_eq!(key_ack["type"], "input_ack");
    assert!(key_ack["processing_us"].is_u64());
    assert_eq!(control.input(conn, &button)["type"], "input_ack");
    assert_eq!(control.status().0["keys_down"], 1);
    assert_eq!(control.status().0["buttons_down"], 1);
}

fn assert_released(control: &Control) {
    let (hid, active) = control.status();
    assert!(!active);
    assert_eq!(hid["keys_down"], 0);
    assert_eq!(hid["buttons_down"], 0);
}

#[tokio::test(start_paused = true)]
async fn motion_bursts_cannot_starve_keys_buttons_releases_or_heartbeat() {
    let mut c = Control::default();
    let session = c.login(None);
    let (owner, _) = c.connect(session).unwrap();
    let lease = c.acquire(session, owner).unwrap();
    let motion = |seq| message(lease, seq, "mouse_move", json!({"dx":1,"dy":0}));
    for seq in 1..=48 {
        assert_eq!(c.input(owner, &motion(seq))["type"], "input_ack");
    }
    let limited = c.input(owner, &motion(49));
    assert_eq!(
        limited,
        json!({
            "type":"input_error", "error":"rate_limited", "input_type":"mouse_move",
            "seq":49, "request_id":"test", "lease_id":lease
        })
    );
    assert_eq!(c.status().0["reports"], 48);
    assert_eq!(c.input(owner, &motion(49))["error"], "sequence_rejected");
    for (seq, kind, payload) in [
        (50, "key_down", json!({"usage":4})),
        (51, "mouse_button", json!({"button":0,"down":true})),
        (52, "mouse_wheel", json!({"delta":1})),
        (53, "key_up", json!({"usage":4})),
        (54, "mouse_button", json!({"button":0,"down":false})),
        (55, "release_all", json!({})),
    ] {
        assert_eq!(
            c.input(owner, &message(lease, seq, kind, payload))["type"],
            "input_ack"
        );
    }
    assert_eq!(
        c.input(owner, &message(lease, 56, "ping", json!({})))["type"],
        "pong"
    );
    advance(Duration::from_millis(8)).await;
    assert_eq!(c.input(owner, &motion(57))["type"], "input_ack");
    assert_eq!(c.input(owner, &motion(58))["error"], "rate_limited");
}

#[tokio::test(start_paused = true)]
async fn overloaded_releases_clear_held_inputs_and_revoke_only_the_sender() {
    let mut c = Control::default();
    let session = c.login(None);
    let (owner, _) = c.connect(session).unwrap();
    let (other, _) = c.connect(session).unwrap();
    let lease = c.acquire(session, owner).unwrap();
    hold(&mut c, owner, lease);
    let lift = |seq| message(lease, seq, "key_up", json!({"usage":5}));
    for seq in 3..=62 {
        assert_eq!(c.input(owner, &lift(seq))["type"], "input_ack");
    }
    assert_eq!(c.input(other, &lift(63))["error"], "lease_invalid");
    assert_eq!(c.status().0["keys_down"], 1);
    let error = c.input(owner, &lift(63));
    assert_eq!(error["error"], "rate_limited");
    assert_eq!(error["lease_revoked"], true);
    assert_released(&c);
    let next = c.acquire(session, other).unwrap();
    hold(&mut c, other, next);
    assert_eq!(c.input(owner, &lift(64))["error"], "lease_invalid");
    assert_eq!(c.status().0["buttons_down"], 1);
}

#[tokio::test(start_paused = true)]
async fn only_the_connected_owner_can_control_or_release() {
    let mut c = Control::default();
    let a = c.login(None);
    let b = c.login(None);
    let (first, _) = c.connect(a).unwrap();
    let (second, _) = c.connect(b).unwrap();
    assert_eq!(c.acquire(b, first), Err("connection_not_found"));
    let lease = c.acquire(a, first).unwrap();
    assert_eq!(c.acquire(b, second), Err("control_busy"));
    hold(&mut c, first, lease);
    let release = message(lease, 3, "release_all", json!({}));
    assert_eq!(c.input(second, &release)["error"], "lease_invalid");
    assert!(!c.relinquish(b, lease));
    assert_eq!(c.status().0["keys_down"], 1);
    c.disconnect(first);
    assert_released(&c);
    assert_eq!(c.acquire(a, first), Err("connection_not_found"));
    assert!(c.acquire(b, second).is_ok());
}

#[tokio::test(start_paused = true)]
async fn valid_heartbeat_extends_deadline_but_replays_and_input_do_not() {
    let mut c = Control::default();
    let session = c.login(None);
    let (owner, expired) = c.connect(session).unwrap();
    let lease = c.acquire(session, owner).unwrap();
    hold(&mut c, owner, lease);
    advance(Duration::from_secs(2)).await;
    let ping = message(lease, 3, "ping", json!({}));
    assert_eq!(c.input(owner, &ping)["type"], "pong");
    advance(Duration::from_secs(2)).await;
    assert_eq!(c.input(owner, &ping)["error"], "sequence_rejected");
    let motion = message(lease, 4, "mouse_move", json!({"dx":1,"dy":0}));
    assert_eq!(c.input(owner, &motion)["type"], "input_ack");
    advance(Duration::from_millis(500)).await;
    c.expire();
    assert_eq!(*expired.borrow(), Some(lease));
    assert_released(&c);
    assert!(c.acquire(session, owner).is_ok());
}

#[tokio::test(start_paused = true)]
async fn late_input_release_and_disconnect_cannot_affect_the_next_lease() {
    let mut c = Control::default();
    let session = c.login(None);
    let (first, _) = c.connect(session).unwrap();
    let (second, _) = c.connect(session).unwrap();
    let old = c.acquire(session, first).unwrap();
    hold(&mut c, first, old);
    advance(LEASE_TTL).await;
    let new = c.acquire(session, second).unwrap();
    assert_eq!(
        c.status().0,
        json!({"keys_down":0,"buttons_down":0,"reports":4})
    );
    hold(&mut c, second, new);
    let before = c.status();
    let late = message(old, 3, "release_all", json!({}));
    assert_eq!(c.input(first, &late)["error"], "lease_invalid");
    assert!(!c.relinquish(session, old));
    c.disconnect(first);
    assert_eq!(c.status(), before);
    assert!(c.relinquish(session, new));
    assert_released(&c);
}

#[tokio::test(start_paused = true)]
async fn logout_and_session_expiration_close_streams_and_clear_reports() {
    for logout in [true, false] {
        let mut c = Control::default();
        let session = c.login(None);
        let video = c.session(session).unwrap();
        let (owner, socket) = c.connect(session).unwrap();
        if !logout {
            advance(SESSION_TTL - Duration::from_secs(1)).await;
        }
        let lease = c.acquire(session, owner).unwrap();
        hold(&mut c, owner, lease);
        if logout {
            c.logout(session);
        } else {
            advance(Duration::from_secs(1)).await;
            c.expire();
        }
        assert!(socket.has_changed().is_err());
        assert!(video.has_changed().is_err());
        assert!(c.connect(session).is_none());
        assert_released(&c);
    }
}

#[tokio::test(start_paused = true)]
async fn watchdog_releases_silent_owner_and_keeps_idle_viewer() {
    let mut c = Control::default();
    let session = c.login(None);
    let (owner, mut expired) = c.connect(session).unwrap();
    let (viewer, _) = c.connect(session).unwrap();
    let lease = c.acquire(session, owner).unwrap();
    hold(&mut c, owner, lease);
    let state = std::sync::Arc::new(tokio::sync::Mutex::new(c));
    let timer = tokio::spawn(crate::watch_deadlines(state.clone()));
    tokio::time::timeout(Duration::from_secs(3), expired.changed())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(*expired.borrow(), Some(lease));
    let mut c = state.lock().await;
    assert_released(&c);
    assert!(c.acquire(session, viewer).is_ok());
    timer.abort();
}

#[test]
fn hardware_without_hid_stays_read_only() {
    let mut control = Control::hardware(None);
    let session = control.login(None);
    let (connection, _) = control.connect(session).unwrap();
    assert_eq!(control.acquire(session, connection), Err("hid_unavailable"));
    assert_released(&control);
}

#[cfg(unix)]
mod hardware {
    use super::*;
    use kvm_agent::{AgentError, HidBackend, HidReport, hid_runtime::HidRuntime};
    use std::{
        fs,
        os::unix::fs::PermissionsExt,
        sync::{
            Arc, Mutex,
            atomic::{AtomicBool, Ordering},
        },
    };
    struct Sink {
        reports: Arc<Mutex<Vec<HidReport>>>,
        fail: Arc<AtomicBool>,
    }
    impl HidBackend for Sink {
        fn is_ready(&self) -> bool {
            true
        }
        fn write(&mut self, report: HidReport) -> Result<(), AgentError> {
            if self.fail.load(Ordering::Relaxed) {
                return Err(AgentError::Offline);
            }
            self.reports.lock().unwrap().push(report);
            Ok(())
        }
        fn release_all(&mut self) -> Result<(), AgentError> {
            self.reports.lock().unwrap().push(HidReport {
                keyboard: [0; 8],
                mouse: [0; 4],
            });
            Ok(())
        }
    }
    #[test]
    fn real_hid_transport_acknowledges_reports_and_failure_revokes_lease() {
        let root = std::path::Path::new("/tmp").join(format!("kc-{}", Uuid::new_v4()));
        fs::create_dir(&root).unwrap();
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
        let reports = Arc::new(Mutex::new(Vec::new()));
        let fail = Arc::new(AtomicBool::new(false));
        let socket = root.join("hid.sock");
        let runtime = HidRuntime::start(
            &socket,
            Sink {
                reports: reports.clone(),
                fail: fail.clone(),
            },
        )
        .unwrap();
        let mut control = Control::hardware(Some(socket));
        let session = control.login(None);
        let (owner, _) = control.connect(session).unwrap();
        let lease = control.acquire(session, owner).unwrap();
        assert_eq!(control.device_diagnostics()["connected"], true);
        assert!(control.device_diagnostics()["last_exchange_ms"].is_number());
        for (seq, kind, payload) in [
            (1, "mouse_move", json!({"dx":9,"dy":-7})),
            (2, "key_down", json!({"usage":4})),
            (3, "ping", json!({})),
        ] {
            assert_ne!(
                control.input(owner, &message(lease, seq, kind, payload))["type"],
                "input_error"
            );
        }
        {
            let log = reports.lock().unwrap();
            assert!(log.iter().any(|r| r.mouse == [0, 9, 249, 0]));
            let last = log.last().unwrap();
            assert_eq!(last.keyboard, [0, 0, 4, 0, 0, 0, 0, 0]);
            assert_eq!(last.mouse, [0; 4]);
        }
        fail.store(true, Ordering::Relaxed);
        let rejected = control.input(owner, &message(lease, 4, "key_down", json!({"usage":5})));
        assert_eq!(rejected["type"], "input_error");
        assert_eq!(rejected["error"], "hid_unavailable");
        assert_eq!(
            control.device_diagnostics()["last_failure"]["reason"],
            "hid_unavailable"
        );
        assert_released(&control);
        // The failed event is never replayed after a new handshake.
        fail.store(false, Ordering::Relaxed);
        std::thread::sleep(Duration::from_millis(30));
        let newer = control.acquire(session, owner).unwrap();
        assert_ne!(newer, lease);
        assert!(control.device_diagnostics()["last_failure"]["age_ms"].is_number());
        assert_eq!(
            control.input(owner, &message(lease, 100, "release_all", json!({})))["error"],
            "lease_invalid"
        );
        assert_eq!(
            control.input(owner, &message(newer, 1, "key_down", json!({"usage":6})))["type"],
            "input_ack"
        );
        control.disconnect(owner);
        assert_released(&control);
        let log = reports.lock().unwrap();
        assert!(log.iter().all(|r| !r.keyboard[2..].contains(&5)));
        assert_eq!(log.last().unwrap().keyboard, [0; 8]);
        drop(log);
        drop(control);
        runtime.shutdown().unwrap();
        fs::remove_dir_all(root).unwrap();
    }
}

#[tokio::test(start_paused = true)]
async fn heartbeats_do_not_extend_input_idle_or_absolute_control_limit() {
    let mut c = Control::default();
    let session = c.login(None);
    let (owner, _) = c.connect(session).unwrap();
    let lease = c.acquire(session, owner).unwrap();
    for seq in 1..300 {
        advance(Duration::from_secs(1)).await;
        assert_eq!(
            c.input(owner, &message(lease, seq, "ping", json!({})))["type"],
            "pong"
        );
    }
    advance(Duration::from_secs(1)).await;
    c.expire();
    assert_released(&c);
    let lease = c.acquire(session, owner).unwrap();
    for seconds in 1..3600u64 {
        advance(Duration::from_secs(1)).await;
        assert_eq!(
            c.input(owner, &message(lease, seconds * 2, "ping", json!({})))["type"],
            "pong"
        );
        assert_eq!(
            c.input(
                owner,
                &message(lease, seconds * 2 + 1, "release_all", json!({}))
            )["type"],
            "input_ack"
        );
    }
    advance(Duration::from_secs(1)).await;
    c.expire();
    assert_released(&c);
}

#[cfg(unix)]
#[test]
fn agent_termination_is_observed_and_never_confirms_later_input() {
    use std::{fs, os::unix::fs::PermissionsExt};
    let root = std::path::Path::new("/tmp").join(format!("kd-{}", Uuid::new_v4()));
    fs::create_dir(&root).unwrap();
    fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
    let socket = root.join("h.sock");
    let runtime =
        kvm_agent::hid_runtime::HidRuntime::start(&socket, kvm_agent::MemoryHid::default())
            .unwrap();
    let mut control = Control::hardware(Some(socket));
    let session = control.login(None);
    let (owner, expired) = control.connect(session).unwrap();
    let lease = control.acquire(session, owner).unwrap();
    runtime.shutdown().unwrap();
    control.expire();
    assert_released(&control);
    assert_eq!(*expired.borrow(), Some(lease));
    assert_eq!(
        control.input(owner, &message(lease, 1, "key_down", json!({"usage":4})))["error"],
        "no_lease"
    );
    fs::remove_dir_all(root).unwrap();
}
