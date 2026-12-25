#[cfg(test)]
use axum::body::Body;
#[cfg(test)]
use axum::body::Bytes;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Request, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Extension, Json, Router};
use control::{Control, LEASE_TTL};
use kvm_agent::FakeDeviceAgent;
use kvm_protocol::{PROTOCOL_VERSION, VideoMode};
use kvm_security::{
    AuditEvent, Permission, RateLimiter, Role, SESSION_COOKIE_NAME, SessionSigner, SessionStore,
    validate_csrf,
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{Mutex, Semaphore, watch};
use tokio::time::{interval, timeout};
use tower_http::services::ServeDir;
use uuid::Uuid;

mod configuration;
mod control;
mod diagnostics;
mod hardware;
mod hid;
mod storage;
mod streaming;
mod tls;
mod transport;
mod video;

#[derive(Clone)]
struct AppState {
    video: Arc<watch::Sender<video::Frame>>,
    control: Arc<Mutex<Control>>,
    auth: Arc<Mutex<AuthState>>,
    device: Arc<Mutex<FakeDeviceAgent>>,
    hardware_capture: Option<Arc<std::sync::Mutex<hardware::CaptureState>>>,
    discovery: Option<Arc<std::sync::Mutex<Option<kvm_agent::device::DeviceSnapshot>>>>,
    video_slots: Arc<Semaphore>,
    socket_slots: Arc<Semaphore>,
    public_origin: Option<String>,
    configuration: Arc<configuration::ServerConfiguration>,
    diagnostics: Arc<diagnostics::Diagnostics>,
}

struct AuthState {
    signer: SessionSigner,
    sessions: SessionStore,
    database: storage::Database,
}

#[derive(Clone)]
struct Session {
    id: Uuid,
    ended: watch::Receiver<()>,
    role: Role,
}

// Rate-limit buckets require elapsed time that never moves backwards. Keep a
// process-level origin so every request shares one monotonic clock.
static MONOTONIC_START: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();

#[derive(Deserialize)]
struct LeaseRequest {
    connection_id: Uuid,
}

#[derive(Deserialize)]
struct LeaseRelease {
    lease_id: Uuid,
}

#[tokio::main]
async fn main() {
    MONOTONIC_START.get_or_init(Instant::now);
    if run().await.is_err() {
        diagnostics::log_event(diagnostics::Event::Failed);
        std::process::exit(1);
    }
}

async fn run() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let address: SocketAddr = std::env::var("OHMYKVM_LISTEN")
        .unwrap_or_else(|_| "127.0.0.1:8787".to_owned())
        .parse()?;
    let dev_mode = std::env::var("OHMYKVM_DEV_MODE").as_deref() == Ok("1");
    let tls_settings = tls::TlsSettings::from_env()?;
    if !address.ip().is_loopback() && tls_settings.is_none() {
        return Err("non-loopback listeners require TLS".into());
    }
    if dev_mode && tls_settings.is_some() {
        return Err("development sessions only support loopback HTTP".into());
    }
    let session_key =
        std::env::var("OHMYKVM_SESSION_KEY").map_err(|_| "OHMYKVM_SESSION_KEY is required")?;
    let database = if dev_mode {
        storage::Database::memory()?
    } else {
        let path = std::env::var_os("OHMYKVM_DATABASE")
            .ok_or("OHMYKVM_DATABASE is required outside development mode")?;
        storage::Database::open(PathBuf::from(path))?
    };
    let mut state = state_with_database(dev_mode, session_key.as_bytes(), database)?;
    state.public_origin = tls_settings
        .as_ref()
        .map(|settings| settings.origin.clone());
    configure_devices(&mut state)?;
    let listener = tokio::net::TcpListener::bind(address).await?;
    let dist = std::env::var_os("OHMYKVM_WEB_DIST")
        .map(PathBuf::from)
        .unwrap_or_else(|| Path::new(env!("CARGO_MANIFEST_DIR")).join("../../web/dist"));
    if !dist.join("index.html").is_file() {
        diagnostics::log_event(diagnostics::Event::ConsoleUnavailable);
    }
    let app = build_router(state.clone(), dist);

    // Expiration must run even when no client sends anything, or a send stalls.
    let control = state.control.clone();
    let watchdog = tokio::spawn(watch_deadlines_observed(
        control.clone(),
        Some((state.diagnostics.clone(), (*state.video).clone())),
    ));
    let scheme = if tls_settings.is_some() {
        "https"
    } else {
        "http"
    };
    println!("OhMyKVM listening on {scheme}://{}", listener.local_addr()?);
    diagnostics::log_event(diagnostics::Event::Started);
    let shutdown = async move {
        shutdown_signal().await;
        diagnostics::log_event(diagnostics::Event::ShutdownRequested);
        with_control(control, |control| control.shutdown()).await;
    };
    if let Some(settings) = tls_settings {
        tls::serve(
            listener.into_std()?,
            app,
            settings,
            Duration::from_secs(state.configuration.video_write_timeout_seconds),
            shutdown,
        )
        .await?;
    } else {
        tls::serve_http(
            listener.into_std()?,
            app,
            Duration::from_secs(state.configuration.video_write_timeout_seconds),
            shutdown,
        )
        .await?;
    }
    watchdog.abort();
    diagnostics::log_event(diagnostics::Event::Stopped);
    Ok(())
}

async fn shutdown_signal() {
    #[cfg(unix)]
    {
        let mut terminate =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
                .expect("SIGTERM handler must install");
        tokio::select! { _ = tokio::signal::ctrl_c() => {}, _ = terminate.recv() => {} }
    }
    #[cfg(not(unix))]
    let _ = tokio::signal::ctrl_c().await;
}

#[cfg(test)]
fn new_state(
    dev_mode: bool,
    session_key: &[u8],
) -> Result<AppState, Box<dyn std::error::Error + Send + Sync>> {
    state_with_database(dev_mode, session_key, storage::Database::memory()?)
}

fn state_with_database(
    _dev_mode: bool,
    session_key: &[u8],
    database: storage::Database,
) -> Result<AppState, Box<dyn std::error::Error + Send + Sync>> {
    let configuration = Arc::new(database.load_configuration()?);
    let signer = SessionSigner::new(
        session_key,
        Duration::from_secs(configuration.session_lifetime_seconds),
    )?;
    let device = FakeDeviceAgent::new(VideoMode {
        pixel_format: "MJPG".to_owned(),
        width: video::WIDTH,
        height: video::HEIGHT,
        fps: video::FPS as u16,
    })?;
    let mut sessions = database.sessions()?;
    sessions.purge_expired(now_seconds());
    database.save_sessions(&sessions)?;
    let _configuration_version = database.configuration_version()?;
    Ok(AppState {
        diagnostics: Arc::new(diagnostics::Diagnostics::new(
            *MONOTONIC_START.get_or_init(Instant::now),
        )),
        video: Arc::new(video::start()),
        video_slots: Arc::new(Semaphore::new(configuration.max_video_viewers as usize)),
        socket_slots: Arc::new(Semaphore::new(
            configuration.max_control_connections as usize,
        )),
        configuration,
        public_origin: None,
        control: Arc::new(Mutex::new(Control::default())),
        auth: Arc::new(Mutex::new(AuthState {
            signer,
            sessions,
            database,
        })),
        device: Arc::new(Mutex::new(device)),
        hardware_capture: None,
        discovery: None,
    })
}

fn configure_devices(state: &mut AppState) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let mode = std::env::var("OHMYKVM_DEVICE_MODE").unwrap_or_else(|_| "simulator".into());
    match mode.as_str() {
        "simulator" => return Ok(()),
        "hardware" => {}
        _ => return Err("OHMYKVM_DEVICE_MODE must be simulator or hardware".into()),
    }
    let path = PathBuf::from(
        std::env::var_os("OHMYKVM_CAPTURE_SOCKET")
            .ok_or("OHMYKVM_CAPTURE_SOCKET is required in hardware mode")?,
    );
    if !path.is_absolute() {
        return Err("capture socket must be absolute".into());
    }
    let (frames, capture) = hardware::start(path, state.configuration.video_mode.clone());
    state.video = Arc::new(frames);
    state.hardware_capture = Some(capture);
    let hid_path = std::env::var_os("OHMYKVM_HID_SOCKET").map(PathBuf::from);
    if hid_path.as_ref().is_some_and(|path| !path.is_absolute()) {
        return Err("HID socket must be absolute".into());
    }
    state.control = Arc::new(Mutex::new(Control::hardware(hid_path)));
    let discovery = Arc::new(std::sync::Mutex::new(None));
    state.discovery = Some(discovery.clone());
    let lifetime = state.hardware_capture.as_ref().unwrap().clone();
    let observer = kvm_agent::device::DeviceDiscovery::new(
        kvm_agent::device::DevicePaths::new("/sys", "/dev"),
        Instant::now(),
    )?;
    std::thread::Builder::new()
        .name("ohmykvm-discovery".into())
        .spawn(move || {
            while Arc::strong_count(&lifetime) > 1 {
                *discovery.lock().expect("discovery mutex poisoned") =
                    Some(observer.snapshot(Instant::now()));
                std::thread::sleep(Duration::from_secs(2));
            }
        })?;
    Ok(())
}

fn build_router(state: AppState, dist: PathBuf) -> Router {
    Router::new()
        .route("/api/v1/me", get(me))
        .route("/api/v1/audit", get(audit))
        .route(
            "/api/v1/configuration",
            get(get_configuration).put(put_configuration),
        )
        .route("/api/v1/status", get(status))
        .route("/api/v1/capabilities", get(capabilities))
        .route(
            "/api/v1/control/lease",
            post(acquire_lease).delete(release_lease),
        )
        .route("/api/v1/control/ws", get(control_ws))
        .route("/video/stream.mjpeg", get(video_stream))
        .route_layer(middleware::from_fn_with_state(
            state.clone(),
            require_session,
        ))
        .route("/healthz", get(health))
        .fallback_service(ServeDir::new(dist))
        .layer(middleware::from_fn(response_headers))
        .with_state(state)
}

async fn with_control<T, F>(control: Arc<Mutex<Control>>, operation: F) -> T
where
    T: Send + 'static,
    F: FnOnce(&mut Control) -> T + Send + 'static,
{
    let mut guard = control.lock_owned().await;
    // The blocking task retains the guard even if its HTTP caller disconnects.
    tokio::task::spawn_blocking(move || operation(&mut guard))
        .await
        .expect("control worker panicked")
}

#[cfg(test)]
async fn watch_deadlines(control: Arc<Mutex<Control>>) {
    watch_deadlines_observed(control, None).await;
}

async fn watch_deadlines_observed(
    control: Arc<Mutex<Control>>,
    observations: Option<(Arc<diagnostics::Diagnostics>, watch::Sender<video::Frame>)>,
) {
    let mut timer = interval(Duration::from_millis(50));
    timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        timer.tick().await;
        with_control(control.clone(), |control| control.expire()).await;
        if let Some((diagnostics, frames)) = &observations {
            let frame = frames.borrow();
            diagnostics.observe(Instant::now(), frame.seq, !frame.jpeg.is_empty());
        }
    }
}

fn error(status: StatusCode, code: &str) -> Response {
    if code == "storage_error" {
        diagnostics::log_event(diagnostics::Event::StorageUnavailable);
    }
    (status, Json(json!({"error":code}))).into_response()
}

async fn response_headers(request: Request, next: Next) -> Response {
    // The service may be reached through a reverse proxy, Tailscale, a LAN
    // address, or a public hostname. Request-source filtering is intentionally
    // disabled. Session cookies and CSRF validation still protect mutations.
    let mut response = next.run(request).await;
    response
        .headers_mut()
        .entry(header::CACHE_CONTROL)
        .or_insert(HeaderValue::from_static("no-store"));
    response
        .headers_mut()
        .insert(header::X_FRAME_OPTIONS, "DENY".parse().unwrap());
    response
}

fn cookie(headers: &HeaderMap) -> Option<String> {
    // HTTP/2 may split a Cookie field into several fields (RFC 9113 §8.2.3).
    // Search in wire order, just as for a single semicolon-separated field.
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(';'))
        .find_map(|pair| {
            let (name, value) = pair.trim().split_once('=')?;
            (name == SESSION_COOKIE_NAME).then(|| value.to_owned())
        })
}

// SQLite may wait for filesystem locks. Keep every runtime database operation
// on the blocking pool so lease deadlines remain schedulable.
async fn with_auth<T: Send + 'static>(
    auth: Arc<Mutex<AuthState>>,
    operation: impl FnOnce(&mut AuthState) -> T + Send + 'static,
) -> Result<T, tokio::task::JoinError> {
    let mut guard = auth.lock_owned().await;
    tokio::task::spawn_blocking(move || operation(&mut guard)).await
}

fn monotonic_now() -> Duration {
    MONOTONIC_START.get_or_init(Instant::now).elapsed()
}

async fn require_session(
    State(state): State<AppState>,
    mut request: Request,
    next: Next,
) -> Response {
    // Account-free mode still keeps a revocable, signed browser session so
    // every connection has an independent control lease and CSRF token.
    // A missing or stale cookie is replaced automatically on the first request.
    let supplied_token = cookie(request.headers());
    let issued = with_auth(state.auth.clone(), move |auth| {
        let now = now_seconds();
        if let Some(token) = supplied_token.as_deref()
            && let Ok(stored) = auth.sessions.validate(&auth.signer, token)
        {
            return Ok((
                stored.claims.session_id,
                Role::Admin,
                stored.claims.expires_at,
                stored.claims.csrf_token,
                None,
            ));
        }
        auth.sessions.purge_expired(now);
        if auth.sessions.len() >= 256 {
            return Err("session_limit");
        }
        let (token, claims) = auth
            .sessions
            .issue(&auth.signer, Role::Admin)
            .map_err(|_| "session_issue_failed")?;
        if auth.database.save_sessions(&auth.sessions).is_err() {
            auth.sessions.revoke(claims.session_id, now);
            return Err("storage_error");
        }
        Ok((
            claims.session_id,
            Role::Admin,
            claims.expires_at,
            claims.csrf_token.clone(),
            Some((token, claims.csrf_token)),
        ))
    })
    .await;
    let (session_id, role, expires_at, csrf_token, issued) = match issued {
        Ok(Ok(value)) => value,
        Ok(Err("session_limit")) => {
            return error(StatusCode::SERVICE_UNAVAILABLE, "session_limit");
        }
        Ok(Err("storage_error")) => {
            return error(StatusCode::INTERNAL_SERVER_ERROR, "storage_error");
        }
        Ok(Err(_)) | Err(_) => {
            return error(StatusCode::INTERNAL_SERVER_ERROR, "session_store_error");
        }
    };
    if request.method() != axum::http::Method::GET && request.method() != axum::http::Method::HEAD {
        let supplied = request
            .headers()
            .get("x-csrf-token")
            .and_then(|value| value.to_str().ok());
        if validate_csrf(&csrf_token, supplied).is_err() {
            return error(StatusCode::FORBIDDEN, "csrf_invalid");
        }
    }
    let mut control = state.control.lock().await;
    control.ensure_session_until(
        session_id,
        Duration::from_secs(expires_at.saturating_sub(now_seconds())),
    );
    let ended = control
        .session(session_id)
        .expect("anonymous session was just installed");
    drop(control);
    request.extensions_mut().insert(Session {
        id: session_id,
        ended,
        role,
    });
    let mut response = next.run(request).await;
    if let Some((token, csrf_token)) = issued {
        let secure = state.public_origin.is_some();
        let cookie = state
            .auth
            .lock()
            .await
            .signer
            .cookie_header_secure(&token, secure);
        let csrf = format!(
            "ohmykvm_csrf={}; Path=/; SameSite=Strict{}",
            csrf_token,
            if secure { "; Secure" } else { "" }
        );
        response.headers_mut().append(
            header::SET_COOKIE,
            HeaderValue::from_str(&cookie).expect("valid anonymous session cookie"),
        );
        response.headers_mut().append(
            header::SET_COOKIE,
            HeaderValue::from_str(&csrf).expect("valid anonymous CSRF cookie"),
        );
    }
    response
}

async fn me(Extension(session): Extension<Session>) -> impl IntoResponse {
    Json(json!({"session_id": session.id, "role": session.role}))
}

async fn audit(State(state): State<AppState>, Extension(session): Extension<Session>) -> Response {
    if !session.role.allows(Permission::Audit) {
        return error(StatusCode::FORBIDDEN, "forbidden");
    }
    match with_auth(state.auth.clone(), |auth| auth.database.recent_audit(100)).await {
        Ok(Ok(events)) => Json(json!({"events":events})).into_response(),
        _ => error(StatusCode::INTERNAL_SERVER_ERROR, "storage_error"),
    }
}

async fn get_configuration(State(state): State<AppState>) -> Response {
    match with_auth(state.auth.clone(), |auth| {
        auth.database.load_configuration()
    })
    .await
    {
        Ok(Ok(configuration)) => Json(json!({
            "configuration": configuration,
            "active_revision": state.configuration.revision,
            "restart_required": configuration != *state.configuration,
        }))
        .into_response(),
        _ => error(StatusCode::INTERNAL_SERVER_ERROR, "storage_error"),
    }
}

async fn put_configuration(
    State(state): State<AppState>,
    Extension(session): Extension<Session>,
    Json(configuration): Json<configuration::ServerConfiguration>,
) -> Response {
    let event = AuditEvent::new(
        now_seconds(),
        session.id.to_string(),
        "save_configuration",
        "success",
    );
    match with_auth(state.auth.clone(), move |auth| {
        auth.database
            .save_configuration(configuration.revision, &configuration, &event)
    })
    .await
    {
        Ok(Ok(configuration)) => {
            Json(json!({"configuration":configuration, "restart_required":true})).into_response()
        }
        Ok(Err(storage::SaveConfigurationError::Conflict { .. })) => {
            error(StatusCode::CONFLICT, "configuration_conflict")
        }
        Ok(Err(storage::SaveConfigurationError::Invalid(_))) => {
            error(StatusCode::BAD_REQUEST, "invalid_configuration")
        }
        _ => error(StatusCode::INTERNAL_SERVER_ERROR, "storage_error"),
    }
}

fn now_seconds() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn capture_status(state: &AppState) -> Option<hardware::CaptureState> {
    state
        .hardware_capture
        .as_ref()
        .map(|shared| shared.lock().expect("capture state mutex poisoned").clone())
}

async fn health(State(state): State<AppState>) -> impl IntoResponse {
    Json(json!({
        "ok":true,
        "mode":if state.hardware_capture.is_some() {"hardware"} else {"simulator"},
        "version":env!("CARGO_PKG_VERSION"),
        "protocol_version":PROTOCOL_VERSION,
        "configuration_schema_version":configuration::SCHEMA_VERSION,
        "uptime_ms":state.diagnostics.uptime_ms(),
    }))
}

async fn status(State(state): State<AppState>) -> impl IntoResponse {
    let control = state.control.lock().await;
    let (hid, active) = control.status();
    let hid_diagnostics = control.device_diagnostics();
    drop(control);
    let device = state.device.lock().await.snapshot();
    let mut device = serde_json::to_value(device).expect("device snapshot must serialize");
    device["source"] = json!("independent_fake_device_model");
    let capture = capture_status(&state);
    let video = if let Some(capture) = &capture {
        json!({"source":"capture-agent", "seq":state.video.borrow().seq,
            "width":capture.mode.width, "height":capture.mode.height, "fps":capture.mode.fps,
            "fps_source":"negotiated_mode",
            "viewers":state.video.receiver_count(), "state":capture.capability.state,
            "reason":capture.capability.reason, "metrics":capture.metrics})
    } else {
        json!({"source":"generated", "seq":state.video.borrow().seq,
            "width":video::WIDTH, "height":video::HEIGHT, "fps":video::FPS,
            "fps_source":"configured_simulator",
            "viewers":state.video.receiver_count(), "state":"available"})
    };
    let discovery = state
        .discovery
        .as_ref()
        .and_then(|shared| shared.lock().expect("discovery mutex poisoned").clone());
    let diagnostics = state.diagnostics.clone();
    let mut diagnostics = tokio::task::spawn_blocking(move || diagnostics.snapshot())
        .await
        .expect("diagnostics worker panicked");
    diagnostics["hid_agent"] = hid_diagnostics;
    diagnostics["capture_agent"] = json!({
        "last_failure":capture.as_ref().and_then(|capture| capture.last_failure.as_ref()).map(|(reason, at)| json!({"reason":reason,"age_ms":at.elapsed().as_millis()})),
    });
    Json(json!({
        "protocol_version": PROTOCOL_VERSION,
        "mode": if capture.is_some() {"hardware"} else {"simulator"},
        "diagnostics":diagnostics,
        "video": video, "hid": hid,
        "lease": {"active":active, "ttl_ms":LEASE_TTL.as_millis()},
        "device": if capture.is_some() {json!(discovery)} else {device},
    }))
}

async fn capabilities(State(state): State<AppState>) -> impl IntoResponse {
    let mut capabilities = state.device.lock().await.capabilities();
    let capture = capture_status(&state);
    if let Some(capture) = &capture {
        capabilities.video = capture.capability.clone();
        capabilities.audio = kvm_protocol::Capability::unavailable(
            kvm_protocol::DeviceState::Unknown,
            "unsupported",
        );
        capabilities.hid = state.control.lock().await.hid_capability();
        capabilities.power = kvm_protocol::Capability::unavailable(
            kvm_protocol::DeviceState::Unknown,
            "disabled_by_default",
        );
    }
    Json(json!({
        "protocol_version": PROTOCOL_VERSION,
        "mode": if capture.is_some() {"hardware"} else {"simulator"},
        "video": capabilities.video, "audio": capabilities.audio,
        "hid": capabilities.hid, "power": capabilities.power,
    }))
}

async fn acquire_lease(
    State(state): State<AppState>,
    Extension(session): Extension<Session>,
    Json(request): Json<LeaseRequest>,
) -> Response {
    if let Err(auth_error) = session.role.authorize(Permission::Control) {
        return error(StatusCode::FORBIDDEN, &auth_error.to_string());
    }
    match with_control(state.control.clone(), move |control| {
        control.acquire(session.id, request.connection_id)
    })
    .await
    {
        Ok(id) => (
            StatusCode::CREATED,
            Json(json!({"lease_id":id, "ttl_ms":LEASE_TTL.as_millis()})),
        )
            .into_response(),
        Err("control_busy") => error(StatusCode::CONFLICT, "control_busy"),
        Err("hid_unavailable") => error(StatusCode::SERVICE_UNAVAILABLE, "hid_unavailable"),
        Err(code) => error(StatusCode::NOT_FOUND, code),
    }
}

async fn release_lease(
    State(state): State<AppState>,
    Extension(session): Extension<Session>,
    Json(request): Json<LeaseRelease>,
) -> Response {
    if let Err(auth_error) = session.role.authorize(Permission::Control) {
        return error(StatusCode::FORBIDDEN, &auth_error.to_string());
    }
    if with_control(state.control.clone(), move |control| {
        control.relinquish(session.id, request.lease_id)
    })
    .await
    {
        StatusCode::NO_CONTENT.into_response()
    } else {
        error(StatusCode::NOT_FOUND, "lease_not_found")
    }
}

async fn control_ws(
    State(state): State<AppState>,
    Extension(session): Extension<Session>,
    upgrade: WebSocketUpgrade,
) -> Response {
    let Ok(slot) = state.socket_slots.clone().try_acquire_owned() else {
        return error(StatusCode::TOO_MANY_REQUESTS, "connection_limit");
    };
    upgrade
        .max_message_size(4096)
        .on_upgrade(move |socket| async move {
            let _slot = slot;
            control_socket(socket, state, session).await;
        })
        .into_response()
}

async fn control_socket(mut socket: WebSocket, state: AppState, session: Session) {
    let Some((id, mut expired)) = state.control.lock().await.connect(session.id) else {
        return;
    };
    let ready = json!({"type":"ready","connection_id":id});
    // Bound work before parsing even malformed traffic. Normal input is
    // metered by class in Control. Disconnect floods to release held keys.
    let mut flood_limit = RateLimiter::new(std::num::NonZeroU32::new(1024).unwrap(), 800.0)
        .expect("input rate limiter configuration is valid");
    let mut last_rejection_audit = None::<Instant>;
    if send(&mut socket, ready).await {
        loop {
            let reply = tokio::select! {
                biased;
                result = expired.changed() => {
                    // Logout removes this connection and closes its notification channel.
                    if result.is_err() { break; }
                    json!({"type":"lease_expired","reason":"heartbeat_timeout","lease_id":*expired.borrow_and_update()})
                }
                message = socket.recv() => match message {
                    Some(Ok(Message::Text(text))) => {
                        if !flood_limit.allow("connection", monotonic_now()) { break; }
                        with_control(state.control.clone(), move |control| control.input(id, &text)).await
                    }
                    Some(Ok(Message::Ping(_) | Message::Pong(_) | Message::Binary(_))) => continue,
                    _ => break,
                }
            };
            if reply["type"] == "input_error"
                && last_rejection_audit.is_none_or(|last| last.elapsed() >= Duration::from_secs(1))
            {
                last_rejection_audit = Some(Instant::now());
                // Record only fixed metadata. Neither input contents nor client
                // identifiers or supplied error strings enter the audit record.
                let event =
                    AuditEvent::new(now_seconds(), session.id.to_string(), "input", "denied");
                let _ =
                    with_auth(state.auth.clone(), move |auth| auth.database.audit(&event)).await;
            }
            if !send(&mut socket, reply).await {
                break;
            }
        }
    }
    with_control(state.control.clone(), move |control| control.disconnect(id)).await;
}

async fn send(socket: &mut WebSocket, reply: Value) -> bool {
    matches!(
        timeout(
            Duration::from_secs(1),
            socket.send(Message::Text(reply.to_string().into()))
        )
        .await,
        Ok(Ok(()))
    )
}

async fn video_stream(
    State(state): State<AppState>,
    Extension(mut session): Extension<Session>,
    headers: HeaderMap,
) -> Response {
    let Ok(slot) = state.video_slots.clone().try_acquire_owned() else {
        return error(StatusCode::TOO_MANY_REQUESTS, "connection_limit");
    };
    let write_timeout = Duration::from_secs(state.configuration.video_write_timeout_seconds);
    if state.hardware_capture.is_some() {
        // The browser opts into a persistent multipart response to avoid
        // opening one HTTP request per JPEG. Keep the finite JPEG response for
        // older clients and one-frame probes.
        let continuous = headers
            .get("x-video-stream")
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| value.eq_ignore_ascii_case("continuous"));
        let single = !continuous
            && headers
                .get(header::ACCEPT)
                .and_then(|value| value.to_str().ok())
                .and_then(|value| value.split(',').next())
                .is_some_and(|first| first.trim().eq_ignore_ascii_case("image/jpeg"));
        if single
            && let Some(after) = headers
                .get("x-after-frame-seq")
                .and_then(|value| value.to_str().ok()?.parse::<u64>().ok())
        {
            let mut frames = state.video.subscribe();
            // wait_for checks the current value before sleeping, so a capture
            // arriving during subscription cannot be missed. A timeout returns
            // the unchanged sequence, which never resets the playback watchdog.
            tokio::select! {
                biased;
                _ = session.ended.changed() => return error(StatusCode::UNAUTHORIZED, "session_required"),
                _ = frames.wait_for(|frame| frame.seq != after || frame.jpeg.is_empty()) => (),
                _ = tokio::time::sleep(Duration::from_millis(500)) => (),
            }
        }
        let frame = state.video.borrow().clone();
        if frame.jpeg.is_empty() {
            return error(StatusCode::SERVICE_UNAVAILABLE, "video_unavailable");
        }
        if single {
            return (
                [
                    (header::CONTENT_TYPE, HeaderValue::from_static("image/jpeg")),
                    (header::CONTENT_LENGTH, HeaderValue::from(frame.jpeg.len())),
                    (
                        header::HeaderName::from_static("x-frame-seq"),
                        HeaderValue::from(frame.seq),
                    ),
                    (
                        header::HeaderName::from_static("x-frame-wait"),
                        HeaderValue::from_static("1"),
                    ),
                    (
                        header::VARY,
                        HeaderValue::from_static("Accept, X-After-Frame-Seq, X-Video-Stream"),
                    ),
                    (
                        header::CACHE_CONTROL,
                        HeaderValue::from_static("no-store, no-transform"),
                    ),
                ],
                streaming::jpeg(frame.jpeg, session.ended, slot, write_timeout),
            )
                .into_response();
        }
    }
    let mut response = (
        [
            (
                header::CONTENT_TYPE,
                "multipart/x-mixed-replace; boundary=frame",
            ),
            (header::HeaderName::from_static("x-accel-buffering"), "no"),
            (header::CACHE_CONTROL, "no-store, no-transform"),
            (header::VARY, "Accept, X-Video-Stream"),
        ],
        streaming::mjpeg(&state.video, session.ended, slot, write_timeout),
    )
        .into_response();
    // Only hardware supports switching to fresh, sequence-paced JPEG requests.
    if state.hardware_capture.is_some() {
        response
            .headers_mut()
            .insert("x-frame-wait", HeaderValue::from_static("1"));
    }
    response
}

#[cfg(test)]
mod http_tests {
    use super::*;
    use http_body_util::BodyExt;
    use tower::ServiceExt;

    const HOST: &str = "127.0.0.1:8787";
    const ORIGIN: &str = "http://127.0.0.1:8787";

    fn hardware_fixture() -> AppState {
        let mut state = new_state(true, b"integration-test-session-key").unwrap();
        state.hardware_capture = Some(Arc::new(std::sync::Mutex::new(hardware::CaptureState {
            capability: kvm_protocol::Capability::unavailable(
                kvm_protocol::DeviceState::Unknown,
                "fixture",
            ),
            mode: state.configuration.video_mode.clone(),
            metrics: Default::default(),
            last_failure: None,
        })));
        state.video = Arc::new(
            watch::channel(video::Frame {
                seq: 7,
                jpeg: Bytes::from_static(b"jpeg"),
            })
            .0,
        );
        state.video_slots = Arc::new(Semaphore::new(1));
        state
    }

    #[tokio::test]
    async fn hardware_stream_negotiates_continuous_delivery_and_preserves_headers() {
        let app = build_router(hardware_fixture(), PathBuf::from("/tmp/ohmykvm-no-console"));
        for continuous in [true, false] {
            let mut req = request(axum::http::Method::GET, "/video/stream.mjpeg");
            req.headers_mut().insert(
                header::ACCEPT,
                HeaderValue::from_static("image/jpeg, multipart/x-mixed-replace"),
            );
            if continuous {
                req.headers_mut()
                    .insert("x-video-stream", HeaderValue::from_static("continuous"));
            }
            let response = app.clone().oneshot(req).await.unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(
                response.headers()[header::CACHE_CONTROL],
                "no-store, no-transform"
            );
            assert_eq!(response.headers()["x-frame-wait"], "1");
            if continuous {
                assert_eq!(
                    response.headers()[header::CONTENT_TYPE],
                    "multipart/x-mixed-replace; boundary=frame"
                );
                assert_eq!(response.headers()["x-accel-buffering"], "no");
            } else {
                assert_eq!(response.headers()[header::CONTENT_TYPE], "image/jpeg");
                assert_eq!(response.headers()["x-frame-seq"], "7");
                assert_eq!(
                    response.into_body().collect().await.unwrap().to_bytes(),
                    "jpeg"
                );
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn jpeg_waits_only_for_unchanged_frames_and_stops_on_revocation_or_offline() {
        let state = hardware_fixture();
        let frame = |seq| video::Frame {
            seq,
            jpeg: Bytes::from_static(b"jpeg"),
        };
        let (revoke, ended) = watch::channel(());
        let pull = |after: u64| {
            let session = Session {
                id: Uuid::new_v4(),
                ended: ended.clone(),
                role: Role::Viewer,
            };
            let mut headers = HeaderMap::new();
            headers.insert(header::ACCEPT, HeaderValue::from_static("image/jpeg"));
            headers.insert("x-after-frame-seq", HeaderValue::from(after));
            video_stream(State(state.clone()), Extension(session), headers)
        };
        let start = tokio::time::Instant::now();
        let response = pull(3).await;
        assert_eq!(response.headers()["x-frame-wait"], "1");
        assert_eq!(response.headers()["x-frame-seq"], "7");
        assert_eq!(start.elapsed(), Duration::ZERO);
        drop(response);

        let waiting = tokio::spawn(pull(7));
        tokio::task::yield_now().await;
        assert!(!waiting.is_finished());
        assert_eq!(state.video_slots.available_permits(), 0);
        state.video.send_replace(frame(8));
        state.video.send_replace(frame(10));
        assert_eq!(waiting.await.unwrap().headers()["x-frame-seq"], "10");
        assert_eq!(start.elapsed(), Duration::ZERO);

        // A stalled capture must not pin the viewer slot indefinitely.
        assert_eq!(pull(10).await.headers()["x-frame-seq"], "10");
        assert_eq!(start.elapsed(), Duration::from_millis(500));
        let waiting = tokio::spawn(pull(10));
        tokio::task::yield_now().await;
        state.video.send_modify(|frame| frame.jpeg = Bytes::new());
        assert_eq!(
            waiting.await.unwrap().status(),
            StatusCode::SERVICE_UNAVAILABLE
        );
        state.video.send_replace(frame(11));
        let waiting = tokio::spawn(pull(11));
        tokio::task::yield_now().await;
        drop(revoke);
        assert_eq!(waiting.await.unwrap().status(), StatusCode::UNAUTHORIZED);
        assert_eq!(start.elapsed(), Duration::from_millis(500));
        assert_eq!(state.video_slots.available_permits(), 1);
    }

    #[test]
    fn rate_limit_clock_uses_the_process_monotonic_origin() {
        let origin = MONOTONIC_START.get_or_init(Instant::now);
        let before = origin.elapsed();
        let now = monotonic_now();
        let after = origin.elapsed();
        assert!(before <= now);
        assert!(now <= after);
        assert!(monotonic_now() >= now);
    }

    fn request(method: axum::http::Method, uri: &str) -> axum::http::Request<Body> {
        axum::http::Request::builder()
            .method(method)
            .uri(uri)
            .header(header::HOST, HOST)
            .body(Body::empty())
            .unwrap()
    }

    #[tokio::test]
    async fn first_request_enters_console_and_sets_anonymous_session() {
        let state = new_state(true, b"anonymous-access-test-key").unwrap();
        let app = build_router(state, PathBuf::from("/tmp/ohmykvm-no-console"));
        let response = app
            .clone()
            .oneshot(request(axum::http::Method::GET, "/api/v1/status"))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response
                .headers()
                .get_all(header::SET_COOKIE)
                .iter()
                .count(),
            2
        );
        let cookies = response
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
            .collect::<Vec<_>>();
        let cookie = cookies.join("; ");
        let response = app
            .clone()
            .oneshot(
                axum::http::Request::builder()
                    .method(axum::http::Method::GET)
                    .uri("/api/v1/me")
                    .header(header::HOST, HOST)
                    .header(header::COOKIE, &cookie)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let me: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(me["role"], "admin");
    }

    #[tokio::test]
    async fn requests_accept_any_source_but_mutations_keep_csrf_protection() {
        let state = new_state(true, b"anonymous-csrf-test-key").unwrap();
        let app = build_router(state, PathBuf::from("/tmp/ohmykvm-no-console"));
        let response = app
            .clone()
            .oneshot(
                axum::http::Request::builder()
                    .method(axum::http::Method::GET)
                    .uri("/api/v1/status")
                    .header(header::HOST, "any-host.invalid")
                    .header(header::ORIGIN, "http://evil.invalid")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);

        let response = app
            .clone()
            .oneshot(
                axum::http::Request::builder()
                    .method(axum::http::Method::GET)
                    .uri("/api/v1/status")
                    .header(header::HOST, HOST)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let cookies = response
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
            .collect::<Vec<_>>();
        let cookie = cookies.join("; ");
        let response = app
            .oneshot(
                axum::http::Request::builder()
                    .method(axum::http::Method::POST)
                    .uri("/api/v1/control/lease")
                    .header(header::HOST, HOST)
                    .header(header::ORIGIN, ORIGIN)
                    .header(header::COOKIE, &cookie)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({"connection_id": Uuid::new_v4()}).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&body).unwrap()["error"],
            "csrf_invalid"
        );
    }
}
