import unittest

from veth_report import compare


def trial(n, build, scenario):
    peer = dict(
        user_s=0.001,
        system_s=0.002,
        peak_rss_bytes=1 << 20,
        actual_mtu=1452,
        lost=0,
        late_acks=0,
        RcvbufErrors=0,
    )
    return dict(
        round=n,
        build=build,
        binary_sha256=build,
        bytes=1 << 20,
        wall_ns=1000000,
        client=peer.copy(),
        server=peer.copy(),
        variant="v1",
        controller="v1",
        scenario=scenario,
        probes=12,
        missed=0,
        p50_ns=1000,
        p99_ns=2000,
        mtu=1452,
        stream_window_kib=8192,
        link_mtu=1500,
        topology="router",
        delay_ms=40,
        features=[],
        tcp_rmem_wmem=[],
        loss_pct=0,
        seed=569,
        block_size=4,
        order=(int(build == "candidate") + 2 * int(scenario == "mixed") + n) % 4,
    )


class ComparisonTests(unittest.TestCase):
    def setUp(self):
        self.rows = [
            trial(n, b, s)
            for n in range(1, 8)
            for b in ("baseline", "candidate")
            for s in ("bulk", "mixed")
        ]
        self.new = [r for r in self.rows if r["build"] == "candidate"]

    def report(self, tolerance=0):
        return {
            (r["case"][1], r["metric"]): r
            for r in compare(reversed(self.rows), tolerance=tolerance)
        }

    def test_equal_is_clean(self):
        self.assertFalse(any(r["regression"] for r in self.report().values()))

    def test_latency_regression_despite_faster_bulk(self):
        for r in self.new:
            r["wall_ns"] //= 2
            r["p99_ns"] *= 2
        report = self.report()
        self.assertEqual(report["bulk", "MiB/s"]["paired_cost"], -100)
        self.assertTrue(report["mixed", "p99 ms"]["regression"])

    def test_paired_cost_differs_from_ratio_of_medians(self):
        for r in self.rows:
            series = [1, 2, 3, 4, 5, 6, 7] if r["build"] == "baseline" else [2, 4, 6, 8, 1, 2, 3]
            r["p99_ns"] = series[r["round"] - 1] * 1000
        change = self.report()["mixed", "p99 ms"]
        self.assertLess(change["candidate"], change["baseline"])
        self.assertEqual(change["paired_cost"], 100)
        self.assertEqual(change["worse"], 4)

    def test_one_new_loss_or_receive_overflow_is_visible(self):
        self.new[0]["server"]["lost"] = 1
        self.new[-1]["client"]["RcvbufErrors"] = 1
        report = self.report(10)
        self.assertTrue(report["bulk", "lost/MiB"]["regression"])
        self.assertTrue(report["mixed", "receive errors/MiB"]["regression"])

    def test_cpu_memory_and_tolerance(self):
        for r in self.new:
            r["server"]["system_s"] += 0.00012
            r["client"]["peak_rss_bytes"] *= 2
        self.assertTrue(self.report()["bulk", "ms/MiB"]["regression"])
        self.assertFalse(self.report(5)["bulk", "ms/MiB"]["regression"])
        self.assertTrue(self.report(5)["bulk", "client RSS MiB"]["regression"])

    def test_reject_missing_entire_cell(self):
        self.rows = [r for r in self.rows if r["scenario"] != "mixed"]
        with self.assertRaisesRegex(ValueError, "incomplete"):
            self.report()

    def test_reject_partial_or_duplicate(self):
        last = self.rows.pop()
        with self.assertRaisesRegex(ValueError, "incomplete"):
            self.report()
        self.rows.extend([last, last])
        with self.assertRaisesRegex(ValueError, "duplicate"):
            self.report()

    def test_reject_changed_inputs(self):
        for field, value in [
            ("seed", 21),
            ("bytes", 300),
            ("delay_ms", 0),
            ("features", ["gro"]),
            ("binary_sha256", "changed"),
            ("mtu", 1280),
            ("controller", "v2"),
            ("stream_window_kib", 0),
            ("scenario", "bulk"),
            ("probes", 0),
            ("wall_ns", float("nan")),
        ]:
            with self.subTest(field=field):
                row = self.rows[-1]
                old = row[field]
                row[field] = value
                with self.assertRaises(ValueError):
                    self.report()
                row[field] = old

    def test_reject_self_comparison(self):
        for row in self.new:
            row["binary_sha256"] = "baseline"
        with self.assertRaisesRegex(ValueError, "distinct"):
            self.report()

    def test_reject_under_sampled_tail(self):
        for row in self.rows:
            if row["scenario"] == "mixed":
                row["probes"] = 100
        self.assertTrue(list(compare(self.rows, min_probes=100)))
        self.new[-1]["probes"] = 99
        with self.assertRaisesRegex(ValueError, "only 99 probes"):
            list(compare(self.rows, min_probes=100))

    def test_reject_insufficient_rounds(self):
        with self.assertRaisesRegex(ValueError, "seven"):
            list(compare(self.rows, rounds=6))

    def test_one_reference_per_block_is_optional(self):
        for row in self.rows:
            row["block_size"] = 5
        for n in range(1, 8):
            ref = trial(n, "baseline", "bulk")
            ref.update(order=4, block_size=5, variant="tcp", mtu=None)
            self.rows.append(ref)
        self.assertFalse(any(r["regression"] for r in self.report().values()))
