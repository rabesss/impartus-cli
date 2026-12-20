"""Keep active contributor instructions current without policing history or prose."""

import re
import unittest

from _repo import read


ACTIVE_DOCS = (
    "README.md",
    "CONTRIBUTING.md",
    "REVIEW.md",
    "SECURITY.md",
    "docs/architecture.md",
    "docs/review-checklist.md",
)

RETIRED_COMMAND = re.compile(
    r"^[ \t]*(?:\$[ \t]+)?(?:"
    r"go[ \t]+(?:build|fmt|install|mod|run|test|vet)\b|"
    r"bun[ \t]+(?:build|install|run|test|x)\b|"
    r"(?:bunx|opentui)(?=[ \t]|$))",
    re.MULTILINE,
)
RETIRED_JOB_ROUTE = re.compile(r"/api/v1/jobs(?![\w.-])")


class CurrentDocsTest(unittest.TestCase):
    def test_active_docs_avoid_retired_commands_and_routes(self):
        for path in ACTIVE_DOCS:
            with self.subTest(doc=path):
                content = read(path)
                self.assertNotRegex(content, RETIRED_COMMAND)
                self.assertNotRegex(content, RETIRED_JOB_ROUTE)

    def test_architecture_lists_the_rust_projects(self):
        architecture = read("docs/architecture.md")
        for path in ("crates/impartus-core", "crates/impartus-cli", "gui/impartus-gui"):
            with self.subTest(project=path):
                self.assertRegex(architecture, rf"(?m)^{re.escape(path)}[ \t]")

    def test_checklist_links_to_the_production_line_limit(self):
        self.assertIn(
            "[`MAX_PRODUCTION_RUST_LINES`](../tests/policy/test_hygiene.py)",
            read("docs/review-checklist.md"),
        )
