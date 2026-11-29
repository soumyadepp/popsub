//! Centrifugo's client protocol: JSON commands over WebSocket, for running the same loads
//! against `centrifugo`.
//!
//! The server runs with history kept in memory for every channel (`history_size` and
//! `history_ttl`), the closest Centrifugo comes without Redis to PopSub keeping every message,
//! and with a 1 GiB queue per client (`queue_max_size`): the default 1 MiB disconnects a
//! subscriber that falls behind, so flat-out loads would measure disconnections.
//! Clients connect without a token in insecure mode and may publish without subscribing.
//! Every client publish must carry an id, and Centrifugo answers each one, so publishers here
//! always get a reply; it counts as a confirmation only in confirmed scenarios.

use std::sync::Arc;

use futures_util::stream::{SplitSink, SplitStream};
use futures_util::{SinkExt, StreamExt};
use tokio::sync::watch;
use tokio::time::sleep;
use tokio_tungstenite::tungstenite::Message;

use crate::conn::{self, Socket};
use crate::load::{
    Clock, Outlet, Publisher, PublisherSpec, Replies, SubscriberSpec, SubscriberStats, Totals,
    Window, pace, padding, stamp,
};

/// The path Centrifugo serves its WebSocket transport on.
const PATH: &str = "/connection/websocket";

/// Writes Centrifugo's configuration for a benchmark run.
///
/// Args:
///     port: The port to listen on.
///
/// Returns:
///     The configuration file's JSON.
pub fn config(port: u16) -> String {
    format!(
        r#"{{"client":{{"insecure":true,"allowed_origins":["*"],"queue_max_size":1073741824}},"channel":{{"without_namespace":{{"allow_publish_for_client":true,"allow_subscribe_for_client":true,"history_size":1000000,"history_ttl":"300s"}}}},"http_server":{{"address":"127.0.0.1","port":{port}}},"log":{{"level":"error"}}}}"#
    )
}

/// Opens a connection and sends Centrifugo's `connect` command.
///
/// Args:
///     address: The server's `host:port`.
///
/// Returns:
///     A connected socket.
///
/// Raises:
///     String: When the socket can't be opened or the server refuses the connect.
pub async fn connect(address: &str) -> Result<Socket, String> {
    let mut socket = conn::connect(&format!("ws://{address}{PATH}")).await?;
    command(&mut socket, r#"{"id":1,"connect":{}}"#, "connect").await?;
    Ok(socket)
}

/// Subscribes a connection to a channel and waits for the reply.
///
/// Args:
///     socket: A connected socket.
///     channel: The channel, the benchmark's topic name as it is.
///
/// Raises:
///     String: When the server refuses the subscription or the socket fails.
pub async fn subscribe_to(socket: &mut Socket, channel: &str) -> Result<(), String> {
    let request = format!(r#"{{"id":2,"subscribe":{{"channel":"{channel}"}}}}"#);
    command(socket, &request, "subscribe").await
}

/// Sends one command and waits for the reply carrying its result.
///
/// Args:
///     socket: The socket.
///     request: The command's JSON.
///     method: The result field the reply must carry, such as `connect`.
///
/// Raises:
///     String: When the reply is an error, the socket closes, or the write fails.
async fn command(socket: &mut Socket, request: &str, method: &str) -> Result<(), String> {
    socket
        .send(Message::text(request))
        .await
        .map_err(|e| e.to_string())?;
    let wanted = format!("\"{method}\"");
    while let Some(frame) = socket.next().await {
        let frame = frame.map_err(|e| e.to_string())?;
        let Message::Text(text) = frame else {
            continue;
        };
        if text.contains("\"error\"") {
            return Err(format!("Centrifugo refused {method}: {text}"));
        }
        if text.contains(&wanted) {
            return Ok(());
        }
    }
    Err(format!("the connection closed before the {method} reply"))
}

/// Finds a publication's data in one line of a frame, the payload as the benchmark wrote it.
///
/// Args:
///     line: One JSON reply or push.
///
/// Returns:
///     The data string's bytes, or `None` when the line isn't a publication.
pub fn publication_data(line: &str) -> Option<&[u8]> {
    if !line.starts_with("{\"push\"") {
        return None;
    }
    let start = line.find("\"data\":\"")? + 8;
    let length = line[start..].find('"')?;
    Some(&line.as_bytes()[start..start + length])
}

/// The writing half of a publisher's socket, with the start of a `publish` command per topic.
struct CentrifugoOutlet {
    sink: SplitSink<Socket, Message>,
    heads: Vec<String>,
    padding: String,
    next_id: u64,
}

impl Outlet for CentrifugoOutlet {
    /// Queues one `publish` command. Centrifugo requires an id on every client command, so
    /// one is generated when the publish isn't a confirmed one, counting up from 2^31: ids are
    /// 32-bit in Centrifugo's protocol, and confirmed ids count up from 1.
    ///
    /// Args:
    ///     topic: Which topic to publish to.
    ///     stamp_ns: The send time to write into the payload.
    ///     id: Present for confirmed publishes.
    ///
    /// Returns:
    ///     False when the socket has failed.
    async fn feed(&mut self, topic: usize, stamp_ns: u64, id: Option<u64>) -> bool {
        let Some(head) = self.heads.get(topic) else {
            return false;
        };
        let id = id.unwrap_or_else(|| {
            self.next_id += 1;
            self.next_id
        });
        let frame = format!(
            "{{\"id\":{id},{head}\"{}{}\"}}}}",
            stamp(stamp_ns),
            self.padding
        );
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

/// Publishes to Centrifugo until the window ends.
///
/// Args:
///     socket: A connected socket.
///     spec: The topics, pacing and payload size.
///     clock: The run's clock.
///     window: The measurement window.
///     totals: The group's totals.
///
/// Returns:
///     The stopped publisher, to be kept until the run has drained.
pub async fn publish(
    socket: Socket,
    spec: PublisherSpec,
    clock: Clock,
    window: Window,
    totals: Arc<Totals>,
) -> Publisher {
    let (sink, stream) = socket.split();
    let mut outlet = CentrifugoOutlet {
        sink,
        heads: spec
            .topics
            .iter()
            .map(|topic| format!("\"publish\":{{\"channel\":\"{topic}\",\"data\":"))
            .collect(),
        padding: padding(spec.payload_bytes),
        next_id: 1 << 31,
    };
    let replies = Replies::new(spec.mode);
    let reader = tokio::spawn(read_replies(stream, clock, window, replies.clone()));
    let sent = pace(&mut outlet, &spec, clock, window, &totals, &replies).await;
    Publisher::new(sent, replies, spec.mode, reader, outlet.sink)
}

/// Reads a publisher's replies until its socket closes, counting `publish` results and errors.
///
/// Args:
///     stream: The reading half of the publisher's socket.
///     clock: The run's clock.
///     window: The measurement window.
///     replies: Where results and errors are counted.
async fn read_replies(
    mut stream: SplitStream<Socket>,
    clock: Clock,
    window: Window,
    replies: Replies,
) {
    while let Some(Ok(frame)) = stream.next().await {
        let Message::Text(text) = frame else {
            continue;
        };
        for line in text.as_str().split('\n') {
            if line.contains("\"error\"") {
                replies.error();
            } else if line.contains("\"publish\"") {
                replies.confirmed(clock, window);
            }
        }
    }
}

/// Reads publications on a subscribed socket until told to stop, answering Centrifugo's pings.
///
/// Args:
///     socket: A socket that is already subscribed.
///     spec: Whether to record latency or read slowly. Centrifugo has no acknowledgements.
///     clock: The run's clock.
///     window: The measurement window.
///     totals: The group's totals, when this subscriber counts towards them.
///     stop: Becomes true when the run has drained.
///
/// Returns:
///     What the subscriber counted.
pub async fn subscribe(
    mut socket: Socket,
    spec: SubscriberSpec,
    clock: Clock,
    window: Window,
    totals: Option<Arc<Totals>>,
    mut stop: watch::Receiver<bool>,
) -> SubscriberStats {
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
        for line in text.as_str().split('\n') {
            if line == "{}" {
                if socket.send(Message::text("{}")).await.is_err() {
                    return stats;
                }
                continue;
            }
            if line.contains("\"error\"") {
                stats.errors += 1;
            } else if let Some(payload) = publication_data(line) {
                stats.delivery(payload, clock, window, totals.as_deref());
                if let Some(delay) = spec.delay {
                    sleep(delay).await;
                }
            }
        }
    }
    stats
}
