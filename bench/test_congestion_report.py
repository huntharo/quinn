"""Regression tests for paired transport variant reports."""
import unittest

from congestion_report import summarize


def trial(variant, number, user):
    peer = dict(user_s=user / 2000, system_s=0, lost=0, peak_rss_bytes=0)
    return dict(round=number, controller="v1", variant=variant, scenario="mixed",
                mtu=1452, bytes=1 << 20, wall_ns=10**9, client=peer, server=peer,
                p50_ns=20, p99_ns=30, missed=0)


class VariantReport(unittest.TestCase):
    def setUp(self):
        self.rows = [trial("a", 1, 1), trial("b", 2, 3),
                     trial("a", 2, 2), trial("b", 1, 2)]

    def report(self):
        return list(summarize(self.rows, 2, ["a", "b"], variants=True))

    def test_paired_by_round_across_shuffle(self):
        first, second = self.report()
        self.assertEqual(first[3], "a")
        self.assertEqual(second[3], "b")
        self.assertEqual(second[4]["CPU change %"], 75)
        self.assertEqual(second[4]["CPU wins"], 0)

    def test_missing_round(self):
        self.rows.pop()
        with self.assertRaisesRegex(ValueError, "incomplete"):
            self.report()

    def test_duplicate_round(self):
        self.rows.append(self.rows[0])
        with self.assertRaisesRegex(ValueError, "duplicate"):
            self.report()

    def test_changed_executable_within_arm(self):
        self.rows[0]["binary_sha256"] = "old"
        self.rows[2]["binary_sha256"] = "new"
        with self.assertRaisesRegex(ValueError, "changed"):
            self.report()

    def test_controller_report_remains_available(self):
        result, = summarize([self.rows[0], self.rows[2]], 2, ["v1"])
        self.assertEqual(result[3], "v1")
        self.assertNotIn("CPU change %", result[4])


if __name__ == "__main__":
    unittest.main()
