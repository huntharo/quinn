#!/usr/bin/env python3
"""Fail closed on incomplete paired veth runs. Report each workload independently."""

import argparse
from collections import defaultdict
import json
import math
from statistics import median, quantiles

MIB = 1 << 20
BUILDS = ("baseline", "candidate")


def metrics(row):
    """Compute rates per trial before pairing. Do not add independent medians."""
    size = row["bytes"] / MIB
    client, server = row["client"], row["server"]
    data = {
        "MiB/s": size * 1e9 / row["wall_ns"],
        "ms/MiB": sum(p[k] for p in (client, server) for k in ("user_s", "system_s")) * 1000 / size,
        "client RSS MiB": client["peak_rss_bytes"] / MIB,
        "server RSS MiB": server["peak_rss_bytes"] / MIB,
        "lost/MiB": server["lost"] / size,
        "late ACKs/MiB": server["late_acks"] / size,
        "receive errors/MiB": (client["RcvbufErrors"] + server["RcvbufErrors"]) / size,
    }
    if row["scenario"] == "mixed":
        if row["probes"] < 1 or not 0 < row["p50_ns"] <= row["p99_ns"]:
            raise ValueError("missing mixed latency samples")
        data.update(
            {
                "p50 ms": row["p50_ns"] / 1e6,
                "p99 ms": row["p99_ns"] / 1e6,
                "skipped fraction": row["missed"] / (row["probes"] + row["missed"]),
            }
        )
    if any(not math.isfinite(x) or x < 0 for x in data.values()):
        raise ValueError("invalid trial metric")
    return data


def groups(rows, rounds, min_probes):
    if rounds < 7:
        raise ValueError("need at least seven rounds")
    if min_probes < 1:
        raise ValueError("need a positive probe minimum")
    expected = set(range(1, rounds + 1))
    slots = defaultdict(set)
    samples = defaultdict(dict)
    binaries = {}
    environment = None
    for row in rows:
        if "error" in row:
            raise ValueError(f"failed trial: {row['error']}")
        identity = tuple(
            row[k]
            for k in (
                "block_size",
                "seed",
                "bytes",
                "topology",
                "link_mtu",
                "delay_ms",
                "loss_pct",
                "features",
                "tcp_rmem_wmem",
            )
        )
        if environment is None:
            environment = identity
        elif identity != environment:
            raise ValueError("path or trial settings changed")
        n, build, digest = row["round"], row["build"], row["binary_sha256"]
        if build not in BUILDS or not digest or binaries.setdefault(build, digest) != digest:
            raise ValueError("executable identity changed")
        if row["order"] in slots[n]:
            raise ValueError("duplicate trial position")
        slots[n].add(row["order"])
        if row["variant"] == "tcp":
            if build != "baseline" or row["scenario"] != "bulk":
                raise ValueError("unexpected TCP reference")
            key = ("tcp",)
        else:
            if row["variant"] != row["controller"] or row["scenario"] not in ("bulk", "mixed"):
                raise ValueError("wrong controller or scenario")
            if row["scenario"] == "mixed" and row["probes"] < min_probes:
                raise ValueError(
                    f"round {n} {build} has only {row['probes']} probes, need {min_probes}"
                )
            if any(row[p]["actual_mtu"] != row["mtu"] for p in ("client", "server")):
                raise ValueError("payload size changed")
            key = tuple(row[k] for k in ("variant", "scenario", "mtu", "stream_window_kib"))
        if (n, build) in samples[key]:
            raise ValueError("duplicate trial")
        samples[key][n, build] = None if key == ("tcp",) else metrics(row)
    if set(slots) != expected or any(v != set(range(environment[0])) for v in slots.values()):
        raise ValueError("incomplete randomized blocks")
    tcp = samples.pop(("tcp",), None)
    if tcp is not None and set(tcp) != {(n, "baseline") for n in expected}:
        raise ValueError("incomplete TCP reference")
    if set(binaries) != set(BUILDS) or binaries["baseline"] == binaries["candidate"]:
        raise ValueError("need two distinct builds")
    if not samples or any(
        set(v) != {(n, b) for n in expected for b in BUILDS} for v in samples.values()
    ):
        raise ValueError("unmatched workload or round")
    return samples


def compare(rows, rounds=7, tolerance=0, min_probes=1):
    if not 0 <= tolerance < 100:
        raise ValueError("invalid tolerance")
    for key, samples in sorted(groups(rows, rounds, min_probes).items()):
        for metric in samples[1, "baseline"]:
            old, new = ([samples[n, b][metric] for n in range(1, rounds + 1)] for b in BUILDS)
            # A positive value always means worse. Count changes from zero in
            # native units rather than dropping the trial or dividing by zero.
            sign = -1 if metric == "MiB/s" else 1
            changes = [sign * (y - x) for x, y in zip(old, new)]
            relative = all(old)
            costs = [100 * d / x for d, x in zip(changes, old)] if relative else changes
            q1, mid, q3 = quantiles(costs, n=4, method="inclusive")
            new_failure = not any(old) and any(new)
            yield dict(
                case=key,
                metric=metric,
                baseline=median(old),
                candidate=median(new),
                worse=sum(x > 0 for x in changes),
                paired_cost=mid,
                iqr=[q1, q3],
                unit="%" if relative else "absolute",
                regression=new_failure or mid > (tolerance if relative else 0),
            )


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("input", type=argparse.FileType("r"))
    parser.add_argument("--rounds", type=int, default=7)
    parser.add_argument(
        "--min-probes",
        type=int,
        default=1,
        help="Require at least this many completed echo round trips in each mixed trial",
    )
    parser.add_argument("--tolerance-percent", type=float, default=0)
    args = parser.parse_args()
    try:
        report = list(
            compare(
                map(json.loads, args.input), args.rounds, args.tolerance_percent, args.min_probes
            )
        )
    except (KeyError, TypeError, ValueError, ArithmeticError) as e:
        parser.error(f"invalid comparison: {e}")
    for result in report:
        print(json.dumps(result))
    return int(any(r["regression"] for r in report))


if __name__ == "__main__":
    raise SystemExit(main())
