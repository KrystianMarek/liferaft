#!/usr/bin/env python3
"""Lightweight mock liferaft-crash-analyzer v0.1.1 server for QEMU crash E2E tests.

Implements the two-tier crash ingest contract:
  - POST /v1/crashes                  -> 201 Created (Tier 1 JSON)
  - PUT  /v1/crashes/{id}/vmcore      -> 200 OK (streaming makedumpfile -F, rejects raw ELF)
  - POST /v1/crashes/{id}/vmcore/commit -> 202 Accepted (verifies exact streaming SHA-256)
  - GET  /healthz                     -> 200 OK
"""

import argparse
import hashlib
import http.server
import json
import os
import re
import socketserver
import sys
import threading
from pathlib import Path
from typing import Any, Dict, Optional, Tuple


MAKEDUMPFILE_MAGIC = b"makedumpfile\x00\x00\x00\x00"
ELF_MAGIC = b"\x7fELF"


class ThreadingHTTPServer(socketserver.ThreadingMixIn, http.server.HTTPServer):
    allow_reuse_address = True
    daemon_threads = True


class CollectorState:
    def __init__(self, state_file: Optional[Path]) -> None:
        self.lock = threading.Lock()
        self.state_file = state_file
        self.next_id = 1
        self.crashes: Dict[str, Dict[str, Any]] = {}
        self.auth_failures = 0
        self._persist()

    def _persist(self) -> None:
        if not self.state_file:
            return
        tmp = self.state_file.with_suffix(".tmp")
        summary = {
            "tier1_count": len(self.crashes),
            "auth_failures": self.auth_failures,
            "crashes": self.crashes,
        }
        tmp.write_text(json.dumps(summary, indent=2, sort_keys=True), encoding="utf-8")
        os.replace(tmp, self.state_file)

    def record_auth_failure(self) -> None:
        with self.lock:
            self.auth_failures += 1
            self._persist()

    def create_crash(self, payload: Dict[str, Any], auth_ok: bool) -> str:
        with self.lock:
            crash_id = f"crash-{self.next_id:04d}"
            self.next_id += 1
            dmesg_crashed = str(payload.get("dmesg_crashed") or "")
            dmesg_ck = str(payload.get("dmesg_crash_kernel") or "")
            vmcoreinfo = str(payload.get("vmcoreinfo") or "")
            pstore = payload.get("pstore") or []
            self.crashes[crash_id] = {
                "crash_id": crash_id,
                "auth_ok": auth_ok,
                "crash_context": payload.get("crash_context"),
                "expect_tier2": bool(payload.get("expect_tier2", False)),
                "vmcoreinfo_bytes": len(vmcoreinfo.encode("utf-8")),
                "vmcoreinfo_preview": vmcoreinfo[:512],
                "dmesg_crashed_bytes": len(dmesg_crashed.encode("utf-8")),
                "dmesg_crashed_tail": dmesg_crashed[-1024:],
                "dmesg_crash_kernel_bytes": len(dmesg_ck.encode("utf-8")),
                "pstore_names": [e.get("name") for e in pstore if isinstance(e, dict)],
                "tier2_received": False,
                "tier2_bytes": 0,
                "tier2_sha256": None,
                "tier2_magic_hex": None,
                "tier2_magic_makedumpfile": False,
                "tier2_committed": False,
                "tier2_commit_sha256": None,
            }
            self._persist()
            return crash_id

    def record_tier2_stream(
        self, crash_id: str, total_bytes: int, sha256_hex: str, magic: bytes
    ) -> None:
        with self.lock:
            rec = self.crashes[crash_id]
            rec["tier2_received"] = True
            rec["tier2_bytes"] = total_bytes
            rec["tier2_sha256"] = sha256_hex
            rec["tier2_magic_hex"] = magic[:16].hex()
            rec["tier2_magic_makedumpfile"] = magic.startswith(MAKEDUMPFILE_MAGIC)
            self._persist()

    def verify_and_commit_tier2(self, crash_id: str, claimed_sha256: str) -> Tuple[bool, str]:
        with self.lock:
            rec = self.crashes.get(crash_id)
            if not rec or not rec.get("tier2_received"):
                return False, "no vmcore stream uploaded for crash"
            actual = rec.get("tier2_sha256")
            if claimed_sha256.lower() != str(actual).lower():
                return False, f"sha256 mismatch: claimed={claimed_sha256} actual={actual}"
            rec["tier2_committed"] = True
            rec["tier2_commit_sha256"] = claimed_sha256.lower()
            self._persist()
            return True, "ok"


def read_streaming_body(
    rfile: Any, headers: Any
) -> Tuple[int, str, bytes]:
    """Read an HTTP request body (chunked or Content-Length) while streaming SHA-256."""
    hasher = hashlib.sha256()
    total = 0
    prefix = bytearray()

    def feed(chunk: bytes) -> None:
        nonlocal total
        if not chunk:
            return
        hasher.update(chunk)
        total += len(chunk)
        if len(prefix) < 32:
            need = 32 - len(prefix)
            prefix.extend(chunk[:need])

    te = (headers.get("Transfer-Encoding") or "").lower()
    if "chunked" in te:
        while True:
            size_line = rfile.readline()
            if not size_line:
                raise ValueError("unexpected EOF reading chunk size")
            size_str = size_line.split(b";", 1)[0].strip()
            if not size_str:
                continue
            chunk_len = int(size_str, 16)
            if chunk_len == 0:
                while True:
                    trailer = rfile.readline()
                    if not trailer or trailer in (b"\r\n", b"\n"):
                        break
                break
            remaining = chunk_len
            while remaining > 0:
                data = rfile.read(min(remaining, 65536))
                if not data:
                    raise ValueError("unexpected EOF mid-chunk")
                feed(data)
                remaining -= len(data)
            rfile.readline()
    else:
        content_len = int(headers.get("Content-Length") or "0")
        remaining = content_len
        while remaining > 0:
            data = rfile.read(min(remaining, 65536))
            if not data:
                raise ValueError("unexpected EOF reading Content-Length body")
            feed(data)
            remaining -= len(data)

    return total, hasher.hexdigest(), bytes(prefix)


def make_handler(
    state: CollectorState,
    expected_token: Optional[str],
    recommended_action: str,
    bind_port: int,
):
    vmcore_re = re.compile(r"^/v1/crashes/([^/]+)/vmcore$")
    commit_re = re.compile(r"^/v1/crashes/([^/]+)/vmcore/commit$")

    class MockCollectorHandler(http.server.BaseHTTPRequestHandler):
        protocol_version = "HTTP/1.1"

        def log_message(self, fmt: str, *args: Any) -> None:
            sys.stderr.write(f"[mock-collector] {self.address_string()} - {fmt % args}\n")
            sys.stderr.flush()

        def _send_json(self, code: int, body: Dict[str, Any]) -> None:
            raw = json.dumps(body).encode("utf-8")
            self.send_response(code)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(raw)))
            self.send_header("Connection", "close")
            self.end_headers()
            self.wfile.write(raw)

        def _check_auth(self) -> bool:
            if not expected_token:
                return True
            hdr = self.headers.get("Authorization") or ""
            if hdr == f"Bearer {expected_token}":
                return True
            state.record_auth_failure()
            self._send_json(401, {"error": "unauthorized"})
            return False

        def do_GET(self) -> None:
            clean = self.path.split("?", 1)[0]
            if clean == "/healthz":
                self._send_json(200, {"status": "ok"})
                return
            self._send_json(404, {"error": f"not found: {clean}"})

        def do_POST(self) -> None:
            clean = self.path.split("?", 1)[0]
            if not self._check_auth():
                return

            if clean == "/v1/crashes":
                length = int(self.headers.get("Content-Length") or "0")
                raw = self.rfile.read(length)
                try:
                    payload = json.loads(raw.decode("utf-8"))
                except Exception as exc:
                    self._send_json(400, {"error": f"invalid json: {exc}"})
                    return

                crash_id = state.create_crash(payload, auth_ok=True)
                expect_tier2 = bool(payload.get("expect_tier2", False))
                self.log_message(
                    "Tier 1 ingested crash_id=%s expect_tier2=%s vmcoreinfo=%dB dmesg_crashed=%dB pstore=%d",
                    crash_id,
                    expect_tier2,
                    len(str(payload.get("vmcoreinfo") or "")),
                    len(str(payload.get("dmesg_crashed") or "")),
                    len(payload.get("pstore") or []),
                )
                self._send_json(
                    201,
                    {
                        "crashId": crash_id,
                        "status": "awaiting_vmcore" if expect_tier2 else "analyzed",
                        "fingerprint": f"qemu-mock-fp-{crash_id}",
                        "panicType": "sysrq_crash",
                        "vmcoreUploadUrl": f"/v1/crashes/{crash_id}/vmcore",
                        "vmcoreCommitUrl": f"/v1/crashes/{crash_id}/vmcore/commit",
                        "reportUrl": f"http://10.0.2.2:{bind_port}/v1/crashes/{crash_id}",
                        "recommendedAction": recommended_action,
                        "victorialogsShipped": True,
                    },
                )
                return

            m = commit_re.match(clean)
            if m:
                crash_id = m.group(1)
                length = int(self.headers.get("Content-Length") or "0")
                raw = self.rfile.read(length)
                try:
                    body = json.loads(raw.decode("utf-8"))
                except Exception as exc:
                    self._send_json(400, {"error": f"invalid commit json: {exc}"})
                    return
                sha256 = str(body.get("sha256") or "")
                ok, reason = state.verify_and_commit_tier2(crash_id, sha256)
                if not ok:
                    self.log_message("Tier 2 commit REJECTED crash_id=%s reason=%s", crash_id, reason)
                    self._send_json(422, {"error": reason})
                    return
                self.log_message("Tier 2 commit ACCEPTED crash_id=%s sha256=%s", crash_id, sha256)
                self._send_json(202, {"crashId": crash_id, "status": "queued", "sha256": sha256})
                return

            self._send_json(404, {"error": f"not found: {clean}"})

        def do_PUT(self) -> None:
            clean = self.path.split("?", 1)[0]
            if not self._check_auth():
                return

            m = vmcore_re.match(clean)
            if not m:
                self._send_json(404, {"error": f"not found: {clean}"})
                return

            crash_id = m.group(1)
            with state.lock:
                exists = crash_id in state.crashes
            if not exists:
                self._send_json(404, {"error": f"unknown crash_id {crash_id}"})
                return

            try:
                total, sha256_hex, magic = read_streaming_body(self.rfile, self.headers)
            except Exception as exc:
                self.log_message("Tier 2 stream error crash_id=%s err=%s", crash_id, exc)
                self._send_json(422, {"error": f"truncated stream: {exc}"})
                return

            if magic.startswith(ELF_MAGIC):
                self.log_message("Tier 2 REJECTED raw ELF vmcore crash_id=%s", crash_id)
                self._send_json(
                    415,
                    {"error": "raw ELF vmcore rejected; expected makedumpfile -F flattened stream"},
                )
                return

            if not magic.startswith(MAKEDUMPFILE_MAGIC):
                self.log_message(
                    "Tier 2 REJECTED unknown magic=%s crash_id=%s",
                    magic[:16].hex(),
                    crash_id,
                )
                self._send_json(
                    415,
                    {"error": f"unexpected vmcore magic: {magic[:16].hex()}"},
                )
                return

            state.record_tier2_stream(crash_id, total, sha256_hex, magic)
            self.log_message(
                "Tier 2 stream OK crash_id=%s bytes=%d sha256=%s",
                crash_id,
                total,
                sha256_hex,
            )
            self._send_json(
                200,
                {
                    "crashId": crash_id,
                    "bytesReceived": total,
                    "sha256": sha256_hex,
                },
            )

    return MockCollectorHandler


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("--bind", default="127.0.0.1")
    parser.add_argument("--port", type=int, default=18090)
    parser.add_argument("--expected-token", default=None)
    parser.add_argument("--recommended-action", choices=["hold", "reboot"], default="hold")
    parser.add_argument("--state-file", default=None)
    args = parser.parse_args()

    state = CollectorState(Path(args.state_file) if args.state_file else None)
    handler = make_handler(state, args.expected_token, args.recommended_action, args.port)
    with ThreadingHTTPServer((args.bind, args.port), handler) as httpd:
        sys.stderr.write(
            f"[mock-collector] listening on {args.bind}:{args.port} auth={'bearer' if args.expected_token else 'none'} recommended_action={args.recommended_action}\n"
        )
        sys.stderr.flush()
        httpd.serve_forever()


if __name__ == "__main__":
    main()
