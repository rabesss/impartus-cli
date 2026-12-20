"""Public issue forms and contributor metadata."""

import unittest
from pathlib import PurePosixPath

from _repo import load_yaml_text, read, tracked_files

RELEASE_PLEASE_LABELS = {"autorelease: pending", "autorelease: tagged"}


class ContributorFilesTest(unittest.TestCase):
    def test_forms_cover_both_clients_and_require_redaction(self):
        labels = {item["name"] for item in load_yaml_text(read(".github/labels.yml"))}
        for kind in ("bug_report", "feature_request"):
            with self.subTest(form=kind):
                form = load_yaml_text(read(f".github/ISSUE_TEMPLATE/{kind}.yml"))
                self.assertLessEqual(set(form["labels"]), labels)
                fields = {f["id"]: f for f in form["body"] if "id" in f}
                component = fields["component"]
                self.assertTrue(component["validations"]["required"])
                self.assertLessEqual({"Rust CLI", "Rune GUI"}, set(component["attributes"]["options"]))
                if kind == "bug_report":
                    self.assertFalse({"config", "logs"} & fields.keys())
                    options = fields["checklist"]["attributes"]["options"]
                    self.assertTrue(any(o.get("required") and "tokens" in o["label"] for o in options))

    def test_templates_no_longer_suggest_the_retired_job_api(self):
        for path in (
            ".github/ISSUE_TEMPLATE/bug_report.yml",
            ".github/ISSUE_TEMPLATE/feature_request.yml",
            ".github/pull_request_template.md",
        ):
            with self.subTest(path=path):
                self.assertNotRegex(read(path), r"(?i)/api/v1/|job store|api server endpoints|opentui")

    def test_label_sync_keeps_every_label_automation_applies(self):
        names = [item["name"] for item in load_yaml_text(read(".github/labels.yml"))]
        self.assertEqual(len(names), len(set(names)))
        applied = set(RELEASE_PLEASE_LABELS)
        for update in load_yaml_text(read(".github/dependabot.yml"))["updates"]:
            applied.update(update.get("labels", []))
        for kind in ("bug_report", "feature_request"):
            applied.update(load_yaml_text(read(f".github/ISSUE_TEMPLATE/{kind}.yml"))["labels"])
        self.assertLessEqual(applied, set(names))

    def test_dependabot_covers_each_workspace_with_current_options(self):
        updates = load_yaml_text(read(".github/dependabot.yml"))["updates"]
        by_ecosystem = {}
        for update in updates:
            with self.subTest(ecosystem=update["package-ecosystem"]):
                self.assertNotIn("reviewers", update, "Dependabot retired reviewers; use CODEOWNERS")
            dirs = update.get("directories") or [update["directory"]]
            by_ecosystem.setdefault(update["package-ecosystem"], set()).update(dirs)
        self.assertEqual(set(by_ecosystem), {"cargo", "docker", "github-actions"})
        lockfiles = [p for p in tracked_files() if PurePosixPath(p).name == "Cargo.lock"]
        workspaces = {"/" + str(PurePosixPath(p).parent).strip(".") for p in lockfiles}
        self.assertEqual(by_ecosystem["cargo"], workspaces)
        for directory in by_ecosystem["docker"]:
            with self.subTest(docker=directory):
                self.assertIn(f"{directory.strip('/')}/Dockerfile".lstrip("/"), tracked_files())

    def test_default_owner_covers_the_repo_without_duplicate_rules(self):
        rules = [line.split() for line in read(".github/CODEOWNERS").splitlines()
                 if line.strip() and not line.lstrip().startswith("#")]
        self.assertTrue(rules)
        self.assertEqual(rules[0], ["*", "@rabesss"])
        self.assertNotIn(rules[0][1:], [rule[1:] for rule in rules[1:]])
