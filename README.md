# Ombrac

[![docs][docs-badge]][docs-url]
[![crates][crates-badge]][crates-url]
[![Build Status][ci-badge]][ci-url]
[![Build Status][release-badge]][release-url]
[![Apache 2.0 Licensed][license-badge]][license-url]

## What is ombrac?

Ombrac is a secure, high-performance TCP/UDP-over-QUIC tunnel written in Rust.

<p align="center">
  <img src="./docs/desc.svg" alt="ombrac architecture" width="640">
</p>

The client sends TCP or UDP traffic to ombrac-client. ombrac-client encapsulates the traffic into an encrypted QUIC tunnel and sends it to ombrac-server. ombrac-server forwards the traffic to the target.

Responses travel back through the same tunnel, making the connection full-duplex.

## Features

- TLS 1.3 encryption with optional mutual TLS — secure by default
- BBR congestion control, stream multiplexing, 0-RTT fast reconnect
- SOCKS5, HTTP/HTTPS proxy, and TUN device endpoints
- UDP tunneling over QUIC datagrams
- Automatic reconnect, configurable idle timeouts, SIGTERM-aware shutdown
- C FFI interface for iOS/Android embedding

## Installation

```bash
# Homebrew
brew tap ombrac/tap && brew install ombrac

# Cargo
cargo install ombrac-client ombrac-server --features binary
```

Pre-compiled binaries are available on the [Releases page](https://github.com/ombrac/ombrac/releases).

## Quick start

On the server, with a certificate for its domain and UDP port 443 open:

```bash
ombrac-server \
  --listen "[::]:443" \
  --secret "your-secret" \
  --tls-cert fullchain.pem \
  --tls-key privkey.pem
```

On your computer:

```bash
ombrac-client \
  --server "your-server.example.com:443" \
  --secret "your-secret" \
  --socks "127.0.0.1:1080"
```

Check that websites see the address of the server:

```bash
curl --proxy socks5h://127.0.0.1:1080 https://api.ipify.org
```

[Getting Started](./docs/getting-started.md) explains each step, also for a server without a domain.

## Documentation

**Guides**

- [Getting Started](./docs/getting-started.md): from the installation to the first website
- [Deployment](./docs/deployment.md): systemd, Docker, certificate renewal, client certificates and security
- [TUN Device](./docs/tun.md): send the traffic of a whole computer through the tunnel
- [Embedding](./docs/embedding.md): use the client in an application, through C or Rust
- [Troubleshooting](./docs/troubleshooting.md): error messages and what to do about them
- [Upgrading](./docs/upgrading.md): what changes between versions

**Reference**

- [Configuration](./docs/configuration.md)
- [Command line](./docs/cli-reference.md)
- [Benchmark Report](./docs/benchmarks.md)

## License

[Apache-2.0](./LICENSE)

[docs-badge]: https://docs.rs/ombrac/badge.svg
[docs-url]: https://docs.rs/ombrac
[crates-badge]: https://img.shields.io/badge/crates.io-ombrac-orange
[crates-url]: https://crates.io/crates/ombrac
[license-badge]: https://img.shields.io/badge/license-apache-blue.svg
[license-url]: https://github.com/ombrac/ombrac/blob/main/LICENSE
[ci-badge]: https://github.com/ombrac/ombrac/workflows/CI/badge.svg
[ci-url]: https://github.com/ombrac/ombrac/actions/workflows/ci.yml?query=branch%3Amain
[release-badge]: https://github.com/ombrac/ombrac/workflows/Release/badge.svg
[release-url]: https://github.com/ombrac/ombrac/actions/workflows/release.yml?query=branch%3Amain
