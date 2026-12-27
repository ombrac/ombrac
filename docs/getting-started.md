# Getting Started

This guide sets up a server and a client, and sends the traffic of an application through them. It takes about ten minutes.

You need a server with a public IP address, where you can open a UDP port. In the examples it is `your-server.example.com` with the address `203.0.113.10`.

## 1. Install

Both programs come in one archive. Install it on the server and on your computer.

**Linux**

```bash
curl -LO https://github.com/ombrac/ombrac/releases/latest/download/ombrac-x86_64-unknown-linux-musl.tar.gz
tar -xzf ombrac-x86_64-unknown-linux-musl.tar.gz
sudo install ombrac-server ombrac-client /usr/local/bin/
```

For ARM, replace `x86_64` with `aarch64`. The `musl` builds run on every distribution. The `gnu` builds need a recent one, such as Ubuntu 24.04 or Debian 13.

**macOS**

```bash
brew tap ombrac/tap && brew install ombrac
```

**Windows**

Download `ombrac-x86_64-pc-windows-msvc.tar.gz` from the [Releases page](https://github.com/ombrac/ombrac/releases) and unpack it.

**From source**

```bash
cargo install ombrac-client ombrac-server --features binary
```

This needs a current stable Rust and a C compiler, and NASM on Windows.

## 2. Create a secret

Server and client share a secret. Whoever knows it can use your server, so make it long and random:

```bash
openssl rand -base64 32
```

## 3. Get a certificate

The certificate proves to the client that it talks to your server. Take one of the two ways, on the server.

### With a domain

The domain has to point to your server, and TCP port 80 has to be reachable while the certificate is issued.

```bash
sudo certbot certonly --standalone -d your-server.example.com
```

The files are then in `/etc/letsencrypt/live/your-server.example.com/`.

### Without a domain

Create a certificate for the IP address of the server:

```bash
openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -nodes -days 3650 \
  -subj "/CN=ombrac" \
  -addext "subjectAltName=IP:203.0.113.10" \
  -addext "basicConstraints=critical,CA:FALSE" \
  -keyout privkey.pem -out fullchain.pem
```

Copy `fullchain.pem` to the client. It is not secret, but nobody should be able to replace it on the way. `privkey.pem` stays on the server.

## 4. Start the server

Save this as `server.json`, with your secret and the paths of your certificate:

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

To accept clients over IPv6 as well, use `"[::]:443"` for `listen`.

Allow **UDP** port 443 in the firewall of the server, and in the one of your hosting provider if it has one. Then start the server:

```bash
sudo ombrac-server -c server.json
```

It is ready when it says `serving clients on 4 threads`. The number depends on the machine.

## 5. Start the client

Save this as `client.json` on your computer:

```json
{
  "secret": "your-secret",
  "server": "your-server.example.com:443",
  "endpoint": {
    "socks": "127.0.0.1:1080",
    "http": "127.0.0.1:8080"
  }
}
```

If you made a certificate for the IP address, use that address and add the certificate:

```json
{
  "secret": "your-secret",
  "server": "203.0.113.10:443",
  "endpoint": {
    "socks": "127.0.0.1:1080",
    "http": "127.0.0.1:8080"
  },
  "transport": {
    "ca_cert": "fullchain.pem"
  }
}
```

Start it:

```bash
ombrac-client -c client.json
```

It says `connection established`, and then on which addresses the proxies listen. If it ends with an error instead, see [Troubleshooting](./troubleshooting.md).

## 6. Check that it works

Ask a website for your address, once directly and once through the tunnel:

```bash
curl https://api.ipify.org
curl --proxy socks5h://127.0.0.1:1080 https://api.ipify.org
```

The second answer has to be the address of your server.

## 7. Use it

| Application | Setting |
|-------------|---------|
| System-wide | SOCKS5 proxy `127.0.0.1` port `1080`, or HTTP and HTTPS proxy `127.0.0.1` port `8080`, in the network settings |
| Firefox | The same in *Settings → Network Settings*, with *Proxy DNS when using SOCKS v5* |
| Command line | `export https_proxy=http://127.0.0.1:8080 http_proxy=http://127.0.0.1:8080` |
| curl | `--proxy socks5h://127.0.0.1:1080`. With `socks5h` the server looks up the name, with `socks5` your computer does |

For applications without proxy settings, there are programs that create a network device and pass its traffic to a SOCKS5 proxy, such as [hev-socks5-tunnel](https://github.com/heiher/hev-socks5-tunnel) and [tun2socks](https://github.com/xjasonlyu/tun2socks). Their routes have to leave out the address of your server.

The proxies ask for no password. Leave them on `127.0.0.1`, unless everybody in your network may use them.

## Next steps

- Keep the server running and renew its certificate: [Deployment](./deployment.md)
- All settings: [Configuration Reference](./configuration.md)
