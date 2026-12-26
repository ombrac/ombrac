# Benchmark Report

How fast ombrac is next to Hysteria 2, TUIC and shadowsocks, and next to its last release. Measured on 26 December 2026 with 987 runs, mostly over five networks: a LAN and four emulated links. No run failed.

> **Read this first.** Everything ran on one 4-core cloud VM, with the client, the server, the load generator and the network emulator competing for the same cores. The numbers show how the tunnels compare on this machine. They do not predict the speed of a real connection, and nothing here was measured on the Internet.

## Summary

**Where ombrac does well**

- **One download over a long link.** At 150 ms and 0.1% loss it reaches 231 Mbit/s. Hysteria 2 reaches 207, TUIC 166.
- **Many downloads over a long link.** With 16 downloads on the same link it fills it at 937 Mbit/s. Hysteria 2 reaches 649, TUIC 510.
- **UDP.** It loses no more packets than the link does. Hysteria 2 and TUIC lose more, and have a longer tail.
- **CPU on lossy links.** At 200 ms and 1% loss, the server uses 15 s per GB for one download. Hysteria 2 uses 24, TUIC 25.
- **Since v0.7.13.** One download is 3 to 5 times as fast on *Region*, *Ocean* and *Congested*, and 1.7 times on the LAN.

**Where it does not**

- **shadowsocks is far faster on a LAN**: 8,523 Mbit/s against 2,775 for one download, with a quarter of the server CPU. It uses the TCP stack of the kernel, while QUIC runs in the process itself. On long links it also keeps up, once the kernel is [set up for it](#tcp-needs-a-larger-send-buffer).
- **Memory.** The server peaks at 54 to 98 MiB while downloading. v0.7.13 needed 12 to 44, Hysteria 2 25 to 75.
- **Response time on a busy LAN.** A round trip takes 6.1 ms while downloads run, against 1.7 ms for Hysteria 2.
- **New connections need two round trips**, like Hysteria 2 and shadowsocks. TUIC needs one.
- **Links with a short queue.** There ombrac pushes ordinary TCP traffic aside almost completely. So do the other tunnels with BBR, to a slightly lesser degree.

![Download speed of each tunnel on three networks](./benchmark-downloads.svg)

*For one download, shadowsocks and "no tunnel" are held back on the first two networks by the default TCP send buffer of Linux. See [below](#tcp-needs-a-larger-send-buffer).*

## What was tested

| Name | Version | Notes |
|---|---|---|
| ombrac | `main` at `077bb47` | Default settings, SOCKS5, static musl build like the release |
| ombrac v0.7.13 | Release binary | The last release when this was measured |
| Hysteria 2 | 2.13.0 | No bandwidth set, so it uses BBR and not Brutal |
| TUIC | sing-box 1.14.11 | With BBR. The default is Cubic, see below |
| shadowsocks | shadowsocks-rust 1.25.0 | `2022-blake3-aes-128-gcm` over TCP |
| Bare QUIC | quinn, as used by ombrac | No SOCKS5 and no proxy. The gap to ombrac is the cost of ombrac itself |
| No tunnel | Linux TCP or UDP | The baseline |

Plain TCP and shadowsocks use the congestion control of the kernel, which was BBR here.

TUIC with its default Cubic was run twice. It matches BBR on links without loss, but stays at 11 Mbit/s or less on every link with loss. The tables below show TUIC with BBR.

| Network | Round trip | Loss each way | Rate |
|---|---|---|---|
| LAN | none added | none | unlimited |
| Region | 30 ms | none | 1 Gbit/s |
| Ocean | 150 ms | 0.1% | 1 Gbit/s |
| Congested | 200 ms | 1% | 200 Mbit/s |
| Mobile | 60 ms ± 10 ms each way | 2% | 50 Mbit/s |

Packets wait at most 100 ms for the link and are dropped after that.

## Throughput

Mbit/s, median of 5 runs of 8 seconds, after 4 seconds of warm-up. On the LAN, runs of the same tunnel differ by up to a half, and those of v0.7.13 by a factor of two. Part of that is the VM, which changed in speed over the hours. Small differences mean nothing there.

**One download**

| | LAN | Region | Ocean | Congested | Mobile |
|---|--:|--:|--:|--:|--:|
| **ombrac** | 2,775 | 955 | 231 | 118 | 46 |
| ombrac v0.7.13 | 1,664 | 297 | 43 | 24 | 40 |
| Hysteria 2 | 2,731 | 932 | 207 | 105 | 46 |
| TUIC | 2,775 | 921 | 166 | 92 | 46 |
| shadowsocks | 8,523 | 749 | 98 | 61 | 47 |
| Bare QUIC | 2,836 | 954 | 228 | 118 | 47 |
| No tunnel | 12,723 | 713 | 100 | 57 | 46 |

**16 downloads at once**

| | LAN | Region | Ocean | Congested | Mobile |
|---|--:|--:|--:|--:|--:|
| **ombrac** | 3,590 | 951 | 937 | 187 | 46 |
| ombrac v0.7.13 | 2,538 | 921 | 528 | 180 | 46 |
| Hysteria 2 | 2,619 | 934 | 649 | 152 | 47 |
| TUIC | 2,529 | 934 | 510 | 160 | 46 |
| shadowsocks | 14,942 | 938 | 945 | 203 | 48 |
| Bare QUIC | 3,995 | 950 | 938 | 184 | 47 |
| No tunnel | 54,030 | 939 | 945 | 200 | 47 |

**One upload**

| | LAN | Region | Ocean | Congested | Mobile |
|---|--:|--:|--:|--:|--:|
| **ombrac** | 2,896 | 954 | 230 | 113 | 47 |
| ombrac v0.7.13 | 1,859 | 299 | 46 | 23 | 39 |
| Hysteria 2 | 2,610 | 926 | 210 | 104 | 46 |
| TUIC | 2,821 | 912 | 166 | 91 | 46 |
| shadowsocks | 7,053 | 753 | 106 | 60 | 45 |
| Bare QUIC | 2,875 | 953 | 231 | 118 | 47 |
| No tunnel | 14,070 | 731 | 106 | 55 | 46 |

**100 downloads at once** (3 runs)

| | LAN | Ocean |
|---|--:|--:|
| **ombrac** | 3,075 | 937 |
| ombrac v0.7.13 | 2,091 | 530 |
| Hysteria 2 | 1,974 | 735 |
| TUIC | 1,919 | 563 |
| shadowsocks | 13,254 | 940 |
| Bare QUIC | 3,697 | 950 |
| No tunnel | 57,788 | 946 |

- On *Region*, everything from about 930 Mbit/s is a full link. The differences above that are only protocol overhead.
- For one download on *Congested*, the ranges of ombrac (108–123) and Hysteria 2 (97–110) overlap a little. On *Ocean* they do not.
- Outside the LAN, ombrac is as fast as bare QUIC. What limits it there is the transport, not the proxy.

### TCP needs a larger send buffer

For one download, plain TCP and shadowsocks are slower than ombrac on links with delay. That is not a limit of TCP. By default, Linux holds at most 4 MiB of unsent and unacknowledged data per TCP connection, which is too little for a long link. We raised `net.ipv4.tcp_wmem` to 64 MiB and ran both again, twice, on *Region* and *Ocean*:

| One download, Mbit/s | Region | Ocean |
|---|--:|--:|
| shadowsocks | 749 → 935 | 98 → 432 |
| No tunnel | 713 → 936 | 100 → 427 |
| ombrac, for comparison | 955 | 231 |

With this setting, shadowsocks is nearly twice as fast as ombrac on *Ocean*. ombrac needs no such setting for the speeds in this report, except for the UDP receive buffer described in the [configuration reference](./configuration.md#udp-receive-buffer). This machine already allowed the full 4 MiB for it.

## CPU

Seconds of CPU time on the server per GB transferred. Less is better.

| | LAN | Region | Ocean | Congested | Mobile |
|---|--:|--:|--:|--:|--:|
| **One download** | | | | | |
| ombrac | 3.9 | 4.9 | 12.2 | 14.9 | 12.1 |
| ombrac v0.7.13 | 4.7 | 11.4 | 16.1 | 20.3 | 15.0 |
| Hysteria 2 | 3.8 | 7.7 | 10.1 | 23.6 | 35.3 |
| TUIC | 3.7 | 5.7 | 11.2 | 24.9 | 35.5 |
| shadowsocks | 0.9 | 1.4 | 0.9 | 0.9 | 0.8 |
| **16 downloads** | | | | | |
| ombrac | 2.5 | 6.3 | 7.5 | 22.0 | 16.4 |
| ombrac v0.7.13 | 3.7 | 7.1 | 11.2 | 22.7 | 30.0 |
| Hysteria 2 | 3.7 | 7.0 | 6.4 | 27.1 | 29.8 |
| TUIC | 3.6 | 6.9 | 7.4 | 26.2 | 32.2 |
| shadowsocks | 0.9 | 0.9 | 1.0 | 1.0 | 1.2 |

On *Ocean*, ombrac uses about a fifth more server CPU per GB than Hysteria 2. The client of ombrac uses less CPU than those of Hysteria 2 and TUIC for downloads on every network.

## Memory

Peak resident memory of the server in MiB. "Idle" is with one connected client, before any load.

| | Idle | LAN | Region | Ocean | Congested | Mobile |
|---|--:|--:|--:|--:|--:|--:|
| **One download** | | | | | | |
| ombrac | 24 | 62 | 64 | 64 | 60 | 54 |
| ombrac v0.7.13 | 10 | 12 | 12 | 13 | 12 | 12 |
| Hysteria 2 | 20 | 25 | 44 | 44 | 43 | 25 |
| TUIC | 51 | 57 | 72 | 70 | 69 | 56 |
| shadowsocks | 8 | 9 | 9 | 9 | 9 | 9 |
| **16 downloads** | | | | | | |
| ombrac | 24 | 86 | 88 | 88 | 98 | 72 |
| ombrac v0.7.13 | 10 | 29 | 34 | 30 | 44 | 31 |
| Hysteria 2 | 20 | 28 | 47 | 75 | 48 | 27 |
| TUIC | 51 | 61 | 80 | 96 | 83 | 60 |
| shadowsocks | 8 | 11 | 11 | 11 | 11 | 11 |

Larger flow-control windows are one reason why ombrac needs more than v0.7.13. They can be [lowered](./configuration.md#flow-control-windows) on servers with little memory, at the cost of speed over long links.

## Latency

**Time to the first byte on a new connection**, median in ms, 3 runs.

| | LAN | Region | Ocean | Congested | Mobile |
|---|--:|--:|--:|--:|--:|
| **ombrac** | 1.07 | 62 | 302 | 402 | 142 |
| ombrac v0.7.13 | 1.24 | 63 | 303 | 403 | 142 |
| Hysteria 2 | 1.48 | 63 | 303 | 403 | 141 |
| TUIC | 1.22 | 32 | 152 | 202 | 72 |
| shadowsocks | 0.84 | 62 | 302 | 402 | 139 |
| No tunnel | 0.14 | 62 | 302 | 402 | 141 |

ombrac waits until the server confirms that it reached the target, so applications learn about a failed connection right away. TUIC does not wait and saves a round trip.

On an open connection without other traffic, every tunnel adds less than 1 ms to the round trip.

**Round trip on an open connection while 4 downloads run**, in ms, 3 runs. The last column of each network is what the downloads achieved meanwhile, in Mbit/s. A tunnel that leaves the link half empty has an easy time keeping the delay low.

| | LAN p50 | p99 | Mbit/s | Region p50 | p99 | Mbit/s | Ocean p50 | p99 | Mbit/s |
|---|--:|--:|--:|--:|--:|--:|--:|--:|--:|
| **ombrac** | 6.1 | 23 | 3,328 | 49 | 68 | 953 | 167 | 187 | 849 |
| ombrac v0.7.13 | 4.7 | 14 | 2,300 | 39 | 56 | 841 | 151 | 159 | 188 |
| Hysteria 2 | 1.7 | 5.2 | 2,119 | 61 | 94 | 944 | 180 | 260 | 520 |
| TUIC | 1.8 | 4.8 | 2,329 | 59 | 69 | 944 | 175 | 309 | 427 |
| shadowsocks | 1.3 | 20 | 12,330 | 99 | 104 | 947 | 151 | 153 | 403 |
| No tunnel | 0.5 | 5.3 | 40,676 | 96 | 98 | 948 | 151 | 151 | 405 |

| | Congested p50 | p99 | Mbit/s | Mobile p50 | p99 | Mbit/s |
|---|--:|--:|--:|--:|--:|--:|
| **ombrac** | 265 | 395 | 184 | 137 | 310 | 47 |
| ombrac v0.7.13 | 205 | 413 | 98 | 171 | 465 | 46 |
| Hysteria 2 | 451 | 724 | 145 | 133 | 288 | 47 |
| TUIC | 203 | 501 | 171 | 133 | 273 | 47 |
| shadowsocks | 231 | 851 | 182 | 146 | 591 | 47 |
| No tunnel | 231 | 299 | 180 | 147 | 601 | 47 |

On *Region*, ombrac fills the link with the shortest delay of the tunnels that do so. On *Congested*, TUIC has a shorter median delay at nearly the same speed. The p99 values on *Congested* and *Mobile* rest on few samples and vary a lot between runs.

## UDP

1,000 packets of 1,000 bytes per second to an echo server, median of 3 runs. Loss counts both directions.

| | Region loss | p99 ms | Ocean loss | p99 ms | Congested loss | p99 ms | Mobile loss | p99 ms |
|---|--:|--:|--:|--:|--:|--:|--:|--:|
| **ombrac** | 0.00% | 31 | 0.20% | 151 | 1.95% | 201 | 3.87% | 130 |
| ombrac v0.7.13 | 0.00% | 31 | 0.20% | 152 | 1.98% | 201 | 3.88% | 80 |
| Hysteria 2 | 0.78% | 154 | 1.38% | 324 | 4.43% | 441 | 4.97% | 193 |
| TUIC | 0.00% | 32 | 1.26% | 311 | 4.36% | 435 | 4.86% | 183 |
| shadowsocks | 0.00% | 31 | 0.18% | 151 | 1.99% | 201 | 4.03% | 79 |
| No tunnel | 0.00% | 31 | 0.18% | 151 | 1.99% | 201 | 4.04% | 79 |

- No tunnel lost a packet on the LAN. The median round trip is within 2 ms of plain UDP everywhere.
- The extra loss of Hysteria 2 and TUIC did not happen on the link. The kernel dropped those packets because a UDP socket on one of the hosts was full. In one run of each on *Ocean* that we looked into, it was the local SOCKS5 socket of the tunnel client, which did not read for a moment.
- On *Mobile*, ombrac has a longer tail than v0.7.13: 130 ms against 80. The new congestion control is the likely reason, but we have not confirmed it.
- shadowsocks forwards UDP as UDP and has no QUIC connection that could hold packets back.

## Sharing a link with other traffic

One download through the tunnel next to one ordinary TCP download, on a link with 100 Mbit/s and 50 ms. Shown is the tunnel's share of the traffic in percent, as median and range of 3 runs. 50 is a fair split.

| | Cubic, 100 ms queue | BBR, 100 ms queue | Cubic, 20 ms queue |
|---|--:|--:|--:|
| **ombrac** | 42 (41–43) | 35 (30–65) | 99 (99–99) |
| ombrac v0.7.13 | 68 (65–68) | 40 (35–41) | 98 (98–99) |
| Hysteria 2 | 52 (51–53) | 56 (52–56) | 97 (97–97) |
| TUIC | 41 (41–42) | 55 (51–57) | 97 (97–97) |
| shadowsocks | 37 (36–39) | 49 (49–51) | 92 (91–93) |
| No tunnel (BBR) | 36 (35–36) | 49 (49–50) | 92 (91–92) |

With a queue much shorter than the round trip, Cubic gets almost nothing next to any flow that uses BBR, tunnel or not: 1 Mbit/s next to ombrac, 3 next to Hysteria 2 and 8 next to plain TCP with BBR. This is a known weakness of BBR version 1, which does not slow down when packets are lost. If this matters on your network, set `congestion` to `cubic`. That was not measured here, and Cubic is much slower on links with loss.

## TUN

The TUN endpoint runs a TCP/IP stack inside the client, which costs speed where CPU is the limit. Median of 3 runs, in Mbit/s.

| | LAN, one download | 16 downloads | One upload | Ocean, one download | 16 downloads | One upload |
|---|--:|--:|--:|--:|--:|--:|
| **ombrac, TUN** | 1,989 | 2,204 | 1,553 | 225 | 940 | 225 |
| ombrac v0.7.13, TUN | 802 | 1,443 | 573 | 45 | 528 | 43 |
| ombrac, SOCKS5 | 2,775 | 3,590 | 2,896 | 231 | 937 | 230 |

With 16 downloads on the LAN, the client in TUN mode peaks at 255 MiB of memory. With SOCKS5 it is 48.

## Limits of this report

- **One VM with 4 cores.** An Intel Xeon at 2.80 GHz with Linux 6.18. LAN results show which tunnel needs the least CPU, not what separate machines would reach.
- **Emulated links.** Loss is random and the rate is constant. Real networks lose packets in bursts and carry other traffic. Networks that slow down UDP on purpose would hurt every QUIC tunnel here, but not shadowsocks.
- **Default settings.** Each tunnel can probably be made faster for a given network. In particular, Hysteria 2 has its own Brutal mode, which was not tested.
- **We wrote both ombrac and this benchmark.** The scripts and raw data are public so that others can check them.

## Reproduce it

[`benches/README.md`](../benches/README.md) explains the tool. The settings used here, repeated in rounds so that changes in the speed of the machine affect every tunnel alike:

```bash
SUBJECTS=direct,quinn,ombrac,ombrac-base,hysteria2,tuic-bbr,shadowsocks
OTHERS=direct,ombrac,ombrac-base,hysteria2,tuic-bbr,shadowsocks
run() { sudo python3 benches/tunnel/run.py run --repeats 1 --first-repeat "$ROUND" "$@"; }

# 5 rounds
run --subjects $SUBJECTS --cases down-1,down-16,up-1 --secs 8 --warmup 4
# 3 rounds
run --subjects $SUBJECTS --cases latency,latency-loaded,udp --secs 12
run --subjects $SUBJECTS --cases down-100 --scenarios lan,ocean --secs 8 --warmup 4
run --subjects $OTHERS --cases share-cubic --scenarios home,home-shallow --secs 15 --warmup 10
run --subjects $OTHERS --cases share-bbr --scenarios home --secs 15 --warmup 10
run --subjects ombrac-tun,ombrac-tun-base --cases down-1,down-16,up-1 --scenarios lan,ocean --secs 8 --warmup 4
# 2 rounds
run --subjects tuic --cases down-1,down-16,up-1 --secs 8 --warmup 4
```

`ombrac-base` runs the v0.7.13 release binaries from `target/base`. A full pass takes about four hours.

All results with their ranges are in [`benches/results/2026-12-26.md`](../benches/results/2026-12-26.md), next to the raw data. The commits named in the raw data differ from `077bb47` only in the benchmark tool.
