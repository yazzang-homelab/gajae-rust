#!/usr/bin/env python3
"""Differential parity probe for v0.20.0 -> dev AI provider & model updates:
  1. New provider presets (standardcompute, uberllm, requesty, llmtr, worldrouter, teamorouter)
  2. Catalog sync: Claude Fable 5.2 (#7778), GPT-6.2 Astra/Sol (#7862), Gemini 4 Carbon (#7755),
     and removal of google-antigravity & google-gemini-cli (#8197)
  3. Claude Fable 5.2 API restrictions (#7778): omits temperature/top_p and does NOT send thinking disabled
  4. Stale global auth.credentialPins does not abort session startup (#8012)
  5. OpenAI Codex per-workspace ChatGPT accounts (`org:<workspace>`) in `gjc accounts list --json`

Usage:
  python3 -B parity/providers_dev_probe.py [--orig PATH] [--gjcn PATH] [--only a,b]
"""
import argparse
import http.server
import json
import os
import shutil
import socketserver
import sqlite3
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


def case_setup_presets(exe):
    d = tempfile.mkdtemp(prefix="gjc-prov-pre-")
    try:
        agent = os.path.join(d, "agent")
        os.makedirs(agent)
        rc, out, err = run_cli(exe, ["setup", "provider", "--preset", "bogus"], d, agent, d)
        text = (out + "\n" + err).lower()
        presets = ["standardcompute", "uberllm", "requesty", "llmtr", "worldrouter", "teamorouter"]
        rc_w, out_w, err_w = run_cli(exe, ["setup", "provider", "--preset", "worldrouter", "--json"], d, agent, d)
        return {
            "bogus_rc": rc,
            "present": {p: (p in text) for p in presets},
            "worldrouter_rc": rc_w,
            "worldrouter_ok": rc_w == 0 and "inference-api.worldrouter.ai" in open(os.path.join(agent, "models.yml")).read()
            if os.path.exists(os.path.join(agent, "models.yml")) else False,
        }
    finally:
        shutil.rmtree(d, ignore_errors=True)


def case_catalog_models(exe):
    d = tempfile.mkdtemp(prefix="gjc-prov-cat-")
    try:
        agent = os.path.join(d, "agent")
        os.makedirs(agent)
        env = {
            "ANTHROPIC_API_KEY": "sk-ant-test",
            "OPENAI_API_KEY": "sk-oai-test",
            "GEMINI_API_KEY": "gm-test",
            "HTTP_PROXY": "http://127.0.0.1:9",
            "HTTPS_PROXY": "http://127.0.0.1:9",
        }
        rc, out, err = run_cli(exe, ["--list-models"], d, agent, d, env)
        low = out.lower()
        return {
            "rc": rc,
            "has_fable_5_2": "claude-fable-5-2" in low,
            "has_gpt_6_2_astra": "gpt-6.2-astra" in low,
            "has_gpt_6_2_sol": "gpt-6.2-sol" in low,
            "has_gemini_4_carbon": "gemini-4-carbon" in low,
            "no_google_antigravity": "google-antigravity" not in low,
            "no_google_gemini_cli": "google-gemini-cli" not in low,
            "no_eu_fable_5_1": "eu.anthropic.claude-fable-5-1" not in low,
        }
    finally:
        shutil.rmtree(d, ignore_errors=True)


def case_fable_wire_restrictions(exe):
    d = tempfile.mkdtemp(prefix="gjc-fable-wire-")
    captured = []

    class Handler(http.server.BaseHTTPRequestHandler):
        def log_message(self, *args):
            pass

        def do_POST(self):
            n = int(self.headers.get("content-length", "0"))
            body = json.loads(self.rfile.read(n).decode())
            captured.append({"path": self.path, "body": body})
            self.send_response(200)
            self.send_header("content-type", "text/event-stream")
            self.end_headers()
            events = [
                ("message_start", {
                    "type": "message_start",
                    "message": {
                        "id": "m1", "type": "message", "role": "assistant", "model": "claude-fable-5-2",
                        "content": [], "stop_reason": None, "stop_sequence": None,
                        "usage": {"input_tokens": 10, "output_tokens": 1},
                    },
                }),
                ("content_block_start", {"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}),
                ("content_block_delta", {"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "ok"}}),
                ("content_block_stop", {"type": "content_block_stop", "index": 0}),
                ("message_delta", {"type": "message_delta", "delta": {"stop_reason": "end_turn"}, "usage": {"output_tokens": 2}}),
                ("message_stop", {"type": "message_stop"}),
            ]
            self.wfile.write("".join(f"event: {e}\ndata: {json.dumps(v)}\n\n" for e, v in events).encode())
            self.wfile.flush()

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
            f"providers:\n  anthropic:\n    baseUrl: http://127.0.0.1:{port}?sig=keepme\n"
        )
        rc, out, err = run_cli(
            exe,
            ["-p", "--no-session", "--model", "anthropic/claude-fable-5-2", "--thinking", "off", "hi"],
            d, agent, work,
            {"ANTHROPIC_API_KEY": "sk-ant-mock"},
        )
        req = captured[0] if captured else {}
        body = req.get("body") or {}
        return {
            "rc": rc,
            "query_preserved": "sig=keepme" in req.get("path", ""),
            "no_temperature": "temperature" not in body,
            "no_top_p": "top_p" not in body,
            "no_thinking_disabled": not (isinstance(body.get("thinking"), dict) and body["thinking"].get("type") == "disabled"),
        }
    finally:
        srv.shutdown()
        shutil.rmtree(d, ignore_errors=True)


def case_stale_credential_pin(exe):
    # #8012: stale global auth.credentialPins pointing at a removed row must not abort startup
    d = tempfile.mkdtemp(prefix="gjc-stale-pin-")
    captured = []

    class Handler(http.server.BaseHTTPRequestHandler):
        def log_message(self, *args):
            pass

        def do_POST(self):
            n = int(self.headers.get("content-length", "0"))
            _ = self.rfile.read(n)
            captured.append(self.path)
            self.send_response(200)
            self.send_header("content-type", "text/event-stream")
            self.end_headers()
            c1 = json.dumps({"id": "c1", "object": "chat.completion.chunk", "model": "m", "choices": [{"index": 0, "delta": {"role": "assistant", "content": "ok"}, "finish_reason": None}]})
            c2 = json.dumps({"id": "c1", "object": "chat.completion.chunk", "model": "m", "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}], "usage": {"prompt_tokens": 5, "completion_tokens": 1, "total_tokens": 6}})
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
        open(os.path.join(agent, "config.yml"), "w").write(
            "auth:\n  credentialPins:\n    anthropic: id:99999\n"
        )
        open(os.path.join(agent, "models.yml"), "w").write(
            f"providers:\n  mock:\n    baseUrl: http://127.0.0.1:{port}/v1\n"
            f"    apiKey: sk-mock\n    api: openai-completions\n    auth: apiKey\n"
            f"    models:\n    - id: m\n      name: mock\n      reasoning: false\n"
            f"      input: [text]\n      contextWindow: 100000\n      maxTokens: 4000\n"
        )
        rc, out, err = run_cli(exe, ["-p", "--no-session", "--model", "mock/m", "hi"], d, agent, work)
        return {"rc": rc, "got_reply": "ok" in out, "requests": len(captured)}
    finally:
        srv.shutdown()
        shutil.rmtree(d, ignore_errors=True)


def case_codex_workspace_accounts(exe):
    # Seed agent.db using stdlib sqlite3 with two openai-codex rows sharing email but different organizationId/organizationName
    d = tempfile.mkdtemp(prefix="gjc-codex-ws-")
    try:
        agent = os.path.join(d, "agent")
        os.makedirs(agent)
        db_path = os.path.join(agent, "agent.db")
        con = sqlite3.connect(db_path)
        con.execute(
            "CREATE TABLE auth_credentials (id INTEGER PRIMARY KEY AUTOINCREMENT, provider TEXT NOT NULL, credential_type TEXT NOT NULL, data TEXT NOT NULL, disabled INTEGER NOT NULL DEFAULT 0, disabled_cause TEXT, created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL)"
        )
        now = int(time.time() * 1000)
        exp = now + 86_400_000
        for org_id, ws_name in [("ws-personal", "Personal"), ("ws-team", "Acme Corp")]:
            data = json.dumps({
                "type": "oauth",
                "access": f"tok-{org_id}",
                "refresh": f"ref-{org_id}",
                "expires": exp,
                "email": "dev@example.com",
                "accountId": org_id,
                "organizationId": org_id,
                "organizationName": ws_name,
            })
            con.execute(
                "INSERT INTO auth_credentials(provider, credential_type, data, disabled, created_at, updated_at) VALUES(?,?,?,0,?,?)",
                ("openai-codex", "oauth", data, now, now),
            )
        con.commit()
        con.close()
        rc, out, err = run_cli(exe, ["accounts", "list", "--provider", "openai-codex", "--json"], d, agent, d)
        parsed = json.loads(out) if out.strip().startswith("{") else {}
        creds = []
        for prov in parsed.get("providers", []):
            if prov.get("provider") == "openai-codex":
                for c in prov.get("credentials", []):
                    creds.append({
                        "display": c.get("display") or c.get("label") or c.get("accountLabel"),
                        "organizationId": c.get("organizationId"),
                        "organizationName": c.get("organizationName"),
                        "email": c.get("email"),
                    })
        return {"rc": rc, "creds": creds}
    finally:
        shutil.rmtree(d, ignore_errors=True)


CASES = {
    "setup-presets": case_setup_presets,
    "catalog-models": case_catalog_models,
    "fable-wire-restrictions": case_fable_wire_restrictions,
    "stale-credential-pin": case_stale_credential_pin,
    "codex-workspace-accounts": case_codex_workspace_accounts,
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
