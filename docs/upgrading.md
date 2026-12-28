# Upgrading

Replace the client and the server, and restart them. The sections below say whether old and new versions work together, and which settings have changed.

If you installed the archive, repeat the [installation](./getting-started.md#1-install), and run `sudo systemctl restart ombrac-server` or `ombrac-client`. With Docker, pull the new image and create the container again. `--version` shows what is installed.

While Ombrac is below 1.0, a new minor version can change the behaviour. The changes that you may notice are listed here.

## After v0.10.0

These changes are on the main branch and not released yet.

Clients and servers of v0.9.0 and newer work together, so you can update them one after the other. Configuration files stay valid.

**Things that behave differently**

- A client that can't reach its server when it starts keeps trying, as it does after a lost connection. Before, it ended after 10 seconds. It still ends if trying again would not help, for example because of a wrong secret or certificate.
- A client ends if it can't open the port of any of its proxies. Before, it went on without being of any use. If one of two proxies works, it goes on as before.
- `transport.max_streams` of the server is `4096` by default instead of `1000`. More than that many connections of one client at once have to wait, and the client now says so in its log.
- Client and server raise their limit of open files as far as the system allows. A soft limit of 1024 or, on macOS, 256 no longer ends in `Too many open files`.
- The server looks up the domains in UDP packets again after 5 minutes. Before, a domain that was always in use kept its first address. Packets that belong together still go to one address.

**Less memory.** The server only takes memory for the streams that a client uses, not for all that it could open. The `musl` builds and the Docker images no longer use huge pages. Such a server takes 11 MB when it starts instead of 31 MB, and 20 MB instead of 57 MB with 40 idle clients.

**For developers.** `Client::new_or_retry` starts without the server. There may be no connection and no address of the server yet, so `ClientConnection::connection` returns an `Option`, and `server_addr` in `quic::client::Config` is one. Errors of the transport keep their kind when they become an `io::Error`.

## v0.10.0

These are the changes since v0.9.0.

Clients and servers of v0.9.0 and v0.10.0 work together, so you can update them one after the other. Configuration files stay valid.

**Clients can't reach the loopback addresses of the server any more.** Before, everybody who knew the secret could connect to services that only listen on `127.0.0.1` or `::1` of the server. If you use `127.0.0.1` of the server through the tunnel, for example for SSH, a database or a DNS server, set `connection.allow_loopback` to `true` or start the server with `--allow-loopback true`. Otherwise the server refuses such connections, drops such UDP packets, and writes the reason to its log. See [Access to the server itself](./configuration.md#access-to-the-server-itself).

**Update clients that use `tls` without `ca_cert`.** v0.9.0 and older trust a public CA, emSign ECC Root CA - G3, below which anybody can now make certificates ([RUSTSEC-2026-0381](https://rustsec.org/advisories/RUSTSEC-2026-0381.html)). Somebody who controls the network could answer in place of your server. They would not learn the secret, but could see requests that the client sends when it reconnects. Until you can update, set `ca_cert` to the certificate of the CA that your server uses.

**Things that behave differently**

- `max_connections` only counts clients that have authenticated. Before, anybody could take all connections without knowing the secret. The number of others is limited separately, and so is the memory they can take. See [Troubleshooting](./troubleshooting.md#the-client-runs-but-something-does-not-work) for the message in the log.

**For developers.** The connections of `quic::server::Server` have a type of their own, `quic::server::Connection`, and `ClientConnectionProcessor::handle` takes the semaphore that limits connections.

## v0.9.0

These are the changes since v0.8.0.

**Update client and server together.** The protocol has changed to version 2, and clients and servers of v0.8.0 and older can't connect to newer ones or the other way round. A new client then says `the server closed the connection during authentication`, and an old one only `connection lost`. A new server writes to its log that the client speaks version 1. Configuration files can stay as they are, apart from the removed settings.

**Removed**

- The TUN device of the client. An `endpoint.tun` that is left in a configuration is ignored with a warning, and if there is no other endpoint, the client stops. With one of the options `--tun-*`, `--fake-dns` and `--disable-udp-443` it does not start. To carry the traffic of a whole computer, use a [program for that](./getting-started.md#7-use-it) together with the SOCKS5 proxy.
- The C interface of client and server (`ombrac_client.h` and `ombrac_server.h`), with the static and shared libraries and the XCFramework for iOS. The [Rust library](./library.md) stays, without the features `endpoint-tun` and `ffi`.

**Things that can stop a program from starting**

- `bind` of the client had no effect before. Now it has, and an address that the computer does not have is an error.
- `max_connections`, `max_concurrent_streams` and `max_concurrent_datagrams` of the server must not be `0`.
- Unknown fields in the configuration cause a warning. They are ignored as before, so look for spelling mistakes that you have not noticed yet.

**Things that behave differently**

- The secret is not sent any more. Client and server prove to each other that they know it, see [Secret](./configuration.md#secret).
- `zero_rtt` had no effect before. Now it has, and it is on: a client that reconnects gets its first answer sooner. See [0-RTT](./configuration.md#0-rtt) for the one case in which you may want to turn it off.
- UDP packets of up to 1280 bytes arrive on every link. Before, they were dropped where the MTU was too small.
- [Fast open](./configuration.md#fast-open) is on. If a domain can't be reached, applications behind the SOCKS5 and HTTP proxies see a connection that is reset instead of an error. Set `endpoint.fast_open` to `false` for the old behaviour.
- The server uses one thread per CPU. Set `transport.workers` to change it.
- The flow-control windows are upper limits now, and grow when a link needs it. On long and fast links this takes more memory than before, see [Flow-control windows](./configuration.md#flow-control-windows).
- `max_concurrent_streams` and `max_concurrent_datagrams` had no effect before. Check them if you have set them.
- The UDP port of the SOCKS5 proxy is only open on the address of the proxy. Before, it was open to the network.
- Two servers with the same `tls_key` must not be reachable at the same address, because each would end the connections of the other.

**For developers.** The Rust API has changed: `ombrac-transport` has a `Stream` trait and `relay()`, `ombrac-client` has `open_early()`, and `copy_bidirectional` and `BufferedStream` are gone.
