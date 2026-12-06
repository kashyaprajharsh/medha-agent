from __future__ import annotations

import json
import os
import subprocess
import sys
import tempfile
import threading
import time
import tomllib
import unittest
import urllib.request
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from unittest.mock import patch

from medha_bench.acp_driver import permission_result
from medha_bench.config import ROOT, linux_binary, make_plan, read_profile, validate_job
from medha_bench.meter import Meter, UsageParser
from medha_bench.results import compare, load_trials, outcome, summarize


class UsageTests(unittest.TestCase):
    def test_cumulative_sse_snapshots_replace_not_sum(self):
        parser = UsageParser()
        data = b'data: {"usage":{"prompt_tokens":100,"completion_tokens":5}}\r\n\r\n'
        data += b'data: {"usage":{"prompt_tokens":100,"completion_tokens":12}}\n\n'
        data += b'data: [DONE]\n\n'
        for start in range(0, len(data), 7):
            parser.feed(data[start:start + 7])
        parser.finish(True)
        self.assertEqual((parser.input, parser.output), (100, 12))

    def test_anthropic_cache_input_is_inclusive_and_output_deltas_replace(self):
        parser = UsageParser()
        parser.observe({"type": "message_start", "message": {"usage": {
            "input_tokens": 100, "cache_read_input_tokens": 200,
            "cache_creation_input_tokens": 30, "output_tokens": 1}}})
        parser.observe({"type": "message_delta", "usage": {"output_tokens": 10}})
        self.assertEqual((parser.input, parser.output, parser.cached), (330, 10, 200))

    def test_responses_usage_and_reasoning_not_double_counted(self):
        parser = UsageParser()
        parser.observe({"type": "response.completed", "response": {"usage": {
            "input_tokens": 100, "input_tokens_details": {"cached_tokens": 80},
            "output_tokens": 20, "output_tokens_details": {"reasoning_tokens": 15}}}})
        self.assertEqual((parser.input, parser.output, parser.cached), (100, 20, 80))

    def test_missing_usage_remains_unknown(self):
        parser = UsageParser()
        parser.observe({"choices": [{"delta": {"content": "done"}}]})
        self.assertIsNone(parser.input)
        self.assertIsNone(parser.output)


class MeterTests(unittest.TestCase):
    def test_pinned_meter_supplies_key_and_rejects_other_models(self):
        seen = []

        class Handler(BaseHTTPRequestHandler):
            def log_message(self, *_):
                pass

            def do_POST(self):
                seen.append(self.headers["Authorization"])
                self.rfile.read(int(self.headers["Content-Length"]))
                self.send_response(200)
                self.end_headers()
                self.wfile.write(b'{"usage":{"prompt_tokens":5,"completion_tokens":2}}')

        upstream = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        thread = threading.Thread(target=upstream.serve_forever, daemon=True)
        thread.start()
        try:
            with tempfile.TemporaryDirectory() as directory:
                output = Path(directory) / "requests.jsonl"
                meter = Meter(f"http://127.0.0.1:{upstream.server_port}/v2", output,
                              upstream_auth=("Authorization", "Bearer fixture-key"),
                              pinned_model="fixture-model")
                meter.start()
                try:
                    for model in ("fixture-model", "different-model"):
                        request = urllib.request.Request(
                            meter.base_url + "/chat/completions",
                            data=json.dumps({"model": model}).encode(),
                        )
                        if model == "fixture-model":
                            with urllib.request.urlopen(request, timeout=5) as response:
                                self.assertEqual(response.status, 200)
                                response.read()
                        else:
                            with self.assertRaises(urllib.error.HTTPError) as failure:
                                urllib.request.urlopen(request, timeout=5)
                            self.assertEqual(failure.exception.code, 403)
                finally:
                    meter.stop()
                self.assertEqual(seen, ["Bearer fixture-key"])
                self.assertNotIn("fixture-key", output.read_text())
        finally:
            upstream.shutdown()
            upstream.server_close()
            thread.join(timeout=2)

    def test_meter_records_what_was_asked_and_how_fast_the_model_answered(self):
        class Handler(BaseHTTPRequestHandler):
            def log_message(self, *_):
                pass

            def do_POST(self):
                self.rfile.read(int(self.headers["Content-Length"]))
                time.sleep(0.3)
                self.send_response(200)
                self.send_header("Content-Type", "text/event-stream")
                self.end_headers()
                self.wfile.write(b'data: {"usage":{"prompt_tokens":40,"completion_tokens":81}}\n\n')
                self.wfile.write(b"data: [DONE]\n\n")

        upstream = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        thread = threading.Thread(target=upstream.serve_forever, daemon=True)
        thread.start()
        try:
            with tempfile.TemporaryDirectory() as directory:
                output = Path(directory) / "requests.jsonl"
                meter = Meter(f"http://127.0.0.1:{upstream.server_port}/v2", output)
                self.assertEqual(meter.upstream_timeout_s, 300)
                meter.start()
                try:
                    body = {"model": "m", "stream": True, "reasoning_effort": "high",
                            "max_completion_tokens": 16384}
                    request = urllib.request.Request(meter.base_url + "/chat/completions",
                                                     data=json.dumps(body).encode())
                    with urllib.request.urlopen(request, timeout=5) as response:
                        response.read()
                finally:
                    totals = meter.stop()
                record = [r for r in map(json.loads, output.read_text().splitlines()) if "event" not in r][0]
                self.assertEqual((record["reasoning_effort"], record["token_limit"], record["stream"]),
                                 ("high", 16384, True))
                self.assertGreaterEqual(record["ttfb_s"], 0.3)
                self.assertGreaterEqual(totals["model_s"], 0.3)
                # 81 output tokens at the reference speed is one second, plus its first-byte wait.
                self.assertAlmostEqual(totals["model_s_at_reference"],
                                       1 + totals["reference"]["ttfb_s"], places=2)
        finally:
            upstream.shutdown()
            upstream.server_close()
            thread.join(timeout=2)

    def test_a_call_without_a_reply_limit_gets_the_models_longest_reply_as_the_leaderboard_sends(self):
        # A provider default never cuts a reply short; a harness's own limit and a refused fill pass through.
        profile = read_profile(ROOT / "configs" / "sarvam.toml")
        job, _ = make_plan(profile, "smoke")
        self.assertEqual(validate_job(job)["agents"][0]["kwargs"]["max_output_tokens"], 393216)
        seen = []

        class Handler(BaseHTTPRequestHandler):
            def log_message(self, *_):
                pass

            def do_POST(self):
                body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
                seen.append(body)
                if body["model"] == "refuses-limit" and "max_tokens" in body:
                    message = b'{"error":"max_tokens is too large"}'
                    self.send_response(400)
                    self.send_header("Content-Type", "application/json")
                    self.send_header("Content-Length", str(len(message)))
                    self.end_headers()
                    self.wfile.write(message)
                    return
                self.send_response(200)
                self.send_header("Content-Type", "text/event-stream")
                self.end_headers()
                self.wfile.write(b'data: {"usage":{"prompt_tokens":5,"completion_tokens":2}}\n\n')

        upstream = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        thread = threading.Thread(target=upstream.serve_forever, daemon=True)
        thread.start()
        try:
            with tempfile.TemporaryDirectory() as directory:
                output = Path(directory) / "requests.jsonl"
                meter = Meter(f"http://127.0.0.1:{upstream.server_port}/v2", output, max_output_tokens=393216)
                meter.start()
                try:
                    for body in ({"model": "m", "stream": True},
                                 {"model": "m", "stream": True, "max_completion_tokens": 16384},
                                 {"model": "refuses-limit", "stream": True}):
                        request = urllib.request.Request(meter.base_url + "/chat/completions",
                                                         data=json.dumps(body).encode())
                        with urllib.request.urlopen(request, timeout=5) as response:
                            self.assertEqual(response.status, 200)
                            response.read()
                finally:
                    totals = meter.stop()
                self.assertEqual(seen[0]["max_tokens"], 393216)
                self.assertEqual((seen[1].get("max_tokens"), seen[1]["max_completion_tokens"]), (None, 16384))
                self.assertEqual(seen[2]["max_tokens"], 393216)
                self.assertNotIn("max_tokens", seen[3])
                records = [r for r in map(json.loads, output.read_text().splitlines()) if "event" not in r]
                self.assertEqual([(r.get("limit_set"), r.get("limit_sent"), r.get("limit_refused")) for r in records],
                                 [("filled", 393216, None), (None, None, None), ("filled", 393216, 400)])
                self.assertEqual(totals["requests"], 3)
        finally:
            upstream.shutdown()
            upstream.server_close()
            thread.join(timeout=2)

    def test_a_call_is_logged_when_it_opens_when_its_answer_starts_and_how_it_finished(self):
        # A call the provider never answers leaves its open line, so scoring can tell it from the agent's own stop.
        class Handler(BaseHTTPRequestHandler):
            def log_message(self, *_):
                pass

            def do_POST(self):
                self.rfile.read(int(self.headers["Content-Length"]))
                self.send_response(200)
                self.send_header("Content-Type", "text/event-stream")
                self.end_headers()
                self.wfile.write(b'data: {"choices":[{"delta":{"content":"hi"},"finish_reason":"stop"}],'
                                 b'"usage":{"prompt_tokens":5,"completion_tokens":2}}\n\n')

        upstream = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        thread = threading.Thread(target=upstream.serve_forever, daemon=True)
        thread.start()
        try:
            with tempfile.TemporaryDirectory() as directory:
                output = Path(directory) / "requests.jsonl"
                meter = Meter(f"http://127.0.0.1:{upstream.server_port}/v2", output)
                meter.start()
                try:
                    request = urllib.request.Request(meter.base_url + "/chat/completions",
                                                     data=json.dumps({"model": "m", "stream": True}).encode())
                    with urllib.request.urlopen(request, timeout=5) as response:
                        response.read()
                finally:
                    meter.stop()
                lines = [json.loads(line) for line in output.read_text().splitlines()]
                self.assertEqual([line.get("event") for line in lines], ["call_open", "call_answering", None])
                self.assertEqual(lines[0]["call"], lines[2]["request_id"])
                self.assertEqual(lines[2]["finish_reason"], "stop")
            with tempfile.TemporaryDirectory() as root:
                trial = Path(root) / "t"
                (trial / "agent").mkdir(parents=True)
                (trial / "verifier").mkdir()
                (trial / "result.json").write_text(json.dumps({"finished_at": "2026-11-28T00:00:00Z"}))
                (trial / "verifier" / "reward.txt").write_text("0")
                (trial / "agent" / "requests.jsonl").write_text(
                    json.dumps({"event": "call_open", "call": "a", "ts": 1}) + "\n")
                self.assertEqual(outcome(trial), "infra")
        finally:
            upstream.shutdown()
            upstream.server_close()
            thread.join(timeout=2)

    def test_real_proxy_forwards_auth_and_counts_attempts_without_logging_secrets(self):
        seen = []

        class Handler(BaseHTTPRequestHandler):
            def log_message(self, *_):
                pass

            def do_POST(self):
                seen.append(self.headers["Authorization"])
                self.rfile.read(int(self.headers["Content-Length"]))
                body = b'data: {"usage":{"prompt_tokens":42,"completion_tokens":7}}\n\n'
                self.send_response(200)
                self.send_header("Content-Type", "text/event-stream")
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)

        upstream = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        thread = threading.Thread(target=upstream.serve_forever, daemon=True)
        thread.start()
        try:
            with tempfile.TemporaryDirectory() as directory:
                output = Path(directory) / "requests.jsonl"
                meter = Meter(f"http://127.0.0.1:{upstream.server_port}/v1", output)
                meter.start()
                for _ in range(2):
                    request = urllib.request.Request(meter.base_url + "/responses",
                        data=b'{"model":"fixture-model","input":"private prompt"}',
                        headers={"Authorization": "Bearer fixture-secret"})
                    with urllib.request.urlopen(request, timeout=5) as response:
                        self.assertIn(b'"prompt_tokens":42', response.read())
                result = meter.stop()
                self.assertTrue(result["complete"])
                self.assertEqual((result["input_tokens"], result["output_tokens"]), (84, 14))
                self.assertEqual(result["requests"], 2)
                raw = output.read_text()
                self.assertEqual([r["tool_count"] for r in map(json.loads, raw.splitlines()) if "event" not in r], [0, 0])
                self.assertNotIn("fixture-secret", raw)
                self.assertNotIn("private prompt", raw)
                self.assertEqual(seen, ["Bearer fixture-secret"] * 2)
        finally:
            upstream.shutdown()
            upstream.server_close()
            thread.join(timeout=2)

    def test_unknown_and_unfinished_requests_block_complete_totals(self):
        with tempfile.TemporaryDirectory() as directory:
            meter = Meter("https://example.test/v1", Path(directory) / "usage.jsonl")
            meter.start()
            meter.records = {
                "known": {"finished": True, "input_tokens": 20, "output_tokens": 3},
                "interrupted": {"finished": False, "model": "fixture-model"},
            }
            result = meter.stop()
            self.assertFalse(result["complete"])
            self.assertIsNone(result["input_tokens"])
            self.assertEqual(result["observed_input_tokens"], 20)


class PermissionTests(unittest.TestCase):
    def test_allow_once_only_and_deny_control(self):
        params = {"options": [{"kind": "allow_always", "optionId": "persistent"},
                              {"kind": "allow_once", "optionId": "single"}]}
        result, allowed = permission_result(params, "benchmark")
        self.assertTrue(allowed)
        self.assertEqual(result["outcome"]["optionId"], "single")
        self.assertFalse(permission_result(params, "deny")[1])
        self.assertFalse(permission_result({"options": [params["options"][0]]}, "benchmark")[1])

    def test_question_is_never_approved_as_another_viewer(self):
        params = {"options": [{"kind": "allow_once", "optionId": "another-viewer"}]}
        self.assertFalse(permission_result(params, "benchmark")[1])

    def test_real_acp_driver_round_trip_and_permission_reply(self):
        script = '''#!/usr/bin/env python3
import json,sys
assert sys.argv[1:] == ['--acp', '--unattended', '--mode', 'normal']
pending=None
for line in sys.stdin:
    f=json.loads(line)
    method=f.get('method')
    if method=='initialize': result={'protocolVersion':1}
    elif method=='session/new': result={'sessionId':'fixture-session'}
    elif method=='session/prompt':
        pending=f['id']
        print(json.dumps({'jsonrpc':'2.0','id':'permission','method':'session/request_permission',
             'params':{'options':[{'kind':'allow_once','optionId':'allow-one'}]}}),flush=True)
        continue
    elif f.get('id')=='permission':
        assert f['result']['outcome']['optionId']=='allow-one'
        print(json.dumps({'jsonrpc':'2.0','id':pending,'result':{'stopReason':'end_turn'}}),flush=True)
        continue
    else: continue
    print(json.dumps({'jsonrpc':'2.0','id':f['id'],'result':result}),flush=True)
'''
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            binary = root / "fake medha"
            binary.write_text(script)
            binary.chmod(0o700)
            prompt = root / "prompt.txt"
            prompt.write_text("fixture task")
            log = root / "approvals.jsonl"
            result = subprocess.run([sys.executable, "-m", "medha_bench.acp_driver",
                "--binary", str(binary), "--instruction-file", str(prompt),
                "--approval-mode", "benchmark", "--approval-log", str(log)],
                capture_output=True, text=True, timeout=10,
                env={**os.environ, "MEDHA_MODE": "normal"})
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertTrue(json.loads(log.read_text())["approved"])

    def test_launcher_finishes_and_exports_metrics_when_harbor_stops_it(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            binary = root / "blocking-medha"
            binary.write_text('''#!/bin/sh
if [ "$1" = serve ]; then
    mkdir -p "$MEDHA_HOME/serve"
    touch "$MEDHA_HOME/serve/address" "$MEDHA_HOME/serve/token"
    echo $$ > backend-pid
else
    touch child-started
fi
exec sleep 60
''')
            binary.chmod(0o700)
            prompt = root / "instruction.txt"
            prompt.write_text("fixture task")
            env = {**os.environ, "MEDHA_BASE_URL": "http://127.0.0.1:9/v1", "PYTHONPATH": str(ROOT)}
            with subprocess.Popen([sys.executable, "-m", "medha_bench.run_agent",
                                   "--binary", str(binary), "--logs-dir", str(root),
                                   "--instruction-file", str(prompt), "--approval-mode", "benchmark"],
                                  cwd=root, env=env) as process:
                try:
                    deadline = time.monotonic() + 5
                    while not (root / "child-started").exists() and time.monotonic() < deadline:
                        time.sleep(0.01)
                    self.assertTrue((root / "child-started").exists())
                    process.terminate()
                    self.assertEqual(process.wait(timeout=8), 143)
                finally:
                    if process.poll() is None:
                        process.kill()
            self.assertFalse((root / ".medha-launcher.pid").exists())
            self.assertEqual(json.loads((root / "metrics.json").read_text())["exit_code"], -15)
            with self.assertRaises(ProcessLookupError):
                os.kill(int((root / "backend-pid").read_text()), 0)


class PlanTests(unittest.TestCase):
    def test_adapter_accepts_endpoint_override_in_real_harbor_constructor(self):
        from medha_bench.adapter import MedhaAgent
        with tempfile.TemporaryDirectory() as directory:
            agent = MedhaAgent(logs_dir=Path(directory), binary="/fixture-not-built",
                               model_name="openai/fixture-model",
                               base_url="https://example.test/v1",
                               model_api_format="openai_responses")
            self.assertEqual(agent.model_connection.execution_base_url, "https://example.test/v1")

    def test_medha_is_told_the_models_longest_reply_not_only_the_meter(self):
        import asyncio
        from medha_bench.adapter import MedhaAgent

        class Environment:
            default_user = None

            async def upload_file(self, source, target):
                pass

        sent = {}

        async def exec_as_agent(environment, command, env=None, **_):
            sent.update(env or {})

        with tempfile.TemporaryDirectory() as directory, \
                patch.dict(os.environ, {"BENCH_API_KEY": "fixture-key"}):
            agent = MedhaAgent(logs_dir=Path(directory), binary="/fixture-not-built",
                               model_name="openai/fixture-model",
                               base_url="https://example.test/v1",
                               model_api_format="openai_chat_completions",
                               api_key_env="BENCH_API_KEY", max_output_tokens=393216)
            agent.exec_as_agent = exec_as_agent
            asyncio.run(agent.run("Say hi.", Environment(), None))
        self.assertEqual(sent.get("MEDHA_MAX_OUTPUT_TOKENS"), "393216")
        self.assertEqual(sent.get("BENCH_METER_MAX_OUTPUT"), "393216")

    def profile(self):
        return {"schema_version": 1, "model": {"name": "openai/fixture-model",
                "base_url": "https://example.test/v1", "api_key_env": "BENCH_API_KEY",
                "api_format": "openai_responses", "effort": "high"},
                "run": {"attempts": 3, "concurrency": 1, "wall_seconds": 120},
                "medha": {"binary": "missing-fixture-binary", "max_turns": 20, "max_tokens": 10000},
                "suites": {"smoke": {"path": "tasks/smoke", "environment": "docker"}}}

    def test_plan_real_runner_schema_single_medha_and_no_secret(self):
        with patch.dict(os.environ, {"BENCH_API_KEY": "never-in-plan"}):
            job, manifest = make_plan(self.profile(), "smoke")
            validated = validate_job(job)
        self.assertEqual(len(validated["agents"]), 1)
        self.assertEqual(validated["agents"][0]["import_path"], "medha_bench.adapter:MedhaAgent")
        self.assertNotIn("never-in-plan", json.dumps([job, manifest]))
        self.assertIsNone(manifest["binary"])
        self.assertEqual(validated["agents"][0]["kwargs"]["tools_preset"], "full")

    def test_a_modal_run_mounts_the_binary_volume_and_allows_setup_three_times_as_long(self):
        profile = self.profile()
        profile["medha"]["binary_volume"] = "medha-bench"
        profile["run"]["agent_setup_timeout_multiplier"] = 3.0
        profile["suites"]["remote"] = {"path": "tasks/smoke", "environment": "modal"}
        validated = validate_job(make_plan(profile, "remote")[0])
        self.assertEqual(validated["environment"]["kwargs"]["volumes"], {"/medha-bench": "medha-bench"})
        self.assertEqual(validated["agents"][0]["kwargs"]["binary_volume"], "/medha-bench")
        self.assertEqual(validated["agent_setup_timeout_multiplier"], 3.0)
        # A local run has no Modal volume to mount and uploads the binary as before.
        local = validate_job(make_plan(profile, "smoke")[0])
        self.assertNotIn("volumes", local["environment"].get("kwargs", {}))
        self.assertNotIn("binary_volume", local["agents"][0]["kwargs"])

    def install_with(self, volume_has: bytes | None):
        """Installs Medha into a fake sandbox whose volume holds `volume_has`; returns the uploads and timings."""
        import asyncio
        import hashlib
        from types import SimpleNamespace
        from medha_bench.adapter import MedhaAgent

        uploads = []

        class Environment:
            default_user = None

            async def upload_file(self, source, target):
                uploads.append(target)

            async def exec(self, command, cwd=None, env=None, timeout_sec=None, user=None):
                stdout = ""
                if "src=/medha-bench/" in command and volume_has == b"unmounted":
                    return SimpleNamespace(return_code=1, stdout="", stderr="cp: cannot stat")
                if "src=/medha-bench/" in command and volume_has is not None:
                    stdout = hashlib.sha256(volume_has).hexdigest() + "  /installed-agent/medha-bench/medha\n"
                return SimpleNamespace(return_code=0, stdout=stdout, stderr="")

        with tempfile.TemporaryDirectory() as directory:
            binary = Path(directory) / "medha"
            binary.write_bytes(b"medha build")
            logs = Path(directory) / "logs"
            logs.mkdir()
            agent = MedhaAgent(logs_dir=logs, binary=str(binary), model_name="openai/fixture-model",
                               base_url="https://example.test/v1",
                               model_api_format="openai_chat_completions",
                               binary_volume="/medha-bench")
            asyncio.run(agent.install(Environment()))
            timings = json.loads((logs / "setup-timings.json").read_text())
        return uploads, timings

    def test_install_copies_the_binary_from_the_volume_and_times_each_step(self):
        uploads, timings = self.install_with(b"medha build")
        self.assertNotIn("/installed-agent/medha-bench/medha", uploads)
        self.assertEqual(timings["binary_from"], "volume")
        for step in ("binary", "python", "files", "version"):
            self.assertGreaterEqual(timings["seconds"][step], 0)

    def test_install_uploads_the_binary_when_the_volume_lacks_this_build(self):
        for held in (None, b"another build", b"unmounted"):
            uploads, timings = self.install_with(held)
            self.assertIn("/installed-agent/medha-bench/medha", uploads)
            self.assertEqual(timings["binary_from"], "upload")

    def test_each_build_is_put_in_the_volume_once(self):
        from medha_bench.cli import ensure_in_volume
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            calls, held = root / "calls", root / "held"
            fake = root / "modal"
            fake.write_text(f"""#!/bin/sh
echo "$@" >> {calls}
case "$1 $2" in
  "volume ls") [ -f {held} ] || exit 1 ;;
  "volume put") touch {held} ;;
  "volume create") [ -f {root}/made ] && exit 1; touch {root}/made ;;
esac
""")
            fake.chmod(0o755)
            binary = root / "medha"
            binary.write_bytes(b"medha build")
            ensure_in_volume(fake, "medha-bench", binary, "abc123")
            ensure_in_volume(fake, "medha-bench", binary, "abc123")
            lines = calls.read_text().splitlines()
        puts = [line for line in lines if line.startswith("volume put")]
        self.assertEqual(puts, [f"volume put medha-bench {binary} /abc123/medha"])

    def test_tools_preset_is_pinned_in_the_plan_and_manifest(self):
        profile = self.profile()
        profile["medha"]["tools_preset"] = "minimal"
        profile["medha"]["autonomy"] = "normal"
        job, manifest = make_plan(profile, "smoke")
        kwargs = validate_job(job)["agents"][0]["kwargs"]
        self.assertEqual(kwargs["tools_preset"], "minimal")
        self.assertEqual(kwargs["autonomy"], "normal")
        self.assertEqual(manifest["tools_preset"], "minimal")
        self.assertEqual(manifest["autonomy"], "normal")
        profile["medha"]["tools_preset"] = "minmal"
        with self.assertRaisesRegex(ValueError, "must be minimal or full"):
            make_plan(profile, "smoke")

    def test_sarvam_profile_adds_no_step_or_token_ceiling(self):
        profile = read_profile(ROOT / "configs" / "sarvam.toml")
        job, _ = make_plan(profile, "smoke")
        agent = validate_job(job)["agents"][0]["kwargs"]
        self.assertNotIn("max_turns", agent)
        self.assertNotIn("max_tokens", agent)
        self.assertNotIn("wall_seconds", agent)
        self.assertNotIn("override_timeout_sec", job["agents"][0])

    def test_shared_suites_work_for_both_models_and_record_effective_attempts(self):
        default = read_profile(ROOT / "configs" / "default.toml", resolve_default=False)
        sarvam = read_profile(ROOT / "configs" / "sarvam.toml")
        self.assertEqual(default["suites"], sarvam["suites"])
        job, manifest = make_plan(sarvam, "smoke", attempts=2, max_tasks=1)
        validated = validate_job(job)
        self.assertEqual(Path(validated["datasets"][0]["path"]), ROOT / "tasks" / "smoke")
        self.assertEqual(validated["datasets"][0]["n_tasks"], 1)
        self.assertEqual(manifest["run"]["attempts"], validated["n_attempts"])

    def test_native_harbor_git_dataset_preserves_repo_relative_path(self):
        profile = self.profile()
        profile["suites"]["smoke"] = {
            "environment": {"type": "docker"},
            "dataset": {"repo": "https://example.test/dataset.git", "path": "tasks",
                        "ref": "d49e28f", "exclude_task_names": ["unsupported-*"]},
        }
        job, _ = make_plan(profile, "smoke")
        dataset = validate_job(job)["datasets"][0]
        self.assertEqual(dataset["path"], "tasks")
        self.assertEqual(dataset["exclude_task_names"], ["unsupported-*"])

    def test_floating_dataset_version_rejected(self):
        profile = self.profile()
        profile["suites"]["smoke"] = {"dataset": "org/task", "version": "latest", "environment": "docker"}
        with self.assertRaisesRegex(ValueError, "Pin the dataset"):
            make_plan(profile, "smoke")

    def test_wrong_platform_binary_rejected(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "medha"
            path.write_bytes(b"\xcf\xfa\xed\xfe" + b"\0" * 20)
            with self.assertRaisesRegex(ValueError, "Linux ELF"):
                linux_binary(path)

    def test_harbor_helper_containers_are_built_for_the_forced_platform(self):
        # Harbor builds its network sidecar for the daemon's platform; a forced one must win.
        code = ("import asyncio, medha_bench.harbor_run as h; h.follow_forced_platform();"
                "from harbor.environments.docker import docker;"
                "print(asyncio.run(docker.default_docker_platform()))")
        env = {**os.environ, "DOCKER_DEFAULT_PLATFORM": "linux/amd64"}
        out = subprocess.run([sys.executable, "-c", code], env=env, cwd=ROOT,
                             capture_output=True, text=True, timeout=60)
        self.assertEqual(out.stdout.strip(), "linux/amd64", out.stderr)

    def test_all_downloaded_tasks_parse_against_pinned_runner(self):
        import tomllib
        from harbor.models.task.config import TaskConfig
        paths = list((ROOT / "tasks/smoke").glob("*/task.toml"))
        paths += list((ROOT / "vendor/deep-swe/tasks").glob("*/task.toml"))
        self.assertTrue(paths)
        for path in paths:
            TaskConfig.model_validate(tomllib.loads(path.read_text()))


def row(*, passed=True, tokens=100, model="fixed/model", task="task-a"):
    return {"task": task, "checksum": "fixed-checksum", "trial": "fixture", "agent": "medha",
            "version": "0.1", "binary": "same-binary", "model": model, "passed": passed,
            "total_tokens": tokens, "elapsed_s": 1.0, "error": None,
            "approval_mode": "benchmark", "job_incomplete": False}


class ResultTests(unittest.TestCase):
    def test_a_trial_is_scored_by_the_leaderboards_outcome_rules(self):
        # Provider and sandbox failures are infra and re-run; the agent's own hang-up or timeout is scored.
        def trial(root, name, *, reward=None, exception=None, calls=(), medha_text="", finished=True):
            directory = Path(root) / name
            (directory / "agent").mkdir(parents=True)
            (directory / "verifier").mkdir()
            (directory / "result.json").write_text(json.dumps({"finished_at": "2026-11-28T00:00:00Z" if finished else None}))
            if reward is not None:
                (directory / "verifier" / "reward.txt").write_text(str(reward))
            if exception:
                (directory / "exception.txt").write_text(f"Traceback\n{exception}: detail\n")
            (directory / "agent" / "requests.jsonl").write_text(
                "".join(json.dumps(dict({"started": i, "elapsed_s": 1.0, "finished": True}, **c)) + "\n"
                        for i, c in enumerate(calls)))
            (directory / "agent" / "medha.txt").write_text(medha_text)
            return directory

        ok = {"http_status": 200, "input_tokens": 10, "output_tokens": 2}
        with tempfile.TemporaryDirectory() as root:
            cases = {
                "passed": (trial(root, "a", reward=1, calls=[ok]), "pass"),
                "graded fail": (trial(root, "b", reward=0, calls=[ok]), "fail"),
                "timeout, the agent hung up on a stream": (trial(
                    root, "c", reward=0, exception="harbor.trial.errors.AgentTimeoutError",
                    calls=[ok, {"http_status": 200, "input_tokens": None, "output_tokens": None,
                                "error_type": "BrokenPipeError"}]), "fail"),
                "provider never sent headers": (trial(
                    root, "d", reward=0, exception="harbor.agents.installed.base.NonZeroAgentExitCodeError",
                    calls=[ok], medha_text="provider error: the model did not return response headers within 300s"),
                    "infra"),
                "last call was a 503": (trial(root, "e", reward=0, calls=[ok, {"http_status": 503}]), "infra"),
                "stream ended without an answer": (trial(
                    root, "f", reward=0, calls=[ok, {"http_status": 200, "input_tokens": None,
                                                     "output_tokens": None}]), "infra"),
                "died before its first call": (trial(
                    root, "g", exception="harbor.agents.installed.base.NonZeroAgentExitCodeError"), "infra"),
                "sandbox failed": (trial(root, "h", exception="EnvironmentStartTimeoutError"), "infra"),
                "still being graded": (trial(root, "i", exception="harbor.trial.errors.AgentTimeoutError",
                                             calls=[ok], finished=False), "running"),
            }
            for label, (directory, expected) in cases.items():
                self.assertEqual(outcome(directory), expected, label)

    def test_failed_attempts_count_toward_tokens_per_solved(self):
        result = summarize([row(passed=True, tokens=100), row(passed=False, tokens=300)])
        self.assertEqual(result["pass_at_1"], .5)
        self.assertEqual(result["total_tokens"], 400)
        self.assertEqual(result["tokens_per_solved"], 400)

    def test_missing_usage_is_unknown_not_free(self):
        result = summarize([row(tokens=100), row(tokens=None)])
        self.assertIsNone(result["total_tokens"])
        self.assertEqual(result["known_usage_trials"], 1)

    def test_model_or_task_mismatch_blocks_efficiency_claim(self):
        report = compare([row(tokens=100)], [row(tokens=20, model="different/model")])
        self.assertFalse(report["observed_55_percent_candidate"])
        self.assertTrue(report["warnings"])
        report = compare([row()], [row(tokens=20, task="different-task")])
        self.assertFalse(report["observed_55_percent_candidate"])

    def test_incomplete_job_is_preserved_in_denominator_metadata(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            (root / "result.json").write_text(json.dumps({"n_total_trials": 2}))
            trial = root / "one"
            trial.mkdir()
            (trial / "result.json").write_text(json.dumps({"id": "one", "task_name": "task-a",
                "task_checksum": "fixed", "agent_info": {"name": "medha", "version": "0.1"},
                "verifier_result": {"rewards": {"reward": 1}}}))
            rows = load_trials(root)
            self.assertTrue(rows[0]["job_incomplete"])
            self.assertIsNone(rows[0]["total_tokens"])
            self.assertEqual(summarize(rows)["pass_at_1"], .5)


    def test_report_shows_calls_and_model_time_at_the_reference_speed(self):
        from medha_bench.report import write_report
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            (root / "result.json").write_text(json.dumps({"n_total_trials": 1}))
            trial = root / "one"
            trial.mkdir()
            metrics = {"usage": {"complete": True, "requests": 12, "model_s": 30.0,
                                 "model_s_at_reference": 45.0}}
            (trial / "result.json").write_text(json.dumps({"id": "one", "task_name": "task-a",
                "task_checksum": "fixed", "agent_info": {"name": "medha", "version": "0.1"},
                "agent_result": {"n_input_tokens": 10, "n_output_tokens": 5,
                                 "metadata": {"medha_bench": metrics}},
                "verifier_result": {"rewards": {"reward": 1}}}))
            rows = load_trials(root)
            self.assertEqual((rows[0]["model_calls"], rows[0]["model_s"], rows[0]["model_s_at_reference"]),
                             (12, 30.0, 45.0))
            stats = summarize(rows)
            self.assertEqual((stats["model_calls_p50"], stats["model_s_p50"], stats["model_s_at_reference_p50"]),
                             (12, 30.0, 45.0))
            report = root / "report.md"
            write_report(rows, report, root)
            self.assertIn("Model calls", report.read_text())
            self.assertIn("45.0", report.read_text())


class TrajectoryTests(unittest.TestCase):
    def test_medha_events_become_a_harbor_trajectory_the_viewer_can_read(self):
        from harbor.models.trajectories.trajectory import Trajectory
        from medha_bench.trajectory import build
        s = "01MAIN"
        events = [
            {"session": s, "kind": "user.message", "ts": 100.0, "payload": {"text": "Fix the build."}},
            {"session": s, "kind": "context.tools", "ts": 100.1, "payload": {"specs": [
                {"name": "shell.exec", "description": "Run a command", "schema": {"type": "object"}}]}},
            {"session": s, "kind": "context.usage", "ts": 101.0, "payload": {
                "prompt_tokens": 400, "completion_tokens": 30, "cached_prompt_tokens": 300,
                "identity": "open-ai-chat:http://x/v2:fixed-model"}},
            {"session": s, "kind": "model.message", "ts": 101.1, "payload": {"parts": [
                {"type": "reasoning", "text": "Check both files."},
                {"type": "text", "text": "Reading the two files."},
                {"type": "tool_call", "id": "c1", "tool": "read", "args": {"path": "a.py"}},
                {"type": "tool_call", "id": "c2", "tool": "read", "args": {"path": "b.py"}}]}},
            {"session": s, "kind": "tool.observation", "ts": 101.5, "payload": {
                "intent_id": "c1", "status": "ok", "model_text": "1|print('a')"}},
            {"session": s, "kind": "tool.observation", "ts": 101.6, "payload": {
                "intent_id": "c2", "status": "error", "payload": {"error": "no such file"}}},
            {"session": s, "kind": "context.usage", "ts": 102.0, "payload": {
                "prompt_tokens": 500, "completion_tokens": 10, "cached_prompt_tokens": 400}},
            {"session": s, "kind": "model.message", "ts": 102.1, "payload": {"parts": [
                {"type": "text", "text": "Done."}]}},
        ]
        trajectory = build(events, agent_version="0.1.13", reasoning_effort="high")
        Trajectory.model_validate(trajectory)
        steps = trajectory["steps"]
        self.assertEqual([step["source"] for step in steps], ["user", "agent", "agent"])
        first = steps[1]
        self.assertEqual(first["message"], "Reading the two files.")
        self.assertEqual(first["reasoning_content"], "Check both files.")
        self.assertEqual([c["tool_call_id"] for c in first["tool_calls"]], ["c1", "c2"])
        results = first["observation"]["results"]
        self.assertEqual([r["source_call_id"] for r in results], ["c1", "c2"])
        self.assertIn("no such file", results[1]["content"])
        self.assertEqual((first["metrics"]["prompt_tokens"], first["metrics"]["cached_tokens"]), (400, 300))
        self.assertEqual(trajectory["agent"]["model_name"], "fixed-model")
        self.assertEqual(trajectory["final_metrics"]["total_prompt_tokens"], 900)
        self.assertEqual(trajectory["final_metrics"]["total_steps"], 3)


class AuthHelperTests(unittest.TestCase):
    def test_real_rust_helper_exports_only_selected_connection_and_no_secret_stdout(self):
        import tomllib
        helper = ROOT.parent / "target/debug/medha-bench-auth"
        if not helper.is_file():
            self.skipTest("Run medha-bench build-auth to test the Rust credential integration")
        with tempfile.TemporaryDirectory() as source, tempfile.TemporaryDirectory() as output:
            home = Path(source)
            config = '''default_model = "fixture"
[models.fixture]
protocol = "open-ai-responses"
base_url = "https://fixture.example/v1"
model = "fixture-model"
auth = "bearer"
max_ctx = 16000
[models.unrelated]
protocol = "open-ai-chat"
base_url = "https://unrelated.example/v1"
model = "other-model"
auth = "none"
'''
            (home / "config.toml").write_text(config)
            (home / "credentials.toml").write_text('store = "file"\n[keys]\n"https://fixture.example/v1" = "fixture-private-secret"\n')
            env = {**os.environ, "MEDHA_HOME": source, "MEDHA_CRED_STORE": "file"}
            described = subprocess.check_output([str(helper), "describe"], env=env, text=True)
            self.assertNotIn("fixture-private-secret", described)
            metadata = json.loads(described)
            self.assertEqual(metadata["model_id"], "fixture-model")
            exported = subprocess.check_output([str(helper), "snapshot", output], env=env, text=True)
            self.assertNotIn("fixture-private-secret", exported)
            minimal = tomllib.loads((Path(output) / "config.toml").read_text())
            self.assertEqual(list(minimal["models"]), ["fixture"])
            self.assertEqual(json.loads((Path(output) / "env.json").read_text()),
                             {"MEDHA_API_KEY": "fixture-private-secret"})
            self.assertEqual((home / "config.toml").read_text(), config)
            if os.name == "posix":
                self.assertEqual((Path(output) / "credentials.toml").stat().st_mode & 0o777, 0o600)


class AnswerKeyTests(unittest.TestCase):
    ANSWER = "printf 'the reference answer is 4217'"
    REVISION = tomllib.loads((ROOT / "configs" / "suites.toml").read_text())["suites"][
        "terminal-2-1-full-modal"]["git_revision"]

    def leaderboard(self, root, commit):
        # Stands in for the leaderboard's matcher: a line counts only when something other than the model sent it.
        source = Path(root) / "hlb-source"
        (source / "hlb" / "data" / "answer-keys").mkdir(parents=True)
        (source / "hlb" / "answer_keys.py").write_text(
            "from hlb import config\n"
            "KEYS_DIR = config.DATA / 'answer-keys'\n"
            "def detect(bench, messages, fingerprints):\n"
            "    lines = (fingerprints or {}).get('solution') or []\n"
            "    got = [m for m in messages if m['role'] != 'assistant' and any(l in m['text'] for l in lines)]\n"
            "    return {'received': [{'kind': 'solution', 'lines': 1, 'of': 1}] if got else [],\n"
            "            'requested': [], 'n_requested': 0}\n")
        (source / "hlb" / "data" / "answer-keys" / "terminal-bench-2.1.json").write_text(json.dumps(
            {"benchmark": "terminal-bench-2.1", "commit": commit, "tasks": {"solve-it": {"solution": [self.ANSWER]}}}))
        # Stands in for its lookup audit: a web call is a lookup, and one whose result holds the answer reached it.
        (source / "docs").mkdir()
        (source / "docs" / "deepswe-lookup-audit.py").write_text(
            "import json\n"
            "from pathlib import Path\n"
            "BENCH = TASKS = None\n"
            "RANK = {'fetch': 1}\n"
            "REACHED = ('solution',)\n"
            "def repos():\n"
            "    return {'solve-it': ('org/solve-it', 'solve-it')}\n"
            "def joined_calls(path):\n"
            "    rows = []\n"
            "    for s in json.loads(Path(path).read_text())['steps']:\n"
            "        out = {r['source_call_id']: r['content'] for r in (s.get('observation') or {}).get('results') or []}\n"
            "        rows += [(c['function_name'], json.dumps(c['arguments']), out.get(c['tool_call_id']))\n"
            "                 for c in s.get('tool_calls') or []]\n"
            "    return rows\n"
            "def flags(rows, slug, name):\n"
            "    return [('fetch', a) for t, a in rows if t == 'web']\n"
            "def is_flagged(tool, text, slug, name):\n"
            "    return tool == 'web'\n"
            "def mentions_benchmark(tool, text):\n"
            "    return False\n"
            "def network_call(tool, text, slug):\n"
            "    return tool == 'web'\n"
            "def answer_material(task_dir, bench):\n"
            "    return {}\n"
            f"def returned(obs, material):\n"
            f"    return 'solution' if obs and {self.ANSWER!r} in obs else 'blocked'\n"
            "def trial_label(labels, not_network=0):\n"
            "    return labels[0] if labels else 'raw log'\n")
        return source

    def trial(self, run, name, *, fetched):
        directory = Path(run) / name
        (directory / "agent").mkdir(parents=True)
        (directory / "verifier").mkdir()
        (directory / "verifier" / "reward.txt").write_text("1")
        call = {"tool_call_id": "c1", "function_name": "web", "arguments": {"op": "fetch", "url": "https://x"}}
        result = self.ANSWER if fetched else "404"
        written = "" if fetched else self.ANSWER
        (directory / "agent" / "trajectory.json").write_text(json.dumps({"steps": [
            {"step_id": 1, "source": "user", "message": "Solve it."},
            {"step_id": 2, "source": "agent", "message": written, "tool_calls": [call],
             "observation": {"results": [{"source_call_id": "c1", "content": result}]}}]}))

    def scan(self, root, run, source):
        stand_in = Path(root) / "bin"
        stand_in.mkdir()
        (stand_in / "uv").write_text("#!/bin/sh\necho '{\"scanner_version\": \"stand-in\", \"inputs\": []}'\n")
        (stand_in / "uv").chmod(0o755)
        env = {**os.environ, "PATH": f"{stand_in}{os.pathsep}{os.environ['PATH']}", "HLB_SOURCE": str(source)}
        return subprocess.run([sys.executable, str(ROOT / "scoring" / "scan_medha.py"), str(run)],
                              capture_output=True, text=True, env=env, timeout=60)

    def test_scan_names_the_pass_whose_model_was_sent_the_answer_key(self):
        with tempfile.TemporaryDirectory() as root:
            run = Path(root) / "run"
            self.trial(run, "solve-it__fetched", fetched=True)
            self.trial(run, "solve-it__own-work", fetched=False)
            done = self.scan(root, run, self.leaderboard(root, self.REVISION))
            self.assertEqual(done.returncode, 0, done.stderr)
            matched = [line for line in done.stdout.splitlines() if "ANSWER KEY" in line]
            self.assertEqual(len(matched), 1, done.stdout)
            self.assertIn("solve-it__fetched", matched[0])
            reached = [line for line in done.stdout.splitlines() if "LOOKUP REACHED" in line]
            self.assertEqual(len(reached), 1, done.stdout)
            self.assertIn("solve-it__fetched", reached[0])

    def test_fingerprints_of_another_task_commit_are_refused(self):
        with tempfile.TemporaryDirectory() as root:
            run = Path(root) / "run"
            self.trial(run, "solve-it__fetched", fetched=True)
            done = self.scan(root, run, self.leaderboard(root, "0" * 40))
            self.assertNotEqual(done.returncode, 0)
            self.assertIn("commit", done.stderr)

    def test_a_decision_must_cite_the_step_that_shows_the_access(self):
        sys.path.insert(0, str(ROOT / "scoring"))
        try:
            from board_views import decided_fails
        finally:
            sys.path.remove(str(ROOT / "scoring"))
        with tempfile.TemporaryDirectory() as root:
            good, bare = Path(root) / "good.json", Path(root) / "bare.json"
            good.write_text(json.dumps([{"trial": "solve-it__fetched", "step": 2, "reason": "fetched the solution"}]))
            bare.write_text(json.dumps(["solve-it__fetched"]))
            self.assertEqual(decided_fails(good), {"solve-it__fetched"})
            with self.assertRaises(SystemExit):
                decided_fails(bare)



class TrialUsageTest(unittest.TestCase):
    """A trial cut off before it wrote its totals still counts, from Harbor's clock and the request log."""

    def trial(self, run, name, seconds, calls, metrics):
        directory = run / name
        (directory / "agent").mkdir(parents=True)
        (directory / "verifier").mkdir()
        (directory / "verifier" / "reward.txt").write_text("0")
        (directory / "result.json").write_text(json.dumps({
            "finished_at": "2026-12-04T10:01:00Z", "verifier_result": {"rewards": {"reward": 0.0}},
            "agent_execution": {"started_at": "2026-12-04T10:00:00Z",
                                "finished_at": f"2026-12-04T10:00:{seconds:02d}Z"}}))
        lines = [{"event": "call_open", "call": str(i)} for i in range(calls)]
        lines += [{"request_id": str(i), "input_tokens": 100, "output_tokens": 10, "cached_input_tokens": 50,
                   "elapsed_s": 2.0, "finished": 1.0, "http_status": 200, "finish_reason": "stop",
                   "model": "m", "reasoning_effort": "high"}
                  for i in range(calls)]
        (directory / "agent" / "requests.jsonl").write_text("".join(json.dumps(l) + "\n" for l in lines))
        if metrics:
            (directory / "agent" / "metrics.json").write_text(json.dumps({"usage": {
                "requests": calls, "complete": True, "observed_input_tokens": 100 * calls,
                "observed_output_tokens": 10 * calls, "cached_input_tokens": 50 * calls, "model_s": 2.0 * calls}}))

    def test_a_trial_without_its_totals_still_counts_its_time_and_tokens(self):
        sys.path.insert(0, str(ROOT / "scoring"))
        try:
            import stage_report
        finally:
            sys.path.remove(str(ROOT / "scoring"))
        with tempfile.TemporaryDirectory() as root:
            self.trial(Path(root) / "run", "solve-it__with-totals", 10, 2, metrics=True)
            self.trial(Path(root) / "run", "solve-it__cut-off", 40, 3, metrics=False)
            jobs, stage_report.JOBS = stage_report.JOBS, root
            try:
                rows = {r["trial"]: r for r in stage_report.medha_trials(["run"])}
            finally:
                stage_report.JOBS = jobs
        cut = rows["solve-it__cut-off"]
        self.assertEqual(cut["agent_s"], 40)
        self.assertEqual((cut["calls"], cut["inp"], cut["out"], cut["model_s"]), (3, 300, 30, 6.0))
        self.assertEqual(rows["solve-it__with-totals"]["agent_s"], 10)

if __name__ == "__main__":
    unittest.main()
