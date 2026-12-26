#!/usr/bin/env python3
"""Compare ombrac with other tunnels over emulated networks.

Linux only, needs root for network namespaces. See benches/README.md.
"""

import argparse
import contextlib
import hashlib
import io
import json
import os
import platform
import shutil
import signal
import statistics
import subprocess
import sys
import tarfile
import time
import urllib.request
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
BIN = ROOT / "target/release"
BASE = ROOT / "target/base"
WORK = ROOT / "target/tunnel-bench"
TOOLS = WORK / "tools"

CLIENT_NS, SERVER_NS = "ombrac-bench-c", "ombrac-bench-s"
CLIENT_DEV, SERVER_DEV = "ombench0", "ombench1"
CLIENT_IP, SERVER_IP = "10.99.0.1", "10.99.0.2"
TARGET = f"{SERVER_IP}:9000"
TUNNEL = f"{SERVER_IP}:7000"
SOCKS = "127.0.0.1:1080"
# The TUN endpoint refuses private destinations, so its target has a public
# address. It only exists inside the namespaces.
PUBLIC_IP = "11.0.0.1"
TUN_CIDR = "10.98.0.1/24"
# A plain TCP download between these two competes with the tunnel in the share
# cases. Its own addresses give it its own route, and so its own congestion control.
RIVAL_CLIENT_IP, RIVAL_SERVER_IP = "10.99.1.1", "10.99.1.2"
MIB = 1 << 20

# rtt, jitter and queue in ms, rate in Mbit/s, loss in percent per direction.
# Without a rate the link is a plain veth pair, as fast as the machine allows.
SCENARIOS = {
    "lan": None,
    "region": dict(rtt=30, jitter=0, loss=0, rate=1000, queue=100),
    "ocean": dict(rtt=150, jitter=0, loss=0.1, rate=1000, queue=100),
    "congested": dict(rtt=200, jitter=0, loss=1, rate=200, queue=100),
    "mobile": dict(rtt=60, jitter=10, loss=2, rate=50, queue=100),
    "home": dict(rtt=50, jitter=0, loss=0, rate=100, queue=100),
    "home-shallow": dict(rtt=50, jitter=0, loss=0, rate=100, queue=20),
}
# The home links are for the share cases. Run only when named.
DEFAULT_SCENARIOS = [s for s in SCENARIOS if not s.startswith("home")]

# Releases are pinned, so everyone who runs this compares the same versions.
DOWNLOADS = {
    "hysteria": (
        "https://github.com/apernet/hysteria/releases/download/app/v2.13.0/hysteria-linux-amd64",
        "907ba8c9693edb104b20582681fb7dc15639d5b64a9cbb616a7b539190a86691",
        ["hysteria"],
    ),
    "sing-box": (
        "https://github.com/SagerNet/sing-box/releases/download/v1.14.11/sing-box-1.14.11-linux-amd64.tar.gz",
        "4ee312005becc6cdb9315508f42238d2908eac62cde895d2000aa278ec7feeec",
        ["sing-box"],
    ),
    "shadowsocks-rust": (
        "https://github.com/shadowsocks/shadowsocks-rust/releases/download/v1.25.0/shadowsocks-v1.25.0.x86_64-unknown-linux-gnu.tar.xz",
        "874f817fcf3e6d7681ec715a1c13c686c6eaae936524d102639b38364f3966ae",
        ["sslocal", "ssserver"],
    ),
}


# --- Subjects ----------------------------------------------------------------
# Each returns the server command, the client command and the route arguments
# for tunnel-bench. A command is None when nothing has to run on that side.


def direct():
    return None, None, []


def bare_quic(window, send_window):
    args = ["--stream-receive-window", window, "--send-window", send_window]
    route = ["--quic", f"{SERVER_IP}:9443", "--ca", WORK / "ca.pem", *args]
    return None, None, route


def ombrac_tun(binaries=BIN):
    server, client, _ = ombrac(binaries)
    client = [*client[:client.index("--socks")], *client[client.index("--socks") + 2:]]
    return server, [*client, "--tun-ipv4", TUN_CIDR], []


def ombrac(binaries=BIN):
    common = ["--secret", "bench", "--log-level", "WARN"]
    server = [binaries / "ombrac-server", *common, "--listen", TUNNEL]
    server += ["--tls-cert", WORK / "cert.pem", "--tls-key", WORK / "key.pem"]
    client = [binaries / "ombrac-client", *common, "--server", TUNNEL, "--socks", SOCKS]
    client += ["--server-name", "localhost", "--ca-cert", WORK / "ca.pem"]
    return server, client, ["--socks", SOCKS]


def hysteria():
    server = write_json("hysteria-server.json", {
        "listen": TUNNEL,
        "tls": {"cert": str(WORK / "cert.pem"), "key": str(WORK / "key.pem")},
        "auth": {"type": "password", "password": "bench"},
    })
    # Without a bandwidth setting both sides use BBR instead of Brutal.
    client = write_json("hysteria-client.json", {
        "server": TUNNEL,
        "auth": "bench",
        "tls": {"sni": "localhost", "ca": str(WORK / "ca.pem")},
        "socks5": {"listen": SOCKS},
    })
    command = [TOOLS / "hysteria", "--disable-update-check", "--log-level", "warn"]
    return (
        [*command, "server", "--config", server],
        [*command, "client", "--config", client],
        ["--socks", SOCKS],
    )


def tuic(congestion):
    host, port = TUNNEL.split(":")
    uuid = "00000000-0000-0000-0000-000000000001"
    log = {"level": "warn"}
    server = write_json("tuic-server.json", {
        "log": log,
        "inbounds": [{
            "type": "tuic",
            "listen": host,
            "listen_port": int(port),
            "users": [{"uuid": uuid, "password": "bench"}],
            "congestion_control": congestion,
            "tls": {
                "enabled": True,
                "alpn": ["h3"],
                "certificate_path": str(WORK / "cert.pem"),
                "key_path": str(WORK / "key.pem"),
            },
        }],
        "outbounds": [{"type": "direct"}],
    })
    socks_host, socks_port = SOCKS.split(":")
    client = write_json("tuic-client.json", {
        "log": log,
        "inbounds": [{
            "type": "socks",
            "listen": socks_host,
            "listen_port": int(socks_port),
        }],
        "outbounds": [{
            "type": "tuic",
            "server": host,
            "server_port": int(port),
            "uuid": uuid,
            "password": "bench",
            "congestion_control": congestion,
            "tls": {
                "enabled": True,
                "alpn": ["h3"],
                "server_name": "localhost",
                "certificate_path": str(WORK / "ca.pem"),
            },
        }],
    })
    command = [TOOLS / "sing-box", "run", "--config"]
    return [*command, server], [*command, client], ["--socks", SOCKS]


def shadowsocks():
    method = ["--encrypt-method", "2022-blake3-aes-128-gcm"]
    key = ["--password", "AAECAwQFBgcICQoLDA0ODw=="]
    server = [TOOLS / "ssserver", "-U", "--server-addr", TUNNEL, *method, *key]
    client = [TOOLS / "sslocal", "-U", "--local-addr", SOCKS]
    client += ["--server-addr", TUNNEL, *method, *key]
    return server, client, ["--socks", SOCKS]


SUBJECTS = {
    "direct": direct,
    "quinn": lambda: bare_quic(8 * MIB, 20 * MIB),
    "ombrac": ombrac,
    "ombrac-base": lambda: ombrac(BASE),
    "ombrac-tun": ombrac_tun,
    "ombrac-tun-base": lambda: ombrac_tun(BASE),
    "hysteria2": hysteria,
    "tuic": lambda: tuic("cubic"),
    "tuic-bbr": lambda: tuic("bbr"),
    "shadowsocks": shadowsocks,
}


# --- Cases -------------------------------------------------------------------


def throughput(direction, streams):
    return lambda opts: [
        "throughput", "--direction", direction, "--streams", streams,
        "--secs", opts.secs, "--warmup", opts.warmup,
    ]


CASES = {
    # What one download gets done in its first two seconds, such as a web page.
    "start-1": lambda opts: [
        "throughput", "--direction", "download", "--streams", 1, "--secs", 2, "--warmup", 0,
    ],
    "down-1": throughput("download", 1),
    "down-16": throughput("download", 16),
    "down-100": throughput("download", 100),
    "up-1": throughput("upload", 1),
    "up-16": throughput("upload", 16),
    "up-100": throughput("upload", 100),
    "latency": lambda opts: ["latency", "--secs", opts.secs, "--parallel", 4],
    "latency-loaded": lambda opts: [
        "latency", "--secs", opts.secs, "--parallel", 4, "--background", 4,
    ],
    # 8 Mbit/s of 1000-byte packets, below the rate of every scenario.
    "udp": lambda opts: ["udp", "--secs", opts.secs, "--pps", 1000, "--size", 1000],
    # One download next to a plain TCP download with the named congestion control.
    "share-cubic": throughput("download", 1),
    "share-bbr": throughput("download", 1),
}
DEFAULT_CASES = [c for c in CASES if not c.startswith("share")]


# --- Environment -------------------------------------------------------------


def sh(*args):
    result = subprocess.run([str(a) for a in args], capture_output=True, text=True)
    if result.returncode != 0:
        raise RuntimeError(f"{' '.join(map(str, args))}: {result.stderr.strip()}")
    return result.stdout


def in_ns(ns, cpus, command):
    pin = ["taskset", "--cpu-list", cpus] if cpus else []
    return ["ip", "netns", "exec", ns, *pin, *(str(c) for c in command)]


def write_json(name, value):
    path = WORK / name
    path.write_text(json.dumps(value, indent=2))
    return path


def make_certificates():
    if (WORK / "cert.pem").exists():
        return
    curve = ["-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:prime256v1", "-nodes"]
    sh("openssl", "req", "-x509", *curve, "-days", 3650, "-subj", "/CN=bench ca",
       "-keyout", WORK / "ca-key.pem", "-out", WORK / "ca.pem")
    sh("openssl", "req", "-x509", *curve, "-days", 365, "-subj", "/CN=localhost",
       "-CA", WORK / "ca.pem", "-CAkey", WORK / "ca-key.pem",
       "-addext", f"subjectAltName=DNS:localhost,IP:{SERVER_IP}",
       "-addext", "basicConstraints=critical,CA:FALSE",
       "-keyout", WORK / "key.pem", "-out", WORK / "cert.pem")


def fetch_tools():
    TOOLS.mkdir(parents=True, exist_ok=True)
    for name, (url, digest, files) in DOWNLOADS.items():
        if all((TOOLS / f).exists() for f in files):
            continue
        print(f"downloading {name}", file=sys.stderr)
        with urllib.request.urlopen(url, timeout=120) as response:
            data = response.read()
        if hashlib.sha256(data).hexdigest() != digest:
            raise RuntimeError(f"checksum mismatch for {url}")
        if ".tar." in url:
            with tarfile.open(fileobj=io.BytesIO(data)) as archive:
                found = {Path(m.name).name: m for m in archive if m.isfile()}
                contents = {f: archive.extractfile(found[f]).read() for f in files}
        else:
            contents = {files[0]: data}
        for file, content in contents.items():
            (TOOLS / file).write_bytes(content)
            (TOOLS / file).chmod(0o755)


class Processes:
    """Background processes that are stopped together."""

    def __init__(self, log_dir):
        self.log_dir = log_dir
        self.running = {}

    def start(self, name, command, **kwargs):
        log = open(self.log_dir / f"{name}.log", "w")
        kwargs.setdefault("stdout", log)
        process = subprocess.Popen(command, stderr=log, text=True, **kwargs)
        self.running[name] = process
        return process

    def stop(self):
        for process in self.running.values():
            process.terminate()
        for process in self.running.values():
            try:
                process.wait(5)
            except subprocess.TimeoutExpired:
                process.kill()
                process.wait()


def remove_namespaces():
    for ns in (CLIENT_NS, SERVER_NS):
        subprocess.run(["ip", "netns", "del", ns], capture_output=True)


@contextlib.contextmanager
def network(scenario, seed, processes, cpus):
    """Joins the two namespaces. Yields a function that ends the emulation."""
    remove_namespaces()
    link, emulator = SCENARIOS[scenario], None
    try:
        for ns in (CLIENT_NS, SERVER_NS):
            sh("ip", "netns", "add", ns)
        if link is None:
            sh("ip", "link", "add", CLIENT_DEV, "type", "veth", "peer", "name", SERVER_DEV)
        else:
            pin = ["taskset", "--cpu-list", cpus] if cpus else []
            command = [
                *pin, BIN / "tunnel-bench", "netem", "--a", CLIENT_DEV, "--b", SERVER_DEV,
                "--rate", link["rate"], "--delay", link["rtt"] / 2, "--jitter", link["jitter"],
                "--loss", link["loss"], "--queue", link["queue"], "--seed", seed,
            ]
            emulator = processes.start(
                "netem", [str(c) for c in command],
                stdin=subprocess.PIPE, stdout=subprocess.PIPE,
            )
            if emulator.stdout.readline().strip() != "ready":
                raise RuntimeError("the network emulator did not start")
        sides = ((CLIENT_NS, CLIENT_DEV, CLIENT_IP), (SERVER_NS, SERVER_DEV, SERVER_IP))
        for ns, dev, ip in sides:
            sh("ip", "link", "set", dev, "netns", ns)
            sh("ip", "-n", ns, "addr", "add", f"{ip}/24", "dev", dev)
            # Without room here the kernel drops packets the emulator never sees.
            sh("ip", "-n", ns, "link", "set", dev, "txqueuelen", 10000, "up")
            sh("ip", "-n", ns, "link", "set", "lo", "up")
        # The latency case opens thousands of connections per second in the lan
        # scenario. Without this, direct TCP runs out of local ports.
        sh("ip", "netns", "exec", CLIENT_NS, "sh", "-c",
           "echo 1 > /proc/sys/net/ipv4/tcp_tw_reuse;"
           "echo 1024 65535 > /proc/sys/net/ipv4/ip_local_port_range")

        def finish():
            if emulator is None:
                return None
            emulator.stdin.close()
            return json.loads(emulator.stdout.readline())

        yield finish
    finally:
        processes.stop()
        remove_namespaces()


def route_through_tun():
    """Sends traffic for the public address into the TUN device of the client."""
    sh("ip", "-n", SERVER_NS, "addr", "add", f"{PUBLIC_IP}/32", "dev", "lo")
    deadline = time.monotonic() + 5
    while True:
        try:
            sh("ip", "-n", CLIENT_NS, "route", "add", PUBLIC_IP, "dev", tun_device())
            return
        except (RuntimeError, StopIteration):
            if time.monotonic() > deadline:
                raise RuntimeError("the TUN device did not appear") from None
            time.sleep(0.05)


def add_rival(congestion):
    """Prepares the plain TCP download of the share cases and returns its target."""
    sh("ip", "-n", CLIENT_NS, "addr", "add", f"{RIVAL_CLIENT_IP}/32", "dev", CLIENT_DEV)
    sh("ip", "-n", SERVER_NS, "addr", "add", f"{RIVAL_SERVER_IP}/32", "dev", SERVER_DEV)
    sh("ip", "-n", CLIENT_NS, "route", "add", RIVAL_SERVER_IP, "dev", CLIENT_DEV,
       "src", RIVAL_CLIENT_IP)
    sh("ip", "-n", SERVER_NS, "route", "add", RIVAL_CLIENT_IP, "dev", SERVER_DEV,
       "src", RIVAL_SERVER_IP, "congctl", congestion)
    return f"{RIVAL_SERVER_IP}:9000"


def tun_device():
    links = json.loads(sh("ip", "-n", CLIENT_NS, "-j", "addr"))
    ip = TUN_CIDR.split("/")[0]
    return next(l["ifname"] for l in links for a in l["addr_info"] if a.get("local") == ip)


def kernel_drops():
    """Packets lost inside the hosts. They are not part of the scenario."""
    drops = {}
    for side, ns, dev in (("client", CLIENT_NS, CLIENT_DEV), ("server", SERVER_NS, SERVER_DEV)):
        tx = sh("ip", "netns", "exec", ns, "cat", f"/sys/class/net/{dev}/statistics/tx_dropped")
        snmp = sh("ip", "netns", "exec", ns, "cat", "/proc/net/snmp").splitlines()
        keys, values = (line.split()[1:] for line in snmp if line.startswith("Udp:"))
        drops[side] = {
            "tx_queue": int(tx),
            "udp_receive_buffer": int(dict(zip(keys, values))["RcvbufErrors"]),
        }
    return drops


def usage(process):
    """CPU seconds and peak memory in MiB of a running process so far."""
    stat = Path(f"/proc/{process.pid}/stat").read_text().rsplit(")", 1)[1].split()
    cpu = (int(stat[11]) + int(stat[12])) / os.sysconf("SC_CLK_TCK")
    status = Path(f"/proc/{process.pid}/status").read_text()
    peak = next(line for line in status.splitlines() if line.startswith("VmHWM"))
    return cpu, int(peak.split()[1]) / 1024


def run_once(scenario, subject, case, repeat, opts):
    log_dir = WORK / "logs" / f"{scenario}-{subject}-{case}-{repeat}"
    log_dir.mkdir(parents=True, exist_ok=True)
    processes = Processes(log_dir)
    server, client, route = SUBJECTS[subject]()
    tool = BIN / "tunnel-bench"
    record = dict(scenario=scenario, subject=subject, case=case, repeat=repeat)

    with network(scenario, repeat, processes, opts.cpus_tools) as finish:
        target = [tool, "target", "--listen", "0.0.0.0:9000"]
        if subject == "quinn":
            target += ["--cert", WORK / "cert.pem", "--key", WORK / "key.pem"]
            target += [a for a in route if a != "--ca" and a != WORK / "ca.pem"]
        processes.start("target", in_ns(SERVER_NS, opts.cpus_tools, target))
        tunnel = {}
        if server:
            command = in_ns(SERVER_NS, opts.cpus_server, server)
            tunnel["server"] = processes.start("server", command)
        if client:
            time.sleep(0.5)
            command = in_ns(CLIENT_NS, opts.cpus_client, client)
            tunnel["client"] = processes.start("client", command)
        address = TARGET
        if subject.startswith("ombrac-tun"):
            route_through_tun()
            address = f"{PUBLIC_IP}:9000"

        route = ["--target", address, *route]
        sh(*in_ns(CLIENT_NS, opts.cpus_tools, [tool, "wait", *route]))
        before = {side: usage(p) for side, p in tunnel.items()}
        name, *args = CASES[case](opts)
        rival = None
        if case.startswith("share-"):
            rival_route = ["--target", add_rival(case.removeprefix("share-"))]
            sh(*in_ns(CLIENT_NS, opts.cpus_tools, [tool, "wait", *rival_route]))
            command = in_ns(CLIENT_NS, opts.cpus_tools, [tool, name, *rival_route, *args])
            rival = processes.start("rival", command, stdout=subprocess.PIPE)
        output = sh(*in_ns(CLIENT_NS, opts.cpus_tools, [tool, name, *route, *args]))
        record.update(json.loads(output))
        if rival:
            record["rival_mbps"] = json.loads(rival.communicate()[0])["mbps"]
        for side, process in tunnel.items():
            cpu, peak = usage(process)
            record[f"{side}_cpu_s"] = round(cpu - before[side][0], 2)
            record[f"{side}_idle_mib"] = round(before[side][1], 1)
            record[f"{side}_peak_mib"] = round(peak, 1)
        record["kernel_drops"] = kernel_drops()
        record["link"] = finish()
    return record


# --- Commands ----------------------------------------------------------------


def describe_machine():
    cpu = next(
        (l.split(":", 1)[1].strip() for l in open("/proc/cpuinfo") if l.startswith("model name")),
        platform.machine(),
    )
    commit = sh("git", "-C", ROOT, "rev-parse", "--short", "HEAD").strip()
    dirty = bool(sh("git", "-C", ROOT, "status", "--porcelain").strip())
    return dict(cpu=cpu, cores=os.cpu_count(), kernel=platform.release(),
                commit=commit + ("-dirty" if dirty else ""))


def command_run(opts):
    if os.geteuid() != 0:
        sys.exit("run needs root, for network namespaces")
    for tool in ("ip", "openssl", *(["taskset"] if opts.cpus_tools else [])):
        if not shutil.which(tool):
            sys.exit(f"{tool} is not installed")
    needed = [BIN / name for name in ("tunnel-bench", "ombrac-client", "ombrac-server")]
    if {"ombrac-base", "ombrac-tun-base"} & set(opts.subjects):
        needed += [BASE / name for name in ("ombrac-client", "ombrac-server")]
    for path in needed:
        if not path.exists():
            sys.exit(f"{path} is missing, build it first (see benches/README.md)")
    WORK.mkdir(parents=True, exist_ok=True)
    make_certificates()
    if {"hysteria2", "tuic", "tuic-bbr", "shadowsocks"} & set(opts.subjects):
        fetch_tools()
    # Let SIGTERM clean up like Ctrl-C does.
    signal.signal(signal.SIGTERM, lambda *_: sys.exit(1))

    machine = describe_machine()
    settings = dict(secs=opts.secs, warmup=opts.warmup)
    opts.out.parent.mkdir(parents=True, exist_ok=True)
    done = set()
    if opts.out.exists():
        for r in map(json.loads, opts.out.read_text().splitlines()):
            if "error" not in r:
                done.add((r["scenario"], r["subject"], r["case"], r["repeat"]))

    for scenario in opts.scenarios:
        for repeat in range(opts.first_repeat, opts.first_repeat + opts.repeats):
            for case in opts.cases:
                # Start each round elsewhere, so that drift hits everyone alike.
                shift = repeat % len(opts.subjects)
                for subject in opts.subjects[shift:] + opts.subjects[:shift]:
                    if (scenario, subject, case, repeat) in done:
                        continue
                    if subject == "quinn" and case == "udp":
                        continue
                    try:
                        record = run_once(scenario, subject, case, repeat, opts)
                    except (RuntimeError, ValueError) as error:
                        record = dict(scenario=scenario, subject=subject, case=case,
                                      repeat=repeat, error=str(error))
                    record.update(settings=settings, machine=machine, time=int(time.time()))
                    with opts.out.open("a") as out:
                        out.write(json.dumps(record) + "\n")
                    print(summary(record), file=sys.stderr, flush=True)


def summary(r):
    head = f"{r['scenario']:<10}{r['case']:<15}{r['subject']:<12}#{r['repeat']}  "
    if "error" in r:
        return head + "ERROR " + r["error"]
    if "mbps" in r:
        failed = f"  {r['failed_streams']} streams failed" if r["failed_streams"] else ""
        rival = f", {r['rival_mbps']:.0f} for plain TCP" if "rival_mbps" in r else ""
        return head + f"{r['mbps']:.0f} Mbps{rival}{failed}"
    if "first_byte_ms" in r:
        first, trip = r["first_byte_ms"], r["round_trip_ms"]
        if first is None:
            return head + "no probe succeeded"
        return head + f"first byte p50 {first['p50']:.2f} ms, round trip p50 {trip['p50']:.2f} ms"
    return head + f"loss {r['loss_pct']:.2f}%, jitter {r['jitter_ms']:.2f} ms"


def spread(values, digits=0):
    values = [v for v in values if v is not None]
    if not values:
        return "–"
    low, mid, high = min(values), statistics.median(values), max(values)
    if len(values) == 1:
        return f"{mid:,.{digits}f}"
    return f"{mid:,.{digits}f} ({low:,.{digits}f}–{high:,.{digits}f})"


def cpu_per_gb(record, side):
    if f"{side}_cpu_s" not in record or not record["bytes_total"]:
        return None
    return record[f"{side}_cpu_s"] / (record["bytes_total"] / 1e9)


def command_report(opts):
    records = []
    for path in opts.results:
        records += map(json.loads, path.read_text().splitlines())
    # A rerun replaces an earlier error, so only the last record of a run counts.
    latest = {(r["scenario"], r["case"], r["subject"], r["repeat"]): r for r in records}
    groups = {}
    for (scenario, case, subject, _), record in latest.items():
        groups.setdefault((scenario, case), {}).setdefault(subject, []).append(record)

    print("Median (min–max) of the repeats.")
    for (scenario, case) in sorted(
        groups, key=lambda g: (list(SCENARIOS).index(g[0]), list(CASES).index(g[1]))
    ):
        print(f"\n### {scenario}, {case}\n")
        rows = groups[scenario, case]
        if case.startswith(("start", "down", "up")):
            print("| Subject | Mbps | Client CPU s/GB | Server CPU s/GB "
                  "| Client peak MiB | Server peak MiB | Runs |")
            columns = [
                lambda ok: spread([r["mbps"] for r in ok]),
                lambda ok: spread([cpu_per_gb(r, "client") for r in ok], 1),
                lambda ok: spread([cpu_per_gb(r, "server") for r in ok], 1),
                lambda ok: spread([r.get("client_peak_mib") for r in ok]),
                lambda ok: spread([r.get("server_peak_mib") for r in ok]),
            ]
        elif case.startswith("share"):
            print("| Subject | Mbps | Plain TCP Mbps | Share of the subject % | Runs |")
            columns = [
                lambda ok: spread([r["mbps"] for r in ok]),
                lambda ok: spread([r["rival_mbps"] for r in ok]),
                lambda ok: spread([100 * r["mbps"] / (r["mbps"] + r["rival_mbps"]) for r in ok]),
            ]
        elif case.startswith("latency"):
            print("| Subject | First byte p50 ms | First byte p99 ms "
                  "| Round trip p50 ms | Round trip p99 ms | Background Mbps "
                  "| Failed probes | Runs |")
            pick = lambda key, p: lambda ok: spread([(r[key] or {}).get(p) for r in ok], 2)
            columns = [
                pick("first_byte_ms", "p50"), pick("first_byte_ms", "p99"),
                pick("round_trip_ms", "p50"), pick("round_trip_ms", "p99"),
                lambda ok: spread([r.get("background_mbps") or None for r in ok]),
                lambda ok: str(sum(r["failed"] for r in ok)),
            ]
        else:
            print("| Subject | Loss % | Round trip p50 ms | Round trip p99 ms | Jitter ms | Runs |")
            columns = [
                lambda ok: spread([r["loss_pct"] for r in ok], 2),
                lambda ok: spread([(r["round_trip_ms"] or {}).get("p50") for r in ok], 1),
                lambda ok: spread([(r["round_trip_ms"] or {}).get("p99") for r in ok], 1),
                lambda ok: spread([r["jitter_ms"] for r in ok], 2),
            ]
        print("| --- |" + " --: |" * (len(columns) + 1))
        for subject in sorted(rows, key=list(SUBJECTS).index):
            ok = [r for r in rows[subject] if "error" not in r and not r.get("failed_streams")]
            bad = len(rows[subject]) - len(ok)
            runs = f"{len(ok)}" + (f" ({bad} failed)" if bad else "")
            cells = [column(ok) for column in columns] if ok else ["–"] * len(columns)
            print(f"| {subject} | " + " | ".join(cells) + f" | {runs} |")


def names(known):
    def parse(value):
        chosen = value.split(",")
        for name in chosen:
            if name not in known:
                raise argparse.ArgumentTypeError(f"unknown {name!r}, pick from {', '.join(known)}")
        return chosen
    return parse


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    commands = parser.add_subparsers(dest="command", required=True)

    run = commands.add_parser("run", help="run benchmarks and append the results to a file")
    run.add_argument("--scenarios", type=names(SCENARIOS), default=DEFAULT_SCENARIOS)
    run.add_argument("--subjects", type=names(SUBJECTS),
                     default=[s for s in SUBJECTS if not s.endswith("-base")],
                     help="the -base subjects run older binaries from target/base")
    run.add_argument("--cases", type=names(CASES), default=DEFAULT_CASES)
    run.add_argument("--repeats", type=int, default=5)
    run.add_argument("--first-repeat", type=int, default=1, help="number of the first repeat")
    run.add_argument("--secs", type=int, default=25, help="seconds measured per run")
    run.add_argument("--warmup", type=int, default=5, help="seconds discarded per run")
    run.add_argument("--cpus-client", help="CPU list for the tunnel client, such as 0-1")
    run.add_argument("--cpus-server", help="CPU list for the tunnel server")
    run.add_argument("--cpus-tools", help="CPU list for the load generator and emulator")
    run.add_argument("--out", type=Path, default=WORK / "results.jsonl",
                     help="results file; runs it already holds are skipped")
    run.set_defaults(handler=command_run)

    report = commands.add_parser("report", help="print results as Markdown tables")
    report.add_argument("results", type=Path, nargs="*", default=[WORK / "results.jsonl"])
    report.set_defaults(handler=command_report)

    fetch = commands.add_parser("fetch", help="download the tunnels to compare with")
    fetch.set_defaults(handler=lambda _: fetch_tools())

    opts = parser.parse_args()
    opts.handler(opts)


if __name__ == "__main__":
    main()
