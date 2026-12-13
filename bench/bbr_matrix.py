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
    parser.add_argument("path", choices=("loop", "wan", "wan-loss", "shaped", "step", "cubic-loss"))
    parser.add_argument("rounds", type=int)
    parser.add_argument("binaries", nargs="+", type=Path,
                        help="First binary is the baseline and provides Cubic")
    parser.add_argument("--saved", nargs=2, type=int, metavar=("RTT_US", "BYTES"),
                        help="Replay a measured input for reproducible benchmark comparisons")
    parser.add_argument("--controllers", nargs="+", choices=["cubic", "legacy", "v1", "v2", "v3"],
                        help="Compare senders with a common initial window, including Cubic in loss runs")
    parser.add_argument("--mib", type=int, help="Transfer size for equal-window comparisons")
    parser.add_argument("--loss-seed", type=int,
                        help="First shared netem seed for wan-loss. Increment once per shuffled block.")
    args = parser.parse_args()
    if args.path == "wan-loss" and not args.controllers:
        parser.error("wan-loss requires --controllers")
    if args.loss_seed is not None and (args.path != "wan-loss" or args.loss_seed <= 0):
        parser.error("--loss-seed requires wan-loss and a positive seed")
    if args.controllers and (args.saved or args.path == "cubic-loss"):
        parser.error("use --controllers with loop, wan, shaped or step and no saved state")
    if args.mib is not None and (not args.controllers or args.mib <= 0):
        parser.error("--mib requires --controllers and a positive transfer size")
    rng = random.Random(42)
    local = args.path == "loop"
    rate = 400 if args.path == "shaped" else None
    arms = [(args.binaries[0], "cubic")]
    for binary in args.binaries:
        arms.append((binary, "cold"))
        if not local and args.path != "cubic-loss":
            arms.append((binary, "warm"))
    if args.controllers:
        arms = [(binary, cc) for binary in args.binaries for cc in args.controllers]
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
        if not local and args.path != "cubic-loss" and not saved and not args.controllers:
            calibration = trial(args.binaries[0], directory, "clean", 64, "observe", None, rate)
            print(json.dumps(calibration), flush=True)
            saved = calibration["snapshot"]
            if not all(saved):
                raise RuntimeError("missing calibration sample")
        cases = ["loop"] if local else ["step"] if args.path == "step" else ["clean", "loss"]
        if args.path in ("cubic-loss", "wan-loss"):
            cases = ["loss"]
        if args.path == "cubic-loss":
            arms = arms[:1]
        for index in range(0 if local else 1, args.rounds + 1):
            for case in cases:
                order = arms.copy()
                rng.shuffle(order)
                for binary, arm in order:
                    if case == "loss" and arm == "cubic" and args.path != "cubic-loss" and not args.controllers:
                        continue
                    size = args.mib or (128 if local else 64)
                    seed = args.loss_seed + index - 1 if args.loss_seed is not None else None
                    result = trial(binary, directory, case, size, arm, saved, rate,
                                   equal_window=bool(args.controllers), loss_seed=seed)
                    result["equal_window"] = bool(args.controllers)
                    if any(result[role]["mtu"] != 1452 for role in ("client", "server")):
                        raise RuntimeError("unexpected path MTU")
                    print(json.dumps(dict(result, binary=binary.name, round=index)), flush=True)


if __name__ == "__main__":
    main()
