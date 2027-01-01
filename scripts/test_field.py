"""Regression cases for the measurement protocol, without running external projects."""
from pathlib import Path
from unittest.mock import patch
import json
import unittest

import field_bench


class FieldHarness(unittest.TestCase):
    def setUp(self):
        self.evidence = {"tree_sha": "a", "index": 1, "checks": ["rust"],
                         "result": "clean", "coverage": "full"}
        self.report = {
            "lossless_verified": True, "oracle_runs": 1, "oracle_cache_hits": 0,
            "slices": [{"index": 1, "tree_sha": "a", "added_lines": 2, "removed_lines": 3}],
            "evidence": [self.evidence],
        }

    def sample(self, profile="off", target="a"):
        plan = {"report": self.report, "total_files": 1, "total_units": 1, "graph_edges": 0}
        with patch.object(field_bench, "run", return_value=json.dumps(plan)):
            return field_bench.sample("ds", Path.cwd(), field_bench.CORPUS["diffslice"], profile, target)

    def test_stale_or_missing_evidence(self):
        self.assertEqual(self.sample()["verified"], 1)
        self.evidence["tree_sha"] = "stale"
        with self.assertRaises(ValueError):
            self.sample()
        self.evidence["tree_sha"] = "a"
        self.evidence["checks"] = []
        with self.assertRaises(ValueError):
            self.sample()
        self.report["evidence"] = []
        self.assertEqual(self.sample("static")["verified"], 0)

    def test_effective_tree_mismatch(self):
        with self.assertRaises(ValueError):
            self.sample(target="b")
        self.report["lossless_verified"] = False
        with self.assertRaises(ValueError):
            self.sample()

    def test_only_full_commit_ids(self):
        for entry in field_bench.CORPUS.values():
            for field in ("base", "head"):
                self.assertRegex(entry[field], "^[a-f0-9]{40}$")
