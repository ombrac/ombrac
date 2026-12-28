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
- SOCKS5 and HTTP/HTTPS proxy endpoints
- UDP tunneling over QUIC datagrams
- Automatic reconnect, configurable idle timeouts, SIGTERM-aware shutdown

## Performance

Long distances and lost packets slow most tunnels down. Ombrac still fills the link: with a round trip of 150 ms and 0.1% packet loss, one download gets 956 Mbit/s out of 1 Gbit/s. That is more than 4 times as much as through Hysteria 2 or TUIC.

<p align="center">
  <img src="./docs/benchmark-overview.svg" alt="Speed of one download through ombrac, Hysteria 2, TUIC and shadowsocks on three networks" width="960">
</p>

| | ombrac<br>0.9.0 | Hysteria 2<br>2.14.1 | TUIC<br>sing-box 1.14.11 | shadowsocks<br>shadowsocks-rust 1.25.0 |
|---|--:|--:|--:|--:|
| **Long link**: 150 ms, 1 Gbit/s, 0.1% loss | | | | |
| One download, Mbit/s | **956** | 209 | 169 | 108 ¹ |
| 16 downloads, Mbit/s | **955** | 683 | 552 | **960** |
| First two seconds of a download, Mbit/s | **391** | 64 | 56 | 33 |
| First byte on a new connection, ms | **151** | 303 | **152** | 302 |
| Peak memory of the server, one download, MiB | 89 | 49 | 69 | **9** |
| **Lossy link**: 200 ms, 200 Mbit/s, 1% loss | | | | |
| One download, Mbit/s | **187** | 104 | 93 | 60 |
| **LAN** | | | | |
| One download, Mbit/s | 6,492 | 2,777 | 3,032 | **10,489** |
| CPU time of the server per GB, seconds | 1.2 | 3.5 | 3.3 | **0.7** |

¹ Held back by the default TCP send buffer of Linux. With a buffer of 64 MiB, shadowsocks reaches 438 Mbit/s.

Measured on 27 December 2026 with the published binaries and their default settings, except that TUIC used BBR, which suits it better on links with loss. The numbers are medians of 3 runs on one 4-core VM with emulated links, not on the Internet. The [Benchmark Report](./docs/benchmarks.md) has all results, also those where ombrac is behind, and the [benchmark tool](./benches/README.md) lets you repeat them.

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
- [Troubleshooting](./docs/troubleshooting.md): error messages and what to do about them
- [Upgrading](./docs/upgrading.md): what changes between versions
- [Rust Library](./docs/library.md): use the client in another program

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
