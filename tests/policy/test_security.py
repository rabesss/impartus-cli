"""The Security workflow scans every lockfile and reports every scanner."""

import re
import unittest

from _repo import find_job, read, run_text, steps, tracked_files, workflow


class SecurityWorkflowTest(unittest.TestCase):
    def setUp(self):
        self.security = workflow("security.yml")

    def test_scanner_jobs_exist(self):
        for name in (
            "Secret Scanning",
            "Rust Security Analysis",
            "Vulnerability Scanning",
            "Dependency Audit",
            "Security Report Summary",
        ):
            with self.subTest(job=name):
                find_job(self.security, name)

    def test_dependency_audit_covers_every_lockfile(self):
        text = run_text(find_job(self.security, "Dependency Audit"))
        lockfiles = [p for p in tracked_files() if p.endswith("Cargo.lock")]
        self.assertTrue(lockfiles)
        for lockfile in lockfiles:
            with self.subTest(lockfile=lockfile):
                self.assertRegex(
                    text,
                    rf"bash scripts/run-logged.sh \S+ cargo audit --file {re.escape(lockfile)}\b",
                )

    def test_later_audits_run_after_an_earlier_failure(self):
        audit_steps = [s for s in steps(find_job(self.security, "Dependency Audit")) if "cargo audit" in s.get("run", "")]
        for step in audit_steps[1:]:
            with self.subTest(step=step.get("name")):
                self.assertEqual(step.get("if"), "${{ !cancelled() }}")

    def test_cargo_deny_checks_sources_and_bans(self):
        text = run_text(find_job(self.security, "Rust Security Analysis"))
        self.assertIn("cargo deny --locked check bans sources", text)
        deny = read("deny.toml")
        self.assertRegex(deny, r'(?m)^unknown-registry = "deny"$')
        self.assertRegex(deny, r'(?m)^unknown-git = "deny"$')
        self.assertRegex(deny, r'(?m)^wildcards = "deny"$')

    def test_report_downloads_every_uploaded_artifact(self):
        uploaded = set()
        for job_id, job in self.security["jobs"].items():
            for step in steps(job):
                if str(step.get("uses", "")).startswith("actions/upload-artifact@"):
                    uploaded.add(step["with"]["name"])
        report = find_job(self.security, "Security Report Summary")
        downloaded = {
            s["with"]["name"]
            for s in steps(report)
            if str(s.get("uses", "")).startswith("actions/download-artifact@")
        }
        self.assertEqual(uploaded, downloaded)
        for step in steps(report):
            if str(step.get("uses", "")).startswith("actions/download-artifact@"):
                with self.subTest(artifact=step["with"]["name"]):
                    self.assertIs(step.get("continue-on-error"), True)

    def test_report_waits_for_every_scanner(self):
        report_id = next(k for k, j in self.security["jobs"].items() if j.get("name") == "Security Report Summary")
        report = self.security["jobs"][report_id]
        scanners = set(self.security["jobs"]) - {report_id}
        self.assertEqual(set(report["needs"]), scanners)
        self.assertEqual(report["if"], "always()")

    def test_report_only_calls_a_logged_tool_clean_on_success(self):
        text = run_text(find_job(self.security, "Security Report Summary"))
        self.assertIn('elif [ "$job_result" = "success" ]; then', text)
        self.assertIn("cargo-audit-root.txt cargo-audit-gui.txt", text)


if __name__ == "__main__":
    unittest.main()
