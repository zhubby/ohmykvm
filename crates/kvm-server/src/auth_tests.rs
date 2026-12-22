use super::*;
use http_body_util::BodyExt;
use tower::ServiceExt;

const HOST: &str = "127.0.0.1:8787";
const PASSWORD: &str = "test-only-password-1234";
const KEY: &[u8] = b"persistent-auth-test-key-12345678";

fn request(
    method: &str,
    path: &str,
    body: Value,
    cookie: Option<&str>,
    csrf: Option<&str>,
) -> Request {
    let mut builder = Request::builder()
        .method(method)
        .uri(path)
        .header(header::HOST, HOST)
        .header(header::ORIGIN, format!("http://{HOST}"))
        .header(header::CONTENT_TYPE, "application/json");
    if let Some(cookie) = cookie {
        builder = builder.header(header::COOKIE, cookie);
    }
    if let Some(csrf) = csrf {
        builder = builder.header("x-csrf-token", csrf);
    }
    builder.body(Body::from(body.to_string())).unwrap()
}

fn credentials(password: &str) -> Value {
    json!({"username":"admin","password":password})
}

fn router(state: AppState) -> Router {
    build_router(state, PathBuf::from("/tmp/ohmykvm-no-console"))
}

fn cookies(response: &Response) -> (String, String) {
    let values: Vec<_> = response
        .headers()
        .get_all(header::SET_COOKIE)
        .iter()
        .map(|value| {
            value
                .to_str()
                .unwrap()
                .split(';')
                .next()
                .unwrap()
                .to_owned()
        })
        .collect();
    let csrf = values
        .iter()
        .find_map(|v| v.strip_prefix("ohmykvm_csrf="))
        .unwrap()
        .to_owned();
    (values.join("; "), csrf)
}

#[tokio::test]
async fn split_cookie_fields_preserve_http2_login_and_logout() {
    let app = router(new_state(true, KEY).unwrap());
    let response = app
        .clone()
        .oneshot(request("POST", "/api/v1/auth/login", json!({}), None, None))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    let (cookies, csrf) = cookies(&response);
    let split_request = |method, path, token| {
        let mut req = request(method, path, json!({}), Some("theme=dark"), token);
        *req.version_mut() = axum::http::Version::HTTP_2;
        for pair in cookies.split("; ") {
            req.headers_mut()
                .append(header::COOKIE, pair.parse().unwrap());
        }
        req
    };
    for path in ["/api/v1/me", "/api/v1/status", "/video/stream.mjpeg"] {
        let response = app
            .clone()
            .oneshot(split_request("GET", path, None))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK, "{path}");
    }
    for (token, expected) in [
        (None, StatusCode::FORBIDDEN),
        (Some(csrf.as_str()), StatusCode::NO_CONTENT),
    ] {
        let response = app
            .clone()
            .oneshot(split_request("POST", "/api/v1/auth/logout", token))
            .await
            .unwrap();
        assert_eq!(response.status(), expected);
    }
    let response = app
        .oneshot(split_request("GET", "/api/v1/me", None))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn initialization_password_auth_audit_restart_and_logout_are_persistent() {
    let path = std::env::temp_dir().join(format!("ohmykvm-auth-{}.sqlite3", Uuid::new_v4()));
    let state = state_with_database(false, KEY, storage::Database::open(&path).unwrap()).unwrap();
    let app = router(state.clone());
    let response = app
        .clone()
        .oneshot(request("GET", "/api/v1/auth/status", json!({}), None, None))
        .await
        .unwrap();
    let value: Value =
        serde_json::from_slice(&response.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(value, json!({"dev_mode":false,"initialized":false}));
    let response = app
        .clone()
        .oneshot(request(
            "POST",
            "/api/v1/auth/login",
            credentials(PASSWORD),
            None,
            None,
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    let response = app
        .clone()
        .oneshot(request(
            "POST",
            "/api/v1/auth/setup",
            credentials(PASSWORD),
            None,
            None,
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CREATED);
    let response = app
        .clone()
        .oneshot(request(
            "POST",
            "/api/v1/auth/setup",
            credentials(PASSWORD),
            None,
            None,
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CONFLICT);
    let response = app
        .clone()
        .oneshot(request(
            "POST",
            "/api/v1/auth/login",
            credentials("incorrect-password-123"),
            None,
            None,
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    let response = app
        .clone()
        .oneshot(request(
            "POST",
            "/api/v1/auth/login",
            credentials(PASSWORD),
            None,
            None,
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    let (cookie, csrf) = cookies(&response);
    drop(app);
    drop(state);

    let state = state_with_database(false, KEY, storage::Database::open(&path).unwrap()).unwrap();
    assert!(!state.control.lock().await.status().1);
    let app = router(state);
    let response = app
        .clone()
        .oneshot(request("GET", "/api/v1/me", json!({}), Some(&cookie), None))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let me: Value =
        serde_json::from_slice(&response.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(me["role"], "admin");
    let response = app
        .clone()
        .oneshot(request(
            "GET",
            "/api/v1/audit",
            json!({}),
            Some(&cookie),
            None,
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let raw = String::from_utf8(
        response
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .to_vec(),
    )
    .unwrap();
    assert!(raw.contains("initialize_admin"));
    assert!(raw.contains("denied"));
    assert!(!raw.contains(PASSWORD));
    assert!(!raw.contains("argon2"));
    assert!(!raw.contains(&csrf));
    let response = app
        .clone()
        .oneshot(request(
            "POST",
            "/api/v1/auth/logout",
            json!({}),
            Some(&cookie),
            Some(&csrf),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    drop(app);
    let app =
        router(state_with_database(false, KEY, storage::Database::open(&path).unwrap()).unwrap());
    let response = app
        .oneshot(request("GET", "/api/v1/me", json!({}), Some(&cookie), None))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    std::fs::remove_file(path).unwrap();
}

#[tokio::test]
async fn concurrent_initialization_creates_one_admin() {
    let app = router(new_state(false, KEY).unwrap());
    let first = app.clone().oneshot(request(
        "POST",
        "/api/v1/auth/setup",
        credentials(PASSWORD),
        None,
        None,
    ));
    let second = app.oneshot(request(
        "POST",
        "/api/v1/auth/setup",
        credentials(PASSWORD),
        None,
        None,
    ));
    let (first, second) = tokio::join!(first, second);
    let statuses = [first.unwrap().status(), second.unwrap().status()];
    assert!(statuses.contains(&StatusCode::CREATED));
    assert!(statuses.contains(&StatusCode::CONFLICT));
}

#[tokio::test]
async fn operator_cannot_read_audit_and_development_cannot_initialize_admin() {
    let app = router(new_state(true, KEY).unwrap());
    let response = app
        .clone()
        .oneshot(request(
            "POST",
            "/api/v1/auth/setup",
            credentials(PASSWORD),
            None,
            None,
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CONFLICT);
    let response = app
        .clone()
        .oneshot(request("POST", "/api/v1/auth/login", json!({}), None, None))
        .await
        .unwrap();
    let (cookie, _) = cookies(&response);
    let response = app
        .oneshot(request(
            "GET",
            "/api/v1/audit",
            json!({}),
            Some(&cookie),
            None,
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
}

#[test]
fn initialization_credentials_have_bounded_input() {
    assert!(!credentials_valid(&Credentials {
        username: "../admin".into(),
        password: PASSWORD.into()
    }));
    assert!(!credentials_valid(&Credentials {
        username: "admin".into(),
        password: "short".into()
    }));
    assert!(!credentials_valid(&Credentials {
        username: "admin".into(),
        password: "x".repeat(1025)
    }));
}

#[tokio::test]
async fn failed_logout_is_retryable_and_cannot_restore_access_after_audit_failure() {
    let path = std::env::temp_dir().join(format!("ohmykvm-logout-{}.sqlite3", Uuid::new_v4()));
    let state = state_with_database(true, KEY, storage::Database::open(&path).unwrap()).unwrap();
    let app = router(state.clone());
    let response = app
        .clone()
        .oneshot(request("POST", "/api/v1/auth/login", json!({}), None, None))
        .await
        .unwrap();
    let (cookie, csrf) = cookies(&response);
    let external = rusqlite::Connection::open(&path).unwrap();
    external.execute_batch("CREATE TRIGGER deny_audit BEFORE INSERT ON audit BEGIN SELECT RAISE(ABORT, 'test failure'); END;").unwrap();
    for _ in 0..2 {
        let response = app
            .clone()
            .oneshot(request(
                "POST",
                "/api/v1/auth/logout",
                json!({}),
                Some(&cookie),
                Some(&csrf),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let response = app
            .clone()
            .oneshot(request("GET", "/api/v1/me", json!({}), Some(&cookie), None))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }
    // The critical revocation was committed even though audit failed.
    let recovered =
        router(state_with_database(true, KEY, storage::Database::open(&path).unwrap()).unwrap());
    let response = recovered
        .oneshot(request("GET", "/api/v1/me", json!({}), Some(&cookie), None))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    external.execute_batch("DROP TRIGGER deny_audit;").unwrap();
    let response = app
        .clone()
        .oneshot(request(
            "POST",
            "/api/v1/auth/logout",
            json!({}),
            Some(&cookie),
            Some(&csrf),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    drop(app);
    drop(state);
    drop(external);
    std::fs::remove_file(path).unwrap();
}

#[tokio::test(flavor = "current_thread")]
async fn read_only_storage_keeps_watchdog_independent_and_recovers_after_fault() {
    let state = new_state(true, KEY).unwrap();
    let app = router(state.clone());
    let response = app
        .clone()
        .oneshot(request("POST", "/api/v1/auth/login", json!({}), None, None))
        .await
        .unwrap();
    let (cookie, _) = cookies(&response);
    let mut control = state.control.lock().await;
    let session = control.login(None);
    let (connection, mut expired) = control.connect(session).unwrap();
    let lease = control.acquire(session, connection).unwrap();
    let reply = control.input(connection, &json!({"version":1,"type":"key_down","seq":1,"request_id":"readonly-test","sent_at":0,"lease_id":lease,"payload":{"usage":4}}).to_string());
    assert_eq!(reply["type"], "input_ack");
    drop(control);
    state.auth.lock().await.database.set_query_only(true);
    let watchdog = tokio::spawn(watch_deadlines(state.control.clone()));
    let response = app
        .clone()
        .oneshot(request("POST", "/api/v1/auth/login", json!({}), None, None))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let response = app
        .clone()
        .oneshot(request(
            "GET",
            "/api/v1/status",
            json!({}),
            Some(&cookie),
            None,
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    timeout(Duration::from_secs(3), expired.changed())
        .await
        .expect("read-only storage delayed release")
        .unwrap();
    let (hid, active) = state.control.lock().await.status();
    assert!(!active);
    assert_eq!(hid["keys_down"], 0);
    state.auth.lock().await.database.set_query_only(false);
    let response = app
        .oneshot(request("POST", "/api/v1/auth/login", json!({}), None, None))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    watchdog.abort();
}

#[tokio::test(flavor = "current_thread")]
async fn sqlite_lock_wait_does_not_delay_the_control_watchdog() {
    let path = std::env::temp_dir().join(format!("ohmykvm-lock-{}.sqlite3", Uuid::new_v4()));
    let state = state_with_database(true, KEY, storage::Database::open(&path).unwrap()).unwrap();
    let mut control = state.control.lock().await;
    let session = control.login(None);
    let (connection, mut expired) = control.connect(session).unwrap();
    control.acquire(session, connection).unwrap();
    drop(control);
    let watchdog = tokio::spawn(watch_deadlines(state.control.clone()));
    let external = rusqlite::Connection::open(&path).unwrap();
    external.execute_batch("BEGIN EXCLUSIVE;").unwrap();
    let app = router(state.clone());
    let pending =
        tokio::spawn(app.oneshot(request("POST", "/api/v1/auth/login", json!({}), None, None)));
    let before = Instant::now();
    let released = timeout(Duration::from_secs(3), expired.changed()).await;
    external.execute_batch("ROLLBACK;").unwrap();
    assert!(
        released.is_ok(),
        "database lock delayed release beyond three seconds"
    );
    assert!(before.elapsed() < Duration::from_secs(3));
    assert!(!state.control.lock().await.status().1);
    assert_eq!(
        pending.await.unwrap().unwrap().status(),
        StatusCode::NO_CONTENT
    );
    watchdog.abort();
    drop(state);
    drop(external);
    std::fs::remove_file(path).unwrap();
}

#[tokio::test]
async fn tls_origin_is_fixed_and_cookies_are_secure() {
    let mut state = new_state(false, KEY).unwrap();
    state
        .auth
        .lock()
        .await
        .database
        .initialize_admin("admin", &Passwords::hash(PASSWORD).unwrap(), now_seconds())
        .unwrap();
    state.public_origin = Some("https://kvm.example.test:8787".into());
    let app = router(state);
    let mut login = request(
        "POST",
        "/api/v1/auth/login",
        credentials(PASSWORD),
        None,
        None,
    );
    login
        .headers_mut()
        .insert(header::HOST, "kvm.example.test:8787".parse().unwrap());
    login
        .headers_mut()
        .insert(header::ORIGIN, "https://evil.example.test".parse().unwrap());
    assert_eq!(
        app.clone().oneshot(login).await.unwrap().status(),
        StatusCode::FORBIDDEN
    );
    let mut login = request(
        "POST",
        "/api/v1/auth/login",
        credentials(PASSWORD),
        None,
        None,
    );
    login
        .headers_mut()
        .insert(header::HOST, "kvm.example.test:8787".parse().unwrap());
    login.headers_mut().insert(
        header::ORIGIN,
        "https://kvm.example.test:8787".parse().unwrap(),
    );
    let response = app.clone().oneshot(login).await.unwrap();
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    assert_eq!(
        response
            .headers()
            .get_all(header::SET_COOKIE)
            .iter()
            .count(),
        2
    );
    for cookie in response.headers().get_all(header::SET_COOKIE) {
        assert!(cookie.to_str().unwrap().contains("; Secure"));
    }
    let response = app
        .oneshot(request("GET", "/healthz", json!({}), None, None))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn video_connections_are_bounded_and_dropping_a_response_returns_its_slot() {
    let state = new_state(true, KEY).unwrap();
    let app = router(state.clone());
    let response = app
        .clone()
        .oneshot(request("POST", "/api/v1/auth/login", json!({}), None, None))
        .await
        .unwrap();
    let (cookie, _) = cookies(&response);
    let mut streams = Vec::new();
    for _ in 0..8 {
        let response = app
            .clone()
            .oneshot(request(
                "GET",
                "/video/stream.mjpeg",
                json!({}),
                Some(&cookie),
                None,
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        streams.push(response);
    }
    assert_eq!(state.video_slots.available_permits(), 0);
    let response = app
        .clone()
        .oneshot(request(
            "GET",
            "/video/stream.mjpeg",
            json!({}),
            Some(&cookie),
            None,
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
    streams.pop();
    assert_eq!(state.video_slots.available_permits(), 1);
    assert_eq!(
        app.oneshot(request(
            "GET",
            "/video/stream.mjpeg",
            json!({}),
            Some(&cookie),
            None
        ))
        .await
        .unwrap()
        .status(),
        StatusCode::OK
    );
}

#[tokio::test]
async fn admin_configuration_users_revocation_and_restart_are_enforced() {
    let path = std::env::temp_dir().join(format!("ohmykvm-admin-{}.sqlite3", Uuid::new_v4()));
    let state = state_with_database(false, KEY, storage::Database::open(&path).unwrap()).unwrap();
    let app = router(state.clone());
    let response = app
        .clone()
        .oneshot(request(
            "POST",
            "/api/v1/auth/setup",
            credentials(PASSWORD),
            None,
            None,
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CREATED);
    let response = app
        .clone()
        .oneshot(request(
            "POST",
            "/api/v1/auth/login",
            credentials(PASSWORD),
            None,
            None,
        ))
        .await
        .unwrap();
    let (admin_cookie, admin_csrf) = cookies(&response);
    let response = app
        .clone()
        .oneshot(request(
            "GET",
            "/api/v1/configuration",
            json!({}),
            Some(&admin_cookie),
            None,
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let configuration: Value =
        serde_json::from_slice(&response.into_body().collect().await.unwrap().to_bytes()).unwrap();
    let mut candidate = configuration["configuration"].clone();
    candidate["session_lifetime_seconds"] = json!(600);
    candidate["max_video_viewers"] = json!(2);
    let response = app
        .clone()
        .oneshot(request(
            "PUT",
            "/api/v1/configuration",
            candidate.clone(),
            Some(&admin_cookie),
            Some(&admin_csrf),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let saved: Value =
        serde_json::from_slice(&response.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(saved["configuration"]["revision"], 2);
    assert_eq!(saved["restart_required"], true);
    assert_eq!(state.video_slots.available_permits(), 8);
    let response = app
        .clone()
        .oneshot(request(
            "PUT",
            "/api/v1/configuration",
            candidate,
            Some(&admin_cookie),
            Some(&admin_csrf),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CONFLICT);
    let response = app
        .clone()
        .oneshot(request(
            "POST",
            "/api/v1/users",
            json!({"username":"viewer","password":PASSWORD,"role":"viewer"}),
            Some(&admin_cookie),
            Some(&admin_csrf),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CREATED);
    let viewer: Value =
        serde_json::from_slice(&response.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert!(viewer.get("password_hash").is_none());
    let viewer_path = format!("/api/v1/users/{}", viewer["id"].as_str().unwrap());
    let response = app
        .clone()
        .oneshot(request(
            "POST",
            "/api/v1/auth/login",
            json!({"username":"viewer","password":PASSWORD}),
            None,
            None,
        ))
        .await
        .unwrap();
    let (viewer_cookie, viewer_csrf) = cookies(&response);
    let response = app
        .clone()
        .oneshot(request(
            "GET",
            "/api/v1/users",
            json!({}),
            Some(&viewer_cookie),
            None,
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let response = app
        .clone()
        .oneshot(request(
            "PUT",
            "/api/v1/configuration",
            saved["configuration"].clone(),
            Some(&viewer_cookie),
            Some(&viewer_csrf),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let response = app
        .clone()
        .oneshot(request(
            "GET",
            "/video/stream.mjpeg",
            json!({}),
            Some(&viewer_cookie),
            None,
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let video = response.into_body();
    let response = app
        .clone()
        .oneshot(request(
            "PUT",
            &viewer_path,
            json!({"role":"operator"}),
            Some(&admin_cookie),
            Some(&admin_csrf),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert!(
        tokio::time::timeout(Duration::from_secs(1), video.collect())
            .await
            .unwrap()
            .unwrap()
            .to_bytes()
            .is_empty()
    );
    let response = app
        .clone()
        .oneshot(request(
            "GET",
            "/api/v1/me",
            json!({}),
            Some(&viewer_cookie),
            None,
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    let response = app
        .clone()
        .oneshot(request(
            "DELETE",
            &viewer_path,
            json!({}),
            Some(&admin_cookie),
            Some(&admin_csrf),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    let response = app
        .clone()
        .oneshot(request(
            "GET",
            "/api/v1/users",
            json!({}),
            Some(&admin_cookie),
            None,
        ))
        .await
        .unwrap();
    let users: Value =
        serde_json::from_slice(&response.into_body().collect().await.unwrap().to_bytes()).unwrap();
    let admin_path = format!(
        "/api/v1/users/{}",
        users["users"][0]["id"].as_str().unwrap()
    );
    let response = app
        .clone()
        .oneshot(request(
            "DELETE",
            &admin_path,
            json!({}),
            Some(&admin_cookie),
            Some(&admin_csrf),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CONFLICT);
    let restarted =
        state_with_database(false, KEY, storage::Database::open(&path).unwrap()).unwrap();
    assert_eq!(restarted.configuration.revision, 2);
    assert_eq!(restarted.video_slots.available_permits(), 2);
    assert_eq!(restarted.configuration.session_lifetime_seconds, 600);
    let response = router(restarted)
        .oneshot(request(
            "GET",
            "/api/v1/me",
            json!({}),
            Some(&viewer_cookie),
            None,
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    drop(app);
    drop(state);
    std::fs::remove_file(path).unwrap();
}

#[tokio::test]
async fn hardware_viewer_can_pull_latest_jpeg_without_buffering_a_stream() {
    let mut state = new_state(true, KEY).unwrap();
    state.hardware_capture = Some(Arc::new(std::sync::Mutex::new(hardware::CaptureState {
        capability: kvm_protocol::Capability::unavailable(
            kvm_protocol::DeviceState::Unknown,
            "fixture",
        ),
        mode: state.configuration.video_mode.clone(),
        metrics: Default::default(),
        last_failure: None,
    })));
    let initial = state.video.borrow().clone();
    state.video = watch::channel(initial.clone()).0;
    state.video_slots = Arc::new(Semaphore::new(1));
    let app = router(state.clone());
    let response = app
        .clone()
        .oneshot(request("POST", "/api/v1/auth/login", json!({}), None, None))
        .await
        .unwrap();
    let (cookie, csrf) = cookies(&response);
    let pull = |cookie: Option<&str>| {
        let mut req = request("GET", "/video/stream.mjpeg", json!({}), cookie, None);
        req.headers_mut().insert(
            header::ACCEPT,
            HeaderValue::from_static("image/jpeg, multipart/x-mixed-replace"),
        );
        app.clone().oneshot(req)
    };
    assert_eq!(pull(None).await.unwrap().status(), StatusCode::UNAUTHORIZED);
    let legacy = app
        .clone()
        .oneshot(request(
            "GET",
            "/video/stream.mjpeg",
            json!({}),
            Some(&cookie),
            None,
        ))
        .await
        .unwrap();
    assert!(
        legacy.headers()[header::CONTENT_TYPE]
            .to_str()
            .unwrap()
            .starts_with("multipart/")
    );
    assert_eq!(
        pull(Some(&cookie)).await.unwrap().status(),
        StatusCode::TOO_MANY_REQUESTS
    );
    drop(legacy);
    for seq in [7, 25] {
        state.video.send_replace(video::Frame {
            seq,
            jpeg: initial.jpeg.clone(),
        });
        let response = pull(Some(&cookie)).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()[header::CONTENT_TYPE], "image/jpeg");
        assert_eq!(
            response.headers()[header::CONTENT_LENGTH],
            initial.jpeg.len().to_string()
        );
        assert_eq!(response.headers()["x-frame-seq"], seq.to_string());
        assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
        assert_eq!(state.video_slots.available_permits(), 0);
        assert_eq!(
            response.into_body().collect().await.unwrap().to_bytes(),
            initial.jpeg
        );
        assert_eq!(state.video_slots.available_permits(), 1);
    }
    state.video.send_replace(video::Frame {
        seq: 25,
        jpeg: Bytes::new(),
    });
    assert_eq!(
        pull(Some(&cookie)).await.unwrap().status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    state.video.send_replace(initial);
    let pending = pull(Some(&cookie)).await.unwrap();
    let logout = app
        .clone()
        .oneshot(request(
            "POST",
            "/api/v1/auth/logout",
            json!({}),
            Some(&cookie),
            Some(&csrf),
        ))
        .await
        .unwrap();
    assert_eq!(logout.status(), StatusCode::NO_CONTENT);
    assert!(pending.into_body().collect().await.is_err());
    assert_eq!(
        pull(Some(&cookie)).await.unwrap().status(),
        StatusCode::UNAUTHORIZED
    );
}
