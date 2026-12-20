"""Repository hygiene: no Go leftovers, a tight gitignore allowlist, file sizes, docs."""

import json
import re
import unittest

from _repo import ROOT, git, read, tracked_files

# Production Rust code is the part of a source file before its `#[cfg(test)]`
# module. The cap ratchets: lower it as large files are split, never raise it.
MAX_PRODUCTION_RUST_LINES = 1800


def production_lines(text: str) -> int:
    lines = text.splitlines()
    for index, line in enumerate(lines):
        if line.startswith(("#[cfg(test)]", "#[cfg(all(test")):
            return index
    return len(lines)


def production_rust_sources():
    for path in tracked_files():
        if path.endswith(".rs") and "/src/" in path:
            text = read(path)
            yield path, "\n".join(text.splitlines()[: production_lines(text)])


class GoRemovalTest(unittest.TestCase):
    def test_no_go_sources_or_modules_remain(self):
        leftovers = [
            p for p in tracked_files()
            if p.endswith(".go") or p.rsplit("/", 1)[-1] in {"go.mod", "go.sum", ".golangci.yml", "bun.lock"}
        ]
        self.assertEqual(leftovers, [])


class GitignoreTest(unittest.TestCase):
    MUST_IGNORE = [
        "config.json",
        ".token",
        ".env",
        "crates/impartus-core/config.json",
        "crates/impartus-core/.token",
        "crates/impartus-cli/.env",
        "crates/impartus-core/library.db",
        "gui/impartus-gui/config.json",
        "gui/impartus-gui/src/.token",
        "gui/impartus-gui/library.db",
        "target/release/impartus",
        "gui/target/release/impartus-gui",
        "downloads/lecture.mp4",
    ]
    MUST_TRACK = [
        "crates/impartus-core/src/lib.rs",
        "crates/impartus-core/tests/new_test.rs",
        "crates/impartus-core/src/migrations/0009_new.sql",
        "crates/impartus-new/Cargo.toml",
        "gui/impartus-gui/src/new.rs",
        "gui/impartus-gui/screenshots/new.png",
        "tests/policy/test_new.py",
        ".github/workflows/new.yml",
        "docs/new.md",
        "version.txt",
        "deny.toml",
    ]

    def check_ignore(self, path: str) -> bool:
        result = git("check-ignore", "--no-index", "-q", path)
        self.assertIn(result.returncode, (0, 1), result.stderr)
        return result.returncode == 0

    def test_private_and_generated_files_are_ignored(self):
        for path in self.MUST_IGNORE:
            with self.subTest(path=path):
                self.assertTrue(self.check_ignore(path))

    def test_sources_stay_trackable(self):
        for path in self.MUST_TRACK:
            with self.subTest(path=path):
                self.assertFalse(self.check_ignore(path))

    def test_literal_reincludes_name_existing_paths(self):
        tracked = set(tracked_files())
        for line in read(".gitignore").splitlines():
            if not line.startswith("!/") or re.search(r"[*?\[]", line):
                continue
            path = line[2:].rstrip("/")
            with self.subTest(entry=line):
                self.assertTrue(
                    path in tracked or (ROOT / path).is_dir(),
                    f".gitignore re-includes {path}, which the repository does not have",
                )

    def test_every_tracked_file_is_allowlisted(self):
        result = git("ls-files", "-ci", "--exclude-standard")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout.split("\n")[:-1], [])


class FileSizeTest(unittest.TestCase):
    def test_production_rust_files_stay_under_the_cap(self):
        for path in tracked_files():
            if not path.endswith(".rs") or "/src/" not in path:
                continue
            with self.subTest(path=path):
                count = production_lines(read(path))
                self.assertLessEqual(
                    count,
                    MAX_PRODUCTION_RUST_LINES,
                    f"{path} has {count} production lines; split it by concern",
                )

    def test_production_lines_stop_at_the_test_module(self):
        self.assertEqual(production_lines("a\nb\n#[cfg(test)]\nmod tests {}\n"), 2)
        self.assertEqual(production_lines("a\nb\n"), 2)
        self.assertEqual(production_lines("a\n    #[cfg(test)]\nb\n"), 3)
        self.assertEqual(production_lines("a\n#[cfg(all(test, unix))]\nmod t {}\n"), 1)


class ChildProcessTest(unittest.TestCase):
    SPAWN_HELPER = "crates/impartus-core/src/process.rs"

    def test_children_are_spawned_through_the_credential_scrubbing_helper(self):
        for path, code in production_rust_sources():
            if path == self.SPAWN_HELPER:
                continue
            with self.subTest(path=path):
                self.assertNotRegex(
                    code,
                    r"Command::new\s*\(",
                    f"{path} spawns a process directly; use impartus_core::process::command",
                )

    def test_helper_strips_both_login_variables(self):
        helper = read(self.SPAWN_HELPER)
        self.assertIn('["IMPARTUS_USERNAME", "IMPARTUS_PASSWORD"]', helper)


class ConfigDocsTest(unittest.TestCase):
    def test_readme_documents_every_sample_config_field(self):
        sample = json.loads(read("sample.config.json"))
        readme = read("README.md")
        keys = []
        for key, value in sample.items():
            keys.append(key)
            if isinstance(value, dict):
                keys.extend(value)
        for key in keys:
            with self.subTest(field=key):
                self.assertIn(f"`{key}`", readme)

    def test_sample_config_omits_fields_the_code_ignores(self):
        sample = json.loads(read("sample.config.json"))
        rows = {
            line.split("`")[1]: line
            for line in read("README.md").splitlines()
            if line.startswith("| `")
        }
        for key in sample:
            with self.subTest(field=key):
                self.assertNotIn("Not used yet", rows.get(key, ""))

    def test_readme_marks_config_fields_the_code_ignores(self):
        config = read("crates/impartus-core/src/config.rs")
        body = config.split("pub struct Config {", 1)[1].split("\n}", 1)[0]
        fields = re.findall(r"^\s*pub (\w+):", body, re.M)
        code = "\n".join(
            text for path, text in production_rust_sources()
            if path != "crates/impartus-core/src/config.rs"
        )
        # Small `pub fn x(&self)` helpers that read exactly one field count
        # as reads of that field when production code calls them.
        accessors = {}
        for name, fn_body in re.findall(
            r"pub fn (\w+)\(&self\)[^{]*\{(.*?)\n    \}", config, re.S
        ):
            used = set(re.findall(r"self\.(\w+)", fn_body))
            if len(used) == 1 and fn_body.count("\n") < 6:
                accessors.setdefault(used.pop(), []).append(name)
        readme = read("README.md")
        for field in fields:
            head, *rest = field.split("_")
            key = head + "".join(part.title() for part in rest)
            row = next((line for line in readme.splitlines() if line.startswith(f"| `{key}` |")), None)
            if row is None:
                continue
            readers = [field] + accessors.get(field, [])
            wired = any(re.search(rf"\.{name}\b", code) for name in readers)
            with self.subTest(field=key):
                self.assertEqual(
                    "Not used yet" not in row,
                    wired,
                    f"README row for {key} must say 'Not used yet' exactly when no code reads it",
                )

    def test_readme_documents_every_environment_override(self):
        config = read("crates/impartus-core/src/config.rs")
        readme = read("README.md")
        names = set(re.findall(r'"(IMPARTUS_[A-Z_]+)"', config))
        self.assertTrue(names)
        for name in sorted(names):
            with self.subTest(env=name):
                self.assertIn(f"`{name}`", readme)

    def test_doc_links_resolve(self):
        for path in tracked_files():
            if not path.endswith(".md") or path == "CHANGELOG.md":
                continue
            base = (ROOT / path).parent
            for target in re.findall(r"\]\(([^)#\s]+)(?:#[^)]*)?\)", read(path)):
                if re.match(r"^[a-z]+:", target):
                    continue
                with self.subTest(doc=path, link=target):
                    self.assertTrue((base / target).exists(), f"{path} links to missing {target}")


if __name__ == "__main__":
    unittest.main()
