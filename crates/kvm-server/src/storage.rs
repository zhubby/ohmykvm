//! SQLite persistence for credentials, revocable sessions, and redacted audit.
//!
//! Input state and control leases are intentionally absent from this database.

use kvm_security::{AuditEvent, Role, SessionStore};
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use std::{fs::OpenOptions, io, path::Path, time::Duration};
use uuid::Uuid;

pub type Error = Box<dyn std::error::Error + Send + Sync>;
type Result<T> = std::result::Result<T, Error>;

const SCHEMA_VERSION: u32 = 1;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct User {
    pub id: String,
    pub username: String,
    pub password_hash: String,
    pub role: Role,
}

pub struct Database {
    connection: Connection,
}

impl Database {
    /// Open a local database. Its parent directory must already exist.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        let mut options = OpenOptions::new();
        options.read(true).write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        match options.open(path) {
            Ok(file) => drop(file),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error.into()),
        }
        Self::prepare(Connection::open(path)?)
    }

    pub fn memory() -> Result<Self> {
        Self::prepare(Connection::open_in_memory()?)
    }

    fn prepare(mut connection: Connection) -> Result<Self> {
        connection.busy_timeout(Duration::from_secs(5))?;
        connection.pragma_update(None, "foreign_keys", "ON")?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let version: u32 =
            transaction.pragma_query_value(None, "user_version", |row| row.get(0))?;
        if version > SCHEMA_VERSION {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "database schema is newer than this server",
            )
            .into());
        }
        if version == 0 {
            transaction.execute_batch(
                "CREATE TABLE users (
                    id TEXT PRIMARY KEY NOT NULL,
                    username TEXT UNIQUE NOT NULL,
                    password_hash TEXT NOT NULL,
                    role TEXT NOT NULL CHECK(role IN ('viewer', 'operator', 'admin'))
                 );
                 CREATE TABLE sessions (
                    id INTEGER PRIMARY KEY CHECK(id = 1),
                    snapshot TEXT NOT NULL
                 );
                 CREATE TABLE configuration (
                    id INTEGER PRIMARY KEY CHECK(id = 1),
                    version INTEGER NOT NULL CHECK(version > 0)
                 );
                 INSERT INTO configuration(id, version) VALUES (1, 1);
                 CREATE TABLE audit (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    event TEXT NOT NULL
                 );",
            )?;
            transaction.pragma_update(None, "user_version", SCHEMA_VERSION)?;
        }
        transaction.commit()?;
        Ok(Self { connection })
    }

    pub fn is_initialized(&self) -> Result<bool> {
        Ok(self
            .connection
            .query_row("SELECT EXISTS(SELECT 1 FROM users)", [], |row| row.get(0))?)
    }

    /// Atomically create the first administrator and its audit record.
    pub fn initialize_admin(&self, username: &str, password_hash: &str, now: u64) -> Result<()> {
        if username.is_empty() || username.len() > 128 || username.trim() != username {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "invalid username").into());
        }
        if !password_hash.starts_with("$argon2id$") {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "an Argon2id password hash is required",
            )
            .into());
        }
        let transaction =
            Transaction::new_unchecked(&self.connection, TransactionBehavior::Immediate)?;
        let initialized: bool =
            transaction.query_row("SELECT EXISTS(SELECT 1 FROM users)", [], |row| row.get(0))?;
        if initialized {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "administrator is already initialized",
            )
            .into());
        }
        let id = Uuid::new_v4().to_string();
        transaction.execute(
            "INSERT INTO users (id, username, password_hash, role) VALUES (?1, ?2, ?3, 'admin')",
            params![id, username, password_hash],
        )?;
        let event = AuditEvent::new(now, id, "initialize_admin", "success");
        insert_audit(&transaction, &event)?;
        transaction.commit()?;
        Ok(())
    }

    pub fn user(&self, username: &str) -> Result<Option<User>> {
        let row = self
            .connection
            .query_row(
                "SELECT id, username, password_hash, role FROM users WHERE username = ?1",
                [username],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                    ))
                },
            )
            .optional()?;
        row.map(|(id, username, password_hash, role)| {
            let role = match role.as_str() {
                "viewer" => Role::Viewer,
                "operator" => Role::Operator,
                "admin" => Role::Admin,
                _ => {
                    return Err(
                        io::Error::new(io::ErrorKind::InvalidData, "invalid stored role").into(),
                    );
                }
            };
            Ok(User {
                id,
                username,
                password_hash,
                role,
            })
        })
        .transpose()
    }

    pub fn sessions(&self) -> Result<SessionStore> {
        let snapshot: Option<String> = self
            .connection
            .query_row("SELECT snapshot FROM sessions WHERE id = 1", [], |row| {
                row.get(0)
            })
            .optional()?;
        match snapshot {
            Some(snapshot) => Ok(SessionStore::from_snapshot(&snapshot)?),
            None => Ok(SessionStore::default()),
        }
    }

    pub fn save_sessions(&self, sessions: &SessionStore) -> Result<()> {
        write_sessions(&self.connection, sessions)
    }

    /// Commit session issuance or revocation with its corresponding audit event.
    pub fn save_sessions_with_audit(
        &self,
        sessions: &SessionStore,
        event: &AuditEvent,
    ) -> Result<()> {
        let transaction =
            Transaction::new_unchecked(&self.connection, TransactionBehavior::Immediate)?;
        write_sessions(&transaction, sessions)?;
        insert_audit(&transaction, event)?;
        transaction.commit()?;
        Ok(())
    }

    pub fn audit(&self, event: &AuditEvent) -> Result<()> {
        insert_audit(&self.connection, event)
    }

    /// Return newest records first, bounded to 1000 events per request.
    pub fn recent_audit(&self, limit: u32) -> Result<Vec<AuditEvent>> {
        let mut statement = self
            .connection
            .prepare("SELECT event FROM audit ORDER BY id DESC LIMIT ?1")?;
        let records = statement.query_map([limit.min(1000)], |row| row.get::<_, String>(0))?;
        records
            .map(|record| Ok(serde_json::from_str(&record?)?))
            .collect()
    }

    pub fn configuration_version(&self) -> Result<u32> {
        Ok(self.connection.query_row(
            "SELECT version FROM configuration WHERE id = 1",
            [],
            |row| row.get(0),
        )?)
    }
}

fn write_sessions(connection: &Connection, sessions: &SessionStore) -> Result<()> {
    connection.execute(
        "INSERT INTO sessions(id, snapshot) VALUES(1, ?1) ON CONFLICT(id) DO UPDATE SET snapshot = excluded.snapshot",
        [sessions.snapshot()?],
    )?;
    Ok(())
}

fn insert_audit(connection: &Connection, event: &AuditEvent) -> Result<()> {
    connection.execute(
        "INSERT INTO audit(event) VALUES (?1)",
        [serde_json::to_string(&event.redacted())?],
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use kvm_security::{Passwords, SessionSigner, SessionStoreError};
    use std::fs;

    struct TempDatabase(std::path::PathBuf);

    impl TempDatabase {
        fn new() -> Self {
            Self(std::env::temp_dir().join(format!("ohmykvm-storage-{}.sqlite3", Uuid::new_v4())))
        }
    }

    impl Drop for TempDatabase {
        fn drop(&mut self) {
            let _ = fs::remove_file(&self.0);
        }
    }

    #[test]
    fn first_admin_and_schema_persist_across_reopen() {
        let path = TempDatabase::new();
        let database = Database::open(&path.0).unwrap();
        assert!(!database.is_initialized().unwrap());
        let hash = Passwords::hash("test password for initialization").unwrap();
        database.initialize_admin("admin", &hash, 10).unwrap();
        assert!(database.initialize_admin("replacement", &hash, 20).is_err());
        drop(database);
        let database = Database::open(&path.0).unwrap();
        assert!(database.is_initialized().unwrap());
        assert_eq!(database.configuration_version().unwrap(), 1);
        let admin = database.user("admin").unwrap().unwrap();
        assert_eq!(admin.role, Role::Admin);
        assert_eq!(admin.password_hash, hash);
        assert!(database.user("replacement").unwrap().is_none());
        assert_eq!(database.recent_audit(10).unwrap().len(), 1);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(&path.0).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
    }

    #[test]
    fn session_revocation_and_audit_persist_atomically() {
        let path = TempDatabase::new();
        let database = Database::open(&path.0).unwrap();
        let signer =
            SessionSigner::new(b"storage-test-session-key", Duration::from_secs(60)).unwrap();
        let mut sessions = SessionStore::default();
        let (token, claims) = sessions.issue_at(&signer, Role::Operator, 100).unwrap();
        database.save_sessions(&sessions).unwrap();
        database
            .sessions()
            .unwrap()
            .validate_at(&signer, &token, 101)
            .unwrap();
        sessions.revoke(claims.session_id, 102);
        database
            .save_sessions_with_audit(
                &sessions,
                &AuditEvent::new(102, "operator", "logout", "success"),
            )
            .unwrap();
        drop(database);
        let database = Database::open(&path.0).unwrap();
        assert!(matches!(
            database
                .sessions()
                .unwrap()
                .validate_at(&signer, &token, 103),
            Err(SessionStoreError::Revoked)
        ));
        assert_eq!(database.recent_audit(1).unwrap()[0].action, "logout");
    }

    #[test]
    fn audit_is_redacted_even_when_details_were_inserted_directly() {
        let database = Database::memory().unwrap();
        let mut event = AuditEvent::new(1, "user", "login", "denied");
        event
            .details
            .insert("session_token".into(), "sensitive".into());
        event
            .details
            .insert("reason".into(), "invalid_credentials".into());
        database.audit(&event).unwrap();
        let events = database.recent_audit(2).unwrap();
        assert_eq!(events[0].details["session_token"], "[redacted]");
        assert_eq!(events[0].details["reason"], "invalid_credentials");
        assert!(database.recent_audit(0).unwrap().is_empty());
    }

    #[test]
    fn initialization_and_its_audit_roll_back_together() {
        let database = Database::memory().unwrap();
        database.connection.execute_batch("CREATE TRIGGER deny_audit BEFORE INSERT ON audit BEGIN SELECT RAISE(ABORT, 'test failure'); END;").unwrap();
        let hash = Passwords::hash("test password for initialization").unwrap();
        assert!(database.initialize_admin("admin", &hash, 1).is_err());
        assert!(!database.is_initialized().unwrap());
    }

    #[test]
    fn failed_audit_does_not_commit_session_changes() {
        let database = Database::memory().unwrap();
        let signer =
            SessionSigner::new(b"storage-transaction-test-key", Duration::from_secs(60)).unwrap();
        let mut sessions = SessionStore::default();
        let (token, claims) = sessions.issue_at(&signer, Role::Operator, 100).unwrap();
        database.save_sessions(&sessions).unwrap();
        database.connection.execute_batch("CREATE TRIGGER deny_audit BEFORE INSERT ON audit BEGIN SELECT RAISE(ABORT, 'test failure'); END;").unwrap();
        sessions.revoke(claims.session_id, 102);
        assert!(
            database
                .save_sessions_with_audit(
                    &sessions,
                    &AuditEvent::new(102, "operator", "logout", "success")
                )
                .is_err()
        );
        database
            .sessions()
            .unwrap()
            .validate_at(&signer, &token, 103)
            .unwrap();
        assert!(database.recent_audit(10).unwrap().is_empty());
    }

    #[test]
    fn newer_database_schema_is_rejected() {
        let path = TempDatabase::new();
        let connection = Connection::open(&path.0).unwrap();
        connection
            .pragma_update(None, "user_version", SCHEMA_VERSION + 1)
            .unwrap();
        drop(connection);
        assert!(Database::open(&path.0).is_err());
    }
}
