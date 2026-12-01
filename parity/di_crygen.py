"""deep-interview --crystallize 시험 재료를 작업 폴더에 만든다(state_cli.py의 `sh` 단계에서 부른다).

- `transcript NAME`: `.gjc/sessions/t.jsonl`을 새로 쓴다(머리글 cwd = 지금 폴더).
- `append ROLE TEXT`: 기록 끝에 메시지 하나를 붙인다.
- `input OUT ITEMS [key=value ...]`: 지금 기록으로 결정화 입력을 만든다.
  키: start·end(스냅숏 범위), rev(current_revision), content(한 메시지 글 바꾸기, `i:글`), prior(`stored`면 저장된 결정, `bogus`면 다른 값),
  session(입력 session_id), gaps(`|`로 나눈 open_gaps).
"""
import hashlib
import json
import os
import sys

SID = "t-sess-1"
TRANSCRIPT = os.path.join(".gjc", "sessions", "t.jsonl")
STATE = os.path.join(".gjc", "_session-" + SID, "state", "deep-interview-state.json")

TRANSCRIPTS = {
    "t1": [("user", "Build a CLI tool in Rust."), ("assistant", "What else should it do?"), ("user", "The CLI must support JSON output.")],
}


def anchor(i, quote):
    return {"message_index": i, "quote": quote}


ITEMS = {
    "none": [],
    "ready1": [
        {"id": "g1", "kind": "goal", "classification": "confirmed", "statement": "Build a CLI tool in Rust.", "anchor": anchor(0, "Build a CLI tool in Rust.")},
        {"id": "c1", "kind": "constraint", "classification": "confirmed", "statement": "The CLI must support JSON output.", "anchor": anchor(2, "The CLI must support JSON output.")},
    ],
    "missing": [
        {"id": "g1", "kind": "goal", "classification": "confirmed", "statement": "Build a CLI tool in Rust.", "anchor": anchor(0, "Build a CLI tool in Rust.")},
    ],
    "unanchored": [
        {"id": "g1", "kind": "goal", "classification": "confirmed", "statement": "Build a CLI tool in Go.", "anchor": anchor(0, "Build a CLI tool in Rust.")},
        {"id": "c1", "kind": "constraint", "classification": "confirmed", "statement": "The CLI must support JSON output.", "anchor": anchor(2, "The CLI must support JSON output.")},
    ],
    "tui": [
        {"id": "t1", "kind": "constraint", "classification": "confirmed", "statement": "Also add a TUI.", "anchor": anchor(3, "Also add a TUI.")},
    ],
    "pg": [
        {"id": "d1", "kind": "decision", "classification": "confirmed", "statement": "Use Postgres.", "anchor": anchor(4, "Use Postgres.")},
    ],
    "inferred": [
        {"id": "i1", "kind": "decision", "classification": "inferred", "statement": "Store history in SQLite."},
    ],
}


def read_records():
    return [json.loads(l) for l in open(TRANSCRIPT) if l.strip()]


def write_records(records):
    os.makedirs(os.path.dirname(TRANSCRIPT), exist_ok=True)
    with open(TRANSCRIPT, "w") as f:
        for r in records:
            f.write(json.dumps(r, ensure_ascii=False) + "\n")


def message_entry(n, parent, role, text):
    return {"type": "message", "id": f"e{n}", "parentId": parent, "timestamp": "2026-01-01T00:00:00.000Z", "message": {"role": role, "content": [{"type": "text", "text": text}]}}


def digest(rev, start, end, messages):
    body = {"revision": rev, "start": start, "end": end, "messages": [{"index": m["index"], "role": m["role"], "content": m["content"].strip()} for m in messages]}
    return hashlib.sha256(json.dumps(body, separators=(",", ":"), ensure_ascii=False).encode()).hexdigest()


def live_messages():
    out = []
    for r in read_records()[1:]:
        if r.get("type") == "message":
            m = r["message"]
            out.append({"index": len(out), "role": m["role"], "content": "".join(p["text"] for p in m["content"]).strip()})
    return out


def main():
    cmd, *rest = sys.argv[1:]
    if cmd == "transcript":
        records = [{"type": "session", "version": 3, "id": SID, "timestamp": "2026-01-01T00:00:00.000Z", "cwd": os.getcwd()}]
        parent = None
        for n, (role, text) in enumerate(TRANSCRIPTS[rest[0]]):
            records.append(message_entry(n, parent, role, text))
            parent = f"e{n}"
        write_records(records)
    elif cmd == "append":
        records = read_records()
        n = len(records) - 1
        records.append(message_entry(n, records[-1].get("id"), rest[0], rest[1]))
        write_records(records)
    elif cmd == "journal":  # 멈춘 이전 게시 기록(KIND: corrupt·foreign·badhash·badsteps)
        kind = rest[0]
        sdir = os.path.dirname(STATE)
        tdir = os.path.join(sdir, "transactions")
        os.makedirs(tdir, exist_ok=True)
        if kind == "corrupt":
            open(os.path.join(tdir, "x.json"), "w").write("{")
            return
        st = json.load(open(STATE))
        spec = st["spec_path"]
        mid = "crystal:" + SID + ":1:" + "a" * 64
        doc = {"version": 1, "mutation_id": mid, "status": "pending", "created_at": "2026-01-01T00:00:00.000Z", "updated_at": "2026-01-01T00:00:00.000Z",
               "paths": [spec, os.path.join(os.path.dirname(spec), "deep-interview-index.jsonl"), os.path.abspath(STATE)], "steps": ["artifact", "index"], "artifact_sha256": st["spec_sha256"]}
        if kind == "badhash":
            doc["artifact_sha256"] = "b" * 64
        if kind == "badsteps":
            doc["steps"] = ["index"]
        open(os.path.join(tdir, "crystal%3A" + SID + "%3A1%3A" + "a" * 64 + ".json"), "w").write(json.dumps(doc))
    elif cmd == "input":
        out, items, *opts = rest
        kv = dict(o.split("=", 1) for o in opts)
        live = live_messages()
        start = int(kv.get("start", 0))
        end = int(kv.get("end", len(live) - 1))
        messages = [dict(m) for m in live[start : end + 1]]
        if "content" in kv:
            i, text = kv["content"].split(":", 1)
            messages[int(i) - start]["content"] = text
        rev = len(live)
        snapshot = {"revision": rev, "start": start, "end": end, "digest": digest(rev, start, end, messages), "messages": messages}
        doc = {"snapshot": snapshot, "current_revision": int(kv.get("rev", rev)), "items": ITEMS[items]}
        if kv.get("prior") == "stored":
            doc["prior"] = json.load(open(STATE))["state"]["crystal"]
        elif kv.get("prior") == "bogus":
            doc["prior"] = {"schema_version": 1}
        if "session" in kv:
            doc["session_id"] = kv["session"]
        if "gaps" in kv:
            doc["open_gaps"] = kv["gaps"].split("|")
        json.dump(doc, open(out, "w"), ensure_ascii=False)


if __name__ == "__main__":
    main()
