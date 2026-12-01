#!/usr/bin/env python3
"""탐침용 가짜 stdio MCP 서버: 줄 단위 JSON-RPC를 받아 `initialize`·`tools/list`만 안다.
알림(id 없음)은 무시하고 모르는 요청은 method not found로 답한다."""
import json, sys

TOOLS = [
    {"name": "fake_echo", "description": "echo", "inputSchema": {"type": "object", "properties": {"text": {"type": "string"}}}},
    {"name": "fake_time", "description": "time", "inputSchema": {"type": "object"}},
]

RESULTS = {
    "initialize": {"protocolVersion": "2025-03-26", "capabilities": {"tools": {}}, "serverInfo": {"name": "fake", "version": "1.0"}},
    "tools/list": {"tools": TOOLS},
    "resources/list": {"resources": []},
    "resources/templates/list": {"resourceTemplates": []},
    "prompts/list": {"prompts": []},
    "ping": {},
}

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    try:
        msg = json.loads(line)
    except Exception:
        continue
    mid, method = msg.get("id"), msg.get("method")
    if mid is None:
        continue
    if method in RESULTS:
        out = {"jsonrpc": "2.0", "id": mid, "result": RESULTS[method]}
    else:
        out = {"jsonrpc": "2.0", "id": mid, "error": {"code": -32601, "message": "method not found"}}
    sys.stdout.write(json.dumps(out) + "\n")
    sys.stdout.flush()
