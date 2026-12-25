//! The simulator's reports, lease and connection registry change atomically.
//! Hardware calls use bounded local IPC. Call mutating operations from a blocking worker.
use crate::hid::Hid;
use kvm_security::RateLimiter;
use serde::Deserialize;
use serde_json::{Value, json};
use std::{collections::HashMap, time::Duration};
use tokio::{sync::watch, time::Instant};
use uuid::Uuid;

const MAX_CONTROL_DURATION: Duration = Duration::from_secs(60 * 60);
const INPUT_IDLE_LIMIT: Duration = Duration::from_secs(5 * 60);
pub const LEASE_TTL: Duration = Duration::from_millis(2500);
#[cfg(test)]
const SESSION_TTL: Duration = Duration::from_secs(8 * 3600);

#[derive(Default)]
pub struct Control {
    sessions: HashMap<Uuid, Session>,
    connections: HashMap<Uuid, Connection>,
    lease: Option<Lease>,
    hid: Hid,
    hardware: bool,
    hid_socket: Option<std::path::PathBuf>,
    client: Option<kvm_agent::hid_client::HidClient>,
    generation: u64,
    device_sequence: u64,
    last_device_failure: Option<Instant>,
}

struct Session {
    expires: Instant,
    // Dropping the only sender wakes both MJPEG and WebSocket consumers.
    end: watch::Sender<()>,
}

struct Connection {
    session: Uuid,
    expired: watch::Sender<Option<Uuid>>,
    started: Instant,
    motion: RateLimiter,
    actions: RateLimiter,
}

impl Connection {
    fn new(session: Uuid, expired: watch::Sender<Option<Uuid>>) -> Self {
        let limit = |burst, rate| {
            RateLimiter::new(std::num::NonZeroU32::new(burst).unwrap(), rate)
                .expect("valid input rate limit")
        };
        Self {
            session,
            expired,
            started: Instant::now(),
            motion: limit(48, 150.0),
            actions: limit(60, 60.0),
        }
    }

    fn allow(&mut self, event: &Input<'_>) -> bool {
        // Use a fixed set of buckets. Pointer motion must never spend the
        // tokens needed for a key transition, a release or a heartbeat.
        let now = self.started.elapsed();
        let bucket = match event.kind {
            "mouse_move" => return self.motion.allow("motion", now),
            "mouse_wheel" => "wheel",
            "key_down" => "press",
            "mouse_button" if event.payload["down"] == true => "press",
            "key_up" => "lift",
            "mouse_button" if event.payload["down"] == false => "lift",
            "release_all" => "release",
            "ping" => "heartbeat",
            _ => "invalid",
        };
        self.actions.allow(bucket, now)
    }
}

struct Lease {
    id: Uuid,
    owner: Uuid,
    deadline: Instant,
    last_seq: u64,
    generation: u64,
    absolute_deadline: Instant,
    idle_deadline: Instant,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Input<'a> {
    version: u8,
    #[serde(rename = "type")]
    kind: &'a str,
    lease_id: Uuid,
    seq: u64,
    request_id: &'a str,
    sent_at: u64,
    payload: Value,
}

impl Control {
    pub fn hardware(path: Option<std::path::PathBuf>) -> Self {
        Self {
            hardware: true,
            hid_socket: path,
            ..Self::default()
        }
    }

    fn prepare_device(&mut self, generation: u64) -> Result<(), &'static str> {
        if !self.hardware {
            return Ok(());
        }
        if self.client.is_none() {
            self.client = self
                .hid_socket
                .as_ref()
                .and_then(|path| kvm_agent::hid_client::HidClient::connect(path).ok());
        }
        if self.client.is_none() {
            self.last_device_failure = Some(Instant::now());
        }
        let result = self
            .client
            .as_mut()
            .ok_or("hid_unavailable")?
            .grant(generation, LEASE_TTL);
        if result.is_err() {
            self.last_device_failure = Some(Instant::now());
            self.client = None;
            return Err("hid_unavailable");
        }
        self.device_sequence = 0;
        Ok(())
    }

    pub fn shutdown(&mut self) {
        self.release();
        self.connections.clear();
        self.sessions.clear();
        self.client = None;
    }

    pub fn hid_capability(&self) -> kvm_protocol::Capability<kvm_protocol::HidCapability> {
        if self.hardware && self.client.is_none() {
            kvm_protocol::Capability::unavailable(
                kvm_protocol::DeviceState::Unknown,
                "hid_not_confirmed",
            )
        } else {
            kvm_protocol::Capability::available(kvm_protocol::HidCapability {
                keyboard: true,
                relative_mouse: true,
                transport: if self.hardware { "unix-hid" } else { "memory" }.into(),
            })
        }
    }

    pub fn ensure_session_until(&mut self, id: Uuid, ttl: Duration) -> Uuid {
        if self.session(id).is_some() {
            return id;
        }
        self.sessions.insert(
            id,
            Session {
                expires: Instant::now() + ttl,
                end: watch::channel(()).0,
            },
        );
        id
    }

    #[cfg(test)]
    pub fn login(&mut self, existing: Option<Uuid>) -> Uuid {
        if let Some(id) = existing
            && self.session(id).is_some()
        {
            return id;
        }
        let id = Uuid::new_v4();
        self.sessions.insert(
            id,
            Session {
                expires: Instant::now() + SESSION_TTL,
                end: watch::channel(()).0,
            },
        );
        id
    }

    pub fn session(&self, id: Uuid) -> Option<watch::Receiver<()>> {
        self.sessions
            .get(&id)
            .filter(|s| s.expires > Instant::now())
            .map(|s| s.end.subscribe())
    }

    #[cfg(test)]
    pub fn logout(&mut self, id: Uuid) {
        self.sessions.remove(&id);
        self.connections.retain(|_, conn| conn.session != id);
        if self
            .lease
            .as_ref()
            .is_some_and(|l| !self.connections.contains_key(&l.owner))
        {
            self.release();
        }
    }

    pub fn connect(&mut self, session: Uuid) -> Option<(Uuid, watch::Receiver<Option<Uuid>>)> {
        self.session(session)?;
        let id = Uuid::new_v4();
        let (expired, receiver) = watch::channel(None);
        self.connections
            .insert(id, Connection::new(session, expired));
        Some((id, receiver))
    }

    pub fn disconnect(&mut self, id: Uuid) {
        self.connections.remove(&id);
        if self.lease.as_ref().is_some_and(|l| l.owner == id) {
            self.release();
        }
    }

    pub fn expire(&mut self) {
        if self.hardware
            && self
                .client
                .as_mut()
                .is_some_and(|client| !client.is_connected())
        {
            self.last_device_failure = Some(Instant::now());
            self.client = None;
            if let Some(lease) = &self.lease
                && let Some(owner) = self.connections.get(&lease.owner)
            {
                owner.expired.send_replace(Some(lease.id));
            }
            self.release();
        }
        let now = Instant::now();
        self.sessions.retain(|_, s| s.expires > now);
        self.connections
            .retain(|_, conn| self.sessions.contains_key(&conn.session));
        if let Some(lease) = &self.lease {
            if let Some(owner) = self.connections.get(&lease.owner) {
                if lease.deadline > now
                    && lease.absolute_deadline > now
                    && lease.idle_deadline > now
                {
                    return;
                }
                owner.expired.send_replace(Some(lease.id));
            }
            self.release();
        }
    }

    pub fn acquire(&mut self, session: Uuid, owner: Uuid) -> Result<Uuid, &'static str> {
        self.expire();
        if !self
            .connections
            .get(&owner)
            .is_some_and(|conn| conn.session == session)
        {
            return Err("connection_not_found");
        }
        if self.lease.is_some() {
            return Err("control_busy");
        }
        self.generation = self.generation.checked_add(1).ok_or("hid_unavailable")?;
        self.prepare_device(self.generation)?;
        let id = Uuid::new_v4();
        self.lease = Some(Lease {
            id,
            owner,
            deadline: Instant::now() + LEASE_TTL,
            last_seq: 0,
            generation: self.generation,
            absolute_deadline: Instant::now() + MAX_CONTROL_DURATION,
            idle_deadline: Instant::now() + INPUT_IDLE_LIMIT,
        });
        Ok(id)
    }

    pub fn relinquish(&mut self, session: Uuid, id: Uuid) -> bool {
        self.expire();
        if self.lease.as_ref().is_some_and(|lease| {
            lease.id == id && self.connections[&lease.owner].session == session
        }) {
            self.release();
            return true;
        }
        false
    }

    fn release(&mut self) {
        if let Some(lease) = self.lease.take()
            && let Some(client) = self.client.as_mut()
            && client.revoke(lease.generation).is_err()
        {
            self.last_device_failure = Some(Instant::now());
            self.client = None;
        }
        self.hid.release_all();
    }

    pub fn status(&self) -> (Value, bool) {
        (self.hid.summary(), self.lease.is_some())
    }

    pub fn device_diagnostics(&self) -> Value {
        json!({
            "source":if self.hardware {"unix_hid_exchange"} else {"simulator"},
            "connected":if self.hardware {Some(self.client.is_some())} else {None},
            "last_exchange_ms":self.client.as_ref().and_then(|client| client.last_exchange_duration()).map(|duration| duration.as_secs_f64() * 1000.0),
            "last_failure":self.last_device_failure.map(|at| json!({"reason":"hid_unavailable","age_ms":at.elapsed().as_millis()})),
        })
    }

    pub fn input(&mut self, owner: Uuid, text: &str) -> Value {
        let began = std::time::Instant::now();
        let event: Input = match serde_json::from_str(text) {
            Ok(event) => event,
            Err(error) => {
                let code = if error.is_data() {
                    "invalid_message"
                } else {
                    "invalid_json"
                };
                return json!({"type":"input_error","error":code});
            }
        };
        let reply = |kind: &str| {
            let mut response = json!({
                "type": kind, "request_id":event.request_id, "seq":event.seq, "lease_id":event.lease_id,
            });
            // This is a local diagnostic only. Keep rejection payloads
            // byte-compatible with protocol v1 clients and expose timing on
            // successful acknowledgements and heartbeats.
            if matches!(kind, "input_ack" | "pong") {
                response["processing_us"] =
                    json!(began.elapsed().as_micros().min(u128::from(u64::MAX)) as u64);
            }
            response
        };
        let reject = |error: &str| {
            let mut result = reply("input_error");
            result["error"] = json!(error);
            result
        };
        if event.version != 1 || event.request_id.trim().is_empty() || event.request_id.len() > 128
        {
            return reject("invalid_message");
        }
        self.expire();
        let Some(lease) = self.lease.as_mut() else {
            return reject("no_lease");
        };
        if lease.id != event.lease_id || lease.owner != owner {
            return reject("lease_invalid");
        }
        if event.seq <= lease.last_seq {
            return reject("sequence_rejected");
        }
        lease.last_seq = event.seq;
        let connection = self
            .connections
            .get_mut(&owner)
            .expect("connected lease owner");
        if !connection.allow(&event) {
            let mut error = reject("rate_limited");
            error["input_type"] = json!(event.kind);
            // A dropped release could strand a held key until the idle limit.
            // Fail closed after checking the lease, owner and sequence above.
            if matches!(event.kind, "key_up" | "release_all")
                || (event.kind == "mouse_button" && event.payload["down"] == false)
            {
                self.release();
                error["lease_revoked"] = json!(true);
            }
            return error;
        }
        if event.kind == "ping" {
            if !event.payload.as_object().is_some_and(|p| p.is_empty()) {
                return reject("invalid_payload");
            }
            if self.hardware {
                self.device_sequence = self.device_sequence.saturating_add(1);
                if !self.client.as_mut().is_some_and(|client| {
                    client
                        .renew(lease.generation, self.device_sequence, LEASE_TTL)
                        .is_ok()
                }) {
                    self.last_device_failure = Some(Instant::now());
                    self.client = None;
                    self.release();
                    return reject("hid_unavailable");
                }
            }
            lease.deadline = Instant::now() + LEASE_TTL;
            let mut pong = reply("pong");
            pong["sent_at"] = json!(event.sent_at);
            return pong;
        }
        let generation = lease.generation;
        let mut updated = self.hid.clone();
        if let Err(error) = updated.apply(event.kind, &event.payload) {
            return reject(error);
        }
        if self.hardware {
            self.device_sequence = self.device_sequence.saturating_add(1);
            if !self.client.as_mut().is_some_and(|client| {
                client
                    .write(generation, self.device_sequence, updated.report())
                    .is_ok()
            }) {
                self.last_device_failure = Some(Instant::now());
                self.client = None;
                self.release();
                return reject("hid_unavailable");
            }
        }
        if let Some(lease) = self.lease.as_mut() {
            lease.idle_deadline = Instant::now() + INPUT_IDLE_LIMIT;
        }
        self.hid = updated;
        reply("input_ack")
    }
}

#[cfg(test)]
mod tests;
