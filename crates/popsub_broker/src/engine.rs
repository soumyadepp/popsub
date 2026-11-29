//! The `Broker` engine: connected clients, topic subscriptions and each
//! subscription's in-flight window, acknowledgements and retries.
//!
//! The broker is synchronous and does no I/O beyond pushing `tungstenite`
//! messages into unbounded channels, so nothing here waits. Storage is not
//! reached from here: each topic's writer (see `writer`) reads and appends
//! to the log without a lock, then calls into the broker under one. The
//! server shares the broker through `SharedBroker`, behind a read-write lock.
//!
//! Each topic sits behind a mutex of its own (`TopicCell`), so the topics
//! don't wait on each other. Methods that take `&self` run under the shared
//! read lock and lock one topic at a time while they work on it: delivery,
//! catch-up and acknowledgements, which are most of the traffic. Methods that
//! take `&mut self` run under the exclusive lock and reach topics through
//! `Mutex::get_mut` without locking: registering clients, adding and removing
//! subscriptions, and the retry pass. A topic's mutex is only ever taken
//! while the broker lock is held, and never two at once, so the two can't
//! deadlock.
//!
//! Every subscription has its own delivery state (see `topic`). A record is
//! sent to a subscription only when it is the next `seq` that subscription
//! expects and its window has room; otherwise the subscription has fallen
//! behind and the writer catches it up from the log once acks free the
//! window. QoS 1 records stay in the subscription's window until that
//! subscription acknowledges them, so an ACK from one subscriber never
//! clears a record for another. A record that runs out of retries stalls
//! its subscription instead of being dropped silently.
//!
//! Methods that move a durable session's cursor return `CursorUpdate`s for
//! the caller to write to the subscription store outside the lock.

use popsub_utils::metrics::metrics;
use std::collections::HashMap;
use std::time::Duration;

use popsub_config::settings::BrokerSettings;
use popsub_connection::{Client, Outbox};
use popsub_storage::Record;
use tracing::{debug, info, warn};

use popsub_protocol::{ServerFrame, ServerMessage, Stalled};
use tungstenite::protocol::Message as WsMessage;

use crate::frame::{delivery, delivery_ws, to_ws};
use crate::topic::{
    CursorUpdate, DeliveryState, FastMap, Group, InFlight, SubscriberId, Topic, group_subscriber_id,
};

/// A topic behind its own lock. See the module docs for when it is taken.
pub type TopicCell = parking_lot::Mutex<Topic>;

/// The broker: connected clients and topic subscriptions with their delivery state.
///
/// No method blocks except to take a topic's mutex. The server shares one
/// instance through `SharedBroker`; see the module docs.
#[derive(Debug)]
pub struct Broker {
    /// Topics by name, each behind its own lock. A topic is created on its
    /// first subscriber, and removed when its writer retires after going
    /// idle with no subscribers left (`forget_topic_if_unused`).
    pub topics: FastMap<String, TopicCell>,
    /// Connected clients by id, used to reach each subscriber's channel.
    pub clients: FastMap<SubscriberId, Client>,
    /// ACK timeout, retry limit and window size.
    settings: BrokerSettings,
    /// Records given up on since `take_dead_letters` was last called.
    dead: DeadLetters,
    /// Each client's wildcard subscriptions.
    patterns: HashMap<SubscriberId, PatternState>,
}

/// One client's wildcard subscriptions and the topics they brought in.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PatternState {
    /// The patterns the client subscribed to, in order.
    pub patterns: Vec<String>,
    /// Topics the client is subscribed to because a pattern matched, as
    /// opposed to topics it asked for by name.
    pub joined: std::collections::HashSet<String>,
}

/// A QoS 1 record one subscription never acknowledged, to be copied to the
/// dead-letter topic.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeadLetter {
    /// The record, as it was delivered.
    pub record: Record,
    /// The connection that didn't acknowledge it.
    pub client_id: SubscriberId,
    /// The user that connection was authenticated as.
    pub username: Option<String>,
}

/// What `retry_overdue` gave up on, and the follow-up work it leaves.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DeadLetters {
    /// The records to copy to the dead-letter topic.
    pub letters: Vec<DeadLetter>,
    /// Cursors that moved past them, to be stored.
    pub cursors: Vec<CursorUpdate>,
    /// Subscriptions (topic and client) whose windows now have room, to catch up.
    pub catch_up: Vec<(String, SubscriberId)>,
}

/// What an `ack` did.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct AckOutcome {
    /// Whether the record was in flight to this client on this topic.
    /// Anything else (a record sent to someone else, a repeat ACK, an
    /// unknown topic) is ignored.
    pub accepted: bool,
    /// The cursor to store, when the ACK moved a durable session's cursor.
    pub cursor: Option<CursorUpdate>,
    /// Whether the subscription has room again and records waiting in the
    /// log, so the topic's writer should catch it up.
    pub catch_up: bool,
    /// The subscription the record was in flight to: the client itself, or
    /// the shared subscription it is a member of.
    pub subscriber: Option<SubscriberId>,
}

/// What `Broker::deliver` did, beyond queueing frames.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DeliverOutcome {
    /// Cursors that moved, to be stored.
    pub cursors: Vec<CursorUpdate>,
    /// Clients skipped because their outgoing queue was over its soft
    /// limit, that nobody is yet waiting on. The caller arranges a
    /// catch-up for each once its queue drains.
    pub backed_up: Vec<SubscriberId>,
}

/// How far `Broker::deliver_batch` has got through a topic's subscriptions.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DeliverProgress {
    /// How many subscriptions have been offered the batch.
    position: usize,
    /// The topic's `epoch` when `position` was counted.
    epoch: u64,
}

/// How many times `Broker::deliver_batch` offers a record to a subscription
/// between two looks at the clock. Reading the clock costs about as much as
/// queueing a frame, so it isn't read after every one.
const OFFERS_PER_CLOCK_CHECK: usize = 64;

/// What happened when one record was offered to one subscription.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Offer {
    /// It was queued.
    Sent,
    /// The subscription expects another `seq` (it is behind or ahead).
    NotNext,
    /// The subscription's window is full or it is stalled.
    NoWindow,
    /// The client's outgoing queue is over its soft limit.
    Busy,
    /// The client's connection is closing.
    Closed,
}

/// What one `Broker::retry_overdue` pass did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetryOutcome {
    /// Records sent again to the one subscription that hadn't acknowledged them.
    pub resent: usize,
    /// Subscriptions that ran out of retries and were paused.
    pub stalled: usize,
    /// Records given up on for one subscription, waiting in `take_dead_letters`.
    pub dead_lettered: usize,
}

/// A snapshot of the broker's size, for gauges.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BrokerStats {
    /// Registered connections.
    pub connections: u64,
    /// Topics with a writer or subscribers.
    pub topics: u64,
    /// Live subscriptions across all connections.
    pub subscriptions: u64,
    /// QoS 1 records sent and not yet acknowledged.
    pub in_flight: u64,
}

impl Broker {
    /// Counts connections, topics, subscriptions and records in flight.
    ///
    /// Returns:
    ///     The snapshot. It walks every subscription, so call it at
    ///     metric-export intervals, not per message.
    pub fn stats(&self) -> BrokerStats {
        let mut stats = BrokerStats {
            connections: self.clients.len() as u64,
            topics: self.topics.len() as u64,
            ..BrokerStats::default()
        };
        for topic in self.topics.values() {
            let topic = topic.lock();
            stats.subscriptions += topic.subscribers.len() as u64;
            stats.in_flight += topic
                .subscribers
                .values()
                .map(|state| state.inflight.len() as u64)
                .sum::<u64>();
        }
        stats
    }

    /// Default ACK timeout of 5000 ms.
    ///
    /// Only tests read this. The retry loop uses `settings.ack_timeout_ms`,
    /// so the two can differ if either default changes.
    pub const ACK_TIMEOUT: Duration = Duration::from_millis(5000);

    /// Creates an empty broker.
    ///
    /// Args:
    ///     settings: ACK timeout, retry limit and window size.
    ///
    /// Returns:
    ///     A broker with no topics or clients.
    pub fn new(settings: BrokerSettings) -> Self {
        Self {
            topics: FastMap::default(),
            clients: FastMap::default(),
            settings,
            dead: DeadLetters::default(),
            patterns: HashMap::new(),
        }
    }

    /// Registers a connected client so records can be delivered to its channel.
    ///
    /// A client registered under an existing id replaces the old entry.
    ///
    /// Args:
    ///     client: The client, keyed by its `id`.
    pub fn register_client(&mut self, client: Client) {
        self.clients.insert(client.id.clone(), client);
    }

    /// Removes a client from the registry.
    ///
    /// Its subscriptions stay in place; use `cleanup_client` to remove those too.
    ///
    /// Args:
    ///     client_id: The id of the client to remove.
    pub fn remove_client(&mut self, client_id: &SubscriberId) {
        self.clients.remove(client_id);
    }

    /// Returns a handle on a registered client's outgoing queue.
    ///
    /// Args:
    ///     client_id: The client to look up.
    ///
    /// Returns:
    ///     The queue, or `None` if the client isn't registered.
    pub fn client_sender(&self, client_id: &str) -> Option<Outbox> {
        self.clients.get(client_id).map(|c| c.sender.clone())
    }

    /// The window size subscriptions get, as configured.
    ///
    /// Returns:
    ///     The most unacknowledged QoS 1 records per subscription, at least 1.
    pub fn max_inflight(&self) -> usize {
        self.settings.max_inflight.max(1)
    }

    /// The dead-letter topic, as configured.
    ///
    /// Returns:
    ///     The topic, or an empty string when dead-lettering is off.
    pub fn dead_letter_topic(&self) -> &str {
        &self.settings.dead_letter_topic
    }

    /// How long a topic with no subscribers may go without a publish before
    /// its writer stops, as configured.
    ///
    /// Returns:
    ///     The time, or `None` when idle topics are kept (a setting of 0).
    pub fn topic_idle(&self) -> Option<Duration> {
        Some(Duration::from_secs(self.settings.topic_idle_secs)).filter(|idle| !idle.is_zero())
    }

    /// Forgets a topic nobody is subscribed to, so an idle topic costs no
    /// memory in the broker. A later subscribe creates it again.
    ///
    /// Args:
    ///     topic: The topic.
    ///
    /// Returns:
    ///     True when the topic is gone (or was never here), false when it
    ///     still has a subscription or a shared group and was kept.
    pub fn forget_topic_if_unused(&mut self, topic: &str) -> bool {
        let unused = self.topics.get_mut(topic).is_none_or(|cell| {
            let topic = cell.get_mut();
            topic.subscribers.is_empty() && topic.groups.is_empty()
        });
        if unused {
            self.topics.remove(topic);
        }
        unused
    }

    /// The connection limit, as configured. The transport enforces it.
    ///
    /// Returns:
    ///     The most connections at once, or `None` for no limit (a setting of 0).
    pub fn max_connections(&self) -> Option<usize> {
        Some(self.settings.max_connections).filter(|max| *max > 0)
    }

    /// Returns the durable session a registered client holds.
    ///
    /// Args:
    ///     client_id: The client to look up.
    ///
    /// Returns:
    ///     The session's storage key, or `None` for an ephemeral or unknown client.
    pub fn client_session(&self, client_id: &str) -> Option<String> {
        self.clients.get(client_id)?.session.clone()
    }

    /// Looks up the subscriber id of the shared subscription a client would
    /// join under a group name, which belongs to the client's account.
    ///
    /// Args:
    ///     client_id: The client.
    ///     group: The group's name.
    ///
    /// Returns:
    ///     The group's subscriber id, or `None` for an unknown client or one
    ///     that hasn't logged in.
    pub fn group_id_for(&self, client_id: &str, group: &str) -> Option<SubscriberId> {
        let username = self.clients.get(client_id)?.username.as_deref()?;
        Some(group_subscriber_id(username, group))
    }

    /// Finds the connected client holding a durable session.
    ///
    /// Args:
    ///     session: The session's storage key.
    ///
    /// Returns:
    ///     The client's id, or `None` when no connection holds it.
    pub fn session_holder(&self, session: &str) -> Option<SubscriberId> {
        self.clients
            .values()
            .find(|c| c.session.as_deref() == Some(session))
            .map(|c| c.id.clone())
    }

    /// Lists every live subscription of a user's connections.
    ///
    /// Args:
    ///     username: The user.
    ///
    /// Returns:
    ///     Each `(client id, topic)` pair, in no particular order.
    pub fn subscriptions_of_user(&self, username: &str) -> Vec<(SubscriberId, String)> {
        let clients: Vec<&SubscriberId> = self
            .clients
            .values()
            .filter(|c| c.username.as_deref() == Some(username))
            .map(|c| &c.id)
            .collect();
        self.topics
            .values()
            .flat_map(|topic| {
                let topic = topic.lock();
                clients
                    .iter()
                    .filter(|id| {
                        topic.subscribers.contains_key(**id)
                            || topic.groups.values().any(|g| g.members.contains(**id))
                    })
                    .map(|id| ((*id).clone(), topic.name.clone()))
                    .collect::<Vec<_>>()
            })
            .collect()
    }

    /// Lists the storage keys of every connected durable session.
    ///
    /// Returns:
    ///     The keys, in no particular order.
    pub fn connected_sessions(&self) -> Vec<String> {
        self.clients
            .values()
            .filter_map(|c| c.session.clone())
            .collect()
    }

    /// Queues a frame for one client.
    ///
    /// Args:
    ///     client_id: The client.
    ///     frame: The frame to send.
    ///
    /// Returns:
    ///     False when the client isn't registered or its channel is closed.
    pub fn send_frame(&self, client_id: &str, frame: &ServerFrame) -> bool {
        let (Some(client), Some(ws)) = (self.clients.get(client_id), to_ws(frame)) else {
            return false;
        };
        client.sender.send(ws).is_ok()
    }

    /// Adds a subscription for a registered client, creating the topic.
    ///
    /// Replaces any subscription the client already had to the topic, which
    /// discards its in-flight records. Nothing is sent here; the topic's
    /// writer replays from `start_seq` afterwards.
    ///
    /// Args:
    ///     topic: The topic name.
    ///     subscriber: The id of the client.
    ///     start_seq: The first `seq` to send it.
    ///     log_last_seq: The newest `seq` in the topic log right now.
    ///
    /// Returns:
    ///     False, without changing anything, when the client isn't registered.
    pub fn add_subscriber(
        &mut self,
        topic: &str,
        subscriber: SubscriberId,
        start_seq: u64,
        log_last_seq: u64,
    ) -> bool {
        let Some(client) = self.clients.get(&subscriber) else {
            return false;
        };
        let state = DeliveryState::new(start_seq, client.session.clone());
        let topic = self
            .topics
            .entry(topic.to_string())
            .or_insert_with(|| TopicCell::new(Topic::new(topic)))
            .get_mut();
        topic.last_seq = topic.last_seq.max(log_last_seq);
        leave_groups(
            topic,
            &subscriber,
            &self.clients,
            chrono::Utc::now().timestamp_millis(),
        );
        topic.subscribe(subscriber, state);
        true
    }

    /// The next `seq` a subscription on a topic will be sent.
    ///
    /// Args:
    ///     topic: The topic name.
    ///     subscriber: A client id, or a shared subscription's id.
    ///
    /// Returns:
    ///     The next `seq`, or `None` when there is no such subscription.
    pub fn subscriber_next_seq(&self, topic: &str, subscriber: &str) -> Option<u64> {
        Some(
            self.topics
                .get(topic)?
                .lock()
                .subscribers
                .get(subscriber)?
                .next_seq,
        )
    }

    /// Adds a client to a shared subscription on a topic, creating the
    /// group's subscription when it is the first member.
    ///
    /// A connection holds one subscription per topic, so its own
    /// subscription to the topic, or its membership of another group there,
    /// ends. Records in the group's window that were waiting for a member
    /// are sent to this one.
    ///
    /// Args:
    ///     topic: The topic name.
    ///     group: The group's name.
    ///     client_id: The joining client.
    ///     start_seq: Where the group starts, used only when this creates it.
    ///     log_last_seq: The newest `seq` in the topic log right now.
    ///     now_ms: The current time, for records handed to the new member.
    ///
    /// Returns:
    ///     False, without changing anything, when the client isn't registered.
    pub fn add_group_member(
        &mut self,
        topic: &str,
        group: &str,
        client_id: &str,
        start_seq: u64,
        log_last_seq: u64,
        now_ms: i64,
    ) -> bool {
        let Some(client) = self.clients.get(client_id) else {
            return false;
        };
        let Some(username) = client.username.as_deref() else {
            return false;
        };
        let group_id = group_subscriber_id(username, group);
        let topic = self
            .topics
            .entry(topic.to_string())
            .or_insert_with(|| TopicCell::new(Topic::new(topic)))
            .get_mut();
        topic.last_seq = topic.last_seq.max(log_last_seq);
        let already = topic
            .groups
            .get(&group_id)
            .is_some_and(|g| g.members.iter().any(|m| m == client_id));
        if !already {
            leave_groups(topic, &client_id.to_string(), &self.clients, now_ms);
        }
        topic.epoch += 1;
        topic.subscribers.remove(client_id);
        let state = topic
            .subscribers
            .entry(group_id.clone())
            .or_insert_with(|| DeliveryState::new(start_seq, Some(group_id.clone())));
        let members = topic.groups.entry(group_id).or_default();
        if !already {
            members.members.push(client_id.to_string());
        }
        for (seq, pending) in state.inflight.iter_mut() {
            if members.owners.contains_key(seq) {
                continue;
            }
            if let Some(ws) = to_ws(&delivery(&pending.record)) {
                let _ = client.sender.send(ws);
            }
            pending.sent_at = now_ms;
            pending.retries = 0;
            members.owners.insert(*seq, client_id.to_string());
        }
        true
    }

    /// The storage keys of shared subscriptions that have members, so their
    /// stored cursors are kept alive like connected sessions.
    ///
    /// Returns:
    ///     The group subscriber ids, without repeats.
    pub fn active_groups(&self) -> Vec<String> {
        let mut active: Vec<String> = self
            .topics
            .values()
            .flat_map(|topic| {
                topic
                    .lock()
                    .groups
                    .iter()
                    .filter(|(_, group)| !group.members.is_empty())
                    .map(|(id, _)| id.clone())
                    .collect::<Vec<_>>()
            })
            .collect();
        active.sort();
        active.dedup();
        active
    }

    /// Queues a frame for whoever a subscription on a topic delivers to:
    /// the client, or every member of a shared subscription.
    ///
    /// Args:
    ///     topic: The topic name.
    ///     subscriber: A client id, or a shared subscription's id.
    ///     frame: The frame.
    ///
    /// Returns:
    ///     Whether it was queued for at least one connection.
    pub fn send_to_subscriber(&self, topic: &str, subscriber: &str, frame: &ServerFrame) -> bool {
        let members = self
            .topics
            .get(topic)
            .and_then(|t| t.lock().groups.get(subscriber).map(|g| g.members.clone()));
        let Some(members) = members else {
            return self.send_frame(subscriber, frame);
        };
        let mut queued = false;
        for member in &members {
            queued |= self.send_frame(member, frame);
        }
        queued
    }

    /// The outgoing queue to wait on before catching a subscription up.
    ///
    /// Args:
    ///     topic: The topic name.
    ///     subscriber: A client id, or a shared subscription's id.
    ///
    /// Returns:
    ///     The client's queue, or for a shared subscription its first
    ///     member's; `None` when there is no one.
    pub fn subscriber_outbox(&self, topic: &str, subscriber: &str) -> Option<Outbox> {
        let Some(topic) = self.topics.get(topic) else {
            return self.client_sender(subscriber);
        };
        match topic.lock().groups.get(subscriber) {
            Some(group) => group
                .members
                .iter()
                .find_map(|member| self.client_sender(member)),
            None => self.client_sender(subscriber),
        }
    }

    /// Removes a client's subscription to a topic.
    ///
    /// Does nothing if the topic or subscription doesn't exist. The topic
    /// itself is kept even when it has no subscribers left.
    ///
    /// Args:
    ///     topic: The topic name.
    ///     subscriber: The id of the client to remove.
    ///
    /// Returns:
    ///     The session whose stored subscription should also be removed, if
    ///     the subscription belonged to a durable session.
    pub fn unsubscribe(&mut self, topic: &str, subscriber: &SubscriberId) -> Option<String> {
        if let Some(state) = self.patterns.get_mut(subscriber) {
            state.joined.remove(topic);
        }
        let now_ms = chrono::Utc::now().timestamp_millis();
        let topic = self.topics.get_mut(topic)?.get_mut();
        leave_groups(topic, subscriber, &self.clients, now_ms);
        topic.unsubscribe(subscriber)?.session
    }

    /// Records a client's wildcard subscription. Matching topics are joined
    /// by the caller, with `mark_joined`.
    ///
    /// Args:
    ///     client_id: The client.
    ///     pattern: The topic pattern.
    ///
    /// Returns:
    ///     False, without changing anything, when the client isn't registered.
    pub fn add_pattern(&mut self, client_id: &SubscriberId, pattern: &str) -> bool {
        if !self.clients.contains_key(client_id) {
            return false;
        }
        let state = self.patterns.entry(client_id.clone()).or_default();
        if !state.patterns.iter().any(|p| p == pattern) {
            state.patterns.push(pattern.to_string());
        }
        true
    }

    /// Forgets a client's wildcard subscription.
    ///
    /// Args:
    ///     client_id: The client.
    ///     pattern: The pattern, exactly as subscribed.
    ///
    /// Returns:
    ///     The topics the client joined through it that none of its other
    ///     patterns match, for the caller to unsubscribe.
    pub fn remove_pattern(&mut self, client_id: &SubscriberId, pattern: &str) -> Vec<String> {
        let Some(state) = self.patterns.get_mut(client_id) else {
            return Vec::new();
        };
        state.patterns.retain(|p| p != pattern);
        let mut orphaned: Vec<String> = state
            .joined
            .iter()
            .filter(|topic| {
                !state
                    .patterns
                    .iter()
                    .any(|p| popsub_protocol::topics::matches_pattern(p, topic))
            })
            .cloned()
            .collect();
        orphaned.sort();
        orphaned
    }

    /// Notes that a client's subscription to a topic came from a pattern.
    ///
    /// Args:
    ///     client_id: The client.
    ///     topic: The topic.
    pub fn mark_joined(&mut self, client_id: &SubscriberId, topic: &str) {
        if let Some(state) = self.patterns.get_mut(client_id) {
            state.joined.insert(topic.to_string());
        }
    }

    /// Notes that a client asked for a topic by name, so removing a pattern
    /// leaves that subscription alone.
    ///
    /// Args:
    ///     client_id: The client.
    ///     topic: The topic.
    pub fn mark_explicit(&mut self, client_id: &SubscriberId, topic: &str) {
        if let Some(state) = self.patterns.get_mut(client_id) {
            state.joined.remove(topic);
        }
    }

    /// Whether a client is subscribed to a topic.
    ///
    /// Args:
    ///     client_id: The client.
    ///     topic: The topic.
    ///
    /// Returns:
    ///     True when it has a subscription, by name or through a pattern.
    pub fn is_subscribed(&self, client_id: &SubscriberId, topic: &str) -> bool {
        self.topics.get(topic).is_some_and(|t| {
            let t = t.lock();
            t.subscribers.contains_key(client_id)
                || t.groups.values().any(|g| g.members.contains(client_id))
        })
    }

    /// Finds the clients that should join a topic because one of their
    /// patterns matches it and they aren't subscribed to it yet.
    ///
    /// Args:
    ///     topic: The topic.
    ///
    /// Returns:
    ///     Each such client with the user it is authenticated as, sorted by
    ///     client id. Clients that aren't authenticated are left out.
    pub fn pattern_holders(&self, topic: &str) -> Vec<(SubscriberId, String)> {
        let mut holders: Vec<(SubscriberId, String)> = self
            .patterns
            .iter()
            .filter(|(_, state)| {
                state
                    .patterns
                    .iter()
                    .any(|p| popsub_protocol::topics::matches_pattern(p, topic))
            })
            .filter(|(client_id, _)| !self.is_subscribed(client_id, topic))
            .filter_map(|(client_id, _)| {
                let username = self.clients.get(client_id)?.username.clone()?;
                Some((client_id.clone(), username))
            })
            .collect();
        holders.sort();
        holders
    }

    /// Sends a newly stored record to every subscription that is up to date.
    ///
    /// This is `deliver_batch` for one record, run to the end without giving
    /// the lock up.
    ///
    /// Args:
    ///     record: The record as the log stored it.
    ///     now_ms: The current time, recorded as the send time for retries.
    ///
    /// Returns:
    ///     The cursors that moved, and the clients newly skipped for a full
    ///     queue, which need a catch-up once it drains.
    pub fn deliver(&self, record: &Record, now_ms: i64) -> DeliverOutcome {
        let mut outcome = DeliverOutcome::default();
        let mut progress = DeliverProgress::default();
        let mut frames = [None];
        let records = std::slice::from_ref(record);
        while !self.deliver_batch(
            &record.topic,
            records,
            &mut frames,
            &mut progress,
            now_ms,
            Duration::MAX,
            &mut outcome,
        ) {}
        outcome
    }

    /// Reports whether a topic has anyone subscribed.
    ///
    /// Args:
    ///     topic: The topic.
    ///
    /// Returns:
    ///     True when at least one subscription exists.
    pub fn has_subscribers(&self, topic: &str) -> bool {
        self.topics
            .get(topic)
            .is_some_and(|topic| !topic.lock().subscribers.is_empty())
    }

    /// Sends newly stored records to the subscriptions that are up to date,
    /// for at most about `hold` at a time.
    ///
    /// Only the topic's writer calls this, with records in `seq` order. It
    /// goes through the subscriptions one at a time and gives each one every
    /// record of the batch in a row, so a subscriber's send loop is woken
    /// once for the batch and can write it to the socket in one go.
    /// Subscriptions that are behind, stalled, out of window room, or whose
    /// client's outgoing queue is over its soft limit are skipped from that
    /// record on; the writer catches them up from the log later.
    ///
    /// It runs under the shared broker lock and holds the topic's own lock
    /// for the whole call, so other topics deliver at the same time.
    ///
    /// When `hold` runs out the call returns false, and the caller lets go
    /// of the broker lock and calls again with the same `progress`. That lets
    /// a waiting acknowledgement for this topic, or a change that needs the
    /// exclusive lock, in between. If a
    /// subscription was added or removed in between, the pass starts again
    /// from the first subscription. That is safe because a subscription is
    /// only ever sent the `seq` it expects next, so one that already got the
    /// batch takes nothing the second time.
    ///
    /// Args:
    ///     topic: The topic the records were stored in.
    ///     records: The records as the log stored them, oldest first.
    ///     frames: Each record's `message` frame, or `None` to have it built
    ///         the first time it is sent. As long as `records`.
    ///     progress: How far an earlier call got. Start with the default.
    ///     now_ms: The current time, recorded as the send time for retries.
    ///     hold: About how long one call may take.
    ///     outcome: Gains the cursors that moved, and the clients newly
    ///         skipped for a full queue, which need a catch-up once it drains.
    ///
    /// Returns:
    ///     True once every subscription has been offered the batch.
    #[allow(clippy::too_many_arguments)]
    pub fn deliver_batch(
        &self,
        topic: &str,
        records: &[Record],
        frames: &mut [Option<WsMessage>],
        progress: &mut DeliverProgress,
        now_ms: i64,
        hold: Duration,
        outcome: &mut DeliverOutcome,
    ) -> bool {
        let max_inflight = self.settings.max_inflight;
        let Some(cell) = self.topics.get(topic) else {
            return true;
        };
        let mut guard = cell.lock();
        let topic = &mut *guard;
        if let Some(newest) = records.last() {
            topic.last_seq = topic.last_seq.max(newest.seq);
        }
        if progress.epoch != topic.epoch {
            progress.epoch = topic.epoch;
            progress.position = 0;
        }
        let Topic {
            subscribers,
            groups,
            name,
            ..
        } = topic;
        let held = std::time::Instant::now();
        let mut offers = 0;
        for (subscriber, state) in subscribers.iter_mut().skip(progress.position) {
            progress.position += 1;
            let mut group = if groups.is_empty() {
                None
            } else {
                groups.get_mut(subscriber)
            };
            let direct = match group {
                Some(_) => None,
                None => self.clients.get(subscriber),
            };
            let mut sent = false;
            for (record, frame) in records.iter().zip(frames.iter_mut()) {
                if state.next_seq != record.seq {
                    continue;
                }
                let client = match group.as_deref_mut() {
                    Some(group) => pick_member(group, &self.clients),
                    None => direct,
                };
                let Some(client) = client else {
                    break;
                };
                match send_one(state, &client.sender, record, frame, now_ms, max_inflight) {
                    Offer::Sent => {
                        if let Some(group) = group.as_deref_mut()
                            && record.qos == 1
                        {
                            group.owners.insert(record.seq, client.id.clone());
                        }
                        sent = true;
                    }
                    Offer::Busy => {
                        if !state.awaiting_room {
                            state.awaiting_room = true;
                            outcome.backed_up.push(subscriber.clone());
                        }
                        break;
                    }
                    Offer::NotNext | Offer::NoWindow | Offer::Closed => break,
                }
            }
            if sent {
                outcome.cursors.extend(state.take_update(name));
            }
            offers += records.len();
            if offers >= OFFERS_PER_CLOCK_CHECK {
                if held.elapsed() >= hold {
                    return false;
                }
                offers = 0;
            }
        }
        true
    }

    /// Notes that a subscription is being caught up, so the next time its
    /// client's queue fills a new catch-up is arranged.
    ///
    /// Args:
    ///     topic: The topic.
    ///     client_id: The subscribed client.
    pub fn room_restored(&self, topic: &str, client_id: &str) {
        let Some(topic) = self.topics.get(topic) else {
            return;
        };
        if let Some(state) = topic.lock().subscribers.get_mut(client_id) {
            state.awaiting_room = false;
        }
    }

    /// Notes that a subscription is behind the log only because its client's
    /// outgoing queue is over the soft limit.
    ///
    /// A catch-up can end with every record it read sent and the queue now
    /// full, with no record refused to report it. Without this, nothing
    /// would start the next catch-up when the queue drains.
    ///
    /// Args:
    ///     topic: The topic.
    ///     client_id: The subscribed client.
    ///     last_seq: The log's last `seq`.
    ///
    /// Returns:
    ///     True the first time, so the caller schedules one catch-up for when
    ///     the queue has room. False when the subscription is up to date,
    ///     already waiting, stalled, has a full window, or doesn't exist.
    pub fn mark_awaiting_room(&self, topic: &str, client_id: &str, last_seq: u64) -> bool {
        let max_inflight = self.settings.max_inflight;
        let Some(cell) = self.topics.get(topic) else {
            return false;
        };
        let mut guard = cell.lock();
        let topic = &mut *guard;
        let sender_has_room = match topic.groups.get(client_id) {
            Some(group) => group
                .members
                .iter()
                .filter_map(|member| self.clients.get(member))
                .any(|client| client.sender.has_room()),
            None => match self.clients.get(client_id) {
                Some(client) => client.sender.has_room(),
                None => return false,
            },
        };
        let Some(state) = topic.subscribers.get_mut(client_id) else {
            return false;
        };
        if sender_has_room
            || state.awaiting_room
            || state.next_seq > last_seq
            || !state.has_room(max_inflight)
        {
            return false;
        }
        state.awaiting_room = true;
        true
    }

    /// Reports where a subscription that has room wants records from.
    ///
    /// Args:
    ///     topic: The topic.
    ///     client_id: The subscribed client.
    ///
    /// Returns:
    ///     Its `next_seq`, or `None` when it doesn't exist, is stalled, has a
    ///     full window, or its client's outgoing queue is over the soft limit.
    pub fn wants(&self, topic: &str, client_id: &str) -> Option<u64> {
        let topic = self.topics.get(topic)?.lock();
        let state = topic.subscribers.get(client_id)?;
        let sender_has_room = match topic.groups.get(client_id) {
            Some(group) => group
                .members
                .iter()
                .filter_map(|member| self.clients.get(member))
                .any(|client| client.sender.has_room()),
            None => self.clients.get(client_id)?.sender.has_room(),
        };
        (state.has_room(self.settings.max_inflight) && sender_has_room).then_some(state.next_seq)
    }

    /// Sends records read from the log to one subscription, in order.
    ///
    /// Stops at the first record that isn't the subscription's `next_seq`,
    /// or when its window fills, its client's queue goes over the soft
    /// limit, or its connection is closing.
    ///
    /// Args:
    ///     topic: The topic.
    ///     client_id: The subscribed client.
    ///     records: Consecutive records from the log.
    ///     now_ms: The current time, recorded as the send time for retries.
    ///
    /// Returns:
    ///     How many records were sent, the cursor to store if it moved, and
    ///     whether it stopped for a full queue with nobody yet waiting on it
    ///     (the caller then arranges a catch-up once the queue drains).
    pub fn send_records(
        &self,
        topic: &str,
        client_id: &str,
        records: &[Record],
        now_ms: i64,
    ) -> (usize, Option<CursorUpdate>, bool) {
        let max_inflight = self.settings.max_inflight;
        let Some(cell) = self.topics.get(topic) else {
            return (0, None, false);
        };
        let mut guard = cell.lock();
        let topic = &mut *guard;
        let Topic {
            subscribers,
            groups,
            name,
            ..
        } = topic;
        let Some(state) = subscribers.get_mut(client_id) else {
            return (0, None, false);
        };
        let mut group = groups.get_mut(client_id);
        let mut sent = 0;
        let mut backed_up = false;
        for record in records {
            let client = match group.as_deref_mut() {
                Some(group) => pick_member(group, &self.clients),
                None => self.clients.get(client_id),
            };
            let Some(client) = client else {
                break;
            };
            match send_one(
                state,
                &client.sender,
                record,
                &mut None,
                now_ms,
                max_inflight,
            ) {
                Offer::Sent => {
                    if let Some(group) = group.as_deref_mut()
                        && record.qos == 1
                    {
                        group.owners.insert(record.seq, client.id.clone());
                    }
                    sent += 1;
                }
                Offer::Busy => {
                    backed_up = !state.awaiting_room;
                    state.awaiting_room = true;
                    break;
                }
                _ => break,
            }
        }
        (sent, state.take_update(name), backed_up)
    }

    /// Moves a subscription past records that were trimmed before it got them.
    ///
    /// Args:
    ///     topic: The topic.
    ///     client_id: The subscribed client.
    ///     seq: The oldest `seq` still in the log.
    ///
    /// Returns:
    ///     The cursor to store if it moved.
    pub fn skip_to(&self, topic: &str, client_id: &str, seq: u64) -> Option<CursorUpdate> {
        let mut guard = self.topics.get(topic)?.lock();
        let topic = &mut *guard;
        let state = topic.subscribers.get_mut(client_id)?;
        state.next_seq = state.next_seq.max(seq);
        state.take_update(&topic.name)
    }

    /// Records a client's acknowledgement of one record.
    ///
    /// Only a record in flight to this client on this topic is accepted. An
    /// accepted ACK also lifts a stall and gives the remaining in-flight
    /// records a fresh set of retries.
    ///
    /// Args:
    ///     client_id: The acknowledging client.
    ///     topic: The topic the record was delivered on.
    ///     seq: The acknowledged record.
    ///     now_ms: The current time, used as the new send time when a stall is lifted.
    ///
    /// Returns:
    ///     Whether it was accepted, the cursor to store, and whether the
    ///     writer should catch the subscription up.
    pub fn ack(&self, client_id: &str, topic: &str, seq: u64, now_ms: i64) -> AckOutcome {
        let max_inflight = self.settings.max_inflight;
        let Some(cell) = self.topics.get(topic) else {
            return AckOutcome::default();
        };
        let mut guard = cell.lock();
        let topic = &mut *guard;
        let own = topic
            .subscribers
            .get(client_id)
            .is_some_and(|state| state.inflight.contains_key(&seq));
        let subscriber = if own {
            Some(client_id.to_string())
        } else {
            topic
                .groups
                .iter()
                .find(|(_, group)| group.owners.get(&seq).is_some_and(|m| m == client_id))
                .map(|(id, _)| id.clone())
        };
        let Some(subscriber) = subscriber else {
            debug!(client = %client_id, topic = %topic.name, seq, "ignored ACK for a record not in flight to this client");
            return AckOutcome::default();
        };
        if let Some(group) = topic.groups.get_mut(&subscriber) {
            group.owners.remove(&seq);
        }
        let Some(state) = topic.subscribers.get_mut(&subscriber) else {
            return AckOutcome::default();
        };
        if state.inflight.remove(&seq).is_none() {
            return AckOutcome::default();
        }
        metrics().acknowledged.add(1, &[]);
        if state.stalled.take().is_some() {
            for pending in state.inflight.values_mut() {
                pending.retries = 0;
                pending.sent_at = now_ms;
            }
        }
        AckOutcome {
            accepted: true,
            cursor: state.take_update(&topic.name),
            catch_up: state.has_room(max_inflight) && state.next_seq <= topic.last_seq,
            subscriber: Some(subscriber),
        }
    }

    /// Removes a disconnected client and all its subscriptions.
    ///
    /// In-flight records are forgotten. For a durable session they are sent
    /// again when it reconnects, because its stored cursor is below them.
    ///
    /// Args:
    ///     client_id: The id of the client to remove.
    ///
    /// Returns:
    ///     The durable session the client held, if any.
    pub fn cleanup_client(&mut self, client_id: &SubscriberId) -> Option<String> {
        let session = self.clients.remove(client_id).and_then(|c| c.session);
        self.patterns.remove(client_id);
        let now_ms = chrono::Utc::now().timestamp_millis();
        for topic in self.topics.values_mut() {
            let topic = topic.get_mut();
            topic.unsubscribe(client_id);
            leave_groups(topic, client_id, &self.clients, now_ms);
        }
        info!(client = %client_id, "cleaned up client");
        session
    }

    /// Resends overdue QoS 1 records and stalls subscriptions out of retries, in one pass.
    ///
    /// A record is overdue when more than `ack_timeout_ms` has passed since
    /// it was last sent to that subscription. It is resent only to that
    /// subscription. A record already resent `max_retries` times stalls its
    /// subscription instead: the client is sent a `stalled` frame and
    /// nothing more is sent to that subscription until it acknowledges
    /// something or subscribes again. With `dead_letter_topic` set (and on
    /// any topic but that one), the record is instead dropped from the
    /// subscription's window and queued for `take_dead_letters`, and the
    /// subscription carries on. `SharedBroker::run_retry_loop` calls
    /// this on a timer; tests call it directly with a chosen time.
    ///
    /// Args:
    ///     now_ms: The current time in milliseconds since the Unix epoch.
    ///
    /// Returns:
    ///     How many records were resent and how many subscriptions stalled.
    pub fn retry_overdue(&mut self, now_ms: i64) -> RetryOutcome {
        let timeout = i64::try_from(self.settings.ack_timeout_ms).unwrap_or(i64::MAX);
        let max_retries = self.settings.max_retries;
        let max_inflight = self.settings.max_inflight;
        let dead_letter_topic = self.settings.dead_letter_topic.as_str();
        let mut outcome = RetryOutcome {
            resent: 0,
            stalled: 0,
            dead_lettered: 0,
        };
        for topic in self.topics.values_mut() {
            let topic = topic.get_mut();
            let give_up = !dead_letter_topic.is_empty() && topic.name != dead_letter_topic;
            let Topic {
                subscribers,
                groups,
                name,
                last_seq,
                ..
            } = topic;
            for (client_id, state) in subscribers.iter_mut() {
                if state.stalled.is_some() {
                    continue;
                }
                let group = groups.get(client_id);
                let mut expired = Vec::new();
                for (&seq, pending) in state.inflight.iter_mut() {
                    if now_ms.saturating_sub(pending.sent_at) <= timeout {
                        continue;
                    }
                    let holder = match group {
                        Some(group) => group.owners.get(&seq),
                        None => Some(client_id),
                    };
                    let Some(client) = holder.and_then(|id| self.clients.get(id)) else {
                        continue;
                    };
                    if pending.retries >= max_retries {
                        if give_up {
                            expired.push((seq, client.id.clone(), client.username.clone()));
                            continue;
                        }
                        state.stalled = Some(seq);
                        outcome.stalled += 1;
                        warn!(client = %client_id, topic = %name, seq, "subscription stalled after max retries");
                        let frame = ServerFrame::event(ServerMessage::Stalled(Stalled {
                            topic: name.clone(),
                            seq,
                        }));
                        if let Some(ws) = to_ws(&frame) {
                            let _ = client.sender.send(ws);
                        }
                        break;
                    }
                    pending.retries += 1;
                    pending.sent_at = now_ms;
                    if let Some(ws) = to_ws(&delivery(&pending.record)) {
                        let _ = client.sender.send(ws);
                    }
                    outcome.resent += 1;
                }
                if expired.is_empty() {
                    continue;
                }
                for (seq, holder, username) in expired {
                    if let Some(pending) = state.inflight.remove(&seq) {
                        warn!(client = %holder, topic = %name, seq, "giving up on a record after max retries");
                        outcome.dead_lettered += 1;
                        self.dead.letters.push(DeadLetter {
                            record: pending.record,
                            client_id: holder,
                            username,
                        });
                    }
                }
                self.dead.cursors.extend(state.take_update(name));
                if state.has_room(max_inflight) && state.next_seq <= *last_seq {
                    self.dead.catch_up.push((name.clone(), client_id.clone()));
                }
            }
            for (group_id, group) in groups.iter_mut() {
                if let Some(state) = subscribers.get(group_id) {
                    group
                        .owners
                        .retain(|seq, _| state.inflight.contains_key(seq));
                }
            }
        }
        metrics().redelivered.add(outcome.resent as u64, &[]);
        metrics().stalled.add(outcome.stalled as u64, &[]);
        metrics()
            .dead_lettered
            .add(outcome.dead_lettered as u64, &[]);
        outcome
    }

    /// Hands over the records given up on since the last call, with the
    /// cursors to store and the subscriptions to catch up.
    ///
    /// Returns:
    ///     The dead letters, leaving none behind.
    pub fn take_dead_letters(&mut self) -> DeadLetters {
        std::mem::take(&mut self.dead)
    }
}

/// Picks the member of a shared subscription to send the next record to:
/// the next one in turn whose outgoing queue has room, or failing that the
/// next one in turn at all, whose full queue then holds the group back.
///
/// Args:
///     group: The group.
///     clients: The registered clients.
///
/// Returns:
///     The member's client, or `None` when the group has no connected member.
fn pick_member<'a>(
    group: &mut Group,
    clients: &'a FastMap<SubscriberId, Client>,
) -> Option<&'a Client> {
    let count = group.members.len();
    let mut fallback = None;
    for offset in 0..count {
        let index = (group.next + offset) % count;
        let Some(client) = clients.get(&group.members[index]) else {
            continue;
        };
        if client.sender.closing().is_none() && client.sender.has_room() {
            group.next = (index + 1) % count;
            return Some(client);
        }
        fallback = fallback.or(Some(client));
    }
    fallback
}

/// Removes a client from every shared subscription on a topic. Records it
/// was sent and hadn't acknowledged go to another member at once, or wait
/// in the group's window for the next member when there is none.
///
/// Args:
///     topic: The topic.
///     client_id: The leaving client.
///     clients: The registered clients.
///     now_ms: The current time, for the records handed over.
fn leave_groups(
    topic: &mut Topic,
    client_id: &SubscriberId,
    clients: &FastMap<SubscriberId, Client>,
    now_ms: i64,
) {
    let Topic {
        subscribers,
        groups,
        ..
    } = topic;
    for (group_id, group) in groups.iter_mut() {
        let before = group.members.len();
        group.members.retain(|member| member != client_id);
        if group.members.len() == before {
            continue;
        }
        group.next = 0;
        let orphaned: Vec<u64> = group
            .owners
            .iter()
            .filter(|(_, owner)| *owner == client_id)
            .map(|(seq, _)| *seq)
            .collect();
        let Some(state) = subscribers.get_mut(group_id) else {
            continue;
        };
        for seq in orphaned {
            group.owners.remove(&seq);
            let Some(pending) = state.inflight.get_mut(&seq) else {
                continue;
            };
            let Some(heir) = pick_member(group, clients) else {
                continue;
            };
            if let Some(ws) = to_ws(&delivery(&pending.record)) {
                let _ = heir.sender.send(ws);
            }
            pending.sent_at = now_ms;
            pending.retries = 0;
            group.owners.insert(seq, heir.id.clone());
        }
    }
}

/// Offers one record to one subscription: sends it if it is the next one
/// the subscription expects, its window has room, and its client's queue is
/// under the soft limit.
///
/// A QoS 1 record goes into the subscription's window; a QoS 0 record is
/// done once sent.
///
/// The record is serialised the first time it is sent and the frame is kept
/// in `frame`, so a fan-out to many subscriptions serialises it once and
/// shares the bytes.
///
/// Args:
///     state: The subscription's delivery state.
///     sender: The client's outgoing queue.
///     record: The record.
///     frame: The record's `message` frame once it has been serialised.
///         Start with `None` for each record.
///     now_ms: The send time, for retries.
///     max_inflight: The window size.
///
/// Returns:
///     What happened.
fn send_one(
    state: &mut DeliveryState,
    sender: &Outbox,
    record: &Record,
    frame: &mut Option<WsMessage>,
    now_ms: i64,
    max_inflight: usize,
) -> Offer {
    if state.next_seq != record.seq {
        return Offer::NotNext;
    }
    if !state.has_room(max_inflight) {
        return Offer::NoWindow;
    }
    if sender.closing().is_some() {
        return Offer::Closed;
    }
    if !sender.has_room() {
        return Offer::Busy;
    }
    if frame.is_none() {
        *frame = delivery_ws(record);
    }
    let Some(ws) = frame.clone() else {
        return Offer::Closed;
    };
    if sender.send(ws).is_err() {
        return Offer::Closed;
    }
    state.next_seq = record.seq + 1;
    metrics().delivered.add(1, &[]);
    if record.qos == 1 {
        state.inflight.insert(
            record.seq,
            InFlight {
                record: record.clone(),
                sent_at: now_ms,
                retries: 0,
            },
        );
    }
    Offer::Sent
}
