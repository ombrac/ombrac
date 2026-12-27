# TUN Device

With a TUN device, the client carries the traffic of a whole computer, also of applications that know nothing about proxies.

The client creates the device and carries what arrives there. **It does not change the routes or the DNS settings of the system.** Without the steps below nothing is sent through the tunnel.

## Configuration

```json
{
  "secret": "your-secret",
  "server": "your-server.example.com:443",
  "endpoint": {
    "tun": {
      "tun_ipv4": "198.19.0.1/24"
    }
  }
}
```

The address is only used between the system and the client. This one is from a range that is reserved for benchmarks, so it does not collide with other networks. `socks` and `http` can be set at the same time.

Creating a device takes administrator rights:

| System | What the client needs |
|--------|-----------------------|
| Linux | root, or the capability `CAP_NET_ADMIN` |
| macOS | root |
| Windows | An administrator, and [`wintun.dll`](https://www.wintun.net/) for your CPU next to `ombrac-client.exe` |

When the device is ready, the client logs its name:

```
starting tun endpoint, name: Ok("tun0"), mtu: Ok(1500), ip: Ok([198.19.0.1])
```

## Routes and DNS

Three things are needed, in this order:

1. A route to the server through your normal gateway. Otherwise the packets of the tunnel would go into the tunnel.
2. Routes for everything else to the device. Two routes for one half of the Internet each win over the default route without replacing it, so they leave nothing behind when the device goes away.
3. A public DNS server, such as `1.1.1.1`. The client only sees DNS queries that go through the device, and one in your own network is reached directly.

### Linux

Save this as `/etc/ombrac/routes.sh`, fill in `SERVER`, and make it executable with `sudo chmod +x /etc/ombrac/routes.sh`:

```sh
#!/bin/sh
# Sends all IPv4 traffic and DNS through the TUN device of ombrac-client.
set -e

SERVER=203.0.113.10  # IP address of ombrac-server
TUN=tun0             # see "starting tun endpoint" in the log of the client
DNS=1.1.1.1          # any public resolver

# The client creates the device once it is connected.
for _ in $(seq 100); do
    ip link show "$TUN" >/dev/null 2>&1 && break
    sleep 0.1
done

# The tunnel itself must not go through the tunnel.
GATEWAY=$(ip route show default | awk '{ print $3; exit }')
ip route replace "$SERVER" via "$GATEWAY"

# Two halves win over the default route without replacing it.
ip route replace 0.0.0.0/1 dev "$TUN"
ip route replace 128.0.0.0/1 dev "$TUN"

resolvectl dns "$TUN" "$DNS"
resolvectl domain "$TUN" '~.'
resolvectl flush-caches
```

Run it with `sudo` after the client has started. `resolvectl` belongs to systemd-resolved. Without that, replace the three last lines and put `nameserver 1.1.1.1` into `/etc/resolv.conf`.

When the client stops, the device disappears together with its routes and DNS settings, and traffic takes the normal way again. Run the script again when the client was restarted, or when you have changed to another network.

### macOS

The device is called `utun` with a number. Take the name from the log, and the gateway from `route -n get default`:

```bash
sudo route -n add -host 203.0.113.10 192.168.1.1     # server, gateway
sudo route -n add -net 0.0.0.0/1 -interface utun4
sudo route -n add -net 128.0.0.0/1 -interface utun4
networksetup -setdnsservers Wi-Fi 1.1.1.1
```

To undo it, stop the client and run:

```bash
sudo route -n delete -host 203.0.113.10
networksetup -setdnsservers Wi-Fi empty
```

### Windows

In PowerShell as administrator. `ipconfig` shows the gateway:

```powershell
route add 203.0.113.10 mask 255.255.255.255 192.168.1.1     # server, gateway
New-NetRoute -InterfaceAlias tun0 -DestinationPrefix 0.0.0.0/1 -PolicyStore ActiveStore
New-NetRoute -InterfaceAlias tun0 -DestinationPrefix 128.0.0.0/1 -PolicyStore ActiveStore
Set-DnsClientServerAddress -InterfaceAlias tun0 -ServerAddresses 1.1.1.1
```

To undo it, stop the client and run `route delete 203.0.113.10`.

## Check that it works

```bash
curl https://api.ipify.org      # the address of your server
nslookup example.com            # an address that starts with 198.18.
```

## As a service

On Linux, this service starts the client and runs the script each time. Save it as `/etc/systemd/system/ombrac-client.service`, and the configuration as `/etc/ombrac/client.json` with mode `600`:

```ini
[Unit]
Description=Ombrac client
Wants=network-online.target
After=network-online.target

[Service]
ExecStart=/usr/local/bin/ombrac-client -c ${CREDENTIALS_DIRECTORY}/client.json
LoadCredential=client.json:/etc/ombrac/client.json
DynamicUser=yes
# Creates the TUN device, and sets up routes and DNS once it is there.
AmbientCapabilities=CAP_NET_ADMIN
CapabilityBoundingSet=CAP_NET_ADMIN
ExecStartPost=+/etc/ombrac/routes.sh

LimitNOFILE=1048576
Restart=always
RestartSec=5

[Install]
WantedBy=multi-user.target
```

```bash
sudo systemctl daemon-reload
sudo systemctl enable --now ombrac-client
```

## How it behaves

**Domains.** The client answers DNS queries itself, with an address from the `fake_dns` pool that stands for the domain. When an application connects to that address, the client sends the domain to the server, which looks it up. So no query leaves your computer. Browsers with an encrypted DNS of their own ask that through the tunnel instead. Domains only get an IPv4 address, and the server uses IPv6 if it has to. Queries for anything other than addresses, such as `MX`, are refused.

**Private addresses.** Your own network stays reachable, because the system has a more specific route to it. The client refuses private and reserved addresses such as `10.0.0.0/8` that still arrive at the device. For further private networks, such as those of a company, add routes that don't lead to the device.

**IPv6.** With the routes above, connections to an IPv6 address go past the tunnel. This only concerns applications that don't use DNS or bring their own. To carry IPv6 as well, set `tun_ipv6` to `fd00::1/64`, and add routes for `::/1` and `8000::/1` in the same way. If your computer reaches the server over IPv6, that address needs a route of its own.

**Ping.** Only TCP and UDP go through the tunnel, so `ping` gets no answer.

**Failures.** Applications are connected to the client itself, so they see a destination that can't be reached as a connection that is reset.

**HTTP/3.** Browsers use UDP port 443 for it. If that is slow, set `disable_udp_443` to `true`, and they use TCP.

**Phones.** On iOS and Android the application creates the device and passes it on as `tun_fd`, see [Embedding](./embedding.md).
