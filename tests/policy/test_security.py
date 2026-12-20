"""The Security workflow scans every lockfile with pinned, prebuilt tools."""

import re
import unittest

from _repo import find_job, read, run_text, steps, tracked_files, workflow

SCANNERS = {"Secret Scanning", "Rust Security Analysis", "Dependency Audit"}


def installed_tools(job: dict) -> list[str]:
    tools = []
    for step in steps(job):
        if str(step.get("uses", "")).startswith("taiki-e/install-action@"):
            tools += re.split(r"[\s,]+", step["with"]["tool"].strip())
    return tools


class SecurityWorkflowTest(unittest.TestCase):
    def setUp(self):
        self.security = workflow("security.yml")

    def test_jobs_are_exactly_the_required_scanners(self):
        # Each job is a required check. A Trivy filesystem scan duplicated
        # gitleaks and cargo-audit without failing, and a summary job only
        # restated the job results; neither should come back.
        self.assertEqual({job.get("name") for job in self.security["jobs"].values()}, SCANNERS)

    def test_default_permissions_are_read_only(self):
        self.assertEqual(self.security["permissions"], {"contents": "read"})
        secret = find_job(self.security, "Secret Scanning")
        self.assertEqual(secret["permissions"], {"contents": "read", "pull-requests": "write"})

    def test_secret_scanning_reads_full_history(self):
        job = find_job(self.security, "Secret Scanning")
        checkout = steps(job)[0]
        self.assertEqual(checkout["with"]["fetch-depth"], 0)
        self.assertTrue(any(str(s.get("uses", "")).startswith("gitleaks/gitleaks-action@") for s in steps(job)))

    def test_results_stay_in_job_logs(self):
        # gitleaks uploads its own SARIF; cargo-deny and cargo-audit print to the log.
        for job in self.security["jobs"].values():
            for step in steps(job):
                with self.subTest(job=job.get("name"), step=step.get("name")):
                    self.assertFalse(str(step.get("uses", "")).startswith("actions/upload-artifact@"))

    def test_scanners_are_prebuilt_at_pinned_versions(self):
        self.assertEqual(installed_tools(find_job(self.security, "Rust Security Analysis")), ["cargo-deny@0.22.3"])
        self.assertEqual(installed_tools(find_job(self.security, "Dependency Audit")), ["cargo-audit@0.23.0"])
        for job in self.security["jobs"].values():
            with self.subTest(job=job.get("name")):
                self.assertNotIn("cargo install", run_text(job))

    def test_dependency_audit_covers_every_lockfile(self):
        text = run_text(find_job(self.security, "Dependency Audit"))
        lockfiles = [p for p in tracked_files() if p.endswith("Cargo.lock")]
        self.assertTrue(lockfiles)
        for lockfile in lockfiles:
            with self.subTest(lockfile=lockfile):
                self.assertRegex(text, rf"(?m)^cargo audit --file {re.escape(lockfile)}$")

    def test_later_audits_run_after_an_earlier_failure(self):
        audit_steps = [s for s in steps(find_job(self.security, "Dependency Audit")) if "cargo audit" in s.get("run", "")]
        self.assertGreater(len(audit_steps), 1)
        for step in audit_steps[1:]:
            with self.subTest(step=step.get("name")):
                self.assertEqual(step.get("if"), "${{ !cancelled() }}")

    def test_cargo_deny_checks_sources_and_bans(self):
        job = find_job(self.security, "Rust Security Analysis")
        self.assertEqual({step.get("working-directory", ".") for step in steps(job)
                          if step.get("run") == "cargo deny --locked check bans sources"}, {".", "gui"})
        gui = read("gui/deny.toml")
        self.assertIn('unknown-git = "deny"', gui)
        self.assertIn('required-git-spec = "rev"', gui)
        self.assertIn('allow-git = ["https://github.com/anomalyco/rune.git"]', gui)
        text = run_text(find_job(self.security, "Rust Security Analysis"))
        self.assertIn("cargo deny --locked check bans sources", text)
        deny = read("deny.toml")
        self.assertRegex(deny, r'(?m)^unknown-registry = "deny"$')
        self.assertRegex(deny, r'(?m)^unknown-git = "deny"$')
        self.assertRegex(deny, r'(?m)^wildcards = "deny"$')


if __name__ == "__main__":
    unittest.main()
