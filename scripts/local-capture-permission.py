#!/usr/bin/env python3
"""Configure/revoke the operator's local-only Seatgeist capture permission.

This does not grant portal permissions, inject input, or publish captured data.
New grants allow any client running the approved MCP binary as your user.
The daemon rereads this owner-only document before and after every retained frame.
"""

import argparse
import hashlib
import json
import os
import stat
import tempfile
import uuid
from pathlib import Path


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


def client_fields(parser, document, replace_managed):
    local = {"version": 2, "client": "local-mcp"}
    if document is None:
        return local
    if document.get("version") == 1 and "client" not in document:
        unit = document.get("supervisor_unit")
        if unit not in ("aof-supervisor.service", "aof-remote.service"):
            parser.error("unrecognized managed grant")
        if replace_managed:
            if document.get("enabled") is not False:
                parser.error(
                    "revoke the managed grant before switching to local MCP access"
                )
            return local
        return {"version": 1, "supervisor_unit": unit}
    if (
        document.get("version") == 2
        and document.get("client") == "local-mcp"
        and "supervisor_unit" not in document
    ):
        return local
    parser.error("unrecognized capture grant; refusing to replace it")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("operation", choices=["enable", "status", "revoke"])
    parser.add_argument(
        "--config",
        type=Path,
        default=Path(os.environ.get("XDG_CONFIG_HOME") or Path.home() / ".config")
        / "seatgeist/local-capture-access.json",
    )
    parser.add_argument("--mcp-binary", type=Path, action="append", default=[])
    parser.add_argument("--allow-exact-windows", action="store_true")
    parser.add_argument("--display-id", action="append", default=[])
    parser.add_argument(
        "--replace-managed",
        action="store_true",
        help="switch a revoked managed grant to local MCP access",
    )
    args = parser.parse_args()
    if args.replace_managed and args.operation != "enable":
        parser.error("--replace-managed is only valid with enable")
    document = None
    if args.config.exists():
        document = json.loads(args.config.read_text())
        if not isinstance(document, dict):
            parser.error("unrecognized capture grant; refusing to replace it")
    if args.operation == "enable":
        if not args.allow_exact_windows and not args.display_id:
            parser.error(
                "select --allow-exact-windows and/or exact --display-id values"
            )
        client = client_fields(parser, document, args.replace_managed)
        if client.get("supervisor_unit") == "aof-remote.service" and args.display_id:
            parser.error("remote managed grants only support exact windows")
        digests = []
        for binary in args.mcp_binary or [Path.home() / ".local/bin/seatgeist-mcp"]:
            executable = binary.resolve(strict=True)
            metadata = executable.stat()
            if (
                metadata.st_uid not in (0, os.getuid())
                or metadata.st_mode & 0o022
                or not stat.S_ISREG(metadata.st_mode)
                or not os.access(executable, os.X_OK)
            ):
                parser.error(
                    "MCP binary must be an owner/root-owned non-group/world-writable regular executable"
                )
            digests.append(hashlib.sha256(executable.read_bytes()).hexdigest())
        if any(
            not value.strip() or value != value.strip() for value in args.display_id
        ):
            parser.error("display IDs must be exact, nonblank inventory IDs")
        document = {
            **client,
            "enabled": True,
            "generation": str(uuid.uuid4()),
            "mcp_sha256": sorted(set(digests)),
            "exact_windows": args.allow_exact_windows,
            "display_ids": sorted(set(args.display_id)),
        }
    elif args.operation == "revoke":
        if document is None:
            document = {
                "version": 2,
                "client": "local-mcp",
                "mcp_sha256": [],
                "exact_windows": False,
                "display_ids": [],
            }
        document.update(enabled=False, generation=str(uuid.uuid4()))
    if args.operation != "status":
        atomic_document(args.config, document)
        event = {
            "event": "local_capture_permission_" + args.operation,
            "generation": document["generation"],
            "uid": os.getuid(),
        }
        event["client"] = document.get("client", document.get("supervisor_unit"))
        log = args.config.parent / "local-capture-permission-events.jsonl"
        descriptor = os.open(
            log, os.O_APPEND | os.O_CREAT | os.O_WRONLY | os.O_NOFOLLOW, 0o600
        )
        with os.fdopen(descriptor, "a") as handle:
            handle.write(json.dumps(event) + "\n")
    print(
        json.dumps(
            {
                "type": "seatgeist_local_capture_permission",
                "config": str(args.config),
                "configured": document is not None,
                "permission": document,
            },
            sort_keys=True,
        )
    )


if __name__ == "__main__":
    main()
