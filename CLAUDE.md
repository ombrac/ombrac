# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## Commands

### Build

```bash
# Build all workspace members
cargo build

# Build the release binaries (requires `binary` feature)
cargo build --release --bin ombrac-client --bin ombrac-server --features binary

# Build with all features
cargo build --all-features

# Build with no default features
cargo build --no-default-features
```

### Test

```bash
# Run all tests
cargo test

# Run tests for a specific crate
cargo test -p ombrac
cargo test -p ombrac-client
cargo test -p tests-integration

# Run a single test by name
cargo test -p tests-integration tcp_edge_cases

# Run release-mode tests
cargo test --release
```

### Lint

CI fails on warnings of the workspace. `CARGO_BUILD_WARNINGS=deny` does the same here.

```bash
cargo fmt --all --check
cargo clippy --workspace --all-targets --all-features

# Some code is only there for logs, so also check without them
cargo clippy -p ombrac-client -p ombrac-server --no-default-features
```

The workflow `Audit` looks for known vulnerabilities in the dependencies (`cargo deny check advisories`, with `deny.toml`), on every change of them and once a week.

### Benchmark

```bash
# Micro-benchmarks
cargo bench -p benches

# Real binaries over emulated networks, compared with other tunnels (Linux, root)
# See benches/README.md
sudo python3 benches/tunnel/run.py run --scenarios ocean --cases down-1 --repeats 3
```

## Architecture

Ombrac is a TCP-over-QUIC tunnel. The workspace is organized into focused crates with clear dependency layers:

```
ombrac-client / ombrac-server
        ↓
ombrac-transport  (transport traits, workers, relaying)
        ↓
ombrac-quic       (QUIC with rustls, derived from quinn)

ombrac            (protocol messages, codec, UDP reassembly — used by client and server)

ombrac-macros     (log macros, which do nothing when the `tracing` feature is off)
```

### `crates/ombrac`

Protocol layer: proofs of the shared secret (`auth.rs`) and the wire format (`protocol.rs`) with `ClientHello`, `ClientConnect`, `ServerConnectResponse`, `UdpPacket`, and `Address`. Messages are serialized with `bincode` and framed with length-delimited codec (`codec.rs`). UDP fragmentation/reassembly lives in `reassembly.rs`. What the configurations of client and server have in common is in `config.rs`, the logs of the binaries in `logging.rs`, and their limit of open files in `limits.rs`, all behind features.

### `crates/ombrac-transport`

Transport abstraction layer. Defines three traits in `lib.rs`:
- `Initiator` — client side: `connect()` returns a `Connection`
- `Acceptor` — server side: `accept()` returns a `Connection`
- `Connection` — bidirectional stream + optional datagram support

Streams implement `Stream`, which reads and writes `Bytes` without copying them.

The only current implementation is QUIC (`quic/` module) backed by `ombrac-quic` + `rustls` + `aws-lc-rs`.

- `io.rs` — `relay()` passes data between a local connection and a tunnel stream, with half-close
- `worker.rs` — `Worker`, a thread with its own single-threaded runtime. A connection and everything it relays stay on one worker, which is what makes a single connection fast: nothing waits for a lock or wakes another thread.
- `quic/server.rs` — `Listener::bind` opens one `SO_REUSEPORT` socket per worker (Linux and Android)
- `quic/strangers.rs` — limits the connections that have not authenticated. A connection counts until `trust_peer()` is called, and from 64 on, new clients get a Retry
- `quic/route.rs` — connection IDs name their worker, so packets reach it after a client has changed its address

### `crates/ombrac-quic`

The QUIC implementation, derived from quinn and quinn-proto 0.11. `proto/` is the protocol without I/O, the rest is the async API on top. It differs from quinn mainly in these places:

- `proto/congestion/bbr.rs` — own BBR that paces by the measured delivery rate. The simulator tests in the same file cover startup, shallow queues, changing rates and sharing
- `proto/connection/pacing.rs` — paces at the rate of the congestion controller
- `proto/connection/send_buffer.rs`, `assembler.rs` — no linear searches, and little memory after losses
- `proto/connection/streams/recv.rs` — receive windows grow while the path needs it
- `proto/connection/streams/state.rs` — streams of the peer take memory when they are opened, not when they are allowed

Changes here affect throughput easily. Compare before and after with `benches/tunnel/run.py`.

We maintain this crate ourselves, but quinn still fixes bugs in the code that both have in common. `UPSTREAM` names the commit of quinn's branch `0.11.x` that was merged last. To merge what is new:

1. Run `crates/ombrac-quic/sync-upstream.sh`. It works like `git merge` and leaves conflicts in the files
2. Solve them. Features that were removed here stay removed. `bbr.rs` and `assembler.rs` are written anew, so check whether what quinn has fixed there is wrong here as well
3. Carry over changes of its `Cargo.toml`, which the script prints
4. Run the tests and compare the throughput, then commit together with `UPSTREAM`

To keep this easy, don't change code without need, not even its style.

### `crates/ombrac-client`

Client library and binary. Key modules:
- `connection/` — `ClientConnection` handles authentication handshake (sends `ClientHello`, waits for `ServerAuthResponse` and checks the proof of the server), automatic reconnection with exponential backoff (1s–10s), and per-stream `ClientConnect` negotiation. `open_early()` returns before the server has answered, `open_bidirectional()` after. After a reconnect, requests are sent before the server has accepted the secret, unless the server was not verified by TLS. `new_or_retry()` starts without the server if it can't be reached, and only fails if trying again would not help (`may_work_later`)
- `client.rs` — `Client<T, C>` wraps `ClientConnection` and optionally a `UdpDispatcher` for datagram mode
- `endpoint/` — SOCKS5 and HTTP/HTTPS proxy endpoints that feed into `Client`
- `service.rs` — `OmbracClient` high-level API that wires config → QUIC transport → `Client` → endpoints. The ports of the endpoints are opened before the client connects

### `crates/ombrac-server`

Server library and binary. Key modules:
- `connection/` — `ConnectionAcceptor` reads `ClientHello`, authenticates, then dispatches per-stream `ClientConnect` to TCP/UDP handlers
- `connection/filter.rs` — `AddressFilter` keeps clients away from loopback addresses (`allow_loopback`). Every address has to pass it after DNS and before it is used
- `service.rs` — `OmbracServer` high-level API

### Features

Both `ombrac-client` and `ombrac-server` share the same feature structure:
- `tracing` (default) — enables `tracing` crate; without it, the macros of `ombrac-macros` do nothing. Their arguments still count as used, so variables that are only logged need no `_` prefix or `#[cfg]`
- `datagram` — enables QUIC datagram-based UDP forwarding
- `endpoint-socks`, `endpoint-http` — individual endpoint types (client only)
- `binary` / `full` — composite features for binary builds and full library builds

### Protocol flow

**Handshake (once per QUIC connection):**
1. Client opens stream → sends `ClientMessage::Hello` (version + proof + options). The proof is a keyed hash of the TLS channel binding (`auth.rs`), so the secret is never sent and a proof is worth nothing on another connection
2. Server replies `ServerAuthResponse::Ok` with its own proof, or `Err` with a `Refusal` (other version, too many connections). A client that does not know the secret gets no answer, only a closed connection after a random delay

The layout of the hello, the proof in it and the refusals must stay the same in later versions, so that both sides can explain a mismatch.

**0-RTT (`zero_rtt`, on by default, `tls` or `m-tls`):** when the client reconnects, hello and requests go along with the handshake. The TLS exporter is not available then, so the binding comes from the 0-RTT keys. Sessions can be used once, which rules out replays. If the server does not know the session, `ombrac-quic` closes the connection and the client connects again without 0-RTT. `TunnelStream` keeps what the application has written until then, and sends it again (`connection/early.rs`).

**Per-request (stream mode):**
1. Client opens new bidirectional stream → sends `ClientMessage::Connect(address)`
2. Client may send data right away. For plain HTTP and, with `fast_open`, for domains it does not wait for the answer
3. Server replies `ServerConnectResponse::Ok` or `Err{kind, message}`
4. Stream becomes raw TCP proxy. Each direction ends on its own; a reset means that data is missing

**UDP (datagram mode):**
- Both sides send `UdpPacket` datagrams. Packets of up to 1280 bytes that do not fit into one are split (`UdpPacket::encode_datagrams`) and reassembled (`reassembly.rs`). Larger ones are dropped, so that MTU discovery inside the tunnel works

### Config

Both binaries support a JSON config file (`-c config.json`) or CLI flags. Each section (`TransportConfig`, `EndpointConfig`, `ConnectionConfig`) is one struct in `config/mod.rs`, read from the file with `serde` and from the command line with `clap`. For a new option, add the field, its line in `or`, which merges the sources, and its default. Client and server declare the QUIC options separately: in a nested struct (`#[serde(flatten)]`), misspelt fields would no longer be reported. TLS modes: `tls` (built-in public CAs or custom CA), `m-tls` (mutual TLS), `insecure`.

### Cross-compilation

CI builds for Linux targets require `musl-tools`, `cmake`, `clang`, and cross-compilers. On Windows, NASM is required for `aws-lc-rs`. The `Dockerfile` shows the expected build environment for Linux musl targets.
