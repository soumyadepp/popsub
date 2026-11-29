//! `SharedBroker`, the one handle every task uses to reach the broker and
//! the topic logs.
//!
//! The broker itself is a plain synchronous struct behind a read-write lock.
//! Only `with` (and, inside this crate, `BrokerCell::with`, `read` and
//! `read_fair`) locks it, by running a closure under the lock, so no caller
//! can hold it across an await point and the poisoning policy lives in one
//! place.
//!
//! Publishing, subscribing and anything that moves a stored cursor touch
//! storage, so they are `async`. Publishes, subscribes and catch-ups go
//! through the topic's writer task (see `writer`), which is started the
//! first time a topic is used. The writers hold the broker and the storage
//! but not this handle, so they stop once every `SharedBroker` clone is
//! dropped.
//!
//! Durable sessions are keyed in the subscription store by `session_key`,
//! which combines the username with the client's session id, so one user
//! can never attach to another user's session.

use crate::engine::{BrokerStats, RetryOutcome};
use crate::health::StorageHealth;
use popsub_connection::Outbox;
use popsub_protocol::TopicInfo;
use std::collections::HashMap;
use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use popsub_storage::{
    BackupSummary, Durability, NewRecord, Result as StorageResult, Retention, Storage,
    StorageError, Subscription,
};
use tokio::sync::{mpsc, oneshot};
use tracing::{error, info, warn};

use crate::engine::Broker;
use crate::quota::{TopicClaim, TopicOwners};
use crate::sink::{ClientReply, PublishReply, PublishSink};
use crate::writer::{Command, Published, SubscribeOutcome, TopicWriter};
use popsub_protocol::{CloseCode, RequestId, StartFrom};

/// How often `run_retry_loop` looks for overdue QoS 1 records.
pub const RETRY_INTERVAL: Duration = Duration::from_secs(1);

/// How often `run_retention_loop` trims every topic, so topics nobody
/// publishes to still lose records past their age limit.
pub const RETENTION_INTERVAL: Duration = Duration::from_secs(60);

/// How often `run_session_expiry_loop` touches connected sessions and
/// removes expired ones.
pub const SESSION_EXPIRY_INTERVAL: Duration = Duration::from_secs(60);

/// Builds the subscription store key for a user's durable session.
///
/// The username's length goes first, so no username and session id pair
/// can produce the same key as another, whatever characters they contain.
///
/// Args:
///     username: The authenticated user.
///     session_id: The id the client chose.
///
/// Returns:
///     The key.
pub fn session_key(username: &str, session_id: &str) -> String {
    format!("{}:{username}:{session_id}", username.len())
}

/// The current time in milliseconds since the Unix epoch.
///
/// Returns:
///     The time.
fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

/// How firmly appends are stored, how much history each topic keeps, and
/// how long durable sessions last.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LogSettings {
    /// The durability every append is stored at.
    pub durability: Durability,
    /// The limits applied after each append and by the retention loop.
    pub retention: Retention,
    /// How long a durable session is kept after its last connection.
    pub session_expiry: Duration,
}

/// The broker behind its read-write lock, the only way any code locks it.
///
/// `with` takes the lock exclusively, for changes to the broker's maps:
/// clients, patterns, adding and removing subscriptions, and the retry pass.
/// `read` takes it shared, for the work on one topic that is most of the
/// traffic: delivery, catch-up and acknowledgements. Under `read` each topic
/// is behind its own mutex (`engine::TopicCell`), so writers for different
/// topics deliver at the same time instead of queueing for one lock.
///
/// The lock is `parking_lot`'s, for two reasons. It can hand the lock
/// straight to a waiting thread (`read_fair`), which a writer fanning out to
/// many subscribers needs so that a waiting `with` isn't kept waiting for a
/// whole batch. And it has no poisoning: if a holder panics the lock is
/// released as the panic unwinds, and the next caller carries on with the
/// broker's state. Every broker operation leaves its maps usable, even when
/// interrupted.
#[derive(Clone, Debug)]
pub(crate) struct BrokerCell(
    /// The broker and the lock that guards it.
    Arc<parking_lot::RwLock<Broker>>,
);

impl BrokerCell {
    /// Puts a broker behind its lock.
    ///
    /// Args:
    ///     broker: The broker to guard.
    ///
    /// Returns:
    ///     The cell.
    pub(crate) fn new(broker: Broker) -> Self {
        Self(Arc::new(parking_lot::RwLock::new(broker)))
    }

    /// Runs `f` with exclusive access to the broker and returns its result.
    ///
    /// Args:
    ///     f: The work to do while holding the lock. It must not block.
    ///
    /// Returns:
    ///     Whatever `f` returns.
    pub(crate) fn with<R>(&self, f: impl FnOnce(&mut Broker) -> R) -> R {
        let mut guard = self.0.write();
        f(&mut guard)
    }

    /// Runs `f` with shared access to the broker and returns its result.
    ///
    /// Other `read` callers run at the same time; each `Broker` method that
    /// takes `&self` locks the one topic it works on.
    ///
    /// Args:
    ///     f: The work to do while holding the lock. It must not block.
    ///
    /// Returns:
    ///     Whatever `f` returns.
    pub(crate) fn read<R>(&self, f: impl FnOnce(&Broker) -> R) -> R {
        let guard = self.0.read();
        f(&guard)
    }

    /// Runs `f` like `read`, and hands the lock straight to a waiting thread if `f` held it long.
    ///
    /// An ordinary unlock lets the thread that just released the lock take
    /// it again before a waiter wakes up. A writer delivering a batch to a
    /// large topic would do exactly that, record after record, and a `with`
    /// waiting to register a connection, or an acknowledgement waiting for
    /// the topic, would wait for the whole batch. Handing the lock over
    /// bounds their wait to one hold.
    ///
    /// A hand-off costs a switch to the waiting thread, so it is only done
    /// when `f` held the lock for at least `FAIR_AFTER`.
    ///
    /// Args:
    ///     f: The work to do while holding the lock. It must not block.
    ///
    /// Returns:
    ///     Whatever `f` returns.
    pub(crate) fn read_fair<R>(&self, f: impl FnOnce(&Broker) -> R) -> R {
        let guard = self.0.read();
        let started = std::time::Instant::now();
        let result = f(&guard);
        if started.elapsed() >= FAIR_AFTER {
            parking_lot::RwLockReadGuard::unlock_fair(guard);
        }
        result
    }
}

/// How long one hold of the broker lock may last before the lock is handed
/// directly to a waiting thread instead of being released for anyone to take.
const FAIR_AFTER: Duration = Duration::from_micros(20);

/// The queues of the topic writers started so far, by topic.
pub(crate) type Writers = HashMap<String, mpsc::UnboundedSender<Command>>;

/// A cloneable handle to the broker, the storage and the topic writers.
///
/// Cloning is cheap and every clone refers to the same broker.
#[derive(Clone)]
pub struct SharedBroker {
    /// The broker behind the only lock that guards it.
    broker: BrokerCell,
    /// Where topic logs live.
    storage: Arc<dyn Storage>,
    /// Durability and retention for every topic.
    log: LogSettings,
    /// One writer queue per topic used so far.
    writers: Arc<Mutex<Writers>>,
    /// The outcomes of recent appends, for readiness.
    health: Arc<StorageHealth>,
    /// Retention for particular topics: the first pattern a topic matches
    /// applies; topics matching none use `log.retention`.
    topic_retention: Arc<Vec<(String, Retention)>>,
    /// Decides whether a user may read a topic, when a new topic is about
    /// to be joined through a wildcard subscription. Unset allows everyone.
    authorizer: Arc<std::sync::OnceLock<Authorizer>>,
    /// The runtime topic writers run on, when they have their own.
    writer_runtime: Option<tokio::runtime::Handle>,
    /// Who created each topic and how many each account created, loaded
    /// from storage on first use.
    owners: Arc<tokio::sync::OnceCell<Mutex<TopicOwners>>>,
}

/// Decides whether a user (first argument) may subscribe to a topic (second).
pub type Authorizer = Arc<
    dyn Fn(String, String) -> std::pin::Pin<Box<dyn std::future::Future<Output = bool> + Send>>
        + Send
        + Sync,
>;

impl fmt::Debug for SharedBroker {
    /// Shows the log settings and the storage's capabilities; the broker's
    /// own state is left out because printing it would need the lock.
    ///
    /// Args:
    ///     f: The formatter.
    ///
    /// Raises:
    ///     fmt::Error: When the formatter fails.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SharedBroker")
            .field("log", &self.log)
            .field("capabilities", &self.storage.capabilities())
            .finish_non_exhaustive()
    }
}

impl SharedBroker {
    /// Wraps a broker and a storage backend so they can be shared between tasks.
    ///
    /// Args:
    ///     broker: The broker to share.
    ///     storage: Where topic logs live.
    ///     log: Durability and retention for every topic.
    ///
    /// Returns:
    ///     A handle to the broker.
    ///
    /// Raises:
    ///     StorageError::Unsupported: When the backend can't provide the
    ///         requested durability. This is refused rather than downgraded.
    pub fn new(broker: Broker, storage: Arc<dyn Storage>, log: LogSettings) -> StorageResult<Self> {
        storage.capabilities().check(log.durability)?;
        Ok(Self {
            broker: BrokerCell::new(broker),
            storage,
            log,
            writers: Arc::new(Mutex::new(HashMap::new())),
            health: Arc::new(StorageHealth::default()),
            topic_retention: Arc::new(Vec::new()),
            authorizer: Arc::new(std::sync::OnceLock::new()),
            writer_runtime: None,
            owners: Arc::new(tokio::sync::OnceCell::new()),
        })
    }

    /// Sets who may read which topic, asked before a wildcard subscription
    /// joins a newly created topic. Only the first call takes effect.
    ///
    /// Args:
    ///     authorizer: The check.
    pub fn set_authorizer(&self, authorizer: Authorizer) {
        let _ = self.authorizer.set(authorizer);
    }

    /// The names of every topic that has a log.
    ///
    /// Returns:
    ///     The topic names, sorted.
    ///
    /// Raises:
    ///     StorageError::Unavailable: When the logs can't be listed.
    pub async fn topic_names(&self) -> StorageResult<Vec<String>> {
        self.storage.topics().await
    }

    /// Subscribes a client to a topic because one of its wildcard
    /// subscriptions matches it. The client gets a `subscribed` frame with
    /// no id for the topic.
    ///
    /// When the client's durable session has a stored cursor for the topic
    /// that isn't attached (the client authenticated with `hold_resumed`),
    /// the subscription starts one past that cursor whatever `from` says, so
    /// a pattern never skips what the session was keeping.
    ///
    /// Args:
    ///     topic: The topic.
    ///     client_id: The client.
    ///     from: Where replay starts when the session has no cursor for it.
    ///
    /// Returns:
    ///     What was replayed and whether the subscription was added.
    ///
    /// Raises:
    ///     StorageError::Unavailable: When the log or the subscription store
    ///         can't be reached.
    ///     StorageError::Corrupt: When a stored record fails its checks.
    pub async fn join(
        &self,
        topic: &str,
        client_id: &str,
        from: StartFrom,
    ) -> StorageResult<SubscribeOutcome> {
        let from = match self.resume_point(topic, client_id).await? {
            StartFrom::Seq(kept) => StartFrom::Seq(kept),
            _ => from,
        };
        let outcome = self.subscribe_inner(topic, client_id, from, None).await?;
        self.with(|broker| broker.mark_joined(&client_id.to_string(), topic));
        Ok(outcome)
    }

    /// Joins a topic that just got its first record for every client with a
    /// matching wildcard subscription that may read it, from that first record.
    ///
    /// Args:
    ///     topic: The new topic.
    pub(crate) async fn join_pattern_holders(&self, topic: &str) {
        let holders = self.broker.read(|broker| broker.pattern_holders(topic));
        for (client_id, username) in holders {
            let allowed = match self.authorizer.get() {
                Some(authorizer) => authorizer(username, topic.to_string()).await,
                None => true,
            };
            if !allowed {
                continue;
            }
            if let Err(e) = self.join(topic, &client_id, StartFrom::Seq(1)).await {
                warn!(topic, client = %client_id, %e, "joining a new topic for a wildcard subscription failed");
            }
        }
    }

    /// Runs topic writers on a runtime of their own. Call it before the
    /// broker is used: a writer stays on the runtime it started on.
    ///
    /// A connection's task wakes its topic's writer for every batch of
    /// publishes. On one runtime the writer is usually run next by the same
    /// thread, so reading from clients and storing take turns on one core.
    /// On a runtime of their own, writers run on other threads and the two
    /// overlap. Without this, writers run wherever they are first used.
    ///
    /// Args:
    ///     runtime: The runtime for topic writers.
    ///
    /// Returns:
    ///     The broker with the runtime.
    pub fn with_writer_runtime(mut self, runtime: tokio::runtime::Handle) -> Self {
        self.writer_runtime = Some(runtime);
        self
    }

    /// Sets retention for particular topics. Call it before the broker is
    /// used: a topic's writer keeps the policy it started with.
    ///
    /// Args:
    ///     rules: Topic patterns with their policies; the first match applies.
    ///
    /// Returns:
    ///     The broker with the rules.
    pub fn with_topic_retention(mut self, rules: Vec<(String, Retention)>) -> Self {
        self.topic_retention = Arc::new(rules);
        self
    }

    /// The retention policy for a topic.
    ///
    /// Args:
    ///     topic: The topic.
    ///
    /// Returns:
    ///     The policy of the first matching rule, or the default policy.
    pub fn retention_for(&self, topic: &str) -> Retention {
        self.topic_retention
            .iter()
            .find(|(pattern, _)| popsub_protocol::topics::matches_pattern(pattern, topic))
            .map_or(self.log.retention, |(_, retention)| *retention)
    }

    /// The last `seq` stored on a topic.
    ///
    /// Args:
    ///     topic: The topic.
    ///
    /// Returns:
    ///     The last `seq`, 0 for a topic with no records yet.
    ///
    /// Raises:
    ///     StorageError::Unavailable: When the log can't be read.
    pub async fn last_seq(&self, topic: &str) -> StorageResult<u64> {
        self.storage
            .bounds(topic)
            .await
            .map(|bounds| bounds.last_seq)
    }

    /// Lists every topic that has a log, with its bounds and live subscribers.
    ///
    /// Returns:
    ///     The topics, sorted by name.
    ///
    /// Raises:
    ///     StorageError::Unavailable: When the logs can't be read.
    pub async fn topic_infos(&self) -> StorageResult<Vec<TopicInfo>> {
        let mut infos = Vec::new();
        for name in self.storage.topics().await? {
            if let Some(info) = self.topic_info(&name).await? {
                infos.push(info);
            }
        }
        infos.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(infos)
    }

    /// Describes one topic.
    ///
    /// Args:
    ///     topic: The topic.
    ///
    /// Returns:
    ///     Its bounds, record count and live subscribers, or `None` when
    ///     nothing was ever published to it.
    ///
    /// Raises:
    ///     StorageError::Unavailable: When the log can't be read.
    pub async fn topic_info(&self, topic: &str) -> StorageResult<Option<TopicInfo>> {
        let bounds = self.storage.bounds(topic).await?;
        if bounds.last_seq == 0 {
            return Ok(None);
        }
        let subscribers = self.broker.read(|broker| {
            broker
                .topics
                .get(topic)
                .map_or(0, |t| t.lock().subscribers.len() as u64)
        });
        Ok(Some(TopicInfo {
            name: topic.to_string(),
            first_seq: bounds.first_seq,
            last_seq: bounds.last_seq,
            messages: (bounds.last_seq + 1).saturating_sub(bounds.first_seq),
            subscribers,
        }))
    }

    /// Removes every record a topic holds. Its numbering carries on, and
    /// subscribers that hadn't caught up are told with `truncated` when they
    /// next read.
    ///
    /// Args:
    ///     topic: The topic.
    ///
    /// Returns:
    ///     The topic afterwards, or `None` when nothing was ever published to it.
    ///
    /// Raises:
    ///     StorageError::Unavailable: When the log can't be changed.
    pub async fn purge_topic(&self, topic: &str) -> StorageResult<Option<TopicInfo>> {
        if self.topic_info(topic).await?.is_none() {
            return Ok(None);
        }
        let nothing = Retention {
            max_messages: Some(0),
            max_age_ms: None,
            max_bytes: None,
        };
        let removed = self.storage.trim(topic, &nothing, now_ms()).await?;
        info!(topic, removed, "purged a topic");
        self.topic_info(topic).await
    }

    /// Copies the storage backend's topic logs and sessions into a new
    /// directory while the broker keeps running.
    ///
    /// The backend captures each topic under its own lock, the same lock the
    /// topic's writer appends under, so this never reads around a writer and
    /// never takes the broker lock.
    ///
    /// Args:
    ///     dest: The directory to create.
    ///
    /// Returns:
    ///     What was copied.
    ///
    /// Raises:
    ///     StorageError::Unsupported: When the backend can't be backed up while running.
    ///     StorageError::Unavailable: When `dest` exists or a file can't be
    ///         read or written.
    pub async fn backup(&self, dest: &std::path::Path) -> StorageResult<BackupSummary> {
        self.storage.backup(dest).await
    }

    /// A snapshot of the broker's size, for gauges.
    ///
    /// Returns:
    ///     Connections, topics, subscriptions and records in flight.
    pub fn stats(&self) -> BrokerStats {
        self.broker.read(|broker| broker.stats())
    }

    /// Whether appends are failing, for the server's readiness check.
    ///
    /// Args:
    ///     window: How long a failed append counts for, unless one succeeds after it.
    ///
    /// Returns:
    ///     How long ago the last failure was, or `None` when storage isn't failing.
    pub fn storage_failing(&self, window: Duration) -> Option<Duration> {
        self.health.failing(window)
    }

    /// The window size subscriptions get, for the limits clients are told about.
    ///
    /// Returns:
    ///     The most unacknowledged QoS 1 records per subscription.
    pub fn max_inflight(&self) -> usize {
        self.broker.read(|broker| broker.max_inflight())
    }

    /// The connection limit from the broker settings, which the transport enforces.
    ///
    /// Returns:
    ///     The most connections at once, or `None` for no limit.
    pub fn max_connections(&self) -> Option<usize> {
        self.broker.read(|broker| broker.max_connections())
    }

    /// How long a durable session outlives its last connection, for the
    /// limits clients are told about.
    ///
    /// Returns:
    ///     The session expiry.
    pub fn session_expiry(&self) -> Duration {
        self.log.session_expiry
    }

    /// Closes every connection authenticated as a user, for example when an
    /// admin disables or deletes the account.
    ///
    /// Args:
    ///     username: The user.
    ///     code: Why, usually `CloseCode::AccountDisabled`.
    ///
    /// Returns:
    ///     How many open connections were closed.
    pub fn close_user(&self, username: &str, code: CloseCode) -> usize {
        self.broker.read(|broker| {
            broker
                .clients
                .values()
                .filter(|client| client.username.as_deref() == Some(username))
                .filter(|client| {
                    let open = client.sender.closing().is_none();
                    client.sender.close(code);
                    open
                })
                .count()
        })
    }

    /// Closes every connected client's outgoing queue, for a graceful shutdown.
    ///
    /// Each send loop writes what is already queued, then a close frame with
    /// the code; the connections clean up as usual.
    ///
    /// Args:
    ///     code: Why the connections are being closed, usually `GoingAway`.
    ///
    /// Returns:
    ///     How many clients were open and are now closing.
    pub fn close_all(&self, code: CloseCode) -> usize {
        self.broker.read(|broker| {
            broker
                .clients
                .values()
                .filter(|client| {
                    let open = client.sender.closing().is_none();
                    client.sender.close(code);
                    open
                })
                .count()
        })
    }

    /// Runs `f` with exclusive access to the broker and returns its result.
    ///
    /// See `BrokerCell::with` for how a poisoned lock is handled.
    ///
    /// Args:
    ///     f: The work to do while holding the lock. It must not block.
    ///
    /// Returns:
    ///     Whatever `f` returns.
    pub fn with<R>(&self, f: impl FnOnce(&mut Broker) -> R) -> R {
        self.broker.with(f)
    }

    /// Creates the sink a client connection publishes through.
    ///
    /// Args:
    ///     outbox: The connection's outgoing queue, where the topic writers
    ///         send its `published` replies and storage errors.
    ///
    /// Returns:
    ///     The connection's sink, for `publish_from`.
    pub fn publish_sink(&self, outbox: Outbox) -> Arc<PublishSink> {
        PublishSink::new(self.clone(), outbox)
    }

    /// Queues a client's publish and returns without waiting for it to be stored.
    ///
    /// The publish time is set to now and the record is put on the topic
    /// writer's queue before this returns, so one connection's publishes to
    /// a topic are stored in the order it sent them. The writer answers the
    /// client through the sink: `published` for a QoS 1 record, an `error`
    /// frame with `storage_unavailable` if the record couldn't be stored.
    /// Until then the publish counts as unfinished on the sink.
    ///
    /// Args:
    ///     sink: The publishing connection's sink.
    ///     topic: The topic to publish to.
    ///     record: The record. `publisher`, `payload` and `qos` are kept.
    ///     id: The publish request's id, echoed in the reply.
    pub fn publish_from(
        &self,
        sink: &Arc<PublishSink>,
        topic: &str,
        mut record: NewRecord,
        id: Option<RequestId>,
    ) {
        record.published_at_ms = now_ms();
        let reply =
            PublishReply::Client(ClientReply::new(sink, id, record.qos, record.payload.len()));
        sink.queue(topic, Command::Publish { record, reply });
    }

    /// Decides whether a publish may go to a topic under the limit on how
    /// many topics one account may create, and counts a new topic against
    /// the account when it may.
    ///
    /// Call it before `publish_from`. Two publishes racing to create topics
    /// can't both get past the limit: the check and the count happen
    /// together. A claimed topic stays counted even if its first append
    /// then fails; after a restart, only topics with a stored creator count.
    ///
    /// Args:
    ///     topic: The topic being published to.
    ///     username: The publishing account.
    ///     limit: The most topics the account may create, or `None` for no limit.
    ///
    /// Returns:
    ///     Whether the topic exists, was just created, or is over the limit.
    ///
    /// Raises:
    ///     StorageError::Unavailable: When the topics and their creators
    ///         can't be read from storage the first time.
    pub async fn claim_topic(
        &self,
        topic: &str,
        username: &str,
        limit: Option<usize>,
    ) -> StorageResult<TopicClaim> {
        let owners = self.topic_owners().await?;
        Ok(owners
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .claim(topic, username, limit))
    }

    /// How many topics an account has created.
    ///
    /// Args:
    ///     username: The account.
    ///
    /// Returns:
    ///     The count.
    ///
    /// Raises:
    ///     StorageError::Unavailable: When the topics and their creators
    ///         can't be read from storage the first time.
    pub async fn topics_created_by(&self, username: &str) -> StorageResult<usize> {
        let owners = self.topic_owners().await?;
        Ok(owners
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .count(username))
    }

    /// The topic counts, loaded from the storage backend the first time.
    ///
    /// Returns:
    ///     The counts behind their lock.
    ///
    /// Raises:
    ///     StorageError::Unavailable: When storage can't be read.
    async fn topic_owners(&self) -> StorageResult<&Mutex<TopicOwners>> {
        self.owners
            .get_or_try_init(|| async {
                let topics = self.storage.topics().await?;
                let creators = self.storage.creators().await?;
                Ok(Mutex::new(TopicOwners::from_storage(topics, creators)))
            })
            .await
    }

    /// Returns the queue of a topic's writer, starting the writer if needed.
    ///
    /// Args:
    ///     topic: The topic.
    ///     replace: Whether the writer on record has stopped and a new one
    ///         should be started in its place.
    ///
    /// Returns:
    ///     The sending side of the writer's queue.
    pub(crate) fn writer_for(&self, topic: &str, replace: bool) -> mpsc::UnboundedSender<Command> {
        if replace {
            self.forget_stopped_writer(topic);
        }
        self.writer(topic)
    }

    /// Removes a topic's writer from the map if its queue is closed, so the
    /// next command starts a new one.
    ///
    /// A writer that retired after going idle has already removed itself,
    /// and another may have started since; only an entry whose writer is
    /// gone (it panicked) is removed, never a live one.
    ///
    /// Args:
    ///     topic: The topic.
    fn forget_stopped_writer(&self, topic: &str) {
        let mut writers = self.writers();
        if writers
            .get(topic)
            .is_some_and(mpsc::UnboundedSender::is_closed)
        {
            warn!(topic, "topic writer had stopped, starting a new one");
            writers.remove(topic);
        }
    }

    /// Whether a topic has a writer running, for tests of idle release.
    ///
    /// Args:
    ///     topic: The topic.
    ///
    /// Returns:
    ///     True when the writer map has a live entry for it.
    #[cfg(test)]
    pub(crate) fn has_writer(&self, topic: &str) -> bool {
        self.writers()
            .get(topic)
            .is_some_and(|writer| !writer.is_closed())
    }

    /// Publishes a record to a topic and delivers it to current subscribers.
    ///
    /// The publish time is set to now. An empty message id is left for the
    /// storage backend, which gives the record a random id and never treats
    /// it as a retry. The record is put on the topic writer's queue before
    /// this returns, so publishes made one after another keep their order
    /// even when their results aren't awaited in between. The returned
    /// future finishes once the record is stored at the configured
    /// durability and queued for every subscriber. Dropping it doesn't take
    /// the publish back.
    ///
    /// Args:
    ///     topic: The topic to publish to.
    ///     record: The record. `publisher`, `payload` and `qos` are kept.
    ///
    /// Returns:
    ///     A future of the record's `seq` and whether it was a duplicate. It
    ///     fails with `StorageError::Unavailable` when storage fails or the
    ///     topic's writer stopped, and with `StorageError::Unsupported` when
    ///     the backend refuses the durability.
    pub fn publish(
        &self,
        topic: &str,
        mut record: NewRecord,
    ) -> impl Future<Output = StorageResult<Published>> + Send + 'static {
        record.published_at_ms = now_ms();
        let (reply, result) = oneshot::channel();
        self.send(
            topic,
            Command::Publish {
                record,
                reply: PublishReply::Waiter(reply),
            },
        );
        let broker = self.clone();
        let topic = topic.to_string();
        async move {
            let published = result.await.unwrap_or_else(|_| {
                Err(StorageError::Unavailable(format!(
                    "the writer for topic '{topic}' stopped"
                )))
            })?;
            if published.seq == 1 && !published.duplicate {
                if let Some(owners) = broker.owners.get() {
                    owners
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .note(&topic);
                }
                broker.join_pattern_holders(&topic).await;
            }
            Ok(published)
        }
    }

    /// Subscribes a client to a topic and starts replaying the history it asked for.
    ///
    /// `Resume` becomes `Seq` one past the stored cursor when the client's
    /// durable session has a stored subscription to the topic, and `New`
    /// otherwise.
    ///
    /// Args:
    ///     topic: The topic to subscribe to.
    ///     client_id: The registered client subscribing.
    ///     from: Where replay starts.
    ///     request_id: The subscribe request's id, echoed in `subscribed`.
    ///
    /// Returns:
    ///     The replay range and whether the subscription was added.
    ///
    /// Raises:
    ///     StorageError::Unavailable: When the log or the subscription store
    ///         can't be reached, or the topic's writer stopped. The client is
    ///         not subscribed.
    ///     StorageError::Corrupt: When a stored record fails its checks.
    pub async fn subscribe(
        &self,
        topic: &str,
        client_id: &str,
        from: StartFrom,
        request_id: Option<RequestId>,
    ) -> StorageResult<SubscribeOutcome> {
        let outcome = self
            .subscribe_inner(topic, client_id, from, request_id)
            .await?;
        self.with(|broker| broker.mark_explicit(&client_id.to_string(), topic));
        Ok(outcome)
    }

    /// Subscribes a client to a topic through the topic's writer, for both
    /// `subscribe` (by name) and `join` (through a wildcard subscription).
    ///
    /// Args:
    ///     topic: The topic to subscribe to.
    ///     client_id: The registered client subscribing.
    ///     from: Where replay starts.
    ///     request_id: The subscribe request's id, echoed in `subscribed`.
    ///
    /// Returns:
    ///     What was replayed and whether the subscription was added.
    ///
    /// Raises:
    ///     StorageError::Unavailable: When the log or the subscription store
    ///         can't be reached.
    ///     StorageError::Corrupt: When a stored record fails its checks.
    async fn subscribe_inner(
        &self,
        topic: &str,
        client_id: &str,
        from: StartFrom,
        request_id: Option<RequestId>,
    ) -> StorageResult<SubscribeOutcome> {
        let from = match from {
            StartFrom::Resume => self.resume_point(topic, client_id).await?,
            other => other,
        };
        self.request(topic, |reply| Command::Subscribe {
            client_id: client_id.to_string(),
            from,
            request_id: request_id.clone(),
            group: None,
            reply,
        })
        .await
    }

    /// Adds a client to a shared subscription on a topic. Each record on
    /// the topic goes to one member of the group; see
    /// `TopicWriter::subscribe_group` for where the group starts.
    ///
    /// Args:
    ///     topic: The topic.
    ///     group: The group's name.
    ///     client_id: The registered client joining.
    ///     from: Where the group starts if this is its first use on the topic.
    ///     request_id: The subscribe request's id, echoed in `subscribed`.
    ///
    /// Returns:
    ///     The group's position and whether the client was added.
    ///
    /// Raises:
    ///     StorageError::Unavailable: When the log or the subscription store
    ///         can't be reached.
    ///     StorageError::Corrupt: When a stored record fails its checks.
    pub async fn subscribe_shared(
        &self,
        topic: &str,
        group: &str,
        client_id: &str,
        from: StartFrom,
        request_id: Option<RequestId>,
    ) -> StorageResult<SubscribeOutcome> {
        let outcome = self
            .request(topic, |reply| Command::Subscribe {
                client_id: client_id.to_string(),
                from,
                request_id: request_id.clone(),
                group: Some(group.to_string()),
                reply,
            })
            .await?;
        self.with(|broker| broker.mark_explicit(&client_id.to_string(), topic));
        Ok(outcome)
    }

    /// Works out where `Resume` starts for a client and topic.
    ///
    /// Args:
    ///     topic: The topic.
    ///     client_id: The client.
    ///
    /// Returns:
    ///     `Seq` one past the stored cursor, or `New` when there is none.
    ///
    /// Raises:
    ///     StorageError::Unavailable: When the subscription store can't be read.
    async fn resume_point(&self, topic: &str, client_id: &str) -> StorageResult<StartFrom> {
        let Some(session) = self.broker.read(|broker| broker.client_session(client_id)) else {
            return Ok(StartFrom::New);
        };
        let stored = self.storage.load(&session).await?;
        Ok(stored
            .iter()
            .find(|s| s.topic == topic)
            .map_or(StartFrom::New, |s| StartFrom::Seq(s.acked_seq + 1)))
    }

    /// Unsubscribes a client from a topic, and forgets the stored
    /// subscription if the client holds a durable session, including one
    /// that was never attached to this connection (`hold_resumed`).
    ///
    /// Args:
    ///     topic: The topic to leave.
    ///     client_id: The client.
    ///
    /// Raises:
    ///     StorageError::Unavailable: When the stored subscription can't be removed.
    pub async fn unsubscribe(&self, topic: &str, client_id: &str) -> StorageResult<()> {
        let session = self.with(|broker| {
            broker
                .unsubscribe(topic, &client_id.to_string())
                .or_else(|| broker.client_session(client_id))
        });
        match session {
            Some(session) => self.storage.unsubscribe(&session, topic).await,
            None => Ok(()),
        }
    }

    /// Records a client's acknowledgement of one record on one topic.
    ///
    /// Only a record in flight to this client is accepted. An accepted ACK
    /// stores the session's cursor if it moved, and asks the topic's writer
    /// to send whatever the subscription missed while its window was full.
    ///
    /// Args:
    ///     client_id: The acknowledging client.
    ///     topic: The topic the record was delivered on.
    ///     seq: The acknowledged record.
    ///
    /// Returns:
    ///     Whether the ACK was accepted.
    pub async fn ack(&self, client_id: &str, topic: &str, seq: u64) -> bool {
        let outcome = self
            .broker
            .read(|broker| broker.ack(client_id, topic, seq, now_ms()));
        if let Some(update) = &outcome.cursor
            && let Err(e) = self
                .storage
                .ack(&update.session, &update.topic, update.acked_seq)
                .await
        {
            warn!(topic, %e, "storing a cursor failed");
        }
        if outcome.catch_up {
            self.send(
                topic,
                Command::CatchUp {
                    client_id: outcome
                        .subscriber
                        .clone()
                        .unwrap_or_else(|| client_id.to_string()),
                },
            );
        }
        outcome.accepted
    }

    /// Binds a durable session to a connected client.
    ///
    /// Another connection already holding the session is sent a close frame
    /// with `CloseCode::SessionTakenOver` and removed first, so a client that reconnects before the server noticed its old
    /// connection drop takes the session over. The session is touched for
    /// expiry. With `clean_start`, its stored subscriptions are discarded.
    ///
    /// Args:
    ///     client_id: The connected client.
    ///     session: The session's storage key, from `session_key`.
    ///     clean_start: Whether to discard the stored subscriptions.
    ///
    /// Returns:
    ///     The stored subscriptions to restore, empty after a clean start or
    ///     for a new session.
    ///
    /// Raises:
    ///     StorageError::Unavailable: When the subscription store can't be reached.
    pub async fn attach_session(
        &self,
        client_id: &str,
        session: &str,
        clean_start: bool,
    ) -> StorageResult<Vec<Subscription>> {
        self.with(|broker| {
            if let Some(old) = broker.session_holder(session)
                && old != client_id
            {
                if let Some(sender) = broker.client_sender(&old) {
                    sender.close(CloseCode::SessionTakenOver);
                }
                broker.cleanup_client(&old);
                info!(old_client = %old, client = %client_id, "session taken over by a new connection");
            }
            if let Some(client) = broker.clients.get_mut(client_id) {
                client.session = Some(session.to_string());
            }
        });
        self.storage.touch(session, now_ms()).await?;
        let stored = self.storage.load(session).await?;
        if !clean_start {
            return Ok(stored);
        }
        for subscription in stored {
            self.storage
                .unsubscribe(session, &subscription.topic)
                .await?;
        }
        Ok(Vec::new())
    }

    /// Removes a stored subscription the session may no longer have, such as
    /// one whose topic permission was withdrawn.
    ///
    /// Args:
    ///     session: The session's storage key.
    ///     topic: The topic.
    ///
    /// Raises:
    ///     StorageError::Unavailable: When the subscription store can't be changed.
    pub async fn forget_subscription(&self, session: &str, topic: &str) -> StorageResult<()> {
        self.storage.unsubscribe(session, topic).await
    }

    /// Removes a disconnected client and all its subscriptions.
    ///
    /// If it held a durable session, the session is touched in the
    /// background, so its expiry counts from the disconnect.
    ///
    /// Args:
    ///     client_id: The client to remove.
    pub fn cleanup_client(&self, client_id: &str) {
        let session = self.with(|broker| broker.cleanup_client(&client_id.to_string()));
        if let Some(session) = session {
            let storage = self.storage.clone();
            tokio::spawn(async move {
                if let Err(e) = storage.touch(&session, now_ms()).await {
                    warn!(%e, "touching a session on disconnect failed");
                }
            });
        }
    }

    /// Queues a command to a topic's writer without waiting for it.
    ///
    /// Args:
    ///     topic: The topic whose writer handles the command.
    ///     command: The command.
    fn send(&self, topic: &str, command: Command) {
        if let Err(mpsc::error::SendError(command)) = self.writer(topic).send(command) {
            self.forget_stopped_writer(topic);
            let _ = self.writer(topic).send(command);
        }
    }

    /// Sends a command to a topic's writer and waits for its result.
    ///
    /// If the writer's queue is closed (its task panicked), a new writer is
    /// started and the command is sent once more.
    ///
    /// Args:
    ///     topic: The topic whose writer handles the command.
    ///     build: Builds the command around the channel its result comes back on.
    ///
    /// Returns:
    ///     The writer's result.
    ///
    /// Raises:
    ///     StorageError::Unavailable: When no writer accepts the command or
    ///         the writer stops before answering, plus anything the command
    ///         itself returns.
    async fn request<T>(
        &self,
        topic: &str,
        build: impl Fn(oneshot::Sender<StorageResult<T>>) -> Command,
    ) -> StorageResult<T> {
        for _ in 0..2 {
            let (reply, result) = oneshot::channel();
            if self.writer(topic).send(build(reply)).is_ok() {
                return result.await.unwrap_or_else(|_| {
                    Err(StorageError::Unavailable(format!(
                        "the writer for topic '{topic}' stopped"
                    )))
                });
            }
            self.forget_stopped_writer(topic);
        }
        Err(StorageError::Unavailable(format!(
            "no writer for topic '{topic}'"
        )))
    }

    /// Returns a topic's writer queue, starting the writer if needed.
    ///
    /// Args:
    ///     topic: The topic.
    ///
    /// Returns:
    ///     The sending side of the writer's queue.
    fn writer(&self, topic: &str) -> mpsc::UnboundedSender<Command> {
        self.writers()
            .entry(topic.to_string())
            .or_insert_with(|| {
                TopicWriter::spawn(
                    topic,
                    self.broker.clone(),
                    Arc::downgrade(&self.writers),
                    self.storage.clone(),
                    LogSettings {
                        retention: self.retention_for(topic),
                        ..self.log
                    },
                    self.health.clone(),
                    self.writer_runtime.as_ref(),
                )
            })
            .clone()
    }

    /// Locks the writer map, recovering it if a holder panicked. Nothing
    /// panics while holding it, so its contents are always usable.
    ///
    /// Returns:
    ///     The guard over the writer map.
    fn writers(&self) -> MutexGuard<'_, Writers> {
        self.writers.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Resends overdue QoS 1 records every `RETRY_INTERVAL`, forever.
    ///
    /// Spawn this as a background task. Each tick runs one
    /// `Broker::retry_overdue` pass under the lock.
    pub async fn run_retry_loop(self) {
        let mut ticker = tokio::time::interval(RETRY_INTERVAL);
        loop {
            ticker.tick().await;
            let outcome = self.retry_pass(now_ms()).await;
            if outcome.resent > 0 || outcome.stalled > 0 || outcome.dead_lettered > 0 {
                info!(
                    resent = outcome.resent,
                    stalled = outcome.stalled,
                    dead_lettered = outcome.dead_lettered,
                    "retried QoS 1 messages"
                );
            }
        }
    }

    /// Runs one retry pass: resends overdue records, then copies the ones
    /// given up on to the dead-letter topic, stores the cursors that moved
    /// past them and catches the freed subscriptions up.
    ///
    /// A dead letter is a new record on `broker.dead_letter_topic`, published
    /// by `popsub`, whose payload is a JSON object: the original `topic`,
    /// `seq`, `message_id`, `publisher`, `payload` and `published_at_ms`, the
    /// `subscriber` (username) that didn't acknowledge it, and `reason`
    /// (`max_retries`). If that publish fails it is logged; the original
    /// record is still in its own topic's log.
    ///
    /// Args:
    ///     now_ms: The current time in milliseconds since the Unix epoch.
    ///
    /// Returns:
    ///     What the pass did.
    pub async fn retry_pass(&self, now_ms: i64) -> RetryOutcome {
        let (outcome, dead, dead_letter_topic) = self.with(|broker| {
            (
                broker.retry_overdue(now_ms),
                broker.take_dead_letters(),
                broker.dead_letter_topic().to_string(),
            )
        });
        for update in dead.cursors {
            if let Err(e) = self
                .storage
                .ack(&update.session, &update.topic, update.acked_seq)
                .await
            {
                warn!(topic = %update.topic, %e, "storing a cursor failed");
            }
        }
        for letter in dead.letters {
            let mut envelope = serde_json::json!({
                "topic": letter.record.topic,
                "seq": letter.record.seq,
                "message_id": letter.record.message_id,
                "publisher": letter.record.publisher,
                "payload": letter.record.payload,
                "published_at_ms": letter.record.published_at_ms,
                "subscriber": letter.username,
                "reason": "max_retries",
            });
            if let Some(encoding) = letter.record.encoding {
                envelope["encoding"] = serde_json::json!(encoding);
            }
            let record = NewRecord {
                message_id: uuid::Uuid::new_v4().to_string(),
                publisher: "popsub".to_string(),
                payload: envelope.to_string(),
                encoding: None,
                qos: 1,
                published_at_ms: now_ms,
            };
            if let Err(e) = self.publish(&dead_letter_topic, record).await {
                error!(topic = %letter.record.topic, seq = letter.record.seq, %e, "copying a record to the dead-letter topic failed");
            }
        }
        for (topic, client_id) in dead.catch_up {
            self.send(&topic, Command::CatchUp { client_id });
        }
        outcome
    }

    /// Trims every topic log to the retention limits every `RETENTION_INTERVAL`, forever.
    ///
    /// Publishing already trims the topic it appends to; this catches topics
    /// that have gone quiet. Spawn it as a background task. Failures are
    /// logged and retried on the next tick.
    pub async fn run_retention_loop(self) {
        let mut ticker = tokio::time::interval(RETENTION_INTERVAL);
        loop {
            ticker.tick().await;
            self.trim_all(now_ms()).await;
        }
    }

    /// Expires durable sessions not seen for `LogSettings::session_expiry`,
    /// every `SESSION_EXPIRY_INTERVAL`, forever.
    ///
    /// Connected sessions are touched first, so a long-lived connection never
    /// loses its session. Spawn it as a background task.
    pub async fn run_session_expiry_loop(self) {
        let mut ticker = tokio::time::interval(SESSION_EXPIRY_INTERVAL);
        loop {
            ticker.tick().await;
            self.expire_sessions(now_ms(), self.log.session_expiry)
                .await;
        }
    }

    /// Touches connected sessions, then removes sessions idle longer than `expiry`.
    ///
    /// Args:
    ///     now_ms: The current time.
    ///     expiry: How long an idle session is kept.
    ///
    /// Returns:
    ///     How many sessions were removed.
    pub async fn expire_sessions(&self, now_ms: i64, expiry: Duration) -> u64 {
        let in_use = self.broker.read(|broker| {
            let mut keys = broker.connected_sessions();
            keys.extend(broker.active_groups());
            keys
        });
        for session in in_use {
            if let Err(e) = self.storage.touch(&session, now_ms).await {
                warn!(%e, "touching a connected session failed");
            }
        }
        let cutoff = now_ms.saturating_sub(i64::try_from(expiry.as_millis()).unwrap_or(i64::MAX));
        match self.storage.expire(cutoff).await {
            Ok(removed) => {
                if removed > 0 {
                    info!(removed, "expired idle sessions");
                }
                removed
            }
            Err(e) => {
                warn!(%e, "expiring sessions failed");
                0
            }
        }
    }

    /// Trims every topic log once.
    ///
    /// Args:
    ///     now_ms: The current time, for the age limit.
    ///
    /// Returns:
    ///     How many records were removed across all topics.
    pub async fn trim_all(&self, now_ms: i64) -> u64 {
        let topics = match self.storage.topics().await {
            Ok(topics) => topics,
            Err(e) => {
                warn!(%e, "listing topics for retention failed");
                return 0;
            }
        };
        let mut removed = 0;
        for topic in topics {
            let retention = self.retention_for(&topic);
            match self.storage.trim(&topic, &retention, now_ms).await {
                Ok(n) => removed += n,
                Err(e) => warn!(topic, %e, "trimming failed"),
            }
        }
        if removed > 0 {
            info!(removed, "trimmed topic logs");
        }
        removed
    }
}
