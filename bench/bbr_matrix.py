#!/usr/bin/env python3
"""Compare transport binaries in shuffled blocks. WAN runs need private loopback."""
import argparse
import json
from pathlib import Path
import random
import subprocess
import tempfile

from resume_matrix import trial


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("path", choices=("loop", "wan", "shaped", "step", "cubic-loss"))
    parser.add_argument("rounds", type=int)
    parser.add_argument("binaries", nargs="+", type=Path,
                        help="First binary is the baseline and provides Cubic")
    parser.add_argument("--saved", nargs=2, type=int, metavar=("RTT_US", "BYTES"),
                        help="Replay a measured input for reproducible benchmark comparisons")
    args = parser.parse_args()
    rng = random.Random(42)
    local = args.path == "loop"
    rate = 400 if args.path == "shaped" else None
    arms = [(args.binaries[0], "cubic")]
    for binary in args.binaries:
        arms.append((binary, "cold"))
        if not local and args.path != "cubic-loss":
            arms.append((binary, "warm"))
    if not local:
        links = json.loads(subprocess.check_output(["ip", "-j", "link", "show"]))
        if [link["ifname"] for link in links if "UP" in link["flags"]] != ["lo"]:
            raise RuntimeError("WAN trials require isolated loopback")
        subprocess.run(["ethtool", "-K", "lo", "gso", "off", "gro", "off",
                        "tso", "off", "tx-udp-segmentation", "off"], check=True,
                       stdout=subprocess.DEVNULL)
    with tempfile.TemporaryDirectory() as temp:
        directory = Path(temp)
        saved = args.saved
        if not local and args.path != "cubic-loss" and not saved:
            calibration = trial(args.binaries[0], directory, "clean", 64, "observe", None, rate)
            print(json.dumps(calibration), flush=True)
            saved = calibration["snapshot"]
            if not all(saved):
                raise RuntimeError("missing calibration sample")
        cases = ["loop"] if local else ["step"] if args.path == "step" else ["clean", "loss"]
        if args.path == "cubic-loss":
            cases = ["loss"]
            arms = arms[:1]
        for index in range(0 if local else 1, args.rounds + 1):
            for case in cases:
                order = arms.copy()
                rng.shuffle(order)
                for binary, arm in order:
                    if case == "loss" and arm == "cubic" and args.path != "cubic-loss":
                        continue
                    result = trial(binary, directory, case, 128 if local else 64, arm, saved, rate)
                    if any(result[role]["mtu"] != 1452 for role in ("client", "server")):
                        raise RuntimeError("unexpected path MTU")
                    print(json.dumps(dict(result, binary=binary.name, round=index)), flush=True)


if __name__ == "__main__":
    main()
