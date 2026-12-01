#!/usr/bin/env python3
"""시험용 DAP 어댑터(debug 도구 대조용). 이 호스트에 gdb·lldb-dap·dlv·debugpy가 없어 모의 어댑터로 프로토콜 수준을 대조한다.

`lldb-dap`(stdio) 또는 `dlv dap --listen=unix:<경로>`(소켓)라는 이름으로 PATH에 놓고 쓴다(이름은 sys.argv[0] 기준).
동작은 launch 인자 `args`로 고른다: 
  --hang        continue/step이 멈춤 이벤트를 안 보낸다. evaluate "hang"은 응답하지 않는다.
  --exit        continue가 곧바로 exited(3)+terminated를 보낸다.
환경 변수 MOCK_DAP_CAPS=minimal은 supports* 능력을 모두 끄고(configurationDone만 켠다), noconfig는 configurationDone 능력도 끈다.
  --terminal    launch 중 runInTerminal 역요청을 보낸다. --terminal-escape는 cwd "/"로 보낸다.
  --launcherr   launch 요청에 실패 응답을 준다.
  --crash       configurationDone을 받으면 stderr에 글을 쓰고 종료한다.
"""
import base64, json, os, socket, sys, threading, time

caps_full = {
    "supportsConfigurationDoneRequest": True, "supportsFunctionBreakpoints": True, "supportsConditionalBreakpoints": True,
    "supportsDisassembleRequest": True, "supportsReadMemoryRequest": True, "supportsWriteMemoryRequest": True,
    "supportsModulesRequest": True, "supportsLoadedSourcesRequest": True, "supportsInstructionBreakpoints": True,
    "supportsDataBreakpoints": True, "supportsTerminateRequest": True,
}


class Server:
    def __init__(self, rfile, wfile):
        self.r, self.w = rfile, wfile
        self.seq = 0
        self.flags = set()
        self.program = None
        self.cwd = None
        self.bps = {}  # path -> [lines]
        self.fbps = []
        self.line = 1
        self.pending_launch = None
        self.config_done = False
        self.running = True
        self.lock = threading.Lock()
        self.reverse_seq = 0
        self.reverse_replies = {}

    def send(self, msg):
        with self.lock:
            self.seq += 1
            msg["seq"] = self.seq
            body = json.dumps(msg).encode()
            self.w.write(b"Content-Length: %d\r\n\r\n" % len(body) + body)
            self.w.flush()

    def event(self, name, body=None):
        m = {"type": "event", "event": name}
        if body is not None:
            m["body"] = body
        self.send(m)

    def respond(self, req, body=None, ok=True, message=None):
        m = {"type": "response", "request_seq": req["seq"], "success": ok, "command": req["command"]}
        if message:
            m["message"] = message
        if body is not None:
            m["body"] = body
        self.send(m)

    def read(self):
        n = None
        while True:
            line = self.r.readline()
            if not line:
                return None
            line = line.strip()
            if not line:
                break
            if line.lower().startswith(b"content-length:"):
                n = int(line.split(b":")[1])
        return json.loads(self.r.read(n))

    def frame(self, i, line):
        return {"id": 1000 + i, "name": "main" if i == 0 else "caller", "line": line, "column": 1,
                "source": {"name": os.path.basename(self.program or "prog.c"), "path": self.program or "prog.c"},
                "instructionPointerReference": "0x%x" % (0x1000 + line * 4 + i)}

    def stop(self, reason, text=None):
        body = {"reason": reason, "threadId": 1, "allThreadsStopped": True}
        if text:
            body["description"] = text
        self.event("stopped", body)

    def next_bp(self):
        lines = sorted(set(l for ls in self.bps.values() for l in ls) | ({3} if self.fbps else set()))
        after = [l for l in lines if l > self.line]
        return after[0] if after else None

    def run_to(self, reason):
        if "--hang" in self.flags:
            return
        if "--exit" in self.flags:
            self.event("exited", {"exitCode": 3})
            self.event("terminated")
            return
        nb = self.next_bp()
        if nb is None:
            self.event("exited", {"exitCode": 0})
            self.event("terminated")
        else:
            self.line = nb
            self.stop("breakpoint")

    def serve(self):
        while self.running:
            req = self.read()
            if req is None:
                break
            if req.get("type") == "response":
                self.reverse_replies[req["request_seq"]] = req
                continue
            self.dispatch(req)

    def dispatch(self, req):
        c = req["command"]
        a = req.get("arguments") or {}
        if c == "initialize":
            mode = os.environ.get("MOCK_DAP_CAPS", "")
            caps = {"supportsConfigurationDoneRequest": True} if mode == "minimal" else {} if mode == "noconfig" else dict(caps_full)
            self.respond(req, caps)
            self.caps_req = a
        elif c == "launch":
            self.program = a.get("program")
            self.cwd = a.get("cwd")
            self.flags = set(a.get("args") or [])
            self.launch_args = a
            if "--launcherr" in self.flags:
                self.respond(req, ok=False, message="launch failed: mock launch error")
                return
            self.pending_launch = req
            self.event("output", {"category": "console", "output": "mock adapter ready\n"})
            self.event("initialized")
            if os.environ.get("MOCK_DAP_CAPS") == "noconfig":
                self.finish_launch()
        elif c == "attach":
            self.program = a.get("program")
            self.pending_launch = req
            self.event("initialized")
        elif c == "configurationDone":
            self.respond(req, {})
            self.config_done = True
            if "--crash" in self.flags:
                sys.stderr.write("mock adapter crashed on purpose\n")
                sys.stderr.flush()
                os._exit(7)
            if self.pending_launch is not None:
                self.finish_launch()
        elif c == "setBreakpoints":
            src = (a.get("source") or {}).get("path")
            lines = [b["line"] for b in a.get("breakpoints", [])]
            self.bps[src] = lines
            self.respond(req, {"breakpoints": [{"id": 10 + i, "verified": l != 13, "line": l, **({} if l != 13 else {"message": "no code at line"})} for i, l in enumerate(lines)]})
        elif c == "setFunctionBreakpoints":
            self.fbps = [b["name"] for b in a.get("breakpoints", [])]
            self.respond(req, {"breakpoints": [{"id": 20 + i, "verified": b != "ghost", **({} if b != "ghost" else {"message": "unknown function"})} for i, b in enumerate(self.fbps)]})
        elif c == "setInstructionBreakpoints":
            self.respond(req, {"breakpoints": [{"id": 30 + i, "verified": True, "instructionReference": b["instructionReference"], "offset": b.get("offset", 0) + 4} for i, b in enumerate(a.get("breakpoints", []))]})
        elif c == "setDataBreakpoints":
            self.respond(req, {"breakpoints": [{"id": 40 + i, "verified": i == 0} for i, _ in enumerate(a.get("breakpoints", []))]})
        elif c == "dataBreakpointInfo":
            if a.get("name") == "none":
                self.respond(req, {"dataId": None, "description": "Not available"})
            else:
                self.respond(req, {"dataId": "var:" + a.get("name", ""), "description": "Value of " + a.get("name", ""), "accessTypes": ["read", "write", "readWrite"], "canPersist": True})
        elif c == "continue":
            self.respond(req, {"allThreadsContinued": True})
            self.run_to("breakpoint")
        elif c in ("next", "stepIn", "stepOut"):
            self.respond(req, {})
            if "--hang" in self.flags:
                return
            self.line += 1 if c != "stepOut" else 2
            self.stop("step")
        elif c == "pause":
            self.respond(req, {})
            self.stop("pause")
        elif c == "threads":
            self.respond(req, {"threads": [{"id": 1, "name": "main"}, {"id": 2, "name": "worker"}]})
        elif c == "stackTrace":
            n = a.get("levels") or 2
            self.respond(req, {"stackFrames": [self.frame(i, self.line + i) for i in range(min(n, 2))], "totalFrames": 2})
        elif c == "scopes":
            self.respond(req, {"scopes": [{"name": "Locals", "variablesReference": 2001, "expensive": False},
                                          {"name": "Registers", "variablesReference": 2002, "expensive": True, "presentationHint": "registers"}]})
        elif c == "variables":
            ref = a.get("variablesReference")
            if ref == 2001:
                self.respond(req, {"variables": [{"name": "x", "value": str(self.line * 10), "type": "int", "variablesReference": 0},
                                                 {"name": "p", "value": "{...}", "type": "struct point", "variablesReference": 2003},
                                                 {"name": "s", "value": "\"hi\"", "variablesReference": 0}]})
            elif ref == 2003:
                self.respond(req, {"variables": [{"name": "px", "value": "1", "type": "int", "variablesReference": 0}, {"name": "py", "value": "2", "type": "int", "variablesReference": 0}]})
            else:
                self.respond(req, {"variables": []})
        elif c == "evaluate":
            e = a.get("expression", "")
            if e == "hang":
                return
            if e == "boom":
                self.respond(req, ok=False, message="evaluation failed: boom")
                return
            body = {"result": "%s=%d" % (e, self.line * 10), "variablesReference": 2003 if e == "p" else 0}
            if e != "bare":
                body["type"] = "int"
            self.respond(req, body)
        elif c == "disassemble":
            n = a.get("instructionCount", 1)
            ins = []
            for i in range(n):
                d = {"address": "0x%x" % (0x1000 + i * 4), "instruction": ["push rbp", "mov rbp, rsp", "sub rsp, 0x10", "call 0x2000"][i % 4]}
                if i % 2 == 0:
                    d["instructionBytes"] = ["55", "48 89 e5", "48 83 ec 10", "e8 00 10 00 00"][i % 4]
                if i == 1:
                    d["symbol"] = "main"
                if i == 2:
                    d["location"] = {"name": "prog.c", "path": "/src/prog.c"}
                    d["line"] = 7
                    d["column"] = 3
                ins.append(d)
            self.respond(req, {"instructions": ins})
        elif c == "readMemory":
            raw = bytes(range(60, 60 + min(a.get("count", 0), 40)))
            self.respond(req, {"address": a.get("memoryReference"), "data": base64.b64encode(raw).decode(), "unreadableBytes": max(0, a.get("count", 0) - 40)})
        elif c == "writeMemory":
            self.respond(req, {"offset": a.get("offset", 0), "bytesWritten": len(base64.b64decode(a.get("data", "")))})
        elif c == "modules":
            self.respond(req, {"modules": [{"id": 1, "name": "prog", "path": "/bin/prog", "symbolStatus": "loaded", "addressRange": "0x1000-0x2000"}, {"id": "m2", "name": "libc.so"}]})
        elif c == "loadedSources":
            self.respond(req, {"sources": [{"path": "/src/prog.c", "sourceReference": 0}, {"name": "gen.c", "sourceReference": 5}, {}]})
        elif c == "terminate":
            self.respond(req, {})
        elif c == "disconnect":
            self.respond(req, {})
            self.running = False
        elif c == "custom":
            self.respond(req, {"echo": a, "nested": [1, {"k": None}]})
        else:
            self.respond(req, ok=False, message="Unsupported command: " + c)

    def finish_launch(self):
        req, self.pending_launch = self.pending_launch, None
        if "--terminal" in self.flags or "--terminal-escape" in self.flags:
            self.reverse_seq += 1
            seq = 9000 + self.reverse_seq
            cwd = "/" if "--terminal-escape" in self.flags else self.launch_args.get("cwd")
            self.send({"type": "request", "command": "runInTerminal", "arguments": {"kind": "integrated", "title": "mock", "cwd": cwd, "args": ["true"], "env": {"A": "1", "B": None}}})
            rep = None
            while rep is None:
                m = self.read()
                if m is None:
                    return
                if m.get("type") == "response":
                    rep = m
                else:
                    self.dispatch(m)
            self.event("output", {"category": "console", "output": "runInTerminal: %s\n" % ("ok pid=%s" % ("N" if rep.get("body", {}).get("processId") else "?") if rep["success"] else "failed " + rep.get("message", ""))})
        self.respond(req, {})
        if req["command"] == "attach":
            self.stop("pause")
            return
        if self.launch_args.get("stopOnEntry"):
            self.line = 1
            self.stop("entry")


def main():
    name = os.path.basename(sys.argv[0])
    listen = next((x.split("unix:", 1)[1] for x in sys.argv[1:] if x.startswith("--listen=unix:")), None)
    if listen:
        srv = socket.socket(socket.AF_UNIX)
        srv.bind(listen)
        srv.listen(1)
        conn, _ = srv.accept()
        s = Server(conn.makefile("rb"), conn.makefile("wb"))
    else:
        s = Server(sys.stdin.buffer, sys.stdout.buffer)
    s.serve()


if __name__ == "__main__":
    main()
