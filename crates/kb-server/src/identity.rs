//! Durable users, departments, and opaque bearer sessions.
//!
//! This module owns its SQLite schema and deliberately does not depend on the
//! HTTP layer. Every call to [`IdentityStore::authenticate`] reads the current
//! role, enabled state, and department memberships from the database, so an
//! administrator's changes take effect on the next request.
//!
//! Password policy: passwords are opaque UTF-8 strings, are never trimmed,
//! must contain at least 12 Unicode characters, and may contain at most 256
//! UTF-8 bytes. The same policy applies to bootstrap, create, and update.

use std::{
    collections::HashSet,
    fmt,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use argon2::{
    password_hash::{PasswordHash, PasswordHasher, PasswordVerifier, SaltString},
    Algorithm, Argon2, Params, Version,
};
use rand_core::OsRng;
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::sync::Semaphore;
use uuid::Uuid;
use zeroize::Zeroizing;

const SESSION_TTL_SECS: u64 = 24 * 60 * 60;
const ARGON_MEMORY_KIB: u32 = 19 * 1024;
const ARGON_ITERATIONS: u32 = 2;
const ARGON_PARALLELISM: u32 = 1;
const MAX_LOGIN_FAILURES: i64 = 5;
const LOGIN_LOCKOUT_SECS: i64 = 30;
const MAX_CONCURRENT_PASSWORD_HASHES: usize = 2;
const MIN_PASSWORD_CHARS: usize = 12;
const MAX_PASSWORD_BYTES: usize = 256;
const MAX_USERNAME_BYTES: usize = 64;
const MAX_SLUG_BYTES: usize = 64;
const MAX_DEPARTMENT_NAME_BYTES: usize = 128;
const SESSION_TOKEN_LEN: usize = 64;

/// Errors returned by the identity store.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IdentityError {
    Unauthorized,
    Validation(String),
    Conflict(String),
    NotFound(String),
    Internal,
    TooManyRequests,
}

impl fmt::Display for IdentityError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unauthorized => formatter.write_str("unauthorized"),
            Self::Validation(message) => write!(formatter, "validation error: {message}"),
            Self::Conflict(message) => write!(formatter, "conflict: {message}"),
            Self::NotFound(message) => write!(formatter, "not found: {message}"),
            Self::Internal => formatter.write_str("internal identity storage error"),
            Self::TooManyRequests => formatter.write_str("too many authentication attempts"),
        }
    }
}

impl std::error::Error for IdentityError {}

impl From<rusqlite::Error> for IdentityError {
    fn from(error: rusqlite::Error) -> Self {
        tracing::error!(error = %error, "identity database operation failed");
        Self::Internal
    }
}

impl From<tokio::task::JoinError> for IdentityError {
    fn from(error: tokio::task::JoinError) -> Self {
        tracing::error!(error = %error, "identity blocking task failed");
        Self::Internal
    }
}

/// Convenience result type for identity operations.
pub type IdentityResult<T> = Result<T, IdentityError>;

/// Authorisation role, serialized as `"user"` or `"admin"`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    #[default]
    User,
    Admin,
}

impl Role {
    fn as_db(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Admin => "admin",
        }
    }

    fn from_db(value: &str) -> IdentityResult<Self> {
        match value {
            "user" => Ok(Self::User),
            "admin" => Ok(Self::Admin),
            _ => {
                tracing::error!(role = value, "identity database contained an invalid role");
                Err(IdentityError::Internal)
            }
        }
    }
}

impl fmt::Display for Role {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_db())
    }
}

/// A department with a durable, immutable slug and UUID.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Department {
    pub id: Uuid,
    pub slug: String,
    pub name: String,
}

/// Current account state returned after login or token authentication.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Principal {
    pub id: Uuid,
    pub username: String,
    pub role: Role,
    pub active: bool,
    pub departments: Vec<Department>,
}

/// A newly issued session. The bearer token is returned only here.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Session {
    pub token: String,
    pub expires_in: u64,
    pub user: Principal,
}

/// Input for creating a user. Role defaults to `user`; departments default to empty.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateUser {
    pub username: String,
    pub password: String,
    #[serde(default)]
    pub role: Role,
    #[serde(default)]
    pub departments: Vec<String>,
}

/// Partial update. Department slugs, when supplied, replace all memberships.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct UpdateUser {
    pub password: Option<String>,
    pub role: Option<Role>,
    pub active: Option<bool>,
    pub departments: Option<Vec<String>>,
}

/// Input for creating a department.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateDepartment {
    pub slug: String,
    pub name: String,
}

const REDACTED: &str = "<redacted>";

impl fmt::Debug for Session {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Session")
            .field("token", &REDACTED)
            .field("expires_in", &self.expires_in)
            .field("user", &self.user)
            .finish()
    }
}

impl fmt::Debug for CreateUser {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("CreateUser")
            .field("username", &self.username)
            .field("password", &REDACTED)
            .field("role", &self.role)
            .field("departments", &self.departments)
            .finish()
    }
}

impl fmt::Debug for UpdateUser {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let password = self.password.as_ref().map(|_| REDACTED);
        formatter
            .debug_struct("UpdateUser")
            .field("password", &password)
            .field("role", &self.role)
            .field("active", &self.active)
            .field("departments", &self.departments)
            .finish()
    }
}

/// Cloneable handle to a durable SQLite identity database.
#[derive(Clone)]
pub struct IdentityStore {
    connection: Arc<Mutex<Connection>>,
    dummy_password_hash: Arc<str>,
    password_slots: Arc<Semaphore>,
    path: Arc<PathBuf>,
}

impl fmt::Debug for IdentityStore {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("IdentityStore")
            .field("path", &self.path)
            .finish_non_exhaustive()
    }
}

struct AuthRecord {
    id: String,
    password_hash: String,
    active: bool,
    locked_until: Option<i64>,
}

impl IdentityStore {
    /// Opens the database, creates its schema, and installs the initial admin
    /// only when the database contains no users.
    ///
    /// Bootstrap credentials are ignored once at least one user exists. They
    /// must satisfy the same username and password policy as created users.
    pub async fn open(
        path: &Path,
        bootstrap_username: &str,
        bootstrap_password: &str,
    ) -> IdentityResult<Self> {
        let path = path.to_path_buf();
        let username = bootstrap_username.to_owned();
        let password = Zeroizing::new(bootstrap_password.to_owned());

        tokio::task::spawn_blocking(move || Self::open_blocking(&path, &username, password)).await?
    }

    fn open_blocking(
        path: &Path,
        bootstrap_username: &str,
        bootstrap_password: Zeroizing<String>,
    ) -> IdentityResult<Self> {
        if let Some(parent) = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
        {
            std::fs::create_dir_all(parent).map_err(|error| {
                tracing::error!(
                    error = %error,
                    directory = %parent.display(),
                    "could not create the identity database directory"
                );
                IdentityError::Internal
            })?;
        }
        let mut connection = Connection::open(path)?;
        connection.busy_timeout(Duration::from_secs(5))?;
        connection.pragma_update(None, "foreign_keys", "ON")?;
        connection.pragma_update(None, "journal_mode", "WAL")?;
        connection.pragma_update(None, "synchronous", "FULL")?;
        initialize_schema(&connection)?;
        bootstrap_if_empty(
            &mut connection,
            bootstrap_username,
            bootstrap_password.as_str(),
        )?;

        let dummy_secret = format!("unused-{}-{}", Uuid::new_v4(), Uuid::new_v4());
        let dummy_password_hash = Arc::<str>::from(hash_password(&dummy_secret)?);

        restrict_database_permissions(path);

        Ok(Self {
            connection: Arc::new(Mutex::new(connection)),
            dummy_password_hash,
            password_slots: Arc::new(Semaphore::new(MAX_CONCURRENT_PASSWORD_HASHES)),
            path: Arc::new(path.to_path_buf()),
        })
    }
    /// Verifies a username and password and creates a new opaque session.
    pub async fn login(&self, username: &str, password: &str) -> IdentityResult<Session> {
        let username = username.trim().to_owned();
        if username.is_empty() || username.len() > MAX_USERNAME_BYTES {
            return Err(IdentityError::Unauthorized);
        }
        if password.len() > MAX_PASSWORD_BYTES {
            return Err(IdentityError::Unauthorized);
        }

        let record = self.lookup_auth_record(&username).await?;
        if let Some(record) = record.as_ref() {
            if record
                .locked_until
                .is_some_and(|locked_until| locked_until > now_unix())
            {
                return Err(IdentityError::TooManyRequests);
            }
        }

        let password = Zeroizing::new(password.to_owned());
        let hash_to_verify = record
            .as_ref()
            .map(|record| record.password_hash.clone())
            .unwrap_or_else(|| self.dummy_password_hash.to_string());
        let password_matches = self
            .verify_password_bounded(password, hash_to_verify)
            .await?;

        let Some(record) = record else {
            return Err(IdentityError::Unauthorized);
        };

        if !password_matches {
            if record.active {
                self.record_failed_login(&record.id, &record.password_hash)
                    .await?;
            }
            return Err(IdentityError::Unauthorized);
        }
        if !record.active {
            return Err(IdentityError::Unauthorized);
        }

        let (token, token_hash) = new_session_token();
        let principal = self
            .finalize_login(&record.id, &record.password_hash, &token_hash)
            .await?;

        Ok(Session {
            token,
            expires_in: SESSION_TTL_SECS,
            user: principal,
        })
    }

    /// Resolves a bearer token to the account's current state.
    ///
    /// The role, enabled flag, and department memberships are queried afresh on
    /// every call. Expired tokens and disabled accounts are unauthorized.
    pub async fn authenticate(&self, token: &str) -> IdentityResult<Principal> {
        if !is_valid_token(token) {
            return Err(IdentityError::Unauthorized);
        }
        let token_hash = hash_token(token);
        let now = now_unix();

        self.with_connection(move |connection| {
            let transaction =
                connection.transaction_with_behavior(TransactionBehavior::Deferred)?;
            let user_id: Option<String> = transaction
                .query_row(
                    "SELECT u.id
                     FROM identity_sessions AS s
                     JOIN identity_users AS u ON u.id = s.user_id
                     WHERE s.token_hash = ?1
                       AND s.expires_at > ?2
                       AND u.active = 1",
                    params![token_hash.as_slice(), now],
                    |row| row.get(0),
                )
                .optional()?;

            let user_id = user_id.ok_or(IdentityError::Unauthorized)?;
            let principal =
                load_principal(&transaction, &user_id)?.ok_or(IdentityError::Unauthorized)?;
            transaction.commit()?;
            Ok(principal)
        })
        .await
    }

    /// Revokes the supplied bearer token.
    pub async fn logout(&self, token: &str) -> IdentityResult<()> {
        if !is_valid_token(token) {
            return Err(IdentityError::Unauthorized);
        }
        let token_hash = hash_token(token);

        self.with_connection(move |connection| {
            let changed = connection.execute(
                "DELETE FROM identity_sessions WHERE token_hash = ?1",
                params![token_hash.as_slice()],
            )?;
            if changed == 0 {
                Err(IdentityError::Unauthorized)
            } else {
                Ok(())
            }
        })
        .await
    }

    async fn lookup_auth_record(&self, username: &str) -> IdentityResult<Option<AuthRecord>> {
        let username = username.to_owned();
        self.with_connection(move |connection| {
            let record = connection
                .query_row(
                    "SELECT id, password_hash, active, locked_until
                     FROM identity_users
                     WHERE username = ?1 COLLATE NOCASE",
                    params![username],
                    |row| {
                        Ok(AuthRecord {
                            id: row.get(0)?,
                            password_hash: row.get(1)?,
                            active: row.get::<_, i64>(2)? != 0,
                            locked_until: row.get(3)?,
                        })
                    },
                )
                .optional()?;
            Ok(record)
        })
        .await
    }

    async fn record_failed_login(
        &self,
        user_id: &str,
        expected_password_hash: &str,
    ) -> IdentityResult<()> {
        let user_id = user_id.to_owned();
        let expected_password_hash = expected_password_hash.to_owned();
        self.with_connection(move |connection| {
            let now = now_unix();
            let current_attempts: Option<i64> = connection
                .query_row(
                    "SELECT failed_attempts
                     FROM identity_users
                     WHERE id = ?1 AND password_hash = ?2 AND active = 1",
                    params![user_id, expected_password_hash],
                    |row| row.get(0),
                )
                .optional()?;
            let Some(current_attempts) = current_attempts else {
                return Ok(());
            };
            let attempts = current_attempts.saturating_add(1);
            let locked_until =
                (attempts >= MAX_LOGIN_FAILURES).then_some(now.saturating_add(LOGIN_LOCKOUT_SECS));
            connection.execute(
                "UPDATE identity_users
                 SET failed_attempts = ?1, locked_until = ?2, updated_at = ?3
                 WHERE id = ?4",
                params![attempts, locked_until, now, user_id],
            )?;
            Ok(())
        })
        .await
    }

    async fn finalize_login(
        &self,
        user_id: &str,
        expected_password_hash: &str,
        token_hash: &[u8; 32],
    ) -> IdentityResult<Principal> {
        let user_id = user_id.to_owned();
        let expected_password_hash = expected_password_hash.to_owned();
        let token_hash = *token_hash;

        self.with_connection(move |connection| {
            let transaction =
                connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let now = now_unix();
            let current: Option<(String, i64, Option<i64>)> = transaction
                .query_row(
                    "SELECT password_hash, active, locked_until
                     FROM identity_users WHERE id = ?1",
                    params![user_id],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )
                .optional()?;

            let Some((current_hash, active, locked_until)) = current else {
                return Err(IdentityError::Unauthorized);
            };
            if current_hash != expected_password_hash
                || active == 0
                || locked_until.is_some_and(|until| until > now)
            {
                return Err(IdentityError::Unauthorized);
            }

            transaction.execute(
                "UPDATE identity_users
                 SET failed_attempts = 0, locked_until = NULL, updated_at = ?1
                 WHERE id = ?2",
                params![now, user_id],
            )?;
            transaction.execute(
                "DELETE FROM identity_sessions WHERE user_id = ?1 AND expires_at <= ?2",
                params![user_id, now],
            )?;
            let expires_at = now.saturating_add(SESSION_TTL_SECS as i64);
            transaction.execute(
                "INSERT INTO identity_sessions (token_hash, user_id, created_at, expires_at)
                 VALUES (?1, ?2, ?3, ?4)",
                params![token_hash.as_slice(), user_id, now, expires_at],
            )?;

            let principal =
                load_principal(&transaction, &user_id)?.ok_or(IdentityError::Unauthorized)?;
            transaction.commit()?;
            Ok(principal)
        })
        .await
    }

    async fn with_connection<F, T>(&self, operation: F) -> IdentityResult<T>
    where
        F: FnOnce(&mut Connection) -> IdentityResult<T> + Send + 'static,
        T: Send + 'static,
    {
        let connection = Arc::clone(&self.connection);
        tokio::task::spawn_blocking(move || {
            let mut connection = connection.lock().map_err(|poisoned| {
                tracing::error!(error = %poisoned, "identity database lock was poisoned");
                IdentityError::Internal
            })?;
            operation(&mut connection)
        })
        .await?
    }
    /// Lists every account, including disabled accounts.
    pub async fn list_users(&self) -> IdentityResult<Vec<Principal>> {
        self.with_connection(move |connection| {
            let mut statement = connection
                .prepare("SELECT id FROM identity_users ORDER BY username COLLATE NOCASE, id")?;
            let ids = statement
                .query_map([], |row| row.get::<_, String>(0))?
                .collect::<std::result::Result<Vec<_>, _>>()?;

            let mut users = Vec::with_capacity(ids.len());
            for id in ids {
                users.push(load_principal(connection, &id)?.ok_or_else(|| {
                    tracing::error!(
                        user_id = id,
                        "identity user disappeared while listing users"
                    );
                    IdentityError::Internal
                })?);
            }
            Ok(users)
        })
        .await
    }

    /// Creates an enabled user with an immutable random UUID.
    pub async fn create_user(&self, input: CreateUser) -> IdentityResult<Principal> {
        let CreateUser {
            username,
            password,
            role,
            departments,
        } = input;
        let username = normalize_username(&username)?;
        let departments = normalize_departments(&departments)?;
        validate_password(&password)?;
        let password_hash = self.hash_new_password(password).await?;
        let user_id = Uuid::new_v4().to_string();

        self.with_connection(move |connection| {
            let transaction =
                connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let username_exists: bool = transaction.query_row(
                "SELECT EXISTS(
                    SELECT 1 FROM identity_users WHERE username = ?1 COLLATE NOCASE
                 )",
                params![username],
                |row| row.get(0),
            )?;
            if username_exists {
                return Err(IdentityError::Conflict(
                    "username already exists".to_owned(),
                ));
            }
            let department_ids = resolve_department_ids(&transaction, &departments)?;
            let now = now_unix();
            transaction.execute(
                "INSERT INTO identity_users (
                    id, username, password_hash, role, active,
                    failed_attempts, locked_until,
                    created_at, updated_at, password_changed_at
                 ) VALUES (?1, ?2, ?3, ?4, 1, 0, NULL, ?5, ?5, ?5)",
                params![user_id, username, password_hash, role.as_db(), now],
            )?;
            insert_user_departments(&transaction, &user_id, &department_ids)?;

            let principal =
                load_principal(&transaction, &user_id)?.ok_or(IdentityError::Internal)?;
            transaction.commit()?;
            Ok(principal)
        })
        .await
    }

    /// Updates an account. Supplying departments replaces all memberships.
    ///
    /// Changing the password or disabling the account revokes every outstanding
    /// session. The last enabled administrator cannot be disabled or demoted.
    pub async fn update_user(&self, id: Uuid, input: UpdateUser) -> IdentityResult<Principal> {
        let UpdateUser {
            password,
            role,
            active,
            departments,
        } = input;
        let departments = departments
            .as_deref()
            .map(normalize_departments)
            .transpose()?;
        let password_hash = match password {
            Some(password) => {
                validate_password(&password)?;
                Some(self.hash_new_password(password).await?)
            }
            None => None,
        };
        let user_id = id.to_string();

        self.with_connection(move |connection| {
            let transaction =
                connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let current: Option<(String, i64)> = transaction
                .query_row(
                    "SELECT role, active FROM identity_users WHERE id = ?1",
                    params![user_id],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()?;
            let Some((current_role, current_active)) = current else {
                return Err(IdentityError::NotFound("user not found".to_owned()));
            };
            let current_role = Role::from_db(&current_role)?;
            let current_active = current_active != 0;
            let new_role = role.unwrap_or(current_role);
            let new_active = active.unwrap_or(current_active);

            if current_role == Role::Admin
                && current_active
                && (new_role != Role::Admin || !new_active)
            {
                let other_admins: i64 = transaction.query_row(
                    "SELECT COUNT(*) FROM identity_users
                     WHERE role = 'admin' AND active = 1 AND id <> ?1",
                    params![user_id],
                    |row| row.get(0),
                )?;
                if other_admins == 0 {
                    return Err(IdentityError::Conflict(
                        "cannot remove the last enabled administrator".to_owned(),
                    ));
                }
            }

            let department_ids = departments
                .as_deref()
                .map(|departments| resolve_department_ids(&transaction, departments))
                .transpose()?;
            let now = now_unix();
            if let Some(password_hash) = password_hash.as_deref() {
                transaction.execute(
                    "UPDATE identity_users
                     SET password_hash = ?1, role = ?2, active = ?3,
                         failed_attempts = 0, locked_until = NULL,
                         password_changed_at = ?4, updated_at = ?4
                     WHERE id = ?5",
                    params![
                        password_hash,
                        new_role.as_db(),
                        i64::from(new_active),
                        now,
                        user_id
                    ],
                )?;
            } else {
                transaction.execute(
                    "UPDATE identity_users
                     SET role = ?1, active = ?2, updated_at = ?3
                     WHERE id = ?4",
                    params![new_role.as_db(), i64::from(new_active), now, user_id],
                )?;
            }

            if password_hash.is_some() || !new_active {
                transaction.execute(
                    "DELETE FROM identity_sessions WHERE user_id = ?1",
                    params![user_id],
                )?;
            }
            if let Some(department_ids) = department_ids.as_deref() {
                transaction.execute(
                    "DELETE FROM identity_user_departments WHERE user_id = ?1",
                    params![user_id],
                )?;
                insert_user_departments(&transaction, &user_id, department_ids)?;
            }

            let principal = load_principal(&transaction, &user_id)?
                .ok_or(IdentityError::NotFound("user not found".to_owned()))?;
            transaction.commit()?;
            Ok(principal)
        })
        .await
    }

    /// Lists departments in slug order.
    pub async fn list_departments(&self) -> IdentityResult<Vec<Department>> {
        self.with_connection(move |connection| {
            let mut statement = connection
                .prepare("SELECT id, slug, name FROM identity_departments ORDER BY slug")?;
            let records = statement
                .query_map([], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                    ))
                })?
                .collect::<std::result::Result<Vec<_>, _>>()?;

            records
                .into_iter()
                .map(|(id, slug, name)| {
                    Ok(Department {
                        id: parse_uuid(&id)?,
                        slug,
                        name,
                    })
                })
                .collect()
        })
        .await
    }

    /// Creates a department with an immutable random UUID.
    pub async fn create_department(&self, input: CreateDepartment) -> IdentityResult<Department> {
        let slug = normalize_slug(&input.slug)?;
        let name = normalize_department_name(&input.name)?;
        let id = Uuid::new_v4();

        self.with_connection(move |connection| {
            let transaction =
                connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let exists: bool = transaction.query_row(
                "SELECT EXISTS(SELECT 1 FROM identity_departments WHERE slug = ?1)",
                params![slug],
                |row| row.get(0),
            )?;
            if exists {
                return Err(IdentityError::Conflict(
                    "department slug already exists".to_owned(),
                ));
            }
            transaction.execute(
                "INSERT INTO identity_departments (id, slug, name, created_at)
                 VALUES (?1, ?2, ?3, ?4)",
                params![id.to_string(), slug, name, now_unix()],
            )?;
            transaction.commit()?;
            Ok(Department { id, slug, name })
        })
        .await
    }
}
fn initialize_schema(connection: &Connection) -> IdentityResult<()> {
    connection.execute_batch(
        r#"
        CREATE TABLE IF NOT EXISTS identity_meta (
            key TEXT PRIMARY KEY,
            value TEXT NOT NULL
        );

        CREATE TABLE IF NOT EXISTS identity_users (
            id TEXT PRIMARY KEY,
            username TEXT NOT NULL COLLATE NOCASE UNIQUE,
            password_hash TEXT NOT NULL,
            role TEXT NOT NULL CHECK (role IN ('user', 'admin')),
            active INTEGER NOT NULL CHECK (active IN (0, 1)),
            failed_attempts INTEGER NOT NULL DEFAULT 0 CHECK (failed_attempts >= 0),
            locked_until INTEGER,
            created_at INTEGER NOT NULL,
            updated_at INTEGER NOT NULL,
            password_changed_at INTEGER NOT NULL
        );

        CREATE TABLE IF NOT EXISTS identity_departments (
            id TEXT PRIMARY KEY,
            slug TEXT NOT NULL UNIQUE,
            name TEXT NOT NULL,
            created_at INTEGER NOT NULL
        );

        CREATE TABLE IF NOT EXISTS identity_user_departments (
            user_id TEXT NOT NULL REFERENCES identity_users(id) ON DELETE CASCADE,
            department_id TEXT NOT NULL REFERENCES identity_departments(id) ON DELETE RESTRICT,
            PRIMARY KEY (user_id, department_id)
        );

        CREATE TABLE IF NOT EXISTS identity_sessions (
            token_hash BLOB PRIMARY KEY CHECK (length(token_hash) = 32),
            user_id TEXT NOT NULL REFERENCES identity_users(id) ON DELETE CASCADE,
            created_at INTEGER NOT NULL,
            expires_at INTEGER NOT NULL
        );

        CREATE INDEX IF NOT EXISTS identity_sessions_user_id
            ON identity_sessions(user_id);
        CREATE INDEX IF NOT EXISTS identity_sessions_expires_at
            ON identity_sessions(expires_at);

        CREATE TRIGGER IF NOT EXISTS identity_users_id_immutable
        BEFORE UPDATE OF id ON identity_users
        WHEN OLD.id <> NEW.id
        BEGIN
            SELECT RAISE(ABORT, 'identity user id is immutable');
        END;

        CREATE TRIGGER IF NOT EXISTS identity_departments_id_immutable
        BEFORE UPDATE OF id ON identity_departments
        WHEN OLD.id <> NEW.id
        BEGIN
            SELECT RAISE(ABORT, 'identity department id is immutable');
        END;

        CREATE TRIGGER IF NOT EXISTS identity_departments_slug_immutable
        BEFORE UPDATE OF slug ON identity_departments
        WHEN OLD.slug <> NEW.slug
        BEGIN
            SELECT RAISE(ABORT, 'identity department slug is immutable');
        END;
        "#,
    )?;
    connection.execute(
        "INSERT OR IGNORE INTO identity_meta (key, value) VALUES ('schema_version', '1')",
        [],
    )?;
    Ok(())
}

fn bootstrap_if_empty(
    connection: &mut Connection,
    bootstrap_username: &str,
    bootstrap_password: &str,
) -> IdentityResult<()> {
    let has_users: bool = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM identity_users LIMIT 1)",
        [],
        |row| row.get(0),
    )?;
    if has_users {
        return Ok(());
    }

    let username = normalize_username(bootstrap_username)?;
    validate_password(bootstrap_password)?;
    let password_hash = hash_password(bootstrap_password)?;
    let user_id = Uuid::new_v4().to_string();

    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let has_users: bool = transaction.query_row(
        "SELECT EXISTS(SELECT 1 FROM identity_users LIMIT 1)",
        [],
        |row| row.get(0),
    )?;
    if !has_users {
        let now = now_unix();
        transaction.execute(
            "INSERT INTO identity_users (
                id, username, password_hash, role, active,
                failed_attempts, locked_until,
                created_at, updated_at, password_changed_at
             ) VALUES (?1, ?2, ?3, 'admin', 1, 0, NULL, ?4, ?4, ?4)",
            params![user_id, username, password_hash, now],
        )?;
    }
    transaction.commit()?;
    Ok(())
}

fn load_principal(connection: &Connection, user_id: &str) -> IdentityResult<Option<Principal>> {
    let record: Option<(String, String, String, i64)> = connection
        .query_row(
            "SELECT id, username, role, active
             FROM identity_users WHERE id = ?1",
            params![user_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .optional()?;
    let Some((id, username, role, active)) = record else {
        return Ok(None);
    };

    Ok(Some(Principal {
        id: parse_uuid(&id)?,
        username,
        role: Role::from_db(&role)?,
        active: active != 0,
        departments: load_departments_for_user(connection, &id)?,
    }))
}

fn load_departments_for_user(
    connection: &Connection,
    user_id: &str,
) -> IdentityResult<Vec<Department>> {
    let mut statement = connection.prepare(
        "SELECT d.id, d.slug, d.name
         FROM identity_departments AS d
         JOIN identity_user_departments AS membership
           ON membership.department_id = d.id
         WHERE membership.user_id = ?1
         ORDER BY d.slug",
    )?;
    let records = statement
        .query_map(params![user_id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;

    records
        .into_iter()
        .map(|(id, slug, name)| {
            Ok(Department {
                id: parse_uuid(&id)?,
                slug,
                name,
            })
        })
        .collect()
}

fn resolve_department_ids(
    connection: &Connection,
    slugs: &[String],
) -> IdentityResult<Vec<String>> {
    let mut ids = Vec::with_capacity(slugs.len());
    for slug in slugs {
        let id: Option<String> = connection
            .query_row(
                "SELECT id FROM identity_departments WHERE slug = ?1",
                params![slug],
                |row| row.get(0),
            )
            .optional()?;
        let id = id.ok_or_else(|| {
            IdentityError::NotFound(format!("department '{slug}' does not exist"))
        })?;
        ids.push(id);
    }
    Ok(ids)
}

fn insert_user_departments(
    connection: &Connection,
    user_id: &str,
    department_ids: &[String],
) -> IdentityResult<()> {
    for department_id in department_ids {
        connection.execute(
            "INSERT INTO identity_user_departments (user_id, department_id)
             VALUES (?1, ?2)",
            params![user_id, department_id],
        )?;
    }
    Ok(())
}

fn normalize_departments(slugs: &[String]) -> IdentityResult<Vec<String>> {
    let mut seen = HashSet::with_capacity(slugs.len());
    let mut normalized = Vec::with_capacity(slugs.len());
    for slug in slugs {
        let slug = normalize_slug(slug)?;
        if !seen.insert(slug.clone()) {
            return Err(IdentityError::Validation(
                "department list contains a duplicate slug".to_owned(),
            ));
        }
        normalized.push(slug);
    }
    Ok(normalized)
}

fn normalize_username(value: &str) -> IdentityResult<String> {
    let username = value.trim();
    if username.is_empty() {
        return Err(IdentityError::Validation(
            "username must not be empty".to_owned(),
        ));
    }
    if username.len() > MAX_USERNAME_BYTES {
        return Err(IdentityError::Validation(format!(
            "username must be at most {MAX_USERNAME_BYTES} bytes"
        )));
    }
    let mut characters = username.chars();
    let Some(first) = characters.next() else {
        return Err(IdentityError::Validation(
            "username must not be empty".to_owned(),
        ));
    };
    if !first.is_ascii_alphanumeric()
        || !characters.all(|character| {
            character.is_ascii_alphanumeric() || matches!(character, '.' | '_' | '-' | '@' | '+')
        })
    {
        return Err(IdentityError::Validation(
            "username must use ASCII letters, digits, and . _ - @ + only".to_owned(),
        ));
    }
    Ok(username.to_owned())
}

fn normalize_slug(value: &str) -> IdentityResult<String> {
    let slug = value.trim();
    if slug.is_empty() {
        return Err(IdentityError::Validation(
            "department slug must not be empty".to_owned(),
        ));
    }
    if slug.len() > MAX_SLUG_BYTES {
        return Err(IdentityError::Validation(format!(
            "department slug must be at most {MAX_SLUG_BYTES} bytes"
        )));
    }
    let mut characters = slug.chars();
    let Some(first) = characters.next() else {
        return Err(IdentityError::Validation(
            "department slug must not be empty".to_owned(),
        ));
    };
    if !first.is_ascii_lowercase()
        || !characters.all(|character| {
            character.is_ascii_lowercase()
                || character.is_ascii_digit()
                || matches!(character, '-' | '_')
        })
    {
        return Err(IdentityError::Validation(
            "department slug must start with a lower-case ASCII letter and contain only \
             lower-case ASCII letters, digits, hyphens, or underscores"
                .to_owned(),
        ));
    }
    Ok(slug.to_owned())
}

fn normalize_department_name(value: &str) -> IdentityResult<String> {
    let name = value.trim();
    if name.is_empty() {
        return Err(IdentityError::Validation(
            "department name must not be empty".to_owned(),
        ));
    }
    if name.len() > MAX_DEPARTMENT_NAME_BYTES {
        return Err(IdentityError::Validation(format!(
            "department name must be at most {MAX_DEPARTMENT_NAME_BYTES} bytes"
        )));
    }
    Ok(name.to_owned())
}

fn validate_password(password: &str) -> IdentityResult<()> {
    if password.chars().count() < MIN_PASSWORD_CHARS {
        return Err(IdentityError::Validation(format!(
            "password must contain at least {MIN_PASSWORD_CHARS} characters"
        )));
    }
    if password.len() > MAX_PASSWORD_BYTES {
        return Err(IdentityError::Validation(format!(
            "password must be at most {MAX_PASSWORD_BYTES} bytes"
        )));
    }
    Ok(())
}

impl IdentityStore {
    async fn hash_new_password(&self, password: String) -> IdentityResult<String> {
        let slot = Arc::clone(&self.password_slots)
            .acquire_owned()
            .await
            .map_err(|_| IdentityError::Internal)?;
        let password = Zeroizing::new(password);
        let result = tokio::task::spawn_blocking(move || {
            let _slot = slot;
            hash_password(password.as_str())
        })
        .await?;
        result
    }

    async fn verify_password_bounded(
        &self,
        password: Zeroizing<String>,
        password_hash: String,
    ) -> IdentityResult<bool> {
        let slot = Arc::clone(&self.password_slots)
            .acquire_owned()
            .await
            .map_err(|_| IdentityError::Internal)?;
        let result = tokio::task::spawn_blocking(move || {
            let _slot = slot;
            verify_password(password.as_str(), &password_hash)
        })
        .await?;
        result
    }
}

fn password_hasher() -> Argon2<'static> {
    let parameters = Params::new(ARGON_MEMORY_KIB, ARGON_ITERATIONS, ARGON_PARALLELISM, None)
        .expect("the fixed Argon2 parameters are valid");
    Argon2::new(Algorithm::Argon2id, Version::V0x13, parameters)
}

fn hash_password(password: &str) -> IdentityResult<String> {
    validate_password(password)?;
    let salt = SaltString::generate(&mut OsRng);
    password_hasher()
        .hash_password(password.as_bytes(), &salt)
        .map(|hash| hash.to_string())
        .map_err(|error| {
            tracing::error!(error = %error, "could not hash an identity password");
            IdentityError::Internal
        })
}

fn verify_password(password: &str, password_hash: &str) -> IdentityResult<bool> {
    let parsed = PasswordHash::new(password_hash).map_err(|error| {
        tracing::error!(error = %error, "identity stored an invalid password hash");
        IdentityError::Internal
    })?;
    match password_hasher().verify_password(password.as_bytes(), &parsed) {
        Ok(()) => Ok(true),
        Err(argon2::password_hash::Error::Password) => Ok(false),
        Err(error) => {
            tracing::error!(error = %error, "identity password verification failed");
            Err(IdentityError::Internal)
        }
    }
}

fn new_session_token() -> (String, [u8; 32]) {
    // Two UUIDv4 values provide 244 bits of random entropy while keeping the
    // token opaque and URL-safe.
    let token = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
    let token_hash = hash_token(&token);
    (token, token_hash)
}

fn hash_token(token: &str) -> [u8; 32] {
    let digest = Sha256::digest(token.as_bytes());
    let mut hash = [0_u8; 32];
    hash.copy_from_slice(&digest);
    hash
}

fn is_valid_token(token: &str) -> bool {
    token.len() == SESSION_TOKEN_LEN && token.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn parse_uuid(value: &str) -> IdentityResult<Uuid> {
    Uuid::parse_str(value).map_err(|error| {
        tracing::error!(error = %error, "identity database contained an invalid UUID");
        IdentityError::Internal
    })
}

fn now_unix() -> i64 {
    let seconds = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    seconds.min(i64::MAX as u64) as i64
}

fn restrict_database_permissions(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        if path != Path::new(":memory:") {
            match std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)) {
                Ok(()) => {}
                Err(error) => {
                    tracing::warn!(%error, "could not restrict identity database permissions");
                }
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    const BOOTSTRAP_PASSWORD: &str = "bootstrap-password-123";

    fn database_path(directory: &TempDir) -> PathBuf {
        directory.path().join("identity.sqlite")
    }

    async fn bootstrap_store(directory: &TempDir) -> (PathBuf, IdentityStore) {
        let path = database_path(directory);
        let store = IdentityStore::open(&path, "admin", BOOTSTRAP_PASSWORD)
            .await
            .unwrap();
        (path, store)
    }

    #[tokio::test]
    async fn bootstrap_persists_and_tokens_are_stored_hashed() {
        let directory = tempfile::tempdir().unwrap();
        let path = database_path(&directory);
        let store = IdentityStore::open(&path, "admin", BOOTSTRAP_PASSWORD)
            .await
            .unwrap();

        let session = store.login("admin", BOOTSTRAP_PASSWORD).await.unwrap();
        assert_eq!(session.user.role, Role::Admin);
        assert!(session.user.active);
        assert_eq!(session.expires_in, SESSION_TTL_SECS);

        let stored_hash: Vec<u8> = {
            let connection = store.connection.lock().unwrap();
            connection
                .query_row(
                    "SELECT token_hash FROM identity_sessions LIMIT 1",
                    [],
                    |row| row.get(0),
                )
                .unwrap()
        };
        assert_eq!(stored_hash, hash_token(&session.token).as_slice());
        assert_ne!(stored_hash, session.token.as_bytes());
        assert_eq!(
            store.authenticate(&session.token).await.unwrap().id,
            session.user.id
        );

        drop(store);
        // Existing databases ignore bootstrap credentials; they are only used
        // to create the very first account.
        let reopened = IdentityStore::open(&path, "someone-else", "short")
            .await
            .unwrap();
        assert!(reopened.login("ADMIN", BOOTSTRAP_PASSWORD).await.is_ok());

        {
            let connection = reopened.connection.lock().unwrap();
            connection
                .execute("UPDATE identity_sessions SET expires_at = 0", [])
                .unwrap();
        }
        assert_eq!(
            reopened.authenticate(&session.token).await,
            Err(IdentityError::Unauthorized)
        );
    }

    #[tokio::test]
    async fn rejects_weak_bootstrap_without_creating_users() {
        let directory = tempfile::tempdir().unwrap();
        let path = database_path(&directory);
        let error = IdentityStore::open(&path, "admin", "too-short")
            .await
            .unwrap_err();
        assert!(matches!(error, IdentityError::Validation(_)));

        let store = IdentityStore::open(&path, "admin", BOOTSTRAP_PASSWORD)
            .await
            .unwrap();
        assert_eq!(store.list_users().await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn updates_are_fresh_and_revoke_for_password_or_disable() {
        let directory = tempfile::tempdir().unwrap();
        let (_path, store) = bootstrap_store(&directory).await;
        let engineering = store
            .create_department(CreateDepartment {
                slug: "engineering".to_owned(),
                name: "Engineering".to_owned(),
            })
            .await
            .unwrap();
        let product = store
            .create_department(CreateDepartment {
                slug: "product".to_owned(),
                name: "Product".to_owned(),
            })
            .await
            .unwrap();
        assert!(matches!(
            store
                .create_department(CreateDepartment {
                    slug: "Engineering".to_owned(),
                    name: "Duplicate".to_owned(),
                })
                .await,
            Err(IdentityError::Validation(_))
        ));
        assert!(matches!(
            store
                .create_department(CreateDepartment {
                    slug: "engineering".to_owned(),
                    name: "Duplicate".to_owned(),
                })
                .await,
            Err(IdentityError::Conflict(_))
        ));

        let user = store
            .create_user(CreateUser {
                username: "bob".to_owned(),
                password: "bob-password-123".to_owned(),
                role: Role::User,
                departments: vec![engineering.slug.clone(), product.slug.clone()],
            })
            .await
            .unwrap();
        assert_eq!(user.departments, vec![engineering.clone(), product.clone()]);

        let session = store.login("BOB", "bob-password-123").await.unwrap();
        let current = store.authenticate(&session.token).await.unwrap();
        assert_eq!(current.role, Role::User);
        assert_eq!(current.departments, vec![engineering.clone(), product]);

        let promoted = store
            .update_user(
                user.id,
                UpdateUser {
                    role: Some(Role::Admin),
                    departments: Some(Vec::new()),
                    ..UpdateUser::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(promoted.role, Role::Admin);
        assert!(promoted.departments.is_empty());
        let current = store.authenticate(&session.token).await.unwrap();
        assert_eq!(current.role, Role::Admin);
        assert!(current.departments.is_empty());

        store
            .update_user(
                user.id,
                UpdateUser {
                    password: Some("new-bob-password-123".to_owned()),
                    ..UpdateUser::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(
            store.authenticate(&session.token).await,
            Err(IdentityError::Unauthorized)
        );
        assert!(store.login("bob", "bob-password-123").await.is_err());
        let new_session = store.login("bob", "new-bob-password-123").await.unwrap();

        store
            .update_user(
                user.id,
                UpdateUser {
                    active: Some(false),
                    ..UpdateUser::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(
            store.authenticate(&new_session.token).await,
            Err(IdentityError::Unauthorized)
        );
        assert_eq!(
            store.login("bob", "new-bob-password-123").await,
            Err(IdentityError::Unauthorized)
        );

        let users = store.list_users().await.unwrap();
        let bob = users
            .iter()
            .find(|principal| principal.id == user.id)
            .unwrap();
        assert!(!bob.active);
        assert_eq!(bob.role, Role::Admin);
    }

    #[tokio::test]
    async fn logout_revokes_only_the_current_token() {
        let directory = tempfile::tempdir().unwrap();
        let (_path, store) = bootstrap_store(&directory).await;
        let first = store.login("admin", BOOTSTRAP_PASSWORD).await.unwrap();
        let second = store.login("admin", BOOTSTRAP_PASSWORD).await.unwrap();

        store.logout(&first.token).await.unwrap();
        assert_eq!(
            store.authenticate(&first.token).await,
            Err(IdentityError::Unauthorized)
        );
        assert!(store.authenticate(&second.token).await.is_ok());
        assert_eq!(
            store.logout("not-a-token").await,
            Err(IdentityError::Unauthorized)
        );
    }

    #[tokio::test]
    async fn last_enabled_admin_cannot_be_demoted_or_disabled() {
        let directory = tempfile::tempdir().unwrap();
        let (_path, store) = bootstrap_store(&directory).await;
        let admin = store.list_users().await.unwrap().remove(0);

        assert!(matches!(
            store
                .update_user(
                    admin.id,
                    UpdateUser {
                        role: Some(Role::User),
                        ..UpdateUser::default()
                    },
                )
                .await,
            Err(IdentityError::Conflict(_))
        ));
        assert!(matches!(
            store
                .update_user(
                    admin.id,
                    UpdateUser {
                        active: Some(false),
                        ..UpdateUser::default()
                    },
                )
                .await,
            Err(IdentityError::Conflict(_))
        ));
        assert_eq!(store.list_users().await.unwrap()[0].role, Role::Admin);
        assert!(store.list_users().await.unwrap()[0].active);
    }

    #[tokio::test]
    async fn repeated_failures_temporarily_lock_the_account() {
        let directory = tempfile::tempdir().unwrap();
        let (_path, store) = bootstrap_store(&directory).await;

        for _ in 0..MAX_LOGIN_FAILURES {
            assert_eq!(
                store.login("admin", "wrong-password-123").await,
                Err(IdentityError::Unauthorized)
            );
        }
        assert_eq!(
            store.login("admin", BOOTSTRAP_PASSWORD).await,
            Err(IdentityError::TooManyRequests)
        );

        {
            let connection = store.connection.lock().unwrap();
            connection
                .execute(
                    "UPDATE identity_users SET locked_until = NULL WHERE username = 'admin'",
                    [],
                )
                .unwrap();
        }
        assert!(store.login("admin", BOOTSTRAP_PASSWORD).await.is_ok());
    }

    #[tokio::test]
    async fn concurrent_admin_demotions_leave_one_active_admin() {
        let directory = tempfile::tempdir().unwrap();
        let (_path, store) = bootstrap_store(&directory).await;
        let second = store
            .create_user(CreateUser {
                username: "second-admin".to_owned(),
                password: "second-admin-password".to_owned(),
                role: Role::Admin,
                departments: Vec::new(),
            })
            .await
            .unwrap();
        let users = store.list_users().await.unwrap();
        let first = users
            .iter()
            .find(|principal| principal.id != second.id)
            .unwrap()
            .clone();

        let store = Arc::new(store);
        let barrier = Arc::new(tokio::sync::Barrier::new(2));
        let first_task = {
            let store = Arc::clone(&store);
            let barrier = Arc::clone(&barrier);
            tokio::spawn(async move {
                barrier.wait().await;
                store
                    .update_user(
                        first.id,
                        UpdateUser {
                            role: Some(Role::User),
                            ..UpdateUser::default()
                        },
                    )
                    .await
            })
        };
        let second_task = {
            let store = Arc::clone(&store);
            let barrier = Arc::clone(&barrier);
            tokio::spawn(async move {
                barrier.wait().await;
                store
                    .update_user(
                        second.id,
                        UpdateUser {
                            role: Some(Role::User),
                            ..UpdateUser::default()
                        },
                    )
                    .await
            })
        };

        let (first_result, second_result) = tokio::join!(first_task, second_task);
        let results = [first_result.unwrap(), second_result.unwrap()];
        assert_eq!(results.iter().filter(|result| result.is_ok()).count(), 1);
        assert_eq!(
            results
                .iter()
                .filter(|result| matches!(result, Err(IdentityError::Conflict(_))))
                .count(),
            1
        );
        let active_admins = store
            .list_users()
            .await
            .unwrap()
            .into_iter()
            .filter(|principal| principal.role == Role::Admin && principal.active)
            .count();
        assert_eq!(active_admins, 1);
    }

    #[tokio::test]
    async fn creates_nested_database_directories() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory
            .path()
            .join("data")
            .join("settings")
            .join("identity.sqlite");
        let parent = path.parent().unwrap();
        assert!(!parent.exists());

        let store = IdentityStore::open(&path, "admin", BOOTSTRAP_PASSWORD)
            .await
            .unwrap();
        assert!(parent.is_dir());
        assert!(path.is_file());
        assert!(store.login("admin", BOOTSTRAP_PASSWORD).await.is_ok());
    }

    #[test]
    fn debug_output_redacts_tokens_and_passwords() {
        let user = Principal {
            id: Uuid::new_v4(),
            username: "admin".to_owned(),
            role: Role::Admin,
            active: true,
            departments: Vec::new(),
        };
        let session = Session {
            token: "session-token-must-not-appear".to_owned(),
            expires_in: SESSION_TTL_SECS,
            user,
        };
        let create = CreateUser {
            username: "new-user".to_owned(),
            password: "create-password-must-not-appear".to_owned(),
            role: Role::User,
            departments: Vec::new(),
        };
        let update = UpdateUser {
            password: Some("update-password-must-not-appear".to_owned()),
            ..UpdateUser::default()
        };

        let output = format!("{session:?} {create:?} {update:?}");
        assert!(!output.contains("session-token-must-not-appear"));
        assert!(!output.contains("create-password-must-not-appear"));
        assert!(!output.contains("update-password-must-not-appear"));
        assert!(output.contains(REDACTED));
    }
}
