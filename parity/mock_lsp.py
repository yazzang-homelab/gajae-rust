#!/usr/bin/env python3
"""lsp 도구 대조용 작은 LSP 서버(stdio). `.mock` 파일을 다룬다.

받은 메시지는 모두 `MOCK_LSP_LOG` 파일에 한 줄 JSON으로 적는다(원본·재구현이 서버에 보내는 프로토콜을 견주려는 것).
문서 규칙: `def 이름` 줄이 정의, `  sub 이름`은 그 아래 자식 심볼, `ERR`·`WARN`·`INFO`·`TODO`가 든 줄은 진단(오류·경고·정보·힌트).
"""
import json
import os, re, sys, glob

LOG = os.environ.get("MOCK_LSP_LOG")
docs = {}   # uri -> (version, text)
root = os.getcwd()


def log(msg):
    ts = os.environ.get("MOCK_LSP_TS")
    if ts:
        import time
        with open(ts, "a") as f:
            f.write(f"{time.time():.3f} {msg.get('method')} {msg.get('id')}\n")
    if LOG:
        with open(LOG, "a") as f:
            f.write(json.dumps(msg, ensure_ascii=False, sort_keys=True) + "\n")


def send(obj):
    body = json.dumps(obj, ensure_ascii=False).encode()
    sys.stdout.buffer.write(b"Content-Length: %d\r\n\r\n" % len(body) + body)
    sys.stdout.buffer.flush()


def read():
    headers = b""
    while not headers.endswith(b"\r\n\r\n"):
        c = sys.stdin.buffer.read(1)
        if not c:
            return None
        headers += c
    n = int(re.search(rb"Content-Length: (\d+)", headers, re.I).group(1))
    return json.loads(sys.stdin.buffer.read(n))


def uri_path(uri):
    return uri[len("file://"):]


def all_files():
    out = {}
    for p in sorted(glob.glob(os.path.join(root, "**", "*.mock"), recursive=True)):
        u = "file://" + p
        out[u] = docs[u][1] if u in docs else open(p).read()
    return out


def word_at(text, pos):
    lines = text.split("\n")
    if pos["line"] >= len(lines):
        return None
    line = lines[pos["line"]]
    for m in re.finditer(r"\w+", line):
        if m.start() <= pos["character"] <= m.end():
            return m.group(0)
    return None


def diagnostics(text):
    out = []
    for i, line in enumerate(text.split("\n")):
        for kw, sev, code in (("ERR", 1, "E1"), ("WARN", 2, "W1"), ("INFO", 3, 7), ("TODO", 4, None)):
            j = line.find(kw)
            if j >= 0:
                d = {"range": {"start": {"line": i, "character": j}, "end": {"line": i, "character": j + len(kw)}}, "severity": sev, "source": "mock", "message": f"{kw} found on line {i + 1}\nfor further information visit http://example.invalid/{kw}"}
                if code is not None:
                    d["code"] = code
                out.append(d)
    return out


def publish(uri):
    ver, text = docs[uri]
    send({"jsonrpc": "2.0", "method": "textDocument/publishDiagnostics", "params": {"uri": uri, "version": ver, "diagnostics": diagnostics(text)}})


def find_def(name):
    for uri, text in all_files().items():
        for i, line in enumerate(text.split("\n")):
            m = re.search(r"\bdef\s+(" + re.escape(name) + r")\b", line)
            if m:
                return uri, i, m.start(1), m.end(1)
    return None


def occurrences(name):
    out = []
    for uri, text in all_files().items():
        for i, line in enumerate(text.split("\n")):
            for m in re.finditer(r"\b" + re.escape(name) + r"\b", line):
                out.append({"uri": uri, "range": {"start": {"line": i, "character": m.start()}, "end": {"line": i, "character": m.end()}}})
    return out


def symbols(text, uri, flat):
    out, cur = [], None
    for i, line in enumerate(text.split("\n")):
        m = re.match(r"def\s+(\w+)", line)
        s = re.match(r"\s+sub\s+(\w+)", line)
        if m:
            cur = {"name": m.group(1), "detail": "fn", "kind": 12, "range": {"start": {"line": i, "character": 0}, "end": {"line": i, "character": len(line)}}, "selectionRange": {"start": {"line": i, "character": 4}, "end": {"line": i, "character": 4 + len(m.group(1))}}, "children": []}
            out.append(cur)
        elif s and cur:
            cur["children"].append({"name": s.group(1), "kind": 13, "range": {"start": {"line": i, "character": 0}, "end": {"line": i, "character": len(line)}}, "selectionRange": {"start": {"line": i, "character": 6}, "end": {"line": i, "character": 6 + len(s.group(1))}}})
    if flat:
        flat_out = []
        for sym in out:
            flat_out.append({"name": sym["name"], "kind": sym["kind"], "location": {"uri": uri, "range": sym["range"]}})
            for ch in sym["children"]:
                flat_out.append({"name": ch["name"], "kind": ch["kind"], "containerName": sym["name"], "location": {"uri": uri, "range": ch["range"]}})
        return flat_out
    return out


def handle(m):
    method, p = m.get("method"), m.get("params") or {}
    if method == "initialize":
        return {"capabilities": {"textDocumentSync": 1, "definitionProvider": True, "referencesProvider": True, "hoverProvider": True, "documentSymbolProvider": True, "workspaceSymbolProvider": True, "renameProvider": True, "codeActionProvider": True, "typeDefinitionProvider": True, "implementationProvider": True, "documentFormattingProvider": True, "workspace": {"fileOperations": {"willRename": {"filters": [{"pattern": {"glob": "**/*"}}]}}}}, "serverInfo": {"name": "mock-lsp"}}
    if method == "shutdown":
        return None
    if method in ("textDocument/definition", "textDocument/typeDefinition", "textDocument/implementation"):
        uri = p["textDocument"]["uri"]
        w = word_at(docs[uri][1], p["position"])
        d = find_def(w) if w else None
        if not d:
            return None
        u, line, a, b = d
        rng = {"start": {"line": line, "character": a}, "end": {"line": line, "character": b}}
        if method.endswith("typeDefinition"):
            return [{"targetUri": u, "targetRange": rng, "targetSelectionRange": rng}]
        return {"uri": u, "range": rng} if method.endswith("definition") else [{"uri": u, "range": rng}]
    if method == "textDocument/references":
        w = word_at(docs[p["textDocument"]["uri"]][1], p["position"])
        return occurrences(w) if w else None
    if method == "textDocument/hover":
        w = word_at(docs[p["textDocument"]["uri"]][1], p["position"])
        if not w or w == "none":
            return None
        if w == "arr":
            return {"contents": ["first", {"language": "mock", "value": "second"}]}
        return {"contents": {"kind": "markdown", "value": f"**{w}**: symbol"}}
    if method == "textDocument/documentSymbol":
        uri = p["textDocument"]["uri"]
        syms = symbols(docs[uri][1], uri, uri.endswith("flat.mock"))
        return syms or None
    if method == "workspace/symbol":
        q = p["query"].lower()
        out = []
        for uri, text in all_files().items():
            out += [s for s in symbols(text, uri, True) if q in s["name"].lower() or q == ""]
        return out
    if method == "textDocument/rename":
        w = word_at(docs[p["textDocument"]["uri"]][1], p["position"])
        if not w:
            return None
        edits = {}
        for o in occurrences(w):
            edits.setdefault(o["uri"], []).append({"range": o["range"], "newText": p["newName"]})
        if p["newName"].startswith("dc_"):
            return {"documentChanges": [{"textDocument": {"uri": u, "version": None}, "edits": e} for u, e in edits.items()]}
        return {"changes": edits}
    if method == "textDocument/codeAction":
        uri = p["textDocument"]["uri"]
        line = p["range"]["start"]["line"]
        return [
            {"title": "Fix ERR marker", "kind": "quickfix", "isPreferred": True, "edit": {"changes": {uri: [{"range": {"start": {"line": line, "character": 0}, "end": {"line": line, "character": 0}}, "newText": "# fixed\n"}]}}},
            {"title": "Run mock command", "kind": "refactor", "command": {"title": "Run mock command", "command": "mock.run", "arguments": [uri]}},
            {"title": "Unresolved action", "kind": "source"},
            {"title": "Disabled action", "kind": "refactor", "disabled": {"reason": "not now"}},
        ]
    if method == "codeAction/resolve":
        return dict(p, edit={"changes": {"file://" + os.path.join(root, "a.mock"): [{"range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 0}}, "newText": "# resolved\n"}]}})
    if method == "workspace/executeCommand":
        return {"ran": p.get("command")}
    if method == "workspace/willRenameFiles":
        edits = {}
        for f in p["files"]:
            old = os.path.basename(uri_path(f["oldUri"]))[:-5]
            new = os.path.basename(uri_path(f["newUri"]))[:-5]
            for uri, text in all_files().items():
                for i, line in enumerate(text.split("\n")):
                    j = line.find("import " + old)
                    if j >= 0:
                        edits.setdefault(uri, []).append({"range": {"start": {"line": i, "character": j + 7}, "end": {"line": i, "character": j + 7 + len(old)}}, "newText": new})
        return {"changes": edits} if edits else None
    if method == "textDocument/formatting":
        text = docs[p["textDocument"]["uri"]][1]
        return [{"range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 0}}, "newText": "# formatted\n"}] if "# formatted" not in text else []
    if method == "mock/echo":
        return {"echo": p}
    if method == "mock/slow":
        import time
        time.sleep(float(p.get("seconds", 10)))
        return "slow done"
    if method == "mock/crash":
        sys.stderr.write("mock crashed\n")
        os._exit(3)
    raise KeyError(method)


def main():
    while True:
        m = read()
        if m is None:
            return
        log(m)
        method = m.get("method")
        if method == "textDocument/didOpen":
            td = m["params"]["textDocument"]
            docs[td["uri"]] = (td["version"], td["text"])
            publish(td["uri"])
            continue
        if method == "textDocument/didChange":
            td = m["params"]["textDocument"]
            docs[td["uri"]] = (td["version"], m["params"]["contentChanges"][-1]["text"])
            publish(td["uri"])
            continue
        if method == "initialized" and "--progress" in sys.argv:
            send({"jsonrpc": "2.0", "method": "$/progress", "params": {"token": "p", "value": {"kind": "begin", "title": "load"}}})
            send({"jsonrpc": "2.0", "method": "$/progress", "params": {"token": "p", "value": {"kind": "end"}}})
            continue
        if method == "exit":
            return
        if "id" not in m:
            continue
        try:
            send({"jsonrpc": "2.0", "id": m["id"], "result": handle(m)})
        except KeyError as e:
            send({"jsonrpc": "2.0", "id": m["id"], "error": {"code": -32601, "message": f"Method not found: {e.args[0]}"}})


main()
