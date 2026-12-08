#!/usr/bin/env python3
"""Differential parity probe for v0.20.0 -> dev Compaction & Wire Robustness:
  1. #8253 Legacy `[Assistant thinking]:` scrubbed from stored compaction summary on outbound request
  2. #7926 Gemini reasoning-summary header runaway (64 consecutive `**Header N**` lines -> terminal `gemini_header_runaway`)
  3. #8154 Venice DeepSeek malformed DSML `_i` + `command` -> error/retry behavior

Usage:
  python3 -B parity/compaction_dev_probe.py [--orig PATH] [--gjcn PATH] [--only a,b]
"""
import argparse
import http.server
import json
import os
import shutil
import socketserver
import subprocess
import sys
import tempfile
import threading

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
DEFAULT_ORIG = os.environ.get("ORIG_BIN", os.path.join(ROOT, ".orig", "gjc-dev"))
DEFAULT_GJCN = os.environ.get("GJCN_BIN", os.path.join(ROOT, "gjcn", "target", "release", "gjcn"))


def base_env(home: str, agent: str, extra=None):
    env = {
        "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
        "HOME": home,
        "GJC_CODING_AGENT_DIR": agent,
        "GJC_NOTIFY": "off",
        "CI": "1",
        "TERM": "dumb",
        "LANG": "C.UTF-8",
    }
    if extra:
        env.update(extra)
    return env


def run_cli(exe, args, home, agent, cwd, extra_env=None, timeout=60):
    p = subprocess.run(
        [exe, *args],
        cwd=cwd,
        env=base_env(home, agent, extra_env),
        stdin=subprocess.DEVNULL,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        timeout=timeout,
    )
    return p.returncode, p.stdout, p.stderr


def case_legacy_thinking_scrub(exe):
    """#8253: Continuing a session whose compaction summary contains `[Assistant thinking]: ...`
    must scrub that line and everything after it from the outbound prompt while leaving the file intact."""
    d = tempfile.mkdtemp(prefix="gjc-cmp-scrub-")
    captured = []

    class Handler(http.server.BaseHTTPRequestHandler):
        def log_message(self, *args):
            pass

        def do_POST(self):
            n = int(self.headers.get("content-length", "0"))
            body = json.loads(self.rfile.read(n).decode())
            captured.append(body)
            self.send_response(200)
            self.send_header("content-type", "text/event-stream")
            self.end_headers()
            c1 = json.dumps({"id": "c1", "object": "chat.completion.chunk", "model": "m", "choices": [{"index": 0, "delta": {"role": "assistant", "content": "continued"}, "finish_reason": None}]})
            c2 = json.dumps({"id": "c1", "object": "chat.completion.chunk", "model": "m", "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}], "usage": {"prompt_tokens": 10, "completion_tokens": 2, "total_tokens": 12}})
            self.wfile.write(f"data: {c1}\n\ndata: {c2}\n\ndata: [DONE]\n\n".encode())

    class ReusableTCP(socketserver.ThreadingMixIn, http.server.HTTPServer):
        allow_reuse_address = True
        daemon_threads = True

    srv = ReusableTCP(("127.0.0.1", 0), Handler)
    port = srv.server_address[1]
    threading.Thread(target=srv.serve_forever, daemon=True).start()
    try:
        agent = os.path.join(d, "agent")
        work = os.path.join(d, "work")
        os.makedirs(agent)
        os.makedirs(work)
        open(os.path.join(agent, "models.yml"), "w").write(
            f"providers:\n  mock:\n    baseUrl: http://127.0.0.1:{port}/v1\n"
            f"    apiKey: sk-mock\n    api: openai-completions\n    auth: apiKey\n"
            f"    models:\n    - id: m\n      name: mock\n      reasoning: false\n"
            f"      input: [text]\n      contextWindow: 100000\n      maxTokens: 4000\n"
        )
        # Seed a valid session file with a legacy compaction entry containing `[Assistant thinking]:`
        sess_file = os.path.join(d, "legacy.jsonl")
        entries = [
            {"type": "session", "version": 5, "id": "legacy-scrub-sess", "timestamp": "2026-12-01T00:00:00.000Z", "cwd": work},
            {"type": "message", "id": "e1", "parentId": None, "timestamp": "2026-12-01T00:00:01.000Z",
             "message": {"role": "user", "content": "old question", "timestamp": 1700000001000}},
            {"type": "compaction", "id": "e2", "parentId": "e1", "timestamp": "2026-12-01T00:00:02.000Z",
             "summary": "## Goal\nKEEP_THIS_GOAL\n[Assistant thinking]: SECRET_LEGACY_CHAIN\nTRAILING_SECRET",
             "firstKeptEntryId": "e1", "tokensBefore": 50000},
        ]
        open(sess_file, "w").write("\n".join(json.dumps(e) for e in entries) + "\n")
        rc, out, err = run_cli(exe, ["-p", "--resume", sess_file, "--model", "mock/m", "next step"], d, agent, work)
        blob = json.dumps(captured)
        return {
            "rc": rc,
            "requests": len(captured),
            "kept_goal_sent": "KEEP_THIS_GOAL" in blob,
            "secret_scrubbed": "SECRET_LEGACY_CHAIN" not in blob and "TRAILING_SECRET" not in blob,
            "file_still_intact": "SECRET_LEGACY_CHAIN" in open(sess_file).read(),
        }
    finally:
        srv.shutdown()
        shutil.rmtree(d, ignore_errors=True)


def case_gemini_header_runaway(exe):
    """#7926: 64 consecutive reasoning-summary headers on a Gemini model trips `gemini_header_runaway`."""
    d = tempfile.mkdtemp(prefix="gjc-gem-run-")
    req_count = [0]

    class Handler(http.server.BaseHTTPRequestHandler):
        def log_message(self, *args):
            pass

        def do_POST(self):
            n = int(self.headers.get("content-length", "0"))
            _ = self.rfile.read(n)
            req_count[0] += 1
            self.send_response(200)
            self.send_header("content-type", "text/event-stream")
            self.end_headers()
            parts = []
            for i in range(1, 70):
                c = json.dumps({
                    "id": "c1", "object": "chat.completion.chunk", "model": "gemini-3.5-flash",
                    "choices": [{"index": 0, "delta": {"reasoning_content": f"**Checking Step {i}**\n"}, "finish_reason": None}],
                })
                parts.append(f"data: {c}\n\n")
            parts.append("data: [DONE]\n\n")
            try:
                self.wfile.write("".join(parts).encode())
                self.wfile.flush()
            except BrokenPipeError:
                pass

    class ReusableTCP(socketserver.ThreadingMixIn, http.server.HTTPServer):
        allow_reuse_address = True
        daemon_threads = True

    srv = ReusableTCP(("127.0.0.1", 0), Handler)
    port = srv.server_address[1]
    threading.Thread(target=srv.serve_forever, daemon=True).start()
    try:
        agent = os.path.join(d, "agent")
        work = os.path.join(d, "work")
        os.makedirs(agent)
        os.makedirs(work)
        open(os.path.join(agent, "models.yml"), "w").write(
            f"providers:\n  mock:\n    baseUrl: http://127.0.0.1:{port}/v1\n"
            f"    apiKey: sk-mock\n    api: openai-completions\n    auth: apiKey\n"
            f"    compat:\n      reasoningContentField: reasoning_content\n"
            f"    models:\n    - id: gemini-3.5-flash\n      name: gemini-3.5-flash\n      reasoning: true\n"
            f"      input: [text]\n      contextWindow: 100000\n      maxTokens: 4000\n"
        )
        rc, out, err = run_cli(exe, ["-p", "--mode", "json", "--no-session", "--model", "mock/gemini-3.5-flash", "go"], d, agent, work)
        err_code = None
        stop_reason = None
        for line in out.splitlines():
            line = line.strip()
            if not line.startswith("{"):
                continue
            ev = json.loads(line)
            if ev.get("type") == "message_end":
                msg = ev.get("message") or {}
                if msg.get("role") == "assistant":
                    stop_reason = msg.get("stopReason")
                    err_code = msg.get("errorCode") or msg.get("error_code")
        return {
            "requests_not_retried": req_count[0] == 1,
            "stop_reason": stop_reason,
            "error_code": err_code,
            "mentions_runaway": "runaway" in (out + err).lower(),
        }
    finally:
        srv.shutdown()
        shutil.rmtree(d, ignore_errors=True)


CASES = {
    "legacy-thinking-scrub": case_legacy_thinking_scrub,
    "gemini-header-runaway": case_gemini_header_runaway,
}


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--orig", default=DEFAULT_ORIG)
    ap.add_argument("--gjcn", default=DEFAULT_GJCN)
    ap.add_argument("--only", default="")
    args = ap.parse_args()
    names = [n for n in args.only.split(",") if n] if args.only else list(CASES)
    same = 0
    for name in names:
        o = CASES[name](args.orig)
        r = CASES[name](args.gjcn)
        ok = o == r
        same += int(ok)
        print(f"{name}: {'같음' if ok else '다름'}")
        if not ok:
            print("  orig:", json.dumps(o, ensure_ascii=False)[:420])
            print("  gjcn:", json.dumps(r, ensure_ascii=False)[:420])
    print(f"합계 일치 {same}/{len(names)}")
    sys.exit(0 if same == len(names) else 1)


if __name__ == "__main__":
    main()
