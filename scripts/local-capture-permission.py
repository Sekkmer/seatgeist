#!/usr/bin/env python3
"""Configure/revoke the operator's local-only Seatgeist capture permission.

This does not grant portal permissions, inject input, or publish captured data.
The daemon rereads this owner-only document before and after every retained frame.
"""
import argparse
import hashlib
import json
import os
from pathlib import Path
import stat
import tempfile
import uuid


def atomic_document(path, document):
    path.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.NamedTemporaryFile(mode="w", dir=path.parent, delete=False) as handle:
        temporary = Path(handle.name)
        os.chmod(temporary, 0o600)
        json.dump(document, handle, indent=2)
        handle.write("\n")
    try:
        os.replace(temporary, path)
    finally:
        temporary.unlink(missing_ok=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("operation", choices=["enable", "status", "revoke"])
    parser.add_argument("--config", type=Path, default=Path(os.environ.get("XDG_CONFIG_HOME", Path.home() / ".config")) / "seatgeist/local-capture-access.json")
    parser.add_argument("--mcp-binary", type=Path, action="append", default=[])
    parser.add_argument("--allow-exact-windows", action="store_true")
    parser.add_argument("--display-id", action="append", default=[])
    args = parser.parse_args()
    document = json.loads(args.config.read_text()) if args.config.exists() else None
    if args.operation == "enable":
        if not args.allow_exact_windows and not args.display_id:
            parser.error("select --allow-exact-windows and/or exact --display-id values")
        digests = []
        for binary in args.mcp_binary or [Path.home() / ".local/bin/seatgeist-mcp"]:
            executable = binary.resolve(strict=True)
            metadata = executable.stat()
            if metadata.st_uid not in (0, os.getuid()) or metadata.st_mode & 0o022 or not stat.S_ISREG(metadata.st_mode):
                parser.error("MCP binary must be an owner/root-owned non-group/world-writable regular executable")
            digests.append(hashlib.sha256(executable.read_bytes()).hexdigest())
        if any(not value.strip() or value != value.strip() for value in args.display_id):
            parser.error("display IDs must be exact, nonblank inventory IDs")
        document = {
            "version": 1, "enabled": True, "generation": str(uuid.uuid4()),
            "mcp_sha256": sorted(set(digests)),
            "exact_windows": args.allow_exact_windows,
            "display_ids": sorted(set(args.display_id)),
            "supervisor_unit": "aof-supervisor.service",
        }
    elif args.operation == "revoke":
        document = document or {"version": 1, "mcp_sha256": [], "exact_windows": False, "display_ids": [], "supervisor_unit": "aof-supervisor.service"}
        document.update(enabled=False, generation=str(uuid.uuid4()))
    if args.operation != "status":
        atomic_document(args.config, document)
        event = {"event": "local_capture_permission_" + args.operation, "generation": document["generation"], "uid": os.getuid()}
        log = args.config.parent / "local-capture-permission-events.jsonl"
        descriptor = os.open(log, os.O_APPEND | os.O_CREAT | os.O_WRONLY | os.O_NOFOLLOW, 0o600)
        with os.fdopen(descriptor, "a") as handle:
            handle.write(json.dumps(event) + "\n")
    print(json.dumps({"type": "seatgeist_local_capture_permission", "config": str(args.config), "configured": document is not None, "permission": document}, sort_keys=True))


if __name__ == "__main__":
    main()
