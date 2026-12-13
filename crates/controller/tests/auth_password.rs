use std::error::Error;

use argon2::password_hash::phc::PasswordHash;
use tempfile::TempDir;
use videnoa_controller::auth::{hash_password, AuthError, AuthService};
use videnoa_controller::config::ControllerConfig;
use videnoa_controller::persistence::{Database, DatabaseOptions, Store};

#[tokio::test]
async fn production_password_hash_preserves_argon2id_parameters_and_verification(
) -> Result<(), Box<dyn Error + Send + Sync>> {
    let hash = hash_password("test-only-production-password")?;
    let parsed = PasswordHash::new(&hash).map_err(|error| error.to_string())?;
    assert_eq!(parsed.algorithm.as_str(), "argon2id");
    assert_eq!(parsed.version, Some(19));
    assert_eq!(parsed.params.get_decimal("m"), Some(19_456));
    assert_eq!(parsed.params.get_decimal("t"), Some(2));
    assert_eq!(parsed.params.get_decimal("p"), Some(1));
    assert!(parsed.salt.is_some());
    assert_eq!(parsed.hash.ok_or("hash output missing")?.len(), 32);

    let directory = TempDir::new()?;
    let database =
        Database::open(DatabaseOptions::new(directory.path().join("auth.sqlite3"))).await?;
    let store = Store::new(database);
    store
        .insert_administrator_credential(&hash, chrono::Utc::now())
        .await?;
    let auth = AuthService::new(ControllerConfig::default().auth, store)?;
    let peer = std::net::IpAddr::from([127, 0, 0, 1]);
    auth.authenticate_bearer(peer, "test-only-production-password", chrono::Utc::now())
        .await?;
    assert!(matches!(
        auth.authenticate_bearer(peer, "test-only-wrong-password", chrono::Utc::now())
            .await,
        Err(AuthError::Unauthorized)
    ));
    Ok(())
}

// Written by argon2 0.5.3, the version Videnoa used up to 0.1.11.
const ARGON2_0_5_3_PASSWORD: &str = "argon2 0.5.3 regression vector";
const ARGON2_0_5_3_HASH: &str =
    "$argon2id$v=19$m=19456,t=2,p=1$6fbPM6gp5TUkk+0cO2Blkw$nV8HWWor9GGGB1MCqu+ivhMgyX2WiBqb8jFF3OmNAxI";

#[tokio::test]
async fn administrator_hash_from_argon2_0_5_3_still_verifies(
) -> Result<(), Box<dyn Error + Send + Sync>> {
    let directory = TempDir::new()?;
    let database =
        Database::open(DatabaseOptions::new(directory.path().join("auth.sqlite3"))).await?;
    let store = Store::new(database);
    store
        .insert_administrator_credential(ARGON2_0_5_3_HASH, chrono::Utc::now())
        .await?;
    let auth = AuthService::new(ControllerConfig::default().auth, store)?;
    let peer = std::net::IpAddr::from([127, 0, 0, 1]);
    auth.authenticate_bearer(peer, ARGON2_0_5_3_PASSWORD, chrono::Utc::now())
        .await?;
    assert!(matches!(
        auth.authenticate_bearer(peer, "argon2 0.5.3 wrong password", chrono::Utc::now())
            .await,
        Err(AuthError::Unauthorized)
    ));
    Ok(())
}
