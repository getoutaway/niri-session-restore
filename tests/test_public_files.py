"""Check that the release file audit rejects private runtime data."""

import subprocess
import sys
import tempfile
import unittest
from pathlib import Path


CHECKER = Path(__file__).resolve().parents[1] / "tools" / "check_public_files.py"


class PublicFilesTest(unittest.TestCase):
    def run_checker(self, names, contents=None, after_stage=None):
        with tempfile.TemporaryDirectory() as tmp:
            repo = Path(tmp)
            subprocess.run(["git", "init", "-q", str(repo)], check=True)
            for name in names:
                path = repo / name
                path.parent.mkdir(parents=True, exist_ok=True)
                path.write_text((contents or {}).get(name, "fixture"))
            subprocess.run(["git", "add", "--", *names], cwd=repo, check=True)
            for name, content in (after_stage or {}).items():
                (repo / name).write_text(content)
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
        result = self.run_checker(
            ["README.md", "src/main.rs", ".beads/metadata.json"],
            {"README.md": "$HOME/.config/niri\n127.0.0.1\nexample.invalid\n"},
        )
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_private_content_is_rejected_without_printing_values(self):
        address = "person" + "@" + "private.example"
        home = "/home/" + "person"
        token = "ghp_" + "A" * 24
        private_ip = "192.168." + "42.7"
        mac = "02:00:00:" + "00:00:01"
        key_header = "BEGIN " + "PRIVATE KEY"
        source = f"{address}\n{home}/config\n{token}\n{private_ip}\n{mac}\n{key_header}\n"
        result = self.run_checker(["src/main.rs"], {"src/main.rs": source})

        self.assertEqual(result.returncode, 1, result.stderr)
        for label in ("email", "home-path", "token", "private-ip", "mac", "private-key"):
            self.assertIn(label, result.stderr)
        self.assertIn("src/main.rs:", result.stderr)
        for value in (address, home, token, private_ip, mac, key_header):
            self.assertNotIn(value, result.stdout + result.stderr)

    def test_unstaged_private_content_is_also_rejected(self):
        address = "person" + "@" + "private.example"
        result = self.run_checker(["README.md"], after_stage={"README.md": address})
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertIn("email", result.stderr)
        self.assertNotIn(address, result.stderr)


if __name__ == "__main__":
    unittest.main()
