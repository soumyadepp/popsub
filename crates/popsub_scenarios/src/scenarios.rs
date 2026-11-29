//! The scenarios every client library must pass. Each starts its own
//! server and drivers, so a failure can't leak into the next one.

use std::future::Future;
use std::pin::Pin;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::driver::{Driver, connect_args, token_connect_args};
use crate::server::{Backend, ScenarioServer};

/// How long to wait for an event that should arrive.
const WAIT: Duration = Duration::from_secs(5);

/// How long to watch for something that should not happen.
const QUIET: Duration = Duration::from_millis(800);

/// What a scenario returns: nothing, or why it failed.
pub type Outcome = Result<(), String>;

/// A scenario: given the driver command, runs to an outcome.
pub type Scenario = fn(String) -> Pin<Box<dyn Future<Output = Outcome> + Send>>;

/// Every scenario, by name, in the order they run.
pub const SCENARIOS: &[(&str, Scenario)] = &[
    ("connect_rejects_bad_credentials", |d| {
        Box::pin(connect_rejects_bad_credentials(d))
    }),
    ("publish_and_receive", |d| Box::pin(publish_and_receive(d))),
    ("replay_last", |d| Box::pin(replay_last(d))),
    ("unsubscribe_stops_delivery", |d| {
        Box::pin(unsubscribe_stops_delivery(d))
    }),
    ("server_errors_have_codes", |d| {
        Box::pin(server_errors_have_codes(d))
    }),
    ("reconnect_resubscribes_without_gaps", |d| {
        Box::pin(reconnect_resubscribes_without_gaps(d))
    }),
    ("confirmed_publish_is_resent_once", |d| {
        Box::pin(confirmed_publish_is_resent_once(d))
    }),
    ("manual_ack_redelivery_is_deduplicated", |d| {
        Box::pin(manual_ack_redelivery_is_deduplicated(d))
    }),
    ("durable_session_resumes_after_restart", |d| {
        Box::pin(durable_session_resumes_after_restart(d))
    }),
    ("durable_session_keeps_messages_for_a_new_process", |d| {
        Box::pin(durable_session_keeps_messages_for_a_new_process(d))
    }),
    ("held_session_topics_wait_for_the_application", |d| {
        Box::pin(held_session_topics_wait_for_the_application(d))
    }),
    ("taken_over_session_stops_the_old_client", |d| {
        Box::pin(taken_over_session_stops_the_old_client(d))
    }),
    ("disabled_account_stops_its_client", |d| {
        Box::pin(disabled_account_stops_its_client(d))
    }),
    ("revoked_access_ends_the_subscription", |d| {
        Box::pin(revoked_access_ends_the_subscription(d))
    }),
    ("admin_round_trip", |d| Box::pin(admin_round_trip(d))),
    ("topic_admin_round_trip", |d| {
        Box::pin(topic_admin_round_trip(d))
    }),
    ("backup_round_trip", |d| Box::pin(backup_round_trip(d))),
    ("token_provider_renews_before_expiry", |d| {
        Box::pin(token_provider_renews_before_expiry(d))
    }),
    ("token_provider_reconnects_with_a_fresh_token", |d| {
        Box::pin(token_provider_reconnects_with_a_fresh_token(d))
    }),
    ("wildcard_subscription_follows_topics", |d| {
        Box::pin(wildcard_subscription_follows_topics(d))
    }),
    ("shared_subscription_splits_messages", |d| {
        Box::pin(shared_subscription_splits_messages(d))
    }),
    ("wildcard_subscription_can_be_replaced", |d| {
        Box::pin(wildcard_subscription_can_be_replaced(d))
    }),
    ("shared_subscription_rejoins_after_reconnect", |d| {
        Box::pin(shared_subscription_rejoins_after_reconnect(d))
    }),
    ("bytes_survive_publish_and_replay", |d| {
        Box::pin(bytes_survive_publish_and_replay(d))
    }),
];

/// Fails the scenario unless a condition holds.
///
/// Args:
///     condition: The condition.
///     why: What was expected, with what happened.
///
/// Raises:
///     String: `why`, when the condition is false.
fn check(condition: bool, why: impl FnOnce() -> String) -> Outcome {
    if condition { Ok(()) } else { Err(why()) }
}

/// Starts a driver and connects it.
///
/// Args:
///     command: The driver command.
///     name: A name for messages.
///     args: The `connect` arguments.
///
/// Returns:
///     The connected driver.
///
/// Raises:
///     String: When it can't start or connect.
async fn connected(command: &str, name: &str, args: Value) -> Result<Driver, String> {
    let driver = Driver::spawn(command, name)?;
    driver.ok("connect", args).await?;
    Ok(driver)
}

/// Connects a driver as the default admin.
///
/// Args:
///     command: The driver command.
///     server: The server.
///     name: A name for messages.
///
/// Returns:
///     The connected driver.
///
/// Raises:
///     String: When it can't start or connect.
async fn admin(command: &str, server: &ScenarioServer, name: &str) -> Result<Driver, String> {
    connected(
        command,
        name,
        connect_args(&server.url(), "admin", "password"),
    )
    .await
}

/// Waits until the broker has no QoS 1 message in flight.
///
/// Args:
///     server: The server.
///
/// Raises:
///     String: When messages are still in flight after five seconds.
async fn nothing_in_flight(server: &ScenarioServer) -> Outcome {
    let deadline = Instant::now() + WAIT;
    while Instant::now() < deadline {
        if server.broker().stats().in_flight == 0 {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    Err(format!(
        "{} messages still unacknowledged on the server",
        server.broker().stats().in_flight
    ))
}

/// Checks that a rejected login fails `connect` with `invalid_credentials`
/// at once, without retrying.
///
/// Args:
///     command: The driver command.
///
/// Raises:
///     String: Why it failed.
async fn connect_rejects_bad_credentials(command: String) -> Outcome {
    let server = ScenarioServer::start(Backend::Memory).await?;
    let client = Driver::spawn(&command, "client")?;
    let mut args = connect_args(&server.url(), "admin", "not-the-password");
    args["reconnect"]["max_attempts"] = json!(10);
    let started = Instant::now();
    let error = client.fails("connect", args).await?;
    check(
        error["kind"] == "server" && error["code"] == "invalid_credentials",
        || format!("expected a server error invalid_credentials, got {error}"),
    )?;
    check(started.elapsed() < Duration::from_secs(3), || {
        format!(
            "a rejected login took {:?}; it shouldn't retry",
            started.elapsed()
        )
    })
}

/// Checks a confirmed publish's result and delivery, and a QoS 0 publish.
///
/// Args:
///     command: The driver command.
///
/// Raises:
///     String: Why it failed.
async fn publish_and_receive(command: String) -> Outcome {
    let server = ScenarioServer::start(Backend::Memory).await?;
    let client = admin(&command, &server, "client").await?;
    client
        .ok("subscribe", json!({"topic": "chat", "from": "new"}))
        .await?;
    let published = client
        .ok(
            "publish_confirmed",
            json!({"topic": "chat", "payload": "hello"}),
        )
        .await?;
    check(published["seq"] == 1, || {
        format!("the first publish should be seq 1: {published}")
    })?;
    check(
        published["message_id"]
            .as_str()
            .is_some_and(|id| !id.is_empty()),
        || format!("publish_confirmed returned no message_id: {published}"),
    )?;
    let message = client
        .event(WAIT, "the confirmed message", |e| {
            e["event"] == "message" && e["topic"] == "chat"
        })
        .await?;
    check(
        message["seq"] == 1
            && message["payload"] == "hello"
            && message["qos"] == 1
            && message["message_id"] == published["message_id"],
        || format!("unexpected message {message} for {published}"),
    )?;
    client
        .ok("publish", json!({"topic": "chat", "payload": "quick"}))
        .await?;
    let quick = client
        .event(WAIT, "the QoS 0 message", |e| {
            e["event"] == "message" && e["topic"] == "chat"
        })
        .await?;
    check(
        quick["seq"] == 2 && quick["payload"] == "quick" && quick["qos"] == 0,
        || format!("unexpected QoS 0 message {quick}"),
    )
}

/// Checks that subscribing with `{"last": 3}` replays exactly the last
/// three messages, in order.
///
/// Args:
///     command: The driver command.
///
/// Raises:
///     String: Why it failed.
async fn replay_last(command: String) -> Outcome {
    let server = ScenarioServer::start(Backend::Memory).await?;
    for n in 1..=5 {
        server.publish("history", &format!("m{n}"), 0).await?;
    }
    let client = admin(&command, &server, "client").await?;
    client
        .ok(
            "subscribe",
            json!({"topic": "history", "from": {"last": 3}}),
        )
        .await?;
    let seqs = client.messages("history", 3, WAIT).await;
    check(seqs == [3, 4, 5], || {
        format!("expected seqs [3, 4, 5], got {seqs:?}")
    })?;
    let extra = client.messages("history", 1, QUIET).await;
    check(extra.is_empty(), || {
        format!("unexpected extra messages {extra:?}")
    })
}

/// Checks that nothing arrives on a topic after unsubscribing from it.
///
/// Args:
///     command: The driver command.
///
/// Raises:
///     String: Why it failed.
async fn unsubscribe_stops_delivery(command: String) -> Outcome {
    let server = ScenarioServer::start(Backend::Memory).await?;
    let client = admin(&command, &server, "client").await?;
    client
        .ok("subscribe", json!({"topic": "news", "from": "new"}))
        .await?;
    server.publish("news", "before", 1).await?;
    let before = client.messages("news", 1, WAIT).await;
    check(before == [1], || {
        format!("expected [1] before unsubscribing, got {before:?}")
    })?;
    client.ok("unsubscribe", json!({"topic": "news"})).await?;
    server.publish("news", "after", 1).await?;
    let after = client.messages("news", 1, QUIET).await;
    check(after.is_empty(), || {
        format!("got {after:?} after unsubscribing")
    })?;
    nothing_in_flight(&server).await
}

/// Checks that refusals reach the application as server errors with their
/// codes: an invalid topic, a missing user, a forbidden admin request and a
/// publish without permission.
///
/// Args:
///     command: The driver command.
///
/// Raises:
///     String: Why it failed.
async fn server_errors_have_codes(command: String) -> Outcome {
    let server = ScenarioServer::start(Backend::Memory).await?;
    let boss = admin(&command, &server, "admin").await?;
    let expect = |error: &Value, code: &str| {
        check(error["kind"] == "server" && error["code"] == code, || {
            format!("expected a server error {code}, got {error}")
        })
    };
    expect(
        &boss
            .fails("subscribe", json!({"topic": "bad/#/more", "from": "new"}))
            .await?,
        "invalid_topic",
    )?;
    expect(
        &boss
            .fails(
                "admin",
                json!({"method": "get_user", "params": {"username": "nobody"}}),
            )
            .await?,
        "user_not_found",
    )?;
    boss.ok(
        "admin",
        json!({"method": "create_user", "params": {"username": "nora", "password": "nora-password-1", "role": {"kind": "user"}}}),
    )
    .await?;
    let nora = connected(
        &command,
        "nora",
        connect_args(&server.url(), "nora", "nora-password-1"),
    )
    .await?;
    expect(
        &nora
            .fails(
                "publish_confirmed",
                json!({"topic": "secret", "payload": "x"}),
            )
            .await?,
        "not_authorized",
    )?;
    expect(
        &nora
            .fails("admin", json!({"method": "list_users", "params": {}}))
            .await?,
        "forbidden",
    )
}

/// Checks that after the connection drops, the client reconnects,
/// resubscribes from the next message it expects, and receives what was
/// published while it was away exactly once, in order.
///
/// Args:
///     command: The driver command.
///
/// Raises:
///     String: Why it failed.
async fn reconnect_resubscribes_without_gaps(command: String) -> Outcome {
    let mut server = ScenarioServer::start(Backend::Memory).await?;
    let client = admin(&command, &server, "client").await?;
    client
        .ok("subscribe", json!({"topic": "feed", "from": "new"}))
        .await?;
    for n in 1..=3 {
        server.publish("feed", &format!("m{n}"), 1).await?;
    }
    let first = client.messages("feed", 3, WAIT).await;
    check(first == [1, 2, 3], || {
        format!("expected [1, 2, 3], got {first:?}")
    })?;
    server.pause().await;
    let down = client
        .event(WAIT, "a disconnected event", |e| {
            e["event"] == "disconnected"
        })
        .await?;
    check(down["reconnecting"] == true, || {
        format!("the client should reconnect after going_away: {down}")
    })?;
    for n in 4..=6 {
        server.publish("feed", &format!("m{n}"), 1).await?;
    }
    server.resume().await?;
    client
        .event(WAIT, "a connected event", |e| e["event"] == "connected")
        .await?;
    let missed = client.messages("feed", 3, WAIT).await;
    check(missed == [4, 5, 6], || {
        format!("expected the missed [4, 5, 6] after reconnecting, got {missed:?}")
    })?;
    server.publish("feed", "m7", 1).await?;
    let rest = client
        .messages("feed", 2, QUIET.max(Duration::from_secs(1)))
        .await;
    check(rest == [7], || {
        format!("expected only [7] afterwards, got {rest:?}")
    })?;
    nothing_in_flight(&server).await
}

/// Checks that a confirmed publish made while disconnected is sent after
/// reconnecting, confirmed, and stored once.
///
/// Args:
///     command: The driver command.
///
/// Raises:
///     String: Why it failed.
async fn confirmed_publish_is_resent_once(command: String) -> Outcome {
    let mut server = ScenarioServer::start(Backend::Memory).await?;
    let client = admin(&command, &server, "client").await?;
    server.pause().await;
    client
        .event(WAIT, "a disconnected event", |e| {
            e["event"] == "disconnected"
        })
        .await?;
    let publish = client.send(
        "publish_confirmed",
        json!({"topic": "orders", "payload": "once"}),
    );
    let resume = async {
        tokio::time::sleep(Duration::from_millis(300)).await;
        server.resume().await
    };
    let (published, resumed) = tokio::join!(publish, resume);
    resumed?;
    let published = published?;
    check(published["ok"] == true && published["seq"] == 1, || {
        format!("the publish should be confirmed as seq 1: {published}")
    })?;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let stored = server.last_seq("orders").await;
    check(stored == 1, || {
        format!("expected 1 stored record, found {stored}")
    })
}

/// Checks that in manual mode an unacknowledged QoS 1 message the server
/// resends reaches the application once, and acknowledging it clears it on
/// the server.
///
/// Args:
///     command: The driver command.
///
/// Raises:
///     String: Why it failed.
async fn manual_ack_redelivery_is_deduplicated(command: String) -> Outcome {
    let server = ScenarioServer::start(Backend::Memory).await?;
    let mut args = connect_args(&server.url(), "admin", "password");
    args["ack_mode"] = json!("manual");
    let client = connected(&command, "client", args).await?;
    client
        .ok("subscribe", json!({"topic": "tasks", "from": "new"}))
        .await?;
    server.publish("tasks", "job", 1).await?;
    let first = client.messages("tasks", 1, WAIT).await;
    check(first == [1], || format!("expected [1], got {first:?}"))?;
    let again = client
        .messages("tasks", 1, Duration::from_millis(2500))
        .await;
    check(again.is_empty(), || {
        format!("a resend reached the application: {again:?}")
    })?;
    client
        .ok("ack", json!({"topic": "tasks", "seq": 1}))
        .await?;
    nothing_in_flight(&server).await
}

/// Checks that a durable session resumes after a server restart: the
/// subscription comes back without resubscribing, acknowledged messages
/// aren't delivered again, and new ones arrive.
///
/// Args:
///     command: The driver command.
///
/// Raises:
///     String: Why it failed.
async fn durable_session_resumes_after_restart(command: String) -> Outcome {
    let mut server = ScenarioServer::start(Backend::File).await?;
    let mut args = connect_args(&server.url(), "admin", "password");
    args["session_id"] = json!("phone");
    args["ack_mode"] = json!("manual");
    let client = connected(&command, "client", args).await?;
    client
        .ok("subscribe", json!({"topic": "jobs", "from": "resume"}))
        .await?;
    server.publish("jobs", "one", 1).await?;
    server.publish("jobs", "two", 1).await?;
    let before = client.messages("jobs", 2, WAIT).await;
    check(before == [1, 2], || {
        format!("expected [1, 2], got {before:?}")
    })?;
    client.ok("ack", json!({"topic": "jobs", "seq": 1})).await?;
    let deadline = Instant::now() + WAIT;
    while server.broker().stats().in_flight != 1 && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    server.restart().await?;
    let up = client
        .event(WAIT, "a connected event after the restart", |e| {
            e["event"] == "connected"
        })
        .await?;
    check(
        up["resumed"]
            .as_array()
            .is_some_and(|topics| topics.iter().any(|t| t == "jobs")),
        || format!("the session should resume jobs: {up}"),
    )?;
    server.publish("jobs", "three", 1).await?;
    let after = client.messages("jobs", 2, QUIET).await;
    check(after == [3], || {
        format!("expected only the new [3] after the restart, got {after:?}")
    })?;
    client.ok("ack", json!({"topic": "jobs", "seq": 2})).await?;
    client.ok("ack", json!({"topic": "jobs", "seq": 3})).await?;
    nothing_in_flight(&server).await
}

/// Checks that when a second connection takes over a session, the first
/// client stops for good with `session_taken_over` and its requests fail
/// as closed.
///
/// Args:
///     command: The driver command.
///
/// Raises:
///     String: Why it failed.
async fn taken_over_session_stops_the_old_client(command: String) -> Outcome {
    let server = ScenarioServer::start(Backend::Memory).await?;
    let mut args = connect_args(&server.url(), "admin", "password");
    args["session_id"] = json!("shared");
    let old = connected(&command, "old", args.clone()).await?;
    let _new = connected(&command, "new", args).await?;
    let down = old
        .event(WAIT, "a disconnected event", |e| {
            e["event"] == "disconnected"
        })
        .await?;
    check(
        down["code"] == 4003 && down["reconnecting"] == false,
        || format!("expected code 4003 without reconnecting, got {down}"),
    )?;
    let error = old
        .fails("publish_confirmed", json!({"topic": "t", "payload": "x"}))
        .await?;
    check(
        error["kind"] == "closed" && error["close_code"] == 4003,
        || format!("expected a closed error with close_code 4003, got {error}"),
    )
}

/// Checks that disabling an account stops its client for good with
/// `account_disabled`.
///
/// Args:
///     command: The driver command.
///
/// Raises:
///     String: Why it failed.
async fn disabled_account_stops_its_client(command: String) -> Outcome {
    let server = ScenarioServer::start(Backend::Memory).await?;
    let boss = admin(&command, &server, "admin").await?;
    boss.ok(
        "admin",
        json!({"method": "create_user", "params": {"username": "dora", "password": "dora-password-1", "role": {"kind": "user"}}}),
    )
    .await?;
    let dora = connected(
        &command,
        "dora",
        connect_args(&server.url(), "dora", "dora-password-1"),
    )
    .await?;
    boss.ok(
        "admin",
        json!({"method": "set_enabled", "params": {"username": "dora", "enabled": false}}),
    )
    .await?;
    let down = dora
        .event(WAIT, "a disconnected event", |e| {
            e["event"] == "disconnected"
        })
        .await?;
    check(
        down["code"] == 4009 && down["reconnecting"] == false,
        || format!("expected code 4009 without reconnecting, got {down}"),
    )
}

/// Checks that revoking a user's access ends its live subscription: the
/// client reports `unsubscribed` and the application's subscription ends.
///
/// Args:
///     command: The driver command.
///
/// Raises:
///     String: Why it failed.
async fn revoked_access_ends_the_subscription(command: String) -> Outcome {
    let server = ScenarioServer::start(Backend::Memory).await?;
    let boss = admin(&command, &server, "admin").await?;
    boss.ok(
        "admin",
        json!({"method": "create_user", "params": {"username": "rita", "password": "rita-password-1", "role": {"kind": "user", "topics": [{"pattern": "news/#", "access": "subscribe"}]}}}),
    )
    .await?;
    let rita = connected(
        &command,
        "rita",
        connect_args(&server.url(), "rita", "rita-password-1"),
    )
    .await?;
    rita.ok("subscribe", json!({"topic": "news/today", "from": "new"}))
        .await?;
    boss.ok(
        "admin",
        json!({"method": "revoke", "params": {"username": "rita", "pattern": "news/#"}}),
    )
    .await?;
    let mut seen_unsubscribed = false;
    let mut seen_ended = false;
    while !(seen_unsubscribed && seen_ended) {
        let event = rita
            .event(WAIT, "unsubscribed and subscription_ended", |e| {
                (e["event"] == "unsubscribed" || e["event"] == "subscription_ended")
                    && e["topic"] == "news/today"
            })
            .await?;
        seen_unsubscribed |= event["event"] == "unsubscribed";
        seen_ended |= event["event"] == "subscription_ended";
    }
    server.publish("news/today", "late", 1).await?;
    let late = rita.messages("news/today", 1, QUIET).await;
    check(late.is_empty(), || format!("got {late:?} after the revoke"))
}

/// Checks every admin call and its results: create, a duplicate create,
/// get, list, grant, revoke, a password change the user can log in with,
/// forbidden for that user, delete, and get after delete.
///
/// Args:
///     command: The driver command.
///
/// Raises:
///     String: Why it failed.
async fn admin_round_trip(command: String) -> Outcome {
    let server = ScenarioServer::start(Backend::Memory).await?;
    let boss = admin(&command, &server, "admin").await?;
    let call = |method: &str, params: Value| json!({"method": method, "params": params});
    let created = boss
        .ok(
            "admin",
            call(
                "create_user",
                json!({"username": "erin", "password": "erin-password-1", "role": {"kind": "user", "topics": [{"pattern": "news/#", "access": "both"}]}}),
            ),
        )
        .await?;
    let user = &created["result"];
    check(
        user["username"] == "erin" && user["enabled"] == true && user["role"]["kind"] == "user",
        || format!("unexpected created user {created}"),
    )?;
    let duplicate = boss
        .fails(
            "admin",
            call(
                "create_user",
                json!({"username": "erin", "password": "erin-password-1", "role": {"kind": "user"}}),
            ),
        )
        .await?;
    check(duplicate["code"] == "user_exists", || {
        format!("expected user_exists, got {duplicate}")
    })?;
    let fetched = boss
        .ok("admin", call("get_user", json!({"username": "erin"})))
        .await?;
    check(fetched["result"] == created["result"], || {
        format!("get_user {fetched} differs from create_user {created}")
    })?;
    let listed = boss.ok("admin", call("list_users", json!({}))).await?;
    let names: Vec<&str> = listed["result"]
        .as_array()
        .map(|users| {
            users
                .iter()
                .filter_map(|u| u["username"].as_str())
                .collect()
        })
        .unwrap_or_default();
    check(names == ["admin", "erin"], || {
        format!("expected [admin, erin], got {listed}")
    })?;
    let granted = boss
        .ok(
            "admin",
            call(
                "grant",
                json!({"username": "erin", "pattern": "orders", "access": "publish"}),
            ),
        )
        .await?;
    check(
        granted["result"]["role"]["topics"].as_array().map(Vec::len) == Some(2),
        || format!("expected two grants after grant, got {granted}"),
    )?;
    let revoked = boss
        .ok(
            "admin",
            call("revoke", json!({"username": "erin", "pattern": "orders"})),
        )
        .await?;
    check(
        revoked["result"]["role"]["topics"].as_array().map(Vec::len) == Some(1),
        || format!("expected one grant after revoke, got {revoked}"),
    )?;
    boss.ok(
        "admin",
        call(
            "set_password",
            json!({"username": "erin", "password": "erin-password-2"}),
        ),
    )
    .await?;
    let erin = connected(
        &command,
        "erin",
        connect_args(&server.url(), "erin", "erin-password-2"),
    )
    .await?;
    let forbidden = erin.fails("admin", call("list_users", json!({}))).await?;
    check(forbidden["code"] == "forbidden", || {
        format!("expected forbidden for a non-admin, got {forbidden}")
    })?;
    let deleted = boss
        .ok("admin", call("delete_user", json!({"username": "erin"})))
        .await?;
    check(deleted["result"].is_null(), || {
        format!("delete_user should return null, got {deleted}")
    })?;
    let gone = boss
        .fails("admin", call("get_user", json!({"username": "erin"})))
        .await?;
    check(gone["code"] == "user_not_found", || {
        format!("expected user_not_found after delete, got {gone}")
    })
}

/// Checks the topic admin calls: listing topics, describing one, purging
/// one (its numbering carries on), and `topic_not_found`.
///
/// Args:
///     command: The driver command.
///
/// Raises:
///     String: Why it failed.
async fn topic_admin_round_trip(command: String) -> Outcome {
    let server = ScenarioServer::start(Backend::Memory).await?;
    for n in 1..=3 {
        server.publish("orders", &format!("o{n}"), 0).await?;
    }
    server.publish("audit", "a1", 0).await?;
    let boss = admin(&command, &server, "admin").await?;
    let call = |method: &str, params: Value| json!({"method": method, "params": params});
    let listed = boss.ok("admin", call("list_topics", json!({}))).await?;
    check(
        listed["result"]
            == json!([
                {"name": "audit", "first_seq": 1, "last_seq": 1, "messages": 1, "subscribers": 0},
                {"name": "orders", "first_seq": 1, "last_seq": 3, "messages": 3, "subscribers": 0},
            ]),
        || format!("unexpected topic list {listed}"),
    )?;
    let described = boss
        .ok("admin", call("get_topic", json!({"topic": "orders"})))
        .await?;
    check(described["result"]["messages"] == 3, || {
        format!("unexpected topic {described}")
    })?;
    let purged = boss
        .ok("admin", call("purge_topic", json!({"topic": "orders"})))
        .await?;
    check(
        purged["result"]
            == json!({"name": "orders", "first_seq": 4, "last_seq": 3, "messages": 0, "subscribers": 0}),
        || format!("unexpected purged topic {purged}"),
    )?;
    let next = server.publish("orders", "o4", 0).await?;
    check(next == 4, || {
        format!("numbering restarted at {next} after a purge")
    })?;
    let missing = boss
        .fails(
            "admin",
            call("get_topic", json!({"topic": "no-such-topic"})),
        )
        .await?;
    check(
        missing["kind"] == "server" && missing["code"] == "topic_not_found",
        || format!("expected topic_not_found, got {missing}"),
    )
}

/// Checks the backup admin method: a named backup of a file backend server
/// reports what it holds, and a second one under the same name fails with
/// `backup_exists`.
///
/// Args:
///     command: The driver command.
///
/// Raises:
///     String: Why it failed.
async fn backup_round_trip(command: String) -> Outcome {
    let server = ScenarioServer::start(Backend::File).await?;
    server.publish("orders", "o1", 1).await?;
    server.publish("orders", "o2", 1).await?;
    let boss = admin(&command, &server, "admin").await?;
    let call = |params: Value| json!({"method": "backup", "params": params});
    let created = boss.ok("admin", call(json!({"name": "scenario"}))).await?;
    let backup = &created["result"];
    check(
        backup["name"] == "scenario"
            && backup["topics"] == 1
            && backup["records"] == 2
            && backup["users"] == false
            && backup["path"]
                .as_str()
                .is_some_and(|p| p.ends_with("scenario")),
        || format!("unexpected backup {created}"),
    )?;
    let again = boss
        .fails("admin", call(json!({"name": "scenario"})))
        .await?;
    check(
        again["kind"] == "server" && again["code"] == "backup_exists",
        || format!("expected backup_exists, got {again}"),
    )
}

/// Checks that a client with a token provider renews its token on the same
/// connection when the server warns it is about to expire, and keeps
/// receiving. The first token expires in 62 seconds, so the warning comes
/// about two seconds in.
///
/// Args:
///     command: The driver command.
///
/// Raises:
///     String: Why it failed.
async fn token_provider_renews_before_expiry(command: String) -> Outcome {
    let server = ScenarioServer::start(Backend::Memory).await?;
    let grants = json!({"subscribe": ["chat/#"], "publish": ["chat/#"]});
    let tokens = [
        server.token("user-1", 62, grants.clone())?,
        server.token("user-1", 300, grants)?,
    ];
    let client = connected(
        &command,
        "client",
        token_connect_args(&server.url(), &tokens),
    )
    .await?;
    client
        .ok("subscribe", json!({"topic": "chat/room", "from": "new"}))
        .await?;
    client
        .event(Duration::from_secs(8), "auth_refreshed", |e| {
            e["event"] == "auth_refreshed"
        })
        .await?;
    let seq = server.publish("chat/room", "after renewal", 1).await?;
    let got = client.messages("chat/room", 1, WAIT).await;
    check(got == vec![seq], || {
        format!("expected seq {seq} after the renewal, got {got:?}")
    })
}

/// Checks that a client with a token provider fetches a fresh token when it
/// reconnects. The second token grants a topic the first doesn't, so a
/// subscribe to it only succeeds once the client has used the second.
///
/// Args:
///     command: The driver command.
///
/// Raises:
///     String: Why it failed.
async fn token_provider_reconnects_with_a_fresh_token(command: String) -> Outcome {
    let mut server = ScenarioServer::start(Backend::Memory).await?;
    let tokens = [
        server.token("user-1", 300, json!({"subscribe": ["chat/#"]}))?,
        server.token("user-1", 300, json!({"subscribe": ["chat/#", "news/#"]}))?,
    ];
    let client = connected(
        &command,
        "client",
        token_connect_args(&server.url(), &tokens),
    )
    .await?;
    let refused = client
        .fails("subscribe", json!({"topic": "news/today", "from": "new"}))
        .await?;
    check(
        refused["kind"] == "server" && refused["code"] == "not_authorized",
        || format!("expected not_authorized before reconnecting, got {refused}"),
    )?;
    server.pause().await;
    server.resume().await?;
    client
        .event(WAIT, "connected", |e| e["event"] == "connected")
        .await?;
    client
        .ok("subscribe", json!({"topic": "news/today", "from": "new"}))
        .await?;
    Ok(())
}

/// Checks a wildcard subscription: an existing topic is replayed as asked,
/// a topic created later arrives from its first message, and after a
/// disconnect the client gets what it missed on a known topic and
/// everything on a topic created while it was away, each once, then
/// nothing after unsubscribing the pattern.
///
/// Args:
///     command: The driver command.
///
/// Raises:
///     String: Why it failed.
async fn wildcard_subscription_follows_topics(command: String) -> Outcome {
    let mut server = ScenarioServer::start(Backend::Memory).await?;
    server.publish("orders/a", "a1", 1).await?;
    server.publish("elsewhere", "e1", 1).await?;
    let client = admin(&command, &server, "client").await?;
    client
        .ok(
            "subscribe",
            json!({"topic": "orders/#", "from": {"last": 5}}),
        )
        .await?;
    let replayed = client.messages_on_any(1, WAIT).await;
    check(replayed == [("orders/a".to_string(), 1)], || {
        format!("expected orders/a 1 replayed, got {replayed:?}")
    })?;
    server.publish("orders/b", "b1", 1).await?;
    let created = client.messages_on_any(1, WAIT).await;
    check(created == [("orders/b".to_string(), 1)], || {
        format!("expected the new topic orders/b from seq 1, got {created:?}")
    })?;
    server.pause().await;
    client
        .event(WAIT, "a disconnected event", |e| {
            e["event"] == "disconnected"
        })
        .await?;
    server.publish("orders/b", "b2", 1).await?;
    server.publish("orders/c", "c1", 1).await?;
    server.publish("orders/c", "c2", 1).await?;
    server.resume().await?;
    client
        .event(WAIT, "a connected event", |e| e["event"] == "connected")
        .await?;
    let mut missed = client.messages_on_any(3, WAIT).await;
    missed.sort();
    check(
        missed
            == [
                ("orders/b".to_string(), 2),
                ("orders/c".to_string(), 1),
                ("orders/c".to_string(), 2),
            ],
        || format!("expected orders/b 2 and orders/c 1, 2 after reconnecting, got {missed:?}"),
    )?;
    let extra = client.messages_on_any(1, QUIET).await;
    check(extra.is_empty(), || {
        format!("unexpected extra messages {extra:?}")
    })?;
    client
        .ok("unsubscribe", json!({"topic": "orders/#"}))
        .await?;
    server.publish("orders/a", "a2", 1).await?;
    server.publish("orders/d", "d1", 1).await?;
    let after = client.messages_on_any(1, QUIET).await;
    check(after.is_empty(), || {
        format!("got {after:?} after unsubscribing the pattern")
    })?;
    nothing_in_flight(&server).await
}

/// Checks a shared subscription: two members split a topic's messages with
/// no overlap, and when one closes without acknowledging, the other gets
/// its messages and can acknowledge them.
///
/// Args:
///     command: The driver command.
///
/// Raises:
///     String: Why it failed.
async fn shared_subscription_splits_messages(command: String) -> Outcome {
    let server = ScenarioServer::start(Backend::Memory).await?;
    let mut args = connect_args(&server.url(), "admin", "password");
    args["ack_mode"] = json!("manual");
    let first = connected(&command, "first", args.clone()).await?;
    let second = connected(&command, "second", args).await?;
    let join = json!({"topic": "jobs", "from": "new", "group": "workers"});
    first.ok("subscribe", join.clone()).await?;
    second.ok("subscribe", join).await?;
    for n in 1..=6 {
        server.publish("jobs", &format!("job {n}"), 1).await?;
    }
    let mine = first.messages("jobs", 3, WAIT).await;
    let theirs = second.messages("jobs", 3, WAIT).await;
    let mut all = [mine.clone(), theirs.clone()].concat();
    all.sort();
    check(
        mine.len() == 3 && theirs.len() == 3 && all == [1, 2, 3, 4, 5, 6],
        || format!("expected six messages split three and three, got {mine:?} and {theirs:?}"),
    )?;
    for seq in &mine {
        first
            .ok("ack", json!({"topic": "jobs", "seq": seq}))
            .await?;
    }
    second.ok("close", json!({})).await?;
    let mut handed_over = first.messages("jobs", 3, WAIT).await;
    handed_over.sort();
    let mut expected = theirs.clone();
    expected.sort();
    check(handed_over == expected, || {
        format!("expected the closed member's {expected:?} to be handed over, got {handed_over:?}")
    })?;
    for seq in &handed_over {
        first
            .ok("ack", json!({"topic": "jobs", "seq": seq}))
            .await?;
    }
    nothing_in_flight(&server).await
}

/// Checks that a durable session's messages survive the application
/// restarting: a new process with the same session gets everything the old
/// one left unacknowledged and everything published in between, on a topic
/// subscribed by name and on one joined through a pattern, even though the
/// server starts sending them before the new process subscribes.
///
/// Args:
///     command: The driver command.
///
/// Raises:
///     String: Why it failed.
async fn durable_session_keeps_messages_for_a_new_process(command: String) -> Outcome {
    let server = ScenarioServer::start(Backend::Memory).await?;
    let mut args = connect_args(&server.url(), "admin", "password");
    args["session_id"] = json!("phone");
    args["ack_mode"] = json!("manual");
    let old = connected(&command, "old", args.clone()).await?;
    old.ok("subscribe", json!({"topic": "jobs", "from": "resume"}))
        .await?;
    old.ok("subscribe", json!({"topic": "tasks/#", "from": "new"}))
        .await?;
    server.publish("jobs", "one", 1).await?;
    server.publish("jobs", "two", 1).await?;
    server.publish("tasks/a", "a1", 1).await?;
    let before = old.messages_on_any(3, WAIT).await;
    check(before.len() == 3, || {
        format!("expected three messages before the restart, got {before:?}")
    })?;
    old.ok("ack", json!({"topic": "jobs", "seq": 1})).await?;
    let deadline = Instant::now() + WAIT;
    while server.broker().stats().in_flight != 2 && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    old.ok("close", json!({})).await?;
    drop(old);
    server.publish("jobs", "three", 1).await?;
    server.publish("tasks/a", "a2", 1).await?;
    args["ack_mode"] = json!("auto");
    let new = connected(&command, "new", args).await?;
    tokio::time::sleep(Duration::from_millis(300)).await;
    new.ok("subscribe", json!({"topic": "jobs", "from": "resume"}))
        .await?;
    new.ok("subscribe", json!({"topic": "tasks/#", "from": "new"}))
        .await?;
    let mut kept = new.messages_on_any(4, WAIT).await;
    kept.sort();
    check(
        kept == [
            ("jobs".to_string(), 2),
            ("jobs".to_string(), 3),
            ("tasks/a".to_string(), 1),
            ("tasks/a".to_string(), 2),
        ],
        || format!("expected jobs 2, 3 and tasks/a 1, 2 for the new process, got {kept:?}"),
    )?;
    server.publish("jobs", "four", 1).await?;
    server.publish("tasks/a", "a3", 1).await?;
    let mut live = new.messages_on_any(3, QUIET).await;
    live.sort();
    check(
        live == [("jobs".to_string(), 4), ("tasks/a".to_string(), 3)],
        || format!("expected jobs 4 and tasks/a 3 once each, got {live:?}"),
    )?;
    nothing_in_flight(&server).await
}

/// Checks that subscribing again to a pattern replaces the subscription:
/// messages on a topic it already brought in and on a new topic each arrive
/// exactly once afterwards.
///
/// Args:
///     command: The driver command.
///
/// Raises:
///     String: Why it failed.
async fn wildcard_subscription_can_be_replaced(command: String) -> Outcome {
    let server = ScenarioServer::start(Backend::Memory).await?;
    let client = admin(&command, &server, "client").await?;
    let subscribe = json!({"topic": "orders/#", "from": "new"});
    client.ok("subscribe", subscribe.clone()).await?;
    server.publish("orders/a", "a1", 1).await?;
    let first = client.messages_on_any(1, WAIT).await;
    check(first == [("orders/a".to_string(), 1)], || {
        format!("expected orders/a 1, got {first:?}")
    })?;
    client.ok("subscribe", subscribe).await?;
    server.publish("orders/a", "a2", 1).await?;
    server.publish("orders/b", "b1", 1).await?;
    let mut after = client.messages_on_any(3, QUIET).await;
    after.sort();
    check(
        after == [("orders/a".to_string(), 2), ("orders/b".to_string(), 1)],
        || format!("expected orders/a 2 and orders/b 1 once each, got {after:?}"),
    )?;
    nothing_in_flight(&server).await
}

/// Checks that a member of a shared subscription rejoins its group after a
/// reconnect: it gets what was published while it was away, a message it
/// already had isn't handed over again, and both can be acknowledged.
///
/// Args:
///     command: The driver command.
///
/// Raises:
///     String: Why it failed.
async fn shared_subscription_rejoins_after_reconnect(command: String) -> Outcome {
    let mut server = ScenarioServer::start(Backend::Memory).await?;
    let mut args = connect_args(&server.url(), "admin", "password");
    args["ack_mode"] = json!("manual");
    let client = connected(&command, "client", args).await?;
    client
        .ok(
            "subscribe",
            json!({"topic": "jobs", "from": "new", "group": "workers"}),
        )
        .await?;
    server.publish("jobs", "one", 1).await?;
    server.publish("jobs", "two", 1).await?;
    let before = client.messages("jobs", 2, WAIT).await;
    check(before == [1, 2], || {
        format!("expected [1, 2], got {before:?}")
    })?;
    client.ok("ack", json!({"topic": "jobs", "seq": 1})).await?;
    let deadline = Instant::now() + WAIT;
    while server.broker().stats().in_flight != 1 && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    server.pause().await;
    client
        .event(WAIT, "a disconnected event", |e| {
            e["event"] == "disconnected"
        })
        .await?;
    server.publish("jobs", "three", 1).await?;
    server.resume().await?;
    client
        .event(WAIT, "a connected event", |e| e["event"] == "connected")
        .await?;
    let after = client.messages("jobs", 2, QUIET).await;
    check(after == [3], || {
        format!("expected only the new [3] after rejoining, got {after:?}")
    })?;
    client.ok("ack", json!({"topic": "jobs", "seq": 2})).await?;
    client.ok("ack", json!({"topic": "jobs", "seq": 3})).await?;
    nothing_in_flight(&server).await
}

/// Checks that a client asks the server to hold a durable session's topics:
/// a new process that hasn't subscribed yet is sent nothing, so nothing is
/// in flight or retried on the server however long it waits, and its
/// subscribe then gets everything the old process left unacknowledged.
///
/// Args:
///     command: The driver command.
///
/// Raises:
///     String: Why it failed.
async fn held_session_topics_wait_for_the_application(command: String) -> Outcome {
    let server = ScenarioServer::start(Backend::Memory).await?;
    let mut args = connect_args(&server.url(), "admin", "password");
    args["session_id"] = json!("phone");
    args["ack_mode"] = json!("manual");
    let old = connected(&command, "old", args.clone()).await?;
    old.ok("subscribe", json!({"topic": "jobs", "from": "resume"}))
        .await?;
    server.publish("jobs", "one", 1).await?;
    server.publish("jobs", "two", 1).await?;
    let before = old.messages("jobs", 2, WAIT).await;
    check(before == [1, 2], || {
        format!("expected [1, 2], got {before:?}")
    })?;
    old.ok("close", json!({})).await?;
    drop(old);
    let new = connected(&command, "new", args).await?;
    tokio::time::sleep(Duration::from_millis(1500)).await;
    let in_flight = server.broker().stats().in_flight;
    check(in_flight == 0, || {
        format!(
            "the server should hold the session's topics, but {in_flight} records are in flight"
        )
    })?;
    new.ok("subscribe", json!({"topic": "jobs", "from": "resume"}))
        .await?;
    let kept = new.messages("jobs", 2, WAIT).await;
    check(kept == [1, 2], || {
        format!("expected the kept [1, 2], got {kept:?}")
    })?;
    new.ok("ack", json!({"topic": "jobs", "seq": 1})).await?;
    new.ok("ack", json!({"topic": "jobs", "seq": 2})).await?;
    nothing_in_flight(&server).await
}

/// Checks byte payloads: bytes that aren't UTF-8 published through the
/// library's byte call arrive unchanged on a live subscription and again on
/// a replay from the log, and a text message beside them still arrives as
/// text, with its bytes being its UTF-8.
///
/// Args:
///     command: The driver command.
///
/// Raises:
///     String: Why it failed.
async fn bytes_survive_publish_and_replay(command: String) -> Outcome {
    let server = ScenarioServer::start(Backend::Memory).await?;
    let publisher = admin(&command, &server, "publisher").await?;
    let live = admin(&command, &server, "live").await?;
    live.ok("subscribe", json!({"topic": "blobs", "from": "new"}))
        .await?;
    let blob = "AP/+gBB/";
    let text = "h\u{e9}llo";
    let text_bytes = "aMOpbGxv";
    publisher
        .ok(
            "publish_confirmed",
            json!({"topic": "blobs", "bytes": blob}),
        )
        .await?;
    publisher
        .ok(
            "publish_confirmed",
            json!({"topic": "blobs", "payload": text}),
        )
        .await?;
    let late = admin(&command, &server, "late").await?;
    late.ok("subscribe", json!({"topic": "blobs", "from": {"seq": 1}}))
        .await?;
    for (name, client) in [("live", &live), ("replayed", &late)] {
        let first = client
            .event(WAIT, "the byte message", |e| {
                e["event"] == "message" && e["seq"] == 1
            })
            .await?;
        check(first["bytes"] == blob, || {
            format!("{name}: expected bytes {blob}, got {first}")
        })?;
        let second = client
            .event(WAIT, "the text message", |e| {
                e["event"] == "message" && e["seq"] == 2
            })
            .await?;
        check(
            second["payload"] == text && second["bytes"] == text_bytes,
            || format!("{name}: expected the text {text:?} with bytes {text_bytes}, got {second}"),
        )?;
    }
    nothing_in_flight(&server).await
}
