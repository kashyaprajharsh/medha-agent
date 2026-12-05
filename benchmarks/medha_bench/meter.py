"""Transparent HTTP usage meter for a single configured inference endpoint.

The proxy records usage metadata only, never credentials, prompts or response text.
Each HTTP attempt has one final record. SSE usage snapshots replace earlier values;
Anthropic message_start and message_delta buckets are merged. Missing usage stays
unknown. Cached input is included in input, never added a second time to totals.
"""

from __future__ import annotations

import http.client
import json
import threading
import time
import uuid
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from urllib.parse import urlsplit


class UsageParser:
    def __init__(self) -> None:
        self.input: int | None = None
        self.output: int | None = None
        self.cached: int | None = None
        self.model: str | None = None
        self.finish_reason: str | None = None
        self._anthropic: dict[str, int] = {}
        self._buffer = b""
        self._data: list[bytes] = []
        self._event_bytes = 0
        self._oversized = False

    @staticmethod
    def _number(value: object) -> int | None:
        return value if type(value) is int and value >= 0 else None

    def observe(self, value: dict) -> None:
        choices = value.get("choices")
        if isinstance(choices, list) and choices and isinstance(choices[0], dict) and choices[0].get("finish_reason"):
            self.finish_reason = str(choices[0]["finish_reason"])
        nested = value.get("response", value.get("message", value))
        if not isinstance(nested, dict):
            return
        if isinstance(nested.get("model"), str):
            self.model = nested["model"]
        usage = nested.get("usage", value.get("usage"))
        if not isinstance(usage, dict):
            return
        anthropic = value.get("type") in {"message_start", "message_delta", "message"}
        anthropic |= any(k in usage for k in ("cache_read_input_tokens", "cache_creation_input_tokens"))
        if anthropic:
            for name in ("input_tokens", "cache_read_input_tokens", "cache_creation_input_tokens"):
                number = self._number(usage.get(name))
                if number is not None:
                    self._anthropic[name] = number
            if "input_tokens" in self._anthropic:
                self.input = sum(self._anthropic.values())
            self.cached = self._anthropic.get("cache_read_input_tokens")
        else:
            number = self._number(usage.get("prompt_tokens", usage.get("input_tokens")))
            if number is not None:
                self.input = number
            details = usage.get("prompt_tokens_details", usage.get("input_tokens_details", {}))
            if isinstance(details, dict):
                self.cached = self._number(details.get("cached_tokens"))
        number = self._number(usage.get("completion_tokens", usage.get("output_tokens")))
        if number is not None:
            self.output = number

    def feed(self, chunk: bytes) -> None:
        self._buffer += chunk
        while b"\n" in self._buffer:
            line, self._buffer = self._buffer.split(b"\n", 1)
            line = line.rstrip(b"\r")
            if not line:
                if self._data and not self._oversized:
                    self._decode(b"\n".join(self._data))
                self._data.clear()
                self._event_bytes = 0
                self._oversized = False
            elif line.startswith(b"data:"):
                self._event_bytes += len(line)
                if self._event_bytes <= 2 * 1024 * 1024:
                    self._data.append(line[5:].lstrip(b" "))
                else:
                    self._oversized = True
                    self._data.clear()
        if len(self._buffer) > 2 * 1024 * 1024:
            self._buffer = b""
            self._oversized = True

    def _decode(self, data: bytes) -> None:
        try:
            value = json.loads(data)
        except (ValueError, UnicodeDecodeError):
            return
        if isinstance(value, dict):
            self.observe(value)

    def finish(self, streaming: bool) -> None:
        if streaming:
            self.feed(b"\n\n")
        else:
            self._decode(self._buffer)


# Medha's own wait for a model's first byte (providers transport READ_TIMEOUT); a shorter one here cuts requests users would get.
UPSTREAM_TIMEOUT_S = 300
# DeepInfra serving DeepSeek V4.1 Flash on the public harness leaderboard, measured from its per-request meters.
REFERENCE = {"provider": "deepinfra", "tok_s": 81.0, "ttfb_s": 0.60}


def fill_reply_limit(payload: dict, longest: int) -> bytes | None:
    """The leaderboard meter's rule: a Chat Completions call with no reply limit gets the model's longest reply."""
    if any(payload.get(k) is not None for k in ("max_tokens", "max_completion_tokens")):
        return None
    return json.dumps(dict(payload, max_tokens=longest)).encode()


def request_shape(payload: dict) -> dict:
    """What a model request asked for, as the leaderboard's meter records it."""
    reasoning = payload.get("reasoning")
    effort = payload.get("reasoning_effort") or (reasoning.get("effort") if isinstance(reasoning, dict) else None)
    limit = next((payload[k] for k in ("max_completion_tokens", "max_tokens", "max_output_tokens")
                  if type(payload.get(k)) is int), None)
    return {"reasoning_effort": effort, "token_limit": limit, "stream": payload.get("stream") is True}


class Meter:
    def __init__(self, upstream: str, output: Path, *,
                 upstream_auth: tuple[str, str] | None = None, pinned_model: str | None = None,
                 max_output_tokens: int | None = None) -> None:
        self.upstream_timeout_s = UPSTREAM_TIMEOUT_S
        self.max_output_tokens = max_output_tokens
        self.upstream = urlsplit(upstream.rstrip("/"))
        if (self.upstream.scheme not in {"https", "http"} or not self.upstream.hostname
                or self.upstream.username or self.upstream.password
                or self.upstream.query or self.upstream.fragment):
            raise ValueError("base URL must be an HTTP(S) endpoint without credentials/query/fragment")
        self.output = output
        self.records: dict[str, dict] = {}
        self.lock = threading.Lock()
        meter = self

        class Handler(BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"

            def log_message(self, *_args: object) -> None:
                pass

            def do_GET(self) -> None:
                self.forward()

            def do_POST(self) -> None:
                self.forward()

            def forward(self) -> None:
                connection = None
                record = None
                parser = UsageParser()
                streaming = False
                sent_headers = False
                path = urlsplit(self.path).path
                is_model = self.command == "POST" and path.endswith(
                    ("/chat/completions", "/responses", "/messages")
                )
                try:
                    size = int(self.headers.get("Content-Length", "0"))
                    if not 0 <= size <= 128 * 1024 * 1024:
                        self.send_error(413)
                        return
                    body = self.rfile.read(size) if size else None
                    model = None
                    tool_count = None
                    shape = {}
                    filled = None
                    if is_model:
                        try:
                            payload = json.loads(body or b"{}")
                            model = payload.get("model")
                            tools = payload.get("tools", [])
                            if isinstance(tools, list):
                                tool_count = len(tools)
                            shape = request_shape(payload)
                            if meter.max_output_tokens and path.endswith("/chat/completions"):
                                filled = fill_reply_limit(payload, meter.max_output_tokens)
                        except (ValueError, AttributeError):
                            pass
                        record = {"request_id": uuid.uuid4().hex, "model": model,
                                  "tool_count": tool_count, **shape,
                                  "started": time.time(), "finished": False}
                        with meter.lock:
                            meter.records[record["request_id"]] = record
                        meter.log({"event": "call_open", "call": record["request_id"], "ts": record["started"]})
                    cls = (http.client.HTTPSConnection if meter.upstream.scheme == "https"
                           else http.client.HTTPConnection)
                    connection = cls(meter.upstream.hostname, meter.upstream.port,
                                     timeout=meter.upstream_timeout_s)
                    # The body may change size, so the client sets Content-Length from what it sends.
                    blocked = {"host", "connection", "transfer-encoding", "accept-encoding", "content-length"}
                    if upstream_auth:
                        allowed_paths = tuple(meter.upstream.path + endpoint for endpoint in
                                              ("/chat/completions", "/responses", "/messages"))
                        if is_model and path in allowed_paths:
                            if model != pinned_model:
                                self.send_error(403, "request must use the benchmark model")
                                return
                        elif self.command != "GET" or path != meter.upstream.path + "/models":
                            self.send_error(403, "endpoint is outside benchmark inference")
                            return
                        blocked.update(("authorization", "x-api-key", "api-subscription-key"))
                    headers = {k: v for k, v in self.headers.items() if k.lower() not in blocked}
                    if upstream_auth:
                        headers[upstream_auth[0]] = upstream_auth[1]
                    headers["Accept-Encoding"] = "identity"
                    # self.path is origin-form. The caller uses the upstream's same path prefix.
                    if not self.path.startswith("/") or self.path.startswith("//"):
                        self.send_error(400)
                        return
                    connection.request(self.command, self.path, body=filled or body, headers=headers)
                    response = connection.getresponse()
                    if filled is not None and record is not None:
                        record.update(limit_set="filled", limit_sent=meter.max_output_tokens)
                    if filled is not None and response.status == 400:
                        # The leaderboard's meter never makes a call fail: a refused fill goes again as sent.
                        if record is not None:
                            record["limit_refused"] = response.status
                        connection.close()
                        connection = cls(meter.upstream.hostname, meter.upstream.port,
                                         timeout=meter.upstream_timeout_s)
                        connection.request(self.command, self.path, body=body, headers=headers)
                        response = connection.getresponse()
                    if record is not None:
                        record["http_status"] = response.status
                        meter.log({"event": "call_answering", "call": record["request_id"], "ts": time.time()})
                    streaming = "text/event-stream" in response.getheader("Content-Type", "")
                    self.send_response(response.status)
                    for key, value in response.getheaders():
                        if key.lower() not in {"connection", "transfer-encoding", "content-length"}:
                            self.send_header(key, value)
                    self.send_header("Connection", "close")
                    self.end_headers()
                    sent_headers = True
                    while chunk := response.read1(65536):
                        if record is not None and "ttfb_s" not in record:
                            record["ttfb_s"] = time.time() - record["started"]
                        if is_model:
                            if streaming:
                                parser.feed(chunk)
                            elif len(parser._buffer) < 2 * 1024 * 1024:
                                parser._buffer += chunk
                        self.wfile.write(chunk)
                        self.wfile.flush()
                    parser.finish(streaming)
                except Exception as error:
                    if record is not None:
                        record["error_type"] = type(error).__name__
                    if not sent_headers:
                        try:
                            self.send_error(502, "inference upstream unavailable")
                        except OSError:
                            pass
                finally:
                    if connection is not None:
                        connection.close()
                    self.close_connection = True
                    if record is not None:
                        record.update(finished=True, elapsed_s=time.time() - record["started"],
                                      input_tokens=parser.input, output_tokens=parser.output,
                                      cached_input_tokens=parser.cached, finish_reason=parser.finish_reason)
                        meter.log(record)

        self.server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.server.daemon_threads = True
        self.server.block_on_close = False
        self.thread = threading.Thread(target=self.server.serve_forever, daemon=True)

    def log(self, line: dict) -> None:
        with self.lock:
            self.output.parent.mkdir(parents=True, exist_ok=True)
            with self.output.open("a") as stream:
                stream.write(json.dumps(line) + "\n")

    @property
    def base_url(self) -> str:
        return f"http://127.0.0.1:{self.server.server_port}{self.upstream.path}"

    def start(self) -> None:
        self.thread.start()

    def stop(self) -> dict:
        self.server.shutdown()
        self.server.server_close()
        self.thread.join(timeout=2)
        with self.lock:
            records = list(self.records.values())
            known = [r for r in records if r.get("input_tokens") is not None
                     and r.get("output_tokens") is not None and r.get("finished")]
            complete = bool(records) and len(known) == len(records)
            return {
                "scope": "all_requests_to_configured_endpoint",
                "requests": len(records), "known_requests": len(known),
                "complete": complete,
                "input_tokens": sum(r["input_tokens"] for r in known) if complete else None,
                "output_tokens": sum(r["output_tokens"] for r in known) if complete else None,
                "observed_input_tokens": sum(r["input_tokens"] for r in known),
                "observed_output_tokens": sum(r["output_tokens"] for r in known),
                "cached_input_tokens": (sum(r["cached_input_tokens"] for r in known)
                                        if known and all(r.get("cached_input_tokens") is not None
                                                         for r in known) else None),
                "models": sorted({str(r["model"]) for r in records if r.get("model")}),
                "model_s": sum(r.get("elapsed_s") or 0 for r in records),
                # The same answers at one provider's measured speed, so runs on different providers compare.
                "model_s_at_reference": sum(REFERENCE["ttfb_s"] + r["output_tokens"] / REFERENCE["tok_s"]
                                            for r in known),
                "reference": REFERENCE,
                "efforts": sorted({str(r["reasoning_effort"]) for r in records if r.get("reasoning_effort")}),
            }
