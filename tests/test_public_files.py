"""Check that the release file audit rejects private runtime data."""

import subprocess
import sys
import tempfile
import unittest
from pathlib import Path


CHECKER = Path(__file__).resolve().parents[1] / "tools" / "check_public_files.py"


class PublicFilesTest(unittest.TestCase):
    def run_checker(self, names):
        with tempfile.TemporaryDirectory() as tmp:
            repo = Path(tmp)
            subprocess.run(["git", "init", "-q", str(repo)], check=True)
            for name in names:
                path = repo / name
                path.parent.mkdir(parents=True, exist_ok=True)
                path.write_text("fixture")
            subprocess.run(["git", "add", "--", *names], cwd=repo, check=True)
            return subprocess.run(
                [sys.executable, str(CHECKER)], cwd=repo, capture_output=True, text=True
            )

    def test_private_runtime_files_are_rejected(self):
        result = self.run_checker(["README.md", "session.json", "hooks.log", ".beads/dolt/data"])
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertIn("session.json", result.stderr)
        self.assertIn("hooks.log", result.stderr)
        self.assertIn(".beads/dolt/data", result.stderr)

    def test_source_files_are_allowed(self):
        result = self.run_checker(["README.md", "src/main.rs", ".beads/metadata.json"])
        self.assertEqual(result.returncode, 0, result.stderr)


if __name__ == "__main__":
    unittest.main()
