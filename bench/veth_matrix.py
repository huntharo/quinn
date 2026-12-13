#!/usr/bin/env python3
"""Compare a Linux transport binary over a temporary internal Docker bridge."""

import argparse
import contextlib
import hashlib
import json
from pathlib import Path
import random
import resource
import selectors
import subprocess as sp
import sys
import tempfile
import uuid


def counters():
    lines = Path("/proc/net/snmp").read_text().splitlines()
    values = {}
    for key, field in (("Tcp:", "RetransSegs"), ("Udp:", "RcvbufErrors")):
        header, data = [s.split() for s in lines if s.startswith(key)]
        values[field] = int(data[header.index(field)])
    return values


def worker(command):
    # Measure only the transport process. Exclude docker exec, setup and the other peer.
    before = counters()
    if "--trace-loss" in command:
        # Drain the trace separately. The server's stdout is read after the client exits.
        with tempfile.TemporaryFile(mode="w+") as log:
            proc = sp.run(command, stderr=log)
            log.seek(0)
            events = log.read().splitlines()
            if proc.returncode:
                raise RuntimeError(events[-10:])
            if command[1] == "server":
                Path("/trial/trace.json").write_text(json.dumps(events))
            else:
                print("events", json.dumps(events))
    else:
        proc = sp.run(command)
        if proc.returncode:
            raise SystemExit(proc.returncode)
    usage = resource.getrusage(resource.RUSAGE_CHILDREN)
    changes = {key: val - before[key] for key, val in counters().items()}
    print(
        "usage",
        json.dumps(
            dict(
                user_s=usage.ru_utime,
                system_s=usage.ru_stime,
                peak_rss_bytes=usage.ru_maxrss * 1024,
                **changes,
            )
        ),
    )


def docker(*cmd):
    return sp.check_output(["docker", *cmd], text=True).strip()


@contextlib.contextmanager
def bridge(image, binaries, delay, loss, gro, link_mtu, tcp_max_mib):
    # Delay in transit. Sender-side netem distorts TCP Small Queues (tc-netem(8)).
    name = "quinn-" + uuid.uuid4().hex[:12]
    with tempfile.TemporaryDirectory(dir="target") as tmp, contextlib.ExitStack() as cleanup:
        directory = Path(tmp).resolve()
        routed = bool(delay or loss)
        net_id = docker(
            "network",
            "create",
            "--internal",
            "-o",
            f"com.docker.network.driver.mtu={link_mtu}",
            name,
        )
        cleanup.callback(docker, "network", "rm", net_id)
        nodes = {}
        for role in ("server", "client"):
            extra = ["--cap-add", "NET_ADMIN"] if delay or loss or gro else []
            if tcp_max_mib:
                limit = tcp_max_mib << 20
                extra.extend(
                    [
                        "--sysctl",
                        f"net.ipv4.tcp_rmem=4096 131072 {limit}",
                        "--sysctl",
                        f"net.ipv4.tcp_wmem=4096 16384 {limit}",
                    ]
                )
            node = docker(
                "run",
                "-d",
                "--pull=never",
                "--network",
                name,
                "--cpus",
                "2",
                *extra,
                *[
                    arg
                    for label, binary in binaries.items()
                    for arg in ("-v", f"{binary}:/{label}:ro")
                ],
                "-v",
                f"{Path(__file__).resolve()}:/matrix.py:ro",
                "-v",
                f"{directory}:/trial" + (":ro" if role == "client" else ""),
                image,
                "sleep",
                "infinity",
            )
            cleanup.callback(docker, "rm", "-f", node)
            link = json.loads(docker("exec", node, "ip", "-j", "-d", "addr", "show", "eth0"))[0]
            if link["mtu"] != link_mtu or link["linkinfo"]["info_kind"] != "veth":
                raise RuntimeError(f"unexpected link: {link}")
            ip = next(a["local"] for a in link["addr_info"] if a["family"] == "inet")
            if loss:
                docker(
                    "exec",
                    node,
                    "ethtool",
                    "-K",
                    "eth0",
                    "gso",
                    "off",
                    "gro",
                    "off",
                    "tso",
                    "off",
                    "tx-udp-segmentation",
                    "off",
                )
            elif gro:
                docker("exec", node, "ethtool", "-K", "eth0", "gro", "on")
            cc = docker("exec", node, "cat", "/proc/sys/net/ipv4/tcp_congestion_control")
            features = docker("exec", node, "ethtool", "-k", "eth0").splitlines()
            features = [
                x.strip()
                for x in features
                if any(
                    k in x
                    for k in (
                        "generic-receive-offload:",
                        "tx-udp-segmentation:",
                        "tcp-segmentation-offload:",
                    )
                )
            ]
            windows = docker(
                "exec", node, "cat", "/proc/sys/net/ipv4/tcp_rmem", "/proc/sys/net/ipv4/tcp_wmem"
            ).splitlines()
            print(role, ip, cc, features, windows, file=sys.stderr, flush=True)
            nodes[role] = (node, ip, cc, features, windows)
        if routed:
            router = docker(
                "run",
                "-d",
                "--pull=never",
                "--network",
                name,
                "--cap-add",
                "NET_ADMIN",
                "--sysctl",
                "net.ipv4.ip_forward=1",
                "--sysctl",
                "net.ipv4.conf.all.send_redirects=0",
                "--sysctl",
                "net.ipv4.conf.default.send_redirects=0",
                image,
                "sleep",
                "infinity",
            )
            cleanup.callback(docker, "rm", "-f", router)
            link = json.loads(docker("exec", router, "ip", "-j", "-4", "addr", "show", "eth0"))[0]
            gateway = link["addr_info"][0]["local"]
            for role, other in [("client", "server"), ("server", "client")]:
                peer = nodes[role][0]
                docker("exec", peer, "ip", "route", "add", nodes[other][1] + "/32", "via", gateway)
            docker(
                "exec",
                router,
                "tc",
                "qdisc",
                "replace",
                "dev",
                "eth0",
                "root",
                "netem",
                "limit",
                "50000",
                "delay",
                f"{delay}ms",
                "loss",
                f"{loss}%",
            )
        yield nodes
        if routed:
            print(
                docker("exec", router, "tc", "-s", "qdisc", "show", "dev", "eth0"), file=sys.stderr
            )
            for role, other in [("client", "server"), ("server", "client")]:
                route = json.loads(
                    docker("exec", nodes[role][0], "ip", "-j", "route", "get", nodes[other][1])
                )[0]
                if route.get("gateway") != gateway:
                    raise RuntimeError(f"peer bypassed router: {route}")


def result(proc):
    out = proc.communicate(timeout=65)[0]
    if proc.returncode:
        raise RuntimeError(f"peer failed: {proc.returncode} {out}")
    values = {}
    fields = {
        "transfer": "bytes wall_ns",
        "probe": "probes missed p50_ns p99_ns",
        "quic": "actual_mtu tx rx tx_ios acks lost congestion",
        "path": "rtt_us cwnd rx_ios",
        "loss_detail": "late_acks packet_threshold_only spurious_events",
    }
    for line in out.splitlines():
        key, _, data = line.partition(" ")
        if key == "events":
            values["events"] = json.loads(data)
        elif key == "usage":
            values.update(json.loads(data))
        elif key in fields:
            values.update(zip(fields[key].split(), map(int, data.split()), strict=True))
    if "user_s" not in values:
        raise RuntimeError(f"missing peer usage: {out}")
    return values


def trial(nodes, args, variant, mixed, mtu, window, build):
    tcp = variant == "tcp"
    options = ["--cert", "/trial/cert.der", "--mib", str(args.mib)]
    if tcp:
        options += ["--tcp"]
    else:
        options += [
            "--mtu",
            str(mtu),
            "--controller",
            variant,
            "--udp-buffer-mib",
            "4",
        ]
        if window:
            options += ["--stream-window-kib", str(window)]
        if args.loss:
            options += ["--no-gso"]
        if mixed:
            options += ["--probe-ms", "2"]

        if args.trace_loss:
            options.append("--trace-loss")

    def start(role, addr):
        cmd = [
            "docker",
            "exec",
            nodes[role][0],
            "python3",
            "-Bu",
            "/matrix.py",
            "_peer",
            f"/{build}",
            role,
            addr,
            *options,
        ]
        return sp.Popen(cmd, stdout=sp.PIPE, text=True)

    with contextlib.ExitStack() as stack:

        def launch(role, address):
            p = start(role, address)
            stack.callback(p.wait)
            stack.callback(p.kill)
            return p

        server = launch("server", nodes["server"][1] + ":0")
        with selectors.DefaultSelector() as ready:
            ready.register(server.stdout, selectors.EVENT_READ)
            if not ready.select(timeout=10):
                raise TimeoutError("server never became ready")
            msg = server.stdout.readline().strip()
        if not msg.startswith("ready " + nodes["server"][1] + ":"):
            raise RuntimeError(f"bad server address: {msg}")
        client = launch("client", msg.split()[1])
        c, s = result(client), result(server)
        if args.trace_loss and not tcp:
            s["events"] = json.loads(docker("exec", nodes["server"][0], "cat", "/trial/trace.json"))
    if c["bytes"] != args.mib << 20 or (
        not tcp and (s["actual_mtu"] != mtu or c["actual_mtu"] != mtu)
    ):
        raise ValueError("wrong transfer length or MTU")
    if not tcp and args.delay and s["rtt_us"] < args.delay * 1900:
        raise ValueError(f"measured RTT below configured delay: {s['rtt_us']} us")
    row = dict(
        client=c,
        server=s,
        controller=nodes["server"][2] if tcp else variant,
        variant=variant,
        mtu=mtu if not tcp else None,
        link_mtu=args.link_mtu,
        stream_window_kib=window,
        topology="router" if args.delay or args.loss else "bridge",
        tcp_rmem_wmem=nodes["server"][4],
        scenario="mixed" if mixed else "bulk",
        delay_ms=args.delay,
        loss_pct=args.loss,
        features=nodes["server"][3],
    )
    for key in ("bytes", "wall_ns", "probes", "missed", "p50_ns", "p99_ns"):
        if key in c:
            row[key] = c.pop(key)
    return row


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("image", help="Local Linux image with Python 3.10+, iproute2 and ethtool")
    parser.add_argument("binary", type=Path)
    parser.add_argument(
        "--candidate", type=Path, help="Interleave a second QUIC executable with the baseline"
    )
    parser.add_argument(
        "--trace-loss",
        action="store_true",
        help="Diagnostic only. Record loss events in each peer's JSON.",
    )
    parser.add_argument("--rounds", type=int, default=7)
    parser.add_argument("--mib", type=int, default=256)
    parser.add_argument("--seed", type=int, default=569)
    parser.add_argument("--delay", type=int, default=0, help="Added one-way delay in ms")
    parser.add_argument("--loss", type=float, default=0, help="Random loss percent per direction")
    parser.add_argument(
        "--mtu",
        type=int,
        nargs="+",
        default=[1452],
        metavar="BYTES",
        help="One or more QUIC UDP payload sizes",
    )
    parser.add_argument("--link-mtu", type=int, default=1500)
    parser.add_argument(
        "--tcp-max-mib",
        type=int,
        help="Override both TCP autotuning ceilings in the temporary namespaces",
    )
    parser.add_argument("--gro", action="store_true", help="Enable generic receive offload on veth")
    scenarios = parser.add_mutually_exclusive_group()
    scenarios.add_argument(
        "--mixed-only", action="store_true", help="Run only QUIC bulk with interactive probes"
    )
    scenarios.add_argument(
        "--mixed", action="store_true", help="Also measure QUIC interactive latency"
    )
    parser.add_argument(
        "--arms",
        nargs="+",
        choices=["tcp", "cubic", "v1", "v2", "v3"],
        default=["tcp", "cubic", "v1"],
    )
    parser.add_argument(
        "--stream-window-kib",
        type=int,
        nargs="+",
        default=[8192],
        help="QUIC stream receive windows in KiB. Zero keeps Quinn defaults.",
    )
    args = parser.parse_args()
    if any(not 0 <= size <= 65535 for size in args.stream_window_kib):
        parser.error("invalid stream window")
    if args.trace_loss and args.candidate:
        parser.error("packet traces are excluded from performance comparisons")
    if args.loss and args.gro:
        parser.error("loss mode disables GRO for per-packet drops")
    if not 1228 <= args.link_mtu <= 16384 or any(
        not 1200 <= mtu <= args.link_mtu - 28 for mtu in args.mtu
    ):
        parser.error("each UDP payload plus the IPv4 and UDP headers must fit the link MTU")
    if args.rounds < 1 or args.mib < 1 or args.delay < 0 or not 0 <= args.loss < 100:
        parser.error("invalid transfer size, trial count, delay or loss")
    if args.tcp_max_mib is not None and not 1 <= args.tcp_max_mib <= 1024:
        parser.error("invalid autotuning ceiling")
    binaries = {"baseline": args.binary.resolve(strict=True)}
    if args.candidate:
        binaries["candidate"] = args.candidate.resolve(strict=True)
    digests = {k: hashlib.sha256(p.read_bytes()).hexdigest() for k, p in binaries.items()}
    rng = random.Random(args.seed)
    if args.mixed_only and "tcp" in args.arms:
        parser.error("--mixed-only requires --arms without tcp")
    cases = [("tcp", False, None, None)] if "tcp" in args.arms else []
    quic = [
        (arm, mtu, win)
        for arm in args.arms
        if arm != "tcp"
        for mtu in args.mtu
        for win in args.stream_window_kib
    ]
    if not args.mixed_only:
        cases.extend((arm, False, mtu, win) for arm, mtu, win in quic)
    if args.mixed or args.mixed_only:
        cases.extend((arm, True, mtu, win) for arm, mtu, win in quic)
    cases = [
        (*case, build)
        for case in cases
        for build in binaries
        if case[0] != "tcp" or build == "baseline"
    ]
    if len(set(cases)) != len(cases):
        parser.error("duplicate trial configurations")
    with bridge(
        args.image, binaries, args.delay, args.loss, args.gro, args.link_mtu, args.tcp_max_mib
    ) as nodes:
        for n in range(args.rounds + 1):
            rng.shuffle(cases)
            for order, (arm, mixed, mtu, win, build) in enumerate(cases):
                try:
                    row = trial(nodes, args, arm, mixed, mtu, win, build)
                except Exception as exc:
                    raise RuntimeError(f"round={n} {build=} {arm=} {mixed=} {mtu=} {win=}") from exc
                if n:
                    print(
                        json.dumps(
                            dict(
                                row,
                                round=n,
                                seed=args.seed,
                                binary_sha256=digests[build],
                                build=build,
                                order=order,
                                block_size=len(cases),
                            )
                        ),
                        flush=True,
                    )


if __name__ == "__main__":
    if sys.argv[1:2] == ["_peer"]:
        worker(sys.argv[2:])
    else:
        main()
