#!/usr/bin/env python3
"""`gjc q` / `gjc web-search` 대조: 원본 0.20.0과 gjcn을 같은 격리 홈에서 돌려 stdout·stderr·종료 코드를 비교한다.

모든 외부 요청은 죽은 프록시(HTTPS_PROXY=127.0.0.1:9)로 막아 공급자 실패 화면을 견준다(성공 화면은
gjc-ui `tool_render_parity` `web_search_렌더러가_일치한다`가 원본 렌더러 픽스처로 맞춘다).
"""
import os, shutil, subprocess, sys

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
ORIG = os.path.join(ROOT, ".orig/gjc-0.20.0")
RUST = os.path.join(ROOT, "gjcn/target/debug/gjcn")

CASES = [
    ("help-q", ["q", "--help"], {}, None),
    ("help-web-search", ["web-search", "-h"], {}, None),
    ("no-query", ["q"], {}, None),
    ("no-query-flags", ["q", "--compact"], {}, None),
    ("bad-provider", ["q", "--provider", "nope", "x"], {}, None),
    ("bad-recency", ["q", "--recency=decade", "x"], {}, None),
    ("bad-xai-mode", ["q", "--xai-mode", "y", "x"], {}, None),
    ("limit-zero", ["q", "--limit", "0", "hi"], {}, None),
    ("limit-negative", ["q", "-l", "-3", "hi"], {}, None),
    ("limit-garbage", ["q", "--limit", "5x", "hi"], {}, None),
    ("ddg-fail", ["q", "hello", "world"], {}, None),
    ("ddg-fail-compact", ["web-search", "--compact", "hello"], {}, None),
    ("brave-no-key", ["q", "--provider", "brave", "hello"], {}, None),
    ("brave-key", ["q", "--provider=brave", "hello"], {"BRAVE_API_KEY": "k"}, None),
    ("tavily-key", ["q", "--provider", "tavily", "x"], {"TAVILY_API_KEY": "k"}, None),
    ("jina-key", ["q", "--provider", "jina", "x"], {"JINA_API_KEY": "k"}, None),
    ("auto-with-setting", ["q", "--provider", "auto", "x"], {}, "web_search:\n  provider: brave\n"),
    ("setting-brave-key", ["q", "x"], {"BRAVE_API_KEY": "k"}, "web_search:\n  provider: brave\n"),
    ("fallback-setting", ["q", "x"], {"BRAVE_API_KEY": "k", "JINA_API_KEY": "j"}, "web_search:\n  fallback: [jina, brave, bogus]\n"),
    ("recency-limit", ["q", "--recency", "week", "--limit", "3", "news"], {"BRAVE_API_KEY": "k"}, "web_search:\n  provider: brave\n"),
    ("xai-flags-accepted", ["q", "--allowed-domains", "a.com,b.com", "--image-search", "--from-date", "2026-01-01", "x"], {}, None),
]


def run(label, exe, args, env_extra, config):
    home = f"/tmp/wsq-probe-{label}"
    shutil.rmtree(home, ignore_errors=True)
    os.makedirs(f"{home}/agent")
    if label == "orig":
        os.makedirs(f"{home}/.gjc")
        os.symlink("/root/.gjc/natives", f"{home}/.gjc/natives")
    open(f"{home}/agent/config.yml", "w").write("startup:\n  checkUpdate: false\n" + (config or ""))
    env = {k: v for k, v in os.environ.items() if not k.startswith(("GJC", "PI_")) and not k.endswith("_API_KEY") and "PROXY" not in k.upper()}
    env.update(HOME=home, GJC_CODING_AGENT_DIR=f"{home}/agent", CI="1", GJC_NOTIFY="off", TERM="xterm-256color",
               HTTPS_PROXY="http://127.0.0.1:9", HTTP_PROXY="http://127.0.0.1:9", https_proxy="http://127.0.0.1:9", http_proxy="http://127.0.0.1:9", **env_extra)
    p = subprocess.run([exe, *args], env=env, cwd=home, capture_output=True, text=True, timeout=120)
    norm = lambda s: s.replace(home, "<HOME>").replace("gjcn", "gjc")
    return norm(p.stdout), norm(p.stderr), p.returncode


def main():
    only = sys.argv[1:]
    cases = [c for c in CASES if not only or c[0] in only]
    same = 0
    for name, args, env_extra, config in cases:
        o = run("orig", ORIG, args, env_extra, config)
        r = run("rust", RUST, args, env_extra, config)
        ok = o == r
        same += ok
        print(f"{name}: {'일치' if ok else '다름'}")
        if not ok:
            for tag, a, b in (("stdout", o[0], r[0]), ("stderr", o[1], r[1]), ("code", o[2], r[2])):
                if a != b:
                    print(f"  {tag}\n    orig: {a!r}\n    rust: {b!r}")
    print(f"합계 일치 {same}/{len(cases)}")


if __name__ == "__main__":
    main()
