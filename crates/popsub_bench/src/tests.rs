//! Unit tests for the parts of the benchmark that don't need a server: frame templates, the
//! measurement window, CPU time parsing, the report's formatting, combining repeated runs, and
//! reading the Centrifugo and Pusher wires.

use popsub_protocol::{ClientFrame, ClientMessage, RequestId};

use crate::centrifugo::publication_data;
use crate::load::{STAMP_DIGITS, Window, stamp, stamp_of};
use crate::mqtt::{publish_parts, push_remaining_length};
use crate::nats::{message_length, subject};
use crate::popsub::PublishTemplate;
use crate::pusher::{auth, channel, event_data};
use crate::report::{text_table, thousands};
use crate::scenario::{GroupResult, Latency, ScenarioResult, scenarios};
use crate::server::{parse_cputime, parse_proc_stat};
use crate::summary::{combine, median, range_percent};

/// A rendered publish is a frame the protocol crate reads back with the same fields.
#[test]
fn a_rendered_publish_is_a_valid_protocol_frame() {
    let template = PublishTemplate::new("bench/a \"quoted\" topic", 1, 32);
    let frame: ClientFrame = serde_json::from_str(&template.render(0xabc, Some(7))).unwrap();
    assert_eq!(frame.id, Some(RequestId::Number(7)));
    let ClientMessage::Publish {
        topic,
        payload,
        qos,
        ..
    } = frame.message
    else {
        panic!("expected a publish");
    };
    assert_eq!(topic, "bench/a \"quoted\" topic");
    assert_eq!(qos, Some(1));
    assert_eq!(payload.len(), 32);
    assert_eq!(stamp_of(payload.as_bytes()), Some(0xabc));
}

/// A publish without an id has none on the wire, and a short payload still holds its stamp.
#[test]
fn a_publish_without_an_id_keeps_its_stamp_in_a_short_payload() {
    let template = PublishTemplate::new("bench/t", 0, 4);
    let frame: ClientFrame = serde_json::from_str(&template.render(u64::MAX, None)).unwrap();
    assert_eq!(frame.id, None);
    let ClientMessage::Publish { payload, .. } = frame.message else {
        panic!("expected a publish");
    };
    assert_eq!(payload.len(), STAMP_DIGITS);
    assert_eq!(stamp_of(payload.as_bytes()), Some(u64::MAX));
}

/// A payload the benchmark didn't write has no stamp.
#[test]
fn a_foreign_payload_has_no_stamp() {
    assert_eq!(stamp_of(b"hello"), None);
    assert_eq!(stamp_of(b"not sixteen hex!!"), None);
    assert_eq!(stamp_of(stamp(42).as_bytes()), Some(42));
}

/// The window includes its start and excludes its end.
#[test]
fn the_window_is_half_open() {
    let window = Window {
        begin_ns: 10,
        end_ns: 20,
    };
    assert!(!window.contains(9));
    assert!(window.contains(10));
    assert!(window.contains(19));
    assert!(!window.contains(20));
    assert!((window.seconds() - 1e-8).abs() < 1e-12);
}

/// `ps` CPU times parse in the macOS and Linux formats, with and without days.
#[test]
fn cputime_parses_macos_and_linux_formats() {
    assert_eq!(parse_cputime("0:01.25"), Some(1.25));
    assert_eq!(parse_cputime("12:34.50"), Some(754.5));
    assert_eq!(parse_cputime("01:02:03"), Some(3723.0));
    assert_eq!(parse_cputime("2-01:02:03"), Some(176_523.0));
    assert_eq!(parse_cputime(""), None);
    assert_eq!(parse_cputime("abc"), None);
}

/// `/proc/<pid>/stat` yields user plus system time even when the process name has spaces.
#[test]
fn proc_stat_adds_user_and_system_time() {
    let stat = "42 (pop sub) S 1 42 42 0 -1 4194304 100 0 0 0 250 50 0 0 20 0 8 0 100 0 0";
    assert_eq!(parse_proc_stat(stat), Some(3.0));
    assert_eq!(parse_proc_stat("garbage"), None);
}

/// Counts are grouped in threes.
#[test]
fn thousands_groups_digits() {
    assert_eq!(thousands(0.0), "0");
    assert_eq!(thousands(999.4), "999");
    assert_eq!(thousands(1_000.0), "1,000");
    assert_eq!(thousands(1_234_567.0), "1,234,567");
}

/// Scenario names are unique, since `--scenario` selects by name.
#[test]
fn scenario_names_are_unique() {
    let mut names: Vec<&str> = scenarios().iter().map(|s| s.name).collect();
    let count = names.len();
    names.sort_unstable();
    names.dedup();
    assert_eq!(names.len(), count);
}

/// MQTT's remaining length takes one byte up to 127 and continues in seven-bit groups after.
#[test]
fn mqtt_remaining_length_uses_seven_bit_groups() {
    let encode = |length| {
        let mut packet = Vec::new();
        push_remaining_length(&mut packet, length);
        packet
    };
    assert_eq!(encode(0), [0x00]);
    assert_eq!(encode(127), [0x7f]);
    assert_eq!(encode(128), [0x80, 0x01]);
    assert_eq!(encode(16_383), [0xff, 0x7f]);
    assert_eq!(encode(16_384), [0x80, 0x80, 0x01]);
}

/// An MQTT publish splits into a packet id, only at QoS 1, and its payload.
#[test]
fn an_mqtt_publish_splits_into_id_and_payload() {
    let qos0 = [0x00, 0x03, b'a', b'/', b'b', b'h', b'i'];
    assert_eq!(publish_parts(0x30, &qos0), Some((None, &b"hi"[..])));
    let qos1 = [0x00, 0x03, b'a', b'/', b'b', 0x01, 0x02, b'h', b'i'];
    assert_eq!(publish_parts(0x32, &qos1), Some((Some(0x0102), &b"hi"[..])));
    assert_eq!(publish_parts(0x32, &[0x00, 0x03, b'a']), None);
}

/// A NATS message line ends with its payload length, and topics become dotted subjects.
#[test]
fn nats_lines_and_subjects_are_read_as_the_protocol_writes_them() {
    assert_eq!(message_length(b"MSG bench.a 1 128\r\n"), Some(128));
    assert_eq!(message_length(b"MSG bench.a 1 _INBOX.x 7\r\n"), Some(7));
    assert_eq!(message_length(b"MSG bench.a 1 abc\r\n"), None);
    assert_eq!(subject("bench/one-topic/all/0"), "bench.one-topic.all.0");
}

/// Centrifugo publications yield their data, and replies and other pushes yield nothing.
#[test]
fn centrifugo_publications_yield_their_data() {
    let push =
        r#"{"push":{"channel":"bench/a","pub":{"data":"000000000000000042xxx","offset":7}}}"#;
    assert_eq!(publication_data(push), Some(&b"000000000000000042xxx"[..]));
    assert_eq!(publication_data(r#"{"id":5,"publish":{}}"#), None);
    assert_eq!(
        publication_data(r#"{"push":{"channel":"bench/a","join":{}}}"#),
        None
    );
}

/// Topics become private channel names without slashes.
#[test]
fn topics_become_private_channels() {
    assert_eq!(
        channel("bench/one-topic/all/0"),
        "private-bench-one-topic-all-0"
    );
}

/// A private channel signature matches HMAC-SHA256 computed independently.
#[test]
fn pusher_signatures_match_a_reference() {
    assert_eq!(
        auth("123.456", "private-bench-one-topic-all-0"),
        "app-key:eb479e6785c6fc7f2f8350d3292a3c682c0328ee4d956e29dc19bcb98aaf6db5"
    );
}

/// Client events yield their data, and other Pusher frames yield nothing.
#[test]
fn pusher_client_events_yield_their_data() {
    let event =
        r#"{"event":"client-msg","channel":"private-bench-a","data":"000000000000000042xxx"}"#;
    assert_eq!(event_data(event), Some(&b"000000000000000042xxx"[..]));
    assert_eq!(event_data(r#"{"event":"pusher:ping","data":{}}"#), None);
}

/// Builds one run's result for a single-group scenario.
///
/// Args:
///     deliveries: Deliveries a second.
///     p99_ms: The 99th percentile delivery time.
///     errors: Error frames seen.
///     complete: Whether every publish arrived.
///
/// Returns:
///     A result named `one-topic` with one group and fixed CPU and memory readings.
fn one_run(deliveries: f64, p99_ms: f64, errors: u64, complete: bool) -> ScenarioResult {
    ScenarioResult {
        name: "one-topic",
        groups: vec![GroupResult {
            label: "all",
            load: "1 topic".to_string(),
            mode: "confirmed".to_string(),
            publishes_per_sec: deliveries,
            deliveries_per_sec: deliveries,
            latency: Some(Latency {
                p50_ms: p99_ms / 10.0,
                p99_ms,
                max_ms: p99_ms * 2.0,
            }),
            errors,
            complete,
            spread: None,
        }],
        server_cores: Some(deliveries / 1_000.0),
        loadgen_cores: Some(1.0),
        server_rss_mib: Some(100.0),
        notes: vec![format!("one-topic: delivered {deliveries}.")],
    }
}

/// The median is the middle reading, or the mean of the two middle ones, and missing for none.
#[test]
fn median_takes_the_middle_reading() {
    assert_eq!(median(&[3.0, 1.0, 2.0]), Some(2.0));
    assert_eq!(median(&[4.0, 1.0, 3.0, 2.0]), Some(2.5));
    assert_eq!(median(&[]), None);
}

/// The range is the largest minus the smallest over the median, and missing for one reading or a zero median.
#[test]
fn range_percent_is_relative_to_the_median() {
    assert_eq!(range_percent(&[90.0, 100.0, 110.0]), Some(20.0));
    assert_eq!(range_percent(&[100.0]), None);
    assert_eq!(range_percent(&[0.0, 0.0, 0.0]), None);
}

/// Combining runs takes the median of every number, adds up errors and keeps every run's notes.
#[test]
fn combining_runs_takes_medians() {
    let combined = combine(vec![
        one_run(1_000.0, 2.0, 0, true),
        one_run(3_000.0, 9.0, 1, true),
        one_run(2_000.0, 4.0, 2, false),
    ])
    .unwrap();
    let group = &combined.groups[0];
    assert_eq!(group.deliveries_per_sec, 2_000.0);
    assert_eq!(group.latency.unwrap().p99_ms, 4.0);
    assert_eq!(group.latency.unwrap().max_ms, 8.0);
    assert_eq!(group.errors, 3);
    assert!(!group.complete);
    assert_eq!(combined.server_cores, Some(2.0));
    let spread = group.spread.unwrap();
    assert_eq!(spread.deliveries_percent, Some(100.0));
    assert_eq!(spread.p99_percent, Some(175.0));
    assert_eq!(combined.notes.len(), 3);
    assert!(combined.notes[1].starts_with("run 2 of 3: "));
}

/// A run stopped at the memory limit is left out of the medians when other runs finished.
#[test]
fn a_stopped_run_is_left_out_of_the_medians() {
    let mut stopped = one_run(0.0, 0.0, 0, true);
    stopped.groups.clear();
    stopped.server_rss_mib = Some(9_000.0);
    let combined = combine(vec![
        one_run(1_000.0, 2.0, 0, true),
        stopped,
        one_run(3_000.0, 4.0, 0, true),
    ])
    .unwrap();
    assert_eq!(combined.groups[0].deliveries_per_sec, 2_000.0);
    assert_eq!(combined.server_rss_mib, Some(100.0));
}

/// A single run passes through unchanged, so the table has no range columns.
#[test]
fn one_run_has_no_range_columns() {
    let single = combine(vec![one_run(1_000.0, 2.0, 0, true)]).unwrap();
    assert!(single.groups[0].spread.is_none());
    assert!(!text_table(&[single]).contains("range %"));
    let repeated = combine(vec![
        one_run(1_000.0, 2.0, 0, true),
        one_run(1_100.0, 2.2, 0, true),
    ])
    .unwrap();
    assert!(text_table(&[repeated]).contains("deliveries range %"));
}
