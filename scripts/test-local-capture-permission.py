#!/usr/bin/env python3
"""Isolated operator grant/revoke tests; never touches the live grant or desktop."""
import json
from pathlib import Path
import socket
import subprocess
import sys
import tempfile
import unittest

SCRIPT = Path(__file__).with_name("local-capture-permission.py")


class PermissionTests(unittest.TestCase):
    def test_grant_status_and_revoke_preserve_narrow_sources_and_rotate_generation(self):
        with tempfile.TemporaryDirectory(prefix="seatgeist-permission-test-") as directory:
            root = Path(directory)
            config = root / "permission.json"
            executable = root / "mcp"
            executable.write_bytes(b"mock executable identity")
            executable.chmod(0o755)
            with socket.socket(socket.AF_UNIX) as supervisor:
                supervisor.bind(str(root / "supervisor.sock"))
                base = [sys.executable, str(SCRIPT), "--config", str(config)]
                result = subprocess.run(base + ["enable", "--mcp-binary", str(executable), "--allow-exact-windows", "--display-id", "DP-1"], capture_output=True, text=True, check=True)
                grant = json.loads(result.stdout)["permission"]
                self.assertTrue(grant["enabled"])
                self.assertEqual(grant["display_ids"], ["DP-1"])
                self.assertEqual(config.stat().st_mode & 0o777, 0o600)
                status = subprocess.run(base + ["status"], capture_output=True, text=True, check=True)
                self.assertEqual(json.loads(status.stdout)["permission"], grant)
                revoked = subprocess.run(base + ["revoke"], capture_output=True, text=True, check=True)
                document = json.loads(revoked.stdout)["permission"]
                self.assertFalse(document["enabled"])
                self.assertNotEqual(document["generation"], grant["generation"])
                self.assertEqual(document["display_ids"], ["DP-1"])
                events = (root / "local-capture-permission-events.jsonl").read_text().splitlines()
                self.assertEqual(len(events), 2)

    def test_no_implicit_source_and_status_does_not_write(self):
        with tempfile.TemporaryDirectory(prefix="seatgeist-permission-test-") as directory:
            config = Path(directory) / "permission.json"
            base = [sys.executable, str(SCRIPT), "--config", str(config)]
            result = subprocess.run(base + ["status"], capture_output=True, text=True, check=True)
            self.assertFalse(json.loads(result.stdout)["configured"])
            self.assertFalse(config.exists())
            result = subprocess.run(base + ["enable"], capture_output=True, text=True)
            self.assertNotEqual(result.returncode, 0)
            self.assertFalse(config.exists())


if __name__ == "__main__":
    unittest.main()
