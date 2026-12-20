"""The local guards must run against staged changes."""

import tomllib
import unittest

from _repo import load_yaml_text, read


class LocalHooksTest(unittest.TestCase):
    def hooks(self, project):
        repos = load_yaml_text(read(".pre-commit-config.yaml"))["repos"]
        repo = next(r for r in repos if r["repo"] == f"https://github.com/{project}")
        return {h["id"]: h for h in repo["hooks"]}

    def test_size_guard_covers_modified_and_added_files(self):
        hooks = self.hooks("pre-commit/pre-commit-hooks")
        self.assertNotIn("check-file-size", hooks)
        args = hooks["check-added-large-files"]["args"]
        self.assertIn("--maxkb=500", args)
        self.assertIn("--enforce-all", args)

    def test_secret_guard_uses_the_upstream_staged_redacted_entry(self):
        hook = self.hooks("gitleaks/gitleaks")["gitleaks"]
        self.assertNotIn("entry", hook)
        self.assertEqual(hook["args"], ["--config=.gitleaks.toml"])
        self.assertIs(tomllib.loads(read(".gitleaks.toml"))["extend"]["useDefault"], True)
