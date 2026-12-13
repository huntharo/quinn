import unittest
from loss_report import analyze


class TraceTests(unittest.TestCase):
    def setUp(self):
        self.row = dict(
            round=1,
            server=dict(
                lost=4,
                late_acks=1,
                events=[
                    "TRACE quinn_proto::loss: declared space=Data largest_acked_packet=11834 packets=[11525, 11526, 11527]",
                    "TRACE quinn_proto::loss: declared space=Initial largest_acked_packet=11834 packets=[11525]",
                    "TRACE quinn_proto::loss: late_ack space=Data pn=11526",
                ],
            ),
            client=dict(
                events=[
                    "TRACE quinn_proto::loss: possible_duplicate space=Data pn=11525 behind=309",
                    "TRACE quinn_proto::loss: possible_duplicate space=Data pn=11526 behind=0",
                ]
            ),
        )

    def test_direction_space_and_duplicates(self):
        counts = analyze(self.row)
        self.assertEqual(
            counts,
            dict(
                round=1,
                declared=4,
                late=1,
                rejected_only=1,
                both=1,
                unmatched=2,
                max_rejected_distance=309,
            ),
        )

    def test_missing_trace_fails_closed(self):
        self.row["server"]["events"].pop()
        with self.assertRaisesRegex(ValueError, "counters"):
            analyze(self.row)
