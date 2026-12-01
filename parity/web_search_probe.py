#!/usr/bin/env python3
"""web_search 도구 대조: 같은 도구 호출 대본(`작업도구: web_search|{…}`, bench/discord_ask_mock.py)을 원본과 재구현에 주고
모의 서버가 받은 검색 요청(방법·경로·머리·본문)과 모델 요청(도구 결과 글), 세션 엔트리를 견준다. 실제 검색 공급자는 부르지 않는다.

- openai-compatible: 활성 모델의 `baseUrl`(모의 앞문, 평문 HTTP)로 간다. 앞문은 `/v1/responses`와 `web_search_options`가 든 chat 요청을 검색 모의로,
  나머지(모델 호출)는 bench/discord_ask_mock.py로 넘긴다.
- duckduckgo·brave·jina·tavily: 주소가 고정이라 `HTTPS_PROXY`+`NODE_TLS_REJECT_UNAUTHORIZED=0`(wire_bedrock.py 방식)으로 자체 서명 TLS 모의 서버에 돌린다.

사용: web_search_probe.py <시나리오> <out_뿌리> <원본 실행 파일> <재구현 실행 파일>   (시나리오 `list`면 목록)
포트: 기준 WS_PROBE_BASE(기본 18821)부터 +0 TLS 모의, +1 프록시, +2 앞문, +3 모델 모의.
"""
import glob, json, os, re, shutil, signal, socket, ssl, subprocess, sys, threading, time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import remote_tools_probe as rtp

ROOT = rtp.ROOT
BASE = int(os.environ.get("WS_PROBE_BASE", "18821"))
TLS_PORT, PROXY_PORT, FRONT_PORT, MODEL_PORT = BASE, BASE + 1, BASE + 2, BASE + 3
HOSTS = ["html.duckduckgo.com", "lite.duckduckgo.com", "api.search.brave.com", "s.jina.ai", "api.tavily.com"]
call, script = rtp.call, rtp.script

DDG_HTML = (
    '<html><body>'
    '<div class="result"><h2 class="result__title"><a rel="nofollow" class="result__a" href="//duckduckgo.com/l/?uddg=https%3A%2F%2Fexample.com%2Fone%3Fa%3D1%26b%3D2&amp;rut=abc">Example &amp; <b>One</b></a></h2>'
    '<a class="result__snippet" href="//duckduckgo.com/l/?uddg=x">First &#x27;snippet&#x27; with <b>bold</b> text</a></div>'
    '<div class="result"><h2 class="result__title"><a class="result__a" href="https://example.org/two">Example Two</a></h2>'
    '<a class="result__snippet" href="x">Second snippet</a></div>'
    '<div class="result"><h2 class="result__title"><a class="result__a" href="//duckduckgo.com/y.js?ad=1">Ad result</a></h2><a class="result__snippet" href="x">ad</a></div>'
    '<div class="result"><h2 class="result__title"><a class="result__a" href="/l/?uddg=https%3A%2F%2Fexample.net%2Fthree">Three</a></h2><a class="result__snippet" href="x">Third snippet</a></div>'
    '</body></html>')
DDG_LITE = (
    '<table><tr><td><a rel="nofollow" href="//duckduckgo.com/l/?uddg=https%3A%2F%2Flite.example.com%2F" class="result-link">Lite One</a></td></tr>'
    '<tr><td class="result-snippet">Lite snippet</td></tr></table>')

# 시나리오: (설정 yaml 조각, 환경 변수, 호출 대본, 모의 동작 이름)
ANN = [{"type": "url_citation", "url": "https://example.com/a", "title": "Example A", "text": "quoted A"}, {"type": "url_citation", "url_citation": {"url": "https://example.com/b", "title": "", "quote": "q"}}, {"type": "file_citation", "url": "https://ignored.example"}]
Q = lambda q, **a: call("web_search", query=q, **a)
SCENARIOS = {
    "compat-sse": ("", {}, script(Q("hello 2023 world"), Q("second", recency="week", limit=1, temperature=0.5, max_tokens=64)), "compat-sse"),
    "compat-json": ("", {}, script(Q("json please")), "compat-json"),
    "compat-chat": ("", {}, script(Q("chat fallback")), "compat-chat"),
    "compat-text-urls": ("", {}, script(Q("text urls")), "compat-text-urls"),
    "compat-fail-ddg": ("", {}, script(Q("fail then ddg", recency="day", num_search_results=2)), "compat-500"),
    "compat-nocite-ddg": ("", {}, script(Q("no citations")), "compat-nocite"),
    "compat-401-ddg": ("", {}, script(Q("unauthorized")), "compat-401"),
    "compat-badjson": ("", {}, script(Q("bad json")), "compat-badjson"),
    "ddg-retry": ("providers:\n  webSearch: duckduckgo\n", {}, script(Q("retry me", recency="month")), "ddg-202"),
    "ddg-blocked": ("providers:\n  webSearch: duckduckgo\n", {}, script(Q("blocked")), "ddg-blocked"),
    "ddg-403": ("providers:\n  webSearch: duckduckgo\n", {}, script(Q("forbidden")), "ddg-403"),
    "brave": ("providers:\n  webSearch: brave\n", {"BRAVE_API_KEY": "brave-key"}, script(Q("brave q", recency="year", limit=2), Q("brave 두번째 한글 질의")), "brave"),
    "brave-401": ("providers:\n  webSearch: brave\n", {"BRAVE_API_KEY": "brave-key"}, script(Q("brave q")), "brave-401"),
    "jina": ("providers:\n  webSearch: jina\n", {"JINA_API_KEY": "jina-key"}, script(Q("jina q", limit=1)), "jina"),
    "tavily": ("providers:\n  webSearch: tavily\n", {"TAVILY_API_KEY": "tavily-key"}, script(Q("tavily q", recency="week", num_search_results=3)), "tavily"),
    "tavily-402": ("providers:\n  webSearch: tavily\n", {"TAVILY_API_KEY": "tavily-key"}, script(Q("tavily q")), "tavily-402"),
    "fallback-list": ("web_search:\n  fallback: [brave, jina]\n", {"BRAVE_API_KEY": "b", "JINA_API_KEY": "j"}, script(Q("fallback chain")), "compat-500"),
    "nokey-brave": ("providers:\n  webSearch: brave\n", {}, script(Q("no key")), "ddg"),
    "year-zero-limit": ("providers:\n  webSearch: duckduckgo\n", {}, script(Q("limits", limit=1)), "ddg"),
}


def sse(events):
    return "".join((f"event: {e}\n" if e else "") + "data: " + (d if isinstance(d, str) else json.dumps(d)) + "\n\n" for e, d in events).encode()


def msg_item(text, ann):
    return {"type": "message", "status": "completed", "role": "assistant", "content": [{"type": "output_text", "text": text, "annotations": ann}]}


def search_reply(behavior, host, method, path, body, nth):
    """(status, content-type, 본문 bytes)."""
    if host == "model":  # openai-compatible
        chat = path.endswith("/chat/completions")
        if behavior == "compat-500":
            return 500, "application/json", b'{"error":"boom"}'
        if behavior == "compat-401":
            return 401, "application/json", b'{"error":"nope"}'
        if behavior == "compat-badjson":
            return 200, "application/json", b"not json at all"
        if behavior == "compat-nocite":
            return 200, "application/json", json.dumps({"id": "r9", "status": "completed", "output": [msg_item("Plain answer with https://guess.example/x", [])]}).encode()
        if behavior == "compat-text-urls":
            out = [{"type": "web_search_call", "status": "completed"}, msg_item("See [Doc](https://docs.example.com/a_(b)) and https://bare.example.com/p, plus (https://paren.example.com/q).", [])]
            return 200, "application/json", json.dumps({"id": "r5", "status": "completed", "output": out}).encode()
        if behavior == "compat-chat":
            if not chat:
                return 404, "application/json", b'{"error":"no responses"}'
            chunks = [{"id": "c7", "choices": [{"index": 0, "delta": {"content": "Chat "}}]}, {"id": "c7", "choices": [{"index": 0, "delta": {"content": "answer", "annotations": ANN}}]},
                      {"id": "c7", "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]}]
            return 200, "text/event-stream", sse([(None, c) for c in chunks] + [(None, "[DONE]")])
        if behavior == "compat-json":
            out = [{"type": "web_search_call", "status": "completed"}, msg_item("JSON answer", ANN)]
            return 200, "application/json", json.dumps({"id": "r2", "status": "completed", "output": out}).encode()
        # compat-sse: 완료 스냅샷의 output이 비어 있으면 개별 항목에서 복원한다.
        item0 = {"type": "web_search_call", "status": "completed"}
        events = [("response.output_item.done", {"type": "response.output_item.done", "output_index": 1, "item": msg_item("SSE answer [1]", ANN)}),
                  ("response.output_item.done", {"type": "response.output_item.done", "output_index": 0, "item": item0}),
                  ("response.completed", {"type": "response.completed", "response": {"id": "resp_sse", "status": "completed", "output": []}})]
        return 200, "text/event-stream", sse(events)
    if host.startswith(("html.duckduckgo", "lite.duckduckgo")):
        lite = host.startswith("lite")
        if behavior == "ddg-202" and nth == 0:
            return 202, "text/html", b""
        if behavior == "ddg-403":
            return 403, "text/html", b"forbidden"
        if behavior == "ddg-blocked":
            return 200, "text/html", b"<html>captcha</html>"
        if behavior == "ddg-202":
            return 200, "text/html", DDG_LITE.encode() if lite else DDG_HTML.encode()
        return 200, "text/html", DDG_LITE.encode() if lite else DDG_HTML.encode()
    if host == "api.search.brave.com":
        if behavior == "brave-401":
            return 401, "application/json", b'{"error":"bad key"}'
        results = [{"title": "Brave One", "url": "https://b.example.com/1", "description": " desc one ", "age": "2024-03-03", "extra_snippets": ["extra a", "desc one", "", "extra b"]},
                   {"title": None, "url": "https://b.example.com/2", "description": "two", "age": "2 days ago"}, {"title": "no url"}, {"url": "https://b.example.com/3"}]
        return 200, "application/json", json.dumps({"web": {"results": results}}).encode()
    if host == "s.jina.ai":
        return 200, "application/json", json.dumps({"data": [{"title": "Jina A", "url": "https://j.example.com/a", "content": "ca"}, {"url": "https://j.example.com/b", "content": None}, {"title": "x"}]}).encode()
    if host == "api.tavily.com":
        if behavior == "tavily-402":
            return 402, "application/json", b'{"detail":{"error":"Plan limit"}}'
        return 200, "application/json", json.dumps({"answer": " Tavily answer ", "request_id": "tv-1", "results": [{"title": "T1", "url": "https://t.example.com/1", "content": "c1", "published_date": "2024-01-01T10:00:00Z"}, {"url": "https://t.example.com/2"}]}).encode()
    return 404, "text/plain", b"no route"


state = {"behavior": "", "count": {}}
logs = []


def record(host, method, path, headers, raw):
    try:
        body = json.loads(raw) if raw else None
    except ValueError:
        body = raw.decode("utf-8", "replace")
    keep = ("authorization", "content-type", "accept", "accept-language", "x-subscription-token")
    h = {k: v for k, v in headers.items() if k in keep}
    if host.endswith("duckduckgo.com"):
        h["user-agent"] = headers.get("user-agent")
    logs.append({"host": host, "method": method, "path": path, "headers": h, "body": body})


class TlsHandler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *a):
        pass

    def _serve(self):
        raw = self.rfile.read(int(self.headers.get("content-length") or 0))
        host = (self.headers.get("host") or "").split(":")[0]
        record(host, self.command, self.path, {k.lower(): v for k, v in self.headers.items()}, raw)
        n = state["count"][host] = state["count"].get(host, -1) + 1
        status, ctype, body = search_reply(state["behavior"], host, self.command, self.path, raw, n)
        self.send_response(status); self.send_header("content-type", ctype); self.send_header("content-length", str(len(body))); self.end_headers(); self.wfile.write(body)

    do_GET = do_POST = _serve


class Front(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *a):
        pass

    def do_POST(self):
        import http.client
        raw = self.rfile.read(int(self.headers.get("content-length") or 0))
        try:
            body = json.loads(raw)
        except ValueError:
            body = {}
        if self.path.endswith("/responses") or "web_search_options" in body:
            record("model", "POST", self.path, {k.lower(): v for k, v in self.headers.items()}, raw)
            n = state["count"]["model"] = state["count"].get("model", -1) + 1
            status, ctype, out = search_reply(state["behavior"], "model", "POST", self.path, raw, n)
        else:
            c = http.client.HTTPConnection("127.0.0.1", MODEL_PORT, timeout=60)
            c.request("POST", self.path, raw, {k: v for k, v in self.headers.items() if k.lower() in ("content-type", "authorization")})
            r = c.getresponse(); out = r.read(); status = r.status; ctype = r.getheader("content-type") or "application/json"
        self.send_response(status); self.send_header("content-type", ctype); self.send_header("content-length", str(len(out))); self.end_headers(); self.wfile.write(out)


class Quiet(ThreadingHTTPServer):
    daemon_threads = True

    def handle_error(self, request, client_address):
        pass


def serve_proxy():
    srv = socket.socket(); srv.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1); srv.bind(("127.0.0.1", PROXY_PORT)); srv.listen(64)

    def pipe(a, b):
        try:
            while (d := a.recv(65536)):
                b.sendall(d)
        except OSError:
            pass
        for s in (a, b):
            try:
                s.shutdown(socket.SHUT_RDWR)
            except OSError:
                pass

    def handle(c):
        buf = b""
        while b"\r\n\r\n" not in buf:
            d = c.recv(4096)
            if not d:
                return
            buf += d
        up = socket.create_connection(("127.0.0.1", TLS_PORT))
        c.sendall(b"HTTP/1.1 200 Connection Established\r\n\r\n")
        threading.Thread(target=pipe, args=(c, up), daemon=True).start(); pipe(up, c)

    def loop():
        while True:
            c, _ = srv.accept()
            threading.Thread(target=handle, args=(c,), daemon=True).start()

    threading.Thread(target=loop, daemon=True).start()


def start_servers():
    tmp = "/tmp/gjc-parity-web-search"
    os.makedirs(tmp, exist_ok=True)
    subprocess.run(["openssl", "req", "-x509", "-newkey", "rsa:2048", "-nodes", "-keyout", tmp + "/k.pem", "-out", tmp + "/c.pem", "-days", "2", "-subj", f"/CN={HOSTS[0]}",
                    "-addext", "subjectAltName=" + ",".join(f"DNS:{h}" for h in HOSTS)], check=True, capture_output=True)
    ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER); ctx.load_cert_chain(tmp + "/c.pem", tmp + "/k.pem")
    tls = Quiet(("127.0.0.1", TLS_PORT), TlsHandler); tls.socket = ctx.wrap_socket(tls.socket, server_side=True)
    threading.Thread(target=tls.serve_forever, daemon=True).start()
    threading.Thread(target=Quiet(("127.0.0.1", FRONT_PORT), Front).serve_forever, daemon=True).start()
    serve_proxy()


def run(who, binary, scenario, outroot):
    conf, extra_env, prompt, behavior = SCENARIOS[scenario]
    out = f"{outroot}/{scenario}/{who}"
    shutil.rmtree(out, ignore_errors=True)
    home, work = f"{out}/home", f"{out}/work"
    os.makedirs(f"{home}/agent"); os.makedirs(work)
    open(f"{home}/agent/models.yml", "w").write(
        f"providers:\n  mock:\n    baseUrl: http://127.0.0.1:{FRONT_PORT}/v1\n    apiKey: sk-mock\n    api: openai-completions\n    auth: apiKey\n    models:\n    - id: m\n      name: mock\n"
        "      reasoning: false\n      input: [text]\n      cost: {input: 0, output: 0, cacheRead: 0, cacheWrite: 0}\n      contextWindow: 200000\n      maxTokens: 8000\n")
    if conf:
        open(f"{home}/agent/config.yml", "w").write(conf)
    state["behavior"] = behavior; state["count"] = {}; logs.clear()
    dump = f"{out}/requests.jsonl"
    mock = subprocess.Popen([sys.executable, f"{ROOT}/bench/discord_ask_mock.py", str(MODEL_PORT), f"{out}/mock.jsonl"], env=dict(os.environ, MOCK_REQUEST_DUMP=dump))
    time.sleep(0.6)
    env = {"PATH": os.environ["PATH"], "HOME": home, "GJC_CODING_AGENT_DIR": f"{home}/agent", "GJC_NOTIFY": "off", "CI": "1", "TERM": "dumb",
           "HTTPS_PROXY": f"http://127.0.0.1:{PROXY_PORT}", "NODE_TLS_REJECT_UNAUTHORIZED": "0", **extra_env}
    t0 = time.time()
    try:
        p = subprocess.run([binary, "-p", "--model", "mock/m", prompt], cwd=work, env=env, stdin=subprocess.DEVNULL, capture_output=True, timeout=240)
    finally:
        mock.send_signal(signal.SIGTERM)
    secs = time.time() - t0
    open(f"{out}/stdout.txt", "wb").write(p.stdout); open(f"{out}/stderr.txt", "wb").write(p.stderr)
    json.dump(logs, open(f"{out}/search_requests.json", "w"), ensure_ascii=False, indent=1)
    files = sorted(os.path.relpath(f, home) for f in glob.glob(f"{home}/**/*", recursive=True) if os.path.isfile(f) and "/sessions/" not in f or f.endswith(".jsonl"))
    open(f"{out}/files.txt", "w").write("\n".join(files) + "\n")
    print(f"{who}: exit {p.returncode}, 검색 요청 {len(logs)}건, 모델 요청 {sum(1 for _ in open(dump)) if os.path.exists(dump) else 0}건, {secs:.1f}초")
    return out


def norm(text):
    text = re.sub(r'"ageSeconds": ?\d+', '"ageSeconds":N', text)
    text = re.sub(r'"(duration|durationMs|score|ttft)": ?[\d.]+', r'"\1":N', text)
    text = re.sub(r'"hash": "[0-9a-f]{16}"', '"hash":H', text)
    text = re.sub(r"(\d{4}-\d\d-\d\dT[\d:.]+Z?)", "<T>", text)
    text = re.sub(r'\\?"total_tools\\?": ?\d+', '"total_tools":N', text)
    text = re.sub(r"<workspace-tree>.*?</workspace-tree>", "<workspace-tree/>", text, flags=re.S)
    text = re.sub(r"[0-9a-f]{8}-[0-9a-f-]{27}", "<UUID>", text)
    text = re.sub(r"/tmp/[^\"'\s]*?/(home|work)", r"<ROOT>/\1", text)
    text = re.sub(r"the local time is \d\d:\d\d", "the local time is HH:MM", text)
    return re.sub(r"\(\d+[dwhm]+ ago\)|\(\d+mo ago\)|\(just now\)", "(<AGE>)", text)


rtp.norm = norm
rtp.TOOLS = ("web_search",)


def compare_all(a, b):
    ra, rb = json.load(open(f"{a}/search_requests.json")), json.load(open(f"{b}/search_requests.json"))
    bad = 0
    print(f"검색 요청 수: 원본 {len(ra)} / 재구현 {len(rb)}")
    for i, (x, y) in enumerate(zip(ra, rb)):
        sx, sy = norm(json.dumps(x, ensure_ascii=False, sort_keys=True)), norm(json.dumps(y, ensure_ascii=False, sort_keys=True))
        if sx != sy:
            bad += 1
            rtp.first_diff(sx, sy, f"검색 요청[{i}]")
    bad += int(len(ra) != len(rb))
    # rtp.compare는 요청·세션·파일을 견주고 결과를 출력한다. 거기서 센 다른 곳도 합친다.
    import io, contextlib
    buf = io.StringIO()
    with contextlib.redirect_stdout(buf):
        rtp.compare(a, b)
    text = buf.getvalue()
    print(text, end="")
    m = re.search(r"다른 곳 (\d+)개", text)
    bad += int(m.group(1)) if m else 0
    print("검색 요청까지 전부 같음" if not bad else f"총 다른 곳 {bad}개")
    return bad


if __name__ == "__main__":
    if sys.argv[1] == "list":
        print("\n".join(SCENARIOS)); sys.exit(0)
    scenario, outroot, orig_bin, gjcn_bin = sys.argv[1:5]
    start_servers()
    a = run("orig", orig_bin, scenario, outroot)
    b = run("gjcn", gjcn_bin, scenario, outroot)
    sys.exit(1 if compare_all(a, b) else 0)
