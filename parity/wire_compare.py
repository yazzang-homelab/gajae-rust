#!/usr/bin/env python3
"""`wire_capture.py`가 잡은 원본과 재구현의 요청을 견준다.

사용: wire_compare.py <api> [<out 뿌리>]   (기본 뿌리: out/wire/<anthropic|responses>, 그 아래 orig·gjcn)
견주는 것: POST 요청 수, 경로, 헤더(첫 요청), 본문의 최상위 키와 값, 시스템 글, 도구(이름·설명·스키마), 메시지(요청마다 전부).
다른 곳은 JSON 경로와 양쪽 값을 낸다. 끝줄에 요약을 낸다.
"""
import json, re, sys

api = sys.argv[1]
short = {"anthropic-messages": "anthropic", "openai-responses": "responses"}[api]
root = sys.argv[2] if len(sys.argv) > 2 else f"out/wire/{short}"
# 실행마다 달라지는 값은 견주기 전에 자리 표시로 바꾼다: 세션 id(UUID v7), 휘발 컨텍스트의 현재 시각.
VOLATILE = [(re.compile(r"[0-9a-f]{8}-[0-9a-f]{4}-7[0-9a-f]{3}-[0-9a-f]{4}-[0-9a-f]{12}"), "<세션 id>"), (re.compile(r"the local time is \d\d:\d\d"), "the local time is <시각>"),
            # OAuth 청구 머리말: 빌드 꼬리는 무작위, cch는 세션 id·시각이 든 본문의 해시라 실행마다 다르다(해시 규칙은 단위 시험으로 확인).
            (re.compile(r"cc_version=([0-9.]+)\.[0-9a-f]{3}; cc_entrypoint=sdk-cli; cch=[0-9a-f]{5};"), r"cc_version=\1.<빌드>; cc_entrypoint=sdk-cli; cch=<해시>;")]


def read_requests(who):
    text = open(f"{root}/{who}/requests.json", encoding="utf-8").read()
    for pattern, mark in VOLATILE:
        text = pattern.sub(mark, text)
    return json.loads(text)


load = lambda who: [r for r in read_requests(who) if r["method"] == "POST"]
a, b = load("orig"), load("gjcn")
others = lambda who: sorted({(r["method"], r["path"]) for r in read_requests(who) if r["method"] != "POST"})
rd = lambda who, f: open(f"{root}/{who}/{f}", "rb").read()
cut = lambda v: json.dumps(v, ensure_ascii=False)[:260]
diffs = []


def walk(p, q, path, sink):
    if type(p) is not type(q):
        sink.append((path, cut(p), cut(q)))
    elif isinstance(p, dict):
        for k in dict.fromkeys(list(p) + list(q)):
            if k not in p:
                sink.append((f"{path}/{k}", "(없음)", cut(q[k])))
            elif k not in q:
                sink.append((f"{path}/{k}", cut(p[k]), "(없음)"))
            else:
                walk(p[k], q[k], f"{path}/{k}", sink)
    elif isinstance(p, list):
        if len(p) != len(q):
            sink.append((path + " 길이", str(len(p)), str(len(q))))
        for i, (x, y) in enumerate(zip(p, q)):
            walk(x, y, f"{path}[{i}]", sink)
    elif p != q:
        sink.append((path, cut(p), cut(q)))


print(f"POST 요청 수: 원본 {len(a)} / gjcn {len(b)}; POST 밖의 요청: 원본 {others('orig')} / gjcn {others('gjcn')}")
print("stdout 같음:", rd("orig", "stdout.txt") == rd("gjcn", "stdout.txt"), "| 종료 코드:", rd("orig", "exit.txt").decode(), rd("gjcn", "exit.txt").decode())
print("경로:", sorted({r["path"] for r in a}), sorted({r["path"] for r in b}))
ha, hb = a[0]["headers"], b[0]["headers"]
print("헤더(첫 요청):")
for k in sorted(set(ha) | set(hb)):
    if ha.get(k) != hb.get(k):
        print(f"  {k}: {str(ha.get(k))[:100]} | {str(hb.get(k))[:100]}")
sys_key, msg_key = ("system", "messages") if api == "anthropic-messages" else ("instructions", "input")
name_of = lambda t: t.get("name") or (t.get("function") or {}).get("name")
totals = {"본문 값": 0, "시스템": 0, "도구": 0, "재구현에 없는 도구": 0, "메시지": 0}
seen = set()
for i, (ra, rb) in enumerate(zip(a, b)):
    x, y = ra["body"], rb["body"]
    for k in dict.fromkeys(list(x) + list(y)):
        if k in (sys_key, msg_key, "tools"):
            continue
        if x.get(k) != y.get(k):
            totals["본문 값"] += 1
            line = f"본문 {k}: {cut(x.get(k))} | {cut(y.get(k))}"
            # 요청마다 달라지는 값(세션 id 등)은 한 번만 보인다.
            key = (k, k in y, k in x)
            if key not in seen:
                seen.add(key); print(f"[요청 {i}] {line}")
    if x.get(sys_key) != y.get(sys_key):
        totals["시스템"] += 1
        if i == 0:
            sink = []; walk(x.get(sys_key), y.get(sys_key), sys_key, sink)
            for path, p, q in sink[:4]:
                print(f"[요청 0] {path}: {p} | {q}")
            # 글 블록은 처음 갈라지는 곳의 앞뒤를 보인다.
            sa, sb = x.get(sys_key), y.get(sys_key)
            texts = lambda v: [v] if isinstance(v, str) else [blk.get("text", "") for blk in v or [] if isinstance(blk, dict)]
            for n, (p, q) in enumerate(zip(texts(sa), texts(sb))):
                if p != q:
                    at = next((j for j, (c, d) in enumerate(zip(p, q)) if c != d), min(len(p), len(q)))
                    print(f"[요청 0] {sys_key} 글 {n}: 길이 {len(p)} | {len(q)}, 처음 갈라지는 곳 {at}: {p[max(0, at - 60):at + 120]!r} | {q[max(0, at - 60):at + 120]!r}")
    ta, tb = x.get("tools") or [], y.get("tools") or []
    if i == 0:
        print("도구 이름:", [name_of(t) for t in ta], "|", [name_of(t) for t in tb])
        totals["재구현에 없는 도구"] = len({name_of(t) for t in ta} - {name_of(t) for t in tb})
    for t in tb:
        m = [u for u in ta if name_of(u) == name_of(t)]
        if m and m[0] != t:
            totals["도구"] += 1
            if i == 0:
                sink = []; walk(m[0], t, f"tools[{name_of(t)}]", sink)
                for path, p, q in sink:
                    print(f"[요청 0] {path}: {p} | {q}")
    ma, mb = x.get(msg_key) or [], y.get(msg_key) or []
    if not isinstance(ma, list) or not isinstance(mb, list):
        if ma != mb:
            totals["메시지"] += 1; print(f"[요청 {i}] {msg_key}: {cut(ma)} | {cut(mb)}")
        continue
    if len(ma) != len(mb):
        totals["메시지"] += 1; print(f"[요청 {i}] {msg_key} 개수: {len(ma)} | {len(mb)}")
    if i == len(a) - 1:
        for j, (p, q) in enumerate(zip(ma, mb)):
            if p != q:
                totals["메시지"] += 1
                sink = []; walk(p, q, f"{msg_key}[{j}]", sink)
                for path, pv, qv in sink[:6]:
                    print(f"[마지막 요청] {path}: {pv} | {qv}")
print("요약(다른 곳 수):", json.dumps(totals, ensure_ascii=False))
