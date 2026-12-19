use std::net::{IpAddr, Ipv4Addr};
use std::time::Duration;

use axum::body::Body;
use axum::http::{header, StatusCode};
use chrono::Duration as ChronoDuration;
use tower::ServiceExt;
use videnoa_controller::auth::{AuthError, SESSION_COOKIE};
use videnoa_controller::config::ControllerConfig;
use videnoa_controller::domain::SecretString;

#[path = "auth_bootstrap/support.rs"]
mod support;
use support::{request, setup, Fixture, TestResult, PASSWORD};

#[tokio::test]
async fn existing_session_obeys_tightened_absolute_lifetime() -> TestResult {
    // Given: a session issued under the original long absolute lifetime.
    let fixture = Fixture::new().await?;
    assert!(fixture.database_path.is_file());
    let (cookie, _) = setup(&fixture).await?;
    let token = cookie
        .strip_prefix(&format!("{SESSION_COOKIE}="))
        .ok_or_else(|| std::io::Error::other("unexpected cookie name"))?;
    let issued = fixture
        .auth
        .validate_session_at(token, chrono::Utc::now())
        .await?;
    let mut tightened = ControllerConfig::default().auth;
    tightened.secure_cookie = false;
    tightened.session_absolute = Duration::from_secs(30);
    tightened.session_idle = Duration::from_secs(15);

    // When: policy is tightened and the existing session is checked beyond the new cap.
    fixture.auth.reconfigure(tightened).await?;
    let result = fixture
        .auth
        .validate_session_at(token, issued.created_at + ChronoDuration::seconds(31))
        .await;

    // Then: the old stored expiry cannot keep the session authenticated.
    assert!(matches!(result, Err(AuthError::Unauthorized)));
    Ok(())
}

#[tokio::test]
async fn existing_session_obeys_tightened_idle_lifetime() -> TestResult {
    // Given: a session issued under a one-hour idle lifetime.
    let fixture = Fixture::new().await?;
    let (cookie, _) = setup(&fixture).await?;
    let token = cookie
        .strip_prefix(&format!("{SESSION_COOKIE}="))
        .ok_or_else(|| std::io::Error::other("unexpected cookie name"))?;
    let issued = fixture
        .auth
        .validate_session_at(token, chrono::Utc::now())
        .await?;
    let mut tightened = ControllerConfig::default().auth;
    tightened.secure_cookie = false;
    tightened.session_absolute = Duration::from_hours(24);
    tightened.session_idle = Duration::from_secs(300);

    // When: idle lifetime is tightened to five minutes.
    fixture.auth.reconfigure(tightened).await?;
    let recent = fixture
        .auth
        .validate_session_at(token, issued.last_used_at + ChronoDuration::minutes(2))
        .await;
    let idle = fixture
        .auth
        .validate_session_at(token, issued.last_used_at + ChronoDuration::minutes(30))
        .await;

    // Then: the session lives within the new idle window, not the stored one.
    assert!(recent.is_ok());
    assert!(matches!(idle, Err(AuthError::Unauthorized)));
    Ok(())
}

#[tokio::test]
async fn unrepresentable_lifetime_fails_instead_of_panicking() -> TestResult {
    // Given: a session, then a policy whose deadlines fall past chrono's date range.
    let fixture = Fixture::new().await?;
    let (cookie, _) = setup(&fixture).await?;
    let token = cookie
        .strip_prefix(&format!("{SESSION_COOKIE}="))
        .ok_or_else(|| std::io::Error::other("unexpected cookie name"))?;
    let now = chrono::Utc::now();
    let mut idle_only = ControllerConfig::default().auth;
    idle_only.secure_cookie = false;
    idle_only.session_idle = Duration::from_secs(10_000_000_000_000);
    let mut both = idle_only.clone();
    both.session_absolute = idle_only.session_idle;

    // When / Then: renewing, validating and logging in return an error.
    fixture.auth.reconfigure(idle_only).await?;
    assert!(matches!(
        fixture.auth.authenticate_session_at(token, now).await,
        Err(AuthError::InvalidLifetime)
    ));
    fixture.auth.reconfigure(both).await?;
    assert!(matches!(
        fixture.auth.validate_session_at(token, now).await,
        Err(AuthError::InvalidLifetime)
    ));
    let login = fixture
        .auth
        .login(
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            &SecretString::new(PASSWORD),
            now,
        )
        .await;
    assert!(matches!(login, Err(AuthError::InvalidLifetime)));
    Ok(())
}

#[tokio::test]
async fn existing_insecure_cookie_session_is_rejected_after_secure_policy_enabled() -> TestResult {
    // Given: a browser session issued while secure cookies were disabled.
    let fixture = Fixture::new().await?;
    let (cookie, _) = setup(&fixture).await?;
    let mut tightened = ControllerConfig::default().auth;
    tightened.secure_cookie = true;

    // When: secure-cookie policy is enabled and the browser reuses its old cookie.
    fixture.auth.reconfigure(tightened).await?;
    let mut request = request("GET", "/api/auth/session", Body::empty())?;
    request
        .headers_mut()
        .insert(header::COOKIE, cookie.parse()?);
    let response = fixture.router().oneshot(request).await?;

    // Then: the insecure-policy session is rejected and expired client-side.
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    let expired_cookie = response.headers()[header::SET_COOKIE].to_str()?;
    assert!(expired_cookie.starts_with(&format!("{SESSION_COOKIE}=;")));
    assert!(expired_cookie.contains("; Secure"));
    Ok(())
}
