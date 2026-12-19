use axum::body::{Body, Bytes};
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Request, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header, uri::Authority};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Extension, Json, Router};
use control::{Control, LEASE_TTL};
use kvm_security::{
    Role, SESSION_COOKIE_NAME, SessionSigner, SessionStore, SessionStoreError, validate_csrf,
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::convert::Infallible;
use std::net::{IpAddr, SocketAddr};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{Mutex, watch};
use tokio::time::{interval, timeout};
use tower_http::services::ServeDir;
use uuid::Uuid;

mod control;
mod hid;
mod video;

#[derive(Clone)]
struct AppState {
    video: watch::Sender<video::Frame>,
    control: Arc<Mutex<Control>>,
    auth: Arc<Mutex<AuthState>>,
}

struct AuthState {
    signer: SessionSigner,
    sessions: SessionStore,
    dev_mode: bool,
}

#[derive(Clone)]
struct Session {
    id: Uuid,
    ended: watch::Receiver<()>,
}

#[derive(Deserialize)]
struct LeaseRequest {
    connection_id: Uuid,
}

#[derive(Deserialize)]
struct LeaseRelease {
    lease_id: Uuid,
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let address: SocketAddr = std::env::var("OHMYKVM_LISTEN")
        .unwrap_or_else(|_| "127.0.0.1:8787".to_owned())
        .parse()?;
    if !address.ip().is_loopback() {
        return Err("the passwordless simulator only supports loopback addresses".into());
    }
    let dev_mode = std::env::var("OHMYKVM_DEV_MODE").as_deref() == Ok("1");
    let session_key =
        std::env::var("OHMYKVM_SESSION_KEY").map_err(|_| "OHMYKVM_SESSION_KEY is required")?;
    let signer = SessionSigner::new(session_key.as_bytes(), Duration::from_secs(8 * 3600))?;
    let listener = tokio::net::TcpListener::bind(address).await?;
    let state = AppState {
        video: video::start(),
        control: Arc::new(Mutex::new(Control::default())),
        auth: Arc::new(Mutex::new(AuthState {
            signer,
            sessions: SessionStore::default(),
            dev_mode,
        })),
    };
    let dist = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../web/dist");
    if !dist.join("index.html").is_file() {
        eprintln!("Console not built. Run npm --prefix web run build to serve it here.");
    }
    let app = Router::new()
        .route("/api/v1/auth/logout", post(logout))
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
        .route("/api/v1/auth/login", post(login))
        .route(
            "/healthz",
            get(|| async { Json(json!({"mode":"simulator","ok":true})) }),
        )
        .fallback_service(ServeDir::new(dist))
        .layer(middleware::from_fn(local_only))
        .with_state(state.clone());

    // Expiration must run even when no client sends anything, or a send stalls.
    let control = state.control;
    let watchdog = tokio::spawn(watch_deadlines(control.clone()));
    println!(
        "ohmykvm simulator listening on http://{}",
        listener.local_addr()?
    );
    axum::serve(listener, app)
        .with_graceful_shutdown(async move {
            let _ = tokio::signal::ctrl_c().await;
            // Drop the notification senders so streaming responses can finish.
            *control.lock().await = Control::default();
        })
        .await?;
    watchdog.abort();
    Ok(())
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

async fn local_only(request: Request, next: Next) -> Response {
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
    if !local || (check_origin && !origin.is_some_and(|o| o == format!("http://{host}").as_str())) {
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

async fn login(State(state): State<AppState>, _headers: HeaderMap) -> Response {
    let mut auth = state.auth.lock().await;
    if !auth.dev_mode {
        return error(StatusCode::SERVICE_UNAVAILABLE, "initialization_required");
    }
    let signer = auth.signer.clone();
    let Ok((token, claims)) = auth.sessions.issue(&signer, Role::Operator) else {
        return error(StatusCode::INTERNAL_SERVER_ERROR, "session_issue_failed");
    };
    state.control.lock().await.ensure_session(claims.session_id);
    let cookie = auth.signer.cookie_header_secure(&token, false);
    let csrf = format!(
        "ohmykvm_csrf={}; Path=/; SameSite=Strict",
        claims.csrf_token
    );
    let mut headers = HeaderMap::new();
    headers.append(
        header::SET_COOKIE,
        HeaderValue::from_str(&cookie).expect("signed cookie is a valid header value"),
    );
    headers.append(
        header::SET_COOKIE,
        HeaderValue::from_str(&csrf).expect("CSRF cookie is a valid header value"),
    );
    (StatusCode::NO_CONTENT, headers).into_response()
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
    // Do not hold the auth mutex while running the downstream handler. Logout
    // needs to acquire it again to revoke this session.
    drop(auth);
    let Some(ended) = state.control.lock().await.session(session_id) else {
        return unauthorized();
    };
    request.extensions_mut().insert(Session {
        id: session_id,
        ended,
    });
    next.run(request).await
}

async fn logout(
    State(state): State<AppState>,
    Extension(session): Extension<Session>,
) -> impl IntoResponse {
    let mut auth = state.auth.lock().await;
    auth.sessions.revoke(session.id, now_seconds());
    state.control.lock().await.logout(session.id);
    let mut headers = HeaderMap::new();
    headers.append(
        header::SET_COOKIE,
        HeaderValue::from_static(auth.signer.clear_cookie_header()),
    );
    headers.append(
        header::SET_COOKIE,
        HeaderValue::from_static("ohmykvm_csrf=; Path=/; SameSite=Strict; Max-Age=0"),
    );
    (StatusCode::NO_CONTENT, headers)
}

fn now_seconds() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

async fn status(State(state): State<AppState>) -> impl IntoResponse {
    let (hid, active) = state.control.lock().await.status();
    Json(json!({
        "mode": "simulator",
        "video": {"source": "generated", "seq": state.video.borrow().seq, "width": video::WIDTH, "height": video::HEIGHT, "fps": video::FPS, "viewers": state.video.receiver_count()},
        "hid": hid,
        "lease": {"active":active, "ttl_ms":LEASE_TTL.as_millis()},
    }))
}

async fn capabilities() -> impl IntoResponse {
    Json(json!({
        "mode": "simulator",
        "video": {"transport": "mjpeg", "formats": [{"pixel_format": "MJPG", "width": video::WIDTH, "height": video::HEIGHT, "fps": video::FPS}]},
        "audio": {"available": false, "reason": "simulator"},
        "hid": {"keyboard": true, "relative_mouse": true, "transport": "memory"},
        "power": {"available": false}
    }))
}

async fn acquire_lease(
    State(state): State<AppState>,
    Extension(session): Extension<Session>,
    Json(request): Json<LeaseRequest>,
) -> Response {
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
) -> impl IntoResponse {
    upgrade
        .max_message_size(4096)
        .on_upgrade(move |socket| control_socket(socket, state, session))
}

async fn control_socket(mut socket: WebSocket, state: AppState, session: Session) {
    let Some((id, mut expired)) = state.control.lock().await.connect(session.id) else {
        return;
    };
    let ready = json!({"type":"ready","connection_id":id});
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
                    Some(Ok(Message::Text(text))) => state.control.lock().await.input(id, &text),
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
    let mut receiver = state.video.subscribe();
    let stream = async_stream::stream! {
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
