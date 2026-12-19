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
    assert_eq!(control.input(conn, &key)["type"], "input_ack");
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
