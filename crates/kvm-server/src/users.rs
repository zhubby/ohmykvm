//! Account management transactions. Public responses contain no password hash.

use super::{Database, Error, insert_audit, write_sessions};
use kvm_security::{AuditEvent, Passwords, Role, SessionStore};
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use serde::Serialize;
use std::{fmt, io};
use uuid::Uuid;

pub const MAX_USERS: u32 = 256;

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct UserSummary {
    pub id: String,
    pub username: String,
    pub role: Role,
}

#[derive(Debug)]
pub enum UserManagementError {
    Invalid(&'static str),
    Conflict(&'static str),
    NotFound,
    Storage(Error),
}

impl fmt::Display for UserManagementError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Invalid(message) | Self::Conflict(message) => formatter.write_str(message),
            Self::NotFound => formatter.write_str("user was not found"),
            Self::Storage(error) => error.fmt(formatter),
        }
    }
}

impl std::error::Error for UserManagementError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Storage(error) => Some(error.as_ref()),
            _ => None,
        }
    }
}

impl From<rusqlite::Error> for UserManagementError {
    fn from(error: rusqlite::Error) -> Self {
        Self::Storage(error.into())
    }
}

impl From<Error> for UserManagementError {
    fn from(error: Error) -> Self {
        Self::Storage(error)
    }
}

pub fn validate_username(username: &str) -> bool {
    (1..=64).contains(&username.len())
        && username
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.'))
}

impl Database {
    /// Return at most 256 accounts in stable username order.
    pub fn list_users(&self) -> Result<Vec<UserSummary>, UserManagementError> {
        let mut statement = self
            .connection
            .prepare("SELECT id, username, role FROM users ORDER BY username, id LIMIT ?1")?;
        let rows = statement.query_map([MAX_USERS], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        })?;
        rows.map(|row| {
            let (id, username, role) = row?;
            Ok(UserSummary {
                id,
                username,
                role: parse_role(&role)?,
            })
        })
        .collect()
    }

    pub fn create_user(
        &self,
        username: &str,
        password_hash: &str,
        role: Role,
        audit: &AuditEvent,
    ) -> Result<UserSummary, UserManagementError> {
        if !validate_username(username) {
            return Err(UserManagementError::Invalid(
                "username must contain 1 to 64 ASCII letters, digits, underscores, hyphens or periods",
            ));
        }
        validate_password_hash(password_hash)?;
        let transaction =
            Transaction::new_unchecked(&self.connection, TransactionBehavior::Immediate)?;
        let count: u32 =
            transaction.query_row("SELECT COUNT(*) FROM users", [], |row| row.get(0))?;
        if count >= MAX_USERS {
            return Err(UserManagementError::Conflict("user limit reached"));
        }
        let exists: bool = transaction.query_row(
            "SELECT EXISTS(SELECT 1 FROM users WHERE username = ?1)",
            [username],
            |row| row.get(0),
        )?;
        if exists {
            return Err(UserManagementError::Conflict("username already exists"));
        }
        let user = UserSummary {
            id: Uuid::new_v4().to_string(),
            username: username.to_owned(),
            role,
        };
        transaction.execute(
            "INSERT INTO users(id, username, password_hash, role) VALUES(?1, ?2, ?3, ?4)",
            params![user.id, username, password_hash, role_name(role)],
        )?;
        insert_audit(&transaction, &user_audit(audit, &user))?;
        transaction.commit()?;
        Ok(user)
    }

    /// Commit account changes, an already-revoked session snapshot, and audit.
    /// Sensitive changes require all target and legacy unattributed sessions to
    /// be revoked in the supplied snapshot before entering this transaction.
    pub fn update_user(
        &self,
        id: &str,
        password_hash: Option<&str>,
        role: Role,
        audit: &AuditEvent,
        sessions: &SessionStore,
    ) -> Result<UserSummary, UserManagementError> {
        if let Some(hash) = password_hash {
            validate_password_hash(hash)?;
        }
        let transaction =
            Transaction::new_unchecked(&self.connection, TransactionBehavior::Immediate)?;
        let current = read_user(&transaction, id)?.ok_or(UserManagementError::NotFound)?;
        protect_last_admin(&transaction, current.role, role == Role::Admin)?;
        if password_hash.is_some() || role != current.role {
            ensure_sessions_revoked(sessions, id, audit.at)?;
        }
        transaction.execute(
            "UPDATE users SET password_hash = COALESCE(?1, password_hash), role = ?2 WHERE id = ?3",
            params![password_hash, role_name(role), id],
        )?;
        write_sessions(&transaction, sessions)?;
        let user = UserSummary { role, ..current };
        insert_audit(&transaction, &user_audit(audit, &user))?;
        transaction.commit()?;
        Ok(user)
    }

    /// Delete an account while atomically preserving its session revocations.
    pub fn delete_user(
        &self,
        id: &str,
        audit: &AuditEvent,
        sessions: &SessionStore,
    ) -> Result<(), UserManagementError> {
        let transaction =
            Transaction::new_unchecked(&self.connection, TransactionBehavior::Immediate)?;
        let user = read_user(&transaction, id)?.ok_or(UserManagementError::NotFound)?;
        protect_last_admin(&transaction, user.role, false)?;
        ensure_sessions_revoked(sessions, id, audit.at)?;
        transaction.execute("DELETE FROM users WHERE id = ?1", [id])?;
        write_sessions(&transaction, sessions)?;
        insert_audit(&transaction, &user_audit(audit, &user))?;
        transaction.commit()?;
        Ok(())
    }
}

fn validate_password_hash(hash: &str) -> Result<(), UserManagementError> {
    if !Passwords::is_argon2id_hash(hash) {
        return Err(UserManagementError::Invalid(
            "a valid Argon2id password hash is required",
        ));
    }
    Ok(())
}

fn role_name(role: Role) -> &'static str {
    match role {
        Role::Admin => "admin",
        Role::Operator => "operator",
        Role::Viewer => "viewer",
    }
}

fn parse_role(role: &str) -> Result<Role, UserManagementError> {
    match role {
        "admin" => Ok(Role::Admin),
        "operator" => Ok(Role::Operator),
        "viewer" => Ok(Role::Viewer),
        _ => Err(UserManagementError::Storage(
            io::Error::new(io::ErrorKind::InvalidData, "invalid stored role").into(),
        )),
    }
}

fn read_user(
    connection: &Connection,
    id: &str,
) -> Result<Option<UserSummary>, UserManagementError> {
    let row = connection
        .query_row(
            "SELECT username, role FROM users WHERE id = ?1",
            [id],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
        )
        .optional()?;
    row.map(|(username, role)| {
        Ok(UserSummary {
            id: id.to_owned(),
            username,
            role: parse_role(&role)?,
        })
    })
    .transpose()
}

fn protect_last_admin(
    connection: &Connection,
    current: Role,
    remains_admin: bool,
) -> Result<(), UserManagementError> {
    if current == Role::Admin && !remains_admin {
        let count: u32 = connection.query_row(
            "SELECT COUNT(*) FROM users WHERE role = 'admin'",
            [],
            |row| row.get(0),
        )?;
        if count <= 1 {
            return Err(UserManagementError::Conflict(
                "the last administrator must remain an administrator",
            ));
        }
    }
    Ok(())
}

fn ensure_sessions_revoked(
    sessions: &SessionStore,
    id: &str,
    now: u64,
) -> Result<(), UserManagementError> {
    let mut checked = sessions.clone();
    if !checked.revoke_user(id, now).is_empty() || !checked.revoke_unattributed(now).is_empty() {
        return Err(UserManagementError::Invalid(
            "target and unattributed sessions must be revoked before sensitive user changes",
        ));
    }
    Ok(())
}

fn user_audit(audit: &AuditEvent, user: &UserSummary) -> AuditEvent {
    // Only fixed account metadata is persisted. Caller-supplied details may
    // accidentally contain credential values under an otherwise innocuous key.
    let mut event = audit.clone();
    event.details.clear();
    event
        .details
        .insert("target_user_id".into(), user.id.clone());
    event
        .details
        .insert("username".into(), user.username.clone());
    event
        .details
        .insert("role".into(), role_name(user.role).into());
    event
}

#[cfg(test)]
mod tests {
    use super::*;
    use kvm_security::{SessionSigner, SessionStoreError};
    use std::{fs, path::PathBuf, sync::OnceLock, time::Duration};

    fn hash() -> &'static str {
        static HASH: OnceLock<String> = OnceLock::new();
        HASH.get_or_init(|| Passwords::hash("test user management password").unwrap())
    }

    fn event(action: &str) -> AuditEvent {
        AuditEvent::new(101, "admin", action, "success")
    }

    fn create(database: &Database, name: &str, role: Role) -> UserSummary {
        database
            .create_user(name, hash(), role, &event("create_user"))
            .unwrap()
    }

    fn signer() -> SessionSigner {
        SessionSigner::new(b"user-session-management-test-key", Duration::from_secs(60)).unwrap()
    }

    struct TempDatabase(PathBuf);

    impl TempDatabase {
        fn new() -> Self {
            Self(std::env::temp_dir().join(format!("ohmykvm-users-{}.sqlite3", Uuid::new_v4())))
        }
    }

    impl Drop for TempDatabase {
        fn drop(&mut self) {
            let _ = fs::remove_file(&self.0);
        }
    }

    #[test]
    fn usernames_password_hashes_duplicates_and_safe_responses() {
        let database = Database::memory().unwrap();
        for username in ["", "space name", "../path/name", "é", "trailing ", "@admin"] {
            assert!(matches!(
                database.create_user(username, hash(), Role::Viewer, &event("create_user")),
                Err(UserManagementError::Invalid(_))
            ));
        }
        assert!(validate_username("A_b-c.1"));
        assert!(validate_username(&"a".repeat(64)));
        assert!(!validate_username(&"a".repeat(65)));
        for encoded in [
            "plaintext",
            "$argon2id$broken",
            "$argon2id$",
            "$argon2i$v=19$m=19456,t=2,p=1$c29tZXNhbHQ$YWJjZGVmZ2hpamtsbW5vcA",
        ] {
            assert!(matches!(
                database.create_user("invalid-hash", encoded, Role::Viewer, &event("create_user")),
                Err(UserManagementError::Invalid(_))
            ));
        }
        let user = create(&database, "A_b-c.1", Role::Viewer);
        assert!(matches!(
            database.create_user("A_b-c.1", hash(), Role::Admin, &event("create_user")),
            Err(UserManagementError::Conflict(_))
        ));
        let users = database.list_users().unwrap();
        assert_eq!(users, vec![user]);
        let document = serde_json::to_string(&users).unwrap();
        assert!(!document.contains("password"));
        assert!(!document.contains("argon2"));
    }

    #[test]
    fn account_limit_is_enforced_and_list_is_bounded() {
        let database = Database::memory().unwrap();
        let transaction =
            Transaction::new_unchecked(&database.connection, TransactionBehavior::Immediate)
                .unwrap();
        for index in 0..MAX_USERS {
            transaction
                .execute(
                    "INSERT INTO users VALUES(?1, ?2, ?3, 'viewer')",
                    params![format!("user-{index}"), format!("user-{index:03}"), hash()],
                )
                .unwrap();
        }
        transaction.commit().unwrap();
        assert!(matches!(
            database.create_user("overflow", hash(), Role::Viewer, &event("create_user")),
            Err(UserManagementError::Conflict(_))
        ));
        assert_eq!(database.list_users().unwrap().len(), 256);
        database
            .connection
            .execute(
                "INSERT INTO users VALUES('external-extra', 'external-extra', ?1, 'viewer')",
                [hash()],
            )
            .unwrap();
        assert_eq!(database.list_users().unwrap().len(), 256);
    }

    #[test]
    fn final_admin_is_protected_but_another_admin_allows_change() {
        let database = Database::memory().unwrap();
        let admin = create(&database, "admin", Role::Admin);
        let sessions = SessionStore::default();
        assert!(matches!(
            database.update_user(
                &admin.id,
                None,
                Role::Operator,
                &event("update_user"),
                &sessions
            ),
            Err(UserManagementError::Conflict(_))
        ));
        assert!(matches!(
            database.delete_user(&admin.id, &event("delete_user"), &sessions),
            Err(UserManagementError::Conflict(_))
        ));
        let another = create(&database, "another", Role::Admin);
        database
            .update_user(
                &admin.id,
                None,
                Role::Operator,
                &event("update_user"),
                &sessions,
            )
            .unwrap();
        assert!(matches!(
            database.delete_user(&another.id, &event("delete_user"), &sessions),
            Err(UserManagementError::Conflict(_))
        ));
        database
            .delete_user(&admin.id, &event("delete_user"), &sessions)
            .unwrap();
        assert_eq!(database.list_users().unwrap(), vec![another]);
    }

    #[test]
    fn role_change_persists_revocation_and_legacy_revocation_across_restart() {
        let path = TempDatabase::new();
        let database = Database::open(&path.0).unwrap();
        create(&database, "admin", Role::Admin);
        let user = create(&database, "operator", Role::Operator);
        let signer = signer();
        let mut sessions = SessionStore::default();
        let (token, claims) = sessions.issue_at(&signer, Role::Operator, 100).unwrap();
        assert!(sessions.set_user(claims.session_id, &user.id));
        let (legacy_token, _) = sessions.issue_at(&signer, Role::Operator, 100).unwrap();
        let (other_token, other) = sessions.issue_at(&signer, Role::Viewer, 100).unwrap();
        assert!(sessions.set_user(other.session_id, "other-user"));
        database.save_sessions(&sessions).unwrap();
        assert!(matches!(
            database.update_user(
                &user.id,
                None,
                Role::Viewer,
                &event("update_user"),
                &sessions
            ),
            Err(UserManagementError::Invalid(_))
        ));
        sessions.revoke_user(&user.id, 101);
        assert!(matches!(
            database.update_user(
                &user.id,
                None,
                Role::Viewer,
                &event("update_user"),
                &sessions
            ),
            Err(UserManagementError::Invalid(_))
        ));
        sessions.revoke_unattributed(101);
        database
            .update_user(
                &user.id,
                None,
                Role::Viewer,
                &event("update_user"),
                &sessions,
            )
            .unwrap();
        drop(database);
        let database = Database::open(&path.0).unwrap();
        assert_eq!(
            database.user("operator").unwrap().unwrap().role,
            Role::Viewer
        );
        let restored = database.sessions().unwrap();
        assert!(matches!(
            restored.validate_at(&signer, &token, 102),
            Err(SessionStoreError::Revoked)
        ));
        assert!(matches!(
            restored.validate_at(&signer, &legacy_token, 102),
            Err(SessionStoreError::Revoked)
        ));
        assert!(restored.validate_at(&signer, &other_token, 102).is_ok());
    }

    #[test]
    fn password_change_and_deletion_require_session_revocation() {
        let database = Database::memory().unwrap();
        create(&database, "admin", Role::Admin);
        let user = create(&database, "viewer", Role::Viewer);
        let signer = signer();
        let mut sessions = SessionStore::default();
        let (token, claims) = sessions.issue_at(&signer, Role::Viewer, 100).unwrap();
        sessions.set_user(claims.session_id, &user.id);
        database.save_sessions(&sessions).unwrap();
        assert!(matches!(
            database.update_user(
                &user.id,
                Some(hash()),
                Role::Viewer,
                &event("update_user"),
                &sessions
            ),
            Err(UserManagementError::Invalid(_))
        ));
        assert!(matches!(
            database.delete_user(&user.id, &event("delete_user"), &sessions),
            Err(UserManagementError::Invalid(_))
        ));
        sessions.revoke_user(&user.id, 101);
        database
            .update_user(
                &user.id,
                Some(hash()),
                Role::Viewer,
                &event("update_user"),
                &sessions,
            )
            .unwrap();
        database
            .delete_user(&user.id, &event("delete_user"), &sessions)
            .unwrap();
        assert!(database.user("viewer").unwrap().is_none());
        assert!(matches!(
            database
                .sessions()
                .unwrap()
                .validate_at(&signer, &token, 102),
            Err(SessionStoreError::Revoked)
        ));
        assert!(matches!(
            database.delete_user(&user.id, &event("delete_user"), &sessions),
            Err(UserManagementError::NotFound)
        ));
        assert!(matches!(
            database.update_user(
                "missing",
                None,
                Role::Viewer,
                &event("update_user"),
                &sessions
            ),
            Err(UserManagementError::NotFound)
        ));
    }

    #[test]
    fn failed_audit_rolls_back_create_update_delete_and_session_changes() {
        let database = Database::memory().unwrap();
        create(&database, "admin", Role::Admin);
        let user = create(&database, "operator", Role::Operator);
        let signer = signer();
        let mut sessions = SessionStore::default();
        let (token, claims) = sessions.issue_at(&signer, Role::Operator, 100).unwrap();
        sessions.set_user(claims.session_id, &user.id);
        database.save_sessions(&sessions).unwrap();
        let audit_before = database.recent_audit(100).unwrap().len();
        database.connection.execute_batch("CREATE TRIGGER deny_user_audit BEFORE INSERT ON audit BEGIN SELECT RAISE(ABORT, 'test failure'); END;").unwrap();
        assert!(matches!(
            database.create_user("failed", hash(), Role::Viewer, &event("create_user")),
            Err(UserManagementError::Storage(_))
        ));
        assert!(database.user("failed").unwrap().is_none());
        sessions.revoke_user(&user.id, 101);
        assert!(matches!(
            database.update_user(
                &user.id,
                Some(hash()),
                Role::Viewer,
                &event("update_user"),
                &sessions
            ),
            Err(UserManagementError::Storage(_))
        ));
        assert_eq!(
            database.user("operator").unwrap().unwrap().role,
            Role::Operator
        );
        assert!(
            database
                .sessions()
                .unwrap()
                .validate_at(&signer, &token, 102)
                .is_ok()
        );
        assert!(matches!(
            database.delete_user(&user.id, &event("delete_user"), &sessions),
            Err(UserManagementError::Storage(_))
        ));
        assert!(database.user("operator").unwrap().is_some());
        assert!(
            database
                .sessions()
                .unwrap()
                .validate_at(&signer, &token, 102)
                .is_ok()
        );
        assert_eq!(database.recent_audit(100).unwrap().len(), audit_before);
    }

    #[test]
    fn audit_contains_only_fixed_metadata_without_passwords() {
        let database = Database::memory().unwrap();
        let mut audit = event("create_user");
        audit.details.insert("innocent_key".into(), hash().into());
        audit
            .details
            .insert("password".into(), "plain-secret".into());
        let user = database
            .create_user("viewer", hash(), Role::Viewer, &audit)
            .unwrap();
        let audit = database.recent_audit(1).unwrap().remove(0);
        assert_eq!(audit.details["target_user_id"], user.id);
        assert_eq!(audit.details["username"], user.username);
        assert_eq!(audit.details["role"], "viewer");
        assert_eq!(audit.details.len(), 3);
        let encoded = serde_json::to_string(&audit).unwrap();
        assert!(!encoded.contains("argon2"));
        assert!(!encoded.contains("plain-secret"));
    }

    #[test]
    fn password_replacement_is_persisted_and_absent_hash_preserves_it() {
        let path = TempDatabase::new();
        let database = Database::open(&path.0).unwrap();
        let user = create(&database, "admin", Role::Admin);
        let replacement = Passwords::hash("replacement account password").unwrap();
        database
            .update_user(
                &user.id,
                Some(&replacement),
                Role::Admin,
                &event("update_user"),
                &SessionStore::default(),
            )
            .unwrap();
        database
            .update_user(
                &user.id,
                None,
                Role::Admin,
                &event("update_user"),
                &SessionStore::default(),
            )
            .unwrap();
        drop(database);
        let database = Database::open(&path.0).unwrap();
        let saved = database.user("admin").unwrap().unwrap();
        assert_eq!(saved.password_hash, replacement);
        assert!(Passwords::verify("replacement account password", &saved.password_hash).unwrap());
        assert!(!Passwords::verify("test user management password", &saved.password_hash).unwrap());
    }

    #[test]
    fn simultaneous_deletions_cannot_remove_both_administrators() {
        let path = TempDatabase::new();
        let database = Database::open(&path.0).unwrap();
        let first = create(&database, "first", Role::Admin);
        let second = create(&database, "second", Role::Admin);
        drop(database);
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(3));
        let mut threads = Vec::new();
        for id in [first.id, second.id] {
            let barrier = barrier.clone();
            let path = path.0.clone();
            threads.push(std::thread::spawn(move || {
                let database = Database::open(path).unwrap();
                barrier.wait();
                database.delete_user(&id, &event("delete_user"), &SessionStore::default())
            }));
        }
        barrier.wait();
        let results: Vec<_> = threads
            .into_iter()
            .map(|thread| thread.join().unwrap())
            .collect();
        assert_eq!(results.iter().filter(|result| result.is_ok()).count(), 1);
        assert_eq!(
            results
                .iter()
                .filter(|result| matches!(result, Err(UserManagementError::Conflict(_))))
                .count(),
            1
        );
        let database = Database::open(&path.0).unwrap();
        let users = database.list_users().unwrap();
        assert_eq!(users.len(), 1);
        assert_eq!(users[0].role, Role::Admin);
    }

    #[test]
    fn session_persistence_failure_rolls_back_account_update_and_deletion() {
        let database = Database::memory().unwrap();
        create(&database, "admin", Role::Admin);
        let user = create(&database, "viewer", Role::Viewer);
        database.connection.execute_batch("CREATE TRIGGER deny_user_sessions BEFORE INSERT ON sessions BEGIN SELECT RAISE(ABORT, 'test failure'); END;").unwrap();
        let audit_before = database.recent_audit(100).unwrap().len();
        assert!(matches!(
            database.update_user(
                &user.id,
                None,
                Role::Operator,
                &event("update_user"),
                &SessionStore::default()
            ),
            Err(UserManagementError::Storage(_))
        ));
        assert_eq!(database.user("viewer").unwrap().unwrap().role, Role::Viewer);
        assert!(matches!(
            database.delete_user(&user.id, &event("delete_user"), &SessionStore::default()),
            Err(UserManagementError::Storage(_))
        ));
        assert!(database.user("viewer").unwrap().is_some());
        assert_eq!(database.recent_audit(100).unwrap().len(), audit_before);
    }
}
