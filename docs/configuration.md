# Configuration Reference

Both binaries accept a JSON configuration file via `-c / --config`. CLI flags override the corresponding JSON fields. A field that the program does not know is ignored, with a warning when it starts.

## TLS Certificates

Ombrac supports three TLS modes, controlled by `tls_mode`:

| Mode | Description |
|------|-------------|
| `tls` | Standard TLS. The server requires `tls_cert` + `tls_key`. The client verifies the server certificate against the public CAs that Mozilla trusts, or a custom CA via `ca_cert`. The list of public CAs is built into the program, so a CA that is only installed in the system has to be given as `ca_cert`. |
| `m-tls` | Mutual TLS. Both sides present certificates. The server additionally requires `ca_cert` to verify clients; the client requires `client_cert` + `client_key`. |
| `insecure` | Skips certificate verification. The client recognizes the server only by the [secret](#secret). For testing. |

**Obtaining a certificate**

Any publicly trusted certificate works (e.g. Let's Encrypt via `certbot` or `acme.sh`). Pass the resulting files as `tls_cert` (full chain PEM) and `tls_key` (private key PEM) on the server side.

For self-signed or private CA setups, generate a CA and sign a server certificate with it, then distribute the CA certificate to clients via `ca_cert`. Tools like [`rcgen`](https://github.com/rustls/rcgen) or `openssl` can automate this.

## Secret

Client and server prove to each other that they know the same `secret`, and never send it. A proof is only valid for the connection that it was made for. If somebody answers in place of the server and passes on what the client says, both ends notice.

With `tls` and `m-tls`, this comes on top of the certificates. With `insecure` it is all there is. Whoever answers in place of the server then gets a proof of the client, and can try out secrets on his own computer until one fits. Only a long and random secret withstands that, such as the output of `openssl rand -base64 32`.

A client with a wrong secret gets no reason. The server closes the connection, as it does with anybody who does not speak its protocol, and writes the reason to its own log. A client that knows the secret is told what is wrong:

| Message of the client | Meaning |
|-----------------------|---------|
| `the server closed the connection during authentication` | The secrets differ, or one side speaks version 1 of the protocol, which knows no reasons |
| `the server speaks version … of the protocol` | One side has to be updated |
| `the server has reached its limit of connections` | See `max_connections` of the server |
| `this is not the server` | Whoever answered does not know the secret |

## Flow-control windows

The windows adapt to the path, and there is usually no need to change them. The settings are upper limits.

`stream_receive_window` is the most that one stream may receive before somebody reads it. A stream starts with 1 MiB and gets more when it is read so fast that the path needs it, which only happens on links that are both fast and long. A single stream cannot go faster than about `stream_receive_window / RTT`, so the default of 64 MiB allows about 2.7 Gbps at 200 ms. To go faster, raise it on the **receiving** side: the client for downloads, the server for uploads.

`send_window` applies to the **sending** side and limits all streams of a connection together. The sender keeps data until it is acknowledged, so this also limits the speed to about `send_window / RTT`. Data that has not been sent yet is limited to about 1 MiB in any case.

What the path holds has to fit into memory: 1 Gbps at 150 ms takes about 20 MB on each side. On a server with little memory and many clients that are far away, lower both settings.

`receive_window` limits the unread bytes of all streams of a connection together. It has no limit by default, because a few paused downloads could otherwise use it up and stall every other stream.

On iOS the defaults are 1250000 and 10000000 bytes, to stay within the memory limit for network extensions.

## Fast open

An application that connects through the SOCKS5 or HTTP proxy is told right away that the connection stands, before the server has reached the destination. It can then send its request one round trip earlier, which on a long link is most of the time it takes to open a page.

The price is that a failure arrives late. If the server cannot reach the destination, the application sees a connection that is reset, instead of an error from the proxy. Browsers show both as a page that does not load.

This applies only to destinations given as a domain name. Applications that pass an IP address may be trying several addresses at once, and need to know which one answers, so they always wait for the server. To wait in every case, set `endpoint.fast_open` to `false`.

A plain HTTP request through the HTTP proxy is always sent on at once, whatever this setting says, and gets a `503` answer if that fails.

## Reconnecting

A client that has lost its server, or can't reach it when it starts, tries again at first after a second and later every 10 seconds. If `server` is a domain, it is looked up again each time, so the server may move to another address. An address that works is kept, even if DNS lists others before it.

A server that was restarted does not know its clients any more. It tells them so as soon as they send something, and they connect again at once. This needs the same `tls_key` as before the restart. With `insecure` the key is a new one each time, and clients only notice after the `idle_timeout`.

Servers that share a `tls_key` must not be reachable at the same address. Each of them would end the connections of the others.

## 0-RTT

A client that has lost its connection sends its next request together with the handshake, if it was connected to this server before. Otherwise it would first wait a round trip for the server to answer. On a link with 200 ms, a page opens 200 ms earlier after a phone has slept.

A server that was restarted does not know the client any more, and does not accept such a request. The client then connects again and sends it a second time. Applications only notice that it takes a round trip longer than without 0-RTT.

The server accepts such a request only once, so a recording of it is worth nothing. There is one exception: somebody who controls the network can hold back the packets of the client and send a copy first. The server then gets the first data of a connection from the copy, and once more from the client. HTTPS and everything else with its own encryption is not affected, but an unencrypted HTTP request could be carried out twice. To rule that out, set `transport.zero_rtt` to `false` on either side.

The client uses 0-RTT only if it verifies the certificate of the server, so not with `insecure`.

## Workers

The server runs one thread per CPU, and each connection stays on one of them. The threads have a UDP socket each, all on the same port, and the system spreads the clients over them. A single client therefore uses at most one CPU on the server, or a little more with the work of the system. Only Linux and Android can share a port like this. On other systems there is one thread for all clients.

Use `transport.workers` to leave CPUs to other programs.

## Access to the server itself

Clients can't connect to the loopback addresses of the server, for TCP and UDP. Services that only listen on `127.0.0.1` or `::1`, such as databases and admin pages, are therefore out of their reach. This covers all of `127.0.0.0/8`, `0.0.0.0`, their IPv6 forms such as `::ffff:127.0.0.1`, and domains that point to one of these addresses.

If you want to use such a service through the tunnel, for example a DNS server on `127.0.0.1`, set `connection.allow_loopback` to `true` on the server. Everybody who knows the secret can then reach all of them.

The other addresses of the server and its private network are not blocked, see [Security](./deployment.md#security).

## UDP packet size

UDP packets with up to 1280 bytes of data always get through. That is enough for QUIC inside the tunnel, which browsers use for HTTP/3, and for DNS. If the link has too small an MTU for them, they are split into two.

Larger ones have to fit into a single QUIC packet. On a link with the usual MTU of 1500 bytes there is room for about 1350 bytes. What does not fit is dropped, as in a network with a smaller MTU, and the application is expected to send less at a time.

## UDP receive buffer

Ombrac asks the system for a 4 MiB receive buffer on each QUIC socket. Linux allows only about 200 KB unless it is told otherwise. Fast downloads then lose packets on the receiving machine, and Ombrac logs `the system limits the udp receive buffer`. To allow the full size:

```bash
sudo sysctl -w net.core.rmem_max=4194304
```

Add `net.core.rmem_max=4194304` to a file in `/etc/sysctl.d/` to keep the setting after a reboot.

---

## Server

```json
{
  "secret": "your-secret",
  "listen": "0.0.0.0:443",
  "transport": {
    "tls_mode": "tls",
    "tls_cert": "fullchain.pem",
    "tls_key": "privkey.pem",
    "zero_rtt": true,
    "congestion": "bbr",
    "idle_timeout": 30000,
    "keep_alive": 8000,
    "max_streams": 4096
  },
  "connection": {
    "max_connections": 10000,
    "auth_timeout_secs": 10
  },
  "logging": {
    "log_level": "INFO"
  }
}
```

### Server Fields

| Field | Type | Description | Default |
|-------|------|-------------|---------|
| `secret` | string | Shared secret for authentication; see [Secret](#secret) | *(required)* |
| `listen` | string | Address the server binds to | *(required)* |

**`transport`**

| Field | Type | Description | Default |
|-------|------|-------------|---------|
| `tls_mode` | string | `tls`, `m-tls`, or `insecure` | `tls` |
| `tls_cert` | string | Server TLS certificate path (PEM) | |
| `tls_key` | string | Server TLS private key path (PEM) | |
| `ca_cert` | string | CA certificate for mTLS client verification | |
| `zero_rtt` | bool | Send requests together with the handshake when reconnecting; see [0-RTT](#0-rtt) | `true` |
| `alpn_protocols` | string or list | ALPN protocols, such as `"h3"` or `["h3", "h2"]` | `h3` |
| `congestion` | string | `bbr`, `cubic`, or `newreno` | `bbr` |
| `cwnd_init` | integer | Initial congestion window (bytes) | |
| `idle_timeout` | integer | Idle timeout before closing connection (ms) | `30000` |
| `keep_alive` | integer | Keep-alive interval (ms) | `8000` |
| `max_streams` | integer | TCP connections that one client can have open at once. Further ones wait until another one ends | `4096` |
| `stream_receive_window` | integer | Largest per-stream receive window (bytes); see [Flow-control windows](#flow-control-windows) | `67108864` |
| `receive_window` | integer | Receive window for the whole connection (bytes) | *(unlimited)* |
| `send_window` | integer | Max unacknowledged bytes buffered for sending, whole connection | `67108864` |
| `workers` | integer | Threads that serve clients; see [Workers](#workers) | *(number of CPUs)* |

**`connection`**

| Field | Type | Description | Default |
|-------|------|-------------|---------|
| `max_connections` | integer | Maximum number of concurrent connections. Only those of clients that know the secret count | `10000` |
| `auth_timeout_secs` | integer | Seconds to wait for client authentication | `10` |
| `max_concurrent_streams` | integer | TCP connections that one client is served at once, further ones wait. `transport.max_streams` applies first, so this only matters when it is lower | `4096` |
| `max_concurrent_datagrams` | integer | UDP packets of one client that may wait at once, for example for DNS | `4096` |
| `allow_loopback` | bool | Let clients reach services on `127.0.0.1` and `::1` of the server; see [Access to the server itself](#access-to-the-server-itself) | `false` |

**`logging`**

| Field | Type | Description | Default |
|-------|------|-------------|---------|
| `log_level` | string | `ERROR`, `WARN`, `INFO`, `DEBUG`, or `TRACE` | `INFO` |

---

## Client

```json
{
  "secret": "your-secret",
  "server": "your-server:443",
  "auth_option": "",
  "endpoint": {
    "socks": "127.0.0.1:1080",
    "http": "127.0.0.1:8080",
    "fast_open": true
  },
  "transport": {
    "tls_mode": "tls",
    "ca_cert": "ca.pem",
    "zero_rtt": true,
    "congestion": "bbr",
    "idle_timeout": 30000,
    "keep_alive": 8000
  },
  "logging": {
    "log_level": "INFO"
  }
}
```

### Client Fields

| Field | Type | Description | Default |
|-------|------|-------------|---------|
| `secret` | string | Shared secret for authentication; see [Secret](#secret) | *(required)* |
| `server` | string | Server address to connect to | *(required)* |
| `auth_option` | string | Extended authentication parameter | |

**`endpoint`**

| Field | Type | Description | Default |
|-------|------|-------------|---------|
| `socks` | string | Bind address for SOCKS5 proxy | |
| `http` | string | Bind address for HTTP/HTTPS proxy | |
| `fast_open` | bool | Don't wait for the server when the destination is a domain; see [Fast open](#fast-open) | `true` |

**`transport`**

| Field | Type | Description | Default |
|-------|------|-------------|---------|
| `tls_mode` | string | `tls`, `m-tls`, or `insecure` | `tls` |
| `ca_cert` | string | CA certificate path; uses the built-in list of public CAs if omitted | |
| `client_cert` | string | Client certificate path for mTLS | |
| `client_key` | string | Client private key path for mTLS | |
| `server_name` | string | TLS server name override | *(derived from `server`)* |
| `bind` | string | Local address to bind the QUIC transport | |
| `zero_rtt` | bool | Send requests together with the handshake when reconnecting; see [0-RTT](#0-rtt) | `true` |
| `alpn_protocols` | string or list | ALPN protocols, such as `"h3"` or `["h3", "h2"]` | `h3` |
| `congestion` | string | `bbr`, `cubic`, or `newreno` | `bbr` |
| `cwnd_init` | integer | Initial congestion window (bytes) | |
| `idle_timeout` | integer | Idle timeout before closing connection (ms) | `30000` |
| `keep_alive` | integer | Keep-alive interval (ms) | `8000` |
| `max_streams` | integer | No effect at present: this limits the streams that the server opens, and it opens none. See `max_streams` of the server | `100` |
| `stream_receive_window` | integer | Largest per-stream receive window (bytes); see [Flow-control windows](#flow-control-windows) | `67108864` |
| `receive_window` | integer | Receive window for the whole connection (bytes) | *(unlimited)* |
| `send_window` | integer | Max unacknowledged bytes buffered for sending, whole connection | `67108864` |

**`logging`**

| Field | Type | Description | Default |
|-------|------|-------------|---------|
| `log_level` | string | `ERROR`, `WARN`, `INFO`, `DEBUG`, or `TRACE` | `INFO` |
