#!/usr/bin/env python3
"""Tests of scripts/query_equiv.py: how a difference is classed."""
import sys
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import query_equiv as qe  # noqa: E402

P = ("a.bmb", 3, 5, 3, 9)
Q = ("a.bmb", 7, 1, 7, 4)


class Compare(unittest.TestCase):
    def kinds(self, narrow, whole):
        return [(r["line"], r["kind"]) for r in qe.compare("a", narrow, whole)]

    def test_same(self):
        self.assertEqual(self.kinds({P: ["E0802"]}, {P: ["E0802"]}), [])

    def test_whole_refutes_what_narrowed_proves(self):
        self.assertEqual(self.kinds({}, {P: ["E0802"]}), [(3, "refuted")])

    def test_whole_undecided_is_not_a_refutation(self):
        self.assertEqual(self.kinds({}, {P: ["E0811:E0802"]}), [(3, "other")])
        self.assertEqual(self.kinds({}, {P: ["E0812"]}), [(3, "other")])

    def test_narrowed_fails_alone(self):
        # Proved whole from facts of an input the obligation does not read.
        self.assertEqual(self.kinds({P: ["E0802"]}, {}), [(3, "other")])

    def test_narrowed_undecided_whole_refutes(self):
        # A model of the whole query is a model of the narrowed one.
        self.assertEqual(self.kinds({P: ["E0811:E0802"]}, {P: ["E0802"]}), [(3, "other")])

    def test_each_place(self):
        self.assertEqual(self.kinds({P: ["E0802"]}, {P: ["E0802"], Q: ["E0801"]}), [(7, "refuted")])

    def test_groups(self):
        self.assertEqual(qe.DEFAULT, ["corpus", "seeds", "lib"])
        self.assertNotIn("fuzz", qe.RECORDED)


if __name__ == "__main__":
    unittest.main()
