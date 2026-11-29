//! HTTP publish: `POST /v1/publish` on its own listener, for callers that
//! publish one message at a time without holding a WebSocket open, such as
//! serverless functions and scheduled jobs.
//!
//! A request carries a Bearer token, either one PopSub issued at `login` or
//! one an application backend signed (`[[server.issuers]]`), and a JSON body
//! with the same fields as a WebSocket `publish`. It runs the same checks
//! (`Server::check_publish`), with no per-connection memory, so every request
//! reads the account and the topic counts. The reply comes once the record is
//! stored at the configured durability: 200 with its `message_id` and `seq`,
//! or an error with the protocol's `ErrorCode` and an HTTP status for it.
//!
//! The listener speaks HTTP/1.1, over TLS when the server has a certificate.
//! There is one route and no batch publish. Username and password aren't
//! accepted per request: an Argon2id hash per request would hand anyone a
//! cheap way to burn the server's CPU.

use std::convert::Infallible;
use std::net::SocketAddr;
use std::time::Duration;

use bytes::Bytes;
use http_body_util::{BodyExt, Full, Limited};
use hyper::body::Incoming;
use hyper::header::{
    ALLOW, AUTHORIZATION, CACHE_CONTROL, CONTENT_TYPE, HeaderMap, HeaderValue, RETRY_AFTER,
    WWW_AUTHENTICATE,
};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::{TokioIo, TokioTimer};
use popsub_auth::IssuedIdentity;
use popsub_protocol::{Encoding, ErrorCode};
use popsub_utils::metrics::{attr, metrics};
use popsub_utils::pii::pii;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpListener;
use tracing::{debug, error, info, warn};

use crate::websocket::publish::{PublishRequest, Publisher, Refusal};
use crate::websocket::{FRAME_OVERHEAD_BYTES, Server};

/// The one route.
pub const PUBLISH_PATH: &str = "/v1/publish";

/// The id HTTP requests log under, where a WebSocket logs its connection id.
const CLIENT_ID: &str = "http";

/// How long a client has to send a request's headers, and how long a
/// kept-alive connection may sit idle before its next request.
const HEADER_TIMEOUT: Duration = Duration::from_secs(10);

/// How long a client has to finish the TLS handshake.
const TLS_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

/// How long the accept loop waits after a failed `accept`.
const ACCEPT_BACKOFF: Duration = Duration::from_millis(100);

/// The body of a publish request.
#[derive(serde::Deserialize)]
struct PublishBody {
    /// The topic to publish to.
    topic: String,
    /// The message body.
    payload: String,
    /// How the payload encodes the message's bytes, if it isn't the text itself.
    #[serde(default)]
    encoding: Option<Encoding>,
    /// The publisher's idempotency key. A retry with the same one gets the
    /// original `seq` back.
    #[serde(default)]
    message_id: Option<String>,
    /// The delivery level to subscribers, 0 or 1. Defaults to 0. The
    /// response waits for storage either way.
    #[serde(default)]
    qos: Option<u8>,
}

/// Who a request's token names.
enum Caller {
    /// A PopSub account.
    Account(String),
    /// A user an application backend's token names, with its grants.
    Token(IssuedIdentity),
}

/// The HTTP publish endpoint. Cloning shares the server.
#[derive(Clone)]
pub struct HttpPublish {
    /// The server whose broker, users and limits requests go through.
    server: Server,
}

impl HttpPublish {
    /// Builds the endpoint for a server.
    ///
    /// Args:
    ///     server: The configured server, after `with_rate_limiters`,
    ///         `with_issuers`, `with_tls` and the rest, so requests get the
    ///         same limits, issuers and certificate as WebSocket clients.
    ///
    /// Returns:
    ///     The endpoint, ready to `serve`.
    pub fn new(server: Server) -> Self {
        Self { server }
    }

    /// Serves `POST /v1/publish` on a bound listener until the future is dropped.
    ///
    /// Each connection does the TLS handshake first when the server has a
    /// certificate, within `TLS_HANDSHAKE_TIMEOUT`, and must send each
    /// request's headers within `HEADER_TIMEOUT`. A failed `accept` is
    /// logged and retried after `ACCEPT_BACKOFF`.
    ///
    /// Args:
    ///     listener: The bound listener.
    pub async fn serve(self, listener: TcpListener) {
        if let Ok(addr) = listener.local_addr() {
            let scheme = if self.server.tls.is_some() {
                "https"
            } else {
                "http"
            };
            info!("HTTP publish on {scheme}://{addr}{PUBLISH_PATH}");
        }
        loop {
            let (stream, peer) = match listener.accept().await {
                Ok(accepted) => accepted,
                Err(e) => {
                    warn!(%e, "accepting an HTTP connection failed");
                    tokio::time::sleep(ACCEPT_BACKOFF).await;
                    continue;
                }
            };
            let endpoint = self.clone();
            tokio::spawn(async move {
                let Some(tls) = endpoint.server.tls.clone() else {
                    endpoint.serve_connection(stream, peer).await;
                    return;
                };
                match tokio::time::timeout(TLS_HANDSHAKE_TIMEOUT, tls.acceptor().accept(stream))
                    .await
                {
                    Ok(Ok(stream)) => endpoint.serve_connection(stream, peer).await,
                    Ok(Err(e)) => debug!(peer = %pii(peer), %e, "HTTP TLS handshake failed"),
                    Err(_) => debug!(peer = %pii(peer), "HTTP TLS handshake timed out"),
                }
            });
        }
    }

    /// Answers requests on one connection until the client closes it.
    ///
    /// Args:
    ///     stream: The connection, after TLS if the server has it.
    ///     peer: The connection's remote address, for the logs.
    async fn serve_connection<S>(self, stream: S, peer: SocketAddr)
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        let service = service_fn(move |request: Request<Incoming>| {
            let endpoint = self.clone();
            async move { Ok::<_, Infallible>(endpoint.respond(request).await) }
        });
        let connection = http1::Builder::new()
            .timer(TokioTimer::new())
            .header_read_timeout(HEADER_TIMEOUT)
            .serve_connection(TokioIo::new(stream), service);
        if let Err(e) = connection.await {
            debug!(peer = %pii(peer), %e, "HTTP connection ended with an error");
        }
    }

    /// Answers one request.
    ///
    /// Args:
    ///     request: The request.
    ///
    /// Returns:
    ///     The response: 200 with the stored record's `message_id` and `seq`,
    ///     404 for another path, 405 for another method, or an error status
    ///     with a JSON `code` and `message`.
    async fn respond(&self, request: Request<Incoming>) -> Response<Full<Bytes>> {
        if request.uri().path() != PUBLISH_PATH {
            return json(
                StatusCode::NOT_FOUND,
                serde_json::json!({"code": "not_found", "message": "the only route is POST /v1/publish"}),
            );
        }
        if request.method() != Method::POST {
            let mut response = json(
                StatusCode::METHOD_NOT_ALLOWED,
                serde_json::json!({"code": "method_not_allowed", "message": "use POST"}),
            );
            response
                .headers_mut()
                .insert(ALLOW, HeaderValue::from_static("POST"));
            return response;
        }
        match self.publish(request).await {
            Ok((message_id, seq)) => json(
                StatusCode::OK,
                serde_json::json!({"message_id": message_id, "seq": seq}),
            ),
            Err(refusal) => refused(refusal),
        }
    }

    /// Authenticates a publish request, checks it and waits for it to be stored.
    ///
    /// The token is checked before the body is read, so a request without a
    /// valid one costs no more than its headers.
    ///
    /// Args:
    ///     request: The request.
    ///
    /// Returns:
    ///     The stored record's `message_id` and `seq`. A retried
    ///     `message_id` gets the original `seq`.
    ///
    /// Raises:
    ///     Refusal: `auth_failed` for a missing or invalid token,
    ///         `payload_too_large` for a body over the limit, `bad_request`
    ///         for a body that isn't a publish, anything
    ///         `Server::check_publish` refuses with, `storage_unavailable`
    ///         when the record couldn't be stored, or `internal` when the
    ///         user store fails.
    async fn publish(&self, request: Request<Incoming>) -> Result<(String, u64), Refusal> {
        let caller = self.authenticate(request.headers()).await?;
        let limit = self.server.max_payload_bytes * 2 + FRAME_OVERHEAD_BYTES;
        let bytes = match Limited::new(request.into_body(), limit).collect().await {
            Ok(collected) => collected.to_bytes(),
            Err(e) if e.is::<http_body_util::LengthLimitError>() => {
                return Err(refusal(
                    ErrorCode::PayloadTooLarge,
                    format!("the request body is over {limit} bytes"),
                ));
            }
            Err(e) => {
                debug!(%e, "reading an HTTP request body failed");
                return Err(refusal(
                    ErrorCode::BadRequest,
                    "the request body couldn't be read",
                ));
            }
        };
        let body: PublishBody = serde_json::from_slice(&bytes).map_err(|e| {
            refusal(
                ErrorCode::BadRequest,
                format!("the body isn't a publish: {e}"),
            )
        })?;
        let request = PublishRequest {
            topic: body.topic,
            payload: body.payload,
            encoding: body.encoding,
            message_id: body.message_id,
            qos: body.qos,
        };
        let publisher = match &caller {
            Caller::Account(username) => Publisher::Account(username),
            Caller::Token(identity) => Publisher::Token(identity),
        };
        let accepted = self
            .server
            .check_publish(CLIENT_ID, publisher, request, None)
            .await?;
        match self
            .server
            .broker
            .publish(&accepted.topic, accepted.record)
            .await
        {
            Ok(published) => Ok((published.message_id, published.seq)),
            Err(e) => {
                error!(client_id = %CLIENT_ID, topic = accepted.topic, %e, "an HTTP publish couldn't be stored");
                Err(refusal(
                    ErrorCode::StorageUnavailable,
                    "the message couldn't be stored; try again",
                ))
            }
        }
    }

    /// Works out who a request's Bearer token names.
    ///
    /// PopSub's own token is tried first, then the configured issuers'. A
    /// PopSub token must name an enabled account and carry the account's
    /// current token version, so a password change cancels it here as it
    /// does on a WebSocket.
    ///
    /// Args:
    ///     headers: The request's headers.
    ///
    /// Returns:
    ///     The account, or the issued user and their token's grants.
    ///
    /// Raises:
    ///     Refusal: `auth_failed` when there is no Bearer token, it isn't
    ///         valid, or its account is disabled, deleted or had its password
    ///         changed; `internal` when the user store fails.
    async fn authenticate(&self, headers: &HeaderMap) -> Result<Caller, Refusal> {
        let Some(token) = bearer_token(headers) else {
            return Err(refusal(
                ErrorCode::AuthFailed,
                "send the token as 'Authorization: Bearer <token>'",
            ));
        };
        let auth = &self.server.auth;
        let claims = match auth.validate_token(token) {
            Ok(claims) => claims,
            Err(local) => {
                return match auth.verify_issued(token) {
                    Ok(identity) => Ok(Caller::Token(identity)),
                    Err(issued) => {
                        warn!(
                            client_id = %CLIENT_ID,
                            error = local.kind(),
                            issued_error = issued.kind(),
                            "HTTP authentication failed"
                        );
                        Err(refusal(ErrorCode::AuthFailed, "authentication failed"))
                    }
                };
            }
        };
        match auth.get_user(&claims.sub).await {
            Ok(Some(user)) if user.enabled && user.token_version == claims.ver => {
                Ok(Caller::Account(claims.sub))
            }
            Ok(Some(user)) if user.enabled => {
                warn!(client_id = %CLIENT_ID, username = %pii(&claims.sub), "HTTP token issued before a password change");
                Err(refusal(
                    ErrorCode::AuthFailed,
                    "this token was cancelled by a password change; log in again",
                ))
            }
            Ok(_) => {
                warn!(client_id = %CLIENT_ID, username = %pii(&claims.sub), "HTTP token for a disabled or deleted account");
                Err(refusal(
                    ErrorCode::AuthFailed,
                    "this account is disabled or no longer exists",
                ))
            }
            Err(e) => {
                warn!(
                    client_id = %CLIENT_ID,
                    error = e.kind(),
                    "looking up an HTTP token's account failed"
                );
                Err(refusal(ErrorCode::Internal, "the user store failed"))
            }
        }
    }
}

/// Reads the token from an `Authorization: Bearer <token>` header.
///
/// The scheme is matched without regard to case, as RFC 9110 says.
///
/// Args:
///     headers: The request's headers.
///
/// Returns:
///     The token, or `None` when the header is missing, isn't text, uses
///     another scheme or has no token.
fn bearer_token(headers: &HeaderMap) -> Option<&str> {
    let value = headers.get(AUTHORIZATION)?.to_str().ok()?;
    let (scheme, token) = value.split_once(' ')?;
    let token = token.trim();
    (scheme.eq_ignore_ascii_case("bearer") && !token.is_empty()).then_some(token)
}

/// Builds a refusal with no `retry_after`.
///
/// Args:
///     code: What went wrong, for programs.
///     message: What went wrong, for people.
///
/// Returns:
///     The refusal.
fn refusal(code: ErrorCode, message: impl Into<String>) -> Refusal {
    Refusal {
        code,
        message: message.into(),
        retry_after: None,
    }
}

/// The HTTP status a refusal is sent with.
///
/// Args:
///     code: The refusal's code.
///
/// Returns:
///     400 for a malformed request, 401 for authentication, 403 for a
///     permission or the topic limit, 413 for size, 429 for the rate limit,
///     503 for storage, and 500 for anything else.
pub fn status_for(code: ErrorCode) -> StatusCode {
    match code {
        ErrorCode::BadRequest | ErrorCode::InvalidTopic => StatusCode::BAD_REQUEST,
        ErrorCode::AuthFailed | ErrorCode::Unauthenticated => StatusCode::UNAUTHORIZED,
        ErrorCode::NotAuthorized | ErrorCode::TopicLimitReached | ErrorCode::Forbidden => {
            StatusCode::FORBIDDEN
        }
        ErrorCode::PayloadTooLarge => StatusCode::PAYLOAD_TOO_LARGE,
        ErrorCode::RateLimited => StatusCode::TOO_MANY_REQUESTS,
        ErrorCode::StorageUnavailable => StatusCode::SERVICE_UNAVAILABLE,
        _ => StatusCode::INTERNAL_SERVER_ERROR,
    }
}

/// Builds the response for a refused publish and counts the error.
///
/// The body is `{"code", "message"}`, plus `retry_after` when there is one,
/// which also goes in a `Retry-After` header. A 401 carries
/// `WWW-Authenticate: Bearer`.
///
/// Args:
///     refusal: Why the publish was refused.
///
/// Returns:
///     The response.
fn refused(refusal: Refusal) -> Response<Full<Bytes>> {
    metrics()
        .errors
        .add(1, &attr("code", refusal.code.as_str()));
    let status = status_for(refusal.code);
    let mut body = serde_json::json!({"code": refusal.code.as_str(), "message": refusal.message});
    if let Some(retry_after) = refusal.retry_after {
        body["retry_after"] = retry_after.into();
    }
    let mut response = json(status, body);
    let headers = response.headers_mut();
    if let Some(retry_after) = refusal.retry_after {
        headers.insert(RETRY_AFTER, HeaderValue::from(retry_after));
    }
    if status == StatusCode::UNAUTHORIZED {
        headers.insert(WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
    }
    response
}

/// Builds a JSON response that caches nowhere.
///
/// Args:
///     status: The status code.
///     body: The body.
///
/// Returns:
///     The response.
fn json(status: StatusCode, body: serde_json::Value) -> Response<Full<Bytes>> {
    let mut response = Response::new(Full::new(Bytes::from(body.to_string())));
    *response.status_mut() = status;
    let headers = response.headers_mut();
    headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    headers.insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}
