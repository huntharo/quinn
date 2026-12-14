#!/usr/bin/env python3
"""Run only in a disposable Linux network namespace with a private loopback."""
import argparse
import json
from pathlib import Path
import random
import subprocess
import sys
import tempfile
import time

from transport_matrix import Process, wait_until


def udp():
    keys, values = (line.split()[1:] for line in Path("/proc/net/snmp").read_text().splitlines()
                    if line.startswith("Udp:"))
    return dict(zip(keys, map(int, values), strict=True))


def netem(delay, loss, rate, operation="replace", *, loss_seed=None):
    seed = ["seed", str(loss_seed)] if loss_seed is not None else []
    limit = ["rate", f"{rate}mbit"] if rate else []
    subprocess.run(["tc", "qdisc", operation, "dev", "lo", "root", "netem",
                    "limit", "50000", "delay", f"{delay}ms", "loss", "random", f"{loss}%", *limit, *seed],
                   check=True)


def trial(binary, directory, case, size, arm, saved, rate, *, equal_window=False, loss_seed=None):
    delay = 70 if case == "high" else 40
    if case != "loop":
        netem(delay, 1 if case in ("loss", "high") else 0, rate, loss_seed=loss_seed)
    peers = []
    options = ["--cert", directory / "cert.der", "--mib", str(size), "--mtu", "1452",
               "--workers", "0", "--udp-buffer-mib", "1" if case == "loop" else "4"]
    if case != "loop":
        options.extend(["--stream-window-kib", "8192", "--no-gso"])
    if equal_window:
        options.extend(["--controller", arm])
    elif arm != "cubic":
        options.append("--bbr")
    extra = []
    if arm == "observe":
        extra = ["--observe-bbr"]
    elif arm == "warm":
        extra = ["--resume-rtt-us", str(saved[0]), "--resume-cwnd", str(saved[1])]
    start = udp()
    deadline = time.monotonic() + (360 if arm == "cubic" else 120)
    try:
        server = Process([binary, "server", "127.0.0.1:0", *options, *extra], directory / "server")
        peers.append(server)
        client = Process([binary, "client", server.address(deadline), *options], directory / "client")
        peers.append(client)
        if case == "step":
            # Keep the handshake and IW clean. Add loss during the probe.
            wait_until(lambda: True if udp()["OutDatagrams"] - start["OutDatagrams"] >= 480 else None, deadline)
            netem(delay, 1, rate, "change")
        result = dict(case=case, mib=size, arm=arm, client=client.metrics(deadline),
                      server=server.metrics(deadline), saved=saved, rate_mbit=rate)
        for role, proc in zip(("server", "client"), peers):
            result[role].update(proc.values("quic", "mtu tx rx tx_ios acks lost congestion"))
            result[role].update(proc.values("path", "rtt_us cwnd rx_ios"))
        result.update(client.values("transfer", "bytes wall_ns"))
        if result["bytes"] != size * 2**20:
            raise ValueError("incomplete transfer")
        if extra:
            line, = (line for line in server.log.read_text().splitlines() if line.startswith("resume "))
            _, phase, outcome, jump, rtt, cwnd = line.split()
            result.update(phase=phase, outcome=outcome, jump=int(jump), snapshot=[int(rtt), int(cwnd)])
        result["overruns"] = udp()["RcvbufErrors"] - start["RcvbufErrors"]
        if loss_seed is not None:
            # Seeding the shared qdisc fixes the random stream, while the
            # ordering of forward and reverse packets can still vary.
            qdiscs = json.loads(subprocess.check_output(["tc", "-s", "-j", "qdisc", "show", "dev", "lo"]))
            qdisc, = (q for q in qdiscs if q["kind"] == "netem" and q.get("root"))
            if qdisc["options"].get("seed") != loss_seed:
                raise RuntimeError("netem did not confirm the requested loss seed")
            result.update(loss_seed=loss_seed, qdisc_drops=qdisc["drops"])
        return result
    except Exception:
        for proc in peers:
            print(proc.log.read_text(), file=sys.stderr)
        raise
    finally:
        for proc in peers:
            proc.stop()
        if case != "loop":
            subprocess.run(["tc", "qdisc", "del", "dev", "lo", "root"], check=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("--rounds", type=int, default=3)
    parser.add_argument("--rate-mbit", type=int, help="Optional shared loopback qdisc rate")
    parser.add_argument("--cases", nargs="+", choices=["clean64", "clean512", "loss", "step", "high"],
                        default=["clean64", "clean512", "loss", "step", "high"])
    args = parser.parse_args()
    # LinuxKit also exposes dormant tunnel devices in --network none.
    links = json.loads(subprocess.check_output(["ip", "-j", "link", "show"]))
    if [link["ifname"] for link in links if "UP" in link["flags"]] != ["lo"]:
        raise RuntimeError("requires private loopback as the only active link")
    rng = random.Random(569)
    with tempfile.TemporaryDirectory() as temp:
        directory = Path(temp)
        calibration = trial(args.binary, directory, "clean", 64, "observe", None, args.rate_mbit)
        print(json.dumps(calibration), flush=True)
        saved = calibration["snapshot"]
        if not all(saved):
            raise RuntimeError("no complete delivery interval")
        for index in range(args.rounds):
            for case in args.cases:
                size = 512 if case == "clean512" else 64
                for arm in rng.sample(["cold", "warm"], 2):
                    result = trial(args.binary, directory, case, size, arm, saved, args.rate_mbit)
                    print(json.dumps(dict(result, round=index)), flush=True)


if __name__ == "__main__":
    main()
