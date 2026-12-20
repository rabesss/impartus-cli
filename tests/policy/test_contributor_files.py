"""Public issue forms and contributor metadata."""

import unittest

from _repo import load_yaml_text, read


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

    def test_default_owner_covers_the_repo_without_duplicate_rules(self):
        rules = [line.split() for line in read(".github/CODEOWNERS").splitlines()
                 if line.strip() and not line.lstrip().startswith("#")]
        self.assertTrue(rules)
        self.assertEqual(rules[0], ["*", "@rabesss"])
        self.assertNotIn(rules[0][1:], [rule[1:] for rule in rules[1:]])
