#!/usr/bin/env python3
"""OpenAI Chat Completions 모의 서버. 요청의 tool 결과 수가 TURNS 미만이면 read 도구 호출을, 아니면 텍스트를 스트리밍한다.
요청 도착·응답 종료 시각(time.time())을 LOG(jsonl)에 남긴다."""
import asyncio, json, os, sys, time
PORT = int(sys.argv[1]); TURNS = int(sys.argv[2]); LOG = sys.argv[3]; TARGET = sys.argv[4]
def log(**k):
    with open(LOG, "a") as f: f.write(json.dumps(k) + "\n")
def chunk(delta, finish=None, usage=None):
    d = {"id": "c1", "object": "chat.completion.chunk", "model": "m", "choices": [{"index": 0, "delta": delta, "finish_reason": finish}]}
    if usage: d["usage"] = usage
    return "data: " + json.dumps(d) + "\n\n"
async def handle(r, w):
    try:
        while True:
            head = await r.readuntil(b"\r\n\r\n")
            t_in = time.time()
            lines = head.decode().split("\r\n"); method, path = lines[0].split()[:2]
            hdr = {l.split(":", 1)[0].lower(): l.split(":", 1)[1].strip() for l in lines[1:] if ":" in l}
            body = await r.readexactly(int(hdr.get("content-length", "0")))
            if method != "POST" or "chat/completions" not in path:
                w.write(b"HTTP/1.1 404 Not Found\r\ncontent-length: 2\r\n\r\n{}"); await w.drain(); continue
            req = json.loads(body)
            n_tool = sum(1 for m in req.get("messages", []) if m.get("role") == "tool")
            log(ev="request", t=t_in, bytes=len(body), n_messages=len(req.get("messages", [])), n_tool=n_tool, tools=len(req.get("tools", [])))
            usage = {"prompt_tokens": 100, "completion_tokens": 20, "total_tokens": 120}
            if n_tool < TURNS:
                args = json.dumps({"path": TARGET})
                parts = [chunk({"role": "assistant", "content": None, "tool_calls": [{"index": 0, "id": f"call_{n_tool}", "type": "function", "function": {"name": "read", "arguments": ""}}]})]
                parts += [chunk({"tool_calls": [{"index": 0, "function": {"arguments": args[i:i+8]}}]}) for i in range(0, len(args), 8)]
                parts += [chunk({}, "tool_calls", usage)]
            else:
                parts = [chunk({"role": "assistant", "content": ""})] + [chunk({"content": f"word{i} "}) for i in range(200)] + [chunk({}, "stop", usage)]
            parts.append("data: [DONE]\n\n")
            w.write(b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ntransfer-encoding: chunked\r\n\r\n")
            for p in parts:
                b = p.encode(); w.write(b"%x\r\n" % len(b) + b + b"\r\n")
            w.write(b"0\r\n\r\n"); await w.drain()
            log(ev="response_end", t=time.time(), n_tool=n_tool)
    except (asyncio.IncompleteReadError, ConnectionError):
        pass
    finally:
        w.close()
async def main():
    s = await asyncio.start_server(handle, "127.0.0.1", PORT)
    async with s: await s.serve_forever()
asyncio.run(main())
