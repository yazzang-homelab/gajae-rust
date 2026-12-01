#!/usr/bin/env python3
"""ask 실측용 모의 서버. 마지막 user 메시지에 이미지가 있으면 답 끝에 '[이미지 N장: 형식 크기]'를 붙이고 기록(images)에 형식·크기·해시를 남긴다. 마지막 user 글에 '질문'이 있으면 ask 도구를 부르고, 도구 결과가 오면 그 내용을 글로 돌려준다. '긴글'이면 5000자 답, '아주긴글'이면 약 48 KB 답. '실행: <명령>'이면 bash 도구로 그 명령을 돌린다. '오류내기'면 HTTP 400으로 거절한다. '한번실패'면 처음 한 번만 거절한다. '그림읽기: <경로>'면 read 도구로 그 파일을 읽는다. '답글: <글>'이면 그 글을 그대로 답한다. 목표 이어가기 프롬프트에 '바로끝'이 있으면 goal 도구로 목표를 끝내고, '느린이어가기'가 있으면 bash로 sleep 20을 돌린다."""
import asyncio, base64, hashlib, json, os, sys
PORT = int(sys.argv[1]); LOG = sys.argv[2]
# '한번실패'가 든 글은 처음 한 번만 거절한다(/retry 실측용).
FAILED_ONCE = set()
def chunk(delta, finish=None):
    return "data: " + json.dumps({"id": "c1", "object": "chat.completion.chunk", "model": "m", "choices": [{"index": 0, "delta": delta, "finish_reason": finish}]}, ensure_ascii=False) + "\n\n"
def images_of(m):
    """메시지에 든 이미지(data URL)마다 형식·크기·해시."""
    c = m.get("content"); out = []
    for p in (c if isinstance(c, list) else []):
        url = (p.get("image_url") or {}).get("url", "") if isinstance(p, dict) and p.get("type") == "image_url" else ""
        if url.startswith("data:") and ";base64," in url:
            raw = base64.b64decode(url.split(";base64,", 1)[1])
            try:
                # 가로·세로는 PIL이 있을 때만 남긴다(없으면 None).
                from PIL import Image
                import io
                size = list(Image.open(io.BytesIO(raw)).size)
            except Exception:
                size = None
            out.append({"mime": url[5:].split(";", 1)[0], "bytes": len(raw), "sha256": hashlib.sha256(raw).hexdigest(), "size": size})
    return out
def text_of(m):
    c = m.get("content")
    return c if isinstance(c, str) else " ".join(p["text"] for p in (c or []) if isinstance(p, dict) and p.get("text"))
def ask_args(kind):
    """'묻기: <종류>'가 부르는 ask 도구의 인자."""
    if kind.startswith("둘"):
        return {"questions": [{"id": "q1", "question": "먼저 고를 것은?", "options": [{"label": "가"}, {"label": "나"}]}, {"id": "q2", "question": "함께 쓸 것은?", "options": [{"label": "X"}, {"label": "Y"}, {"label": "Z"}], "multi": True, "recommended": 0}]}
    if kind.startswith("복수"):
        return {"questions": [{"id": "m1", "question": "여럿 고르세요", "options": [{"label": "X"}, {"label": "Y"}, {"label": "Z"}], "multi": True}]}
    if kind.startswith("잘못"):
        return {"questions": []}
    return {"questions": [{"id": "q1", "question": "어느 쪽으로 진행할까요?", "options": [{"label": "빠르게"}, {"label": "안전하게"}], "recommended": 1}]}
async def handle(r, w):
    try:
        while True:
            head = await r.readuntil(b"\r\n\r\n")
            lines = head.decode().split("\r\n")
            hdr = {l.split(":", 1)[0].lower(): l.split(":", 1)[1].strip() for l in lines[1:] if ":" in l}
            body = await r.readexactly(int(hdr.get("content-length", "0")))
            if not body:
                # 본문 없는 요청(모델 목록 조회 등)에는 없다고 답한다.
                w.write(b"HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\n\r\n"); await w.drain()
                continue
            req = json.loads(body)
            msgs = req.get("messages", []); last = msgs[-1] if msgs else {}
            users = [m for m in msgs if m.get("role") == "user"]
            # 도구가 돌려준 이미지는 gjc가 user 메시지("Attached image(s) from tool result:")로 덧붙인다. 사람이 한 말은 그 앞의 것이다.
            # 스킬 도구가 끼워 넣는 skill-prompt(`<untrusted-content>`로 감싼 사용자 메시지)도 사람이 한 말이 아니다.
            asked = max((i for i, m in enumerate(msgs) if m.get("role") == "user" and not text_of(m).startswith(("Attached image(s)", "<untrusted-content>", "<system-reminder>\nThis is a preview."))), default=-1)
            said = text_of(msgs[asked]) if asked >= 0 else ""
            names = [t.get("function", {}).get("name") for t in req.get("tools", [])]
            if os.environ.get("MOCK_REQUEST_DUMP"):
                # 대조용: 받은 요청 본문 전체를 한 줄씩 남긴다(도구 설명·스키마·시스템 프롬프트 견주기).
                with open(os.environ["MOCK_REQUEST_DUMP"], "a") as f: f.write(json.dumps(req, ensure_ascii=False) + "\n")
            if os.environ.get("MOCK_AUTH_DUMP"):
                # 대조용: 요청이 실은 Authorization 머리를 한 줄씩 남긴다(저장 자격 고정·선호 시험, parity/flags_probe.py).
                with open(os.environ["MOCK_AUTH_DUMP"], "a") as f: f.write(hdr.get("authorization", "") + "\n")
            images = images_of(users[-1]) if users else []
            with open(LOG, "a") as f: f.write(json.dumps({"last_role": last.get("role"), "said": said[-80:], "tools": names, "tool_result": text_of(last)[:600] if last.get("role") == "tool" else None, "images": images, "text": said[-4000:], "tail": [[m.get("role"), text_of(m)[-80:]] for m in msgs[-3:]], "roles": [m.get("role") for m in msgs], "hint": any("Markdown image reference" in text_of(m) for m in msgs if m.get("role") in ("system", "developer"))}, ensure_ascii=False) + "\n")
            out = []
            if "Continue work on the active goal." in said:
                # 실제 모델은 답하는 데 시간이 걸린다. 바로 답하면 호스트가 내는 이벤트의 순서가 달라진다
                # (앞 턴의 agent_end보다 이어 붙은 턴의 turn_end가 먼저 나온다. 실측 appclone/bench/host-goal-ring-original.txt).
                await asyncio.sleep(0.3)
            if said.rstrip().endswith("</system-notice>") and os.environ.get("MOCK_NOTICE_DELAY"):
                # 알림 글로 이어 붙은 턴의 모델 호출을 늦춘다(끝 이벤트가 그 호출보다 먼저 오는지 보는 탐침용, parity/notice_ring_probe.py).
                await asyncio.sleep(float(os.environ["MOCK_NOTICE_DELAY"]))
            n_tool = sum(1 for m in msgs[asked + 1:] if m.get("role") == "tool")
            if "Continue work on the active goal." in said and "바로끝" in said and n_tool == 0:
                # 목표에 '바로끝'이 있으면 이어가기 턴에서 goal 도구로 목표를 끝낸다(목표 이어가기 시험용).
                out = [chunk({"role": "assistant", "tool_calls": [{"index": 0, "id": "call_g1", "type": "function", "function": {"name": "goal", "arguments": json.dumps({"op": "complete"})}}]}), chunk({}, "tool_calls")]
            elif "Continue work on the active goal." in said and "느린이어가기" in said and n_tool == 0:
                # 목표에 '느린이어가기'가 있으면 이어가기 턴에서 오래 걸리는 명령을 돌린다(이어 붙은 턴이 도는 동안의 시험용).
                out = [chunk({"role": "assistant", "tool_calls": [{"index": 0, "id": "call_g2", "type": "function", "function": {"name": "bash", "arguments": json.dumps({"command": "sleep 20", "timeout": 300})}}]}), chunk({}, "tool_calls")]
            elif "yield" in names and n_tool == 0 and "자식끝내기" in said:
                if "느린자식" in said:
                    await asyncio.sleep(2.5)
                # 하위 에이전트(도구 목록에 yield가 있다): 과업글에 '자식끝내기'가 있으면 yield 도구로 결과를 내고 끝난다(task·subagent 실측용).
                out = [chunk({"role": "assistant", "tool_calls": [{"index": 0, "id": "call_y1", "type": "function", "function": {"name": "yield", "arguments": json.dumps({"result": {"data": {"echo": said[-60:]}}}, ensure_ascii=False)}}]}), chunk({}, "tool_calls")]
            elif "하위작업:" in said and "yield" not in names and n_tool <= 2:
                # '하위작업: <agent>|<id>|<과업글>[|<대기 방식>]' → task 도구로 자식을 띄우고(숨어 있으면 도구 찾기로 먼저 켠다) subagent로 기다린다.
                # 대기 방식: await(기본)=결과 대기, list/inspect=조회만, cancel=취소.
                spec = said.split("하위작업:", 1)[1].strip().splitlines()[0].split("|")
                agent, tid, work = spec[0].strip(), spec[1].strip(), spec[2].strip()
                mode = spec[3].strip() if len(spec) > 3 else "await"
                # 다섯째 칸은 과업의 `tier`(fast|balanced|strong, 자동 라우팅 시험용).
                tier = spec[4].strip() if len(spec) > 4 and spec[4].strip() else None
                if "task" not in names:
                    call = {"name": "search_tool_bm25", "arguments": json.dumps({"query": "task subagent spawn parallel", "limit": 3})}
                elif n_tool == 0 or not any((c.get("function") or {}).get("name") == "task" for m in msgs[asked + 1:] for c in (m.get("tool_calls") or [])):
                    call = {"name": "task", "arguments": json.dumps({"agent": agent, "context": "공통 배경", "tasks": [{"id": tid, "description": "자식 시험", "assignment": work, **({"tier": tier} if tier else {})}]}, ensure_ascii=False)}
                elif mode == "none":
                    call = None
                else:
                    args = {"action": mode, "ids": ["0-" + tid]} if mode != "list" else {"action": "list"}
                    if mode == "await":
                        args["timeout_ms"] = 20000
                    call = {"name": "subagent", "arguments": json.dumps(args)}
                out = ([chunk({"role": "assistant", "content": "자식을 띄웠습니다"}), chunk({}, "stop")] if call is None else
                       [chunk({"role": "assistant", "tool_calls": [{"index": 0, "id": f"call_t{n_tool}", "type": "function", "function": call}]}), chunk({}, "tool_calls")])
            elif "연쇄:" in said or "연쇄64:" in said:
                # '연쇄: <JSON [[도구, 인자], …]>' → 도구 결과가 하나 올 때마다 다음 도구를 부르고, 다 부르면 '연쇄 끝'으로 답한다(parity/di_record_probe.py).
                # '연쇄64: <base64 JSON>'은 같은 뜻이고, 문장 부호 없이 실어 결정화의 요구 절 나누기에 걸리지 않는다.
                chain = json.loads(base64.b64decode(said.split("연쇄64:", 1)[1].strip()).decode()) if "연쇄64:" in said else json.loads(said.split("연쇄:", 1)[1].strip())
                if n_tool < len(chain):
                    name, args = chain[n_tool]
                    out = [chunk({"role": "assistant", "tool_calls": [{"index": 0, "id": f"call_c{n_tool}", "type": "function", "function": {"name": name, "arguments": json.dumps(args, ensure_ascii=False)}}]}), chunk({}, "tool_calls")]
                else:
                    out = [chunk({"role": "assistant", "content": "연쇄 끝"}), chunk({}, "stop")]
            elif "스킬찾기:" in said and n_tool == 0:
                # '스킬찾기: <질의>' → skill_discovery 도구를 부른다(질의가 비면 인자 없이).
                query = said.split("스킬찾기:", 1)[1].strip().splitlines()[0].strip() if said.split("스킬찾기:", 1)[1].strip() else ""
                args = {"query": query} if query else {}
                out = [chunk({"role": "assistant", "tool_calls": [{"index": 0, "id": "call_sd1", "type": "function", "function": {"name": "skill_discovery", "arguments": json.dumps(args, ensure_ascii=False)}}]}), chunk({}, "tool_calls")]
            elif "작업도구:" in said and (steps := [x.strip() for x in said.split("작업도구:", 1)[1].strip().splitlines()[0].split(";;")]) and sum(1 for m in msgs[asked + 1:] for c in (m.get("tool_calls") or []) if (c.get("function") or {}).get("name") != "search_tool_bm25") < len(steps):
                # '작업도구: <도구>|<JSON 인자> ;; <도구>|<JSON 인자>' → 그 도구를 차례로 부른다(job·monitor·cron 실측용). 숨어 있으면 도구 찾기로 먼저 켠다.
                done_calls = sum(1 for m in msgs[asked + 1:] for c in (m.get("tool_calls") or []) if (c.get("function") or {}).get("name") != "search_tool_bm25")
                tool, _, raw_args = steps[done_calls].partition("|")
                tool = tool.strip()
                if tool not in names:
                    query = {"job": "job poll cancel list tail background jobs", "monitor": "monitor stream stdout lines background", "cron": "cron schedule prompt recurring"}.get(tool, tool)
                    call = {"name": "search_tool_bm25", "arguments": json.dumps({"query": query})}
                else:
                    call = {"name": tool, "arguments": raw_args.strip() or "{}"}
                out = [chunk({"role": "assistant", "tool_calls": [{"index": 0, "id": f"call_wt{len(msgs)}", "type": "function", "function": call}]}), chunk({}, "tool_calls")]
            elif "스킬부르기:" in said and n_tool < len(said.split("스킬부르기:", 1)[1].strip().splitlines()[0].split(";;")):
                # '스킬부르기: <이름> [인자]' → skill 도구를 부른다. ' ;; '로 여럿을 이으면 도구 결과를 받을 때마다 다음 것을 부른다.
                # 모든 호출이 끝나면 아래 규칙대로 글로 답한다(받은 도구 결과와 끼워 넣은 skill-prompt의 모양을 싣는다).
                part = said.split("스킬부르기:", 1)[1].strip().splitlines()[0].split(";;")[n_tool].strip()
                name, _, rest = part.partition(" ")
                args = {"name": name}
                if rest.strip():
                    args["args"] = rest.strip()
                out = [chunk({"role": "assistant", "tool_calls": [{"index": 0, "id": f"call_sk{n_tool}", "type": "function", "function": {"name": "skill", "arguments": json.dumps(args, ensure_ascii=False)}}]}), chunk({}, "tool_calls")]
            elif "스킬부르기:" in said:
                results = [text_of(m)[:300] for m in msgs[asked + 1:] if m.get("role") == "tool"]
                prompts = [text_of(m) for m in msgs[asked + 1:] if m.get("role") == "user" and text_of(m).startswith("<untrusted-content>")]
                shape = [f"{len(t)}자 끝={t[-60:]!r}" for t in prompts]
                out = [chunk({"role": "assistant", "content": f"스킬 호출 끝: 결과={results} skill-prompt={shape} 역할={[m.get('role') for m in msgs[asked:]]}"}), chunk({}, "stop")]
            elif "계획쓰기:" in said and n_tool < 2:
                # '계획쓰기: <제목>' → 계획 파일을 쓰고 resolve로 승인을 구한다(계획 모드의 승인 단계 실측·시험용).
                # 계획 파일의 주소는 계획 모드의 안내가 모델에 일러 주는 그 주소다. 이 파일을 고치는 도구가 주소를 실제 경로로 바꿔 쓰지 않게 둘로 나눠 적는다.
                plan_file = "local" "://PLAN.md"
                heading = said.split("계획쓰기:", 1)[1].strip().splitlines()[0]
                call = ({"name": "write", "arguments": json.dumps({"path": plan_file, "content": f"# {heading}\n\n1. 첫 단계\n2. 둘째 단계\n"}, ensure_ascii=False)} if n_tool == 0
                        else {"name": "resolve", "arguments": json.dumps({"action": "apply", "reason": "The plan is ready for approval.", "extra": {"title": "probe-plan"}})})
                out = [chunk({"role": "assistant", "tool_calls": [{"index": 0, "id": f"call_p{n_tool}", "type": "function", "function": call}]}), chunk({}, "tool_calls")]
            elif "파일쓰기:" in said and n_tool == 0:
                # '파일쓰기: <경로>' → write 도구로 그 파일을 쓴다(명령이 아닌 도구의 권한 요청 실측·시험용).
                args = {"path": said.split("파일쓰기:", 1)[1].strip().split()[0], "content": "채팅에서 쓴 글\n"}
                out = [chunk({"role": "assistant", "tool_calls": [{"index": 0, "id": "call_w1", "type": "function", "function": {"name": "write", "arguments": json.dumps(args, ensure_ascii=False)}}]}), chunk({}, "tool_calls")]
            elif "말하고실행:" in said and n_tool == 0:
                # '말하고실행: <명령>' → 글을 먼저 쓰고 같은 메시지에서 bash 도구를 부른다(턴 도중의 조회 실측·진행 카드 시험용).
                args = {"command": said.split("말하고실행:", 1)[1].strip(), "timeout": 300}
                out = [chunk({"role": "assistant", "content": "먼저 명령을 돌려 보겠습니다."}),
                       chunk({"tool_calls": [{"index": 0, "id": "call_b2", "type": "function", "function": {"name": "bash", "arguments": json.dumps(args, ensure_ascii=False)}}]}), chunk({}, "tool_calls")]
            elif "실행:" in said and n_tool == 0:
                # '실행: <명령>' → bash 도구로 그 명령을 돌린다(도구가 도는 동안의 호스트 응답성 실측용).
                args = {"command": said.split("실행:", 1)[1].strip(), "timeout": 300}
                out = [chunk({"role": "assistant", "tool_calls": [{"index": 0, "id": "call_b1", "type": "function", "function": {"name": "bash", "arguments": json.dumps(args, ensure_ascii=False)}}]}), chunk({}, "tool_calls")]
            elif "그림읽기:" in said and n_tool == 0:
                # '그림읽기: <경로>' → read 도구로 그 파일을 읽는다(도구 결과에 이미지가 들어가는 경우의 실측용).
                args = {"path": said.split("그림읽기:", 1)[1].split("답글:", 1)[0].strip()}
                out = [chunk({"role": "assistant", "tool_calls": [{"index": 0, "id": "call_r1", "type": "function", "function": {"name": "read", "arguments": json.dumps(args, ensure_ascii=False)}}]}), chunk({}, "tool_calls")]
            elif "묻기:" in said and n_tool == 0 and "ask" not in names:
                # '묻기: <종류>' → ask 도구를 부른다(질문 흐름 실측용). ask가 아직 숨어 있으면 도구 찾기로 먼저 켠다.
                out = [chunk({"role": "assistant", "tool_calls": [{"index": 0, "id": "call_s1", "type": "function", "function": {"name": "search_tool_bm25", "arguments": json.dumps({"query": "ask user a question"})}}]}), chunk({}, "tool_calls")]
            elif "묻기:" in said and "ask" in names and not any((c.get("function") or {}).get("name") == "ask" for m in msgs[asked + 1:] for c in (m.get("tool_calls") or [])):
                out = [chunk({"role": "assistant", "tool_calls": [{"index": 0, "id": "call_ask2", "type": "function", "function": {"name": "ask", "arguments": json.dumps(ask_args(said.split("묻기:", 1)[1].strip()), ensure_ascii=False)}}]}), chunk({}, "tool_calls")]
            elif "질문" in said and n_tool == 0:
                out = [chunk({"role": "assistant", "tool_calls": [{"index": 0, "id": "call_s1", "type": "function", "function": {"name": "search_tool_bm25", "arguments": json.dumps({"query": "ask user a question"})}}]}), chunk({}, "tool_calls")]
            elif "질문" in said and n_tool == 1:
                args = {"questions": [{"id": "q1", "question": "어느 쪽으로 진행할까요?", "options": [{"label": "빠르게"}, {"label": "안전하게"}], "recommended": 1}]}
                out = [chunk({"role": "assistant", "tool_calls": [{"index": 0, "id": "call_ask1", "type": "function", "function": {"name": "ask", "arguments": json.dumps(args, ensure_ascii=False)}}]}), chunk({}, "tool_calls")]
            elif "답글:" in said:
                # '답글: <글>' → 그 글을 그대로 답한다(답에 적힌 파일을 채팅 창으로 보내는 시험용). 도구를 부른 뒤에도 이 글로 답한다.
                out = [chunk({"role": "assistant", "content": said.split("답글:", 1)[1].strip()}), chunk({}, "stop")]
            elif last.get("role") == "tool":
                out = [chunk({"role": "assistant", "content": "도구 결과를 받았습니다: " + text_of(last)[:300]}), chunk({}, "stop")]
            elif "아주긴글" in said:
                # 턴 결과 조회의 16 KiB 한도를 넘는 답(약 48 KB).
                body = "\n".join(f"{i}번째 줄입니다. 가나다라마바사아자차카타파하 abcdefghij" for i in range(600))
                out = [chunk({"role": "assistant", "content": body}), chunk({}, "stop")]
            elif "긴글" in said:
                body = "\n".join(f"{i}번째 줄입니다. 가나다라마바사아자차카타파하 abcdefghij" for i in range(130))
                out = [chunk({"role": "assistant", "content": body}), chunk({}, "stop")]
            else:
                seen = f" [이미지 {len(images)}장: {', '.join(i['mime'] + ' ' + str(i['bytes']) + '바이트' for i in images)}]" if images else ""
                out = [chunk({"role": "assistant", "content": "받은 글: " + said[-200:] + seen}), chunk({}, "stop")]
            if "한번실패" in said and said not in FAILED_ONCE:
                FAILED_ONCE.add(said)
                said = "오류내기"
            if "오류내기" in said:
                # 프로바이더가 요청을 거절한다(실패한 턴이 어떻게 보이는지 실측용).
                body = json.dumps({"error": {"message": "모의 프로바이더가 거절했습니다", "type": "invalid_request_error"}}, ensure_ascii=False).encode()
                w.write(b"HTTP/1.1 400 Bad Request\r\ncontent-type: application/json\r\ncontent-length: " + str(len(body)).encode() + b"\r\n\r\n" + body)
                await w.drain()
                continue
            w.write(b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ntransfer-encoding: chunked\r\n\r\n")
            for o in out + ["data: [DONE]\n\n"]:
                b = o.encode(); w.write(f"{len(b):x}\r\n".encode() + b + b"\r\n")
            w.write(b"0\r\n\r\n"); await w.drain()
    except (asyncio.IncompleteReadError, ConnectionError):
        pass
    finally:
        w.close()
async def main():
    s = await asyncio.start_server(handle, "127.0.0.1", PORT)
    async with s: await s.serve_forever()
asyncio.run(main())
