#!/usr/bin/env python3
"""Run a randomized, paired matrix of separate-process transport benchmarks on Unix."""

import argparse
import hashlib
import itertools
import json
import os
from pathlib import Path
import random
import subprocess
import sys
import tempfile
import time


def wait_until(check, deadline):
    while True:
        value = check()
        if value is not None:
            return value
        if time.monotonic() >= deadline:
            raise TimeoutError("transport process timed out")
        time.sleep(0.01)


class Process:
    def __init__(self, command, log):
        self.log = log
        # Files avoid output-pipe capacity limits and preserve diagnostics on failure.
        with log.open("w") as output:
            self.child = subprocess.Popen(command, stdout=output, stderr=subprocess.STDOUT)

    def address(self, deadline):
        def check():
            lines = self.log.read_text().splitlines()
            if lines and lines[0].startswith("ready "):
                return lines[0].split()[1]
            if self.child.poll() is not None:
                raise RuntimeError(f"process exited before ready: {lines}")
            return None

        return wait_until(check, deadline)

    def metrics(self, deadline):
        def check():
            pid, status, usage = os.wait4(self.child.pid, os.WNOHANG)
            if pid == 0:
                return None
            self.child.returncode = os.waitstatus_to_exitcode(status)
            if self.child.returncode != 0:
                raise RuntimeError(f"process failed: {self.log.read_text()}")
            return {
                "voluntary": usage.ru_nvcsw,
                "involuntary": usage.ru_nivcsw,
                "user_s": usage.ru_utime,
                "system_s": usage.ru_stime,
                "peak_rss_bytes": usage.ru_maxrss * (1 if sys.platform == "darwin" else 1024),
            }

        return wait_until(check, deadline)

    def stop(self):
        if self.child.poll() is None:
            self.child.kill()
            self.child.wait()

    def values(self, key, fields):
        for line in self.log.read_text().splitlines():
            name, *values = line.split()
            if name == key:
                return dict(zip(fields.split(), map(int, values), strict=True))
        raise RuntimeError(f"missing {key}: {self.log.read_text()}")


def trial(args, run, directory):
    name, binary, workers, ack, scenario, mtu = run
    controller = args.controller.get(name) if scenario != "tcp" else None
    bulk = scenario != "loss"
    mib = args.mib if bulk else args.loss_mib
    command = [binary]
    options = [
        "--mib", str(mib), "--cert", directory / "cert.der",
        "--mtu", str(mtu), "--workers", str(workers),
    ]
    buffer_mib = args.udp_buffer_mib.get(name)
    window_kib = args.stream_window_kib.get(name)
    if window_kib:
        options += ["--stream-window-kib", window_kib]
    if buffer_mib:
        options += ["--udp-buffer-mib", buffer_mib]
    if scenario == "mixed":
        options += ["--probe-ms", str(args.probe_ms)]
    if ack != "default":
        options += ["--ack-threshold", ack]
    discovery = args.discovery.get(name)
    if discovery:
        options += ["--mtu-search", discovery]
    if scenario == "tcp":
        options += ["--tcp"]
    else:
        if args.bbr:
            options += ["--bbr"]
        if controller:
            options += ["--controller", controller]
        if args.no_gso:
            options += ["--no-gso"]
    connect = args.connect_udp.get(name) if scenario != "tcp" else None

    def peer_options(side):
        return options + (["--connect-udp"] if connect in (side, "both") else [])

    processes = []
    profilers = []
    deadline = time.monotonic() + args.timeout
    try:
        server = Process(command + ["server", "127.0.0.1:0"] + peer_options("server"), directory / "server")
        processes.append(server)
        address = server.address(deadline)
        if not bulk:
            relay = Process(
                command + ["relay", address, "--drop-every", str(args.drop_every)],
                directory / "relay",
            )
            processes.append(relay)
            address = relay.address(deadline)
        client = Process(command + ["client", address] + peer_options("client"), directory / "client")
        processes.append(client)
        if args.sample_dir:
            for role, process in (("client", client), ("server", server)):
                output = args.sample_dir / f"{name}-{scenario}-{mtu}-{role}.txt"
                profilers.append(subprocess.Popen(
                    ["/usr/bin/sample", str(process.child.pid), "2", "1", "-file", output]
                ))
        result = {
            "variant": name, "workers": workers, "ack_threshold": ack,
            "scenario": scenario, "mtu": mtu,
            "connect_udp": connect,
            "udp_buffer_mib": int(buffer_mib) if buffer_mib else None,
            "stream_window_kib": int(window_kib) if window_kib else None,
            "controller": controller,
            "quic_bbr": (args.bbr or controller in ("legacy", "v1", "v2", "v3")) and scenario != "tcp",
            "quic_no_gso": args.no_gso and scenario != "tcp",
            "client": client.metrics(deadline), "server": server.metrics(deadline),
            **client.values("transfer", "bytes wall_ns"),
        }
        if scenario == "mixed":
            result.update(client.values("probe", "probes missed p50_ns p99_ns"))
        if scenario != "tcp":
            for peer, proc in (("client", client), ("server", server)):
                stats = proc.values("quic", "actual_mtu tx rx tx_ios acks lost congestion")
                if args.bbr or controller:
                    stats.update(proc.values("path", "rtt_us cwnd rx_ios"))
                if discovery:
                    stats.update(proc.values("mtu_probes", "mtu_probes_sent mtu_probes_lost"))
                elif stats["actual_mtu"] != mtu:
                    raise RuntimeError(f"{peer} used MTU {stats['actual_mtu']}, expected {mtu}")
                result[peer].update(stats)
        return result
    finally:
        for proc in processes:
            proc.stop()
        for proc in profilers:
            proc.wait()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--variant", nargs=4, action="append", metavar=("NAME", "BINARY", "WORKERS", "ACK"))
    parser.add_argument("--discovery", nargs=2, action="append", default=[], metavar=("NAME", "MODE"),
                        help="Run a named variant with binary or upper-bound-first MTU discovery")
    parser.add_argument("--udp-buffer-mib", nargs=2, action="append", default=[], metavar=("NAME", "MIB"),
                        help="Request UDP send and receive buffers for both peers of a variant")
    parser.add_argument("--connect-udp", nargs=2, action="append", default=[], metavar=("NAME", "SIDE"),
                        help="Connect the client, server or both UDP sockets (macOS fast feature only)")
    parser.add_argument("--stream-window-kib", nargs=2, action="append", default=[], metavar=("NAME", "KIB"),
                        help="Override per-stream receive credit for a QUIC variant")
    parser.add_argument("--controller", nargs=2, action="append", default=[], metavar=("NAME", "CC"),
                        help="Use cubic, legacy, v1, v2 or v3 with a common initial window")
    parser.add_argument("--bbr", action="store_true",
                        help="Use Quinn BBR for all QUIC arms. TCP retains the kernel setting.")
    parser.add_argument("--no-gso", action="store_true",
                        help="Send individual QUIC datagrams, e.g. with netem random loss")
    parser.add_argument("--tcp", type=Path, help="Add a TLS/TCP loopback bulk reference")
    parser.add_argument("--scenario", choices=["bulk", "mixed", "loss"], nargs="+", default=["bulk", "mixed", "loss"])
    parser.add_argument("--mtu", nargs="+", type=int, default=[1280, 1452, 8192])
    parser.add_argument("--rounds", type=int, default=7)
    parser.add_argument("--warmup-rounds", type=int, default=1)
    parser.add_argument("--seed", type=int, default=569)
    parser.add_argument("--mib", type=int, default=256)
    parser.add_argument("--loss-mib", type=int, default=32)
    parser.add_argument("--drop-every", type=int, default=100)
    parser.add_argument("--probe-ms", type=int, default=2)
    parser.add_argument("--timeout", type=int, default=90)
    parser.add_argument("--keep-going", action="store_true", help="Record failed trials and continue")
    parser.add_argument("--sample-dir", type=Path, help="Save macOS sample profiles for a separate, untimed run")
    args = parser.parse_args()
    if not args.variant and not args.tcp:
        parser.error("at least one --variant or --tcp is required")
    args.discovery = dict(args.discovery)
    names = {name for name, *_ in args.variant or []}
    args.connect_udp = dict(args.connect_udp)
    if args.connect_udp.keys() - names or set(args.connect_udp.values()) - {"client", "server", "both"}:
        parser.error("--connect-udp requires a declared variant and client, server or both")
    args.controller = dict(args.controller)
    if args.controller and (args.bbr or args.controller.keys() - names or
                            set(args.controller.values()) - {"cubic", "legacy", "v1", "v2", "v3"}):
        parser.error("--controller requires declared variants, known controllers and no --bbr")
    args.stream_window_kib = dict(args.stream_window_kib)
    if args.stream_window_kib.keys() - names or any(
        not v.isdecimal() or not 1 <= int(v) <= 65535 for v in args.stream_window_kib.values()
    ):
        parser.error("--stream-window-kib requires a declared variant and 1..65535 KiB")
    args.udp_buffer_mib = dict(args.udp_buffer_mib)
    if args.udp_buffer_mib.keys() - names or any(
        not v.isdecimal() or not 1 <= int(v) <= 1024 for v in args.udp_buffer_mib.values()
    ):
        parser.error("--udp-buffer-mib requires a declared variant and 1..1024 MiB")
    if args.discovery.keys() - names or set(args.discovery.values()) - {"binary", "upper-bound-first"}:
        parser.error("--discovery requires a declared variant and binary or upper-bound-first")
    if args.sample_dir:
        args.sample_dir.mkdir(parents=True, exist_ok=True)
        args.rounds = 0
    matrix = [
        (name, Path(binary).resolve(), int(workers), ack, scenario, mtu)
        for (name, binary, workers, ack), scenario, mtu in
        itertools.product(args.variant or [], args.scenario, args.mtu)
    ]
    if args.tcp:
        matrix.append(("tcp-tls", args.tcp.resolve(), 0, "default", "tcp", 8192))
    # Hash once before warm-up so saved rows can identify stale or duplicate builds.
    hashes = {}
    for binary in {run[1] for run in matrix}:
        digest = hashlib.sha256()
        with binary.open("rb") as stream:
            for block in iter(lambda: stream.read(1024 * 1024), b""):
                digest.update(block)
        hashes[binary] = digest.hexdigest()
    rng = random.Random(args.seed)
    for number in range(1 - args.warmup_rounds, args.rounds + 1):
        rng.shuffle(matrix)
        for order, run in enumerate(matrix):
            with tempfile.TemporaryDirectory(prefix="quinn-transport-") as tmp:
                directory = Path(tmp)
                try:
                    result = trial(args, run, directory)
                except (OSError, RuntimeError) as error:
                    name, _, workers, ack, scenario, mtu = run
                    logs = {
                        role: (directory / role).read_text()
                        for role in ("client", "server", "relay")
                        if (directory / role).exists()
                    }
                    if not args.keep_going:
                        raise RuntimeError(
                            f"{name}: {scenario} at {mtu} B in round {number}: {logs}"
                        ) from error
                    result = {
                        "variant": name, "workers": workers, "ack_threshold": ack,
                        "scenario": scenario, "mtu": mtu,
                        "error": str(error), "logs": logs,
                    }
            result["binary_sha256"] = hashes[run[1]]
            if number > 0 or "error" in result:
                print(json.dumps({"round": number, "order": order, "seed": args.seed, **result}), flush=True)


if __name__ == "__main__":
    main()
