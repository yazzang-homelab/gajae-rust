#!/usr/bin/env python3
"""`gjc local-provider` 대조: 원본 0.20.0과 gjcn을 같은 모의 로컬 서버·models.yml로 돌려 stdout·stderr·종료 코드를 비교한다.

모의 서버(포트 하나, 경로마다 시나리오): `/<scene>/v1/models`, `/<scene>/v1/chat/completions`.
비교에서 빼는 것: YAML 파서 오류 원문(`Unexpected error: …`; gjc-session `parse_models_yml`이 밝혀 둔 차이, 원본은 Bun YAML 글). 스트림 청크 수는 서버가 한 번에 한 청크씩 쓰고 쉬므로 두 런타임이 같게 센다.
"""
import http.server, json, os, re, shutil, socketserver, subprocess, sys, threading, time

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
ORIG = os.path.join(ROOT, ".orig/gjc-0.20.0")
RUST = os.path.join(ROOT, "gjcn/target/debug/gjcn")
PORT = int(os.environ.get("LP_PORT", "18995"))
DEAD = PORT + 1


class H(http.server.BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *a):
        pass

    def _send(self, code, body, ctype="application/json"):
        data = body.encode()
        self.send_response(code)
        self.send_header("content-type", ctype)
        self.send_header("content-length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def do_GET(self):
        scene = self.path.split("/")[1]
        if scene == "ok":
            self._send(200, json.dumps({"data": [{"id": "zeta"}, {"id": "Alpha"}, {"id": " alpha "}, {"id": "zeta"}, {"nope": 1}]}))
        elif scene == "one":
            self._send(200, json.dumps({"data": [{"id": "solo"}]}))
        elif scene == "auth":
            if self.headers.get("authorization") == "Bearer sekrit":
                self._send(200, json.dumps({"data": [{"id": "m"}]}))
            else:
                self._send(401, '{"error":"unauthorized"}')
        elif scene == "loading":
            self._send(503, "Model is loading")
        elif scene == "oom":
            self._send(500, "CUDA out of memory while loading")
        elif scene == "teapot":
            self._send(418, "")
        elif scene == "notjson":
            self._send(200, "hello")
        elif scene == "noarray":
            self._send(200, '{"models": []}')
        elif scene == "empty":
            self._send(200, '{"data": []}')
        elif scene == "slow":
            time.sleep(1.5)
            self._send(200, '{"data": [{"id": "m"}]}')
        elif scene in ("chat500", "chatempty", "chatauth"):
            self._send(200, json.dumps({"data": [{"id": "m"}]}))
        else:
            self._send(404, "no scene")

    def do_POST(self):
        n = int(self.headers.get("content-length") or 0)
        body = json.loads(self.rfile.read(n) or b"{}")
        scene = self.path.split("/")[1]
        if scene == "chat500":
            self._send(500, "boom")
            return
        if scene == "chatauth":
            self._send(403, "forbidden")
            return
        if scene == "chatempty":
            self._send(200, "", "text/event-stream")
            return
        self.send_response(200)
        self.send_header("content-type", "text/event-stream")
        self.send_header("transfer-encoding", "chunked")
        self.end_headers()
        for piece in [f'data: {{"model":"{body.get("model")}","choices":[{{"delta":{{"content":"ok"}}}}]}}\n\n', "data: [DONE]\n\n"]:
            data = piece.encode()
            self.wfile.write(f"{len(data):x}\r\n".encode() + data + b"\r\n")
            self.wfile.flush()
            time.sleep(0.15)
        self.wfile.write(b"0\r\n\r\n")
        self.wfile.flush()


class S(socketserver.ThreadingMixIn, http.server.HTTPServer):
    daemon_threads = True
    allow_reuse_address = True

    def handle_error(self, request, client_address):
        pass  # 시간 초과 시나리오에서 끊긴 연결에 쓰는 오류는 무시한다.


def models_yml(scene, extra=""):
    if scene is None:
        return ""
    if scene == "dead":
        return f"providers:\n  local:\n    openaiCompat:\n      baseUrl: http://127.0.0.1:{DEAD}/\n"
    return f"providers:\n  local:\n    openaiCompat:\n      baseUrl: http://127.0.0.1:{PORT}/{scene}/{extra}\n"


# (이름, models.yml 시나리오 또는 원문, 인자, 추가 환경)
CASES = [
    ("nofile", None, [], {}),
    ("nofile-json", None, ["--json"], {}),
    ("nofile-discover-json", None, ["discover", "--json"], {}),
    ("nofile-smoke", None, ["smoke"], {}),
    ("ok", "ok", [], {}),
    ("ok-json", "ok", ["--json"], {}),
    ("ok-smoke-flag", "ok", ["--smoke"], {}),
    ("ok-smoke-flag-json", "ok", ["diagnose", "--smoke", "--json"], {}),
    ("ok-model", "ok", ["--model", "picked"], {}),
    ("ok-discover", "ok", ["discover"], {}),
    ("ok-models-json", "ok", ["models", "--json"], {}),
    ("ok-smoke", "ok", ["smoke"], {}),
    ("ok-smoke-json", "ok", ["smoke", "--json", "--model", "x"], {}),
    ("one-discover", "one", ["discover"], {}),
    ("v1-already", ("ok", "v1/"), ["discover"], {}),
    ("auth-missing", "auth", [], {}),
    ("auth-json", "auth", ["--json"], {}),
    ("auth-literal", "auth+key", ["discover"], {}),
    ("auth-env", "auth+env", ["discover"], {"LP_KEY": "sekrit"}),
    ("auth-env-name", "auth+keyname", ["discover"], {"LP_NAMED": "sekrit"}),
    ("loading", "loading", ["--json"], {}),
    ("oom", "oom", [], {}),
    ("teapot", "teapot", ["--json"], {}),
    ("noarray", "noarray", ["--json"], {}),
    ("empty", "empty", ["--json"], {}),
    ("empty-smoke", "empty", ["smoke", "--json"], {}),
    ("noarray-smoke", "noarray", ["smoke"], {}),
    ("loading-smoke", "loading", ["smoke", "--json"], {}),
    ("models-fail-skips-chat", "loading", ["--smoke", "--json"], {}),
    ("slow-timeout", "slow", ["--timeout-ms", "300", "--json"], {}),
    ("slow-timeout-text", "slow", ["discover", "--timeout-ms", "300"], {}),
    ("chat500", "chat500", ["--smoke"], {}),
    ("chat500-json", "chat500", ["smoke", "--json"], {}),
    ("chatauth", "chatauth", ["smoke"], {}),
    ("chatempty", "chatempty", ["--smoke", "--json"], {}),
    ("dead", "dead", [], {}),
    ("dead-json", "dead", ["--json"], {}),
    ("dead-smoke", "dead", ["smoke", "--json"], {}),
    ("dead-discover", "dead", ["discover"], {}),
    ("badyaml", "RAW:providers: [\n", ["--json"], {}),
    ("models-path", "PATH", ["discover", "--models-path", "{home}/other.yml"], {}),
    ("models-path-missing", None, ["--models-path", "{home}/nowhere.yml", "--json"], {}),
    ("bad-action", None, ["foo"], {}),
    ("help", None, ["--help"], {}),
]


def seed(home, spec):
    agent = f"{home}/agent"
    text = ""
    if isinstance(spec, tuple):
        text = models_yml(spec[0], spec[1])
    elif spec is None:
        text = None
    elif spec.startswith("RAW:"):
        text = spec[4:]
    elif spec == "PATH":
        open(f"{home}/other.yml", "w").write(models_yml("one"))
        text = None
    elif spec == "auth+key":
        text = models_yml("auth") + "      apiKey: sekrit\n"
    elif spec == "auth+env":
        text = models_yml("auth") + "      apiKeyEnv: LP_KEY\n      apiKey: wrong\n"
    elif spec == "auth+keyname":
        text = models_yml("auth") + "      apiKey: LP_NAMED\n"
    else:
        text = models_yml(spec)
    if text is not None:
        open(f"{agent}/models.yml", "w").write(text)


def run(label, exe, spec, args, env_extra):
    home = f"/tmp/lp-probe-{label}"
    shutil.rmtree(home, ignore_errors=True)
    os.makedirs(f"{home}/agent")
    if label == "orig":
        os.makedirs(f"{home}/.gjc")
        os.symlink("/root/.gjc/natives", f"{home}/.gjc/natives")
    seed(home, spec)
    env = {k: v for k, v in os.environ.items() if not k.startswith(("GJC", "PI_"))}
    env.update(HOME=home, GJC_CODING_AGENT_DIR=f"{home}/agent", CI="1", NO_COLOR="1", GJC_NOTIFY="off", **env_extra)
    argv = [a.replace("{home}", home) for a in args]
    p = subprocess.run([exe, "local-provider", *argv], env=env, cwd=home, capture_output=True, text=True, timeout=60)
    norm = lambda s: re.sub(r"Unexpected error: [^\"\n]*", "Unexpected error: <yaml>", s.replace(home, "<HOME>").replace("gjcn", "gjc"))
    return norm(p.stdout), norm(p.stderr), p.returncode


def main():
    srv = S(("127.0.0.1", PORT), H)
    threading.Thread(target=srv.serve_forever, daemon=True).start()
    only = sys.argv[1:]
    same = 0
    report = []
    cases = [c for c in CASES if not only or c[0] in only]
    for name, spec, args, env_extra in cases:
        o = run("orig", ORIG, spec, args, env_extra)
        r = run("rust", RUST, spec, args, env_extra)
        ok = o == r
        same += ok
        print(f"{name}: {'일치' if ok else '다름'}")
        if not ok:
            for tag, a, b in (("stdout", o[0], r[0]), ("stderr", o[1], r[1]), ("code", o[2], r[2])):
                if a != b:
                    print(f"  {tag}\n    orig: {a!r}\n    rust: {b!r}")
        report.append({"case": name, "same": ok, "orig": o, "rust": r})
    json.dump(report, open("/tmp/local-provider-probe.json", "w"), ensure_ascii=False, indent=1)
    print(f"합계 일치 {same}/{len(cases)}")
    srv.shutdown()


if __name__ == "__main__":
    main()
