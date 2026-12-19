use axum::body::{Body, Bytes};
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Request, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header, uri::Authority};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Extension, Json, Router};
use control::{Control, LEASE_TTL};
use kvm_agent::FakeDeviceAgent;
use kvm_protocol::{PROTOCOL_VERSION, VideoMode};
use kvm_security::{
    AuditEvent, Passwords, Permission, RateLimiter, Role, SESSION_COOKIE_NAME, SessionSigner,
    SessionStore, SessionStoreError, validate_csrf,
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::convert::Infallible;
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{Mutex, Semaphore, watch};
use tokio::time::{interval, timeout};
use tower_http::services::ServeDir;
use uuid::Uuid;

#[cfg(test)]
mod auth_tests;
mod control;
mod hid;
mod storage;
mod tls;
mod video;

#[derive(Clone)]
struct AppState {
    video: watch::Sender<video::Frame>,
    control: Arc<Mutex<Control>>,
    auth: Arc<Mutex<AuthState>>,
    device: Arc<Mutex<FakeDeviceAgent>>,
    login_limits: Arc<Mutex<RateLimiter>>,
    video_slots: Arc<Semaphore>,
    socket_slots: Arc<Semaphore>,
    public_origin: Option<String>,
}

struct AuthState {
    signer: SessionSigner,
    sessions: SessionStore,
    dev_mode: bool,
    database: storage::Database,
}

#[derive(Clone)]
struct Session {
    id: Uuid,
    ended: watch::Receiver<()>,
    role: Role,
}

const LOGIN_RATE_CAPACITY: u32 = 5;
const LOGIN_RATE_REFILL: f64 = 1.0 / 60.0;
const INPUT_RATE_CAPACITY: u32 = 120;
const INPUT_RATE_REFILL: f64 = 60.0;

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
async fn main() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let address: SocketAddr = std::env::var("OHMYKVM_LISTEN")
        .unwrap_or_else(|_| "127.0.0.1:8787".to_owned())
        .parse()?;
    let dev_mode = std::env::var("OHMYKVM_DEV_MODE").as_deref() == Ok("1");
    let tls_settings = tls::TlsSettings::from_env()?;
    if !address.ip().is_loopback() && (dev_mode || tls_settings.is_none()) {
        return Err("non-loopback listeners require password authentication and TLS".into());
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
    if state.public_origin.is_some() && !state.auth.lock().await.database.is_initialized()? {
        return Err("initialize the administrator over loopback HTTP before enabling TLS".into());
    }
    let listener = tokio::net::TcpListener::bind(address).await?;
    let dist = std::env::var_os("OHMYKVM_WEB_DIST")
        .map(PathBuf::from)
        .unwrap_or_else(|| Path::new(env!("CARGO_MANIFEST_DIR")).join("../../web/dist"));
    if !dist.join("index.html").is_file() {
        eprintln!("Console not built. Run npm --prefix web run build to serve it here.");
    }
    let app = build_router(state.clone(), dist);

    // Expiration must run even when no client sends anything, or a send stalls.
    let control = state.control.clone();
    let watchdog = tokio::spawn(watch_deadlines(control.clone()));
    let scheme = if tls_settings.is_some() {
        "https"
    } else {
        "http"
    };
    println!(
        "ohmykvm simulator listening on {scheme}://{}",
        listener.local_addr()?
    );
    let shutdown = async move {
        shutdown_signal().await;
        *control.lock().await = Control::default();
    };
    if let Some(settings) = tls_settings {
        tls::serve(listener.into_std()?, app, settings, shutdown).await?;
    } else {
        axum::serve(listener, app)
            .with_graceful_shutdown(shutdown)
            .await?;
    }
    watchdog.abort();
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
    dev_mode: bool,
    session_key: &[u8],
    database: storage::Database,
) -> Result<AppState, Box<dyn std::error::Error + Send + Sync>> {
    let signer = SessionSigner::new(session_key, Duration::from_secs(8 * 3600))?;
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
        video: video::start(),
        video_slots: Arc::new(Semaphore::new(8)),
        socket_slots: Arc::new(Semaphore::new(16)),
        public_origin: None,
        control: Arc::new(Mutex::new(Control::default())),
        auth: Arc::new(Mutex::new(AuthState {
            signer,
            sessions,
            dev_mode,
            database,
        })),
        device: Arc::new(Mutex::new(device)),
        login_limits: Arc::new(Mutex::new(
            RateLimiter::new(
                std::num::NonZeroU32::new(LOGIN_RATE_CAPACITY).unwrap(),
                LOGIN_RATE_REFILL,
            )
            .expect("login rate limiter configuration is valid"),
        )),
    })
}

fn build_router(state: AppState, dist: PathBuf) -> Router {
    Router::new()
        .route("/api/v1/me", get(me))
        .route("/api/v1/audit", get(audit))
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
        .route("/api/v1/auth/logout", post(logout))
        .route("/api/v1/auth/login", post(login))
        .route("/api/v1/auth/status", get(auth_status))
        .route("/api/v1/auth/setup", post(setup))
        .route(
            "/healthz",
            get(|| async { Json(json!({"mode":"simulator","ok":true})) }),
        )
        .fallback_service(ServeDir::new(dist))
        .layer(middleware::from_fn_with_state(state.clone(), local_only))
        .with_state(state)
}

async fn watch_deadlines(control: Arc<Mutex<Control>>) {
    let mut timer = interval(Duration::from_millis(50));
    timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        timer.tick().await;
        control.lock().await.expire();
    }
}

fn error(status: StatusCode, code: &str) -> Response {
    (status, Json(json!({"error":code}))).into_response()
}

async fn local_only(State(state): State<AppState>, request: Request, next: Next) -> Response {
    let headers = request.headers();
    let host = headers
        .get(header::HOST)
        .and_then(|h| h.to_str().ok())
        .unwrap_or_default();
    let local = host.parse::<Authority>().is_ok_and(|authority| {
        let name = authority.host().trim_matches(['[', ']']);
        name == "localhost" || name.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
    });
    let origin = headers.get(header::ORIGIN);
    let check_origin =
        !request.method().is_safe() || headers.contains_key(header::UPGRADE) || origin.is_some();
    let expected_origin = state
        .public_origin
        .clone()
        .unwrap_or_else(|| format!("http://{host}"));
    let host_allowed = match &state.public_origin {
        Some(origin) => origin
            .strip_prefix("https://")
            .is_some_and(|authority| authority == host),
        None => local,
    };
    if !host_allowed || (check_origin && !origin.is_some_and(|o| o == expected_origin.as_str())) {
        return error(StatusCode::FORBIDDEN, "origin_denied");
    }
    let mut response = next.run(request).await;
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, "no-store".parse().unwrap());
    response
        .headers_mut()
        .insert(header::X_FRAME_OPTIONS, "DENY".parse().unwrap());
    response
}

fn cookie(headers: &HeaderMap) -> Option<String> {
    headers
        .get(header::COOKIE)?
        .to_str()
        .ok()?
        .split(';')
        .find_map(|c| {
            c.trim()
                .strip_prefix(&format!("{SESSION_COOKIE_NAME}="))
                .map(str::to_owned)
        })
}

#[derive(Deserialize)]
struct Credentials {
    username: String,
    password: String,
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

async fn auth_status(State(state): State<AppState>) -> Response {
    match with_auth(state.auth.clone(), |auth| {
        auth.database
            .is_initialized()
            .map(|initialized| (auth.dev_mode, initialized))
    })
    .await
    {
        Ok(Ok((dev_mode, initialized))) => {
            Json(json!({"dev_mode":dev_mode,"initialized":initialized})).into_response()
        }
        _ => error(StatusCode::INTERNAL_SERVER_ERROR, "storage_error"),
    }
}

fn credentials_valid(credentials: &Credentials) -> bool {
    !credentials.username.is_empty()
        && credentials.username.len() <= 64
        && credentials
            .username
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"_-.".contains(&c))
        && (12..=1024).contains(&credentials.password.len())
}

async fn setup(State(state): State<AppState>, Json(credentials): Json<Credentials>) -> Response {
    if state.public_origin.is_some() {
        return error(StatusCode::FORBIDDEN, "local_initialization_required");
    }
    if !state
        .login_limits
        .lock()
        .await
        .allow("local", monotonic_now())
    {
        return error(StatusCode::TOO_MANY_REQUESTS, "rate_limited");
    }
    if !credentials_valid(&credentials) {
        return error(StatusCode::BAD_REQUEST, "invalid_credentials_format");
    }
    match with_auth(state.auth.clone(), |auth| {
        auth.database
            .is_initialized()
            .map(|initialized| (auth.dev_mode, initialized))
    })
    .await
    {
        Ok(Ok((false, false))) => {}
        Ok(Ok(_)) => return error(StatusCode::CONFLICT, "already_initialized"),
        _ => return error(StatusCode::INTERNAL_SERVER_ERROR, "storage_error"),
    }
    let password = credentials.password;
    let Ok(Ok(hash)) =
        tokio::task::spawn_blocking(move || Passwords::hash(password.as_bytes())).await
    else {
        return error(StatusCode::INTERNAL_SERVER_ERROR, "password_hash_failed");
    };
    match with_auth(
        state.auth.clone(),
        move |auth| -> Result<bool, storage::Error> {
            if auth.database.is_initialized()? {
                return Ok(false);
            }
            auth.database
                .initialize_admin(&credentials.username, &hash, now_seconds())?;
            Ok(true)
        },
    )
    .await
    {
        Ok(Ok(true)) => StatusCode::CREATED.into_response(),
        Ok(Ok(false)) => error(StatusCode::CONFLICT, "already_initialized"),
        _ => error(StatusCode::INTERNAL_SERVER_ERROR, "storage_error"),
    }
}

async fn login(State(state): State<AppState>, body: Bytes) -> Response {
    // Forwarded headers are untrusted. The service-wide login bucket cannot
    // be bypassed by changing a client-supplied address.
    if !state
        .login_limits
        .lock()
        .await
        .allow("local", monotonic_now())
    {
        return error(StatusCode::TOO_MANY_REQUESTS, "rate_limited");
    }
    let dev_mode = state.auth.lock().await.dev_mode;
    let (role, actor) = if dev_mode {
        (Role::Operator, "development".to_owned())
    } else {
        let credentials: Credentials = match serde_json::from_slice(&body) {
            Ok(value) => value,
            Err(_) => return error(StatusCode::BAD_REQUEST, "invalid_credentials_format"),
        };
        if !credentials_valid(&credentials) {
            return error(StatusCode::BAD_REQUEST, "invalid_credentials_format");
        }
        let username = credentials.username;
        let user = match with_auth(
            state.auth.clone(),
            move |auth| -> Result<_, storage::Error> {
                if !auth.database.is_initialized()? {
                    return Ok((false, None));
                }
                Ok((true, auth.database.user(&username)?))
            },
        )
        .await
        {
            Ok(Ok((true, user))) => user,
            Ok(Ok((false, _))) => {
                return error(StatusCode::SERVICE_UNAVAILABLE, "initialization_required");
            }
            _ => return error(StatusCode::INTERNAL_SERVER_ERROR, "storage_error"),
        };
        let password = credentials.password;
        let hash = user.as_ref().map(|user| user.password_hash.clone());
        let verified = tokio::task::spawn_blocking(move || match hash {
            Some(hash) => Passwords::verify(password.as_bytes(), &hash).unwrap_or(false),
            None => {
                let _ = Passwords::hash(password.as_bytes());
                false
            }
        })
        .await
        .unwrap_or(false);
        let Some(user) = user.filter(|_| verified) else {
            if !matches!(
                with_auth(state.auth.clone(), |auth| {
                    auth.database.audit(&AuditEvent::new(
                        now_seconds(),
                        "anonymous",
                        "login",
                        "denied",
                    ))
                })
                .await,
                Ok(Ok(()))
            ) {
                return error(StatusCode::INTERNAL_SERVER_ERROR, "storage_error");
            }
            return error(StatusCode::UNAUTHORIZED, "invalid_credentials");
        };
        (user.role, user.id)
    };
    let issued = with_auth(state.auth.clone(), move |auth| {
        auth.sessions.purge_expired(now_seconds());
        if auth.sessions.len() >= 256 {
            return Err("session_limit");
        }
        let signer = auth.signer.clone();
        let (token, claims) = auth
            .sessions
            .issue(&signer, role)
            .map_err(|_| "session_issue_failed")?;
        if auth
            .database
            .save_sessions_with_audit(
                &auth.sessions,
                &AuditEvent::new(now_seconds(), actor, "login", "allowed"),
            )
            .is_err()
        {
            auth.sessions.revoke(claims.session_id, now_seconds());
            return Err("storage_error");
        }
        Ok((token, claims))
    })
    .await;
    let (token, claims) = match issued {
        Ok(Ok(issued)) => issued,
        Ok(Err("session_limit")) => return error(StatusCode::SERVICE_UNAVAILABLE, "session_limit"),
        _ => return error(StatusCode::INTERNAL_SERVER_ERROR, "storage_error"),
    };
    state.control.lock().await.ensure_session_until(
        claims.session_id,
        Duration::from_secs(claims.expires_at.saturating_sub(now_seconds())),
    );
    let secure = state.public_origin.is_some();
    let cookie = state
        .auth
        .lock()
        .await
        .signer
        .cookie_header_secure(&token, secure);
    let csrf = format!(
        "ohmykvm_csrf={}; Path=/; SameSite=Strict{}",
        claims.csrf_token,
        if secure { "; Secure" } else { "" }
    );
    let mut headers = HeaderMap::new();
    headers.append(
        header::SET_COOKIE,
        HeaderValue::from_str(&cookie).expect("valid cookie"),
    );
    headers.append(
        header::SET_COOKIE,
        HeaderValue::from_str(&csrf).expect("valid CSRF cookie"),
    );
    (StatusCode::NO_CONTENT, headers).into_response()
}

fn monotonic_now() -> Duration {
    MONOTONIC_START.get_or_init(Instant::now).elapsed()
}

async fn require_session(
    State(state): State<AppState>,
    mut request: Request,
    next: Next,
) -> Response {
    let unauthorized = || error(StatusCode::UNAUTHORIZED, "session_required");
    let Some(token) = cookie(request.headers()) else {
        return unauthorized();
    };
    let auth = state.auth.lock().await;
    let stored = match auth.sessions.validate(&auth.signer, &token) {
        Ok(session) => session,
        Err(
            SessionStoreError::NotFound
            | SessionStoreError::Revoked
            | SessionStoreError::Security(_),
        ) => return unauthorized(),
        Err(SessionStoreError::Snapshot(_)) => {
            return error(StatusCode::INTERNAL_SERVER_ERROR, "session_store_error");
        }
    };
    let session_id = stored.claims.session_id;
    if request.method() != axum::http::Method::GET && request.method() != axum::http::Method::HEAD {
        let supplied = request
            .headers()
            .get("x-csrf-token")
            .and_then(|value| value.to_str().ok());
        if validate_csrf(&stored.claims.csrf_token, supplied).is_err() {
            return error(StatusCode::FORBIDDEN, "csrf_invalid");
        }
    }
    // Preserve auth -> control lock order so logout cannot race restoration.
    let mut control = state.control.lock().await;
    control.ensure_session_until(
        session_id,
        Duration::from_secs(stored.claims.expires_at.saturating_sub(now_seconds())),
    );
    let Some(ended) = control.session(session_id) else {
        return unauthorized();
    };
    drop(control);
    drop(auth);
    request.extensions_mut().insert(Session {
        id: session_id,
        ended,
        role: stored.role,
    });
    next.run(request).await
}

async fn logout(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let Some(token) = cookie(&headers) else {
        return error(StatusCode::UNAUTHORIZED, "session_required");
    };
    let mut auth = state.auth.clone().lock_owned().await;
    // A revoked token is accepted only here, so a failed durable revocation can
    // be retried. It cannot open video, status, input, or a fresh lease.
    let stored = match auth.sessions.validate_for_logout(&auth.signer, &token) {
        Ok(stored) => stored,
        Err(_) => return error(StatusCode::UNAUTHORIZED, "session_required"),
    };
    let csrf = headers
        .get("x-csrf-token")
        .and_then(|value| value.to_str().ok());
    if validate_csrf(&stored.claims.csrf_token, csrf).is_err() {
        return error(StatusCode::FORBIDDEN, "csrf_invalid");
    }
    auth.sessions
        .revoke(stored.claims.session_id, now_seconds());
    state.control.lock().await.logout(stored.claims.session_id);
    let event = AuditEvent::new(
        now_seconds(),
        stored.claims.session_id.to_string(),
        "logout",
        "allowed",
    );
    let saved = tokio::task::spawn_blocking(move || {
        // Persist the security-critical revocation before the audit transaction.
        // A failed audit must not restore access after a restart.
        auth.database.save_sessions(&auth.sessions)?;
        auth.database
            .save_sessions_with_audit(&auth.sessions, &event)
    })
    .await;
    if !matches!(saved, Ok(Ok(()))) {
        return error(StatusCode::INTERNAL_SERVER_ERROR, "storage_error");
    }
    let mut headers = HeaderMap::new();
    headers.append(
        header::SET_COOKIE,
        HeaderValue::from_static("ohmykvm_session=; Path=/; HttpOnly; SameSite=Strict; Max-Age=0"),
    );
    headers.append(
        header::SET_COOKIE,
        HeaderValue::from_static("ohmykvm_csrf=; Path=/; SameSite=Strict; Max-Age=0"),
    );
    (StatusCode::NO_CONTENT, headers).into_response()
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

fn now_seconds() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

async fn status(State(state): State<AppState>) -> impl IntoResponse {
    let (hid, active) = state.control.lock().await.status();
    let device = state.device.lock().await.snapshot();
    Json(json!({
        "protocol_version": PROTOCOL_VERSION,
        "mode": "simulator",
        "video": {"source": "generated", "seq": state.video.borrow().seq, "width": video::WIDTH, "height": video::HEIGHT, "fps": video::FPS, "viewers": state.video.receiver_count()},
        "hid": hid,
        "lease": {"active":active, "ttl_ms":LEASE_TTL.as_millis()},
        "device": device,
    }))
}

async fn capabilities(State(state): State<AppState>) -> impl IntoResponse {
    let capabilities = state.device.lock().await.capabilities();
    Json(json!({
        "protocol_version": PROTOCOL_VERSION,
        "mode": "simulator",
        "video": capabilities.video,
        "audio": capabilities.audio,
        "hid": capabilities.hid,
        "power": capabilities.power,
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
    match state
        .control
        .lock()
        .await
        .acquire(session.id, request.connection_id)
    {
        Ok(id) => (
            StatusCode::CREATED,
            Json(json!({"lease_id":id, "ttl_ms":LEASE_TTL.as_millis()})),
        )
            .into_response(),
        Err("control_busy") => error(StatusCode::CONFLICT, "control_busy"),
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
    if state
        .control
        .lock()
        .await
        .relinquish(session.id, request.lease_id)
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
    let mut input_limits = RateLimiter::new(
        std::num::NonZeroU32::new(INPUT_RATE_CAPACITY).unwrap(),
        INPUT_RATE_REFILL,
    )
    .expect("input rate limiter configuration is valid");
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
                        if !input_limits.allow("connection", monotonic_now()) {
                            json!({"type":"input_error","error":"rate_limited"})
                        } else {
                            state.control.lock().await.input(id, &text)
                        }
                    }
                    Some(Ok(Message::Ping(_) | Message::Pong(_) | Message::Binary(_))) => continue,
                    _ => break,
                }
            };
            if !send(&mut socket, reply).await {
                break;
            }
        }
    }
    state.control.lock().await.disconnect(id);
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
) -> Response {
    let Ok(slot) = state.video_slots.clone().try_acquire_owned() else {
        return error(StatusCode::TOO_MANY_REQUESTS, "connection_limit");
    };
    let mut receiver = state.video.subscribe();
    let stream = async_stream::stream! {
        let _slot = slot;
        loop {
            tokio::select! {
                biased;
                _ = session.ended.changed() => break,
                result = receiver.changed() => if result.is_err() { break; },
            }
            let frame = receiver.borrow_and_update().clone();
            let mut chunk = Vec::with_capacity(frame.jpeg.len() + 96);
            chunk.extend_from_slice(b"--frame\r\nContent-Type: image/jpeg\r\nContent-Length: ");
            chunk.extend_from_slice(frame.jpeg.len().to_string().as_bytes());
            chunk.extend_from_slice(b"\r\nX-Frame-Seq: ");
            chunk.extend_from_slice(frame.seq.to_string().as_bytes());
            chunk.extend_from_slice(b"\r\n\r\n");
            chunk.extend_from_slice(&frame.jpeg);
            chunk.extend_from_slice(b"\r\n");
            yield Ok::<Bytes, Infallible>(Bytes::from(chunk));
        }
    };
    (
        [(
            header::CONTENT_TYPE,
            "multipart/x-mixed-replace; boundary=frame",
        )],
        Body::from_stream(stream),
    )
        .into_response()
}

#[cfg(test)]
mod http_tests {
    use super::*;
    use http_body_util::BodyExt;
    use tower::ServiceExt;

    const HOST: &str = "127.0.0.1:8787";
    const ORIGIN: &str = "http://127.0.0.1:8787";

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
    async fn auth_origin_csrf_and_session_revocation_are_enforced_at_http_boundary() {
        let state = new_state(true, b"integration-test-session-key").unwrap();
        let app = build_router(state, PathBuf::from("/tmp/ohmykvm-no-console"));

        let response = app
            .clone()
            .oneshot(request(axum::http::Method::GET, "/api/v1/status"))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

        let response = app
            .clone()
            .oneshot(
                axum::http::Request::builder()
                    .method(axum::http::Method::POST)
                    .uri("/api/v1/auth/login")
                    .header(header::HOST, HOST)
                    .header(header::ORIGIN, "http://evil.invalid")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::FORBIDDEN);

        let response = app
            .clone()
            .oneshot(
                axum::http::Request::builder()
                    .method(axum::http::Method::POST)
                    .uri("/api/v1/auth/login")
                    .header(header::HOST, HOST)
                    .header(header::ORIGIN, ORIGIN)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        let cookies: Vec<String> = response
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
        assert_eq!(cookies.len(), 2);
        let cookie = cookies.join("; ");
        let csrf = cookies
            .iter()
            .find_map(|value| value.strip_prefix("ohmykvm_csrf="))
            .unwrap();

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
        assert_eq!(me["role"], "operator");

        let response = app
            .clone()
            .oneshot(
                axum::http::Request::builder()
                    .method(axum::http::Method::POST)
                    .uri("/api/v1/auth/logout")
                    .header(header::HOST, HOST)
                    .header(header::ORIGIN, ORIGIN)
                    .header(header::COOKIE, &cookie)
                    .header("x-csrf-token", "wrong")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::FORBIDDEN);

        let response = app
            .clone()
            .oneshot(
                axum::http::Request::builder()
                    .method(axum::http::Method::POST)
                    .uri("/api/v1/auth/logout")
                    .header(header::HOST, HOST)
                    .header(header::ORIGIN, ORIGIN)
                    .header(header::COOKIE, &cookie)
                    .header("x-csrf-token", csrf)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);

        let response = app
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
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn viewer_role_cannot_request_a_control_lease() {
        let state = new_state(true, b"viewer-test-session-key").unwrap();
        let (token, claims) = {
            let mut auth = state.auth.lock().await;
            let signer = auth.signer.clone();
            auth.sessions.issue(&signer, Role::Viewer).unwrap()
        };
        state.control.lock().await.ensure_session(claims.session_id);
        let cookie = format!(
            "{SESSION_COOKIE_NAME}={token}; ohmykvm_csrf={}",
            claims.csrf_token
        );
        let app = build_router(state, PathBuf::from("/tmp/ohmykvm-no-console"));
        let response = app
            .oneshot(
                axum::http::Request::builder()
                    .method(axum::http::Method::POST)
                    .uri("/api/v1/control/lease")
                    .header(header::HOST, HOST)
                    .header(header::ORIGIN, ORIGIN)
                    .header(header::COOKIE, cookie)
                    .header("x-csrf-token", claims.csrf_token)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({"connection_id": Uuid::new_v4()}).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn login_rate_limit_ignores_untrusted_forwarded_headers() {
        let state = new_state(true, b"login-rate-test-session-key").unwrap();
        let app = build_router(state, PathBuf::from("/tmp/ohmykvm-no-console"));
        for attempt in 0..LOGIN_RATE_CAPACITY {
            let response = app
                .clone()
                .oneshot(
                    axum::http::Request::builder()
                        .method(axum::http::Method::POST)
                        .uri("/api/v1/auth/login")
                        .header(header::HOST, HOST)
                        .header(header::ORIGIN, ORIGIN)
                        .header("x-forwarded-for", "192.0.2.10")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(
                response.status(),
                StatusCode::NO_CONTENT,
                "attempt {attempt}"
            );
        }
        let response = app
            .clone()
            .oneshot(
                axum::http::Request::builder()
                    .method(axum::http::Method::POST)
                    .uri("/api/v1/auth/login")
                    .header(header::HOST, HOST)
                    .header(header::ORIGIN, ORIGIN)
                    .header("x-forwarded-for", "192.0.2.10")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);

        let response = app
            .oneshot(
                axum::http::Request::builder()
                    .method(axum::http::Method::POST)
                    .uri("/api/v1/auth/login")
                    .header(header::HOST, HOST)
                    .header(header::ORIGIN, ORIGIN)
                    .header("x-forwarded-for", "192.0.2.11")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
    }
}
