use super::*;

fn context(reply: Option<&Reply>) -> RequestContext {
    let mut headers = HeaderMap::new();
    headers.insert(header::HOST, "localhost:13000".parse().unwrap());
    headers.insert(header::ORIGIN, "http://localhost:13000".parse().unwrap());
    if let Some(reply) = reply {
        if let Some(cookie) = &reply.cookie {
            headers.insert(
                header::COOKIE,
                cookie.split(';').next().unwrap().parse().unwrap(),
            );
        }
        if let Some(csrf) = reply.body.get("csrf_token").and_then(Value::as_str) {
            headers.insert("x-csrf-token", csrf.parse().unwrap());
        }
    }
    RequestContext {
        headers,
        peer: Some("127.0.0.1".parse().unwrap()),
        host_trusted: true,
    }
}

fn setup(password: &str) -> Action {
    Action::SetPassword {
        password: password.to_owned(),
        confirmation: password.to_owned(),
    }
}

#[tokio::test]
async fn password_lifecycle_persists_and_revokes_sessions() {
    let dir = tempfile::tempdir().unwrap();
    let service = AuthService::open(dir.path(), AuthConfig::default()).unwrap();
    assert!(!service
        .execute(context(None), Action::Session)
        .await
        .unwrap()
        .body["password_enabled"]
        .as_bool()
        .unwrap());
    let password = uuid::Uuid::new_v4().to_string();
    let first = service
        .execute(context(None), setup(&password))
        .await
        .unwrap();
    let first_context = context(Some(&first));
    assert!(service
        .execute(context(None), Action::Check { mutation: false })
        .await
        .is_err());
    assert!(service
        .execute(first_context.clone(), Action::Check { mutation: true })
        .await
        .is_ok());
    drop(service);
    let service = AuthService::open(dir.path(), AuthConfig::default()).unwrap();
    assert!(service
        .execute(first_context.clone(), Action::Check { mutation: false })
        .await
        .is_ok());
    let next = service
        .execute(first_context.clone(), setup("短"))
        .await
        .unwrap();
    assert!(service
        .execute(first_context, Action::Check { mutation: false })
        .await
        .is_err());
    assert!(service
        .execute(context(None), Action::Login { password })
        .await
        .is_err());
    service
        .execute(context(Some(&next)), Action::Disable)
        .await
        .unwrap();
    assert!(service
        .execute(context(None), Action::Check { mutation: true })
        .await
        .is_ok());
    drop(service);
    let service = AuthService::open(dir.path(), AuthConfig::default()).unwrap();
    assert_eq!(
        service
            .execute(context(None), Action::Session)
            .await
            .unwrap()
            .body["password_enabled"],
        false
    );
}

#[tokio::test]
async fn setup_race_csrf_and_explicit_bad_bearer_are_rejected() {
    let dir = tempfile::tempdir().unwrap();
    let service = AuthService::open(dir.path(), AuthConfig::default()).unwrap();
    let (first, second) = tokio::join!(
        service.execute(context(None), setup("a")),
        service.execute(context(None), setup("b"))
    );
    assert_ne!(first.is_ok(), second.is_ok());
    let reply = first.or(second).unwrap();
    let mut authenticated = context(Some(&reply));
    authenticated.headers.remove("x-csrf-token");
    assert!(matches!(
        service.execute(authenticated, Action::Disable).await,
        Err(AuthError::Forbidden)
    ));
    let mut authenticated = context(Some(&reply));
    authenticated
        .headers
        .insert(header::AUTHORIZATION, "Bearer incorrect".parse().unwrap());
    assert!(matches!(
        service
            .execute(authenticated, Action::Check { mutation: false })
            .await,
        Err(AuthError::Unauthorized)
    ));
}

#[tokio::test]
async fn reset_requires_exclusive_access_and_preserves_other_files() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("config.toml"), "locale = 'en'").unwrap();
    let service = AuthService::open(dir.path(), AuthConfig::default()).unwrap();
    service.execute(context(None), setup("a")).await.unwrap();
    assert!(reset(dir.path()).is_err());
    drop(service);
    reset(dir.path()).unwrap();
    assert_eq!(
        std::fs::read_to_string(dir.path().join("config.toml")).unwrap(),
        "locale = 'en'"
    );
    let service = AuthService::open(dir.path(), AuthConfig::default()).unwrap();
    assert_eq!(
        service
            .execute(context(None), Action::Session)
            .await
            .unwrap()
            .body["password_enabled"],
        false
    );
}

#[tokio::test]
async fn reset_disables_persisted_iroh_without_replacing_identity() {
    let dir = tempfile::tempdir().unwrap();
    let mut config = crate::config::AppConfig::default();
    config.iroh.enabled = true;
    config
        .save_to_path(&dir.path().join("config.toml"))
        .unwrap();
    let identity = videnoa_transport::Identity::open(dir.path()).unwrap();
    let endpoint_id = identity.id();
    drop(identity);
    let service = AuthService::open(dir.path(), AuthConfig::default()).unwrap();
    service.execute(context(None), setup("a")).await.unwrap();
    drop(service);
    reset(dir.path()).unwrap();
    let config = crate::config::AppConfig::load_from_path(&dir.path().join("config.toml")).unwrap();
    assert!(!config.iroh.enabled);
    assert_eq!(
        videnoa_transport::Identity::open(dir.path()).unwrap().id(),
        endpoint_id
    );
}

#[tokio::test]
async fn bearer_unicode_origin_limits_and_policy_changes() {
    let dir = tempfile::tempdir().unwrap();
    let service = AuthService::open(dir.path(), AuthConfig::default()).unwrap();
    let mut foreign = context(None);
    foreign
        .headers
        .insert(header::ORIGIN, "http://other.invalid".parse().unwrap());
    assert!(matches!(
        service.execute(foreign, setup("a")).await,
        Err(AuthError::Forbidden)
    ));
    // HTTP strips leading and trailing whitespace from header values, so such
    // a password would work in the browser but not as a Bearer token.
    for invalid in [
        "",
        "\n",
        &"a".repeat(1025),
        " secret",
        "secret ",
        " 中文 ",
        "\u{3000}secret",
    ] {
        assert!(matches!(
            service.execute(context(None), setup(invalid)).await,
            Err(AuthError::Invalid)
        ));
    }
    let reply = service
        .execute(context(None), setup("中 文"))
        .await
        .unwrap();
    let mut bearer = context(None);
    bearer.headers.remove(header::ORIGIN);
    bearer.headers.insert(
        header::AUTHORIZATION,
        axum::http::HeaderValue::from_bytes("Bearer 中 文".as_bytes()).unwrap(),
    );
    assert!(service
        .execute(bearer.clone(), Action::Check { mutation: true })
        .await
        .is_ok());
    service
        .reconfigure(AuthConfig {
            secure_cookie: true,
            ..AuthConfig::default()
        })
        .unwrap();
    assert!(matches!(
        service
            .execute(context(Some(&reply)), Action::Check { mutation: false })
            .await,
        Err(AuthError::Unauthorized)
    ));
    assert!(service
        .execute(bearer, Action::Check { mutation: true })
        .await
        .is_ok());
    let incorrect = uuid::Uuid::new_v4().to_string();
    for _ in 0..5 {
        assert!(matches!(
            service
                .execute(
                    context(None),
                    Action::Login {
                        password: incorrect.clone()
                    }
                )
                .await,
            Err(AuthError::Unauthorized)
        ));
    }
    assert!(matches!(
        service
            .execute(
                context(None),
                Action::Login {
                    password: incorrect.clone()
                }
            )
            .await,
        Err(AuthError::RateLimited)
    ));
}

#[tokio::test]
async fn shortening_expiry_is_immediate_and_extending_does_not_revive_sessions() {
    let dir = tempfile::tempdir().unwrap();
    let service = AuthService::open(dir.path(), AuthConfig::default()).unwrap();
    let reply = service.execute(context(None), setup("a")).await.unwrap();
    let now = Utc::now().timestamp();
    service
        .0
        .database
        .lock()
        .unwrap()
        .connection
        .execute(
            "UPDATE sessions SET created=?, last_seen=?",
            params![now - 60, now - 10],
        )
        .unwrap();
    service
        .reconfigure(AuthConfig {
            session_absolute_seconds: 30,
            session_idle_seconds: 20,
            secure_cookie: false,
        })
        .unwrap();
    assert!(matches!(
        service
            .execute(context(Some(&reply)), Action::Check { mutation: false })
            .await,
        Err(AuthError::Unauthorized)
    ));
    service.reconfigure(AuthConfig::default()).unwrap();
    // A stored deadline remains authoritative even after a policy extension.
    service
        .0
        .database
        .lock()
        .unwrap()
        .connection
        .execute("UPDATE sessions SET expires=?", [now - 1])
        .unwrap();
    assert!(matches!(
        service
            .execute(context(Some(&reply)), Action::Check { mutation: false })
            .await,
        Err(AuthError::Unauthorized)
    ));
    assert!(AuthConfig {
        session_idle_seconds: 0,
        ..AuthConfig::default()
    }
    .validate()
    .is_err());
    assert!(AuthConfig {
        session_absolute_seconds: u64::MAX,
        ..AuthConfig::default()
    }
    .validate()
    .is_err());
}

fn session_count(service: &AuthService) -> i64 {
    service
        .0
        .database
        .lock()
        .unwrap()
        .connection
        .query_row("SELECT COUNT(*) FROM sessions", [], |row| row.get(0))
        .unwrap()
}

#[tokio::test]
async fn toggling_secure_cookie_back_does_not_revive_unused_sessions() {
    let dir = tempfile::tempdir().unwrap();
    let service = AuthService::open(dir.path(), AuthConfig::default()).unwrap();
    let reply = service.execute(context(None), setup("a")).await.unwrap();
    let secure = AuthConfig {
        secure_cookie: true,
        ..AuthConfig::default()
    };

    // The session is not used while the policy differs.
    service.reconfigure(secure.clone()).unwrap();
    service.reconfigure(AuthConfig::default()).unwrap();
    assert_eq!(session_count(&service), 0);
    assert!(matches!(
        service
            .execute(context(Some(&reply)), Action::Check { mutation: false })
            .await,
        Err(AuthError::Unauthorized)
    ));

    // Also when the policy changed while the service was stopped.
    let reply = service
        .execute(
            context(None),
            Action::Login {
                password: "a".into(),
            },
        )
        .await
        .unwrap();
    drop(service);
    drop(AuthService::open(dir.path(), secure).unwrap());
    let service = AuthService::open(dir.path(), AuthConfig::default()).unwrap();
    assert_eq!(session_count(&service), 0);
    assert!(matches!(
        service
            .execute(context(Some(&reply)), Action::Check { mutation: false })
            .await,
        Err(AuthError::Unauthorized)
    ));
}

#[tokio::test]
async fn a_session_unused_while_expiry_was_shorter_stays_expired() {
    let dir = tempfile::tempdir().unwrap();
    let service = AuthService::open(dir.path(), AuthConfig::default()).unwrap();
    let short = AuthConfig {
        session_absolute_seconds: 30,
        session_idle_seconds: 20,
        secure_cookie: false,
    };
    let age_sessions = |service: &AuthService| {
        let now = Utc::now().timestamp();
        service
            .0
            .database
            .lock()
            .unwrap()
            .connection
            .execute(
                "UPDATE sessions SET created=?, last_seen=?",
                params![now - 60, now - 10],
            )
            .unwrap();
    };
    let reply = service.execute(context(None), setup("a")).await.unwrap();
    age_sessions(&service);

    // Shortening and lengthening again without using the session.
    service.reconfigure(short.clone()).unwrap();
    service.reconfigure(AuthConfig::default()).unwrap();
    assert!(matches!(
        service
            .execute(context(Some(&reply)), Action::Check { mutation: false })
            .await,
        Err(AuthError::Unauthorized)
    ));

    // A session within the shorter limits keeps its clamped deadlines.
    let fresh = service
        .execute(
            context(None),
            Action::Login {
                password: "a".into(),
            },
        )
        .await
        .unwrap();
    service.reconfigure(short.clone()).unwrap();
    service.reconfigure(AuthConfig::default()).unwrap();
    let (expires, idle_expires): (i64, i64) = service
        .0
        .database
        .lock()
        .unwrap()
        .connection
        .query_row("SELECT expires, idle_expires FROM sessions", [], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })
        .unwrap();
    assert!(expires <= Utc::now().timestamp() + 30);
    assert!(idle_expires <= Utc::now().timestamp() + 20);
    assert!(service
        .execute(context(Some(&fresh)), Action::Check { mutation: false })
        .await
        .is_ok());

    // Across restarts: stopped once with the shorter policy.
    age_sessions(&service);
    drop(service);
    drop(AuthService::open(dir.path(), short).unwrap());
    let service = AuthService::open(dir.path(), AuthConfig::default()).unwrap();
    assert_eq!(session_count(&service), 0);
    assert!(matches!(
        service
            .execute(context(Some(&fresh)), Action::Check { mutation: false })
            .await,
        Err(AuthError::Unauthorized)
    ));
}

#[tokio::test]
async fn http_routes_protect_business_apis_but_keep_health_and_websocket_public() {
    use axum::body::{to_bytes, Body};
    use tower::ServiceExt;
    let dir = tempfile::tempdir().unwrap();
    let config = crate::config::AppConfig::default();
    let state = super::super::app_state_with_config(
        config,
        dir.path().join("config.toml"),
        dir.path().to_owned(),
    );
    state.ensure_auth_ready().unwrap();
    let service = state.inner.auth.as_ref().unwrap();
    let password = uuid::Uuid::new_v4().to_string();
    let reply = service
        .execute(context(None), setup(&password))
        .await
        .unwrap();
    let router = super::super::app_router(state.clone());
    for endpoint in [
        "/api/about",
        "/api/jobs",
        "/api/config",
        "/api/nodes",
        "/api/fs/list",
        "/api/files/private",
        "/api/preview/frames/test/file.png",
    ] {
        let request = axum::http::Request::builder()
            .uri(endpoint)
            .body(Body::empty())
            .unwrap();
        assert_eq!(
            router.clone().oneshot(request).await.unwrap().status(),
            StatusCode::UNAUTHORIZED,
            "{endpoint}"
        );
    }
    let response = router
        .clone()
        .oneshot(
            axum::http::Request::builder()
                .uri("/api/health")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    // Missing job/upgrade metadata can fail normally, but must never require authentication.
    let response = router
        .clone()
        .oneshot(
            axum::http::Request::builder()
                .uri("/api/jobs/missing/ws")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_ne!(response.status(), StatusCode::UNAUTHORIZED);
    let mut request = axum::http::Request::builder()
        .uri("/api/config")
        .body(Body::empty())
        .unwrap();
    *request.headers_mut() = context(Some(&reply)).headers;
    let response = router.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    assert!(!std::str::from_utf8(&body).unwrap().contains(&password));
    assert!(!std::str::from_utf8(&body).unwrap().contains("argon2"));
    let mut request = axum::http::Request::builder()
        .uri("/api/jobs")
        .header(header::AUTHORIZATION, format!("Bearer {password}"))
        .body(Body::empty())
        .unwrap();
    request.extensions_mut().insert(ConnectInfo(
        "127.0.0.1:13000".parse::<SocketAddr>().unwrap(),
    ));
    assert_eq!(
        router.oneshot(request).await.unwrap().status(),
        StatusCode::OK
    );
}

#[test]
fn corrupt_authentication_database_does_not_open() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("auth.sqlite3"), b"corrupt database").unwrap();
    assert!(AuthService::open(dir.path(), AuthConfig::default()).is_err());
}

#[tokio::test]
async fn anonymous_websocket_survives_password_rotation_and_disable() {
    use super::super::{Job, JobStatus, JobWsEvent};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let dir = tempfile::tempdir().unwrap();
    let state = super::super::app_state_with_config(
        crate::config::AppConfig::default(),
        dir.path().join("config.toml"),
        dir.path().to_owned(),
    );
    let auth = state.inner.auth.as_ref().unwrap().clone();
    let session = auth.execute(context(None), setup("a")).await.unwrap();
    // Test-only in-memory job: exercises the real socket without starting inference.
    state.inner.jobs.insert(
        "socket-test".into(),
        Job {
            id: "socket-test".into(),
            status: JobStatus::Running,
            workflow: crate::graph::PipelineGraph::new(),
            created_at: Utc::now(),
            started_at: None,
            completed_at: None,
            progress: None,
            error: None,
            cancel_token: tokio_util::sync::CancellationToken::new(),
            params: None,
            workflow_name: "socket-test".into(),
            workflow_source: "test".into(),
            rerun_of_job_id: None,
            cancel_request: None,
        },
    );
    let (sender, _) = tokio::sync::broadcast::channel(8);
    state
        .inner
        .progress_senders
        .insert("socket-test".into(), sender.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let router = super::super::app_router(state);
    let server = tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    let mut stream = tokio::net::TcpStream::connect(address).await.unwrap();
    stream.write_all(format!("GET /api/jobs/socket-test/ws HTTP/1.1\r\nHost: {address}\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n").as_bytes()).await.unwrap();
    let mut headers = Vec::new();
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        while !headers.ends_with(b"\r\n\r\n") {
            headers.push(stream.read_u8().await.unwrap());
        }
    })
    .await
    .unwrap();
    assert!(headers.starts_with(b"HTTP/1.1 101"));
    let rotated = auth
        .execute(context(Some(&session)), setup("b"))
        .await
        .unwrap();
    for frame in 1..=2 {
        if frame == 2 {
            auth.execute(context(Some(&rotated)), Action::Disable)
                .await
                .unwrap();
        }
        sender
            .send(JobWsEvent::Progress {
                current_frame: frame,
                total_frames: Some(2),
                fps: 1.0,
                eta_seconds: None,
            })
            .unwrap();
        let value = tokio::time::timeout(std::time::Duration::from_secs(3), async {
            assert_eq!(stream.read_u8().await.unwrap(), 0x81);
            let length = stream.read_u8().await.unwrap();
            assert!(length < 126);
            let mut body = vec![0; length as usize];
            stream.read_exact(&mut body).await.unwrap();
            serde_json::from_slice::<Value>(&body).unwrap()
        })
        .await
        .unwrap();
        assert_eq!(value["current_frame"], frame);
    }
    drop(stream);
    server.abort();
}

fn bearer_context(password: &str) -> RequestContext {
    let mut request = context(None);
    request.headers.insert(
        header::AUTHORIZATION,
        axum::http::HeaderValue::from_bytes(format!("Bearer {password}").as_bytes()).unwrap(),
    );
    request
}

#[tokio::test]
async fn bearer_cache_is_ephemeral_and_tracks_committed_password_rotation() {
    let dir = tempfile::tempdir().unwrap();
    let first = uuid::Uuid::new_v4().to_string();
    let second = format!("短 {} 文", uuid::Uuid::new_v4());
    let service = AuthService::open(dir.path(), AuthConfig::default()).unwrap();
    service.execute(context(None), setup(&first)).await.unwrap();
    assert!(service
        .0
        .database
        .lock()
        .unwrap()
        .cached_password_digest
        .is_some());
    drop(service);

    let service = AuthService::open(dir.path(), AuthConfig::default()).unwrap();
    assert!(service
        .0
        .database
        .lock()
        .unwrap()
        .cached_password_digest
        .is_none());
    for expected in [1, 1, 1] {
        service
            .execute(bearer_context(&first), Action::Check { mutation: false })
            .await
            .unwrap();
        assert_eq!(
            service.0.database.lock().unwrap().slow_verifications,
            expected
        );
    }
    assert!(matches!(
        service
            .execute(bearer_context(&second), Action::Check { mutation: false })
            .await,
        Err(AuthError::Unauthorized)
    ));
    let rotated = service
        .execute(bearer_context(&first), setup(&second))
        .await
        .unwrap();
    let before = service.0.database.lock().unwrap().slow_verifications;
    service
        .execute(bearer_context(&second), Action::Check { mutation: true })
        .await
        .unwrap();
    assert_eq!(
        service.0.database.lock().unwrap().slow_verifications,
        before
    );
    assert!(matches!(
        service
            .execute(bearer_context(&first), Action::Check { mutation: false })
            .await,
        Err(AuthError::Unauthorized)
    ));
    {
        let database = service.0.database.lock().unwrap();
        let hash = stored_hash(&database.connection).unwrap().unwrap();
        assert!(hash.starts_with("$argon2id$v=19$m=19456,t=2,p=1$"));
        assert!(Argon2::default()
            .verify_password(second.as_bytes(), &PasswordHash::new(&hash).unwrap())
            .is_ok());
        let columns: Vec<String> = database
            .connection
            .prepare("PRAGMA table_info(credential)")
            .unwrap()
            .query_map([], |row| row.get(1))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert_eq!(columns, ["id", "password_hash"]);
    }
    service
        .execute(context(Some(&rotated)), Action::Disable)
        .await
        .unwrap();
    assert!(service
        .0
        .database
        .lock()
        .unwrap()
        .cached_password_digest
        .is_none());
    service.execute(context(None), setup(&first)).await.unwrap();
    assert!(reset(dir.path()).is_err()); // A live instance cannot retain a cache across external reset.
    drop(service);
    reset(dir.path()).unwrap();
    let service = AuthService::open(dir.path(), AuthConfig::default()).unwrap();
    let database = service.0.database.lock().unwrap();
    assert!(database.cached_password_digest.is_none());
    assert!(stored_hash(&database.connection).unwrap().is_none());
}

fn open_access_state(dir: &Path, mut config: crate::config::AppConfig) -> AppState {
    config.paths.workflows_dir = dir.join("workflows");
    let state =
        super::super::app_state_with_config(config, dir.join("config.toml"), dir.to_owned());
    state.ensure_auth_ready().unwrap();
    state
}

/// A browser request whose Origin matches its Host, as a rebinding page sends it.
fn host_request(
    method: &str,
    uri: &str,
    host: &str,
    body: Value,
) -> axum::http::Request<axum::body::Body> {
    axum::http::Request::builder()
        .method(method)
        .uri(uri)
        .header(header::HOST, host)
        .header(header::ORIGIN, format!("http://{host}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(axum::body::Body::from(body.to_string()))
        .unwrap()
}

async fn error_message(response: Response) -> String {
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    serde_json::from_slice::<Value>(&body).unwrap()["error"]
        .as_str()
        .unwrap()
        .to_owned()
}

#[tokio::test]
async fn open_access_rejects_rebound_host_on_business_and_setup_routes() {
    use tower::ServiceExt;
    let dir = tempfile::tempdir().unwrap();
    let state = open_access_state(dir.path(), crate::config::AppConfig::default());
    let router = super::super::app_router(state.clone());
    let workflow =
        json!({"name": "rebind", "description": "", "workflow": {"nodes": [], "connections": []}});

    let response = router
        .clone()
        .oneshot(host_request(
            "POST",
            "/api/workflows",
            "evil.example:38123",
            workflow,
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let body: Value = serde_json::from_slice(&body).unwrap();
    let message = body["error"].as_str().unwrap_or_default();
    assert!(message.contains("evil.example"), "{message}");
    assert!(message.contains("server.allowed_hosts"), "{message}");
    // A Controller tells this refusal from rejected credentials by its code.
    assert_eq!(body["code"], "host_not_allowed", "{body}");
    assert!(!dir.path().join("workflows/rebind.json").exists());

    // The rebinding page must not be able to claim the first password either.
    let password = json!({"password": "taken", "password_confirmation": "taken"});
    let response = router
        .clone()
        .oneshot(host_request(
            "PUT",
            "/api/auth/password",
            "evil.example:38123",
            password,
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert!(!state
        .inner
        .auth
        .as_ref()
        .unwrap()
        .password_enabled()
        .unwrap());

    for (method, uri) in [
        ("GET", "/api/fs/list?path=/"),
        ("GET", "/api/auth/session"),
        ("POST", "/api/auth/login"),
        ("GET", "/api/jobs/missing/ws"),
        ("GET", "/api/missing"),
    ] {
        let response = router
            .clone()
            .oneshot(host_request(method, uri, "evil.example", Value::Null))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::FORBIDDEN, "{method} {uri}");
    }
}

#[tokio::test]
async fn open_access_rejects_rebound_websocket_upgrade() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let dir = tempfile::tempdir().unwrap();
    let state = open_access_state(dir.path(), crate::config::AppConfig::default());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let router = super::super::app_router(state);
    let server = tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    let mut stream = tokio::net::TcpStream::connect(address).await.unwrap();
    stream.write_all(format!("GET /api/jobs/socket-test/ws HTTP/1.1\r\nHost: evil.example:{}\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n", address.port()).as_bytes()).await.unwrap();
    let mut status = [0; 12];
    tokio::time::timeout(
        std::time::Duration::from_secs(3),
        stream.read_exact(&mut status),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(&status, b"HTTP/1.1 403");
    server.abort();
}

#[tokio::test]
async fn open_access_accepts_ip_loopback_machine_and_configured_hosts() {
    use tower::ServiceExt;
    let dir = tempfile::tempdir().unwrap();
    let mut config = crate::config::AppConfig::default();
    config.server.allowed_hosts = vec!["Media-Box.lan".into()];
    let state = open_access_state(dir.path(), config);
    let router = super::super::app_router(state.clone());
    let mut hosts = vec![
        "127.0.0.1:3000".to_owned(),
        "127.0.0.1".to_owned(),
        "[::1]:3000".to_owned(),
        "192.168.1.20:3000".to_owned(),
        "[fe80::1]".to_owned(),
        "localhost:3000".to_owned(),
        "LOCALHOST".to_owned(),
        "app.localhost:5173".to_owned(),
        "media-box.lan:3000".to_owned(),
        "MEDIA-BOX.LAN.".to_owned(),
    ];
    hosts.extend(
        local_machine_names()
            .iter()
            .map(|name| format!("{name}:3000")),
    );
    for host in hosts {
        let response = router
            .clone()
            .oneshot(host_request("GET", "/api/config", &host, Value::Null))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK, "{host}");
    }
    // Configured names take effect without a restart.
    state.inner.config.write().await.server.allowed_hosts = vec!["nas.local".into()];
    for (host, status) in [
        ("nas.local:3000", StatusCode::OK),
        ("media-box.lan:3000", StatusCode::FORBIDDEN),
    ] {
        let response = router
            .clone()
            .oneshot(host_request("GET", "/api/config", host, Value::Null))
            .await
            .unwrap();
        assert_eq!(response.status(), status, "{host}");
    }
    // Requests without Host are not from a browser and keep working, as before.
    let request = axum::http::Request::builder()
        .uri("/api/config")
        .body(axum::body::Body::empty())
        .unwrap();
    assert_eq!(
        router.clone().oneshot(request).await.unwrap().status(),
        StatusCode::OK
    );
    let mut config = state.inner.config.read().await.clone();
    config.server.allowed_hosts = vec!["nas.local:3000".into()];
    let response = router
        .oneshot(host_request(
            "PUT",
            "/api/config",
            "localhost:3000",
            serde_json::to_value(config).unwrap(),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert!(error_message(response)
        .await
        .contains("server.allowed_hosts"));
}

#[test]
fn host_names_reject_lookalikes_and_credentials() {
    let machine = machine_names(Some("Worker-01.example.lan.".into()));
    assert_eq!(
        machine,
        ["worker-01.example.lan", "worker-01", "worker-01.local"]
    );
    assert!(machine_names(None).is_empty());
    for host in ["worker-01:3000", "worker-01.local", "WORKER-01.EXAMPLE.LAN"] {
        assert!(host_allowed(host, &machine, &[]), "{host}");
    }
    for host in [
        "",
        "evil.example",
        "localhost.evil.example",
        "worker-01.evil.example",
        "evil.example@127.0.0.1",
        "127.0.0.1/evil",
        "localhost:99999",
        "evil example",
        "::1",
    ] {
        assert!(!host_allowed(host, &machine, &[]), "{host}");
    }
}

#[tokio::test]
async fn an_untrusted_host_gains_nothing_when_the_password_is_removed_meanwhile() {
    // A request from an untrusted Host passed `check_host` while a password
    // was set; by the time its authentication operation runs, there is none.
    let dir = tempfile::tempdir().unwrap();
    let service = AuthService::open(dir.path(), AuthConfig::default()).unwrap();
    let mut rebound = context(None);
    rebound.host_trusted = false;
    rebound
        .headers
        .insert(header::HOST, "evil.example:38123".parse().unwrap());
    rebound
        .headers
        .insert(header::ORIGIN, "http://evil.example:38123".parse().unwrap());

    for action in [
        Action::Check { mutation: false },
        Action::Check { mutation: true },
    ] {
        let refused = service.execute(rebound.clone(), action).await;
        assert!(
            matches!(&refused, Err(AuthError::HostNotAllowed(host)) if host == "evil.example:38123"),
            "{:?}",
            refused.err()
        );
    }
    let refused = service.execute(rebound.clone(), setup("taken")).await;
    assert!(matches!(refused, Err(AuthError::HostNotAllowed(_))));
    assert!(!service.password_enabled().unwrap());

    // The refusal is the Host check's own 403.
    let response = AuthError::HostNotAllowed("evil.example:38123".into()).into_response();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let body: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(body["code"], "host_not_allowed");

    // A trusted Host still has open access and may set the first password.
    assert!(service
        .execute(context(None), Action::Check { mutation: true })
        .await
        .is_ok());
    assert!(service.execute(context(None), setup("mine")).await.is_ok());
}

#[tokio::test]
async fn a_password_claim_waiting_for_settings_is_refused_after_disable() {
    use tower::ServiceExt;
    let dir = tempfile::tempdir().unwrap();
    let state = open_access_state(dir.path(), crate::config::AppConfig::default());
    let auth = state.inner.auth.as_ref().unwrap().clone();
    let session = auth.execute(context(None), setup("first")).await.unwrap();
    let router = super::super::app_router(state.clone());

    // Given: a claim from a rebound Host that passed the Host check because a
    // password was set, and now waits for the settings lock.
    let settings = state.inner.settings_lock.lock().await;
    let claim = tokio::spawn(router.oneshot(host_request(
        "PUT",
        "/api/auth/password",
        "evil.example:38123",
        json!({"password": "taken", "password_confirmation": "taken"}),
    )));
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    assert!(!claim.is_finished());

    // When: the administrator removes the password meanwhile.
    auth.execute(context(Some(&session)), Action::Disable)
        .await
        .unwrap();
    drop(settings);

    // Then: the claim is refused and no password is set.
    let response = claim.await.unwrap().unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert!(!auth.password_enabled().unwrap());
}

#[tokio::test]
async fn password_protection_is_unchanged_for_any_host() {
    use tower::ServiceExt;
    let dir = tempfile::tempdir().unwrap();
    let state = open_access_state(dir.path(), crate::config::AppConfig::default());
    let auth = state.inner.auth.as_ref().unwrap().clone();
    let password = uuid::Uuid::new_v4().to_string();
    auth.execute(context(None), setup(&password)).await.unwrap();
    let router = super::super::app_router(state);

    let mut request = host_request("GET", "/api/config", "nas.example:3000", Value::Null);
    request.headers_mut().insert(
        header::AUTHORIZATION,
        format!("Bearer {password}").parse().unwrap(),
    );
    request.extensions_mut().insert(ConnectInfo(
        "192.168.1.30:50000".parse::<SocketAddr>().unwrap(),
    ));
    assert_eq!(
        router.clone().oneshot(request).await.unwrap().status(),
        StatusCode::OK
    );
    let response = router
        .clone()
        .oneshot(host_request(
            "GET",
            "/api/config",
            "nas.example:3000",
            Value::Null,
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    let response = router
        .oneshot(host_request(
            "GET",
            "/api/auth/session",
            "nas.example:3000",
            Value::Null,
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);

    // Disabling the password makes the Host check apply again.
    let session = auth
        .execute(context(None), Action::Login { password })
        .await
        .unwrap();
    auth.execute(context(Some(&session)), Action::Disable)
        .await
        .unwrap();
    assert!(!auth.0.password_set.load(Ordering::SeqCst));
}

#[tokio::test]
async fn limited_peer_cannot_use_the_bearer_cache_as_an_oracle() {
    let dir = tempfile::tempdir().unwrap();
    let password = uuid::Uuid::new_v4().to_string();
    let service = AuthService::open(dir.path(), AuthConfig::default()).unwrap();
    service
        .execute(context(None), setup(&password))
        .await
        .unwrap();
    // A good Bearer warms the cache, as Controller health probes do.
    service
        .execute(bearer_context(&password), Action::Check { mutation: false })
        .await
        .unwrap();
    let incorrect = uuid::Uuid::new_v4().to_string();
    for _ in 0..5 {
        assert!(matches!(
            service
                .execute(
                    bearer_context(&incorrect),
                    Action::Check { mutation: false }
                )
                .await,
            Err(AuthError::Unauthorized)
        ));
    }
    let before = service.0.database.lock().unwrap().slow_verifications;
    for guess in [&incorrect, &password] {
        assert!(matches!(
            service
                .execute(bearer_context(guess), Action::Check { mutation: false })
                .await,
            Err(AuthError::RateLimited)
        ));
    }
    assert_eq!(
        service.0.database.lock().unwrap().slow_verifications,
        before
    );
}

#[tokio::test]
async fn failed_password_commit_rolls_the_transaction_back() {
    let dir = tempfile::tempdir().unwrap();
    let service = AuthService::open(dir.path(), AuthConfig::default()).unwrap();
    {
        // A deferred foreign-key violation makes COMMIT itself fail and, in
        // SQLite, leaves the transaction open.
        let database = service.0.database.lock().unwrap();
        database
            .connection
            .execute_batch(
                "PRAGMA foreign_keys=ON;
                 CREATE TABLE fk_target(id INTEGER PRIMARY KEY);
                 CREATE TABLE fk_source(target INTEGER REFERENCES fk_target(id) DEFERRABLE INITIALLY DEFERRED);
                 CREATE TRIGGER break_commit AFTER INSERT ON credential BEGIN
                     INSERT INTO fk_source VALUES (1);
                 END;",
            )
            .unwrap();
    }
    assert!(service
        .execute(context(None), setup("commit failure test"))
        .await
        .is_err());
    let database = service.0.database.lock().unwrap();
    assert!(database.connection.is_autocommit());
    assert!(stored_hash(&database.connection).unwrap().is_none());
}

fn context_from(ip: &str, reply: Option<&Reply>) -> RequestContext {
    let mut request = context(reply);
    request.peer = Some(ip.parse().unwrap());
    request
}

fn bearer_context_from(ip: &str, password: &str) -> RequestContext {
    let mut request = bearer_context(password);
    request.peer = Some(ip.parse().unwrap());
    request
}

#[tokio::test]
async fn bearer_cache_hit_does_not_clear_failures_until_full_verification() {
    let dir = tempfile::tempdir().unwrap();
    let password = uuid::Uuid::new_v4().to_string();
    let incorrect = uuid::Uuid::new_v4().to_string();
    let service = AuthService::open(dir.path(), AuthConfig::default()).unwrap();
    service
        .execute(context(None), setup(&password))
        .await
        .unwrap();

    // Four failures followed by a cached Bearer hit must keep the failure count.
    for _ in 0..4 {
        assert!(matches!(
            service
                .execute(
                    bearer_context_from("127.0.0.1", &incorrect),
                    Action::Check { mutation: false }
                )
                .await,
            Err(AuthError::Unauthorized)
        ));
    }
    let before_cache_hit = service.0.database.lock().unwrap().slow_verifications;
    service
        .execute(
            bearer_context_from("127.0.0.1", &password),
            Action::Check { mutation: false },
        )
        .await
        .unwrap();
    assert_eq!(
        service.0.database.lock().unwrap().slow_verifications,
        before_cache_hit
    );
    assert!(matches!(
        service
            .execute(
                bearer_context_from("127.0.0.1", &incorrect),
                Action::Check { mutation: false }
            )
            .await,
        Err(AuthError::Unauthorized)
    ));
    assert!(matches!(
        service
            .execute(
                bearer_context_from("127.0.0.1", &password),
                Action::Check { mutation: false }
            )
            .await,
        Err(AuthError::RateLimited)
    ));

    // A full Argon2 verification via Login clears the peer's failures.
    for _ in 0..4 {
        assert!(matches!(
            service
                .execute(
                    context_from("127.0.0.2", None),
                    Action::Login {
                        password: incorrect.clone()
                    }
                )
                .await,
            Err(AuthError::Unauthorized)
        ));
    }
    let before_login = service.0.database.lock().unwrap().slow_verifications;
    service
        .execute(
            context_from("127.0.0.2", None),
            Action::Login {
                password: password.clone(),
            },
        )
        .await
        .unwrap();
    assert_eq!(
        service.0.database.lock().unwrap().slow_verifications,
        before_login + 1
    );
    for _ in 0..4 {
        assert!(matches!(
            service
                .execute(
                    context_from("127.0.0.2", None),
                    Action::Login {
                        password: incorrect.clone()
                    }
                )
                .await,
            Err(AuthError::Unauthorized)
        ));
    }

    // A cold Bearer miss runs full Argon2 and clears failures; a subsequent hit does not.
    drop(service);
    let service = AuthService::open(dir.path(), AuthConfig::default()).unwrap();
    for _ in 0..4 {
        assert!(matches!(
            service
                .execute(
                    bearer_context_from("127.0.0.3", &incorrect),
                    Action::Check { mutation: false }
                )
                .await,
            Err(AuthError::Unauthorized)
        ));
    }
    let before_cold_bearer = service.0.database.lock().unwrap().slow_verifications;
    service
        .execute(
            bearer_context_from("127.0.0.3", &password),
            Action::Check { mutation: false },
        )
        .await
        .unwrap();
    assert_eq!(
        service.0.database.lock().unwrap().slow_verifications,
        before_cold_bearer + 1
    );
    for _ in 0..4 {
        assert!(matches!(
            service
                .execute(
                    bearer_context_from("127.0.0.3", &incorrect),
                    Action::Check { mutation: false }
                )
                .await,
            Err(AuthError::Unauthorized)
        ));
    }
    service
        .execute(
            bearer_context_from("127.0.0.3", &password),
            Action::Check { mutation: false },
        )
        .await
        .unwrap();
    assert!(matches!(
        service
            .execute(
                bearer_context_from("127.0.0.3", &incorrect),
                Action::Check { mutation: false }
            )
            .await,
        Err(AuthError::Unauthorized)
    ));
    assert!(matches!(
        service
            .execute(
                bearer_context_from("127.0.0.3", &incorrect),
                Action::Check { mutation: false }
            )
            .await,
        Err(AuthError::RateLimited)
    ));
}

fn fresh_iroh_peer() -> videnoa_transport::EndpointId {
    let dir = tempfile::tempdir().unwrap();
    videnoa_transport::Identity::open(dir.path()).unwrap().id()
}

#[tokio::test]
async fn unknown_iroh_peers_share_rate_limit_bucket_while_known_peers_keep_their_own() {
    use videnoa_transport::TunnelError;

    let dir = tempfile::tempdir().unwrap();
    let password = uuid::Uuid::new_v4().to_string();
    let incorrect = uuid::Uuid::new_v4().to_string();
    let service = AuthService::open(dir.path(), AuthConfig::default()).unwrap();
    service
        .execute(context(None), setup(&password))
        .await
        .unwrap();
    drop(service);

    // Reopen with a cold Bearer cache so we exercise both cold Argon2 and warm
    // cache-hit recognition of legitimate iroh peers.
    let service = AuthService::open(dir.path(), AuthConfig::default()).unwrap();
    let known_cold = fresh_iroh_peer();
    let known_warm = fresh_iroh_peer();
    service
        .verify_tunnel(known_cold, password.clone())
        .await
        .unwrap();
    let after_cold = service.0.database.lock().unwrap().slow_verifications;
    service
        .verify_tunnel(known_warm, password.clone())
        .await
        .unwrap();
    assert_eq!(
        service.0.database.lock().unwrap().slow_verifications,
        after_cold
    );

    // Five failures from five distinct unknown endpoint ids exhaust the shared
    // bucket; further unknown endpoint ids are rate-limited without Argon2.
    for _ in 0..5 {
        assert_eq!(
            service
                .verify_tunnel(fresh_iroh_peer(), incorrect.clone())
                .await,
            Err(TunnelError::Unauthorized)
        );
    }
    let before_limited = service.0.database.lock().unwrap().slow_verifications;
    for guess in [&incorrect, &password] {
        assert_eq!(
            service
                .verify_tunnel(fresh_iroh_peer(), guess.clone())
                .await,
            Err(TunnelError::RateLimited)
        );
    }
    assert_eq!(
        service.0.database.lock().unwrap().slow_verifications,
        before_limited
    );

    // Both previously authenticated peers keep their own buckets and remain usable.
    service
        .verify_tunnel(known_cold, password.clone())
        .await
        .unwrap();
    service
        .verify_tunnel(known_warm, password.clone())
        .await
        .unwrap();

    // Exhausting one known peer's bucket limits only that peer.
    for _ in 0..5 {
        assert_eq!(
            service.verify_tunnel(known_cold, incorrect.clone()).await,
            Err(TunnelError::Unauthorized)
        );
    }
    assert_eq!(
        service.verify_tunnel(known_cold, password.clone()).await,
        Err(TunnelError::RateLimited)
    );
    service
        .verify_tunnel(known_warm, password.clone())
        .await
        .unwrap();

    // A new unknown peer authenticating via cold Argon2 moves to its own bucket
    // without wiping prior unknown-bucket failures.
    drop(service);
    let service = AuthService::open(dir.path(), AuthConfig::default()).unwrap();
    for _ in 0..4 {
        assert_eq!(
            service
                .verify_tunnel(fresh_iroh_peer(), incorrect.clone())
                .await,
            Err(TunnelError::Unauthorized)
        );
    }
    let promoted = fresh_iroh_peer();
    service
        .verify_tunnel(promoted, password.clone())
        .await
        .unwrap();
    assert_eq!(
        service
            .verify_tunnel(fresh_iroh_peer(), incorrect.clone())
            .await,
        Err(TunnelError::Unauthorized)
    );
    assert_eq!(
        service
            .verify_tunnel(fresh_iroh_peer(), password.clone())
            .await,
        Err(TunnelError::RateLimited)
    );
    service
        .verify_tunnel(promoted, password.clone())
        .await
        .unwrap();

    // Rotating the password revokes previously known peers so old-password
    // holders cannot retain separate buckets against the new password.
    let next_password = uuid::Uuid::new_v4().to_string();
    service
        .execute(bearer_context(&password), setup(&next_password))
        .await
        .unwrap();
    assert_eq!(
        service.verify_tunnel(promoted, incorrect.clone()).await,
        Err(TunnelError::Unauthorized)
    );
    for _ in 0..4 {
        assert_eq!(
            service
                .verify_tunnel(fresh_iroh_peer(), incorrect.clone())
                .await,
            Err(TunnelError::Unauthorized)
        );
    }
    assert_eq!(
        service
            .verify_tunnel(fresh_iroh_peer(), next_password)
            .await,
        Err(TunnelError::RateLimited)
    );
}

#[tokio::test]
async fn known_iroh_peers_survive_a_restart_until_the_password_changes() {
    use videnoa_transport::TunnelError;

    let dir = tempfile::tempdir().unwrap();
    let password = uuid::Uuid::new_v4().to_string();
    let incorrect = uuid::Uuid::new_v4().to_string();
    let service = AuthService::open(dir.path(), AuthConfig::default()).unwrap();
    service
        .execute(context(None), setup(&password))
        .await
        .unwrap();
    // Given: the Controller authenticated over iroh before the Worker restarted.
    let controller = fresh_iroh_peer();
    service
        .verify_tunnel(controller, password.clone())
        .await
        .unwrap();
    drop(service);
    let service = AuthService::open(dir.path(), AuthConfig::default()).unwrap();

    // When: unknown peers exhaust the shared bucket.
    for _ in 0..5 {
        assert_eq!(
            service
                .verify_tunnel(fresh_iroh_peer(), incorrect.clone())
                .await,
            Err(TunnelError::Unauthorized)
        );
    }

    // Then: the Controller keeps its own bucket.
    service
        .verify_tunnel(controller, password.clone())
        .await
        .unwrap();

    // A password change forgets it, also across a restart.
    let next_password = uuid::Uuid::new_v4().to_string();
    service
        .execute(bearer_context(&password), setup(&next_password))
        .await
        .unwrap();
    drop(service);
    let service = AuthService::open(dir.path(), AuthConfig::default()).unwrap();
    for _ in 0..5 {
        assert_eq!(
            service
                .verify_tunnel(fresh_iroh_peer(), incorrect.clone())
                .await,
            Err(TunnelError::Unauthorized)
        );
    }
    assert_eq!(
        service.verify_tunnel(controller, next_password).await,
        Err(TunnelError::RateLimited)
    );
}

#[tokio::test]
async fn non_ascii_foreign_cookies_do_not_break_session_auth() {
    let dir = tempfile::tempdir().unwrap();
    let password = uuid::Uuid::new_v4().to_string();
    let service = AuthService::open(dir.path(), AuthConfig::default()).unwrap();
    let reply = service
        .execute(context(None), setup(&password))
        .await
        .unwrap();
    let session_pair = reply.cookie.as_deref().unwrap().split(';').next().unwrap();
    let cookie_name = session_pair.split('=').next().unwrap();

    // UTF-8 non-ASCII foreign cookie before our session cookie.
    let mut utf8_foreign = context(Some(&reply));
    let mut header_bytes = b"theme=\xe6\x9a\x97\xe8\x89\xb2; ".to_vec();
    header_bytes.extend_from_slice(session_pair.as_bytes());
    utf8_foreign.headers.insert(
        header::COOKIE,
        axum::http::HeaderValue::from_bytes(&header_bytes).unwrap(),
    );
    service
        .execute(utf8_foreign, Action::Check { mutation: true })
        .await
        .unwrap();

    // Raw non-UTF-8 obs-text bytes before and after our session cookie.
    let mut raw_foreign = context(Some(&reply));
    let mut header_bytes = b"foreign=\x80\xff; ".to_vec();
    header_bytes.extend_from_slice(session_pair.as_bytes());
    header_bytes.extend_from_slice(b"; \xfe=val\x81");
    raw_foreign.headers.insert(
        header::COOKIE,
        axum::http::HeaderValue::from_bytes(&header_bytes).unwrap(),
    );
    service
        .execute(raw_foreign.clone(), Action::Check { mutation: false })
        .await
        .unwrap();
    let session_reply = service
        .execute(raw_foreign.clone(), Action::Session)
        .await
        .unwrap();
    assert_eq!(session_reply.body["authenticated"], true);

    // Multiple Cookie headers (e.g. HTTP/2) with a non-ASCII first header and
    // a similarly prefixed foreign cookie name still find our session cookie.
    let mut multi_header = context(Some(&reply));
    multi_header.headers.remove(header::COOKIE);
    let mut first_header = b"foreign=\xff\xfe; ".to_vec();
    first_header.extend_from_slice(cookie_name.as_bytes());
    first_header.extend_from_slice(b"_extra=wrong");
    multi_header.headers.append(
        header::COOKIE,
        axum::http::HeaderValue::from_bytes(&first_header).unwrap(),
    );
    multi_header.headers.append(
        header::COOKIE,
        axum::http::HeaderValue::from_bytes(session_pair.as_bytes()).unwrap(),
    );
    service
        .execute(multi_header, Action::Check { mutation: false })
        .await
        .unwrap();

    // Non-UTF-8 bytes in our own cookie value are rejected cleanly.
    let mut invalid_own = context(None);
    let mut own_bytes = cookie_name.as_bytes().to_vec();
    own_bytes.extend_from_slice(b"=\x80\xff");
    invalid_own.headers.insert(
        header::COOKIE,
        axum::http::HeaderValue::from_bytes(&own_bytes).unwrap(),
    );
    assert!(matches!(
        service
            .execute(invalid_own, Action::Check { mutation: false })
            .await,
        Err(AuthError::Unauthorized)
    ));

    // Logout with a non-ASCII foreign cookie still revokes the session row.
    service.execute(raw_foreign, Action::Logout).await.unwrap();
    assert!(matches!(
        service
            .execute(context(Some(&reply)), Action::Check { mutation: false })
            .await,
        Err(AuthError::Unauthorized)
    ));
}

#[tokio::test]
async fn session_cookie_name_is_scoped_per_instance_and_survives_restart() {
    let dir_a = tempfile::tempdir().unwrap();
    let dir_b = tempfile::tempdir().unwrap();
    let service_a = AuthService::open(dir_a.path(), AuthConfig::default()).unwrap();
    let service_b = AuthService::open(dir_b.path(), AuthConfig::default()).unwrap();
    let password_a = uuid::Uuid::new_v4().to_string();
    let password_b = uuid::Uuid::new_v4().to_string();

    let reply_a = service_a
        .execute(context(None), setup(&password_a))
        .await
        .unwrap();
    let reply_b = service_b
        .execute(context(None), setup(&password_b))
        .await
        .unwrap();

    let pair_a = reply_a
        .cookie
        .as_deref()
        .unwrap()
        .split(';')
        .next()
        .unwrap();
    let pair_b = reply_b
        .cookie
        .as_deref()
        .unwrap()
        .split(';')
        .next()
        .unwrap();
    let name_a = pair_a.split('=').next().unwrap();
    let name_b = pair_b.split('=').next().unwrap();

    assert!(name_a.starts_with("videnoa_service_session_"), "{name_a}");
    assert!(name_b.starts_with("videnoa_service_session_"), "{name_b}");
    assert_ne!(name_a, name_b);

    // A browser on the same host sends cookies for both ports on every request.
    let combined = format!("{pair_a}; {pair_b}");
    let mut request_a = context(Some(&reply_a));
    request_a
        .headers
        .insert(header::COOKIE, combined.parse().unwrap());
    service_a
        .execute(request_a.clone(), Action::Check { mutation: true })
        .await
        .unwrap();

    let mut request_b = context(Some(&reply_b));
    request_b
        .headers
        .insert(header::COOKIE, combined.parse().unwrap());
    service_b
        .execute(request_b.clone(), Action::Check { mutation: true })
        .await
        .unwrap();

    // Another worker's cookie alone does not authenticate this worker.
    assert!(matches!(
        service_a
            .execute(context(Some(&reply_b)), Action::Check { mutation: false })
            .await,
        Err(AuthError::Unauthorized)
    ));

    // Logging out of worker A clears only worker A's scoped cookie.
    let logout_a = service_a.execute(request_a, Action::Logout).await.unwrap();
    let cleared_a = logout_a.cookie.as_deref().unwrap();
    assert!(
        cleared_a.starts_with(&format!("{name_a}=;")) && cleared_a.contains("Max-Age=0"),
        "{cleared_a}"
    );
    service_b
        .execute(request_b, Action::Check { mutation: true })
        .await
        .unwrap();

    // Disabling auth also clears only that worker's scoped cookie.
    let login_a = service_a
        .execute(
            context(None),
            Action::Login {
                password: password_a,
            },
        )
        .await
        .unwrap();
    let disable_a = service_a
        .execute(context(Some(&login_a)), Action::Disable)
        .await
        .unwrap();
    let disabled_cookie = disable_a.cookie.as_deref().unwrap();
    assert!(
        disabled_cookie.starts_with(&format!("{name_a}=;"))
            && disabled_cookie.contains("Max-Age=0"),
        "{disabled_cookie}"
    );

    // Reopening worker B preserves its cookie name and keeps existing sessions valid.
    drop(service_b);
    let service_b = AuthService::open(dir_b.path(), AuthConfig::default()).unwrap();
    service_b
        .execute(context(Some(&reply_b)), Action::Check { mutation: false })
        .await
        .unwrap();
    let login_b = service_b
        .execute(
            context(None),
            Action::Login {
                password: password_b,
            },
        )
        .await
        .unwrap();
    let relogin_name_b = login_b
        .cookie
        .as_deref()
        .unwrap()
        .split('=')
        .next()
        .unwrap();
    assert_eq!(relogin_name_b, name_b);

    // A corrupt stored cookie scope fails closed on open.
    drop(service_b);
    let connection = Connection::open(dir_b.path().join("auth.sqlite3")).unwrap();
    connection
        .execute(
            "UPDATE instance SET cookie_scope='bad;scope' WHERE id=1",
            [],
        )
        .unwrap();
    drop(connection);
    assert!(AuthService::open(dir_b.path(), AuthConfig::default()).is_err());
}

// Written by argon2 0.5.3, the version Videnoa used up to 0.1.11.
const ARGON2_0_5_3_PASSWORD: &str = "argon2 0.5.3 regression vector";
const ARGON2_0_5_3_HASH: &str =
    "$argon2id$v=19$m=19456,t=2,p=1$6fbPM6gp5TUkk+0cO2Blkw$nV8HWWor9GGGB1MCqu+ivhMgyX2WiBqb8jFF3OmNAxI";

#[tokio::test]
async fn credential_hashed_by_argon2_0_5_3_still_verifies() {
    let dir = tempfile::tempdir().unwrap();
    drop(AuthService::open(dir.path(), AuthConfig::default()).unwrap());
    Connection::open(dir.path().join("auth.sqlite3"))
        .unwrap()
        .execute("INSERT INTO credential VALUES (1, ?1)", [ARGON2_0_5_3_HASH])
        .unwrap();

    let service = AuthService::open(dir.path(), AuthConfig::default()).unwrap();
    service
        .execute(
            bearer_context(ARGON2_0_5_3_PASSWORD),
            Action::Check { mutation: false },
        )
        .await
        .unwrap();
    assert!(matches!(
        service
            .execute(
                bearer_context("argon2 0.5.3 wrong password"),
                Action::Check { mutation: false },
            )
            .await,
        Err(AuthError::Unauthorized)
    ));
}

#[tokio::test]
async fn new_passwords_keep_inner_spaces() {
    let dir = tempfile::tempdir().unwrap();
    let service = AuthService::open(dir.path(), AuthConfig::default()).unwrap();
    let reply = service
        .execute(context(None), setup("hello world"))
        .await
        .unwrap();
    service
        .execute(
            bearer_context("hello world"),
            Action::Check { mutation: false },
        )
        .await
        .unwrap();
    service
        .execute(context(Some(&reply)), setup("中 文"))
        .await
        .unwrap();
}

#[tokio::test]
async fn a_saved_password_with_edge_spaces_still_signs_in_and_can_be_replaced() {
    // Saved before new passwords were refused for leading or trailing spaces.
    let legacy = " 中文 ";
    let dir = tempfile::tempdir().unwrap();
    drop(AuthService::open(dir.path(), AuthConfig::default()).unwrap());
    let hash = Argon2::default()
        .hash_password(legacy.as_bytes())
        .unwrap()
        .to_string();
    Connection::open(dir.path().join("auth.sqlite3"))
        .unwrap()
        .execute("INSERT INTO credential VALUES (1, ?1)", [&hash])
        .unwrap();

    let service = AuthService::open(dir.path(), AuthConfig::default()).unwrap();
    let session = service
        .execute(
            context(None),
            Action::Login {
                password: legacy.to_owned(),
            },
        )
        .await
        .unwrap();
    assert!(matches!(
        service
            .execute(context(Some(&session)), setup(legacy))
            .await,
        Err(AuthError::Invalid)
    ));
    let replaced = service
        .execute(context(Some(&session)), setup("中文"))
        .await
        .unwrap();
    service
        .execute(bearer_context("中文"), Action::Check { mutation: false })
        .await
        .unwrap();
    service
        .execute(context(Some(&replaced)), Action::Disable)
        .await
        .unwrap();
}
