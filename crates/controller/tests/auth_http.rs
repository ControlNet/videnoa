use std::error::Error;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::time::Duration;

use axum::body::{to_bytes, Body};
use axum::extract::connect_info::ConnectInfo;
use axum::http::{header, Request, StatusCode};
use chrono::{Duration as ChronoDuration, Utc};
use tempfile::TempDir;
use tower::ServiceExt;
use videnoa_controller::auth::{AuthError, AuthService, CSRF_HEADER, SESSION_COOKIE};
use videnoa_controller::config::ControllerConfig;
use videnoa_controller::domain::SecretString;
use videnoa_controller::domain::SessionId;
use videnoa_controller::persistence::{AuthDigest, Database, DatabaseOptions, NewSession, Store};
use videnoa_controller::{authenticated_app_router, FrontendAssets};

type TestResult<T = ()> = Result<T, Box<dyn Error + Send + Sync>>;
const PASSWORD: &str = "test-only-admin-password";

struct Fixture {
    _directory: TempDir,
    assets: FrontendAssets,
    auth: AuthService,
    store: Store,
}

impl Fixture {
    async fn new() -> TestResult<Self> {
        let directory = TempDir::new()?;
        let database = Database::open(DatabaseOptions::new(
            directory.path().join("controller.sqlite3"),
        ))
        .await?;
        let mut config = ControllerConfig::default().auth;
        config.secure_cookie = false;
        config.session_absolute = Duration::from_hours(24);
        config.session_idle = Duration::from_secs(3_600);
        let store = Store::new(database);
        let auth = AuthService::new(config, store.clone())?;
        auth.setup(SecretString::new(PASSWORD), Utc::now()).await?;
        let assets = test_frontend_assets(directory.path())?;
        Ok(Self {
            _directory: directory,
            assets,
            auth,
            store,
        })
    }

    fn router(&self) -> axum::Router {
        authenticated_app_router(&self.assets, self.auth.clone())
    }
}

#[cfg(debug_assertions)]
fn test_frontend_assets(directory: &std::path::Path) -> TestResult<FrontendAssets> {
    let assets = directory.join("assets");
    std::fs::create_dir(&assets)?;
    std::fs::write(assets.join("index.html"), "<main>controller</main>")?;
    Ok(FrontendAssets::from_dist(assets)?)
}

#[cfg(not(debug_assertions))]
fn test_frontend_assets(_: &std::path::Path) -> TestResult<FrontendAssets> {
    Ok(FrontendAssets::embedded()?)
}

fn request(method: &str, uri: &str, body: Body) -> TestResult<Request<Body>> {
    request_from(
        method,
        uri,
        body,
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 40_000),
    )
}

fn request_from(
    method: &str,
    uri: &str,
    body: Body,
    address: SocketAddr,
) -> TestResult<Request<Body>> {
    let mut request = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::HOST, "controller.test")
        .header(header::CONTENT_TYPE, "application/json")
        .body(body)?;
    request.extensions_mut().insert(ConnectInfo(address));
    Ok(request)
}

async fn login(fixture: &Fixture, password: &str) -> TestResult<(String, String)> {
    let body = serde_json::to_vec(&serde_json::json!({"password": password}))?;
    let response = fixture
        .router()
        .oneshot(request("POST", "/api/auth/login", Body::from(body))?)
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let cookie = response
        .headers()
        .get(header::SET_COOKIE)
        .ok_or_else(|| std::io::Error::other("login omitted session cookie"))?
        .to_str()?
        .split(';')
        .next()
        .ok_or_else(|| std::io::Error::other("session cookie is empty"))?
        .to_owned();
    let set_cookie = response.headers()[header::SET_COOKIE].to_str()?;
    assert!(set_cookie.contains("HttpOnly"));
    assert!(set_cookie.contains("SameSite=Strict"));
    assert!(set_cookie.contains("Path=/"));
    assert!(set_cookie.contains(&format!(
        "Max-Age={}",
        fixture.auth.session_absolute_seconds()
    )));
    assert!(!set_cookie.contains("Secure"));
    let csrf = response
        .headers()
        .get(CSRF_HEADER)
        .ok_or_else(|| std::io::Error::other("login omitted CSRF proof"))?
        .to_str()?
        .to_owned();
    let bytes = to_bytes(response.into_body(), 64 * 1024).await?;
    assert!(!bytes
        .windows(PASSWORD.len())
        .any(|part| part == PASSWORD.as_bytes()));
    Ok((cookie, csrf))
}

#[tokio::test]
async fn protected_routes_reject_missing_auth_and_bearer_logout_is_csrf_exempt() -> TestResult {
    // Given: protected session, readiness, and logout routes.
    let fixture = Fixture::new().await?;

    // When: anonymous requests and a bearer-authenticated logout are sent.
    for (method, uri) in [
        ("GET", "/api/auth/session"),
        ("GET", "/api/readiness"),
        ("POST", "/api/auth/logout"),
    ] {
        let response = fixture
            .router()
            .oneshot(request(method, uri, Body::empty())?)
            .await?;
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }
    let mut bearer = request("POST", "/api/auth/logout", Body::empty())?;
    bearer
        .headers_mut()
        .insert(header::AUTHORIZATION, format!("Bearer {PASSWORD}").parse()?);
    let bearer = fixture.router().oneshot(bearer).await?;

    // Then: all protected routes reject anonymous access while bearer auth needs no CSRF proof.
    assert_eq!(bearer.status(), StatusCode::OK);
    Ok(())
}

#[tokio::test]
async fn unauthorized_session_check_expires_the_existing_cookie() -> TestResult {
    // Given: a cookie session revoked through the authentication service.
    let fixture = Fixture::new().await?;
    let (cookie, _) = login(&fixture, PASSWORD).await?;
    let token = cookie
        .strip_prefix(&format!("{SESSION_COOKIE}="))
        .ok_or_else(|| std::io::Error::other("unexpected cookie name"))?;
    let record = fixture.auth.validate_session_at(token, Utc::now()).await?;
    fixture.auth.logout(record.id, Utc::now()).await?;
    let mut session = request("GET", "/api/auth/session", Body::empty())?;
    session
        .headers_mut()
        .insert(header::COOKIE, cookie.parse()?);

    // When: the browser checks the invalid session through the real HTTP handler.
    let response = fixture.router().oneshot(session).await?;

    // Then: the typed 401 response also expires the original session cookie contract.
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    let set_cookie = response
        .headers()
        .get(header::SET_COOKIE)
        .ok_or_else(|| {
            std::io::Error::other("unauthorized session response omitted expired cookie")
        })?
        .to_str()?;
    assert!(set_cookie.starts_with(&format!("{SESSION_COOKIE}=;")));
    assert!(set_cookie.contains("HttpOnly"));
    assert!(set_cookie.contains("SameSite=Strict"));
    assert!(set_cookie.contains("Path=/"));
    assert!(set_cookie.contains("Max-Age=0"));
    assert!(!set_cookie.contains("Secure"));
    let body = to_bytes(response.into_body(), 4096).await?;
    assert_eq!(body.as_ref(), br#"{"error":"unauthorized"}"#);
    Ok(())
}

#[tokio::test]
async fn session_login_requires_csrf_and_same_origin_for_logout() -> TestResult {
    // Given: a valid administrator login.
    let fixture = Fixture::new().await?;
    let (cookie, csrf) = login(&fixture, PASSWORD).await?;

    // When: logout is attempted without proof, cross-origin, and correctly.
    let missing = fixture
        .router()
        .oneshot(request("POST", "/api/auth/logout", Body::empty())?)
        .await?;
    let mut cross_origin = request("POST", "/api/auth/logout", Body::empty())?;
    cross_origin
        .headers_mut()
        .insert(header::COOKIE, cookie.parse()?);
    cross_origin
        .headers_mut()
        .insert(CSRF_HEADER, csrf.parse()?);
    cross_origin
        .headers_mut()
        .insert(header::ORIGIN, "http://attacker.test".parse()?);
    let cross_origin = fixture.router().oneshot(cross_origin).await?;
    let mut valid = request("POST", "/api/auth/logout", Body::empty())?;
    valid.headers_mut().insert(header::COOKIE, cookie.parse()?);
    valid.headers_mut().insert(CSRF_HEADER, csrf.parse()?);
    valid
        .headers_mut()
        .insert(header::ORIGIN, "http://controller.test".parse()?);
    let valid = fixture.router().oneshot(valid).await?;

    // Then: only the same-origin request with the matching CSRF proof mutates the cookie session.
    assert_eq!(missing.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(cross_origin.status(), StatusCode::FORBIDDEN);
    assert_eq!(valid.status(), StatusCode::OK);
    assert!(valid.headers()[header::SET_COOKIE]
        .to_str()?
        .starts_with(&format!("{SESSION_COOKIE}=;")));
    Ok(())
}

#[tokio::test]
async fn sixth_failed_login_is_throttled_without_reflecting_credentials() -> TestResult {
    // Given: one direct client address and an invalid credential.
    let fixture = Fixture::new().await?;

    // When: that client submits six failed logins inside the five-minute window.
    let mut statuses = Vec::new();
    for _ in 0..6 {
        let body = serde_json::to_vec(&serde_json::json!({"password": "wrong-secret"}))?;
        let response = fixture
            .router()
            .oneshot(request("POST", "/api/auth/login", Body::from(body))?)
            .await?;
        let status = response.status();
        let bytes = to_bytes(response.into_body(), 4096).await?;
        assert!(!bytes.windows(12).any(|part| part == b"wrong-secret"));
        statuses.push(status);
    }

    // Then: five attempts are indistinguishable unauthorized responses and the sixth is limited.
    assert_eq!(&statuses[..5], &[StatusCode::UNAUTHORIZED; 5]);
    assert_eq!(statuses[5], StatusCode::TOO_MANY_REQUESTS);
    Ok(())
}

#[tokio::test]
async fn login_and_bearer_share_the_direct_peer_failure_budget() -> TestResult {
    let fixture = Fixture::new().await?;
    let limited_peer = SocketAddr::from(([127, 0, 0, 1], 40_000));
    let other_peer = SocketAddr::from(([127, 0, 0, 2], 40_000));
    let (cookie, _) = login(&fixture, PASSWORD).await?;

    for authorization in ["Basic wrong-secret", "Bearer"] {
        let mut malformed = request_from("GET", "/api/readiness", Body::empty(), limited_peer)?;
        malformed
            .headers_mut()
            .insert(header::AUTHORIZATION, authorization.parse()?);
        assert_eq!(
            fixture.router().oneshot(malformed).await?.status(),
            StatusCode::UNAUTHORIZED
        );
    }

    for _ in 0..2 {
        let body = serde_json::to_vec(&serde_json::json!({"password": "wrong-secret"}))?;
        let response = fixture
            .router()
            .oneshot(request_from(
                "POST",
                "/api/auth/login",
                Body::from(body),
                limited_peer,
            )?)
            .await?;
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }
    for forwarded_for in ["192.0.2.1", "192.0.2.2", "192.0.2.3"] {
        let mut bearer = request_from("GET", "/api/readiness", Body::empty(), limited_peer)?;
        bearer
            .headers_mut()
            .insert(header::AUTHORIZATION, "Bearer wrong-secret".parse()?);
        bearer
            .headers_mut()
            .insert("x-forwarded-for", forwarded_for.parse()?);
        let response = fixture.router().oneshot(bearer).await?;
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }

    let mut session = request_from("GET", "/api/auth/session", Body::empty(), limited_peer)?;
    session
        .headers_mut()
        .insert(header::COOKIE, cookie.parse()?);
    assert_eq!(
        fixture.router().oneshot(session).await?.status(),
        StatusCode::OK
    );

    let mut sixth = request_from("GET", "/api/readiness", Body::empty(), limited_peer)?;
    sixth
        .headers_mut()
        .insert(header::AUTHORIZATION, "Bearer wrong-secret".parse()?);
    let sixth = fixture.router().oneshot(sixth).await?;
    assert_eq!(sixth.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(
        to_bytes(sixth.into_body(), 4096).await?.as_ref(),
        br#"{"error":"rate_limited"}"#
    );

    let mut isolated = request_from("GET", "/api/readiness", Body::empty(), other_peer)?;
    isolated
        .headers_mut()
        .insert(header::AUTHORIZATION, "Bearer wrong-secret".parse()?);
    assert_eq!(
        fixture.router().oneshot(isolated).await?.status(),
        StatusCode::UNAUTHORIZED
    );

    // The budget applies before verification: a correct credential stays limited.
    let mut valid = request_from("GET", "/api/readiness", Body::empty(), limited_peer)?;
    valid
        .headers_mut()
        .insert(header::AUTHORIZATION, format!("Bearer {PASSWORD}").parse()?);
    assert_eq!(
        fixture.router().oneshot(valid).await?.status(),
        StatusCode::TOO_MANY_REQUESTS
    );

    // Once the window has passed, a successful verification clears the peer's failures.
    fixture
        .auth
        .authenticate_bearer(
            limited_peer.ip(),
            PASSWORD,
            Utc::now() + ChronoDuration::minutes(5),
        )
        .await?;
    let mut after_clear = request_from("GET", "/api/readiness", Body::empty(), limited_peer)?;
    after_clear
        .headers_mut()
        .insert(header::AUTHORIZATION, "Bearer wrong-secret".parse()?);
    assert_eq!(
        fixture.router().oneshot(after_clear).await?.status(),
        StatusCode::UNAUTHORIZED
    );
    Ok(())
}

#[tokio::test]
async fn live_policy_reconfiguration_updates_new_cookie_security_and_lifetime() -> TestResult {
    // Given: an initialized service using local-development cookie policy.
    let fixture = Fixture::new().await?;
    let mut updated = ControllerConfig::default().auth;
    updated.secure_cookie = true;
    updated.session_absolute = Duration::from_secs(7_200);
    updated.session_idle = Duration::from_mins(15);

    // When: the live auth policy changes and a subsequent login is issued.
    fixture.auth.reconfigure(updated).await?;
    let body = serde_json::to_vec(&serde_json::json!({"password": PASSWORD}))?;
    let response = fixture
        .router()
        .oneshot(request("POST", "/api/auth/login", Body::from(body))?)
        .await?;

    // Then: the next cookie immediately uses the new secure and absolute-lifetime policy.
    assert_eq!(response.status(), StatusCode::OK);
    let cookie = response.headers()[header::SET_COOKIE].to_str()?;
    assert!(cookie.contains("Max-Age=7200"));
    assert!(cookie.contains("; Secure"));
    Ok(())
}

#[tokio::test]
async fn expired_session_is_rejected_without_waiting_for_wall_clock() -> TestResult {
    // Given: a valid session token and a future instant beyond its absolute lifetime.
    let fixture = Fixture::new().await?;
    let (cookie, _) = login(&fixture, PASSWORD).await?;
    let token = cookie
        .strip_prefix(&format!("{SESSION_COOKIE}="))
        .ok_or_else(|| std::io::Error::other("unexpected cookie name"))?;

    // When: session authentication is evaluated after the configured absolute expiry.
    let result = fixture
        .auth
        .authenticate_session_at(token, Utc::now() + ChronoDuration::days(2))
        .await;

    // Then: the durable session no longer authenticates.
    assert!(result.is_err());
    Ok(())
}

#[tokio::test]
async fn passive_session_validation_does_not_extend_idle_expiry() -> TestResult {
    let fixture = Fixture::new().await?;
    let (cookie, _) = login(&fixture, PASSWORD).await?;
    let token = cookie
        .strip_prefix(&format!("{SESSION_COOKIE}="))
        .ok_or_else(|| std::io::Error::other("unexpected cookie name"))?;
    let touched = fixture
        .auth
        .authenticate_session_at(token, Utc::now())
        .await?;
    let baseline = fixture
        .auth
        .validate_session_at(token, touched.last_used_at)
        .await?;

    let validated = fixture
        .auth
        .validate_session_at(token, baseline.last_used_at + ChronoDuration::minutes(10))
        .await?;

    assert_eq!(validated.last_used_at, baseline.last_used_at);
    assert_eq!(validated.idle_expires_at, baseline.idle_expires_at);
    Ok(())
}

#[tokio::test]
async fn default_sessions_renew_for_seven_days_but_never_beyond_thirty_days() -> TestResult {
    let fixture = Fixture::new().await?;
    fixture
        .auth
        .reconfigure(ControllerConfig::default().auth)
        .await?;
    let (cookie, _) = login(&fixture, PASSWORD).await?;
    let token = cookie
        .strip_prefix(&format!("{SESSION_COOKIE}="))
        .ok_or_else(|| std::io::Error::other("unexpected cookie name"))?;
    let initial = fixture.auth.validate_session_at(token, Utc::now()).await?;
    assert_eq!(
        initial.absolute_expires_at,
        initial.created_at + ChronoDuration::days(30)
    );
    assert_eq!(
        initial.idle_expires_at,
        initial.created_at + ChronoDuration::days(7)
    );

    for day in [6, 12, 18, 24, 29] {
        let now = initial.created_at + ChronoDuration::days(day);
        let renewed = fixture.auth.authenticate_session_at(token, now).await?;
        assert_eq!(
            renewed.idle_expires_at,
            (now + ChronoDuration::days(7)).min(initial.absolute_expires_at)
        );
        assert_eq!(renewed.absolute_expires_at, initial.absolute_expires_at);
    }
    assert!(fixture
        .auth
        .authenticate_session_at(token, initial.absolute_expires_at)
        .await
        .is_err());
    Ok(())
}

#[tokio::test]
async fn default_sessions_expire_after_seven_days_without_api_activity() -> TestResult {
    let fixture = Fixture::new().await?;
    fixture
        .auth
        .reconfigure(ControllerConfig::default().auth)
        .await?;
    let (cookie, _) = login(&fixture, PASSWORD).await?;
    let token = cookie
        .strip_prefix(&format!("{SESSION_COOKIE}="))
        .ok_or_else(|| std::io::Error::other("unexpected cookie name"))?;
    let initial = fixture.auth.validate_session_at(token, Utc::now()).await?;
    fixture
        .auth
        .validate_session_at(token, initial.created_at + ChronoDuration::days(6))
        .await?;
    assert!(fixture
        .auth
        .authenticate_session_at(token, initial.idle_expires_at)
        .await
        .is_err());
    Ok(())
}

#[tokio::test]
async fn limited_peer_is_rejected_before_verification_until_the_window_passes() -> TestResult {
    // Given: a peer that has spent its five-failure budget at the service boundary.
    let fixture = Fixture::new().await?;
    let peer = IpAddr::V4(Ipv4Addr::LOCALHOST);
    let started = Utc::now();
    for _ in 0..5 {
        let error = fixture
            .auth
            .login(peer, &SecretString::new("wrong-secret"), started)
            .await
            .err()
            .ok_or_else(|| std::io::Error::other("wrong password was accepted"))?;
        assert!(matches!(error, AuthError::Unauthorized));
    }
    let verifications = fixture.auth.password_verification_count();
    assert_eq!(verifications, 5);

    // When: the same peer submits the correct password while limited.
    let body = serde_json::to_vec(&serde_json::json!({"password": PASSWORD}))?;
    let response = fixture
        .router()
        .oneshot(request("POST", "/api/auth/login", Body::from(body))?)
        .await?;

    // Then: it is throttled without running Argon2, and succeeds once the window passes.
    assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(fixture.auth.password_verification_count(), verifications);
    let later = started + ChronoDuration::minutes(5);
    fixture
        .auth
        .login(peer, &SecretString::new(PASSWORD), later)
        .await
        .map_err(|error| std::io::Error::other(format!("login after window: {error}")))?;
    assert_eq!(
        fixture.auth.password_verification_count(),
        verifications + 1
    );
    Ok(())
}

#[tokio::test]
async fn limited_bearer_peer_does_not_consume_a_verification_permit() -> TestResult {
    // Given: a peer whose Bearer failures exhausted the shared budget.
    let fixture = Fixture::new().await?;
    let peer = IpAddr::V4(Ipv4Addr::LOCALHOST);
    let started = Utc::now();
    for _ in 0..5 {
        let error = fixture
            .auth
            .authenticate_bearer(peer, "wrong-secret", started)
            .await
            .err()
            .ok_or_else(|| std::io::Error::other("wrong bearer was accepted"))?;
        assert!(matches!(error, AuthError::Unauthorized));
    }
    let verifications = fixture.auth.password_verification_count();

    // When: that peer presents the correct Bearer credential over HTTP.
    let mut bearer = request("GET", "/api/readiness", Body::empty())?;
    bearer
        .headers_mut()
        .insert(header::AUTHORIZATION, format!("Bearer {PASSWORD}").parse()?);
    let response = fixture.router().oneshot(bearer).await?;

    // Then: the typed limit is returned before any Argon2 work is scheduled.
    assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(fixture.auth.password_verification_count(), verifications);
    fixture
        .auth
        .authenticate_bearer(peer, PASSWORD, started + ChronoDuration::minutes(5))
        .await
        .map_err(|error| std::io::Error::other(format!("bearer after window: {error}")))?;
    assert_eq!(
        fixture.auth.password_verification_count(),
        verifications + 1
    );
    Ok(())
}

#[tokio::test]
async fn session_maintenance_purges_expired_rows_at_startup_and_stops_on_shutdown() -> TestResult {
    // Given: one expired and one live durable session alongside the setup session.
    let fixture = Fixture::new().await?;
    let now = Utc::now();
    let expired = NewSession {
        id: SessionId::random(),
        token_digest: AuthDigest::new([7; 32]),
        csrf_digest: AuthDigest::new([7; 32]),
        password_hash_fingerprint: AuthDigest::new([7; 32]),
        absolute_expires_at: now - ChronoDuration::seconds(1),
        idle_expires_at: now - ChronoDuration::seconds(1),
        created_at: now - ChronoDuration::hours(1),
    };
    let live = NewSession {
        id: SessionId::random(),
        token_digest: AuthDigest::new([8; 32]),
        absolute_expires_at: now + ChronoDuration::hours(1),
        idle_expires_at: now + ChronoDuration::hours(1),
        ..expired
    };
    fixture.store.insert_session(&expired).await?;
    fixture.store.insert_session(&live).await?;

    // When: the maintenance loop starts with a long cadence.
    let shutdown = tokio_util::sync::CancellationToken::new();
    let maintenance = tokio::spawn(
        fixture
            .auth
            .clone()
            .run_session_maintenance(Duration::from_secs(3_600), shutdown.clone()),
    );
    let gone = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            match fixture
                .store
                .session_by_token_digest(expired.token_digest)
                .await
            {
                Ok(None) => return Ok::<(), Box<dyn Error + Send + Sync>>(()),
                Ok(Some(_)) => tokio::time::sleep(Duration::from_millis(10)).await,
                Err(error) => return Err(error.into()),
            }
        }
    })
    .await;

    // Then: the startup pass removed only the expired row and the loop exits on shutdown.
    gone.map_err(|_| std::io::Error::other("expired session was not purged"))??;
    assert!(fixture
        .store
        .session_by_token_digest(live.token_digest)
        .await?
        .is_some());
    shutdown.cancel();
    tokio::time::timeout(Duration::from_secs(5), maintenance)
        .await
        .map_err(|_| std::io::Error::other("maintenance loop ignored shutdown"))??;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_concurrent_burst_of_wrong_passwords_verifies_no_more_than_the_failure_budget(
) -> TestResult {
    // Given: one peer that sends sixteen wrong passwords at once, by login
    // and as Bearer credentials.
    let fixture = Fixture::new().await?;
    let before = fixture.auth.password_verification_count();
    let peer = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 7));
    let now = Utc::now();
    let mut attempts = tokio::task::JoinSet::new();
    for index in 0..16 {
        let auth = fixture.auth.clone();
        attempts.spawn(async move {
            if index % 2 == 0 {
                auth.authenticate_bearer(peer, "wrong-secret", now).await
            } else {
                auth.login(peer, &SecretString::new("wrong-secret"), now)
                    .await
                    .map(|_| ())
            }
        });
    }

    // When: every attempt has been answered.
    let (mut unauthorized, mut limited) = (0, 0);
    while let Some(result) = attempts.join_next().await {
        match result? {
            Err(AuthError::Unauthorized) => unauthorized += 1,
            Err(AuthError::RateLimited) => limited += 1,
            other => return Err(format!("unexpected result: {:?}", other.err()).into()),
        }
    }

    // Then: only the five-failure budget ran Argon2; the rest were limited.
    assert_eq!(
        fixture.auth.password_verification_count() - before,
        5,
        "{unauthorized} unauthorized, {limited} limited"
    );
    assert_eq!((unauthorized, limited), (5, 11));
    Ok(())
}

#[tokio::test]
async fn reverting_the_cookie_policy_does_not_revive_sessions_of_the_old_one() -> TestResult {
    // Given: a session issued under the current cookie policy.
    let fixture = Fixture::new().await?;
    let (cookie, _) = login(&fixture, PASSWORD).await?;
    let token = cookie
        .strip_prefix(&format!("{SESSION_COOKIE}="))
        .ok_or_else(|| std::io::Error::other("unexpected cookie name"))?;
    let original = fixture.auth.clone();
    let policy = || {
        let mut config = ControllerConfig::default().auth;
        config.session_absolute = Duration::from_hours(24);
        config.session_idle = Duration::from_secs(3_600);
        config
    };
    let mut secure = policy();
    secure.secure_cookie = true;
    let mut insecure = policy();
    insecure.secure_cookie = false;

    // When: Secure is turned on and off again without the session being used.
    original.reconfigure(secure).await?;
    original.reconfigure(insecure).await?;

    // Then: the session stays invalid.
    assert!(matches!(
        original.validate_session_at(token, Utc::now()).await,
        Err(AuthError::Unauthorized)
    ));
    Ok(())
}

#[tokio::test]
async fn a_restart_under_another_cookie_policy_revokes_the_old_sessions() -> TestResult {
    // Given: a session issued under the current cookie policy.
    let fixture = Fixture::new().await?;
    let (cookie, _) = login(&fixture, PASSWORD).await?;
    let token = cookie
        .strip_prefix(&format!("{SESSION_COOKIE}="))
        .ok_or_else(|| std::io::Error::other("unexpected cookie name"))?;
    let mut secure = ControllerConfig::default().auth;
    secure.secure_cookie = true;
    let mut insecure = secure.clone();
    insecure.secure_cookie = false;
    insecure.session_absolute = Duration::from_hours(24);
    insecure.session_idle = Duration::from_secs(3_600);

    // When: the Controller restarts with Secure turned on, and later
    // restarts with the old policy.
    let restarted = AuthService::new(secure, fixture.store.clone())?;
    restarted.revoke_sessions_outside_policy(Utc::now()).await?;
    let reverted = AuthService::new(insecure, fixture.store.clone())?;

    // Then: the session issued before the first restart stays invalid.
    assert!(matches!(
        reverted.validate_session_at(token, Utc::now()).await,
        Err(AuthError::Unauthorized)
    ));
    Ok(())
}
