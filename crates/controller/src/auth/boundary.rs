use std::net::{IpAddr, SocketAddr};

use axum::extract::connect_info::ConnectInfo;
use axum::extract::Request;
use axum::http::{header, HeaderMap};
use chrono::{DateTime, Utc};

use crate::persistence::SessionRecord;

use super::{AuthError, AuthService};

pub(crate) enum RequestAuth {
    Bearer,
    Session(SessionRecord),
}

#[derive(Debug)]
pub(crate) struct MissingPeerMetadata;

pub(crate) fn peer_ip(request: &Request) -> Result<IpAddr, MissingPeerMetadata> {
    request
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|connect_info| connect_info.0.ip())
        .ok_or(MissingPeerMetadata)
}

pub(crate) async fn authenticate(
    auth: &AuthService,
    address: IpAddr,
    headers: &HeaderMap,
    now: DateTime<Utc>,
) -> Result<RequestAuth, AuthError> {
    if let Some(password) = bearer_password(headers) {
        auth.authenticate_bearer(address, password, now).await?;
        return Ok(RequestAuth::Bearer);
    }
    let token = cookie(headers, super::SESSION_COOKIE).ok_or(AuthError::Unauthorized)?;
    auth.authenticate_session_at(token, now)
        .await
        .map(RequestAuth::Session)
}

/// Rechecks a long-lived stream's credentials without renewing its session
/// or touching the peer's login failure budget.
pub(crate) async fn authenticate_passive(
    auth: &AuthService,
    headers: &HeaderMap,
    now: DateTime<Utc>,
) -> Result<RequestAuth, AuthError> {
    if let Some(password) = bearer_password(headers) {
        auth.recheck_bearer(password).await?;
        return Ok(RequestAuth::Bearer);
    }
    let token = cookie(headers, super::SESSION_COOKIE).ok_or(AuthError::Unauthorized)?;
    auth.validate_session_at(token, now)
        .await
        .map(RequestAuth::Session)
}

/// The password of an `Authorization: Bearer` header. The header is read as
/// UTF-8, not visible ASCII, because an administrator password may be any
/// UTF-8 text.
fn bearer_password(headers: &HeaderMap) -> Option<&str> {
    let value = headers.get(header::AUTHORIZATION)?;
    std::str::from_utf8(value.as_bytes())
        .ok()?
        .strip_prefix("Bearer ")
}

pub(crate) async fn authorize_mutation(
    auth: &AuthService,
    address: IpAddr,
    headers: &HeaderMap,
    now: DateTime<Utc>,
) -> Result<RequestAuth, AuthError> {
    let authenticated = authenticate(auth, address, headers, now).await?;
    match &authenticated {
        RequestAuth::Bearer => Ok(authenticated),
        RequestAuth::Session(session) => {
            let csrf_matches = headers
                .get(super::CSRF_HEADER)
                .and_then(|value| value.to_str().ok())
                .is_some_and(|csrf| AuthService::csrf_matches(session, csrf));
            if same_origin(auth, headers) && csrf_matches {
                Ok(authenticated)
            } else {
                Err(AuthError::Forbidden)
            }
        }
    }
}

fn cookie<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    // Parse header bytes directly so a non-ASCII foreign cookie on the same
    // host cannot make HeaderValue::to_str() reject the whole Cookie header.
    let prefix = name.as_bytes();
    headers.get_all(header::COOKIE).iter().find_map(|header| {
        header.as_bytes().split(|&b| b == b';').find_map(|part| {
            let value = part.trim_ascii().strip_prefix(prefix)?.strip_prefix(b"=")?;
            std::str::from_utf8(value).ok()
        })
    })
}

pub(crate) fn same_origin(auth: &AuthService, headers: &HeaderMap) -> bool {
    if headers.get_all(header::HOST).iter().count() != 1
        || headers.get_all(header::ORIGIN).iter().count() != 1
    {
        return false;
    }
    let Some(host) = headers
        .get(header::HOST)
        .and_then(|value| value.to_str().ok())
    else {
        return false;
    };
    let Some(origin) = headers
        .get(header::ORIGIN)
        .and_then(|value| value.to_str().ok())
    else {
        return false;
    };
    valid_origin(host, origin, auth.secure_cookie())
}

fn valid_origin(host: &str, origin: &str, require_https: bool) -> bool {
    // A browser Origin is one serialized origin, never credentials, a URL path,
    // multiple origins, or proxy forwarding metadata.
    let Ok(parsed) = url::Url::parse(origin) else {
        return false;
    };
    if !matches!(parsed.scheme(), "http" | "https")
        || (require_https && parsed.scheme() != "https")
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
        || parsed.path() != "/"
        || origin.contains(['\\', ' ', '\t', '\r', '\n'])
    {
        return false;
    }
    let Some(authority) = origin
        .strip_prefix(parsed.scheme())
        .and_then(|s| s.strip_prefix("://"))
    else {
        return false;
    };
    if authority.is_empty() || authority.contains(['/', '@']) || authority.ends_with(':') {
        return false;
    }
    let Ok(host_authority) = host.parse::<axum::http::uri::Authority>() else {
        return false;
    };
    if host_authority.as_str().contains('@') {
        return false;
    }
    let Ok(expected) = url::Url::parse(&format!("{}://{}", parsed.scheme(), host_authority)) else {
        return false;
    };
    parsed.host().is_some()
        && parsed.host() == expected.host()
        && parsed.port_or_known_default() == expected.port_or_known_default()
}

#[cfg(test)]
mod tests {
    use super::valid_origin;

    #[test]
    fn same_origin_transport_matrix() {
        for (secure, origin, accepted) in [
            (false, "http://controller.example.com", true),
            (false, "https://controller.example.com", true),
            (false, "https://different.example.com", false),
            (true, "https://controller.example.com", true),
            (true, "http://controller.example.com", false),
        ] {
            assert_eq!(
                valid_origin("controller.example.com", origin, secure),
                accepted
            );
        }
    }

    #[test]
    fn authorities_ports_and_malformed_origins() {
        for (host, origin) in [
            ("example.com:443", "https://EXAMPLE.com"),
            ("example.com", "http://example.com:80"),
            ("127.0.0.1:3001", "https://127.0.0.1:3001"),
            ("[::1]:3001", "https://[::1]:3001"),
        ] {
            assert!(valid_origin(host, origin, false), "{host} {origin}");
        }
        for origin in [
            "null",
            "https://example.com:444",
            "https://example.com/",
            "https://example.com/path",
            "https://user@example.com",
            "https://@example.com",
            "https://example.com:",
            "https://example.com?x",
            "https://example.com#x",
            "https://example.com https://other.com",
            "https:example.com",
            "https://example.com\\evil",
            "file://example.com",
        ] {
            assert!(!valid_origin("example.com", origin, false), "{origin}");
        }
        assert!(!valid_origin(
            "user@example.com",
            "https://example.com",
            false
        ));
        assert!(!valid_origin("", "https://example.com", false));
    }

    mod bearer {
        use std::net::{IpAddr, Ipv4Addr};

        use axum::http::{header, HeaderMap, HeaderValue};
        use chrono::Utc;
        use tempfile::TempDir;

        use super::super::{authenticate, authenticate_passive};
        use crate::auth::{AuthError, AuthService};
        use crate::config::ControllerConfig;
        use crate::domain::SecretString;
        use crate::persistence::{Database, DatabaseOptions, Store};

        type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

        const PEER: IpAddr = IpAddr::V4(Ipv4Addr::LOCALHOST);

        async fn auth_with(password: &str) -> TestResult<(TempDir, AuthService)> {
            let directory = TempDir::new()?;
            let database = Database::open(DatabaseOptions::new(
                directory.path().join("controller.sqlite3"),
            ))
            .await?;
            let auth = AuthService::new(ControllerConfig::default().auth, Store::new(database))?;
            auth.setup(SecretString::new(password), Utc::now()).await?;
            Ok((directory, auth))
        }

        fn bearer(password: &str) -> TestResult<HeaderMap> {
            let mut headers = HeaderMap::new();
            headers.insert(
                header::AUTHORIZATION,
                HeaderValue::from_bytes(format!("Bearer {password}").as_bytes())?,
            );
            Ok(headers)
        }

        #[tokio::test]
        async fn non_ascii_bearer_password_authenticates() -> TestResult {
            // Given: an administrator password with non-ASCII characters.
            let password = "pässwort-ünïcode-12345";
            let (_directory, auth) = auth_with(password).await?;
            let headers = bearer(password)?;

            // When / Then: both Bearer checks accept the UTF-8 header bytes.
            authenticate(&auth, PEER, &headers, Utc::now()).await?;
            authenticate_passive(&auth, &headers, Utc::now()).await?;
            Ok(())
        }

        #[tokio::test]
        async fn passive_bearer_recheck_leaves_the_failure_budget_alone() -> TestResult {
            // Given: a peer one failure short of its budget.
            let password = "test-only-admin-password";
            let (_directory, auth) = auth_with(password).await?;
            let wrong = bearer("not-the-admin-password")?;
            for _ in 0..4 {
                let result = authenticate(&auth, PEER, &wrong, Utc::now()).await;
                assert!(matches!(result, Err(AuthError::Unauthorized)));
            }

            // When: a stream from that peer passes its periodic Bearer recheck.
            authenticate_passive(&auth, &bearer(password)?, Utc::now()).await?;

            // Then: the earlier failures still count, so one more exhausts the budget.
            let result = authenticate(&auth, PEER, &wrong, Utc::now()).await;
            assert!(matches!(result, Err(AuthError::Unauthorized)));
            let result = authenticate(&auth, PEER, &bearer(password)?, Utc::now()).await;
            assert!(matches!(result, Err(AuthError::RateLimited)));
            Ok(())
        }

        #[tokio::test]
        async fn failed_passive_bearer_recheck_is_not_a_login_failure() -> TestResult {
            // Given: a peer whose stream rechecks a wrong password repeatedly.
            let password = "test-only-admin-password";
            let (_directory, auth) = auth_with(password).await?;
            let wrong = bearer("not-the-admin-password")?;
            for _ in 0..6 {
                let result = authenticate_passive(&auth, &wrong, Utc::now()).await;
                assert!(matches!(result, Err(AuthError::Unauthorized)));
            }

            // When / Then: the peer's next request is not rate limited.
            authenticate(&auth, PEER, &bearer(password)?, Utc::now()).await?;
            Ok(())
        }
    }

    mod cookie {
        use std::net::{IpAddr, Ipv4Addr};

        use axum::http::{header, HeaderMap, HeaderValue};
        use chrono::Utc;
        use tempfile::TempDir;

        use super::super::{authenticate, authenticate_passive, cookie, RequestAuth};
        use crate::auth::{AuthError, AuthService, SESSION_COOKIE};
        use crate::config::ControllerConfig;
        use crate::domain::SecretString;
        use crate::persistence::{Database, DatabaseOptions, Store};

        type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

        const PEER: IpAddr = IpAddr::V4(Ipv4Addr::LOCALHOST);

        #[test]
        fn cookie_lookup_handles_non_ascii_siblings_multiple_headers_and_prefix_collisions(
        ) -> TestResult {
            let mut utf8_foreign = HeaderMap::new();
            utf8_foreign.insert(
                header::COOKIE,
                HeaderValue::from_bytes(b"theme=\xe6\x9a\x97\xe8\x89\xb2; videnoa_session=tok1")?,
            );
            assert_eq!(cookie(&utf8_foreign, SESSION_COOKIE), Some("tok1"));

            let mut raw_foreign = HeaderMap::new();
            raw_foreign.insert(
                header::COOKIE,
                HeaderValue::from_bytes(b"foreign=\x80\xff; videnoa_session=tok2; \xfe=val\x81")?,
            );
            assert_eq!(cookie(&raw_foreign, SESSION_COOKIE), Some("tok2"));

            let mut multi_header = HeaderMap::new();
            multi_header.append(
                header::COOKIE,
                HeaderValue::from_static("videnoa_session_extra=wrong"),
            );
            multi_header.append(
                header::COOKIE,
                HeaderValue::from_static("videnoa_session=tok3"),
            );
            assert_eq!(cookie(&multi_header, SESSION_COOKIE), Some("tok3"));

            let mut non_utf8_session = HeaderMap::new();
            non_utf8_session.insert(
                header::COOKIE,
                HeaderValue::from_bytes(b"videnoa_session=\xff\xfe")?,
            );
            assert_eq!(cookie(&non_utf8_session, SESSION_COOKIE), None);
            Ok(())
        }

        #[tokio::test]
        async fn non_ascii_foreign_cookies_do_not_break_session_auth() -> TestResult {
            let directory = TempDir::new()?;
            let database = Database::open(DatabaseOptions::new(
                directory.path().join("controller.sqlite3"),
            ))
            .await?;
            let auth = AuthService::new(ControllerConfig::default().auth, Store::new(database))?;
            let issued = auth
                .setup(SecretString::new("test-only-admin-password"), Utc::now())
                .await?;
            let session_pair = format!("{SESSION_COOKIE}={}", issued.token);

            let mut utf8_bytes = b"theme=\xe6\x9a\x97\xe8\x89\xb2; ".to_vec();
            utf8_bytes.extend_from_slice(session_pair.as_bytes());
            let mut utf8_headers = HeaderMap::new();
            utf8_headers.insert(header::COOKIE, HeaderValue::from_bytes(&utf8_bytes)?);
            assert!(matches!(
                authenticate(&auth, PEER, &utf8_headers, Utc::now()).await?,
                RequestAuth::Session(_)
            ));

            let mut raw_bytes = b"foreign=\x80\xff; ".to_vec();
            raw_bytes.extend_from_slice(session_pair.as_bytes());
            raw_bytes.extend_from_slice(b"; \xfe=val\x81");
            let mut raw_headers = HeaderMap::new();
            raw_headers.insert(header::COOKIE, HeaderValue::from_bytes(&raw_bytes)?);
            assert!(matches!(
                authenticate(&auth, PEER, &raw_headers, Utc::now()).await?,
                RequestAuth::Session(_)
            ));
            assert!(matches!(
                authenticate_passive(&auth, &raw_headers, Utc::now()).await?,
                RequestAuth::Session(_)
            ));

            let mut bad_session = HeaderMap::new();
            bad_session.insert(
                header::COOKIE,
                HeaderValue::from_bytes(b"videnoa_session=\xff\xfe")?,
            );
            assert!(matches!(
                authenticate(&auth, PEER, &bad_session, Utc::now()).await,
                Err(AuthError::Unauthorized)
            ));
            Ok(())
        }
    }
}
