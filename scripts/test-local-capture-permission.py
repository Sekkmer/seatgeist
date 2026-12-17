#!/usr/bin/env python3
"""Isolated operator grant/revoke tests; never touches the live grant or desktop."""

import hashlib
import json
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

SCRIPT = Path(__file__).with_name("local-capture-permission.py")


class PermissionTests(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory(prefix="seatgeist-permission-test-")
        self.addCleanup(directory.cleanup)
        self.root = Path(directory.name)
        self.config = self.root / "permission.json"
        self.binary = self.root / "mcp"
        self.binary.write_bytes(b"mock executable identity")
        self.binary.chmod(0o755)
        self.enable = [
            "enable",
            "--mcp-binary",
            str(self.binary),
            "--allow-exact-windows",
        ]

    def invoke(self, *args, refused=False):
        result = subprocess.run(
            [sys.executable, str(SCRIPT), "--config", str(self.config), *args],
            capture_output=True,
            text=True,
            check=False,
        )
        if refused:
            self.assertEqual(result.returncode, 2, result.stderr)
            return None
        self.assertEqual(result.returncode, 0, result.stderr)
        return json.loads(result.stdout)["permission"]

    def test_local_grant_status_and_revoke(self):
        grant = self.invoke(*self.enable, "--display-id", "DP-1")
        self.assertTrue(grant["enabled"])
        self.assertEqual(grant["version"], 2)
        self.assertEqual(grant["client"], "local-mcp")
        self.assertNotIn("supervisor_unit", grant)
        digest = hashlib.sha256(self.binary.read_bytes()).hexdigest()
        self.assertEqual(grant["mcp_sha256"], [digest])
        self.assertEqual(grant["display_ids"], ["DP-1"])
        self.assertEqual(self.config.stat().st_mode & 0o777, 0o600)
        self.assertEqual(self.invoke("status"), grant)
        revoked = self.invoke("revoke")
        self.assertFalse(revoked["enabled"])
        self.assertNotEqual(revoked["generation"], grant["generation"])
        self.assertEqual(revoked["display_ids"], ["DP-1"])
        events = (self.root / "local-capture-permission-events.jsonl").read_text()
        self.assertEqual(
            [json.loads(line)["client"] for line in events.splitlines()],
            ["local-mcp", "local-mcp"],
        )

    def test_managed_grants_never_silently_change_client(self):
        for unit in ("aof-supervisor.service", "aof-remote.service"):
            self.config.write_text(
                json.dumps({"version": 1, "enabled": True, "supervisor_unit": unit})
            )
            managed = self.invoke(*self.enable)
            self.assertEqual(managed["supervisor_unit"], unit)
            self.assertEqual(managed["version"], 1)
            self.assertNotIn("client", managed)
            if unit == "aof-remote.service":
                self.invoke(*self.enable, "--display-id", "DP-1", refused=True)
            self.invoke(*self.enable, "--replace-managed", refused=True)
            self.assertEqual(self.invoke("status"), managed)
            self.invoke("revoke")
            local = self.invoke(*self.enable, "--replace-managed")
            self.assertEqual(local["client"], "local-mcp")
            self.assertNotIn("supervisor_unit", local)
            self.assertNotEqual(local["generation"], managed["generation"])

    def test_invalid_grant_is_not_replaced(self):
        for invalid in ('{"version":1}', "null", '{"version":2}'):
            self.config.write_text(invalid)
            self.invoke(*self.enable, refused=True)
            self.assertEqual(self.config.read_text(), invalid)

    def test_no_implicit_source_or_unsafe_binary_and_status_does_not_write(self):
        self.assertIsNone(self.invoke("status"))
        self.invoke("enable", refused=True)
        for mode in (0o644, 0o777):
            self.binary.chmod(mode)
            self.invoke(*self.enable, refused=True)
        self.assertFalse(self.config.exists())


if __name__ == "__main__":
    unittest.main()
