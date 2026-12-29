# Troubleshooting

Look at the log of both sides. The server often knows more than the client, because it does not tell strangers why it turns them away.

For more detail, set `logging.log_level` to `DEBUG`, or start the program with `--log-level DEBUG`. If the environment variable `RUST_LOG` is set, it wins over both.

## The client does not start

The client ends if a setting is wrong or the server turns it away. If it only can't reach the server, it says `can't reach the server yet, trying again` with the reason, and goes on.

| Message | Reason |
|---------|--------|
| `client authentication timed out after 10s` | No answer from the server, see [below](#no-answer-from-the-server). The client tries again |
| `the server closed the connection during authentication` | The secrets differ, or one side is v0.8.0 or older, see [Upgrading](./upgrading.md). The log of the server says more. With `m-tls` on the server, it can also be a client without a certificate |
| `connection lost` | The client is v0.8.0 or older and the server is newer, see [Upgrading](./upgrading.md) |
| `the server speaks version … of the protocol` | Update the older side, see [Upgrading](./upgrading.md) |
| `the server has reached its limit of connections` | Raise `connection.max_connections` of the server. The client tries again |
| `this is not the server` | Whoever answered does not know the secret. Check the address in `server` |
| `invalid peer certificate: UnknownIssuer` | The certificate does not come from a public CA. Set `ca_cert` to the certificate of your own CA, or to the one of the server if it is self-signed. The CAs of your system are not used |
| `certificate not valid for name "…"` | The certificate is for another name than the one in `server`. Connect to the name that the message lists, or set `server_name` to it |
| `invalid peer certificate: Expired` | Renew the certificate and restart the server. Check the clock of the client too |
| `peer doesn't support any known protocol` | `alpn_protocols` differs between the two sides |
| `failed to lookup address information` | The name of the server can't be resolved. The client tries again, as the network may not be up yet |
| `invalid server address` | The port is missing in `server` |
| `no endpoints were configured or enabled` | Set `socks`, `http` or both in `endpoint` |
| `the SOCKS endpoint can't listen on …: Address already in use` | Another program uses the port, maybe a second client. If the other proxy works, the client goes on with that one |
| `failed to load configuration: …` | The message names the line and the column. JSON allows no comma after the last entry, and no comments |
| `warning: unknown field '…'` | The name is misspelt or in the wrong section, and has no effect |

### No answer from the server

- The firewall of the server or of the hosting provider does not let **UDP** through. Many rules only open TCP. To see whether anything arrives, run `sudo tcpdump -ni any udp port 443` on the server and start the client.
- The network of the client blocks UDP. Try another one, such as a phone's.
- The server is not running, or listens on another port. `sudo ss -ulpn` on the server shows it.

## The server does not start

| Message | Reason |
|---------|--------|
| `Address already in use` | Another program uses the UDP port, maybe a web server with HTTP/3 or a second ombrac-server |
| `Permission denied` | Ports below 1024 need root or `CAP_NET_BIND_SERVICE`. Or the files of the certificate can't be read |
| `'transport.tls_cert' is required` | Set `tls_cert` and `tls_key` |
| `No such file or directory` | A path of the certificate is wrong. Relative paths start at the directory in which the program was started |

## The client runs, but something does not work

**A website does not load, and curl says `Connection reset by peer` or `Empty reply from server`**
The server could not reach the destination. The client logs why, such as `Connection refused` or `dns resolution failed`. With [fast open](./configuration.md#fast-open) an application is told too late for a proper error. To see one, set `endpoint.fast_open` to `false`.

**`the server does not let clients reach its loopback addresses`**
The destination is `127.0.0.1` or another address that means the server itself, or a domain that points there. To allow it, see [Access to the server itself](./configuration.md#access-to-the-server-itself).

**`the server allows no more connections of this client at once`**
Applications have more connections open than `transport.max_streams` of the server allows, so new ones wait until others end. Raise it if the applications really need that many.

**`connection lost, attempting to reconnect`**
The server was restarted or the network has changed. The client connects again when it is needed, see [Reconnecting](./configuration.md#reconnecting).

**`many clients connect without authenticating, so new ones may take longer`**
Somebody floods the server with connections, or many clients have come back at once after a restart. At most 1024 connections may wait for authentication, and one address can only have half of them. When there are more than 64, new clients first have to show that their address is real, which takes one more round trip. Clients that are connected already stay connected.

## It is slow

- **`the system limits the udp receive buffer`** in a log: allow a larger one, see [Receive buffer](./deployment.md#receive-buffer).
- **One CPU of the server is busy** with a single client: that is its limit, see [Workers](./configuration.md#workers).
- **Other tunnels are faster**: compare with the [Benchmark Report](./benchmarks.md), and open an issue with the round trip time, the bandwidth and the packet loss of your link.

## Reporting a problem

Open an [issue](https://github.com/ombrac/ombrac/issues) with the output of `ombrac-client --version` and `ombrac-server --version`, your system, both configurations and the log of both sides. **Remove the secret first.** The logs contain the addresses and the names of the websites that were visited.
