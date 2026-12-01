#!/usr/bin/env python3
"""살아 있는 세션 기록으로 `deep-interview --crystallize` 입력을 만든다(di_record_probe.py 결정화 계획의 bash 단계에서 부른다).

    python3 di_cry_live.py <입력 파일> <찾을 뿌리>

`GJC_SESSION_ID`의 세션 기록(첫 줄 머리의 id가 같은 .jsonl 중 가장 최근 것)을 `<찾을 뿌리>` 아래에서 찾아,
원본 `authoritativeConversationSnapshot`처럼 메시지를 근거 글로 바꾸고(역할 사상·비글 조각 표지·NFC·앞뒤 공백 제거)
전체를 덮는 스냅숏과 첫 사용자 메시지의 두 문장을 고정한 항목으로 입력 JSON을 쓴다.
"""
import glob, hashlib, json, os, sys, unicodedata

NON_TEXT = {"image", "audio", "video", "file", "content", "toolCall", "thinking", "redactedThinking"}


def find_transcript(root, sid):
    best = None
    for path in glob.glob(os.path.join(root, "**", "*.jsonl"), recursive=True):
        try:
            with open(path) as f:
                head = json.loads(f.readline())
        except (OSError, ValueError):
            continue
        if isinstance(head, dict) and head.get("type") == "session" and head.get("id") == sid:
            if best is None or os.path.getmtime(path) > os.path.getmtime(best):
                best = path
    return best


def project(message):
    raw = message.get("role")
    tool_like = raw in ("bashExecution", "pythonExecution", "fileMention")
    if raw == "user" and (message.get("attribution") == "agent" or message.get("synthetic") is True):
        role = "developer"
    elif raw in ("custom", "hookMessage"):
        role = "system"
    elif tool_like:
        role = "tool"
    else:
        role = raw
    if tool_like:
        text = "[%s sha256:%s]" % (raw, hashlib.sha256(json.dumps(message, separators=(",", ":"), ensure_ascii=False).encode()).hexdigest())
    elif isinstance(message.get("content"), str):
        text = message["content"]
    else:
        text = "".join(p["text"] if p.get("type") == "text" else "[%s]" % p.get("type") for p in message.get("content") or [] if p.get("type") == "text" or p.get("type") in NON_TEXT)
    return role, unicodedata.normalize("NFC", text).strip()


def main():
    out, root = sys.argv[1], sys.argv[2]
    path = find_transcript(root, os.environ["GJC_SESSION_ID"])
    records = [json.loads(l) for l in open(path) if l.strip()]
    messages = []
    for r in records[1:]:
        if r.get("type") == "message":
            role, text = project(r["message"])
            messages.append({"index": len(messages), "role": role, "content": text})
    rev = len(messages)
    body = {"revision": rev, "start": 0, "end": rev - 1, "messages": messages}
    digest = hashlib.sha256(json.dumps(body, separators=(",", ":"), ensure_ascii=False).encode()).hexdigest()
    first = next(m["index"] for m in messages if m["role"] == "user")
    items = [
        {"id": "g1", "kind": "goal", "classification": "confirmed", "statement": "Build a CLI tool in Rust.", "anchor": {"message_index": first, "quote": "Build a CLI tool in Rust."}},
        {"id": "c1", "kind": "constraint", "classification": "confirmed", "statement": "The CLI must support JSON output.", "anchor": {"message_index": first, "quote": "The CLI must support JSON output."}},
    ]
    doc = {"snapshot": dict(body, digest=digest), "current_revision": rev, "items": items, "open_gaps": [], "conflicts": []}
    json.dump(doc, open(out, "w"), ensure_ascii=False)


if __name__ == "__main__":
    main()
