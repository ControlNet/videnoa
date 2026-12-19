use std::net::IpAddr;
use std::sync::{Arc, RwLock};

use chrono::{DateTime, Duration, Utc};

use crate::config::AuthConfig;
use crate::domain::{LoginResponse, SecretString};
use crate::persistence::{PersistenceError, Store};

use super::credentials::PasswordEngine;
use super::login_attempts::LoginLimiter;

#[derive(Debug, thiserror::Error)]
pub enum AuthError {
    #[error("authentication failed")]
    Unauthorized,
    #[error("request proof is invalid")]
    Forbidden,
    #[error("authentication setup request is invalid")]
    InvalidRequest,
    #[error("administrator credential is already initialized")]
    Conflict,
    #[error("too many login attempts")]
    RateLimited,
    #[error("password hash is not a valid Argon2id PHC string")]
    InvalidPasswordHash,
    #[error("password hashing failed")]
    PasswordHashing,
    #[error("password verification task failed")]
    PasswordVerification,
    #[error("session lifetime cannot be represented")]
    InvalidLifetime,
    #[error("authentication persistence failed")]
    Persistence(#[from] PersistenceError),
}

#[derive(Clone)]
pub struct AuthService {
    pub(super) inner: Arc<AuthServiceInner>,
}

pub(super) struct AuthServiceInner {
    pub(super) policy: RwLock<AuthConfig>,
    pub(super) password: PasswordEngine,
    pub(super) store: Store,
    pub(super) limiter: LoginLimiter,
}

pub struct IssuedSession {
    pub response: LoginResponse,
    pub token: String,
    pub csrf: String,
}

impl AuthService {
    /// Creates an authentication service without requiring a configured credential.
    ///
    /// # Errors
    /// Returns an error when configured session lifetimes cannot be represented.
    pub fn new(config: AuthConfig, store: Store) -> Result<Self, AuthError> {
        duration(config.session_absolute)?;
        duration(config.session_idle)?;
        Ok(Self {
            inner: Arc::new(AuthServiceInner {
                policy: RwLock::new(config),
                password: PasswordEngine::default(),
                store,
                limiter: LoginLimiter::default(),
            }),
        })
    }

    /// Replaces the live cookie and session lifetime policy. Sessions issued
    /// under another cookie policy are revoked at once, so turning it back
    /// cannot revive sessions that were not presented in between.
    ///
    /// # Errors
    /// Returns an error when configured session lifetimes cannot be
    /// represented, or the revocation cannot be persisted.
    pub async fn reconfigure(&self, config: AuthConfig) -> Result<(), AuthError> {
        duration(config.session_absolute)?;
        duration(config.session_idle)?;
        let secure_cookie = config.secure_cookie;
        let previous = std::mem::replace(
            &mut *self
                .inner
                .policy
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            config,
        );
        if previous.secure_cookie != secure_cookie {
            self.revoke_sessions_outside_policy(Utc::now()).await?;
        }
        Ok(())
    }

    #[must_use]
    pub fn secure_cookie(&self) -> bool {
        self.policy().secure_cookie
    }

    #[must_use]
    pub fn session_absolute_seconds(&self) -> u64 {
        self.policy().session_absolute.as_secs()
    }

    #[must_use]
    pub fn session_idle_seconds(&self) -> u64 {
        self.policy().session_idle.as_secs()
    }

    /// Reports whether the singleton administrator credential exists and is valid.
    ///
    /// # Errors
    /// Returns an error when credential persistence or decoding fails.
    pub async fn initialized(&self) -> Result<bool, AuthError> {
        self.inner
            .password
            .load(&self.inner.store)
            .await
            .map(|credential| credential.is_some())
    }

    /// Verifies that authentication has completed first-admin setup.
    ///
    /// # Errors
    /// Returns an error when no valid administrator credential is available.
    pub async fn check_ready(&self) -> Result<(), AuthError> {
        if self.initialized().await? {
            Ok(())
        } else {
            Err(AuthError::Unauthorized)
        }
    }

    /// Stores the first administrator password and creates its initial session.
    ///
    /// # Errors
    /// Returns a conflict when setup already completed, or a hashing/persistence error.
    pub async fn setup(
        &self,
        password: SecretString,
        now: DateTime<Utc>,
    ) -> Result<IssuedSession, AuthError> {
        if self.initialized().await? {
            return Err(AuthError::Conflict);
        }
        let loaded = self.inner.password.hash(password).await?;
        if !self
            .inner
            .store
            .insert_administrator_credential(loaded.encoded(), now)
            .await?
        {
            return Err(AuthError::Conflict);
        }
        self.inner.password.cache(Arc::clone(&loaded)).await;
        self.issue_session(loaded.fingerprint(), now).await
    }

    /// Verifies a login attempt and creates a digest-only durable session.
    ///
    /// # Errors
    /// Returns a typed authentication, throttling, credential, or persistence error.
    pub async fn login(
        &self,
        address: IpAddr,
        password: &SecretString,
        now: DateTime<Utc>,
    ) -> Result<IssuedSession, AuthError> {
        // The failure budget is spent before verification so a limited peer
        // cannot occupy an Argon2 permit, and a correct password stays limited.
        if self.inner.limiter.is_limited(address, now) {
            return Err(AuthError::RateLimited);
        }
        let Some(loaded) = self.inner.password.load(&self.inner.store).await? else {
            return Err(AuthError::Unauthorized);
        };
        let password_matches = self
            .inner
            .password
            .verify_for_peer(
                Arc::clone(&loaded),
                password.clone(),
                &self.inner.limiter,
                address,
                now,
            )
            .await?;
        if !password_matches {
            return Err(AuthError::Unauthorized);
        }
        self.issue_session(loaded.fingerprint(), now).await
    }

    /// Diagnostic count of Argon2 verifications started by login and Bearer checks.
    #[must_use]
    pub fn password_verification_count(&self) -> u64 {
        self.inner.password.verification_count()
    }

    pub(super) fn policy(&self) -> AuthConfig {
        self.inner
            .policy
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }
}

pub(super) fn duration(value: std::time::Duration) -> Result<Duration, AuthError> {
    Duration::from_std(value).map_err(|_| AuthError::InvalidLifetime)
}
