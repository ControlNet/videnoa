use super::*;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

#[tokio::test]
async fn disabled_iroh_status_does_not_create_identity() -> anyhow::Result<()> {
    let root = tempfile::tempdir()?;
    let state = test_state_with_data_dir(root.path().to_path_buf());
    assert!(!state.inner.config.read().await.iroh.enabled);
    for _ in 0..3 {
        state.reconcile_iroh().await?;
        let Json(status) = iroh::status(State(state.clone())).await.unwrap();
        let status = serde_json::to_value(status)?;
        assert_eq!(status["enabled"], false);
        assert_eq!(status["running"], false);
        assert!(status["endpoint_id"].is_null());
        assert!(status["error"].is_null());
        assert!(state.iroh_addr().await.is_none());
        assert!(!root.path().join("iroh.key").exists());
        assert!(!root.path().join("iroh.lock").exists());
    }
    Ok(())
}

#[tokio::test]
async fn disabled_iroh_status_does_not_open_existing_identity() -> anyhow::Result<()> {
    let root = tempfile::tempdir()?;
    let identity = videnoa_transport::Identity::open(root.path())?;
    let state = test_state_with_data_dir(root.path().to_path_buf());
    state.reconcile_iroh().await?;
    // Holding the identity lock makes any attempt to open it fail.
    let Json(status) = iroh::status(State(state.clone())).await.unwrap();
    let status = serde_json::to_value(status)?;
    assert_eq!(status["running"], false);
    assert!(status["endpoint_id"].is_null());
    assert!(status["error"].is_null());
    assert!(state.iroh_addr().await.is_none());
    drop(identity);
    Ok(())
}

#[tokio::test]
async fn iroh_password_and_api_lifecycle() -> anyhow::Result<()> {
    let state = test_state();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let url = format!("http://{address}");
    let app = app_router(state.clone());
    let http_server = tokio::spawn(async move {
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .await
    });
    let http = reqwest::Client::new();
    let mut config = state.inner.config.read().await.clone();
    config.iroh.enabled = true;
    assert_eq!(
        http.put(format!("{url}/api/config"))
            .json(&config)
            .send()
            .await?
            .status(),
        reqwest::StatusCode::BAD_REQUEST
    );
    // Deliberately synthetic credentials, isolated from production state.
    let password = "iroh test worker password";
    let created = http
        .put(format!("{url}/api/auth/password"))
        .header("Origin", &url)
        .json(&serde_json::json!({"password": password,"password_confirmation":password}))
        .send()
        .await?;
    assert!(created.status().is_success());
    let enabled = http
        .put(format!("{url}/api/config"))
        .bearer_auth(password)
        .json(&config)
        .send()
        .await?;
    assert!(enabled.status().is_success(), "{}", enabled.text().await?);
    let addr = state
        .iroh_addr()
        .await
        .ok_or_else(|| anyhow::anyhow!("endpoint missing"))?;
    let identity = addr.id;
    let client_root = tempfile::tempdir()?;
    let client =
        videnoa_transport::Client::open(client_root.path(), &videnoa_transport::Network::default())
            .await?;
    assert!(client
        .tunnel(addr.clone(), "incorrect test password")
        .await
        .is_err());
    let mut stream = client.tunnel(addr.clone(), password).await?;
    stream.write_all(format!("GET /api/config HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {password}\r\nConnection: close\r\n\r\n").as_bytes()).await?;
    let mut response = Vec::new();
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        stream.read_to_end(&mut response),
    )
    .await??;
    assert!(response.starts_with(b"HTTP/1.1 200"));
    let mut disabled_stream = client.tunnel(addr, password).await?;
    config.iroh.enabled = false;
    assert!(http
        .put(format!("{url}/api/config"))
        .bearer_auth(password)
        .json(&config)
        .send()
        .await?
        .status()
        .is_success());
    assert!(state.iroh_addr().await.is_none());
    assert!(
        tokio::time::timeout(std::time::Duration::from_secs(5), disabled_stream.read_u8())
            .await?
            .is_err()
    );
    // Disabled status must not reacquire the released identity lock.
    {
        let stored = videnoa_transport::Identity::open(&state.inner.data_dir)?;
        assert_eq!(stored.id(), identity);
        let status: serde_json::Value = http
            .get(format!("{url}/api/iroh"))
            .bearer_auth(password)
            .send()
            .await?
            .json()
            .await?;
        assert_eq!(status["running"], false);
        assert!(status["endpoint_id"].is_null());
        assert!(status["error"].is_null());
    }
    config.iroh.enabled = true;
    assert!(http
        .put(format!("{url}/api/config"))
        .bearer_auth(password)
        .json(&config)
        .send()
        .await?
        .status()
        .is_success());
    let addr = state.iroh_addr().await.expect("iroh restarted");
    assert_eq!(addr.id, identity);
    // A retained raw tunnel remains usable after rotation; new streams need the new password.
    // Test-only in-memory job exercises WebSocket pushes without running inference.
    state.inner.jobs.insert(
        "iroh-socket-test".into(),
        Job {
            id: "iroh-socket-test".into(),
            status: JobStatus::Running,
            workflow: crate::graph::PipelineGraph::new(),
            created_at: Utc::now(),
            started_at: None,
            completed_at: None,
            progress: None,
            error: None,
            cancel_token: tokio_util::sync::CancellationToken::new(),
            params: None,
            workflow_name: "iroh-socket-test".into(),
            workflow_source: "test".into(),
            rerun_of_job_id: None,
            cancel_request: None,
        },
    );
    let (sender, _) = tokio::sync::broadcast::channel(8);
    state
        .inner
        .progress_senders
        .insert("iroh-socket-test".into(), sender.clone());
    let mut websocket = client.tunnel(addr.clone(), password).await?;
    websocket.write_all(b"GET /api/jobs/iroh-socket-test/ws HTTP/1.1\r\nHost: localhost\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n").await?;
    let mut upgrade = Vec::new();
    while !upgrade.ends_with(b"\r\n\r\n") {
        upgrade.push(websocket.read_u8().await?);
    }
    assert!(upgrade.starts_with(b"HTTP/1.1 101"));
    let mut retained = client.tunnel(addr.clone(), password).await?;
    let next = "iroh rotated test password";
    assert!(http
        .put(format!("{url}/api/auth/password"))
        .bearer_auth(password)
        .json(&serde_json::json!({"password":next,"password_confirmation":next}))
        .send()
        .await?
        .status()
        .is_success());
    retained
        .write_all(b"GET /api/health HTTP/1.1\r\nHost: localhost\r\n\r\n")
        .await?;
    let mut head = [0; 12];
    retained.read_exact(&mut head).await?;
    assert_eq!(&head, b"HTTP/1.1 200");
    assert!(client.tunnel(addr.clone(), password).await.is_err());
    sender.send(JobWsEvent::Progress {
        current_frame: 1,
        total_frames: Some(2),
        fps: 1.0,
        eta_seconds: None,
    })?;
    let pushed = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        anyhow::ensure!(websocket.read_u8().await? == 0x81, "expected text frame");
        let length = websocket.read_u8().await?;
        anyhow::ensure!(length < 126, "expected small test frame");
        let mut body = vec![0; usize::from(length)];
        websocket.read_exact(&mut body).await?;
        anyhow::Ok(serde_json::from_slice::<serde_json::Value>(&body)?)
    })
    .await??;
    assert_eq!(pushed["current_frame"], 1);
    let mut active = client.tunnel(addr, next).await?;
    assert!(http
        .delete(format!("{url}/api/auth/password"))
        .bearer_auth(next)
        .send()
        .await?
        .status()
        .is_success());
    assert!(
        tokio::time::timeout(std::time::Duration::from_secs(5), active.read_u8())
            .await?
            .is_err()
    );
    assert!(
        tokio::time::timeout(std::time::Duration::from_secs(5), websocket.read_u8())
            .await?
            .is_err()
    );
    assert!(state.iroh_addr().await.is_none());
    assert!(
        !crate::config::AppConfig::load_from_path(&state.inner.config_path)?
            .iroh
            .enabled
    );
    let status: serde_json::Value = http
        .get(format!("{url}/api/iroh"))
        .send()
        .await?
        .json()
        .await?;
    assert!(status["endpoint_id"].is_null());
    assert_eq!(status["running"], false);
    client.shutdown().await;
    state.shutdown_iroh().await;
    http_server.abort();
    Ok(())
}

#[tokio::test]
async fn iroh_relay_settings_are_validated_and_restart_the_endpoint() -> anyhow::Result<()> {
    let state = test_state();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://{}", listener.local_addr()?);
    let app = app_router(state.clone());
    let http_server = tokio::spawn(async move {
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .await
    });
    let http = reqwest::Client::new();
    // Deliberately synthetic credential, isolated from production state.
    let password = "iroh relay test worker password";
    let created = http
        .put(format!("{url}/api/auth/password"))
        .header("Origin", &url)
        .json(&serde_json::json!({"password": password, "password_confirmation": password}))
        .send()
        .await?;
    assert!(created.status().is_success());
    let put = |config: crate::config::AppConfig| {
        let request = http
            .put(format!("{url}/api/config"))
            .bearer_auth(password)
            .json(&config);
        async move { anyhow::Ok(request.send().await?.status()) }
    };
    let mut config = state.inner.config.read().await.clone();
    config.iroh.enabled = true;

    // An invalid relay URL is rejected before anything is saved.
    config.iroh.relay_urls = vec!["ftp://relay.example.test".into()];
    assert_eq!(put(config.clone()).await?, reqwest::StatusCode::BAD_REQUEST);
    assert!(!state.inner.config.read().await.iroh.enabled);
    assert!(state.iroh_addr().await.is_none());

    // Unreachable test relays: the endpoint still binds and keeps its identity.
    config.iroh.relay_urls = vec!["http://127.0.0.1:9".into()];
    assert!(put(config.clone()).await?.is_success());
    let first = state.iroh_relays().await.expect("endpoint running");
    assert_eq!(first, ["http://127.0.0.1:9/"]);
    let identity = state.iroh_addr().await.expect("endpoint running").id;

    // Changing the relays restarts the endpoint with the same identity.
    config.iroh.relay_urls = vec!["http://127.0.0.1:10".into()];
    assert!(put(config.clone()).await?.is_success());
    assert_eq!(
        state.iroh_relays().await.expect("endpoint running"),
        ["http://127.0.0.1:10/"]
    );
    assert_eq!(
        state.iroh_addr().await.expect("endpoint running").id,
        identity
    );

    // Public relays join the self-hosted one, again without a new identity.
    config.iroh.use_public_relays = true;
    assert!(put(config.clone()).await?.is_success());
    let mixed = state.iroh_relays().await.expect("endpoint running");
    assert_eq!(mixed[0], "http://127.0.0.1:10/");
    assert!(
        mixed[1..]
            .iter()
            .all(|relay| relay.contains(".relay.n0.iroh.link")),
        "{mixed:?}"
    );
    assert!(mixed.len() > 1, "{mixed:?}");
    assert_eq!(
        state.iroh_addr().await.expect("endpoint running").id,
        identity
    );

    // Clearing them returns to the public network.
    config.iroh.relay_urls.clear();
    assert!(put(config).await?.is_success());
    assert_eq!(state.iroh_relays().await, Some(Vec::new()));
    state.shutdown_iroh().await;
    http_server.abort();
    Ok(())
}

/// Changing settings or removing the password tears iroh down, and with it
/// the tunnel the request came through, so both are refused over iroh.
#[tokio::test]
async fn iroh_refuses_settings_and_password_removal_through_the_tunnel() -> anyhow::Result<()> {
    let state = test_state();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://{}", listener.local_addr()?);
    let app = app_router(state.clone());
    let http_server = tokio::spawn(async move {
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .await
    });
    let http = reqwest::Client::new();
    // Deliberately synthetic credential, isolated from production state.
    let password = "iroh teardown test worker password";
    let created = http
        .put(format!("{url}/api/auth/password"))
        .header("Origin", &url)
        .json(&serde_json::json!({"password": password, "password_confirmation": password}))
        .send()
        .await?;
    assert!(created.status().is_success());
    let mut config = state.inner.config.read().await.clone();
    config.iroh.enabled = true;
    config.iroh.relay_urls = vec!["http://127.0.0.1:9".into()];
    let enabled = http
        .put(format!("{url}/api/config"))
        .bearer_auth(password)
        .json(&config)
        .send()
        .await?;
    assert!(enabled.status().is_success(), "{}", enabled.text().await?);
    let addr = state.iroh_addr().await.expect("endpoint running");
    let client_root = tempfile::tempdir()?;
    let client =
        videnoa_transport::Client::open(client_root.path(), &videnoa_transport::Network::default())
            .await?;

    config.iroh.relay_urls = vec!["http://127.0.0.1:10".into()];
    let body = serde_json::to_string(&config)?;
    for request in [
        format!(
            "PUT /api/config HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {password}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        ),
        format!(
            "DELETE /api/auth/password HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {password}\r\nConnection: close\r\n\r\n"
        ),
    ] {
        let mut stream = client.tunnel(addr.clone(), password).await?;
        stream.write_all(request.as_bytes()).await?;
        let mut response = Vec::new();
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            stream.read_to_end(&mut response),
        )
        .await??;
        assert!(
            response.starts_with(b"HTTP/1.1 403"),
            "{}",
            String::from_utf8_lossy(&response)
        );
    }

    assert_eq!(
        state.iroh_relays().await.expect("endpoint running"),
        ["http://127.0.0.1:9/"]
    );
    assert!(state.iroh_password_enabled().unwrap());

    // A local process that connects to the private API listener directly,
    // without the tunnel, is refused before any route; disabling iroh from
    // there would wait for its own listener to stop.
    let private = state.iroh_api_addr().await.expect("private listener");
    for request in [
        format!(
            "DELETE /api/auth/password HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {password}\r\nConnection: close\r\n\r\n"
        ),
        "GET /api/health HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n".to_owned(),
    ] {
        let mut stream = tokio::net::TcpStream::connect(private).await?;
        stream.write_all(request.as_bytes()).await?;
        let mut response = Vec::new();
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            stream.read_to_end(&mut response),
        )
        .await??;
        assert!(
            response.starts_with(b"HTTP/1.1 403"),
            "{}",
            String::from_utf8_lossy(&response)
        );
    }
    assert!(state.iroh_password_enabled().unwrap());
    assert!(state.iroh_addr().await.is_some());
    client.shutdown().await;
    state.shutdown_iroh().await;
    http_server.abort();
    Ok(())
}
