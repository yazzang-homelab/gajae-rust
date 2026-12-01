#!/usr/bin/env python3
"""도구 결과 대조: 같은 도구 호출 목록을 원본과 재구현에 시켜, 세션 파일에 남은 도구 결과(`content`·`details`·`isError`)를 뽑는다.

`wire_capture.py`는 요청을 잡고, 이 도구는 도구 결과의 구조(`details`와 그 안의 `meta`)를 잡는다.
모의 프로바이더는 Anthropic Messages 형식으로 답하고, 받은 도구 결과 수로 다음 호출을 정한다.

사용: tool_details.py <out_dir> <binary>          시나리오를 돌려 <out_dir>/results.json을 쓴다
      tool_details.py --compare <orig_dir> <gjcn_dir>   두 결과를 견준다(다른 호출마다 경로와 양쪽 값을 낸다)
환경 변수: TOOL_DETAILS_ONLY=read,bash  이름이 맞는 호출만 돌린다.
"""
import glob, json, os, subprocess, sys, threading, time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

PORT = 18771
D = "/tmp/gjc-parity-tool-details"
WORK = D + "/work"


def fixtures():
    w = lambda name, text: open(f"{WORK}/{name}", "w", encoding="utf-8", newline="").write(text)
    w("data.txt", "".join(f"line {i} 한글\n" for i in range(1, 301)))
    w("small.txt", "하나\n둘\n셋")
    w("empty.txt", "")
    w("one.txt", "한 줄\n")
    w("big.txt", "".join(f"big line {i}\n" for i in range(1, 2001)))
    w("dense.txt", "".join(f"{i:04d} " + "가나다라마바사아자차" * 10 + "\n" for i in range(1, 401)))
    w("longfirst.txt", "x" * 30000 + "\n" + "".join(f"after {i}\n" for i in range(1, 6)))
    w("longlast.txt", "".join(f"before {i}\n" for i in range(1, 6)) + "y" * 30000)
    w("longmid.txt", "".join(f"head {i}\n" for i in range(1, 61)) + "z" * 12000 + "\n" + "".join(f"tail {i}\n" for i in range(1, 61)))
    w("wide.txt", "".join(f"{i} " + "w" * 1000 + "\n" for i in range(1, 6)))
    w("crlf.txt", "a\r\nb\r\nc\r\n")
    w("paren.txt", "call(arg\n${name} x{2}\ntrailing   \nlast\n")
    os.makedirs(f"{WORK}/many", exist_ok=True)
    for i in range(1, 131):
        w(f"many/f{i:03d}.txt", f"needle {i}\n")
    w("code.rs", "fn main() {\n    let needle = 1;\n    println!(\"{needle}\");\n}\n")
    # search 전체 일치 상한(INTERNAL_TOTAL_CAP 2000): 대상마다 파일 순서대로 2000개까지만, 넘친 파일은 버린다.
    os.makedirs(f"{WORK}/cap", exist_ok=True)
    w("cap/a.txt", "kap\n" * 1990)
    w("cap/b.txt", "kap\nx\n" * 15)
    w("cap/c.txt", "kap\n")
    os.makedirs(f"{WORK}/capmany", exist_ok=True)
    for i in range(1, 151):
        w(f"capmany/f{i:03d}.txt", "kap\n" * 15)
    # 이미지: 작은 PNG·JPEG·GIF·WebP, 큰 PNG(축소), 확장자만 PNG인 글, 깨진 PNG 머리.
    from PIL import Image
    os.makedirs(f"{WORK}/img", exist_ok=True)
    grad = lambda w, h: Image.frombytes("RGB", (w, h), bytes((x * 7 + y * 3) % 256 for y in range(h) for x in range(w) for _ in range(3)))
    grad(16, 12).save(f"{WORK}/img/small.png")
    grad(40, 30).save(f"{WORK}/img/photo.jpg", quality=80)
    grad(10, 10).convert("P").save(f"{WORK}/img/anim.gif")
    grad(20, 20).save(f"{WORK}/img/pic.webp")
    grad(3000, 1000).save(f"{WORK}/img/huge.png")
    w("img/fake.png", "not really a png\n")
    open(f"{WORK}/img/broken.png", "wb").write(b"\x89PNG\r\n\x1a\n" + b"\x00" * 20)
    # 수정 시각을 파일마다 한 시간씩 벌려 둔다. 같은 밀리초에 만든 파일의 순서와 나이 칸이 실행마다 달라지지 않게 한다.
    now = time.time()
    names = sorted(os.path.relpath(os.path.join(root, f), WORK) for root, _, fs in os.walk(WORK) for f in fs)
    for i, name in enumerate(names):
        t = now - (i + 2) * 3600 - 1800
        os.utime(f"{WORK}/{name}", (t, t))
    t = now - 3600 - 1800
    os.utime(f"{WORK}/many", (t, t))


R = lambda path, **kw: ("read", dict({"path": path}, **kw))
CALLS = [
    # 선택자 없는 읽기(receipt): 기본 방향, head/last/both
    R("data.txt"), R("data.txt", truncation="head"), R("data.txt", truncation="last"), R("data.txt", truncation="both"),
    R("small.txt"), R("empty.txt"), R("one.txt"), R("crlf.txt"),
    R("dense.txt"), R("dense.txt", truncation="head"), R("dense.txt", truncation="both"),
    R("longfirst.txt"), R("longfirst.txt", truncation="head"), R("longfirst.txt", truncation="both"),
    R("longlast.txt"), R("longlast.txt", truncation="head"), R("longlast.txt", truncation="both"),
    R("longmid.txt"), R("longmid.txt", truncation="both"), R("wide.txt"), R("wide.txt", truncation="head"),
    # 줄 범위
    R("data.txt:5-7"), R("data.txt:1-8"), R("data.txt:290-"), R("data.txt:100"), R("data.txt:299-301"), R("data.txt:301"), R("data.txt:9999"),
    R("data.txt:5+3"), R("data.txt:5-7", truncation="last"), R("data.txt:5-7", truncation="both"), R("data.txt:10-", truncation="last"),
    R("big.txt:1-1500"), R("big.txt:100-"), R("big.txt:100-", truncation="last"), R("big.txt:100-", truncation="both"), R("big.txt:1-1500", truncation="both"),
    R("dense.txt:1-200"), R("dense.txt:1-200", truncation="last"), R("longfirst.txt:1-3"), R("longfirst.txt:2-4"), R("longmid.txt:55-65"), R("longlast.txt:4-6"), R("longlast.txt:4-6", truncation="last"),
    R("wide.txt:2-3"), R("small.txt:2"), R("small.txt:1-3"), R("empty.txt:1"), R("crlf.txt:2-3"),
    # raw
    R("data.txt:raw"), R("small.txt:raw"), R("data.txt:raw:5-6"), R("data.txt:5-6:raw"), R("wide.txt:raw:2-2"), R("longfirst.txt:raw"), R("empty.txt:raw"), R("data.txt:raw", truncation="last"),
    # 다중 범위
    R("data.txt:5-7,100-102"), R("data.txt:5-7,6-9"), R("data.txt:5-7,9999-10000"), R("data.txt:raw:5-6,10-11"), R("big.txt:1-3,1998-2000", truncation="last"),
    # 이미지
    R("img/small.png"), R("img/photo.jpg"), R("img/anim.gif"), R("img/pic.webp"), R("img/huge.png"), R("img/fake.png"), R("img/broken.png"), R("img/small.png:1-2"), R("img/small.png:raw"), R("img"),
    # 디렉터리·오류
    R("many"), R("many", truncation="last"), R("many:1-5"), R("nope.txt"), R("data.txt:abc"),
    # 그 밖의 도구
    ("bash", {"command": "true"}), ("bash", {"command": "seq 1 20"}), ("bash", {"command": "seq 1 5000"}), ("bash", {"command": "echo out; echo err >&2; exit 3"}),
    ("bash", {"command": "head -c 40000 /dev/zero | tr '\\0' 'q'"}), ("bash", {"command": "sleep 5", "timeout": 1}), ("bash", {"command": "echo hi", "timeout": 5}),
    ("search", {"pattern": "line 29\\d", "paths": ["data.txt"]}), ("search", {"pattern": "needle"}), ("search", {"pattern": "needle", "paths": ["many"]}), ("search", {"pattern": "zzzz-none"}),
    ("search", {"pattern": "big line 1\\d\\d\\d", "paths": ["big.txt"]}), ("search", {"pattern": "NEEDLE", "i": True, "paths": ["code.rs"]}),
    ("find", {"paths": ["*.txt"]}), ("find", {"paths": ["many/*.txt"]}), ("find", {"paths": ["**/*.rs"]}), ("find", {"paths": ["**/*.zzz"]}), ("find", {"paths": ["many/*.txt"], "limit": 10}),
    ("write", {"path": "sub/new.txt", "content": "hello\n한글\n"}), ("write", {"path": "sub/new.txt", "content": "again\n"}),
    ("edit", {"input": "§small.txt\n≔1zz\nx"}), ("nope", {}), ("read", {}),
    # bash: 한도 조정 안내, 실패와 산출물, cwd·env, 제어열, 긴 sleep 권고
    ("bash", {"command": "echo ok", "timeout": 0.2}), ("bash", {"command": "echo ok", "timeout": 4000}), ("bash", {"command": "seq 1 5000; exit 2"}),
    ("bash", {"command": "printf hi; exit 3"}), ("bash", {"command": "exit 3"}), ("bash", {"command": "kill -KILL $$"}),
    ("bash", {"command": "cd many && pwd"}), ("bash", {"command": "echo $FOO", "env": {"FOO": "bar"}}), ("bash", {"command": "true", "cwd": "missing"}),
    ("bash", {"command": "printf '\\033[31mred\\033[0m\\n'"}), ("bash", {"command": "sleep 130", "timeout": 1}), ("bash", {"command": "echo 한글; sleep 3", "timeout": 1}),
    # search: 여러 경로, 없는 경로, 쪽 넘기기, 긴 줄, 여러 줄 패턴, 사이 뜬 줄, 오류
    ("search", {"pattern": "needle", "paths": ["code.rs", "many/f001.txt"]}), ("search", {"pattern": "needle", "paths": ["code.rs", "gone.txt"]}),
    ("search", {"pattern": "needle", "paths": ["many/*.txt"]}), ("search", {"pattern": "needle", "paths": ["many/*.txt"], "skip": 120}),
    ("search", {"pattern": "xxxxx", "paths": ["longfirst.txt"]}), ("search", {"pattern": "after 1", "paths": ["longfirst.txt"]}), ("search", {"pattern": "call(", "paths": ["paren.txt"]}),
    ("search", {"pattern": "{name}", "paths": ["paren.txt"]}), ("search", {"pattern": "trailing", "paths": ["paren.txt"]}),
    ("search", {"pattern": "(?<!line 1)0 한글", "paths": ["data.txt"]}), ("search", {"pattern": "line (\\d)\\1 ", "paths": ["data.txt"]}), ("search", {"pattern": "LINE (\\d)\\1 한글\\n(?=line 34)", "paths": ["data.txt"], "i": True}), ("search", {"pattern": "head 1\\nhead 2", "paths": ["longmid.txt"]}),
    ("search", {"pattern": "line (5|9) ", "paths": ["data.txt"]}), ("search", {"pattern": "needle", "paths": ["many", "code.rs"]}),
    ("search", {"pattern": "x", "paths": ["gone1", "gone2"]}), ("search", {"pattern": "(unclosed"}), ("search", {"pattern": "needle", "paths": ["gone.txt"]}),
    # find: 여러 경로, 없는 경로, 파일 하나, 끝 빗금
    ("find", {"paths": ["many", "code.rs"], "limit": 3}), ("find", {"paths": ["code.rs", "gone"]}), ("find", {"paths": ["gone"]}), ("find", {"paths": ["many/"], "limit": 2}),
    ("find", {"paths": ["code.rs"]}), ("find", {"paths": ["many/*.txt", "*.rs"], "limit": 5}),
    ("write", {"path": WORK + "/sub/./abs.txt", "content": "x"}),
    # search 전체 일치 상한
    ("search", {"pattern": "kap", "paths": ["cap"]}), ("search", {"pattern": "kap", "paths": ["capmany"]}), ("search", {"pattern": "kap", "paths": ["capmany"], "skip": 120}),
    ("search", {"pattern": "kap", "paths": ["cap", "capmany/f001.txt"]}), ("search", {"pattern": "kap", "paths": ["cap/a.txt"]}), ("search", {"pattern": "kap\\nx", "paths": ["cap"]}),
    ("search", {"pattern": "kap", "paths": ["cap/a.txt", "cap/b.txt", "capmany/f001.txt"]}), ("search", {"pattern": "x\\nkap", "paths": ["cap/b.txt"]}),
]
# 인자 검증 문구(B-11): 타입 불일치·enum·범위·모르는 키·강제 변환·여러 문제. TOOL_DETAILS_SET=validate로 이 목록만 돌린다.
VALIDATE = [
    ("read", {"path": 123}), ("read", {"path": None}), ("read", {"path": True}), ("read", {"path": ["a"]}), ("read", {"path": {"a": 1}}),
    ("read", {"path": "small.txt", "truncation": "middle"}), ("read", {"path": "small.txt", "truncation": 5}), ("read", {"path": "small.txt", "truncation": "null"}),
    ("read", {"path": "small.txt", "extra": "y"}), ("read", {"path": "small.txt", "a": 1, "b": 2}), ("read", {"path": 1, "truncation": "zz", "foo": 1}),
    ("bash", {"command": 123}), ("bash", {"command": "echo hi", "timeout": "abc"}), ("bash", {"command": "echo hi", "timeout": "5"}), ("bash", {"command": "echo hi", "timeout": None}),
    ("bash", {"command": "echo hi", "pty": "yes"}), ("bash", {"command": "echo hi", "pty": "true"}), ("bash", {"command": "echo hi", "env": "x"}), ("bash", {"command": "echo hi", "env": {"A": 1}}),
    ("bash", {"command": ["echo", "hi"]}), ("bash", {"command": "echo hi", "timeout": -5}), ("bash", {"command": "echo hi", "timeout": True}),
    ("find", {"paths": "*.txt"}), ("find", {"paths": []}), ("find", {"paths": ["*.txt"], "timeout": 100}), ("find", {"paths": ["*.txt"], "timeout": 0.1}),
    ("find", {"paths": ["*.txt"], "limit": 2, "zz": 1}), ("find", {"paths": "[\"*.rs\"]"}), ("find", {"paths": ["*.rs"], "zz": 1}),
    ("find", {"paths": ["*.txt"], "limit": -1}), ("find", {"paths": ["*.txt"], "limit": 1.5}), ("find", {"paths": ["*.txt"], "limit": "3"}), ("find", {"paths": [1, 2]}), ("find", {}),
    ("search", {"pattern": 1}), ("search", {}), ("search", {"pattern": "x", "paths": [1, 2]}), ("search", {"pattern": "needle", "i": "true", "paths": ["code.rs"]}),
    ("search", {"pattern": "needle", "skip": -1, "paths": ["code.rs"]}), ("search", {"pattern": "needle", "paths": "code.rs"}),
    ("write", {"path": "v.txt"}), ("write", {"content": "a"}), ("write", {"path": 5, "content": 6}), ("edit", {"input": 5}), ("edit", {}),
    ("bash", {"command": "echo hi", "env": {"1BAD": "x"}}), ("bash", {"command": "echo hi", "timeout": "5s"}), ("bash", {"command": "echo hi", "timeout": " 7 "}),
    ("bash", {"command": "echo hi", "zz": 1}), ("read", {"path": "small.txt", "truncation": None}), ("search", {"pattern": "needle", "paths": ["code.rs"], "gitignore": "false"}),
    ("write", {"path": "w2.txt", "content": "x", "extra": 1}), ("write", {"path": 5}), ("write", {"path": "w1.txt", "content": "null"}), ("write", {"path": "w3.txt", "content": None}),
    ("read", "notobject"), ("read", ["x"]),
]
if os.environ.get("TOOL_DETAILS_SET") == "nonobject":
    # 객체가 아닌 도구 인자: 원본은 Anthropic 디코더가 던져 턴을 오류로 끝낸다.
    CALLS = [("read", "notobject")]
if os.environ.get("TOOL_DETAILS_SET") == "validate":
    # 오형 호출 5연속이면 턴이 멈추므로 사이마다 정상 호출을 끼운다.
    CALLS = [c for v in VALIDATE for c in (v, ("read", {"path": "one.txt"}))]
only = [s for s in os.environ.get("TOOL_DETAILS_ONLY", "").split(",") if s]
if only:
    CALLS = [c for c in CALLS if c[0] in only]


def sse(events):
    return "".join(f"event: {e['type']}\ndata: {json.dumps(e, ensure_ascii=False)}\n\n" for e in events)


def answer(body):
    n = sum(1 for m in body.get("messages", []) if isinstance(m.get("content"), list) for b in m["content"] if b.get("type") == "tool_result")
    ev = [{"type": "message_start", "message": {"id": f"msg_{n}", "type": "message", "role": "assistant", "model": "m", "content": [], "stop_reason": None, "stop_sequence": None,
                                                 "usage": {"input_tokens": 100, "cache_creation_input_tokens": 0, "cache_read_input_tokens": 0, "output_tokens": 1}}}]
    if n < len(CALLS):
        name, args = CALLS[n]
        ev.append({"type": "content_block_start", "index": 0, "content_block": {"type": "tool_use", "id": f"toolu_{n:03d}", "name": name, "input": {}}})
        ev.append({"type": "content_block_delta", "index": 0, "delta": {"type": "input_json_delta", "partial_json": json.dumps(args, ensure_ascii=False)}})
        stop = "tool_use"
    else:
        ev.append({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}})
        ev.append({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "all done"}})
        stop = "end_turn"
    ev += [{"type": "content_block_stop", "index": 0}, {"type": "message_delta", "delta": {"stop_reason": stop, "stop_sequence": None}, "usage": {"output_tokens": 20}}, {"type": "message_stop"}]
    return sse(ev)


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
        self.reply(200, "text/event-stream", answer(json.loads(raw)).encode())


def run(out, binary):
    os.makedirs(out, exist_ok=True)
    subprocess.run(["rm", "-rf", D]); agent = D + "/agent"; os.makedirs(agent); os.makedirs(WORK)
    fixtures()
    srv = ThreadingHTTPServer(("127.0.0.1", PORT), H); threading.Thread(target=srv.serve_forever, daemon=True).start()
    open(agent + "/models.yml", "w").write(
        f"providers:\n  mock:\n    baseUrl: http://127.0.0.1:{PORT}\n    apiKey: sk-mock\n    api: anthropic-messages\n    auth: apiKey\n    models:\n    - id: m\n      name: mock\n"
        "      reasoning: false\n      input: [INPUT]\n      cost: {input: 0, output: 0, cacheRead: 0, cacheWrite: 0}\n      contextWindow: 2000000\n      maxTokens: 8000\n".replace("INPUT", os.environ.get("TOOL_DETAILS_INPUT", "text")))
    env = {"PATH": os.environ["PATH"], "HOME": D, "GJC_CODING_AGENT_DIR": agent, "GJC_NOTIFY": "off", "CI": "1", "TERM": "dumb"}
    if "GJC_NO_WEBP" in os.environ:
        env["GJC_NO_WEBP"] = os.environ["GJC_NO_WEBP"]
    p = subprocess.run([binary, "-p", "--model", "mock/m", "do the thing"], cwd=WORK, env=env, stdin=subprocess.DEVNULL, capture_output=True, timeout=600)
    files = glob.glob(agent + "/sessions/**/*.jsonl", recursive=True)
    rows = [json.loads(l) for f in files for l in open(f, encoding="utf-8") if l.strip()]
    got = [r["message"] for r in rows if r.get("type") == "message" and r["message"].get("role") == "toolResult"]
    results = [{"name": name, "args": args, "content": m.get("content"), "details": m.get("details"), "isError": m.get("isError")} for (name, args), m in zip(CALLS, got)]
    json.dump(results, open(out + "/results.json", "w", encoding="utf-8"), ensure_ascii=False, indent=1)
    open(out + "/stderr.txt", "wb").write(p.stderr); open(out + "/exit.txt", "w").write(str(p.returncode))
    print(binary, "exit", p.returncode, "calls", len(CALLS), "results", len(got), "stdout", p.stdout[-40:])


def cut(v, n=420):
    s = json.dumps(v, ensure_ascii=False)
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
    elif p != q:
        sink.append((path, cut(p), cut(q)))


def compare(a_dir, b_dir):
    a = json.load(open(a_dir + "/results.json", encoding="utf-8")); b = json.load(open(b_dir + "/results.json", encoding="utf-8"))
    print(f"결과 수: 원본 {len(a)} / 재구현 {len(b)}")
    bad = {"content": 0, "details": 0, "isError": 0}
    for i, (x, y) in enumerate(zip(a, b)):
        sink = []
        for key in bad:
            before = len(sink)
            walk(x[key], y[key], key, sink)
            bad[key] += len(sink) > before
        if sink:
            print(f"## {i} {x['name']} {json.dumps(x['args'], ensure_ascii=False)}")
            for path, p, q in sink:
                print(f"  {path}\n    원본   {p}\n    재구현 {q}")
    print("요약(다른 호출 수):", json.dumps(bad, ensure_ascii=False), "/", len(a))


if sys.argv[1] == "--compare":
    compare(sys.argv[2], sys.argv[3])
else:
    run(sys.argv[1], os.path.abspath(sys.argv[2]))
