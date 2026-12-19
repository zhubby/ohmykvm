//! Security primitives shared by the KVM service and its agents.
//!
//! This crate intentionally has no HTTP framework dependency.  Adapters can
//! map these small, testable primitives to Axum, another web framework, or a
//! local IPC transport without duplicating the security policy.

use argon2::{
    Argon2,
    password_hash::{
        Error as PasswordHashError, PasswordHasher as _, PasswordVerifier as _, phc::PasswordHash,
    },
};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use hmac::{Hmac, Mac};
use rand::RngCore;
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use std::{
    collections::HashMap,
    num::NonZeroU32,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use thiserror::Error;
use uuid::Uuid;

type HmacSha256 = Hmac<Sha256>;

/// The cookie name used by the service for browser sessions.
pub const SESSION_COOKIE_NAME: &str = "ohmykvm_session";

/// Errors returned by password and session operations.
#[derive(Debug, Error, Eq, PartialEq)]
pub enum SecurityError {
    #[error("password hashing failed: {0}")]
    PasswordHash(String),
    #[error("invalid session token")]
    InvalidSession,
    #[error("session token has expired")]
    SessionExpired,
    #[error("session signing key must be at least 16 bytes")]
    WeakSigningKey,
    #[error("session lifetime must be greater than zero")]
    InvalidSessionTtl,
    #[error("clock is before the Unix epoch")]
    Clock,
}

/// Hashes and verifies passwords with Argon2id's PHC format.
#[derive(Clone, Copy, Debug, Default)]
pub struct Passwords;

impl Passwords {
    /// Check an encoded Argon2id record without running password verification.
    pub fn is_argon2id_hash(encoded: &str) -> bool {
        let Ok(parsed) = PasswordHash::new(encoded) else {
            return false;
        };
        parsed.algorithm.as_str() == "argon2id"
            && parsed.salt.is_some()
            && parsed.hash.is_some()
            && parsed
                .version
                .is_none_or(|version| version == 16 || version == 19)
            && argon2::Params::try_from(&parsed).is_ok()
    }

    /// Hash a password using a fresh cryptographically random salt.
    pub fn hash(password: impl AsRef<[u8]>) -> Result<String, SecurityError> {
        Argon2::default()
            .hash_password(password.as_ref())
            .map(|hash| hash.to_string())
            .map_err(|error: PasswordHashError| SecurityError::PasswordHash(error.to_string()))
    }

    /// Verify a password against an Argon2 PHC string.
    pub fn verify(password: impl AsRef<[u8]>, encoded: &str) -> Result<bool, SecurityError> {
        let parsed = PasswordHash::new(encoded)
            .map_err(|error| SecurityError::PasswordHash(error.to_string()))?;
        match Argon2::default().verify_password(password.as_ref(), &parsed) {
            Ok(()) => Ok(true),
            Err(PasswordHashError::PasswordInvalid) => Ok(false),
            Err(error) => Err(SecurityError::PasswordHash(error.to_string())),
        }
    }
}

/// Signed, stateless browser-session claims.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct SessionClaims {
    pub session_id: Uuid,
    /// Unix timestamp in seconds at which this token was issued.
    pub issued_at: u64,
    /// Unix timestamp in seconds after which this token is rejected.
    pub expires_at: u64,
    /// Double-submit CSRF value associated with this session.
    pub csrf_token: String,
}

impl SessionClaims {
    pub fn is_expired(&self, now: u64) -> bool {
        now >= self.expires_at
    }
}

/// HMAC signed session token issuer/verifier.
#[derive(Clone)]
pub struct SessionSigner {
    key: Vec<u8>,
    ttl: Duration,
}

impl SessionSigner {
    /// Construct a signer. Keys shorter than 128 bits are rejected.
    pub fn new(key: impl AsRef<[u8]>, ttl: Duration) -> Result<Self, SecurityError> {
        if key.as_ref().len() < 16 {
            return Err(SecurityError::WeakSigningKey);
        }
        if ttl.as_secs() == 0 {
            return Err(SecurityError::InvalidSessionTtl);
        }
        Ok(Self {
            key: key.as_ref().to_vec(),
            ttl,
        })
    }

    /// Generate and sign a fresh session token at the current system time.
    pub fn issue(&self) -> Result<(String, SessionClaims), SecurityError> {
        self.issue_at(unix_now()?)
    }

    /// Generate and sign a token at an explicit timestamp for deterministic tests.
    pub fn issue_at(&self, now: u64) -> Result<(String, SessionClaims), SecurityError> {
        let mut csrf = [0_u8; 32];
        rand::rng().fill_bytes(&mut csrf);
        let claims = SessionClaims {
            session_id: Uuid::new_v4(),
            issued_at: now,
            expires_at: now.saturating_add(self.ttl.as_secs()),
            csrf_token: URL_SAFE_NO_PAD.encode(csrf),
        };
        Ok((self.sign(&claims)?, claims))
    }

    /// Verify signature and expiry at the current system time.
    pub fn verify(&self, token: &str) -> Result<SessionClaims, SecurityError> {
        self.verify_at(token, unix_now()?)
    }

    /// Verify signature and expiry at an explicit timestamp for deterministic tests.
    pub fn verify_at(&self, token: &str, now: u64) -> Result<SessionClaims, SecurityError> {
        let Some((payload, signature)) = token.rsplit_once('.') else {
            return Err(SecurityError::InvalidSession);
        };
        let expected = self.mac(payload.as_bytes())?;
        let provided = URL_SAFE_NO_PAD
            .decode(signature)
            .map_err(|_| SecurityError::InvalidSession)?;
        if !constant_time_equal(&expected, &provided) {
            return Err(SecurityError::InvalidSession);
        }
        let bytes = URL_SAFE_NO_PAD
            .decode(payload)
            .map_err(|_| SecurityError::InvalidSession)?;
        let claims: SessionClaims =
            serde_json::from_slice(&bytes).map_err(|_| SecurityError::InvalidSession)?;
        if claims.issued_at > now {
            return Err(SecurityError::InvalidSession);
        }
        if claims.is_expired(now) {
            return Err(SecurityError::SessionExpired);
        }
        Ok(claims)
    }

    /// Build a restrictive browser cookie header for a token.
    ///
    /// This helper leaves `Secure` off for the loopback HTTP simulator. Use
    /// [`Self::cookie_header_secure`] for a production TLS endpoint.
    pub fn cookie_header(&self, token: &str) -> String {
        self.cookie_header_secure(token, false)
    }

    /// Build a browser cookie header, optionally requiring HTTPS transport.
    pub fn cookie_header_secure(&self, token: &str, secure: bool) -> String {
        let secure_attribute = if secure { "; Secure" } else { "" };
        format!(
            "{SESSION_COOKIE_NAME}={token}; Path=/; HttpOnly; SameSite=Strict; Max-Age={}{}",
            self.ttl.as_secs(),
            secure_attribute
        )
    }

    /// Build a deletion cookie header.
    pub fn clear_cookie_header(&self) -> &'static str {
        "ohmykvm_session=; Path=/; HttpOnly; SameSite=Strict; Max-Age=0"
    }

    fn sign(&self, claims: &SessionClaims) -> Result<String, SecurityError> {
        let payload = URL_SAFE_NO_PAD
            .encode(serde_json::to_vec(claims).map_err(|_| SecurityError::InvalidSession)?);
        let signature = URL_SAFE_NO_PAD.encode(self.mac(payload.as_bytes())?);
        Ok(format!("{payload}.{signature}"))
    }

    fn mac(&self, payload: &[u8]) -> Result<Vec<u8>, SecurityError> {
        let mut mac =
            HmacSha256::new_from_slice(&self.key).map_err(|_| SecurityError::WeakSigningKey)?;
        mac.update(payload);
        Ok(mac.finalize().into_bytes().to_vec())
    }
}

fn unix_now() -> Result<u64, SecurityError> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .map_err(|_| SecurityError::Clock)
}

/// A server-side session record. The signed cookie remains stateless for
/// transport, while this record provides revocation and role lookup.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct StoredSession {
    pub claims: SessionClaims,
    pub role: Role,
    /// Durable account identity. Legacy snapshots did not include this field.
    #[serde(default)]
    pub user_id: Option<String>,
    #[serde(default)]
    pub revoked_at: Option<u64>,
}

/// Revocable session registry with JSON snapshots for durable persistence.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct SessionStore {
    sessions: HashMap<Uuid, StoredSession>,
}

#[derive(Debug, Error)]
pub enum SessionStoreError {
    #[error(transparent)]
    Security(#[from] SecurityError),
    #[error("session is not present in the session store")]
    NotFound,
    #[error("session was revoked")]
    Revoked,
    #[error("session snapshot is invalid")]
    Snapshot(#[source] serde_json::Error),
}

impl SessionStore {
    /// Issue a token, register its claims, and assign the supplied role.
    pub fn issue(
        &mut self,
        signer: &SessionSigner,
        role: Role,
    ) -> Result<(String, SessionClaims), SecurityError> {
        self.issue_at(signer, role, unix_now()?)
    }

    /// Deterministic variant of [`Self::issue`] for tests and controlled clocks.
    pub fn issue_at(
        &mut self,
        signer: &SessionSigner,
        role: Role,
        now: u64,
    ) -> Result<(String, SessionClaims), SecurityError> {
        let (token, claims) = signer.issue_at(now)?;
        self.sessions.insert(
            claims.session_id,
            StoredSession {
                claims: claims.clone(),
                role,
                user_id: None,
                revoked_at: None,
            },
        );
        Ok((token, claims))
    }

    /// Verify a token and require a matching, non-revoked server-side record.
    pub fn validate(
        &self,
        signer: &SessionSigner,
        token: &str,
    ) -> Result<StoredSession, SessionStoreError> {
        self.validate_at(signer, token, unix_now()?)
    }

    /// Deterministic variant of [`Self::validate`].
    pub fn validate_at(
        &self,
        signer: &SessionSigner,
        token: &str,
        now: u64,
    ) -> Result<StoredSession, SessionStoreError> {
        let session = self.validate_for_logout_at(signer, token, now)?;
        if session.revoked_at.is_some() {
            return Err(SessionStoreError::Revoked);
        }
        Ok(session)
    }

    /// Validate identity for idempotent logout, allowing a previously revoked
    /// record to finish a failed durable revocation. Never use for authorization.
    pub fn validate_for_logout(
        &self,
        signer: &SessionSigner,
        token: &str,
    ) -> Result<StoredSession, SessionStoreError> {
        self.validate_for_logout_at(signer, token, unix_now()?)
    }

    fn validate_for_logout_at(
        &self,
        signer: &SessionSigner,
        token: &str,
        now: u64,
    ) -> Result<StoredSession, SessionStoreError> {
        let claims = signer.verify_at(token, now)?;
        let session = self
            .sessions
            .get(&claims.session_id)
            .ok_or(SessionStoreError::NotFound)?;
        if session.claims != claims {
            return Err(SessionStoreError::NotFound);
        }
        Ok(session.clone())
    }

    /// Revoke a session by ID. Repeated revocation is idempotent.
    pub fn revoke(&mut self, session_id: Uuid, now: u64) -> bool {
        let Some(session) = self.sessions.get_mut(&session_id) else {
            return false;
        };
        session.revoked_at.get_or_insert(now);
        true
    }

    /// Associate a freshly issued record with its authenticated account.
    pub fn set_user(&mut self, session_id: Uuid, user_id: impl Into<String>) -> bool {
        let user_id = user_id.into();
        let Some(session) = self.sessions.get_mut(&session_id) else {
            return false;
        };
        if user_id.is_empty()
            || session.revoked_at.is_some()
            || session
                .user_id
                .as_ref()
                .is_some_and(|existing| existing != &user_id)
        {
            return false;
        }
        session.user_id = Some(user_id);
        true
    }

    /// Revoke every active session attributed to an account.
    pub fn revoke_user(&mut self, user_id: &str, now: u64) -> Vec<Uuid> {
        self.revoke_matching(now, |session| session.user_id.as_deref() == Some(user_id))
    }

    /// Revoke legacy sessions with no account attribution during sensitive
    /// account changes, when their ownership cannot be established safely.
    pub fn revoke_unattributed(&mut self, now: u64) -> Vec<Uuid> {
        self.revoke_matching(now, |session| session.user_id.is_none())
    }

    fn revoke_matching(&mut self, now: u64, matches: impl Fn(&StoredSession) -> bool) -> Vec<Uuid> {
        let mut revoked = Vec::new();
        for (id, session) in &mut self.sessions {
            if session.revoked_at.is_none() && matches(session) {
                session.revoked_at = Some(now);
                revoked.push(*id);
            }
        }
        revoked.sort_unstable();
        revoked
    }

    /// Remove expired records and return the number removed.
    pub fn purge_expired(&mut self, now: u64) -> usize {
        let before = self.sessions.len();
        self.sessions
            .retain(|_, session| !session.claims.is_expired(now));
        before - self.sessions.len()
    }

    pub fn len(&self) -> usize {
        self.sessions.len()
    }

    pub fn is_empty(&self) -> bool {
        self.sessions.is_empty()
    }

    /// Serialize a snapshot for an atomic file/database update.
    pub fn snapshot(&self) -> Result<String, SessionStoreError> {
        serde_json::to_string(self).map_err(SessionStoreError::Snapshot)
    }

    /// Restore a previously serialized snapshot.
    pub fn from_snapshot(snapshot: &str) -> Result<Self, SessionStoreError> {
        serde_json::from_str(snapshot).map_err(SessionStoreError::Snapshot)
    }
}

fn constant_time_equal(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    let mut difference = 0_u8;
    for (&a, &b) in left.iter().zip(right) {
        difference |= a ^ b;
    }
    difference == 0
}

/// Request methods that need same-origin protection.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RequestMethod {
    Get,
    Head,
    Options,
    Post,
    Put,
    Patch,
    Delete,
    Other,
}

impl RequestMethod {
    fn is_safe(self) -> bool {
        matches!(self, Self::Get | Self::Head | Self::Options)
    }
}

#[derive(Debug, Error, Eq, PartialEq)]
pub enum OriginError {
    #[error("missing origin on a state-changing request")]
    Missing,
    #[error("origin does not match the expected origin")]
    Mismatch,
}

/// Enforce same-origin policy for mutations and WebSocket upgrades.
///
/// Safe requests may omit `Origin`. Mutations and WebSocket handshakes must
/// carry an exact origin match. The expected value should be configured from
/// the externally visible scheme, host, and port rather than user input.
pub fn validate_origin(
    method: RequestMethod,
    origin: Option<&str>,
    expected: &str,
    websocket: bool,
) -> Result<(), OriginError> {
    if (websocket || !method.is_safe()) && origin.is_none() {
        return Err(OriginError::Missing);
    }
    if let Some(origin) = origin
        && origin != expected
    {
        return Err(OriginError::Mismatch);
    }
    Ok(())
}

/// Verify a double-submit CSRF value in constant time.
pub fn validate_csrf(expected: &str, supplied: Option<&str>) -> Result<(), OriginError> {
    let Some(supplied) = supplied else {
        return Err(OriginError::Missing);
    };
    if expected.is_empty() || supplied.is_empty() {
        return Err(OriginError::Mismatch);
    }
    if constant_time_equal(expected.as_bytes(), supplied.as_bytes()) {
        Ok(())
    } else {
        Err(OriginError::Mismatch)
    }
}

/// Coarse-grained service role. The most privileged role includes all lower
/// permissions.
#[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    Viewer,
    Operator,
    Admin,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Permission {
    View,
    Control,
    Configure,
    Audit,
}

impl Role {
    pub fn allows(self, permission: Permission) -> bool {
        match self {
            Self::Viewer => matches!(permission, Permission::View),
            Self::Operator => matches!(permission, Permission::View | Permission::Control),
            Self::Admin => true,
        }
    }

    pub fn authorize(self, permission: Permission) -> Result<(), AuthorizationError> {
        self.allows(permission)
            .then_some(())
            .ok_or(AuthorizationError::Forbidden)
    }
}

#[derive(Debug, Error, Eq, PartialEq)]
pub enum AuthorizationError {
    #[error("role is not allowed to perform this operation")]
    Forbidden,
}

#[derive(Debug, Error, Eq, PartialEq)]
pub enum RateLimitError {
    #[error("refill rate must be a finite positive number")]
    InvalidRefillRate,
}

#[derive(Clone, Debug)]
struct Bucket {
    tokens: f64,
    updated_at: Duration,
}

/// In-memory token-bucket limiter. A key identifies a user, session, or IP.
#[derive(Clone, Debug)]
pub struct RateLimiter {
    capacity: f64,
    refill_per_second: f64,
    buckets: HashMap<String, Bucket>,
}

impl RateLimiter {
    pub fn new(capacity: NonZeroU32, refill_per_second: f64) -> Result<Self, RateLimitError> {
        if !refill_per_second.is_finite() || refill_per_second <= 0.0 {
            return Err(RateLimitError::InvalidRefillRate);
        }
        Ok(Self {
            capacity: f64::from(capacity.get()),
            refill_per_second,
            buckets: HashMap::new(),
        })
    }

    /// Consume one token using monotonic elapsed time supplied by the caller.
    pub fn allow(&mut self, key: impl Into<String>, now: Duration) -> bool {
        let key = key.into();
        let bucket = self.buckets.entry(key).or_insert(Bucket {
            tokens: self.capacity,
            updated_at: now,
        });
        let elapsed = now.saturating_sub(bucket.updated_at).as_secs_f64();
        bucket.tokens = (bucket.tokens + elapsed * self.refill_per_second).min(self.capacity);
        bucket.updated_at = now;
        if bucket.tokens < 1.0 {
            return false;
        }
        bucket.tokens -= 1.0;
        true
    }

    pub fn clear(&mut self) {
        self.buckets.clear();
    }

    pub fn tracked_keys(&self) -> usize {
        self.buckets.len()
    }
}

/// Structured audit record. Details are redacted before persistence or logging.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct AuditEvent {
    pub at: u64,
    pub actor: String,
    pub action: String,
    pub outcome: String,
    #[serde(default)]
    pub details: HashMap<String, String>,
}

impl AuditEvent {
    pub fn new(
        at: u64,
        actor: impl Into<String>,
        action: impl Into<String>,
        outcome: impl Into<String>,
    ) -> Self {
        Self {
            at,
            actor: actor.into(),
            action: action.into(),
            outcome: outcome.into(),
            details: HashMap::new(),
        }
    }

    /// Add a detail. Sensitive keys are replaced by `[redacted]` immediately.
    pub fn detail(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        let key = key.into();
        let value = value.into();
        self.details.insert(
            key.clone(),
            if is_sensitive_key(&key) {
                "[redacted]".to_owned()
            } else {
                value
            },
        );
        self
    }

    /// Return a copy with all sensitive fields redacted, including records
    /// assembled by deserialization or by callers that inserted details.
    pub fn redacted(&self) -> Self {
        let mut event = self.clone();
        for (key, value) in &mut event.details {
            if is_sensitive_key(key) {
                *value = "[redacted]".to_owned();
            }
        }
        event
    }
}

fn is_sensitive_key(key: &str) -> bool {
    let normalized = key.to_ascii_lowercase().replace(['-', '_'], "");
    [
        "password",
        "passwd",
        "secret",
        "token",
        "cookie",
        "authorization",
        "credential",
        "csrf",
    ]
    .iter()
    .any(|needle| normalized.contains(needle))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn argon2_hash_verifies_and_uses_salt() {
        let first = Passwords::hash("correct horse battery staple").unwrap();
        let second = Passwords::hash("correct horse battery staple").unwrap();
        assert_ne!(first, second);
        assert!(Passwords::verify("correct horse battery staple", &first).unwrap());
        assert!(!Passwords::verify("wrong", &first).unwrap());
    }

    #[test]
    fn session_tokens_are_signed_and_expire() {
        assert!(matches!(
            SessionSigner::new([7_u8; 32], Duration::from_millis(500)),
            Err(SecurityError::InvalidSessionTtl)
        ));
        let signer = SessionSigner::new([7_u8; 32], Duration::from_secs(60)).unwrap();
        let (token, claims) = signer.issue_at(100).unwrap();
        assert_eq!(signer.verify_at(&token, 159).unwrap(), claims);
        assert_eq!(
            signer.verify_at(&token, 160),
            Err(SecurityError::SessionExpired)
        );
        let mut tampered = token.clone();
        tampered.push('x');
        assert_eq!(
            signer.verify_at(&tampered, 100),
            Err(SecurityError::InvalidSession)
        );
        assert!(signer.cookie_header(&token).contains("HttpOnly"));
        assert!(signer.cookie_header_secure(&token, true).contains("Secure"));
    }

    #[test]
    fn session_store_supports_roles_revocation_and_snapshots() {
        let signer = SessionSigner::new([3_u8; 32], Duration::from_secs(60)).unwrap();
        let mut store = SessionStore::default();
        let (token, claims) = store.issue_at(&signer, Role::Operator, 100).unwrap();
        assert_eq!(store.len(), 1);
        assert_eq!(
            store.validate_at(&signer, &token, 120).unwrap().role,
            Role::Operator
        );
        let snapshot = store.snapshot().unwrap();
        let restored = SessionStore::from_snapshot(&snapshot).unwrap();
        assert_eq!(
            restored.validate_at(&signer, &token, 120).unwrap().claims,
            claims
        );
        assert!(store.revoke(claims.session_id, 125));
        assert!(matches!(
            store.validate_at(&signer, &token, 124),
            Err(SessionStoreError::Revoked)
        ));
        assert!(matches!(
            store.validate_at(&signer, &token, 125),
            Err(SessionStoreError::Revoked)
        ));
        assert_eq!(store.purge_expired(160), 1);
        assert!(store.is_empty());
    }

    #[test]
    fn account_attribution_revokes_only_selected_sessions_and_persists() {
        let signer = SessionSigner::new([9_u8; 32], Duration::from_secs(60)).unwrap();
        let mut store = SessionStore::default();
        let (first_token, first) = store.issue_at(&signer, Role::Operator, 100).unwrap();
        let (second_token, second) = store.issue_at(&signer, Role::Viewer, 100).unwrap();
        let (legacy_token, legacy) = store.issue_at(&signer, Role::Admin, 100).unwrap();
        assert!(store.set_user(first.session_id, "first"));
        assert!(store.set_user(first.session_id, "first"));
        assert!(!store.set_user(first.session_id, "second"));
        assert!(store.set_user(second.session_id, "second"));
        assert!(!store.set_user(Uuid::new_v4(), "missing"));
        assert!(!store.set_user(legacy.session_id, ""));
        assert_eq!(store.revoke_user("first", 101), vec![first.session_id]);
        assert!(store.revoke_user("first", 102).is_empty());
        assert!(!store.set_user(first.session_id, "first"));
        let mut restored = SessionStore::from_snapshot(&store.snapshot().unwrap()).unwrap();
        assert!(matches!(
            restored.validate_at(&signer, &first_token, 102),
            Err(SessionStoreError::Revoked)
        ));
        assert_eq!(
            restored
                .validate_at(&signer, &second_token, 102)
                .unwrap()
                .user_id
                .as_deref(),
            Some("second")
        );
        assert!(restored.validate_at(&signer, &legacy_token, 102).is_ok());
        assert_eq!(restored.revoke_unattributed(103), vec![legacy.session_id]);
        assert!(restored.revoke_unattributed(104).is_empty());
        assert!(matches!(
            restored.validate_at(&signer, &legacy_token, 104),
            Err(SessionStoreError::Revoked)
        ));
    }

    #[test]
    fn snapshots_without_user_id_remain_readable_and_can_be_revoked() {
        let signer = SessionSigner::new([8_u8; 32], Duration::from_secs(60)).unwrap();
        let mut store = SessionStore::default();
        let (token, claims) = store.issue_at(&signer, Role::Admin, 100).unwrap();
        let mut document: serde_json::Value =
            serde_json::from_str(&store.snapshot().unwrap()).unwrap();
        document["sessions"][claims.session_id.to_string()]
            .as_object_mut()
            .unwrap()
            .remove("user_id");
        let mut legacy =
            SessionStore::from_snapshot(&serde_json::to_string(&document).unwrap()).unwrap();
        assert!(
            legacy
                .validate_at(&signer, &token, 101)
                .unwrap()
                .user_id
                .is_none()
        );
        assert_eq!(legacy.revoke_unattributed(102), vec![claims.session_id]);
        assert!(matches!(
            legacy.validate_at(&signer, &token, 103),
            Err(SessionStoreError::Revoked)
        ));
    }

    #[test]
    fn encoded_argon2id_validation_rejects_other_algorithms_and_incomplete_records() {
        let hash = Passwords::hash("validation test password").unwrap();
        assert!(Passwords::is_argon2id_hash(&hash));
        assert!(!Passwords::is_argon2id_hash(
            &hash.replace("argon2id", "argon2i")
        ));
        assert!(!Passwords::is_argon2id_hash(&hash.replace("v=19", "v=99")));
        assert!(!Passwords::is_argon2id_hash("$argon2id$"));
        assert!(!Passwords::is_argon2id_hash("plain password"));
    }

    #[test]
    fn origin_requires_exact_match_for_mutations_and_websockets() {
        assert!(validate_origin(RequestMethod::Get, None, "http://localhost", false).is_ok());
        assert_eq!(
            validate_origin(RequestMethod::Post, None, "http://localhost", false),
            Err(OriginError::Missing)
        );
        assert_eq!(
            validate_origin(
                RequestMethod::Post,
                Some("http://evil"),
                "http://localhost",
                false
            ),
            Err(OriginError::Mismatch)
        );
        assert!(
            validate_origin(
                RequestMethod::Get,
                Some("http://localhost"),
                "http://localhost",
                true
            )
            .is_ok()
        );
        assert!(validate_csrf("csrf", Some("csrf")).is_ok());
        assert_eq!(validate_csrf("", Some("")), Err(OriginError::Mismatch));
        assert_eq!(validate_csrf("csrf", None), Err(OriginError::Missing));
    }

    #[test]
    fn roles_and_rate_limits_are_enforced() {
        assert!(Role::Viewer.allows(Permission::View));
        assert!(!Role::Viewer.allows(Permission::Control));
        assert!(Role::Operator.authorize(Permission::Control).is_ok());
        assert!(matches!(
            RateLimiter::new(NonZeroU32::new(2).unwrap(), 0.0),
            Err(RateLimitError::InvalidRefillRate)
        ));
        let mut limiter = RateLimiter::new(NonZeroU32::new(2).unwrap(), 1.0).unwrap();
        assert!(limiter.allow("ip", Duration::ZERO));
        assert!(limiter.allow("ip", Duration::ZERO));
        assert!(!limiter.allow("ip", Duration::ZERO));
        assert!(limiter.allow("ip", Duration::from_secs(1)));
    }

    #[test]
    fn audit_details_redact_secrets() {
        let event = AuditEvent::new(1, "session:123", "login", "ok")
            .detail("password", "hunter2")
            .detail("remote_addr", "127.0.0.1");
        assert_eq!(event.details["password"], "[redacted]");
        assert_eq!(event.redacted().details["remote_addr"], "127.0.0.1");
        let parsed: AuditEvent = serde_json::from_str(
            r#"{"at":1,"actor":"a","action":"x","outcome":"ok","details":{"token":"abc"}}"#,
        )
        .unwrap();
        assert_eq!(parsed.redacted().details["token"], "[redacted]");
    }
}
