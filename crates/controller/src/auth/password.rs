use std::net::IpAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use argon2::password_hash::{phc::PasswordHash, PasswordHasher, PasswordVerifier};
use argon2::Argon2;
use sha2::{Digest, Sha256};
use tokio::sync::{RwLock, Semaphore};

use crate::domain::SecretString;
use crate::persistence::{AuthDigest, PasswordHashRecord, Store};

use super::login_attempts::LoginLimiter;
use super::AuthError;

const MAX_CONCURRENT_PASSWORD_TASKS: usize = 2;

#[derive(Clone)]
pub struct PasswordEngine {
    cache: Arc<RwLock<Option<Arc<LoadedPasswordHash>>>>,
    tasks: Arc<Semaphore>,
    verifications: Arc<AtomicU64>,
}

pub struct LoadedPasswordHash {
    encoded: String,
    fingerprint: AuthDigest,
}

impl Default for PasswordEngine {
    fn default() -> Self {
        Self {
            cache: Arc::new(RwLock::new(None)),
            tasks: Arc::new(Semaphore::new(MAX_CONCURRENT_PASSWORD_TASKS)),
            verifications: Arc::new(AtomicU64::new(0)),
        }
    }
}

impl PasswordEngine {
    pub async fn load(&self, store: &Store) -> Result<Option<Arc<LoadedPasswordHash>>, AuthError> {
        let Some(stored) = store.administrator_credential().await? else {
            *self.cache.write().await = None;
            return Ok(None);
        };
        if let Some(cached) = self.cache.read().await.as_ref() {
            if cached.encoded() == stored.expose() {
                return Ok(Some(Arc::clone(cached)));
            }
        }
        let loaded = Arc::new(LoadedPasswordHash::parse(&stored)?);
        *self.cache.write().await = Some(Arc::clone(&loaded));
        Ok(Some(loaded))
    }

    pub async fn hash(&self, password: SecretString) -> Result<Arc<LoadedPasswordHash>, AuthError> {
        let permit = Arc::clone(&self.tasks)
            .acquire_owned()
            .await
            .map_err(|_| AuthError::PasswordVerification)?;
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            let encoded = hash_password(password.expose())?;
            LoadedPasswordHash::parse_encoded(encoded).map(Arc::new)
        })
        .await
        .map_err(|_| AuthError::PasswordVerification)?
    }

    pub async fn verify(
        &self,
        loaded: Arc<LoadedPasswordHash>,
        password: SecretString,
    ) -> Result<bool, AuthError> {
        self.verifications.fetch_add(1, Ordering::Relaxed);
        let permit = Arc::clone(&self.tasks)
            .acquire_owned()
            .await
            .map_err(|_| AuthError::PasswordVerification)?;
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            loaded.verify(&password)
        })
        .await
        .map_err(|_| AuthError::PasswordVerification)
    }

    /// Verifies a password from a peer whose failures `limiter` counts. The
    /// budget is checked once a verification permit is held, and the result is
    /// recorded before the permit is released, so concurrent attempts from one
    /// peer cannot run more wrong passwords than the budget allows.
    pub async fn verify_for_peer(
        &self,
        loaded: Arc<LoadedPasswordHash>,
        password: SecretString,
        limiter: &LoginLimiter,
        address: IpAddr,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<bool, AuthError> {
        let permit = Arc::clone(&self.tasks)
            .acquire_owned()
            .await
            .map_err(|_| AuthError::PasswordVerification)?;
        let verification = limiter.begin(address, now).ok_or(AuthError::RateLimited)?;
        self.verifications.fetch_add(1, Ordering::Relaxed);
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            let matched = loaded.verify(&password);
            verification.finish(matched);
            matched
        })
        .await
        .map_err(|_| AuthError::PasswordVerification)
    }

    pub async fn cache(&self, loaded: Arc<LoadedPasswordHash>) {
        *self.cache.write().await = Some(loaded);
    }

    /// Number of Argon2 verifications started since the engine was created.
    pub fn verification_count(&self) -> u64 {
        self.verifications.load(Ordering::Relaxed)
    }
}

impl LoadedPasswordHash {
    fn parse(stored: &PasswordHashRecord) -> Result<Self, AuthError> {
        Self::parse_encoded(stored.expose().to_owned())
    }

    fn parse_encoded(encoded: String) -> Result<Self, AuthError> {
        let parsed = PasswordHash::new(&encoded).map_err(|_| AuthError::InvalidPasswordHash)?;
        if parsed.algorithm.as_str() != "argon2id" {
            return Err(AuthError::InvalidPasswordHash);
        }
        Ok(Self {
            fingerprint: digest(encoded.as_bytes()),
            encoded,
        })
    }

    pub const fn fingerprint(&self) -> AuthDigest {
        self.fingerprint
    }

    pub fn encoded(&self) -> &str {
        &self.encoded
    }

    fn verify(&self, password: &SecretString) -> bool {
        PasswordHash::new(&self.encoded).is_ok_and(|parsed| {
            Argon2::default()
                .verify_password(password.expose().as_bytes(), &parsed)
                .is_ok()
        })
    }
}

/// Hashes a raw administrator password as an Argon2id PHC string.
///
/// # Errors
/// Returns [`AuthError::PasswordHashing`] when secure hash generation fails.
pub fn hash_password(password: &str) -> Result<String, AuthError> {
    Argon2::default()
        .hash_password(password.as_bytes())
        .map(|hash| hash.to_string())
        .map_err(|_| AuthError::PasswordHashing)
}

pub fn digest(bytes: &[u8]) -> AuthDigest {
    AuthDigest::new(Sha256::digest(bytes).into())
}
