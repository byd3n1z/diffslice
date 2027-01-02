"""Exercise the Marketplace summary without network or credentials."""
import os
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch

import pr_action as action


def pull(number, head, base, *, fork=False):
    repo = "someone/test" if fork else "team/test"
    return {"number": number, "draft": number == 2,
            "head": {"ref": head, "repo": {"full_name": repo}, "sha": f"{number:040x}"},
            "base": {"ref": base, "sha": "a" * 40}}


@patch.dict(os.environ, {"GITHUB_REPOSITORY": "team/test", "GITHUB_EVENT_NAME": "pull_request",
                         "STACK_PREFIX": "slice/pay"})
class DashboardTest(unittest.TestCase):
    def setUp(self):
        self.first = pull(1, "slice/pay/a", "main")
        self.middle = pull(2, "slice/pay/b", "slice/pay/a")
        self.last = pull(3, "slice/pay/c", "slice/pay/b")

    def test_fork_and_prefix_isolation(self):
        items = [self.last, pull(4, "slice/pay/a", "main", fork=True),
                 pull(5, "slice/payment/d", "slice/pay/a"), self.first, self.middle]
        result = action.stack_table(self.middle, "slice/pay/", items)
        self.assertIn("| #2 (here) | #1 | Draft", result)
        self.assertIn("| #3 | #2 | Open", result)
        self.assertNotIn("#4", result)
        self.assertNotIn("#5", result)
        self.assertNotIn("slice/", result)

    def test_ambiguity_and_cycles(self):
        items = [self.first, self.middle]
        self.assertIn("Multiple", action.stack_table(self.first, "slice/pay", items + [self.middle]))
        self.assertIn("Multiple", action.stack_table(self.middle, "slice/pay", items + [
            pull(6, "slice/pay/x", "slice/pay/a")]))
        self.first["base"]["ref"] = "slice/pay/b"
        self.assertIn("Cycle", action.stack_table(self.first, "slice/pay", items))

    @patch("pr_action.api")
    def test_no_remote_lookup_for_forks(self, api):
        action.dashboard(pull(1, "slice/pay/a", "main", fork=True))
        action.dashboard(pull(1, "slice/payment/a", "main"))
        api.assert_not_called()

    @patch("pr_action.api")
    def test_stale_then_paginated_dashboard(self, api):
        with tempfile.TemporaryDirectory() as folder:
            root = Path(folder)
            plan, output, summary = [root / key for key in ("plan", "output", "summary")]
            footer = "\n\nSource revision `" + self.middle["head"]["sha"] + "`\n"
            original = action.MARKER + "\nPlan" + footer
            plan.write_text(original, encoding="utf-8")
            with patch.dict(os.environ, {"COMMENT_PATH": str(plan), "RUNNER_TEMP": folder,
                                         "GITHUB_OUTPUT": str(output), "GITHUB_STEP_SUMMARY": str(summary)}):
                stale = pull(2, "slice/pay/b", "slice/pay/a")
                stale["base"]["sha"] = "b" * 40
                api.return_value = [[stale]]
                action.dashboard(self.middle)
                self.assertFalse(output.exists())
                api.return_value = [[self.first], [self.last, self.middle]]
                action.dashboard(self.middle)
            report = Path(output.read_text(encoding="utf-8").strip().split("=", 1)[1])
            text = report.read_text(encoding="utf-8")
            self.assertTrue(text.startswith(action.MARKER) and text.endswith(footer))
            self.assertIn("#2 (here)", summary.read_text(encoding="utf-8"))
            self.assertEqual(plan.read_text(encoding="utf-8"), original)
