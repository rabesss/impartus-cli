"""Release-please, release binaries and container packages."""

import json
import os
import re
import subprocess
import unittest

from _repo import ROOT, find_job, read, run_text, steps, workflow

TAG_PATTERN = r"^impartus-cli-v[0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z.-]+)?$"


class ReleasePleaseTest(unittest.TestCase):
    def test_version_file_matches_the_manifest(self):
        manifest = json.loads(read(".release-please-manifest.json"))
        self.assertEqual(read("version.txt").strip(), manifest["."])
        self.assertIn("COPY version.txt ./", read("Dockerfile"))

    def test_config_uses_the_simple_strategy_without_stale_files(self):
        config = json.loads(read("release-please-config.json"))
        self.assertEqual(config["release-type"], "simple")
        for package in config["packages"].values():
            for extra in package.get("extra-files", []):
                path = extra["path"] if isinstance(extra, dict) else extra
                with self.subTest(path=path):
                    self.assertTrue((ROOT / path).is_file(), f"{path} does not exist")


class ReleaseBinariesTest(unittest.TestCase):
    def setUp(self):
        self.release = workflow("release.yml")
        self.job = self.release["jobs"]["build-release"]

    def test_matrix_covers_each_supported_platform_natively(self):
        targets = {(e["os"], e["arch"]): e for e in self.job["strategy"]["matrix"]["include"]}
        self.assertEqual(
            set(targets),
            {("linux", "amd64"), ("linux", "arm64"), ("darwin", "amd64"), ("darwin", "arm64")},
        )
        self.assertTrue(targets[("linux", "arm64")]["runner"].endswith("-arm"))
        self.assertTrue(targets[("linux", "amd64")]["target"].endswith("-linux-musl"))
        self.assertTrue(targets[("linux", "arm64")]["target"].endswith("-linux-musl"))

    def test_builds_are_locked_versioned_and_ship_the_server(self):
        text = run_text(self.job)
        self.assertIn('cargo build --release --locked -p impartus-cli --features server --target "$TARGET"', text)
        self.assertIn('IMPARTUS_BUILD_VERSION="$VERSION"', text)
        self.assertIn("IMPARTUS_BUILD_DATE=", text)
        self.assertIn('version | grep -F "impartus ${VERSION} "', text)

    def test_version_is_validated_before_use(self):
        text = run_text(self.job)
        self.assertIn(r'^[0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z.-]+)?$', text)

    def test_native_gui_stays_out_of_worker_archives(self):
        cli = run_text(self.job)
        self.assertIn('impartus_${VERSION}_${OS}_${ARCH}.tar.gz', cli)
        self.assertIn('test "$(wc -c < "$BINARY")" -le 16777216', cli)
        self.assertNotIn("impartus-gui", cli)
        gui = self.release["jobs"]["build-gui"]
        self.assertEqual(gui["env"]["RUST_TOOLCHAIN"], self.job["env"]["RUST_TOOLCHAIN"])
        self.assertIn("bash scripts/gui-smoke.sh", run_text(gui))
        self.assertIn("impartus-gui_${version}_linux_amd64.tar.gz", run_text(gui))
        uploads = [s for s in steps(gui) if "gh release upload" in s.get("run", "")]
        self.assertEqual([s["if"] for s in uploads], ["needs.release-please.outputs.release_created == 'true'"])

    def test_assets_upload_only_for_a_created_release(self):
        upload = [s for s in steps(self.job) if s.get("name") == "Upload Release Asset"]
        self.assertEqual(len(upload), 1)
        self.assertEqual(upload[0]["if"], "needs.release-please.outputs.release_created == 'true'")

    def test_release_runs_never_overlap_or_cancel(self):
        # Overlapping release-please runs race on the release PR, and a
        # cancelled run could leave a release without its binaries.
        concurrency = self.release["concurrency"]
        self.assertIn("${{ github.ref }}", concurrency["group"])
        self.assertIs(concurrency["cancel-in-progress"], False)

    def test_release_dispatches_versioned_packages(self):
        job = self.release["jobs"]["dispatch-release-package"]
        text = run_text(job)
        self.assertIn(TAG_PATTERN, text)
        self.assertIn("gh workflow run packages.yml", text)
        self.assertIn('--field "release_tag=${RELEASE_TAG}"', text)


class PackagesWorkflowTest(unittest.TestCase):
    def setUp(self):
        self.job = workflow("packages.yml")["jobs"]["publish-ghcr"]
        self.by_id = {s["id"]: s for s in steps(self.job) if "id" in s}

    def test_each_scanned_platform_is_smoke_tested(self):
        for arch in ("amd64", "arm64"):
            with self.subTest(arch=arch):
                step = self.by_id[f"smoke_{arch}"]
                self.assertIn(f"container-smoke.sh\" impartus-smoke:{arch} linux/{arch}", step["run"])

    def test_publish_is_gated_on_scans_and_smoke_tests(self):
        publish = [s for s in steps(self.job) if s.get("name") == "Publish scanned multi-platform OCI image"]
        self.assertEqual(len(publish), 1)
        for gate in ("scan_amd64", "scan_arm64", "smoke_amd64", "smoke_arm64", "oras", "login"):
            with self.subTest(gate=gate):
                self.assertIn(f"steps.{gate}.outcome == 'success'", publish[0]["if"])


class PackageImageVarsTest(unittest.TestCase):
    SCRIPT = ROOT / "scripts" / "package-image-vars.sh"

    def run_script(self, *args):
        return subprocess.run(
            ["bash", str(self.SCRIPT), *args], cwd=ROOT, capture_output=True, text=True, check=False
        )

    def outputs(self, *args):
        result = self.run_script(*args)
        self.assertEqual(result.returncode, 0, result.stderr)
        return dict(line.split("=", 1) for line in result.stdout.splitlines() if "=" in line)

    @unittest.skipIf(os.name == "nt", "the Packages workflow runs this helper on Linux")
    def test_script_is_executable(self):
        self.assertTrue(os.access(self.SCRIPT, os.X_OK))

    @unittest.skipIf(os.name == "nt", "the Packages workflow runs this helper on Linux")
    def test_outputs_for_snapshots_and_releases(self):
        cases = {
            "": {"mode": "snapshot", "version": "main", "source_ref": "", "stable": "false"},
            "impartus-cli-v0.1.27": {
                "mode": "release", "release_tag": "impartus-cli-v0.1.27", "version": "0.1.27",
                "source_ref": "refs/tags/impartus-cli-v0.1.27", "major_minor": "0.1",
                "major": "0", "stable": "true",
            },
            "impartus-cli-v1.2.0-rc.1": {
                "mode": "release", "version": "1.2.0-rc.1", "major_minor": "1.2",
                "major": "1", "stable": "false",
            },
        }
        for tag, want in cases.items():
            with self.subTest(tag=tag):
                got = self.outputs(tag, "2026-08-24T00:00:00Z")
                for key, value in want.items():
                    self.assertEqual(got.get(key), value, key)
                self.assertEqual(got.get("build_date"), "2026-08-24T00:00:00Z")

    @unittest.skipIf(os.name == "nt", "the Packages workflow runs this helper on Linux")
    def test_rejects_malformed_tags(self):
        for tag in (
            "v0.1.27",
            "impartus-cli-v0.1",
            "impartus-cli-v01.1.27",
            "impartus-cli-v1.2.3-01",
            "impartus-cli-v1.2.3+build.1",
            "impartus-cli-v0.1.27\nmalicious=true",
        ):
            with self.subTest(tag=tag):
                self.assertNotEqual(self.run_script(tag, "").returncode, 0)

    @unittest.skipIf(os.name == "nt", "the Packages workflow runs this helper on Linux")
    def test_manual_replay_requires_a_tag(self):
        self.assertNotEqual(self.run_script("", "", "workflow_dispatch").returncode, 0)


if __name__ == "__main__":
    unittest.main()
