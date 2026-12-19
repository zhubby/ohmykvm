//! SQLite persistence for credentials, revocable sessions, and redacted audit.
//!
//! Input state and control leases are intentionally absent from this database.

use crate::configuration::{ConfigurationError, ServerConfiguration};
use kvm_security::{AuditEvent, Role, SessionStore};
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use std::{fmt, fs::OpenOptions, io, path::Path, time::Duration};
use uuid::Uuid;

pub type Error = Box<dyn std::error::Error + Send + Sync>;
type Result<T> = std::result::Result<T, Error>;

const SCHEMA_VERSION: u32 = 2;

#[derive(Debug)]
pub enum SaveConfigurationError {
    Conflict {
        expected_revision: u64,
        actual_revision: u64,
    },
    Invalid(ConfigurationError),
    Storage(Error),
}

impl fmt::Display for SaveConfigurationError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Conflict {
                expected_revision,
                actual_revision,
            } => write!(
                formatter,
                "configuration revision changed from {expected_revision} to {actual_revision}"
            ),
            Self::Invalid(error) => error.fmt(formatter),
            Self::Storage(error) => error.fmt(formatter),
        }
    }
}

impl std::error::Error for SaveConfigurationError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Conflict { .. } => None,
            Self::Invalid(error) => Some(error),
            Self::Storage(error) => Some(error.as_ref()),
        }
    }
}

impl From<Error> for SaveConfigurationError {
    fn from(error: Error) -> Self {
        Self::Storage(error)
    }
}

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

    #[cfg(test)]
    pub(crate) fn set_query_only(&self, enabled: bool) {
        self.connection
            .pragma_update(None, "query_only", enabled)
            .unwrap();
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
                 CREATE TABLE audit (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    event TEXT NOT NULL
                 );",
            )?;
        }
        if version == 1 {
            transaction.execute_batch("DROP TABLE configuration;")?;
        }
        if version < SCHEMA_VERSION {
            transaction.execute_batch(
                "CREATE TABLE configuration (
                    id INTEGER PRIMARY KEY CHECK(id = 1),
                    version INTEGER NOT NULL CHECK(version > 0),
                    revision INTEGER NOT NULL CHECK(revision > 0),
                    snapshot TEXT NOT NULL
                 );",
            )?;
            let configuration = ServerConfiguration::default();
            transaction.execute(
                "INSERT INTO configuration(id, version, revision, snapshot) VALUES(1, ?1, ?2, ?3)",
                params![
                    configuration.schema_version,
                    configuration.revision as i64,
                    serde_json::to_string(&configuration)?
                ],
            )?;
            transaction.pragma_update(None, "user_version", SCHEMA_VERSION)?;
        }
        // Reject invalid settings before committing a migration or accepting an
        // existing database. Persisted JSON uses the same validation as requests.
        read_configuration(&transaction)?;
        prune_audit(&transaction)?;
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
        let transaction =
            Transaction::new_unchecked(&self.connection, TransactionBehavior::Immediate)?;
        write_sessions(&transaction, sessions)?;
        transaction.commit()?;
        Ok(())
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
        let transaction =
            Transaction::new_unchecked(&self.connection, TransactionBehavior::Immediate)?;
        insert_audit(&transaction, event)?;
        transaction.commit()?;
        Ok(())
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
        Ok(self.load_configuration()?.schema_version)
    }

    pub fn load_configuration(&self) -> Result<ServerConfiguration> {
        read_configuration(&self.connection)
    }

    /// Save a validated replacement and its audit event in one transaction.
    /// Both the submitted revision and expected revision identify the snapshot
    /// being edited. The returned snapshot contains the incremented revision.
    pub fn save_configuration(
        &self,
        expected_revision: u64,
        configuration: &ServerConfiguration,
        audit: &AuditEvent,
    ) -> std::result::Result<ServerConfiguration, SaveConfigurationError> {
        configuration
            .validate()
            .map_err(SaveConfigurationError::Invalid)?;
        if configuration.revision != expected_revision {
            return Err(SaveConfigurationError::Invalid(ConfigurationError::new(
                "revision",
                "must match expected_revision",
            )));
        }
        let transaction =
            Transaction::new_unchecked(&self.connection, TransactionBehavior::Immediate)
                .map_err(|error| SaveConfigurationError::Storage(error.into()))?;
        let current = read_configuration(&transaction)?;
        if current.revision != expected_revision {
            return Err(SaveConfigurationError::Conflict {
                expected_revision,
                actual_revision: current.revision,
            });
        }
        let mut saved = configuration.clone();
        saved.revision = expected_revision
            .checked_add(1)
            .filter(|revision| *revision <= i64::MAX as u64)
            .ok_or_else(|| {
                SaveConfigurationError::Invalid(ConfigurationError::new(
                    "revision",
                    "cannot be incremented",
                ))
            })?;
        let snapshot = serde_json::to_string(&saved)
            .map_err(|error| SaveConfigurationError::Storage(error.into()))?;
        transaction.execute(
            "UPDATE configuration SET version = ?1, revision = ?2, snapshot = ?3 WHERE id = 1 AND revision = ?4",
            params![saved.schema_version, saved.revision as i64, snapshot, expected_revision as i64],
        ).map_err(|error| SaveConfigurationError::Storage(error.into()))?;
        insert_audit(&transaction, audit)?;
        transaction
            .commit()
            .map_err(|error| SaveConfigurationError::Storage(error.into()))?;
        Ok(saved)
    }
}

fn read_configuration(connection: &Connection) -> Result<ServerConfiguration> {
    let (version, revision, snapshot): (u32, i64, String) = connection.query_row(
        "SELECT version, revision, snapshot FROM configuration WHERE id = 1",
        [],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )?;
    let configuration: ServerConfiguration = serde_json::from_str(&snapshot)?;
    if version != configuration.schema_version || revision != configuration.revision as i64 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "configuration metadata does not match snapshot",
        )
        .into());
    }
    Ok(configuration)
}

fn prune_audit(connection: &Connection) -> Result<()> {
    let retention = read_configuration(connection)?.audit_retention_events;
    connection.execute(
        "DELETE FROM audit WHERE id IN (SELECT id FROM audit ORDER BY id DESC LIMIT -1 OFFSET ?1)",
        [retention],
    )?;
    Ok(())
}

fn write_sessions(connection: &Connection, sessions: &SessionStore) -> Result<()> {
    connection.execute(
        "INSERT INTO sessions(id, snapshot) VALUES(1, ?1) ON CONFLICT(id) DO UPDATE SET snapshot = excluded.snapshot",
        [sessions.snapshot()?],
    )?;
    prune_audit(connection)?;
    Ok(())
}

fn insert_audit(connection: &Connection, event: &AuditEvent) -> Result<()> {
    connection.execute(
        "INSERT INTO audit(event) VALUES (?1)",
        [serde_json::to_string(&event.redacted())?],
    )?;
    prune_audit(connection)?;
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
    fn read_only_storage_rejects_changes_without_partial_state_and_recovers() {
        let database = Database::memory().unwrap();
        let mut configuration = database.load_configuration().unwrap();
        configuration.max_video_viewers = 2;
        let event = AuditEvent::new(100, "admin", "save_configuration", "success");
        database
            .connection
            .execute_batch("PRAGMA query_only = ON;")
            .unwrap();
        assert!(
            database
                .save_configuration(configuration.revision, &configuration, &event)
                .is_err()
        );
        assert!(database.audit(&event).is_err());
        assert!(database.save_sessions(&SessionStore::default()).is_err());
        assert_eq!(database.load_configuration().unwrap().max_video_viewers, 8);
        assert!(database.recent_audit(100).unwrap().is_empty());
        database
            .connection
            .execute_batch("PRAGMA query_only = OFF;")
            .unwrap();
        database
            .save_configuration(configuration.revision, &configuration, &event)
            .unwrap();
        assert_eq!(database.load_configuration().unwrap().max_video_viewers, 2);
        assert_eq!(database.recent_audit(100).unwrap().len(), 1);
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

    fn audit_count(database: &Database) -> u32 {
        database
            .connection
            .query_row("SELECT COUNT(*) FROM audit", [], |row| row.get(0))
            .unwrap()
    }

    fn seed_audit(database: &Database, count: u32) {
        let transaction =
            Transaction::new_unchecked(&database.connection, TransactionBehavior::Immediate)
                .unwrap();
        for index in 0..count {
            transaction
                .execute(
                    "INSERT INTO audit(event) VALUES (?1)",
                    [serde_json::to_string(&AuditEvent::new(
                        index.into(),
                        "seed",
                        "seed",
                        "success",
                    ))
                    .unwrap()],
                )
                .unwrap();
        }
        transaction.commit().unwrap();
    }

    #[test]
    fn fresh_configuration_and_saved_revision_survive_restart() {
        let path = TempDatabase::new();
        let database = Database::open(&path.0).unwrap();
        assert_eq!(
            database.load_configuration().unwrap(),
            ServerConfiguration::default()
        );
        let version: u32 = database
            .connection
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .unwrap();
        assert_eq!(version, 2);
        let mut configuration = database.load_configuration().unwrap();
        configuration.session_lifetime_seconds = 300;
        configuration.video_write_timeout_seconds = 30;
        configuration.max_video_viewers = 1;
        let mut event = AuditEvent::new(10, "admin", "save_configuration", "success");
        event
            .details
            .insert("session_token".into(), "secret".into());
        let saved = database
            .save_configuration(configuration.revision, &configuration, &event)
            .unwrap();
        assert_eq!(saved.revision, 2);
        drop(database);
        let database = Database::open(&path.0).unwrap();
        assert_eq!(database.load_configuration().unwrap(), saved);
        assert_eq!(
            database.recent_audit(1).unwrap()[0].details["session_token"],
            "[redacted]"
        );
    }

    #[test]
    fn version_one_migration_preserves_credentials_sessions_and_audit() {
        let path = TempDatabase::new();
        let connection = Connection::open(&path.0).unwrap();
        connection.execute_batch(
            "CREATE TABLE users (id TEXT PRIMARY KEY NOT NULL, username TEXT UNIQUE NOT NULL,
                password_hash TEXT NOT NULL, role TEXT NOT NULL);
             CREATE TABLE sessions (id INTEGER PRIMARY KEY CHECK(id = 1), snapshot TEXT NOT NULL);
             CREATE TABLE configuration (id INTEGER PRIMARY KEY CHECK(id = 1), version INTEGER NOT NULL);
             INSERT INTO configuration VALUES (1, 1);
             CREATE TABLE audit (id INTEGER PRIMARY KEY AUTOINCREMENT, event TEXT NOT NULL);
             INSERT INTO users VALUES ('preserved-id', 'admin', '$argon2id$preserved-hash', 'admin');
             PRAGMA user_version = 1;",
        ).unwrap();
        let signer = SessionSigner::new(b"migration-session-key", Duration::from_secs(60)).unwrap();
        let mut sessions = SessionStore::default();
        let (active_token, _) = sessions.issue_at(&signer, Role::Admin, 100).unwrap();
        let (revoked_token, revoked_claims) =
            sessions.issue_at(&signer, Role::Operator, 100).unwrap();
        sessions.revoke(revoked_claims.session_id, 101);
        connection
            .execute(
                "INSERT INTO sessions VALUES(1, ?1)",
                [sessions.snapshot().unwrap()],
            )
            .unwrap();
        let event = AuditEvent::new(100, "admin", "before_migration", "success");
        connection
            .execute(
                "INSERT INTO audit(event) VALUES(?1)",
                [serde_json::to_string(&event).unwrap()],
            )
            .unwrap();
        drop(connection);

        let database = Database::open(&path.0).unwrap();
        let user = database.user("admin").unwrap().unwrap();
        assert_eq!(user.id, "preserved-id");
        assert_eq!(user.password_hash, "$argon2id$preserved-hash");
        assert_eq!(user.role, Role::Admin);
        database
            .sessions()
            .unwrap()
            .validate_at(&signer, &active_token, 102)
            .unwrap();
        assert!(matches!(
            database
                .sessions()
                .unwrap()
                .validate_at(&signer, &revoked_token, 102),
            Err(SessionStoreError::Revoked)
        ));
        assert_eq!(
            database.recent_audit(1).unwrap()[0].action,
            "before_migration"
        );
        assert_eq!(
            database.load_configuration().unwrap(),
            ServerConfiguration::default()
        );
        drop(database);
        assert_eq!(
            Database::open(&path.0)
                .unwrap()
                .load_configuration()
                .unwrap(),
            ServerConfiguration::default()
        );
    }

    #[test]
    fn failed_migration_rolls_back_schema_and_configuration() {
        let path = TempDatabase::new();
        let connection = Connection::open(&path.0).unwrap();
        connection
            .execute_batch(
                "CREATE TABLE configuration (id INTEGER PRIMARY KEY, version INTEGER NOT NULL);
             INSERT INTO configuration VALUES (1, 1);
             PRAGMA user_version = 1;",
            )
            .unwrap();
        drop(connection);
        // The audit table is missing, causing the migration's validation/pruning
        // step to fail after the configuration table has been replaced.
        assert!(Database::open(&path.0).is_err());
        let connection = Connection::open(&path.0).unwrap();
        let version: u32 = connection
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .unwrap();
        assert_eq!(version, 1);
        assert_eq!(
            connection
                .query_row(
                    "SELECT version FROM configuration WHERE id = 1",
                    [],
                    |row| row.get::<_, u32>(0)
                )
                .unwrap(),
            1
        );
        assert!(
            connection
                .prepare("SELECT revision FROM configuration")
                .is_err()
        );
    }

    #[test]
    fn stale_writer_receives_typed_conflict_without_mutation() {
        let path = TempDatabase::new();
        let first = Database::open(&path.0).unwrap();
        let second = Database::open(&path.0).unwrap();
        let mut one = first.load_configuration().unwrap();
        let mut two = second.load_configuration().unwrap();
        one.max_video_viewers = 2;
        two.max_video_viewers = 3;
        let event = AuditEvent::new(1, "admin", "save_configuration", "success");
        let saved = first
            .save_configuration(one.revision, &one, &event)
            .unwrap();
        assert!(matches!(
            second.save_configuration(two.revision, &two, &event),
            Err(SaveConfigurationError::Conflict {
                expected_revision: 1,
                actual_revision: 2
            })
        ));
        assert_eq!(second.load_configuration().unwrap(), saved);
        assert_eq!(audit_count(&second), 1);
    }

    #[test]
    fn invalid_configuration_is_rejected_before_any_write() {
        let database = Database::memory().unwrap();
        let original = database.load_configuration().unwrap();
        let event = AuditEvent::new(1, "admin", "save_configuration", "success");
        let mut invalid = original.clone();
        invalid.session_lifetime_seconds = 299;
        assert!(matches!(
            database.save_configuration(1, &invalid, &event),
            Err(SaveConfigurationError::Invalid(_))
        ));
        assert!(matches!(
            database.save_configuration(2, &original, &event),
            Err(SaveConfigurationError::Invalid(_))
        ));
        assert_eq!(database.load_configuration().unwrap(), original);
        assert_eq!(audit_count(&database), 0);
    }

    #[test]
    fn failed_configuration_audit_rolls_back_configuration_and_revision() {
        let database = Database::memory().unwrap();
        let original = database.load_configuration().unwrap();
        database.connection.execute_batch("CREATE TRIGGER deny_audit BEFORE INSERT ON audit BEGIN SELECT RAISE(ABORT, 'test failure'); END;").unwrap();
        let mut replacement = original.clone();
        replacement.max_control_connections = 1;
        assert!(matches!(
            database.save_configuration(
                1,
                &replacement,
                &AuditEvent::new(1, "admin", "save_configuration", "success")
            ),
            Err(SaveConfigurationError::Storage(_))
        ));
        assert_eq!(database.load_configuration().unwrap(), original);
        assert_eq!(audit_count(&database), 0);
    }

    #[test]
    fn configured_retention_applies_to_every_database_write() {
        let database = Database::memory().unwrap();
        seed_audit(&database, 120);
        let mut configuration = database.load_configuration().unwrap();
        configuration.audit_retention_events = 100;
        database
            .save_configuration(
                1,
                &configuration,
                &AuditEvent::new(1000, "admin", "save_configuration", "success"),
            )
            .unwrap();
        assert_eq!(audit_count(&database), 100);
        assert_eq!(
            database.recent_audit(1).unwrap()[0].action,
            "save_configuration"
        );
        seed_audit(&database, 10);
        database
            .audit(&AuditEvent::new(1001, "admin", "login", "success"))
            .unwrap();
        assert_eq!(audit_count(&database), 100);
        seed_audit(&database, 10);
        database.save_sessions(&SessionStore::default()).unwrap();
        assert_eq!(audit_count(&database), 100);
        seed_audit(&database, 10);
        database
            .save_sessions_with_audit(
                &SessionStore::default(),
                &AuditEvent::new(1002, "admin", "logout", "success"),
            )
            .unwrap();
        assert_eq!(audit_count(&database), 100);
        seed_audit(&database, 10);
        database
            .initialize_admin("admin", "$argon2id$test-retention", 1003)
            .unwrap();
        assert_eq!(audit_count(&database), 100);
        assert_eq!(
            database.recent_audit(1).unwrap()[0].action,
            "initialize_admin"
        );
    }

    #[test]
    fn failed_retention_pruning_rolls_back_configuration_audit_and_sessions() {
        let database = Database::memory().unwrap();
        seed_audit(&database, 120);
        let original = database.load_configuration().unwrap();
        let mut replacement = original.clone();
        replacement.audit_retention_events = 100;
        database.connection.execute_batch("CREATE TRIGGER deny_pruning BEFORE DELETE ON audit BEGIN SELECT RAISE(ABORT, 'test failure'); END;").unwrap();
        assert!(
            database
                .save_configuration(
                    1,
                    &replacement,
                    &AuditEvent::new(1, "admin", "save_configuration", "success")
                )
                .is_err()
        );
        assert_eq!(database.load_configuration().unwrap(), original);
        assert_eq!(audit_count(&database), 120);

        // Set the retention directly to exercise the session write's transaction.
        let snapshot = serde_json::to_string(&replacement).unwrap();
        database
            .connection
            .execute(
                "UPDATE configuration SET snapshot = ?1 WHERE id = 1",
                [snapshot],
            )
            .unwrap();
        let signer = SessionSigner::new(b"retention-session-key", Duration::from_secs(60)).unwrap();
        let mut sessions = SessionStore::default();
        sessions.issue_at(&signer, Role::Admin, 100).unwrap();
        assert!(database.save_sessions(&sessions).is_err());
        assert!(database.sessions().unwrap().is_empty());
        assert_eq!(audit_count(&database), 120);
        assert!(
            database
                .audit(&AuditEvent::new(1, "admin", "login", "success"))
                .is_err()
        );
        assert_eq!(audit_count(&database), 120);
    }

    #[test]
    fn inconsistent_or_future_stored_configuration_is_rejected() {
        for snapshot in [
            r#"{"schema_version":2,"revision":1,"session_lifetime_seconds":28800,"video_write_timeout_seconds":5,"audit_retention_events":10000,"video_mode":{"pixel_format":"MJPG","width":1280,"height":720,"fps":10},"max_video_viewers":8,"max_control_connections":16}"#.to_owned(),
            serde_json::to_string(&ServerConfiguration { revision: 2, ..ServerConfiguration::default() }).unwrap(),
        ] {
            let path = TempDatabase::new();
            let database = Database::open(&path.0).unwrap();
            database.connection.execute("UPDATE configuration SET snapshot = ?1 WHERE id = 1", [snapshot]).unwrap();
            drop(database);
            assert!(Database::open(&path.0).is_err());
        }
    }

    #[test]
    fn exhausted_revision_is_rejected_without_overflow() {
        let database = Database::memory().unwrap();
        let configuration = ServerConfiguration {
            revision: i64::MAX as u64,
            ..ServerConfiguration::default()
        };
        database
            .connection
            .execute(
                "UPDATE configuration SET revision = ?1, snapshot = ?2 WHERE id = 1",
                params![i64::MAX, serde_json::to_string(&configuration).unwrap()],
            )
            .unwrap();
        assert!(matches!(
            database.save_configuration(
                configuration.revision,
                &configuration,
                &AuditEvent::new(1, "admin", "save_configuration", "success")
            ),
            Err(SaveConfigurationError::Invalid(_))
        ));
        assert_eq!(database.load_configuration().unwrap(), configuration);
        assert_eq!(audit_count(&database), 0);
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

#[path = "users.rs"]
mod users;
pub use users::{UserManagementError, UserSummary, validate_username};
