#!/usr/bin/env python3
"""Differential parity probe for #8103 (edit hashline removal), #8037 (bash output retention),
#7160 (Keenable web search), and #8140 (--mcp-config symlink warning).

Usage:
  python3 -B parity/edit_no_hashline_probe.py [--orig PATH] [--gjcn PATH] [--only a,b]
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


def norm(s: str, home: str) -> str:
    return s.replace(home, "<HOME>").replace("gjcn", "gjc").strip()


def run_tool_turn(exe, model_id, calls, config_yml="", extra_files=None):
    """Run a scripted Anthropic-Messages mock provider returning tool calls, capturing tool schemas & results."""
    d = tempfile.mkdtemp(prefix="gjc-nohash-")
    requests = []
    step = [0]

    class Handler(http.server.BaseHTTPRequestHandler):
        def log_message(self, *args):
            pass

        def do_POST(self):
            n = int(self.headers.get("content-length", "0"))
            body = json.loads(self.rfile.read(n).decode())
            requests.append(body)
            idx = step[0]
            step[0] += 1
            self.send_response(200)
            self.send_header("content-type", "text/event-stream")
            self.end_headers()
            events = [
                ("message_start", {
                    "type": "message_start",
                    "message": {
                        "id": f"msg_{idx}", "type": "message", "role": "assistant", "model": model_id,
                        "content": [], "stop_reason": None, "stop_sequence": None,
                        "usage": {"input_tokens": 50, "output_tokens": 1},
                    },
                })
            ]
            if idx < len(calls):
                tname, targs = calls[idx]
                events += [
                    ("content_block_start", {
                        "type": "content_block_start", "index": 0,
                        "content_block": {"type": "tool_use", "id": f"toolu_{idx}", "name": tname, "input": {}},
                    }),
                    ("content_block_delta", {
                        "type": "content_block_delta", "index": 0,
                        "delta": {"type": "input_json_delta", "partial_json": json.dumps(targs)},
                    }),
                    ("content_block_stop", {"type": "content_block_stop", "index": 0}),
                    ("message_delta", {"type": "message_delta", "delta": {"stop_reason": "tool_use"}, "usage": {"output_tokens": 15}}),
                    ("message_stop", {"type": "message_stop"}),
                ]
            else:
                events += [
                    ("content_block_start", {"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}),
                    ("content_block_delta", {"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "done"}}),
                    ("content_block_stop", {"type": "content_block_stop", "index": 0}),
                    ("message_delta", {"type": "message_delta", "delta": {"stop_reason": "end_turn"}, "usage": {"output_tokens": 5}}),
                    ("message_stop", {"type": "message_stop"}),
                ]
            payload = "".join(f"event: {ev}\ndata: {json.dumps(data)}\n\n" for ev, data in events)
            self.wfile.write(payload.encode())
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
        if config_yml:
            open(os.path.join(agent, "config.yml"), "w").write(config_yml)
        with open(os.path.join(agent, "models.yml"), "w") as f:
            f.write(
                f"providers:\n  mock:\n    baseUrl: http://127.0.0.1:{port}\n"
                f"    apiKey: sk-mock\n    api: anthropic-messages\n    auth: apiKey\n"
                f"    models:\n    - id: {model_id}\n      name: {model_id}\n      reasoning: false\n"
                f"      input: [text]\n      contextWindow: 100000\n      maxTokens: 4000\n"
            )
        for rel, content in (extra_files or {}).items():
            full = os.path.join(work, rel)
            os.makedirs(os.path.dirname(full), exist_ok=True)
            open(full, "w").write(content)
        rc, out, err = run_cli(exe, ["-p", "--mode", "json", "--no-session", "--model", f"mock/{model_id}", "go"], d, agent, work)
        tools_first = {}
        if requests:
            for t in requests[0].get("tools", []):
                if t.get("name") in ("edit", "read", "search", "write", "bash"):
                    tools_first[t["name"]] = sorted(t.get("input_schema", {}).get("properties", {}).keys())
        tool_results = []
        for line in out.splitlines():
            line = line.strip()
            if not line.startswith("{"):
                continue
            ev = json.loads(line)
            if ev.get("type") == "tool_execution_end":
                res = ev.get("result") or {}
                txt = "".join(c.get("text", "") for c in res.get("content", []) if isinstance(c, dict))
                meta = (res.get("details") or {}).get("meta")
                tool_results.append({
                    "tool": ev.get("toolName"),
                    "isError": ev.get("isError"),
                    "text": norm(txt, d)[:400],
                    "retention": meta.get("retention") if isinstance(meta, dict) else None,
                    "has_hashline_anchor": bool(re.search(r"^\*?\s*\d+[a-z]{2}\|", txt, re.M)),
                })
        final_files = {rel: open(os.path.join(work, rel)).read() for rel in (extra_files or {}) if os.path.exists(os.path.join(work, rel))}
        return {"rc": rc, "tools_props": tools_first, "tool_results": tool_results, "files": final_files}
    finally:
        srv.shutdown()
        shutil.rmtree(d, ignore_errors=True)


def case_hashline_removed_minimax(exe):
    # Formerly minimax defaulted to hashline; post-#8103 it routes to replace and read/search emit NO #xx anchors!
    return run_tool_turn(
        exe,
        "MiniMax-M3",
        [
            ("read", {"path": "sample.txt"}),
            ("search", {"pattern": "beta", "paths": ["sample.txt"]}),
            ("write", {"path": "sample.txt", "content": "1ab|literal line\n"}),
        ],
        config_yml="edit:\n  mode: hashline\n  modelVariants:\n    'MiniMax*': hashline\nreadHashLines: true\n",
        extra_files={"sample.txt": "alpha\nbeta\ngamma\n"},
    )


def case_config_rejects_hashline(exe):
    d = tempfile.mkdtemp(prefix="gjc-cfg-nh-")
    try:
        agent = os.path.join(d, "agent")
        os.makedirs(agent)
        rc, out, err = run_cli(exe, ["config", "set", "edit.mode", "hashline"], d, agent, d)
        return {"rc_nonzero": rc != 0, "mentions_hashline_absent": "hashline" not in (out + err).lower() or "expected" in (out + err).lower() or rc != 0, "err": norm(err, d)[:240]}
    finally:
        shutil.rmtree(d, ignore_errors=True)


def case_bash_retention_meta(exe):
    # #8037: bash results stamp details.meta.retention == "bash" and default tail is 1 KiB
    return run_tool_turn(
        exe,
        "claude-sonnet-4-5",
        [("bash", {"command": "python3 -c 'print(\"\\n\".join(f\"row-{i:04d} \" + \"x\"*40 for i in range(120)))'"})],
    )


def case_keenable_cli(exe):
    d = tempfile.mkdtemp(prefix="gjc-keen-")
    try:
        agent = os.path.join(d, "agent")
        os.makedirs(agent)
        env_extra = {"HTTP_PROXY": "http://127.0.0.1:9", "HTTPS_PROXY": "http://127.0.0.1:9"}
        rc_bad, out_bad, err_bad = run_cli(exe, ["q", "--provider", "nope", "test"], d, agent, d, env_extra)
        rc_k, out_k, err_k = run_cli(exe, ["q", "--provider", "keenable", "test"], d, agent, d, env_extra)
        return {
            "bad_lists_keenable": "keenable" in (out_bad + err_bad).lower(),
            "keenable_accepted_as_provider": "expected --provider" not in (out_k + err_k).lower(),
        }
    finally:
        shutil.rmtree(d, ignore_errors=True)


def case_mcp_config_symlink(exe):
    d = tempfile.mkdtemp(prefix="gjc-mcpsym-")
    try:
        agent = os.path.join(d, "agent")
        os.makedirs(agent)
        real = os.path.join(d, "real-mcp.json")
        link = os.path.join(d, "link-mcp.json")
        open(real, "w").write('{"mcpServers":{}}\n')
        os.symlink(real, link)
        rc, out, err = run_cli(exe, ["--mcp-config", link, "--help"], d, agent, d)
        rc2, out2, err2 = run_cli(exe, ["--mcp-config", link, "-p", "--no-session", "hi"], d, agent, d)
        return {
            "p_mentions_symlink": "symbolic link" in (out2 + err2).lower() and "link-mcp.json" in (out2 + err2),
            "err2_tail": norm(err2, d)[:240],
        }
    finally:
        shutil.rmtree(d, ignore_errors=True)


CASES = {
    "hashline-removed-minimax": case_hashline_removed_minimax,
    "config-rejects-hashline": case_config_rejects_hashline,
    "bash-retention-meta": case_bash_retention_meta,
    "keenable-cli": case_keenable_cli,
    "mcp-config-symlink": case_mcp_config_symlink,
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
