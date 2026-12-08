#!/usr/bin/env python3
"""Differential parity probe for #8171 `agy` (antigravity-acp) provider & Inverted MCP Tool-Yield ACP Bridge.

Uses upstream `packages/coding-agent/test/fixtures/agy` (override via `AGY_FIXTURE_BIN`)
via `GJC_AGY_CLI_PATH` so both `gjc-dev` and `gjcn` exercise real ACP stdio + loopback HTTP MCP tool yielding.

Usage:
  python3 -B parity/agy_acp_probe.py [--orig PATH] [--gjcn PATH] [--only a,b]
"""
import argparse
import json
import os
import shutil
import subprocess
import sys
import tempfile

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
DEFAULT_ORIG = os.environ.get("ORIG_BIN", os.path.join(ROOT, ".orig", "gjc-dev"))
DEFAULT_GJCN = os.environ.get("GJCN_BIN", os.path.join(ROOT, "gjcn", "target", "release", "gjcn"))
FIXTURE_AGY = os.environ.get(
    "AGY_FIXTURE_BIN",
    next((c for c in [os.path.join(ROOT, "..", "gajae-code", "packages", "coding-agent", "test", "fixtures", "agy"), os.path.join(ROOT, "..", "..", "worktrees", "gjc-upstream-dev", "packages", "coding-agent", "test", "fixtures", "agy")] if os.path.exists(c)), os.path.join(ROOT, "..", "gajae-code", "packages", "coding-agent", "test", "fixtures", "agy")),
)


def base_env(home: str, agent: str, extra=None):
    env = {
        "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
        "HOME": home,
        "GJC_CODING_AGENT_DIR": agent,
        "GJC_NOTIFY": "off",
        "GJC_AGY_CLI_PATH": FIXTURE_AGY,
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


def case_cold_text_turn(exe):
    d = tempfile.mkdtemp(prefix="gjc-agy-txt-")
    try:
        agent = os.path.join(d, "agent")
        work = os.path.join(d, "work")
        os.makedirs(agent)
        os.makedirs(work)
        rc, out, err = run_cli(
            exe,
            ["-p", "--no-session", "--model", "agy/gemini-4-neon:high", "hello from probe"],
            d, agent, work,
        )
        return {"rc": rc, "out": out.strip()[:300], "err_empty": not err.strip()}
    finally:
        shutil.rmtree(d, ignore_errors=True)


def case_bridge_tool_yield(exe):
    d = tempfile.mkdtemp(prefix="gjc-agy-br-")
    try:
        agent = os.path.join(d, "agent")
        work = os.path.join(d, "work")
        os.makedirs(agent)
        os.makedirs(work)
        open(os.path.join(work, "hello.txt"), "w").write("BRIDGE_TOKEN_42\n")
        prompt = '[bridge-tool:read:{"path":"hello.txt"}]'
        rc, out, err = run_cli(
            exe,
            ["-p", "--mode", "json", "--no-session", "--model", "agy/gemini-4-neon", prompt],
            d, agent, work,
        )
        tool_execs = []
        final_text = ""
        for line in out.splitlines():
            line = line.strip()
            if not line.startswith("{"):
                continue
            ev = json.loads(line)
            if ev.get("type") == "tool_execution_end":
                tool_execs.append((ev.get("toolName"), ev.get("isError")))
            elif ev.get("type") == "message_end":
                msg = ev.get("message") or {}
                if msg.get("role") == "assistant":
                    txt = "".join(c.get("text", "") for c in msg.get("content", []) if isinstance(c, dict) and c.get("type") == "text")
                    if txt:
                        final_text = txt
        return {
            "rc": rc,
            "tool_execs": tool_execs,
            "saw_bridge_token": "BRIDGE_TOKEN_42" in final_text,
            "final_prefix": final_text[:120],
        }
    finally:
        shutil.rmtree(d, ignore_errors=True)


def case_agent_mode(exe):
    d = tempfile.mkdtemp(prefix="gjc-agy-ag-")
    try:
        agent = os.path.join(d, "agent")
        work = os.path.join(d, "work")
        os.makedirs(agent)
        os.makedirs(work)
        rc, out, err = run_cli(
            exe,
            ["-p", "--mode", "json", "--no-session", "--model", "agy/gemini-4-neon", "hello agent mode"],
            d, agent, work,
            {"GJC_AGY_MODE": "agent"},
        )
        local_tool_execs = []
        final_text = ""
        for line in out.splitlines():
            line = line.strip()
            if not line.startswith("{"):
                continue
            ev = json.loads(line)
            if ev.get("type") == "tool_execution_start":
                local_tool_execs.append(ev.get("toolName"))
            elif ev.get("type") == "message_end":
                msg = ev.get("message") or {}
                if msg.get("role") == "assistant":
                    txt = "".join(c.get("text", "") for c in msg.get("content", []) if isinstance(c, dict) and c.get("type") == "text")
                    if txt:
                        final_text = txt
        return {"rc": rc, "local_tool_execs": local_tool_execs, "final_nonempty": bool(final_text.strip()), "final_prefix": final_text[:120]}
    finally:
        shutil.rmtree(d, ignore_errors=True)


CASES = {
    "cold-text-turn": case_cold_text_turn,
    "bridge-tool-yield": case_bridge_tool_yield,
    "agent-mode": case_agent_mode,
}


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--orig", default=DEFAULT_ORIG)
    ap.add_argument("--gjcn", default=DEFAULT_GJCN)
    ap.add_argument("--only", default="")
    args = ap.parse_args()
    if not os.path.exists(FIXTURE_AGY):
        sys.exit(f"missing fixture: {FIXTURE_AGY}")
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
