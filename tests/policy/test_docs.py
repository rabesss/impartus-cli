"""Keep contributor docs true to the code, the Makefile and the repository layout."""

import re
import tomllib
import unittest

from _repo import ROOT, load_yaml_text, read, rust_toolchain, tracked_files


ACTIVE_DOCS = (
    "AGENTS.md",
    "docs/operations.md",
    "README.md",
    "CONTRIBUTING.md",
    "REVIEW.md",
    "SECURITY.md",
    "docs/architecture.md",
    "docs/cli-events.md",
    "docs/download-performance.md",
    "docs/review-checklist.md",
)

NON_CODE_FILES = ACTIVE_DOCS + (
    "Makefile",
    "Dockerfile",
    ".dockerignore",
    "scripts/container-smoke.sh",
    "scripts/package-image-vars.sh",
    "scripts/run-logged.sh",
    ".github/dependabot.yml",
    ".github/labels.yml",
    ".github/pull_request_template.md",
    ".github/ISSUE_TEMPLATE/bug_report.yml",
    ".github/ISSUE_TEMPLATE/feature_request.yml",
)

RETIRED_COMMAND = re.compile(
    r"^[ \t]*(?:\$[ \t]+)?(?:"
    r"go[ \t]+(?:build|fmt|install|mod|run|test|vet)\b|"
    r"bun[ \t]+(?:build|install|run|test|x)\b|"
    r"(?:bunx|opentui)(?=[ \t]|$))",
    re.MULTILINE,
)
RETIRED_JOB_ROUTE = re.compile(r"/api/v1/jobs(?![\w.-])")
GO_SOURCE_REFERENCE = re.compile(r"[\w/-]+\.go\b|\binternal/\w+/")

PATH_ROOTS = ("crates/", "gui/", "tests/", "docs/", "scripts/", ".github/")


def code_snippets(text: str) -> list[str]:
    """Fenced code blocks and inline code spans."""
    fenced = re.findall(r"^```[^\n]*\n(.*?)^```", text, re.M | re.S)
    prose = re.sub(r"^```[^\n]*\n.*?^```", "", text, flags=re.M | re.S)
    return fenced + re.findall(r"`([^`\n]+)`", prose)


def makefile_targets() -> set[str]:
    return set(re.findall(r"^([a-z][\w-]*):", read("Makefile"), re.M))


def cli_long_flags() -> set[str]:
    flags = set(re.findall(r'long = "([a-z][a-z-]*)"', read("crates/impartus-cli/src/lib.rs")))
    return flags | {"json", "help"}


def cli_commands() -> set[str]:
    return set(re.findall(r'name: "([a-z]+)"', read("crates/impartus-cli/src/help.rs")))


def readme_cli_section() -> str:
    readme = read("README.md")
    return readme[readme.index("## CLI usage"):readme.index("## GUI")]


class CurrentDocsTest(unittest.TestCase):
    def test_agent_guide_covers_both_workspaces_and_boundaries(self):
        guide = read("AGENTS.md")
        for term in ("make lint test", "make lint-gui test-gui", "make policy", "--locked",
                     "--events", "--json", "loopback", "CONTRIBUTING.md", "REVIEW.md",
                     "docs/review-checklist.md", "docs/operations.md"):
            self.assertIn(term, guide)

    def test_active_docs_avoid_retired_commands_and_routes(self):
        for path in ACTIVE_DOCS:
            with self.subTest(doc=path):
                content = read(path)
                self.assertNotRegex(content, RETIRED_COMMAND)
                self.assertNotRegex(content, RETIRED_JOB_ROUTE)

    def test_non_code_files_cite_no_go_sources(self):
        for path in NON_CODE_FILES:
            with self.subTest(path=path):
                self.assertNotRegex(read(path), GO_SOURCE_REFERENCE)

    def test_rust_sources_cite_no_go_sources(self):
        sources = sorted(ROOT.glob("crates/**/*.rs")) + sorted(ROOT.glob("gui/impartus-gui/**/*.rs"))
        sources += [ROOT / "crates/impartus-core/Cargo.toml", ROOT / "crates/impartus-cli/Cargo.toml"]
        self.assertTrue(sources)
        for path in sources:
            with self.subTest(path=str(path.relative_to(ROOT))):
                text = path.read_text(encoding="utf-8")
                self.assertNotRegex(text, GO_SOURCE_REFERENCE)
                self.assertNotRegex(text, r"TUI-free|\bGo (?:CLI|binary|parity)\b|matching Go\b")

    def test_architecture_lists_the_rust_projects(self):
        architecture = read("docs/architecture.md")
        for path in ("crates/impartus-core", "crates/impartus-cli", "gui/impartus-gui"):
            with self.subTest(project=path):
                self.assertRegex(architecture, rf"(?m)^{re.escape(path)}[ \t]")

    def test_architecture_lists_every_core_module(self):
        modules = re.findall(r"^(?:pub )?mod (\w+);", read("crates/impartus-core/src/lib.rs"), re.M)
        self.assertTrue(modules)
        table = "\n".join(
            line for line in read("docs/architecture.md").splitlines() if line.startswith("| `")
        )
        for module in modules:
            with self.subTest(module=module):
                self.assertIn(f"`{module}`", table)

    def test_checklist_links_to_the_production_line_limit(self):
        self.assertIn(
            "[`MAX_PRODUCTION_RUST_LINES`](../tests/policy/test_hygiene.py)",
            read("docs/review-checklist.md"),
        )

    def test_repository_paths_in_docs_exist(self):
        for path in ACTIVE_DOCS:
            for snippet in code_snippets(read(path)):
                for token in snippet.split():
                    token = token.strip("`'\",.;:()")
                    if not token.startswith(PATH_ROOTS) or re.search(r"[<>*$]|/target/", token):
                        continue
                    with self.subTest(doc=path, path=token):
                        self.assertTrue((ROOT / token).exists(), f"{path} names missing {token}")

    def test_toolchain_versions_in_docs_match_the_repo(self):
        pinned = rust_toolchain()
        for path in ("README.md", "docs/architecture.md"):
            for version in re.findall(r"\b(?:Rust|pins) (\d+\.\d+\.\d+)\b", read(path)):
                with self.subTest(doc=path, version=version):
                    self.assertEqual(version, pinned)
        floor = tomllib.loads(read("Cargo.toml"))["workspace"]["package"]["rust-version"]
        architecture = read("docs/architecture.md")
        self.assertIn(f"declares Rust {floor} as its floor", architecture)
        self.assertIn(f"cargo +{floor}.0 check", architecture)


class MakefileDocsTest(unittest.TestCase):
    def test_make_targets_named_in_docs_exist(self):
        targets = makefile_targets()
        docs = [p for p in tracked_files() if p.endswith(".md") and p != "CHANGELOG.md"]
        for path in docs:
            for snippet in code_snippets(read(path)):
                for match in re.finditer(r"(?m)^\s*make((?:[ \t]+[a-z][\w-]*)+)", snippet):
                    for target in match.group(1).split():
                        with self.subTest(doc=path, target=target):
                            self.assertIn(target, targets)

    def test_targets_are_phony_and_listed_in_help(self):
        makefile = read("Makefile")
        targets = makefile_targets()
        phony = set(re.search(r"^\.PHONY:(.*)$", makefile, re.M).group(1).split())
        self.assertEqual(phony, targets)
        help_text = makefile.split("\nhelp:", 1)[1].split("\n\n", 1)[0]
        for target in sorted(targets - {"help"}):
            if target.startswith("security-"):
                continue
            with self.subTest(target=target):
                self.assertRegex(help_text, rf'@echo "  {re.escape(target)} ')

    def test_targets_do_not_assume_the_default_target_dir(self):
        self.assertNotRegex(read("Makefile"), r"(?m)^\t.*\./target/")


class CliDocsTest(unittest.TestCase):
    def test_documented_flags_exist(self):
        flags = cli_long_flags()
        sources = {
            "README.md": readme_cli_section(),
            "docs/cli-events.md": read("docs/cli-events.md"),
        }
        for path, text in sources.items():
            for flag in sorted(set(re.findall(r"(?<![\w-])--([a-z][a-z-]*)", text))):
                with self.subTest(doc=path, flag=flag):
                    self.assertIn(flag, flags)

    def test_documented_commands_exist(self):
        commands = cli_commands()
        self.assertIn("serve", commands)
        for snippet in code_snippets(read("README.md")):
            for command in re.findall(r"(?m)^\s*(?:impartus|\w+\s+impartus)\s+([a-z]+)\b", snippet):
                with self.subTest(command=command):
                    self.assertIn(command, commands)

    def test_documented_api_routes_exist(self):
        server = read("crates/impartus-cli/src/server.rs")
        routes = set(re.findall(r'\.route\("([^"]+)"', server))
        documented = set(re.findall(r"`GET (/api/[^`\s]+)`", read("README.md")))
        self.assertEqual(documented, routes)
        spec = load_yaml_text(read("docs/openapi.yaml"))
        self.assertEqual(set(spec["paths"]), routes)
        self.assertEqual(spec["servers"][0]["url"], "http://127.0.0.1:{port}")
        for path, item in spec["paths"].items():
            self.assertEqual(set(item), {"get"})
            responses = item["get"]["responses"]
            self.assertEqual(responses["403"], {"$ref": "#/components/responses/Forbidden"})
            schema = responses["200"]["content"]["application/json"]["schema"]
            self.assertEqual(set(schema["required"]), set(schema["properties"]))
            if path.endswith("/artifacts"):
                self.assertIn("503", responses)
                self.assertEqual(schema["properties"]["artifacts"]["items"], {"type": "string"})
            elif path.endswith("/doctor"):
                self.assertIn("500", responses)
                self.assertEqual(set(schema["properties"]["checks"]["items"]["required"]),
                                 {"name", "status", "detail"})
            else:
                self.assertEqual(set(schema["required"]), {"service", "status", "version"})


if __name__ == "__main__":
    unittest.main()
