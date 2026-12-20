"""Pins and credentials for every GitHub Actions workflow."""

import re
import unittest

from _repo import WORKFLOWS, checkout_steps, load_yaml_text, steps, workflow, workflow_paths

SHA_PIN = re.compile(r"^[^@\s]+@[0-9a-f]{40}$")
PULLFROG = re.compile(r"^pullfrog/pullfrog(/[^@]*)?@", re.IGNORECASE)
# Vendor review bots that are meant to follow their default branch.
FLOATING_ALLOWED: set[str] = set()


def collect_uses(node, found):
    if isinstance(node, dict):
        for key, value in node.items():
            if key == "uses" and isinstance(value, str):
                found.append(value.strip())
            else:
                collect_uses(value, found)
    elif isinstance(node, list):
        for item in node:
            collect_uses(item, found)
    return found


def unsupported_action_refs(text: str) -> list[str]:
    problems = []
    for ref in collect_uses(load_yaml_text(text), []):
        if ref.startswith("./") or ref.lower() in FLOATING_ALLOWED:
            continue
        if PULLFROG.match(ref):
            if not ref.lower().endswith("@v0"):
                problems.append(f"{ref}: Pullfrog must track the recommended v0 major")
            continue
        if ref.startswith("docker://"):
            if "@sha256:" not in ref:
                problems.append(f"{ref}: docker actions need a digest")
            continue
        if not SHA_PIN.match(ref):
            problems.append(f"{ref}: pin third-party actions to a full commit SHA")
    return problems


class WorkflowPinningTest(unittest.TestCase):
    def test_workflow_set_is_not_empty(self):
        self.assertTrue(workflow_paths(), "no workflow files found")

    def test_actions_use_immutable_pins(self):
        for path in workflow_paths():
            text = path.read_text(encoding="utf-8")
            with self.subTest(workflow=path.name):
                self.assertEqual(unsupported_action_refs(text), [])

    def test_sha_pins_carry_a_version_comment(self):
        for path in workflow_paths():
            for number, line in enumerate(path.read_text(encoding="utf-8").splitlines(), 1):
                match = re.search(r"uses:\s*['\"]?([^'\"\s#]+@[0-9a-f]{40})", line)
                if match:
                    with self.subTest(workflow=path.name, line=number):
                        self.assertRegex(line, r"#\s*v\d", "add the tag the SHA points to")

    def test_pullfrog_checker_rejects_floating_refs(self):
        cases = {
            "steps:\n  - uses: pullfrog/pullfrog@v0\n": False,
            "steps:\n  - uses: Pullfrog/Pullfrog/sub@v0\n": False,
            "steps:\n  - uses: pullfrog/pullfrog@main\n": True,
            "steps:\n  - uses: pullfrog/pullfrog@v1\n": True,
            "steps:\n  - uses: >-\n      pullfrog/pullfrog@main\n": True,
            "env:\n  A: &ref pullfrog/pullfrog@main\nsteps:\n  - uses: *ref\n": True,
            "steps: [{uses: pullfrog/pullfrog@main}]\n": True,
            "steps:\n  - uses: actions/checkout@v7\n": True,
            "steps:\n  - uses: actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1\n": False,
        }
        for text, unsupported in cases.items():
            with self.subTest(text=text):
                self.assertEqual(bool(unsupported_action_refs(text)), unsupported)


def workflow_jobs():
    for path in sorted(WORKFLOWS.glob("*.yml")):
        for job_id, job in workflow(path.name)["jobs"].items():
            yield path.name, job_id, job


class CheckoutCredentialsTest(unittest.TestCase):
    # The Droid tag workflow is kept as the vendor ships it.
    KEEPS_CREDENTIALS = {"droid.yml"}

    def test_checkouts_drop_credentials(self):
        for name, job_id, job in workflow_jobs():
            if name in self.KEEPS_CREDENTIALS:
                continue
            for step in checkout_steps(job):
                with self.subTest(workflow=name, job=job_id):
                    self.assertIs((step.get("with") or {}).get("persist-credentials"), False)

    def test_release_please_runs_without_a_checkout(self):
        # The action works through the API; a checkout would only add a token on disk.
        self.assertEqual(checkout_steps(workflow("release.yml")["jobs"]["release-please"]), [])

    def test_no_go_or_bun_toolchains_remain(self):
        for path in workflow_paths():
            text = path.read_text(encoding="utf-8")
            with self.subTest(workflow=path.name):
                self.assertNotIn("actions/setup-go", text)
                self.assertNotIn("oven-sh/setup-bun", text)
                self.assertNotIn("go-version-file", text)


class WorkflowInventoryTest(unittest.TestCase):
    # Adding or restoring a workflow is a deliberate change: update this set
    # in the same PR so stale automation cannot drift back in.
    EXPECTED = {
        "ci.yml",
        "droid-review.yml",
        "droid.yml",
        "labels.yml",
        "lint-pr.yml",
        "packages.yml",
        "pullfrog.yml",
        "release.yml",
        "security.yml",
        "sync-dependabot-factory-key.yml",
    }

    def test_only_known_workflows_exist(self):
        self.assertEqual({path.name for path in workflow_paths()}, self.EXPECTED)

    def test_release_runs_only_where_its_jobs_can_run(self):
        # Every release job is gated on main or a manual dispatch, so a PR
        # trigger would only add an all-skipped run.
        self.assertEqual(set(workflow("release.yml")["on"]), {"push", "workflow_dispatch"})

    def test_pr_title_scopes_name_the_rust_workspace(self):
        scopes = workflow("lint-pr.yml")["jobs"]["semantic-pr"]["steps"][0]["with"]["scopes"].split()
        for scope in ("cli", "core", "gui"):
            self.assertIn(scope, scopes)
        self.assertNotIn("api", scopes)

    def test_no_workflow_uses_pull_request_target(self):
        # The repository's Actions policy refuses pull_request_target, so such
        # a workflow fails at startup on every PR instead of running.
        for path in workflow_paths():
            self.assertNotIn("pull_request_target", workflow(path.name)["on"], path.name)


class TokenPermissionsTest(unittest.TestCase):
    def test_every_job_declares_its_token_permissions(self):
        # Without a permissions block a job gets the repository default token.
        for name, job_id, job in workflow_jobs():
            with self.subTest(workflow=name, job=job_id):
                self.assertTrue("permissions" in job or "permissions" in workflow(name))


class ToolInstallTest(unittest.TestCase):
    def test_installed_tools_are_pinned_and_checksummed(self):
        found = 0
        for name, job_id, job in workflow_jobs():
            for step in steps(job):
                if not str(step.get("uses", "")).startswith("taiki-e/install-action@"):
                    continue
                found += 1
                options = step["with"]
                with self.subTest(workflow=name, job=job_id):
                    for tool in re.split(r"[\s,]+", options["tool"].strip()):
                        self.assertRegex(tool, r"^[a-z0-9-]+@\d+\.\d+\.\d+$")
                    # No silent fallback to cargo-binstall or a source build.
                    self.assertEqual(options.get("fallback"), "none")
                    self.assertNotIn("checksum", options)
        self.assertGreater(found, 0)


if __name__ == "__main__":
    unittest.main()


class LabelSyncTest(unittest.TestCase):
    def test_label_sync_never_deletes_labels(self):
        # Labels still on old issues (and ones automation adds) must survive a
        # sync even when .github/labels.yml does not list them.
        (sync,) = [
            step for step in workflow("labels.yml")["jobs"]["sync-labels"]["steps"]
            if "ghaction-github-labeler" in step.get("uses", "")
        ]
        self.assertIs(sync["with"]["skip-delete"], True)

    def test_label_sync_reads_its_config_through_the_api(self):
        # Labeler v7 ignores `yaml-file` and reads `files` through the API at
        # the event's commit, so the job needs `contents: read` and no checkout.
        job = workflow("labels.yml")["jobs"]["sync-labels"]
        (sync,) = [step for step in steps(job) if "ghaction-github-labeler" in step.get("uses", "")]
        self.assertEqual(sync["with"]["files"], ".github/labels.yml")
        self.assertNotIn("yaml-file", sync["with"])
        self.assertEqual(checkout_steps(job), [])
        permissions = job.get("permissions", workflow("labels.yml")["permissions"])
        self.assertEqual(permissions, {"contents": "read", "issues": "write"})
