#!/usr/bin/env python3
"""Check equal-window controller matrix completeness and print per-trial medians."""
import argparse
from collections import defaultdict
import json
from statistics import median

MIB = 1 << 20


def metrics(row):
    size = row["bytes"] / MIB
    client, server = row["client"], row["server"]
    user, system = [(client[k] + server[k]) * 1000 / size for k in ("user_s", "system_s")]
    result = {
        "MiB/s": size * 1e9 / row["wall_ns"],
        "ms/MiB": user + system,
        "user": user,
        "system": system,
        "server lost": server["lost"],
        "client RSS": client["peak_rss_bytes"] / MIB,
        "server RSS": server["peak_rss_bytes"] / MIB,
    }
    if "p99_ns" in row:
        result.update({"p50 ms": row["p50_ns"] / 1e6, "p99 ms": row["p99_ns"] / 1e6,
                       "missed": row["missed"]})
    if "overruns" in row:
        result["overruns"] = row["overruns"]
    return result


def summarize(rows, rounds, controllers, *, variants=False):
    identities = {}
    groups = defaultdict(lambda: defaultdict(dict))
    for row in rows:
        if "error" in row:
            raise ValueError(f"trial failed in round {row['round']}: {row['error']}")
        if row["round"] <= 0:
            continue
        if "case" in row:
            if not row.get("equal_window"):
                raise ValueError("use --controllers for equal-window Linux trials")
            name, case, mtu = row["arm"], row["case"], row["server"]["mtu"]
        else:
            name, case, mtu = row["controller"], row["scenario"], row["mtu"]
        if variants:
            if "variant" not in row:
                raise ValueError("--variants requires transport_matrix.py results")
            name = row["variant"]
            identity = (row.get("binary_sha256"), row["controller"], row.get("connect_udp"),
                        row.get("workers"), row.get("ack_threshold"), row.get("udp_buffer_mib"))
            if identities.setdefault(name, identity) != identity:
                raise ValueError(f"{name} executable or settings changed between trials")
        group = groups[case, mtu, row["bytes"]][name]
        if row["round"] in group:
            raise ValueError(f"duplicate {case} {name} round {row['round']}")
        group[row["round"]] = metrics(row)
    if not groups:
        raise ValueError("no timed trials")
    for (case, mtu, size), by_name in sorted(groups.items()):
        if set(by_name) != set(controllers):
            raise ValueError(f"{case} {mtu} {size} unexpected arms {list(by_name)}")
        for name in controllers:
            samples = by_name[name]
            if set(samples) != set(range(1, rounds + 1)):
                raise ValueError(f"{case} {name} incomplete rounds {list(samples)}")
            values = {
                key: median(sample[key] for sample in samples.values()) for key in samples[1]
            }
            if variants:
                base = by_name[controllers[0]]
                for key, label in [("MiB/s", "speed"), ("ms/MiB", "CPU"), ("p99 ms", "p99")]:
                    if key not in values:
                        continue
                    if any(row[key] == 0 for row in base.values()):
                        raise ValueError(f"{case} zero reference for {key}")
                    values[f"{label} change %"] = median(
                        (sample[key] / base[n][key] - 1) * 100 for n, sample in samples.items()
                    )
                values["CPU wins"] = sum(sample["ms/MiB"] < base[n]["ms/MiB"]
                                         for n, sample in samples.items())
            yield case, mtu, size, name, values


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("input", type=argparse.FileType("r"))
    parser.add_argument("--rounds", type=int, required=True)
    group = parser.add_mutually_exclusive_group()
    group.add_argument("--variants", nargs="+", help="Transport variant names, paired against the first")
    group.add_argument("--controllers", nargs="+", default=["cubic", "legacy", "v1", "v2", "v3"])
    args = parser.parse_args()
    arms = args.variants or args.controllers
    results = list(summarize(map(json.loads, args.input), args.rounds, arms,
                             variants=bool(args.variants)))
    previous = None
    for case, mtu, size, name, values in results:
        if (case, mtu, size) != previous:
            print(f"\n### {case}, {mtu} B, {size / MIB:g} MiB\n")
            print("| Variant |" if args.variants else "| Controller |", " | ".join(values), "|")
            print("| --- |" + " ---: |" * len(values))
            previous = case, mtu, size
        print("|", name, "|", " | ".join(f"{v:.3f}" for v in values.values()), "|")


if __name__ == "__main__":
    main()
