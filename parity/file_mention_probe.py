#!/usr/bin/env python3
"""프롬프트 `@경로` 파일 멘션 자동 첨부 대조: 같은 픽스처와 같은 프롬프트를 원본과 재구현에 시켜,
모형 서버가 받은 요청의 메시지와 세션 파일의 fileMention 엔트리를 견준다.

사용법:
  file_mention_probe.py <out_dir> <binary>            한쪽을 돌린다(장면 전체)
  file_mention_probe.py --compare <orig_dir> <gjcn_dir> 두 결과를 견준다
"""
import glob, json, os, re, shutil, subprocess, sys, threading, time, zlib
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

PORT = 18779
D = "/tmp/gjc-parity-filemention"


def png_bytes(w=4, h=4):
    # 고정 바이트의 최소 PNG(4x4 RGB 검정).
    def chunk(tag, data):
        c = tag + data
        return len(data).to_bytes(4, "big") + c + zlib.crc32(c).to_bytes(4, "big")
    raw = b"".join(b"\x00" + b"\x00\x00\x00" * w for _ in range(h))
    return (b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", w.to_bytes(4, "big") + h.to_bytes(4, "big") + b"\x08\x02\x00\x00\x00")
            + chunk(b"IDAT", zlib.compress(raw)) + chunk(b"IEND", b""))


def fixtures(work):
    os.makedirs(work + "/sub", exist_ok=True)
    os.makedirs(work + "/img", exist_ok=True)
    os.makedirs(work + "/src", exist_ok=True)
    open(work + "/a.txt", "w", encoding="utf-8", newline="").write("alpha content\nbeta\n")
    open(work + "/sub/nested.txt", "w", encoding="utf-8", newline="").write("nested body\n")
    open(work + "/sub/inner.md", "w", encoding="utf-8", newline="").write("# inner\n")
    open(work + "/big.txt", "w", encoding="utf-8", newline="").write("".join(f"line {i:04d} padding padding padding padding padding padding pad\n" for i in range(1, 301)))
    open(work + "/src/http_server_api_tests.rs", "w", encoding="utf-8", newline="").write("fn t() {}\n")
    open(work + "/img/pic.png", "wb").write(png_bytes())
    # 디렉터리 목록·작업 트리의 나이 칸·정렬을 고정한다(항목마다 다른 옛 시각 → "Nd ago").
    now = time.time()
    ages = {"big.txt": 1, "a.txt": 2, "img": 3, "img/pic.png": 4, "src": 5, "src/http_server_api_tests.rs": 6, "sub": 7, "sub/nested.txt": 8, "sub/inner.md": 9}
    for rel, days in ages.items():
        t = now - days * 86400
        os.utime(work + "/" + rel, (t, t))


def sse(events):
    return "".join(f"event: {e['type']}\ndata: {json.dumps(e, ensure_ascii=False)}\n\n" for e in events)


def answer():
    ev = [{"type": "message_start", "message": {"id": "msg_1", "type": "message", "role": "assistant", "model": "m", "content": [], "stop_reason": None, "stop_sequence": None,
                                                "usage": {"input_tokens": 100, "cache_creation_input_tokens": 0, "cache_read_input_tokens": 0, "output_tokens": 1}}}]
    ev.append({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}})
    ev.append({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "done"}})
    ev += [{"type": "content_block_stop", "index": 0}, {"type": "message_delta", "delta": {"stop_reason": "end_turn", "stop_sequence": None}, "usage": {"output_tokens": 20}}, {"type": "message_stop"}]
    return sse(ev)


CAPTURES = []


class H(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *a):
        pass

    def reply(self, code, ctype, data):
        self.send_response(code); self.send_header("content-type", ctype); self.send_header("content-length", str(len(data))); self.end_headers(); self.wfile.write(data)

    def do_GET(self):
        self.reply(404, "application/json", b'{"error":{"type":"not_found_error","message":"mock: no GET route"}}')

    def do_POST(self):
        raw = self.rfile.read(int(self.headers.get("content-length") or 0))
        if not self.path.split("?")[0].endswith("/messages"):
            return self.reply(404, "application/json", b'{"error":{"type":"not_found_error","message":"mock: no such route"}}')
        CAPTURES.append(json.loads(raw))
        self.reply(200, "text/event-stream", answer().encode())


# (이름, 인수 목록). 한 실행당 요청 하나로 끝나도록 프롬프트는 응답이 도구를 부르지 않게 둔다.
SCENES = [
    ("text", [["-p", "--model", "mock/m", "check @a.txt please"]]),
    ("paren", [["-p", "--model", "mock/m", "look (@a.txt) please"]]),
    ("comma", [["-p", "--model", "mock/m", "look @a.txt, please"]]),
    ("missing", [["-p", "--model", "mock/m", "see @gone.txt please"]]),
    ("directory", [["-p", "--model", "mock/m", "list @sub please"]]),
    ("large", [["-p", "--model", "mock/m", "open @big.txt please"]]),
    ("image", [["-p", "--model", "mock/m", "show @img/pic.png please"]]),
    ("fuzzy", [["-p", "--model", "mock/m", "run @serverapitests please"]]),
    ("email", [["-p", "--model", "mock/m", "mail foo@bar.com to me"]]),
    ("multi", [["-p", "--model", "mock/m", "check @a.txt and @sub/nested.txt please"]]),
    ("continue", [["-p", "--model", "mock/m", "check @a.txt please"], ["-p", "--model", "mock/m", "--continue", "check @a.txt please"]]),
]


def run(out, binary):
    os.makedirs(out, exist_ok=True)
    shutil.rmtree(D, ignore_errors=True)
    home, agent, work = D + "/home", D + "/agent", D + "/work"
    os.makedirs(agent); fixtures(work)
    srv = ThreadingHTTPServer(("127.0.0.1", PORT), H); threading.Thread(target=srv.serve_forever, daemon=True).start()
    open(agent + "/models.yml", "w").write(
        f"providers:\n  mock:\n    baseUrl: http://127.0.0.1:{PORT}\n    apiKey: sk-mock\n    api: anthropic-messages\n    auth: apiKey\n    models:\n    - id: m\n      name: mock\n"
        "      reasoning: false\n      input: [text, image]\n      cost: {input: 0, output: 0, cacheRead: 0, cacheWrite: 0}\n      contextWindow: 2000000\n      maxTokens: 8000\n")
    env = {"PATH": os.environ["PATH"], "HOME": home, "GJC_CODING_AGENT_DIR": agent, "GJC_NOTIFY": "off", "CI": "1", "TERM": "dumb"}
    results = {}
    cursor = 0
    for name, invocations in SCENES:
        requests = []
        for argv in invocations:
            p = subprocess.run([binary] + argv, cwd=work, env=env, stdin=subprocess.DEVNULL, capture_output=True, timeout=300)
            requests += CAPTURES[cursor:]
            cursor = len(CAPTURES)
            if p.returncode != 0:
                open(f"{out}/{name}.stderr.txt", "wb").write(p.stderr + b"\n---STDOUT---\n" + p.stdout)
        results[name] = {"requests": requests}
    # 세션 파일의 쓰기 시각 차례대로 모은다(실행 차례 = 장면 차례).
    files = sorted(glob.glob(agent + "/sessions/**/*.jsonl", recursive=True), key=lambda f: (os.path.getmtime(f), f))
    rows = [json.loads(l) for f in files for l in open(f, encoding="utf-8") if l.strip()]
    mentions = [r["message"] for r in rows if r.get("type") == "message" and r["message"].get("role") == "fileMention"]
    for m in mentions:
        m.pop("timestamp", None)
    json.dump({"scenes": results, "file_mentions": mentions}, open(out + "/results.json", "w", encoding="utf-8"), ensure_ascii=False, indent=1)
    srv.shutdown()
    print(binary, "mentions", len(mentions), "requests", len(CAPTURES))


def normalize(v):
    s = json.dumps(v, ensure_ascii=False)
    s = s.replace(D + "/work", "WORK").replace(D + "/home", "HOME").replace(D + "/agent", "AGENT")
    # 실행마다 다른 임의 값(세션 폴더·아티팩트 id 등)은 지운다.
    s = re.sub(r"_session-[0-9a-f-]{8,}", "_session-X", s)
    # 실행 시각 차이가 휘발 컨텍스트의 날짜·시각 칸에 남지 않게 지운다.
    s = re.sub(r"Today is \d{4}-\d{2}-\d{2} \(\w+\), the local time is \d{2}:\d{2}", "Today is X, the local time is X", s)
    return s


def cut(v, n=360):
    s = v if isinstance(v, str) else json.dumps(v, ensure_ascii=False)
    return s if len(s) <= n else s[: n // 2] + f"…({len(s)}자)…" + s[-n // 2 :]


def walk(p, q, path, sink):
    if isinstance(p, dict) and isinstance(q, dict):
        for k in dict.fromkeys(list(p) + list(q)):
            if k not in p:
                sink.append((f"{path}/{k}", "(없음)", cut(q[k])))
            elif k not in q:
                sink.append((f"{path}/{k}", cut(p[k]), "(없음)"))
            else:
                walk(p[k], q[k], f"{path}/{k}", sink)
    elif isinstance(p, list) and isinstance(q, list):
        for i in range(max(len(p), len(q))):
            if i >= len(p):
                sink.append((f"{path}[{i}]", "(없음)", cut(q[i])))
            elif i >= len(q):
                sink.append((f"{path}[{i}]", cut(p[i]), "(없음)"))
            else:
                walk(p[i], q[i], f"{path}[{i}]", sink)
    elif p != q:
        sink.append((path, cut(p), cut(q)))


def compare(a_dir, b_dir):
    a = json.load(open(a_dir + "/results.json", encoding="utf-8"))
    b = json.load(open(b_dir + "/results.json", encoding="utf-8"))
    bad = 0
    names = [n for n, _ in SCENES]
    for name in names:
        ra = a["scenes"][name]["requests"]
        rb = b["scenes"][name]["requests"]
        if len(ra) != len(rb):
            print(f"## {name}: 요청 수 원본 {len(ra)} / 재구현 {len(rb)}")
            bad += 1
            continue
        for i, (x, y) in enumerate(zip(ra, rb)):
            sink = []
            walk(normalize(x["messages"]), normalize(y["messages"]), "messages", sink)
            if sink:
                bad += 1
                print(f"## {name} 요청{i + 1}")
                for path, p, q in sink:
                    print(f"  {path}\n    원본   {p}\n    재구현 {q}")
    sink = []
    walk(a["file_mentions"], b["file_mentions"], "file_mentions", sink)
    if sink:
        bad += 1
        print("## 세션 fileMention 엔트리")
        for path, p, q in sink:
            print(f"  {path}\n    원본   {p}\n    재구현 {q}")
    print(f"요약: 장면 {len(names)}개, 다른 장면/비교 {bad}개")


if sys.argv[1] == "--compare":
    compare(sys.argv[2], sys.argv[3])
else:
    run(sys.argv[1], os.path.abspath(sys.argv[2]))
