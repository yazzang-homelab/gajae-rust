#!/usr/bin/env python3
"""browser 도구 대조: 127.0.0.1의 시험 페이지(이 스크립트가 띄움)에 같은 도구 호출 대본을 원본과 재구현에 주고(`/usr/bin/chromium` 헤드리스)
모델 요청(도구 결과 글·스키마)·세션 엔트리·파일 목록을 견준다. 바깥 사이트에는 가지 않는다.

사용: browser_probe.py <시나리오> <out_뿌리> <원본 실행 파일> <재구현 실행 파일>   (시나리오 `list`면 목록)
"""
import json, os, re, sys, threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import remote_tools_probe as rtp

PAGE_PORT = int(os.environ.get("BROWSER_PROBE_PORT", "18935"))
U = f"http://127.0.0.1:{PAGE_PORT}"
call, script = rtp.call, rtp.script

PAGES = {
    "/": """<!doctype html><html><head><title>시험 페이지</title></head><body>
<main><article><h1>제목 하나</h1><p>첫 문단입니다. 읽기 추출을 시험합니다. 이 문단은 충분히 길어서 가독성 추출이 본문으로 인식하도록 여러 문장을 담고 있습니다. 둘째 문장입니다. 셋째 문장입니다.</p>
<p>둘째 문단. <a href="/two">다음 쪽</a> 링크가 있습니다. 그리고 또 길게 이어지는 문장이 필요하므로 내용을 더 붙입니다. 가나다라마바사 아자차카타파하.</p></article></main>
<form onsubmit="document.getElementById('out').textContent='제출:'+document.getElementById('name').value; return false;">
<label for="name">이름</label><input id="name" name="name" type="text">
<select id="sel" name="sel"><option value="a">A</option><option value="b">B</option></select>
<input id="chk" type="checkbox"><button id="go" type="submit">보내기</button></form>
<button id="btn" onclick="document.getElementById('out').textContent='눌림'">누르기</button>
<div id="out">대기</div></body></html>""",
    "/two": "<!doctype html><html><head><title>둘째 쪽</title></head><body><main><p>둘째 쪽 본문</p><a href='/'>처음으로</a></main></body></html>",
}


class H(BaseHTTPRequestHandler):
    def log_message(self, *a):
        pass

    def do_GET(self):
        body = PAGES.get(self.path.split("?")[0])
        if body is None:
            self.send_response(404); self.end_headers(); return
        b = body.encode()
        self.send_response(200); self.send_header("content-type", "text/html; charset=utf-8"); self.send_header("content-length", str(len(b))); self.end_headers(); self.wfile.write(b)


def B(**a):
    return call("browser", **a)


def act(*steps, name="main"):
    return B(action="act", name=name, actions=list(steps))


SC = {
    "open": script(B(action="open", url=U), B(action="open", url=U + "/two"), B(action="close"), B(action="close", name="zz"), B(action="close", all=True)),
    "open-errors": script(B(action="act", name="nope", actions=[{"verb": "observe"}]), B(action="open", name="x", url=U + "/none"), B(action="act", name="x", actions=[]),
                          B(action="run", name="nope", code="return 1"), B(action="open", name="y", url="http://127.0.0.1:1/"), B(action="close", all=True)),
    "observe": script(B(action="open", url=U), act({"verb": "observe"}), act({"verb": "observe", "include_all": True}), act({"verb": "observe", "viewport_only": True}), B(action="close", all=True)),
    "extract": script(B(action="open", url=U), act({"verb": "extract"}), act({"verb": "extract", "format": "text"}), B(action="close", all=True)),
    "interact": script(B(action="open", url=U), act({"verb": "observe"}),
                       act({"verb": "type", "selector": "#name", "text": "홍길동"}, {"verb": "click", "selector": "#go"}),
                       act({"verb": "fill", "selector": "#name", "value": "채움"}, {"verb": "click", "selector": "#btn"}),
                       act({"verb": "select", "selector": "#sel", "values": ["b"]}, {"verb": "press", "key": "Tab"}, {"verb": "scroll", "dy": 100}, {"verb": "wait", "ms": 50}, {"verb": "wait", "selector": "#out"}),
                       act({"verb": "click", "selector": "text/다음 쪽"}, {"verb": "navigate", "url": U + "/two"}, {"verb": "back"}),
                       act({"verb": "click", "id": 1}), act({"verb": "observe"}), act({"verb": "click", "id": 2}, {"verb": "type", "id": 2, "text": "ab"}),
                       act({"verb": "click", "selector": "#none"}), B(action="close", all=True)),
    "text-click": script(B(action="open", url=U), act({"verb": "click", "selector": "text/다음 쪽"}), act({"verb": "observe"}), B(action="close", all=True)),
    "screenshot": script(B(action="open", url=U), act({"verb": "screenshot"}), B(action="close", all=True)),
    "validate": script(B(action="open", url=U), act({"verb": "navigate"}), act({"verb": "click"}), act({"verb": "type", "selector": "#name"}), act({"verb": "bogus"}), act({"verb": "scroll"}), B(action="close", all=True)),
}

if __name__ == "__main__":
    if sys.argv[1] == "list":
        print("\n".join(SC)); sys.exit(0)
    sc, outroot, orig_bin, gjcn_bin = sys.argv[1:5]
    srv = ThreadingHTTPServer(("127.0.0.1", PAGE_PORT), H); threading.Thread(target=srv.serve_forever, daemon=True).start()
    rtp.TOOLS = ("browser",)
    old = rtp.norm
    rtp.norm = lambda t: re.sub(r"the local time is \d\d:\d\d", "the local time is HH:MM", re.sub(r"gjc-sshots-\w+", "gjc-sshots-X", old(t)))
    rtp.SCENARIOS["b"] = (SC[sc], rtp.setup_nogit)
    for who, b in (("orig", orig_bin), ("gjcn", gjcn_bin)):
        rtp.run(f"{outroot}/{sc}/{who}", b, "b")
    rtp.compare(f"{outroot}/{sc}/orig", f"{outroot}/{sc}/gjcn")
