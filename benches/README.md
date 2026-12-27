# Benchmarks

There are two kinds, for two different questions.

| | Question | Where |
|---|---|---|
| Criterion benches | Did this change make a function slower? | `cargo bench -p benches` |
| Tunnel benchmark | How fast are the real binaries on a real network, and compared with other tunnels? | `benches/tunnel/run.py` |

## Tunnel benchmark

The latest results are in [the benchmark report](../docs/benchmarks.md), with the raw data in `benches/results`.

Runs the release binaries in two Linux network namespaces joined by an emulated link, then sends traffic through their SOCKS5 port.

It needs Linux on x86-64, root, Python 3.9+, `iproute2` and `openssl`. It does not need `tc netem`: `tunnel-bench netem` emulates the link with two TUN devices.

```bash
cargo build --release -p benches --bin tunnel-bench
cargo build --release --features binary --bin ombrac-client --bin ombrac-server

# Everything. Takes many hours, so pick a subset first.
sudo python3 benches/tunnel/run.py run

# A quick look
sudo python3 benches/tunnel/run.py run --scenarios ocean --cases down-1 \
    --subjects direct,ombrac,hysteria2 --repeats 3 --secs 10

python3 benches/tunnel/run.py report
```

Results are appended to `target/tunnel-bench/results.jsonl`. Runs already in that file are skipped, so an interrupted run can be resumed. Process logs are in `target/tunnel-bench/logs`.

### Scenarios

| Name | RTT | Jitter | Loss each way | Rate |
|---|---|---|---|---|
| `lan` | none added | none | none | unlimited |
| `region` | 30 ms | none | none | 1 Gbit/s |
| `ocean` | 150 ms | none | 0.1% | 1 Gbit/s |
| `congested` | 200 ms | none | 1% | 200 Mbit/s |
| `mobile` | 60 ms | ±10 ms each way | 2% | 50 Mbit/s |
| `home` | 50 ms | none | none | 100 Mbit/s |
| `home-shallow` | 50 ms | none | none | 100 Mbit/s |

Packets queue for at most 100 ms, or 20 ms on `home-shallow`, and are dropped after that. Jitter never reorders packets, so a busy `mobile` link has an RTT closer to 70 ms.

The two `home` links are meant for the cases `share-cubic` and `share-bbr`. These run one download through the subject next to one plain TCP download with that congestion control, to see how they share the link. Both the links and the cases run only when named:

```bash
sudo python3 benches/tunnel/run.py run --scenarios home,home-shallow --cases share-cubic \
    --subjects direct,ombrac --secs 15 --warmup 10
```

### Subjects

| Name | What it is |
|---|---|
| `direct` | Plain TCP or UDP without a tunnel |
| `quinn` | Bare streams of `ombrac-quic`, the QUIC implementation of ombrac, with its default settings. The gap to `ombrac` is the cost of everything above QUIC. The name is from the time when that was quinn |
| `ombrac` | Default settings |
| `ombrac-tun` | ombrac through its TUN device instead of SOCKS5, so the client also runs the userspace TCP/IP stack |
| `ombrac-base`, `ombrac-tun-base` | Older ombrac binaries that you put in `target/base`, to compare before and after a change. Run only when named in `--subjects` |
| `hysteria2` | Hysteria 2 without a bandwidth setting, so it uses BBR and not Brutal |
| `tuic`, `tuic-bbr` | TUIC as implemented by sing-box, with its default Cubic and with BBR |
| `shadowsocks` | shadowsocks-rust, `2022-blake3-aes-128-gcm`, over TCP with the kernel's congestion control |

The other tunnels are downloaded as pinned releases and checked against a SHA-256 hash.

### Cases

| Name | What it measures |
|---|---|
| `down-N`, `up-N` | Throughput of N streams at once, after the warm-up |
| `start-1` | One download from its very beginning: the first two seconds, including the time to connect. `--secs` and `--warmup` do not change it |
| `latency` | Time to the first byte on new connections, and round trips on an open one |
| `latency-loaded` | The same while 4 downloads run |
| `udp` | Loss and round trips of 1,000 packets per second |
| `share-cubic`, `share-bbr` | See above |

The load generator names its target by domain, as browsers do. ombrac starts sending to domains without waiting for the server ([`fast_open`](../docs/configuration.md#fast-open)), which saves a round trip in `latency` and `start-1`.

### Reading the results

- Throughput is counted where the data arrives, after the warm-up.
- Compare numbers from the same machine only, and check that `direct` is well above the tunnels.
- On a machine with 8 or more cores, use `--cpus-client`, `--cpus-server` and `--cpus-tools` to keep the processes apart. With fewer cores they compete for CPU, which holds back every tunnel, most of all in `lan`.
- `kernel_drops` in the results file counts packets lost inside the hosts instead of on the link. `tx_queue` should be 0. A high `udp_receive_buffer` means that the receiver could not keep up, or that `net.core.rmem_max` is too low for the buffer it asked for.
- In `latency-loaded`, compare `Background Mbps` too. A subject that does not fill the link keeps its delay low without effort.
- For one stream over a link with delay, `direct` and `shadowsocks` are limited by `net.ipv4.tcp_wmem`.
- shadowsocks has no TLS handshake and runs over TCP, so its setup time is not directly comparable.
