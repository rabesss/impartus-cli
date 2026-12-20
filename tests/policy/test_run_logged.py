"""scripts/run-logged.sh keeps the command's status and a complete log."""

import os
import subprocess
import tempfile
import unittest
from pathlib import Path

from _repo import ROOT

SCRIPT = ROOT / "scripts" / "run-logged.sh"


@unittest.skipIf(os.name == "nt", "the helper runs in Linux workflow steps")
class RunLoggedTest(unittest.TestCase):
    def setUp(self):
        self.tmp = Path(tempfile.mkdtemp(prefix="run-logged-"))
        self.log = self.tmp / "out.log"

    def tearDown(self):
        for path in sorted(self.tmp.rglob("*"), reverse=True):
            if path.is_dir():
                path.chmod(0o700)
                path.rmdir()
            else:
                path.unlink()
        self.tmp.rmdir()

    def run_helper(self, *args, **kwargs):
        return subprocess.run(
            ["bash", str(SCRIPT), *args], capture_output=True, text=True, check=False, **kwargs
        )

    def test_helper_is_executable(self):
        self.assertTrue(os.access(SCRIPT, os.X_OK))

    def test_preserves_a_nonzero_status_and_logs_output(self):
        result = self.run_helper(str(self.log), "sh", "-c", "echo found-it; echo oops >&2; exit 3")
        self.assertEqual(result.returncode, 3)
        self.assertIn("found-it", result.stdout)
        self.assertEqual(self.log.read_text(), "found-it\noops\n")

    def test_passes_a_successful_command(self):
        result = self.run_helper(str(self.log), "sh", "-c", "echo clean")
        self.assertEqual(result.returncode, 0)
        self.assertEqual(result.stdout, "clean\n")
        self.assertEqual(self.log.read_text(), "clean\n")

    def test_fails_when_the_log_cannot_be_written(self):
        locked = self.tmp / "locked"
        locked.mkdir()
        locked.chmod(0o500)
        if os.access(locked, os.W_OK):
            self.skipTest("running with privileges that ignore directory modes")
        result = self.run_helper(str(locked / "out.log"), "true")
        self.assertNotEqual(result.returncode, 0)

    def test_passes_arguments_verbatim(self):
        result = self.run_helper(str(self.log), "printf", "%s|", "a b", "*", "$HOME")
        self.assertEqual(result.returncode, 0)
        self.assertEqual(result.stdout, "a b|*|$HOME|")

    def test_rejects_a_missing_command(self):
        self.assertEqual(self.run_helper(str(self.log)).returncode, 2)

    def test_keeps_the_producer_and_log_when_stdout_closes(self):
        read_end, write_end = os.pipe()
        os.close(read_end)
        try:
            result = subprocess.run(
                [
                    "bash", str(SCRIPT), str(self.log), "bash", "-c",
                    "for i in $(seq 1 4096); do printf '%063d\\n' \"$i\"; done; echo producer-finished; exit 4",
                ],
                stdout=write_end,
                stderr=subprocess.PIPE,
                text=True,
                check=False,
            )
        finally:
            os.close(write_end)
        self.assertEqual(result.returncode, 4, result.stderr)
        log = self.log.read_text()
        self.assertTrue(log.endswith("producer-finished\n"))
        self.assertEqual(log.count("\n"), 4097)

    def run_with_closed_stderr(self, *command):
        read_end, write_end = os.pipe()
        os.close(read_end)
        try:
            return subprocess.run(
                ["bash", str(SCRIPT), str(self.log), *command],
                stdout=subprocess.PIPE,
                stderr=write_end,
                text=True,
                check=False,
            )
        finally:
            os.close(write_end)

    def test_a_closed_stderr_keeps_a_successful_status(self):
        result = self.run_with_closed_stderr("sh", "-c", "echo clean")
        self.assertEqual(result.returncode, 0)
        self.assertEqual(result.stdout, "clean\n")
        self.assertEqual(self.log.read_text(), "clean\n")

    def test_a_closed_stderr_keeps_a_failing_status(self):
        result = self.run_with_closed_stderr("sh", "-c", "echo found-it; exit 3")
        self.assertEqual(result.returncode, 3)
        self.assertEqual(self.log.read_text(), "found-it\n")

    def test_keeps_the_producer_sigpipe_status(self):
        result = self.run_helper(str(self.log), "bash", "-c", "kill -PIPE $$; exit 0")
        self.assertEqual(result.returncode, 128 + 13)


if __name__ == "__main__":
    unittest.main()
