use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use reqwest::header::{HeaderMap, HeaderName, HeaderValue, CONTENT_TYPE};
use reqwest::{Method, StatusCode};
use url::Url;

use crate::node::{
    block_on_http, check_cancelled_rx, select_or_cancel, sleep_or_cancel, ExecutionContext, Node,
    PortDefinition,
};
use crate::types::{PortData, PortType};

pub struct HttpRequestNode;

const DEFAULT_TIMEOUT_MS: i64 = 30_000;
const MIN_TIMEOUT_MS: i64 = 100;
const MAX_TIMEOUT_MS: i64 = 300_000;

const DEFAULT_MAX_RETRIES: i64 = 2;
const MIN_MAX_RETRIES: i64 = 0;
const MAX_MAX_RETRIES: i64 = 5;

const DEFAULT_RETRY_BACKOFF_MS: i64 = 250;
const MIN_RETRY_BACKOFF_MS: i64 = 0;
const MAX_RETRY_BACKOFF_MS: i64 = 10_000;

const DEFAULT_MAX_RESPONSE_BYTES: i64 = 1_048_576;
const MIN_MAX_RESPONSE_BYTES: i64 = 1;
const MAX_MAX_RESPONSE_BYTES: i64 = 16_777_216;
/// Most headers `headers_json` may set. `HeaderMap` panics past 24,576.
const MAX_HEADERS: usize = 256;

const CONNECT_TIMEOUT_CAP_MS: i64 = 15_000;

impl HttpRequestNode {
    pub fn new() -> Self {
        Self
    }
}

impl Default for HttpRequestNode {
    fn default() -> Self {
        Self::new()
    }
}

impl Node for HttpRequestNode {
    fn node_type(&self) -> &str {
        "HttpRequest"
    }

    fn input_ports(&self) -> Vec<PortDefinition> {
        vec![
            PortDefinition {
                name: "method".to_string(),
                port_type: PortType::Str,
                required: false,
                default_value: Some(serde_json::json!("GET")),
            },
            PortDefinition {
                name: "url".to_string(),
                port_type: PortType::Str,
                required: true,
                default_value: None,
            },
            PortDefinition {
                name: "headers_json".to_string(),
                port_type: PortType::Str,
                required: false,
                default_value: Some(serde_json::json!("{}")),
            },
            PortDefinition {
                name: "body".to_string(),
                port_type: PortType::Str,
                required: false,
                default_value: Some(serde_json::json!("")),
            },
            PortDefinition {
                name: "timeout_ms".to_string(),
                port_type: PortType::Int,
                required: false,
                default_value: Some(serde_json::json!(DEFAULT_TIMEOUT_MS)),
            },
            PortDefinition {
                name: "max_retries".to_string(),
                port_type: PortType::Int,
                required: false,
                default_value: Some(serde_json::json!(DEFAULT_MAX_RETRIES)),
            },
            PortDefinition {
                name: "retry_backoff_ms".to_string(),
                port_type: PortType::Int,
                required: false,
                default_value: Some(serde_json::json!(DEFAULT_RETRY_BACKOFF_MS)),
            },
            PortDefinition {
                name: "max_response_bytes".to_string(),
                port_type: PortType::Int,
                required: false,
                default_value: Some(serde_json::json!(DEFAULT_MAX_RESPONSE_BYTES)),
            },
        ]
    }

    fn output_ports(&self) -> Vec<PortDefinition> {
        vec![
            PortDefinition {
                name: "status_code".to_string(),
                port_type: PortType::Int,
                required: true,
                default_value: None,
            },
            PortDefinition {
                name: "ok".to_string(),
                port_type: PortType::Bool,
                required: true,
                default_value: None,
            },
            PortDefinition {
                name: "response_body".to_string(),
                port_type: PortType::Str,
                required: true,
                default_value: None,
            },
            PortDefinition {
                name: "response_url".to_string(),
                port_type: PortType::Str,
                required: true,
                default_value: None,
            },
            PortDefinition {
                name: "content_type".to_string(),
                port_type: PortType::Str,
                required: true,
                default_value: None,
            },
        ]
    }

    fn execute(
        &mut self,
        inputs: &HashMap<String, PortData>,
        ctx: &ExecutionContext,
    ) -> Result<HashMap<String, PortData>> {
        let method = parse_method(inputs)?;
        let raw_url = parse_required_str(inputs, "url")?;
        let url = parse_http_url(raw_url)?;
        let redacted_url = redacted_url_for_display(&url);

        let headers_json = parse_optional_str(inputs, "headers_json", "{}");
        let headers_json_context = sanitize_headers_json_for_context(headers_json.as_str());
        let headers = parse_headers_json(headers_json.as_str()).with_context(|| {
            format!(
                "HttpRequest invalid headers_json for {}: {}",
                redacted_url, headers_json_context
            )
        })?;

        let body = parse_optional_str(inputs, "body", "");
        let timeout_ms = parse_clamped_i64(
            inputs,
            "timeout_ms",
            DEFAULT_TIMEOUT_MS,
            MIN_TIMEOUT_MS,
            MAX_TIMEOUT_MS,
        );
        let max_retries = parse_clamped_i64(
            inputs,
            "max_retries",
            DEFAULT_MAX_RETRIES,
            MIN_MAX_RETRIES,
            MAX_MAX_RETRIES,
        );
        let retry_backoff_ms = parse_clamped_i64(
            inputs,
            "retry_backoff_ms",
            DEFAULT_RETRY_BACKOFF_MS,
            MIN_RETRY_BACKOFF_MS,
            MAX_RETRY_BACKOFF_MS,
        );
        let max_response_bytes = parse_clamped_i64(
            inputs,
            "max_response_bytes",
            DEFAULT_MAX_RESPONSE_BYTES,
            MIN_MAX_RESPONSE_BYTES,
            MAX_MAX_RESPONSE_BYTES,
        ) as usize;

        let request_timeout = Duration::from_millis(timeout_ms as u64);
        let connect_timeout = Duration::from_millis(timeout_ms.min(CONNECT_TIMEOUT_CAP_MS) as u64);

        let redirect_tracker = Arc::new(RedirectTracker::new());
        let policy_tracker = Arc::clone(&redirect_tracker);
        // reqwest strips only its standard credential headers on a cross-host
        // hop, so custom headers such as an API key would reach any host the
        // server redirects to. With custom headers, such a redirect is
        // returned to the workflow instead of followed.
        // A redirect that resends the body, which may hold secrets too, also
        // stays on its origin. reqwest drops the body only on a 303, and on a
        // 301 or 302 of a POST; a 307 or 308, and a 301 or 302 of any other
        // method, send it again.
        let custom_headers = !headers.is_empty();
        let has_body = !body.is_empty();
        let drops_body_on_301_302 = method == Method::POST;
        let redirect_policy = reqwest::redirect::Policy::custom(move |attempt| {
            policy_tracker.mark_redirected();
            let leaves_origin = attempt.previous().first().is_some_and(|origin| {
                !crate::jellyfin::is_same_origin_or_https_upgrade(origin, attempt.url())
            });
            let resends_body = has_body
                && match attempt.status() {
                    StatusCode::SEE_OTHER => false,
                    StatusCode::MOVED_PERMANENTLY | StatusCode::FOUND => !drops_body_on_301_302,
                    _ => true,
                };
            if leaves_origin && (custom_headers || resends_body) {
                return attempt.stop();
            }
            reqwest::redirect::Policy::default().redirect(attempt)
        });

        let max_attempts = (max_retries as usize).saturating_add(1);
        // The body is user data that may hold secrets, so errors only say how
        // long it was.
        let request_context = sanitized_context(format!(
            "method={} url={} headers_json={} body=<{} bytes>",
            method.as_str(),
            redacted_url,
            headers_json_context,
            body.len()
        ));

        ctx.check_cancelled()?;
        let mut cancel_rx = ctx.cancellation.clone();
        block_on_http(async move {
            // A Referer would hand the previous URL, often signed, to the
            // host a redirect leads to.
            let client = reqwest::Client::builder()
                .connect_timeout(connect_timeout)
                .timeout(request_timeout)
                .redirect(redirect_policy)
                .referer(false)
                .build()
                .context("failed to build HTTP client for HttpRequest")?;

            for attempt in 1..=max_attempts {
                check_cancelled_rx(&cancel_rx)?;
                match execute_once(
                    &client,
                    &redirect_tracker,
                    method.clone(),
                    &url,
                    headers.clone(),
                    body.clone(),
                    max_response_bytes,
                    &request_context,
                    &mut cancel_rx,
                )
                .await
                {
                    Ok(outputs) => return Ok(outputs),
                    Err(attempt_error) => {
                        if attempt_error.retryable && attempt < max_attempts {
                            let delay_ms = (retry_backoff_ms as u64).saturating_mul(attempt as u64);
                            sleep_or_cancel(&mut cancel_rx, Duration::from_millis(delay_ms))
                                .await?;
                            continue;
                        }

                        if attempt_error.retryable {
                            return Err(anyhow!(
                                "HttpRequest failed after {} attempts ({}): {}",
                                max_attempts,
                                request_context,
                                attempt_error.error
                            ));
                        }

                        return Err(attempt_error.error);
                    }
                }
            }

            Err(anyhow!(
                "HttpRequest failed after {} attempts ({})",
                max_attempts,
                request_context
            ))
        })
    }
}

#[allow(clippy::too_many_arguments)]
async fn execute_once(
    client: &reqwest::Client,
    redirect_tracker: &RedirectTracker,
    method: Method,
    url: &Url,
    headers: HeaderMap,
    body: String,
    max_response_bytes: usize,
    request_context: &str,
    cancel_rx: &mut Option<tokio::sync::watch::Receiver<bool>>,
) -> std::result::Result<HashMap<String, PortData>, RequestAttemptError> {
    check_cancelled_rx(cancel_rx).map_err(RequestAttemptError::fatal)?;
    let resend_safe = is_idempotent(&method);
    let attempt_redirected = redirect_tracker.begin_attempt();
    let mut request = client.request(method, url.as_str());
    if !headers.is_empty() {
        request = request.headers(headers);
    }

    if !body.is_empty() {
        request = request.body(body);
    }

    let mut response = select_or_cancel(cancel_rx, request.send())
        .await
        .map_err(RequestAttemptError::fatal)?
        .map_err(|err| {
            let redirected = attempt_redirected.load(Ordering::SeqCst);
            let retryable = is_retryable_reqwest_error(&err, resend_safe, redirected);
            let wrapped = anyhow!(
                "HttpRequest transport error for {}: {}",
                request_context,
                sanitized_context(err.without_url().to_string())
            );
            if retryable {
                RequestAttemptError::retryable(wrapped)
            } else {
                RequestAttemptError::fatal(wrapped)
            }
        })?;

    let status = response.status();
    let content_type = response
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_string();
    let response_url = response.url().to_string();

    let response_body = read_response_body_limited(&mut response, max_response_bytes, cancel_rx)
        .await
        .map_err(|err| {
            if crate::node::is_cancellation(&err) {
                return RequestAttemptError::fatal(err);
            }
            let wrapped = anyhow!(
                "HttpRequest failed reading body for {}: {}",
                request_context,
                sanitized_context(err.to_string())
            );
            RequestAttemptError::fatal(wrapped)
        })?;

    let outputs = HashMap::from([
        (
            "status_code".to_string(),
            PortData::Int(status.as_u16() as i64),
        ),
        ("ok".to_string(), PortData::Bool(status.is_success())),
        ("response_body".to_string(), PortData::Str(response_body)),
        ("response_url".to_string(), PortData::Str(response_url)),
        ("content_type".to_string(), PortData::Str(content_type)),
    ]);

    Ok(outputs)
}

fn parse_method(inputs: &HashMap<String, PortData>) -> Result<Method> {
    let method_raw = parse_optional_str(inputs, "method", "GET");
    Method::from_bytes(method_raw.trim().to_ascii_uppercase().as_bytes())
        .with_context(|| sanitized_context(format!("HttpRequest invalid method: {}", method_raw)))
}

fn parse_required_str<'a>(inputs: &'a HashMap<String, PortData>, key: &str) -> Result<&'a str> {
    match inputs.get(key) {
        Some(PortData::Str(value)) => Ok(value.as_str()),
        Some(_) => bail!("HttpRequest input '{key}' must be Str"),
        None => bail!("HttpRequest input '{key}' is required"),
    }
}

fn parse_optional_str(inputs: &HashMap<String, PortData>, key: &str, default: &str) -> String {
    match inputs.get(key) {
        Some(PortData::Str(value)) => value.clone(),
        _ => default.to_string(),
    }
}

fn parse_clamped_i64(
    inputs: &HashMap<String, PortData>,
    key: &str,
    default: i64,
    min: i64,
    max: i64,
) -> i64 {
    match inputs.get(key) {
        Some(PortData::Int(value)) => (*value).clamp(min, max),
        _ => default.clamp(min, max),
    }
}

fn parse_http_url(raw: &str) -> Result<Url> {
    let parsed = Url::parse(raw)
        .with_context(|| format!("invalid HttpRequest URL: {}", sanitized_context(raw)))?;

    match parsed.scheme() {
        "http" | "https" => Ok(parsed),
        scheme => {
            let redacted = redacted_url_for_display(&parsed);
            bail!(
                "unsupported HttpRequest URL scheme '{scheme}' for '{redacted}' (expected http/https)"
            )
        }
    }
}

fn parse_headers_json(raw: &str) -> Result<HeaderMap> {
    // The raw text is left out: it holds header values such as cookies.
    let parsed: serde_json::Value =
        serde_json::from_str(raw).context("headers_json is not valid JSON")?;

    let object = parsed
        .as_object()
        .ok_or_else(|| anyhow!("headers_json must be a JSON object"))?;

    if object.len() > MAX_HEADERS {
        bail!(
            "headers_json has {} headers; at most {MAX_HEADERS} are allowed",
            object.len()
        );
    }

    let mut headers = HeaderMap::new();
    for (key, value) in object {
        let value_text = value
            .as_str()
            .ok_or_else(|| anyhow!("header '{key}' must have string value"))?;

        let name = HeaderName::from_bytes(key.as_bytes())
            .with_context(|| format!("invalid header name '{}': not RFC-compliant", key))?;
        let val = HeaderValue::from_str(value_text)
            .with_context(|| format!("invalid header value for '{}': not RFC-compliant", key))?;
        headers
            .try_insert(name, val)
            .map_err(|_| anyhow!("headers_json has too many headers"))?;
    }

    Ok(headers)
}

async fn read_response_body_limited(
    response: &mut reqwest::Response,
    max_response_bytes: usize,
    cancel_rx: &mut Option<tokio::sync::watch::Receiver<bool>>,
) -> Result<String> {
    let mut bytes = Vec::with_capacity(max_response_bytes.min(16 * 1024));

    loop {
        let chunk = select_or_cancel(cancel_rx, response.chunk())
            .await?
            .map_err(|err| {
                anyhow::Error::new(err.without_url()).context("failed to read HTTP response body")
            })?;
        let Some(chunk) = chunk else {
            break;
        };

        if bytes.len().saturating_add(chunk.len()) > max_response_bytes {
            bail!("response body exceeded max_response_bytes={max_response_bytes}");
        }

        bytes.extend_from_slice(&chunk);
    }

    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

/// A request that may have reached the origin server is sent again only when
/// the method is idempotent. Before any redirect hop, a connect failure never
/// sent anything; once a redirect hop has occurred, the origin request was
/// already delivered and non-idempotent methods must not replay it.
fn is_retryable_reqwest_error(err: &reqwest::Error, resend_safe: bool, redirected: bool) -> bool {
    if redirected && !resend_safe {
        return false;
    }
    if err.is_connect() {
        return true;
    }
    resend_safe && (err.is_timeout() || err.is_request() || err.is_body())
}

struct RedirectTracker {
    current_attempt: Mutex<Arc<AtomicBool>>,
}

impl RedirectTracker {
    fn new() -> Self {
        Self {
            current_attempt: Mutex::new(Arc::new(AtomicBool::new(false))),
        }
    }

    fn begin_attempt(&self) -> Arc<AtomicBool> {
        let redirected = Arc::new(AtomicBool::new(false));
        let mut current = self
            .current_attempt
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *current = Arc::clone(&redirected);
        redirected
    }

    fn mark_redirected(&self) {
        let current = self
            .current_attempt
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        current.store(true, Ordering::SeqCst);
    }
}

fn is_idempotent(method: &Method) -> bool {
    matches!(
        *method,
        Method::GET | Method::HEAD | Method::OPTIONS | Method::TRACE | Method::PUT | Method::DELETE
    )
}

fn redacted_url_for_display(url: &Url) -> String {
    let mut shown = url.clone();
    // Clearing userinfo only fails for URLs that cannot carry it.
    let _ = shown.set_username("");
    let _ = shown.set_password(None);
    if shown.query().is_none() {
        return shown.to_string();
    }

    shown.set_query(None);
    format!("{}?<redacted>", shown)
}

fn sanitized_context(text: impl AsRef<str>) -> String {
    crate::logging::redact_sensitive_text(text.as_ref())
}

fn sanitize_headers_json_for_context(raw: &str) -> String {
    let parsed = match serde_json::from_str::<serde_json::Value>(raw) {
        Ok(value) => value,
        Err(_) => return "<unparseable>".to_string(),
    };

    let object = match parsed.as_object() {
        Some(object) => object,
        None => return "<invalid-headers-json>".to_string(),
    };

    let mut redacted = serde_json::Map::new();
    for (key, value) in object {
        let redacted_value = match value {
            serde_json::Value::String(_) => serde_json::Value::String("***REDACTED***".to_string()),
            _ => serde_json::Value::String("***REDACTED***".to_string()),
        };
        redacted.insert(key.clone(), redacted_value);
    }

    serde_json::Value::Object(redacted).to_string()
}

struct RequestAttemptError {
    retryable: bool,
    error: anyhow::Error,
}

impl RequestAttemptError {
    fn retryable(error: anyhow::Error) -> Self {
        Self {
            retryable: true,
            error,
        }
    }

    fn fatal(error: anyhow::Error) -> Self {
        Self {
            retryable: false,
            error,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::thread;

    fn spawn_single_response_server(raw_response: String) -> (String, thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind test server");
        let addr = listener.local_addr().expect("local addr");

        let handle = thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept test client");
            consume_request_headers(&mut stream);
            stream
                .write_all(raw_response.as_bytes())
                .expect("write response");
            let _ = stream.flush();
        });

        (format!("http://{addr}"), handle)
    }

    fn consume_request_headers(stream: &mut TcpStream) {
        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
        let mut buffer = [0u8; 4096];
        let _ = stream.read(&mut buffer);
    }

    fn run_node_with_inputs(
        inputs: HashMap<String, PortData>,
    ) -> Result<HashMap<String, PortData>> {
        let mut node = HttpRequestNode::new();
        node.execute(&inputs, &ExecutionContext::default())
    }

    fn expect_int(outputs: &HashMap<String, PortData>, key: &str) -> i64 {
        match outputs.get(key) {
            Some(PortData::Int(value)) => *value,
            _ => panic!("expected Int output for key '{key}'"),
        }
    }

    fn expect_bool(outputs: &HashMap<String, PortData>, key: &str) -> bool {
        match outputs.get(key) {
            Some(PortData::Bool(value)) => *value,
            _ => panic!("expected Bool output for key '{key}'"),
        }
    }

    fn expect_str(outputs: &HashMap<String, PortData>, key: &str) -> String {
        match outputs.get(key) {
            Some(PortData::Str(value)) => value.clone(),
            _ => panic!("expected Str output for key '{key}'"),
        }
    }

    #[test]
    fn test_http_request_contract() {
        let node = HttpRequestNode::new();
        assert_eq!(node.node_type(), "HttpRequest");

        let input_ports = node.input_ports();
        assert_eq!(input_ports.len(), 8);
        assert_eq!(input_ports[0].name, "method");
        assert_eq!(input_ports[0].port_type, PortType::Str);
        assert_eq!(input_ports[1].name, "url");
        assert_eq!(input_ports[1].port_type, PortType::Str);

        let output_ports = node.output_ports();
        assert_eq!(output_ports.len(), 5);
        assert_eq!(output_ports[0].name, "status_code");
        assert_eq!(output_ports[0].port_type, PortType::Int);
        assert_eq!(output_ports[1].name, "ok");
        assert_eq!(output_ports[1].port_type, PortType::Bool);
        assert_eq!(output_ports[2].name, "response_body");
        assert_eq!(output_ports[2].port_type, PortType::Str);
        assert_eq!(output_ports[3].name, "response_url");
        assert_eq!(output_ports[3].port_type, PortType::Str);
        assert_eq!(output_ports[4].name, "content_type");
        assert_eq!(output_ports[4].port_type, PortType::Str);
    }

    #[test]
    fn test_http_request_200_response_fields() {
        let response = "HTTP/1.1 200 OK\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: 2\r\nConnection: close\r\n\r\nOK".to_string();
        let (base_url, server_handle) = spawn_single_response_server(response);

        let inputs = HashMap::from([
            ("method".to_string(), PortData::Str("GET".to_string())),
            (
                "url".to_string(),
                PortData::Str(format!("{base_url}/health?token=abc")),
            ),
        ]);

        let outputs = run_node_with_inputs(inputs).expect("request should succeed");
        server_handle.join().expect("server thread join");

        assert_eq!(expect_int(&outputs, "status_code"), 200);
        assert!(expect_bool(&outputs, "ok"));
        assert_eq!(expect_str(&outputs, "response_body"), "OK");
        assert_eq!(
            expect_str(&outputs, "content_type"),
            "text/plain; charset=utf-8"
        );
        assert!(expect_str(&outputs, "response_url").starts_with(&base_url));
    }

    #[test]
    fn test_http_request_non_2xx_returns_ok_false() {
        let response = "HTTP/1.1 404 Not Found\r\nContent-Type: text/plain\r\nContent-Length: 7\r\nConnection: close\r\n\r\nmissing".to_string();
        let (base_url, server_handle) = spawn_single_response_server(response);

        let inputs = HashMap::from([
            ("method".to_string(), PortData::Str("GET".to_string())),
            (
                "url".to_string(),
                PortData::Str(format!("{base_url}/missing")),
            ),
        ]);

        let outputs = run_node_with_inputs(inputs).expect("non-2xx should still return outputs");
        server_handle.join().expect("server thread join");

        assert_eq!(expect_int(&outputs, "status_code"), 404);
        assert!(!expect_bool(&outputs, "ok"));
        assert_eq!(expect_str(&outputs, "response_body"), "missing");
        assert_eq!(expect_str(&outputs, "content_type"), "text/plain");
    }

    #[test]
    fn test_http_request_rejects_invalid_scheme() {
        let inputs = HashMap::from([
            ("method".to_string(), PortData::Str("GET".to_string())),
            (
                "url".to_string(),
                PortData::Str("ftp://example.com/resource?token=secret-token".to_string()),
            ),
        ]);

        let err = run_node_with_inputs(inputs)
            .err()
            .expect("invalid scheme should fail");
        let msg = err.to_string();

        assert!(
            msg.contains("unsupported HttpRequest URL scheme"),
            "error: {msg}"
        );
        assert!(
            msg.contains("<redacted>"),
            "error should redact URL query: {msg}"
        );
        assert!(
            !msg.contains("secret-token"),
            "error must not leak token: {msg}"
        );
    }

    #[test]
    fn test_http_request_error_messages_redact_secrets() {
        let inputs = HashMap::from([
            ("method".to_string(), PortData::Str("GET".to_string())),
            (
                "url".to_string(),
                PortData::Str("http://127.0.0.1:1/fail?token=my-token".to_string()),
            ),
            (
                "headers_json".to_string(),
                PortData::Str(
                    r#"{"Authorization":"Bearer my-auth-token","api_key":"my-key"}"#.to_string(),
                ),
            ),
            (
                "body".to_string(),
                PortData::Str("password=my-password".to_string()),
            ),
            ("timeout_ms".to_string(), PortData::Int(500)),
            ("max_retries".to_string(), PortData::Int(0)),
        ]);

        let err = run_node_with_inputs(inputs)
            .err()
            .expect("connection failure should error");
        let msg = err.to_string();

        assert!(
            msg.contains("***REDACTED***"),
            "error should contain redaction markers: {msg}"
        );
        assert!(!msg.contains("my-token"), "must redact query token: {msg}");
        assert!(
            !msg.contains("my-auth-token"),
            "must redact auth header: {msg}"
        );
        assert!(!msg.contains("my-key"), "must redact api_key value: {msg}");
        assert!(
            !msg.contains("my-password"),
            "must redact body password: {msg}"
        );
    }

    #[test]
    fn test_http_request_transport_error_strips_url_with_unrecognized_query_params() {
        let unreachable = allocate_unreachable_addr();
        let inputs = HashMap::from([
            ("method".to_string(), PortData::Str("GET".to_string())),
            (
                "url".to_string(),
                PortData::Str(format!(
                    "http://alice:raw-pass@{unreachable}/hook?sig=opaque-sig-secret&x=unrecognized-secret"
                )),
            ),
            ("timeout_ms".to_string(), PortData::Int(500)),
            ("max_retries".to_string(), PortData::Int(0)),
        ]);

        let err = run_node_with_inputs(inputs)
            .err()
            .expect("connection failure should error");
        let msg = format!("{err:#}");

        assert!(
            !msg.contains("opaque-sig-secret"),
            "transport error leaked unrecognized query param: {msg}"
        );
        assert!(
            !msg.contains("unrecognized-secret"),
            "transport error leaked unrecognized query param: {msg}"
        );
        assert!(
            !msg.contains("raw-pass") && !msg.contains("alice"),
            "transport error leaked URL userinfo: {msg}"
        );
        assert!(
            !msg.contains("for url ("),
            "transport error must strip reqwest URL suffix: {msg}"
        );
        assert!(msg.contains("<redacted>"), "missing redacted URL: {msg}");
    }

    #[test]
    fn test_http_request_missing_url_fails_fast() {
        let inputs = HashMap::from([("method".to_string(), PortData::Str("GET".to_string()))]);

        let err = run_node_with_inputs(inputs)
            .err()
            .expect("missing url input should fail");
        assert_eq!(err.to_string(), "HttpRequest input 'url' is required");
    }

    #[test]
    fn test_http_request_url_type_mismatch_fails_fast() {
        let inputs = HashMap::from([
            ("method".to_string(), PortData::Str("GET".to_string())),
            ("url".to_string(), PortData::Int(123)),
        ]);

        let err = run_node_with_inputs(inputs)
            .err()
            .expect("non-string url input should fail");
        assert_eq!(err.to_string(), "HttpRequest input 'url' must be Str");
    }

    #[test]
    fn test_http_request_invalid_headers_json_redacts_raw_secret_payload() {
        let inputs = HashMap::from([
            ("method".to_string(), PortData::Str("GET".to_string())),
            (
                "url".to_string(),
                PortData::Str("https://example.com/api?token=secret-token".to_string()),
            ),
            (
                "headers_json".to_string(),
                PortData::Str(r#"{"Authorization":"Bearer super-secret""#.to_string()),
            ),
        ]);

        let err = run_node_with_inputs(inputs)
            .err()
            .expect("invalid headers_json should fail");
        let msg = err.to_string();

        assert!(
            msg.contains("HttpRequest invalid headers_json for"),
            "error: {msg}"
        );
        assert!(msg.contains("<unparseable>"), "error: {msg}");
        assert!(
            msg.contains("<redacted>"),
            "error should redact query: {msg}"
        );
        assert!(
            !msg.contains("super-secret") && !msg.contains("secret-token"),
            "error must not leak raw secret values: {msg}"
        );
    }

    #[test]
    fn test_http_request_response_size_limit_fails_with_explicit_message() {
        let response = "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 8\r\nConnection: close\r\n\r\nTOOLONG!".to_string();
        let (base_url, server_handle) = spawn_single_response_server(response);

        let inputs = HashMap::from([
            ("method".to_string(), PortData::Str("GET".to_string())),
            (
                "url".to_string(),
                PortData::Str(format!("{base_url}/payload?api_key=size-secret")),
            ),
            ("max_response_bytes".to_string(), PortData::Int(4)),
            ("max_retries".to_string(), PortData::Int(0)),
        ]);

        let err = run_node_with_inputs(inputs)
            .err()
            .expect("oversized response must fail deterministically");
        server_handle.join().expect("server thread join");
        let msg = err.to_string();

        assert!(msg.contains("failed reading body"), "error: {msg}");
        assert!(
            msg.contains("response body exceeded max_response_bytes=4"),
            "error: {msg}"
        );
        assert!(
            !msg.contains("size-secret") && msg.contains("<redacted>"),
            "error should redact URL secrets: {msg}"
        );
    }

    /// Accepts connections until `stop` is set, reads each request and closes
    /// it without answering. The handle returns how many connections arrived.
    fn spawn_silent_server(
        on_accept: Option<std::sync::mpsc::Sender<()>>,
    ) -> (
        String,
        std::sync::Arc<std::sync::atomic::AtomicBool>,
        thread::JoinHandle<usize>,
    ) {
        use std::sync::atomic::{AtomicBool, Ordering};

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind test server");
        let addr = listener.local_addr().expect("local addr");
        listener
            .set_nonblocking(true)
            .expect("nonblocking listener");
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let stop_server = stop.clone();
        let handle = thread::spawn(move || {
            let mut count = 0;
            while !stop_server.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        count += 1;
                        if let Some(on_accept) = &on_accept {
                            let _ = on_accept.send(());
                        }
                        let _ = stream.set_nonblocking(false);
                        consume_request_headers(&mut stream);
                    }
                    Err(_) => thread::sleep(Duration::from_millis(5)),
                }
            }
            count
        });
        (format!("http://{addr}"), stop, handle)
    }

    fn stop_server(
        stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
        server: thread::JoinHandle<usize>,
    ) -> usize {
        stop.store(true, std::sync::atomic::Ordering::SeqCst);
        server.join().unwrap()
    }

    #[test]
    fn test_http_request_error_omits_the_request_body() {
        let inputs = HashMap::from([
            ("method".to_string(), PortData::Str("POST".to_string())),
            (
                "url".to_string(),
                PortData::Str("http://127.0.0.1:1/hook".to_string()),
            ),
            (
                "body".to_string(),
                PortData::Str(r#"{"password": "json-secret", "note": "body-text"}"#.to_string()),
            ),
            ("timeout_ms".to_string(), PortData::Int(500)),
            ("max_retries".to_string(), PortData::Int(0)),
        ]);

        let msg = format!("{:#}", run_node_with_inputs(inputs).err().unwrap());
        assert!(!msg.contains("json-secret"), "{msg}");
        assert!(!msg.contains("body-text"), "{msg}");
    }

    /// A POST may have reached the server when the response is lost, so it is
    /// not sent again; a GET still is.
    #[test]
    fn test_http_request_does_not_resend_a_post_that_may_have_arrived() {
        for (method, expected) in [("POST", 1), ("GET", 3)] {
            let (base_url, stop, server) = spawn_silent_server(None);
            let inputs = HashMap::from([
                ("method".to_string(), PortData::Str(method.to_string())),
                ("url".to_string(), PortData::Str(format!("{base_url}/hook"))),
                ("body".to_string(), PortData::Str("x".to_string())),
                ("timeout_ms".to_string(), PortData::Int(5_000)),
                ("max_retries".to_string(), PortData::Int(2)),
                ("retry_backoff_ms".to_string(), PortData::Int(0)),
            ]);
            assert!(run_node_with_inputs(inputs).is_err());
            assert_eq!(stop_server(stop, server), expected, "{method}");
        }
    }

    #[test]
    fn test_http_request_stops_retrying_once_cancelled() {
        let (accepted_tx, accepted) = std::sync::mpsc::channel();
        let (base_url, stop, server) = spawn_silent_server(Some(accepted_tx));
        let (tx, rx) = tokio::sync::watch::channel(false);
        let ctx = ExecutionContext {
            cancellation: Some(rx),
            ..ExecutionContext::default()
        };
        let inputs = HashMap::from([
            ("url".to_string(), PortData::Str(format!("{base_url}/poll"))),
            ("timeout_ms".to_string(), PortData::Int(5_000)),
            ("max_retries".to_string(), PortData::Int(5)),
            ("retry_backoff_ms".to_string(), PortData::Int(10_000)),
        ]);
        // Cancel once the first attempt has arrived, during its backoff.
        let canceller = thread::spawn(move || {
            accepted.recv().unwrap();
            thread::sleep(Duration::from_millis(300));
            tx.send(true).unwrap();
        });

        let started = std::time::Instant::now();
        let error = HttpRequestNode::new().execute(&inputs, &ctx).err().unwrap();
        canceller.join().unwrap();
        assert!(crate::node::is_cancellation(&error), "{error:#}");
        // Without the cancellation check the backoff alone takes 10 s.
        assert!(
            started.elapsed() < Duration::from_secs(8),
            "{:?}",
            started.elapsed()
        );
        assert_eq!(stop_server(stop, server), 1);
    }

    fn allocate_unreachable_addr() -> std::net::SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
        listener.local_addr().expect("local addr")
    }

    fn read_full_http_request(stream: &mut TcpStream) -> String {
        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
        let mut bytes = Vec::new();
        let mut chunk = [0u8; 1024];
        let mut header_end = None;
        let mut content_length = 0usize;

        loop {
            match stream.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => {
                    bytes.extend_from_slice(&chunk[..n]);
                    if header_end.is_none() {
                        if let Some(pos) = bytes.windows(4).position(|w| w == b"\r\n\r\n") {
                            let end = pos + 4;
                            header_end = Some(end);
                            let header_text = String::from_utf8_lossy(&bytes[..end]);
                            for line in header_text.lines() {
                                if let Some((name, value)) = line.split_once(':') {
                                    if name.trim().eq_ignore_ascii_case("content-length") {
                                        content_length = value.trim().parse::<usize>().unwrap_or(0);
                                    }
                                }
                            }
                        }
                    }
                    if let Some(end) = header_end {
                        if bytes.len() >= end + content_length {
                            break;
                        }
                    }
                }
                Err(_) => break,
            }
        }

        String::from_utf8_lossy(&bytes).into_owned()
    }

    fn spawn_redirect_origin_server(
        status_line: &'static str,
        location: String,
    ) -> (String, Arc<AtomicBool>, thread::JoinHandle<Vec<String>>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind origin server");
        let addr = listener.local_addr().expect("origin addr");
        listener
            .set_nonblocking(true)
            .expect("nonblocking origin listener");
        let stop = Arc::new(AtomicBool::new(false));
        let stop_server = Arc::clone(&stop);

        let handle = thread::spawn(move || {
            let mut requests = Vec::new();
            while !stop_server.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let raw_req = read_full_http_request(&mut stream);
                        requests.push(raw_req);
                        let response = format!(
                            "HTTP/1.1 {status_line}\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        );
                        let _ = stream.write_all(response.as_bytes());
                        let _ = stream.flush();
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(err) => panic!("accept failed: {err}"),
                }
            }
            requests
        });

        (format!("http://{addr}"), stop, handle)
    }

    fn stop_recording_server(
        stop: Arc<AtomicBool>,
        server: thread::JoinHandle<Vec<String>>,
    ) -> Vec<String> {
        stop.store(true, Ordering::SeqCst);
        server.join().expect("join recording server")
    }

    #[test]
    fn test_http_request_post_303_redirect_connect_failure_does_not_resend_post() {
        let unreachable = allocate_unreachable_addr();
        let (origin_url, stop, origin_server) =
            spawn_redirect_origin_server("303 See Other", format!("http://{unreachable}/status"));

        let inputs = HashMap::from([
            ("method".to_string(), PortData::Str("POST".to_string())),
            (
                "url".to_string(),
                PortData::Str(format!("{origin_url}/operation")),
            ),
            ("body".to_string(), PortData::Str("payload".to_string())),
            ("max_retries".to_string(), PortData::Int(2)),
            ("retry_backoff_ms".to_string(), PortData::Int(0)),
            ("timeout_ms".to_string(), PortData::Int(2_000)),
        ]);

        let err = run_node_with_inputs(inputs)
            .err()
            .expect("redirect connect failure should return error");
        let requests = stop_recording_server(stop, origin_server);

        assert_eq!(
            requests.len(),
            1,
            "origin POST must not be replayed after 303 redirect connect failure (err: {err:#})"
        );
        assert!(requests[0].starts_with("POST /operation HTTP/1.1\r\n"));
    }

    #[test]
    fn test_http_request_post_307_redirect_connect_failure_does_not_resend_post() {
        // An https upgrade on the same host stays on the origin, so the 307
        // with its body is followed; nothing listens on the port.
        let unreachable = allocate_unreachable_addr();
        let (origin_url, stop, origin_server) = spawn_redirect_origin_server(
            "307 Temporary Redirect",
            format!("https://{unreachable}/operation-target"),
        );

        let inputs = HashMap::from([
            ("method".to_string(), PortData::Str("POST".to_string())),
            (
                "url".to_string(),
                PortData::Str(format!("{origin_url}/operation")),
            ),
            ("body".to_string(), PortData::Str("payload".to_string())),
            ("max_retries".to_string(), PortData::Int(2)),
            ("retry_backoff_ms".to_string(), PortData::Int(0)),
            ("timeout_ms".to_string(), PortData::Int(2_000)),
        ]);

        let err = run_node_with_inputs(inputs)
            .err()
            .expect("redirect connect failure should return error");
        let requests = stop_recording_server(stop, origin_server);

        assert_eq!(
            requests.len(),
            1,
            "origin POST must not be replayed after 307 redirect connect failure (err: {err:#})"
        );
        assert!(requests[0].starts_with("POST /operation HTTP/1.1\r\n"));
        assert!(requests[0].ends_with("\r\n\r\npayload"));
    }

    #[test]
    fn test_http_request_post_303_redirect_to_working_target_succeeds() {
        let target_listener = TcpListener::bind("127.0.0.1:0").expect("bind target server");
        let target_addr = target_listener.local_addr().expect("target addr");
        let target_handle = thread::spawn(move || {
            let (mut stream, _) = target_listener.accept().expect("accept redirected client");
            let raw_req = read_full_http_request(&mut stream);
            let body = r#"{"status":"completed"}"#;
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            stream
                .write_all(response.as_bytes())
                .expect("write target response");
            let _ = stream.flush();
            raw_req
        });

        let final_url = format!("http://{target_addr}/jobs/42");
        let (origin_url, stop, origin_server) =
            spawn_redirect_origin_server("303 See Other", final_url.clone());

        let inputs = HashMap::from([
            ("method".to_string(), PortData::Str("POST".to_string())),
            (
                "url".to_string(),
                PortData::Str(format!("{origin_url}/jobs")),
            ),
            (
                "body".to_string(),
                PortData::Str(r#"{"create":true}"#.to_string()),
            ),
            ("max_retries".to_string(), PortData::Int(2)),
            ("retry_backoff_ms".to_string(), PortData::Int(0)),
        ]);

        let outputs = run_node_with_inputs(inputs).expect("POST -> 303 -> 200 should succeed");
        let origin_requests = stop_recording_server(stop, origin_server);
        let target_request = target_handle.join().expect("join target server");

        assert_eq!(origin_requests.len(), 1);
        assert!(origin_requests[0].starts_with("POST /jobs HTTP/1.1\r\n"));

        assert!(
            target_request.starts_with("GET /jobs/42 HTTP/1.1\r\n"),
            "303 redirect should convert POST to GET: {target_request}"
        );

        assert_eq!(expect_int(&outputs, "status_code"), 200);
        assert!(expect_bool(&outputs, "ok"));
        assert_eq!(
            expect_str(&outputs, "response_body"),
            r#"{"status":"completed"}"#
        );
        assert_eq!(expect_str(&outputs, "response_url"), final_url);
        assert_eq!(expect_str(&outputs, "content_type"), "application/json");
    }

    #[test]
    fn test_http_request_get_redirect_connect_failure_retries_as_idempotent() {
        for status_line in ["302 Found", "303 See Other"] {
            let unreachable = allocate_unreachable_addr();
            let (origin_url, stop, origin_server) = spawn_redirect_origin_server(
                status_line,
                format!("http://{unreachable}/redirected"),
            );

            let inputs = HashMap::from([
                ("method".to_string(), PortData::Str("GET".to_string())),
                (
                    "url".to_string(),
                    PortData::Str(format!("{origin_url}/resource")),
                ),
                ("max_retries".to_string(), PortData::Int(2)),
                ("retry_backoff_ms".to_string(), PortData::Int(0)),
                ("timeout_ms".to_string(), PortData::Int(2_000)),
            ]);

            let err = run_node_with_inputs(inputs)
                .err()
                .expect("GET redirect connect failure should fail after retries");
            let requests = stop_recording_server(stop, origin_server);

            assert_eq!(
                requests.len(),
                3,
                "idempotent GET should retry max_attempts times for {status_line}"
            );
            assert!(
                err.to_string().contains("failed after 3 attempts"),
                "unexpected error for {status_line}: {err:#}"
            );
        }
    }

    #[test]
    fn test_http_request_with_custom_headers_does_not_follow_cross_origin_redirect() {
        let (other_url, other_stop, other_server) =
            spawn_redirect_origin_server("200 OK", "/".to_string());
        let (origin_url, stop, origin_server) =
            spawn_redirect_origin_server("302 Found", format!("{other_url}/"));

        let inputs = HashMap::from([
            ("method".to_string(), PortData::Str("GET".to_string())),
            ("url".to_string(), PortData::Str(format!("{origin_url}/x"))),
            (
                "headers_json".to_string(),
                PortData::Str(r#"{"X-Api-Key":"s3cr3t"}"#.to_string()),
            ),
            ("max_retries".to_string(), PortData::Int(0)),
        ]);

        let outputs = run_node_with_inputs(inputs).expect("the redirect is reported, not followed");
        let origin_requests = stop_recording_server(stop, origin_server);
        let other_requests = stop_recording_server(other_stop, other_server);

        assert_eq!(origin_requests.len(), 1);
        assert!(
            other_requests.is_empty(),
            "the API key must not reach another origin: {other_requests:?}"
        );
        assert_eq!(expect_int(&outputs, "status_code"), 302);
        assert!(!expect_bool(&outputs, "ok"));
    }

    /// Sends `method` with `body` to an origin that answers `status_line`
    /// with a redirect to another origin. Returns the status the node
    /// reported and the requests the other origin received.
    fn cross_origin_redirect(
        method: &str,
        body: &str,
        status_line: &'static str,
    ) -> (i64, Vec<String>) {
        let (other_url, other_stop, other_server) =
            spawn_redirect_origin_server("200 OK", "/".to_string());
        let (origin_url, stop, origin_server) =
            spawn_redirect_origin_server(status_line, format!("{other_url}/next"));

        let mut inputs = HashMap::from([
            ("method".to_string(), PortData::Str(method.to_string())),
            (
                "url".to_string(),
                PortData::Str(format!("{origin_url}/x?signature=s3cr3t")),
            ),
            ("max_retries".to_string(), PortData::Int(0)),
        ]);
        if !body.is_empty() {
            inputs.insert("body".to_string(), PortData::Str(body.to_string()));
        }

        let outputs = run_node_with_inputs(inputs)
            .unwrap_or_else(|error| panic!("{method} {status_line}: {error:#}"));
        stop_recording_server(stop, origin_server);
        let other_requests = stop_recording_server(other_stop, other_server);
        (expect_int(&outputs, "status_code"), other_requests)
    }

    #[test]
    fn test_http_request_does_not_resend_a_body_to_another_origin() {
        for (method, status_line, code) in [
            ("PUT", "301 Moved Permanently", 301),
            ("PUT", "302 Found", 302),
            ("PATCH", "302 Found", 302),
            ("POST", "307 Temporary Redirect", 307),
            ("POST", "308 Permanent Redirect", 308),
            ("PUT", "308 Permanent Redirect", 308),
        ] {
            let (status, other_requests) =
                cross_origin_redirect(method, "token=s3cr3t", status_line);
            assert_eq!(status, code, "{method} {status_line}");
            assert!(
                other_requests.is_empty(),
                "{method} {status_line}: the body must not reach another origin: {other_requests:?}"
            );
        }
    }

    #[test]
    fn test_http_request_follows_cross_origin_redirects_that_drop_the_body() {
        for (method, body, status_line) in [
            ("POST", "token=s3cr3t", "302 Found"),
            ("POST", "token=s3cr3t", "303 See Other"),
            ("GET", "", "301 Moved Permanently"),
            ("GET", "", "302 Found"),
            ("GET", "", "307 Temporary Redirect"),
        ] {
            let (status, other_requests) = cross_origin_redirect(method, body, status_line);
            assert_eq!(status, 200, "{method} {status_line}");
            assert_eq!(other_requests.len(), 1, "{method} {status_line}");
            let request = &other_requests[0];
            assert!(
                request.starts_with("GET /next HTTP/1.1\r\n"),
                "{method} {status_line}: {request}"
            );
            assert!(
                !request.contains("s3cr3t"),
                "{method} {status_line}: neither the body nor the signed URL may follow: {request}"
            );
        }
    }

    #[test]
    fn test_headers_json_with_too_many_headers_is_rejected() {
        let headers = |count: usize| {
            let object: serde_json::Map<String, serde_json::Value> = (0..count)
                .map(|index| (format!("x-h{index}"), serde_json::json!("v")))
                .collect();
            serde_json::Value::Object(object).to_string()
        };
        assert_eq!(
            parse_headers_json(&headers(MAX_HEADERS)).unwrap().len(),
            MAX_HEADERS
        );
        for count in [MAX_HEADERS + 1, 30_000] {
            let err = parse_headers_json(&headers(count)).unwrap_err();
            assert!(err.to_string().contains("at most 256"), "{count}: {err}");
        }
    }

    #[test]
    fn test_http_request_invalid_headers_json_hides_url_credentials_and_raw_headers() {
        let inputs = HashMap::from([
            ("method".to_string(), PortData::Str("GET".to_string())),
            (
                "url".to_string(),
                PortData::Str("https://user:pa55@127.0.0.1:1/x".to_string()),
            ),
            (
                "headers_json".to_string(),
                PortData::Str(r#"{"Cookie":"sid=s3cr3t""#.to_string()),
            ),
        ]);

        let err = run_node_with_inputs(inputs)
            .err()
            .expect("invalid headers_json should fail");
        let msg = format!("{err:#}");

        assert!(
            msg.contains("HttpRequest invalid headers_json for"),
            "{msg}"
        );
        assert!(
            !msg.contains("user") && !msg.contains("pa55"),
            "error must not leak URL credentials: {msg}"
        );
        assert!(
            !msg.contains("s3cr3t"),
            "error must not leak raw headers: {msg}"
        );
    }

    #[test]
    fn test_http_request_unsupported_scheme_hides_url_credentials() {
        let inputs = HashMap::from([(
            "url".to_string(),
            PortData::Str("ftp://user:pa55@127.0.0.1/x".to_string()),
        )]);

        let err = run_node_with_inputs(inputs)
            .err()
            .expect("ftp is not supported");
        let msg = format!("{err:#}");
        assert!(msg.contains("unsupported HttpRequest URL scheme"), "{msg}");
        assert!(
            !msg.contains("user") && !msg.contains("pa55"),
            "error must not leak URL credentials: {msg}"
        );
    }

    #[test]
    fn test_http_request_cancel_stops_reading_the_body() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind test server");
        let addr = listener.local_addr().expect("local addr");
        let (first_sent_tx, first_sent_rx) = std::sync::mpsc::channel();
        let (cancelled_tx, cancelled_rx) = std::sync::mpsc::channel::<()>();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept test client");
            consume_request_headers(&mut stream);
            let _ = stream.write_all(
                b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\nConnection: close\r\n\r\nabcd",
            );
            let _ = stream.flush();
            first_sent_tx.send(()).unwrap();
            // The rest of the body arrives only after the job was cancelled.
            let _ = cancelled_rx.recv();
            let _ = stream.write_all(b"efghij");
            let _ = stream.flush();
        });

        let (cancel_tx, cancel_rx) = tokio::sync::watch::channel(false);
        let ctx = ExecutionContext {
            cancellation: Some(cancel_rx),
            ..ExecutionContext::default()
        };
        let canceller = thread::spawn(move || {
            first_sent_rx.recv().unwrap();
            cancel_tx.send(true).unwrap();
            cancelled_tx.send(()).unwrap();
        });

        let inputs = HashMap::from([
            ("url".to_string(), PortData::Str(format!("http://{addr}/"))),
            ("max_retries".to_string(), PortData::Int(0)),
        ]);
        let result = HttpRequestNode::new().execute(&inputs, &ctx);
        canceller.join().unwrap();
        server.join().unwrap();

        let error = result.err().expect("a cancelled read must not complete");
        assert!(crate::node::is_cancellation(&error), "{error:#}");
    }

    #[test]
    fn test_http_request_cancel_interrupts_stalled_send() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind test server");
        let addr = listener.local_addr().expect("local addr");
        let (accepted_tx, accepted_rx) = std::sync::mpsc::channel();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept test client");
            consume_request_headers(&mut stream);
            let _ = accepted_tx.send(());
            // Hold the connection open without replying until the client disconnects.
            let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
            let mut sink = [0u8; 64];
            let _ = stream.read(&mut sink);
        });

        let (cancel_tx, cancel_rx) = tokio::sync::watch::channel(false);
        let ctx = ExecutionContext {
            cancellation: Some(cancel_rx),
            ..ExecutionContext::default()
        };
        let canceller = thread::spawn(move || {
            accepted_rx.recv().unwrap();
            thread::sleep(Duration::from_millis(50));
            let sent = std::time::Instant::now();
            let _ = cancel_tx.send(true);
            sent
        });

        let inputs = HashMap::from([
            (
                "url".to_string(),
                PortData::Str(format!("http://{addr}/stall")),
            ),
            ("timeout_ms".to_string(), PortData::Int(30_000)),
            ("max_retries".to_string(), PortData::Int(0)),
        ]);
        let result = HttpRequestNode::new().execute(&inputs, &ctx);
        let finished = std::time::Instant::now();

        let cancel_sent = canceller.join().unwrap();
        server.join().unwrap();
        let cancel_latency = finished.saturating_duration_since(cancel_sent);

        let error = result.err().expect("cancelled stalled send must fail");
        assert!(crate::node::is_cancellation(&error), "{error:#}");
        assert!(
            cancel_latency < Duration::from_secs(2),
            "cancel did not promptly interrupt stalled send: {cancel_latency:?}"
        );
    }

    #[test]
    fn test_http_request_cancel_interrupts_stalled_body_read() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind test server");
        let addr = listener.local_addr().expect("local addr");
        let (first_sent_tx, first_sent_rx) = std::sync::mpsc::channel();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept test client");
            consume_request_headers(&mut stream);
            let _ = stream.write_all(
                b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\nConnection: close\r\n\r\nabcd",
            );
            let _ = stream.flush();
            let _ = first_sent_tx.send(());
            // Stall mid-body without ever sending remaining bytes.
            let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
            let mut sink = [0u8; 64];
            let _ = stream.read(&mut sink);
        });

        let (cancel_tx, cancel_rx) = tokio::sync::watch::channel(false);
        let ctx = ExecutionContext {
            cancellation: Some(cancel_rx),
            ..ExecutionContext::default()
        };
        let canceller = thread::spawn(move || {
            first_sent_rx.recv().unwrap();
            thread::sleep(Duration::from_millis(50));
            let sent = std::time::Instant::now();
            let _ = cancel_tx.send(true);
            sent
        });

        let inputs = HashMap::from([
            (
                "url".to_string(),
                PortData::Str(format!("http://{addr}/body")),
            ),
            ("timeout_ms".to_string(), PortData::Int(30_000)),
            ("max_retries".to_string(), PortData::Int(0)),
        ]);
        let result = HttpRequestNode::new().execute(&inputs, &ctx);
        let finished = std::time::Instant::now();

        let cancel_sent = canceller.join().unwrap();
        server.join().unwrap();
        let cancel_latency = finished.saturating_duration_since(cancel_sent);

        let error = result.err().expect("cancelled stalled body read must fail");
        assert!(crate::node::is_cancellation(&error), "{error:#}");
        assert!(
            cancel_latency < Duration::from_secs(2),
            "cancel did not promptly interrupt stalled body read: {cancel_latency:?}"
        );
    }

    #[tokio::test]
    async fn test_http_request_runs_and_cancels_inside_tokio_runtime() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind test server");
        let addr = listener.local_addr().expect("local addr");
        let (accepted_tx, accepted_rx) = std::sync::mpsc::channel();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept test client");
            consume_request_headers(&mut stream);
            let _ = accepted_tx.send(());
            let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
            let mut sink = [0u8; 64];
            let _ = stream.read(&mut sink);
        });

        let (cancel_tx, cancel_rx) = tokio::sync::watch::channel(false);
        let ctx = ExecutionContext {
            cancellation: Some(cancel_rx),
            ..ExecutionContext::default()
        };
        let canceller = thread::spawn(move || {
            accepted_rx.recv().unwrap();
            thread::sleep(Duration::from_millis(50));
            let sent = std::time::Instant::now();
            let _ = cancel_tx.send(true);
            sent
        });

        let inputs = HashMap::from([
            (
                "url".to_string(),
                PortData::Str(format!("http://{addr}/tokio-stall")),
            ),
            ("timeout_ms".to_string(), PortData::Int(30_000)),
            ("max_retries".to_string(), PortData::Int(0)),
        ]);
        let err = tokio::task::spawn_blocking(move || {
            HttpRequestNode::new()
                .execute(&inputs, &ctx)
                .err()
                .expect("cancelled request inside spawn_blocking must fail")
        })
        .await
        .unwrap();
        let finished = std::time::Instant::now();

        let cancel_sent = canceller.join().unwrap();
        server.join().unwrap();
        let cancel_latency = finished.saturating_duration_since(cancel_sent);

        assert!(crate::node::is_cancellation(&err), "{err:#}");
        assert!(
            cancel_latency < Duration::from_secs(2),
            "{cancel_latency:?}"
        );
    }
}
