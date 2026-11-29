# PopSub

A realtime server you run yourself. When a user's connection drops, they get every message they missed, in order, once they're back. It's one binary, and it keeps messages on its own disk.

Documentation, a quickstart and examples are at **[popsub.dev](https://popsub.dev)**.

## Why PopSub

- **Nobody misses a message.** Every message gets a number in its topic's log. A client that reconnects, or restarts, carries on from the last number it saw, with no gaps and no repeats.
- **Stored before it's sent.** Each message is written to disk before any subscriber gets it, so a server crash never loses a message someone already saw.
- **Guarantees written down.** QoS 0 and 1, acknowledgements per subscriber, retries, dead letters and retention are documented exactly as the code provides them, and tested.
- **Clients for TypeScript, Python, Go and Rust,** which handle reconnection, resubscription and duplicates for you. Anything else can speak the JSON protocol over a WebSocket.

On one laptop it confirms 1.3 million publishes a second across eight topics, against 577,000 for Centrifugo. It also loses in places, and the [performance page](https://popsub.dev/run/performance/) says where.

## Install

| What | How |
|---|---|
| Server, prebuilt | A `.tar.gz` for Linux (x86_64, aarch64) or macOS (Apple silicon) from [Releases](https://github.com/soumyadepp/popsub/releases), then `./popsub server` |
| Server, container | `docker run -p 8080:8080 -v popsub-data:/data -e SERVER__JWT_SECRET=... -e SERVER_PASSWORD=... ghcr.io/soumyadepp/popsub:0.4` |
| TypeScript client | `npm install popsub` |
| Python client | `pip install popsub` |
| Go client | `go get github.com/soumyadepp/popsub/clients/go@latest` |
| Rust client | `cargo add popsub_sdk` |

The container refuses to start until you set your own JWT secret and admin password, since the defaults are published. See [Deploy to a server](https://popsub.dev/run/deployment/).

## Quick start

From source, with Rust 1.89 or newer:

```bash
git clone https://github.com/soumyadepp/popsub.git
cd popsub
make demo
```

That starts a server, logs in as the default admin, subscribes to `chat`, publishes a message and prints it when it arrives. The default admin is `admin` / `password`, and only works on `localhost`.

The [quickstart](https://popsub.dev/quickstart/) does the same from your own language in about five minutes.

## What it looks like

A subscriber with a durable session, in TypeScript:

```ts
import { Client } from "popsub";

const client = await Client.connect({
  url: "ws://127.0.0.1:8080",
  credentials: { username: "alice", password: "alice-password" },
  sessionId: "orders-worker",
});

for await (const message of await client.subscribe("orders/#", "resume")) {
  console.log(`${message.topic} #${message.seq}: ${message.payload}`);
}
```

Stop it, publish a few messages, start it again: it gets what it missed, each once. Publishing and waiting until the message is stored:

```ts
const stored = await client.publishConfirmed("orders/eu", "order 42 shipped");
```

[`examples/`](examples) has a subscriber and a publisher in every language.

## Guarantees in short

| | |
|---|---|
| QoS 0 | At most once, to subscribers connected at the time |
| QoS 1 | At least once to every connected subscriber, acknowledged by each one separately |
| Durable sessions | At least once across disconnects, and across server restarts with the default `file` backend, while the session hasn't expired and the messages are retained |
| Order | Per topic, in sequence. A retried message can arrive after later ones |
| Duplicates | Possible, always detectable, and dropped by the client libraries |

The full table, with the fine print, is on [Delivery and acknowledgements](https://popsub.dev/concepts/delivery-and-acks/).

## When not to use it

PopSub is one process on one machine, with no clustering or replication yet, and it speaks its own protocol rather than MQTT. If you need several servers today, use NATS JetStream or Kafka; for devices that only speak MQTT, use Mosquitto or EMQX. [Status and comparisons](https://popsub.dev/help/status-and-comparisons/) lists what's missing, in priority order.

## Documentation

- [Quickstart](https://popsub.dev/quickstart/) and [examples](https://popsub.dev/examples/): chat rooms, job queues, dashboards, private inboxes
- [Concepts](https://popsub.dev/concepts/): topics and replay, delivery, sessions, wildcards and groups, users and permissions
- Running it: [deployment](https://popsub.dev/run/deployment/), [configuration](https://popsub.dev/run/configuration/), [backups and upgrades](https://popsub.dev/run/backups-and-upgrades/), [tokens from your backend](https://popsub.dev/run/backend-tokens/), [performance](https://popsub.dev/run/performance/)
- The [protocol](https://popsub.dev/reference/protocol/), with JSON Schemas in [`docs/protocol/`](docs/protocol/)
- The design and its reasons: [`docs/DESIGN.md`](docs/DESIGN.md), [`docs/STORAGE.md`](docs/STORAGE.md)
- What changed in each release: [`CHANGELOG.md`](CHANGELOG.md). Version 0.x: the protocol and client APIs may still change between minor versions.

## Contributing

Contributions are welcome. [`CONTRIBUTING.md`](CONTRIBUTING.md) covers setting up, how the code fits together, and what a pull request needs.

## License

Apache 2.0. See [`LICENSE`](LICENSE).
