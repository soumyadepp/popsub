//! The Pusher protocol over WebSocket, for running the same loads against Soketi.
//!
//! Pusher clients may only publish as client events on private channels, so every topic maps
//! to a private channel and every connection subscribes with a signature computed from the
//! app secret, as an app's auth endpoint would. A client event isn't delivered back to its
//! sender and gets no reply, so Soketi has no confirmed publishes, and it keeps no history.

use std::sync::Arc;

use futures_util::stream::{SplitSink, SplitStream};
use futures_util::{SinkExt, StreamExt};
use hmac::{Hmac, Mac};
use sha2::Sha256;
use tokio::sync::watch;
use tokio::time::sleep;
use tokio_tungstenite::tungstenite::Message;

use crate::conn::{self, Socket};
use crate::load::{
    Clock, Outlet, Publisher, PublisherSpec, Replies, SubscriberSpec, SubscriberStats, Totals,
    Window, pace, padding, stamp,
};

/// The default app's key, which Soketi creates unless told otherwise.
pub const APP_KEY: &str = "app-key";

/// The default app's secret, used to sign private channel subscriptions.
pub const APP_SECRET: &str = "app-secret";

/// The event name client events are sent under.
const EVENT: &str = "client-msg";

/// Maps a benchmark topic to a private channel name, which may not contain `/`.
///
/// Args:
///     topic: The topic, such as `bench/one-topic/all/0`.
///
/// Returns:
///     The channel, such as `private-bench-one-topic-all-0`.
pub fn channel(topic: &str) -> String {
    format!("private-{}", topic.replace('/', "-"))
}

/// Signs a private channel subscription the way an app's auth endpoint does.
///
/// Args:
///     socket_id: The connection's socket id.
///     channel: The private channel.
///
/// Returns:
///     The `auth` field: the app key, a colon, and the hex HMAC-SHA256 of
///     `socket_id:channel` under the app secret.
pub fn auth(socket_id: &str, channel: &str) -> String {
    let mut mac =
        Hmac::<Sha256>::new_from_slice(APP_SECRET.as_bytes()).expect("HMAC takes any key length");
    mac.update(format!("{socket_id}:{channel}").as_bytes());
    format!("{APP_KEY}:{}", hex::encode(mac.finalize().into_bytes()))
}

/// A Pusher connection and the socket id the server gave it.
pub struct PusherConn {
    socket: Socket,
    socket_id: String,
}

/// Opens a connection and waits for `pusher:connection_established`.
///
/// Args:
///     address: The server's `host:port`.
///
/// Returns:
///     The connection and its socket id.
///
/// Raises:
///     String: When the socket can't be opened or the server's greeting is missing.
pub async fn connect(address: &str) -> Result<PusherConn, String> {
    let url = format!("ws://{address}/app/{APP_KEY}?protocol=7&client=popsub-bench&version=1");
    let mut socket = conn::connect(&url).await?;
    while let Some(frame) = socket.next().await {
        let Message::Text(text) = frame.map_err(|e| e.to_string())? else {
            continue;
        };
        if text.contains("pusher:connection_established") {
            let start = text
                .find("socket_id")
                .ok_or("the greeting has no socket id")?;
            let id: String = text[start + 9..]
                .chars()
                .skip_while(|c| !c.is_ascii_digit())
                .take_while(|c| c.is_ascii_digit() || *c == '.')
                .collect();
            return Ok(PusherConn {
                socket,
                socket_id: id,
            });
        }
        if text.contains("pusher:error") {
            return Err(format!("Soketi refused the connection: {text}"));
        }
    }
    Err("the connection closed before Soketi's greeting".to_string())
}

/// Subscribes a connection to a topic's private channel and waits for the confirmation.
///
/// Args:
///     conn: A connection.
///     topic: The benchmark topic.
///
/// Raises:
///     String: When the server refuses the subscription or the socket fails.
pub async fn subscribe_to(conn: &mut PusherConn, topic: &str) -> Result<(), String> {
    let channel = channel(topic);
    let request = format!(
        r#"{{"event":"pusher:subscribe","data":{{"channel":"{channel}","auth":"{}"}}}}"#,
        auth(&conn.socket_id, &channel)
    );
    conn.socket
        .send(Message::text(request))
        .await
        .map_err(|e| e.to_string())?;
    while let Some(frame) = conn.socket.next().await {
        let Message::Text(text) = frame.map_err(|e| e.to_string())? else {
            continue;
        };
        if text.contains("subscription_succeeded") {
            return Ok(());
        }
        if text.contains("subscription_error") || text.contains("pusher:error") {
            return Err(format!("Soketi refused the subscription: {text}"));
        }
    }
    Err("the connection closed before the subscription was confirmed".to_string())
}

/// Finds a client event's data in a frame, the payload as the benchmark wrote it.
///
/// Args:
///     text: One frame from the server.
///
/// Returns:
///     The data string's bytes, or `None` when the frame isn't a client event.
pub fn event_data(text: &str) -> Option<&[u8]> {
    if !text.contains(EVENT) {
        return None;
    }
    let start = text.find("\"data\":\"")? + 8;
    let length = text[start..].find('"')?;
    Some(&text.as_bytes()[start..start + length])
}

/// The writing half of a publisher's socket, with the start of a client event per topic.
struct PusherOutlet {
    sink: SplitSink<Socket, Message>,
    heads: Vec<String>,
    padding: String,
}

impl Outlet for PusherOutlet {
    /// Queues one client event.
    ///
    /// Args:
    ///     topic: Which topic to publish to.
    ///     stamp_ns: The send time to write into the payload.
    ///     id: Unused: client events get no reply.
    ///
    /// Returns:
    ///     False when the socket has failed.
    async fn feed(&mut self, topic: usize, stamp_ns: u64, id: Option<u64>) -> bool {
        let _ = id;
        let Some(head) = self.heads.get(topic) else {
            return false;
        };
        let frame = format!("{head}\"{}{}\"}}", stamp(stamp_ns), self.padding);
        self.sink.feed(Message::text(frame)).await.is_ok()
    }

    /// Flushes the socket.
    ///
    /// Returns:
    ///     False when the socket has failed.
    async fn flush(&mut self) -> bool {
        self.sink.flush().await.is_ok()
    }
}

/// Publishes client events to Soketi until the window ends. The connection must already be
/// subscribed to every topic it publishes to, which Pusher requires of client events.
///
/// Args:
///     conn: A connection subscribed to the publisher's topics.
///     spec: The topics, pacing and payload size.
///     clock: The run's clock.
///     window: The measurement window.
///     totals: The group's totals.
///
/// Returns:
///     The stopped publisher, to be kept until the run has drained.
pub async fn publish(
    conn: PusherConn,
    spec: PublisherSpec,
    clock: Clock,
    window: Window,
    totals: Arc<Totals>,
) -> Publisher {
    let (sink, stream) = conn.socket.split();
    let mut outlet = PusherOutlet {
        sink,
        heads: spec
            .topics
            .iter()
            .map(|topic| {
                format!(
                    "{{\"event\":\"{EVENT}\",\"channel\":\"{}\",\"data\":",
                    channel(topic)
                )
            })
            .collect(),
        padding: padding(spec.payload_bytes),
    };
    let replies = Replies::new(spec.mode);
    let reader = tokio::spawn(read_errors(stream, replies.clone()));
    let sent = pace(&mut outlet, &spec, clock, window, &totals, &replies).await;
    Publisher::new(sent, replies, spec.mode, reader, outlet.sink)
}

/// Reads a publisher's socket until it closes, counting the errors Soketi reports.
///
/// Args:
///     stream: The reading half of the publisher's socket.
///     replies: Where errors are counted.
async fn read_errors(mut stream: SplitStream<Socket>, replies: Replies) {
    while let Some(Ok(frame)) = stream.next().await {
        if let Message::Text(text) = frame
            && text.contains("pusher:error")
        {
            replies.error();
        }
    }
}

/// Reads client events on a subscribed connection until told to stop, answering pings.
///
/// Args:
///     conn: A connection that is already subscribed.
///     spec: Whether to record latency or read slowly. Pusher has no acknowledgements.
///     clock: The run's clock.
///     window: The measurement window.
///     totals: The group's totals, when this subscriber counts towards them.
///     stop: Becomes true when the run has drained.
///
/// Returns:
///     What the subscriber counted.
pub async fn subscribe(
    conn: PusherConn,
    spec: SubscriberSpec,
    clock: Clock,
    window: Window,
    totals: Option<Arc<Totals>>,
    mut stop: watch::Receiver<bool>,
) -> SubscriberStats {
    let PusherConn { mut socket, .. } = conn;
    let mut stats = SubscriberStats::new(&spec);
    loop {
        let frame = tokio::select! {
            biased;
            _ = stop.changed() => break,
            frame = socket.next() => frame,
        };
        let text = match frame {
            Some(Ok(Message::Text(text))) => text,
            Some(Ok(_)) => continue,
            Some(Err(_)) | None => break,
        };
        if let Some(payload) = event_data(text.as_str()) {
            stats.delivery(payload, clock, window, totals.as_deref());
            if let Some(delay) = spec.delay {
                sleep(delay).await;
            }
        } else if text.contains("pusher:ping") {
            let pong = r#"{"event":"pusher:pong","data":{}}"#;
            if socket.send(Message::text(pong)).await.is_err() {
                break;
            }
        } else if text.contains("pusher:error") {
            stats.errors += 1;
        }
    }
    stats
}
