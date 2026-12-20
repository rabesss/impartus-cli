"""The CI workflow keeps the required checks and runs Rust the same way everywhere."""

import re
import unittest

from _repo import find_job, read, run_text, rust_toolchain, steps, workflow

REQUIRED_CHECKS = {
    "ci.yml": [
        "Lint",
        "Test",
        "Build",
        "Container permissions",
        "Windows token-cache security",
        "GUI",
    ],
    "security.yml": [
        "Secret Scanning",
        "Rust Security Analysis",
        "Dependency Audit",
    ],
}

CARGO_COMMAND = re.compile(r"(?:\bcargo|\$\(CARGO\))\s+(build|test|clippy|check|run|install|doc)\b[^\n]*")


def cargo_commands(text: str) -> list[str]:
    lines = [line for line in text.splitlines() if "echo" not in line]
    return [m.group(0) for m in CARGO_COMMAND.finditer("\n".join(lines))]


def commands_in(source: str) -> str:
    if source.startswith(".github/workflows/"):
        return "\n".join(run_text(job) for job in workflow(source.rsplit("/", 1)[1])["jobs"].values())
    return read(source)


class CIJobsTest(unittest.TestCase):
    def setUp(self):
        self.ci = workflow("ci.yml")

    def test_required_checks_run_on_every_pull_request_and_main_push(self):
        # Branch protection waits for these names; a filtered or skipped job
        # would leave the check pending and block every merge.
        for source, names in REQUIRED_CHECKS.items():
            wf = workflow(source)
            with self.subTest(workflow=source):
                self.assertEqual(wf["on"]["pull_request"], {"branches": ["main"]})
                self.assertEqual(wf["on"]["push"], {"branches": ["main"]})
                self.assertIn("workflow_dispatch", wf["on"])
            for name in names:
                with self.subTest(workflow=source, check=name):
                    self.assertNotIn("if", find_job(wf, name))

    def test_superseded_pull_request_runs_are_cancelled(self):
        for source in REQUIRED_CHECKS:
            concurrency = workflow(source)["concurrency"]
            with self.subTest(workflow=source):
                self.assertIn("${{ github.ref }}", concurrency["group"])
                self.assertEqual(concurrency["cancel-in-progress"], "${{ github.event_name == 'pull_request' }}")

    def test_default_permissions_are_read_only(self):
        self.assertEqual(self.ci["permissions"], {"contents": "read"})

    def test_lint_runs_fmt_clippy_and_policy_tests(self):
        text = run_text(find_job(self.ci, "Lint"))
        self.assertIn("cargo fmt --all --check", text)
        self.assertIn("cargo clippy --all-targets --workspace --locked -- -D warnings", text)
        self.assertIn("cargo clippy --all-targets --workspace --all-features --locked -- -D warnings", text)
        self.assertIn("--require-hashes", text)
        self.assertIn("unittest discover -s tests/policy", text)

    def test_test_job_covers_both_feature_sets(self):
        text = run_text(find_job(self.ci, "Test"))
        self.assertIn("cargo test --workspace --locked", text)
        self.assertIn("cargo test --workspace --all-features --locked", text)

    def test_windows_job_runs_the_workspace_tests_on_windows(self):
        job = find_job(self.ci, "Windows token-cache security")
        self.assertTrue(job["runs-on"].startswith("windows"))
        text = run_text(job)
        self.assertIn("cargo build --workspace --all-targets --locked", text)
        self.assertIn("--test integration_core", text)
        self.assertIn("library::tests::unsupported_targets_do_not_create_library_state", text)

    def test_gui_job_checks_the_gui_workspace(self):
        job = find_job(self.ci, "GUI")
        gui_steps = [s for s in steps(job) if s.get("working-directory") == "gui"]
        commands = "\n".join(s["run"] for s in gui_steps)
        self.assertIn("cargo fmt --all --check", commands)
        self.assertIn("cargo clippy --all-targets --workspace --locked -- -D warnings", commands)
        self.assertIn("cargo test --workspace --locked", commands)

    def test_build_job_builds_the_shipped_feature_set(self):
        job = find_job(self.ci, "Build")
        self.assertEqual(sorted(job["needs"]), ["lint", "test"])
        self.assertIn("cargo build --release --locked -p impartus-cli --features server", run_text(job))

    def test_container_job_runs_the_smoke_script(self):
        text = run_text(find_job(self.ci, "Container permissions"))
        self.assertIn("docker build", text)
        self.assertIn("scripts/container-smoke.sh impartus:permission-test linux/amd64", text)


class CargoInvocationTest(unittest.TestCase):
    SOURCES = [
        ".github/workflows/ci.yml",
        ".github/workflows/release.yml",
        ".github/workflows/security.yml",
        "Dockerfile",
        "Makefile",
    ]

    def test_cargo_commands_are_locked(self):
        for source in self.SOURCES:
            for command in cargo_commands(commands_in(source)):
                with self.subTest(source=source, command=command):
                    self.assertIn("--locked", command)

    def test_cli_builds_include_the_server_feature(self):
        for source in self.SOURCES:
            for command in cargo_commands(commands_in(source)):
                if re.search(r"\b(build|install)\b.*(-p impartus-cli|crates/impartus-cli)", command):
                    with self.subTest(source=source, command=command):
                        self.assertIn("--features server", command)

    def test_workflows_do_not_compile_tools(self):
        # Building cargo-deny and cargo-audit from source took about five
        # runner-minutes per run; tools come from taiki-e/install-action.
        for source in self.SOURCES[:3]:
            for command in cargo_commands(commands_in(source)):
                with self.subTest(source=source, command=command):
                    self.assertFalse(command.startswith("cargo install"))


class ToolchainPinTest(unittest.TestCase):
    def test_every_cargo_job_installs_the_pinned_toolchain(self):
        for name in ("ci.yml", "release.yml", "security.yml"):
            wf = workflow(name)
            for job_id, job in wf["jobs"].items():
                text = run_text(job)
                if not cargo_commands(text) and "cargo fmt" not in text:
                    continue
                with self.subTest(workflow=name, job=job_id):
                    self.assertIn('rustup toolchain install "$RUST_TOOLCHAIN"', text)
                    self.assertIn('echo "RUSTUP_TOOLCHAIN=$RUST_TOOLCHAIN" >> "$GITHUB_ENV"', text)
                    self.assertNotIn("rustup default", text)

    def test_release_and_ci_pin_the_same_toolchain(self):
        release = workflow("release.yml")["jobs"]["build-release"]["env"]["RUST_TOOLCHAIN"]
        self.assertEqual(str(release), rust_toolchain())
        security = workflow("security.yml")["env"]["RUST_TOOLCHAIN"]
        self.assertEqual(str(security), rust_toolchain())

    def test_toolchain_is_an_exact_version(self):
        self.assertRegex(rust_toolchain(), r"^\d+\.\d+\.\d+$")


if __name__ == "__main__":
    unittest.main()
