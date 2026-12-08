#!/usr/bin/env python3
"""Differential parity probe for v0.20.0 -> dev SDK & Broker controls:
  1. Broker discovery publishes `ownerSessionClose: 1` (#8161) and `session.revise` operation
  2. Broker rejects `body` field on non-`session.revise` ops with `invalid_input`
  3. Broker `session.create` spawns a live session host whose WebSocket advertises `client_ping_pong` (#8250)
     and echoes `{"type":"pong","nonce":"probe-n1"}`
  4. Session host `runtime.capabilities` advertises `secureLocalOperations`
     (incl. `auth.providers.status`, `auth.apiKey.store`, `provider.presets.list`)
  5. Broker `session.close` with `ifIdle: true` (#7540) closes idle session cleanly

Usage:
  python3 -B parity/sdk_dev_controls_probe.py [--orig PATH] [--gjcn PATH]
"""
import argparse
import base64
import json
import os
import shutil
import socket
import struct
import subprocess
import sys
import tempfile
import time

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
DEFAULT_ORIG = os.environ.get("ORIG_BIN", os.path.join(ROOT, ".orig", "gjc-dev"))
DEFAULT_GJCN = os.environ.get("GJCN_BIN", os.path.join(ROOT, "gjcn", "target", "release", "gjcn"))


def base_env(home: str, agent: str):
    return {
        "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
        "HOME": home,
        "GJC_CODING_AGENT_DIR": agent,
        "GJC_NOTIFY": "off",
        "CI": "1",
        "TERM": "dumb",
        "LANG": "C.UTF-8",
    }


class SimpleWS:
    """Minimal RFC 6455 text-frame client over loopback TCP (zero external deps)."""
    def __init__(self, host: str, port: int, path: str = "/", headers=None, timeout: float = 25.0):
        self.sock = socket.create_connection((host, port), timeout=timeout)
        self.sock.settimeout(timeout)
        key = base64.b64encode(os.urandom(16)).decode()
        hdrs = [
            f"GET {path} HTTP/1.1",
            f"Host: {host}:{port}",
            "Upgrade: websocket",
            "Connection: Upgrade",
            f"Sec-WebSocket-Key: {key}",
            "Sec-WebSocket-Version: 13",
        ]
        for k, v in (headers or {}).items():
            hdrs.append(f"{k}: {v}")
        self.sock.sendall(("\r\n".join(hdrs) + "\r\n\r\n").encode())
        buf = b""
        while b"\r\n\r\n" not in buf:
            chunk = self.sock.recv(4096)
            if not chunk:
                raise EOFError("ws handshake closed")
            buf += chunk
        head, self.extra = buf.split(b"\r\n\r\n", 1)
        if b" 101 " not in head.split(b"\r\n", 1)[0]:
            raise RuntimeError(f"ws handshake rejected: {head[:200]!r}")

    def _read_exact(self, n: int) -> bytes:
        while len(self.extra) < n:
            chunk = self.sock.recv(max(4096, n - len(self.extra)))
            if not chunk:
                raise EOFError("ws closed")
            self.extra += chunk
        out, self.extra = self.extra[:n], self.extra[n:]
        return out

    def send_json(self, obj) -> None:
        payload = json.dumps(obj).encode()
        mask = os.urandom(4)
        header = bytearray([0x81])
        ln = len(payload)
        if ln < 126:
            header.append(0x80 | ln)
        elif ln < 65536:
            header.append(0x80 | 126)
            header.extend(struct.pack("!H", ln))
        else:
            header.append(0x80 | 127)
            header.extend(struct.pack("!Q", ln))
        masked = bytes(b ^ mask[i % 4] for i, b in enumerate(payload))
        self.sock.sendall(bytes(header) + mask + masked)

    def recv_json(self):
        while True:
            b1, b2 = self._read_exact(2)
            opcode = b1 & 0x0F
            masked = bool(b2 & 0x80)
            ln = b2 & 0x7F
            if ln == 126:
                ln = struct.unpack("!H", self._read_exact(2))[0]
            elif ln == 127:
                ln = struct.unpack("!Q", self._read_exact(8))[0]
            mask = self._read_exact(4) if masked else b""
            data = self._read_exact(ln)
            if masked:
                data = bytes(b ^ mask[i % 4] for i, b in enumerate(data))
            if opcode == 0x8:
                raise EOFError("ws close frame")
            if opcode in (0x9, 0xA):
                continue
            if opcode == 0x1:
                return json.loads(data.decode())

    def close(self):
        try:
            self.sock.close()
        except Exception:
            pass


def parse_ws_url(url: str):
    assert url.startswith("ws://"), url
    rest = url[5:]
    hostport, _, path = rest.partition("/")
    host, _, port = hostport.partition(":")
    return host, int(port), "/" + path


def wait_file_json(path: str, timeout: float = 25.0):
    deadline = time.time() + timeout
    while time.time() < deadline:
        if os.path.exists(path):
            try:
                return json.load(open(path))
            except Exception:
                pass
        time.sleep(0.1)
    raise TimeoutError(f"timed out waiting for {path}")


def ws_rpc(ws: SimpleWS, req: dict, timeout_frames: int = 20):
    rid = req["id"]
    ws.send_json(req)
    for _ in range(timeout_frames):
        f = ws.recv_json()
        if f.get("id") == rid:
            return f
    return None


def probe_binary(exe: str):
    d = tempfile.mkdtemp(prefix="gjc-sdkdev-")
    agent = os.path.join(d, "agent")
    work = os.path.join(d, "work")
    os.makedirs(agent)
    os.makedirs(work)
    open(os.path.join(agent, "models.yml"), "w").write(
        "providers:\n  mock:\n    baseUrl: http://127.0.0.1:9/v1\n    apiKey: sk-mock\n"
        "    api: openai-completions\n    auth: apiKey\n    models:\n    - id: m\n"
        "      name: mock\n      reasoning: false\n      input: [text]\n"
        "      contextWindow: 100000\n      maxTokens: 4000\n"
    )
    broker_proc = None
    bws = None
    hws = None
    try:
        # 1. Start SDK broker (`sdk broker run --agent-dir`)
        broker_proc = subprocess.Popen(
            [exe, "sdk", "broker", "run", "--agent-dir", agent],
            cwd=work, env=base_env(d, agent),
            stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
        )
        disc = wait_file_json(os.path.join(agent, "sdk", "broker.json"), timeout=25.0)
        b_host, b_port, b_path = parse_ws_url(disc["url"])
        b_sep = "&" if "?" in b_path else "?"
        bws = SimpleWS(b_host, b_port, f"{b_path}{b_sep}token={disc['token']}")
        bws.send_json({"type": "hello", "protocolVersion": 3, "token": disc["token"], "clientId": "probe-b"})
        b_hello = bws.recv_json()

        # 2. Broker rejects `body` field on non-session.revise op (`session.list`) and recognizes `session.revise`
        bad_body_resp = ws_rpc(bws, {
            "type": "broker_request", "id": "r-bad-body", "operation": "session.list", "input": {"body": "nope"},
        })
        revise_probe = ws_rpc(bws, {
            "type": "broker_request", "id": "r-rev-check", "operation": "session.revise", "input": {},
        })

        # 3. Broker creates a real managed session host (`session.create`)
        create_resp = ws_rpc(bws, {
            "type": "broker_request", "id": "r-create", "operation": "session.create",
            "idempotencyKey": "probe-create-1",
            "input": {"cwd": work, "modelId": "mock/m"},
        })
        res_data = (create_resp or {}).get("result") or (create_resp or {}).get("data") or {}
        ep = res_data.get("endpoint") or {}
        sid = res_data.get("sessionId")
        if not ep.get("url"):
            raise RuntimeError(f"session.create did not return endpoint: {create_resp}")

        # 4. Connect to live session host WS
        h_host, h_port, h_path = parse_ws_url(ep["url"])
        h_sep = "&" if "?" in h_path else "?"
        hws = SimpleWS(h_host, h_port, f"{h_path}{h_sep}token={ep['token']}")
        hws.send_json({
            "type": "hello", "protocolVersion": 3, "token": ep["token"],
            "clientId": "probe-h", "capabilities": ["client_ping_pong"],
        })
        h_hello = hws.recv_json()

        # 5. Test #8250 client_ping_pong (use short 3s timeout so pre-#8250 hosts don't stall)
        hws.send_json({"type": "ping", "nonce": "probe-n1"})
        pong = None
        hws.sock.settimeout(3.0)
        try:
            for _ in range(10):
                f = hws.recv_json()
                if f.get("type") == "pong":
                    pong = f
                    break
                if f.get("type") == "error":
                    pong = {"error": (f.get("error") or {}).get("code")}
                    break
        except TimeoutError:
            pong = None
        finally:
            hws.sock.settimeout(25.0)

        # 6. Query runtime.capabilities for secureLocalOperations & new queries/operations
        caps_resp = ws_rpc(hws, {"type": "query_request", "id": "q-caps", "query": "runtime.capabilities", "input": {}})
        items = ((caps_resp or {}).get("page") or {}).get("items") or []
        caps_item = items[0] if items and isinstance(items[0], dict) else {}
        sec_ops = sorted(caps_item.get("secureLocalOperations", []))
        ops = set(caps_item.get("operations", []))
        queries = set(caps_item.get("queries", []))
        hws.close()
        hws = None

        # 7. Broker session.close with ifIdle: true (#7540)
        close_resp = ws_rpc(bws, {
            "type": "broker_request", "id": "r-close", "operation": "session.close",
            "idempotencyKey": "probe-close-1",
            "input": {"sessionId": sid, "ifIdle": True},
        })
        bws.close()
        bws = None

        rev_code = (revise_probe.get("error") or {}).get("code") if isinstance(revise_probe, dict) else None
        return {
            "broker_owner_session_close": disc.get("ownerSessionClose"),
            "broker_session_revise_recognized": rev_code is not None and rev_code not in ("unknown_operation", "unsupported_operation"),
            "broker_bad_body_code": (bad_body_resp.get("error") or {}).get("code") if isinstance(bad_body_resp, dict) else None,
            "host_advertises_ping_pong": "client_ping_pong" in (h_hello.get("capabilities") or []),
            "pong_frame": pong,
            "has_auth_providers_status_sec": "auth.providers.status" in sec_ops,
            "has_auth_apikey_store_sec": "auth.apiKey.store" in sec_ops,
            "has_provider_presets_list_sec": "provider.presets.list" in sec_ops,
            "has_mcp_suspend_op": "mcp.suspend" in ops,
            "has_btw_open_op": "btw.open" in ops,
            "has_diff_scopes_query": "diff.scopes" in queries,
            "close_if_idle_ok": bool(close_resp and close_resp.get("ok") is True),
        }
    finally:
        for w in (hws, bws):
            if w is not None:
                w.close()
        if broker_proc is not None:
            broker_proc.terminate()
            try:
                broker_proc.wait(timeout=5)
            except Exception:
                broker_proc.kill()
        shutil.rmtree(d, ignore_errors=True)


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--orig", default=DEFAULT_ORIG)
    ap.add_argument("--gjcn", default=DEFAULT_GJCN)
    args = ap.parse_args()
    o = probe_binary(args.orig)
    r = probe_binary(args.gjcn)
    ok = o == r
    print("orig:", json.dumps(o, indent=2, ensure_ascii=False))
    print("gjcn:", json.dumps(r, indent=2, ensure_ascii=False))
    print(f"sdk-dev-controls: {'같음' if ok else '다름'}")
    sys.exit(0 if ok else 1)


if __name__ == "__main__":
    main()
