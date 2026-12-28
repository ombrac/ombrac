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
ombrac-quic       (QUIC with rustls, a fork of quinn in its own repository)

ombrac            (protocol messages, codec, UDP reassembly — used by client and server)

ombrac-macros     (log macros, which do nothing when the `tracing` feature is off)
```

### `crates/ombrac`

Protocol layer: proofs of the shared secret (`auth.rs`) and the wire format (`protocol.rs`) with `ClientHello`, `ClientConnect`, `ServerConnectResponse`, `UdpPacket`, and `Address`. Messages are serialized with `bincode` and framed with length-delimited codec (`codec.rs`). UDP fragmentation/reassembly lives in `reassembly.rs`. What the configurations of client and server have in common is in `config.rs`, and the logs of the binaries in `logging.rs`, both behind features.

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
- `quic/route.rs` — connection IDs name their worker, so packets reach it after a client has changed its address

### `ombrac-quic`

The QUIC implementation, a fork of quinn and quinn-proto 0.11 as one crate. It lives in [ombrac/quinn](https://github.com/ombrac/quinn) on the branch `ombrac`, on top of quinn's own history, so that fixes from there can be merged. `MAINTAINING.md` in that repository says how it differs from quinn, how to merge and how to release.

The root `Cargo.toml` names a commit and a version: builds here use the commit, published crates the version from crates.io. To change it:

1. Open a pull request in ombrac/quinn. To try a local checkout here, build with `--config 'patch."https://github.com/ombrac/quinn".ombrac-quic.path="../quinn/quinn"'`
2. After it is merged, set `rev` to the merged commit, and `version` if it has changed
3. Before a release of ombrac, that version must be on crates.io with the same code. The job `dry-publish` fails until it is there

Changes there affect throughput easily. Compare before and after with `benches/tunnel/run.py`.

### `crates/ombrac-client`

Client library and binary. Key modules:
- `connection/` — `ClientConnection` handles authentication handshake (sends `ClientHello`, waits for `ServerAuthResponse` and checks the proof of the server), automatic reconnection with exponential backoff (1s–10s), and per-stream `ClientConnect` negotiation. `open_early()` returns before the server has answered, `open_bidirectional()` after. After a reconnect, requests are sent before the server has accepted the secret, unless the server was not verified by TLS
- `client.rs` — `Client<T, C>` wraps `ClientConnection` and optionally a `UdpDispatcher` for datagram mode
- `endpoint/` — SOCKS5 and HTTP/HTTPS proxy endpoints that feed into `Client`
- `service.rs` — `OmbracClient` high-level API that wires config → QUIC transport → `Client` → endpoints

### `crates/ombrac-server`

Server library and binary. Key modules:
- `connection/` — `ConnectionAcceptor` reads `ClientHello`, authenticates, then dispatches per-stream `ClientConnect` to TCP/UDP handlers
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
