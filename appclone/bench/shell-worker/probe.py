#!/usr/bin/env python3
"""격리 셸 워커(gjc --internal-bash-shell-worker)가 init을 받고 ready를 내기까지 걸리는 시간을 잰다.
원본 `exec/isolated-shell.ts:85-112`가 하는 것과 같은 순서다: 띄우고, init 한 줄을 보내고, ready 줄을 기다린다."""
import json, os, subprocess, sys, time, uuid, signal

def once(binary, limit=30.0):
    token = str(uuid.uuid4())
    t0 = time.monotonic()
    p = subprocess.Popen([binary, "--internal-bash-shell-worker"], stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE, cwd="/tmp", start_new_session=True)
    p.stdin.write((json.dumps({"type": "init", "token": token, "options": {}}) + "\n").encode()); p.stdin.flush()
    got = None
    os.set_blocking(p.stdout.fileno(), False)
    buf = b""
    while time.monotonic() - t0 < limit and got is None:
        try:
            chunk = os.read(p.stdout.fileno(), 65536)
        except BlockingIOError:
            chunk = None
        if chunk:
            buf += chunk
            for line in buf.split(b"\n"):
                try:
                    d = json.loads(line)
                except Exception:
                    continue
                if d.get("type") in ("ready", "error"):
                    got = (d.get("type"), time.monotonic() - t0, d.get("message"))
        elif chunk == b"":
            break
        else:
            time.sleep(0.002)
    # 닫기: 원본처럼 close 요청을 보내고, 안 끝나면 프로세스 그룹을 끝낸다.
    try:
        p.stdin.write((json.dumps({"type": "close", "id": 1, "token": token}) + "\n").encode()); p.stdin.flush(); p.stdin.close()
        p.wait(timeout=5)
    except Exception:
        pass
    try:
        os.killpg(p.pid, signal.SIGKILL)
    except ProcessLookupError:
        pass
    return got or ("timeout", time.monotonic() - t0, (p.stderr.read() or b"")[-200:].decode(errors="replace") if p.poll() is not None else None)

if __name__ == "__main__":
    binary, n = sys.argv[1], int(sys.argv[2])
    out = []
    for _ in range(n):
        kind, sec, msg = once(binary)
        out.append(round(sec * 1000))
        if kind != "ready":
            print("  ", kind, msg)
    print(sys.argv[3] if len(sys.argv) > 3 else "", "ms", out, "load", os.getloadavg()[0])
