#!/usr/bin/env python3
"""Loopback-only PB-compatible server for desktop sync diagnostics QA.

The first Merge containing an overlong event details field receives the stable
HTTP 400 validation response a real PocketBase server would return. If history
has no such event, the first Claim receives the same 400 as a fallback. Replaying
the locally saved command succeeds. Request bodies and host/operation IDs are
never printed or written to disk.
"""

import argparse
import json
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from threading import Lock


class State:
    def __init__(self):
        self.lock = Lock()
        self.failed_claim = False
        self.revision = 0
        self.generation = 0
        self.owner_host_id = None
        self.active_session = None
        self.history = {
            "format_version": 1,
            "sessions": [],
            "tasks": [],
            "events": [],
            "verifications": [],
        }
        self.receipts = {}

    def workspace(self):
        return {
            "workspace_id": "personal",
            "revision": self.revision,
            "generation": self.generation,
            "owner_host_id": self.owner_host_id,
            "active_session": self.active_session,
            "history": self.history,
            "receipts": [],
        }


STATE = State()


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, _format, *_args):
        # Suppress request paths, bodies, identifiers, and other request data.
        return

    def send_json(self, status, value):
        body = json.dumps(value, separators=(",", ":")).encode("utf-8")
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.send_header("Connection", "close")
        self.end_headers()
        self.wfile.write(body)

    def do_GET(self):
        if self.path != "/api/lbx/workspaces/personal":
            self.send_json(404, {"code": 404, "message": "Not found"})
            return
        with STATE.lock:
            self.send_json(200, STATE.workspace())

    def do_POST(self):
        if self.path != "/api/lbx/workspaces/personal/commands":
            self.send_json(404, {"code": 404, "message": "Not found"})
            return
        length = int(self.headers.get("Content-Length", "0"))
        if length > 8 * 1024 * 1024:
            self.send_json(413, {"code": 413, "message": "Request too large"})
            return
        try:
            command = json.loads(self.rfile.read(length))
        except (ValueError, UnicodeDecodeError):
            self.send_json(400, {"code": 400, "message": "Invalid JSON request body"})
            return

        kind = command.get("kind") if isinstance(command, dict) else None
        operation_id = command.get("operation_id") if isinstance(command, dict) else None
        host_id = command.get("host_id") if isinstance(command, dict) else None
        with STATE.lock:
            if not isinstance(operation_id, str) or not operation_id:
                self.send_json(400, {"code": 400, "message": "Invalid sync data: operation ID is empty"})
                return
            if operation_id in STATE.receipts:
                self.send_json(200, STATE.receipts[operation_id])
                return
            history = command.get("history", {}) if isinstance(command, dict) else {}
            events = history.get("events", []) if isinstance(history, dict) else []
            overlong_event_details = any(
                isinstance(event, dict)
                and isinstance(event.get("details"), str)
                and len(event["details"]) > 65536
                for event in events
            )
            if kind == "merge" and overlong_event_details:
                self.send_json(
                    400,
                    {
                        "code": 400,
                        "message": "Invalid sync data: history event.details must be a string of at most 65536 characters",
                        "data": {"private": "synthetic marker, never persisted"},
                    },
                )
                return
            if kind == "claim" and not STATE.failed_claim:
                STATE.failed_claim = True
                self.send_json(
                    400,
                    {
                        "code": 400,
                        "message": "Invalid sync data: synthetic one-time Claim rejection",
                        "data": {"private": "synthetic marker, never persisted"},
                    },
                )
                return
            expected_revision = command.get("expected_revision") if isinstance(command, dict) else None
            if expected_revision != STATE.revision:
                self.send_json(409, {"code": 409, "message": "Sync conflict"})
                return
            if kind == "claim":
                if STATE.owner_host_id is not None:
                    self.send_json(409, {"code": 409, "message": "Sync conflict"})
                    return
                STATE.generation += 1
                STATE.owner_host_id = host_id
            elif kind == "merge":
                if STATE.owner_host_id is not None:
                    self.send_json(409, {"code": 409, "message": "Sync conflict"})
                    return
                STATE.history = history
            elif kind in {"pause", "end_session"}:
                generation = command.get("generation")
                if host_id != STATE.owner_host_id or generation != STATE.generation:
                    self.send_json(409, {"code": 409, "message": "Sync conflict"})
                    return
                STATE.history = history
                if kind == "pause":
                    STATE.active_session = command.get("handoff")
                else:
                    STATE.active_session = None
                STATE.owner_host_id = None
            else:
                self.send_json(400, {"code": 400, "message": "Invalid sync data: unsupported command"})
                return

            STATE.revision += 1
            response = STATE.workspace()
            STATE.receipts[operation_id] = response
            self.send_json(200, response)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--port", type=int, default=8787)
    args = parser.parse_args()
    server = ThreadingHTTPServer(("127.0.0.1", args.port), Handler)
    print(f"Disposable sync diagnostics server ready at http://127.0.0.1:{server.server_port}", flush=True)
    print("Overlong-history Merge returns a repeatable 400; first Claim has a one-time 400 fallback. Stop with Ctrl+C.", flush=True)
    server.serve_forever()


if __name__ == "__main__":
    main()
