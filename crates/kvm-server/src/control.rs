//! The simulator's reports, lease and connection registry change atomically.
//! No network I/O is performed while the caller holds the control lock.
use crate::hid::Hid;
use serde::Deserialize;
use serde_json::{Value, json};
use std::{collections::HashMap, time::Duration};
use tokio::{sync::watch, time::Instant};
use uuid::Uuid;

pub const LEASE_TTL: Duration = Duration::from_millis(2500);
#[cfg(test)]
const SESSION_TTL: Duration = Duration::from_secs(8 * 3600);

#[derive(Default)]
pub struct Control {
    sessions: HashMap<Uuid, Session>,
    connections: HashMap<Uuid, Connection>,
    lease: Option<Lease>,
    hid: Hid,
}

struct Session {
    expires: Instant,
    // Dropping the only sender wakes both MJPEG and WebSocket consumers.
    end: watch::Sender<()>,
}

struct Connection {
    session: Uuid,
    expired: watch::Sender<Option<Uuid>>,
}

struct Lease {
    id: Uuid,
    owner: Uuid,
    deadline: Instant,
    last_seq: u64,
}

#[derive(Deserialize)]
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
    #[cfg(test)]
    pub fn ensure_session(&mut self, id: Uuid) -> Uuid {
        self.ensure_session_until(id, SESSION_TTL)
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
        self.connections.insert(id, Connection { session, expired });
        Some((id, receiver))
    }

    pub fn disconnect(&mut self, id: Uuid) {
        self.connections.remove(&id);
        if self.lease.as_ref().is_some_and(|l| l.owner == id) {
            self.release();
        }
    }

    pub fn expire(&mut self) {
        let now = Instant::now();
        self.sessions.retain(|_, s| s.expires > now);
        self.connections
            .retain(|_, conn| self.sessions.contains_key(&conn.session));
        if let Some(lease) = &self.lease {
            if let Some(owner) = self.connections.get(&lease.owner) {
                if lease.deadline > now {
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
        let id = Uuid::new_v4();
        self.lease = Some(Lease {
            id,
            owner,
            deadline: Instant::now() + LEASE_TTL,
            last_seq: 0,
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
        self.lease = None;
        self.hid.release_all();
    }

    pub fn status(&self) -> (Value, bool) {
        (self.hid.summary(), self.lease.is_some())
    }

    pub fn input(&mut self, owner: Uuid, text: &str) -> Value {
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
            json!({
                "type": kind, "request_id":event.request_id, "seq":event.seq, "lease_id":event.lease_id,
            })
        };
        let reject = |error: &str| {
            let mut result = reply("input_error");
            result["error"] = json!(error);
            result
        };
        if event.version != 1 || event.request_id.is_empty() {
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
        if event.kind == "ping" {
            if !event.payload.as_object().is_some_and(|p| p.is_empty()) {
                return reject("invalid_payload");
            }
            lease.deadline = Instant::now() + LEASE_TTL;
            let mut pong = reply("pong");
            pong["sent_at"] = json!(event.sent_at);
            return pong;
        }
        match self.hid.apply(event.kind, &event.payload) {
            Ok(()) => reply("input_ack"),
            Err(error) => reject(error),
        }
    }
}

#[cfg(test)]
mod tests;
