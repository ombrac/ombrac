# Benchmark Report

How fast ombrac is next to Hysteria 2, TUIC and shadowsocks, and next to its last release. Measured on 26 December 2026 with 684 runs, mostly over five networks: a LAN and four emulated links. None of them failed.

> **Read this first.** Everything ran on one 4-core cloud VM, with the client, the server, the load generator and the network emulator competing for the same cores. The numbers show how the tunnels compare on this machine. They do not predict the speed of a real connection, and nothing here was measured on the Internet.

## Summary

**Where ombrac does well**

- **One download over a long link.** At 150 ms and 0.1% loss it fills the 1 Gbit/s link with 953 Mbit/s. Hysteria 2 reaches 216, TUIC 172.
- **The start of a download.** In the first two seconds on that link it carries 341 Mbit/s on average, against 68 and 60.
- **LAN.** One download reaches 8.7 Gbit/s, 2.5 times as much as Hysteria 2 and TUIC, with less than a third of the CPU time per GB.
- **New connections to a domain need one round trip**, like TUIC. Hysteria 2 and shadowsocks need two.
- **Response time on a busy link.** On three of the four emulated links, a round trip through ombrac takes hardly longer while downloads run than on an idle connection. On *Mobile* it takes longer, but less than through the other tunnels.
- **UDP.** It loses no more packets than the link does. Hysteria 2 and TUIC lose more on long links, and have a longer tail.

**Where it does not**

- **shadowsocks is faster on a LAN**, 1.7 times for one download and 3.2 times for 16. It uses the TCP stack of the kernel, while QUIC runs in the process itself.
- **Response time on a busy LAN.** A round trip takes 2.5 ms while downloads run, against 1.2 ms for Hysteria 2, which carries less than half as much meanwhile.
- **Memory on long links.** What is on its way has to be kept, and ombrac has more on its way: up to 68 MiB on *Ocean* for one download, where Hysteria 2 needs 43. Everywhere else it needs less than the other QUIC tunnels.
- **Links with a short queue.** There ombrac still pushes ordinary TCP traffic aside, although less than the others.

![Download speed of each tunnel on three networks](./benchmark-downloads.svg)

*For one download, shadowsocks and "no tunnel" are held back on the first two networks by the default TCP send buffer of Linux. See [below](#tcp-needs-a-larger-send-buffer).*

## What was tested

| Name | Version | Notes |
|---|---|---|
| ombrac | Commit `d2b7066`, and `7f6e8af` for TUN | Default settings, SOCKS5 |
| ombrac v0.8.0 | `1f36702` | The last release. Differs from it only in the version number |
| Hysteria 2 | 2.13.0 | No bandwidth set, so it uses BBR and not Brutal |
| TUIC | sing-box 1.14.11 | With BBR. The default is Cubic, see below |
| shadowsocks | shadowsocks-rust 1.25.0 | `2022-blake3-aes-128-gcm` over TCP |
| No tunnel | Linux TCP or UDP | The baseline |

Both versions of ombrac were built with the same compiler for `x86_64-unknown-linux-gnu`. Plain TCP and shadowsocks use the congestion control of the kernel, which was BBR here.

TUIC with its default Cubic was only measured for the last report. It matched BBR on links without loss, but stayed at 11 Mbit/s or less on every link with loss.

| Network | Round trip | Loss each way | Rate |
|---|---|---|---|
| LAN | none added | none | unlimited |
| Region | 30 ms | none | 1 Gbit/s |
| Ocean | 150 ms | 0.1% | 1 Gbit/s |
| Congested | 200 ms | 1% | 200 Mbit/s |
| Mobile | 60 ms ± 10 ms each way | 2% | 50 Mbit/s |

Packets wait at most 100 ms for the link and are dropped after that.

## Throughput

Mbit/s, median of 3 runs of 6 seconds, after 4 seconds of warm-up. On the LAN, runs of the same tunnel differ by up to 15%, partly because the VM changes in speed. Smaller differences mean nothing there.

**One download**

| | LAN | Region | Ocean | Congested | Mobile |
|---|--:|--:|--:|--:|--:|
| **ombrac** | 8,731 | 956 | 953 | 190 | 47 |
| ombrac v0.8.0 | 4,023 | 958 | 233 | 115 | 44 |
| Hysteria 2 | 3,417 | 962 | 216 | 100 | 48 |
| TUIC | 3,570 | 963 | 172 | 91 | 49 |
| shadowsocks | 14,637 | 742 | 109 | 60 | 48 |
| No tunnel | 38,670 | 736 | 109 | 58 | 48 |

**16 downloads at once**

| | LAN | Region | Ocean | Congested | Mobile |
|---|--:|--:|--:|--:|--:|
| **ombrac** | 8,051 | 957 | 952 | 190 | 48 |
| ombrac v0.8.0 | 5,186 | 959 | 958 | 188 | 47 |
| Hysteria 2 | 3,290 | 964 | 677 | 150 | 48 |
| TUIC | 3,126 | 964 | 550 | 162 | 48 |
| shadowsocks | 25,431 | 965 | 953 | 196 | 48 |
| No tunnel | 93,866 | 965 | 964 | 192 | 48 |

**100 downloads at once**

| | LAN | Ocean |
|---|--:|--:|
| **ombrac** | 7,182 | 947 |
| ombrac v0.8.0 | 4,171 | 956 |
| Hysteria 2 | 2,809 | 795 |
| TUIC | 2,658 | 602 |
| shadowsocks | 24,285 | 303 |
| No tunnel | 95,540 | 898 |

**One upload**

| | LAN | Region | Ocean | Congested | Mobile |
|---|--:|--:|--:|--:|--:|
| **ombrac** | 8,786 | 952 | 951 | 189 | 48 |
| ombrac v0.8.0 | 4,051 | 962 | 230 | 109 | 47 |
| Hysteria 2 | 3,236 | 962 | 211 | 102 | 48 |
| TUIC | 3,422 | 956 | 164 | 91 | 48 |
| shadowsocks | 12,764 | 740 | 106 | 57 | 48 |
| No tunnel | 28,962 | 735 | 108 | 62 | 48 |

- On *Region* and *Ocean*, everything from about 930 Mbit/s is a full link. The differences above that are only protocol overhead, or data that was still in a queue when the measurement began.
- ombrac fills every emulated link with a single stream. That is what most of the changes since v0.8.0 were made for.

**The first two seconds of one download**

| | LAN | Region | Ocean | Congested | Mobile |
|---|--:|--:|--:|--:|--:|
| **ombrac** | 8,550 | 897 | 341 | 47 | 41 |
| ombrac v0.8.0 | 3,944 | 874 | 111 | 40 | 40 |
| Hysteria 2 | 3,408 | 843 | 68 | 13 | 30 |
| TUIC | 3,785 | 851 | 60 | 14 | 35 |
| shadowsocks | 14,214 | 641 | 33 | 3 | 30 |
| No tunnel | 42,571 | 636 | 32 | 3 | 26 |

This is what counts for a web page or a short file, as few of them take longer. The time includes opening the connection through the tunnel.

### TCP needs a larger send buffer

For one download, plain TCP and shadowsocks are slower than ombrac on links with delay. That is not a limit of TCP. By default, Linux holds at most 4 MiB of unsent and unacknowledged data per TCP connection, which is too little for a long link. For the last report we raised `net.ipv4.tcp_wmem` to 64 MiB, and one download through shadowsocks went from 749 to 935 Mbit/s on *Region* and from 98 to 432 on *Ocean*.

ombrac needs no such setting for the speeds in this report, except for the UDP receive buffer described in the [configuration reference](./configuration.md#udp-receive-buffer). This machine already allowed the full 4 MiB for it.

## CPU

Seconds of CPU time per GB transferred. Less is better.

**Server**

| | LAN | Region | Ocean | Congested | Mobile |
|---|--:|--:|--:|--:|--:|
| **One download** |  |  |  |  |  |
| ombrac | 0.9 | 2.2 | 2.5 | 6.1 | 5.6 |
| ombrac v0.8.0 | 2.7 | 3.7 | 8.9 | 8.2 | 8.4 |
| Hysteria 2 | 3.0 | 6.5 | 6.9 | 16.7 | 21.3 |
| TUIC | 2.8 | 4.3 | 8.2 | 16.8 | 21.6 |
| shadowsocks | 0.5 | 0.6 | 0.5 | 0.5 | 0.5 |
| **16 downloads** |  |  |  |  |  |
| ombrac | 1.0 | 2.3 | 2.6 | 6.1 | 5.8 |
| ombrac v0.8.0 | 1.8 | 5.3 | 6.4 | 16.5 | 11.0 |
| Hysteria 2 | 2.8 | 5.7 | 5.1 | 19.9 | 20.5 |
| TUIC | 2.8 | 5.7 | 5.7 | 19.2 | 22.0 |
| shadowsocks | 0.5 | 0.5 | 0.5 | 0.7 | 0.9 |

**Client**

| | LAN | Region | Ocean | Congested | Mobile |
|---|--:|--:|--:|--:|--:|
| **One download** |  |  |  |  |  |
| ombrac | 0.9 | 2.5 | 2.6 | 5.9 | 6.3 |
| ombrac v0.8.0 | 1.6 | 2.7 | 4.0 | 7.6 | 8.9 |
| Hysteria 2 | 3.1 | 5.3 | 6.5 | 18.4 | 14.6 |
| TUIC | 2.9 | 5.3 | 7.0 | 19.1 | 14.4 |
| shadowsocks | 0.5 | 1.7 | 1.4 | 1.2 | 1.1 |
| **16 downloads** |  |  |  |  |  |
| ombrac | 1.0 | 3.0 | 2.9 | 6.6 | 7.7 |
| ombrac v0.8.0 | 1.9 | 6.1 | 3.9 | 10.9 | 14.1 |
| Hysteria 2 | 4.0 | 7.9 | 8.0 | 20.8 | 18.8 |
| TUIC | 4.2 | 8.1 | 8.1 | 20.9 | 19.3 |
| shadowsocks | 0.5 | 3.0 | 1.6 | 1.4 | 2.3 |

Each connection stays on one thread of the server. That saves most of the time that threads spend on waking each other, but a single client can't use more than one core for the tunnel, or a little more with the work of the kernel.

## Memory

Peak resident memory in MiB. "Idle" is with one connected client, before any load.

**Server**

| | Idle | LAN | Region | Ocean | Congested | Mobile |
|---|--:|--:|--:|--:|--:|--:|
| **One download** |  |  |  |  |  |  |
| ombrac | 13 | 16 | 22 | 57 | 28 | 15 |
| ombrac v0.8.0 | 13 | 33 | 34 | 34 | 32 | 28 |
| Hysteria 2 | 20 | 25 | 43 | 43 | 39 | 25 |
| TUIC | 50 | 57 | 72 | 68 | 66 | 56 |
| shadowsocks | 9 | 9 | 9 | 9 | 9 | 9 |
| **16 downloads** |  |  |  |  |  |  |
| ombrac | 13 | 18 | 23 | 58 | 28 | 17 |
| ombrac v0.8.0 | 13 | 54 | 44 | 56 | 61 | 38 |
| Hysteria 2 | 20 | 29 | 46 | 75 | 45 | 27 |
| TUIC | 51 | 62 | 79 | 96 | 82 | 59 |
| shadowsocks | 8 | 11 | 11 | 11 | 12 | 12 |

**Client**

| | Idle | LAN | Region | Ocean | Congested | Mobile |
|---|--:|--:|--:|--:|--:|--:|
| **One download** |  |  |  |  |  |  |
| ombrac | 13 | 18 | 13 | 68 | 30 | 15 |
| ombrac v0.8.0 | 13 | 19 | 14 | 30 | 35 | 16 |
| Hysteria 2 | 19 | 26 | 25 | 41 | 38 | 26 |
| TUIC | 51 | 59 | 56 | 66 | 66 | 58 |
| shadowsocks | 9 | 9 | 9 | 9 | 10 | 9 |
| **16 downloads** |  |  |  |  |  |  |
| ombrac | 13 | 17 | 13 | 61 | 27 | 14 |
| ombrac v0.8.0 | 13 | 30 | 14 | 34 | 42 | 16 |
| Hysteria 2 | 19 | 30 | 25 | 47 | 39 | 25 |
| TUIC | 50 | 62 | 57 | 73 | 78 | 59 |
| shadowsocks | 10 | 12 | 12 | 12 | 12 | 12 |

The sender keeps data until it is acknowledged, and the receiver keeps what arrives after a lost packet. At 1 Gbit/s and 150 ms that is about 20 MB on each side in any case, and more while the speed is still rising. The [flow-control windows](./configuration.md#flow-control-windows) limit it.

## Latency

**Time to the first byte on a new connection**, median in ms, 1 run.

| | LAN | Region | Ocean | Congested | Mobile |
|---|--:|--:|--:|--:|--:|
| **ombrac** | 0.36 | 31 | 151 | 201 | 74 |
| ombrac v0.8.0 | 0.69 | 62 | 302 | 402 | 139 |
| Hysteria 2 | 0.99 | 62 | 302 | 402 | 138 |
| TUIC | 0.78 | 31 | 152 | 201 | 71 |
| shadowsocks | 0.59 | 61 | 302 | 402 | 140 |
| No tunnel | 0.09 | 61 | 301 | 401 | 140 |

ombrac and TUIC tell the application that it is connected before the server has reached the target. ombrac does so only when the target is a domain, as it was here, and an application learns about a failure when the connection is reset. This can be [switched off](./configuration.md#fast-open).

On an open connection without other traffic, every tunnel adds half a millisecond or less to the round trip. On *Mobile*, the jitter of the link hides the difference.

**Round trip on an open connection while 4 downloads run**, in ms, 3 runs. The last column of each network is what the downloads achieved meanwhile, in Mbit/s. A tunnel that leaves the link half empty has an easy time keeping the delay low.

| | LAN p50 | p99 | Mbit/s | Region p50 | p99 | Mbit/s | Ocean p50 | p99 | Mbit/s |
|---|--:|--:|--:|--:|--:|--:|--:|--:|--:|
| **ombrac** | 2.5 | 5.0 | 7,485 | 31 | 36 | 957 | 152 | 184 | 951 |
| ombrac v0.8.0 | 3.8 | 13.8 | 5,378 | 47 | 62 | 949 | 164 | 187 | 833 |
| Hysteria 2 | 1.2 | 3.1 | 2,748 | 59 | 92 | 935 | 195 | 275 | 526 |
| TUIC | 1.3 | 3.3 | 3,105 | 57 | 92 | 935 | 170 | 284 | 429 |
| shadowsocks | 3.6 | 13.1 | 9,133 | 96 | 99 | 940 | 151 | 151 | 402 |
| No tunnel | 0.3 | 4.0 | 52,336 | 96 | 102 | 940 | 150 | 151 | 408 |

| | Congested p50 | p99 | Mbit/s | Mobile p50 | p99 | Mbit/s |
|---|--:|--:|--:|--:|--:|--:|
| **ombrac** | 201 | 250 | 190 | 106 | 249 | 47 |
| ombrac v0.8.0 | 270 | 368 | 187 | 127 | 291 | 46 |
| Hysteria 2 | 562 | 671 | 146 | 124 | 299 | 46 |
| TUIC | 301 | 622 | 141 | 126 | 267 | 46 |
| shadowsocks | 219 | 879 | 174 | 139 | 375 | 47 |
| No tunnel | 218 | 934 | 174 | 145 | 595 | 47 |

The p99 values on *Congested* and *Mobile* rest on few samples and vary a lot between runs.

## UDP

1,000 packets of 1,000 bytes per second to an echo server, median of 3 runs. Loss counts both directions.

| | Region loss | p99 ms | Ocean loss | p99 ms | Congested loss | p99 ms | Mobile loss | p99 ms |
|---|--:|--:|--:|--:|--:|--:|--:|--:|
| **ombrac** | 0.00% | 31 | 0.16% | 151 | 1.99% | 201 | 3.93% | 79 |
| ombrac v0.8.0 | 0.00% | 31 | 0.18% | 151 | 1.99% | 201 | 4.10% | 79 |
| Hysteria 2 | 0.00% | 31 | 1.95% | 342 | 5.49% | 475 | 3.97% | 103 |
| TUIC | 0.00% | 31 | 1.66% | 324 | 5.43% | 441 | 3.97% | 96 |
| shadowsocks | 0.00% | 31 | 0.19% | 151 | 1.98% | 201 | 3.97% | 79 |
| No tunnel | 0.00% | 30 | 0.19% | 151 | 1.96% | 201 | 3.97% | 78 |

- No tunnel lost a packet on the LAN.
- The extra loss of Hysteria 2 and TUIC did not happen on the link. The kernel dropped those packets because a UDP socket on one of the hosts was full.
- shadowsocks forwards UDP as UDP and has no QUIC connection that could hold packets back.

## Sharing a link with other traffic

One download through the tunnel next to one ordinary TCP download, on a link with 100 Mbit/s and 50 ms. Shown is the tunnel's share of the traffic in percent, as median and range of 3 runs. 50 is a fair split.

| | Cubic, 100 ms queue | BBR, 100 ms queue | Cubic, 20 ms queue |
|---|--:|--:|--:|
| **ombrac** | 40 (37–46) | 56 (55–57) | 87 (86–88) |
| ombrac v0.8.0 | 40 (40–41) | 70 (20–70) | 99 (98–99) |
| Hysteria 2 | 52 (52–52) | 52 (50–54) | 96 (96–96) |
| TUIC | 40 (39–42) | 51 (50–51) | 96 (96–97) |
| shadowsocks | 36 (35–36) | 49 (49–51) | 91 (91–92) |
| No tunnel (BBR) | 37 (35–50) | 50 (48–53) | 92 (92–92) |

- With a queue of 100 ms, ombrac takes a little less than half next to Cubic and a little more than half next to BBR.
- With a queue of 20 ms, it takes 87%. That is less than the other tunnels, but it still leaves little for ordinary traffic. BBR causes this and not the tunnel, as plain TCP with BBR does the same in the last row: Cubic slows down after each lost packet, and BBR does not.
- Which flow gets ahead can change from run to run. One of the three runs of v0.8.0 next to BBR ended at 20% and the others at 70%. In trials before these runs, both versions of ombrac once took 87% next to Cubic with the long queue.

## TUN

The TUN endpoint runs a TCP/IP stack inside the client, which costs speed where CPU is the limit. The stack has a thread of its own next to the one of the connection. Median of 2 runs, in Mbit/s.

| | LAN, one download | 16 downloads | One upload | Ocean, one download | 16 downloads | One upload |
|---|--:|--:|--:|--:|--:|--:|
| **ombrac, TUN** | 3,915 | 4,294 | 4,473 | 947 | 949 | 957 |
| ombrac v0.8.0, TUN | 2,728 | 2,816 | 2,417 | 233 | 959 | 227 |
| ombrac, SOCKS5 | 8,731 | 8,051 | 8,786 | 953 | 952 | 951 |

With 16 downloads on the LAN, the client in TUN mode peaks at 44 MiB of memory.

## Limits of this report

- **One VM with 4 cores.** An Intel Xeon at 2.10 GHz with Linux 6.18. LAN results show which tunnel needs the least CPU, not what separate machines would reach.
- **Emulated links.** Loss is random and the rate is constant. Real networks lose packets in bursts and carry other traffic. Networks that slow down UDP on purpose would hurt every QUIC tunnel here, but not shadowsocks.
- **Default settings.** Each tunnel can probably be made faster for a given network. In particular, Hysteria 2 has its own Brutal mode, which was not tested.
- **One client.** How the tunnels cope with many clients at once was not measured.
- **We wrote both ombrac and this benchmark.** The scripts and raw data are public so that others can check them. Three weaknesses that earlier runs showed were fixed before the final ones: many downloads at once on a LAN, the start of a download on *Mobile*, and TUN on a LAN.

## Reproduce it

[`benches/README.md`](../benches/README.md) explains the tool. The settings used here, repeated in rounds so that changes in the speed of the machine affect every tunnel alike:

```bash
SUBJECTS=direct,ombrac,ombrac-base,hysteria2,tuic-bbr,shadowsocks
run() { sudo python3 benches/tunnel/run.py run --repeats 1 --first-repeat "$ROUND" "$@"; }

# 3 rounds
run --subjects $SUBJECTS --cases start-1,down-1,down-16,up-1 --secs 6 --warmup 4
run --subjects $SUBJECTS --cases down-100 --scenarios lan,ocean --secs 6 --warmup 4
run --subjects $SUBJECTS --cases latency-loaded,udp --secs 8
run --subjects $SUBJECTS --cases share-cubic --scenarios home,home-shallow --secs 15 --warmup 10
run --subjects $SUBJECTS --cases share-bbr --scenarios home --secs 15 --warmup 10
# 2 rounds
run --subjects ombrac-tun,ombrac-tun-base --cases down-1,down-16,up-1 --scenarios lan,ocean --secs 6 --warmup 4
# 1 round
run --subjects $SUBJECTS --cases latency --secs 8
```

`ombrac-base` runs the binaries of v0.8.0 from `target/base`. A full pass takes a little over two hours.

All results with their ranges are in [`benches/results/2026-12-26-ombrac-quic.md`](../benches/results/2026-12-26-ombrac-quic.md), next to the raw data. The report about v0.8.0 and its data are in the [history of this file](https://github.com/ombrac/ombrac/blob/v0.8.0/docs/benchmarks.md).
