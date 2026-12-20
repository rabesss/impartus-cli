"""The Dockerfile and container smoke test."""

import re
import unittest

from _repo import read, rust_toolchain

BUILD_STAGE = re.compile(
    r"^FROM --platform=\$BUILDPLATFORM rust:(?P<version>\d+\.\d+\.\d+)-(?P<codename>[a-z]+)@sha256:[0-9a-f]{64} AS build$",
    re.MULTILINE,
)
RUNTIME_STAGE = re.compile(
    r"^FROM debian:(?P<codename>[a-z]+)-\d{8}-slim@sha256:[0-9a-f]{64}$", re.MULTILINE
)


class DockerfileTest(unittest.TestCase):
    def setUp(self):
        self.dockerfile = read("Dockerfile")

    def test_build_stage_cross_compiles_on_the_build_platform(self):
        self.assertRegex(self.dockerfile, BUILD_STAGE)
        self.assertIn("ARG TARGETARCH", self.dockerfile)

    def test_build_image_matches_the_ci_toolchain(self):
        match = BUILD_STAGE.search(self.dockerfile)
        self.assertIsNotNone(match)
        self.assertEqual(match.group("version"), rust_toolchain())

    def test_build_and_runtime_share_a_debian_release(self):
        build = BUILD_STAGE.search(self.dockerfile)
        runtime = RUNTIME_STAGE.search(self.dockerfile)
        self.assertIsNotNone(runtime, "runtime base must be a dated debian slim tag plus digest")
        self.assertEqual(build.group("codename"), runtime.group("codename"))

    def test_build_is_locked_versioned_and_ships_the_server(self):
        self.assertRegex(
            self.dockerfile,
            r"cargo build --release --locked -p impartus-cli --features server",
        )
        self.assertIn('IMPARTUS_BUILD_VERSION="$VERSION"', self.dockerfile)
        self.assertIn('IMPARTUS_BUILD_DATE="${BUILD_DATE:-unknown}"', self.dockerfile)

    def test_runtime_upgrades_every_base_package(self):
        match = RUNTIME_STAGE.search(self.dockerfile)
        self.assertIsNotNone(match, "runtime base must be a dated debian slim tag plus digest")
        runtime = self.dockerfile[match.end():]
        self.assertRegex(runtime, r"apt-get update && \\\s+DEBIAN_FRONTEND=noninteractive apt-get upgrade -y")

    def test_runtime_is_non_root(self):
        self.assertRegex(self.dockerfile, r"(?m)^USER impartus$")
        self.assertRegex(self.dockerfile, r'(?m)^ENTRYPOINT \["impartus"\]$')

    def test_patterns_accept_any_debian_codename(self):
        for codename in ("bookworm", "trixie", "forky"):
            with self.subTest(codename=codename):
                self.assertRegex(
                    f"FROM debian:{codename}-20260101-slim@sha256:{'a' * 64}", RUNTIME_STAGE
                )
                self.assertRegex(
                    f"FROM --platform=$BUILDPLATFORM rust:1.2.3-{codename}@sha256:{'b' * 64} AS build",
                    BUILD_STAGE,
                )

    def test_dockerignore_keeps_secrets_and_build_output_out(self):
        ignored = read(".dockerignore").split()
        for entry in (".git", "target", "**/config.json", "**/.token", "**/.env", "**/*.db"):
            with self.subTest(entry=entry):
                self.assertIn(entry, ignored)

    def test_dockerignore_names_only_current_paths(self):
        entries = [
            line for line in read(".dockerignore").splitlines()
            if line and not line.startswith("#")
        ]
        literal = {e for e in entries if not re.search(r"[*?\[!]", e)}
        self.assertLessEqual(literal, {".git", "target", "gui/target", "downloads", "temp"})


class ContainerSmokeTest(unittest.TestCase):
    def setUp(self):
        self.script = read("scripts/container-smoke.sh")

    def test_checks_the_cli_entrypoint(self):
        self.assertIn("--help", self.script)
        self.assertIn("'^Usage:'", self.script)

    def test_covers_every_ffmpeg_path(self):
        for fragment in (
            "-f hls",
            "-c copy -f mp4",
            "-map 0 -map 1 -c copy -f matroska",
            "-acodec libmp3lame",
            "-f ipod",
            "-acodec libopus",
            "-f null -",
        ):
            with self.subTest(fragment=fragment):
                self.assertIn(fragment, self.script)

    def test_cites_the_rust_functions_it_mirrors(self):
        downloader = read("crates/impartus-core/src/downloader.rs")
        self.assertIn("crates/impartus-core/src/downloader.rs", self.script)
        steps = re.findall(r'echo "--> ([a-z_]+):', self.script)
        self.assertGreaterEqual(len(steps), 3)
        for name in steps:
            with self.subTest(function=name):
                self.assertRegex(downloader, rf"\bfn {name}\(")

    def test_runs_ffprobe_without_a_pipe(self):
        self.assertNotRegex(self.script, r"ffprobe[^\n]*\|")


if __name__ == "__main__":
    unittest.main()
