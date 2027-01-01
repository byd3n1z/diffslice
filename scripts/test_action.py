"""Simulate every API response. No network, credentials or GitHub checkout required."""
from pathlib import Path
import os
import subprocess
import tempfile
import unittest
from unittest.mock import patch

import pr_action as action


class ActionTest(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.file = Path(tmp.name) / "body"
        self.file.write_text(action.MARKER + "\nSource revision `abc`\n", encoding="utf-8")
        env = patch.dict(os.environ, {"GITHUB_REPOSITORY":"org/test","GITHUB_EVENT_NAME":"pull_request",
                        "COMMENT_PATH":str(self.file), "NO_VERIFY":"false","VERIFY_CMD":"DS_TEST_MARKER",
                        "RUNNER_TEMP":tmp.name,"MAX_LOC":"1","MAX_SLICES":"2","SPLIT_NEW_FILES":"false"})
        env.start()
        self.addCleanup(env.stop)
        self.pr = {"head":{"sha":"abc","repo":{"full_name":"org/test"}},"base":{"sha":"xyz"},"number":3}

    @patch("pr_action.api")
    @patch("pr_action.git_commit", side_effect=lambda x: x)
    def test_fork(self, _, api):
        self.pr["head"]["repo"] = None
        args = action.plan_args(self.pr)
        self.assertIn("--no-verify", args)
        self.assertIn("--base-owners", args)
        self.assertNotIn("DS_TEST_MARKER", args)
        action.comment(self.pr)
        api.assert_not_called()

    @patch("pr_action.api")
    def test_denial_and_stale_head(self, api):
        for exc in [subprocess.CalledProcessError(1, "gh", stderr=b"403"), subprocess.TimeoutExpired("gh", 10)]:
            api.side_effect = exc
            action.comment(self.pr)
            api.assert_called_once()
            api.reset_mock()
        api.side_effect = [[[]], {"head":{"sha":"new"}}]
        action.comment(self.pr)
        self.assertEqual(api.call_count, 2)

    @patch("pr_action.api")
    def test_pagination_and_bot_ownership(self, api):
        human = {"id":4,"body":action.MARKER,"user":{"login":"other"}}
        ours = {"id":5,"body":action.MARKER,"user":{"login":"github-actions[bot]"}}
        api.side_effect = [[[human]], self.pr, {}, [[human],[ours]], self.pr, {}]
        action.comment(self.pr)
        action.comment(self.pr)
        self.assertIn("POST",api.call_args_list[2].args)
        self.assertIn("PATCH",api.call_args_list[5].args)
        self.assertIn("repos/org/test/issues/comments/5",api.call_args_list[5].args)


if __name__ == "__main__":
    unittest.main()
