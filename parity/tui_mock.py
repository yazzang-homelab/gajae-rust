#!/usr/bin/env python3
"""TUI 화면 대조용 모의 openai-completions 서버(요청마다 같은 답을 준다).

사용법: tui_mock.py <포트> [기록 파일]
마지막 사용자 말(도구 결과가 오기 전의 것)에 따라 답한다:
  '느린'      → 글자를 0.4초 간격으로 40덩이 흘린다(중단·추가 입력 시험용).
  '긴글 N'    → N줄의 글을 빠르게 흘린다(스트리밍 부하 시험용). '긴글 N 천천'은 줄 사이 0.1초.
  '긴코드 N'  → N줄짜리 코드 블록 하나를 흘린다(끝나지 않은 큰 블록 부하 시험용).
  '긴표 N'    → N행짜리 표 하나를 흘린다(끝나지 않은 큰 표 부하 시험용).
  '접힌표'    → 칸이 여러 줄로 접히는 표를 낸다(복사 주석의 칸 이음 시험용).
  '탭코드'    → 탭이 든 코드 블록(최상위와 목록 안)을 낸다(복사 주석의 원래 탭 되살리기 시험용).
  '여럿읽기: 경로 경로 …' → 한 메시지에서 read 도구를 경로마다 나란히 부르고, 결과가 오면 글로 마무리한다.
  '도구: 명령' → bash 도구로 그 명령을 돌리고, 결과가 오면 글로 마무리한다.
  '피티와이: 명령' → bash 도구를 `pty: true`로 돌린다(로컬 PTY 오버레이 대조용). 결과가 오면 글로 마무리한다.
  '감시: 명령'  → search_tool_bm25로 monitor를 켠 뒤 monitor 도구로 그 명령을 건다.
  '크론: 식|프롬프트' → search_tool_bm25로 cron을 켠 뒤 cron op=create를 부른다.
  '질문단일' / '질문복수' / '질문둘' / '질문심화'(심화 면접 라운드 질문) → `search_tool_bm25`로 ask를 켠 뒤 `ask` 도구를 부른다(선택지 하나 / multi / 질문 두 개). 도구 결과가 오면 그 글을
                `ASKRESULT<<…>>`로 감싸 답으로 낸다(모델에 간 도구 결과를 화면에서 확인하려는 것). 기록 파일에는 `tool_results`로 남는다.
  '생각'      → reasoning_content를 먼저 흘린 뒤 글로 답한다.
  '오류내기'   → HTTP 400으로 거절한다.
  제목 요청    → `set_title` 도구가 있는 요청(세션 제목 자동 생성)에는 도구 호출 `set_title`({"title": "Mock Session Title"})로 답한다.
  그 밖        → 고정 문장 + 마크다운 한 덩이.
기록 파일(인자나 환경 변수 TUI_MOCK_LOG)에는 요청마다 한 줄을 남긴다. 제목 요청은 `kind: title`과 모델·시스템 프롬프트·사용자 말·
도구 이름·tool_choice·출력 한도를 함께 적는다.
"""
import asyncio, json, os, sys

PORT = int(sys.argv[1])
LOG = sys.argv[2] if len(sys.argv) > 2 else os.environ.get("TUI_MOCK_LOG")


# TUI_MOCK_REAL_USAGE=1: 고정 사용량 대신 요청 본문 길이/4를 prompt_tokens로 알린다(자동 압축이 일어나는 긴 soak용).
REAL_USAGE = os.environ.get("TUI_MOCK_REAL_USAGE") == "1"
CUR_PROMPT_TOKENS = 0


def chunk(delta, finish=None, usage=None):
    body = {"id": "c1", "object": "chat.completion.chunk", "model": "m", "choices": [{"index": 0, "delta": delta, "finish_reason": finish}]}
    if usage:
        if REAL_USAGE:
            usage = {"prompt_tokens": CUR_PROMPT_TOKENS, "completion_tokens": 20, "total_tokens": CUR_PROMPT_TOKENS + 20}
        body["usage"] = usage
    return "data: " + json.dumps(body, ensure_ascii=False) + "\n\n"


def text_of(m):
    c = m.get("content")
    return c if isinstance(c, str) else " ".join(p.get("text", "") for p in (c or []) if isinstance(p, dict))


def _q(i, text, labels, multi=False, rec=None):
    q = {"id": i, "question": text, "options": [{"label": l} for l in labels]}
    if multi:
        q["multi"] = True
    if rec is not None:
        q["recommended"] = rec
    return q


ASKS = {
    "질문단일": {"questions": [_q("approach", "어느 방식으로 진행할까요?", ["빠르게", "안전하게", "균형"], rec=1)]},
    "질문복수": {"questions": [_q("features", "넣을 기능을 모두 고르세요", ["로그인", "검색", "알림"], multi=True)]},
    "질문심화": {"questions": [_q("login", "Round 2 | Targeting: auth | Why now: gap | Ambiguity: 35%\nWhich login?", ["가", "나"])]},
    "질문둘": {"questions": [_q("first", "첫째 질문입니다", ["가", "나"]), _q("second", "둘째 질문입니다", ["다", "라", "마"], multi=True)]},
}

USAGE = {"prompt_tokens": 100, "completion_tokens": 20, "total_tokens": 120}


async def send(w, parts, delay=0.0):
    w.write(b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ntransfer-encoding: chunked\r\n\r\n")
    for p in parts + ["data: [DONE]\n\n"]:
        b = p.encode()
        w.write(b"%x\r\n" % len(b) + b + b"\r\n")
        await w.drain()
        if delay:
            await asyncio.sleep(delay)
    w.write(b"0\r\n\r\n")
    await w.drain()


async def handle(r, w):
    try:
        while True:
            head = await r.readuntil(b"\r\n\r\n")
            lines = head.decode().split("\r\n")
            hdr = {l.split(":", 1)[0].lower(): l.split(":", 1)[1].strip() for l in lines[1:] if ":" in l}
            body = await r.readexactly(int(hdr.get("content-length", "0")))
            if not body:
                w.write(b"HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\n\r\n")
                await w.drain()
                continue
            req = json.loads(body)
            if os.environ.get("TUI_MOCK_DUMP"):
                # 요청 본문 전체를 남긴다(시스템 프롬프트·도구 정의 비교용).
                with open(os.environ["TUI_MOCK_DUMP"], "a") as f:
                    f.write(json.dumps(req, ensure_ascii=False) + "\n")
            global CUR_PROMPT_TOKENS
            CUR_PROMPT_TOKENS = len(body) // 4
            msgs = req.get("messages", [])
            asked = max((i for i, m in enumerate(msgs) if m.get("role") == "user"), default=-1)
            said = text_of(msgs[asked]) if asked >= 0 else ""
            n_tool = sum(1 for m in msgs[asked + 1:] if m.get("role") == "tool")
            tool_names = [(t.get("function") or {}).get("name") for t in req.get("tools") or []]
            if "set_title" in tool_names:
                # 세션 제목 자동 생성 요청: 강제된 `set_title` 호출로 답한다.
                if LOG:
                    system = " ".join(text_of(m) for m in msgs if m.get("role") in ("system", "developer"))
                    with open(LOG, "a") as f:
                        f.write(json.dumps({"kind": "title", "model": req.get("model"), "system": system, "user": said, "tools": tool_names, "tool_choice": req.get("tool_choice"), "max_tokens": req.get("max_completion_tokens", req.get("max_tokens")), "stream": req.get("stream"), "roles": [m.get("role") for m in msgs]}, ensure_ascii=False) + "\n")
                args = json.dumps({"title": "Mock Session Title"})
                parts = [chunk({"role": "assistant", "content": None, "tool_calls": [{"index": 0, "id": "call_t", "type": "function", "function": {"name": "set_title", "arguments": ""}}]}), chunk({"tool_calls": [{"index": 0, "function": {"arguments": args}}]}), chunk({}, "tool_calls", USAGE)]
                await send(w, parts)
                continue
            if LOG:
                with open(LOG, "a") as f:
                    f.write(json.dumps({"tool_results": [text_of(m) for m in msgs[asked + 1:] if m.get("role") == "tool"], "said": said[-120:], "said_head": said[:3000], "n_tool": n_tool, "roles": [m.get("role") for m in msgs], "model": req.get("model"), "effort": req.get("reasoning_effort"), "tools": tool_names, "tool_choice": req.get("tool_choice"), "service_tier": req.get("service_tier"), "auth": hdr.get("authorization"), "system": [text_of(m)[:80] for m in msgs if m.get("role") in ("system", "developer")]}, ensure_ascii=False) + "\n")
            if "오류내기" in said:
                w.write(b"HTTP/1.1 400 Bad Request\r\ncontent-type: application/json\r\ncontent-length: 41\r\n\r\n" + b'{"error":{"message":"mock rejected it"}}   '[:41])
                await w.drain()
                continue
            head_part = [chunk({"role": "assistant", "content": ""})]
            ask_kind = next((k for k in ASKS if k in said), None)
            if ask_kind and n_tool < 2:
                # `ask`는 숨은(discoverable) 도구라 먼저 `search_tool_bm25`로 켠 뒤 부른다.
                name, args = ("search_tool_bm25", {"query": "ask clarifying question"}) if n_tool == 0 else ("ask", ASKS[ask_kind])
                parts = [chunk({"role": "assistant", "content": None, "tool_calls": [{"index": 0, "id": f"call_{n_tool}", "type": "function", "function": {"name": name, "arguments": ""}}]})]
                parts += [chunk({"tool_calls": [{"index": 0, "function": {"arguments": json.dumps(args, ensure_ascii=False)}}]}), chunk({}, "tool_calls", USAGE)]
                await send(w, parts)
            elif ask_kind:
                got = [text_of(m) for m in msgs[asked + 1:] if m.get("role") == "tool"][-1]
                await send(w, head_part + [chunk({"content": "ASKRESULT<<" + got + ">>"}), chunk({}, "stop", USAGE)])
            elif "여럿읽기:" in said and n_tool == 0:
                # 한 메시지에서 read 도구를 경로마다 나란히 부른다(read 묶음 렌더 시험용).
                paths = said.split("여럿읽기:", 1)[1].strip().splitlines()[0].split()
                parts = [chunk({"role": "assistant", "content": None, "tool_calls": [{"index": i, "id": f"call_r{i}", "type": "function", "function": {"name": "read", "arguments": json.dumps({"path": p}, ensure_ascii=False)}} for i, p in enumerate(paths)]}), chunk({}, "tool_calls", USAGE)]
                await send(w, parts)
            elif "여럿읽기:" in said:
                await send(w, head_part + [chunk({"content": "읽기를 마쳤습니다."}), chunk({}, "stop", USAGE)])
            elif "도구:" in said and n_tool == 0:
                cmd = said.split("도구:", 1)[1].strip().splitlines()[0]
                args = json.dumps({"command": cmd, "timeout": 30}, ensure_ascii=False)
                parts = [chunk({"role": "assistant", "content": None, "tool_calls": [{"index": 0, "id": "call_1", "type": "function", "function": {"name": "bash", "arguments": ""}}]})]
                parts += [chunk({"tool_calls": [{"index": 0, "function": {"arguments": args}}]}), chunk({}, "tool_calls", USAGE)]
                await send(w, parts)
            elif "피티와이:" in said and n_tool == 0:
                # bash 도구를 `pty: true`로 부른다(로컬 PTY 오버레이 대조용).
                cmd = said.split("피티와이:", 1)[1].strip().splitlines()[0]
                args = json.dumps({"command": cmd, "pty": True, "timeout": 30}, ensure_ascii=False)
                parts = [chunk({"role": "assistant", "content": None, "tool_calls": [{"index": 0, "id": "call_1", "type": "function", "function": {"name": "bash", "arguments": ""}}]})]
                parts += [chunk({"tool_calls": [{"index": 0, "function": {"arguments": args}}]}), chunk({}, "tool_calls", USAGE)]
                await send(w, parts)
            elif "피티와이:" in said:
                await send(w, head_part + [chunk({"content": "PTY 도구 실행을 마쳤습니다."}), chunk({}, "stop", USAGE)])
            elif "도구:" in said:
                await send(w, head_part + [chunk({"content": "도구 실행을 마쳤습니다."}), chunk({}, "stop", USAGE)])
            elif "감시:" in said and n_tool < 2:
                # 감시 대조용: search_tool_bm25로 monitor를 켠 뒤 monitor 도구를 부른다.
                if n_tool == 0:
                    name, args = ("search_tool_bm25", {"query": "monitor"})
                else:
                    cmd = said.split("감시:", 1)[1].strip().splitlines()[0]
                    name, args = ("monitor", {"command": cmd, "kind": "other", "description": "시험 감시"})
                parts = [chunk({"role": "assistant", "content": None, "tool_calls": [{"index": 0, "id": f"call_{n_tool}", "type": "function", "function": {"name": name, "arguments": ""}}]})]
                parts += [chunk({"tool_calls": [{"index": 0, "function": {"arguments": json.dumps(args, ensure_ascii=False)}}]}), chunk({}, "tool_calls", USAGE)]
                await send(w, parts)
            elif "감시:" in said:
                await send(w, head_part + [chunk({"content": "감시를 걸었습니다."}), chunk({}, "stop", USAGE)])
            elif "크론:" in said and n_tool < 2:
                # 예약 대조용: search_tool_bm25로 cron을 켠 뒤 cron op=create를 부른다(식과 프롬프트는 |로 가른다).
                if n_tool == 0:
                    name, args = ("search_tool_bm25", {"query": "cron"})
                else:
                    spec = said.split("크론:", 1)[1].strip()
                    expr, _, prompt = spec.partition("|")
                    name, args = ("cron", {"op": "create", "cron_expression": expr.strip(), "prompt": prompt.strip() or "시험 프롬프트"})
                parts = [chunk({"role": "assistant", "content": None, "tool_calls": [{"index": 0, "id": f"call_{n_tool}", "type": "function", "function": {"name": name, "arguments": ""}}]})]
                parts += [chunk({"tool_calls": [{"index": 0, "function": {"arguments": json.dumps(args, ensure_ascii=False)}}]}), chunk({}, "tool_calls", USAGE)]
                await send(w, parts)
            elif "크론:" in said:
                await send(w, head_part + [chunk({"content": "예약을 걸었습니다."}), chunk({}, "stop", USAGE)])
            elif "천천히" in said:
                # 첫 조각을 늦게 보낸다: 화면이 실행 시작 이벤트(사용자·custom 메시지)를 먼저 그리도록(빠른 응답은 원본에서 순서가 갈린다).
                await asyncio.sleep(0.8)
                await send(w, head_part + [chunk({"content": f"천천히{i} "}) for i in range(3)] + [chunk({}, "stop", USAGE)], 0.2)
            elif "느린" in said:
                await send(w, head_part + [chunk({"content": f"조각{i} "}) for i in range(40)] + [chunk({}, "stop", USAGE)], 0.4)
            elif "긴글" in said:
                n = int(said.split("긴글", 1)[1].split()[0] or 100)
                # '긴글 N 천천' → 줄 사이 0.1초(스트리밍 도중 화면 대조용).
                gap = 0.1 if "천천" in said.split("긴글", 1)[1] else 0.002
                await send(w, head_part + [chunk({"content": f"{i}번째 줄: 긴 스트리밍 답변의 한 줄입니다.\n\n"}) for i in range(n)] + [chunk({}, "stop", USAGE)], gap)
            elif "긴코드" in said:
                n = int(said.split("긴코드", 1)[1].split()[0] or 100)
                body = ["```rust\n"] + [f"let v{i} = {i} * 2; // 줄{i}\n" for i in range(n)] + ["```\n"]
                await send(w, head_part + [chunk({"content": b}) for b in body] + [chunk({}, "stop", USAGE)], 0.002)
            elif "접힌표" in said:
                long1 = "첫 칸이 화면 폭보다 길어서 여러 줄로 접히는 표 칸의 글이며 복사하면 원래 한 줄로 다시 이어져야 한다 " * 2
                long2 = "둘째 칸도 길게 써서 두 칸이 함께 접히는 경우를 본다 접힌 자리의 공백은 원문 그대로 남는다"
                body = "| 이름 | 설명 | 비고 |\n| --- | --- | --- |\n| 가 | " + long1.strip() + " | " + long2 + " |\n| 나 | 짧음 | 끝 |\n"
                await send(w, head_part + [chunk({"content": body}), chunk({}, "stop", USAGE)])
            elif "탭코드" in said:
                body = "앞 문단.\n\n```go\nfunc f() {\n\tif x {\n\t\treturn 1\n\t}\n}\n```\n\n- 목록 항목\n\n  ```sh\n  echo\t하나\n  echo  둘\n  ```\n\n뒤 문단."
                await send(w, head_part + [chunk({"content": body}), chunk({}, "stop", USAGE)])
            elif "긴표" in said:
                n = int(said.split("긴표", 1)[1].split()[0] or 100)
                body = ["| 이름 | 값 | 설명 |\n", "| --- | --- | --- |\n"] + [f"| 행{i} | {i} | 표의 {i}번 행입니다 |\n" for i in range(n)]
                await send(w, head_part + [chunk({"content": b}) for b in body] + [chunk({}, "stop", USAGE)], 0.002)
            elif "생각" in said:
                await send(w, head_part + [chunk({"reasoning_content": "먼저 문제를 살펴본다.\n그다음 답을 정리한다."}), chunk({"content": "생각을 마치고 답합니다."}), chunk({}, "stop", USAGE)])
            else:
                await send(w, head_part + [chunk({"content": "안녕하세요. **모의 모델**의 답입니다.\n\n- 첫째\n- 둘째\n\n`코드` 한 줄."}), chunk({}, "stop", USAGE)])
    except (asyncio.IncompleteReadError, ConnectionError):
        pass
    finally:
        w.close()


async def main():
    s = await asyncio.start_server(handle, "127.0.0.1", PORT)
    async with s:
        await s.serve_forever()


asyncio.run(main())
