//! End-to-end tests for HTTP publish: each starts the endpoint on a free
//! port and sends it real HTTP/1.1 requests over TCP.

use std::sync::Arc;
use std::time::Duration;

use popsub_auth::{AuthConfig, AuthService, Role, TopicPermission};
use popsub_broker::{Broker, LogSettings, SharedBroker};
use popsub_config::{LimitSettings, Settings};
use popsub_storage::{Durability, FaultyStorage, MemoryStorage};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::http::HttpPublish;
use crate::websocket::{RateLimiters, Server};
use crate::websocket_tests::Backend;

/// A response as the tests read it.
struct Reply {
    /// The status code.
    status: u16,
    /// The header block, lowercased, for `contains` checks.
    headers: String,
    /// The body as JSON, or `null` when it isn't.
    body: serde_json::Value,
}

/// Starts HTTP publish for a server with one user, `pia`, who may publish
/// under `news/#`.
///
/// Args:
///     storage: The storage switch, to make appends fail.
///     configure: Applied to the server last, such as `with_rate_limiters`.
///
/// Returns:
///     The endpoint's address, the auth service and a token for `pia`.
async fn start(
    storage: FaultyStorage,
    configure: impl FnOnce(Server) -> Server,
) -> (std::net::SocketAddr, Arc<AuthService>, String) {
    let auth = Arc::new(AuthService::new(AuthConfig::new("http-test-secret")).await);
    auth.add_user(
        "pia",
        "pia-password",
        Role::User {
            allowed_topics: vec![TopicPermission::write_only("news/#")],
        },
    )
    .await
    .expect("the user is added");
    let token = auth
        .login("pia", "pia-password")
        .await
        .expect("pia logs in");
    let broker = SharedBroker::new(
        Broker::new(Settings::default().broker),
        Arc::new(storage),
        LogSettings {
            durability: Durability::None,
            retention: Settings::default().storage.retention.to_retention(),
            session_expiry: Duration::from_secs(60),
        },
    )
    .expect("the backend accepts the requested durability");
    let server = configure(Server::new(broker, auth.clone()));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("address");
    tokio::spawn(HttpPublish::new(server).serve(listener));
    (addr, auth, token)
}

/// Starts HTTP publish over working in-memory storage.
///
/// Returns:
///     The endpoint's address, the auth service and a token for `pia`.
async fn start_default() -> (std::net::SocketAddr, Arc<AuthService>, String) {
    start(FaultyStorage::new(Arc::new(MemoryStorage::new())), |s| s).await
}

/// Sends one request and reads the whole response.
///
/// Args:
///     addr: The endpoint's address.
///     method: The method.
///     path: The path.
///     authorization: The `Authorization` header's value, if any.
///     body: The request body.
///
/// Returns:
///     The response.
async fn send(
    addr: std::net::SocketAddr,
    method: &str,
    path: &str,
    authorization: Option<&str>,
    body: &str,
) -> Reply {
    let mut stream = tokio::net::TcpStream::connect(addr).await.expect("connect");
    let auth_line = authorization
        .map(|value| format!("Authorization: {value}\r\n"))
        .unwrap_or_default();
    let request = format!(
        "{method} {path} HTTP/1.1\r\nHost: test\r\nConnection: close\r\nContent-Type: application/json\r\n{auth_line}Content-Length: {}\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(request.as_bytes()).await.expect("write");
    let mut response = String::new();
    tokio::time::timeout(Duration::from_secs(5), stream.read_to_string(&mut response))
        .await
        .expect("a response in time")
        .expect("read");
    let (head, body) = response.split_once("\r\n\r\n").unwrap_or((&response, ""));
    let status = head
        .split(' ')
        .nth(1)
        .and_then(|code| code.parse().ok())
        .expect("a status line");
    Reply {
        status,
        headers: head.to_ascii_lowercase(),
        body: serde_json::from_str(body).unwrap_or(serde_json::Value::Null),
    }
}

/// Sends a publish with a Bearer token.
///
/// Args:
///     addr: The endpoint's address.
///     token: The token.
///     body: The publish, as JSON.
///
/// Returns:
///     The response.
async fn publish(addr: std::net::SocketAddr, token: &str, body: serde_json::Value) -> Reply {
    send(
        addr,
        "POST",
        "/v1/publish",
        Some(&format!("Bearer {token}")),
        &body.to_string(),
    )
    .await
}

/// Checks that a publish is answered with its `message_id` and `seq` once
/// stored, that a retried `message_id` gets the original `seq`, and that the
/// Bearer scheme is matched without regard to case.
#[tokio::test]
async fn a_publish_is_answered_with_its_seq_once_stored() {
    let (addr, _, token) = start_default().await;
    let first = publish(
        addr,
        &token,
        serde_json::json!({"topic": "news/today", "payload": "hi", "message_id": "m-1", "qos": 1}),
    )
    .await;
    assert_eq!(first.status, 200, "{}", first.body);
    assert_eq!(
        first.body,
        serde_json::json!({"message_id": "m-1", "seq": 1})
    );

    let second = send(
        addr,
        "POST",
        "/v1/publish",
        Some(&format!("bearer {token}")),
        r#"{"topic": "news/today", "payload": "again"}"#,
    )
    .await;
    assert_eq!(second.status, 200, "{}", second.body);
    assert_eq!(second.body["seq"], 2);

    let retried = publish(
        addr,
        &token,
        serde_json::json!({"topic": "news/today", "payload": "hi", "message_id": "m-1"}),
    )
    .await;
    assert_eq!(
        retried.body,
        serde_json::json!({"message_id": "m-1", "seq": 1})
    );
}

/// Checks that a missing, malformed or invalid token gets 401 with
/// `auth_failed` and a `WWW-Authenticate: Bearer` header.
#[tokio::test]
async fn requests_without_a_valid_token_get_401() {
    let (addr, _, _) = start_default().await;
    let body = r#"{"topic": "news/today", "payload": "hi"}"#;
    for authorization in [None, Some("Basic cGlhOnBpYQ=="), Some("Bearer not-a-token")] {
        let reply = send(addr, "POST", "/v1/publish", authorization, body).await;
        assert_eq!(reply.status, 401, "{authorization:?}");
        assert_eq!(reply.body["code"], "auth_failed", "{authorization:?}");
        assert!(
            reply.headers.contains("www-authenticate: bearer"),
            "{}",
            reply.headers
        );
    }
}

/// Checks that a token for a disabled account is refused with 401.
#[tokio::test]
async fn a_disabled_accounts_token_gets_401() {
    let (addr, auth, token) = start_default().await;
    auth.set_user_enabled("pia", false)
        .await
        .expect("the account is disabled");
    let reply = publish(
        addr,
        &token,
        serde_json::json!({"topic": "news/today", "payload": "hi"}),
    )
    .await;
    assert_eq!(reply.status, 401);
    assert_eq!(reply.body["code"], "auth_failed");
}

/// Checks that refused publishes get the status for their code: 403 for a
/// topic the user may not publish to, 400 for an invalid topic or a body that
/// isn't a publish, and 413 for a payload or body over the limits.
#[tokio::test]
async fn refused_publishes_get_the_status_for_their_code() {
    let storage = FaultyStorage::new(Arc::new(MemoryStorage::new()));
    let (addr, _, token) = start(storage, |s| s.with_max_payload_bytes(16)).await;
    let cases = [
        (
            serde_json::json!({"topic": "sports/today", "payload": "hi"}).to_string(),
            403,
            "not_authorized",
        ),
        (
            serde_json::json!({"topic": "news/+", "payload": "hi"}).to_string(),
            400,
            "invalid_topic",
        ),
        (
            serde_json::json!({"topic": "news/today", "payload": "x".repeat(17)}).to_string(),
            413,
            "payload_too_large",
        ),
        (
            serde_json::json!({"topic": "news/today", "payload": "x".repeat(70_000)}).to_string(),
            413,
            "payload_too_large",
        ),
        (r#"{"topic": "news/today"}"#.to_string(), 400, "bad_request"),
        (
            serde_json::json!({"topic": "news/today", "payload": "hi", "qos": 2}).to_string(),
            400,
            "bad_request",
        ),
    ];
    for (body, status, code) in cases {
        let reply = send(
            addr,
            "POST",
            "/v1/publish",
            Some(&format!("Bearer {token}")),
            &body,
        )
        .await;
        assert_eq!(reply.status, status, "{code}: {}", reply.body);
        assert_eq!(reply.body["code"], code);
    }
}

/// Checks that a publish over the rate limit gets 429 with `retry_after` in
/// the body and a `Retry-After` header.
#[tokio::test]
async fn the_rate_limit_answers_429_with_retry_after() {
    let limits = LimitSettings {
        publish_per_second: 1,
        publish_burst: 1,
        ..LimitSettings::default()
    };
    let storage = FaultyStorage::new(Arc::new(MemoryStorage::new()));
    let (addr, _, token) = start(storage, |s| {
        s.with_rate_limiters(RateLimiters::from_settings(&limits))
    })
    .await;
    let body = serde_json::json!({"topic": "news/today", "payload": "hi"});
    assert_eq!(publish(addr, &token, body.clone()).await.status, 200);
    let limited = publish(addr, &token, body).await;
    assert_eq!(limited.status, 429, "{}", limited.body);
    assert_eq!(limited.body["code"], "rate_limited");
    assert!(limited.body["retry_after"].as_u64().is_some_and(|s| s >= 1));
    assert!(
        limited.headers.contains("retry-after: "),
        "{}",
        limited.headers
    );
}

/// Checks that a publish storage can't take gets 503 with `storage_unavailable`.
#[tokio::test]
async fn a_storage_failure_answers_503() {
    let storage = FaultyStorage::new(Arc::new(MemoryStorage::new()));
    let (addr, _, token) = start(storage.clone(), |s| s).await;
    storage.set_failing(true);
    let reply = publish(
        addr,
        &token,
        serde_json::json!({"topic": "news/today", "payload": "hi"}),
    )
    .await;
    assert_eq!(reply.status, 503, "{}", reply.body);
    assert_eq!(reply.body["code"], "storage_unavailable");
}

/// Checks that other methods get 405 with `Allow: POST` and other paths 404.
#[tokio::test]
async fn other_methods_and_paths_are_refused() {
    let (addr, _, token) = start_default().await;
    let bearer = format!("Bearer {token}");
    let get = send(addr, "GET", "/v1/publish", Some(&bearer), "").await;
    assert_eq!(get.status, 405);
    assert!(get.headers.contains("allow: post"), "{}", get.headers);
    assert_eq!(
        send(addr, "POST", "/v1/other", Some(&bearer), "{}")
            .await
            .status,
        404
    );
}

/// Checks that a backend's token publishes only where it grants, and that
/// its grants aren't kept for the user's connections.
#[tokio::test]
async fn a_backend_token_publishes_within_its_grants_without_keeping_them() {
    let backend = Backend::new();
    let issuer = backend.issuer.clone();
    let storage = FaultyStorage::new(Arc::new(MemoryStorage::new()));
    let (addr, auth, _) = start(storage, move |s| s.with_issuers(vec![issuer], 600)).await;
    let token = backend.token("user-42", 300, serde_json::json!({"publish": ["chat/#"]}));
    let allowed = publish(
        addr,
        &token,
        serde_json::json!({"topic": "chat/room", "payload": "hi"}),
    )
    .await;
    assert_eq!(allowed.status, 200, "{}", allowed.body);
    let refused = publish(
        addr,
        &token,
        serde_json::json!({"topic": "news/today", "payload": "hi"}),
    )
    .await;
    assert_eq!(refused.status, 403, "{}", refused.body);
    assert!(!auth.can_publish("myapp:user-42", "chat/room").await);
}
