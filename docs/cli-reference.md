# CLI Reference

## `ombrac-server`

```
Usage: ombrac-server [OPTIONS]

Options:
  -c, --config <FILE>   Path to the JSON configuration file
  -h, --help            Print help
  -V, --version         Print version
```

### General

| Flag | Description | Default |
|------|-------------|---------|
| `-k, --secret <STR>` | Shared secret for authentication | *(required)* |
| `-l, --listen <ADDR>` | Address the server binds to | *(required)* |

### Transport

| Flag | Description | Default |
|------|-------------|---------|
| `--tls-mode <MODE>` | TLS mode: `tls`, `m-tls`, `insecure` | `tls` |
| `--tls-cert <FILE>` | Server TLS certificate (PEM) | |
| `--tls-key <FILE>` | Server TLS private key (PEM) | |
| `--ca-cert <FILE>` | CA certificate for mTLS client verification | |
| `--zero-rtt <BOOL>` | Send requests together with the handshake when reconnecting | `true` |
| `--alpn-protocols <STR>` | ALPN protocols, separated by commas | `h3` |
| `--congestion <ALG>` | Congestion algorithm: `bbr`, `cubic`, `newreno` | `bbr` |
| `--cwnd-init <BYTES>` | Initial congestion window size | |
| `--idle-timeout <MS>` | Idle timeout before closing connection | `30000` |
| `--keep-alive <MS>` | Keep-alive interval | `8000` |
| `--max-streams <NUM>` | TCP connections that one client can have open at once | `1000` |
| `--stream-receive-window <BYTES>` | Largest per-stream receive window; caps one stream at about window / RTT | `67108864` |
| `--receive-window <BYTES>` | Receive window for the whole connection | *(unlimited)* |
| `--send-window <BYTES>` | Max unacknowledged bytes buffered for sending | `67108864` |
| `--workers <NUM>` | Threads that serve clients; more than one needs Linux | *(number of CPUs)* |

### Logging

| Flag | Description | Default |
|------|-------------|---------|
| `--log-level <LEVEL>` | Log level: `ERROR`, `WARN`, `INFO`, `DEBUG`, `TRACE` | `INFO` |

---

## `ombrac-client`

```
Usage: ombrac-client [OPTIONS]

Options:
  -c, --config <FILE>   Path to the JSON configuration file
  -h, --help            Print help
  -V, --version         Print version
```

### General

| Flag | Description | Default |
|------|-------------|---------|
| `-k, --secret <STR>` | Shared secret for authentication | *(required)* |
| `-s, --server <ADDR>` | Server address to connect to | *(required)* |
| `--auth-option <STR>` | Extended authentication parameter | |

### Endpoint

| Flag | Description | Default |
|------|-------------|---------|
| `--socks <ADDR>` | Bind address for SOCKS5 proxy | |
| `--http <ADDR>` | Bind address for HTTP/HTTPS proxy | |
| `--fast-open <BOOL>` | Don't wait for the server when the destination is a domain | `true` |
| `--tun-fd <FD>` | Use a pre-existing TUN device by file descriptor | |
| `--tun-ipv4 <CIDR>` | IPv4 address/subnet for the TUN device | |
| `--tun-ipv6 <CIDR>` | IPv6 address/subnet for the TUN device | |
| `--tun-mtu <MTU>` | MTU for the TUN device | `1500` |
| `--fake-dns <CIDR>` | IPv4 pool for the built-in fake DNS server | `198.18.0.0/16` |
| `--disable-udp-443 <BOOL>` | Disable UDP traffic to port 443 | `false` |

### Transport

| Flag | Description | Default |
|------|-------------|---------|
| `--bind <ADDR>` | Local address to bind the QUIC transport | |
| `--server-name <STR>` | TLS server name (derived from `--server` if omitted) | |
| `--tls-mode <MODE>` | TLS mode: `tls`, `m-tls`, `insecure` | `tls` |
| `--ca-cert <FILE>` | CA certificate; uses the built-in list of public CAs if omitted | |
| `--client-cert <FILE>` | Client certificate for mTLS | |
| `--client-key <FILE>` | Client private key for mTLS | |
| `--zero-rtt <BOOL>` | Send requests together with the handshake when reconnecting | `true` |
| `--alpn-protocols <STR>` | ALPN protocols, separated by commas | `h3` |
| `--congestion <ALG>` | Congestion algorithm: `bbr`, `cubic`, `newreno` | `bbr` |
| `--cwnd-init <BYTES>` | Initial congestion window size | |
| `--idle-timeout <MS>` | Idle timeout before closing connection | `30000` |
| `--keep-alive <MS>` | Keep-alive interval | `8000` |
| `--max-streams <NUM>` | No effect at present: limits streams opened by the server, which opens none | `100` |
| `--stream-receive-window <BYTES>` | Largest per-stream receive window; caps one stream at about window / RTT | `67108864` |
| `--receive-window <BYTES>` | Receive window for the whole connection | *(unlimited)* |
| `--send-window <BYTES>` | Max unacknowledged bytes buffered for sending | `67108864` |

### Logging

| Flag | Description | Default |
|------|-------------|---------|
| `--log-level <LEVEL>` | Log level: `ERROR`, `WARN`, `INFO`, `DEBUG`, `TRACE` | `INFO` |
