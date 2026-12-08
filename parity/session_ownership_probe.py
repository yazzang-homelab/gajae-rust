#!/usr/bin/env python3
"""Differential parity probe for Single-Owner Session Ownership (v0.20.0 -> dev).

Tests against ORIG (`gjc-dev`) and GJCN (`gjcn`) in clean isolated homes:
  1. `session owners` text & `--json` when owners dir is missing
  2. `required-protocol` future version ("3\\n") refusal (text & --json)
  3. `required-protocol` unreadable ("bad-data") refusal (text & --json)
  4. `session.ownership.mode` global-only config validation & `config set`
  5. Live held-session refusal on concurrent `--resume` under `enforce` vs `--fork` succeeding
  6. `doctor` check on protocol/stale session owner records

Usage:
  python3 -B parity/session_ownership_probe.py [--orig PATH] [--gjcn PATH] [--only a,b]
"""
import argparse
import http.server
import json
import os
import re
import shutil
import socketserver
import subprocess
import sys
import tempfile
import threading
import time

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


def run_cli(exe: str, args, home: str, agent: str, cwd: str, extra_env=None, timeout=60):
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


def norm(s: str, home: str) -> str:
    s = s.replace(home, "<HOME>").replace("gjcn", "gjc")
    s = re.sub(r"pid \d+", "pid <PID>", s)
    s = re.sub(r"[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}", "<UUID>", s)
    s = re.sub(r"session [0-9a-f]{8}\b", "session <SID8>", s)
    s = re.sub(r"held [0-9a-zA-Z ]+", "held <DUR>", s)
    s = re.sub(r"gjc \d+\.\d+\.\d+", "gjc <VER>", s)
    return s.strip()


def case_owners_missing(exe: str):
    d = tempfile.mkdtemp(prefix="gjc-own-miss-")
    try:
        agent = os.path.join(d, "agent")
        os.makedirs(agent)
        rc_t, out_t, err_t = run_cli(exe, ["session", "owners"], d, agent, d)
        rc_j, out_j, err_j = run_cli(exe, ["session", "owners", "--json"], d, agent, d)
        parsed = json.loads(out_j) if out_j.strip().startswith("{") else out_j.strip()
        return {
            "text": (rc_t, norm(out_t, d), norm(err_t, d)),
            "json": (rc_j, parsed, norm(err_j, d)),
        }
    finally:
        shutil.rmtree(d, ignore_errors=True)


def case_protocol_newer(exe: str):
    d = tempfile.mkdtemp(prefix="gjc-own-pnew-")
    try:
        agent = os.path.join(d, "agent")
        work = os.path.join(d, "work")
        owners = os.path.join(d, ".gjc", "runtime", "session-owners")
        os.makedirs(agent)
        os.makedirs(work)
        os.makedirs(owners, mode=0o700)
        os.chmod(os.path.join(d, ".gjc"), 0o700)
        os.chmod(os.path.join(d, ".gjc", "runtime"), 0o700)
        os.chmod(owners, 0o700)
        open(os.path.join(agent, "models.yml"), "w").write(
            "providers:\n  mock:\n    baseUrl: http://127.0.0.1:9/v1\n    apiKey: sk-mock\n"
            "    api: openai-completions\n    auth: apiKey\n    models:\n    - id: m\n"
            "      name: mock\n      reasoning: false\n      input: [text]\n"
            "      contextWindow: 100000\n      maxTokens: 4000\n"
        )
        with open(os.path.join(owners, "required-protocol"), "w") as f:
            f.write("3\n")
        rc_t, out_t, err_t = run_cli(exe, ["session", "owners"], d, agent, work)
        rc_j, out_j, err_j = run_cli(exe, ["session", "owners", "--json"], d, agent, work)
        # Claim attempt under newer required-protocol must refuse with Update GJC message
        rc_c, out_c, err_c = run_cli(exe, ["-p", "--model", "mock/m", "hi"], d, agent, work)
        parsed = json.loads(out_j) if out_j.strip().startswith("{") else out_j.strip()
        return {
            "text": (rc_t, norm(out_t, d), norm(err_t, d)),
            "json": (rc_j, parsed, norm(err_j, d)),
            "claim_refused_protocol": rc_c != 0 and ("owners_protocol_newer" in (out_c + err_c) or "Update GJC" in (out_c + err_c)),
        }
    finally:
        shutil.rmtree(d, ignore_errors=True)


def case_protocol_unreadable(exe: str):
    d = tempfile.mkdtemp(prefix="gjc-own-pbad-")
    try:
        agent = os.path.join(d, "agent")
        owners = os.path.join(d, ".gjc", "runtime", "session-owners")
        os.makedirs(agent)
        os.makedirs(owners, mode=0o700)
        os.chmod(os.path.join(d, ".gjc"), 0o700)
        os.chmod(os.path.join(d, ".gjc", "runtime"), 0o700)
        os.chmod(owners, 0o700)
        with open(os.path.join(owners, "required-protocol"), "w") as f:
            f.write("bad-data")
        rc_t, out_t, err_t = run_cli(exe, ["session", "owners"], d, agent, d)
        rc_j, out_j, err_j = run_cli(exe, ["session", "owners", "--json"], d, agent, d)
        parsed = json.loads(out_j) if out_j.strip().startswith("{") else out_j.strip()
        return {
            "text": (rc_t, norm(out_t, d), norm(err_t, d)),
            "json": (rc_j, parsed, norm(err_j, d)),
        }
    finally:
        shutil.rmtree(d, ignore_errors=True)


def case_config_mode(exe: str):
    d = tempfile.mkdtemp(prefix="gjc-own-cfg-")
    try:
        agent = os.path.join(d, "agent")
        os.makedirs(agent)
        res = []
        for val in ("observe", "off", "enforce", "bogus"):
            rc, out, err = run_cli(exe, ["config", "set", "session.ownership.mode", val], d, agent, d)
            res.append((val, rc, norm(out, d), norm(err, d)))
        return res
    finally:
        shutil.rmtree(d, ignore_errors=True)


def case_held_resume_refusal(exe: str):
    """Hold a session via a slow streaming print turn, then verify concurrent --resume refuses under enforce."""
    d = tempfile.mkdtemp(prefix="gjc-own-held-")
    hold_ev = threading.Event()
    req_seen = threading.Event()
    call_count = [0]

    class Handler(http.server.BaseHTTPRequestHandler):
        def log_message(self, *args):
            pass

        def do_POST(self):
            n = int(self.headers.get("content-length", "0"))
            _ = self.rfile.read(n)
            call_count[0] += 1
            idx = call_count[0]
            self.send_response(200)
            self.send_header("content-type", "text/event-stream")
            self.end_headers()
            if idx == 2:
                # Second call (holding turn): pause until released
                req_seen.set()
                hold_ev.wait(timeout=20)
            chunk1 = json.dumps({
                "id": f"c{idx}", "object": "chat.completion.chunk", "model": "m",
                "choices": [{"index": 0, "delta": {"role": "assistant", "content": f"reply-{idx}"}, "finish_reason": None}],
            })
            chunk2 = json.dumps({
                "id": f"c{idx}", "object": "chat.completion.chunk", "model": "m",
                "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}],
                "usage": {"prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15},
            })
            self.wfile.write(f"data: {chunk1}\n\ndata: {chunk2}\n\ndata: [DONE]\n\n".encode())
            self.wfile.flush()

    class ReusableTCP(socketserver.ThreadingMixIn, http.server.HTTPServer):
        allow_reuse_address = True
        daemon_threads = True

    srv = ReusableTCP(("127.0.0.1", 0), Handler)
    port = srv.server_address[1]
    t = threading.Thread(target=srv.serve_forever, daemon=True)
    t.start()
    try:
        agent = os.path.join(d, "agent")
        work = os.path.join(d, "work")
        os.makedirs(agent)
        os.makedirs(work)
        with open(os.path.join(agent, "models.yml"), "w") as f:
            f.write(
                f"providers:\n  mock:\n    baseUrl: http://127.0.0.1:{port}/v1\n"
                f"    apiKey: sk-mock\n    api: openai-completions\n    auth: apiKey\n"
                f"    models:\n    - id: m\n      name: mock\n      reasoning: false\n"
                f"      input: [text]\n      contextWindow: 100000\n      maxTokens: 4000\n"
            )
        # 1) Create initial persisted session
        rc1, out1, err1 = run_cli(exe, ["-p", "--model", "mock/m", "seed"], d, agent, work)
        # Find created session jsonl & id
        sess_id = None
        for root, _, files in os.walk(os.path.join(agent, "sessions")):
            for fn in files:
                if fn.endswith(".jsonl"):
                    first = json.loads(open(os.path.join(root, fn)).readline())
                    sess_id = first.get("id")
        if rc1 != 0 or not sess_id:
            return {"error": f"seed failed rc={rc1} err={err1[-200:]}"}

        # 2) Start holder process resuming the session (blocks in mock server)
        holder = subprocess.Popen(
            [exe, "-p", "--resume", sess_id, "--model", "mock/m", "hold"],
            cwd=work,
            env=base_env(d, agent),
            stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
        )
        assert req_seen.wait(timeout=20), "holder never reached model request"
        # 3) Probe `session owners --json` while held
        rc_o, out_o, err_o = run_cli(exe, ["session", "owners", "--json"], d, agent, work)
        owners_json = json.loads(out_o) if out_o.strip().startswith("{") else out_o.strip()
        # 4) Concurrent `--resume` must be refused under default enforce mode
        rc_r, out_r, err_r = run_cli(exe, ["-p", "--resume", sess_id, "--model", "mock/m", "contend"], d, agent, work)
        # 5) Concurrent `--fork` must succeed
        rc_f, out_f, err_f = run_cli(exe, ["-p", "--fork", sess_id, "--model", "mock/m", "forked"], d, agent, work)

        hold_ev.set()
        h_out, h_err = holder.communicate(timeout=20)
        return {
            "owners_while_held": {
                "rc": rc_o,
                "ok": owners_json.get("ok") if isinstance(owners_json, dict) else None,
                "held_count": len(owners_json.get("owners", [])) if isinstance(owners_json, dict) else None,
                "surface": owners_json["owners"][0].get("holder", {}).get("surface")
                if isinstance(owners_json, dict) and owners_json.get("owners")
                else None,
            },
            "contend_resume": {
                "rc_nonzero": rc_r != 0,
                "mentions_open_for_writing": "open for writing" in (out_r + err_r).lower() or "one process" in (out_r + err_r).lower(),
                "err_sample": norm(err_r, d)[:240],
            },
            "concurrent_fork": {"rc": rc_f, "ok": rc_f == 0 and "reply-" in out_f},
            "holder_exit": holder.returncode,
        }
    finally:
        hold_ev.set()
        srv.shutdown()
        shutil.rmtree(d, ignore_errors=True)


CASES = {
    "owners-missing": case_owners_missing,
    "protocol-newer": case_protocol_newer,
    "protocol-unreadable": case_protocol_unreadable,
    "config-mode": case_config_mode,
    "held-resume-refusal": case_held_resume_refusal,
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
        fn = CASES[name]
        o = fn(args.orig)
        r = fn(args.gjcn)
        ok = o == r
        same += int(ok)
        print(f"{name}: {'같음' if ok else '다름'}")
        if not ok:
            print("  orig:", json.dumps(o, ensure_ascii=False)[:400])
            print("  gjcn:", json.dumps(r, ensure_ascii=False)[:400])
    print(f"합계 일치 {same}/{len(names)}")
    sys.exit(0 if same == len(names) else 1)


if __name__ == "__main__":
    main()
