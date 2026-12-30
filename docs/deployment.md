# Deployment

How to run Ombrac permanently. The examples are for Linux, and assume that the server works as described in [Getting Started](./getting-started.md).

- [Server with systemd](#server-with-systemd)
- [Certificate renewal](#certificate-renewal)
- [Receive buffer](#receive-buffer)
- [Server with Docker](#server-with-docker)
- [Client with systemd](#client-with-systemd)
- [Client certificates](#client-certificates)
- [Security](#security)

## Server with systemd

Put the configuration where only root can read it. The certificate is not part of it, because the service below adds it:

```bash
sudo mkdir -p /etc/ombrac
sudo tee /etc/ombrac/server.json >/dev/null <<'EOF'
{
  "secret": "your-secret",
  "listen": "0.0.0.0:443"
}
EOF
sudo chmod 600 /etc/ombrac/server.json
```

Save this as `/etc/systemd/system/ombrac-server.service`, with the paths of your certificate:

```ini
[Unit]
Description=Ombrac server
Wants=network-online.target
After=network-online.target

[Service]
ExecStart=/usr/local/bin/ombrac-server -c ${CREDENTIALS_DIRECTORY}/server.json \
    --tls-cert ${CREDENTIALS_DIRECTORY}/fullchain.pem \
    --tls-key ${CREDENTIALS_DIRECTORY}/privkey.pem
LoadCredential=server.json:/etc/ombrac/server.json
LoadCredential=fullchain.pem:/etc/letsencrypt/live/your-server.example.com/fullchain.pem
LoadCredential=privkey.pem:/etc/letsencrypt/live/your-server.example.com/privkey.pem

# Runs without root, but may use ports below 1024.
DynamicUser=yes
AmbientCapabilities=CAP_NET_BIND_SERVICE
CapabilityBoundingSet=CAP_NET_BIND_SERVICE

# Each relayed connection takes a file descriptor.
LimitNOFILE=1048576
Restart=always
RestartSec=5

[Install]
WantedBy=multi-user.target
```

The server does not run as root and could not read the files itself. systemd hands it a copy of them (`LoadCredential`, since systemd 247).

Start it, now and at every boot:

```bash
sudo systemctl daemon-reload
sudo systemctl enable --now ombrac-server
journalctl -u ombrac-server -f
```

The port has to be open for **UDP**, for example with `sudo ufw allow 443/udp`. Many hosting providers have another firewall in front of the server.

## Certificate renewal

The server reads the certificate when it starts, so it has to be restarted after a renewal. Save this as `/etc/letsencrypt/renewal-hooks/deploy/ombrac.sh`, and certbot does it:

```bash
#!/bin/sh
systemctl restart ombrac-server
```

```bash
sudo chmod +x /etc/letsencrypt/renewal-hooks/deploy/ombrac.sh
```

A restart ends the connections that are open at that moment. Clients connect again by themselves.

## Receive buffer

If the log says `the system limits the udp receive buffer`, allow a larger one. Downloads are faster then. This applies to the client as well:

```bash
echo 'net.core.rmem_max=4194304' | sudo tee /etc/sysctl.d/90-ombrac.conf
sudo sysctl --system
```

## Server with Docker

Add the paths of the certificate to `/etc/ombrac/server.json`:

```json
{
  "secret": "your-secret",
  "listen": "0.0.0.0:443",
  "transport": {
    "tls_cert": "/etc/letsencrypt/live/your-server.example.com/fullchain.pem",
    "tls_key": "/etc/letsencrypt/live/your-server.example.com/privkey.pem"
  }
}
```

```bash
docker run -d --name ombrac-server --restart unless-stopped \
  -p 443:443/udp \
  -v /etc/ombrac:/etc/ombrac:ro \
  -v /etc/letsencrypt:/etc/letsencrypt:ro \
  ghcr.io/ombrac/ombrac/ombrac-server:latest -c /etc/ombrac/server.json
```

Mind the `/udp`, because Docker publishes TCP ports otherwise. After a renewal of the certificate, run `docker restart ombrac-server`. Set the [receive buffer](#receive-buffer) on the host.

The client is available as `ghcr.io/ombrac/ombrac/ombrac-client`. Every release has a tag, such as `0.11.0`, for amd64 and arm64. To build the images yourself, run `docker build --target ombrac-server .` in the repository.

## Client with systemd

Save the configuration as `/etc/ombrac/client.json` with mode `600`, and this as `/etc/systemd/system/ombrac-client.service`:

```ini
[Unit]
Description=Ombrac client
Wants=network-online.target
After=network-online.target

[Service]
ExecStart=/usr/local/bin/ombrac-client -c ${CREDENTIALS_DIRECTORY}/client.json
LoadCredential=client.json:/etc/ombrac/client.json
DynamicUser=yes
LimitNOFILE=1048576
Restart=always
RestartSec=5

[Install]
WantedBy=multi-user.target
```

A client that can't reach the server keeps trying. If the server turns it away, for example because of a wrong secret, it ends when it has just started, and systemd starts it again after 5 seconds.

If the configuration has a `ca_cert`, give it an absolute path to a file that everybody can read.

## Client certificates

With mutual TLS, a client needs a certificate in addition to the secret. That way you can give each client its own, and the server turns away everybody else before they can try a secret.

Create a CA and a certificate for the server. Use `DNS:your-server.example.com` instead of `IP:…` if clients connect to a domain:

```bash
openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -nodes -days 3650 \
  -subj "/CN=ombrac CA" -keyout ca.key -out ca.pem

printf 'subjectAltName=IP:203.0.113.10\nextendedKeyUsage=serverAuth\n' > server.ext
openssl req -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -nodes \
  -subj "/CN=ombrac server" -keyout server.key -out server.csr
openssl x509 -req -in server.csr -CA ca.pem -CAkey ca.key -CAcreateserial -days 3650 \
  -extfile server.ext -out server.pem
```

Then one for each client:

```bash
printf 'extendedKeyUsage=clientAuth\n' > client.ext
openssl req -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -nodes \
  -subj "/CN=laptop" -keyout laptop.key -out laptop.csr
openssl x509 -req -in laptop.csr -CA ca.pem -CAkey ca.key -CAcreateserial -days 3650 \
  -extfile client.ext -out laptop.pem
```

`transport` of the server:

```json
{
  "tls_mode": "m-tls",
  "tls_cert": "server.pem",
  "tls_key": "server.key",
  "ca_cert": "ca.pem"
}
```

`transport` of the client:

```json
{
  "tls_mode": "m-tls",
  "ca_cert": "ca.pem",
  "client_cert": "laptop.pem",
  "client_key": "laptop.key"
}
```

Keep `ca.key` away from the server. A single certificate can't be revoked. To lock out a client, create a new CA and new certificates for the others.

## Security

- **Clients reach whatever the server can reach**, except its [loopback addresses](./configuration.md#access-to-the-server-itself). That includes its private network, and services of the server that listen on all addresses: a firewall that only blocks connections from outside does not stop those that come through the tunnel. Give the secret only to people who may use all that, let services listen on `127.0.0.1` only, or run the server where there is nothing else to reach.
- **The proxies of the client have no password.** Everybody who can connect to `endpoint.socks` or `endpoint.http` can use the tunnel, so bind them to `127.0.0.1`.
- **Do not pass the secret with `--secret` on a shared machine.** Other users can see the arguments of a program. Use a configuration file that only you can read.
- **`insecure` is for tests.** Only the secret protects the connection then, and somebody between the two can try to guess it. See [Secret](./configuration.md#secret).
