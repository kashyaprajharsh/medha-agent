"""Minimal ACP client for Medha's real backend, with explicit benchmark consent."""

from __future__ import annotations

import argparse
import json
import os
import subprocess
import sys
from pathlib import Path


def permission_result(params: dict, mode: str) -> tuple[dict, bool]:
    options = params.get("options", [])
    # A request to answer a product question is not a tool permission. Never
    # select 'another-viewer' and leave an unattended run waiting on a person.
    question = any(option.get("optionId") == "another-viewer" for option in options)
    if mode == "benchmark" and not question:
        for option in options:
            if option.get("kind") == "allow_once":
                return {"outcome": {"outcome": "selected", "optionId": option["optionId"]}}, True
    return {"outcome": {"outcome": "cancelled"}}, False


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--binary", required=True)
    parser.add_argument("--instruction-file", type=Path, required=True)
    parser.add_argument("--approval-mode", choices=("benchmark", "deny"), required=True)
    parser.add_argument("--approval-log", type=Path, required=True)
    args = parser.parse_args(argv)
    child = subprocess.Popen([args.binary, "--acp", "--unattended", "--mode", os.environ.get("MEDHA_MODE", "normal")],
                             stdin=subprocess.PIPE,
                             stdout=subprocess.PIPE, stderr=sys.stderr, text=True, bufsize=1)
    serial = 0

    def send(value: dict) -> None:
        child.stdin.write(json.dumps(value) + "\n")
        child.stdin.flush()

    def rpc(method: str, params: dict) -> dict:
        nonlocal serial
        serial += 1
        expected = serial
        send({"jsonrpc": "2.0", "id": expected, "method": method, "params": params})
        for line in child.stdout:
            frame = json.loads(line)
            # Preserve the native trace, including tool updates, in the CLI log.
            print(json.dumps(frame), flush=True)
            if frame.get("method") == "session/request_permission":
                result, approved = permission_result(frame.get("params", {}), args.approval_mode)
                with args.approval_log.open("a") as output:
                    output.write(json.dumps({"request_id": frame["id"], "approved": approved,
                                             "mode": args.approval_mode}) + "\n")
                send({"jsonrpc": "2.0", "id": frame["id"], "result": result})
            elif "method" in frame and "id" in frame:
                send({"jsonrpc": "2.0", "id": frame["id"],
                      "error": {"code": -32601, "message": "Unsupported benchmark client method"}})
            elif frame.get("id") == expected:
                if "error" in frame:
                    raise RuntimeError(f"ACP {method} failed: {frame['error']}")
                return frame["result"]
        raise RuntimeError(f"Medha exited before replying to ACP {method}")

    try:
        rpc("initialize", {"protocolVersion": 1, "clientCapabilities": {}})
        session = rpc("session/new", {"cwd": str(Path.cwd()), "mcpServers": []})
        result = rpc("session/prompt", {"sessionId": session["sessionId"],
                                       "prompt": [{"type": "text", "text": args.instruction_file.read_text()}]})
        return 0 if result.get("stopReason") == "end_turn" else 1
    finally:
        child.stdin.close()
        try:
            child.wait(timeout=5)
        except subprocess.TimeoutExpired:
            child.terminate()
            try:
                child.wait(timeout=5)
            except subprocess.TimeoutExpired:
                child.kill()
                child.wait()


if __name__ == "__main__":
    raise SystemExit(main())
