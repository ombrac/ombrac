# Benchmark Report

How fast ombrac v0.9.0 is next to Hysteria 2, TUIC and shadowsocks. Measured on 27 December 2026 with the binaries from the [releases page](https://github.com/ombrac/ombrac/releases/tag/v0.9.0), in 624 runs, mostly over five networks: a LAN and four emulated links. None of them failed.

> **Read this first.** Everything ran on one 4-core cloud VM, with the client, the server, the load generator and the network emulator competing for the same cores. The numbers show how the tunnels compare on this machine. They do not predict the speed of a real connection, and nothing here was measured on the Internet.

## Summary

**Where ombrac does well**

- **One download over a long link.** At 150 ms and 0.1% loss it fills the 1 Gbit/s link with 956 Mbit/s. Hysteria 2 reaches 209, TUIC 169.
- **One download over a link with much loss.** At 200 ms and 1% loss it carries 187 of 200 Mbit/s. Hysteria 2 reaches 104, TUIC 93.
- **The start of a download.** In the first two seconds on the long link it carries 391 Mbit/s on average, against 64 and 56.
- **LAN.** One download reaches 6.5 Gbit/s, more than twice as much as Hysteria 2 and TUIC, with about a third of the CPU time per GB.
- **New connections to a domain need one round trip**, like TUIC. Hysteria 2 and shadowsocks need two.
- **Response time on a busy link.** On three of the four emulated links, a round trip through ombrac takes hardly longer while downloads run than on an idle connection. On *Mobile* it takes longer, but less than through the other tunnels.
- **UDP.** It loses no more packets than the link does. Hysteria 2 and TUIC lose more on long links, and have a longer tail there.

**Where it does not**

- **shadowsocks is faster on a LAN**, 1.6 times for one download and 3.5 times for 16. It uses the TCP stack of the kernel, while QUIC runs in the process itself.
- **Memory.** On most networks the server needs more than that of Hysteria 2: for one download 43 MiB against 32 on the LAN, and 89 against 49 on *Ocean*. shadowsocks needs 9. The [gnu build](#the-gnu-build-of-ombrac) of ombrac needs less than the one measured here.
- **Response time on a busy LAN.** A round trip takes 2.9 ms while downloads run, against 1.8 ms for Hysteria 2 and 1.7 ms for TUIC. These carry about half as much meanwhile.
- **Links with a short queue.** There ombrac still pushes ordinary TCP traffic aside, although a little less than the others.

![Download speed of each tunnel on three networks](./benchmark-downloads.svg)

*For one download, shadowsocks and "no tunnel" are held back on the first two networks by the default TCP send buffer of Linux. See [below](#tcp-needs-a-larger-send-buffer).*

## What was tested

| Name | Version | Released | Notes |
|---|---|---|---|
| ombrac | [0.9.0](https://github.com/ombrac/ombrac/releases/tag/v0.9.0) | 27 December 2026 | Default settings, SOCKS5, the `x86_64-unknown-linux-musl` build |
| Hysteria 2 | [2.14.1](https://github.com/apernet/hysteria/releases/tag/app/v2.14.1) | 15 December 2026 | No bandwidth set, so it uses BBR and not Brutal |
| TUIC | [sing-box 1.14.11](https://github.com/SagerNet/sing-box/releases/tag/v1.14.11) | 23 December 2026 | With BBR. The default is Cubic, see below |
| shadowsocks | [shadowsocks-rust 1.25.0](https://github.com/shadowsocks/shadowsocks-rust/releases/tag/v1.25.0) | 26 August 2026 | `2022-blake3-aes-128-gcm` over TCP |
| No tunnel | Linux TCP or UDP | | The baseline |

These were the latest stable versions on the day of the test. All binaries are the ones that the projects publish. ombrac has two builds for Linux, and this is the one that [Getting Started](./getting-started.md#1-install) recommends. The other one is [a little faster](#the-gnu-build-of-ombrac).

Plain TCP and shadowsocks use the congestion control of the kernel, which was BBR here. TUIC with its default Cubic was not measured this time. In [an earlier test](https://github.com/ombrac/ombrac/blob/v0.8.0/docs/benchmarks.md) it matched BBR on links without loss, but stayed at 11 Mbit/s or less on every link with loss.

| Network | Round trip | Loss each way | Rate |
|---|---|---|---|
| LAN | none added | none | unlimited |
| Region | 30 ms | none | 1 Gbit/s |
| Ocean | 150 ms | 0.1% | 1 Gbit/s |
| Congested | 200 ms | 1% | 200 Mbit/s |
| Mobile | 60 ms ± 10 ms each way | 2% | 50 Mbit/s |

Packets wait at most 100 ms for the link and are dropped after that.

## Throughput

Mbit/s, median of 3 runs of 6 seconds, after 4 seconds of warm-up. On the LAN, runs of the same tunnel differ by up to 15%, and with 100 downloads by up to a quarter. Smaller differences mean nothing there. All tunnels are slower on the LAN than in the [report before](https://github.com/ombrac/ombrac/blob/v0.9.0/docs/benchmarks.md), because this VM is slower. Compare numbers within this report only.

**One download**

| | LAN | Region | Ocean | Congested | Mobile |
|---|--:|--:|--:|--:|--:|
| **ombrac** | 6,492 | 958 | 956 | 187 | 48 |
| Hysteria 2 | 2,777 | 962 | 209 | 104 | 48 |
| TUIC | 3,032 | 963 | 169 | 93 | 48 |
| shadowsocks | 10,489 | 743 | 108 | 60 | 48 |
| No tunnel | 20,816 | 734 | 109 | 60 | 48 |

**16 downloads at once**

| | LAN | Region | Ocean | Congested | Mobile |
|---|--:|--:|--:|--:|--:|
| **ombrac** | 6,308 | 958 | 955 | 190 | 47 |
| Hysteria 2 | 2,509 | 964 | 683 | 152 | 48 |
| TUIC | 2,563 | 964 | 552 | 147 | 48 |
| shadowsocks | 22,355 | 965 | 960 | 200 | 48 |
| No tunnel | 76,408 | 965 | 972 | 187 | 48 |

**100 downloads at once**

| | LAN | Ocean |
|---|--:|--:|
| **ombrac** | 5,938 | 946 |
| Hysteria 2 | 2,071 | 769 |
| TUIC | 2,171 | 596 |
| shadowsocks | 22,043 | 954 |
| No tunnel | 81,210 | 958 |

**One upload**

| | LAN | Region | Ocean | Congested | Mobile |
|---|--:|--:|--:|--:|--:|
| **ombrac** | 6,549 | 952 | 952 | 189 | 47 |
| Hysteria 2 | 2,767 | 963 | 213 | 110 | 48 |
| TUIC | 3,007 | 952 | 175 | 90 | 48 |
| shadowsocks | 10,898 | 741 | 106 | 60 | 48 |
| No tunnel | 20,575 | 736 | 103 | 57 | 49 |

- On *Region* and *Ocean*, everything from about 930 Mbit/s is a full link. The differences above that are only protocol overhead, or data that was still in a queue when the measurement began.
- ombrac fills every emulated link with a single stream, or nearly so. The other QUIC tunnels do that only on *Region* and *Mobile*.
- With 100 downloads on *Ocean*, one of the three runs of shadowsocks and of plain TCP stayed at 27 Mbit/s. Both were runs with the same pattern of lost packets. The other two reached 950 or more.

**The first two seconds of one download**

| | LAN | Region | Ocean | Congested | Mobile |
|---|--:|--:|--:|--:|--:|
| **ombrac** | 6,553 | 898 | 391 | 60 | 42 |
| Hysteria 2 | 2,779 | 842 | 64 | 13 | 33 |
| TUIC | 3,200 | 850 | 56 | 14 | 35 |
| shadowsocks | 11,095 | 641 | 33 | 3 | 30 |
| No tunnel | 28,212 | 633 | 33 | 3 | 31 |

This is what counts for a web page or a short file, as few of them take longer. The time includes opening the connection through the tunnel.

### TCP needs a larger send buffer

For one download, plain TCP and shadowsocks are slower than ombrac on links with delay. For the most part that is not a limit of TCP. By default, Linux holds at most 4 MiB of unsent and unacknowledged data per TCP connection, which is too little for a long link. We raised `net.ipv4.tcp_wmem` to 64 MiB and ran both again, 3 times each:

| One download, Mbit/s | Region | Ocean |
|---|--:|--:|
| shadowsocks | 743 → 965 | 108 → 438 |
| No tunnel | 734 → 965 | 109 → 443 |
| **ombrac**, for comparison | 958 | 956 |

ombrac needs no such setting for the speeds in this report, except for the UDP receive buffer described in the [configuration reference](./configuration.md#udp-receive-buffer). This machine already allowed the full 4 MiB for it.

### The gnu build of ombrac

The [releases page](https://github.com/ombrac/ombrac/releases/tag/v0.9.0) has two builds for Linux. The `musl` build runs on every distribution and is the one in all other tables. The `gnu` build needs a recent distribution. It is about a tenth faster where the CPU is the limit, and needs much less memory:

| | LAN, one download | 16 downloads | Ocean, one download | 16 downloads |
|---|--:|--:|--:|--:|
| **Mbit/s** | | | | |
| musl | 6,492 | 6,308 | 956 | 955 |
| gnu | 7,340 | 6,914 | 954 | 953 |
| **Peak memory of the server, MiB** | | | | |
| musl | 43 | 45 | 89 | 85 |
| gnu | 17 | 19 | 56 | 55 |

The likely reason for the memory is the allocator. The `musl` build brings its own, mimalloc, because that of musl is slow with several threads.

## CPU

Seconds of CPU time per GB transferred. Less is better.

**Server**

| | LAN | Region | Ocean | Congested | Mobile |
|---|--:|--:|--:|--:|--:|
| **down-1** |  |  |  |  |  |
| ombrac | 1.2 | 2.7 | 2.9 | 7.8 | 7.8 |
| Hysteria 2 | 3.5 | 7.1 | 8.8 | 20.3 | 29.3 |
| TUIC | 3.3 | 4.9 | 9.2 | 21.9 | 31.3 |
| shadowsocks | 0.7 | 0.8 | 0.6 | 0.7 | 0.5 |
| **down-16** |  |  |  |  |  |
| ombrac | 1.2 | 2.8 | 2.9 | 7.2 | 8.8 |
| Hysteria 2 | 3.4 | 6.1 | 5.8 | 23.1 | 25.6 |
| TUIC | 3.3 | 6.1 | 6.5 | 22.6 | 27.9 |
| shadowsocks | 0.6 | 0.6 | 0.6 | 0.8 | 1.0 |

**Client**

| | LAN | Region | Ocean | Congested | Mobile |
|---|--:|--:|--:|--:|--:|
| **down-1** |  |  |  |  |  |
| ombrac | 1.2 | 3.0 | 3.0 | 7.8 | 8.5 |
| Hysteria 2 | 4.2 | 6.5 | 8.6 | 22.5 | 21.0 |
| TUIC | 3.7 | 6.4 | 8.6 | 24.4 | 20.8 |
| shadowsocks | 0.8 | 2.2 | 1.8 | 1.4 | 1.6 |
| **down-16** |  |  |  |  |  |
| ombrac | 1.3 | 3.5 | 3.3 | 8.1 | 10.9 |
| Hysteria 2 | 5.5 | 9.6 | 9.9 | 25.6 | 24.4 |
| TUIC | 5.4 | 9.6 | 10.1 | 26.0 | 25.2 |
| shadowsocks | 0.5 | 3.8 | 1.9 | 1.6 | 2.8 |

Each connection stays on one thread of the server. That saves most of the time that threads spend on waking each other, but a single client can't use more than one core for the tunnel, or a little more with the work of the kernel.

## Memory

Peak resident memory in MiB. "Idle" is with one connected client, before any load.

**Server**

| | Idle | LAN | Region | Ocean | Congested | Mobile |
|---|--:|--:|--:|--:|--:|--:|
| **down-1** |  |  |  |  |  |  |
| ombrac | 37 | 43 | 49 | 89 | 55 | 39 |
| Hysteria 2 | 26 | 32 | 50 | 49 | 48 | 32 |
| TUIC | 50 | 57 | 73 | 69 | 67 | 56 |
| shadowsocks | 9 | 9 | 9 | 9 | 9 | 9 |
| **down-16** |  |  |  |  |  |  |
| ombrac | 37 | 45 | 51 | 85 | 55 | 45 |
| Hysteria 2 | 26 | 35 | 53 | 81 | 55 | 33 |
| TUIC | 50 | 61 | 78 | 94 | 82 | 60 |
| shadowsocks | 9 | 11 | 11 | 11 | 12 | 12 |

**Client**

| | Idle | LAN | Region | Ocean | Congested | Mobile |
|---|--:|--:|--:|--:|--:|--:|
| **down-1** |  |  |  |  |  |  |
| ombrac | 21 | 27 | 23 | 113 | 57 | 27 |
| Hysteria 2 | 26 | 33 | 32 | 48 | 49 | 33 |
| TUIC | 51 | 59 | 57 | 66 | 65 | 57 |
| shadowsocks | 9 | 9 | 9 | 9 | 9 | 9 |
| **down-16** |  |  |  |  |  |  |
| ombrac | 21 | 29 | 23 | 77 | 51 | 27 |
| Hysteria 2 | 26 | 36 | 33 | 55 | 45 | 33 |
| TUIC | 51 | 62 | 57 | 72 | 79 | 58 |
| shadowsocks | 9 | 12 | 12 | 12 | 12 | 12 |

The sender keeps data until it is acknowledged, and the receiver keeps what arrives after a lost packet. At 1 Gbit/s and 150 ms that is about 20 MB on each side in any case, and more while the speed is still rising. The [flow-control windows](./configuration.md#flow-control-windows) limit it. The `musl` build of ombrac adds about 25 MiB on the server, see [above](#the-gnu-build-of-ombrac).

## Latency

**Time to the first byte on a new connection**, median in ms, 3 runs.

| | LAN | Region | Ocean | Congested | Mobile |
|---|--:|--:|--:|--:|--:|
| **ombrac** | 0.44 | 31 | 151 | 201 | 75 |
| Hysteria 2 | 1.19 | 62 | 303 | 403 | 140 |
| TUIC | 0.95 | 32 | 152 | 202 | 73 |
| shadowsocks | 0.68 | 62 | 302 | 402 | 139 |
| No tunnel | 0.12 | 61 | 302 | 402 | 143 |

ombrac and TUIC tell the application that it is connected before the server has reached the target. ombrac does so only when the target is a domain, as it was here, and an application learns about a failure when the connection is reset. This can be [switched off](./configuration.md#fast-open).

On an open connection without other traffic, every tunnel adds about half a millisecond or less to the round trip. On *Mobile*, the jitter of the link hides the difference.

**Round trip on an open connection while 4 downloads run**, in ms, 3 runs. The last column of each network is what the downloads achieved meanwhile, in Mbit/s. A tunnel that leaves the link half empty has an easy time keeping the delay low.

| | LAN p50 | p99 | Mbit/s | Region p50 | p99 | Mbit/s | Ocean p50 | p99 | Mbit/s |
|---|--:|--:|--:|--:|--:|--:|--:|--:|--:|
| **ombrac** | 2.9 | 5.7 | 5,074 | 32 | 36 | 958 | 152 | 193 | 955 |
| Hysteria 2 | 1.8 | 4.5 | 2,213 | 61 | 93 | 934 | 180 | 546 | 516 |
| TUIC | 1.7 | 4.1 | 2,639 | 59 | 93 | 934 | 171 | 262 | 425 |
| shadowsocks | 5.5 | 17.9 | 7,828 | 95 | 97 | 940 | 151 | 152 | 394 |
| No tunnel | 0.4 | 4.9 | 10,898 | 96 | 99 | 940 | 151 | 151 | 395 |

| | Congested p50 | p99 | Mbit/s | Mobile p50 | p99 | Mbit/s |
|---|--:|--:|--:|--:|--:|--:|
| **ombrac** | 201 | 403 | 192 | 113 | 247 | 48 |
| Hysteria 2 | 505 | 652 | 137 | 131 | 256 | 46 |
| TUIC | 280 | 718 | 137 | 133 | 275 | 46 |
| shadowsocks | 224 | 898 | 172 | 148 | 531 | 47 |
| No tunnel | 218 | 978 | 176 | 148 | 172 | 47 |

The p99 values on *Congested* and *Mobile* rest on few samples and vary a lot between runs.

## UDP

1,000 packets of 1,000 bytes per second to an echo server, median of 3 runs. Loss counts both directions.

| | LAN loss | p99 ms | Region loss | p99 ms | Ocean loss | p99 ms | Congested loss | p99 ms | Mobile loss | p99 ms |
|---|--:|--:|--:|--:|--:|--:|--:|--:|--:|--:|
| **ombrac** | 0.00% | 0.8 | 0.00% | 31 | 0.16% | 151 | 1.90% | 201 | 3.97% | 108 |
| Hysteria 2 | 0.00% | 0.8 | 0.00% | 31 | 2.00% | 345 | 5.60% | 477 | 4.01% | 101 |
| TUIC | 0.00% | 0.9 | 0.00% | 31 | 1.68% | 324 | 5.35% | 442 | 3.94% | 98 |
| shadowsocks | 0.00% | 0.6 | 0.00% | 31 | 0.19% | 151 | 1.98% | 201 | 3.97% | 79 |
| No tunnel | 0.00% | 0.3 | 0.00% | 31 | 0.19% | 151 | 1.96% | 201 | 3.97% | 79 |

- On the LAN, nothing was lost.
- The extra loss of Hysteria 2 and TUIC did not happen on the link. The kernel on the side of the client dropped those packets because a UDP socket was full.
- On *Mobile*, the p99 of ombrac ranged from 79 to 243 ms in the three runs. That of the other tunnels stayed below 105.
- shadowsocks forwards UDP as UDP and has no QUIC connection that could hold packets back.

## Sharing a link with other traffic

One download through the tunnel next to one ordinary TCP download, on a link with 100 Mbit/s and 50 ms. Shown is the tunnel's share of the traffic in percent, as median and range of 3 runs. 50 is a fair split.

| | Cubic, 100 ms queue | BBR, 100 ms queue | Cubic, 20 ms queue |
|---|--:|--:|--:|
| **ombrac** | 40 (39–46) | 54 (51–57) | 88 (87–91) |
| Hysteria 2 | 51 (51–52) | 52 (50–54) | 97 (96–97) |
| TUIC | 41 (40–42) | 52 (51–53) | 96 (96–96) |
| shadowsocks | 36 (36–37) | 50 (47–52) | 92 (91–93) |
| No tunnel | 37 (36–37) | 51 (50–53) | 92 (91–92) |

- With a queue of 100 ms, ombrac takes a little less than half next to Cubic and a little more than half next to BBR.
- With a queue of 20 ms, it takes 88%. That is less than the other tunnels, but it still leaves little for ordinary traffic. BBR causes this and not the tunnel, as plain TCP with BBR does the same in the last row: Cubic slows down after each lost packet, and BBR does not.

## Limits of this report

- **One VM with 4 cores.** An Intel Xeon at 2.10 GHz with Linux 6.18. LAN results show which tunnel needs the least CPU, not what separate machines would reach.
- **Emulated links.** Loss is random and the rate is constant. Real networks lose packets in bursts and carry other traffic. Networks that slow down UDP on purpose would hurt every QUIC tunnel here, but not shadowsocks.
- **Default settings.** Each tunnel can probably be made faster for a given network. In particular, Hysteria 2 has its own Brutal mode, which was not tested.
- **One client.** How the tunnels cope with many clients at once was not measured.
- **We wrote both ombrac and this benchmark.** The scripts and raw data are public so that others can check them. ombrac was tuned on these emulated links while v0.9.0 was developed, and the other tunnels were not.

## Reproduce it

[`benches/README.md`](../benches/README.md) explains the tool. It downloads the other tunnels itself. To test the published binaries of ombrac instead of building them, unpack the archive from the releases page into `target/release`. The settings used here, repeated in rounds so that changes in the speed of the machine affect every tunnel alike:

```bash
SUBJECTS=direct,ombrac,hysteria2,tuic-bbr,shadowsocks
run() { sudo python3 benches/tunnel/run.py run --repeats 1 --first-repeat "$ROUND" "$@"; }

# 3 rounds
run --subjects $SUBJECTS --cases start-1,down-1,down-16,up-1 --secs 6 --warmup 4
run --subjects $SUBJECTS --cases down-100 --scenarios lan,ocean --secs 6 --warmup 4
run --subjects $SUBJECTS --cases latency-loaded,udp,latency --secs 8
run --subjects $SUBJECTS --cases share-cubic --scenarios home,home-shallow --secs 15 --warmup 10
run --subjects $SUBJECTS --cases share-bbr --scenarios home --secs 15 --warmup 10
# The gnu build of ombrac, from target/base
run --subjects ombrac-base --cases down-1,down-16 --scenarios lan,ocean --secs 6 --warmup 4
```

A full pass takes about two hours.

All results with their ranges are in [`benches/results/2026-12-27-v0.9.0.md`](../benches/results/2026-12-27-v0.9.0.md), next to the raw data. An earlier report compares the code of v0.9.0 with v0.8.0, and is in the [history of this file](https://github.com/ombrac/ombrac/blob/v0.9.0/docs/benchmarks.md).
