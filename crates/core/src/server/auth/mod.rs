//! Optional service authentication. WebSockets and health checks remain public.
use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::OpenOptions;
use std::net::{IpAddr, SocketAddr};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};

use argon2::password_hash::{phc::PasswordHash, PasswordHasher, PasswordVerifier};
use argon2::Argon2;
use axum::extract::{ConnectInfo, Request, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json};
use chrono::Utc;
use rusqlite::{params, Connection, OptionalExtension};
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use tokio::sync::Semaphore;

use super::AppState;
use crate::config::AuthConfig;
use crate::file_lock::FileLock;

const COOKIE_PREFIX: &str = "videnoa_service_session";

#[derive(Clone)]
pub struct AuthService(Arc<Inner>);
struct Inner {
    database: Mutex<Database>,
    policy: RwLock<AuthConfig>,
    tasks: Arc<Semaphore>,
    password_set: Arc<AtomicBool>,
    _lock: FileLock,
}
struct Database {
    connection: Connection,
    // Per-instance session cookie name so Workers on the same host (different
    // ports) do not overwrite each other's cookies.
    cookie_name: String,
    failures: HashMap<RateLimitKey, VecDeque<i64>>,
    // Iroh endpoint ids that have authenticated with the current password keep
    // their own rate-limit bucket; all other iroh dialers share one bucket.
    // Mirrored in the `iroh_peers` table so a restart keeps them.
    known_iroh_peers: HashSet<videnoa_transport::EndpointId>,
    // Ephemeral bearer verifier, guarded by the credential transaction mutex. Never serialized.
    cached_password_digest: Option<[u8; 32]>,
    // Lock-free copy of "a credential is stored" for the Host check. It is set after a credential
    // commits and cleared before one is removed, so a stale read only makes the check stricter.
    password_set: Arc<AtomicBool>,
    #[cfg(test)]
    slow_verifications: usize,
}

#[derive(Debug)]
pub(super) enum AuthError {
    Unauthorized,
    Forbidden,
    Invalid,
    RateLimited,
    Unavailable,
    /// No password is set and the request named an untrusted Host; carries
    /// that Host.
    HostNotAllowed(String),
}
impl std::fmt::Display for AuthError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Authentication operation failed: {self:?}")
    }
}
impl std::error::Error for AuthError {}
impl From<rusqlite::Error> for AuthError {
    fn from(_: rusqlite::Error) -> Self {
        Self::Unavailable
    }
}
impl IntoResponse for AuthError {
    fn into_response(self) -> Response {
        let (status, message) = match self {
            Self::HostNotAllowed(authority) => return host_not_allowed(&authority),
            Self::Unauthorized => (StatusCode::UNAUTHORIZED, "Authentication required or password incorrect"),
            Self::Forbidden => (StatusCode::FORBIDDEN, "Request origin or CSRF token is invalid"),
            Self::Invalid => (StatusCode::BAD_REQUEST, "Passwords must match, contain 1 to 1024 UTF-8 bytes, contain no control characters, and not start or end with whitespace"),
            Self::RateLimited => (StatusCode::TOO_MANY_REQUESTS, "Too many incorrect passwords; try again later"),
            Self::Unavailable => (StatusCode::SERVICE_UNAVAILABLE, "Authentication storage unavailable"),
        };
        (
            status,
            [(header::CACHE_CONTROL, "no-store")],
            Json(json!({"error": message})),
        )
            .into_response()
    }
}
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
enum AuthPeer {
    Http(IpAddr),
    Iroh(videnoa_transport::EndpointId),
}
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
enum RateLimitKey {
    Http(IpAddr),
    IrohKnown(videnoa_transport::EndpointId),
    IrohUnknown,
}
impl std::str::FromStr for AuthPeer {
    type Err = std::net::AddrParseError;
    fn from_str(value: &str) -> Result<Self, Self::Err> {
        value.parse().map(Self::Http)
    }
}

/// Whether [`check_host`] trusted the Host a request named. A request from an
/// untrusted Host passes `check_host` while a password is set, and the
/// password may be removed before its authentication operation runs, so that
/// operation checks again with the password state it sees.
#[derive(Clone, Copy, Debug)]
pub(super) struct HostTrusted(bool);

#[derive(Clone)]
struct RequestContext {
    headers: HeaderMap,
    peer: Option<AuthPeer>,
    /// From [`HostTrusted`]; false when `check_host` did not run.
    host_trusted: bool,
}
impl RequestContext {
    fn new(
        headers: HeaderMap,
        peer: Option<ConnectInfo<SocketAddr>>,
        host: Option<HostTrusted>,
        state: &AppState,
    ) -> Self {
        Self {
            host_trusted: host.is_some_and(|host| host.0),
            headers,
            peer: peer.map(|p| {
                state
                    .inner
                    .iroh
                    .peers
                    .get(p.0)
                    .map_or(AuthPeer::Http(p.0.ip()), AuthPeer::Iroh)
            }),
        }
    }
    fn same_origin(&self) -> bool {
        let Some(host) = self.headers.get(header::HOST).and_then(|v| v.to_str().ok()) else {
            return false;
        };
        let Some(origin) = self
            .headers
            .get(header::ORIGIN)
            .and_then(|v| v.to_str().ok())
        else {
            return false;
        };
        let Ok(url) = url::Url::parse(origin) else {
            return false;
        };
        matches!(url.scheme(), "http" | "https")
            && url.origin().ascii_serialization() == format!("{}://{host}", url.scheme())
    }
    /// Refuses an untrusted Host while no password is set; see [`HostTrusted`].
    fn require_trusted_host(&self) -> Result<(), AuthError> {
        if self.host_trusted {
            return Ok(());
        }
        let authority = self
            .headers
            .get(header::HOST)
            .map(|value| String::from_utf8_lossy(value.as_bytes()).into_owned())
            .unwrap_or_default();
        Err(AuthError::HostNotAllowed(authority))
    }
    fn cookie(&self, name: &str) -> Option<&str> {
        videnoa_protocol::cookie_value(
            self.headers
                .get_all(header::COOKIE)
                .iter()
                .map(HeaderValue::as_bytes),
            name,
        )
    }
}
enum Action {
    Check {
        mutation: bool,
    },
    Session,
    Login {
        password: String,
    },
    SetPassword {
        password: String,
        confirmation: String,
    },
    Disable,
    Logout,
}
struct Reply {
    body: Value,
    cookie: Option<String>,
}
impl IntoResponse for Reply {
    fn into_response(self) -> Response {
        let mut response = Json(self.body).into_response();
        response
            .headers_mut()
            .insert(header::CACHE_CONTROL, "no-store".parse().unwrap());
        if let Some(cookie) = self.cookie {
            response
                .headers_mut()
                .insert(header::SET_COOKIE, cookie.parse().unwrap());
        }
        response
    }
}

fn digest(value: &str) -> String {
    hex::encode(Sha256::digest(value.as_bytes()))
}
fn random_token() -> String {
    format!(
        "{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    )
}
fn valid_password(value: &str) -> bool {
    !value.is_empty() && value.len() <= 1024 && !value.chars().any(char::is_control)
}
/// Rules for a password being set. HTTP strips leading and trailing
/// whitespace from header values, so such a password would sign in from the
/// browser but fail as a Bearer token. Sign-in keeps [`valid_password`] so a
/// password saved before this rule still works.
fn valid_new_password(value: &str) -> bool {
    valid_password(value) && value.trim() == value
}
fn valid_cookie_scope(value: &str) -> bool {
    !value.is_empty() && value.len() <= 64 && value.bytes().all(|b| b.is_ascii_hexdigit())
}
fn session_cookie(cookie_name: &str, policy: &AuthConfig, token: &str, clear: bool) -> String {
    format!(
        "{cookie_name}={token}; HttpOnly; SameSite=Strict; Path=/; Max-Age={}{}",
        if clear {
            0
        } else {
            policy.session_absolute_seconds
        },
        if policy.secure_cookie { "; Secure" } else { "" }
    )
}
fn open_database(dir: &Path) -> anyhow::Result<(FileLock, Connection)> {
    std::fs::create_dir_all(dir)?;
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(dir.join("auth.lock"))?;
    lock.try_lock().map_err(|_| {
        anyhow::anyhow!(
            "Authentication data is in use; stop this instance before resetting its password"
        )
    })?;
    let lock = FileLock::new(lock);
    let database_path = dir.join("auth.sqlite3");
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // Create privately before SQLite creates its WAL and shared-memory sidecars.
        OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .mode(0o600)
            .open(&database_path)?;
    }
    let connection = Connection::open(&database_path)?;
    connection.busy_timeout(std::time::Duration::from_secs(5))?;
    connection.execute_batch("PRAGMA journal_mode=WAL;
        CREATE TABLE IF NOT EXISTS credential (id INTEGER PRIMARY KEY CHECK(id=1), password_hash TEXT NOT NULL);
        CREATE TABLE IF NOT EXISTS sessions (token_digest TEXT PRIMARY KEY, csrf TEXT NOT NULL, fingerprint TEXT NOT NULL,
            created INTEGER NOT NULL, last_seen INTEGER NOT NULL, expires INTEGER NOT NULL, idle_expires INTEGER NOT NULL, secure INTEGER NOT NULL);
        CREATE TABLE IF NOT EXISTS instance (id INTEGER PRIMARY KEY CHECK(id=1), cookie_scope TEXT NOT NULL);
        CREATE TABLE IF NOT EXISTS iroh_peers (endpoint_id BLOB PRIMARY KEY);")?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        for name in ["auth.sqlite3", "auth.sqlite3-wal", "auth.sqlite3-shm"] {
            let path = dir.join(name);
            if path.exists() {
                std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
            }
        }
    }
    Ok((lock, connection))
}
/// Removes only authentication state. Fails while an instance owns this data directory.
pub fn reset(dir: &Path) -> anyhow::Result<()> {
    let (_lock, mut connection) = open_database(dir)?;
    let config_path = crate::config::config_path(dir);
    if config_path.exists() {
        let mut config = crate::config::AppConfig::load_from_path(&config_path)?;
        if config.iroh.enabled {
            config.iroh.enabled = false;
            config.save_to_path(&config_path)?;
        }
    }
    let transaction = connection.transaction()?;
    transaction.execute("DELETE FROM credential", [])?;
    transaction.execute("DELETE FROM sessions", [])?;
    transaction.execute("DELETE FROM iroh_peers", [])?;
    transaction.commit()?;
    Ok(())
}
fn load_known_iroh_peers(
    conn: &Connection,
) -> anyhow::Result<HashSet<videnoa_transport::EndpointId>> {
    let mut statement = conn.prepare("SELECT endpoint_id FROM iroh_peers")?;
    let rows = statement.query_map([], |row| row.get::<_, Vec<u8>>(0))?;
    let mut peers = HashSet::new();
    for row in rows {
        let bytes = row?;
        if let Some(id) = <[u8; 32]>::try_from(bytes.as_slice())
            .ok()
            .and_then(|bytes| videnoa_transport::EndpointId::from_bytes(&bytes).ok())
        {
            peers.insert(id);
        }
    }
    Ok(peers)
}
fn load_or_create_cookie_name(conn: &Connection) -> anyhow::Result<String> {
    let scope = match conn
        .query_row("SELECT cookie_scope FROM instance WHERE id=1", [], |r| {
            r.get::<_, String>(0)
        })
        .optional()?
    {
        Some(scope) => {
            anyhow::ensure!(
                valid_cookie_scope(&scope),
                "Invalid stored authentication instance"
            );
            scope
        }
        None => {
            let scope = uuid::Uuid::new_v4().simple().to_string();
            conn.execute(
                "INSERT INTO instance (id, cookie_scope) VALUES (1, ?)",
                [&scope],
            )?;
            scope
        }
    };
    Ok(format!("{COOKIE_PREFIX}_{scope}"))
}
impl AuthService {
    pub fn open(dir: &Path, policy: AuthConfig) -> anyhow::Result<Self> {
        policy.validate()?;
        let (lock, mut connection) = open_database(dir)?;
        // The policy may have changed while the service was stopped.
        reconcile_sessions(&mut connection, &policy, Utc::now().timestamp())?;
        let cookie_name = load_or_create_cookie_name(&connection)?;
        let known_iroh_peers = load_known_iroh_peers(&connection)?;
        let stored = stored_hash(&connection)?;
        if let Some(hash) = &stored {
            let parsed = PasswordHash::new(hash)
                .map_err(|_| anyhow::anyhow!("Invalid stored authentication credential"))?;
            anyhow::ensure!(
                parsed.algorithm.as_str() == "argon2id"
                    && parsed.salt.is_some()
                    && parsed.hash.is_some(),
                "Invalid stored authentication credential"
            );
        }
        let password_set = Arc::new(AtomicBool::new(stored.is_some()));
        Ok(Self(Arc::new(Inner {
            database: Mutex::new(Database {
                connection,
                cookie_name,
                failures: HashMap::new(),
                known_iroh_peers,
                cached_password_digest: None,
                password_set: password_set.clone(),
                #[cfg(test)]
                slow_verifications: 0,
            }),
            policy: RwLock::new(policy),
            tasks: Arc::new(Semaphore::new(2)),
            password_set,
            _lock: lock,
        })))
    }
    pub(super) fn password_enabled(&self) -> Result<bool, AuthError> {
        let db = self.0.database.lock().map_err(|_| AuthError::Unavailable)?;
        Ok(stored_hash(&db.connection)?.is_some())
    }

    pub(super) async fn verify_tunnel(
        &self,
        peer: videnoa_transport::EndpointId,
        password: String,
    ) -> Result<(), videnoa_transport::TunnelError> {
        use videnoa_transport::TunnelError;
        let inner = self.0.clone();
        let permit = inner
            .tasks
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| TunnelError::Unavailable)?;
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            let mut db = inner.database.lock().map_err(|_| AuthError::Unavailable)?;
            let hash = stored_hash(&db.connection)?.ok_or(AuthError::Unauthorized)?;
            let mut headers = HeaderMap::new();
            let mut value =
                axum::http::HeaderValue::from_bytes(format!("Bearer {password}").as_bytes())
                    .map_err(|_| AuthError::Unauthorized)?;
            value.set_sensitive(true);
            headers.insert(header::AUTHORIZATION, value);
            let context = RequestContext {
                headers,
                peer: Some(AuthPeer::Iroh(peer)),
                // A tunnel always needs the password checked above.
                host_trusted: false,
            };
            let policy = inner
                .policy
                .read()
                .map_err(|_| AuthError::Unavailable)?
                .clone();
            db.authenticate(&context, &hash, &policy, false).map(|_| ())
        })
        .await
        .map_err(|_| TunnelError::Unavailable)?
        .map_err(|error| match error {
            AuthError::RateLimited => TunnelError::RateLimited,
            AuthError::Unavailable => TunnelError::Unavailable,
            _ => TunnelError::Unauthorized,
        })
    }

    pub(super) fn reconfigure(&self, policy: AuthConfig) -> anyhow::Result<()> {
        policy.validate()?;
        // Under the database lock, as `execute` reads the policy, so no
        // operation sees the new policy before the sessions match it.
        let mut database = self
            .0
            .database
            .lock()
            .map_err(|_| anyhow::anyhow!("Authentication storage unavailable"))?;
        reconcile_sessions(&mut database.connection, &policy, Utc::now().timestamp())?;
        *self
            .0
            .policy
            .write()
            .map_err(|_| anyhow::anyhow!("Authentication policy unavailable"))? = policy;
        Ok(())
    }
    async fn execute(&self, context: RequestContext, action: Action) -> Result<Reply, AuthError> {
        let permit = self
            .0
            .tasks
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| AuthError::Unavailable)?;
        let inner = self.0.clone();
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            let mut database = inner.database.lock().map_err(|_| AuthError::Unavailable)?;
            let policy = inner
                .policy
                .read()
                .map_err(|_| AuthError::Unavailable)?
                .clone();
            database.perform(&context, action, &policy)
        })
        .await
        .map_err(|_| AuthError::Unavailable)?
    }
}
/// Makes the stored sessions match `policy` for good: deletes those issued
/// for the other `secure_cookie` setting, clamps every deadline to the
/// policy's limits and deletes the sessions that have expired. Checking the
/// limits only when a session is used would let a session left unused while
/// the policy was stricter come back once the policy is relaxed again.
fn reconcile_sessions(
    connection: &mut Connection,
    policy: &AuthConfig,
    now: i64,
) -> rusqlite::Result<()> {
    let transaction = connection.transaction()?;
    transaction.execute(
        "DELETE FROM sessions WHERE secure != ?",
        [policy.secure_cookie],
    )?;
    transaction.execute(
        "UPDATE sessions SET
            expires = MIN(expires, created + ?1),
            idle_expires = MIN(idle_expires, last_seen + ?2, created + ?1)",
        params![
            policy.session_absolute_seconds as i64,
            policy.session_idle_seconds as i64
        ],
    )?;
    transaction.execute(
        "DELETE FROM sessions WHERE expires <= ?1 OR idle_expires <= ?1",
        [now],
    )?;
    transaction.commit()
}
fn stored_hash(conn: &Connection) -> Result<Option<String>, AuthError> {
    Ok(conn
        .query_row("SELECT password_hash FROM credential WHERE id=1", [], |r| {
            r.get(0)
        })
        .optional()?)
}
#[derive(Default)]
struct Identity {
    csrf: Option<String>,
    expires: Option<i64>,
    idle_expires: Option<i64>,
}
impl Database {
    fn rate_limit_key(&self, peer: AuthPeer) -> RateLimitKey {
        match peer {
            AuthPeer::Http(ip) => RateLimitKey::Http(ip),
            AuthPeer::Iroh(id) if self.known_iroh_peers.contains(&id) => {
                RateLimitKey::IrohKnown(id)
            }
            AuthPeer::Iroh(_) => RateLimitKey::IrohUnknown,
        }
    }
    /// Gives `id` its own rate-limit bucket from now on, across restarts.
    /// Returns false when it already had one.
    fn remember_iroh_peer(&mut self, id: videnoa_transport::EndpointId) -> bool {
        if !self.known_iroh_peers.insert(id) {
            return false;
        }
        if let Err(error) = self.connection.execute(
            "INSERT OR IGNORE INTO iroh_peers (endpoint_id) VALUES (?)",
            [id.as_bytes().as_slice()],
        ) {
            tracing::warn!(%error, "could not store a known iroh peer");
        }
        true
    }
    /// Drops failures older than the 300 s window and refuses a peer that
    /// already has five.
    fn check_rate_limit(&mut self, peer: AuthPeer, now: i64) -> Result<(), AuthError> {
        let key = self.rate_limit_key(peer);
        self.failures.retain(|_, times| {
            times.retain(|time| *time > now - 300);
            !times.is_empty()
        });
        if self
            .failures
            .get(&key)
            .is_some_and(|times| times.len() >= 5)
        {
            return Err(AuthError::RateLimited);
        }
        Ok(())
    }
    fn verify(
        &mut self,
        context: &RequestContext,
        password: &str,
        hash: &str,
    ) -> Result<(), AuthError> {
        let peer = context.peer.ok_or(AuthError::Unavailable)?;
        let now = Utc::now().timestamp();
        self.check_rate_limit(peer, now)?;
        #[cfg(test)]
        {
            self.slow_verifications += 1;
        }
        let parsed = PasswordHash::new(hash).map_err(|_| AuthError::Unavailable)?;
        if valid_password(password)
            && Argon2::default()
                .verify_password(password.as_bytes(), &parsed)
                .is_ok()
        {
            match peer {
                AuthPeer::Http(ip) => {
                    self.failures.remove(&RateLimitKey::Http(ip));
                }
                AuthPeer::Iroh(id) => {
                    // Move a newly recognized iroh peer to its own bucket without
                    // clearing failures accumulated by other unknown peers.
                    if !self.remember_iroh_peer(id) {
                        self.failures.remove(&RateLimitKey::IrohKnown(id));
                    }
                }
            }
            Ok(())
        } else {
            let key = self.rate_limit_key(peer);
            self.failures.entry(key).or_default().push_back(now);
            Err(AuthError::Unauthorized)
        }
    }
    fn authenticate(
        &mut self,
        context: &RequestContext,
        hash: &str,
        policy: &AuthConfig,
        mutation: bool,
    ) -> Result<Identity, AuthError> {
        if let Some(value) = context.headers.get(header::AUTHORIZATION) {
            let password = std::str::from_utf8(value.as_bytes())
                .ok()
                .and_then(|s| s.strip_prefix("Bearer "))
                .ok_or(AuthError::Unauthorized)?;
            // Check the limiter before the cache, as the Controller does, so a
            // limited peer cannot test guesses at SHA-256 speed.
            if let Some(peer) = context.peer {
                self.check_rate_limit(peer, Utc::now().timestamp())?;
            }
            let incoming: [u8; 32] = Sha256::digest(password.as_bytes()).into();
            let cached_match = self
                .cached_password_digest
                .as_ref()
                .is_some_and(|cached| bool::from(cached.ct_eq(&incoming)));
            // Do not clear failures on a cache hit: a polling client sharing a
            // peer address (such as behind a reverse proxy) would otherwise
            // reset an attacker's failure window. Only full Argon2 verification
            // clears failures, matching the Controller.
            if cached_match {
                if let Some(AuthPeer::Iroh(id)) = context.peer {
                    self.remember_iroh_peer(id);
                }
            } else {
                self.verify(context, password, hash)?;
                self.cached_password_digest = Some(incoming);
            }
            return Ok(Identity::default());
        }
        let token = context
            .cookie(&self.cookie_name)
            .ok_or(AuthError::Unauthorized)?;
        let token_digest = digest(token);
        type SessionRow = (String, String, i64, i64, i64, i64, bool);
        let row: Option<SessionRow> = self.connection.query_row("SELECT csrf, fingerprint, created, last_seen, expires, idle_expires, secure FROM sessions WHERE token_digest=?", [&token_digest], |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?,r.get(4)?,r.get(5)?,r.get(6)?))).optional()?;
        let (csrf, fingerprint, created, last_seen, expires, idle_expires, secure) =
            row.ok_or(AuthError::Unauthorized)?;
        let now = Utc::now().timestamp();
        let expires = expires.min(created.saturating_add(policy.session_absolute_seconds as i64));
        let idle_expires =
            idle_expires.min(last_seen.saturating_add(policy.session_idle_seconds as i64));
        if fingerprint != digest(hash)
            || secure != policy.secure_cookie
            || now >= expires
            || now >= idle_expires
        {
            self.connection
                .execute("DELETE FROM sessions WHERE token_digest=?", [&token_digest])?;
            return Err(AuthError::Unauthorized);
        }
        if mutation
            && (!context.same_origin()
                || context
                    .headers
                    .get("x-csrf-token")
                    .and_then(|v| v.to_str().ok())
                    != Some(csrf.as_str()))
        {
            return Err(AuthError::Forbidden);
        }
        let idle_expires = expires.min(now.saturating_add(policy.session_idle_seconds as i64));
        self.connection.execute(
            "UPDATE sessions SET last_seen=?, expires=?, idle_expires=? WHERE token_digest=?",
            params![now, expires, idle_expires, token_digest],
        )?;
        Ok(Identity {
            csrf: Some(csrf),
            expires: Some(expires),
            idle_expires: Some(idle_expires),
        })
    }
    fn issue(&mut self, hash: &str, policy: &AuthConfig) -> Result<Reply, AuthError> {
        let now = Utc::now().timestamp();
        let expires = now
            .checked_add(policy.session_absolute_seconds as i64)
            .ok_or(AuthError::Unavailable)?;
        let idle_expires = now
            .checked_add(policy.session_idle_seconds as i64)
            .ok_or(AuthError::Unavailable)?;
        let token = random_token();
        let csrf = random_token();
        self.connection.execute(
            "DELETE FROM sessions WHERE expires<=? OR idle_expires<=?",
            params![now, now],
        )?;
        self.connection.execute(
            "INSERT INTO sessions VALUES (?,?,?,?,?,?,?,?)",
            params![
                digest(&token),
                csrf,
                digest(hash),
                now,
                now,
                expires,
                idle_expires,
                policy.secure_cookie
            ],
        )?;
        Ok(Reply {
            body: json!({"password_enabled":true,"authenticated":true,"csrf_token":csrf,"expires_at":expires,"idle_expires_at":idle_expires}),
            cookie: Some(session_cookie(&self.cookie_name, policy, &token, false)),
        })
    }
    fn perform(
        &mut self,
        context: &RequestContext,
        action: Action,
        policy: &AuthConfig,
    ) -> Result<Reply, AuthError> {
        let hash = stored_hash(&self.connection)?;
        match action {
            Action::Check { mutation } => {
                if let Some(hash) = hash {
                    self.authenticate(context, &hash, policy, mutation)?;
                } else {
                    context.require_trusted_host()?;
                }
                Ok(Reply {
                    body: Value::Null,
                    cookie: None,
                })
            }
            Action::Session => {
                let identity = hash
                    .as_ref()
                    .map(|hash| self.authenticate(context, hash, policy, false));
                let identity = match identity {
                    Some(Ok(identity)) => Some(identity),
                    Some(Err(AuthError::Unauthorized)) | None => None,
                    Some(Err(error)) => return Err(error),
                };
                Ok(Reply {
                    body: json!({"password_enabled":hash.is_some(),"authenticated":identity.is_some(),"csrf_token":identity.as_ref().and_then(|v|v.csrf.as_ref()),"expires_at":identity.as_ref().and_then(|v|v.expires),"idle_expires_at":identity.and_then(|v|v.idle_expires)}),
                    cookie: None,
                })
            }
            Action::Login { password } => {
                if !context.same_origin() {
                    return Err(AuthError::Forbidden);
                }
                let hash = hash.ok_or(AuthError::Unauthorized)?;
                self.verify(context, &password, &hash)?;
                self.issue(&hash, policy)
            }
            Action::SetPassword {
                password,
                confirmation,
            } => {
                if let Some(hash) = &hash {
                    self.authenticate(context, hash, policy, true)?;
                } else {
                    context.require_trusted_host()?;
                    if !context.same_origin() {
                        return Err(AuthError::Forbidden);
                    }
                }
                if !valid_new_password(&password) || password != confirmation {
                    return Err(AuthError::Invalid);
                }
                let hash = Argon2::default()
                    .hash_password(password.as_bytes())
                    .map_err(|_| AuthError::Unavailable)?
                    .to_string();
                // Issue and credential rotation commit together, including session revocation.
                self.connection.execute_batch("BEGIN IMMEDIATE")?;
                let result = (|| {
                    self.connection.execute("INSERT INTO credential VALUES (1,?) ON CONFLICT(id) DO UPDATE SET password_hash=excluded.password_hash", [&hash])?;
                    self.connection.execute("DELETE FROM sessions", [])?;
                    self.connection.execute("DELETE FROM iroh_peers", [])?;
                    if let Some(AuthPeer::Iroh(id)) = context.peer {
                        self.connection.execute(
                            "INSERT INTO iroh_peers (endpoint_id) VALUES (?)",
                            [id.as_bytes().as_slice()],
                        )?;
                    }
                    self.issue(&hash, policy)
                })();
                match result {
                    Ok(reply) => {
                        // A failed COMMIT can leave the transaction open, which
                        // would block every later credential change.
                        if let Err(error) = self.connection.execute_batch("COMMIT") {
                            let _ = self.connection.execute_batch("ROLLBACK");
                            return Err(error.into());
                        }
                        self.password_set.store(true, Ordering::SeqCst);
                        self.cached_password_digest =
                            Some(Sha256::digest(password.as_bytes()).into());
                        self.failures.clear();
                        self.known_iroh_peers.clear();
                        if let Some(AuthPeer::Iroh(id)) = context.peer {
                            self.known_iroh_peers.insert(id);
                        }
                        Ok(reply)
                    }
                    Err(error) => {
                        let _ = self.connection.execute_batch("ROLLBACK");
                        Err(error)
                    }
                }
            }
            Action::Disable => {
                if let Some(hash) = &hash {
                    self.authenticate(context, hash, policy, true)?;
                } else if !context.same_origin() {
                    return Err(AuthError::Forbidden);
                }
                self.password_set.store(false, Ordering::SeqCst);
                let result = (|| {
                    let transaction = self.connection.transaction()?;
                    transaction.execute("DELETE FROM credential", [])?;
                    transaction.execute("DELETE FROM sessions", [])?;
                    transaction.execute("DELETE FROM iroh_peers", [])?;
                    transaction.commit()
                })();
                if let Err(error) = result {
                    self.password_set.store(hash.is_some(), Ordering::SeqCst);
                    return Err(error.into());
                }
                self.cached_password_digest = None;
                self.failures.clear();
                self.known_iroh_peers.clear();
                Ok(Reply {
                    body: json!({"password_enabled":false,"authenticated":false}),
                    cookie: Some(session_cookie(&self.cookie_name, policy, "", true)),
                })
            }
            Action::Logout => {
                if let Some(hash) = hash {
                    self.authenticate(context, &hash, policy, true)?;
                } else if !context.same_origin() {
                    return Err(AuthError::Forbidden);
                }
                if let Some(token) = context.cookie(&self.cookie_name) {
                    self.connection
                        .execute("DELETE FROM sessions WHERE token_digest=?", [digest(token)])?;
                }
                Ok(Reply {
                    body: json!({"logged_out":true}),
                    cookie: Some(session_cookie(&self.cookie_name, policy, "", true)),
                })
            }
        }
    }
}
fn service(state: &AppState) -> Result<&AuthService, AuthError> {
    state
        .inner
        .auth
        .as_ref()
        .map_err(|_| AuthError::Unavailable)
}
pub(super) async fn protect(
    State(state): State<AppState>,
    request: Request,
    next: Next,
) -> Response {
    let context = RequestContext::new(
        request.headers().clone(),
        request
            .extensions()
            .get::<ConnectInfo<SocketAddr>>()
            .copied(),
        request.extensions().get::<HostTrusted>().copied(),
        &state,
    );
    let action = Action::Check {
        mutation: !matches!(
            *request.method(),
            axum::http::Method::GET | axum::http::Method::HEAD | axum::http::Method::OPTIONS
        ),
    };
    match service(&state) {
        Ok(auth) => match auth.execute(context, action).await {
            Ok(_) => next.run(request).await,
            Err(error) => error.into_response(),
        },
        Err(error) => error.into_response(),
    }
}

#[cfg(unix)]
fn machine_hostname() -> Option<String> {
    let mut buffer = [0u8; 256];
    // SAFETY: the pointer and length describe a writable buffer owned by this frame.
    if unsafe { libc::gethostname(buffer.as_mut_ptr().cast(), buffer.len()) } != 0 {
        return None;
    }
    // A truncated name has no NUL terminator and is rejected here.
    let name = std::ffi::CStr::from_bytes_until_nul(&buffer).ok()?;
    name.to_str().ok().map(str::to_owned)
}
#[cfg(windows)]
fn machine_hostname() -> Option<String> {
    std::env::var("COMPUTERNAME").ok()
}
#[cfg(not(any(unix, windows)))]
fn machine_hostname() -> Option<String> {
    None
}
/// The full host name, its first label, and `<first label>.local` (mDNS), lowercased.
fn machine_names(hostname: Option<String>) -> Vec<String> {
    let full = hostname
        .unwrap_or_default()
        .trim_end_matches('.')
        .to_ascii_lowercase();
    let short = full.split('.').next().unwrap_or_default().to_owned();
    if short.is_empty() {
        return Vec::new();
    }
    let mut names = Vec::new();
    for name in [full, short.clone(), format!("{short}.local")] {
        if !names.contains(&name) {
            names.push(name);
        }
    }
    names
}
fn local_machine_names() -> &'static [String] {
    static NAMES: std::sync::OnceLock<Vec<String>> = std::sync::OnceLock::new();
    NAMES.get_or_init(|| machine_names(machine_hostname()))
}
/// Whether an open-access request may name `authority` in its Host header.
///
/// A DNS-rebinding page reaches this server under the attacker's own domain, so that domain
/// appears in Host (and in a matching Origin). IP literals and loopback names cannot be
/// rebound; other names must be this machine's own or listed in `server.allowed_hosts`.
fn host_allowed(authority: &str, machine_names: &[String], allowed_hosts: &[String]) -> bool {
    if !authority
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '.' | '_' | ':' | '[' | ']'))
    {
        return false;
    }
    let Ok(url) = url::Url::parse(&format!("http://{authority}/")) else {
        return false;
    };
    match url.host() {
        Some(url::Host::Ipv4(_) | url::Host::Ipv6(_)) => true,
        Some(url::Host::Domain(domain)) => {
            let name = domain.trim_end_matches('.');
            name == "localhost"
                || name.ends_with(".localhost")
                || machine_names.iter().any(|known| known == name)
                || allowed_hosts
                    .iter()
                    .any(|known| known.trim_end_matches('.').eq_ignore_ascii_case(name))
        }
        None => false,
    }
}
/// Rejects requests addressed to an untrusted Host while no password is set.
///
/// Covers every API route, including the public WebSocket, health and authentication routes,
/// so a rebinding page can neither use the open API nor claim the first password. With a
/// password set, cookies (SameSite, Origin and CSRF checks) and Bearer credentials already
/// stop rebinding, and behaviour is unchanged. The iroh tunnel requires a password.
pub(super) async fn check_host(
    State(state): State<AppState>,
    mut request: Request,
    next: Next,
) -> Response {
    // Browsers always send Host, so a request without one is not a rebinding attempt.
    let authority = match request.headers().get(header::HOST) {
        Some(value) => String::from_utf8_lossy(value.as_bytes()).into_owned(),
        None => match request.uri().authority() {
            Some(authority) => authority.to_string(),
            None => {
                request.extensions_mut().insert(HostTrusted(true));
                return next.run(request).await;
            }
        },
    };
    let trusted = host_allowed(
        &authority,
        local_machine_names(),
        &state.inner.config.read().await.server.allowed_hosts,
    );
    request.extensions_mut().insert(HostTrusted(trusted));
    if trusted {
        return next.run(request).await;
    }
    match service(&state) {
        Ok(auth) if auth.0.password_set.load(Ordering::SeqCst) => return next.run(request).await,
        Ok(_) => {}
        Err(error) => return error.into_response(),
    }
    host_not_allowed(&authority)
}
/// The 403 for a request that named an untrusted Host while no password is set.
fn host_not_allowed(authority: &str) -> Response {
    let message = format!(
        "Host \"{authority}\" is not allowed while no password is set. Add its host name to \
         server.allowed_hosts in config.toml and restart, or set a password."
    );
    // The code tells a Controller the credentials are not at fault.
    (
        StatusCode::FORBIDDEN,
        [(header::CACHE_CONTROL, "no-store")],
        Json(json!({"error": message, "code": "host_not_allowed"})),
    )
        .into_response()
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct PasswordInput {
    password: String,
    password_confirmation: String,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct LoginInput {
    password: String,
}
macro_rules! simple_handler {
    ($name:ident, $action:expr) => {
        pub(super) async fn $name(
            State(state): State<AppState>,
            peer: Option<Extension<ConnectInfo<SocketAddr>>>,
            host: Option<Extension<HostTrusted>>,
            headers: HeaderMap,
        ) -> Response {
            match service(&state) {
                Ok(auth) => match auth
                    .execute(
                        RequestContext::new(headers, peer.map(|v| v.0), host.map(|v| v.0), &state),
                        $action,
                    )
                    .await
                {
                    Ok(reply) => reply.into_response(),
                    Err(error) => error.into_response(),
                },
                Err(error) => error.into_response(),
            }
        }
    };
}
simple_handler!(session, Action::Session);
simple_handler!(logout, Action::Logout);
pub(super) async fn disable(
    State(state): State<AppState>,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    host: Option<Extension<HostTrusted>>,
    through_iroh: Option<Extension<super::iroh::ThroughIroh>>,
    headers: HeaderMap,
) -> Response {
    if let Err(error) = super::iroh::refuse_through_iroh(through_iroh) {
        return error.into_response();
    }
    let _settings = state.inner.settings_lock.lock().await;
    let context = RequestContext::new(headers, peer.map(|v| v.0), host.map(|v| v.0), &state);
    let result = async {
        let auth = service(&state)?;
        auth.execute(context.clone(), Action::Check { mutation: true })
            .await?;
        state
            .disable_iroh_persisted()
            .await
            .map_err(|_| AuthError::Unavailable)?;
        auth.execute(context, Action::Disable).await
    }
    .await;
    match result {
        Ok(reply) => reply.into_response(),
        Err(error) => error.into_response(),
    }
}
pub(super) async fn login(
    State(state): State<AppState>,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    host: Option<Extension<HostTrusted>>,
    headers: HeaderMap,
    Json(input): Json<LoginInput>,
) -> Response {
    match service(&state) {
        Ok(auth) => match auth
            .execute(
                RequestContext::new(headers, peer.map(|v| v.0), host.map(|v| v.0), &state),
                Action::Login {
                    password: input.password,
                },
            )
            .await
        {
            Ok(reply) => reply.into_response(),
            Err(error) => error.into_response(),
        },
        Err(error) => error.into_response(),
    }
}
pub(super) async fn set_password(
    State(state): State<AppState>,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    host: Option<Extension<HostTrusted>>,
    headers: HeaderMap,
    Json(input): Json<PasswordInput>,
) -> Response {
    let _settings = state.inner.settings_lock.lock().await;
    match service(&state) {
        Ok(auth) => match auth
            .execute(
                RequestContext::new(headers, peer.map(|v| v.0), host.map(|v| v.0), &state),
                Action::SetPassword {
                    password: input.password,
                    confirmation: input.password_confirmation,
                },
            )
            .await
        {
            Ok(reply) => {
                if let Err(error) = state.reconcile_iroh().await {
                    tracing::warn!(%error, "Iroh did not start after password update");
                }
                reply.into_response()
            }
            Err(error) => error.into_response(),
        },
        Err(error) => error.into_response(),
    }
}
#[cfg(test)]
mod tests;
