#!/usr/bin/env python3
"""Join one transfer's server loss declarations to client arrivals and late ACKs."""

import argparse
import json
import re


def numbers(line):
    space = re.search(r"\bspace=(\w+)", line)[1]
    if " declared " in line:
        return {(space, n) for n in json.loads(line.partition("packets=")[2])}
    return {(space, int(re.search(r"\bpn=(\d+)", line)[1]))}


def analyze(row):
    # A packet number is unique only within one direction, space and connection.
    server = row["server"]
    declared, late, rejected = set(), set(), set()
    distance = 0
    for line in server["events"]:
        if " declared " in line:
            declared.update(numbers(line))
        elif " late_ack " in line:
            late.update(numbers(line))
    for line in row["client"]["events"]:
        if " possible_duplicate " in line:
            rejected.update(numbers(line))
            distance = max(distance, int(re.search(r"\bbehind=(\d+)", line)[1]))
    if len(declared) != server["lost"] or len(late) != server["late_acks"] or not late <= declared:
        raise ValueError("trace does not match the sender's loss counters")
    # A duplicated packet can have both an accepted and a rejected copy.
    return dict(
        round=row["round"],
        declared=len(declared),
        late=len(late),
        rejected_only=len((rejected & declared) - late),
        both=len(rejected & late),
        unmatched=len(declared - rejected - late),
        max_rejected_distance=distance,
    )


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("input", type=argparse.FileType("r"))
    args = parser.parse_args()
    for row in map(json.loads, args.input):
        if row["variant"] != "tcp":
            print(json.dumps(analyze(row)))
