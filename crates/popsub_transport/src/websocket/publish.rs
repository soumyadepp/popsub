//! The checks a publish passes before it reaches the broker, kept apart from
//! the WebSocket session so another way in can run the same ones.
//!
//! `Server::check_publish` runs them in order: the request's shape (topic,
//! payload size, QoS, encoding and `message_id`), the topic permission, the
//! topic limit, then the rate limit, so a malformed or refused publish
//! doesn't spend the user's allowance. A WebSocket connection passes its
//! `PublishMemory`, which keeps the last topic it was allowed to publish to
//! and the last topic it found to exist, so a connection publishing to one
//! topic doesn't read its account or take the topic counts' lock for every
//! message. A caller with no connection to remember for passes `None`, and
//! then the account and the topic counts are read on every call.

use std::sync::{Mutex, PoisonError};

use popsub_auth::{IssuedIdentity, PermissionChecker};
use popsub_protocol::{Encoding, ErrorCode};
use popsub_ratelimit::RateLimiter;
use popsub_storage::{NewRecord, PayloadEncoding};
use popsub_utils::pii::pii;
use tracing::warn;

use super::{Server, invalid_topic_message, valid_topic};

/// The longest `message_id` a publisher may choose, in characters.
const MAX_MESSAGE_ID_CHARS: usize = 128;

/// The fields of a `publish` request.
pub(crate) struct PublishRequest {
    /// The topic to publish to.
    pub(crate) topic: String,
    /// The message body.
    pub(crate) payload: String,
    /// How the payload encodes the message's bytes, if it isn't the text itself.
    pub(crate) encoding: Option<Encoding>,
    /// The publisher's idempotency key.
    pub(crate) message_id: Option<String>,
    /// The delivery level, 0 or 1. Defaults to 0.
    pub(crate) qos: Option<u8>,
}

/// Who is publishing, and where their topic permissions come from.
#[derive(Clone, Copy)]
pub(crate) enum Publisher<'a> {
    /// An account in the user store, or an issued user whose grants were
    /// kept when their connection signed in. `AuthService::can_publish`
    /// decides.
    Account(&'a str),
    /// A user an application backend's token names, checked against that
    /// token's grants alone. The grants aren't kept, so a request can't
    /// change what the same user's connections may do.
    Token(&'a IssuedIdentity),
}

impl Publisher<'_> {
    /// The username the publish is stored and rate limited under.
    ///
    /// Returns:
    ///     The account's username, or `<issuer>:<sub>` for a token.
    pub(crate) fn username(&self) -> &str {
        match self {
            Publisher::Account(username) => username,
            Publisher::Token(identity) => &identity.username,
        }
    }
}

/// A publish that passed every check, ready for the broker.
pub(crate) struct AcceptedPublish {
    /// The topic to publish to.
    pub(crate) topic: String,
    /// The record to store. Its publish time is 0; the broker sets it.
    pub(crate) record: NewRecord,
}

/// Why a publish was refused, in the form the client is told.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Refusal {
    /// What went wrong, for programs.
    pub(crate) code: ErrorCode,
    /// What went wrong, for people.
    pub(crate) message: String,
    /// Seconds to wait before trying again, for the rate limit.
    pub(crate) retry_after: Option<u64>,
}

impl Refusal {
    /// Builds a refusal with no `retry_after`.
    ///
    /// Args:
    ///     code: What went wrong, for programs.
    ///     message: What went wrong, for people.
    ///
    /// Returns:
    ///     The refusal.
    fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            retry_after: None,
        }
    }
}

/// What one connection remembers between its publishes, so repeated
/// publishes to one topic skip the account read and the topic counts.
#[derive(Debug, Default)]
pub(crate) struct PublishMemory {
    /// The last topic this connection was allowed to publish to, and the
    /// user store's revision at the time.
    pub(super) grant: Option<(u64, String)>,
    /// The last topic this connection found to exist, or created, under the
    /// topic limit. Topics are never deleted, so it never goes stale.
    pub(super) claimed_topic: Option<String>,
}

/// Locks a connection's publish memory, recovering it if a holder panicked.
///
/// Args:
///     memory: The memory.
///
/// Returns:
///     The guard.
pub(super) fn remember(memory: &Mutex<PublishMemory>) -> std::sync::MutexGuard<'_, PublishMemory> {
    memory.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Server {
    /// Checks a publish and turns it into the record the broker stores.
    ///
    /// The topic name, payload size, QoS, encoding and `message_id` are
    /// checked first (`invalid_topic`, `payload_too_large`, `bad_request`),
    /// then the topic permission (`not_authorized`), then the topic limit
    /// (`topic_limit_reached`, or `storage_unavailable` when the counts
    /// can't be read), then the rate limit (`rate_limited` with
    /// `retry_after`). Only a publish that gets past every other check takes
    /// a token from the user's allowance. Refusals other than the request's
    /// shape are logged.
    ///
    /// Args:
    ///     client_id: The caller's id, for the logs.
    ///     publisher: Who is publishing, and where their permissions come from.
    ///     request: The publish.
    ///     memory: The publishing connection's memory, or `None` to read the
    ///         account and the topic counts every time.
    ///
    /// Returns:
    ///     The topic and the record to hand to the broker.
    ///
    /// Raises:
    ///     Refusal: When any check fails, with the code and text to send.
    pub(crate) async fn check_publish(
        &self,
        client_id: &str,
        publisher: Publisher<'_>,
        request: PublishRequest,
        memory: Option<&Mutex<PublishMemory>>,
    ) -> std::result::Result<AcceptedPublish, Refusal> {
        let username = publisher.username();
        let PublishRequest {
            topic,
            payload,
            encoding,
            message_id,
            qos,
        } = request;
        if !valid_topic(&topic) {
            return Err(Refusal::new(
                ErrorCode::InvalidTopic,
                invalid_topic_message(),
            ));
        }
        if payload.len() > self.max_payload_bytes {
            return Err(Refusal::new(
                ErrorCode::PayloadTooLarge,
                format!(
                    "the payload is {} bytes, the limit is {}",
                    payload.len(),
                    self.max_payload_bytes
                ),
            ));
        }
        if qos.is_some_and(|qos| qos > 1) {
            return Err(Refusal::new(ErrorCode::BadRequest, "qos must be 0 or 1"));
        }
        if encoding.is_some_and(|encoding| !encoding.accepts(&payload)) {
            return Err(Refusal::new(
                ErrorCode::BadRequest,
                "the payload isn't valid base64",
            ));
        }
        if message_id
            .as_deref()
            .is_some_and(|m| m.is_empty() || m.chars().count() > MAX_MESSAGE_ID_CHARS)
        {
            return Err(Refusal::new(
                ErrorCode::BadRequest,
                format!("message_id must be 1 to {MAX_MESSAGE_ID_CHARS} characters"),
            ));
        }
        if !self.may_publish(publisher, &topic, memory).await {
            warn!(client_id = %client_id, username = %pii(username), topic, "publish denied");
            return Err(Refusal::new(
                ErrorCode::NotAuthorized,
                format!("not authorized to publish to '{topic}'"),
            ));
        }
        if let Err(refusal) = self.may_create(client_id, username, &topic, memory).await {
            warn!(client_id = %client_id, username = %pii(username), topic, code = refusal.code.as_str(), "publish refused by the topic limit");
            return Err(refusal);
        }
        let limiter = &self.limiters.message_limiter;
        if !limiter.try_acquire(username) {
            let retry_after = limiter.retry_after(username).unwrap_or(1);
            warn!(client_id = %client_id, username = %pii(username), retry_after, "message rate limited");
            return Err(Refusal {
                code: ErrorCode::RateLimited,
                message: "too many messages".to_string(),
                retry_after: Some(retry_after),
            });
        }
        let record = NewRecord {
            message_id: message_id.unwrap_or_default(),
            publisher: username.to_string(),
            payload,
            encoding: encoding.map(|encoding| match encoding {
                Encoding::Base64 => PayloadEncoding::Base64,
            }),
            qos: qos.unwrap_or(0),
            published_at_ms: 0,
        };
        Ok(AcceptedPublish { topic, record })
    }

    /// Decides whether a user may publish to a topic.
    ///
    /// A token's grants are read from the token, never remembered. For an
    /// account, with a connection's memory, the account is read the first time, and
    /// again whenever the topic differs from the last one allowed or any
    /// account has changed since (`AuthService::users_revision`). So a
    /// connection publishing to one topic doesn't read its account for every
    /// message, and a revoked grant or a disabled account still refuses the
    /// next publish. Refusals are never remembered. With no memory, or a
    /// user store that has no revision, the account is read every time.
    ///
    /// The revision is read before the account, so an answer worked out
    /// while an account was changing is kept under the old revision and
    /// checked again next time.
    ///
    /// Args:
    ///     publisher: Who is publishing.
    ///     topic: The topic to publish to.
    ///     memory: The publishing connection's memory, if it has one.
    ///
    /// Returns:
    ///     True when the publish is allowed.
    async fn may_publish(
        &self,
        publisher: Publisher<'_>,
        topic: &str,
        memory: Option<&Mutex<PublishMemory>>,
    ) -> bool {
        let username = match publisher {
            Publisher::Token(identity) => {
                return PermissionChecker::can_publish(&identity.permissions, topic);
            }
            Publisher::Account(username) => username,
        };
        let revision = self.auth.users_revision();
        if let Some(memory) = memory
            && let Some(revision) = revision
            && remember(memory)
                .grant
                .as_ref()
                .is_some_and(|(at, allowed)| *at == revision && allowed == topic)
        {
            return true;
        }
        let allowed = self.auth.can_publish(username, topic).await;
        if allowed
            && let Some(memory) = memory
            && let Some(revision) = revision
        {
            remember(memory).grant = Some((revision, topic.to_string()));
        }
        allowed
    }
}
